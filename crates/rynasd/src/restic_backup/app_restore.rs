//! B2 app restores in rynasd (package C — docs/backup/b2-work-packages.md): the app
//! versions of a job, the manifest of one, the restore plan (no side effects) and the
//! restore task.
//!
//! A version is the manifest's version (`/rynas-apps/<stack>`, [`APP_MANIFEST`]) plus the
//! versions of the same run (its run tag, written by the same NAS) for each folder of the
//! manifest. Versions written by any NAS are listed (the job's tag still applies): a clean
//! NAS attached to the repository restores another NAS' apps. The restore (task
//! `backup.app_restore`, holding the job's repository lock):
//! 1. with `replace`, the existing stack is taken down (`compose down`, never its volumes)
//!    and every folder in the way kept aside as `<folder>.before-restore-<ms>`;
//! 2. the stack folder as a new btrfs subvolume (rynas-docker's `StackFs`) on the original
//!    volume or `volume`, the outside folders and the named volumes (`docker volume create`
//!    with the compose labels) at their places, each restored into a staging folder inside
//!    it and moved into place; outside folders moved to another volume or name are written
//!    into the compose files and `.env`;
//! 3. `database: dumps`: the database folders emptied, the database services started alone
//!    (`compose up <services>`) and waited for, the roles then the dumps loaded with
//!    [`rynas_backup::dumps::restore_argv`]; SQLite files put back on the host;
//! 4. images pulled by the recorded digest (tagged as the compose file names them) when the
//!    tag is missing or moved, the stack started (`start`), its health waited for, and the
//!    `after_restore` hooks run.
//!
//! A restore that fails or is cancelled before the data is whole puts the app back
//! ([`put_back`]): the folders kept aside return to their places, the partial copies go and
//! the services that ran start again. Later failures (the start, a hook) leave the restored
//! app.
//!
//! [`APP_MANIFEST`]: rynas_api_types::backup::APP_MANIFEST

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path as FsPath, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use axum::Json;
use axum::extract::rejection::JsonRejection;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use futures_util::future::BoxFuture;
use rynas_api_types::backup::{
    APP_FORMAT, APP_MANIFEST, APP_ROOT, AppFolder, AppFolderRole, AppManifest, AppRestoreFolder, AppRestorePlan,
    AppRestoreProblem, AppRestoreProblemKind, AppRestoreRequest, AppVersion, AppVolume, BackupJob, DbDump, DbEngine, DbRestore,
    DumpRecord, HookPoint, MACHINE_TAG_PREFIX, RUN_TAG_PREFIX, RepoSpec, SnapshotEntry, SnapshotScope, WorkerEvent,
    WorkerOp, app_path,
};
use rynas_api_types::error_codes;
use rynas_docker::stacks::ComposeAction;
use rynas_tasks::{CancellationToken, Cmd, CmdOutput, TaskCtx};
use serde::Deserialize;

use super::{ResticSvc, RsState, check_name, json_body, svc};
use crate::ops::{Error, Res, user};
use crate::protection::{blocking, conflict, invalid};

/// Largest manifest read from a version.
const MANIFEST_MAX: u64 = 1 << 20;
/// Manifests kept in memory (by full snapshot id: a version never changes).
const MANIFESTS_KEPT: usize = 512;
/// Manifests read at once for a list (each a worker run).
const MANIFEST_READS: usize = 2;
/// How long a database service may take to accept connections, and the stack to be healthy.
const READY_WAIT: Duration = Duration::from_secs(300);
const HEALTH_WAIT: Duration = Duration::from_secs(300);
/// Short `docker` commands.
const DOCKER_SHORT: Duration = Duration::from_secs(60);
/// An image download.
const PULL_TIMEOUT: Duration = Duration::from_secs(30 * 60);
/// Loading one dump (big databases take hours on a NAS).
const LOAD_TIMEOUT: Duration = Duration::from_secs(24 * 3600);
/// Output kept of a command run in a container.
const TAIL: usize = 64 << 10;
/// `PATH` of the `docker` client started here (as [`Cmd::env_clear`] gives).
const CHILD_PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";
/// Stops process `$1` inside a container (stopping the `docker exec` client does not).
const KILL_SH: &str = r#"kill -TERM "$1" 2>/dev/null || exit 0
for i in 1 2 3 4 5; do sleep 1; kill -0 "$1" 2>/dev/null || exit 0; done
kill -KILL "$1" 2>/dev/null; exit 0"#;

// ------------------------------------------------------------------ the repository

/// Where an app restore reads the repository: the worker through the job's lock (the
/// restore task) or as a read of the HTTP routes (tests: the worker binary directly).
pub(super) trait Repo: Send + Sync {
    /// The job's versions written by any NAS.
    fn snapshots(&self) -> BoxFuture<'_, Result<Vec<SnapshotEntry>, String>>;
    /// One file of a version written to `out` (refused when larger than `max`).
    fn dump<'a>(&'a self, snapshot: &'a str, path: &'a str, out: &'a FsPath, max: u64) -> BoxFuture<'a, Result<(), String>>;
    /// The folder `path` of a version restored below `target`.
    fn restore<'a>(&'a self, snapshot: &'a str, path: &'a str, target: &'a FsPath) -> BoxFuture<'a, Result<(), String>>;
    /// A folder rynasd and the worker both see, for files read out of versions.
    fn scratch(&self) -> PathBuf;
}

/// The reads of the HTTP routes (no repository lock, as browsing).
struct ReadRepo {
    s: Arc<ResticSvc>,
    name: String,
    scope: SnapshotScope,
}

impl ReadRepo {
    /// The applied job `name` (404 when there is none).
    async fn new(s: &Arc<ResticSvc>, name: &str) -> Res<ReadRepo> {
        let (s2, n) = (s.clone(), name.to_string());
        blocking(&s.prot, move |_| super::applied_job(&s2, &n)).await?;
        Ok(ReadRepo {
            s: s.clone(),
            name: name.to_string(),
            scope: super::scope_of(s, name).await,
        })
    }
}

impl Repo for ReadRepo {
    fn snapshots(&self) -> BoxFuture<'_, Result<Vec<SnapshotEntry>, String>> {
        Box::pin(async move {
            let scope = self.scope.clone().any_owner();
            // the key of the versions list of every NAS (`snapshots?all_hosts=true`)
            let key = format!("snapshots:{}", serde_json::to_string(&scope).unwrap_or_default());
            match super::read_op_cached(&self.s, &self.name, WorkerOp::Snapshots { scope: Some(scope) }, &key).await {
                Ok(WorkerEvent::Snapshots { list }) => Ok(list),
                Ok(_) => Err("unexpected answer".into()),
                Err(e) => Err(e.2),
            }
        })
    }

    fn dump<'a>(&'a self, snapshot: &'a str, path: &'a str, out: &'a FsPath, max: u64) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(async move {
            let op = WorkerOp::Dump {
                snapshot: snapshot.to_string(),
                path: path.to_string(),
                out: out.display().to_string(),
                max_bytes: max,
                scope: Some(self.scope.clone()),
            };
            match super::read_op(&self.s, &self.name, op).await {
                Ok(WorkerEvent::Dumped { .. }) => Ok(()),
                Ok(_) => Err("unexpected answer".into()),
                // the job was found by `new`: a missing version, said again the worker's
                // way so `gateway` answers it 404 too
                Err(e) if e.0 == StatusCode::NOT_FOUND => {
                    Err(format!("{}{snapshot}", rynas_api_types::backup::WORKER_SNAPSHOT_MISSING))
                }
                Err(e) => Err(e.2),
            }
        })
    }

    fn restore<'a>(&'a self, _: &'a str, _: &'a str, _: &'a FsPath) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(async { Err("a read never restores".to_string()) })
    }

    fn scratch(&self) -> PathBuf {
        super::dl_dir(&self.s.prot.state_dir)
    }
}

/// The restore task's worker runs (under the job's lock, logged in the task).
struct TaskRepo {
    s: Arc<ResticSvc>,
    job: BackupJob,
    spec: RepoSpec,
    scope: SnapshotScope,
    ctx: TaskCtx,
}

impl Repo for TaskRepo {
    fn snapshots(&self) -> BoxFuture<'_, Result<Vec<SnapshotEntry>, String>> {
        Box::pin(async move {
            let op = WorkerOp::Snapshots { scope: Some(self.scope.clone().any_owner()) };
            match super::op(&self.s, &self.job, &self.spec, op, &self.ctx).await? {
                WorkerEvent::Snapshots { list } => Ok(list),
                _ => Err("unexpected answer".into()),
            }
        })
    }

    fn dump<'a>(&'a self, snapshot: &'a str, path: &'a str, out: &'a FsPath, max: u64) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(async move {
            let op = WorkerOp::Dump {
                snapshot: snapshot.to_string(),
                path: path.to_string(),
                out: out.display().to_string(),
                max_bytes: max,
                scope: Some(self.scope.clone()),
            };
            super::op(&self.s, &self.job, &self.spec, op, &self.ctx).await.map(|_| ())
        })
    }

    fn restore<'a>(&'a self, snapshot: &'a str, path: &'a str, target: &'a FsPath) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(async move {
            let op = WorkerOp::Restore {
                snapshot: snapshot.to_string(),
                paths: vec![path.to_string()],
                target: Some(target.display().to_string()),
                scope: Some(self.scope.clone()),
            };
            if let WorkerEvent::Restored { files, bytes } = super::op(&self.s, &self.job, &self.spec, op, &self.ctx).await? {
                self.ctx.log(&format!("{path}: {files} files, {}", super::bytes(bytes)));
            }
            Ok(())
        })
    }

    fn scratch(&self) -> PathBuf {
        super::dl_dir(&self.s.prot.state_dir)
    }
}

// ------------------------------------------------------------------ versions and manifests

fn manifests() -> &'static Mutex<HashMap<String, AppManifest>> {
    static M: OnceLock<Mutex<HashMap<String, AppManifest>>> = OnceLock::new();
    M.get_or_init(Default::default)
}

/// The manifest of the app version `snapshot` of `stack` (kept by full id once read).
async fn read_manifest(repo: &dyn Repo, snapshot: &str, stack: &str) -> Result<AppManifest, String> {
    let full = snapshot.len() == 64;
    if full && let Some(m) = manifests().lock().unwrap_or_else(|p| p.into_inner()).get(snapshot) {
        return Ok(m.clone());
    }
    let base = repo.scratch();
    let dir = tokio::task::spawn_blocking(move || -> std::io::Result<tempfile::TempDir> {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&base)?;
        tempfile::Builder::new().prefix("app-").tempdir_in(&base)
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| format!("a folder for the manifest: {e}"))?;
    let out = dir.path().join(APP_MANIFEST);
    let path = format!("{}/{APP_MANIFEST}", app_path(stack));
    repo.dump(snapshot, &path, &out, MANIFEST_MAX).await?;
    let bytes = std::fs::read(&out).map_err(|e| format!("{path}: {e}"))?;
    if bytes.len() as u64 > MANIFEST_MAX {
        return Err(format!("{path} is larger than 1 MiB"));
    }
    let m: AppManifest = serde_json::from_slice(&bytes).map_err(|e| format!("{path} is not a manifest: {e}"))?;
    if m.stack != stack {
        return Err(format!("{path} describes stack {:?}", m.stack));
    }
    if full {
        let mut g = manifests().lock().unwrap_or_else(|p| p.into_inner());
        if g.len() >= MANIFESTS_KEPT {
            g.clear();
        }
        g.insert(snapshot.to_string(), m.clone());
    }
    Ok(m)
}

fn tag_with<'a>(e: &'a SnapshotEntry, prefix: &str) -> Option<&'a str> {
    e.tags.iter().find(|t| t.starts_with(prefix)).map(String::as_str)
}

/// Both versions were written by the same NAS: its machine tag, else (versions from before
/// machine tags) its host name.
fn same_writer(a: &SnapshotEntry, b: &SnapshotEntry) -> bool {
    match (tag_with(a, MACHINE_TAG_PREFIX), tag_with(b, MACHINE_TAG_PREFIX)) {
        (Some(x), Some(y)) => x == y,
        (None, None) => a.hostname == b.hostname,
        _ => false,
    }
}

/// The stack of an app's manifest version (its one path is `/rynas-apps/<stack>`).
fn stack_of(e: &SnapshotEntry) -> Option<&str> {
    let [p] = e.paths.as_slice() else { return None };
    let s = p.strip_prefix(APP_ROOT)?.strip_prefix('/')?;
    (rynas_docker::stacks::check_name(s).is_ok()).then_some(s)
}

/// The versions of the run of the manifest version `m` (its run tag, the same NAS), by
/// their one path.
fn run_of<'a>(list: &'a [SnapshotEntry], m: &SnapshotEntry) -> HashMap<&'a str, &'a SnapshotEntry> {
    let mut out: HashMap<&str, &SnapshotEntry> = HashMap::new();
    let Some(tag) = tag_with(m, RUN_TAG_PREFIX) else { return out };
    for e in list.iter().filter(|e| e.tags.iter().any(|t| t == tag) && same_writer(e, m)) {
        if let [p] = e.paths.as_slice() {
            let keep = out.get(p.as_str()).is_none_or(|o| o.time_ms < e.time_ms);
            if keep {
                out.insert(p.as_str(), e);
            }
        }
    }
    out
}

/// The app versions of `list` (newest first), their manifests read through `repo`.
async fn versions_with(repo: &dyn Repo, list: &[SnapshotEntry]) -> Vec<AppVersion> {
    use futures_util::StreamExt;
    // owned: a stream of borrowed items trips the `Send` check of the route's future
    let mans: Vec<(SnapshotEntry, String)> = list
        .iter()
        .filter(|e| tag_with(e, RUN_TAG_PREFIX).is_some())
        .filter_map(|e| stack_of(e).map(|s| (e.clone(), s.to_string())))
        .collect();
    let read: Vec<_> = futures_util::stream::iter(mans)
        .map(|(e, stack)| async move {
            let m = read_manifest(repo, &e.id, &stack).await;
            (e, stack, m)
        })
        .buffer_unordered(MANIFEST_READS)
        .collect()
        .await;
    let mut out: Vec<AppVersion> = read
        .into_iter()
        .map(|(e, stack, m)| {
            let (e, stack) = (&e, stack.as_str());
            let run_tag = tag_with(e, RUN_TAG_PREFIX).unwrap_or_default().to_string();
            match m {
                Ok(m) => {
                    let run = run_of(list, e);
                    // a folder missing at backup time was never read: not one retention removed
                    let (absent, missing): (Vec<String>, Vec<String>) = m
                        .folders
                        .iter()
                        .filter(|f| !run.contains_key(f.path.as_str()))
                        .map(|f| f.path.clone())
                        .partition(|p| m.absent.contains(p));
                    let bytes = m
                        .folders
                        .iter()
                        .filter_map(|f| run.get(f.path.as_str()).and_then(|v| v.bytes))
                        .chain(e.bytes)
                        .sum();
                    AppVersion {
                        stack: stack.to_string(),
                        snapshot: e.id.clone(),
                        time_ms: e.time_ms,
                        run_tag,
                        complete: missing.is_empty() && absent.is_empty(),
                        missing,
                        absent,
                        dumps: m.dumps.len() as u32,
                        bytes: Some(bytes),
                    }
                }
                Err(err) => {
                    tracing::warn!("app version {} of {stack}: {err}", super::short(&e.id));
                    AppVersion {
                        stack: stack.to_string(),
                        snapshot: e.id.clone(),
                        time_ms: e.time_ms,
                        run_tag,
                        complete: false,
                        missing: vec![format!("{}/{APP_MANIFEST}", app_path(stack))],
                        absent: Vec::new(),
                        dumps: 0,
                        bytes: e.bytes,
                    }
                }
            }
        })
        .collect();
    out.sort_by(|a, b| b.time_ms.cmp(&a.time_ms).then_with(|| a.stack.cmp(&b.stack)));
    out
}

// ------------------------------------------------------------------ where things go

/// Where an app restore writes on this NAS.
#[derive(Debug, Clone)]
pub(super) struct Env {
    /// The mounted volumes and disks a restore may write below ([`super::restore_roots`]).
    pub roots: Vec<String>,
    /// The folder standing for `/` in the volume folders (`<prefix>/vol1`); `None` on a NAS.
    pub prefix: Option<String>,
    /// Named volumes made as bind volumes of folders below this one (tests run without the
    /// right to write in the engine's data root); `None`: the engine's own volumes.
    pub bind_volumes: Option<PathBuf>,
    /// Stack folders made as btrfs subvolumes where the filesystem is btrfs.
    pub subvolumes: bool,
}

