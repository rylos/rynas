//! Types of the rynas HTTP API (`/api/v1`).
//!
//! Shared by `rynas-web` (server), `rynas-ui` (wasm) and plugins, so they must compile on
//! `wasm32-unknown-unknown`: serde and serde_json only, no std-only dependencies.
//!
//! Units: bytes, bytes per second, percent `0.0..=100.0`, degrees Celsius, milliseconds since
//! the Unix epoch for timestamps, seconds for durations.

use serde::{Deserialize, Serialize};

pub mod apps;
pub mod backup;
pub mod backup_browse;
pub mod capacity;
pub mod clock;
pub mod dedup;
pub mod devices;
pub mod docker;
pub mod firewall;
pub mod imports;
pub mod network;
pub mod notify;
pub mod pcagent;
pub mod pcbackup;
pub mod photos;
pub mod plugins;
pub mod power;
pub mod processes;
pub mod removable;
pub mod replication;
pub mod repositories;
pub mod scheduler;
mod services;
pub mod snapshots;
pub mod space;
pub mod ssh;
pub mod syncthing;
pub mod storage;
pub mod surveillance;
pub mod synology;
pub mod tailscale;
pub mod tls;
pub mod ui_prefs;
pub mod units;
pub mod updates;
pub mod ups;
pub mod validate;
pub mod web_access;
pub mod wol;
pub mod zram;
pub use services::*;

/// `GET /api/v1/system`: static or slow-changing facts about the machine.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct SystemInfo {
    pub hostname: String,
    /// `PRETTY_NAME` from `/etc/os-release`, e.g. "Debian GNU/Linux 13 (trixie)".
    pub os: String,
    pub kernel: String,
    /// DMI vendor and product, e.g. "Synology Inc. DS923+"; empty if unknown.
    pub model: String,
    pub cpu_model: String,
    pub cpu_threads: u32,
    pub mem_total: u64,
    pub uptime_s: u64,
    pub rynas_version: String,
}

/// One point of the live metrics, sampled once per second.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct MetricsSample {
    pub ts_ms: u64,
    /// Total CPU busy time over the last interval.
    pub cpu_pct: f32,
    pub cpu_per_thread: Vec<f32>,
    /// 1, 5 and 15 minute load averages.
    pub load: [f32; 3],
    pub mem: MemUsage,
    pub net: Vec<NetRate>,
    pub disks: Vec<DiskRate>,
    pub temps: Vec<Temperature>,
    /// Initialized zram devices (compressed swap in RAM); absent when there are none.
    /// Live samples only: `/metrics/history` carries it on its newest point.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub zram: Vec<ZramDevice>,
}

/// One zram device (`/sys/block/zramN`): sizes in bytes from `mm_stat`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ZramDevice {
    /// "zram0".
    pub name: String,
    /// Selected compression algorithm (`comp_algorithm`, the one in brackets), e.g. "zstd".
    pub algorithm: String,
    /// Uncompressed capacity (`disksize`).
    pub disksize: u64,
    /// Data stored, uncompressed (`orig_data_size`).
    pub data: u64,
    /// Data stored, compressed (`compr_data_size`).
    pub compressed: u64,
    /// Physical RAM the device uses, allocator overhead included (`mem_used_total`).
    pub mem_used: u64,
    /// Pages stored uncompressed because they did not compress (`huge_pages`).
    #[serde(default)]
    pub huge_pages: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, Default)]
pub struct MemUsage {
    pub total: u64,
    /// total - available (what applications really use).
    pub used: u64,
    /// page cache + reclaimable slab.
    pub cache: u64,
    pub swap_total: u64,
    pub swap_used: u64,
}

/// Throughput of a network interface (physical ones, bonds, bridges, VLANs; not `lo`, veth).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct NetRate {
    pub name: String,
    pub rx_bps: u64,
    pub tx_bps: u64,
    pub up: bool,
    /// Link speed in Mbit/s when known.
    pub speed_mbps: Option<u32>,
    /// A NIC of its own (hardware or paravirtual), not a bond, bridge or VLAN: a total of the
    /// traffic sums these only, since the others carry the same bytes again. False from a
    /// server that does not say.
    #[serde(default)]
    pub physical: bool,
}

/// I/O of a whole block device (sdX, nvmeXnY, mdX), not partitions.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct DiskRate {
    pub name: String,
    pub read_bps: u64,
    pub write_bps: u64,
    /// Share of the interval the device was busy (`io_ticks`).
    pub busy_pct: f32,
}

/// `Temperature.id` of the board's system sensor, read by a hardware module (the vendor's
/// "system temperature"): clients call it the system temperature in their own language.
pub const SYSTEM_SENSOR_ID: &str = "board";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct Temperature {
    /// Stable id, e.g. "cpu", "nvme0", "bay2", "nic:eth0", [`SYSTEM_SENSOR_ID`]: clients name
    /// the sensors they know by it, never by `label`.
    pub id: String,
    /// Human label, e.g. "CPU", "NVMe 0", "Bay 2".
    pub label: String,
    pub celsius: Option<f32>,
}

/// `GET /api/v1/storage`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct StorageOverview {
    pub disks: Vec<Disk>,
    pub arrays: Vec<RaidArray>,
    pub filesystems: Vec<Filesystem>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct Disk {
    /// Kernel name, e.g. "sda", "nvme0n1".
    pub name: String,
    pub model: String,
    pub serial: String,
    pub size: u64,
    pub rotational: bool,
    /// "sata", "nvme", "usb", "sas", … as reported by the kernel/lsblk.
    pub transport: String,
    /// Bay number when a hardware provider maps it (Synology), else None.
    pub bay: Option<u32>,
    /// Never wakes the disk to find out (A16: the same type as `DiskSummary`).
    pub power_state: storage::PowerState,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct RaidArray {
    /// e.g. "md2"; for a multi-device btrfs its label, else the start of its UUID.
    pub name: String,
    /// e.g. "raid5"; "btrfs raid1" for a btrfs filesystem with its own RAID profile.
    pub level: String,
    /// Usable size in bytes (for btrfs estimated from the device sizes and the data profile).
    pub size: u64,
    /// Member devices, e.g. ["sda3", "sdb3"].
    pub members: Vec<String>,
    /// "clean", "active", "degraded", "resyncing", "recovering", … (shown as a detail; the
    /// health is [`RaidArray::status`]).
    pub state: String,
    /// The health the server reads from the state: what the interface shows and colours.
    #[serde(default)]
    pub status: ArrayStatus,
    /// Progress of a resync/recovery/check, 0..=100.
    pub sync_pct: Option<f32>,
    /// A flexible RAID ("flex1"/"flex2": `name` is the volume label, `members` the disks):
    /// its tier arrays, lowest first. Empty for an md array or a btrfs filesystem.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tiers: Vec<RaidArray>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct Filesystem {
    pub mountpoint: String,
    /// Source device, e.g. "/dev/md2".
    pub source: String,
    /// "btrfs", "ext4", "xfs", …
    pub fstype: String,
    pub size: u64,
    pub used: u64,
    pub avail: u64,
    /// On a USB or removable disk (or mounted under `/media`): listed, but not a NAS volume
    /// (not in the storage health, the fullest volume or the volume count).
    #[serde(default)]
    pub removable: bool,
    /// Its `statvfs` did not answer in time (a dead network server, a hung disk): the sizes
    /// are the last known ones (zero if none), not current.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unresponsive: bool,
}

/// The health of an array in the storage overview ([`RaidArray::status`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ArrayStatus {
    Healthy,
    /// Running without full redundancy.
    Degraded,
    /// Failed or not running.
    Failed,
    /// A resync, recovery, check, repair or reshape runs or waits.
    Syncing,
    /// A state the server does not know (also any status of a newer server).
    #[default]
    #[serde(other)]
    Unknown,
}

