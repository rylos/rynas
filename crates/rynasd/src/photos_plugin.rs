//! The Photos plugin's libraries, rynasd's side (`docs/photos/01-architecture.md` §2, M1a).
//!
//! rynasd decides which libraries the plugin (`rynas-photosd`, own user `rynas-photos`) may
//! read and who may see them; the plugin only reads [`LIBRARIES_FILE`]:
//!
//! - **Installed**: the plugin's manifest ([`MANIFEST`]) exists and its system group resolves.
//!   Otherwise nothing at all happens: no mount, no ACL, no file.
//! - **Personal**: every NAS user's `~/Photos`, mounted read-only at `<ROOTS_DIR>/<user>`
//!   through the same helper as the photo apps' mounts (`rynasd photos-mount`, from a
//!   descriptor, [`crate::photos_mount`]), then opened to the plugin's group (only the user's
//!   files, walked once per start per target). A user who left passwd is unmounted.
//! - **Shared**: the shares an administrator chose (`<state>/photos/shared.json`): the plugin's
//!   group gets a read entry in the share's permissions (shown with the others, so later applies
//!   keep it) and a read ACL on the tree (walked once per start per share). Readers and writers
//!   are the NAS users whose effective permission on the share is RO or RW.
//! - **Sync**: one at a time; a request during a sync queues one more. Triggers: rynasd's start,
//!   the plugin installed or removed (an inotify watch on the plugins' folders, [`follow_install`]),
//!   an applied change of the users and groups or of the shares ([`config_changed`]), the
//!   administrators' routes, an upload into a user's `Photos` (at most once a minute), a
//!   library's folder that came, went or changed disk with a mount ([`follow_mounts`]). No
//!   polling. After writing the file rynasd pokes the plugin's socket (systemd starts it).
//!   Users and groups from a directory service change without an apply: the next sync sees
//!   them.
//! - **Changes**: each sync hands the libraries' folders to the recorder
//!   ([`crate::photos_watch`]), which tells the plugin which folders changed; the first sync
//!   after rynasd's start also queues a walk of every library once its disks are awake.
//! - **Removed**: a sync that finds the plugin gone stops the recorder, unmounts the personal
//!   libraries and removes the libraries file. The share entries and read ACLs of the plugin's
//!   group stay: the group stays with the package removed (system ids are not reused), nobody
//!   is in it, and taking them back would walk every share's tree again; a new install finds
//!   them in place.

use std::collections::BTreeSet;
use std::io::{Read, Write};
use std::os::fd::FromRawFd;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use axum::extract::rejection::JsonRejection;
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use axum::routing::{get, post, put};
use axum::{Json, Router};
use rynas_api_types::apps::ShareGrantAction;
use rynas_api_types::photos::LibraryKind;
use rynas_api_types::photos::internal::{INTERNAL_SYNC, LIBRARIES_FILE, LibrariesFile, LibrarySpec, PLUGIN_USER, PhotosAdmin, ROOTS_DIR, SharedLibraries};
use rynas_api_types::{EffectiveAccess, Permission, Share, SharesConfig, error_codes};
use rynas_tasks::{CancellationToken, TaskCtx};

use crate::apps::{AppsSvc, GrantSubject, blocking};
use crate::docker::{DockerSvc, accepted};
use crate::ops::{Error, Res};
use crate::photos::NasUser;

/// The plugin's manifest: installed when it exists (and the plugin's group resolves).
pub const MANIFEST: &str = "/usr/share/rynas/plugins/photos/manifest.toml";
/// The plugin's socket (systemd's, the daemon starts on a connection).
pub const SOCKET: &str = "/run/rynas/plugins/photos.sock";
/// The folder of [`LIBRARIES_FILE`] and [`ROOTS_DIR`] (root 0755).
pub const RUN_DIR: &str = "/run/rynas/photos";
/// The shared folders chosen as photo libraries, in rynasd's `<state>/photos`.
pub const SHARED_FILE: &str = "shared.json";
/// Uploads sync the libraries at most this often.
pub const UPLOAD_GAP: Duration = Duration::from_secs(60);
const POKE_TIMEOUT: Duration = Duration::from_secs(10);
/// How long changes of the mount table are gathered before the libraries' folders are looked at.
const MOUNTS_SETTLE: Duration = Duration::from_secs(3);
/// The author of the share entries a sync without a requesting administrator adds.
const AUTHOR: &str = "rynas";

fn audit(who: &str, action: &str, target: &str) {
    tracing::info!(target: "rynas::audit", "photos {action} {target} by {who}");
}

// ---------------------------------------------------------------------------------------------
// paths, installed check, choices
// ---------------------------------------------------------------------------------------------

/// Where everything is, below the configuration root (`/`, or a dry or test root).
#[derive(Debug, Clone)]
pub struct Paths {
    pub manifest: PathBuf,
    pub run: PathBuf,
    pub libraries: PathBuf,
    pub roots: PathBuf,
    pub socket: PathBuf,
    /// `<state>/photos/shared.json`.
    pub shared: PathBuf,
}

impl Paths {
    /// `state`: rynasd's `<state>/photos`.
    pub fn new(root: &Path, state: &Path) -> Self {
        let u = |p: &str| rynas_docker::under(root, p);
        Self { manifest: u(MANIFEST), run: u(RUN_DIR), libraries: u(LIBRARIES_FILE), roots: u(ROOTS_DIR), socket: u(SOCKET), shared: state.join(SHARED_FILE) }
    }
}

/// The plugin's gid when it is installed: its manifest is a file and `group` resolves its
/// group ([`system_group`] on a real system).
pub fn installed_gid(manifest: &Path, group: &dyn Fn(&str) -> Option<u32>) -> Option<u32> {
    if !manifest.is_file() {
        return None;
    }
    group(PLUGIN_USER)
}

/// The gid of a system group (NSS).
pub fn system_group(name: &str) -> Option<u32> {
    nix::unistd::Group::from_name(name).ok().flatten().map(|g| g.gid.as_raw())
}

/// The chosen shared folders: none when the file does not exist yet; a file that cannot be
/// read or parsed is an error (never "nothing chosen").
pub fn load_shared(path: &Path) -> Result<Vec<String>, String> {
    let bytes = match std::fs::read(path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(format!("the shared photo libraries {} cannot be read: {e}", path.display())),
    };
    serde_json::from_slice::<SharedLibraries>(&bytes).map(|s| s.shares).map_err(|e| format!("the shared photo libraries {} are damaged: {e}", path.display()))
}

/// Writes the chosen shared folders (root 0600), replacing the old file atomically.
pub fn save_shared(path: &Path, shares: &[String]) -> Result<(), String> {
    let tmp = path.with_extension("json.tmp");
    let data = serde_json::to_vec_pretty(&SharedLibraries { shares: shares.to_vec() }).map_err(|e| e.to_string())?;
    rynas_config::files::write_synced(&tmp, &data, 0o600).map_err(|e| format!("{}: {e}", tmp.display()))?;
    rynas_config::files::rename_synced(&tmp, path).map_err(|e| format!("{}: {e}", path.display()))
}

/// An administrator's choice checked against the shares: every name must be a share; doubles
/// are dropped, the order is kept.
pub fn check_shares(names: &[String], cfg: &SharesConfig) -> Result<Vec<String>, String> {
    let mut out: Vec<String> = Vec::new();
    for n in names {
        if !cfg.shares.iter().any(|s| &s.name == n) {
            return Err(format!("no share {n}"));
        }
        if !out.contains(n) {
            out.push(n.clone());
        }
    }
    Ok(out)
}

