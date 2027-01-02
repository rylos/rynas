//! What the daemon, the worker and the CGI say to each other: JSON, one
//! message per line.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Op {
    Copy,
    Move,
    Delete,
    /// into a zip archive
    Compress,
    /// an archive into a folder
    Extract,
    /// after a restart: the temporary files of an interrupted job go
    Cleanup,
    /// folder synchronization: `members`, paths below the one source, copied into `dest`
    /// at the same paths (folders made as needed), replacing what is there
    Sync,
    /// permissions, owner and group ([`crate::perms`])
    Perms,
}

/// What to do when the destination already has an item of that name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum Policy {
    #[default]
    Ask,
    Overwrite,
    Skip,
    /// keep both: the new one gets " (1)", " (2)"...
    Rename,
    /// overwrite only when the source is newer
    Newer,
}

/// A job as the worker receives it, real paths only.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Spec {
    pub op: Op,
    pub sources: Vec<PathBuf>,
    #[serde(default)]
    pub dest: Option<PathBuf>,
    #[serde(default)]
    pub conflict: Policy,
    #[serde(default)]
    pub verify: bool,
    /// bytes per second, 0 for no limit
    #[serde(default)]
    pub limit: u64,
    /// delete: the shares whose recycle bin takes the items. When it is not
    /// empty the bin was asked for, and an item none of them takes is an
    /// error, never a deletion for good
    #[serde(default)]
    pub recycle: Vec<RecycleRoot>,
    /// compress: the archive's file name
    #[serde(default)]
    pub name: Option<String>,
    /// compress: store, fast or normal (zip); fast, normal or best (tar.zst)
    #[serde(default)]
    pub level: Option<String>,
    /// compress: "zip" (the default) or "tar.zst"
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub format: Option<String>,
    /// extract: into a new folder named after the archive
    #[serde(default)]
    pub into_folder: bool,
    /// extract: the archive's password
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub password: Option<String>,
    /// extract: only these items (paths inside the archive), each into dest; sync: the
    /// paths below the source to copy (plain components only)
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub members: Vec<String>,
    /// where each goes, when not under its own name. sync: the path below `dest` of each of
    /// `members` (names the destination does not take); copy, move: the name in `dest` of each
    /// of `sources` (an undo gives back the name an item had)
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub into: Vec<String>,
    /// the remote connections the paths name (`/:<id>/…`), secrets included
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub remotes: Vec<crate::conns::Conn>,
    /// the shared folders the local paths lie in: the worker resolves each path inside its
    /// own share, links included, and refuses one that leads out (`crate::confine`). A local
    /// path no root holds is refused
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub roots: Vec<PathBuf>,
    /// the apps' folders an administrator's job writes in (`@apps`): rynasd starts its worker
    /// with the powers to change them and a Landlock ruleset that allows writes below these
    /// folders only (`manager::worker_command`); empty for every other job
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub app_roots: Vec<PathBuf>,
    /// the shares' and removable drives' folders (never the apps') a job writes in: the
    /// destination's, and the sources' for a deletion or a move. An administrator's worker
    /// writes there over the mode bits and ACLs, under a Landlock ruleset that allows writes
    /// below these folders only (`manager::worker_command`). Empty for a job of the journal
    /// written before it: that worker reads only, as it did
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub write_roots: Vec<PathBuf>,
    /// folders whose copies stay as private as their originals (a PC's backup: keys, the
    /// system's secrets): a file or folder copied out of them never gets more mode bits than
    /// its source had, whatever the umask or the destination's default ACL would give
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub private_roots: Vec<PathBuf>,
    /// the PCs' backup folders the job never writes in, whatever path leads there
    /// (`crate::confine::set_guard`): set by the manager each time an administrator's job
    /// starts (`Hooks::pc_roots`, so a retried or journaled job never runs with an old list);
    /// `None` for anyone else
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pc_roots: Option<Vec<crate::confine::PcRoot>>,
    /// what the interface saw of each item before asking, re-checked by the worker right
    /// before it acts: a deletion's sources (real paths), a synchronization's members
    /// (relative paths, the source side). An item that changed since is left alone and
    /// reported
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub expect: Vec<Expected>,
    /// sync: the destination side of each member as the comparison saw it (`seen: None`:
    /// absent then); a member whose destination changed since is left alone
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub expect_dest: Vec<Expected>,
    /// delete (the duplicate finder): the groups of copies alike, every member with what
    /// was seen (real paths). The worker never removes the last copy of a group still as
    /// seen, whatever the sources say
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub keep: Vec<Vec<Expected>>,
    /// a clean-up: the operation of the job it cleans after (a synchronization's members
    /// tell where it wrote; nothing else uses them)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cleanup_of: Option<Op>,
    /// copy, move: only these items of `sources`, the ones that failed the time before, each
    /// to its own place below `dest`
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub retry: Vec<RetryItem>,
    /// permissions: what to change
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub perms: Option<crate::perms::Change>,
    /// permissions: each item to give back what it was, in the order they were changed. Only
    /// from rynasd's own record of the job undone ([`Spec::back_of`]), never from a request
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub back: Vec<crate::perms::Was>,
    /// permissions: the job this one undoes
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub back_of: Option<u64>,
}

