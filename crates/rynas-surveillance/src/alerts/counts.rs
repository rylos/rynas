//! `events/counts`: clips, merged events, kinds, alerts and unreviewed clips per day or ISO
//! week in the NAS's zone, every bucket of the range present (zeros included). Days are cut
//! with the zone's rules, so a DST day has 23 or 25 hours.

use jiff::civil::{Date, Weekday};
use jiff::tz::TimeZone;
use rusqlite::Connection;
use rynas_api_types::surveillance::{CountBucket, CountRow, EventCounts, EventKind};

use crate::api::recordings::kind_of;
use crate::timeline::clips::{START, Sel};
use crate::timeline::day::zone_name;

/// Most days a range may cover.
pub const RANGE_MAX_DAYS: i64 = 400;
/// Buckets given without a range: 14 days, 12 weeks.
pub const DEFAULT_DAYS: i64 = 14;
pub const DEFAULT_WEEKS: i64 = 12;

/// The local date of `t_ms`.
pub fn date_of(tz: &TimeZone, t_ms: u64) -> Date {
    jiff::Timestamp::from_millisecond(t_ms as i64).map(|t| t.to_zoned(tz.clone()).date()).unwrap_or_default()
}

/// A query bound: `YYYY-MM-DD` or Unix ms.
pub fn parse_bound(tz: &TimeZone, s: &str) -> Option<Date> {
    if let Ok(d) = s.parse::<Date>() {
        return Some(d);
    }
    s.parse::<u64>().ok().map(|ms| date_of(tz, ms))
}

/// The Monday of `d`'s ISO week.
pub fn monday(d: Date) -> Date {
    let back = i64::from(d.weekday().to_monday_zero_offset());
    d.checked_sub(jiff::Span::new().days(back)).unwrap_or(d)
}

fn start_ms(tz: &TimeZone, d: Date) -> Result<u64, String> {
    Ok(d.to_zoned(tz.clone()).map_err(|e| e.to_string())?.timestamp().as_millisecond().max(0) as u64)
}

/// The buckets from the one holding `from` to the one holding `to` (both dates included):
/// each row's day and start, and the end of the last one.
pub fn buckets(tz: &TimeZone, bucket: CountBucket, from: Date, to: Date) -> Result<(Vec<CountRow>, u64), String> {
    if to < from {
        return Err("to must not be before from".into());
    }
    let days = i64::from(from.until(to).map_err(|e| e.to_string())?.get_days());
    if days >= RANGE_MAX_DAYS {
        return Err(format!("at most {RANGE_MAX_DAYS} days"));
    }
    let (mut d, step) = match bucket {
        CountBucket::Day => (from, 1),
        CountBucket::Week => (monday(from), 7),
    };
    let mut rows = Vec::new();
    while d <= to {
        rows.push(CountRow { day: d.to_string(), start_ms: start_ms(tz, d)?, ..Default::default() });
        d = d.checked_add(jiff::Span::new().days(step)).map_err(|e| e.to_string())?;
    }
    Ok((rows, start_ms(tz, d)?))
}

/// The default range ending today.
pub fn default_range(tz: &TimeZone, bucket: CountBucket, now_ms: u64) -> (Date, Date) {
    let today = date_of(tz, now_ms);
    let back = match bucket {
        CountBucket::Day => DEFAULT_DAYS - 1,
        CountBucket::Week => (DEFAULT_WEEKS - 1) * 7,
    };
    let from = today.checked_sub(jiff::Span::new().days(back)).unwrap_or(today);
    (if bucket == CountBucket::Week { monday(from) } else { from }, today)
}

