//! Backups to another NAS, a disk or the cloud (D-BACKUP): `/v1/backup/restic/…`, public
//! under `/api/v1/backup/restic/…`. The engine is `rynas-backup-worker` (rustic_core, restic
//! repository format); this module holds the routes, the secrets and the run sequence.
//!
//! - Jobs are configuration (`backup` key, [`rynas_backup::BackupDomain`]): creating one
//!   stages the job and its scheduler task `backup-<job>` together. Only applied jobs run.
//! - Secrets (repository password, REST/S3/B2 secret, rclone configuration, SFTP private
//!   key) are sealed with rynasd's age key (`<state>/notify/secret.key`, as the UPS network
//!   passwords) into the job; the API never returns them. A generated repository password is
//!   answered once, by the create.
//! - A run (`backup.run` task, from the timer or "Back up now"): create the repository when
//!   missing → stop the chosen Docker stacks → a read-only btrfs snapshot of each source
//!   that is a subvolume (`<parent>/.rynas-backup/<job>-<n>`) → start the stacks → one
//!   restic snapshot per source, recorded at the source's real path → retention (forget) →
//!   prune and check when due → repository size → the temporary snapshots deleted.
//! - One worker operation per repository at a time ([`repo_key`]: the maintenance lock of
//!   D-BACKUP, never two prunes on one repository, also from two jobs), at most
//!   [`MAX_WORKERS`] task workers on the NAS; reads (snapshots, browse) may run alongside,
//!   as restic allows. Snapshots are scoped to the job's tag and this NAS' host.
//! - Each run writes what it changes on the system (stopped containers, temporary
//!   snapshots, its unit) into the job status first; [`recover`] puts it back at rynasd's
//!   start. Restores write only below a volume or a mounted disk; in place through a
//!   staging folder, confirmed.

use std::collections::HashMap;
use std::ffi::{CStr, CString};
use std::path::{Path as FsPath, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use axum::extract::rejection::JsonRejection;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use base64::Engine;
use rynas_api_types::backup::*;
use rynas_api_types::scheduler::{
    NotifyPolicy, ScheduledTask, SchedulerConfig, TaskAction, TaskTrigger,
};
use rynas_api_types::{SharesConfig, StagedChanges, TaskStarted, error_codes};
use rynas_backup::repo::generate_password;
use rynas_backup::{
    JobSecrets, Launch, Limits, job_tag, normalize_job, repo_key, repo_spec, run_worker, status, task_id_of,
};
use rynas_scheduler::SCHEDULER_KEY;
use rynas_scheduler::units::timer_name;
use rynas_services::SHARES_KEY;
use rynas_tasks::{CancellationToken, TaskCtx};
use serde::Deserialize;

use crate::error::created;
use crate::ops::{Error, Res, user};
use crate::protection::{Protection, blocking, conflict, invalid, not_found};
use crate::scheduler::check_task;
use crate::services::{docs, from_value, pending_op, stage};

// B1 "versions you can trust": one submodule per package (docs/backup/b1-work-packages.md);
// this file keeps the run sequence and calls into them.
/// Package D: global defaults, alerts, automatic retry.
mod alerts;
/// Package A: retention (cap, thinning, floors), plan and simulator, protected versions.
mod retention;
/// Package C: per-run statistics, runs list, change lists.
mod stats;
/// Package B: rotating verification, time limit, restore-only.
mod verify;

// B2 "apps and settings": one submodule per package (docs/backup/b2-work-packages.md).
/// B2 package A: the stacks a job can back up, each app's part of a run.
mod apps;
/// B2 package B: hooks and database dumps.
mod hooks;
/// B2 package C: app versions, restore plan, app restore.
mod app_restore;
/// B2 package D: settings restored by group, `.rynasbak` export and import.
mod config_restore;

// B3 "destinations and re-attach": one submodule per package (docs/backup/b3-work-packages.md).
/// B3 package A: cloud-drive sign-in inside the web interface.
mod cloud;
/// B3 package B: destination free space before a run, and its trend.
mod space;
/// B3 package C: the job definition stored inside the repository.
mod definition;
/// B3 package D: existing repositories (browse, restore, adopt) and re-attach.
mod repositories;

// B6 (part 1, docs/backup/plan.md "B6 (part 1) API").
/// The recovery kit of a job, its repository's keys, rynas' own password changed.
mod keys;
// B6 (part 2, docs/backup/plan.md "B6 (part 2) API").
/// Streamed downloads and zips, search by name across versions, the restore folder picker.
mod files;
// B6 (part 3, docs/backup/plan.md "B6 (part 3) API").
/// The monthly restore test of a job.
mod restore_test;
/// File history for the file manager: the versions of a path, their download, diff, restore.
pub mod history;
// issue #114: a removable drive as a job's source
pub mod removable;
/// Browsing backups in the file manager and over SMB: jobs, versions, folders, files.
pub mod browse;
/// The read-only SMB share of the versions and its FUSE mount.
pub mod versions_share;

/// Reads (test, snapshots, browse, preview) give up after this long.
const READ_TIMEOUT: Duration = Duration::from_secs(110);
/// Generated SSH keys wait this long for their job.
const KEY_TTL: Duration = Duration::from_secs(3600);

/// Worker operations of tasks (backup, check, restore) running at once on this NAS; more
/// wait (each worker may take its `MemoryMax`).
const MAX_WORKERS: usize = 2;
/// A task's worker that sends no event for this long is stopped (stacks restarted,
/// snapshots dropped as on any failure).
const STALL: Duration = Duration::from_secs(30 * 60);

/// A repository in use by one worker operation (the maintenance lock, per repository).
#[derive(Clone)]
struct Slot {
    job: String,
    /// UPID of the task (empty while it starts).
    task: String,
    /// The reservation's own id: only its owner frees it.
    token: u64,
}

/// The backup service.
pub struct ResticSvc {
    pub prot: Arc<Protection>,
    pub launch: Launch,
    /// `--dry-system`: no btrfs snapshots, no Docker stops.
    pub dry: bool,
    /// `<state>/notify`: rynasd's age key.
    pub secret_dir: PathBuf,
    /// The jobs' persistent rustic caches (`/var/cache/rynas/backup/<job>`).
    pub cache_root: PathBuf,
    /// repository key ([`repo_key`]) → the operation holding it.
    running: Mutex<HashMap<String, Slot>>,
    /// public key line → (private key, created).
    keys: Mutex<HashMap<String, (String, Instant)>>,
    /// `host:port` → (host key lines seen by a test, when): pinned by the job's save.
    host_keys: Mutex<HashMap<String, (String, Instant)>>,
    /// Worker operations of tasks at once ([`MAX_WORKERS`]).
    pub workers: Arc<tokio::sync::Semaphore>,
    /// Who this NAS is in its snapshots ([`SnapshotIdentity`]).
    identity: Mutex<SnapshotIdentity>,
    /// The start-up look-up of [`settle_identity`] is over (or was not needed).
    settled: tokio::sync::watch::Sender<bool>,
}

pub type RsState = Option<Arc<ResticSvc>>;

/// The service, for the scheduler's internal action (`rynasctl job run backup-<job>`).
pub static SVC: OnceLock<Arc<ResticSvc>> = OnceLock::new();

static TOKEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

impl ResticSvc {
    /// `boot_host`: the host name when rynasd started, before any apply could rename the
    /// host: recorded as the snapshots' host when nothing is recorded yet.
    pub fn new(prot: Arc<Protection>, launch: Launch, dry: bool, secret_dir: PathBuf, boot_host: &str) -> Arc<Self> {
        let cache_root = if dry {
            prot.state_dir.join("backup-cache")
        } else {
            PathBuf::from("/var/cache/rynas/backup")
        };
        let machine_id = std::fs::read_to_string("/etc/machine-id").ok();
        let identity = load_identity(&prot.state_dir, boot_host, machine_id.as_deref());
        let (settled, _) = tokio::sync::watch::channel(identity.probe.is_empty());
        Arc::new(ResticSvc {
            identity: Mutex::new(identity),
            settled,
            prot,
            launch,
            dry,
            secret_dir,
            cache_root,
            running: Mutex::new(HashMap::new()),
            keys: Mutex::new(HashMap::new()),
            host_keys: Mutex::new(HashMap::new()),
            workers: Arc::new(tokio::sync::Semaphore::new(MAX_WORKERS)),
        })
    }

    /// Who this NAS is in its snapshots, now.
    pub fn identity(&self) -> SnapshotIdentity {
        self.identity.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }

    /// The task running for `job`, if any.
    fn running_task(&self, job: &str) -> Option<String> {
        let r = self.running.lock().unwrap_or_else(|p| p.into_inner());
        r.values().find(|s| s.job == job).map(|s| s.task.clone())
    }

    /// The job's cache folder, made 0700 when missing.
    fn cache_dir(&self, job: &str) -> Option<String> {
        use std::os::unix::fs::DirBuilderExt;
        if !rynas_backup::valid_job_name(job) {
            return None;
        }
        let _ = std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&self.cache_root);
        let d = self.cache_root.join(job);
        let _ = std::fs::DirBuilder::new().mode(0o700).create(&d);
        d.is_dir().then(|| d.display().to_string())
    }

    fn request(&self, job: &str, repo: RepoSpec, op: WorkerOp) -> WorkerRequest {
        WorkerRequest {
            repo,
            op,
            cache_dir: self.cache_dir(job),
        }
    }
}

fn svc(st: &RsState) -> Res<Arc<ResticSvc>> {
    st.clone().ok_or_else(|| {
        Error::new(
            StatusCode::SERVICE_UNAVAILABLE,
            error_codes::BACKEND_UNAVAILABLE,
            "backups are not enabled in this rynasd".into(),
        )
    })
}

pub fn router(st: RsState) -> Router {
    Router::new()
        .route("/v1/backup/restic/jobs", get(jobs).post(job_create))
        .route(
            "/v1/backup/restic/jobs/{name}",
            get(job_get).put(job_put).delete(job_delete),
        )
        .route("/v1/backup/restic/test", post(test))
        .route("/v1/backup/restic/ssh-key", post(ssh_key))
        .route("/v1/backup/restic/jobs/{name}/run", post(run_now))
        .route("/v1/backup/restic/jobs/{name}/check", post(check_now))
        .route("/v1/backup/restic/jobs/{name}/snapshots", get(snapshots))
        .route("/v1/backup/restic/jobs/{name}/browse", get(browse))
        .route("/v1/backup/restic/jobs/{name}/restore", post(restore))
        .route("/v1/backup/restic/jobs/{name}/download", get(download))
        // B1 (docs/backup/plan.md "B1 API")
        .route("/v1/backup/restic/plan/retention", post(retention::plan_retention))
        .route(
            "/v1/backup/restic/jobs/{name}/snapshots/{id}/tags",
            post(retention::tag_snapshot),
        )
        .route("/v1/backup/restic/jobs/{name}/acknowledge", post(verify::acknowledge))
        .route("/v1/backup/restic/jobs/{name}/runs", get(stats::runs))
        .route("/v1/backup/restic/jobs/{name}/diff", get(stats::diff))
        .route(
            "/v1/backup/restic/defaults",
            get(alerts::defaults_get).put(alerts::defaults_put),
        )
        // B2 (docs/backup/plan.md "B2 API")
        .route("/v1/backup/apps", get(apps::candidates))
        .route("/v1/backup/apps/{stack}/test", post(hooks::test_app))
        .route("/v1/backup/restic/jobs/{name}/apps", get(app_restore::versions))
        .route("/v1/backup/restic/jobs/{name}/apps/{stack}/manifest", get(app_restore::manifest))
        .route("/v1/backup/restic/jobs/{name}/apps/{stack}/plan", post(app_restore::plan))
        .route("/v1/backup/restic/jobs/{name}/apps/{stack}/restore", post(app_restore::restore))
        .route("/v1/backup/restic/jobs/{name}/config/inspect", post(config_restore::inspect))
        .route("/v1/backup/restic/jobs/{name}/config/restore", post(config_restore::restore))
        .route("/v1/backup/config/export", post(config_restore::export))
        .route("/v1/backup/config/import", post(config_restore::import_upload))
        .route(
            "/v1/backup/config/import/{id}",
            post(config_restore::import_apply).delete(config_restore::import_delete),
        )
        // B3 (docs/backup/plan.md "B3 API")
        .route("/v1/backup/cloud/providers", get(cloud::providers))
        .route("/v1/backup/cloud/signin", post(cloud::start))
        .route("/v1/backup/cloud/signin/{id}", get(cloud::get_one).delete(cloud::cancel))
        .route("/v1/backup/cloud/signin/{id}/redirect", post(cloud::redirect))
        .route("/v1/backup/cloud/signin/{id}/answer", post(cloud::answer))
        .route(
            "/v1/backup/restic/jobs/{name}/space",
            get(space::get_space).post(space::measure),
        )
        .route(
            "/v1/backup/restic/repositories",
            get(repositories::list).post(repositories::add),
        )
        .route("/v1/backup/restic/repositories/discover", get(repositories::discover))
        .route("/v1/backup/restic/repositories/{id}", axum::routing::delete(repositories::remove))
        .route("/v1/backup/restic/repositories/{id}/scan", post(repositories::scan))
        .route("/v1/backup/restic/repositories/{id}/scan/{task}", get(repositories::scan_result))
        .route("/v1/backup/restic/repositories/{id}/snapshots", get(repositories::snapshots))
        .route("/v1/backup/restic/repositories/{id}/browse", get(repositories::browse))
        .route("/v1/backup/restic/repositories/{id}/download", get(repositories::download))
        .route("/v1/backup/restic/repositories/{id}/restore", post(repositories::restore))
        .route("/v1/backup/restic/repositories/{id}/adopt/plan", post(repositories::adopt_plan))
        .route("/v1/backup/restic/repositories/{id}/adopt", post(repositories::adopt))
        .route("/v1/backup/restic/jobs/{name}/confirm", post(repositories::confirm))
        .route("/v1/backup/restic/jobs/{name}/recovery-kit", post(keys::recovery_kit))
        .route("/v1/backup/restic/jobs/{name}/keys", get(keys::keys).post(keys::key_add))
        .route("/v1/backup/restic/jobs/{name}/keys/rotate", post(keys::rotate))
        .route("/v1/backup/restic/jobs/{name}/keys/{id}", axum::routing::delete(keys::key_remove))
        // B6 (part 2): streamed zips, search by name, the restore folder picker
        .route("/v1/backup/restic/jobs/{name}/zip", get(files::zip))
        .route("/v1/backup/restic/jobs/{name}/find", get(files::find))
        .route("/v1/backup/restic/find/cancel", post(files::find_cancel))
        .route("/v1/backup/restic/repositories/{id}/zip", get(files::zip_repo))
        .route("/v1/backup/restic/repositories/{id}/find", get(files::find_repo))
        .route("/v1/backup/restic/folders", get(files::folders))
        // B6 (part 3): the restore test now
        .route("/v1/backup/restic/jobs/{name}/restore-test", post(restore_test::test_now))
        // issue #114: the drives a job can bind, the folders on one
        .route("/v1/backup/restic/removable", get(removable::candidates))
        .route("/v1/backup/restic/removable/{volume}/folders", get(removable::folders))
        // browsing backups over SMB (docs/backup/plan.md "Browsing backups (File and SMB)")
        .route(
            "/v1/backup/restic/versions-share",
            get(versions_share::get_share).put(versions_share::put_share),
        )
        .merge(
            Router::new()
                .route("/v1/backup/versions-share/open", post(versions_share::open))
                .route_layer(axum::middleware::from_fn(crate::server::require_root_peer)),
        )
        .with_state(st)
}

fn json_body<T>(b: Result<Json<T>, JsonRejection>) -> Res<T> {
    b.map(|Json(v)| v).map_err(Error::from)
}

fn check_name(n: &str) -> Res<()> {
    if rynas_backup::valid_job_name(n) {
        Ok(())
    } else {
        Err(invalid(format!("invalid job name {n:?}")))
    }
}

fn audit(who: &str, what: &str) {
    tracing::info!(target: "rynas::audit", "backup {what} by {who}");
}

// ---- secrets ----

fn seal(s: &ResticSvc, sec: &JobSecrets) -> Res<String> {
    let sb = crate::ups_netserver::secret_box(&s.secret_dir).map_err(Error::internal)?;
    let sealed = sb.seal(&sec.to_map()).map_err(Error::internal)?;
    Ok(base64::engine::general_purpose::STANDARD.encode(sealed))
}

fn unseal(s: &ResticSvc, job: &BackupJob) -> Res<JobSecrets> {
    let Some(b) = job.sealed.as_deref() else {
        return Ok(JobSecrets::default());
    };
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(b)
        .map_err(|_| Error::internal("sealed secrets: not base64"))?;
    let sb = crate::ups_netserver::secret_box(&s.secret_dir).map_err(Error::internal)?;
    let m = sb
        .open_sealed(&bytes)
        .map_err(|_| Error::internal("sealed secrets cannot be opened with this NAS' key"))?;
    Ok(JobSecrets::from_map(&m))
}

/// The private key generated for `public` (by [`ssh_key`]), if still waiting.
fn take_key(s: &ResticSvc, public: &str) -> Option<String> {
    let mut k = s.keys.lock().unwrap_or_else(|p| p.into_inner());
    k.retain(|_, (_, at)| at.elapsed() < KEY_TTL);
    k.remove(public.trim()).map(|(p, _)| p)
}

/// Secrets a worker changed after the job was saved (rclone's refreshed token, a host key
/// learned on first use): `<state>/backup/<job>.secrets`, sealed, applied on top of the
/// job's own only while the job still holds the value they replaced (a new value saved by
/// the user wins). The configuration is never changed behind the user's back.
fn overlay_path(s: &ResticSvc, job: &str) -> Option<PathBuf> {
    rynas_backup::valid_job_name(job).then(|| status::dir(&s.prot.state_dir).join(format!("{job}.secrets")))
}

fn read_overlay(s: &ResticSvc, job: &str) -> std::collections::BTreeMap<String, String> {
    let Some(p) = overlay_path(s, job) else {
        return Default::default();
    };
    let Ok(bytes) = std::fs::read(p) else {
        return Default::default();
    };
    crate::ups_netserver::secret_box(&s.secret_dir)
        .ok()
        .and_then(|sb| sb.open_sealed(&bytes).ok())
        .unwrap_or_default()
}

/// `sec` (the job's own secrets) with the overlay's newer values.
fn apply_overlay(mut sec: JobSecrets, ov: &std::collections::BTreeMap<String, String>) -> JobSecrets {
    for (field, slot) in [
        ("rclone_config", &mut sec.rclone_config),
        ("ssh_known_hosts", &mut sec.ssh_known_hosts),
    ] {
        if let (Some(new), Some(base)) = (ov.get(field), ov.get(&format!("{field}.base")))
            && base == slot
        {
            *slot = new.clone();
        }
    }
    sec
}

/// The job's secrets as a worker must use them (overlay applied).
fn unseal_job(s: &ResticSvc, job: &BackupJob) -> Res<JobSecrets> {
    Ok(apply_overlay(unseal(s, job)?, &read_overlay(s, &job.name)))
}

/// Seals the secret files a worker reported changed into the job's overlay.
fn store_changed(s: &ResticSvc, job: &BackupJob, changed: &[(String, String)], ctx: Option<&TaskCtx>) {
    if changed.is_empty() {
        return;
    }
    let Ok(own) = unseal(s, job) else { return };
    let own = own.to_map();
    let mut ov = read_overlay(s, &job.name);
    for (name, content) in changed {
        let Some(field) = JobSecrets::field_of_file(name) else { continue };
        ov.insert(field.to_string(), content.clone());
        ov.insert(format!("{field}.base"), own.get(field).cloned().unwrap_or_default());
        if let Some(c) = ctx {
            c.log(match field {
                "ssh_known_hosts" => "the SFTP server's host key was trusted on first use and is pinned now",
                _ => "the rclone configuration was refreshed by rclone (new token kept)",
            });
        }
    }
    let r = crate::ups_netserver::secret_box(&s.secret_dir)
        .map_err(|e| e.to_string())
        .and_then(|sb| sb.seal(&ov).map_err(|e| e.to_string()))
        .and_then(|bytes| {
            let p = overlay_path(s, &job.name).ok_or("invalid job name")?;
            write_private_file(&p, &bytes).map_err(|e| e.to_string())
        });
    if let Err(e) = r {
        tracing::warn!("backup {}: changed secrets not kept: {e}", job.name);
    }
}

/// `bytes` into `p` (0600, temporary file + rename).
fn write_private_file(p: &FsPath, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    if let Some(d) = p.parent() {
        std::fs::create_dir_all(d)?;
    }
    let tmp = p.with_extension("tmp");
    let _ = std::fs::remove_file(&tmp);
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&tmp)?;
    f.write_all(bytes)?;
    f.sync_all()?;
    std::fs::rename(tmp, p)
}

/// The host key lines a destination test saw for `host:port`, if still waiting.
fn take_host_key(s: &ResticSvc, host: &str, port: u16) -> Option<String> {
    let mut k = s.host_keys.lock().unwrap_or_else(|p| p.into_inner());
    k.retain(|_, (_, at)| at.elapsed() < KEY_TTL);
    k.remove(&format!("{host}:{port}")).map(|(v, _)| v)
}

/// The fingerprints of `known_hosts` lines (`ssh-keygen -l`), for the test result.
fn fingerprints(lines: &str) -> String {
    let Ok(dir) = tempfile::tempdir() else {
        return String::new();
    };
    let p = dir.path().join("kh");
    if std::fs::write(&p, lines).is_err() {
        return String::new();
    }
    std::process::Command::new("ssh-keygen")
        .arg("-l")
        .arg("-f")
        .arg(&p)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| {
            String::from_utf8_lossy(&o.stdout)
                .lines()
                .filter_map(|l| {
                    // "256 SHA256:… host (ED25519)"
                    let mut f = l.split_whitespace();
                    let (_, fp) = (f.next()?, f.next()?);
                    let kind = l.rsplit_once('(').map(|(_, k)| k.trim_end_matches(')'))?;
                    Some(format!("{kind} {fp}"))
                })
                .collect::<Vec<_>>()
                .join(", ")
        })
        .unwrap_or_default()
}

/// Removes what rynasd keeps for jobs that are not applied (only applied jobs run, so only
/// they have any): the status, the changed secrets and the cache. At start and with each
/// job list, so a deleted job's files go once its removal is applied.
fn sweep(s: &ResticSvc) {
    let Ok(Some(v)) = s.prot.ops.config.applied(BACKUP_KEY) else {
        // nothing applied yet, or unreadable: keep everything
        return;
    };
    let Ok(b) = serde_json::from_value::<BackupConfig>(v) else { return };
    let live: std::collections::HashSet<String> = b.jobs.iter().map(|j| j.name.clone()).collect();
    // B3: re-attached jobs settled once applied, forgotten with the job (package D)
    repositories::sweep(s, &b.jobs);
    let dir = status::dir(&s.prot.state_dir);
    for e in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
        let n = e.file_name().to_string_lossy().into_owned();
        // B1 run history (`<job>.runs.json`)
        if let Some(job) = n.strip_suffix(".runs.json")
            && rynas_backup::valid_job_name(job)
            && !live.contains(job)
        {
            rynas_backup::history::remove(&s.prot.state_dir, job);
            continue;
        }
        // B3 destination space history (`<job>.space.json`)
        if let Some(job) = n.strip_suffix(".space.json")
            && rynas_backup::valid_job_name(job)
            && !live.contains(job)
        {
            rynas_backup::space::remove(&s.prot.state_dir, job);
            continue;
        }
        // issue #114: the state of its drive (`<job>.drive.json`)
        if let Some(job) = n.strip_suffix(".drive.json")
            && rynas_backup::valid_job_name(job)
            && !live.contains(job)
        {
            let _ = std::fs::remove_file(e.path());
            continue;
        }
        let Some((job, ext)) = n.rsplit_once('.') else { continue };
        if matches!(ext, "json" | "secrets") && rynas_backup::valid_job_name(job) && !live.contains(job) {
            if ext == "json" {
                status::remove(&s.prot.state_dir, job);
            } else {
                let _ = std::fs::remove_file(e.path());
            }
        }
    }
    for e in std::fs::read_dir(&s.cache_root).into_iter().flatten().flatten() {
        let n = e.file_name().to_string_lossy().into_owned();
        if rynas_backup::valid_job_name(&n) && !live.contains(&n) && e.file_type().is_ok_and(|t| t.is_dir()) {
            let _ = std::fs::remove_dir_all(e.path());
        }
    }
}

