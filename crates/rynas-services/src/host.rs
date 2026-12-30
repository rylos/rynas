//! What the shares domain needs from the filesystem besides writing configuration files:
//! path checks (exists, local filesystem, btrfs subvolume and its UUID) and POSIX ACLs.
//!
//! A share points at an existing directory, or asks for its subvolume
//! ([`rynas_api_types::Share::subvolume`]): the [`SubvolumeCreator`] given by rynasd (on top
//! of `rynas-storage`) creates it when the configuration is applied.

use std::collections::{BTreeMap, BTreeSet};
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::Mutex;
use std::time::Duration;

use rynas_tasks::Cmd;

use crate::perm::AclPlan;

/// Facts about a share path.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PathInfo {
    pub exists: bool,
    pub is_dir: bool,
    /// `btrfs`, `ext4`, `xfs`, ... or `0x<magic>`.
    pub fs_type: String,
    /// Network or FUSE filesystem: not allowed for shares.
    pub remote: bool,
    /// Root of a btrfs subvolume.
    pub subvolume: bool,
    /// UUID of that subvolume (`btrfs subvolume show`).
    pub subvolume_uuid: Option<String>,
    /// `path` itself is a symbolic link (the other fields describe its target).
    pub symlink: bool,
    /// The folder has the btrfs no copy-on-write attribute ([`crate::nocow`]); `None`
    /// when not on btrfs or unreadable.
    pub nocow: Option<bool>,
    /// A directory owned by root whose mode gives the group and others nothing (with a
    /// POSIX ACL the group bits are its mask, so named entries count too): only root can
    /// use it.
    pub root_only: bool,
    /// On a file system mounted read-only (an imported disk): no ACL can be written.
    pub read_only: bool,
}

/// `path` is the closed folder an imported disk is mounted on (`/mnt/<name>`, root's, mode
/// 0) while that disk is not mounted: for a share it is a missing folder, never a place to
/// write in (it is on the system disk).
pub fn waiting_import(path: &str) -> bool {
    use std::os::unix::fs::MetadataExt;
    path.strip_prefix(rynas_api_types::imports::IMPORT_DIR)
        .and_then(|r| r.strip_prefix('/'))
        .is_some_and(rynas_api_types::imports::valid_import_name)
        && std::fs::symlink_metadata(path).is_ok_and(|m| m.is_dir() && m.uid() == 0 && m.mode() & 0o7777 == 0)
}

pub trait ShareHost: Send + Sync {
    fn probe(&self, path: &str) -> PathInfo;
    /// Replaces the access and default ACL of the folder `path`, never through a symbolic
    /// link (one in its place or above it is an error).
    fn set_acl(&self, path: &str, plan: &AclPlan) -> Result<(), String>;
    /// Current ACL in the form of [`AclPlan::canonical`]; `None` if it cannot be read.
    fn get_acl(&self, path: &str) -> Result<Option<BTreeSet<String>>, String>;
    /// `path` is a symbolic link, or a folder above it is one (it resolves elsewhere): a
    /// user who can write a parent folder can swap a share's folder for a link to `/etc`,
    /// and rynasd (root) must never write ACLs or export over NFS through it. Default: never.
    fn through_link(&self, _path: &str) -> bool {
        false
    }
    /// The systemd unit is installed (its package is).
    fn unit_installed(&self, unit: &str) -> bool;
    /// Entries of a directory (empty when it cannot be read).
    fn list_dir(&self, path: &str) -> Vec<DirEntryInfo>;
    /// Space used by the files below `path` on its own filesystem (nested subvolumes and
    /// mounts are skipped), counting for at most `budget`: `(bytes, partial)`.
    fn tree_size(&self, path: &str, budget: Duration) -> Option<(u64, bool)>;
    /// One slice of a resumable [`ShareHost::tree_size`]: goes on with `walk` for about
    /// `budget` (whole folders at a time) and says whether it is done; `None` when its root
    /// cannot be read. The default walks it all at once within `budget`.
    fn tree_walk(&self, walk: &mut TreeWalk, budget: Duration) -> Option<bool> {
        let (bytes, partial) = self.tree_size(&walk.root, budget)?;
        walk.total = bytes;
        walk.incomplete |= partial;
        Some(true)
    }
    /// Bytes referenced by the btrfs subvolume at `path` according to its quota group
    /// (`btrfs qgroup show -f --raw`), when quotas are enabled on its filesystem: read from
    /// the quota tree, no walk of the files. `None` otherwise.
    fn qgroup_size(&self, _path: &str) -> Option<u64> {
        None
    }
    /// Snapshot names `<prefix>.<timestamp>[_N]` in `dir`.
    fn snapshot_names(&self, dir: &str, prefix: &str) -> Vec<String>;
    /// `mkdir -p` with mode 0755.
    fn ensure_dir(&self, path: &str) -> Result<(), String>;
    /// Removes `path` if it is an empty directory (nothing happens otherwise).
    fn remove_empty_dir(&self, path: &str);
    /// When the running unit entered the active state (ms since the epoch, whole seconds);
    /// `None` when it is not running or that is unknown.
    fn unit_started_ms(&self, _unit: &str) -> Option<i64> {
        None
    }
    /// SMB sessions connected now (`smbstatus -b -j`); `None` when unknown.
    fn smb_sessions(&self) -> Option<usize> {
        None
    }
}

