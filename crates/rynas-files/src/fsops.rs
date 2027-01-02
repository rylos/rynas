//! What the interface reads and the quick changes it makes, run in the CGI
//! process after it became the user.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::CString;
use std::fs::{self, Metadata};
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::Serialize;

use crate::wire::ApiError;

/// Never shown: the file manager's own temporary names (and those SynoFile left on a
/// volume that comes from a NAS that ran it), and the thumbnail folders another NAS's
/// photo app keeps beside the photos.
pub fn is_system_name(name: &str) -> bool {
    name == "@eaDir"
        || name.starts_with(".rynas-x-")
        || name.starts_with(PARK_PREFIX)
        || name.ends_with(".rynas-part")
        || name.ends_with(".rynas-upload")
        || name.ends_with(".rynas-edit")
        || name.starts_with(".synofile-")
        || name.ends_with(".synofile-part")
        || name.ends_with(".synofile-upload")
}

/// Whether folder `dir` shows anything inside: its first name not of the system (a name with a
/// dot only when `hidden`). A folder that cannot be read counts as full (its arrow stays).
pub fn has_children(dir: &Path, hidden: bool) -> bool {
    let Ok(rd) = crate::confine::read_dir(dir) else { return true };
    rd.flatten().any(|i| {
        let name = i.file_name().to_string_lossy().into_owned();
        !is_system_name(&name) && (hidden || !name.starts_with('.'))
    })
}

#[derive(Serialize)]
pub struct Entry {
    pub name: String,
    /// d directory, f file, l symlink, o anything else
    pub kind: char,
    pub size: u64,
    pub mtime: i64,
    pub mode: u32,
    /// for a symlink: whether it points to a directory
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub link_dir: bool,
    /// for a symlink: it leads out of its shared folder, and is never followed
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub outside: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub thumb: bool,
    /// a read-only btrfs snapshot: it cannot be renamed, moved or deleted
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub readonly: bool,
    /// for a recycle bin: whether something is in it
    #[serde(skip_serializing_if = "Option::is_none")]
    pub full: Option<bool>,
    /// the owner and the group, by id (their names in [`OwnerNames`]); none inside an archive
    #[serde(skip_serializing_if = "Option::is_none")]
    pub uid: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gid: Option<u32>,
    /// last read, and created (statx's birth time, where the file system keeps one): the
    /// list's optional Accessed and Created columns
    #[serde(skip_serializing_if = "Option::is_none")]
    pub atime: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub btime: Option<i64>,
    /// tags, rating and comment in user extended attributes ([`crate::marks`]): listings only
    #[serde(skip_serializing_if = "Option::is_none")]
    pub marks: Option<crate::marks::Marks>,
}

/// Most `id` commands run for one response ([`OwnerNames::of`]): a search over many unnamed ids stays quick.
const ID_COMMANDS: usize = 16;

/// The names of the owners and the groups of a listing's entries, once each beside them:
/// `{uid: name}` and `{gid: name}`. An id nobody has stays out (the interface shows the number).
#[derive(Serialize, Default, Debug, PartialEq)]
pub struct OwnerNames {
    pub users: BTreeMap<u32, String>,
    pub groups: BTreeMap<u32, String>,
}

impl OwnerNames {
    /// Asked where the worker runs: rynasd's sandbox and the worker's own (Landlock fences
    /// writes only, no seccomp of its own) leave the name service its sockets and caches
    /// (winbind, sssd) as for any process of the user. An id it does not name is asked to
    /// `id` (its groups' names kept for the gids), at most [`ID_COMMANDS`] times a response;
    /// past that the interface shows the number.
    pub fn of<'a>(entries: impl IntoIterator<Item = &'a Entry>) -> Self {
        let from_id = std::cell::RefCell::new(BTreeMap::new());
        let runs = std::cell::Cell::new(0);
        let user = |uid| {
            crate::identity::user_name(uid).or_else(|| {
                if runs.get() >= ID_COMMANDS {
                    return None;
                }
                runs.set(runs.get() + 1);
                let (name, groups) = crate::identity::id_command(uid)?;
                from_id.borrow_mut().extend(groups);
                Some(name)
            })
        };
        let group = |gid| crate::identity::group_name(gid).or_else(|| from_id.borrow().get(&gid).cloned());
        Self::with(entries, user, group)
    }

    /// Each id asked once, however many entries share it.
    fn with<'a>(entries: impl IntoIterator<Item = &'a Entry>, user: impl Fn(u32) -> Option<String>, group: impl Fn(u32) -> Option<String>) -> Self {
        let (mut uids, mut gids) = (BTreeSet::new(), BTreeSet::new());
        for e in entries {
            uids.extend(e.uid);
            gids.extend(e.gid);
        }
        // the users first: what `id` told of their groups names the gids the name service does not
        let users = uids.into_iter().filter_map(|id| Some((id, user(id)?))).collect();
        let groups = gids.into_iter().filter_map(|id| Some((id, group(id)?))).collect();
        Self { users, groups }
    }
}

fn kind(meta: &Metadata) -> char {
    let t = meta.file_type();
    if t.is_dir() {
        'd'
    } else if t.is_file() {
        'f'
    } else if t.is_symlink() {
        'l'
    } else {
        'o'
    }
}

pub fn entry(path: &Path, name: String, meta: &Metadata) -> Entry {
    let kind = kind(meta);
    let (link_dir, outside) = if kind == 'l' { link(path) } else { (false, false) };
    Entry { name, kind, size: if kind == 'd' { 0 } else { meta.len() }, mtime: meta.mtime(), mode: meta.mode() & 0o7777, link_dir, outside, thumb: false, readonly: kind == 'd' && readonly_subvolume(path, meta), full: None, uid: Some(meta.uid()), gid: Some(meta.gid()), atime: Some(meta.atime()), btime: birth(meta), marks: None }
}

/// When the item was created, from statx (Rust's metadata asks for it): None where the file
/// system keeps no birth time.
fn birth(meta: &Metadata) -> Option<i64> {
    let t = meta.created().ok()?;
    t.duration_since(std::time::UNIX_EPOCH).ok().and_then(|d| i64::try_from(d.as_secs()).ok())
}

/// For a symbolic link: whether it leads to a folder, and whether out of its share (then it
/// is not followed, not even to tell what it points to).
fn link(path: &Path) -> (bool, bool) {
    match crate::confine::link_target(path) {
        Some(Ok(target)) => (fs::metadata(target).is_ok_and(|m| m.is_dir()), false),
        Some(Err(e)) => (false, crate::confine::is_outside(&e)),
        None => (fs::metadata(path).is_ok_and(|m| m.is_dir()), false),
    }
}

