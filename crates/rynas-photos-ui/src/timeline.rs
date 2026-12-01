//! The timeline: every month laid out from the start with its estimated height (days' counts
//! and aspect ratio sums from `GET timeline`), a month's photos fetched and drawn only while it
//! is near the screen (2 screens around), so the page holds a few hundred images at most
//! whatever the library's size. Each day is a justified grid ([`crate::layout`]).

use leptos::prelude::*;
use rynas_api_types::photos::{Bucket, Month, Space, Timeline as TimelineData, flag};
use wasm_bindgen::JsCast;
use wasm_bindgen::closure::Closure;

use crate::api::{self, Fail};
use crate::i18n::{month_label, t};
use crate::layout::{Geometry, estimate_day, justify, rows_height};

/// Height of a month's title line.
const MONTH_HEADER: f64 = 56.0;

#[component]
pub fn Timeline(space: RwSignal<Space>) -> impl IntoView {
    let data = LocalResource::new(move || {
        let s = space.get();
        async move { api::get::<TimelineData>(&format!("/timeline?space={}", space_param(s))).await }
    });
    let width = RwSignal::new(0.0f64);
    let host = NodeRef::<leptos::html::Div>::new();
    // the grid's width: measured now and on every resize
    Effect::new(move || {
        let Some(el) = host.get() else { return };
        width.set(f64::from(el.client_width()));
        let cb = Closure::<dyn Fn(js_sys::Array)>::new(move |entries: js_sys::Array| {
            if let Some(e) = entries.get(0).dyn_ref::<web_sys::ResizeObserverEntry>() {
                width.set(e.content_rect().width());
            }
        });
        if let Ok(ro) = web_sys::ResizeObserver::new(cb.as_ref().unchecked_ref()) {
            ro.observe(&el);
            on_cleanup(move || ro.disconnect());
        }
        cb.forget();
    });
    view! {
        <div class="ph-timeline" node_ref=host>
            {move || match data.get() {
                None => view! { <div class="ph-loading" aria-busy="true"></div> }.into_any(),
                Some(Err(Fail::Missing)) => view! { <p class="ph-note">{t("missing")}</p> }.into_any(),
                Some(Err(_)) => view! {
                    <p class="ph-note">{t("error")}" "<button type="button" class="ph-chip" on:click=move |_| data.refetch()>{t("retry")}</button></p>
                }.into_any(),
                Some(Ok(tl)) if tl.buckets.is_empty() => view! { <p class="ph-note">{t("empty")}</p> }.into_any(),
                Some(Ok(tl)) => {
                    let s = space.get_untracked();
                    tl.buckets
                        .into_iter()
                        .map(|b| view! { <MonthSection bucket=b space=s width=width /> })
                        .collect_view()
                        .into_any()
                }
            }}
        </div>
    }
}

fn space_param(s: Space) -> &'static str {
    match s {
        Space::All => "all",
        Space::Mine => "mine",
        Space::Shared => "shared",
    }
}

/// Estimated height of a month at `width`.
fn estimate_month(b: &Bucket, g: &Geometry) -> f64 {
    MONTH_HEADER + b.days.iter().map(|d| estimate_day(d[1], d[2], g)).sum::<f64>()
}

#[component]
fn MonthSection(bucket: Bucket, space: Space, width: RwSignal<f64>) -> impl IntoView {
    let el = NodeRef::<leptos::html::Section>::new();
    let near = RwSignal::new(false);
    let month: RwSignal<Option<Month>> = RwSignal::new(None);
    let (m, v) = (bucket.m.clone(), bucket.v.clone());
    // near the screen (two screens around it): fetch once, draw; far: only its height
    Effect::new(move || {
        let Some(node) = el.get() else { return };
        let cb = Closure::<dyn Fn(js_sys::Array)>::new(move |entries: js_sys::Array| {
            if let Some(e) = entries.get(0).dyn_ref::<web_sys::IntersectionObserverEntry>() {
                near.set(e.is_intersecting());
            }
        });
        let opts = web_sys::IntersectionObserverInit::new();
        opts.set_root_margin("200% 0px");
        if let Ok(io) = web_sys::IntersectionObserver::new_with_options(cb.as_ref().unchecked_ref(), &opts) {
            io.observe(&node);
            on_cleanup(move || io.disconnect());
        }
        cb.forget();
    });
    let (m2, v2) = (m.clone(), v.clone());
    Effect::new(move || {
        if near.get() && month.with_untracked(Option::is_none) {
            let path = format!("/timeline/{m2}?space={}&v={v2}", space_param(space));
            leptos::task::spawn_local(async move {
                if let Ok(mo) = api::get::<Month>(&path).await {
                    month.set(Some(mo));
                }
            });
        }
    });
    let b2 = bucket.clone();
    let estimate = move || estimate_month(&b2, &Geometry::for_width(width.get()));
    let label = month_label(&m);
    let count = bucket.n;
    view! {
        <section class="ph-month" node_ref=el style:min-height=move || if near.get() && month.with(Option::is_some) { String::new() } else { format!("{}px", estimate().round()) }>
            <h2 class="ph-month-title">{label}<span class="ph-count">{count}" "{t("items")}</span></h2>
            {move || {
                if !near.get() {
                    return ().into_any();
                }
                month.with(|mo| match mo {
                    None => ().into_any(),
                    Some(mo) => days_view(mo, &Geometry::for_width(width.get())).into_any(),
                })
            }}
        </section>
    }
}

