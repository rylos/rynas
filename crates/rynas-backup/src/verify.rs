//! B1 rotating data verification, NAS side (docs/backup/b1-work-packages.md, package B):
//! which slices the next check reads, the coverage shown in the view, the state a
//! verification leaves, and the checks of a job's [`Maintenance`]. The state lives in
//! [`BackupStatus::verify`]; the worker reads the slices
//! ([`rynas_api_types::backup::WorkerOp::Verify`]).

use rynas_api_types::backup::{
    BackupStatus, MONTH_DAYS, Maintenance, RestoreOnly, RestoreOnlyCause, VERIFY_SLICES, VerifyCoverage,
};

/// Longest verification window, months.
pub const MAX_VERIFY_MONTHS: u32 = 120;
/// Longest time limit of one check (a day).
pub const MAX_TIME_LIMIT_S: u32 = 86_400;
/// Shortest time limit of one check: the structure check alone takes a while.
pub const MIN_TIME_LIMIT_S: u32 = 60;
/// Most errors kept in [`RestoreOnly::errors`].
pub const MAX_ERRORS: usize = 50;

/// Whether a job may be saved with these maintenance settings.
pub fn validate(m: &Maintenance) -> Result<(), String> {
    if m.verify_months > MAX_VERIFY_MONTHS {
        return Err(format!("verification window of at most {MAX_VERIFY_MONTHS} months"));
    }
    if m.check_time_limit_s > MAX_TIME_LIMIT_S {
        return Err("a check time limit of at most a day".into());
    }
    if m.check_time_limit_s > 0 && m.check_time_limit_s < MIN_TIME_LIMIT_S {
        return Err(format!("a check time limit of at least {MIN_TIME_LIMIT_S} seconds"));
    }
    if m.verify_months > 0 && m.check_every_days == 0 {
        return Err("the rotating data verification needs a scheduled check".into());
    }
    if m.verify_months > 0 && f64::from(m.check_every_days) > f64::from(m.verify_months) * MONTH_DAYS {
        return Err("the checks must run at least once in the verification window".into());
    }
    Ok(())
}

/// The next rotating verification: `(from, max)` slices for
/// [`rynas_api_types::backup::WorkerOp::Verify`], or `None` when the job does not rotate
/// (`verify_months` 0 and no time limit: the random share of before B1). `max` reads the
/// whole repository once in `verify_months` given `check_every_days`; with only a time
/// limit, every slice (the limit stops the check).
pub fn next_slices(m: &Maintenance, st: &BackupStatus) -> Option<(u32, u32)> {
    if m.verify_months == 0 && m.check_time_limit_s == 0 {
        return None;
    }
    Some((st.verify.next_slice % VERIFY_SLICES, m.verify_slices_per_check()))
}

/// Length of the window, milliseconds.
fn window_ms(months: u32) -> u64 {
    (f64::from(months) * MONTH_DAYS * 86_400_000.0) as u64
}

/// "100 % read in the last N months" for the view (`None`: not rotating).
pub fn coverage(m: &Maintenance, st: &BackupStatus, now_ms: u64) -> Option<VerifyCoverage> {
    if m.verify_months == 0 {
        return None;
    }
    let since = now_ms.saturating_sub(window_ms(m.verify_months));
    let reads = &st.verify.slice_read_ms;
    let read = |i: usize| reads.get(i).copied().unwrap_or(0);
    let slices_read = (0..VERIFY_SLICES as usize).filter(|&i| read(i) > 0 && read(i) >= since).count() as u32;
    let oldest_read_ms = (0..VERIFY_SLICES as usize).map(read).filter(|&t| t > 0).min();
    Some(VerifyCoverage {
        window_months: m.verify_months,
        slices_read,
        total_slices: VERIFY_SLICES,
        oldest_read_ms,
        read_estimate: st.repository_bytes.map(|b| m.check_read_bytes(b)),
    })
}

/// What a verification answered by the worker.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Outcome {
    /// Slices read without error.
    pub slices: Vec<u32>,
    /// Where the next verification starts.
    pub next: u32,
    /// Slices attempted (read, with or without error), from the start slice.
    pub attempted: u32,
    pub read_bytes: u64,
    pub duration_s: u64,
    pub stopped_at_limit: bool,
    pub errors: Vec<String>,
}