/// Whether a folder is the top of a read-only btrfs subvolume: a snapshot
/// (btrbk's, a `#snapshot` folder). Only subvolume tops (inode 256) are asked.
fn readonly_subvolume(path: &Path, meta: &Metadata) -> bool {
    const BTRFS_FIRST_FREE_OBJECTID: u64 = 256;
    // _IOR(0x94, 25, u64)
    const BTRFS_IOC_SUBVOL_GETFLAGS: libc::c_ulong = 0x8008_9419;
    const BTRFS_SUBVOL_RDONLY: u64 = 1 << 1;
    if meta.ino() != BTRFS_FIRST_FREE_OBJECTID {
        return false;
    }
    let Ok(dir) = crate::confine::open(path) else { return false };
    let mut flags: u64 = 0;
    // SAFETY: an open directory and a u64 for the kernel to fill
    let rc = unsafe { libc::ioctl(std::os::fd::AsRawFd::as_raw_fd(&dir), BTRFS_IOC_SUBVOL_GETFLAGS as _, &mut flags) };
    rc == 0 && flags & BTRFS_SUBVOL_RDONLY != 0
}

/// Refuses to rename, move or delete the top of a read-only btrfs snapshot
/// ([`Entry::readonly`]). Its contents the kernel protects (EROFS, whatever the
/// capabilities), but its folder lies in the writable subvolume above: an administrator's
/// worker, which writes over the parent's permissions, would otherwise rename it or move it
/// into the recycle bin.
pub fn refuse_snapshot(path: &Path) -> Result<(), ApiError> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() && readonly_subvolume(path, &meta) => {
            Err(ApiError::read_only(t!("a read-only snapshot cannot be renamed, moved or deleted")))
        }
        _ => Ok(()),
    }
}

#[derive(Serialize)]
pub struct Listing {
    pub entries: Vec<Entry>,
    pub writable: bool,
}

pub fn list(dir: &Path) -> Result<Listing, ApiError> {
    let meta = fs::metadata(dir)?;
    if !meta.is_dir() {
        return Err(ApiError::invalid("path", t!("not a folder")));
    }
    // a set: a folder of photos has thousands of entries in both
    let thumbs = crate::thumbs::has_eadir(dir);
    let mut marks = true;
    let mut entries = Vec::new();
    for item in crate::confine::read_dir(dir)?.flatten() {
        let name = item.file_name().to_string_lossy().into_owned();
        if is_system_name(&name) {
            continue;
        }
        let path = item.path();
        // from the folder's descriptor: no walk of the whole path for every entry
        let Ok(meta) = item.metadata() else { continue };
        let mut e = entry(&path, name, &meta);
        e.thumb = e.kind == 'f' && (thumbs.contains(&item.file_name()) || crate::thumbs::can_make(&e.name));
        if e.kind == 'd' && e.name == crate::shares::RECYCLE {
            e.full = Some(bin_full(&path));
        }
        // tags, rating, comment: one more call per item (about a stat's cost), none at all
        // once the file system says it keeps no extended attributes
        if marks && matches!(e.kind, 'f' | 'd') {
            match crate::marks::read(&path) {
                Ok(m) => e.marks = m,
                Err(err) if crate::marks::unsupported(&err) => marks = false,
                Err(_) => {}
            }
        }
        entries.push(e);
    }
    Ok(Listing { entries, writable: access(dir, libc::W_OK | libc::X_OK) })
}

/// Whether a recycle bin holds anything: one entry read, not the whole bin.
fn bin_full(bin: &Path) -> bool {
    crate::confine::read_dir(bin).is_ok_and(|d| d.flatten().any(|i| !is_system_name(&i.file_name().to_string_lossy())))
}

/// Whether the worker may `mode` the file.
///
/// An ordinary worker asks access(2): the real user's permissions and ACLs. A worker that
/// writes over owners ([`crate::caps::writes_over_owners`]: an administrator's) must ask with
/// its effective identity *and capabilities*: access(2), and faccessat(2) without
/// `AT_EACCESS`, check with the real credentials and, for a uid other than 0, clear the
/// effective capabilities first (`access_override_creds` in the kernel), so a folder of
/// another uid would show as not writable although the worker can write there, and the
/// interface would hide Delete. faccessat2(2) with `AT_EACCESS` (Linux 5.8) keeps the
/// worker's credentials: `CAP_DAC_OVERRIDE` counts, and a read-only mount or a read-only
/// btrfs subvolume still answers EROFS, which no capability overrides. Asked as a system call
/// of its own: glibc emulates `AT_EACCESS` without faccessat2 from the mode bits alone.
/// Landlock is not asked (it does not answer access checks): the callers only ask inside the
/// shares, which the ruleset allows.
pub fn access(path: &Path, mode: i32) -> bool {
    let Ok(c) = CString::new(path.as_os_str().as_bytes()) else { return false };
    // SAFETY: valid C string
    let plain = || unsafe { libc::access(c.as_ptr(), mode) == 0 };
    if !crate::caps::writes_over_owners() {
        return plain();
    }
    // SAFETY: valid C string, integer arguments
    let rc = unsafe { libc::syscall(libc::SYS_faccessat2, libc::AT_FDCWD, c.as_ptr(), mode, libc::AT_EACCESS) };
    if rc == 0 {
        return true;
    }
    if io::Error::last_os_error().raw_os_error() != Some(libc::ENOSYS) {
        return false;
    }
    // a kernel older than 5.8: what the capabilities let through, the volume permitting
    let exists = fs::symlink_metadata(path).is_ok();
    access_without_faccessat2(plain(), exists, mode & libc::W_OK != 0, || read_only_mount(path))
}

/// [`access`] for a worker that writes over owners, where the kernel has no faccessat2:
/// what the user may do anyway, or anything on an existing item but writing on a read-only
/// volume. (A read-only btrfs snapshot on a writable volume is then not seen here: its top
/// is flagged by [`Entry::readonly`] and refused by [`refuse_snapshot`], and the kernel
/// refuses every write inside it.)
fn access_without_faccessat2(plain: bool, exists: bool, write: bool, read_only: impl FnOnce() -> bool) -> bool {
    plain || (exists && !(write && read_only()))
}

