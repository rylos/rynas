//! Backups to another NAS, a local or USB disk and the cloud (D-BACKUP): restic-format
//! repositories written by `rynas-backup-worker` (rustic_core) under `/api/v1/backup/restic/…`.
//!
//! Two groups of types:
//! - the configuration (`backup` key) and the API: [`BackupJob`], [`Destination`],
//!   [`Retention`], views and requests;
//! - the wire protocol between rynasd and the worker: one [`WorkerRequest`] as JSON on the
//!   worker's standard input, then [`WorkerEvent`] lines (JSON) on its standard output.
//!
//! Secrets (repository password, cloud keys, SFTP private key, rclone configuration) never
//! appear in these types once stored: requests carry them in [`DestinationSecrets`], rynasd
//! seals them with its age key into [`BackupJob::sealed`], and views never include them.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::PendingOp;
use crate::scheduler::{NotifyPolicy, Retry, TaskRun, TaskTrigger};

/// The retention engine (B1): one pure function shared by the worker (forget), rynasd (the
/// simulator) and the web interface, so that the preview is what forget removes.
pub mod retention;

/// The setting groups of a configuration archive (B2, package D): which configuration keys a
/// selective restore stages together.
pub mod settings;

/// Configuration key of the jobs.
pub const BACKUP_KEY: &str = "backup";

/// Where a job writes its repository.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Destination {
    /// A folder on this NAS: a USB disk, another volume (`/media/usb1/backup`).
    Local { path: String },
    /// A restic REST server (`rest-server`, also on another NAS): `https://nas2:8000/repo`.
    /// The password (when the server asks for one) is a secret.
    Rest {
        url: String,
        #[serde(default)]
        user: String,
    },
    /// SFTP with a key: rynas generates the key pair, the public key goes into the other
    /// side's `authorized_keys`.
    Sftp {
        host: String,
        #[serde(default = "default_ssh_port")]
        port: u16,
        user: String,
        /// Folder of the repository on the server.
        path: String,
    },
    /// S3 or an S3-compatible service (MinIO, Wasabi, Garage…). The secret key is a secret.
    S3 {
        /// Empty: AWS.
        #[serde(default)]
        endpoint: String,
        #[serde(default)]
        region: String,
        bucket: String,
        /// Folder inside the bucket.
        #[serde(default)]
        prefix: String,
        access_key_id: String,
    },
    /// Backblaze B2 (native API). The application key is a secret.
    B2 {
        bucket: String,
        bucket_id: String,
        #[serde(default)]
        prefix: String,
        key_id: String,
    },
    /// Any rclone remote (Google Drive, OneDrive, Dropbox…): `remote:path`. The remote's
    /// rclone configuration (with its OAuth token) is a secret.
    Rclone { remote: String },
}

fn default_ssh_port() -> u16 {
    22
}

/// Whether an S3 endpoint (`https://minio.lan:9000`, `10.0.0.5:9000`) is on the local
/// network ([`Destination::paid_egress`]); empty (the public service) is not.
fn endpoint_is_local(endpoint: &str) -> bool {
    let e = endpoint.trim();
    if e.is_empty() {
        return false;
    }
    let rest = e.split_once("://").map_or(e, |(_, r)| r);
    let authority = rest.split('/').next().unwrap_or_default();
    let host_port = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    let host = if let Some(v6) = host_port.strip_prefix('[') {
        v6.split(']').next().unwrap_or_default()
    } else {
        host_port.split(':').next().unwrap_or_default()
    }
    .to_ascii_lowercase();
    if let Ok(ip) = host.parse::<std::net::IpAddr>() {
        return match ip {
            std::net::IpAddr::V4(v4) => v4.is_private() || v4.is_loopback() || v4.is_link_local(),
            std::net::IpAddr::V6(v6) => {
                v6.is_loopback() || (v6.segments()[0] & 0xfe00) == 0xfc00 || (v6.segments()[0] & 0xffc0) == 0xfe80
            }
        };
    }
    host == "localhost" || !host.contains('.') || host.ends_with(".local") || host.ends_with(".lan")
}

impl Destination {
    pub fn kind(&self) -> &'static str {
        match self {
            Destination::Local { .. } => "local",
            Destination::Rest { .. } => "rest",
            Destination::Sftp { .. } => "sftp",
            Destination::S3 { .. } => "s3",
            Destination::B2 { .. } => "b2",
            Destination::Rclone { .. } => "rclone",
        }
    }

    /// A destination that may charge for the data read back (B1, package B): object storage
    /// on the internet (S3 without an endpoint or with a public one, B2). A check reading
    /// data there costs traffic: the interface shows the estimate
    /// ([`Maintenance::check_read_bytes`]) before a data verification is turned on. An S3
    /// endpoint on the local network (a host without a dot, `.local`, `.lan`, `localhost`,
    /// a private IPv4 address) costs nothing.
    pub fn paid_egress(&self) -> bool {
        match self {
            Destination::B2 { .. } => true,
            Destination::S3 { endpoint, .. } => !endpoint_is_local(endpoint),
            _ => false,
        }
    }

    /// Off this machine (counts as the offsite copy).
    pub fn offsite(&self) -> bool {
        !matches!(self, Destination::Local { .. })
    }

    /// One line for lists: "s3 · bucket/prefix".
    pub fn summary(&self) -> String {
        match self {
            Destination::Local { path } => path.clone(),
            Destination::Rest { url, .. } => url.clone(),
            Destination::Sftp {
                host, user, path, ..
            } => format!("{user}@{host}:{path}"),
            Destination::S3 { bucket, prefix, .. } | Destination::B2 { bucket, prefix, .. } => {
                if prefix.is_empty() {
                    bucket.clone()
                } else {
                    format!("{bucket}/{prefix}")
                }
            }
            Destination::Rclone { remote } => remote.clone(),
        }
    }
}

/// Secret fields given with a request; empty fields keep the stored value.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct DestinationSecrets {
    /// REST password, S3 secret key or B2 application key.
    #[serde(default)]
    pub password: String,
    /// rclone configuration of the remote (`[name]` section with its token).
    #[serde(default)]
    pub rclone_config: String,
    /// B3 (package A): a finished cloud sign-in ([`CloudSignIn::id`]): its rclone
    /// configuration becomes `rclone_config`. A handle, not a secret.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub cloud_session: String,
    /// B3 (package D): an added repository ([`RepositoryView::id`]) whose stored secrets
    /// (repository password included) fill the empty fields when the destination is the
    /// same. A handle, not a secret.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub from_repository: String,
}

/// What a job backs up.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum BackupSource {
    /// A shared folder by name.
    Share { name: String },
    /// Any folder (e.g. the Docker apps folder `/volume1/docker`).
    Folder { path: String },
    /// rynas' own configuration: a `.rynasbak` export encrypted with the repository password.
    Config,
    /// A Docker compose stack with its folders, named volumes and database dumps, kept
    /// consistent as [`AppBackup`] says (B2). Restorable on its own ("B2 API").
    App(AppBackup),
    /// A folder on a removable drive (issue #114): run when the drive is plugged in, read
    /// through a read-only mount, the drive ejected after a successful run. The job's only
    /// source. Recorded in the versions as [`RemovableBinding::as_path`].
    Removable(RemovableBinding),
}

/// What to do with a bound drive after a run of its jobs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum EjectPolicy {
    /// Unmount and power off after a successful run (never after a failure: the drive stays
    /// mounted and the failure is signalled).
    #[default]
    OnSuccess,
    /// Leave the drive mounted (it must still be removed safely before unplugging).
    Never,
}

/// A removable drive bound to a job (issue #114), independent of the direction: today the
/// source of a backup job; the copies of NAS backups to rotating USB disks (B4) are to bind
/// their destination the same way.
///
/// The drive is recognised by its filesystem UUID (the LUKS header's for an encrypted
/// volume); a reformatted drive has a new one and must be bound again. When
/// [`Self::drive_serial`] is set, a drive with that UUID but another serial number (a clone
/// made with `dd`, a card in another reader) is refused.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct RemovableBinding {
    /// Filesystem UUID of the volume (`1A2B-3C4D`, `6A1C2F3E1C2F0A7B`, an ext4/LUKS UUID).
    pub fs_uuid: String,
    /// Serial number of the drive that must carry the volume; empty: any drive.
    #[serde(default)]
    pub drive_serial: String,
    /// Filesystem label when bound: shown only, never trusted.
    #[serde(default)]
    pub label: String,
    /// The drive's vendor and model when bound: shown only.
    #[serde(default)]
    pub drive_title: String,
    /// Filesystem type when bound (`vfat`, `exfat`, `ntfs`, `ext4`…): shown only.
    #[serde(default)]
    pub fs_type: String,
    /// Volume size when bound: shown only.
    #[serde(default)]
    pub size_bytes: u64,
    /// The folder on the drive, relative to its root (`DCIM/100CANON`); empty: the whole
    /// volume. A missing folder means "wrong drive or reformatted": no run.
    #[serde(default)]
    pub folder: String,
    /// Run the job when the drive is plugged in (and mounted).
    #[serde(default = "yes")]
    pub run_on_plug: bool,
    /// Read through a read-only mount during the run (the drive is never written).
    #[serde(default = "yes")]
    pub read_only: bool,
    #[serde(default)]
    pub eject: EjectPolicy,
    /// Buzzer and LED signals at the start, at the end and on a failure, where the hardware
    /// has them (notifications are always sent).
    #[serde(default = "yes")]
    pub signals: bool,
}

impl RemovableBinding {
    /// The path recorded in the versions: stable whatever the mount point
    /// (`/removable/<uuid>[/<folder>]`), so that each run's parent is the previous one.
    pub fn as_path(&self) -> String {
        let f = self.folder.trim_matches('/');
        if f.is_empty() {
            format!("/removable/{}", self.fs_uuid)
        } else {
            format!("/removable/{}/{f}", self.fs_uuid)
        }
    }

    /// The name shown for the drive: its label, else the drive's title, else the UUID.
    pub fn display_name(&self) -> &str {
        [&self.label, &self.drive_title, &self.fs_uuid]
            .into_iter()
            .find(|s| !s.is_empty())
            .map(String::as_str)
            .unwrap_or("")
    }
}

/// How the last plug-in (or run) of a bound drive ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DriveOutcome {
    /// Backed up and removed safely: it can be unplugged.
    Ejected,
    /// Backed up; left mounted by the job's eject policy.
    Done,
    /// Backed up, but the safe removal failed (in use): it must not be unplugged yet.
    NotEjected,
    /// The run failed: the drive stays mounted.
    Failed,
    /// Unplugged during the run.
    Interrupted,
    /// Plugged in while the job was already running: nothing started.
    Ignored,
    /// Not run: another drive with the same UUID, the serial number or the folder did not
    /// match ([`DriveRunState::note`] says which).
    Skipped,
}

/// What rynasd keeps of a bound drive (`<state>/backup/<job>.drive.json`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct DriveRunState {
    /// The drive was last seen plugged in.
    #[serde(default)]
    pub last_seen_ms: Option<u64>,
    #[serde(default)]
    pub last_outcome: Option<DriveOutcome>,
    #[serde(default)]
    pub last_outcome_ms: Option<u64>,
    /// English detail of the outcome (the error, the reason of a skip).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub note: String,
}

/// The bound drive of a job as the job list shows it ([`BackupJobView::drive`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct DriveView {
    /// Plugged in now (and recognised).
    pub plugged: bool,
    /// Where it is mounted now.
    #[serde(default)]
    pub mount_point: Option<String>,
    /// Kernel name of the drive now (`sdc`).
    #[serde(default)]
    pub device: Option<String>,
    #[serde(flatten)]
    pub state: DriveRunState,
}

/// A volume of a plugged drive that a job can bind (`GET /api/v1/backup/restic/removable`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct RemovableCandidate {
    /// Kernel name of the drive (`sdc`) and of the volume (`sdc1`).
    pub drive: String,
    pub volume: String,
    pub drive_title: String,
    pub serial: String,
    pub label: String,
    pub fs_type: String,
    pub size_bytes: u64,
    /// `None`: no UUID, cannot be bound.
    pub fs_uuid: Option<String>,
    pub mount_point: Option<String>,
    /// A locked LUKS volume (bindable; its runs wait for an unlock).
    #[serde(default)]
    pub luks: bool,
    /// Jobs bound to this volume already.
    #[serde(default)]
    pub jobs: Vec<String>,
}

/// `GET /api/v1/backup/restic/removable`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct RemovableSources {
    pub volumes: Vec<RemovableCandidate>,
    /// The machine can beep or light an LED for a bound drive.
    pub signals_available: bool,
}

/// `GET /api/v1/backup/restic/removable/{volume}/folders?path=`: the sub-folders of a
/// folder of a mounted volume, relative to its root.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct DriveFolders {
    /// The folder listed (relative, empty: the root).
    pub path: String,
    /// Relative paths.
    pub folders: Vec<String>,
    pub truncated: bool,
}

/// Snapshots to keep (0: that rule is off). At least one rule must be on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Retention {
    #[serde(default)]
    pub last: u32,
    #[serde(default)]
    pub hourly: u32,
    #[serde(default)]
    pub daily: u32,
    #[serde(default)]
    pub weekly: u32,
    #[serde(default)]
    pub monthly: u32,
    #[serde(default)]
    pub yearly: u32,
    /// How the versions are thinned (B1): the calendar rules above, the thinning preset, or
    /// everything. Older documents: the rules.
    #[serde(default)]
    pub mode: RetentionMode,
    /// The most versions kept per source (0: no cap). Protected versions and the newest
    /// version are not counted ([`retention`]).
    #[serde(default)]
    pub max_versions: u32,
    /// Floor: at least this many versions per source are always kept, newest first (0: only
    /// the floor of the newest version).
    #[serde(default)]
    pub min_versions: u32,
}

impl Retention {
    /// Thinning: a week of daily copies, a month of weeklies, a year of monthlies.
    pub const SMART: Retention = Retention {
        last: 3,
        hourly: 24,
        daily: 7,
        weekly: 4,
        monthly: 12,
        yearly: 3,
        mode: RetentionMode::Rules,
        max_versions: 0,
        min_versions: 0,
    };

    /// The thinning preset with a cap (the maintainer's jobs: 26–33 versions).
    pub const fn thinning(max_versions: u32) -> Retention {
        Retention {
            last: 0,
            hourly: 0,
            daily: 0,
            weekly: 0,
            monthly: 0,
            yearly: 0,
            mode: RetentionMode::Thinning,
            max_versions,
            min_versions: 0,
        }
    }

    /// No rule removes anything (an empty document of an older client): refused by the
    /// domain, never sent to the worker.
    pub fn is_empty(&self) -> bool {
        self.mode == RetentionMode::Rules
            && self.max_versions == 0
            && self.last == 0
            && self.hourly == 0
            && self.daily == 0
            && self.weekly == 0
            && self.monthly == 0
            && self.yearly == 0
    }
}

impl Default for Retention {
    fn default() -> Self {
        Retention::SMART
    }
}

/// Repository maintenance after the backups.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Maintenance {
    /// Prune (free the space of forgotten snapshots) at most every this many days.
    #[serde(default = "default_prune_days")]
    pub prune_every_days: u32,
    /// Integrity check (structure and index) at most every this many days; 0: never.
    #[serde(default = "default_check_days")]
    pub check_every_days: u32,
    /// Share of the data read back and verified by each scheduled check (0–100 %).
    #[serde(default = "default_read_pct")]
    pub check_read_percent: u8,
    /// Rotating data verification (B1): the whole repository is read once in this many
    /// months, slice after slice ([`VERIFY_SLICES`], state in [`BackupStatus::verify`]).
    /// 0: each check reads `check_read_percent` % at random (as before B1).
    #[serde(default)]
    pub verify_months: u32,
    /// A check stops reading data after this long and the next one continues from the
    /// slice it reached (0: no limit). The structure check always runs whole.
    #[serde(default)]
    pub check_time_limit_s: u32,
}

fn default_prune_days() -> u32 {
    7
}
fn default_check_days() -> u32 {
    7
}
fn default_read_pct() -> u8 {
    2
}

impl Default for Maintenance {
    fn default() -> Self {
        Maintenance {
            prune_every_days: default_prune_days(),
            check_every_days: default_check_days(),
            check_read_percent: default_read_pct(),
            verify_months: 0,
            check_time_limit_s: 0,
        }
    }
}

/// Average month, days (for the verification window and the traffic estimate).
pub const MONTH_DAYS: f64 = 30.436_875;

/// Data a scheduled check reads back from the repository (B1, package B): the traffic a
/// [`Destination::paid_egress`] destination may charge for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct CheckReadEstimate {
    /// Each scheduled check.
    pub per_check_bytes: u64,
    /// A month of scheduled checks (0: no scheduled check).
    pub per_month_bytes: u64,
    /// `true`: a time limit with no window, the figures are the most a check could read
    /// (the whole repository), not what it will read.
    #[serde(default)]
    pub upper_bound: bool,
}

impl Maintenance {
    /// Slices each scheduled check reads so that the whole repository is read once in
    /// `verify_months` (`check_every_days` apart), at least one; every slice when there is
    /// no window or no schedule (a time limit then stops the check).
    pub fn verify_slices_per_check(&self) -> u32 {
        if self.verify_months == 0 || self.check_every_days == 0 {
            return VERIFY_SLICES;
        }
        let checks = (f64::from(self.verify_months) * MONTH_DAYS / f64::from(self.check_every_days)).floor();
        if checks <= 1.0 {
            return VERIFY_SLICES;
        }
        ((f64::from(VERIFY_SLICES) / checks).ceil() as u32).clamp(1, VERIFY_SLICES)
    }

