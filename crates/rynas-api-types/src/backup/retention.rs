//! The retention engine (B1, package A — docs/backup/b1-work-packages.md).
//!
//! One pure function, [`plan`], decides which versions a job keeps: the calendar rules or the
//! thinning preset, then the cap ([`Retention::max_versions`]), then the floors that always
//! apply (protected versions, the newest version of each source, [`Retention::min_versions`],
//! versions dated in the future). It runs in the worker (forget: the ids it removes), in
//! rynasd (the simulator) and in the web interface (live preview while editing), so the
//! preview is exactly what forget removes.
//!
//! Versions are grouped per source (host name and paths), as restic's `forget` groups them.
//! Calendar periods are in the NAS' local time: the caller gives the UTC offset of each moment
//! (`offset_s`), because a wasm client and the worker do not share a time zone database.
//!
//! Modes ([`RetentionMode`]):
//! - `rules`: restic's `forget` (`--keep-last/-hourly/-daily/-weekly/-monthly/-yearly`):
//!   newest first, a rule keeps a version when its calendar period (local hour, day, ISO
//!   week, month, year) differs from the last one the rule kept, while the rule has count
//!   left, so the *latest* version of each period is kept. Then the cap removes the oldest
//!   kept versions above [`Retention::max_versions`] (`over_cap`).
//! - `thinning`: each version falls in one tier by its age (younger than 24 hours: hourly;
//!   up to 28 days: daily; older: weekly); the latest of each period of its tier matches the
//!   preset (`thin_*`). Nothing is removed while the counted versions are at most the cap;
//!   above it the versions matching no tier go first (`no_rule`), then the oldest
//!   (`over_cap`). The latest of each period, as the calendar rules, rather than the
//!   earliest: one semantics for both modes and for restic.
//! - `all`: only the cap removes, oldest first.
//!
//! The cap does not count protected versions nor the newest version; it never removes a
//! version held by a floor.

use std::collections::{BTreeMap, BTreeSet};

use super::{
    KeepReason, RemoveReason, Retention, RetentionMode, RetentionRule, RetentionSimulation, RetentionTimeline,
    RuleWarning, RuleWarningKind, SIMULATION_MAX_DAYS, SnapshotEntry, VersionDecision,
};

/// The group a version's retention is counted in: its host name and its paths.
pub fn group_key(s: &SnapshotEntry) -> (String, Vec<String>) {
    let mut p = s.paths.clone();
    p.sort();
    (s.hostname.clone(), p)
}

/// What `retention` keeps of `versions` at `now_ms`. `offset_s(ms)` is the NAS' UTC offset
/// at that moment (seconds east of UTC). `schedule_interval_s`: the time between two runs,
/// to flag rules shorter than the schedule. The answer lists every version, newest first,
/// each with every reason that keeps it or the reason it goes.
pub fn plan(
    versions: &[SnapshotEntry],
    retention: &Retention,
    now_ms: u64,
    offset_s: &dyn Fn(u64) -> i32,
    schedule_interval_s: Option<u64>,
) -> RetentionTimeline {
    let mut groups: BTreeMap<(String, Vec<String>), Vec<&SnapshotEntry>> = BTreeMap::new();
    for s in versions {
        groups.entry(group_key(s)).or_default().push(s);
    }
    let mut list: Vec<VersionDecision> = Vec::with_capacity(versions.len());
    for (_, mut g) in groups {
        // newest first; ties by id so that the answer does not depend on the input order
        g.sort_by(|a, b| b.time_ms.cmp(&a.time_ms).then_with(|| b.id.cmp(&a.id)));
        list.extend(plan_group(&g, retention, now_ms, offset_s));
    }
    list.sort_by(|a, b| {
        b.snapshot
            .time_ms
            .cmp(&a.snapshot.time_ms)
            .then_with(|| b.snapshot.id.cmp(&a.snapshot.id))
    });
    let mut warn = warnings(retention, schedule_interval_s);
    if retention.mode == RetentionMode::Rules && !list.is_empty() {
        for (rule, n) in calendar_rules(retention) {
            let flagged = warn.iter().any(|w| w.rule == rule);
            // a rule that keeps no version which another rule does not keep already
            let alone = list.iter().any(|d| {
                d.reasons.contains(&KeepReason::Rule(rule))
                    && !d.reasons.iter().any(|r| matches!(r, KeepReason::Rule(o) if *o != rule))
            });
            if n > 0 && !flagged && !alone {
                warn.push(RuleWarning { rule, kind: RuleWarningKind::NoEffect });
            }
        }
    }
    let kept = list.iter().filter(|d| d.keep).count() as u32;
    RetentionTimeline {
        oldest_kept_ms: list.iter().filter(|d| d.keep).map(|d| d.snapshot.time_ms).min(),
        removed: list.len() as u32 - kept,
        kept,
        versions: list,
        warnings: warn,
        now_ms,
        simulated: false,
    }
}

