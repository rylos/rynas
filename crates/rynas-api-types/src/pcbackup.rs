//! PC backup, receive side (D-PCBACKUP phase 2): folders on the NAS where Linux PCs push their
//! btrbk snapshots over SSH (`target ssh://nas/<path>` in the PC's `btrbk.conf`).
//!
//! Every PC (a "device") gets a btrfs subvolume folder and one line in the `authorized_keys`
//! of the dedicated account [`ACCOUNT`]: its own public key, restricted to rynas' filter with
//! that folder only. See `docs/research/pc-backup.md` §10.

use serde::{Deserialize, Serialize};

use crate::snapshots::Retention;

/// The system account PCs log in as. One account, one key per device.
pub const ACCOUNT: &str = "rynas-pcbackup";

/// Where the filter is installed (the forced command of every key).
pub const FILTER: &str = "/usr/libexec/rynas/rynas-btrbk-filter";

/// A device name: `[a-z0-9][a-z0-9-]{0,31}` (also the last folder of the default path).
pub fn valid_device(d: &str) -> bool {
    let b = d.as_bytes();
    !b.is_empty()
        && b.len() <= 32
        && (b[0].is_ascii_lowercase() || b[0].is_ascii_digit())
        && b
            .iter()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'-')
}

/// A btrbk snapshot name prefix (the subvolume's name in btrbk, `@home`, `rootfs`): 1–64 of
/// `[A-Za-z0-9_@.-]`, not starting with `.` or `-`. Shared by the agent (names it gives)
/// and the NAS (names it accepts).
pub fn valid_snapshot_prefix(p: &str) -> bool {
    !p.is_empty()
        && p.len() <= 64
        && p
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b'@'))
        && !p.starts_with(['.', '-'])
}

/// `<prefix>.<timestamp>[_N]` in one of btrbk's `timestamp_format`s, split into prefix and
/// timestamp: `short` `YYYYMMDD`, `long` `YYYYMMDDTHHMM` (what `rynas-agent` writes) or
/// `long-iso` `YYYYMMDDTHHMMSS±hhmm`. Snapshots a btrbk setup made with any of them can be
/// parents of the agent's sends. Only the shape and the field ranges are checked here; the
/// NAS also parses the date ([`valid_snapshot_prefix`] for the prefix).
pub fn split_long_snapshot(name: &str) -> Option<(&str, &str)> {
    let (prefix, ts) = name.rsplit_once('.')?;
    if !valid_snapshot_prefix(prefix) || name.len() > 96 {
        return None;
    }
    let (stamp, suffix) = match ts.split_once('_') {
        Some((s, n)) => (s, Some(n)),
        None => (ts, None),
    };
    if let Some(n) = suffix
        && (n.is_empty() || n.len() > 6 || !n.bytes().all(|b| b.is_ascii_digit()))
    {
        return None;
    }
    // long-iso: seconds, then a `+hhmm`/`-hhmm` offset
    let (base, offset) = match stamp.find(['+', '-']) {
        Some(at) => (&stamp[..at], Some(&stamp[at + 1..])),
        None => (stamp, None),
    };
    let digits = |s: &str| s.bytes().all(|c| c.is_ascii_digit());
    let num = |r: std::ops::Range<usize>| base[r].parse::<u32>().unwrap_or(99);
    let b = base.as_bytes();
    let time_ok = match (b.len(), offset) {
        (8, None) => digits(base),
        (13, None) => b[8] == b'T' && digits(&base[..8]) && digits(&base[9..]),
        (15, Some(o)) => {
            b[8] == b'T'
                && digits(&base[..8])
                && digits(&base[9..])
                && num(13..15) < 60
                && o.len() == 4
                && digits(o)
                && o[..2].parse::<u32>().unwrap_or(99) <= 14
                && o[2..].parse::<u32>().unwrap_or(99) < 60
        }
        _ => false,
    };
    let ok = time_ok
        && (1..=12).contains(&num(4..6))
        && (1..=31).contains(&num(6..8))
        && num(0..4) >= 1970
        && (b.len() == 8 || (num(9..11) < 24 && num(11..13) < 60));
    ok.then_some((prefix, ts))
}

/// True for a name in btrbk's `long` format, the one the agent gives its own snapshots.
pub fn is_long_snapshot(name: &str) -> bool {
    split_long_snapshot(name).is_some_and(|(_, ts)| {
        let stamp = ts.split_once('_').map_or(ts, |x| x.0);
        stamp.len() == 13
    })
}

