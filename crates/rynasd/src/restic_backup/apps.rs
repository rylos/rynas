//! B2 app backups in rynasd, backup side (package A — docs/backup/b2-work-packages.md): the
//! stacks a job can back up (`GET /v1/backup/apps`), and each app's part of a run
//! ([`AppRun`]), called by `run_job` at fixed points of the run sequence:
//!
//! 1. [`AppRun::plan`]: resolve each [`BackupSource::App`] to its stack folder, outside
//!    folders and named volumes ([`rynas_backup::apps::classify`]);
//! 2. [`AppRun::paths`]: those folders join the run's sources (read from read-only btrfs
//!    snapshots like any folder, claimed in the volume queue);
//! 3. [`AppRun::before`]: per app, the `before_backup` hooks, the dumps into the app's
//!    staging folder and its manifest (`/rynas-apps/<stack>/app.json`), recorded in
//!    `RunState::app_staging` before they exist;
//! 4. [`AppRun::stop_stacks`]: the apps in mode `stop`, stopped and started again by the run
//!    with the job's `stop_stacks`;
//! 5. [`AppRun::sources`]: each staging folder, recorded as `/rynas-apps/<stack>`, and the
//!    named volumes read from a snapshot of the subvolume holding them (the engine's data
//!    root), made in [`AppRun::before`] (apps in mode `stop` read them while stopped);
//! 6. [`AppRun::after`]: the `after_backup` hooks by their condition (only for apps whose
//!    `before_backup` hooks ran), then the staging folders removed.
//!
//! Every version of the run carries the run tag ([`run_tag`]): a restore finds an app's
//! folders by it (package C).

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path as FsPath, PathBuf};
use std::sync::{Arc, Mutex};

use axum::Json;
use axum::extract::State;
use axum::http::HeaderMap;
use rynas_api_types::SharesConfig;
use rynas_api_types::backup::{
    APP_DUMPS_MAX, APP_FORMAT, APP_MANIFEST, AppBackup, AppCandidate, AppFolder, AppFolderRole, AppManifest, AppMode,
    AppVolume, BackupConfig, BackupJob, BackupSource, CatalogRef, DbDump, DumpRecord, SkippedFolder, WorkerSource, app_path,
    run_tag,
};
use rynas_api_types::docker::ContainerState;
use rynas_backup::apps::StackMount;
use rynas_docker::backup::{ServiceEnv, ServiceMount};
use rynas_docker::model::Seen;
use rynas_docker::stacks::ComposeAction;
use rynas_tasks::TaskCtx;

use super::{ResticSvc, RsState, svc};
use crate::docker::DockerSvc;
use crate::ops::{Res, user};

/// Name numbers of the run's snapshots of the folders holding named volumes
/// (`<parent>/.rynas-backup/<job>-<n>`), far above the ones `run_job` counts from 0.
const VOLUME_SNAPSHOT_BASE: usize = 100_000;

/// The last folders each job's apps read ([`AppRun::plan`]), for [`claim_paths`].
static CLAIMED: Mutex<Option<HashMap<String, Vec<String>>>> = Mutex::new(None);

/// What rynasd read of one stack: where it is, its mounts, the services and images.
#[derive(Debug, Clone, Default)]
pub(super) struct StackInfo {
    pub stack: String,
    /// The folder rynas knows (its stacks folder, or an adopted project's folder).
    pub stack_dir: Option<String>,
    /// The compose file, relative to the folder when inside it.
    pub compose_file: String,
    pub catalog: Option<CatalogRef>,
    /// The catalogue entry's dump presets.
    pub presets: Vec<DbDump>,
    /// The entry's cache folders and the data folders of its (disposable) named volumes.
    pub cache_paths: Vec<String>,
    pub services: Vec<String>,
    pub mounts: Vec<StackMount>,
    /// Service → image reference of the compose file.
    pub images: BTreeMap<String, String>,
    pub start_order: Vec<String>,
    pub env: BTreeMap<String, ServiceEnv>,
    pub running: bool,
    /// Named volumes the engine does not have (never started): nothing to read.
    pub missing_volumes: Vec<String>,
    /// How the compose file declares each named volume, by engine name (the manifest's).
    pub volumes: BTreeMap<String, AppVolume>,
}

/// Docker, when this rynasd manages it.
fn docker_of(s: &ResticSvc) -> Option<Arc<DockerSvc>> {
    s.prot.ops.docker.get().cloned()
}

/// The paths of the NAS' shared folders (applied configuration).
fn share_paths(s: &ResticSvc) -> Vec<String> {
    s.prot
        .ops
        .config
        .applied(super::SHARES_KEY)
        .ok()
        .flatten()
        .and_then(|v| serde_json::from_value::<SharesConfig>(v).ok())
        .map(|c| c.shares.into_iter().map(|x| x.path).collect())
        .unwrap_or_default()
}

/// Stack → the applied jobs that back it up.
fn app_jobs(s: &ResticSvc) -> BTreeMap<String, Vec<String>> {
    let mut out: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let Ok(Some(v)) = s.prot.ops.config.applied(super::BACKUP_KEY) else {
        return out;
    };
    let Ok(b) = serde_json::from_value::<BackupConfig>(v) else {
        return out;
    };
    for j in b.jobs {
        for src in &j.sources {
            if let BackupSource::App(a) = src {
                out.entry(a.stack.clone()).or_default().push(j.name.clone());
            }
        }
    }
    out
}

/// Volume name → its folder on the host, as the engine reports it.
async fn volume_points(d: &DockerSvc) -> HashMap<String, String> {
    let Ok(e) = d.engine().await else {
        return HashMap::new();
    };
    e.volumes(None)
        .await
        .map(|v| v.into_iter().map(|x| (x.name, to_host(&d.root, &x.mountpoint))).collect())
        .unwrap_or_default()
}

/// Files below a dry root (`--dry-system`): `root` is not `/`.
fn is_dry(root: &FsPath) -> bool {
    !root.as_os_str().is_empty() && root != FsPath::new("/")
}

/// A path Docker reports (`docker compose config` runs in the real folder) → the system path:
/// below a dry root the root's prefix comes off; elsewhere it is kept as it is.
pub(super) fn to_host(root: &FsPath, p: &str) -> String {
    if !is_dry(root) {
        return p.to_string();
    }
    let r = root.to_string_lossy();
    let r = r.trim_end_matches('/');
    match p.strip_prefix(r) {
        Some("") => "/".into(),
        Some(rest) if rest.starts_with('/') => rest.to_string(),
        _ => p.to_string(),
    }
}

/// A system path → where it really is (below a dry root, else itself).
pub(super) fn real_of(root: &FsPath, p: &str) -> String {
    if is_dry(root) { rynas_docker::under(root, p).display().to_string() } else { p.to_string() }
}