fn merge_secrets(
    s: &ResticSvc,
    owner: &str,
    job: &BackupJob,
    prev: JobSecrets,
    req: &BackupJobRequest,
    creating: bool,
) -> Res<(JobSecrets, Option<String>)> {
    let mut sec = prev;
    let mut generated = None;
    // B3: an added repository (package D) brings its secrets, repository password included
    // (nothing is generated then); a finished cloud sign-in (package A) its configuration
    let from_repository = repositories::secrets_for(s, &req.secrets.from_repository, &job.destination)?;
    if let Some(r) = &from_repository {
        sec = r.clone();
    }
    if let Some(c) = cloud::session_config(&req.secrets.cloud_session, owner)? {
        sec.rclone_config = c;
    }
    if !req.repository_password.is_empty() {
        if req.repository_password.len() < 8 {
            return Err(invalid("the repository password needs at least 8 characters"));
        }
        // the password is the repository's key: a saved job keeps it (a new one would not
        // open the repository its snapshots are in)
        if !creating && !sec.repository_password.is_empty() && sec.repository_password != req.repository_password {
            return Err(invalid(
                "the repository password of a saved job cannot change: it is the key of the repository's snapshots (create a new job for another repository)",
            ));
        }
        sec.repository_password = req.repository_password.clone();
    } else if (creating && from_repository.is_none()) || sec.repository_password.is_empty() {
        let pw = generate_password().map_err(Error::internal)?;
        sec.repository_password = pw.clone();
        generated = Some(pw);
    }
    if !req.secrets.password.is_empty() {
        sec.password = req.secrets.password.clone();
    }
    if !req.secrets.rclone_config.is_empty() {
        sec.rclone_config = req.secrets.rclone_config.clone();
    }
    match &job.destination {
        Destination::Sftp { host, port, .. } => {
            if let Some(k) = take_key(s, &job.ssh_public_key) {
                sec.ssh_private_key = k;
            }
            if sec.ssh_private_key.is_empty() {
                return Err(invalid("SFTP: generate a key pair first"));
            }
            // the host key the last test of this server saw is pinned (the user compared
            // its fingerprint in the test's message)
            if let Some(k) = take_host_key(s, host, *port) {
                sec.ssh_known_hosts = k;
            }
        }
        _ => {
            sec.ssh_private_key.clear();
            sec.ssh_known_hosts.clear();
        }
    }
    let needs_password = match &job.destination {
        Destination::S3 { .. } | Destination::B2 { .. } => true,
        Destination::Rest { user, .. } => !user.is_empty(),
        _ => false,
    };
    if needs_password && sec.password.is_empty() {
        return Err(invalid("the destination's secret key or password is required"));
    }
    if !matches!(job.destination, Destination::S3 { .. } | Destination::B2 { .. } | Destination::Rest { .. }) {
        sec.password.clear();
    }
    if !matches!(job.destination, Destination::Rclone { .. }) {
        sec.rclone_config.clear();
    }
    Ok((sec, generated))
}

/// The rclone section a `remote:path` destination names (`remote` alone has no section).
fn rclone_section(d: &Destination) -> Option<&str> {
    match d {
        Destination::Rclone { remote } => remote.split_once(':').map(|(s, _)| s),
        _ => None,
    }
}

/// What a changed job keeps of its stored secrets (review L3): the repository password
/// always; the destination's secret only for the same destination; the rclone configuration
/// while the remote (section) name stays, whatever the folder; the SFTP key pair while the
/// public key stays, its pinned host key only for the same server and port.
fn kept_secrets(old: &BackupJob, new: &BackupJob, prev: JobSecrets) -> JobSecrets {
    let same = old.destination == new.destination;
    let mut keep = JobSecrets {
        repository_password: prev.repository_password,
        ..Default::default()
    };
    if same {
        keep.password = prev.password;
    }
    if same || rclone_section(&old.destination).is_some_and(|s| Some(s) == rclone_section(&new.destination)) {
        keep.rclone_config = prev.rclone_config;
    }
    if let (Destination::Sftp { host: h1, port: p1, .. }, Destination::Sftp { host: h2, port: p2, .. }) =
        (&old.destination, &new.destination)
    {
        if old.ssh_public_key == new.ssh_public_key {
            keep.ssh_private_key = prev.ssh_private_key;
        }
        if h1.eq_ignore_ascii_case(h2) && p1 == p2 {
            keep.ssh_known_hosts = prev.ssh_known_hosts;
        }
    }
    keep
}

// ---- views ----

fn strip(mut j: BackupJob) -> BackupJob {
    j.sealed = None;
    j
}

fn job_views(
    s: &ResticSvc,
    owner: &str,
    rt: &crate::protection::Runtime,
) -> Res<Vec<BackupJobView>> {
    let p = &s.prot;
    let c = &p.ops.config;
    let (eff, cur, _): (BackupConfig, BackupConfig, _) = docs(c, owner, BACKUP_KEY)?;
    let (sched, _, applied_sched): (SchedulerConfig, SchedulerConfig, Option<SchedulerConfig>) =
        docs(c, owner, SCHEDULER_KEY)?;
    let latest = p.history.latest().map_err(Error::internal)?;
    let view = |j: &BackupJob, pending| {
        let tid = task_id_of(&j.name);
        let task = sched.tasks.iter().find(|t| t.id == tid);
        let applied = applied_sched
            .as_ref()
            .is_some_and(|a| a.tasks.iter().any(|t| t.id == tid));
        let sec = unseal(s, j).unwrap_or_default();
        let status = status::read(&p.state_dir, &j.name);
        BackupJobView {
            effective: eff.defaults.with(&j.overrides),
            coverage: rynas_backup::verify::coverage(&j.maintenance, &status, rynas_tasks::now_ms()),
            schedule: task.map(|t| t.trigger.clone()),
            enabled: task.is_some_and(|t| t.enabled),
            notify: task.map(|t| t.notify),
            next_run_ms: if applied && task.is_some_and(|t| t.enabled) {
                let timer = timer_name(&tid);
                rt.timers
                    .iter()
                    .find(|t| t.unit == timer)
                    .and_then(|t| t.next_ms)
            } else {
                None
            },
            last_run: latest.get(&tid).cloned(),
            running_task: s.running_task(&j.name).filter(|t| !t.is_empty()),
            status,
            task_id: tid,
            pending,
            has_destination_secret: !sec.password.is_empty(),
            has_rclone_config: !sec.rclone_config.is_empty(),
            // B3 (package A): the cloud drive of the sealed rclone configuration
            cloud_provider: cloud::provider_of(&sec),
            // issue #114: the bound drive (plugged now, the last plug-in's outcome)
            drive: removable::binding_of(j).map(|b| match removable::usb() {
                Some(u) => u.view(&j.name, b),
                None => DriveView { state: removable::read_state(&p.state_dir, &j.name), ..Default::default() },
            }),
            job: strip(j.clone()),
        }
    };
    let mut out: Vec<_> = eff
        .jobs
        .iter()
        .map(|j| view(j, pending_op(Some(j), cur.jobs.iter().find(|x| x.name == j.name))))
        .collect();
    for j in cur.jobs.iter().filter(|j| !eff.jobs.iter().any(|x| x.name == j.name)) {
        out.push(view(j, pending_op(None, Some(j))));
    }
    Ok(out)
}

async fn job_view(s: &Arc<ResticSvc>, owner: String, name: String) -> Res<BackupJobView> {
    let rt = s.prot.runtime().await;
    let s2 = s.clone();
    blocking(&s.prot, move |_| {
        job_views(&s2, &owner, &rt)?
            .into_iter()
            .find(|v| v.job.name == name)
            .ok_or_else(|| not_found(format!("backup job {name}")))
    })
    .await
}

async fn jobs(State(st): State<RsState>, h: HeaderMap) -> Res<Json<Vec<BackupJobView>>> {
    let (s, owner) = (svc(&st)?, user(&h)?);
    let rt = s.prot.runtime().await;
    let s2 = s.clone();
    Ok(Json(
        blocking(&s.prot, move |_| {
            sweep(&s2);
            job_views(&s2, &owner, &rt)
        })
        .await?,
    ))
}

async fn job_get(
    State(st): State<RsState>,
    h: HeaderMap,
    Path(name): Path<String>,
) -> Res<Json<BackupJobView>> {
    let (s, owner) = (svc(&st)?, user(&h)?);
    check_name(&name)?;
    Ok(Json(job_view(&s, owner, name).await?))
}

// ---- create, change, delete ----

fn default_schedule() -> TaskTrigger {
    TaskTrigger::Calendar {
        on_calendar: "*-*-* 02:00:00".into(),
        cron: None,
        persistent: true,
        randomized_delay_s: 600,
    }
}

fn job_task(
    p: &Protection,
    owner: &str,
    job: &BackupJob,
    schedule: TaskTrigger,
    enabled: bool,
    notify: NotifyPolicy,
) -> Res<ScheduledTask> {
    check_task(
        p,
        owner,
        ScheduledTask {
            id: task_id_of(&job.name),
            name: format!("Backup {}", job.name),
            description: String::new(),
            enabled,
            action: TaskAction::Backup {
                job: job.name.clone(),
            },
            trigger: schedule,
            timeout_s: None,
            nice: None,
            io_weight: None,
            notify,
            notify_output: false,
            owner: Default::default(),
            // B1: the job's automatic retry (package D)
            policy: alerts::task_policy(job),
        },
        None,
    )
}

/// Shares named by the job must exist (in the session user's view).
fn check_sources(p: &Protection, owner: &str, job: &BackupJob) -> Res<()> {
    let (shares, _, _): (SharesConfig, SharesConfig, _) = docs(&p.ops.config, owner, SHARES_KEY)?;
    for src in &job.sources {
        if let BackupSource::Share { name } = src
            && !shares.shares.iter().any(|s| &s.name == name)
        {
            return Err(invalid(format!("there is no share {name}")));
        }
    }
    Ok(())
}

fn save(p: &Protection, owner: &str, b: &BackupConfig, sched: &SchedulerConfig) -> Res<()> {
    let c = &p.ops.config;
    stage(c, owner, BACKUP_KEY, b)?;
    stage(c, owner, SCHEDULER_KEY, sched)?;
    // a job and its task go live together
    c.stage_group(owner, &[BACKUP_KEY, SCHEDULER_KEY], false)?;
    Ok(())
}

async fn job_create(
    State(st): State<RsState>,
    h: HeaderMap,
    body: Result<Json<BackupJobRequest>, JsonRejection>,
) -> Res<Response> {
    let (s, owner) = (svc(&st)?, user(&h)?);
    let req = json_body(body)?;
    let (o, s2) = (owner.clone(), s.clone());
    let (name, generated) = blocking(&s.prot, move |p| {
        let c = &p.ops.config;
        let (mut b, _, _): (BackupConfig, BackupConfig, _) = docs(c, &o, BACKUP_KEY)?;
        let (mut sched, _, _): (SchedulerConfig, SchedulerConfig, _) = docs(c, &o, SCHEDULER_KEY)?;
        let mut job = req.job.clone();
        // shape first (without secrets), then the secrets
        job.sealed = Some("-".into());
        // only `…/adopt` makes a re-attached job
        job.adoption = None;
        let mut job = normalize_job(job).map_err(invalid)?;
        if b.jobs.iter().any(|j| j.name == job.name) {
            return Err(conflict(
                error_codes::ALREADY_EXISTS,
                format!("backup job {} already exists", job.name),
            ));
        }
        let tid = task_id_of(&job.name);
        if sched.tasks.iter().any(|t| t.id == tid) {
            return Err(conflict(
                error_codes::ALREADY_EXISTS,
                format!("scheduler task {tid} already exists"),
            ));
        }
        check_sources(p, &o, &job)?;
        let (sec, generated) = merge_secrets(&s2, &o, &job, JobSecrets::default(), &req, true)?;
        job.sealed = Some(seal(&s2, &sec)?);
        let task = job_task(
            p,
            &o,
            &job,
            req.schedule.clone().unwrap_or_else(default_schedule),
            req.enabled.unwrap_or(true),
            req.notify.unwrap_or(NotifyPolicy::OnFailure),
        )?;
        b.jobs.push(job.clone());
        sched.tasks.push(task);
        save(p, &o, &b, &sched)?;
        Ok((job.name, generated))
    })
    .await?;
    audit(&owner, &format!("job {name} created"));
    let view = job_view(&s, owner, name.clone()).await?;
    Ok(created(
        "/api/v1/backup/restic/jobs",
        &name,
        BackupJobCreated {
            view,
            repository_password: generated,
        },
    ))
}

async fn job_put(
    State(st): State<RsState>,
    h: HeaderMap,
    Path(name): Path<String>,
    body: Result<Json<BackupJobRequest>, JsonRejection>,
) -> Res<Json<BackupJobView>> {
    let (s, owner) = (svc(&st)?, user(&h)?);
    check_name(&name)?;
    let mut req = json_body(body)?;
    if req.job.name.is_empty() {
        req.job.name = name.clone();
    }
    if req.job.name != name {
        return Err(invalid("the job name cannot change"));
    }
    let (o, n, s2) = (owner.clone(), name.clone(), s.clone());
    blocking(&s.prot, move |p| {
        let c = &p.ops.config;
        let (mut b, _, _): (BackupConfig, BackupConfig, _) = docs(c, &o, BACKUP_KEY)?;
        let (mut sched, _, _): (SchedulerConfig, SchedulerConfig, _) = docs(c, &o, SCHEDULER_KEY)?;
        let old = b
            .jobs
            .iter()
            .find(|j| j.name == n)
            .cloned()
            .ok_or_else(|| not_found(format!("backup job {n}")))?;
        let mut job = req.job.clone();
        job.sealed = Some("-".into());
        // the re-attach id stays the job's own (its pending adoption follows it)
        job.adoption = old.adoption.clone();
        let mut job = normalize_job(job).map_err(invalid)?;
        check_sources(p, &o, &job)?;
        // with the secrets workers changed since (a refreshed rclone token)
        let prev = unseal_job(&s2, &old)?;
        let prev = kept_secrets(&old, &job, prev);
        let (sec, _) = merge_secrets(&s2, &o, &job, prev, &req, false)?;
        job.sealed = Some(seal(&s2, &sec)?);
        let tid = task_id_of(&n);
        let cur = sched.tasks.iter().find(|t| t.id == tid).cloned();
        let task = job_task(
            p,
            &o,
            &job,
            req.schedule
                .clone()
                .or_else(|| cur.as_ref().map(|t| t.trigger.clone()))
                .unwrap_or_else(default_schedule),
            req.enabled.or(cur.as_ref().map(|t| t.enabled)).unwrap_or(true),
            req.notify
                .or(cur.as_ref().map(|t| t.notify))
                .unwrap_or(NotifyPolicy::OnFailure),
        )?;
        for j in &mut b.jobs {
            if j.name == n {
                *j = job.clone();
            }
        }
        sched.tasks.retain(|t| t.id != tid);
        sched.tasks.push(task);
        save(p, &o, &b, &sched)
    })
    .await?;
    audit(&owner, &format!("job {name} changed"));
    Ok(Json(job_view(&s, owner, name).await?))
}

async fn job_delete(
    State(st): State<RsState>,
    h: HeaderMap,
    Path(name): Path<String>,
) -> Res<Json<StagedChanges>> {
    let (s, owner) = (svc(&st)?, user(&h)?);
    check_name(&name)?;
    let (o, n) = (owner.clone(), name.clone());
    blocking(&s.prot, move |p| {
        let c = &p.ops.config;
        let (mut b, _, _): (BackupConfig, BackupConfig, _) = docs(c, &o, BACKUP_KEY)?;
        let (mut sched, _, _): (SchedulerConfig, SchedulerConfig, _) = docs(c, &o, SCHEDULER_KEY)?;
        if !b.jobs.iter().any(|j| j.name == n) {
            return Err(not_found(format!("backup job {n}")));
        }
        b.jobs.retain(|j| j.name != n);
        let tid = task_id_of(&n);
        sched.tasks.retain(|t| t.id != tid);
        save(p, &o, &b, &sched)
    })
    .await?;
    audit(&owner, &format!("job {name} removed (the repository stays)"));
    Ok(Json(StagedChanges { staged: 2 }))
}

// ---- test, keys ----

async fn test(
    State(st): State<RsState>,
    h: HeaderMap,
    body: Result<Json<TestRequest>, JsonRejection>,
) -> Res<Json<TestResult>> {
    let (s, owner) = (svc(&st)?, user(&h)?);
    let req = json_body(body)?;
    let (o, s2) = (owner.clone(), s.clone());
    let (spec, dest) = blocking(&s.prot, move |_| {
        // the destination checked like a job's
        let shape = BackupJob {
            name: "test".into(),
            description: String::new(),
            sources: vec![BackupSource::Config],
            destination: req.destination.clone(),
            retention: Retention::SMART,
            maintenance: Maintenance::default(),
            excludes: vec![],
            use_snapshot: false,
            stop_stacks: vec![],
            bandwidth_kib: 0,
            sealed: Some("-".into()),
            ssh_public_key: String::new(),
            overrides: Default::default(),
            definition: Default::default(),
            adoption: None,
            restore_test: Default::default(),
        };
        let dest = normalize_job(shape).map_err(invalid)?.destination;
        let mut sec = JobSecrets::default();
        if let Some(name) = &req.job {
            let (b, _, _): (BackupConfig, BackupConfig, _) = docs(&s2.prot.ops.config, &o, BACKUP_KEY)?;
            // the stored secrets fill the empty fields only for the very same destination
            // (review L3): never sent to another server
            if let Some(j) = b.jobs.iter().find(|j| &j.name == name) {
                let stored = unseal_job(&s2, j)?;
                if j.destination == dest {
                    sec = stored;
                } else if let (Destination::Sftp { .. }, Destination::Sftp { .. }) = (&j.destination, &dest) {
                    // the job's own key pair, to a server the user names
                    sec.ssh_private_key = stored.ssh_private_key;
                } else if rclone_section(&j.destination).is_some_and(|r| Some(r) == rclone_section(&dest)) {
                    // the same cloud drive, another folder: its configuration (as a change keeps it)
                    sec.rclone_config = stored.rclone_config;
                }
            }
        }
        // B3: an added repository's secrets (package D), a finished cloud sign-in (package A)
        if let Some(r) = repositories::secrets_for(&s2, &req.secrets.from_repository, &dest)? {
            sec = r;
        }
        if let Some(c) = cloud::session_config(&req.secrets.cloud_session, &o)? {
            sec.rclone_config = c;
        }
        if !req.secrets.password.is_empty() && req_public_key(&req).is_none() {
            sec.password = req.secrets.password.clone();
        }
        if !req.secrets.rclone_config.is_empty() {
            sec.rclone_config = req.secrets.rclone_config.clone();
        }
        if !req.repository_password.is_empty() {
            sec.repository_password = req.repository_password.clone();
        }
        if let Destination::Sftp { .. } = dest {
            let k = s2.keys.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(pk) = req_public_key(&req)
                && let Some((private, _)) = k.get(pk)
            {
                sec.ssh_private_key = private.clone();
            }
        }
        if let Destination::Local { path } = &dest
            && !s2.dry
        {
            check_local_destination(path, &mountinfo()).map_err(invalid)?;
        }
        Ok((repo_spec(&dest, &sec, 0), dest))
    })
    .await?;
    let wreq = WorkerRequest {
        repo: spec,
        op: WorkerOp::Test,
        cache_dir: None,
    };
    let limits = Limits {
        timeout: Some(READ_TIMEOUT),
        ..Default::default()
    };
    let r = run_worker(&s.launch, "test", &wreq, &CancellationToken::new(), &limits, |_| {}).await;
    Ok(Json(match r {
        Ok(WorkerEvent::Test {
            outcome,
            snapshots,
            host_key,
        }) => {
            let mut message = String::new();
            let mut host_key_fingerprints = None;
            if let (Destination::Sftp { host, port, .. }, Some(k)) = (&dest, host_key) {
                let fp = tokio::task::spawn_blocking({
                    let k = k.clone();
                    move || fingerprints(&k)
                })
                .await
                .unwrap_or_default();
                message = format!(
                    "server host key {fp}: compare it with the server's own; saving the job pins it"
                );
                host_key_fingerprints = Some(fp);
                let mut seen = s.host_keys.lock().unwrap_or_else(|p| p.into_inner());
                seen.retain(|_, (_, at)| at.elapsed() < KEY_TTL);
                seen.insert(format!("{host}:{port}"), (k, Instant::now()));
            }
            TestResult {
                outcome,
                message,
                snapshots,
                host_key_fingerprints,
            }
        }
        Ok(_) => TestResult {
            outcome: TestOutcome::Failed,
            message: "unexpected answer".into(),
            snapshots: None,
            host_key_fingerprints: None,
        },
        Err(e) => TestResult {
            outcome: TestOutcome::Failed,
            message: e,
            snapshots: None,
            host_key_fingerprints: None,
        },
    }))
}

/// `/proc/self/mountinfo`.
fn mountinfo() -> String {
    std::fs::read_to_string("/proc/self/mountinfo").unwrap_or_default()
}

/// The mount point holding `path` (the longest mount point that is a prefix of it).
fn mount_point_of(path: &str, mountinfo: &str) -> String {
    rynas_storage::mounts::parse_mountinfo(mountinfo)
        .into_iter()
        .map(|m| m.mountpoint)
        .filter(|mp| mp == "/" || path == mp || path.starts_with(&format!("{mp}/")))
        .max_by_key(String::len)
        .unwrap_or_else(|| "/".into())
}

/// Logged by each run of a job whose local destination is in the system volume, when that is
/// on the system disk.
const SAME_DISK_WARNING: &str = "the destination is on the system disk: the snapshots protect against deleted or encrypted files, not against a failure of that disk; keep another copy elsewhere";

/// A local destination must be on a mounted disk or volume, never elsewhere on the system
/// disk (an unplugged USB disk leaves an empty folder there): review M6. The system volume's
/// folder is a volume chosen on purpose (D-ROOTVOL): allowed, with [`SAME_DISK_WARNING`].
fn check_local_destination(path: &str, mountinfo: &str) -> Result<(), String> {
    if crate::places::in_system_dir(path) && crate::places::root_is_disk(mountinfo) {
        return Ok(());
    }
    if mount_point_of(path, mountinfo) == "/" {
        return Err(format!(
            "{path} is on the system disk: is the backup disk mounted? (a local destination must be on a mounted disk or volume)"
        ));
    }
    Ok(())
}

/// A test of an SFTP destination names its key by the public key, in `secrets.password`
/// (never a secret there: the public half).
fn req_public_key(req: &TestRequest) -> Option<&str> {
    let k = req.secrets.password.trim();
    k.starts_with("ssh-").then_some(k)
}

async fn ssh_key(State(st): State<RsState>, h: HeaderMap) -> Res<Json<SshKeyCreated>> {
    let (s, owner) = (svc(&st)?, user(&h)?);
    let (private, public) = tokio::task::spawn_blocking(generate_ssh_key)
        .await
        .map_err(Error::internal)?
        .map_err(Error::internal)?;
    let id: String = public
        .split_whitespace()
        .nth(1)
        .unwrap_or_default()
        .chars()
        .rev()
        .take(12)
        .collect();
    {
        let mut k = s.keys.lock().unwrap_or_else(|p| p.into_inner());
        // pairs no job took in time go: a private key never waits in memory for good
        k.retain(|_, (_, at)| at.elapsed() < KEY_TTL);
        k.insert(public.clone(), (private, Instant::now()));
    }
    audit(&owner, "SSH key generated");
    Ok(Json(SshKeyCreated {
        public_key: public,
        key_id: id,
    }))
}

