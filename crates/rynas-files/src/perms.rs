//! Permissions, owner and group of the chosen items and, if asked, of all that is in them: the
//! rule is ryfile's. Only the bits the user touched change: a mask over each item's own mode.
//! Links are never followed, another filesystem mounted inside is not entered, and how each
//! item was is told, for the undo.
//!
//! Landlock does not cover chmod nor chown: what keeps an administrator's worker inside the
//! apps' folders is the descriptor. Each item is opened by name in the folder already open
//! (never through a link), its real place is checked ([`crate::confine::check`]), and what is
//! changed is that descriptor, whatever its name is given to meanwhile.
//!
//! setuid and setgid are never given, and what has one keeps its permissions (a file its owner
//! too): rynasd's sandbox (`RestrictSUIDSGID`) lets no mode with them through, and without it
//! the kernel would take the bit away unasked.

use std::ffi::{CString, OsStr};
use std::fs::File;
use std::io;
use std::os::fd::{AsFd, AsRawFd, FromRawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// Up to this many items of a job are remembered as they were; past it there is no undo.
pub const KEPT: usize = 100_000;
/// The bits that can be changed: read, write, execute, and a folder's sticky bit.
pub const OFFERED: u32 = 0o1777;
const SPECIAL: u32 = 0o6000;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Change {
    /// the bits to set as they are in `bits`
    #[serde(default)]
    pub mask: u32,
    #[serde(default)]
    pub bits: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uid: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gid: Option<u32>,
    /// all that is in the folders too
    #[serde(default)]
    pub deep: bool,
}

/// How an item was. `ino`: the item itself, not whatever has its name by now.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Was {
    pub path: PathBuf,
    pub ino: u64,
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
}

/// Hears what came of each item: how it was, if it changed, and what went wrong. False stops.
pub type Tell<'a> = &'a mut dyn FnMut(&Path, Option<Was>, io::Result<()>) -> bool;

impl Change {
    /// Whether it asks for something, and only for what is offered.
    pub fn valid(&self) -> bool {
        let id = |i: Option<u32>| i != Some(u32::MAX);
        self.mask & !OFFERED == 0 && self.bits & !self.mask == 0 && id(self.uid) && id(self.gid) && (self.mask != 0 || self.uid.is_some() || self.gid.is_some())
    }

    /// The mode of an item after the change. Inside a folder (`inner`) the right to execute
    /// goes to folders and to files that some may execute already (chmod's `X`).
    pub fn mode(&self, old: u32, dir: bool, inner: bool) -> u32 {
        let mut mask = self.mask & OFFERED;
        if inner && !dir {
            if old & 0o111 == 0 {
                mask &= !(self.bits & 0o111);
            }
            // sticky is for the chosen items and for folders
            mask &= 0o777;
        }
        old & 0o7777 & !mask | self.bits & mask
    }
}

/// An item by its descriptor (`O_PATH`: nothing is read, a link is the link itself).
struct Held {
    f: File,
    path: PathBuf,
}

impl Held {
    fn open(dir: Option<&Held>, name: &OsStr, path: PathBuf) -> io::Result<Held> {
        let c = CString::new(name.as_bytes())?;
        let at = dir.map_or(libc::AT_FDCWD, |d| d.f.as_raw_fd());
        // SAFETY: a valid C string; the new descriptor is owned by the File
        let f = unsafe {
            let fd = libc::openat(at, c.as_ptr(), libc::O_PATH | libc::O_NOFOLLOW | libc::O_CLOEXEC);
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            File::from_raw_fd(fd)
        };
        crate::confine::check(f.as_fd())?;
        Ok(Held { f, path })
    }

    fn by_fd(&self) -> String {
        format!("/proc/self/fd/{}", self.f.as_raw_fd())
    }

    /// The mount it lies on.
    fn mount(&self) -> Option<u64> {
        // SAFETY: an empty path with AT_EMPTY_PATH asks about the descriptor; zeroed room
        unsafe {
            let mut s: libc::statx = std::mem::zeroed();
            let r = libc::statx(self.f.as_raw_fd(), c"".as_ptr(), libc::AT_EMPTY_PATH, libc::STATX_MNT_ID, &mut s);
            (r == 0 && s.stx_mask & libc::STATX_MNT_ID != 0).then_some(s.stx_mnt_id)
        }
    }