/// The chosen names that are still shares (a deleted share leaves the choice).
pub fn existing_shares(names: &[String], cfg: &SharesConfig) -> Vec<String> {
    names.iter().filter(|n| cfg.shares.iter().any(|s| &s.name == *n)).cloned().collect()
}

/// The applied shares document (empty when never applied).
fn applied_shares(cfg: &rynas_config::Config) -> Result<SharesConfig, String> {
    match cfg.applied(rynas_services::shares::SHARES_KEY).map_err(|e| e.to_string())? {
        Some(v) => serde_json::from_value(v).map_err(|e| format!("the shares configuration: {e}")),
        None => Ok(SharesConfig::default()),
    }
}

// ---------------------------------------------------------------------------------------------
// what a sync computes
// ---------------------------------------------------------------------------------------------

/// Readers and writers of a share: the users (with their groups) whose effective permission is
/// RO or RW (writers: RW); a deny wins, an empty matrix names nobody.
pub fn access_lists(share: &str, perms: &[Permission], users: &[(String, Vec<String>)]) -> (Vec<String>, Vec<String>) {
    use rynas_services::perm::{Principal, effective};
    let (mut readers, mut writers) = (Vec::new(), Vec::new());
    for (u, groups) in users {
        match effective(share, perms, Principal::User(u), groups).access {
            EffectiveAccess::Rw => {
                readers.push(u.clone());
                writers.push(u.clone());
            }
            EffectiveAccess::Ro => readers.push(u.clone()),
            EffectiveAccess::None | EffectiveAccess::Deny => {}
        }
    }
    (readers, writers)
}

/// The mounted personal libraries whose user is no longer a NAS user: to unmount.
pub fn gone_users(users: &[NasUser], mounted: &BTreeSet<String>) -> Vec<String> {
    mounted.iter().filter(|m| !users.iter().any(|u| &u.name == *m)).cloned().collect()
}

/// A personal library.
pub fn personal_spec(user: &str, root: Option<String>, error: Option<String>) -> LibrarySpec {
    LibrarySpec { key: format!("personal:{user}"), kind: LibraryKind::Personal, name: user.to_string(), root, readers: vec![user.to_string()], writers: vec![user.to_string()], error }
}

/// A shared library (readers and writers from [`access_lists`]).
pub fn shared_spec(share: &Share, users: &[(String, Vec<String>)], root: Option<String>, error: Option<String>) -> LibrarySpec {
    let (readers, writers) = access_lists(&share.name, &share.permissions, users);
    LibrarySpec { key: format!("shared:{}", share.name), kind: LibraryKind::Shared, name: share.name.clone(), root, readers, writers, error }
}

/// A folder of root's that everybody may enter and only root may change (0755); a link or
/// a file there is refused.
pub fn root_dir(dir: &Path) -> Result<(), String> {
    match std::fs::symlink_metadata(dir) {
        Ok(m) if m.is_dir() => {}
        Ok(_) => return Err(format!("{} is not a folder", dir.display())),
        Err(_) => std::fs::DirBuilder::new().recursive(true).mode(0o755).create(dir).map_err(|e| format!("{}: {e}", dir.display()))?,
    }
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o755)).map_err(|e| format!("{}: {e}", dir.display()))
}

/// The libraries file as it is (`None`: missing or unreadable).
pub fn read_libraries(path: &Path) -> Option<LibrariesFile> {
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}

/// Writes the libraries file with the next revision (0644, its folder root's 0755), replacing
/// the old one atomically; returns the revision.
pub fn write_libraries(path: &Path, libraries: Vec<LibrarySpec>) -> Result<u64, String> {
    let revision = read_libraries(path).map_or(0, |f| f.revision) + 1;
    if let Some(dir) = path.parent() {
        root_dir(dir)?;
    }
    let data = serde_json::to_vec_pretty(&LibrariesFile { revision, libraries }).map_err(|e| e.to_string())?;
    let tmp = path.with_extension("json.tmp");
    rynas_config::files::write_synced(&tmp, &data, 0o644).map_err(|e| format!("{}: {e}", tmp.display()))?;
    // whatever the umask: the plugin's user reads it
    std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o644)).map_err(|e| format!("{}: {e}", tmp.display()))?;
    rynas_config::files::rename_synced(&tmp, path).map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(revision)
}

/// Tells the plugin the file changed: `POST INTERNAL_SYNC` on its socket (only when the socket
/// exists). Returns the answer's status (`None`: no socket).
pub fn poke(socket: &Path) -> Result<Option<u16>, String> {
    post_json(socket, INTERNAL_SYNC, b"")
}

/// `POST <path>` with a JSON `body` on the plugin's socket (only when the socket exists; systemd
/// starts the daemon). Returns the answer's status (`None`: no socket).
pub fn post_json(socket: &Path, path: &str, body: &[u8]) -> Result<Option<u16>, String> {
    if !socket.exists() {
        return Ok(None);
    }
    let mut s = std::os::unix::net::UnixStream::connect(socket).map_err(|e| format!("{}: {e}", socket.display()))?;
    s.set_read_timeout(Some(POKE_TIMEOUT)).map_err(|e| e.to_string())?;
    s.set_write_timeout(Some(POKE_TIMEOUT)).map_err(|e| e.to_string())?;
    let req = format!("POST {path} HTTP/1.1\r\nHost: rynasd\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n", body.len());
    s.write_all(req.as_bytes()).map_err(|e| e.to_string())?;
    s.write_all(body).map_err(|e| e.to_string())?;
    let mut head = Vec::new();
    let mut buf = [0u8; 512];
    while !head.windows(2).any(|w| w == b"\r\n") && head.len() < 4096 {
        let n = s.read(&mut buf).map_err(|e| format!("reading the answer: {e}"))?;
        if n == 0 {
            break;
        }
        head.extend_from_slice(&buf[..n]);
    }
    let line = String::from_utf8_lossy(&head);
    line.lines().next().and_then(|l| l.split_whitespace().nth(1)).and_then(|c| c.parse::<u16>().ok()).map(Some).ok_or_else(|| "no HTTP answer".to_string())
}

/// How long an upload waits before its sync: nothing after a quiet minute, else the rest of
/// the minute since the last upload sync.
pub fn upload_wait(last: Option<Instant>, now: Instant) -> Duration {
    last.map_or(Duration::ZERO, |l| (l + UPLOAD_GAP).saturating_duration_since(now))
}

// ---------------------------------------------------------------------------------------------
// the service
// ---------------------------------------------------------------------------------------------

/// The shares whose tree this rynasd opened to the plugin's group in full (real path): walked
/// again only once per start.
static GRANTED: Mutex<BTreeSet<PathBuf>> = Mutex::new(BTreeSet::new());

static PLUGIN: OnceLock<Arc<Plugin>> = OnceLock::new();

#[derive(Debug, Default)]
struct UploadGate {
    /// A sync after an upload is waiting.
    armed: bool,
    last: Option<Instant>,
}

