//! The timeline (`docs/research/photos-timeline.md`):
//!
//! - every month has a height from the start (its days' counts and aspect ratio sums, then its
//!   real layout once loaded), so the whole library has its length at once and the scrollbar
//!   means time;
//! - only what is near the screen exists: months are fetched within 2 screens of it and only
//!   the rows within a screen of it are in the page (absolutely placed), whatever the
//!   library's or a day's size;
//! - a month above the screen that changes height (estimate → real layout) moves the scroll
//!   position by the same amount: what is on screen does not jump;
//! - the scrubber on the right: years and months placed by their position, drag or click to
//!   go there, and while scrolling a label with the date on screen, in real time.

use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;

use leptos::prelude::*;
use rynas_api_types::photos::{Bucket, Month, Space, Timeline as TimelineData, View, flag};
use wasm_bindgen::JsCast;
use wasm_bindgen::closure::Closure;

use crate::api::{self, Fail};
use crate::i18n::{lang, month_label, t};
use crate::layout::{Geometry, estimate_day, justify, squares};
use crate::select::{Months, Selection, range};
use crate::viewer::{Entry, Viewer};

/// Height of a month's title line.
pub const MONTH_HEADER: f64 = 56.0;
/// Width kept free on the right for the scrubber.
const SCRUBBER: f64 = 56.0;

/// One thing placed in a month: a day's title or a photo.
#[derive(Debug, Clone, PartialEq)]
pub enum Item {
    Day { y: f64, t: i64 },
    Tile { idx: usize, id: i64, x: f64, y: f64, w: f64, h: f64 },
}

impl Item {
    fn top(&self) -> f64 {
        match self {
            Item::Day { y, .. } | Item::Tile { y, .. } => *y,
        }
    }
}

/// A loaded month laid out: its height and its items, top to bottom.
#[derive(Debug, Clone, PartialEq)]
pub struct MonthLayout {
    pub height: f64,
    pub items: Vec<Item>,
}

/// Lays out a loaded month: the title, then for each day its title and its justified rows.
pub fn layout_month(mo: &Month, g: &Geometry) -> MonthLayout {
    let mut items = Vec::with_capacity(mo.id.len() + 32);
    let mut y = MONTH_HEADER;
    let mut i = 0;
    while i < mo.id.len() {
        let day = mo.t[i].div_euclid(86_400);
        let mut j = i;
        while j < mo.id.len() && mo.t[j].div_euclid(86_400) == day {
            j += 1;
        }
        items.push(Item::Day { y, t: mo.t[i] });
        y += g.day_header;
        // square cells: every photo 1:1 (the picture shown whole inside)
        let ratios: Vec<f64> = if g.square { vec![1.0; j - i] } else { mo.r[i..j].iter().map(|r| f64::from(*r) / 1000.0).collect() };
        let rows = if g.square { squares(j - i, g) } else { justify(&ratios, g) };
        for (n, row) in rows.iter().enumerate() {
            let mut x = 0.0f64;
            for (k, r) in ratios.iter().enumerate().take(row.end).skip(row.start) {
                let (left, right) = (x.round(), (x + r * row.height).round());
                items.push(Item::Tile { idx: i + k, id: mo.id[i + k], x: left, y, w: (right - left).max(1.0), h: row.height.round() });
                x += r * row.height + g.gap;
            }
            y += row.height;
            if n + 1 < rows.len() {
                y += g.gap;
            }
        }
        i = j;
    }
    MonthLayout { height: y, items }
}

/// The year and month of a day count since 1970 (proleptic Gregorian).
fn year_month(days: i64) -> (i64, u32) {
    // Howard Hinnant's civil_from_days
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (yoe + era * 400 + i64::from(m <= 2), m as u32)
}

/// A folder's photos (newest first) as timeline months: the buckets (with their days' counts
/// and ratio sums, as the server gives them) and each month's columns.
pub fn split_months(all: &Month) -> (Vec<Bucket>, Vec<Month>) {
    let mut buckets: Vec<Bucket> = Vec::new();
    let mut months: Vec<Month> = Vec::new();
    for k in 0..all.id.len() {
        let day = all.t[k].div_euclid(86_400);
        let (y, m) = year_month(day);
        let key = format!("{y:04}-{m:02}");
        if buckets.last().is_none_or(|b| b.m != key) {
            buckets.push(Bucket { m: key, n: 0, v: String::new(), days: Vec::new() });
            months.push(Month::default());
        }
        let (b, mo) = (buckets.last_mut().expect("pushed"), months.last_mut().expect("pushed"));
        b.n += 1;
        let dom = (day - first_of_month(y, m)) as u32 + 1;
        match b.days.last_mut() {
            Some(last) if last[0] == dom => {
                last[1] += 1;
                last[2] += all.r[k];
            }
            _ => b.days.push([dom, 1, all.r[k]]),
        }
        mo.id.push(all.id[k]);
        mo.t.push(all.t[k]);
        mo.r.push(all.r[k]);
        mo.f.push(all.f[k]);
        mo.dur.push(all.dur[k]);
        mo.th.push(all.th[k].clone());
        mo.sk.push(all.sk[k]);
        mo.tv.push(all.tv[k].clone());
    }
    (buckets, months)
}