impl RaidArray {
    /// The operation that runs or waits while [`ArrayStatus::Syncing`], as
    /// [`storage::SyncProgress::action`] names it, from the server's state ("checking",
    /// "recovery-delayed").
    pub fn sync_action(&self) -> Option<&'static str> {
        if self.status != ArrayStatus::Syncing {
            return None;
        }
        [("resync", "resync"), ("recover", "recovery"), ("check", "check"), ("repair", "repair"), ("reshap", "reshape")]
            .into_iter()
            .find_map(|(word, action)| self.state.contains(word).then_some(action))
    }

    /// A btrfs filesystem with its own RAID profile, not an md array (no md page for it).
    pub fn is_btrfs(&self) -> bool {
        self.level.starts_with("btrfs")
    }

    /// A flexible RAID: several md arrays (`tiers`) shown as one volume (no md page for it).
    pub fn is_flexible(&self) -> bool {
        self.level.starts_with("flex")
    }
}

/// `GET /api/v1/hardware`: platform hardware through a provider (e.g. synohwd on Synology).
/// `provider` is None and the lists are empty when the machine has no provider.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct HardwareStatus {
    /// e.g. "synology".
    pub provider: Option<String>,
    pub model: String,
    pub fans: Vec<Fan>,
    pub bays: Vec<Bay>,
    /// M.2 NVMe slots, by slot number (unknown numbers last). Absent from older providers.
    #[serde(default)]
    pub m2: Vec<M2Slot>,
    /// Fan duty set by the provider, 0..=100.
    pub fan_duty: Option<u8>,
    pub fan_fail: bool,
    /// Front status LED as a word: "green", "green-blink", "orange", "orange-blink", "off".
    pub status_led: Option<String>,
    /// Recent provider events, newest last: (time "YYYY-MM-DD HH:MM:SS", text).
    pub events: Vec<(String, String)>,
    /// Age of the provider's last update; the UI flags data older than a few periods.
    pub age_s: Option<u64>,
    /// Board sensors only the provider can name.
    #[serde(default)]
    pub board_temps: Vec<Temperature>,
}

/// `POST /api/v1/hardware/bays/{n}/identify`: blinks a bay's LED (the provider of a hardware
/// module; 404 without one).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct IdentifyRequest {
    /// Blink duration, 1..=300 s (default 30).
    #[serde(default)]
    pub duration_s: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct Fan {
    pub label: String,
    pub rpm: Option<u32>,
    pub alarm: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct Bay {
    pub number: u32,
    pub present: bool,
    pub powered: bool,
    /// Block device in the bay, e.g. "sda".
    pub device: Option<String>,
    pub celsius: Option<f32>,
    pub asleep: bool,
}

/// An M.2 NVMe slot.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct M2Slot {
    /// Physical slot as printed on the board; None when the provider does not know which
    /// slot holds the drive (the UI then says "M.2" without a number).
    pub number: Option<u32>,
    pub present: bool,
    /// Block device in the slot, e.g. "nvme0n1".
    pub device: Option<String>,
    pub celsius: Option<f32>,
}

/// Error body of every non-2xx API response.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct ApiError {
    /// Machine-readable code, e.g. "not_found", "bad_request", "internal".
    pub code: String,
    pub message: String,
    /// Form field the error is about, named as in the request's JSON body (`email`,
    /// `workgroup`, `label`…), when the server knows it (guidelines A10). The UI shows the
    /// translated `code` under that field instead of in the form banner.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub field: Option<String>,
    /// Why, when the code alone does not say it and the client acts on it: today only
    /// `device_revoked` (one of [`devices::revoke_reason`]; absent for an unknown device).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

impl ApiError {
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            field: None,
            reason: None,
        }
    }
}

