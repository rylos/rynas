//! PC backup, receive side (D-PCBACKUP phase 2, `docs/research/pc-backup.md` §10): folders
//! where Linux PCs push btrbk snapshots over SSH. Administrators only.
//!
//! - `GET /v1/pc-backups/setup`: account, filter, host name, sshd port, btrfs volumes and
//!   what stops PCs from sending (no sshd, `AllowUsers`/`AllowGroups`, no sudo or btrfs, no
//!   filter).
//! - `GET /v1/pc-backups/targets`: every device with its freshness and snapshot counts;
//!   `POST` (202, task `pcbackup.create`): a new subvolume folder, or `adopt` an existing folder
//!   of received snapshots (nothing inside is touched; only the folder's owner and mode).
//! - `POST /v1/pc-backups/plan/adopt`: what a folder holds (read only).
//! - `GET|PUT|DELETE /v1/pc-backups/targets/{device}`: detail with every snapshot; settings
//!   (key, alert, delete rules: task `pcbackup.update`); remove (task `pcbackup.remove`: the
//!   key goes, the folder and its snapshots stay).
//! - `POST /v1/pc-backups/targets/{device}/usage` (task `pcbackup.usage`; `…/sizes` the
//!   same): the space of the folder and of every snapshot by [`rynas_btrfs::pcspace`], one
//!   task per device at idle priority, cancellable, with a line per pair of snapshots
//!   compared. Each pair is kept in the record as it ends (`Stored.measure_progress`, a
//!   [`rynas_btrfs::pcspace::Checkpoint`]) and each line's numbers as the line is done, so a
//!   stop, a failure or a restart never compares a pair again; the figures people see come
//!   only from a measure of every line. A snapshot deleted or received while it runs is no
//!   error: the folder is listed again and the measure goes on (a few times, then it ends in
//!   part). A device measured before is measured again when an agent backup run is over
//!   (after its last receive and its retention pass), only where it changed. The running
//!   task and the last failure are in `PcTarget::measure`.
//! - `GET /v1/pc-backups/targets/{device}/browse?snapshot=&path=`: a folder inside a received
//!   snapshot (descriptor walk, symlinks shown never followed);
//!   `POST …/copy-out` (task `pcbackup.copy_out`): a file or folder copied into a NAS folder.
//!
//! The system side is behind [`ReceiveHost`]: the machine ([`HostReceive`]: `useradd`, the
//! account's `authorized_keys`, `/etc/sudoers.d/rynas-pcbackup` checked by `visudo -c`,
//! `btrfs subvolume create`, ioctls) or memory ([`MemoryReceive`], `--dry-system` and tests).
//! Each key line is `restrict,command="rynas-btrbk-filter --device … --root … [rules]"`: the
//! filter ([`rynas_btrfs::receive_filter`]) is the only thing a PC can run. This module never
//! edits sshd's configuration: the SSH service ([`crate::ssh`]) owns it, and when only listed
//! accounts may log in its `AllowGroups` always has the account's group
//! ([`rynas_api_types::ssh::SSH_BASE_GROUPS`]), so the `AllowUsers`/`AllowGroups` check below
//! passes.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::rejection::JsonRejection;
use axum::extract::{Path as UrlPath, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use rynas_api_types::notify::{NotifyCategory, NotifySeverity, english_plural};
use rynas_api_types::pcagent::{LEGACY_BOOT_DIR, LEGACY_FILE_MAX, LegacyFile, RestoreBtrfsListing, RestoreLegacy};
use rynas_api_types::pcbackup::*;
use rynas_api_types::snapshots::{Retention, SnapshotEntry, SnapshotListing};
use rynas_api_types::{TaskStarted, error_codes};
use rynas_btrfs::receive::{self, Entry};
use rynas_notify::Notifier;
use rynas_notify::event::{code, field, firing, resolved};
use rynas_tasks::Cmd;
use serde::{Deserialize, Serialize};

use crate::ops::{Error, Ops, Res, user};
use crate::roles::AdminPolicy;

const DAY_MS: u64 = 86_400_000;
const SUDOERS: &str = "/etc/sudoers.d/rynas-pcbackup";
/// The account's home: root-owned, so the account cannot change its own keys.
const HOME: &str = "/var/lib/rynas-pcbackup";
/// Who starts the measure that follows a new backup (task list, notifications).
const MEASURE_USER: &str = "rynas";
/// Most distinct extents one comparison of two snapshots holds (8 bytes each in a full
/// walk, about 64 in the candidate map): past it the measure says so instead of guessing.
const SPACE_MAX_EXTENTS: usize = 1 << 23;

/// One volume-wide extent measure at a time in rynasd: a PC's space measure and a Space scan
/// each hold extent sets and candidate lists (hundreds of MB on a big PC) in the daemon's own
/// memory budget, and both start right after a nightly backup; side by side they pushed
/// rynasd into GBs of swap for up to an hour, with every thread throttled (the UI's too).
static MEASURE_TURN: Mutex<()> = Mutex::new(());

/// A turn of [`MEASURE_TURN`], held until dropped; [`MeasureTurn::free`] holds none (hosts
/// without the real disks, in tests).
pub struct MeasureTurn {
    _held: Option<std::sync::MutexGuard<'static, ()>>,
}

impl MeasureTurn {
    pub fn free() -> Self {
        MeasureTurn { _held: None }
    }

    /// Waits for the turn (blocking: a look every second while another measure runs, one
    /// line in `log` the first time); `None` when `cancelled` says so meanwhile.
    pub fn wait(cancelled: &dyn Fn() -> bool, log: &dyn Fn(&str)) -> Option<Self> {
        let mut said = false;
        loop {
            match MEASURE_TURN.try_lock() {
                Ok(g) => return Some(MeasureTurn { _held: Some(g) }),
                // the lock guards no data, only the order: a measure that panicked leaves nothing broken
                Err(std::sync::TryLockError::Poisoned(p)) => return Some(MeasureTurn { _held: Some(p.into_inner()) }),
                Err(std::sync::TryLockError::WouldBlock) => {}
            }
            if cancelled() {
                return None;
            }
            if !said {
                log("another space measure is running (Space or a PC's): this one starts when it ends");
                said = true;
            }
            std::thread::sleep(Duration::from_secs(1));
        }
    }
}

/// The calling thread reads the disk only when nobody else does (I/O class idle) and gets
/// the CPU last (nice 19): measuring a PC's space never slows the shares down.
fn background_priority() {
    // SAFETY: plain syscalls on the calling thread, no memory passed
    unsafe {
        // ioprio_set(IOPRIO_WHO_PROCESS, 0 = this thread, IOPRIO_CLASS_IDLE << 13)
        libc::syscall(libc::SYS_ioprio_set, 1, 0, 3 << 13);
        // per thread on Linux: the thread id as the "process"
        libc::setpriority(libc::PRIO_PROCESS, libc::gettid() as libc::id_t, 19);
    }
}

// ------------------------------------------------------------------ the system side

/// Facts about this machine for the setup card.
#[derive(Debug, Clone, Default)]
pub struct HostFacts {
    pub sshd: bool,
    /// `sshd -T` output (or sshd_config) when readable.
    pub sshd_config: String,
    pub sudo: bool,
    /// Path of btrfs, when installed.
    pub btrfs: Option<String>,
    pub filter: bool,
    /// btrfs mount points that can hold folders.
    pub volumes: Vec<String>,
}

/// What a folder holds: `None` when it does not exist.
pub type Scan = Option<(bool, Vec<Entry>, u32)>;

pub trait ReceiveHost: Send + Sync {
    fn facts(&self) -> HostFacts;
    /// The account, its home and the sudoers file with the lines of these device folders;
    /// idempotent. Returns log lines.
    fn ensure_account(&self, btrfs: &str, roots: &[String]) -> Result<Vec<String>, String>;
    /// The last device went: the sudoers file, the keys, the home and the account go too.
    fn remove_account(&self) -> Result<Vec<String>, String>;
    /// A removed device's folder: back to `root:root` when its group is the account's (the
    /// snapshots stay; no stale gid a later group could inherit).
    fn release_folder(&self, path: &Path) -> Result<(), String>;
    /// (uid, gid, mode) of the folder itself, not following a symlink.
    fn folder_meta(&self, path: &Path) -> Option<(u32, u32, u32)>;
    /// The account group's gid, when it exists.
    fn account_gid(&self) -> Option<u32>;
    /// User and group names of ids, when known.
    fn names(&self, uid: u32, gid: u32) -> (Option<String>, Option<String>);
    /// The home folders of the users of this machine.
    fn home_dirs(&self) -> Vec<String>;
    fn write_keys(&self, content: &str) -> Result<(), String>;
    /// A new subvolume folder (parents made as needed): `0750 root:<account>`, or with
    /// `agent` (fed by `rynas-agent` over HTTPS, no SSH account) `0700 root:root`.
    fn create_folder(&self, path: &Path, agent: bool) -> Result<(), String>;
    /// An existing folder: only its own owner group and mode change (as `create_folder`).
    fn prepare_adopted(&self, path: &Path, agent: bool) -> Result<(), String>;
    /// `btrfs receive` of the (decompressed) send stream `input` for `device`, chrooted in the
    /// staging folder `<folder>/.incoming/<staging>/` of the locked folder, in a transient
    /// unit that can write only in the folder and does not see the `hidden` folders (the
    /// other PCs'). Memory uses the stream's own subvolume name. Blocking; returns when the
    /// receive has ended.
    fn receive(&self, device: &str, lock: &FolderLock, staging: &str, hidden: &[String], input: &mut dyn std::io::Read) -> Result<(), String>;
    /// Makes the empty staging folder `<folder>/.incoming/<staging>/` (`0700 root`).
    fn make_staging(&self, lock: &FolderLock, staging: &str) -> Result<(), String>;
    /// Everything directly in `<folder>/.incoming/<staging>/` (subvolume facts for the
    /// subvolumes, `None` for anything else).
    fn staged(&self, lock: &FolderLock, staging: &str) -> Result<Vec<Entry>, String>;
    /// Moves the received read-only subvolume `.incoming/<staging>/<name>` to `<folder>/<name>`
    /// (never replacing; the read-only flag is lifted only for the move: a read-only folder
    /// cannot change parent).
    fn adopt_staged(&self, lock: &FolderLock, staging: &str, name: &str) -> Result<(), String>;
    /// Removes `<folder>/.incoming` with whatever an earlier or failed receive left there
    /// (subvolumes deleted, files and folders removed without following links).
    fn clear_staging(&self, lock: &FolderLock) -> Result<(), String>;
    /// (is a subvolume, snapshot entries, other entries).
    fn scan(&self, path: &Path) -> Result<Scan, String>;
    fn browse(&self, snapshot: &Path, rel: &str) -> Result<(Vec<SnapshotEntry>, bool), Error>;
    fn copy_out(
        &self,
        snapshot: &Path,
        rel: &str,
        dest: &Path,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<String, String>;
    /// Free and total bytes of the filesystem holding `path`.
    fn space(&self, path: &Path) -> Option<(u64, u64)>;
    /// (referenced, exclusive) bytes of each snapshot by name, live from the volume's quota
    /// groups; `None` when quotas are off, simple quotas, or marked inconsistent.
    fn quota_sizes(&self, root: &Path, entries: &[Entry]) -> Option<BTreeMap<String, (u64, u64)>>;
    /// The size of each subvolume's tree by id (`bytes_used` of its root item: what a full
    /// tree search reads); ids it cannot read are left out. One small search each.
    fn tree_sizes(&self, root: &Path, ids: &[u64]) -> BTreeMap<u64, u64>;
    /// The space of one line of snapshots ([`rynas_btrfs::pcspace::measure_resumable`]) at
    /// idle priority: only the pairs of neighbours not measured before, a pair finished in
    /// `cp` taken as it is and one stopped there going on from its cursor; `hooks` hears of
    /// each pair and of every change of `cp` worth writing down. `walk` false refuses full
    /// tree searches. Blocking; `stop` cancels.
    fn measure_line(
        &self,
        line: &[rynas_btrfs::pcspace::Snap],
        walk: bool,
        stop: &(dyn Fn() -> bool + Sync),
        progress: &(dyn Fn(&str) + Sync),
        cp: &mut rynas_btrfs::pcspace::Checkpoint,
        hooks: &mut (dyn rynas_btrfs::pcspace::Hooks + Send),
    ) -> Result<rynas_btrfs::pcspace::LineSpace, rynas_btrfs::extents::WalkError>;
    /// Waits for the turn of the volume-wide extent measures ([`MeasureTurn::wait`]); `None`
    /// when `cancelled` says so meanwhile. Never waits by default.
    fn measure_turn(&self, _cancelled: &dyn Fn() -> bool, _log: &dyn Fn(&str)) -> Option<MeasureTurn> {
        Some(MeasureTurn::free())
    }
    /// `/.rynas/manifest.json` inside snapshot `name` of `root`: `Ok(None)` when it is not
    /// there; refused when bigger than [`MANIFEST_MAX`] or not a regular file.
    fn read_manifest(&self, root: &Path, name: &str) -> Result<Option<Vec<u8>>, String>;
    /// A receive holds the folder's lock now (the filter's one-receive-per-device lock).
    fn receiving(&self, root: &Path) -> bool;
    /// Takes the folder's lock (no receive can start meanwhile) after checking the folder
    /// from `/` without symlinks; `Ok(None)` when a receive holds it.
    fn lock(&self, root: &Path) -> Result<Option<FolderLock>, String>;
    /// Deletes snapshot `name` directly inside the locked folder.
    fn delete_snapshot(&self, lock: &FolderLock, name: &str) -> Result<(), String>;
    /// Takes the folder's lock **shared** after the same check as [`ReceiveHost::lock`]: a
    /// restore's send only reads, and while it runs no receive or retention pass (they take
    /// it exclusively) can start; `Ok(None)` when one holds it now.
    fn lock_shared(&self, root: &Path) -> Result<Option<FolderLock>, String>;
    /// `btrfs send <folder>/<name>` (the raw full stream) into `out`, for a bare-metal
    /// restore: a complete read-only received subvolume directly in the locked folder. Runs
    /// in a transient unit that can only read and does not see the `hidden` folders
    /// ([`send_unit_properties`]); stops (and the unit with it) as soon as `out` fails or
    /// `stop` says so.
    fn send(&self, device: &str, lock: &FolderLock, name: &str, hidden: &[String], out: &mut dyn std::io::Write, stop: &dyn Fn() -> bool) -> Result<(), String>;
    /// What an older restore script left in root snapshot `name` without a manifest
    /// (descriptor walk, no symlink followed, each file at most [`LEGACY_FILE_MAX`]).
    fn read_legacy(&self, root: &Path, name: &str) -> Result<RestoreLegacy, String>;
}

/// Prefix of the transient unit of a restore's send (`<prefix>-<device>.service`).
pub const SEND_UNIT: &str = "rynas-pcsend";

/// The sandbox of a restore's `btrfs send`: it only reads. The whole system read-only, the
/// other device folders inaccessible, no network, no device, only the capabilities of the
/// send ioctl (`CAP_SYS_ADMIN`) and of reading folders of other owners on the way
/// (`CAP_DAC_READ_SEARCH`), capped CPU, memory and tasks, idle-ish I/O. No `PrivateTmp`: a
/// folder below `/tmp` would vanish (tests on loop images).
pub fn send_unit_properties(hidden: &[String]) -> Vec<String> {
    let mut p = base_unit_properties(hidden);
    p.extend(
        [
            "ProtectHome=read-only",
            "CapabilityBoundingSet=CAP_SYS_ADMIN CAP_DAC_READ_SEARCH",
            "SystemCallFilter=@system-service",
            "RestrictSUIDSGID=yes",
            "MemoryMax=256M",
            "TasksMax=8",
        ]
        .iter()
        .map(|s| s.to_string()),
    );
    p
}

/// What every confined btrfs unit of the PC backup has (the agent PCs' receive, a restore's
/// send): the whole system read-only, the other device folders (`hidden`) inaccessible, no
/// network, IPC or device, no new privileges, the kernel's knobs out of reach, capped CPU,
/// idle-ish I/O, at most 48 h (a first full send over a slow link takes long).
fn base_unit_properties(hidden: &[String]) -> Vec<String> {
    let mut p: Vec<String> = [
        "ProtectSystem=strict",
        "PrivateNetwork=yes",
        "PrivateIPC=yes",
        "NoNewPrivileges=yes",
        "RestrictAddressFamilies=AF_UNIX",
        "SystemCallArchitectures=native",
        "DevicePolicy=closed",
        "ProtectKernelModules=yes",
        "ProtectKernelTunables=yes",
        "ProtectKernelLogs=yes",
        "ProtectControlGroups=yes",
        "ProtectClock=yes",
        "ProtectHostname=yes",
        "RestrictNamespaces=yes",
        "RestrictRealtime=yes",
        "LockPersonality=yes",
        "MemoryDenyWriteExecute=yes",
        "UMask=0077",
        "CPUQuota=100%",
        "Nice=10",
        "IOSchedulingClass=best-effort",
        "IOSchedulingPriority=7",
        "RuntimeMaxSec=172800",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    // `-`: a folder that is not there is no error
    p.extend(hidden.iter().map(|h| format!("InaccessiblePaths=-{h}")));
    p
}

/// `systemd-run --wait --pipe` of `argv` in the transient unit `unit` with `props`, the
/// environment cleared; stdout and stderr piped, stdin as `stdin` says.
fn confined(unit: &str, desc: &str, props: &[String], argv: &[&std::ffi::OsStr], stdin: std::process::Stdio) -> std::process::Command {
    use std::process::{Command, Stdio};
    let mut c = Command::new("systemd-run");
    c.args(["--wait", "--pipe", "--collect", "--quiet", "--service-type=exec"]).arg(format!("--unit={unit}")).arg(format!("--description={desc}"));
    for p in props {
        c.arg(format!("--property={p}"));
    }
    c.arg("--").args(argv);
    c.env_clear().env("PATH", "/usr/sbin:/usr/bin:/sbin:/bin").env("LC_ALL", "C").stdin(stdin).stdout(Stdio::piped()).stderr(Stdio::piped());
    c
}

/// The first 16 KiB of the child's stderr, read in a thread (the rest drained): join it
/// for the error text.
fn stderr_tail(child: &mut std::process::Child) -> std::thread::JoinHandle<String> {
    use std::io::Read as _;
    let err = child.stderr.take();
    std::thread::spawn(move || {
        let Some(mut err) = err else { return String::new() };
        let mut s = Vec::new();
        let _ = (&mut err).take(16 << 10).read_to_end(&mut s);
        let _ = std::io::copy(&mut err, &mut std::io::sink());
        String::from_utf8_lossy(&s).into_owned()
    })
}

/// The last line of a btrfs tool's stderr worth showing (not its progress chatter).
fn last_line(text: &str) -> String {
    text.lines().rfind(|l| !l.trim().is_empty() && !l.starts_with("At ") && !l.starts_with("Chroot to ")).unwrap_or("").trim().to_string()
}

/// `std::io::copy` with 1 MiB reads and writes (fewer, larger writes into a pipe).
fn copy_big(input: &mut dyn std::io::Read, out: &mut dyn std::io::Write) -> std::io::Result<u64> {
    let mut buf = vec![0u8; 1 << 20];
    let mut total = 0u64;
    loop {
        let n = match input.read(&mut buf) {
            Ok(0) => return Ok(total),
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        out.write_all(&buf[..n])?;
        total += n as u64;
    }
}

/// A received snapshot fit to be sent: a read-only subvolume with a received UUID, directly
/// in the folder (`dir`), its name a snapshot name.
fn sendable(dir: &std::fs::File, name: &str) -> Result<(), String> {
    if name.contains('/') || rynas_btrfs::name::split_snapshot_name(name).is_none() {
        return Err(format!("{name}: not a snapshot name"));
    }
    let sub = rynas_btrfs::ioctl::open_dir_at(dir, name).map_err(|e| format!("{name}: {e}"))?;
    if !rynas_btrfs::ioctl::is_subvolume(&sub) {
        return Err(format!("{name}: not a subvolume"));
    }
    let i = rynas_btrfs::ioctl::subvol_info(&sub).map_err(|e| format!("{name}: {e}"))?;
    if !i.readonly || i.received_uuid.is_none() {
        return Err(format!("{name}: not a complete received snapshot"));
    }
    Ok(())
}

/// What [`read_at`] found.
enum SmallFile {
    Missing,
    /// There, but a symlink, not a regular file, or bigger than allowed.
    Refused(String),
    Data(Vec<u8>),
}

/// A regular file `name` in `dir`, never through a symlink, never blocking on a FIFO, at
/// most `max` bytes.
fn read_at(dir: &std::fs::File, name: &str, max: usize) -> Result<SmallFile, String> {
    use std::io::Read;
    use std::os::fd::{AsRawFd, FromRawFd};
    let c = std::ffi::CString::new(name).map_err(|e| e.to_string())?;
    // SAFETY: openat(2) on a directory descriptor with a C name; never follows a final
    // symlink, never blocks on a FIFO
    let fd = unsafe {
        libc::openat(dir.as_raw_fd(), c.as_ptr(), libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC | libc::O_NOCTTY)
    };
    if fd < 0 {
        let e = std::io::Error::last_os_error();
        return match e.raw_os_error() {
            Some(libc::ENOENT) | Some(libc::ENOTDIR) => Ok(SmallFile::Missing),
            Some(libc::ELOOP) => Ok(SmallFile::Refused(format!("{name}: a symlink"))),
            _ => Err(format!("{name}: {e}")),
        };
    }
    // SAFETY: a descriptor we just opened and own
    let f = unsafe { std::fs::File::from_raw_fd(fd) };
    let m = f.metadata().map_err(|e| e.to_string())?;
    if !m.is_file() || m.len() > max as u64 {
        return Ok(SmallFile::Refused(format!("{name}: not a regular file of at most {max} bytes")));
    }
    let mut buf = Vec::with_capacity(m.len() as usize);
    f.take(max as u64 + 1).read_to_end(&mut buf).map_err(|e| e.to_string())?;
    Ok(if buf.len() <= max { SmallFile::Data(buf) } else { SmallFile::Refused(format!("{name}: bigger than {max} bytes")) })
}

/// [`read_at`], anything but a fitting regular file being `None`.
fn read_small_at(dir: &std::fs::File, name: &str, max: usize) -> Result<Option<Vec<u8>>, String> {
    Ok(match read_at(dir, name, max)? {
        SmallFile::Data(b) => Some(b),
        SmallFile::Missing | SmallFile::Refused(_) => None,
    })
}

/// Text from a file of the PC (control characters but tab and newline dropped).
fn legacy_text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).chars().filter(|c| !c.is_control() || *c == '\n' || *c == '\t').collect()
}

/// `sfdisk --dump` output of a GPT disk: a `label: gpt` line and partition lines.
pub fn looks_like_sfdisk_dump(text: &str) -> bool {
    let label = text.lines().any(|l| l.trim().replace(' ', "") == "label:gpt");
    let parts = text.lines().any(|l| l.contains(": start=") || l.contains(":start="));
    label && parts
}

/// Largest manifest read from a snapshot.
pub const MANIFEST_MAX: u64 = 1 << 20;

/// Longest display string kept from a manifest (model, serial, paths, file names).
pub const SHOWN_MAX: usize = 256;

/// Prefix of the transient unit of an agent PC's receive (`<prefix>-<device>.service`).
pub const RECEIVE_UNIT: &str = "rynas-pcreceive";

/// Staging folder inside a device folder: every receive lands in a fresh empty folder below
/// it and moves into the device folder only once checked.
pub const STAGING_DIR: &str = ".incoming";

/// Why an agent folder must be a subvolume: inside the receive unit the folder is a bind
/// mount (`ReadWritePaths`), `btrfs receive` resolves parents relative to that mount's
/// subvolume, and with a plain folder it finds none (checked on a loop btrfs).
const AGENT_NOT_SUBVOLUME: &str =
    "the folder is not a btrfs subvolume: rynas-agent's incremental receives need one (make a new folder from rynas, or turn this one into a subvolume)";

/// The capabilities of an agent PC's receive, one per line: subvolume ioctls, chroot,
/// owners, modes on others' files, set-id bits kept across a write (`CAP_FSETID`), others'
/// read-only folders (`CAP_DAC_OVERRIDE`), device nodes. `CAP_DAC_READ_SEARCH` is not needed
/// (checked on a loop: same result without it).
const RECEIVE_CAPS: &[&str] = &[
    "CAP_SYS_ADMIN",
    "CAP_SYS_CHROOT",
    "CAP_CHOWN",
    "CAP_FOWNER",
    "CAP_FSETID",
    "CAP_DAC_OVERRIDE",
    "CAP_MKNOD",
    // file capabilities (`security.capability`, e.g. newgidmap, ping): without it a real
    // system's root snapshot fails with EPERM (seen on Arch in the B4 VMs)
    "CAP_SETFCAP",
];

/// The sandbox of an agent PC's `btrfs receive` (`docs/research/pc-backup.md` §11.9).
///
/// - `--chroot` into the receive's own empty staging folder (`<root>/.incoming/<random>/`):
///   every path of the stream, and every symlink a later command follows, stays there. The
///   other snapshots of the PC are not reachable by path.
/// - What the chroot does not cover: `btrfs receive` opens the mount holding its target
///   *before* it chroots, looks the parent of an incremental stream (and any clone source)
///   up by UUID across the whole filesystem, and opens it through that descriptor. In this
///   unit that mount is the bind mount `ReadWritePaths` makes of the device folder, and
///   btrfs-progs refuses a parent outside that mount's subvolume ("parent subvol is not
///   reachable from inside the root subvol"; 7.3 says the same of clone sources). That
///   limit holds only because the folder is a subvolume and its own mount here (an agent
///   folder must be one, [`AGENT_NOT_SUBVOLUME`]); it is not a promise of btrfs. So the
///   stream guard ([`rynas_btrfs::send_stream`]) admits only the announced parent and the
///   subvolume itself as sources, rynasd checks the received subvolume's `parent_uuid`
///   afterwards, and `hidden` (the other device folders) is made inaccessible in the unit.
/// - `ReadWritePaths` is the device folder, not only the staging folder: a clone needs its
///   source and target on the same mount (`FICLONERANGE` refuses across bind mounts), and
///   the parent lives in the device folder. The rest of the system is read-only.
/// - No network, no device can be opened (`DevicePolicy=closed` with `DeviceAllow=… m`: a
///   stream may create device nodes, as system snapshots hold them, but a write into one is
///   refused by the kernel), the capabilities a receive needs (subvolume ioctls, owners, modes,
///   set-id bits, device nodes, the chroot), the system-service syscalls plus
///   `chroot`/`mknod`; no `RestrictSUIDSGID` (system snapshots carry set-id files). CPU,
///   memory and tasks capped. No `PrivateTmp`/`PrivateDevices`: a folder below `/tmp` would
///   vanish behind the first, and the second removes `CAP_MKNOD`.
///
/// Checked on a loop btrfs (btrfs-progs 7.3, kernel 7.3) with this set: full and incremental
/// receives with clones, a parent and a clone source in another folder refused, a plain
/// folder unable to find its parents, a device node created but not writable.
pub fn receive_unit_properties(root: &str, hidden: &[String]) -> Vec<String> {
    let mut p = base_unit_properties(hidden);
    p.extend([
        format!("ReadWritePaths={root}"),
        format!("CapabilityBoundingSet={}", RECEIVE_CAPS.join(" ")),
        "SystemCallFilter=@system-service chroot mknod mknodat".into(),
        // device nodes may be created (overlayfs whiteouts, container root filesystems) but
        // never opened: a block node written to would be a disk of the NAS
        "DeviceAllow=char-* m".into(),
        "DeviceAllow=block-* m".into(),
        "ProtectProc=invisible".into(),
        "ProcSubset=pid".into(),
        "MemoryMax=512M".into(),
        "TasksMax=16".into(),
    ]);
    p
}

/// The device folder, opened and locked; the lock goes with it.
pub struct FolderLock {
    pub path: PathBuf,
    /// `None` in memory.
    pub dir: Option<std::fs::File>,
}

/// The device folder checked from `/` without symlinks (and still the same folder at its
/// path), then `flock(op | LOCK_NB)` on it; `Ok(None)` when somebody holds it.
fn lock_with(root: &Path, op: libc::c_int) -> Result<Option<FolderLock>, String> {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::MetadataExt;
    let dir = rynas_btrfs::receive_filter::verify_root(&root.to_string_lossy())?;
    // the path still names the folder that was checked (nothing swapped in since)
    let (a, b) = (dir.metadata().map_err(|e| e.to_string())?, std::fs::symlink_metadata(root).map_err(|e| e.to_string())?);
    if (a.dev(), a.ino()) != (b.dev(), b.ino()) {
        return Err(format!("{}: changed while it was checked", root.display()));
    }
    // SAFETY: flock(2) on our own descriptor; the lock goes when `dir` closes
    if unsafe { libc::flock(dir.as_raw_fd(), op | libc::LOCK_NB) } != 0 {
        return Ok(None);
    }
    Ok(Some(FolderLock { path: root.to_path_buf(), dir: Some(dir) }))
}

/// The machine.
pub struct HostReceive;

fn cmd_ok(c: Cmd) -> Result<String, String> {
    let shown = c.display();
    let o = c.run_blocking().map_err(|e| format!("{shown}: {e}"))?;
    if o.success() {
        Ok(o.stdout)
    } else {
        Err(format!("{shown}: {}", o.stderr.trim()))
    }
}

fn btrfs_mounts(mountinfo: &str) -> Vec<String> {
    let mut v: Vec<String> = mountinfo
        .lines()
        .filter_map(|l| {
            let (pre, post) = l.split_once(" - ")?;
            let fstype = post.split_whitespace().next()?;
            let mp = pre.split_whitespace().nth(4)?.replace("\\040", " ");
            (fstype == "btrfs"
                && mp != "/"
                && !["/boot", "/var", "/usr", "/home", "/root", "/srv/.snapshots", "/.snapshots"]
                    .iter()
                    .any(|s| mp == *s || mp.starts_with(&format!("{s}/")))
                && receive::valid_path(&format!("{mp}/x")).is_ok())
            .then_some(mp)
        })
        .collect();
    v.sort();
    v.dedup();
    // the system volume's folder too when it is on btrfs, last (D-ROOTVOL)
    if crate::places::system_home(mountinfo).is_some_and(|h| h.fstype == "btrfs") {
        v.retain(|m| m != rynas_api_types::storage::SYSTEM_VOLUME_DIR);
        v.push(rynas_api_types::storage::SYSTEM_VOLUME_DIR.into());
    }
    v
}

impl ReceiveHost for HostReceive {
    fn facts(&self) -> HostFacts {
        // installed and running (the SSH service page can turn it off)
        let sshd_bin = rynas_btrfs::receive_filter::locate("sshd").is_some()
            && Cmd::new("systemctl")
                .args(["is-active", "--quiet", rynas_services::ssh::SERVICE, rynas_services::ssh::SOCKET])
                .timeout(Duration::from_secs(5))
                .run_blocking()
                .is_ok_and(|o| o.success());
        let sshd_config = Cmd::new("sshd")
            .arg("-T")
            .env_clear()
            .timeout(Duration::from_secs(5))
            .run_blocking()
            .ok()
            .filter(|o| o.success())
            .map(|o| o.stdout)
            .or_else(|| std::fs::read_to_string("/etc/ssh/sshd_config").ok())
            .unwrap_or_default();
        HostFacts {
            sshd: sshd_bin,
            sshd_config,
            sudo: rynas_btrfs::receive_filter::locate("sudo").is_some(),
            btrfs: rynas_btrfs::receive_filter::locate("btrfs").map(|p| p.display().to_string()),
            filter: Path::new(FILTER).is_file(),
            volumes: btrfs_mounts(&std::fs::read_to_string("/proc/self/mountinfo").unwrap_or_default()),
        }
    }

    fn ensure_account(&self, btrfs: &str, roots: &[String]) -> Result<Vec<String>, String> {
        let mut log = Vec::new();
        let exists = Cmd::new("getent")
            .args(["passwd", ACCOUNT])
            .run_blocking()
            .is_ok_and(|o| o.success());
        if !exists {
            // a shell is needed: sshd runs the forced command through it
            cmd_ok(Cmd::new("useradd").args([
                "--system", "--user-group", "--home-dir", HOME, "--no-create-home",
                "--shell", "/bin/sh", "--comment", "rynas PC backup (btrbk receive)", ACCOUNT,
            ]))?;
            // no password login ever
            cmd_ok(Cmd::new("usermod").args(["--lock", ACCOUNT]))?;
            log.push(format!("account {ACCOUNT} created"));
        }
        let ssh = Path::new(HOME).join(".ssh");
        std::fs::create_dir_all(&ssh).map_err(|e| format!("{}: {e}", ssh.display()))?;
        for d in [Path::new(HOME), ssh.as_path()] {
            set_mode(d, 0o755)?;
            std::os::unix::fs::chown(d, Some(0), Some(0)).map_err(|e| format!("{}: {e}", d.display()))?;
        }
        let roots: Vec<&str> = roots.iter().map(String::as_str).collect();
        let text = receive::sudoers(btrfs, &roots);
        let tmp = format!("{SUDOERS}.rynas-new");
        write_file(Path::new(&tmp), &text, 0o440)?;
        if let Err(e) = cmd_ok(Cmd::new("visudo").args(["-c", "-q", "-f", &tmp])) {
            let _ = std::fs::remove_file(&tmp);
            return Err(format!("sudoers check failed: {e}"));
        }
        std::fs::rename(&tmp, SUDOERS).map_err(|e| format!("{SUDOERS}: {e}"))?;
        log.push(format!("{SUDOERS} written (btrfs at {btrfs}, {} folders)", roots.len()));
        Ok(log)
    }

    fn remove_account(&self) -> Result<Vec<String>, String> {
        let mut log = Vec::new();
        for f in [SUDOERS.to_string(), format!("{SUDOERS}.rynas-new")] {
            match std::fs::remove_file(&f) {
                Ok(()) => log.push(format!("{f} removed")),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(format!("{f}: {e}")),
            }
        }
        if Path::new(HOME).exists() {
            std::fs::remove_dir_all(HOME).map_err(|e| format!("{HOME}: {e}"))?;
            log.push(format!("{HOME} removed (keys)"));
        }
        let exists = Cmd::new("getent")
            .args(["passwd", ACCOUNT])
            .run_blocking()
            .is_ok_and(|o| o.success());
        if exists {
            cmd_ok(Cmd::new("userdel").arg(ACCOUNT))?;
            log.push(format!("account {ACCOUNT} removed"));
        }
        if Cmd::new("getent").args(["group", ACCOUNT]).run_blocking().is_ok_and(|o| o.success()) {
            let _ = cmd_ok(Cmd::new("groupdel").arg(ACCOUNT));
        }
        Ok(log)
    }

    fn release_folder(&self, path: &Path) -> Result<(), String> {
        let (Some(gid), Some((_, fgid, _))) = (self.account_gid(), self.folder_meta(path)) else {
            return Ok(());
        };
        if fgid != gid {
            return Ok(());
        }
        let dir = rynas_btrfs::ioctl::open_dir(path).map_err(|e| format!("{}: {e}", path.display()))?;
        std::os::unix::fs::fchown(&dir, Some(0), Some(0)).map_err(|e| format!("{}: {e}", path.display()))
    }

    fn folder_meta(&self, path: &Path) -> Option<(u32, u32, u32)> {
        use std::os::unix::fs::MetadataExt;
        let m = std::fs::symlink_metadata(path).ok().filter(|m| m.is_dir())?;
        Some((m.uid(), m.gid(), m.mode() & 0o7777))
    }

    fn account_gid(&self) -> Option<u32> {
        Cmd::new("getent")
            .args(["group", ACCOUNT])
            .run_blocking()
            .ok()
            .filter(|o| o.success())
            .and_then(|o| o.stdout.split(':').nth(2).and_then(|g| g.trim().parse::<u32>().ok()))
    }

    fn names(&self, uid: u32, gid: u32) -> (Option<String>, Option<String>) {
        let name = |db: &str, id: u32| {
            Cmd::new("getent")
                .args([db, &id.to_string()])
                .run_blocking()
                .ok()
                .filter(|o| o.success())
                .and_then(|o| o.stdout.split(':').next().map(|n| n.trim().to_string()))
                .filter(|n| !n.is_empty())
        };
        (name("passwd", uid), name("group", gid))
    }

    fn home_dirs(&self) -> Vec<String> {
        std::fs::read_to_string("/etc/passwd")
            .unwrap_or_default()
            .lines()
            .filter_map(|l| l.split(':').nth(5).map(str::to_string))
            .filter(|h| h.len() > 1)
            .collect()
    }

    fn write_keys(&self, content: &str) -> Result<(), String> {
        write_file(&Path::new(HOME).join(".ssh/authorized_keys"), content, 0o644)
    }

    fn create_folder(&self, path: &Path, agent: bool) -> Result<(), String> {
        // in the system volume: its folder made ready and checked first (D-ROOTVOL)
        if crate::places::in_system_dir(&path.to_string_lossy()) {
            crate::places::ensure_system_dir(Path::new("/"), true, &|m| {
                tracing::info!("system volume: {m}")
            })?;
        }
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
        }
        cmd_ok(Cmd::new("btrfs").args(["subvolume", "create"]).arg(path))?;
        self.prepare_adopted(path, agent)
    }

    fn prepare_adopted(&self, path: &Path, agent: bool) -> Result<(), String> {
        use std::os::unix::fs::PermissionsExt;
        let (gid, mode) = if agent {
            (0, 0o700)
        } else {
            (self.account_gid().ok_or_else(|| format!("group {ACCOUNT} not found"))?, 0o750)
        };
        // on the descriptor: a symlink swapped in for the folder is not followed
        let dir = rynas_btrfs::ioctl::open_dir(path).map_err(|e| format!("{}: {e}", path.display()))?;
        if agent && !rynas_btrfs::ioctl::is_subvolume(&dir) {
            return Err(format!("{}: {AGENT_NOT_SUBVOLUME}", path.display()));
        }
        std::os::unix::fs::fchown(&dir, Some(0), Some(gid)).map_err(|e| format!("{}: {e}", path.display()))?;
        dir.set_permissions(std::fs::Permissions::from_mode(mode))
            .map_err(|e| format!("{}: {e}", path.display()))
    }

    fn receive(&self, device: &str, lock: &FolderLock, staging: &str, hidden: &[String], input: &mut dyn std::io::Read) -> Result<(), String> {
        use std::process::Stdio;
        if !valid_device(device) {
            return Err(format!("{device}: not a device name"));
        }
        let btrfs = rynas_btrfs::receive_filter::locate("btrfs").ok_or("btrfs-progs is not installed")?;
        if !lock.dir.as_ref().is_some_and(rynas_btrfs::ioctl::is_subvolume) {
            return Err(AGENT_NOT_SUBVOLUME.into());
        }
        let root = lock.path.to_string_lossy().into_owned();
        let into = format!("{root}/{STAGING_DIR}/{staging}");
        // the folder came through verify_root (no symlink on the way, not inside a received
        // snapshot) and valid_path (no spaces or quotes: safe as a unit property value); the
        // staging name is rynasd's own (hex)
        receive::valid_path(&root)?;
        receive::valid_path(&into)?;
        let hidden: Vec<String> = hidden
            .iter()
            .filter(|h| receive::valid_path(h).is_ok() && !within(&root, h) && !within(h, &root))
            .cloned()
            .collect();
        // one name per device: systemd refuses a second unit while one still runs (even when
        // rynasd restarted and lost the folder lock meanwhile); -e: stop at the end command
        // (the guard lets nothing follow it anyway)
        let target = format!("{into}/");
        let argv: [&std::ffi::OsStr; 5] = [btrfs.as_os_str(), "receive".as_ref(), "-e".as_ref(), "--chroot".as_ref(), target.as_ref()];
        let mut c = confined(&format!("{RECEIVE_UNIT}-{device}"), &format!("rynas: receive of PC {device}"), &receive_unit_properties(&root, &hidden), &argv, Stdio::piped());
        c.stdout(Stdio::null());
        let mut child = c.spawn().map_err(|e| format!("systemd-run: {e}"))?;
        let errs = stderr_tail(&mut child);
        let mut stdin = child.stdin.take().ok_or("no stdin")?;
        // 1 MiB pipe and 1 MiB writes (std::io::copy moves 8 KiB at a time)
        rynas_btrfs::readahead::grow_pipe(std::os::fd::AsRawFd::as_raw_fd(&stdin), 1 << 20);
        let copied = copy_big(input, &mut stdin);
        // end of stream (or the stream broke: a short stream makes the receive fail)
        drop(stdin);
        let status = child.wait().map_err(|e| e.to_string())?;
        let last = last_line(&errs.join().unwrap_or_default());
        match copied {
            // the input failed first: that is the cause
            Err(e) if e.kind() != std::io::ErrorKind::BrokenPipe => Err(format!("the stream broke off: {e}")),
            _ if status.success() => Ok(()),
            _ => Err(if last.is_empty() { format!("btrfs receive failed ({status})") } else { format!("btrfs receive: {last}") }),
        }
    }

    fn make_staging(&self, lock: &FolderLock, staging: &str) -> Result<(), String> {
        let dir = lock.dir.as_ref().ok_or("folder not open")?;
        let top = mkdir_open(dir, STAGING_DIR)?;
        mkdir_open(&top, staging).map(|_| ())
    }

    fn staged(&self, lock: &FolderLock, staging: &str) -> Result<Vec<Entry>, String> {
        use std::os::fd::AsRawFd;
        let dir = lock.dir.as_ref().ok_or("folder not open")?;
        let top = rynas_btrfs::ioctl::open_dir_at(dir, STAGING_DIR).map_err(|e| format!("{STAGING_DIR}: {e}"))?;
        let st = rynas_btrfs::ioctl::open_dir_at(&top, staging).map_err(|e| format!("{staging}: {e}"))?;
        let mut out = Vec::new();
        for e in std::fs::read_dir(format!("/proc/self/fd/{}", st.as_raw_fd())).map_err(|e| e.to_string())? {
            let e = e.map_err(|e| e.to_string())?;
            let name = e.file_name().to_string_lossy().into_owned();
            let info = e
                .file_name()
                .to_str()
                .and_then(|n| rynas_btrfs::ioctl::open_dir_at(&st, n).ok())
                .filter(rynas_btrfs::ioctl::is_subvolume)
                .and_then(|f| rynas_btrfs::ioctl::subvol_info(&f).ok());
            out.push(Entry { name, info });
        }
        Ok(out)
    }

    fn adopt_staged(&self, lock: &FolderLock, staging: &str, name: &str) -> Result<(), String> {
        use rynas_btrfs::ioctl;
        let dir = lock.dir.as_ref().ok_or("folder not open")?;
        let top = ioctl::open_dir_at(dir, STAGING_DIR).map_err(|e| format!("{STAGING_DIR}: {e}"))?;
        let st = ioctl::open_dir_at(&top, staging).map_err(|e| format!("{staging}: {e}"))?;
        let sub = ioctl::open_dir_at(&st, name).map_err(|e| format!("{name}: {e}"))?;
        if !ioctl::is_subvolume(&sub) {
            return Err(format!("{name}: not a subvolume"));
        }
        ioctl::set_readonly(&sub, false).map_err(|e| format!("{name}: {e}"))?;
        let moved = ioctl::rename_noreplace_at(&st, name, dir, name).map_err(|e| format!("moving {name}: {e}"));
        // read-only again wherever it is now (the same subvolume, by descriptor)
        let ro = ioctl::set_readonly(&sub, true).map_err(|e| format!("{name}: {e}"));
        moved.and(ro)
    }

    fn clear_staging(&self, lock: &FolderLock) -> Result<(), String> {
        let dir = lock.dir.as_ref().ok_or("folder not open")?;
        remove_tree_at(dir, STAGING_DIR, 0)
    }

    fn scan(&self, path: &Path) -> Result<Scan, String> {
        let dir = match rynas_btrfs::ioctl::open_dir(path) {
            Ok(d) => d,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(format!("{}: {e}", path.display())),
        };
        if !rynas_btrfs::ioctl::is_btrfs(&dir) {
            return Err(format!("{}: not on a btrfs volume", path.display()));
        }
        let sub = rynas_btrfs::ioctl::is_subvolume(&dir);
        let (entries, other) = receive::scan_dir(path).map_err(|e| format!("{}: {e}", path.display()))?;
        Ok(Some((sub, entries, other)))
    }

    fn browse(&self, snapshot: &Path, rel: &str) -> Result<(Vec<SnapshotEntry>, bool), Error> {
        let item = rynas_btrfs::browse::resolve(snapshot, rel)?;
        Ok(rynas_btrfs::browse::list(&item)?)
    }

    fn copy_out(
        &self,
        snapshot: &Path,
        rel: &str,
        dest: &Path,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<String, String> {
        let now = (rynas_tasks::now_ms() / 1000) as i64;
        let r = rynas_btrfs::restore::restore_foreign(snapshot, dest, rel, now, cancelled)
            .map_err(|e| e.to_string())?;
        Ok(format!(
            "copied to {}/{}: {} files, {} folders, {} bytes",
            dest.display(),
            r.restored_to,
            r.files,
            r.dirs,
            r.bytes
        ))
    }

    fn space(&self, path: &Path) -> Option<(u64, u64)> {
        use std::os::unix::ffi::OsStrExt;
        let c = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
        // SAFETY: statvfs(3) fills the struct; the path is a valid C string
        let mut s: libc::statvfs = unsafe { std::mem::zeroed() };
        if unsafe { libc::statvfs(c.as_ptr(), &mut s) } != 0 {
            return None;
        }
        let f = s.f_frsize as u64;
        Some((s.f_bavail as u64 * f, s.f_blocks as u64 * f))
    }

    fn quota_sizes(&self, root: &Path, entries: &[Entry]) -> Option<BTreeMap<String, (u64, u64)>> {
        // the quota tree shows up in sysfs while quotas are on: two small reads per snapshot,
        // no walk and no btrfs command
        let dir = rynas_btrfs::ioctl::open_dir(root).ok()?;
        let base = Path::new("/sys/fs/btrfs").join(rynas_btrfs::ioctl::fs_uuid(&dir).ok()?).join("qgroups");
        let read = |p: PathBuf| std::fs::read_to_string(p).ok().map(|s| s.trim().to_string());
        // simple quotas charge extents to their first owner: not what deleting frees
        if !base.is_dir() || read(base.join("mode")).as_deref() == Some("squota") {
            return None;
        }
        if read(base.join("inconsistent")).as_deref() == Some("1") {
            return None;
        }
        let mut out = BTreeMap::new();
        for e in entries {
            let Some(info) = e.info.as_ref().filter(|i| i.root_id > 0) else { continue };
            let q = base.join(format!("0_{}", info.root_id));
            let num = |f: &str| read(q.join(f)).and_then(|s| s.parse::<u64>().ok());
            if let (Some(r), Some(x)) = (num("referenced"), num("exclusive")) {
                out.insert(e.name.clone(), (r, x));
            }
        }
        Some(out)
    }

    fn tree_sizes(&self, root: &Path, ids: &[u64]) -> BTreeMap<u64, u64> {
        let Ok(dir) = rynas_btrfs::ioctl::open_dir(root) else { return BTreeMap::new() };
        ids.iter().filter_map(|&id| rynas_btrfs::extents::subvolume_tree_bytes(&dir, id).ok().flatten().map(|b| (id, b))).collect()
    }

    fn measure_line(
        &self,
        line: &[rynas_btrfs::pcspace::Snap],
        walk: bool,
        stop: &(dyn Fn() -> bool + Sync),
        progress: &(dyn Fn(&str) + Sync),
        cp: &mut rynas_btrfs::pcspace::Checkpoint,
        hooks: &mut (dyn rynas_btrfs::pcspace::Hooks + Send),
    ) -> Result<rynas_btrfs::pcspace::LineSpace, rynas_btrfs::extents::WalkError> {
        // a thread of its own: the idle I/O class and the lowest CPU priority stay on it (a
        // blocking pool thread would keep them for the next job)
        std::thread::scope(|sc| {
            sc.spawn(|| {
                background_priority();
                let lim = rynas_btrfs::extents::Limits { max_ranges: 0, max_extents: SPACE_MAX_EXTENTS, stop, progress };
                rynas_btrfs::pcspace::measure_line_resumable(line, &lim, walk, true, cp, hooks)
            })
            .join()
            .map_err(|_| rynas_btrfs::extents::WalkError::Io("the measure stopped unexpectedly".into()))?
        })
    }

    fn measure_turn(&self, cancelled: &dyn Fn() -> bool, log: &dyn Fn(&str)) -> Option<MeasureTurn> {
        MeasureTurn::wait(cancelled, log)
    }

    fn read_manifest(&self, root: &Path, name: &str) -> Result<Option<Vec<u8>>, String> {
        use rynas_btrfs::ioctl::{open_dir, open_dir_at};
        let gone = |e: &std::io::Error| e.kind() == std::io::ErrorKind::NotFound;
        let snap = open_dir_at(&open_dir(root).map_err(|e| e.to_string())?, name).map_err(|e| format!("{name}: {e}"))?;
        let dot = match open_dir_at(&snap, ".rynas") {
            Ok(d) => d,
            Err(e) if gone(&e) => return Ok(None),
            Err(e) => return Err(format!("{name}/.rynas: {e}")),
        };
        match read_at(&dot, "manifest.json", MANIFEST_MAX as usize)? {
            SmallFile::Data(b) => Ok(Some(b)),
            SmallFile::Missing => Ok(None),
            SmallFile::Refused(why) => Err(format!("{name}/.rynas/{why}")),
        }
    }

    fn receiving(&self, root: &Path) -> bool {
        use std::os::fd::AsRawFd;
        let Ok(dir) = rynas_btrfs::ioctl::open_dir(root) else { return false };
        // SAFETY: flock(2) on our own descriptor; a shared lock is refused while the filter
        // holds its exclusive one, and goes when `dir` closes
        unsafe { libc::flock(dir.as_raw_fd(), libc::LOCK_SH | libc::LOCK_NB) != 0 }
    }

    fn lock(&self, root: &Path) -> Result<Option<FolderLock>, String> {
        // the same lock the filter takes per receive
        lock_with(root, libc::LOCK_EX)
    }

    fn delete_snapshot(&self, lock: &FolderLock, name: &str) -> Result<(), String> {
        let dir = lock.dir.as_ref().ok_or("folder not open")?;
        if name.contains('/') || rynas_btrfs::name::split_snapshot_name(name).is_none() {
            return Err(format!("{name}: not a snapshot name"));
        }
        // only a subvolume directly inside the checked folder
        let sub = rynas_btrfs::ioctl::open_dir_at(dir, name).map_err(|e| format!("{name}: {e}"))?;
        if !rynas_btrfs::ioctl::is_subvolume(&sub) {
            return Err(format!("{name}: not a subvolume"));
        }
        drop(sub);
        rynas_btrfs::ioctl::destroy_subvolume(dir, name).map_err(|e| format!("deleting {name}: {e}"))
    }

    fn lock_shared(&self, root: &Path) -> Result<Option<FolderLock>, String> {
        // shared: a receive or a retention pass (exclusive) cannot start while a send reads
        lock_with(root, libc::LOCK_SH)
    }

    fn send(&self, device: &str, lock: &FolderLock, name: &str, hidden: &[String], out: &mut dyn std::io::Write, stop: &dyn Fn() -> bool) -> Result<(), String> {
        use std::io::Read as _;
        use std::process::{Command, Stdio};
        if !valid_device(device) {
            return Err(format!("{device}: not a device name"));
        }
        let btrfs = rynas_btrfs::receive_filter::locate("btrfs").ok_or("btrfs-progs is not installed")?;
        let dir = lock.dir.as_ref().ok_or("folder not open")?;
        sendable(dir, name)?;
        let root = lock.path.to_string_lossy().into_owned();
        let snap = format!("{root}/{name}");
        receive::valid_path(&snap)?;
        let hidden: Vec<String> = hidden
            .iter()
            .filter(|h| receive::valid_path(h).is_ok() && !within(&root, h) && !within(h, &root))
            .cloned()
            .collect();
        // a name of its own per send: a retry right after a cancelled one does not meet the
        // old unit still stopping (one send per PC is SendSlot's rule, not the unit name's)
        let unit = format!("{SEND_UNIT}-{device}-{}", staging_name()?);
        let mut argv: Vec<&std::ffi::OsStr> = vec![btrfs.as_os_str(), "send".as_ref(), "-q".as_ref()];
        // v1 (what every btrfs receive reads, and what the agent's own guard takes)
        if send_knows_proto(&btrfs) {
            argv.extend([std::ffi::OsStr::new("--proto"), std::ffi::OsStr::new("1")]);
        }
        argv.push(snap.as_ref());
        let mut child = confined(&unit, &format!("rynas: restore send of PC {device}"), &send_unit_properties(&hidden), &argv, Stdio::null())
            .spawn()
            .map_err(|e| format!("systemd-run: {e}"))?;
        let errs = stderr_tail(&mut child);
        let mut stdout = child.stdout.take().ok_or("no stdout")?;
        let mut buf = vec![0u8; 1 << 20];
        let copied: Result<(), String> = loop {
            if stop() {
                break Err("cancelled".into());
            }
            match stdout.read(&mut buf) {
                Ok(0) => break Ok(()),
                Ok(n) => {
                    if let Err(e) = out.write_all(&buf[..n]) {
                        break Err(format!("the client went away: {e}"));
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) => break Err(format!("reading btrfs send: {e}")),
            }
        };
        if copied.is_err() {
            // the unit and the process go: a cancelled restore leaves nothing running
            let _ = Command::new("systemctl").args(["stop", "--no-block", &format!("{unit}.service")]).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).status();
            let _ = child.kill();
        }
        drop(stdout);
        let status = child.wait().map_err(|e| e.to_string())?;
        let last = last_line(&errs.join().unwrap_or_default());
        copied?;
        out.flush().map_err(|e| format!("the client went away: {e}"))?;
        if status.success() {
            Ok(())
        } else {
            Err(if last.is_empty() { format!("btrfs send failed ({status})") } else { format!("btrfs send: {last}") })
        }
    }

    fn read_legacy(&self, root: &Path, name: &str) -> Result<RestoreLegacy, String> {
        use std::os::fd::AsRawFd;
        use rynas_btrfs::ioctl::{open_dir, open_dir_at};
        let gone = |e: &std::io::Error| matches!(e.raw_os_error(), Some(libc::ENOENT) | Some(libc::ELOOP) | Some(libc::ENOTDIR));
        let snap = open_dir_at(&open_dir(root).map_err(|e| e.to_string())?, name).map_err(|e| format!("{name}: {e}"))?;
        let mut out = RestoreLegacy { snapshot: name.to_string(), ..Default::default() };
        if let Ok(etc) = open_dir_at(&snap, "etc") {
            out.fstab = read_small_at(&etc, "fstab", LEGACY_FILE_MAX)?.map(|b| legacy_text(&b));
            out.os_release = read_small_at(&etc, "os-release", LEGACY_FILE_MAX)?.map(|b| legacy_text(&b));
        }
        if out.os_release.is_none()
            && let Ok(lib) = open_dir_at(&snap, "usr").and_then(|u| open_dir_at(&u, "lib"))
        {
            out.os_release = read_small_at(&lib, "os-release", LEGACY_FILE_MAX)?.map(|b| legacy_text(&b));
        }
        let bb = match open_dir_at(&snap, LEGACY_BOOT_DIR) {
            Ok(d) => d,
            Err(e) if gone(&e) => return Ok(out),
            Err(e) => return Err(format!("{name}/{LEGACY_BOOT_DIR}: {e}")),
        };
        let mut names: Vec<String> = std::fs::read_dir(format!("/proc/self/fd/{}", bb.as_raw_fd()))
            .map_err(|e| e.to_string())?
            .flatten()
            .filter_map(|e| e.file_name().into_string().ok())
            .filter(|n| n.len() <= 128 && !n.starts_with('.'))
            .collect();
        names.sort();
        for n in names.iter().take(256) {
            if n.ends_with("_post") {
                if open_dir_at(&bb, n).is_ok() && out.boot_backups.len() < 64 {
                    out.boot_backups.push(n.clone());
                }
                continue;
            }
            if out.partition_dumps.len() < 8
                && let Some(b) = read_small_at(&bb, n, LEGACY_FILE_MAX)?
            {
                let text = legacy_text(&b);
                if looks_like_sfdisk_dump(&text) {
                    out.partition_dumps.push(LegacyFile { name: n.clone(), text });
                }
            }
        }
        Ok(out)
    }
}

/// `btrfs send --help` lists `--proto` (btrfs-progs 5.19 and later).
fn send_knows_proto(btrfs: &Path) -> bool {
    static KNOWS: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *KNOWS.get_or_init(|| {
        std::process::Command::new(btrfs)
            .args(["send", "--help"])
            .stdin(std::process::Stdio::null())
            .output()
            .is_ok_and(|o| String::from_utf8_lossy(&o.stdout).contains("--proto") || String::from_utf8_lossy(&o.stderr).contains("--proto"))
    })
}

/// `name` inside `dir` as a folder of root, `0700`: made when missing, refused when it is
/// anything else (a symlink, a file, another owner).
fn mkdir_open(dir: &std::fs::File, name: &str) -> Result<std::fs::File, String> {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::MetadataExt;
    let c = std::ffi::CString::new(name).map_err(|e| e.to_string())?;
    // SAFETY: valid descriptor and C string
    if unsafe { libc::mkdirat(dir.as_raw_fd(), c.as_ptr(), 0o700) } != 0 {
        let e = std::io::Error::last_os_error();
        if e.kind() != std::io::ErrorKind::AlreadyExists {
            return Err(format!("{name}: {e}"));
        }
    }
    let f = rynas_btrfs::ioctl::open_dir_at(dir, name).map_err(|e| format!("{name}: {e}"))?;
    let m = f.metadata().map_err(|e| format!("{name}: {e}"))?;
    if m.uid() != 0 || m.mode() & 0o077 != 0 {
        return Err(format!("{name}: not a 0700 folder of root"));
    }
    Ok(f)
}

/// Deepest folder level [`remove_tree_at`] goes down to.
const REMOVE_DEPTH: usize = 64;

fn remove_tree_at(dir: &std::fs::File, name: &str, depth: usize) -> Result<(), String> {
    let c = std::ffi::CString::new(name).map_err(|e| e.to_string())?;
    remove_tree_c(dir, &c, depth)
}

fn remove_tree_c(dir: &std::fs::File, c: &std::ffi::CStr, depth: usize) -> Result<(), String> {
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::os::unix::ffi::OsStrExt;
    let shown = c.to_string_lossy().into_owned();
    let unlink = |flags: libc::c_int| -> Result<(), String> {
        // SAFETY: valid descriptor and C string
        if unsafe { libc::unlinkat(dir.as_raw_fd(), c.as_ptr(), flags) } != 0 {
            let e = std::io::Error::last_os_error();
            if e.kind() != std::io::ErrorKind::NotFound {
                return Err(format!("{shown}: {e}"));
            }
        }
        Ok(())
    };
    // SAFETY: valid descriptor and C string
    let fd = unsafe { libc::openat(dir.as_raw_fd(), c.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC) };
    if fd < 0 {
        let e = std::io::Error::last_os_error();
        return if e.kind() == std::io::ErrorKind::NotFound {
            Ok(())
        } else {
            // a symlink (ELOOP), a file (ENOTDIR), a device node, a socket
            unlink(0)
        };
    }
    // SAFETY: a descriptor we own
    let sub = unsafe { std::fs::File::from_raw_fd(fd) };
    if rynas_btrfs::ioctl::is_subvolume(&sub) {
        drop(sub);
        let name = c.to_str().map_err(|_| format!("{shown}: a subvolume whose name is not UTF-8"))?;
        return rynas_btrfs::ioctl::destroy_subvolume(dir, name).map_err(|e| format!("deleting {shown}: {e}"));
    }
    if depth >= REMOVE_DEPTH {
        return Err(format!("{shown}: folders nested deeper than {REMOVE_DEPTH} levels"));
    }
    let names: Vec<std::ffi::CString> = std::fs::read_dir(format!("/proc/self/fd/{}", sub.as_raw_fd()))
        .map_err(|e| format!("{shown}: {e}"))?
        .flatten()
        .filter_map(|e| std::ffi::CString::new(e.file_name().as_bytes()).ok())
        .collect();
    let mut first_err = None;
    for n in names {
        if let Err(e) = remove_tree_c(&sub, &n, depth + 1) {
            first_err.get_or_insert(e);
        }
    }
    if let Some(e) = first_err {
        return Err(e);
    }
    unlink(libc::AT_REMOVEDIR)
}

fn set_mode(p: &Path, mode: u32) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(p, std::fs::Permissions::from_mode(mode))
        .map_err(|e| format!("{}: {e}", p.display()))
}

/// Written next to the file, then renamed over it.
fn write_file(p: &Path, text: &str, mode: u32) -> Result<(), String> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let tmp = p.with_extension("rynas-tmp");
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(mode)
        .open(&tmp)
        .map_err(|e| format!("{}: {e}", tmp.display()))?;
    f.write_all(text.as_bytes())
        .and_then(|()| f.sync_all())
        .map_err(|e| format!("{}: {e}", tmp.display()))?;
    set_mode(&tmp, mode)?;
    std::fs::rename(&tmp, p).map_err(|e| format!("{}: {e}", p.display()))
}

/// Memory (`--dry-system`, tests): folders and their snapshots, the keys file, the account.
#[derive(Default)]
pub struct MemoryReceive {
    pub folders: Mutex<BTreeMap<PathBuf, (bool, Vec<Entry>)>>,
    pub keys: Mutex<String>,
    pub account: Mutex<bool>,
    pub facts: Mutex<HostFacts>,
    pub copies: Mutex<Vec<String>>,
    /// The folders of the last sudoers file written (`None`: no account).
    pub sudo_roots: Mutex<Option<Vec<String>>>,
    /// (uid, gid, mode) of folders; missing: already `root:<account> 0750`.
    pub meta: Mutex<BTreeMap<PathBuf, (u32, u32, u32)>>,
    pub homes: Mutex<Vec<String>>,
    pub released: Mutex<Vec<PathBuf>>,
    /// (free, total) of every folder (`None`: unknown).
    pub space: Mutex<Option<(u64, u64)>>,
    /// Quota sizes by snapshot name (`None`: quotas off).
    pub quota: Mutex<Option<BTreeMap<String, (u64, u64)>>>,
    /// Snapshots measured, in order.
    pub measured: Mutex<Vec<PathBuf>>,
    /// Manifests by snapshot path.
    pub manifests: Mutex<BTreeMap<PathBuf, Vec<u8>>>,
    /// A receive holds the lock of these folders.
    pub busy: Mutex<Vec<PathBuf>>,
    /// Snapshots deleted by the NAS, `<folder>/<name>`.
    pub deleted: Mutex<Vec<String>>,
    /// The name the next receives create instead of the expected one (tests).
    pub receive_as: Mutex<Option<String>>,
    /// Staging folders of receives (`<folder>/.incoming/<name>`) and what they hold.
    pub staged: Mutex<BTreeMap<PathBuf, Vec<Entry>>>,
    /// Extra non-subvolume entries every staging folder shows (tests: what a stream could
    /// leave next to its subvolume).
    pub staged_extra: Mutex<Vec<String>>,
    /// The folders hidden from the last receive.
    pub hidden: Mutex<Vec<String>>,
    /// Restore sends: `<folder>/<name>[ -p <parent>]`, in order.
    pub sent: Mutex<Vec<String>>,
    /// What [`ReceiveHost::read_legacy`] answers, by snapshot path.
    pub legacy: Mutex<BTreeMap<PathBuf, RestoreLegacy>>,
    /// Tests: called with the folders after each pair compared (a retention pass, a person
    /// deleting a snapshot, a receive, while a measure runs).
    #[allow(clippy::type_complexity)]
    pub after_pair: Mutex<Option<Box<dyn FnMut(&mut BTreeMap<PathBuf, (bool, Vec<Entry>)>) + Send>>>,
    /// Tests: the pair compared after this many more fails with an I/O error.
    pub fail_after: Mutex<Option<usize>>,
}

/// The account group's gid in memory.
const MEMORY_GID: u32 = 990;

impl MemoryReceive {
    pub fn new() -> Self {
        let m = Self::default();
        *m.facts.lock().unwrap() = HostFacts {
            sshd: true,
            sshd_config: String::new(),
            sudo: true,
            btrfs: Some("/usr/bin/btrfs".into()),
            filter: true,
            volumes: vec!["/volume1".into()],
        };
        m
    }

    /// The entry at `<folder>/<name>`, when the folder has it.
    fn entry_at(&self, path: &Path) -> Option<Entry> {
        let (dir, name) = (path.parent()?, path.file_name()?.to_str()?);
        self.folders.lock().unwrap().get(dir)?.1.iter().find(|e| e.name == name).cloned()
    }

    /// A folder with received snapshots, as another NAS would have left it (dry system).
    pub fn demo() -> Self {
        let m = Self::new();
        let now_s = (rynas_tasks::now_ms() / 1000) as i64;
        // one run a day at 03:00 (both subvolumes share the run's time, as btrbk names them)
        let day_start = now_s - now_s.rem_euclid(86_400) + 3 * 3600;
        let mut entries = Vec::new();
        for (i, g) in ["home", "rootfs"].into_iter().enumerate() {
            for d in [1, 2, 3, 9, 16, 40] {
                let t = day_start - d * 86_400;
                entries.push(Entry {
                    name: format!("{g}.{}", rynas_btrfs::name::long_timestamp(t)),
                    info: Some(rynas_btrfs::ioctl::SubvolInfo {
                        root_id: 300 + (d as u64) * 2 + i as u64,
                        readonly: true,
                        uuid: Some(format!("0b7d9e4c-1a2b-4c3d-8e5f-{:012x}", t + i as i64)),
                        received_uuid: Some(format!("6f1c2a8e-0d3b-4c5e-9a7f-{:012x}", t + i as i64)),
                        otime: t + 60,
                        ..Default::default()
                    }),
                });
            }
        }
        entries.sort_by(|a, b| rynas_btrfs::name::compare_names(&b.name, &a.name));
        // the root subvolume's newest snapshot carries the layout manifest
        let root_newest = format!("rootfs.{}", rynas_btrfs::name::long_timestamp(day_start - 86_400));
        m.manifests.lock().unwrap().insert(
            Path::new("/volume1/backup/old-laptop").join(root_newest),
            serde_json::to_vec(&serde_json::json!({
                "format": 1,
                "written_at_ms": (day_start - 86_400) as u64 * 1000,
                "boot": { "mode": "uefi", "loader": "systemd-boot" },
                "btrbk": {
                    "snapshot_dir": "btrbk_snapshots",
                    "subvolumes": [
                        { "name": "rootfs", "path": "@", "mount": "/" },
                        { "name": "home", "path": "@home", "mount": "/home" }
                    ]
                },
                "subvolumes": [ { "path": "@log", "mount": "/var/log", "excluded": true } ]
            }))
            .unwrap_or_default(),
        );
        m.folders
            .lock()
            .unwrap()
            .insert("/volume1/backup/old-laptop".into(), (true, entries));
        *m.space.lock().unwrap() = Some((1_200 << 30, 3_600 << 30));
        m
    }
}

impl ReceiveHost for MemoryReceive {
    fn facts(&self) -> HostFacts {
        self.facts.lock().unwrap().clone()
    }
    fn ensure_account(&self, _: &str, roots: &[String]) -> Result<Vec<String>, String> {
        let mut a = self.account.lock().unwrap();
        let first = !*a;
        *a = true;
        *self.sudo_roots.lock().unwrap() = Some(roots.to_vec());
        Ok(if first { vec![format!("account {ACCOUNT} created (memory)")] } else { Vec::new() })
    }
    fn remove_account(&self) -> Result<Vec<String>, String> {
        *self.account.lock().unwrap() = false;
        *self.sudo_roots.lock().unwrap() = None;
        self.keys.lock().unwrap().clear();
        Ok(vec![format!("account {ACCOUNT} removed (memory)")])
    }
    fn release_folder(&self, path: &Path) -> Result<(), String> {
        self.released.lock().unwrap().push(path.to_path_buf());
        Ok(())
    }
    fn folder_meta(&self, path: &Path) -> Option<(u32, u32, u32)> {
        if !self.folders.lock().unwrap().contains_key(path) {
            return None;
        }
        Some(self.meta.lock().unwrap().get(path).copied().unwrap_or((0, MEMORY_GID, 0o750)))
    }
    fn account_gid(&self) -> Option<u32> {
        Some(MEMORY_GID)
    }
    fn names(&self, uid: u32, gid: u32) -> (Option<String>, Option<String>) {
        let n = |id: u32| match id {
            0 => Some("root".to_string()),
            1000 => Some("marco".to_string()),
            MEMORY_GID => Some(ACCOUNT.to_string()),
            _ => None,
        };
        (n(uid), n(gid))
    }
    fn home_dirs(&self) -> Vec<String> {
        self.homes.lock().unwrap().clone()
    }
    fn write_keys(&self, content: &str) -> Result<(), String> {
        *self.keys.lock().unwrap() = content.to_string();
        Ok(())
    }
    fn create_folder(&self, path: &Path, agent: bool) -> Result<(), String> {
        self.folders
            .lock()
            .unwrap()
            .insert(path.to_path_buf(), (true, Vec::new()));
        self.prepare_adopted(path, agent)
    }
    fn prepare_adopted(&self, path: &Path, agent: bool) -> Result<(), String> {
        let mut m = self.meta.lock().unwrap();
        if agent {
            m.insert(path.to_path_buf(), (0, 0, 0o700));
        } else {
            m.remove(path);
        }
        Ok(())
    }
    fn receive(&self, _device: &str, lock: &FolderLock, staging: &str, hidden: &[String], input: &mut dyn std::io::Read) -> Result<(), String> {
        *self.hidden.lock().unwrap() = hidden.to_vec();
        let mut data = Vec::new();
        let copied = std::io::copy(input, &mut data);
        let first = rynas_btrfs::send_stream::first_subvolume(&data);
        let name = self
            .receive_as
            .lock()
            .unwrap()
            .clone()
            .or_else(|| first.as_ref().map(|f| f.0.clone()))
            .unwrap_or_else(|| "unknown".into());
        let key = lock.path.join(STAGING_DIR).join(staging);
        let folder = self.folders.lock().unwrap().get(&lock.path).map(|(_, e)| e.clone()).ok_or("no such folder")?;
        let mut st = self.staged.lock().unwrap();
        let entries = st.get_mut(&key).ok_or("no staging folder")?;
        if !matches!(copied, Ok(n) if n > 0) || first.is_none() {
            // what an interrupted receive leaves: a writable subvolume without received UUID
            entries.push(Entry {
                name,
                info: Some(rynas_btrfs::ioctl::SubvolInfo { root_id: 900, ..Default::default() }),
            });
            return Err(match copied {
                Err(e) => format!("the stream broke off: {e}"),
                Ok(_) => "btrfs receive: short read from stream".into(),
            });
        }
        let (_, uuid, clone) = first.unwrap_or_default();
        let parent_uuid = clone.and_then(|c| folder.iter().find(|e| e.info.as_ref().and_then(|i| i.received_uuid.as_deref()) == Some(c.as_str())))
            .and_then(|e| e.info.as_ref().and_then(|i| i.uuid.clone()));
        let now = rynas_tasks::now_ms();
        let id = 1000 + folder.len() as u64 + entries.len() as u64;
        entries.push(Entry {
            name,
            info: Some(rynas_btrfs::ioctl::SubvolInfo {
                root_id: id,
                readonly: true,
                uuid: Some(format!("0b7d9e4c-0000-4000-8000-{:012x}", now % 0xffff_ffff_ffff + id)),
                parent_uuid,
                received_uuid: uuid,
                otime: (now / 1000) as i64,
                ..Default::default()
            }),
        });
        Ok(())
    }

    fn make_staging(&self, lock: &FolderLock, staging: &str) -> Result<(), String> {
        self.staged.lock().unwrap().insert(lock.path.join(STAGING_DIR).join(staging), Vec::new());
        Ok(())
    }

    fn staged(&self, lock: &FolderLock, staging: &str) -> Result<Vec<Entry>, String> {
        let key = lock.path.join(STAGING_DIR).join(staging);
        let mut v = self.staged.lock().unwrap().get(&key).cloned().ok_or("no staging folder")?;
        v.extend(self.staged_extra.lock().unwrap().iter().map(|n| Entry { name: n.clone(), info: None }));
        Ok(v)
    }

    fn adopt_staged(&self, lock: &FolderLock, staging: &str, name: &str) -> Result<(), String> {
        let key = lock.path.join(STAGING_DIR).join(staging);
        let mut st = self.staged.lock().unwrap();
        let entries = st.get_mut(&key).ok_or("no staging folder")?;
        let at = entries.iter().position(|e| e.name == name).ok_or_else(|| format!("{name}: not staged"))?;
        let mut f = self.folders.lock().unwrap();
        let (_, folder) = f.get_mut(&lock.path).ok_or("no such folder")?;
        if folder.iter().any(|e| e.name == name) {
            return Err(format!("moving {name}: File exists"));
        }
        folder.push(entries.remove(at));
        folder.sort_by(|a, b| rynas_btrfs::name::compare_names(&b.name, &a.name));
        Ok(())
    }

    fn clear_staging(&self, lock: &FolderLock) -> Result<(), String> {
        let top = lock.path.join(STAGING_DIR);
        let mut st = self.staged.lock().unwrap();
        let gone: Vec<PathBuf> = st.keys().filter(|k| k.starts_with(&top)).cloned().collect();
        for k in gone {
            for e in st.remove(&k).unwrap_or_default() {
                self.deleted.lock().unwrap().push(format!("{}/{}", k.display(), e.name));
            }
        }
        Ok(())
    }
    fn scan(&self, path: &Path) -> Result<Scan, String> {
        Ok(self
            .folders
            .lock()
            .unwrap()
            .get(path)
            .map(|(s, e)| (*s, e.clone(), 0)))
    }
    fn browse(&self, _: &Path, rel: &str) -> Result<(Vec<SnapshotEntry>, bool), Error> {
        rynas_btrfs::browse::components(rel)?;
        let e = |name: &str, kind, size| SnapshotEntry {
            name: name.into(),
            kind,
            size_bytes: size,
            mtime_ms: 1_762_500_000_000,
            mode: 0o755,
            uid: 1000,
            gid: 1000,
            link: None,
        };
        use rynas_api_types::snapshots::EntryKind::*;
        Ok((
            if rel.is_empty() {
                vec![e("Documents", Dir, 0), e("Pictures", Dir, 0), e("notes.txt", File, 2048)]
            } else {
                vec![e("report.odt", File, 48_213), e("budget.ods", File, 19_002)]
            },
            false,
        ))
    }
    fn copy_out(&self, s: &Path, rel: &str, dest: &Path, _: &dyn Fn() -> bool) -> Result<String, String> {
        let line = format!("{}:{rel} -> {}", s.display(), dest.display());
        self.copies.lock().unwrap().push(line.clone());
        Ok(format!("copied (memory): {line}"))
    }
    fn space(&self, path: &Path) -> Option<(u64, u64)> {
        if !self.folders.lock().unwrap().contains_key(path) {
            return None;
        }
        *self.space.lock().unwrap()
    }
    fn quota_sizes(&self, _: &Path, entries: &[Entry]) -> Option<BTreeMap<String, (u64, u64)>> {
        let q = self.quota.lock().unwrap();
        let q = q.as_ref()?;
        Some(entries.iter().filter_map(|e| q.get(&e.name).map(|v| (e.name.clone(), *v))).collect())
    }
    fn tree_sizes(&self, _: &Path, ids: &[u64]) -> BTreeMap<u64, u64> {
        // made up: 256 MiB of metadata per subvolume
        ids.iter().map(|&id| (id, 256 << 20)).collect()
    }
    fn measure_line(
        &self,
        line: &[rynas_btrfs::pcspace::Snap],
        walk: bool,
        stop: &(dyn Fn() -> bool + Sync),
        _: &(dyn Fn(&str) + Sync),
        cp: &mut rynas_btrfs::pcspace::Checkpoint,
        hooks: &mut (dyn rynas_btrfs::pcspace::Hooks + Send),
    ) -> Result<rynas_btrfs::pcspace::LineSpace, rynas_btrfs::extents::WalkError> {
        use rynas_btrfs::extents::WalkError;
        use rynas_btrfs::pcspace::{PairFacts, Snap, Source, measure_resumable};
        // made-up stable sizes: about 12 GiB per snapshot, a few hundred MiB changing between
        // neighbours; every pair compared and every full search is recorded. A snapshot no
        // longer in its folder answers as the volume does for a deleted subvolume.
        struct Fake<'a> {
            line: &'a [Snap],
            host: &'a MemoryReceive,
            generations: Vec<u64>,
            stop: &'a (dyn Fn() -> bool + Sync),
        }
        impl Fake<'_> {
            fn there(&self, i: usize) -> Result<(), WalkError> {
                let p = &self.line[i].path;
                match self.host.entry_at(p) {
                    Some(_) => Ok(()),
                    None => Err(WalkError::Gone(format!("{}: No such file or directory (os error 2)", p.display()))),
                }
            }
        }
        impl Source for Fake<'_> {
            fn pair(&mut self, a: usize, b: usize) -> Result<PairFacts, WalkError> {
                if (self.stop)() {
                    return Err(WalkError::Stopped);
                }
                self.there(a)?;
                self.there(b)?;
                {
                    let mut f = self.host.fail_after.lock().unwrap();
                    match *f {
                        Some(0) => {
                            *f = None;
                            return Err(WalkError::Io("Input/output error (os error 5)".into()));
                        }
                        Some(n) => *f = Some(n - 1),
                        None => {}
                    }
                }
                let (pa, pb) = (&self.line[a].path, &self.line[b].path);
                self.host.measured.lock().unwrap().push(pb.clone());
                let m = |p: &Path| (p.to_string_lossy().bytes().fold(0u64, |a, b| a.wrapping_mul(31).wrapping_add(u64::from(b))) % 700 + 20) << 20;
                let facts = PairFacts { born: m(pb), died: m(pa), excl_newer: m(pb) / 2, excl_older: m(pa) / 2, distinct: None };
                if let Some(f) = self.host.after_pair.lock().unwrap().as_mut() {
                    f(&mut self.host.folders.lock().unwrap());
                }
                Ok(facts)
            }
            fn distinct(&mut self, i: usize) -> Result<u64, WalkError> {
                self.there(i)?;
                self.host.measured.lock().unwrap().push(self.line[i].path.clone());
                Ok(12 << 30)
            }
            fn generation(&self, i: usize) -> u64 {
                self.generations[i]
            }
        }
        // opened first, as on the volume: a snapshot gone since the listing stops the line
        let generations = line
            .iter()
            .map(|s| self.entry_at(&s.path).map(|e| e.info.map_or(0, |i| i.generation)).ok_or_else(|| WalkError::Gone(format!("{}: No such file or directory (os error 2)", s.path.display()))))
            .collect::<Result<Vec<u64>, WalkError>>()?;
        measure_resumable(line, &mut Fake { line, host: self, generations, stop }, walk, true, cp, hooks)
    }
    fn read_manifest(&self, root: &Path, name: &str) -> Result<Option<Vec<u8>>, String> {
        let m = self.manifests.lock().unwrap().get(&root.join(name)).cloned();
        match m {
            Some(b) if b.len() as u64 > MANIFEST_MAX => Err("bigger than 1 MiB".into()),
            m => Ok(m),
        }
    }
    fn receiving(&self, root: &Path) -> bool {
        self.busy.lock().unwrap().iter().any(|p| p == root)
    }
    fn lock(&self, root: &Path) -> Result<Option<FolderLock>, String> {
        if !self.folders.lock().unwrap().contains_key(root) {
            return Err(format!("{}: no such folder", root.display()));
        }
        Ok((!self.receiving(root)).then(|| FolderLock { path: root.to_path_buf(), dir: None }))
    }
    fn delete_snapshot(&self, lock: &FolderLock, name: &str) -> Result<(), String> {
        let mut f = self.folders.lock().unwrap();
        let (_, entries) = f.get_mut(&lock.path).ok_or("no such folder")?;
        let before = entries.len();
        entries.retain(|e| e.name != name || e.info.is_none());
        if entries.len() == before {
            return Err(format!("{name}: no such subvolume"));
        }
        self.deleted.lock().unwrap().push(format!("{}/{name}", lock.path.display()));
        Ok(())
    }
    fn lock_shared(&self, root: &Path) -> Result<Option<FolderLock>, String> {
        self.lock(root)
    }
    fn send(&self, _device: &str, lock: &FolderLock, name: &str, _hidden: &[String], out: &mut dyn std::io::Write, stop: &dyn Fn() -> bool) -> Result<(), String> {
        let entries = self.folders.lock().unwrap().get(&lock.path).map(|(_, e)| e.clone()).ok_or("no such folder")?;
        let e = entries.iter().map(agent_entry).find(|e| e.name == name && e.complete).ok_or_else(|| format!("{name}: not a complete received snapshot"))?;
        self.sent.lock().unwrap().push(format!("{}/{name}", lock.path.display()));
        // the stream `btrfs send` writes for a received snapshot: its received UUID
        let s = rynas_btrfs::send_stream::fake::stream(name, e.received_uuid.as_deref().unwrap_or_default(), None);
        for chunk in s.chunks(64) {
            if stop() {
                return Err("cancelled".into());
            }
            out.write_all(chunk).map_err(|e| format!("the client went away: {e}"))?;
        }
        out.flush().map_err(|e| e.to_string())
    }
    fn read_legacy(&self, root: &Path, name: &str) -> Result<RestoreLegacy, String> {
        Ok(self.legacy.lock().unwrap().get(&root.join(name)).cloned().unwrap_or_else(|| RestoreLegacy { snapshot: name.to_string(), ..Default::default() }))
    }
}

// ------------------------------------------------------------------ retention, runs, health

const HOUR_MS: u64 = 3_600_000;
/// An interrupted receive older than this with no receive running has failed.
const FAILED_AFTER_MS: u64 = 10 * 60_000;
/// When the NAS owns retention it removes failed receives older than this.
const CLEAN_INTERRUPTED_AFTER_MS: u64 = HOUR_MS;
/// A receive still running after this long is stuck (a first full send over a slow link
/// can take many hours).
const STUCK_AFTER_MS: u64 = 24 * HOUR_MS;
/// At most this many deletes per retention pass (the next pass goes on): bounded I/O.
const PRUNE_MAX: usize = 50;
/// How long an agent's receive waits for the folder held by a retention pass (or another
/// receive of the same PC) before it is refused as busy.
const RECEIVE_LOCK_WAIT: Duration = Duration::from_secs(120);
/// A manifest written this long before the snapshot that carries it is stale.
const MANIFEST_STALE_DAYS: u64 = 7;
/// Low space without known sizes: less than this share of the volume free.
const LOW_SPACE_PCT: u64 = 5;
/// How a pass skipped for a running receive was stored before it was kept apart.
const PRUNE_POSTPONED: &str = "a receive is running";

/// A stored pass that was a skip for a running receive (records from before 2026-11-19).
fn old_postponed(r: &PruneRun) -> bool {
    r.error.as_deref().is_some_and(|e| e.starts_with(PRUNE_POSTPONED))
}

/// Calendar buckets of a time in the NAS's local time: hour, day, week (from Sunday), month,
/// year (the counts of a [`Retention`], in that order).
fn buckets(ms: u64) -> Option<[i64; 5]> {
    use rynas_btrfs::name::{days_from_civil, long_timestamp, parse_timestamp};
    let s = parse_timestamp(&long_timestamp((ms / 1000) as i64))?;
    let day = days_from_civil(s.year, s.month, s.day);
    Some([
        day * 24 + i64::from(s.hour),
        day,
        // 1970-01-04 (day 3) was a Sunday
        (day - 3).div_euclid(7),
        i64::from(s.year) * 12 + i64::from(s.month) - 1,
        i64::from(s.year),
    ])
}

/// `Retention::min`: everything, nothing more than the newest, or within N units of a level.
enum MinKeep {
    All,
    Nothing,
    Within(usize, i64),
}

fn min_keep(m: &str) -> MinKeep {
    match m {
        "all" => MinKeep::All,
        "latest" | "no" | "" => MinKeep::Nothing,
        _ => {
            let unit = m.chars().last().unwrap_or('d');
            let n = m[..m.len() - unit.len_utf8()].parse::<i64>().unwrap_or(0);
            MinKeep::Within("hdwmy".find(unit).unwrap_or(1), n)
        }
    }
}

/// The time a snapshot counts at for retention: the time in its name (the PC's clock, as
/// btrbk on the PC counts), its NAS-side creation time when the name has none.
fn snap_ms(e: &Entry) -> Option<u64> {
    receive::name_ms(&e.name).or_else(|| receive::otime_ms(e))
}

/// What the NAS keeps of a device folder now, newest first (`entries` as scanned).
///
/// By whole runs (the snapshots taken together, [`run_keys`]): the GFS counts keep, for each
/// hour, day, week, month and year within that many of them, the first run of that period
/// that holds every `expected` subvolume, with all of its snapshots, so a restore of a kept
/// point in time never mixes runs; a period without a complete run (a btrbk PC that snapshots
/// its subvolumes at different times, a partial run alone) keeps the first snapshot of each
/// subvolume; everything within `min`. On top, and whatever the counts say, single snapshots stay as:
/// - the newest complete snapshot of each subvolume (the parent of the PC's next incremental
///   send);
/// - the NAS floor (`floor.keep_last` newest by NAS-side time, at least one, and nothing
///   younger than `floor.min_age_days`), as for deletes the PC asks for;
/// - names more than a day in the future (never deleted on the NAS's own);
/// - interrupted receives while a receive runs or for an hour after they stopped;
/// - snapshots pinned in Storage › Space (`pinned`, names in the folder).
///
/// A snapshot kept by the counts says until when (`until_ms`, the start of the period that
/// lets it go). Folders with a snapshot name that are not subvolumes never appear.
pub fn retention_plan(
    entries: &[Entry],
    gfs: &Retention,
    floor: &DeletePolicy,
    expected: &BTreeSet<String>,
    receiving: bool,
    now_ms: u64,
    pinned: &BTreeSet<String>,
) -> Vec<RetentionItem> {
    let parents = receive::parents(entries, now_ms);
    let floor = DeletePolicy { allowed: true, keep_last: floor.keep_last.max(1), min_age_days: floor.min_age_days };
    let group_of = |e: &Entry| rynas_btrfs::name::split_snapshot_name(&e.name).map(|(g, _)| g.to_string()).unwrap_or_default();
    let counted = |e: &Entry| e.info.is_some() && !e.incomplete() && !receive::future_dated(&e.name, now_ms);
    let listed: Vec<(&Entry, String)> = entries.iter().filter(|e| e.info.is_some()).map(|e| (e, group_of(e))).collect();
    let keys = run_keys(&listed.iter().map(|(e, g)| (e.name.as_str(), g.as_str(), receive::otime_ms(e))).collect::<Vec<_>>());
    // a snapshot without a btrbk time is a run of its own
    let run_of: BTreeMap<&str, String> = listed
        .iter()
        .zip(keys)
        .map(|((e, _), k)| (e.name.as_str(), k.unwrap_or_else(|| format!("/{}", e.name))))
        .collect();
    // the counted snapshots of each run: its time (the name's), its periods, its subvolumes;
    // and per subvolume and period the first snapshot (the rule where no run is complete)
    let mut runs: BTreeMap<&str, (u64, [i64; 5], BTreeSet<&str>)> = BTreeMap::new();
    let mut by_time: Vec<(&str, &str, u64, [i64; 5])> = Vec::new();
    for (e, g) in listed.iter().filter(|(e, _)| counted(e)) {
        let Some((ms, b)) = snap_ms(e).and_then(|ms| buckets(ms).map(|b| (ms, b))) else { continue };
        let r = runs.entry(run_of[e.name.as_str()].as_str()).or_insert((ms, b, BTreeSet::new()));
        if ms < r.0 {
            (r.0, r.1) = (ms, b);
        }
        r.2.insert(g.as_str());
        by_time.push((e.name.as_str(), g.as_str(), ms, b));
    }
    by_time.sort_by(|a, b| a.2.cmp(&b.2).then_with(|| rynas_btrfs::name::compare_names(a.0, b.0)));
    let mut group_first: BTreeMap<(&str, usize, i64), &str> = BTreeMap::new();
    for (name, g, _, b) in &by_time {
        for (level, key) in b.iter().enumerate() {
            group_first.entry((g, level, *key)).or_insert(name);
        }
    }
    let mut oldest_first: Vec<(&str, u64, [i64; 5])> = runs
        .iter()
        .filter(|(_, (_, _, groups))| expected.iter().all(|g| groups.contains(g.as_str())))
        .map(|(k, (ms, b, _))| (*k, *ms, *b))
        .collect();
    oldest_first.sort_by(|a, b| a.1.cmp(&b.1).then_with(|| a.0.cmp(b.0)));
    // per level and period, the run that stays: the first complete one; a period without a
    // complete run (a PC that snapshots its subvolumes at different times, a partial run
    // alone) keeps the first snapshot of each subvolume instead
    let mut complete_first: BTreeMap<(usize, i64), &str> = BTreeMap::new();
    for (k, _, b) in &oldest_first {
        for (level, key) in b.iter().enumerate() {
            complete_first.entry((level, *key)).or_insert(k);
        }
    }
    let now_b = buckets(now_ms);
    let counts = [gfs.hourly, gfs.daily, gfs.weekly, gfs.monthly, gfs.yearly];
    let reasons = [
        RetentionReason::Hourly,
        RetentionReason::Daily,
        RetentionReason::Weekly,
        RetentionReason::Monthly,
        RetentionReason::Yearly,
    ];
    let min = min_keep(&gfs.min);
    let kept_by = |l: usize, b: &[i64; 5], key: &str, name: &str, group: &str| {
        counts[l] > 0
            && match complete_first.get(&(l, b[l])) {
                Some(k) => *k == key,
                None => group_first.get(&(group, l, b[l])) == Some(&name),
            }
    };
    // when the counts let a kept snapshot go: the latest start of the period past its count
    // (and past `min`); `None` when `min` keeps everything
    let until = |b: &[i64; 5], key: &str, name: &str, group: &str| -> Option<u64> {
        let mut end = None;
        for l in (0..5).filter(|&l| kept_by(l, b, key, name, group)) {
            end = end.max(bucket_start(l, b[l] + i64::from(counts[l])));
        }
        match min {
            MinKeep::All => None,
            MinKeep::Within(l, n) => end.max(bucket_start(l, b[l] + n)),
            MinKeep::Nothing => end,
        }
    };
    let mut out = Vec::new();
    for (e, group) in &listed {
        let mut until_ms = None;
        let (keep, reason) = if e.incomplete() {
            let stale = receive::otime_ms(e).is_none_or(|t| now_ms >= t.saturating_add(CLEAN_INTERRUPTED_AFTER_MS));
            (receiving || !stale, RetentionReason::Interrupted)
        } else if pinned.contains(&e.name) {
            (true, RetentionReason::Pinned)
        } else if parents.contains(&e.name) {
            (true, RetentionReason::Parent)
        } else if receive::delete_refusal(&e.name, entries, &floor, now_ms).is_some() {
            (true, RetentionReason::Floor)
        } else if let (Some((key, (_, b, _))), Some(nb)) = (run_of.get(e.name.as_str()).and_then(|k| runs.get_key_value(k.as_str())), now_b) {
            let delta = |l: usize| nb[l] - b[l];
            let recent = match min {
                MinKeep::All => true,
                MinKeep::Nothing => false,
                MinKeep::Within(l, n) => delta(l) < n,
            };
            if (0..5).any(|l| delta(l) < 0) {
                (true, RetentionReason::Recent)
            } else if recent {
                until_ms = until(b, key, &e.name, group);
                (true, RetentionReason::Recent)
            } else if let Some(l) = (0..5).find(|&l| delta(l) < i64::from(counts[l]) && kept_by(l, b, key, &e.name, group)) {
                until_ms = until(b, key, &e.name, group);
                (true, reasons[l])
            } else {
                (false, RetentionReason::Expired)
            }
        } else {
            // named in the future (or no time at all): never deleted on the NAS's own
            (true, RetentionReason::Future)
        };
        out.push(RetentionItem { name: e.name.clone(), group: group.clone(), keep, reason, until_ms });
    }
    out
}

/// When a period of [`buckets`] starts (`level`: hour, day, week from Sunday, month, year;
/// `key` its number there), in the NAS's local time.
fn bucket_start(level: usize, key: i64) -> Option<u64> {
    use rynas_btrfs::name::days_from_civil;
    let (day, hour) = match level {
        0 => (key.div_euclid(24), key.rem_euclid(24)),
        1 => (key, 0),
        // 1970-01-04 (day 3) was a Sunday
        2 => (key * 7 + 3, 0),
        3 => (days_from_civil(i32::try_from(key.div_euclid(12)).ok()?, key.rem_euclid(12) as u32 + 1, 1), 0),
        _ => (days_from_civil(i32::try_from(key).ok()?, 1, 1), 0),
    };
    let date = jiff::civil::date(1970, 1, 1).checked_add(jiff::Span::new().try_days(day).ok()?).ok()?;
    let at = date.at(i8::try_from(hour).ok()?, 0, 0, 0).to_zoned(rynas_power::system_tz()).ok()?;
    u64::try_from(at.timestamp().as_millisecond()).ok()
}

/// The subvolumes a full run holds: the manifest's, else every one received complete, minus
/// the ones the PC no longer sends (`ignored`).
fn expected_of(manifest: Option<&ManifestRead>, complete: &BTreeSet<String>, ignored: &[String]) -> BTreeSet<String> {
    let sent = |g: &&String| !ignored.contains(g);
    match manifest {
        Some(Ok(m)) => m.subvolumes.iter().filter(sent).cloned().collect(),
        _ => complete.iter().filter(sent).cloned().collect(),
    }
}

/// The complete snapshots of a folder as lines for [`rynas_btrfs::pcspace`]: one per
/// subvolume (the name before the time), oldest first by the time in the name (the PC's
/// history, also for a snapshot received again later), with what earlier measures found out
/// about each.
fn space_lines(root: &Path, entries: &[Entry], known: &BTreeMap<String, rynas_btrfs::pcspace::Known>) -> Vec<Vec<rynas_btrfs::pcspace::Snap>> {
    let mut by: BTreeMap<&str, Vec<(&str, rynas_btrfs::pcspace::Snap)>> = BTreeMap::new();
    for e in entries.iter().filter(|e| !e.incomplete()) {
        let Some(i) = e.info.as_ref() else { continue };
        let (Some(uuid), Some((line, _))) = (i.uuid.clone(), rynas_btrfs::name::split_snapshot_name(&e.name)) else { continue };
        let known = known.get(&uuid).cloned().unwrap_or_default();
        by.entry(line).or_default().push((e.name.as_str(), rynas_btrfs::pcspace::Snap { path: root.join(&e.name), uuid, known }));
    }
    by.into_values()
        .map(|mut v| {
            v.sort_by(|a, b| rynas_btrfs::name::compare_names(a.0, b.0));
            v.into_iter().map(|x| x.1).collect()
        })
        .collect()
}

/// A fingerprint of the complete snapshots in a folder (their subvolume UUIDs, else names;
/// FNV-1a over the sorted list): a measured space is out of date once it changes.
fn snapshot_set(entries: &[Entry]) -> u64 {
    let mut ids: Vec<String> = entries
        .iter()
        .filter(|e| e.info.is_some() && !e.incomplete())
        .map(|e| e.info.as_ref().and_then(|i| i.uuid.clone()).unwrap_or_else(|| e.name.clone()))
        .collect();
    ids.sort_unstable();
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in ids.iter().flat_map(|s| s.bytes().chain([0])) {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

/// The run of each snapshot (`(name, subvolume, NAS receive time)`): the time in its name
/// without btrbk's `_N` suffix (kept on btrbk's `short` names, where it is part of the day's
/// count). When a subvolume has several snapshots with that time (two runs in the same
/// minute), the minute splits into runs keyed `<time>_<n>`, so two runs never merge into one
/// with a subvolume twice: by receive time when every one is known (a new run starts where a
/// subvolume comes again: a run whose `@home` failed and the next one that names its
/// `@home` without a suffix stay apart), else the n-th of each subvolume by suffix. `None`
/// for a name without a btrbk time.
fn run_keys(snaps: &[(&str, &str, Option<u64>)]) -> Vec<Option<String>> {
    fn stamp(name: &str) -> Option<&str> {
        let (_, ts) = rynas_btrfs::name::split_snapshot_name(name)?;
        Some(ts.split_once('_').filter(|(a, _)| a.len() != 8).map_or(ts, |(a, _)| a))
    }
    let key = |s: &str, n: usize| if n == 0 { s.to_string() } else { format!("{s}_{n}") };
    let mut by: BTreeMap<&str, Vec<usize>> = BTreeMap::new();
    for (i, (name, _, _)) in snaps.iter().enumerate() {
        if let Some(s) = stamp(name) {
            by.entry(s).or_default().push(i);
        }
    }
    let mut out = vec![None; snaps.len()];
    for (s, mut idx) in by {
        let mut per_group: BTreeMap<&str, usize> = BTreeMap::new();
        for &i in &idx {
            *per_group.entry(snaps[i].1).or_default() += 1;
        }
        let repeats = per_group.values().any(|&n| n > 1);
        if repeats && idx.iter().all(|&i| snaps[i].2.is_some()) {
            idx.sort_by(|a, b| snaps[*a].2.cmp(&snaps[*b].2).then_with(|| rynas_btrfs::name::compare_names(snaps[*a].0, snaps[*b].0)));
            let (mut n, mut seen) = (0, BTreeSet::new());
            for i in idx {
                if !seen.insert(snaps[i].1) {
                    n += 1;
                    seen = BTreeSet::from([snaps[i].1]);
                }
                out[i] = Some(key(s, n));
            }
        } else {
            let mut groups: BTreeMap<&str, Vec<usize>> = BTreeMap::new();
            for i in idx {
                groups.entry(snaps[i].1).or_default().push(i);
            }
            for (_, mut g) in groups {
                g.sort_by(|a, b| rynas_btrfs::name::compare_names(snaps[*a].0, snaps[*b].0));
                for (n, i) in g.into_iter().enumerate() {
                    out[i] = Some(key(s, n));
                }
            }
        }
    }
    out
}

/// The snapshots grouped by run (same timestamp), newest first. `expected`: the subvolumes
/// a full set has.
fn runs(list: &[ReceivedSnapshot], expected: &BTreeSet<String>) -> Vec<PcRun> {
    let subs: Vec<&ReceivedSnapshot> = list.iter().filter(|s| !s.not_subvolume).collect();
    let keys = run_keys(&subs.iter().map(|s| (s.name.as_str(), s.group.as_str(), s.received_at_ms)).collect::<Vec<_>>());
    let mut by: BTreeMap<String, Vec<&ReceivedSnapshot>> = BTreeMap::new();
    for (s, k) in subs.into_iter().zip(keys) {
        if let Some(k) = k {
            by.entry(k).or_default().push(s);
        }
    }
    let mut out: Vec<PcRun> = by
        .into_iter()
        .map(|(k, snaps)| {
            let complete: BTreeSet<&str> = snaps.iter().filter(|s| !s.incomplete).map(|s| s.group.as_str()).collect();
            let sum = |f: fn(&SnapshotSize) -> u64| {
                snaps.iter().filter(|s| !s.incomplete).map(|s| s.size.as_ref().map(f)).sum::<Option<u64>>()
            };
            PcRun {
                timestamp: k,
                created_ms: snaps.iter().filter_map(|s| s.created_ms).min(),
                snapshots: snaps.iter().map(|s| s.name.clone()).collect(),
                lacks: expected.iter().filter(|g| !complete.contains(g.as_str())).cloned().collect(),
                incomplete: snaps.iter().any(|s| s.incomplete),
                in_progress: false,
                referenced_bytes: sum(|z| z.referenced_bytes),
                exclusive_bytes: sum(|z| z.exclusive_bytes),
            }
        })
        .collect();
    out.sort_by(|a, b| b.created_ms.cmp(&a.created_ms).then_with(|| b.timestamp.cmp(&a.timestamp)));
    out
}

/// What B1 reads of the layout manifest (`/.rynas/manifest.json` inside the root
/// subvolume, written by `rynas-agent manifest`; `docs/research/pc-backup.md` §11.3).
#[derive(Debug, Clone, PartialEq, Eq)]
struct Manifest {
    written_at_ms: Option<u64>,
    loader: Option<String>,
    /// btrbk names of the subvolumes a restore needs (`btrbk.subvolumes[].name`).
    subvolumes: Vec<String>,
    /// One of them is mounted at `/`.
    root: bool,
    /// For display only (§11.2.4): kept when they parse, dropped otherwise.
    disks: Vec<rynas_api_types::pcagent::Disk>,
    layout: Vec<rynas_api_types::pcagent::BtrbkSubvolume>,
    boot_copies: Vec<rynas_api_types::pcagent::BootCopy>,
    /// The ESP's mount point of a UEFI PC (`boot.esp` with `boot.uefi`).
    esp: Option<String>,
    /// Used and total bytes of the filesystems holding the backed-up subvolumes (shown only).
    pc_size: Option<PcSourceSize>,
}

/// The PC's size from a manifest: the filesystems named by the subvolumes' `fs_uuid`
/// (manifests without one: the btrfs filesystems mounted where a backed-up subvolume is).
fn manifest_pc_size(v: &serde_json::Value) -> Option<PcSourceSize> {
    use serde_json::Value;
    let subs = v.pointer("/btrbk/subvolumes").and_then(Value::as_array)?;
    let field = |s: &Value, k: &str| s.get(k).and_then(Value::as_str).filter(|x| !x.is_empty()).map(str::to_string);
    let uuids: BTreeSet<String> = subs.iter().take(256).filter_map(|s| field(s, "fs_uuid")).collect();
    let mounts: BTreeSet<String> = subs.iter().take(256).filter_map(|s| field(s, "mount")).collect();
    let mut out: Option<PcSourceSize> = None;
    for f in v.get("filesystems").and_then(Value::as_array)?.iter().take(64) {
        let uuid = field(f, "uuid").unwrap_or_default();
        let mounted = f
            .get("mounts")
            .and_then(Value::as_array)
            .is_some_and(|m| m.iter().take(64).any(|m| field(m, "path").is_some_and(|p| mounts.contains(&p))));
        let named = if uuids.is_empty() { mounted && field(f, "fstype").as_deref() == Some("btrfs") } else { uuids.contains(&uuid) };
        let num = |k: &str| f.get(k).and_then(Value::as_u64).unwrap_or(0);
        if named && num("used_bytes") > 0 {
            let o = out.get_or_insert_with(PcSourceSize::default);
            o.used_bytes = o.used_bytes.saturating_add(num("used_bytes"));
            o.size_bytes = o.size_bytes.saturating_add(num("size_bytes"));
        }
    }
    out.map(|o| PcSourceSize { at_ms: v.get("written_at_ms").and_then(Value::as_u64), ..o })
}

/// A manifest found in a snapshot, or why it cannot be used.
type ManifestRead = Result<Manifest, (BareMetalCode, Option<String>)>;

/// Parses a manifest (untrusted input from the PC: size capped before, shape checked here).
fn parse_manifest(b: &[u8]) -> ManifestRead {
    let invalid = || (BareMetalCode::ManifestInvalid, None);
    let v: serde_json::Value = serde_json::from_slice(b).map_err(|_| invalid())?;
    let format = v.get("format").and_then(serde_json::Value::as_u64).ok_or_else(invalid)?;
    if format != 1 {
        return Err((BareMetalCode::ManifestUnsupported, Some(format.to_string())));
    }
    let short = |s: &str| (!s.is_empty() && s.len() <= 128 && !s.contains(['/', '\n', '\0'])).then(|| s.to_string());
    let subs = v
        .pointer("/btrbk/subvolumes")
        .and_then(serde_json::Value::as_array)
        .ok_or_else(invalid)?;
    let mut subvolumes = Vec::new();
    let mut root = false;
    for s in subs.iter().take(256) {
        let name = s.get("name").and_then(serde_json::Value::as_str).and_then(short).ok_or_else(invalid)?;
        root |= s.get("mount").and_then(serde_json::Value::as_str) == Some("/");
        if !subvolumes.contains(&name) {
            subvolumes.push(name);
        }
    }
    // the display parts: typed, bounded, and never a reason to refuse the manifest
    fn shown<T: serde::de::DeserializeOwned>(v: Option<&serde_json::Value>, max: usize) -> Vec<T> {
        let Some(a) = v.and_then(serde_json::Value::as_array) else { return Vec::new() };
        a.iter().take(max).filter_map(|x| serde_json::from_value(x.clone()).ok()).collect()
    }
    // display strings: at most SHOWN_MAX characters, control characters out
    fn cap(s: &mut String) {
        if s.chars().count() > SHOWN_MAX || s.chars().any(char::is_control) {
            *s = s.chars().filter(|c| !c.is_control()).take(SHOWN_MAX).collect();
        }
    }
    let mut disks: Vec<rynas_api_types::pcagent::Disk> = shown(v.get("disks"), 16);
    for d in &mut disks {
        for s in [&mut d.name, &mut d.model, &mut d.serial, &mut d.wwn] {
            cap(s);
        }
        if let Some(t) = &mut d.table {
            t.partitions.truncate(128);
            cap(&mut t.kind);
            cap(&mut t.disk_guid);
            for p in &mut t.partitions {
                for s in [&mut p.type_guid, &mut p.part_guid, &mut p.name, &mut p.dev] {
                    cap(s);
                }
            }
        }
    }
    // name → path → mount: only entries that look like what the agent writes
    let layout: Vec<rynas_api_types::pcagent::BtrbkSubvolume> = shown(v.pointer("/btrbk/subvolumes"), 256);
    let plain = |s: &str| s.len() <= SHOWN_MAX && !s.chars().any(char::is_control);
    let layout = layout
        .into_iter()
        .filter(|l| {
            valid_snapshot_prefix(&l.name)
                && plain(&l.path)
                && plain(&l.mount)
                && (l.mount.is_empty() || l.mount.starts_with('/'))
                // a nested one without a mount: its parent's name and a relative path
                && (l.nested_in.is_empty() || (valid_snapshot_prefix(&l.nested_in) && l.mount.is_empty()))
                && plain(&l.inside)
                && !l.inside.starts_with('/')
        })
        .collect();
    let mut boot_copies: Vec<rynas_api_types::pcagent::BootCopy> = shown(v.pointer("/btrbk/boot_copies"), 8);
    for c in &mut boot_copies {
        for s in [&mut c.mount, &mut c.dir, &mut c.signature] {
            cap(s);
        }
        c.skipped.truncate(32);
        c.skipped.iter_mut().for_each(cap);
        if let Some(e) = &mut c.error {
            cap(e);
        }
    }
    Ok(Manifest {
        written_at_ms: v.get("written_at_ms").and_then(serde_json::Value::as_u64),
        loader: v.pointer("/boot/loader").and_then(serde_json::Value::as_str).and_then(short),
        esp: v
            .pointer("/boot/esp")
            .and_then(serde_json::Value::as_str)
            .filter(|_| v.pointer("/boot/uefi").and_then(serde_json::Value::as_bool) == Some(true))
            .filter(|s| s.starts_with('/') && s.len() <= SHOWN_MAX && !s.chars().any(char::is_control))
            .map(str::to_string),
        pc_size: manifest_pc_size(&v),
        subvolumes,
        root,
        disks,
        layout,
        boot_copies,
    })
}

/// "Ready for bare metal": a manifest in a newest snapshot, every subvolume it needs
/// received, a root and a known boot loader. `manifest`: (snapshot, its time, what was read).
fn bare_metal(
    complete_groups: &BTreeSet<String>,
    manifest: Option<(String, Option<u64>, ManifestRead)>,
    newest_run: Option<&PcRun>,
) -> BareMetal {
    let gap = |code, subject: Option<String>| BareMetalGap { code, subject };
    let mut b = BareMetal::default();
    if complete_groups.is_empty() {
        b.missing.push(gap(BareMetalCode::NoSnapshots, None));
        return b;
    }
    match manifest {
        None => b.missing.push(gap(BareMetalCode::NoManifest, None)),
        Some((snap, _, Err((code, subject)))) => {
            b.manifest_snapshot = Some(snap);
            b.missing.push(gap(code, subject));
        }
        Some((snap, snap_ms, Ok(m))) => {
            b.manifest_snapshot = Some(snap);
            if !m.root {
                b.missing.push(gap(BareMetalCode::NoRoot, None));
            }
            for s in m.subvolumes.iter().filter(|s| !complete_groups.contains(*s)) {
                b.missing.push(gap(BareMetalCode::SubvolumeMissing, Some(s.clone())));
            }
            if m.loader.is_none() {
                b.missing.push(gap(BareMetalCode::LoaderUnknown, None));
            }
            if let (Some(w), Some(s)) = (m.written_at_ms, snap_ms)
                && s > w.saturating_add(MANIFEST_STALE_DAYS * DAY_MS)
            {
                b.warnings.push(gap(BareMetalCode::ManifestStale, Some(((s - w) / DAY_MS).to_string())));
            }
            if let Some(r) = newest_run {
                for g in r.lacks.iter().filter(|g| m.subvolumes.contains(g)) {
                    b.warnings.push(gap(BareMetalCode::LatestRunIncomplete, Some(g.clone())));
                }
            }
            // the boot files the snapshots carry: a failed last copy leaves the previous one;
            // a UEFI PC without a copy of its ESP has its boot files rebuilt by the restore
            for c in m.boot_copies.iter().filter(|c| c.stale) {
                b.warnings.push(gap(BareMetalCode::BootCopyStale, Some(c.mount.clone())));
            }
            if let Some(esp) = &m.esp
                && !m.boot_copies.iter().any(|c| c.mount.trim_end_matches('/') == esp.trim_end_matches('/'))
            {
                b.warnings.push(gap(BareMetalCode::BootCopyMissing, Some(esp.clone())));
            }
            b.subvolumes = m.subvolumes;
            b.loader = m.loader;
            b.disks = m.disks;
            b.layout = m.layout;
            b.boot_copies = m.boot_copies;
        }
    }
    b.ready = b.missing.is_empty();
    b
}

/// The state of an agent folder's last view now, as [`PcBackup::view`] would say it without
/// reading the folder: `missed` is the agent's word (a backup due while the PC was on), and
/// a folder that was gone stays gone until it is read again.
fn sleeping_state(cached: ReceiveState, received: bool, missed: bool) -> ReceiveState {
    match cached {
        ReceiveState::Missing => ReceiveState::Missing,
        _ if missed => ReceiveState::Late,
        _ if received => ReceiveState::Ok,
        _ => ReceiveState::Waiting,
    }
}

/// The folder's "nothing arrives" notification once nothing arrived for its alert time (or,
/// never anything, since it was made): `late` (a warning) when its agent missed a backup while
/// the PC was on (state `Late`); `quiet` (a notice) when nothing tells whether the PC is on
/// (btrbk, or no live agent). A PC with a live agent that is merely off opens
/// neither (the console shows how long it has not been seen), but one already open stays
/// (`open`, false while the PC's backups are paused) until a snapshot arrives: a PC turned
/// off, or on again and not late yet, brings none.
///
/// `missed`: the agent's word ([`PcBackup::missed`]), `None` when nothing tells. A folder that
/// cannot be read (its volume locked, a disk missing) receives nothing either: the same rules,
/// from the last receive its record keeps ([`Stored::last_received_ms`]); without one nothing
/// opens.
fn freshness_alert(v: &PcTarget, missed: Option<bool>, open: bool, now: u64) -> (bool, bool) {
    let hours = v.alert_after_hours();
    let since = v.last_received_ms.unwrap_or(v.created_at_ms);
    let old = hours > 0 && now > since.saturating_add(u64::from(hours) * HOUR_MS);
    let state = match v.state {
        ReceiveState::Missing if v.last_received_ms.is_some() => sleeping_state(ReceiveState::Ok, true, missed == Some(true)),
        s => s,
    };
    match state {
        ReceiveState::Late => (old, false),
        // `Waiting`: the folder has nothing yet (a PC set up wrong never sends a first one)
        ReceiveState::Ok | ReceiveState::Waiting if missed.is_none() => (false, old),
        _ => (open && old, false),
    }
}

/// The resolution of the late notification `key` of `device` closed by a pause or by its
/// alert turned off (both methods): nothing arrived, so never "backups arrive again".
pub(crate) fn late_closed(key: String, device: &str) -> rynas_api_types::notify::NewEvent {
    let mut ev = resolved(NotifyCategory::Backup, "pcbackup", key, format!("No longer waiting for backups from {device}"));
    ev.body = "Its backups are paused or its late alert is off. Nothing new arrived.".into();
    field(code(ev, "pcbackup.late_closed"), "device", device)
}

/// Facts the alerts of one device are worked out from.
struct HealthFacts<'a> {
    list: &'a [ReceivedSnapshot],
    expected: &'a BTreeSet<String>,
    alert_hours: u32,
    receiving: bool,
    space: Option<(u64, u64)>,
    /// One more full set of snapshots, when every size is known.
    full_set_bytes: Option<u64>,
    /// The largest of the recent incremental runs (their own data), when known.
    recent_bytes: Option<u64>,
    /// The low-space error is open now (it steps back to the warning with a margin).
    was_low: bool,
    now_ms: u64,
}

/// The newest complete snapshot of each subvolume, by its receive time (else its creation).
fn newest_by_group(list: &[ReceivedSnapshot]) -> BTreeMap<&str, u64> {
    let mut newest: BTreeMap<&str, u64> = BTreeMap::new();
    for s in list.iter().filter(|s| !s.incomplete && !s.not_subvolume) {
        if let Some(t) = s.received_at_ms.or(s.created_ms) {
            let n = newest.entry(s.group.as_str()).or_insert(t);
            *n = (*n).max(t);
        }
    }
    newest
}

/// The times the alert time of [`issues`] counts from: the newest complete snapshot (the PC
/// late) and the newest of each expected subvolume (one that stopped), ascending. With an
/// alert time of `h` hours each one changes the alerts at `anchor + h + 1 ms`.
fn alert_anchors(f: &HealthFacts) -> Vec<u64> {
    let newest = newest_by_group(f.list);
    let mut v: Vec<u64> = newest
        .values()
        .max()
        .copied()
        .into_iter()
        .chain(f.expected.iter().filter_map(|g| newest.get(g.as_str()).copied()))
        .collect();
    v.sort_unstable();
    v.dedup();
    v
}

/// When the interrupted receive [`issues`] looks at turns into an alert by time alone:
/// failed (none running) or stuck (one running).
fn receive_alert_at(f: &HealthFacts) -> Option<u64> {
    let incomplete = f.list.iter().filter(|s| s.incomplete);
    let pick = if f.receiving {
        incomplete.max_by_key(|s| s.received_at_ms.unwrap_or(0))
    } else {
        incomplete.min_by_key(|s| s.received_at_ms.unwrap_or(0))
    };
    let since = pick?.received_at_ms.unwrap_or(0);
    Some(since.saturating_add(if f.receiving { STUCK_AFTER_MS } else { FAILED_AFTER_MS }).saturating_add(1))
}

/// The next time after `now` a device's alerts change by time alone: its alert time of
/// `hours` (0: none) reached from one of its `anchors` or from `since` (the last receive, else
/// when the folder was made: the "nothing arrives" notification), or `receive_at`.
fn next_alert_ms(anchors: &[u64], since: u64, receive_at: Option<u64>, hours: u32, now: u64) -> Option<u64> {
    let limit = u64::from(hours) * HOUR_MS;
    let by_time: Vec<u64> = if hours > 0 { anchors.iter().copied().chain([since]).map(|a| a.saturating_add(limit).saturating_add(1)).collect() } else { Vec::new() };
    by_time.into_iter().chain(receive_at).filter(|&t| t > now).min()
}

/// The next time after `now` a retention pass could delete more of a folder by time alone,
/// from the `plan` made at `now` (`floor`: the NAS floor it was made with): a kept snapshot's
/// period ends (`until_ms`), the floor's age passes, an interrupted receive gets old enough, a
/// name dated ahead or in a period still to come is reached. Too early costs one pass that
/// finds nothing; `None`: only a new snapshot or other settings change it.
fn retention_due_of(plan: &[RetentionItem], entries: &[Entry], floor: &DeletePolicy, now: u64) -> Option<u64> {
    let by_name: BTreeMap<&str, &Entry> = entries.iter().map(|e| (e.name.as_str(), e)).collect();
    let otime = |name: &str| by_name.get(name).and_then(|e| receive::otime_ms(e));
    plan.iter()
        .filter(|i| i.keep)
        .filter_map(|i| match i.reason {
            RetentionReason::Interrupted => otime(&i.name).map(|t| t.saturating_add(CLEAN_INTERRUPTED_AFTER_MS)),
            RetentionReason::Floor if floor.min_age_days > 0 => {
                otime(&i.name).or_else(|| receive::name_ms(&i.name)).map(|t| t.saturating_add(u64::from(floor.min_age_days) * 24 * HOUR_MS))
            }
            RetentionReason::Future => receive::name_ms(&i.name).map(|t| t.saturating_sub(24 * HOUR_MS).saturating_add(1)),
            // a snapshot in a period still to come (a clock that went back): counted once that
            // period begins
            RetentionReason::Recent if i.until_ms.is_none() => by_name.get(i.name.as_str()).and_then(|e| snap_ms(e)),
            _ => i.until_ms,
        })
        .filter(|&t| t > now)
        .min()
}

/// What is wrong now: late PC, a subvolume that stopped, a failed or stuck receive, low
/// space.
fn issues(f: &HealthFacts) -> Vec<PcIssue> {
    let issue = |code, subject: Option<String>, since_ms: Option<u64>| PcIssue {
        code,
        subject,
        since_ms,
        free_bytes: None,
        needed_bytes: None,
    };
    let mut out = Vec::new();
    let newest = newest_by_group(f.list);
    let limit = u64::from(f.alert_hours) * HOUR_MS;
    if f.alert_hours > 0 && let Some(&last) = newest.values().max() {
        if f.now_ms > last + limit {
            out.push(issue(PcIssueCode::Late, None, Some(last)));
        } else {
            for g in f.expected {
                match newest.get(g.as_str()) {
                    Some(&t) if f.now_ms > t + limit => out.push(issue(PcIssueCode::SubvolumeLate, Some(g.clone()), Some(t))),
                    None => out.push(issue(PcIssueCode::SubvolumeLate, Some(g.clone()), None)),
                    _ => {}
                }
            }
        }
    }
    // while receiving, the newest interrupted entry is the receive running now; otherwise
    // the oldest tells how long a failed one has been there
    let incomplete = f.list.iter().filter(|s| s.incomplete);
    let pick = if f.receiving {
        incomplete.max_by_key(|s| s.received_at_ms.unwrap_or(0))
    } else {
        incomplete.min_by_key(|s| s.received_at_ms.unwrap_or(0))
    };
    if let Some(s) = pick {
        let since = s.received_at_ms.unwrap_or(0);
        if f.receiving && f.now_ms > since + STUCK_AFTER_MS {
            out.push(issue(PcIssueCode::ReceiveStuck, Some(s.name.clone()), Some(since)));
        } else if !f.receiving && f.now_ms > since + FAILED_AFTER_MS {
            out.push(issue(PcIssueCode::ReceiveFailed, Some(s.name.clone()), Some(since)));
        }
    }
    // an error when the next backup would likely be refused (its recent size plus the space a
    // receive keeps free); a warning when only a new full copy would not fit
    if let Some((free, total)) = f.space {
        let next = f.recent_bytes.unwrap_or(0).saturating_add(receive_reserve(total));
        let full = f.full_set_bytes.unwrap_or(total / 100 * LOW_SPACE_PCT);
        // the error steps back only with a margin over its threshold (it moves at every
        // receive): no notification going back and forth
        let low_at = if f.was_low { next.saturating_add((next / 10).max(RECEIVE_RESERVE)) } else { next };
        let found = if free < low_at {
            Some((PcIssueCode::LowSpace, next))
        } else {
            (free < full).then_some((PcIssueCode::SpaceTight, full))
        };
        if let Some((code, needed)) = found {
            out.push(PcIssue {
                free_bytes: Some(free),
                needed_bytes: Some(needed),
                ..issue(code, None, None)
            });
        }
    }
    out
}

// ------------------------------------------------------------------ records

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct Stored {
    description: String,
    path: String,
    public_key: String,
    alert_days: u32,
    delete: DeletePolicy,
    adopted: bool,
    created_at_ms: u64,
    usage: Option<ReceiveUsage>,
    /// [`snapshot_set`] when `usage` was measured: another set now makes it out of date.
    #[serde(default)]
    usage_set: Option<u64>,
    /// The late notification is open.
    #[serde(default)]
    alerted: bool,
    #[serde(default)]
    alert_hours: u32,
    #[serde(default)]
    retention: PcRetention,
    #[serde(default)]
    ignored_groups: Vec<String>,
    /// Measured sizes by the snapshot's subvolume UUID (read-only snapshots: the referenced
    /// size never changes; the exclusive one grows as neighbours go).
    #[serde(default)]
    sizes: BTreeMap<String, SnapshotSize>,
    /// What the space measures found out per snapshot UUID (kept so that the next measure
    /// only compares the neighbours that changed).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    space: BTreeMap<String, rynas_btrfs::pcspace::Known>,
    /// The pairs of neighbours a measure compared (or stopped in) before its line was done:
    /// kept as each one ends, so a measure that stops, fails or meets a changed folder, or a
    /// restart of rynasd, never compares them again. A line measured to its end moves its
    /// numbers into `space` and its pairs leave this.
    #[serde(default, skip_serializing_if = "rynas_btrfs::pcspace::Checkpoint::is_empty")]
    measure_progress: rynas_btrfs::pcspace::Checkpoint,
    /// An agent run received a snapshot and its space is not measured for it yet: the run's
    /// report takes it up ([`PcBackup::agent_run_ended`]); a report that never comes (the
    /// agent stopped, the PC went away) leaves it to a retention pass once no run goes on and
    /// the folder's disks are awake ([`PcBackup::measure_left_backups`]).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    measure_pending: bool,
    /// What the agent sent for each snapshot it delivered (compressed stream bytes, by name;
    /// names no longer in the folder go at the next receive).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    sent: BTreeMap<String, u64>,
    /// The last space measure that failed: (when, why); cleared by one that succeeds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    measure_error: Option<(u64, String)>,
    /// The other open notifications: key → event code.
    #[serde(default)]
    open_alerts: BTreeMap<String, String>,
    #[serde(default)]
    last_prune: Option<PruneRun>,
    /// A pass postponed for a running receive after `last_prune` (cleared by the next real one).
    #[serde(default)]
    prune_postponed_ms: Option<u64>,
    /// Fed by `rynas-agent` over HTTPS (no key line, retention on the NAS).
    #[serde(default)]
    agent: bool,
    /// When the last snapshot arrived, as last seen in the folder ([`PcBackup::keep_view`]):
    /// the late alert goes on from it while the folder cannot be read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_received_ms: Option<u64>,
}

impl Stored {
    /// The rules the NAS applies to deletes: the PC's (through the filter) or, when the NAS
    /// owns retention, the floor of its own deletes (always at least the newest one).
    fn rules(&self) -> DeletePolicy {
        match self.retention.owner {
            RetentionOwner::Pc => self.delete,
            RetentionOwner::Nas => DeletePolicy { allowed: true, keep_last: self.delete.keep_last.max(1), ..self.delete },
        }
    }

    /// The policy written in the key line: when the NAS owns retention the PC can only add
    /// (and clear its own interrupted receives).
    fn key_policy(&self) -> DeletePolicy {
        match self.retention.owner {
            RetentionOwner::Pc => self.delete,
            RetentionOwner::Nas => DeletePolicy { allowed: false, ..self.delete },
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct Registry {
    targets: BTreeMap<String, Stored>,
    /// How fast space measures ran on this NAS (for the time a first measure takes).
    #[serde(default)]
    measure_rates: MeasureRates,
}

/// Tree bytes a full tree search of the reference NAS reads per second: pc-work on a DS920+
/// (J4125, disks, 3.6 GB RAM, idle I/O and nice 19), the first measure of 2026-11-26: trees
/// of 3.98 GB (`@home` 3.22 GB with 2.29 M extents, `@` 0.76 GB) and 18 pairs in 2792 s.
/// That run did not time the parts, so the default holds the pairs too (with
/// [`DEFAULT_PAIR_MS`] it predicts about 47 minutes for it).
const DEFAULT_WALK_TREE_BPS: u64 = 1_500_000;
/// Seconds per pair of neighbours on the reference NAS, in milliseconds (a guess below the
/// run above; replaced by the first measure timed here).
const DEFAULT_PAIR_MS: u64 = 10_000;
/// A part shorter than this says little about the speed: not recorded.
const RATE_MIN_MS: u64 = 5_000;

/// Speeds measured on this NAS (0: none yet). Each new figure is averaged with the kept one,
/// so a busy evening does not throw the estimate off alone.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, Default, PartialEq, Eq)]
struct MeasureRates {
    /// Tree bytes a full tree search reads per second.
    #[serde(default)]
    walk_tree_bps: u64,
    /// Milliseconds per pair of neighbours compared.
    #[serde(default)]
    pair_ms: u64,
}

impl MeasureRates {
    fn walk_bps(&self) -> u64 {
        if self.walk_tree_bps > 0 { self.walk_tree_bps } else { DEFAULT_WALK_TREE_BPS }
    }

    fn pair(&self) -> u64 {
        if self.pair_ms > 0 { self.pair_ms } else { DEFAULT_PAIR_MS }
    }

    /// Expected milliseconds of a full search over `tree_bytes`.
    fn walk_ms(&self, tree_bytes: u64) -> u64 {
        (u128::from(tree_bytes) * 1000 / u128::from(self.walk_bps().max(1))) as u64
    }

    /// Adds what one measure timed: (tree bytes, ms) of its full searches, ms of its pairs.
    fn learn(&mut self, walks: (u64, u64), pairs: (u64, u64)) {
        let mix = |old: u64, new: u64| if old == 0 { new } else { (old + new) / 2 };
        if walks.1 >= RATE_MIN_MS && walks.0 > 0 {
            self.walk_tree_bps = mix(self.walk_tree_bps, (u128::from(walks.0) * 1000 / u128::from(walks.1)) as u64).max(1);
        }
        if pairs.0 > 0 && pairs.1 >= RATE_MIN_MS {
            self.pair_ms = mix(self.pair_ms, pairs.1 / pairs.0).max(1);
        }
    }
}

/// The part of a measure running now.
#[derive(Debug, Clone, Copy)]
struct MeasurePart {
    walk: bool,
    /// Tree bytes of a full search.
    tree: u64,
    expected_ms: u64,
    at: std::time::Instant,
}

/// The time a measure takes, part by part: the progress and what the next estimate learns.
#[derive(Debug, Default)]
struct MeasureClock {
    cur: Option<MeasurePart>,
    /// Expected milliseconds of the parts done.
    done_ms: u64,
    pct: u8,
    pair_no: usize,
    /// (tree bytes, ms) of the full searches done, (count, ms) of the pairs.
    walks: (u64, u64),
    pairs: (u64, u64),
}

impl MeasureClock {
    /// Ends the running part; a line for the log about a full search.
    fn close(&mut self) -> Option<String> {
        let p = self.cur.take()?;
        let ms = p.at.elapsed().as_millis() as u64;
        self.done_ms = self.done_ms.saturating_add(p.expected_ms);
        if p.walk {
            self.walks = (self.walks.0 + p.tree, self.walks.1 + ms);
            Some(format!("full tree search done in {} ({} bytes of tree per second)", human_secs(ms / 1000), u128::from(p.tree) * 1000 / u128::from(ms.max(1))))
        } else {
            self.pairs = (self.pairs.0 + 1, self.pairs.1 + ms);
            None
        }
    }
}

/// "1 h 5 min", "12 min", "40 s": durations in the task log.
fn human_secs(s: u64) -> String {
    match s {
        0..60 => format!("{s} s"),
        60..3600 => format!("{} min", s.div_ceil(60)),
        _ => format!("{} h {} min", s / 3600, (s % 3600) / 60),
    }
}

/// What Measure will do on `lines` and about how long: each full search by its tree size
/// (`tree_bytes`: by the newest snapshot's UUID), each pair at the pair speed.
fn measure_plan(lines: &[Vec<rynas_btrfs::pcspace::Snap>], tree_bytes: &BTreeMap<String, u64>, rates: &MeasureRates, auto: bool) -> PcMeasurePlan {
    use rynas_btrfs::pcspace::{needs_walk, pairs_needed};
    let pairs: usize = lines.iter().map(|l| pairs_needed(l).len()).sum();
    let walked: Vec<u64> = if auto {
        Vec::new()
    } else {
        lines.iter().filter(|l| needs_walk(l)).map(|l| l.last().and_then(|s| tree_bytes.get(&s.uuid)).copied().unwrap_or(0)).collect()
    };
    let walk_tree_bytes = walked.iter().sum::<u64>();
    let ms = rates.walk_ms(walk_tree_bytes).saturating_add(rates.pair().saturating_mul(pairs as u64));
    PcMeasurePlan {
        pairs: pairs as u32,
        walks: walked.len() as u32,
        walk_tree_bytes,
        estimate_s: ms.div_ceil(1000),
        measured_here: if walked.is_empty() { rates.pair_ms > 0 } else { rates.walk_tree_bps > 0 },
    }
}

/// Most times one measure lists its folder again because the snapshots changed under it (a
/// receive, a retention pass, a person deleting one): past it the measure ends in part, the
/// pairs it compared kept for the next one.
const MEASURE_RELISTS: u32 = 4;

/// Least time between two writes of a measure's progress for a pair still being counted (a
/// finished pair is written at once).
const PROGRESS_WRITE_EVERY: Duration = Duration::from_secs(30);

/// The UUIDs of the complete snapshots of line `name` (the subvolume's name before the time)
/// in a listing of the folder.
fn line_members(entries: &[Entry], name: &str) -> BTreeSet<String> {
    entries
        .iter()
        .filter(|e| !e.incomplete())
        .filter_map(|e| {
            let uuid = e.info.as_ref()?.uuid.clone()?;
            let (line, _) = rynas_btrfs::name::split_snapshot_name(&e.name)?;
            (line == name).then_some(uuid)
        })
        .collect()
}

/// The name of a line of snapshots (the subvolume's name before the time).
fn line_name(line: &[rynas_btrfs::pcspace::Snap]) -> String {
    line.first()
        .and_then(|s| s.path.file_name()?.to_str())
        .and_then(rynas_btrfs::name::split_snapshot_name)
        .map(|(l, _)| l.to_string())
        .unwrap_or_default()
}

/// What [`PcBackup::measure`] does with the news of one line measure: the log and the
/// progress of each part, the pairs written into the record as they end, and whether the
/// line's snapshots are still those it began with.
struct MeasureHooks<'a> {
    svc: &'a PcBackup,
    device: &'a str,
    root: &'a Path,
    ctx: &'a rynas_tasks::TaskCtx,
    clock: &'a Mutex<MeasureClock>,
    show: &'a (dyn Fn(&mut MeasureClock) + Sync),
    rates: MeasureRates,
    /// Pairs this measure expects in all (for "pair n of m").
    pairs: usize,
    line: &'a [rynas_btrfs::pcspace::Snap],
    trees: &'a BTreeMap<String, u64>,
    /// The line's name and its snapshots as listed when its measure began.
    name: String,
    listed: BTreeSet<String>,
    /// The newest finished pair written down, and when the progress was last written.
    last_pair: Option<rynas_btrfs::pcspace::PairKey>,
    written: Option<std::time::Instant>,
}

impl MeasureHooks<'_> {
    /// Writes the progress into the device's record (a failed write is said in the log: the
    /// measure goes on, only a later one may compare those pairs again).
    fn keep(&mut self, cp: &rynas_btrfs::pcspace::Checkpoint) {
        let r = self.svc.edit(|reg| {
            if let Some(x) = reg.targets.get_mut(self.device) {
                x.measure_progress = cp.clone();
            }
        });
        if let Err(e) = r {
            self.ctx.log(&format!("keeping the pairs compared so far: {e}"));
        }
        self.written = Some(std::time::Instant::now());
    }
}

impl rynas_btrfs::pcspace::Hooks for MeasureHooks<'_> {
    fn step(&mut self, s: rynas_btrfs::pcspace::Step) {
        let mut c = self.clock.lock().unwrap();
        if let Some(log) = c.close() {
            self.ctx.log(&log);
        }
        let (walk, tree, expected_ms) = match s {
            rynas_btrfs::pcspace::Step::Pair { .. } => {
                c.pair_no += 1;
                self.ctx.log(&format!("comparing pair {} of {}", c.pair_no, self.pairs.max(c.pair_no)));
                (false, 0, self.rates.pair())
            }
            rynas_btrfs::pcspace::Step::Walk { index } => {
                let tree = self.line.get(index).and_then(|s| self.trees.get(&s.uuid)).copied().unwrap_or(0);
                let ms = self.rates.walk_ms(tree);
                self.ctx.log(&format!("full tree search: {tree} bytes of tree, about {}", human_secs(ms.div_ceil(1000))));
                (true, tree, ms)
            }
        };
        c.cur = Some(MeasurePart { walk, tree, expected_ms, at: std::time::Instant::now() });
        (self.show)(&mut c);
    }

    fn reused(&mut self, _newer: usize) {
        // nothing read: its expected time counts as done, there is nothing to learn from it
        let mut c = self.clock.lock().unwrap();
        if let Some(p) = c.cur.take() {
            c.done_ms = c.done_ms.saturating_add(p.expected_ms);
        }
        self.ctx.log("compared by an earlier measure: taken as it is");
        (self.show)(&mut c);
    }

    fn save(&mut self, cp: &rynas_btrfs::pcspace::Checkpoint) {
        // a finished pair at once, a pair still being counted at most every so often
        let newest = cp.pairs.last().map(|p| &p.key);
        let finished = newest.is_some() && newest != self.last_pair.as_ref();
        if finished || self.written.is_none_or(|t| t.elapsed() >= PROGRESS_WRITE_EVERY) {
            self.last_pair = newest.cloned();
            self.keep(cp);
        }
    }

    fn line_moved(&mut self) -> bool {
        // a listing of the folder, no extent read
        let Ok(Some((_, entries, _))) = self.svc.host.scan(self.root) else { return false };
        let moved = line_members(&entries, &self.name) != self.listed;
        if moved {
            self.ctx.log(&format!("{}: its snapshots changed while they were measured (a backup, a retention pass, a delete)", self.name));
        }
        moved
    }
}

/// Called with (device, folder id) when an agent folder is removed.
pub type AgentRemoved = Box<dyn Fn(&str, u64) + Send + Sync>;
/// See [`PcBackup::agent_missed`].
pub type AgentMissed = Box<dyn Fn(&str) -> Option<bool> + Send + Sync>;
/// See [`PcBackup::agent_paused`].
pub type AgentPaused = Box<dyn Fn(&str) -> bool + Send + Sync>;
/// See [`PcBackup::agent_running`].
pub type AgentRunning = Box<dyn Fn(&str) -> Option<u64> + Send + Sync>;
/// See [`PcBackup::agent_link`].
pub type AgentLink = Box<dyn Fn(&str) -> Result<(), String> + Send + Sync>;

/// A cached scan of [`PcBackup::agent_facts`]: folder mtime, when, runs, readiness.
type FolderFacts = (Option<std::time::SystemTime>, std::time::Instant, u32, BareMetal);
/// How long [`PcBackup::agent_facts`] trusts a scan of an unchanged folder (free space and
/// manifests still come in within this).
const FACTS_FOR: Duration = Duration::from_secs(60);

/// A btrfs PC's folder as its agent record shows it ([`PcBackup::agent_facts`]).
#[derive(Debug, Clone)]
pub struct AgentFolder {
    pub alert_hours: u32,
    pub retention: Retention,
    pub keep_last: u32,
    pub min_age_days: u32,
    pub runs: u32,
    pub bare_metal: BareMetal,
}

pub struct PcBackup {
    pub ops: Arc<Ops>,
    pub host: Arc<dyn ReceiveHost>,
    pub notifier: Arc<dyn Notifier>,
    pub state_dir: PathBuf,
    pub admins: AdminPolicy,
    /// This NAS' host name, followed when it changes ([`PcBackup::set_hostname`]).
    hostname: Mutex<String>,
    reg: Mutex<Registry>,
    /// One change at a time (create, update, remove rewrite the keys file; retention passes
    /// and snapshot deletes).
    change: tokio::sync::Mutex<()>,
    /// Manifests read from snapshots, by subvolume UUID (received snapshots are read-only:
    /// what a snapshot holds never changes). `None`: the snapshot has none.
    manifests: Mutex<BTreeMap<String, Option<ManifestRead>>>,
    /// Agent receives running now (all PCs, at most [`MAX_RECEIVES`]).
    receives: std::sync::atomic::AtomicUsize,
    /// Restore sends running now: the devices (one stream per PC), at most [`MAX_SENDS`].
    sending: Mutex<BTreeSet<String>>,
    /// Told when an agent folder goes (device, folder id): the PC records bound to it are
    /// revoked or fall back to the files method (set once at start, [`crate::pc_agent`]).
    pub on_agent_removed: std::sync::OnceLock<AgentRemoved>,
    /// Whether the live agent paired under a device name missed a backup while the PC was on
    /// (`None`: no live agent, nothing tells whether the PC is on), set once at start
    /// ([`crate::pc_agent::PcAgent::bind_btrfs`]).
    pub agent_missed: std::sync::OnceLock<AgentMissed>,
    /// Whether the backups of the live agent paired under a device name are paused (its own
    /// plan, or every task of the NAS), set once at start
    /// ([`crate::pc_agent::PcAgent::bind_btrfs`]).
    pub agent_paused: std::sync::OnceLock<AgentPaused>,
    /// When the run the live agent of a device is sending now started (`None`: no run going),
    /// set once at start ([`crate::pc_agent::PcAgent::bind_btrfs`]).
    pub agent_running: std::sync::OnceLock<AgentRunning>,
    /// Moves the PC paired under a device name to its new agent folder (btrfs method), for
    /// `pcbackup.create` with `link_device`; set once at start
    /// ([`crate::pc_agent::PcAgent::bind_btrfs`]).
    pub agent_link: std::sync::OnceLock<AgentLink>,
    /// [`Self::agent_facts`]' last scan per device: (folder mtime, when, runs, readiness).
    facts: Mutex<BTreeMap<String, FolderFacts>>,
    /// Space measures running, by device: the task, and whether it was asked again meanwhile
    /// (it then measures once more at its end; `true`: someone asked, full searches allowed).
    measuring: Mutex<BTreeMap<String, (String, Option<bool>)>>,
    /// The freshness check's last view of each device's folder: used while the folder's
    /// disks sleep (nothing arrived then: a receive wakes them), so the check reads nothing
    /// from a sleeping volume; and what the retention timer predicts from.
    last_views: Mutex<BTreeMap<String, PcTarget>>,
    /// Since when the retention pass of a device waits for its folder's disks.
    prune_deferred: Mutex<BTreeMap<String, u64>>,
    /// Whether a folder's disks spin (`None`: [`crate::disk_standby::path_awake`]; tests set
    /// their own).
    awake_probe: Mutex<Option<AwakeProbe>>,
    /// What changes each device's alerts and retention by time alone, from the last look at
    /// its folder ([`Self::keep_view`], [`Self::prune`]): the retention timer sleeps until
    /// the earliest ([`Self::next_pass_ms`]).
    due: Mutex<BTreeMap<String, Due>>,
    /// A pass is wanted as soon as the timer allows (the disks of a folder waiting for them
    /// woke up); cleared when a pass starts.
    pass_wanted: std::sync::atomic::AtomicBool,
    /// Re-arms the retention timer ([`spawn_retention_timer`]): a change of the records, a
    /// new view of a folder, an agent's contact.
    retention_wake: tokio::sync::Notify,
}

/// What changes one device's alerts and retention by time alone ([`PcBackup::next_pass_ms`]).
#[derive(Debug, Clone, Default)]
struct Due {
    /// The times its alert time counts from, from the last view: the newest complete snapshot
    /// and the newest of each expected subvolume ([`alert_anchors`]).
    anchors: Vec<u64>,
    /// An interrupted receive counts as failed, or a running one as stuck, at this time.
    receive_at: Option<u64>,
    /// The retention lets one more snapshot go at this time (from the last pass's plan).
    retention: Option<u64>,
    /// The retention settings that plan was made with: other settings now make it unknown.
    retention_for: Option<(PcRetention, DeletePolicy)>,
    /// When the folder was last looked at.
    seen_ms: u64,
}

/// See [`PcBackup::set_awake_probe`].
pub type AwakeProbe = Arc<dyn Fn(&str) -> bool + Send + Sync>;

/// How long the retention pass of a folder waits for its sleeping disks before it runs anyway
/// (a receive runs the pass at once, and the timer follows the disks: this is the backstop).
pub const PRUNE_ASLEEP_DEADLINE_MS: u64 = 24 * 3_600_000;

/// Whether the retention pass of a folder runs now: its disks are awake, or it has waited for
/// them since `deferred_since` for [`PRUNE_ASLEEP_DEADLINE_MS`].
pub fn prune_now(awake: bool, deferred_since: Option<u64>, now_ms: u64) -> bool {
    awake || deferred_since.is_some_and(|s| now_ms.saturating_sub(s) >= PRUNE_ASLEEP_DEADLINE_MS)
}

/// Deletes each snapshot of a retention pass with `delete`: one that cannot go (busy,
/// mounted elsewhere) never stops the others, which every later pass would otherwise meet
/// behind it in the same order, its folder filling meanwhile. Returns those deleted and, when
/// some failed, how many of all with the first error.
fn delete_each<'a>(items: &[&'a RetentionItem], mut delete: impl FnMut(&RetentionItem) -> Result<(), String>) -> (Vec<&'a RetentionItem>, Option<String>) {
    let (mut done, mut failed, mut first) = (Vec::new(), 0usize, None);
    for &i in items {
        match delete(i) {
            Ok(()) => done.push(i),
            Err(e) => {
                failed += 1;
                first.get_or_insert(format!("{}: {e}", i.name));
            }
        }
    }
    (done, first.map(|e| format!("{failed} of {} not deleted, first {e}", items.len())))
}

/// Most manifests remembered (a few per device).
const MANIFEST_CACHE: usize = 256;

/// One device as the API shows it.
struct View {
    target: PcTarget,
    list: Vec<ReceivedSnapshot>,
    runs: Vec<PcRun>,
    quota: bool,
    /// The folder's listing the view was made from (`None`: no folder), for what else a
    /// look needs of it without reading the folder again.
    entries: Option<Vec<Entry>>,
    /// What the alert time counts from ([`alert_anchors`]) and when an interrupted receive
    /// turns into an alert ([`receive_alert_at`]): kept with the view for the retention timer.
    anchors: Vec<u64>,
    receive_at: Option<u64>,
}

pub type PbState = Option<Arc<PcBackup>>;

impl PcBackup {
    pub fn new(
        ops: Arc<Ops>,
        host: Arc<dyn ReceiveHost>,
        notifier: Arc<dyn Notifier>,
        state_dir: PathBuf,
        admins: AdminPolicy,
        hostname: String,
    ) -> Arc<Self> {
        let path = Self::reg_path(&state_dir);
        let reg: Registry = match std::fs::read(&path).and_then(|b| Ok(serde_json::from_slice(&b)?)) {
            Ok(r) => r,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Registry::default(),
            Err(e) => {
                // kept aside: the next write would replace it (the folders and their keys)
                let aside = path.with_extension(format!("json.unreadable-{}", rynas_tasks::now_ms()));
                let kept = std::fs::rename(&path, &aside);
                tracing::error!("pc backup: {} cannot be read ({e}): starting without folders; the file is kept as {} ({kept:?})", path.display(), aside.display());
                Registry::default()
            }
        };
        Arc::new(Self {
            ops,
            host,
            notifier,
            state_dir,
            admins,
            hostname: Mutex::new(hostname),
            reg: Mutex::new(reg),
            change: tokio::sync::Mutex::new(()),
            manifests: Mutex::new(BTreeMap::new()),
            receives: std::sync::atomic::AtomicUsize::new(0),
            sending: Mutex::new(BTreeSet::new()),
            on_agent_removed: std::sync::OnceLock::new(),
            agent_missed: std::sync::OnceLock::new(),
            agent_paused: std::sync::OnceLock::new(),
            agent_running: std::sync::OnceLock::new(),
            agent_link: std::sync::OnceLock::new(),
            facts: Mutex::new(BTreeMap::new()),
            measuring: Mutex::new(BTreeMap::new()),
            last_views: Mutex::new(BTreeMap::new()),
            prune_deferred: Mutex::new(BTreeMap::new()),
            awake_probe: Mutex::new(None),
            due: Mutex::new(BTreeMap::new()),
            pass_wanted: std::sync::atomic::AtomicBool::new(false),
            retention_wake: tokio::sync::Notify::new(),
        })
    }

    fn reg_path(state_dir: &Path) -> PathBuf {
        state_dir.join("pcbackup/targets.json")
    }

    /// This NAS' host name (the default host of the setup snippets).
    pub fn hostname(&self) -> String {
        self.hostname.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// The host name changed (an apply of `system.hostname`).
    pub fn set_hostname(&self, name: &str) {
        *self.hostname.lock().unwrap_or_else(|e| e.into_inner()) = name.to_string();
    }

    /// Changes the records and saves them; undone when saving fails.
    fn edit(&self, f: impl FnOnce(&mut Registry)) -> Result<(), String> {
        let mut g = self.reg.lock().unwrap();
        let before = g.clone();
        f(&mut g);
        let p = Self::reg_path(&self.state_dir);
        let r = p
            .parent()
            .map_or(Ok(()), std::fs::create_dir_all)
            .map_err(|e| e.to_string())
            .and_then(|()| write_file(&p, &serde_json::to_string_pretty(&*g).unwrap_or_default(), 0o600));
        if r.is_err() {
            *g = before;
        } else {
            // a folder made, moved or removed, new alert or retention settings: the retention
            // timer looks at its next time again
            self.retention_wake.notify_one();
        }
        r
    }

    fn stored(&self, device: &str) -> Res<Stored> {
        self.reg
            .lock()
            .unwrap()
            .targets
            .get(device)
            .cloned()
            .ok_or_else(|| Error::not_found(format!("no PC backup target {device}")))
    }

    /// The keys file from the records.
    fn keys_text(&self) -> String {
        let reg = self.reg.lock().unwrap();
        let lines: Vec<String> = reg
            .targets
            .iter()
            .filter(|(_, t)| !t.agent)
            .filter_map(|(d, t)| {
                let (k, b) = receive::parse_public_key(&t.public_key).ok()?;
                let pins: Vec<String> = pinned_names(Path::new(&t.path)).into_iter().collect();
                Some(receive::key_line(d, &t.path, &t.key_policy(), &pins, &k, &b))
            })
            .collect();
        receive::authorized_keys(&lines)
    }

    /// The manifest in the newest snapshot of some subvolume (the root one first), read once
    /// per snapshot.
    fn find_manifest(&self, root: &Path, entries: &[Entry], parents: &BTreeSet<String>) -> Option<(String, Option<u64>, ManifestRead)> {
        let mut names: Vec<&Entry> = entries.iter().filter(|e| parents.contains(&e.name)).collect();
        let rootish = |e: &Entry| {
            let g = rynas_btrfs::name::split_snapshot_name(&e.name).map(|x| x.0).unwrap_or_default();
            !matches!(g, "@" | "root" | "rootfs" | "@root")
        };
        names.sort_by_key(|e| rootish(e));
        for e in names {
            let key = e.info.as_ref().and_then(|i| i.uuid.clone()).unwrap_or_else(|| format!("{}/{}", root.display(), e.name));
            let cached = self.manifests.lock().unwrap().get(&key).cloned();
            let read = match cached {
                Some(r) => r,
                None => {
                    let r = match self.host.read_manifest(root, &e.name) {
                        Ok(Some(b)) => Some(parse_manifest(&b)),
                        Ok(None) => None,
                        Err(m) => {
                            tracing::info!("pc backup: manifest of {}/{}: {m}", root.display(), e.name);
                            Some(Err((BareMetalCode::ManifestInvalid, None)))
                        }
                    };
                    let mut c = self.manifests.lock().unwrap();
                    if c.len() >= MANIFEST_CACHE {
                        c.clear();
                    }
                    c.insert(key, r.clone());
                    r
                }
            };
            if let Some(r) = read {
                // the time in its name, by the PC's clock as the manifest's: a snapshot sent
                // days after it was taken, or a PC with a wrong clock, has no stale manifest
                return Some((e.name.clone(), snap_ms(e), r));
            }
        }
        None
    }

    fn view(&self, device: &str, t: &Stored, now_ms: u64) -> View {
        self.view_with(device, t, now_ms, true)
    }

    /// [`Self::view`]; `ask_agent` false leaves the agent's word on lateness out (the agent's
    /// side asks while it builds its own view: no call back into it).
    fn view_with(&self, device: &str, t: &Stored, now_ms: u64, ask_agent: bool) -> View {
        let root = Path::new(&t.path);
        let scan = self.host.scan(root);
        let present = matches!(scan, Ok(Some(_)));
        let entries = match scan {
            Ok(Some((_, e, _))) => e,
            _ => Vec::new(),
        };
        let mut s = receive::summarize(&entries, &t.rules(), now_ms);
        let quota = if present { self.host.quota_sizes(root, &entries) } else { None };
        for (snap, e) in s.list.iter_mut().zip(&entries) {
            snap.size = match (&quota, e.info.as_ref().and_then(|i| i.uuid.as_ref())) {
                (Some(q), _) => q.get(&e.name).map(|&(r, x)| SnapshotSize {
                    referenced_bytes: r,
                    exclusive_bytes: x,
                    read_at_ms: now_ms,
                    from_quota: true,
                }),
                (None, Some(uuid)) => t.sizes.get(uuid).copied(),
                (None, None) => None,
            };
            snap.sent_bytes = t.sent.get(&e.name).copied();
        }
        let complete: BTreeSet<String> = s
            .list
            .iter()
            .filter(|x| !x.incomplete && !x.not_subvolume)
            .map(|x| x.group.clone())
            .collect();
        let parents = receive::parents(&entries, now_ms);
        let manifest = if present { self.find_manifest(root, &entries, &parents) } else { None };
        let expected = expected_of(manifest.as_ref().map(|m| &m.2), &complete, &t.ignored_groups);
        let mut runs = runs(&s.list, &expected);
        // the run the PC's agent is sending now (its snapshots are named in whole minutes, so
        // the newest run made since a minute before it started): what it lacks is still to come
        if let Some(since) = self.running_since(device)
            && let Some(r) = runs.first_mut().filter(|r| r.created_ms.is_some_and(|c| c.saturating_add(120_000) >= since))
        {
            r.in_progress = true;
        }
        let space = if present { self.host.space(root) } else { None };
        let receiving = present && self.host.receiving(root);
        let full_set_bytes = s
            .list
            .iter()
            .filter(|x| x.parent && expected.contains(&x.group))
            .map(|x| x.size.map(|z| z.referenced_bytes))
            .sum::<Option<u64>>()
            .filter(|&b| b > 0);
        // what a recent incremental run added: the own data of the newest three runs (the
        // oldest run holds the base, never an increment)
        let increments = &runs[..runs.len().saturating_sub(1)];
        let recent_bytes = increments.iter().filter(|r| !r.incomplete).take(3).map(|r| r.exclusive_bytes).collect::<Option<Vec<u64>>>().and_then(|v| v.into_iter().max());
        let alert_hours = alert_hours(t.alert_hours, t.alert_days);
        let facts = HealthFacts {
            list: &s.list,
            expected: &expected,
            alert_hours,
            receiving,
            space,
            full_set_bytes,
            recent_bytes,
            was_low: t.open_alerts.get("space").map(String::as_str) == Some("pcbackup.low_space"),
            now_ms,
        };
        let mut issues = if present { issues(&facts) } else { Vec::new() };
        // what changes the alerts by time alone (the retention timer's next look)
        let (anchors, receive_at) = if present { (alert_anchors(&facts), receive_alert_at(&facts)) } else { (Vec::new(), None) };
        // a folder that overlaps a shared folder (made before rynas refused it): said, never
        // left silent; the file manager keeps that share read-only for administrators
        // the same with a user's home or the apps' data (the homes folder or Docker moved
        // over it since): asked anew at every look, so a settings change shows at once
        let folder = [(device.to_string(), t.path.clone())];
        let others = self.host.home_dirs().into_iter().chain(self.app_dirs()).map(|d| (d.clone(), d));
        for (share, _) in overlapping_shares(&folder, &self.shares().into_iter().chain(others).collect::<Vec<_>>()) {
            issues.push(PcIssue { code: PcIssueCode::SharedFolder, subject: Some(share), since_ms: None, free_bytes: None, needed_bytes: None });
        }
        // late only when the PC was on while a backup was due (its agent asked for the plan);
        // without a live agent nothing tells, and a PC that is merely off is never late
        let missed = present && t.agent && ask_agent && self.missed(device) == Some(true);
        let state = match (present, s.last_received_ms) {
            (false, _) => ReceiveState::Missing,
            _ if missed => ReceiveState::Late,
            (true, None) => ReceiveState::Waiting,
            (true, Some(_)) => ReceiveState::Ok,
        };
        // "nothing for so long" is the state's to say (late, or how long nothing arrived)
        if !missed {
            issues.retain(|i| i.code != PcIssueCode::Late);
        }
        // the newest run that brought something complete (not a receive still going, nor the
        // run the agent is still sending)
        let newest_run = runs.iter().filter(|r| !r.in_progress).find(|r| {
            r.snapshots.iter().any(|n| s.list.iter().any(|x| &x.name == n && !x.incomplete))
        });
        let pc_size = manifest.as_ref().and_then(|m| m.2.as_ref().ok()).and_then(|m| m.pc_size);
        let bare_metal = bare_metal(&complete, manifest, newest_run);
        // the measured space no longer matches what is there: snapshots came or went (a
        // receive, a retention pass, a delete from the PC or by hand); records from before the
        // set was kept compare times
        let usage_stale = present
            && t.usage.is_some_and(|u| match t.usage_set {
                Some(set) => set != snapshot_set(&entries),
                None => {
                    s.list.iter().any(|x| !x.incomplete && x.received_at_ms.is_some_and(|r| r > u.read_at_ms))
                        || t.last_prune.as_ref().is_some_and(|p| p.deleted > 0 && p.at_ms > u.read_at_ms)
                }
            });
        let fp = receive::parse_public_key(&t.public_key)
            .ok()
            .and_then(|(k, b)| receive::fingerprint(&b).map(|f| format!("{k} {f}")));
        let target = PcTarget {
            device: device.to_string(),
            description: t.description.clone(),
            path: t.path.clone(),
            public_key: t.public_key.clone(),
            key_fingerprint: fp,
            alert_days: t.alert_days,
            delete: t.delete,
            adopted: t.adopted,
            created_at_ms: t.created_at_ms,
            state,
            snapshots: s.list.iter().filter(|x| !x.incomplete && !x.not_subvolume).count() as u32,
            incomplete: s.incomplete,
            // a folder that cannot be read: as last seen
            last_received_ms: if present { s.last_received_ms } else { t.last_received_ms },
            groups: s.groups,
            usage: t.usage,
            usage_stale,
            alert_hours: t.alert_hours,
            retention: t.retention.clone(),
            ignored_groups: t.ignored_groups.clone(),
            issues,
            bare_metal,
            free_bytes: space.map(|x| x.0),
            volume_bytes: space.map(|x| x.1),
            receiving,
            // a pass skipped for a receive was stored as a failed pass before: postponed
            last_prune: t.last_prune.clone().filter(|r| !old_postponed(r)),
            prune_postponed_ms: t.prune_postponed_ms.or_else(|| t.last_prune.as_ref().filter(|r| old_postponed(r)).map(|r| r.at_ms)),
            agent: t.agent,
            runs: runs.len() as u32,
            measure: PcMeasure {
                task: self.measuring_task(device),
                error: t.measure_error.as_ref().map(|e| e.1.clone()),
                error_at_ms: t.measure_error.as_ref().map(|e| e.0),
            },
            pc_size,
        };
        View { target, list: s.list, runs, quota: quota.is_some(), entries: present.then_some(entries), anchors, receive_at }
    }

    /// The space measure of `device` running now.
    fn measuring_task(&self, device: &str) -> Option<String> {
        let m = self.measuring.lock().unwrap();
        let id = &m.get(device)?.0;
        self.ops.tasks.get(id).filter(|i| !i.status.is_finished()).map(|_| id.clone())
    }

    /// The tree size of the newest snapshot of each line a measure has to search in full
    /// (nothing measured of it yet), by UUID: the cost of the first measure.
    fn walk_trees(&self, root: &Path, entries: &[Entry], lines: &[Vec<rynas_btrfs::pcspace::Snap>]) -> BTreeMap<String, u64> {
        let by_uuid: BTreeMap<&str, u64> = entries.iter().filter_map(|e| e.info.as_ref()).filter_map(|i| Some((i.uuid.as_deref()?, i.root_id))).collect();
        let wanted: Vec<(String, u64)> = lines
            .iter()
            .filter(|l| rynas_btrfs::pcspace::needs_walk(l))
            .filter_map(|l| l.last())
            .filter_map(|s| Some((s.uuid.clone(), *by_uuid.get(s.uuid.as_str())?)))
            .collect();
        if wanted.is_empty() {
            return BTreeMap::new();
        }
        let sizes = self.host.tree_sizes(root, &wanted.iter().map(|w| w.1).collect::<Vec<_>>());
        wanted.into_iter().filter_map(|(uuid, id)| Some((uuid, *sizes.get(&id)?))).collect()
    }

    /// What Measure would do now for `t` and about how long, from the folder's `entries`.
    fn plan_measure(&self, t: &Stored, entries: &[Entry]) -> PcMeasurePlan {
        let root = Path::new(&t.path);
        let lines = space_lines(root, entries, &t.space);
        let trees = self.walk_trees(root, entries, &lines);
        let rates = self.reg.lock().unwrap().measure_rates;
        measure_plan(&lines, &trees, &rates, false)
    }

    /// Starts the space measure of `device` (one task, `pcbackup.usage`), or answers the one
    /// running. `auto` (a new backup landed): only where it changed, never a full tree
    /// search, and nothing when the device was never measured; while one runs, it measures
    /// once more at its end.
    fn start_measure(self: &Arc<Self>, device: &str, who: &str, auto: bool) -> Res<Option<String>> {
        let t = self.stored(device)?;
        if auto && t.space.is_empty() {
            return Ok(None);
        }
        let mut m = self.measuring.lock().unwrap();
        if let Some(x) = m.get_mut(device)
            && self.ops.tasks.get(&x.0).is_some_and(|i| !i.status.is_finished())
        {
            // once more at its end; a full one when someone asked (the running one may be
            // the backup's, which never searches a whole snapshot)
            x.1 = Some(x.1.unwrap_or(false) || !auto);
            return Ok(Some(x.0.clone()));
        }
        let (s, dev) = (self.clone(), device.to_string());
        // the entry is written before the task can look at it: the lock is held until then
        let id = self.ops.tasks.spawn("pcbackup.usage", who, move |ctx| async move {
            let mut auto = auto;
            loop {
                let (s2, ctx2, d) = (s.clone(), ctx.clone(), dev.clone());
                let r = tokio::task::spawn_blocking(move || s2.measure(&d, auto, &ctx2)).await.map_err(|e| e.to_string()).and_then(|r| r);
                let again = {
                    let mut m = s.measuring.lock().unwrap();
                    // asked again meanwhile: run once more whatever this one gave (a Measure
                    // asked while the backup's own failed is still owed to the person)
                    match m.get_mut(&dev) {
                        Some(x) if x.0 == ctx.id() && x.1.is_some() && !ctx.is_cancelled() => {
                            auto = !x.1.take().unwrap_or(false);
                            true
                        }
                        Some(x) if x.0 == ctx.id() => {
                            m.remove(&dev);
                            false
                        }
                        _ => false,
                    }
                };
                if again {
                    ctx.log("asked again meanwhile (a new backup, or Measure): once more");
                    continue;
                }
                // the outcome stays with the PC (list and drawer) until the next measure
                if !ctx.is_cancelled() {
                    let err = r.as_ref().err().map(|e| (rynas_tasks::now_ms(), e.clone()));
                    let _ = s.edit(|reg| {
                        if let Some(x) = reg.targets.get_mut(&dev) {
                            x.measure_error = err;
                        }
                    });
                }
                return r;
            }
        })?;
        m.insert(device.to_string(), (id.clone(), None));
        Ok(Some(id))
    }

    /// One space measure of `device` (blocking): the lines of snapshots, the pairs of
    /// neighbours not compared before, then the figures of the list and of every snapshot.
    /// The pairs are written into the record as they end and each line's numbers as it is
    /// done ([`Self::measure_lines`]); the figures people see only from a measure of every
    /// line of one listing.
    fn measure(&self, device: &str, auto: bool, ctx: &rynas_tasks::TaskCtx) -> Result<(), String> {
        // never side by side with a Space scan's extent measure ([`MEASURE_TURN`]); the record
        // is read after the wait
        let Some(_turn) = self.host.measure_turn(&|| ctx.is_cancelled(), &|l| ctx.log(l)) else {
            return Err("cancelled".into());
        };
        let rates = self.reg.lock().unwrap().measure_rates;
        // progress by the expected time of each part (a full search can take most of it):
        // the part running counts as it goes, up to 95 % of what it should take
        let clock = Mutex::new(MeasureClock::default());
        let total_ms = std::sync::atomic::AtomicU64::new(1);
        let show = |c: &mut MeasureClock| {
            let total = total_ms.load(std::sync::atomic::Ordering::Relaxed).max(1);
            let inside = c.cur.map_or(0, |p| (p.at.elapsed().as_millis() as u64).min(p.expected_ms * 95 / 100));
            let pct = (c.done_ms.saturating_add(inside) * 100 / total).min(99) as u8;
            if pct > c.pct {
                c.pct = pct;
                ctx.progress(pct);
            }
        };
        // the progress also moves inside a long part (a task event only when the percentage
        // changes); the thread ends with the measure
        let (tick, ticks) = std::sync::mpsc::channel::<()>();
        let res = std::thread::scope(|sc| {
            let (show, clock) = (&show, &clock);
            sc.spawn(move || {
                while let Err(std::sync::mpsc::RecvTimeoutError::Timeout) = ticks.recv_timeout(Duration::from_secs(15)) {
                    show(&mut clock.lock().unwrap());
                }
            });
            let r = self.measure_lines(device, auto, ctx, rates, clock, show, &total_ms);
            drop(tick);
            r
        });
        {
            // what this measure timed makes the next estimate (a part cut short by a failure,
            // a change of the folder or Stop says nothing)
            let mut c = clock.lock().unwrap();
            if matches!(res, Ok(Some(_)))
                && let Some(log) = c.close()
            {
                ctx.log(&log);
            }
            if c.walks.0 > 0 || c.pairs.0 > 0 {
                let (walks, pairs) = (c.walks, c.pairs);
                let _ = self.edit(|reg| reg.measure_rates.learn(walks, pairs));
            }
        }
        // ended early (nothing an automatic measure may do, or a folder that kept changing):
        // already said in the log
        let Some((entries, lines, res, cp)) = res.map_err(|e| if ctx.is_cancelled() { "cancelled".to_string() } else { e })? else {
            return Ok(());
        };
        let now = rynas_tasks::now_ms();
        let (mut space, mut sizes) = (BTreeMap::new(), BTreeMap::new());
        let (mut union, mut held, mut own) = (0u64, 0u64, 0u64);
        for (line, r) in lines.iter().zip(&res) {
            union = union.saturating_add(r.union);
            for (snap, k) in line.iter().zip(&r.known) {
                let (d, x) = (k.distinct.unwrap_or(0), k.exclusive.as_ref().map_or(0, |e| e.bytes));
                held = held.saturating_add(d);
                own = own.saturating_add(x);
                sizes.insert(snap.uuid.clone(), SnapshotSize { referenced_bytes: d, exclusive_bytes: x, read_at_ms: now, from_quota: false });
                space.insert(snap.uuid.clone(), k.clone());
            }
        }
        let u = ReceiveUsage { total_bytes: held, exclusive_bytes: own, shared_bytes: union.saturating_sub(own), read_at_ms: now };
        let set = snapshot_set(&entries);
        self.edit(|reg| {
            if let Some(x) = reg.targets.get_mut(device) {
                x.usage = Some(u);
                x.usage_set = Some(set);
                x.sizes = sizes;
                // only the snapshots there now (the numbers of those gone leave the record)
                x.space = space;
                // the pairs of snapshots gone or changed leave too (also with no line left)
                x.measure_progress = cp;
            }
        })?;
        ctx.progress(100);
        ctx.log(&format!(
            "{device}: {union} bytes on disk ({own} held by one snapshot alone, {} shared), {held} bytes of data in the snapshots",
            union.saturating_sub(own)
        ));
        Ok(())
    }

    /// The line measures of [`Self::measure`]: every line of a listing of the folder, the
    /// pairs taken from the record's progress where an earlier measure compared them. Each
    /// pair is written into the record as it ends, each line's numbers as it is done (its
    /// pairs then leave the progress). A snapshot that went away meanwhile (a retention pass,
    /// a person deleting it), or a line that changed under a comparison (a receive), is no
    /// error: the folder is listed again and the measure goes on with what it already has,
    /// at most [`MEASURE_RELISTS`] times; one more change ends it in part. Returns the last
    /// listing, its lines, their numbers and the progress left (pruned to that listing);
    /// `None` when it ended early (said in the log).
    #[allow(clippy::too_many_arguments, clippy::type_complexity)]
    fn measure_lines(
        &self,
        device: &str,
        auto: bool,
        ctx: &rynas_tasks::TaskCtx,
        rates: MeasureRates,
        clock: &Mutex<MeasureClock>,
        show: &(dyn Fn(&mut MeasureClock) + Sync),
        total_ms: &std::sync::atomic::AtomicU64,
    ) -> Result<Option<(Vec<Entry>, Vec<Vec<rynas_btrfs::pcspace::Snap>>, Vec<rynas_btrfs::pcspace::LineSpace>, rynas_btrfs::pcspace::Checkpoint)>, String> {
        use rynas_btrfs::extents::WalkError;
        use rynas_btrfs::pcspace::needs_walk;
        let mut relists = 0u32;
        loop {
            let t = self.stored(device).map_err(|e| e.2)?;
            let root = Path::new(&t.path);
            let Some((_, entries, _)) = self.host.scan(root)? else {
                return Err(format!("{}: no such folder", t.path));
            };
            let lines = space_lines(root, &entries, &t.space);
            let walks = lines.iter().filter(|l| needs_walk(l)).count();
            let snaps: usize = lines.iter().map(Vec::len).sum();
            if auto && walks > 0 {
                ctx.log(&format!("{device}: a subvolume was never measured; Measure space measures it (a full tree search)"));
                return Ok(None);
            }
            let trees = self.walk_trees(root, &entries, &lines);
            let plan = measure_plan(&lines, &trees, &rates, auto);
            // the pairs compared before that still describe snapshots there, unchanged
            let mut cp = t.measure_progress.clone();
            let present: BTreeMap<String, u64> = entries.iter().filter_map(|e| e.info.as_ref()).filter_map(|i| Some((i.uuid.clone()?, i.generation))).collect();
            cp.retain_present(&present);
            let kept = cp.pairs.len();
            let pairs = {
                let c = clock.lock().unwrap();
                total_ms.store(c.done_ms.saturating_add(plan.estimate_s.saturating_mul(1000)).max(1), std::sync::atomic::Ordering::Relaxed);
                c.pair_no + plan.pairs as usize
            };
            let earlier = if kept > 0 { format!(" ({kept} pairs compared by an earlier measure are taken as they are)") } else { String::new() };
            if relists == 0 {
                ctx.log(&format!(
                    "{device}: {snaps} snapshots in {} subvolumes; {} pairs of neighbours to compare, {} full tree searches{earlier}",
                    lines.len(),
                    plan.pairs,
                    plan.walks
                ));
                let speed = if plan.measured_here { "speeds measured on this NAS" } else { "speeds of the reference NAS" };
                ctx.log(&format!("expected: about {} ({} bytes of trees to search; {speed})", human_secs(plan.estimate_s), plan.walk_tree_bytes));
                let incomplete = entries.iter().filter(|e| e.incomplete()).count();
                if incomplete > 0 {
                    ctx.log(&format!("{incomplete} interrupted receives are not counted"));
                }
            } else {
                ctx.log(&format!("{device}: listed again: {snaps} snapshots in {} subvolumes; {} pairs of neighbours left to compare{earlier}", lines.len(), plan.pairs));
            }
            let mut out = Vec::with_capacity(lines.len());
            let mut changed = None;
            for line in &lines {
                let name = line_name(line);
                let listed = line_members(&entries, &name);
                let mut hooks = MeasureHooks { svc: self, device, root, ctx, clock, show, rates, pairs, line, trees: &trees, name, listed, last_pair: None, written: None };
                let r = self.host.measure_line(line, !auto, &|| ctx.is_cancelled(), &|l| ctx.log(l), &mut cp, &mut hooks);
                match r {
                    Ok(r) => {
                        if r.reused > 0 {
                            ctx.log(&format!("{}: {} pairs taken from an earlier measure", hooks.name, r.reused));
                        }
                        // the line's numbers are kept with its snapshots now, and its pairs
                        // leave the progress in the same write
                        let uuids: BTreeSet<&str> = line.iter().map(|s| s.uuid.as_str()).collect();
                        cp.forget(&uuids);
                        self.edit(|reg| {
                            if let Some(x) = reg.targets.get_mut(device) {
                                x.space.extend(line.iter().map(|s| s.uuid.clone()).zip(r.known.iter().cloned()));
                                x.measure_progress = cp.clone();
                            }
                        })?;
                        out.push(r);
                    }
                    Err(e) => {
                        // what it compared stays, however it ended
                        hooks.keep(&cp);
                        if ctx.is_cancelled() {
                            return Err("cancelled".into());
                        }
                        match e {
                            // the line changed under a comparison (the pair that ended is kept)
                            WalkError::Stopped => {
                                if let Some(log) = clock.lock().unwrap().close() {
                                    ctx.log(&log);
                                }
                                changed = Some(format!("the snapshots of {} changed", hooks.name));
                            }
                            // a snapshot of the line deleted since the listing: only when a
                            // listing now lacks it, else it is a real failure
                            WalkError::Gone(why) if self.lost_member(root, &hooks.name, &hooks.listed) => {
                                clock.lock().unwrap().cur = None;
                                changed = Some(format!("a snapshot of {} went away ({why})", hooks.name));
                            }
                            e => return Err(e.to_string()),
                        }
                        break;
                    }
                }
            }
            let Some(why) = changed else {
                return Ok(Some((entries, lines, out, cp)));
            };
            relists += 1;
            if relists > MEASURE_RELISTS {
                let msg = format!(
                    "the snapshots of {device} kept changing while they were measured ({relists} changes): the pairs compared are kept and the next measure goes on from them"
                );
                ctx.log(&msg);
                ctx.partial(msg);
                return Ok(None);
            }
            ctx.log(&format!("{why}: the folder is listed again and the measure goes on"));
        }
    }

    /// Whether a snapshot of line `name` listed as `listed` is no longer in the folder.
    fn lost_member(&self, root: &Path, name: &str, listed: &BTreeSet<String>) -> bool {
        match self.host.scan(root) {
            Ok(Some((_, entries, _))) => !listed.is_subset(&line_members(&entries, name)),
            // the folder itself went: nothing to go on with
            _ => false,
        }
    }

    fn list(&self) -> Vec<PcTarget> {
        let all: Vec<(String, Stored)> = self
            .reg
            .lock()
            .unwrap()
            .targets
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        let now = rynas_tasks::now_ms();
        all.iter().map(|(d, t)| self.view(d, t, now).target).collect()
    }

    /// See [`PcBackup::agent_missed`] (`None` before it is bound).
    fn missed(&self, device: &str) -> Option<bool> {
        self.agent_missed.get().and_then(|f| f(device))
    }

    /// See [`PcBackup::agent_paused`] (false before it is bound).
    fn paused(&self, device: &str) -> bool {
        self.agent_paused.get().is_some_and(|f| f(device))
    }

    /// See [`PcBackup::agent_running`] (`None` before it is bound).
    fn running_since(&self, device: &str) -> Option<u64> {
        self.agent_running.get().and_then(|f| f(device))
    }

    fn setup(&self) -> ReceiveSetup {
        let f = self.host.facts();
        let mut problems = Vec::new();
        let p = |code, subject: Option<String>| SetupProblem { code, subject };
        if !f.sshd {
            problems.push(p(SetupProblemCode::SshdMissing, None));
        } else if !receive::sshd_allows(&f.sshd_config, ACCOUNT, &[ACCOUNT]) {
            problems.push(p(SetupProblemCode::SshdAllowList, Some(ACCOUNT.into())));
        }
        if !f.sudo {
            problems.push(p(SetupProblemCode::SudoMissing, None));
        }
        if f.btrfs.is_none() {
            problems.push(p(SetupProblemCode::BtrfsMissing, None));
        }
        if !f.filter {
            problems.push(p(SetupProblemCode::FilterMissing, Some(FILTER.into())));
        }
        ReceiveSetup {
            account: ACCOUNT.into(),
            filter: FILTER.into(),
            host: self.hostname(),
            ssh_port: receive::sshd_port(&f.sshd_config),
            volumes: f.volumes,
            problems,
        }
    }

    /// Opens or closes the notifications of each device (each retention pass): late PC, a
    /// subvolume that stopped, a failed or stuck receive, low space. Each fires once and is
    /// closed when it is over.
    pub fn check_freshness(&self) {
        let now = rynas_tasks::now_ms();
        let all: Vec<(String, Stored)> = self
            .reg
            .lock()
            .unwrap()
            .targets
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        for (d, t) in all {
            // the folder's disks sleep: its last view stands in for a read when it can
            let v = match self.sleeping_view(&d, &t, now) {
                Some(v) => v,
                None => self.keep_view(&d, self.view(&d, &t, now)),
            };
            self.alerts_of(&d, &t, &v, now);
        }
    }

    /// Keeps `view` of `device` as the freshness check's last view (the stand-in while the
    /// folder's disks sleep) with what changes its alerts by time alone, records the last
    /// receive when it changed, and re-arms the retention timer; returns the view's target.
    fn keep_view(&self, device: &str, view: View) -> PcTarget {
        let (path, last) = (&view.target.path, view.target.last_received_ms);
        let news = |t: &Stored| t.path == *path && t.last_received_ms != last;
        if view.target.state != ReceiveState::Missing && self.reg.lock().unwrap().targets.get(device).is_some_and(news) {
            // not written: the next look tries again
            let _ = self.edit(|r| {
                if let Some(t) = r.targets.get_mut(device) {
                    t.last_received_ms = last;
                }
            });
        }
        {
            let mut due = self.due.lock().unwrap();
            let d = due.entry(device.to_string()).or_default();
            d.anchors = view.anchors;
            d.receive_at = view.receive_at;
            d.seen_ms = rynas_tasks::now_ms();
        }
        self.last_views.lock().unwrap().insert(device.to_string(), view.target.clone());
        self.retention_wake.notify_one();
        view.target
    }

    /// Re-arms the retention timer. The agent's side calls it at each contact of a PC:
    /// whether its agent missed a backup while the PC was on (the late notification) changes
    /// with them.
    pub fn rearm(&self) {
        self.retention_wake.notify_one();
    }

    /// When the next retention and freshness pass is due (`None`: nothing changes by time
    /// alone until a receive, a change of the records or an agent's contact re-arms the
    /// timer). Reads no folder: the last views and the last plans stand in for them.
    ///
    /// At once for a pass wanted, a folder never looked at (or moved, or made anew), a
    /// notification its last view says should open or close now (an agent's word on a missed
    /// backup included), or a retention whose settings changed since its plan; else the
    /// earliest of each folder's next alert time ([`next_alert_ms`]), the next snapshot its
    /// retention lets go ([`retention_due_of`]), the end of a pass's day of waiting for
    /// sleeping disks, an hour after the last look at a btrbk folder whose notification is
    /// open (its receives over SSH tell rynasd nothing), and every few minutes while an agent
    /// run with a backup to measure goes on.
    pub fn next_pass_ms(&self, now: u64) -> Option<u64> {
        if self.pass_wanted.load(std::sync::atomic::Ordering::Relaxed) {
            return Some(now);
        }
        struct Facts {
            device: String,
            path: String,
            created: u64,
            agent: bool,
            alerted: bool,
            alert_hours: u32,
            alert_days: u32,
            nas: bool,
            retention: PcRetention,
            delete: DeletePolicy,
            measure_pending: bool,
        }
        let all: Vec<Facts> = self
            .reg
            .lock()
            .unwrap()
            .targets
            .iter()
            .map(|(d, t)| Facts {
                device: d.clone(),
                path: t.path.clone(),
                created: t.created_at_ms,
                agent: t.agent,
                alerted: t.alerted,
                alert_hours: t.alert_hours,
                alert_days: t.alert_days,
                nas: t.retention.owner == RetentionOwner::Nas,
                retention: t.retention.clone(),
                delete: t.delete,
                measure_pending: t.measure_pending,
            })
            .collect();
        let due = self.due.lock().unwrap().clone();
        let deferred = self.prune_deferred.lock().unwrap().clone();
        let mut next: Option<u64> = None;
        let mut at = |t: u64| next = Some(next.map_or(t, |n| n.min(t)));
        for f in all {
            let Some(mut v) = self.last_views.lock().unwrap().get(&f.device).cloned() else {
                return Some(now);
            };
            if v.path != f.path || v.created_at_ms != f.created {
                return Some(now);
            }
            // the notification as the pass would decide it from this view (what changes
            // without reading the folder brought up to date, as [`Self::sleeping_view`] does)
            v.alert_hours = f.alert_hours;
            v.alert_days = f.alert_days;
            let missed = self.missed(&f.device);
            if f.agent {
                v.state = sleeping_state(v.state, v.last_received_ms.is_some(), missed == Some(true));
            }
            let open = f.alerted && !self.paused(&f.device);
            let (late, quiet) = freshness_alert(&v, missed, open, now);
            if (late || quiet) != f.alerted {
                return Some(now);
            }
            let d = due.get(&f.device).cloned().unwrap_or_default();
            let since = v.last_received_ms.unwrap_or(v.created_at_ms);
            if let Some(t) = next_alert_ms(&d.anchors, since, d.receive_at, alert_hours(f.alert_hours, f.alert_days), now) {
                at(t);
            }
            if f.nas {
                match &d.retention_for {
                    Some((r, del)) if *r == f.retention && *del == f.delete => {
                        if let Some(t) = d.retention {
                            at(t);
                        }
                    }
                    // no plan yet, or one made with other settings: a pass makes one (a
                    // folder waiting for its sleeping disks keeps waiting)
                    _ if !deferred.contains_key(&f.device) => return Some(now),
                    _ => {}
                }
            }
            if !f.agent && f.alerted {
                at(d.seen_ms.saturating_add(HOUR_MS));
            }
            if let Some(&s) = deferred.get(&f.device) {
                at(s.saturating_add(PRUNE_ASLEEP_DEADLINE_MS));
            }
            if f.agent && f.measure_pending && self.running_since(&f.device).is_some() {
                at(now.saturating_add(LEFT_RUN_RECHECK_MS));
            }
        }
        next
    }

    /// The folders a pass waits for until their disks wake: a retention waiting for them,
    /// a backup an agent run left unmeasured (no run going). Registry and memory only.
    fn waiting_paths(&self) -> Vec<String> {
        let deferred = self.prune_deferred.lock().unwrap().clone();
        let candidates: Vec<(String, String)> = self
            .reg
            .lock()
            .unwrap()
            .targets
            .iter()
            .filter(|(d, t)| deferred.contains_key(d.as_str()) || (t.agent && t.measure_pending))
            .map(|(d, t)| (d.clone(), t.path.clone()))
            .collect();
        candidates
            .into_iter()
            .filter(|(d, _)| deferred.contains_key(d) || self.running_since(d).is_none())
            .map(|(_, p)| p)
            .collect()
    }

    /// One of [`Self::waiting_paths`] has its disks awake now (blocking: the disks' power
    /// state).
    fn waiting_awake(&self) -> bool {
        self.waiting_paths().iter().any(|p| self.folder_awake(p))
    }

    /// A folder gone at the last look (its volume locked or not mounted yet) is there again
    /// (blocking).
    pub fn folder_back(&self) -> bool {
        let gone: BTreeSet<String> =
            self.last_views.lock().unwrap().iter().filter(|(_, v)| v.state == ReceiveState::Missing).map(|(d, _)| d.clone()).collect();
        if gone.is_empty() {
            return false;
        }
        let paths: Vec<String> = self.reg.lock().unwrap().targets.iter().filter(|(d, _)| gone.contains(*d)).map(|(_, t)| t.path.clone()).collect();
        paths.iter().any(|p| self.host.folder_meta(Path::new(p)).is_some())
    }

    /// Opens or closes the notifications of `d` from its view `v` ([`Self::check_freshness`],
    /// and right after a receive).
    fn alerts_of(&self, d: &str, t: &Stored, v: &PcTarget, now: u64) {
        let hours = v.alert_after_hours();
        let (late, quiet) = freshness_alert(v, self.missed(d), t.alerted && !self.paused(d), now);
        if (late || quiet) != t.alerted {
            let key = format!("pcbackup:late:{d}");
            // nothing ever received: counted from when the folder was made, as the alert is
            let since_h = now.saturating_sub(v.last_received_ms.unwrap_or(v.created_at_ms)) / HOUR_MS;
            let ev = if quiet {
                // btrbk (or an agent no longer paired): the NAS cannot tell a PC that is off
                // from one whose backups stopped, so a notice, not a warning
                let title = format!("Nothing received from {d} for {since_h} {}", english_plural(since_h, "hour", "hours"));
                let mut ev = firing(NotifyCategory::Backup, NotifySeverity::Info, "pcbackup", key, title);
                ev.body = format!(
                    "The NAS cannot tell whether {d} is off or its backups stopped (notice after {hours} {}).",
                    english_plural(u64::from(hours), "hour", "hours")
                );
                field(field(field(code(ev, "pcbackup.quiet"), "device", d), "hours", since_h), "alert_hours", hours)
            } else if late {
                let days = since_h / 24;
                let mut ev = firing(
                    NotifyCategory::Backup,
                    NotifySeverity::Warning,
                    "pcbackup",
                    key,
                    if since_h >= 48 {
                        format!("No backup from {d} for {days} days")
                    } else {
                        format!("No backup from {d} for {since_h} {}", english_plural(since_h, "hour", "hours"))
                    },
                );
                ev.body = format!(
                    "A backup was due while {d} was on, and nothing received in {} for {since_h} {} (alert after {hours} h).",
                    t.path,
                    english_plural(since_h, "hour", "hours")
                );
                // days only from two days on: the texts use hours below that
                let ev = field(code(ev, "pcbackup.late"), "device", d);
                let ev = field(ev, "days", if since_h >= 48 { days.to_string() } else { String::new() });
                field(field(field(ev, "hours", since_h), "alert_hours", hours), "alert_days", t.alert_days)
            } else if hours == 0 || since_h >= u64::from(hours) {
                // still nothing new: a pause, or the alert turned off
                late_closed(key, d)
            } else {
                let mut ev = resolved(NotifyCategory::Backup, "pcbackup", key, format!("Backups from {d} arrive again"));
                ev.body = format!("{d} sent a snapshot to {}.", t.path);
                field(code(ev, "pcbackup.resumed"), "device", d)
            };
            if self
                .edit(|r| {
                    if let Some(x) = r.targets.get_mut(d) {
                        x.alerted = late || quiet;
                    }
                })
                .is_ok()
            {
                self.notifier.emit(ev);
            }
        }
        self.other_alerts(d, t, v);
    }

    /// The last view of `device` standing in for a read while its folder's disks sleep, with
    /// what changes without reading the folder brought up to date: the alert time (the
    /// target's settings now) and whether its agent missed a backup while the PC was on.
    /// `None` when the folder must be read: its disks spin, no view yet, a folder made anew
    /// or moved since, or a btrbk folder whose notification is open or would change (a
    /// receive over SSH does not tell rynasd, so its notification is never raised or kept
    /// from a view that may be old). An agent folder's view is renewed after every receive
    /// ([`Self::after_receive`]): a sleeping one received nothing since, open notification
    /// or not, and is never woken for this.
    fn sleeping_view(&self, device: &str, t: &Stored, now: u64) -> Option<PcTarget> {
        if self.folder_awake(&t.path) {
            return None;
        }
        let mut v = self.last_views.lock().unwrap().get(device).cloned()?;
        if v.path != t.path || v.created_at_ms != t.created_at_ms {
            return None;
        }
        v.alert_hours = t.alert_hours;
        v.alert_days = t.alert_days;
        if t.agent {
            v.state = sleeping_state(v.state, v.last_received_ms.is_some(), self.missed(device) == Some(true));
            return Some(v);
        }
        let quiet = !t.alerted && freshness_alert(&v, self.missed(device), false, now) == (false, false);
        quiet.then_some(v)
    }

    /// The notifications besides "late": key → (code, event) of what is wrong now, compared
    /// with the open ones.
    fn other_alerts(&self, d: &str, t: &Stored, v: &PcTarget) {
        // a folder that cannot be read (its volume is locked or not mounted) says nothing about
        // what was wrong in it: what is open stays, never "backed up again" or "enough space"
        if v.state == ReceiveState::Missing {
            return;
        }
        let gib = |b: u64| format!("{:.1}", b as f64 / (1u64 << 30) as f64);
        let mut now_open: BTreeMap<String, (String, rynas_api_types::notify::NewEvent)> = BTreeMap::new();
        for i in &v.issues {
            let subject = i.subject.clone().unwrap_or_default();
            let (k, c, sev, title, body) = match i.code {
                // said on the PC and on the share, no notification of its own
                PcIssueCode::Late | PcIssueCode::SharedFolder => continue,
                PcIssueCode::SubvolumeLate => (
                    format!("subvol:{subject}"),
                    "pcbackup.subvolume_late",
                    NotifySeverity::Warning,
                    format!("{subject} of {d} is not backed up any more"),
                    format!("{d} still sends other subvolumes, but nothing new of {subject} for longer than the alert time."),
                ),
                PcIssueCode::ReceiveFailed => (
                    "receive".into(),
                    "pcbackup.receive_failed",
                    NotifySeverity::Warning,
                    format!("A backup from {d} was interrupted"),
                    format!("{subject} in {} was not received completely; nothing is receiving now.", t.path),
                ),
                PcIssueCode::ReceiveStuck => (
                    "receive".into(),
                    "pcbackup.receive_stuck",
                    NotifySeverity::Warning,
                    format!("A backup from {d} has been running for a long time"),
                    format!("{subject} in {} has been receiving for more than a day.", t.path),
                ),
                PcIssueCode::LowSpace => (
                    "space".into(),
                    "pcbackup.low_space",
                    NotifySeverity::Error,
                    format!("Little space left for the backups of {d}"),
                    format!(
                        "{} GiB free on the volume of {}, {} GiB wanted for the next backup.",
                        gib(i.free_bytes.unwrap_or(0)),
                        t.path,
                        gib(i.needed_bytes.unwrap_or(0))
                    ),
                ),
                PcIssueCode::SpaceTight => (
                    "space".into(),
                    "pcbackup.space_tight",
                    NotifySeverity::Warning,
                    format!("Not enough space for a new full copy of {d}"),
                    format!(
                        "{} GiB free on the volume of {}, {} GiB wanted for another full set; incremental backups go on.",
                        gib(i.free_bytes.unwrap_or(0)),
                        t.path,
                        gib(i.needed_bytes.unwrap_or(0))
                    ),
                ),
            };
            let mut ev = firing(NotifyCategory::Backup, sev, "pcbackup", format!("pcbackup:{k}:{d}"), title);
            ev.body = body;
            let ev = field(field(code(ev, c), "device", d), "subject", &subject);
            let ev = field(field(ev, "free_gib", gib(i.free_bytes.unwrap_or(0))), "needed_gib", gib(i.needed_bytes.unwrap_or(0)));
            now_open.insert(k, (c.to_string(), ev));
        }
        let mut emit = Vec::new();
        for (k, (c, ev)) in &now_open {
            if t.open_alerts.get(k) != Some(c) {
                emit.push(ev.clone());
            }
        }
        for (k, c) in &t.open_alerts {
            if now_open.contains_key(k) {
                continue;
            }
            let (rc, title) = match c.as_str() {
                "pcbackup.subvolume_late" => ("pcbackup.subvolume_resumed", format!("{} of {d} is backed up again", k.trim_start_matches("subvol:"))),
                "pcbackup.low_space" | "pcbackup.space_tight" => ("pcbackup.space_ok", format!("Enough space again for the backups of {d}")),
                _ => ("pcbackup.receive_ok", format!("Backups from {d} are received normally again")),
            };
            let ev = resolved(NotifyCategory::Backup, "pcbackup", format!("pcbackup:{k}:{d}"), title);
            emit.push(field(field(code(ev, rc), "device", d), "subject", k.trim_start_matches("subvol:")));
        }
        if emit.is_empty() {
            return;
        }
        let open: BTreeMap<String, String> = now_open.into_iter().map(|(k, (c, _))| (k, c)).collect();
        if self
            .edit(|r| {
                if let Some(x) = r.targets.get_mut(d) {
                    x.open_alerts = open;
                }
            })
            .is_ok()
        {
            for ev in emit {
                self.notifier.emit(ev);
            }
        }
    }
}

impl PcBackup {
    /// The folders of the shares in the applied configuration (none when unreadable).
    fn share_paths(&self) -> Vec<String> {
        self.shares().into_iter().map(|(_, p)| p).collect()
    }

    /// The shares of the applied configuration: (name, folder), none when unreadable.
    fn shares(&self) -> Vec<(String, String)> {
        self.ops
            .config
            .applied(rynas_services::SHARES_KEY)
            .ok()
            .and_then(|v| crate::services::from_value::<rynas_api_types::SharesConfig>(v).ok())
            .map(|d| d.shares.into_iter().filter(|s| !s.path.is_empty()).map(|s| (s.name, s.path)).collect())
            .unwrap_or_default()
    }

    /// Why `path` cannot be adopted (its owner and mode would change): see [`adopt_refusal`].
    fn adopt_refused(&self, path: &str) -> Option<String> {
        adopt_refusal(path, &self.share_paths(), &self.host.home_dirs())
    }

    /// What adopting changes on the folder itself; `None` when nothing.
    fn permission_change(&self, path: &Path) -> Option<PermissionChange> {
        let (uid, gid, mode) = self.host.folder_meta(path)?;
        let account = self.host.account_gid();
        if uid == 0 && account == Some(gid) && mode == 0o750 {
            return None;
        }
        let (owner, group) = self.host.names(uid, gid);
        Some(PermissionChange {
            uid,
            gid,
            mode,
            owner,
            group,
            new_owner: "root".into(),
            new_group: ACCOUNT.into(),
            new_mode: 0o750,
        })
    }

    /// The device and folder checks of a new target, against the current records.
    fn clash(&self, device: &str, path: &str) -> Res<()> {
        let reg = self.reg.lock().unwrap();
        if reg.targets.contains_key(device) {
            return Err(Error::new(
                StatusCode::CONFLICT,
                error_codes::ALREADY_EXISTS,
                format!("{device} already exists"),
            )
            .field("device"));
        }
        let others: Vec<(String, String)> = reg.targets.iter().map(|(d, t)| (d.clone(), t.path.clone())).collect();
        drop(reg);
        // canonical paths: two PCs never share a place, a link between them included
        let real = canonical(path);
        if let Some((d, _)) = others.iter().find(|(_, p)| overlaps(&real, &canonical(p))) {
            return Err(Error::invalid("path", format!("overlaps the folder of {d}")));
        }
        // a PC's folder never shares its place with a shared folder (the file manager shows
        // a backup read-only, a share writable: one folder cannot be both)
        if let Some(m) = share_overlap(path, &self.share_paths()) {
            return Err(Error::invalid("path", m));
        }
        // nor with a user's home or the apps' data (both written by others than rynas)
        if let Some(h) = self.host.home_dirs().into_iter().find(|h| overlaps(&real, &canonical(h))) {
            return Err(Error::invalid("path", format!("{h} is a user's home: a PC's backups need a folder of their own, outside every home")));
        }
        if let Some(d) = self.app_dirs().into_iter().find(|d| overlaps(&real, &canonical(d))) {
            return Err(Error::invalid("path", format!("{d} holds the apps' data: a PC's backups need a folder of their own")));
        }
        Ok(())
    }

    /// Why a copy out of a snapshot may not land in `dest`: it is, lies in or holds a PC's
    /// folder (canonical paths: a link changes nothing), or lies in a share that overlaps one.
    fn copy_out_refusal(&self, dest: &str) -> Option<String> {
        let real = canonical(dest);
        let folders = self.snapshot_folders();
        if let Some((d, _)) = folders.iter().find(|(_, p)| overlaps(&real, &canonical(p))) {
            return Some(format!("{dest} overlaps the backups of {d}: choose a folder outside every PC's backups"));
        }
        let shares = self.shares();
        overlapping_shares(&folders, &shares).into_iter().find_map(|(name, _)| {
            let (_, sp) = shares.iter().find(|(n, _)| *n == name)?;
            within(&real, &canonical(sp)).then(|| format!("the shared folder {name} is read-only: it overlaps a PC's backups"))
        })
    }

    /// The folders of the apps' data (the Docker stacks folder, the app data folder of every
    /// place), when Docker is set up.
    fn app_dirs(&self) -> Vec<String> {
        let Some(docker) = self.ops.docker.get() else { return Vec::new() };
        let mut out = Vec::new();
        if let Some(layout) = docker.layout() {
            out.push(rynas_docker::under(&docker.root, &layout.stacks()).to_string_lossy().into_owned());
        }
        for (_, dir) in crate::places::host_places() {
            out.push(rynas_docker::under(&docker.root, &format!("{dir}/docker/appdata")).to_string_lossy().into_owned());
        }
        out
    }

    /// The folders of the PCs that send over SSH (the sudoers lines); agent folders need none.
    fn roots(&self) -> Vec<String> {
        self.reg.lock().unwrap().targets.values().filter(|t| !t.agent).map(|t| t.path.clone()).collect()
    }

    /// The subvolumes a full run of `t` holds ([`expected_of`], the manifest read once per
    /// snapshot): what retention calls a complete run.
    fn expected_groups(&self, t: &Stored, root: &Path, entries: &[Entry], now: u64) -> BTreeSet<String> {
        let parents = receive::parents(entries, now);
        let manifest = self.find_manifest(root, entries, &parents);
        let complete: BTreeSet<String> = entries
            .iter()
            .filter(|e| e.info.is_some() && !e.incomplete())
            .filter_map(|e| rynas_btrfs::name::split_snapshot_name(&e.name).map(|(g, _)| g.to_string()))
            .collect();
        expected_of(manifest.as_ref().map(|m| &m.2), &complete, &t.ignored_groups)
    }

    /// What the NAS would delete of `t`'s folder now with these settings (read only).
    fn preview(&self, t: &Stored, retention: &PcRetention, floor: &DeletePolicy) -> Result<PcRetentionPreview, String> {
        let Some((_, entries, _)) = self.host.scan(Path::new(&t.path))? else {
            return Err(format!("{}: no such folder", t.path));
        };
        Ok(self.preview_of(t, retention, floor, &entries))
    }

    /// [`Self::preview`] from the folder's `entries` read already.
    fn preview_of(&self, t: &Stored, retention: &PcRetention, floor: &DeletePolicy, entries: &[Entry]) -> PcRetentionPreview {
        let root = Path::new(&t.path);
        let now = rynas_tasks::now_ms();
        let expected = self.expected_groups(t, root, entries, now);
        let items = retention_plan(entries, &retention.gfs, floor, &expected, self.host.receiving(root), now, &pinned_names(root));
        let quota = self.host.quota_sizes(root, entries);
        let excl = |name: &str| match &quota {
            Some(q) => q.get(name).map(|x| x.1),
            None => entries
                .iter()
                .find(|e| e.name == name)
                .and_then(|e| e.info.as_ref()?.uuid.as_ref())
                .and_then(|u| t.sizes.get(u))
                .map(|z| z.exclusive_bytes),
        };
        let gone: Vec<&RetentionItem> = items.iter().filter(|i| !i.keep).collect();
        PcRetentionPreview {
            delete: gone.len() as u32,
            frees_at_least_bytes: gone.iter().map(|i| excl(&i.name)).sum(),
            per_pass: PRUNE_MAX as u32,
            items,
        }
    }

    /// One retention pass of a device whose retention the NAS owns: under the folder's lock
    /// (no receive meanwhile), on a fresh listing, at most [`PRUNE_MAX`] deletes. Recorded as
    /// the device's last pass. `log` gets a line per snapshot.
    fn prune(&self, device: &str, log: &dyn Fn(&str)) -> Result<PruneRun, String> {
        let t = self.stored(device).map_err(|e| e.2)?;
        if t.retention.owner != RetentionOwner::Nas {
            return Err(format!("{device}: the PC deletes its old snapshots, not the NAS"));
        }
        let mut run = PruneRun { at_ms: rynas_tasks::now_ms(), ..Default::default() };
        let root = Path::new(&t.path);
        let mut postponed = false;
        // when the retention timer should come back for this folder
        let mut next_due = None;
        let result = (|| -> Result<(), String> {
            let Some(lock) = self.host.lock(root)? else {
                // not a failure: the end of an agent's receive runs the pass again; a receive
                // over SSH tells nothing, so the timer comes back within the hour
                postponed = true;
                next_due = Some(run.at_ms.saturating_add(HOUR_MS));
                return Ok(());
            };
            let Some((_, entries, _)) = self.host.scan(root)? else {
                return Err(format!("{}: no such folder", t.path));
            };
            let now = rynas_tasks::now_ms();
            let expected = self.expected_groups(&t, root, &entries, now);
            // pinned snapshots (Storage › Space) stay, read under the folder's lock
            let plan = retention_plan(&entries, &t.retention.gfs, &t.rules(), &expected, false, now, &pinned_names(root));
            // more than one pass deletes: the next pass goes on soon (the timer's gap bounds
            // it); else when the plan lets one more snapshot go
            next_due = if plan.iter().filter(|i| !i.keep).count() > PRUNE_MAX {
                Some(now.saturating_add(1))
            } else {
                retention_due_of(&plan, &entries, &t.rules(), now)
            };
            let todo: Vec<&RetentionItem> = plan.iter().filter(|i| !i.keep).take(PRUNE_MAX).collect();
            let (done, failed) = delete_each(&todo, |i| {
                let r = self.host.delete_snapshot(&lock, &i.name);
                match &r {
                    Ok(()) => log(&format!("{}: deleted ({})", i.name, if i.reason == RetentionReason::Interrupted { "interrupted receive" } else { "beyond the retention" })),
                    Err(e) => log(&format!("{}: not deleted: {e}", i.name)),
                }
                r
            });
            let mut gone = Vec::new();
            for i in &done {
                run.deleted += 1;
                if i.reason == RetentionReason::Interrupted {
                    run.interrupted += 1;
                }
                if let Some(u) = entries.iter().find(|e| e.name == i.name).and_then(|e| e.info.as_ref()?.uuid.clone()) {
                    gone.push(u);
                }
            }
            // the sizes of what went, whatever else failed
            if !gone.is_empty() {
                let _ = self.edit(|r| {
                    if let Some(x) = r.targets.get_mut(device) {
                        x.sizes.retain(|u, _| !gone.contains(u));
                    }
                });
            }
            // a snapshot that could not go (busy, mounted elsewhere) is tried again within the
            // hour: its plan says nothing of it, and a btrbk folder may get no receive to retry
            if failed.is_some() {
                let retry = now.saturating_add(HOUR_MS);
                next_due = Some(next_due.map_or(retry, |d| d.min(retry)));
            }
            failed.map_or(Ok(()), Err)
        })();
        run.error = result.err();
        run.postponed = postponed;
        {
            let mut due = self.due.lock().unwrap();
            let d = due.entry(device.to_string()).or_default();
            d.retention = next_due;
            d.retention_for = Some((t.retention.clone(), t.delete));
        }
        // a postponed pass keeps the last real one and is noted apart
        self.edit(|r| {
            if let Some(x) = r.targets.get_mut(device) {
                if postponed {
                    x.prune_postponed_ms = Some(run.at_ms);
                } else {
                    x.last_prune = Some(run.clone());
                    x.prune_postponed_ms = None;
                }
            }
        })?;
        Ok(run)
    }

    /// Retention passes of every device whose retention the NAS owns (each retention pass).
    pub fn prune_all(&self) {
        let devices: Vec<(String, String, PcRetention, DeletePolicy)> = self
            .reg
            .lock()
            .unwrap()
            .targets
            .iter()
            .filter(|(_, t)| t.retention.owner == RetentionOwner::Nas)
            .map(|(d, t)| (d.clone(), t.path.clone(), t.retention.clone(), t.delete))
            .collect();
        let now = rynas_tasks::now_ms();
        for (d, path, retention, delete) in devices {
            // asleep: nothing arrived by the agent (its receive runs the pass at once), so the
            // pass waits for the folder's disks to wake ([`spawn_retention_timer`] follows
            // them), and runs anyway after a day (a btrbk receive over SSH does not tell rynasd)
            let awake = self.folder_awake(&path);
            let since = (!awake).then(|| *self.prune_deferred.lock().unwrap().entry(d.clone()).or_insert(now));
            if !prune_now(awake, since, now) {
                tracing::debug!("pc backup {d}: the folder's disks sleep, retention left for when they are awake");
                // the wait stands for the plan of these settings
                let mut due = self.due.lock().unwrap();
                let x = due.entry(d.clone()).or_default();
                x.retention = None;
                x.retention_for = Some((retention, delete));
                continue;
            }
            self.prune_deferred.lock().unwrap().remove(&d);
            self.prune_logged(&d, &path);
        }
    }

    /// Backups received during an agent run whose report never came (the agent stopped, the
    /// network went, the PC was retired after it): measured from a retention pass once no run
    /// of that PC goes on and the folder's disks are awake for another reason (never woken
    /// for it: the retention timer follows those disks; until then it waits, the next run's
    /// report takes it up too).
    pub fn measure_left_backups(self: &Arc<Self>) {
        let left: Vec<(String, String)> = self
            .reg
            .lock()
            .unwrap()
            .targets
            .iter()
            .filter(|(_, t)| t.agent && t.measure_pending)
            .map(|(d, t)| (d.clone(), t.path.clone()))
            .collect();
        for (d, path) in left {
            if self.running_since(&d).is_some() || !self.folder_awake(&path) {
                continue;
            }
            tracing::info!("pc backup {d}: its last run never reported its end: measuring the backup it left");
            self.measure_new_backup(&d);
        }
    }

    /// One retention pass of `device`, logged; Space follows what it deleted.
    fn prune_logged(&self, d: &str, path: &str) {
        match self.prune(d, &|l| tracing::info!("pc backup {d}: {l}")) {
            Ok(r) if r.deleted > 0 || r.error.is_some() => {
                if r.deleted > 0 {
                    crate::space::snapshots_changed(Some(Path::new(path)));
                }
                // The reason only when there is one: an empty "()" reads like an error left out.
                let why = r.error.map(|e| format!(" ({e})")).unwrap_or_default();
                tracing::info!("pc backup {d}: retention deleted {}{why}", r.deleted)
            }
            Ok(_) => {}
            Err(e) => tracing::warn!("pc backup {d}: retention: {e}"),
        }
    }

    /// Whether the disks of the folder at `path` spin ([`Self::set_awake_probe`]).
    fn folder_awake(&self, path: &str) -> bool {
        let probe = self.awake_probe.lock().unwrap().clone();
        match probe {
            Some(f) => f(path),
            None => crate::disk_standby::path_awake(path),
        }
    }

    /// Replaces how a folder's disks are asked about (tests).
    pub fn set_awake_probe(&self, f: AwakeProbe) {
        *self.awake_probe.lock().unwrap() = Some(f);
    }

    /// After a receive of `device` ended, received or not (its disks are awake): the retention
    /// pass (a new backup is what puts old ones past the counts; one that failed for lack of
    /// room wants it), then the view the freshness check reuses while the disks sleep, and
    /// the device's notifications from it at once (backups that arrive again, a receive that
    /// failed or no longer fails).
    pub fn after_receive(&self, device: &str) {
        let Ok(t) = self.stored(device) else { return };
        if t.retention.owner == RetentionOwner::Nas {
            self.prune_deferred.lock().unwrap().remove(device);
            self.prune_logged(device, &t.path);
        }
        if let Ok(t) = self.stored(device) {
            let now = rynas_tasks::now_ms();
            let v = self.keep_view(device, self.view(device, &t, now));
            self.alerts_of(device, &t, &v, now);
        }
    }

    /// A PC measured before: its space follows a new backup (only the pairs of neighbours it
    /// changed, at idle priority; one task per device, once more at its end when one runs).
    fn measure_new_backup(self: &Arc<Self>, device: &str) {
        if let Err(e) = self.start_measure(device, MEASURE_USER, true) {
            // still noted when it was (a task queue that is full): a retention pass takes it up
            tracing::warn!("pc backup: {device}: measuring the new backup: {}", e.2);
            return;
        }
        // the backup noted during its run is taken up now
        if self.stored(device).is_ok_and(|t| t.measure_pending)
            && let Err(e) = self.edit(|reg| {
                if let Some(x) = reg.targets.get_mut(device) {
                    x.measure_pending = false;
                }
            })
        {
            tracing::warn!("pc backup: {device}: {e}");
        }
    }

    /// The agent of `device` reported the end of a run (done or failed). When the run
    /// received something (`Stored.measure_pending`), every subvolume it sent is in: the
    /// retention pass runs again (one put off by the run's next receive runs now) and then
    /// the space is measured once for the whole backup, which no receive or delete of that
    /// run changes any more. A run that received nothing (the PC failed before sending)
    /// touches nothing: the folder's disks may sleep.
    pub fn agent_run_ended(self: &Arc<Self>, device: &str) {
        if !self.stored(device).is_ok_and(|t| t.agent && t.measure_pending) {
            return;
        }
        let Ok(rt) = tokio::runtime::Handle::try_current() else { return };
        let (s, d) = (self.clone(), device.to_string());
        rt.spawn(async move {
            // after the retention pass of the run's last receive, queued before this report
            let _g = s.change.lock().await;
            let (s2, d2) = (s.clone(), d.clone());
            let _ = tokio::task::spawn_blocking(move || s2.after_receive(&d2)).await;
            s.measure_new_backup(&d);
        });
    }
}

/// The snapshots of the PC folder `root` pinned in Storage › Space (names in the folder).
/// The NAS's own retention keeps them and the PC's key line names them, so the filter
/// refuses the deletes a PC asks for.
fn pinned_names(root: &Path) -> BTreeSet<String> {
    let all = crate::space::pins::get().map(|p| p.all()).unwrap_or_default();
    pinned_in(&all, root)
}

/// The names of the pins (absolute paths) directly inside `root`.
fn pinned_in(pins: &BTreeSet<String>, root: &Path) -> BTreeSet<String> {
    pins.iter()
        .map(Path::new)
        .filter(|p| p.parent() == Some(root))
        .filter_map(|p| p.file_name()?.to_str().map(str::to_string))
        .collect()
}

impl PcBackup {
    /// A pin changed in Storage › Space: when it is inside a PC folder fed over SSH, the keys
    /// of the account are written again (the filter reads the pinned names from them).
    pub fn pins_changed(&self, path: &str) -> Result<(), String> {
        let parent = Path::new(path).parent().map(|p| p.display().to_string()).unwrap_or_default();
        let ssh = self.reg.lock().unwrap().targets.values().any(|t| !t.agent && t.path == parent);
        if ssh { self.host.write_keys(&self.keys_text()) } else { Ok(()) }
    }
}

/// `p` is `base` or inside it.
fn within(p: &str, base: &str) -> bool {
    let base = base.trim_end_matches('/');
    p == base || p.starts_with(&format!("{base}/"))
}

/// Why a PC's backup folder cannot be at `path`: it is a shared folder, lies inside one, or
/// holds one (`shares`: the shares' folders). A backup is read-only in the file manager and
/// a share is not; the PC's folder needs a place of its own.
pub fn share_overlap(path: &str, shares: &[String]) -> Option<String> {
    let real = canonical(path);
    let share = shares.iter().find(|s| overlaps(&real, &canonical(s)))?;
    let share = share.trim_end_matches('/');
    let path = path.trim_end_matches('/');
    let (rp, rs) = (real.as_str(), canonical(share));
    Some(if rp == rs {
        format!("{share} is a shared folder: a PC's backups need a folder of their own, outside every shared folder")
    } else if within(rp, &rs) {
        format!("{path} lies inside the shared folder {share}: a PC's backups need a folder of their own, outside every shared folder")
    } else {
        format!("the shared folder {share} lies inside {path}: a PC's backups need a folder of their own, outside every shared folder")
    })
}

/// The shares whose folder overlaps a PC's backup folder (a backup made inside a share
/// before rynas refused it, or a share made over a backup): (share name, PC). Shown as a
/// problem of the PC and as a warning on the share; the file manager keeps such a share
/// read-only for administrators.
pub fn overlapping_shares(folders: &[(String, String)], shares: &[(String, String)]) -> Vec<(String, String)> {
    let folders: Vec<(&String, String)> = folders.iter().map(|(d, p)| (d, canonical(p))).collect();
    let mut out = Vec::new();
    for (name, spath) in shares {
        if spath.trim_end_matches('/').is_empty() {
            continue;
        }
        let spath = canonical(spath);
        if let Some((device, _)) = folders.iter().find(|(_, p)| overlaps(p, &spath)) {
            out.push((name.clone(), (*device).clone()));
        }
    }
    out
}

/// Refuses to apply a shares value (`new`, however it was staged: an edit, a restored
/// revision, an imported archive) that puts a share over, inside or above a PC's backup
/// folder. A share already applied as it is stays (an install from before this rule: said
/// on the PC and the share, read-only in the file manager).
pub fn shares_guard(ops: &Ops, new: Option<&serde_json::Value>) -> Res<()> {
    let (Some(pc), Some(new)) = (ops.pc_backup.get(), new) else { return Ok(()) };
    let pairs = |v: &serde_json::Value| -> Vec<(String, String)> {
        crate::services::from_value::<rynas_api_types::SharesConfig>(Some(v.clone()))
            .map(|d| d.shares.into_iter().map(|s| (s.name, s.path)).collect())
            .unwrap_or_default()
    };
    let applied = ops.config.applied(rynas_services::SHARES_KEY).ok().flatten().map(|v| pairs(&v)).unwrap_or_default();
    let changed: Vec<(String, String)> = pairs(new).into_iter().filter(|p| !applied.contains(p)).collect();
    let folders = pc.snapshot_folders();
    match overlapping_shares(&folders, &changed).first() {
        Some((name, device)) => Err(Error::invalid(
            "path",
            format!("share {name} overlaps the backup folder of the PC {device}: a shared folder cannot hold a PC's backups nor lie inside them"),
        )),
        None => Ok(()),
    }
}

/// A path as the system resolves it: the real path of its deepest part that exists (links
/// followed), the rest as given; without a trailing `/`. Overlaps are judged on these, so a
/// link never hides one.
pub fn canonical(path: &str) -> String {
    let p = Path::new(path.trim_end_matches('/'));
    for a in p.ancestors() {
        if let Ok(real) = std::fs::canonicalize(a) {
            let rest = p.strip_prefix(a).unwrap_or(Path::new(""));
            let full = if rest.as_os_str().is_empty() { real } else { real.join(rest) };
            return full.to_string_lossy().trim_end_matches('/').to_string();
        }
    }
    path.trim_end_matches('/').to_string()
}

/// Whether one of two canonical paths is, or lies inside, the other.
fn overlaps(a: &str, b: &str) -> bool {
    !a.is_empty() && !b.is_empty() && (within(a, b) || within(b, a))
}

/// Why an existing folder cannot be adopted: adopting makes the folder itself
/// `root:rynas-pcbackup 0750`, so a share's folder, one inside a share or one holding shares
/// ([`share_overlap`]), a user's home (or one holding homes) and system folders are refused.
pub fn adopt_refusal(path: &str, shares: &[String], homes: &[String]) -> Option<String> {
    if let Err(m) = receive::valid_path(path) {
        return Some(m);
    }
    for sys in ["/var", "/home", "/opt", "/tmp", "/srv/.snapshots", "/mnt/.snapshots"] {
        if within(path, sys) {
            return Some(format!("{sys} is a system folder"));
        }
    }
    if let Some(m) = share_overlap(path, shares) {
        return Some(m);
    }
    if let Some(h) = homes.iter().find(|h| within(h, path)) {
        return Some(format!("{h} is a user's home"));
    }
    None
}

/// At the start: what receives cut off by a stop of rynasd left in the staging folders, then
/// the retention and freshness passes on rynasd's own timer ([`spawn_retention_timer`]).
pub fn spawn_watch(svc: Arc<PcBackup>) {
    let s = svc.clone();
    tokio::spawn(async move {
        let _ = tokio::task::spawn_blocking(move || s.clear_all_staging()).await;
    });
    tokio::spawn(follow_mounts(svc.clone()));
    spawn_retention_timer(svc);
}

/// How long the mounts must be quiet before the folders gone are looked for again.
const MOUNTS_SETTLE: Duration = Duration::from_secs(3);

/// A volume mounted or unlocked after the first pass: its folders were gone at the last look,
/// and nothing in them changes by time alone, so without this a folder fed over SSH got no
/// retention and no notice until the next change of its settings. Events only, no loop.
async fn follow_mounts(svc: Arc<PcBackup>) {
    let mut rx = crate::sysevents::subscribe();
    while crate::sysevents::next_burst(&mut rx, MOUNTS_SETTLE, |e| *e == crate::sysevents::SysEvent::Mounts).await {
        let s = svc.clone();
        if tokio::task::spawn_blocking(move || s.folder_back()).await.unwrap_or(false) {
            svc.pass_wanted.store(true, std::sync::atomic::Ordering::Relaxed);
            svc.rearm();
        }
    }
}

/// The first retention pass after rynasd starts (as the scheduler task did two minutes after
/// boot): the views it keeps stand in for the folders while their disks sleep.
const FIRST_PASS_MS: u64 = 2 * 60_000;
/// Passes never come closer than this; a pass wanted again at once (more to delete than one
/// pass does, a notification that could not be recorded) doubles it each time, up to an hour.
const PASS_GAP_MS: u64 = 60_000;
/// While an agent run with a backup to measure goes on, whether it ended without its report
/// is looked at this often.
const LEFT_RUN_RECHECK_MS: u64 = 5 * 60_000;

/// One retention and freshness pass, as the task `pcbackup.retention`: the retention passes
/// of the folders whose retention the NAS owns, the backups a run left unmeasured, then the
/// notifications of every folder.
fn run_pass(svc: &Arc<PcBackup>, who: &str) -> Result<String, String> {
    let s = svc.clone();
    svc.ops
        .tasks
        .spawn("pcbackup.retention", who, move |ctx| async move {
            s.pass_wanted.store(false, std::sync::atomic::Ordering::Relaxed);
            {
                let _g = s.change.lock().await;
                let s2 = s.clone();
                tokio::task::spawn_blocking(move || {
                    s2.prune_all();
                    s2.measure_left_backups();
                })
                .await
                .map_err(|e| e.to_string())?;
            }
            let s2 = s.clone();
            tokio::task::spawn_blocking(move || s2.check_freshness()).await.map_err(|e| e.to_string())?;
            ctx.log("retention and freshness checked");
            Ok(())
        })
        .map_err(|e| e.to_string())
}

/// One pass now ([`run_pass`]): the scheduler task `pcbackup-retention` of an older
/// configuration not migrated yet, or `rynasctl job run`. rynasd's own timer runs them
/// otherwise ([`spawn_retention_timer`]).
pub fn spawn_retention(p: &crate::protection::Protection, who: &str) -> Result<String, String> {
    let svc = p.ops.pc_backup.get().cloned().ok_or("PC backups are not enabled in this rynasd")?;
    run_pass(&svc, who)
}

/// The retention and freshness passes on rynasd's own timer: a one-shot sleep until the next
/// time something changes by time alone ([`PcBackup::next_pass_ms`]: an alert time reached, a
/// snapshot the retention lets go), armed again by every change of the records, new look at
/// a folder ([`PcBackup::keep_view`]: every receive) and agent contact. While a pass waits
/// for a folder's sleeping disks it also rides on the standby watcher's turns that saw disk
/// I/O ([`crate::disk_standby::disk_activity`]), never a loop of its own. A NAS whose PCs send
/// nothing and whose notifications are settled runs nothing: no journal line, no task record,
/// no disk woken (before, the scheduler task `pcbackup-retention` ran every hour).
pub fn spawn_retention_timer(svc: Arc<PcBackup>) {
    tokio::spawn(async move {
        let mut not_before = rynas_tasks::now_ms().saturating_add(FIRST_PASS_MS);
        let mut gap = PASS_GAP_MS;
        loop {
            let now = rynas_tasks::now_ms();
            let due = svc.next_pass_ms(now).map(|d| d.max(not_before));
            // registry and memory only: no blocking thread needed
            let waiting = !svc.waiting_paths().is_empty();
            let timer = async {
                match due {
                    Some(d) => tokio::time::sleep(Duration::from_millis(d.saturating_sub(now))).await,
                    None => std::future::pending::<()>().await,
                }
            };
            let woke = async {
                if !waiting {
                    std::future::pending::<()>().await;
                }
                crate::disk_standby::disk_activity().await;
            };
            tokio::select! {
                _ = timer => {}
                // a change: the next time is worked out again (a wake during a pass left a
                // permit: one more look, nothing lost)
                _ = svc.retention_wake.notified() => continue,
                _ = woke => {
                    let s = svc.clone();
                    if tokio::task::spawn_blocking(move || s.waiting_awake()).await.unwrap_or(false) {
                        svc.pass_wanted.store(true, std::sync::atomic::Ordering::Relaxed);
                    }
                    continue;
                }
            }
            let started = rynas_tasks::now_ms();
            match run_pass(&svc, MEASURE_USER) {
                Ok(id) => {
                    let _ = svc.ops.tasks.wait(&id).await;
                }
                Err(e) => tracing::warn!("pc backup: retention pass: {e}"),
            }
            let after = rynas_tasks::now_ms();
            gap = if svc.next_pass_ms(after).is_some_and(|d| d <= after) { gap.saturating_mul(2).min(HOUR_MS) } else { PASS_GAP_MS };
            not_before = started.saturating_add(gap);
        }
    });
}

// ------------------------------------------------------------------ routes

fn pb(st: &PbState) -> Res<Arc<PcBackup>> {
    st.clone().ok_or_else(|| {
        Error::new(
            StatusCode::SERVICE_UNAVAILABLE,
            error_codes::BACKEND_UNAVAILABLE,
            "PC backup is not enabled in this rynasd".into(),
        )
    })
}

fn audit(who: &str, action: &str, target: &str) {
    tracing::info!(target: "rynas::audit", "pc backup {action} {target} by {who}");
}

fn started(id: String) -> Response {
    (StatusCode::ACCEPTED, Json(TaskStarted { task_id: id })).into_response()
}

// ------------------------------------------------------------------ rynas-agent's receive

/// A receive gives up after this long without a byte from the PC.
pub const RECEIVE_IDLE: Duration = Duration::from_secs(600);
/// Free space kept on the volume during a receive: this much, or 2 % of the volume.
pub const RECEIVE_RESERVE: u64 = 1 << 30;

/// The free space a receive keeps on a volume of `total` bytes ([`RECEIVE_RESERVE`]).
pub fn receive_reserve(total: u64) -> u64 {
    RECEIVE_RESERVE.max(total / 50)
}
/// Receives running at once on the NAS, all PCs together: they share the disks and the free
/// space (each one checks the space as it goes, see [`RECEIVE_SPACE_EVERY`]).
pub const MAX_RECEIVES: usize = 2;
/// The free space is read again after every this many bytes of decompressed stream: a
/// receive stops once the volume is down to the reserve, whoever filled it.
pub const RECEIVE_SPACE_EVERY: u64 = 64 << 20;
/// Lowest average rate (decompressed stream bytes per second, counted from the start) a
/// receive may run at after [`RECEIVE_RATE_GRACE`]: a PC that trickles holds its folder's
/// lock and one of the [`MAX_RECEIVES`] slots. 64 KiB/s is about 0.5 Mbit/s; the unit's
/// `RuntimeMaxSec` (48 h) stays the hard end.
pub const RECEIVE_MIN_RATE: u64 = 64 << 10;
pub const RECEIVE_RATE_GRACE: Duration = Duration::from_secs(15 * 60);

/// The checked stream read ahead of `btrfs receive`: chunks of 1 MiB, 32 of them (32 MiB per
/// receive, [`MAX_RECEIVES`] at once).
const RECEIVE_READ_AHEAD: (usize, usize) = (1 << 20, 32);

/// The names of an agent's receive: `snapshot` in btrbk's `long` form, not dated more than
/// a day ahead, and `parent` (when there is one) of the same subvolume, in any btrbk
/// timestamp format (a parent can be a copy an earlier btrbk setup sent with `long-iso`).
pub fn check_agent_names(snapshot: &str, parent: Option<&str>, now_ms: u64) -> Res<()> {
    let ok = |n: &str| {
        split_long_snapshot(n).is_some()
            && rynas_btrfs::name::split_snapshot_name(n).is_some()
            && !receive::future_dated(n, now_ms)
    };
    if !ok(snapshot) || !is_long_snapshot(snapshot) {
        return Err(Error::invalid("snapshot", "<name>.YYYYMMDDTHHMM[_N], not in the future"));
    }
    if let Some(p) = parent {
        let same = split_long_snapshot(p).map(|x| x.0) == split_long_snapshot(snapshot).map(|x| x.0);
        if !ok(p) || !same || p == snapshot {
            return Err(Error::invalid("parent", "an older snapshot of the same subvolume, or none"));
        }
    }
    Ok(())
}

/// The request body as a blocking reader (fed by an async task), counting the bytes.
struct BodyReader {
    rx: tokio::sync::mpsc::Receiver<Result<axum::body::Bytes, String>>,
    cur: axum::body::Bytes,
    read: Arc<std::sync::atomic::AtomicU64>,
}

impl std::io::Read for BodyReader {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        while self.cur.is_empty() {
            match self.rx.blocking_recv() {
                Some(Ok(b)) => {
                    self.read.fetch_add(b.len() as u64, std::sync::atomic::Ordering::Relaxed);
                    self.cur = b;
                }
                Some(Err(e)) => return Err(std::io::Error::other(e)),
                None => return Ok(0),
            }
        }
        let n = out.len().min(self.cur.len());
        out[..n].copy_from_slice(&self.cur[..n]);
        let _ = self.cur.split_to(n);
        Ok(n)
    }
}

/// Stops a decompressed stream that would leave the volume with less than the reserve (the
/// room at the start, and the free space read again every [`RECEIVE_SPACE_EVERY`] bytes:
/// other receives share it), or that runs below [`RECEIVE_MIN_RATE`] on average.
struct Capped<R> {
    inner: R,
    left: Option<u64>,
    /// Reads the volume again: `Err` once it is down to the reserve.
    space_ok: Box<dyn FnMut() -> Result<(), String> + Send>,
    since_check: u64,
    total: u64,
    started: std::time::Instant,
}

impl<R: std::io::Read> std::io::Read for Capped<R> {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(out)?;
        if let Some(l) = &mut self.left {
            *l = l.checked_sub(n as u64).ok_or_else(|| std::io::Error::other("the stream is larger than the free space of the volume"))?;
        }
        self.total += n as u64;
        self.since_check += n as u64;
        if self.since_check >= RECEIVE_SPACE_EVERY {
            self.since_check = 0;
            (self.space_ok)().map_err(std::io::Error::other)?;
        }
        // reading the monotonic clock is cheap (vDSO): checked on every read
        let secs = self.started.elapsed();
        if secs > RECEIVE_RATE_GRACE && self.total < RECEIVE_MIN_RATE.saturating_mul(secs.as_secs()) {
            return Err(std::io::Error::other(format!("the PC sends slower than {} KiB/s on average", RECEIVE_MIN_RATE >> 10)));
        }
        Ok(n)
    }
}

/// A slot among the [`MAX_RECEIVES`]; given back on drop.
struct ReceiveSlot<'a>(&'a std::sync::atomic::AtomicUsize);

impl<'a> ReceiveSlot<'a> {
    fn take(n: &'a std::sync::atomic::AtomicUsize) -> Option<Self> {
        use std::sync::atomic::Ordering;
        let mut v = n.load(Ordering::SeqCst);
        while v < MAX_RECEIVES {
            match n.compare_exchange(v, v + 1, Ordering::SeqCst, Ordering::SeqCst) {
                Ok(_) => return Some(ReceiveSlot(n)),
                Err(now) => v = now,
            }
        }
        None
    }
}

impl Drop for ReceiveSlot<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}

/// A fresh staging name: 16 hex characters.
fn staging_name() -> Result<String, String> {
    let mut b = [0u8; 8];
    getrandom::fill(&mut b).map_err(|e| e.to_string())?;
    Ok(b.iter().map(|x| format!("{x:02x}")).collect())
}

/// What a finished receive must have left in its staging folder: exactly one entry, the
/// announced snapshot, a read-only subvolume whose received UUID is the stream's and whose
/// parent (incremental) is the NAS' copy of the announced parent.
fn check_staged(staged: &[Entry], name: &str, stream_uuid: Option<&str>, parent_nas_uuid: Option<&str>) -> Result<(), String> {
    let [only] = staged else {
        let names: Vec<&str> = staged.iter().map(|e| e.name.as_str()).take(5).collect();
        return Err(format!("the receive left {} entries ({}), not just {name}", staged.len(), names.join(", ")));
    };
    let i = only.info.as_ref().filter(|_| only.name == name).ok_or_else(|| format!("the receive left {:?}, not the subvolume {name}", only.name))?;
    if !i.readonly || i.received_uuid.is_none() {
        return Err("the received snapshot is not read-only with a received UUID".into());
    }
    if stream_uuid.is_none() || i.received_uuid.as_deref() != stream_uuid {
        return Err("the received UUID is not the stream's".into());
    }
    if let Some(p) = parent_nas_uuid
        && i.parent_uuid.as_deref() != Some(p)
    {
        return Err("the received snapshot is not based on the announced parent".into());
    }
    Ok(())
}

fn agent_entry(e: &Entry) -> rynas_api_types::pcagent::AgentBtrfsSnapshot {
    let i = e.info.as_ref();
    rynas_api_types::pcagent::AgentBtrfsSnapshot {
        name: e.name.clone(),
        received_uuid: i.and_then(|i| i.received_uuid.clone()),
        complete: i.is_some_and(|i| i.readonly && i.received_uuid.is_some()),
    }
}

impl PcBackup {
    /// The folder of `device` fed by `rynas-agent` (404 without one, 409 when btrbk feeds it),
    /// and only the very folder the PC was bound to (`folder` = its [`Self::agent_folder_id`]
    /// then): a folder removed and made again under the same name does not take the old
    /// token's streams.
    fn agent_target(&self, device: &str, folder: Option<u64>) -> Res<Stored> {
        let t = self.stored(device)?;
        if !t.agent {
            return Err(Error::new(
                StatusCode::CONFLICT,
                error_codes::CONFLICT,
                format!("the folder of {device} is fed by btrbk over SSH, not by rynas-agent"),
            ));
        }
        if folder != Some(t.created_at_ms) {
            return Err(Error::new(
                StatusCode::CONFLICT,
                error_codes::CONFLICT,
                format!("the folder of {device} on the NAS is not the one this PC was set up for: choose the btrfs method for the PC again"),
            ));
        }
        Ok(t)
    }

    /// The identity of `device`'s agent folder (when it was made): the PC records keep it, so
    /// the token works only with that folder.
    pub fn agent_folder_id(&self, device: &str) -> Option<u64> {
        self.reg.lock().unwrap().targets.get(device).filter(|t| t.agent).map(|t| t.created_at_ms)
    }

    /// The other device folders (hidden from a receive).
    fn other_folders(&self, device: &str) -> Vec<String> {
        self.reg.lock().unwrap().targets.iter().filter(|(d, _)| d.as_str() != device).map(|(_, t)| t.path.clone()).collect()
    }

    /// Clears what earlier receives left in the staging folders of the agent folders (after
    /// a crash or a restart of rynasd); folders being received into are skipped.
    pub fn clear_all_staging(&self) {
        let targets: Vec<(String, String)> = self.reg.lock().unwrap().targets.iter().filter(|(_, t)| t.agent).map(|(d, t)| (d.clone(), t.path.clone())).collect();
        for (device, path) in targets {
            match self.host.lock(Path::new(&path)) {
                Ok(Some(lock)) => {
                    if let Err(e) = self.host.clear_staging(&lock) {
                        tracing::warn!("pc backup: {device}: clearing {path}/{STAGING_DIR}: {e}");
                    }
                }
                Ok(None) => {}
                Err(e) => tracing::warn!("pc backup: {device}: {e}"),
            }
        }
    }

    /// `rynas-agent`'s folder exists for `device` (the btrfs method may be chosen).
    pub fn has_agent_target(&self, device: &str) -> bool {
        self.reg.lock().unwrap().targets.get(device).is_some_and(|t| t.agent)
    }

    /// What a btrfs PC's agent record shows from its folder, the one set of settings of such a
    /// PC: the alert time, the retention and the floor's minimum age (the agent record's own
    /// are not used), the backups held (runs) and whether they rebuild the PC. `None` without
    /// a folder for `rynas-agent` of that name.
    pub fn agent_facts(&self, device: &str) -> Option<AgentFolder> {
        let t = self.reg.lock().unwrap().targets.get(device).filter(|t| t.agent).cloned()?;
        // the folder's scan, read again only once its entries changed (its mtime: a snapshot
        // came or went) or after FACTS_FOR: the console polls every few seconds during a run
        let mtime = std::fs::metadata(&t.path).and_then(|m| m.modified()).ok();
        let cached = self.facts.lock().unwrap().get(device).filter(|c| mtime.is_some() && c.0 == mtime && c.1.elapsed() < FACTS_FOR).map(|c| (c.2, c.3.clone()));
        let (runs, bare_metal) = match cached {
            Some(c) => c,
            None => {
                let v = self.view_with(device, &t, rynas_tasks::now_ms(), false);
                let mut f = self.facts.lock().unwrap();
                f.retain(|_, c| c.1.elapsed() < FACTS_FOR);
                f.insert(device.to_string(), (mtime, std::time::Instant::now(), v.target.runs, v.target.bare_metal.clone()));
                (v.target.runs, v.target.bare_metal)
            }
        };
        Some(AgentFolder {
            alert_hours: alert_hours(t.alert_hours, t.alert_days),
            retention: t.retention.gfs.clone(),
            keep_last: t.delete.keep_last.max(1),
            min_age_days: t.delete.min_age_days,
            runs,
            bare_metal,
        })
    }

    /// What the agent's folder holds (the agent picks its parents from it).
    pub async fn agent_listing(self: &Arc<Self>, device: &str, folder: Option<u64>) -> Res<rynas_api_types::pcagent::AgentBtrfsListing> {
        let t = self.agent_target(device, folder)?;
        let s = self.clone();
        blocking(move || {
            let root = Path::new(&t.path);
            let Some((_, entries, _)) = s.host.scan(root).map_err(Error::internal)? else {
                return Err(Error::not_found(format!("{}: no such folder", t.path)));
            };
            Ok(rynas_api_types::pcagent::AgentBtrfsListing {
                snapshots: entries.iter().map(agent_entry).collect(),
                receiving: s.host.receiving(root),
            })
        })
        .await?
    }

    /// One `btrfs send` stream (zstd) from `rynas-agent` into the folder of `device`, with
    /// the protections of the SSH filter and more: the folder walked from `/` without
    /// symlinks and locked (the filter's per-device lock: one receive at a time, no prune
    /// meanwhile), at most [`MAX_RECEIVES`] PCs at once, btrbk-style names, a parent that is
    /// a complete snapshot here, a free-space reserve checked as the stream goes, a minimum
    /// rate, the stream checked command by command ([`rynas_btrfs::send_stream`]: exactly
    /// this subvolume, on this parent, nothing outside it), the receive confined to a fresh
    /// staging folder ([`receive_unit_properties`]); afterwards the staging folder must hold
    /// exactly the announced read-only subvolume with the stream's UUID on the announced
    /// parent ([`check_staged`]), which then moves into the folder. Anything else is deleted.
    pub async fn agent_receive(
        self: &Arc<Self>,
        device: &str,
        folder: Option<u64>,
        snapshot: String,
        parent: Option<String>,
        body: axum::body::Body,
    ) -> Res<rynas_api_types::pcagent::AgentBtrfsReceived> {
        use futures_util::StreamExt;
        use rynas_api_types::pcagent::{AGENT_ZSTD_WINDOW_LOG_MAX, PARENT_MISSING};
        let t = self.agent_target(device, folder)?;
        check_agent_names(&snapshot, parent.as_deref(), rynas_tasks::now_ms())?;
        // room for the network to go on while the NAS side waits (frames of the agent's
        // chunks, up to 256 KiB each)
        let (tx, rx) = tokio::sync::mpsc::channel::<Result<axum::body::Bytes, String>>(128);
        let pump = tokio::spawn(async move {
            let mut stream = body.into_data_stream();
            loop {
                let msg = match tokio::time::timeout(RECEIVE_IDLE, stream.next()).await {
                    Ok(Some(Ok(b))) => Ok(b),
                    Ok(Some(Err(e))) => Err(format!("the upload broke off: {e}")),
                    Ok(None) => break,
                    Err(_) => Err("no data from the PC for 10 minutes".to_string()),
                };
                let stop = msg.is_err();
                if tx.send(msg).await.is_err() || stop {
                    break;
                }
            }
        });
        let read = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let hidden = self.other_folders(device);
        let (s, dev, read2) = (self.clone(), device.to_string(), read.clone());
        let out = blocking(move || -> Res<rynas_api_types::pcagent::AgentBtrfsReceived> {
            let root = PathBuf::from(&t.path);
            let busy = |why: String| Error::new(StatusCode::CONFLICT, error_codes::BUSY, why);
            let _slot = ReceiveSlot::take(&s.receives)
                .ok_or_else(|| busy(format!("the NAS is receiving from {MAX_RECEIVES} PCs already: try again later")))?;
            // the retention pass that follows each receive holds the folder for a moment: the
            // agent's next subvolume (sent at once, a tiny one right after) waits for it
            // instead of failing the run
            let waited = std::time::Instant::now();
            let lock = loop {
                match s.host.lock(&root).map_err(|e| Error::new(StatusCode::CONFLICT, error_codes::CONFLICT, e))? {
                    Some(l) => break l,
                    None if waited.elapsed() < RECEIVE_LOCK_WAIT => std::thread::sleep(Duration::from_millis(250)),
                    None => return Err(busy(format!("a receive or a retention pass of {dev} is running"))),
                }
            };
            // what an earlier receive may have left (rynasd stopped in the middle)
            s.host.clear_staging(&lock).map_err(Error::internal)?;
            let scan = |s: &PcBackup| -> Res<Vec<Entry>> {
                match s.host.scan(&root).map_err(Error::internal)? {
                    Some((_, e, _)) => Ok(e),
                    None => Err(Error::not_found(format!("{}: no such folder", root.display()))),
                }
            };
            let before = scan(&s)?;
            if before.iter().any(|e| e.name == snapshot) {
                return Err(Error::new(StatusCode::CONFLICT, error_codes::ALREADY_EXISTS, format!("{snapshot} is already on the NAS")));
            }
            if let Some(last) = receive::backdated(&snapshot, &before, rynas_tasks::now_ms()) {
                return Err(Error::new(
                    StatusCode::CONFLICT,
                    error_codes::SNAPSHOT_BACKDATED,
                    format!("{snapshot} is dated more than a day before {last}, the last one the NAS has: the clock of the PC may be wrong. Set its date and time, then start the backup again"),
                )
                .field("snapshot"));
            }
            // (received UUID the stream must name, the NAS copy's own UUID it must be based on)
            let parent_ids = match &parent {
                None => None,
                Some(p) => {
                    let e = before.iter().find(|e| &e.name == p).filter(|e| agent_entry(e).complete);
                    match e.and_then(|e| e.info.as_ref()) {
                        Some(i) => Some((i.received_uuid.clone(), i.uuid.clone())),
                        None => {
                            return Err(Error::new(StatusCode::CONFLICT, PARENT_MISSING, format!("{p} is not a complete snapshot on the NAS: send in full")));
                        }
                    }
                }
            };
            let reserve_of = receive_reserve;
            let room = match s.host.space(&root) {
                Some((free, total)) => {
                    let reserve = reserve_of(total);
                    if free <= reserve {
                        return Err(Error::new(
                            StatusCode::PAYLOAD_TOO_LARGE,
                            error_codes::PAYLOAD_TOO_LARGE,
                            format!("the NAS volume has {} MiB free, less than the {} MiB it keeps", free >> 20, reserve >> 20),
                        ));
                    }
                    Some(free - reserve)
                }
                None => None,
            };
            let staging = staging_name().map_err(Error::internal)?;
            s.host.make_staging(&lock, &staging).map_err(Error::internal)?;
            let body = BodyReader { rx, cur: axum::body::Bytes::new(), read: read2.clone() };
            let mut decoded = zstd::stream::read::Decoder::new(body).map_err(Error::internal)?;
            // a bounded window: the agent sends 2 MiB windows, a larger one is refused
            decoded.window_log_max(AGENT_ZSTD_WINDOW_LOG_MAX).map_err(Error::internal)?;
            let (host, root2) = (s.host.clone(), root.clone());
            let space_ok = Box::new(move || match host.space(&root2) {
                Some((free, total)) if free <= reserve_of(total) => {
                    Err(format!("the NAS volume is down to {} MiB free (other receives, or other writes)", free >> 20))
                }
                _ => Ok(()),
            });
            let limits = Capped { inner: decoded, left: room, space_ok, since_check: 0, total: 0, started: std::time::Instant::now() };
            let expect = rynas_btrfs::send_stream::Expect { name: snapshot.clone(), parent_uuid: parent_ids.as_ref().and_then(|p| p.0.clone()) };
            let guard = rynas_btrfs::send_stream::Guard::new(limits, expect);
            // decoding and checking go on while btrfs receive writes: RECEIVE_READ_AHEAD read
            // in advance on a thread of its own (the guard comes back for its findings)
            let mut ahead = rynas_btrfs::readahead::ReadAhead::new(guard, RECEIVE_READ_AHEAD.0, RECEIVE_READ_AHEAD.1);
            let res = s.host.receive(&dev, &lock, &staging, &hidden, &mut ahead);
            // after a good receive the thread has read its stream to the end: the guard comes
            // back at once; after a failure it is not waited for (it ends with the upload)
            let guard = match &res {
                Ok(()) => ahead.finish(),
                Err(_) => None,
            };
            // checked under the lock: the staging folder, then the move
            let res = res.and_then(|()| {
                let guard = guard.ok_or("the stream check stopped")?;
                if !guard.seen.ended {
                    return Err("the stream did not end".into());
                }
                let staged = s.host.staged(&lock, &staging)?;
                check_staged(&staged, &snapshot, guard.seen.uuid.as_deref(), parent_ids.as_ref().and_then(|p| p.1.as_deref()))?;
                s.host.adopt_staged(&lock, &staging, &snapshot)
            });
            if let Err(e) = s.host.clear_staging(&lock) {
                tracing::warn!("pc backup: {dev}: clearing the staging folder: {e}");
            }
            let after = scan(&s)?;
            let got = after.iter().find(|e| e.name == snapshot).map(agent_entry);
            match (res, got) {
                (Ok(()), Some(e)) if e.complete => {
                    let bytes = read2.load(std::sync::atomic::Ordering::Relaxed);
                    // what this backup sent stays with the snapshot (the names gone since
                    // leave the record)
                    let names: BTreeSet<&str> = after.iter().map(|e| e.name.as_str()).collect();
                    let kept = s.edit(|reg| {
                        if let Some(x) = reg.targets.get_mut(&dev) {
                            x.sent.retain(|k, _| names.contains(k.as_str()));
                            x.sent.insert(snapshot.clone(), bytes);
                        }
                    });
                    if let Err(e) = kept {
                        tracing::warn!("pc backup: {dev}: keeping the size of {snapshot}: {e}");
                    }
                    Ok(rynas_api_types::pcagent::AgentBtrfsReceived { name: snapshot.clone(), received_uuid: e.received_uuid.unwrap_or_default(), bytes })
                }
                (res, got) => {
                    // a move that half failed (writable in the folder): never a later parent
                    if got.is_some()
                        && let Err(e) = s.host.delete_snapshot(&lock, &snapshot)
                    {
                        tracing::warn!("pc backup: {dev}: removing the failed receive {snapshot}: {e}");
                    }
                    let why = match res {
                        Err(e) => e,
                        Ok(()) => "the received snapshot is not read-only with a received UUID".into(),
                    };
                    Err(Error::new(StatusCode::UNPROCESSABLE_ENTITY, error_codes::INVALID_VALUE, why))
                }
            }
        })
        .await;
        pump.abort();
        let out = out?;
        match &out {
            Ok(r) => {
                tracing::info!(target: "rynas::audit", "pc backup: {device}: received {} ({} bytes)", r.name, r.bytes);
                // Storage › Space follows (the disks are awake: the receive just wrote)
                if let Ok(t) = self.stored(device) {
                    crate::space::snapshots_changed(Some(Path::new(&t.path)));
                }
            }
            Err(e) => tracing::warn!("pc backup: {device}: receive refused or failed: {}", e.2),
        }
        // the agent is still in a run (it reported progress, and its report, which ends the
        // run, comes only after this answer): its other subvolumes follow, and the space is
        // measured once at the run's end ([`Self::agent_run_ended`])
        let in_run = self.running_since(device).is_some();
        let measure = out.is_ok() && !in_run;
        // kept in the record before the agent hears back, so the run's report finds it, and a
        // report that never comes leaves it to a retention pass
        if out.is_ok()
            && in_run
            && !self.stored(device).is_ok_and(|t| t.measure_pending)
            && let Err(e) = self.edit(|reg| {
                if let Some(x) = reg.targets.get_mut(device) {
                    x.measure_pending = true;
                }
            })
        {
            tracing::warn!("pc backup: {device}: noting the backup to measure: {e}");
        }
        // received or not: the retention pass and the freshness view (one change at a time,
        // like the timer's passes), then the space when no run goes on
        let (s, d) = (self.clone(), device.to_string());
        tokio::spawn(async move {
            let _g = s.change.lock().await;
            let s2 = s.clone();
            let d2 = d.clone();
            let _ = tokio::task::spawn_blocking(move || s2.after_receive(&d2)).await;
            if measure {
                s.measure_new_backup(&d);
            }
        });
        out
    }
}

// ------------------------------------------------------------------ bare-metal restore

/// Restore sends running at once on the NAS, all PCs together.
pub const MAX_SENDS: usize = 2;

/// A restore send's place among [`MAX_SENDS`], one per device; given back on drop.
struct SendSlot {
    svc: Arc<PcBackup>,
    device: String,
}

impl SendSlot {
    fn take(svc: &Arc<PcBackup>, device: &str) -> Res<SendSlot> {
        let busy = |why: String| Error::new(StatusCode::CONFLICT, error_codes::BUSY, why);
        let mut s = svc.sending.lock().unwrap();
        if s.contains(device) {
            return Err(busy(format!("a restore of {device} is already reading from the NAS")));
        }
        if s.len() >= MAX_SENDS {
            return Err(busy(format!("the NAS is sending to {MAX_SENDS} restores already: try again later")));
        }
        s.insert(device.to_string());
        Ok(SendSlot { svc: svc.clone(), device: device.to_string() })
    }
}

impl Drop for SendSlot {
    fn drop(&mut self) {
        self.svc.sending.lock().unwrap().remove(&self.device);
    }
}

/// The compressed stream as chunks for the response body; a failed send ends the body with
/// an error (the client never sees a clean end of a broken stream).
struct ChanWriter {
    tx: tokio::sync::mpsc::Sender<Result<axum::body::Bytes, std::io::Error>>,
    buf: Vec<u8>,
    sent: u64,
    /// Called every [`KEEPALIVE_EVERY`] while the stream runs: keeps the restore session
    /// alive during one long send, and says whether it still is (`false`: it ended, e.g. the
    /// report closed it, and the stream stops).
    keepalive: Box<dyn Fn() -> bool + Send + Sync>,
    last: std::time::Instant,
}

/// See [`ChanWriter::keepalive`].
const KEEPALIVE_EVERY: Duration = Duration::from_secs(300);

/// A client that takes nothing for this long is gone: the send stops, and with it the
/// shared lock of the folder and the NAS-wide send slot.
const SEND_STALL: Duration = Duration::from_secs(600);

impl ChanWriter {
    fn push(&mut self) -> std::io::Result<()> {
        use tokio::sync::mpsc::error::TrySendError;
        let gone = |why: &str| std::io::Error::new(std::io::ErrorKind::BrokenPipe, why.to_string());
        if self.buf.is_empty() {
            return Ok(());
        }
        if self.last.elapsed() >= KEEPALIVE_EVERY {
            self.last = std::time::Instant::now();
            if !(self.keepalive)() {
                return Err(gone("the restore session ended"));
            }
        }
        let mut b = Ok(axum::body::Bytes::from(std::mem::take(&mut self.buf)));
        let len = b.as_ref().map(|x| x.len()).unwrap_or(0) as u64;
        // never wait without end on a full channel: a stalled client would hold the folder
        let since = std::time::Instant::now();
        loop {
            match self.tx.try_send(b) {
                Ok(()) => break,
                Err(TrySendError::Closed(_)) => return Err(gone("the client went away")),
                Err(TrySendError::Full(back)) => {
                    if since.elapsed() >= SEND_STALL {
                        return Err(gone("the client took nothing for 10 minutes"));
                    }
                    b = back;
                    std::thread::sleep(Duration::from_millis(50));
                }
            }
        }
        self.sent += len;
        Ok(())
    }
}

impl std::io::Write for ChanWriter {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.buf.extend_from_slice(b);
        if self.buf.len() >= 256 << 10 {
            self.push()?;
        }
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.push()
    }
}

impl PcBackup {
    /// `device` has a folder of btrfs snapshots (agent or btrbk): a restore code may cover it.
    pub fn has_target(&self, device: &str) -> bool {
        self.reg.lock().unwrap().targets.contains_key(device)
    }

    /// Every folder: (device, description).
    pub fn target_names(&self) -> Vec<(String, String)> {
        self.reg.lock().unwrap().targets.iter().map(|(d, t)| (d.clone(), t.description.clone())).collect()
    }

    /// Deletes one snapshot of `device`'s folder for Storage > Space, with the rules of the
    /// manual delete (never the parent of the next incremental, never while receiving).
    /// Blocking: call from a thread of its own, never from the async runtime.
    pub fn delete_for_space(&self, device: &str, name: &str) -> Result<(), String> {
        let _g = self.change.blocking_lock();
        let t = self.stored(device).map_err(|e| e.2)?;
        snapshot_path(&t, name).map_err(|e| e.2)?;
        let root = Path::new(&t.path);
        let lock = self.host.lock(root)?.ok_or("a receive is running: try again when it ends")?;
        let (_, entries, _) = self.host.scan(root)?.ok_or("the folder is gone")?;
        if let Some(e) = manual_delete_refusal(&entries, name, device, false) {
            return Err(e.2);
        }
        self.host.delete_snapshot(&lock, name)?;
        drop(lock);
        self.after_manual_delete(device, &entries, name);
        audit("space", "delete_snapshot", &format!("{device}/{name}"));
        Ok(())
    }

    /// Snapshot `name` of `device` (listed in `entries` before) was deleted by hand, from
    /// Backup › PCs or Storage › Space: its measured size is dropped, and the view the
    /// freshness check reuses while the folder's disks sleep is made again (as after a
    /// receive), so it never lists the snapshot gone. Space itself is told by the caller.
    fn after_manual_delete(&self, device: &str, entries: &[Entry], name: &str) {
        if let Some(u) = entries.iter().find(|e| e.name == name).and_then(|e| e.info.as_ref()?.uuid.clone())
            && let Err(e) = self.edit(|r| {
                if let Some(x) = r.targets.get_mut(device) {
                    x.sizes.remove(&u);
                }
            })
        {
            tracing::warn!("pc backup: {device}: forgetting the size of {name}: {e}");
        }
        if let Ok(t) = self.stored(device) {
            self.keep_view(device, self.view(device, &t, rynas_tasks::now_ms()));
        }
    }

    /// Every folder of received snapshots: (device, path). Read from the registry only (no
    /// disk access): the file manager shows them to administrators (`@backups/<device>`).
    pub fn snapshot_folders(&self) -> Vec<(String, String)> {
        self.reg.lock().unwrap().targets.iter().map(|(d, t)| (d.clone(), t.path.clone())).collect()
    }

    /// What the PCs' space measures found out per snapshot UUID (memory only): Storage ›
    /// Space starts from it, so a PC folder measured here is never searched again there.
    pub fn space_known(&self) -> BTreeMap<String, rynas_btrfs::pcspace::Known> {
        self.reg.lock().unwrap().targets.values().flat_map(|t| t.space.iter().map(|(k, v)| (k.clone(), v.clone()))).collect()
    }

    /// The speeds of space measures on this NAS: (tree bytes a full tree search reads per
    /// second, milliseconds per pair of neighbours, whether they were measured here rather
    /// than taken from the reference NAS).
    pub fn measure_speed(&self) -> (u64, u64, bool) {
        let r = self.reg.lock().unwrap().measure_rates;
        (r.walk_bps(), r.pair(), r.walk_tree_bps > 0 || r.pair_ms > 0)
    }

    /// A restore's view of the folder of `device`: every snapshot with its state and size,
    /// the runs, the manifest's snapshot.
    pub async fn restore_listing(self: &Arc<Self>, device: &str) -> Res<RestoreBtrfsListing> {
        let t = self.stored(device)?;
        let (s, d) = (self.clone(), device.to_string());
        blocking(move || {
            let v = s.view(&d, &t, rynas_tasks::now_ms());
            if v.target.state == ReceiveState::Missing {
                return Err(Error::not_found(format!("{}: no such folder", t.path)));
            }
            Ok(RestoreBtrfsListing {
                device: d.clone(),
                agent: t.agent,
                snapshots: v.list,
                runs: v.runs,
                manifest_snapshot: v.target.bare_metal.manifest_snapshot,
            })
        })
        .await?
    }

    /// `name` is a complete received snapshot directly in the folder of `t` (what a restore
    /// may read).
    fn complete_entry(&self, t: &Stored, name: &str) -> Res<Entry> {
        if name.contains('/') || rynas_btrfs::name::split_snapshot_name(name).is_none() {
            return Err(Error::invalid("snapshot", "a snapshot name of this PC"));
        }
        let entries = match self.host.scan(Path::new(&t.path)).map_err(Error::internal)? {
            Some((_, e, _)) => e,
            None => return Err(Error::not_found(format!("{}: no such folder", t.path))),
        };
        entries
            .into_iter()
            .find(|e| e.name == name && agent_entry(e).complete)
            .ok_or_else(|| Error::not_found(format!("{name} is not a complete snapshot of this PC")))
    }

    /// `/.rynas/manifest.json` of snapshot `name` (B1's descriptor-walk reader), checked to
    /// be a JSON object of the format this NAS knows (`MANIFEST_FORMAT`).
    pub async fn restore_manifest(self: &Arc<Self>, device: &str, name: String) -> Res<Vec<u8>> {
        let t = self.stored(device)?;
        let s = self.clone();
        blocking(move || {
            s.complete_entry(&t, &name)?;
            let b = s
                .host
                .read_manifest(Path::new(&t.path), &name)
                .map_err(|e| Error::new(StatusCode::UNPROCESSABLE_ENTITY, error_codes::INVALID_VALUE, e))?
                .ok_or_else(|| Error::not_found(format!("{name} has no layout manifest")))?;
            let v: serde_json::Value = serde_json::from_slice(&b)
                .map_err(|_| Error::new(StatusCode::UNPROCESSABLE_ENTITY, error_codes::INVALID_VALUE, format!("the manifest of {name} does not parse")))?;
            if v.get("format").and_then(serde_json::Value::as_u64) != Some(u64::from(rynas_api_types::pcagent::MANIFEST_FORMAT)) {
                return Err(Error::new(StatusCode::UNPROCESSABLE_ENTITY, error_codes::INVALID_VALUE, format!("the manifest of {name} has a format this NAS does not know")));
            }
            Ok(b)
        })
        .await?
    }

    /// What an older restore script left in root snapshot `name` (no manifest).
    pub async fn restore_legacy(self: &Arc<Self>, device: &str, name: String) -> Res<RestoreLegacy> {
        let t = self.stored(device)?;
        let s = self.clone();
        blocking(move || {
            s.complete_entry(&t, &name)?;
            s.host.read_legacy(Path::new(&t.path), &name).map_err(Error::internal)
        })
        .await?
    }

    /// `btrfs send <snapshot> | zstd` (full) of the folder of `device` for a bare-metal
    /// restore: a complete read-only snapshot directly in the folder, the folder walked from
    /// `/` without symlinks and locked shared (no receive or retention pass meanwhile), one
    /// stream per PC and at most [`MAX_SENDS`] on the NAS, the send in its read-only unit
    /// ([`send_unit_properties`]); a client that goes away, takes nothing for
    /// [`SEND_STALL`], or whose session ends stops it. Audited.
    pub async fn restore_send(self: &Arc<Self>, device: &str, name: String, who: String, keepalive: Box<dyn Fn() -> bool + Send + Sync>) -> Res<axum::body::Body> {
        use rynas_api_types::pcagent::AGENT_ZSTD_WINDOW_LOG;
        let t = self.stored(device)?;
        let slot = SendSlot::take(self, device)?;
        let (s, n) = (self.clone(), name.clone());
        let lock = blocking(move || -> Res<FolderLock> {
            s.complete_entry(&t, &n)?;
            s.host
                .lock_shared(Path::new(&t.path))
                .map_err(|e| Error::new(StatusCode::CONFLICT, error_codes::CONFLICT, e))?
                .ok_or_else(|| Error::new(StatusCode::CONFLICT, error_codes::BUSY, "a receive or a retention pass of this PC is running: try again in a moment".into()))
        })
        .await??;
        let (tx, rx) = tokio::sync::mpsc::channel::<Result<axum::body::Bytes, std::io::Error>>(8);
        let hidden = self.other_folders(device);
        let (s, dev) = (self.clone(), device.to_string());
        tracing::info!(target: "rynas::audit", "pc backup: {dev}: restore send of {name} to {who}");
        std::thread::Builder::new()
            .name("pc-send".into())
            .spawn(move || {
                let _slot = slot;
                let w = ChanWriter { tx: tx.clone(), buf: Vec::new(), sent: 0, keepalive, last: std::time::Instant::now() };
                let r = (|| -> Result<u64, String> {
                    let mut enc = zstd::stream::write::Encoder::new(w, 3).map_err(|e| e.to_string())?;
                    enc.window_log(AGENT_ZSTD_WINDOW_LOG).map_err(|e| e.to_string())?;
                    let closed = tx.clone();
                    s.host.send(&dev, &lock, &name, &hidden, &mut enc, &|| closed.is_closed())?;
                    let mut w = enc.finish().map_err(|e| e.to_string())?;
                    std::io::Write::flush(&mut w).map_err(|e| e.to_string())?;
                    Ok(w.sent)
                })();
                drop(lock);
                match r {
                    Ok(bytes) => tracing::info!(target: "rynas::audit", "pc backup: {dev}: restore send of {name} done ({bytes} bytes)"),
                    Err(e) => {
                        tracing::warn!("pc backup: {dev}: restore send of {name} stopped: {e}");
                        // the body ends in an error, never cleanly; a client that takes
                        // nothing gets no wait (its stream is cut short, which its guard sees)
                        let _ = tx.try_send(Err(std::io::Error::other(e)));
                    }
                }
            })
            .map_err(Error::internal)?;
        let stream = futures_util::stream::unfold(rx, |mut rx| async move { rx.recv().await.map(|x| (x, rx)) });
        Ok(axum::body::Body::from_stream(stream))
    }
}

async fn blocking<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> Res<T> {
    tokio::task::spawn_blocking(f).await.map_err(Error::internal)
}

pub fn router(st: PbState) -> Router {
    let admins = st.as_ref().map(|s| s.admins.clone()).unwrap_or_default();
    Router::new()
        .route("/v1/pc-backups/setup", get(setup_get))
        .route("/v1/pc-backups/plan/adopt", post(adopt_plan))
        .route("/v1/pc-backups/targets", get(list_get).post(create_post))
        .route(
            "/v1/pc-backups/targets/{device}",
            get(detail_get).put(update_put).delete(remove_delete),
        )
        .route("/v1/pc-backups/targets/{device}/usage", post(usage_post))
        .route("/v1/pc-backups/targets/{device}/browse", get(browse_get))
        .route("/v1/pc-backups/targets/{device}/copy-out", post(copy_out_post))
        .route("/v1/pc-backups/plan/retention", post(retention_plan_post))
        .route("/v1/pc-backups/targets/{device}/prune", post(prune_post))
        .route("/v1/pc-backups/targets/{device}/sizes", post(sizes_post))
        .route(
            "/v1/pc-backups/targets/{device}/snapshots/{name}",
            axum::routing::delete(snapshot_delete),
        )
        .with_state(st)
        .route_layer(axum::middleware::from_fn_with_state(
            crate::roles::AdminGate {
                policy: admins,
                what: "PC backup",
            },
            crate::roles::admin_only,
        ))
}

async fn setup_get(State(st): State<PbState>) -> Res<Json<ReceiveSetup>> {
    let s = pb(&st)?;
    Ok(Json(blocking(move || s.setup()).await?))
}

async fn list_get(State(st): State<PbState>) -> Res<Json<Vec<PcTarget>>> {
    let s = pb(&st)?;
    Ok(Json(blocking(move || s.list()).await?))
}

#[derive(Deserialize)]
struct DetailQuery {
    /// The name or address the PC reaches the NAS by (the browser's, by default).
    #[serde(default)]
    host: String,
}

/// A host name or address for the snippets: `[A-Za-z0-9.:-]`, or the NAS name.
fn snippet_host(asked: &str, fallback: &str) -> String {
    let ok = !asked.is_empty()
        && asked.len() <= 253
        && asked.bytes().all(|b| b.is_ascii_alphanumeric() || b".:-[]".contains(&b));
    if ok { asked.to_string() } else { fallback.to_string() }
}

async fn detail_get(
    State(st): State<PbState>,
    UrlPath(device): UrlPath<String>,
    q: Result<Query<DetailQuery>, axum::extract::rejection::QueryRejection>,
) -> Res<Json<PcTargetDetail>> {
    let s = pb(&st)?;
    let Query(q) = q.map_err(|e| Error::bad_request(e.body_text()))?;
    let t = s.stored(&device)?;
    Ok(Json(
        blocking(move || {
            // one read of the folder for the view, the retention plan and the measure plan
            let v = s.view(&device, &t, rynas_tasks::now_ms());
            let nas = t.retention.owner == RetentionOwner::Nas;
            // the SSH steps only for a folder btrbk sends into over SSH (the page shows them
            // for no other): an agent folder asks neither systemd nor `sshd -T`
            let (key_line, key_commands, client_config, test_commands) = if t.agent {
                (None, String::new(), String::new(), String::new())
            } else {
                let host = snippet_host(&q.host, &s.hostname());
                let port = receive::sshd_port(&s.host.facts().sshd_config);
                let key_line = receive::parse_public_key(&t.public_key)
                    .ok()
                    .map(|(k, b)| {
                        let pins: Vec<String> = pinned_names(Path::new(&t.path)).into_iter().collect();
                        receive::key_line(&device, &t.path, &t.key_policy(), &pins, &k, &b)
                    });
                (key_line, receive::client_key_commands(&device), receive::client_config(&device, &host, port, &t.path, nas), receive::client_test_commands(&host, port))
            };
            let plan = match &v.entries {
                Some(e) if nas => s.preview_of(&t, &t.retention, &t.rules(), e).items,
                _ => Vec::new(),
            };
            PcTargetDetail {
                measure_plan: v.entries.as_deref().map(|e| s.plan_measure(&t, e)),
                plan,
                key_line,
                key_commands,
                client_config,
                manifest_hook: if t.agent { String::new() } else { receive::manifest_hook() },
                test_commands,
                target: v.target,
                list: v.list,
                runs: v.runs,
                sizes_from_quota: v.quota,
            }
        })
        .await?,
    ))
}

fn check_key(k: &str) -> Res<()> {
    if k.trim().is_empty() {
        return Ok(());
    }
    receive::parse_public_key(k)
        .map(|_| ())
        .map_err(|m| Error::invalid("public_key", m))
}

fn check_policy(alert_days: u32, d: &DeletePolicy) -> Res<()> {
    if alert_days > 365 {
        return Err(Error::invalid("alert_days", "at most 365 days"));
    }
    if d.keep_last > 1000 {
        return Err(Error::invalid("delete.keep_last", "at most 1000"));
    }
    if d.min_age_days > 3650 {
        return Err(Error::invalid("delete.min_age_days", "at most 3650 days"));
    }
    Ok(())
}

/// The settings added for NAS-side retention and alerts.
fn check_more(alert_hours: u32, retention: Option<&PcRetention>, ignored: Option<&[String]>) -> Res<()> {
    if alert_hours > 24 * 365 {
        return Err(Error::invalid("alert_hours", "at most 8760 hours"));
    }
    if let Some(r) = retention {
        let g = &r.gfs;
        if !rynas_btrfs::btrbk::valid_min(&g.min) {
            return Err(Error::invalid("retention.gfs.min", "all, latest or <n>h|d|w|m|y"));
        }
        for (n, f) in [(g.hourly, "hourly"), (g.daily, "daily"), (g.weekly, "weekly"), (g.monthly, "monthly"), (g.yearly, "yearly")] {
            if n > 1000 {
                return Err(Error::invalid(format!("retention.gfs.{f}"), "at most 1000"));
            }
        }
    }
    if let Some(ig) = ignored {
        let ok = |g: &String| !g.is_empty() && g.len() <= 128 && !g.contains(['/', '\n', '\0']);
        if ig.len() > 64 || !ig.iter().all(ok) {
            return Err(Error::invalid("ignored_groups", "at most 64 subvolume names"));
        }
    }
    Ok(())
}

async fn adopt_plan(
    State(st): State<PbState>,
    body: Result<Json<AdoptRequest>, JsonRejection>,
) -> Res<Json<AdoptPreview>> {
    let s = pb(&st)?;
    let Json(req) = body?;
    receive::valid_path(&req.path).map_err(|m| Error::invalid("path", m))?;
    let path = req.path.clone();
    let (refused, scan, change) = blocking(move || {
        let p = Path::new(&path);
        (s.adopt_refused(&path), s.host.scan(p), s.permission_change(p))
    })
    .await?;
    if let Some(m) = refused {
        return Err(Error::invalid("path", m));
    }
    let Some((sub, entries, other)) = scan.map_err(|m| Error::invalid("path", m))? else {
        return Err(Error::invalid("path", "no such folder").field("path"));
    };
    let sum = receive::summarize(&entries, &DeletePolicy::default(), rynas_tasks::now_ms());
    Ok(Json(AdoptPreview {
        suggested_device: receive::device_from_path(&req.path),
        path: req.path,
        subvolume: sub,
        list: sum.list,
        groups: sum.groups,
        other_entries: other,
        permission_change: change,
    }))
}

#[derive(Deserialize, Default)]
struct CreateQuery {
    /// The adopt plan's `permission_change` was shown and accepted.
    #[serde(default)]
    confirm_permission_change: bool,
}

async fn create_post(
    State(st): State<PbState>,
    hd: HeaderMap,
    q: Result<Query<CreateQuery>, axum::extract::rejection::QueryRejection>,
    body: Result<Json<PcTargetCreate>, JsonRejection>,
) -> Res<Response> {
    let (s, who) = (pb(&st)?, user(&hd)?);
    let Query(q) = q.map_err(|e| Error::bad_request(e.body_text()))?;
    let Json(req) = body?;
    if !valid_device(&req.device) {
        return Err(Error::invalid("device", "lowercase letters, digits and -, at most 32"));
    }
    if req.description.chars().count() > 120 {
        return Err(Error::invalid("description", "at most 120 characters"));
    }
    receive::valid_path(&req.path).map_err(|m| Error::invalid("path", m))?;
    check_key(&req.public_key)?;
    let mut req = req;
    if req.agent {
        if !req.public_key.trim().is_empty() {
            return Err(Error::invalid("public_key", "a folder for rynas-agent takes no SSH key"));
        }
        // the agent never deletes on the NAS: retention is the NAS's
        req.retention.owner = RetentionOwner::Nas;
    } else if req.link_device {
        return Err(Error::invalid("device", "only a folder for rynas-agent takes a paired PC"));
    }
    check_policy(req.alert_days, &req.delete)?;
    check_more(req.alert_hours, Some(&req.retention), None)?;
    // early answers; checked again under the change lock in the task
    s.clash(&req.device, &req.path)?;
    if req.adopt {
        let (s2, path) = (s.clone(), req.path.clone());
        let (refused, change) = blocking(move || {
            (s2.adopt_refused(&path), s2.permission_change(Path::new(&path)))
        })
        .await?;
        if let Some(m) = refused {
            return Err(Error::invalid("path", m));
        }
        if change.is_some() && !q.confirm_permission_change {
            return Err(Error::invalid(
                "path",
                "adopting changes the folder's owner and mode: confirm the change shown by the plan",
            ));
        }
    }
    let s2 = s.clone();
    let who2 = who.clone();
    let id = s.ops.tasks.spawn("pcbackup.create", &who, move |ctx| async move {
        let (s, who) = (s2, who2);
        let _g = s.change.lock().await;
        let s3 = s.clone();
        let req2 = req.clone();
        let log = tokio::task::spawn_blocking(move || -> Result<Vec<String>, String> {
            let (s, req) = (s3, req2);
            s.clash(&req.device, &req.path).map_err(|e| e.2)?;
            let f = s.host.facts();
            let btrfs = f.btrfs.ok_or("btrfs-progs is not installed")?;
            // an agent folder needs no SSH account, key or sudoers line
            let mut log = if req.agent {
                Vec::new()
            } else {
                let mut roots = s.roots();
                roots.push(req.path.clone());
                s.host.ensure_account(&btrfs, &roots)?
            };
            let path = Path::new(&req.path);
            match (s.host.scan(path)?, req.adopt) {
                (Some((_, entries, _)), true) => {
                    if let Some(m) = s.adopt_refused(&req.path) {
                        return Err(format!("{}: {m}", req.path));
                    }
                    if let Some(c) = s.permission_change(path) {
                        log.push(format!(
                            "{}: owner {}:{} mode {:o} -> root:{ACCOUNT} 750",
                            req.path, c.uid, c.gid, c.mode
                        ));
                    }
                    s.host.prepare_adopted(path, req.agent)?;
                    log.push(format!("{} adopted as it is: {} snapshots", req.path, entries.len()));
                }
                (None, true) => return Err(format!("{}: no such folder", req.path)),
                (Some(_), false) => {
                    return Err(format!("{} already exists: adopt it instead", req.path));
                }
                (None, false) => {
                    s.host.create_folder(path, req.agent)?;
                    log.push(format!("subvolume {} created", req.path));
                }
            }
            s.edit(|r| {
                r.targets.insert(
                    req.device.clone(),
                    Stored {
                        description: req.description.trim().to_string(),
                        path: req.path.clone(),
                        public_key: req.public_key.trim().to_string(),
                        alert_days: req.alert_days,
                        delete: req.delete,
                        adopted: req.adopt,
                        created_at_ms: rynas_tasks::now_ms(),
                        usage: None,
                        alerted: false,
                        alert_hours: req.alert_hours,
                        retention: req.retention.clone(),
                        agent: req.agent,
                        ..Default::default()
                    },
                );
            })?;
            if !req.agent {
                s.host.write_keys(&s.keys_text())?;
                log.push("keys of the account written".into());
            }
            Ok(log)
        })
        .await
        .map_err(|e| e.to_string())??;
        for l in log {
            ctx.log(&l);
        }
        audit(&who, if req.adopt { "adopt" } else { "create" }, &req.device);
        // the PC paired under this name moves here in the same task: a closed page does not
        // leave the folder without its PC
        if req.link_device {
            let (s3, dev) = (s.clone(), req.device.clone());
            let moved = tokio::task::spawn_blocking(move || match s3.agent_link.get() {
                Some(link) => link(&dev),
                None => Err("rynas-agent's side is not running".into()),
            })
            .await
            .map_err(|e| e.to_string())?;
            match moved {
                Ok(()) => ctx.log(&format!("the paired PC {} now sends into this folder", req.device)),
                Err(e) => ctx.partial(format!("the folder exists, but the paired PC {} was not moved to it: {e}", req.device)),
            }
        }
        Ok(())
    })?;
    Ok(started(id))
}

async fn update_put(
    State(st): State<PbState>,
    hd: HeaderMap,
    UrlPath(device): UrlPath<String>,
    body: Result<Json<PcTargetUpdate>, JsonRejection>,
) -> Res<Response> {
    let (s, who) = (pb(&st)?, user(&hd)?);
    let Json(mut req) = body?;
    let cur = s.stored(&device)?;
    if req.description.chars().count() > 120 {
        return Err(Error::invalid("description", "at most 120 characters"));
    }
    check_key(&req.public_key)?;
    let agent = req.agent.unwrap_or(cur.agent);
    if agent {
        if !req.public_key.trim().is_empty() {
            return Err(Error::invalid("public_key", "a folder for rynas-agent takes no SSH key"));
        }
        // the agent never deletes on the NAS: retention is the NAS's
        let mut r = req.retention.take().unwrap_or_else(|| cur.retention.clone());
        r.owner = RetentionOwner::Nas;
        req.retention = Some(r);
    }
    check_policy(req.alert_days, &req.delete)?;
    check_more(req.alert_hours, req.retention.as_ref(), req.ignored_groups.as_deref())?;
    let switched = agent != cur.agent;
    let s2 = s.clone();
    let who2 = who.clone();
    let id = s.ops.tasks.spawn("pcbackup.update", &who, move |ctx| async move {
        let (s, who) = (s2, who2);
        let _g = s.change.lock().await;
        let s3 = s.clone();
        let dev = device.clone();
        let log = tokio::task::spawn_blocking(move || -> Result<Vec<String>, String> {
            s3.edit(|r| {
                if let Some(t) = r.targets.get_mut(&dev) {
                    t.description = req.description.trim().to_string();
                    t.public_key = req.public_key.trim().to_string();
                    t.alert_days = req.alert_days;
                    t.delete = req.delete;
                    t.alert_hours = req.alert_hours;
                    if let Some(r) = &req.retention {
                        t.retention = r.clone();
                    }
                    if let Some(g) = &req.ignored_groups {
                        t.ignored_groups = g.clone();
                    }
                    t.agent = agent;
                }
            })?;
            let mut log = Vec::new();
            let roots = s3.roots();
            if roots.is_empty() {
                // no PC sends over SSH any more
                if switched {
                    log.extend(s3.host.remove_account()?);
                }
            } else {
                if switched {
                    let btrfs = s3.host.facts().btrfs.ok_or("btrfs-progs is not installed")?;
                    log.extend(s3.host.ensure_account(&btrfs, &roots)?);
                }
                s3.host.write_keys(&s3.keys_text())?;
                log.push("keys of the account written".into());
            }
            if switched {
                // the snapshots stay as they are: the chain goes on with the other sender
                s3.host.prepare_adopted(Path::new(&cur.path), agent)?;
                log.push(if agent {
                    format!("{dev}: now sent by rynas-agent over HTTPS (key line removed)")
                } else {
                    format!("{dev}: now sent by btrbk over SSH")
                });
            }
            Ok(log)
        })
        .await
        .map_err(|e| e.to_string())??;
        for l in log {
            ctx.log(&l);
        }
        ctx.log("settings saved");
        audit(&who, "update", &device);
        Ok(())
    })?;
    Ok(started(id))
}

async fn remove_delete(
    State(st): State<PbState>,
    hd: HeaderMap,
    UrlPath(device): UrlPath<String>,
) -> Res<Response> {
    let (s, who) = (pb(&st)?, user(&hd)?);
    let t = s.stored(&device)?;
    let s2 = s.clone();
    let who2 = who.clone();
    let id = s.ops.tasks.spawn("pcbackup.remove", &who, move |ctx| async move {
        let (s, who) = (s2, who2);
        let _g = s.change.lock().await;
        let s3 = s.clone();
        let dev = device.clone();
        let path = t.path.clone();
        let log = tokio::task::spawn_blocking(move || -> Result<Vec<String>, String> {
            s3.edit(|r| {
                r.targets.remove(&dev);
            })?;
            s3.last_views.lock().unwrap().remove(&dev);
            s3.due.lock().unwrap().remove(&dev);
            s3.prune_deferred.lock().unwrap().remove(&dev);
            let roots = s3.roots();
            let mut log = Vec::new();
            if roots.is_empty() {
                // the last device: no account, sudoers or keys left behind
                log.extend(s3.host.remove_account()?);
            } else {
                s3.host.write_keys(&s3.keys_text())?;
                if let Some(btrfs) = s3.host.facts().btrfs {
                    log.extend(s3.host.ensure_account(&btrfs, &roots)?);
                }
            }
            if let Err(e) = s3.host.release_folder(Path::new(&path)) {
                log.push(format!("{path}: group not changed back: {e}"));
            }
            Ok(log)
        })
        .await
        .map_err(|e| e.to_string())??;
        for l in log {
            ctx.log(&l);
        }
        ctx.log(&format!(
            "{device}: key removed; the folder {} and its snapshots stay",
            t.path
        ));
        // the agent PC bound to this folder: its token stops working with it at once
        if t.agent
            && let Some(f) = s.on_agent_removed.get()
        {
            f(&device, t.created_at_ms);
            ctx.log(&format!("{device}: the PC bound to this folder can no longer send into it"));
        }
        let removed = |key: String| field(code(resolved(NotifyCategory::Backup, "pcbackup", key, format!("{device} removed")), "pcbackup.removed"), "device", &device);
        if t.alerted {
            s.notifier.emit(removed(format!("pcbackup:late:{device}")));
        }
        for k in t.open_alerts.keys() {
            s.notifier.emit(removed(format!("pcbackup:{k}:{device}")));
        }
        audit(&who, "remove", &device);
        Ok(())
    })?;
    Ok(started(id))
}

/// The space measure (one task for the folder and every snapshot), or the one running.
async fn usage_post(
    State(st): State<PbState>,
    hd: HeaderMap,
    UrlPath(device): UrlPath<String>,
) -> Res<Response> {
    let (s, who) = (pb(&st)?, user(&hd)?);
    let id = s.start_measure(&device, &who, false)?.ok_or_else(|| Error::internal("the measure did not start"))?;
    Ok(started(id))
}

#[derive(Deserialize)]
struct BrowseQuery {
    snapshot: String,
    #[serde(default)]
    path: String,
}

/// The path of snapshot `name` of a device (a direct child with a btrbk name).
fn snapshot_path(t: &Stored, name: &str) -> Res<PathBuf> {
    if name.contains('/') || rynas_btrfs::name::split_snapshot_name(name).is_none() {
        return Err(Error::invalid("snapshot", "not a snapshot of this device"));
    }
    Ok(Path::new(&t.path).join(name))
}

async fn browse_get(
    State(st): State<PbState>,
    UrlPath(device): UrlPath<String>,
    q: Result<Query<BrowseQuery>, axum::extract::rejection::QueryRejection>,
) -> Res<Json<SnapshotListing>> {
    let s = pb(&st)?;
    let Query(q) = q.map_err(|e| Error::bad_request(e.body_text()))?;
    let t = s.stored(&device)?;
    let snap = snapshot_path(&t, &q.snapshot)?;
    let path = q.path.clone();
    let (entries, truncated) = blocking(move || s.host.browse(&snap, &path)).await??;
    let path = rynas_btrfs::browse::components(&q.path)?.join("/");
    Ok(Json(SnapshotListing {
        id: q.snapshot,
        path,
        entries,
        truncated,
    }))
}

/// A folder to copy into: absolute, normalized, not a system folder (spaces are fine: no
/// shell ever sees it).
fn valid_dest(p: &str) -> Result<(), &'static str> {
    let parts: Vec<&str> = p.strip_prefix('/').map(|r| r.split('/').collect()).unwrap_or_default();
    if parts.len() < 2 || p.len() > 1024 || p.contains(['\0', '\n']) {
        return Err("an absolute folder inside a volume, such as /volume1/restore");
    }
    if parts.iter().any(|s| s.is_empty() || *s == "." || *s == "..") {
        return Err("no empty, . or .. parts and no trailing /");
    }
    let sys = ["etc", "usr", "bin", "sbin", "lib", "boot", "proc", "sys", "dev", "run", "root"];
    if sys.contains(&parts[0]) || p.starts_with("/var/lib/rynas") {
        return Err("not inside a system folder");
    }
    Ok(())
}

async fn copy_out_post(
    State(st): State<PbState>,
    hd: HeaderMap,
    UrlPath(device): UrlPath<String>,
    body: Result<Json<CopyOutRequest>, JsonRejection>,
) -> Res<Response> {
    let (s, who) = (pb(&st)?, user(&hd)?);
    let Json(req) = body?;
    let t = s.stored(&device)?;
    let snap = snapshot_path(&t, &req.snapshot)?;
    if rynas_btrfs::browse::components(&req.path)?.is_empty() {
        return Err(Error::invalid("path", "choose a file or folder inside the snapshot"));
    }
    let dest = req.destination.trim().to_string();
    // also where it really leads: a link on the way may point into a system folder
    valid_dest(&dest).and_then(|()| valid_dest(&canonical(&dest))).map_err(|m| Error::invalid("destination", m))?;
    // never in or above any PC's folder (their staging folders included), whatever path
    // leads there, nor in a share that overlaps one (read-only in the file manager)
    if let Some(m) = s.copy_out_refusal(&dest) {
        return Err(Error::invalid("destination", m));
    }
    let s2 = s.clone();
    let who2 = who.clone();
    let id = s.ops.tasks.spawn("pcbackup.copy_out", &who, move |ctx| async move {
        let (s, who) = (s2, who2);
        let ctx2 = ctx.clone();
        let rel = req.path.clone();
        let d = dest.clone();
        let line = tokio::task::spawn_blocking(move || {
            s.host.copy_out(&snap, &rel, Path::new(&d), &|| ctx2.is_cancelled())
        })
        .await
        .map_err(|e| e.to_string())??;
        ctx.log(&line);
        audit(&who, "copy_out", &format!("{device}/{}:{} -> {dest}", req.snapshot, req.path));
        Ok(())
    })?;
    Ok(started(id))
}

/// What the NAS would delete now with these retention settings (read only).
async fn retention_plan_post(
    State(st): State<PbState>,
    body: Result<Json<PcRetentionPlanRequest>, JsonRejection>,
) -> Res<Json<PcRetentionPreview>> {
    let s = pb(&st)?;
    let Json(req) = body?;
    let t = s.stored(&req.device).map_err(|e| e.field("device"))?;
    check_policy(0, &req.delete)?;
    check_more(0, Some(&req.retention), None)?;
    let p = blocking(move || s.preview(&t, &req.retention, &req.delete)).await?;
    Ok(Json(p.map_err(Error::internal)?))
}

fn not_nas_owned(device: &str) -> Error {
    Error::new(
        StatusCode::CONFLICT,
        error_codes::CONFLICT,
        format!("{device}: the PC deletes its old snapshots; set the NAS to own retention first"),
    )
}

/// A retention pass now (the timer's passes do the same).
async fn prune_post(State(st): State<PbState>, hd: HeaderMap, UrlPath(device): UrlPath<String>) -> Res<Response> {
    let (s, who) = (pb(&st)?, user(&hd)?);
    if s.stored(&device)?.retention.owner != RetentionOwner::Nas {
        return Err(not_nas_owned(&device));
    }
    let s2 = s.clone();
    let who2 = who.clone();
    let id = s.ops.tasks.spawn("pcbackup.prune", &who, move |ctx| async move {
        let (s, who) = (s2, who2);
        let _g = s.change.lock().await;
        let ctx2 = ctx.clone();
        let dev = device.clone();
        let s3 = s.clone();
        let run = tokio::task::spawn_blocking(move || s3.prune(&dev, &|l| ctx2.log(l)))
            .await
            .map_err(|e| e.to_string())??;
        audit(&who, "prune", &device);
        if let Some(e) = run.error {
            return Err(e);
        }
        if run.postponed {
            ctx.log(&format!("{device}: a backup is being received; the pass is postponed to the next one, at the end of the receive or within the hour"));
            return Ok(());
        }
        ctx.log(&format!("{device}: {} snapshots deleted", run.deleted));
        Ok(())
    })?;
    Ok(started(id))
}

/// The sizes of the snapshots come with the space measure: the same task (kept for older
/// pages).
async fn sizes_post(State(st): State<PbState>, hd: HeaderMap, UrlPath(device): UrlPath<String>) -> Res<Response> {
    usage_post(State(st), hd, UrlPath(device)).await
}

/// Why an administrator may not delete snapshot `name` now.
fn manual_delete_refusal(entries: &[Entry], name: &str, device: &str, receiving: bool) -> Option<Error> {
    let Some(e) = entries.iter().find(|e| e.name == name && e.info.is_some()) else {
        return Some(Error::not_found(format!("no snapshot {name}")));
    };
    if receive::parents(entries, rynas_tasks::now_ms()).contains(name) {
        return Some(
            Error::new(
                StatusCode::CONFLICT,
                error_codes::CONFLICT,
                format!("{name} is the parent of the next incremental send of {device}"),
            )
            .field("snapshot"),
        );
    }
    if e.incomplete() && receiving {
        return Some(Error::new(StatusCode::CONFLICT, error_codes::BUSY, "a receive is running".into()));
    }
    None
}

/// Deletes one snapshot by hand (an interrupted receive, or an old snapshot). The parent of
/// the PC's next incremental send is refused (409): deleting it would force a full send.
async fn snapshot_delete(
    State(st): State<PbState>,
    hd: HeaderMap,
    UrlPath((device, name)): UrlPath<(String, String)>,
) -> Res<Response> {
    let (s, who) = (pb(&st)?, user(&hd)?);
    let t = s.stored(&device)?;
    snapshot_path(&t, &name)?;
    let (s3, path) = (s.clone(), t.path.clone());
    let early = blocking(move || {
        let root = Path::new(&path);
        s3.host.scan(root).map(|x| (x.map(|(_, e, _)| e).unwrap_or_default(), s3.host.receiving(root)))
    })
    .await?
    .map_err(Error::internal)?;
    if let Some(e) = manual_delete_refusal(&early.0, &name, &device, early.1) {
        return Err(e);
    }
    let s2 = s.clone();
    let who2 = who.clone();
    let id = s.ops.tasks.spawn("pcbackup.delete_snapshot", &who, move |ctx| async move {
        let (s, who) = (s2, who2);
        let _g = s.change.lock().await;
        let (s3, n3, d3, path) = (s.clone(), name.clone(), device.clone(), t.path.clone());
        tokio::task::spawn_blocking(move || -> Result<(), String> {
            let root = Path::new(&path);
            let lock = s3.host.lock(root)?.ok_or("a receive is running: try again when it ends")?;
            let (_, entries, _) = s3.host.scan(root)?.ok_or("the folder is gone")?;
            if let Some(e) = manual_delete_refusal(&entries, &n3, &d3, false) {
                return Err(e.2);
            }
            s3.host.delete_snapshot(&lock, &n3)?;
            drop(lock);
            s3.after_manual_delete(&d3, &entries, &n3);
            // Storage › Space brings the volume's numbers up to date
            crate::space::snapshots_changed(Some(root));
            Ok(())
        })
        .await
        .map_err(|e| e.to_string())??;
        ctx.log(&format!("{device}: {name} deleted"));
        audit(&who, "delete_snapshot", &format!("{device}/{name}"));
        Ok(())
    })?;
    Ok(started(id))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retention_waits_a_day_at_most_for_sleeping_disks() {
        let now = 10 * PRUNE_ASLEEP_DEADLINE_MS;
        assert!(prune_now(true, None, now));
        assert!(!prune_now(false, Some(now), now));
        assert!(!prune_now(false, Some(now - PRUNE_ASLEEP_DEADLINE_MS + 1), now));
        assert!(prune_now(false, Some(now - PRUNE_ASLEEP_DEADLINE_MS), now));
    }

    #[test]
    fn a_snapshot_that_cannot_go_never_stops_the_others() {
        let item = |name: &str| RetentionItem { name: name.into(), group: "home".into(), keep: false, reason: RetentionReason::Expired, until_ms: None };
        let items = [item("home.1"), item("home.2"), item("home.3")];
        let todo: Vec<&RetentionItem> = items.iter().collect();
        let mut tried = Vec::new();
        // the first one is busy (mounted elsewhere): the two after it still go
        let (done, err) = delete_each(&todo, |i| {
            tried.push(i.name.clone());
            if i.name == "home.1" { Err("Device or resource busy".into()) } else { Ok(()) }
        });
        assert_eq!(tried, ["home.1", "home.2", "home.3"]);
        assert_eq!(done.iter().map(|i| i.name.as_str()).collect::<Vec<_>>(), ["home.2", "home.3"]);
        assert_eq!(err.as_deref(), Some("1 of 3 not deleted, first home.1: Device or resource busy"));
        let (done, err) = delete_each(&todo, |_| Ok(()));
        assert_eq!((done.len(), err), (3, None));
    }

    #[test]
    fn mounts() {
        let mi = "\
29 1 0:26 /@ / rw - btrfs /dev/sda2 rw\n\
30 29 0:27 / /volume1 rw,relatime - btrfs /dev/md2 rw\n\
31 29 0:28 / /boot rw - vfat /dev/sda1 rw\n\
32 29 0:26 /@home /home rw - btrfs /dev/sda2 rw\n\
33 29 0:29 / /srv/data rw - btrfs /dev/md3 rw\n\
34 29 0:30 / /mnt/usb\\040disk rw - btrfs /dev/sdc1 rw\n";
        // the btrfs root offers the system volume's folder (D-ROOTVOL)
        assert_eq!(btrfs_mounts(mi), ["/srv/data", "/volume1", "/srv/rynas/system"]);
        assert_eq!(btrfs_mounts("1 0 0:1 / / rw - ext4 /dev/sda2 rw\n"), Vec::<String>::new());
        // the system volume follows a /srv of its own, listed once when it is mounted
        let srv = "1 0 8:2 / / rw - ext4 /dev/sda2 rw\n2 1 0:44 / /srv rw - btrfs /dev/sdb1 rw\n";
        assert_eq!(btrfs_mounts(srv), ["/srv", "/srv/rynas/system"]);
        let mounted = format!("{srv}3 2 0:44 /@rynas-system /srv/rynas/system rw - btrfs /dev/sdb1 rw\n");
        assert_eq!(btrfs_mounts(&mounted), ["/srv", "/srv/rynas/system"]);
        let other = "1 0 0:21 / / rw - btrfs /dev/sda2 rw\n2 1 8:17 / /srv rw - ext4 /dev/sdb1 rw\n";
        assert_eq!(btrfs_mounts(other), Vec::<String>::new());
    }

    #[test]
    fn pc_folders_and_shares_never_overlap() {
        let shares = vec!["/volume1/Documents".to_string(), "/volume1/media/".to_string()];
        // a share's folder, one inside a share, one holding a share: refused, naming the share
        for (path, share) in [("/volume1/Documents", "/volume1/Documents"), ("/volume1/Documents/pc-backups/laptop", "/volume1/Documents"), ("/volume1", "/volume1/Documents"), ("/volume1/media/x", "/volume1/media")] {
            let m = share_overlap(path, &shares).unwrap_or_else(|| panic!("{path}"));
            assert!(m.contains(share), "{m}");
            assert!(adopt_refusal(path, &shares, &[]).is_some(), "{path}");
        }
        // beside them, and a sibling with a longer name
        for path in ["/volume1/pc-backups/laptop", "/volume1/Documents2/pc", "/volume2/x"] {
            assert!(share_overlap(path, &shares).is_none(), "{path}");
            assert!(adopt_refusal(path, &shares, &[]).is_none(), "{path}");
        }
        // existing installs: which shares overlap which PC folders
        let folders = vec![("laptop".to_string(), "/volume1/Documents/pc-backups/laptop".to_string()), ("desk".to_string(), "/volume2/pc/desk".to_string())];
        let named = vec![
            ("Documents".to_string(), "/volume1/Documents".to_string()),
            ("Desk".to_string(), "/volume2/pc/desk/@.20261113T1543".to_string()),
            ("Media".to_string(), "/volume1/media".to_string()),
            ("Empty".to_string(), String::new()),
        ];
        assert_eq!(overlapping_shares(&folders, &named), [("Documents".to_string(), "laptop".to_string()), ("Desk".to_string(), "desk".to_string())]);
    }

    fn entry(group: &str, at_s: i64, done: bool) -> Entry {
        Entry {
            name: format!("{group}.{}", rynas_btrfs::name::long_timestamp(at_s)),
            info: Some(rynas_btrfs::ioctl::SubvolInfo {
                readonly: done,
                received_uuid: done.then(|| "6f1c2a8e-0d3b-4c5e-9a7f-000000000001".into()),
                uuid: Some(format!("u-{group}-{at_s}")),
                otime: at_s,
                ..Default::default()
            }),
        }
    }

    fn now_s() -> i64 {
        (rynas_tasks::now_ms() / 1000) as i64
    }

    fn keep_of(plan: &[RetentionItem], name: &str) -> (bool, RetentionReason) {
        let i = plan.iter().find(|i| i.name == name).unwrap_or_else(|| panic!("{name} not in the plan"));
        (i.keep, i.reason)
    }

    #[test]
    fn retention_keeps_the_parent_the_floor_and_the_counts() {
        let now = now_s();
        let day = 86_400;
        // one snapshot a day for 60 days, newest first as scanned
        let mut e: Vec<Entry> = (1..=60).map(|d| entry("home", now - d * day, true)).collect();
        e.insert(0, entry("root", now - 50 * day, true));
        let gfs = Retention { preset: None, hourly: 0, daily: 7, weekly: 0, monthly: 0, yearly: 0, min: "latest".into() };
        let floor = DeletePolicy { allowed: false, keep_last: 0, min_age_days: 0 };
        let plan = retention_plan(&e, &gfs, &floor, &BTreeSet::new(), false, now as u64 * 1000, &BTreeSet::new());
        // the newest of each subvolume is the parent, however old (root only has one)
        assert_eq!(keep_of(&plan, &e[1].name), (true, RetentionReason::Parent));
        assert_eq!(keep_of(&plan, &e[0].name), (true, RetentionReason::Parent));
        assert_eq!(keep_of(&plan, &e[3].name), (true, RetentionReason::Daily));
        assert_eq!(keep_of(&plan, &e[30].name), (false, RetentionReason::Expired));
        let kept = plan.iter().filter(|i| i.keep).count();
        assert!((7..=9).contains(&kept), "{kept} kept");
        // a snapshot pinned in Storage › Space stays whatever the counts say
        let root = Path::new("/volume1/pc/laptop");
        let pins: BTreeSet<String> = [root.join(&e[30].name).display().to_string(), format!("/volume1/pc/other/{}", e[31].name)].into();
        let pinned = pinned_in(&pins, root);
        assert_eq!(pinned.len(), 1);
        let plan = retention_plan(&e, &gfs, &floor, &BTreeSet::new(), false, now as u64 * 1000, &pinned);
        assert_eq!(keep_of(&plan, &e[30].name), (true, RetentionReason::Pinned));
        assert_eq!(keep_of(&plan, &e[31].name), (false, RetentionReason::Expired));
        // a floor of 100 days keeps everything
        let floor = DeletePolicy { allowed: true, keep_last: 1, min_age_days: 100 };
        assert!(retention_plan(&e, &gfs, &floor, &BTreeSet::new(), false, now as u64 * 1000, &BTreeSet::new()).iter().all(|i| i.keep));
        // min "all" keeps everything too; monthly counts keep the first of each month
        let all = Retention { min: "all".into(), ..gfs.clone() };
        assert!(retention_plan(&e, &all, &DeletePolicy::default(), &BTreeSet::new(), false, now as u64 * 1000, &BTreeSet::new()).iter().all(|i| i.keep));
        let monthly = Retention { daily: 0, monthly: 12, ..gfs };
        let plan = retention_plan(&e, &monthly, &DeletePolicy::default(), &BTreeSet::new(), false, now as u64 * 1000, &BTreeSet::new());
        let months = plan.iter().filter(|i| i.reason == RetentionReason::Monthly).count();
        assert!((1..=3).contains(&months), "{months}");
    }

    #[test]
    fn retention_and_interrupted_or_future_snapshots() {
        let now = now_s();
        let e = vec![
            entry("home", now + 400 * 86_400, true),
            entry("home", now - 120, false),
            entry("home", now - 7200, false),
            entry("home", now - 86_400, true),
            entry("home", now - 9 * 86_400, true),
        ];
        let gfs = Retention { preset: None, hourly: 0, daily: 1, weekly: 0, monthly: 0, yearly: 0, min: "latest".into() };
        let floor = DeletePolicy::default();
        let plan = retention_plan(&e, &gfs, &floor, &BTreeSet::new(), false, now as u64 * 1000, &BTreeSet::new());
        // a name in the future stays and is not the parent: the real newest is
        assert_eq!(keep_of(&plan, &e[0].name), (true, RetentionReason::Future));
        assert_eq!(keep_of(&plan, &e[3].name), (true, RetentionReason::Parent));
        // an interrupted receive goes after an hour, not before, and never while receiving
        assert_eq!(keep_of(&plan, &e[1].name), (true, RetentionReason::Interrupted));
        assert_eq!(keep_of(&plan, &e[2].name), (false, RetentionReason::Interrupted));
        assert_eq!(keep_of(&plan, &e[4].name), (false, RetentionReason::Expired));
        let busy = retention_plan(&e, &gfs, &floor, &BTreeSet::new(), true, now as u64 * 1000, &BTreeSet::new());
        assert_eq!(keep_of(&busy, &e[2].name), (true, RetentionReason::Interrupted));
    }

    fn listed(e: &[Entry]) -> Vec<ReceivedSnapshot> {
        receive::summarize(e, &DeletePolicy::default(), rynas_tasks::now_ms()).list
    }

    #[test]
    fn runs_group_by_timestamp_and_name_what_is_missing() {
        let t = now_s() - 3 * 3600;
        let e = vec![entry("home", t, true), entry("root", t, true), entry("home", t - 86_400, true), entry("root", t - 86_400, false)];
        let mut l = listed(&e);
        for s in l.iter_mut() {
            s.size = Some(SnapshotSize { referenced_bytes: 10, exclusive_bytes: 1, ..Default::default() });
        }
        let expected = BTreeSet::from(["home".to_string(), "root".to_string()]);
        let r = runs(&l, &expected);
        assert_eq!(r.len(), 2);
        assert!(r[0].lacks.is_empty() && !r[0].incomplete);
        assert_eq!((r[0].referenced_bytes, r[0].exclusive_bytes), (Some(20), Some(2)));
        assert_eq!(r[1].lacks, ["root"]);
        assert!(r[1].incomplete);
        let k = |n: &[(&str, &str)]| run_keys(&n.iter().map(|(a, b)| (*a, *b, None)).collect::<Vec<_>>()).into_iter().map(|k| k.unwrap_or_default()).collect::<Vec<_>>();
        // with receive times: a run whose @home failed, then one in the same minute that names
        // its @home without a suffix: two runs, the first partial, never one mixed run
        let timed = run_keys(&[("@.20261110T0300", "@", Some(1)), ("@.20261110T0300_1", "@", Some(5)), ("@home.20261110T0300", "@home", Some(7))]);
        assert_eq!(timed, [Some("20261110T0300".to_string()), Some("20261110T0300_1".to_string()), Some("20261110T0300_1".to_string())]);
        // btrbk's `_N` of a name taken belongs to the same run; `short` names keep it
        assert_eq!(k(&[("home.20261110T0300_2", "home"), ("root.20261110T0300", "root")]), ["20261110T0300", "20261110T0300"]);
        assert_eq!(k(&[("home.20261110_101500", "home")]), ["20261110_101500"]);
        // two runs in the same minute stay two runs, each with one snapshot per subvolume
        let two = k(&[("@.20261110T0300", "@"), ("@home.20261110T0300", "@home"), ("@.20261110T0300_1", "@"), ("@home.20261110T0300_1", "@home")]);
        assert_eq!(two, ["20261110T0300", "20261110T0300", "20261110T0300_1", "20261110T0300_1"]);
        // the n-th of each subvolume by suffix, whatever the suffixes are
        assert_eq!(k(&[("@.20261110T0300_2", "@"), ("@.20261110T0300", "@"), ("@home.20261110T0300", "@home"), ("x", "")]), ["20261110T0300_1", "20261110T0300", "20261110T0300", ""]);
        let e = vec![entry("@", t, true), entry("@home", t, true)];
        let mut l = listed(&e);
        let mut again = l.clone();
        for s in again.iter_mut() {
            s.name = format!("{}_1", s.name);
        }
        l.extend(again);
        let expected = BTreeSet::from(["@".to_string(), "@home".to_string()]);
        let r = runs(&l, &expected);
        assert_eq!(r.len(), 2);
        assert!(r.iter().all(|r| r.snapshots.len() == 2 && r.lacks.is_empty()), "{r:?}");
    }

    /// Retention keeps whole runs: on a day with a partial run (`@` sent, `@home` failed) and a
    /// full one later, the full one stays with both snapshots and the partial one goes, so no
    /// kept point in time mixes runs; a day with only a partial run keeps it.
    #[test]
    fn retention_keeps_complete_runs_whole() {
        let now = now_s();
        let day_start = |back: i64| (bucket_start(1, buckets(now as u64 * 1000).unwrap()[1] - back).unwrap() / 1000) as i64;
        let (d1, d2, d3) = (day_start(1), day_start(2), day_start(3));
        let e = vec![
            // yesterday: a full run (the parents)
            entry("@", d1 + 3 * 3600, true),
            entry("@home", d1 + 3 * 3600, true),
            // two days ago: a partial run at 03:00, a full one at 05:00
            entry("@", d2 + 5 * 3600, true),
            entry("@home", d2 + 5 * 3600, true),
            entry("@", d2 + 3 * 3600, true),
            // three days ago: only a partial run
            entry("@", d3 + 3 * 3600, true),
        ];
        let gfs = Retention { preset: None, hourly: 0, daily: 7, weekly: 0, monthly: 0, yearly: 0, min: "latest".into() };
        let floor = DeletePolicy { allowed: false, keep_last: 0, min_age_days: 0 };
        let expected = BTreeSet::from(["@".to_string(), "@home".to_string()]);
        let plan = retention_plan(&e, &gfs, &floor, &expected, false, now as u64 * 1000, &BTreeSet::new());
        assert_eq!(keep_of(&plan, &e[0].name), (true, RetentionReason::Parent));
        assert_eq!(keep_of(&plan, &e[2].name), (true, RetentionReason::Daily));
        assert_eq!(keep_of(&plan, &e[3].name), (true, RetentionReason::Daily));
        assert_eq!(keep_of(&plan, &e[4].name), (false, RetentionReason::Expired));
        assert_eq!(keep_of(&plan, &e[5].name), (true, RetentionReason::Daily));
        // kept by the counts: until the day past its count (seven days on)
        let until = plan.iter().find(|i| i.name == e[2].name).and_then(|i| i.until_ms).unwrap();
        assert_eq!(until, bucket_start(1, buckets(d2 as u64 * 1000).unwrap()[1] + 7).unwrap());
        assert!(plan.iter().find(|i| i.name == e[0].name).unwrap().until_ms.is_none());
        // nothing expected: every run counts as complete, so the first of the day stays
        let loose = retention_plan(&e, &gfs, &floor, &BTreeSet::new(), false, now as u64 * 1000, &BTreeSet::new());
        assert_eq!(keep_of(&loose, &e[4].name), (true, RetentionReason::Daily));
        assert_eq!(keep_of(&loose, &e[2].name), (false, RetentionReason::Expired));
    }

    /// A btrbk PC that snapshots its subvolumes at different minutes (`@home` every few hours,
    /// `@` once a day) has no complete run: each subvolume keeps its first snapshot of every
    /// period, as before runs counted.
    #[test]
    fn retention_without_complete_runs_keeps_each_subvolume() {
        let now = now_s();
        let day_start = |back: i64| (bucket_start(1, buckets(now as u64 * 1000).unwrap()[1] - back).unwrap() / 1000) as i64;
        let mut e = Vec::new();
        for back in 1..=5 {
            let d = day_start(back);
            e.push(entry("@", d + 2 * 3600 + 120, true));
            for h in [1, 7, 13, 19] {
                e.push(entry("@home", d + h * 3600, true));
            }
        }
        e.sort_by_key(|a| std::cmp::Reverse(a.info.as_ref().unwrap().otime));
        let gfs = Retention { preset: None, hourly: 0, daily: 7, weekly: 0, monthly: 0, yearly: 0, min: "latest".into() };
        let floor = DeletePolicy { allowed: false, keep_last: 0, min_age_days: 0 };
        let expected = BTreeSet::from(["@".to_string(), "@home".to_string()]);
        let plan = retention_plan(&e, &gfs, &floor, &expected, false, now as u64 * 1000, &BTreeSet::new());
        let kept = |g: &str| plan.iter().filter(|i| i.group == g && i.keep).count();
        // one @ a day for the five days, and the first @home of each day (the newest of each
        // subvolume is its parent on top)
        assert_eq!(kept("@"), 5, "{plan:?}");
        assert_eq!(kept("@home"), 6, "{plan:?}");
        let first_home = entry("@home", day_start(3) + 3600, true).name;
        assert_eq!(keep_of(&plan, &first_home), (true, RetentionReason::Daily));
    }

    #[test]
    fn manifests_and_bare_metal() {
        let good = br#"{"format":1,"written_at_ms":1000,"boot":{"loader":"systemd-boot"},
            "btrbk":{"subvolumes":[{"name":"@","mount":"/"},{"name":"@home","mount":"/home"}]}}"#;
        let m = parse_manifest(good).unwrap();
        assert_eq!(m.subvolumes, ["@", "@home"]);
        assert!(m.root && m.loader.as_deref() == Some("systemd-boot"));
        assert_eq!(parse_manifest(b"{\"format\":2}").unwrap_err(), (BareMetalCode::ManifestUnsupported, Some("2".into())));
        assert_eq!(parse_manifest(b"not json").unwrap_err().0, BareMetalCode::ManifestInvalid);
        assert_eq!(parse_manifest(br#"{"format":1,"btrbk":{"subvolumes":[{"name":"../x"}]}}"#).unwrap_err().0, BareMetalCode::ManifestInvalid);
        let groups = BTreeSet::from(["@".to_string(), "@home".to_string()]);
        let b = bare_metal(&groups, Some(("@.20261110T0300".into(), Some(2000), Ok(m.clone()))), None);
        assert!(b.ready && b.missing.is_empty() && b.warnings.is_empty());
        // a subvolume never received, no loader, written long before the snapshot
        let only_root = BTreeSet::from(["@".to_string()]);
        let old = Manifest { loader: None, ..m };
        let b = bare_metal(&only_root, Some(("@.x".into(), Some(1000 + 30 * DAY_MS), Ok(old))), None);
        assert!(!b.ready);
        let codes: Vec<_> = b.missing.iter().map(|g| (g.code, g.subject.clone())).collect();
        assert_eq!(codes, [(BareMetalCode::SubvolumeMissing, Some("@home".into())), (BareMetalCode::LoaderUnknown, None)]);
        assert_eq!(b.warnings[0].code, BareMetalCode::ManifestStale);
        // no manifest at all (the PC side comes later), no snapshots at all
        assert_eq!(bare_metal(&groups, None, None).missing[0].code, BareMetalCode::NoManifest);
        assert_eq!(bare_metal(&BTreeSet::new(), None, None).missing[0].code, BareMetalCode::NoSnapshots);
    }

    /// The boot files the snapshots carry: a failed last copy and a UEFI PC without a copy of
    /// its ESP are notes on a ready restore, not reasons it is not ready.
    #[test]
    fn bare_metal_notes_boot_copies() {
        let groups = BTreeSet::from(["@".to_string()]);
        let text = |copies: &str| {
            format!(
                r#"{{"format":1,"written_at_ms":1000,"boot":{{"loader":"grub","uefi":true,"esp":"/boot/efi"}},
                "btrbk":{{"subvolumes":[{{"name":"@","mount":"/"}}],"boot_copies":[{copies}]}}}}"#
            )
        };
        let read = |copies: &str| parse_manifest(text(copies).as_bytes()).unwrap();
        let codes = |m: Manifest| {
            let b = bare_metal(&groups, Some(("@.x".into(), Some(2000), Ok(m))), None);
            assert!(b.ready);
            b.warnings.iter().map(|w| (w.code, w.subject.clone().unwrap_or_default())).collect::<Vec<_>>()
        };
        let good = r#"{"mount":"/boot/efi","dir":"/.rynas/boot/boot-efi","bytes":1,"files":1}"#;
        assert!(codes(read(good)).is_empty());
        let stale = r#"{"mount":"/boot/efi","dir":"/.rynas/boot/boot-efi","bytes":1,"files":1,"stale":true,"error":"EIO"}"#;
        assert_eq!(codes(read(stale)), [(BareMetalCode::BootCopyStale, "/boot/efi".to_string())]);
        assert_eq!(codes(read("")), [(BareMetalCode::BootCopyMissing, "/boot/efi".to_string())]);
        // a BIOS PC has no ESP to copy
        let bios = parse_manifest(text("").replace(r#""uefi":true"#, r#""uefi":false"#).as_bytes()).unwrap();
        assert!(bios.esp.is_none() && codes(bios).is_empty());
    }

    /// A subvolume nested in another without a mount (`@home/games`) is a group of its own:
    /// expected, needed for bare metal, kept in the layout with its parent.
    #[test]
    fn nested_subvolumes_in_the_manifest() {
        let m = parse_manifest(
            br#"{"format":1,"boot":{"loader":"grub"},"btrbk":{"subvolumes":[
            {"name":"@","path":"@","mount":"/"},{"name":"@home","path":"@home","mount":"/home"},
            {"name":"games","path":"@home/games","nested_in":"@home","inside":"games"},
            {"name":"bad","path":"@home/bad","mount":"/x","nested_in":"@home","inside":"bad"},
            {"name":"abs","path":"@home/abs","nested_in":"@home","inside":"/abs"}]}}"#,
        )
        .unwrap();
        assert_eq!(m.subvolumes, ["@", "@home", "games", "bad", "abs"]);
        // the layout shown keeps only well-formed nested entries
        let names: Vec<&str> = m.layout.iter().map(|l| l.name.as_str()).collect();
        assert_eq!(names, ["@", "@home", "games"]);
        assert_eq!((m.layout[2].nested_in.as_str(), m.layout[2].inside.as_str()), ("@home", "games"));
        let b = bare_metal(&BTreeSet::from(["@".to_string(), "@home".to_string()]), Some(("@.x".into(), None, Ok(m.clone()))), None);
        assert!(b.missing.iter().any(|g| g.code == BareMetalCode::SubvolumeMissing && g.subject.as_deref() == Some("games")));
        let all: BTreeSet<String> = m.subvolumes.iter().cloned().collect();
        assert!(bare_metal(&all, Some(("@.x".into(), None, Ok(m))), None).ready);
        // expected groups of a run: the nested one counts
        let snap = |g: &str| ReceivedSnapshot { name: format!("{g}.20261110T0300"), group: g.into(), created_ms: Some(1), readonly: true, received_uuid: Some("u".into()), ..Default::default() };
        let list = vec![snap("@"), snap("@home")];
        let r = runs(&list, &BTreeSet::from(["@".to_string(), "@home".to_string(), "games".to_string()]));
        assert_eq!(r[0].lacks, ["games"]);
    }

    /// The manifest `rynas-agent manifest` writes on a btrbk PC (golden file produced by the
    /// agent's own test from fixture inputs) is what B1 reads.
    #[test]
    fn manifest_written_by_the_agent() {
        let m = parse_manifest(include_bytes!("../tests/golden/pc-manifest-b2.json")).unwrap();
        assert_eq!(m.subvolumes, ["@", "@home"]);
        assert!(m.root);
        assert_eq!(m.loader.as_deref(), Some("systemd_boot"));
        assert_eq!(m.written_at_ms, Some(1_762_905_600_000));
        assert_eq!(m.disks.len(), 1);
        assert_eq!(m.disks[0].table.as_ref().unwrap().partitions.len(), 2);
        assert_eq!(m.layout[1].mount, "/home");
        assert_eq!(m.boot_copies[0].mount, "/boot");
        let groups = BTreeSet::from(["@".to_string(), "@home".to_string()]);
        let b = bare_metal(&groups, Some(("@.20261112T0300".into(), Some(1_762_905_700_000), Ok(m))), None);
        assert!(b.ready, "{:?}", b.missing);
        assert_eq!(b.disks[0].serial, "S123456789");
        assert_eq!(b.layout[0].path, "@");
        // display parts that do not parse are dropped, the manifest stays usable
        let odd = br#"{"format":1,"boot":{"loader":"grub"},"disks":[{"name":5}],
            "btrbk":{"subvolumes":[{"name":"@","mount":"/"}],"boot_copies":"x"}}"#;
        let m = parse_manifest(odd).unwrap();
        assert!(m.disks.is_empty() && m.boot_copies.is_empty() && m.root);
        assert_eq!(m.pc_size, None);
        // the PC's size: the filesystems of the backed-up subvolumes (by fs_uuid, else by
        // where they are mounted), never the others
        let sized = br#"{"format":1,"written_at_ms":7,
            "filesystems":[
              {"uuid":"a","fstype":"btrfs","used_bytes":500,"size_bytes":1000,"mounts":[{"path":"/"}]},
              {"uuid":"b","fstype":"vfat","used_bytes":9,"size_bytes":90,"mounts":[{"path":"/boot"}]},
              {"uuid":"c","fstype":"btrfs","used_bytes":40,"size_bytes":400,"mounts":[{"path":"/data"}]}],
            "btrbk":{"subvolumes":[{"name":"@","mount":"/","fs_uuid":"a"},{"name":"@home","mount":"/home","fs_uuid":"a"}]}}"#;
        assert_eq!(parse_manifest(sized).unwrap().pc_size, Some(PcSourceSize { used_bytes: 500, size_bytes: 1000, at_ms: Some(7) }));
        let old = String::from_utf8_lossy(sized).replace(r#","fs_uuid":"a""#, "").replace(r#""mount":"/home""#, r#""mount":"/data""#);
        assert_eq!(parse_manifest(old.as_bytes()).unwrap().pc_size, Some(PcSourceSize { used_bytes: 540, size_bytes: 1400, at_ms: Some(7) }));
    }

    #[test]
    fn measure_speeds_are_learned_and_averaged() {
        let mut r = MeasureRates::default();
        // the reference NAS: pc-work's first measure, about 47 minutes
        assert_eq!((r.walk_ms(3_983_114_240) + 18 * r.pair()) / 60_000, 47);
        // too short to say anything
        r.learn((1 << 30, 4_000), (3, 4_000));
        assert_eq!(r, MeasureRates::default());
        // a first figure is taken as is, the next ones averaged with it
        r.learn((4_000_000_000, 2_000_000), (4, 40_000));
        assert_eq!((r.walk_tree_bps, r.pair_ms), (2_000_000, 10_000));
        r.learn((4_000_000_000, 1_000_000), (2, 40_000));
        assert_eq!((r.walk_tree_bps, r.pair_ms), (3_000_000, 15_000));
        assert_eq!(human_secs(2792), "47 min");
        assert_eq!(human_secs(3725), "1 h 2 min");
    }

    #[test]
    fn health_issues() {
        let now = now_s();
        let e = vec![entry("home", now - 4000, true), entry("root", now - 3 * 86_400, true), entry("home", now - 2 * 3600, false)];
        let l = listed(&e);
        let expected = BTreeSet::from(["home".to_string(), "root".to_string()]);
        let h = |receiving, alert_hours, space, recent_bytes, was_low| HealthFacts {
            list: &l,
            expected: &expected,
            alert_hours,
            receiving,
            space,
            full_set_bytes: Some(100 << 30),
            recent_bytes,
            was_low,
            now_ms: now as u64 * 1000,
        };
        let g = |receiving, alert_hours, space, recent_bytes| h(receiving, alert_hours, space, recent_bytes, false);
        // the open error steps back to the warning only with a margin: 31 GiB free is over the
        // threshold (10 GiB + 2 % of 1 TiB) but within the margin
        let code_of = |was_low| issues(&h(true, 24, Some((31 << 30, 1 << 40)), Some(10 << 30), was_low)).into_iter().find(|i| matches!(i.code, PcIssueCode::LowSpace | PcIssueCode::SpaceTight)).map(|i| i.code);
        assert_eq!(code_of(false), Some(PcIssueCode::SpaceTight));
        assert_eq!(code_of(true), Some(PcIssueCode::LowSpace));
        let f = |receiving, alert_hours, space| g(receiving, alert_hours, space, None);
        let codes = |v: Vec<PcIssue>| v.into_iter().map(|i| (i.code, i.subject)).collect::<Vec<_>>();
        let i = codes(issues(&f(false, 24, Some((50 << 30, 1 << 40)))));
        assert_eq!(i[0], (PcIssueCode::SubvolumeLate, Some("root".into())));
        assert_eq!(i[1].0, PcIssueCode::ReceiveFailed);
        // less than a full set but room for the next incremental one: a warning
        assert_eq!(i[2].0, PcIssueCode::SpaceTight);
        // less than the recent backups plus the reserve (2 % of 1 TiB): the next one would be
        // refused, an error
        let low = issues(&g(true, 24, Some((25 << 30, 1 << 40)), Some(10 << 30)));
        let low = low.iter().find(|i| i.code == PcIssueCode::LowSpace).unwrap();
        assert_eq!(low.needed_bytes, Some((10 << 30) + (1u64 << 40) / 50));
        assert!(!issues(&g(true, 24, Some((25 << 30, 1 << 40)), Some(1 << 30))).iter().any(|i| i.code == PcIssueCode::LowSpace));
        // receiving for two hours: neither failed nor stuck yet; plenty of space
        let i = codes(issues(&f(true, 24, Some((500 << 30, 1 << 40)))));
        assert_eq!(i, [(PcIssueCode::SubvolumeLate, Some("root".into()))]);
        // the whole PC late: one issue, not one per subvolume; alerts off: none
        let i = codes(issues(&f(true, 1, None)));
        assert_eq!(i, [(PcIssueCode::Late, None)]);
        assert!(issues(&f(true, 0, None)).is_empty());
    }

    /// The retention timer sleeps until an alert changes by time alone: nothing before that
    /// time, the alert from then.
    #[test]
    fn the_timer_knows_when_alerts_change_by_time() {
        let now = now_s();
        let e = vec![entry("home", now - 4000, true), entry("root", now - 3 * 86_400, true), entry("home", now - 2 * 3600, false)];
        let l = listed(&e);
        let expected = BTreeSet::from(["home".to_string(), "root".to_string()]);
        let facts = |now_ms, receiving| HealthFacts {
            list: &l,
            expected: &expected,
            alert_hours: 96,
            receiving,
            space: None,
            full_set_bytes: None,
            recent_bytes: None,
            was_low: false,
            now_ms,
        };
        let t0 = now as u64 * 1000;
        let f = facts(t0, false);
        // the newest of root and of home (the newest of all), ascending, once each
        let anchors = alert_anchors(&f);
        assert_eq!(anchors.len(), 2);
        // the interrupted receive counts as failed long ago: nothing ahead from it
        let at = receive_alert_at(&f);
        assert!(at.is_some_and(|a| a < t0));
        let next = next_alert_ms(&anchors, anchors[1], at, 96, t0).unwrap();
        let codes = |ms| issues(&facts(ms, false)).into_iter().map(|i| i.code).collect::<Vec<_>>();
        assert!(!codes(next - 1).contains(&PcIssueCode::SubvolumeLate));
        assert!(codes(next).contains(&PcIssueCode::SubvolumeLate));
        // a receive running: stuck a day after it began
        let running = receive_alert_at(&facts(t0, true)).unwrap();
        assert_eq!(running, (now - 2 * 3600) as u64 * 1000 + STUCK_AFTER_MS + 1);
        // alerts off: only the receive counts
        assert_eq!(next_alert_ms(&anchors, anchors[1], at, 0, t0), None);
        assert_eq!(next_alert_ms(&anchors, anchors[1], Some(t0 + 5), 0, t0), Some(t0 + 5));
    }

    /// ... and until the retention lets one more snapshot go.
    #[test]
    fn the_timer_knows_when_the_next_snapshot_may_go() {
        let now = now_s();
        let day = 86_400;
        let e: Vec<Entry> = (1..=10).map(|d| entry("home", now - d * day, true)).collect();
        let gfs = Retention { preset: None, hourly: 0, daily: 7, weekly: 0, monthly: 0, yearly: 0, min: "latest".into() };
        let floor = DeletePolicy { allowed: true, keep_last: 1, min_age_days: 0 };
        let t0 = now as u64 * 1000;
        let plan_at = |ms: u64, floor: &DeletePolicy| retention_plan(&e, &gfs, floor, &BTreeSet::new(), false, ms, &BTreeSet::new());
        let gone = |p: &[RetentionItem]| p.iter().filter(|i| !i.keep).count();
        let plan = plan_at(t0, &floor);
        let due = retention_due_of(&plan, &e, &floor, t0).expect("a daily snapshot goes within a day");
        // the next day's start (a day of 25 hours when the clocks go back)
        assert!(due > t0 && due <= t0 + 2 * day as u64 * 1000, "{due}");
        assert_eq!(gone(&plan_at(due - 1, &floor)), gone(&plan));
        assert_eq!(gone(&plan_at(due, &floor)), gone(&plan) + 1);
        // a floor of 30 days keeps everything until the oldest is 30 days old
        let old = DeletePolicy { min_age_days: 30, ..floor };
        let plan = plan_at(t0, &old);
        assert!(plan.iter().all(|i| i.keep));
        assert_eq!(retention_due_of(&plan, &e, &old, t0), Some((now - 10 * day) as u64 * 1000 + 30 * 86_400_000));
    }

    /// The next pass, from the records and the last views only.
    #[test]
    fn the_next_pass_comes_when_something_is_due() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("r")).unwrap();
        let config = Arc::new(
            rynas_config::Config::open(rynas_config::ConfigOptions::new(dir.path().join("s"), dir.path().join("r")), Arc::new(rynas_config::MemorySystem::new("nas")), Vec::new()).unwrap(),
        );
        let tasks = rynas_tasks::TaskManager::new(dir.path().join("t"), "nas", rynas_tasks::TaskConfig::default()).unwrap();
        let svc = PcBackup::new(
            Arc::new(crate::ops::Ops::new(config, tasks)),
            Arc::new(MemoryReceive::new()),
            Arc::new(rynas_notify::MemoryNotifier::default()),
            dir.path().join("s"),
            AdminPolicy::default(),
            "nas".into(),
        );
        let t0 = 1_800_000_000_000;
        assert_eq!(svc.next_pass_ms(t0), None, "no folder: nothing ever");
        let path = "/volume1/pc/laptop".to_string();
        svc.edit(|r| {
            r.targets.insert("laptop".into(), Stored { path: path.clone(), created_at_ms: t0 - HOUR_MS, alert_hours: 24, agent: true, ..Default::default() });
        })
        .unwrap();
        assert_eq!(svc.next_pass_ms(t0), Some(t0), "never looked at: at once");
        let view = PcTarget { path: path.clone(), created_at_ms: t0 - HOUR_MS, last_received_ms: Some(t0), state: ReceiveState::Ok, alert_hours: 24, ..Default::default() };
        svc.last_views.lock().unwrap().insert("laptop".into(), view);
        svc.due.lock().unwrap().insert("laptop".into(), Due { anchors: vec![t0], ..Default::default() });
        // nothing tells whether the PC is on: the notice once nothing arrived for the alert time
        let notice = t0 + 24 * HOUR_MS + 1;
        assert_eq!(svc.next_pass_ms(t0 + HOUR_MS), Some(notice));
        assert_eq!(svc.next_pass_ms(notice), Some(notice), "due now: the notice opens");
        // a shorter alert time counts at once, without a new look at the folder
        svc.edit(|r| r.targets.get_mut("laptop").unwrap().alert_hours = 2).unwrap();
        assert_eq!(svc.next_pass_ms(t0 + HOUR_MS), Some(t0 + 2 * HOUR_MS + 1));
        // the NAS's retention: a pass makes its plan, then its time counts too; other
        // settings ask for a new plan
        svc.edit(|r| r.targets.get_mut("laptop").unwrap().retention.owner = RetentionOwner::Nas).unwrap();
        assert_eq!(svc.next_pass_ms(t0 + HOUR_MS), Some(t0 + HOUR_MS), "no plan yet");
        let t = svc.stored("laptop").unwrap();
        {
            let mut due = svc.due.lock().unwrap();
            let d = due.get_mut("laptop").unwrap();
            d.retention = Some(t0 + 90 * 60_000);
            d.retention_for = Some((t.retention.clone(), t.delete));
        }
        assert_eq!(svc.next_pass_ms(t0 + HOUR_MS), Some(t0 + 90 * 60_000));
        svc.edit(|r| r.targets.get_mut("laptop").unwrap().retention.gfs.daily = 3).unwrap();
        assert_eq!(svc.next_pass_ms(t0 + HOUR_MS), Some(t0 + HOUR_MS), "new settings");
        // waiting for sleeping disks: the plan of these settings stands for that wait
        svc.prune_deferred.lock().unwrap().insert("laptop".into(), t0);
        assert_eq!(svc.next_pass_ms(t0 + HOUR_MS), Some(t0 + 2 * HOUR_MS + 1));
        // a pass asked for: at once
        svc.pass_wanted.store(true, std::sync::atomic::Ordering::Relaxed);
        assert_eq!(svc.next_pass_ms(t0 + HOUR_MS), Some(t0 + HOUR_MS));
    }

    #[test]
    fn freshness_follows_the_pc_being_on() {
        let t = |state, last: Option<u64>| PcTarget { state, last_received_ms: last, alert_hours: 72, ..Default::default() };
        let now = 100 * HOUR_MS;
        // rynas-agent: late (it was on when due) notifies after the alert time, off never does
        assert_eq!(freshness_alert(&t(ReceiveState::Late, Some(now - 80 * HOUR_MS)), Some(true), false, now), (true, false));
        assert_eq!(freshness_alert(&t(ReceiveState::Late, Some(now - 10 * HOUR_MS)), Some(true), false, now), (false, false));
        assert_eq!(freshness_alert(&t(ReceiveState::Ok, Some(now - 80 * HOUR_MS)), Some(false), false, now), (false, false));
        // already open: it stays while nothing arrives (the PC went off, or its folder is
        // gone), and closes with a snapshot
        for state in [ReceiveState::Late, ReceiveState::Ok, ReceiveState::Missing] {
            let missed = Some(state == ReceiveState::Late);
            assert_eq!(freshness_alert(&t(state, Some(now - 80 * HOUR_MS)), missed, true, now), (true, false), "{state:?}");
            assert_eq!(freshness_alert(&t(state, Some(now - 10 * HOUR_MS)), missed, true, now), (false, false), "{state:?}");
        }
        // btrbk: nothing tells, a notice after the alert time
        assert_eq!(freshness_alert(&t(ReceiveState::Ok, Some(now - 80 * HOUR_MS)), None, false, now), (false, true));
        assert_eq!(freshness_alert(&t(ReceiveState::Ok, Some(now - 10 * HOUR_MS)), None, false, now), (false, false));
        // nothing ever received (a PC set up wrong): the same notice, counted from the folder's
        // creation; a PC with a live agent that is merely off still never notifies
        let empty = |made: u64| PcTarget { created_at_ms: made, ..t(ReceiveState::Waiting, None) };
        assert_eq!(freshness_alert(&empty(now - 80 * HOUR_MS), None, false, now), (false, true));
        assert_eq!(freshness_alert(&empty(now - 10 * HOUR_MS), None, false, now), (false, false));
        assert_eq!(freshness_alert(&empty(now - 80 * HOUR_MS), Some(false), false, now), (false, false));
        // the folder gone (its volume locked): the same rules, from the last receive its record
        // keeps; nothing opens when that is not known
        let gone = |h: u64| t(ReceiveState::Missing, Some(now - h * HOUR_MS));
        assert_eq!(freshness_alert(&gone(80), Some(true), false, now), (true, false));
        assert_eq!(freshness_alert(&gone(10), Some(true), false, now), (false, false));
        assert_eq!(freshness_alert(&gone(80), Some(false), false, now), (false, false));
        assert_eq!(freshness_alert(&gone(80), None, false, now), (false, true));
        let unknown = PcTarget { created_at_ms: now - 80 * HOUR_MS, ..t(ReceiveState::Missing, None) };
        for missed in [Some(true), None] {
            assert_eq!(freshness_alert(&unknown, missed, false, now), (false, false));
        }
        // alerts off
        let off = PcTarget { alert_hours: 0, ..t(ReceiveState::Late, Some(0)) };
        assert_eq!(freshness_alert(&off, Some(true), true, now), (false, false));
    }

    #[test]
    fn destinations() {
        assert!(valid_dest("/volume1/Marco Docs/restore").is_ok());
        for bad in ["volume1/x", "/volume1", "/etc/x", "/volume1/../etc", "/volume1/x/", "/var/lib/rynas/x"] {
            assert!(valid_dest(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn agent_names_and_the_receive_sandbox() {
        let now = 1_794_500_000_000;
        let ts = |h: i64| rynas_btrfs::name::long_timestamp((now / 1000) as i64 - h * 3600);
        let (a, b) = (format!("@home.{}", ts(2)), format!("@home.{}", ts(1)));
        assert!(check_agent_names(&a, None, now).is_ok());
        assert!(check_agent_names(&b, Some(&a), now).is_ok());
        assert!(check_agent_names(&format!("{b}_3"), Some(&a), now).is_ok());
        // a parent btrbk sent with `long-iso` before the switch to the agent
        assert!(check_agent_names(&b, Some("@home.20261101T030512+0100"), now).is_ok());
        for (s, p) in [
            ("@home.20261101T030512+0100".to_string(), None),
            ("@home".to_string(), None),
            ("@home.29991231T0000".to_string(), None),
            (format!("../@home.{}", ts(1)), None),
            (format!("@home.{}+0100", ts(1)), None),
            (b.clone(), Some(format!("@.{}", ts(2)))),
            (b.clone(), Some(b.clone())),
            (b.clone(), Some("junk".to_string())),
        ] {
            assert!(check_agent_names(&s, p.as_deref(), now).is_err(), "{s} {p:?}");
        }
        let p = receive_unit_properties("/volume1/backup/pc", &["/volume1/backup/other".into()]);
        for want in [
            "ProtectSystem=strict",
            "ReadWritePaths=/volume1/backup/pc",
            "InaccessiblePaths=-/volume1/backup/other",
            "PrivateNetwork=yes",
            "NoNewPrivileges=yes",
            "DevicePolicy=closed",
            "DeviceAllow=char-* m",
            "DeviceAllow=block-* m",
            "RestrictNamespaces=yes",
            "ProtectKernelLogs=yes",
            "ProtectClock=yes",
            "ProtectHostname=yes",
        ] {
            assert!(p.iter().any(|x| x == want), "{want}");
        }
        assert!(p.iter().any(|x| x.starts_with("TasksMax=")) && p.iter().any(|x| x.starts_with("CPUQuota=")));
        let caps = p.iter().find(|x| x.starts_with("CapabilityBoundingSet=")).unwrap();
        assert!(caps.contains("CAP_SYS_CHROOT") && caps.contains("CAP_MKNOD") && !caps.contains("CAP_NET") && !caps.contains("CAP_SYS_PTRACE"));
        // set-id files and device nodes must still be received
        for never in ["PrivateTmp", "PrivateDevices", "RestrictSUIDSGID"] {
            assert!(!p.iter().any(|x| x.starts_with(never)), "{never}");
        }
    }

    #[test]
    fn a_staging_folder_must_hold_exactly_the_announced_snapshot() {
        use rynas_btrfs::ioctl::SubvolInfo;
        let (u, pu, n) = ("u-stream", "u-parent-on-nas", "@.20261112T0300");
        let good = |name: &str| Entry {
            name: name.into(),
            info: Some(SubvolInfo { readonly: true, received_uuid: Some(u.into()), parent_uuid: Some(pu.into()), ..Default::default() }),
        };
        assert!(check_staged(&[good(n)], n, Some(u), Some(pu)).is_ok());
        assert!(check_staged(&[good(n)], n, Some(u), None).is_ok());
        // nothing, two entries, another name, a file, writable, another received or parent UUID
        assert!(check_staged(&[], n, Some(u), None).is_err());
        assert!(check_staged(&[good(n), Entry { name: "big-file".into(), info: None }], n, Some(u), None).is_err());
        assert!(check_staged(&[good("other.20261112T0300")], n, Some(u), None).is_err());
        assert!(check_staged(&[Entry { name: n.into(), info: None }], n, Some(u), None).is_err());
        let mut w = good(n);
        w.info.as_mut().unwrap().readonly = false;
        assert!(check_staged(&[w], n, Some(u), None).is_err());
        assert!(check_staged(&[good(n)], n, Some("u-other"), None).is_err());
        assert!(check_staged(&[good(n)], n, None, None).is_err());
        assert!(check_staged(&[good(n)], n, Some(u), Some("u-another-pcs")).is_err());
    }

    #[test]
    fn receive_slots_and_limits() {
        use std::io::Read;
        let n = std::sync::atomic::AtomicUsize::new(0);
        let slots: Vec<_> = (0..MAX_RECEIVES).map(|_| ReceiveSlot::take(&n).unwrap()).collect();
        assert!(ReceiveSlot::take(&n).is_none());
        drop(slots);
        assert!(ReceiveSlot::take(&n).is_some());
        // the free space read again as the stream goes: another receive filled the volume
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let c2 = calls.clone();
        let data = vec![0u8; (RECEIVE_SPACE_EVERY as usize) * 2 + 10];
        let mut r = Capped {
            inner: &data[..],
            left: None,
            space_ok: Box::new(move || if c2.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 { Ok(()) } else { Err("full".into()) }),
            since_check: 0,
            total: 0,
            started: std::time::Instant::now(),
        };
        let e = std::io::copy(&mut r, &mut std::io::sink()).unwrap_err();
        assert!(e.to_string().contains("full"));
        // the room at the start
        let mut r = Capped { inner: &data[..], left: Some(100), space_ok: Box::new(|| Ok(())), since_check: 0, total: 0, started: std::time::Instant::now() };
        assert!(std::io::copy(&mut r, &mut std::io::sink()).is_err());
        // too slow on average once the grace is over
        let mut r = Capped {
            inner: &data[..10],
            left: None,
            space_ok: Box::new(|| Ok(())),
            since_check: 0,
            total: 0,
            started: std::time::Instant::now() - RECEIVE_RATE_GRACE - Duration::from_secs(60),
        };
        let mut b = [0u8; 4];
        assert!(r.read(&mut b).unwrap_err().to_string().contains("slower"));
    }

    #[test]
    fn manifest_display_strings_are_bounded() {
        let long = "x".repeat(1000);
        let m = serde_json::json!({
            "format": 1,
            "boot": {"loader": "grub"},
            "disks": [{"name": "nvme0n1", "model": long, "serial": "a\u{1b}[31mb", "size_bytes": 1}],
            "btrbk": {
                "subvolumes": [
                    {"name": "@", "path": "@", "mount": "/"},
                    {"name": ".bad", "path": "x", "mount": "/x"},
                    {"name": "ok", "path": "p", "mount": "relative"},
                    {"name": "ctl", "path": "a\nb", "mount": "/c"}
                ],
                "boot_copies": [{"mount": "/boot", "dir": "/.rynas/boot/boot", "bytes": 1, "files": 1, "skipped": vec![long.clone(); 50], "stale": true, "error": long}]
            }
        });
        let r = parse_manifest(&serde_json::to_vec(&m).unwrap()).unwrap();
        assert_eq!(r.disks[0].model.chars().count(), SHOWN_MAX);
        assert_eq!(r.disks[0].serial, "a[31mb");
        assert_eq!(r.layout.iter().map(|l| l.name.as_str()).collect::<Vec<_>>(), ["@"]);
        let c = &r.boot_copies[0];
        assert!(c.stale && c.skipped.len() == 32 && c.skipped[0].len() == SHOWN_MAX);
        assert_eq!(c.error.as_ref().unwrap().len(), SHOWN_MAX);
    }


    #[test]
    fn restore_sends_one_per_pc_and_a_read_only_unit() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("r")).unwrap();
        let config = Arc::new(
            rynas_config::Config::open(rynas_config::ConfigOptions::new(dir.path().join("s"), dir.path().join("r")), Arc::new(rynas_config::MemorySystem::new("nas")), Vec::new()).unwrap(),
        );
        let tasks = rynas_tasks::TaskManager::new(dir.path().join("t"), "nas", rynas_tasks::TaskConfig::default()).unwrap();
        let svc = PcBackup::new(
            Arc::new(crate::ops::Ops::new(config, tasks)),
            Arc::new(MemoryReceive::new()),
            Arc::new(rynas_notify::MemoryNotifier::default()),
            dir.path().join("s"),
            AdminPolicy::default(),
            "nas".into(),
        );
        let a = SendSlot::take(&svc, "a").unwrap();
        assert_eq!(SendSlot::take(&svc, "a").err().unwrap().1, error_codes::BUSY);
        let b = SendSlot::take(&svc, "b").unwrap();
        assert!(SendSlot::take(&svc, "c").is_err(), "at most {MAX_SENDS} on the NAS");
        drop(a);
        let _a = SendSlot::take(&svc, "a").unwrap();
        drop(b);
        assert!(svc.sending.lock().unwrap().len() == 1);
        // the send's unit only reads: nothing writable, the other folders hidden
        let p = send_unit_properties(&["/volume1/backup/other".into()]);
        assert!(p.contains(&"ProtectSystem=strict".to_string()));
        assert!(!p.iter().any(|x| x.starts_with("ReadWritePaths")));
        assert!(p.contains(&"CapabilityBoundingSet=CAP_SYS_ADMIN CAP_DAC_READ_SEARCH".to_string()));
        assert!(p.contains(&"InaccessiblePaths=-/volume1/backup/other".to_string()));
        assert!(p.contains(&"DevicePolicy=closed".to_string()));
    }

    #[test]
    fn partition_table_dumps_are_told_by_their_content() {
        assert!(looks_like_sfdisk_dump("label: gpt\nlabel-id: X\n\n/dev/sda1 : start=2048, size=10, type=C12A7328-F81F-11D2-BA4B-00A0C93EC93B\n"));
        assert!(!looks_like_sfdisk_dump("label: gpt\n"));
        assert!(!looks_like_sfdisk_dump("loader.conf\ntimeout 3\n"));
    }
}