/// The [`plan`] of a retention that runs before a run, to make room for its version: a
/// version goes only when it would go after the run too. The new version changes what the
/// rules and the cap leave, and not always to fewer versions (its place in the daily rule can
/// free one under the cap), so the plan is made with and without it.
pub fn plan_before_run(
    versions: &[SnapshotEntry],
    retention: &Retention,
    now_ms: u64,
    offset_s: &dyn Fn(u64) -> i32,
) -> RetentionTimeline {
    let mut t = plan(versions, retention, now_ms, offset_s, None);
    // the version the run is about to add, one per source (no id: never a real one)
    let groups: BTreeSet<(String, Vec<String>)> = versions.iter().map(group_key).collect();
    let mut with_new = versions.to_vec();
    with_new.extend(groups.into_iter().map(|(hostname, paths)| SnapshotEntry {
        time_ms: now_ms,
        hostname,
        paths,
        ..Default::default()
    }));
    let after = plan(&with_new, retention, now_ms, offset_s, None);
    let stays: BTreeMap<&str, &VersionDecision> =
        after.versions.iter().filter(|d| d.keep).map(|d| (d.snapshot.id.as_str(), d)).collect();
    for d in t.versions.iter_mut().filter(|d| !d.keep) {
        if let Some(a) = stays.get(d.snapshot.id.as_str()) {
            d.keep = true;
            d.removed_by = None;
            d.reasons = a.reasons.clone();
        }
    }
    t.kept = t.versions.iter().filter(|d| d.keep).count() as u32;
    t.removed = t.versions.len() as u32 - t.kept;
    t.oldest_kept_ms = t.versions.iter().filter(|d| d.keep).map(|d| d.snapshot.time_ms).min();
    t
}

/// Rules that do nothing or fight each other, from the rules alone: calendar rules whose
/// period is shorter than the schedule, a cap below the floor. [`plan`] adds the rules that
/// keep no version of their own (`no_effect`).
pub fn warnings(retention: &Retention, schedule_interval_s: Option<u64>) -> Vec<RuleWarning> {
    let mut w = Vec::new();
    // the thinning preset's tiers are fixed (nothing to change), so only the rules are checked
    if retention.mode == RetentionMode::Rules
        && let Some(every) = schedule_interval_s.filter(|s| *s > 0)
    {
        for (rule, n) in calendar_rules(retention) {
            if n > 0 && period_s(rule).is_some_and(|p| p < every) {
                w.push(RuleWarning { rule, kind: RuleWarningKind::ShorterThanSchedule });
            }
        }
    }
    // the newest version counts for the floor but not for the cap: cap + 1 versions stay
    if retention.max_versions > 0 && retention.min_versions > retention.max_versions.saturating_add(1) {
        w.push(RuleWarning { rule: RetentionRule::MaxVersions, kind: RuleWarningKind::CapBelowFloor });
    }
    w
}

/// The calendar rules of `r` in restic's order, with their counts (0: off).
fn calendar_rules(r: &Retention) -> [(RetentionRule, u32); 6] {
    [
        (RetentionRule::Last, r.last),
        (RetentionRule::Hourly, r.hourly),
        (RetentionRule::Daily, r.daily),
        (RetentionRule::Weekly, r.weekly),
        (RetentionRule::Monthly, r.monthly),
        (RetentionRule::Yearly, r.yearly),
    ]
}