/// A new ed25519 key pair with `ssh-keygen` (private OpenSSH text, public line).
fn generate_ssh_key() -> Result<(String, String), String> {
    let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
    let path = dir.path().join("key");
    let host = std::fs::read_to_string("/proc/sys/kernel/hostname").unwrap_or_default();
    let out = std::process::Command::new("ssh-keygen")
        .args(["-q", "-t", "ed25519", "-N", "", "-C"])
        .arg(format!("rynas-backup@{}", host.trim()))
        .arg("-f")
        .arg(&path)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .output()
        .map_err(|e| format!("ssh-keygen: {e} (is openssh-client installed?)"))?;
    if !out.status.success() {
        return Err(format!(
            "ssh-keygen: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    let private = std::fs::read_to_string(&path).map_err(|e| e.to_string())?;
    let public = std::fs::read_to_string(path.with_extension("pub")).map_err(|e| e.to_string())?;
    Ok((private, public.trim().to_string()))
}

// ---- running ----

/// The applied job and its secrets (only applied jobs run).
fn applied_job(s: &ResticSvc, name: &str) -> Res<(BackupJob, JobSecrets)> {
    let b: BackupConfig = from_value(s.prot.ops.config.applied(BACKUP_KEY)?)?;
    let job = b
        .jobs
        .into_iter()
        .find(|j| j.name == name)
        .ok_or_else(|| not_found(format!("applied backup job {name}")))?;
    let sec = unseal_job(s, &job)?;
    Ok((job, sec))
}

/// The reservation of a repository; dropping it frees the repository if it is still ours.
struct Busy {
    svc: Arc<ResticSvc>,
    key: String,
    token: u64,
}

impl Drop for Busy {
    fn drop(&mut self) {
        let mut r = self.svc.running.lock().unwrap_or_else(|p| p.into_inner());
        release(&mut r, &self.key, self.token);
    }
}

/// Takes `key` for `job` unless another operation holds it (checked and taken under one
/// lock: two requests can never both get it).
fn try_reserve(r: &mut HashMap<String, Slot>, key: &str, job: &str, token: u64) -> Result<(), String> {
    if let Some(slot) = r.get(key) {
        let who = if slot.job == job {
            format!("backup job {job} is busy")
        } else {
            format!("the repository of backup job {job} is in use by job {}", slot.job)
        };
        let task = if slot.task.is_empty() { String::new() } else { format!(" (task {})", slot.task) };
        return Err(format!("{who}{task}"));
    }
    r.insert(
        key.to_string(),
        Slot {
            job: job.to_string(),
            task: String::new(),
            token,
        },
    );
    Ok(())
}

/// Frees `key` only for the reservation that took it.
fn release(r: &mut HashMap<String, Slot>, key: &str, token: u64) {
    if r.get(key).is_some_and(|s| s.token == token) {
        r.remove(key);
    }
}

/// Reserves the repository of `job` (its normalized key: two jobs on one repository share
/// it) for one worker operation, under the lock (review M4, L1).
fn reserve(s: &Arc<ResticSvc>, job: &BackupJob) -> Res<Busy> {
    let key = repo_key(&job.destination);
    let token = TOKEN.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let mut r = s.running.lock().unwrap_or_else(|p| p.into_inner());
    try_reserve(&mut r, &key, &job.name, token).map_err(|e| conflict(error_codes::BUSY, e))?;
    Ok(Busy {
        svc: s.clone(),
        key,
        token,
    })
}

/// Starts a task that holds the job's repository for its whole run, and one of the
/// [`MAX_WORKERS`] worker slots while it works.
fn spawn_locked<F, Fut>(s: &Arc<ResticSvc>, kind: &str, who: &str, job: &BackupJob, f: F) -> Res<String>
where
    F: FnOnce(TaskCtx) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = Result<(), String>> + Send + 'static,
{
    let busy = reserve(s, job)?;
    let (key, token) = (busy.key.clone(), busy.token);
    let workers = s.workers.clone();
    // issue #114: the job whose drive a run was announced for
    let run_of = (kind == "backup.run").then(|| job.name.clone());
    // on an error the closure (and the reservation in it) is dropped: the slot is freed
    let id = s.prot.ops.tasks.spawn(kind, who, move |ctx| async move {
        let _busy = busy;
        let _permit = match workers.clone().try_acquire_owned() {
            Ok(p) => p,
            Err(_) => {
                ctx.log("waiting for another backup operation to finish");
                tokio::select! {
                    p = workers.acquire_owned() => p.map_err(|e| e.to_string())?,
                    _ = ctx.token().cancelled() => {
                        // the run never begins, so it never gives its plugged drive back
                        // itself: each later plug-in would find the job still running
                        if let Some(job) = run_of
                            && let Some(usb) = removable::usb()
                        {
                            usb.end(&job, rynas_backup::removable::JobEnd::Interrupted, &ctx).await;
                            usb.take_unplugged(&job);
                        }
                        return Err("cancelled".into());
                    }
                }
            }
        };
        f(ctx).await
    })?;
    let mut r = s.running.lock().unwrap_or_else(|p| p.into_inner());
    if let Some(slot) = r.get_mut(&key)
        && slot.token == token
    {
        slot.task = id.clone();
    }
    Ok(id)
}

/// Worker events → the task's log and progress.
fn follow(ctx: &TaskCtx) -> impl FnMut(&WorkerEvent) + '_ {
    let mut last_step = String::new();
    move |ev| match ev {
        WorkerEvent::Step { title } if *title != last_step => {
            ctx.log(title);
            last_step = title.clone();
        }
        WorkerEvent::Log { text } => ctx.log(text),
        WorkerEvent::Progress { done, total, .. } if *total > 0 => {
            ctx.progress(((done.saturating_mul(100)) / total).min(99) as u8);
        }
        WorkerEvent::BackedUp { snapshot } => ctx.log(&format!(
            "snapshot {} of {}: {} files, {} read, {} new",
            short(&snapshot.id),
            snapshot.paths.join(", "),
            snapshot.files.unwrap_or(0),
            bytes(snapshot.bytes.unwrap_or(0)),
            bytes(snapshot.added_bytes.unwrap_or(0)),
        )),
        _ => {}
    }
}

fn short(id: &str) -> &str {
    id.get(..8).unwrap_or(id)
}

fn bytes(n: u64) -> String {
    rynas_api_types::units::human_bytes(n)
}

/// The removable drives a worker writes to (a local repository, a restore's folder): not
/// unmounted nor powered off until dropped.
fn hold_written(s: &ResticSvc, req: &WorkerRequest) -> Result<Vec<crate::removable::DriveWrites>, String> {
    let mut held = Vec::new();
    if let Some(r) = s.prot.ops.removable.get() {
        for p in rynas_backup::runner::write_paths(req) {
            held.extend(r.hold_writing(&p)?);
        }
    }
    Ok(held)
}

async fn op(
    s: &ResticSvc,
    job: &BackupJob,
    spec: &RepoSpec,
    op: WorkerOp,
    ctx: &TaskCtx,
) -> Result<WorkerEvent, String> {
    op_in(s, job, spec, op, ctx, None).await
}

/// [`op`] in the unit `unit` (recorded by the caller before the start).
async fn op_in(
    s: &ResticSvc,
    job: &BackupJob,
    spec: &RepoSpec,
    op: WorkerOp,
    ctx: &TaskCtx,
    unit: Option<String>,
) -> Result<WorkerEvent, String> {
    let req = s.request(&job.name, spec.clone(), op);
    let limits = Limits {
        stall: Some(STALL),
        unit,
        ..Default::default()
    };
    let held = hold_written(s, &req)?;
    let mut changed = Vec::new();
    let mut f = follow(ctx);
    // forget, prune, check, restore: the kept browser answers go before and after
    repo_changed(job);
    let r = run_worker(&s.launch, &job.name, &req, ctx.token(), &limits, |ev| {
        if let WorkerEvent::SecretChanged { name, content } = ev {
            changed.push((name.clone(), content.clone()));
        }
        f(ev)
    })
    .await;
    drop(held);
    repo_changed(job);
    store_changed(s, job, &changed, Some(ctx));
    r
}

/// The job's snapshots as this NAS sees them: its tag, and this NAS' snapshots by machine tag
/// or (from before machine tags) by host (review M5, M8). Waits for the start-up look-up of
/// the hosts of an upgraded NAS ([`settle_identity`]).
async fn scope_of(s: &ResticSvc, job: &str) -> SnapshotScope {
    let mut rx = s.settled.subscribe();
    let _ = rx.wait_for(|v| *v).await;
    s.identity().scope(job)
}

/// Who this NAS is in the snapshots of its backups, kept in
/// `<state>/backup/snapshot-identity` (no extension: never taken for a job's status) and
/// recorded when the service starts, before any rename can apply:
/// - `host`: the host name its snapshots record and that `latest`, lists and retention look
///   for in snapshots without a machine tag, so a renamed NAS still finds its snapshots (a
///   new host would hide them, start every source without a parent and never prune them);
/// - `machine`: its machine tag, put on every new snapshot: two NAS called the same that
///   share a repository never share lists, parents nor retention groups;
/// - `legacy`: it backed up before machine tags (an upgrade), so the snapshots without a
///   machine tag and with `host` are its own; a new install leaves them to their writer;
/// - `jobs`: a job whose earlier snapshots record another host (the NAS was renamed outside
///   rynas before the upgrade), found in the repository at the first start.
#[derive(Debug, Clone, PartialEq, Default, serde::Serialize, Deserialize)]
pub struct SnapshotIdentity {
    pub host: String,
    pub machine: String,
    #[serde(default)]
    pub legacy: bool,
    #[serde(default)]
    pub jobs: std::collections::BTreeMap<String, String>,
    /// Jobs whose snapshot host is still to be looked up in their repository.
    #[serde(default)]
    pub probe: Vec<String>,
    /// B3 (package D): jobs re-attached with `continue_history`: the old NAS' machine tag
    /// (and its host in `jobs`), which the job's scope and its new versions carry from then
    /// on. Removed with the job.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub machines: std::collections::BTreeMap<String, String>,
}

const IDENTITY_FILE: &str = "snapshot-identity";

impl SnapshotIdentity {
    fn host_of(&self, job: &str) -> &str {
        self.jobs.get(job).map(String::as_str).unwrap_or(&self.host)
    }

    fn scope(&self, job: &str) -> SnapshotScope {
        SnapshotScope {
            tag: job_tag(job),
            host: self.host_of(job).to_string(),
            machine: self.machines.get(job).unwrap_or(&self.machine).clone(),
            legacy: self.legacy,
        }
    }

    fn save(&self, state_dir: &FsPath) -> std::io::Result<()> {
        let dir = status::dir(state_dir);
        std::fs::create_dir_all(&dir)?;
        let p = dir.join(IDENTITY_FILE);
        let tmp = p.with_extension("tmp");
        std::fs::write(&tmp, serde_json::to_vec_pretty(self).map_err(std::io::Error::other)?)?;
        std::fs::rename(&tmp, &p)
    }
}

fn host_text_ok(t: &str) -> bool {
    !t.is_empty() && t.len() <= 255 && !t.chars().any(char::is_control)
}

/// The machine tag of this NAS: derived from `/etc/machine-id` (hashed, the id itself never
/// leaves the machine), random when there is none.
fn machine_tag(machine_id: Option<&str>) -> String {
    use sha2::Digest;
    let bytes: Vec<u8> = match machine_id.map(str::trim).filter(|m| !m.is_empty()) {
        Some(m) => sha2::Sha256::digest(format!("rynas snapshot owner\n{m}"))[..8].to_vec(),
        None => {
            let mut b = [0u8; 8];
            let _ = getrandom::fill(&mut b);
            b.to_vec()
        }
    };
    let id: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    format!("{MACHINE_TAG_PREFIX}{id}")
}

/// The identity recorded in `state_dir`, or a new one recorded now with the running host
/// name `running` (the host name of an earlier rynasd's `snapshot-host` when there is one).
/// An install with backup jobs already (an upgrade) owns the snapshots without machine tag
/// and looks up the host of each job that ran in its repository ([`settle_identity`]).
pub fn load_identity(state_dir: &FsPath, running: &str, machine_id: Option<&str>) -> SnapshotIdentity {
    let dir = status::dir(state_dir);
    let p = dir.join(IDENTITY_FILE);
    if let Ok(t) = std::fs::read_to_string(&p)
        && let Ok(id) = serde_json::from_str::<SnapshotIdentity>(&t)
        && host_text_ok(&id.host)
        && id.machine.starts_with(MACHINE_TAG_PREFIX)
    {
        return id;
    }
    let earlier = std::fs::read_to_string(dir.join("snapshot-host"))
        .ok()
        .map(|t| t.trim().to_string())
        .filter(|t| host_text_ok(t));
    let (mut ran, mut known) = (Vec::new(), false);
    for e in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
        let n = e.file_name().to_string_lossy().into_owned();
        let Some((job, ext)) = n.rsplit_once('.') else { continue };
        if !rynas_backup::valid_job_name(job) {
            continue;
        }
        match ext {
            "json" => {
                known = true;
                ran.push(job.to_string());
            }
            "secrets" => known = true,
            _ => {}
        }
    }
    ran.sort();
    let id = SnapshotIdentity {
        // the earlier record already holds the host its snapshots carry: nothing to look up
        probe: if earlier.is_some() { Vec::new() } else { ran },
        legacy: earlier.is_some() || known,
        host: earlier.unwrap_or_else(|| running.to_string()),
        machine: machine_tag(machine_id),
        jobs: Default::default(),
        machines: Default::default(),
    };
    if let Err(e) = id.save(state_dir) {
        tracing::warn!("backup: {}: {e}", p.display());
    }
    id
}

/// The host to keep for a job of an upgraded NAS, from its repository's snapshots of the
/// job's tag (`list`): the host they all carry when none carries `ours` (the NAS was renamed
/// before machine tags), else none (ours, or several writers: left as is).
fn adopted_host(list: &[SnapshotEntry], ours: &str) -> Option<String> {
    let legacy: Vec<&SnapshotEntry> = list
        .iter()
        .filter(|s| !s.tags.iter().any(|t| t.starts_with(MACHINE_TAG_PREFIX)))
        .collect();
    let first = legacy.first()?;
    (legacy.iter().all(|s| s.hostname == first.hostname) && first.hostname != ours && host_text_ok(&first.hostname))
        .then(|| first.hostname.clone())
}

/// After the first start of an upgraded NAS: for each job that ran, the host its snapshots
/// carry ([`adopted_host`]), read from its repository; then the scopes are released
/// ([`scope_of`]). A repository that cannot be read keeps the recorded host.
async fn settle_identity(s: &Arc<ResticSvc>) {
    let probe = s.identity().probe;
    for name in probe {
        let found = async {
            let (job, sec) = {
                let (s2, n) = (s.clone(), name.clone());
                blocking(&s.prot, move |_| applied_job(&s2, &n)).await.map_err(|e| e.2)?
            };
            let ours = s.identity().host;
            let scope = SnapshotScope { tag: job_tag(&name), ..Default::default() };
            let req = s.request(&name, repo_spec(&job.destination, &sec, job.bandwidth_kib), WorkerOp::Snapshots { scope: Some(scope) });
            let limits = Limits { timeout: Some(READ_TIMEOUT), ..Default::default() };
            match run_worker(&s.launch, &name, &req, &CancellationToken::new(), &limits, |_| {}).await? {
                WorkerEvent::Snapshots { list } => Ok::<_, String>(adopted_host(&list, &ours)),
                _ => Err("unexpected answer".into()),
            }
        }
        .await;
        let mut id = s.identity.lock().unwrap_or_else(|p| p.into_inner());
        match found {
            Ok(Some(h)) => {
                tracing::warn!(target: "rynas::audit", "backup {name}: its snapshots carry the host name {h}: kept for the job");
                id.jobs.insert(name.clone(), h);
            }
            Ok(None) => {}
            Err(e) => tracing::warn!("backup {name}: the host of its snapshots was not read: {e}"),
        }
        id.probe.retain(|j| *j != name);
        if let Err(e) = id.save(&s.prot.state_dir) {
            tracing::warn!("backup: snapshot identity: {e}");
        }
    }
    s.settled.send_replace(true);
}

pub fn spawn_run(who: &str, job: &str) -> Res<String> {
    let s = SVC
        .get()
        .cloned()
        .ok_or_else(|| Error::internal("backups are not enabled in this rynasd"))?;
    let (j, sec) = applied_job(&s, job)?;
    // B1: a job whose check found errors only restores (package B)
    verify::refuse_if_restore_only(&s.prot.state_dir, job)?;
    // B3: a re-attached job runs once confirmed (package D)
    repositories::refuse_if_unconfirmed(&s.prot.state_dir, job)?;
    let s2 = s.clone();
    spawn_locked(&s, "backup.run", who, &j.clone(), move |ctx| async move {
        let mut warnings = Vec::new();
        let started_ms = rynas_tasks::now_ms();
        let mut written = Vec::new();
        let res = run_job(&s2, &j, &sec, &ctx, &mut warnings, &mut written).await;
        // issue #114: a run that failed before its drive was given back gives it back now
        // (the session's end: signal, notification, no eject after a failure)
        let unplugged = match removable::binding_of(&j).and(removable::usb()) {
            Some(usb) => {
                usb.end(&j.name, removable::job_end(&res, &ctx), &ctx).await;
                usb.take_unplugged(&j.name)
            }
            None => false,
        };
        // the run's own fields were set as it went
        let mut cur = status::read(&s2.prot.state_dir, &j.name);
        cur.last_end_ms = Some(rynas_tasks::now_ms());
        cur.last_warnings = warnings;
        match &res {
            // issue #114: the drive went away during the run (which was cancelled for it)
            Err(_) if unplugged => {
                cur.last_error = Some("interrupted: the drive was unplugged during the run".into());
                cur.interrupted = false;
            }
            Ok(()) => {
                cur.last_ok_ms = cur.last_end_ms;
                cur.last_error = None;
                cur.interrupted = false;
            }
            // a cancel is neither a success nor a failure (as for the task itself): the
            // last result stays as it was
            Err(_) if ctx.is_cancelled() => ctx.log("backup cancelled"),
            Err(e) => {
                let e = rynas_api_types::backup::redact_secrets(e, &sec.values());
                cur.last_error = Some(e.chars().take(500).collect());
                cur.interrupted = false;
            }
        }
        let _ = status::write(&s2.prot.state_dir, &j.name, &cur);
        // B1: the run's statistics (package C), then its alerts (package D); a cancel is
        // not a run
        if !ctx.is_cancelled() {
            let shown = res.as_ref().map(|_| ()).map_err(|e| rynas_api_types::backup::redact_secrets(e, &sec.values()));
            if let Some(run) = stats::record(&s2, &j.name, started_ms, &written, &shown) {
                alerts::after_run(&s2, &j, &run, &ctx).await;
            }
        }
        res.map_err(|e| rynas_api_types::backup::redact_secrets(&e, &sec.values()))
    })
}

/// The folders a backup job reads (its shares and folders; not the configuration export):
/// the volumes its runs claim in the scheduler's queue (S4). Empty when the job is unknown.
pub fn job_source_paths(job: &str) -> Vec<String> {
    let Some(s) = SVC.get().cloned() else {
        return Vec::new();
    };
    let Ok((j, _)) = applied_job(&s, job) else {
        return Vec::new();
    };
    let mut paths: Vec<String> = source_paths(&s, &j)
        .unwrap_or_default()
        .into_iter()
        .filter(|(_, sp)| sp.is_none())
        .map(|(p, _)| p)
        .collect();
    // B2: the folders of the job's apps
    paths.extend(apps::claim_paths(&s, &j));
    paths
}

/// A temporary snapshot to delete at the end.
struct TempSnap {
    parent: PathBuf,
    name: String,
}

fn hostname() -> String {
    std::fs::read_to_string("/proc/sys/kernel/hostname")
        .map(|h| h.trim().to_string())
        .unwrap_or_else(|_| "rynas".into())
}

/// What is read for the folder `path`: an encrypted folder (D-CRYPT E1) is backed up as its
/// ciphertext directory `<place>/.rynas-crypt/<name>` (with `gocryptfs.conf` and the key
/// check), so the backup stays encrypted whether the folder is locked or not; restoring needs
/// the password or the recovery key. Its mount point is never read: locked it is an empty
/// folder, and an empty snapshot would let the retention expire the real ones. Without its
/// ciphertext the source fails.
fn backup_path(path: &str, encrypted: bool) -> Result<String, String> {
    use rynas_services::crypt;
    let cipher = crypt::cipher_dir(path);
    let has_conf = |c: &str| FsPath::new(c).join(crypt::CONF).is_file();
    if !encrypted && !cipher.as_deref().is_some_and(has_conf) {
        return Ok(path.to_string());
    }
    match cipher {
        Some(c) if has_conf(&c) => Ok(c),
        Some(c) => Err(format!(
            "{path} is an encrypted folder but its encrypted data ({c}/{}) is missing: not backed up",
            crypt::CONF
        )),
        None => Err(format!("{path} cannot be an encrypted folder: not backed up")),
    }
}

/// The folder of each source (shares resolved from the applied configuration).
fn source_paths(s: &ResticSvc, job: &BackupJob) -> Result<Vec<(String, Option<BackupSource>)>, String> {
    let shares: SharesConfig = from_value(s.prot.ops.config.applied(SHARES_KEY).map_err(|e| e.to_string())?)
        .map_err(|e| e.2)?;
    let mut out = Vec::new();
    for src in &job.sources {
        match src {
            BackupSource::Share { name } => {
                let sh = shares
                    .shares
                    .iter()
                    .find(|x| &x.name == name)
                    .ok_or_else(|| format!("share {name} is not in the applied configuration"))?;
                out.push((backup_path(&sh.path, sh.encrypted)?, None));
            }
            BackupSource::Folder { path } => out.push((backup_path(path, false)?, None)),
            BackupSource::Config => out.push((String::new(), Some(BackupSource::Config))),
            // B2: an app's folders come from its plan (`apps::AppRun::paths`)
            BackupSource::App(_) => {}
            // issue #114: where the drive is mounted now (a run reads what it prepared)
            BackupSource::Removable(b) => {
                let p = removable::usb()
                    .ok_or("removable drives are not enabled in this rynasd")?
                    .current_path(b)?;
                out.push((p, Some(src.clone())));
            }
        }
    }
    Ok(out)
}

/// A read-only snapshot of `path` when it is a btrfs subvolume:
/// `<parent>/.rynas-backup/<job>-<n>`.
///
/// The folder holding the subvolume may be a share users write to (a nested subvolume, a
/// folder source inside a share): `.rynas-backup` is made and opened relative to it without
/// following a symlink a user put there, only a real folder owned by root is used, and its
/// mode and the snapshot go through that descriptor, never through the path.
fn snapshot_of(path: &str, job: &str, n: usize) -> std::io::Result<Option<TempSnap>> {
    use nix::fcntl::AtFlags;
    use nix::sys::stat::{Mode, fchmod, fstatat, mkdirat};
    use rynas_btrfs::ioctl;
    use std::os::unix::fs::MetadataExt;
    let src = ioctl::open_dir(FsPath::new(path))?;
    if !ioctl::is_btrfs(&src) || !ioctl::is_subvolume(&src) {
        return Ok(None);
    }
    let up = FsPath::new(path).parent().ok_or_else(|| std::io::Error::other("no parent"))?;
    let parent = up.join(".rynas-backup");
    let updir = ioctl::open_dir(up)?;
    match mkdirat(&updir, ".rynas-backup", Mode::from_bits_truncate(0o700)) {
        Ok(()) | Err(nix::Error::EEXIST) => {}
        Err(e) => return Err(e.into()),
    }
    // a symlink is refused here (ELOOP), a file too (ENOTDIR)
    let dir = ioctl::open_dir_at(&updir, ".rynas-backup")?;
    let owner = dir.metadata()?.uid();
    if owner != 0 {
        return Err(std::io::Error::other(format!("{} belongs to uid {owner}, not to rynas", parent.display())));
    }
    fchmod(&dir, Mode::from_bits_truncate(0o700))?;
    let name = format!("{job}-{n}");
    // a leftover of an interrupted run
    if fstatat(&dir, name.as_str(), AtFlags::AT_SYMLINK_NOFOLLOW).is_ok() {
        let _ = ioctl::destroy_subvolume(&dir, &name);
    }
    ioctl::create_snapshot(&src, &dir, &name, true)?;
    Ok(Some(TempSnap { parent, name }))
}

fn drop_snapshots(snaps: &[TempSnap], ctx: &TaskCtx) {
    for t in snaps {
        let r = rynas_btrfs::ioctl::open_dir(&t.parent)
            .and_then(|d| rynas_btrfs::ioctl::destroy_subvolume(&d, &t.name));
        match r {
            Ok(()) => {
                let _ = std::fs::remove_dir(&t.parent);
            }
            Err(e) => ctx.log(&format!(
                "warning: temporary snapshot {}/{} not deleted: {e}",
                t.parent.display(),
                t.name
            )),
        }
    }
}

/// Containers of `stack` that are running (`docker ps` by compose project); an error when
/// Docker does not answer (never "nothing runs").
async fn stack_containers(stack: &str) -> Result<Vec<String>, String> {
    let out = rynas_tasks::Cmd::new("docker")
        .args(["ps", "-q", "--filter"])
        .arg(format!("label=com.docker.compose.project={stack}"))
        .timeout(Duration::from_secs(30))
        .run(None, None)
        .await;
    match out {
        Ok(o) if o.success() => Ok(o.stdout.split_whitespace().map(str::to_string).collect()),
        Ok(o) => Err(o.stderr.trim().to_string()),
        Err(e) => Err(e.to_string()),
    }
}

/// `docker stop` / `docker start` of `ids`; a failure is logged and one of the run's warnings
/// (data read while an app writes it, or an app left stopped).
async fn docker(args: &[&str], ids: &[String], ctx: &TaskCtx, warnings: &mut Vec<String>) {
    if ids.is_empty() {
        return;
    }
    let r = rynas_tasks::Cmd::new("docker")
        .args(args)
        .args(ids)
        .timeout(Duration::from_secs(300))
        .run(None, None)
        .await;
    let why = match r {
        Ok(o) if o.success() => return,
        Ok(o) => o.stderr.trim().to_string(),
        Err(e) => e.to_string(),
    };
    let w = format!("docker {} failed: {why}", args.join(" "));
    ctx.log(&format!("warning: {w}"));
    warnings.push(w);
}

async fn run_job(
    s: &Arc<ResticSvc>,
    job: &BackupJob,
    sec: &JobSecrets,
    ctx: &TaskCtx,
    warnings: &mut Vec<String>,
    // B1: the versions this run wrote, for its statistics
    written: &mut Vec<SnapshotEntry>,
) -> Result<(), String> {
    let spec = repo_spec(&job.destination, sec, job.bandwidth_kib);
    ctx.log(&format!(
        "backup job {} to {} ({})",
        job.name,
        job.destination.summary(),
        job.destination.kind()
    ));
    // issue #114: the bound drive first (its turn, read-only, the start signal): a drive
    // that is not there fails the run before anything else
    let usb = match removable::binding_of(job) {
        Some(b) => {
            let c = removable::usb().ok_or("removable drives are not enabled in this rynasd")?;
            Some((c.clone(), c.prepare(&job.name, b, ctx).await?))
        }
        None => None,
    };
    if let Destination::Local { path } = &job.destination
        && !s.dry
    {
        // never onto the system disk when the USB disk is not plugged in (review M6); the
        // folder must exist for the worker's sandbox to make it writable
        check_local_destination(path, &mountinfo())?;
        if crate::places::in_system_dir(path) {
            let c = ctx.clone();
            tokio::task::spawn_blocking(move || {
                crate::places::ensure_system_dir(FsPath::new("/"), true, &|m| c.log(m))
            })
            .await
            .map_err(|e| e.to_string())??;
            if crate::places::system_home(&mountinfo()).is_none_or(|h| !h.separate()) {
                let w = SAME_DISK_WARNING.to_string();
                ctx.log(&format!("warning: {w}"));
                warnings.push(w);
            }
        }
        std::fs::create_dir_all(path).map_err(|e| format!("{path}: {e}"))?;
    }
    if let Destination::Sftp { .. } = &job.destination
        && sec.ssh_known_hosts.trim().is_empty()
    {
        let w = "the SFTP server's host key was not pinned by a test: trusted on first use".to_string();
        ctx.log(&format!("warning: {w}"));
        warnings.push(w);
    }
    if let WorkerEvent::Initialized { created: true } = op(s, job, &spec, WorkerOp::Init, ctx).await? {
        ctx.log("repository created");
        // another disk under the same mount point, or a changed destination: said, or the
        // earlier versions would seem to have vanished
        if status::read(&s.prot.state_dir, &job.name).last_ok_ms.is_some() {
            let w = "the destination held no repository and a new one was created: the versions of the earlier runs are not in it (another disk, or a changed destination?)".to_string();
            ctx.log(&format!("warning: {w}"));
            warnings.push(w);
        }
        // B3: a new repository holds no definition yet, whatever was written before
        definition::repository_created(&s.prot.state_dir, &job.name);
    }
    // B3: the destination's free space, before anything stops (package B)
    space::before_run(s, job, &spec, ctx, warnings).await?;
    let state_dir = s.prot.state_dir.clone();
    let started_ms = rynas_tasks::now_ms();
    let mut paths = source_paths(s, job)?;
    // B2: the job's apps (package A): their folders join the sources, read like any folder
    let mut app_run = apps::AppRun::plan(s, job, started_ms).await?;
    paths.extend(app_run.paths().into_iter().map(|p| (p, None)));
    // the backup reads the volumes of its sources: their deduplication gives way (D-DEDUP)
    let fs_paths: Vec<&str> = paths.iter().filter(|(_, sp)| sp.is_none()).map(|(p, _)| p.as_str()).collect();
    let _fs = crate::fslock::FsLocks::global().heavy_paths(&fs_paths, "backup.run").await;
    for (p, _) in &paths {
        if p.contains(&format!("/{}/", rynas_services::crypt::CRYPT_DIR)) {
            ctx.log(&format!(
                "{p}: the encrypted data of an encrypted folder, backed up as it is (restoring needs the folder's password or recovery key; exclude patterns do not match its encrypted names)"
            ));
        }
    }
    // the configuration export, encrypted with the repository password
    let cfg_dir = state_dir.join("backup").join(format!("config-{}", job.name));
    let mut sources = Vec::new();
    let mut snaps = Vec::new();
    let mut stopped: Vec<String> = Vec::new();
    record_run(&state_dir, &job.name, |r| {
        *r = RunState {
            started_ms,
            ..Default::default()
        }
    });
    // B2: the apps' hooks, dumps and manifests, before anything stops (packages A, B); a
    // failure skips the stop and fails the run
    let before = app_run.before(s, job, ctx, warnings).await;
    let app_stops = app_run.stop_stacks();
    if !s.dry && before.is_ok() {
        for st in job.stop_stacks.iter().chain(app_stops.iter()) {
            // `docker ps` lists the newest first: stopped in that order (dependents before
            // what they depend on), started again oldest first, as compose created them
            let ids = stack_containers(st).await.unwrap_or_else(|e| {
                let w = format!("stack {st}: not stopped, its data is read while it may run: {e}");
                ctx.log(&format!("warning: {w}"));
                warnings.push(w);
                Vec::new()
            });
            if !ids.is_empty() {
                let mut start_order = ids.clone();
                start_order.reverse();
                // written before the stop: a rynasd that dies now starts them at its start
                record_run(&state_dir, &job.name, |r| {
                    let mut all = start_order.clone();
                    all.append(&mut r.stopped_containers);
                    r.stopped_containers = all;
                });
                ctx.log(&format!("stopping stack {st}"));
                docker(&["stop"], &ids, ctx, warnings).await;
                let mut all = start_order;
                all.append(&mut stopped);
                stopped = all;
            }
        }
    }
    let mut n = 0usize;
    let prepared: Result<(), String> = async {
        before.clone()?;
        for (path, special) in &paths {
            // issue #114: the drive's folder as prepared, recorded under its stable path
            if let Some(BackupSource::Removable(b)) = special {
                let (_, p) = usb.as_ref().ok_or("the removable drive was not prepared")?;
                let as_path = b.as_path();
                sources.push(WorkerSource {
                    excludes: anchored_to(&job.excludes, &as_path, &p.read),
                    read: p.read.clone(),
                    as_path,
                    ignore_ctime: p.ignore_ctime,
                });
                continue;
            }
            if special.is_some() {
                let _ = std::fs::remove_dir_all(&cfg_dir);
                std::fs::create_dir_all(&cfg_dir).map_err(|e| e.to_string())?;
                std::fs::set_permissions(&cfg_dir, std::os::unix::fs::PermissionsExt::from_mode(0o700))
                    .map_err(|e| e.to_string())?;
                let (c, sd, out, pw) = (
                    s.prot.ops.config.clone(),
                    state_dir.clone(),
                    cfg_dir.join("rynas.rynasbak"),
                    sec.repository_password.clone(),
                );
                tokio::task::spawn_blocking(move || {
                    crate::backup::export(&c, &sd, &out, &hostname(), Some(&pw))
                })
                .await
                .map_err(|e| e.to_string())?
                .map_err(|e| format!("configuration export: {e}"))?;
                sources.push(WorkerSource {
                    read: cfg_dir.display().to_string(),
                    as_path: "/rynas-config".into(),
                    excludes: vec![],
                    ignore_ctime: false,
                });
                continue;
            }
            // B2: an app's folder also leaves out the app's own patterns
            let mut excludes = job.excludes.clone();
            excludes.extend(app_run.excludes_of(path));
            if !(job.use_snapshot && !s.dry) {
                sources.push(WorkerSource {
                    read: path.clone(),
                    as_path: path.clone(),
                    excludes,
                    ignore_ctime: false,
                });
                continue;
            }
            // the source and every subvolume inside it (a snapshot holds a nested
            // subvolume as an empty folder: review M3), each read from its own snapshot
            let p = path.clone();
            let (nested, truncated) = tokio::task::spawn_blocking(move || {
                // only a source that is a subvolume is snapshotted: one that is not is read
                // live, nested subvolumes included
                let sub = rynas_btrfs::ioctl::open_dir(FsPath::new(&p)).is_ok_and(|d| rynas_btrfs::ioctl::is_subvolume(&d));
                if sub { child_subvolumes(FsPath::new(&p), 100_000) } else { (Vec::new(), false) }
            })
            .await
            .map_err(|e| e.to_string())?;
            if truncated {
                let w = format!("{path}: too many folders to look for nested subvolumes in all of them");
                ctx.log(&format!("warning: {w}"));
                warnings.push(w);
            }
            for sub in std::iter::once(path.clone()).chain(nested.iter().map(|p| p.display().to_string())) {
                if sub != *path {
                    let w = format!("{sub}: a subvolume inside {path}, backed up as a source of its own");
                    ctx.log(&w);
                    warnings.push(w);
                }
                let mut read = sub.clone();
                if let Some(planned) = planned_snapshot(&sub, &job.name, n) {
                    // recorded before it exists: rynasd deletes it at its start if it dies
                    record_run(&state_dir, &job.name, |r| r.temp_snapshots.push(planned.display().to_string()));
                }
                let (p, j) = (sub.clone(), job.name.clone());
                let k = n;
                n += 1;
                match tokio::task::spawn_blocking(move || snapshot_of(&p, &j, k)).await {
                    Ok(Ok(Some(t))) => {
                        read = t.parent.join(&t.name).display().to_string();
                        ctx.log(&format!("read-only snapshot of {sub}"));
                        snaps.push(t);
                    }
                    Ok(Ok(None)) => ctx.log(&format!("{sub}: not a btrfs subvolume, read as it is")),
                    Ok(Err(e)) => ctx.log(&format!("{sub}: no snapshot ({e}), read as it is")),
                    Err(e) => return Err(e.to_string()),
                }
                sources.push(WorkerSource {
                    excludes: anchored_to(&excludes, &sub, &read),
                    read,
                    as_path: sub,
                    ignore_ctime: false,
                });
            }
        }
        Ok(())
    }
    .await;
    // the stacks run again as soon as their data is frozen in snapshots; without
    // snapshots they wait for the backup
    let live = sources.iter().filter(|x| x.as_path != "/rynas-config").count();
    let restart_early = prepared.is_ok() && job.use_snapshot && !snaps.is_empty() && snaps.len() == live;
    if restart_early && !stopped.is_empty() {
        ctx.log("starting the stacks again");
        docker(&["start"], &stopped, ctx, warnings).await;
        stopped.clear();
        record_run(&state_dir, &job.name, |r| r.stopped_containers.clear());
    }
    // B2: each app's manifest and dumps, recorded as `/rynas-apps/<stack>`
    sources.extend(app_run.sources());
    let result: Result<(), String> = async {
        prepared?;
        // the host recorded for this NAS (not the running name: a renamed NAS keeps finding
        // its snapshots), its machine tag, and parents among its own snapshots only
        let scope = scope_of(s, &job.name).await;
        let backup = WorkerOp::Backup {
            sources: sources.clone(),
            // B2: the run tag groups the versions of one run (an app's folders)
            tags: vec!["rynas".into(), job_tag(&job.name), scope.machine.clone(), run_tag(started_ms)],
            host: scope.host.clone(),
            excludes: vec![],
            scope: Some(scope),
        };
        let unit = matches!(s.launch, Launch::Unit { .. }).then(|| rynas_backup::runner::unit_name(&job.name));
        record_run(&state_dir, &job.name, |r| r.unit = unit.clone().map(|u| format!("{u}.service")));
        let (mut read_b, mut added_b) = (0, 0);
        let mut unread: Vec<(String, u64, Vec<String>)> = Vec::new();
        let mut seen = std::collections::HashSet::new();
        let mut f = follow(ctx);
        let mut changed = Vec::new();
        let limits = Limits {
            stall: Some(STALL),
            unit,
            ..Default::default()
        };
        let req = s.request(&job.name, spec.clone(), backup);
        let held = hold_written(s, &req)?;
        let r = run_worker(
            &s.launch,
            &job.name,
            &req,
            ctx.token(),
            &limits,
            |ev: &WorkerEvent| {
                match ev {
                    // one event per source; the final result repeats the last one
                    WorkerEvent::BackedUp { snapshot } => {
                        if !seen.insert(snapshot.id.clone()) {
                            return;
                        }
                        read_b += snapshot.bytes.unwrap_or(0);
                        added_b += snapshot.added_bytes.unwrap_or(0);
                        written.push(snapshot.clone());
                    }
                    WorkerEvent::SecretChanged { name, content } => changed.push((name.clone(), content.clone())),
                    WorkerEvent::Unread { as_path, count, samples } => {
                        unread.push((as_path.clone(), *count, samples.clone()));
                    }
                    _ => {}
                }
                f(ev)
            },
        )
        .await;
        drop(held);
        // the older versions may be the only ones with what this one misses: the retention
        // waits (also when the run failed after a version was written)
        let missing: u64 = unread.iter().map(|(_, n, _)| *n).sum();
        let first = unread.iter().flat_map(|(_, _, f)| f).next().map(String::as_str).unwrap_or_default();
        let mut st = status::read(&state_dir, &job.name);
        let before = st.retention_hold.take();
        // notified when it begins and when it gets worse, not at each run for months: the
        // job's card shows it all along
        let news = before.as_ref().is_none_or(|h| missing > h.count);
        st.retention_hold =
            rynas_backup::retention::hold_after(before, missing, first, r.is_ok(), rynas_tasks::now_ms());
        let _ = status::write(&state_dir, &job.name, &st);
        // a version without some of its files never passes for a whole one
        if !unread.is_empty() {
            for (path, n, first) in &unread {
                let w = format!("{path}: {n} item(s) could not be read and are missing from the new version: {}", first.join("; "));
                ctx.log(&format!("warning: {w}"));
                warnings.push(w);
            }
            let w = "no old version is removed until a run reads everything again";
            ctx.log(&format!("warning: {w}"));
            warnings.push(w.into());
            ctx.partial(format!("{missing} item(s) could not be read"));
            if news {
                alerts::unread(s, &job.name, missing, first);
            }
        }
        // a new snapshot (or a part of one): the browser reads the repository again
        repo_changed(job);
        store_changed(s, job, &changed, Some(ctx));
        r?;
        let mut st = status::read(&state_dir, &job.name);
        st.source_bytes = Some(read_b);
        st.added_bytes = Some(added_b);
        status::write(&state_dir, &job.name, &st).map_err(|e| e.to_string())?;
        Ok(())
    }
    .await;
    if !stopped.is_empty() {
        ctx.log("starting the stacks again");
        docker(&["start"], &stopped, ctx, warnings).await;
    }
    // B6 (part 3): the monthly restore test, while the run's snapshots are still there
    if result.is_ok() {
        let read: Vec<PathBuf> = snaps.iter().map(|t| t.parent.join(&t.name)).collect();
        restore_test::after_run(s, job, &spec, &sources, &read, written, ctx).await;
    }
    drop_snapshots(&snaps, ctx);
    // B2: the apps' after-backup hooks (the stacks run again), their staging folders removed
    let result = app_run.after(s, job, result, ctx, warnings).await;
    let _ = std::fs::remove_dir_all(&cfg_dir);
    clear_run(&state_dir, &job.name);
    // issue #114: the drive is no longer needed (the maintenance below does not read it):
    // given back now, ejected after a success, its turn passed on
    if let Some((c, prepared)) = usb {
        c.end(&job.name, removable::job_end(&result, ctx), ctx).await;
        drop(prepared);
    }
    result?;
    maintenance(s, job, &spec, ctx).await?;
    // B3: the job's definition into its repository when it changed (package C; a failure
    // is a warning)
    definition::after_run(s, job, &spec, ctx, warnings).await;
    Ok(())
}

/// Changes the run state in the job's status (written at once).
fn record_run(state_dir: &FsPath, job: &str, f: impl FnOnce(&mut RunState)) {
    let mut st = status::read(state_dir, job);
    let mut r = st.run.take().unwrap_or_default();
    f(&mut r);
    st.run = Some(r);
    if let Err(e) = status::write(state_dir, job, &st) {
        tracing::warn!("backup {job}: run state not written: {e}");
    }
}

fn clear_run(state_dir: &FsPath, job: &str) {
    let mut st = status::read(state_dir, job);
    if st.run.take().is_some() {
        let _ = status::write(state_dir, job, &st);
    }
}

/// Where [`snapshot_of`] puts the snapshot of `path`.
fn planned_snapshot(path: &str, job: &str, n: usize) -> Option<PathBuf> {
    Some(FsPath::new(path).parent()?.join(".rynas-backup").join(format!("{job}-{n}")))
}

/// The job's exclude globs for one source read from `read` instead of its real path
/// `as_path`: an anchored glob below `as_path` is rewritten to `read` (review L5).
fn anchored_to(excludes: &[String], as_path: &str, read: &str) -> Vec<String> {
    excludes
        .iter()
        .map(|g| {
            if read != as_path
                && let Some(rest) = g.strip_prefix(as_path)
                && (rest.is_empty() || rest.starts_with('/'))
            {
                format!("{read}{rest}")
            } else {
                g.clone()
            }
        })
        .collect()
}

/// Subvolumes inside `root` (not below another one), found by a walk of its folders that
/// stops at other filesystems and subvolumes (each has its own device number on btrfs).
/// At most `limit` folders are read (`true`: the walk stopped there).
fn child_subvolumes(root: &FsPath, limit: usize) -> (Vec<PathBuf>, bool) {
    use std::os::unix::fs::MetadataExt;
    // `@surveillance`: the recordings' own subvolume (surveillance plugin), never snapshotted
    const SKIP: [&str; 5] = [".rynas-backup", ".snapshots", "#recycle", "@eaDir", "@surveillance"];
    let Ok(m) = std::fs::symlink_metadata(root) else {
        return (Vec::new(), false);
    };
    let (mut out, mut stack, mut seen) = (Vec::new(), vec![(root.to_path_buf(), m.dev())], 0usize);
    while let Some((dir, dev)) = stack.pop() {
        seen += 1;
        if seen > limit {
            return (out, true);
        }
        let Ok(rd) = std::fs::read_dir(&dir) else { continue };
        for e in rd.flatten() {
            if !e.file_type().is_ok_and(|t| t.is_dir()) {
                continue;
            }
            if SKIP.iter().any(|s| e.file_name() == *s) {
                continue;
            }
            let p = e.path();
            let Ok(m) = std::fs::symlink_metadata(&p) else { continue };
            if m.dev() == dev {
                stack.push((p, dev));
            } else if m.ino() == 256 {
                // the top folder of a btrfs subvolume (and the ones inside it)
                out.push(p.clone());
                stack.push((p, m.dev()));
            }
            // another filesystem mounted inside: left out (restic reads it live anyway
            // without a snapshot, and a snapshot never holds it)
        }
    }
    out.sort();
    (out, false)
}

async fn maintenance(s: &ResticSvc, job: &BackupJob, spec: &RepoSpec, ctx: &TaskCtx) -> Result<(), String> {
    let state_dir = &s.prot.state_dir;
    let now = rynas_tasks::now_ms();
    // B1 retention: the rules, the thinning preset, the cap and the floors (package A); on
    // hold while the newest version misses files
    if status::read(state_dir, &job.name).retention_hold.is_some() {
        retention::held(s, job, spec, ctx).await?;
    } else {
        retention::apply(s, job, spec, ctx).await?;
    }
    let st = status::read(state_dir, &job.name);
    if status::due(st.last_prune_ms, job.maintenance.prune_every_days, now) {
        if let WorkerEvent::Pruned { removed_packs, freed_bytes } = op(s, job, spec, WorkerOp::Prune, ctx).await? {
            ctx.log(&format!("prune: {removed_packs} packs, {} to free", bytes(freed_bytes)));
        }
        let mut st = status::read(state_dir, &job.name);
        st.last_prune_ms = Some(now);
        let _ = status::write(state_dir, &job.name, &st);
    }
    // B1 verification: rotating slices, time limit, restore-only (package B)
    verify::scheduled(s, job, spec, ctx).await?;
    if let Ok(WorkerEvent::Stats { bytes: b, .. }) = op(s, job, spec, WorkerOp::Stats, ctx).await {
        let mut st = status::read(state_dir, &job.name);
        st.repository_bytes = Some(b);
        let _ = status::write(state_dir, &job.name, &st);
        ctx.log(&format!("repository size {}", bytes(b)));
    }
    Ok(())
}

fn started(id: String) -> Response {
    (StatusCode::ACCEPTED, Json(TaskStarted { task_id: id })).into_response()
}

async fn run_now(State(st): State<RsState>, h: HeaderMap, Path(name): Path<String>) -> Res<Response> {
    let (_s, owner) = (svc(&st)?, user(&h)?);
    check_name(&name)?;
    let id = spawn_run(&owner, &name)?;
    audit(&owner, &format!("job {name} started"));
    Ok(started(id))
}

async fn check_now(
    State(st): State<RsState>,
    h: HeaderMap,
    Path(name): Path<String>,
    body: Result<Json<CheckRequest>, JsonRejection>,
) -> Res<Response> {
    let (s, owner) = (svc(&st)?, user(&h)?);
    check_name(&name)?;
    let req = json_body(body)?;
    if req.read_percent > 100 {
        return Err(invalid("read 0 to 100 % of the data"));
    }
    let (job, sec) = applied_job(&s, &name)?;
    let s2 = s.clone();
    let id = spawn_locked(&s, "backup.check", &owner, &job.clone(), move |ctx| async move {
        let spec = repo_spec(&job.destination, &sec, job.bandwidth_kib);
        verify::manual(&s2, &job, &spec, req, &ctx).await
    })?;
    audit(&owner, &format!("check of {name} started"));
    Ok(started(id))
}

/// A worker's failure as the answer of a route, for every caller of a worker (backup jobs,
/// their B2 routes, the PC backups): a version that is not there
/// ([`rynas_api_types::backup::WORKER_SNAPSHOT_MISSING`], or the engine's own words for it
/// from an older worker) is 404 `not_found` in plain words, never the engine's text; any
/// other failure is 502 `backend_unavailable`.
pub(crate) fn worker_error(e: String) -> Error {
    use rynas_api_types::backup::WORKER_SNAPSHOT_MISSING;
    if let Some(id) = e.strip_prefix(WORKER_SNAPSHOT_MISSING) {
        let id: String = id.chars().filter(|c| c.is_ascii_alphanumeric() || *c == '~').take(64).collect();
        return not_found(format!("version {id}"));
    }
    const ENGINE_MISSING: [&str; 3] = ["No suitable id found", "No snapshots found", "Invalid snapshot identifier"];
    if ENGINE_MISSING.iter().any(|m| e.contains(m)) {
        return not_found("the version".to_string());
    }
    Error::new(StatusCode::BAD_GATEWAY, error_codes::BACKEND_UNAVAILABLE, e)
}

async fn read_op(s: &Arc<ResticSvc>, name: &str, op: WorkerOp) -> Res<WorkerEvent> {
    let (job, sec) = {
        let (s2, n) = (s.clone(), name.to_string());
        blocking(&s.prot, move |_| applied_job(&s2, &n)).await?
    };
    read_op_in(s, &job, &sec, op).await
}

/// [`read_op`] on `job` (an applied job, or an added repository's synthetic job, B3
/// package D) with its secrets.
async fn read_op_in(s: &Arc<ResticSvc>, job: &BackupJob, sec: &JobSecrets, op: WorkerOp) -> Res<WorkerEvent> {
    read_op_until(s, job, sec, op, &CancellationToken::new()).await
}

/// [`read_op_in`] that `cancel` stops (the worker's unit is stopped, not only left).
async fn read_op_until(s: &Arc<ResticSvc>, job: &BackupJob, sec: &JobSecrets, op: WorkerOp, cancel: &CancellationToken) -> Res<WorkerEvent> {
    let name = job.name.as_str();
    let req = s.request(name, repo_spec(&job.destination, sec, job.bandwidth_kib), op);
    let limits = Limits {
        timeout: Some(READ_TIMEOUT),
        ..Default::default()
    };
    let mut changed = Vec::new();
    let r = run_worker(&s.launch, name, &req, cancel, &limits, |ev| {
        if let WorkerEvent::SecretChanged { name, content } = ev {
            changed.push((name.clone(), content.clone()));
        }
    })
    .await;
    store_changed(s, job, &changed, None);
    r.map_err(|e| {
        if e.starts_with("the file is too large") {
            conflict(error_codes::CONFLICT, e)
        } else {
            worker_error(e)
        }
    })
}

#[derive(Deserialize, Default)]
struct SnapshotsQuery {
    /// The job's snapshots written by any NAS, not only this one.
    #[serde(default)]
    all_hosts: bool,
}

async fn snapshots(
    State(st): State<RsState>,
    Path(name): Path<String>,
    Query(q): Query<SnapshotsQuery>,
) -> Res<Json<Vec<SnapshotEntry>>> {
    let s = svc(&st)?;
    check_name(&name)?;
    let mut scope = scope_of(&s, &name).await;
    if q.all_hosts {
        scope = scope.any_owner();
    }
    let (job, sec) = {
        let (s2, n) = (s.clone(), name.clone());
        blocking(&s.prot, move |_| applied_job(&s2, &n)).await?
    };
    Ok(Json(snapshots_in(&s, &job, &sec, Some(scope)).await?))
}

/// The versions of `job`'s repository in `scope` (`None`: every version), kept per
/// repository until a task changes it ([`crate::read_cache`]). The job routes and the added
/// repositories' (B3 package D) share it.
async fn snapshots_in(
    s: &Arc<ResticSvc>,
    job: &BackupJob,
    sec: &JobSecrets,
    scope: Option<SnapshotScope>,
) -> Res<Vec<SnapshotEntry>> {
    // issue #114: a local destination without a repository yet (a job that never ran there:
    // new, or its destination changed) has no versions, not an error, and needs no worker;
    // the first run creates it. A disk that is not mounted is an error, never "no versions".
    if let Destination::Local { path } = &job.destination
        && matches!(FsPath::new(path).join("config").try_exists(), Ok(false))
    {
        if !s.dry {
            check_local_destination(path, &mountinfo()).map_err(|e| conflict(error_codes::CONFLICT, e))?;
        }
        return Ok(Vec::new());
    }
    let key = format!("snapshots:{}", serde_json::to_string(&scope).unwrap_or_default());
    match read_op_cached_in(s, job, sec, WorkerOp::Snapshots { scope }, &key).await? {
        WorkerEvent::Snapshots { list } => Ok(list),
        _ => Err(Error::internal("unexpected answer")),
    }
}

/// The [`crate::read_cache`] key of a job's repository: its name and where it is (a job
/// pointed at another repository does not see the old one's answers).
fn repo_cache_key(job: &BackupJob) -> String {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    serde_json::to_string(&job.destination).unwrap_or_default().hash(&mut h);
    format!("job:{}:{:016x}", job.name, h.finish())
}

/// Something may change the job's repository: its kept read answers go.
fn repo_changed(job: &BackupJob) {
    crate::read_cache::global().invalidate(&repo_cache_key(job));
    // the SMB share's mount shows the old versions: it goes, the next visit mounts again
    versions_share::repository_changed();
}

/// [`read_op`] whose answer is kept per repository under `key` until a task changes the
/// repository ([`crate::read_cache`]).
async fn read_op_cached(s: &Arc<ResticSvc>, name: &str, op: WorkerOp, key: &str) -> Res<WorkerEvent> {
    let job = {
        let (s2, n) = (s.clone(), name.to_string());
        blocking(&s.prot, move |_| applied_job(&s2, &n)).await?.0
    };
    let repo = repo_cache_key(&job);
    crate::read_cache::cached(&repo, key, read_op(s, name, op)).await
}

/// [`read_op_cached`] on `job` with its secrets ([`read_op_in`]).
async fn read_op_cached_in(s: &Arc<ResticSvc>, job: &BackupJob, sec: &JobSecrets, op: WorkerOp, key: &str) -> Res<WorkerEvent> {
    let repo = repo_cache_key(job);
    crate::read_cache::cached(&repo, key, read_op_in(s, job, sec, op)).await
}

#[derive(Deserialize)]
struct BrowseQuery {
    snapshot: String,
    #[serde(default)]
    path: String,
}

fn check_snapshot_id(id: &str) -> Res<()> {
    if id == "latest" || ((1..=64).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_hexdigit())) {
        Ok(())
    } else {
        Err(invalid("invalid snapshot id"))
    }
}

