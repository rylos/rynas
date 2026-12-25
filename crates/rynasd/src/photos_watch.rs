//! The Photos plugin's change recorder, rynasd's side (`docs/photos/01-architecture.md` §2, M1c).
//!
//! The plugin's daemon exits when idle, so it cannot watch the libraries itself: rynasd, which
//! runs all the time as root, records which folders changed and tells the plugin
//! ([`INTERNAL_CHANGED`]); systemd starts the plugin on that request and it walks only those
//! folders.
//!
//! - **Events**: one fanotify group reporting the folder's handle and the entry's name
//!   (`FAN_REPORT_DFID_NAME`; else `FAN_REPORT_FID`: the folder only), with a filesystem mark on
//!   the filesystem of every library's folder (personal: the user's real `Photos`, not the
//!   plugin's read-only mount; shared: the share's folder; a btrfs subvolume, which the kernel
//!   refuses with `EXDEV`, through a detached mount of the filesystem's top level, closed once
//!   the mark is placed: [`btrfs_top`]). Creations, deletions, moves and
//!   files closed after writing. The kernel queues them: while nothing changes rynasd does no
//!   I/O at all (no polling, no timer).
//! - **Paths**: a folder's handle is opened through a descriptor of a library on the same
//!   filesystem (`open_by_handle_at`) and named by `/proc/self/fd`; names are cached (bounded,
//!   emptied when a folder moves or goes). Events outside the libraries, and in or about hidden
//!   and system entries ([`skipped_name`]), are dropped. Writes through the NAS's own file
//!   servers (SMB, NFS, SFTP, the file manager) are local writes and are seen; folders mounted
//!   from another machine never produce events.
//! - **Debounce** ([`Pending`]): per library, sent [`QUIET`] after the last event, at most
//!   [`MAX_WAIT`] after the first; a folder below another one already queued is merged into it;
//!   past [`MAX_DIRS`] folders the whole library is walked. A copy of a thousand photos is one
//!   request.
//! - **Missed events**: after rynasd's start, and after a full kernel queue
//!   (`FAN_Q_OVERFLOW`), every library is walked again once its disks are awake
//!   ([`Watch::catch_up`] through [`crate::disk_standby::when_awake`]): never a spin-up for it.
//! - **Without fanotify** (an old kernel, a filesystem refusing the mark): the outcome is
//!   logged when it changes; uploads through rynas still queue their folder
//!   ([`Watch::changed`]) and the catch-up still runs.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ffi::CString;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rynas_api_types::photos::internal::{Changed, INTERNAL_CHANGED, LibraryChanges};
use tokio::io::unix::AsyncFd;
use tokio::sync::Notify;
use tokio::time::Instant;

/// A library's changes go this long after its last event.
pub const QUIET: Duration = Duration::from_secs(3);
/// …and at most this long after its first one (a copy that never pauses).
pub const MAX_WAIT: Duration = Duration::from_secs(30);
/// More folders than this in one request: the whole library.
pub const MAX_DIRS: usize = 256;
/// Folder names kept (emptied when full).
const CACHE_MAX: usize = 4096;
/// What the marks ask for.
const MASK: u64 = libc::FAN_CREATE | libc::FAN_DELETE | libc::FAN_MOVED_FROM | libc::FAN_MOVED_TO | libc::FAN_CLOSE_WRITE | libc::FAN_ONDIR;
/// `struct fanotify_event_metadata`.
const META_LEN: usize = 24;
/// `btrfs` (`statfs.f_type`).
const BTRFS_MAGIC: i64 = 0x9123_683e;

/// Names never indexed, so their events are dropped: hidden names (temporary files of most
/// copy tools and sync clients too), every `@…` (a NAS's own folders: thumbnails, recycle
/// bins), the snapshot and recycle folders of shares, partial downloads. The plugin's walk
/// skips the same folders.
pub use rynas_api_types::photos::internal::skipped_name;

/// `d` is `anc` or below it (`/`-separated, relative).
fn within(d: &str, anc: &str) -> bool {
    anc.is_empty() || d == anc || (d.starts_with(anc) && d.as_bytes().get(anc.len()) == Some(&b'/'))
}

/// `p` is the folder `root` or below it (both absolute).
fn under(p: &str, root: &str) -> bool {
    p.strip_prefix(root).is_some_and(|r| r.is_empty() || r.starts_with('/'))
}

/// The library and the folder (relative to its root, `""`: the root) to walk again for an
/// event in folder `dir` (absolute) about entry `name`; `new_dir`: the entry is a folder that
/// appeared (created or moved in): that folder is walked, not its parent. `None`: outside every
/// library (`sources`: key and absolute folder), or in or about a skipped entry.
pub fn locate(sources: &[(String, String)], dir: &str, name: Option<&[u8]>, new_dir: bool) -> Option<(String, String)> {
    let (key, root) = sources.iter().filter(|(_, p)| under(dir, p)).max_by_key(|(_, p)| p.len())?;
    let rel = dir[root.len()..].trim_start_matches('/');
    if rel.split('/').filter(|c| !c.is_empty()).any(|c| skipped_name(c.as_bytes())) {
        return None;
    }
    if let Some(n) = name {
        if skipped_name(n) {
            return None;
        }
        if new_dir && let Ok(n) = std::str::from_utf8(n) {
            let joined = if rel.is_empty() { n.to_string() } else { format!("{rel}/{n}") };
            return Some((key.clone(), joined));
        }
    }
    Some((key.clone(), rel.to_string()))
}

// ---------------------------------------------------------------------------------------------
// debounce
// ---------------------------------------------------------------------------------------------