/// The app catalogue, when the apps module runs.
async fn catalog_of(d: &DockerSvc) -> Option<Arc<rynas_apps::Catalog>> {
    let apps = d.apps.get().and_then(std::sync::Weak::upgrade)?;
    Some(apps.catalog().await.0)
}

/// Where a stack is and the command line of its `docker compose config`.
fn locate(d: &DockerSvc, stack: &str) -> Option<(String, String, rynas_tasks::Cmd)> {
    if let Some(l) = d.layout() {
        let host = l.stack(stack);
        let real = rynas_docker::under(&d.root, &host);
        if let Some(file) = rynas_docker::stacks::find_compose(&real)
            && let Some(cmd) = rynas_docker::stacks::native_cmd(stack, &real, ComposeAction::Config)
        {
            return Some((host, file.to_string(), cmd));
        }
    }
    let a = d.adopted_get(stack)?;
    let file = a.files.first().cloned().unwrap_or_default();
    let rel = file
        .strip_prefix(&format!("{}/", a.dir.trim_end_matches('/')))
        .map(str::to_string)
        .unwrap_or(file);
    let cmd = crate::docker_adopt::cmd_of(&d.root, stack, &a)(ComposeAction::Config);
    Some((a.dir.clone(), rel, cmd))
}

/// `KEY=value` of `.env` → a host folder: `./x` and relative paths below the stack folder.
fn host_folder(value: &str, stack_dir: &str) -> Option<String> {
    let v = value.trim();
    if v.is_empty() {
        return None;
    }
    if v.starts_with('/') {
        return Some(v.trim_end_matches('/').to_string());
    }
    let rel = v.strip_prefix("./").unwrap_or(v).trim_end_matches('/');
    (!rel.split('/').any(|c| c == "..")).then(|| format!("{}/{rel}", stack_dir.trim_end_matches('/')))
}

/// Reads one stack: folder, compose model, catalogue entry, mounts mapped to the host.
async fn read_stack(
    d: &Arc<DockerSvc>,
    stack: &str,
    seen: &[Seen],
    vols: &HashMap<String, String>,
    cat: Option<&rynas_apps::Catalog>,
) -> Result<StackInfo, String> {
    let mine: Vec<&Seen> = seen.iter().filter(|x| x.c.stack.as_deref() == Some(stack)).collect();
    let mut info = StackInfo {
        stack: stack.to_string(),
        running: mine.iter().any(|x| x.c.state == ContainerState::Running),
        ..Default::default()
    };
    let Some((dir, file, cmd)) = locate(d, stack) else {
        // a project made by hand elsewhere: its services and mounts as the engine sees them
        let mut services: BTreeSet<String> = BTreeSet::new();
        for x in &mine {
            if let Some(svc) = &x.c.service {
                services.insert(svc.clone());
            }
            for m in &x.mounts {
                info.mounts.push(StackMount::Bind {
                    source: to_host(&d.root, &m.source),
                    mount: rynas_api_types::backup::AppMount {
                        service: x.c.service.clone().unwrap_or_default(),
                        target: String::new(),
                        read_only: !m.rw,
                    },
                });
            }
        }
        info.services = services.into_iter().collect();
        return Ok(info);
    };
    info.stack_dir = Some(dir.clone());
    info.compose_file = file;
    let runner = d.runner.clone();
    let out = tokio::task::spawn_blocking(move || runner.run(&cmd))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| format!("stack {stack}: docker compose config: {e}"))?;
    if !out.success() {
        return Err(format!(
            "stack {stack}: the compose files are not valid: {}",
            rynas_docker::stacks::compose_error(&out.stderr)
        ));
    }
    let model = rynas_docker::backup::parse_model(&out.stdout).map_err(|e| format!("stack {stack}: {e}"))?;
    // a catalogue app: its presets, cache folders and disposable named volumes
    let files = d.layout().and_then(|l| d.fs(None).read_files(&l, stack).ok());
    let meta = files.as_ref().and_then(|f| rynas_apps::render::installed_meta(&f.compose).ok().flatten());
    if let Some(meta) = meta {
        info.catalog = Some(CatalogRef {
            app: meta.app.clone(),
            version: meta.version.to_string(),
        });
        if let Some(entry) = cat.and_then(|c| c.entry(&meta.app, &meta.catalog)) {
            let m = &entry.manifest;
            info.presets = rynas_apps::backup::presets(m);
            let env = rynas_apps::render::parse_env(files.as_ref().map(|f| f.env.as_str()).unwrap_or_default());
            for f in m.folders.iter().filter(|f| f.intent == rynas_apps::manifest::Intent::Cache) {
                if let Some(p) = env.get(&f.env).and_then(|v| host_folder(v, &dir)) {
                    info.cache_paths.push(p);
                }
            }
            for v in &m.named_volumes {
                for mnt in &model.mounts {
                    if let ServiceMount::Volume { key, name, .. } = mnt
                        && *key == v.name
                        && let Some(p) = vols.get(name)
                    {
                        info.cache_paths.push(p.clone());
                    }
                }
            }
        }
    }
    for mnt in &model.mounts {
        match mnt {
            // compose saw the real folder: back to system paths below a dry root
            ServiceMount::Bind { service, source, target, read_only } => info.mounts.push(StackMount::Bind {
                source: to_host(&d.root, source),
                mount: rynas_api_types::backup::AppMount {
                    service: service.clone(),
                    target: target.clone(),
                    read_only: *read_only,
                },
            }),
            ServiceMount::Volume { service, key, name, target, read_only, external } => match vols.get(name) {
                Some(data) => {
                    info.volumes.insert(name.clone(), AppVolume { key: key.clone(), external: *external });
                    info.mounts.push(StackMount::Volume {
                        name: name.clone(),
                        data: data.clone(),
                        mount: rynas_api_types::backup::AppMount {
                            service: service.clone(),
                            target: target.clone(),
                            read_only: *read_only,
                        },
                    })
                }
                None if !info.missing_volumes.contains(name) => info.missing_volumes.push(name.clone()),
                None => {}
            },
        }
    }
    info.services = model.services;
    info.images = model.images;
    info.start_order = model.start_order;
    info.env = model.env;
    Ok(info)
}

/// The settings proposed for a stack: the catalogue's presets, else the databases its
/// images run; with dumps, mode `dump_first`.
fn suggest(info: &StackInfo) -> AppBackup {
    let mut app = AppBackup::new(info.stack.clone());
    app.dumps = if info.presets.is_empty() {
        info.images
            .iter()
            .filter_map(|(svc, img)| {
                let env = info.env.get(svc).cloned().unwrap_or_default();
                rynas_backup::apps::detect_dump(svc, img, &env.names, &env.users)
            })
            .collect()
    } else {
        info.presets.clone()
    };
    app.dumps.truncate(APP_DUMPS_MAX);
    if !app.dumps.is_empty() {
        app.mode = AppMode::DumpFirst;
    }
    if rynas_backup::apps::validate(&mut app.clone()).is_err() {
        app.dumps.clear();
        app.mode = AppMode::KeepRunning;
    }
    app
}

