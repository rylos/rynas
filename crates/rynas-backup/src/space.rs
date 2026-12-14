//! B3 destination free space, the pure part (docs/backup/b3-work-packages.md, package B):
//! the history file `<state>/backup/<job>.space.json`, the trend and what a run needs.

use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

use rynas_api_types::backup::{
    RunStats, SPACE_HISTORY_MAX, SPACE_TREND_DAYS, SpaceSample, SpaceSettings, SpaceTrend,
};

const DAY_MS: f64 = 86_400_000.0;
/// Successful runs whose packed bytes make the estimate of the next one.
const NEED_RUNS: usize = 10;

/// What a measurement means for the next run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// Enough, or unknown (a destination that does not say is never refused).
    Ok,
    /// Enough for the run, below [`SpaceSettings::low_free_pct`]: `backup.destination_low`.
    Low,
    /// Below what the run needs: the run is refused (`backup_destination_full`).
    Full,
}

/// The job's samples, newest first (empty when none).
pub fn read(state_dir: &Path, job: &str) -> Vec<SpaceSample> {
    path(state_dir, job)
        .and_then(|p| std::fs::read(p).ok())
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

/// Adds `s` first and keeps at most [`SPACE_HISTORY_MAX`](rynas_api_types::backup::SPACE_HISTORY_MAX)
/// (written whole, 0600, temporary file + rename).
pub fn push(state_dir: &Path, job: &str, s: SpaceSample) -> std::io::Result<()> {
    let p = path(state_dir, job).ok_or_else(|| std::io::Error::other("invalid job name"))?;
    let mut all = read(state_dir, job);
    all.insert(0, s);
    all.truncate(SPACE_HISTORY_MAX);
    if let Some(d) = p.parent() {
        std::fs::create_dir_all(d)?;
    }
    let tmp = p.with_extension("json.tmp");
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&tmp)?;
    f.write_all(&serde_json::to_vec(&all).map_err(std::io::Error::other)?)?;
    f.sync_all()?;
    std::fs::rename(tmp, p)
}

/// `<state>/backup/<job>.space.json` (`None` for an invalid job name).
pub fn path(state_dir: &Path, job: &str) -> Option<std::path::PathBuf> {
    crate::valid_job_name(job).then(|| crate::status::dir(state_dir).join(format!("{job}.space.json")))
}

/// Removes the job's history (with the job).
pub fn remove(state_dir: &Path, job: &str) {
    if let Some(p) = path(state_dir, job) {
        let _ = std::fs::remove_file(p);
    }
}

/// Least-squares slope of free space and repository size per day over the samples of the
/// last [`SPACE_TREND_DAYS`](rynas_api_types::backup::SPACE_TREND_DAYS) days; `days_to_full`
/// only when free space falls. Fewer than 3 samples, or samples spanning less than a day: no
/// trend.
pub fn trend(history: &[SpaceSample], now_ms: u64) -> SpaceTrend {
    let since = now_ms.saturating_sub(u64::from(SPACE_TREND_DAYS) * 86_400_000);
    let window: Vec<&SpaceSample> = history.iter().filter(|s| s.at_ms >= since).collect();
    let series = |f: fn(&SpaceSample) -> Option<u64>| -> Vec<(u64, u64)> {
        window.iter().filter_map(|s| f(s).map(|v| (s.at_ms, v))).collect()
    };
    let free = series(|s| s.free_bytes);
    let repo = series(|s| s.repository_bytes);
    let free_per_day = slope_per_day(&free);
    let days_to_full = match (free_per_day, free.iter().max_by_key(|(t, _)| *t)) {
        (Some(d), Some((_, latest))) if d < 0 => Some(u32::try_from(*latest / d.unsigned_abs()).unwrap_or(u32::MAX)),
        _ => None,
    };
    SpaceTrend {
        free_per_day,
        repository_per_day: slope_per_day(&repo),
        days_to_full,
        samples: u32::try_from(free.len().max(repo.len())).unwrap_or(u32::MAX),
    }
}

/// The shortest time the samples of a trend must span: a few measurements minutes apart
/// ("Measure now", runs started by hand) say nothing about a day, and their noise
/// extrapolated to days would announce a full destination that is not filling.
const TREND_MIN_SPAN_MS: u64 = 86_400_000;

