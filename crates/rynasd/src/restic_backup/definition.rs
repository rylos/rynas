//! B3 job definition inside the repository (docs/backup/plan.md "B3 API",
//! docs/backup/b3-work-packages.md package C).
//!
//! After a successful run ([`after_run`], called by `run_job` after the maintenance) the job's
//! [`JobDefinition`] is written when its hash differs from `BackupStatus::definition`: the
//! file `<state>/backup/definition-<job>/job.json` (0600) read by a worker `Backup` as
//! `/rynas-definition/<job>` with the tags `rynas`, `rynas-definition`,
//! `rynas-definition:<job>` and the job's machine tag; then a `Forget` in scope
//! `rynas-definition:<job>` keeps the newest [`DEFINITION_KEEP`]. An unchanged definition is
//! still looked for at each run (a listing of its tag) and written again when it is gone
//! (removed by plain restic); a newly created repository forgets the stored hash
//! ([`repository_created`]). A failure is a warning of the run, never its failure.
//! [`read_all`] is how package D's scan finds the definitions of a repository (from its
//! version list, `Dump` of each newest), [`read_one`] reads the one a re-attach names.
//!
//! [`DEFINITION_KEEP`]: rynas_api_types::backup::DEFINITION_KEEP

use std::collections::BTreeMap;
use std::path::Path as FsPath;

use rynas_api_types::SharesConfig;
use rynas_api_types::backup::{
    BackupJob, BackupSource, DEFINITION_FILE, DEFINITION_KEEP, DEFINITION_MAX_BYTES, DEFINITION_TAG,
    DEFINITION_TAG_PREFIX, DefinitionShare, DefinitionState, DefinitionVolume, JobDefinition, MACHINE_TAG_PREFIX,
    RepoSpec, Retention, RetentionMode, SnapshotEntry, SnapshotScope, WorkerEvent, WorkerOp, WorkerSource,
    definition_path, definition_tag,
};
use rynas_api_types::scheduler::SchedulerConfig;
use rynas_backup::definition::{Context, ReadError, build, hash, parse};
use rynas_backup::{Limits, run_worker, status, task_id_of};
use rynas_scheduler::SCHEDULER_KEY;
use rynas_services::SHARES_KEY;
use rynas_tasks::{CancellationToken, TaskCtx};

use super::ResticSvc;
use crate::services::from_value;

/// Definitions read back by [`read_all`] at most.
const READ_MAX: usize = 32;

/// Writes the job's definition into its repository when it changed (only after a
/// successful run; every failure is a warning of the run).
pub(super) async fn after_run(s: &ResticSvc, job: &BackupJob, spec: &RepoSpec, ctx: &TaskCtx, warnings: &mut Vec<String>) {
    if !job.definition.store {
        return;
    }
    let staging = staging_dir(&s.prot.state_dir, &job.name);
    let r = write(s, job, spec, ctx, &staging, warnings).await;
    let _ = std::fs::remove_dir_all(&staging);
    if let Err(e) = r {
        let w = format!("the job's description was not written into the repository: {e}");
        ctx.log(&format!("warning: {w}"));
        warnings.push(w);
    }
}

/// `<state>/backup/definition-<job>`: the folder the worker reads as `/rynas-definition/<job>`.
fn staging_dir(state_dir: &FsPath, job: &str) -> std::path::PathBuf {
    status::dir(state_dir).join(format!("definition-{job}"))
}

/// The scope of a job's definition versions written by the NAS of `machine`.
fn scope(job: &str, host: &str, machine: &str) -> SnapshotScope {
    SnapshotScope {
        tag: definition_tag(job),
        host: host.to_string(),
        machine: machine.to_string(),
        legacy: false,
    }
}