fn check_inner_path(p: &str) -> Res<()> {
    if p.len() > 4096 || p.chars().any(char::is_control) || p.split('/').any(|c| c == "..") {
        return Err(invalid("invalid path"));
    }
    Ok(())
}

async fn browse(
    State(st): State<RsState>,
    Path(name): Path<String>,
    Query(q): Query<BrowseQuery>,
) -> Res<Json<Vec<NodeEntry>>> {
    let s = svc(&st)?;
    check_name(&name)?;
    check_snapshot_id(&q.snapshot)?;
    check_inner_path(&q.path)?;
    let scope = scope_of(&s, &name).await;
    let (job, sec) = {
        let (s2, n) = (s.clone(), name.clone());
        blocking(&s.prot, move |_| applied_job(&s2, &n)).await?
    };
    Ok(Json(browse_in(&s, &job, &sec, Some(scope), q).await?))
}

/// A folder of a version of `job`'s repository (the job routes and the added
/// repositories').
async fn browse_in(
    s: &Arc<ResticSvc>,
    job: &BackupJob,
    sec: &JobSecrets,
    scope: Option<SnapshotScope>,
    q: BrowseQuery,
) -> Res<Vec<NodeEntry>> {
    check_snapshot_id(&q.snapshot)?;
    check_inner_path(&q.path)?;
    // going back and forth in the browser reads each folder once (crate::read_cache)
    let key = format!("ls:{}:{}", q.snapshot, q.path);
    let op = WorkerOp::Ls {
        snapshot: q.snapshot,
        path: q.path,
        scope,
    };
    match read_op_cached_in(s, job, sec, op, &key).await? {
        WorkerEvent::Entries { mut list } => {
            list.sort_by(|a, b| b.dir.cmp(&a.dir).then_with(|| a.name.cmp(&b.name)));
            Ok(list)
        }
        _ => Err(Error::internal("unexpected answer")),
    }
}