/// btrbk's `long` timestamp `YYYYMMDDTHHMM` from civil fields (local time of the PC).
pub fn long_timestamp(year: i32, month: u32, day: u32, hour: u32, minute: u32) -> String {
    format!("{year:04}{month:02}{day:02}T{hour:02}{minute:02}")
}

/// btrbk's SSH target URL `ssh://host[:port]/path`; a bare IPv6 address gets its brackets
/// (`ssh://[fd00::2]:2222/…`), so the port cannot be read as part of the address.
pub fn ssh_target_url(host: &str, port: Option<u16>, path: &str) -> String {
    let host = if host.contains(':') && !host.starts_with('[') { format!("[{host}]") } else { host.to_string() };
    match port {
        Some(p) if p != 22 => format!("ssh://{host}:{p}{path}"),
        _ => format!("ssh://{host}{path}"),
    }
}

/// Freshness of a device.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ReceiveState {
    /// The last backup arrived, and none was missed while the PC was on. A PC that is off
    /// stays here: the console says how long nothing arrived.
    #[default]
    Ok,
    /// Fed by rynas-agent: a backup was due while the PC was on (the agent asked the NAS for
    /// its plan) and nothing arrived. btrbk folders are never late: the NAS cannot tell a PC
    /// that is off from one whose backups stopped.
    Late,
    /// Nothing received yet.
    Waiting,
    /// The folder is gone or is not a btrfs subvolume folder any more.
    Missing,
}

/// The NAS-side safety rules the filter applies to deletions asked by the PC.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeletePolicy {
    /// btrbk on the PC may delete old snapshots here (`target_preserve`). Off: the PC can
    /// only add, the NAS keeps everything.
    pub allowed: bool,
    /// Never delete the newest N complete snapshots of each subvolume (0: no floor).
    pub keep_last: u32,
    /// Never delete a snapshot younger than N days (0: no minimum).
    pub min_age_days: u32,
}

impl Default for DeletePolicy {
    fn default() -> Self {
        Self {
            allowed: true,
            keep_last: 1,
            min_age_days: 0,
        }
    }
}

/// The space of a device folder (task `pcbackup.usage`): whole data extents by their on-disk
/// size, measured per snapshot and kept (`rynas_btrfs::pcspace`). Records from before
/// 2026-11-26 hold `btrfs filesystem du -s` columns (Total, Exclusive, Set shared).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ReceiveUsage {
    /// The snapshots' sizes added up (shared data once per snapshot): the data they hold.
    pub total_bytes: u64,
    /// Data each snapshot alone references, added up.
    pub exclusive_bytes: u64,
    /// Data several snapshots share, counted once.
    pub shared_bytes: u64,
    pub read_at_ms: u64,
}

impl ReceiveUsage {
    /// What the snapshots take on the disk: what each holds alone plus what they share,
    /// counted once. `total_bytes` counts shared data once per snapshot, so it is the data
    /// the backups hold, not the space they take.
    pub fn on_disk_bytes(&self) -> u64 {
        self.exclusive_bytes.saturating_add(self.shared_bytes)
    }
}

/// One subvolume of the PC (snapshots grouped by the name before the timestamp).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ReceivedGroup {
    /// btrbk's snapshot name (`home`, `rootfs`, `@`).
    pub name: String,
    pub snapshots: u32,
    /// The time written in the newest name.
    pub newest_ms: Option<u64>,
}

/// One received subvolume.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ReceivedSnapshot {
    pub name: String,
    pub group: String,
    /// The time in the name (the PC's clock).
    pub created_ms: Option<u64>,
    /// When the NAS created the subvolume (the receive started).
    pub received_at_ms: Option<u64>,
    pub readonly: bool,
    /// The PC's subvolume UUID: what keeps incremental chains working.
    pub received_uuid: Option<String>,
    /// Interrupted receive: writable and without received UUID. btrbk deletes it before it
    /// sends that snapshot again; the filter always lets it.
    pub incomplete: bool,
    /// The NAS-side rules would refuse a deletion of this snapshot now.
    pub protected: bool,
    /// Not a subvolume (a plain folder with a snapshot name).
    pub not_subvolume: bool,
    /// The newest complete snapshot of its subvolume (by the NAS-side creation time): the
    /// parent of the PC's next incremental send. The NAS never deletes it.
    #[serde(default)]
    pub parent: bool,
    /// Its size, when known (quota groups, or measured on demand).
    #[serde(default)]
    pub size: Option<SnapshotSize>,
    /// What the PC's `rynas-agent` sent for it: the bytes of the compressed stream the NAS
    /// read (what the backup added, as data on the wire). Kept from 0.9.13 on; unknown for
    /// snapshots received before and for btrbk over SSH.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sent_bytes: Option<u64>,
}