async fn write(
    s: &ResticSvc,
    job: &BackupJob,
    spec: &RepoSpec,
    ctx: &TaskCtx,
    staging: &FsPath,
    warnings: &mut Vec<String>,
) -> Result<(), String> {
    let state_dir = &s.prot.state_dir;
    let own = super::scope_of(s, &job.name).await;
    let def = build(job, context(s, job, &own.host, &own.machine)?, rynas_tasks::now_ms());
    let h = hash(&def);
    let sc = scope(&job.name, &own.host, &own.machine);
    if let Some(d) = status::read(state_dir, &job.name).definition.filter(|d| d.hash == h) {
        // unchanged: written again only when it is gone (a plain `restic forget --group-by
        // host` on the repository, a repository made again); a listing of the definition's
        // own tag, cheap next to the run
        let WorkerEvent::Snapshots { list } =
            super::op(s, job, spec, WorkerOp::Snapshots { scope: Some(sc.clone()) }, ctx).await?
        else {
            return Err("unexpected answer of the worker".into());
        };
        if still_there(&d, &list) {
            return Ok(());
        }
        ctx.log("the job's description is missing from the repository: written again");
    }
    // a private folder of its own: the definition may hold the destination's secrets
    let _ = std::fs::remove_dir_all(staging);
    {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::create_dir_all(status::dir(state_dir)).map_err(|e| e.to_string())?;
        std::fs::DirBuilder::new().mode(0o700).create(staging).map_err(|e| e.to_string())?;
    }
    let text = serde_json::to_vec_pretty(&def).map_err(|e| e.to_string())?;
    super::write_private_file(&staging.join(DEFINITION_FILE), &text).map_err(|e| e.to_string())?;
    let mut tags = vec!["rynas".to_string(), DEFINITION_TAG.to_string(), definition_tag(&job.name)];
    if !own.machine.is_empty() {
        tags.push(own.machine.clone());
    }
    let backup = WorkerOp::Backup {
        sources: vec![WorkerSource {
            read: staging.display().to_string(),
            as_path: definition_path(&job.name),
            excludes: vec![],
            ignore_ctime: false,
        }],
        tags,
        host: own.host.clone(),
        excludes: vec![],
        scope: Some(sc.clone()),
    };
    let WorkerEvent::BackedUp { snapshot } = super::op(s, job, spec, backup, ctx).await? else {
        return Err("unexpected answer of the worker".into());
    };
    let mut st = status::read(state_dir, &job.name);
    st.definition = Some(DefinitionState {
        written_ms: def.written_ms,
        hash: h,
        snapshot: snapshot.id.clone(),
    });
    status::write(state_dir, &job.name, &st).map_err(|e| e.to_string())?;
    ctx.log(&format!(
        "the job's description written into the repository (version {})",
        super::short(&snapshot.id)
    ));
    // the newest few of this NAS; the job's own versions are never in this scope
    let forget = WorkerOp::Forget {
        scope: sc,
        retention: keep_newest(DEFINITION_KEEP),
        dry_run: false,
        min_age_days: 0,
    };
    if let Err(e) = super::op(s, job, spec, forget, ctx).await {
        let w = format!("older descriptions of the job not removed: {e}");
        ctx.log(&format!("warning: {w}"));
        warnings.push(w);
    }
    Ok(())
}

/// The definition last written (`stored`) is among the versions of its scope (`list`; ids
/// full or short).
fn still_there(stored: &DefinitionState, list: &[SnapshotEntry]) -> bool {
    !stored.snapshot.is_empty()
        && list
            .iter()
            .any(|e| !e.id.is_empty() && (e.id.starts_with(&stored.snapshot) || stored.snapshot.starts_with(&e.id)))
}

/// The repository was just created (`Init` said so): the definition recorded as written is
/// not in it, so the next successful run writes it whatever its hash.
pub(super) fn repository_created(state_dir: &FsPath, job: &str) {
    let mut st = status::read(state_dir, job);
    if st.definition.take().is_some()
        && let Err(e) = status::write(state_dir, job, &st)
    {
        tracing::warn!("backup {job}: status: {e}");
    }
}

/// Keeps the newest `n` versions, nothing else.
fn keep_newest(n: u32) -> Retention {
    Retention {
        last: n,
        hourly: 0,
        daily: 0,
        weekly: 0,
        monthly: 0,
        yearly: 0,
        mode: RetentionMode::Rules,
        max_versions: 0,
        min_versions: 0,
    }
}