/// The shortest length of a rule's calendar period, in seconds (`last` has none).
fn period_s(rule: RetentionRule) -> Option<u64> {
    match rule {
        RetentionRule::Hourly => Some(3600),
        RetentionRule::Daily => Some(86_400),
        RetentionRule::Weekly => Some(7 * 86_400),
        RetentionRule::Monthly => Some(28 * 86_400),
        RetentionRule::Yearly => Some(365 * 86_400),
        _ => None,
    }
}

/// Local day number (days since 1970-01-01) and hour of the day of `ms` at UTC offset `off`.
fn local_day_hour(ms: u64, off: i32) -> (i64, i64) {
    let secs = (ms / 1000).min(i64::MAX as u64 / 2) as i64 + i64::from(off);
    (secs.div_euclid(86_400), secs.rem_euclid(86_400) / 3600)
}

/// Proleptic Gregorian year and month (1..=12) of a day number (H. Hinnant's civil_from_days).
fn year_month(days: i64) -> (i64, i64) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (yoe + era * 400 + i64::from(m <= 2), m)
}

/// The day number of the Monday that starts the ISO week of `days` (1970-01-01 was a
/// Thursday): one value per ISO year and week, as restic's `ISOWeek()`.
fn iso_week_start(days: i64) -> i64 {
    days - (days + 3).rem_euclid(7)
}

/// The calendar period of `ms` (local time, UTC offset `off`) for a rule: two versions in
/// the same period have the same value.
fn bucket(rule: RetentionRule, ms: u64, off: i32) -> i64 {
    let (day, hour) = local_day_hour(ms, off);
    match rule {
        RetentionRule::Hourly | RetentionRule::ThinHourly => day * 24 + hour,
        RetentionRule::Daily | RetentionRule::ThinDaily => day,
        RetentionRule::Weekly | RetentionRule::ThinWeekly => iso_week_start(day),
        RetentionRule::Monthly => {
            let (y, m) = year_month(day);
            y * 12 + m
        }
        RetentionRule::Yearly => year_month(day).0,
        _ => 0,
    }
}

/// The thinning preset's hourly tier: versions younger than 24 hours.
pub const THIN_HOURLY_MS: u64 = 24 * 3_600_000;
/// The thinning preset's daily tier: versions younger than 28 days (weekly after).
pub const THIN_DAILY_MS: u64 = 28 * 86_400_000;