/// Whether `path` lies on a filesystem mounted read-only.
fn read_only_mount(path: &Path) -> bool {
    let Ok(c) = CString::new(path.as_os_str().as_bytes()) else { return false };
    // SAFETY: valid C string, a statvfs for the kernel to fill
    unsafe {
        let mut st: libc::statvfs = std::mem::zeroed();
        libc::statvfs(c.as_ptr(), &mut st) == 0 && st.f_flag & libc::ST_RDONLY != 0
    }
}

#[derive(Serialize)]
pub struct Details {
    pub name: String,
    pub kind: char,
    pub size: u64,
    pub mtime: i64,
    pub atime: i64,
    pub ctime: i64,
    pub mode: u32,
    pub owner: String,
    pub group: String,
    pub inode: u64,
    pub links: u64,
    pub target: Option<String>,
    /// a symbolic link out of its shared folder: not followed
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub outside: bool,
    pub readable: bool,
    pub writable: bool,
    pub device: u64,
}

pub fn details(path: &Path) -> Result<Details, ApiError> {
    let meta = fs::symlink_metadata(path)?;
    let target = meta.file_type().is_symlink().then(|| fs::read_link(path).map(|t| t.to_string_lossy().into_owned()).unwrap_or_default());
    // what a link leads to is asked only when it stays inside the share
    let (outside, followed) = match target.as_ref().and_then(|_| crate::confine::link_target(path)) {
        Some(Ok(real)) => (false, Some(real)),
        Some(Err(e)) => (crate::confine::is_outside(&e), None),
        None => (false, Some(path.to_path_buf())),
    };
    let can = |mode| followed.as_deref().is_some_and(|p| access(p, mode));
    Ok(Details {
        name: path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(),
        kind: kind(&meta),
        size: meta.len(),
        mtime: meta.mtime(),
        atime: meta.atime(),
        ctime: meta.ctime(),
        mode: meta.permissions().mode() & 0o7777,
        owner: crate::identity::user_name(meta.uid()).unwrap_or_else(|| meta.uid().to_string()),
        group: crate::identity::group_name(meta.gid()).unwrap_or_else(|| meta.gid().to_string()),
        inode: meta.ino(),
        links: meta.nlink(),
        target,
        outside,
        readable: can(libc::R_OK),
        writable: can(libc::W_OK),
        device: meta.dev(),
    })
}

pub fn mkdir(path: &Path) -> Result<(), ApiError> {
    fs::create_dir(path).map_err(|e| {
        if e.kind() == io::ErrorKind::AlreadyExists { ApiError::exists(t!("an item with this name already exists")) } else { ApiError::from(e) }
    })?;
    Ok(crate::confine::made_dir(path)?)
}

/// Renames without ever replacing: renameat2 with RENAME_NOREPLACE, and a
/// plain check where the filesystem lacks it. A rename that changes only the
/// case of a name on a case-insensitive filesystem (exFAT, FAT, casefolded
/// ext4: the new name is the same item) goes through.
pub fn rename_noreplace(from: &Path, to: &Path) -> io::Result<()> {
    let (Ok(a), Ok(b)) = (CString::new(from.as_os_str().as_bytes()), CString::new(to.as_os_str().as_bytes())) else {
        return Err(io::Error::from(io::ErrorKind::InvalidInput));
    };
    const RENAME_NOREPLACE: libc::c_uint = 1;
    // SAFETY: valid C strings
    let rc = unsafe { libc::syscall(libc::SYS_renameat2, libc::AT_FDCWD, a.as_ptr(), libc::AT_FDCWD, b.as_ptr(), RENAME_NOREPLACE) };
    if rc == 0 {
        return Ok(());
    }
    let e = io::Error::last_os_error();
    match e.raw_os_error() {
        Some(libc::EINVAL) | Some(libc::ENOSYS) => {
            // a case-only rename on a case-insensitive name is still fine
            if fs::symlink_metadata(to).is_ok() && !same_file(from, to) {
                return Err(io::Error::from(io::ErrorKind::AlreadyExists));
            }
            fs::rename(from, to)
        }
        // the "existing" name is the item itself, spelled with another case
        Some(libc::EEXIST) if case_only(from, to) && same_file(from, to) => fs::rename(from, to),
        _ => Err(e),
    }
}

/// Two paths of one folder whose names differ in case only.
fn case_only(a: &Path, b: &Path) -> bool {
    let name = |p: &Path| p.file_name().map(|n| n.to_string_lossy().to_lowercase());
    a.parent() == b.parent() && a != b && name(a) == name(b)
}

fn same_file(a: &Path, b: &Path) -> bool {
    match (fs::symlink_metadata(a), fs::symlink_metadata(b)) {
        (Ok(x), Ok(y)) => x.dev() == y.dev() && x.ino() == y.ino(),
        _ => false,
    }
}

pub fn rename(from: &Path, to: &Path) -> Result<(), ApiError> {
    rename_noreplace(from, to).map_err(|e| {
        if e.kind() == io::ErrorKind::AlreadyExists { ApiError::exists(t!("an item with this name already exists")) } else { e.into() }
    })
}

/// One rename of a batch ([`rename_many`]): the old name, the new one, why it failed.
#[derive(Serialize, Debug, PartialEq)]
pub struct Renamed {
    pub from: String,
    pub to: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// the rynas error code of the failure (`error_codes`), for the interface to translate
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code: Option<&'static str>,
    /// a failed item that could not go back under its own name: the name it has now (a
    /// "(restored)" one, or its parked name when even that failed)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kept_as: Option<String>,
}

/// The prefix of the names a batch rename parks its items under: `.rynas-ren-<pid>.<name>`,
/// the worker's pid and the whole original name, so an orphan (a worker killed half-way) is
/// put back by the next batch in its folder ([`recover_parked`]). Never listed
/// ([`is_system_name`]).
pub const PARK_PREFIX: &str = ".rynas-ren-";

/// Most items one batch rename takes: the interface refuses more before asking.
pub const MAX_RENAMES: usize = 10_000;

/// The parked name of `name` for the worker `pid`, or `None` when it would pass the 255
/// bytes a name may have (such an item is not swapped: it fails alone, before anything
/// moves).
fn park_name(name: &str, pid: u32) -> Option<String> {
    let parked = format!("{PARK_PREFIX}{pid}.{name}");
    (parked.len() <= 255).then_some(parked)
}

