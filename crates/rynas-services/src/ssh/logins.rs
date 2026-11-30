//! Logins and failed attempts of the last day, read from the journal on request
//! (`journalctl -o short-unix` of sshd's identifiers: `sshd`, and `sshd-session`/`sshd-auth`
//! since OpenSSH 9.8/10).

use std::collections::BTreeMap;

use rynas_api_types::ssh::{SshLoginEvent, SshLoginKind, SshLogins};

/// Events kept for the page (the counts cover what was read: [`MAX_LINES`]).
pub const MAX_EVENTS: usize = 100;

/// Newest journal lines read at most; a day with more (a brute-force run) is counted from the
/// oldest line read, and the answer says so (`SshLogins::since_ms`).
pub const MAX_LINES: usize = 20000;

/// How long a summary is answered again while the journal has had no new entry: the day it
/// covers slides on.
pub const KEEP: std::time::Duration = std::time::Duration::from_secs(300);

/// One journal file as [`journal_stamp`] sees it: inode, size, modification time (s, ns).
pub type JournalFile = (u64, u64, i64, i64);

/// What changes when journald writes an entry (the summary can only change then): the system
/// journal it writes, persistent and volatile (journald touches it after each write, so that
/// readers following it wake up; a rotation makes a new file). `None` when neither is there:
/// nothing is kept, the journal is read each time.
pub fn journal_stamp(root: &std::path::Path) -> Option<Vec<JournalFile>> {
    use std::os::unix::fs::MetadataExt;
    let id = std::fs::read_to_string(root.join("etc/machine-id")).ok()?;
    let id = id.trim();
    if id.is_empty() || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let files: Vec<JournalFile> = ["var/log/journal", "run/log/journal"]
        .iter()
        .filter_map(|d| std::fs::metadata(root.join(d).join(id).join("system.journal")).ok())
        .map(|m| (m.ino(), m.size(), m.mtime(), m.mtime_nsec()))
        .collect();
    (!files.is_empty()).then_some(files)
}

/// The command (argv).
pub fn argv() -> Vec<&'static str> {
    vec![
        "journalctl", "--since=-24h", "--lines=20000", "--output=short-unix", "--no-pager",
        "--quiet", "--identifier=sshd", "--identifier=sshd-session", "--identifier=sshd-auth",
    ]
}

/// `user` and `address` of "... for USER from ADDR port N ...". Anchored at the end: the
/// user name is the client's to choose ("Invalid user x from 1.2.3.4 port 1 from 9.9.9.9"),
/// so the address is the word before the last " port ", and " from " the last one before it.
fn who(rest: &str) -> Option<(String, String)> {
    let (head, port) = rest.rsplit_once(" port ")?;
    port.split_whitespace().next()?.parse::<u16>().ok()?;
    let (user, addr) = head.rsplit_once(" from ")?;
    if addr.is_empty() || addr.contains(char::is_whitespace) {
        return None;
    }
    Some((user.trim().to_string(), addr.to_string()))
}

/// One journal line.
pub fn parse_line(line: &str) -> Option<SshLoginEvent> {
    let (ts, rest) = line.split_once(' ')?;
    let secs: f64 = ts.parse().ok()?;
    let msg = rest.split_once("]: ").map(|(_, m)| m)?;
    let at_ms = (secs * 1000.0) as u64;
    let ev = |kind, method: &str, user: String, address: String| SshLoginEvent {
        at_ms,
        kind,
        user,
        address,
        method: method.to_string(),
    };
    if let Some(r) = msg.strip_prefix("Accepted ") {
        let (method, r) = r.split_once(" for ")?;
        let (u, a) = who(r)?;
        return Some(ev(SshLoginKind::Accepted, method, u, a));
    }
    if let Some(r) = msg.strip_prefix("Failed ") {
        let (method, r) = r.split_once(" for ")?;
        // counted once by its "Invalid user" line
        if r.starts_with("invalid user ") {
            return None;
        }
        let (u, a) = who(r)?;
        return Some(ev(SshLoginKind::Failed, method, u, a));
    }
    if let Some(r) = msg.strip_prefix("Invalid user ") {
        let (u, a) = who(r)?;
        return Some(ev(SshLoginKind::InvalidUser, "", u, a));
    }
    None
}

pub fn summarize(out: &str) -> SshLogins {
    let mut events: Vec<SshLoginEvent> = out.lines().filter_map(parse_line).collect();
    let mut s = SshLogins::default();
    // `--lines` keeps the newest lines: when they were all used, the oldest one read is where
    // the counts start, not 24 hours ago
    if out.lines().count() >= MAX_LINES {
        s.since_ms = out.lines().find_map(|l| l.split_once(' ')?.0.parse::<f64>().ok()).map(|secs| (secs * 1000.0) as u64);
    }
    let mut by_addr: BTreeMap<String, u32> = BTreeMap::new();
    for e in &events {
        match e.kind {
            SshLoginKind::Accepted => s.accepted += 1,
            SshLoginKind::Failed | SshLoginKind::InvalidUser => {
                s.failed += 1;
                *by_addr.entry(e.address.clone()).or_default() += 1;
            }
        }
    }
    let mut top: Vec<(String, u32)> = by_addr.into_iter().collect();
    top.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    top.truncate(5);
    s.top_failed = top;
    events.sort_by_key(|e| std::cmp::Reverse(e.at_ms));
    events.truncate(MAX_EVENTS);
    s.events = events;
    s
}