/// The status after a verification that started at slice `from`: each good slice's read
/// time, the next slice, the last figures, the full pass when the rotation went past the
/// last slice, and restore-only on errors (kept from an earlier check if already set).
/// Answers whether the job has just entered restore-only.
pub fn record(st: &mut BackupStatus, from: u32, o: &Outcome, now_ms: u64) -> bool {
    let v = &mut st.verify;
    if v.slice_read_ms.len() != VERIFY_SLICES as usize {
        v.slice_read_ms.resize(VERIFY_SLICES as usize, 0);
    }
    for &s in &o.slices {
        if let Some(t) = v.slice_read_ms.get_mut(s as usize) {
            *t = now_ms;
        }
    }
    v.next_slice = o.next % VERIFY_SLICES;
    if from % VERIFY_SLICES + o.attempted >= VERIFY_SLICES {
        v.last_full_pass_ms = Some(now_ms);
    }
    v.last_slices = o.slices.len() as u32;
    v.last_read_bytes = o.read_bytes;
    v.last_duration_s = o.duration_s;
    v.last_stopped_at_limit = o.stopped_at_limit;
    st.last_check_ms = Some(now_ms);
    st.last_check_ok = Some(o.errors.is_empty());
    if o.errors.is_empty() {
        false
    } else {
        enter_restore_only(st, RestoreOnlyCause::Verify, &o.errors, now_ms)
    }
}

/// The status after a check reading a random share of the data: its figures as the last
/// verification (no slice: the share is not a rotation slice, the rotation keeps its
/// place), restore-only on errors. Answers whether the job has just entered restore-only.
pub fn record_check(st: &mut BackupStatus, errors: &[String], read_bytes: u64, duration_s: u64, now_ms: u64) -> bool {
    st.verify.last_slices = 0;
    st.verify.last_read_bytes = read_bytes;
    st.verify.last_duration_s = duration_s;
    st.verify.last_stopped_at_limit = false;
    st.last_check_ms = Some(now_ms);
    st.last_check_ok = Some(errors.is_empty());
    !errors.is_empty() && enter_restore_only(st, RestoreOnlyCause::Check, errors, now_ms)
}


/// The slices a manual check reading `read_percent` % of the data walks when it has a time
/// limit: `(from, max)` for [`rynas_api_types::backup::WorkerOp::Verify`]. All the data:
/// every slice from the first; a share: that share of the slices (at least one) from
/// `seed` (a random start), so the limit can stop it cleanly at a slice boundary.
pub fn share_slices(read_percent: u8, seed: u32) -> (u32, u32) {
    let pct = u32::from(read_percent.min(100));
    if pct >= 100 {
        return (0, VERIFY_SLICES);
    }
    ((seed % VERIFY_SLICES), (VERIFY_SLICES * pct).div_ceil(100).max(1))
}

/// The status after a manual check that read a share of the data by slices
/// ([`share_slices`]): each good slice's read time and the last figures (partial coverage
/// when the time limit stopped it), a full pass only when every slice was read; the
/// rotation keeps its place. Restore-only on errors. Answers whether the job has just
/// entered restore-only.
pub fn record_share(st: &mut BackupStatus, o: &Outcome, now_ms: u64) -> bool {
    let v = &mut st.verify;
    if v.slice_read_ms.len() != VERIFY_SLICES as usize {
        v.slice_read_ms.resize(VERIFY_SLICES as usize, 0);
    }
    for &s in &o.slices {
        if let Some(t) = v.slice_read_ms.get_mut(s as usize) {
            *t = now_ms;
        }
    }
    if o.slices.len() as u32 >= VERIFY_SLICES {
        v.last_full_pass_ms = Some(now_ms);
    }
    v.last_slices = o.slices.len() as u32;
    v.last_read_bytes = o.read_bytes;
    v.last_duration_s = o.duration_s;
    v.last_stopped_at_limit = o.stopped_at_limit;
    st.last_check_ms = Some(now_ms);
    st.last_check_ok = Some(o.errors.is_empty());
    !o.errors.is_empty() && enter_restore_only(st, RestoreOnlyCause::Check, &o.errors, now_ms)
}

