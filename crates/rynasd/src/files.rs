//! The file manager (`/v1/files/...`, the routes of SynoFile under a new base).
//!
//! Every route that touches files runs in `rynas-files-worker`, started for the request
//! already switched to the user rynas-web names in `x-rynas-user` (groups, gid, uid,
//! `no_new_privs`, no capability): the kernel applies the user's permissions and POSIX
//! ACLs, as for SMB. An administrator's worker reads everything and writes over the mode
//! bits and ACLs of the shares and removable drives, under a Landlock ruleset that allows
//! writes there only ([`share_roots_of`], `rynas_files::caps`). The worker gets the request
//! and the context (user, shares, volumes, the connections the request names) as one JSON
//! line, then the body, and answers in the gateway form, streamed back as it comes — an
//! upload never sits whole in rynasd's memory, nor does a download.
//!
//! rynasd answers itself what belongs to the user's stores and to the transfer jobs:
//! `whoami`, `prefs`, `conns`, `conns/save|delete|order|key`, `jobs`, `jobs/new`,
//! `jobs/control`, `jobs/files`, `eject`, `mtp/disconnect`, `mtp/connect`, `devices/stream`, `health`.
//! Phones on USB are connections of
//! kind `mtp` ([`crate::mtp`]). Transfer jobs are rynas tasks (`files.copy`…), see
//! [`rynas_files::jobs::manager`]. A fork and exec per request costs about a millisecond
//! on the reference box (measured: see `docs/plugins/files.md`), so no worker is kept warm.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, OnceLock};
use std::task::{Context as TaskCx, Poll};
use std::time::Duration;

use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::{Request, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::any;
use futures_util::{Stream, StreamExt};
use rynas_api_types::error_codes;
use rynas_api_types::SharesConfig;
use rynas_files::Context;
// worker routes that change files (all POST); every other route only reads
use rynas_files::api::WRITING_ROUTES;
use rynas_files::identity::User;
use rynas_files::jobs::manager::{Config as JobsConfig, Control, Hooks, Info, JobTask, Manager, State as JobState};
use rynas_files::shares::Share;
use rynas_files::wire::{self, ApiError, WorkerRequest};
use rynas_services::SHARES_KEY;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdout};

use crate::ops::{Error, Ops, Res};

/// Largest body rynasd reads into memory for the routes it answers itself.
const MAX_OWN_BODY: usize = 4 << 20;

/// "Backups" in the file manager: the NAS backups' versions.
mod backups;
/// Largest response head a worker may write.
const MAX_HEAD: usize = 64 << 10;
/// How long a worker may take to start answering: the slowest reads (space analysis 40 s,
/// a search 60 s at most) fit. Uploads and saves also have to receive their body first.
const HEAD_DEADLINE: Duration = Duration::from_secs(120);
const UPLOAD_DEADLINE: Duration = Duration::from_secs(600);

pub struct Files {
    ops: Arc<Ops>,
    pub manager: Manager,
    worker: PathBuf,
    /// Root of the per-user thumbnail caches (`<root>/<uid>`).
    thumbs: PathBuf,
    /// Request workers running at once, all users (a grid of photos asks for dozens of
    /// thumbnails together; each worker counts against rynasd's cgroup limits). The
    /// others wait their turn.
    slots: Arc<tokio::sync::Semaphore>,
    /// The long scans ([`LONG_SCANS`]: a checksum, a comparison, a duplicate search) run in a
    /// pool of their own, so minutes of reading never take the slots of the listings and
    /// thumbnails: [`MAX_SCANS`] at once, one per user ([`Files::scanners`]).
    scans: Arc<tokio::sync::Semaphore>,
    /// The users with a long scan running.
    scanners: Arc<std::sync::Mutex<std::collections::HashSet<String>>>,
    /// Removable drives (see [`RemovableDrives`]).
    drives: Arc<dyn RemovableDrives>,
    /// Phones and other MTP devices on USB, shown as connections ([`crate::mtp`]).
    mtp: Option<Arc<crate::mtp::MtpSvc>>,
    /// The apps' data folders an administrator sees ([`app_shares`]).
    app_shares: std::sync::Mutex<AppShares>,
}

/// See [`Files::slots`].
const MAX_WORKERS: usize = 12;
/// See [`Files::scans`].
const MAX_SCANS: usize = 2;
/// How long a long scan waits for a place in its pool before it is refused as busy.
const SCAN_WAIT: Duration = Duration::from_secs(10);
/// Routes that read for minutes and answer with streamed progress (JSON lines).
const LONG_SCANS: &[&str] = &["checksum", "compare", "duplicates"];

/// A worker's place, given back when its answer ends: a slot of the shared pool, or one of
/// the long scans' pool with the user's mark.
// the fields are held, never read: dropping them gives the place back
#[allow(dead_code)]
enum Slot {
    Shared(tokio::sync::OwnedSemaphorePermit),
    Scan(tokio::sync::OwnedSemaphorePermit, ScanMark),
}

/// The user's mark in [`Files::scanners`], taken away when dropped.
struct ScanMark {
    scanners: Arc<std::sync::Mutex<std::collections::HashSet<String>>>,
    user: String,
}

impl Drop for ScanMark {
    fn drop(&mut self) {
        if let Ok(mut set) = self.scanners.lock() {
            set.remove(&self.user);
        }
    }
}

impl Files {
    /// The place a request's worker runs in ([`Slot`]): the long scans' pool, one per user, for
    /// [`LONG_SCANS`]; the shared pool for everything else.
    async fn slot(&self, route: &str, user: &str) -> Res<Slot> {
        let busy = |msg: &str| Error::new(StatusCode::SERVICE_UNAVAILABLE, error_codes::BUSY, msg.into());
        if !LONG_SCANS.contains(&route) {
            let permit = tokio::time::timeout(HEAD_DEADLINE, self.slots.clone().acquire_owned())
                .await
                .map_err(|_| busy("the file manager is busy: try again"))?
                .map_err(Error::internal)?;
            return Ok(Slot::Shared(permit));
        }
        let mark = {
            let mut set = self.scanners.lock().map_err(|_| Error::internal("scanners lock"))?;
            if !set.insert(user.to_string()) {
                return Err(busy("another long scan of yours is running: wait for it or stop it"));
            }
            ScanMark { scanners: self.scanners.clone(), user: user.to_string() }
        };
        let permit = tokio::time::timeout(SCAN_WAIT, self.scans.clone().acquire_owned())
            .await
            .map_err(|_| busy("other long scans are running: try again shortly"))?
            .map_err(Error::internal)?;
        Ok(Slot::Scan(permit, mark))
    }
}

impl Files {
    /// `state` = `/var/lib/rynas/files`, `cache` = `/var/cache/rynas/files`; `notifier` gets
    /// the notifications of the transfers that ran long (`files.job_*`).
    pub fn new(
        ops: Arc<Ops>,
        worker: PathBuf,
        state: &Path,
        cache: &Path,
        notifier: Arc<dyn rynas_notify::Notifier>,
    ) -> Self {
        rynas_files::store::init(state);
        rynas_files::conns::set_ssh(Box::new(WorkerSsh { worker: worker.clone() }));
        let manager_cell: Arc<OnceLock<Manager>> = Arc::new(OnceLock::new());
        let hooks = Arc::new(TaskHooks {
            tasks: ops.tasks.clone(),
            handle: tokio::runtime::Handle::current(),
            manager: manager_cell.clone(),
            ops: ops.clone(),
            notifier,
        });
        let manager = Manager::new(JobsConfig { worker: worker.clone(), journal: state.join("journal"), hooks });
        let _ = manager_cell.set(manager.clone());
        Self { ops, manager, worker, thumbs: cache.join("thumbs"), slots: Arc::new(tokio::sync::Semaphore::new(MAX_WORKERS)), scans: Arc::new(tokio::sync::Semaphore::new(MAX_SCANS)), scanners: Arc::default(), drives: Arc::new(NoDrives), mtp: None, app_shares: Default::default() }
    }

    /// Wires the removable-drives module (shares on removable drives, `eject`).
    pub fn with_drives(mut self, drives: Arc<dyn RemovableDrives>) -> Self {
        self.drives = drives;
        self
    }

    /// Wires the MTP devices: listed as connections, their brokers' sockets handed to the
    /// workers of requests that name them, for the users of the removable drives (the jobs'
    /// workers get theirs through [`link_jobs`]). At every change of the devices the jobs'
    /// manager hears which are ready: the clean-up of a job on a phone that was not plugged
    /// in runs once it is ([`Manager::devices_ready`]; nothing runs while nothing changes).
    pub fn with_mtp(mut self, mtp: Arc<crate::mtp::MtpSvc>) -> Self {
        let (manager, devices) = (self.manager.clone(), mtp.clone());
        tokio::spawn(async move {
            use tokio::sync::broadcast::error::RecvError;
            let mut rx = crate::mtp::changes();
            loop {
                match rx.recv().await {
                    Ok(()) | Err(RecvError::Lagged(_)) => {}
                    Err(RecvError::Closed) => break,
                }
                let ready: Vec<String> = devices.list().into_iter().filter(|d| d.state == crate::mtp::DevState::Ready).map(|d| d.id).collect();
                let m = manager.clone();
                let _ = tokio::task::spawn_blocking(move || m.devices_ready(&ready)).await;
            }
        });
        self.mtp = Some(mtp);
        self
    }

    /// Whether `w` may use the MTP devices (there are some here, and the removable drives'
    /// rule allows it).
    fn may_use_devices(&self, w: &Who) -> bool {
        self.mtp.is_some() && may_use_removable(&w.user, w.admin, self.drives.access_gid())
    }

    /// The devices `w` may use, as connections.
    fn devices(&self, w: &Who) -> Vec<rynas_files::conns::Conn> {
        match &self.mtp {
            Some(m) if self.may_use_devices(w) => m.conns(),
            _ => Vec::new(),
        }
    }

    /// The user's connections as the interface lists them (`{conns, key, devices}`), the
    /// devices they may use after their saved ones; `devices` holds every device they may
    /// use, ready or not (`state`: starting, ready, failed with an error code, disconnected),
    /// so that a phone still opening or one that could not be opened shows as such.
    fn conns_with_devices(&self, w: &Who, mut list: Value) -> Value {
        let devices = self.devices(w);
        if let Some(arr) = list.get_mut("conns").and_then(Value::as_array_mut) {
            arr.extend(devices.iter().map(|c| json!(c.public())));
        }
        if let (Some(m), Some(obj)) = (self.mtp.as_ref().filter(|_| self.may_use_devices(w)), list.as_object_mut()) {
            obj.insert("devices".into(), json!(m.list()));
        }
        list
    }
}