fn candidate(info: &StackInfo, shares: &[String], jobs: &BTreeMap<String, Vec<String>>) -> AppCandidate {
    let suggested = suggest(info);
    let (folders, skipped) = rynas_backup::apps::classify(
        &suggested,
        info.stack_dir.as_deref().unwrap_or_default(),
        &info.mounts,
        shares,
        &info.cache_paths,
    );
    AppCandidate {
        stack: info.stack.clone(),
        stack_dir: info.stack_dir.clone(),
        catalog: info.catalog.clone(),
        services: info.services.clone(),
        running: info.running,
        folders,
        skipped,
        suggested,
        jobs: jobs.get(&info.stack).cloned().unwrap_or_default(),
    }
}

/// `GET /v1/backup/apps`: the stacks of this NAS, what a backup of each reads, and the
/// settings proposed for it (catalogue presets or the databases found in its images), with
/// the jobs that already back each up. Without Docker: an empty list.
pub(super) async fn candidates(State(st): State<RsState>, h: HeaderMap) -> Res<Json<Vec<AppCandidate>>> {
    let (s, _who) = (svc(&st)?, user(&h)?);
    let Some(d) = docker_of(&s) else {
        return Ok(Json(Vec::new()));
    };
    let Ok(seen) = d.containers().await else {
        return Ok(Json(Vec::new()));
    };
    let (vols, cat) = tokio::join!(volume_points(&d), catalog_of(&d));
    let d2 = d.clone();
    let known = tokio::task::spawn_blocking(move || d2.known_stacks()).await.unwrap_or_default();
    let mut names: BTreeSet<String> = seen.iter().filter_map(|x| x.c.stack.clone()).collect();
    names.extend(known);
    let (shares, jobs) = (share_paths(&s), app_jobs(&s));
    let mut out = Vec::new();
    for stack in names {
        let info = match read_stack(&d, &stack, &seen, &vols, cat.as_deref()).await {
            Ok(i) => i,
            Err(e) => {
                tracing::debug!("backup apps: {e}");
                // its folder alone, nothing proposed
                StackInfo {
                    stack: stack.clone(),
                    stack_dir: locate(&d, &stack).map(|(dir, ..)| dir),
                    running: seen
                        .iter()
                        .any(|x| x.c.stack.as_deref() == Some(&stack) && x.c.state == ContainerState::Running),
                    ..Default::default()
                }
            }
        };
        out.push(candidate(&info, &shares, &jobs));
    }
    Ok(Json(out))
}

/// The folders a job's apps read, for the scheduler's volume queue (sync, no Docker call):
/// the stack folders the configuration knows, and the folders the job's last run read.
pub(super) fn claim_paths(s: &ResticSvc, job: &BackupJob) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    if let Some(d) = docker_of(s) {
        for src in &job.sources {
            if let BackupSource::App(a) = src {
                let dir = d
                    .layout()
                    .map(|l| l.stack(&a.stack))
                    .filter(|h| rynas_docker::under(&d.root, h).is_dir())
                    .or_else(|| d.adopted_get(&a.stack).map(|x| x.dir));
                out.extend(dir);
            }
        }
    }
    if let Some(m) = CLAIMED.lock().unwrap().as_ref()
        && let Some(v) = m.get(&job.name)
    {
        out.extend(v.iter().cloned());
    }
    out.sort();
    out.dedup();
    out
}

/// A named volume read from a snapshot of the subvolume holding it.
#[derive(Debug, Clone)]
pub(super) struct VolumeRead {
    /// The volume's folder (the version's path).
    pub path: String,
    /// The subvolume holding it, and the folder's path inside it.
    pub root: String,
    pub rel: String,
}

/// One app of a run.
#[derive(Debug, Clone)]
pub(super) struct PlannedApp {
    pub app: AppBackup,
    pub stack_dir: String,
    pub compose_file: String,
    pub catalog: Option<CatalogRef>,
    pub folders: Vec<AppFolder>,
    pub skipped: Vec<SkippedFolder>,
    /// Service → image pinned to the digest that ran.
    pub images: BTreeMap<String, String>,
    pub start_order: Vec<String>,
    /// Named volumes read from a snapshot of the subvolume holding them (not in
    /// [`AppRun::paths`]; read through [`AppRun::sources`]).
    pub volume_reads: Vec<VolumeRead>,
    /// `<volume>/.rynas-backup/apps-<job>/<stack>` once [`AppRun::before`] made it.
    pub staging: Option<std::path::PathBuf>,
    /// Its `before_backup` hooks began (set before the first one starts, by
    /// [`super::hooks::before_hooks`]): its `after_backup` hooks run, `always` ones also
    /// when a later before-hook failed.
    pub before_ran: bool,
    /// What [`super::hooks::run_dumps`] wrote (the manifest's `dumps`).
    pub dumps: Vec<DumpRecord>,
    /// How the compose file declares the named volumes it reads (the manifest's `volumes`).
    pub volumes: BTreeMap<String, AppVolume>,
    /// Its folders that do not exist (system paths, [`check_folders`]): not read, still in
    /// the manifest's `folders`, named in its `absent`.
    pub absent: Vec<String>,
}

#[cfg(test)]
impl PlannedApp {
    /// An app with nothing planned but its settings (the hooks' tests).
    pub(super) fn bare(app: AppBackup) -> Self {
        PlannedApp {
            app,
            stack_dir: String::new(),
            compose_file: String::new(),
            catalog: None,
            folders: Vec::new(),
            skipped: Vec::new(),
            images: BTreeMap::new(),
            start_order: Vec::new(),
            volume_reads: Vec::new(),
            staging: None,
            before_ran: false,
            dumps: Vec::new(),
            volumes: BTreeMap::new(),
            absent: Vec::new(),
        }
    }
}

/// The apps of one run.
#[derive(Default)]
pub(super) struct AppRun {
    pub apps: Vec<PlannedApp>,
    /// The run's start (its run tag, the manifests' `created_ms`).
    pub started_ms: u64,
    /// The job's exclude patterns (the volumes read through [`AppRun::sources`]).
    pub excludes: Vec<String>,
    /// Said in the run's warnings by [`AppRun::before`].
    pub warnings: Vec<String>,
    /// Subvolume → the run's snapshot of it (its path), made by [`AppRun::before`].
    pub volume_snaps: BTreeMap<String, String>,
    /// Where the system's files are (`/`, or the dry root of `--dry-system`: the folders are
    /// then read below it and recorded at their system paths, through [`AppRun::sources`]).
    pub root: PathBuf,
    snaps: Vec<super::TempSnap>,
}

impl Clone for AppRun {
    fn clone(&self) -> Self {
        Self {
            apps: self.apps.clone(),
            started_ms: self.started_ms,
            excludes: self.excludes.clone(),
            warnings: self.warnings.clone(),
            volume_snaps: self.volume_snaps.clone(),
            root: self.root.clone(),
            // the snapshots are dropped once, by the run that made them
            snaps: Vec::new(),
        }
    }
}