#[derive(Debug)]
struct Lib {
    first: Instant,
    last: Instant,
    dirs: BTreeSet<String>,
    whole: bool,
}

/// The changes waiting per library (see the module's documentation).
#[derive(Debug, Default)]
pub struct Pending {
    libs: BTreeMap<String, Lib>,
}

impl Pending {
    /// Queues folder `dir` of library `key` (`""`: the whole library).
    pub fn add(&mut self, key: &str, dir: &str, now: Instant) {
        let l = self.libs.entry(key.to_string()).or_insert_with(|| Lib { first: now, last: now, dirs: BTreeSet::new(), whole: false });
        l.last = now;
        if l.whole || l.dirs.iter().any(|d| within(dir, d)) {
            return;
        }
        if dir.is_empty() {
            l.whole = true;
            l.dirs.clear();
            return;
        }
        l.dirs.retain(|d| !within(d, dir));
        l.dirs.insert(dir.to_string());
        if l.dirs.len() > MAX_DIRS {
            l.whole = true;
            l.dirs.clear();
        }
    }

    /// When the next library is due (`None`: nothing waits).
    pub fn next_due(&self) -> Option<Instant> {
        self.libs.values().map(|l| (l.last + QUIET).min(l.first + MAX_WAIT)).min()
    }

    /// Takes the libraries due at `now`.
    pub fn take_due(&mut self, now: Instant) -> Vec<LibraryChanges> {
        let due: Vec<String> = self.libs.iter().filter(|(_, l)| (l.last + QUIET).min(l.first + MAX_WAIT) <= now).map(|(k, _)| k.clone()).collect();
        due.into_iter()
            .filter_map(|k| {
                let l = self.libs.remove(&k)?;
                Some(LibraryChanges { library: k, dirs: if l.whole { vec![String::new()] } else { l.dirs.into_iter().collect() } })
            })
            .collect()
    }

    /// Keeps only the libraries in `keys`.
    pub fn retain(&mut self, keys: &BTreeSet<String>) {
        self.libs.retain(|k, _| keys.contains(k));
    }

    pub fn is_empty(&self) -> bool {
        self.libs.is_empty()
    }
}

// ---------------------------------------------------------------------------------------------
// fanotify records
// ---------------------------------------------------------------------------------------------

/// The folder an event names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirRef {
    pub fsid: [i32; 2],
    /// `struct file_handle`, its two header fields included.
    pub handle: Vec<u8>,
    /// The entry's name (`FAN_REPORT_DFID_NAME` only).
    pub name: Option<Vec<u8>>,
}

/// One event read from the group.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawEvent {
    pub mask: u64,
    /// `None`: an event without a handle (`FAN_Q_OVERFLOW`).
    pub dir: Option<DirRef>,
}

fn u16_at(b: &[u8], i: usize) -> u16 {
    u16::from_ne_bytes([b[i], b[i + 1]])
}
fn u32_at(b: &[u8], i: usize) -> u32 {
    u32::from_ne_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]])
}

/// The events of one `read` of a group that reports handles; a damaged record ends the batch.
pub fn parse(buf: &[u8]) -> Vec<RawEvent> {
    let mut out = Vec::new();
    let mut off = 0;
    while off + META_LEN <= buf.len() {
        let len = u32_at(buf, off) as usize;
        let meta_len = u16_at(buf, off + 6) as usize;
        if len < META_LEN || off + len > buf.len() || meta_len < META_LEN || meta_len > len {
            break;
        }
        let mask = u64::from_ne_bytes(buf[off + 8..off + 16].try_into().unwrap_or_default());
        let (mut i, end) = (off + meta_len, off + len);
        let mut dir = None;
        while i + 4 <= end {
            let (ty, ilen) = (buf[i], u16_at(buf, i + 2) as usize);
            if ilen < 4 || i + ilen > end {
                break;
            }
            if dir.is_none() && matches!(ty, libc::FAN_EVENT_INFO_TYPE_FID | libc::FAN_EVENT_INFO_TYPE_DFID_NAME | libc::FAN_EVENT_INFO_TYPE_DFID) {
                dir = dir_ref(&buf[i..i + ilen], ty == libc::FAN_EVENT_INFO_TYPE_DFID_NAME);
            }
            i += ilen;
        }
        out.push(RawEvent { mask, dir });
        off += len;
    }
    out
}

/// A handle record: header (4), fsid (8), `struct file_handle` (8 + bytes), the name (NUL
/// ended) when `named`.
fn dir_ref(rec: &[u8], named: bool) -> Option<DirRef> {
    if rec.len() < 20 {
        return None;
    }
    let fsid = [u32_at(rec, 4) as i32, u32_at(rec, 8) as i32];
    let hend = 20 + u32_at(rec, 12) as usize;
    if hend > rec.len() {
        return None;
    }
    let name = if named {
        let n = &rec[hend..];
        Some(n[..n.iter().position(|b| *b == 0).unwrap_or(n.len())].to_vec()).filter(|n| !n.is_empty())
    } else {
        None
    };
    Some(DirRef { fsid, handle: rec[12..hend].to_vec(), name })
}

// ---------------------------------------------------------------------------------------------
// system calls
// ---------------------------------------------------------------------------------------------

fn os_err() -> std::io::Error {
    std::io::Error::last_os_error()
}

