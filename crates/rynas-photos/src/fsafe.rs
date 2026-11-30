//! Opening inside a library without ever leaving it (`docs/photos/01-architecture.md` §2):
//! everything starts from the root's descriptor, links are never followed and the walk never
//! crosses into another filesystem.

use std::ffi::CString;
use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

const RESOLVE_NO_XDEV: u64 = 0x01;
const RESOLVE_NO_MAGICLINKS: u64 = 0x02;
const RESOLVE_NO_SYMLINKS: u64 = 0x04;
const RESOLVE_BENEATH: u64 = 0x08;

/// `struct open_how` of openat2(2).
#[repr(C)]
struct OpenHow {
    flags: u64,
    mode: u64,
    resolve: u64,
}

/// Cleared the first time the kernel (or a filter) says openat2 is not there.
static OPENAT2: AtomicBool = AtomicBool::new(true);

fn cstr(b: &[u8]) -> io::Result<CString> {
    CString::new(b).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))
}

/// openat(2) with `O_CLOEXEC`.
pub(crate) fn openat(dir: RawFd, name: &[u8], flags: i32) -> io::Result<OwnedFd> {
    let c = cstr(name)?;
    // SAFETY: a valid C string; the descriptor returned is ours
    let fd = unsafe { libc::openat(dir, c.as_ptr(), flags | libc::O_CLOEXEC) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: just opened
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

fn openat2(dir: RawFd, path: &[u8], flags: i32, resolve: u64) -> io::Result<OwnedFd> {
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

pub(crate) fn fstat(fd: BorrowedFd) -> io::Result<libc::stat> {
    // SAFETY: zeroed out-parameter, an open descriptor
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(fd.as_raw_fd(), &mut st) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(st)
}

/// fstatat(2) of `name` in `dir`, a link reported as itself.
pub(crate) fn lstat_at(dir: RawFd, name: &[u8]) -> io::Result<libc::stat> {
    let c = cstr(name)?;
    // SAFETY: zeroed out-parameter, a valid C string
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstatat(dir, c.as_ptr(), &mut st, libc::AT_SYMLINK_NOFOLLOW) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(st)
}

pub(crate) fn is_dir(st: &libc::stat) -> bool {
    st.st_mode & libc::S_IFMT == libc::S_IFDIR
}

pub(crate) fn is_file(st: &libc::stat) -> bool {
    st.st_mode & libc::S_IFMT == libc::S_IFREG
}

/// The library root: a directory, not a link (rynasd hands out checked roots; this is the
/// last guard).
pub fn open_root(path: &Path) -> io::Result<OwnedFd> {
    if !path.is_absolute() {
        return Err(io::Error::from(io::ErrorKind::InvalidInput));
    }
    openat(libc::AT_FDCWD, path.as_os_str().as_bytes(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW)
}

/// A relative path made only of plain names: no empty, `.` or `..` part, not absolute.
fn plain(rel: &str) -> bool {
    !rel.is_empty() && !rel.starts_with('/') && rel.split('/').all(|p| !p.is_empty() && p != "." && p != "..")
}

/// Opens the regular file `rel` below `root` for reading: never through a link, never on
/// another filesystem.
pub fn open_beneath(root: BorrowedFd, rel: &str) -> io::Result<File> {
    if !plain(rel) {
        return Err(io::Error::from(io::ErrorKind::InvalidInput));
    }
    let flags = libc::O_RDONLY | libc::O_NOFOLLOW;
    let mut tries = 0;
    let mut opened = None;
    while opened.is_none() && OPENAT2.load(Ordering::Relaxed) && tries < 3 {
        tries += 1;
        match openat2(root.as_raw_fd(), rel.as_bytes(), flags, RESOLVE_BENEATH | RESOLVE_NO_SYMLINKS | RESOLVE_NO_MAGICLINKS | RESOLVE_NO_XDEV) {
            Ok(fd) => opened = Some(fd),
            Err(e) => match e.raw_os_error() {
                // a rename raced the resolution: the kernel asks to try again
                Some(libc::EAGAIN) => continue,
                // not there, or filtered: the walk below does the same by hand
                Some(libc::ENOSYS) | Some(libc::EPERM) | Some(libc::EINVAL) | Some(libc::E2BIG) => {
                    OPENAT2.store(false, Ordering::Relaxed);
                }
                // ELOOP (a link), EXDEV (out of the root or the filesystem) and the rest
                _ => return Err(e),
            },
        }
    }
    let fd = match opened {
        Some(fd) => fd,
        None => walk(root, rel, flags)?,
    };
    let st = fstat(std::os::fd::AsFd::as_fd(&fd))?;
    if !is_file(&st) {
        return Err(io::Error::from(io::ErrorKind::InvalidInput));
    }
    Ok(File::from(fd))
}

/// openat2's rules by hand: one name at a time, `O_NOFOLLOW` on each, same device as the root.
fn walk(root: BorrowedFd, rel: &str, flags: i32) -> io::Result<OwnedFd> {
    let dev = fstat(root)?.st_dev;
    let mut parts = rel.split('/').peekable();
    let mut cur: Option<OwnedFd> = None;
    while let Some(name) = parts.next() {
        let dir = cur.as_ref().map_or(root.as_raw_fd(), |f| f.as_raw_fd());
        let last = parts.peek().is_none();
        let fd = if last { openat(dir, name.as_bytes(), flags)? } else { openat(dir, name.as_bytes(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW)? };
        if fstat(std::os::fd::AsFd::as_fd(&fd))?.st_dev != dev {
            return Err(io::Error::from_raw_os_error(libc::EXDEV));
        }
        cur = Some(fd);
    }
    cur.ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::fd::AsFd;

    #[test]
    fn refuses_links_and_dot_dot() {
        let d = tempfile::tempdir().unwrap();
        let out = tempfile::tempdir().unwrap();
        std::fs::write(out.path().join("secret.jpg"), b"x").unwrap();
        std::fs::create_dir(d.path().join("a")).unwrap();
        std::fs::write(d.path().join("a/b.jpg"), b"y").unwrap();
        std::os::unix::fs::symlink(out.path(), d.path().join("out")).unwrap();
        std::os::unix::fs::symlink(out.path().join("secret.jpg"), d.path().join("s.jpg")).unwrap();
        let root = open_root(d.path()).unwrap();
        assert!(open_beneath(root.as_fd(), "a/b.jpg").is_ok());
        assert!(open_beneath(root.as_fd(), "out/secret.jpg").is_err());
        assert!(open_beneath(root.as_fd(), "s.jpg").is_err());
        assert!(open_beneath(root.as_fd(), "../x").is_err());
        assert!(open_beneath(root.as_fd(), "a/../a/b.jpg").is_err());
        assert!(open_beneath(root.as_fd(), "a").is_err(), "a folder is not a file");
        // the hand walk refuses the same
        assert!(walk(root.as_fd(), "a/b.jpg", libc::O_RDONLY | libc::O_NOFOLLOW).is_ok());
        assert!(walk(root.as_fd(), "out/secret.jpg", libc::O_RDONLY | libc::O_NOFOLLOW).is_err());
        assert!(walk(root.as_fd(), "s.jpg", libc::O_RDONLY | libc::O_NOFOLLOW).is_err());
        // a root that is a link is refused
        let link = out.path().join("root-link");
        std::os::unix::fs::symlink(d.path(), &link).unwrap();
        assert!(open_root(&link).is_err());
    }
}
