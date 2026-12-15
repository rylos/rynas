//! The calendar of the Timeline screen (V4, `01-architecture.md` §9.1.6): a month grid from
//! `timeline/calendar` with the active filters; each day shows a 24-cell density bar of the
//! clips starting in each hour, a dot for unreviewed clips (colour of the strongest kind), a
//! hand when a manual recording exists; days without footage are dimmed and not selectable,
//! days beyond retention struck out, future days disabled. "Last 24 hours", "Today",
//! "Yesterday" above the grid; ◀ ▶ change the month. Days are the NAS's.

use leptos::prelude::*;
use rynas_api_types::surveillance::{CalendarDay, CalendarMonth};

use crate::api;
use crate::cameras::{err_note, loading};
use crate::i18n::{t, tf};
use crate::lanes::kind_class;
use crate::shortcuts::Modal;
use crate::timeline::{Dialog, Range, Tl};
use crate::zone::{self, Zone};

/// Blank cells before the first day of `month` (`YYYY-MM`), weeks starting on Monday.
pub fn lead_blanks(month: &str) -> u32 {
    zone::parse_ymd(&format!("{month}-01")).map(|(y, m, d)| zone::weekday(y, m, d)).unwrap_or(0)
}

fn month_label(month: &str) -> String {
    let Some((y, m, _)) = zone::parse_ymd(&format!("{month}-15")) else { return month.to_string() };
    let ms = (zone::days_from_civil(y, m, 15) as u64) * zone::DAY_MS + 12 * zone::HOUR_MS;
    zone::fmt(&Zone::default(), ms, &[("month", "long"), ("year", "numeric")])
}

/// The short names of the days of the week, Monday first, in the page's language.
pub fn weekday_names() -> Vec<String> {
    // 2024-01-01 was a Monday
    let base = zone::days_from_civil(2024, 1, 1) as u64;
    (0..7).map(|i| zone::fmt(&Zone::default(), (base + i) * zone::DAY_MS + 12 * zone::HOUR_MS, &[("weekday", "short")])).collect()
}

#[component]
pub fn CalendarDialog(tl: Tl) -> impl IntoView {
    let month: RwSignal<Option<String>> = RwSignal::new(None);
    let data: RwSignal<Option<Result<CalendarMonth, api::Err>>> = RwSignal::new(None);
    let gen_ = StoredValue::new(0u32);
    let today = move || -> String {
        let now = js_sys::Date::now() as u64;
        data.with(|d| match d {
            Some(Ok(m)) if !m.days.is_empty() => Zone::from_days(&m.days).date(m.now_ms),
            _ => tl.zone.get().date(tl.loaded().map(|d| d.now_ms).unwrap_or(now)),
        })
    };
    // opened: the month of the shown range
    Effect::new(move |_| {
        if tl.dialog.get() != Dialog::Calendar {
            return;
        }
        let m = match tl.range.get_untracked() {
            Range::Day(d) => d.get(..7).map(str::to_string),
            Range::Span(a, _) => Some(tl.zone.get_untracked().date(a)[..7].to_string()),
            Range::Last24 => None,
        };
        let m = m.unwrap_or_else(|| tl.zone.get_untracked().date(tl.loaded_untracked().map(|d| d.now_ms).unwrap_or(js_sys::Date::now() as u64))[..7].to_string());
        month.set(Some(m));
    });
    // the month with the filters, while open
    Effect::new(move |_| {
        let Some(m) = month.get() else { return };
        if tl.dialog.get() != Dialog::Calendar {
            return;
        }
        let q = tl.filter.with(|f| f.query());
        let g = gen_.get_value() + 1;
        gen_.set_value(g);
        let path = if q.is_empty() { format!("/timeline/calendar?month={m}") } else { format!("/timeline/calendar?month={m}&{q}") };
        if data.with_untracked(|d| !matches!(d, Some(Ok(c)) if c.month == m)) {
            data.set(None);
        }
        leptos::task::spawn_local(async move {
            let r = api::sv_get::<CalendarMonth>(&path).await;
            if gen_.try_get_value() == Some(g) {
                data.try_set(Some(r));
            }
        });
    });
    let pick = move |r: Range| {
        tl.set_range(r);
        tl.dialog.set(Dialog::None);
    };
    let picked_day = move || match tl.range.get() {
        Range::Day(d) => Some(d),
        _ => None,
    };
    let names = weekday_names();
    view! {
        <Modal tl=tl kind=Dialog::Calendar title="tl.cal.title" class="sv-cal">
            <div class="sv-row sv-cal-quick">
                <button type="button" class="sv-button sv-small sv-cal-last24" on:click=move |_| pick(Range::Last24)>{move || t("tl.last24")}</button>
                <button type="button" class="sv-button sv-small sv-cal-today" on:click=move |_| pick(Range::Day(today()))>{move || t("tl.today")}</button>
                <button
                    type="button"
                    class="sv-button sv-small sv-cal-yesterday"
                    on:click=move |_| {
                        if let Some(d) = zone::add_days(&today(), -1) {
                            pick(Range::Day(d))
                        }
                    }
                >
                    {move || t("tl.yesterday")}
                </button>
            </div>
            <div class="sv-cal-nav">
                <button
                    type="button"
                    class="sv-button sv-small sv-cal-prev"
                    aria-label=move || t("tl.cal.prev")
                    on:click=move |_| month.update(|m| *m = m.as_deref().and_then(|m| zone::add_months(m, -1)))
                >
                    <span aria-hidden="true">"◀"</span>
                </button>
                <span class="sv-cal-month" aria-live="polite">{move || month.get().map(|m| month_label(&m)).unwrap_or_default()}</span>
                <button
                    type="button"
                    class="sv-button sv-small sv-cal-next"
                    aria-label=move || t("tl.cal.next")
                    disabled=move || month.get().is_some_and(|m| m.as_str() >= today().get(..7).unwrap_or(""))
                    on:click=move |_| month.update(|m| *m = m.as_deref().and_then(|m| zone::add_months(m, 1)))
                >
                    <span aria-hidden="true">"▶"</span>
                </button>
            </div>
            {move || match data.get() {
                None => loading(),
                Some(Err(e)) => err_note(&e, None),
                Some(Ok(cal)) => {
                    let blanks = lead_blanks(&cal.month);
                    let max_h = cal.days.iter().flat_map(|d| d.hours.iter().copied()).max().unwrap_or(0).max(1);
                    let zone_m = Zone::from_days(&cal.days);
                    let picked = picked_day();
                    let names = names.clone();
                    view! {
                        <div class="sv-cal-grid" role="grid" aria-label=month_label(&cal.month)>
                            {names.into_iter().map(|n| view! { <span class="sv-cal-wd" role="columnheader">{n}</span> }).collect_view()}
                            {(0..blanks).map(|_| view! { <span class="sv-cal-blank"></span> }).collect_view()}
                            {cal.days
                                .iter()
                                .map(|d| day_cell(d, cal.now_ms, max_h, &zone_m, picked.as_deref() == Some(d.day.as_str()), move |day| pick(Range::Day(day))))
                                .collect_view()}
                        </div>
                    }
                    .into_any()
                }
            }}
        </Modal>
    }
}