/// The number of sessions in `smbstatus -b -j` output (`None`: unreadable).
pub fn parse_smb_session_count(json: &str) -> Option<usize> {
    let v: serde_json::Value = serde_json::from_str(json).ok()?;
    Some(
        v.get("sessions")
            .and_then(serde_json::Value::as_object)
            .map_or(0, |s| s.len()),
    )
}

/// `ActiveEnterTimestamp=@<seconds>` of `systemctl show --timestamp=unix` in milliseconds
/// (`@0` or empty: not active).
pub fn parse_active_enter(stdout: &str) -> Option<i64> {
    let v = stdout
        .lines()
        .find_map(|l| l.trim().strip_prefix("ActiveEnterTimestamp="))?;
    let secs: i64 = v.trim().trim_start_matches('@').parse().ok()?;
    (secs > 0).then_some(secs * 1000)
}

/// An entry of [`ShareHost::list_dir`].
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DirEntryInfo {
    pub name: String,
    pub is_dir: bool,
    /// Root of a btrfs subvolume.
    pub subvolume: bool,
}

/// `<prefix>.` followed by a btrbk timestamp (`YYYYMMDD[Thhmm[ss]][±hhmm]`) and an optional
/// `_N`.
pub fn is_snapshot_name(name: &str, prefix: &str) -> bool {
    let Some(rest) = name
        .strip_prefix(prefix)
        .and_then(|r| r.strip_prefix('.'))
    else {
        return false;
    };
    let stamp = rest.split('_').next().unwrap_or("");
    let suffix_ok = rest[stamp.len()..]
        .strip_prefix('_')
        .is_none_or(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()));
    let b = stamp.as_bytes();
    b.len() >= 8
        && b[..8].iter().all(u8::is_ascii_digit)
        && b[8..]
            .iter()
            .all(|c| c.is_ascii_digit() || matches!(c, b'T' | b'+' | b'-'))
        && suffix_ok
}

/// Creates the btrfs subvolume of a share that asks for one, during the apply of `shares`
/// (a task). Implemented by rynasd with the storage write side.
pub trait SubvolumeCreator: Send + Sync {
    /// Mount point of a mounted rynas volume (by label), or the folder of the system volume
    /// (D-ROOTVOL).
    fn volume_path(&self, volume: &str) -> Result<String, String>;
    /// Creates `path` (directly below a volume's mount point) as a subvolume; with
    /// `compression` false its `compression` property is set to "none"; with `nocow` the
    /// empty subvolume gets the no copy-on-write attribute (compression then does not apply).
    fn create(&self, path: &str, compression: bool, nocow: bool, log: &dyn Fn(&str)) -> Result<(), String>;
    /// The mounted rynas volumes and the system volume: (label, folder).
    fn volumes(&self) -> Vec<(String, String)> {
        Vec::new()
    }
    /// A disk under the volume mounted at `mount` is in standby or asleep: nothing may read
    /// its files now (that would spin it up). Checked without touching the disks.
    fn asleep(&self, _mount: &str) -> bool {
        false
    }
}

/// Referenced bytes of the subvolume's own quota group (`0/<id>`) in the output of
/// `btrfs qgroup show -f --raw <path>`.
pub fn parse_qgroup_referenced(out: &str) -> Option<u64> {
    out.lines().find_map(|l| {
        let mut it = l.split_whitespace();
        let id = it.next()?;
        let (level, rest) = id.split_once('/')?;
        if level != "0" || rest.parse::<u64>().is_err() {
            return None;
        }
        it.next()?.parse().ok()
    })
}

/// Name of a filesystem magic number (`statfs.f_type`) and whether it is remote/FUSE.
pub fn fs_name(magic: i64) -> (String, bool) {
    let (n, remote) = match magic as u32 {
        0x9123_683E => ("btrfs", false),
        0xEF53 => ("ext4", false),
        0x5846_5342 => ("xfs", false),
        0x2FC1_2FC1 => ("zfs", false),
        0xF2F5_2010 => ("f2fs", false),
        0x0102_1994 => ("tmpfs", false),
        0x794C_7630 => ("overlay", false),
        0x7366_746E => ("ntfs3", false),
        0x4D44 => ("vfat", false),
        0x2011_BAB0 => ("exfat", false),
        0x6969 => ("nfs", true),
        0xFF53_4D42 => ("cifs", true),
        0xFE53_4D42 => ("smb2", true),
        0x517B => ("smb", true),
        0x6573_5546 => ("fuse", true),
        0x0102_1997 => ("9p", true),
        0x00C3_6400 => ("ceph", true),
        0x5346_414F => ("afs", true),
        0x7375_7245 => ("coda", true),
        _ => return (format!("0x{magic:x}"), false),
    };
    (n.to_string(), remote)
}