/// The day count of the first of a month.
fn first_of_month(y: i64, m: u32) -> i64 {
    // days_from_civil
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = i64::from(if m > 2 { m - 3 } else { m + 9 });
    let doy = (153 * mp + 2) / 5;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Estimated height of a month at the grid's measures.
pub fn estimate_month(b: &Bucket, g: &Geometry) -> f64 {
    MONTH_HEADER + b.days.iter().map(|d| estimate_day(d[1], d[2], g)).sum::<f64>()
}

/// Index of the entry of `offsets` (ascending starts) that contains `y`.
pub fn find(offsets: &[f64], y: f64) -> usize {
    offsets.partition_point(|o| *o <= y).saturating_sub(1)
}

fn view_param(v: View) -> &'static str {
    match v {
        View::Timeline => "timeline",
        View::Favorites => "favorites",
        View::Archive => "archive",
    }
}

fn space_param(s: Space) -> &'static str {
    match s {
        Space::All => "all",
        Space::Mine => "mine",
        Space::Shared => "shared",
    }
}

/// A timeline of a view, or (`filter`: `&album=…`, `&q=…`) of an album or a search; `home` is
/// where a photo opened from its own address goes back to, `empty` the text without photos.
#[component]
pub fn Timeline(
    space: RwSignal<Space>,
    square: RwSignal<bool>,
    view: View,
    sel: Selection,
    months: StoredValue<Option<Months>>,
    #[prop(optional, into)] filter: String,
    #[prop(optional)] home: Option<String>,
    #[prop(optional)] empty: Option<&'static str>,
    /// Told when the server refuses the filter (a search it cannot read).
    #[prop(optional)]
    on_bad: Option<Callback<()>>,
) -> impl IntoView {
    let f2 = filter.clone();
    let data = LocalResource::new(move || {
        let s = space.get();
        let f = f2.clone();
        async move { api::get::<TimelineData>(&format!("/timeline?space={}&view={}{f}", space_param(s), view_param(view))).await }
    });
    let empty = empty.unwrap_or(match view {
        View::Timeline => "empty",
        View::Favorites => "empty.favorites",
        View::Archive => "empty.archive",
    });
    let home_given = home;
    view! {
        {move || match data.get() {
            None => view! { <div class="ph-loading" aria-busy="true"></div> }.into_any(),
            Some(Err(Fail::Missing)) => view! { <p class="ph-note">{t("missing")}</p> }.into_any(),
            Some(Err(Fail::Status(400))) if on_bad.is_some() => {
                if let Some(cb) = on_bad {
                    cb.run(());
                }
                ().into_any()
            }
            Some(Err(_)) => view! {
                <p class="ph-note">{t("error")}" "<button type="button" class="ph-chip" on:click=move |_| data.refetch()>{t("retry")}</button></p>
            }.into_any(),
            Some(Ok(tl)) if tl.buckets.is_empty() => view! { <p class="ph-note">{t(empty)}</p> }.into_any(),
            Some(Ok(tl)) => {
                // where a photo opened from its own address goes back to
                let home = home_given.clone().unwrap_or_else(|| {
                    match view {
                        View::Timeline => "/photos",
                        View::Favorites => "/photos/favorites",
                        View::Archive => "/photos/archive",
                    }
                    .to_string()
                });
                view! { <Grid buckets=tl.buckets space=space.get_untracked() square=square view=view sel=sel registry=months home=home filter=filter.clone() /> }.into_any()
            }
        }}
    }
}

/// Runs `f` on the next frame, once however often it is asked before then.
fn throttled(pending: Rc<Cell<bool>>, f: impl FnOnce() + 'static) {
    if pending.replace(true) {
        return;
    }
    request_animation_frame(move || {
        pending.set(false);
        f();
    });
}