impl Env {
    fn system(dry: bool) -> Env {
        Env {
            roots: super::restore_roots(&super::mountinfo()),
            prefix: None,
            bind_volumes: None,
            subvolumes: !dry,
        }
    }

    /// The volume label of `p` and the rest of it below the volume folder.
    fn label_of<'a>(&self, p: &'a str) -> Option<(String, &'a str)> {
        let p = match &self.prefix {
            Some(x) => p.strip_prefix(x.as_str())?,
            None => p,
        };
        rynas_api_types::storage::split_volume_path(p)
    }

    fn volume_dir(&self, label: &str) -> String {
        format!("{}{}", self.prefix.as_deref().unwrap_or(""), rynas_api_types::storage::volume_dir(label))
    }

    fn mounted(&self, dir: &str) -> bool {
        self.roots.iter().any(|r| r == dir)
    }
}

/// `rest` (a path below a volume folder) for the stack named `to` instead of `from`: each
/// component equal to `from` renamed; without one, the last component gets `-<to>`.
fn renamed_path(rest: &str, from: &str, to: &str) -> String {
    if from == to {
        return rest.to_string();
    }
    let mut parts: Vec<String> = rest.split('/').map(str::to_string).collect();
    let mut hit = false;
    for p in parts.iter_mut().filter(|p| *p == from) {
        *p = to.to_string();
        hit = true;
    }
    if !hit && let Some(last) = parts.last_mut() {
        last.push('-');
        last.push_str(to);
    }
    parts.join("/")
}

/// The name the named volume `v` of stack `from` gets in the stack restored as `to`, and
/// whether the compose file must be told (the volume had a `name:` of its own).
///
/// Under its own name a stack keeps its volumes. Under another name every volume of the
/// stack gets its own, `<to>_<key>` (compose's name for key `key` of project `to`), so the
/// copy never writes into the original's live data. `decl` (the manifest's declaration, or
/// for an older manifest the engine's compose labels of the volume) gives the key. Refused:
/// an `external` volume (made and shared outside the stack: there is no safe new name for
/// it, the app is restored under its own name instead), and a volume with a name of its own
/// whose key nothing tells.
fn renamed_volume(v: &str, from: &str, to: &str, decl: Option<&AppVolume>) -> Result<(String, bool), String> {
    if from == to {
        return Ok((v.to_string(), false));
    }
    match decl {
        Some(d) if d.external => Err(format!(
            "volume {v} is external (made and shared outside the stack): a copy under another name \
             cannot have its own, restore the app under its own name"
        )),
        Some(d) => Ok((format!("{to}_{}", d.key), v != format!("{from}_{}", d.key))),
        None => match v.strip_prefix(&format!("{from}_")) {
            Some(key) => Ok((format!("{to}_{key}"), false)),
            None => Err(format!(
                "volume {v} has a name of its own and this version does not say how the stack \
                 declares it (it may be another app's): restore the app under its own name"
            )),
        },
    }
}

/// How the stack of manifest `m` declares its named volume `v`: the manifest's declaration,
/// or (a manifest of an older rynas) the compose labels of the volume on this NAS when they
/// name the same stack.
async fn volume_decl(m: &AppManifest, v: &str, cancel: &CancellationToken) -> Option<AppVolume> {
    if let Some(d) = m.volumes.get(v) {
        return Some(d.clone());
    }
    let f = r#"{{index .Labels "com.docker.compose.project"}}|{{index .Labels "com.docker.compose.volume"}}"#;
    let o = docker_out(&["volume", "inspect", "--format", f, v], DOCKER_SHORT, cancel).await.ok()?;
    let (project, key) = o.trim().split_once('|')?;
    (project == m.stack && !key.is_empty()).then(|| AppVolume { key: key.to_string(), external: false })
}

/// Who else has the existing volume `v`: the compose project it was made for and the
/// containers mounting it, when they are not stack `stack`'s.
async fn volume_others(v: &str, stack: &str, cancel: &CancellationToken) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let f = r#"{{index .Labels "com.docker.compose.project"}}"#;
    if let Ok(o) = docker_out(&["volume", "inspect", "--format", f, v], DOCKER_SHORT, cancel).await {
        let p = o.trim();
        if !p.is_empty() && p != stack {
            out.push(format!("stack {p}"));
        }
    }
    let filter = format!("volume={v}");
    let f = r#"{{.Label "com.docker.compose.project"}}|{{.Names}}"#;
    let o = docker_out(&["ps", "-a", "--filter", &filter, "--format", f], DOCKER_SHORT, cancel).await.unwrap_or_default();
    for (project, name) in o.lines().filter_map(|l| l.split_once('|')) {
        let who = match project {
            p if p == stack => continue,
            "" => format!("container {name}"),
            p => format!("stack {p}"),
        };
        if !out.contains(&who) {
            out.push(who);
        }
    }
    out
}

/// The volumes of a stack restored under another name whose new names the compose file must
/// be given (they had a `name:` of their own): (key, old name, new name).
async fn volume_renames(m: &AppManifest, plan: &AppRestorePlan, cancel: &CancellationToken) -> Vec<(String, String, String)> {
    let mut out = Vec::new();
    for f in &plan.folders {
        let AppFolderRole::Volume { name: nv } = &f.role else { continue };
        let old = m.folders.iter().find(|o| o.path == f.from).and_then(|o| match &o.role {
            AppFolderRole::Volume { name } => Some(name.clone()),
            _ => None,
        });
        let Some(old) = old.filter(|o| o != nv) else { continue };
        let decl = volume_decl(m, &old, cancel).await;
        if let Ok((n, true)) = renamed_volume(&old, &m.stack, &plan.stack, decl.as_ref())
            && n == *nv
            && let Some(d) = decl
        {
            out.push((d.key, old, n));
        }
    }
    out
}

/// The compose override text that gives the volumes `renames` (key, old, new) their new
/// names: `existing` (the stack's override, if it has one) with the entries added under its
/// top-level `volumes:`, or a new override. Refused when the override already declares one
/// of the keys or its `volumes:` is not a plain block (the restore stops before anything
/// starts on the original's volumes).
fn volume_override(existing: Option<&str>, renames: &[(String, String, String)]) -> Result<String, String> {
    let entries = |indent: &str| -> String {
        renames
            .iter()
            .map(|(key, _, new)| format!("{indent}\"{key}\":\n{indent}{indent}name: \"{new}\"\n"))
            .collect()
    };
    let Some(text) = existing else {
        return Ok(format!(
            "# written by rynas: this copy of the app has volumes of its own\nvolumes:\n{}",
            entries("  ")
        ));
    };
    let lines: Vec<&str> = text.lines().collect();
    let top = |l: &str| l.starts_with("volumes:") || l.starts_with("\"volumes\":") || l.starts_with("'volumes':");
    let Some(at) = lines.iter().position(|l| top(l)) else {
        let sep = if text.is_empty() || text.ends_with('\n') { "" } else { "\n" };
        return Ok(format!("{text}{sep}volumes:\n{}", entries("  ")));
    };
    let head = lines[at].split('#').next().unwrap_or_default().trim_end();
    if !head.ends_with(':') {
        return Err(format!("the override's volumes ({}) are not a block rynas can add to", lines[at].trim()));
    }
    let body: Vec<&str> = lines[at + 1..]
        .iter()
        .copied()
        .take_while(|l| l.trim().is_empty() || l.starts_with(' ') || l.trim_start().starts_with('#'))
        .collect();
    let indent: String = body
        .iter()
        .find(|l| !l.trim().is_empty() && !l.trim_start().starts_with('#'))
        .map_or("  ".into(), |l| l.chars().take_while(|c| *c == ' ').collect());
    for (key, ..) in renames {
        let declared = body.iter().any(|l| {
            l.strip_prefix(indent.as_str()).is_some_and(|r| {
                !r.starts_with(' ')
                    && [format!("{key}:"), format!("\"{key}\":"), format!("'{key}':")].iter().any(|k| r.starts_with(k.as_str()))
            })
        });
        if declared {
            return Err(format!("the override already declares volume {key}: give it its new name there"));
        }
    }
    let mut out: Vec<String> = lines[..=at].iter().map(|l| l.to_string()).collect();
    out.push(entries(&indent).trim_end_matches('\n').to_string());
    out.extend(lines[at + 1..].iter().map(|l| l.to_string()));
    Ok(out.join("\n") + "\n")
}

/// Writes the new names of `renames` into the override of the stack in `dir` (made next to
/// the compose file, with its owner, when there is none).
fn write_volume_names(dir: &str, renames: &[(String, String, String)], ctx: &TaskCtx) -> Result<(), String> {
    use std::os::unix::fs::MetadataExt;
    let d = FsPath::new(dir);
    let main = rynas_docker::stacks::find_compose(d).ok_or_else(|| format!("{dir} has no compose file"))?;
    let files = rynas_docker::stacks::stack_files(d);
    let (path, existing) = match files.get(1) {
        Some(o) => (PathBuf::from(o), Some(std::fs::read_to_string(o).map_err(|e| format!("{o}: {e}"))?)),
        None => {
            let stem = main.rsplit_once('.').map_or(main, |(s, _)| s);
            (d.join(format!("{stem}.override.yaml")), None)
        }
    };
    let text = volume_override(existing.as_deref(), renames)?;
    std::fs::write(&path, text).map_err(|e| format!("{}: {e}", path.display()))?;
    if existing.is_none()
        && let Ok(md) = std::fs::metadata(d.join(main))
    {
        let _ = std::os::unix::fs::chown(&path, Some(md.uid()), Some(md.gid()));
    }
    for (key, old, new) in renames {
        ctx.log(&format!("volume {key}: named {new} in {} (the original's {old} is left alone)", path.display()));
    }
    Ok(())
}

/// A Docker volume name rynas passes to `docker` (as the engine accepts them).
fn volume_name_ok(v: &str) -> bool {
    !v.is_empty()
        && v.len() <= 255
        && v.as_bytes()[0].is_ascii_alphanumeric()
        && v.bytes().all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
}

enum PlaceError {
    /// The volume folder is not mounted here.
    Missing(String),
    /// Not a path below a volume folder.
    Outside(String),
}

/// Where the stack folder or an outside folder `path` goes.
fn place_of(env: &Env, path: &str, stack: &str, name: &str, new_vol: Option<&str>) -> Result<String, PlaceError> {
    let (label, rest) = env
        .label_of(path)
        .filter(|(_, rest)| !rest.is_empty())
        .ok_or_else(|| PlaceError::Outside(format!("{path} is not a folder inside a volume")))?;
    let vol = new_vol.map_or_else(|| env.volume_dir(&label), str::to_string);
    if !env.mounted(&vol) {
        return Err(PlaceError::Missing(vol));
    }
    Ok(format!("{vol}/{}", renamed_path(rest, stack, name)))
}

/// Free space of the filesystem holding `p` (or its nearest existing parent): its id and the
/// bytes available.
#[allow(clippy::unnecessary_cast)]
fn fs_free(p: &FsPath) -> Option<(u64, u64)> {
    use std::os::unix::ffi::OsStrExt;
    let mut p = p.to_path_buf();
    while std::fs::symlink_metadata(&p).is_err() {
        p = p.parent()?.to_path_buf();
    }
    let c = std::ffi::CString::new(p.as_os_str().as_bytes()).ok()?;
    // SAFETY: plain old data filled by the kernel
    let mut s: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: a valid C string and buffer
    if unsafe { libc::statvfs(c.as_ptr(), &mut s) } != 0 {
        return None;
    }
    Some((s.f_fsid as u64, (s.f_bavail as u64).saturating_mul(s.f_frsize as u64)))
}

// ------------------------------------------------------------------ docker

fn docker() -> Cmd {
    Cmd::new("docker").env_clear()
}

/// `docker args…`: its standard output, or why it failed.
async fn docker_out(args: &[&str], t: Duration, cancel: &CancellationToken) -> Result<String, String> {
    let o = docker()
        .args(args)
        .timeout(t)
        .run(Some(cancel), None)
        .await
        .map_err(|e| format!("docker {}: {e}", args.first().unwrap_or(&"")))?;
    if o.success() {
        Ok(o.stdout)
    } else {
        Err(format!(
            "docker {}: {}",
            args.iter().take(2).copied().collect::<Vec<_>>().join(" "),
            rynas_docker::stacks::compose_error(&o.stderr)
        ))
    }
}

async fn docker_ready(cancel: &CancellationToken) -> bool {
    docker_out(&["version", "--format", "{{.Server.Version}}"], DOCKER_SHORT, cancel).await.is_ok()
}

/// The engine's data root (`/vol1/docker/engine`).
async fn docker_root(cancel: &CancellationToken) -> Option<String> {
    let o = docker_out(&["info", "--format", "{{.DockerRootDir}}"], DOCKER_SHORT, cancel).await.ok()?;
    let r = o.trim();
    r.starts_with('/').then(|| r.to_string())
}

/// The folder of the named volume `name` when it exists.
async fn volume_mountpoint(name: &str, cancel: &CancellationToken) -> Option<String> {
    let o = docker_out(&["volume", "inspect", "--format", "{{.Mountpoint}}", name], DOCKER_SHORT, cancel).await.ok()?;
    let m = o.trim();
    m.starts_with('/').then(|| m.to_string())
}

/// The containers of compose project `project` (running or not), optionally of one service.
async fn project_containers(project: &str, service: Option<&str>, cancel: &CancellationToken) -> Vec<String> {
    let p = format!("label=com.docker.compose.project={project}");
    let mut args = vec!["ps", "-aq", "--no-trunc", "--filter", p.as_str()];
    let s = service.map(|s| format!("label=com.docker.compose.service={s}"));
    if let Some(s) = &s {
        args.extend(["--filter", s.as_str()]);
    }
    docker_out(&args, DOCKER_SHORT, cancel)
        .await
        .map(|o| o.split_whitespace().map(str::to_string).collect())
        .unwrap_or_default()
}

/// The folder of volume `name` as this restore sees it, and whether the volume exists.
async fn volume_data(env: &Env, name: &str, data_root: &str, cancel: &CancellationToken) -> (String, bool) {
    let mp = volume_mountpoint(name, cancel).await;
    match &env.bind_volumes {
        Some(b) => (b.join(name).display().to_string(), mp.is_some()),
        None => match mp {
            Some(m) => (m, true),
            None => (format!("{data_root}/volumes/{name}/_data"), false),
        },
    }
}

/// Creates the named volume `name` of stack `project` with compose's labels (compose takes
/// it as its own) and answers its folder.
async fn create_volume(env: &Env, name: &str, project: &str, cancel: &CancellationToken) -> Result<String, String> {
    if !volume_name_ok(name) {
        return Err(format!("invalid volume name {name:?}"));
    }
    let mut args: Vec<String> = vec!["volume".into(), "create".into(), "--label".into()];
    args.push(format!("com.docker.compose.project={project}"));
    if let Some(key) = name.strip_prefix(&format!("{project}_")) {
        args.extend(["--label".into(), format!("com.docker.compose.volume={key}")]);
    }
    if let Some(b) = &env.bind_volumes {
        let dev = b.join(name);
        std::fs::create_dir_all(&dev).map_err(|e| format!("{}: {e}", dev.display()))?;
        for o in ["type=none".to_string(), "o=bind".into(), format!("device={}", dev.display())] {
            args.extend(["--opt".into(), o]);
        }
    }
    args.push(name.to_string());
    let a: Vec<&str> = args.iter().map(String::as_str).collect();
    docker_out(&a, DOCKER_SHORT, cancel).await?;
    match &env.bind_volumes {
        Some(b) => Ok(b.join(name).display().to_string()),
        None => volume_mountpoint(name, cancel)
            .await
            .ok_or_else(|| format!("volume {name} was created but has no folder")),
    }
}

/// The compose command of the stack in `dir` (its compose file and override), for some
/// services only when `services` is not empty.
fn compose(name: &str, dir: &str, action: ComposeAction, services: &[String]) -> Result<Cmd, String> {
    let c = rynas_docker::stacks::native_cmd(name, FsPath::new(dir), action)
        .ok_or_else(|| format!("{dir} has no compose file"))?;
    // `--` keeps a service name from being read as an option
    Ok(if services.is_empty() { c } else { c.arg("--").args(services) })
}