    /// What the scheduled checks read of a repository of `repository_bytes`, for the
    /// interface to show before a data verification is turned on (the current settings,
    /// also while they are being edited).
    pub fn check_read_bytes(&self, repository_bytes: u64) -> CheckReadEstimate {
        let rotating = self.verify_months > 0 || self.check_time_limit_s > 0;
        let per_check = if rotating {
            (u128::from(repository_bytes) * u128::from(self.verify_slices_per_check()) / u128::from(VERIFY_SLICES)) as u64
        } else {
            (u128::from(repository_bytes) * u128::from(self.check_read_percent.min(100)) / 100) as u64
        };
        let per_month = if self.check_every_days == 0 {
            0
        } else {
            (per_check as f64 * MONTH_DAYS / f64::from(self.check_every_days)) as u64
        };
        CheckReadEstimate {
            per_check_bytes: per_check,
            per_month_bytes: per_month,
            upper_bound: self.verify_months == 0 && self.check_time_limit_s > 0,
        }
    }
}

/// A backup job (one repository).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackupJob {
    /// `[a-z0-9][a-z0-9-]{0,31}`; also the snapshot tag `rynas-job:<name>`.
    pub name: String,
    #[serde(default)]
    pub description: String,
    pub sources: Vec<BackupSource>,
    pub destination: Destination,
    #[serde(default)]
    pub retention: Retention,
    #[serde(default)]
    pub maintenance: Maintenance,
    /// Glob patterns left out (`*.tmp`, `**/cache`), on top of the built-in ones
    /// (`#recycle`, `.snapshots`, `@eaDir`).
    #[serde(default)]
    pub excludes: Vec<String>,
    /// Read each source from a temporary read-only btrfs snapshot when it is a subvolume.
    #[serde(default = "yes")]
    pub use_snapshot: bool,
    /// Docker stacks stopped while their data is read (or while the snapshot is taken).
    #[serde(default)]
    pub stop_stacks: Vec<String>,
    /// Upload limit in KiB/s (0: none). Applies to S3, B2 and SFTP (OpenDAL) and rclone.
    #[serde(default)]
    pub bandwidth_kib: u32,
    /// The sealed secrets (age, base64): never sent by the API.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sealed: Option<String>,
    /// The SFTP public key (OpenSSH line), shown to put in `authorized_keys`.
    #[serde(default)]
    pub ssh_public_key: String,
    /// The job's own alert thresholds and retry ([`BackupDefaults::with`]); empty: the
    /// global defaults.
    #[serde(default, skip_serializing_if = "JobOverrides::is_empty")]
    pub overrides: JobOverrides,
    /// B3 (package C): what the job keeps of itself in its repository.
    #[serde(default, skip_serializing_if = "DefinitionPolicy::is_default")]
    pub definition: DefinitionPolicy,
    /// B3 (package D): the re-attach that made this job (a unique id set by `…/adopt`, kept
    /// by every change, ignored in requests): its pending adoption settles only onto the
    /// job that carries the same id, never onto another job of that name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub adoption: Option<String>,
    /// B6 (part 3): the monthly restore test (on by default).
    #[serde(default, skip_serializing_if = "RestoreTestSettings::is_default")]
    pub restore_test: RestoreTestSettings,
}

fn yes() -> bool {
    true
}

fn two() -> u8 {
    2
}

/// The `backup` configuration document.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct BackupConfig {
    #[serde(default)]
    pub jobs: Vec<BackupJob>,
    /// Global defaults every job inherits (B1: alerts, retry).
    #[serde(default)]
    pub defaults: BackupDefaults,
    /// The SMB share of the versions (off by default).
    #[serde(default, skip_serializing_if = "VersionsShare::is_default")]
    pub versions_share: VersionsShare,
}

/// The default name of the SMB share of the versions (the interface offers it translated).
pub const VERSIONS_SHARE_NAME: &str = "Backup versions";

/// The read-only SMB share "Backup versions" (docs/backup/plan.md "Browsing backups (File and
/// SMB)"): `<job>/<YYYY-MM-DD HH.MM>/<source>/…` of every NAS job, mounted when a client
/// opens it and unmounted after 10 minutes without use. **Administrators only**: `access`
/// names administrators and `@group` only the administrators' group
/// ([`crate::ADMIN_GROUP`]); empty: that group.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VersionsShare {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "versions_share_name")]
    pub name: String,
    #[serde(default)]
    pub access: Vec<String>,
}

fn versions_share_name() -> String {
    VERSIONS_SHARE_NAME.into()
}

impl Default for VersionsShare {
    fn default() -> Self {
        VersionsShare { enabled: false, name: versions_share_name(), access: Vec::new() }
    }
}

impl VersionsShare {
    pub fn is_default(&self) -> bool {
        *self == VersionsShare::default()
    }

    /// The share's checks that need nothing but the document: a name Samba and Windows
    /// take, access entries that are names.
    pub fn check(&self) -> Result<(), (&'static str, String)> {
        let n = self.name.trim();
        if n.is_empty() || n.chars().count() > 80 || n != self.name {
            return Err(("name", "the share name has 1 to 80 characters, no spaces around".into()));
        }
        if n.chars().any(|c| c.is_control() || "[]\\/:*?\"<>|%;,=+".contains(c)) {
            return Err(("name", "the share name cannot hold [ ] \\ / : * ? \" < > | % ; , = +".into()));
        }
        if ["global", "homes", "printers", "print$", "ipc$"].contains(&n.to_ascii_lowercase().as_str()) {
            return Err(("name", format!("{n} is a name Samba keeps for itself")));
        }
        if self.access.len() > 64 {
            return Err(("access", "at most 64 users and groups".into()));
        }
        for a in &self.access {
            let w = a.strip_prefix('@').unwrap_or(a);
            let ok = !w.is_empty()
                && w.len() <= 64
                && w.chars().next().is_some_and(|c| c.is_ascii_lowercase() || c == '_')
                && w.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '_' | '-' | '.'));
            if !ok {
                return Err(("access", format!("{a:?} is not a user or @group name")));
            }
            // administrators only: their groups (users are checked by rynasd)
            if a.starts_with('@') && !crate::ADMIN_GROUPS.contains(&w) {
                return Err(("access", format!("{a}: only the administrators' groups (@{}) may open this share", crate::ADMIN_GROUPS.join(", @"))));
            }
        }
        Ok(())
    }
}

/// `GET /api/v1/backup/restic/versions-share`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VersionsShareView {
    pub settings: VersionsShare,
    /// FUSE is there (`/dev/fuse`, the kernel's `fuse` filesystem) and Samba is installed.
    pub available: bool,
    /// Why not, when not.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Mounted now (a client opened it in the last minutes).
    #[serde(default)]
    pub mounted: bool,
    /// The administrators who may be given access.
    #[serde(default)]
    pub administrators: Vec<String>,
}

/// `POST /api/v1/files/backups/restore` → 202 [`crate::TaskStarted`] (task `backup.restore`,
/// followed with `GET /api/v1/files/versions/task?id=`): items of one version of the file
/// manager's "Backups" restored into a folder of a shared folder.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileBackupRestore {
    /// `/@versions/<job>/<version>/<source>/…`, all in one folder of one version.
    pub paths: Vec<String>,
    /// A folder of a shared folder the user may write.
    pub dest: String,
    #[serde(default = "keep_both")]
    pub conflict: RestoreConflict,
}

fn keep_both() -> RestoreConflict {
    RestoreConflict::KeepBoth
}

/// `POST /api/v1/backup/restic/jobs` and `PUT …/jobs/{name}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackupJobRequest {
    pub job: BackupJob,
    #[serde(default)]
    pub secrets: DestinationSecrets,
    /// The repository password: empty generates one (only when creating). A job that points
    /// at an existing repository must give its password.
    #[serde(default)]
    pub repository_password: String,
    #[serde(default)]
    pub schedule: Option<TaskTrigger>,
    #[serde(default)]
    pub enabled: Option<bool>,
    #[serde(default)]
    pub notify: Option<NotifyPolicy>,
}

/// Answer of a create: the job, and the generated repository password, shown once.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackupJobCreated {
    pub view: BackupJobView,
    /// Only when rynas generated it: the user must save it now.
    #[serde(default)]
    pub repository_password: Option<String>,
}

/// State of a job kept by rynasd after each run (`<state>/backup/<name>.json`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct BackupStatus {
    #[serde(default)]
    pub last_ok_ms: Option<u64>,
    #[serde(default)]
    pub last_error: Option<String>,
    #[serde(default)]
    pub last_end_ms: Option<u64>,
    /// Snapshots of this job in the repository after the last run.
    #[serde(default)]
    pub snapshots: u32,
    /// Size of the repository (all its files) after the last run.
    #[serde(default)]
    pub repository_bytes: Option<u64>,
    /// Data read from the sources by the last backup.
    #[serde(default)]
    pub source_bytes: Option<u64>,
    /// New data the last backup added (after dedup, before compression).
    #[serde(default)]
    pub added_bytes: Option<u64>,
    #[serde(default)]
    pub last_prune_ms: Option<u64>,
    #[serde(default)]
    pub last_check_ms: Option<u64>,
    /// `true`: the last check found no error.
    #[serde(default)]
    pub last_check_ok: Option<bool>,
    /// Next slice of the rotating read-data check (1..=12).
    #[serde(default)]
    pub check_slice: u32,
    /// Warnings of the last run (nested subvolumes, an unpinned host key…).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub last_warnings: Vec<String>,
    /// The last run was cut short by a stop of rynasd, which put the system back at its next
    /// start: `last_error` then says so in English, this flag says it to the interface.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub interrupted: bool,
    /// What a run in progress changed on the system, written before each change: what
    /// rynasd puts back at its next start when it stopped in the middle of a run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run: Option<RunState>,
    /// The rotating data verification (B1).
    #[serde(default)]
    pub verify: VerifyState,
    /// Set by a check that found errors: only restores until acknowledged (B1).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restore_only: Option<RestoreOnly>,
    /// The last run's statistics and alerts (B1; the history is `<job>.runs.json`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_run_stats: Option<RunStats>,
    /// B3 (package B): the destination's latest space measurement (history in
    /// `<job>.space.json`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub space: Option<SpaceSample>,
    /// B3 (package C): the last job definition written into the repository.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub definition: Option<DefinitionState>,
    /// B3 (package D): re-created from a definition; runs wait for a confirmation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub adopted: Option<Adoption>,
    /// B6: the recovery kit last shown, the last change of rynas' own password.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recovery: Option<RecoveryState>,
    /// B6 (part 3): the last restore test.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restore_test: Option<RestoreTestResult>,
    /// The newest version misses files that could not be read: no version expires until a
    /// run reads everything again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retention_hold: Option<RetentionHold>,
    /// When the retention last ran before a run, because the destination was full: once
    /// after each good run, not at every refused one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retention_early_ms: Option<u64>,
}

/// The retention on hold ([`BackupStatus::retention_hold`]): the older versions may be the
/// only ones that still have the files the newest one misses.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct RetentionHold {
    /// The first of the incomplete runs in a row.
    pub since_ms: u64,
    /// Files and folders the last run could not read.
    #[serde(default)]
    pub count: u64,
    /// One of them, with its cause.
    #[serde(default)]
    pub first: String,
    /// Versions the rules would have removed by now.
    #[serde(default)]
    pub waiting: u32,
}

/// The system changes of a run in progress ([`BackupStatus::run`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct RunState {
    #[serde(default)]
    pub started_ms: u64,
    /// The worker unit of the backup step (`rynas-backup-<job>-…`).
    #[serde(default)]
    pub unit: Option<String>,
    /// Docker containers stopped by this run, in the order to start them again.
    #[serde(default)]
    pub stopped_containers: Vec<String>,
    /// Temporary read-only snapshots (`<parent>/.rynas-backup/<job>-<n>`).
    #[serde(default)]
    pub temp_snapshots: Vec<String>,
    /// B2: the staging folders of the apps' manifests and database dumps
    /// (`<volume>/.rynas-backup/apps-<job>/<stack>`), removed at the next start.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub app_staging: Vec<String>,
    /// B2: the apps whose `before_backup` hooks began, with only their `after_backup` hooks
    /// with `always` (recorded before the first before-hook, cleared once the after-hooks
    /// ran): a run cut short by a rynasd stop still owes them, run at the next start.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub owed_hooks: Vec<AppBackup>,
}

/// A job as the session user sees it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackupJobView {
    /// Without `sealed`.
    pub job: BackupJob,
    pub task_id: String,
    #[serde(default)]
    pub schedule: Option<TaskTrigger>,
    pub enabled: bool,
    #[serde(default)]
    pub notify: Option<NotifyPolicy>,
    #[serde(default)]
    pub pending: Option<PendingOp>,
    #[serde(default)]
    pub status: BackupStatus,
    #[serde(default)]
    pub next_run_ms: Option<u64>,
    #[serde(default)]
    pub last_run: Option<TaskRun>,
    /// A backup task of this job is running (its UPID).
    #[serde(default)]
    pub running_task: Option<String>,
    /// Secrets stored for the destination (to say "stored, leave empty to keep").
    #[serde(default)]
    pub has_destination_secret: bool,
    #[serde(default)]
    pub has_rclone_config: bool,
    /// The values the job uses: the global defaults with its overrides (B1), so the editor
    /// shows inherited / overridden.
    #[serde(default)]
    pub effective: BackupDefaults,
    /// Coverage of the rotating data verification (`None`: not rotating).
    #[serde(default)]
    pub coverage: Option<VerifyCoverage>,
    /// B3 (package A): the cloud drive of an rclone destination (from the `type` of its
    /// sealed configuration), `None` for other rclone backends and other destinations.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cloud_provider: Option<CloudProviderId>,
    /// Issue #114: the bound drive of a job whose source is a removable drive.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub drive: Option<DriveView>,
}

/// `POST /api/v1/backup/restic/test`: can rynas reach the destination with these settings?
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TestRequest {
    pub destination: Destination,
    #[serde(default)]
    pub secrets: DestinationSecrets,
    /// An existing job whose stored secrets fill the empty fields (and its SSH key).
    #[serde(default)]
    pub job: Option<String>,
    /// To tell whether an existing repository opens with it.
    #[serde(default)]
    pub repository_password: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TestOutcome {
    /// Reachable, no repository yet: the first run creates it.
    Empty,
    /// A repository is there and the password opens it.
    Opens,
    /// A repository is there; the password was not given or is wrong.
    Locked,
    /// Not reachable (the message says why).
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TestResult {
    pub outcome: TestOutcome,
    #[serde(default)]
    pub message: String,
    #[serde(default)]
    pub snapshots: Option<u32>,
    /// Fingerprints of the keys seen in an SFTP test. An empty string means fingerprinting failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_key_fingerprints: Option<String>,
}

/// `POST /api/v1/backup/restic/ssh-key`: a new key pair for an SFTP destination.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SshKeyCreated {
    /// To paste into the server's `~/.ssh/authorized_keys`.
    pub public_key: String,
    /// A handle for the job request (the private key stays in rynasd).
    pub key_id: String,
}

/// A snapshot in a repository.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct SnapshotEntry {
    /// Full id (64 hex); lists show the first 8.
    pub id: String,
    pub time_ms: u64,
    pub hostname: String,
    pub paths: Vec<String>,
    pub tags: Vec<String>,
    #[serde(default)]
    pub files: Option<u64>,
    #[serde(default)]
    pub bytes: Option<u64>,
    #[serde(default)]
    pub added_bytes: Option<u64>,
    /// rustic's summary of the backup that wrote it (B1 run statistics).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<SnapshotSummary>,
    /// The snapshot file itself forbids deleting it now (rustic's delete protection: never,
    /// or not before a time still in the future). Retention keeps it as protected.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub delete_protected: bool,
}

/// One entry of a snapshot folder.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct NodeEntry {
    pub name: String,
    /// Path inside the snapshot (`/volume1/docs/a.txt`).
    pub path: String,
    pub dir: bool,
    #[serde(default)]
    pub size: u64,
    #[serde(default)]
    pub mtime_ms: Option<u64>,
    /// Neither a folder nor a regular file (a symbolic link, a device…): restorable, not
    /// downloadable on its own (B6 part 2).
    #[serde(default)]
    pub special: bool,
    /// Browsing backups (File "Backups"): the owner, group, permission bits and access ACL
    /// as backed up, which decide whether a user may read an item that is no longer on the
    /// NAS ([`crate::backup_browse::may`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uid: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gid: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acl: Option<Vec<crate::backup_browse::AclEntry>>,
}

/// Where a restore writes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RestoreTarget {
    /// Back where it was: existing files with other contents are replaced.
    Original,
    /// Into this folder (created when missing): each path with its own name directly inside
    /// it, or below it with the snapshot's whole path when [`RestoreRequest::keep_paths`].
    Folder { path: String },
}

/// `POST /api/v1/backup/restic/jobs/{name}/restore`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RestoreRequest {
    pub snapshot: String,
    /// Paths inside the snapshot (files or folders); empty: everything.
    #[serde(default)]
    pub paths: Vec<String>,
    pub target: RestoreTarget,
    /// B6: what happens to a file already at the destination (default: replaced, as before).
    #[serde(default)]
    pub conflict: RestoreConflict,
    /// Into a folder: below it with the snapshot's whole path (`/volume1/restore` +
    /// `/volume1/docs/a` → `/volume1/restore/volume1/docs/a`, the default and the
    /// behaviour before B6); `false`: each path directly inside it with its own name
    /// (`/volume1/restore/a`); when two have the same name, all of them with their path from
    /// the folder they share. Ignored for the original place.
    #[serde(default = "yes")]
    pub keep_paths: bool,
}