/// The real filesystem.
pub struct HostShares;

const CMD_TIMEOUT: Duration = Duration::from_secs(60);

/// `struct btrfs_ioctl_timespec`.
#[repr(C)]
struct BtrfsTimespec {
    sec: u64,
    nsec: u32,
}

/// `struct btrfs_ioctl_get_subvol_info_args` (linux/btrfs.h).
#[repr(C)]
struct SubvolInfo {
    treeid: u64,
    name: [u8; 256],
    parent_id: u64,
    dirid: u64,
    generation: u64,
    flags: u64,
    uuid: [u8; 16],
    parent_uuid: [u8; 16],
    received_uuid: [u8; 16],
    ctransid: u64,
    otransid: u64,
    stransid: u64,
    rtransid: u64,
    ctime: BtrfsTimespec,
    otime: BtrfsTimespec,
    stime: BtrfsTimespec,
    rtime: BtrfsTimespec,
    reserved: [u64; 8],
}

// BTRFS_IOC_GET_SUBVOL_INFO: unprivileged (unlike the tree search `btrfs subvolume show`
// falls back to), so it works inside the hardened rynasd unit
nix::ioctl_read!(btrfs_get_subvol_info, 0x94, 60, SubvolInfo);

/// UUID of the subvolume whose root directory is `path`.
fn subvolume_uuid(path: &str) -> Option<String> {
    let dir = std::fs::File::open(path).ok()?;
    // SAFETY: all-zero is a valid value of this plain-data struct.
    let mut info: SubvolInfo = unsafe { std::mem::zeroed() };
    // SAFETY: the fd is open for the duration of the call and `info` has the layout the
    // kernel writes (checked by a test against the size in linux/btrfs.h).
    unsafe { btrfs_get_subvol_info(dir.as_raw_fd(), &mut info) }.ok()?;
    if info.uuid == [0; 16] {
        return None;
    }
    let h: String = info.uuid.iter().map(|b| format!("{b:02x}")).collect();
    Some(format!(
        "{}-{}-{}-{}-{}",
        &h[0..8],
        &h[8..12],
        &h[12..16],
        &h[16..20],
        &h[20..32]
    ))
}

/// The folder `path` opened for reading, walked from `/` one component at a time without
/// following a symbolic link anywhere (a link in its place or above it is an error): what is
/// changed through the descriptor is the folder checked, never the target of a link a user
/// put there in the meantime.
fn open_dir_nofollow(path: &str) -> std::io::Result<OwnedFd> {
    let (parent, last) = crate::idremap::open_root(Path::new(path))?;
    crate::idremap::openat(
        parent.as_raw_fd(),
        &last,
        libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW,
    )
    .map_err(|e| match e.raw_os_error() {
        Some(libc::ELOOP) | Some(libc::ENOTDIR) => {
            std::io::Error::other("a symbolic link or not a folder, not followed")
        }
        _ => e,
    })
}

/// Only root can use a directory with this owner and mode ([`PathInfo::root_only`]).
pub fn root_only(uid: u32, mode: u32) -> bool {
    uid == 0 && mode & 0o077 == 0
}

