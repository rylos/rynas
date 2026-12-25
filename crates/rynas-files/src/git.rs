//! The list's optional Git column: one `git status` for the folder shown, when it is inside
//! a work tree and git is installed; never one per file. Anything else (no git, no work tree,
//! a repository whose configuration would run programs, too slow) answers nothing.
//!
//! The repository is the user's own data, so git runs disarmed: no system or global
//! configuration, no hooks, no file system monitor, submodules left alone, and a repository
//! whose own configuration includes other files or names filter drivers (programs git would
//! run on the files) is skipped. Its `.git` must be a folder inside the same share.

use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const GIT: &str = "/usr/bin/git";
/// A status that takes longer is dropped: the column stays empty.
const GIT_WAIT: Duration = Duration::from_secs(5);
/// The most of git's answer read.
const MAX_OUTPUT: u64 = 8 * 1024 * 1024;
/// A repository configuration bigger than this is not read, and the repository skipped.
const MAX_CONFIG: u64 = 256 * 1024;

/// A file's state, the least telling first: a folder shows the most telling of its items.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub enum State {
    Ignored,
    Untracked,
    Renamed,
    Added,
    Modified,
    Conflict,
}

impl State {
    /// The letter the column shows, as `git status --short` does.
    pub fn letter(self) -> &'static str {
        match self {
            State::Ignored => "I",
            State::Untracked => "?",
            State::Renamed => "R",
            State::Added => "A",
            State::Modified => "M",
            State::Conflict => "U",
        }
    }

    fn of(xy: &[u8]) -> Option<State> {
        let (x, y) = (xy[0], xy[1]);
        Some(match (x, y) {
            (b'!', b'!') => State::Ignored,
            (b'?', b'?') => State::Untracked,
            (b'U', _) | (_, b'U') | (b'A', b'A') | (b'D', b'D') => State::Conflict,
            (b'A', _) => State::Added,
            (b'R' | b'C', _) => State::Renamed,
            (b'M' | b'T' | b'D', _) | (_, b'M' | b'T' | b'D') => State::Modified,
            _ => return None,
        })
    }
}

/// The work tree's top for `dir`: the nearest folder at or above it, not above `root` (the
/// share), holding a `.git` folder.
fn top<'a>(dir: &'a Path, root: &Path) -> Option<&'a Path> {
    dir.ancestors().take_while(|a| a.starts_with(root)).find(|a| std::fs::symlink_metadata(a.join(".git")).is_ok_and(|m| m.is_dir()))
}

/// Whether a repository's own configuration is safe to let git read: nothing included from
/// elsewhere, no filter drivers.
fn config_safe(git_dir: &Path) -> bool {
    // a `commondir` file sends git to another folder's configuration, not the one read here
    if std::fs::symlink_metadata(git_dir.join("commondir")).is_ok() {
        return false;
    }
    let Ok(file) = crate::confine::open(&git_dir.join("config")) else { return true };
    let mut text = Vec::new();
    if file.take(MAX_CONFIG + 1).read_to_end(&mut text).is_err() || text.len() as u64 > MAX_CONFIG {
        return false;
    }
    let lower = String::from_utf8_lossy(&text).to_lowercase();
    !["[include", "[filter", "fsmonitor", "worktree", "hookspath", "sshcommand"].iter().any(|k| lower.contains(k))
}