/// Least-squares slope of `(ms, value)` in value per day; `None` with fewer than 3 points or
/// when they span less than [`TREND_MIN_SPAN_MS`].
fn slope_per_day(points: &[(u64, u64)]) -> Option<i64> {
    if points.len() < 3 {
        return None;
    }
    let (first, last) = points.iter().fold((u64::MAX, 0), |(a, b), &(t, _)| (a.min(t), b.max(t)));
    if last.saturating_sub(first) < TREND_MIN_SPAN_MS {
        return None;
    }
    let n = points.len() as f64;
    // relative to the first point, so f64 keeps the precision of large byte counts
    let (t0, v0) = points[0];
    let xy: Vec<(f64, f64)> = points
        .iter()
        .map(|&(t, v)| ((t as f64 - t0 as f64) / DAY_MS, v as f64 - v0 as f64))
        .collect();
    let mx = xy.iter().map(|p| p.0).sum::<f64>() / n;
    let my = xy.iter().map(|p| p.1).sum::<f64>() / n;
    let sxx: f64 = xy.iter().map(|p| (p.0 - mx).powi(2)).sum();
    if sxx <= f64::EPSILON {
        return None;
    }
    let sxy: f64 = xy.iter().map(|p| (p.0 - mx) * (p.1 - my)).sum();
    Some((sxy / sxx).round() as i64)
}

/// What the next run needs free: the larger of `min_free_bytes` and twice the median packed
/// bytes added by the last 10 successful runs (`runs` newest first).
pub fn next_run_needs(settings: &SpaceSettings, runs: &[RunStats]) -> u64 {
    let mut added: Vec<u64> = runs
        .iter()
        .filter(|r| r.ok)
        .take(NEED_RUNS)
        .map(|r| r.bytes_added_packed)
        .collect();
    if added.is_empty() {
        return settings.min_free_bytes;
    }
    added.sort_unstable();
    let m = added.len() / 2;
    let median = if added.len().is_multiple_of(2) {
        ((u128::from(added[m - 1]) + u128::from(added[m])) / 2) as u64
    } else {
        added[m]
    };
    settings.min_free_bytes.max(median.saturating_mul(2))
}

/// [`Verdict::Full`] below `needs`, [`Verdict::Low`] below `low_free_pct` of the total,
/// [`Verdict::Ok`] otherwise and whenever the free space is unknown. Whether a
/// [`Verdict::Full`] refuses the run is the caller's ([`SpaceSettings::check_before_run`]).
pub fn verdict(sample: &SpaceSample, needs: u64, settings: &SpaceSettings) -> Verdict {
    let Some(free) = sample.free_bytes else {
        return Verdict::Ok;
    };
    if free < needs {
        Verdict::Full
    } else if below_low_mark(sample, settings) {
        Verdict::Low
    } else {
        Verdict::Ok
    }
}

