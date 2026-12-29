//! The system volume's folder (D-ROOTVOL): [`SYSTEM_VOLUME_DIR`], made ready by
//! [`ensure_system_dir`], the one function every user of the system volume calls (Docker,
//! apps, shares, restic, PC backup, replication).
//!
//! **btrfs root.** The data lives in the top-level subvolume [`SUBVOLUME`], a sibling of the
//! root subvolume (like `@home`), mounted on the folder by the unit [`UNIT`]
//! (`What=/dev/disk/by-uuid/<root fs>`, `Options=subvol=@rynas-system`, wanted by
//! `local-fs.target`). Being outside the root subvolume, it is neither copied by a restore
//! point nor replaced by a rollback, rynas's own or another tool's (snapper, timeshift): a
//! rollback changes nothing in it and needs no step for it. The subvolume is created once,
//! with the top level (subvolid 5) mounted for a moment at [`TOP_DIR`]; mounts run outside
//! rynasd's sandbox (seccomp `@system-service` has no `mount`): `mount`/`umount` in a
//! transient unit (`systemd-run`), the folder's mount through `systemctl`.
//!
//! The folder is written into only once it is that mount (same filesystem as `/`,
//! subvolume [`SUBVOLUME`]). A plain folder there (an empty placeholder left by a rollback,
//! or one made by hand) is mounted over when empty and refused when it holds files: rynas
//! never moves data on its own.
//!
//! **Other roots** (ext4, xfs...): a plain folder, no subvolume, no snapshots, no NOCOW.
//!
//! **A disk of its own for `/srv`** (or `/srv/rynas`; GitHub issue #145): the folder belongs
//! there, not on the system disk. [`home`] is the one answer to "which filesystem": on a
//! btrfs one the subvolume and the unit are made on it, on another a plain folder. What was
//! made before stays where it is: a unit of the system disk keeps naming the system disk, a
//! plain folder with files in it stays a plain folder. While that disk is not mounted the
//! system volume is unavailable, so nothing lands on the system disk in its place.
//!
//! **Always**: `/srv/rynas` and the folder are real directories (no symbolic link, opened
//! without following one), owned by root and not writable by group or others. What rynas
//! creates gets mode 0755; what it finds otherwise is refused, not changed.

use std::fs::File;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use rynas_api_types::storage::SYSTEM_VOLUME_DIR;
use rynas_tasks::Cmd;

use crate::ioctl;

/// The top-level subvolume that holds the system volume's data on a btrfs root.
pub const SUBVOLUME: &str = "@rynas-system";
/// The mount unit of [`SYSTEM_VOLUME_DIR`] (`systemd-escape --path`).
pub const UNIT: &str = "srv-rynas-system.mount";
/// Where [`UNIT`] is written.
pub const UNIT_PATH: &str = "/etc/systemd/system/srv-rynas-system.mount";
/// First line of the unit.
pub const MARKER: &str = "# rynas: the system volume (D-ROOTVOL)";
/// Where the top level is mounted while [`SUBVOLUME`] is created.
pub const TOP_DIR: &str = "/run/rynas/system-volume-top";
/// The parent of the folder.
pub const PARENT: &str = "/srv/rynas";
const CMD_TIMEOUT: Duration = Duration::from_secs(90);

/// Start of the unit's line that names the mount point of a filesystem other than `/`.
const UNIT_HOME: &str = "# Filesystem mounted at: ";

/// The unit that mounts [`SUBVOLUME`] of the filesystem `fs_uuid`, the one mounted at `point`
/// ([`Home::point`]), on [`SYSTEM_VOLUME_DIR`].
pub fn unit_text(fs_uuid: &str, point: &str) -> String {
    let home = if point == "/" { String::new() } else { format!("{UNIT_HOME}{point}\n") };
    format!(
        "{MARKER}\n\
         # The data of the system volume: the subvolume {SUBVOLUME} next to the root\n\
         # subvolume, so system restore points and rollbacks leave it alone. Written by rynasd.\n\
         {home}\
         [Unit]\n\
         Description=rynas system volume\n\
         Documentation=https://github.com/rylos/rynas\n\
         \n\
         [Mount]\n\
         What=/dev/disk/by-uuid/{fs_uuid}\n\
         Where={SYSTEM_VOLUME_DIR}\n\
         Type=btrfs\n\
         Options=subvol={SUBVOLUME},noatime\n\
         DirectoryMode=0755\n\
         \n\
         [Install]\n\
         WantedBy=local-fs.target\n"
    )
}

/// The mount point of the filesystem a unit written by [`unit_text`] names (`/` unless it
/// says otherwise).
fn unit_home(unit: &str) -> &str {
    unit.lines().find_map(|l| l.strip_prefix(UNIT_HOME)).map_or("/", str::trim)
}

/// A btrfs filesystem UUID (`8-4-4-4-12` hex), the only text put in [`unit_text`].
pub fn valid_uuid(u: &str) -> bool {
    let parts: Vec<&str> = u.split('-').collect();
    parts.len() == 5
        && parts.iter().zip([8, 4, 4, 4, 12]).all(|(p, n)| {
            p.len() == n && p.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        })
}

// ---------------------------------------------------------------------------------------------
// the mount table
// ---------------------------------------------------------------------------------------------

/// One line of `/proc/self/mountinfo`.
struct Mount {
    dev: String,
    root: String,
    point: String,
    fstype: String,
}