async fn restore(
    State(st): State<RsState>,
    h: HeaderMap,
    Path(name): Path<String>,
    Query(q): Query<RestoreQuery>,
    body: Result<Json<RestoreRequest>, JsonRejection>,
) -> Res<Response> {
    let (s, owner) = (svc(&st)?, user(&h)?);
    check_name(&name)?;
    let req = json_body(body)?;
    restore_target(&q, &req)?;
    let (job, sec) = applied_job(&s, &name)?;
    // issue #114: the versions of a drive are recorded under `/removable/<uuid>`, which is
    // no place on this NAS
    if removable::binding_of(&job).is_some() && matches!(req.target, RestoreTarget::Original) {
        return Err(invalid(
            "the versions of a removable drive are restored into a folder (a share, or the drive under /media)",
        ));
    }
    let scope = scope_of(&s, &name).await;
    let id = restore_in(&s, &owner, job, sec, Some(scope), q, req, None)?;
    audit(&owner, &format!("restore from {name} started"));
    Ok(started(id))
}

/// The checked request of a restore: its folder (`None`: the original place, confirmed).
fn restore_target(q: &RestoreQuery, req: &RestoreRequest) -> Res<Option<String>> {
    check_snapshot_id(&req.snapshot)?;
    for p in &req.paths {
        check_inner_path(p)?;
    }
    match &req.target {
        RestoreTarget::Original => {
            if !q.confirm {
                return Err(conflict(
                    error_codes::CONFIRMATION_REQUIRED,
                    "restoring to the original place replaces the files there: confirm with ?confirm=true",
                ));
            }
            Ok(None)
        }
        RestoreTarget::Folder { path } => {
            let p = path.trim().trim_end_matches('/').to_string();
            Ok(Some(check_target(&p, &restore_roots(&mountinfo())).map_err(invalid)?))
        }
    }
}

/// B6 (part 3): a restore the file manager's file history starts for one item.
pub(super) struct FromFiles {
    /// The date in the name of a kept-both copy (the version's, not today's).
    pub label: String,
    /// The item's shared folder, checked by the file manager: a restore root too (a share of
    /// a generic system may lie outside the volumes).
    pub share_root: String,
}

/// The folders a restore may write below, with the file history's share.
fn roots_with(from: Option<&FromFiles>) -> Vec<String> {
    let mut roots = restore_roots(&mountinfo());
    // the folder holding the share: a target is strictly below a root, and the item's folder
    // may be the share itself (the target is always the item's folder or its original place)
    if let Some(f) = from
        && let Some(parent) = FsPath::new(&f.share_root).parent().map(|p| p.display().to_string())
        && parent != "/"
        && root_of(&f.share_root, &roots).is_none()
        && !roots.contains(&parent)
    {
        roots.push(parent);
    }
    roots
}

/// Starts the restore task `backup.restore` from `job`'s repository (an applied job, or an
/// added repository's synthetic job) with versions in `scope` (`None`: any): staged, then
/// moved in place with the request's conflict choice, a summary line at the end (B6 part 2).
#[allow(clippy::too_many_arguments)]
fn restore_in(
    s: &Arc<ResticSvc>,
    owner: &str,
    job: BackupJob,
    sec: JobSecrets,
    scope: Option<SnapshotScope>,
    q: RestoreQuery,
    req: RestoreRequest,
    // B6 (part 3): from the file manager's file history (default: the Backup page)
    from: Option<FromFiles>,
) -> Res<String> {
    let target = match (&from, &req.target) {
        (Some(f), RestoreTarget::Folder { path }) => {
            check_snapshot_id(&req.snapshot)?;
            for p in &req.paths {
                check_inner_path(p)?;
            }
            Some(check_target(path.trim_end_matches('/'), &roots_with(Some(f))).map_err(invalid)?)
        }
        _ => restore_target(&q, &req)?,
    };
    let s2 = s.clone();
    let who = owner.to_string();
    let (snap, paths, conflict, keep_paths) = (req.snapshot.clone(), req.paths.clone(), req.conflict, req.keep_paths);
    let id = spawn_locked(s, "backup.restore", owner, &job.clone(), move |ctx| async move {
        let spec = repo_spec(&job.destination, &sec, job.bandwidth_kib);
        if let Some(t) = &target {
            // into the system volume: its folder made ready and checked first (D-ROOTVOL),
            // never a plain folder made in its place
            let sys = rynas_api_types::storage::SYSTEM_VOLUME_DIR;
            if (t == sys || crate::places::in_system_dir(t)) && !s2.dry {
                let c = ctx.clone();
                tokio::task::spawn_blocking(move || {
                    crate::places::ensure_system_dir(FsPath::new("/"), true, &|m| c.log(m))
                })
                .await
                .map_err(|e| e.to_string())??;
            }
        }
        // the snapshot resolved once (its paths when none are given); everything restored
        // into a fresh staging folder on the destination's filesystem, then moved in place
        // with the conflict choice (review M2): a failed or cancelled restore leaves what
        // was there as it was
        let WorkerEvent::Snapshots { list } = op(&s2, &job, &spec, WorkerOp::Snapshots { scope: scope.clone() }, &ctx).await? else {
            return Err("unexpected answer".into());
        };
        let entry = if snap == "latest" {
            list.first()
        } else {
            list.iter().find(|e| e.id.starts_with(&snap))
        }
        .ok_or_else(|| format!("no snapshot {snap} of this job on this NAS"))?;
        let paths: Vec<String> = if paths.is_empty() { entry.paths.clone() } else { paths }
            .iter()
            .map(|p| p.trim_end_matches('/').to_string())
            .collect();
        let paths = without_nested(&paths);
        let roots = roots_with(from.as_ref());
        let mut m = Moved::for_restore(conflict);
        if let Some(f) = from {
            m.date = f.label;
        }
        match target {
            Some(t) => {
                let t = check_target(&t, &roots).map_err(|e| format!("{t}: not restored: {e}"))?;
                make_target(&t, &roots).map_err(|e| format!("{t}: not restored: {e}"))?;
                let root = root_of(&t, &roots).map(PathBuf::from).ok_or_else(|| format!("{t}: not restored"))?;
                let staging = Staging::new(&root, FsPath::new(&t), 0).map_err(|e| format!("{t}: staging folder: {e}"))?;
                ctx.log(&format!("restoring {} item(s) of version {} into {t}", paths.len(), short(&entry.id)));
                let (places, own_names): (Vec<String>, bool) = if keep_paths {
                    (paths.iter().map(|p| p.trim_start_matches('/').to_string()).collect(), true)
                } else {
                    places_below(&paths)
                };
                if !own_names {
                    ctx.log("some items have the same name: each one is put below the folder it comes from");
                }
                let r = op(
                    &s2,
                    &job,
                    &spec,
                    WorkerOp::Restore {
                        snapshot: entry.id.clone(),
                        paths: paths.clone(),
                        target: Some(staging.path.display().to_string()),
                        scope: scope.clone(),
                    },
                    &ctx,
                )
                .await;
                let res = match r {
                    Ok(_) => {
                        tokio::task::spawn_blocking(move || {
                            // folders moved whole because they were missing at the destination:
                            // the other chosen items inside them came along
                            let mut whole: Vec<PathBuf> = Vec::new();
                            for (p, place) in paths.iter().zip(&places) {
                                if place.is_empty() && !keep_paths {
                                    m.error(FsPath::new(p), &std::io::Error::other("choose the folders to restore, not the top of the version"));
                                    continue;
                                }
                                let staged = staging.path.join(p.trim_start_matches('/'));
                                if whole.iter().any(|w| staged.starts_with(w)) {
                                    continue;
                                }
                                let (src, dst) = from_missing_parent(staged.clone(), PathBuf::from(&t).join(place));
                                if let Err(e) = merge_staged(&staging, &src, &root, &dst, &mut m) {
                                    m.error(&dst, &e);
                                }
                                if src != staged {
                                    whole.push(src);
                                }
                            }
                            // emptied here, off the runtime's threads
                            drop(staging);
                            m
                        })
                        .await
                        .map_err(|e| e.to_string())
                    }
                    Err(e) => {
                        let _ = tokio::task::spawn_blocking(move || drop(staging)).await;
                        Err(e)
                    }
                };
                m = res?;
            }
            None => {
                for (n, p) in paths.iter().enumerate() {
                    check_target(p, &roots).map_err(|e| format!("{p}: not restored to its original place: {e}"))?;
                    let root = root_of(p, &roots).map(PathBuf::from).ok_or_else(|| format!("{p}: not restored to its original place"))?;
                    let staging = Staging::new(&root, FsPath::new(p), n).map_err(|e| format!("{p}: staging folder: {e}"))?;
                    let r = op(
                        &s2,
                        &job,
                        &spec,
                        WorkerOp::Restore {
                            snapshot: entry.id.clone(),
                            paths: vec![p.clone()],
                            target: Some(staging.path.display().to_string()),
                            scope: scope.clone(),
                        },
                        &ctx,
                    )
                    .await;
                    let res = match r {
                        Ok(_) => {
                            let (src, dst) = (staging.path.join(p.trim_start_matches('/')), PathBuf::from(p));
                            let mut mm = std::mem::take(&mut m);
                            tokio::task::spawn_blocking(move || {
                                let (src, dst) = from_missing_parent(src, dst);
                                if let Err(e) = merge_staged(&staging, &src, &root, &dst, &mut mm) {
                                    mm.error(&dst, &e);
                                }
                                drop(staging);
                                mm
                            })
                            .await
                            .map_err(|e| e.to_string())
                        }
                        Err(e) => {
                            let _ = tokio::task::spawn_blocking(move || drop(staging)).await;
                            Err(e)
                        }
                    };
                    match res {
                        Ok(x) => m = x,
                        // the paths before this one are in place already: say so
                        Err(e) if n > 0 => {
                            ctx.log(&m.summary());
                            audit(&who, &format!("restore from {} stopped: {}", job.name, m.summary()));
                            return Err(e);
                        }
                        Err(e) => return Err(e),
                    }
                }
            }
        }
        for w in &m.skipped {
            ctx.log(&format!("warning: {w}"));
        }
        for e in &m.errors {
            ctx.log(&format!("error: {e}"));
        }
        if m.error_count > m.errors.len() as u64 {
            ctx.log(&format!("… and {} more errors", m.error_count - m.errors.len() as u64));
        }
        ctx.log(&m.summary());
        ctx.progress(100);
        audit(&who, &format!("restore from {}: {}", job.name, m.summary()));
        if m.error_count > 0 {
            ctx.partial(format!("{} item(s) could not be restored", m.error_count));
        }
        Ok(())
    })?;
    Ok(id)
}

#[derive(Deserialize, Default)]
struct RestoreQuery {
    /// Required for a restore to the original place (it replaces files).
    #[serde(default)]
    confirm: bool,
}

/// The folders a restore may write below: the rynas volumes (`/<label>`, btrfs top levels),
/// the system volume's folder (D-ROOTVOL) and the disks mounted below `/media` (as the file
/// manager and the other copy-out features); never the rest of the system disk.
fn restore_roots(mountinfo: &str) -> Vec<String> {
    let mut v: Vec<String> = crate::places::places_in(mountinfo)
        .into_iter()
        .map(|(_, mp)| mp)
        .collect();
    v.extend(
        rynas_storage::mounts::parse_mountinfo(mountinfo)
            .into_iter()
            .map(|m| m.mountpoint)
            .filter(|mp| mp.starts_with("/media/") && mp.matches('/').count() >= 2),
    );
    v.sort();
    v.dedup();
    v
}

/// A restore target (a folder to restore into, or an original path): strictly below one of
/// `roots`, normalized, no `"`, `\` or control characters, never inside rynas' own
/// temporary folders, and no symlink in any existing component (review M2).
fn check_target(p: &str, roots: &[String]) -> Result<String, String> {
    if !rynas_backup::domain::clean_abs(p) || p == "/" || p.contains(['"', '\\']) {
        return Err("an absolute folder inside a volume or a mounted disk, such as /volume1/restore".into());
    }
    let Some(root) = root_of(p, roots) else {
        return Err("only inside a volume or a mounted disk (such as /volume1/restore or /media/usb1/restore)".into());
    };
    let rest = &p[root.trim_end_matches('/').len() + 1..];
    if rest.split('/').any(|c| c == ".rynas-backup" || c.starts_with(".rynas-restore-")) {
        return Err("not inside rynas' temporary folders".into());
    }
    // the root itself and each existing component: real folders, never symlinks
    let mut cur = PathBuf::from(root);
    for c in std::iter::once("").chain(rest.split('/')) {
        if !c.is_empty() {
            cur.push(c);
        }
        match std::fs::symlink_metadata(&cur) {
            Ok(m) if m.file_type().is_symlink() => {
                return Err(format!("{} is a symbolic link", cur.display()));
            }
            Ok(m) if !m.is_dir() && cur != FsPath::new(p) => {
                return Err(format!("{} is not a folder", cur.display()));
            }
            Ok(_) => {}
            Err(_) => break,
        }
    }
    Ok(p.to_string())
}

/// The deepest of `roots` that `p` is strictly below.
fn root_of<'a>(p: &str, roots: &'a [String]) -> Option<&'a str> {
    roots
        .iter()
        .filter(|r| p.starts_with(&format!("{}/", r.trim_end_matches('/'))))
        .max_by_key(|r| r.len())
        .map(String::as_str)
}

/// Makes the restore folder `t` (passed [`check_target`] with `roots`): from its root down,
/// each folder is opened without following a symlink and a missing one is made with
/// `mkdirat` like its parent ([`ensure_dirs_like_parent`]), so a symlink put anywhere in the
/// path refuses the restore instead of leading it elsewhere.
fn make_target(t: &str, roots: &[String]) -> Result<(), String> {
    let root = root_of(t, roots).ok_or("not inside a volume or a mounted disk")?;
    let rest = &t[root.trim_end_matches('/').len() + 1..];
    rynas_docker::safefs::open_start(FsPath::new(root))
        .and_then(|start| ensure_dirs_like_parent(&start, rest))
        .map(|_| ())
        .map_err(|e| match e.raw_os_error() {
            Some(libc::ELOOP) | Some(libc::ENOTDIR) => "a symbolic link or a file is in its path".to_string(),
            _ => e.to_string(),
        })
}

/// Walks `rel` below the open folder `dir` without following a symlink, making each missing
/// folder as a share user making it in the file manager would find it: the owner, group and
/// mode of the folder it is made in (set-group-id kept, set-user-id and sticky bits not), and
/// that folder's default ACL, which the kernel gives it at `mkdirat` (then the mode is left
/// as the ACL made it). Never 0700 root: restored data in a new folder stays reachable over
/// SMB by those who could reach its parent.
fn ensure_dirs_like_parent(dir: &std::fs::File, rel: &str) -> std::io::Result<std::fs::File> {
    use nix::sys::stat::{Mode, fchmod, fstat, mkdirat};
    use nix::unistd::{Gid, Uid, fchown};
    let mut cur = dir.try_clone()?;
    for c in rynas_docker::safefs::components(rel)? {
        let name = CString::new(c)?;
        match open_dir_nofollow(&cur, &name) {
            Ok(d) => {
                cur = d;
                continue;
            }
            Err(e) if e.raw_os_error() == Some(libc::ENOENT) => {}
            Err(e) => return Err(e),
        }
        let pm = fstat(&cur)?;
        let acl = has_default_acl(&cur);
        let made = match mkdirat(&cur, name.as_c_str(), Mode::from_bits_truncate(pm.st_mode & 0o777)) {
            Ok(()) => true,
            // made by someone else meanwhile: used as it is
            Err(nix::errno::Errno::EEXIST) => false,
            Err(e) => return Err(e.into()),
        };
        let d = open_dir_nofollow(&cur, &name)?;
        // only the folder this call made, still root's (not swapped meanwhile)
        if made && keeps_owners(&d) && fstat(&d)?.st_uid == nix::unistd::geteuid().as_raw() {
            let _ = fchown(&d, Some(Uid::from_raw(pm.st_uid)), Some(Gid::from_raw(pm.st_gid)));
            if !acl {
                // the owner first: a chown clears set-id bits
                fchmod(&d, Mode::from_bits_truncate(pm.st_mode & 0o2777))?;
            }
        }
        cur = d;
    }
    Ok(cur)
}

/// Whether the open folder `d` has a default ACL (`system.posix_acl_default`).
fn has_default_acl(d: &std::fs::File) -> bool {
    use std::os::fd::AsRawFd;
    // SAFETY: a size query on an open descriptor with a NUL-terminated name
    unsafe { libc::fgetxattr(d.as_raw_fd(), c"system.posix_acl_default".as_ptr(), std::ptr::null_mut(), 0) > 0 }
}

/// Whether the filesystem of the open folder `d` keeps Unix owners and modes: not on FAT,
/// exFAT, NTFS or FUSE disks (below `/media`), where every entry shows the mount's owner and
/// mask, so a staging folder cannot be told from another by its owner (there a swap gains
/// nothing either: everyone who may write the disk owns all of it, and the worker's unit
/// only gets the staging folder writable).
// `f_type`'s type differs between architectures
#[allow(clippy::unnecessary_cast)]
fn keeps_owners(d: &std::fs::File) -> bool {
    use std::os::fd::AsRawFd;
    let mut st = std::mem::MaybeUninit::<libc::statfs>::zeroed();
    // SAFETY: fstatfs fills the struct on success
    if unsafe { libc::fstatfs(d.as_raw_fd(), st.as_mut_ptr()) } != 0 {
        return true;
    }
    // SAFETY: filled by the successful call above
    let t = unsafe { st.assume_init() }.f_type as i64;
    !matches!(t, 0x4d44 | 0x2011_bab0 | 0x5346_544e | 0x6573_5546)
}

/// A fresh staging folder for restoring `p` in place: inside `p` when it is a folder (the
/// same subvolume as what it replaces, so the move is a rename), else next to it. Tests
/// only: restores use [`Staging`], held by its descriptor.
#[cfg(test)]
fn staging_for(p: &FsPath, n: usize) -> std::io::Result<PathBuf> {
    use std::os::unix::fs::DirBuilderExt;
    let name = format!(".rynas-restore-{}-{n}", rynas_tasks::now_ms());
    let is_dir = std::fs::symlink_metadata(p).is_ok_and(|m| m.is_dir());
    let mut base = if is_dir { p.to_path_buf() } else { p.parent().unwrap_or(p).to_path_buf() };
    while !base.is_dir() {
        base = match base.parent() {
            Some(b) => b.to_path_buf(),
            None => return Err(std::io::Error::other("no existing parent")),
        };
    }
    let dir = base.join(name);
    std::fs::DirBuilder::new().mode(0o700).create(&dir)?;
    Ok(dir)
}

/// The staging folder of a restore (B6 part 2), held by its descriptor.
///
/// It lies in a folder that share users may write (inside the restore's destination, so that
/// the move in place is a rename on the same subvolume), so its name proves nothing: a user
/// may rename it and put a symlink or a folder of their own in its place at any moment.
/// Hence everything goes through descriptors: rynasd makes it with `mkdirat` in a folder
/// opened from the volume down without following a symlink, opens it with `O_NOFOLLOW` and
/// checks it is its own (else it was swapped between the two calls), then moves the restored
/// tree out of it and empties it through that descriptor only. The worker, which gets its
/// path, opens it the same way and refuses anything but a folder of its own user with mode
/// 0700 (`rynas-backup-worker` `staging_dir`), then writes through `/proc/self/fd/N`: a
/// renamed staging folder is followed, a planted symlink is never entered. Only root can enter
/// the folder itself, so nothing below it can be planted.
struct Staging {
    /// Its path when it was made: the worker's target, and the base of the restored paths.
    path: PathBuf,
    dir: std::fs::File,
    parent: std::fs::File,
    name: CString,
}

