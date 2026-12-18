//! B3 existing repositories and re-attach (docs/backup/plan.md "B3 API",
//! docs/backup/b3-work-packages.md package D).
//!
//! Any restic repository (a rynas job's, another NAS', one made with restic on a PC) is added
//! with its destination, credentials and password: it must open (400
//! `backup_repository_locked`); it is kept in `<state>/backup/repositories` (secrets sealed,
//! no configuration change, no apply) and can be browsed and restored from at once, with the
//! scope of every owner. rynas never writes into it until a job takes it as its destination:
//! a new job (`DestinationSecrets::from_repository`), or a re-attached one (`…/adopt`) made from
//! a job definition found in it (package C's `definition::read_all`): paths mapped, the old
//! NAS' history continued (its machine tag adopted for that job, `SnapshotIdentity::machines`)
//! or a new one next to it, saved disabled-in-effect: runs refused (409
//! `backup_adopt_unconfirmed`) until `…/jobs/{name}/confirm`.
//!
//! - `GET, POST /v1/backup/restic/repositories` → `[RepositoryView]` / `RepositoryAdd` →
//!   201 `RepositoryView`;
//! - `GET /v1/backup/restic/repositories/discover` → `[FoundRepository]` (restic
//!   repositories in the volumes and disks of this NAS, on demand: `config` + `keys/` +
//!   `data/`, at most 4 levels, never in snapshot, recycle-bin or hidden folders);
//! - `DELETE /v1/backup/restic/repositories/{id}` → 204 (the data stays);
//! - `POST …/repositories/{id}/scan` → 202 `TaskStarted` (task `backup.repository_scan`,
//!   with progress: listing a slow repository and reading its definitions may take longer
//!   than a request may wait), then `GET …/repositories/{id}/scan/{task}` → `RepositoryScan`;
//! - `GET …/repositories/{id}/snapshots`, `…/browse?snapshot=&path=`,
//!   `…/download?snapshot=&path=`, `POST …/repositories/{id}/restore[?confirm=true]` (as a
//!   job's, every owner's versions);
//! - `POST …/repositories/{id}/adopt/plan` (`AdoptRequest`) → `AdoptPlan`;
//! - `POST …/repositories/{id}/adopt` (`AdoptRequest`) → 201 `BackupJobCreated` (staged,
//!   applied with `/v1/config/apply`);
//! - `POST /v1/backup/restic/jobs/{name}/confirm` → 204 (`Adoption::confirmed_ms`).
//!
//! A re-attach is staged configuration, but what it needs besides (the old NAS' machine tag
//! and host for the job, the wait for a confirmation) is state: it is kept as a pending
//! adoption in the same file, written only once the job is staged and tied to it by a unique
//! id the job carries (`BackupJob::adoption`), and settled once that job is applied
//! ([`sweep`], and before each run in [`refuse_if_unconfirmed`]): the snapshot identity gets
//! the job's machine tag, the job's status its [`Adoption`]. A staged re-attach whose change
//! is discarded is forgotten at the next change of a changeset, one never applied after
//! [`PENDING_TTL_MS`]; the identity entries and the status' `adopted` go with the job (or
//! with a change of its destination).

use std::collections::{BTreeMap, HashSet};
use std::path::Path as FsPath;
use std::sync::{Arc, Mutex};

use axum::Json;
use axum::extract::rejection::JsonRejection;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use rynas_api_types::backup::{
    AdoptPlan, AdoptRequest, Adoption, BACKUP_KEY, BackupConfig, BackupJob, BackupJobCreated, BackupSource,
    DEFINITION_TAG, Destination, FoundJob, FoundRepository, JobDefinition, NodeEntry, RepositoryAdd, RepositoryScan,
    RepositoryView, RestoreRequest, Retention, SnapshotEntry, SnapshotScope, TestOutcome, WorkerEvent, WorkerOp,
    WorkerRequest, definition_tag,
};
use rynas_api_types::scheduler::{NotifyPolicy, SchedulerConfig};
use rynas_api_types::{SharesConfig, error_codes};
use rynas_backup::adopt::{self, Here};
use rynas_backup::definition::ReadError;
use rynas_backup::{JobSecrets, Limits, job_tag, normalize_job, repo_key, repo_spec, run_worker, status, task_id_of};
use rynas_scheduler::SCHEDULER_KEY;
use rynas_services::SHARES_KEY;
use rynas_tasks::{CancellationToken, Spawned, TaskCtx};
use serde::{Deserialize, Serialize};

use super::{
    BrowseQuery, READ_TIMEOUT, ResticSvc, RestoreQuery, RsState, audit, check_name, cloud, default_schedule, definition,
    json_body, mountinfo, seal, svc, unseal, unseal_job, write_private_file,
};
use crate::error::created;
use crate::ops::{Error, Res, user};
use crate::protection::{blocking, conflict, invalid, not_found};
use crate::services::docs;

/// A staged re-attach not applied within this long is forgotten.
pub(super) const PENDING_TTL_MS: u64 = 7 * 24 * 3600 * 1000;
/// The old NAS wrote this recently: it may still be running ([`AdoptPlan::writer_recent`]).
const RECENT_MS: u64 = 2 * 24 * 3600 * 1000;
/// Folder levels [`discover`] walks below each volume or disk.
const DISCOVER_DEPTH: usize = 4;
/// A plan reads the version list and one definition: both within this, under the 120 s of
/// rynas-web's proxy and of the interface (each worker operation alone may take 110 s).
const PLAN_BUDGET: std::time::Duration = std::time::Duration::from_secs(100);
/// Finished scans kept for `GET …/scan/{task}` (the oldest go first).
const SCANS_KEPT: usize = 16;

/// Finished scans: (task id, repository id, the scan), oldest first.
static SCANS: Mutex<Vec<(String, String, RepositoryScan)>> = Mutex::new(Vec::new());

/// `<state>/backup/repositories` (no extension: never taken for a job's status or secrets).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct Stored {
    #[serde(default)]
    repositories: Vec<Entry>,
    /// Re-attached jobs by name.
    #[serde(default)]
    adoptions: BTreeMap<String, Pending>,
}

/// An added repository.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct Entry {
    id: String,
    #[serde(default)]
    label: String,
    destination: Destination,
    added_ms: u64,
    #[serde(default)]
    ssh_public_key: String,
    /// The secrets (repository password included), sealed as a job's.
    sealed: String,
}

/// A re-attached job.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Pending {
    /// The re-attach id the staged job carries ([`BackupJob::adoption`]): the record settles
    /// only onto the job with this id, and goes when no staged or applied job has it.
    #[serde(default)]
    id: String,
    /// Who staged it (whose changeset holds the job until it is applied).
    #[serde(default)]
    owner: String,
    adoption: Adoption,
    /// The old NAS' machine tag and host the job continues (empty: a new history).
    #[serde(default)]
    machine: String,
    #[serde(default)]
    host: String,
    /// [`repo_key`] of its destination: a job of that name elsewhere is another job.
    repo: String,
    /// The job was seen applied (its identity and status are set).
    #[serde(default)]
    live: bool,
    /// `backup.adopt_waiting` was sent.
    #[serde(default)]
    notified: bool,
}

/// One read-modify-write of the file at a time.
static FILE: Mutex<()> = Mutex::new(());

fn file_path(state_dir: &FsPath) -> std::path::PathBuf {
    status::dir(state_dir).join("repositories")
}