pub struct Plugin {
    apps: Arc<AppsSvc>,
    paths: Paths,
    /// One sync at a time.
    lock: tokio::sync::Mutex<()>,
    /// A background sync waits for the lock (more requests join it).
    queued: Mutex<bool>,
    upload: Mutex<UploadGate>,
    /// The libraries of the last sync.
    last: Mutex<Option<Vec<LibrarySpec>>>,
    /// Their folders as the last sync found them ([`folder_ids`]).
    folders: Mutex<FolderIds>,
    /// The change recorder.
    watch: crate::photos_watch::Watch,
    /// The catch-up walk after rynasd's start is queued.
    caught_up: std::sync::atomic::AtomicBool,
    /// For the triggers that come from blocking threads ([`config_changed`]).
    rt: tokio::runtime::Handle,
}

/// What a sync reads before it changes anything (off the runtime thread).
struct Facts {
    gid: u32,
    users: Vec<NasUser>,
    groups: Vec<(String, Vec<String>)>,
    shares: SharesConfig,
    chosen: Vec<String>,
    dropped: Vec<String>,
    mounted: BTreeSet<String>,
    folders: FolderIds,
    warnings: Vec<String>,
}

/// Each library's folder with its device and inode (`None`: not there).
type FolderIds = Vec<(PathBuf, Option<(u64, u64)>)>;

/// The device and inode of the folders now (an `lstat` each).
pub fn folder_ids(folders: impl IntoIterator<Item = PathBuf>) -> FolderIds {
    use std::os::unix::fs::MetadataExt;
    folders
        .into_iter()
        .map(|p| {
            let id = std::fs::symlink_metadata(&p).ok().map(|m| (m.dev(), m.ino()));
            (p, id)
        })
        .collect()
}

/// The mount point of `fstab` that `path` is, or is below, with nothing mounted on it now: the
/// folder there is the one of the disk below, often empty. Read as the library, it would take
/// every photo out of the index with its albums, marks and edits.
pub fn unmounted_above(path: &Path, fstab: &str, mountinfo: &str) -> Option<String> {
    rynas_storage::btrfs_repair::parse_fstab(fstab)
        .into_iter()
        .map(|e| e.mountpoint)
        .filter(|m| m.starts_with('/') && m != "/" && path.starts_with(m))
        // (through links, as the mount table names it)
        .find(|m| !crate::photos_mount::is_mount_point(mountinfo, &std::fs::canonicalize(m).unwrap_or_else(|_| PathBuf::from(m))))
}

/// The mounts a library can be on, of a mount table: the disks' and the encrypted folders'
/// (a container's overlay brings no photos).
pub fn data_mounts(mountinfo: &str) -> Vec<String> {
    let data = |l: &&str| {
        let Some((_, fs)) = l.split_once(" - ") else { return false };
        let mut w = fs.split(' ');
        w.next() == Some("fuse.gocryptfs") || w.next().is_some_and(|source| source.starts_with("/dev/"))
    };
    mountinfo.lines().filter(data).map(str::to_string).collect()
}

/// Where a library's own folder is, for the change recorder.
enum WatchAt {
    /// The user's real `Photos` (not the plugin's read-only mount of it).
    Personal(NasUser),
    /// The share's real folder.
    Shared(PathBuf),
}

/// A line for the log and the task's log.
fn tell(ctx: Option<&TaskCtx>, m: &str) {
    tracing::info!("photos plugin: {m}");
    if let Some(c) = ctx {
        c.log(m);
    }
}

/// The plugins' folders whose entries tell an install or a removal, with the names that
/// matter in each (`None`: any): `<share>/plugins` and its parent, the plugin's own folder
/// (its manifest), `<run>/plugins` and its parent (the plugin's socket, made by the package's
/// last step once its system user exists).
pub fn install_dirs(p: &Paths) -> Vec<(PathBuf, Option<&'static str>)> {
    let plugin_dir = p.manifest.parent().map(Path::to_path_buf).unwrap_or_default();
    let share = plugin_dir.parent().map(Path::to_path_buf).unwrap_or_default();
    let run = p.socket.parent().map(Path::to_path_buf).unwrap_or_default();
    let mut out = vec![(plugin_dir, Some("manifest.toml")), (share.clone(), Some("photos")), (run.clone(), Some("photos.sock"))];
    for d in [share, run] {
        if let Some(parent) = d.parent() {
            out.push((parent.to_path_buf(), Some("plugins")));
        }
    }
    out
}

/// Follows the plugin's install and removal: an inotify watch on [`install_dirs`] (folders of
/// the system disk and of `/run`: no data disk is touched); after an event that matters and two
/// quiet seconds, a sync (which sets the plugin up, or tears it down when it is gone).
async fn follow_install(p: Arc<Plugin>) {
    use tokio::io::unix::AsyncFd;
    // SAFETY: plain system call; the descriptor is owned below
    let fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
    if fd < 0 {
        tracing::warn!("photos plugin: inotify: {}: an install or a removal is seen at rynasd's next start", std::io::Error::last_os_error());
        return;
    }
    // SAFETY: a fresh descriptor nobody else owns
    let fd = unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) };
    // SAFETY: the `OwnedFd` keeps its descriptor open, unchanged, until the `AsyncFd` drops it
    let fd = match unsafe { AsyncFd::register(fd) } {
        Ok(f) => f,
        Err(e) => {
            tracing::warn!("photos plugin: inotify: {e}");
            return;
        }
    };
    let dirs = install_dirs(&p.paths);
    let raw = std::os::fd::AsRawFd::as_raw_fd(fd.get_ref());
    let mut wds: std::collections::HashMap<i32, Option<&'static str>> = std::collections::HashMap::new();
    let add = |wds: &mut std::collections::HashMap<i32, Option<&'static str>>| {
        for (d, name) in &dirs {
            let Ok(c) = std::ffi::CString::new(d.as_os_str().as_encoded_bytes()) else { continue };
            let mask = libc::IN_CREATE | libc::IN_DELETE | libc::IN_MOVED_FROM | libc::IN_MOVED_TO | libc::IN_CLOSE_WRITE | libc::IN_ONLYDIR;
            // SAFETY: plain system call with a NUL-terminated path
            let wd = unsafe { libc::inotify_add_watch(raw, c.as_ptr(), mask) };
            if wd >= 0 {
                wds.insert(wd, *name);
            }
        }
    };
    add(&mut wds);
    let mut buf = vec![0u8; 16 * 1024];
    loop {
        let mut hit = false;
        loop {
            let mut guard = match fd.readable().await {
                Ok(g) => g,
                Err(e) => {
                    tracing::warn!("photos plugin: inotify: {e}");
                    return;
                }
            };
            match guard.try_io(|f| {
                // SAFETY: read into a buffer of that length
                let n = unsafe { libc::read(std::os::fd::AsRawFd::as_raw_fd(f.get_ref()), buf.as_mut_ptr().cast(), buf.len()) };
                if n < 0 { Err(std::io::Error::last_os_error()) } else { Ok(n as usize) }
            }) {
                Ok(Ok(n)) => {
                    hit |= install_events(&buf[..n], &wds);
                    if hit {
                        break;
                    }
                }
                Ok(Err(e)) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Ok(Err(e)) => {
                    tracing::warn!("photos plugin: inotify: {e}");
                    return;
                }
                Err(_would_block) => {}
            }
        }
        // the package's steps (files, system user, socket) come in a burst
        tokio::time::sleep(Duration::from_secs(2)).await;
        loop {
            // SAFETY: read into a buffer of that length (non-blocking: drains what came)
            let n = unsafe { libc::read(raw, buf.as_mut_ptr().cast(), buf.len()) };
            if n <= 0 {
                break;
            }
        }
        // folders made or removed since: watch what exists now
        wds.clear();
        add(&mut wds);
        p.kick();
    }
}