/// The grid of a timeline (months fetched as they come near) or of a folder (`preloaded`:
/// every month already there); `home` is the address to go back to when a photo opened from
/// its own address is closed.
#[component]
pub fn Grid(
    buckets: Vec<Bucket>,
    space: Space,
    square: RwSignal<bool>,
    view: View,
    sel: Selection,
    registry: StoredValue<Option<Months>>,
    #[prop(optional)] preloaded: Option<Vec<Month>>,
    #[prop(optional)] home: Option<String>,
    /// Added to the months' addresses (an album, a search).
    #[prop(optional, into)]
    filter: String,
) -> impl IntoView {
    let buckets = Arc::new(buckets);
    let n = buckets.len();
    let scroller = NodeRef::<leptos::html::Div>::new();
    let width = RwSignal::new(0.0f64);
    let vh = RwSignal::new(800.0f64);
    let top = RwSignal::new(0.0f64);
    // the last scroll: the date label shows while it is recent
    let scrolling = RwSignal::new(false);
    let generation = StoredValue::new(0u32);
    let filled = preloaded.is_some();
    let mut pre = preloaded.unwrap_or_default().into_iter();
    let months: Months = Arc::new((0..n).map(|_| RwSignal::new(pre.next().map(Arc::new))).collect());
    // the actions of the selection bar change these months in place
    registry.set_value(Some(months.clone()));
    // only its own: the grid that replaces it may have registered already
    let mine = months.clone();
    on_cleanup(move || {
        if registry.with_value(|r| r.as_ref().is_some_and(|m| Arc::ptr_eq(m, &mine))) {
            registry.set_value(None);
        }
    });
    let requested: Rc<Vec<Cell<bool>>> = Rc::new((0..n).map(|_| Cell::new(filled)).collect());
    let geometry = Memo::new(move |_| Geometry::for_width((width.get() - SCRUBBER).max(100.0), square.get()));
    let layouts: Vec<Memo<Option<Arc<MonthLayout>>>> = months
        .iter()
        .map(|m| {
            let m = *m;
            Memo::new(move |_| m.with(|mo| mo.as_ref().map(|mo| Arc::new(layout_month(mo, &geometry.get())))))
        })
        .collect();
    let layouts = Arc::new(layouts);
    let (b2, l2) = (buckets.clone(), layouts.clone());
    let heights = Memo::new(move |_| {
        let g = geometry.get();
        // a month whose last photo left takes no room, its title neither (`display` below)
        let of = |l: Arc<MonthLayout>| if l.items.is_empty() { 0.0 } else { l.height };
        (0..n).map(|i| l2[i].get().map(of).unwrap_or_else(|| estimate_month(&b2[i], &g)).round()).collect::<Vec<f64>>()
    });
    let offsets = Memo::new(move |_| {
        let mut acc = 0.0;
        heights.with(|h| {
            h.iter()
                .map(|x| {
                    let o = acc;
                    acc += x;
                    o
                })
                .collect::<Vec<f64>>()
        })
    });
    let total = Memo::new(move |_| heights.with(|h| h.iter().sum::<f64>()));

    // size of the scrolling area, now and on every resize
    Effect::new(move || {
        let Some(el) = scroller.get() else { return };
        width.set(f64::from(el.client_width()));
        vh.set(f64::from(el.client_height()));
        let cb = Closure::<dyn Fn(js_sys::Array)>::new(move |entries: js_sys::Array| {
            if let Some(e) = entries.get(0).dyn_ref::<web_sys::ResizeObserverEntry>() {
                let r = e.content_rect();
                width.set(r.width());
                vh.set(r.height());
            }
        });
        if let Ok(ro) = web_sys::ResizeObserver::new(cb.as_ref().unchecked_ref()) {
            ro.observe(&el);
            on_cleanup(move || ro.disconnect());
        }
        cb.forget();
    });

    // a month above the screen changed height: the scroll position follows it
    let previous: StoredValue<Vec<f64>> = StoredValue::new(Vec::new());
    Effect::new(move || {
        let now = offsets.get();
        let hs = heights.get_untracked();
        let before = previous.get_value();
        previous.set_value(now.clone());
        let Some(el) = scroller.get_untracked() else { return };
        if before.len() != now.len() || before == now {
            return;
        }
        let st = f64::from(el.scroll_top());
        let a = find(&before, st);
        let target = now[a] + (st - before[a]).min(hs[a]);
        if (target - st).abs() > 0.5 {
            el.set_scroll_top(target.round() as i32);
            top.set(target);
        }
    });

    // months within two screens are fetched (once)
    let (b3, req) = (buckets.clone(), requested.clone());
    let months2 = months.clone();
    Effect::new(move || {
        let (st, h) = (top.get(), vh.get());
        offsets.with(|offs| {
            heights.with(|hs| {
                for i in 0..n {
                    let (o, mh) = (offs[i], hs[i]);
                    if o + mh < st - 2.0 * h || o > st + 3.0 * h || req[i].replace(true) {
                        continue;
                    }
                    let path = format!("/timeline/{}?space={}&view={}{}&v={}", b3[i].m, space_param(space), view_param(view), filter, b3[i].v);
                    let (slot, req) = (months2[i], req.clone());
                    leptos::task::spawn_local(async move {
                        match api::get::<Month>(&path).await {
                            Ok(mo) => slot.set(Some(Arc::new(mo))),
                            // asked again when it comes near once more
                            Err(_) => req[i].set(false),
                        }
                    });
                }
            })
        });
    });

    // the months near the screen
    let visible = Memo::new(move |_| {
        let (st, h) = (top.get(), vh.get());
        offsets.with(|offs| heights.with(|hs| (0..n).filter(|&i| offs[i] + hs[i] >= st - h && offs[i] <= st + 2.0 * h).collect::<Vec<usize>>()))
    });

    let pending = Rc::new(Cell::new(false));
    let on_scroll = move |_| {
        let pending = pending.clone();
        throttled(pending, move || {
            if let Some(el) = scroller.get_untracked() {
                top.set(f64::from(el.scroll_top()));
            }
        });
        scrolling.set(true);
        generation.update_value(|g| *g = g.wrapping_add(1));
        let mine = generation.get_value();
        set_timeout(
            // the grid may be gone by then (another folder)
            move || {
                if generation.try_get_value() == Some(mine) {
                    scrolling.try_set(false);
                }
            },
            std::time::Duration::from_millis(1200),
        );
    };

    // the date at the top of the screen, for the scrubber's label
    let (b4, l4) = (buckets.clone(), layouts.clone());
    let date_now = Memo::new(move |_| {
        let st = top.get() + 8.0;
        let i = offsets.with(|o| find(o, st));
        let off = offsets.with(|o| o[i]);
        match l4[i].get() {
            Some(l) => {
                let y = (st - off).max(MONTH_HEADER);
                let day = l.items.iter().take_while(|it| it.top() <= y).filter_map(|it| if let Item::Day { t, .. } = it { Some(*t) } else { None }).last();
                day.map(|t| date_label(t, false)).unwrap_or_else(|| month_label(&b4[i].m))
            }
            None => month_label(&b4[i].m),
        }
    });

    // the viewer: the photo of a `/photos/asset/<id>` address, the loaded photos as its order
    let current = RwSignal::new(asset_of_path(&pathname()));
    let pushed = StoredValue::new(false);
    let listener = window_event_listener(leptos::ev::popstate, move |_| {
        pushed.set_value(false);
        current.set(asset_of_path(&pathname()));
    });
    // a window listener stays after its view unless removed
    on_cleanup(move || listener.remove());
    let m6 = months.clone();
    let order = Signal::derive(move || {
        let mut out = Vec::new();
        for m in m6.iter() {
            m.with(|mo| {
                if let Some(mo) = mo {
                    out.extend((0..mo.id.len()).map(|k| Entry {
                        id: mo.id[k],
                        v: mo.tv[k].clone(),
                        video: mo.f[k] & flag::VIDEO != 0,
                        favorite: mo.f[k] & flag::FAVORITE != 0,
                    }));
                }
            });
        }
        out
    });
    // a click on a tile: opens it, or selects while a selection is going on
    let pick = Callback::new(move |(id, favorite, shift): (i64, bool, bool)| {
        if shift && let Some(a) = sel.anchor.get_value() {
            // one pass over the loaded photos, whatever the range's size
            let items: Vec<(i64, bool)> = order.with_untracked(|o| {
                let ids: Vec<i64> = o.iter().map(|e| e.id).collect();
                let picked: std::collections::HashSet<i64> = range(&ids, a, id).into_iter().collect();
                o.iter().filter(|e| picked.contains(&e.id)).map(|e| (e.id, e.favorite)).collect()
            });
            sel.set_all(&items, true);
            sel.anchor.set_value(Some(id));
        } else {
            sel.toggle(id, favorite);
        }
    });
    let m7 = months.clone();
    let on_favorite = Callback::new(move |(id, on): (i64, bool)| {
        let set = std::collections::HashSet::from([id]);
        if view == View::Favorites && !on && current.get_untracked().is_some() {
            // still shown while the viewer is open (its neighbours stay): it leaves on close
            crate::select::change_months(&m7, |m| crate::select::with_favorite(m, &set, false));
        } else {
            crate::select::favorite_changed(&m7, view, &set, on);
        }
        sel.ids.update(|s| {
            if let Some(f) = s.get_mut(&id) {
                *f = on;
            }
        });
    });
    // a photo turned in the viewer: its new thumbnail and shape (its placeholder would show
    // the old way: dropped)
    let m9 = months.clone();
    let on_version = Callback::new(move |(id, v, r): (i64, String, Option<u32>)| {
        crate::select::change_months(&m9, |m| {
            let k = m.id.iter().position(|&x| x == id)?;
            let mut m = m.clone();
            m.tv[k] = v.clone();
            if let Some(r) = r {
                m.r[k] = r;
            }
            m.th[k] = String::new();
            Some(m)
        });
    });
    // in Favorites, what stopped being one while the viewer was open leaves once it closes
    let m8 = months.clone();
    Effect::new(move || {
        if view == View::Favorites && current.get().is_none() {
            crate::select::change_months(&m8, |m| {
                let gone: std::collections::HashSet<i64> = (0..m.id.len()).filter(|&k| m.f[k] & flag::FAVORITE == 0).map(|k| m.id[k]).collect();
                if gone.is_empty() { None } else { crate::select::without(m, &gone) }
            });
        }
    });
    let open = Callback::new(move |id: i64| {
        if let Some(h) = web_sys::window().and_then(|w| w.history().ok()) {
            let _ = h.push_state_with_url(&wasm_bindgen::JsValue::NULL, "", Some(&api::asset_href(id)));
        }
        pushed.set_value(true);
        current.set(Some(id));
    });
    let close = Callback::new(move |_: ()| {
        let h = web_sys::window().and_then(|w| w.history().ok());
        if pushed.get_value() {
            // back to the grid's own address, as the browser's Back button would
            if let Some(h) = h {
                let _ = h.back();
            }
        } else {
            if let Some(h) = h {
                let _ = h.replace_state_with_url(&wasm_bindgen::JsValue::NULL, "", Some(home.as_deref().unwrap_or("/photos")));
            }
            current.set(None);
        }
    });

    let (b5, l5, m5) = (buckets.clone(), layouts.clone(), months.clone());
    view! {
        <div class="ph-tl" class:ph-square=move || square.get() class:selecting=move || sel.active()>
        <div class="ph-scroll" node_ref=scroller on:scroll=on_scroll>
            <div class="ph-canvas" style:height=move || format!("{}px", total.get())>
                <For
                    each=move || visible.get()
                    key=|i| *i
                    children=move |i| {
                        let (b, layout, month) = (b5[i].clone(), l5[i], m5[i]);
                        let label = month_label(&b.m);
                        // what is loaded (it changes when photos leave), the timeline's count before
                        let count = move || month.with(|m| m.as_ref().map(|m| m.id.len() as u32).unwrap_or(b.n));
                        // the items within a screen of the screen
                        let items = Memo::new(move |_| {
                            let (st, h) = (top.get(), vh.get());
                            let off = offsets.with(|o| o[i]);
                            let (lo, hi) = (st - off - h, st - off + 2.0 * h);
                            layout
                                .get()
                                .map(|l| {
                                    let start = l.items.partition_point(|it| it.top() < lo - 400.0);
                                    l.items[start..].iter().take_while(|it| it.top() <= hi).cloned().collect::<Vec<Item>>()
                                })
                                .unwrap_or_default()
                        });
                        view! {
                            <section
                                class="ph-month"
                                style:top=move || format!("{}px", offsets.with(|o| o[i]))
                                style:height=move || format!("{}px", heights.with(|h| h[i]))
                                style:display=move || if heights.with(|h| h[i] == 0.0) { "none" } else { "" }
                            >
                                <h2 class="ph-month-title">{label}<span class="ph-count">{move || crate::i18n::items(count() as usize)}</span></h2>
                                <For each=move || items.get() key=item_key children=move |it| item_view(it, month, open, pick, sel) />
                            </section>
                        }
                    }
                />
            </div>
        </div>
        // outside the scrolling area: it stays put while the photos move
        <Scrubber buckets=buckets offsets=offsets total=total top=top vh=vh scroller=scroller scrolling=scrolling current=date_now />
        <Viewer current=current order=order on_close=close on_favorite=on_favorite on_version=on_version />
        </div>
    }
}

