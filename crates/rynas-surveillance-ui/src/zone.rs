//! Times in the NAS's time zone (V4, work package U). The browser may sit in another zone than
//! the NAS: the offsets come from what the server sends ([`HourMark`]s of a day, the bounds of
//! the calendar's days), never from the browser's zone. Dates are civil dates (proleptic
//! Gregorian) computed here, formatted with `Intl` in UTC after shifting by the offset.

use rynas_api_types::surveillance::{CalendarDay, HourMark};

pub const MIN_MS: u64 = 60_000;
pub const HOUR_MS: u64 = 3_600_000;
pub const DAY_MS: u64 = 86_400_000;
const DAY: i64 = DAY_MS as i64;
const HOUR: i64 = HOUR_MS as i64;

/// The NAS zone's UTC offset over time: `(from_ms, offset_ms)` in order.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Zone {
    pts: Vec<(u64, i64)>,
}

/// Brings an offset known modulo a day into the real range, nearest to `hint` when one is
/// known (offsets +13 h and +14 h are −11 h and −10 h modulo a day).
fn normal(o: i64, hint: Option<i64>) -> i64 {
    let o = o.rem_euclid(DAY);
    match hint {
        Some(h) => [o - DAY, o, o + DAY].into_iter().min_by_key(|c| (c - h).abs()).unwrap_or(o),
        None if o > 12 * HOUR => o - DAY,
        None => o,
    }
}

impl Zone {
    /// From the hour marks of a [`rynas_api_types::surveillance::TimelineDay`]; `day` and
    /// `from_ms` (when a day was asked) settle the offsets beyond ±12 h.
    pub fn from_hours(hours: &[HourMark], day: Option<&str>, from_ms: u64) -> Zone {
        let hint = day.and_then(parse_ymd).map(|(y, m, d)| days_from_civil(y, m, d) * DAY - from_ms as i64);
        let mut pts: Vec<(u64, i64)> = Vec::new();
        for h in hours {
            let o = normal(i64::from(h.hour) * HOUR - h.t_ms as i64, hint.or(pts.last().map(|p| p.1)));
            if pts.last().is_none_or(|p| p.1 != o) {
                pts.push((h.t_ms, o));
            }
        }
        if pts.is_empty()
            && let Some(h) = hint
        {
            pts.push((from_ms, h));
        }
        Zone { pts }
    }

    /// From the days of a calendar month (each day's start is a local midnight).
    pub fn from_days(days: &[CalendarDay]) -> Zone {
        let mut pts: Vec<(u64, i64)> = Vec::new();
        for d in days {
            if let Some((y, m, dd)) = parse_ymd(&d.day) {
                let o = days_from_civil(y, m, dd) * DAY - d.start_ms as i64;
                if pts.last().is_none_or(|p| p.1 != o) {
                    pts.push((d.start_ms, o));
                }
            }
        }
        Zone { pts }
    }

    /// V5: from the rows of `events/counts` (each row starts at a local midnight; a week's at
    /// its Monday's).
    pub fn from_rows(rows: &[rynas_api_types::surveillance::CountRow]) -> Zone {
        let mut pts: Vec<(u64, i64)> = Vec::new();
        for r in rows {
            if let Some((y, m, d)) = parse_ymd(&r.day) {
                let o = days_from_civil(y, m, d) * DAY - r.start_ms as i64;
                if pts.last().is_none_or(|p| p.1 != o) {
                    pts.push((r.start_ms, o));
                }
            }
        }
        Zone { pts }
    }

    /// V5: the browser's own offset now, when the NAS's cannot be read.
    pub fn browser() -> Zone {
        let d = js_sys::Date::new_0();
        Zone { pts: vec![(0, -(d.get_timezone_offset() as i64) * 60_000)] }
    }

    pub fn known(&self) -> bool {
        !self.pts.is_empty()
    }

    /// The offset at `t` (ms to add to UTC).
    pub fn offset(&self, t: u64) -> i64 {
        let i = self.pts.partition_point(|p| p.0 <= t);
        self.pts.get(i.saturating_sub(1)).map(|p| p.1).unwrap_or(0)
    }

    /// Local wall-clock ms (as if UTC) of `t`.
    pub fn local(&self, t: u64) -> i64 {
        t as i64 + self.offset(t)
    }

    /// The local civil date of `t`.
    pub fn ymd(&self, t: u64) -> (i32, u32, u32) {
        civil_from_days(self.local(t).div_euclid(DAY))
    }