/// The size of the PC itself at its last backup, as the PC reported it in the layout
/// manifest (`rynas-agent` writes it, also next to btrbk): used and total bytes of the
/// filesystems that hold the backed-up subvolumes. Logical bytes of the whole filesystems
/// (what is not backed up, such as the PC's own snapshots, counts too): a free figure, not
/// what the backups take on the NAS.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct PcSourceSize {
    pub used_bytes: u64,
    pub size_bytes: u64,
    /// When the manifest was written (the PC's clock).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at_ms: Option<u64>,
}

/// What Measure would do now and about how long it takes (`PcTargetDetail::measure_plan`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct PcMeasurePlan {
    /// Pairs of neighbouring snapshots to compare.
    pub pairs: u32,
    /// Full tree searches: one per subvolume never measured (of its newest snapshot).
    pub walks: u32,
    /// Metadata those searches read: the size of the snapshots' trees.
    pub walk_tree_bytes: u64,
    /// About how long it takes, in seconds.
    pub estimate_s: u64,
    /// The speed comes from earlier measures on this NAS (otherwise from a reference NAS:
    /// a J4125 with disks).
    pub measured_here: bool,
}

/// The size of one received snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct SnapshotSize {
    /// Data the snapshot references, on disk (compressed data counts what it takes).
    pub referenced_bytes: u64,
    /// Data only this snapshot holds: about what deleting it alone frees.
    pub exclusive_bytes: u64,
    /// When it was read (measured sizes stay until measured again; quota sizes are live).
    pub read_at_ms: u64,
    /// From the volume's quota groups (live) rather than measured.
    #[serde(default)]
    pub from_quota: bool,
}

/// Who deletes old snapshots of a PC.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum RetentionOwner {
    /// btrbk on the PC (`target_preserve`), under the NAS rules of [`DeletePolicy`].
    #[default]
    Pc,
    /// The NAS, by [`PcRetention::gfs`]: the PC's key can only add snapshots (and remove its
    /// own interrupted receives).
    Nas,
}

/// Retention of the received snapshots.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct PcRetention {
    #[serde(default)]
    pub owner: RetentionOwner,
    /// With `owner: nas`: what the NAS keeps, per subvolume, by the time in the snapshot
    /// names (the same counts as snapshot jobs). The newest complete snapshot of each
    /// subvolume and the floor of [`DeletePolicy`] always stay.
    #[serde(default)]
    pub gfs: Retention,
}

/// The last time the NAS applied the retention of a PC.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct PruneRun {
    pub at_ms: u64,
    pub deleted: u32,
    /// Interrupted receives removed (part of `deleted`).
    #[serde(default)]
    pub interrupted: u32,
    /// The deletes that failed: how many of all and the first error (the others still went).
    #[serde(default)]
    pub error: Option<String>,
    /// The pass did not run, a receive was running: the next one (at the end of the receive,
    /// or within the hour) goes on, nothing failed. Said by the pass itself; the stored last
    /// pass is always a real one ([`PcTarget::prune_postponed_ms`]).
    #[serde(default)]
    pub postponed: bool,
}

/// Something wrong with a PC's backups (the alerts).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PcIssueCode {
    /// Nothing new from the PC for longer than the alert time.
    Late,
    /// One subvolume stopped while the others go on (`group`).
    SubvolumeLate,
    /// A receive was interrupted and nothing is receiving now.
    ReceiveFailed,
    /// A receive has been running for many hours.
    ReceiveStuck,
    /// The volume has less free space than the next backup is likely to need: the recent
    /// backups' size plus the space a receive keeps free (an error: it would be refused).
    LowSpace,
    /// Less free space than one more full set of the PC's snapshots: incremental backups go
    /// on, a new full copy (a new subvolume, a broken chain) would not fit (a warning).
    SpaceTight,
    /// The PC's folder is a shared folder, a user's home or an apps' data folder, lies
    /// inside one or holds one (`subject`: the share's name, or the home's or apps' folder),
    /// made before rynas refused it: that place is read-only in the file manager until the
    /// PC's backups move to a folder of their own.
    SharedFolder,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PcIssue {
    pub code: PcIssueCode,
    /// The subvolume (btrbk name) or snapshot it is about.
    #[serde(default)]
    pub subject: Option<String>,
    /// Since when (the newest snapshot of the PC or subvolume, or the interrupted receive).
    #[serde(default)]
    pub since_ms: Option<u64>,
    /// Low space: free bytes and the bytes wanted.
    #[serde(default)]
    pub free_bytes: Option<u64>,
    #[serde(default)]
    pub needed_bytes: Option<u64>,
}