/// A key that changes when an item moves (the grid's width changed).
fn item_key(it: &Item) -> (i64, i64, i64) {
    match it {
        Item::Day { y, t } => (-1, *t, *y as i64),
        // the photo's own id: a photo that leaves a month must not lend its place to another
        Item::Tile { id, x, y, w, .. } => (*id, ((*x as i64) << 20) | *w as i64, *y as i64),
    }
}

/// The photo of a `/photos/asset/<id>` address.
pub fn asset_of_path(path: &str) -> Option<i64> {
    path.strip_prefix(api::asset_prefix().as_str())?.split('/').next()?.parse().ok()
}

fn pathname() -> String {
    web_sys::window().and_then(|w| w.location().pathname().ok()).unwrap_or_default()
}

fn item_view(it: Item, month: RwSignal<Option<Arc<Month>>>, open: Callback<i64>, pick: Callback<(i64, bool, bool)>, sel: Selection) -> AnyView {
    match it {
        Item::Day { y, t: when } => {
            // the day's photos as (id, favorite), from the month as it is now
            let day = when.div_euclid(86_400);
            let of_day = move || {
                month.with_untracked(|m| {
                    m.as_ref()
                        .map(|m| (0..m.id.len()).filter(|&k| m.t[k].div_euclid(86_400) == day).map(|k| (m.id[k], m.f[k] & flag::FAVORITE != 0)).collect::<Vec<_>>())
                        .unwrap_or_default()
                })
            };
            let all = move || {
                month.track();
                let items = of_day();
                !items.is_empty() && sel.ids.with(|s| items.iter().all(|(id, _)| s.contains_key(id)))
            };
            view! {
                <h3 class="ph-day-title" class:selected=all style:top=format!("{y}px")>
                    <span
                        class="ph-check ph-day-check"
                        role="checkbox"
                        tabindex="0"
                        aria-checked=move || all().to_string()
                        title=move || t("act.select_day")
                        aria-label=move || t("act.select_day")
                        on:click=move |_| {
                            let on = !all();
                            sel.set_all(&of_day(), on);
                        }
                        on:keydown=move |ev: leptos::ev::KeyboardEvent| {
                            if matches!(ev.key().as_str(), " " | "Enter") {
                                ev.prevent_default();
                                let on = !all();
                                sel.set_all(&of_day(), on);
                            }
                        }
                    ></span>
                    {date_label(when, true)}
                </h3>
            }
            .into_any()
        }
        Item::Tile { idx, id, x, y, w, h } => {
            let Some(mo) = month.get_untracked() else { return ().into_any() };
            if mo.id.get(idx) != Some(&id) {
                return ().into_any();
            }
            // the thumbnail's version follows the month (a photo turned in the viewer changes it
            // in place: same place, same key)
            let tv = Memo::new(move |_| month.with(|m| m.as_ref().and_then(|m| m.id.iter().position(|x| *x == id).map(|k| m.tv[k].clone())).unwrap_or_default()));
            let video = mo.f[idx] & flag::VIDEO != 0;
            let live = mo.f[idx] & flag::LIVE != 0;
            let (dur, stack) = (mo.dur[idx], mo.sk[idx]);
            // the mark follows the month (changed in place by the actions)
            let favorite = move || month.with(|m| m.as_ref().and_then(|m| m.id.iter().position(|x| *x == id).map(|k| m.f[k] & flag::FAVORITE != 0)).unwrap_or(false));
            // the blurred colours at once, the thumbnail over them when it comes
            let blur = crate::placeholder::url(id, &mo.th[idx]).map(|u| format!("url({u})"));
            // a video plays a few silent seconds while the mouse rests on it, a live photo its clip
            // (not the clip of a photo turned in Photos: the clip is not turned; the viewer turns it)
            let turned = mo.tv[idx].contains('t');
            let clip = if video { Some(api::hover(id, &mo.tv[idx])) } else if live && !turned { Some(api::motion(id)) } else { None };
            let has_clip = clip.is_some();
            let hovering = RwSignal::new(false);
            let timer: StoredValue<Option<leptos::leptos_dom::helpers::TimeoutHandle>> = StoredValue::new(None);
            let stop_hover = move || {
                if let Some(h) = timer.get_value() {
                    h.clear();
                }
                timer.set_value(None);
                hovering.set(false);
            };
            view! {
                <a
                    class="ph-tile"
                    class:selected=move || sel.has(id)
                    aria-label=date_label(mo.t[idx], false)
                    aria-pressed=move || sel.active().then(|| sel.has(id).to_string())
                    style:background-image=blur
                    href=api::asset_href(id)
                    on:pointerenter=move |ev: leptos::ev::PointerEvent| {
                        // a mouse only: a finger's touch opens the photo
                        if has_clip && ev.pointer_type() == "mouse" {
                            let h = set_timeout_with_handle(move || { let _ = hovering.try_set(true); }, std::time::Duration::from_millis(450));
                            timer.set_value(h.ok());
                        }
                    }
                    on:pointerleave=move |_| stop_hover()
                    on:pointerdown=move |_| stop_hover()
                    on:click=move |ev: leptos::ev::MouseEvent| {
                        if ev.ctrl_key() || ev.meta_key() {
                            return;
                        }
                        ev.prevent_default();
                        // the check selects; so does any click while selecting (one handler
                        // for both: the events are delegated, a stopped click of the check
                        // still reached the tile and undid it)
                        let on_check = ev
                            .target()
                            .and_then(|t| t.dyn_into::<web_sys::Element>().ok())
                            .is_some_and(|e| e.class_list().contains("ph-check"));
                        if on_check || sel.active() {
                            pick.run((id, favorite(), ev.shift_key()));
                        } else if !ev.shift_key() {
                            open.run(id);
                        }
                    }
                    // the right click's menu (`select::Menu`); with Shift the browser's own. The
                    // menu key and Shift+F10 come here too, at the tile instead of a pointer
                    on:contextmenu=move |ev: leptos::ev::MouseEvent| {
                        if ev.shift_key() {
                            return;
                        }
                        ev.prevent_default();
                        let (mut x, mut y) = (f64::from(ev.client_x()), f64::from(ev.client_y()));
                        if x == 0.0 && y == 0.0
                            && let Some(e) = ev.target().and_then(|t| t.dyn_into::<web_sys::Element>().ok()).and_then(|e| e.closest("a.ph-tile").ok().flatten())
                        {
                            let r = e.get_bounding_client_rect();
                            (x, y) = (r.left() + r.width() / 2.0, r.top() + r.height() / 2.0);
                        }
                        sel.open_menu(crate::select::Menu { x, y, id, open }, favorite());
                    }
                    // Space selects from the keyboard, as the check does with the pointer
                    on:keydown=move |ev: leptos::ev::KeyboardEvent| {
                        if ev.key() == " " && !(ev.ctrl_key() || ev.meta_key() || ev.alt_key()) {
                            ev.prevent_default();
                            pick.run((id, favorite(), ev.shift_key()));
                        }
                    }
                    style:transform=format!("translate({x}px,{y}px)") style:width=format!("{w}px") style:height=format!("{h}px")>
                    {move || {
                        let v = tv.get();
                        (!v.is_empty()).then(|| view! { <img src=api::thumb(id, &v) alt="" decoding="async" draggable="false" /> })
                    }}
                    {clip.map(|url| view! { <Show when=move || hovering.get()><HoverClip url=url.clone() /></Show> })}
                    // the duration once known, a play mark until then
                    {video.then(|| view! { <span class="ph-badge">{if dur > 0 { duration(dur) } else { "▶".to_string() }}</span> })}
                    {live.then(|| view! { <span class="ph-badge">"LIVE"</span> })}
                    {(stack > 1).then(|| view! { <span class="ph-badge ph-stack">{stack}</span> })}
                    <Show when=favorite><span class="ph-fav" aria-hidden="true">"★"</span></Show>
                    // the tile itself says whether it is selected (aria-pressed)
                    <span class="ph-check" aria-hidden="true" title=move || t("act.select")></span>
                </a>
            }
            .into_any()
        }
    }
}