fn read_file(state_dir: &FsPath) -> Stored {
    std::fs::read(file_path(state_dir))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

fn write_file(state_dir: &FsPath, st: &Stored) -> Res<()> {
    let bytes = serde_json::to_vec_pretty(st).map_err(Error::internal)?;
    write_private_file(&file_path(state_dir), &bytes).map_err(Error::internal)
}

/// Changes the file under its lock.
fn update<T>(state_dir: &FsPath, f: impl FnOnce(&mut Stored) -> Res<T>) -> Res<T> {
    let _g = FILE.lock().unwrap_or_else(|p| p.into_inner());
    let mut st = read_file(state_dir);
    let r = f(&mut st)?;
    write_file(state_dir, &st)?;
    Ok(r)
}

fn valid_id(id: &str) -> bool {
    id.len() == 13 && id.starts_with("repo-") && id[5..].bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

fn new_id() -> String {
    let mut b = [0u8; 4];
    let _ = getrandom::fill(&mut b);
    format!("repo-{}", b.iter().map(|x| format!("{x:02x}")).collect::<String>())
}

/// A re-attach id ([`BackupJob::adoption`]): `adopt-` and 16 random hex digits.
fn new_adoption_id() -> Res<String> {
    let mut b = [0u8; 8];
    getrandom::fill(&mut b).map_err(|e| Error::internal(e.to_string()))?;
    Ok(format!("adopt-{}", b.iter().map(|x| format!("{x:02x}")).collect::<String>()))
}

/// The job a worker reads an added repository as (its id as the name: its cache folder and
/// read cache are its own).
fn synthetic(e: &Entry) -> BackupJob {
    BackupJob {
        name: e.id.clone(),
        description: String::new(),
        sources: vec![BackupSource::Config],
        destination: e.destination.clone(),
        retention: Retention::SMART,
        maintenance: Default::default(),
        excludes: vec![],
        use_snapshot: false,
        stop_stacks: vec![],
        bandwidth_kib: 0,
        sealed: Some(e.sealed.clone()),
        ssh_public_key: e.ssh_public_key.clone(),
        overrides: Default::default(),
        definition: Default::default(),
        adoption: None,
        restore_test: Default::default(),
    }
}

/// The entry `id`, its synthetic job and secrets.
fn find(s: &ResticSvc, id: &str) -> Res<(Entry, BackupJob, JobSecrets)> {
    let e = valid_id(id)
        .then(|| read_file(&s.prot.state_dir).repositories.into_iter().find(|e| e.id == id))
        .flatten()
        .ok_or_else(|| not_found(format!("repository {id}")))?;
    let job = synthetic(&e);
    let sec = unseal_job(s, &job)?;
    Ok((e, job, sec))
}

pub(super) async fn find_async(s: &Arc<ResticSvc>, id: &str) -> Res<(Entry, BackupJob, JobSecrets)> {
    let (s2, id) = (s.clone(), id.to_string());
    blocking(&s.prot, move |_| find(&s2, &id)).await
}

/// The jobs (as `owner` sees them) whose destination is the same repository.
fn used_by(jobs: &[BackupJob], dest: &Destination) -> Vec<String> {
    let k = repo_key(dest);
    jobs.iter().filter(|j| repo_key(&j.destination) == k).map(|j| j.name.clone()).collect()
}

fn view(s: &ResticSvc, e: &Entry, jobs: &[BackupJob]) -> RepositoryView {
    let sec = unseal_job(s, &synthetic(e)).unwrap_or_default();
    RepositoryView {
        id: e.id.clone(),
        label: e.label.clone(),
        destination: e.destination.clone(),
        added_ms: e.added_ms,
        used_by: used_by(jobs, &e.destination),
        has_destination_secret: !sec.password.is_empty(),
        cloud_provider: cloud::provider_of(&sec),
        ssh_public_key: e.ssh_public_key.clone(),
    }
}

fn owner_jobs(s: &ResticSvc, owner: &str) -> Res<Vec<BackupJob>> {
    let (b, _, _): (BackupConfig, BackupConfig, _) = docs(&s.prot.ops.config, owner, BACKUP_KEY)?;
    Ok(b.jobs)
}

pub(super) async fn list(State(st): State<RsState>, h: HeaderMap) -> Res<Json<Vec<RepositoryView>>> {
    let (s, owner) = (svc(&st)?, user(&h)?);
    let s2 = s.clone();
    Ok(Json(
        blocking(&s.prot, move |_| {
            let jobs = owner_jobs(&s2, &owner)?;
            Ok(read_file(&s2.prot.state_dir).repositories.iter().map(|e| view(&s2, e, &jobs)).collect())
        })
        .await?,
    ))
}

/// The destination checked and normalized like a job's.
fn checked_destination(d: &Destination) -> Res<Destination> {
    let mut shape = synthetic(&Entry {
        id: "repo-check".into(),
        label: String::new(),
        destination: d.clone(),
        added_ms: 0,
        ssh_public_key: String::new(),
        sealed: "-".into(),
    });
    shape.name = "check".into();
    Ok(normalize_job(shape).map_err(invalid)?.destination)
}

fn check_label(l: &str) -> Res<String> {
    let l = l.trim();
    if l.chars().count() > 100 || l.chars().any(char::is_control) {
        return Err(Error::invalid("label", "the label has at most 100 characters, no control characters"));
    }
    Ok(l.to_string())
}

pub(super) async fn add(
    State(st): State<RsState>,
    h: HeaderMap,
    body: Result<Json<RepositoryAdd>, JsonRejection>,
) -> Res<Response> {
    let (s, owner) = (svc(&st)?, user(&h)?);
    let req = json_body(body)?;
    let label = check_label(&req.label)?;
    let dest = checked_destination(&req.destination)?;
    if req.repository_password.is_empty() {
        return Err(Error::invalid("repository_password", "the repository password is required"));
    }
    let mut sec = JobSecrets {
        repository_password: req.repository_password.clone(),
        password: req.secrets.password.clone(),
        rclone_config: req.secrets.rclone_config.clone(),
        ..Default::default()
    };
    if let Some(c) = cloud::session_config(&req.secrets.cloud_session, &owner)? {
        sec.rclone_config = c;
    }
    let public = req.ssh_public_key.trim().to_string();
    if let Destination::Sftp { host, port, .. } = &dest {
        let k = s.keys.lock().unwrap_or_else(|p| p.into_inner());
        sec.ssh_private_key = k
            .get(&public)
            .map(|(p, _)| p.clone())
            .ok_or_else(|| Error::invalid("ssh_public_key", "SFTP: generate a key pair first"))?;
        let hk = s.host_keys.lock().unwrap_or_else(|p| p.into_inner());
        if let Some((lines, _)) = hk.get(&format!("{host}:{port}")) {
            sec.ssh_known_hosts = lines.clone();
        }
    }
    if !matches!(dest, Destination::S3 { .. } | Destination::B2 { .. } | Destination::Rest { .. }) {
        sec.password.clear();
    }
    if !matches!(dest, Destination::Rclone { .. }) {
        sec.rclone_config.clear();
    }
    {
        let st = read_file(&s.prot.state_dir);
        if st.repositories.iter().any(|e| repo_key(&e.destination) == repo_key(&dest)) {
            return Err(conflict(error_codes::ALREADY_EXISTS, "this repository is added already"));
        }
    }
    // it must open with the password
    let id = new_id();
    let wreq = WorkerRequest {
        repo: repo_spec(&dest, &sec, 0),
        op: WorkerOp::Test,
        cache_dir: None,
    };
    let limits = Limits {
        timeout: Some(READ_TIMEOUT),
        ..Default::default()
    };
    let mut changed = Vec::new();
    let r = run_worker(&s.launch, &id, &wreq, &CancellationToken::new(), &limits, |ev| {
        if let WorkerEvent::SecretChanged { name, content } = ev {
            changed.push((name.clone(), content.clone()));
        }
    })
    .await;
    match r {
        Ok(WorkerEvent::Test { outcome: TestOutcome::Opens, host_key, .. }) => {
            // SFTP without a key pinned by a test: the one this connection saw
            if let Some(k) = host_key
                && sec.ssh_known_hosts.trim().is_empty()
                && matches!(dest, Destination::Sftp { .. })
            {
                sec.ssh_known_hosts = k;
            }
        }
        Ok(WorkerEvent::Test { outcome: TestOutcome::Empty, .. }) => {
            return Err(not_found(format!("a repository at {}", dest.summary())));
        }
        Ok(WorkerEvent::Test { outcome: TestOutcome::Locked, .. }) => {
            return Err(Error::new(
                StatusCode::BAD_REQUEST,
                error_codes::BACKUP_REPOSITORY_LOCKED,
                "the password does not open this repository".into(),
            )
            .field("repository_password"));
        }
        Ok(WorkerEvent::Test { .. }) => {
            return Err(super::worker_error(format!("{} cannot be reached", dest.summary())));
        }
        Ok(_) => return Err(Error::internal("unexpected answer")),
        Err(e) => return Err(super::worker_error(rynas_api_types::backup::redact_secrets(&e, &sec.values()))),
    }
    // a host key trusted on first use, a refreshed token: kept with the repository
    for (name, content) in changed {
        match JobSecrets::field_of_file(&name) {
            Some("ssh_known_hosts") => sec.ssh_known_hosts = content,
            Some("rclone_config") => sec.rclone_config = content,
            _ => {}
        }
    }
    let (s2, o) = (s.clone(), owner.clone());
    let v = blocking(&s.prot, move |_| {
        if let Destination::Sftp { host, port, .. } = &dest {
            super::take_key(&s2, &public);
            super::take_host_key(&s2, host, *port);
        }
        let e = Entry {
            id: id.clone(),
            label,
            destination: dest.clone(),
            added_ms: rynas_tasks::now_ms(),
            ssh_public_key: if matches!(dest, Destination::Sftp { .. }) { public } else { String::new() },
            sealed: seal(&s2, &sec)?,
        };
        update(&s2.prot.state_dir, |st| {
            if st.repositories.iter().any(|x| repo_key(&x.destination) == repo_key(&dest)) {
                return Err(conflict(error_codes::ALREADY_EXISTS, "this repository is added already"));
            }
            st.repositories.push(e.clone());
            Ok(())
        })?;
        Ok(view(&s2, &e, &owner_jobs(&s2, &o)?))
    })
    .await?;
    audit(&owner, &format!("repository {} ({}) added", v.id, v.destination.summary()));
    Ok(created("/api/v1/backup/restic/repositories", &v.id.clone(), v))
}

/// Folder names [`discover`] never enters.
const SKIP: [&str; 6] = ["#snapshot", "#recycle", "@eaDir", ".snapshots", ".rynas-backup", "@surveillance"];

/// A restic repository: `config` file, `keys/` and `data/` folders.
fn is_repository(d: &FsPath) -> bool {
    let is = |n: &str, dir: bool| {
        std::fs::symlink_metadata(d.join(n)).is_ok_and(|m| if dir { m.is_dir() } else { m.is_file() })
    };
    is("config", false) && is("keys", true) && is("data", true)
}

/// Repositories below `root`, at most `depth` levels down, without following links nor
/// entering hidden, snapshot, recycle-bin or indexing folders, nor a repository.
fn walk(root: &FsPath, depth: usize, out: &mut Vec<String>) {
    if is_repository(root) {
        out.push(root.display().to_string());
        return;
    }
    if depth == 0 {
        return;
    }
    let Ok(rd) = std::fs::read_dir(root) else { return };
    let mut dirs: Vec<_> = rd
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .filter(|e| {
            let n = e.file_name().to_string_lossy().into_owned();
            !n.starts_with('.') && !SKIP.contains(&n.as_str())
        })
        .map(|e| e.path())
        .collect();
    dirs.sort();
    for d in dirs {
        walk(&d, depth - 1, out);
    }
}

pub(super) async fn discover(State(st): State<RsState>, h: HeaderMap) -> Res<Json<Vec<FoundRepository>>> {
    let (s, owner) = (svc(&st)?, user(&h)?);
    let s2 = s.clone();
    Ok(Json(
        blocking(&s.prot, move |_| {
            let mut known: HashSet<String> = owner_jobs(&s2, &owner)?
                .into_iter()
                .map(|j| j.destination)
                .chain(read_file(&s2.prot.state_dir).repositories.into_iter().map(|e| e.destination))
                .filter_map(|d| match d {
                    Destination::Local { path } => Some(path.trim_end_matches('/').to_string()),
                    _ => None,
                })
                .collect();
            known.remove("");
            let mut out = Vec::new();
            for root in super::restore_roots(&mountinfo()) {
                let mut found = Vec::new();
                walk(FsPath::new(&root), DISCOVER_DEPTH, &mut found);
                out.extend(found.into_iter().map(|path| FoundRepository {
                    known: known.contains(&path),
                    path,
                    on: root.clone(),
                }));
            }
            Ok(out)
        })
        .await?,
    ))
}

pub(super) async fn remove(State(st): State<RsState>, h: HeaderMap, Path(id): Path<String>) -> Res<StatusCode> {
    let (s, owner) = (svc(&st)?, user(&h)?);
    let s2 = s.clone();
    let i = id.clone();
    blocking(&s.prot, move |_| {
        update(&s2.prot.state_dir, |st| {
            let n = st.repositories.len();
            st.repositories.retain(|e| e.id != i);
            if st.repositories.len() == n {
                return Err(not_found(format!("repository {i}")));
            }
            Ok(())
        })
    })
    .await?;
    // its cached answers, scans and cache folder go with it
    let _ = std::fs::remove_dir_all(s.cache_root.join(&id));
    SCANS.lock().unwrap_or_else(|p| p.into_inner()).retain(|(_, r, _)| *r != id);
    audit(&owner, &format!("repository {id} removed (its data stays)"));
    Ok(StatusCode::NO_CONTENT)
}

/// Every version of the repository, as a worker lists them (no scope).
async fn all_versions(s: &Arc<ResticSvc>, job: &BackupJob, sec: &JobSecrets) -> Res<Vec<SnapshotEntry>> {
    // read each time: the jobs writing into it invalidate their own kept answers, not the
    // repository's
    match super::read_op_in(s, job, sec, WorkerOp::Snapshots { scope: None }).await? {
        WorkerEvent::Snapshots { list } => Ok(list),
        _ => Err(Error::internal("unexpected answer")),
    }
}

/// The machine tag of a version.
fn machine_of(e: &SnapshotEntry) -> &str {
    e.tags
        .iter()
        .find(|t| t.starts_with(rynas_api_types::backup::MACHINE_TAG_PREFIX))
        .map(String::as_str)
        .unwrap_or_default()
}

/// A definition read back: the job it names (from its version's tags when it could not be
/// read) and what was read.
struct Def {
    job: String,
    snapshot: String,
    time_ms: u64,
    read: Result<JobDefinition, ReadError>,
}

/// The definitions of the repository (package C), with the names of their jobs.
async fn definitions(s: &Arc<ResticSvc>, e: &Entry, sec: &JobSecrets, list: &[SnapshotEntry], ctx: &TaskCtx) -> Result<Vec<Def>, String> {
    let spec = repo_spec(&e.destination, sec, 0);
    let found = definition::read_all(s, &spec, &e.id, list, ctx).await?;
    Ok(found
        .into_iter()
        .filter_map(|f| {
            // the version by its id or the short id package C keeps
            let v = list.iter().find(|x| !f.snapshot.is_empty() && x.id.starts_with(&f.snapshot));
            let job = match &f.definition {
                Ok(d) => d.job.name.clone(),
                Err(_) => v?
                    .tags
                    .iter()
                    .find_map(|t| t.strip_prefix(rynas_api_types::backup::DEFINITION_TAG_PREFIX))?
                    .to_string(),
            };
            Some(Def {
                job,
                time_ms: v.map_or(0, |v| v.time_ms),
                snapshot: f.snapshot,
                read: f.definition,
            })
        })
        .collect())
}

/// A definition this rynas cannot read (a newer format), shown with what its version says.
fn placeholder(d: &Def, e: &Entry, format: u32, list: &[SnapshotEntry]) -> JobDefinition {
    let v = list.iter().find(|x| !d.snapshot.is_empty() && x.id.starts_with(&d.snapshot));
    JobDefinition {
        format,
        written_ms: d.time_ms,
        rynas_version: String::new(),
        hostname: v.map(|v| v.hostname.clone()).unwrap_or_default(),
        machine: v.map(|v| machine_of(v).to_string()).unwrap_or_default(),
        job: BackupJob {
            name: d.job.clone(),
            sources: vec![],
            sealed: None,
            ..synthetic(e)
        },
        schedule: None,
        enabled: false,
        notify: None,
        volumes: vec![],
        shares: vec![],
        secrets: None,
    }
}

/// The versions of `job` in the repository (any writer): count and newest.
fn job_versions(list: &[SnapshotEntry], job: &str) -> (u32, Option<u64>) {
    let tag = job_tag(job);
    let v: Vec<&SnapshotEntry> = list.iter().filter(|e| e.tags.contains(&tag)).collect();
    (v.len() as u32, v.iter().map(|e| e.time_ms).max())
}

pub(super) async fn scan(State(st): State<RsState>, h: HeaderMap, Path(id): Path<String>) -> Res<Response> {
    let (s, owner) = (svc(&st)?, user(&h)?);
    let (e, job, sec) = find_async(&s, &id).await?;
    let (s2, o, i) = (s.clone(), owner.clone(), id.clone());
    // one scan of a repository at a time: a second request follows the running one
    let spawned = s.prot.ops.tasks.spawn_once("backup.repository_scan", &id, &owner, move |ctx| async move {
        let scan = scan_of(&s2, &o, &e, &job, &sec, &ctx).await?;
        let mut kept = SCANS.lock().unwrap_or_else(|p| p.into_inner());
        kept.push((ctx.id().to_string(), i, scan));
        let n = kept.len();
        kept.drain(..n.saturating_sub(SCANS_KEPT));
        Ok(())
    })?;
    let (Spawned::New(task) | Spawned::Running(task)) = spawned;
    Ok(super::started(task))
}

/// `GET …/repositories/{id}/scan/{task}`: what a finished scan task found. 404 while it
/// runs, after it failed, or once newer scans pushed it out.
pub(super) async fn scan_result(State(st): State<RsState>, Path((id, task)): Path<(String, String)>) -> Res<Json<RepositoryScan>> {
    let _ = svc(&st)?;
    SCANS
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .iter()
        .find(|(t, r, _)| *t == task && *r == id)
        .map(|(_, _, scan)| Json(scan.clone()))
        .ok_or_else(|| not_found(format!("the scan {task} of repository {id}")))
}

/// The scan (task `backup.repository_scan`): the version list (10 %), then each job
/// definition (to 100 %); no deadline but the worker's own per operation.
async fn scan_of(
    s: &Arc<ResticSvc>,
    owner: &str,
    e: &Entry,
    job: &BackupJob,
    sec: &JobSecrets,
    ctx: &TaskCtx,
) -> Result<RepositoryScan, String> {
    let id = &e.id;
    ctx.log("listing the versions of the repository");
    let list = all_versions(s, job, sec).await.map_err(|e| e.2)?;
    ctx.progress(10);
    let defs = definitions(s, e, sec, &list, ctx).await?;
    let here: HashSet<String> = {
        let (s2, o) = (s.clone(), owner.to_string());
        blocking(&s.prot, move |_| Ok(owner_jobs(&s2, &o)?.into_iter().map(|j| j.name).collect()))
            .await
            .map_err(|e| e.2)?
    };
    let mut jobs = Vec::new();
    for d in &defs {
        let (definition, newer_format) = match &d.read {
            Ok(def) => (def.clone(), false),
            Err(ReadError::Newer(f)) => (placeholder(d, e, *f, &list), true),
            Err(ReadError::Invalid(m)) => {
                tracing::warn!("backup repository {id}: the definition in version {} is not readable: {m}", d.snapshot);
                ctx.log(&format!("warning: the description in version {} is not readable", super::short(&d.snapshot)));
                continue;
            }
        };
        let (versions, newest_ms) = job_versions(&list, &d.job);
        jobs.push(FoundJob {
            name_taken: here.contains(&d.job),
            definition,
            snapshot: d.snapshot.clone(),
            versions,
            newest_ms,
            newer_format,
        });
    }
    jobs.sort_by(|a, b| {
        a.definition
            .job
            .name
            .cmp(&b.definition.job.name)
            .then_with(|| b.definition.written_ms.cmp(&a.definition.written_ms))
    });
    let total_versions = list.iter().filter(|x| !x.tags.iter().any(|t| t == DEFINITION_TAG)).count() as u32;
    ctx.log(&format!("{} job descriptions, {total_versions} versions", jobs.len()));
    Ok(RepositoryScan {
        jobs,
        groups: adopt::groups(&list),
        total_versions,
    })
}

pub(super) async fn snapshots(State(st): State<RsState>, Path(id): Path<String>) -> Res<Json<Vec<SnapshotEntry>>> {
    let s = svc(&st)?;
    let (_, job, sec) = find_async(&s, &id).await?;
    Ok(Json(all_versions(&s, &job, &sec).await?))
}

pub(super) async fn browse(
    State(st): State<RsState>,
    Path(id): Path<String>,
    Query(q): Query<BrowseQuery>,
) -> Res<Json<Vec<NodeEntry>>> {
    let s = svc(&st)?;
    let (_, job, sec) = find_async(&s, &id).await?;
    Ok(Json(super::browse_in(&s, &job, &sec, None, q).await?))
}

pub(super) async fn download(State(st): State<RsState>, Path(id): Path<String>, Query(q): Query<BrowseQuery>) -> Res<Response> {
    let s = svc(&st)?;
    let (_, job, sec) = find_async(&s, &id).await?;
    super::download_in(&s, &job, &sec, None, q).await
}

pub(super) async fn restore(
    State(st): State<RsState>,
    h: HeaderMap,
    Path(id): Path<String>,
    Query(q): Query<RestoreQuery>,
    body: Result<Json<RestoreRequest>, JsonRejection>,
) -> Res<Response> {
    let (s, owner) = (svc(&st)?, user(&h)?);
    let req = json_body(body)?;
    super::restore_target(&q, &req)?;
    let (_, job, sec) = find_async(&s, &id).await?;
    let task = super::restore_in(&s, &owner, job, sec, None, q, req, None)?;
    audit(&owner, &format!("restore from repository {id} started"));
    Ok(super::started(task))
}

/// This NAS as [`adopt::plan_sources`] sees it.
struct HereNas {
    shares: Vec<(String, String)>,
    docker: Option<Arc<crate::docker::DockerSvc>>,
    volumes: Vec<String>,
}

impl HereNas {
    fn new(s: &ResticSvc, owner: &str) -> Res<Self> {
        let (sh, _, _): (SharesConfig, SharesConfig, _) = docs(&s.prot.ops.config, owner, SHARES_KEY)?;
        Ok(HereNas {
            shares: sh.shares.into_iter().map(|x| (x.name, x.path)).collect(),
            docker: s.prot.ops.docker.get().cloned(),
            volumes: crate::places::places_in(&mountinfo()).into_iter().map(|(_, mp)| mp).collect(),
        })
    }
}

impl Here for HereNas {
    fn share(&self, name: &str) -> Option<String> {
        self.shares.iter().find(|(n, _)| n == name).map(|(_, p)| p.clone())
    }
    fn folder_exists(&self, path: &str) -> bool {
        std::fs::symlink_metadata(path).is_ok_and(|m| m.is_dir())
    }
    fn stack_exists(&self, name: &str) -> bool {
        let Some(d) = &self.docker else { return false };
        if let Some(l) = d.layout() {
            let real = rynas_docker::under(&d.root, &l.stack(name));
            if rynas_docker::stacks::find_compose(&real).is_some() {
                return true;
            }
        }
        d.adopted_get(name).is_some()
    }
    fn volumes(&self) -> Vec<String> {
        self.volumes.clone()
    }
}

/// What a re-attach of `req.job` would save, and what it is made from.
struct Planned {
    plan: AdoptPlan,
    def: JobDefinition,
    snapshot: String,
    entry: Entry,
    sec: JobSecrets,
    name: String,
}

/// The version holding the definition of `job` that `snapshot` names (its full id, or a
/// prefix of at least 8 digits): exactly that one, never another NAS' job of the same name.
fn pick_definition<'a>(list: &'a [SnapshotEntry], job: &str, snapshot: &str) -> Option<&'a SnapshotEntry> {
    if snapshot.len() < 8 {
        return None;
    }
    let tag = definition_tag(job);
    let mut found = list.iter().filter(|x| x.id.starts_with(snapshot) && x.tags.contains(&tag));
    // an ambiguous prefix names nothing
    match (found.next(), found.next()) {
        (Some(v), None) => Some(v),
        _ => None,
    }
}