/// Whether the received snapshots are enough to rebuild the PC on an empty disk.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct BareMetal {
    pub ready: bool,
    /// The snapshot the layout manifest (`/.rynas/manifest.json`) was read from.
    #[serde(default)]
    pub manifest_snapshot: Option<String>,
    /// Subvolumes (btrbk names) the manifest says a restore needs.
    #[serde(default)]
    pub subvolumes: Vec<String>,
    /// The PC's boot loader as the manifest names it.
    #[serde(default)]
    pub loader: Option<String>,
    /// The PC's layout from the manifest, for display: disks with their partitions, and
    /// btrbk name → subvolume path → mount point (`docs/research/pc-backup.md` §11.2.4).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub disks: Vec<crate::pcagent::Disk>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub layout: Vec<crate::pcagent::BtrbkSubvolume>,
    /// Boot filesystems the PC copies into its root subvolume (ESP, separate `/boot`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub boot_copies: Vec<crate::pcagent::BootCopy>,
    /// What stops a restore (empty when ready).
    #[serde(default)]
    pub missing: Vec<BareMetalGap>,
    /// What a restore can live with but should be looked at.
    #[serde(default)]
    pub warnings: Vec<BareMetalGap>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BareMetalCode {
    /// No complete snapshot received yet.
    NoSnapshots,
    /// No newest snapshot carries `/.rynas/manifest.json` (the PC does not write it).
    NoManifest,
    /// The manifest is there but cannot be read (too big, not JSON, wrong shape).
    ManifestInvalid,
    /// A manifest format this NAS does not know (`subject`: the format number).
    ManifestUnsupported,
    /// The manifest names no subvolume mounted at `/`.
    NoRoot,
    /// A subvolume the manifest needs has no complete snapshot here (`subject`).
    SubvolumeMissing,
    /// The manifest does not name the boot loader.
    LoaderUnknown,
    /// The manifest was written long before the snapshot that carries it (`subject`: days).
    ManifestStale,
    /// The newest run lacks a subvolume: a restore mixes runs (`subject`).
    LatestRunIncomplete,
    /// The last copy of a boot filesystem into the root subvolume failed: the snapshots
    /// carry the previous one (`subject`: its mount point).
    BootCopyStale,
    /// A UEFI PC whose snapshots carry no copy of its ESP (`subject`: its mount point): a
    /// restore rebuilds the boot files with the PC's tools.
    BootCopyMissing,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BareMetalGap {
    pub code: BareMetalCode,
    #[serde(default)]
    pub subject: Option<String>,
}

/// One backup run: the snapshots with the same timestamp (btrbk names every subvolume of a
/// run with one time).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct PcRun {
    /// The timestamp of the names (`20261110T0300`).
    pub timestamp: String,
    pub created_ms: Option<u64>,
    /// Snapshot names, by subvolume.
    pub snapshots: Vec<String>,
    /// The expected subvolumes this run lacks (empty: a full set).
    pub lacks: Vec<String>,
    /// Some snapshot of the run is an interrupted receive.
    pub incomplete: bool,
    /// The PC's agent is still sending this run: what it lacks is still to come.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub in_progress: bool,
    /// Sums over the run's snapshots when every size is known.
    pub referenced_bytes: Option<u64>,
    pub exclusive_bytes: Option<u64>,
}