/// A fanotify group: with names, else folders only; the second value says which.
fn init() -> Result<(OwnedFd, &'static str), String> {
    let mut last = String::new();
    for (report, what) in [(libc::FAN_REPORT_DFID_NAME, "folders and names"), (libc::FAN_REPORT_FID, "folders only")] {
        // SAFETY: plain system call; the descriptor is owned below
        let fd = unsafe { libc::fanotify_init(libc::FAN_CLASS_NOTIF | libc::FAN_CLOEXEC | libc::FAN_NONBLOCK | report, (libc::O_RDONLY | libc::O_LARGEFILE | libc::O_CLOEXEC) as u32) };
        if fd >= 0 {
            // SAFETY: a fresh descriptor nobody else owns
            return Ok((unsafe { OwnedFd::from_raw_fd(fd) }, what));
        }
        last = os_err().to_string();
    }
    Err(last)
}

/// `/proc/self/fd/<fd>`: the descriptor's own folder, whatever happened to its path.
fn proc_path(fd: RawFd) -> CString {
    CString::new(format!("/proc/self/fd/{fd}")).unwrap_or_default()
}

fn mark(fan: RawFd, flags: libc::c_uint, mask: u64, target: Option<RawFd>) -> std::io::Result<()> {
    let path = target.map(proc_path);
    let p = path.as_ref().map_or(std::ptr::null(), |c| c.as_ptr());
    // SAFETY: plain system call with a NUL-terminated path or NULL
    if unsafe { libc::fanotify_mark(fan, flags, mask, libc::AT_FDCWD, p) } == 0 { Ok(()) } else { Err(os_err()) }
}

/// A readable descriptor of the folder behind `fd` (an `O_PATH` one is not enough for
/// `open_by_handle_at`).
fn reopen(fd: RawFd) -> std::io::Result<OwnedFd> {
    // SAFETY: plain openat of "." below a descriptor; the result is owned below
    let r = unsafe { libc::openat(fd, c".".as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC) };
    if r < 0 {
        return Err(os_err());
    }
    // SAFETY: a fresh descriptor nobody else owns
    Ok(unsafe { OwnedFd::from_raw_fd(r) })
}

/// The filesystem id and type of `fd` (`statfs`).
// `f_type`'s type differs between architectures
#[allow(clippy::unnecessary_cast)]
fn fs_of(fd: RawFd) -> Option<([i32; 2], i64)> {
    let mut st = std::mem::MaybeUninit::<libc::statfs>::uninit();
    // SAFETY: fstatfs fills the struct on success
    if unsafe { libc::fstatfs(fd, st.as_mut_ptr()) } != 0 {
        return None;
    }
    // SAFETY: filled above
    let st = unsafe { st.assume_init() };
    // SAFETY: `fsid_t` is two ints (its fields are private in libc)
    let fsid: [i32; 2] = unsafe { std::mem::transmute(st.f_fsid) };
    Some((fsid, st.f_type as i64))
}

/// Where `fd` is (`None`: unknown, or a folder deleted since).
fn fd_path(fd: RawFd) -> Option<String> {
    let p = std::fs::read_link(format!("/proc/self/fd/{fd}")).ok()?.into_os_string().into_string().ok()?;
    (!p.ends_with(" (deleted)")).then_some(p)
}

fn is_dir(fd: RawFd) -> bool {
    let mut st = std::mem::MaybeUninit::<libc::stat>::uninit();
    // SAFETY: fstat fills the struct on success
    unsafe { libc::fstat(fd, st.as_mut_ptr()) == 0 && st.assume_init().st_mode & libc::S_IFMT == libc::S_IFDIR }
}

/// The block device a descriptor's filesystem was mounted from (`/proc/self/fdinfo` gives its
/// mount, `/proc/self/mountinfo` that mount's source).
fn mount_source(fd: RawFd) -> Option<String> {
    let info = std::fs::read_to_string(format!("/proc/self/fdinfo/{fd}")).ok()?;
    let id = info.lines().find_map(|l| l.strip_prefix("mnt_id:"))?.trim().to_string();
    let mounts = std::fs::read_to_string("/proc/self/mountinfo").ok()?;
    mountinfo_source(&mounts, &id)
}

/// The source of mount `id` in a `mountinfo` text (the field after the ` - ` separator and the
/// type), a `/dev/...` path only.
fn mountinfo_source(mounts: &str, id: &str) -> Option<String> {
    let line = mounts.lines().find(|l| l.split(' ').next() == Some(id))?;
    let (_, tail) = line.split_once(" - ")?;
    let src = tail.split(' ').nth(1)?;
    src.starts_with("/dev/").then(|| src.replace("\\040", " "))
}

