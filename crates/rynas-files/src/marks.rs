//! Tags, rating and comment of files, kept in user extended attributes the way KDE keeps
//! them: `user.xdg.tags` (the tags, separated by commas), `user.baloo.rating` (0 to 10, two
//! per star) and `user.xdg.comment`. A color label is a tag named after its color ("Red"…,
//! [`LABELS`]), so other file managers show it as a tag and a tag "Red" given elsewhere is a
//! red label here. Read by the listing (one `llistxattr` per item, nothing more for an item
//! without any of them) and written by the `marks` route.

use serde::{Deserialize, Serialize};
use std::ffi::{CStr, CString};
use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

pub const TAGS: &str = "user.xdg.tags";
pub const RATING: &str = "user.baloo.rating";
pub const COMMENT: &str = "user.xdg.comment";

/// The color labels, by their tag (the interface's Ctrl+Alt+1… in this order).
pub const LABELS: [&str; 7] = ["Red", "Orange", "Yellow", "Green", "Blue", "Purple", "Grey"];

/// Most tags, and longest comment, a request may write.
const MAX_TAGS: usize = 64;
const MAX_TEXT: usize = 4096;

#[derive(Serialize, Clone, Debug, Default, PartialEq, Eq)]
pub struct Marks {
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    /// 0 to 10, two per star
    #[serde(skip_serializing_if = "is_zero")]
    pub rating: u8,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub comment: String,
}

fn is_zero(n: &u8) -> bool {
    *n == 0
}

impl Marks {
    pub fn is_empty(&self) -> bool {
        self.tags.is_empty() && self.rating == 0 && self.comment.is_empty()
    }

    fn has(&self, tag: &str) -> bool {
        self.tags.iter().any(|t| t.eq_ignore_ascii_case(tag))
    }

    fn add(&mut self, tag: &str) {
        let tag = clean_tag(tag);
        if !tag.is_empty() && !self.has(&tag) {
            self.tags.push(tag);
        }
    }

    fn remove(&mut self, tag: &str) {
        self.tags.retain(|t| !t.eq_ignore_ascii_case(tag.trim()));
    }
}

/// A change asked by the `marks` route, applied to each item in this order: `tags` replaces
/// them all, then `remove` and `add`; `labels_off` takes every color label away first (a new
/// label replaces the old one); `rating` and `comment` replace theirs when given.
#[derive(Deserialize, Default, Debug)]
#[serde(default)]
pub struct Change {
    pub names: Vec<String>,
    pub tags: Option<Vec<String>>,
    pub add: Vec<String>,
    pub remove: Vec<String>,
    pub labels_off: bool,
    pub rating: Option<u8>,
    pub comment: Option<String>,
}

impl Change {
    /// Whether the change is within bounds (a request cannot ask to write megabytes).
    pub fn valid(&self) -> bool {
        let tags = self.tags.as_ref().map_or(0, Vec::len) + self.add.len() + self.remove.len();
        let long = |v: &[String]| v.iter().any(|t| t.len() > 256);
        tags <= MAX_TAGS * 3
            && !long(self.tags.as_deref().unwrap_or_default())
            && !long(&self.add)
            && !long(&self.remove)
            && self.rating.is_none_or(|r| r <= 10)
            && self.comment.as_ref().is_none_or(|c| c.len() <= MAX_TEXT)
    }

    pub fn apply(&self, old: &Marks) -> Marks {
        let mut m = old.clone();
        if let Some(tags) = &self.tags {
            m.tags.clear();
            tags.iter().for_each(|t| m.add(t));
        }
        if self.labels_off {
            m.tags.retain(|t| label_of(t).is_none());
        }
        self.remove.iter().for_each(|t| m.remove(t));
        self.add.iter().for_each(|t| m.add(t));
        m.tags.truncate(MAX_TAGS);
        if let Some(r) = self.rating {
            m.rating = r.min(10);
        }
        if let Some(c) = &self.comment {
            m.comment = c.trim().to_string();
        }
        m
    }
}

/// The color label a tag stands for.
pub fn label_of(tag: &str) -> Option<usize> {
    LABELS.iter().position(|l| l.eq_ignore_ascii_case(tag))
}

/// A tag as written: a comma would split it (made a space), no blanks around.
fn clean_tag(tag: &str) -> String {
    tag.replace(',', " ").trim().to_string()
}

/// The tags of `user.xdg.tags`: separated by commas, blanks and repeats left out.
pub fn parse_tags(s: &str) -> Vec<String> {
    let mut m = Marks::default();
    s.split(',').for_each(|t| m.add(t));
    m.tags
}

/// `user.baloo.rating`: a number from 0 to 10.
pub fn parse_rating(s: &str) -> u8 {
    s.trim().parse::<u32>().map(|n| n.min(10) as u8).unwrap_or(0)
}

/// Whether an error says the file system keeps no extended attributes.
pub fn unsupported(e: &io::Error) -> bool {
    matches!(e.raw_os_error(), Some(libc::ENOTSUP))
}

