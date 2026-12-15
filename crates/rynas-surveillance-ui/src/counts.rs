//! The events per day or week above the event list (V5, work package U): simple bars of the
//! clips of the last 14 days or 12 weeks in the NAS's zone (`events/counts`, with the list's
//! filters), the alerts and unreviewed clips in each bar's label; a bar opens its day (or week)
//! in the timeline.

use leptos::prelude::*;
use rynas_api_types::surveillance::{CountBucket, CountRow, EventCounts};

use crate::api;
use crate::cameras::err_note;
use crate::i18n::{t, tf};
use crate::timeline::{Filter, Range, Tl};
use crate::zone::{self, DAY_MS, Zone};

/// Days of the day view, weeks of the week view.
pub const DAYS: u64 = 14;
pub const WEEKS: u64 = 12;

/// The request (below the plugin's base) for the period up to `now`.
pub fn counts_path(now: u64, weeks: bool, f: &Filter) -> String {
    let (span, bucket) = if weeks { (WEEKS * 7, "week") } else { (DAYS, "day") };
    // one bucket more than shown: the server starts at the bucket holding `from`
    let from = now.saturating_sub(span * DAY_MS);
    let mut p = format!("/events/counts?from={from}&to={now}&bucket={bucket}");
    let fq = f.query();
    if !fq.is_empty() {
        p.push('&');
        p.push_str(&fq);
    }
    p
}

/// The last `n` rows (the server sends every bucket of the range, oldest first).
pub fn last_rows(rows: &[CountRow], n: usize) -> &[CountRow] {
    &rows[rows.len().saturating_sub(n)..]
}

/// A bar's height, percent of the tallest (at least a sliver when not zero).
pub fn bar_pct(n: u32, max: u32) -> u32 {
    if n == 0 || max == 0 { 0 } else { (n * 100 / max).max(4) }
}

#[component]
pub fn CountBars(tl: Tl) -> impl IntoView {
    let weeks = RwSignal::new(false);
    let data: RwSignal<Option<Result<EventCounts, api::Err>>> = RwSignal::new(None);
    let gen_ = StoredValue::new(0u32);
    let load = move || {
        let g = gen_.get_value() + 1;
        gen_.set_value(g);
        let path = counts_path(js_sys::Date::now() as u64, weeks.get_untracked(), &tl.filter.get_untracked());
        leptos::task::spawn_local(async move {
            let r = api::sv_get::<EventCounts>(&path).await;
            if gen_.try_get_value() == Some(g) {
                if let Ok(c) = &r
                    && crate::alerts::nas_zone().with_untracked(Option::is_none)
                    && c.bucket == CountBucket::Day
                    && !c.rows.is_empty()
                {
                    crate::alerts::nas_zone().set(Some(Zone::from_rows(&c.rows)));
                }
                data.try_set(Some(r));
            }
        });
    };
    Effect::new(move |_| {
        weeks.track();
        tl.filter.track();
        load();
    });
    let toggle = move |w: bool| {
        if weeks.get_untracked() != w {
            weeks.set(w);
        }
    };
    view! {
        <section class="sv-cnt" aria-labelledby="sv-cnt-h">
            <div class="sv-cnt-head">
                <h2 class="sv-h3 sv-cnt-title" id="sv-cnt-h">
                    {move || {
                        let total: u32 = data.with(|d| match d {
                            Some(Ok(c)) => last_rows(&c.rows, if weeks.get() { WEEKS as usize } else { DAYS as usize }).iter().map(|r| r.clips).sum(),
                            _ => 0,
                        });
                        let key = if weeks.get() { "cnt.title_weeks" } else { "cnt.title_days" };
                        tf(key, &[("n", &total.to_string())])
                    }}
                </h2>
                <div class="sv-cnt-toggle" role="group" aria-label=t("cnt.period")>
                    <button type="button" class="sv-button sv-small sv-speed" aria-pressed=move || (!weeks.get()).to_string() on:click=move |_| toggle(false)>
                        {t("cnt.days")}
                    </button>
                    <button type="button" class="sv-button sv-small sv-speed" aria-pressed=move || weeks.get().to_string() on:click=move |_| toggle(true)>
                        {t("cnt.weeks")}
                    </button>
                </div>
            </div>
            {move || match data.get() {
                None => view! { <div class="sv-cnt-bars sv-cnt-wait" aria-hidden="true"></div> }.into_any(),
                Some(Err(e)) => err_note(&e, Some(Callback::new(move |_| load()))),
                Some(Ok(c)) => {
                    let n = if c.bucket == CountBucket::Week { WEEKS as usize } else { DAYS as usize };
                    let rows = last_rows(&c.rows, n).to_vec();
                    let max = rows.iter().map(|r| r.clips).max().unwrap_or(0);
                    let z = tl.zone.get_untracked();
                    let z = if z.known() { z } else { crate::alerts::nas_zone().get_untracked().unwrap_or_else(|| Zone::from_rows(&c.rows)) };
                    let week = c.bucket == CountBucket::Week;
                    let next_starts: Vec<u64> = rows.iter().skip(1).map(|r| r.start_ms).chain([js_sys::Date::now() as u64]).collect();
                    view! {
                        <ul class="sv-cnt-bars">
                            {rows
                                .into_iter()
                                .zip(next_starts)
                                .enumerate()
                                // a week's label is wider: every other one, the last included
                                .map(|(i, (r, end))| bar(tl, r, end, max, week, !week || (n - 1 - i) % 2 == 0, &z))
                                .collect_view()}
                        </ul>
                    }
                    .into_any()
                }
            }}
        </section>
    }
}