/// Registers the sockets of the jobs' workers to the MTP devices' brokers
/// ([`rynas_files::jobs::manager::set_links`], for the users of the removable drives). Called
/// before [`Files::new`]: its manager starts at once the clean-up of the jobs a restart cut
/// short, and one on a phone needs its broker ([`crate::mtp::MtpSvc::link_job`] waits for the
/// devices found at start).
pub fn link_jobs(mtp: Arc<crate::mtp::MtpSvc>, drives: Arc<dyn RemovableDrives>) {
    rynas_files::jobs::manager::set_links(Box::new(move |user, admin, remotes, cmd| mtp.link_job(remotes, may_use_removable(user, admin, drives.access_gid()), cmd)));
}

type FilesState = Option<Arc<Files>>;

pub fn router(st: FilesState) -> Router {
    Router::new().route("/v1/files/{*route}", any(dispatch)).with_state(st)
}

impl From<ApiError> for Error {
    fn from(e: ApiError) -> Self {
        let status = StatusCode::from_u16(e.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        let mut err = Error::new(status, e.code, e.message);
        if let Some(f) = e.field {
            err = err.field(f);
        }
        err
    }
}

fn unconfigured() -> Error {
    Error::new(StatusCode::SERVICE_UNAVAILABLE, error_codes::BACKEND_UNAVAILABLE, "the file manager is not enabled in this rynasd".into())
}

/// Runs `f` on a thread of its own (it may wait on a server or a worker for seconds: not on
/// rynasd's small blocking pool, guidelines S7).
async fn off_thread<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> Res<T> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    std::thread::Builder::new()
        .name("rynasd-files".into())
        .spawn(move || {
            let _ = tx.send(f());
        })
        .map_err(Error::internal)?;
    rx.await.map_err(Error::internal)
}

/// Who asks, and what they may see: the user's identity (passwd/group), whether an
/// administrator, the shares with their real paths, the volumes' names.
struct Who {
    user: User,
    admin: bool,
}

fn who(files: &Files, name: &str) -> Res<Who> {
    let user = rynas_files::identity::lookup(name).map_err(|e| Error::new(StatusCode::FORBIDDEN, error_codes::FORBIDDEN, format!("{name}: {e}")))?;
    if user.uid == 0 {
        return Err(Error::new(StatusCode::FORBIDDEN, error_codes::FORBIDDEN, "the file manager does not run as root".into()));
    }
    let admin = files.ops.admins.is_admin(name);
    Ok(Who { user, admin })
}

/// Whether `user` may see the mounted removable volumes: administrators, and the members of
/// the removable access group (the rule of the SMB share, `valid users = @group`). A gid of
/// `None` (no such group) leaves them to administrators.
fn may_use_removable(user: &User, admin: bool, access_gid: Option<u32>) -> bool {
    admin || access_gid.is_some_and(|g| user.gid == g || user.groups.contains(&g))
}

/// On a disk mounted read-only (an import) rynas cannot write the ACL of the share's matrix, so
/// the kernel does not hold back who the matrix leaves out: here it does. A missing folder (the
/// disk of an import is not mounted) is nobody's.
fn hidden_by_matrix(s: &rynas_api_types::Share, user: &User, admin: bool) -> bool {
    if !s.path.starts_with(&format!("{}/", rynas_api_types::imports::IMPORT_DIR)) {
        return false;
    }
    if !std::fs::symlink_metadata(&s.path).is_ok_and(|m| m.is_dir()) || rynas_services::host::waiting_import(&s.path) {
        return true;
    }
    let read_only = nix::sys::statvfs::statvfs(s.path.as_str())
        .is_ok_and(|v| v.flags().contains(nix::sys::statvfs::FsFlags::ST_RDONLY));
    if admin || !read_only || s.permissions.is_empty() {
        return false;
    }
    let groups = group_names(&std::fs::read_to_string("/etc/group").unwrap_or_default(), &user.groups, user.gid);
    !may_read(&s.permissions, &user.name, &groups)
}

fn may_read(perms: &[rynas_api_types::Permission], user: &str, groups: &[String]) -> bool {
    use rynas_api_types::EffectiveAccess as E;
    let e = rynas_services::perm::effective("", perms, rynas_services::perm::Principal::User(user), groups);
    matches!(e.access, E::Ro | E::Rw)
}

fn group_names(etc_group: &str, gids: &[u32], primary: u32) -> Vec<String> {
    etc_group
        .lines()
        .filter_map(|l| {
            let mut f = l.split(':');
            let (name, gid) = (f.next()?, f.nth(1)?.parse::<u32>().ok()?);
            (gid == primary || gids.contains(&gid)).then(|| name.to_string())
        })
        .collect()
}

/// The shares of the applied configuration (`shares` key) and the user's home, as the
/// worker sees them; the display names of their volumes. Mounted removable volumes only for
/// [`may_use_removable`].
fn shares_for(files: &Files, user: &User, admin: bool) -> Res<(Vec<Share>, BTreeMap<String, String>)> {
    let doc: SharesConfig = crate::services::from_value(files.ops.config.applied(SHARES_KEY)?)?;
    let mounts = std::fs::read_to_string("/proc/self/mounts").unwrap_or_default();
    let mut volumes = BTreeMap::new();
    let mut out: Vec<Share> = doc
        .shares
        .iter()
        .filter(|s| !s.path.is_empty() && !hidden_by_matrix(s, user, admin))
        .map(|s| {
            let path = PathBuf::from(&s.path);
            let mount = mount_of(&mounts, &path).unwrap_or_default();
            let volume = mount.to_string_lossy().into_owned();
            if !volume.is_empty() {
                let name = s.subvolume.as_ref().map(|sv| sv.volume.clone()).unwrap_or_else(|| default_volume_name(&mount));
                volumes.entry(volume.clone()).or_insert(name);
            }
            let drive = files.drives.drive_of(&mount);
            Share {
                name: s.name.clone(),
                removable: drive.is_some(),
                device: drive.as_ref().map(|d| d.id.clone()),
                device_name: drive.map(|d| d.name),
                path,
                volume,
                comment: s.description.clone(),
                // the same bins the cleanup task empties (smb.recycle-cleanup)
                recycle: s.smb.enabled && s.smb.recycle.enabled,
                hidden: !s.smb.browseable,
                encrypted: false,
                home: false,
                app: None,
                read_only: false,
                backup: None,
                holds_backup: None,
            }
        })
        .collect();
    // mounted removable volumes no share covers: one entry each, named after the mount point
    let removable = if may_use_removable(user, admin, files.drives.access_gid()) { files.drives.mounted() } else { Vec::new() };
    for v in removable {
        if out.iter().any(|s| v.mount_point.starts_with(&s.path) || s.path.starts_with(&v.mount_point)) {
            continue;
        }
        let base = v.mount_point.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        // `@…` is the apps' folder's (rynas_files::shares::APPS)
        if base.is_empty() || base.starts_with('.') || base.starts_with('@') {
            continue;
        }
        let mut name = base.clone();
        let mut n = 2;
        while out.iter().any(|s| s.name.eq_ignore_ascii_case(&name)) {
            name = format!("{base}-{n}");
            n += 1;
        }
        let volume = v.mount_point.to_string_lossy().into_owned();
        volumes.entry(volume.clone()).or_insert_with(|| if v.label.is_empty() { base.clone() } else { v.label.clone() });
        out.push(Share {
            name,
            path: v.mount_point,
            volume,
            removable: true,
            device: Some(v.drive.id),
            device_name: Some(v.drive.name),
            ..Default::default()
        });
    }
    out.sort_by_key(|s| s.name.to_lowercase());
    // the apps' data: administrators only, when the Docker setting shows it (rynasd decides,
    // not the interface: nobody else can name these folders)
    if admin {
        out.extend(app_shares(files));
    }
    // a home in the homes folder is named through a symbolic link (/srv/rynas/homes/<user> →
    // <volume>/homes/<user>): the share is its real folder, so that the worker's jail (which
    // never follows links) can open it and the volume is the right one
    let home = std::fs::canonicalize(&user.home).unwrap_or_else(|_| user.home.clone());
    if home.is_dir() && home != Path::new("/") && !out.iter().any(|s| s.name == rynas_files::shares::HOME) {
        let mount = mount_of(&mounts, &home).unwrap_or_default();
        let volume = mount.to_string_lossy().into_owned();
        if !volume.is_empty() {
            volumes.entry(volume.clone()).or_insert_with(|| default_volume_name(&mount));
        }
        // the bin of the SMB home folders, when it is on (the file manager deletes into it too)
        let recycle = doc.smb.homes.enabled && doc.smb.homes.recycle.enabled;
        out.insert(0, Share { name: rynas_files::shares::HOME.into(), path: home, volume, home: true, recycle, ..Default::default() });
    }
    // and the PCs' backups, read-only whoever asks (every share above, the home and the
    // apps' folders included, read-only too where it overlaps one)
    add_backup_shares(&mut out, admin, || files.ops.pc_backup.get().map(|pc| pc.snapshot_folders()).unwrap_or_default());
    Ok((out, volumes))
}

/// The apps' data folders an administrator sees in the file manager when the Docker setting
/// `files_app_data` is on (`@apps/<folder>`): every stack folder
/// (`<volume>/docker/stacks/<stack>`), and the folders the install wizard put on another
/// place (`<place>/docker/appdata/<stack>`, named `<stack> (<place>)`). Real folders only:
/// a link is never a root. Empty when the setting is off or Docker is not set up.
///
/// Every request of an administrator needs them (its context), a folder of photos dozens at
/// once: they are read once ([`AppShares`]) and again after [`APP_SHARES_TTL`], a change of
/// Docker (`docker_changed`: a stack installed or removed) or of its volume, never per request
/// (each reading parses every stack's compose file and lists `docker/appdata` on every volume).
fn app_shares(files: &Files) -> Vec<Share> {
    let Some(docker) = files.ops.docker.get() else { return Vec::new() };
    let settings = docker.settings();
    if !settings.files_app_data {
        return Vec::new();
    }
    // one reading at a time: the requests that come meanwhile wait for it and take it
    let mut cache = files.app_shares.lock().unwrap_or_else(|p| p.into_inner());
    let hints = cache.hints.get_or_insert_with(|| docker.subscribe_changes());
    let mut changed = false;
    while let Ok(_) | Err(tokio::sync::broadcast::error::TryRecvError::Lagged(_)) = hints.try_recv() {
        changed = true;
    }
    if !changed
        && let Some((volume, at)) = &cache.read
        && *volume == settings.volume
        && at.elapsed() < APP_SHARES_TTL
    {
        return cache.shares.clone();
    }
    let shares = read_app_shares(docker);
    cache.read = Some((settings.volume.clone(), std::time::Instant::now()));
    cache.shares = shares.clone();
    shares
}

/// How long [`app_shares`] keeps what it read when Docker says nothing changed (folders
/// made by hand, a volume mounted).
const APP_SHARES_TTL: Duration = Duration::from_secs(30);