/// Every value of [`ApiError::code`]: the single registry (guidelines A11). Adding a code =
/// a constant here (and in [`error_codes::ALL`]), a line in the table of `docs/phase1/plan.md`
/// and an `err.<code>` i18n key in the UI.
pub mod error_codes {
    /// No valid session cookie (401).
    pub const UNAUTHENTICATED: &str = "unauthenticated";
    /// Wrong user name or password (401). Same answer and timing for unknown users.
    pub const INVALID_CREDENTIALS: &str = "invalid_credentials";
    /// Password accepted but the account has TOTP enabled and `totp` was missing (401).
    pub const TOTP_REQUIRED: &str = "totp_required";
    /// Wrong TOTP or recovery code (401 at login, 400 elsewhere).
    pub const INVALID_TOTP: &str = "invalid_totp";
    /// The user authenticated but has no role in rynas (403).
    pub const FORBIDDEN: &str = "forbidden";
    /// Missing or wrong `X-CSRF-Token` header on a state-changing request (403).
    pub const CSRF: &str = "csrf";
    /// Too many failed logins; see the `Retry-After` header (429).
    pub const RATE_LIMITED: &str = "rate_limited";
    /// No authentication backend reachable (503).
    pub const AUTH_UNAVAILABLE: &str = "auth_unavailable";
    /// TOTP is already enabled; disable it first (409).
    pub const TOTP_ALREADY_ENABLED: &str = "totp_already_enabled";
    /// TOTP confirm/disable without an enrollment or with TOTP off (409).
    pub const TOTP_NOT_ENROLLED: &str = "totp_not_enrolled";
    /// Malformed request: bad query parameter or path (400). JSON bodies get the more
    /// precise codes below.
    pub const BAD_REQUEST: &str = "bad_request";
    /// The body is not JSON at all (syntax error, cut short) (400).
    pub const INVALID_JSON: &str = "invalid_json";
    /// A required field of the body is missing; `field` names it (400).
    pub const MISSING_FIELD: &str = "missing_field";
    /// The body has a field the endpoint does not know; `field` names it (400).
    pub const UNKNOWN_FIELD: &str = "unknown_field";
    /// A field of the body has the wrong JSON type, e.g. a string for a number; `field`
    /// names it (400).
    pub const INVALID_TYPE: &str = "invalid_type";
    /// No such object: revision, task, configuration key (404).
    pub const NOT_FOUND: &str = "not_found";
    /// A value failed validation: out of range, not one of the accepted values, refused by
    /// a domain rule (400); `field` names it when known.
    pub const INVALID_VALUE: &str = "invalid_value";
    /// Apply or restore with an empty changeset (409).
    pub const NOTHING_PENDING: &str = "nothing_pending";
    /// A partial apply (`ApplyRequest.keys`) would split changes staged together, or commit
    /// a destructive change meant to be reviewed (a folder deletion): apply them from the
    /// pending changes (409).
    pub const APPLY_GROUP_SPLIT: &str = "apply_group_split";
    /// A staged value was based on a configuration that changed since: discard and stage
    /// again (409).
    pub const CONFLICT: &str = "conflict";
    /// The change to your own account would lock you out of rynas: disabled, expired, no
    /// longer an administrator (409); `field` names it.
    pub const SELF_LOCKOUT: &str = "self_lockout";
    /// Another apply is running, or too many tasks are queued (409).
    pub const BUSY: &str = "busy";
    /// Cancel of a task that has already ended (409).
    pub const TASK_FINISHED: &str = "task_finished";
    /// `rynasd` or a provider is not reachable (503); the message names which.
    pub const BACKEND_UNAVAILABLE: &str = "backend_unavailable";
    /// The object already exists (409).
    pub const ALREADY_EXISTS: &str = "already_exists";
    /// A destructive request without the confirmation it needs (400).
    pub const CONFIRMATION_REQUIRED: &str = "confirmation_required";
    /// The object is only in a pending change: apply it first (409), e.g. setting the
    /// password of a user that does not exist on the system yet.
    pub const NOT_APPLIED: &str = "not_applied";
    /// Unknown method on a known path (405).
    pub const METHOD_NOT_ALLOWED: &str = "method_not_allowed";
    /// Request body over the endpoint's limit (413).
    pub const PAYLOAD_TOO_LARGE: &str = "payload_too_large";
    /// Body without the content type the endpoint needs, e.g. JSON (415).
    pub const UNSUPPORTED_MEDIA_TYPE: &str = "unsupported_media_type";
    /// Unexpected server-side failure; details are in the server log (500).
    pub const INTERNAL: &str = "internal";
    /// `rynasd` answered something rynas-web could not understand (502).
    pub const BAD_GATEWAY: &str = "bad_gateway";
    /// `rynasd` (or a provider) did not answer in time (504).
    pub const TIMEOUT: &str = "timeout";
    /// File manager: the filesystem refused the operation for the user's permissions or ACLs
    /// (403). Not `forbidden`, which means the user has no role in rynas.
    pub const PERMISSION_DENIED: &str = "permission_denied";
    /// File manager: the volume is full or the user's quota is used up (507).
    pub const INSUFFICIENT_STORAGE: &str = "insufficient_storage";
    /// File manager: the item cannot change — inside an archive, a read-only snapshot, a
    /// read-only filesystem (409).
    pub const READ_ONLY: &str = "read_only";
    /// File manager: a shared folder itself cannot be renamed, copied, moved or deleted from
    /// the file manager (400).
    pub const SHARE_ROOT: &str = "share_root";
    /// File manager: a symbolic link leads out of its shared folder (to the system, or to
    /// another shared folder): it is listed as a link but never followed (403).
    pub const OUTSIDE_SHARE: &str = "outside_share";
    /// File manager: the archive is protected by a password and none (or a wrong one) was
    /// given (400); the job message carries the same code.
    pub const PASSWORD_REQUIRED: &str = "password_required";
    /// File manager: an optional program the feature needs is not installed (7z, unrar,
    /// ffmpeg...) (503); the message names it.
    pub const TOOL_MISSING: &str = "tool_missing";
    /// File manager: a remote SMB/SFTP server cannot be reached or broke the connection (502).
    pub const REMOTE_UNREACHABLE: &str = "remote_unreachable";
    /// File manager: a phone or another MTP device on USB shows no storage: it is locked, or
    /// not set to transfer files (403).
    pub const DEVICE_LOCKED: &str = "device_locked";
    /// File manager: a transfer with verification read the copy back and it differs from the
    /// original (an item of the job's error list): the copy is not kept.
    pub const VERIFY_FAILED: &str = "verify_failed";
    /// File manager: a folder copied or moved into itself or one of its subfolders (the job's
    /// `code`, before anything is touched); the job's `path` names the folder.
    pub const INTO_ITSELF: &str = "into_itself";
    /// File manager: a name typed for a drive formatted for Windows or a Windows share, which
    /// does not take it (400).
    pub const NAME_REFUSED: &str = "name_refused";
    /// File manager: an archive holds names its destination does not take, and there is no
    /// folder beside it to open it in (the job's `code`).
    pub const ARCHIVE_NAMES: &str = "archive_names";
    /// File manager: a remote server refused the user name, password or key (400; never 401,
    /// which would end the rynas session).
    pub const REMOTE_AUTH_FAILED: &str = "remote_auth_failed";
    /// File manager: an SFTP server presented a key other than the one pinned at the first
    /// connection (409).
    pub const HOST_KEY_CHANGED: &str = "host_key_changed";
    /// The feature is not available on this system (501), e.g. ejecting a drive when no
    /// removable-drives module is present.
    pub const NOT_AVAILABLE: &str = "not_available";
    /// Docker: the engine is not installed (409); `GET /api/v1/docker/status` tells, and
    /// `POST /api/v1/docker/install` installs it.
    pub const DOCKER_NOT_INSTALLED: &str = "docker_not_installed";
    /// Docker: installed, but the daemon does not answer on its socket (503).
    pub const DOCKER_UNAVAILABLE: &str = "docker_unavailable";
    /// Docker: refused while containers run (moving the data-root) (409); the message names
    /// how many.
    pub const CONTAINERS_RUNNING: &str = "containers_running";
    /// Docker: the stack is not managed by rynas (Portainer's, or a compose project outside
    /// the stacks folder): its files are not edited and compose actions are not run (409).
    pub const STACK_NOT_MANAGED: &str = "stack_not_managed";
    /// Tailscale: not installed (409); `GET /api/v1/tailscale` tells, and
    /// `POST /api/v1/tailscale/install` installs it.
    pub const TAILSCALE_NOT_INSTALLED: &str = "tailscale_not_installed";
    /// Shares: the action needs an empty folder (turning on no copy-on-write) (409); the
    /// message names a few entries.
    pub const FOLDER_NOT_EMPTY: &str = "folder_not_empty";
    /// Encrypted folder: wrong password or recovery key (400; never 401, which would end
    /// the rynas session).
    pub const CRYPT_WRONG_PASSWORD: &str = "crypt_wrong_password";
    /// Encrypted folder: still in use (open files, a container, a shell in it): not locked
    /// (409); the message names the containers using it when known.
    pub const CRYPT_BUSY: &str = "crypt_busy";
    /// Encrypted folders: gocryptfs is not installed (409); `POST /api/v1/crypt/install`.
    pub const CRYPT_NOT_INSTALLED: &str = "crypt_not_installed";
    /// SSH: the change would leave no administrator able to log in (password login off
    /// without a key, nobody allowed) (409); the message says why.
    pub const SSH_LOCKOUT: &str = "ssh_lockout";
    /// Firewall: the change would block the browser that sends it from the page (409).
    pub const FIREWALL_LOCKOUT: &str = "firewall_lockout";
    /// Processes: the system or rynas cannot do without this process or service (PID 1,
    /// kernel threads, rynasd, rynas-web, sshd, journald…): no signal, priority or restart (403).
    pub const PROCESS_PROTECTED: &str = "process_protected";
    /// Mobile devices: an unknown, used, expired or badly signed pairing code or claim token
    /// (400). Never more detail: no oracle for guessing.
    pub const PAIRING_INVALID: &str = "pairing_invalid";
    /// Mobile devices: the user rejected the claim (403, on the phone's poll).
    pub const PAIRING_REJECTED: &str = "pairing_rejected";
    /// Mobile devices: the pairing expired before it was approved (410, on the phone's poll).
    pub const PAIRING_EXPIRED: &str = "pairing_expired";
    /// The action needs a password or TOTP check in the last 10 minutes (403); the UI asks
    /// for it (`POST /api/v1/auth/reauth`) and repeats the request.
    pub const REAUTH_REQUIRED: &str = "reauth_required";
    /// The route is refused to a paired device (403); the web interface may call it.
    pub const NOT_FOR_DEVICES: &str = "not_for_devices";
    /// Mobile devices: the device is unknown or was revoked (401): the app forgets the pairing.
    pub const DEVICE_REVOKED: &str = "device_revoked";
    /// Mobile devices: a refresh with a bad signature, a `ts` not newer than the last
    /// accepted one, a refused account, or the token replaced most recently presented after
    /// its grace window (401). The device stays.
    pub const REFRESH_INVALID: &str = "refresh_invalid";
    /// Mobile devices: the signed `ts` of a claim or refresh is more than 120 s away from the
    /// NAS' clock (400); the app tells the user to fix the phone's (or the NAS') time. Only
    /// sent for a valid code or a valid device signature.
    pub const CLOCK_SKEW: &str = "clock_skew";
    /// Mobile devices: only system accounts own paired devices; a user of the web-only
    /// realm cannot open or approve a pairing (403).
    pub const DEVICES_SYSTEM_ACCOUNTS_ONLY: &str = "devices_system_accounts_only";
    /// Software repositories: the change would leave no enabled Debian main suite (409).
    pub const LAST_DEBIAN_ENTRY: &str = "last_debian_entry";
    /// Software repositories: the key is not a usable OpenPGP public key, or its
    /// fingerprints differ from the confirmed ones (400).
    pub const KEY_INVALID: &str = "key_invalid";
    /// A request that waited for a decision is over: its time ran out (410; a restore
    /// request approved from a phone).
    pub const REQUEST_EXPIRED: &str = "request_expired";
    /// The certificate a client says it sees is not this NAS' own: something in between
    /// answers for the NAS, or the client came through another proxy (409, `field`
    /// `fingerprint`).
    pub const CERTIFICATE_MISMATCH: &str = "certificate_mismatch";
    /// The code typed does not match the one the other side shows (400, `field` `code`; a
    /// restore request approved from a phone).
    pub const CODE_MISMATCH: &str = "code_mismatch";
    /// A PC's snapshot is dated more than a day before the newest one the NAS has of the same
    /// subvolume: the PC's clock is wrong (409, `field` `snapshot`).
    pub const SNAPSHOT_BACKDATED: &str = "snapshot_backdated";
    /// A snapshot job names a shared folder that does not exist (400, `field` `share`).
    pub const SNAPSHOT_SHARE_MISSING: &str = "snapshot_share_missing";
    /// A snapshot job's snapshot directory is not a clean absolute path below `/` (400,
    /// `field` `snapshot_dir`).
    pub const SNAPSHOT_DIRECTORY_INVALID: &str = "snapshot_directory_invalid";
    /// A snapshot job's subvolume is not a clean absolute path below `/` (400, `field`
    /// `subvolume`).
    pub const SNAPSHOT_SOURCE_INVALID: &str = "snapshot_source_invalid";
    /// The users chosen for an app's photos cannot be read: the file holding them is damaged.
    /// The mounts stay as they are; removing the file (the message names it) and choosing the
    /// users again gets past it (409).
    pub const PHOTOS_CHOICES_DAMAGED: &str = "photos_choices_damaged";
    /// A plugin's route while that plugin is not installed (no socket in
    /// [`crate::plugins::RUN_DIR`]) (404).
    pub const PLUGIN_NOT_INSTALLED: &str = "plugin_not_installed";
    /// A backup job whose repository check found errors runs no backup, prune or forget
    /// until an administrator acknowledges the errors (409, B1).
    pub const BACKUP_RESTORE_ONLY: &str = "backup_restore_only";
    /// B2: an app restore to a stack name that exists on this NAS, without `replace` (409).
    pub const BACKUP_APP_EXISTS: &str = "backup_app_exists";
    /// B2: an app version that cannot be restored: no manifest, a manifest of a newer
    /// rynas, or (with `database: dumps`) no dumps in it (409).
    pub const BACKUP_APP_INCOMPLETE: &str = "backup_app_incomplete";
    /// B2: a file that is not a configuration archive (`.rynasbak`), is damaged, or comes
    /// from a newer rynas (400).
    pub const CONFIG_ARCHIVE_INVALID: &str = "config_archive_invalid";
    /// B2: the passphrase does not open the secrets of a configuration archive (400, `field`
    /// `passphrase`).
    pub const CONFIG_PASSPHRASE_WRONG: &str = "config_passphrase_wrong";
    /// B2: an uploaded configuration archive that is no longer kept (its hour passed, or it
    /// was imported or removed): upload it again (404).
    pub const CONFIG_UPLOAD_EXPIRED: &str = "config_upload_expired";
    /// B3: another cloud sign-in is waiting on this NAS (rclone's sign-in port is shared):
    /// finish or cancel it first (409).
    pub const CLOUD_SIGNIN_BUSY: &str = "cloud_signin_busy";
    /// B3: a cloud sign-in that is no longer kept (its time passed, it failed, or it was used
    /// or cancelled): start again (404).
    pub const CLOUD_SIGNIN_EXPIRED: &str = "cloud_signin_expired";
    /// B3: the pasted address is not the one this sign-in waits for (another address, another
    /// sign-in's state, no code) (400, `field` `url`).
    pub const CLOUD_REDIRECT_INVALID: &str = "cloud_redirect_invalid";
    /// B3: the provider refused the sign-in, or access was not allowed (400).
    pub const CLOUD_SIGNIN_DENIED: &str = "cloud_signin_denied";
    /// B3: the destination has less free space than the run needs (409; a run fails with it).
    pub const BACKUP_DESTINATION_FULL: &str = "backup_destination_full";
    /// B3: a job re-created from a repository's definition runs only after it is confirmed
    /// (409).
    pub const BACKUP_ADOPT_UNCONFIRMED: &str = "backup_adopt_unconfirmed";
    /// B3: a job definition written by a newer rynas (409).
    pub const BACKUP_DEFINITION_NEWER: &str = "backup_definition_newer";
    /// B3: a repository is there, but the password does not open it (400, `field`
    /// `repository_password`).
    pub const BACKUP_REPOSITORY_LOCKED: &str = "backup_repository_locked";
    /// B6: the repository key cannot be removed: rynas opens the repository with it (this
    /// job, another job or an added repository), or it is the last one (409).
    pub const BACKUP_KEY_IN_USE: &str = "backup_key_in_use";