/// [`plan_inner`] within [`PLAN_BUDGET`].
async fn plan_of(s: &Arc<ResticSvc>, owner: &str, id: &str, req: &AdoptRequest) -> Res<Planned> {
    match tokio::time::timeout(PLAN_BUDGET, plan_inner(s, owner, id, req)).await {
        Ok(r) => r,
        Err(_) => Err(super::worker_error(
            "the repository answered too slowly to plan the re-attach: try again".into(),
        )),
    }
}

async fn plan_inner(s: &Arc<ResticSvc>, owner: &str, id: &str, req: &AdoptRequest) -> Res<Planned> {
    if req.snapshot.is_empty() {
        return Err(Error::invalid("snapshot", "the version of the job's description (from the scan) is required"));
    }
    super::check_snapshot_id(&req.snapshot)?;
    let (entry, job, sec) = find_async(s, id).await?;
    let list = all_versions(s, &job, &sec).await?;
    let v = pick_definition(&list, &req.job, &req.snapshot)
        .ok_or_else(|| not_found(format!("the job {} in version {} of repository {id}", req.job, req.snapshot)))?;
    let spec = repo_spec(&entry.destination, &sec, 0);
    let def = match definition::read_one(s, &spec, &entry.id, &req.job, &v.id).await {
        Ok(d) if d.job.name == req.job => d,
        Ok(_) => return Err(not_found(format!("the job {} in version {} of repository {id}", req.job, req.snapshot))),
        Err(ReadError::Newer(f)) => {
            return Err(conflict(
                error_codes::BACKUP_DEFINITION_NEWER,
                format!("the job {} was written by a newer rynas (definition format {f}): update this NAS first", req.job),
            ));
        }
        Err(ReadError::Invalid(m)) => return Err(super::worker_error(m)),
    };
    let snapshot = v.id.clone();
    let name = req.rename.clone().filter(|n| !n.is_empty()).unwrap_or_else(|| def.job.name.clone());
    check_name(&name)?;
    if req.continue_history && name != def.job.name {
        return Err(Error::invalid(
            "continue_history",
            "a renamed job starts a new history: its versions carry the job's name",
        ));
    }
    for m in &req.paths {
        if !rynas_backup::domain::clean_abs(&m.from) || !(m.to.is_empty() || rynas_backup::domain::clean_abs(&m.to)) {
            return Err(Error::invalid("paths", format!("invalid mapping {} → {}", m.from, m.to)));
        }
    }
    let (s2, o, maps, d2, e2, n2) = (s.clone(), owner.to_string(), req.paths.clone(), def.clone(), entry.clone(), name.clone());
    let (sources, suggested, job, name_taken) = blocking(&s.prot, move |p| {
        let here = HereNas::new(&s2, &o)?;
        let sources = adopt::plan_sources(&d2, &maps, &here);
        let suggested = adopt::suggest(&d2, &here);
        let mut job = d2.job.clone();
        job.name = n2.clone();
        job.sources = sources.iter().filter(|x| x.problem != Some(rynas_api_types::backup::AdoptProblem::StackMissing)).filter_map(|x| x.becomes.clone()).collect();
        job.stop_stacks.retain(|st| here.stack_exists(st));
        // the repository as this NAS reaches it
        job.destination = e2.destination.clone();
        job.ssh_public_key = e2.ssh_public_key.clone();
        job.sealed = Some("-".into());
        // set by the adopt itself
        job.adoption = None;
        let mut job = normalize_job(job).map_err(invalid)?;
        job.sealed = None;
        let (b, _, _): (BackupConfig, BackupConfig, _) = docs(&p.ops.config, &o, BACKUP_KEY)?;
        let (sched, _, _): (SchedulerConfig, SchedulerConfig, _) = docs(&p.ops.config, &o, SCHEDULER_KEY)?;
        let tid = task_id_of(&n2);
        let taken = b.jobs.iter().any(|j| j.name == n2) || sched.tasks.iter().any(|t| t.id == tid);
        Ok((sources, suggested, job, taken))
    })
    .await?;
    // the old NAS' own versions of the job: the history a re-attach continues
    let old = SnapshotScope {
        tag: job_tag(&def.job.name),
        host: def.hostname.clone(),
        machine: def.machine.clone(),
        legacy: false,
    };
    let theirs: Vec<&SnapshotEntry> = list
        .iter()
        .filter(|x| x.tags.contains(&old.tag) && !def.machine.is_empty() && old.owns(&x.hostname, &x.tags))
        .collect();
    let def_tag = definition_tag(&def.job.name);
    let now = rynas_tasks::now_ms();
    let writer_recent = list.iter().any(|x| {
        (x.tags.contains(&old.tag) || x.tags.contains(&def_tag))
            && !def.machine.is_empty()
            && machine_of(x) == def.machine
            && x.time_ms + RECENT_MS > now
    });
    Ok(Planned {
        plan: AdoptPlan {
            job,
            sources,
            suggested,
            schedule: def.schedule.clone(),
            name_taken,
            continues_versions: if req.continue_history { theirs.len() as u32 } else { 0 },
            writer_recent,
        },
        def,
        snapshot,
        entry,
        sec,
        name,
    })
}