fn unescape(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'\\'
            && i + 4 <= b.len()
            && let Ok(v) = u8::from_str_radix(&s[i + 1..i + 4], 8)
        {
            out.push(v);
            i += 4;
            continue;
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn mounts(mountinfo: &str) -> Vec<Mount> {
    mountinfo
        .lines()
        .filter_map(|l| {
            let (pre, post) = l.split_once(" - ")?;
            let f: Vec<&str> = pre.split(' ').collect();
            Some(Mount {
                dev: f.get(2)?.to_string(),
                root: unescape(f.get(3)?),
                point: unescape(f.get(4)?),
                fstype: post.split(' ').next()?.to_string(),
            })
        })
        .collect()
}

/// Type of the filesystem mounted at `/` (the last mount there wins).
pub fn root_fstype(mountinfo: &str) -> Option<String> {
    mounts(mountinfo)
        .into_iter()
        .rfind(|m| m.point == "/")
        .map(|m| m.fstype)
}

/// Filesystems that are no disk: the system volume is not offered on them (a live system, a
/// container, a network root).
const NOT_A_DISK: &[&str] = &[
    "tmpfs", "ramfs", "rootfs", "overlay", "squashfs", "nfs", "nfs4", "cifs", "smb3", "9p",
    "virtiofs", "autofs",
];

/// A filesystem of this type is on a disk.
pub fn is_disk(fstype: &str) -> bool {
    !NOT_A_DISK.contains(&fstype) && !fstype.starts_with("fuse")
}

/// Where a filesystem of its own can hold the folder, the deepest first.
const HOMES: [&str; 2] = [PARENT, "/srv"];

/// The filesystem that holds the system volume ([`home`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Home {
    /// Its mount point: `/` for the system disk, `/srv` or `/srv/rynas` for a disk of its
    /// own, [`SYSTEM_VOLUME_DIR`] for one mounted there by hand.
    pub point: String,
    pub fstype: String,
}

impl Home {
    /// Not the system disk.
    pub fn separate(&self) -> bool {
        self.point != "/"
    }
}

/// The filesystem mounted at the deepest of [`HOMES`] when it is not the root filesystem;
/// `None`: the folder is on the root filesystem.
fn own_disk(all: &[Mount]) -> Option<&Mount> {
    let root = all.iter().rfind(|m| m.point == "/")?;
    let m = HOMES.iter().find_map(|p| all.iter().rfind(|m| m.point == *p))?;
    // a subvolume of the system disk (`@srv`) is the system disk; a network or memory
    // filesystem never takes the place of a btrfs root's subvolume
    (m.dev != root.dev && (is_disk(&m.fstype) || root.fstype != "btrfs")).then_some(m)
}

/// The filesystem that holds the system volume's folder, or will when it is made: what is
/// mounted on the folder, else the filesystem the unit names (`unit`: its text), else a disk
/// of its own at [`HOMES`], else the root filesystem. An error when that filesystem is not
/// mounted now.
pub fn home(mountinfo: &str, unit: Option<&str>) -> Result<Home, String> {
    let all = mounts(mountinfo);
    let root = all.iter().rfind(|m| m.point == "/").ok_or("the root filesystem is not in the mount table")?;
    let own = own_disk(&all);
    let of = |m: &Mount| Home { point: m.point.clone(), fstype: m.fstype.clone() };
    if let Some(m) = all.iter().rfind(|m| m.point == SYSTEM_VOLUME_DIR) {
        return Ok(of([Some(root), own].into_iter().flatten().find(|h| h.dev == m.dev).unwrap_or(m)));
    }
    match unit.map(unit_home) {
        Some("/") => Ok(of(root)),
        Some(p) => match all.iter().rfind(|m| m.point == p) {
            Some(m) if m.dev == root.dev => Ok(of(root)),
            Some(m) => Ok(of(m)),
            None => Err(not_mounted(p)),
        },
        None => Ok(of(own.unwrap_or(root))),
    }
}

fn not_mounted(point: &str) -> String {
    format!("the system volume is on the filesystem of {point}, which is not mounted: mount it first (nothing is written on the system disk in its place)")
}

/// The first of [`HOMES`] that `/etc/fstab` mounts at boot and that is not mounted now.
fn fstab_missing(fstab: &str, mountinfo: &str) -> Option<&'static str> {
    let all = mounts(mountinfo);
    HOMES.into_iter().find(|p| {
        !all.iter().any(|m| m.point == *p)
            && fstab.lines().map(str::trim).filter(|l| !l.starts_with('#')).any(|l| {
                let f: Vec<&str> = l.split_whitespace().collect();
                let point = f.get(1).map(|x| if x.len() > 1 { x.trim_end_matches('/') } else { x });
                point == Some(*p) && !f.get(3).is_some_and(|o| o.split(',').any(|o| o == "noauto"))
            })
    })
}

/// What is mounted on [`SYSTEM_VOLUME_DIR`] (btrfs [`home`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MountState {
    /// [`SUBVOLUME`] of the root filesystem, or of the disk of its own.
    Mounted,
    /// Nothing.
    NotMounted,
    /// Something else: why it is not the system volume.
    Wrong(String),
}

/// [`MountState`] from the mount table: the last mount on the folder must be btrfs, of the
/// same filesystem as `/` or as the disk of its own (same device number) and of the
/// subvolume [`SUBVOLUME`].
pub fn mount_state(mountinfo: &str) -> MountState {
    let all = mounts(mountinfo);
    let Some(m) = all.iter().rfind(|m| m.point == SYSTEM_VOLUME_DIR) else {
        return MountState::NotMounted;
    };
    let root = all.iter().rfind(|m| m.point == "/");
    let wrong = |what: &str| {
        MountState::Wrong(format!(
            "{SYSTEM_VOLUME_DIR} is a mount of {what}, not of the subvolume {SUBVOLUME} rynas made: rynas does not write into it"
        ))
    };
    if m.fstype != "btrfs" {
        return wrong(&format!("a {} filesystem", m.fstype));
    }
    if ![root, own_disk(&all)].into_iter().flatten().any(|h| h.dev == m.dev) {
        return wrong("another filesystem");
    }
    if m.root.trim_start_matches('/') != SUBVOLUME {
        return wrong(&format!("the subvolume {}", m.root));
    }
    MountState::Mounted
}

// ---------------------------------------------------------------------------------------------
// folder checks
// ---------------------------------------------------------------------------------------------

/// The folder open as `f` (`what` names it in errors) is a directory owned by `uid`, not
/// writable by group or others.
fn check_open(f: &File, what: &str, uid: u32) -> Result<(), String> {
    let m = f.metadata().map_err(|e| format!("{what}: {e}"))?;
    if !m.is_dir() {
        return Err(format!("{what} is not a folder"));
    }
    if m.uid() != uid {
        return Err(format!(
            "{what} is owned by user {}, not by root: rynas does not use it",
            m.uid()
        ));
    }
    if m.mode() & 0o022 != 0 {
        return Err(format!(
            "{what} is writable by group or others (mode {:o}): rynas does not use it",
            m.mode() & 0o7777
        ));
    }
    Ok(())
}