    /// The code of a status when nothing more precise applies: used to turn framework
    /// rejections (bad query string, 405, 413...) into an `ApiError`.
    pub fn for_status(status: u16) -> &'static str {
        match status {
            401 => UNAUTHENTICATED,
            403 => FORBIDDEN,
            404 => NOT_FOUND,
            405 => METHOD_NOT_ALLOWED,
            408 | 504 => TIMEOUT,
            409 => CONFLICT,
            413 => PAYLOAD_TOO_LARGE,
            415 => UNSUPPORTED_MEDIA_TYPE,
            429 => RATE_LIMITED,
            502 => BAD_GATEWAY,
            503 => BACKEND_UNAVAILABLE,
            400..=499 => BAD_REQUEST,
            _ => INTERNAL,
        }
    }

    /// Every code above, for registry checks (tests, i18n completeness).
    pub const ALL: &[&str] = &[
        UNAUTHENTICATED,
        INVALID_CREDENTIALS,
        TOTP_REQUIRED,
        INVALID_TOTP,
        FORBIDDEN,
        CSRF,
        RATE_LIMITED,
        AUTH_UNAVAILABLE,
        TOTP_ALREADY_ENABLED,
        TOTP_NOT_ENROLLED,
        BAD_REQUEST,
        INVALID_JSON,
        MISSING_FIELD,
        UNKNOWN_FIELD,
        INVALID_TYPE,
        NOT_FOUND,
        INVALID_VALUE,
        NOTHING_PENDING,
        APPLY_GROUP_SPLIT,
        CONFLICT,
        SELF_LOCKOUT,
        BUSY,
        TASK_FINISHED,
        BACKEND_UNAVAILABLE,
        ALREADY_EXISTS,
        CONFIRMATION_REQUIRED,
        NOT_APPLIED,
        METHOD_NOT_ALLOWED,
        PAYLOAD_TOO_LARGE,
        UNSUPPORTED_MEDIA_TYPE,
        INTERNAL,
        BAD_GATEWAY,
        TIMEOUT,
        PERMISSION_DENIED,
        INSUFFICIENT_STORAGE,
        READ_ONLY,
        SHARE_ROOT,
        OUTSIDE_SHARE,
        PASSWORD_REQUIRED,
        TOOL_MISSING,
        REMOTE_UNREACHABLE,
        DEVICE_LOCKED,
        VERIFY_FAILED,
        INTO_ITSELF,
        NAME_REFUSED,
        ARCHIVE_NAMES,
        REMOTE_AUTH_FAILED,
        HOST_KEY_CHANGED,
        NOT_AVAILABLE,
        DOCKER_NOT_INSTALLED,
        DOCKER_UNAVAILABLE,
        CONTAINERS_RUNNING,
        STACK_NOT_MANAGED,
        TAILSCALE_NOT_INSTALLED,
        FOLDER_NOT_EMPTY,
        CRYPT_WRONG_PASSWORD,
        CRYPT_BUSY,
        CRYPT_NOT_INSTALLED,
        SSH_LOCKOUT,
        FIREWALL_LOCKOUT,
        PROCESS_PROTECTED,
        PAIRING_INVALID,
        PAIRING_REJECTED,
        PAIRING_EXPIRED,
        REAUTH_REQUIRED,
        NOT_FOR_DEVICES,
        DEVICE_REVOKED,
        REFRESH_INVALID,
        CLOCK_SKEW,
        DEVICES_SYSTEM_ACCOUNTS_ONLY,
        LAST_DEBIAN_ENTRY,
        KEY_INVALID,
        REQUEST_EXPIRED,
        CERTIFICATE_MISMATCH,
        CODE_MISMATCH,
        SNAPSHOT_BACKDATED,
        SNAPSHOT_SHARE_MISSING,
        SNAPSHOT_DIRECTORY_INVALID,
        SNAPSHOT_SOURCE_INVALID,
        PHOTOS_CHOICES_DAMAGED,
        PLUGIN_NOT_INSTALLED,
        BACKUP_RESTORE_ONLY,
        BACKUP_APP_EXISTS,
        BACKUP_APP_INCOMPLETE,
        CONFIG_ARCHIVE_INVALID,
        CONFIG_PASSPHRASE_WRONG,
        CONFIG_UPLOAD_EXPIRED,
        CLOUD_SIGNIN_BUSY,
        CLOUD_SIGNIN_EXPIRED,
        CLOUD_REDIRECT_INVALID,
        CLOUD_SIGNIN_DENIED,
        BACKUP_DESTINATION_FULL,
        BACKUP_ADOPT_UNCONFIRMED,
        BACKUP_DEFINITION_NEWER,
        BACKUP_REPOSITORY_LOCKED,
        BACKUP_KEY_IN_USE,
    ];
}