pub(super) async fn adopt_plan(
    State(st): State<RsState>,
    h: HeaderMap,
    Path(id): Path<String>,
    body: Result<Json<AdoptRequest>, JsonRejection>,
) -> Res<Json<AdoptPlan>> {
    let (s, owner) = (svc(&st)?, user(&h)?);
    let req = json_body(body)?;
    Ok(Json(plan_of(&s, &owner, &id, &req).await?.plan))
}

pub(super) async fn adopt(
    State(st): State<RsState>,
    h: HeaderMap,
    Path(id): Path<String>,
    body: Result<Json<AdoptRequest>, JsonRejection>,
) -> Res<Response> {
    let (s, owner) = (svc(&st)?, user(&h)?);
    let req = json_body(body)?;
    let pl = plan_of(&s, &owner, &id, &req).await?;
    if pl.plan.name_taken {
        return Err(conflict(error_codes::ALREADY_EXISTS, format!("backup job {} already exists", pl.name)));
    }
    let continue_history = req.continue_history && !pl.def.machine.is_empty();
    let (s2, o) = (s.clone(), owner.clone());
    let name = pl.name.clone();
    let adoption_id = new_adoption_id()?;
    blocking(&s.prot, move |p| {
        let c = &p.ops.config;
        let (mut b, _, _): (BackupConfig, BackupConfig, _) = docs(c, &o, BACKUP_KEY)?;
        let (mut sched, _, _): (SchedulerConfig, SchedulerConfig, _) = docs(c, &o, SCHEDULER_KEY)?;
        let tid = task_id_of(&pl.name);
        if b.jobs.iter().any(|j| j.name == pl.name) || sched.tasks.iter().any(|t| t.id == tid) {
            return Err(conflict(error_codes::ALREADY_EXISTS, format!("backup job {} already exists", pl.name)));
        }
        let (b0, sched0) = (b.clone(), sched.clone());
        let mut job = pl.plan.job.clone();
        // the staged job carries the id its pending record settles onto
        job.adoption = Some(adoption_id.clone());
        super::check_sources(p, &o, &job)?;
        job.sealed = Some(seal(&s2, &pl.sec)?);
        let task = super::job_task(
            p,
            &o,
            &job,
            pl.def.schedule.clone().unwrap_or_else(default_schedule),
            pl.def.enabled,
            pl.def.notify.unwrap_or(NotifyPolicy::OnFailure),
        )?;
        b.jobs.push(job);
        sched.tasks.push(task);
        super::save(p, &o, &b, &sched)?;
        // only once staged: the wait for a confirmation and the old history, settled once
        // applied, forgotten with the staged change ([`sweep`])
        let recorded = update(&s2.prot.state_dir, |st| {
            st.adoptions.insert(
                pl.name.clone(),
                Pending {
                    id: adoption_id.clone(),
                    owner: o.clone(),
                    adoption: Adoption {
                        adopted_ms: rynas_tasks::now_ms(),
                        from_host: pl.def.hostname.clone(),
                        from_machine: pl.def.machine.clone(),
                        snapshot: pl.snapshot.clone(),
                        confirmed_ms: None,
                    },
                    machine: if continue_history { pl.def.machine.clone() } else { String::new() },
                    host: if continue_history { pl.def.hostname.clone() } else { String::new() },
                    repo: repo_key(&pl.entry.destination),
                    live: false,
                    notified: false,
                },
            );
            Ok(())
        });
        if let Err(e) = recorded {
            // never a re-attached job without its wait: the staged change taken back
            if let Err(u) = super::save(p, &o, &b0, &sched0) {
                tracing::warn!("backup {}: the staged re-attach could not be taken back: {}", pl.name, u.2);
            }
            return Err(e);
        }
        Ok(())
    })
    .await?;
    audit(
        &owner,
        &format!(
            "job {name} re-attached from repository {id} ({}, {})",
            if continue_history { "continuing the old history" } else { "a new history" },
            "waiting for a confirmation"
        ),
    );
    let view = super::job_view(&s, owner, name.clone()).await?;
    Ok(created(
        "/api/v1/backup/restic/jobs",
        &name,
        BackupJobCreated {
            view,
            repository_password: None,
        },
    ))
}