/// The subvolume holding `path` (strictly above it, never `/` nor a top-level folder such as
/// a volume's mount point) and `path` inside it.
fn holding_subvolume(path: &str) -> Option<(String, String)> {
    let p = FsPath::new(path);
    let mut cur = p.parent();
    while let Some(c) = cur {
        let parent = c.parent()?;
        if parent == FsPath::new("/") {
            return None;
        }
        if rynas_docker::stacks::is_subvolume(c) {
            let rel = p.strip_prefix(c).ok()?.to_string_lossy().into_owned();
            return Some((c.display().to_string(), rel));
        }
        cur = Some(parent);
    }
    None
}

/// The run's staging folder of an app: on the stack's volume. Below a dry root the volume
/// is the dry root's copy of the stack folder's top-level folder (`<root>/volume1`): the
/// machine's mounts say nothing about it.
fn staging_path(root: &FsPath, stack_dir: &str, job: &str, stack: &str) -> PathBuf {
    let volume = if is_dry(root) {
        let top = FsPath::new(stack_dir)
            .components()
            .find_map(|c| match c {
                std::path::Component::Normal(n) => Some(n.to_owned()),
                _ => None,
            })
            .unwrap_or_default();
        root.join(top)
    } else {
        PathBuf::from(super::mount_point_of(stack_dir, &super::mountinfo()))
    };
    volume.join(".rynas-backup").join(format!("apps-{job}")).join(stack)
}

/// Makes `<volume>/.rynas-backup/apps-<job>/<stack>` (0700, owned by rynasd), each level
/// opened without following a link, a leftover of an earlier run removed first.
fn make_staging(path: &FsPath) -> std::io::Result<()> {
    use nix::sys::stat::{Mode, fchmod, mkdirat};
    use rynas_btrfs::ioctl;
    use std::os::unix::fs::MetadataExt;
    let bad = || std::io::Error::other(format!("{}: not a staging folder", path.display()));
    let stack = path.file_name().and_then(|n| n.to_str()).ok_or_else(bad)?;
    let apps = path.parent().ok_or_else(bad)?;
    let root = apps.parent().ok_or_else(bad)?;
    let volume = root.parent().ok_or_else(bad)?;
    let me = nix::unistd::geteuid().as_raw();
    let step = |dir: &std::fs::File, name: &str| -> std::io::Result<std::fs::File> {
        match mkdirat(dir, name, Mode::from_bits_truncate(0o700)) {
            Ok(()) | Err(nix::Error::EEXIST) => {}
            Err(e) => return Err(e.into()),
        }
        // a symlink is refused here (ELOOP), a file too (ENOTDIR)
        let d = ioctl::open_dir_at(dir, name)?;
        let owner = d.metadata()?.uid();
        if owner != me {
            return Err(std::io::Error::other(format!("{name} belongs to uid {owner}, not to rynas")));
        }
        fchmod(&d, Mode::from_bits_truncate(0o700))?;
        Ok(d)
    };
    let top = ioctl::open_dir(volume)?;
    let r = step(&top, ".rynas-backup")?;
    let a = step(&r, apps.file_name().and_then(|n| n.to_str()).ok_or_else(bad)?)?;
    // the parents are rynasd's own 0700 folders: the path cannot be redirected any more
    if std::fs::symlink_metadata(path).is_ok() {
        std::fs::remove_dir_all(path)?;
    }
    step(&a, stack).map(drop)
}

/// The image of each service pinned to the digest that ran (services not running: the
/// compose file's reference).
async fn pinned_images(d: &DockerSvc, info: &StackInfo) -> BTreeMap<String, String> {
    let mut out = info.images.clone();
    for si in crate::docker::current_images(d, &info.stack).await {
        let base = out.get(&si.service).cloned().unwrap_or_else(|| si.image.clone());
        out.insert(si.service.clone(), rynas_docker::backup::pinned_image(&base, si.digest.as_deref()));
    }
    out
}

/// Checks that an app's folders exist before the run reads them (below the dry root when
/// one is set). The stack folder (compose file) missing fails the run; any other folder
/// missing is skipped with a warning and answered (the app's `absent`).
async fn check_folders(
    root: &FsPath,
    stack: &str,
    dir: &str,
    folders: &[AppFolder],
    warnings: &mut Vec<String>,
) -> Result<Vec<String>, String> {
    let gone = |p: String| async move {
        matches!(tokio::fs::metadata(&p).await, Err(e) if e.kind() == std::io::ErrorKind::NotFound)
    };
    let stack_dirs = folders.iter().filter(|f| f.role == AppFolderRole::Stack).map(|f| f.path.as_str());
    for d in std::iter::once(dir).chain(stack_dirs) {
        if gone(real_of(root, d)).await {
            return Err(format!(
                "app {stack}: its stack folder {d} (compose file) is missing: the app cannot be backed up"
            ));
        }
    }
    let mut absent: Vec<String> = Vec::new();
    for f in folders.iter().filter(|f| f.role != AppFolderRole::Stack) {
        if !absent.contains(&f.path) && gone(real_of(root, &f.path)).await {
            warnings.push(format!("app {stack}: folder {} is missing, skipped", f.path));
            absent.push(f.path.clone());
        }
    }
    Ok(absent)
}