impl ShareHost for HostShares {
    fn probe(&self, path: &str) -> PathInfo {
        let Ok(md) = std::fs::metadata(path) else {
            return PathInfo::default();
        };
        if waiting_import(path) {
            return PathInfo::default();
        }
        let mut info = PathInfo {
            exists: true,
            is_dir: md.is_dir(),
            symlink: std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink()),
            root_only: md.is_dir() && root_only(md.uid(), md.mode()),
            ..Default::default()
        };
        if let Ok(st) = nix::sys::statfs::statfs(path) {
            // f_type is a C long whose width depends on the architecture
            #[allow(clippy::useless_conversion)]
            let (name, remote) = fs_name(i64::from(st.filesystem_type().0));
            info.fs_type = name;
            info.remote = remote;
        }
        info.read_only = nix::sys::statvfs::statvfs(path)
            .is_ok_and(|s| s.flags().contains(nix::sys::statvfs::FsFlags::ST_RDONLY));
        // BTRFS_FIRST_FREE_OBJECTID: the root directory of every subvolume
        if info.fs_type == "btrfs" && md.ino() == 256 {
            info.subvolume = true;
            info.subvolume_uuid = subvolume_uuid(path).filter(|u| crate::validate::uuid(u));
        }
        if info.fs_type == "btrfs" && info.is_dir {
            info.nocow = crate::nocow::get(path);
        }
        info
    }

    /// The xattrs written through the folder's descriptor (as `setfacl --set` and
    /// `-d --set` would write them), never through a path a link could redirect.
    fn set_acl(&self, path: &str, plan: &AclPlan) -> Result<(), String> {
        use nix::unistd::{Group, User};
        let raw = crate::perm::acl_xattr(
            plan,
            &|n| User::from_name(n).ok().flatten().map(|u| u.uid.as_raw()),
            &|n| Group::from_name(n).ok().flatten().map(|g| g.gid.as_raw()),
        )
        .map_err(|e| format!("ACL of {path}: {e}"))?;
        let dir = open_dir_nofollow(path).map_err(|e| format!("ACL of {path}: {e}"))?;
        for default in [false, true] {
            crate::idremap::host_set_acl(dir.as_fd(), default, &raw)
                .map_err(|e| format!("ACL of {path}: {e}"))?;
        }
        Ok(())
    }

    /// Read in process (no `getfacl` per share), through the folder's descriptor.
    fn get_acl(&self, path: &str) -> Result<Option<BTreeSet<String>>, String> {
        use nix::unistd::{Gid, Group, Uid, User};
        let err = |e: std::io::Error| format!("ACL of {path}: {e}");
        let dir = std::fs::File::from(open_dir_nofollow(path).map_err(err)?);
        let user = |id: u32| User::from_uid(Uid::from_raw(id)).ok().flatten().map(|u| u.name);
        let group = |id: u32| Group::from_gid(Gid::from_raw(id)).ok().flatten().map(|g| g.name);
        let unknown = || format!("ACL of {path}: not a POSIX ACL");
        let mut lines = BTreeSet::new();
        match crate::idremap::host_get_acl(dir.as_fd(), false).map_err(err)? {
            Some(raw) => lines.extend(crate::perm::acl_lines(&raw, false, &user, &group).ok_or_else(unknown)?),
            // no access ACL: getfacl shows the mode
            None => lines.extend(crate::perm::mode_lines(dir.metadata().map_err(err)?.mode())),
        }
        if let Some(raw) = crate::idremap::host_get_acl(dir.as_fd(), true).map_err(err)? {
            lines.extend(crate::perm::acl_lines(&raw, true, &user, &group).ok_or_else(unknown)?);
        }
        Ok(Some(lines))
    }

    fn through_link(&self, path: &str) -> bool {
        std::fs::canonicalize(path).is_ok_and(|c| c.as_os_str() != std::ffi::OsStr::new(path))
    }

    fn unit_started_ms(&self, unit: &str) -> Option<i64> {
        let o = Cmd::new("systemctl")
            .args([
                "show",
                "-p",
                "ActiveEnterTimestamp",
                "--timestamp=unix",
                unit,
            ])
            .timeout(CMD_TIMEOUT)
            .run_blocking()
            .ok()?;
        parse_active_enter(&o.stdout)
    }

    fn smb_sessions(&self) -> Option<usize> {
        let o = Cmd::new("smbstatus")
            .args(["-b", "-j"])
            .env_clear()
            .timeout(CMD_TIMEOUT)
            .run_blocking()
            .ok()?;
        parse_smb_session_count(&o.stdout)
    }

    fn unit_installed(&self, unit: &str) -> bool {
        [
            "/usr/lib/systemd/system",
            "/lib/systemd/system",
            "/etc/systemd/system",
        ]
        .iter()
        .any(|d| std::path::Path::new(d).join(unit).exists())
    }

    fn list_dir(&self, path: &str) -> Vec<DirEntryInfo> {
        let Ok(rd) = std::fs::read_dir(path) else {
            return Vec::new();
        };
        let Ok(parent_dev) = std::fs::metadata(path).map(|m| m.dev()) else {
            return Vec::new();
        };
        let mut v: Vec<DirEntryInfo> = rd
            .flatten()
            .filter_map(|e| {
                let name = e.file_name().into_string().ok()?;
                // no symlinks followed
                let md = std::fs::symlink_metadata(e.path()).ok()?;
                let is_dir = md.is_dir();
                Some(DirEntryInfo {
                    name,
                    is_dir,
                    // a subvolume root: inode 256 with its own anonymous device
                    subvolume: is_dir && md.ino() == 256 && md.dev() != parent_dev,
                })
            })
            .collect();
        v.sort_by(|a, b| a.name.cmp(&b.name));
        v
    }

    fn tree_size(&self, path: &str, budget: Duration) -> Option<(u64, bool)> {
        tree_size(std::path::Path::new(path), budget)
    }

    fn tree_walk(&self, walk: &mut TreeWalk, budget: Duration) -> Option<bool> {
        tree_walk_step(walk, budget)
    }

    fn qgroup_size(&self, path: &str) -> Option<u64> {
        // fails at once ("quotas not enabled") when the filesystem has no quotas
        let o = Cmd::new("btrfs")
            .args(["qgroup", "show", "-f", "--raw", path])
            .env_clear()
            .timeout(CMD_TIMEOUT)
            .run_blocking()
            .ok()?;
        // "qgroup data inconsistent, rescan recommended": the numbers may be wrong, walk
        if o.stderr.contains("inconsistent") {
            return None;
        }
        parse_qgroup_referenced(&o.stdout)
    }

    fn snapshot_names(&self, dir: &str, prefix: &str) -> Vec<String> {
        let mut v: Vec<String> = std::fs::read_dir(dir)
            .map(|rd| {
                rd.flatten()
                    .filter_map(|e| e.file_name().into_string().ok())
                    .filter(|n| is_snapshot_name(n, prefix))
                    .collect()
            })
            .unwrap_or_default();
        v.sort();
        v
    }

    fn ensure_dir(&self, path: &str) -> Result<(), String> {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o755)
            .create(path)
            .map_err(|e| format!("{path}: {e}"))
    }

    fn remove_empty_dir(&self, path: &str) {
        // rmdir refuses a directory that is not empty (or still a mount point)
        let _ = std::fs::remove_dir(path);
    }
}