/// The code of an error of writing marks, for the interface.
pub fn code(e: &io::Error) -> &'static str {
    match e.raw_os_error() {
        Some(libc::ENOTSUP) => "xattr_unsupported",
        Some(libc::EACCES) | Some(libc::EPERM) => "permission_denied",
        Some(libc::EROFS) => "read_only",
        Some(libc::ENOSPC) | Some(libc::E2BIG) => "too_large",
        Some(libc::ENOENT) => "not_found",
        _ => "internal",
    }
}

fn cpath(path: &Path) -> io::Result<CString> {
    CString::new(path.as_os_str().as_bytes()).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))
}

fn cname(name: &str) -> CString {
    CString::new(name).unwrap_or_default()
}

/// The names of the extended attributes of an item (links not followed).
fn names(p: &CString) -> io::Result<Vec<u8>> {
    let mut buf = vec![0u8; 512];
    loop {
        // SAFETY: valid C string, a buffer of the length given
        let n = unsafe { libc::llistxattr(p.as_ptr(), buf.as_mut_ptr().cast(), buf.len()) };
        if n >= 0 {
            buf.truncate(n as usize);
            return Ok(buf);
        }
        let e = io::Error::last_os_error();
        if e.raw_os_error() != Some(libc::ERANGE) || buf.len() > 1 << 20 {
            return Err(e);
        }
        buf.resize(buf.len() * 4, 0);
    }
}

/// One attribute's value; None when the item has none.
fn get(p: &CString, name: &str) -> io::Result<Option<Vec<u8>>> {
    let n = cname(name);
    let mut buf = vec![0u8; 256];
    loop {
        // SAFETY: valid C strings, a buffer of the length given
        let r = unsafe { libc::lgetxattr(p.as_ptr(), n.as_ptr(), buf.as_mut_ptr().cast(), buf.len()) };
        if r >= 0 {
            buf.truncate(r as usize);
            return Ok(Some(buf));
        }
        let e = io::Error::last_os_error();
        match e.raw_os_error() {
            Some(libc::ENODATA) => return Ok(None),
            Some(libc::ERANGE) if buf.len() < 1 << 20 => buf.resize(buf.len() * 4, 0),
            _ => return Err(e),
        }
    }
}

/// Sets an attribute, or removes it when `value` is empty.
fn set(p: &CString, name: &str, value: &str) -> io::Result<()> {
    let n = cname(name);
    // SAFETY: valid C strings, a value of the length given
    let r = if value.is_empty() {
        unsafe { libc::lremovexattr(p.as_ptr(), n.as_ptr()) }
    } else {
        unsafe { libc::lsetxattr(p.as_ptr(), n.as_ptr(), value.as_ptr().cast(), value.len(), 0) }
    };
    if r == 0 {
        return Ok(());
    }
    let e = io::Error::last_os_error();
    if value.is_empty() && e.raw_os_error() == Some(libc::ENODATA) { Ok(()) } else { Err(e) }
}

/// The marks of an item; None when it has none. A single call for an item without any
/// extended attribute (most of them).
pub fn read(path: &Path) -> io::Result<Option<Marks>> {
    let p = cpath(path)?;
    let list = names(&p)?;
    let has = |n: &str| list.split(|&b| b == 0).any(|x| x == n.as_bytes());
    let (t, r, c) = (has(TAGS), has(RATING), has(COMMENT));
    if !t && !r && !c {
        return Ok(None);
    }
    let text = |name: &str, there: bool| -> io::Result<String> {
        Ok(if there { get(&p, name)?.map(|v| String::from_utf8_lossy(&v).into_owned()).unwrap_or_default() } else { String::new() })
    };
    let m = Marks { tags: parse_tags(&text(TAGS, t)?), rating: parse_rating(&text(RATING, r)?), comment: text(COMMENT, c)?.trim().to_string() };
    Ok(if m.is_empty() { None } else { Some(m) })
}

/// Writes what changed from `old` to `new`.
pub fn write(path: &Path, old: &Marks, new: &Marks) -> io::Result<()> {
    let p = cpath(path)?;
    if old.tags != new.tags {
        let joined = new.tags.iter().map(|t| clean_tag(t)).filter(|t| !t.is_empty()).collect::<Vec<_>>().join(",");
        set(&p, TAGS, &joined)?;
    }
    if old.rating != new.rating {
        set(&p, RATING, &if new.rating == 0 { String::new() } else { new.rating.min(10).to_string() })?;
    }
    if old.comment != new.comment {
        set(&p, COMMENT, new.comment.trim())?;
    }
    Ok(())
}

