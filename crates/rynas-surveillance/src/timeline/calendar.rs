//! `timeline/calendar`: per-day summaries of a month in the NAS's zone (§9.1.6): matching
//! clips, their hours, the unreviewed ones and their strongest kind, manual recordings,
//! recorded seconds, days beyond the oldest footage. One query over the month's clips.

use jiff::tz::TimeZone;
use rusqlite::Connection;
use rynas_api_types::surveillance::{CalendarDay, CalendarMonth, EventKind};

use super::clips::{START, Sel, strongest};
use super::day::zone_name;
use crate::api::recordings::kind_of;
use crate::media::TICKS_PER_MS;

/// The month `YYYY-MM` as (year, month).
pub fn parse_month(s: &str) -> Option<(i16, i8)> {
    let (y, m) = s.split_once('-')?;
    let (y, m): (i16, i8) = (y.parse().ok()?, m.parse().ok()?);
    (y.to_string().len() == 4 && m.to_string().len() <= 2 && (1..=12).contains(&m) && (1970..9999).contains(&y)).then_some((y, m))
}

/// The month holding `t_ms` in `tz`.
pub fn month_of(tz: &TimeZone, t_ms: u64) -> (i16, i8) {
    jiff::Timestamp::from_millisecond(t_ms as i64).map(|t| t.to_zoned(tz.clone()).date()).map_or((1970, 1), |d| (d.year(), d.month()))
}

/// The calendar of `year`-`month` for `sel`.
pub fn month(c: &Connection, sel: &Sel<'_>, year: i16, month: i8, tz: &TimeZone) -> Result<CalendarMonth, String> {
    let first = jiff::civil::Date::new(year, month, 1).map_err(|e| e.to_string())?;
    let mut days = Vec::new();
    let mut d = first;
    while d.month() == month && d.year() == year {
        let a = d.to_zoned(tz.clone()).map_err(|e| e.to_string())?.timestamp().as_millisecond().max(0) as u64;
        let next = d.tomorrow().map_err(|e| e.to_string())?;
        let b = next.to_zoned(tz.clone()).map_err(|e| e.to_string())?.timestamp().as_millisecond().max(0) as u64;
        days.push(CalendarDay { day: d.to_string(), start_ms: a, end_ms: b, ..CalendarDay::default() });
        d = next;
    }
    let (m_from, m_to) = (days[0].start_ms, days[days.len() - 1].end_ms);
    for day in days.iter_mut().filter(|x| x.start_ms <= sel.now_ms) {
        day.hours = vec![0; (day.end_ms - day.start_ms).div_ceil(3_600_000) as usize];
    }
    let user = sel.user.replace('\'', "''");
    let sql = format!(
        "SELECT e.cause, e.kinds, {START}, e.rec_end_ms, EXISTS (SELECT 1 FROM event_review v WHERE v.event_id = e.id AND v.user = '{user}') \
         FROM event e WHERE {} AND {START} >= ?1 AND {START} < ?2",
        sel.where_sql(c)?
    );
    let mut st = c.prepare(&sql).map_err(|e| e.to_string())?;
    let rows = st
        .query_map((m_from as i64, m_to as i64), |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)? as u64, r.get::<_, Option<i64>>(3)?.map(|v| v as u64), r.get::<_, bool>(4)?))
        })
        .map_err(|e| e.to_string())?;
    for r in rows {
        let (cause, kinds, start, end, reviewed) = r.map_err(|e| e.to_string())?;
        let i = days.partition_point(|d| d.end_ms <= start);
        let Some(day) = days.get_mut(i) else { continue };
        day.clips += 1;
        day.recorded_s += end.unwrap_or(sel.now_ms).saturating_sub(start) / 1000;
        if let Some(h) = day.hours.get_mut(((start - day.start_ms) / 3_600_000) as usize) {
            *h += 1;
        }
        let manual = cause == "manual";
        day.manual |= manual;
        if !reviewed {
            day.unreviewed += 1;
            let kinds: Vec<EventKind> = serde_json::from_str::<Vec<String>>(&kinds).unwrap_or_default().iter().map(|k| kind_of(k)).collect();
            let k = strongest(&kinds).unwrap_or(if manual { EventKind::Manual } else { EventKind::Other });
            if day.unreviewed_kind.is_none_or(|u| k.strength() > u.strength()) {
                day.unreviewed_kind = Some(k);
            }
        }
    }
    let first_ms = oldest(c, sel.cameras)?;
    for day in &mut days {
        day.beyond_retention = first_ms.is_some_and(|f| day.end_ms <= f);
    }
    Ok(CalendarMonth { month: format!("{year:04}-{month:02}"), tz: zone_name(tz), days, first_ms, now_ms: sel.now_ms })
}