/// Opens a folder without following a symbolic link (an error names it).
fn open_nofollow(open: std::io::Result<File>, what: &str) -> Result<Option<File>, String> {
    match open {
        Ok(f) => Ok(Some(f)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) if e.raw_os_error() == Some(libc::ELOOP) || e.raw_os_error() == Some(libc::ENOTDIR) => {
            Err(format!("{what} is a symbolic link or a file, not a folder: rynas does not use it"))
        }
        Err(e) => Err(format!("{what}: {e}")),
    }
}

/// The folder has no entries.
fn is_empty(f: &File) -> Result<bool, String> {
    let fd = f.try_clone().map_err(|e| e.to_string())?;
    let path = PathBuf::from(format!("/proc/self/fd/{}", std::os::fd::AsRawFd::as_raw_fd(&fd)));
    let mut d = std::fs::read_dir(&path).map_err(|e| format!("{SYSTEM_VOLUME_DIR}: {e}"))?;
    Ok(d.next().is_none())
}

fn mkdir(path: &Path) -> Result<(), String> {
    std::fs::DirBuilder::new()
        .mode(0o755)
        .create(path)
        .map_err(|e| format!("mkdir {}: {e}", path.display()))?;
    // the umask may have taken bits away
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))
        .map_err(|e| format!("{}: {e}", path.display()))
}

/// `/srv/rynas` below `root`: made (0755) when missing, then checked; its descriptor.
fn ready_parent(root: &Path, uid: u32, log: &dyn Fn(&str)) -> Result<File, String> {
    let p = under(root, PARENT);
    if open_nofollow(ioctl::open_dir(&p), PARENT)?.is_none() {
        if let Some(srv) = p.parent()
            && !srv.is_dir()
        {
            std::fs::create_dir_all(srv).map_err(|e| format!("{}: {e}", srv.display()))?;
        }
        log(&format!("mkdir {PARENT}"));
        mkdir(&p)?;
    }
    let f = open_nofollow(ioctl::open_dir(&p), PARENT)?.ok_or_else(|| format!("{PARENT} is missing"))?;
    check_open(&f, PARENT, uid)?;
    Ok(f)
}

/// The folder inside `parent`, `None` when missing.
fn open_folder(parent: &File) -> Result<Option<File>, String> {
    open_nofollow(ioctl::open_dir_at(parent, "system"), SYSTEM_VOLUME_DIR)
}

fn under(root: &Path, abs: &str) -> PathBuf {
    root.join(abs.trim_start_matches('/'))
}

// ---------------------------------------------------------------------------------------------
// the effects
// ---------------------------------------------------------------------------------------------

/// The effects of [`ensure_with`]: [`HostSysvol`] on the machine, a recording fake in tests.
pub trait SysvolOps {
    /// The tree the folders are below (`/` on the machine).
    fn root(&self) -> &Path;
    /// The owner the folders must have (root on the machine).
    fn owner(&self) -> u32;
    fn mountinfo(&self) -> String;
    /// UUID of the filesystem mounted at `point`.
    fn fs_uuid(&self, point: &str) -> Result<String, String>;
    /// Creates [`SUBVOLUME`] at the top level of `fs_uuid` unless it is there (mode 0755).
    fn ensure_subvolume(&self, fs_uuid: &str, log: &dyn Fn(&str)) -> Result<(), String>;
    fn read_unit(&self) -> Option<String>;
    /// `/etc/fstab`.
    fn fstab(&self) -> String;
    fn write_unit(&self, text: &str) -> Result<(), String>;
    /// Repairs the mode of a unit written 0600 ([`make_readable`]).
    fn unit_readable(&self) -> Result<(), String>;
    fn systemctl(&self, args: &[&str], log: &dyn Fn(&str)) -> Result<(), String>;
}

/// One preparation at a time: two tasks would mount the top level together.
static LOCK: Mutex<()> = Mutex::new(());

/// Makes the system volume's folder ready below `root` and returns its path there.
///
/// `real`: rynasd on the machine (`root` is `/`, not a dry run). Then on a btrfs [`home`] the
/// folder must be (or becomes) the mount of [`SUBVOLUME`], on another one a checked plain
/// folder. A dry or test root gets a plain folder with the same checks (owned by the
/// current user).
pub fn ensure_system_dir(root: &Path, real: bool, log: &dyn Fn(&str)) -> Result<PathBuf, String> {
    let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    if real && root == Path::new("/") {
        return ensure_with(&HostSysvol, log);
    }
    // SAFETY: no arguments, cannot fail
    plain(root, unsafe { libc::geteuid() }, log)
}

/// [`home`] of the machine `ops`. Before anything was made (no unit, no files in the folder)
/// a disk that `/etc/fstab` mounts at [`HOMES`] and that is missing now is an error: the
/// folder would land on the system disk, and hide below that disk when it comes back.
fn home_of(ops: &dyn SysvolOps) -> Result<Home, String> {
    let (mi, unit) = (ops.mountinfo(), ops.read_unit());
    let h = home(&mi, unit.as_deref())?;
    if unit.is_none()
        && h.point != SYSTEM_VOLUME_DIR
        && mount_state(&mi) == MountState::NotMounted
        && let Some(p) = fstab_missing(&ops.fstab(), &mi)
        && !has_files(ops.root())
    {
        return Err(not_mounted(p));
    }
    Ok(h)
}

/// [`home_of`] the running machine.
pub fn host_home() -> Result<Home, String> {
    home_of(&HostSysvol)
}

/// The folder is there below `root` with something in it (an error reading it is left to the
/// checks that follow).
fn has_files(root: &Path) -> bool {
    std::fs::read_dir(under(root, SYSTEM_VOLUME_DIR)).is_ok_and(|mut d| d.next().is_some())
}