/// What [`app_shares`] read last.
#[derive(Default)]
struct AppShares {
    /// Docker's change hints, taken on first use (Docker is set up after the file manager)
    hints: Option<tokio::sync::broadcast::Receiver<(&'static str, Arc<str>)>>,
    /// the Docker volume they were read for, and when
    read: Option<(Option<String>, std::time::Instant)>,
    shares: Vec<Share>,
}

/// The reading behind [`app_shares`].
fn read_app_shares(docker: &crate::docker::DockerSvc) -> Vec<Share> {
    let Some(layout) = docker.layout() else { return Vec::new() };
    let mut out = Vec::new();
    let stacks = rynas_docker::under(&docker.root, &layout.stacks());
    let (names, _) = docker.folders();
    for stack in &names {
        let path = stacks.join(stack);
        if !real_dir(&path) {
            continue;
        }
        let app = rynas_docker::stacks::find_compose(&path)
            .and_then(|f| std::fs::read_to_string(path.join(f)).ok())
            .and_then(|text| rynas_apps::render::installed_meta(&text).ok().flatten())
            .map(|m| m.app);
        out.push(Share {
            name: format!("{}/{stack}", rynas_files::shares::APPS),
            path,
            app: Some(rynas_files::shares::AppFolder { stack: stack.clone(), app }),
            ..Default::default()
        });
    }
    for (label, dir) in crate::places::host_places() {
        let base = rynas_docker::under(&docker.root, &format!("{dir}/docker/appdata"));
        let mut found: Vec<String> = std::fs::read_dir(&base).into_iter().flatten().flatten().filter_map(|e| e.file_name().to_str().map(str::to_string)).collect();
        found.sort();
        for stack in found {
            let path = base.join(&stack);
            if rynas_docker::stacks::check_name(&stack).is_err() || !real_dir(&path) {
                continue;
            }
            let app = out.iter().find(|s| s.app.as_ref().is_some_and(|a| a.stack == stack)).and_then(|s| s.app.as_ref()?.app.clone());
            out.push(Share {
                name: format!("{}/{stack} ({label})", rynas_files::shares::APPS),
                path,
                app: Some(rynas_files::shares::AppFolder { stack, app }),
                ..Default::default()
            });
        }
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

/// The PCs' backups in an administrator's file manager (`admin`; for anyone else nothing,
/// and the registry is not even asked): one read-only share `@backups/<device>` per PC
/// backup folder (device, path), so that no route and no job writes there and the request
/// workers never get the powers to write there ([`share_roots_of`], `job_spec`); real
/// folders only (a link is never a root, a folder that is not there is left out). A shared
/// folder that overlaps a PC's folder (an install from before rynas refused it,
/// `pc_backup::share_overlap`) turns read-only too, naming the PC (`Share::holds_backup`).
fn add_backup_shares(out: &mut Vec<Share>, admin: bool, folders: impl FnOnce() -> Vec<(String, String)>) {
    if !admin {
        return;
    }
    let folders = folders();
    let plain: Vec<(String, String)> = out.iter().map(|s| (s.name.clone(), s.path.to_string_lossy().into_owned())).collect();
    for (name, device) in crate::pc_backup::overlapping_shares(&folders, &plain) {
        if let Some(s) = out.iter_mut().find(|s| s.name == name) {
            s.read_only = true;
            s.holds_backup = Some(device);
        }
    }
    let mut backups: Vec<Share> = folders
        .into_iter()
        .filter(|(device, path)| !device.is_empty() && !device.contains('/') && Path::new(path).is_absolute() && real_dir(Path::new(path)))
        .map(|(device, path)| Share {
            name: format!("{}/{device}", rynas_files::shares::BACKUPS),
            path: PathBuf::from(path),
            read_only: true,
            backup: Some(device),
            ..Default::default()
        })
        .collect();
    backups.sort_by(|a, b| a.name.cmp(&b.name));
    out.extend(backups);
}

/// A folder itself, not a link to one.
fn real_dir(p: &Path) -> bool {
    std::fs::symlink_metadata(p).is_ok_and(|m| m.is_dir())
}

/// The PCs' backup folders an administrator's worker guards (`confine::set_guard`): real
/// path and identity of each, from the registry and one stat each. For anyone else nothing:
/// the folders are root's alone, the kernel keeps them.
fn pc_roots(ops: &Ops) -> Vec<rynas_files::confine::PcRoot> {
    let Some(pc) = ops.pc_backup.get() else { return Vec::new() };
    pc.snapshot_folders().into_iter().filter_map(|(_, p)| rynas_files::confine::PcRoot::of(Path::new(&p))).collect()
}


/// "/" for the system disk, else the mount point's last component ("/srv/vol1" → "vol1").
fn default_volume_name(mount: &Path) -> String {
    match mount.file_name() {
        Some(n) => n.to_string_lossy().into_owned(),
        None => "system".into(),
    }
}

/// The mount a path lives on: the longest mount point that holds it.
fn mount_of(mounts: &str, path: &Path) -> Option<PathBuf> {
    mounts
        .lines()
        .filter_map(|line| {
            let mut f = line.split(' ');
            let (_, point) = (f.next()?, f.next()?);
            let point = PathBuf::from(point.replace("\\040", " "));
            path.starts_with(&point).then_some(point)
        })
        .max_by_key(|p| p.as_os_str().len())
}

/// The seam to rynas's removable-drives module: which shares are on a removable drive, and
/// safe removal. The file manager does no detection nor unmounting of its own; until the
/// module is wired ([`Files::with_drives`]), [`NoDrives`] lists nothing and `eject` answers
/// 501 `not_available`.
pub trait RemovableDrives: Send + Sync {
    /// The removable drive holding `mount` (a mount point): its id (shares of one drive
    /// share it; what [`RemovableDrives::safely_remove`] takes) and its display name.
    fn drive_of(&self, mount: &Path) -> Option<Drive>;
    /// The mounted removable volumes: each is offered as a shared folder of its own (named
    /// after its mount point's last component) when no rynas share already covers it.
    fn mounted(&self) -> Vec<RemovableVolume> {
        Vec::new()
    }
    /// The access group of the removable settings (its gid): its members see the mounted
    /// volumes, as administrators do. `None` when the group does not exist.
    fn access_gid(&self) -> Option<u32> {
        None
    }
    /// Starts the safe removal of the drive (every volume unmounted, the drive powered off)
    /// as the user `who`; refusals (busy, unknown drive) keep their status and code.
    fn safely_remove(&self, who: &str, drive: &str) -> Res<()>;
}

/// A removable drive, as the file manager names it.
pub struct Drive {
    pub id: String,
    pub name: String,
}

/// A mounted removable volume.
pub struct RemovableVolume {
    pub mount_point: PathBuf,
    /// Volume label, empty when none.
    pub label: String,
    pub drive: Drive,
}

/// No removable-drives module.
pub struct NoDrives;

impl RemovableDrives for NoDrives {
    fn drive_of(&self, _: &Path) -> Option<Drive> {
        None
    }
    fn safely_remove(&self, _: &str, _: &str) -> Res<()> {
        Err(Error::new(StatusCode::NOT_IMPLEMENTED, error_codes::NOT_AVAILABLE, "removable drives are not managed by this rynasd".into()))
    }
}

/// The full context of a worker request.
fn context(files: &Files, w: &Who, conns: bool) -> Res<Context> {
    let (shares, volumes) = shares_for(files, &w.user, w.admin)?;
    let conns = if conns {
        let mut list: Vec<rynas_files::conns::Conn> = rynas_files::conns::load(&w.user.name).into_iter().map(|c| rynas_files::conns::with_user_key(&w.user.name, c)).collect();
        // a saved connection never stands for a device (saving one is refused); the devices
        // come from what is plugged in
        list.retain(|c| c.kind != rynas_files::conns::Kind::Mtp);
        list.extend(files.devices(w));
        list
    } else {
        Vec::new()
    };
    Ok(Context {
        user: w.user.clone(),
        admin: w.admin,
        shares,
        volumes,
        hostname: hostname(),
        conns,
        extra: Value::Null,
        thumbs: thumbs_dir(&files.thumbs, &w.user),
        pc_roots: w.admin.then(|| pc_roots(&files.ops)),
    })
}


/// The folders a request's worker may change over their owners: the app folder its `path`
/// or `dir` names (`/@apps/<folder>/…`), for an administrator whose context holds it (the
/// setting is on), on a route that writes ([`WRITING_ROUTES`], never GET or HEAD), and the
/// user's thumbnail cache beside it (the worker writes it). Empty otherwise: the worker runs
/// as the plain administrator's worker and reads only, so files a container wrote are
/// listed, previewed, thumbnailed and downloaded without any power over owners. A writing
/// request in an app folder where the kernel cannot fence the powers is refused with the
/// reason ([`rynas_files::landlock::app_powers_ready`]).
fn app_roots_of(ctx: &Context, method: &str, route: &str, query: &HashMap<String, String>) -> Res<Vec<PathBuf>> {
    if !ctx.admin || method != "POST" || !WRITING_ROUTES.contains(&route) {
        return Ok(Vec::new());
    }
    let mut roots = Vec::new();
    for key in ["path", "dir"] {
        let Some(vpath) = query.get(key) else { continue };
        if !rynas_files::shares::in_apps(vpath) {
            // a request about a share or a server too: no powers at all
            return Ok(Vec::new());
        }
        if let Ok(r) = rynas_files::shares::resolve(&ctx.shares, vpath)
            && r.share.app.is_some()
            && !roots.contains(&r.share.path)
        {
            roots.push(r.share.path.clone());
        }
    }
    if roots.is_empty() {
        return Ok(roots);
    }
    rynas_files::landlock::app_powers_ready().map_err(ApiError::read_only)?;
    if let Some(thumbs) = ctx.thumbs.as_ref().filter(|t| std::fs::symlink_metadata(t).is_ok_and(|m| m.is_dir())) {
        roots.push(thumbs.clone());
    }
    Ok(roots)
}

/// Where an administrator's request worker may write over the mode bits and ACLs
/// ([`rynas_files::caps::Powers::Admin`], fenced by Landlock): on a route that writes
/// ([`WRITING_ROUTES`], POST), the shared folder its `path` or `dir` names (a share, the
/// home, a removable drive — never an app's folder, which takes the apps' powers through
/// [`app_roots_of`]); on every route its thumbnail cache and its archive listing cache.
/// Reading routes get the powers too, with no share to write in: the listing's `writable`
/// flags then tell what the administrator may really do, and the interface stops hiding
/// Delete, Rename or Cut. `None` (no powers over owners) for anyone else, and for a request
/// that already has app roots.
fn share_roots_of(ctx: &Context, method: &str, route: &str, query: &HashMap<String, String>, app_roots: &[PathBuf]) -> Option<Vec<PathBuf>> {
    if !ctx.admin || !app_roots.is_empty() {
        return None;
    }
    let mut roots: Vec<PathBuf> = Vec::new();
    if method == "POST" && WRITING_ROUTES.contains(&route) {
        for key in ["path", "dir"] {
            let Some(vpath) = query.get(key) else { continue };
            if let Ok(r) = rynas_files::shares::resolve(&ctx.shares, vpath)
                // an app's folder takes the apps' powers ([`app_roots_of`]), never these
                && r.share.app.is_none()
                // a read-only share (a PC's backup) is never a place to write: the route is
                // refused before the worker (`refuse_read_only`), and should that check ever
                // miss, Landlock still keeps the worker from writing there
                && !r.share.read_only
                && !roots.contains(&r.share.path)
            {
                roots.push(r.share.path.clone());
            }
        }
    }
    roots.extend(ctx.thumbs.clone());
    roots.extend(rynas_files::archive::prepare_cache(ctx.user.uid, ctx.user.gid));
    Some(roots)
}

/// The user's thumbnail cache, made on first use: `<root>/<uid>`, owned by the user, 0700.
fn thumbs_dir(root: &Path, user: &User) -> Option<PathBuf> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt};
    let dir = root.join(user.uid.to_string());
    if let Ok(m) = std::fs::symlink_metadata(&dir) {
        return (m.is_dir() && (m.uid() == user.uid || !nix::unistd::Uid::effective().is_root())).then_some(dir);
    }
    std::fs::DirBuilder::new().recursive(true).mode(0o755).create(root).ok()?;
    std::fs::DirBuilder::new().mode(0o700).create(&dir).ok()?;
    if nix::unistd::Uid::effective().is_root() {
        std::os::unix::fs::lchown(&dir, Some(user.uid), Some(user.gid)).ok()?;
    }
    Some(dir)
}

fn hostname() -> String {
    std::fs::read_to_string("/proc/sys/kernel/hostname").map(|h| h.trim().to_string()).unwrap_or_default()
}

fn query_map(q: Option<&str>) -> HashMap<String, String> {
    q.map(wire::parse_query).unwrap_or_default()
}

/// Every `/v1/files/<route>`.
async fn dispatch(State(st): State<FilesState>, req: Request) -> Response {
    match handle(st, req).await {
        Ok(r) => r,
        Err(e) => e.into_response(),
    }
}

async fn handle(st: FilesState, req: Request) -> Res<Response> {
    let files = st.ok_or_else(unconfigured)?;
    let (parts, body) = req.into_parts();
    let route = parts.uri.path().strip_prefix("/v1/files/").unwrap_or_default().trim_matches('/').to_string();
    let query = query_map(parts.uri.query());
    if route == "health" {
        return Ok(json_response(&json!({ "version": rynas_files::VERSION, "worker": files.worker.is_file() })));
    }
    let user = crate::ops::user(&parts.headers)?;
    let f = files.clone();
    let name = user.clone();
    let w = off_thread(move || who(&f, &name)).await??;
    let method = parts.method.as_str().to_string();
    match route.as_str() {
        "whoami" => Ok(json_response(&whoami(&w))),
        "prefs" => {
            if parts.method == Method::POST {
                let body = own_body(body).await?;
                let value: Value = serde_json::from_slice(&body).map_err(|e| ApiError::new(400, format!("invalid request: {e}")).code(error_codes::INVALID_JSON))?;
                let name = w.user.name.clone();
                off_thread(move || rynas_files::store::write_prefs(&name, &value)).await?.map_err(|e| {
                    if e.kind() == std::io::ErrorKind::InvalidInput { Error::from(ApiError::new(413, t_prefs())) } else { Error::internal(e) }
                })?;
                Ok(json_response(&json!({ "ok": true })))
            } else {
                let name = w.user.name.clone();
                Ok(json_response(&off_thread(move || rynas_files::store::read_prefs(&name)).await?))
            }
        }
        "conns" if parts.method == Method::GET => {
            let f = files.clone();
            let list = off_thread(move || f.conns_with_devices(&w, rynas_files::conn_routes::list(&w.user.name))).await?;
            Ok(json_response(&list))
        }
        "conns" | "conns/save" | "conns/delete" | "conns/order" | "conns/key" => {
            let body = own_body(body).await?;
            let name = w.user.name.clone();
            let out = off_thread(move || {
                let r = wire::Request::in_memory(&method, &route, query, body.to_vec());
                let mut out = Vec::new();
                match rynas_files::conn_routes::conns(&r, &mut out, &name) {
                    Ok(()) => Ok(out),
                    Err(e) => Err(e),
                }
            })
            .await??;
            buffered_response(&out)
        }
        "mtp/disconnect" => {
            need_post(&parts.method)?;
            let body = own_body(body).await?;
            let id = serde_json::from_slice::<Value>(&body).ok().and_then(|v| v["id"].as_str().map(String::from)).unwrap_or_default();
            let mtp = files.mtp.clone().ok_or_else(|| Error::new(StatusCode::NOT_IMPLEMENTED, error_codes::NOT_AVAILABLE, "no USB devices here".into()))?;
            if !files.devices(&w).iter().any(|c| c.id == id) {
                return Err(Error::new(StatusCode::NOT_FOUND, error_codes::NOT_FOUND, "no such device".into()));
            }
            // the broker is every allowed user's: refused while any job, whoever's, goes
            // through the device (and only then: the caller's other jobs do not matter)
            let (m, dev) = (files.manager.clone(), id.clone());
            if off_thread(move || m.uses_conn(&dev)).await? {
                return Err(Error::new(StatusCode::CONFLICT, error_codes::BUSY, "transfers to or from the device are still running".into()));
            }
            mtp.disconnect(&id);
            tracing::info!("{} disconnected USB device {id}", w.user.name);
            Ok(json_response(&json!({ "ok": true })))
        }
        "mtp/connect" => {
            need_post(&parts.method)?;
            let body = own_body(body).await?;
            let id = serde_json::from_slice::<Value>(&body).ok().and_then(|v| v["id"].as_str().map(String::from)).unwrap_or_default();
            let mtp = files.mtp.clone().ok_or_else(|| Error::new(StatusCode::NOT_IMPLEMENTED, error_codes::NOT_AVAILABLE, "no USB devices here".into()))?;
            if !files.may_use_devices(&w) || !mtp.list().iter().any(|d| d.id == id) {
                return Err(Error::new(StatusCode::NOT_FOUND, error_codes::NOT_FOUND, "no such device".into()));
            }
            let dev = id.clone();
            if !off_thread(move || mtp.connect(&dev)).await? {
                return Err(Error::new(StatusCode::NOT_FOUND, error_codes::NOT_FOUND, "no such device".into()));
            }
            tracing::info!("{} connected USB device {id} again", w.user.name);
            Ok(json_response(&json!({ "ok": true })))
        }
        "devices/stream" => Ok(if files.may_use_devices(&w) {
            device_stream()
        } else {
            // nothing to follow for this user: an empty answer, not a stream left open
            let mut r = Response::new(Body::empty());
            *r.status_mut() = StatusCode::NO_CONTENT;
            r
        }),
        "jobs" => {
            let since = query.get("since").and_then(|s| s.parse().ok()).unwrap_or(0);
            let m = files.manager.clone();
            let name = w.user.name.clone();
            Ok(json_response(&off_thread(move || m.list(&name, since)).await?))
        }
        "jobs/files" => {
            let num = |k: &str| query.get(k).and_then(|s| s.parse::<u64>().ok()).unwrap_or(0);
            let (id, have, rev) = (num("id"), num("have") as usize, num("rev") as u32);
            let m = files.manager.clone();
            let name = w.user.name.clone();
            Ok(json_response(&off_thread(move || m.files(&name, id, have, rev)).await??))
        }
        "jobs/new" => {
            need_post(&parts.method)?;
            let body = own_body(body).await?;
            let job: rynas_files::api::NewJob = serde_json::from_slice(&body).map_err(|e| ApiError::new(400, format!("invalid request: {e}")).code(error_codes::INVALID_JSON))?;
            // a backup's version is brought back with "Restore to…", never copied by the worker
            if job.sources.iter().chain(&job.dest).any(|p| backups::at_versions(p)) {
                return Err(ApiError::read_only("backups are read-only: use Restore to… to bring items back").into());
            }
            let remote = job.sources.iter().chain(&job.dest).any(|p| rynas_files::conns::split(p).is_some());
            let f = files.clone();
            let answer = off_thread(move || -> Res<Value> {
                let ctx = context(&f, &w, remote)?;
                // the worker's final guard (the PCs' folders) is added by the manager when
                // the job starts (TaskHooks::pc_roots)
                let spec = rynas_files::api::job_spec(&ctx.shares, &ctx.conns, &job)?;
                if spec.op == rynas_files::jobs::protocol::Op::Perms && !w.admin {
                    return Err(ApiError::new(403, "only administrators change permissions").into());
                }
                // a job that changes an app's folder: only where the kernel can fence it
                if w.admin && !spec.app_roots.is_empty() {
                    rynas_files::landlock::app_powers_ready().map_err(ApiError::read_only)?;
                }
                let info = Info { sources: job.sources.clone(), dest: job.dest.clone(), permanent: job.permanent };
                Ok(f.manager.submit(w.user, w.admin, spec, info)?)
            })
            .await??;
            Ok(json_response(&answer))
        }
        "jobs/control" => {
            need_post(&parts.method)?;
            let body = own_body(body).await?;
            let mut c: Control = serde_json::from_slice(&body).map_err(|e| ApiError::new(400, format!("invalid request: {e}")).code(error_codes::INVALID_JSON))?;
            let m = files.manager.clone();
            let name = w.user.name.clone();
            c.who = Some((w.user, w.admin));
            Ok(json_response(&off_thread(move || m.control(&name, c)).await??))
        }
        "eject" => {
            need_post(&parts.method)?;
            // `{ "share": name }` (the interface) or `?path=/share`
            let body = own_body(body).await?;
            let named = serde_json::from_slice::<Value>(&body).ok().and_then(|v| v["share"].as_str().map(|s| format!("/{s}")));
            let f = files.clone();
            let share = named.or_else(|| query.get("path").cloned()).unwrap_or_default();
            off_thread(move || eject(&f, &w, &share)).await??;
            Ok(json_response(&json!({ "ok": true })))
        }
        "conns/test" => {
            let body = own_body(body).await?;
            let f = files.clone();
            let (ctx, w) = off_thread(move || -> Res<(Context, Who)> {
                let r = wire::Request::in_memory(&method, "conns/test", HashMap::new(), body.to_vec());
                let conn = rynas_files::conn_routes::test_conn(&r, &w.user.name)?;
                let mut ctx = context(&f, &w, false)?;
                ctx.conns = vec![conn];
                Ok((ctx, w))
            })
            .await??;
            let _ = w;
            let wr = WorkerRequest { method: "POST".into(), route: "conns/test".into(), query: HashMap::new(), length: 0, range: None, ctx };
            run_worker(&files, wr, Body::empty(), HEAD_DEADLINE, &[], None).await
        }
        // B6 (part 3): file history
        r if r == "versions" || r.starts_with("versions/") => versions_route(&files, w, &route, &query, &parts.method, body).await,
        // "Backups": the NAS backups' versions, read-only (docs/backup/plan.md "Browsing
        // backups (File and SMB)")
        r if r.starts_with("backups/") || backups::touches(&query) => {
            if !backups::is_route(r) {
                return Err(ApiError::read_only("backups are read-only: use Restore to… to bring items back").into());
            }
            backups::route(&files, w, r, &query, &parts.method, body).await
        }
        _ => {
            let probe = wire::Request::in_memory(&method, &route, query.clone(), Vec::new());
            let wants = rynas_files::conn_routes::wants_conns(&probe);
            let f = files.clone();
            let init = route == "init";
            let uploader = w.user.name.clone();
            let ctx = off_thread(move || -> Res<Context> {
                let mut ctx = context(&f, &w, wants)?;
                if init {
                    ctx.extra = json!({
                        "whoami": whoami(&w),
                        "prefs": rynas_files::store::read_prefs(&w.user.name),
                        "conns": f.conns_with_devices(&w, rynas_files::conn_routes::list(&w.user.name)),
                    });
                }
                Ok(ctx)
            })
            .await??;
            let length = parts.headers.get(header::CONTENT_LENGTH).and_then(|v| v.to_str().ok()).and_then(|v| v.parse::<u64>().ok());
            let (body, length) = match length {
                Some(n) => (body, n),
                None if parts.method == Method::GET || parts.method == Method::HEAD => (Body::empty(), 0),
                // no length (chunked): refused, never buffered — reading it whole here, before
                // a worker slot, let any signed-in user pile up 80 MiB per request in rynasd
                // (browsers always send Content-Length with a fetch body)
                None => return Err(ApiError::new(411, "Content-Length required").code(error_codes::BAD_REQUEST).into()),
            };
            let range = parts.headers.get(header::RANGE).and_then(|v| v.to_str().ok()).map(String::from);
            let deadline = if route == "upload" || route == "edit/save" { UPLOAD_DEADLINE } else { HEAD_DEADLINE };
            // a writing route in a read-only share (a PC's backup): refused before any worker
            rynas_files::api::refuse_read_only(&ctx.shares, &route, |k| query.get(k).cloned())?;
            let app_roots = app_roots_of(&ctx, method.as_str(), &route, &query)?;
            let share_roots = share_roots_of(&ctx, method.as_str(), &route, &query, &app_roots);
            // an upload into the RyNAS app's photos folder: the user's photo libraries rescan
            let photos = (route == "upload").then(|| query.get("dir").cloned()).flatten().map(|d| (uploader, d));
            let wr = WorkerRequest { method, route, query, length, range, ctx };
            let r = run_worker(&files, wr, body, deadline, &app_roots, share_roots.as_deref()).await;
            if let (Ok(resp), Some((user, dir))) = (&r, photos)
                && resp.status().is_success()
            {
                crate::photos::uploaded(&user, &dir);
            }
            r
        }
    }
}

/// The file manager's `stat` of `vpath` run as the user (what the kernel lets them see):
/// its JSON, or the worker's refusal as an error.
async fn stat_as(files: &Arc<Files>, w: &Who, vpath: &str) -> Res<Value> {
    let (f, who) = (files.clone(), Who { user: w.user.clone(), admin: w.admin });
    let ctx = off_thread(move || context(&f, &who, false)).await??;
    let query: HashMap<String, String> = [("path".to_string(), vpath.to_string())].into();
    let app_roots = app_roots_of(&ctx, "GET", "stat", &query)?;
    let share_roots = share_roots_of(&ctx, "GET", "stat", &query, &app_roots);
    let wr = WorkerRequest { method: "GET".into(), route: "stat".into(), query, length: 0, range: None, ctx };
    let resp = run_worker(files, wr, Body::empty(), HEAD_DEADLINE, &app_roots, share_roots.as_deref()).await?;
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20).await.map_err(Error::internal)?;
    let v: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    if !status.is_success() {
        let code = match status {
            StatusCode::NOT_FOUND => error_codes::NOT_FOUND,
            StatusCode::FORBIDDEN => error_codes::FORBIDDEN,
            _ => error_codes::BAD_REQUEST,
        };
        let msg = v["message"].as_str().or(v["error"].as_str()).unwrap_or("not readable").to_string();
        return Err(Error::new(status, code, msg));
    }
    Ok(v)
}

