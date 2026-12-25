//! Paths that stay inside their shared folder, symbolic links included.
//!
//! Samba's default (`wide links = no`, which rynas keeps): a link is followed while its
//! target stays inside the same share, and refused when it leads anywhere else — the
//! system, another share, a home. The file manager does the same, so that a link planted
//! in a share (`etc -> /`, from an archive or a copy) never shows the rest of the system to
//! its users, nor `/etc/shadow` to an administrator's worker, which keeps
//! `CAP_DAC_READ_SEARCH` ([`crate::caps`]). Such a link is listed as a link and copied as a
//! link; following it answers `outside_share`.
//!
//! Two parts:
//! - [`Root::resolve`]: a path below a share root, every link resolved, as a real path that
//!   is checked to stay inside. `openat2(RESOLVE_BENEATH | RESOLVE_NO_MAGICLINKS)` from the
//!   share's directory (Linux 5.6, Debian 13) where the kernel has it; otherwise, and for
//!   the absolute links the kernel refuses beneath a root (`/srv/vol1/docs/a` inside
//!   `docs`), a walk of our own, one component at a time with `O_NOFOLLOW` from the
//!   directory opened before, links read and resolved against the share.
//! - the [`Jail`] of a worker: the share roots of its request or job. [`open`] and
//!   [`read_dir`] open what they read with `O_NOFOLLOW` and then check where the open
//!   descriptor really is (`/proc/self/fd`): a folder swapped for a link between the
//!   resolution and the read (a race of the user's) is refused, not followed.
//!
//! External programs (ffmpeg, 7z, unrar, tar) keep an administrator's reading power, which
//! is ambient ([`crate::caps::keep`]): they get the file as a descriptor opened and checked
//! here ([`child_input`], `/proc/self/fd/3`, or tar's stdin), never a path they would open
//! after the checks, so a link swapped in meanwhile is never followed. Two kinds keep their
//! path ([`crate::archive::Input`]): a volume of an archive split over several files (the tool
//! finds the other volumes by name beside it) and a compressed file of no archive format
//! (7z names what it unpacks after it). Extraction tools also
//! run under Landlock where the kernel has it (`rynas-files-worker`), allowed to write below
//! their own folder only.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::ffi::{CString, OsStr, OsString};
use std::fs::{self, File};
use std::io;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use rynas_api_types::error_codes;

/// How many links one resolution follows at most (the kernel's own limit).
const MAX_LINKS: u32 = 40;

const RESOLVE_NO_MAGICLINKS: u64 = 0x02;
const RESOLVE_BENEATH: u64 = 0x08;

/// `struct open_how` of openat2(2).
#[repr(C)]
struct OpenHow {
    flags: u64,
    mode: u64,
    resolve: u64,
}

/// Cleared once openat2 answered ENOSYS (a kernel before 5.6): the walk does it all.
static OPENAT2: AtomicBool = AtomicBool::new(true);

/// The error of a link that leads out of its share.
pub fn outside() -> io::Error {
    crate::fsops::coded(
        io::ErrorKind::PermissionDenied,
        error_codes::OUTSIDE_SHARE,
        t!("a symbolic link leads out of the shared folder: it is not followed"),
    )
}

/// Whether `e` is [`outside`].
pub fn is_outside(e: &io::Error) -> bool {
    crate::fsops::io_code(e) == error_codes::OUTSIDE_SHARE
}

fn cstr(p: &OsStr) -> io::Result<CString> {
    CString::new(p.as_bytes()).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))
}