/// A detached, read-only mount of the btrfs top level (subvolume 5) of the filesystem behind
/// `fd`: it is in no mount table and the descriptor is closed once the mark is placed (a
/// filesystem mark lives on the superblock, which the mount only reaches). The kernel refuses
/// a filesystem mark through a subvolume whose id differs from the superblock's (`EXDEV`); the
/// top level carries the superblock's own id, and events still report the subvolume's.
fn btrfs_top(fd: RawFd) -> std::io::Result<OwnedFd> {
    const FSOPEN_CLOEXEC: libc::c_uint = 1;
    const FSCONFIG_SET_STRING: libc::c_uint = 1;
    const FSCONFIG_CMD_CREATE: libc::c_uint = 6;
    const FSMOUNT_CLOEXEC: libc::c_uint = 1;
    const MOUNT_ATTR: libc::c_uint = 0x1 | 0x2 | 0x4 | 0x8; // read-only, nosuid, nodev, noexec
    let src = mount_source(fd).ok_or_else(|| std::io::Error::other("its block device is unknown"))?;
    let src = CString::new(src).map_err(std::io::Error::other)?;
    // SAFETY: plain system calls with NUL-terminated strings; every descriptor is owned at once
    unsafe {
        let fs = libc::syscall(libc::SYS_fsopen, c"btrfs".as_ptr(), FSOPEN_CLOEXEC);
        if fs < 0 {
            return Err(os_err());
        }
        let fs = OwnedFd::from_raw_fd(fs as RawFd);
        for (k, v) in [(c"source", src.as_c_str()), (c"subvolid", c"5")] {
            if libc::syscall(libc::SYS_fsconfig, fs.as_raw_fd(), FSCONFIG_SET_STRING, k.as_ptr(), v.as_ptr(), 0) < 0 {
                return Err(os_err());
            }
        }
        if libc::syscall(libc::SYS_fsconfig, fs.as_raw_fd(), FSCONFIG_CMD_CREATE, std::ptr::null::<libc::c_char>(), std::ptr::null::<libc::c_void>(), 0) < 0 {
            return Err(os_err());
        }
        let m = libc::syscall(libc::SYS_fsmount, fs.as_raw_fd(), FSMOUNT_CLOEXEC, MOUNT_ATTR);
        if m < 0 {
            return Err(os_err());
        }
        Ok(OwnedFd::from_raw_fd(m as RawFd))
    }
}