/// The item of a `versions…` route checked for the user: a file or folder of a shared
/// folder (not the share itself, an app's folder, a PC's backup, an archive's inside or a
/// remote connection) the user can read now, reached from its shared folder without a
/// symbolic link (the versions are looked up by that path as root). Also whether the user
/// may write the item.
async fn version_item(files: &Arc<Files>, w: &Who, vpath: &str) -> Res<(crate::restic_backup::history::Item, bool)> {
    versions_path_ok(vpath)?;
    let st = stat_as(files, w, vpath).await?;
    version_stat_ok(&st)?;
    let (f, who, vp) = (files.clone(), Who { user: w.user.clone(), admin: w.admin }, vpath.to_string());
    let (real, share_root) = off_thread(move || -> Res<(PathBuf, PathBuf)> {
        let ctx = context(&f, &who, false)?;
        let r = rynas_files::shares::resolve(&ctx.shares, &vp)?;
        if r.is_root() {
            return Err(Error::new(StatusCode::BAD_REQUEST, error_codes::INVALID_VALUE, "choose a file or folder inside the shared folder".into()));
        }
        no_link_on_the_way(&r.share.path, &r.rel)?;
        Ok((r.real, r.share.path.clone()))
    })
    .await??;
    let item = crate::restic_backup::history::Item {
        vpath: vpath.to_string(),
        real,
        share_root,
        dir: st["kind"].as_str() == Some("d"),
        size: st["size"].as_u64().unwrap_or(0),
        mtime_s: st["mtime"].as_i64().unwrap_or(0),
        admin: w.admin,
        user: w.user.name.clone(),
    };
    Ok((item, st["writable"].as_bool() == Some(true)))
}

