//! `timeline/day`: everything one screen draws for a range (§9.1.2), from the index only:
//! spans from the `recording` rows (no file and no `frag_index` read), gaps, activity density
//! from `event_pulse`, the clips with the user's review state, the locks, the hour marks.

use std::collections::{BTreeMap, HashMap};

use jiff::tz::TimeZone;
use rusqlite::Connection;
use rynas_api_types::surveillance::{ClipCause, DayLane, EventKind, Footage, Gap, GapReason, HourMark, Span, TimelineDay};

use super::clips::{self, strongest};
use super::locks;
use crate::media::TICKS_PER_MS;

/// Longest file (`max_clip_s` is at most a day) plus slack: older files cannot reach the range.
const FILE_MAX_MS: u64 = 86_400_000 + 60_000;

/// The zone's IANA name (`UTC` when it has none).
pub fn zone_name(tz: &TimeZone) -> String {
    tz.iana_name().unwrap_or("UTC").to_string()
}

/// The local start of the day holding `t_ms`, Unix ms.
pub fn day_start(tz: &TimeZone, t_ms: u64) -> u64 {
    jiff::Timestamp::from_millisecond(t_ms as i64)
        .ok()
        .and_then(|t| t.to_zoned(tz.clone()).date().to_zoned(tz.clone()).ok())
        .map_or(t_ms - t_ms % 86_400_000, |z| z.timestamp().as_millisecond().max(0) as u64)
}

/// The local hour boundaries in `[from_ms, to_ms]` (none past [`super::TIME_END_MS`]).
pub fn hours(tz: &TimeZone, from_ms: u64, to_ms: u64) -> Vec<HourMark> {
    let mut out = Vec::new();
    if to_ms >= super::TIME_END_MS {
        return out;
    }
    let mut t = day_start(tz, from_ms);
    while t <= to_ms {
        if t >= from_ms
            && let Ok(ts) = jiff::Timestamp::from_millisecond(t as i64)
        {
            out.push(HourMark { t_ms: t, hour: ts.to_zoned(tz.clone()).hour() as u8 });
        }
        t += 3_600_000;
    }
    out
}

/// The bounds of local day `YYYY-MM-DD`.
pub fn day_bounds(tz: &TimeZone, day: &str) -> Option<(u64, u64)> {
    let d: jiff::civil::Date = day.parse().ok()?;
    let a = d.to_zoned(tz.clone()).ok()?.timestamp().as_millisecond();
    let b = d.tomorrow().ok()?.to_zoned(tz.clone()).ok()?.timestamp().as_millisecond();
    (a >= 0).then_some((a as u64, b as u64))
}

fn footage(cause: ClipCause) -> Footage {
    match cause {
        ClipCause::Manual => Footage::Manual,
        ClipCause::Continuous => Footage::Continuous,
        ClipCause::Event | ClipCause::Unknown => Footage::Event,
    }
}

/// One recording row of the range.
struct Rec {
    camera: u64,
    event: Option<u64>,
    start: u64,
    end: u64,
    gap_before: bool,
    open: bool,
}