pub(super) async fn confirm(State(st): State<RsState>, h: HeaderMap, Path(name): Path<String>) -> Res<StatusCode> {
    let (s, owner) = (svc(&st)?, user(&h)?);
    check_name(&name)?;
    let s2 = s.clone();
    let n = name.clone();
    blocking(&s.prot, move |_| {
        let sd = &s2.prot.state_dir;
        update(sd, |st| {
            let now = rynas_tasks::now_ms();
            let Some(p) = st.adoptions.get_mut(&n) else {
                // no record (lost, or gone with an edit): the job's status alone says it
                // waits, and is confirmed there, so a waiting job is never stuck
                let mut cur = status::read(sd, &n);
                return match cur.adopted.as_mut() {
                    Some(a) if a.confirmed_ms.is_none() => {
                        a.confirmed_ms = Some(now);
                        status::write(sd, &n, &cur).map_err(Error::internal)
                    }
                    Some(_) => Ok(()),
                    None => Err(not_found(format!("backup job {n} waiting for a confirmation"))),
                };
            };
            if p.adoption.confirmed_ms.is_none() {
                p.adoption.confirmed_ms = Some(now);
            }
            if p.live {
                let mut cur = status::read(sd, &n);
                cur.adopted = Some(p.adoption.clone());
                status::write(sd, &n, &cur).map_err(Error::internal)?;
            }
            Ok(())
        })
    })
    .await?;
    audit(&owner, &format!("re-attached job {name} confirmed"));
    Ok(StatusCode::NO_CONTENT)
}