/// `POST /api/v1/backup/restic/jobs/{name}/check`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct CheckRequest {
    /// Share of the data read back (0: structure only, 100: everything).
    #[serde(default)]
    pub read_percent: u8,
    /// Continue the job's rotating verification instead (B1): the next slices, as the
    /// scheduled check does; `read_percent` is then ignored.
    #[serde(default)]
    pub rotate: bool,
    /// Stop reading data after this long: `None` (absent) the job's own limit, `Some(0)` no
    /// limit (read until done). Bounds the rotating verification and a `read_percent` read
    /// alike (the latter then reports the slices it covered before the limit).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub time_limit_s: Option<u32>,
}

// ---- B1: versions you can trust (docs/backup/plan.md "B1 API") ----
//
// Ownership (docs/backup/b1-work-packages.md): the types below are the contract of every B1
// package; a package adds fields only as `#[serde(default)]` and tells the others.

/// How a job's versions are thinned ([`Retention::mode`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum RetentionMode {
    /// The calendar rules (`last`, `hourly` … `yearly`): the latest version of each period
    /// is kept for that many periods, in the NAS' local time (restic's `forget`).
    #[default]
    Rules,
    /// The thinning preset: the latest version of each hour for 24 hours, of each day up to
    /// 28 days, of each week after that. Nothing is removed while the versions are at most
    /// [`Retention::max_versions`]; above it the versions outside the preset go first, then
    /// the oldest.
    Thinning,
    /// Every version is kept; only the cap removes, oldest first.
    All,
}

/// The tag of a protected version: retention never removes it (restic: `forget --keep-tag
/// rynas-protected` keeps it too). A tag, not rustic's delete protection, so that restic
/// keeps and honours it ([`SnapshotEntry::is_protected`]).
pub const PROTECTED_TAG: &str = "rynas-protected";
/// Prefix of the tag holding a version's label (`rynas-label:before upgrade`).
pub const LABEL_TAG_PREFIX: &str = "rynas-label:";
/// Longest label, in characters (no comma: restic's tag lists are comma-separated).
pub const LABEL_MAX: usize = 64;

impl SnapshotEntry {
    /// Retention never removes it ([`PROTECTED_TAG`]).
    pub fn is_protected(&self) -> bool {
        self.tags.iter().any(|t| t == PROTECTED_TAG)
    }

    /// Retention must keep it: protected by rynas ([`Self::is_protected`]) or by the
    /// snapshot file's own delete protection ([`Self::delete_protected`]).
    pub fn is_held(&self) -> bool {
        self.is_protected() || self.delete_protected
    }

    /// The version's label, when it has one ([`LABEL_TAG_PREFIX`]).
    pub fn label(&self) -> Option<&str> {
        self.tags
            .iter()
            .find_map(|t| t.strip_prefix(LABEL_TAG_PREFIX))
            .filter(|l| !l.is_empty())
    }
}

/// Whether a label can be stored as a tag: 1..=[`LABEL_MAX`] characters, no comma, no
/// control character, not only spaces.
pub fn valid_label(label: &str) -> bool {
    let n = label.chars().count();
    (1..=LABEL_MAX).contains(&n)
        && !label.trim().is_empty()
        && !label.chars().any(|c| c == ',' || c.is_control())
}

/// What happened to a source's files in one backup: rustic's snapshot summary
/// (restic's `summary`), as the worker reads it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct SnapshotSummary {
    #[serde(default)]
    pub files_new: u64,
    #[serde(default)]
    pub files_changed: u64,
    #[serde(default)]
    pub files_unmodified: u64,
    #[serde(default)]
    pub dirs_new: u64,
    #[serde(default)]
    pub dirs_changed: u64,
    #[serde(default)]
    pub dirs_unmodified: u64,
    /// New data (after dedup, before compression).
    #[serde(default)]
    pub data_added_bytes: u64,
    /// New data as stored (compressed).
    #[serde(default)]
    pub data_added_packed_bytes: u64,
    #[serde(default)]
    pub total_files: u64,
    #[serde(default)]
    pub total_bytes: u64,
    #[serde(default)]
    pub backup_start_ms: u64,
    #[serde(default)]
    pub backup_end_ms: u64,
}

/// A rule of a [`Retention`], to say which one keeps a version or which one does nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RetentionRule {
    Last,
    Hourly,
    Daily,
    Weekly,
    Monthly,
    Yearly,
    /// The thinning preset's hourly tier (24 hours).
    ThinHourly,
    /// The thinning preset's daily tier (up to 28 days).
    ThinDaily,
    /// The thinning preset's weekly tier (after 28 days).
    ThinWeekly,
    MaxVersions,
    MinVersions,
}

/// Why a version stays.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "rule", rename_all = "snake_case")]
pub enum KeepReason {
    /// A rule keeps it.
    Rule(RetentionRule),
    /// Protected ([`PROTECTED_TAG`]): never removed, not counted by the cap.
    Protected,
    /// The newest version of its source: never removed (floor).
    Newest,
    /// Kept by [`Retention::min_versions`] (floor).
    MinVersions,
    /// Dated in the future (a clock that was wrong): never removed.
    Future,
    /// [`RetentionMode::All`], or the thinning preset under its cap.
    UnderCap,
}

/// Why a version goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RemoveReason {
    /// No rule keeps it.
    NoRule,
    /// Above [`Retention::max_versions`].
    OverCap,
}

/// One version in a retention plan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct VersionDecision {
    /// A real version, or a simulated one (`id` empty, `time_ms` set).
    pub snapshot: SnapshotEntry,
    pub keep: bool,
    /// Every reason that keeps it (empty when removed).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reasons: Vec<KeepReason>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub removed_by: Option<RemoveReason>,
}

/// A rule that the plan shows as doing nothing or as fighting another.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuleWarningKind {
    /// Its period is shorter than the time between two runs: it keeps nothing more than
    /// the next longer rule (an hourly rule with a daily schedule).
    ShorterThanSchedule,
    /// It keeps no version that another rule does not keep already.
    NoEffect,
    /// The cap is below the floor ([`Retention::min_versions`]): the floor wins.
    CapBelowFloor,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuleWarning {
    pub rule: RetentionRule,
    pub kind: RuleWarningKind,
}

/// A retention plan: real versions (preview of the next forget) or simulated ones.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct RetentionTimeline {
    /// Newest first; every source of the job (`snapshot.paths` tells them apart).
    pub versions: Vec<VersionDecision>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<RuleWarning>,
    #[serde(default)]
    pub kept: u32,
    #[serde(default)]
    pub removed: u32,
    /// The oldest version kept (the oldest restore point).
    #[serde(default)]
    pub oldest_kept_ms: Option<u64>,
    /// The moment the plan was made for.
    #[serde(default)]
    pub now_ms: u64,
    /// The versions are made up by the simulator.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub simulated: bool,
}

/// The simulator's made-up history: one version every `interval_s` for `days` days up to
/// now.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RetentionSimulation {
    pub interval_s: u64,
    /// 1..=[`SIMULATION_MAX_DAYS`].
    pub days: u32,
}

/// Longest simulated history.
pub const SIMULATION_MAX_DAYS: u32 = 3660;

/// `POST /api/v1/backup/restic/plan/retention` (no side effects): what these rules keep.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RetentionPlanRequest {
    /// The rules being edited (not saved yet).
    pub retention: Retention,
    /// A saved job: its real versions are planned (this NAS' snapshots of the job).
    #[serde(default)]
    pub job: Option<String>,
    /// Simulated versions instead of (or without) a job.
    #[serde(default)]
    pub simulate: Option<RetentionSimulation>,
    /// Time between two runs of the schedule (the editor derives it), to flag rules that do
    /// nothing ([`RuleWarningKind::ShorterThanSchedule`]).
    #[serde(default)]
    pub schedule_interval_s: Option<u64>,
}

/// `POST /api/v1/backup/restic/jobs/{name}/snapshots/{id}/tags`: protect / label a version
/// (a task: the repository is written; the version's id changes, restic rewrites the
/// snapshot file). `None`: unchanged; `label: Some("")` removes the label.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct SnapshotTagsRequest {
    #[serde(default)]
    pub protected: Option<bool>,
    #[serde(default)]
    pub label: Option<String>,
}

/// Slices of the rotating data verification: the pack id space cut in this many parts
/// (restic's `--read-data-subset n/m` with m = 256).
pub const VERIFY_SLICES: u32 = 256;

/// The persisted state of the rotating data verification ([`BackupStatus::verify`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct VerifyState {
    /// The next slice to read (0-based, below [`VERIFY_SLICES`]).
    #[serde(default)]
    pub next_slice: u32,
    /// When each slice was last read without error (index = slice; 0: never). Empty until
    /// the first rotating verification.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub slice_read_ms: Vec<u64>,
    /// When the last full pass over every slice ended.
    #[serde(default)]
    pub last_full_pass_ms: Option<u64>,
    /// The last verification: slices read, data read, how long, whether the time limit
    /// stopped it.
    #[serde(default)]
    pub last_slices: u32,
    #[serde(default)]
    pub last_read_bytes: u64,
    #[serde(default)]
    pub last_duration_s: u64,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub last_stopped_at_limit: bool,
}

/// Coverage of the data verification for the view: "100 % read in the last N months".
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct VerifyCoverage {
    /// The window ([`Maintenance::verify_months`]).
    pub window_months: u32,
    /// Slices read without error inside the window, of `total_slices`.
    pub slices_read: u32,
    pub total_slices: u32,
    /// When the least recently read of the slices read so far was read (`None`: no slice
    /// read yet). Whether every slice was read: `slices_read == total_slices`.
    #[serde(default)]
    pub oldest_read_ms: Option<u64>,
    /// What the scheduled checks read back with the saved settings (`None` before the
    /// repository size is known); the interface shows it for a destination that may charge
    /// for it ([`Destination::paid_egress`]), and while editing computes it again with
    /// [`Maintenance::check_read_bytes`]. Added by package B.
    #[serde(default)]
    pub read_estimate: Option<CheckReadEstimate>,
}

/// What put a job in restore-only.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RestoreOnlyCause {
    /// A scheduled or manual check found errors.
    Check,
    /// The rotating data verification found errors.
    Verify,
}

/// A job whose repository check found errors: no backup, prune or forget runs until an
/// administrator acknowledges (`POST …/jobs/{name}/acknowledge`); restores, browsing and
/// checks still work ([`BackupStatus::restore_only`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RestoreOnly {
    pub since_ms: u64,
    pub cause: RestoreOnlyCause,
    /// The errors found (at most 50, English, redacted).
    #[serde(default)]
    pub errors: Vec<String>,
}

/// An alert raised by a run ([`RunStats::alerts`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AlertKind {
    /// The run added more than [`AlertSettings::growth_bytes`].
    Growth,
    /// New + changed + removed files above [`AlertSettings::change_pct`] of the previous
    /// version's files.
    FileChanges,
    /// The run added far more than usual ([`AlertSettings::spike_factor`] × the learned
    /// baseline): mass encryption, a wrong mount.
    ChangeSpike,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackupAlert {
    pub kind: AlertKind,
    /// What was measured (bytes, or files) and the threshold it passed.
    pub value: u64,
    pub threshold: u64,
    /// `value` and `threshold` count files (file changes, a change spike by files), not
    /// bytes (B1, package D).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub files: bool,
}

/// One run of a job (`<state>/backup/<job>.runs.json`, newest first, at most
/// [`RUN_HISTORY_MAX`]): the per-run statistics and the alerts' learned baseline.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct RunStats {
    pub started_ms: u64,
    #[serde(default)]
    pub ended_ms: u64,
    pub ok: bool,
    /// The attempt of the scheduler run (1: first; more after automatic retries).
    #[serde(default)]
    pub attempt: u32,
    #[serde(default)]
    pub files_new: u64,
    #[serde(default)]
    pub files_changed: u64,
    /// The previous version's files that are gone (its total − changed − unmodified).
    #[serde(default)]
    pub files_removed: u64,
    #[serde(default)]
    pub files_total: u64,
    #[serde(default)]
    pub bytes_added: u64,
    #[serde(default)]
    pub bytes_added_packed: u64,
    #[serde(default)]
    pub bytes_total: u64,
    /// The versions this run wrote (one per source).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub snapshots: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub alerts: Vec<BackupAlert>,
    /// Redacted English error of a failed run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Runs kept in a job's history.
pub const RUN_HISTORY_MAX: usize = 200;

/// How a file or folder differs between two versions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChangeKind {
    Added,
    Removed,
    /// Other contents.
    Changed,
    /// Same contents, other metadata (mode, owner, times).
    Metadata,
    /// A file became a folder or the other way round.
    TypeChanged,
}

/// One line of a change list.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiffEntry {
    /// Path inside the snapshot (`/volume1/docs/a.txt`).
    pub path: String,
    pub kind: ChangeKind,
    #[serde(default)]
    pub dir: bool,
    #[serde(default)]
    pub size_before: Option<u64>,
    #[serde(default)]
    pub size_after: Option<u64>,
    #[serde(default)]
    pub mtime_ms: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct DiffSummary {
    #[serde(default)]
    pub added: u64,
    #[serde(default)]
    pub removed: u64,
    #[serde(default)]
    pub changed: u64,
    #[serde(default)]
    pub metadata: u64,
    #[serde(default)]
    pub bytes_added: u64,
    #[serde(default)]
    pub bytes_removed: u64,
}

/// `GET /api/v1/backup/restic/jobs/{name}/diff?to=&from=&limit=`: the change list between
/// two versions (`from` omitted: the previous version of the same source).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct SnapshotDiff {
    pub from: String,
    pub to: String,
    /// Sorted by path folder by folder (a folder before its contents); at most `limit`
    /// (the CSV has every line). `truncated`: more follow, the next page starts `after` the
    /// last path.
    pub entries: Vec<DiffEntry>,
    pub summary: DiffSummary,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub truncated: bool,
}

/// Default and largest `limit` of a JSON change list.
pub const DIFF_LIMIT_DEFAULT: u32 = 1000;
pub const DIFF_LIMIT_MAX: u32 = 10_000;

/// Alert thresholds: global defaults ([`BackupDefaults::alerts`]), each overridable per job
/// ([`JobOverrides`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct AlertSettings {
    /// A run adding more than this (0: off). Default 500 MB.
    #[serde(default = "default_growth_bytes")]
    pub growth_bytes: u64,
    /// New + changed + removed files above this share of the previous version's files, in
    /// whole percent (0: off). Default 50.
    #[serde(default = "default_change_pct")]
    pub change_pct: u32,
    /// A run adding more than this many times the learned baseline (the median of the last
    /// successful runs) (0: off). Default 10.
    #[serde(default = "default_spike_factor")]
    pub spike_factor: u32,
    /// Successful runs needed before the baseline is trusted. Default 5.
    #[serde(default = "default_baseline_runs")]
    pub baseline_runs: u32,
}

fn default_growth_bytes() -> u64 {
    500_000_000
}
fn default_change_pct() -> u32 {
    50
}
fn default_spike_factor() -> u32 {
    10
}
fn default_baseline_runs() -> u32 {
    5
}

impl Default for AlertSettings {
    fn default() -> Self {
        AlertSettings {
            growth_bytes: default_growth_bytes(),
            change_pct: default_change_pct(),
            spike_factor: default_spike_factor(),
            baseline_runs: default_baseline_runs(),
        }
    }
}

/// Global defaults of every job (`backup` key, [`BackupConfig::defaults`];
/// `GET`/`PUT /api/v1/backup/restic/defaults`). B7 adds the other defaults here.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackupDefaults {
    #[serde(default)]
    pub alerts: AlertSettings,
    /// Automatic retry of a failed run (the scheduler's gate): attempts are the cap.
    #[serde(default = "default_retry")]
    pub retry: Retry,
    /// B3 (package B): the destination's free-space rules.
    #[serde(default)]
    pub space: SpaceSettings,
}

fn default_retry() -> Retry {
    Retry::TRANSFER
}

impl Default for BackupDefaults {
    fn default() -> Self {
        BackupDefaults {
            alerts: AlertSettings::default(),
            retry: default_retry(),
            space: SpaceSettings::default(),
        }
    }
}

/// A job's own values; `None`: the global default ([`BackupDefaults`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct JobOverrides {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub growth_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub change_pct: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spike_factor: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub baseline_runs: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry: Option<Retry>,
    /// B3 (package B): [`SpaceSettings`] per job.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub check_space: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_free_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub low_free_pct: Option<u32>,
}

impl JobOverrides {
    pub fn is_empty(&self) -> bool {
        *self == JobOverrides::default()
    }
}

impl BackupDefaults {
    /// The values a job uses: its overrides over these defaults.
    pub fn with(&self, o: &JobOverrides) -> BackupDefaults {
        BackupDefaults {
            alerts: AlertSettings {
                growth_bytes: o.growth_bytes.unwrap_or(self.alerts.growth_bytes),
                change_pct: o.change_pct.unwrap_or(self.alerts.change_pct),
                spike_factor: o.spike_factor.unwrap_or(self.alerts.spike_factor),
                baseline_runs: o.baseline_runs.unwrap_or(self.alerts.baseline_runs),
            },
            retry: o.retry.unwrap_or(self.retry),
            space: SpaceSettings {
                check_before_run: o.check_space.unwrap_or(self.space.check_before_run),
                min_free_bytes: o.min_free_bytes.unwrap_or(self.space.min_free_bytes),
                low_free_pct: o.low_free_pct.unwrap_or(self.space.low_free_pct),
            },
        }
    }
}

// ---- B2: apps and settings (docs/backup/plan.md "B2 API") ----

// Ownership (docs/backup/b2-work-packages.md): the types below are the contract of every B2
// package; a package adds fields only as `#[serde(default)]` and tells the others.