/// A path whose versions may be asked for: of the NAS' shared folders (not a remote
/// connection, `/@apps`, `/@backups`), no NUL, not huge.
fn versions_path_ok(vpath: &str) -> Res<()> {
    let refuse = |m: &str| Error::new(StatusCode::BAD_REQUEST, error_codes::INVALID_VALUE, m.to_string());
    if vpath.is_empty() || vpath.contains('\0') || vpath.len() > 4096 || !vpath.starts_with('/') {
        return Err(refuse("invalid path"));
    }
    if rynas_files::conns::split(vpath).is_some() || vpath.trim_start_matches('/').starts_with('@') {
        return Err(refuse("no versions are kept here"));
    }
    Ok(())
}

/// The user's own `stat` of the item: a file or folder (not a link, not inside an archive)
/// they can read now.
fn version_stat_ok(st: &Value) -> Res<()> {
    let kind = st["kind"].as_str().unwrap_or_default();
    if !matches!(kind, "f" | "d") || st["archive"].as_bool() == Some(true) || !st["target"].is_null() {
        return Err(Error::new(StatusCode::BAD_REQUEST, error_codes::INVALID_VALUE, "versions are kept for files and folders, not links".into()));
    }
    if st["readable"].as_bool() != Some(true) {
        return Err(Error::new(StatusCode::FORBIDDEN, error_codes::FORBIDDEN, "you cannot read this item".into()));
    }
    Ok(())
}

/// Refuses an item reached through a symbolic link below its shared folder `root`: the
/// versions hold the literal path, so only that one is looked up.
fn no_link_on_the_way(root: &Path, rel: &Path) -> Res<()> {
    let mut p = root.to_path_buf();
    for c in rel.components() {
        match c {
            std::path::Component::Normal(_) => p.push(c),
            std::path::Component::CurDir => continue,
            _ => return Err(Error::new(StatusCode::BAD_REQUEST, error_codes::INVALID_VALUE, "invalid path".into())),
        }
        let m = std::fs::symlink_metadata(&p).map_err(|e| Error::new(StatusCode::NOT_FOUND, error_codes::NOT_FOUND, e.to_string()))?;
        if m.file_type().is_symlink() {
            return Err(Error::new(StatusCode::BAD_REQUEST, error_codes::INVALID_VALUE, "versions are not shown for an item reached through a link".into()));
        }
    }
    Ok(())
}

/// A restore of a version by a user: they write the folder the item lies in (a copy next to
/// it, or the replace), and the item itself to replace it.
fn may_restore(parent_writable: bool, item_writable: bool, overwrite: bool) -> Res<()> {
    if !parent_writable || (overwrite && !item_writable) {
        return Err(Error::new(StatusCode::FORBIDDEN, error_codes::FORBIDDEN, "you cannot write here".into()));
    }
    Ok(())
}

/// `versions…` (B6 part 3, [`crate::restic_backup::history`]): the versions of an item,
/// one downloaded, two compared, one restored next to it or over it, and the restore's task.
async fn versions_route(files: &Arc<Files>, w: Who, route: &str, query: &HashMap<String, String>, method: &Method, body: Body) -> Res<Response> {
    use crate::restic_backup::history;
    use rynas_api_types::backup::{VersionRef, VersionRestoreMode, VersionRestoreRequest, VersionSource};
    let bad = |m: &str| Error::new(StatusCode::BAD_REQUEST, error_codes::INVALID_VALUE, m.to_string());
    if route == "versions/task" {
        let id = query.get("id").cloned().unwrap_or_default();
        return Ok(json_response(&history::task(&files.ops, &w.user.name, &id)?));
    }
    let restore: Option<VersionRestoreRequest> = if route == "versions/restore" {
        need_post(method)?;
        let b = own_body(body).await?;
        Some(serde_json::from_slice(&b).map_err(|e| ApiError::new(400, format!("invalid request: {e}")).code(error_codes::INVALID_JSON))?)
    } else {
        None
    };
    let vpath = match &restore {
        Some(r) => r.path.clone(),
        None => query.get("path").cloned().unwrap_or_default(),
    };
    let (item, writable) = version_item(files, &w, &vpath).await?;
    let q = |k: &str| query.get(k).cloned().unwrap_or_default();
    match route {
        "versions" => Ok(json_response(&history::versions(&item).await?)),
        "versions/download" => {
            let source = match q("source").as_str() {
                "backup" => VersionSource::Backup,
                "snapshot" => VersionSource::Snapshot,
                _ => return Err(bad("source: backup or snapshot")),
            };
            history::download(&item, source, &q("job"), &q("version")).await
        }
        "versions/diff" => {
            let a = VersionRef::parse(&q("a")).ok_or_else(|| bad("a: current, backup:<job>:<version> or snapshot:<name>"))?;
            let b = VersionRef::parse(&q("b")).ok_or_else(|| bad("b: current, backup:<job>:<version> or snapshot:<name>"))?;
            Ok(json_response(&history::diff(&item, a, b).await?))
        }
        "versions/restore" => {
            let req = restore.ok_or_else(|| bad("no request"))?;
            // the user must be able to write where the restore writes: the folder it lies in
            // (a copy next to it, or the replace), and the item itself to replace it
            let parent = match vpath.trim_end_matches('/').rsplit_once('/') {
                Some((p, _)) if !p.is_empty() => p.to_string(),
                _ => return Err(bad("invalid path")),
            };
            let pst = stat_as(files, &w, &parent).await?;
            may_restore(pst["writable"].as_bool() == Some(true), writable, req.mode == VersionRestoreMode::Overwrite)?;
            let id = history::restore(&item, &req).await?;
            tracing::info!(target: "rynas::audit", "{} restored {} from {:?} {} {} ({:?})", w.user.name, vpath, req.source, req.job, req.version, req.mode);
            let mut r = json_response(&rynas_api_types::TaskStarted { task_id: id });
            *r.status_mut() = StatusCode::ACCEPTED;
            Ok(r)
        }
        _ => Err(Error::new(StatusCode::NOT_FOUND, error_codes::NOT_FOUND, format!("no route {route}"))),
    }
}

