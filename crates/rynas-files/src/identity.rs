//! Users as the kernel knows them, and becoming one.
//!
//! rynasd (root) starts every worker through [`become_raw`] between fork and exec: the
//! supplementary groups, the gid and the uid of the logged-in user, `PR_SET_NO_NEW_PRIVS`,
//! and no capability left — except for administrators, who read every folder and, where
//! Landlock fences it to the shares and removable drives, write over the mode bits and ACLs
//! too (see [`crate::caps`]). The kernel then applies the user's permissions and POSIX ACLs
//! to everything any other user's worker does, as it does for SMB.

use std::fs;
use std::io;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct User {
    pub name: String,
    pub uid: u32,
    pub gid: u32,
    pub groups: Vec<u32>,
    pub home: PathBuf,
}

/// Looks `name` up in /etc/passwd and /etc/group (local accounts: rynas's users are real
/// Linux users). The passwd spelling wins.
pub fn lookup(name: &str) -> io::Result<User> {
    let passwd = fs::read_to_string("/etc/passwd")?;
    let groups = fs::read_to_string("/etc/group").unwrap_or_default();
    parse(&passwd, &groups, name).ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, format!("unknown user {name}")))
}

/// The user running this process (development: a rynasd that is not root runs the worker
/// as itself).
pub fn current() -> io::Result<User> {
    // SAFETY: plain getters
    let uid = unsafe { libc::getuid() };
    let passwd = fs::read_to_string("/etc/passwd")?;
    let name = passwd
        .lines()
        .map(|l| l.split(':').collect::<Vec<_>>())
        .find(|f| f.len() >= 7 && f[2].parse() == Ok(uid))
        .map(|f| f[0].to_string())
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, format!("uid {uid} has no passwd entry")))?;
    lookup(&name)
}

fn parse(passwd: &str, groups: &str, name: &str) -> Option<User> {
    let fields: Vec<&str> = passwd.lines().map(|line| line.split(':').collect::<Vec<_>>()).find(|f| f.len() >= 7 && f[0] == name)?;
    let (uid, gid) = (fields[2].parse().ok()?, fields[3].parse().ok()?);
    let mut list = vec![gid];
    for line in groups.lines() {
        let g: Vec<&str> = line.split(':').collect();
        if g.len() >= 4
            && g[3].split(',').any(|m| m == fields[0])
            && let Ok(id) = g[2].parse()
            && !list.contains(&id)
        {
            list.push(id);
        }
    }
    Some(User { name: fields[0].to_string(), uid, gid, groups: list, home: PathBuf::from(fields[5]) })
}

/// The names behind uids and gids, read in `file` (/etc/passwd, /etc/group).
pub fn names(file: &str, id: u32) -> Option<String> {
    let text = fs::read_to_string(file).ok()?;
    names_in(&text, id)
}

/// The name of `id` (the third field) in the text of a passwd or group file.
fn names_in(text: &str, id: u32) -> Option<String> {
    text.lines().find_map(|line| {
        let f: Vec<&str> = line.split(':').collect();
        (f.len() > 2 && f[2].parse() == Ok(id)).then(|| f[0].to_string())
    })
}

/// The buffer of the `get*_r` calls grows up to this much for a long entry (a group of many members).
const NSS_BUF_MAX: usize = 1 << 20;

/// The name of user `uid`: asked to the name service (local, LDAP and domain users alike),
/// else read in /etc/passwd. `None` for a uid nobody has.
pub fn user_name(uid: u32) -> Option<String> {
    nss_user(uid).or_else(|| names("/etc/passwd", uid))
}

/// The name of group `gid`: from the name service, else from /etc/group.
pub fn group_name(gid: u32) -> Option<String> {
    nss_group(gid).or_else(|| names("/etc/group", gid))
}

/// What `id <uid>` says, for an id the name service and the files did not name: the user's
/// name and the names of its groups (primary and supplementary), by id. Its output is
/// `uid=N(name) gid=N(name) groups=N(name),N(name)…`; a domain's names hold spaces, commas
/// and backslashes (`DOMAIN\Domain Users`), so it is read by its `N(…)` pairs, never split
/// at the commas.
pub fn id_command(uid: u32) -> Option<(String, Vec<Named>)> {
    let out = std::process::Command::new("/usr/bin/id")
        .arg(uid.to_string())
        .env("LC_ALL", "C")
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let (user, groups) = parse_id(&String::from_utf8_lossy(&out.stdout))?;
    (user.0 == uid).then_some((user.1, groups))
}

/// An id and its name.
type Named = (u32, String);