/// The summary of `cameras` (id, name; in lane order) over `[from_ms, to_ms)` for `user`.
#[allow(clippy::too_many_arguments)]
pub fn day(c: &Connection, cameras: &[(u64, String)], from_ms: u64, to_ms: u64, day: Option<String>, user: &str, now_ms: u64, tz: &TimeZone) -> Result<TimelineDay, String> {
    let ids: Vec<u64> = cameras.iter().map(|c| c.0).collect();
    let names: HashMap<u64, &str> = cameras.iter().map(|(i, n)| (*i, n.as_str())).collect();
    let mut clips = clips::overlapping(c, &ids, user, from_ms, to_ms, now_ms)?;
    for k in &mut clips {
        k.camera = names.get(&k.camera_id).map(|s| s.to_string()).unwrap_or_default();
    }
    let info: HashMap<u64, (Footage, EventKind, bool)> =
        clips.iter().map(|k| (k.id, (footage(k.cause), strongest(&k.kinds).unwrap_or(EventKind::Other), k.open))).collect();
    let mut lanes: Vec<DayLane> = cameras.iter().map(|(id, name)| DayLane { camera_id: *id, camera: name.clone(), ..DayLane::default() }).collect();
    let lane_of: HashMap<u64, usize> = lanes.iter().enumerate().map(|(i, l)| (l.camera_id, i)).collect();
    if !ids.is_empty() {
        let id_list = ids.iter().map(u64::to_string).collect::<Vec<_>>().join(",");
        let sql = format!(
            "SELECT camera_id, event_id, start_90k, end_90k, gap_before, open FROM recording \
             WHERE camera_id IN ({id_list}) AND start_90k >= ?1 AND start_90k < ?2 AND end_90k >= ?3 ORDER BY camera_id, start_90k, id"
        );
        let mut st = c.prepare(&sql).map_err(|e| e.to_string())?;
        let low = from_ms.saturating_sub(FILE_MAX_MS).saturating_mul(TICKS_PER_MS);
        let rows = st
            .query_map((low.min(i64::MAX as u64) as i64, to_ms.saturating_mul(TICKS_PER_MS).min(i64::MAX as u64) as i64, from_ms.saturating_mul(TICKS_PER_MS).min(i64::MAX as u64) as i64), |r| {
                Ok(Rec {
                    camera: r.get::<_, i64>(0)? as u64,
                    event: r.get::<_, Option<i64>>(1)?.map(|v| v as u64),
                    start: r.get::<_, i64>(2)? as u64 / TICKS_PER_MS,
                    end: r.get::<_, i64>(3)? as u64 / TICKS_PER_MS,
                    gap_before: r.get(4)?,
                    open: r.get::<_, i64>(5)? != 0,
                })
            })
            .map_err(|e| e.to_string())?;
        // per lane: clip → index of its last span
        let mut last: HashMap<(u64, u64), usize> = HashMap::new();
        for r in rows {
            let r = r.map_err(|e| e.to_string())?;
            let Some(&li) = lane_of.get(&r.camera) else { continue };
            let lane = &mut lanes[li];
            let (foot, kind, clip_open) = r.event.and_then(|e| info.get(&e).copied()).unwrap_or((Footage::Event, EventKind::Other, false));
            let open = r.open || clip_open;
            if let Some(e) = r.event
                && let Some(&si) = last.get(&(r.camera, e))
            {
                if !r.gap_before {
                    let s = &mut lane.spans[si];
                    s.end_ms = s.end_ms.max(r.end);
                    s.open |= open;
                    continue;
                }
                let prev_end = lane.spans[si].end_ms;
                if r.start > prev_end {
                    lane.gaps.push(Gap { from_ms: prev_end, to_ms: r.start, reason: GapReason::StreamLost });
                }
            }
            lane.spans.push(Span { start_ms: r.start, end_ms: r.end, clip_id: r.event.unwrap_or(0), footage: foot, kind, open });
            if let Some(e) = r.event {
                last.insert((r.camera, e), lane.spans.len() - 1);
            }
        }
    }
    // density: pulses of the clips in the range, one-minute buckets from `from_ms`
    if !clips.is_empty() {
        let mut buckets: HashMap<u64, BTreeMap<u32, u32>> = HashMap::new();
        for chunk in clips.chunks(500) {
            let list = chunk.iter().map(|k| k.id.to_string()).collect::<Vec<_>>().join(",");
            let sql = format!("SELECT e.camera_id, p.t_ms FROM event_pulse p JOIN event e ON e.id = p.event_id WHERE p.event_id IN ({list}) AND p.t_ms >= ?1 AND p.t_ms < ?2");
            let mut st = c.prepare(&sql).map_err(|e| e.to_string())?;
            let rows = st.query_map((from_ms as i64, to_ms as i64), |r| Ok((r.get::<_, i64>(0)? as u64, r.get::<_, i64>(1)? as u64))).map_err(|e| e.to_string())?;
            for r in rows {
                let (cam, t) = r.map_err(|e| e.to_string())?;
                *buckets.entry(cam).or_default().entry(((t - from_ms) / 60_000) as u32).or_default() += 1;
            }
        }
        for l in &mut lanes {
            if let Some(b) = buckets.remove(&l.camera_id) {
                l.density = b.into_iter().map(|(m, n)| [m, n]).collect();
            }
        }
    }
    let locks = locks::list(c, Some(from_ms), Some(to_ms), now_ms)?.into_iter().filter_map(|l| locks::seen_by(l, &ids)).collect();
    Ok(TimelineDay { from_ms, to_ms, day, tz: zone_name(tz), hours: hours(tz, from_ms, to_ms), lanes, clips, locks, now_ms })
}