/// Follows the mount table: a volume mounted, an encrypted folder unlocked, or one of them gone
/// after the last sync. Without it their libraries stayed missing (and their changes unseen)
/// until something else asked for a sync. Only a folder that is not the one the last sync found
/// asks for a new one: the plugin's own mounts do not.
async fn follow_mounts(p: Arc<Plugin>) {
    let mut rx = crate::sysevents::subscribe();
    let mut mounts = data_mounts(&crate::photos::mountinfo());
    while crate::sysevents::next_burst(&mut rx, MOUNTS_SETTLE, |e| *e == crate::sysevents::SysEvent::Mounts).await {
        let now = data_mounts(&crate::photos::mountinfo());
        if now == mounts {
            continue;
        }
        mounts = now;
        // a sync still running may have looked at a folder before its mount: its end first
        let guard = p.lock.lock().await;
        let seen = p.folders.lock().unwrap().clone();
        let changed = blocking(move || Ok(folder_ids(seen.iter().map(|(f, _)| f.clone())) != seen)).await.unwrap_or(false);
        drop(guard);
        if changed {
            p.kick();
        }
    }
}

/// Whether a batch of inotify events names an entry that matters (`wds`: watch → name).
pub fn install_events(buf: &[u8], wds: &std::collections::HashMap<i32, Option<&'static str>>) -> bool {
    let mut off = 0;
    let mut hit = false;
    while off + 16 <= buf.len() {
        let wd = i32::from_ne_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]]);
        let mask = u32::from_ne_bytes([buf[off + 4], buf[off + 5], buf[off + 6], buf[off + 7]]);
        let len = u32::from_ne_bytes([buf[off + 12], buf[off + 13], buf[off + 14], buf[off + 15]]) as usize;
        let end = (off + 16 + len).min(buf.len());
        let name = &buf[off + 16..end];
        let name = &name[..name.iter().position(|b| *b == 0).unwrap_or(name.len())];
        if mask & libc::IN_Q_OVERFLOW != 0 {
            hit = true;
        } else if let Some(want) = wds.get(&wd) {
            hit |= want.is_none_or(|w| w.as_bytes() == name);
        }
        off += 16 + len;
    }
    hit
}

/// Starts the service and its first sync (`state`: rynasd's `<state>/photos`).
pub fn spawn(apps: Arc<AppsSvc>, state: PathBuf) {
    let paths = Paths::new(&apps.docker.root, &state);
    let watch = crate::photos_watch::Watch::start(paths.socket.clone(), !apps.docker.dry);
    let p = Arc::new(Plugin {
        apps,
        paths,
        lock: tokio::sync::Mutex::new(()),
        queued: Mutex::new(false),
        upload: Mutex::new(UploadGate::default()),
        last: Mutex::new(None),
        folders: Mutex::new(Vec::new()),
        watch,
        caught_up: std::sync::atomic::AtomicBool::new(false),
        rt: tokio::runtime::Handle::current(),
    });
    if PLUGIN.set(p.clone()).is_err() {
        return;
    }
    if !p.apps.docker.dry {
        tokio::spawn(follow_install(p.clone()));
        tokio::spawn(follow_mounts(p.clone()));
    }
    p.kick();
}

/// The users and groups or the shares were applied (rynasd's `after_apply`, on a blocking
/// thread): the libraries' readers, writers and folders may have changed.
pub fn config_changed(keys: &[String]) {
    if !keys.iter().any(|k| k == rynas_services::USERS_KEY || k == rynas_services::SHARES_KEY) {
        return;
    }
    let Some(p) = PLUGIN.get().cloned() else { return };
    let rt = p.rt.clone();
    rt.spawn(async move { p.kick() });
}

/// The folder (relative to the library) of a files API path below the app folder
/// (`/home/Photos/…`); `None`: not below it.
pub fn upload_dir(dir: &str) -> Option<String> {
    let rest = dir.trim_end_matches('/').strip_prefix(crate::photos::APP_DIR)?;
    (rest.is_empty() || rest.starts_with('/')).then(|| rest.trim_matches('/').to_string())
}

/// A user's upload landed in `dir` (files API path) of their `Photos`
/// ([`crate::photos::uploaded`]): a sync within a minute (one for a whole batch; a `Photos`
/// made by the upload gets mounted), and the folder is told to the plugin when the kernel does
/// not record that library.
pub fn uploaded(user: &str, dir: &str) {
    let Some(p) = PLUGIN.get().cloned() else { return };
    if tokio::runtime::Handle::try_current().is_err() || !p.paths.manifest.exists() {
        return;
    }
    let key = format!("personal:{user}");
    if let Some(rel) = upload_dir(dir)
        && !p.watch.watched(&key)
    {
        p.watch.changed(&key, &rel);
    }
    let wait = {
        let mut g = p.upload.lock().unwrap();
        if g.armed {
            return;
        }
        g.armed = true;
        upload_wait(g.last, Instant::now())
    };
    tokio::spawn(async move {
        tokio::time::sleep(wait).await;
        {
            let mut g = p.upload.lock().unwrap();
            g.armed = false;
            g.last = Some(Instant::now());
        }
        p.kick();
    });
}

impl Plugin {
    /// A sync in the background: joins one already waiting.
    fn kick(self: &Arc<Self>) {
        {
            let mut q = self.queued.lock().unwrap();
            if *q {
                return;
            }
            *q = true;
        }
        let me = self.clone();
        tokio::spawn(async move {
            let _g = me.lock.lock().await;
            *me.queued.lock().unwrap() = false;
            if let Err(e) = me.sync(AUTHOR, None).await {
                tracing::warn!("photos plugin: {e}");
            }
        });
    }

    fn docker(&self) -> &Arc<DockerSvc> {
        &self.apps.docker
    }

    fn admin(&self, hd: &HeaderMap) -> Res<String> {
        let who = crate::ops::user(hd)?;
        self.docker().ops.admins.require_admin(&who, "the Photos libraries")?;
        Ok(who)
    }

    async fn facts(&self) -> Result<Option<Facts>, String> {
        let (paths, root, cfg) = (self.paths.clone(), self.docker().root.clone(), self.docker().ops.config.clone());
        blocking(move || {
            let Some(gid) = installed_gid(&paths.manifest, &system_group) else { return Ok(None) };
            let passwd = std::fs::read_to_string(rynas_docker::under(&root, "/etc/passwd")).unwrap_or_default();
            let users = crate::photos::users_checked(&passwd)?;
            let mut warnings = Vec::new();
            let groups: Vec<(String, Vec<String>)> = users
                .iter()
                .map(|u| {
                    let g = match crate::groups::user_groups_checked(&u.name) {
                        Ok(g) => g.unwrap_or_default(),
                        Err(e) => {
                            warnings.push(format!("{}: groups unknown ({e}): only the entries naming the user count", u.name));
                            Vec::new()
                        }
                    };
                    (u.name.clone(), g)
                })
                .collect();
            let shares = applied_shares(&cfg)?;
            let chosen = load_shared(&paths.shared)?;
            let kept = existing_shares(&chosen, &shares);
            let dropped: Vec<String> = chosen.iter().filter(|n| !kept.contains(n)).cloned().collect();
            if !dropped.is_empty() {
                save_shared(&paths.shared, &kept)?;
            }
            let mounted = crate::photos::mounted_users(&crate::photos::mountinfo(), &paths.roots);
            // before anything is tried: a mount that comes meanwhile is a change
            let homes = users.iter().map(|u| rynas_docker::under(&root, &u.home).join(crate::photos_mount::FOLDER));
            let shared = shares.shares.iter().filter(|s| kept.contains(&s.name) && !s.path.is_empty()).map(|s| rynas_docker::under(&root, &s.path));
            let folders = folder_ids(homes.chain(shared));
            Ok(Some(Facts { gid, users, groups, shares, chosen: kept, dropped, mounted, folders, warnings }))
        })
        .await
    }