fn openat(dir: RawFd, path: &OsStr, flags: i32) -> io::Result<OwnedFd> {
    let c = cstr(path)?;
    // SAFETY: a valid C string; the descriptor returned is ours
    let fd = unsafe { libc::openat(dir, c.as_ptr(), flags | libc::O_CLOEXEC) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: just opened
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

fn openat2(dir: RawFd, path: &OsStr, flags: i32, resolve: u64) -> io::Result<OwnedFd> {
    let c = cstr(path)?;
    let how = OpenHow { flags: (flags | libc::O_CLOEXEC) as u32 as u64, mode: 0, resolve };
    // SAFETY: a valid C string and an open_how of the size given
    let fd = unsafe { libc::syscall(libc::SYS_openat2, dir, c.as_ptr(), &how as *const OpenHow, std::mem::size_of::<OpenHow>()) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: just opened
    Ok(unsafe { OwnedFd::from_raw_fd(fd as RawFd) })
}

fn fstat(fd: BorrowedFd) -> io::Result<libc::stat> {
    // SAFETY: zeroed out-parameter, an open descriptor
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(fd.as_raw_fd(), &mut st) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(st)
}

fn is_link(st: &libc::stat) -> bool {
    st.st_mode & libc::S_IFMT == libc::S_IFLNK
}

fn is_dir(st: &libc::stat) -> bool {
    st.st_mode & libc::S_IFMT == libc::S_IFDIR
}

/// The target of the link `name` in `dir`.
fn readlinkat(dir: RawFd, name: &OsStr) -> io::Result<PathBuf> {
    let c = cstr(name)?;
    let mut buf = vec![0u8; 4096];
    // SAFETY: a valid C string and a buffer of the length given
    let n = unsafe { libc::readlinkat(dir, c.as_ptr(), buf.as_mut_ptr().cast(), buf.len()) };
    if n < 0 {
        return Err(io::Error::last_os_error());
    }
    buf.truncate(n as usize);
    Ok(PathBuf::from(OsString::from_vec(buf)))
}

/// The path of an open descriptor, for the system calls that take one.
pub fn fd_path(fd: BorrowedFd) -> PathBuf {
    PathBuf::from(format!("/proc/self/fd/{}", fd.as_raw_fd()))
}

/// Where an open descriptor really is, as the kernel says (its mount namespace's path).
pub fn real_path(fd: BorrowedFd) -> io::Result<PathBuf> {
    fs::read_link(fd_path(fd))
}

/// A share's directory, opened: the start of every resolution below it.
#[derive(Debug)]
pub struct Root {
    fd: OwnedFd,
    /// Its real path (the share's path may go through a link: a home).
    canon: PathBuf,
    /// The path as configured: absolute links through it count as inside too.
    given: PathBuf,
}

impl Root {
    /// Its real path.
    pub fn canon(&self) -> &Path {
        &self.canon
    }

    pub fn open(path: &Path) -> io::Result<Root> {
        // the share's own path is the administrator's: followed (a home below a link)
        let fd = openat(libc::AT_FDCWD, path.as_os_str(), libc::O_PATH | libc::O_DIRECTORY)?;
        let canon = real_path(fd.as_fd()).or_else(|_| fs::canonicalize(path))?;
        Ok(Root { fd, canon, given: path.to_path_buf() })
    }

    /// The share's real path.
    pub fn path(&self) -> &Path {
        &self.canon
    }

    /// Whether a real path is this share or inside it.
    pub fn holds(&self, real: &Path) -> bool {
        real.starts_with(&self.canon)
    }

    /// `rel` (plain components, as [`crate::shares::resolve`] checks them) below the share,
    /// as a real path without any link: the last component followed too when `follow`, else
    /// kept as it is (a link stays the link). A link that leads out of the share is
    /// [`outside`]; a missing item is `NotFound`, as the kernel says.
    pub fn resolve(&self, rel: &Path, follow: bool) -> io::Result<PathBuf> {
        if rel.as_os_str().is_empty() {
            return Ok(self.canon.clone());
        }
        let flags = libc::O_PATH | if follow { 0 } else { libc::O_NOFOLLOW };
        let mut tries = 0;
        while OPENAT2.load(Ordering::Relaxed) && tries < 3 {
            tries += 1;
            match openat2(self.fd.as_raw_fd(), rel.as_os_str(), flags, RESOLVE_BENEATH | RESOLVE_NO_MAGICLINKS) {
                Ok(fd) => match real_path(fd.as_fd()) {
                    Ok(p) if self.holds(&p) => return Ok(p),
                    // a bind mount seen under another name: let the walk decide
                    _ => break,
                },
                Err(e) => match e.raw_os_error() {
                    // a rename raced the resolution: the kernel asks to try again
                    Some(libc::EAGAIN) => continue,
                    Some(libc::ENOSYS) => {
                        OPENAT2.store(false, Ordering::Relaxed);
                        break;
                    }
                    // EXDEV: out of the root, or an absolute link (refused beneath a root
                    // even when it points inside): the walk tells which. EPERM, EINVAL:
                    // a filter or an old kernel
                    Some(libc::EXDEV) | Some(libc::EPERM) | Some(libc::EINVAL) | Some(libc::E2BIG) => break,
                    _ => return Err(e),
                },
            }
        }
        self.walk(rel, follow)
    }

    /// The path below the share of a path made of the share's path and a relative one (as
    /// [`crate::shares::resolve`] joins them), not resolved yet.
    pub fn rel_of<'a>(&self, path: &'a Path) -> Option<&'a Path> {
        path.strip_prefix(&self.given).or_else(|_| path.strip_prefix(&self.canon)).ok()
    }

    /// The path below the share an absolute link target names, if it names one.
    fn below(&self, target: &Path) -> Option<PathBuf> {
        target.strip_prefix(&self.canon).or_else(|_| target.strip_prefix(&self.given)).ok().map(Path::to_path_buf)
    }

    /// [`Root::resolve`] without openat2: one component at a time, each opened with
    /// `O_NOFOLLOW` from the folder opened before; `..` (only in link targets) goes back up
    /// our own list, never above the share.
    fn walk(&self, rel: &Path, follow: bool) -> io::Result<PathBuf> {
        let mut names: Vec<OsString> = Vec::new();
        let mut dirs: Vec<OwnedFd> = Vec::new();
        let mut todo: VecDeque<OsString> = parts(rel)?;
        let mut links = 0;
        while let Some(part) = todo.pop_front() {
            if part == ".." {
                if names.pop().is_none() {
                    return Err(outside());
                }
                dirs.pop();
                continue;
            }
            let dir = dirs.last().map_or(self.fd.as_raw_fd(), AsRawFd::as_raw_fd);
            let fd = openat(dir, &part, libc::O_PATH | libc::O_NOFOLLOW)?;
            let st = fstat(fd.as_fd())?;
            let last = todo.is_empty();
            if is_link(&st) && (follow || !last) {
                links += 1;
                if links > MAX_LINKS {
                    return Err(io::Error::from_raw_os_error(libc::ELOOP));
                }
                let target = readlinkat(dir, &part)?;
                let mut next = if target.is_absolute() {
                    let rel = self.below(&target).ok_or_else(outside)?;
                    names.clear();
                    dirs.clear();
                    parts(&rel)?
                } else {
                    parts(&target)?
                };
                next.extend(todo.drain(..));
                todo = next;
                continue;
            }
            if !last && !is_dir(&st) {
                return Err(io::Error::from_raw_os_error(libc::ENOTDIR));
            }
            names.push(part);
            dirs.push(fd);
        }
        Ok(names.iter().fold(self.canon.clone(), |p, n| p.join(n)))
    }
}

/// The components of a relative path or a link target: names and `..`, nothing else.
fn parts(p: &Path) -> io::Result<VecDeque<OsString>> {
    let mut out = VecDeque::new();
    for c in p.components() {
        match c {
            Component::Normal(n) => out.push_back(n.to_os_string()),
            Component::ParentDir => out.push_back("..".into()),
            Component::CurDir | Component::RootDir => {}
            Component::Prefix(_) => return Err(io::Error::from(io::ErrorKind::InvalidInput)),
        }
    }
    Ok(out)
}

thread_local! {
    /// The share roots of the request or job this thread works for: `None` outside a
    /// worker (rynasd, the tests of other modules), where nothing is checked.
    static JAIL: RefCell<Option<Vec<Arc<Root>>>> = const { RefCell::new(None) };
}

/// While it lives, [`open`] and [`read_dir`] on this thread accept only what lies inside
/// the roots [`Jail::admit`]ted (none at first: nothing at all). The worker holds one for
/// the whole request or job.
pub struct Jail {
    prev: Option<Vec<Arc<Root>>>,
}

impl Jail {
    pub fn enter() -> Jail {
        Jail { prev: JAIL.with(|j| j.borrow_mut().replace(Vec::new())) }
    }

    /// Opens a share root and lets what is inside it be read.
    pub fn admit(path: &Path) -> io::Result<Arc<Root>> {
        let root = Arc::new(Root::open(path)?);
        Ok(admit(root))
    }
}

/// The roots of this thread's jail, for a thread it starts ([`Jail::inherit`]), with the PC
/// backup folders it guards ([`set_guard`]).
#[derive(Clone)]
pub struct Roots(Option<Vec<Arc<Root>>>, Guard);

/// The current jail of this thread.
pub fn current() -> Roots {
    Roots(JAIL.with(|j| j.borrow().clone()), GUARD.with(|g| g.borrow().clone()))
}

impl Jail {
    /// The jail of the thread that started this one (the space analysis reads with many).
    pub fn inherit(roots: Roots) -> Jail {
        GUARD.with(|g| *g.borrow_mut() = roots.1);
        Jail { prev: JAIL.with(|j| std::mem::replace(&mut *j.borrow_mut(), roots.0)) }
    }
}

/// A PC's backup folder as an administrator's worker guards it: its real path and its
/// identity (device, inode), so that another path to it (a link, a bind mount, the same
/// btrfs mounted elsewhere) is known too. Given by rynasd for administrators only (for anyone
/// else the folders are root's alone).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PcRoot {
    pub path: PathBuf,
    pub dev: u64,
    pub ino: u64,
}

