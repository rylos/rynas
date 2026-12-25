//! B1 retention, NAS side (package A — docs/backup/b1-work-packages.md): checks of a job's
//! [`Retention`] when it is saved, when it is on hold ([`hold_after`]) and when it runs
//! before a run ([`early_due`]). The engine itself is
//! [`rynas_api_types::backup::retention`] (shared with the worker and the web interface).

use rynas_api_types::backup::{BackupStatus, Retention, RetentionHold, RetentionMode, RunStats};

/// Highest cap and floor accepted.
pub const MAX_VERSIONS_LIMIT: u32 = 100_000;

/// Whether a job may be saved with these rules. A cap below the floor is a warning of the
/// plan, not an error (the floor wins).
pub fn validate(r: &Retention) -> Result<(), String> {
    // the calendar rules are bounded by the domain (10 000 each), with the emptiness check
    if r.max_versions > MAX_VERSIONS_LIMIT || r.min_versions > MAX_VERSIONS_LIMIT {
        return Err(format!("at most {MAX_VERSIONS_LIMIT} versions"));
    }
    if r.mode == RetentionMode::Thinning && r.max_versions == 0 {
        // the preset removes only above the cap: without one it never removes anything
        return Err("the thinning preset needs a maximum number of versions".into());
    }
    Ok(())
}

/// The hold after the backup step of a run that could not read `unread` items (`first`: one
/// of them): set, or kept with its first date, while the newest version misses files; gone
/// with the first step that finished and read everything. A step that did not finish says
/// nothing about the files it did not reach: the hold stays as it was.
pub fn hold_after(
    previous: Option<RetentionHold>,
    unread: u64,
    first: &str,
    finished: bool,
    now_ms: u64,
) -> Option<RetentionHold> {
    if unread == 0 {
        return previous.filter(|_| !finished);
    }
    Some(RetentionHold {
        since_ms: previous.as_ref().map_or(now_ms, |h| h.since_ms),
        count: unread,
        first: first.to_string(),
        waiting: previous.map_or(0, |h| h.waiting),
    })
}

/// Whether a run refused for the destination's space may apply the retention first: only what
/// the last good run left due. Not on hold, not after a run that failed (its sources may be
/// away: the older versions are what is left), and once after each good run: a job refused
/// for weeks must not lose its versions one by one while it writes no new one. `runs`: the
/// job's history, newest first.
pub fn early_due(st: &BackupStatus, runs: &[RunStats]) -> bool {
    let refused = |r: &&RunStats| r.error.as_deref().is_some_and(crate::alerts::space_refusal);
    st.retention_hold.is_none()
        && st.last_ok_ms.is_some_and(|ok| st.retention_early_ms.is_none_or(|e| e < ok))
        && runs.iter().find(|r| !refused(r)).is_some_and(|r| r.ok)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_hold_lasts_until_a_run_reads_everything() {
        assert_eq!(hold_after(None, 0, "", true, 5), None);
        let h = hold_after(None, 2, "/v/a: Input/output error", true, 5).unwrap();
        assert_eq!((h.since_ms, h.count, h.first.as_str(), h.waiting), (5, 2, "/v/a: Input/output error", 0));
        // months later the same file: the date stays, the count and the file follow the run
        let h = hold_after(Some(RetentionHold { waiting: 7, ..h }), 1, "/v/b: denied", true, 900).unwrap();
        assert_eq!((h.since_ms, h.count, h.first.as_str(), h.waiting), (5, 1, "/v/b: denied", 7));
        // a run that failed or was cancelled before it read everything releases nothing, and
        // one that failed after an unread file holds
        assert_eq!(hold_after(Some(h.clone()), 0, "", false, 950), Some(h.clone()));
        assert!(hold_after(None, 1, "x", false, 950).is_some());
        assert_eq!(hold_after(Some(h), 0, "", true, 1000), None);
    }

    #[test]
    fn the_early_retention_only_follows_a_good_run() {
        let run = |ok, error: Option<&str>| RunStats { ok, error: error.map(str::to_string), ..Default::default() };
        let full = "not enough free space at the destination (backup_destination_full): 1 B free";
        let st = BackupStatus { last_ok_ms: Some(100), ..Default::default() };
        assert!(early_due(&st, &[run(true, None)]));
        // refused before, but not applied then (it failed): still due
        assert!(early_due(&st, &[run(false, Some(full)), run(true, None)]));
        // applied since the last good run: not again until the next one
        assert!(!early_due(&BackupStatus { retention_early_ms: Some(150), ..st.clone() }, &[run(true, None)]));
        assert!(early_due(&BackupStatus { retention_early_ms: Some(50), ..st.clone() }, &[run(true, None)]));
        // a source was away at the last real run, also with refused ones after it
        let gone = run(false, Some("not backed up, the folder is not there: /v/docs"));
        assert!(!early_due(&st, &[gone.clone(), run(true, None)]));
        assert!(!early_due(&st, &[run(false, Some(full)), gone, run(true, None)]));
        // on hold, never ran, unknown history
        let held = BackupStatus { retention_hold: Some(RetentionHold::default()), ..st.clone() };
        assert!(!early_due(&held, &[run(true, None)]));
        assert!(!early_due(&BackupStatus::default(), &[]));
        assert!(!early_due(&st, &[]));
    }

    #[test]
    fn caps_are_bounded() {
        assert!(validate(&Retention::SMART).is_ok());
        assert!(validate(&Retention::thinning(33)).is_ok());
        assert!(validate(&Retention::thinning(MAX_VERSIONS_LIMIT + 1)).is_err());
        // the maintainer's four jobs: thinning with caps 26 to 33
        assert!((26..=33).all(|n| validate(&Retention::thinning(n)).is_ok()));
        // the preset without a cap never removes: refused; everything kept is a choice
        assert!(validate(&Retention::thinning(0)).is_err());
        assert!(validate(&Retention { mode: RetentionMode::All, ..Retention::thinning(0) }).is_ok());
        assert!(validate(&Retention { max_versions: 3, min_versions: 9, ..Retention::thinning(0) }).is_ok());
    }
}