    /// Computes the libraries, makes them readable by the plugin, writes the file and pokes
    /// the plugin. Called under [`Plugin::lock`].
    async fn sync(&self, who: &str, ctx: Option<&TaskCtx>) -> Result<(), String> {
        let say = |m: &str| {
            tracing::info!("photos plugin: {m}");
            if let Some(c) = ctx {
                c.log(m);
            }
        };
        let Some(f) = self.facts().await? else {
            self.teardown(ctx).await;
            return Ok(());
        };
        self.folders.lock().unwrap().clone_from(&f.folders);
        for w in &f.warnings {
            say(&format!("warning: {w}"));
        }
        if !f.dropped.is_empty() {
            say(&format!("no longer shares, left out of the photo libraries: {}", f.dropped.join(", ")));
        }
        let d = self.docker().clone();
        let (run, roots) = (self.paths.run.clone(), self.paths.roots.clone());
        blocking(move || {
            root_dir(&run)?;
            root_dir(&roots)
        })
        .await?;
        let cancel = ctx.map(|c| c.token().clone());
        // personal libraries
        for name in gone_users(&f.users, &f.mounted) {
            match crate::photos::unmount_user(&d, &self.paths.roots, &name).await {
                Ok(()) => say(&format!("{name} is no longer a NAS user: Photos folder unmounted")),
                Err(e) => say(&format!("warning: {name}'s Photos folder: {e}")),
            }
        }
        let mut libs = Vec::new();
        // the libraries' own folders, for the change recorder
        let mut watched: Vec<(String, WatchAt)> = Vec::new();
        for u in &f.users {
            let (root, error) = match self.personal_root(&d, u, f.gid, cancel.as_ref()).await {
                Ok(r) => {
                    watched.push((format!("personal:{}", u.name), WatchAt::Personal(u.clone())));
                    (Some(r), None)
                }
                Err(e) => {
                    // its last mount goes too: it would keep the volume it came from in use
                    if f.mounted.contains(&u.name)
                        && let Err(e) = crate::photos::unmount_user(&d, &self.paths.roots, &u.name).await
                    {
                        say(&format!("warning: {}'s Photos folder: {e}", u.name));
                    }
                    (None, Some(e))
                }
            };
            libs.push(personal_spec(&u.name, root, error));
        }
        // shared libraries
        for name in &f.chosen {
            let Some(share) = f.shares.shares.iter().find(|s| &s.name == name) else { continue };
            let (root, error) = match self.shared_root(&d, who, share, f.gid, ctx).await {
                Ok(r) => {
                    watched.push((format!("shared:{}", share.name), WatchAt::Shared(PathBuf::from(&r))));
                    (Some(r), None)
                }
                Err(e) => (None, Some(e)),
            };
            libs.push(shared_spec(share, &f.groups, root, error));
        }
        let (sys_root, watch) = (d.root.clone(), self.watch.clone());
        blocking(move || {
            let sources = watched
                .into_iter()
                .filter_map(|(key, at)| {
                    let fd = match at {
                        WatchAt::Personal(u) => crate::photos::real_home(&sys_root, &u).and_then(|h| crate::photos_mount::open_photos(&h, u.uid)).ok()?,
                        WatchAt::Shared(p) => std::os::fd::OwnedFd::from(std::fs::File::open(p).ok()?),
                    };
                    Some(crate::photos_watch::Source { key, fd })
                })
                .collect();
            watch.set_sources(sources);
            Ok(())
        })
        .await?;
        if !self.caught_up.swap(true, std::sync::atomic::Ordering::SeqCst) {
            // events may have been missed while rynasd was not running
            self.watch.catch_up();
        }
        for l in libs.iter().filter(|l| l.error.is_some()) {
            tracing::debug!("photos plugin: {}: {}", l.key, l.error.as_deref().unwrap_or_default());
        }
        let (path, all) = (self.paths.libraries.clone(), libs.clone());
        let rev = blocking(move || write_libraries(&path, all)).await?;
        say(&format!("{} libraries written (revision {rev})", libs.len()));
        *self.last.lock().unwrap() = Some(libs);
        let sock = self.paths.socket.clone();
        match blocking(move || poke(&sock)).await {
            Ok(None) => tracing::debug!("photos plugin: no socket: not told"),
            Ok(Some(s)) if (200..300).contains(&s) => tracing::debug!("photos plugin: told ({s})"),
            Ok(Some(s)) => tracing::warn!("photos plugin: the plugin answered {s} to the sync"),
            Err(e) => tracing::warn!("photos plugin: the plugin was not told: {e}"),
        }
        Ok(())
    }

    /// The plugin is not installed: the recorder stops, the personal libraries are unmounted
    /// and the libraries file goes (nothing at all when none of it is there).
    async fn teardown(&self, ctx: Option<&TaskCtx>) {
        self.watch.clear();
        self.caught_up.store(false, std::sync::atomic::Ordering::SeqCst);
        *self.last.lock().unwrap() = None;
        self.folders.lock().unwrap().clear();
        let (roots, file) = (self.paths.roots.clone(), self.paths.libraries.clone());
        let (mounted, had_file) = blocking(move || Ok((crate::photos::mounted_users(&crate::photos::mountinfo(), &roots), file.exists()))).await.unwrap_or_default();
        if mounted.is_empty() && !had_file {
            tracing::debug!("photos plugin: not installed: nothing to do");
            if let Some(c) = ctx {
                c.log("the Photos plugin is not installed: nothing to do");
            }
            return;
        }
        tell(ctx, "the Photos plugin is no longer installed: its libraries are taken down");
        let d = self.docker().clone();
        for name in mounted {
            match crate::photos::unmount_user(&d, &self.paths.roots, &name).await {
                Ok(()) => tell(ctx, &format!("{name}'s Photos folder unmounted")),
                Err(e) => tell(ctx, &format!("warning: {name}'s Photos folder: {e}")),
            }
        }
        if had_file {
            let file = self.paths.libraries.clone();
            if let Err(e) = blocking(move || std::fs::remove_file(&file).map_err(|e| format!("{}: {e}", file.display()))).await {
                tell(ctx, &format!("warning: {e}"));
            }
        }
    }