/// The free space is known and below [`SpaceSettings::low_free_pct`] of the total (never
/// with the mark at 0 or the total unknown).
pub fn below_low_mark(sample: &SpaceSample, settings: &SpaceSettings) -> bool {
    match (sample.free_bytes, sample.total_bytes) {
        (Some(free), Some(total)) => {
            settings.low_free_pct > 0 && u128::from(free) * 100 < u128::from(total) * u128::from(settings.low_free_pct)
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rynas_api_types::backup::SpaceSource;

    const DAY: u64 = 86_400_000;
    const NOW: u64 = 100 * DAY;

    fn sample(at_ms: u64, free: Option<u64>, repo: Option<u64>) -> SpaceSample {
        SpaceSample {
            at_ms,
            source: if free.is_some() { SpaceSource::Filesystem } else { SpaceSource::Unknown },
            total_bytes: free.map(|_| 1_000_000),
            free_bytes: free,
            repository_bytes: repo,
        }
    }

    fn run(ok: bool, packed: u64) -> RunStats {
        RunStats { ok, bytes_added_packed: packed, ..Default::default() }
    }

    #[test]
    fn trend_of_a_filling_destination() {
        // newest first, free falls 1000 per day, the repository grows 1000 per day
        let h: Vec<_> = (0..5)
            .map(|i| sample(NOW - i * DAY, Some(10_000 + i * 1000), Some(5_000 - i * 1000)))
            .collect();
        let t = trend(&h, NOW);
        assert_eq!(t.free_per_day, Some(-1000));
        assert_eq!(t.repository_per_day, Some(1000));
        assert_eq!(t.days_to_full, Some(10));
        assert_eq!(t.samples, 5);
    }

    #[test]
    fn trend_needs_three_samples_in_the_window() {
        let h = vec![sample(NOW, Some(1), Some(1)), sample(NOW - DAY, Some(2), Some(1))];
        assert_eq!(trend(&h, NOW), SpaceTrend { samples: 2, ..Default::default() });
        // older than SPACE_TREND_DAYS: not counted
        let old = u64::from(SPACE_TREND_DAYS + 1) * DAY;
        let h = vec![sample(NOW, Some(1), None), sample(NOW - DAY, Some(2), None), sample(NOW - old, Some(3), None)];
        assert_eq!(trend(&h, NOW).free_per_day, None);
        // all at the same time: no slope
        let h = vec![sample(NOW, Some(1), None); 3];
        assert_eq!(trend(&h, NOW).free_per_day, None);
        // three runs started by hand minutes apart: no trend (their noise is not a pace)
        let h: Vec<_> = (0..3).map(|i| sample(NOW - i * 60_000, Some(10_000 + i * 1000), Some(1))).collect();
        let t = trend(&h, NOW);
        assert_eq!((t.free_per_day, t.days_to_full, t.samples), (None, None, 3));
    }

    #[test]
    fn trend_of_a_growing_free_space_or_unknown_destination() {
        let h: Vec<_> = (0..4).map(|i| sample(NOW - i * DAY, Some(10_000 - i * 500), None)).collect();
        let t = trend(&h, NOW);
        assert_eq!(t.free_per_day, Some(500));
        assert_eq!(t.days_to_full, None);
        // a destination that does not say: only the repository's trend
        let h: Vec<_> = (0..3).map(|i| sample(NOW - i * DAY, None, Some(9_000 - i * 3000))).collect();
        let t = trend(&h, NOW);
        assert_eq!((t.free_per_day, t.repository_per_day, t.days_to_full), (None, Some(3000), None));
    }

    #[test]
    fn next_run_needs_the_floor_or_twice_the_median() {
        let s = SpaceSettings { min_free_bytes: 100, ..Default::default() };
        assert_eq!(next_run_needs(&s, &[]), 100);
        assert_eq!(next_run_needs(&s, &[run(true, 10), run(true, 20), run(true, 30)]), 100);
        // median of 100, 300, 500 (the failed run ignored) = 300 → 600
        let r = [run(true, 100), run(false, 9_999_999), run(true, 500), run(true, 300)];
        assert_eq!(next_run_needs(&s, &r), 600);
        // even count: mean of the middle two (200, 400) = 300 → 600
        let r = [run(true, 100), run(true, 200), run(true, 400), run(true, 900)];
        assert_eq!(next_run_needs(&s, &r), 600);
        // only the last 10 successful runs
        let mut r: Vec<_> = (0..10).map(|_| run(true, 1000)).collect();
        r.extend((0..20).map(|_| run(true, 1_000_000)));
        assert_eq!(next_run_needs(&s, &r), 2000);
    }

    #[test]
    fn verdicts() {
        let s = SpaceSettings { min_free_bytes: 100, low_free_pct: 10, check_before_run: true };
        let at = |free, total| SpaceSample { free_bytes: free, total_bytes: total, ..Default::default() };
        assert_eq!(verdict(&at(None, None), 100, &s), Verdict::Ok);
        assert_eq!(verdict(&at(Some(99), Some(10_000)), 100, &s), Verdict::Full);
        assert_eq!(verdict(&at(Some(500), Some(10_000)), 100, &s), Verdict::Low);
        assert_eq!(verdict(&at(Some(1000), Some(10_000)), 100, &s), Verdict::Ok);
        assert_eq!(verdict(&at(Some(500), None), 100, &s), Verdict::Ok);
        let off = SpaceSettings { low_free_pct: 0, ..s };
        assert_eq!(verdict(&at(Some(500), Some(10_000)), 100, &off), Verdict::Ok);
    }

    #[test]
    fn history_is_kept_newest_first_and_bounded() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        assert!(read(d.path(), "docs").is_empty());
        for i in 0..(SPACE_HISTORY_MAX as u64 + 5) {
            push(d.path(), "docs", sample(i, Some(i), None)).unwrap();
        }
        let h = read(d.path(), "docs");
        assert_eq!(h.len(), SPACE_HISTORY_MAX);
        assert_eq!(h[0].at_ms, SPACE_HISTORY_MAX as u64 + 4);
        let p = path(d.path(), "docs").unwrap();
        assert_eq!(std::fs::metadata(&p).unwrap().permissions().mode() & 0o777, 0o600);
        assert!(push(d.path(), "../x", sample(0, None, None)).is_err());
        remove(d.path(), "docs");
        assert!(read(d.path(), "docs").is_empty());
    }
}