async fn run_logged(ctx: &TaskCtx, cmd: &Cmd) -> Result<CmdOutput, String> {
    ctx.log(&format!("$ {}", cmd.display()));
    let o = cmd.run(Some(ctx.token()), None).await.map_err(|e| format!("{}: {e}", cmd.display()))?;
    if !o.success() {
        return Err(format!("{}: {}", cmd.display(), rynas_docker::stacks::compose_error(&o.stderr)));
    }
    Ok(o)
}

/// [`compose`] run and logged.
async fn run_compose(ctx: &TaskCtx, name: &str, dir: &str, action: ComposeAction, services: &[String]) -> Result<(), String> {
    run_logged(ctx, &compose(name, dir, action, services)?).await.map(|_| ())
}

/// The end of a stream (at most [`TAIL`] bytes); a line starting with
/// [`rynas_backup::dumps::PID_MARK`] gives the command's pid inside the container instead.
async fn tail_of<R: tokio::io::AsyncRead + Unpin>(r: Option<R>, pid: Option<Arc<Mutex<Option<u32>>>>) -> String {
    use tokio::io::AsyncBufReadExt;
    let Some(r) = r else { return String::new() };
    let mut lines = tokio::io::BufReader::new(r).lines();
    let mut keep = String::new();
    while let Ok(Some(l)) = lines.next_line().await {
        if let (Some(p), Some(v)) = (&pid, l.strip_prefix(rynas_backup::dumps::PID_MARK)) {
            let mut g = p.lock().unwrap_or_else(|p| p.into_inner());
            if g.is_none() {
                *g = v.trim().parse().ok();
                continue;
            }
        }
        keep.push_str(&l);
        keep.push('\n');
        if keep.len() > 2 * TAIL {
            let mut cut = keep.len() - TAIL;
            while !keep.is_char_boundary(cut) {
                cut += 1;
            }
            keep.drain(..cut);
        }
    }
    keep
}

/// `docker exec [-i] id argv…` with the file `input` on its standard input (streamed, never
/// in memory). At the time limit or on a cancel the command is stopped inside the container
/// too (by the pid its wrapper prints). A non-zero exit is an `Ok` output.
async fn exec_in(id: &str, argv: &[String], input: Option<&FsPath>, t: Duration, cancel: &CancellationToken) -> Result<CmdOutput, String> {
    use std::process::Stdio;
    let mut c = tokio::process::Command::new("docker");
    c.env_clear().env("PATH", CHILD_PATH).env("LC_ALL", "C").arg("exec");
    let stdin = match input {
        Some(p) => {
            c.arg("-i");
            Stdio::from(std::fs::File::open(p).map_err(|e| format!("{}: {e}", p.display()))?)
        }
        None => Stdio::null(),
    };
    c.arg(id).args(argv).stdin(stdin).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true);
    let mut child = c.spawn().map_err(|e| format!("docker exec: {e}"))?;
    let pid = Arc::new(Mutex::new(None));
    let out = tokio::spawn(tail_of(child.stdout.take(), None));
    let err = tokio::spawn(tail_of(child.stderr.take(), Some(pid.clone())));
    let status = tokio::select! {
        s = child.wait() => s.map_err(|e| format!("docker exec: {e}")),
        _ = tokio::time::sleep(t) => Err(format!("no end within {} s", t.as_secs())),
        _ = cancel.cancelled() => Err("cancelled".to_string()),
    };
    if status.is_err() {
        let _ = child.kill().await;
        let p = *pid.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(p) = p {
            let _ = docker()
                .args(["exec", id, "sh", "-c", KILL_SH, "rynas"])
                .arg(p.to_string())
                .timeout(Duration::from_secs(20))
                .run(None, None)
                .await;
        }
    }
    let (stdout, stderr) = (out.await.unwrap_or_default(), err.await.unwrap_or_default());
    let status = status?;
    Ok(CmdOutput { code: status.code(), stdout, stderr })
}

/// `postgres:16@sha256:…` → (`postgres:16`, `postgres@sha256:…`); without a digest only
/// the reference.
fn image_refs(s: &str) -> Option<(String, Option<String>)> {
    let ok = |r: &str| !r.is_empty() && !r.starts_with('-') && !r.chars().any(|c| c.is_whitespace() || c.is_control());
    let (name, digest) = match s.split_once('@') {
        Some((n, d)) => (n, Some(d)),
        None => (s, None),
    };
    if !ok(name) {
        return None;
    }
    let repo = match name.rfind(':') {
        Some(i) if !name[i..].contains('/') => &name[..i],
        _ => name,
    };
    Some((name.to_string(), digest.filter(|d| ok(d)).map(|d| format!("{repo}@{d}"))))
}

/// The image `spec` of the manifest made available under its reference: the recorded digest
/// pulled and tagged when the local tag is missing or moved (the image the data was written
/// with); without the digest in the registry, the tag as it is.
async fn ensure_image(spec: &str, ctx: &TaskCtx) -> Result<(), String> {
    let cancel = ctx.token();
    let (tag, digest) = image_refs(spec).ok_or_else(|| format!("invalid image {spec:?}"))?;
    let local = docker_out(&["image", "inspect", "--format", "{{json .RepoDigests}}", &tag], DOCKER_SHORT, cancel).await;
    let digests: Vec<String> = local.as_ref().ok().and_then(|o| serde_json::from_str(o.trim()).ok()).unwrap_or_default();
    match &digest {
        Some(d) => {
            let want = d.rsplit('@').next().unwrap_or_default();
            if digests.iter().any(|x| x.rsplit('@').next() == Some(want)) {
                return Ok(());
            }
            ctx.log(&format!("$ docker pull {d}"));
            match docker_out(&["pull", "--quiet", d], PULL_TIMEOUT, cancel).await {
                Ok(_) => {
                    docker_out(&["tag", d, &tag], DOCKER_SHORT, cancel).await?;
                    ctx.log(&format!("{tag}: the image the version was made with ({want})"));
                    return Ok(());
                }
                Err(e) if local.is_ok() => {
                    ctx.log(&format!("warning: {d} cannot be downloaded ({e}): {tag} as it is here"));
                    return Ok(());
                }
                Err(e) => ctx.log(&format!("warning: {d} cannot be downloaded ({e}): trying {tag}")),
            }
        }
        None if local.is_ok() => return Ok(()),
        None => {}
    }
    ctx.log(&format!("$ docker pull {tag}"));
    docker_out(&["pull", "--quiet", &tag], PULL_TIMEOUT, cancel).await.map(|_| ())
}

/// The mounts of each service in `docker compose config --format json`.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct Mounts {
    /// (host source, container target).
    binds: Vec<(String, String)>,
    /// Named volumes: (real name, container target).
    volumes: Vec<(String, String)>,
}

/// Where the database images keep their data inside the container (the official images,
/// Bitnami's, TimescaleDB's).
const DB_DATA: &[&str] = &["/var/lib/postgresql", "/var/lib/mysql", "/bitnami", "/home/postgres/pgdata"];

/// The host folders of a database service that hold its data: the mounts at the images' data
/// folders when there are any (a folder of settings or start scripts keeps its files), else
/// every mount (the data is somewhere of its own). `volume_dirs`: the folders of the volumes
/// this restore wrote.
fn data_folders(mt: &Mounts, volume_dirs: &HashMap<String, String>) -> Vec<String> {
    let data = |dst: &str| DB_DATA.iter().any(|d| within(dst, d));
    let known = mt.binds.iter().chain(&mt.volumes).any(|(_, dst)| data(dst));
    let binds = mt.binds.iter().map(|(src, dst)| (Some(src), dst));
    let volumes = mt.volumes.iter().map(|(name, dst)| (volume_dirs.get(name), dst));
    binds
        .chain(volumes)
        .filter(|(_, dst)| !known || data(dst))
        .filter_map(|(dir, _)| dir.cloned())
        .collect()
}

fn mounts_of(json: &str) -> Result<BTreeMap<String, Mounts>, String> {
    use serde_json::Value;
    let v: Value = serde_json::from_str(json).map_err(|e| format!("compose config: {e}"))?;
    let names: HashMap<&str, &str> = v
        .get("volumes")
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
        .map(|(k, d)| (k.as_str(), d.get("name").and_then(Value::as_str).unwrap_or(k)))
        .collect();
    let mut out = BTreeMap::new();
    for (svc, s) in v.get("services").and_then(Value::as_object).ok_or("compose config: no services")? {
        let mut m = Mounts::default();
        for e in s.get("volumes").and_then(Value::as_array).into_iter().flatten() {
            let (Some(src), Some(dst)) = (e.get("source").and_then(Value::as_str), e.get("target").and_then(Value::as_str)) else {
                continue;
            };
            match e.get("type").and_then(Value::as_str) {
                Some("bind") => m.binds.push((src.to_string(), dst.to_string())),
                Some("volume") => m.volumes.push((names.get(src).copied().unwrap_or(src).to_string(), dst.to_string())),
                _ => {}
            }
        }
        out.insert(svc.clone(), m);
    }
    Ok(out)
}

/// `docker ps` lines of the stack: (service, state, status).
async fn stack_states(project: &str, cancel: &CancellationToken) -> Vec<(String, String, String)> {
    let p = format!("label=com.docker.compose.project={project}");
    let f = r#"{{.Label "com.docker.compose.service"}}|{{.State}}|{{.Status}}"#;
    docker_out(&["ps", "-a", "--filter", &p, "--format", f], DOCKER_SHORT, cancel)
        .await
        .unwrap_or_default()
        .lines()
        .filter_map(|l| {
            let mut it = l.splitn(3, '|');
            Some((it.next()?.to_string(), it.next()?.to_string(), it.next()?.to_string()))
        })
        .collect()
}

/// Whether a container is up as wanted: running and healthy (or without a health check), or
/// a one-shot that ended well; `None` while it is still getting there.
fn settled(state: &str, status: &str) -> Option<bool> {
    match state {
        "running" if status.contains("health: starting") => None,
        "running" => Some(!status.contains("unhealthy")),
        "exited" => Some(status.starts_with("Exited (0)")),
        "created" | "restarting" => None,
        _ => Some(false),
    }
}

/// Waits until the database server of preset `d` accepts connections over TCP (an official
/// image's first start runs a socket-only server while it initialises), and answers its
/// container.
async fn wait_ready(project: &str, d: &DbDump, ctx: &TaskCtx) -> Result<String, String> {
    // through the wrapper: an empty preset user is the image's POSTGRES_USER, else postgres
    let probe = rynas_backup::dumps::ready_argv(d);
    if probe.is_empty() {
        return Err("SQLite has no server".into());
    }
    let cancel = ctx.token();
    let until = Instant::now() + READY_WAIT;
    ctx.log(&format!("waiting for the database of {} to accept connections", d.service));
    loop {
        if let Some(id) = project_containers(project, Some(&d.service), cancel).await.into_iter().next() {
            let ok = exec_in(&id, &probe, None, Duration::from_secs(20), cancel).await.is_ok_and(|o| o.success());
            if ok {
                return Ok(id);
            }
            let st = docker_out(&["inspect", "--format", "{{.State.Status}}", &id], DOCKER_SHORT, cancel).await.unwrap_or_default();
            if matches!(st.trim(), "exited" | "dead") {
                return Err(format!("the database service {} stopped while starting", d.service));
            }
        }
        if Instant::now() > until {
            return Err(format!("the database service {} did not accept connections within {} s", d.service, READY_WAIT.as_secs()));
        }
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_secs(2)) => {}
            _ = cancel.cancelled() => return Err("cancelled".into()),
        }
    }
}

/// Waits until every container of the stack runs (healthy where it has a health check);
/// answers the ones that did not, with their state.
async fn wait_started(project: &str, ctx: &TaskCtx) -> Vec<String> {
    let cancel = ctx.token();
    let until = Instant::now() + HEALTH_WAIT;
    loop {
        let states = stack_states(project, cancel).await;
        let bad: Vec<String> = states
            .iter()
            .filter(|(_, st, status)| settled(st, status) != Some(true))
            .map(|(svc, _, status)| format!("{svc}: {status}"))
            .collect();
        let pending = states.iter().any(|(_, st, status)| settled(st, status).is_none());
        let done = !states.is_empty() && (bad.is_empty() || !pending);
        if done || Instant::now() > until || cancel.is_cancelled() {
            for (svc, _, status) in &states {
                ctx.log(&format!("{svc}: {status}"));
            }
            return if states.is_empty() { vec!["no container started".into()] } else { bad };
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
}

// ------------------------------------------------------------------ files

/// Every occurrence of a moved folder's path in `text` (as a whole path: not followed by
/// more name characters) replaced by its new place. Answers the text and the count.
fn rewrite_paths(text: &str, moves: &[(String, String)]) -> (String, usize) {
    let path_char = |b: u8| b.is_ascii_alphanumeric() || b"/._-".contains(&b);
    let mut out = text.to_string();
    let mut n = 0;
    for (from, to) in moves.iter().filter(|(f, t)| !f.is_empty() && f != t) {
        let mut res = String::with_capacity(out.len());
        let mut i = 0;
        while let Some(pos) = out[i..].find(from.as_str()) {
            let (start, end) = (i + pos, i + pos + from.len());
            let b = out.as_bytes();
            let whole = (start == 0 || !path_char(b[start - 1])) && (end == b.len() || !path_char(b[end]) || b[end] == b'/');
            res.push_str(&out[i..start]);
            if whole {
                res.push_str(to);
                n += 1;
            } else {
                res.push_str(from);
            }
            i = end;
        }
        res.push_str(&out[i..]);
        out = res;
    }
    (out, n)
}

/// The compose files and `.env` of the restored stack folder with the moved outside folders
/// written in.
fn rewrite_stack(dir: &str, moves: &[(String, String)], ctx: &TaskCtx) -> Result<(), String> {
    let d = FsPath::new(dir);
    let mut files = rynas_docker::stacks::stack_files(d);
    let env = d.join(rynas_docker::stacks::ENV_FILE);
    if std::fs::symlink_metadata(&env).is_ok_and(|m| m.is_file()) {
        files.push(env.display().to_string());
    }
    for f in files {
        let text = std::fs::read_to_string(&f).map_err(|e| format!("{f}: {e}"))?;
        let (new, n) = rewrite_paths(&text, moves);
        if n > 0 {
            // written in place: the file keeps its owner and mode
            std::fs::write(&f, new).map_err(|e| format!("{f}: {e}"))?;
            ctx.log(&format!("{f}: {n} folder paths changed to their new places"));
        }
    }
    Ok(())
}

/// Removes everything inside the folder `p` (not the folder itself, which keeps its owner
/// and mode); symlinks are removed, never followed.
fn empty_folder(p: &FsPath) -> std::io::Result<()> {
    for e in std::fs::read_dir(p)? {
        let e = e?;
        if e.file_type()?.is_dir() {
            std::fs::remove_dir_all(e.path())?;
        } else {
            std::fs::remove_file(e.path())?;
        }
    }
    Ok(())
}

/// `p` is `dir` or below it.
fn within(p: &str, dir: &str) -> bool {
    rynas_docker::stacks::is_below(p, dir)
}

/// The `docker-apps` account (owner of stack folders' group), when rynasd runs as root.
fn apps_owner() -> Option<(u32, u32)> {
    if !nix::unistd::geteuid().is_root() {
        return None;
    }
    nix::unistd::User::from_name(rynas_docker::APPS_USER)
        .ok()
        .flatten()
        .map(|u| (u.uid.as_raw(), u.gid.as_raw()))
}

/// Makes the stack folder `to`: a subvolume (on btrfs) below `<vol>/docker/stacks`, made
/// with the stacks folder when missing (a clean NAS).
fn make_stack_dir(env: &Env, to: &str, ctx: &TaskCtx) -> Result<(), String> {
    let runner = rynas_docker::SystemRunner;
    let fs = rynas_docker::stacks::StackFs {
        root: FsPath::new("/"),
        runner: &runner,
        subvolumes: env.subvolumes,
        owner: apps_owner(),
    };
    let log = |m: &str| ctx.log(m);
    let parent = FsPath::new(to).parent().ok_or("invalid stack folder")?.display().to_string();
    match parent.strip_suffix("/docker/stacks") {
        Some(vol) => fs.ensure_stacks_dir(&rynas_docker::Layout::new(vol), &log)?,
        None => std::fs::create_dir_all(&parent).map_err(|e| format!("{parent}: {e}"))?,
    }
    if !fs.make_subvolume(to, &log)? {
        return Err(format!("{to} exists"));
    }
    Ok(())
}

/// Restores the folder `from` of version `snap` onto the folder `dst` (which exists):
/// into a staging folder inside it (held by its descriptor, [`super::Staging`]: a container
/// or user that swaps it for a symlink or a folder of its own leads nowhere), then moved in
/// place.
async fn restore_folder(repo: &dyn Repo, snap: &str, from: &str, dst: &FsPath, n: usize, ctx: &TaskCtx) -> Result<(), String> {
    let root = dst.parent().map(FsPath::to_path_buf).ok_or("invalid folder")?;
    let staging = super::Staging::new(&root, dst, n).map_err(|e| format!("{}: staging folder: {e}", dst.display()))?;
    let res = match repo.restore(snap, from, &staging.path).await {
        Ok(()) => {
            let (src, dst2) = (staging.path.join(from.trim_start_matches('/')), dst.to_path_buf());
            tokio::task::spawn_blocking(move || {
                let mut m = super::Moved::default();
                let r = super::merge_staged(&staging, &src, &root, &dst2, &mut m).map(|_| m);
                // emptied through its descriptor, off the runtime's threads
                drop(staging);
                r
            })
            .await
            .map_err(|e| e.to_string())
            .and_then(|r| r.map_err(|e| format!("{}: moving the restored files in place: {e}", dst.display())))
        }
        Err(e) => {
            let _ = tokio::task::spawn_blocking(move || drop(staging)).await;
            Err(e)
        }
    };
    let m = res?;
    for w in &m.skipped {
        ctx.log(&format!("warning: {w}"));
    }
    ctx.log(&format!("{from} → {}: {} files", dst.display(), m.files));
    Ok(())
}

/// Puts the SQLite database file of preset `d` back on the host (the container path through
/// the service's binds): copied next to it, then renamed over it; its WAL files go. The copy
/// is a new file (a leftover or a link planted at its name is removed, never followed), and
/// it is removed again when anything fails.
fn restore_sqlite(file: &FsPath, d: &DbDump, binds: &[(String, String)], allowed: &[String]) -> Result<String, String> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    let host = rynas_backup::dumps::host_path(&d.path, binds)
        .ok_or_else(|| format!("{}: no folder of service {} holds it", d.path, d.service))?;
    if !allowed.iter().any(|a| within(&host, a)) {
        return Err(format!("{host} is not inside a folder this restore wrote"));
    }
    let tmp = format!("{host}.rynas-restore");
    let _ = std::fs::remove_file(&tmp);
    let put = || -> Result<(), String> {
        let mut src = std::fs::File::open(file).map_err(|e| format!("{}: {e}", file.display()))?;
        let mut out = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&tmp).map_err(|e| format!("{tmp}: {e}"))?;
        std::io::copy(&mut src, &mut out).map_err(|e| format!("{tmp}: {e}"))?;
        // the database's owner and mode, else the dump's mode
        match std::fs::metadata(&host) {
            Ok(m) => {
                let _ = std::os::unix::fs::fchown(&out, Some(m.uid()), Some(m.gid()));
                let _ = out.set_permissions(m.permissions());
            }
            Err(_) => {
                if let Ok(m) = src.metadata() {
                    let _ = out.set_permissions(m.permissions());
                }
            }
        }
        out.sync_all().map_err(|e| format!("{tmp}: {e}"))?;
        drop(out);
        std::fs::rename(&tmp, &host).map_err(|e| format!("{host}: {e}"))
    };
    if let Err(e) = put() {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    for x in ["-wal", "-shm", "-journal"] {
        let _ = std::fs::remove_file(format!("{host}{x}"));
    }
    Ok(host)
}

/// A dump file name of the manifest: below `dumps/`, plain.
fn dump_file_ok(f: &str) -> bool {
    f.starts_with("dumps/") && !f.split('/').any(|c| c.is_empty() || c == "." || c == "..") && !f.chars().any(char::is_control)
}

/// The preset a dump record was made with (by service and engine; SQLite also by file name).
fn preset_of<'a>(m: &'a AppManifest, rec: &DumpRecord) -> Option<&'a DbDump> {
    m.backup.dumps.iter().find(|d| {
        d.service == rec.service
            && d.engine == rec.engine
            && (d.engine != DbEngine::Sqlite || rec.file.rsplit('/').next() == d.path.rsplit('/').next())
    })
}