/// Copies one attribute between two open files; false when `from` has none of that name.
fn copy_one(from: RawFd, to: RawFd, name: &CStr) -> bool {
    let mut value = vec![0u8; 4096];
    let len = loop {
        // SAFETY: a valid C string, a buffer of the length given
        let n = unsafe { libc::fgetxattr(from, name.as_ptr(), value.as_mut_ptr().cast(), value.len()) };
        if n >= 0 {
            break n as usize;
        }
        if io::Error::last_os_error().raw_os_error() != Some(libc::ERANGE) || value.len() > 1 << 20 {
            return false;
        }
        value.resize(value.len() * 4, 0);
    };
    // SAFETY: a valid C string, a value of the length given; a file system that keeps none
    // refuses it, and the copy goes on without
    unsafe { libc::fsetxattr(to, name.as_ptr(), value.as_ptr().cast(), len, 0) };
    true
}

/// Gives a copy the user extended attributes of its original: the marks, and what other
/// programs keep there (Samba, macOS). Never an error: the contents matter more, and not
/// every file system keeps them.
pub fn copy_user(from: &File, to: &File) {
    let (from, to) = (from.as_raw_fd(), to.as_raw_fd());
    let mut list = vec![0u8; 512];
    let len = loop {
        // SAFETY: a buffer of the length given
        let n = unsafe { libc::flistxattr(from, list.as_mut_ptr().cast(), list.len()) };
        if n >= 0 {
            break n as usize;
        }
        if io::Error::last_os_error().raw_os_error() != Some(libc::ERANGE) || list.len() > 1 << 20 {
            return;
        }
        list.resize(list.len() * 4, 0);
    };
    for name in list[..len].split(|&b| b == 0).filter(|n| n.starts_with(b"user.")) {
        if let Ok(name) = CString::new(name) {
            copy_one(from, to, &name);
        }
    }
}

/// Gives a file that takes the place of another its access list: the same one, or none
/// (its folder may have given it one). To do before the mode bits, which are part of it.
pub fn copy_acl(from: &File, to: &File) {
    let name = c"system.posix_acl_access";
    if !copy_one(from.as_raw_fd(), to.as_raw_fd(), name) {
        // SAFETY: a valid C string and descriptor
        unsafe { libc::fremovexattr(to.as_raw_fd(), name.as_ptr()) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tags_are_parsed_like_kde_writes_them() {
        assert_eq!(parse_tags("Red, Family,,red , x"), vec!["Red", "Family", "x"]);
        assert_eq!(parse_rating(" 8\n"), 8);
        assert_eq!(parse_rating("42"), 10);
        assert_eq!(parse_rating("x"), 0);
    }

    #[test]
    fn changes_apply_in_order() {
        let old = Marks { tags: vec!["Red".into(), "Trip".into()], rating: 4, comment: String::new() };
        let c = Change { labels_off: true, add: vec!["Blue".into(), "a,b".into()], rating: Some(0), comment: Some(" hi ".into()), ..Default::default() };
        let m = c.apply(&old);
        assert_eq!(m.tags, vec!["Trip", "Blue", "a b"]);
        assert_eq!(m.rating, 0);
        assert_eq!(m.comment, "hi");
        let c = Change { tags: Some(vec!["x".into(), "X".into()]), remove: vec!["trip".into()], ..Default::default() };
        assert_eq!(c.apply(&old).tags, vec!["x"]);
        assert!(!Change { rating: Some(11), ..Default::default() }.valid());
    }

    #[test]
    fn marks_round_trip_where_the_file_system_keeps_them() {
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("a.txt");
        std::fs::write(&f, b"x").unwrap();
        assert_eq!(read(&f).unwrap(), None);
        let new = Marks { tags: vec!["Red".into(), "Family".into()], rating: 6, comment: "ok".into() };
        match write(&f, &Marks::default(), &new) {
            // a tmpfs without user xattrs (older kernels): nothing more to check
            Err(e) if unsupported(&e) => return,
            r => r.unwrap(),
        }
        assert_eq!(read(&f).unwrap(), Some(new.clone()));
        write(&f, &new, &Marks::default()).unwrap();
        assert_eq!(read(&f).unwrap(), None);
    }

    #[test]
    fn a_copy_gets_the_marks_and_other_user_attributes() {
        let dir = tempfile::tempdir().unwrap();
        let (a, b) = (dir.path().join("a.txt"), dir.path().join("b.txt"));
        std::fs::write(&a, b"x").unwrap();
        std::fs::write(&b, b"x").unwrap();
        let marks = Marks { tags: vec!["Red".into()], rating: 8, comment: "ok".into() };
        match write(&a, &Marks::default(), &marks) {
            Err(e) if unsupported(&e) => return,
            r => r.unwrap(),
        }
        // longer than the first buffer
        let long = "y".repeat(3000);
        set(&cpath(&a).unwrap(), "user.other", &long).unwrap();
        copy_user(&File::open(&a).unwrap(), &File::open(&b).unwrap());
        assert_eq!(read(&b).unwrap(), Some(marks));
        assert_eq!(get(&cpath(&b).unwrap(), "user.other").unwrap(), Some(long.into_bytes()));
    }
}