/// The pid and the original name of a parked name.
fn parked_parts(parked: &str) -> Option<(u32, &str)> {
    let rest = parked.strip_prefix(PARK_PREFIX)?;
    let (pid, name) = rest.split_once('.')?;
    let pid = pid.parse().ok()?;
    crate::shares::valid_name(name).is_ok().then_some((pid, name))
}

/// Whether the process `pid` still runs (a parked item of a live batch, the extraction
/// folder of a live job, is never touched).
pub fn alive(pid: u32) -> bool {
    let Ok(pid) = libc::pid_t::try_from(pid) else { return false };
    // SAFETY: signal 0 only checks
    let rc = unsafe { libc::kill(pid, 0) };
    rc == 0 || io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

/// Puts a parked item back under `name`, or, when that name is taken by now, under the first
/// free "name (restored).ext", "name (restored 2).ext"… Answers the name it got; an error
/// leaves it parked.
fn unpark(dir: &Path, parked: &Path, name: &str) -> io::Result<String> {
    match rename_noreplace(parked, &dir.join(name)) {
        Ok(()) => return Ok(name.to_string()),
        Err(e) if e.kind() != io::ErrorKind::AlreadyExists => return Err(e),
        Err(_) => {}
    }
    let (stem, ext) = match name.rfind('.') {
        Some(i) if i > 0 => (&name[..i], &name[i..]),
        _ => (name, ""),
    };
    for n in 1..=100 {
        let other = if n == 1 { format!("{stem} (restored){ext}") } else { format!("{stem} (restored {n}){ext}") };
        if other.len() > 255 {
            break;
        }
        match rename_noreplace(parked, &dir.join(&other)) {
            Ok(()) => return Ok(other),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::from(io::ErrorKind::AlreadyExists))
}

/// The items an earlier batch left parked in `dir` (its worker killed half-way: a client
/// gone, a timeout), put back: under their own name when free, else as "(restored)". Items
/// of a batch still running are left alone. Answers [parked name, name it got, or the error].
pub fn recover_parked(dir: &Path) -> Vec<(String, Result<String, String>)> {
    let mut out = Vec::new();
    let me = std::process::id();
    let Ok(rd) = crate::confine::read_dir(dir) else { return out };
    for item in rd.flatten() {
        let parked = item.file_name().to_string_lossy().into_owned();
        let Some((pid, name)) = parked_parts(&parked) else { continue };
        if pid == me || alive(pid) {
            continue;
        }
        let got = unpark(dir, &dir.join(&parked), name).map_err(|e| describe(&e));
        out.push((parked.clone(), got));
    }
    out
}

/// Renames several items of `dir` at once. A new name may be the old name of another item
/// of the batch (a swap, a shift of numbers 1→2→3→4): those items are parked under a hidden
/// name first ([`PARK_PREFIX`]). A new name taken by something outside the batch fails that
/// item alone; nothing is ever overwritten. `guard` may refuse an item (its real path) with a
/// reason: a read-only snapshot, a PC's backup folder. `progress(done, total)` hears of
/// every item renamed.
///
/// Any failure after an item was parked puts it back (under its own name, or a
/// "(restored)" one when that is taken by now: [`Renamed::kept_as`]); a whole item chain
/// that depends on a failed item fails with it before anything of it moves.
pub fn rename_many(dir: &Path, pairs: &[(String, String)], guard: impl Fn(&Path) -> Result<(), ApiError>, mut progress: impl FnMut(usize, usize)) -> Vec<Renamed> {
    use rynas_api_types::error_codes as c;
    use std::collections::{HashMap, HashSet};
    let taken = || (Some(t!("an item with this name already exists")), Some(c::ALREADY_EXISTS));
    let failed = |e: &io::Error| {
        if e.kind() == io::ErrorKind::AlreadyExists { taken() } else { (Some(describe(e)), Some(io_code(e))) }
    };
    let pid = std::process::id();
    let olds: HashSet<&str> = pairs.iter().map(|(a, _)| a.as_str()).collect();
    let mut seen: HashMap<&str, usize> = HashMap::new();
    let mut from_seen: HashMap<&str, usize> = HashMap::new();
    for (a, b) in pairs {
        *seen.entry(b.as_str()).or_default() += 1;
        *from_seen.entry(a.as_str()).or_default() += 1;
    }
    let mut out: Vec<Renamed> = pairs.iter().map(|(a, b)| Renamed { from: a.clone(), to: b.clone(), error: None, code: None, kept_as: None }).collect();
    let wanted_all: HashSet<&str> = pairs.iter().filter(|(a, b)| a != b).map(|(_, b)| b.as_str()).collect();
    let strict = crate::destname::refuses(dir, &[]);
    for r in out.iter_mut() {
        let from = dir.join(&r.from);
        let refused = if strict && r.from != r.to { crate::destname::check(&r.to).err() } else { None };
        // the names are single components: never a path, `..` or a NUL
        let (error, code) = if crate::shares::valid_name(&r.from).is_err() || crate::shares::valid_name(&r.to).is_err() || r.from.starts_with(PARK_PREFIX) || r.to.starts_with(PARK_PREFIX) {
            (Some(t!("invalid name")), Some(c::INVALID_VALUE))
        } else if let Some(e) = refused {
            (Some(e.message), Some(e.code))
        } else if seen[r.to.as_str()] > 1 || from_seen[r.from.as_str()] > 1 {
            (Some(t!("two items would get the same name")), Some(c::INVALID_VALUE))
        } else if let Err(e) = fs::symlink_metadata(&from) {
            failed(&e)
        } else if r.from != r.to && !olds.contains(r.to.as_str()) && fs::symlink_metadata(dir.join(&r.to)).is_ok() && !same_file(&from, &dir.join(&r.to)) {
            // taken by something else (a case-only change on a case-insensitive volume is
            // the item itself)
            taken()
        } else if r.from != r.to && wanted_all.contains(r.from.as_str()) && park_name(&r.from, pid).is_none() {
            (Some(t!("the name is too long to be swapped with another item's")), Some(c::INVALID_VALUE))
        } else if let Err(e) = guard(&from) {
            (Some(e.message), Some(e.code))
        } else {
            (None, None)
        };
        r.error = error;
        r.code = code;
    }
    // a name that stays taken (its item fails or keeps it) cannot be given away, along a
    // whole chain: repeated until nothing changes
    let settle = |out: &mut Vec<Renamed>| loop {
        let staying: HashSet<String> = out.iter().filter(|r| r.error.is_some() || r.from == r.to).map(|r| r.from.clone()).collect();
        let mut changed = false;
        for r in out.iter_mut().filter(|r| r.error.is_none() && r.from != r.to && staying.contains(&r.to)) {
            (r.error, r.code) = taken();
            changed = true;
        }
        if !changed {
            break;
        }
    };
    settle(&mut out);
    // 1. out of the way: the items whose name another item of the batch is to take
    let wanted: HashSet<String> = out.iter().filter(|r| r.error.is_none() && r.from != r.to).map(|r| r.to.clone()).collect();
    let mut parked: HashMap<String, PathBuf> = HashMap::new();
    for r in out.iter_mut().filter(|r| r.error.is_none() && r.from != r.to && wanted.contains(&r.from)) {
        let Some(name) = park_name(&r.from, pid) else { continue };
        let temp = dir.join(name);
        match rename_noreplace(&dir.join(&r.from), &temp) {
            Ok(()) => {
                parked.insert(r.from.clone(), temp);
            }
            Err(e) => (r.error, r.code) = failed(&e),
        }
    }
    // an item that could not be parked keeps its name: whoever wanted it fails, and so on
    settle(&mut out);
    let restore = |r: &mut Renamed, parked: &mut HashMap<String, PathBuf>| {
        if let Some(temp) = parked.remove(&r.from) {
            match unpark(dir, &temp, &r.from) {
                Ok(name) if name == r.from => {}
                Ok(name) => r.kept_as = Some(name),
                Err(_) => r.kept_as = temp.file_name().map(|n| n.to_string_lossy().into_owned()),
            }
        }
    };
    // parked, then failed through the chain: back at once, before any name is given
    for r in out.iter_mut().filter(|r| r.error.is_some()) {
        restore(r, &mut parked);
    }
    // 2. the new names
    let total = out.iter().filter(|r| r.error.is_none() && r.from != r.to).count();
    let mut done = 0;
    for r in out.iter_mut().filter(|r| r.error.is_none() && r.from != r.to) {
        let src = parked.get(&r.from).cloned().unwrap_or_else(|| dir.join(&r.from));
        match rename_noreplace(&src, &dir.join(&r.to)) {
            Ok(()) => {
                parked.remove(&r.from);
            }
            Err(e) => {
                // a name too long for this volume, a race: back under its own name
                (r.error, r.code) = failed(&e);
                restore(r, &mut parked);
            }
        }
        done += 1;
        progress(done, total);
    }
    out
}

#[derive(Serialize, Default)]
pub struct Usage {
    pub bytes: u64,
    pub files: u64,
    pub dirs: u64,
    pub unreadable: u64,
    /// stopped at the deadline: the numbers are a lower bound
    pub partial: bool,
}

pub fn usage(paths: &[PathBuf], budget: Duration) -> Usage {
    let deadline = Instant::now() + budget;
    let mut u = Usage::default();
    let mut stack: Vec<PathBuf> = paths.to_vec();
    while let Some(path) = stack.pop() {
        if Instant::now() > deadline {
            u.partial = true;
            break;
        }
        let Ok(meta) = fs::symlink_metadata(&path) else {
            u.unreadable += 1;
            continue;
        };
        if meta.is_dir() {
            u.dirs += 1;
            match crate::confine::read_dir(&path) {
                Ok(rd) => stack.extend(rd.flatten().filter(|e| !is_system_name(&e.file_name().to_string_lossy())).map(|e| e.path())),
                Err(_) => u.unreadable += 1,
            }
        } else {
            u.files += 1;
            u.bytes += meta.len();
        }
    }
    u
}

#[derive(Serialize)]
pub struct Hit {
    pub dir: String,
    #[serde(flatten)]
    pub entry: Entry,
}

#[derive(Serialize)]
pub struct SearchResult {
    pub hits: Vec<Hit>,
    pub scanned: u64,
    pub partial: bool,
    #[serde(flatten)]
    pub owners: OwnerNames,
}

impl SearchResult {
    pub(crate) fn new(hits: Vec<Hit>, scanned: u64, partial: bool) -> Self {
        let owners = OwnerNames::of(hits.iter().map(|h| &h.entry));
        Self { hits, scanned, partial, owners }
    }
}

/// What the search below a folder looks for: words that must all appear
/// in the name ("mkv" finds every .mkv), or a glob with * and ?. The fuzzy
/// matching is the interface's filter, on one folder.
pub struct Pattern {
    glob: Option<Vec<char>>,
    words: Vec<String>,
}

impl Pattern {
    pub fn new(query: &str) -> Self {
        let q = query.trim().to_lowercase();
        if q.contains('*') || q.contains('?') {
            Self { glob: Some(q.chars().collect()), words: Vec::new() }
        } else {
            Self { glob: None, words: q.split_whitespace().map(String::from).collect() }
        }
    }

    /// A wildcard pattern even without * or ?: then the whole name, in either case.
    pub fn glob(query: &str) -> Self {
        Self { glob: Some(query.trim().to_lowercase().chars().collect()), words: Vec::new() }
    }

    pub fn matches(&self, name: &str) -> bool {
        let name = name.to_lowercase();
        match &self.glob {
            Some(glob) => glob_match(glob, &name.chars().collect::<Vec<_>>()),
            None => !self.words.is_empty() && self.words.iter().all(|w| name.contains(w.as_str())),
        }
    }
}

fn glob_match(p: &[char], s: &[char]) -> bool {
    let (mut pi, mut si, mut star, mut mark) = (0, 0, None, 0);
    while si < s.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == s[si]) {
            pi += 1;
            si += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = Some(pi);
            mark = si;
            pi += 1;
        } else if let Some(st) = star {
            pi = st + 1;
            mark += 1;
            si = mark;
        } else {
            return false;
        }
    }
    p[pi..].iter().all(|&c| c == '*')
}