/// Prefix of the path a run records an app's manifest and dumps under, in its own version
/// of the run: `/rynas-apps/<stack>` holds [`APP_MANIFEST`] and `dumps/…`.
pub const APP_ROOT: &str = "/rynas-apps";
/// The manifest file of an app's version ([`AppManifest`]), below `/rynas-apps/<stack>/`.
pub const APP_MANIFEST: &str = "app.json";
/// Format of [`AppManifest`]; a restore refuses a newer one.
pub const APP_FORMAT: u32 = 1;
/// Tag every version of one run carries (`rynas-run:<started_ms>`): an app's versions of
/// one run (its manifest, stack folder, outside folders, named volumes) are found by it.
pub const RUN_TAG_PREFIX: &str = "rynas-run:";
/// Default time limit of a hook, and the highest accepted.
pub const HOOK_TIMEOUT_DEFAULT_S: u32 = 300;
pub const HOOK_TIMEOUT_MAX_S: u32 = 3600;
/// Most hooks and dumps of one app.
pub const APP_HOOKS_MAX: usize = 16;
pub const APP_DUMPS_MAX: usize = 16;
/// Where a configuration source sits in its version: the `.rynasbak` of the run.
pub const CONFIG_ARCHIVE_PATH: &str = "/rynas-config/rynas.rynasbak";
/// Largest `.rynasbak` accepted by `POST /api/v1/backup/config/import`.
pub const CONFIG_UPLOAD_MAX: u64 = 64 << 20;
/// How long an uploaded `.rynasbak` waits for its import (then it is deleted).
pub const CONFIG_UPLOAD_TTL_S: u64 = 3600;

/// The run tag of a run started at `started_ms` ([`RUN_TAG_PREFIX`]).
pub fn run_tag(started_ms: u64) -> String {
    format!("{RUN_TAG_PREFIX}{started_ms}")
}

/// The path an app's manifest and dumps are recorded under (`/rynas-apps/<stack>`).
pub fn app_path(stack: &str) -> String {
    format!("{APP_ROOT}/{stack}")
}

/// How an app is kept consistent while its data is read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum AppMode {
    /// The app keeps running; its folders are read from read-only btrfs snapshots taken at
    /// the same moment (crash-consistent, as after a power cut). Dumps, when set, run first.
    #[default]
    KeepRunning,
    /// The database dumps run first (consistent copies while the app runs), then the folders
    /// as in `keep_running`; a restore can load the dumps instead of the database files.
    DumpFirst,
    /// The stack is stopped (dumps, when set, run before), its folders frozen in snapshots,
    /// then it starts again at once (without snapshots: after the backup).
    Stop,
}

/// A database engine a dump preset knows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DbEngine {
    /// `pg_dump -Fc` per database (or `pg_dumpall`) inside the service's container, plus
    /// `pg_dumpall --globals-only` (roles).
    Postgres,
    /// `mariadb-dump --single-transaction --routines --events` inside the container (the
    /// `mysqldump` of older images when `mariadb-dump` is missing).
    Mariadb,
    /// The SQLite online backup of a database file in one of the service's folders, made by
    /// rynasd on the host (the image needs no sqlite3), WAL included.
    Sqlite,
}

/// A database dump preset of an app.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DbDump {
    pub engine: DbEngine,
    /// The compose service running the database; for SQLite the service whose folder holds
    /// the file.
    pub service: String,
    /// Databases dumped; empty: all of them (one file each, plus the roles for PostgreSQL).
    /// Ignored for SQLite.
    #[serde(default)]
    pub databases: Vec<String>,
    /// The database user the dump runs as; empty: the image's own (`POSTGRES_USER`,
    /// `root`).
    #[serde(default)]
    pub user: String,
    /// The name of the container's environment variable holding that user's password
    /// (`POSTGRES_PASSWORD`, `MARIADB_ROOT_PASSWORD`); never the password itself. Empty: none
    /// (a local socket that trusts the user).
    #[serde(default)]
    pub password_env: String,
    /// SQLite: the database file as the container sees it (`/config/app.db`), mapped to the
    /// host through the service's folders.
    #[serde(default)]
    pub path: String,
}

/// When a hook runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HookPoint {
    /// Before the app's dumps and stop.
    BeforeBackup,
    /// After the backup of the run (its condition says whether only after a success); runs
    /// only when the app's `before_backup` hooks ran.
    AfterBackup,
    /// After a restore of the app started it again.
    AfterRestore,
}

/// What a hook's failure does.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum HookMode {
    /// Must succeed: a failure (or its time limit) fails the run; the app is started again.
    #[default]
    Essential,
    /// A failure is a warning of the run.
    Optional,
    /// Started and not waited for (its result is logged when it ends, within its time
    /// limit).
    Async,
}

/// Whether an `after_*` hook runs after a failed run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum HookCondition {
    /// Only after a successful run.
    #[default]
    SuccessOnly,
    /// After every run that reached the hook's point, failed ones included.
    Always,
}

/// A command run inside one of the app's containers (`docker exec`, no shell unless the
/// command starts one). Environment: `RYNAS_HOOK` (the point), `RYNAS_JOB`, `RYNAS_STACK`,
/// `RYNAS_RESULT` (`ok` | `failed`, after-hooks only).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppHook {
    pub point: HookPoint,
    /// The compose service whose running container runs the command.
    pub service: String,
    /// The command and its arguments (1 to 64, each ≤ 1024 bytes).
    pub command: Vec<String>,
    #[serde(default)]
    pub mode: HookMode,
    /// For `after_*` points; ignored before.
    #[serde(default)]
    pub condition: HookCondition,
    /// 1 to [`HOOK_TIMEOUT_MAX_S`]; default [`HOOK_TIMEOUT_DEFAULT_S`].
    #[serde(default = "default_hook_timeout")]
    pub timeout_s: u32,
}

fn default_hook_timeout() -> u32 {
    HOOK_TIMEOUT_DEFAULT_S
}

/// One app of a job ([`BackupSource::App`]): what is read and how it is kept consistent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppBackup {
    /// The compose project (stack) name: its folder `/<vol>/docker/stacks/<stack>`.
    pub stack: String,
    #[serde(default)]
    pub mode: AppMode,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dumps: Vec<DbDump>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hooks: Vec<AppHook>,
    /// The stack's named Docker volumes too (default on).
    #[serde(default = "yes")]
    pub named_volumes: bool,
    /// The stack's folders outside its stack folder (an SSD volume) too (default on). Shared
    /// folders mapped into the app are never included: they are backed up as shares.
    #[serde(default = "yes")]
    pub outside_folders: bool,
    /// Glob patterns left out of the app's folders (on top of the job's), e.g. caches.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub excludes: Vec<String>,
}

impl AppBackup {
    /// An app with the defaults (keep running, named volumes and outside folders included).
    pub fn new(stack: impl Into<String>) -> Self {
        Self {
            stack: stack.into(),
            mode: AppMode::KeepRunning,
            dumps: Vec::new(),
            hooks: Vec::new(),
            named_volumes: true,
            outside_folders: true,
            excludes: Vec::new(),
        }
    }
}

/// What one folder of an app is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AppFolderRole {
    /// The stack folder (compose file, `.env`, the folders below it).
    Stack,
    /// A bind folder outside the stack folder: the services and the paths they mount it at.
    Outside {
        #[serde(default)]
        mounts: Vec<AppMount>,
    },
    /// A named Docker volume (its `_data` folder in the engine's data root).
    Volume { name: String },
}

/// Where a service mounts a folder.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppMount {
    pub service: String,
    pub target: String,
    #[serde(default)]
    pub read_only: bool,
}

/// One folder an app's backup reads (each its own version of the run).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppFolder {
    /// The real path on the NAS (the version's path).
    pub path: String,
    pub role: AppFolderRole,
}

/// Why a folder of an app is not backed up with it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SkipReason {
    /// A shared folder of the NAS (back it up as a share).
    Share,
    /// A system path (`/etc/localtime`, the Docker socket, a device).
    System,
    /// Outside folders or named volumes are turned off for the app.
    TurnedOff,
    /// A catalogue folder marked as a cache.
    Cache,
}

/// A folder left out of an app's backup, and why.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkippedFolder {
    pub path: String,
    pub reason: SkipReason,
    #[serde(default)]
    pub mounts: Vec<AppMount>,
}

/// The catalogue entry an app was installed from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CatalogRef {
    pub app: String,
    pub version: String,
}

/// One dump file of an app's version.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DumpRecord {
    pub engine: DbEngine,
    pub service: String,
    /// The database; `None`: every database of the server (or the SQLite file).
    #[serde(default)]
    pub database: Option<String>,
    /// Relative to `/rynas-apps/<stack>/` (`dumps/db/immich.pgdump`, `dumps/db/globals.sql`).
    pub file: String,
    pub bytes: u64,
    /// `pg_dump (PostgreSQL) 16.4`, `mariadb-dump … 11.4`, `SQLite 3.46`: a restore into an
    /// older server may refuse the dump.
    #[serde(default)]
    pub tool_version: String,
    /// The roles and other server-wide objects (PostgreSQL `--globals-only`), loaded first.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub globals: bool,
}

/// `/rynas-apps/<stack>/app.json` in an app's version: everything a restore on a clean NAS
/// needs to rebuild the stack (its folders are versions of the same run, [`RUN_TAG_PREFIX`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppManifest {
    /// [`APP_FORMAT`].
    pub format: u32,
    pub stack: String,
    pub created_ms: u64,
    pub hostname: String,
    pub rynas_version: String,
    /// The run's tag (`rynas-run:<started_ms>`).
    pub run_tag: String,
    /// The stack folder (`/vol1/docker/stacks/immich`) and its compose file name in it.
    pub stack_dir: String,
    pub compose_file: String,
    #[serde(default)]
    pub catalog: Option<CatalogRef>,
    /// The settings the app was backed up with.
    pub backup: AppBackup,
    pub folders: Vec<AppFolder>,
    #[serde(default)]
    pub skipped: Vec<SkippedFolder>,
    #[serde(default)]
    pub dumps: Vec<DumpRecord>,
    /// Image of each service at backup time (`postgres:16@sha256:…`): a restore pulls these.
    #[serde(default)]
    pub images: BTreeMap<String, String>,
    /// Services in the order compose starts them (dependencies first): the database
    /// services start alone first when dumps are loaded.
    #[serde(default)]
    pub start_order: Vec<String>,
    /// The named volumes of [`AppFolderRole::Volume`] by their engine name: how the compose
    /// file declares them (a restore under another name gives each its own). Empty in
    /// manifests of older rynas.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub volumes: BTreeMap<String, AppVolume>,
    /// Folders of [`AppManifest::folders`] that did not exist when the run read them: not
    /// backed up (skipped with a warning), so they have no version of the run.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub absent: Vec<String>,
}

/// How a stack's compose file declares one of its named volumes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppVolume {
    /// Its key under `volumes:` in the compose file.
    pub key: String,
    /// `external: true`: made and shared outside the stack.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub external: bool,
}

/// `GET /api/v1/backup/apps`: a stack that can be added to a job.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppCandidate {
    pub stack: String,
    /// `None`: a stack without a folder rynas knows (made by hand outside the stacks
    /// folder): its folders and volumes can be chosen as folders, not as an app.
    #[serde(default)]
    pub stack_dir: Option<String>,
    #[serde(default)]
    pub catalog: Option<CatalogRef>,
    pub services: Vec<String>,
    /// Any of its containers runs.
    pub running: bool,
    /// What a backup of it reads with [`AppCandidate::suggested`].
    pub folders: Vec<AppFolder>,
    #[serde(default)]
    pub skipped: Vec<SkippedFolder>,
    /// The settings proposed for it: the catalogue's dump presets, or the databases found
    /// in its images (PostgreSQL, MariaDB; mode `dump_first`).
    pub suggested: AppBackup,
    /// Jobs that already back it up.
    #[serde(default)]
    pub jobs: Vec<String>,
}

/// One app version of a job (`GET …/jobs/{name}/apps`): the manifest's version and the
/// versions of the same run it needs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppVersion {
    pub stack: String,
    /// The id of the manifest's version (`/rynas-apps/<stack>`): the restore's `snapshot`.
    pub snapshot: String,
    pub time_ms: u64,
    pub run_tag: String,
    /// Every folder of the manifest has its version of the same run (retention may have
    /// removed one, or the folder was missing at backup time: then only the dumps and the
    /// files still there can be restored).
    pub complete: bool,
    /// Folders whose version of the run was removed (by the versions to keep).
    #[serde(default)]
    pub missing: Vec<String>,
    /// Folders that did not exist at backup time: never backed up ([`AppManifest::absent`]).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub absent: Vec<String>,
    #[serde(default)]
    pub dumps: u32,
    #[serde(default)]
    pub bytes: Option<u64>,
}

/// Where a restore takes an app's database from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum DbRestore {
    /// The database folders as they were read (the default; crash-consistent in
    /// `keep_running`).
    #[default]
    Files,
    /// The dumps: the database folders start empty, the database services start alone, the
    /// dumps are loaded (roles first), then the rest of the stack starts.
    Dumps,
}

/// `POST …/jobs/{name}/apps/{stack}/plan` and `…/restore`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppRestoreRequest {
    /// The app version ([`AppVersion::snapshot`], a full id).
    pub snapshot: String,
    /// The volume (`vol1`) the stack and its folders go to when their original volume is
    /// not on this NAS, or to move them; `None`: the original places.
    #[serde(default)]
    pub volume: Option<String>,
    /// Restore under another stack name (next to the existing one); `None`: the same name.
    #[serde(default)]
    pub rename: Option<String>,
    #[serde(default)]
    pub database: DbRestore,
    /// Replace a stack of that name that exists: stopped, its folders kept aside
    /// (`.before-restore-<ms>`). Without it an existing stack answers 409
    /// `backup_app_exists`.
    #[serde(default)]
    pub replace: bool,
    /// Start the stack when restored (default on).
    #[serde(default = "yes")]
    pub start: bool,
}

/// One folder of an app restore: from its version to its new place.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppRestoreFolder {
    pub from: String,
    pub to: String,
    pub role: AppFolderRole,
    /// The version of the same run holding it; `None`: missing (not restored).
    #[serde(default)]
    pub snapshot: Option<String>,
    /// The folder exists there (kept aside with `replace`).
    #[serde(default)]
    pub exists: bool,
    /// Missing at backup time, never backed up (no `snapshot`, not removed by retention).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub absent: bool,
}

/// What a restore of an app would do (`…/plan`, no side effects).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppRestorePlan {
    pub stack: String,
    pub stack_dir: String,
    pub folders: Vec<AppRestoreFolder>,
    #[serde(default)]
    pub dumps: Vec<DumpRecord>,
    /// A stack of that name exists on this NAS.
    #[serde(default)]
    pub exists: bool,
    /// Docker is installed and its engine answers.
    #[serde(default)]
    pub docker_ready: bool,
    /// What stops the restore or needs a choice.
    #[serde(default)]
    pub problems: Vec<AppRestoreProblem>,
}

/// Why an app restore cannot run as asked (`detail`: English, for the log; the interface
/// shows its own text by `kind`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppRestoreProblem {
    pub kind: AppRestoreProblemKind,
    #[serde(default)]
    pub detail: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AppRestoreProblemKind {
    /// The original volume is not here: choose `volume`.
    VolumeMissing,
    /// The stack exists: `replace` or `rename`.
    Exists,
    /// Docker is not installed or not running.
    DockerMissing,
    /// A folder's version was removed: those files cannot come back.
    FolderMissing,
    /// A folder was missing at backup time and was not backed up: nothing to restore.
    FolderAbsent,
    /// `database: dumps` without dumps in this version.
    NoDumps,
    /// The manifest is from a newer rynas.
    NewerFormat,
    /// Not enough free space on the target volume for the folders.
    Space,
    /// A named volume is not the stack's own (external, or used by another stack): the
    /// restore would change another app's data.
    VolumeShared,
}

/// A setting group's caution, shown before a selective restore.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GroupCaution {
    /// Refers to disks and volumes: on another NAS they may not exist.
    OtherDisks,
    /// Holds secrets sealed with the NAS' own key: on another NAS they must be entered again.
    SealedSecrets,
    /// Network and access settings: a wrong value can cut the connection to this page.
    MayDisconnect,
}

/// One setting group of an archive ([`settings::SettingGroup`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SettingGroupView {
    pub group: settings::SettingGroup,
    /// The configuration keys of the group in the archive.
    pub keys: Vec<String>,
    /// Keys whose archived value differs from the applied one (what a restore stages).
    #[serde(default)]
    pub differs: Vec<String>,
    /// Keys no domain of this NAS knows (skipped by a restore).
    #[serde(default)]
    pub unknown: Vec<String>,
    #[serde(default)]
    pub caution: Option<GroupCaution>,
}

/// What a configuration archive holds, by setting group (`…/config/inspect`, an upload).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfigArchiveView {
    pub hostname: String,
    pub created_ms: u64,
    pub rynas_version: String,
    /// The archive has secrets (TOTP); readable only with its passphrase.
    pub has_secrets: bool,
    /// Extra state databases in it (`notify.db`: restored only from the command line).
    #[serde(default)]
    pub databases: Vec<String>,
    pub groups: Vec<SettingGroupView>,
}

/// Which settings a selective restore stages. Nothing is applied: the keys become a pending
/// changeset of the session user, applied with `/api/v1/config/apply`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ConfigSelection {
    #[serde(default)]
    pub groups: Vec<settings::SettingGroup>,
    /// Single keys on top of the groups.
    #[serde(default)]
    pub keys: Vec<String>,
    /// Write the archived TOTP secrets of users who have none here (needs the passphrase).
    #[serde(default)]
    pub restore_secrets: bool,
    /// The archive's passphrase (an upload with secrets; a job's archive uses the
    /// repository password, which rynasd has).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub passphrase: String,
}

/// `POST …/jobs/{name}/config/inspect`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfigSnapshotRequest {
    /// A version holding the configuration ([`CONFIG_ARCHIVE_PATH`]), full id or `latest`.
    pub snapshot: String,
}