// ------------------------------------------------------------------ plan

/// What a restore of version `mentry` (manifest `m`) would do on this NAS, with its
/// problems. Reads the NAS and the engine, changes nothing.
async fn plan_with(
    env: &Env,
    list: &[SnapshotEntry],
    mentry: &SnapshotEntry,
    m: &AppManifest,
    req: &AppRestoreRequest,
    cancel: &CancellationToken,
) -> AppRestorePlan {
    use AppRestoreProblemKind as K;
    let name = req.rename.clone().unwrap_or_else(|| m.stack.clone());
    let mut problems: Vec<AppRestoreProblem> = Vec::new();
    let mut push = |kind, detail: String| problems.push(AppRestoreProblem { kind, detail });
    if m.format > APP_FORMAT {
        push(K::NewerFormat, format!("manifest format {} (this rynas reads up to {APP_FORMAT})", m.format));
    }
    let new_vol = req.volume.as_deref().map(|l| env.volume_dir(l));
    if let (Some(l), Some(v)) = (&req.volume, &new_vol)
        && !env.mounted(v)
    {
        push(K::VolumeMissing, format!("volume {l} is not mounted on this NAS"));
    }
    let docker_ready = docker_ready(cancel).await;
    if !docker_ready {
        push(K::DockerMissing, "Docker is not installed or its engine does not answer".into());
    }
    let data_root = match docker_ready {
        true => docker_root(cancel).await,
        false => None,
    }
    .unwrap_or_else(|| "/var/lib/docker".into());
    let run = run_of(list, mentry);
    let (mut missing_vols, mut folders, mut stack_dir) = (BTreeSet::new(), Vec::new(), None);
    for f in &m.folders {
        let (to, role, exists) = match &f.role {
            AppFolderRole::Volume { name: v } => {
                let decl = match name == m.stack {
                    true => None,
                    false => volume_decl(m, v, cancel).await,
                };
                let nv = match renamed_volume(v, &m.stack, &name, decl.as_ref()) {
                    Ok((nv, _)) => nv,
                    Err(e) => {
                        push(K::VolumeShared, e);
                        continue;
                    }
                };
                if !volume_name_ok(&nv) {
                    push(K::FolderMissing, format!("volume {v:?}: not a volume name rynas restores"));
                    continue;
                }
                let (p, ex) = if docker_ready {
                    volume_data(env, &nv, &data_root, cancel).await
                } else {
                    (format!("{data_root}/volumes/{nv}/_data"), false)
                };
                // never a volume another stack (or a container of none) has
                if ex {
                    let others = volume_others(&nv, &name, cancel).await;
                    if !others.is_empty() {
                        push(K::VolumeShared, format!("volume {nv} is used by {}: left alone", others.join(", ")));
                    }
                }
                (p, AppFolderRole::Volume { name: nv }, ex)
            }
            role => {
                let to = match place_of(env, &f.path, &m.stack, &name, new_vol.as_deref()) {
                    Ok(t) => t,
                    Err(PlaceError::Missing(v)) => {
                        missing_vols.insert(v);
                        f.path.clone()
                    }
                    Err(PlaceError::Outside(e)) => {
                        push(K::VolumeMissing, e);
                        f.path.clone()
                    }
                };
                let ex = std::fs::symlink_metadata(&to).is_ok();
                (to, role.clone(), ex)
            }
        };
        if matches!(f.role, AppFolderRole::Stack) {
            stack_dir = Some(to.clone());
        }
        let snapshot = run.get(f.path.as_str()).map(|e| e.id.clone());
        let absent = snapshot.is_none() && m.absent.contains(&f.path);
        if absent {
            push(K::FolderAbsent, format!("{}: missing at backup time, not backed up", f.path));
        } else if snapshot.is_none() {
            push(K::FolderMissing, format!("{}: its version of this run was removed", f.path));
        }
        folders.push(AppRestoreFolder {
            from: f.path.clone(),
            to,
            role,
            snapshot,
            exists,
            absent,
        });
    }
    for v in missing_vols {
        push(K::VolumeMissing, format!("{v} is not on this NAS: choose a volume"));
    }
    if stack_dir.is_none() {
        push(K::FolderMissing, "the manifest has no stack folder".into());
    }
    let containers = if docker_ready { project_containers(&name, None, cancel).await } else { Vec::new() };
    let exists = folders.iter().any(|f| matches!(f.role, AppFolderRole::Stack) && f.exists) || !containers.is_empty();
    let in_the_way: Vec<&str> = folders.iter().filter(|f| f.exists).map(|f| f.to.as_str()).collect();
    if !req.replace && (exists || !in_the_way.is_empty()) {
        let what = if exists { format!("stack {name} exists") } else { "folders are in the way".to_string() };
        push(K::Exists, format!("{what}: {}", in_the_way.join(", ")));
    }
    if req.database == DbRestore::Dumps && m.dumps.is_empty() {
        push(K::NoDumps, "this version has no database dumps".into());
    }
    // the folders' sizes against the free space where they go (the dumps on the stack's)
    let mut need: BTreeMap<u64, (u64, u64, String)> = BTreeMap::new();
    let sized = folders
        .iter()
        .filter_map(|f| Some((f.to.as_str(), run.get(f.from.as_str())?.bytes?)))
        .chain(stack_dir.as_deref().zip(mentry.bytes.filter(|_| req.database == DbRestore::Dumps)));
    for (to, b) in sized {
        if let Some((fsid, avail)) = fs_free(FsPath::new(to)) {
            let e = need.entry(fsid).or_insert((0, avail, to.to_string()));
            e.0 = e.0.saturating_add(b);
        }
    }
    for (b, avail, to) in need.into_values().filter(|(b, avail, _)| b > avail) {
        push(K::Space, format!("{} needed where {to} goes, {} free", super::bytes(b), super::bytes(avail)));
    }
    AppRestorePlan {
        stack: name,
        stack_dir: stack_dir.unwrap_or_default(),
        folders,
        dumps: m.dumps.clone(),
        exists,
        docker_ready,
        problems,
    }
}

/// Why the restore of `plan` cannot start (the first blocking problem as an API error).
fn refusal(plan: &AppRestorePlan) -> Option<Error> {
    use AppRestoreProblemKind as K;
    let first = |k: K| plan.problems.iter().find(|p| p.kind == k);
    let stack_gone = !plan.folders.iter().any(|f| matches!(f.role, AppFolderRole::Stack) && f.snapshot.is_some());
    if let Some(p) = first(K::NewerFormat).or(first(K::NoDumps)) {
        return Some(conflict(error_codes::BACKUP_APP_INCOMPLETE, p.detail.clone()));
    }
    if stack_gone {
        return Some(conflict(
            error_codes::BACKUP_APP_INCOMPLETE,
            "the stack folder of this version is gone: nothing to start the app from",
        ));
    }
    if let Some(p) = first(K::VolumeShared) {
        return Some(conflict(error_codes::CONFLICT, p.detail.clone()));
    }
    if let Some(p) = first(K::Exists) {
        return Some(conflict(error_codes::BACKUP_APP_EXISTS, p.detail.clone()));
    }
    if let Some(p) = first(K::VolumeMissing) {
        return Some(invalid(p.detail.clone()).field("volume"));
    }
    if let Some(p) = first(K::DockerMissing) {
        return Some(Error::new(StatusCode::CONFLICT, error_codes::DOCKER_UNAVAILABLE, p.detail.clone()));
    }
    first(K::Space).map(|p| conflict(error_codes::CONFLICT, p.detail.clone()))
}

// ------------------------------------------------------------------ restore

/// What a restore changed, to put the app back when it does not finish.
#[derive(Default)]
struct Undo {
    ms: u64,
    /// The stack was taken down, or began to be.
    down: bool,
    /// Its services that ran then.
    ran: Vec<String>,
    /// The folders kept aside, in order: the place, and where the old folder is.
    aside: Vec<(String, String)>,
    /// Containers of the restored copy were started.
    started: bool,
    /// The folders and the databases are whole: the restored app stays, whatever fails next.
    whole: bool,
}

/// The restore of `plan` (no blocking problem left, checked by the caller); an app it
/// replaces is put back when the restore does not get to whole data, also when cancelled.
#[allow(clippy::too_many_arguments)]
async fn restore_with(
    env: &Env,
    repo: &dyn Repo,
    job: &str,
    mentry: &SnapshotEntry,
    m: &AppManifest,
    plan: &AppRestorePlan,
    req: &AppRestoreRequest,
    ctx: &TaskCtx,
) -> Result<(), String> {
    let mut undo = Undo { ms: rynas_tasks::now_ms(), ..Default::default() };
    let r = Box::pin(restore_steps(env, repo, job, mentry, m, plan, req, ctx, &mut undo)).await;
    let Err(e) = r else { return Ok(()) };
    let back = ctx.recovery();
    if !undo.whole {
        return match put_back(plan, &undo, &back).await {
            Ok(()) => Err(e),
            Err(why) => Err(format!("{e}; the app was not put back as it was: {why}")),
        };
    }
    // cancelled between the last data and the end: the containers as asked, not halfway
    if ctx.is_cancelled() {
        let action = match req.start {
            true if !undo.ran.is_empty() => Some(ComposeAction::Up),
            false if undo.started => Some(ComposeAction::Stop),
            _ => None,
        };
        if let Some(a) = action
            && let Err(w) = run_compose(&back, &plan.stack, &plan.stack_dir, a, &[]).await
        {
            ctx.log(&format!("warning: {w}"));
        }
    }
    Err(e)
}

/// `compose down` of the stack in `dir` (never its volumes), by its name alone without a
/// compose file.
fn compose_down(name: &str, dir: &str) -> Cmd {
    compose(name, dir, ComposeAction::Down, &[]).unwrap_or_else(|_| {
        docker().args(["compose", "-p", name, "down"]).timeout(ComposeAction::Down.timeout())
    })
}

/// The app as it was before a restore that did not finish: the restored copy's containers
/// taken down, the old folders back in place, the services that ran started, the partial
/// copies removed. `ctx`: a context nobody cancels ([`TaskCtx::recovery`]). An error says
/// where the old folders are.
async fn put_back(plan: &AppRestorePlan, undo: &Undo, ctx: &TaskCtx) -> Result<(), String> {
    let (name, dir) = (plan.stack.as_str(), plan.stack_dir.as_str());
    if undo.started {
        // a half-loaded database must not go on running, nor hold the folders
        ctx.log("the restore did not finish: stopping what it started");
        run_logged(ctx, &compose_down(name, dir)).await.map_err(|e| {
            let old: Vec<&str> = undo.aside.iter().map(|(_, old)| old.as_str()).collect();
            format!("{e}; the old folders are {}", old.join(", "))
        })?;
    }
    if undo.down || !undo.aside.is_empty() {
        ctx.log("the restore did not finish: putting the app back as it was");
    }
    let (partial, failed) = swap_back(&undo.aside, undo.ms);
    for (to, _) in &undo.aside {
        if !failed.iter().any(|f| f.starts_with(&format!("{to}: "))) {
            ctx.log(&format!("{to} put back"));
        }
    }
    if !failed.is_empty() {
        return Err(failed.join("; "));
    }
    let started = match undo.ran.is_empty() {
        true => Ok(()),
        false => run_compose(ctx, name, dir, ComposeAction::Up, &undo.ran).await,
    };
    for p in partial {
        let p2 = p.clone();
        // a symlink is removed, never followed
        let r = tokio::task::spawn_blocking(move || std::fs::remove_dir_all(p2)).await;
        if let Some(e) = r.map_or_else(|e| Some(e.to_string()), |r| r.err().map(|e| e.to_string())) {
            ctx.log(&format!("warning: {p}: the partial copy was not removed: {e}"));
        }
    }
    let new: Vec<&str> = plan.folders.iter().filter(|f| !f.exists).map(|f| f.to.as_str()).collect();
    for to in new.into_iter().filter(|to| std::fs::symlink_metadata(to).is_ok()) {
        ctx.log(&format!("{to}: made by this restore and incomplete, left there"));
    }
    started.map_err(|e| format!("its folders are back, but it did not start: {e}"))
}