/// The clip played over a tile while the mouse rests on it: muted, looping, shown once it plays
/// (until then the thumbnail stays). The NAS answers "busy" while it makes another video's
/// preview: asked again a few times.
#[component]
fn HoverClip(url: String) -> impl IntoView {
    let attempt = RwSignal::new(0u32);
    let shown = RwSignal::new(false);
    let sep = if url.contains('?') { '&' } else { '?' };
    view! {
        <video
            class="ph-hover"
            class:shown=move || shown.get()
            src=move || if attempt.get() == 0 { url.clone() } else { format!("{url}{sep}n={}", attempt.get()) }
            muted=true
            prop:muted=true
            autoplay=true
            loop=true
            playsinline=true
            disablepictureinpicture=true
            aria-hidden="true"
            on:playing=move |_| shown.set(true)
            on:error=move |_| {
                if attempt.get_untracked() < 4 {
                    set_timeout(move || { let _ = attempt.try_update(|a| *a += 1); }, std::time::Duration::from_millis(1500));
                }
            }
        ></video>
    }
}

#[component]
fn Scrubber(
    buckets: Arc<Vec<Bucket>>,
    offsets: Memo<Vec<f64>>,
    total: Memo<f64>,
    top: RwSignal<f64>,
    vh: RwSignal<f64>,
    scroller: NodeRef<leptos::html::Div>,
    scrolling: RwSignal<bool>,
    current: Memo<String>,
) -> impl IntoView {
    let dragging = RwSignal::new(false);
    let hover: RwSignal<Option<f64>> = RwSignal::new(None);
    let rail = NodeRef::<leptos::html::Div>::new();
    // the rail spans the visible height; a position on it is a position in the library
    let to_scroll = move |y: f64| {
        let (h, tot) = (vh.get_untracked().max(1.0), total.get_untracked());
        ((y / h).clamp(0.0, 1.0) * (tot - h).max(0.0)).round()
    };
    let go = move |client_y: i32| {
        let (Some(r), Some(el)) = (rail.get_untracked(), scroller.get_untracked()) else { return };
        let y = f64::from(client_y) - r.get_bounding_client_rect().top();
        el.set_scroll_top(to_scroll(y) as i32);
    };
    let b2 = buckets.clone();
    // years (at least 16 px apart) and month dots (8 px), placed by where the months start
    let marks = Memo::new(move |_| {
        let (h, tot) = (vh.get(), total.get().max(1.0));
        let mut out: Vec<(f64, Option<String>)> = Vec::new();
        let (mut last_year, mut last_label, mut last_dot) = (String::new(), f64::NEG_INFINITY, f64::NEG_INFINITY);
        offsets.with(|o| {
            for (i, b) in b2.iter().enumerate() {
                let y = o[i] / tot * h;
                let year = b.m.get(..4).unwrap_or("").to_string();
                if year != last_year && y - last_label >= 16.0 {
                    out.push((y, Some(year.clone())));
                    last_label = y;
                    last_dot = y;
                } else if y - last_dot >= 8.0 {
                    out.push((y, None));
                    last_dot = y;
                }
                last_year = year;
            }
        });
        out
    });
    let b3 = buckets.clone();
    let hover_label = move || {
        hover.get().map(|y| {
            let pos = to_scroll(y) + 8.0;
            let i = offsets.with(|o| find(o, pos));
            month_label(&b3[i].m)
        })
    };
    let thumb_y = move || {
        let (h, tot) = (vh.get(), total.get());
        // the thumb is 22 px tall, centered on this point: it stays whole at both ends
        11.0 + (top.get() / (tot - h).max(1.0)).clamp(0.0, 1.0) * (h - 22.0).max(0.0)
    };
    view! {
        <div
            class="ph-scrub"
            class:active=move || scrolling.get() || dragging.get() || hover.get().is_some()
            node_ref=rail
            on:pointerdown=move |ev: leptos::ev::PointerEvent| {
                dragging.set(true);
                if let Some(r) = rail.get_untracked() {
                    let _ = r.set_pointer_capture(ev.pointer_id());
                }
                go(ev.client_y());
            }
            on:pointermove=move |ev: leptos::ev::PointerEvent| {
                if let Some(r) = rail.get_untracked() {
                    hover.set(Some(f64::from(ev.client_y()) - r.get_bounding_client_rect().top()));
                }
                if dragging.get_untracked() {
                    go(ev.client_y());
                }
            }
            on:pointerup=move |_| dragging.set(false)
            on:pointercancel=move |_| dragging.set(false)
            on:pointerleave=move |_| {
                if !dragging.get_untracked() {
                    hover.set(None)
                }
            }
        >
            {move || {
                marks
                    .get()
                    .into_iter()
                    .map(|(y, label)| match label {
                        Some(year) => view! { <span class="ph-scrub-year" style:top=format!("{y}px")>{year}</span> }.into_any(),
                        None => view! { <span class="ph-scrub-dot" style:top=format!("{y}px")></span> }.into_any(),
                    })
                    .collect_view()
            }}
            <span class="ph-scrub-thumb" style:top=move || format!("{}px", thumb_y())></span>
            // while scrolling or dragging: the date on screen, next to the thumb, in real time
            <span class="ph-scrub-label" class:shown=move || dragging.get() || (scrolling.get() && hover.get().is_none()) style:top=move || format!("{}px", thumb_y())>
                {move || current.get()}
            </span>
            // hovering: the month under the pointer
            <span class="ph-scrub-label ph-scrub-hover" class:shown=move || hover.get().is_some() && !dragging.get() style:top=move || format!("{}px", hover.get().unwrap_or(0.0))>
                {hover_label}
            </span>
        </div>
    }
}