fn day_cell<P: Fn(String) + Copy + Send + Sync + 'static>(d: &CalendarDay, now_ms: u64, max_h: u32, z: &Zone, picked: bool, pick: P) -> impl IntoView + use<P> {
    let future = d.start_ms > now_ms;
    let empty = d.clips == 0 && d.recorded_s == 0;
    let disabled = future || d.beyond_retention || empty;
    let num = d.day.get(8..).map(|s| s.trim_start_matches('0').to_string()).unwrap_or_default();
    let date = zone::fmt(z, d.start_ms + 12 * zone::HOUR_MS, &[("weekday", "long"), ("day", "numeric"), ("month", "long")]);
    let label = if future {
        tf("tl.cal.day_future", &[("date", &date)])
    } else if d.beyond_retention {
        tf("tl.cal.day_gone", &[("date", &date)])
    } else {
        tf("tl.cal.day", &[("date", &date), ("n", &d.clips.to_string()), ("new", &d.unreviewed.to_string())])
    };
    let day = d.day.clone();
    let cells: Vec<f64> = d.hours.iter().map(|n| if *n == 0 { 0.0 } else { 0.25 + 0.75 * f64::from(*n) / f64::from(max_h) }).collect();
    let dot = (d.unreviewed > 0).then(|| format!("sv-cal-dot {}", kind_class(d.unreviewed_kind.unwrap_or_default())));
    view! {
        <button
            type="button"
            role="gridcell"
            class="sv-cal-day"
            class:sv-cal-empty=empty
            class:sv-cal-gone=d.beyond_retention
            class:sv-cal-future=future
            class:sv-cal-picked=picked
            data-day=d.day.clone()
            aria-label=label.clone()
            title=label
            disabled=disabled
            on:click=move |_| pick(day.clone())
        >
            <span class="sv-cal-top">
                <span class="sv-cal-num">{num}</span>
                {d.manual.then(|| view! { <span class="sv-cal-hand" aria-hidden="true">"✋"</span> })}
                {dot.map(|c| view! { <span class=c aria-hidden="true"></span> })}
            </span>
            <span class="sv-cal-bar" aria-hidden="true">
                {cells.into_iter().map(|o| view! { <i style=format!("opacity:{o:.2}")></i> }).collect_view()}
            </span>
        </button>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn months_start_on_their_weekday() {
        // 2026-12-01 is a Tuesday
        assert_eq!(lead_blanks("2026-12"), 1);
        // 2026-03-01 is a Sunday
        assert_eq!(lead_blanks("2026-03"), 6);
        assert_eq!(lead_blanks("2024-01"), 0);
    }
}