/// The days of a loaded month, each a justified grid.
fn days_view(mo: &Month, g: &Geometry) -> impl IntoView + use<> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < mo.id.len() {
        let day = mo.t[i].div_euclid(86_400);
        let mut j = i;
        while j < mo.id.len() && mo.t[j].div_euclid(86_400) == day {
            j += 1;
        }
        let ratios: Vec<f64> = mo.r[i..j].iter().map(|r| f64::from(*r) / 1000.0).collect();
        let rows = justify(&ratios, g);
        let height = rows_height(&rows, g);
        let label = day_label(mo.t[i]);
        let tiles = rows
            .into_iter()
            .map(|row| {
                let cells = (row.start..row.end)
                    .map(|k| {
                        let idx = i + k;
                        let w = (ratios[k] * row.height).floor();
                        tile(mo, idx, w, row.height)
                    })
                    .collect_view();
                view! { <div class="ph-row" style:height=format!("{}px", row.height.round())>{cells}</div> }
            })
            .collect_view();
        out.push(view! {
            <div class="ph-day">
                <h3 class="ph-day-title">{label}</h3>
                <div class="ph-grid" style:height=format!("{}px", height.round())>{tiles}</div>
            </div>
        });
        i = j;
    }
    out.collect_view()
}

fn tile(mo: &Month, i: usize, w: f64, h: f64) -> impl IntoView + use<> {
    let id = mo.id[i];
    let f = mo.f[i];
    let src = (!mo.tv[i].is_empty()).then(|| api::thumb(id, &mo.tv[i]));
    let video = f & flag::VIDEO != 0;
    let dur = mo.dur[i];
    let stack = mo.sk[i];
    view! {
        <a class="ph-tile" href=format!("/photos/asset/{id}") style:width=format!("{w}px") style:height=format!("{}px", h.round())>
            {src.map(|s| view! { <img src=s alt="" loading="lazy" decoding="async" draggable="false" /> })}
            {video.then(|| view! { <span class="ph-badge">{duration(dur)}</span> })}
            {(stack > 1).then(|| view! { <span class="ph-badge ph-stack">{stack}</span> })}
        </a>
    }
}

/// `m:ss` (or `h:mm:ss`) of a video.
pub fn duration(ms: u32) -> String {
    let s = ms / 1000;
    if s >= 3600 { format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60) } else { format!("{}:{:02}", s / 60, s % 60) }
}

/// "Sunday, July 7" in the page's language (`t`: local seconds read as UTC).
fn day_label(t: i64) -> String {
    let d = js_sys::Date::new(&wasm_bindgen::JsValue::from_f64((t * 1000) as f64));
    let opts = js_sys::Object::new();
    for (k, v) in [("weekday", "long"), ("day", "numeric"), ("month", "long"), ("timeZone", "UTC")] {
        let _ = js_sys::Reflect::set(&opts, &k.into(), &v.into());
    }
    d.to_locale_date_string(&crate::i18n::lang(), &opts).as_string().unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations() {
        assert_eq!(duration(0), "0:00");
        assert_eq!(duration(61_500), "1:01");
        assert_eq!(duration(3_723_000), "1:02:03");
    }

    #[test]
    fn month_estimate_adds_days() {
        let g = Geometry { width: 1000.0, row: 200.0, gap: 0.0, day_header: 40.0 };
        let b = Bucket { m: "2024-07".into(), n: 3, v: String::new(), days: vec![[7, 2, 3000], [1, 1, 1500]] };
        assert_eq!(estimate_month(&b, &g), MONTH_HEADER + 240.0 + 240.0);
    }
}