/// Opens a handle (`struct file_handle` bytes) through `mount` (`O_PATH`).
fn open_handle(mount: RawFd, handle: &[u8]) -> std::io::Result<OwnedFd> {
    // aligned for the struct's ints
    let mut buf = vec![0u64; handle.len().div_ceil(8)];
    // SAFETY: the buffer holds at least `handle.len()` bytes
    unsafe { std::ptr::copy_nonoverlapping(handle.as_ptr(), buf.as_mut_ptr().cast::<u8>(), handle.len()) };
    // SAFETY: a complete `struct file_handle`; the descriptor is owned below
    let fd = unsafe { libc::open_by_handle_at(mount, buf.as_mut_ptr().cast::<libc::file_handle>(), libc::O_PATH | libc::O_CLOEXEC) };
    if fd < 0 {
        return Err(os_err());
    }
    // SAFETY: a fresh descriptor nobody else owns
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

// ---------------------------------------------------------------------------------------------
// the recorder
// ---------------------------------------------------------------------------------------------

/// A library's folder, opened by the caller (it checked the owner and that it is no link).
pub struct Source {
    pub key: String,
    pub fd: OwnedFd,
}

struct Src {
    key: String,
    /// Readable: the mount descriptor of `open_by_handle_at`.
    fd: OwnedFd,
    path: String,
    fsid: [i32; 2],
    btrfs: bool,
    /// Its filesystem carries a mark of the group.
    watched: bool,
}

#[derive(Default)]
struct State {
    sources: Vec<Src>,
    cache: HashMap<Vec<u8>, String>,
    pending: Pending,
    /// Libraries waiting for their disks before a catch-up walk.
    catching: BTreeSet<String>,
    /// What the last marking said (logged when it changes).
    outcome: String,
}

struct Inner {
    fan: Option<AsyncFd<OwnedFd>>,
    socket: PathBuf,
    state: Mutex<State>,
    wake: Notify,
}

/// The recorder (cheap to clone).
#[derive(Clone)]
pub struct Watch {
    inner: Arc<Inner>,
}

impl Watch {
    /// Starts the recorder (in a runtime): with `enabled` false (a dry system, tests) or
    /// without fanotify only [`Watch::changed`] and [`Watch::catch_up`] queue changes.
    /// `socket`: the plugin's.
    pub fn start(socket: PathBuf, enabled: bool) -> Self {
        let fan = if enabled {
            // SAFETY: the `OwnedFd` keeps its descriptor open, unchanged, until the `AsyncFd` drops it
            match init().and_then(|(fd, what)| unsafe { AsyncFd::register(fd) }.map(|fd| (fd, what)).map_err(|e| e.to_string())) {
                Ok((fd, what)) => {
                    tracing::info!("photos plugin: changes recorded with fanotify ({what})");
                    Some(fd)
                }
                Err(e) => {
                    tracing::warn!("photos plugin: fanotify unavailable ({e}): only uploads through rynas and a walk after each start find new photos");
                    None
                }
            }
        } else {
            None
        };
        let inner = Arc::new(Inner { fan, socket, state: Mutex::new(State::default()), wake: Notify::new() });
        if inner.fan.is_some() {
            tokio::spawn(read_loop(inner.clone()));
        }
        tokio::spawn(flush_loop(inner.clone()));
        Self { inner }
    }

    /// The libraries to record (after each sync): marks the filesystems again when they
    /// changed. Blocking (system calls): call it from a blocking thread.
    pub fn set_sources(&self, new: Vec<Source>) {
        let srcs: Vec<Src> = new
            .into_iter()
            .filter_map(|s| {
                let fd = reopen(s.fd.as_raw_fd()).map_err(|e| tracing::warn!("photos plugin: {}: {e}", s.key)).ok()?;
                let path = fd_path(fd.as_raw_fd())?;
                let (fsid, ty) = fs_of(fd.as_raw_fd())?;
                Some(Src { key: s.key, fd, path, fsid, btrfs: ty == BTRFS_MAGIC, watched: false })
            })
            .collect();
        let mut st = self.inner.state.lock().unwrap();
        let old: Vec<(String, String, [i32; 2], bool)> = st.sources.iter().map(|s| (s.key.clone(), s.path.clone(), s.fsid, s.watched)).collect();
        let same = old.len() == srcs.len() && old.iter().zip(&srcs).all(|(o, n)| o.0 == n.key && o.1 == n.path && o.2 == n.fsid);
        if same {
            // nothing moved: the marks stay; keep the new descriptors' marks state
            let mut srcs = srcs;
            for (s, o) in srcs.iter_mut().zip(&old) {
                s.watched = o.3;
            }
            st.sources = srcs;
            return;
        }
        let mut srcs = srcs;
        let mut failures = Vec::new();
        if let Some(fan) = &self.inner.fan {
            let fan = fan.get_ref().as_raw_fd();
            let _ = mark(fan, libc::FAN_MARK_FLUSH | libc::FAN_MARK_FILESYSTEM, 0, None);
            for s in &mut srcs {
                let mut r = mark(fan, libc::FAN_MARK_ADD | libc::FAN_MARK_FILESYSTEM, MASK, Some(s.fd.as_raw_fd()));
                if s.btrfs && r.as_ref().is_err_and(|e| e.raw_os_error() == Some(libc::EXDEV)) {
                    // a subvolume: the mark through the filesystem's top level
                    r = btrfs_top(s.fd.as_raw_fd()).and_then(|top| mark(fan, libc::FAN_MARK_ADD | libc::FAN_MARK_FILESYSTEM, MASK, Some(top.as_raw_fd())));
                }
                match r {
                    Ok(()) => s.watched = true,
                    Err(e) => failures.push(format!("{} ({}): {}", s.key, s.path, mark_error(&e))),
                }
            }
        }
        let keys: BTreeSet<String> = srcs.iter().map(|s| s.key.clone()).collect();
        st.pending.retain(&keys);
        st.cache.clear();
        st.sources = srcs;
        let n = st.sources.iter().filter(|s| s.watched).count();
        let outcome = if self.inner.fan.is_none() {
            String::new()
        } else if failures.is_empty() {
            format!("changes recorded in {n} of {} libraries", st.sources.len())
        } else {
            format!("changes recorded in {n} of {} libraries; not recorded: {}", st.sources.len(), failures.join("; "))
        };
        if outcome != st.outcome {
            if failures.is_empty() {
                tracing::info!("photos plugin: {outcome}");
            } else {
                tracing::warn!("photos plugin: {outcome}");
            }
            st.outcome = outcome;
        }
    }

    /// Forgets every library and removes the marks (the plugin was removed).
    pub fn clear(&self) {
        if let Some(fan) = &self.inner.fan {
            let _ = mark(fan.get_ref().as_raw_fd(), libc::FAN_MARK_FLUSH | libc::FAN_MARK_FILESYSTEM, 0, None);
        }
        let mut st = self.inner.state.lock().unwrap();
        *st = State::default();
    }

    /// Whether library `key`'s changes are recorded by the kernel.
    pub fn watched(&self, key: &str) -> bool {
        self.inner.state.lock().unwrap().sources.iter().any(|s| s.key == key && s.watched)
    }

    /// Queues folder `dir` (relative, `""`: all) of library `key` (a known one).
    pub fn changed(&self, key: &str, dir: &str) {
        let mut st = self.inner.state.lock().unwrap();
        if st.sources.iter().any(|s| s.key == key) {
            st.pending.add(key, dir.trim_matches('/'), Instant::now());
            drop(st);
            self.inner.wake.notify_one();
        }
    }

    /// Queues a walk of every library once its disks are awake (events may have been missed:
    /// rynasd was not running, the kernel's queue was full).
    pub fn catch_up(&self) {
        catch_up(&self.inner);
    }
}

fn mark_error(e: &std::io::Error) -> String {
    match e.raw_os_error() {
        Some(libc::EXDEV) => "this kernel cannot mark a filesystem that is a subvolume".into(),
        Some(libc::EINVAL | libc::ENOSYS) => "this kernel or filesystem cannot report folder changes".into(),
        Some(libc::ENODEV | libc::EOPNOTSUPP) => "the filesystem cannot report changes (no file handles)".into(),
        _ => e.to_string(),
    }
}

fn catch_up(inner: &Arc<Inner>) {
    let mut st = inner.state.lock().unwrap();
    let todo: Vec<(String, String)> = st.sources.iter().map(|s| (s.key.clone(), s.path.clone())).collect();
    for (key, path) in todo {
        if !st.catching.insert(key.clone()) {
            continue;
        }
        let inner = inner.clone();
        tokio::spawn(async move {
            let p = path.clone();
            let mount = tokio::task::spawn_blocking(move || crate::disk_standby::mount_of(&p)).await.ok().flatten();
            if let Some(m) = mount {
                // no loop of its own: woken by the standby watcher's turns that saw disk I/O
                while crate::disk_standby::when_awake(&m, Instant::now() + Duration::from_secs(30 * 86_400)).await != crate::disk_standby::Woke::Awake {}
            }
            let mut st = inner.state.lock().unwrap();
            st.catching.remove(&key);
            if st.sources.iter().any(|s| s.key == key && s.path == path) {
                st.pending.add(&key, "", Instant::now());
                drop(st);
                inner.wake.notify_one();
            }
        });
    }
}

async fn read_loop(inner: Arc<Inner>) {
    let Some(fan) = &inner.fan else { return };
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let mut guard = match fan.readable().await {
            Ok(g) => g,
            Err(e) => {
                tracing::warn!("photos plugin: change events: {e}");
                return;
            }
        };
        let r = guard.try_io(|fd| {
            // SAFETY: read into a buffer of that length
            let n = unsafe { libc::read(fd.get_ref().as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
            if n < 0 { Err(os_err()) } else { Ok(n as usize) }
        });
        match r {
            Ok(Ok(n)) => {
                let events = parse(&buf[..n]);
                if handle(&inner, &events) {
                    catch_up(&inner);
                }
            }
            Ok(Err(e)) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Ok(Err(e)) => {
                tracing::warn!("photos plugin: change events: {e}");
                return;
            }
            Err(_would_block) => {}
        }
    }
}

/// Queues what `events` changed; `true`: the kernel's queue overflowed (catch up).
fn handle(inner: &Inner, events: &[RawEvent]) -> bool {
    let mut st = inner.state.lock().unwrap();
    let (mut queued, mut overflow) = (false, false);
    let now = Instant::now();
    for ev in events {
        if ev.mask & libc::FAN_Q_OVERFLOW != 0 {
            overflow = true;
            continue;
        }
        let Some(d) = &ev.dir else { continue };
        let st = &mut *st;
        // the libraries on that filesystem; a subvolume may report another id than the
        // library's own folder: the other btrfs ones are tried after them
        let (mut cands, others): (Vec<usize>, Vec<usize>) = (0..st.sources.len()).partition(|&i| st.sources[i].fsid == d.fsid);
        cands.extend(others.into_iter().filter(|&i| st.sources[i].btrfs));
        if cands.is_empty() {
            continue;
        }
        let mut ckey = Vec::with_capacity(8 + d.handle.len());
        ckey.extend_from_slice(&d.fsid[0].to_ne_bytes());
        ckey.extend_from_slice(&d.fsid[1].to_ne_bytes());
        ckey.extend_from_slice(&d.handle);
        let dir = match st.cache.get(&ckey) {
            // "": a folder that could not be opened or named (another subvolume of a marked
            // filesystem, say): not tried again for each of its events
            Some(p) => (!p.is_empty()).then(|| p.clone()),
            None => {
                let found = cands.iter().find_map(|&i| {
                    let fd = open_handle(st.sources[i].fd.as_raw_fd(), &d.handle).ok()?;
                    let p = fd_path(fd.as_raw_fd())?;
                    // folders only (`FAN_REPORT_FID` names the file of a write)
                    let p = if is_dir(fd.as_raw_fd()) { p } else { Path::new(&p).parent()?.to_string_lossy().into_owned() };
                    // btrfs opens a folder of another subvolume too, but its path through this
                    // mount means nothing ("/"): only the library's own mount names it
                    under(&p, &st.sources[i].path).then_some(p)
                });
                if st.cache.len() >= CACHE_MAX {
                    st.cache.clear();
                }
                st.cache.insert(ckey, found.clone().unwrap_or_default());
                found
            }
        };
        // a folder gone meanwhile: its parent's own event says so
        let Some(dir) = dir else { continue };
        let ondir = ev.mask & libc::FAN_ONDIR != 0;
        if ondir && ev.mask & (libc::FAN_MOVED_FROM | libc::FAN_MOVED_TO | libc::FAN_DELETE) != 0 {
            // names below a moved or deleted folder are stale
            st.cache.clear();
        }
        let new_dir = ondir && ev.mask & (libc::FAN_CREATE | libc::FAN_MOVED_TO) != 0;
        let list: Vec<(String, String)> = st.sources.iter().map(|s| (s.key.clone(), s.path.clone())).collect();
        if let Some((key, rel)) = locate(&list, &dir, d.name.as_deref(), new_dir) {
            st.pending.add(&key, &rel, now);
            queued = true;
        }
    }
    drop(st);
    if overflow {
        tracing::warn!("photos plugin: the kernel's queue of change events overflowed: every library is walked again once its disks are awake");
    }
    if queued {
        inner.wake.notify_one();
    }
    overflow
}

async fn flush_loop(inner: Arc<Inner>) {
    loop {
        let next = inner.state.lock().unwrap().pending.next_due();
        match next {
            // nothing waits: no timer at all
            None => inner.wake.notified().await,
            Some(t) => {
                tokio::select! {
                    _ = tokio::time::sleep_until(t) => {}
                    _ = inner.wake.notified() => continue,
                }
            }
        }
        let due = inner.state.lock().unwrap().pending.take_due(Instant::now());
        if due.is_empty() {
            continue;
        }
        let what: Vec<String> = due.iter().map(|c| format!("{} ({})", c.library, if c.dirs.iter().any(String::is_empty) { "all".to_string() } else { c.dirs.len().to_string() })).collect();
        let body = match serde_json::to_vec(&Changed { changes: due }) {
            Ok(b) => b,
            Err(e) => {
                tracing::warn!("photos plugin: {e}");
                continue;
            }
        };
        let sock = inner.socket.clone();
        match tokio::task::spawn_blocking(move || crate::photos_plugin::post_json(&sock, INTERNAL_CHANGED, &body)).await {
            Ok(Ok(None)) => tracing::debug!("photos plugin: no socket: changes not told"),
            Ok(Ok(Some(s))) if (200..300).contains(&s) => tracing::debug!("photos plugin: changes told: {}", what.join(", ")),
            Ok(Ok(Some(s))) => tracing::warn!("photos plugin: the plugin answered {s} to the changes of {}", what.join(", ")),
            Ok(Err(e)) => tracing::warn!("photos plugin: the changes of {} were not told: {e}", what.join(", ")),
            Err(e) => tracing::warn!("photos plugin: {e}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn srcs() -> Vec<(String, String)> {
        vec![("personal:ann".into(), "/srv/vol1/home/ann/Photos".into()), ("shared:photos".into(), "/srv/vol1/photos".into()), ("shared:photos-old".into(), "/srv/vol1/photos/old".into())]
    }

    #[test]
    fn events_map_to_the_library_and_folder() {
        let s = srcs();
        assert_eq!(locate(&s, "/srv/vol1/home/ann/Photos", Some(b"a.jpg"), false), Some(("personal:ann".into(), String::new())));
        assert_eq!(locate(&s, "/srv/vol1/home/ann/Photos/2024/05", Some(b"a.jpg"), false), Some(("personal:ann".into(), "2024/05".into())));
        // a folder that appears is walked itself
        assert_eq!(locate(&s, "/srv/vol1/home/ann/Photos/2024", Some(b"trip"), true), Some(("personal:ann".into(), "2024/trip".into())));
        // the longest library wins; no prefix without a separator
        assert_eq!(locate(&s, "/srv/vol1/photos/old/x", None, false), Some(("shared:photos-old".into(), "x".into())));
        assert_eq!(locate(&s, "/srv/vol1/photos-2", Some(b"a.jpg"), false), None);
        assert_eq!(locate(&s, "/srv/vol1/home/ann", Some(b"Photos"), true), None);
        // skipped folders and names
        assert_eq!(locate(&s, "/srv/vol1/photos/@eaDir/a.jpg", Some(b"SYNOPHOTO_THUMB_XL.jpg"), false), None);
        assert_eq!(locate(&s, "/srv/vol1/photos/2024", Some(b".a.jpg.syncthing.tmp"), false), None);
        assert_eq!(locate(&s, "/srv/vol1/photos/2024", Some(b"a.jpg.part"), false), None);
        assert_eq!(locate(&s, "/srv/vol1/photos/#recycle", Some(b"a.jpg"), false), None);
        assert_eq!(locate(&s, "/srv/vol1/photos", Some(b"#snapshot"), true), None);
    }

    /// A folder of one subvolume opened through a library on another: the path the kernel gives
    /// ("/", or one from the filesystem's top level) is not taken for that library's.
    #[test]
    fn a_path_through_another_librarys_mount_is_refused() {
        assert!(under("/srv/vol1/photos", "/srv/vol1/photos"));
        assert!(under("/srv/vol1/photos/2026/12", "/srv/vol1/photos"));
        for p in ["/", "/@data/photos/2026/12", "/srv/vol1/photos-2", "/srv/vol1"] {
            assert!(!under(p, "/srv/vol1/photos"), "{p}");
        }
    }

    /// Two libraries on two subvolumes of one btrfs, both mounted (`RYNAS_TEST_LIBS=/mnt/a:/mnt/b`):
    /// a file written in either is told for its own folder.
    #[tokio::test]
    #[ignore = "needs root and a btrfs with two mounted subvolumes in RYNAS_TEST_LIBS"]
    async fn two_subvolumes_of_one_btrfs_are_both_recorded() {
        let libs: Vec<String> = std::env::var("RYNAS_TEST_LIBS").unwrap().split(':').map(String::from).collect();
        for order in [[0, 1], [1, 0]] {
            let w = Watch::start("/nonexistent/photos.sock".into(), true);
            let open = |i: usize| Source { key: format!("lib{i}"), fd: std::fs::File::open(&libs[i]).unwrap().into() };
            w.set_sources(order.map(open).into());
            for (i, l) in libs.iter().enumerate() {
                assert!(w.watched(&format!("lib{i}")));
                std::fs::create_dir_all(format!("{l}/2026/12")).unwrap();
            }
            tokio::time::sleep(Duration::from_millis(300)).await;
            w.inner.state.lock().unwrap().pending = Pending::default();
            for l in &libs {
                std::fs::write(format!("{l}/2026/12/new.jpg"), b"x").unwrap();
            }
            tokio::time::sleep(Duration::from_millis(300)).await;
            let mut told = w.inner.state.lock().unwrap().pending.take_due(Instant::now() + MAX_WAIT);
            told.sort_by(|a, b| a.library.cmp(&b.library));
            let want = |k: &str| LibraryChanges { library: k.into(), dirs: vec!["2026/12".into()] };
            assert_eq!(told, vec![want("lib0"), want("lib1")], "order {order:?}");
        }
    }

    #[test]
    fn skip_rules() {
        for n in [&b".hidden"[..], b"@eaDir", b"@Recycle", b"#snapshot", b"#recycle", b"lost+found", b"x.part", b"x.tmp", b"x.crdownload", b"~$doc.docx"] {
            assert!(skipped_name(n), "{}", String::from_utf8_lossy(n));
        }
        for n in [&b"IMG_0001.HEIC"[..], b"2024", b"tmp", b"part", b"x.tmpl", b"#2024"] {
            assert!(!skipped_name(n), "{}", String::from_utf8_lossy(n));
        }
    }

    #[test]
    fn changes_wait_for_quiet_and_merge() {
        let t0 = Instant::now();
        let mut p = Pending::default();
        assert_eq!(p.next_due(), None);
        p.add("personal:ann", "2024/05", t0);
        p.add("personal:ann", "2024/05/day1", t0 + Duration::from_secs(1));
        p.add("personal:ann", "2023", t0 + Duration::from_secs(2));
        assert_eq!(p.next_due(), Some(t0 + Duration::from_secs(2) + QUIET));
        assert!(p.take_due(t0 + Duration::from_secs(4)).is_empty());
        let due = p.take_due(t0 + Duration::from_secs(5));
        assert_eq!(due, vec![LibraryChanges { library: "personal:ann".into(), dirs: vec!["2023".into(), "2024/05".into()] }]);
        assert!(p.is_empty());
        // a parent queued later takes its children's place
        p.add("shared:photos", "a/b", t0);
        p.add("shared:photos", "a", t0);
        assert_eq!(p.take_due(t0 + QUIET)[0].dirs, vec!["a".to_string()]);
    }

    #[test]
    fn a_copy_that_never_pauses_goes_after_the_longest_wait() {
        let t0 = Instant::now();
        let mut p = Pending::default();
        for s in 0..40 {
            p.add("shared:photos", &format!("d{s}"), t0 + Duration::from_secs(s));
        }
        // more than MAX_WAIT of events one second apart
        assert_eq!(p.next_due(), Some(t0 + MAX_WAIT));
        assert_eq!(p.take_due(t0 + MAX_WAIT).len(), 1);
    }

    #[test]
    fn too_many_folders_or_the_root_mean_the_whole_library() {
        let t0 = Instant::now();
        let mut p = Pending::default();
        for i in 0..=MAX_DIRS {
            p.add("shared:photos", &format!("d{i}"), t0);
        }
        assert_eq!(p.take_due(t0 + QUIET)[0].dirs, vec![String::new()]);
        p.add("personal:ann", "x", t0);
        p.add("personal:ann", "", t0);
        p.add("personal:ann", "y", t0);
        assert_eq!(p.take_due(t0 + QUIET)[0].dirs, vec![String::new()]);
        p.add("personal:ann", "x", t0);
        p.add("shared:photos", "y", t0);
        p.retain(&BTreeSet::from(["shared:photos".to_string()]));
        let due = p.take_due(t0 + QUIET);
        assert_eq!(due.len(), 1);
        assert_eq!(due[0].library, "shared:photos");
    }

    fn record(mask: u64, ty: u8, fsid: [i32; 2], handle: &[u8], name: &[u8]) -> Vec<u8> {
        let mut info = vec![ty, 0, 0, 0];
        info.extend_from_slice(&fsid[0].to_ne_bytes());
        info.extend_from_slice(&fsid[1].to_ne_bytes());
        info.extend_from_slice(&(handle.len() as u32).to_ne_bytes());
        info.extend_from_slice(&1i32.to_ne_bytes());
        info.extend_from_slice(handle);
        info.extend_from_slice(name);
        info.push(0);
        while info.len() % 4 != 0 {
            info.push(0);
        }
        let ilen = info.len() as u16;
        info[2..4].copy_from_slice(&ilen.to_ne_bytes());
        let mut ev = Vec::new();
        ev.extend_from_slice(&((META_LEN + info.len()) as u32).to_ne_bytes());
        ev.extend_from_slice(&[3, 0]);
        ev.extend_from_slice(&(META_LEN as u16).to_ne_bytes());
        ev.extend_from_slice(&mask.to_ne_bytes());
        ev.extend_from_slice(&(-1i32).to_ne_bytes());
        ev.extend_from_slice(&42i32.to_ne_bytes());
        ev.extend_from_slice(&info);
        ev
    }

    #[test]
    fn the_block_device_of_a_mount() {
        let mi = "29 1 0:26 /@rootfs / rw,relatime shared:1 - btrfs /dev/nvme0n1p2 rw,ssd,subvol=/@rootfs\n\
                  71 29 0:46 / /volume1 rw,noatime shared:40 - btrfs /dev/md127 rw,compress=zstd:1\n\
                  80 29 0:50 / /mnt/x rw - fuse.sshfs host:/a rw\n";
        assert_eq!(mountinfo_source(mi, "29").as_deref(), Some("/dev/nvme0n1p2"));
        assert_eq!(mountinfo_source(mi, "71").as_deref(), Some("/dev/md127"));
        assert_eq!(mountinfo_source(mi, "80"), None);
        assert_eq!(mountinfo_source(mi, "7"), None);
    }

    #[test]
    fn records_are_parsed() {
        let mut buf = record(libc::FAN_CREATE | libc::FAN_ONDIR, libc::FAN_EVENT_INFO_TYPE_DFID_NAME, [7, 9], &[1, 2, 3, 4, 5, 6, 7, 8], b"trip");
        buf.extend(record(libc::FAN_CLOSE_WRITE, libc::FAN_EVENT_INFO_TYPE_FID, [7, 9], &[9; 12], b""));
        // an overflow: no record
        let mut ov = Vec::new();
        ov.extend_from_slice(&(META_LEN as u32).to_ne_bytes());
        ov.extend_from_slice(&[3, 0]);
        ov.extend_from_slice(&(META_LEN as u16).to_ne_bytes());
        ov.extend_from_slice(&libc::FAN_Q_OVERFLOW.to_ne_bytes());
        ov.extend_from_slice(&(-1i32).to_ne_bytes());
        ov.extend_from_slice(&0i32.to_ne_bytes());
        buf.extend(ov);
        // a truncated tail is ignored
        buf.extend_from_slice(&[1, 2, 3]);
        let ev = parse(&buf);
        assert_eq!(ev.len(), 3);
        let d = ev[0].dir.as_ref().unwrap();
        assert_eq!(d.fsid, [7, 9]);
        assert_eq!(&d.handle[..4], &8u32.to_ne_bytes());
        assert_eq!(d.handle.len(), 16);
        assert_eq!(d.name.as_deref(), Some(&b"trip"[..]));
        let d = ev[1].dir.as_ref().unwrap();
        assert_eq!((d.handle.len(), d.name.clone()), (20, None));
        assert_eq!((ev[2].mask, ev[2].dir.clone()), (libc::FAN_Q_OVERFLOW, None));
    }
}