/// Walks below `root` breadth first, so near results come first, and
/// returns the matches with their directory relative to `root`.
/// `files_only`: folders are walked but not listed (the flat view).
pub fn search(root: &Path, pattern: &Pattern, limit: usize, budget: Duration, files_only: bool) -> SearchResult {
    let deadline = Instant::now() + budget;
    let mut hits = Vec::new();
    let mut scanned = 0u64;
    let mut queue = std::collections::VecDeque::from([PathBuf::new()]);
    while let Some(rel) = queue.pop_front() {
        let Ok(rd) = crate::confine::read_dir(&root.join(&rel)) else { continue };
        for item in rd.flatten() {
            if (scanned.is_multiple_of(256) && Instant::now() > deadline) || hits.len() >= limit {
                return SearchResult::new(hits, scanned, true);
            }
            let name = item.file_name().to_string_lossy().into_owned();
            if is_system_name(&name) || name == crate::shares::RECYCLE || name == "#snapshot" {
                continue;
            }
            scanned += 1;
            let Ok(kind) = item.file_type() else { continue };
            if kind.is_dir() {
                queue.push_back(rel.join(&name));
            }
            if pattern.matches(&name) && !(files_only && kind.is_dir()) {
                let Ok(meta) = fs::symlink_metadata(item.path()) else { continue };
                hits.push(Hit { dir: rel.to_string_lossy().into_owned(), entry: entry(&item.path(), name, &meta) });
            }
        }
    }
    SearchResult::new(hits, scanned, false)
}

