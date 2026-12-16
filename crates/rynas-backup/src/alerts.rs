//! B1 growth and change-spike alerts, and the automatic retry (docs/backup/b1-work-packages.md,
//! package D): checks of the global defaults and a job's overrides, the pure evaluation of a
//! run against its thresholds and learned baseline, the alerts stored into the run's history
//! entry, and the failures no retry can fix. rynasd raises the notifications
//! (`crates/rynasd/src/restic_backup/alerts.rs`); the scheduler's gate asks
//! [`effective_retry`] and [`retry_may_help`] when a backup run failed.

use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

use rynas_api_types::backup::{
    AlertKind, AlertSettings, BackupAlert, BackupConfig, BackupDefaults, BackupStatus, JobOverrides, RunStats,
};
use rynas_api_types::scheduler::Retry;

use crate::{history, status, valid_job_name};

/// Most automatic retries of one run (the scheduler's bound of a run policy).
pub const MAX_RETRY_ATTEMPTS: u8 = 10;
/// Longest wait before the first retry (the scheduler's bound).
pub const MAX_RETRY_DELAY_S: u32 = 86_400;
/// Longest wait between two retries (the scheduler's bound).
pub const MAX_RETRY_MAX_DELAY_S: u32 = 7 * 86_400;
/// Largest file change threshold, in percent of the previous version's files.
pub const MAX_CHANGE_PCT: u32 = 1000;
/// Largest change spike factor.
pub const MAX_SPIKE_FACTOR: u32 = 1000;
/// The learned baseline: the median of at most this many of the newest successful runs
/// (so `baseline_runs` is at most this).
pub const BASELINE_WINDOW: usize = 30;
/// A baseline below this counts as this: on a share that barely changes (median 0) a run
/// adding a few megabytes is no spike.
pub const SPIKE_MIN_BYTES: u64 = 10_000_000;
/// The same floor for the changed files.
pub const SPIKE_MIN_FILES: u64 = 100;
/// The changed-files alert needs at least this many changed files, whatever the share.
pub const CHANGES_MIN_FILES: u64 = 20;