impl Staging {
    /// A fresh staging folder for restoring `p` (below `root`): inside `p` when it is a
    /// folder (the same subvolume as what it replaces), else in the deepest existing folder
    /// above it.
    fn new(root: &FsPath, p: &FsPath, n: usize) -> std::io::Result<Self> {
        use nix::sys::stat::{Mode, fchmod, fstat, mkdirat};
        let rel = p
            .strip_prefix(root)
            .map_err(|_| std::io::Error::other(format!("{} is not below {}", p.display(), root.display())))?;
        let mut base = rel.to_path_buf();
        let parent = loop {
            let r = rynas_docker::safefs::open_dir(root, base.to_str().ok_or_else(|| std::io::Error::other("not UTF-8"))?);
            match r {
                Ok(d) => break d,
                // missing, or a file: one folder up
                Err(e) if matches!(e.raw_os_error(), Some(libc::ENOENT) | Some(libc::ENOTDIR)) && !base.as_os_str().is_empty() => {
                    base = base.parent().map(FsPath::to_path_buf).unwrap_or_default();
                }
                Err(e) => return Err(e),
            }
        };
        let name = format!(".rynas-restore-{}-{n}", rynas_tasks::now_ms());
        let cname = CString::new(name.clone())?;
        mkdirat(&parent, cname.as_c_str(), Mode::from_bits_truncate(0o700))?;
        let dir = open_dir_nofollow(&parent, &cname)?;
        if keeps_owners(&dir) && fstat(&dir)?.st_uid != nix::unistd::geteuid().as_raw() {
            return Err(std::io::Error::other("the staging folder was replaced while it was made"));
        }
        // 0700 whatever the parent's set-group-id bit or default ACL gave it
        if keeps_owners(&dir) {
            fchmod(&dir, Mode::from_bits_truncate(0o700))?;
        }
        Ok(Staging {
            path: root.join(base).join(name),
            dir,
            parent,
            name: cname,
        })
    }

    /// `p` (a path below [`Staging::path`]): the folder holding it, walked from the staging
    /// folder's descriptor without following a symlink, and its name there.
    fn open_parent(&self, p: &FsPath) -> std::io::Result<(std::fs::File, CString)> {
        let rel = p
            .strip_prefix(&self.path)
            .map_err(|_| std::io::Error::other(format!("{} is not in the staging folder", p.display())))?;
        open_parent_in(self.dir.try_clone()?, rel, p)
    }

    /// The staging folder by its descriptor (`/proc/self/fd/N`): reads below it reach the
    /// folder made, wherever it was renamed to, never a symlink put under its name.
    fn fd_path(&self) -> PathBuf {
        use std::os::fd::AsRawFd;
        PathBuf::from(format!("/proc/self/fd/{}", self.dir.as_raw_fd()))
    }
}

impl Drop for Staging {
    /// Emptied through its descriptor; then its name is removed, which only ever removes an
    /// empty folder (a folder a user put there meanwhile is not empty, or is theirs to lose).
    fn drop(&mut self) {
        remove_below(&self.dir);
        let _ = nix::unistd::unlinkat(&self.parent, self.name.as_c_str(), nix::unistd::UnlinkatFlags::RemoveDir);
    }
}

/// Everything below the open folder `dir` removed, each folder opened from its parent's
/// descriptor without following a symlink.
fn remove_below(dir: &std::fs::File) {
    use nix::unistd::{UnlinkatFlags, unlinkat};
    for n in entry_names(dir).unwrap_or_default() {
        match open_dir_nofollow(dir, &n) {
            Ok(sub) => {
                remove_below(&sub);
                let _ = unlinkat(dir, n.as_c_str(), UnlinkatFlags::RemoveDir);
            }
            Err(_) => {
                let _ = unlinkat(dir, n.as_c_str(), UnlinkatFlags::NoRemoveDir);
            }
        }
    }
}

/// [`merge_move`] from a [`Staging`] folder: `src` is a path below it, reached through its
/// descriptor; `dst` is walked from `root` as there.
fn merge_staged(stage: &Staging, src: &FsPath, root: &FsPath, dst: &FsPath, m: &mut Moved) -> std::io::Result<()> {
    let (sdir, sname) = stage.open_parent(src)?;
    let (ddir, dname) = open_parent_below(root, dst)?;
    merge_at(&sdir, &sname, &ddir, &dname, dst, m)
}

/// The pair [`merge_move`] starts from: `src` and `dst` moved up together to the first
/// folder missing at the destination (the parents of a restored path were deleted too: a
/// rename into a folder that is not there fails), so the restored parents come back with it.
fn from_missing_parent(mut src: PathBuf, mut dst: PathBuf) -> (PathBuf, PathBuf) {
    while let (Some(sp), Some(dp)) = (src.parent(), dst.parent()) {
        if dp.as_os_str().is_empty() || std::fs::symlink_metadata(dp).is_ok() {
            break;
        }
        let up = (sp.to_path_buf(), dp.to_path_buf());
        (src, dst) = up;
    }
    (src, dst)
}

/// The paths of a restore, each once and without those inside another chosen one: the folder
/// brings them.
fn without_nested(paths: &[String]) -> Vec<String> {
    let mut all = std::collections::HashSet::new();
    let once: Vec<&String> = paths.iter().filter(|p| all.insert(p.as_str())).collect();
    once.into_iter()
        .filter(|p| {
            let mut at = p.as_str();
            while let Some((up, _)) = at.rsplit_once('/') {
                if !up.is_empty() && all.contains(up) {
                    return false;
                }
                at = up;
            }
            true
        })
        .cloned()
        .collect()
}

/// Where each path lands below the chosen folder: under its own name (`true`), or, when two
/// have the same name (`a/photos` and `b/photos`), all of them with their path from the
/// folder they share (`false`): one never replaces, or hides, the files of the other.
fn places_below(paths: &[String]) -> (Vec<String>, bool) {
    let parts: Vec<Vec<&str>> = paths.iter().map(|p| p.trim_matches('/').split('/').collect()).collect();
    let mut names = std::collections::HashSet::new();
    if parts.iter().all(|c| names.insert(c.last().copied().unwrap_or_default())) {
        return (parts.iter().map(|c| c.last().copied().unwrap_or_default().to_string()).collect(), true);
    }
    // the folders all of them are in, never an item itself
    let mut shared = parts.iter().map(|c| c.len() - 1).min().unwrap_or(0);
    for c in &parts {
        shared = c.iter().zip(&parts[0]).take(shared).take_while(|(a, b)| a == b).count();
    }
    (parts.iter().map(|c| c[shared..].join("/")).collect(), false)
}

/// What [`merge_move`] did, and how it treats what is already there.
#[derive(Default, Debug)]
struct Moved {
    /// Files put in place under their own name.
    files: u64,
    /// Warnings (a folder in the way of a restored file).
    skipped: Vec<String>,
    /// B6 (part 2): what happens to a file already there (default: replaced).
    conflict: RestoreConflict,
    /// The date in the name of a file kept next to an existing one
    /// ([`RestoreConflict::KeepBoth`], [`restored_name`]).
    date: String,
    /// Keep going past an entry that fails, noting it in `errors` (else the first error
    /// stops the move, as the app restore wants).
    tolerant: bool,
    /// Files left out because one was there already (skip, or the same file for keep both).
    kept: u64,
    /// Files and folders put in place under a new name (keep both).
    renamed: u64,
    /// Entries that could not be put in place (`tolerant`), the first [`MAX_LISTED_ERRORS`].
    errors: Vec<String>,
    error_count: u64,
}

/// The errors of a restore listed one by one in its log; the rest are counted.
const MAX_LISTED_ERRORS: usize = 50;

impl Moved {
    /// A move for a restore with the conflict choice `conflict`, dated today (local time),
    /// that keeps going past a failed entry.
    fn for_restore(conflict: RestoreConflict) -> Self {
        let date = jiff::Timestamp::now().to_zoned(rynas_power::system_tz()).date().to_string();
        Moved {
            conflict,
            date,
            tolerant: true,
            ..Default::default()
        }
    }

    fn error(&mut self, shown: &FsPath, e: &std::io::Error) {
        self.error_count += 1;
        if self.errors.len() < MAX_LISTED_ERRORS {
            self.errors.push(format!("{}: {e}", shown.display()));
        }
    }

    /// The summary line of a restore's log.
    fn summary(&self) -> String {
        format!(
            "summary: {} restored, {} skipped, {} renamed, {} errors",
            self.files, self.kept, self.renamed, self.error_count
        )
    }
}

/// A free name for `name` next to an existing entry in `dir` (keep both): `name (restored
/// <date>).ext`, then ` 2`, ` 3`… inside the brackets.
fn free_name(dir: &std::fs::File, name: &CStr, date: &str, is_dir: bool) -> std::io::Result<CString> {
    use nix::fcntl::AtFlags;
    let base = String::from_utf8_lossy(name.to_bytes()).into_owned();
    for n in 1..1000 {
        let cand = CString::new(restored_name(&base, date, n, is_dir))?;
        if nix::sys::stat::fstatat(dir, cand.as_c_str(), AtFlags::AT_SYMLINK_NOFOLLOW).is_err() {
            return Ok(cand);
        }
    }
    Err(std::io::Error::other("no free name"))
}

/// `renameat2(RENAME_NOREPLACE)`: never over an entry that appeared meanwhile.
fn rename_noreplace(sdir: &std::fs::File, sname: &CStr, ddir: &std::fs::File, dname: &CStr) -> std::io::Result<()> {
    use std::os::fd::AsRawFd;
    // SAFETY: valid descriptors and NUL-terminated names for the call's duration
    let r = unsafe { libc::renameat2(sdir.as_raw_fd(), sname.as_ptr(), ddir.as_raw_fd(), dname.as_ptr(), libc::RENAME_NOREPLACE) };
    if r == 0 { Ok(()) } else { Err(std::io::Error::last_os_error()) }
}

/// The extended attributes (ACLs among them) of `from` copied onto `to`, both open
/// descriptors; failures are left silent (a filesystem without them).
fn copy_xattrs(from: &std::fs::File, to: &std::fs::File) {
    use std::os::fd::AsRawFd;
    let (f, t) = (from.as_raw_fd(), to.as_raw_fd());
    // SAFETY: plain buffer calls on open descriptors; lengths come from the kernel
    unsafe {
        let n = libc::flistxattr(f, std::ptr::null_mut(), 0);
        if n <= 0 {
            return;
        }
        let mut names = vec![0u8; n as usize];
        let n = libc::flistxattr(f, names.as_mut_ptr().cast(), names.len());
        if n <= 0 {
            return;
        }
        names.truncate(n as usize);
        for name in names.split(|&b| b == 0).filter(|s| !s.is_empty()) {
            let Ok(cname) = CString::new(name) else { continue };
            let len = libc::fgetxattr(f, cname.as_ptr(), std::ptr::null_mut(), 0);
            if len < 0 {
                continue;
            }
            let mut val = vec![0u8; len as usize];
            let len = libc::fgetxattr(f, cname.as_ptr(), val.as_mut_ptr().cast(), val.len());
            if len < 0 {
                continue;
            }
            libc::fsetxattr(t, cname.as_ptr(), val.as_ptr().cast(), len as usize, 0);
        }
    }
}

/// A restored folder's own metadata as in the snapshot, on the destination folder `d`:
/// owner and mode ([`owner_mode_of`]), extended attributes from the staged folder `s`, and
/// its times (set last: adding the entries changed them).
fn folder_meta(s: &std::fs::File, d: &std::fs::File, sm: &nix::sys::stat::FileStat) {
    owner_mode_of(d, sm);
    copy_xattrs(s, d);
    let ts = |sec: i64, nsec: i64| nix::sys::time::TimeSpec::new(sec, nsec);
    let _ = nix::sys::stat::futimens(d, &ts(sm.st_atime, sm.st_atime_nsec), &ts(sm.st_mtime, sm.st_mtime_nsec));
}

/// Moves the restored tree `src` onto `dst`, both below `root`: files replace files (rename,
/// atomic) or not as `m.conflict` says, folders merge; across filesystems (a nested
/// subvolume) files are copied with their owner, mode, time and extended attributes. A
/// folder in the way of a file is left alone and reported.
///
/// Users may write in the destination while it runs, and a walk over a big folder takes
/// minutes: every step goes relative to descriptors of folders opened from `root` down
/// without following a symlink (`openat(O_NOFOLLOW)`, `renameat`, `mkdirat`, `unlinkat`,
/// owner and mode set on the descriptor), so a folder swapped for a symlink after it was
/// checked leads nowhere: a symlink is only ever replaced, never followed. Restores move
/// out of a [`Staging`] folder with [`merge_staged`]; this path form is for the tests.
#[cfg(test)]
fn merge_move(root: &FsPath, src: &FsPath, dst: &FsPath, m: &mut Moved) -> std::io::Result<()> {
    let (sdir, sname) = open_parent_below(root, src)?;
    let (ddir, dname) = open_parent_below(root, dst)?;
    merge_at(&sdir, &sname, &ddir, &dname, dst, m)
}

/// The folder holding `p` (below `root`), walked from `root` without following a symlink,
/// and `p`'s name in it.
fn open_parent_below(root: &FsPath, p: &FsPath) -> std::io::Result<(std::fs::File, CString)> {
    let rel = p
        .strip_prefix(root)
        .map_err(|_| std::io::Error::other(format!("{} is not below {}", p.display(), root.display())))?;
    open_parent_in(rynas_docker::safefs::open_start(root)?, rel, p)
}

/// The folder holding `rel` below the open folder `d`, walked without following a symlink,
/// and `rel`'s name in it (`shown`: the path for messages).
fn open_parent_in(mut d: std::fs::File, rel: &FsPath, shown: &FsPath) -> std::io::Result<(std::fs::File, CString)> {
    use std::os::unix::ffi::OsStrExt;
    let name = rel.file_name().ok_or_else(|| std::io::Error::other(format!("{}: no name", shown.display())))?;
    for c in rel.parent().map(|x| x.components()).into_iter().flatten() {
        let std::path::Component::Normal(c) = c else {
            return Err(std::io::Error::other(format!("{}: not a plain path", shown.display())));
        };
        d = open_dir_nofollow(&d, &CString::new(c.as_bytes())?)?;
    }
    Ok((d, CString::new(name.as_bytes())?))
}

/// The entry `name` of `dir` opened as a folder, refusing a symlink (`ELOOP`) and anything
/// that is not a folder (`ENOTDIR`).
fn open_dir_nofollow(dir: &std::fs::File, name: &CStr) -> std::io::Result<std::fs::File> {
    use nix::fcntl::OFlag;
    let fd = nix::fcntl::openat(dir, name, OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC, nix::sys::stat::Mode::empty())?;
    Ok(std::fs::File::from(fd))
}

/// The entry names of the open folder `dir`, read through a fresh descriptor of that folder.
fn entry_names(dir: &std::fs::File) -> std::io::Result<Vec<CString>> {
    use nix::fcntl::OFlag;
    let mut d = nix::dir::Dir::openat(dir, c".", OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC, nix::sys::stat::Mode::empty())?;
    let mut out = Vec::new();
    for e in d.iter() {
        let n = e?.file_name().to_owned();
        if n.as_bytes() != b"." && n.as_bytes() != b".." {
            out.push(n);
        }
    }
    Ok(out)
}

fn is_dir_mode(st: &nix::sys::stat::FileStat) -> bool {
    st.st_mode & libc::S_IFMT == libc::S_IFDIR
}

/// The snapshot's owner and mode on a folder of the destination (through its descriptor).
fn owner_mode_of(d: &std::fs::File, sm: &nix::sys::stat::FileStat) {
    use nix::unistd::{Gid, Uid, fchown};
    let _ = fchown(d, Some(Uid::from_raw(sm.st_uid)), Some(Gid::from_raw(sm.st_gid)));
    let _ = nix::sys::stat::fchmod(d, nix::sys::stat::Mode::from_bits_truncate(sm.st_mode & 0o7777));
}

/// [`merge_move`] of the entry `sname` of `sdir` onto the entry `dname` of `ddir`; `shown`
/// is the destination's path, for the messages only. A file already there is replaced,
/// left (counted in `kept`) or kept next to the restored one under a new name, as
/// `m.conflict` says; folders always merge. With `m.tolerant` a failed entry is noted and
/// the rest goes on.
fn merge_at(sdir: &std::fs::File, sname: &CStr, ddir: &std::fs::File, dname: &CStr, shown: &FsPath, m: &mut Moved) -> std::io::Result<()> {
    use nix::errno::Errno;
    use nix::fcntl::{AtFlags, renameat};
    use nix::sys::stat::{Mode, fstatat, mkdirat};
    use nix::unistd::{UnlinkatFlags, unlinkat};
    let sm = fstatat(sdir, sname, AtFlags::AT_SYMLINK_NOFOLLOW)?;
    let dm = fstatat(ddir, dname, AtFlags::AT_SYMLINK_NOFOLLOW).ok();
    let is_reg = |s: &nix::sys::stat::FileStat| s.st_mode & libc::S_IFMT == libc::S_IFREG;
    if !is_dir_mode(&sm) {
        // the name the restored file takes: its own, or a new one next to the one there
        let mut name = dname.to_owned();
        if let Some(d) = dm.as_ref() {
            match m.conflict {
                RestoreConflict::Overwrite if is_dir_mode(d) => {
                    m.skipped.push(format!("{}: a folder is there now, the restored file was not put in its place", shown.display()));
                    return Ok(());
                }
                RestoreConflict::Overwrite => {}
                RestoreConflict::Skip => {
                    m.kept += 1;
                    return Ok(());
                }
                RestoreConflict::KeepBoth => {
                    if is_reg(&sm) && is_reg(d) && sm.st_size == d.st_size && (sm.st_mtime, sm.st_mtime_nsec) == (d.st_mtime, d.st_mtime_nsec) {
                        // the same file: nothing to keep twice
                        m.kept += 1;
                        return Ok(());
                    }
                    name = free_name(ddir, dname, &m.date, false)?;
                }
            }
        }
        let renamed = name.as_c_str() != dname;
        // a rename replaces a symlink put there, it never follows it; under a new name it
        // never replaces anything
        let r = if renamed {
            rename_noreplace(sdir, sname, ddir, &name).map_err(|e| Errno::from_raw(e.raw_os_error().unwrap_or(libc::EIO)))
        } else {
            renameat(sdir, sname, ddir, name.as_c_str())
        };
        match r {
            Err(Errno::EXDEV) => {
                if !copy_across_at(sdir, sname, ddir, &name, &sm)? {
                    m.skipped.push(format!("{}: a device, pipe or socket, not restored to another filesystem", shown.display()));
                    return Ok(());
                }
            }
            Err(e) => return Err(e.into()),
            Ok(()) => {}
        }
        if renamed { m.renamed += 1 } else { m.files += 1 }
        return Ok(());
    }
    let children = |s: &std::fs::File, d: &std::fs::File, m: &mut Moved| -> std::io::Result<()> {
        use std::os::unix::ffi::OsStrExt;
        for name in entry_names(s)? {
            let p = shown.join(std::ffi::OsStr::from_bytes(name.as_bytes()));
            if let Err(e) = merge_at(s, &name, d, &name, &p, m) {
                if !m.tolerant {
                    return Err(e);
                }
                m.error(&p, &e);
            }
        }
        Ok(())
    };
    // a folder where a file or symlink is: replaced (overwrite), left out (skip), or put
    // next to it under a new name (keep both)
    let mut name = dname.to_owned();
    match dm {
        Some(d) if is_dir_mode(&d) => {
            let s = open_dir_nofollow(sdir, sname)?;
            // opened as it is now: a symlink swapped in since the look is refused
            let d = open_dir_nofollow(ddir, dname)?;
            children(&s, &d, m)?;
            // the folder's own owner, mode, attributes and times as in the snapshot when it
            // is overwritten; skip and keep both leave the folder there as it is
            if m.conflict == RestoreConflict::Overwrite {
                folder_meta(&s, &d, &sm);
            }
            let _ = unlinkat(sdir, sname, UnlinkatFlags::RemoveDir);
            return Ok(());
        }
        Some(_) => match m.conflict {
            RestoreConflict::Overwrite => unlinkat(ddir, dname, UnlinkatFlags::NoRemoveDir)?,
            RestoreConflict::Skip => {
                m.kept += open_dir_nofollow(sdir, sname).map(|s| count_at(&s)).unwrap_or(0);
                return Ok(());
            }
            RestoreConflict::KeepBoth => name = free_name(ddir, dname, &m.date, true)?,
        },
        None => {}
    }
    let renamed = name.as_c_str() != dname;
    // counted before it moves, in the staging folder only root can enter
    let files = open_dir_nofollow(sdir, sname).map(|s| count_at(&s)).unwrap_or(0);
    let r = if renamed {
        rename_noreplace(sdir, sname, ddir, &name).map_err(|e| Errno::from_raw(e.raw_os_error().unwrap_or(libc::EIO)))
    } else {
        renameat(sdir, sname, ddir, name.as_c_str())
    };
    match r {
        Err(Errno::EXDEV) => {
            mkdirat(ddir, name.as_c_str(), Mode::from_bits_truncate(0o700))?;
            let s = open_dir_nofollow(sdir, sname)?;
            let d = open_dir_nofollow(ddir, &name)?;
            children(&s, &d, m)?;
            folder_meta(&s, &d, &sm);
            if renamed {
                m.renamed += 1;
            }
            Ok(())
        }
        Err(e) => Err(e.into()),
        Ok(()) => {
            m.files += files;
            if renamed {
                m.renamed += 1;
            }
            Ok(())
        }
    }
}

/// The files (anything but folders) below the open folder `dir`, each folder opened from its
/// parent's descriptor without following a symlink.
fn count_at(dir: &std::fs::File) -> u64 {
    entry_names(dir)
        .unwrap_or_default()
        .iter()
        .map(|n| match open_dir_nofollow(dir, n) {
            Ok(sub) => count_at(&sub),
            Err(e) if matches!(e.raw_os_error(), Some(libc::ENOTDIR) | Some(libc::ELOOP)) => 1,
            Err(_) => 0,
        })
        .sum()
}

/// A file or symlink copied next to the destination entry and renamed over it (another
/// filesystem): the copy is made with `O_CREAT|O_EXCL|O_NOFOLLOW` in the destination
/// folder's descriptor, and gets its owner, mode and time on its own descriptor. `false`:
/// a device, pipe or socket, not copied. A copy that fails (disk full) leaves nothing behind.
fn copy_across_at(sdir: &std::fs::File, sname: &CStr, ddir: &std::fs::File, dname: &CStr, sm: &nix::sys::stat::FileStat) -> std::io::Result<bool> {
    use nix::fcntl::renameat;
    use nix::unistd::{UnlinkatFlags, unlinkat};
    use std::hash::{Hash, Hasher};
    // not made of the name itself: a name near the 255-byte limit leaves no room to add to it
    let mut h = std::hash::DefaultHasher::new();
    dname.to_bytes().hash(&mut h);
    let tmp = CString::new(format!(".rynas-restore-{:016x}", h.finish()))?;
    let _ = unlinkat(ddir, tmp.as_c_str(), UnlinkatFlags::NoRemoveDir);
    let done = copy_to_new(sdir, sname, ddir, &tmp, sm).and_then(|copied| {
        if copied {
            renameat(ddir, tmp.as_c_str(), ddir, dname)?;
        }
        Ok(copied)
    });
    if done.is_err() {
        let _ = unlinkat(ddir, tmp.as_c_str(), UnlinkatFlags::NoRemoveDir);
    }
    done
}

/// The copy of [`copy_across_at`] under its temporary name `tmp`.
fn copy_to_new(sdir: &std::fs::File, sname: &CStr, ddir: &std::fs::File, tmp: &CStr, sm: &nix::sys::stat::FileStat) -> std::io::Result<bool> {
    use nix::fcntl::{AtFlags, OFlag, openat, readlinkat};
    use nix::sys::stat::{Mode, fchmod};
    use nix::unistd::{Gid, Uid, fchown, fchownat, symlinkat};
    let (uid, gid) = (Some(Uid::from_raw(sm.st_uid)), Some(Gid::from_raw(sm.st_gid)));
    let kind = sm.st_mode & libc::S_IFMT;
    if kind == libc::S_IFLNK {
        let target = readlinkat(sdir, sname)?;
        symlinkat(target.as_os_str(), ddir, tmp)?;
        let _ = fchownat(ddir, tmp, uid, gid, AtFlags::AT_SYMLINK_NOFOLLOW);
    } else if kind == libc::S_IFREG {
        let mut from = std::fs::File::from(openat(sdir, sname, OFlag::O_RDONLY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC, Mode::empty())?);
        let mut to = std::fs::File::from(openat(
            ddir,
            tmp,
            OFlag::O_WRONLY | OFlag::O_CREAT | OFlag::O_EXCL | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
            Mode::from_bits_truncate(0o600),
        )?);
        std::io::copy(&mut from, &mut to)?;
        // the owner first: a chown after the mode would clear its set-id bits
        let _ = fchown(&to, uid, gid);
        fchmod(&to, Mode::from_bits_truncate(sm.st_mode & 0o7777))?;
        // extended attributes and ACLs, as the restore wrote them in the staging folder
        copy_xattrs(&from, &to);
        if let Ok(t) = from.metadata().and_then(|x| x.modified()) {
            let _ = to.set_modified(t);
        }
    } else {
        // devices, fifos, sockets: left in the staging folder (removed after)
        return Ok(false);
    }
    Ok(true)
}