/// The stored secrets of an added repository named in a request
/// (`DestinationSecrets::from_repository`) when `dest` is its destination. Empty id: `None`;
/// unknown: 404 `not_found`; another destination: 400 `invalid_value`.
pub(super) fn secrets_for(s: &ResticSvc, id: &str, dest: &Destination) -> Res<Option<JobSecrets>> {
    if id.is_empty() {
        return Ok(None);
    }
    let (e, _, sec) = find(s, id)?;
    if repo_key(&e.destination) != repo_key(dest) {
        return Err(Error::invalid(
            "secrets.from_repository",
            format!("repository {id} is at another destination: its secrets are only used for it"),
        ));
    }
    Ok(Some(sec))
}

/// B6: the repository passwords of the added repositories at repository `key`
/// ([`repo_key`]): a key one of them opens is never removed.
pub(super) fn passwords_at(s: &ResticSvc, key: &str) -> Vec<String> {
    read_file(&s.prot.state_dir)
        .repositories
        .iter()
        .filter(|e| repo_key(&e.destination) == key)
        .filter_map(|e| unseal_job(s, &synthetic(e)).ok())
        .map(|sec| sec.repository_password)
        .collect()
}

/// B6: rynas' password of a job changed from `old` to `new`: the added repositories at
/// repository `key` that used `old` take `new` (their key is about to go). Their count.
pub(super) fn reseal_password(s: &ResticSvc, key: &str, old: &str, new: &str) -> Res<usize> {
    update(&s.prot.state_dir, |st| {
        let mut n = 0;
        for e in st.repositories.iter_mut().filter(|e| repo_key(&e.destination) == key) {
            let Ok(mut sec) = unseal(s, &synthetic(e)) else { continue };
            if sec.repository_password != old {
                continue;
            }
            sec.repository_password = new.to_string();
            e.sealed = seal(s, &sec)?;
            n += 1;
        }
        Ok(n)
    })
}

/// Applies a re-attach to the applied job `job`: the old machine tag and host in the
/// snapshot identity, the [`Adoption`] in its status. Only the job carrying the record's id
/// ([`BackupJob::adoption`]) on the same repository is the re-attached one: once applied,
/// another job of that name (replaced) or a changed destination ends the re-attach — the
/// record, the identity entries and the job's `adopted` go together, so the job is never
/// left waiting for a confirmation nothing can give. A record not applied yet is left to
/// [`sweep`] (its staged change decides).
fn settle_one(s: &ResticSvc, st: &mut Stored, job: &BackupJob) -> bool {
    let name = job.name.as_str();
    let Some(p) = st.adoptions.get_mut(name) else { return false };
    let ours = !p.id.is_empty() && job.adoption.as_deref() == Some(p.id.as_str());
    if !ours && !p.live {
        return false;
    }
    if !ours || p.repo != repo_key(&job.destination) {
        st.adoptions.remove(name);
        forget_identity(s, name);
        clear_adopted(s, name);
        return true;
    }
    let mut changed = !p.live;
    p.live = true;
    if !p.machine.is_empty() {
        let mut id = s.identity.lock().unwrap_or_else(|e| e.into_inner());
        if id.machines.get(name) != Some(&p.machine) || id.jobs.get(name) != Some(&p.host) {
            id.machines.insert(name.to_string(), p.machine.clone());
            if !p.host.is_empty() {
                id.jobs.insert(name.to_string(), p.host.clone());
            }
            if let Err(e) = id.save(&s.prot.state_dir) {
                tracing::warn!("backup {name}: snapshot identity: {e}");
            }
        }
    }
    let mut cur = status::read(&s.prot.state_dir, name);
    if cur.adopted.as_ref() != Some(&p.adoption) {
        cur.adopted = Some(p.adoption.clone());
        if let Err(e) = status::write(&s.prot.state_dir, name, &cur) {
            tracing::warn!("backup {name}: status: {e}");
        }
        changed = true;
    }
    changed
}

/// The re-attach of `job` is over: its status no longer says it waits.
fn clear_adopted(s: &ResticSvc, job: &str) {
    let mut cur = status::read(&s.prot.state_dir, job);
    if cur.adopted.take().is_some()
        && let Err(e) = status::write(&s.prot.state_dir, job, &cur)
    {
        tracing::warn!("backup {job}: status: {e}");
    }
}

/// The staged re-attach `p` of job `name` is still in its owner's changeset (or applied):
/// a job of that name carries its id. Unreadable configuration: assumed so.
fn staged(s: &ResticSvc, name: &str, p: &Pending) -> bool {
    if p.owner.is_empty() || p.id.is_empty() {
        return false;
    }
    match docs::<BackupConfig>(&s.prot.ops.config, &p.owner, BACKUP_KEY) {
        Ok((b, _, _)) => b.jobs.iter().any(|j| j.name == name && j.adoption.as_deref() == Some(p.id.as_str())),
        Err(_) => true,
    }
}

/// The old NAS' machine tag and host of a removed re-attached job.
fn forget_identity(s: &ResticSvc, job: &str) {
    let mut id = s.identity.lock().unwrap_or_else(|e| e.into_inner());
    if id.machines.remove(job).is_some() {
        id.jobs.remove(job);
        if let Err(e) = id.save(&s.prot.state_dir) {
            tracing::warn!("backup {job}: snapshot identity: {e}");
        }
    }
}