/// Name of the session cookie (`HttpOnly; SameSite=Strict`).
pub const SESSION_COOKIE: &str = "rynas_session";
/// Header carrying [`Session::csrf_token`] on every non-GET request.
pub const CSRF_HEADER: &str = "X-CSRF-Token";
/// Request header (value `1`) of requests the client makes on its own — timers, polling,
/// reconnects — rather than for a user action: they do not renew the session's idle
/// timeout. Event streams (`/events`, `*/stream`) never renew it either.
pub const BACKGROUND_HEADER: &str = "X-Rynas-Background";

/// `POST /api/v1/auth/login`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct LoginRequest {
    pub username: String,
    pub password: String,
    /// 6-digit TOTP code or a recovery code; required when the account has TOTP enabled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub totp: Option<String>,
    /// With `totp`: remember this browser, so that its next sign-ins ask for the password only
    /// ([`TRUST_COOKIE`]), for [`TrustSettings::remember_days`]. Ignored when that is 0.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub remember: bool,
}

/// Cookie of a trusted browser: `<id>.<secret>` (256 random bits; the NAS keeps only a hash of
/// the secret). `HttpOnly`, `SameSite=Strict`, `Path=/api/v1/auth`, `Secure` like the session
/// cookie. It skips only the TOTP step of a sign-in, never the password, and only for the
/// user it was issued to; re-authentication (`POST /api/v1/auth/reauth`) always asks for the
/// code.
pub const TRUST_COOKIE: &str = "rynas_trust";