fn t_prefs() -> String {
    "preferences too large".into()
}

fn need_post(m: &Method) -> Res<()> {
    if *m == Method::POST { Ok(()) } else { Err(ApiError::new(405, "use POST").into()) }
}

fn whoami(w: &Who) -> Value {
    json!({ "user": w.user.name, "version": rynas_files::VERSION, "asset": null, "setup": true, "daemon": true, "admin": w.admin })
}

async fn own_body(body: Body) -> Res<Bytes> {
    axum::body::to_bytes(body, MAX_OWN_BODY).await.map_err(|_| ApiError::new(413, "request body too large").into())
}

fn json_response(v: &impl serde::Serialize) -> Response {
    let body = serde_json::to_vec(v).unwrap_or_default();
    let mut r = Response::new(Body::from(body));
    r.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static("application/json"));
    r.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    r
}

/// An empty line on a quiet [`device_stream`] this often, so that a proxy in front does not
/// close it (only while a file manager has it open: nothing runs otherwise).
const DEVICE_KEEPALIVE: Duration = Duration::from_secs(30);

/// `devices/stream`: JSON lines (`application/x-ndjson`), `{"devices":true}` now and after
/// every change of the USB devices (plugged in, ready, failed, gone: [`crate::mtp::changes`]),
/// so that the file manager of every user who may use them, not only of administrators
/// (whose `/api/v1/events` carries `files.devices`), reads its connections again; the first
/// line also covers what changed while it was not connected.
fn device_stream() -> Response {
    use tokio::sync::broadcast::error::RecvError;
    const CHANGED: &[u8] = b"{\"devices\":true}\n";
    let head = futures_util::stream::iter([Ok::<Bytes, std::io::Error>(Bytes::from_static(CHANGED))]);
    let tail = futures_util::stream::unfold(crate::mtp::changes(), |mut rx| async move {
        let line: &'static [u8] = match tokio::time::timeout(DEVICE_KEEPALIVE, rx.recv()).await {
            Ok(Ok(())) | Ok(Err(RecvError::Lagged(_))) => CHANGED,
            Ok(Err(RecvError::Closed)) => return None,
            Err(_) => b"\n",
        };
        Some((Ok::<Bytes, std::io::Error>(Bytes::from_static(line)), rx))
    });
    let mut r = Response::new(Body::from_stream(head.chain(tail)));
    r.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static("application/x-ndjson"));
    r.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    r.headers_mut().insert(HeaderName::from_static("x-accel-buffering"), HeaderValue::from_static("no"));
    r
}

/// A response written in the gateway form into memory (the routes rynasd answers itself).
fn buffered_response(out: &[u8]) -> Res<Response> {
    let end = out.windows(4).position(|w| w == b"\r\n\r\n").ok_or_else(|| Error::internal("malformed answer"))?;
    let (status, headers) = parse_head(&String::from_utf8_lossy(&out[..end]))?;
    let mut r = Response::new(Body::from(out[end + 4..].to_vec()));
    *r.status_mut() = status;
    *r.headers_mut() = headers;
    Ok(r)
}

/// `Status: 200 OK` and the header lines of a worker's answer.
fn parse_head(text: &str) -> Res<(StatusCode, HeaderMap)> {
    let mut status = StatusCode::OK;
    let mut headers = HeaderMap::new();
    for line in text.split("\r\n").filter(|l| !l.is_empty()) {
        let (k, v) = line.split_once(':').ok_or_else(|| Error::internal(format!("malformed worker header {line:?}")))?;
        let v = v.trim();
        if k.eq_ignore_ascii_case("status") {
            let code = v.split(' ').next().and_then(|c| c.parse::<u16>().ok()).ok_or_else(|| Error::internal("malformed worker status"))?;
            status = StatusCode::from_u16(code).map_err(Error::internal)?;
        } else if let (Ok(name), Ok(value)) = (HeaderName::from_bytes(k.trim().as_bytes()), HeaderValue::from_str(v)) {
            headers.append(name, value);
        }
    }
    Ok((status, headers))
}

/// The body of a worker's answer: its stdout, and the worker itself, killed if the client
/// goes away before the end.
struct WorkerBody {
    stream: tokio_util::io::ReaderStream<BufReader<ChildStdout>>,
    child: Child,
    /// the worker's place, given back when the answer ends
    _slot: Slot,
}

impl Stream for WorkerBody {
    type Item = std::io::Result<Bytes>;
    fn poll_next(mut self: Pin<&mut Self>, cx: &mut TaskCx<'_>) -> Poll<Option<Self::Item>> {
        let this = &mut *self;
        let next = this.stream.poll_next_unpin(cx);
        if let Poll::Ready(None) = next {
            // reap it (kill_on_drop covers the client going away)
            let _ = this.child.try_wait();
        }
        next
    }
}

/// Starts a worker as the request's user, sends it the request line and the body, and
/// streams its answer back.
async fn run_worker(files: &Files, wr: WorkerRequest, body: Body, deadline: Duration, app_roots: &[PathBuf], share_roots: Option<&[PathBuf]>) -> Res<Response> {
    let slot = files.slot(&wr.route, &wr.ctx.user.name).await?;
    let mut std_cmd = rynas_files::jobs::manager::worker_command(&files.worker, &wr.ctx.user, wr.ctx.admin, app_roots, share_roots).map_err(Error::internal)?;
    // the devices the request names (only those its context holds: the user may use them);
    // never a socket to a device it does not name
    if let Some(m) = &files.mtp {
        let named = named_conns(&wr.route, &wr.query);
        let conns: Vec<rynas_files::conns::Conn> = wr.ctx.conns.iter().filter(|c| named.as_ref().is_none_or(|ids| ids.contains(&c.id))).cloned().collect();
        m.link(&conns, true, &mut std_cmd).map_err(Error::internal)?;
    }
    let mut cmd = tokio::process::Command::from(std_cmd);
    cmd.arg("serve").stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::inherit()).kill_on_drop(true);
    let mut child = cmd.spawn().map_err(|e| Error::internal(format!("{}: {e}", files.worker.display())))?;
    let mut stdin = child.stdin.take().ok_or_else(|| Error::internal("no worker stdin"))?;
    let stdout = child.stdout.take().ok_or_else(|| Error::internal("no worker stdout"))?;
    let mut line = serde_json::to_vec(&wr).map_err(Error::internal)?;
    line.push(b'\n');
    let length = wr.length;
    // the body goes on while the answer is awaited: a worker may answer before reading it
    // all (a refused chunk), and then reads the rest away itself
    tokio::spawn(async move {
        if stdin.write_all(&line).await.is_err() {
            return;
        }
        let mut sent = 0u64;
        let mut data = body.into_data_stream();
        while let Some(chunk) = data.next().await {
            let Ok(chunk) = chunk else { return };
            let room = length.saturating_sub(sent);
            let take = (chunk.len() as u64).min(room) as usize;
            if take == 0 || stdin.write_all(&chunk[..take]).await.is_err() {
                return;
            }
            sent += take as u64;
        }
        let _ = stdin.shutdown().await;
    });
    let mut reader = BufReader::new(stdout);
    let head = tokio::time::timeout(deadline, read_head(&mut reader)).await;
    let head = match head {
        Ok(Ok(h)) => h,
        Ok(Err(e)) => {
            // no answer at all: the worker refused to start (look at rynasd's log)
            let _ = child.start_kill();
            return Err(Error::internal(format!("file manager worker: {e}")));
        }
        Err(_) => {
            let _ = child.start_kill();
            return Err(Error::new(StatusCode::GATEWAY_TIMEOUT, error_codes::TIMEOUT, "the file manager worker did not answer in time".into()));
        }
    };
    let (status, headers) = parse_head(&head)?;
    let stream = WorkerBody { stream: tokio_util::io::ReaderStream::with_capacity(reader, 256 << 10), child, _slot: slot };
    let mut r = Response::new(Body::from_stream(stream));
    *r.status_mut() = status;
    *r.headers_mut() = headers;
    Ok(r)
}

/// The connections a request names in its query (`path`, `dir`, `paths`), by id; `None` when
/// they may be in its body (`usage`): every connection of its context then.
fn named_conns(route: &str, query: &HashMap<String, String>) -> Option<Vec<String>> {
    if route == "usage" {
        return None;
    }
    let mut ids: Vec<String> = Vec::new();
    let mut add = |p: &str| {
        if let Some(Ok((id, _))) = rynas_files::conns::split(p)
            && !ids.contains(&id)
        {
            ids.push(id);
        }
    };
    for key in ["path", "dir"] {
        if let Some(p) = query.get(key) {
            add(p);
        }
    }
    if let Some(list) = query.get("paths").and_then(|s| serde_json::from_str::<Vec<String>>(s).ok()) {
        list.iter().for_each(|p| add(p));
    }
    Some(ids)
}

async fn read_head(reader: &mut BufReader<ChildStdout>) -> std::io::Result<String> {
    let mut head = String::new();
    loop {
        let mut line = String::new();
        let n = (&mut *reader).take((MAX_HEAD - head.len()) as u64).read_line(&mut line).await?;
        if n == 0 {
            return Err(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "the worker ended without an answer"));
        }
        if line == "\r\n" || line == "\n" {
            return Ok(head);
        }
        head.push_str(&line);
        if head.len() >= MAX_HEAD {
            return Err(std::io::Error::other("answer head too large"));
        }
    }
}

/// `eject {share}`: safe removal of the removable drive a share is on, through
/// [`RemovableDrives`]. Administrators only; refused while a transfer, whoever's, uses the drive.
fn eject(files: &Files, w: &Who, vpath: &str) -> Res<()> {
    if !w.admin {
        return Err(Error::new(StatusCode::FORBIDDEN, error_codes::FORBIDDEN, "eject: administrators only".into()));
    }
    let (shares, _) = shares_for(files, &w.user, w.admin)?;
    let r = rynas_files::shares::resolve(&shares, vpath)?;
    let Some(drive) = r.share.device.clone() else {
        return Err(Error::new(StatusCode::NOT_IMPLEMENTED, error_codes::NOT_AVAILABLE, "eject: not on a removable drive rynas manages".into()));
    };
    // its shared folders go with it
    let folders: Vec<PathBuf> = shares.iter().filter(|s| s.device.as_ref() == Some(&drive)).map(|s| s.path.clone()).collect();
    if files.manager.uses_folders(&folders) {
        return Err(Error::new(StatusCode::CONFLICT, error_codes::BUSY, "transfers on this drive are still running".into()));
    }
    files.drives.safely_remove(&w.user.name, &drive)?;
    tracing::info!("{} ejected drive {drive} ({vpath})", w.user.name);
    Ok(())
}