impl PcRoot {
    /// The folder at `path` (followed), if it is there.
    pub fn of(path: &Path) -> Option<PcRoot> {
        use std::os::unix::fs::MetadataExt;
        let path = fs::canonicalize(path).ok()?;
        let m = fs::metadata(&path).ok()?;
        m.is_dir().then(|| PcRoot { path, dev: m.dev(), ino: m.ino() })
    }
}

/// What a thread knows of the PCs' backup folders ([`set_guard`]).
#[derive(Clone, Default)]
pub enum Guard {
    /// Not a guarded worker (an ordinary user's, rynasd, tests): the folders are root's
    /// alone, the kernel keeps them.
    #[default]
    Off,
    /// The folders, with the identities of every folder above each (what a removal may not
    /// take away).
    On(Arc<GuardSet>),
    /// An administrator's worker that was told nothing: it writes nothing (fail closed).
    Missing,
}

pub struct GuardSet {
    roots: Vec<PcRoot>,
    /// (device, inode) of each root and every folder above it up to `/`.
    holders: Vec<(u64, u64)>,
}

thread_local! {
    /// The PCs' backup folders this thread never writes in ([`refuse_pc_write`]).
    static GUARD: RefCell<Guard> = const { RefCell::new(Guard::Off) };
    /// The identity of the last folder [`refuse_pc_write`] found outside them (a copy
    /// writes many files in one folder: walked once).
    static GUARD_OK: RefCell<Option<(u64, u64)>> = const { RefCell::new(None) };
}

/// The PCs' backup folders this thread guards: nothing is written in them or below them,
/// whatever path leads there, nor is anything that holds them removed ([`refuse_pc_write`]);
/// their staging folders are not there for it ([`check`], [`read_dir`]). `None` from
/// rynasd: an ordinary user's worker, unguarded; but an administrator's worker (it reads
/// everywhere) that was told nothing writes nothing. Set once per request or job.
pub fn set_guard(roots: Option<Vec<PcRoot>>) {
    let g = match roots {
        Some(roots) => {
            let mut holders = Vec::new();
            for r in &roots {
                holders.extend(ancestors(&r.path).unwrap_or_else(|_| vec![(r.dev, r.ino)]));
            }
            Guard::On(Arc::new(GuardSet { roots, holders }))
        }
        None if crate::caps::reads_everywhere() => Guard::Missing,
        None => Guard::Off,
    };
    GUARD.with(|cur| *cur.borrow_mut() = g);
    GUARD_OK.with(|o| *o.borrow_mut() = None);
}

/// The identities of a folder and of every folder above it up to `/` (`..` one step at a
/// time: across mounts as the kernel sees them).
fn ancestors(path: &Path) -> io::Result<Vec<(u64, u64)>> {
    let mut cur = openat(libc::AT_FDCWD, path.as_os_str(), libc::O_PATH | libc::O_DIRECTORY)?;
    let mut out = Vec::new();
    loop {
        let st = fstat(cur.as_fd())?;
        out.push((st.st_dev, st.st_ino));
        let up = openat(cur.as_raw_fd(), OsStr::new(".."), libc::O_PATH | libc::O_DIRECTORY)?;
        let su = fstat(up.as_fd())?;
        if (su.st_dev, su.st_ino) == (st.st_dev, st.st_ino) {
            return Ok(out);
        }
        cur = up;
    }
}

fn guard() -> Guard {
    GUARD.with(|g| g.borrow().clone())
}

/// The guarded folders, none when unguarded.
fn guarded_roots() -> Arc<GuardSet> {
    match guard() {
        Guard::On(set) => set,
        _ => Arc::new(GuardSet { roots: Vec::new(), holders: Vec::new() }),
    }
}

/// The error of a write refused in a PC's backup.
pub fn pc_backup_refused() -> io::Error {
    crate::fsops::coded(
        io::ErrorKind::ReadOnlyFilesystem,
        error_codes::READ_ONLY,
        t!("PC backups are read-only: copy the files to a shared folder to change them"),
    )
}