/// With the job list and with every change of a changeset ([`super::sweep`]): re-attaches
/// of applied jobs settled ([`settle_one`]), those of removed jobs forgotten with their
/// identity entries; a staged one is forgotten as soon as no staged or applied job carries
/// its id (its change discarded, the job removed or replaced before the apply), and after
/// [`PENDING_TTL_MS`] when never applied.
pub(super) fn sweep(s: &ResticSvc, applied: &[BackupJob]) {
    let sd = &s.prot.state_dir;
    let _g = FILE.lock().unwrap_or_else(|p| p.into_inner());
    let mut st = read_file(sd);
    if st.adoptions.is_empty() {
        return;
    }
    let mut changed = false;
    for j in applied {
        changed |= settle_one(s, &mut st, j);
    }
    let now = rynas_tasks::now_ms();
    let gone: Vec<(String, bool)> = st
        .adoptions
        .iter()
        .filter(|(n, p)| {
            if p.live {
                // settled above while its job is applied
                !applied.iter().any(|j| &j.name == *n)
            } else {
                p.adoption.adopted_ms + PENDING_TTL_MS < now || !staged(s, n, p)
            }
        })
        .map(|(n, p)| (n.clone(), p.live))
        .collect();
    for (n, live) in gone {
        st.adoptions.remove(&n);
        // only a settled one set the identity (another job of that name may hold it)
        if live {
            forget_identity(s, &n);
        }
        changed = true;
    }
    if changed && let Err(e) = write_file(sd, &st) {
        tracing::warn!("backup: re-attached jobs: {}", e.2);
    }
}

/// The `backup.adopt_waiting` notification: a run of a re-attached job was refused.
fn waiting_event(job: &str) -> rynas_notify::NewEvent {
    use rynas_notify::event::{code, field, oneshot};
    let mut ev = oneshot(
        rynas_notify::NotifyCategory::Backup,
        rynas_notify::NotifySeverity::Warning,
        "backup",
        format!("backup:job:{job}:adopt_waiting"),
        format!("Backup job {job} waits for a confirmation"),
    );
    ev.body = format!(
        "The job was re-attached to an existing repository; its backups start once an administrator confirms it (Backup, job {job}, Confirm)."
    );
    field(code(ev, "backup.adopt_waiting"), "name", job)
}

/// A job re-created from a definition runs only once confirmed (409
/// `backup_adopt_unconfirmed`); the first refusal is notified (`backup.adopt_waiting`, once:
/// a scheduled run is skipped this way). A confirmed one gets the old history settled first.
pub(super) fn refuse_if_unconfirmed(state_dir: &std::path::Path, job: &str) -> Res<()> {
    let s = super::SVC.get().cloned();
    let _g = FILE.lock().unwrap_or_else(|p| p.into_inner());
    let mut st = read_file(state_dir);
    let applied = s.as_ref().and_then(|s| super::applied_job(s, job).ok().map(|(j, _)| j));
    let mut changed = false;
    if let (Some(s), Some(j)) = (&s, &applied) {
        changed |= settle_one(s, &mut st, j);
    }
    if changed && let Err(e) = write_file(state_dir, &st) {
        tracing::warn!("backup {job}: re-attached jobs: {}", e.2);
    }
    if !st.adoptions.get(job).is_some_and(|p| p.live) {
        // no settled record: the status alone (the file lost) for a re-attached job; a job
        // that is not one (made again under that name) keeps no wait of another's
        let waits = status::read(state_dir, job).adopted.is_some_and(|a| a.confirmed_ms.is_none());
        return match (&s, &applied) {
            (Some(s), Some(j)) if waits && j.adoption.is_none() => {
                clear_adopted(s, job);
                Ok(())
            }
            _ if waits => Err(unconfirmed(job)),
            _ => Ok(()),
        };
    }
    let mut changed = false;
    let refuse = st.adoptions.get_mut(job).filter(|p| p.adoption.confirmed_ms.is_none()).map(|p| {
        let first = !p.notified;
        p.notified = true;
        first
    });
    if refuse == Some(true) {
        changed = true;
        if let Some(s) = &s {
            s.prot.notifier.emit(waiting_event(job));
        }
    }
    if changed && let Err(e) = write_file(state_dir, &st) {
        tracing::warn!("backup {job}: re-attached jobs: {}", e.2);
    }
    match refuse {
        Some(_) => Err(unconfirmed(job)),
        None => Ok(()),
    }
}