impl AppRun {
    /// The apps of `job`, resolved: each stack's folder, its outside folders and named
    /// volumes ([`rynas_backup::apps::classify`]). A job without apps: an empty run. A stack
    /// that is gone, or Docker not answering, fails the run (nothing silently left out).
    pub(super) async fn plan(s: &ResticSvc, job: &BackupJob, started_ms: u64) -> Result<AppRun, String> {
        let apps: Vec<&AppBackup> = job
            .sources
            .iter()
            .filter_map(|s| if let BackupSource::App(a) = s { Some(a) } else { None })
            .collect();
        let mut run = AppRun {
            started_ms,
            excludes: job.excludes.clone(),
            ..Default::default()
        };
        if apps.is_empty() {
            return Ok(run);
        }
        let d = docker_of(s).ok_or("Docker is not managed by this rynas: the job's apps cannot be backed up")?;
        run.root = d.root.clone();
        let seen = d.containers().await.map_err(|e| format!("Docker does not answer: {}", e.2))?;
        let (vols, cat) = tokio::join!(volume_points(&d), catalog_of(&d));
        let shares = share_paths(s);
        let snapshots = job.use_snapshot && !s.dry;
        for a in apps {
            let info = read_stack(&d, &a.stack, &seen, &vols, cat.as_deref()).await?;
            let Some(dir) = info.stack_dir.clone() else {
                return Err(format!(
                    "app {}: no stack folder rynas knows for it (is the stack still there? a project made elsewhere is backed up through its folders)",
                    a.stack
                ));
            };
            for v in &info.missing_volumes {
                run.warnings.push(format!("app {}: named volume {v} does not exist yet, nothing to read", a.stack));
            }
            let (folders, skipped) = rynas_backup::apps::classify(a, &dir, &info.mounts, &shares, &info.cache_paths);
            let absent = check_folders(&run.root, &a.stack, &dir, &folders, &mut run.warnings).await?;
            let mut volume_reads = Vec::new();
            for f in &folders {
                let AppFolderRole::Volume { name } = &f.role else { continue };
                if absent.contains(&f.path) {
                    continue;
                }
                let p = real_of(&run.root, &f.path);
                let sub = tokio::task::spawn_blocking(move || {
                    (rynas_docker::stacks::is_subvolume(FsPath::new(&p)), holding_subvolume(&p))
                })
                .await
                .map_err(|e| e.to_string())?;
                match (a.mode, sub) {
                    // its own subvolume: the run snapshots it like any folder
                    (_, (true, _)) => {}
                    // stopped while it is read
                    (AppMode::Stop, _) => {}
                    (_, (false, Some((root, rel)))) if snapshots => volume_reads.push(VolumeRead {
                        path: f.path.clone(),
                        root,
                        rel,
                    }),
                    _ => run.warnings.push(format!(
                        "app {}: named volume {name} is read while the app runs (no snapshot of the folder holding it): a database in it may not restore cleanly, add a dump or use mode stop",
                        a.stack
                    )),
                }
            }
            let images = pinned_images(&d, &info).await;
            run.apps.push(PlannedApp {
                app: a.clone(),
                stack_dir: dir,
                compose_file: info.compose_file.clone(),
                catalog: info.catalog.clone(),
                folders,
                skipped,
                images,
                start_order: info.start_order.clone(),
                volume_reads,
                staging: None,
                before_ran: false,
                dumps: Vec::new(),
                volumes: info.volumes.clone(),
                absent,
            });
        }
        let mut claimed: Vec<String> = run.folder_paths();
        claimed.extend(run.apps.iter().flat_map(|a| a.volume_reads.iter().map(|v| v.path.clone())));
        CLAIMED.lock().unwrap().get_or_insert_with(HashMap::new).insert(job.name.clone(), claimed);
        Ok(run)
    }

    /// The folders the apps read that join the run's sources (their stack folders, outside
    /// folders, and the named volumes not read through a snapshot of their subvolume).
    /// Below a dry root: none, they are read below it through [`AppRun::sources`].
    pub(super) fn paths(&self) -> Vec<String> {
        if is_dry(&self.root) {
            return Vec::new();
        }
        self.folder_paths()
    }

    /// The apps' own exclude patterns for `path`, one of [`AppRun::paths`] (added to the
    /// job's; empty for any other source). Several apps sharing a folder: all of theirs.
    pub(super) fn excludes_of(&self, path: &str) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for a in &self.apps {
            if a.folders.iter().any(|f| f.path == path) && !a.volume_reads.iter().any(|v| v.path == path) {
                for e in &a.app.excludes {
                    if !out.contains(e) {
                        out.push(e.clone());
                    }
                }
            }
        }
        out
    }

    /// The folders of [`AppRun::paths`], wherever the system's files are.
    fn folder_paths(&self) -> Vec<String> {
        self.apps
            .iter()
            .flat_map(|a| {
                a.folders
                    .iter()
                    .filter(|f| !a.volume_reads.iter().any(|v| v.path == f.path) && !a.absent.contains(&f.path))
                    .map(|f| f.path.clone())
            })
            .collect()
    }

    /// The stacks the run stops while their folders are frozen (mode `stop`).
    pub(super) fn stop_stacks(&self) -> Vec<String> {
        self.apps.iter().filter(|a| a.app.mode == AppMode::Stop).map(|a| a.app.stack.clone()).collect()
    }

    /// Before the stop and the snapshots: per app its staging folder (recorded in
    /// `RunState::app_staging` before it exists), the `before_backup` hooks
    /// ([`super::hooks::run_hooks`]), the dumps ([`super::hooks::run_dumps`]) into the staging
    /// folder, and its manifest; then the snapshots of the subvolumes holding named volumes.
    /// An essential hook or a dump that fails fails the run (the `after_backup` hooks with
    /// `always` still run).
    pub(super) async fn before(
        &mut self,
        s: &ResticSvc,
        job: &BackupJob,
        ctx: &TaskCtx,
        warnings: &mut Vec<String>,
    ) -> Result<(), String> {
        for w in self.warnings.drain(..) {
            ctx.log(&format!("warning: {w}"));
            warnings.push(w);
        }
        let state_dir = s.prot.state_dir.clone();
        for a in &mut self.apps {
            let staging = staging_path(&self.root, &a.stack_dir, &job.name, &a.app.stack);
            // recorded before it exists: rynasd removes it at its start if it dies
            super::record_run(&state_dir, &job.name, |r| r.app_staging.push(staging.display().to_string()));
            let p = staging.clone();
            tokio::task::spawn_blocking(move || make_staging(&p))
                .await
                .map_err(|e| e.to_string())?
                .map_err(|e| format!("app {}: staging folder {}: {e}", a.app.stack, staging.display()))?;
            a.staging = Some(staging.clone());
            // recorded before the first before-hook: a rynasd that dies now runs the `always`
            // after-hooks at its start
            if let Some(owed) = super::hooks::owed_after_hooks(&a.app) {
                super::record_run(&state_dir, &job.name, |r| r.owed_hooks.push(owed));
            }
            super::hooks::before_hooks(a, &job.name, ctx, warnings).await?;
            a.dumps = super::hooks::run_dumps(&a.app, &a.folders, &staging, &self.root, ctx).await?;
            let m = manifest(a, self.started_ms);
            let text = serde_json::to_vec_pretty(&m).map_err(|e| e.to_string())?;
            std::fs::write(staging.join(APP_MANIFEST), text)
                .map_err(|e| format!("app {}: manifest: {e}", a.app.stack))?;
            ctx.log(&format!("app {}: manifest written ({} dumps)", a.app.stack, a.dumps.len()));
        }
        let roots: BTreeSet<String> =
            self.apps.iter().flat_map(|a| a.volume_reads.iter().map(|v| v.root.clone())).collect();
        for (k, root) in roots.into_iter().enumerate() {
            let n = VOLUME_SNAPSHOT_BASE + k;
            if let Some(planned) = super::planned_snapshot(&root, &job.name, n) {
                super::record_run(&state_dir, &job.name, |r| r.temp_snapshots.push(planned.display().to_string()));
            }
            let (r, j) = (root.clone(), job.name.clone());
            match tokio::task::spawn_blocking(move || super::snapshot_of(&r, &j, n)).await {
                Ok(Ok(Some(t))) => {
                    ctx.log(&format!("read-only snapshot of {root} (named volumes)"));
                    self.volume_snaps.insert(root, t.parent.join(&t.name).display().to_string());
                    self.snaps.push(t);
                }
                other => {
                    let why = match other {
                        Ok(Err(e)) => e.to_string(),
                        Err(e) => e.to_string(),
                        _ => "not a btrfs subvolume".into(),
                    };
                    let w = format!("{root}: no snapshot ({why}): its named volumes are read while their apps run");
                    ctx.log(&format!("warning: {w}"));
                    warnings.push(w);
                }
            }
        }
        Ok(())
    }

    /// The staging folders, each recorded as `/rynas-apps/<stack>`, and the named volumes
    /// read from the snapshot of their subvolume (live when it could not be made).
    pub(super) fn sources(&self) -> Vec<WorkerSource> {
        let mut out: Vec<WorkerSource> = self
            .apps
            .iter()
            .filter_map(|a| {
                a.staging.as_ref().map(|p| WorkerSource {
                    read: p.display().to_string(),
                    as_path: app_path(&a.app.stack),
                    excludes: Vec::new(),
                    ignore_ctime: false,
                })
            })
            .collect();
        if is_dry(&self.root) {
            // below a dry root: each folder read there, recorded at its system path
            for a in &self.apps {
                let mut ex = self.excludes.clone();
                ex.extend(a.app.excludes.iter().cloned());
                for f in a
                    .folders
                    .iter()
                    .filter(|f| !a.volume_reads.iter().any(|v| v.path == f.path) && !a.absent.contains(&f.path))
                {
                    let read = real_of(&self.root, &f.path);
                    out.push(WorkerSource {
                        excludes: super::anchored_to(&ex, &f.path, &read),
                        read,
                        as_path: f.path.clone(),
                        ignore_ctime: false,
                    });
                }
            }
        }
        for a in &self.apps {
            let mut ex = self.excludes.clone();
            ex.extend(a.app.excludes.iter().cloned());
            for v in &a.volume_reads {
                let read = match self.volume_snaps.get(&v.root) {
                    Some(snap) => format!("{snap}/{}", v.rel),
                    None => v.path.clone(),
                };
                out.push(WorkerSource {
                    excludes: super::anchored_to(&ex, &v.path, &read),
                    read,
                    as_path: v.path.clone(),
                    ignore_ctime: false,
                });
            }
        }
        out
    }

    /// After the backup: the `after_backup` hooks of the apps whose `before_backup` hooks
    /// began, by their condition ([`super::hooks::after_hooks`]: after a failure only
    /// `always`); an essential one that fails turns a success into a failure.
    /// Then the snapshots of the named volumes' subvolumes and the staging folders are
    /// removed. Answers the run's result.
    pub(super) async fn after(
        &mut self,
        s: &ResticSvc,
        job: &BackupJob,
        result: Result<(), String>,
        ctx: &TaskCtx,
        warnings: &mut Vec<String>,
    ) -> Result<(), String> {
        let result = super::hooks::after_hooks(&self.apps, &job.name, result, ctx, warnings).await;
        super::record_run(&s.prot.state_dir, &job.name, |r| r.owed_hooks.clear());
        let snaps = std::mem::take(&mut self.snaps);
        super::drop_snapshots(&snaps, ctx);
        self.volume_snaps.clear();
        let staging: Vec<String> =
            self.apps.iter_mut().filter_map(|a| a.staging.take()).map(|p| p.display().to_string()).collect();
        if !staging.is_empty() {
            let mut log = Vec::new();
            remove_staging(&job.name, &staging, &mut log);
            for l in log.iter().filter(|l| l.contains("not removed")) {
                ctx.log(&format!("warning: {l}"));
            }
            super::record_run(&s.prot.state_dir, &job.name, |r| r.app_staging.retain(|p| !staging.contains(p)));
        }
        result
    }
}