/// SSH chores in a worker running as the user (rynasd links no SSH library).
struct WorkerSsh {
    worker: PathBuf,
}

impl WorkerSsh {
    fn call(&self, user: &str, request: Value) -> std::io::Result<Value> {
        use std::io::{BufRead, Write};
        let u = rynas_files::identity::lookup(user)?;
        let mut cmd = rynas_files::jobs::manager::worker_command(&self.worker, &u, false, &[], None)?;
        cmd.arg("call").stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::inherit());
        let mut line = serde_json::to_vec(&request).map_err(std::io::Error::other)?;
        line.push(b'\n');
        let mut child = cmd.spawn()?;
        let talked = (|| -> std::io::Result<String> {
            child.stdin.take().ok_or_else(|| std::io::Error::other("no stdin"))?.write_all(&line)?;
            let mut answer = String::new();
            std::io::BufReader::new(child.stdout.take().ok_or_else(|| std::io::Error::other("no stdout"))?).read_line(&mut answer)?;
            Ok(answer)
        })();
        // reaped on every way out (a worker that could not be talked to is stopped first)
        if talked.is_err() {
            let _ = child.kill();
        }
        let _ = child.wait();
        let answer = talked?;
        let v: Value = serde_json::from_str(&answer).map_err(std::io::Error::other)?;
        match v.get("error").and_then(Value::as_str) {
            Some(e) => Err(std::io::Error::other(e.to_string())),
            None => Ok(v),
        }
    }
}

impl rynas_files::conns::Ssh for WorkerSsh {
    fn server_key(&self, user: &str, conn: &rynas_files::conns::Conn) -> std::io::Result<String> {
        let v = self.call(user, json!({ "op": "server_key", "conn": conn }))?;
        Ok(v["key"].as_str().unwrap_or_default().to_string())
    }
    fn new_key(&self, user: &str, comment: &str) -> std::io::Result<(String, String)> {
        let v = self.call(user, json!({ "op": "new_key", "comment": comment }))?;
        Ok((v["private"].as_str().unwrap_or_default().into(), v["public"].as_str().unwrap_or_default().into()))
    }
    fn import_key(&self, user: &str, text: &str, passphrase: Option<&str>) -> Result<(String, String), String> {
        let v = self.call(user, json!({ "op": "import_key", "text": text, "passphrase": passphrase })).map_err(|e| e.to_string())?;
        Ok((v["private"].as_str().unwrap_or_default().into(), v["info"].as_str().unwrap_or_default().into()))
    }
}

/// Transfer jobs as rynas tasks.
struct TaskHooks {
    tasks: rynas_tasks::TaskManager,
    handle: tokio::runtime::Handle,
    manager: Arc<OnceLock<Manager>>,
    /// The PC backups (`Hooks::pc_roots`).
    ops: Arc<Ops>,
    /// `files.job_*` of the jobs that ran long (`Hooks::job_finished`).
    notifier: Arc<dyn rynas_notify::Notifier>,
}

enum Msg {
    Progress(u8),
    Log(String),
}

struct Task {
    id: String,
    tx: tokio::sync::mpsc::Sender<Msg>,
    done: Option<tokio::sync::oneshot::Sender<(JobState, String)>>,
}

impl JobTask for Task {
    fn id(&self) -> String {
        self.id.clone()
    }
    fn progress(&self, pct: u8) {
        // a full channel only skips a step of the bar
        let _ = self.tx.try_send(Msg::Progress(pct));
    }
    fn log(&self, line: &str) {
        let _ = self.tx.try_send(Msg::Log(line.to_string()));
    }
    fn finished(mut self: Box<Self>, state: JobState, msg: &str) {
        if let Some(done) = self.done.take() {
            let _ = done.send((state, msg.to_string()));
        }
    }
}

impl Hooks for TaskHooks {
    fn pc_roots(&self) -> Vec<rynas_files::confine::PcRoot> {
        pc_roots(&self.ops)
    }

    fn job_finished(&self, event: rynas_api_types::notify::NewEvent) {
        // the engine queues it without waiting (the job table is locked here)
        self.notifier.emit(event);
    }