/// Folders a [`TreeWalk`] keeps to read at most: a tree wider than that is counted without
/// the folders over it, and its size stays "at least" ([`TreeWalk::incomplete`]).
pub const WALK_MAX_PENDING: usize = 100_000;
/// Files with several links a [`TreeWalk`] remembers to count once; past that they are
/// counted at each link.
pub const WALK_MAX_LINKED: usize = 200_000;

/// A walk of a folder's files that goes on across slices ([`tree_walk_step`]): the folders
/// still to read and what was counted so far.
#[derive(Debug, Clone, Default)]
pub struct TreeWalk {
    pub root: String,
    /// When it began (ms): a walk older than a measurement's time to live starts again.
    pub started_ms: u64,
    pub total: u64,
    /// The device of the root (files elsewhere are another filesystem: skipped).
    dev: Option<u64>,
    /// Folders still to read, depth first, at most [`WALK_MAX_PENDING`].
    pending: Vec<std::path::PathBuf>,
    /// `(dev, inode)` of files with more than one link already counted.
    linked: std::collections::HashSet<(u64, u64)>,
    /// Some folders were left out (over [`WALK_MAX_PENDING`]): the total is a lower bound.
    pub incomplete: bool,
}

impl TreeWalk {
    pub fn new(root: &str, now_ms: u64) -> TreeWalk {
        TreeWalk { root: root.into(), started_ms: now_ms, ..TreeWalk::default() }
    }
}

/// One slice of a walk on the real filesystem: `st_blocks` of every entry on the device of
/// the root, without following symlinks, a file with several hard links counted once.
/// Whole folders are read until `budget` is over (a slice may run past it by one folder);
/// `Some(true)` when the walk is done, `None` when the root cannot be read.
pub fn tree_walk_step(walk: &mut TreeWalk, budget: Duration) -> Option<bool> {
    let start = std::time::Instant::now();
    let dev = match walk.dev {
        Some(d) => d,
        None => {
            let md = std::fs::symlink_metadata(&walk.root).ok()?;
            walk.dev = Some(md.dev());
            walk.total = md.blocks() * 512;
            if !md.is_dir() {
                return Some(true);
            }
            walk.pending.push(walk.root.clone().into());
            md.dev()
        }
    };
    while let Some(dir) = walk.pending.pop() {
        if let Ok(rd) = std::fs::read_dir(&dir) {
            for e in rd.flatten() {
                let Ok(m) = std::fs::symlink_metadata(e.path()) else {
                    continue;
                };
                if m.dev() != dev {
                    continue; // nested subvolume or mount (the snapshot folder)
                }
                if !m.is_dir() && m.nlink() > 1 {
                    if walk.linked.contains(&(m.dev(), m.ino())) {
                        continue;
                    }
                    if walk.linked.len() < WALK_MAX_LINKED {
                        walk.linked.insert((m.dev(), m.ino()));
                    }
                }
                walk.total += m.blocks() * 512;
                if m.is_dir() {
                    if walk.pending.len() < WALK_MAX_PENDING {
                        walk.pending.push(e.path());
                    } else {
                        walk.incomplete = true;
                    }
                }
            }
        }
        if start.elapsed() >= budget {
            break;
        }
    }
    Some(walk.pending.is_empty())
}