/// An app's `app.json` for this run.
fn manifest(a: &PlannedApp, started_ms: u64) -> AppManifest {
    AppManifest {
        format: APP_FORMAT,
        stack: a.app.stack.clone(),
        created_ms: started_ms,
        hostname: super::hostname(),
        rynas_version: env!("CARGO_PKG_VERSION").to_string(),
        run_tag: run_tag(started_ms),
        stack_dir: a.stack_dir.clone(),
        compose_file: a.compose_file.clone(),
        catalog: a.catalog.clone(),
        backup: a.app.clone(),
        folders: a.folders.clone(),
        skipped: a.skipped.clone(),
        dumps: a.dumps.clone(),
        images: a.images.clone(),
        start_order: a.start_order.clone(),
        volumes: a
            .volumes
            .iter()
            .filter(|(n, _)| a.folders.iter().any(|f| matches!(&f.role, AppFolderRole::Volume { name } if name == *n)))
            .map(|(n, v)| (n.clone(), v.clone()))
            .collect(),
        absent: a.absent.clone(),
    }
}

/// Removes staging folders of `job` (and its `apps-<job>` folder once empty).
fn remove_staging(job: &str, staging: &[String], log: &mut Vec<String>) {
    recover(job, staging, log);
    for p in staging {
        if let Some(parent) = FsPath::new(p).parent() {
            let _ = std::fs::remove_dir(parent);
        }
    }
}

/// Removes the staging folders a run cut short left (`RunState::app_staging`), only when
/// they are a staging folder of that job. The lines say what was done.
pub(super) fn recover(job: &str, staging: &[String], log: &mut Vec<String>) {
    for p in staging {
        let path = std::path::Path::new(p);
        if !is_app_staging(path, job) {
            log.push(format!("{job}: {p} is not a staging folder of the job, left alone"));
            continue;
        }
        if std::fs::symlink_metadata(path).is_err() {
            continue;
        }
        match std::fs::remove_dir_all(path) {
            Ok(()) => log.push(format!("{job}: staging folder {p} removed")),
            Err(e) => log.push(format!("{job}: staging folder {p} not removed: {e}")),
        }
    }
}