/// One bar: the clips of a day or week, opening it in the timeline.
fn bar(tl: Tl, r: CountRow, end: u64, max: u32, week: bool, labeled: bool, z: &Zone) -> impl IntoView + use<> {
    let mid = r.start_ms + 12 * zone::HOUR_MS;
    let (short, long) = if week {
        (zone::fmt(z, mid, &[("day", "numeric"), ("month", "numeric")]), tf("cnt.week_of", &[("day", &zone::fmt(z, mid, &[("day", "numeric"), ("month", "short")]))]))
    } else {
        (zone::fmt(z, mid, &[("day", "numeric")]), zone::fmt(z, mid, &[("weekday", "short"), ("day", "numeric"), ("month", "short")]))
    };
    let mut parts = vec![tf("cnt.clips", &[("n", &r.clips.to_string())])];
    if r.alerts > 0 {
        parts.push(tf("cnt.alerts", &[("n", &r.alerts.to_string())]));
    }
    if r.unreviewed > 0 {
        parts.push(tf("cnt.unreviewed", &[("n", &r.unreviewed.to_string())]));
    }
    let label = format!("{long}: {}", parts.join(", "));
    let pct = bar_pct(r.clips, max);
    let day = r.day.clone();
    let start = r.start_ms;
    let unreviewed = r.unreviewed > 0;
    view! {
        <li class="sv-cnt-item">
            <button
                type="button"
                class="sv-cnt-bar"
                class:sv-cnt-new=unreviewed
                title=label.clone()
                aria-label=label
                on:click=move |_| {
                    if week {
                        tl.set_range(Range::Span(start, end.max(start + 1)));
                    } else {
                        tl.set_range(Range::Day(day.clone()));
                    }
                }
            >
                <span class="sv-cnt-n" aria-hidden="true">{(r.clips > 0).then(|| r.clips.to_string())}</span>
                <span class="sv-cnt-track" aria-hidden="true">
                    <span class="sv-cnt-fill" style=format!("height: {pct}%")></span>
                    {(r.alerts > 0).then(|| view! { <span class="sv-cnt-al"></span> })}
                </span>
                <span class="sv-cnt-lbl" aria-hidden="true">{labeled.then_some(short)}</span>
            </button>
        </li>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_and_bars() {
        let f = Filter { cameras: vec![2], kinds: vec!["motion".into()], unreviewed: false, locked: false };
        let now = 100 * DAY_MS;
        assert_eq!(counts_path(now, false, &Filter::default()), format!("/events/counts?from={}&to={now}&bucket=day", 86 * DAY_MS));
        assert_eq!(counts_path(now, true, &f), format!("/events/counts?from={}&to={now}&bucket=week&cameras=2&kinds=motion", 16 * DAY_MS));
        let rows: Vec<CountRow> = (0..16).map(|i| CountRow { day: format!("d{i}"), ..Default::default() }).collect();
        assert_eq!(last_rows(&rows, 14).len(), 14);
        assert_eq!(last_rows(&rows, 14)[0].day, "d2");
        assert_eq!(last_rows(&rows[..3], 14).len(), 3);
        assert_eq!(bar_pct(0, 10), 0);
        assert_eq!(bar_pct(1, 1000), 4);
        assert_eq!(bar_pct(10, 10), 100);
    }
}
