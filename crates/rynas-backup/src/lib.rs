//! Backups to another NAS, a local or USB disk and the cloud (D-BACKUP).
//!
//! - [`domain`]: the `backup` configuration key (jobs), checked and normalized; it renders
//!   no file (the scheduler key holds each job's task `backup-<job>`).
//! - [`repo`]: a job's destination and unsealed secrets → the worker's [`RepoSpec`].
//! - [`runner`]: starts `rynas-backup-worker` (in a transient systemd unit with its own
//!   memory limit and the idle priorities, or as a plain child), feeds it the request,
//!   streams its events and cancels it.
//! - [`status`]: what each job's last run left (`<state>/backup/<job>.json`).
//! - B1 ("versions you can trust", one module per package of
//!   `docs/backup/b1-work-packages.md`): [`retention`] (A), [`verify`] (B), [`history`]
//!   (C), [`alerts`] (D).
//! - B2 ("apps and settings", `docs/backup/b2-work-packages.md`): [`apps`] (A), [`dumps`]
//!   (B).
//! - B3 ("destinations and re-attach", `docs/backup/b3-work-packages.md`): [`cloud`] (A),
//!   [`space`] (B), [`definition`] (C), [`adopt`] (D).
//! - B6 (part 1, recovery kit and keys): [`recovery`] (the repository for stock restic).
//!
//! [`RepoSpec`]: rynas_api_types::backup::RepoSpec

pub mod adopt;
pub mod alerts;
pub mod apps;
pub mod cloud;
pub mod definition;
pub mod domain;
pub mod dumps;
pub mod history;
pub mod recovery;
pub mod removable;
pub mod repo;
pub mod retention;
pub mod runner;
pub mod space;
pub mod status;
pub mod textdiff;
pub mod verify;
pub mod versions_share;

pub use domain::{BackupDomain, normalize_job, valid_job_name};
pub use repo::{JobSecrets, repo_key, repo_spec};
pub use runner::{Launch, Limits, run_worker};

/// The snapshot tag of a job's snapshots.
pub fn job_tag(job: &str) -> String {
    format!("rynas-job:{job}")
}

/// The scheduler task of a job.
pub fn task_id_of(job: &str) -> String {
    format!("backup-{job}")
}

/// Where the worker is installed.
pub const WORKER: &str = "/usr/libexec/rynas/rynas-backup-worker";