/// Config key of [`TrustSettings`].
pub const TRUST_KEY: &str = "auth.trust";

/// Days a browser is remembered when nothing is configured.
pub const DEFAULT_REMEMBER_DAYS: u32 = 30;

/// Longest setting of [`TrustSettings::remember_days`].
pub const MAX_REMEMBER_DAYS: u32 = 365;

/// `GET|PUT /api/v1/auth/trust-settings` (config key [`TRUST_KEY`]; reading: every signed-in
/// user, changing: administrators).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrustSettings {
    /// How long a sign-in may remember a browser (from the sign-in, not sliding), 0 = never
    /// (the box is not offered and remembered browsers are no longer accepted). Lowering it
    /// shortens the browsers remembered before too.
    pub remember_days: u32,
}

impl Default for TrustSettings {
    fn default() -> Self {
        Self {
            remember_days: DEFAULT_REMEMBER_DAYS,
        }
    }
}

/// The 401 `totp_required` answer of `POST /api/v1/auth/login`: an [`ApiError`] and how long
/// the NAS may remember this browser (0: the box is not offered).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct TotpRequiredError {
    #[serde(flatten)]
    pub error: ApiError,
    #[serde(default)]
    pub remember_days: u32,
}

/// A remembered browser of a user (`GET /api/v1/auth/trusted-browsers`, administrators:
/// `GET /api/v1/users/{name}/trusted-browsers`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct TrustedBrowser {
    /// Opaque id (revocation).
    pub id: String,
    /// Browser and version from its user agent ("Firefox 146"), empty when unknown.
    #[serde(default)]
    pub browser: String,
    /// Operating system from its user agent ("Windows", "Android"), empty when unknown.
    #[serde(default)]
    pub os: String,
    pub created_ms: u64,
    pub last_used_ms: u64,
    /// After this it asks for the code again (the earlier of its own end and the current
    /// setting).
    pub expires_ms: u64,
    /// Client address of the sign-in that remembered it, and of the last one it skipped TOTP.
    #[serde(default)]
    pub first_ip: String,
    #[serde(default)]
    pub last_ip: String,
    /// The browser of this request.
    #[serde(default)]
    pub current: bool,
}

/// `GET /api/v1/auth/trusted-browsers` and `GET /api/v1/users/{name}/trusted-browsers`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct TrustedBrowsers {
    /// The setting now ([`TrustSettings::remember_days`]).
    pub remember_days: u32,
    /// Newest use first.
    pub browsers: Vec<TrustedBrowser>,
}

/// Answer of the revocations (`DELETE …/trusted-browsers/{id}`, `POST …/trusted-browsers/revoke-all`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct TrustRevoked {
    pub revoked: u32,
}

/// `POST /api/v1/auth/reauth`: the signed-in user's password again (and TOTP code when the
/// account has it), for actions that need a recent check (`reauth_required`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct ReauthRequest {
    pub password: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub totp: Option<String>,
}

/// What a user may do. Only `Admin` exists for now.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    #[default]
    Admin,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct UserInfo {
    pub username: String,
    /// Where the account lives: "pam" (system users, via rynasd) or "rynas" (internal realm).
    pub realm: String,
    pub role: Role,
}

/// Answer of login and `GET /api/v1/auth/session`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct Session {
    pub user: UserInfo,
    /// Send it back in the `X-CSRF-Token` header on every non-GET request.
    pub csrf_token: String,
    pub totp_enabled: bool,
    pub created_ms: u64,
    /// The session ends at this time whatever the activity.
    pub expires_ms: u64,
    /// The session ends at this time unless there is activity before.
    pub idle_expires_ms: u64,
    pub idle_timeout_s: u64,
    /// The optional sections of the interface present on this NAS now ([`sections`]), so
    /// that the shell's first frame already shows the right navigation entries. `None` (left
    /// out) when rynas-web could not learn them in time: the interface then uses the last ones
    /// it remembers, else its own reads (Docker's status).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sections: Option<Vec<String>>,
}

/// Optional sections of the interface: navigation entries that exist only on some systems,
/// named in [`Session::sections`] and in rynasd's internal `GET /v1/ui/sections`
/// ([`UiSections`]). A later section with a presence check adds its name here.
pub mod sections {
    /// Docker: while it is installed or being installed.
    pub const DOCKER: &str = "docker";
    /// Syncthing (a catalogue app on Docker): present with Docker; the interface shows it to
    /// administrators only.
    pub const SYNCTHING: &str = "syncthing";
    /// Photos: while the Photos plugin with its interface is installed and running (added by
    /// rynas-web, which knows the plugins).
    pub const PHOTOS: &str = "photos";
    /// Surveillance: while the Surveillance plugin with its interface is installed and
    /// running (added by rynas-web, which knows the plugins).
    pub const SURVEILLANCE: &str = "surveillance";
    /// The sections that come and go with Docker.
    pub const WITH_DOCKER: &[&str] = &[DOCKER, SYNCTHING];