fn unconfirmed(job: &str) -> Error {
    conflict(
        error_codes::BACKUP_ADOPT_UNCONFIRMED,
        format!("backup job {job} was re-attached to an existing repository: confirm it before it backs up"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids() {
        let id = new_id();
        assert!(valid_id(&id), "{id}");
        assert!(rynas_backup::valid_job_name(&id));
        for bad in ["repo-", "repo-ABCDEF12", "repo-1234567", "x-12345678", "repo-12345678/..", "repo-1234567g"] {
            assert!(!valid_id(bad), "{bad}");
        }
    }

    #[test]
    fn walk_finds_repositories_only_where_allowed() {
        let t = tempfile::tempdir().unwrap();
        let mk = |p: &str| {
            let d = t.path().join(p);
            std::fs::create_dir_all(d.join("keys")).unwrap();
            std::fs::create_dir_all(d.join("data")).unwrap();
            std::fs::write(d.join("config"), b"x").unwrap();
        };
        mk("a/repo");
        mk("b/c/d/repo"); // 4 levels: found
        mk("b/c/d/e/repo"); // 5: not
        mk("#recycle/repo");
        mk(".hidden/repo");
        mk("x/#snapshot/repo");
        mk("a/repo/inner"); // inside a repository: not entered
        std::fs::create_dir_all(t.path().join("half/keys")).unwrap();
        std::fs::write(t.path().join("half/config"), b"x").unwrap();
        let mut out = Vec::new();
        walk(t.path(), DISCOVER_DEPTH, &mut out);
        let rel: Vec<String> = out
            .iter()
            .map(|p| p.strip_prefix(&format!("{}/", t.path().display())).unwrap().to_string())
            .collect();
        assert_eq!(rel, vec!["a/repo", "b/c/d/repo"]);
    }

    fn version(id: &str, host: &str, tags: &[&str]) -> SnapshotEntry {
        SnapshotEntry {
            id: id.into(),
            time_ms: 1,
            hostname: host.into(),
            paths: vec!["/rynas-definition/docs".into()],
            tags: tags.iter().map(|t| t.to_string()).collect(),
            files: None,
            bytes: None,
            added_bytes: None,
            summary: None,
            delete_protected: false,
        }
    }

    /// Review: a re-attach uses exactly the definition the scan showed, never the newest
    /// job of that name from another NAS.
    #[test]
    fn the_definition_named_by_its_version() {
        let d = DEFINITION_TAG;
        let a = "aaaaaaaa11111111aaaaaaaa11111111aaaaaaaa11111111aaaaaaaa11111111";
        let b = "bbbbbbbb22222222bbbbbbbb22222222bbbbbbbb22222222bbbbbbbb22222222";
        let list = vec![
            version(a, "oldnas", &[d, "rynas-definition:docs", "rynas-machine:a"]),
            // newer, another NAS, the same job name
            version(b, "othernas", &[d, "rynas-definition:docs", "rynas-machine:b"]),
            // an older definition sharing a's first 8 digits
            version("aaaaaaaa33333333", "oldnas", &[d, "rynas-definition:docs", "rynas-machine:a"]),
            // the job's own version is no definition
            version("cccccccc44444444", "oldnas", &["rynas-job:docs"]),
        ];
        assert!(pick_definition(&list, "docs", "cccccccc44444444").is_none(), "not a definition");
        assert_eq!(pick_definition(&list, "docs", a).map(|v| v.hostname.as_str()), Some("oldnas"));
        assert_eq!(pick_definition(&list, "docs", &b[..8]).map(|v| v.hostname.as_str()), Some("othernas"));
        assert!(pick_definition(&list, "photos", a).is_none(), "another job's definition");
        assert!(pick_definition(&list, "docs", "aaaaaaaa").is_none(), "an ambiguous prefix");
        assert!(pick_definition(&list, "docs", "aaaa").is_none(), "too short");
        assert!(pick_definition(&list, "docs", "").is_none());
    }

    /// A backup service on a fresh state (the scheduler and backup domains), for the
    /// re-attach records.
    fn service(base: &FsPath) -> Arc<ResticSvc> {
        let (root, state) = (base.join("root"), base.join("state"));
        std::fs::create_dir_all(&root).unwrap();
        let sched = || Arc::new(rynas_scheduler::SchedulerDomain::new(rynas_scheduler::units::Paths::default(), Arc::new(|_: &str| None)));
        let config = Arc::new(
            rynas_config::Config::open(
                rynas_config::ConfigOptions::new(&state, &root),
                Arc::new(rynas_config::MemorySystem::new("nas")),
                vec![Arc::new(rynas_backup::BackupDomain), sched()],
            )
            .unwrap(),
        );
        let ops = Arc::new(crate::ops::Ops::new(
            config,
            rynas_tasks::TaskManager::new(base.join("tasks"), "nas", rynas_tasks::TaskConfig::default()).unwrap(),
        ));
        let prot = Arc::new(crate::protection::Protection::new(
            ops,
            sched(),
            Arc::new(rynas_btrfs::SnapshotsDomain::new(Arc::new(rynas_btrfs::MemorySnapshots::new()))),
            Arc::new(rynas_scheduler::probe::FakeProbe::default()),
            Arc::new(rynas_scheduler::history::History::open(&base.join("scheduler.db")).unwrap()),
            Arc::new(rynas_notify::MemoryNotifier::default()),
            state.clone(),
        ));
        ResticSvc::new(prot, rynas_backup::Launch::Direct { exe: "/bin/false".into() }, true, state.join("notify"), "nas")
    }

    /// Stages job `docs` at `dest` with the re-attach id `adoption` (replacing any).
    fn stage(s: &Arc<ResticSvc>, dest: &FsPath, adoption: Option<&str>) {
        let c = &s.prot.ops.config;
        let (mut b, _, _): (BackupConfig, BackupConfig, _) = docs(c, "admin", BACKUP_KEY).unwrap();
        let (mut sched, _, _): (SchedulerConfig, SchedulerConfig, _) = docs(c, "admin", SCHEDULER_KEY).unwrap();
        let mut job = synthetic(&Entry {
            id: "repo-00000000".into(),
            label: String::new(),
            destination: Destination::Local { path: dest.display().to_string() },
            added_ms: 0,
            ssh_public_key: String::new(),
            sealed: "-".into(),
        });
        job.name = "docs".into();
        job.adoption = adoption.map(str::to_string);
        job.sealed = Some(seal(s, &JobSecrets { repository_password: "a-long-password".into(), ..Default::default() }).unwrap());
        let task = super::super::job_task(&s.prot, "admin", &job, default_schedule(), true, NotifyPolicy::OnFailure).unwrap();
        b.jobs.retain(|j| j.name != "docs");
        b.jobs.push(job);
        sched.tasks.retain(|t| t.id != task.id);
        sched.tasks.push(task);
        super::super::save(&s.prot, "admin", &b, &sched).unwrap();
    }

    /// What `…/adopt` records once the job is staged.
    fn record(s: &ResticSvc, id: &str, dest: &FsPath) {
        update(&s.prot.state_dir, |st| {
            st.adoptions.insert(
                "docs".into(),
                Pending {
                    id: id.into(),
                    owner: "admin".into(),
                    adoption: Adoption {
                        adopted_ms: rynas_tasks::now_ms(),
                        from_host: "oldnas".into(),
                        from_machine: "rynas-machine:a".into(),
                        snapshot: "aaaaaaaa".into(),
                        confirmed_ms: None,
                    },
                    machine: "rynas-machine:a".into(),
                    host: "oldnas".into(),
                    repo: repo_key(&Destination::Local { path: dest.display().to_string() }),
                    live: false,
                    notified: false,
                },
            );
            Ok(())
        })
        .unwrap();
    }

    fn applied(s: &ResticSvc) -> Vec<BackupJob> {
        let c = &s.prot.ops.config;
        c.apply("admin", "admin", "test", &|_| {}, &|| false).unwrap();
        let (_, _, a): (BackupConfig, BackupConfig, Option<BackupConfig>) = docs(c, "admin", BACKUP_KEY).unwrap();
        a.unwrap_or_default().jobs
    }

    async fn confirm_status(s: &Arc<ResticSvc>) -> StatusCode {
        use tower::ServiceExt;
        let req = axum::http::Request::builder()
            .method("POST")
            .uri("/v1/backup/restic/jobs/docs/confirm")
            .header(rynas_auth::ipc::USER_HEADER, "admin")
            .body(axum::body::Body::empty())
            .unwrap();
        super::super::router(Some(s.clone())).oneshot(req).await.unwrap().status()
    }

    /// Review: the record of a re-attach is tied to its staged change. Discarded, it goes at
    /// once; never applied, it never settles onto another job of the same name.
    #[test]
    fn a_discarded_re_attach_leaves_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let s = service(dir.path());
        let repo = dir.path().join("repo");
        stage(&s, &repo, Some("adopt-1111"));
        record(&s, "adopt-1111", &repo);
        sweep(&s, &[]);
        assert!(read_file(&s.prot.state_dir).adoptions.contains_key("docs"), "kept while staged");
        // discarded: gone with the change
        s.prot.ops.config.discard("admin").unwrap();
        sweep(&s, &[]);
        assert!(read_file(&s.prot.state_dir).adoptions.is_empty(), "a discarded re-attach is forgotten");

        // a record whose change was lost meets an unrelated new job of that name: it never
        // settles onto it
        record(&s, "adopt-2222", &repo);
        stage(&s, &repo, None);
        let jobs = applied(&s);
        sweep(&s, &jobs);
        assert!(read_file(&s.prot.state_dir).adoptions.is_empty());
        assert_eq!(status::read(&s.prot.state_dir, "docs").adopted, None, "the new job does not wait");
    }

    /// Review: a destination edit that ends the re-attach also ends the wait in the job's
    /// status; and Confirm works from the status alone, so a job is never stuck.
    #[tokio::test]
    async fn an_ended_re_attach_leaves_no_wait() {
        let dir = tempfile::tempdir().unwrap();
        let s = service(dir.path());
        let repo = dir.path().join("repo");
        stage(&s, &repo, Some("adopt-3333"));
        record(&s, "adopt-3333", &repo);
        let jobs = applied(&s);
        sweep(&s, &jobs);
        let a = status::read(&s.prot.state_dir, "docs").adopted.expect("settled");
        assert_eq!((a.from_machine.as_str(), a.confirmed_ms), ("rynas-machine:a", None));
        assert_eq!(s.identity.lock().unwrap().machines.get("docs").map(String::as_str), Some("rynas-machine:a"));
        // the destination changed before the confirmation: no re-attach, no wait
        stage(&s, &dir.path().join("elsewhere"), Some("adopt-3333"));
        let jobs = applied(&s);
        sweep(&s, &jobs);
        assert!(read_file(&s.prot.state_dir).adoptions.is_empty());
        assert_eq!(status::read(&s.prot.state_dir, "docs").adopted, None);
        assert!(!s.identity.lock().unwrap().machines.contains_key("docs"));
        assert_eq!(confirm_status(&s).await, StatusCode::NOT_FOUND, "nothing waits");

        // the record lost while the status still waits: Confirm clears it from the status
        let mut st = status::read(&s.prot.state_dir, "docs");
        st.adopted = Some(Adoption { adopted_ms: 1, ..Default::default() });
        status::write(&s.prot.state_dir, "docs", &st).unwrap();
        assert_eq!(confirm_status(&s).await, StatusCode::NO_CONTENT);
        assert!(status::read(&s.prot.state_dir, "docs").adopted.unwrap().confirmed_ms.is_some());
    }
}