/// The folder must be the mount of [`SUBVOLUME`]: a btrfs filesystem holds it. Not on a disk
/// of its own when the folder has files and no unit was ever written: made as a plain folder
/// by a version that looked at the type of `/` only, it stays one.
fn wants_subvolume(ops: &dyn SysvolOps, h: &Home) -> bool {
    if h.point == SYSTEM_VOLUME_DIR {
        // mounted there by hand: refused by [`mount_state`] on a btrfs root, else used
        return root_fstype(&ops.mountinfo()).as_deref() == Some("btrfs");
    }
    h.fstype == "btrfs"
        && !(h.separate()
            && ops.read_unit().is_none()
            && mount_state(&ops.mountinfo()) == MountState::NotMounted
            && has_files(ops.root()))
}

/// A plain folder below `root` (non-btrfs filesystem, dry or test root).
fn plain(root: &Path, uid: u32, log: &dyn Fn(&str)) -> Result<PathBuf, String> {
    let parent = ready_parent(root, uid, log)?;
    let dir = under(root, SYSTEM_VOLUME_DIR);
    let f = match open_folder(&parent)? {
        Some(f) => f,
        None => {
            log(&format!("mkdir {SYSTEM_VOLUME_DIR}"));
            mkdir(&dir)?;
            open_folder(&parent)?.ok_or_else(|| format!("{SYSTEM_VOLUME_DIR} is missing"))?
        }
    };
    check_open(&f, SYSTEM_VOLUME_DIR, uid)?;
    Ok(dir)
}

/// The machine: see the module documentation.
pub fn ensure_with(ops: &dyn SysvolOps, log: &dyn Fn(&str)) -> Result<PathBuf, String> {
    let (root, uid) = (ops.root(), ops.owner());
    let home = home_of(ops)?;
    if !wants_subvolume(ops, &home) {
        return plain(root, uid, log);
    }
    let dir = under(root, SYSTEM_VOLUME_DIR);
    let parent = ready_parent(root, uid, log)?;
    match mount_state(&ops.mountinfo()) {
        MountState::Mounted => {
            // only the journal suffers from it: never a reason to refuse the folder
            if let Err(e) = ops.unit_readable() {
                log(&format!("warning: {e}"));
            }
        }
        MountState::Wrong(why) => return Err(why),
        MountState::NotMounted => {
            // a placeholder may be mounted over, data never
            if let Some(f) = open_folder(&parent)?
                && !is_empty(&f)?
            {
                return Err(format!(
                    "{SYSTEM_VOLUME_DIR} is a plain folder with files in it, not the system volume's subvolume: rynas does not write into it. Move its content away (or into the subvolume {SUBVOLUME}) and try again."
                ));
            }
            let uuid = ops.fs_uuid(&home.point)?;
            if !valid_uuid(&uuid) {
                return Err(format!("unexpected filesystem UUID {uuid:?}"));
            }
            ops.ensure_subvolume(&uuid, log)?;
            let text = unit_text(&uuid, &home.point);
            if ops.read_unit().as_deref() != Some(text.as_str()) {
                log(&format!("writing {UNIT_PATH}"));
                ops.write_unit(&text)?;
            }
            ops.systemctl(&["daemon-reload"], log)?;
            ops.systemctl(&["enable", "--now", UNIT], log)?;
            match mount_state(&ops.mountinfo()) {
                MountState::Mounted => log(&format!("{SYSTEM_VOLUME_DIR} is mounted ({SUBVOLUME})")),
                MountState::Wrong(why) => return Err(why),
                MountState::NotMounted => {
                    return Err(format!(
                        "{UNIT} started but {SYSTEM_VOLUME_DIR} is not mounted: see `journalctl -u {UNIT}`"
                    ));
                }
            }
        }
    }
    let f = open_folder(&parent)?.ok_or_else(|| format!("{SYSTEM_VOLUME_DIR} is missing"))?;
    check_open(&f, SYSTEM_VOLUME_DIR, uid)?;
    Ok(dir)
}

/// Why the system volume's folder cannot be used now, `None` when it can (or when it can
/// be made on first use). Read-only: nothing is created or mounted.
pub fn unavailable(root: &Path, real: bool) -> Option<String> {
    if real && root == Path::new("/") {
        return unavailable_with(&HostSysvol);
    }
    // SAFETY: no arguments, cannot fail
    unavailable_in(root, unsafe { libc::geteuid() }, None)
}

fn unavailable_with(ops: &dyn SysvolOps) -> Option<String> {
    let home = match home_of(ops) {
        Ok(h) => h,
        Err(e) => return Some(e),
    };
    let mi = wants_subvolume(ops, &home).then(|| ops.mountinfo());
    unavailable_in(ops.root(), ops.owner(), mi.as_deref())
}

/// `subvolume`: the mount table, when the folder must be the mount of [`SUBVOLUME`].
fn unavailable_in(root: &Path, uid: u32, subvolume: Option<&str>) -> Option<String> {
    let parent = match open_nofollow(ioctl::open_dir(&under(root, PARENT)), PARENT) {
        Ok(Some(f)) => f,
        Ok(None) => return None,
        Err(e) => return Some(e),
    };
    if let Err(e) = check_open(&parent, PARENT, uid) {
        return Some(e);
    }
    let state = subvolume.map_or(MountState::Mounted, mount_state);
    match (state, open_folder(&parent)) {
        (_, Err(e)) => Some(e),
        (MountState::Wrong(why), _) => Some(why),
        (_, Ok(None)) => None,
        (MountState::NotMounted, Ok(Some(f))) => match is_empty(&f) {
            Ok(true) => check_open(&f, SYSTEM_VOLUME_DIR, uid).err(),
            Ok(false) => Some(format!(
                "{SYSTEM_VOLUME_DIR} is a plain folder with files in it, not the system volume's subvolume: move its content away to use the system volume"
            )),
            Err(e) => Some(e),
        },
        (MountState::Mounted, Ok(Some(f))) => check_open(&f, SYSTEM_VOLUME_DIR, uid).err(),
    }
}

// ---------------------------------------------------------------------------------------------
// the machine
// ---------------------------------------------------------------------------------------------

/// rynasd as root on the machine.
pub struct HostSysvol;

/// `argv` in a transient unit outside rynasd's sandbox ([`rynas_tasks::Outside`]: its seccomp
/// filter has no `mount`, and its mount namespace is its own).
fn outside(argv: &[&str]) -> Cmd {
    rynas_tasks::Outside::new("rynas-system-volume", "rynas: system volume", CMD_TIMEOUT)
        .cmd(argv.iter().copied())
}