/// Space on the filesystem holding `path`: (free for the user, total).
pub fn space(path: &Path) -> Option<(u64, u64)> {
    let c = CString::new(path.as_os_str().as_bytes()).ok()?;
    // SAFETY: zeroed out-parameter, valid C string
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(c.as_ptr(), &mut st) } != 0 {
        return None;
    }
    Some((st.f_bavail * st.f_frsize, st.f_blocks * st.f_frsize))
}

/// The rynas error code of an I/O error (`error_codes`), for the API and for the error
/// list of a job.
pub fn io_code(e: &io::Error) -> &'static str {
    use rynas_api_types::error_codes as c;
    if let Some(coded) = e.get_ref().and_then(|r| r.downcast_ref::<Coded>()) {
        return coded.code;
    }
    match e.raw_os_error() {
        Some(libc::EACCES) | Some(libc::EPERM) => c::PERMISSION_DENIED,
        Some(libc::ENOENT) => c::NOT_FOUND,
        Some(libc::EEXIST) | Some(libc::ENOTEMPTY) => c::ALREADY_EXISTS,
        Some(libc::ENOSPC) | Some(libc::EDQUOT) => c::INSUFFICIENT_STORAGE,
        Some(libc::EROFS) | Some(libc::ETXTBSY) => c::READ_ONLY,
        Some(libc::ENAMETOOLONG) | Some(libc::EISDIR) | Some(libc::ENOTDIR) | Some(libc::EINVAL) | Some(libc::ELOOP) => c::INVALID_VALUE,
        Some(libc::EBUSY) => c::BUSY,
        Some(libc::ETIMEDOUT) => c::TIMEOUT,
        Some(libc::EHOSTUNREACH) | Some(libc::ECONNREFUSED) | Some(libc::ECONNRESET) | Some(libc::ENETUNREACH) => c::REMOTE_UNREACHABLE,
        _ => match e.kind() {
            io::ErrorKind::NotFound => c::NOT_FOUND,
            io::ErrorKind::PermissionDenied => c::PERMISSION_DENIED,
            io::ErrorKind::AlreadyExists => c::ALREADY_EXISTS,
            io::ErrorKind::InvalidInput => c::INVALID_VALUE,
            io::ErrorKind::TimedOut => c::TIMEOUT,
            _ => c::INTERNAL,
        },
    }
}

/// An I/O error that knows its rynas error code (a server refusing the login, a changed
/// host key): [`io_code`] reads it back.
#[derive(Debug)]
pub struct Coded {
    pub code: &'static str,
    pub message: String,
}

impl std::fmt::Display for Coded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Coded {}

/// `io::Error` of `kind` with a rynas error `code` and an English message.
pub fn coded(kind: io::ErrorKind, code: &'static str, message: String) -> io::Error {
    io::Error::new(kind, Coded { code, message })
}