/// A device folder, as listed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct PcTarget {
    pub device: String,
    /// Free text (owner, model).
    pub description: String,
    pub path: String,
    /// `ssh-ed25519 AAAA… comment`, as pasted (empty: no key yet, the PC cannot log in).
    pub public_key: String,
    /// "type fingerprint" of the key, for the eye.
    pub key_fingerprint: Option<String>,
    /// Alert when nothing arrived for this many days (0: no alert).
    pub alert_days: u32,
    pub delete: DeletePolicy,
    /// Made from a folder that already had received snapshots.
    pub adopted: bool,
    pub created_at_ms: u64,
    pub state: ReceiveState,
    pub snapshots: u32,
    pub incomplete: u32,
    /// The newest receive (subvolume creation time on the NAS) of a complete snapshot.
    pub last_received_ms: Option<u64>,
    pub groups: Vec<ReceivedGroup>,
    pub usage: Option<ReceiveUsage>,
    /// Snapshots arrived or went since `usage` was measured: its figures are out of date.
    #[serde(default)]
    pub usage_stale: bool,
    /// Alert after this many hours without a new snapshot (0: `alert_days` counts).
    #[serde(default)]
    pub alert_hours: u32,
    #[serde(default)]
    pub retention: PcRetention,
    /// Subvolumes the PC no longer sends: no alert, not expected in a run.
    #[serde(default)]
    pub ignored_groups: Vec<String>,
    /// What is wrong now (the open alerts).
    #[serde(default)]
    pub issues: Vec<PcIssue>,
    #[serde(default)]
    pub bare_metal: BareMetal,
    /// Free and total bytes of the volume holding the folder.
    #[serde(default)]
    pub free_bytes: Option<u64>,
    #[serde(default)]
    pub volume_bytes: Option<u64>,
    /// A receive is running now.
    #[serde(default)]
    pub receiving: bool,
    #[serde(default)]
    pub last_prune: Option<PruneRun>,
    /// A pass postponed after `last_prune` because a receive was running (the next one goes on
    /// at the end of the receive, or within the hour).
    #[serde(default)]
    pub prune_postponed_ms: Option<u64>,
    /// Fed by `rynas-agent` over HTTPS (the paired PC of the same name, btrfs method): no
    /// SSH key, retention always on the NAS.
    #[serde(default)]
    pub agent: bool,
    /// The backups held: the runs of [`PcTargetDetail::runs`] (snapshots taken together),
    /// counted the same way in the list and in the drawer.
    #[serde(default)]
    pub runs: u32,
    /// The space measurement: running now, or how the last one failed.
    #[serde(default)]
    pub measure: PcMeasure,
    /// The PC's own size at its last backup (from its manifest; none without one). Added in
    /// 0.9.13.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pc_size: Option<PcSourceSize>,
}

/// The measurement of a PC's space (task `pcbackup.usage`, started by Measure or after a new
/// backup when the PC was measured before).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct PcMeasure {
    /// The task measuring now (its progress and log are in the task panel).
    #[serde(default)]
    pub task: Option<String>,
    /// Why the last measurement failed (cleared by the next one that succeeds).
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub error_at_ms: Option<u64>,
}

impl PcTarget {
    /// The alert time in hours (0: off).
    pub fn alert_after_hours(&self) -> u32 {
        alert_hours(self.alert_hours, self.alert_days)
    }
}

/// `alert_hours` when set, else `alert_days` in hours (0: off).
pub fn alert_hours(hours: u32, days: u32) -> u32 {
    if hours > 0 { hours } else { days.saturating_mul(24) }
}

/// `GET /api/v1/pc-backups/targets/{device}`: the target and every snapshot, newest first.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct PcTargetDetail {
    pub target: PcTarget,
    pub list: Vec<ReceivedSnapshot>,
    /// The line rynas wrote in the account's `authorized_keys` (none without a key).
    pub key_line: Option<String>,
    /// For the PC: commands that make its key, its `btrbk.conf` lines, the first
    /// connection and a dry run (with `?host=`, the name the PC reaches the NAS by). All
    /// three are empty for an agent folder (no SSH steps).
    pub key_commands: String,
    pub client_config: String,
    pub test_commands: String,
    /// For btrbk PCs with `rynas-agent` installed: a systemd drop-in for `btrbk.service`
    /// that writes the layout manifest before every btrbk run (shown, never installed).
    #[serde(default)]
    pub manifest_hook: String,
    /// The snapshots grouped by run, newest first.
    #[serde(default)]
    pub runs: Vec<PcRun>,
    /// Sizes come live from the volume's quota groups (otherwise from Measure).
    #[serde(default)]
    pub sizes_from_quota: bool,
    /// When the NAS owns retention: why each snapshot stays, or that it goes, at the next
    /// pass (the plan of the saved settings).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub plan: Vec<RetentionItem>,
    /// What Measure would do now and about how long (none while the folder is missing).
    /// Added in 0.9.13.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub measure_plan: Option<PcMeasurePlan>,
}