/// The `mount` of the top level of `fs_uuid` at [`TOP_DIR`].
pub fn mount_top_argv(fs_uuid: &str) -> Vec<String> {
    vec![
        "mount".into(),
        "-t".into(),
        "btrfs".into(),
        "-o".into(),
        "subvolid=5,noatime".into(),
        format!("/dev/disk/by-uuid/{fs_uuid}"),
        TOP_DIR.into(),
    ]
}

fn run(c: Cmd, log: &dyn Fn(&str)) -> Result<(), String> {
    let shown = c.display();
    log(&format!("$ {shown}"));
    match c.run_blocking() {
        Ok(o) if o.success() => Ok(()),
        Ok(o) => Err(format!("{shown}: exit code {:?}: {}", o.code, o.stderr.trim())),
        Err(e) => Err(format!("{shown}: {e}")),
    }
}

impl HostSysvol {
    /// In the mounted top level: [`SUBVOLUME`] made unless there (refused when something
    /// else has its name).
    fn in_top(&self, log: &dyn Fn(&str)) -> Result<(), String> {
        let top = ioctl::open_dir(Path::new(TOP_DIR)).map_err(|e| format!("{TOP_DIR}: {e}"))?;
        match ioctl::open_dir_at(&top, SUBVOLUME) {
            Ok(f) if ioctl::is_subvolume(&f) => return Ok(()),
            Ok(_) => return Err(format!("{SUBVOLUME} at the top of the filesystem is a folder, not a subvolume")),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("{SUBVOLUME}: {e}")),
        }
        let path = Path::new(TOP_DIR).join(SUBVOLUME);
        run(
            Cmd::new("btrfs")
                .args(["subvolume", "create"])
                .arg(&path)
                .env_clear()
                .timeout(CMD_TIMEOUT),
            log,
        )?;
        let f = ioctl::open_dir_at(&top, SUBVOLUME).map_err(|e| format!("{SUBVOLUME}: {e}"))?;
        f.set_permissions(std::fs::Permissions::from_mode(0o755))
            .map_err(|e| format!("{SUBVOLUME}: {e}"))
    }
}

/// 0644 for a unit that versions up to 0.9.112 wrote 0600 (rynasd's umask): systemd logs a
/// "marked world-inaccessible" line every time it reads one. Any other mode is left alone,
/// a missing file and a link too.
fn make_readable(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    let f = match std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
        .open(path)
    {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound || e.raw_os_error() == Some(libc::ELOOP) => {
            return Ok(());
        }
        Err(e) => return Err(e),
    };
    let m = f.metadata()?;
    if m.is_file() && m.mode() & 0o7777 == 0o600 {
        f.set_permissions(std::fs::Permissions::from_mode(0o644))?;
    }
    Ok(())
}

/// The repair of [`make_readable`] on this machine's unit, for the daemon's start: a system
/// volume already in place may not be asked for again for months.
pub fn repair_unit_mode() -> Result<(), String> {
    make_readable(Path::new(UNIT_PATH)).map_err(|e| format!("{UNIT_PATH}: {e}"))
}

impl SysvolOps for HostSysvol {
    fn root(&self) -> &Path {
        Path::new("/")
    }

    fn owner(&self) -> u32 {
        0
    }

    fn mountinfo(&self) -> String {
        std::fs::read_to_string("/proc/self/mountinfo").unwrap_or_default()
    }

    fn fs_uuid(&self, point: &str) -> Result<String, String> {
        let f = ioctl::open_dir(Path::new(point)).map_err(|e| format!("{point}: {e}"))?;
        ioctl::fs_uuid(&f).map_err(|e| format!("UUID of the filesystem of {point}: {e}"))
    }

    fn fstab(&self) -> String {
        std::fs::read_to_string("/etc/fstab").unwrap_or_default()
    }

    fn ensure_subvolume(&self, fs_uuid: &str, log: &dyn Fn(&str)) -> Result<(), String> {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(TOP_DIR)
            .map_err(|e| format!("{TOP_DIR}: {e}"))?;
        let argv = mount_top_argv(fs_uuid);
        let argv: Vec<&str> = argv.iter().map(String::as_str).collect();
        run(outside(&argv), log)?;
        let made = self.in_top(log);
        let unmounted = run(outside(&["umount", TOP_DIR]), log);
        if unmounted.is_ok()
            && let Err(e) = std::fs::remove_dir(TOP_DIR)
        {
            log(&format!("warning: {TOP_DIR}: {e}"));
        }
        made?;
        unmounted
    }

    fn read_unit(&self) -> Option<String> {
        std::fs::read_to_string(UNIT_PATH).ok()
    }