/// The states of the items of `dir` (names of its direct children → letter), a folder with
/// the most telling state inside it; None when there is nothing to tell.
pub fn status(dir: &Path, root: &Path) -> Option<HashMap<String, &'static str>> {
    if !Path::new(GIT).exists() {
        return None;
    }
    let top = top(dir, root)?;
    let git_dir = top.join(".git");
    if !config_safe(&git_dir) {
        return None;
    }
    let mut child = Command::new(GIT)
        .arg("--git-dir")
        .arg(&git_dir)
        .arg("--work-tree")
        .arg(top)
        .args(["-c", "core.fsmonitor=false", "-c", "core.hooksPath=/dev/null", "-c", "core.untrackedCache=false", "-c", "safe.directory=*"])
        .args(["status", "--porcelain=v1", "-z", "--ignored", "--untracked-files=normal", "--ignore-submodules=all", "--no-renames", "--", "."])
        .current_dir(dir)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", "/nonexistent")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        // a status in the background takes no lock on the index
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_TERMINAL_PROMPT", "0")
        // objects missing in a partial clone are not fetched: its remote may name a program to
        // run (`ext::`, `uploadpack`); an older git without the first refuses every transport
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_ALLOW_PROTOCOL", "none")
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut so = child.stdout.take()?;
    let reader = std::thread::spawn(move || {
        let mut s = Vec::new();
        let _ = so.by_ref().take(MAX_OUTPUT).read_to_end(&mut s);
        s
    });
    let start = Instant::now();
    let ok = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st.success(),
            Ok(None) if start.elapsed() < GIT_WAIT => std::thread::sleep(Duration::from_millis(15)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    };
    let out = reader.join().ok()?;
    ok.then(|| parse(&out, top, dir))
}

/// `git status --porcelain=v1 -z --ignored` (paths relative to the work tree's `top`): the
/// state of each direct child of `dir`, by name.
pub fn parse(out: &[u8], top: &Path, dir: &Path) -> HashMap<String, &'static str> {
    let mut states: HashMap<String, State> = HashMap::new();
    let mut recs = out.split(|&b| b == 0);
    while let Some(r) = recs.next() {
        if r.len() < 4 {
            continue;
        }
        // a rename is followed by the name it had
        if matches!(r[0], b'R' | b'C') {
            recs.next();
        }
        let Some(state) = State::of(&r[..2]) else { continue };
        let rel = String::from_utf8_lossy(&r[3..]);
        let path: PathBuf = top.join(rel.trim_end_matches('/'));
        let Ok(inside) = path.strip_prefix(dir) else { continue };
        let Some(first) = inside.components().next() else { continue };
        let deeper = inside.components().nth(1).is_some();
        // what is ignored deeper inside a folder says nothing about the folder
        if deeper && state == State::Ignored {
            continue;
        }
        let name = first.as_os_str().to_string_lossy().into_owned();
        let s = states.entry(name).or_insert(state);
        *s = (*s).max(state);
    }
    states.into_iter().map(|(k, v)| (k, v.letter())).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn porcelain_is_read() {
        let out = b" M src/main.rs\0A  src/new.rs\0?? notes.txt\0!! target/\0?? src/tmp/\0!! src/x.log\0UU doc/c.md\0";
        let st = parse(out, Path::new("/r"), Path::new("/r"));
        assert_eq!(st.get("src"), Some(&"M"));
        assert_eq!(st.get("notes.txt"), Some(&"?"));
        assert_eq!(st.get("target"), Some(&"I"));
        assert_eq!(st.get("doc"), Some(&"U"));
        assert_eq!(st.get("README.md"), None);
        // a subfolder shown: its own items only
        let sub = parse(out, Path::new("/r"), Path::new("/r/src"));
        assert_eq!(sub.get("main.rs"), Some(&"M"));
        assert_eq!(sub.get("new.rs"), Some(&"A"));
        assert_eq!(sub.get("tmp"), Some(&"?"));
        assert_eq!(sub.get("x.log"), Some(&"I"));
        assert_eq!(sub.len(), 4);
    }

    #[test]
    fn a_dangerous_config_is_skipped() {
        let dir = tempfile::tempdir().unwrap();
        assert!(config_safe(dir.path()));
        std::fs::write(dir.path().join("config"), "[core]\n\tbare = false\n").unwrap();
        assert!(config_safe(dir.path()));
        std::fs::write(dir.path().join("config"), "[filter \"x\"]\n\tclean = touch /tmp/owned\n").unwrap();
        assert!(!config_safe(dir.path()));
        std::fs::write(dir.path().join("config"), "[includeIf \"gitdir:/\"]\n\tpath = /etc/x\n").unwrap();
        assert!(!config_safe(dir.path()));
        // a harmless configuration here, git's own elsewhere
        std::fs::write(dir.path().join("config"), "[core]\n\tbare = false\n").unwrap();
        std::fs::write(dir.path().join("commondir"), "../elsewhere\n").unwrap();
        assert!(!config_safe(dir.path()));
    }
}