    /// `current` with the sections that follow Docker set from `docker_present` (the others
    /// kept, order kept, no duplicates).
    pub fn with_docker(current: &[String], docker_present: bool) -> Vec<String> {
        let mut out: Vec<String> = current
            .iter()
            .filter(|s| !WITH_DOCKER.contains(&s.as_str()))
            .cloned()
            .collect();
        if docker_present {
            out.extend(WITH_DOCKER.iter().map(|s| s.to_string()));
        }
        out
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn docker_sections_follow_presence() {
            let v = |xs: &[&str]| xs.iter().map(|s| s.to_string()).collect::<Vec<_>>();
            assert_eq!(with_docker(&[], true), v(&["docker", "syncthing"]));
            assert_eq!(with_docker(&v(&["docker", "syncthing"]), false), v(&[]));
            // other sections stay, nothing doubles
            assert_eq!(with_docker(&v(&["other", "docker"]), true), v(&["other", "docker", "syncthing"]));
            assert_eq!(with_docker(&v(&["other", "syncthing"]), false), v(&["other"]));
        }

        #[test]
        fn session_without_sections_reads_as_unknown() {
            let s: crate::Session = serde_json::from_str(
                r#"{"user":{"username":"a","realm":"pam","role":"admin"},"csrf_token":"t","totp_enabled":false,"created_ms":0,"expires_ms":0,"idle_expires_ms":0,"idle_timeout_s":0}"#,
            )
            .unwrap();
            assert_eq!(s.sections, None);
            // unknown is left out of the answer; known (even empty) is sent
            assert!(!serde_json::to_string(&s).unwrap().contains("sections"));
            let known = crate::Session { sections: Some(vec![]), ..s };
            assert!(serde_json::to_string(&known).unwrap().contains(r#""sections":[]"#));
        }
    }
}

/// Answer of rynasd's internal `GET /v1/ui/sections` (rynas-web copies it into
/// [`Session::sections`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct UiSections {
    pub sections: Vec<String>,
}

/// Answer of `POST /api/v1/auth/totp/enroll`: the pending secret, to be confirmed with a code.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct TotpEnrollment {
    /// Base32 secret (RFC 4648, no padding), for manual entry.
    pub secret: String,
    /// `otpauth://totp/...` URI; the UI renders it as a QR code.
    pub otpauth_uri: String,
    pub issuer: String,
    pub account: String,
    pub digits: u32,
    pub period_s: u32,
}

/// `POST /api/v1/auth/totp/confirm` and `POST /api/v1/auth/totp/disable`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct TotpCode {
    /// Current 6-digit code (disable also accepts a recovery code).
    pub code: String,
}

/// Alias kept for readability at call sites.
pub type TotpConfirm = TotpCode;

/// Answer of `POST /api/v1/auth/totp/confirm`: shown once, stored only as hashes.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct TotpConfirmed {
    pub recovery_codes: Vec<String>,
}

// ---------------------------------------------------------------------------------------------
// Configuration: pending changes, apply, revisions, drift (`/api/v1/config/*`)
// ---------------------------------------------------------------------------------------------

/// Kind of a [`DiffEntry`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum DiffOp {
    Added,
    Removed,
    #[default]
    Changed,
}

/// One line of a semantic diff, e.g. `smb.shares[media].read_only: false → true`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct DiffEntry {
    /// Configuration key followed by the path inside its document: `.field`, and `[name]`
    /// for list items that have a `name` or `id`.
    pub path: String,
    pub op: DiffOp,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub old: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub new: Option<serde_json::Value>,
}

/// One staged change of a configuration key (a domain document such as `system.hostname`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct PendingChange {
    pub key: String,
    /// Value when the change was staged (`None`: the key had no value).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base: Option<serde_json::Value>,
    /// Staged value (`None`: the key is removed, the domain is no longer managed).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<serde_json::Value>,
    pub staged_ms: u64,
    /// The applied value changed after staging: apply refuses until the change is staged again.
    pub conflict: bool,
    /// Number of entries of the semantic diff (always set).
    #[serde(default)]
    pub diff_count: u32,
    /// The semantic diff; only with `?detail=1` (empty in the compact answer).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub diff: Vec<DiffEntry>,
}

/// `GET /api/v1/config/pending`: the changeset of the current user. By default compact —
/// key, `staged_ms`, `conflict` and `diff_count` of each change, what the pending-changes bar
/// polls; `?detail=1` adds `base`, `value` and `diff` (the review dialog).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct PendingChanges {
    /// Changesets are per user: the owner is the logged-in user name.
    pub owner: String,
    pub changes: Vec<PendingChange>,
    /// Applied, these changes would leave no administrator besides `root` (there is one now):
    /// a restored revision or an imported archive replaces the whole list of users.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub no_admins: bool,
}

/// Data of the `config.pending` event of `GET /api/v1/events`: some changeset may have
/// changed (a stage, a discard, an apply — which can also flip the `conflict` flags of
/// other users' changes). Re-read `GET /api/v1/config/pending` with `If-None-Match`: the
/// answer is `304` when the user's own changeset is the same.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct PendingEvent {
    /// Increases with every change; starts again from 0 when rynasd restarts.
    pub generation: u64,
}

/// `POST /api/v1/config/apply`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct ApplyRequest {
    /// Free text stored with the revision.
    #[serde(default)]
    pub comment: String,
    /// Apply only these keys of the changeset (the Save of a dialog applies what it has just
    /// staged, guidelines A19b); the other staged keys stay pending. Empty: the whole
    /// changeset. Keys that are not staged are ignored; none of them staged is
    /// `409 nothing_pending`. Keys staged together with a listed one by one operation are
    /// applied with it; a key of a destructive staging (a share deleted with its folder) is
    /// `409 apply_group_split`: only the full apply commits it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub keys: Vec<String>,
}

/// Answer of the endpoints that start a background task (202).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct TaskStarted {
    pub task_id: String,
}

/// An applied changeset.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct RevisionSummary {
    /// Increasing, never reused.
    pub id: u64,
    pub author: String,
    pub ts_ms: u64,
    pub comment: String,
    /// Keys changed by the revision.
    pub keys: Vec<String>,
    /// Set when the changeset was staged by "restore revision N".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restored_from: Option<u64>,
}

/// `GET /api/v1/config/revisions/{n}`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct RevisionDetail {
    pub revision: RevisionSummary,
    /// Semantic diff against the previous configuration.
    pub diff: Vec<DiffEntry>,
    /// Files written by the apply.
    pub files: Vec<String>,
}

/// Answer of `POST /api/v1/config/revisions/{n}/restore` and of a drift import.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct StagedChanges {
    /// Number of keys staged; review them with `GET /api/v1/config/pending`.
    pub staged: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum DriftStatus {
    /// The file changed after rynas wrote it.
    #[default]
    Modified,
    /// The file is gone.
    Missing,
}

/// A managed file that no longer matches what rynas wrote.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct DriftEntry {
    pub path: String,
    /// Configuration key whose apply wrote the file; resolve with
    /// `POST /api/v1/config/drift/{key}/import` or `.../overwrite`.
    pub key: String,
    pub status: DriftStatus,
    pub expected_sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actual_sha256: Option<String>,
}