/// [`ShareHost::tree_size`] on the real filesystem: `st_blocks` of every entry on the
/// device of `root`, without following symlinks, until `budget` runs out.
pub fn tree_size(root: &std::path::Path, budget: Duration) -> Option<(u64, bool)> {
    let start = std::time::Instant::now();
    let md = std::fs::symlink_metadata(root).ok()?;
    if !md.is_dir() {
        return Some((md.blocks() * 512, false));
    }
    let dev = md.dev();
    let mut total = md.blocks() * 512;
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&dir) else {
            continue;
        };
        for e in rd.flatten() {
            if start.elapsed() > budget {
                return Some((total, true));
            }
            let Ok(m) = std::fs::symlink_metadata(e.path()) else {
                continue;
            };
            if m.dev() != dev {
                continue; // nested subvolume or mount (the snapshot folder)
            }
            total += m.blocks() * 512;
            if m.is_dir() {
                stack.push(e.path());
            }
        }
    }
    Some((total, false))
}

/// Paths and ACLs in memory (tests); with `probe_host`, paths are probed on the real
/// filesystem (read-only) and only the ACL writes stay in memory (`--dry-system`).
#[derive(Default)]
pub struct MemoryShares {
    pub probe_host: bool,
    state: Mutex<MemorySharesState>,
}

#[derive(Debug, Default, Clone)]
pub struct MemorySharesState {
    pub paths: BTreeMap<String, PathInfo>,
    /// ACL per path, as [`AclPlan::canonical`].
    pub acls: BTreeMap<String, BTreeSet<String>>,
    /// Every `set_acl` call: `path spec`.
    pub log: Vec<String>,
    /// `set_acl` fails for these paths.
    pub fail_acl: Vec<String>,
    /// Units reported as not installed (every other one is).
    pub missing_units: Vec<String>,
    /// `unit_started_ms` answers (ms).
    pub unit_started: BTreeMap<String, i64>,
    /// `smb_sessions` answer.
    pub smb_sessions: Option<usize>,
    /// Snapshot names per directory.
    pub snapshots: BTreeMap<String, Vec<String>>,
    /// Sizes reported by `tree_size`.
    pub sizes: BTreeMap<String, u64>,
    /// Sizes reported by `qgroup_size` (quotas enabled).
    pub qgroups: BTreeMap<String, u64>,
    /// Every `tree_size` and `qgroup_size` call: `walk <path>`, `qgroup <path>`.
    pub size_log: Vec<String>,
    /// `ensure_dir` and `remove_empty_dir` calls: `mkdir <path>`, `rmdir <path>`.
    pub dir_log: Vec<String>,
    /// Paths reached through a symbolic link ([`ShareHost::through_link`]).
    pub links: Vec<String>,
}

impl MemoryShares {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn probing_host() -> Self {
        Self {
            probe_host: true,
            ..Default::default()
        }
    }

    pub fn state(&self) -> std::sync::MutexGuard<'_, MemorySharesState> {
        self.state.lock().unwrap()
    }

    /// Declares a directory (`btrfs` subvolume when `uuid` is given, else `ext4`).
    pub fn add_dir(&self, path: &str, uuid: Option<&str>) {
        self.state().paths.insert(
            path.into(),
            PathInfo {
                exists: true,
                is_dir: true,
                fs_type: if uuid.is_some() { "btrfs" } else { "ext4" }.into(),
                remote: false,
                subvolume: uuid.is_some(),
                subvolume_uuid: uuid.map(String::from),
                symlink: false,
                nocow: uuid.map(|_| false),
                root_only: false,
                read_only: false,
            },
        );
    }

    /// Marks a declared directory as usable by root only ([`PathInfo::root_only`]).
    pub fn set_root_only(&self, path: &str, on: bool) {
        if let Some(i) = self.state().paths.get_mut(path) {
            i.root_only = on;
        }
    }

    /// Marks a declared directory as on a read-only mount ([`PathInfo::read_only`]).
    pub fn set_read_only(&self, path: &str, on: bool) {
        if let Some(i) = self.state().paths.get_mut(path) {
            i.read_only = on;
        }
    }

    /// Sets the no copy-on-write state of a declared btrfs directory.
    pub fn set_nocow(&self, path: &str, on: bool) {
        if let Some(i) = self.state().paths.get_mut(path) {
            i.nocow = Some(on);
        }
    }
}

impl ShareHost for MemoryShares {
    fn probe(&self, path: &str) -> PathInfo {
        if let Some(i) = self.state().paths.get(path) {
            return i.clone();
        }
        if self.probe_host {
            HostShares.probe(path)
        } else {
            PathInfo::default()
        }
    }

    fn set_acl(&self, path: &str, plan: &AclPlan) -> Result<(), String> {
        let mut s = self.state();
        s.log.push(format!("{path} {}", plan.spec()));
        tracing::info!("dry system: setfacl {path} {}", plan.spec());
        if s.fail_acl.iter().any(|p| p == path) {
            return Err(format!("setfacl {path}: Operation not supported"));
        }
        if s.links.iter().any(|p| p == path) {
            return Err(format!("ACL of {path}: a symbolic link or not a folder, not followed"));
        }
        s.acls.insert(path.into(), plan.canonical());
        Ok(())
    }