/// What the definition records besides the job: its applied schedule, the shares and the
/// volumes its paths are on, who writes it and, when the job asks, the destination's secrets.
fn context(s: &ResticSvc, job: &BackupJob, host: &str, machine: &str) -> Result<Context, String> {
    let c = &s.prot.ops.config;
    let sched: SchedulerConfig = from_value(c.applied(SCHEDULER_KEY).map_err(|e| e.to_string())?).map_err(|e| e.2)?;
    let tid = task_id_of(&job.name);
    let task = sched.tasks.iter().find(|t| t.id == tid);
    let shares_cfg: SharesConfig = from_value(c.applied(SHARES_KEY).map_err(|e| e.to_string())?).map_err(|e| e.2)?;
    let mut shares = Vec::new();
    let mut paths = Vec::new();
    for src in &job.sources {
        match src {
            BackupSource::Share { name } => {
                if let Some(sh) = shares_cfg.shares.iter().find(|x| &x.name == name) {
                    shares.push(DefinitionShare {
                        name: sh.name.clone(),
                        path: sh.path.clone(),
                    });
                    paths.push(sh.path.clone());
                }
            }
            BackupSource::Folder { path } => paths.push(path.clone()),
            BackupSource::Config | BackupSource::App(_) | BackupSource::Removable(_) => {}
        }
    }
    let mi = super::mountinfo();
    let mounts = rynas_storage::mounts::parse_mountinfo(&mi);
    let volumes = paths
        .iter()
        .filter(|p| !p.is_empty())
        .map(|p| super::mount_point_of(p, &mi))
        .map(|mp| {
            let source = mounts.iter().find(|m| m.mountpoint == mp).map(|m| m.source.clone()).unwrap_or_default();
            let (uuid, label) = fs_identity(&source);
            DefinitionVolume { path: mp, uuid, label }
        })
        .collect();
    let secrets = if job.definition.include_secrets {
        // the destination's secrets as they are now (a token rclone refreshed included);
        // `build` never keeps the repository password
        let mut m: BTreeMap<String, String> = super::unseal_job(s, job).map_err(|e| e.2)?.to_map();
        m.remove("repository_password");
        Some(m)
    } else {
        None
    };
    Ok(Context {
        schedule: task.map(|t| t.trigger.clone()),
        enabled: task.is_some_and(|t| t.enabled),
        notify: task.map(|t| t.notify),
        hostname: host.to_string(),
        machine: machine.to_string(),
        rynas_version: env!("CARGO_PKG_VERSION").to_string(),
        volumes,
        shares,
        secrets,
    })
}

/// The UUID and label of the filesystem on the block device `source` (best effort: empty
/// when unknown). btrfs: the filesystem of any of its devices.
fn fs_identity(source: &str) -> (String, String) {
    let Ok(dev) = std::fs::canonicalize(source) else {
        return (String::new(), String::new());
    };
    let linked = |dir: &str| -> String {
        std::fs::read_dir(dir)
            .into_iter()
            .flatten()
            .flatten()
            .find(|e| std::fs::canonicalize(e.path()).is_ok_and(|t| t == dev))
            .map(|e| unescape(&e.file_name().to_string_lossy()))
            .unwrap_or_default()
    };
    let mut uuid = linked("/dev/disk/by-uuid");
    let mut label = linked("/dev/disk/by-label");
    if uuid.is_empty() {
        // a btrfs filesystem on several devices: /sys/fs/btrfs/<uuid>/devices/<name>
        let name = dev.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
        if let Some(fs) = std::fs::read_dir("/sys/fs/btrfs")
            .into_iter()
            .flatten()
            .flatten()
            .find(|e| !name.is_empty() && e.path().join("devices").join(&name).exists())
        {
            uuid = fs.file_name().to_string_lossy().to_string();
            if label.is_empty() {
                label = std::fs::read_to_string(fs.path().join("label")).unwrap_or_default().trim().to_string();
            }
        }
    }
    (uuid, label)
}