/// A value that may not be saved: the field (as the document names it) and why.
pub type Invalid = (&'static str, String);

/// Whether the global defaults may be saved.
pub fn validate_defaults(d: &BackupDefaults) -> Result<(), String> {
    check_defaults(d).map_err(|(_, e)| e)
}

/// [`validate_defaults`] with the field at fault (`alerts.change_pct`, `retry.attempts`…).
pub fn check_defaults(d: &BackupDefaults) -> Result<(), Invalid> {
    let a = &d.alerts;
    check_change_pct(a.change_pct).map_err(|e| ("alerts.change_pct", e))?;
    check_spike_factor(a.spike_factor).map_err(|e| ("alerts.spike_factor", e))?;
    check_baseline_runs(a.baseline_runs).map_err(|e| ("alerts.baseline_runs", e))?;
    check_retry(&d.retry).map_err(|(f, e)| (if f == "attempts" { "retry.attempts" } else { "retry.delay_s" }, e))
}

/// Whether a job's overrides may be saved.
pub fn validate_overrides(o: &JobOverrides) -> Result<(), String> {
    check_overrides(o).map_err(|(_, e)| e)
}

/// [`validate_overrides`] with the field at fault (`overrides.change_pct`…).
pub fn check_overrides(o: &JobOverrides) -> Result<(), Invalid> {
    if let Some(p) = o.change_pct {
        check_change_pct(p).map_err(|e| ("overrides.change_pct", e))?;
    }
    if let Some(f) = o.spike_factor {
        check_spike_factor(f).map_err(|e| ("overrides.spike_factor", e))?;
    }
    if let Some(n) = o.baseline_runs {
        check_baseline_runs(n).map_err(|e| ("overrides.baseline_runs", e))?;
    }
    match &o.retry {
        Some(r) => check_retry(r).map_err(|(f, e)| {
            (if f == "attempts" { "overrides.retry.attempts" } else { "overrides.retry.delay_s" }, e)
        }),
        None => Ok(()),
    }
}

fn check_change_pct(p: u32) -> Result<(), String> {
    if p > MAX_CHANGE_PCT {
        return Err(format!("the file change alert is 0 (off) to {MAX_CHANGE_PCT} percent"));
    }
    Ok(())
}

fn check_spike_factor(f: u32) -> Result<(), String> {
    if f == 1 || f > MAX_SPIKE_FACTOR {
        return Err(format!("the change spike alert is 0 (off) or 2 to {MAX_SPIKE_FACTOR} times the usual"));
    }
    Ok(())
}

fn check_baseline_runs(n: u32) -> Result<(), String> {
    if !(1..=BASELINE_WINDOW as u32).contains(&n) {
        return Err(format!("the usual changes are learned from 1 to {BASELINE_WINDOW} runs"));
    }
    Ok(())
}

/// The retry's bounds; the error names `attempts` or `delay_s`.
fn check_retry(r: &Retry) -> Result<(), Invalid> {
    if r.attempts > MAX_RETRY_ATTEMPTS {
        return Err(("attempts", format!("at most {MAX_RETRY_ATTEMPTS} automatic retries")));
    }
    if r.delay_s > MAX_RETRY_DELAY_S || r.max_delay_s > MAX_RETRY_MAX_DELAY_S {
        return Err(("delay_s", "the first retry waits at most one day, two retries at most 7 days apart".into()));
    }
    Ok(())
}

/// The retry of a failed run of `job`: the configuration's defaults with the job's
/// overrides; `None` when the job is not in `config`.
pub fn effective_retry(config: &BackupConfig, job: &str) -> Option<Retry> {
    config
        .jobs
        .iter()
        .find(|j| j.name == job)
        .map(|j| config.defaults.with(&j.overrides).retry)
}

/// Words of a repository that opens with no key for the given password (rustic's error
/// `C002`; the worker passes its text on).
const WRONG_PASSWORD: [&str; 2] = ["No suitable key found", "seems to be incorrect"];

/// A run error no retry can fix: the repository's password is wrong.
pub fn permanent_failure(error: &str) -> bool {
    WRONG_PASSWORD.iter().any(|w| error.contains(w))
}

/// A run refused because the destination lacks free space (B3,
/// `backup_destination_full`): a retry minutes later would only be refused again (and
/// notify again); the next scheduled run measures anew.
pub fn space_refusal(error: &str) -> bool {
    error.contains(rynas_api_types::error_codes::BACKUP_DESTINATION_FULL)
}

/// Whether retrying the failed run that started at `run_start_ms` may help, from the job's
/// status: not for a job in restore-only (its runs are refused until an administrator
/// acknowledges), a wrong repository password, nor a run refused for the destination's free
/// space (the next scheduled run tries again). An error left by an earlier run (ended before
/// this start) does not count.
pub fn retry_may_help(st: &BackupStatus, run_start_ms: Option<u64>) -> bool {
    if st.restore_only.is_some() {
        return false;
    }
    let this_run = match (st.last_end_ms, run_start_ms) {
        (Some(end), Some(start)) => end >= start,
        (Some(_), None) => true,
        (None, _) => false,
    };
    !(this_run && st.last_error.as_deref().is_some_and(|e| permanent_failure(e) || space_refusal(e)))
}

/// New + changed + removed files of a run.
pub fn changed_files(r: &RunStats) -> u64 {
    r.files_new.saturating_add(r.files_changed).saturating_add(r.files_removed)
}

/// Files of the previous version (this one's total − new + removed); 0 for a first run.
pub fn previous_files(r: &RunStats) -> u64 {
    r.files_total.saturating_add(r.files_removed).saturating_sub(r.files_new)
}

/// What a job usually changes: the medians of its newest successful runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Baseline {
    pub bytes: u64,
    pub files: u64,
    pub runs: usize,
}