/// `POST …/jobs/{name}/config/restore`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfigSnapshotRestore {
    pub snapshot: String,
    #[serde(flatten)]
    pub selection: ConfigSelection,
}

/// What a selective restore staged.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ConfigRestoreResult {
    /// Keys staged (now pending).
    pub staged: Vec<String>,
    /// Selected keys whose archived value is the applied one.
    #[serde(default)]
    pub unchanged: Vec<String>,
    /// Selected keys no domain of this NAS knows.
    #[serde(default)]
    pub skipped: Vec<String>,
    #[serde(default)]
    pub totp_restored: u32,
}

/// `POST /api/v1/backup/config/export`: the `.rynasbak` download. With a passphrase the
/// secrets go in too (and the session must have signed in recently: 403
/// `reauth_required`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ConfigExportRequest {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub passphrase: String,
}

/// Answer of `POST /api/v1/backup/config/import` (the file as the body): kept
/// [`CONFIG_UPLOAD_TTL_S`] for `POST …/import/{id}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfigUpload {
    pub id: String,
    pub expires_ms: u64,
    pub archive: ConfigArchiveView,
}

// ---- B3: destinations and re-attach (docs/backup/plan.md "B3 API") ----

// Ownership (docs/backup/b3-work-packages.md): the types below are the contract of every B3
// package; a package adds fields only as `#[serde(default)]` and tells the others.

// -- cloud drives: sign-in inside the web interface (package A) --

/// The oldest rclone the cloud sign-in runs with (Debian 13's): `rclone authorize` with
/// `--auth-no-open-browser`, and `rclone config create --non-interactive` (its JSON questions).
pub const RCLONE_MIN_VERSION: &str = "1.60.0";
/// The port rclone's sign-in listens on, on the NAS' loopback (a constant in rclone): the
/// provider sends the browser to `http://127.0.0.1:53682/?code=…` (or `localhost`), an
/// address the user copies back into rynas.
pub const RCLONE_REDIRECT_PORT: u16 = 53682;
/// How long a sign-in waits for its pasted address and answers (then rclone is stopped).
pub const CLOUD_SIGNIN_TTL_S: u64 = 900;

/// A consumer cloud drive rynas signs in to (an rclone backend with OAuth). Other rclone
/// backends stay reachable with a pasted configuration ([`DestinationSecrets::rclone_config`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CloudProviderId {
    Drive,
    Onedrive,
    Dropbox,
    Pcloud,
    Box,
}

impl CloudProviderId {
    pub const ALL: [CloudProviderId; 5] = [
        CloudProviderId::Drive,
        CloudProviderId::Onedrive,
        CloudProviderId::Dropbox,
        CloudProviderId::Pcloud,
        CloudProviderId::Box,
    ];

    /// rclone's backend type (`type = …` in the configuration section).
    pub fn rclone_type(self) -> &'static str {
        match self {
            CloudProviderId::Drive => "drive",
            CloudProviderId::Onedrive => "onedrive",
            CloudProviderId::Dropbox => "dropbox",
            CloudProviderId::Pcloud => "pcloud",
            CloudProviderId::Box => "box",
        }
    }

    pub fn from_rclone_type(t: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|p| p.rclone_type() == t)
    }

    /// The provider's own name, shown as the destination (needed for compatibility).
    pub fn display_name(self) -> &'static str {
        match self {
            CloudProviderId::Drive => "Google Drive",
            CloudProviderId::Onedrive => "OneDrive",
            CloudProviderId::Dropbox => "Dropbox",
            CloudProviderId::Pcloud => "pCloud",
            CloudProviderId::Box => "Box",
        }
    }
}

/// `GET /api/v1/backup/cloud/providers`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CloudProviders {
    /// The installed rclone's version; `None`: not installed.
    #[serde(default)]
    pub rclone_version: Option<String>,
    /// rclone is installed and at least [`RCLONE_MIN_VERSION`].
    pub supported: bool,
    pub providers: Vec<CloudProviderId>,
}

/// The user's own OAuth client (advanced): rclone's shared one is the default.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct OwnClient {
    pub client_id: String,
    /// A secret: kept in the sign-in, then in the sealed rclone configuration only.
    #[serde(default)]
    pub client_secret: String,
}

/// `POST /api/v1/backup/cloud/signin`: starts a sign-in.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CloudSignInStart {
    pub provider: CloudProviderId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub own_client: Option<OwnClient>,
    /// Google Drive: only the files and folders rynas creates (`drive.file`); `false`: the
    /// whole drive (needed for a repository another program made). Ignored by the others.
    #[serde(default = "yes")]
    pub limited_access: bool,
}

/// A question rclone asks after the sign-in (OneDrive: which drive), with its choices.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CloudQuestion {
    /// rclone's option name (`config_driveid`).
    pub name: String,
    /// rclone's help text (English).
    #[serde(default)]
    pub help: String,
    #[serde(default)]
    pub choices: Vec<CloudChoice>,
    /// Any text is accepted, not only a choice.
    #[serde(default)]
    pub free_text: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CloudChoice {
    pub value: String,
    #[serde(default)]
    pub label: String,
}

/// The signed-in account, once the configuration is complete.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CloudAccount {
    /// The section name in the sealed rclone configuration: the destination's remote is
    /// `<remote_name>:<folder>` ([`Destination::Rclone`]).
    pub remote_name: String,
    pub provider: CloudProviderId,
    /// The drive's space, when the provider says (`rclone about`).
    #[serde(default)]
    pub space: Option<SpaceSample>,
}

/// Where a sign-in is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "step", rename_all = "snake_case")]
pub enum CloudSignInStep {
    /// rclone is starting.
    Starting,
    /// Open `url` (the provider's sign-in page) in a new tab, allow, then paste the address
    /// the browser ends on ([`CloudRedirect`]).
    OpenLink { url: String },
    /// The code is being exchanged, or rclone is reading the account.
    Working,
    /// Answer with [`CloudAnswer`].
    Choose { question: CloudQuestion },
    /// Ready: name the sign-in in a job request ([`DestinationSecrets::cloud_session`]).
    Done { account: CloudAccount },
    /// `code` is an [`crate::error_codes`] code (`cloud_signin_denied`…).
    Failed { code: String, message: String },
}

/// A sign-in as the interface sees it (`GET /api/v1/backup/cloud/signin/{id}`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CloudSignIn {
    pub id: String,
    pub provider: CloudProviderId,
    pub step: CloudSignInStep,
    pub expires_ms: u64,
}

/// `POST …/signin/{id}/redirect`: the address the browser ended on after "allow"
/// (`http://127.0.0.1:53682/?code=…&state=…`, also without the scheme).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CloudRedirect {
    pub url: String,
}

/// `POST …/signin/{id}/answer`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CloudAnswer {
    pub name: String,
    pub value: String,
}

// -- destination free space (package B) --

/// How a destination's space was measured.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum SpaceSource {
    /// `statvfs` of a local folder.
    Filesystem,
    /// The SFTP server's `statvfs@openssh.com` extension.
    Sftp,
    /// The cloud drive's quota (`rclone about`).
    Cloud,
    /// The destination does not say (REST server, S3-like, B2, a server without the
    /// extension): only the repository's size is followed.
    #[default]
    Unknown,
}

/// One measurement of a destination (`<state>/backup/<job>.space.json`, newest first, at
/// most [`SPACE_HISTORY_MAX`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct SpaceSample {
    pub at_ms: u64,
    #[serde(default)]
    pub source: SpaceSource,
    #[serde(default)]
    pub total_bytes: Option<u64>,
    #[serde(default)]
    pub free_bytes: Option<u64>,
    /// The repository's size then (the job's status after its last run).
    #[serde(default)]
    pub repository_bytes: Option<u64>,
}

/// Samples kept per job (one per run and per measurement on demand).
pub const SPACE_HISTORY_MAX: usize = 400;

/// Free-space rules: global default ([`BackupDefaults::space`]), overridable per job.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpaceSettings {
    /// Measure the destination before each run and refuse to start below the need
    /// (`backup_destination_full`). Default on.
    #[serde(default = "yes")]
    pub check_before_run: bool,
    /// The least free space a run needs, whatever its estimate. Default 1 GB.
    #[serde(default = "default_min_free_bytes")]
    pub min_free_bytes: u64,
    /// Warn (`backup.destination_low`) below this share of the total, in whole percent (0:
    /// off). Default 10.
    #[serde(default = "default_low_free_pct")]
    pub low_free_pct: u32,
}

fn default_min_free_bytes() -> u64 {
    1_000_000_000
}
fn default_low_free_pct() -> u32 {
    10
}

impl Default for SpaceSettings {
    fn default() -> Self {
        SpaceSettings {
            check_before_run: true,
            min_free_bytes: default_min_free_bytes(),
            low_free_pct: default_low_free_pct(),
        }
    }
}

/// The trend of a destination, from its samples of the last [`SPACE_TREND_DAYS`] days.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct SpaceTrend {
    /// Change of the free space per day (negative: filling).
    #[serde(default)]
    pub free_per_day: Option<i64>,
    /// Growth of the repository per day.
    #[serde(default)]
    pub repository_per_day: Option<i64>,
    /// At this pace, days until the destination is full (`None`: not filling, or unknown).
    #[serde(default)]
    pub days_to_full: Option<u32>,
    /// Samples the trend is computed from (fewer than 3: no trend).
    #[serde(default)]
    pub samples: u32,
}

/// Days of samples a trend reads.
pub const SPACE_TREND_DAYS: u32 = 30;

/// `GET /api/v1/backup/restic/jobs/{name}/space`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct DestinationSpace {
    #[serde(default)]
    pub latest: Option<SpaceSample>,
    /// Newest first.
    #[serde(default)]
    pub history: Vec<SpaceSample>,
    #[serde(default)]
    pub trend: SpaceTrend,
    /// What the next run needs free (the floor, or more after large runs).
    #[serde(default)]
    pub next_run_needs_bytes: u64,
    /// The job's effective settings.
    #[serde(default)]
    pub settings: SpaceSettings,
}

// -- the job definition inside the repository (package C) --

/// Format of [`JobDefinition`]; a re-attach refuses a newer one
/// (`backup_definition_newer`).
pub const DEFINITION_FORMAT: u32 = 1;
/// Tag of every version that holds a job definition (never the job's own tag: retention,
/// lists and `latest` of the job never see it).
pub const DEFINITION_TAG: &str = "rynas-definition";
/// Tag naming the job of a definition version: `rynas-definition:<job>`.
pub const DEFINITION_TAG_PREFIX: &str = "rynas-definition:";
/// Path a definition version records: `/rynas-definition/<job>/job.json`.
pub const DEFINITION_ROOT: &str = "/rynas-definition";
pub const DEFINITION_FILE: &str = "job.json";
/// Definition versions kept per job and NAS (the newest).
pub const DEFINITION_KEEP: u32 = 5;
/// Largest definition read back.
pub const DEFINITION_MAX_BYTES: u64 = 1 << 20;

/// `rynas-definition:<job>`.
pub fn definition_tag(job: &str) -> String {
    format!("{DEFINITION_TAG_PREFIX}{job}")
}

/// `/rynas-definition/<job>`: the folder recorded in a definition version.
pub fn definition_path(job: &str) -> String {
    format!("{DEFINITION_ROOT}/{job}")
}

/// What a job keeps of itself in its repository.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct DefinitionPolicy {
    /// Write the job's definition into its repository after a successful run when it
    /// changed. Default on.
    #[serde(default = "yes")]
    pub store: bool,
    /// Also the destination's secrets (REST password, cloud key or token, SFTP key), never
    /// the repository password. Default off: they are needed to reach the repository in the
    /// first place, so they help only when the same repository is reached another way.
    #[serde(default)]
    pub include_secrets: bool,
}

impl Default for DefinitionPolicy {
    fn default() -> Self {
        DefinitionPolicy {
            store: true,
            include_secrets: false,
        }
    }
}

impl DefinitionPolicy {
    pub fn is_default(&self) -> bool {
        *self == DefinitionPolicy::default()
    }
}

/// A volume a definition's paths are on, to map them on another NAS.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DefinitionVolume {
    /// Mount point (`/volume1`).
    pub path: String,
    /// The filesystem's UUID (btrfs), empty when unknown.
    #[serde(default)]
    pub uuid: String,
    #[serde(default)]
    pub label: String,
}

/// A share a definition's sources name, with where it was.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DefinitionShare {
    pub name: String,
    pub path: String,
}

/// The job definition stored in the repository (`/rynas-definition/<job>/job.json`, in a
/// version tagged [`DEFINITION_TAG`] and [`definition_tag`], encrypted with the repository
/// key as any restic data). Everything a reinstalled NAS needs to re-create the job besides
/// the repository password and the destination's credentials.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobDefinition {
    pub format: u32,
    pub written_ms: u64,
    #[serde(default)]
    pub rynas_version: String,
    /// The NAS that wrote it: host name and machine tag ([`MACHINE_TAG_PREFIX`]).
    #[serde(default)]
    pub hostname: String,
    #[serde(default)]
    pub machine: String,
    /// Without `sealed`; sources, retention, maintenance, excludes, apps, overrides.
    pub job: BackupJob,
    #[serde(default)]
    pub schedule: Option<TaskTrigger>,
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub notify: Option<NotifyPolicy>,
    #[serde(default)]
    pub volumes: Vec<DefinitionVolume>,
    #[serde(default)]
    pub shares: Vec<DefinitionShare>,
    /// Only with [`DefinitionPolicy::include_secrets`]: the destination's secrets by field
    /// (`password`, `rclone_config`, `ssh_private_key`, `ssh_known_hosts`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secrets: Option<BTreeMap<String, String>>,
}

/// The last definition a job wrote ([`BackupStatus::definition`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct DefinitionState {
    pub written_ms: u64,
    /// Hash of the definition without `written_ms`: a run writes a new one only when it
    /// differs.
    pub hash: String,
    pub snapshot: String,
}

// -- existing repositories and re-attach (package D) --

/// A repository added to browse and restore (`<state>/backup/repositories`, no extension so
/// it is never taken for a job's status; the secrets sealed): not configuration, no apply
/// needed; rynas never writes into it until a job takes it as its destination.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepositoryView {
    /// `repo-<8 hex>`.
    pub id: String,
    pub label: String,
    pub destination: Destination,
    pub added_ms: u64,
    /// The jobs that took it as their destination (adopted, or created from it).
    #[serde(default)]
    pub used_by: Vec<String>,
    #[serde(default)]
    pub has_destination_secret: bool,
    #[serde(default)]
    pub cloud_provider: Option<CloudProviderId>,
    /// The SFTP public key the repository was reached with.
    #[serde(default)]
    pub ssh_public_key: String,
}

/// `POST /api/v1/backup/restic/repositories`: opens it first (it must open: 400
/// `backup_repository_locked` otherwise, `not_found` when there is no repository).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepositoryAdd {
    #[serde(default)]
    pub label: String,
    pub destination: Destination,
    #[serde(default)]
    pub secrets: DestinationSecrets,
    pub repository_password: String,
    /// SFTP: the public key of a pair from `POST …/ssh-key`.
    #[serde(default)]
    pub ssh_public_key: String,
}

/// A folder of this NAS that holds a restic repository (`GET …/repositories/discover`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FoundRepository {
    pub path: String,
    /// The volume or disk it is on (`/volume1`, `/media/usb1`).
    pub on: String,
    /// A job or added repository of this NAS already uses it.
    #[serde(default)]
    pub known: bool,
}

/// A group of versions in a repository: by host, machine tag, job tag and paths.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct VersionGroup {
    pub hostname: String,
    /// Empty: not written by rynas, or by a rynas before machine tags.
    #[serde(default)]
    pub machine: String,
    /// The rynas job name of `rynas-job:<name>`, empty for other writers.
    #[serde(default)]
    pub job: String,
    pub paths: Vec<String>,
    pub versions: u32,
    pub newest_ms: u64,
    pub oldest_ms: u64,
}

/// A job definition found in a repository.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FoundJob {
    pub definition: JobDefinition,
    /// The version holding it.
    pub snapshot: String,
    /// The job's versions in the repository (any host).
    pub versions: u32,
    #[serde(default)]
    pub newest_ms: Option<u64>,
    /// A job of this NAS has this name.
    #[serde(default)]
    pub name_taken: bool,
    /// The definition is from a newer rynas: shown, not adoptable.
    #[serde(default)]
    pub newer_format: bool,
}

/// `GET …/repositories/{id}/scan/{task}`: what the repository holds (the result of the
/// scan task `POST …/repositories/{id}/scan` started).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct RepositoryScan {
    #[serde(default)]
    pub jobs: Vec<FoundJob>,
    #[serde(default)]
    pub groups: Vec<VersionGroup>,
    #[serde(default)]
    pub total_versions: u32,
}

/// A path of a definition and where it goes on this NAS.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PathMapping {
    pub from: String,
    pub to: String,
}

/// `POST …/repositories/{id}/adopt/plan` and `…/adopt`: re-create a found job.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdoptRequest {
    /// The definition's job name ([`FoundJob`]).
    pub job: String,
    /// The version holding that definition ([`FoundJob::snapshot`]): exactly this one is
    /// used (another NAS may have written a job of the same name). Required.
    #[serde(default)]
    pub snapshot: String,
    /// Another name here (the name is taken, or wanted).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rename: Option<String>,
    /// Folder and volume paths that moved (a prefix maps everything below it).
    #[serde(default)]
    pub paths: Vec<PathMapping>,
    /// Continue the old NAS' history: new versions carry its machine tag, so parents,
    /// retention and `latest` go on from its versions. Only when that NAS no longer backs
    /// up into this repository. `false`: a new history next to the old one.
    #[serde(default = "yes")]
    pub continue_history: bool,
}