/// Refuses to write in `path` when it is, or lies inside, a PC's backup folder: the nearest
/// folder of it that exists is opened and judged by its real path, then by the identity of
/// every folder above it up to `/` (`..` one step at a time), so that a link, a bind mount or
/// another mount of the same filesystem leads nowhere else. `removing`: `path` itself goes
/// (renamed, moved, deleted), so it may not be, by identity, a PC's folder or one above it.
/// The identity of the last folder found clear is remembered, so writing many files in one
/// folder costs one walk. Whatever cannot be decided is refused, always as `read_only`.
pub fn refuse_pc_write(path: &Path, removing: bool) -> io::Result<()> {
    let set = match guard() {
        Guard::Off => return Ok(()),
        Guard::Missing => return Err(pc_backup_refused()),
        Guard::On(set) if set.roots.is_empty() => return Ok(()),
        Guard::On(set) => set,
    };
    if removing {
        match openat(libc::AT_FDCWD, path.as_os_str(), libc::O_PATH | libc::O_NOFOLLOW) {
            Ok(fd) => {
                let st = fstat(fd.as_fd()).map_err(|_| pc_backup_refused())?;
                if set.holders.contains(&(st.st_dev, st.st_ino)) {
                    return Err(pc_backup_refused());
                }
            }
            // nothing there: nothing taken away
            Err(e) if e.raw_os_error() == Some(libc::ENOENT) => {}
            Err(_) => return Err(pc_backup_refused()),
        }
    }
    let dir = if removing { path.parent().unwrap_or(path) } else { path };
    // the nearest folder that exists (a folder about to be made is judged by its parent)
    let mut at = dir;
    let fd = loop {
        match openat(libc::AT_FDCWD, at.as_os_str(), libc::O_PATH | libc::O_DIRECTORY) {
            Ok(fd) => break fd,
            Err(e) if matches!(e.raw_os_error(), Some(libc::ENOENT) | Some(libc::ENOTDIR)) => match at.parent() {
                Some(p) if !p.as_os_str().is_empty() => at = p,
                _ => return Err(pc_backup_refused()),
            },
            Err(_) => return Err(pc_backup_refused()),
        }
    };
    let st = fstat(fd.as_fd()).map_err(|_| pc_backup_refused())?;
    let id = (st.st_dev, st.st_ino);
    if GUARD_OK.with(|o| *o.borrow() == Some(id)) {
        return Ok(());
    }
    match in_pc_folder(fd, &set.roots) {
        Ok(false) => {
            GUARD_OK.with(|o| *o.borrow_mut() = Some(id));
            Ok(())
        }
        _ => Err(pc_backup_refused()),
    }
}

/// Whether an open folder is, or lies inside, one of `guard`: its real path, then the
/// identities of it and of every folder above it up to `/`.
fn in_pc_folder(fd: OwnedFd, guard: &[PcRoot]) -> io::Result<bool> {
    if let Ok(real) = real_path(fd.as_fd())
        && guard.iter().any(|g| real.starts_with(&g.path))
    {
        return Ok(true);
    }
    let mut cur = fd;
    loop {
        let st = fstat(cur.as_fd())?;
        if guard.iter().any(|g| g.dev == st.st_dev && g.ino == st.st_ino) {
            return Ok(true);
        }
        let up = openat(cur.as_raw_fd(), OsStr::new(".."), libc::O_PATH | libc::O_DIRECTORY)?;
        let su = fstat(up.as_fd())?;
        // `/`: its `..` is itself
        if su.st_dev == st.st_dev && su.st_ino == st.st_ino {
            return Ok(false);
        }
        cur = up;
    }
}

/// Whether a real path lies in the staging folder of a guarded PC folder: a component named
/// like it first (cheap), then the folder holding it judged by its path or its identity.
fn in_staging(real: &Path, guard: &[PcRoot]) -> bool {
    use std::os::unix::fs::MetadataExt;
    if guard.is_empty() || !real.components().any(|c| c.as_os_str() == crate::shares::BACKUP_STAGING) {
        return false;
    }
    real.ancestors().filter(|a| a.file_name().is_some_and(|n| n == crate::shares::BACKUP_STAGING)).any(|a| {
        let Some(holder) = a.parent() else { return false };
        guard.iter().any(|g| g.path == holder) || fs::metadata(holder).is_ok_and(|m| guard.iter().any(|g| g.dev == m.dev() && g.ino == m.ino()))
    })
}

impl Drop for Jail {
    fn drop(&mut self) {
        let prev = self.prev.take();
        JAIL.with(|j| *j.borrow_mut() = prev);
    }
}

/// Adds `root` to the jail of this thread, if there is one; the root already there when
/// the same share was admitted before.
pub fn admit(root: Arc<Root>) -> Arc<Root> {
    JAIL.with(|j| match j.borrow_mut().as_mut() {
        Some(roots) => match roots.iter().find(|r| r.canon == root.canon) {
            Some(r) => Arc::clone(r),
            None => {
                roots.push(Arc::clone(&root));
                root
            }
        },
        None => root,
    })
}

/// The admitted root a real path lies in (the deepest, should shares nest).
pub fn root_of(real: &Path) -> Option<Arc<Root>> {
    JAIL.with(|j| j.borrow().as_ref()?.iter().filter(|r| r.holds(real)).max_by_key(|r| r.canon.as_os_str().len()).cloned())
}

/// Whether this thread works inside a jail.
pub fn active() -> bool {
    JAIL.with(|j| j.borrow().is_some())
}

/// Refuses an open descriptor that is not inside an admitted root (nothing is checked
/// outside a jail).
pub fn check(fd: BorrowedFd) -> io::Result<()> {
    checked(fd).map(|_| ())
}

/// [`check`], and whether the descriptor is a guarded PC folder ([`set_guard`]), whose
/// staging folder a listing skips. What lies in such a staging folder is refused as not
/// there, however it was reached (any share, a link inside a snapshot): the descriptor's
/// real path decides, and its identity for another path to the same folder.
fn checked(fd: BorrowedFd) -> io::Result<bool> {
    let set = guarded_roots();
    let guard = &set.roots;
    let real = if active() || !guard.is_empty() { Some(real_path(fd)?) } else { None };
    if active() && root_of(real.as_deref().unwrap_or(Path::new(""))).is_none() {
        return Err(outside());
    }
    let Some(real) = real.filter(|_| !guard.is_empty()) else { return Ok(false) };
    if in_staging(&real, guard) {
        return Err(io::ErrorKind::NotFound.into());
    }
    let st = fstat(fd)?;
    Ok(guard.iter().any(|g| g.path == real || (g.dev == st.st_dev && g.ino == st.st_ino)))
}

/// Opens a file to read it, the last component never followed, and checks where it is.
pub fn open(path: &Path) -> io::Result<File> {
    let fd = openat(libc::AT_FDCWD, path.as_os_str(), libc::O_RDONLY | libc::O_NOFOLLOW)?;
    check(fd.as_fd())?;
    Ok(File::from(fd))
}