    /// The items of a folder by name, in order.
    fn names(&self) -> io::Result<Vec<std::ffi::OsString>> {
        let mut names = std::fs::read_dir(self.by_fd())?.map(|e| e.map(|e| e.file_name())).collect::<io::Result<Vec<_>>>()?;
        names.sort_unstable();
        Ok(names)
    }

    /// Gives it the mode (none for a link) and the owner; how it was, if something changed.
    fn set(&self, m: &std::fs::Metadata, mode: Option<u32>, uid: u32, gid: u32) -> (Option<Was>, io::Result<()>) {
        let old = m.mode() & 0o7777;
        let was = || Some(Was { path: self.path.clone(), ino: m.ino(), mode: old, uid: m.uid(), gid: m.gid() });
        let mut done = None;
        let owner = (uid, gid) != (m.uid(), m.gid());
        let mode = mode.filter(|new| !m.is_symlink() && *new != old);
        if old & SPECIAL != 0 && !m.is_symlink() && (mode.is_some() || owner && !m.is_dir()) {
            return (None, Err(io::Error::other(t!("it has setuid or setgid: it stays as it is"))));
        }
        if owner {
            let some = |new: u32, old: u32| if new == old { u32::MAX } else { new };
            // SAFETY: an empty path with AT_EMPTY_PATH changes the descriptor's own item
            let r = unsafe { libc::fchownat(self.f.as_raw_fd(), c"".as_ptr(), some(uid, m.uid()), some(gid, m.gid()), libc::AT_EMPTY_PATH) };
            if r != 0 {
                return (None, Err(io::Error::last_os_error()));
            }
            done = was();
        }
        if let Some(mode) = mode {
            if let Err(e) = std::fs::set_permissions(self.by_fd(), std::fs::Permissions::from_mode(mode)) {
                return (done, Err(e));
            }
            done = was();
        }
        (done, Ok(()))
    }
}

/// Changes the chosen items. False: stopped by `tell`.
pub fn change(c: &Change, sources: &[PathBuf], tell: Tell) -> bool {
    sources.iter().all(|p| match Held::open(None, p.as_os_str(), p.clone()) {
        Ok(h) => walk(&h, c, false, h.mount(), tell),
        Err(e) => tell(p, None, Err(e)),
    })
}

/// Gives each item back what it was, the last changed first. One that is no longer the same
/// item stays as it is. False: stopped by `tell`.
pub fn back<'a>(list: impl DoubleEndedIterator<Item = &'a Was>, tell: Tell) -> bool {
    list.rev().all(|w| {
        let found = Held::open(None, w.path.as_os_str(), w.path.clone()).and_then(|h| Ok((h.f.metadata()?, h)));
        match found {
            Ok((m, _)) if m.ino() != w.ino => tell(&w.path, None, Err(io::Error::other(t!("another item has its name now: left as it is")))),
            Ok((m, h)) => {
                // what it has of setuid and setgid is not for an undo to give or take
                let mode = m.mode() & SPECIAL | w.mode & OFFERED;
                let (was, r) = h.set(&m, Some(mode), w.uid, w.gid);
                tell(&w.path, was, r)
            }
            Err(e) => tell(&w.path, None, Err(e)),
        }
    })
}

/// How many items [`change`] goes through. None: stopped by `go`.
pub fn count(sources: &[PathBuf], deep: bool, go: &mut dyn FnMut(u64) -> bool) -> Option<u64> {
    let mut n = 0;
    for p in sources {
        n += 1;
        if deep && let Ok(h) = Held::open(None, p.as_os_str(), p.clone()) {
            let mount = h.mount();
            if !count_in(&h, mount, &mut n, go) {
                return None;
            }
        }
    }
    go(n).then_some(n)
}

