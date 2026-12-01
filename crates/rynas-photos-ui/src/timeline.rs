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

#[component]
pub fn Timeline(space: RwSignal<Space>, square: RwSignal<bool>, view: View, sel: Selection, months: StoredValue<Option<Months>>) -> impl IntoView {
    let data = LocalResource::new(move || {
        let s = space.get();
        async move { api::get::<TimelineData>(&format!("/timeline?space={}&view={}", space_param(s), view_param(view))).await }
    });
    let empty = match view {
        View::Timeline => "empty",
        View::Favorites => "empty.favorites",
        View::Archive => "empty.archive",
    };
    view! {
        {move || match data.get() {
            None => view! { <div class="ph-loading" aria-busy="true"></div> }.into_any(),
            Some(Err(Fail::Missing)) => view! { <p class="ph-note">{t("missing")}</p> }.into_any(),
            Some(Err(_)) => view! {
                <p class="ph-note">{t("error")}" "<button type="button" class="ph-chip" on:click=move |_| data.refetch()>{t("retry")}</button></p>
            }.into_any(),
            Some(Ok(tl)) if tl.buckets.is_empty() => view! { <p class="ph-note">{t(empty)}</p> }.into_any(),
            Some(Ok(tl)) => view! { <Grid buckets=tl.buckets space=space.get_untracked() square=square view=view sel=sel registry=months /> }.into_any(),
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

#[component]
fn Grid(buckets: Vec<Bucket>, space: Space, square: RwSignal<bool>, view: View, sel: Selection, registry: StoredValue<Option<Months>>) -> impl IntoView {
    let buckets = Arc::new(buckets);
    let n = buckets.len();
    let scroller = NodeRef::<leptos::html::Div>::new();
    let width = RwSignal::new(0.0f64);
    let vh = RwSignal::new(800.0f64);
    let top = RwSignal::new(0.0f64);
    // the last scroll: the date label shows while it is recent
    let scrolling = RwSignal::new(false);
    let generation = StoredValue::new(0u32);
    let months: Months = Arc::new((0..n).map(|_| RwSignal::new(None)).collect());
    // the actions of the selection bar change these months in place
    registry.set_value(Some(months.clone()));
    // only its own: the grid that replaces it may have registered already
    let mine = months.clone();
    on_cleanup(move || {
        if registry.with_value(|r| r.as_ref().is_some_and(|m| Arc::ptr_eq(m, &mine))) {
            registry.set_value(None);
        }
    });
    let requested: Rc<Vec<Cell<bool>>> = Rc::new((0..n).map(|_| Cell::new(false)).collect());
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
        (0..n).map(|i| l2[i].get().map(|l| l.height).unwrap_or_else(|| estimate_month(&b2[i], &g)).round()).collect::<Vec<f64>>()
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
                    let path = format!("/timeline/{}?space={}&view={}&v={}", b3[i].m, space_param(space), view_param(view), b3[i].v);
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
            move || {
                if generation.get_value() == mine {
                    scrolling.set(false)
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
    let _ = window_event_listener(leptos::ev::popstate, move |_| {
        pushed.set_value(false);
        current.set(asset_of_path(&pathname()));
    });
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
            let items: Vec<(i64, bool)> = order.with_untracked(|o| {
                let ids: Vec<i64> = o.iter().map(|e| e.id).collect();
                range(&ids, a, id).into_iter().filter_map(|x| o.iter().find(|e| e.id == x).map(|e| (e.id, e.favorite))).collect()
            });
            sel.set_all(&items, true);
            sel.anchor.set_value(Some(id));
        } else {
            sel.toggle(id, favorite);
        }
    });
    let m7 = months.clone();
    let on_favorite = Callback::new(move |(id, on): (i64, bool)| {
        crate::select::favorite_changed(&m7, view, &std::collections::HashSet::from([id]), on);
        sel.ids.update(|s| {
            if let Some(f) = s.get_mut(&id) {
                *f = on;
            }
        });
    });
    let open = Callback::new(move |id: i64| {
        if let Some(h) = web_sys::window().and_then(|w| w.history().ok()) {
            let _ = h.push_state_with_url(&wasm_bindgen::JsValue::NULL, "", Some(&format!("/photos/asset/{id}")));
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
                let _ = h.replace_state_with_url(&wasm_bindgen::JsValue::NULL, "", Some("/photos"));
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
                            >
                                <h2 class="ph-month-title">{label}<span class="ph-count">{count}" "{t("items")}</span></h2>
                                <For each=move || items.get() key=item_key children=move |it| item_view(it, month, open, pick, sel) />
                            </section>
                        }
                    }
                />
            </div>
        </div>
        // outside the scrolling area: it stays put while the photos move
        <Scrubber buckets=buckets offsets=offsets total=total top=top vh=vh scroller=scroller scrolling=scrolling current=date_now />
        <Viewer current=current order=order on_close=close on_favorite=on_favorite />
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
    path.strip_prefix("/photos/asset/")?.split('/').next()?.parse().ok()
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
            let src = (!mo.tv[idx].is_empty()).then(|| api::thumb(id, &mo.tv[idx]));
            let video = mo.f[idx] & flag::VIDEO != 0;
            let (dur, stack) = (mo.dur[idx], mo.sk[idx]);
            // the mark follows the month (changed in place by the actions)
            let favorite = move || month.with(|m| m.as_ref().and_then(|m| m.id.iter().position(|x| *x == id).map(|k| m.f[k] & flag::FAVORITE != 0)).unwrap_or(false));
            // the blurred colours at once, the thumbnail over them when it comes
            let blur = crate::placeholder::url(id, &mo.th[idx]).map(|u| format!("url({u})"));
            view! {
                <a
                    class="ph-tile"
                    class:selected=move || sel.has(id)
                    class:selecting=move || sel.active()
                    style:background-image=blur
                    href=format!("/photos/asset/{id}")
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
                    style:transform=format!("translate({x}px,{y}px)") style:width=format!("{w}px") style:height=format!("{h}px")>
                    {src.map(|s| view! { <img src=s alt="" decoding="async" draggable="false" /> })}
                    // the duration once known, a play mark until then
                    {video.then(|| view! { <span class="ph-badge">{if dur > 0 { duration(dur) } else { "▶".to_string() }}</span> })}
                    {(stack > 1).then(|| view! { <span class="ph-badge ph-stack">{stack}</span> })}
                    <Show when=favorite><span class="ph-fav" aria-hidden="true">"★"</span></Show>
                    <span
                        class="ph-check"
                        role="checkbox"
                        aria-checked=move || sel.has(id).to_string()
                        aria-label=move || t("act.select")
                    ></span>
                </a>
            }
            .into_any()
        }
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
    fn finding_offsets() {
        let o = [0.0, 100.0, 250.0];
        assert_eq!(find(&o, 0.0), 0);
        assert_eq!(find(&o, 99.0), 0);
        assert_eq!(find(&o, 100.0), 1);
        assert_eq!(find(&o, 1e9), 2);
        assert_eq!(find(&o, -5.0), 0);
    }
}