/// Opens a file to write it in place (the editor, a file with more links), as [`open`].
pub fn open_write(path: &Path) -> io::Result<File> {
    let fd = openat(libc::AT_FDCWD, path.as_os_str(), libc::O_WRONLY | libc::O_NOFOLLOW)?;
    check(fd.as_fd())?;
    Ok(File::from(fd))
}

/// Checks a file this call just made with `create_new` (a part file, an archive) and
/// removes it again when it landed out of the jail (a folder on its way swapped for a link
/// meanwhile). In the apps' data the file then gets its folder's owner ([`adopt`]).
pub fn check_made(file: &File, path: &Path) -> io::Result<()> {
    check(file.as_fd()).inspect_err(|_| {
        let _ = fs::remove_file(path);
    })?;
    // in the apps' data: the folder's owner, as the app expects
    adopt(file, path)
}

/// The folder `path` is in, opened without following a last link and checked to lie in the
/// jail (an intermediate folder swapped for a link meanwhile leads out of it: refused), with
/// the name of `path` in it.
fn open_parent(path: &Path) -> io::Result<(OwnedFd, &OsStr)> {
    let parent = path.parent().filter(|p| !p.as_os_str().is_empty()).ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
    let name = path.file_name().ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
    let fd = openat(libc::AT_FDCWD, parent.as_os_str(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW)?;
    check(fd.as_fd())?;
    Ok((fd, name))
}

/// The owner and group of an open folder.
fn owner_of(fd: BorrowedFd) -> io::Result<(u32, u32)> {
    let st = fstat(fd)?;
    Ok((st.st_uid, st.st_gid))
}

/// The owner and group of the folder `path` is in: what an item made there is given in the
/// apps' data ([`adopt`]). Read through the folder's descriptor ([`open_parent`]), never by
/// a path that a link could lead elsewhere.
fn parent_owner(path: &Path) -> io::Result<(u32, u32)> {
    let (fd, _) = open_parent(path)?;
    owner_of(fd.as_fd())
}

/// `fstatat(dir, name, AT_SYMLINK_NOFOLLOW)`: the item itself, a link as the link.
fn lstat_at(dir: BorrowedFd, name: &OsStr) -> io::Result<libc::stat> {
    let c = cstr(name)?;
    // SAFETY: zeroed out-parameter, an open descriptor and a valid C string
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstatat(dir.as_raw_fd(), c.as_ptr(), &mut st, libc::AT_SYMLINK_NOFOLLOW) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(st)
}

/// `fchownat(dir, name, uid, gid, AT_SYMLINK_NOFOLLOW)`: the item itself, never a link's
/// target, and only in the folder the descriptor holds.
fn lchown_at(dir: BorrowedFd, name: &OsStr, uid: u32, gid: u32) -> io::Result<()> {
    let c = cstr(name)?;
    // SAFETY: an open descriptor and a valid C string
    if unsafe { libc::fchownat(dir.as_raw_fd(), c.as_ptr(), uid, gid, libc::AT_SYMLINK_NOFOLLOW) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// In the apps' data ([`crate::caps::app_data`]): gives a file this worker just made at
/// `path` (open as `file`) the owner and group of its folder, so the app that owns the
/// folder can change it as before. Nothing anywhere else: a user's files are the user's.
pub fn adopt(file: &File, path: &Path) -> io::Result<()> {
    if !crate::caps::app_data() {
        return Ok(());
    }
    let (uid, gid) = parent_owner(path)?;
    std::os::unix::fs::fchown(file, Some(uid), Some(gid))
}

/// [`adopt`] for a symbolic link this worker just made (the link itself, never its target),
/// through its folder's descriptor.
pub fn adopt_link(path: &Path) -> io::Result<()> {
    if !crate::caps::app_data() {
        return Ok(());
    }
    let (dir, name) = open_parent(path)?;
    let (uid, gid) = owner_of(dir.as_fd())?;
    lchown_at(dir.as_fd(), name, uid, gid)
}

/// Checks a folder this call just made with `mkdir`: opened without following a link, it
/// must lie in the jail, else it is removed again (a folder on its way swapped for a link
/// meanwhile); in the apps' data it gets its parent's owner ([`adopt`]).
pub fn made_dir(path: &Path) -> io::Result<()> {
    let fd = openat(libc::AT_FDCWD, path.as_os_str(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW)?;
    if let Err(e) = check(fd.as_fd()) {
        let _ = fs::remove_dir(path);
        return Err(e);
    }
    adopt(&File::from(fd), path)
}

/// In the apps' data: gives everything below `dir` (items this worker has just made, an
/// archive extracted into its hidden folder) the owner and group of the folder `like`;
/// links themselves, never followed. Nothing anywhere else.
///
/// Done through descriptors only: `dir` and `like` are opened without following a last link
/// and checked to lie in the jail, each folder below is opened from its parent's descriptor
/// with `O_NOFOLLOW`, and each item is changed with `fchownat(.., AT_SYMLINK_NOFOLLOW)` in
/// the folder that holds it. A folder the container swaps for a link meanwhile (to `/etc`)
/// is then a link that is changed as a link and never entered.
pub fn adopt_tree(dir: &Path, like: &Path) -> io::Result<()> {
    if !crate::caps::app_data() {
        return Ok(());
    }
    let like = openat(libc::AT_FDCWD, like.as_os_str(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW)?;
    check(like.as_fd())?;
    let (uid, gid) = owner_of(like.as_fd())?;
    let top = openat(libc::AT_FDCWD, dir.as_os_str(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW)?;
    check(top.as_fd())?;
    adopt_below(top, uid, gid)
}

/// [`adopt_tree`] below an open, checked folder: depth first, each subfolder entered as soon
/// as it is met, so that only one descriptor per level is open.
fn adopt_below(dir: OwnedFd, uid: u32, gid: u32) -> io::Result<()> {
    // the magic link reopens this very folder, whatever its name is by now
    let names: Vec<OsString> = fs::read_dir(fd_path(dir.as_fd()))?.map(|e| e.map(|e| e.file_name())).collect::<io::Result<_>>()?;
    for name in names {
        let st = match lstat_at(dir.as_fd(), &name) {
            Ok(st) => st,
            // gone meanwhile: nothing to give
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e),
        };
        lchown_at(dir.as_fd(), &name, uid, gid)?;
        if is_dir(&st) {
            match openat(dir.as_raw_fd(), &name, libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW) {
                Ok(sub) => adopt_below(sub, uid, gid)?,
                // swapped for a link or removed since the stat: not entered
                Err(e) if matches!(e.raw_os_error(), Some(libc::ELOOP) | Some(libc::ENOTDIR) | Some(libc::ENOENT)) => {}
                Err(e) => return Err(e),
            }
        }
    }
    Ok(())
}

/// Hands an open file to a program (ffmpeg) as its descriptor 3, and returns the name the
/// program opens it by: it reads that very file, not whatever a path names by then.
pub fn child_input(cmd: &mut std::process::Command, file: &File) -> PathBuf {
    use std::os::unix::process::CommandExt;
    let fd = file.as_raw_fd();
    // SAFETY: only system calls between fork and exec
    unsafe {
        cmd.pre_exec(move || as_fd3(fd));
    }
    PathBuf::from("/proc/self/fd/3")
}

/// [`child_input`] for a command built in one place and started in another: the command
/// keeps the file open until it is dropped.
pub fn give_input(cmd: &mut std::process::Command, file: File) -> PathBuf {
    use std::os::unix::process::CommandExt;
    // SAFETY: only system calls between fork and exec
    unsafe {
        cmd.pre_exec(move || as_fd3(file.as_raw_fd()));
    }
    PathBuf::from("/proc/self/fd/3")
}

/// Between fork and exec: `fd` becomes descriptor 3, left open across exec, and the program
/// ends with the thread that starts it (which waits for it): a worker killed because the
/// client went away would else leave ffmpeg decoding on its own, past any time limit.
fn as_fd3(fd: RawFd) -> io::Result<()> {
    // SAFETY: plain system calls on descriptors of this process
    unsafe {
        libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL as libc::c_ulong);
        if fd == 3 {
            // dup2 onto itself keeps close-on-exec: clear it
            if libc::fcntl(3, libc::F_SETFD, 0) < 0 {
                return Err(io::Error::last_os_error());
            }
        } else if libc::dup2(fd, 3) < 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

/// A folder's entries: the folder opened with `O_NOFOLLOW` and checked, then read through
/// its descriptor. The entries' paths are below `dir` as given.
pub fn read_dir(dir: &Path) -> io::Result<ReadDir> {
    let fd = openat(libc::AT_FDCWD, dir.as_os_str(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW)?;
    let hides_staging = checked(fd.as_fd())?;
    // the magic link reopens this very folder, whatever its name is by now
    let inner = fs::read_dir(fd_path(fd.as_fd()))?;
    Ok(ReadDir { inner, dir: dir.to_path_buf(), hides_staging })
}

pub struct ReadDir {
    inner: fs::ReadDir,
    dir: PathBuf,
    /// The folder is a guarded PC folder ([`set_guard`]): its staging folder is skipped.
    hides_staging: bool,
}

impl Iterator for ReadDir {
    type Item = io::Result<DirEntry>;
    fn next(&mut self) -> Option<Self::Item> {
        loop {
            let item = self.inner.next()?.map(|inner| DirEntry { path: self.dir.join(inner.file_name()), inner });
            match item {
                // the top of a PC's backup: rynas' staging folder is not listed
                Ok(e) if self.hides_staging && e.inner.file_name() == crate::shares::BACKUP_STAGING => continue,
                other => return Some(other),
            }
        }
    }
}


/// An entry of [`read_dir`]: its metadata comes from the folder's descriptor (lstat).
pub struct DirEntry {
    inner: fs::DirEntry,
    path: PathBuf,
}

impl DirEntry {
    pub fn path(&self) -> PathBuf {
        self.path.clone()
    }
    pub fn file_name(&self) -> OsString {
        self.inner.file_name()
    }
    pub fn file_type(&self) -> io::Result<fs::FileType> {
        self.inner.file_type()
    }
    pub fn metadata(&self) -> io::Result<fs::Metadata> {
        self.inner.metadata()
    }
}

/// Where a symbolic link leads, inside a jail: its real target when that stays in the
/// link's own share, [`outside`] when not (or when the jail holds no share around it).
/// `None` outside a jail.
pub fn link_target(link: &Path) -> Option<io::Result<PathBuf>> {
    if !active() {
        return None;
    }
    let found = link.parent().and_then(root_of).and_then(|root| Some(root.resolve(link.strip_prefix(&root.canon).ok()?, true)));
    Some(found.unwrap_or_else(|| Err(outside())))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    /// /…/vol: share "docs" and share "other", a secret beside them.
    fn layout() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let t = tempfile::tempdir().unwrap();
        let vol = fs::canonicalize(t.path()).unwrap();
        let docs = vol.join("docs");
        let other = vol.join("other");
        fs::create_dir_all(docs.join("a/b")).unwrap();
        fs::create_dir_all(&other).unwrap();
        fs::write(docs.join("a/b/f.txt"), "inside").unwrap();
        fs::write(other.join("o.txt"), "other share").unwrap();
        fs::write(vol.join("secret"), "secret").unwrap();
        (t, docs, other)
    }

    fn both(root: &Root, rel: &str, follow: bool) -> io::Result<PathBuf> {
        let a = root.resolve(Path::new(rel), follow);
        let b = root.walk(Path::new(rel), follow);
        match (&a, &b) {
            (Ok(x), Ok(y)) => assert_eq!(x, y, "{rel}: openat2 and the walk differ"),
            (Err(x), Err(y)) => assert_eq!(io_kind(x), io_kind(y), "{rel}: {x} / {y}"),
            _ => panic!("{rel}: {a:?} / {b:?}"),
        }
        a
    }

    fn io_kind(e: &io::Error) -> &'static str {
        crate::fsops::io_code(e)
    }

    #[test]
    fn links_inside_the_share_are_followed() {
        let (_t, docs, _) = layout();
        symlink("a/b", docs.join("rel")).unwrap();
        symlink(docs.join("a"), docs.join("abs")).unwrap();
        symlink("../b/f.txt", docs.join("a/b/up")).unwrap();
        symlink("rel", docs.join("chain")).unwrap();
        symlink("chain/f.txt", docs.join("chain2")).unwrap();
        let root = Root::open(&docs).unwrap();
        assert_eq!(both(&root, "rel/f.txt", true).unwrap(), docs.join("a/b/f.txt"));
        assert_eq!(both(&root, "abs/b", true).unwrap(), docs.join("a/b"));
        assert_eq!(both(&root, "a/b/up", true).unwrap(), docs.join("a/b/f.txt"));
        assert_eq!(both(&root, "chain2", true).unwrap(), docs.join("a/b/f.txt"));
        assert_eq!(both(&root, "", true).unwrap(), docs);
        // the last link kept when asked
        assert_eq!(both(&root, "rel", false).unwrap(), docs.join("rel"));
        assert_eq!(both(&root, "rel/f.txt", false).unwrap(), docs.join("a/b/f.txt"));
    }

    #[test]
    fn links_out_of_the_share_are_refused() {
        let (_t, docs, other) = layout();
        symlink("/etc", docs.join("etc")).unwrap();
        symlink("../secret", docs.join("up")).unwrap();
        symlink("a/../../secret", docs.join("dots")).unwrap();
        symlink(&other, docs.join("share2")).unwrap();
        symlink("../other/o.txt", docs.join("share2rel")).unwrap();
        symlink("etc", docs.join("chain")).unwrap();
        symlink(docs.join("a/../../secret"), docs.join("absdots")).unwrap();
        let root = Root::open(&docs).unwrap();
        for rel in ["etc", "etc/passwd", "up", "dots", "share2", "share2/o.txt", "share2rel", "chain/passwd", "absdots"] {
            let e = both(&root, rel, true).unwrap_err();
            assert!(is_outside(&e), "{rel}: {e}");
        }
        // not followed: the link itself is fine (listing, copying it as a link)
        assert_eq!(both(&root, "etc", false).unwrap(), docs.join("etc"));
        // ... but not as a folder on the way
        assert!(is_outside(&both(&root, "etc/passwd", false).unwrap_err()));
    }

    #[test]
    fn missing_items_and_loops() {
        let (_t, docs, _) = layout();
        symlink("loop2", docs.join("loop1")).unwrap();
        symlink("loop1", docs.join("loop2")).unwrap();
        symlink("nowhere", docs.join("broken")).unwrap();
        let root = Root::open(&docs).unwrap();
        assert_eq!(both(&root, "nope", true).unwrap_err().kind(), io::ErrorKind::NotFound);
        assert_eq!(both(&root, "broken", true).unwrap_err().kind(), io::ErrorKind::NotFound);
        assert_eq!(both(&root, "broken", false).unwrap(), docs.join("broken"));
        assert_eq!(both(&root, "loop1", true).unwrap_err().raw_os_error(), Some(libc::ELOOP));
        assert_eq!(both(&root, "a/b/f.txt/x", true).unwrap_err().raw_os_error(), Some(libc::ENOTDIR));
    }

    #[test]
    fn writes_never_reach_a_pc_folder_by_any_path() {
        use std::os::unix::fs::MetadataExt;
        let t = tempfile::tempdir().unwrap();
        let share = t.path().join("share");
        let pc = t.path().join("pcs/laptop");
        fs::create_dir_all(pc.join("@.20261113T1543/etc")).unwrap();
        fs::create_dir_all(pc.join(crate::shares::BACKUP_STAGING).join("x")).unwrap();
        fs::create_dir_all(share.join("docs")).unwrap();
        symlink(&pc, share.join("to-pc")).unwrap();
        let real = PcRoot::of(&pc).unwrap();
        set_guard(Some(vec![real.clone()]));
        // inside, through a link, a folder not made yet, its staging folder
        for p in [pc.clone(), pc.join("@.20261113T1543/etc"), share.join("to-pc/@.20261113T1543"), pc.join("new/deeper"), pc.join(".incoming/x")] {
            assert_eq!(crate::fsops::io_code(&refuse_pc_write(&p, false).unwrap_err()), error_codes::READ_ONLY, "{}", p.display());
        }
        assert!(refuse_pc_write(&share.join("docs"), false).is_ok());
        assert!(refuse_pc_write(&share.join("docs/new"), false).is_ok());
        // removing: the folder itself or one that holds it, never a sibling
        assert!(refuse_pc_write(&t.path().join("pcs"), true).is_err());
        assert!(refuse_pc_write(&pc, true).is_err());
        assert!(refuse_pc_write(&share.join("docs"), true).is_ok());
        // another path to the same folder the real path does not show (a bind mount, the
        // same btrfs mounted elsewhere): its identity is found walking up from a folder in it
        let m = fs::metadata(&pc).unwrap();
        set_guard(Some(vec![PcRoot { path: PathBuf::from("/elsewhere/laptop"), dev: m.dev(), ino: m.ino() }]));
        assert!(refuse_pc_write(&pc.join("@.20261113T1543/etc"), false).is_err());
        assert!(refuse_pc_write(&share.join("docs"), false).is_ok());
        // reading: the staging folder is not there by any path, nor listed
        set_guard(Some(vec![real]));
        assert_eq!(read_dir(&share.join("to-pc/.incoming")).err().unwrap().kind(), io::ErrorKind::NotFound);
        for dir in [pc.clone(), share.join("to-pc/.")] {
            let names: Vec<_> = read_dir(&dir).unwrap().flatten().map(|e| e.file_name()).collect();
            assert_eq!(names, [OsString::from("@.20261113T1543")], "{}", dir.display());
        }
        set_guard(None);
        assert_eq!(read_dir(&pc).unwrap().count(), 2);
    }

    #[test]
    fn removals_never_take_a_pc_folder_away_and_the_guard_fails_closed() {
        let t = tempfile::tempdir().unwrap();
        let pc = t.path().join("vol/pcs/laptop");
        fs::create_dir_all(&pc).unwrap();
        fs::create_dir_all(t.path().join("vol/other")).unwrap();
        // another path to the folders above it, its identity the same
        symlink(t.path().join("vol"), t.path().join("alias")).unwrap();
        set_guard(Some(vec![PcRoot::of(&pc).unwrap()]));
        // the folder, or one above it, by any path: refused; a link itself is not them
        for p in [pc.clone(), t.path().join("vol/pcs"), t.path().join("alias/pcs"), t.path().join("alias/pcs/laptop")] {
            assert_eq!(crate::fsops::io_code(&refuse_pc_write(&p, true).unwrap_err()), error_codes::READ_ONLY, "{}", p.display());
        }
        assert!(refuse_pc_write(&t.path().join("alias"), true).is_ok());
        assert!(refuse_pc_write(&t.path().join("vol/other"), true).is_ok());
        assert!(refuse_pc_write(&t.path().join("vol/gone"), true).is_ok());
        // an administrator's worker told nothing writes nothing
        GUARD.with(|g| *g.borrow_mut() = Guard::Missing);
        assert_eq!(crate::fsops::io_code(&refuse_pc_write(&t.path().join("vol/other"), false).unwrap_err()), error_codes::READ_ONLY);
        // told there are none: free
        set_guard(Some(Vec::new()));
        assert!(refuse_pc_write(&pc, false).is_ok());
        set_guard(None);
    }

    #[test]
    fn a_share_reached_through_a_link() {
        let (t, docs, _) = layout();
        let alias = t.path().join("alias");
        symlink(&docs, &alias).unwrap();
        // an absolute link through the configured path counts as inside
        symlink(alias.join("a"), docs.join("via")).unwrap();
        let root = Root::open(&alias).unwrap();
        assert_eq!(root.path(), docs);
        assert_eq!(both(&root, "via/b/f.txt", true).unwrap(), docs.join("a/b/f.txt"));
    }

    #[test]
    fn the_jail_checks_what_is_opened() {
        let (t, docs, other) = layout();
        symlink("/etc", docs.join("etc")).unwrap();
        // nothing checked without a jail
        assert!(open(&t.path().join("secret")).is_ok());
        let _jail = Jail::enter();
        // nothing admitted yet: nothing at all
        assert!(is_outside(&open(&docs.join("a/b/f.txt")).unwrap_err()));
        Jail::admit(&docs).unwrap();
        assert!(open(&docs.join("a/b/f.txt")).is_ok());
        assert!(is_outside(&open(&other.join("o.txt")).unwrap_err()));
        assert!(is_outside(&open(&t.path().join("secret")).unwrap_err()));
        // the last component is never followed
        assert_eq!(open(&docs.join("etc")).unwrap_err().raw_os_error(), Some(libc::ELOOP));
        // a folder on the way swapped for a link (the race): the descriptor tells
        assert!(is_outside(&open(&docs.join("etc/hostname")).unwrap_err()));
        assert!(is_outside(&read_dir(&docs.join("etc/ssl")).err().unwrap()));
        let names: Vec<_> = read_dir(&docs.join("a")).unwrap().map(|e| e.unwrap().path()).collect();
        assert_eq!(names, vec![docs.join("a/b")]);
        assert!(matches!(link_target(&docs.join("etc")), Some(Err(ref e)) if is_outside(e)));
        assert!(matches!(link_target(&other.join("o.txt")), Some(Err(ref e)) if is_outside(e)));
        drop(_jail);
        assert!(link_target(&docs.join("etc")).is_none());
    }

    #[test]
    fn a_folder_swapped_while_resolving_is_caught() {
        // the race: `a` becomes a link to the outside after the path was resolved; what is
        // opened afterwards through the old path is refused
        let (t, docs, _) = layout();
        let root = Root::open(&docs).unwrap();
        let real = root.resolve(Path::new("a/b/f.txt"), true).unwrap();
        let _jail = Jail::enter();
        admit(Arc::new(root));
        fs::rename(docs.join("a"), docs.join("a-old")).unwrap();
        fs::create_dir_all(t.path().join("x/b")).unwrap();
        fs::write(t.path().join("x/b/f.txt"), "outside").unwrap();
        symlink(t.path().join("x"), docs.join("a")).unwrap();
        assert!(is_outside(&open(&real).unwrap_err()));
    }

    fn ctime(p: &Path) -> (i64, i64) {
        use std::os::unix::fs::MetadataExt;
        let m = fs::symlink_metadata(p).unwrap();
        (m.ctime(), m.ctime_nsec())
    }

    #[test]
    fn adoption_never_follows_a_swapped_folder() {
        // a container owning the app folder swaps a subfolder for a link to the outside
        // (`/etc`): the ownership walk changes the link itself and never what it leads to.
        // chown to the ids an item already has still updates its ctime: that tells what was
        // touched without any capability.
        let (t, docs, _) = layout();
        let outside = t.path().join("etc");
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("shadow"), "secret").unwrap();
        fs::create_dir_all(docs.join("new/sub")).unwrap();
        fs::write(docs.join("new/sub/f"), "x").unwrap();
        fs::rename(docs.join("new/sub"), docs.join("new/sub-old")).unwrap();
        symlink(&outside, docs.join("new/sub")).unwrap();
        let before = (ctime(&outside), ctime(&outside.join("shadow")));
        std::thread::sleep(std::time::Duration::from_millis(20));
        let _jail = Jail::enter();
        Jail::admit(&docs).unwrap();
        let top = openat(libc::AT_FDCWD, docs.join("new").as_os_str(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW).unwrap();
        // SAFETY: plain getters
        let (uid, gid) = unsafe { (libc::getuid(), libc::getgid()) };
        let old_file = ctime(&docs.join("new/sub-old/f"));
        adopt_below(top, uid, gid).unwrap();
        assert_eq!((ctime(&outside), ctime(&outside.join("shadow"))), before, "the link's target was changed");
        assert_ne!(ctime(&docs.join("new/sub-old/f")), old_file, "the real items were not changed");
        // the folder of an item, reached through a link: refused, never read for its owner
        assert!(parent_owner(&docs.join("new/sub/shadow")).is_err());
        assert!(parent_owner(&docs.join("new/sub-old/f")).is_ok());
        // a folder swapped for a link to the outside of the jail on the way: refused too
        fs::create_dir_all(outside.join("x")).unwrap();
        symlink(&outside, docs.join("away")).unwrap();
        assert!(is_outside(&open_parent(&docs.join("away/x/y")).unwrap_err()));
    }
}