/// The `N(name)` pairs of `id`'s output: the user's, then its groups' (see [`id_command`]).
fn parse_id(text: &str) -> Option<(Named, Vec<Named>)> {
    let text = text.trim_end();
    let mut pairs = Vec::new();
    let mut rest = text.strip_prefix("uid=")?;
    loop {
        let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
        let id: u32 = rest[..digits].parse().ok()?;
        rest = rest[digits..].strip_prefix('(')?;
        // the name ends at a ")" that ends the text, starts the next field or the next pair
        let end = rest.match_indices(')').map(|(i, _)| i).find(|&i| {
            let after = &rest[i + 1..];
            after.is_empty() || after.starts_with(" gid=") || after.starts_with(" groups=") || after.starts_with(" context=") || after.strip_prefix(',').is_some_and(|a| a.bytes().take_while(u8::is_ascii_digit).count() > 0 && a.trim_start_matches(|c: char| c.is_ascii_digit()).starts_with('('))
        })?;
        pairs.push((id, rest[..end].to_string()));
        rest = &rest[end + 1..];
        rest = match rest {
            "" => break,
            _ if rest.starts_with(" context=") => break,
            _ => rest.strip_prefix(" gid=").or_else(|| rest.strip_prefix(" groups=")).or_else(|| rest.strip_prefix(','))?,
        };
    }
    let mut pairs = pairs.into_iter();
    let user = pairs.next()?;
    Some((user, pairs.collect()))
}

fn nss_user(uid: u32) -> Option<String> {
    let mut buf = vec![0 as libc::c_char; 4 << 10];
    loop {
        // SAFETY: a plain C struct, all zeroes is a valid value
        let mut pwd: libc::passwd = unsafe { std::mem::zeroed() };
        let mut out: *mut libc::passwd = std::ptr::null_mut();
        // SAFETY: getpwuid_r writes into the struct and the buffer we own, of the length given
        let rc = unsafe { libc::getpwuid_r(uid, &mut pwd, buf.as_mut_ptr(), buf.len(), &mut out) };
        if rc == libc::ERANGE && buf.len() < NSS_BUF_MAX {
            buf.resize(buf.len() * 4, 0);
            continue;
        }
        if rc != 0 || out.is_null() || pwd.pw_name.is_null() {
            return None;
        }
        // SAFETY: a NUL-terminated string inside `buf`, set by getpwuid_r
        return Some(unsafe { std::ffi::CStr::from_ptr(pwd.pw_name) }.to_string_lossy().into_owned());
    }
}

fn nss_group(gid: u32) -> Option<String> {
    let mut buf = vec![0 as libc::c_char; 4 << 10];
    loop {
        // SAFETY: a plain C struct, all zeroes is a valid value
        let mut grp: libc::group = unsafe { std::mem::zeroed() };
        let mut out: *mut libc::group = std::ptr::null_mut();
        // SAFETY: getgrgid_r writes into the struct and the buffer we own, of the length given
        let rc = unsafe { libc::getgrgid_r(gid, &mut grp, buf.as_mut_ptr(), buf.len(), &mut out) };
        if rc == libc::ERANGE && buf.len() < NSS_BUF_MAX {
            buf.resize(buf.len() * 4, 0);
            continue;
        }
        if rc != 0 || out.is_null() || grp.gr_name.is_null() {
            return None;
        }
        // SAFETY: a NUL-terminated string inside `buf`, set by getgrgid_r
        return Some(unsafe { std::ffi::CStr::from_ptr(grp.gr_name) }.to_string_lossy().into_owned());
    }
}