/// `m:ss` (or `h:mm:ss`) of a video.
pub fn duration(ms: u32) -> String {
    let s = ms / 1000;
    if s >= 3600 { format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60) } else { format!("{}:{:02}", s / 60, s % 60) }
}

/// A day in the page's language: "Sunday, July 7" (`weekday`) or "July 7, 2024" (`t`: local
/// seconds read as UTC).
fn date_label(t: i64, weekday: bool) -> String {
    let d = js_sys::Date::new(&wasm_bindgen::JsValue::from_f64((t * 1000) as f64));
    let opts = js_sys::Object::new();
    let set = |k: &str, v: &str| {
        let _ = js_sys::Reflect::set(&opts, &k.into(), &v.into());
    };
    set("day", "numeric");
    set("month", "long");
    set("timeZone", "UTC");
    if weekday {
        set("weekday", "long")
    } else {
        set("year", "numeric")
    }
    d.to_locale_date_string(&lang(), &opts).as_string().unwrap_or_default()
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
        let g = Geometry { width: 1000.0, row: 200.0, gap: 0.0, day_header: 40.0, square: false };
        let b = Bucket { m: "2024-07".into(), n: 3, v: String::new(), days: vec![[7, 2, 3000], [1, 1, 1500]] };
        assert_eq!(estimate_month(&b, &g), MONTH_HEADER + 240.0 + 240.0);
    }

    #[test]
    fn months_lay_out_days_and_rows() {
        let g = Geometry { width: 1000.0, row: 200.0, gap: 0.0, day_header: 40.0, square: false };
        // two days: four 3:2 photos (one full row of 4) and one
        let d = |day: i64| day * 86_400 + 3600;
        let mo = Month {
            id: vec![1, 2, 3, 4, 5],
            t: vec![d(10), d(10), d(10), d(10), d(9)],
            r: vec![1500; 5],
            f: vec![0; 5],
            dur: vec![0; 5],
            th: vec![String::new(); 5],
            sk: vec![1; 5],
            tv: vec![String::new(); 5],
        };
        let l = layout_month(&mo, &g);
        let rh = (1000.0f64 / 6.0).round();
        assert_eq!(l.items[0], Item::Day { y: MONTH_HEADER, t: d(10) });
        assert_eq!(l.items[1], Item::Tile { idx: 0, id: 1, x: 0.0, y: MONTH_HEADER + 40.0, w: 250.0, h: rh });
        // the last tile of the full row ends at the width
        if let Item::Tile { x, w, .. } = l.items[4] {
            assert_eq!(x + w, 1000.0);
        }
        assert_eq!(l.items[5], Item::Day { y: MONTH_HEADER + 40.0 + 1000.0 / 6.0, t: d(9) });
        assert!((l.height - (MONTH_HEADER + 40.0 + 1000.0 / 6.0 + 40.0 + 200.0)).abs() < 1e-9);
    }

    #[test]
    fn calendar_both_ways() {
        // 2024-07-10 is day 19914; 1970-01-01 is 0; 2000-02-29 is 11016
        assert_eq!(year_month(19_914), (2024, 7));
        assert_eq!(first_of_month(2024, 7), 19_905);
        assert_eq!(year_month(0), (1970, 1));
        assert_eq!(year_month(11_016), (2000, 2));
        assert_eq!(first_of_month(2000, 3), 11_017);
        assert_eq!(year_month(-1), (1969, 12));
    }

    #[test]
    fn a_folder_splits_into_months() {
        let d = |day: i64| day * 86_400 + 3600;
        let all = Month {
            id: vec![1, 2, 3, 4],
            t: vec![d(19_914), d(19_914), d(19_904), d(19_903)],
            r: vec![1000, 1500, 750, 1000],
            f: vec![0; 4],
            dur: vec![0; 4],
            th: vec![String::new(); 4],
            sk: vec![1; 4],
            tv: vec![String::new(); 4],
        };
        let (b, m) = split_months(&all);
        assert_eq!(b.iter().map(|b| (b.m.as_str(), b.n, b.days.clone())).collect::<Vec<_>>(), vec![
            ("2024-07", 2, vec![[10, 2, 2500]]),
            ("2024-06", 2, vec![[30, 1, 750], [29, 1, 1000]]),
        ]);
        assert_eq!((m[0].id.clone(), m[1].id.clone()), (vec![1, 2], vec![3, 4]));
    }

    #[test]
    fn finding_offsets() {
        let o = [0.0, 100.0, 250.0];
        assert_eq!(find(&o, 0.0), 0);
        assert_eq!(find(&o, 99.0), 0);
        assert_eq!(find(&o, 100.0), 1);
        assert_eq!(find(&o, 1e9), 2);
        assert_eq!(find(&o, -5.0), 0);
    }
}