async fn download(
    State(st): State<RsState>,
    Path(name): Path<String>,
    Query(q): Query<BrowseQuery>,
) -> Res<Response> {
    let s = svc(&st)?;
    check_name(&name)?;
    check_snapshot_id(&q.snapshot)?;
    check_inner_path(&q.path)?;
    let scope = scope_of(&s, &name).await;
    let (job, sec) = {
        let (s2, n) = (s.clone(), name.clone());
        blocking(&s.prot, move |_| applied_job(&s2, &n)).await?
    };
    download_in(&s, &job, &sec, Some(scope), q).await
}

/// One file of a version of `job`'s repository, streamed (the job routes and the added
/// repositories').
async fn download_in(
    s: &Arc<ResticSvc>,
    job: &BackupJob,
    sec: &JobSecrets,
    scope: Option<SnapshotScope>,
    q: BrowseQuery,
) -> Res<Response> {
    // B6 (part 2): streamed from the worker whatever its size (before: written whole below
    // rynasd's state first, at most 64 MiB)
    files::download_file(s, job, sec, scope, q).await
}

/// `<state>/backup/dl`: downloads in flight (emptied at rynasd's start).
fn dl_dir(state_dir: &FsPath) -> PathBuf {
    status::dir(state_dir).join("dl")
}

/// `attachment` with an ASCII `filename` and, for other names, `filename*` (RFC 6266/5987).
fn content_disposition(name: &str) -> String {
    let name = if name.is_empty() { "file" } else { name };
    let ascii: String = name
        .chars()
        .map(|c| if c.is_ascii() && !c.is_ascii_control() && c != '"' && c != '\\' { c } else { '_' })
        .collect();
    if ascii == name {
        return format!("attachment; filename=\"{ascii}\"");
    }
    let mut enc = String::new();
    for b in name.bytes() {
        if b.is_ascii_alphanumeric() || b"!#$&+-.^_`|~".contains(&b) {
            enc.push(b as char);
        } else {
            enc.push_str(&format!("%{b:02X}"));
        }
    }
    format!("attachment; filename=\"{ascii}\"; filename*=UTF-8''{enc}")
}

// ---- recovery at rynasd's start (review H2) ----

/// What recovery does to the system (a fake in the tests).
pub trait RecoverHost: Send + Sync {
    /// Stops every unit whose name starts with `prefix`; the names stopped.
    fn stop_units(&self, prefix: &str) -> Vec<String>;
    fn start_containers(&self, ids: &[String]) -> Result<(), String>;
    /// Deletes the read-only snapshot `path` (a btrfs subvolume).
    fn destroy_snapshot(&self, path: &FsPath) -> Result<(), String>;
}

/// The real system: `systemctl`, `docker`, btrfs ioctls.
pub struct HostRecover;

impl RecoverHost for HostRecover {
    fn stop_units(&self, prefix: &str) -> Vec<String> {
        let out = std::process::Command::new("systemctl")
            .args(["list-units", "--all", "--plain", "--no-legend", "--type=service"])
            .arg(format!("{prefix}*"))
            .env_clear()
            .env("PATH", "/usr/sbin:/usr/bin:/sbin:/bin")
            .output();
        let Ok(out) = out else { return Vec::new() };
        let names: Vec<String> = String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter_map(|l| l.split_whitespace().next())
            .filter(|u| u.starts_with(prefix) && u.ends_with(".service"))
            .map(str::to_string)
            .collect();
        for u in &names {
            let _ = std::process::Command::new("systemctl")
                .args(["stop", u])
                .env_clear()
                .env("PATH", "/usr/sbin:/usr/bin:/sbin:/bin")
                .status();
        }
        names
    }

    fn start_containers(&self, ids: &[String]) -> Result<(), String> {
        let st = std::process::Command::new("docker")
            .arg("start")
            .args(ids)
            .env_clear()
            .env("PATH", "/usr/sbin:/usr/bin:/sbin:/bin")
            .output()
            .map_err(|e| e.to_string())?;
        if st.status.success() {
            Ok(())
        } else {
            Err(String::from_utf8_lossy(&st.stderr).trim().to_string())
        }
    }

    fn destroy_snapshot(&self, path: &FsPath) -> Result<(), String> {
        let (parent, name) = (path.parent().ok_or("no parent")?, path.file_name().ok_or("no name")?);
        let d = rynas_btrfs::ioctl::open_dir(parent).map_err(|e| e.to_string())?;
        rynas_btrfs::ioctl::destroy_subvolume(&d, &name.to_string_lossy()).map_err(|e| e.to_string())?;
        let _ = std::fs::remove_dir(parent);
        Ok(())
    }
}

/// Whether `path` is one of `job`'s temporary snapshots (`…/.rynas-backup/<job>-<n>`):
/// recovery never deletes anything else.
fn is_temp_snapshot(path: &FsPath, job: &str) -> bool {
    let parent_ok = path
        .parent()
        .and_then(|p| p.file_name())
        .is_some_and(|n| n == ".rynas-backup");
    let name_ok = path
        .file_name()
        .and_then(|n| n.to_str())
        .and_then(|n| n.strip_prefix(job)?.strip_prefix('-'))
        .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()));
    path.is_absolute() && parent_ok && name_ok
}

/// What runs cut short by a rynasd stop still owe, for [`recover`] once Docker answers.
#[derive(Default)]
pub struct Owed {
    /// Containers they had stopped and that did not start again: (job, ids). After a power
    /// cut rynasd may be up before Docker, which leaves them off: nobody else starts them.
    pub containers: Vec<(String, Vec<String>)>,
    /// The `always` after-backup hooks: (job, apps with only those hooks).
    pub hooks: Vec<(String, Vec<AppBackup>)>,
}

/// The start of a cut-short run's error while the stacks it had stopped are still off.
const STILL_STOPPED: &str = "interrupted: rynasd stopped during the run; the stacks it had stopped were not started again: ";

/// The result of a run cut short by a rynasd stop. With `still_stopped` (why its stacks are
/// not back) it shows as a failure: of an interruption the interface says that everything was
/// put back.
fn set_interrupted(st: &mut BackupStatus, still_stopped: Option<String>) {
    st.interrupted = still_stopped.is_none();
    st.last_error = Some(match still_stopped {
        None => "interrupted: rynasd stopped during the run".into(),
        Some(e) => format!("{STILL_STOPPED}{e}"),
    });
}

/// Puts back what runs cut short by a rynasd stop left: worker units stopped, Docker
/// containers started, temporary snapshots deleted, downloads in flight removed. Never waits
/// for Docker: a new run of the job may start meanwhile, with temporary snapshots of the same
/// names and a status of its own. The lines say what was done (for the log); what the runs
/// still owe is answered, taken out of the state (done once, at this start).
pub fn recover_with(state_dir: &FsPath, host: &dyn RecoverHost) -> (Vec<String>, Owed) {
    let mut log = Vec::new();
    let mut owed = Owed::default();
    for u in host.stop_units(rynas_backup::runner::UNIT_PREFIX) {
        log.push(format!("leftover worker unit {u} stopped"));
    }
    let _ = std::fs::remove_dir_all(dl_dir(state_dir));
    let dir = status::dir(state_dir);
    for e in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
        let n = e.file_name().to_string_lossy().into_owned();
        let Some(job) = n.strip_suffix(".json") else { continue };
        if !rynas_backup::valid_job_name(job) {
            continue;
        }
        let mut st = status::read(state_dir, job);
        let Some(run) = st.run.take() else { continue };
        let mut still_stopped = None;
        if !run.stopped_containers.is_empty() {
            match host.start_containers(&run.stopped_containers) {
                Ok(()) => log.push(format!("{job}: {} stopped containers started again", run.stopped_containers.len())),
                Err(e) => {
                    log.push(format!("{job}: starting the stopped containers failed, tried again once Docker answers: {e}"));
                    owed.containers.push((job.to_string(), run.stopped_containers.clone()));
                    still_stopped = Some(e);
                }
            }
        }
        for p in &run.temp_snapshots {
            let p = FsPath::new(p);
            if !is_temp_snapshot(p, job) {
                log.push(format!("{job}: {} is not a temporary snapshot of the job, left alone", p.display()));
                continue;
            }
            if std::fs::symlink_metadata(p).is_err() {
                continue;
            }
            match host.destroy_snapshot(p) {
                Ok(()) => log.push(format!("{job}: temporary snapshot {} deleted", p.display())),
                Err(e) => log.push(format!("{job}: temporary snapshot {} not deleted: {e}", p.display())),
            }
        }
        let _ = std::fs::remove_dir_all(dir.join(format!("config-{job}")));
        // B2: the apps' manifests and dumps of the run
        apps::recover(job, &run.app_staging, &mut log);
        if !run.owed_hooks.is_empty() {
            let names: Vec<&str> = run.owed_hooks.iter().map(|a| a.stack.as_str()).collect();
            log.push(format!("{job}: after-backup hooks of {} owed, run once Docker answers", names.join(", ")));
            owed.hooks.push((job.to_string(), run.owed_hooks.clone()));
        }
        if st.last_end_ms.is_none_or(|t| t < run.started_ms) {
            st.last_end_ms = Some(rynas_tasks::now_ms());
            set_interrupted(&mut st, still_stopped);
        }
        if let Err(e) = status::write(state_dir, job, &st) {
            log.push(format!("{job}: status not written: {e}"));
        }
    }
    (log, owed)
}

/// How long what a stop left owed waits for Docker after rynasd's start.
const OWED_DOCKER_WAIT: Duration = Duration::from_secs(600);

/// The containers a cut-short run of `job` had stopped, now that Docker answers. The job's
/// result says how it went, unless a new run wrote its own meanwhile.
async fn start_owed(s: &ResticSvc, job: &str, ids: &[String]) {
    let r = rynas_tasks::Cmd::new("docker")
        .args(["start"])
        .args(ids)
        .timeout(Duration::from_secs(300))
        .run(None, None)
        .await;
    let failed = match r {
        Ok(o) if o.success() => None,
        Ok(o) => Some(o.stderr.trim().to_string()),
        Err(e) => Some(e.to_string()),
    };
    match &failed {
        None => tracing::warn!(target: "rynas::audit", "backup {job}: {} stopped containers started again", ids.len()),
        Some(e) => tracing::warn!(target: "rynas::audit", "backup {job}: starting the stopped containers failed: {e}"),
    }
    let mut st = status::read(&s.prot.state_dir, job);
    if st.last_error.as_deref().is_some_and(|e| e.starts_with(STILL_STOPPED)) {
        set_interrupted(&mut st, failed);
        let _ = status::write(&s.prot.state_dir, job, &st);
    }
}

/// What runs cut short by a stop owe ([`recover_with`]), once Docker answers (up to
/// [`OWED_DOCKER_WAIT`]): their containers first, the hooks run inside them. A hook that
/// fails, or Docker that never answers, is a notification to the administrator (an app may be
/// left in its backup state).
async fn run_owed(s: Arc<ResticSvc>, owed: Owed) {
    let until = Instant::now() + OWED_DOCKER_WAIT;
    let docker_up = loop {
        let info = rynas_tasks::Cmd::new("docker")
            .args(["info", "--format", "{{.ServerVersion}}"])
            .timeout(Duration::from_secs(30))
            .run(None, None)
            .await;
        if info.is_ok_and(|o| o.success()) {
            break true;
        }
        if Instant::now() > until {
            break false;
        }
        tokio::time::sleep(Duration::from_secs(5)).await;
    };
    if docker_up {
        for (job, ids) in &owed.containers {
            start_owed(&s, job, ids).await;
        }
    }
    for (job, apps) in owed.hooks {
        let stacks: Vec<String> = apps.iter().map(|a| a.stack.clone()).collect();
        let failures = if docker_up {
            let j = job.clone();
            let log: hooks::LogFn = Arc::new(move |l: &str| tracing::warn!(target: "rynas::audit", "backup {j}: owed hook: {l}"));
            hooks::run_owed(&job, &apps, log).await
        } else {
            vec![format!("Docker did not answer within {} s of rynasd's start", OWED_DOCKER_WAIT.as_secs())]
        };
        if failures.is_empty() {
            tracing::warn!(target: "rynas::audit", "backup {job}: owed after-backup hooks of {} ran", stacks.join(", "));
        } else {
            alerts::hooks_owed(&s, &job, &stacks, &failures);
        }
    }
}