    fn job_started(&self, kind: &str, owner: &str) -> Option<Box<dyn JobTask>> {
        // bounded (M2): progress and log lines past it are dropped, never the end
        let (tx, mut rx) = tokio::sync::mpsc::channel::<Msg>(256);
        let (done_tx, mut done_rx) = tokio::sync::oneshot::channel::<(JobState, String)>();
        let manager = self.manager.clone();
        let tasks = self.tasks.clone();
        let _guard = self.handle.enter();
        let id = self
            .tasks
            .spawn(kind, owner, move |ctx| async move {
                let mut asked = false;
                loop {
                    tokio::select! {
                        m = rx.recv() => match m {
                            Some(Msg::Progress(p)) => ctx.progress(p),
                            Some(Msg::Log(l)) => ctx.log(&l),
                            None => {}
                        },
                        d = &mut done_rx => {
                            while let Ok(m) = rx.try_recv() {
                                if let Msg::Log(l) = m { ctx.log(&l) }
                            }
                            let (state, msg) = d.unwrap_or((JobState::Failed, "the job went away".into()));
                            return match state {
                                JobState::Done => Ok(()),
                                JobState::Cancelled => {
                                    // cancelled from the transfer dialog: the task says so too
                                    let _ = tasks.cancel(ctx.id());
                                    Err("cancelled".into())
                                }
                                _ => Err(msg),
                            };
                        }
                        _ = ctx.token().cancelled(), if !asked => {
                            asked = true;
                            // cancelled from the task panel: the job too
                            if let Some(m) = manager.get().cloned() {
                                let id = ctx.id().to_string();
                                std::thread::spawn(move || m.cancel_task(&id));
                            }
                        }
                    }
                }
            })
            .ok()?;
        Some(Box::new(Task { id, tx, done: Some(done_tx) }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn worker_heads_become_responses() {
        let (s, h) = parse_head("Status: 206 Partial Content\r\nContent-Type: video/mp4\r\nContent-Range: bytes 0-1/10").unwrap();
        assert_eq!(s, StatusCode::PARTIAL_CONTENT);
        assert_eq!(h[header::CONTENT_TYPE], "video/mp4");
        assert_eq!(h[header::CONTENT_RANGE], "bytes 0-1/10");
        assert!(parse_head("garbage").is_err());
        let r = buffered_response(b"Status: 409 Conflict\r\nContent-Type: application/json\r\n\r\n{\"code\":\"already_exists\"}").unwrap();
        assert_eq!(r.status(), StatusCode::CONFLICT);
    }

    #[test]
    fn mounts_and_volumes() {
        let mounts = "/dev/md2 / btrfs rw 0 0\n/dev/mapper/vol1 /srv/vol1 btrfs rw 0 0\n/dev/sdc1 /media/usb\\040disk vfat rw 0 0\n";
        assert_eq!(mount_of(mounts, Path::new("/srv/vol1/Documents")), Some(PathBuf::from("/srv/vol1")));
        assert_eq!(mount_of(mounts, Path::new("/home/alice")), Some(PathBuf::from("/")));
        assert_eq!(mount_of(mounts, Path::new("/media/usb disk/x")), Some(PathBuf::from("/media/usb disk")));
        assert_eq!(default_volume_name(Path::new("/srv/vol1")), "vol1");
        assert_eq!(default_volume_name(Path::new("/")), "system");
        assert!(NoDrives.drive_of(Path::new("/media/usb disk")).is_none());
    }

    #[test]
    fn removable_volumes_for_admins_and_the_access_group() {
        let user = |gid, groups: Vec<u32>| User { name: "u".into(), uid: 2001, gid, groups, home: "/home/u".into() };
        assert!(may_use_removable(&user(100, vec![]), true, None));
        assert!(!may_use_removable(&user(100, vec![100]), false, None));
        assert!(!may_use_removable(&user(100, vec![100]), false, Some(990)));
        assert!(may_use_removable(&user(100, vec![100, 990]), false, Some(990)));
        assert!(may_use_removable(&user(990, vec![]), false, Some(990)));
    }

    /// A request's worker gets the sockets of the devices its query names, no other.
    #[test]
    fn a_read_only_disk_still_follows_the_matrix() {
        use rynas_api_types::{Access, Permission, PrincipalKind};
        let p = |kind, name: &str, access| Permission { kind, name: name.into(), access };
        let m = [p(PrincipalKind::Group, "staff", Access::Ro), p(PrincipalKind::User, "eve", Access::Deny)];
        let staff = group_names("root:x:0:\nstaff:x:50:ann,eve\nother:x:60:bob\n", &[50], 1000);
        assert_eq!(staff, ["staff"]);
        assert!(may_read(&m, "ann", &staff));
        assert!(!may_read(&m, "eve", &staff), "denied by name");
        assert!(!may_read(&m, "bob", &["other".into()]));
    }

    #[test]
    fn requests_link_only_the_devices_they_name() {
        let q = |pairs: &[(&str, &str)]| pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect::<HashMap<String, String>>();
        assert_eq!(named_conns("list", &q(&[("path", "/:mtp-1/Internal storage/DCIM")])), Some(vec!["mtp-1".to_string()]));
        assert_eq!(named_conns("list", &q(&[("path", "/photos/2024")])), Some(Vec::new()));
        assert_eq!(named_conns("thumb", &q(&[("path", "/:sftp1/a.jpg"), ("dir", "/:mtp-2/x")])), Some(vec!["sftp1".to_string(), "mtp-2".to_string()]));
        assert_eq!(named_conns("download", &q(&[("paths", r#"["/:mtp-1/a","/:mtp-1/b","/:mtp-3/c"]"#)])), Some(vec!["mtp-1".to_string(), "mtp-3".to_string()]));
        // its paths are in the body: every device of the context
        assert_eq!(named_conns("usage", &q(&[])), None);
    }

    #[test]
    fn job_states_finish_tasks() {
        // the manager's states that end a job are the ones a task ends on
        assert!(JobState::Done.finished() && JobState::Cancelled.finished() && JobState::Failed.finished());
        assert!(!JobState::Paused.finished());
    }

    #[test]
    fn app_powers_only_for_writing_routes() {
        let t = tempfile::tempdir().unwrap();
        let app = t.path().join("immich");
        std::fs::create_dir(&app).unwrap();
        let shares = vec![
            Share { name: "Photos".into(), path: t.path().join("Photos"), ..Default::default() },
            Share {
                name: format!("{}/immich", rynas_files::shares::APPS),
                path: app.clone(),
                app: Some(rynas_files::shares::AppFolder { stack: "immich".into(), app: Some("immich".into()) }),
                ..Default::default()
            },
        ];
        let ctx = Context { shares, admin: true, ..Default::default() };
        let q = |k: &str, v: &str| HashMap::from([(k.to_string(), v.to_string())]);
        let inside = q("path", "/@apps/immich/library");
        // reads of files a container wrote: never any power, whatever the method
        for (m, r) in [("GET", "list"), ("GET", "thumb"), ("GET", "view"), ("GET", "download"), ("HEAD", "download"), ("GET", "text"), ("GET", "edit"), ("POST", "exists"), ("GET", "mkdir")] {
            assert!(app_roots_of(&ctx, m, r, &inside).unwrap().is_empty(), "{m} {r}");
        }
        // writes into a share or by a non-administrator: none either
        assert!(app_roots_of(&ctx, "POST", "mkdir", &q("path", "/Photos")).unwrap().is_empty());
        let user = Context { admin: false, ..ctx.clone() };
        assert!(app_roots_of(&user, "POST", "mkdir", &inside).unwrap().is_empty());
        // writes into the app's folder: its folder, where the kernel can fence them
        let w = app_roots_of(&ctx, "POST", "upload", &q("dir", "/@apps/immich/library"));
        match rynas_files::landlock::app_powers_ready() {
            Ok(()) => assert_eq!(w.unwrap(), vec![app]),
            Err(_) => assert!(w.is_err()),
        }
    }

    #[test]
    fn administrators_write_in_the_share_a_writing_route_names() {
        let t = tempfile::tempdir().unwrap();
        let (photos, docs, app, thumbs) = (t.path().join("Photos"), t.path().join("Docs"), t.path().join("immich"), t.path().join("thumbs"));
        let shares = vec![
            Share { name: "Photos".into(), path: photos.clone(), ..Default::default() },
            Share { name: "Docs".into(), path: docs, ..Default::default() },
            Share {
                name: format!("{}/immich", rynas_files::shares::APPS),
                path: app.clone(),
                app: Some(rynas_files::shares::AppFolder { stack: "immich".into(), app: Some("immich".into()) }),
                ..Default::default()
            },
        ];
        // as a test user, prepare_cache adds nothing (only root makes the cache)
        let ctx = Context { shares, admin: true, thumbs: Some(thumbs.clone()), ..Default::default() };
        let q = |k: &str, v: &str| HashMap::from([(k.to_string(), v.to_string())]);
        // a writing route: the share it names, never another one
        assert_eq!(share_roots_of(&ctx, "POST", "rename", &q("path", "/Photos/a.jpg"), &[]), Some(vec![photos.clone(), thumbs.clone()]));
        assert_eq!(share_roots_of(&ctx, "POST", "upload", &q("dir", "/Photos/2024"), &[]), Some(vec![photos, thumbs.clone()]));
        // reading routes: the powers (honest `writable` flags) and no share to write in
        for (m, r) in [("GET", "list"), ("GET", "shares"), ("GET", "stat"), ("POST", "exists"), ("GET", "mkdir")] {
            assert_eq!(share_roots_of(&ctx, m, r, &q("path", "/Photos"), &[]), Some(vec![thumbs.clone()]), "{m} {r}");
        }
        // an app's folder takes the apps' powers instead, never the shares'
        assert_eq!(share_roots_of(&ctx, "POST", "mkdir", &q("path", "/@apps/immich/x"), &[]), Some(vec![thumbs.clone()]));
        assert_eq!(share_roots_of(&ctx, "POST", "mkdir", &q("path", "/@apps/immich/x"), &[app]), None);
        // anyone else: nothing over owners
        let user = Context { admin: false, ..ctx.clone() };
        assert_eq!(share_roots_of(&user, "POST", "rename", &q("path", "/Photos/a.jpg"), &[]), None);
    }

    #[test]
    fn pc_backups_are_read_only_shares_with_no_powers_to_write() {
        let t = tempfile::tempdir().unwrap();
        let (laptop, desk, thumbs) = (t.path().join("laptop"), t.path().join("desk"), t.path().join("thumbs"));
        std::fs::create_dir_all(&laptop).unwrap();
        std::fs::create_dir_all(t.path().join("real")).unwrap();
        // a link as the folder of a PC is never a root, a folder that is not there is left out
        std::os::unix::fs::symlink(t.path().join("real"), &desk).unwrap();
        let p = |p: &Path| p.to_string_lossy().into_owned();
        let folders = || -> Vec<(String, String)> {
            vec![
            ("laptop".into(), p(&laptop)),
            ("desk".into(), p(&desk)),
            ("gone".into(), p(&t.path().join("gone"))),
            ("a/b".into(), p(&laptop)),
            ("rel".into(), "relative/path".into()),
            ]
        };
        // a share beside the PCs' folders, and one that holds a PC's folder (an older install)
        let beside = Share { name: "Docs".into(), path: t.path().join("docs"), ..Default::default() };
        let holder = Share { name: "Data".into(), path: t.path().to_path_buf(), ..Default::default() };
        // anyone but an administrator: none, shares untouched, and the list is not even asked
        let mut user = vec![beside.clone(), holder.clone()];
        add_backup_shares(&mut user, false, || panic!("asked for a user"));
        assert_eq!(user.len(), 2);
        assert!(user.iter().all(|s| !s.read_only));
        // a home inside a PC's folder, an app's folder holding one: read-only too
        let home = Share { name: "home".into(), path: laptop.join("marco"), home: true, ..Default::default() };
        let app = Share {
            name: format!("{}/backups", rynas_files::shares::APPS),
            path: t.path().to_path_buf(),
            app: Some(rynas_files::shares::AppFolder { stack: "backups".into(), app: None }),
            ..Default::default()
        };
        let mut extra = vec![home, app];
        add_backup_shares(&mut extra, true, folders);
        assert!(extra[0].read_only && extra[0].holds_backup.as_deref() == Some("laptop"));
        assert!(extra[1].read_only && extra[1].holds_backup.is_some());
        let mut shares = vec![beside, holder];
        add_backup_shares(&mut shares, true, folders);
        assert_eq!(shares.len(), 3);
        let s = &shares[2];
        assert_eq!((s.name.as_str(), s.read_only, s.backup.as_deref(), s.path.as_path()), ("@backups/laptop", true, Some("laptop"), laptop.as_path()));
        // the share beside them stays writable, the one that holds one turns read-only
        assert!(!shares[0].read_only && shares[0].holds_backup.is_none());
        assert!(shares[1].read_only && shares[1].holds_backup.is_some());
        // rynas' staging folder is the one the File app hides
        assert_eq!(rynas_files::shares::BACKUP_STAGING, crate::pc_backup::STAGING_DIR);
        let ctx = Context { shares, admin: true, thumbs: Some(thumbs.clone()), ..Default::default() };
        let q = |k: &str, v: &str| HashMap::from([(k.to_string(), v.to_string())]);
        // an administrator's writing route never gets the backup as a root to write in
        assert_eq!(share_roots_of(&ctx, "POST", "mkdir", &q("path", "/@backups/laptop/x"), &[]), Some(vec![thumbs.clone()]));
        assert_eq!(share_roots_of(&ctx, "POST", "mkdir", &q("path", "/Data/x"), &[]), Some(vec![thumbs.clone()]));
        assert!(app_roots_of(&ctx, "POST", "mkdir", &q("path", "/@backups/laptop/x")).unwrap().is_empty());
        // and the route is refused before the worker: a valid path of the backup, the share
        // that holds it; the share beside them is not
        std::fs::create_dir_all(laptop.join("@.20261113T1543")).unwrap();
        for (key, path) in [("dir", "/@backups/laptop/x"), ("path", "/@backups/laptop/@.20261113T1543"), ("path", "/Data/laptop"), ("path", "/Data")] {
            let e = rynas_files::api::refuse_read_only(&ctx.shares, "mkdir", |k| (k == key).then(|| path.to_string())).unwrap_err();
            assert_eq!(e.code, error_codes::READ_ONLY, "{path}");
        }
        assert!(rynas_files::api::refuse_read_only(&ctx.shares, "mkdir", |k| (k == "path").then(|| "/Docs".to_string())).is_ok());
    }


    /// B6 (part 3): who sees and restores the versions of an item.
    #[test]
    fn versions_only_of_items_the_user_reads_now() {
        // not a path of the NAS' shares
        for p in ["", "docs/a", "/:sftp1/a", "/@apps/web/a", "/@backups/pc/a", "/a\0b"] {
            assert!(versions_path_ok(p).is_err(), "{p:?}");
        }
        assert!(versions_path_ok("/docs/report.odt").is_ok());
        // the user's own stat decides
        let ok = json!({ "kind": "f", "readable": true, "writable": false, "target": null });
        assert!(version_stat_ok(&ok).is_ok());
        assert!(version_stat_ok(&json!({ "kind": "d", "readable": true })).is_ok());
        let unreadable = version_stat_ok(&json!({ "kind": "f", "readable": false })).unwrap_err();
        assert_eq!(unreadable.0, StatusCode::FORBIDDEN);
        assert!(version_stat_ok(&json!({ "kind": "f" })).is_err(), "no answer is no access");
        assert!(version_stat_ok(&json!({ "kind": "l", "readable": true, "target": "/etc" })).is_err());
        assert!(version_stat_ok(&json!({ "kind": "f", "readable": true, "target": "/etc/shadow" })).is_err());
        assert!(version_stat_ok(&json!({ "kind": "f", "readable": true, "archive": true })).is_err());
    }

    #[test]
    fn versions_never_through_a_link() {
        let t = tempfile::tempdir().unwrap();
        let share = t.path().join("docs");
        std::fs::create_dir_all(share.join("real/sub")).unwrap();
        std::fs::write(share.join("real/sub/a.txt"), "x").unwrap();
        std::os::unix::fs::symlink(share.join("real"), share.join("link")).unwrap();
        std::os::unix::fs::symlink("/etc/hostname", share.join("real/host")).unwrap();
        assert!(no_link_on_the_way(&share, Path::new("real/sub/a.txt")).is_ok());
        assert!(no_link_on_the_way(&share, Path::new("link/sub/a.txt")).is_err());
        assert!(no_link_on_the_way(&share, Path::new("real/host")).is_err());
        assert!(no_link_on_the_way(&share, Path::new("real/../link/sub/a.txt")).is_err());
        assert_eq!(no_link_on_the_way(&share, Path::new("real/none")).unwrap_err().0, StatusCode::NOT_FOUND);
    }

    #[test]
    fn restoring_a_version_needs_write_access() {
        // a copy next to it: the folder it lies in
        assert!(may_restore(true, false, false).is_ok());
        assert_eq!(may_restore(false, true, false).unwrap_err().0, StatusCode::FORBIDDEN);
        // over it: the folder and the item
        assert!(may_restore(true, true, true).is_ok());
        assert!(may_restore(true, false, true).is_err());
        assert!(may_restore(false, true, true).is_err());
    }
}