/// A source of the definition and what it becomes here.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdoptSource {
    pub source: BackupSource,
    /// The source as it will be saved (shares by name, folders mapped).
    #[serde(default)]
    pub becomes: Option<BackupSource>,
    #[serde(default)]
    pub problem: Option<AdoptProblem>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AdoptProblem {
    /// No share of this name here (create it, or leave the source out).
    ShareMissing,
    /// The folder does not exist here (map it).
    FolderMissing,
    /// No compose stack of this name here (restore the app first, B2).
    AppMissing,
    /// A stack named in `stop_stacks` is not here (dropped from the list).
    StackMissing,
}

/// No side effects: what `…/adopt` would save.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdoptPlan {
    /// The job as it would be saved (paths mapped, the destination the repository was
    /// reached with, disabled until confirmed).
    pub job: BackupJob,
    pub sources: Vec<AdoptSource>,
    /// Paths of the definition that may need a mapping, with a proposal (same folder on
    /// another volume that has it).
    #[serde(default)]
    pub suggested: Vec<PathMapping>,
    #[serde(default)]
    pub schedule: Option<TaskTrigger>,
    #[serde(default)]
    pub name_taken: bool,
    /// Versions of the old NAS' history this job would continue.
    #[serde(default)]
    pub continues_versions: u32,
    /// The old NAS wrote a version in the last two days: it may still be running.
    #[serde(default)]
    pub writer_recent: bool,
}

/// [`BackupStatus::adopted`]: a job re-created from a definition; its runs are refused
/// (`backup_adopt_unconfirmed`, scheduled ones skipped and notified once) until
/// `POST …/jobs/{name}/confirm`. Browse and restore work at once.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct Adoption {
    pub adopted_ms: u64,
    /// Where it came from: the old NAS' host name and machine tag.
    #[serde(default)]
    pub from_host: String,
    #[serde(default)]
    pub from_machine: String,
    /// The definition version it was made from.
    #[serde(default)]
    pub snapshot: String,
    #[serde(default)]
    pub confirmed_ms: Option<u64>,
}

// ---- B6 (part 1): recovery kit and repository keys of NAS jobs (docs/backup/plan.md
// "B6 (part 1) API") ----

/// `POST …/jobs/{name}/recovery-kit`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct RecoveryKitRequest {
    /// Also the destination's own secrets (REST password, S3 secret key, B2 application
    /// key, SFTP private key, rclone configuration with its token). Off: the kit names them
    /// and leaves their values out.
    #[serde(default)]
    pub include_destination_secrets: bool,
}

/// An environment variable restic needs for the destination (`RESTIC_REST_USERNAME`,
/// `AWS_ACCESS_KEY_ID`, `B2_ACCOUNT_KEY`, `RCLONE_CONFIG`…).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct KitVar {
    pub name: String,
    /// Empty for a secret left out of the kit.
    #[serde(default)]
    pub value: String,
    /// A secret of the destination (its value only with `include_destination_secrets`).
    #[serde(default)]
    pub secret: bool,
}

/// A file restic needs next to the kit (only with the destination's secrets): the SFTP
/// private key, the rclone configuration. `name` is the file name the kit's commands use.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct KitFile {
    pub name: String,
    pub content: String,
}

/// What the reader of a kit must know about its destination, told in the interface's words.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KitNote {
    /// A folder of this NAS (a volume, a USB disk): on another machine, use the folder's
    /// path there (the disk plugged in, or a copy of the folder).
    LocalFolder,
    /// SFTP without the key in the kit: log in with the job's key (or another key the
    /// server accepts).
    SftpKey,
    /// rclone without its configuration in the kit: set up a remote of the same name.
    RcloneRemote,
    /// The destination's secrets are in the kit: keep it as safe as the password.
    SecretsIncluded,
}

/// The recovery kit of a NAS job: everything stock restic needs to open its repository on
/// any machine. Shown only after a recent sign-in (`reauth_required`); audited.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct JobRecoveryKit {
    pub job: String,
    #[serde(default)]
    pub description: String,
    /// The NAS' host name.
    #[serde(default)]
    pub nas: String,
    /// [`Destination::kind`] and [`Destination::summary`].
    #[serde(default)]
    pub destination_kind: String,
    #[serde(default)]
    pub destination: String,
    /// restic's `-r` value (`/volume1/backup/docs`, `sftp:…`, `rest:…`, `s3:…`, `b2:…`,
    /// `rclone:…`); never with a secret in it.
    pub repository: String,
    /// Environment variables restic needs for the destination.
    #[serde(default)]
    pub env: Vec<KitVar>,
    /// Extra options of every restic command (`-o sftp.args=…`).
    #[serde(default)]
    pub options: Vec<String>,
    #[serde(default)]
    pub files: Vec<KitFile>,
    #[serde(default)]
    pub notes: Vec<KitNote>,
    /// The repository password rynas uses (its own key).
    pub password: String,
    /// The tag of the job's versions ([`JOB_TAG_PREFIX`]`<job>`): the kit's commands filter by it.
    pub tag: String,
    pub created_ms: u64,
}

/// The tag of a NAS job's versions: `rynas-job:<job>`.
pub const JOB_TAG_PREFIX: &str = "rynas-job:";

/// One key of a repository (`GET …/jobs/{name}/keys`): a password that opens it. A key's
/// password is never kept: only shown once by the add.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct RepositoryKey {
    /// The key file's id (64 hex digits).
    pub id: String,
    /// The host the key was made on, or the label given to it.
    #[serde(default)]
    pub hostname: String,
    /// Who made it (the administrator, `rynas` for the job's own).
    #[serde(default)]
    pub username: String,
    #[serde(default)]
    pub created_ms: Option<u64>,
    /// The key rynas opens the repository with for this job: never removed.
    #[serde(default)]
    pub current: bool,
    /// Another job (or an added repository) of this NAS opens the repository with it: never
    /// removed either.
    #[serde(default)]
    pub in_use: bool,
}

/// `POST …/jobs/{name}/keys`: a new key for an administrator or an offline copy.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct KeyAddRequest {
    /// What the key is for ("Marco's laptop", "offline copy"): stored as the key's host.
    pub label: String,
}

/// Answer of a key add: its generated password, shown once.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct KeyCreated {
    pub key: RepositoryKey,
    pub password: String,
}

/// The longest key label.
pub const KEY_LABEL_MAX: usize = 64;

/// [`BackupStatus::recovery`]: when the job's recovery kit was last shown, and when rynas'
/// own password last changed (a kit from before it no longer opens the repository).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct RecoveryState {
    #[serde(default)]
    pub kit_ms: Option<u64>,
    #[serde(default)]
    pub password_changed_ms: Option<u64>,
}

// ---- B6 (part 2): restore you can rely on (docs/backup/plan.md "B6 (part 2) API") ----

/// What a restore does with an item that is already at the destination
/// ([`RestoreRequest::conflict`]). Folders always merge: the choice applies to each file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum RestoreConflict {
    /// The restored file replaces the one there (the behaviour before B6).
    #[default]
    Overwrite,
    /// The file there stays; the restored one is left out (counted as skipped).
    Skip,
    /// Both stay: the restored file gets the name `name (restored YYYY-MM-DD).ext`
    /// ([`restored_name`]); a file with the same size and modification time as the
    /// restored one is left as it is (counted as skipped).
    KeepBoth,
}

/// The name a restore with [`RestoreConflict::KeepBoth`] gives a restored file next to an
/// existing one: ` (restored <date>)` before the extension (`report.pdf` →
/// `report (restored 2026-12-15).pdf`), after the whole name for a folder, a name starting
/// with a dot or without an extension; `n` > 1 adds ` n` inside the brackets
/// (`report (restored 2026-12-15 2).pdf`).
pub fn restored_name(name: &str, date: &str, n: u32, is_dir: bool) -> String {
    let tag = if n > 1 { format!(" (restored {date} {n})") } else { format!(" (restored {date})") };
    let split = (!is_dir)
        .then(|| name.rfind('.'))
        .flatten()
        .filter(|&i| i > 0 && i + 1 < name.len() && name.len() - i <= 10);
    let (stem, ext) = name.split_at(split.unwrap_or(name.len()));
    // a file name holds 255 bytes: a long one gives up its end for the tag
    let mut cut = stem.len().min(255usize.saturating_sub(tag.len() + ext.len()));
    while !stem.is_char_boundary(cut) {
        cut -= 1;
    }
    format!("{}{tag}{ext}", &stem[..cut])
}

/// `GET …/jobs/{name}/find?q=…`: the most hits (distinct paths) one search returns.
pub const FIND_MAX: u32 = 500;
/// The longest search text.
pub const FIND_QUERY_MAX: usize = 200;

/// Where a search hit exists: one version, with the item's size and time in it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct FoundIn {
    pub snapshot: String,
    /// The version's time.
    pub time_ms: u64,
    #[serde(default)]
    pub size: u64,
    #[serde(default)]
    pub mtime_ms: Option<u64>,
}

/// A path whose name matches a search, with the versions it is in (newest first).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct FindHit {
    pub path: String,
    pub name: String,
    #[serde(default)]
    pub dir: bool,
    pub versions: Vec<FoundIn>,
}

/// Answer of a search by name across the versions of a job.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct FindResult {
    /// Sorted by path.
    pub hits: Vec<FindHit>,
    /// The versions looked at (every version of the job on this NAS, newest first, until
    /// the time limit).
    pub versions_searched: u32,
    pub versions_total: u32,
    /// More hits than [`FIND_MAX`], or the time limit stopped the search: the list is
    /// incomplete.
    #[serde(default)]
    pub truncated: bool,
}

/// Whether `name` matches a search text: a glob (`*`, `?`) against the whole name, else the
/// text anywhere in the name; letters compared ignoring case either way.
pub fn name_matches(pattern: &str, name: &str) -> bool {
    let (p, n) = (pattern.to_lowercase(), name.to_lowercase());
    if !p.contains(['*', '?']) {
        return n.contains(&p);
    }
    let (p, n): (Vec<char>, Vec<char>) = (p.chars().collect(), n.chars().collect());
    // iterative glob with one backtrack point (linear for patterns with several stars)
    let (mut pi, mut ni, mut star, mut mark) = (0usize, 0usize, None::<usize>, 0usize);
    while ni < n.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == n[ni]) {
            pi += 1;
            ni += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = Some(pi);
            mark = ni;
            pi += 1;
        } else if let Some(s) = star {
            pi = s + 1;
            mark += 1;
            ni = mark;
        } else {
            return false;
        }
    }
    p[pi..].iter().all(|&c| c == '*')
}

/// `GET /api/v1/backup/restic/folders?path=`: the folders a restore may write into, one
/// level at a time (`path` empty: the volumes and mounted disks themselves).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct RestoreFolders {
    /// The folder listed (empty: the top level).
    pub path: String,
    /// Its parent inside the places a restore may write (`Some("")` at a volume's top: the
    /// top level; `None` at the top level).
    #[serde(default)]
    pub parent: Option<String>,
    /// Sub-folders (absolute paths), sorted by name; symbolic links and rynas' own
    /// temporary folders are left out.
    pub folders: Vec<String>,
    /// More than [`RESTORE_FOLDERS_MAX`] folders: the list is cut.
    #[serde(default)]
    pub truncated: bool,
}

/// The most folders one [`RestoreFolders`] lists.
pub const RESTORE_FOLDERS_MAX: usize = 2000;

// ---- B6 (part 3): file history, diff and the monthly restore test (docs/backup/plan.md
// "B6 (part 3) API") ----

/// Where a version of an item of the file manager comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VersionSource {
    /// A version in the repository of a NAS backup job whose sources cover the item.
    Backup,
    /// A btrfs snapshot of the shared folder (Snapshots).
    Snapshot,
}

/// One version of a file or folder (`GET /api/v1/files/versions?path=`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileVersion {
    pub source: VersionSource,
    /// The backup job, or the snapshot job.
    pub job: String,
    /// The backup version's id, or the snapshot's name.
    pub version: String,
    /// When the version was made.
    pub time_ms: u64,
    #[serde(default)]
    pub dir: bool,
    /// The file's size in that version (0 for a folder).
    #[serde(default)]
    pub size: u64,
    #[serde(default)]
    pub mtime_ms: Option<u64>,
    /// Differs from the next older version of the same job (the oldest one is `true`): a
    /// file's contents, a folder's tree (backups) or its modification time (snapshots).
    #[serde(default)]
    pub changed: bool,
    /// A file with the size and modification time it has now.
    #[serde(default)]
    pub same_as_current: bool,
}

/// A job whose versions could not be read (the others are still listed).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct VersionsProblem {
    pub job: String,
    /// English, as the engine said it.
    pub message: String,
}

/// `GET /api/v1/files/versions?path=`: every version of an item the user may read now.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct FileVersions {
    /// The file manager's path asked for.
    pub path: String,
    #[serde(default)]
    pub dir: bool,
    /// Newest first.
    #[serde(default)]
    pub versions: Vec<FileVersion>,
    /// The backup jobs and snapshot jobs that cover the item (looked at).
    #[serde(default)]
    pub jobs: Vec<String>,
    #[serde(default)]
    pub problems: Vec<VersionsProblem>,
    /// The item's path in the backups (`/volume1/docs/report.odt`), for "Open in Backup":
    /// only for administrators (the Backup page is theirs).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backup_path: Option<String>,
}

/// What a restore from the file manager does with the version.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum VersionRestoreMode {
    /// Next to the item, named after the version's date (`report (restored 2026-11-03).odt`,
    /// [`restored_name`]); nothing is replaced.
    #[default]
    NextTo,
    /// In place of the item (needs `confirm`): a backup version replaces the files it holds
    /// (a folder merges), a snapshot keeps the current item renamed aside.
    Overwrite,
}

/// `POST /api/v1/files/versions/restore` → 202 [`crate::TaskStarted`] (task `backup.restore`
/// or `snapshot.restore`, followed with `GET …/versions/task?id=`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VersionRestoreRequest {
    /// The file manager's path of the item.
    pub path: String,
    pub source: VersionSource,
    pub job: String,
    pub version: String,
    #[serde(default)]
    pub mode: VersionRestoreMode,
    /// Required for [`VersionRestoreMode::Overwrite`] (409 `confirmation_required`).
    #[serde(default)]
    pub confirm: bool,
}

/// One side of a diff, as `GET …/versions/diff?a=&b=` names it: `current`,
/// `backup:<job>:<version id>` or `snapshot:<snapshot name>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VersionRef {
    Current,
    Backup { job: String, version: String },
    Snapshot { name: String },
}

impl VersionRef {
    /// Parses a side; `None` for anything else (an empty job or version, a `/` in a name,
    /// control characters).
    pub fn parse(s: &str) -> Option<Self> {
        if s.len() > 200 || s.chars().any(char::is_control) {
            return None;
        }
        if s == "current" {
            return Some(VersionRef::Current);
        }
        if let Some(rest) = s.strip_prefix("backup:") {
            let (job, version) = rest.split_once(':')?;
            let ok = !job.is_empty()
                && (1..=64).contains(&version.len())
                && version.bytes().all(|b| b.is_ascii_hexdigit())
                && job.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-');
            return ok.then(|| VersionRef::Backup { job: job.into(), version: version.into() });
        }
        let name = s.strip_prefix("snapshot:")?;
        (!name.is_empty() && !name.contains('/') && name != "." && name != "..")
            .then(|| VersionRef::Snapshot { name: name.into() })
    }

    pub fn text(&self) -> String {
        match self {
            VersionRef::Current => "current".into(),
            VersionRef::Backup { job, version } => format!("backup:{job}:{version}"),
            VersionRef::Snapshot { name } => format!("snapshot:{name}"),
        }
    }
}

/// The largest side a diff reads (each); larger: sizes only, `too_large`.
pub const DIFF_MAX_BYTES: u64 = 1 << 20;

/// One side of a [`FileDiff`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct DiffSide {
    pub size: u64,
    /// SHA-256 (hex) of the contents; `None` past [`DIFF_MAX_BYTES`].
    #[serde(default)]
    pub sha256: Option<String>,
}

/// `GET /api/v1/files/versions/diff?path=&a=&b=`: two versions of a text file compared
/// (`a` the older, as the interface sends it).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct FileDiff {
    pub a: DiffSide,
    pub b: DiffSide,
    /// Byte for byte the same.
    pub same: bool,
    /// Not text (a NUL byte, or not UTF-8): only "the files differ" with sizes and hashes.
    #[serde(default)]
    pub binary: bool,
    /// A side is larger than [`DIFF_MAX_BYTES`]: sizes only.
    #[serde(default)]
    pub too_large: bool,
    /// The unified diff (`--- a`, `+++ b`, `@@` hunks with 3 lines of context) of two texts.
    #[serde(default)]
    pub unified: Option<String>,
    /// Too many differences to find the shortest edit: the changed region is shown removed
    /// and added whole.
    #[serde(default)]
    pub approximate: bool,
}

/// A restore test runs after a regular run of the job once this many days passed since the
/// last test that completed.
pub const RESTORE_TEST_EVERY_DAYS: u32 = 30;
/// The most files one restore test samples.
pub const RESTORE_TEST_FILES_MAX: u32 = 200;
/// The most data one restore test restores, in MiB.
pub const RESTORE_TEST_MIB_MAX: u32 = 4096;
/// The most paths a [`RestoreTestResult`] lists (mismatches, skipped).
pub const RESTORE_TEST_LISTED: usize = 50;

/// A job's monthly restore test (B6): a sample of its files restored from the latest
/// version into a private folder and compared byte for byte with the source.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RestoreTestSettings {
    #[serde(default = "yes")]
    pub enabled: bool,
    /// Files sampled (1–[`RESTORE_TEST_FILES_MAX`]).
    #[serde(default = "restore_test_files")]
    pub files: u32,
    /// The most data restored, in MiB (1–[`RESTORE_TEST_MIB_MAX`]).
    #[serde(default = "restore_test_mib")]
    pub max_mib: u32,
}