/// udev's `\x2f`-style escapes in `/dev/disk/by-label` names.
fn unescape(s: &str) -> String {
    let mut out = Vec::with_capacity(s.len());
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'\\'
            && b.get(i + 1) == Some(&b'x')
            && let Some(v) = s.get(i + 2..i + 4).and_then(|h| u8::from_str_radix(h, 16).ok())
        {
            out.push(v);
            i += 4;
            continue;
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// A definition found in a repository: the newest per (job, machine tag), with its version.
pub(super) struct Found {
    pub definition: Result<JobDefinition, ReadError>,
    pub snapshot: String,
}

/// The job name and owner (machine tag, else host) of a definition version.
fn identity_of(e: &SnapshotEntry) -> Option<(String, String)> {
    let job = e.tags.iter().find_map(|t| t.strip_prefix(DEFINITION_TAG_PREFIX))?.to_string();
    if !rynas_backup::valid_job_name(&job) || !e.paths.iter().eq([definition_path(&job)].iter()) {
        return None;
    }
    let owner = e
        .tags
        .iter()
        .find(|t| t.starts_with(MACHINE_TAG_PREFIX))
        .cloned()
        .unwrap_or_else(|| format!("host:{}", e.hostname));
    Some((job, owner))
}

/// The newest definition version per job and owner, newest first, at most [`READ_MAX`].
fn newest_per_job(list: Vec<SnapshotEntry>) -> Vec<(String, SnapshotEntry)> {
    let mut best: BTreeMap<(String, String), SnapshotEntry> = BTreeMap::new();
    for e in list {
        let Some(k) = identity_of(&e) else { continue };
        if best.get(&k).is_none_or(|b| e.time_ms > b.time_ms) {
            best.insert(k, e);
        }
    }
    let mut out: Vec<(String, SnapshotEntry)> = best.into_iter().map(|((job, _), e)| (job, e)).collect();
    out.sort_by_key(|(_, e)| std::cmp::Reverse(e.time_ms));
    out.truncate(READ_MAX);
    out
}

/// Every job definition among the versions `list` of the repository `spec` names (read
/// only; the newest per job and writer, at most 32, newest first), for the scan task: each
/// read moves its progress from 10 to 100 %, its cancel stops them. `key` names the
/// repository for the worker's cache folder.
pub(super) async fn read_all(
    s: &ResticSvc,
    spec: &RepoSpec,
    key: &str,
    list: &[SnapshotEntry],
    ctx: &TaskCtx,
) -> Result<Vec<Found>, String> {
    let defs: Vec<SnapshotEntry> = list.iter().filter(|e| e.tags.iter().any(|t| t == DEFINITION_TAG)).cloned().collect();
    let newest = newest_per_job(defs);
    let dir = dump_dir(s)?;
    let n = newest.len().max(1);
    let mut out = Vec::new();
    for (i, (job, e)) in newest.into_iter().enumerate() {
        if ctx.is_cancelled() {
            return Err("cancelled".into());
        }
        ctx.progress((10 + i * 90 / n) as u8);
        ctx.log(&format!("reading the description of job {job} (version {})", super::short(&e.id)));
        let definition = dump(s, spec, key, dir.path(), &job, &e.id, ctx.token()).await;
        out.push(Found {
            definition,
            snapshot: e.id,
        });
    }
    ctx.progress(100);
    Ok(out)
}

/// The definition of `job` in the version `snapshot`, exactly that one (read only, 110 s):
/// the version must be a definition of that job.
pub(super) async fn read_one(s: &ResticSvc, spec: &RepoSpec, key: &str, job: &str, snapshot: &str) -> Result<JobDefinition, ReadError> {
    let dir = dump_dir(s).map_err(ReadError::Invalid)?;
    dump(s, spec, key, dir.path(), job, snapshot, &CancellationToken::new()).await
}

/// A private temporary folder for the dumps (removed when dropped).
fn dump_dir(s: &ResticSvc) -> Result<tempfile::TempDir, String> {
    use std::os::unix::fs::DirBuilderExt;
    let base = super::dl_dir(&s.prot.state_dir);
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&base)
        .map_err(|e| e.to_string())?;
    tempfile::Builder::new().prefix("def-").tempdir_in(&base).map_err(|e| e.to_string())
}

/// Reads `/rynas-definition/<job>/job.json` of version `snapshot` (in the scope of the
/// definition's tag: another version is refused).
async fn dump(
    s: &ResticSvc,
    spec: &RepoSpec,
    key: &str,
    dir: &FsPath,
    job: &str,
    snapshot: &str,
    cancel: &CancellationToken,
) -> Result<JobDefinition, ReadError> {
    let file = dir.join(format!("{job}.json"));
    let op = WorkerOp::Dump {
        snapshot: snapshot.to_string(),
        path: format!("{}/{DEFINITION_FILE}", definition_path(job)),
        out: file.display().to_string(),
        max_bytes: DEFINITION_MAX_BYTES,
        scope: Some(SnapshotScope {
            tag: definition_tag(job),
            legacy: true,
            ..Default::default()
        }),
    };
    let r = match worker(s, spec, key, op, cancel).await {
        Ok(_) => match std::fs::read(&file) {
            Ok(bytes) => parse(&bytes),
            Err(err) => Err(ReadError::Invalid(err.to_string())),
        },
        Err(err) => Err(ReadError::Invalid(err)),
    };
    let _ = std::fs::remove_file(&file);
    r
}

/// One read-only worker operation on the repository `spec` (refreshed tokens are not kept:
/// the repository may be no job's).
async fn worker(s: &ResticSvc, spec: &RepoSpec, key: &str, op: WorkerOp, cancel: &CancellationToken) -> Result<WorkerEvent, String> {
    let req = s.request(key, spec.clone(), op);
    let limits = Limits {
        timeout: Some(super::READ_TIMEOUT),
        ..Default::default()
    };
    run_worker(&s.launch, key, &req, cancel, &limits, |_| {}).await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(id: &str, time_ms: u64, host: &str, tags: &[&str], path: &str) -> SnapshotEntry {
        SnapshotEntry {
            id: id.into(),
            time_ms,
            hostname: host.into(),
            paths: vec![path.into()],
            tags: tags.iter().map(|t| t.to_string()).collect(),
            files: None,
            bytes: None,
            added_bytes: None,
            summary: None,
            delete_protected: false,
        }
    }

    #[test]
    fn newest_per_job_and_owner() {
        let d = "rynas-definition";
        let list = vec![
            entry("a1", 1, "nas", &[d, "rynas-definition:docs", "rynas-machine:a"], "/rynas-definition/docs"),
            entry("a2", 5, "nas", &[d, "rynas-definition:docs", "rynas-machine:a"], "/rynas-definition/docs"),
            entry("b1", 3, "nas", &[d, "rynas-definition:docs", "rynas-machine:b"], "/rynas-definition/docs"),
            entry("c1", 4, "old", &[d, "rynas-definition:photos"], "/rynas-definition/photos"),
            // not a definition rynas wrote: another path, a bad name
            entry("x1", 9, "nas", &[d, "rynas-definition:docs"], "/volume1/docs"),
            entry("x2", 9, "nas", &[d, "rynas-definition:Bad Name"], "/rynas-definition/Bad Name"),
        ];
        let got: Vec<(String, String)> = newest_per_job(list).into_iter().map(|(j, e)| (j, e.id)).collect();
        assert_eq!(
            got,
            vec![
                ("docs".to_string(), "a2".to_string()),
                ("photos".to_string(), "c1".to_string()),
                ("docs".to_string(), "b1".to_string()),
            ]
        );
    }

    /// Review: an unchanged definition removed from the repository (plain `restic forget
    /// --group-by host`) is written again; a new repository forgets the stored hash.
    #[test]
    fn a_missing_definition_is_written_again() {
        let stored = DefinitionState {
            written_ms: 1,
            hash: "h".into(),
            snapshot: "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef".into(),
        };
        let d = "rynas-definition";
        let there = entry(&stored.snapshot, 1, "nas", &[d], "/rynas-definition/docs");
        let short = entry("01234567", 1, "nas", &[d], "/rynas-definition/docs");
        let other = entry("fedcba98", 2, "nas", &[d], "/rynas-definition/docs");
        assert!(still_there(&stored, &[other.clone(), there]));
        assert!(still_there(&stored, std::slice::from_ref(&short)));
        assert!(!still_there(&stored, std::slice::from_ref(&other)), "only older or other ones");
        assert!(!still_there(&stored, &[]));
        assert!(!still_there(&DefinitionState { snapshot: String::new(), ..stored.clone() }, &[short]));

        let dir = tempfile::tempdir().unwrap();
        let mut st = status::read(dir.path(), "docs");
        st.definition = Some(stored);
        st.repository_bytes = Some(7);
        status::write(dir.path(), "docs", &st).unwrap();
        repository_created(dir.path(), "docs");
        let st = status::read(dir.path(), "docs");
        assert_eq!((st.definition, st.repository_bytes), (None, Some(7)));
    }

    #[test]
    fn keeps_only_the_newest() {
        let r = keep_newest(DEFINITION_KEEP);
        assert!(!r.is_empty());
        assert_eq!((r.last, r.daily, r.yearly, r.max_versions), (DEFINITION_KEEP, 0, 0, 0));
    }

    /// Runs `f` with the context of a task.
    async fn in_task<F, Fut, T>(tasks: &rynas_tasks::TaskManager, f: F) -> T
    where
        F: FnOnce(TaskCtx) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = T> + Send + 'static,
        T: Send + 'static,
    {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let id = tasks
            .spawn("backup.test", "admin", move |ctx| async move {
                let _ = tx.send(f(ctx).await);
                Ok(())
            })
            .unwrap();
        let _ = tasks.wait(&id).await;
        rx.await.expect("the task panicked")
    }

    /// Package C with the real worker on a local repository: a run that changed nothing
    /// writes no second definition, a change does; only the newest `DEFINITION_KEEP` stay;
    /// the job's versions, `latest`, retention (preview and real) and change list never see
    /// them; [`read_all`] finds the newest.
    ///
    /// Needs the worker: `RYNAS_TEST_WORKER=<rynas-backup-worker>` (skipped without).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn definitions_in_a_local_repository() {
        use rynas_api_types::backup::{Destination, Maintenance};
        use std::sync::Arc;
        let Some(exe) = std::env::var_os("RYNAS_TEST_WORKER") else {
            eprintln!("skipped: RYNAS_TEST_WORKER=<rynas-backup-worker> not set");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let b = dir.path().to_path_buf();
        let (root, state) = (b.join("root"), b.join("state"));
        std::fs::create_dir_all(&root).unwrap();
        let config = Arc::new(
            rynas_config::Config::open(
                rynas_config::ConfigOptions::new(&state, &root),
                Arc::new(rynas_config::MemorySystem::new("nas")),
                Vec::new(),
            )
            .unwrap(),
        );
        let ops = Arc::new(crate::ops::Ops::new(
            config,
            rynas_tasks::TaskManager::new(b.join("tasks0"), "nas", rynas_tasks::TaskConfig::default()).unwrap(),
        ));
        let prot = Arc::new(crate::protection::Protection::new(
            ops,
            Arc::new(rynas_scheduler::SchedulerDomain::new(
                rynas_scheduler::units::Paths::default(),
                Arc::new(|_: &str| None),
            )),
            Arc::new(rynas_btrfs::SnapshotsDomain::new(Arc::new(rynas_btrfs::MemorySnapshots::new()))),
            Arc::new(rynas_scheduler::probe::FakeProbe::default()),
            Arc::new(rynas_scheduler::history::History::open(&b.join("scheduler.db")).unwrap()),
            Arc::new(rynas_notify::MemoryNotifier::default()),
            state.clone(),
        ));
        let s = ResticSvc::new(
            prot,
            rynas_backup::Launch::Direct { exe: exe.into() },
            true,
            state.join("notify"),
            "nas1",
        );
        let tasks = rynas_tasks::TaskManager::new(b.join("tasks"), "nas", rynas_tasks::TaskConfig::default()).unwrap();
        let data = b.join("data");
        std::fs::create_dir_all(&data).unwrap();
        std::fs::write(data.join("a.txt"), "hello").unwrap();
        let data_s = data.display().to_string();
        let mut job = BackupJob {
            name: "docs".into(),
            description: String::new(),
            sources: vec![BackupSource::Folder { path: data_s.clone() }],
            destination: Destination::Local {
                path: b.join("repo").display().to_string(),
            },
            retention: Retention::SMART,
            maintenance: Maintenance::default(),
            excludes: vec![],
            use_snapshot: false,
            stop_stacks: vec![],
            bandwidth_kib: 0,
            sealed: None,
            ssh_public_key: String::new(),
            overrides: Default::default(),
            definition: Default::default(),
            adoption: None,
            restore_test: Default::default(),
        };
        let spec = RepoSpec {
            repository: b.join("repo").display().to_string(),
            password: "correct-horse-battery-staple".into(),
            ..Default::default()
        };
        let own = super::super::scope_of(&s, "docs").await;
        let def_scope = scope("docs", &own.host, &own.machine);

        // a run of the job: its version, then the definition
        let run = |job: BackupJob| {
            let (s, spec, own, data_s) = (s.clone(), spec.clone(), own.clone(), data_s.clone());
            in_task(&tasks, move |ctx| async move {
                let _ = super::super::op(&s, &job, &spec, WorkerOp::Init, &ctx).await;
                let backup = WorkerOp::Backup {
                    sources: vec![WorkerSource {
                        read: data_s.clone(),
                        as_path: data_s,
                        excludes: vec![],
                        ignore_ctime: false,
                    }],
                    tags: vec!["rynas".into(), rynas_backup::job_tag("docs"), own.machine.clone()],
                    host: own.host.clone(),
                    excludes: vec![],
                    scope: Some(own),
                };
                let WorkerEvent::BackedUp { snapshot } = super::super::op(&s, &job, &spec, backup, &ctx).await.unwrap() else {
                    panic!("no version")
                };
                let mut warnings = Vec::new();
                after_run(&s, &job, &spec, &ctx, &mut warnings).await;
                (snapshot.id, warnings)
            })
        };
        let job0 = job.clone();
        let list = |scope: SnapshotScope| {
            let (s, spec, job) = (s.clone(), spec.clone(), job0.clone());
            in_task(&tasks, move |ctx| async move {
                match super::super::op(&s, &job, &spec, WorkerOp::Snapshots { scope: Some(scope) }, &ctx).await.unwrap() {
                    WorkerEvent::Snapshots { list } => list,
                    other => panic!("{other:?}"),
                }
            })
        };
        let definition_of = || status::read(&state, "docs").definition;

        let (v1, w) = run(job.clone()).await;
        assert!(w.is_empty(), "{w:?}");
        let d1 = definition_of().expect("a definition after the first run");
        assert_eq!(d1.hash.len(), 64);
        assert!(!std::path::Path::new(&staging_dir(&state, "docs")).exists(), "the staging folder is removed");
        // nothing changed: no second definition
        let (v2, w) = run(job.clone()).await;
        assert!(w.is_empty(), "{w:?}");
        assert_eq!(definition_of(), Some(d1.clone()));
        assert_eq!(list(def_scope.clone()).await.len(), 1);
        // a change: a second one, then never more than DEFINITION_KEEP
        let mut ids = vec![d1.snapshot.clone()];
        for i in 0..=DEFINITION_KEEP {
            job.excludes = vec![format!("*.tmp{i}")];
            let (_, w) = run(job.clone()).await;
            assert!(w.is_empty(), "{w:?}");
            let d = definition_of().unwrap();
            assert!(!ids.contains(&d.snapshot));
            ids.push(d.snapshot);
        }
        let defs = list(def_scope.clone()).await;
        assert_eq!(defs.len(), DEFINITION_KEEP as usize);
        let newest = ids.last().unwrap().clone();
        assert_eq!(defs[0].id, newest);
        for d in &defs {
            assert!(d.tags.contains(&DEFINITION_TAG.to_string()) && d.tags.contains(&definition_tag("docs")));
            assert!(d.tags.contains(&own.machine) && d.tags.contains(&"rynas".to_string()));
            assert!(!d.tags.contains(&rynas_backup::job_tag("docs")), "never the job's tag");
            assert_eq!(d.paths, vec![definition_path("docs")]);
        }

        // the job's versions: never a definition
        let job_list = list(own.clone()).await;
        let job_ids: Vec<&str> = job_list.iter().map(|e| e.id.as_str()).collect();
        assert_eq!(job_list.len(), 2 + DEFINITION_KEEP as usize + 1);
        assert!(job_ids.contains(&v1.as_str()) && job_ids.contains(&v2.as_str()));
        assert!(job_list.iter().all(|e| e.paths == vec![data_s.clone()]));
        let (s2, spec2, job2, own2) = (s.clone(), spec.clone(), job.clone(), own.clone());
        let (latest, preview, diff, forgot) = in_task(&tasks, move |ctx| async move {
            let o = |op| super::super::op(&s2, &job2, &spec2, op, &ctx);
            let latest = o(WorkerOp::Ls {
                snapshot: "latest".into(),
                path: "/".into(),
                scope: Some(own2.clone()),
            })
            .await
            .unwrap();
            let preview = o(WorkerOp::Retain {
                scope: own2.clone(),
                retention: keep_newest(1),
                dry_run: true,
                min_age_days: 0,
                schedule_interval_s: None,
                before_run: false,
            })
            .await
            .unwrap();
            let newest_job = match o(WorkerOp::Snapshots { scope: Some(own2.clone()) }).await.unwrap() {
                WorkerEvent::Snapshots { list } => list[0].id.clone(),
                other => panic!("{other:?}"),
            };
            let diff = o(WorkerOp::Diff {
                to: newest_job,
                from: None,
                limit: 10,
                csv: false,
                scope: Some(own2.clone()),
                after: None,
                filter: String::new(),
                kinds: vec![],
            })
            .await
            .unwrap();
            // the job's own retention, for real
            let forgot = o(WorkerOp::Forget {
                scope: own2,
                retention: keep_newest(1),
                dry_run: false,
                min_age_days: 0,
            })
            .await
            .unwrap();
            (latest, preview, diff, forgot)
        })
        .await;
        let WorkerEvent::Entries { list: entries } = latest else { panic!("{latest:?}") };
        assert!(entries.iter().all(|e| !e.path.starts_with(DEFINITION_ROOT_DIR)), "{entries:?}");
        let WorkerEvent::Retained { timeline } = preview else { panic!("{preview:?}") };
        assert_eq!(timeline.versions.len(), job_list.len());
        assert!(timeline.versions.iter().all(|v| !ids.contains(&v.snapshot.id)));
        let WorkerEvent::Diffed { diff } = diff else { panic!("{diff:?}") };
        assert!(job_ids.contains(&diff.from.as_str()), "the previous version is the job's: {}", diff.from);
        let WorkerEvent::Forgot { remove, .. } = forgot else { panic!("{forgot:?}") };
        assert_eq!(remove.len(), job_list.len() - 1);
        assert!(remove.iter().all(|e| !ids.contains(&e.id)));
        // the job's retention left every definition
        assert_eq!(list(def_scope.clone()).await.len(), DEFINITION_KEEP as usize);

        // read back as package D's scan does
        let (s2, spec2, j2) = (s.clone(), spec.clone(), job0.clone());
        let found = in_task(&tasks, move |ctx| async move {
            let WorkerEvent::Snapshots { list } =
                super::super::op(&s2, &j2, &spec2, WorkerOp::Snapshots { scope: None }, &ctx).await.unwrap()
            else {
                panic!("no list")
            };
            read_all(&s2, &spec2, "docs", &list, &ctx).await
        })
        .await
        .unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].snapshot, newest);
        let def = found[0].definition.as_ref().unwrap();
        assert_eq!(def.job.name, "docs");
        assert_eq!(def.job.excludes, job.excludes);
        assert_eq!(def.machine, own.machine);
        assert_eq!(def.job.sealed, None);
        assert!(def.secrets.is_none());
        assert!(!def.volumes.is_empty(), "the volume of {data_s}");

        // gone by hand (plain restic) while the job did not change: the next run writes it
        // again (review)
        let mut st = status::read(&state, "docs");
        st.definition.as_mut().unwrap().snapshot = "deadbeef".into();
        status::write(&state, "docs", &st).unwrap();
        let (_, w) = run(job.clone()).await;
        assert!(w.is_empty(), "{w:?}");
        let again = definition_of().unwrap();
        assert_ne!(again.snapshot, "deadbeef");
        assert!(list(def_scope.clone()).await.iter().any(|e| e.id == again.snapshot));
        // and an unchanged one still there is not written twice
        let (_, w) = run(job.clone()).await;
        assert!(w.is_empty(), "{w:?}");
        assert_eq!(definition_of(), Some(again));
    }

    /// `/rynas-definition` as a prefix of the paths a job's root listing must never show.
    const DEFINITION_ROOT_DIR: &str = rynas_api_types::backup::DEFINITION_ROOT;

    #[test]
    fn udev_escapes() {
        assert_eq!(unescape("my\\x20disk"), "my disk");
        assert_eq!(unescape("a\\x2fb"), "a/b");
        assert_eq!(unescape("plain\\xZZ"), "plain\\xZZ");
    }
}