/// Fills the rows for `sel` (its cameras are those the user may play).
pub fn counts(c: &Connection, sel: &Sel<'_>, tz: &TimeZone, bucket: CountBucket, from: Date, to: Date) -> Result<EventCounts, String> {
    let (mut rows, end) = buckets(tz, bucket, from, to)?;
    let first = rows.first().map_or(0, |r| r.start_ms);
    let idx = |rows: &[CountRow], t: u64| rows.partition_point(|r| r.start_ms <= t).checked_sub(1);
    let user = sel.user.replace('\'', "''");
    let sql = format!(
        "SELECT e.cause, e.kinds, e.triggers, {START}, EXISTS (SELECT 1 FROM event_review v WHERE v.event_id = e.id AND v.user = '{user}') \
         FROM event e WHERE {} AND {START} >= ?1 AND {START} < ?2",
        sel.where_sql(c)?
    );
    let mut st = c.prepare(&sql).map_err(|e| e.to_string())?;
    let found = st
        .query_map((first as i64, end as i64), |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?, r.get::<_, i64>(3)? as u64, r.get::<_, bool>(4)?)))
        .map_err(|e| e.to_string())?;
    for f in found {
        let (cause, kinds, triggers, start, reviewed) = f.map_err(|e| e.to_string())?;
        let Some(i) = idx(&rows, start) else { continue };
        let row = &mut rows[i];
        row.clips += 1;
        row.events += triggers.max(0) as u32;
        if !reviewed {
            row.unreviewed += 1;
        }
        let mut ks: Vec<EventKind> = serde_json::from_str::<Vec<String>>(&kinds).unwrap_or_default().iter().map(|k| kind_of(k)).collect();
        if cause == "manual" {
            ks.push(EventKind::Manual);
        }
        ks.sort_by_key(|k| crate::alerts::store::kind_str(*k));
        ks.dedup();
        for k in ks {
            match row.kinds.iter_mut().find(|x| x.0 == k) {
                Some(x) => x.1 += 1,
                None => row.kinds.push((k, 1)),
            }
        }
    }
    if !sel.cameras.is_empty() {
        let ids = sel.cameras.iter().map(u64::to_string).collect::<Vec<_>>().join(",");
        let mut st = c.prepare(&format!("SELECT at_ms FROM alert WHERE camera_id IN ({ids}) AND at_ms >= ?1 AND at_ms < ?2 AND problem IS NULL")).map_err(|e| e.to_string())?;
        for t in st.query_map((first as i64, end as i64), |r| r.get::<_, i64>(0)).map_err(|e| e.to_string())? {
            if let Some(i) = idx(&rows, t.map_err(|e| e.to_string())? as u64) {
                rows[i].alerts += 1;
            }
        }
    }
    Ok(EventCounts { zone: zone_name(tz), bucket, rows })
}

/// `Weekday` as 0 Monday … 6 Sunday.
pub fn weekday_index(w: Weekday) -> u8 {
    w.to_monday_zero_offset() as u8
}

#[cfg(test)]
mod tests {
    use super::*;
    use rynas_api_types::surveillance::ClipFilter;