/// Becomes `uid`/`gid`/`groups` for good: from root (rynasd, between fork and exec) or
/// from a process that holds `CAP_SETUID`/`CAP_SETGID`. With [`crate::caps::Powers::Read`]
/// the process keeps `CAP_DAC_READ_SEARCH` (and passes it on to the programs it runs: 7z,
/// ffmpeg), with `Admin` also `CAP_DAC_OVERRIDE` and `CAP_FOWNER`, with `AppData` also
/// `CAP_CHOWN` (those never passed on), with `None` nothing at all. Never root. Safe between fork and exec: only raw system calls, no
/// allocation.
pub fn become_raw(uid: u32, gid: u32, groups: &[u32], powers: crate::caps::Powers) -> io::Result<()> {
    // never root: the capabilities would come back with uid 0, and nobody signs in to the
    // file manager as root (refused before any system call)
    if uid == 0 {
        return Err(io::Error::from_raw_os_error(libc::EPERM));
    }
    let keeps = powers != crate::caps::Powers::None;
    crate::caps::limit_bounding(powers);
    // SAFETY: system calls with valid arguments
    unsafe {
        // keep the permitted set across setresuid, only for what caps::keep keeps
        if keeps && libc::prctl(libc::PR_SET_KEEPCAPS, 1, 0, 0, 0) < 0 {
            return Err(io::Error::last_os_error());
        }
        if libc::setgroups(groups.len(), groups.as_ptr()) < 0
            || libc::setresgid(gid, gid, gid) < 0
            || libc::setresuid(uid, uid, uid) < 0
        {
            return Err(io::Error::last_os_error());
        }
        if libc::prctl(libc::PR_SET_KEEPCAPS, 0, 0, 0, 0) < 0 || libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) < 0 {
            return Err(io::Error::last_os_error());
        }
    }
    if keeps {
        crate::caps::keep(powers)?;
    } else {
        crate::caps::clear()?;
    }
    // SAFETY: plain getters
    if unsafe { libc::getuid() != uid || libc::geteuid() != uid || libc::getegid() != gid } {
        return Err(io::Error::other("identity change did not take"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_users_and_groups() {
        let passwd = "root:x:0:0::/root:/bin/sh\nalice:x:1026:100:Alice R:/home/alice:/usr/sbin/nologin\n";
        let groups = "users:x:100:\nrynas-admin:x:990:admin,alice\nhttp:x:1023:\n";
        let user = parse(passwd, groups, "alice").unwrap();
        assert_eq!(user.name, "alice");
        assert_eq!((user.uid, user.gid), (1026, 100));
        assert_eq!(user.groups, vec![100, 990]);
        assert_eq!(user.home, PathBuf::from("/home/alice"));
        assert!(parse(passwd, groups, "nobody").is_none());
        // Linux user names are case-sensitive
        assert!(parse(passwd, groups, "Alice").is_none());
    }

    #[test]
    fn names_of_ids() {
        let passwd = "root:x:0:0::/root:/bin/sh\nalice:x:1026:100:Alice R:/home/alice:/usr/sbin/nologin\nbroken\n";
        assert_eq!(names_in(passwd, 1026).as_deref(), Some("alice"));
        assert_eq!(names_in(passwd, 0).as_deref(), Some("root"));
        assert_eq!(names_in(passwd, 4242), None);
        let groups = "users:x:100:\nrynas-admin:x:990:admin,alice\n";
        assert_eq!(names_in(groups, 990).as_deref(), Some("rynas-admin"));
    }

    #[test]
    fn reads_the_id_command() {
        let (user, groups) = parse_id("uid=1026(alice) gid=100(users) groups=100(users),990(rynas-admin)\n").unwrap();
        assert_eq!(user, (1026, "alice".to_string()));
        assert_eq!(groups, vec![(100, "users".to_string()), (100, "users".to_string()), (990, "rynas-admin".to_string())]);
        // a domain's names: backslashes, spaces, commas and brackets inside
        let text = r"uid=1500001(EXAMPLE\maria rossi) gid=1500513(EXAMPLE\Domain Users) groups=1500513(EXAMPLE\Domain Users),1500600(EXAMPLE\sales, north (old)),1500601(EXAMPLE\it)";
        let (user, groups) = parse_id(text).unwrap();
        assert_eq!(user, (1500001, r"EXAMPLE\maria rossi".to_string()));
        assert_eq!(groups[0], (1500513, r"EXAMPLE\Domain Users".to_string()));
        assert_eq!(groups[2], (1500600, r"EXAMPLE\sales, north (old)".to_string()));
        assert_eq!(groups[3], (1500601, r"EXAMPLE\it".to_string()));
        // no supplementary groups, an SELinux context after them
        let (user, groups) = parse_id("uid=5(sync) gid=65534(nogroup) context=unconfined_u:unconfined_r").unwrap();
        assert_eq!((user, groups), ((5, "sync".to_string()), vec![(65534, "nogroup".to_string())]));
        // what is not id's output
        assert!(parse_id("id: '4242': no such user").is_none());
        assert!(parse_id("uid=12 gid=3").is_none());
        assert!(parse_id("").is_none());
    }

    #[test]
    fn names_from_the_system() {
        // root (uid and gid 0) is on every system, by NSS or by the files
        assert_eq!(user_name(0).as_deref(), Some("root"));
        assert!(group_name(0).is_some_and(|g| !g.is_empty()));
        // the user running the tests has a name too
        // SAFETY: plain getters
        let (uid, gid) = unsafe { (libc::getuid(), libc::getgid()) };
        assert!(user_name(uid).is_some() || names("/etc/passwd", uid).is_none());
        assert!(group_name(gid).is_some() || names("/etc/group", gid).is_none());
        // `id` names root and its group too; an id nobody has, it does not
        if std::path::Path::new("/usr/bin/id").exists() {
            let (name, groups) = id_command(0).unwrap();
            assert_eq!(name, "root");
            assert!(groups.iter().any(|(gid, _)| *gid == 0));
            assert!(id_command(3_999_999_999).is_none());
        }
        // an id nobody has
        assert_eq!(user_name(3_999_999_999), None);
        assert_eq!(group_name(3_999_999_999), None);
    }

    #[test]
    fn never_becomes_root() {
        // refused before any system call, so safe to try in a test
        let e = become_raw(0, 0, &[0], crate::caps::Powers::Read).unwrap_err();
        assert_eq!(e.raw_os_error(), Some(libc::EPERM));
        let e = become_raw(0, 0, &[0], crate::caps::Powers::Admin).unwrap_err();
        assert_eq!(e.raw_os_error(), Some(libc::EPERM));
        let e = become_raw(0, 0, &[0], crate::caps::Powers::AppData).unwrap_err();
        assert_eq!(e.raw_os_error(), Some(libc::EPERM));
        let e = become_raw(0, 100, &[100], crate::caps::Powers::None).unwrap_err();
        assert_eq!(e.raw_os_error(), Some(libc::EPERM));
    }
}