/// `<anything>/.rynas-backup/apps-<job>/<stack>`, absolute, without `..`.
fn is_app_staging(p: &std::path::Path, job: &str) -> bool {
    use std::path::Component;
    if !p.is_absolute() || p.components().any(|c| matches!(c, Component::ParentDir | Component::CurDir)) {
        return false;
    }
    let mut it = p.components().rev();
    let (Some(Component::Normal(stack)), Some(Component::Normal(dir)), Some(Component::Normal(root))) =
        (it.next(), it.next(), it.next())
    else {
        return false;
    };
    root == ".rynas-backup" && dir.to_str() == Some(&format!("apps-{job}")) && !stack.is_empty()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_staging_folders_of_the_job_are_removed() {
        assert!(is_app_staging(std::path::Path::new("/vol1/.rynas-backup/apps-docs/immich"), "docs"));
        assert!(!is_app_staging(std::path::Path::new("/vol1/.rynas-backup/apps-other/immich"), "docs"));
        assert!(!is_app_staging(std::path::Path::new("/vol1/docker/stacks/immich"), "docs"));
        assert!(!is_app_staging(std::path::Path::new("/vol1/.rynas-backup/apps-docs/../x"), "docs"));
        assert!(!is_app_staging(std::path::Path::new("vol1/.rynas-backup/apps-docs/immich"), "docs"));
    }

    #[test]
    fn env_folders_map_to_the_host() {
        assert_eq!(host_folder("./cache", "/vol1/docker/stacks/a").as_deref(), Some("/vol1/docker/stacks/a/cache"));
        assert_eq!(host_folder("cache/", "/vol1/docker/stacks/a/").as_deref(), Some("/vol1/docker/stacks/a/cache"));
        assert_eq!(host_folder("/ssd/a/cache/", "/x").as_deref(), Some("/ssd/a/cache"));
        assert_eq!(host_folder("../escape", "/x"), None);
        assert_eq!(host_folder(" ", "/x"), None);
    }

    fn planned(stack: &str, dir: &str) -> PlannedApp {
        let app = AppBackup::new(stack);
        let mounts = vec![
            StackMount::Bind {
                source: "/ssd/x".into(),
                mount: rynas_api_types::backup::AppMount { service: "db".into(), target: "/db".into(), read_only: false },
            },
            StackMount::Volume {
                name: format!("{stack}_data"),
                data: format!("/vol1/docker/engine/volumes/{stack}_data/_data"),
                mount: rynas_api_types::backup::AppMount { service: "db".into(), target: "/v".into(), read_only: false },
            },
        ];
        let (folders, skipped) = rynas_backup::apps::classify(&app, dir, &mounts, &[], &[]);
        PlannedApp {
            app,
            stack_dir: dir.into(),
            compose_file: "compose.yaml".into(),
            catalog: Some(CatalogRef { app: stack.into(), version: "1.0.0".into() }),
            folders,
            skipped,
            images: [("db".to_string(), "postgres:16@sha256:ab".to_string())].into(),
            start_order: vec!["db".into(), "app".into()],
            volume_reads: vec![VolumeRead {
                path: format!("/vol1/docker/engine/volumes/{stack}_data/_data"),
                root: "/vol1/docker/engine".into(),
                rel: format!("volumes/{stack}_data/_data"),
            }],
            staging: None,
            before_ran: false,
            dumps: Vec::new(),
            volumes: [(format!("{stack}_data"), AppVolume { key: "data".into(), external: false })].into(),
            absent: Vec::new(),
        }
    }

    #[test]
    fn a_run_reads_folders_volumes_and_the_staging_folder() {
        let mut run = AppRun {
            apps: vec![planned("immich", "/vol1/docker/stacks/immich")],
            started_ms: 42,
            excludes: vec!["/vol1/docker/engine/volumes/immich_data/_data/tmp".into()],
            ..Default::default()
        };
        run.apps[0].app.excludes = vec!["*.log".into()];
        // the volume read through the snapshot is not a plain path of the run
        assert_eq!(run.paths(), ["/vol1/docker/stacks/immich", "/ssd/x"]);
        assert!(run.stop_stacks().is_empty());
        run.apps[0].staging = Some("/vol1/.rynas-backup/apps-j/immich".into());
        let live = run.sources();
        assert_eq!(live[0].as_path, "/rynas-apps/immich");
        assert_eq!(live[1].read, live[1].as_path, "no snapshot made: read live");
        run.volume_snaps.insert("/vol1/docker/engine".into(), "/vol1/docker/.rynas-backup/j-100000".into());
        let src = run.sources();
        assert_eq!(src[1].read, "/vol1/docker/.rynas-backup/j-100000/volumes/immich_data/_data");
        assert_eq!(src[1].as_path, "/vol1/docker/engine/volumes/immich_data/_data");
        assert_eq!(src[1].excludes, ["/vol1/docker/.rynas-backup/j-100000/volumes/immich_data/_data/tmp", "*.log"]);
        assert_eq!(run.clone().apps.len(), 1);

        let m = manifest(&run.apps[0], 42);
        assert_eq!((m.format, m.run_tag.as_str(), m.created_ms), (APP_FORMAT, "rynas-run:42", 42));
        assert_eq!(m.folders.len(), 3);
        assert_eq!(m.images["db"], "postgres:16@sha256:ab");
        // the volumes' compose keys travel with the manifest (a restore under another name
        // renames them); a declaration of a volume the run does not read is left out
        assert_eq!(m.volumes["immich_data"], AppVolume { key: "data".into(), external: false });
        let mut extra = run.apps[0].clone();
        extra.volumes.insert("unread".into(), AppVolume { key: "u".into(), external: true });
        assert!(!manifest(&extra, 42).volumes.contains_key("unread"));
        let back: AppManifest = serde_json::from_slice(&serde_json::to_vec(&m).unwrap()).unwrap();
        assert_eq!(back, m);
    }

    #[test]
    fn an_apps_excludes_reach_its_folders() {
        let mut run = AppRun {
            apps: vec![planned("immich", "/vol1/docker/stacks/immich"), planned("other", "/vol1/docker/stacks/other")],
            ..Default::default()
        };
        run.apps[0].app.excludes = vec!["*.log".into(), "/ssd/x/cache".into()];
        run.apps[1].app.excludes = vec!["*.tmp".into()];
        // its stack folder and its outside folder: its own patterns, not the other app's
        assert_eq!(run.excludes_of("/vol1/docker/stacks/immich"), ["*.log", "/ssd/x/cache"]);
        assert_eq!(run.excludes_of("/vol1/docker/stacks/other"), ["*.tmp"]);
        // a folder both apps read: both, once each
        assert_eq!(run.excludes_of("/ssd/x"), ["*.log", "/ssd/x/cache", "*.tmp"]);
        // a volume read through the snapshot gets them in its own source, a job's folder none
        assert!(run.excludes_of("/vol1/docker/engine/volumes/immich_data/_data").is_empty());
        assert!(run.excludes_of("/vol1/share").is_empty());
    }

    #[test]
    fn staging_folders_are_made_safely_and_removed() {
        let d = tempfile::tempdir().unwrap();
        let vol = d.path().join("vol1");
        std::fs::create_dir(&vol).unwrap();
        let p = vol.join(".rynas-backup").join("apps-docs").join("immich");
        make_staging(&p).unwrap();
        std::fs::create_dir_all(p.join("dumps/db")).unwrap();
        std::fs::write(p.join("dumps/db/x.pgdump"), "x").unwrap();
        // a leftover is replaced by an empty folder
        make_staging(&p).unwrap();
        assert_eq!(std::fs::read_dir(&p).unwrap().count(), 0);
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(&p).unwrap().permissions().mode() & 0o777, 0o700);
        // a link planted in the chain is refused
        let other = d.path().join("vol2");
        std::fs::create_dir_all(other.join("elsewhere")).unwrap();
        std::os::unix::fs::symlink(other.join("elsewhere"), other.join(".rynas-backup")).unwrap();
        assert!(make_staging(&other.join(".rynas-backup/apps-docs/immich")).is_err());
        assert!(!other.join("elsewhere/apps-docs").exists());

        let mut log = Vec::new();
        remove_staging("docs", &[p.display().to_string()], &mut log);
        assert!(!p.exists() && !p.parent().unwrap().exists(), "{log:?}");
        // a run killed in the middle: the start-up recovery removes it the same way
        make_staging(&p).unwrap();
        let mut log = Vec::new();
        recover("docs", &[p.display().to_string()], &mut log);
        assert!(!p.exists(), "{log:?}");
    }

    #[test]
    fn named_volumes_outside_a_subvolume_have_no_holder() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("engine/volumes/x/_data");
        std::fs::create_dir_all(&p).unwrap();
        assert_eq!(holding_subvolume(&p.display().to_string()), None);
        assert_eq!(holding_subvolume("/vol1"), None);
    }


    #[test]
    fn dry_root_paths_map_back_to_system_paths() {
        let root = FsPath::new("/srv/state/dry-root");
        assert!(!is_dry(FsPath::new("/")) && !is_dry(FsPath::new("")) && is_dry(root));
        assert_eq!(to_host(root, "/srv/state/dry-root/volume1/docker/stacks/media/config"), "/volume1/docker/stacks/media/config");
        assert_eq!(to_host(FsPath::new("/srv/state/dry-root/"), "/srv/state/dry-root"), "/");
        // a sibling with the same prefix, or a path outside the root, is left alone
        assert_eq!(to_host(root, "/srv/state/dry-root2/x"), "/srv/state/dry-root2/x");
        assert_eq!(to_host(root, "/ssd/media"), "/ssd/media");
        assert_eq!(to_host(FsPath::new("/"), "/volume1/x"), "/volume1/x");
        assert_eq!(real_of(root, "/volume1/x"), "/srv/state/dry-root/volume1/x");
        assert_eq!(real_of(FsPath::new("/"), "/volume1/x"), "/volume1/x");

        // the media stack's `./config` bind, as compose reports it below the dry root, is
        // inside the stack folder (no outside folder)
        let source = to_host(root, "/srv/state/dry-root/volume1/docker/stacks/media/config");
        let mounts = vec![StackMount::Bind {
            source,
            mount: rynas_api_types::backup::AppMount { service: "media".into(), target: "/config".into(), read_only: false },
        }];
        let (folders, skipped) =
            rynas_backup::apps::classify(&AppBackup::new("media"), "/volume1/docker/stacks/media", &mounts, &[], &[]);
        assert_eq!(folders.len(), 1, "{folders:?}");
        assert_eq!(folders[0].role, AppFolderRole::Stack);
        assert_eq!(folders[0].path, "/volume1/docker/stacks/media");
        assert!(skipped.is_empty(), "{skipped:?}");
    }

    #[test]
    fn below_a_dry_root_staging_and_folders_are_below_it() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().join("dry-root");
        std::fs::create_dir_all(root.join("volume1/docker/stacks/media")).unwrap();
        let staging = staging_path(&root, "/volume1/docker/stacks/media", "apps", "media");
        assert_eq!(staging, root.join("volume1/.rynas-backup/apps-apps/media"));
        make_staging(&staging).unwrap();
        assert!(staging.is_dir());

        let mut run = AppRun {
            apps: vec![planned("media", "/volume1/docker/stacks/media")],
            excludes: vec!["/volume1/docker/stacks/media/cache".into()],
            root: root.clone(),
            ..Default::default()
        };
        run.apps[0].volume_reads.clear();
        run.apps[0].staging = Some(staging.clone());
        // nothing for the generic sources: every folder is read below the root
        assert!(run.paths().is_empty());
        let src = run.sources();
        let r = root.display().to_string();
        assert_eq!(src[0].read, staging.display().to_string());
        assert_eq!(src[0].as_path, "/rynas-apps/media");
        assert_eq!(src[1].read, format!("{r}/volume1/docker/stacks/media"));
        assert_eq!(src[1].as_path, "/volume1/docker/stacks/media");
        assert_eq!(src[1].excludes, [format!("{r}/volume1/docker/stacks/media/cache")]);
        assert_eq!(src[2].as_path, "/ssd/x");
        assert_eq!(src[2].read, format!("{r}/ssd/x"));
        assert_eq!(src.iter().filter(|s| s.as_path.ends_with("_data")).count(), 1);
        assert_eq!(run.folder_paths().len(), 3);

        let mut log = Vec::new();
        remove_staging("apps", &[staging.display().to_string()], &mut log);
        assert!(!staging.exists(), "{log:?}");
    }

    #[tokio::test]
    async fn a_missing_folder_is_skipped_and_a_missing_stack_folder_fails() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().join("dry-root");
        let dir = "/volume1/docker/stacks/media";
        std::fs::create_dir_all(root.join("volume1/docker/stacks/media")).unwrap();
        std::fs::create_dir_all(root.join("vol1/docker/engine/volumes/media_data/_data")).unwrap();
        // /ssd/x (an outside folder) does not exist below the root
        let mut run = AppRun { apps: vec![planned("media", dir)], root: root.clone(), ..Default::default() };
        run.apps[0].volume_reads.clear();
        let folders = run.apps[0].folders.clone();
        let mut warnings = Vec::new();
        let absent = check_folders(&root, "media", dir, &folders, &mut warnings).await.unwrap();
        assert_eq!(warnings, ["app media: folder /ssd/x is missing, skipped"]);
        assert_eq!(absent, ["/ssd/x"]);
        run.apps[0].absent = absent;
        let src = run.sources();
        assert!(!src.iter().any(|s| s.as_path == "/ssd/x"), "{src:?}");
        assert!(src.iter().any(|s| s.as_path == dir));
        assert!(!run.folder_paths().contains(&"/ssd/x".to_string()));
        // still in the manifest's folders, named as absent: its version says why it is missing
        let m = manifest(&run.apps[0], 1);
        assert!(m.folders.iter().any(|f| f.path == "/ssd/x"));
        assert_eq!(m.absent, ["/ssd/x"]);
        // outside a dry root too: the folders' own paths
        let gone = root.join("nowhere").display().to_string();
        let mut f = folders.clone();
        f.retain(|f| f.role != AppFolderRole::Stack);
        f[0].path = gone.clone();
        let mut w = Vec::new();
        let live = check_folders(FsPath::new("/"), "media", &root.display().to_string(), &f, &mut w).await.unwrap();
        assert!(live.contains(&gone), "{live:?}");

        // the stack folder missing: a clear error, nothing skipped
        std::fs::remove_dir_all(root.join("volume1")).unwrap();
        let e = check_folders(&root, "media", dir, &folders, &mut Vec::new()).await.unwrap_err();
        assert_eq!(
            e,
            "app media: its stack folder /volume1/docker/stacks/media (compose file) is missing: the app cannot be backed up"
        );
    }
}