/// The learned baseline of `history` (newest first), once it holds `baseline_runs`
/// successful runs that had a previous version (a job's first, full run says nothing about
/// its usual changes).
pub fn baseline(history: &[RunStats], settings: &AlertSettings) -> Option<Baseline> {
    let runs: Vec<&RunStats> = history
        .iter()
        .filter(|r| r.ok && previous_files(r) > 0)
        .take(BASELINE_WINDOW)
        .collect();
    if runs.is_empty() || runs.len() < settings.baseline_runs.max(1) as usize {
        return None;
    }
    Some(Baseline {
        bytes: median(runs.iter().map(|r| r.bytes_added).collect()),
        files: median(runs.iter().map(|r| changed_files(r)).collect()),
        runs: runs.len(),
    })
}

fn median(mut v: Vec<u64>) -> u64 {
    v.sort_unstable();
    let n = v.len();
    match n {
        0 => 0,
        _ if n % 2 == 1 => v[n / 2],
        _ => {
            let (a, b) = (v[n / 2 - 1], v[n / 2]);
            a / 2 + b / 2 + (a % 2 + b % 2) / 2
        }
    }
}

/// `pct` percent of `n`, rounded down.
fn pct_of(n: u64, pct: u32) -> u64 {
    (u128::from(n) * u128::from(pct) / 100).min(u128::from(u64::MAX)) as u64
}

/// The alerts `run` raises against `settings` and the job's earlier runs (`history`,
/// newest first, `run` not in it). Only a successful run is measured:
///
/// - growth: it added more than `growth_bytes`;
/// - file changes: new + changed + removed files above `change_pct` of the previous
///   version's files;
/// - change spike: it added more than `spike_factor` × the learned baseline's bytes, or
///   changed more than `spike_factor` × its files (a mass rename adds few bytes, encryption
///   many); one alert, by bytes when both. Only once the baseline is learned.
pub fn evaluate(run: &RunStats, history: &[RunStats], settings: &AlertSettings) -> Vec<BackupAlert> {
    let mut out = Vec::new();
    if !run.ok {
        return out;
    }
    if settings.growth_bytes > 0 && run.bytes_added > settings.growth_bytes {
        out.push(BackupAlert { kind: AlertKind::Growth, value: run.bytes_added, threshold: settings.growth_bytes, files: false });
    }
    let (changes, previous) = (changed_files(run), previous_files(run));
    if settings.change_pct > 0 && previous > 0 {
        // a share of a handful of files is noise ("100 % changed" on a one-file job)
        let threshold = pct_of(previous, settings.change_pct).max(CHANGES_MIN_FILES - 1);
        if changes > threshold {
            out.push(BackupAlert { kind: AlertKind::FileChanges, value: changes, threshold, files: true });
        }
    }
    if settings.spike_factor > 0
        && previous > 0
        && let Some(b) = baseline(history, settings)
    {
        let f = u64::from(settings.spike_factor);
        let bytes = b.bytes.max(SPIKE_MIN_BYTES).saturating_mul(f);
        let files = b.files.max(SPIKE_MIN_FILES).saturating_mul(f);
        if run.bytes_added > bytes {
            out.push(BackupAlert { kind: AlertKind::ChangeSpike, value: run.bytes_added, threshold: bytes, files: false });
        } else if changes > files {
            out.push(BackupAlert { kind: AlertKind::ChangeSpike, value: changes, threshold: files, files: true });
        }
    }
    out
}