/// `POST /api/v1/pc-backups/plan/retention`: what the NAS would delete now with these
/// settings (read only; the settings need not be saved).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct PcRetentionPlanRequest {
    pub device: String,
    pub retention: PcRetention,
    #[serde(default)]
    pub delete: DeletePolicy,
}

/// Why a snapshot stays (or goes) in a retention plan.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RetentionReason {
    /// The parent of the next incremental send.
    Parent,
    /// The NAS floor: one of the newest N, or younger than the minimum age.
    Floor,
    /// Younger than the retention's minimum.
    Recent,
    Hourly,
    Daily,
    Weekly,
    Monthly,
    Yearly,
    /// Named in the future: never deleted by the NAS on its own.
    Future,
    /// An interrupted receive that nothing is receiving any more.
    Interrupted,
    /// Beyond every count.
    Expired,
    /// Pinned in Storage › Space: never deleted while pinned.
    Pinned,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RetentionItem {
    pub name: String,
    pub group: String,
    pub keep: bool,
    pub reason: RetentionReason,
    /// Kept by the counts (or the minimum): about when they let it go (the start of the
    /// period past its count). The parent and the NAS floor may keep it longer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub until_ms: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct PcRetentionPreview {
    /// Every snapshot, newest first.
    pub items: Vec<RetentionItem>,
    pub delete: u32,
    /// Sum of the exclusive sizes of what goes, when every one is known (deleting several
    /// snapshots frees at least this: what only they share goes too).
    pub frees_at_least_bytes: Option<u64>,
    /// One pass deletes at most this many (the next passes, soon after, go on); 0: no limit said.
    #[serde(default)]
    pub per_pass: u32,
}

/// What the PCs connect to and whether this NAS can receive.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ReceiveSetup {
    pub account: String,
    pub filter: String,
    /// The NAS name for the PC's configuration.
    pub host: String,
    /// sshd's port when it is not 22.
    pub ssh_port: Option<u16>,
    /// btrfs mount points a target folder can go on (`/<volume>/backup/<device>`).
    pub volumes: Vec<String>,
    /// Problems that stop PCs from sending (codes, with a subject).
    pub problems: Vec<SetupProblem>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SetupProblemCode {
    /// No sshd installed or running.
    SshdMissing,
    /// `AllowUsers` / `AllowGroups` in sshd_config leave the account out.
    SshdAllowList,
    /// sudo is not installed (the account runs btrfs through it).
    SudoMissing,
    /// btrfs-progs is not installed.
    BtrfsMissing,
    /// The filter binary is not where the keys point.
    FilterMissing,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetupProblem {
    pub code: SetupProblemCode,
    #[serde(default)]
    pub subject: Option<String>,
}

/// `POST /api/v1/pc-backups/targets` (202, task `pcbackup.create`): a new folder, or
/// (`adopt`) an existing folder of received snapshots, left as it is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct PcTargetCreate {
    pub device: String,
    #[serde(default)]
    pub description: String,
    pub path: String,
    #[serde(default)]
    pub adopt: bool,
    #[serde(default)]
    pub public_key: String,
    #[serde(default = "default_alert")]
    pub alert_days: u32,
    #[serde(default)]
    pub delete: DeletePolicy,
    /// Wins over `alert_days` when not 0.
    #[serde(default)]
    pub alert_hours: u32,
    #[serde(default)]
    pub retention: PcRetention,
    /// A folder for `rynas-agent` (btrfs method over HTTPS): no key (`public_key` must be
    /// empty), retention on the NAS, no SSH account needed.
    #[serde(default)]
    pub agent: bool,
    /// With `agent`: the PC already paired under `device` (files method) moves to this folder
    /// (btrfs method) inside the same task once the folder exists. A move that fails ends the
    /// task partial (the folder stays).
    #[serde(default)]
    pub link_device: bool,
}

pub fn default_alert() -> u32 {
    3
}