/// An item that failed, and where it was going. Relative paths: another try resolves them
/// inside the shares again.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RetryItem {
    /// the source it is, or is under: its place in [`Spec::sources`]
    pub top: u32,
    /// its path below that source; empty for the source itself
    #[serde(default)]
    pub rel: PathBuf,
    /// its path below the destination; empty for a deletion
    #[serde(default)]
    pub target: PathBuf,
    /// of a move: it was copied, only its original could not be removed
    #[serde(default)]
    pub copied: bool,
}

/// What one file of a job has come to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FileState {
    Waiting,
    /// taken out by the user, its turn not come yet
    Out,
    Running,
    Done,
    Skipped,
    /// skipped without asking: the name was there already
    Exists,
    Failed,
}

/// An item as the interface saw it: its path and its kind, size and date (`None`: not
/// there).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Expected {
    pub path: PathBuf,
    #[serde(default)]
    pub seen: Option<Seen>,
}

/// What a file or folder was: a folder's size and date are not compared.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Seen {
    #[serde(default)]
    pub size: u64,
    #[serde(default)]
    pub mtime: i64,
    #[serde(default)]
    pub dir: bool,
}

impl Seen {
    /// What `meta` (not followed) is, as the interface sees it.
    pub fn of(meta: &std::fs::Metadata) -> Seen {
        use std::os::unix::fs::MetadataExt;
        Seen { size: meta.len(), mtime: meta.mtime(), dir: meta.is_dir() }
    }

    /// Whether the item at `path` (a last link not followed) is still what was seen.
    pub fn still(expected: Option<&Seen>, path: &std::path::Path) -> bool {
        match (expected, std::fs::symlink_metadata(path)) {
            (None, Err(e)) => e.kind() == std::io::ErrorKind::NotFound,
            (None, Ok(_)) | (Some(_), Err(_)) => false,
            (Some(seen), Ok(meta)) => {
                let now = Seen::of(&meta);
                if seen.dir || now.dir { seen.dir == now.dir } else { now == *seen }
            }
        }
    }
}

impl Spec {
    /// The spec as the journal keeps it on disk: no archive password and no
    /// secrets of the connections, which come back from the connection
    /// store (`remote::with_secrets`) when the job is run again.
    pub fn without_secrets(&self) -> Spec {
        let mut spec = self.clone();
        spec.password = None;
        for c in &mut spec.remotes {
            c.password.clear();
            c.ssh_key.clear();
        }
        spec
    }
}

/// The message of a job that failed for want of the archive's password.
pub const NEED_PASSWORD: &str = "need_password";

/// A share with its recycle bin on: its name and its folder; deleted items go to
/// `<folder>/#recycle/<path inside the share>`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RecycleRoot {
    pub name: String,
    pub path: PathBuf,
}

/// A source that is at the destination under another name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Landed {
    /// its own name
    pub src: String,
    pub to: String,
    /// nothing had that name there before
    pub fresh: bool,
}