/// At rynasd's start: [`recover_with`] on the real system (not in `--dry-system`, which
/// never stops containers nor takes snapshots), then the files of removed jobs. The
/// `always` after-backup hooks those runs owed run in the background once Docker answers.
/// From then on every change of a changeset sweeps again (B3: staged re-attaches).
pub async fn recover(s: Arc<ResticSvc>) {
    let s2 = s.clone();
    let owed = tokio::task::spawn_blocking(move || {
        let mut owed = Owed::default();
        if !s2.dry {
            let (log, o) = recover_with(&s2.prot.state_dir, &HostRecover);
            for l in log {
                tracing::warn!(target: "rynas::audit", "backup recovery: {l}");
            }
            owed = o;
        } else {
            let _ = std::fs::remove_dir_all(dl_dir(&s2.prot.state_dir));
        }
        sweep(&s2);
        owed
    })
    .await
    .unwrap_or_default();
    if !owed.containers.is_empty() || !owed.hooks.is_empty() {
        tokio::spawn(run_owed(s.clone(), owed));
    }
    // B3: a staged re-attach goes with its change as soon as it is discarded, and settles
    // when applied (package D): looked at with every change of a changeset
    // the SMB share of the versions: its mount never outlives the settings it was made from
    let mut pending = s.prot.ops.subscribe_pending();
    let s2 = s.clone();
    versions_share::settings_changed(&s2);
    tokio::spawn(async move {
        use tokio::sync::broadcast::error::RecvError;
        while let Ok(_) | Err(RecvError::Lagged(_)) = pending.recv().await {
            let s3 = s2.clone();
            let _ = tokio::task::spawn_blocking(move || {
                sweep(&s3);
                versions_share::settings_changed(&s3);
            })
            .await;
        }
    });
    // an upgraded NAS: the host each job's snapshots carry, before any job uses it
    settle_identity(&s).await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn helpers() {
        assert_eq!(bytes(512), "512 B");
        assert_eq!(bytes(1536), "1.50 KiB");
        assert!(check_snapshot_id("latest").is_ok());
        assert!(check_snapshot_id("0123abcd").is_ok());
        assert!(check_snapshot_id("../x").is_err());
        assert!(check_inner_path("/a/../b").is_err());
        assert!(check_inner_path("/volume1/docs/a b.txt").is_ok());
        let r = TestRequest {
            destination: Destination::Local { path: "/x/y".into() },
            secrets: DestinationSecrets {
                password: "ssh-ed25519 AAAA x".into(),
                ..Default::default()
            },
            job: None,
            repository_password: String::new(),
        };
        assert_eq!(req_public_key(&r), Some("ssh-ed25519 AAAA x"));
    }

    /// One retention preview: the job's real versions are previewed by
    /// `POST …/plan/retention` (the run's own engine, `WorkerOp::Retain` dry run); the old
    /// `GET …/preview-retention` (plain forget, blind to thinning and protection) is gone.
    #[tokio::test]
    async fn the_retention_preview_has_one_path() {
        use tower::ServiceExt;
        let call = |method: &str, uri: &str| {
            axum::http::Request::builder()
                .method(method)
                .uri(uri)
                .header("content-type", "application/json")
                .body(axum::body::Body::from("{}"))
                .unwrap()
        };
        let old = router(None)
            .oneshot(call("GET", "/v1/backup/restic/jobs/j/preview-retention"))
            .await
            .unwrap();
        assert_eq!(old.status(), StatusCode::NOT_FOUND);
        let plan = router(None).oneshot(call("POST", "/v1/backup/restic/plan/retention")).await.unwrap();
        assert_eq!(plan.status(), StatusCode::SERVICE_UNAVAILABLE);
    }

    #[test]
    fn a_version_that_is_not_there_is_not_found_in_plain_words() {
        use rynas_api_types::backup::WORKER_SNAPSHOT_MISSING;
        let e = worker_error(format!("{WORKER_SNAPSHOT_MISSING}0123abcd"));
        assert_eq!((e.0, e.code()), (StatusCode::NOT_FOUND, error_codes::NOT_FOUND));
        assert_eq!(e.2, "version 0123abcd not found");
        // an older worker's engine text is not passed on
        for raw in ["No suitable id found for `0123abcd`.", "No snapshots found. Please make sure there are snapshots in the repository."] {
            let e = worker_error(raw.into());
            assert_eq!(e.0, StatusCode::NOT_FOUND);
            assert!(!e.2.contains("suitable") && !e.2.contains("Please"), "{}", e.2);
        }
        let e = worker_error("backend: connection refused".into());
        assert_eq!((e.0, e.code()), (StatusCode::BAD_GATEWAY, error_codes::BACKEND_UNAVAILABLE));
    }

    #[test]
    fn the_snapshot_identity_is_recorded_at_start_and_survives_a_rename() {
        // a new install: its own name, its machine tag, no claim on untagged snapshots
        let d = tempfile::tempdir().unwrap();
        let id = load_identity(d.path(), "nas", Some("0123456789abcdef\n"));
        assert_eq!((id.host.as_str(), id.legacy), ("nas", false));
        assert!(id.probe.is_empty() && id.machine.starts_with(MACHINE_TAG_PREFIX));
        assert_eq!(id.machine, machine_tag(Some("0123456789abcdef")));
        assert_ne!(id.machine, machine_tag(Some("fedcba9876543210")));
        assert!(!id.machine.contains("0123456789abcdef"));
        // the start after a rename finds the record: same host, same tag
        let again = load_identity(d.path(), "store", Some("other"));
        assert_eq!(again, id);
        assert_eq!(again.scope("docs").host, "nas");
        assert!(d.path().join("backup/snapshot-identity").exists());

        // an upgrade: jobs ran before, their snapshots carry no machine tag
        let d = tempfile::tempdir().unwrap();
        let dir = d.path().join("backup");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("docs.json"), "{}").unwrap();
        std::fs::write(dir.join("media.secrets"), "x").unwrap();
        let id = load_identity(d.path(), "nas", None);
        assert!(id.legacy);
        assert_eq!(id.probe, ["docs"]);
        let sc = id.scope("docs");
        assert!(sc.owns("nas", &[]) && !sc.owns("other", &[]));
        // a job found with another host keeps it
        let mut id = id;
        id.jobs.insert("docs".into(), "old".into());
        assert_eq!(id.scope("docs").host, "old");
        assert_eq!(id.scope("media").host, "nas");

        // the record of an earlier rynasd (host name alone) is kept: nothing to look up
        let d = tempfile::tempdir().unwrap();
        let dir = d.path().join("backup");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("snapshot-host"), "first\n").unwrap();
        std::fs::write(dir.join("docs.json"), "{}").unwrap();
        let id = load_identity(d.path(), "renamed", None);
        assert_eq!((id.host.as_str(), id.legacy), ("first", true));
        assert!(id.probe.is_empty());
        // an unreadable record is made again
        std::fs::write(dir.join("snapshot-identity"), "{").unwrap();
        assert_eq!(load_identity(d.path(), "renamed", None).host, "first");
    }

    #[test]
    fn an_upgraded_job_keeps_the_host_of_its_snapshots() {
        let snap = |host: &str, tags: &[&str]| SnapshotEntry {
            id: "1".into(),
            time_ms: 0,
            hostname: host.into(),
            paths: vec![],
            tags: tags.iter().map(|t| t.to_string()).collect(),
            files: None,
            bytes: None,
            added_bytes: None,
            summary: None,
            delete_protected: false,
        };
        // renamed outside rynas before the upgrade: its snapshots carry the old name
        assert_eq!(adopted_host(&[snap("old", &["rynas"]), snap("old", &[])], "nas"), Some("old".into()));
        // some carry the running name, or several writers: nothing adopted
        assert_eq!(adopted_host(&[snap("old", &[]), snap("nas", &[])], "nas"), None);
        assert_eq!(adopted_host(&[snap("a", &[]), snap("b", &[])], "nas"), None);
        assert_eq!(adopted_host(&[], "nas"), None);
        // snapshots with a machine tag are not from before the upgrade
        assert_eq!(adopted_host(&[snap("x", &["rynas-machine:1"])], "nas"), None);
    }

    #[test]
    fn encrypted_folders_are_backed_up_as_ciphertext() {
        let d = tempfile::tempdir().unwrap();
        let place = d.path().to_string_lossy().into_owned();
        let mount = format!("{place}/secret");
        let cipher = format!("{place}/.rynas-crypt/secret");
        std::fs::create_dir_all(&mount).unwrap();
        std::fs::create_dir_all(&cipher).unwrap();
        // a plain folder is read as it is
        assert_eq!(backup_path(&format!("{place}/plain"), false).unwrap(), format!("{place}/plain"));
        // an encrypted share without its ciphertext fails: never an empty snapshot
        let e = backup_path(&mount, true).unwrap_err();
        assert!(e.contains("missing"), "{e}");
        std::fs::write(format!("{cipher}/gocryptfs.conf"), "{}").unwrap();
        assert_eq!(backup_path(&mount, true).unwrap(), cipher);
        // a folder source on the mount point of an encrypted folder too
        assert_eq!(backup_path(&mount, false).unwrap(), cipher);
    }

    #[test]
    fn repository_lock_per_key_and_own_release() {
        let mut r = HashMap::new();
        // two jobs on one repository: the second is refused
        try_reserve(&mut r, "s3:/b/nas1", "docs", 1).unwrap();
        let e = try_reserve(&mut r, "s3:/b/nas1", "photos", 2).unwrap_err();
        assert!(e.contains("in use by job docs"), "{e}");
        assert!(try_reserve(&mut r, "s3:/b/nas1", "docs", 3).unwrap_err().contains("is busy"));
        // another repository is free
        try_reserve(&mut r, "s3:/b/nas2", "photos", 4).unwrap();
        // a refused request never frees the holder's slot
        release(&mut r, "s3:/b/nas1", 2);
        assert!(r.contains_key("s3:/b/nas1"));
        release(&mut r, "s3:/b/nas1", 1);
        assert!(!r.contains_key("s3:/b/nas1"));
    }

    struct FakeHost {
        calls: Mutex<Vec<String>>,
    }

    impl RecoverHost for FakeHost {
        fn stop_units(&self, prefix: &str) -> Vec<String> {
            self.calls.lock().unwrap().push(format!("stop {prefix}*"));
            vec![format!("{prefix}docs-1-0.service")]
        }
        fn start_containers(&self, ids: &[String]) -> Result<(), String> {
            self.calls.lock().unwrap().push(format!("start {}", ids.join(" ")));
            Ok(())
        }
        fn destroy_snapshot(&self, path: &FsPath) -> Result<(), String> {
            self.calls.lock().unwrap().push(format!("destroy {}", path.display()));
            std::fs::remove_dir(path).map_err(|e| e.to_string())
        }
    }

    #[test]
    fn recovery_after_a_stop_mid_run() {
        let t = tempfile::tempdir().unwrap();
        let state = t.path().join("state");
        let snap = t.path().join("volume1/.rynas-backup/docs-0");
        std::fs::create_dir_all(&snap).unwrap();
        let foreign = t.path().join("volume1/docs");
        std::fs::create_dir_all(&foreign).unwrap();
        let st = BackupStatus {
            last_ok_ms: Some(1),
            run: Some(RunState {
                started_ms: 10,
                unit: Some("rynas-backup-docs-1-0.service".into()),
                stopped_containers: vec!["db".into(), "app".into()],
                temp_snapshots: vec![
                    snap.display().to_string(),
                    // recorded but never created
                    t.path().join("volume1/.rynas-backup/docs-1").display().to_string(),
                    // never deleted: not a temporary snapshot of the job
                    foreign.display().to_string(),
                ],
                owed_hooks: vec![rynas_api_types::backup::AppBackup::new("wiki")],
                ..Default::default()
            }),
            ..Default::default()
        };
        status::write(&state, "docs", &st).unwrap();
        status::write(&state, "idle", &BackupStatus::default()).unwrap();
        std::fs::create_dir_all(dl_dir(&state).join("dl-x")).unwrap();
        let host = FakeHost { calls: Mutex::new(Vec::new()) };
        let (log, owed) = recover_with(&state, &host);
        // the hooks the run owed are answered, to run once Docker answers
        assert_eq!(owed.hooks.len(), 1);
        assert_eq!((owed.hooks[0].0.as_str(), owed.hooks[0].1[0].stack.as_str()), ("docs", "wiki"));
        assert!(owed.containers.is_empty(), "started at once");
        assert!(log.iter().any(|l| l.contains("after-backup hooks of wiki owed")), "{log:?}");
        let calls = host.calls.lock().unwrap().clone();
        assert_eq!(
            calls,
            vec![
                "stop rynas-backup-*".to_string(),
                "start db app".into(),
                format!("destroy {}", snap.display()),
            ]
        );
        assert!(!snap.exists() && foreign.exists());
        assert!(log.iter().any(|l| l.contains("left alone")), "{log:?}");
        assert!(!dl_dir(&state).exists());
        let after = status::read(&state, "docs");
        assert!(after.run.is_none());
        assert_eq!(after.last_ok_ms, Some(1));
        assert!(after.last_error.unwrap().contains("interrupted"));
        assert!(after.interrupted);
        // nothing left to do the second time
        let host = FakeHost { calls: Mutex::new(Vec::new()) };
        let (_, owed) = recover_with(&state, &host);
        assert_eq!(host.calls.lock().unwrap().len(), 1);
        assert!(owed.hooks.is_empty(), "owed hooks run once, at one start");
        assert!(is_temp_snapshot(FsPath::new("/v/.rynas-backup/docs-12"), "docs"));
        assert!(!is_temp_snapshot(FsPath::new("/v/.rynas-backup/docs-a"), "docs"));
        assert!(!is_temp_snapshot(FsPath::new("/v/x/docs-1"), "docs"));
        assert!(!is_temp_snapshot(FsPath::new("/v/.rynas-backup/docsx-1"), "docs"));
    }

    /// Docker not up yet at rynasd's start: the snapshots and the status are settled at once (a
    /// new run may start any moment), the containers are left for when it answers and the job
    /// does not say that all was put back.
    #[test]
    fn recovery_does_not_wait_for_docker() {
        struct NoDocker;
        impl RecoverHost for NoDocker {
            fn stop_units(&self, _: &str) -> Vec<String> {
                Vec::new()
            }
            fn start_containers(&self, _: &[String]) -> Result<(), String> {
                Err("failed to connect to the docker API".into())
            }
            fn destroy_snapshot(&self, path: &FsPath) -> Result<(), String> {
                std::fs::remove_dir(path).map_err(|e| e.to_string())
            }
        }
        let t = tempfile::tempdir().unwrap();
        let state = t.path().join("state");
        let snap = t.path().join("volume1/.rynas-backup/docs-0");
        std::fs::create_dir_all(&snap).unwrap();
        let run = RunState {
            started_ms: 10,
            stopped_containers: vec!["db".into()],
            temp_snapshots: vec![snap.display().to_string()],
            ..Default::default()
        };
        status::write(&state, "docs", &BackupStatus { run: Some(run), ..Default::default() }).unwrap();
        let (_, owed) = recover_with(&state, &NoDocker);
        assert_eq!(owed.containers, [("docs".to_string(), vec!["db".to_string()])]);
        assert!(!snap.exists());
        let mut st = status::read(&state, "docs");
        assert!(st.run.is_none() && !st.interrupted);
        assert!(st.last_error.as_deref().is_some_and(|e| e.starts_with(STILL_STOPPED) && e.contains("docker API")));
        // started later
        set_interrupted(&mut st, None);
        assert!(st.interrupted && !st.last_error.unwrap().contains("stacks"));
    }

    /// "Backups" in File and the SMB share read folders from the read cache: a run or a
    /// prune of the repository (every task through `spawn_locked`, a forget) drops them, so
    /// the next visit sees the new versions and never a removed one.
    #[tokio::test]
    async fn listings_are_read_again_after_a_run_or_a_prune() {
        let job: BackupJob = serde_json::from_value(serde_json::json!({
            "name": "browse-cache", "sources": [], "destination": {"kind": "local", "path": "/volume1/bk"}
        }))
        .unwrap();
        let repo = repo_cache_key(&job);
        let reads = std::sync::atomic::AtomicU32::new(0);
        let read = || async { Ok::<u32, Error>(reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1) };
        let key = "ls:abcd:/volume1/docs";
        assert_eq!(crate::read_cache::cached(&repo, key, read()).await.unwrap(), 1);
        // the same folder again: from the cache
        assert_eq!(crate::read_cache::cached(&repo, key, read()).await.unwrap(), 1);
        // a run (or a prune) changed the repository
        repo_changed(&job);
        assert_eq!(crate::read_cache::cached(&repo, key, read()).await.unwrap(), 2);
        // another job's repository keeps its answers
        let other: BackupJob = serde_json::from_value(serde_json::json!({
            "name": "browse-other", "sources": [], "destination": {"kind": "local", "path": "/volume1/bk2"}
        }))
        .unwrap();
        let orepo = repo_cache_key(&other);
        assert_eq!(crate::read_cache::cached(&orepo, key, read()).await.unwrap(), 3);
        repo_changed(&job);
        assert_eq!(crate::read_cache::cached(&orepo, key, read()).await.unwrap(), 3);
    }

    #[test]
    fn restore_targets_and_in_place_move() {
        let t = tempfile::tempdir().unwrap();
        let vol = t.path().join("volume1");
        std::fs::create_dir_all(vol.join("docs/sub")).unwrap();
        std::fs::create_dir_all(t.path().join("elsewhere")).unwrap();
        std::os::unix::fs::symlink(t.path().join("elsewhere"), vol.join("docs/link")).unwrap();
        let roots = vec![vol.display().to_string()];
        let v = |p: &str| format!("{}/{p}", vol.display());
        assert!(check_target(&v("restore/new"), &roots).is_ok());
        assert!(check_target(&v("docs/sub"), &roots).is_ok());
        // a symlink in any component, the root itself, outside the roots, system paths
        assert!(check_target(&v("docs/link/x"), &roots).unwrap_err().contains("symbolic link"));
        assert!(check_target(&vol.display().to_string(), &roots).is_err());
        assert!(check_target("/rynas-config", &roots).is_err());
        assert!(check_target("/etc/x", &roots).is_err());
        assert!(check_target(&v("a/../b"), &roots).is_err());
        assert!(check_target(&v(".rynas-backup/docs-0"), &roots).is_err());
        assert!(check_target(&v("x\"y"), &roots).is_err());
        // in place: files replaced, folders merged, other files kept
        let dst = vol.join("docs");
        std::fs::write(dst.join("a.txt"), "new local").unwrap();
        std::fs::write(dst.join("keep.txt"), "kept").unwrap();
        std::fs::create_dir(dst.join("was-a-file")).unwrap();
        let staging = staging_for(&dst, 0).unwrap();
        assert!(staging.starts_with(&dst));
        let src = staging.join(dst.strip_prefix("/").unwrap());
        std::fs::create_dir_all(src.join("sub")).unwrap();
        std::fs::write(src.join("a.txt"), "restored").unwrap();
        std::fs::write(src.join("sub/b.txt"), "b").unwrap();
        std::fs::write(src.join("was-a-file"), "f").unwrap();
        let mut m = Moved::default();
        merge_move(&vol, &src, &dst, &mut m).unwrap();
        assert_eq!(std::fs::read_to_string(dst.join("a.txt")).unwrap(), "restored");
        assert_eq!(std::fs::read_to_string(dst.join("sub/b.txt")).unwrap(), "b");
        assert_eq!(std::fs::read_to_string(dst.join("keep.txt")).unwrap(), "kept");
        assert!(dst.join("was-a-file").is_dir());
        assert_eq!(m.files, 2);
        assert_eq!(m.skipped.len(), 1);
        // a missing original: the staging folder goes next to it
        let gone = vol.join("docs/gone/deeper");
        let st2 = staging_for(&gone, 1).unwrap();
        assert_eq!(st2.parent().unwrap(), dst);
        // its parent is gone too: the move starts from the first missing folder
        let src2 = st2.join(gone.strip_prefix("/").unwrap());
        std::fs::create_dir_all(&src2).unwrap();
        std::fs::write(src2.join("c.txt"), "c").unwrap();
        let (from, to) = from_missing_parent(src2, gone.clone());
        assert_eq!(to, vol.join("docs/gone"));
        let mut m = Moved::default();
        merge_move(&vol, &from, &to, &mut m).unwrap();
        assert_eq!(std::fs::read_to_string(gone.join("c.txt")).unwrap(), "c");
        assert_eq!(m.files, 1);
        // nothing missing: the pair as given
        let (from, to) = from_missing_parent(st2.join("x"), dst.join("a.txt"));
        assert_eq!((from, to), (st2.join("x"), dst.join("a.txt")));
    }

    #[test]
    fn chosen_items_with_the_same_name_stay_apart() {
        let v = |l: &[&str]| l.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        // an item inside another chosen one comes with it; a longer name is not inside
        assert_eq!(
            without_nested(&v(&["/v/a/b/c", "/v/a", "/v/ab", "/v/a", "/v/a/b"])),
            v(&["/v/a", "/v/ab"])
        );
        assert_eq!(places_below(&v(&["/v/a/x", "/v/b/y"])), (v(&["x", "y"]), true));
        assert_eq!(places_below(&v(&["/v/a"])), (v(&["a"]), true));
        assert_eq!(
            places_below(&v(&["/v/a/photos", "/v/b/photos", "/v/list.txt"])),
            (v(&["a/photos", "b/photos", "list.txt"]), false)
        );
        assert_eq!(places_below(&v(&["/v/a", "/w/a"])), (v(&["v/a", "w/a"]), false));
        assert_eq!(places_below(&v(&["/v/a/a", "/v/a/b/a"])), (v(&["a", "b/a"]), false));
    }

    /// A share user's symlink in a restore's path is refused or replaced, never written
    /// through (the target folder made in the task, the in-place merge).
    #[test]
    fn restores_never_write_through_symlinks() {
        let t = tempfile::tempdir().unwrap();
        let vol = t.path().join("volume1");
        let elsewhere = t.path().join("elsewhere");
        std::fs::create_dir_all(vol.join("docs")).unwrap();
        std::fs::create_dir_all(&elsewhere).unwrap();
        std::os::unix::fs::symlink(&elsewhere, vol.join("docs/link")).unwrap();
        let roots = vec![vol.display().to_string()];
        let v = |p: &str| format!("{}/{p}", vol.display());
        let empty = |p: &FsPath| std::fs::read_dir(p).unwrap().next().is_none();
        // the target folder: made from the root down, a symlink in its path refused
        make_target(&v("restore/new/deeper"), &roots).unwrap();
        assert!(vol.join("restore/new/deeper").is_dir());
        assert!(make_target(&v("docs/link/x"), &roots).unwrap_err().contains("symbolic link"));
        assert!(empty(&elsewhere));
        // in place: a folder of the path swapped for a symlink stops the move
        let staging = staging_for(&vol.join("docs"), 0).unwrap();
        let src = staging.join(vol.join("docs/link/f").strip_prefix("/").unwrap());
        std::fs::create_dir_all(src.parent().unwrap()).unwrap();
        std::fs::write(&src, "user's content").unwrap();
        assert!(merge_move(&vol, &src, &vol.join("docs/link/f"), &mut Moved::default()).is_err());
        assert!(empty(&elsewhere));
        // a symlink where a restored folder goes is replaced by the folder
        let src = staging.join(vol.join("docs/link").strip_prefix("/").unwrap());
        std::fs::write(src.join("g"), "g").unwrap();
        let mut m = Moved::default();
        merge_move(&vol, &src, &vol.join("docs/link"), &mut m).unwrap();
        assert!(std::fs::symlink_metadata(vol.join("docs/link")).unwrap().is_dir());
        assert_eq!(std::fs::read_to_string(vol.join("docs/link/g")).unwrap(), "g");
        assert_eq!(m.files, 2);
        assert!(empty(&elsewhere));
    }

    /// B6 part 2 review: a share user swaps the staging folder (renamed away, a symlink or a
    /// folder of their own put under its name) between the restore and the move: rynasd
    /// moves only what is in the folder it made (held by its descriptor), never enters the
    /// symlink, and its clean-up never empties the folder put in its place.
    #[test]
    fn a_swapped_staging_folder_leads_nowhere() {
        let t = tempfile::tempdir().unwrap();
        let vol = t.path().join("volume1");
        let dst = vol.join("share/dest");
        let elsewhere = t.path().join("etc");
        std::fs::create_dir_all(&dst).unwrap();
        std::fs::create_dir_all(&elsewhere).unwrap();
        std::fs::write(elsewhere.join("passwd"), "system").unwrap();
        let stage = Staging::new(&vol, &dst, 0).unwrap();
        assert_eq!(stage.path.parent().unwrap(), dst);
        let mode = std::fs::metadata(&stage.path).unwrap().permissions();
        assert_eq!(std::os::unix::fs::PermissionsExt::mode(&mode) & 0o7777, 0o700);
        // the worker's restore, in the folder made
        std::fs::create_dir_all(stage.path.join("docs")).unwrap();
        std::fs::write(stage.path.join("docs/a.txt"), "restored").unwrap();
        // the swap: the real folder renamed, a symlink to the system put in its place
        let real = dst.join("renamed-by-user");
        std::fs::rename(&stage.path, &real).unwrap();
        std::os::unix::fs::symlink(&elsewhere, &stage.path).unwrap();
        let mut m = Moved::for_restore(RestoreConflict::Overwrite);
        merge_staged(&stage, &stage.path.join("docs"), &vol, &dst.join("docs"), &mut m).unwrap();
        assert_eq!(std::fs::read_to_string(dst.join("docs/a.txt")).unwrap(), "restored");
        assert_eq!(std::fs::read_to_string(elsewhere.join("passwd")).unwrap(), "system");
        // a folder of the user's under its name now, with someone's files: left alone
        std::fs::remove_file(&stage.path).unwrap();
        std::fs::create_dir(&stage.path).unwrap();
        std::fs::write(stage.path.join("victim.txt"), "keep").unwrap();
        std::fs::write(real.join("left.txt"), "x").unwrap();
        let name = stage.path.clone();
        drop(stage);
        assert_eq!(std::fs::read_to_string(name.join("victim.txt")).unwrap(), "keep");
        // the real one was emptied through its descriptor
        assert_eq!(std::fs::read_dir(&real).unwrap().count(), 0);
        assert_eq!(std::fs::read_dir(&elsewhere).unwrap().count(), 1);
    }

    /// B6 part 2 review: folders a restore makes take their parent's owner, group and mode
    /// (set-group-id kept), not 0700 root.
    #[test]
    fn new_restore_folders_are_made_like_their_parent() {
        use std::os::unix::fs::PermissionsExt;
        let t = tempfile::tempdir().unwrap();
        let vol = t.path().join("volume1");
        std::fs::create_dir_all(vol.join("share")).unwrap();
        std::fs::set_permissions(vol.join("share"), std::fs::Permissions::from_mode(0o2775)).unwrap();
        let roots = vec![vol.display().to_string()];
        make_target(&format!("{}/share/restored/deeper", vol.display()), &roots).unwrap();
        for p in ["share/restored", "share/restored/deeper"] {
            let m = std::fs::metadata(vol.join(p)).unwrap();
            assert_eq!(m.permissions().mode() & 0o7777, 0o2775, "{p}");
        }
    }

    /// B6 (part 2): the conflict choice on each file, folders always merged, the summary.
    #[test]
    fn restore_conflicts_skip_overwrite_keep_both() {
        use std::os::unix::fs::MetadataExt;
        let t = tempfile::tempdir().unwrap();
        let vol = t.path().join("volume1");
        let setup = |name: &str, n: usize| -> (PathBuf, PathBuf) {
            let dst = vol.join(name);
            std::fs::create_dir_all(dst.join("sub")).unwrap();
            std::fs::write(dst.join("a.txt"), "local").unwrap();
            std::fs::write(dst.join("same.txt"), "same").unwrap();
            std::fs::write(dst.join("sub/b.txt"), "local b").unwrap();
            std::fs::write(dst.join("notes"), "a file where the folder was").unwrap();
            let staging = staging_for(&dst, n).unwrap();
            let src = staging.join("docs");
            std::fs::create_dir_all(src.join("sub")).unwrap();
            std::fs::create_dir_all(src.join("notes")).unwrap();
            std::fs::write(src.join("a.txt"), "restored").unwrap();
            std::fs::write(src.join("new.txt"), "new").unwrap();
            std::fs::write(src.join("sub/b.txt"), "restored b").unwrap();
            std::fs::write(src.join("notes/n.txt"), "n").unwrap();
            // the same file: same size and time
            std::fs::write(src.join("same.txt"), "same").unwrap();
            let when = std::fs::metadata(dst.join("same.txt")).unwrap().modified().unwrap();
            std::fs::File::options().write(true).open(src.join("same.txt")).unwrap().set_modified(when).unwrap();
            std::fs::set_permissions(&src, std::os::unix::fs::PermissionsExt::from_mode(0o750)).unwrap();
            (src, dst)
        };
        let read = |p: PathBuf| std::fs::read_to_string(p).unwrap();
        // skip: everything there stays, only the new file comes
        let (src, dst) = setup("skip", 0);
        let mut m = Moved::for_restore(RestoreConflict::Skip);
        merge_move(&vol, &src, &dst, &mut m).unwrap();
        assert_eq!(read(dst.join("a.txt")), "local");
        assert_eq!(read(dst.join("sub/b.txt")), "local b");
        assert_eq!(read(dst.join("new.txt")), "new");
        assert!(dst.join("notes").is_file());
        assert_eq!((m.files, m.kept, m.renamed, m.error_count), (1, 4, 0, 0));
        assert_ne!(std::fs::metadata(&dst).unwrap().mode() & 0o777, 0o750);
        // overwrite: restored files replace, the folder's mode as in the version
        let (src, dst) = setup("over", 0);
        let mut m = Moved::for_restore(RestoreConflict::Overwrite);
        merge_move(&vol, &src, &dst, &mut m).unwrap();
        assert_eq!(read(dst.join("a.txt")), "restored");
        assert_eq!(read(dst.join("sub/b.txt")), "restored b");
        assert_eq!(read(dst.join("notes/n.txt")), "n");
        assert_eq!(m.files, 5);
        assert_eq!(std::fs::metadata(&dst).unwrap().mode() & 0o777, 0o750);
        // keep both: restored copies next to the files there, the same file once
        let (src, dst) = setup("both", 0);
        let mut m = Moved::for_restore(RestoreConflict::KeepBoth);
        m.date = "2026-12-15".into();
        merge_move(&vol, &src, &dst, &mut m).unwrap();
        assert_eq!(read(dst.join("a.txt")), "local");
        assert_eq!(read(dst.join("a (restored 2026-12-15).txt")), "restored");
        assert_eq!(read(dst.join("sub/b (restored 2026-12-15).txt")), "restored b");
        assert!(dst.join("notes").is_file());
        assert_eq!(read(dst.join("notes (restored 2026-12-15)/n.txt")), "n");
        assert!(!dst.join("same (restored 2026-12-15).txt").exists());
        assert_eq!((m.kept, m.renamed), (1, 3));
        // a second restore the same day: the next free name
        let (src, _) = setup("both", 1);
        merge_move(&vol, &src, &dst, &mut m).unwrap();
        assert_eq!(read(dst.join("a (restored 2026-12-15 2).txt")), "restored");
        assert!(m.summary().starts_with("summary: "));
    }

    #[test]
    fn local_destination_mount_and_excludes_and_names() {
        let mi = "22 1 0:21 / / rw - btrfs /dev/md0 rw\n\
                  30 22 0:40 / /volume1 rw - btrfs /dev/sdb1 rw\n\
                  31 22 8:33 / /media/usb1 rw - ext4 /dev/sdc1 rw\n";
        assert_eq!(mount_point_of("/media/usb1/backup", mi), "/media/usb1");
        assert_eq!(mount_point_of("/media/usb2/backup", mi), "/");
        assert!(check_local_destination("/media/usb1/b", mi).is_ok());
        assert!(check_local_destination("/media/usb2/b", mi).unwrap_err().contains("system disk"));
        // the system volume's folder is a destination chosen on purpose (D-ROOTVOL); the
        // folder itself and the rest of the system disk are not
        assert!(check_local_destination("/srv/rynas/system/backup", mi).is_ok());
        assert!(check_local_destination("/srv/rynas/system", mi).is_err());
        assert!(check_local_destination("/srv/backup", mi).is_err());
        assert_eq!(
            restore_roots(mi),
            vec!["/media/usb1".to_string(), "/srv/rynas/system".into(), "/volume1".into()]
        );
        // anchored excludes follow the snapshot path
        let ex = vec!["*.tmp".to_string(), "/volume1/docs/cache".into(), "/volume1/docsx/a".into()];
        assert_eq!(
            anchored_to(&ex, "/volume1/docs", "/volume1/.rynas-backup/docs-0"),
            vec![
                "*.tmp".to_string(),
                "/volume1/.rynas-backup/docs-0/cache".into(),
                "/volume1/docsx/a".into()
            ]
        );
        assert_eq!(anchored_to(&ex, "/volume1/docs", "/volume1/docs"), ex);
        assert_eq!(content_disposition("a b.txt"), "attachment; filename=\"a b.txt\"");
        assert_eq!(
            content_disposition("perché.txt"),
            "attachment; filename=\"perch_.txt\"; filename*=UTF-8''perch%C3%A9.txt"
        );
        // no nested subvolume outside btrfs
        let t = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(t.path().join("a/b")).unwrap();
        assert_eq!(child_subvolumes(t.path(), 10), (vec![], false));
        assert!(child_subvolumes(t.path(), 1).1);
    }

    #[test]
    fn kept_and_changed_secrets() {
        let job = |d: Destination, pk: &str| BackupJob {
            name: "j".into(),
            description: String::new(),
            sources: vec![BackupSource::Config],
            destination: d,
            retention: Retention::SMART,
            maintenance: Maintenance::default(),
            excludes: vec![],
            use_snapshot: true,
            stop_stacks: vec![],
            bandwidth_kib: 0,
            sealed: Some("x".into()),
            ssh_public_key: pk.into(),
            overrides: Default::default(),
            definition: Default::default(),
            adoption: None,
            restore_test: Default::default(),
        };
        let sec = JobSecrets {
            repository_password: "repo".into(),
            password: "s3secret".into(),
            rclone_config: "[r]".into(),
            ssh_private_key: "KEY".into(),
            ssh_known_hosts: "nas2 ssh-ed25519 A".into(),
        };
        let s3 = |b: &str| Destination::S3 {
            endpoint: String::new(),
            region: String::new(),
            bucket: b.into(),
            prefix: String::new(),
            access_key_id: "AK".into(),
        };
        // same destination: everything kept
        let k = kept_secrets(&job(s3("b"), ""), &job(s3("b"), ""), sec.clone());
        assert_eq!(k.password, "s3secret");
        // another bucket: the secret key is not sent there
        let k = kept_secrets(&job(s3("b"), ""), &job(s3("other"), ""), sec.clone());
        assert!(k.password.is_empty());
        assert_eq!(k.repository_password, "repo");
        let sftp = |h: &str| Destination::Sftp {
            host: h.into(),
            port: 22,
            user: "u".into(),
            path: "/p".into(),
        };
        let k = kept_secrets(&job(sftp("nas2"), "pk"), &job(sftp("NAS2"), "pk"), sec.clone());
        assert_eq!((k.ssh_private_key.as_str(), k.ssh_known_hosts.as_str()), ("KEY", "nas2 ssh-ed25519 A"));
        let k = kept_secrets(&job(sftp("nas2"), "pk"), &job(sftp("nas3"), "pk"), sec.clone());
        assert!(k.ssh_known_hosts.is_empty() && k.ssh_private_key == "KEY");
        // a cloud drive's folder changed: the same remote keeps its configuration
        let rc = |r: &str| Destination::Rclone { remote: r.into() };
        let k = kept_secrets(&job(rc("rynas-drive-ab:old"), ""), &job(rc("rynas-drive-ab:new/sub"), ""), sec.clone());
        assert_eq!(k.rclone_config, "[r]");
        // another remote: not sent there
        let k = kept_secrets(&job(rc("rynas-drive-ab:old"), ""), &job(rc("other:old"), ""), sec.clone());
        assert!(k.rclone_config.is_empty());
        // a refreshed rclone token applies only while the job still holds the old one
        let mut ov = std::collections::BTreeMap::new();
        ov.insert("rclone_config".to_string(), "[r] new token".to_string());
        ov.insert("rclone_config.base".to_string(), "[r]".to_string());
        assert_eq!(apply_overlay(sec.clone(), &ov).rclone_config, "[r] new token");
        let mut saved = sec.clone();
        saved.rclone_config = "[r] typed by the user".into();
        assert_eq!(apply_overlay(saved, &ov).rclone_config, "[r] typed by the user");
        // redaction of the run's error: every secret, however short
        let e = rynas_api_types::backup::redact_secrets("failed: s3secret repo", &sec.values());
        assert_eq!(e, "failed: *** ***");
    }
}