/// The plan of one source's versions, `g` newest first.
fn plan_group(
    g: &[&SnapshotEntry],
    r: &Retention,
    now_ms: u64,
    offset_s: &dyn Fn(u64) -> i32,
) -> Vec<VersionDecision> {
    let n = g.len();
    let mut reasons: Vec<Vec<KeepReason>> = vec![Vec::new(); n];
    // floors: protected, the newest (not in the future), the `min_versions` newest, the future
    let newest = g.iter().position(|s| s.time_ms <= now_ms);
    for (i, s) in g.iter().enumerate() {
        if s.is_held() {
            reasons[i].push(KeepReason::Protected);
        }
        if Some(i) == newest {
            reasons[i].push(KeepReason::Newest);
        }
        if i < r.min_versions as usize {
            reasons[i].push(KeepReason::MinVersions);
        }
        if s.time_ms > now_ms {
            reasons[i].push(KeepReason::Future);
        }
    }
    let floor: Vec<bool> = reasons.iter().map(|x| !x.is_empty()).collect();
    // what the mode keeps before the cap; `tiered` false: matches no tier of the preset
    let mut kept = vec![false; n];
    let mut tiered = vec![true; n];
    match r.mode {
        RetentionMode::Rules => {
            let rules = calendar_rules(r);
            if rules.iter().all(|(_, c)| *c == 0) {
                // only a cap: everything until the cap
                for (k, why) in kept.iter_mut().zip(reasons.iter_mut()) {
                    *k = true;
                    why.push(KeepReason::UnderCap);
                }
            } else {
                // restic's forget: newest first, a version is kept by a rule when its period
                // differs from the last one that rule kept, while the rule has count left
                let mut left: Vec<u32> = rules.iter().map(|(_, c)| *c).collect();
                let mut last: Vec<Option<i64>> = vec![None; rules.len()];
                for (i, s) in g.iter().enumerate() {
                    let off = offset_s(s.time_ms);
                    for (k, (rule, _)) in rules.iter().enumerate() {
                        if left[k] == 0 {
                            continue;
                        }
                        let b = if *rule == RetentionRule::Last { i as i64 } else { bucket(*rule, s.time_ms, off) };
                        if last[k] != Some(b) {
                            last[k] = Some(b);
                            left[k] -= 1;
                            kept[i] = true;
                            reasons[i].push(KeepReason::Rule(*rule));
                        }
                    }
                }
            }
        }
        RetentionMode::Thinning => {
            // each version falls in one tier by its age; the latest of each period of its
            // tier matches the preset, the others match nothing (removed first above the cap)
            let mut seen: BTreeSet<(u8, i64)> = BTreeSet::new();
            for (i, s) in g.iter().enumerate() {
                kept[i] = true;
                if s.time_ms > now_ms {
                    tiered[i] = false;
                    continue;
                }
                let age = now_ms - s.time_ms;
                let (tier, rule) = if age < THIN_HOURLY_MS {
                    (0, RetentionRule::ThinHourly)
                } else if age < THIN_DAILY_MS {
                    (1, RetentionRule::ThinDaily)
                } else {
                    (2, RetentionRule::ThinWeekly)
                };
                if seen.insert((tier, bucket(rule, s.time_ms, offset_s(s.time_ms)))) {
                    reasons[i].push(KeepReason::Rule(rule));
                } else {
                    tiered[i] = false;
                    reasons[i].push(KeepReason::UnderCap);
                }
            }
        }
        RetentionMode::All => {
            for (k, why) in kept.iter_mut().zip(reasons.iter_mut()) {
                *k = true;
                why.push(KeepReason::UnderCap);
            }
        }
    }
    let mut removed_by: Vec<Option<RemoveReason>> =
        (0..n).map(|i| (!kept[i] && !floor[i]).then_some(RemoveReason::NoRule)).collect();
    if r.max_versions > 0 {
        // counted: what stays, except protected versions and the newest
        let cap = r.max_versions as usize;
        let mut count = (0..n)
            .filter(|&i| removed_by[i].is_none() && !g[i].is_held() && Some(i) != newest)
            .count();
        if count > cap {
            // oldest first; the thinning preset: the versions matching no tier before the others
            let mut order: Vec<usize> = (0..n).rev().filter(|&i| removed_by[i].is_none() && !floor[i]).collect();
            if r.mode == RetentionMode::Thinning {
                order.sort_by_key(|&i| tiered[i]);
            }
            for i in order {
                if count <= cap {
                    break;
                }
                let thin_no_tier = r.mode == RetentionMode::Thinning && !tiered[i];
                removed_by[i] = Some(if thin_no_tier { RemoveReason::NoRule } else { RemoveReason::OverCap });
                count -= 1;
            }
        }
    }
    g.iter()
        .zip(reasons)
        .zip(removed_by)
        .map(|((s, why), gone)| VersionDecision {
            snapshot: (*s).clone(),
            keep: gone.is_none(),
            reasons: if gone.is_none() { why } else { Vec::new() },
            removed_by: gone,
        })
        .collect()
}