    /// Mounts a user's `Photos` at `<roots>/<user>` and opens it to the plugin's group; `Err`:
    /// why the library cannot be read.
    async fn personal_root(&self, d: &Arc<DockerSvc>, u: &NasUser, gid: u32, cancel: Option<&CancellationToken>) -> Result<String, String> {
        // checked here first: the helper's own error is for the log, this one for the page
        let (root, user) = (d.root.clone(), u.clone());
        blocking(move || {
            let home = crate::photos::real_home(&root, &user)?;
            let fstab = std::fs::read_to_string(rynas_docker::under(&root, "/etc/fstab")).unwrap_or_default();
            if let Some(m) = unmounted_above(&home, &fstab, &crate::photos::mountinfo()) {
                return Err(format!("the home {} cannot be reached: {m} is not mounted", user.home));
            }
            crate::photos_mount::open_photos(&home, user.uid).map(drop)
        })
        .await?;
        crate::photos::mount_user(d, &self.paths.roots, u, Some(gid), cancel).await?;
        Ok(self.paths.roots.join(&u.name).to_string_lossy().into_owned())
    }

    /// Lets the plugin's group read a shared folder: a read entry in the share's permissions,
    /// then a read ACL on what is already there; `Err`: why the library cannot be read.
    async fn shared_root(&self, d: &Arc<DockerSvc>, who: &str, share: &Share, gid: u32, ctx: Option<&TaskCtx>) -> Result<String, String> {
        if share.path.is_empty() {
            return Err("the share has no folder yet".into());
        }
        let real = rynas_docker::under(&d.root, &share.path);
        let (r, fstab, encrypted) = (real.clone(), rynas_docker::under(&d.root, "/etc/fstab"), share.encrypted);
        let there = blocking(move || {
            let mounts = crate::photos::mountinfo();
            let locked = encrypted && !crate::photos_mount::is_mount_point(&mounts, &r);
            Ok(r.is_dir() && !locked && unmounted_above(&r, &std::fs::read_to_string(fstab).unwrap_or_default(), &mounts).is_none())
        });
        if !there.await.unwrap_or(false) {
            return Err(format!("the share's folder {} is not there (a volume not mounted, or an encrypted folder locked)", share.path));
        }
        let subject = GrantSubject::Group(PLUGIN_USER.to_string());
        let (cfg, path, who2, log, sname) = (d.ops.config.clone(), share.path.clone(), who.to_string(), ctx.cloned(), share.name.clone());
        let what = format!("{PLUGIN_USER} gets read access to {sname} for the Photos plugin");
        let (denied, applied) = blocking(move || {
            let mut denied = false;
            let applied = cfg
                .apply_update(&who2, rynas_services::shares::SHARES_KEY, &what, &|l| log.as_ref().map_or((), |c| c.log(l)), |cur| {
                    let Some(cur) = cur else { return Ok(None) };
                    let doc: SharesConfig = serde_json::from_value(cur).map_err(|e| e.to_string())?;
                    denied = crate::apps::share_grant_action(&doc.shares, &path, &subject, false).1 == ShareGrantAction::Denied;
                    crate::apps::with_share_grant(&doc, &path, &subject, false).map(|d| serde_json::to_value(d).map_err(|e| e.to_string())).transpose()
                })
                .map_err(|e| e.to_string())?;
            Ok((denied, applied.is_some()))
        })
        .await?;
        if denied {
            return Err(format!("the share denies the group {PLUGIN_USER}"));
        }
        let say = |m: &str| {
            tracing::info!("photos plugin: {m}");
            if let Some(c) = ctx {
                c.log(m);
            }
        };
        if applied {
            say(&format!("the share {} has a read entry for the group {PLUGIN_USER} (the Photos plugin)", share.name));
        }
        let done = GRANTED.lock().unwrap().contains(&real);
        if !done {
            let (dry, r, token) = (d.dry, real.clone(), ctx.map(|c| c.token().clone()));
            let c = blocking(move || {
                use rynas_services::idremap::{DryRemap, GroupGrant, HostRemap, RemapFs, grant};
                let fs: &dyn RemapFs = if dry { &DryRemap } else { &HostRemap };
                Ok(grant(fs, &[r], GroupGrant { gid, user: false, write: false, owner: None }, &|| token.as_ref().is_some_and(|t| t.is_cancelled())))
            })
            .await?;
            say(&format!("{}: read access for {PLUGIN_USER}: {} entries walked, {} ACLs written (folders also get a default ACL)", share.path, c.scanned, c.acl_entries));
            if c.errors > 0 {
                say(&format!("warning: {}: {} entries could not be changed: {}", share.path, c.errors, c.error_samples.join("; ")));
            } else if !c.cancelled {
                GRANTED.lock().unwrap().insert(real.clone());
            }
        }
        Ok(real.to_string_lossy().into_owned())
    }

    /// Answers 409 `plugin_not_installed` when the plugin is not installed.
    async fn require_installed(&self) -> Res<()> {
        let m = self.paths.manifest.clone();
        let ok = tokio::task::spawn_blocking(move || installed_gid(&m, &system_group).is_some()).await.map_err(Error::internal)?;
        if ok { Ok(()) } else { Err(Error::new(StatusCode::CONFLICT, error_codes::PLUGIN_NOT_INSTALLED, "the Photos plugin is not installed".into())) }
    }

    /// A sync as a task (`photos.libraries`), after saving `shared` when given.
    fn start(self: &Arc<Self>, who: &str, shared: Option<Vec<String>>) -> Res<Response> {
        let (p, who2) = (self.clone(), who.to_string());
        let id = self.docker().ops.tasks.spawn("photos.libraries", who, move |ctx| async move {
            let _g = p.lock.lock().await;
            if let Some(shares) = shared {
                let path = p.paths.shared.clone();
                let list = if shares.is_empty() { "none".to_string() } else { shares.join(", ") };
                blocking(move || save_shared(&path, &shares)).await?;
                ctx.log(&format!("shared photo libraries: {list}"));
            }
            p.sync(&who2, Some(&ctx)).await
        })?;
        Ok(accepted(id))
    }
}

// ---------------------------------------------------------------------------------------------
// routes
// ---------------------------------------------------------------------------------------------

fn plugin() -> Res<Arc<Plugin>> {
    PLUGIN.get().cloned().ok_or_else(|| Error::new(StatusCode::SERVICE_UNAVAILABLE, error_codes::BACKEND_UNAVAILABLE, "the Photos libraries are not managed by this rynasd".into()))
}

/// The services the Photos map shares with the libraries (crate::photos_map): the task list,
/// the administrators and the configuration root.
pub(crate) fn docker_svc() -> Res<Arc<DockerSvc>> {
    Ok(plugin()?.docker().clone())
}

/// Tells the Photos daemon to read its data again (after the map or the face models changed);
/// nothing when it is not installed or not managed here.
pub(crate) async fn poke_daemon() {
    if let Ok(p) = plugin() {
        let socket = p.paths.socket.clone();
        if let Ok(Err(e)) = tokio::task::spawn_blocking(move || poke(&socket)).await {
            tracing::debug!("photos: poke after a download: {e}");
        }
    }
}

/// `GET /v1/photos/libraries` (administrators).
async fn libraries_get(hd: HeaderMap) -> Res<Json<PhotosAdmin>> {
    let p = plugin()?;
    p.admin(&hd)?;
    let (paths, last) = (p.paths.clone(), p.last.lock().unwrap().clone());
    let out = tokio::task::spawn_blocking(move || -> Result<PhotosAdmin, String> {
        let installed = installed_gid(&paths.manifest, &system_group).is_some();
        let shared = load_shared(&paths.shared)?;
        let libraries = last.or_else(|| read_libraries(&paths.libraries).map(|f| f.libraries)).unwrap_or_default();
        Ok(PhotosAdmin { installed, shared, libraries })
    })
    .await
    .map_err(Error::internal)?
    .map_err(Error::internal)?;
    Ok(Json(out))
}