/// Stores `alerts` into the run of `job` that started at `started_ms` (its history entry,
/// and the status' `last_run_stats` when that is the run). Answers the stored run (`None`:
/// not in the history).
pub fn store(state_dir: &Path, job: &str, started_ms: u64, alerts: &[BackupAlert]) -> std::io::Result<Option<RunStats>> {
    if !valid_job_name(job) {
        return Err(std::io::Error::other("invalid job name"));
    }
    let mut runs = history::read(state_dir, job);
    let Some(run) = runs.iter_mut().find(|r| r.started_ms == started_ms) else {
        return Ok(None);
    };
    run.alerts = alerts.to_vec();
    let stored = run.clone();
    // the history file of `history` (`<job>.runs.json`), written whole
    let p = status::dir(state_dir).join(format!("{job}.runs.json"));
    let tmp = p.with_extension("json.tmp");
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&tmp)?;
    f.write_all(&serde_json::to_vec(&runs).map_err(std::io::Error::other)?)?;
    f.sync_all()?;
    std::fs::rename(tmp, p)?;
    let mut st = status::read(state_dir, job);
    if st.last_run_stats.as_ref().is_some_and(|r| r.started_ms == started_ms) {
        st.last_run_stats = Some(stored.clone());
        status::write(state_dir, job, &st)?;
    }
    Ok(Some(stored))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rynas_api_types::backup::{BackupJob, RestoreOnly, RestoreOnlyCause};

    /// A successful run of a share of `total` files that added `bytes`.
    fn run(started_ms: u64, total: u64, new: u64, changed: u64, removed: u64, bytes: u64) -> RunStats {
        RunStats {
            started_ms,
            ended_ms: started_ms + 1000,
            ok: true,
            attempt: 1,
            files_new: new,
            files_changed: changed,
            files_removed: removed,
            files_total: total,
            bytes_added: bytes,
            ..Default::default()
        }
    }

    /// Ten ordinary daily runs of a 10 000-file share (newest first), after the first full one.
    fn ordinary() -> Vec<RunStats> {
        let mut h: Vec<RunStats> =
            (1..=10u64).rev().map(|d| run(d * 86_400_000, 10_000, 5, 20 + d, 2, 30_000_000 + d * 1_000_000)).collect();
        h.push(run(0, 10_000, 10_000, 0, 0, 40_000_000_000));
        h
    }

    fn job(name: &str, overrides: JobOverrides) -> BackupJob {
        let mut j: BackupJob = serde_json::from_value(serde_json::json!({
            "name": name, "sources": [], "destination": {"kind": "local", "path": "/media/usb/b"}
        }))
        .unwrap();
        j.overrides = overrides;
        j
    }

    #[test]
    fn retry_and_thresholds_are_checked() {
        assert!(validate_defaults(&BackupDefaults::default()).is_ok());
        let o = JobOverrides { retry: Some(Retry { attempts: MAX_RETRY_ATTEMPTS + 1, ..Retry::TRANSFER }), ..Default::default() };
        assert_eq!(check_overrides(&o).unwrap_err().0, "overrides.retry.attempts");
        assert!(validate_overrides(&o).is_err());
        let o = JobOverrides { retry: Some(Retry { delay_s: 2 * 86_400, ..Retry::TRANSFER }), ..Default::default() };
        assert_eq!(check_overrides(&o).unwrap_err().0, "overrides.retry.delay_s");
        let mut d = BackupDefaults::default();
        d.alerts.spike_factor = 1;
        assert_eq!(check_defaults(&d).unwrap_err().0, "alerts.spike_factor");
        d.alerts.spike_factor = 0;
        d.alerts.baseline_runs = 0;
        assert_eq!(check_defaults(&d).unwrap_err().0, "alerts.baseline_runs");
        d.alerts.baseline_runs = 5;
        d.alerts.change_pct = MAX_CHANGE_PCT + 1;
        assert!(validate_defaults(&d).is_err());
        d.alerts.change_pct = 50;
        d.retry.attempts = MAX_RETRY_ATTEMPTS + 1;
        assert_eq!(check_defaults(&d).unwrap_err().0, "retry.attempts");
        assert!(evaluate(&RunStats::default(), &[], &AlertSettings::default()).is_empty());
    }

    #[test]
    fn an_ordinary_run_raises_nothing() {
        let h = ordinary();
        let r = run(11 * 86_400_000, 10_003, 5, 25, 2, 33_000_000);
        assert!(evaluate(&r, &h, &AlertSettings::default()).is_empty());
        // the first, full run is not part of the baseline
        let b = baseline(&h, &AlertSettings::default()).unwrap();
        assert_eq!((b.runs, b.bytes), (10, 35_500_000));
    }

    #[test]
    fn growth_over_the_absolute_threshold() {
        let r = run(5, 10_000, 1, 0, 0, 600_000_000);
        let a = evaluate(&r, &[], &AlertSettings::default());
        assert_eq!(a, [BackupAlert { kind: AlertKind::Growth, value: 600_000_000, threshold: 500_000_000, files: false }]);
        // 0: off
        let off = AlertSettings { growth_bytes: 0, ..Default::default() };
        assert!(evaluate(&r, &[], &off).is_empty());
        // a failed run is not measured
        assert!(evaluate(&RunStats { ok: false, ..r }, &[], &AlertSettings::default()).is_empty());
    }

    #[test]
    fn file_changes_relative_to_the_previous_version() {
        // previous version 1000 files: 300 new + 200 changed + 100 removed = 600 > 50 %
        let r = run(5, 1200, 300, 200, 100, 1000);
        let a = evaluate(&r, &[], &AlertSettings::default());
        assert_eq!(a, [BackupAlert { kind: AlertKind::FileChanges, value: 600, threshold: 500, files: true }]);
        // a first run (no previous version) changes nothing
        assert!(evaluate(&run(5, 1000, 1000, 0, 0, 1000), &[], &AlertSettings::default()).is_empty());
        // a one-file job whose file changed: 100 %, but below the minimum count
        assert!(evaluate(&run(5, 1, 0, 1, 0, 1000), &[], &AlertSettings::default()).is_empty());
        // 30 files all changed: above the minimum
        assert_eq!(evaluate(&run(5, 30, 0, 30, 0, 1000), &[], &AlertSettings::default())[0].kind, AlertKind::FileChanges);
    }

    /// Package D's done-when: a mass rename of a share (every file gone under its old name
    /// and new under the new one, with its data re-written as when it is encrypted) raises the
    /// change spike once.
    #[test]
    fn a_mass_rename_raises_the_spike_once() {
        let h = ordinary();
        let s = AlertSettings { growth_bytes: 0, change_pct: 0, ..Default::default() };
        // 8000 renamed files: 8000 new, 8000 removed, 2 GB written
        let r = run(11 * 86_400_000, 10_000, 8000, 0, 8000, 2_000_000_000);
        let a = evaluate(&r, &h, &s);
        assert_eq!(a, [BackupAlert { kind: AlertKind::ChangeSpike, value: 2_000_000_000, threshold: 355_000_000, files: false }]);
        // a plain rename deduplicates its data: the spike comes from the file count
        let r = run(11 * 86_400_000, 10_000, 8000, 0, 8000, 1_000_000);
        let a = evaluate(&r, &h, &s);
        assert_eq!(a, [BackupAlert { kind: AlertKind::ChangeSpike, value: 16_000, threshold: 1000, files: true }]);
        // the next ordinary run does not raise it again
        let mut h2 = h.clone();
        h2.insert(0, r);
        assert!(evaluate(&run(12 * 86_400_000, 10_000, 5, 25, 2, 33_000_000), &h2, &s).is_empty());
        // with every alert on, the same run raises each kind once
        let a = evaluate(&run(11 * 86_400_000, 10_000, 8000, 0, 8000, 2_000_000_000), &h, &AlertSettings::default());
        let kinds: Vec<AlertKind> = a.iter().map(|a| a.kind).collect();
        assert_eq!(kinds, [AlertKind::Growth, AlertKind::FileChanges, AlertKind::ChangeSpike]);
    }

    #[test]
    fn no_spike_before_the_baseline_is_learned() {
        // 3 runs and the first one
        let h: Vec<RunStats> = ordinary().into_iter().skip(7).collect();
        let r = run(11 * 86_400_000, 10_000, 8000, 0, 8000, 2_000_000_000);
        let s = AlertSettings { growth_bytes: 0, change_pct: 0, ..Default::default() };
        assert!(evaluate(&r, &h, &s).is_empty());
        let s = AlertSettings { baseline_runs: 3, ..s };
        assert_eq!(evaluate(&r, &h, &s).len(), 1);
        // a quiet share (median 0) is measured against the floor, not against nothing
        let quiet: Vec<RunStats> = (1..=6u64).rev().map(|d| run(d, 500, 0, 0, 0, 0)).collect();
        assert!(evaluate(&run(9, 500, 3, 2, 0, 5_000_000), &quiet, &s).is_empty());
        assert_eq!(evaluate(&run(9, 500, 3, 2, 0, 200_000_000), &quiet, &s)[0].threshold, 10 * SPIKE_MIN_BYTES);
    }

    #[test]
    fn a_job_override_wins_over_the_default() {
        let d = BackupDefaults::default();
        let o = JobOverrides {
            growth_bytes: Some(100_000_000),
            retry: Some(Retry { attempts: 5, ..Retry::TRANSFER }),
            ..Default::default()
        };
        let r = run(5, 10_000, 1, 0, 0, 200_000_000);
        assert!(evaluate(&r, &[], &d.alerts).is_empty());
        assert_eq!(evaluate(&r, &[], &d.with(&o).alerts)[0].threshold, 100_000_000);
        let c = BackupConfig { jobs: vec![job("a", o), job("b", JobOverrides::default())], defaults: d, ..Default::default() };
        assert_eq!(effective_retry(&c, "a").map(|r| r.attempts), Some(5));
        assert_eq!(effective_retry(&c, "b"), Some(Retry::TRANSFER));
        assert_eq!(effective_retry(&c, "c"), None);
    }

    #[test]
    fn wrong_password_and_restore_only_are_not_retried() {
        let wrong = "`rustic_core` experienced an error related to `credentials`.\n\nMessage:\nThe password that has been entered, seems to be incorrect. No suitable key found for the given password.";
        let st = BackupStatus { last_end_ms: Some(2000), last_error: Some(wrong.into()), ..Default::default() };
        assert!(!retry_may_help(&st, Some(1000)));
        // an error of an earlier run does not decide for this one
        assert!(retry_may_help(&st, Some(3000)));
        let st = BackupStatus { last_end_ms: Some(2000), last_error: Some("connection reset by peer".into()), ..Default::default() };
        assert!(retry_may_help(&st, Some(1000)));
        let st = BackupStatus {
            restore_only: Some(RestoreOnly { since_ms: 1, cause: RestoreOnlyCause::Check, errors: vec![] }),
            ..Default::default()
        };
        assert!(!retry_may_help(&st, Some(1000)));
        // B3: a run refused for the destination's space waits for the next schedule
        let full = "not enough free space at the destination (backup_destination_full): 500 B free, the run needs at least 1.0 GB";
        let st = BackupStatus { last_end_ms: Some(2000), last_error: Some(full.into()), ..Default::default() };
        assert!(!retry_may_help(&st, Some(1000)));
        assert!(retry_may_help(&st, Some(3000)));
    }

    #[test]
    fn alerts_are_stored_into_the_run() {
        let t = tempfile::tempdir().unwrap();
        let r = run(42, 10, 1, 0, 0, 5);
        history::push(t.path(), "docs", run(1, 10, 10, 0, 0, 5)).unwrap();
        history::push(t.path(), "docs", r.clone()).unwrap();
        let st = BackupStatus { last_run_stats: Some(r), ..Default::default() };
        status::write(t.path(), "docs", &st).unwrap();
        let a = [BackupAlert { kind: AlertKind::Growth, value: 9, threshold: 1, files: false }];
        assert!(store(t.path(), "docs", 42, &a).unwrap().is_some());
        let h = history::read(t.path(), "docs");
        assert_eq!((h[0].alerts.len(), h[1].alerts.len()), (1, 0));
        assert_eq!(status::read(t.path(), "docs").last_run_stats.unwrap().alerts.len(), 1);
        assert!(store(t.path(), "docs", 7, &a).unwrap().is_none());
    }
}