    #[test]
    fn days_and_weeks_across_a_dst_change() {
        let rome = TimeZone::get("Europe/Rome").unwrap();
        let d = tempfile::tempdir().unwrap();
        let c = crate::db::open(&d.path().join(crate::db::FILE)).unwrap();
        c.execute_batch("INSERT INTO camera (id, name, host) VALUES (1, 'A', 'h'), (2, 'B', 'h');").unwrap();
        // 2026-03-29 (DST starts) begins at 2026-03-28T23:00Z and has 23 hours
        let d29 = 1_774_738_800_000u64;
        let ins = |id: i64, cam: i64, cause: &str, kinds: &str, s: u64, triggers: i64| {
            c.execute(
                "INSERT INTO event (id, camera_id, kind, source, start_ms, cause, kinds, rec_start_ms, triggers) VALUES (?1, ?2, 'motion', 'x', ?3, ?4, ?5, ?3, ?6)",
                rusqlite::params![id, cam, s as i64, cause, kinds, triggers],
            )
            .unwrap();
        };
        ins(1, 1, "event", r#"["motion","pir"]"#, d29 + 30 * 60_000, 4); // 00:30 local on the 29th
        ins(2, 1, "event", r#"["motion"]"#, d29 + 22 * 3_600_000 + 50 * 60_000, 1); // 23:50 local, still the 29th (23 h day)
        ins(3, 1, "manual", "[]", d29 + 23 * 3_600_000 + 10 * 60_000, 0); // 00:10 on the 30th
        ins(4, 2, "event", r#"["motion"]"#, d29 + 3_600_000, 2); // camera 2: not selected
        c.execute("INSERT INTO event_review (event_id, user, reviewed_ms) VALUES (1, 'ann', 1)", []).unwrap();
        c.execute(
            "INSERT INTO alert (camera_id, camera, kind, at_ms, start_ms) VALUES (1, 'A', 'motion', ?1, ?1), (1, 'A', 'motion', ?2, ?2)",
            ((d29 + 60_000) as i64, (d29 - 60_000) as i64),
        )
        .unwrap();
        let none = ClipFilter::default();
        let sel = Sel { cameras: &[1], filter: &none, user: "ann", now_ms: d29 + 86_400_000 * 3 };
        let from: Date = "2026-03-27".parse().unwrap();
        let to: Date = "2026-03-31".parse().unwrap();
        let x = counts(&c, &sel, &rome, CountBucket::Day, from, to).unwrap();
        assert_eq!((x.zone.as_str(), x.rows.len()), ("Europe/Rome", 5));
        let days: Vec<&str> = x.rows.iter().map(|r| r.day.as_str()).collect();
        assert_eq!(days, ["2026-03-27", "2026-03-28", "2026-03-29", "2026-03-30", "2026-03-31"]);
        assert_eq!(x.rows[3].start_ms - x.rows[2].start_ms, 23 * 3_600_000, "the DST day has 23 hours");
        let r = &x.rows[2];
        assert_eq!((r.clips, r.events, r.unreviewed, r.alerts), (2, 5, 1, 1));
        assert_eq!(r.kinds.iter().find(|k| k.0 == EventKind::Motion).map(|k| k.1), Some(2));
        assert_eq!(r.kinds.iter().find(|k| k.0 == EventKind::Pir).map(|k| k.1), Some(1));
        assert_eq!((x.rows[3].clips, x.rows[3].kinds.clone()), (1, vec![(EventKind::Manual, 1)]));
        assert_eq!((x.rows[1].alerts, x.rows[0].clips, x.rows[4].clips), (1, 0, 0), "zeros included");
        // weeks: Monday 2026-03-23 and Monday 2026-03-30
        let w = counts(&c, &sel, &rome, CountBucket::Week, from, to).unwrap();
        assert_eq!(w.rows.iter().map(|r| r.day.as_str()).collect::<Vec<_>>(), ["2026-03-23", "2026-03-30"]);
        assert_eq!((w.rows[0].clips, w.rows[0].alerts, w.rows[1].clips), (2, 2, 1));
        assert_eq!(w.rows[1].start_ms - w.rows[0].start_ms, 7 * 86_400_000 - 3_600_000);
        // too long
        assert!(counts(&c, &sel, &rome, CountBucket::Day, "2025-01-01".parse().unwrap(), to).is_err());
        assert!(counts(&c, &sel, &rome, CountBucket::Day, to, from).is_err());
    }

    #[test]
    fn bounds_and_defaults() {
        let utc = TimeZone::UTC;
        assert_eq!(parse_bound(&utc, "2026-03-29"), Some("2026-03-29".parse().unwrap()));
        assert_eq!(parse_bound(&utc, "1774738800000"), Some("2026-03-28".parse().unwrap()));
        assert_eq!(parse_bound(&utc, "x"), None);
        let (f, t) = default_range(&utc, CountBucket::Day, 1_774_738_800_000);
        assert_eq!((f.to_string(), t.to_string()), ("2026-03-15".into(), "2026-03-28".into()));
        let (f, _) = default_range(&utc, CountBucket::Week, 1_774_738_800_000);
        assert_eq!(f.weekday(), Weekday::Monday);
    }
}