    fn get_acl(&self, path: &str) -> Result<Option<BTreeSet<String>>, String> {
        Ok(self.state().acls.get(path).cloned())
    }

    fn through_link(&self, path: &str) -> bool {
        let (listed, declared) = {
            let s = self.state();
            (s.links.iter().any(|l| l == path), s.paths.contains_key(path))
        };
        listed || (self.probe_host && !declared && HostShares.through_link(path))
    }

    fn unit_installed(&self, unit: &str) -> bool {
        !self.state().missing_units.iter().any(|u| u == unit)
    }

    fn unit_started_ms(&self, unit: &str) -> Option<i64> {
        self.state().unit_started.get(unit).copied()
    }

    fn smb_sessions(&self) -> Option<usize> {
        self.state().smb_sessions
    }

    fn list_dir(&self, path: &str) -> Vec<DirEntryInfo> {
        let base = format!("{}/", path.trim_end_matches('/'));
        let v: Vec<DirEntryInfo> = self
            .state()
            .paths
            .iter()
            .filter_map(|(p, i)| {
                let name = p.strip_prefix(&base)?;
                (!name.is_empty() && !name.contains('/') && i.exists).then(|| DirEntryInfo {
                    name: name.to_string(),
                    is_dir: i.is_dir,
                    subvolume: i.subvolume,
                })
            })
            .collect();
        if v.is_empty() && self.probe_host {
            return HostShares.list_dir(path);
        }
        v
    }

    fn tree_size(&self, path: &str, budget: Duration) -> Option<(u64, bool)> {
        self.state().size_log.push(format!("walk {path}"));
        let known = self.state().sizes.get(path).copied();
        if let Some(n) = known {
            return Some((n, false));
        }
        if self.probe_host {
            HostShares.tree_size(path, budget)
        } else {
            self.state().paths.contains_key(path).then_some((0, false))
        }
    }

    fn qgroup_size(&self, path: &str) -> Option<u64> {
        let mut s = self.state();
        s.size_log.push(format!("qgroup {path}"));
        s.qgroups.get(path).copied()
    }

    fn snapshot_names(&self, dir: &str, prefix: &str) -> Vec<String> {
        let known = self.state().snapshots.get(dir.trim_end_matches('/')).cloned();
        match known {
            Some(v) => v
                .into_iter()
                .filter(|n| is_snapshot_name(n, prefix))
                .collect(),
            None if self.probe_host => HostShares.snapshot_names(dir, prefix),
            None => Vec::new(),
        }
    }

    fn ensure_dir(&self, path: &str) -> Result<(), String> {
        tracing::info!("dry system: mkdir -p {path}");
        self.state().dir_log.push(format!("mkdir {path}"));
        Ok(())
    }