/// Restore-only after a check that found `errors` (at most [`MAX_ERRORS`] kept). An earlier
/// restore-only keeps its start and cause, its errors are replaced. Answers whether the job
/// has just entered it.
pub fn enter_restore_only(st: &mut BackupStatus, cause: RestoreOnlyCause, errors: &[String], now_ms: u64) -> bool {
    let errors: Vec<String> = errors.iter().take(MAX_ERRORS).cloned().collect();
    match &mut st.restore_only {
        Some(ro) => {
            ro.errors = errors;
            false
        }
        None => {
            st.restore_only = Some(RestoreOnly { since_ms: now_ms, cause, errors });
            true
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DAY: u64 = 86_400_000;

    #[test]
    fn rotation_only_when_asked() {
        let st = BackupStatus::default();
        assert_eq!(next_slices(&Maintenance::default(), &st), None);
        let m = Maintenance { check_time_limit_s: 1800, ..Default::default() };
        assert_eq!(next_slices(&m, &st), Some((0, VERIFY_SLICES)));
        assert!(validate(&m).is_ok());
        assert!(validate(&Maintenance { verify_months: MAX_VERIFY_MONTHS + 1, ..Default::default() }).is_err());
        assert!(validate(&Maintenance { check_time_limit_s: 10, ..Default::default() }).is_err());
        assert!(validate(&Maintenance { verify_months: 3, check_every_days: 0, ..Default::default() }).is_err());
        assert!(validate(&Maintenance { verify_months: 1, check_every_days: 40, ..Default::default() }).is_err());
        assert!(coverage(&Maintenance::default(), &st, 0).is_none());
    }


    #[test]
    fn a_limited_share_is_read_by_slices_and_keeps_the_rotation() {
        assert_eq!(share_slices(100, 77), (0, VERIFY_SLICES));
        assert_eq!(share_slices(5, 300), (300 % VERIFY_SLICES, 13));
        assert_eq!(share_slices(1, 0).1, 3);
        let mut st = BackupStatus::default();
        st.verify.next_slice = 40;
        // "all data", stopped by the time limit after 10 slices: partial coverage
        let o = Outcome {
            slices: (0..10).collect(),
            next: 10,
            attempted: 10,
            read_bytes: 5,
            duration_s: 60,
            stopped_at_limit: true,
            errors: vec![],
        };
        assert!(!record_share(&mut st, &o, 9 * DAY));
        assert_eq!(st.verify.next_slice, 40, "the rotation keeps its place");
        assert_eq!((st.verify.last_slices, st.verify.last_stopped_at_limit), (10, true));
        assert_eq!(st.verify.last_full_pass_ms, None);
        assert_eq!(st.verify.slice_read_ms[9], 9 * DAY);
        assert_eq!(st.verify.slice_read_ms[10], 0);
        assert_eq!(st.last_check_ok, Some(true));
        let all = Outcome { slices: (0..VERIFY_SLICES).collect(), stopped_at_limit: false, ..o };
        record_share(&mut st, &all, 10 * DAY);
        assert_eq!(st.verify.last_full_pass_ms, Some(10 * DAY));
        let bad = Outcome { slices: vec![], errors: vec!["pack x: bad".into()], ..all };
        assert!(record_share(&mut st, &bad, 11 * DAY));
        assert_eq!(st.restore_only.as_ref().map(|r| r.cause), Some(RestoreOnlyCause::Check));
    }

    #[test]
    fn slices_cover_the_window() {
        // weekly checks, 12 months: ~52 checks, 5 slices each
        let m = Maintenance { verify_months: 12, check_every_days: 7, ..Default::default() };
        let (_, max) = next_slices(&m, &BackupStatus::default()).unwrap();
        let checks = (12.0 * MONTH_DAYS / 7.0).floor() as u32;
        assert!(max * checks >= VERIFY_SLICES, "{max} × {checks}");
        assert!(max * (checks - 1) < VERIFY_SLICES + max);
        // daily checks, 1 month: 30 checks of 9 slices
        let m = Maintenance { verify_months: 1, check_every_days: 1, ..Default::default() };
        assert_eq!(m.verify_slices_per_check(), 9);
        // a window shorter than two checks: everything each time
        let m = Maintenance { verify_months: 1, check_every_days: 30, ..Default::default() };
        assert_eq!(m.verify_slices_per_check(), VERIFY_SLICES);
        // the next start is the persisted one
        let mut st = BackupStatus::default();
        st.verify.next_slice = 250;
        assert_eq!(next_slices(&m, &st), Some((250, VERIFY_SLICES)));
    }

    #[test]
    fn record_and_coverage() {
        let m = Maintenance { verify_months: 1, check_every_days: 1, ..Default::default() };
        let mut st = BackupStatus { repository_bytes: Some(256 << 20), ..Default::default() };
        let now = 400 * DAY;
        let c = coverage(&m, &st, now).unwrap();
        assert_eq!((c.slices_read, c.total_slices, c.oldest_read_ms), (0, VERIFY_SLICES, None));
        // ~9 MiB per check, ~30 checks a month
        let e = c.read_estimate.unwrap();
        assert_eq!(e.per_check_bytes, 9 << 20);
        assert!(e.per_month_bytes > 270 << 20 && !e.upper_bound);

        // a time-limited check: 100 slices from 200, wrapping past the last one
        let o = Outcome {
            slices: (200..256).chain(0..44).collect(),
            next: 44,
            attempted: 100,
            stopped_at_limit: true,
            read_bytes: 7,
            duration_s: 60,
            ..Default::default()
        };
        st.verify.next_slice = 200;
        assert!(!record(&mut st, 200, &o, now));
        assert_eq!(st.verify.next_slice, 44);
        assert_eq!(st.verify.last_full_pass_ms, Some(now));
        assert!(st.verify.last_stopped_at_limit && st.last_check_ok == Some(true));
        assert_eq!(coverage(&m, &st, now).unwrap().slices_read, 100);
        // the rest, a day later: all read, the oldest is the first pass
        let o = Outcome { slices: (44..200).collect(), next: 200, attempted: 156, ..Default::default() };
        assert!(!record(&mut st, 44, &o, now + DAY));
        let c = coverage(&m, &st, now + DAY).unwrap();
        assert_eq!((c.slices_read, c.oldest_read_ms), (VERIFY_SLICES, Some(now)));
        assert_eq!(st.verify.last_full_pass_ms, Some(now)); // 44 + 156 < 256
        // two months later the window holds nothing
        assert_eq!(coverage(&m, &st, now + 62 * DAY).unwrap().slices_read, 0);
        assert_eq!(coverage(&m, &st, now + 62 * DAY).unwrap().oldest_read_ms, Some(now));

        // errors: the bad slice keeps its old time, restore-only once
        let o = Outcome {
            slices: vec![201],
            next: 202,
            attempted: 2,
            errors: vec!["pack 1234 hash mismatch".into()],
            ..Default::default()
        };
        assert!(record(&mut st, 200, &o, now + 2 * DAY));
        assert_eq!(st.verify.slice_read_ms[200], now);
        assert_eq!(st.verify.slice_read_ms[201], now + 2 * DAY);
        let ro = st.restore_only.clone().unwrap();
        assert_eq!((ro.cause, ro.since_ms), (RestoreOnlyCause::Verify, now + 2 * DAY));
        assert!(!record(&mut st, 202, &o, now + 3 * DAY));
        assert_eq!(st.restore_only.unwrap().since_ms, now + 2 * DAY);
        let many: Vec<String> = (0..80).map(|i| i.to_string()).collect();
        let mut st = BackupStatus::default();
        assert!(enter_restore_only(&mut st, RestoreOnlyCause::Check, &many, 1));
        assert_eq!(st.restore_only.unwrap().errors.len(), MAX_ERRORS);
    }

    /// After a rotating check the oldest read and the bytes are there, even when only some
    /// slices were read; a random-share check fills the bytes too.
    #[test]
    fn oldest_and_bytes_after_a_partial_rotation() {
        let m = Maintenance { verify_months: 12, check_every_days: 7, ..Default::default() };
        let mut st = BackupStatus::default();
        let o = Outcome { slices: (0..20).collect(), next: 20, attempted: 20, read_bytes: 4096, duration_s: 3, ..Default::default() };
        record(&mut st, 0, &o, 5 * DAY);
        let o = Outcome { slices: (20..25).collect(), next: 25, attempted: 5, read_bytes: 512, ..Default::default() };
        record(&mut st, 20, &o, 6 * DAY);
        let c = coverage(&m, &st, 6 * DAY).unwrap();
        assert_eq!((c.slices_read, c.oldest_read_ms), (25, Some(5 * DAY)));
        assert_eq!((st.verify.last_slices, st.verify.last_read_bytes), (5, 512));

        assert!(!record_check(&mut st, &[], 9000, 4, 7 * DAY));
        assert_eq!((st.verify.last_slices, st.verify.last_read_bytes, st.verify.last_duration_s), (0, 9000, 4));
        assert_eq!((st.verify.next_slice, st.last_check_ok, st.last_check_ms), (25, Some(true), Some(7 * DAY)));
        assert!(record_check(&mut st, &["bad pack".into()], 1, 1, 8 * DAY));
        assert_eq!(st.restore_only.unwrap().cause, RestoreOnlyCause::Check);
    }
}