/// Worker to daemon.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "lowercase")]
pub enum Event {
    Progress(Progress),
    Conflict(ConflictInfo),
    /// The files found (display path, size), in the order they are done, and what those told
    /// before (by their place in the list) have come to; `more`: files past the end of it.
    Files {
        #[serde(default)]
        add: Vec<(String, u64)>,
        #[serde(default)]
        set: Vec<(u32, FileState)>,
        #[serde(default)]
        more: u64,
        /// the names files got, when the destination did not take their own
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        named: Vec<(u32, String)>,
    },
    /// A source that got another name, for the undo.
    Landed(Landed),
    /// Items whose permissions changed, as they were before; `over`: too many to remember, the
    /// job cannot be undone.
    Was {
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        items: Vec<crate::perms::Was>,
        #[serde(default)]
        over: bool,
    },
    /// An item that failed, to try it again: one for every [`Event::Error`] that has one.
    Failed { item: RetryItem },
    /// `code`: an `error_codes` constant for the interface to translate; `msg` the English
    /// detail.
    Error {
        path: String,
        msg: String,
        #[serde(default)]
        code: String,
    },
    /// `code`: empty when the job went well, else why it stopped (`password_required`…);
    /// `path`: the item that code is about, apart from the English `msg`, so the interface
    /// words it in its own language (the folder of `into_itself`, the destination folder of
    /// `permission_denied`); empty otherwise.
    Done {
        status: Status,
        msg: String,
        #[serde(default)]
        code: String,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        path: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    Ok,
    Cancelled,
    Failed,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Progress {
    /// scan, copy, verify, flush (a removable drive writes down what it was given), delete, cleanup
    pub phase: String,
    pub paused: bool,
    pub bytes_total: u64,
    pub bytes_done: u64,
    pub files_total: u64,
    pub files_done: u64,
    pub dirs: u64,
    pub skipped: u64,
    pub errors: u64,
    /// the item in flight, relative to the source folder
    pub current: String,
    pub current_size: u64,
    pub current_done: u64,
    /// clone (reflink), copy, rename, recycle, delete
    pub method: String,
    /// files moved by renaming or cloned: done without moving data
    pub instant: u64,
    pub scanning: bool,
    /// bytes read back by the verification
    pub verify_bytes: u64,
    /// with verification on: bytes counted in `bytes_done` that no verification will read
    /// (skipped, renamed, or of a file that failed), so the verify share can reach its end
    #[serde(default)]
    pub verify_skip: u64,
    /// bytes counted in `bytes_done` without moving any data (skipped, cloned with a
    /// reflink, moved by a rename, the rest of a failed file): the speed leaves them out
    #[serde(default)]
    pub bytes_free: u64,
    /// it writes on a removable drive: over only once that has everything (phase `flush`)
    #[serde(default)]
    pub removable: bool,
    /// items that got another name, one the destination takes
    #[serde(default)]
    pub adapted: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Side {
    pub size: u64,
    pub mtime: i64,
    pub dir: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConflictInfo {
    pub id: u64,
    pub name: String,
    pub path: String,
    pub source: Side,
    pub target: Side,
    /// the name "keep both" would use
    pub rename_to: String,
}

/// Daemon to worker.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "c", rename_all = "lowercase")]
pub enum Command {
    Pause,
    Resume,
    Cancel,
    Limit { bps: u64 },
    Answer { id: u64, action: Policy, all: bool },
    /// what to do from now on with names already there
    Policy { policy: Policy },
    /// a file of the list taken out before its turn (`out`), or put back
    Skip { file: u32, out: bool },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn journal_spec_keeps_no_secrets() {
        let conn = crate::conns::Conn {
            id: "ab12".into(),
            kind: crate::conns::Kind::Sftp,
            host: "server".into(),
            user: "marco".into(),
            host_key: "ssh-ed25519 AAAA".into(),
            password: "conn-pässword".into(),
            ssh_key: "-----BEGIN OPENSSH PRIVATE KEY-----secret".into(),
            ..Default::default()
        };
        let spec = Spec {
            op: Op::Extract,
            sources: vec![PathBuf::from("/srv/vol1/a.rar")],
            dest: Some(PathBuf::from("/:ab12/x")),
            conflict: Policy::Ask,
            verify: false,
            limit: 0,
            recycle: Vec::new(),
            name: None,
            level: None,
            format: None,
            into_folder: false,
            password: Some("archive-secret".into()),
            members: Vec::new(),
            remotes: vec![conn],
            roots: Vec::new(),
            app_roots: Vec::new(),
            write_roots: Vec::new(),
            into: Vec::new(),
            private_roots: Vec::new(),
            pc_roots: None,
            expect: Vec::new(),
            expect_dest: Vec::new(),
            keep: Vec::new(),
            cleanup_of: None,
            retry: Vec::new(),
            perms: None,
            back: Vec::new(),
            back_of: None,
        };
        let clean = spec.without_secrets();
        let text = serde_json::to_string(&clean).unwrap();
        for secret in ["conn-pässword", "secret", "PRIVATE KEY", "archive-secret"] {
            assert!(!text.contains(secret), "{secret} in {text}");
        }
        // what is not secret stays, so the job can run again
        assert_eq!(clean.remotes[0].host_key, "ssh-ed25519 AAAA");
        assert_eq!(clean.remotes[0].id, "ab12");
        assert_eq!(clean.sources, spec.sources);
        // the original is untouched
        assert_eq!(spec.password.as_deref(), Some("archive-secret"));
    }
}