    fn remove_empty_dir(&self, path: &str) {
        tracing::info!("dry system: rmdir {path}");
        self.state().dir_log.push(format!("rmdir {path}"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subvolume_uuid_when_the_root_is_a_btrfs_subvolume() {
        let i = HostShares.probe("/");
        if i.fs_type != "btrfs" || !i.subvolume {
            return; // nothing to check on this machine
        }
        let u = subvolume_uuid("/");
        assert!(
            u.as_deref().is_some_and(crate::validate::uuid),
            "{u:?} {i:?}"
        );
    }

    #[test]
    fn qgroup_referenced_of_the_subvolume() {
        let out = "Qgroupid    Referenced    Exclusive   Path \n\
                   --------    ----------    ---------   ---- \n\
                   0/257       1234567890        16384   photos\n\
                   1/100       9999999999         4096   <under 1/100>\n";
        assert_eq!(parse_qgroup_referenced(out), Some(1_234_567_890));
        // btrfs-progs without the Path column
        assert_eq!(parse_qgroup_referenced("qgroupid rfer excl\n-------- ---- ----\n0/5 42 42\n"), Some(42));
        assert_eq!(parse_qgroup_referenced("ERROR: can't list qgroups: quotas not enabled\n"), None);
    }

    #[test]
    fn subvol_info_layout() {
        // sizeof(struct btrfs_ioctl_get_subvol_info_args) on x86-64 and aarch64
        assert_eq!(std::mem::size_of::<SubvolInfo>(), 504);
    }

    #[test]
    fn snapshot_names_of_a_prefix() {
        for ok in [
            "photos.20261105",
            "photos.20261105T1200",
            "photos.20261105T120000+0100",
            "photos.20261105T1200_2",
        ] {
            assert!(is_snapshot_name(ok, "photos"), "{ok}");
        }
        for bad in [
            "photos",
            "photos.",
            "photos2.20261105T1200",
            "photos.2026",
            "photos.20261105T1200_",
            "photos.20261105T1200_x",
            "other.20261105T1200",
        ] {
            assert!(!is_snapshot_name(bad, "photos"), "{bad}");
        }
    }

    #[test]
    fn tree_size_stays_on_one_filesystem_without_following_symlinks() {
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(d.path().join("a/b")).unwrap();
        std::fs::write(d.path().join("a/b/f"), vec![1u8; 64 * 1024]).unwrap();
        std::os::unix::fs::symlink("/usr", d.path().join("link")).unwrap();
        let (n, partial) = tree_size(d.path(), Duration::from_secs(5)).unwrap();
        assert!(!partial);
        assert!(n >= 64 * 1024, "{n}");
        assert!(n < 1024 * 1024, "the symlink is not followed: {n}");
        assert!(tree_size(&d.path().join("missing"), Duration::from_secs(1)).is_none());
        let h = HostShares;
        let names: Vec<String> = h
            .list_dir(d.path().to_str().unwrap())
            .into_iter()
            .map(|e| e.name)
            .collect();
        assert_eq!(names, ["a", "link"]);
    }

    #[test]
    fn filesystem_names() {

        assert_eq!(fs_name(0x9123683E), ("btrfs".into(), false));
        assert_eq!(fs_name(0x6969), ("nfs".into(), true));
        assert_eq!(fs_name(0x1234).0, "0x1234");
    }

    /// The ACL is written and read in process, as `setfacl --set`/`getfacl` would, and never
    /// through a symbolic link in place of the folder or above it.
    #[test]
    fn acls_in_process_and_never_through_a_link() {
        use nix::unistd::{Group, User, getgid, getuid};
        let (Some(u), Some(g)) = (
            User::from_uid(getuid()).ok().flatten(),
            Group::from_gid(getgid()).ok().flatten(),
        ) else {
            eprintln!("no name for this uid or gid: skipped");
            return;
        };
        let d = tempfile::tempdir().unwrap();
        let dir = d.path().join("share");
        std::fs::create_dir(&dir).unwrap();
        let p = dir.to_str().unwrap();
        let plan = AclPlan {
            entries: vec![
                ('u', String::new(), "rwx".into()),
                ('g', String::new(), "---".into()),
                ('o', String::new(), "---".into()),
                ('m', String::new(), "rwx".into()),
                ('u', u.name.clone(), "r-x".into()),
                ('g', g.name.clone(), "rwx".into()),
            ],
        };
        let h = HostShares;
        if let Err(e) = h.set_acl(p, &plan) {
            eprintln!("no POSIX ACLs here ({e}): skipped");
            return;
        }
        assert_eq!(h.get_acl(p).unwrap(), Some(plan.canonical()));
        // the group bits of the mode are the mask now
        assert_eq!(std::fs::metadata(&dir).unwrap().mode() & 0o777, 0o770);
        if let Ok(o) = std::process::Command::new("getfacl").args(["-c", "-p", "-E"]).arg(&dir).output()
            && o.status.success()
        {
            assert_eq!(crate::perm::parse_getfacl(&String::from_utf8_lossy(&o.stdout)), plan.canonical());
        }
        // a folder without an ACL reads as its mode, like getfacl shows it
        let plain = d.path().join("plain");
        std::fs::create_dir(&plain).unwrap();
        std::fs::set_permissions(&plain, <std::fs::Permissions as std::os::unix::fs::PermissionsExt>::from_mode(0o750)).unwrap();
        let have = h.get_acl(plain.to_str().unwrap()).unwrap().unwrap();
        let want: BTreeSet<String> = ["user::rwx", "group::r-x", "other::---"].map(String::from).into_iter().collect();
        assert_eq!(have, want);

        // a link in place of the folder, or above it: refused, its target untouched
        let target = d.path().join("target");
        std::fs::create_dir_all(target.join("sub")).unwrap();
        let link = d.path().join("link");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        for via in [link.clone(), link.join("sub")] {
            let v = via.to_str().unwrap();
            assert!(h.through_link(v), "{v}");
            let e = h.set_acl(v, &plan).unwrap_err();
            assert!(e.contains("symbolic link"), "{e}");
        }
        for t in [target.clone(), target.join("sub")] {
            let have = h.get_acl(t.to_str().unwrap()).unwrap().unwrap();
            assert!(!have.iter().any(|l| l.starts_with("default:") || l.contains(&u.name)), "{have:?}");
        }
        assert!(!h.through_link(p));
        assert!(!h.through_link(d.path().join("missing").to_str().unwrap()));
    }

    #[test]
    fn probing_a_real_directory() {
        let d = tempfile::tempdir().unwrap();
        let i = HostShares.probe(d.path().to_str().unwrap());
        assert!(i.exists && i.is_dir && !i.remote, "{i:?}");
        assert!(!i.fs_type.is_empty());
        assert!(!HostShares.probe("/nonexistent/rynas").exists);
    }
}