/// `PUT /v1/photos/libraries/shared` (administrators): saves the choice and syncs, as a task.
async fn shared_put(hd: HeaderMap, body: Result<Json<SharedLibraries>, JsonRejection>) -> Res<Response> {
    let p = plugin()?;
    let who = p.admin(&hd)?;
    let Json(req) = body?;
    p.require_installed().await?;
    let cfg = p.docker().ops.config.clone();
    let doc = tokio::task::spawn_blocking(move || applied_shares(&cfg)).await.map_err(Error::internal)?.map_err(Error::internal)?;
    let shares = check_shares(&req.shares, &doc).map_err(|e| Error::invalid("shares", e))?;
    audit(&who, "libraries-shared", &if shares.is_empty() { "none".to_string() } else { shares.join(",") });
    p.start(&who, Some(shares))
}

/// `POST /v1/photos/sync` (administrators): a sync as a task.
async fn sync_post(hd: HeaderMap) -> Res<Response> {
    let p = plugin()?;
    let who = p.admin(&hd)?;
    p.require_installed().await?;
    audit(&who, "libraries-sync", "all");
    p.start(&who, None)
}

pub fn router() -> Router {
    Router::new()
        .route("/v1/photos/libraries", get(libraries_get))
        .route("/v1/photos/libraries/shared", put(shared_put))
        .route("/v1/photos/sync", post(sync_post))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rynas_api_types::{Access, PrincipalKind};

    fn user(name: &str) -> NasUser {
        NasUser { name: name.into(), uid: 1000, gid: 100, home: format!("/home/{name}") }
    }

    fn perm(kind: PrincipalKind, name: &str, access: Access) -> Permission {
        Permission { kind, name: name.into(), access }
    }

    fn share(name: &str, permissions: Vec<Permission>) -> Share {
        Share { name: name.into(), path: format!("/volume1/{name}"), permissions, ..Default::default() }
    }

    #[test]
    fn readers_and_writers_follow_the_share_matrix() {
        use rynas_api_types::PrincipalKind::{Group, User};
        let users = vec![
            ("ann".to_string(), vec!["family".to_string()]),
            ("bob".to_string(), vec!["family".to_string(), "staff".to_string()]),
            ("cid".to_string(), vec!["family".to_string()]),
            ("dan".to_string(), vec![]),
        ];
        let perms = vec![perm(Group, "family", Access::Ro), perm(Group, "staff", Access::Rw), perm(User, "cid", Access::Deny)];
        let (r, w) = access_lists("photos", &perms, &users);
        assert_eq!(r, ["ann", "bob"], "a deny wins over a group's read, no entry no access");
        assert_eq!(w, ["bob"], "writers are a subset of the readers");
        // an explicit RO of the user does not hide the RW of a group
        let perms = vec![perm(User, "ann", Access::Ro), perm(Group, "family", Access::Rw)];
        let (r, w) = access_lists("photos", &perms, &users);
        assert_eq!((r.len(), w.len()), (3, 3));
        // an empty matrix names nobody
        assert_eq!(access_lists("photos", &[], &users), (vec![], vec![]));
        // the spec carries them
        let s = shared_spec(&share("photos", vec![perm(Group, "staff", Access::Rw)]), &users, Some("/volume1/photos".into()), None);
        assert_eq!((s.key.as_str(), s.kind, s.readers.as_slice(), s.writers.as_slice()), ("shared:photos", LibraryKind::Shared, &["bob".to_string()][..], &["bob".to_string()][..]));
        let p = personal_spec("ann", None, Some("no Photos folder yet".into()));
        assert_eq!((p.key.as_str(), p.readers, p.writers, p.root), ("personal:ann", vec!["ann".to_string()], vec!["ann".to_string()], None));
    }

    #[test]
    fn libraries_file_grows_its_revision_and_is_readable_by_all() {
        use std::os::unix::fs::MetadataExt;
        let t = tempfile::tempdir().unwrap();
        let p = t.path().join("run/rynas/photos/libraries.json");
        assert!(read_libraries(&p).is_none());
        assert_eq!(write_libraries(&p, vec![personal_spec("ann", Some("/r/ann".into()), None)]).unwrap(), 1);
        assert_eq!(write_libraries(&p, vec![]).unwrap(), 2);
        let f = read_libraries(&p).unwrap();
        assert_eq!((f.revision, f.libraries.len()), (2, 0));
        assert_eq!(std::fs::metadata(&p).unwrap().mode() & 0o777, 0o644);
        assert_eq!(std::fs::metadata(p.parent().unwrap()).unwrap().mode() & 0o777, 0o755);
        assert!(!p.with_extension("json.tmp").exists());
        // a damaged file starts again from 1
        std::fs::write(&p, "{").unwrap();
        assert_eq!(write_libraries(&p, vec![]).unwrap(), 1);
        // a link where the folder should be is refused
        let link = t.path().join("link");
        std::os::unix::fs::symlink(t.path(), &link).unwrap();
        assert!(root_dir(&link).unwrap_err().contains("not a folder"));
    }

    #[test]
    fn installed_needs_the_manifest_and_the_group() {
        let t = tempfile::tempdir().unwrap();
        let paths = Paths::new(t.path(), &t.path().join("state/photos"));
        assert_eq!(paths.libraries, t.path().join("run/rynas/photos/libraries.json"));
        assert_eq!(paths.roots, t.path().join("run/rynas/photos/roots"));
        assert_eq!(paths.shared, t.path().join("state/photos/shared.json"));
        let group = |n: &str| (n == PLUGIN_USER).then_some(990);
        let none = |_: &str| None;
        assert_eq!(installed_gid(&paths.manifest, &group), None, "no manifest");
        std::fs::create_dir_all(paths.manifest.parent().unwrap()).unwrap();
        std::fs::write(&paths.manifest, "id = \"photos\"\n").unwrap();
        assert_eq!(installed_gid(&paths.manifest, &none), None, "no group");
        assert_eq!(installed_gid(&paths.manifest, &group), Some(990));
    }

    #[test]
    fn gone_users_are_unmounted_and_the_choice_follows_the_shares() {
        let mounted: BTreeSet<String> = ["ann".to_string(), "old".to_string()].into();
        assert_eq!(gone_users(&[user("ann"), user("bob")], &mounted), ["old"]);
        assert!(gone_users(&[user("ann"), user("old")], &mounted).is_empty());
        let cfg = SharesConfig { shares: vec![share("photos", vec![]), share("family", vec![])], ..Default::default() };
        let names = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(check_shares(&names(&["family", "photos", "family"]), &cfg).unwrap(), ["family", "photos"]);
        assert_eq!(check_shares(&names(&["gone"]), &cfg).unwrap_err(), "no share gone");
        assert_eq!(existing_shares(&names(&["gone", "photos"]), &cfg), ["photos"]);
        // the choice survives on disk; a damaged file is an error, never "nothing chosen"
        let t = tempfile::tempdir().unwrap();
        let p = t.path().join("photos/shared.json");
        assert!(load_shared(&p).unwrap().is_empty());
        save_shared(&p, &names(&["photos"])).unwrap();
        assert_eq!(load_shared(&p).unwrap(), ["photos"]);
        std::fs::write(&p, "[").unwrap();
        assert!(load_shared(&p).unwrap_err().contains("damaged"));
    }

    #[test]
    fn uploads_sync_at_most_once_a_minute() {
        let now = Instant::now();
        assert_eq!(upload_wait(None, now), Duration::ZERO);
        assert_eq!(upload_wait(Some(now), now + Duration::from_secs(20)), Duration::from_secs(40));
        assert_eq!(upload_wait(Some(now), now + Duration::from_secs(90)), Duration::ZERO);
    }

    #[test]
    fn the_plugin_is_poked_only_through_its_socket() {
        let t = tempfile::tempdir().unwrap();
        let sock = t.path().join("photos.sock");
        assert_eq!(poke(&sock).unwrap(), None, "no socket: nobody to tell");
        let l = std::os::unix::net::UnixListener::bind(&sock).unwrap();
        let h = std::thread::spawn(move || {
            let (mut s, _) = l.accept().unwrap();
            let mut buf = [0u8; 1024];
            let n = s.read(&mut buf).unwrap();
            s.write_all(b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\n\r\n").unwrap();
            String::from_utf8_lossy(&buf[..n]).into_owned()
        });
        assert_eq!(poke(&sock).unwrap(), Some(204));
        let req = h.join().unwrap();
        assert!(req.starts_with(&format!("POST {INTERNAL_SYNC} HTTP/1.1\r\n")), "{req}");
        assert!(req.contains("Content-Length: 0"));
    }

    #[test]
    fn changes_are_posted_with_their_body() {
        use rynas_api_types::photos::internal::INTERNAL_CHANGED;
        let t = tempfile::tempdir().unwrap();
        let sock = t.path().join("photos.sock");
        let l = std::os::unix::net::UnixListener::bind(&sock).unwrap();
        let h = std::thread::spawn(move || {
            let (mut s, _) = l.accept().unwrap();
            let mut req = Vec::new();
            let mut buf = [0u8; 1024];
            while !String::from_utf8_lossy(&req).ends_with("}]}") {
                let n = s.read(&mut buf).unwrap();
                if n == 0 {
                    break;
                }
                req.extend_from_slice(&buf[..n]);
            }
            s.write_all(b"HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\n\r\n").unwrap();
            String::from_utf8_lossy(&req).into_owned()
        });
        let body = br#"{"changes":[{"library":"personal:ann","dirs":["2024"]}]}"#;
        assert_eq!(post_json(&sock, INTERNAL_CHANGED, body).unwrap(), Some(202));
        let req = h.join().unwrap();
        assert!(req.starts_with(&format!("POST {INTERNAL_CHANGED} HTTP/1.1\r\n")), "{req}");
        assert!(req.contains(&format!("Content-Length: {}", body.len())) && req.contains("application/json"), "{req}");
        assert!(req.ends_with(std::str::from_utf8(body).unwrap()), "{req}");
    }

    #[test]
    fn uploads_name_their_folder_in_the_library() {
        assert_eq!(upload_dir("/home/Photos"), Some(String::new()));
        assert_eq!(upload_dir("/home/Photos/"), Some(String::new()));
        assert_eq!(upload_dir("/home/Photos/2024/05/"), Some("2024/05".into()));
        assert_eq!(upload_dir("/home/Photos2024"), None);
        assert_eq!(upload_dir("/home/Documents"), None);
    }

    #[test]
    fn a_library_that_comes_with_a_mount_is_a_change() {
        let table = "30 1 9:2 / /volume1 rw shared:9 - btrfs /dev/md2 rw\n\
                     40 30 0:50 / /volume1/private rw - fuse.gocryptfs /volume1/.rynas-crypt/private rw\n\
                     41 1 0:51 / /var/lib/docker/overlay2/x/merged rw - overlay overlay rw\n\
                     42 1 0:52 / /run rw - tmpfs tmpfs rw\n";
        let m = data_mounts(table);
        assert_eq!(m.len(), 2, "{m:?}");
        assert!(m[0].contains(" /volume1 ") && m[1].contains(" /volume1/private "));

        // a share that is a mount point, its disk away: not an empty library
        let fstab = "UUID=1 / ext4 defaults 0 1\nUUID=2 /volume1 btrfs nofail 0 0\nUUID=3 /rynas-test-away btrfs nofail 0 0\nUUID=4 none swap sw 0 0\n";
        let away = |p: &str| unmounted_above(Path::new(p), fstab, table);
        assert_eq!(away("/rynas-test-away").as_deref(), Some("/rynas-test-away"));
        assert_eq!(away("/rynas-test-away/family").as_deref(), Some("/rynas-test-away"));
        assert_eq!((away("/volume1/family"), away("/rynas-test-away2"), away("/srv/x")), (None, None, None));

        let t = tempfile::tempdir().unwrap();
        let (a, b) = (t.path().join("a"), t.path().join("b"));
        std::fs::create_dir(&a).unwrap();
        let seen = folder_ids([a.clone(), b.clone()]);
        assert!(seen[0].1.is_some() && seen[1].1.is_none());
        assert_eq!(folder_ids([a.clone(), b.clone()]), seen, "nothing came or went");
        std::fs::create_dir(&b).unwrap();
        assert_ne!(folder_ids([a, b]), seen);
    }

    #[test]
    fn install_and_removal_are_seen_in_the_plugins_folders() {
        let paths = Paths::new(Path::new("/"), Path::new("/var/lib/rynas/photos"));
        let dirs = install_dirs(&paths);
        let names: Vec<(String, Option<&str>)> = dirs.iter().map(|(d, n)| (d.to_string_lossy().into_owned(), *n)).collect();
        assert_eq!(
            names,
            vec![
                ("/usr/share/rynas/plugins/photos".to_string(), Some("manifest.toml")),
                ("/usr/share/rynas/plugins".to_string(), Some("photos")),
                ("/run/rynas/plugins".to_string(), Some("photos.sock")),
                ("/usr/share/rynas".to_string(), Some("plugins")),
                ("/run/rynas".to_string(), Some("plugins")),
            ]
        );
        let ev = |wd: i32, mask: u32, name: &str| {
            let mut b = Vec::new();
            b.extend_from_slice(&wd.to_ne_bytes());
            b.extend_from_slice(&mask.to_ne_bytes());
            b.extend_from_slice(&0u32.to_ne_bytes());
            let mut n = name.as_bytes().to_vec();
            n.resize(n.len().div_ceil(16).max(1) * 16, 0);
            b.extend_from_slice(&(n.len() as u32).to_ne_bytes());
            b.extend_from_slice(&n);
            b
        };
        let wds: std::collections::HashMap<i32, Option<&'static str>> = [(1, Some("manifest.toml")), (2, Some("plugins"))].into_iter().collect();
        assert!(install_events(&ev(1, libc::IN_MOVED_TO, "manifest.toml"), &wds));
        assert!(!install_events(&ev(1, libc::IN_CREATE, "manifest.toml.dpkg-new"), &wds));
        assert!(!install_events(&[ev(2, libc::IN_CREATE, "rynasd.pid"), ev(9, libc::IN_CREATE, "plugins")].concat(), &wds));
        assert!(install_events(&[ev(2, libc::IN_CREATE, "other"), ev(2, libc::IN_DELETE, "plugins")].concat(), &wds));
        assert!(install_events(&ev(-1, libc::IN_Q_OVERFLOW, ""), &wds));
    }
}