fn restore_test_files() -> u32 {
    20
}

fn restore_test_mib() -> u32 {
    200
}

impl Default for RestoreTestSettings {
    fn default() -> Self {
        RestoreTestSettings { enabled: true, files: restore_test_files(), max_mib: restore_test_mib() }
    }
}

impl RestoreTestSettings {
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }

    /// The settings' error in English, if any.
    pub fn invalid(&self) -> Option<String> {
        if !(1..=RESTORE_TEST_FILES_MAX).contains(&self.files) {
            return Some(format!("a restore test samples 1 to {RESTORE_TEST_FILES_MAX} files"));
        }
        if !(1..=RESTORE_TEST_MIB_MAX).contains(&self.max_mib) {
            return Some(format!("a restore test restores 1 to {RESTORE_TEST_MIB_MAX} MiB"));
        }
        None
    }
}

/// The last restore test of a job ([`BackupStatus::restore_test`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct RestoreTestResult {
    /// When it ended.
    pub ms: u64,
    /// Started with "Test now" (else after a regular run).
    #[serde(default)]
    pub manual: bool,
    /// The versions sampled (one per source of the run).
    #[serde(default)]
    pub versions: Vec<String>,
    /// Files restored and compared.
    #[serde(default)]
    pub checked: u32,
    /// Files restored whose bytes differ from the source (or that did not restore).
    #[serde(default)]
    pub mismatched: u32,
    /// Files not compared: changed (or gone) since the version was made, and no snapshot of
    /// that time left to compare with.
    #[serde(default)]
    pub skipped: u32,
    /// The data restored.
    #[serde(default)]
    pub bytes: u64,
    /// The paths that differ, with why (at most [`RESTORE_TEST_LISTED`]).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mismatches: Vec<String>,
    /// The paths skipped (at most [`RESTORE_TEST_LISTED`]).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skipped_paths: Vec<String>,
    /// Compared with the btrfs snapshot the version was read from (else with the live files).
    #[serde(default)]
    pub against_snapshot: bool,
    /// The test could not run to the end (English): no comparison was possible.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl RestoreTestResult {
    /// Ran to the end with every compared file equal.
    pub fn passed(&self) -> bool {
        self.error.is_none() && self.mismatched == 0
    }
}

/// Whether a regular run that just ended should be followed by a restore test: on, and
/// [`RESTORE_TEST_EVERY_DAYS`] since the last test that ran to the end (a test that failed
/// to run is tried again after the next run).
pub fn restore_test_due(settings: &RestoreTestSettings, last: Option<&RestoreTestResult>, now_ms: u64) -> bool {
    if !settings.enabled {
        return false;
    }
    match last {
        Some(r) if r.error.is_none() => now_ms.saturating_sub(r.ms) >= u64::from(RESTORE_TEST_EVERY_DAYS) * 86_400_000,
        _ => true,
    }
}

/// A folder a restore test never samples from: the NAS' own folders (`#snapshot`,
/// `#recycle`, `@eaDir`) and rynas' temporary ones.
pub fn sample_excluded(name: &str) -> bool {
    matches!(name, "#snapshot" | "#recycle" | "@eaDir" | ".snapshots" | ".rynas-backup") || name.starts_with(".rynas-restore-")
}

/// One version of a path in a repository ([`WorkerEvent::History`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct PathVersion {
    pub snapshot: String,
    pub time_ms: u64,
    #[serde(default)]
    pub dir: bool,
    #[serde(default)]
    pub size: u64,
    #[serde(default)]
    pub mtime_ms: Option<u64>,
    /// Equal in two versions when the contents are (a file's data blobs, a folder's tree).
    #[serde(default)]
    pub fingerprint: String,
}

/// A file a restore test sampled ([`WorkerEvent::Sampled`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct SampledFile {
    pub snapshot: String,
    /// Its path in the version (the source's path on the NAS).
    pub path: String,
    pub size: u64,
    #[serde(default)]
    pub mtime_ms: Option<u64>,
}

// ---- the worker protocol ----

/// How the worker reaches a repository: a rustic backend string and its options, plus the
/// password and environment. Built by rynasd from a [`Destination`] and the unsealed secrets.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct RepoSpec {
    /// `/media/usb/backup`, `rest:https://…`, `opendal:s3`, `rclone:remote:path`.
    pub repository: String,
    #[serde(default)]
    pub options: BTreeMap<String, String>,
    pub password: String,
    /// Files the worker writes (0600, in its private folder) before opening the repository,
    /// by option or environment name: `key` (SFTP private key), `RCLONE_CONFIG`.
    #[serde(default)]
    pub files: BTreeMap<String, String>,
    /// Environment of the worker's children (rclone).
    #[serde(default)]
    pub env: BTreeMap<String, String>,
}

impl RepoSpec {
    /// Every secret value in the spec (password, files but `known_hosts`, environment,
    /// secret options, a password inside a REST URL), to hide from any text shown.
    pub fn secret_values(&self) -> Vec<String> {
        let mut v = vec![self.password.clone()];
        v.extend(
            self.files
                .iter()
                .filter(|(k, _)| k.as_str() != "known_hosts")
                .map(|(_, c)| c.clone()),
        );
        v.extend(self.env.values().cloned());
        v.extend(
            self.options
                .iter()
                .filter(|(k, _)| {
                    matches!(
                        k.as_str(),
                        "secret_access_key" | "application_key" | "password" | "session_token"
                    )
                })
                .map(|(_, c)| c.clone()),
        );
        // rest:https://user:pw@host/… (percent-encoded in the URL, so both forms)
        if let Some((_, rest)) = self.repository.split_once("://")
            && let Some((auth, _)) = rest.split_once('@')
            && let Some((_, pw)) = auth.split_once(':')
            && !pw.is_empty()
        {
            v.push(pw.to_string());
        }
        v.retain(|s| !s.is_empty());
        // longest first: a secret that contains another is hidden whole
        v.sort_by_key(|s| std::cmp::Reverse(s.len()));
        v.dedup();
        v
    }
}

/// `text` with every one of `secrets` replaced by `***` (empty values ignored).
pub fn redact_secrets(text: &str, secrets: &[String]) -> String {
    let mut s = text.to_string();
    for v in secrets.iter().filter(|v| !v.is_empty()) {
        if s.contains(v.as_str()) {
            s = s.replace(v.as_str(), "***");
        }
    }
    s
}

/// A source as the worker reads it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkerSource {
    /// Where the data is read (the temporary snapshot, or the folder itself).
    pub read: String,
    /// The path recorded in the snapshot (the folder's real path), so that the parent is
    /// found and restores go back to it.
    pub as_path: String,
    /// Exclude globs of this source only (anchored ones rewritten to `read`).
    #[serde(default)]
    pub excludes: Vec<String>,
    /// A file is unchanged when its type, size and modification time match the parent's,
    /// whatever its ctime: filesystems without Unix metadata (FAT, exFAT, NTFS on a removable
    /// drive) give no stable ctime (nor inode numbers, which the comparison never uses), and
    /// every run would read every file again (issue #114).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub ignore_ctime: bool,
}

/// Which snapshots an operation may see: the job's tag, and (for `latest`, lists and
/// retention) this NAS' snapshots ([`SnapshotScope::owns`]). An explicit snapshot id must
/// carry the tag.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct SnapshotScope {
    pub tag: String,
    /// Empty: any host.
    #[serde(default)]
    pub host: String,
    /// The tag of the NAS that owns the snapshots ([`MACHINE_TAG_PREFIX`]`<id>`). Set: a
    /// snapshot carrying a machine tag is in scope when it is this one, whatever its host
    /// name; one without (written before machine tags) only when `legacy` and its host is
    /// `host`. Empty: the host alone decides.
    #[serde(default)]
    pub machine: String,
    /// Snapshots without a machine tag may be this NAS' (it backed up before machine tags).
    #[serde(default)]
    pub legacy: bool,
}

/// Prefix of the tag that names the NAS which wrote a snapshot: two NAS that were called
/// the same never share retention groups, parents nor `latest`.
pub const MACHINE_TAG_PREFIX: &str = "rynas-machine:";

impl SnapshotScope {
    /// Whether a snapshot written by `hostname` with `tags` belongs to the NAS of this scope
    /// (the job's tag is checked apart).
    pub fn owns(&self, hostname: &str, tags: &[String]) -> bool {
        let host_ok = self.host.is_empty() || hostname == self.host;
        if self.machine.is_empty() {
            return host_ok;
        }
        match tags.iter().find(|t| t.starts_with(MACHINE_TAG_PREFIX)) {
            Some(m) => *m == self.machine,
            None => self.legacy && host_ok,
        }
    }

    /// Every NAS' snapshots of the job (the list "of any host").
    pub fn any_owner(mut self) -> Self {
        self.host.clear();
        self.machine.clear();
        self.legacy = true;
        self
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum WorkerOp {
    /// Opens the repository, or says it is empty or locked ([`WorkerEvent::Test`]).
    Test,
    /// Creates the repository when there is none.
    Init,
    /// One snapshot per source, tagged.
    Backup {
        sources: Vec<WorkerSource>,
        tags: Vec<String>,
        host: String,
        /// Excludes of every source (each source adds its own).
        excludes: Vec<String>,
        /// The snapshots a source's parent is taken from (its latest one in scope with the
        /// same path); `None`: the parent restic would pick (same host and path).
        #[serde(default)]
        scope: Option<SnapshotScope>,
    },
    /// Removes the snapshots in `scope` that the retention does not keep (per host and path).
    Forget {
        scope: SnapshotScope,
        retention: Retention,
        dry_run: bool,
        /// Snapshots younger than this many days are always kept (the PC repositories'
        /// minimum age).
        #[serde(default)]
        min_age_days: u32,
    },
    Prune,
    /// `read_percent` 0: structure only; `slice` `(n, 12)` reads the n-th twelfth.
    Check {
        read_percent: u8,
        #[serde(default)]
        slice: Option<(u32, u32)>,
    },
    Snapshots {
        #[serde(default)]
        scope: Option<SnapshotScope>,
    },
    Ls {
        snapshot: String,
        path: String,
        #[serde(default)]
        scope: Option<SnapshotScope>,
    },
    Restore {
        snapshot: String,
        paths: Vec<String>,
        /// The folder the snapshot paths are restored below (rynasd never sends `None`:
        /// a restore to the original place goes through a staging folder).
        target: Option<String>,
        #[serde(default)]
        scope: Option<SnapshotScope>,
    },
    /// Writes one file of a snapshot to `out` (refused before writing when it is larger
    /// than `max_bytes`, 0: no limit).
    Dump {
        snapshot: String,
        path: String,
        out: String,
        #[serde(default)]
        max_bytes: u64,
        #[serde(default)]
        scope: Option<SnapshotScope>,
    },
    /// Size of the repository.
    Stats,
    /// Adds a key file with this password (the PC's own, the recovery kit's).
    AddKey {
        password: String,
        #[serde(default)]
        hostname: String,
    },
    /// Removes a key file (never the one the worker opened the repository with).
    RemoveKey { id: String },
    /// B6: every key of the repository ([`WorkerEvent::Keys`]): `current` for the key the
    /// request's password opened, `in_use` for the keys one of `passwords` opens (other
    /// jobs on the same repository).
    ListKeys {
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        passwords: Vec<String>,
    },
    /// B6: adds a key with this password, `hostname` (a label) and `username`, with its
    /// creation time ([`WorkerEvent::KeyAdded`]).
    AddLabelledKey {
        password: String,
        #[serde(default)]
        hostname: String,
        #[serde(default)]
        username: String,
    },
    /// Creates the repository of a PC backup group: larger packs and a larger average chunk
    /// than the restic defaults (fewer blobs, a smaller index, less memory for prune and
    /// check; still readable by stock restic). Nothing happens when one exists.
    InitPc {
        /// Average chunk: 1 (restic's) or 2 MiB.
        #[serde(default = "two")]
        chunk_mib: u8,
    },
    /// Counts the blobs and packs of the index (one index file at a time: little memory),
    /// for the memory estimate of a maintenance.
    IndexInfo,
    /// Writes one file, or a stored zip (zip64) of the files and folders `paths`, to the
    /// standard output, which rynasd streams to the browser; the events go to the standard
    /// error instead (the last one is the result or the error).
    Stream {
        snapshot: String,
        paths: Vec<String>,
        #[serde(default)]
        zip: bool,
        #[serde(default)]
        scope: Option<SnapshotScope>,
    },
    /// B1 retention: plans the versions in `scope` with [`retention::plan`] (the cap, the
    /// thinning preset, the floors, protected versions) and, unless `dry_run`, removes the
    /// ones it does not keep ([`WorkerEvent::Retained`]).
    Retain {
        scope: SnapshotScope,
        retention: Retention,
        dry_run: bool,
        #[serde(default)]
        min_age_days: u32,
        #[serde(default)]
        schedule_interval_s: Option<u64>,
        /// Before a run, to make room for it: removes only what the retention after the run
        /// would remove too ([`retention::plan_before_run`]).
        #[serde(default)]
        before_run: bool,
    },
    /// Frees what it can of a repository whose destination has only `free_bytes` left: the
    /// packs nothing uses, without repacking the others (a repack writes the new packs
    /// before the old ones go). Refused when not even the index has room to be written again
    /// ([`WorkerEvent::Reclaimed`]).
    Reclaim { free_bytes: u64 },
    /// B1: protects / labels one version ([`PROTECTED_TAG`], [`LABEL_TAG_PREFIX`]); the
    /// snapshot file is rewritten, so the version gets a new id ([`WorkerEvent::Tagged`]).
    Tag {
        snapshot: String,
        #[serde(default)]
        protected: Option<bool>,
        /// `Some("")`: remove the label.
        #[serde(default)]
        label: Option<String>,
        #[serde(default)]
        scope: Option<SnapshotScope>,
    },
    /// B1 rotating verification: the structure check, then the data of slices `from`,
    /// `from + 1` … (mod `total`), at most `max` of them, stopping after `time_limit_s`
    /// (0: no limit) at a slice boundary ([`WorkerEvent::Verified`]).
    Verify {
        total: u32,
        from: u32,
        max: u32,
        #[serde(default)]
        time_limit_s: u32,
    },
    /// B1 change list between two versions (`from` `None`: the previous version of the same
    /// source in `scope`). `csv`: every line as CSV on the standard output (events on the
    /// standard error, as [`WorkerOp::Stream`]); else at most `limit` entries in the event.
    Diff {
        to: String,
        #[serde(default)]
        from: Option<String>,
        #[serde(default)]
        limit: u32,
        #[serde(default)]
        csv: bool,
        #[serde(default)]
        scope: Option<SnapshotScope>,
        /// The next page: only lines after this path in the list's order (paths compared
        /// folder by folder, a folder before its contents). Not for `csv`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        after: Option<String>,
        /// Only paths containing this text (ignoring case); the summary counts these only.
        #[serde(default, skip_serializing_if = "String::is_empty")]
        filter: String,
        /// Only these kinds (empty: every kind); the summary counts these only.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        kinds: Vec<ChangeKind>,
    },
    /// B3 (package B): the destination's total and free space ([`WorkerEvent::Space`]):
    /// `statvfs` of a local folder, the SFTP `statvfs@openssh.com` extension, `rclone about`;
    /// unknown for the others. Does not need the repository to exist.
    Space,
    /// B6 (part 2): the paths whose name matches `pattern` ([`name_matches`]) in every
    /// version in `scope`, newest first, each folder tree read once whatever the number of
    /// versions sharing it; at most `max` paths, stopping after `time_limit_s` (0: none)
    /// ([`WorkerEvent::Found`]).
    Find {
        pattern: String,
        #[serde(default)]
        max: u32,
        #[serde(default)]
        time_limit_s: u32,
        #[serde(default)]
        scope: Option<SnapshotScope>,
    },
    /// B6 (part 3): every version in `scope` that holds `path` (absolute), newest first,
    /// with the item's facts there ([`WorkerEvent::History`]). A folder tree shared by
    /// several versions is read once.
    History {
        path: String,
        #[serde(default)]
        scope: Option<SnapshotScope>,
    },
    /// B6 (part 3): up to `n` random regular files of the versions `snapshots` (non-empty,
    /// together at most `max_bytes`), never below a folder [`sample_excluded`] names
    /// ([`WorkerEvent::Sampled`]).
    Sample {
        snapshots: Vec<String>,
        n: u32,
        max_bytes: u64,
        #[serde(default)]
        scope: Option<SnapshotScope>,
    },
    /// Browsing backups over SMB (docs/backup/plan.md "Browsing backups (File and SMB)"):
    /// mounts the versions of `jobs` read-only at `mountpoint` (FUSE),
    /// `<job>/<version>/<source>/…` ([`crate::backup_browse`]). Each repository is opened at
    /// its first use. [`WorkerEvent::Mounted`] once mounted, [`WorkerEvent::Idle`] after
    /// `idle_s` seconds without a request (rynasd then stops it; past twice that it unmounts
    /// and ends by itself); SIGINT/SIGTERM unmount and end it. Only root, `allow_uids` and the
    /// members of `allow_gids` may read. The request's own `repo` is not used.
    Mount {
        mountpoint: String,
        jobs: Vec<MountJob>,
        #[serde(default)]
        idle_s: u64,
        #[serde(default)]
        allow_uids: Vec<u32>,
        #[serde(default)]
        allow_gids: Vec<u32>,
        /// The NAS' time zone (IANA name) of the version names; empty: the system's.
        #[serde(default)]
        tz: String,
    },
}

/// One job of [`WorkerOp::Mount`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MountJob {
    /// The job's folder name.
    pub name: String,
    pub repo: RepoSpec,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_dir: Option<String>,
    #[serde(default)]
    pub scope: Option<SnapshotScope>,
    /// Recorded path → folder name of a source (a share's name, a drive's label).
    #[serde(default)]
    pub names: BTreeMap<String, String>,
}

/// Standard input of the worker.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkerRequest {
    pub repo: RepoSpec,
    pub op: WorkerOp,
    /// The job's persistent rustic cache folder; `None`: no cache.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_dir: Option<String>,
}