/// `PUT /api/v1/pc-backups/targets/{device}` (202, task `pcbackup.update`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct PcTargetUpdate {
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub public_key: String,
    pub alert_days: u32,
    pub delete: DeletePolicy,
    #[serde(default)]
    pub alert_hours: u32,
    /// Missing: unchanged.
    #[serde(default)]
    pub retention: Option<PcRetention>,
    /// Missing: unchanged.
    #[serde(default)]
    pub ignored_groups: Option<Vec<String>>,
    /// Switch between btrbk over SSH (`false`, needs `public_key`) and `rynas-agent` over
    /// HTTPS (`true`: the key line goes). Missing: unchanged. The snapshots stay, so the
    /// chain goes on incrementally either way.
    #[serde(default)]
    pub agent: Option<bool>,
}

/// `POST /api/v1/pc-backups/plan/adopt`: what a folder holds, read only.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct AdoptRequest {
    pub path: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct AdoptPreview {
    pub path: String,
    /// The folder is a btrfs subvolume (a plain folder works too, but cannot be snapshotted
    /// or measured on its own).
    pub subvolume: bool,
    pub list: Vec<ReceivedSnapshot>,
    pub groups: Vec<ReceivedGroup>,
    /// Entries that are not btrbk snapshots (left alone).
    pub other_entries: u32,
    /// A device name taken from the folder's name, when it fits.
    pub suggested_device: Option<String>,
    /// What adopting changes on the folder itself (owner, group, mode), when it is not
    /// already `root:rynas-pcbackup 0750`. The create call then needs
    /// `?confirm_permission_change=true`.
    #[serde(default)]
    pub permission_change: Option<PermissionChange>,
}

/// The folder's owner, group and mode now and after adopting (only the folder itself; its
/// content is never touched).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct PermissionChange {
    pub uid: u32,
    pub gid: u32,
    /// Permission bits (`0o7777`).
    pub mode: u32,
    /// User and group names when known.
    #[serde(default)]
    pub owner: Option<String>,
    #[serde(default)]
    pub group: Option<String>,
    /// After: always `root`, [`ACCOUNT`], `0o750`.
    pub new_owner: String,
    pub new_group: String,
    pub new_mode: u32,
}

/// `POST /api/v1/pc-backups/targets/{device}/copy-out` (202, task `pcbackup.copy_out`): a
/// file or folder of a snapshot copied into a folder on the NAS (nothing is overwritten).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct CopyOutRequest {
    pub snapshot: String,
    /// Relative path inside the snapshot.
    pub path: String,
    /// An existing folder on the NAS.
    pub destination: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshot_names_shared_by_agent_and_nas() {
        assert!(valid_snapshot_prefix("@home"));
        assert!(valid_snapshot_prefix("rootfs"));
        assert!(valid_snapshot_prefix("a.b"));
        assert!(!valid_snapshot_prefix(".hidden"));
        assert!(!valid_snapshot_prefix("-x"));
        assert!(!valid_snapshot_prefix("a/b"));
        assert!(!valid_snapshot_prefix(""));
        assert!(!valid_snapshot_prefix(&"a".repeat(65)));
        assert_eq!(split_long_snapshot("@home.20261112T0300"), Some(("@home", "20261112T0300")));
        assert_eq!(split_long_snapshot("@.20261112T0300_2"), Some(("@", "20261112T0300_2")));
        assert_eq!(split_long_snapshot("a.b.20261112T0300"), Some(("a.b", "20261112T0300")));
        assert_eq!(split_long_snapshot("@home.20261112"), Some(("@home", "20261112")));
        assert_eq!(split_long_snapshot("@.20261112T030512+0100_3"), Some(("@", "20261112T030512+0100_3")));
        assert_eq!(split_long_snapshot("@.20261112T030512-0530"), Some(("@", "20261112T030512-0530")));
        assert!(is_long_snapshot("@.20261112T0300_2"));
        assert!(!is_long_snapshot("@.20261112T030512+0100"));
        assert!(!is_long_snapshot("@.20261112"));
        for bad in [
            "@home",
            "@home.2026111",
            "@home.20261112T030512",
            "@home.20261112T030560+0100",
            "@home.20261112T030512+1500",
            "@home.20261112T030512+01",
            "@home.20261112T030",
            "@home.20261312T0300",
            "@home.20261112T2400",
            "@home.20261112T0300_",
            "@home.20261112T0300_x",
            "../x.20261112T0300",
            "a/b.20261112T0300",
            ".x.20261112T0300",
            "@home.20261112T0300+0100",
        ] {
            assert!(split_long_snapshot(bad).is_none(), "{bad}");
        }
        assert_eq!(long_timestamp(2026, 1, 2, 3, 4), "20260102T0304");
    }
}