/// The simulator's versions: one every `interval_s` seconds over `days` days, the newest at
/// `now_ms`, one source (`/simulated`), newest first. At most 100 000 versions.
pub fn simulate(sim: &RetentionSimulation, now_ms: u64) -> Vec<SnapshotEntry> {
    let step_ms = sim.interval_s.max(60).saturating_mul(1000);
    let span_ms = u64::from(sim.days.clamp(1, SIMULATION_MAX_DAYS)) * 86_400_000;
    let start = now_ms.saturating_sub(span_ms);
    let mut out = Vec::new();
    let mut t = now_ms;
    while t >= start && out.len() < 100_000 {
        out.push(SnapshotEntry {
            time_ms: t,
            hostname: "simulated".into(),
            paths: vec!["/simulated".into()],
            ..Default::default()
        });
        match t.checked_sub(step_ms) {
            Some(n) => t = n,
            None => break,
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn simulated_history_is_newest_first_and_bounded() {
        let now = 1_800_000_000_000;
        let v = simulate(&RetentionSimulation { interval_s: 86_400, days: 10 }, now);
        assert_eq!(v.len(), 11);
        assert_eq!(v[0].time_ms, now);
        assert!(v.windows(2).all(|w| w[0].time_ms > w[1].time_ms));
        let many = simulate(&RetentionSimulation { interval_s: 0, days: SIMULATION_MAX_DAYS + 9 }, now);
        assert!(many.len() <= 100_000);
    }

    #[test]
    fn plan_lists_every_version_newest_first() {
        let now = 1_800_000_000_000;
        let v = simulate(&RetentionSimulation { interval_s: 3600, days: 2 }, now);
        let mut shuffled = v.clone();
        shuffled.reverse();
        let t = plan(&shuffled, &Retention::thinning(30), now, &|_| 0, Some(86_400));
        assert_eq!(t.versions.len(), v.len());
        assert_eq!(t.kept + t.removed, v.len() as u32);
        assert!(t.versions.windows(2).all(|w| w[0].snapshot.time_ms >= w[1].snapshot.time_ms));
        // floors: the newest is always kept
        assert!(t.versions[0].keep);
    }

    const H: u64 = 3_600_000;
    const D: u64 = 86_400_000;
    /// 2027-01-15 12:00 UTC, a Friday.
    const NOW: u64 = 1_800_000_000_000 - (1_800_000_000_000 % D) + 12 * H;

    fn at(ms: u64) -> SnapshotEntry {
        SnapshotEntry {
            id: format!("{ms:016x}"),
            time_ms: ms,
            hostname: "nas".into(),
            paths: vec!["/volume1/docs".into()],
            ..Default::default()
        }
    }

    fn kept_times(t: &RetentionTimeline) -> Vec<u64> {
        t.versions.iter().filter(|d| d.keep).map(|d| d.snapshot.time_ms).collect()
    }

    fn rules(f: impl FnOnce(&mut Retention)) -> Retention {
        let mut r = Retention { last: 0, hourly: 0, daily: 0, weekly: 0, monthly: 0, yearly: 0, ..Retention::SMART };
        f(&mut r);
        r
    }

    #[test]
    fn calendar_helpers() {
        assert_eq!(year_month(0), (1970, 1));
        assert_eq!(year_month(19_782), (2024, 2)); // 2024-02-29
        assert_eq!(year_month(19_783), (2024, 3));
        assert_eq!(year_month(-1), (1969, 12));
        // 2021-01-03 is a Sunday of ISO week 53 of 2020, which starts on 2020-12-28
        assert_eq!(iso_week_start(18_630), 18_624);
        assert_eq!(iso_week_start(18_631), 18_631); // 2021-01-04, Monday of ISO week 1
        assert_eq!(local_day_hour(23 * H + 1_800_000, 3600), (1, 0));
        assert_eq!(local_day_hour(1_800_000, -3600), (-1, 23));
    }

    #[test]
    fn rules_keep_the_latest_of_each_period_in_local_time() {
        let day = NOW - NOW % D;
        // today 08:00 and 10:00, yesterday 09:00 and 23:30 UTC
        let v = [day + 10 * H, day + 8 * H, day - D + 9 * H, day - H / 2].map(at);
        let r = rules(|r| r.daily = 2);
        let t = plan(&v, &r, NOW, &|_| 0, None);
        assert_eq!(kept_times(&t), vec![day + 10 * H, day - H / 2]);
        assert_eq!(t.versions[1].removed_by, Some(RemoveReason::NoRule));
        // one hour east of UTC, 23:30 UTC yesterday is 00:30 today: same day as 10:00
        let t = plan(&v, &r, NOW, &|_| 3600, None);
        assert_eq!(kept_times(&t), vec![day + 10 * H, day - D + 9 * H]);
        assert!(t.versions[0].reasons.contains(&KeepReason::Rule(RetentionRule::Daily)));
        assert!(t.versions[0].reasons.contains(&KeepReason::Newest));
    }

    /// The retention that makes room before a run never removes a version the retention
    /// after it would keep, whatever the rules: every mode, caps and floors, irregular runs.
    #[test]
    fn before_a_run_nothing_more_goes_than_after_it() {
        // irregular times, the same at each test run
        let mut seed = 7u64;
        let mut next = |n: u64| {
            seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
            (seed >> 33) % n
        };
        let mut removed = 0;
        for round in 0..400u32 {
            let mut t = NOW - next(3 * D);
            let v: Vec<SnapshotEntry> = (0..next(60))
                .map(|_| {
                    t -= 1 + next(if round % 2 == 0 { D } else { 9 * D });
                    at(t)
                })
                .collect();
            let r = match round % 4 {
                0 => Retention::thinning(next(20) as u32),
                1 => Retention { max_versions: next(12) as u32, ..Retention::SMART },
                _ => Retention {
                    mode: RetentionMode::Rules,
                    last: next(4) as u32,
                    hourly: next(4) as u32,
                    daily: next(8) as u32,
                    weekly: next(5) as u32,
                    monthly: next(5) as u32,
                    yearly: next(3) as u32,
                    max_versions: next(9) as u32,
                    min_versions: next(4) as u32,
                },
            };
            let before = plan_before_run(&v, &r, NOW, &|_| 0);
            let mut all = v.clone();
            all.push(SnapshotEntry { id: "new".into(), ..at(NOW) });
            let after = plan(&all, &r, NOW, &|_| 0, None);
            for d in before.versions.iter().filter(|d| !d.keep) {
                let a = after.versions.iter().find(|a| a.snapshot.id == d.snapshot.id).unwrap();
                assert!(!a.keep, "{r:?}: {} goes before the run and stays after it", d.snapshot.time_ms);
            }
            // the newest version stays: the run that would replace it may still fail
            assert!(before.versions.first().is_none_or(|d| d.keep));
            assert_eq!(before.kept + before.removed, v.len() as u32);
            removed += before.removed;
        }
        assert!(removed > 0, "the rounds remove versions");
        // the plan without the new version alone would remove the oldest one (over the cap),
        // which stays once the new one takes the places of two others
        let v = [at(NOW - 14 * H), at(NOW - 26 * H), at(NOW - 86 * H), at(NOW - 384 * H)];
        let r = rules(|r| (r.daily, r.weekly, r.max_versions, r.min_versions) = (2, 2, 2, 2));
        let gone = |t: &RetentionTimeline| -> Vec<u64> {
            t.versions.iter().filter(|d| !d.keep).map(|d| (NOW - d.snapshot.time_ms) / H).collect()
        };
        assert_eq!(gone(&plan(&v, &r, NOW, &|_| 0, None)), [384]);
        let mut all = v.to_vec();
        all.push(SnapshotEntry { id: "new".into(), ..at(NOW) });
        assert_eq!(gone(&plan(&all, &r, NOW, &|_| 0, None)), [26, 86]);
        assert!(gone(&plan_before_run(&v, &r, NOW, &|_| 0)).is_empty());
    }

    #[test]
    fn rules_then_the_cap_removes_the_oldest() {
        let v: Vec<_> = (0..10).map(|i| at(NOW - i * D)).collect();
        let r = rules(|r| {
            r.daily = 8;
            r.max_versions = 5;
        });
        let t = plan(&v, &r, NOW, &|_| 0, None);
        // the newest is not counted: 1 + 5
        assert_eq!(t.kept, 6);
        assert_eq!(t.versions[6].removed_by, Some(RemoveReason::OverCap));
        assert_eq!(t.versions[9].removed_by, Some(RemoveReason::NoRule));
        assert_eq!(t.oldest_kept_ms, Some(NOW - 5 * D));
    }

    #[test]
    fn thinning_removes_nothing_under_the_cap() {
        let v: Vec<_> = (0..20).map(|i| at(NOW - i * D)).collect();
        let t = plan(&v, &Retention::thinning(30), NOW, &|_| 0, Some(86_400));
        assert_eq!(t.removed, 0);
        assert!(t.warnings.is_empty());
        let hourly: Vec<_> = (0..40).map(|i| at(NOW - i * H / 4)).collect();
        let t = plan(&hourly, &Retention::thinning(39), NOW, &|_| 0, None);
        assert_eq!(t.removed, 0);
        // the cap counts every version but the newest, matching a tier or not
        let t = plan(&hourly, &Retention::thinning(38), NOW, &|_| 0, None);
        assert_eq!(t.removed, 1);
    }

    #[test]
    fn thinning_above_the_cap_removes_no_tier_first_then_the_oldest() {
        // the maintainer's daily job: a year of daily versions at 03:00, cap 30
        let v: Vec<_> = (0..365).map(|i| at(NOW - NOW % D + 3 * H - i * D)).collect();
        let t = plan(&v, &Retention::thinning(30), NOW, &|_| 0, Some(86_400));
        assert_eq!(t.kept, 31);
        let kept: Vec<_> = t.versions.iter().filter(|d| d.keep).collect();
        assert!(kept[0].reasons.contains(&KeepReason::Newest));
        assert!(kept[0].reasons.contains(&KeepReason::Rule(RetentionRule::ThinHourly)));
        // the 27 days from 1 to 27 days old, one each
        assert!(kept[1..28].iter().all(|d| d.reasons == vec![KeepReason::Rule(RetentionRule::ThinDaily)]));
        // then the newest weekly ones: the latest version of each ISO week in the weekly tier
        // (a Sunday, except the week cut by the 28-day boundary: its Sunday is still daily)
        for (k, d) in kept[28..].iter().enumerate() {
            assert_eq!(d.reasons, vec![KeepReason::Rule(RetentionRule::ThinWeekly)]);
            let (day, _) = local_day_hour(d.snapshot.time_ms, 0);
            assert!(k == 0 || day - iso_week_start(day) == 6);
        }
        // removed: every version of no tier, with that reason, and the oldest weekly ones
        let no_tier = t.versions.iter().filter(|d| d.removed_by == Some(RemoveReason::NoRule)).count();
        let over = t.versions.iter().filter(|d| d.removed_by == Some(RemoveReason::OverCap)).count();
        assert_eq!(no_tier + over, 365 - 31);
        assert!(over > 0 && no_tier > 250);
        assert!(t.versions.iter().filter(|d| d.removed_by == Some(RemoveReason::OverCap)).all(|d| d.snapshot.time_ms
            < kept.last().unwrap().snapshot.time_ms));
    }

    #[test]
    fn thinning_keeps_the_latest_of_each_hour_for_a_day() {
        // every 15 minutes for two days, a large cap but exceeded
        let v: Vec<_> = (0..192).map(|i| at(NOW - i * H / 4)).collect();
        let t = plan(&v, &Retention::thinning(30), NOW, &|_| 0, None);
        let thin_hourly = t
            .versions
            .iter()
            .filter(|d| d.reasons.contains(&KeepReason::Rule(RetentionRule::ThinHourly)))
            .count();
        // the 24 hours before now touch 25 clock hours (now is on the hour: 24 + the current)
        assert!((24..=25).contains(&thin_hourly), "{thin_hourly}");
        assert_eq!(t.kept, 31);
        // every version matching no tier went before any of a tier
        assert!(t.versions.iter().all(|d| d.removed_by != Some(RemoveReason::OverCap)));
    }

    #[test]
    fn floors_always_apply() {
        let mut v: Vec<_> = (0..10).map(|i| at(NOW - i * D)).collect();
        v[9].tags.push(super::super::PROTECTED_TAG.into());
        v.push(at(NOW + 5 * D)); // a wrong clock
        let r = Retention { max_versions: 2, min_versions: 4, ..Retention::thinning(0) };
        let t = plan(&v, &r, NOW, &|_| 0, None);
        let by_time = |ms: u64| t.versions.iter().find(|d| d.snapshot.time_ms == ms).unwrap();
        assert!(by_time(NOW + 5 * D).reasons.contains(&KeepReason::Future));
        assert!(by_time(NOW).reasons.contains(&KeepReason::Newest));
        assert!(by_time(NOW - 9 * D).reasons.contains(&KeepReason::Protected));
        // the 4 newest (the future one, now, -1 d, -2 d) are the floor
        assert!(by_time(NOW - 2 * D).reasons.contains(&KeepReason::MinVersions));
        assert!(!by_time(NOW - 3 * D).keep);
        assert_eq!(t.kept, 5);
        assert_eq!(t.warnings, vec![RuleWarning { rule: RetentionRule::MaxVersions, kind: RuleWarningKind::CapBelowFloor }]);
        // a cap of 0 in every mode but the rules: nothing removed
        let all = Retention { mode: RetentionMode::All, ..Retention::thinning(0) };
        assert_eq!(plan(&v, &all, NOW, &|_| 0, None).removed, 0);
        let all3 = Retention { max_versions: 3, ..all };
        let t = plan(&v, &all3, NOW, &|_| 0, None);
        // future + newest + protected + 3 counted (the future one counts)
        assert_eq!(t.kept, 5);
    }

    #[test]
    fn a_delete_protected_snapshot_is_a_protected_floor() {
        // the snapshot file forbids deleting it (delete-never / delete-after in the future):
        // kept as protected, never counted against the cap, as rustic's forget does
        let mut v: Vec<_> = (0..6).map(|i| at(NOW - i * D)).collect();
        v[5].delete_protected = true;
        let t = plan(&v, &rules(|r| r.last = 1), NOW, &|_| 0, None);
        let old = t.versions.iter().find(|d| d.snapshot.time_ms == NOW - 5 * D).unwrap();
        assert!(old.keep && old.removed_by.is_none());
        assert!(old.reasons.contains(&KeepReason::Protected));
        assert!(!old.snapshot.is_protected() && old.snapshot.is_held());
        assert_eq!(t.kept, 2);
        let capped = Retention { mode: RetentionMode::All, max_versions: 1, ..Retention::thinning(0) };
        // newest + held + 1 counted
        assert_eq!(plan(&v, &capped, NOW, &|_| 0, None).kept, 3);
    }

    #[test]
    fn sources_are_planned_apart() {
        let mut v: Vec<_> = (0..5).map(|i| at(NOW - i * D)).collect();
        v.extend((0..5).map(|i| SnapshotEntry { paths: vec!["/volume1/photo".into()], ..at(NOW - i * D - H) }));
        let t = plan(&v, &rules(|r| r.last = 2), NOW, &|_| 0, None);
        assert_eq!(t.kept, 4);
        assert!(t.versions.windows(2).all(|w| w[0].snapshot.time_ms >= w[1].snapshot.time_ms));
    }

    #[test]
    fn rules_that_do_nothing_are_flagged() {
        let v: Vec<_> = (0..5).map(|i| at(NOW - i * D)).collect();
        let r = rules(|r| {
            r.last = 5;
            r.yearly = 1;
        });
        let t = plan(&v, &r, NOW, &|_| 0, Some(86_400));
        assert_eq!(t.warnings, vec![RuleWarning { rule: RetentionRule::Yearly, kind: RuleWarningKind::NoEffect }]);
        // an hourly rule with a daily schedule: flagged once, as shorter than the schedule
        let t = plan(&v, &rules(|r| r.hourly = 24), NOW, &|_| 0, Some(86_400));
        assert_eq!(
            t.warnings,
            vec![RuleWarning { rule: RetentionRule::Hourly, kind: RuleWarningKind::ShorterThanSchedule }]
        );
        assert!(warnings(&rules(|r| r.daily = 7), Some(86_400)).is_empty());
    }
}