/// The `ETag` of a summary: a hash of everything in it but `now_ms`.
pub fn etag(d: &TimelineDay) -> String {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    let body = serde_json::to_vec(&TimelineDay { now_ms: 0, ..d.clone() }).unwrap_or_default();
    body.hash(&mut h);
    format!("\"{:016x}\"", h.finish())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rome() -> TimeZone {
        TimeZone::get("Europe/Rome").unwrap()
    }

    #[test]
    fn days_and_hours_follow_the_zone() {
        let tz = rome();
        // 2026-03-29: clocks go from 02:00 to 03:00, 23 hours
        let (a, b) = day_bounds(&tz, "2026-03-29").unwrap();
        assert_eq!(b - a, 23 * 3_600_000);
        assert_eq!(a, 1_774_738_800_000, "2026-03-28T23:00Z");
        let h = hours(&tz, a, b - 1);
        assert_eq!(h.len(), 23);
        assert_eq!(h.iter().map(|m| m.hour).take(4).collect::<Vec<_>>(), [0, 1, 3, 4]);
        // 2026-10-25: 25 hours, 02 twice
        let (a, b) = day_bounds(&tz, "2026-10-25").unwrap();
        assert_eq!(b - a, 25 * 3_600_000);
        assert_eq!(hours(&tz, a, b - 1).iter().map(|m| m.hour).take(5).collect::<Vec<_>>(), [0, 1, 2, 2, 3]);
        assert_eq!(day_start(&tz, a + 5 * 3_600_000 + 7), a);
        assert!(day_bounds(&tz, "2026-02-30").is_none());
        let utc = TimeZone::UTC;
        assert_eq!(day_bounds(&utc, "1970-01-02"), Some((86_400_000, 2 * 86_400_000)));
        assert_eq!(zone_name(&rome()), "Europe/Rome");
        // a range starting mid-hour: the first mark is the next hour
        assert_eq!(hours(&utc, 1_800_000, 7_200_000).iter().map(|m| m.t_ms).collect::<Vec<_>>(), [3_600_000, 7_200_000]);
        // no dates: answered, not searched for ever
        assert!(hours(&tz, u64::MAX - 600, u64::MAX).is_empty());
    }

    #[test]
    fn spans_merge_files_and_gaps_split_them() {
        let (_d, c) = super::super::clips::tests::fixture();
        // clip 10 (cam 1): two files back to back (one span), then a loss (a gap) and a third
        c.execute("INSERT INTO recording (camera_id, file, start_90k, end_90k, bytes, event_id, gap_before) VALUES (1, 'a/3.mp4', 900000, 990000, 9, 10, 1)", []).unwrap();
        // clip 13 (continuous) and a pulse outside the range
        c.execute("INSERT INTO recording (camera_id, file, start_90k, end_90k, bytes, event_id) VALUES (1, 'a/4.mp4', 450000, 540000, 9, 13)", []).unwrap();
        c.execute_batch(
            "INSERT INTO event_pulse (event_id, t_ms, kind) VALUES (10, 1500, 'motion'), (10, 1600, 'pir'), (10, 61000, 'pir'), (10, 999999, 'pir');
             INSERT INTO lock (camera_ids, from_ms, to_ms, by_user) VALUES ('[1]', 100, 200, 'a'), ('[3]', 100, 200, 'a');
             INSERT INTO event_review (event_id, user, reviewed_ms) VALUES (12, 'ann', 1);",
        )
        .unwrap();
        let cams = vec![(1, "A".to_string()), (2, "B".to_string())];
        let d = day(&c, &cams, 0, 100_000, None, "ann", 200_000, &TimeZone::UTC).unwrap();
        assert_eq!(d.tz, "UTC");
        let a = &d.lanes[0];
        assert_eq!(a.camera, "A");
        let spans: Vec<_> = a.spans.iter().map(|s| (s.start_ms, s.end_ms, s.clip_id, s.footage, s.kind)).collect();
        assert_eq!(
            spans,
            [(1000, 9000, 10, Footage::Event, EventKind::Pir), (5000, 6000, 13, Footage::Continuous, EventKind::Other), (10000, 11000, 10, Footage::Event, EventKind::Pir)]
        );
        assert_eq!(a.gaps, [Gap { from_ms: 9000, to_ms: 10000, reason: GapReason::StreamLost }]);
        assert_eq!(a.density, [[0, 2], [1, 1]]);
        assert!(d.lanes[1].spans.is_empty() && d.lanes[1].density.is_empty());
        assert_eq!(d.clips.iter().map(|k| k.id).collect::<Vec<_>>(), [13, 12, 11, 10]);
        assert!(d.clips.iter().find(|k| k.id == 12).unwrap().reviewed);
        assert_eq!(d.clips[0].camera, "A");
        assert_eq!(d.locks.len(), 1, "the lock of camera 3 is not shown");
        assert_eq!(d.hours.len(), 1);
        // the ETag changes with a review, not with the time of the answer
        let e = etag(&d);
        assert_eq!(etag(&TimelineDay { now_ms: 5, ..d.clone() }), e);
        c.execute("INSERT INTO event_review (event_id, user, reviewed_ms) VALUES (10, 'ann', 1)", []).unwrap();
        assert_ne!(etag(&day(&c, &cams, 0, 100_000, None, "ann", 200_000, &TimeZone::UTC).unwrap()), e);
    }

    /// 3 cameras × 200 clips × 2 files a day, 5 pulses a clip: the summary of the day.
    #[test]
    fn a_busy_day_is_summed_up_fast() {
        let d = tempfile::tempdir().unwrap();
        let c = crate::db::open(&d.path().join(crate::db::FILE)).unwrap();
        let day0 = 1_765_756_800_000u64; // 2025-12-15T00:00Z
        c.execute_batch("BEGIN; INSERT INTO camera (id, name, host) VALUES (1, 'A', 'h'), (2, 'B', 'h'), (3, 'C', 'h');").unwrap();
        for day_n in 0..3u64 {
            for cam in 1..=3u64 {
                for i in 0..200u64 {
                    let s = day0 + day_n * 86_400_000 + i * 430_000 + cam * 1000;
                    c.execute(
                        "INSERT INTO event (camera_id, kind, source, start_ms, cause, kinds, triggers, rec_start_ms, rec_end_ms) VALUES (?1, 'motion', 'isapi', ?2, 'event', '[\"motion\"]', 5, ?2, ?3)",
                        (cam as i64, s as i64, (s + 120_000) as i64),
                    )
                    .unwrap();
                    let ev = c.last_insert_rowid();
                    for f in 0..2u64 {
                        let a = (s + f * 60_000) * 90;
                        c.execute(
                            "INSERT INTO recording (camera_id, file, start_90k, end_90k, bytes, event_id, frag_index) VALUES (?1, ?2, ?3, ?4, 1000, ?5, zeroblob(2000))",
                            (cam as i64, format!("{cam}/{ev}/{f}.mp4"), a as i64, (a + 60_000 * 90) as i64, ev),
                        )
                        .unwrap();
                    }
                    for p in 0..5u64 {
                        c.execute("INSERT INTO event_pulse (event_id, t_ms, kind) VALUES (?1, ?2, 'motion')", (ev, (s + p * 20_000) as i64)).unwrap();
                    }
                }
            }
        }
        c.execute_batch("COMMIT; ANALYZE;").unwrap();
        let cams = vec![(1, "A".to_string()), (2, "B".to_string()), (3, "C".to_string())];
        let from = day0 + 86_400_000;
        let mut best = std::time::Duration::MAX;
        for _ in 0..5 {
            let t = std::time::Instant::now();
            let d = day(&c, &cams, from, from + 86_400_000, None, "ann", from + 2 * 86_400_000, &TimeZone::UTC).unwrap();
            best = best.min(t.elapsed());
            assert_eq!(d.clips.len(), 600);
            assert!(d.lanes.iter().all(|l| l.spans.len() == 200 && l.density.iter().map(|b| b[1]).sum::<u32>() == 1000));
        }
        eprintln!("timeline/day, 3 cameras × 200 clips × 2 files: {best:?}");
        if !cfg!(debug_assertions) {
            assert!(best < std::time::Duration::from_millis(30), "{best:?}");
        }
    }
}