/// An I/O error in words (English) for the message next to the code.
pub fn describe(e: &io::Error) -> String {
    match e.raw_os_error() {
        Some(libc::EACCES) | Some(libc::EPERM) => t!("permission denied"),
        Some(libc::ENOENT) => t!("no longer exists"),
        Some(libc::EEXIST) => t!("already exists"),
        Some(libc::ENOSPC) => t!("the volume is full"),
        Some(libc::EDQUOT) => t!("disk quota exceeded"),
        Some(libc::EROFS) => t!("the volume is read-only"),
        Some(libc::ENOTEMPTY) => t!("the folder is not empty"),
        Some(libc::ENAMETOOLONG) => t!("name too long"),
        Some(libc::EISDIR) => t!("is a folder"),
        Some(libc::ENOTDIR) => t!("not a folder"),
        Some(libc::EXDEV) => t!("different volumes"),
        Some(libc::EIO) => t!("disk read or write error"),
        Some(libc::EBUSY) => t!("in use"),
        Some(libc::ELOOP) => t!("too many symbolic links"),
        _ => e.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn patterns() {
        let p = Pattern::new("fattura 2026");
        assert!(p.matches("Fattura_luce_2026.pdf"));
        assert!(!p.matches("fattura 2025.pdf"));
        assert!(Pattern::new("mkv").matches("Il Padrino (1972).MKV"));
        assert!(!Pattern::new("mkv").matches("trailer.mp4"));
        let g = Pattern::new("*.JPG");
        assert!(g.matches("IMG_0001.jpg"));
        assert!(!g.matches("IMG_0001.jpeg"));
        assert!(Pattern::new("img_00??.*").matches("IMG_0042.heic"));
        assert!(!Pattern::new("  ").matches("x"));
    }

    #[test]
    fn owner_names_once_each_and_unknown_ids_left_out() {
        let e = |uid, gid| Entry { name: "x".into(), kind: 'f', size: 0, mtime: 0, mode: 0o644, link_dir: false, outside: false, thumb: false, readonly: false, full: None, uid, gid, atime: None, btime: None, marks: None };
        let entries = [e(Some(1026), Some(100)), e(Some(1026), Some(990)), e(Some(4242), Some(100)), e(None, None)];
        let asked = std::cell::Cell::new(0);
        let user = |id| {
            asked.set(asked.get() + 1);
            (id == 1026).then(|| "alice".to_string())
        };
        let group = |id| match id {
            100 => Some("users".to_string()),
            990 => Some("rynas-admin".to_string()),
            _ => None,
        };
        let names = OwnerNames::with(&entries, user, group);
        // 1026 and 4242: each asked once; 4242 has no name and stays out
        assert_eq!(asked.get(), 2);
        assert_eq!(names.users, BTreeMap::from([(1026, "alice".to_string())]));
        assert_eq!(names.groups, BTreeMap::from([(100, "users".to_string()), (990, "rynas-admin".to_string())]));
        // in JSON: maps of ids as strings, beside the entries
        let v = serde_json::to_value(&names).unwrap();
        assert_eq!(v, serde_json::json!({ "users": { "1026": "alice" }, "groups": { "100": "users", "990": "rynas-admin" } }));
        // an entry without an owner (an archive's) sends no uid nor gid
        let none = serde_json::to_value(&entries[3]).unwrap();
        assert!(none.get("uid").is_none() && none.get("gid").is_none());
    }

    #[test]
    fn listings_and_searches_carry_the_owners() {
        let t = tempfile::tempdir().unwrap();
        fs::write(t.path().join("report.txt"), "x").unwrap();
        let meta = fs::metadata(t.path().join("report.txt")).unwrap();
        let listing = list(t.path()).unwrap();
        let e = &listing.entries[0];
        assert_eq!((e.uid, e.gid), (Some(meta.uid()), Some(meta.gid())));
        let names = OwnerNames::of(&listing.entries);
        assert_eq!(names.users.get(&meta.uid()), crate::identity::user_name(meta.uid()).as_ref());
        let found = serde_json::to_value(search(t.path(), &Pattern::new("report"), 10, Duration::from_secs(5), false)).unwrap();
        assert_eq!(found["hits"][0]["uid"], meta.uid());
        assert_eq!(found["hits"][0]["gid"], meta.gid());
        assert!(found["users"].is_object() && found["groups"].is_object());
        if let Some(name) = crate::identity::user_name(meta.uid()) {
            assert_eq!(found["users"][meta.uid().to_string()], name);
        }
    }

    #[test]
    fn without_faccessat2_the_powers_count_but_never_on_a_read_only_volume() {
        let ro = || true;
        let rw = || false;
        // what the user may do anyway
        assert!(access_without_faccessat2(true, true, true, ro));
        // an administrator's worker: any existing item, writable where the volume is
        assert!(access_without_faccessat2(false, true, true, rw));
        assert!(!access_without_faccessat2(false, true, true, ro));
        // reading or opening on a read-only volume is fine
        assert!(access_without_faccessat2(false, true, false, ro));
        // nothing there: nothing to do
        assert!(!access_without_faccessat2(false, false, false, rw));
    }

    #[test]
    fn an_ordinary_worker_asks_the_real_permissions() {
        use std::os::unix::fs::PermissionsExt;
        // SAFETY: plain getter
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let t = tempfile::tempdir().unwrap();
        let locked = t.path().join("locked");
        fs::create_dir(&locked).unwrap();
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o555)).unwrap();
        assert!(!crate::caps::writes_over_owners());
        assert!(access(t.path(), libc::W_OK | libc::X_OK));
        assert!(access(&locked, libc::R_OK | libc::X_OK));
        assert!(!access(&locked, libc::W_OK | libc::X_OK));
        assert!(!access(&t.path().join("missing"), libc::R_OK));
        assert!(!read_only_mount(t.path()));
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// The trap of access(2) for an administrator's worker, checked in an unprivileged user
    /// namespace: there the test runs as its own uid (not 0) with every capability effective
    /// (`unshare --keep-caps`), as a worker with `CAP_DAC_OVERRIDE` does. access(2) says a
    /// folder of mode 0555 is not writable (the kernel clears the capabilities of a uid other
    /// than 0 for it), [`access`] says it is (faccessat2 `AT_EACCESS`), and a read-only
    /// mount stays not writable (EROFS before any capability). Skipped where user namespaces
    /// or `unshare` are missing.
    #[test]
    fn an_administrators_worker_asks_with_its_powers() {
        use std::os::unix::fs::PermissionsExt;
        const STEP: &str = "RYNAS_TEST_ACCESS_DIR";
        if let Ok(dir) = std::env::var(STEP) {
            // inside the namespace
            let dir = Path::new(&dir);
            let (locked, ro) = (dir.join("locked"), dir.join("ro"));
            assert!(crate::caps::writes_over_owners(), "no CAP_DAC_OVERRIDE in the namespace");
            let c = CString::new(locked.as_os_str().as_bytes()).unwrap();
            // SAFETY: valid C string
            assert_ne!(unsafe { libc::access(c.as_ptr(), libc::W_OK | libc::X_OK) }, 0, "access(2) honoured the capabilities");
            assert!(access(&locked, libc::W_OK | libc::X_OK));
            let mounted = std::process::Command::new("mount").args(["--bind", "-o", "ro"]).arg(&ro).arg(&ro).status().is_ok_and(|s| s.success());
            if mounted {
                assert!(read_only_mount(&ro));
                assert!(!access(&ro, libc::W_OK | libc::X_OK));
                assert!(access(&ro, libc::R_OK | libc::X_OK));
            } else {
                eprintln!("no bind mount in the namespace: the read-only part is skipped");
            }
            return;
        }
        // SAFETY: plain getter
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let t = tempfile::tempdir().unwrap();
        let (locked, ro) = (t.path().join("locked"), t.path().join("ro"));
        fs::create_dir(&locked).unwrap();
        fs::create_dir(&ro).unwrap();
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o555)).unwrap();
        let exe = std::env::current_exe().unwrap();
        let out = std::process::Command::new("unshare")
            .args(["--user", "--map-current-user", "--mount", "--keep-caps", "--"])
            .arg(&exe)
            .args(["--exact", "fsops::tests::an_administrators_worker_asks_with_its_powers", "--nocapture", "--test-threads=1"])
            .env(STEP, t.path())
            .output();
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();
        let Ok(out) = out else {
            eprintln!("no unshare: skipped");
            return;
        };
        let text = String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr);
        if !out.status.success() && (text.contains("unshare failed") || text.contains("Operation not permitted") || text.contains("unrecognized option")) {
            eprintln!("no user namespace here: skipped ({})", text.trim());
            return;
        }
        assert!(out.status.success() && text.contains("1 passed"), "{text}");
    }

    #[test]
    fn rename_never_replaces() {
        let dir = std::env::temp_dir().join(format!("rynas-files-rename-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("a"), "a").unwrap();
        fs::write(dir.join("b"), "b").unwrap();
        assert_eq!(rename_noreplace(&dir.join("a"), &dir.join("b")).unwrap_err().kind(), io::ErrorKind::AlreadyExists);
        rename_noreplace(&dir.join("a"), &dir.join("c")).unwrap();
        assert_eq!(fs::read_to_string(dir.join("c")).unwrap(), "a");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn renames_many_with_swaps_and_shifts() {
        let dir = std::env::temp_dir().join(format!("rynas-files-many-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        for n in ["a", "b", "1", "2", "3", "x", "taken", "keep", "y"] {
            fs::write(dir.join(n), n).unwrap();
        }
        let p = |a: &str, b: &str| (a.to_string(), b.to_string());
        let ok = |_: &Path| Ok(());
        let quiet = |_: usize, _: usize| {};
        // a⇄b, 1→2→3→4, x onto a name outside the batch
        let mut ticks = Vec::new();
        let out = rename_many(&dir, &[p("a", "b"), p("b", "a"), p("1", "2"), p("2", "3"), p("3", "4"), p("x", "taken")], ok, |d, t| ticks.push((d, t)));
        assert_eq!(ticks.last(), Some(&(5, 5)));
        let read = |n: &str| fs::read_to_string(dir.join(n)).unwrap();
        assert_eq!((read("a"), read("b")), ("b".into(), "a".into()));
        assert_eq!((read("2"), read("3"), read("4")), ("1".into(), "2".into(), "3".into()));
        assert!(!dir.join("1").exists());
        assert_eq!((read("x"), read("taken")), ("x".into(), "taken".into()));
        let failed: Vec<&str> = out.iter().filter(|r| r.error.is_some()).map(|r| r.from.as_str()).collect();
        assert_eq!(failed, ["x"]);
        // two onto one name: neither goes
        let out = rename_many(&dir, &[p("a", "z"), p("b", "z")], ok, quiet);
        assert!(out.iter().all(|r| r.error.is_some()));
        assert!(dir.join("a").exists() && dir.join("b").exists());
        // a name a refused item keeps is not given away, along a whole chain
        let guard = |path: &Path| if path.ends_with("keep") { Err(ApiError::read_only("no")) } else { Ok(()) };
        let out = rename_many(&dir, &[p("keep", "k2"), p("y", "keep"), p("a", "y")], guard, quiet);
        assert!(out.iter().all(|r| r.error.is_some()), "{out:?}");
        assert_eq!((read("keep"), read("y")), ("keep".into(), "y".into()));
        // never a path, a parent, a NUL or a parked name
        for bad in ["../out", "sub/x", "..", "a\0b", "", ".rynas-ren-1.a"] {
            let out = rename_many(&dir, &[p("a", bad)], ok, quiet);
            assert!(out[0].error.is_some(), "{bad:?}");
            let out = rename_many(&dir, &[p(bad, "fine")], ok, quiet);
            assert!(out[0].error.is_some(), "{bad:?}");
        }
        assert!(!dir.join("fine").exists() && !dir.parent().unwrap().join("out").exists());
        // a name too long to be parked is not swapped, and its chain fails with it
        let long = "l".repeat(250);
        fs::write(dir.join(&long), "long").unwrap();
        let out = rename_many(&dir, &[p(&long, "a"), p("a", &long)], ok, quiet);
        assert!(out.iter().all(|r| r.error.is_some()), "{out:?}");
        assert_eq!((read(&long), read("a")), ("long".into(), "b".into()));
        // a phase 2 failure (here: a name the volume refuses) puts the parked item back
        let huge = "h".repeat(300);
        let out = rename_many(&dir, &[p("a", "b"), p("b", &huge)], ok, quiet);
        assert!(out.iter().any(|r| r.error.is_some()));
        assert!(dir.join("b").exists() || dir.join("a").exists());
        // nothing hidden left behind
        assert!(fs::read_dir(&dir).unwrap().flatten().all(|e| !e.file_name().to_string_lossy().starts_with('.')), "{:?}", fs::read_dir(&dir).unwrap().flatten().map(|e| e.file_name()).collect::<Vec<_>>());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn orphans_of_a_killed_batch_come_back() {
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path();
        // a pid no process has (above any pid_max)
        let dead = 999_999_999u32;
        fs::write(dir.join(format!(".rynas-ren-{dead}.free.txt")), "1").unwrap();
        fs::write(dir.join(format!(".rynas-ren-{dead}.taken.txt")), "2").unwrap();
        fs::write(dir.join("taken.txt"), "other").unwrap();
        // one of a batch still running (this very process) stays parked
        fs::write(dir.join(format!(".rynas-ren-{}.mine", std::process::id())), "3").unwrap();
        let mut got = recover_parked(dir);
        got.sort();
        assert_eq!(got.len(), 2, "{got:?}");
        assert_eq!(fs::read_to_string(dir.join("free.txt")).unwrap(), "1");
        assert_eq!(fs::read_to_string(dir.join("taken (restored).txt")).unwrap(), "2");
        assert_eq!(fs::read_to_string(dir.join("taken.txt")).unwrap(), "other");
        assert!(dir.join(format!(".rynas-ren-{}.mine", std::process::id())).exists());
        assert!(is_system_name(&format!(".rynas-ren-{dead}.x")));
    }

    #[test]
    fn case_only_names_are_the_item_itself() {
        assert!(case_only(Path::new("/d/a.jpg"), Path::new("/d/A.JPG")));
        assert!(!case_only(Path::new("/d/a.jpg"), Path::new("/d/b.jpg")));
        assert!(!case_only(Path::new("/d/a.jpg"), Path::new("/e/A.JPG")));
    }

    #[test]
    fn flat_search_lists_files_only() {
        let dir = std::env::temp_dir().join(format!("rynas-files-flat-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("a/b")).unwrap();
        fs::create_dir_all(dir.join("#recycle")).unwrap();
        fs::write(dir.join("top.txt"), "x").unwrap();
        fs::write(dir.join("a/b/deep.txt"), "x").unwrap();
        fs::write(dir.join("#recycle/gone.txt"), "x").unwrap();
        let all = Pattern::new("*");
        let mut flat: Vec<String> = search(&dir, &all, 100, Duration::from_secs(5), true).hits.iter().map(|h| format!("{}/{}", h.dir, h.entry.name)).collect();
        flat.sort();
        assert_eq!(flat, ["/top.txt", "a/b/deep.txt"]);
        let found = search(&dir, &all, 100, Duration::from_secs(5), false);
        assert_eq!(found.hits.len(), 4, "folders a and a/b listed too");
        let _ = fs::remove_dir_all(&dir);
    }
}
