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
use crate::scheduler::{NotifyPolicy, TaskRun, TaskTrigger};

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
}

impl Retention {
    /// Smart recycle: a week of daily copies, a month of weeklies, a year of monthlies.
    pub const SMART: Retention = Retention {
        last: 3,
        hourly: 24,
        daily: 7,
        weekly: 4,
        monthly: 12,
        yearly: 3,
    };

    pub fn is_empty(&self) -> bool {
        self.last == 0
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
}

/// Where a restore writes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RestoreTarget {
    /// Back where it was: existing files with other contents are replaced.
    Original,
    /// Into this folder (created when missing), keeping the snapshot's path below it.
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
}

/// `POST /api/v1/backup/restic/jobs/{name}/check`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct CheckRequest {
    /// Share of the data read back (0: structure only, 100: everything).
    #[serde(default)]
    pub read_percent: u8,
}

/// `POST /api/v1/backup/restic/jobs/{name}/preview-retention`: what forget would remove now.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct RetentionPreview {
    pub keep: Vec<SnapshotEntry>,
    pub remove: Vec<SnapshotEntry>,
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
    Forgot {
        keep: Vec<SnapshotEntry>,
        remove: Vec<SnapshotEntry>,
    },
    Pruned {
        removed_packs: u64,
        freed_bytes: u64,
    },
    Checked {
        errors: Vec<String>,
        warnings: Vec<String>,
    },
    Snapshots { list: Vec<SnapshotEntry> },
    Entries { list: Vec<NodeEntry> },
    Restored { files: u64, bytes: u64 },
    Dumped { bytes: u64 },
    Stats { bytes: u64, files: u64 },
    KeyAdded { id: String },
    KeyRemoved,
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