/// `GET /api/v1/config/drift`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct DriftReport {
    /// Managed files checked.
    pub checked: u32,
    /// Only the files that drifted.
    pub entries: Vec<DriftEntry>,
    /// Differences of the system state that are not files (users, Samba accounts, ACLs).
    #[serde(default)]
    pub state: Vec<StateDrift>,
}

/// Kind of a [`StateDrift`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum StateDriftKind {
    /// In the configuration but not on the system (e.g. a user deleted with `userdel`).
    #[default]
    Missing,
    /// On the system, in the range rynas manages, but not in its configuration (created
    /// outside rynas).
    Unmanaged,
    /// The object exists but differs from the configuration (attributes, ACL entries).
    Mismatch,
    /// A user with SMB access has no Samba account (its password must be set again).
    MissingInSamba,
    /// A Samba account without a Linux user.
    MissingInPasswd,
}

/// A difference between the configuration and the system state that is not a file.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct StateDrift {
    /// Configuration key: resolve with `.../drift/{key}/import` or `.../overwrite`.
    pub key: String,
    /// What drifted, e.g. `user:alice`, `group:staff`, `share:photos`.
    pub object: String,
    pub kind: StateDriftKind,
    /// Explanation in English (logs, CLI); the UI translates `detail_code`.
    pub detail: String,
    /// The same explanation as `detail`, as a code with the values its text names in
    /// `detail_args`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail_code: Option<StateDriftCode>,
    #[serde(default, skip_serializing_if = "StateDriftArgs::is_empty")]
    pub detail_args: StateDriftArgs,
}

/// Stable code of a [`StateDrift`] explanation; unknown codes of a newer server read as
/// `other`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StateDriftCode {
    /// The Samba account `name` has no Linux user.
    SambaWithoutUser,
    /// The user `name` (uid `id`) was created outside rynas.
    UserUnmanaged,
    /// The user `name` is configured but not on the system.
    UserMissing,
    /// The account attributes of `name` differ from the configuration.
    UserMismatch,
    /// The user `name` has SMB access but no Samba account.
    UserWithoutSamba,
    /// The group `name` is configured but not on the system.
    GroupMissing,
    /// The group `name` (gid `id`) was created outside rynas.
    GroupUnmanaged,
    /// The folder `path` of a share does not exist any more.
    SharePathMissing,
    /// The ACL of `path` differs: entries `missing`, entries `extra`.
    ShareAclDiffers,
    #[serde(other)]
    Other,
}

/// Values named by a [`StateDriftCode`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct StateDriftArgs {
    /// User, group or Samba account name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// uid or gid.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// ACL entries the configuration wants and the system lacks.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub missing: Vec<String>,
    /// ACL entries the system has and the configuration does not.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extra: Vec<String>,
}

impl StateDriftArgs {
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

/// Document of the `system.hostname` key, body of `PUT /api/v1/system/hostname`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct HostnameConfig {
    /// RFC 1123 label: 1-63 of `a-z 0-9 -`, not starting or ending with `-`.
    pub hostname: String,
}

/// `system.model_name`: the model's name shown for the machine (dashboard, system page) in
/// place of the one read from the firmware or recognised by a hardware module. `GET`/`PUT
/// /api/v1/system/model-name`, applied at once; an empty name goes back to the automatic one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ModelNameConfig {
    /// At most [`MODEL_NAME_MAX`] characters, no control characters; empty: automatic.
    pub name: String,
}

/// Longest model name, in characters.
pub const MODEL_NAME_MAX: usize = 64;
/// Where the chosen model name is written (one line, world-readable) for rynas-web.
pub const MODEL_NAME_FILE: &str = "/etc/rynas/model-name";

/// `GET /api/v1/system/hostname` (and answer of `PUT`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct HostnameState {
    /// Applied configuration (or what the system has when rynas never applied it).
    pub applied: HostnameConfig,
    /// Staged by the current user, not applied yet.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending: Option<HostnameConfig>,
    /// Hostname the kernel reports right now.
    pub running: String,
}

// ---------------------------------------------------------------------------------------------
// Tasks (`/api/v1/tasks/*`)
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum TaskStatus {
    /// Waiting for a free slot (limit of concurrent tasks).
    #[default]
    Queued,
    Running,
    Ok,
    Error,
    Cancelled,
}

impl TaskStatus {
    pub fn is_finished(self) -> bool {
        matches!(self, Self::Ok | Self::Error | Self::Cancelled)
    }
}

/// A background task (Proxmox-style UPID).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct TaskInfo {
    /// `UPID:<node>:<pid>:<seq>:<start>:<type>:<user>:` (hex numbers).
    pub id: String,
    /// What the task does, e.g. "config.apply".
    #[serde(rename = "type")]
    pub kind: String,
    pub user: String,
    pub start_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_ms: Option<u64>,
    pub status: TaskStatus,
    /// 0..=100 when the task reports progress.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub progress: Option<u8>,
    /// Error message of a failed task.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// What the task works on, when it is about one thing (a stack, a PC, a volume): with
    /// `type` it lets any view find the task running for what it shows, also after a reload.
    /// Added in 0.9.13 (absent before).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subject: Option<String>,
    /// Set on a task that ended with `status: ok` but did not do all of its work (it stopped at
    /// its time budget, some items were skipped): why. Views show it as "partial" (a warning),
    /// never as a plain success. A flag rather than a new status so that clients written
    /// before it keep parsing `status` (they see `ok`). Added in 0.9.13.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub partial: Option<String>,
}

impl TaskInfo {
    /// Ended with all of its work done (`ok` and not partial).
    pub fn is_full_success(&self) -> bool {
        self.status == TaskStatus::Ok && self.partial.is_none()
    }

    /// Ended `ok` but only partly ([`TaskInfo::partial`]).
    pub fn is_partial(&self) -> bool {
        self.status == TaskStatus::Ok && self.partial.is_some()
    }
}

/// `event:` name of the SSE stream `GET /api/v1/tasks/stream`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum TaskEventKind {
    #[default]
    Started,
    /// Status or progress changed.
    Updated,
    Finished,
}

/// Data of an event of `GET /api/v1/tasks/stream`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct TaskEvent {
    pub kind: TaskEventKind,
    pub task: TaskInfo,
}

/// Response header of `GET /api/v1/tasks/{id}/log`: offset to ask for next.
pub const TASK_LOG_NEXT_OFFSET: &str = "X-Rynas-Next-Offset";
/// Response header of `GET /api/v1/tasks/{id}/log`: "true" once the task has ended and the
/// log was read to the end.
pub const TASK_LOG_COMPLETE: &str = "X-Rynas-Log-Complete";