    fn write_unit(&self, text: &str) -> Result<(), String> {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let tmp = format!("{UNIT_PATH}.rynas-tmp");
        let _ = std::fs::remove_file(&tmp);
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o644)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(&tmp)
            .map_err(|e| format!("{tmp}: {e}"))?;
        // rynasd's UMask=0077 strips the mode given to open
        f.set_permissions(std::fs::Permissions::from_mode(0o644))
            .and_then(|()| f.write_all(text.as_bytes()))
            .and_then(|()| f.sync_all())
            .map_err(|e| format!("{tmp}: {e}"))?;
        std::fs::rename(&tmp, UNIT_PATH).map_err(|e| format!("{UNIT_PATH}: {e}"))
    }

    fn unit_readable(&self) -> Result<(), String> {
        repair_unit_mode()
    }

    fn systemctl(&self, args: &[&str], log: &dyn Fn(&str)) -> Result<(), String> {
        run(
            Cmd::new("systemctl")
                .args(args.iter().copied())
                .env_clear()
                .timeout(CMD_TIMEOUT),
            log,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    const ROOT: &str = "22 1 0:21 /@rootfs / rw - btrfs /dev/md0 rw\n";
    const MOUNTED: &str = "40 22 0:21 /@rynas-system /srv/rynas/system rw - btrfs /dev/md0 rw\n";
    const UUID: &str = "0f1e2d3c-4b5a-6978-8796-a5b4c3d2e1f0";

    #[test]
    fn the_top_level_is_mounted_outside_the_sandbox() {
        let argv = mount_top_argv("0123-abcd");
        let argv: Vec<&str> = argv.iter().map(String::as_str).collect();
        let s = outside(&argv).display();
        assert!(s.starts_with("systemd-run --wait --pipe --collect"), "{s}");
        assert!(s.contains("--unit=rynas-system-volume-"), "{s}");
        assert!(s.ends_with(&format!(
            " -- mount -t btrfs -o subvolid=5,noatime /dev/disk/by-uuid/0123-abcd {TOP_DIR}"
        )), "{s}");
        assert!(outside(&["umount", TOP_DIR]).display().ends_with(&format!(" -- umount {TOP_DIR}")));
    }

    #[test]
    fn the_unit_mounts_the_subvolume_at_boot() {
        let u = unit_text(UUID, "/");
        assert!(u.starts_with(MARKER));
        assert!(u.contains(&format!("What=/dev/disk/by-uuid/{UUID}\n")));
        assert!(u.contains("Where=/srv/rynas/system\n"));
        assert!(u.contains("Type=btrfs\nOptions=subvol=@rynas-system,noatime\n"));
        assert!(u.contains("[Install]\nWantedBy=local-fs.target\n"));
        assert!(valid_uuid(UUID) && !valid_uuid("x") && !valid_uuid("0F1E2D3C-4B5A-6978-8796-A5B4C3D2E1F0"));
        assert!(!valid_uuid("0f1e2d3c-4b5a-6978-8796-a5b4c3d2e1f0\nWhat=/"));
        assert_eq!(
            mount_top_argv(UUID).join(" "),
            format!("mount -t btrfs -o subvolid=5,noatime /dev/disk/by-uuid/{UUID} /run/rynas/system-volume-top")
        );
    }

    #[test]
    fn only_the_subvolume_of_the_root_filesystem_counts() {
        assert_eq!(mount_state(ROOT), MountState::NotMounted);
        assert_eq!(mount_state(&format!("{ROOT}{MOUNTED}")), MountState::Mounted);
        assert_eq!(root_fstype(ROOT).as_deref(), Some("btrfs"));
        for bad in [
            "40 22 0:21 /@other /srv/rynas/system rw - btrfs /dev/md0 rw\n",
            "40 22 0:44 /@rynas-system /srv/rynas/system rw - btrfs /dev/sdb1 rw\n",
            "40 22 8:3 / /srv/rynas/system rw - ext4 /dev/sdc1 rw\n",
            "40 22 0:50 / /srv/rynas/system rw - tmpfs tmpfs rw\n",
        ] {
            assert!(
                matches!(mount_state(&format!("{ROOT}{bad}")), MountState::Wrong(_)),
                "{bad}"
            );
        }
        // the last mount on the folder wins
        let over = format!("{ROOT}{MOUNTED}50 40 0:50 / /srv/rynas/system rw - tmpfs tmpfs rw\n");
        assert!(matches!(mount_state(&over), MountState::Wrong(_)));
    }

    /// Records the effects; `mount` makes the mount table show the subvolume.
    struct Fake {
        root: tempfile::TempDir,
        mountinfo: RefCell<String>,
        unit: RefCell<Option<String>>,
        calls: RefCell<Vec<String>>,
        mounts: bool,
        fstab: String,
        /// The mount table's line once the unit is started.
        mounted: &'static str,
    }

    impl Fake {
        /// A machine with this mount table.
        fn on(mountinfo: &str, mounted: &'static str) -> Self {
            Self { mountinfo: RefCell::new(mountinfo.into()), mounted, ..Self::new(true) }
        }
        fn new(mounts: bool) -> Self {
            Self {
                root: tempfile::tempdir().unwrap(),
                mountinfo: RefCell::new(ROOT.into()),
                unit: RefCell::new(None),
                calls: RefCell::new(Vec::new()),
                mounts,
                fstab: String::new(),
                mounted: MOUNTED,
            }
        }
        fn calls(&self) -> Vec<String> {
            self.calls.borrow().clone()
        }
    }

    impl SysvolOps for Fake {
        fn root(&self) -> &Path {
            self.root.path()
        }
        fn owner(&self) -> u32 {
            unsafe { libc::geteuid() }
        }
        fn mountinfo(&self) -> String {
            self.mountinfo.borrow().clone()
        }
        fn fs_uuid(&self, point: &str) -> Result<String, String> {
            Ok(if point == "/" { UUID } else { SRV_UUID }.into())
        }
        fn fstab(&self) -> String {
            self.fstab.clone()
        }
        fn ensure_subvolume(&self, u: &str, _: &dyn Fn(&str)) -> Result<(), String> {
            self.calls.borrow_mut().push(format!("subvolume {u}"));
            Ok(())
        }
        fn read_unit(&self) -> Option<String> {
            self.unit.borrow().clone()
        }
        fn write_unit(&self, text: &str) -> Result<(), String> {
            self.calls.borrow_mut().push("write unit".into());
            *self.unit.borrow_mut() = Some(text.into());
            Ok(())
        }
        fn unit_readable(&self) -> Result<(), String> {
            make_readable(&self.root.path().join(UNIT))
                .map_err(|e| e.to_string())
        }
        fn systemctl(&self, args: &[&str], _: &dyn Fn(&str)) -> Result<(), String> {
            self.calls.borrow_mut().push(format!("systemctl {}", args.join(" ")));
            if args.contains(&"--now") && self.mounts {
                let dir = under(self.root.path(), SYSTEM_VOLUME_DIR);
                if !dir.exists() {
                    mkdir(&dir).unwrap();
                }
                self.mountinfo.borrow_mut().push_str(self.mounted);
            }
            Ok(())
        }
    }

    #[test]
    fn a_btrfs_root_mounts_the_subvolume_once() {
        let f = Fake::new(true);
        let d = ensure_with(&f, &|_| {}).unwrap();
        assert!(d.ends_with("srv/rynas/system") && d.is_dir());
        assert_eq!(
            f.calls(),
            [
                format!("subvolume {UUID}"),
                "write unit".into(),
                "systemctl daemon-reload".into(),
                format!("systemctl enable --now {UNIT}"),
            ]
        );
        // mounted: nothing more to do
        ensure_with(&f, &|_| {}).unwrap();
        assert_eq!(f.calls().len(), 4);
        let mode = std::fs::metadata(under(f.root(), PARENT)).unwrap().mode() & 0o7777;
        assert_eq!(mode, 0o755);
    }

    #[test]
    fn a_unit_written_0600_is_made_readable_once_mounted() {
        let f = Fake::new(true);
        ensure_with(&f, &|_| {}).unwrap();
        let unit = f.root().join(UNIT);
        std::fs::write(&unit, "x").unwrap();
        let mode = |m: u32| std::fs::set_permissions(&unit, std::fs::Permissions::from_mode(m)).unwrap();
        let now = || std::fs::metadata(&unit).unwrap().mode() & 0o7777;
        mode(0o600);
        ensure_with(&f, &|_| {}).unwrap();
        assert_eq!(now(), 0o644);
        // a mode somebody chose stays
        mode(0o640);
        ensure_with(&f, &|_| {}).unwrap();
        assert_eq!(now(), 0o640);
        // through a link nothing is touched
        mode(0o600);
        let link = f.root().join("link");
        std::os::unix::fs::symlink(&unit, &link).unwrap();
        make_readable(&link).unwrap();
        assert_eq!(now(), 0o600);
    }

    const SRV_UUID: &str = "1f1e2d3c-4b5a-6978-8796-a5b4c3d2e1f0";
    const EXT4: &str = "22 1 8:2 / / rw - ext4 /dev/sda2 rw\n";
    const SRV_BTRFS: &str = "30 22 0:44 / /srv rw - btrfs /dev/sdb1 rw\n";
    const SRV_EXT4: &str = "30 22 8:17 / /srv rw - ext4 /dev/sdb1 rw\n";
    const ON_SRV: &str = "40 30 0:44 /@rynas-system /srv/rynas/system rw - btrfs /dev/sdb1 rw\n";

    fn make_folder(f: &Fake, file: bool) -> PathBuf {
        let dir = under(f.root(), SYSTEM_VOLUME_DIR);
        std::fs::create_dir_all(&dir).unwrap();
        for d in [dir.parent().unwrap(), &dir] {
            std::fs::set_permissions(d, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        if file {
            std::fs::write(dir.join("data"), "x").unwrap();
        }
        dir
    }

    #[test]
    fn the_filesystem_that_holds_the_folder() {
        let h = |mi: &str, unit: Option<&str>| home(mi, unit).map(|h| (h.point, h.fstype));
        let is = |p: &str, t: &str| Ok((p.to_string(), t.to_string()));
        assert_eq!(h(ROOT, None), is("/", "btrfs"));
        assert_eq!(h(EXT4, None), is("/", "ext4"));
        // a disk of its own for /srv, whatever the types; the deepest mount wins
        assert_eq!(h(&format!("{ROOT}{SRV_EXT4}"), None), is("/srv", "ext4"));
        assert_eq!(h(&format!("{EXT4}{SRV_BTRFS}"), None), is("/srv", "btrfs"));
        let deep = format!("{EXT4}{SRV_BTRFS}31 30 8:33 / /srv/rynas rw - xfs /dev/sdc1 rw\n");
        assert_eq!(h(&deep, None), is("/srv/rynas", "xfs"));
        // a subvolume of the system disk is the system disk
        let sub = format!("{ROOT}30 22 0:21 /@srv /srv rw - btrfs /dev/md0 rw\n");
        assert_eq!(h(&sub, None), is("/", "btrfs"));
        // a network filesystem never replaces the root's subvolume; elsewhere it is what it is
        let nfs = "30 22 0:60 / /srv rw - nfs4 h:/x rw\n";
        assert_eq!(h(&format!("{ROOT}{nfs}"), None), is("/", "btrfs"));
        assert_eq!(h(&format!("{EXT4}{nfs}"), None), is("/srv", "nfs4"));
        // made on the system disk before: it stays there, mounted or not
        let both = format!("{ROOT}{SRV_BTRFS}");
        assert_eq!(h(&format!("{both}{MOUNTED}"), None), is("/", "btrfs"));
        assert_eq!(h(&both, Some(&unit_text(UUID, "/"))), is("/", "btrfs"));
        // made on /srv: found there, an error while it is not mounted
        assert_eq!(h(&format!("{both}{ON_SRV}"), None), is("/srv", "btrfs"));
        let unit = unit_text(SRV_UUID, "/srv");
        assert_eq!(h(&both, Some(&unit)), is("/srv", "btrfs"));
        assert!(h(ROOT, Some(&unit)).unwrap_err().contains("not mounted"));
        // a disk mounted on the folder itself
        let own = format!("{EXT4}40 22 8:33 / /srv/rynas/system rw - ext4 /dev/sdc1 rw\n");
        assert_eq!(h(&own, None), is(SYSTEM_VOLUME_DIR, "ext4"));
        assert!(home("", None).is_err());
    }

    #[test]
    fn a_btrfs_disk_at_srv_gets_the_subvolume() {
        for root in [ROOT, EXT4] {
            let f = Fake::on(&format!("{root}{SRV_BTRFS}"), ON_SRV);
            assert_eq!(unavailable_with(&f), None);
            ensure_with(&f, &|_| {}).unwrap();
            assert_eq!(f.calls()[0], format!("subvolume {SRV_UUID}"));
            let unit = f.unit.borrow().clone().unwrap();
            assert!(unit.contains(&format!("What=/dev/disk/by-uuid/{SRV_UUID}\n")), "{unit}");
            assert_eq!(unit_home(&unit), "/srv");
            assert_eq!(unavailable_with(&f), None);
            // the disk does not come up at the next boot: refused, the unit untouched
            *f.mountinfo.borrow_mut() = root.into();
            let n = f.calls().len();
            assert!(ensure_with(&f, &|_| {}).unwrap_err().contains("/srv, which is not mounted"));
            assert!(unavailable_with(&f).is_some());
            assert_eq!(f.calls().len(), n);
        }
    }

    #[test]
    fn another_disk_at_srv_gets_a_plain_folder() {
        for root in [ROOT, EXT4] {
            let f = Fake::on(&format!("{root}{SRV_EXT4}"), "");
            let d = ensure_with(&f, &|_| {}).unwrap();
            assert!(d.is_dir() && f.calls().is_empty());
            assert_eq!(unavailable_with(&f), None);
        }
    }

    #[test]
    fn what_was_made_before_stays_where_it_is() {
        // a plain folder with files on a btrfs /srv
        let f = Fake::on(&format!("{EXT4}{SRV_BTRFS}"), ON_SRV);
        make_folder(&f, true);
        assert_eq!(unavailable_with(&f), None);
        ensure_with(&f, &|_| {}).unwrap();
        assert!(f.calls().is_empty());
        // the subvolume of the system disk, its unit stopped: mounted again from there
        let f = Fake::on(&format!("{ROOT}{SRV_BTRFS}"), MOUNTED);
        *f.unit.borrow_mut() = Some(unit_text(UUID, "/"));
        ensure_with(&f, &|_| {}).unwrap();
        assert_eq!(f.calls()[0], format!("subvolume {UUID}"));
        assert!(!f.calls().contains(&"write unit".to_string()));
    }

    #[test]
    fn a_missing_disk_of_fstab_is_not_replaced_by_the_system_disk() {
        for root in [ROOT, EXT4] {
            let mut f = Fake::on(root, MOUNTED);
            f.fstab = "# /srv\nUUID=x / ext4 defaults 0 1\nUUID=y /srv/ ext4 defaults,nofail 0 2\n".into();
            assert!(ensure_with(&f, &|_| {}).unwrap_err().contains("/srv, which is not mounted"));
            assert!(unavailable_with(&f).is_some());
            assert!(!under(f.root(), PARENT).exists() && f.calls().is_empty());
        }
        // mounted by hand only: not expected; data already in the folder: used as before
        let mut f = Fake::on(EXT4, "");
        f.fstab = "UUID=y /srv ext4 noauto 0 2\n".into();
        ensure_with(&f, &|_| {}).unwrap();
        let mut f = Fake::on(EXT4, "");
        f.fstab = "UUID=y /srv ext4 defaults 0 2\n".into();
        make_folder(&f, true);
        ensure_with(&f, &|_| {}).unwrap();
    }

    #[test]
    fn an_empty_placeholder_is_mounted_over_a_folder_with_files_is_refused() {
        let f = Fake::new(true);
        let dir = under(f.root(), SYSTEM_VOLUME_DIR);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::set_permissions(dir.parent().unwrap(), std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        // the unit is there already, unchanged: not written again
        *f.unit.borrow_mut() = Some(unit_text(UUID, "/"));
        ensure_with(&f, &|_| {}).unwrap();
        assert!(!f.calls().contains(&"write unit".to_string()));

        let f = Fake::new(true);
        let dir = under(f.root(), SYSTEM_VOLUME_DIR);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::set_permissions(dir.parent().unwrap(), std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::write(dir.join("data"), "x").unwrap();
        let e = ensure_with(&f, &|_| {}).unwrap_err();
        assert!(e.contains("plain folder with files"), "{e}");
        assert!(f.calls().is_empty());
    }

    #[test]
    fn a_mount_that_does_not_come_up_or_a_wrong_mount_is_an_error() {
        let f = Fake::new(false);
        let e = ensure_with(&f, &|_| {}).unwrap_err();
        assert!(e.contains("is not mounted"), "{e}");
        let f = Fake::new(true);
        *f.mountinfo.borrow_mut() =
            format!("{ROOT}40 22 8:3 / /srv/rynas/system rw - ext4 /dev/sdc1 rw\n");
        assert!(ensure_with(&f, &|_| {}).unwrap_err().contains("not of the subvolume"));
        assert!(f.calls().is_empty());
    }

    #[test]
    fn symbolic_links_and_writable_folders_are_refused() {
        // /srv/rynas a link to elsewhere
        let t = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(t.path().join("srv")).unwrap();
        std::fs::create_dir_all(t.path().join("elsewhere")).unwrap();
        std::os::unix::fs::symlink(t.path().join("elsewhere"), t.path().join("srv/rynas")).unwrap();
        let e = ensure_system_dir(t.path(), false, &|_| {}).unwrap_err();
        assert!(e.contains("symbolic link"), "{e}");
        assert!(unavailable(t.path(), false).is_some_and(|e| e.contains("symbolic link")));
        // the folder a link to /
        let t = tempfile::tempdir().unwrap();
        ensure_system_dir(t.path(), false, &|_| {}).unwrap();
        let dir = under(t.path(), SYSTEM_VOLUME_DIR);
        std::fs::remove_dir(&dir).unwrap();
        std::os::unix::fs::symlink("/", &dir).unwrap();
        assert!(ensure_system_dir(t.path(), false, &|_| {}).unwrap_err().contains("symbolic link"));
        assert!(unavailable(t.path(), false).is_some());
        // a folder writable by others, not made by rynas: refused, not changed
        let t = tempfile::tempdir().unwrap();
        ensure_system_dir(t.path(), false, &|_| {}).unwrap();
        std::fs::set_permissions(dir_of(&t), std::fs::Permissions::from_mode(0o777)).unwrap();
        assert!(ensure_system_dir(t.path(), false, &|_| {}).unwrap_err().contains("writable"));
        assert_eq!(std::fs::metadata(dir_of(&t)).unwrap().mode() & 0o777, 0o777);
        // a plain folder is made once, with mode 0755
        let t = tempfile::tempdir().unwrap();
        assert!(unavailable(t.path(), false).is_none());
        let d = ensure_system_dir(t.path(), false, &|_| {}).unwrap();
        assert_eq!(std::fs::metadata(&d).unwrap().mode() & 0o7777, 0o755);
        assert_eq!(ensure_system_dir(t.path(), false, &|_| {}).unwrap(), d);
        assert!(unavailable(t.path(), false).is_none());
    }

    fn dir_of(t: &tempfile::TempDir) -> PathBuf {
        under(t.path(), SYSTEM_VOLUME_DIR)
    }
}