/// The folders kept aside (`(place, old folder)`) back in their places, the last one first;
/// what the restore wrote there becomes `<place>.failed-restore-<ms>`. Answers those partial
/// copies, and `<place>: <why>` for each folder that is not back.
fn swap_back(aside: &[(String, String)], ms: u64) -> (Vec<String>, Vec<String>) {
    let (mut partial, mut failed) = (Vec::new(), Vec::new());
    for (to, old) in aside.iter().rev() {
        let copy = format!("{to}.failed-restore-{ms}");
        let cleared = match std::fs::rename(to, &copy) {
            Ok(()) => {
                partial.push(copy);
                Ok(())
            }
            // nothing was written there yet
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e),
        };
        if let Err(e) = cleared.and_then(|()| std::fs::rename(old, to)) {
            failed.push(format!("{to}: {e}, the old folder is {old}"));
        }
    }
    (partial, failed)
}

/// The steps of [`restore_with`]; `undo` follows what they change.
#[allow(clippy::too_many_arguments)]
async fn restore_steps(
    env: &Env,
    repo: &dyn Repo,
    job: &str,
    mentry: &SnapshotEntry,
    m: &AppManifest,
    plan: &AppRestorePlan,
    req: &AppRestoreRequest,
    ctx: &TaskCtx,
    undo: &mut Undo,
) -> Result<(), String> {
    let cancel = ctx.token();
    let name = plan.stack.clone();
    let stack_dir = plan.stack_dir.clone();
    ctx.log(&format!(
        "restoring app {} as {name} from the version {} ({})",
        m.stack,
        super::short(&mentry.id),
        m.run_tag
    ));
    // 1. what is in the way: the stack taken down, its folders kept aside
    if plan.exists {
        let ran: BTreeSet<String> = stack_states(&name, cancel)
            .await
            .into_iter()
            .filter(|(svc, state, _)| !svc.is_empty() && matches!(state.as_str(), "running" | "restarting"))
            .map(|(svc, _, _)| svc)
            .collect();
        undo.ran = ran.into_iter().collect();
        undo.down = true;
        run_logged(ctx, &compose_down(&name, &stack_dir)).await?;
    }
    for f in plan.folders.iter().filter(|f| f.exists) {
        let aside = format!("{}.before-restore-{}", f.to, undo.ms);
        std::fs::rename(&f.to, &aside).map_err(|e| format!("{}: not kept aside: {e}", f.to))?;
        undo.aside.push((f.to.clone(), aside.clone()));
        ctx.log(&format!("{} kept as {aside}", f.to));
        if matches!(f.role, AppFolderRole::Volume { .. }) {
            // the volume stays: a fresh folder with the old one's owner and mode
            use std::os::unix::fs::MetadataExt;
            std::fs::create_dir(&f.to).map_err(|e| format!("{}: {e}", f.to))?;
            if let Ok(md) = std::fs::metadata(&aside) {
                let _ = std::os::unix::fs::chown(&f.to, Some(md.uid()), Some(md.gid()));
                let _ = std::fs::set_permissions(&f.to, md.permissions());
            }
        }
    }
    // 2. the folders
    make_stack_dir(env, &stack_dir, ctx)?;
    let mut written: Vec<String> = Vec::new();
    let mut volume_dirs: HashMap<String, String> = HashMap::new();
    for (n, f) in plan.folders.iter().enumerate() {
        let dst = match &f.role {
            AppFolderRole::Stack => f.to.clone(),
            AppFolderRole::Outside { .. } => {
                std::fs::create_dir_all(&f.to).map_err(|e| format!("{}: {e}", f.to))?;
                f.to.clone()
            }
            AppFolderRole::Volume { name: v } => {
                let d = if f.exists { f.to.clone() } else { create_volume(env, v, &name, cancel).await? };
                volume_dirs.insert(v.clone(), d.clone());
                d
            }
        };
        written.push(dst.clone());
        match &f.snapshot {
            Some(snap) => restore_folder(repo, snap, &f.from, FsPath::new(&dst), n, ctx).await?,
            None if f.absent => ctx.log(&format!("warning: {}: missing at backup time, left empty", f.from)),
            None => ctx.log(&format!("warning: {}: its version was removed, left empty", f.from)),
        }
    }
    let moves: Vec<(String, String)> = plan
        .folders
        .iter()
        .filter(|f| matches!(f.role, AppFolderRole::Outside { .. }) && f.from != f.to)
        .map(|f| (f.from.clone(), f.to.clone()))
        .collect();
    if !moves.is_empty() {
        rewrite_stack(&stack_dir, &moves, ctx)?;
    }
    let renames = volume_renames(m, plan, cancel).await;
    if !renames.is_empty() {
        write_volume_names(&stack_dir, &renames, ctx)?;
    }
    // 3. the database dumps instead of the database files
    let config = run_logged(ctx, &compose(&name, &stack_dir, ComposeAction::Config, &[])?).await?;
    let mounts = mounts_of(&config.stdout)?;
    // under another name nothing of the stack may still mount one of the original's volumes
    let renamed = plan.folders.iter().filter_map(|f| match (&f.role, m.folders.iter().find(|o| o.path == f.from)) {
        (AppFolderRole::Volume { name: nv }, Some(AppFolder { role: AppFolderRole::Volume { name: old }, .. })) if old != nv => {
            Some(old.as_str())
        }
        _ => None,
    });
    for old in renamed {
        if let Some((svc, _)) = mounts.iter().find(|(_, mt)| mt.volumes.iter().any(|(v, _)| v == old)) {
            return Err(format!(
                "service {svc} of the restored compose file still mounts the original's volume {old}: not started"
            ));
        }
    }
    let mut servers: Vec<(String, &DbDump)> = Vec::new();
    let mut loads: Vec<(&DumpRecord, &DbDump)> = Vec::new();
    // the dumps' staging folder, emptied when dropped, whatever happens
    let mut _staged: Option<super::Staging> = None;
    let mut dumps_base = PathBuf::new();
    if req.database == DbRestore::Dumps {
        for rec in m.dumps.iter().filter(|r| r.globals).chain(m.dumps.iter().filter(|r| !r.globals)) {
            let d = preset_of(m, rec).ok_or_else(|| format!("dump {}: no preset of service {}", rec.file, rec.service))?;
            if !dump_file_ok(&rec.file) {
                return Err(format!("dump {:?}: not a dump file of the manifest", rec.file));
            }
            if d.engine != DbEngine::Sqlite && !servers.iter().any(|(s, _)| *s == d.service) {
                servers.push((d.service.clone(), d));
            }
            loads.push((rec, d));
        }
        // the database folders start empty: the image makes a new database, the dumps fill it
        for (svc, _) in &servers {
            let mt = mounts.get(svc).cloned().unwrap_or_default();
            for dir in data_folders(&mt, &volume_dirs) {
                if written.iter().any(|w| within(&dir, w)) && FsPath::new(&dir).is_dir() {
                    empty_folder(FsPath::new(&dir)).map_err(|e| format!("{dir}: not emptied: {e}"))?;
                    ctx.log(&format!("{dir}: emptied for the dumps of {svc}"));
                } else {
                    ctx.log(&format!("warning: {dir} of {svc} is not a folder of this restore: left as it is"));
                }
            }
        }
        let sd = FsPath::new(&stack_dir);
        let staging = super::Staging::new(sd.parent().ok_or("invalid stack folder")?, sd, plan.folders.len())
            .map_err(|e| format!("{stack_dir}: staging folder: {e}"))?;
        let from = app_path(&m.stack);
        repo.restore(&mentry.id, &from, &staging.path).await?;
        // the dumps read through the staging folder's descriptor: a symlink put in its place
        // (to a secret of the system) is never read into a database
        dumps_base = staging.fd_path().join(from.trim_start_matches('/'));
        _staged = Some(staging);
        for (rec, d) in loads.iter().filter(|(_, d)| d.engine == DbEngine::Sqlite) {
            let binds = mounts.get(&d.service).map(|m| m.binds.clone()).unwrap_or_default();
            let host = restore_sqlite(&dumps_base.join(&rec.file), d, &binds, &written)?;
            ctx.log(&format!("{host}: SQLite database put back from {}", rec.file));
        }
    }
    // 4. the images, the database services alone with their dumps, then the stack
    for (svc, img) in &m.images {
        if let Err(e) = ensure_image(img, ctx).await {
            ctx.log(&format!("warning: image of {svc}: {e}"));
        }
    }
    let svcs: Vec<String> = servers.iter().map(|(s, _)| s.clone()).collect();
    if !servers.is_empty() {
        undo.started = true;
        run_logged(ctx, &compose(&name, &stack_dir, ComposeAction::Up, &svcs)?).await?;
        let mut ids: HashMap<String, String> = HashMap::new();
        for (svc, d) in &servers {
            ids.insert(svc.clone(), wait_ready(&name, d, ctx).await?);
        }
        for (rec, d) in loads.iter().filter(|(_, d)| d.engine != DbEngine::Sqlite) {
            let id = ids.get(&d.service).ok_or("no database container")?;
            let argv = rynas_backup::dumps::restore_argv(d, rec);
            ctx.log(&format!("loading {} into {}", rec.file, d.service));
            let o = exec_in(id, &argv, Some(&dumps_base.join(&rec.file)), LOAD_TIMEOUT, cancel).await?;
            for l in o.stderr.lines().filter(|l| !l.trim().is_empty()).take(20) {
                ctx.log(&format!("  {}", rynas_backup::dumps::redact(l)));
            }
            // the roles: one that exists already (the image's own) is an error line, not a failure
            if !o.success() && !rec.globals {
                return Err(format!(
                    "{}: loading failed (exit code {}): {}",
                    rec.file,
                    o.code.map_or_else(|| "?".into(), |c| c.to_string()),
                    rynas_docker::stacks::compose_error(&o.stderr)
                ));
            }
        }
    }
    undo.whole = true;
    if !req.start && !svcs.is_empty() {
        run_logged(ctx, &compose(&name, &stack_dir, ComposeAction::Stop, &svcs)?).await?;
    }
    if req.start {
        run_logged(ctx, &compose(&name, &stack_dir, ComposeAction::Up, &[])?).await?;
        for b in wait_started(&name, ctx).await {
            ctx.log(&format!("warning: not running as it should yet: {b}"));
        }
        let mut app = m.backup.clone();
        app.stack = name.clone();
        let mut warnings = Vec::new();
        let hooks = super::hooks::run_hooks(HookPoint::AfterRestore, &app, job, Some(true), ctx, &mut warnings).await;
        for w in &warnings {
            ctx.log(&format!("warning: {w}"));
        }
        hooks?;
    }
    ctx.log(&format!("app {name} restored in {stack_dir}"));
    Ok(())
}

// ------------------------------------------------------------------ routes

fn gateway(e: String) -> Error {
    super::worker_error(e)
}

/// A version id of an app (never `latest`: it would be the newest version of any folder).
fn check_version(id: &str) -> Res<()> {
    if (8..=64).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_hexdigit()) {
        Ok(())
    } else {
        Err(invalid("an app version is named by its id").field("snapshot"))
    }
}

fn check_stack(stack: &str) -> Res<()> {
    rynas_docker::stacks::check_name(stack).map_err(|_| invalid(format!("invalid stack name {stack:?}")))
}

fn check_request(stack: &str, req: &AppRestoreRequest) -> Res<()> {
    check_stack(stack)?;
    check_version(&req.snapshot)?;
    if let Some(r) = &req.rename {
        rynas_docker::stacks::check_name(r).map_err(|_| invalid(format!("invalid stack name {r:?}")).field("rename"))?;
    }
    if let Some(v) = &req.volume
        && !(v == rynas_api_types::storage::SYSTEM_VOLUME || rynas_api_types::validate::volume_label(v))
    {
        return Err(invalid(format!("invalid volume {v:?}")).field("volume"));
    }
    Ok(())
}

/// The manifest of the request's version, the versions of the job, and the manifest's own.
async fn resolve(repo: &dyn Repo, stack: &str, snapshot: &str) -> Res<(AppManifest, Vec<SnapshotEntry>, SnapshotEntry)> {
    let list = repo.snapshots().await.map_err(gateway)?;
    let mentry = list
        .iter()
        .find(|e| e.id.starts_with(snapshot) && stack_of(e) == Some(stack))
        .cloned()
        .ok_or_else(|| crate::protection::not_found(format!("app version {snapshot} of {stack}")))?;
    let m = read_manifest(repo, &mentry.id, stack)
        .await
        .map_err(|e| conflict(error_codes::BACKUP_APP_INCOMPLETE, e))?;
    Ok((m, list, mentry))
}

/// `GET /v1/backup/restic/jobs/{name}/apps`: the app versions of the job, newest first,
/// each with whether every folder's version of its run is still there.
pub(super) async fn versions(State(st): State<RsState>, h: HeaderMap, Path(name): Path<String>) -> Res<Json<Vec<AppVersion>>> {
    let s = svc(&st)?;
    user(&h)?;
    check_name(&name)?;
    let repo = ReadRepo::new(&s, &name).await?;
    let list = repo.snapshots().await.map_err(gateway)?;
    Ok(Json(versions_with(&repo, &list).await))
}

#[derive(Deserialize)]
pub(super) struct ManifestQuery {
    pub snapshot: String,
}

/// `GET /v1/backup/restic/jobs/{name}/apps/{stack}/manifest?snapshot=`: the manifest of
/// an app version (worker `Dump` of `/rynas-apps/<stack>/app.json`, at most 1 MiB).
pub(super) async fn manifest(
    State(st): State<RsState>,
    h: HeaderMap,
    Path((name, stack)): Path<(String, String)>,
    Query(q): Query<ManifestQuery>,
) -> Res<Json<AppManifest>> {
    let s = svc(&st)?;
    user(&h)?;
    check_name(&name)?;
    check_stack(&stack)?;
    check_version(&q.snapshot)?;
    let repo = ReadRepo::new(&s, &name).await?;
    // one of the job's versions of this app, else 404 (never the engine's words)
    let list = repo.snapshots().await.map_err(gateway)?;
    let entry = list
        .iter()
        .find(|e| e.id.starts_with(&q.snapshot) && stack_of(e) == Some(stack.as_str()))
        .ok_or_else(|| crate::protection::not_found(format!("app version {} of {stack}", q.snapshot)))?;
    read_manifest(&repo, &entry.id, &stack).await.map(Json).map_err(gateway)
}

/// `POST /v1/backup/restic/jobs/{name}/apps/{stack}/plan` (`AppRestoreRequest`): what the
/// restore would do, with its problems; no side effects.
pub(super) async fn plan(
    State(st): State<RsState>,
    h: HeaderMap,
    Path((name, stack)): Path<(String, String)>,
    body: Result<Json<AppRestoreRequest>, JsonRejection>,
) -> Res<Json<AppRestorePlan>> {
    let s = svc(&st)?;
    user(&h)?;
    check_name(&name)?;
    let req = json_body(body)?;
    check_request(&stack, &req)?;
    let repo = ReadRepo::new(&s, &name).await?;
    let (m, list, mentry) = resolve(&repo, &stack, &req.snapshot).await?;
    let env = Env::system(s.dry);
    Ok(Json(plan_with(&env, &list, &mentry, &m, &req, &CancellationToken::new()).await))
}