    /// `YYYY-MM-DD` of `t` in the NAS's zone.
    pub fn date(&self, t: u64) -> String {
        let (y, m, d) = self.ymd(t);
        ymd_string(y, m, d)
    }

    /// Local hours, minutes, seconds of `t`.
    pub fn hms(&self, t: u64) -> (u32, u32, u32) {
        let s = self.local(t).rem_euclid(DAY) / 1000;
        ((s / 3600) as u32, (s / 60 % 60) as u32, (s % 60) as u32)
    }

    /// The UTC time of a local wall-clock time (as if UTC), using the offset around it.
    pub fn utc_of_local(&self, local: i64) -> u64 {
        let guess = (local - self.offset(local.max(0) as u64)).max(0) as u64;
        (local - self.offset(guess)).max(0) as u64
    }
}

/// Days since 1970-01-01 of a civil date.
pub fn days_from_civil(y: i32, m: u32, d: u32) -> i64 {
    let y = i64::from(y) - i64::from(m <= 2);
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let m = i64::from(m);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + i64::from(d) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// The civil date of a day count since 1970-01-01.
pub fn civil_from_days(z: i64) -> (i32, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    ((yoe + era * 400 + i64::from(m <= 2)) as i32, m, d)
}

pub fn parse_ymd(s: &str) -> Option<(i32, u32, u32)> {
    let mut it = s.split('-');
    let y = it.next()?.parse().ok()?;
    let m: u32 = it.next()?.parse().ok()?;
    let d: u32 = it.next()?.parse().ok()?;
    (it.next().is_none() && (1..=12).contains(&m) && (1..=31).contains(&d)).then_some((y, m, d))
}

pub fn ymd_string(y: i32, m: u32, d: u32) -> String {
    format!("{y:04}-{m:02}-{d:02}")
}

/// `YYYY-MM-DD` moved by `n` days.
pub fn add_days(date: &str, n: i64) -> Option<String> {
    let (y, m, d) = parse_ymd(date)?;
    let (y, m, d) = civil_from_days(days_from_civil(y, m, d) + n);
    Some(ymd_string(y, m, d))
}

/// `YYYY-MM` moved by `n` months.
pub fn add_months(month: &str, n: i32) -> Option<String> {
    let (y, m) = month.split_once('-')?;
    let (y, m): (i32, i32) = (y.parse().ok()?, m.parse().ok()?);
    let k = y * 12 + (m - 1) + n;
    Some(format!("{:04}-{:02}", k.div_euclid(12), k.rem_euclid(12) + 1))
}

/// Day of the week of a civil date, 0 = Monday.
pub fn weekday(y: i32, m: u32, d: u32) -> u32 {
    // 1970-01-01 was a Thursday
    (days_from_civil(y, m, d) + 3).rem_euclid(7) as u32
}

/// `"HH:MM"` of a local wall-clock time.
pub fn hhmm(local: i64) -> String {
    let m = local.rem_euclid(DAY) / 60_000;
    format!("{:02}:{:02}", m / 60, m % 60)
}

/// `"HH:MM:SS"` of a local wall-clock time.
pub fn hhmmss(local: i64) -> String {
    let s = local.rem_euclid(DAY) / 1000;
    format!("{:02}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
}

// --- formatting in the page's language ----------------------------------------------------------

fn hour_cycle() -> Option<String> {
    web_sys::window()?.document()?.document_element()?.get_attribute("data-hour-cycle").filter(|h| !h.is_empty())
}

/// `t` shifted into the NAS zone, formatted by `Intl` with `pairs` (in UTC, so the browser's
/// own zone plays no part).
pub fn fmt(z: &Zone, t: u64, pairs: &[(&str, &str)]) -> String {
    let d = js_sys::Date::new(&wasm_bindgen::JsValue::from_f64(z.local(t) as f64));
    let o = js_sys::Object::new();
    for (k, v) in pairs.iter().chain([("timeZone", "UTC")].iter()) {
        let _ = js_sys::Reflect::set(&o, &(*k).into(), &(*v).into());
    }
    if let Some(h) = hour_cycle() {
        let _ = js_sys::Reflect::set(&o, &"hourCycle".into(), &h.into());
    }
    d.to_locale_string(&crate::i18n::lang(), &o).as_string().unwrap_or_default()
}

/// "14:02:31" in the NAS zone.
pub fn time_s(z: &Zone, t: u64) -> String {
    fmt(z, t, &[("hour", "2-digit"), ("minute", "2-digit"), ("second", "2-digit")])
}

/// "14:02" in the NAS zone.
pub fn time_m(z: &Zone, t: u64) -> String {
    fmt(z, t, &[("hour", "2-digit"), ("minute", "2-digit")])
}

/// "Tue 15 Dec" in the NAS zone.
pub fn day_short(z: &Zone, t: u64) -> String {
    fmt(z, t, &[("weekday", "short"), ("day", "numeric"), ("month", "short")])
}

/// "Tue 15 Dec, 14:02" in the NAS zone.
pub fn day_time(z: &Zone, t: u64) -> String {
    fmt(z, t, &[("weekday", "short"), ("day", "numeric"), ("month", "short"), ("hour", "2-digit"), ("minute", "2-digit")])
}

/// A length as hours and minutes ("2 hr 14 min", "38 sec").
pub fn length(ms: u64) -> String {
    let s = ms / 1000;
    if s < 60 {
        return crate::i18n::unit(s as f64, "second");
    }
    let (h, m) = (s / 3600, s / 60 % 60);
    match (h, m) {
        (0, m) => crate::i18n::unit(m as f64, "minute"),
        (h, 0) => crate::i18n::unit(h as f64, "hour"),
        (h, m) => format!("{} {}", crate::i18n::unit(h as f64, "hour"), crate::i18n::unit(m as f64, "minute")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn civil_dates() {
        assert_eq!(days_from_civil(1970, 1, 1), 0);
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        let d = days_from_civil(2026, 12, 15);
        assert_eq!(civil_from_days(d), (2026, 12, 15));
        assert_eq!(civil_from_days(days_from_civil(2024, 2, 28) + 1), (2024, 2, 29));
        assert_eq!(weekday(2026, 12, 15), 1); // a Tuesday
        assert_eq!(add_days("2026-12-31", 1).as_deref(), Some("2027-01-01"));
        assert_eq!(add_days("2026-03-01", -1).as_deref(), Some("2026-02-28"));
        assert_eq!(add_months("2026-12", 1).as_deref(), Some("2027-01"));
        assert_eq!(add_months("2026-01", -1).as_deref(), Some("2025-12"));
        assert_eq!(parse_ymd("2026-13-01"), None);
        assert_eq!(hhmm(3_600_000 * 25 + 60_000 * 7), "01:07");
        assert_eq!(hhmmss(-1000), "23:59:59");
    }

    /// Europe/Rome on 2026-03-29 (23 hours): +1 h until 01:00 UTC, +2 h after.
    #[test]
    fn offsets_from_hour_marks_across_dst() {
        let midnight = (days_from_civil(2026, 3, 29) * DAY - HOUR) as u64; // 00:00 local = 23:00 UTC
        let mut hours = vec![HourMark { t_ms: midnight, hour: 0 }, HourMark { t_ms: midnight + HOUR_MS, hour: 1 }];
        // 02:00 does not exist: 01:00 UTC is 03:00 local
        for k in 2..23u64 {
            hours.push(HourMark { t_ms: midnight + k * HOUR_MS, hour: (k + 1) as u8 });
        }
        let z = Zone::from_hours(&hours, Some("2026-03-29"), midnight);
        assert_eq!(z.offset(midnight), HOUR);
        assert_eq!(z.offset(midnight + 3 * HOUR_MS), 2 * HOUR);
        assert_eq!(z.date(midnight), "2026-03-29");
        assert_eq!(z.hms(midnight + 2 * HOUR_MS), (3, 0, 0));
        assert_eq!(z.date(midnight - 1), "2026-03-28");
    }

    #[test]
    fn far_east_offsets_need_the_day() {
        // UTC+13: local midnight of 2026-12-15 is 11:00 UTC on the 14th
        let start = (days_from_civil(2026, 12, 15) * DAY - 13 * HOUR) as u64;
        let z = Zone::from_hours(&[HourMark { t_ms: start, hour: 0 }], Some("2026-12-15"), start);
        assert_eq!(z.offset(start), 13 * HOUR);
        let z = Zone::from_days(&[CalendarDay { day: "2026-12-15".into(), start_ms: start, end_ms: start + DAY_MS, ..Default::default() }]);
        assert_eq!(z.offset(start + 5), 13 * HOUR);
        assert_eq!(z.utc_of_local(days_from_civil(2026, 12, 15) * DAY), start);
        assert_eq!(Zone::default().offset(5), 0);
    }
}