/// How a worker's error starts when the version asked for names none of the job's versions
/// (an id not in the repository, another job's version, `latest` with no version yet),
/// followed by the id asked for: rynasd answers it 404 `not_found`, never with the
/// engine's own text.
pub const WORKER_SNAPSHOT_MISSING: &str = "no such version: ";

/// One line of the worker's standard output.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum WorkerEvent {
    /// A step started ("reading index", "backing up /volume1/docs").
    Step { title: String },
    /// Progress of the current step (`total` 0: unknown).
    Progress {
        done: u64,
        total: u64,
        #[serde(default)]
        bytes: bool,
    },
    /// A line for the task log.
    Log { text: String },
    /// A secret file the backend changed (`RCLONE_CONFIG` with a refreshed OAuth token):
    /// rynasd seals the new content into the job. Never the result.
    SecretChanged { name: String, content: String },
    Test {
        outcome: TestOutcome,
        #[serde(default)]
        snapshots: Option<u32>,
        /// SFTP: the host key lines the connection saw.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        host_key: Option<String>,
    },
    Initialized { created: bool },
    BackedUp {
        snapshot: SnapshotEntry,
    },
    /// [`WorkerOp::Backup`]: items of the source `as_path` that could not be read, missing
    /// from the version just written (`samples`: the first ones, `<path>: <cause>`). Never
    /// the result.
    Unread {
        as_path: String,
        count: u64,
        #[serde(default)]
        samples: Vec<String>,
    },
    Forgot {
        keep: Vec<SnapshotEntry>,
        remove: Vec<SnapshotEntry>,
    },
    Pruned {
        removed_packs: u64,
        freed_bytes: u64,
    },
    /// Answer of [`WorkerOp::Reclaim`].
    Reclaimed {
        freed_bytes: u64,
        /// Marked for deletion, removed by a prune 23 hours later at the earliest (another
        /// computer may be writing a version that uses them).
        waiting_bytes: u64,
    },
    Checked {
        errors: Vec<String>,
        warnings: Vec<String>,
        /// Size of the data packs read back (B1, package B; 0 from an older worker).
        #[serde(default)]
        read_bytes: u64,
    },
    Snapshots { list: Vec<SnapshotEntry> },
    Entries { list: Vec<NodeEntry> },
    Restored { files: u64, bytes: u64 },
    Dumped { bytes: u64 },
    Stats { bytes: u64, files: u64 },
    KeyAdded { id: String },
    KeyRemoved,
    /// Answer of [`WorkerOp::ListKeys`] (B6).
    Keys { list: Vec<RepositoryKey> },
    IndexInfo {
        data_blobs: u64,
        tree_blobs: u64,
        packs: u64,
        /// Packs marked for deletion by an earlier prune.
        packs_delete: u64,
    },
    Streamed { bytes: u64, files: u64 },
    /// A single file's stream: its size, sent before its first byte (rynasd answers it as
    /// `Content-Length`, so a download that breaks off shows as broken).
    StreamSize { bytes: u64 },
    /// Answer of [`WorkerOp::Retain`].
    Retained { timeline: RetentionTimeline },
    /// Answer of [`WorkerOp::Tag`]: the version under its new id.
    Tagged { snapshot: SnapshotEntry },
    /// Answer of [`WorkerOp::Verify`].
    Verified {
        /// The slices read without error, in order.
        slices: Vec<u32>,
        /// Where the next verification starts.
        next: u32,
        read_bytes: u64,
        stopped_at_limit: bool,
        errors: Vec<String>,
        warnings: Vec<String>,
    },
    /// Answer of [`WorkerOp::Diff`] (with `csv`, `diff.entries` is empty).
    Diffed { diff: SnapshotDiff },
    /// Answer of [`WorkerOp::Space`] (B3, package B).
    Space {
        source: SpaceSource,
        #[serde(default)]
        total_bytes: Option<u64>,
        #[serde(default)]
        free_bytes: Option<u64>,
    },
    /// Answer of [`WorkerOp::Find`] (B6 part 2).
    Found { result: FindResult },
    /// Answer of [`WorkerOp::History`] (B6 part 3), newest first.
    History { list: Vec<PathVersion> },
    /// Answer of [`WorkerOp::Sample`] (B6 part 3).
    Sampled { files: Vec<SampledFile> },
    /// [`WorkerOp::Mount`]: the versions are mounted at `path`.
    Mounted { path: String },
    /// [`WorkerOp::Mount`]: no request for `seconds`.
    Idle { seconds: u64 },
    /// The operation failed (the last line).
    Error { message: String },
}

#[cfg(test)]
mod scope_tests {
    use super::*;

    fn tags(t: &[&str]) -> Vec<String> {
        t.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn snapshots_owned_by_host_or_machine() {
        let host_only = SnapshotScope { tag: "rynas-job-docs".into(), host: "nas1".into(), ..Default::default() };
        assert!(host_only.owns("nas1", &tags(&["rynas", "rynas-machine:b"])));
        assert!(!host_only.owns("nas2", &[]));
        let me = SnapshotScope {
            tag: "rynas-job-docs".into(),
            host: "nas1".into(),
            machine: "rynas-machine:a".into(),
            legacy: true,
        };
        // this NAS' tagged snapshots, whatever host name they carry
        assert!(me.owns("nas1", &tags(&["rynas", "rynas-machine:a"])));
        assert!(me.owns("renamed", &tags(&["rynas-machine:a"])));
        // another NAS called the same is never this one
        assert!(!me.owns("nas1", &tags(&["rynas", "rynas-machine:b"])));
        // snapshots from before machine tags: by host, when this NAS wrote such snapshots
        assert!(me.owns("nas1", &tags(&["rynas"])));
        assert!(!me.owns("nas2", &tags(&["rynas"])));
        let fresh = SnapshotScope { legacy: false, ..me.clone() };
        assert!(!fresh.owns("nas1", &tags(&["rynas"])));
        assert!(fresh.owns("nas1", &tags(&["rynas-machine:a"])));
        let any = me.any_owner();
        assert!(any.owns("x", &tags(&["rynas-machine:b"])) && any.owns("y", &[]));
        // an older rynasd's scope (no machine fields) still reads
        let old: SnapshotScope = serde_json::from_str(r#"{"tag":"t","host":"h"}"#).unwrap();
        assert!(old.machine.is_empty() && !old.legacy);
        let op: WorkerOp =
            serde_json::from_str(r#"{"op":"backup","sources":[],"tags":[],"host":"h","excludes":[]}"#).unwrap();
        assert!(matches!(op, WorkerOp::Backup { scope: None, .. }));
    }
}

#[cfg(test)]
mod b1_tests {
    use super::*;

    #[test]
    fn documents_from_before_b1_still_read() {
        let r: Retention = serde_json::from_str(r#"{"last":3,"daily":7}"#).unwrap();
        assert_eq!(r.mode, RetentionMode::Rules);
        assert_eq!((r.max_versions, r.min_versions), (0, 0));
        assert!(!Retention::thinning(30).is_empty());
        assert!(Retention { last: 0, daily: 0, ..Retention::SMART }.hourly > 0);
        let m: Maintenance = serde_json::from_str(r#"{"prune_every_days":7}"#).unwrap();
        assert_eq!((m.verify_months, m.check_time_limit_s), (0, 0));
        let c: BackupConfig = serde_json::from_str(r#"{"jobs":[]}"#).unwrap();
        assert_eq!(c.defaults, BackupDefaults::default());
        let s: BackupStatus = serde_json::from_str(r#"{"snapshots":2}"#).unwrap();
        assert!(s.restore_only.is_none() && s.verify.slice_read_ms.is_empty());
        let e: SnapshotEntry =
            serde_json::from_str(r#"{"id":"a","time_ms":1,"hostname":"h","paths":[],"tags":[]}"#).unwrap();
        assert!(e.summary.is_none());
    }

    #[test]
    fn overrides_win_over_the_defaults() {
        let g = BackupDefaults::default();
        assert_eq!(g.with(&JobOverrides::default()), g);
        assert_eq!(serde_json::to_string(&JobOverrides::default()).unwrap(), "{}");
        let o = JobOverrides { growth_bytes: Some(0), retry: Some(Retry { attempts: 5, ..Retry::TRANSFER }), ..Default::default() };
        let e = g.with(&o);
        assert_eq!(e.alerts.growth_bytes, 0);
        assert_eq!(e.alerts.spike_factor, g.alerts.spike_factor);
        assert_eq!(e.retry.attempts, 5);
    }

    #[test]
    fn protection_and_labels_are_tags() {
        let e = SnapshotEntry {
            tags: vec!["rynas".into(), PROTECTED_TAG.into(), format!("{LABEL_TAG_PREFIX}before upgrade")],
            ..Default::default()
        };
        assert!(e.is_protected());
        assert_eq!(e.label(), Some("before upgrade"));
        assert!(valid_label("before upgrade"));
        assert!(!valid_label("a,b") && !valid_label("  ") && !valid_label(&"x".repeat(LABEL_MAX + 1)));
        let op: WorkerOp = serde_json::from_str(r#"{"op":"tag","snapshot":"latest","protected":true}"#).unwrap();
        assert!(matches!(op, WorkerOp::Tag { protected: Some(true), label: None, .. }));
        let r: KeepReason = serde_json::from_str(r#"{"kind":"rule","rule":"thin_daily"}"#).unwrap();
        assert_eq!(r, KeepReason::Rule(RetentionRule::ThinDaily));
    }
}

#[cfg(test)]
mod b3_tests {
    use super::*;

    #[test]
    fn documents_from_before_b3_still_read() {
        let s: BackupStatus = serde_json::from_str(r#"{"snapshots":2}"#).unwrap();
        assert!(s.space.is_none() && s.definition.is_none() && s.adopted.is_none());
        let d: BackupDefaults = serde_json::from_str(r#"{}"#).unwrap();
        assert_eq!(d.space, SpaceSettings::default());
        let sec: DestinationSecrets = serde_json::from_str(r#"{"password":"x"}"#).unwrap();
        assert!(sec.cloud_session.is_empty() && sec.from_repository.is_empty());
        let op: WorkerOp = serde_json::from_str(r#"{"op":"space"}"#).unwrap();
        assert_eq!(op, WorkerOp::Space);
        let p: DefinitionPolicy = serde_json::from_str("{}").unwrap();
        assert!(p.store && !p.include_secrets && p.is_default());
    }

    #[test]
    fn space_overrides_and_definition_names() {
        let o = JobOverrides { min_free_bytes: Some(5), check_space: Some(false), ..Default::default() };
        let e = BackupDefaults::default().with(&o);
        assert_eq!((e.space.min_free_bytes, e.space.check_before_run), (5, false));
        assert_eq!(e.space.low_free_pct, SpaceSettings::default().low_free_pct);
        assert_eq!(definition_tag("docs"), "rynas-definition:docs");
        assert_eq!(definition_path("docs"), "/rynas-definition/docs");
        // never a job's own tag (`rynas-job:<name>`): the job's retention never sees it
        assert!(!definition_tag("docs").starts_with("rynas-job:"));
        for p in CloudProviderId::ALL {
            assert_eq!(CloudProviderId::from_rclone_type(p.rclone_type()), Some(p));
        }
        let step: CloudSignInStep = serde_json::from_str(r#"{"step":"open_link","url":"https://x"}"#).unwrap();
        assert!(matches!(step, CloudSignInStep::OpenLink { .. }));
        let a: AdoptRequest = serde_json::from_str(r#"{"job":"docs"}"#).unwrap();
        assert!(a.continue_history && a.paths.is_empty());
    }
}

#[cfg(test)]
mod b6_restore_tests {
    use super::*;

    #[test]
    fn restore_requests_from_before_b6_keep_their_meaning() {
        let r: RestoreRequest =
            serde_json::from_str(r#"{"snapshot":"latest","target":{"kind":"folder","path":"/v/r"}}"#).unwrap();
        assert_eq!(r.conflict, RestoreConflict::Overwrite);
        assert!(r.keep_paths);
        let r: RestoreRequest =
            serde_json::from_str(r#"{"snapshot":"a","target":{"kind":"original"},"conflict":"keep_both","keep_paths":false}"#)
                .unwrap();
        assert_eq!((r.conflict, r.keep_paths), (RestoreConflict::KeepBoth, false));
    }

    #[test]
    fn restored_names_keep_the_extension() {
        let d = "2026-12-15";
        assert_eq!(restored_name("report.pdf", d, 1, false), "report (restored 2026-12-15).pdf");
        assert_eq!(restored_name("report.pdf", d, 2, false), "report (restored 2026-12-15 2).pdf");
        assert_eq!(restored_name("archive.tar.gz", d, 1, false), "archive.tar (restored 2026-12-15).gz");
        assert_eq!(restored_name(".bashrc", d, 1, false), ".bashrc (restored 2026-12-15)");
        assert_eq!(restored_name("notes", d, 1, false), "notes (restored 2026-12-15)");
        assert_eq!(restored_name("photos.2024", d, 1, true), "photos.2024 (restored 2026-12-15)");
        assert_eq!(restored_name("x.", d, 1, false), "x. (restored 2026-12-15)");
        // a name at the 255-byte limit stays within it, cut between characters
        let long = format!("{}.pdf", "\u{444}".repeat(125));
        let r = restored_name(&long, d, 12, false);
        assert!(r.len() <= 255 && r.len() > 250, "{}", r.len());
        assert!(r.ends_with(" (restored 2026-12-15 12).pdf"), "{r}");
    }

    #[test]
    fn names_match_by_text_or_glob() {
        assert!(name_matches("port", "Report.PDF"));
        assert!(!name_matches("xyz", "report.pdf"));
        assert!(name_matches("*.pdf", "Report.PDF"));
        assert!(!name_matches("*.pdf", "report.pdf.bak"));
        assert!(name_matches("r?port*", "report 2024.pdf"));
        assert!(name_matches("*a*b*c*", "xaxbxcx"));
        assert!(!name_matches("*a*b*c", "xaxbxcx"));
        assert!(name_matches("*", ""));
        let op: WorkerOp = serde_json::from_str(r#"{"op":"find","pattern":"*.pdf"}"#).unwrap();
        assert!(matches!(op, WorkerOp::Find { max: 0, time_limit_s: 0, scope: None, .. }));
    }
}

#[cfg(test)]
mod b6_history_tests {
    use super::*;

    #[test]
    fn version_refs_parse_only_safe_sides() {
        assert_eq!(VersionRef::parse("current"), Some(VersionRef::Current));
        let b = VersionRef::parse("backup:docs:0a1b2c3d").unwrap();
        assert_eq!(b, VersionRef::Backup { job: "docs".into(), version: "0a1b2c3d".into() });
        assert_eq!(VersionRef::parse(&b.text()), Some(b));
        let s = VersionRef::parse("snapshot:docs.20261105T1200").unwrap();
        assert_eq!(s, VersionRef::Snapshot { name: "docs.20261105T1200".into() });
        for bad in ["", "backup:", "backup:docs", "backup::abc", "backup:docs:xyz", "backup:../x:ab", "snapshot:", "snapshot:../x", "snapshot:a/b", "snapshot:..", "other:x", "snapshot:a\nb"] {
            assert_eq!(VersionRef::parse(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn restore_tests_run_once_per_thirty_days() {
        let on = RestoreTestSettings::default();
        assert!(on.enabled && on.files == 20 && on.max_mib == 200 && on.invalid().is_none());
        let day = 86_400_000u64;
        let now = 100 * day;
        // never tested: due
        assert!(restore_test_due(&on, None, now));
        // tested 29 days ago: not yet; 30 days: due
        let last = RestoreTestResult { ms: now - 29 * day, ..Default::default() };
        assert!(!restore_test_due(&on, Some(&last), now));
        let last = RestoreTestResult { ms: now - 30 * day, ..Default::default() };
        assert!(restore_test_due(&on, Some(&last), now));
        // a mismatch counts as a test that ran: not again before 30 days
        let found = RestoreTestResult { ms: now - day, mismatched: 2, ..Default::default() };
        assert!(!restore_test_due(&on, Some(&found), now) && !found.passed());
        // a test that could not run: tried again after the next run
        let failed = RestoreTestResult { ms: now - day, error: Some("x".into()), ..Default::default() };
        assert!(restore_test_due(&on, Some(&failed), now));
        // off: never
        let off = RestoreTestSettings { enabled: false, ..on };
        assert!(!restore_test_due(&off, None, now));
        assert!(RestoreTestSettings { files: 0, ..on }.invalid().is_some());
        assert!(RestoreTestSettings { max_mib: RESTORE_TEST_MIB_MAX + 1, ..on }.invalid().is_some());
        // a job saved before B6 part 3 has the test on; the default is not written
        let j: RestoreTestSettings = serde_json::from_str("{}").unwrap();
        assert_eq!(j, on);
    }

    #[test]
    fn samples_leave_out_the_nas_own_folders() {
        for n in ["#snapshot", "#recycle", "@eaDir", ".rynas-restore-x"] {
            assert!(sample_excluded(n), "{n}");
        }
        for n in ["docs", "snapshot", "recycle", ".hidden"] {
            assert!(!sample_excluded(n), "{n}");
        }
        let op: WorkerOp = serde_json::from_str(r#"{"op":"history","path":"/volume1/docs/a.txt"}"#).unwrap();
        assert!(matches!(op, WorkerOp::History { scope: None, .. }));
        let op: WorkerOp = serde_json::from_str(r#"{"op":"sample","snapshots":["ab"],"n":20,"max_bytes":1}"#).unwrap();
        assert!(matches!(op, WorkerOp::Sample { n: 20, .. }));
    }
}