/// `POST /v1/backup/restic/jobs/{name}/apps/{stack}/restore` (`AppRestoreRequest`): 202
/// `TaskStarted` (task `backup.app_restore`); 409 `backup_app_exists` (the stack exists,
/// no `replace`), 409 `backup_app_incomplete` (no manifest, newer format, no dumps for
/// `database: dumps`, the stack folder's version gone), 409 `conflict` (a named volume is not
/// the stack's own: external under another name, or used by another stack). Audited.
pub(super) async fn restore(
    State(st): State<RsState>,
    h: HeaderMap,
    Path((name, stack)): Path<(String, String)>,
    body: Result<Json<AppRestoreRequest>, JsonRejection>,
) -> Res<Response> {
    let (s, owner) = (svc(&st)?, user(&h)?);
    check_name(&name)?;
    let req = json_body(body)?;
    check_request(&stack, &req)?;
    let repo = ReadRepo::new(&s, &name).await?;
    let (m, list, mentry) = resolve(&repo, &stack, &req.snapshot).await?;
    let env = Env::system(s.dry);
    let first = plan_with(&env, &list, &mentry, &m, &req, &CancellationToken::new()).await;
    if let Some(e) = refusal(&first) {
        return Err(e);
    }
    let (job, sec) = {
        let (s2, n) = (s.clone(), name.clone());
        blocking(&s.prot, move |_| super::applied_job(&s2, &n)).await?
    };
    let s2 = s.clone();
    let id = super::spawn_locked(&s, "backup.app_restore", &owner, &job.clone(), move |ctx| async move {
        let spec = rynas_backup::repo_spec(&job.destination, &sec, job.bandwidth_kib);
        let scope = super::scope_of(&s2, &job.name).await;
        let repo = TaskRepo {
            s: s2.clone(),
            job: job.clone(),
            spec,
            scope,
            ctx: ctx.clone(),
        };
        // planned again under the lock: the task may have waited, the NAS may have changed
        let list = repo.snapshots().await?;
        let mentry = list
            .iter()
            .find(|e| e.id == mentry.id)
            .cloned()
            .ok_or("the app version was removed meanwhile")?;
        let env = Env::system(s2.dry);
        let plan = plan_with(&env, &list, &mentry, &m, &req, ctx.token()).await;
        if let Some(e) = refusal(&plan) {
            return Err(e.2);
        }
        for p in &plan.problems {
            ctx.log(&format!("note: {}", p.detail));
        }
        restore_with(&env, &repo, &job.name, &mentry, &m, &plan, &req, &ctx).await
    })?;
    super::audit(&owner, &format!("restore of app {stack} from {name} started"));
    Ok(super::started(id))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rynas_api_types::backup::{AppBackup, AppMode, AppMount, WorkerRequest, WorkerSource, run_tag};

    /// A version list and the files of its manifests, without a worker.
    struct FakeRepo {
        list: Vec<SnapshotEntry>,
        files: HashMap<(String, String), Vec<u8>>,
        scratch: PathBuf,
    }

    impl Repo for FakeRepo {
        fn snapshots(&self) -> BoxFuture<'_, Result<Vec<SnapshotEntry>, String>> {
            Box::pin(async move { Ok(self.list.clone()) })
        }

        fn dump<'a>(&'a self, snapshot: &'a str, path: &'a str, out: &'a FsPath, _: u64) -> BoxFuture<'a, Result<(), String>> {
            Box::pin(async move {
                let b = self.files.get(&(snapshot.to_string(), path.to_string())).ok_or("no such file")?;
                std::fs::write(out, b).map_err(|e| e.to_string())
            })
        }

        fn restore<'a>(&'a self, _: &'a str, _: &'a str, _: &'a FsPath) -> BoxFuture<'a, Result<(), String>> {
            Box::pin(async { Err("not in these tests".to_string()) })
        }

        fn scratch(&self) -> PathBuf {
            self.scratch.clone()
        }
    }

    fn entry(id: u64, path: &str, tags: &[&str], host: &str, time_ms: u64) -> SnapshotEntry {
        SnapshotEntry {
            id: format!("{id:064x}"),
            time_ms,
            hostname: host.into(),
            paths: vec![path.into()],
            tags: tags.iter().map(|t| t.to_string()).collect(),
            bytes: Some(1000),
            ..Default::default()
        }
    }

    #[test]
    fn a_sqlite_restore_leaves_no_temporary_file() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().to_str().unwrap().to_string();
        let app = format!("{root}/app");
        std::fs::create_dir_all(&app).unwrap();
        let dump = d.path().join("dump.db");
        std::fs::write(&dump, b"new").unwrap();
        let preset = DbDump { engine: DbEngine::Sqlite, service: "web".into(), databases: vec![], user: String::new(), password_env: String::new(), path: "/data/app.db".into() };
        let binds = [(app.clone(), "/data".to_string())];
        let allowed = [app.clone()];
        let host = format!("{app}/app.db");
        let tmp = format!("{host}.rynas-restore");
        // put in place over the old file, its WAL gone; a leftover link at the temporary name
        // is removed, not written through
        std::fs::write(&host, b"old").unwrap();
        std::fs::write(format!("{host}-wal"), b"w").unwrap();
        let target = d.path().join("elsewhere");
        std::fs::write(&target, b"keep").unwrap();
        std::os::unix::fs::symlink(&target, &tmp).unwrap();
        assert_eq!(restore_sqlite(&dump, &preset, &binds, &allowed).unwrap(), host);
        assert_eq!(std::fs::read(&host).unwrap(), b"new");
        assert_eq!(std::fs::read(&target).unwrap(), b"keep");
        assert!(!FsPath::new(&format!("{host}-wal")).exists());
        assert!(std::fs::symlink_metadata(&tmp).is_err());
        // the rename fails (a folder holds the name): the copy does not stay behind
        std::fs::remove_file(&host).unwrap();
        std::fs::create_dir_all(format!("{host}/x")).unwrap();
        assert!(restore_sqlite(&dump, &preset, &binds, &allowed).is_err());
        assert!(std::fs::symlink_metadata(&tmp).is_err());
        // the dump cannot be read: nothing behind either
        assert!(restore_sqlite(&d.path().join("missing.db"), &preset, &binds, &allowed).is_err());
        assert!(std::fs::symlink_metadata(&tmp).is_err());
        // outside the folders this restore wrote: refused
        assert!(restore_sqlite(&dump, &preset, &binds, &[format!("{root}/other")]).is_err());
    }

    #[test]
    fn an_unfinished_restore_gives_the_old_folders_back() {
        let d = tempfile::tempdir().unwrap();
        let at = |n: &str| d.path().join(n).display().to_string();
        let write = |dir: &str, body: &str| {
            std::fs::create_dir_all(at(dir)).unwrap();
            std::fs::write(format!("{}/f", at(dir)), body).unwrap();
        };
        // `app` was partly restored, `data` only moved aside, `vol` cannot come back
        write("app.before-restore-7", "old app");
        write("app", "half");
        write("data.before-restore-7", "old data");
        write("vol", "half");
        let aside: Vec<(String, String)> =
            ["app", "data", "vol"].iter().map(|n| (at(n), at(&format!("{n}.before-restore-7")))).collect();
        let (partial, failed) = swap_back(&aside, 7);
        let read = |n: &str| std::fs::read_to_string(format!("{}/f", at(n))).unwrap();
        assert_eq!((read("app").as_str(), read("data").as_str()), ("old app", "old data"));
        assert!(!FsPath::new(&at("app.before-restore-7")).exists());
        // the partial copies are apart, to remove
        assert_eq!(partial, [at("vol.failed-restore-7"), at("app.failed-restore-7")]);
        assert_eq!(read("app.failed-restore-7"), "half");
        // what did not come back is named, with where the old folder is
        assert_eq!(failed.len(), 1);
        assert!(failed[0].starts_with(&format!("{}: ", at("vol"))) && failed[0].contains("vol.before-restore-7"), "{failed:?}");
        // nothing was moved: nothing to do
        assert_eq!(swap_back(&[], 7), (vec![], vec![]));
    }

    /// The manifest of stack `app` on `<root>/vol1`: its folder, an outside folder and a
    /// named volume, with a PostgreSQL dump.
    fn manifest(root: &str, run: &str) -> AppManifest {
        let preset = DbDump {
            engine: DbEngine::Postgres,
            service: "db".into(),
            databases: vec!["appdb".into()],
            user: "app".into(),
            password_env: "POSTGRES_PASSWORD".into(),
            path: String::new(),
        };
        AppManifest {
            format: APP_FORMAT,
            stack: "app".into(),
            created_ms: 1,
            hostname: "nas1".into(),
            rynas_version: "test".into(),
            run_tag: run.into(),
            stack_dir: format!("{root}/vol1/docker/stacks/app"),
            compose_file: "compose.yaml".into(),
            catalog: None,
            backup: AppBackup {
                mode: AppMode::DumpFirst,
                dumps: vec![preset],
                ..AppBackup::new("app")
            },
            folders: vec![
                AppFolder {
                    path: format!("{root}/vol1/docker/stacks/app"),
                    role: AppFolderRole::Stack,
                },
                AppFolder {
                    path: format!("{root}/vol1/appdata"),
                    role: AppFolderRole::Outside {
                        mounts: vec![AppMount {
                            service: "web".into(),
                            target: "/data".into(),
                            read_only: false,
                        }],
                    },
                },
                AppFolder {
                    path: "/var/lib/docker/volumes/app_dbdata/_data".into(),
                    role: AppFolderRole::Volume { name: "app_dbdata".into() },
                },
            ],
            skipped: Vec::new(),
            dumps: vec![DumpRecord {
                engine: DbEngine::Postgres,
                service: "db".into(),
                database: Some("appdb".into()),
                file: "dumps/db/appdb.pgdump".into(),
                bytes: 10,
                tool_version: String::new(),
                globals: false,
            }],
            images: BTreeMap::new(),
            start_order: vec!["db".into(), "web".into()],
            volumes: [("app_dbdata".to_string(), AppVolume { key: "dbdata".into(), external: false })].into(),
            absent: Vec::new(),
        }
    }

    fn request(snapshot: &str) -> AppRestoreRequest {
        AppRestoreRequest {
            snapshot: snapshot.into(),
            volume: None,
            rename: None,
            database: DbRestore::Files,
            replace: false,
            start: true,
        }
    }

    fn kinds(p: &AppRestorePlan) -> Vec<AppRestoreProblemKind> {
        p.problems.iter().map(|p| p.kind).collect()
    }

    #[test]
    fn a_rename_moves_the_folders_and_volumes_of_the_stack() {
        assert_eq!(renamed_path("docker/stacks/app", "app", "app2"), "docker/stacks/app2");
        assert_eq!(renamed_path("ssd/app/db", "app", "copy"), "ssd/copy/db");
        assert_eq!(renamed_path("appdata", "app", "copy"), "appdata-copy");
        assert_eq!(renamed_path("appdata", "app", "app"), "appdata");
        let decl = |key: &str, external: bool| AppVolume { key: key.into(), external };
        // compose's own names, with or without the manifest's declaration
        assert_eq!(renamed_volume("app_dbdata", "app", "copy", None), Ok(("copy_dbdata".into(), false)));
        assert_eq!(renamed_volume("app_dbdata", "app", "copy", Some(&decl("dbdata", false))), Ok(("copy_dbdata".into(), false)));
        // a `name:` of its own gets the copy's own name and the compose file is told
        assert_eq!(renamed_volume("shared-cache", "app", "copy", Some(&decl("cache", false))), Ok(("copy_cache".into(), true)));
        // under its own name nothing changes, external or not
        assert_eq!(renamed_volume("shared-cache", "app", "app", Some(&decl("cache", true))), Ok(("shared-cache".into(), false)));
        // external, or a name of its own nothing explains: refused, never the original's
        assert!(renamed_volume("shared-cache", "app", "copy", Some(&decl("cache", true))).unwrap_err().contains("external"));
        assert!(renamed_volume("app_ext", "app", "copy", Some(&decl("ext", true))).is_err());
        assert!(renamed_volume("shared-cache", "app", "copy", None).is_err());
        assert!(volume_name_ok("app_db.data-1") && !volume_name_ok("-x") && !volume_name_ok("a/b") && !volume_name_ok(""));
    }

    #[test]
    fn moved_folders_are_written_into_the_compose_file_as_whole_paths() {
        let moves = vec![("/vol1/appdata".to_string(), "/vol2/appdata".to_string())];
        let text = "volumes:\n  - /vol1/appdata:/data\n  - \"/vol1/appdata/sub:/x\"\n  - /vol1/appdata2:/y\nDATA=/vol1/appdata\n  - /old/vol1/appdata:/z\n";
        let (out, n) = rewrite_paths(text, &moves);
        assert_eq!(n, 3);
        assert!(out.contains("- /vol2/appdata:/data"));
        assert!(out.contains("\"/vol2/appdata/sub:/x\""));
        assert!(out.contains("/vol1/appdata2:/y"), "another folder that starts alike stays");
        assert!(out.contains("DATA=/vol2/appdata\n"));
        assert!(out.contains("/old/vol1/appdata:/z"), "a path that only ends alike stays");
    }

    /// A copy's own volume names go into the override: a new one, added to a plain
    /// `volumes:` block (its indentation kept) or after the rest; a key the override declares
    /// already, or a `volumes:` that is not a block, stops the restore.
    #[test]
    fn renamed_volumes_are_written_into_the_override() {
        let r = vec![("cache".to_string(), "shared-cache".to_string(), "copy_cache".to_string())];
        let new = volume_override(None, &r).unwrap();
        assert!(new.contains("volumes:\n  \"cache\":\n    name: \"copy_cache\"\n"), "{new}");
        let svc_only = "services:\n  web:\n    environment:\n      A: b";
        let out = volume_override(Some(svc_only), &r).unwrap();
        assert!(out.starts_with(svc_only) && out.ends_with("\nvolumes:\n  \"cache\":\n    name: \"copy_cache\"\n"), "{out}");
        let block = "volumes:\n    other:\n        name: x\nservices: {}\n";
        let out = volume_override(Some(block), &r).unwrap();
        assert_eq!(out, "volumes:\n    \"cache\":\n        name: \"copy_cache\"\n    other:\n        name: x\nservices: {}\n");
        assert!(volume_override(Some("volumes:\n  cache:\n    name: mine\n"), &r).is_err());
        assert!(volume_override(Some("volumes: {}\n"), &r).is_err());
    }

    /// Under another name an external volume, or one with a name of its own the version does
    /// not explain, is refused before anything changes; under its own name it is restored.
    #[tokio::test]
    async fn a_rename_never_takes_an_external_volume() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().display().to_string();
        std::fs::create_dir_all(format!("{root}/vol1")).unwrap();
        let run = run_tag(100);
        let mut m = manifest(&root, &run);
        m.folders[2] = AppFolder {
            path: "/var/lib/docker/volumes/shared-media/_data".into(),
            role: AppFolderRole::Volume { name: "shared-media".into() },
        };
        m.volumes = [("shared-media".to_string(), AppVolume { key: "media".into(), external: true })].into();
        let job = rynas_backup::job_tag("apps");
        let mentry = entry(0xd1, "/rynas-apps/app", &[&job, &run], "nas1", 100);
        let mut list = vec![mentry.clone()];
        for (i, f) in m.folders.iter().enumerate() {
            list.push(entry(0xe0 + i as u64, &f.path, &[&job, &run], "nas1", 100));
        }
        let env = Env {
            roots: vec![format!("{root}/vol1")],
            prefix: Some(root.clone()),
            bind_volumes: Some(d.path().join("volumes")),
            subvolumes: false,
        };
        let cancel = CancellationToken::new();
        let renamed = AppRestoreRequest { rename: Some("copy".into()), replace: true, ..request(&mentry.id) };
        let p = plan_with(&env, &list, &mentry, &m, &renamed, &cancel).await;
        assert!(kinds(&p).contains(&AppRestoreProblemKind::VolumeShared), "{:?}", p.problems);
        assert!(!p.folders.iter().any(|f| matches!(&f.role, AppFolderRole::Volume { name } if name == "shared-media")));
        assert_eq!(refusal(&p).unwrap().1, error_codes::CONFLICT);
        // a volume with a name of its own from an older manifest (no declaration): refused too
        m.volumes.clear();
        let p = plan_with(&env, &list, &mentry, &m, &renamed, &cancel).await;
        assert!(kinds(&p).contains(&AppRestoreProblemKind::VolumeShared), "{:?}", p.problems);
        // declared with a key: the copy gets its own volume
        m.volumes = [("shared-media".to_string(), AppVolume { key: "media".into(), external: false })].into();
        let p = plan_with(&env, &list, &mentry, &m, &renamed, &cancel).await;
        assert!(!kinds(&p).contains(&AppRestoreProblemKind::VolumeShared), "{:?}", p.problems);
        assert_eq!(p.folders[2].role, AppFolderRole::Volume { name: "copy_media".into() });
        // under its own name the external volume is the app's to restore
        m.volumes = [("shared-media".to_string(), AppVolume { key: "media".into(), external: true })].into();
        let p = plan_with(&env, &list, &mentry, &m, &AppRestoreRequest { replace: true, ..request(&mentry.id) }, &cancel).await;
        assert!(!kinds(&p).contains(&AppRestoreProblemKind::VolumeShared), "{:?}", p.problems);
        assert_eq!(p.folders[2].role, AppFolderRole::Volume { name: "shared-media".into() });
    }

    /// A repository whose restore writes into the staging folder, then plays the container
    /// that swaps it: the folder renamed away, a symlink to the system put under its name.
    struct SwapRepo {
        elsewhere: PathBuf,
    }

    impl Repo for SwapRepo {
        fn snapshots(&self) -> BoxFuture<'_, Result<Vec<SnapshotEntry>, String>> {
            Box::pin(async { Ok(Vec::new()) })
        }

        fn dump<'a>(&'a self, _: &'a str, _: &'a str, _: &'a FsPath, _: u64) -> BoxFuture<'a, Result<(), String>> {
            Box::pin(async { Err("not in this test".to_string()) })
        }

        fn restore<'a>(&'a self, _: &'a str, path: &'a str, target: &'a FsPath) -> BoxFuture<'a, Result<(), String>> {
            Box::pin(async move {
                let dir = target.join(path.trim_start_matches('/'));
                std::fs::create_dir_all(&dir).unwrap();
                std::fs::write(dir.join("app.conf"), "restored").unwrap();
                std::fs::rename(target, target.with_file_name("renamed-by-container")).unwrap();
                std::os::unix::fs::symlink(&self.elsewhere, target).unwrap();
                Ok(())
            })
        }

        fn scratch(&self) -> PathBuf {
            PathBuf::new()
        }
    }

    /// B6 part 2 review: an app folder's staging folder swapped for a symlink while the
    /// worker restores leads nowhere: the restored files come from the folder rynasd made
    /// (held by its descriptor), the symlink's target is neither written nor emptied.
    #[tokio::test]
    async fn a_swapped_app_staging_folder_leads_nowhere() {
        let d = tempfile::tempdir().unwrap();
        let dst = d.path().join("vol1/apps/app/config");
        let elsewhere = d.path().join("etc");
        std::fs::create_dir_all(&dst).unwrap();
        std::fs::create_dir_all(&elsewhere).unwrap();
        std::fs::write(elsewhere.join("shadow"), "secret").unwrap();
        let repo = SwapRepo { elsewhere: elsewhere.clone() };
        let t = tempfile::tempdir().unwrap();
        let tasks = rynas_tasks::TaskManager::new(t.path().join("tasks"), "nas", Default::default()).unwrap();
        let dst2 = dst.clone();
        let id = tasks
            .spawn("backup.app_restore", "admin", move |ctx| async move {
                restore_folder(&repo, "abc", "/vol1/apps/app/config", &dst2, 0, &ctx).await
            })
            .unwrap();
        let info = tasks.wait(&id).await.unwrap();
        assert_eq!(info.status, rynas_tasks::TaskStatus::Ok, "{:?}", info.error);
        assert_eq!(std::fs::read_to_string(dst.join("app.conf")).unwrap(), "restored");
        let names: Vec<_> = std::fs::read_dir(&elsewhere).unwrap().flatten().map(|e| e.file_name()).collect();
        assert_eq!(names, vec![std::ffi::OsString::from("shadow")]);
        assert_eq!(std::fs::read_to_string(elsewhere.join("shadow")).unwrap(), "secret");
    }

    #[test]
    fn image_references_and_digests() {
        assert_eq!(
            image_refs("postgres:16@sha256:abc"),
            Some(("postgres:16".into(), Some("postgres@sha256:abc".into())))
        );
        assert_eq!(
            image_refs("registry.lan:5000/team/app@sha256:abc"),
            Some(("registry.lan:5000/team/app".into(), Some("registry.lan:5000/team/app@sha256:abc".into())))
        );
        assert_eq!(image_refs("redis:7"), Some(("redis:7".into(), None)));
        assert_eq!(image_refs("--help"), None);
        assert_eq!(image_refs("a b"), None);
    }

    #[test]
    fn the_mounts_of_each_service_come_from_compose_config() {
        let json = r#"{"services":{"db":{"volumes":[
            {"type":"volume","source":"dbdata","target":"/var/lib/postgresql/data"},
            {"type":"bind","source":"/vol1/docker/stacks/app/init","target":"/init"}]},
          "web":{"volumes":[{"type":"bind","source":"/vol1/appdata","target":"/data"},{"type":"tmpfs","target":"/tmp"}]}},
          "volumes":{"dbdata":{"name":"app_dbdata"}}}"#;
        let m = mounts_of(json).unwrap();
        assert_eq!(m["db"].volumes, [("app_dbdata".to_string(), "/var/lib/postgresql/data".to_string())]);
        assert_eq!(m["db"].binds, [("/vol1/docker/stacks/app/init".to_string(), "/init".to_string())]);
        assert_eq!(m["web"].binds.len(), 1);
        assert!(m["web"].volumes.is_empty());
        assert!(mounts_of("{}").is_err());
        // loading the dumps empties the database's data, never the folder of its scripts
        let dirs = HashMap::from([("app_dbdata".to_string(), "/vol1/docker/engine/volumes/app_dbdata/_data".to_string())]);
        assert_eq!(data_folders(&m["db"], &dirs), ["/vol1/docker/engine/volumes/app_dbdata/_data"]);
        // data kept elsewhere (PGDATA of its own): every mount, as nothing tells which
        assert_eq!(data_folders(&m["web"], &dirs), ["/vol1/appdata"]);
    }

    #[test]
    fn container_states() {
        assert_eq!(settled("running", "Up 3 seconds (healthy)"), Some(true));
        assert_eq!(settled("running", "Up 3 seconds"), Some(true));
        assert_eq!(settled("running", "Up 3 seconds (health: starting)"), None);
        assert_eq!(settled("running", "Up 3 minutes (unhealthy)"), Some(false));
        assert_eq!(settled("exited", "Exited (0) 2 seconds ago"), Some(true));
        assert_eq!(settled("exited", "Exited (1) 2 seconds ago"), Some(false));
        assert_eq!(settled("restarting", "Restarting (1) 1 second ago"), None);
        assert!(dump_file_ok("dumps/db/appdb.pgdump"));
        assert!(!dump_file_ok("dumps/../etc/passwd") && !dump_file_ok("/dumps/x") && !dump_file_ok("other/x"));
    }

    /// An app version is complete only with every folder's version of the same run from the
    /// same NAS; another NAS' versions with the same run tag do not count.
    #[tokio::test]
    async fn versions_are_grouped_by_run_and_writer() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().display().to_string();
        let (r1, r2) = (run_tag(100), run_tag(200));
        let m1 = manifest(&root, &r1);
        let job = rynas_backup::job_tag("apps");
        let me = "rynas-machine:one";
        let other = "rynas-machine:two";
        let mut list = vec![entry(0xa1, "/rynas-apps/app", &[&job, &r1, me], "nas1", 100)];
        for (i, f) in m1.folders.iter().enumerate() {
            list.push(entry(0xb0 + i as u64, &f.path, &[&job, &r1, me], "nas1", 100));
        }
        // the second run lost its volume to retention; another NAS wrote one with its tag
        list.push(entry(0xa2, "/rynas-apps/app", &[&job, &r2, me], "nas1", 200));
        list.push(entry(0xc0, &m1.folders[0].path, &[&job, &r2, me], "nas1", 200));
        list.push(entry(0xc1, &m1.folders[1].path, &[&job, &r2, me], "nas1", 200));
        list.push(entry(0xc2, &m1.folders[2].path, &[&job, &r2, other], "nas2", 200));
        let mut files = HashMap::new();
        let path = "/rynas-apps/app/app.json".to_string();
        files.insert((format!("{:064x}", 0xa1), path.clone()), serde_json::to_vec(&m1).unwrap());
        files.insert((format!("{:064x}", 0xa2), path), serde_json::to_vec(&manifest(&root, &r2)).unwrap());
        let repo = FakeRepo {
            list: list.clone(),
            files,
            scratch: d.path().join("scratch"),
        };
        let v = versions_with(&repo, &list).await;
        assert_eq!(v.len(), 2);
        assert_eq!((v[0].run_tag.as_str(), v[0].complete), (r2.as_str(), false));
        assert_eq!(v[0].missing, [m1.folders[2].path.clone()]);
        assert_eq!((v[1].run_tag.as_str(), v[1].complete, v[1].dumps), (r1.as_str(), true, 1));
        assert_eq!(v[1].bytes, Some(4000));
        // a version whose manifest cannot be read is listed, incomplete
        let mut broken = list.clone();
        broken.push(entry(0xa3, "/rynas-apps/other", &[&job, &run_tag(300), me], "nas1", 300));
        let v = versions_with(&repo, &broken).await;
        assert_eq!(v[0].stack, "other");
        assert!(!v[0].complete && v[0].missing == ["/rynas-apps/other/app.json"]);
        // a folder missing at backup time is told apart from one retention removed
        let mut m3 = manifest(&root, &run_tag(400));
        m3.absent = vec![m3.folders[1].path.clone()];
        let mut l3 = vec![entry(0xa4, "/rynas-apps/app", &[&job, &run_tag(400), me], "nas1", 400)];
        l3.push(entry(0xd0, &m3.folders[0].path, &[&job, &run_tag(400), me], "nas1", 400));
        let mut files = HashMap::new();
        files.insert((format!("{:064x}", 0xa4), "/rynas-apps/app/app.json".to_string()), serde_json::to_vec(&m3).unwrap());
        let repo3 = FakeRepo { list: l3.clone(), files, scratch: d.path().join("scratch3") };
        let v = versions_with(&repo3, &l3).await;
        assert!(!v[0].complete);
        assert_eq!(v[0].absent, [m3.folders[1].path.clone()]);
        assert_eq!(v[0].missing, [m3.folders[2].path.clone()]);
    }

    /// The plan of a NAS without the original volume says so and maps everything to the
    /// chosen one; a rename takes the stack's folders and volumes along; folders in the way
    /// need `replace`.
    #[tokio::test]
    async fn the_plan_maps_a_missing_volume_and_a_rename() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().display().to_string();
        let vol2 = format!("{root}/vol2");
        std::fs::create_dir_all(&vol2).unwrap();
        let run = run_tag(100);
        let m = manifest(&root, &run);
        let job = rynas_backup::job_tag("apps");
        let mentry = entry(0xd1, "/rynas-apps/app", &[&job, &run], "nas1", 100);
        let mut list = vec![mentry.clone()];
        for (i, f) in m.folders.iter().enumerate() {
            list.push(entry(0xe0 + i as u64, &f.path, &[&job, &run], "nas1", 100));
        }
        let env = Env {
            roots: vec![vol2.clone()],
            prefix: Some(root.clone()),
            bind_volumes: Some(d.path().join("volumes")),
            subvolumes: false,
        };
        let cancel = CancellationToken::new();
        let req = request(&mentry.id);
        let p = plan_with(&env, &list, &mentry, &m, &req, &cancel).await;
        assert!(kinds(&p).contains(&AppRestoreProblemKind::VolumeMissing), "{:?}", p.problems);
        assert_eq!(refusal(&p).unwrap().1, error_codes::INVALID_VALUE);
        // to the volume that is here
        let req = AppRestoreRequest {
            volume: Some("vol2".into()),
            ..request(&mentry.id)
        };
        let p = plan_with(&env, &list, &mentry, &m, &req, &cancel).await;
        assert!(!kinds(&p).contains(&AppRestoreProblemKind::VolumeMissing), "{:?}", p.problems);
        assert_eq!(p.stack_dir, format!("{vol2}/docker/stacks/app"));
        assert_eq!(p.folders[1].to, format!("{vol2}/appdata"));
        assert!(p.folders.iter().all(|f| f.snapshot.is_some() && !f.exists));
        // under another name
        let req = AppRestoreRequest {
            volume: Some("vol2".into()),
            rename: Some("copy".into()),
            ..request(&mentry.id)
        };
        let p = plan_with(&env, &list, &mentry, &m, &req, &cancel).await;
        assert_eq!((p.stack.as_str(), p.stack_dir.clone()), ("copy", format!("{vol2}/docker/stacks/copy")));
        assert_eq!(p.folders[1].to, format!("{vol2}/appdata-copy"));
        assert_eq!(p.folders[2].role, AppFolderRole::Volume { name: "copy_dbdata".into() });
        // a folder in the way: replace or rename
        std::fs::create_dir_all(format!("{vol2}/docker/stacks/app")).unwrap();
        let req = AppRestoreRequest {
            volume: Some("vol2".into()),
            ..request(&mentry.id)
        };
        let p = plan_with(&env, &list, &mentry, &m, &req, &cancel).await;
        assert!(p.exists && kinds(&p).contains(&AppRestoreProblemKind::Exists));
        let p = plan_with(&env, &list, &mentry, &m, &AppRestoreRequest { replace: true, ..req.clone() }, &cancel).await;
        assert!(!kinds(&p).contains(&AppRestoreProblemKind::Exists));
        // dumps asked from a version without them; the stack folder's version gone
        let mut bare = m.clone();
        bare.dumps.clear();
        let p = plan_with(&env, &list, &mentry, &bare, &AppRestoreRequest { database: DbRestore::Dumps, ..req.clone() }, &cancel).await;
        assert!(kinds(&p).contains(&AppRestoreProblemKind::NoDumps));
        assert_eq!(refusal(&p).unwrap().1, error_codes::BACKUP_APP_INCOMPLETE);
        let short: Vec<SnapshotEntry> = list.iter().filter(|e| e.paths[0] != m.folders[0].path).cloned().collect();
        let p = plan_with(&env, &short, &mentry, &m, &AppRestoreRequest { replace: true, ..req }, &cancel).await;
        assert!(kinds(&p).contains(&AppRestoreProblemKind::FolderMissing));
        assert_eq!(refusal(&p).unwrap().1, error_codes::BACKUP_APP_INCOMPLETE);
        // an outside folder missing at backup time: its own problem, not a removed version
        let mut skipped = m.clone();
        skipped.absent = vec![m.folders[1].path.clone()];
        let without: Vec<SnapshotEntry> = list.iter().filter(|e| e.paths[0] != m.folders[1].path).cloned().collect();
        let req = AppRestoreRequest { volume: Some("vol2".into()), replace: true, ..request(&mentry.id) };
        let p = plan_with(&env, &without, &mentry, &skipped, &req, &cancel).await;
        let k = kinds(&p);
        assert!(k.contains(&AppRestoreProblemKind::FolderAbsent) && !k.contains(&AppRestoreProblemKind::FolderMissing), "{:?}", p.problems);
        assert!(p.folders[1].absent && p.folders[1].snapshot.is_none());
        assert!(refusal(&p).is_none_or(|e| e.1 != error_codes::BACKUP_APP_INCOMPLETE));
    }

    #[test]
    fn requests_are_checked() {
        let ok = request(&"ab".repeat(32));
        assert!(check_request("app", &ok).is_ok());
        assert!(check_request("app", &request("latest")).is_err());
        assert!(check_request("../x", &ok).is_err());
        assert!(check_request("app", &AppRestoreRequest { rename: Some("-p".into()), ..ok.clone() }).is_err());
        assert!(check_request("app", &AppRestoreRequest { volume: Some("../etc".into()), ..ok.clone() }).is_err());
        assert!(check_request("app", &AppRestoreRequest { volume: Some("vol2".into()), ..ok }).is_ok());
    }

    // ---------------------------------------------------------------- end to end

    /// The real worker on a local repository.
    #[derive(Clone)]
    struct WorkerRepo {
        exe: PathBuf,
        spec: RepoSpec,
        scope: SnapshotScope,
        cache: PathBuf,
        scratch: PathBuf,
    }

    impl WorkerRepo {
        fn new(exe: &FsPath, repo: &FsPath, machine: &str, cache: PathBuf, scratch: PathBuf) -> Self {
            std::fs::create_dir_all(&cache).unwrap();
            WorkerRepo {
                exe: exe.to_path_buf(),
                spec: RepoSpec {
                    repository: repo.display().to_string(),
                    password: "correct-horse-battery-staple".into(),
                    ..Default::default()
                },
                scope: SnapshotScope {
                    tag: rynas_backup::job_tag("apps"),
                    host: "nas".into(),
                    machine: machine.into(),
                    legacy: false,
                },
                cache,
                scratch,
            }
        }

        async fn op(&self, op: WorkerOp) -> Result<WorkerEvent, String> {
            let req = WorkerRequest {
                repo: self.spec.clone(),
                op,
                cache_dir: Some(self.cache.display().to_string()),
            };
            let launch = rynas_backup::Launch::Direct { exe: self.exe.clone() };
            rynas_backup::run_worker(&launch, "apps", &req, &CancellationToken::new(), &rynas_backup::Limits::default(), |_| {}).await
        }
    }

    impl Repo for WorkerRepo {
        fn snapshots(&self) -> BoxFuture<'_, Result<Vec<SnapshotEntry>, String>> {
            Box::pin(async move {
                match self.op(WorkerOp::Snapshots { scope: Some(self.scope.clone().any_owner()) }).await? {
                    WorkerEvent::Snapshots { list } => Ok(list),
                    _ => Err("unexpected answer".into()),
                }
            })
        }

        fn dump<'a>(&'a self, snapshot: &'a str, path: &'a str, out: &'a FsPath, max: u64) -> BoxFuture<'a, Result<(), String>> {
            Box::pin(async move {
                let op = WorkerOp::Dump {
                    snapshot: snapshot.into(),
                    path: path.into(),
                    out: out.display().to_string(),
                    max_bytes: max,
                    scope: Some(self.scope.clone()),
                };
                self.op(op).await.map(|_| ())
            })
        }

        fn restore<'a>(&'a self, snapshot: &'a str, path: &'a str, target: &'a FsPath) -> BoxFuture<'a, Result<(), String>> {
            Box::pin(async move {
                let op = WorkerOp::Restore {
                    snapshot: snapshot.into(),
                    paths: vec![path.into()],
                    target: Some(target.display().to_string()),
                    scope: Some(self.scope.clone()),
                };
                self.op(op).await.map(|_| ())
            })
        }

        fn scratch(&self) -> PathBuf {
            self.scratch.clone()
        }
    }

    const IMAGE: &str = "postgres:18";

    fn sh(args: &[&str]) -> String {
        let o = std::process::Command::new("docker").args(args).output().unwrap();
        assert!(o.status.success(), "docker {}: {}", args.join(" "), String::from_utf8_lossy(&o.stderr));
        String::from_utf8_lossy(&o.stdout).into_owned()
    }

    fn container(project: &str, service: &str) -> String {
        let p = format!("label=com.docker.compose.project={project}");
        let s = format!("label=com.docker.compose.service={service}");
        sh(&["ps", "-aq", "--filter", &p, "--filter", &s]).trim().to_string()
    }

    fn psql(project: &str, sql: &str) -> String {
        sh(&["exec", &container(project, "db"), "psql", "-X", "-q", "-t", "-A", "-U", "app", "-d", "appdb", "-c", sql])
    }

    /// Takes the test's stack and volumes away, whatever happened.
    struct Cleanup {
        project: String,
        volumes: Vec<String>,
    }

    impl Drop for Cleanup {
        fn drop(&mut self) {
            wipe(&self.project, &self.volumes, None);
        }
    }

    /// The stack's containers and volumes removed, and the NAS folders deleted.
    fn wipe(project: &str, volumes: &[String], dirs: Option<&[&FsPath]>) {
        let _ = std::process::Command::new("docker").args(["compose", "-p", project, "down", "-t", "1"]).output();
        for v in volumes {
            let _ = std::process::Command::new("docker").args(["volume", "rm", "-f", v]).output();
        }
        for d in dirs.into_iter().flatten() {
            let _ = std::fs::remove_dir_all(d);
        }
    }

    fn compose_yaml(appdata: &str) -> String {
        format!(
            r#"services:
  db:
    image: {IMAGE}
    user: "${{RUN_AS}}"
    environment:
      POSTGRES_USER: app
      POSTGRES_PASSWORD: secret-pw
      POSTGRES_DB: appdb
      PGDATA: /var/lib/postgresql/data/pgdata
    volumes:
      - dbdata:/var/lib/postgresql/data
    healthcheck:
      test: ["CMD-SHELL", "pg_isready -h 127.0.0.1 -U app -d appdb"]
      interval: 2s
      timeout: 5s
      retries: 60
  app:
    image: {IMAGE}
    user: "${{RUN_AS}}"
    stop_grace_period: 1s
    entrypoint: ["sh", "-c", "cat /data/hello.txt /config/app.conf && exec sleep infinity"]
    volumes:
      - {appdata}:/data
      - ./config:/config
    depends_on:
      db:
        condition: service_healthy
volumes:
  dbdata: {{}}
"#
        )
    }

    /// Runs [`restore_with`] as the task does; fails the test with the task's log.
    async fn run_restore(env: Env, repo: WorkerRepo, mentry: SnapshotEntry, m: AppManifest, plan: AppRestorePlan, req: AppRestoreRequest) {
        let t = tempfile::tempdir().unwrap();
        let tasks = rynas_tasks::TaskManager::new(t.path().join("tasks"), "nas", Default::default()).unwrap();
        let id = tasks
            .spawn("backup.app_restore", "admin", move |ctx| async move {
                restore_with(&env, &repo, "apps", &mentry, &m, &plan, &req, &ctx).await
            })
            .unwrap();
        let info = tasks.wait(&id).await.unwrap();
        let log = tasks.read_log(&id, 0, 4 << 20).map(|c| c.text).unwrap_or_default();
        println!("---- task log\n{log}");
        assert_eq!(info.status, rynas_tasks::TaskStatus::Ok, "{:?}", info.error);
    }

    /// Plan row B2 "a stack with a database restores on a clean NAS and starts": an app
    /// with PostgreSQL (a named volume), an outside folder and its stack folder backed up
    /// with its dumps to a local repository by the real worker; the stack and its volume
    /// removed, then restored with `database: files` on the same NAS, and once more, after
    /// everything was removed again, on a "clean NAS" (another machine tag, an empty cache,
    /// only volume `vol2`) with `database: dumps`: the plan first says `volume_missing`,
    /// then maps every folder to `vol2`. Each time the database is healthy and holds the
    /// data (the files: both rows; the dumps: only the row made before them), and the app
    /// reads its outside folder through the compose file rewritten for `vol2`.
    ///
    /// Needs Docker with the `postgres:18` image and the worker binary:
    /// `RYNAS_TEST_WORKER=<rynas-backup-worker> <test binary> a_stack_with_a_database --ignored --nocapture`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "Docker with the postgres:18 image, and RYNAS_TEST_WORKER=<rynas-backup-worker>"]
    async fn a_stack_with_a_database_restores_on_a_clean_nas_and_starts() {
        let exe = PathBuf::from(std::env::var("RYNAS_TEST_WORKER").expect("RYNAS_TEST_WORKER=<rynas-backup-worker>"));
        let base = tempfile::Builder::new().prefix("rynas-app-restore-").tempdir().unwrap();
        let b = base.path().to_path_buf();
        let nas = b.join("nas");
        let ps = nas.display().to_string();
        let project = format!("rynasrestore{}", std::process::id());
        let vname = format!("{project}_dbdata");
        let _cleanup = Cleanup {
            project: project.clone(),
            volumes: vec![vname.clone()],
        };
        let (vol1, vol2) = (format!("{ps}/vol1"), format!("{ps}/vol2"));
        let stack = format!("{vol1}/docker/stacks/{project}");
        let appdata = format!("{vol1}/appdata");
        let binds = b.join("volumes");
        for d in [format!("{stack}/config"), appdata.clone(), binds.display().to_string()] {
            std::fs::create_dir_all(d).unwrap();
        }
        let (uid, gid) = (nix::unistd::getuid().as_raw(), nix::unistd::getgid().as_raw());
        std::fs::write(format!("{stack}/compose.yaml"), compose_yaml(&appdata)).unwrap();
        std::fs::write(format!("{stack}/.env"), format!("RUN_AS={uid}:{gid}\n")).unwrap();
        std::fs::write(format!("{stack}/config/app.conf"), "colour = blue\n").unwrap();
        std::fs::write(format!("{appdata}/hello.txt"), "hello from the app\n").unwrap();
        let env1 = Env {
            roots: vec![vol1.clone()],
            prefix: Some(ps.clone()),
            bind_volumes: Some(binds.clone()),
            subvolumes: false,
        };
        let cancel = CancellationToken::new();
        create_volume(&env1, &vname, &project, &cancel).await.unwrap();

        // the app runs and writes; the run dumps it, then a row only the files will have
        sh(&["compose", "-p", &project, "--project-directory", &stack, "up", "-d", "--wait", "--wait-timeout", "180"]);
        psql(&project, "CREATE TABLE t (v text); INSERT INTO t VALUES ('in-the-dump')");
        let preset = DbDump {
            engine: DbEngine::Postgres,
            service: "db".into(),
            databases: vec!["appdb".into()],
            user: "app".into(),
            password_env: "POSTGRES_PASSWORD".into(),
            path: String::new(),
        };
        let staging = b.join("staging");
        std::fs::create_dir_all(staging.join("dumps/db")).unwrap();
        let db = container(&project, "db");
        let mut dumps = Vec::new();
        for (database, file, globals) in [(None, "dumps/db/globals.sql", true), (Some("appdb"), "dumps/db/appdb.pgdump", false)] {
            let out = std::fs::File::create(staging.join(file)).unwrap();
            let st = std::process::Command::new("docker")
                .arg("exec")
                .arg(&db)
                .args(rynas_backup::dumps::dump_argv(&preset, database))
                .stdout(out)
                .status()
                .unwrap();
            assert!(st.success(), "dump {file}");
            dumps.push(DumpRecord {
                engine: DbEngine::Postgres,
                service: "db".into(),
                database: database.map(str::to_string),
                file: file.into(),
                bytes: std::fs::metadata(staging.join(file)).unwrap().len(),
                tool_version: String::new(),
                globals,
            });
        }
        psql(&project, "INSERT INTO t VALUES ('only-in-the-files')");
        sh(&["compose", "-p", &project, "--project-directory", &stack, "stop", "-t", "5"]);
        let repo_digest = sh(&["image", "inspect", "--format", "{{index .RepoDigests 0}}", IMAGE]);
        let image = format!("{IMAGE}@{}", repo_digest.trim().rsplit('@').next().unwrap());
        let run = run_tag(rynas_tasks::now_ms());
        let vol_dir = binds.join(&vname).display().to_string();
        let m = AppManifest {
            format: APP_FORMAT,
            stack: project.clone(),
            created_ms: rynas_tasks::now_ms(),
            hostname: "nas1".into(),
            rynas_version: "test".into(),
            run_tag: run.clone(),
            stack_dir: stack.clone(),
            compose_file: "compose.yaml".into(),
            catalog: None,
            backup: AppBackup {
                mode: AppMode::Stop,
                dumps: vec![preset],
                ..AppBackup::new(project.clone())
            },
            folders: vec![
                AppFolder { path: stack.clone(), role: AppFolderRole::Stack },
                AppFolder {
                    path: appdata.clone(),
                    role: AppFolderRole::Outside {
                        mounts: vec![AppMount { service: "app".into(), target: "/data".into(), read_only: false }],
                    },
                },
                AppFolder { path: vol_dir.clone(), role: AppFolderRole::Volume { name: vname.clone() } },
            ],
            skipped: Vec::new(),
            dumps,
            images: [("db".to_string(), image.clone()), ("app".to_string(), image)].into(),
            start_order: vec!["db".into(), "app".into()],
            volumes: BTreeMap::new(),
            absent: Vec::new(),
        };
        std::fs::write(staging.join(APP_MANIFEST), serde_json::to_vec_pretty(&m).unwrap()).unwrap();
        let repo_dir = b.join("repo");
        let repo1 = WorkerRepo::new(&exe, &repo_dir, "rynas-machine:one", b.join("cache1"), b.join("scratch1"));
        repo1.op(WorkerOp::Init).await.unwrap();
        let src = |read: &str, as_path: &str| WorkerSource {
            read: read.into(),
            as_path: as_path.into(),
            excludes: Vec::new(),
            ignore_ctime: false,
        };
        let staging_s = staging.display().to_string();
        repo1
            .op(WorkerOp::Backup {
                sources: vec![src(&stack, &stack), src(&appdata, &appdata), src(&vol_dir, &vol_dir), src(&staging_s, &app_path(&project))],
                tags: vec![rynas_backup::job_tag("apps"), run.clone(), "rynas-machine:one".into()],
                host: "nas1".into(),
                excludes: Vec::new(),
                scope: None,
            })
            .await
            .unwrap();

        // 1. the stack and its volume removed; restored on the same NAS from the files
        wipe(&project, std::slice::from_ref(&vname), Some(&[&nas, &binds]));
        std::fs::create_dir_all(&vol1).unwrap();
        std::fs::create_dir_all(&binds).unwrap();
        let list = repo1.snapshots().await.unwrap();
        let versions = versions_with(&repo1, &list).await;
        assert_eq!(versions.len(), 1);
        assert!(versions[0].complete, "{:?}", versions[0].missing);
        assert_eq!(versions[0].dumps, 2);
        let mentry = list.iter().find(|e| e.id == versions[0].snapshot).unwrap().clone();
        let m1 = read_manifest(&repo1, &mentry.id, &project).await.unwrap();
        assert_eq!(m1, m);
        let req = request(&mentry.id);
        let plan = plan_with(&env1, &list, &mentry, &m1, &req, &cancel).await;
        assert!(plan.problems.is_empty() && plan.docker_ready, "{:?}", plan.problems);
        run_restore(env1.clone(), repo1.clone(), mentry.clone(), m1.clone(), plan, req.clone()).await;
        let db = container(&project, "db");
        assert_eq!(sh(&["inspect", "--format", "{{.State.Health.Status}}", &db]).trim(), "healthy");
        assert_eq!(psql(&project, "SELECT v FROM t ORDER BY v").trim(), "in-the-dump\nonly-in-the-files");
        let app = container(&project, "app");
        assert_eq!(sh(&["exec", &app, "cat", "/data/hello.txt"]), "hello from the app\n");
        assert_eq!(sh(&["exec", &app, "cat", "/config/app.conf"]), "colour = blue\n");
        // it is there now: a second restore needs `replace` or `rename`
        let again = plan_with(&env1, &list, &mentry, &m1, &req, &cancel).await;
        assert!(again.exists && kinds(&again).contains(&AppRestoreProblemKind::Exists));
        assert_eq!(refusal(&again).unwrap().1, error_codes::BACKUP_APP_EXISTS);

        // 2. everything removed again; a clean NAS with only vol2 and an empty cache
        wipe(&project, std::slice::from_ref(&vname), Some(&[&nas, &binds]));
        std::fs::create_dir_all(&vol2).unwrap();
        std::fs::create_dir_all(&binds).unwrap();
        let env2 = Env {
            roots: vec![vol2.clone()],
            ..env1.clone()
        };
        let repo2 = WorkerRepo::new(&exe, &repo_dir, "rynas-machine:two", b.join("cache2"), b.join("scratch2"));
        let list = repo2.snapshots().await.unwrap();
        let versions = versions_with(&repo2, &list).await;
        assert_eq!((versions.len(), versions[0].complete), (1, true));
        let mentry = list.iter().find(|e| e.id == versions[0].snapshot).unwrap().clone();
        let m2 = read_manifest(&repo2, &mentry.id, &project).await.unwrap();
        let req = AppRestoreRequest { database: DbRestore::Dumps, ..request(&mentry.id) };
        let plan = plan_with(&env2, &list, &mentry, &m2, &req, &cancel).await;
        assert!(kinds(&plan).contains(&AppRestoreProblemKind::VolumeMissing), "{:?}", plan.problems);
        assert_eq!(refusal(&plan).unwrap().1, error_codes::INVALID_VALUE);
        let req = AppRestoreRequest { volume: Some("vol2".into()), ..req };
        let plan = plan_with(&env2, &list, &mentry, &m2, &req, &cancel).await;
        assert!(plan.problems.is_empty(), "{:?}", plan.problems);
        assert_eq!(plan.stack_dir, format!("{vol2}/docker/stacks/{project}"));
        assert_eq!(plan.folders[1].to, format!("{vol2}/appdata"));
        run_restore(env2, repo2, mentry, m2, plan, req).await;
        let db = container(&project, "db");
        assert_eq!(sh(&["inspect", "--format", "{{.State.Health.Status}}", &db]).trim(), "healthy");
        assert_eq!(psql(&project, "SELECT v FROM t ORDER BY v").trim(), "in-the-dump");
        let app = container(&project, "app");
        assert_eq!(sh(&["exec", &app, "cat", "/data/hello.txt"]), "hello from the app\n");
        let compose_file = std::fs::read_to_string(format!("{vol2}/docker/stacks/{project}/compose.yaml")).unwrap();
        assert!(compose_file.contains(&format!("{vol2}/appdata:/data")), "{compose_file}");
        let ps_out = sh(&["compose", "-p", &project, "ps", "--format", "{{.Service}} {{.Status}}"]);
        println!("---- docker compose ps\n{ps_out}");
        assert!(ps_out.lines().any(|l| l.starts_with("db ") && l.contains("(healthy)")), "{ps_out}");
        wipe(&project, std::slice::from_ref(&vname), Some(&[&nas, &binds]));
    }
}