fn count_in(h: &Held, mount: Option<u64>, n: &mut u64, go: &mut dyn FnMut(u64) -> bool) -> bool {
    if !h.f.metadata().is_ok_and(|m| m.is_dir()) {
        return true;
    }
    for name in h.names().unwrap_or_default() {
        let Ok(k) = Held::open(Some(h), &name, h.path.join(&name)) else {
            *n += 1;
            continue;
        };
        if k.mount() != mount {
            continue;
        }
        *n += 1;
        if !go(*n) || !count_in(&k, mount, n, go) {
            return false;
        }
    }
    true
}

fn walk(h: &Held, c: &Change, inner: bool, mount: Option<u64>, tell: Tell) -> bool {
    let m = match h.f.metadata() {
        Ok(m) => m,
        Err(e) => return tell(&h.path, None, Err(e)),
    };
    let mode = (!m.is_symlink()).then(|| c.mode(m.mode(), m.is_dir(), inner));
    let set = |tell: Tell| {
        let (was, r) = h.set(&m, mode, c.uid.unwrap_or(m.uid()), c.gid.unwrap_or(m.gid()));
        tell(&h.path, was, r)
    };
    if !(m.is_dir() && c.deep) {
        return set(tell);
    }
    // a folder its owner will not be able to read: after what is in it
    let last = mode.is_some_and(|m| m & 0o500 != 0o500);
    if !last && !set(tell) {
        return false;
    }
    match h.names() {
        Ok(names) => {
            for n in names {
                let path = h.path.join(&n);
                let go = match Held::open(Some(h), &n, path.clone()) {
                    Ok(k) if k.mount() != mount => true,
                    Ok(k) => walk(&k, c, true, mount, tell),
                    Err(e) => tell(&path, None, Err(e)),
                };
                if !go {
                    return false;
                }
            }
        }
        Err(e) => {
            if !tell(&h.path, None, Err(e)) {
                return false;
            }
        }
    }
    !last || set(tell)
}

/// Whether an item has an access list: its group bits are then the list's mask.
fn has_acl(p: &Path) -> bool {
    let Ok(c) = CString::new(p.as_os_str().as_bytes()) else { return false };
    // SAFETY: valid C strings, no buffer: only the size is asked
    unsafe { libc::lgetxattr(c.as_ptr(), c"system.posix_acl_access".as_ptr(), std::ptr::null_mut(), 0) > 0 }
}

/// Whether the filesystem of `p` has no permissions of its own.
pub fn without_modes(p: &Path) -> bool {
    crate::jobs::queue::fs_kind(p).is_some_and(|k| matches!(k.as_str(), "vfat" | "msdos" | "exfat" | "ntfs" | "ntfs3" | "fuseblk" | "cifs" | "smb3"))
}

/// What the window shows of the chosen items: the bits all of them have (`all`) and those some
/// have (`any`), links left out; the owner and group when they are the same.
#[derive(Debug, Default, PartialEq, Serialize)]
pub struct Shown {
    pub count: usize,
    pub dirs: usize,
    pub links: usize,
    pub all: u32,
    pub any: u32,
    pub uid: Option<u32>,
    pub gid: Option<u32>,
    pub owner: Option<String>,
    pub group: Option<String>,
    pub acl: bool,
}

pub fn shown(items: &[PathBuf]) -> io::Result<Shown> {
    let mut s = Shown { count: items.len(), all: 0o7777, ..Shown::default() };
    let mut ids: Option<(Option<u32>, Option<u32>)> = None;
    for p in items {
        let m = std::fs::symlink_metadata(p)?;
        if m.is_symlink() {
            s.links += 1;
        } else {
            s.dirs += usize::from(m.is_dir());
            s.all &= m.mode();
            s.any |= m.mode() & 0o7777;
            s.acl = s.acl || has_acl(p);
        }
        let same = |seen: Option<u32>, id: u32| seen.filter(|s| *s == id);
        ids = Some(ids.map_or((Some(m.uid()), Some(m.gid())), |(u, g)| (same(u, m.uid()), same(g, m.gid()))));
    }
    if s.links == s.count {
        s.all = 0;
    }
    (s.uid, s.gid) = ids.unwrap_or_default();
    s.owner = s.uid.map(|u| crate::identity::user_name(u).unwrap_or_else(|| u.to_string()));
    s.group = s.gid.map(|g| crate::identity::group_name(g).unwrap_or_else(|| g.to_string()));
    Ok(s)
}