/// The oldest footage of `cameras` (any clip), Unix ms.
fn oldest(c: &Connection, cameras: &[u64]) -> Result<Option<u64>, String> {
    let mut st = c.prepare_cached("SELECT min(start_90k) FROM recording WHERE camera_id = ?1").map_err(|e| e.to_string())?;
    let mut out: Option<u64> = None;
    for cam in cameras {
        let m: Option<i64> = st.query_row([*cam as i64], |r| r.get(0)).map_err(|e| e.to_string())?;
        if let Some(m) = m {
            let m = m as u64 / TICKS_PER_MS;
            out = Some(out.map_or(m, |o| o.min(m)));
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rynas_api_types::surveillance::ClipFilter;

    #[test]
    fn months_are_read() {
        assert_eq!(parse_month("2026-03"), Some((2026, 3)));
        assert_eq!(parse_month("2026-3"), Some((2026, 3)));
        assert!(parse_month("9999-12").is_none(), "its end is no date");
        assert!(parse_month("2026-13").is_none() && parse_month("26-01").is_none() && parse_month("x").is_none());
        let rome = TimeZone::get("Europe/Rome").unwrap();
        // 2026-03-31T22:30Z is April 1st in Rome
        assert_eq!(month_of(&rome, 1_774_996_200_000), (2026, 4));
        assert_eq!(month_of(&TimeZone::UTC, 1_774_996_200_000), (2026, 3));
    }

    #[test]
    fn a_month_with_a_dst_day_counts_clips_by_local_day_and_hour() {
        let rome = TimeZone::get("Europe/Rome").unwrap();
        let d = tempfile::tempdir().unwrap();
        let c = crate::db::open(&d.path().join(crate::db::FILE)).unwrap();
        // 2026-03-29 starts at 2026-03-28T23:00Z and has 23 hours; 03:30 local is 01:30Z
        let d29 = 1_774_738_800_000u64;
        let at = |h: f64| d29 + (h * 3_600_000.0) as u64;
        c.execute_batch("INSERT INTO camera (id, name, host) VALUES (1, 'A', 'h'), (2, 'B', 'h');").unwrap();
        let ins = |id: i64, cam: i64, cause: &str, kinds: &str, s: u64, e: Option<u64>| {
            c.execute(
                "INSERT INTO event (id, camera_id, kind, source, start_ms, cause, kinds, rec_start_ms, rec_end_ms) VALUES (?1, ?2, 'motion', 'x', ?3, ?4, ?5, ?3, ?6)",
                rusqlite::params![id, cam, s as i64, cause, kinds, e.map(|v| v as i64)],
            )
            .unwrap();
        };
        ins(1, 1, "event", r#"["motion"]"#, at(0.5), Some(at(0.5) + 60_000)); // 00:30 local
        ins(2, 1, "event", r#"["motion","line"]"#, at(2.5), Some(at(2.5) + 30_000)); // 03:30 local, the 3rd hour
        ins(3, 2, "manual", "[]", at(22.9), Some(at(22.9) + 10_000)); // 23:54 local
        ins(4, 1, "event", r#"["pir"]"#, at(23.5), Some(at(23.5) + 1000)); // March 30th
        ins(5, 1, "event", r#"["motion"]"#, d29 - 86_400_000 * 10, Some(d29 - 86_400_000 * 10 + 1000)); // March 19th
        c.execute("INSERT INTO recording (camera_id, file, start_90k, end_90k, event_id) VALUES (1, 'f', ?1, ?1, 5)", [((d29 - 86_400_000 * 10) * 90) as i64]).unwrap();
        c.execute("INSERT INTO event_review (event_id, user, reviewed_ms) VALUES (1, 'ann', 1)", []).unwrap();
        let none = ClipFilter::default();
        let now = d29 + 46 * 3_600_000; // March 30th, 23:00 local
        let sel = Sel { cameras: &[1, 2], filter: &none, user: "ann", now_ms: now };
        let m = month(&c, &sel, 2026, 3, &rome).unwrap();
        assert_eq!((m.month.as_str(), m.tz.as_str(), m.days.len()), ("2026-03", "Europe/Rome", 31));
        let x = &m.days[28];
        assert_eq!((x.day.as_str(), x.end_ms - x.start_ms, x.hours.len()), ("2026-03-29", 23 * 3_600_000, 23));
        assert_eq!((x.clips, x.unreviewed, x.unreviewed_kind, x.manual, x.recorded_s), (3, 2, Some(EventKind::Line), true, 60 + 30 + 10));
        assert_eq!((x.hours[0], x.hours[2], x.hours[22]), (1, 1, 1));
        assert_eq!(m.days[27].hours.len(), 24);
        assert_eq!((m.days[29].clips, m.days[29].unreviewed_kind), (1, Some(EventKind::Pir)));
        assert_eq!(m.days[18].clips, 1);
        assert!(m.days[17].beyond_retention && !m.days[18].beyond_retention);
        assert_eq!(m.first_ms, Some(d29 - 86_400_000 * 10));
        assert!(m.days[30].hours.is_empty() && m.days[30].clips == 0, "the future is empty");
        // a filter: manual only, then camera 1 only
        let manual = ClipFilter { kinds: vec!["manual".into()], ..ClipFilter::default() };
        let mm = month(&c, &Sel { filter: &manual, ..sel.clone() }, 2026, 3, &rome).unwrap();
        assert_eq!((mm.days[28].clips, mm.days[28].unreviewed_kind), (1, Some(EventKind::Manual)));
        let one = month(&c, &Sel { cameras: &[1], ..sel.clone() }, 2026, 3, &rome).unwrap();
        assert!(!one.days[28].manual && one.days[28].clips == 2);
        // October: 25 hours on the 25th
        let oct = month(&c, &Sel { now_ms: u64::MAX / 4, ..sel }, 2026, 10, &rome).unwrap();
        assert_eq!(oct.days[24].hours.len(), 25);
    }

    #[test]
    fn a_busy_month_is_counted_fast() {
        let d = tempfile::tempdir().unwrap();
        let c = crate::db::open(&d.path().join(crate::db::FILE)).unwrap();
        let day0 = 1_764_547_200_000u64; // 2025-12-01T00:00Z
        c.execute_batch("BEGIN; INSERT INTO camera (id, name, host) VALUES (1, 'A', 'h'), (2, 'B', 'h'), (3, 'C', 'h');").unwrap();
        for n in 0..31 * 200u64 {
            for cam in 1..=3i64 {
                let s = day0 + n * 432_000 + cam as u64;
                c.execute(
                    "INSERT INTO event (camera_id, kind, source, start_ms, cause, kinds, rec_start_ms, rec_end_ms) VALUES (?1, 'motion', 'x', ?2, 'event', '[\"motion\"]', ?2, ?3)",
                    (cam, s as i64, (s + 60_000) as i64),
                )
                .unwrap();
            }
        }
        c.execute_batch("COMMIT; ANALYZE;").unwrap();
        let none = ClipFilter::default();
        let sel = Sel { cameras: &[1, 2, 3], filter: &none, user: "ann", now_ms: day0 + 40 * 86_400_000 };
        let mut best = std::time::Duration::MAX;
        for _ in 0..5 {
            let t = std::time::Instant::now();
            let m = month(&c, &sel, 2025, 12, &TimeZone::UTC).unwrap();
            best = best.min(t.elapsed());
            assert!(m.days.iter().all(|d| d.clips == 600), "{:?}", m.days.iter().map(|d| d.clips).collect::<Vec<_>>());
        }
        eprintln!("timeline/calendar, 3 cameras × 200 clips × 31 days: {best:?}");
        if !cfg!(debug_assertions) {
            assert!(best < std::time::Duration::from_millis(20), "{best:?}");
        }
    }
}