/// The accounts of a file such as /etc/passwd: number and name, by name.
pub fn accounts(text: &str) -> Vec<(u32, String)> {
    let mut v: Vec<(u32, String)> = text
        .lines()
        .filter_map(|l| {
            let mut f = l.split(':');
            let name = f.next().filter(|n| !n.is_empty())?.to_string();
            Some((f.nth(1)?.parse().ok()?, name))
        })
        .collect();
    v.sort_by(|a, b| a.1.cmp(&b.1));
    v
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::symlink;

    fn set(mask: u32, bits: u32, deep: bool) -> Change {
        Change { mask, bits, deep, ..Change::default() }
    }

    fn mode(p: &Path) -> u32 {
        fs::symlink_metadata(p).unwrap().mode() & 0o7777
    }

    fn give(p: &Path, mode: u32) {
        fs::set_permissions(p, fs::Permissions::from_mode(mode)).unwrap();
    }

    type Heard = (Vec<Was>, Vec<PathBuf>);

    fn hear(run: impl FnOnce(Tell) -> bool) -> Heard {
        let (mut was, mut bad) = (Vec::new(), Vec::new());
        assert!(run(&mut |p, w, r| {
            was.extend(w);
            if r.is_err() {
                bad.push(p.to_path_buf());
            }
            true
        }));
        (was, bad)
    }

    #[test]
    fn only_the_touched_bits_change() {
        let c = set(0o022, 0o020, true);
        assert_eq!(c.mode(0o100644, false, false), 0o664);
        assert_eq!(c.mode(0o100755, false, true), 0o775);
        // execution inside a folder: for folders and for what has it already
        let x = set(0o111, 0o111, true);
        assert_eq!(x.mode(0o100644, false, true), 0o644);
        assert_eq!(x.mode(0o100744, false, true), 0o755);
        assert_eq!(x.mode(0o40700, true, true), 0o711);
        assert_eq!(x.mode(0o100644, false, false), 0o755);
        // taken away from all
        assert_eq!(set(0o111, 0, true).mode(0o100755, false, true), 0o644);
        // what is there of setuid and setgid stays
        assert_eq!(set(0o777, 0o750, false).mode(0o42775, true, false), 0o2750);
    }

    #[test]
    fn only_what_is_offered_is_taken() {
        assert!(set(0o777, 0o644, false).valid() && set(0o1000, 0o1000, false).valid());
        assert!(!set(0o4000, 0o4000, false).valid() && !set(0o2000, 0, false).valid());
        assert!(!set(0, 0, true).valid() && !set(0o7, 0o70, false).valid());
        assert!(Change { uid: Some(0), ..Change::default() }.valid());
        assert!(!Change { uid: Some(u32::MAX), ..Change::default() }.valid());
    }

    #[test]
    fn a_folder_changes_with_all_in_it_and_goes_back() {
        let t = tempfile::tempdir().unwrap();
        let d = t.path().join("d");
        fs::create_dir_all(d.join("sub")).unwrap();
        for (f, m) in [("a", 0o644), ("sub/run", 0o755)] {
            fs::write(d.join(f), "x").unwrap();
            give(&d.join(f), m);
        }
        let outside = t.path().join("outside");
        fs::write(&outside, "x").unwrap();
        give(&outside, 0o644);
        symlink(&outside, d.join("link")).unwrap();
        give(&d, 0o755);
        give(&d.join("sub"), 0o755);
        let all = [d.clone()];
        assert_eq!(count(&all, true, &mut |_| true), Some(5));
        assert_eq!(count(&all, false, &mut |_| true), Some(1));
        assert_eq!(count(&all, true, &mut |_| false), None);
        // no one reads any more, the folders included: what is inside is still reached
        let (was, bad) = hear(|tell| change(&set(0o777, 0, true), &all, tell));
        assert!(bad.is_empty(), "{bad:?}");
        assert_eq!((was.len(), mode(&d), mode(&outside)), (4, 0, 0o644));
        let (_, bad) = hear(|tell| back(was.iter(), tell));
        assert!(bad.is_empty(), "{bad:?}");
        assert_eq!([mode(&d), mode(&d.join("sub")), mode(&d.join("a")), mode(&d.join("sub/run"))], [0o755, 0o755, 0o644, 0o755]);
        // again: nothing to do, nothing to go back to
        assert_eq!(hear(|tell| change(&set(0o400, 0o400, true), &all, tell)), (Vec::new(), Vec::new()));
    }

    #[test]
    fn an_undo_gives_nothing_to_another_item_and_no_setuid() {
        let t = tempfile::tempdir().unwrap();
        let f = t.path().join("f");
        fs::write(&f, "x").unwrap();
        give(&f, 0o600);
        let (mut was, _) = hear(|tell| change(&set(0o044, 0o044, false), std::slice::from_ref(&f), tell));
        was[0].mode |= SPECIAL;
        assert_eq!(hear(|tell| back(was.iter(), tell)).1.len(), 0);
        assert_eq!(mode(&f), 0o600);
        give(&f, 0o644);
        // both alive: the new one cannot have the number of the old
        fs::rename(&f, t.path().join("old")).unwrap();
        fs::write(&f, "y").unwrap();
        give(&f, 0o644);
        assert_eq!(hear(|tell| back(was.iter(), tell)), (Vec::new(), vec![f.clone()]));
        assert_eq!(mode(&f), 0o644);
    }

    #[test]
    fn what_has_setuid_or_setgid_stays_as_it_is() {
        let t = tempfile::tempdir().unwrap();
        let f = t.path().join("f");
        fs::write(&f, "x").unwrap();
        give(&f, 0o4755);
        let m = fs::metadata(&f).unwrap();
        let c = Change { uid: Some(m.uid() + 1), ..Change::default() };
        assert_eq!(hear(|tell| change(&c, std::slice::from_ref(&f), tell)), (Vec::new(), vec![f.clone()]));
        assert_eq!(hear(|tell| change(&set(0o077, 0, false), std::slice::from_ref(&f), tell)).1.len(), 1);
        assert_eq!(mode(&f), 0o4755);
        // a folder with setgid: what is in it changes, it does not
        let d = t.path().join("d");
        fs::create_dir(&d).unwrap();
        give(&d, 0o2775);
        fs::write(d.join("a"), "x").unwrap();
        give(&d.join("a"), 0o664);
        assert_eq!(hear(|tell| change(&set(0o020, 0, true), std::slice::from_ref(&d), tell)).1, std::slice::from_ref(&d));
        assert_eq!((mode(&d), mode(&d.join("a"))), (0o2775, 0o644));
    }

    #[test]
    fn a_stop_is_heard() {
        let t = tempfile::tempdir().unwrap();
        fs::write(t.path().join("a"), "x").unwrap();
        fs::write(t.path().join("b"), "x").unwrap();
        let mut n = 0;
        assert!(!change(&set(0o777, 0o700, true), &[t.path().to_path_buf()], &mut |_, _, _| {
            n += 1;
            n < 2
        }));
        assert_eq!(n, 2);
    }

    #[test]
    fn what_differs_is_told() {
        let t = tempfile::tempdir().unwrap();
        let (a, b, l) = (t.path().join("a"), t.path().join("b"), t.path().join("l"));
        for (p, m) in [(&a, 0o644), (&b, 0o600)] {
            fs::write(p, "x").unwrap();
            give(p, m);
        }
        symlink("nowhere", &l).unwrap();
        let s = shown(&[a.clone(), b, l.clone()]).unwrap();
        assert_eq!((s.count, s.dirs, s.links, s.all, s.any), (3, 0, 1, 0o600, 0o644));
        assert_eq!(s.uid, Some(fs::metadata(&a).unwrap().uid()));
        assert_eq!(shown(&[l]).unwrap().all, 0);
        assert!(shown(&[t.path().join("none")]).is_err());
    }

    #[test]
    fn accounts_are_read() {
        assert_eq!(accounts("root:x:0:0::/:/bin/sh\nbad\nann:x:1000:\n:x:5:\n"), vec![(1000, "ann".into()), (0, "root".into())]);
    }
}
