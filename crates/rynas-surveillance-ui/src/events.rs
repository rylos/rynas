//! The event list of the Timeline screen (V4, work package U; replaces V2's Events page): the
//! clips of the shown range with the filters (`GET events`, newest first, grouped by hour,
//! more pages by `next_cursor` while scrolling), each card with its key frame thumbnail
//! (`thumb.jpg?w=320`, lazy), the kind's colour, time, length, camera, a padlock, the hand
//! and user of a manual recording, bold with a dot while not reviewed. A card plays its clip;
//! the playing card is highlighted and followed; "Mark reviewed" one or all shown. The rail's
//! Events entry opens the same screen (`/surveillance/events`) with the list in front.

use std::collections::HashSet;

use leptos::html::Ul;
use leptos::prelude::*;
use rynas_api_types::surveillance::{Clip, ClipCause, ClipList, EventKind};
use wasm_bindgen::JsCast;

use crate::api;
use crate::cameras::{err_note, kind_key, loading};
use crate::i18n::{t, tf, unit};
use crate::lanes::{clip_kind, kind_class};
use crate::timeline::{Filter, Range, Tl};
use crate::zone::{self, HOUR_MS};

/// Where the rail's Events entry goes.
pub const EVENTS: &str = "/surveillance/events";
/// Clips per request.
pub const PAGE: u32 = 50;

/// The screen at camera `camera` (the list in front on narrow screens).
pub fn events_href(camera: Option<u64>) -> String {
    match camera {
        Some(c) => format!("{EVENTS}?cam={c}"),
        None => EVENTS.to_string(),
    }
}

/// The list request (below the plugin's base).
pub fn list_path(from: u64, to: u64, f: &Filter, cursor: Option<&str>) -> String {
    let mut q = vec![format!("from={from}"), format!("to={to}"), format!("limit={PAGE}")];
    let fq = f.query();
    if !fq.is_empty() {
        q.push(fq);
    }
    if let Some(c) = cursor {
        q.push(format!("cursor={}", String::from(js_sys::encode_uri_component(c))));
    }
    format!("/events?{}", q.join("&"))
}

/// A size in the unit that reads best ("850 kB", "12.4 MB", "3.1 GB").
pub fn size_text(bytes: u64) -> String {
    let b = bytes as f64;
    if b >= 1e12 {
        unit(b / 1e12, "terabyte")
    } else if b >= 1e9 {
        unit(b / 1e9, "gigabyte")
    } else if b >= 1e6 {
        unit(b / 1e6, "megabyte")
    } else {
        unit((b / 1e3).max(if bytes > 0 { 0.1 } else { 0.0 }), "kilobyte")
    }
}

/// What started a clip, as shown.
pub fn cause_text(c: &Clip) -> String {
    match c.cause {
        ClipCause::Event => {
            let kinds = if c.kinds.is_empty() { vec![c.kind] } else { c.kinds.clone() };
            let mut seen = Vec::new();
            for k in kinds.into_iter().filter(|k| *k != EventKind::Manual) {
                if !seen.contains(&k) {
                    seen.push(k);
                }
            }
            if seen.is_empty() {
                seen.push(EventKind::Other);
            }
            seen.sort_by_key(|k| std::cmp::Reverse(k.strength()));
            seen.iter().map(|k| t(kind_key(*k))).collect::<Vec<_>>().join(", ")
        }
        ClipCause::Manual => match c.by_user.as_deref() {
            Some(u) if !u.is_empty() => tf("ev.manual_by", &[("user", u)]),
            _ => t("kind.manual").to_string(),
        },
        ClipCause::Continuous => t("ev.continuous").to_string(),
        ClipCause::Unknown => t("ev.unknown").to_string(),
    }
}

/// Appends a page, skipping clips already shown.
pub fn append(shown: &mut Vec<Clip>, page: Vec<Clip>) {
    let ids: HashSet<u64> = shown.iter().map(|c| c.id).collect();
    shown.extend(page.into_iter().filter(|c| !ids.contains(&c.id)));
}

/// The first page asked again under a list already scrolled further: the older clips shown
/// stay below it. `None`: the page covers the whole list, or does not reach it.
pub fn refreshed(shown: &[Clip], page: &[Clip]) -> Option<Vec<Clip>> {
    let last = page.last()?.id;
    let rest = shown.get(shown.iter().position(|c| c.id == last)? + 1..).filter(|r| !r.is_empty())?;
    let mut v = page.to_vec();
    append(&mut v, rest.to_vec());
    Some(v)
}

#[component]
pub fn EventList(tl: Tl, new_count: Memo<usize>) -> impl IntoView {
    let items: RwSignal<Option<Result<Vec<Clip>, api::Err>>> = RwSignal::new(None);
    let cursor: RwSignal<Option<String>> = RwSignal::new(None);
    let busy = RwSignal::new(false);
    let more_err: RwSignal<Option<api::Err>> = RwSignal::new(None);
    let gen_ = StoredValue::new(0u32);
    // what the shown list was asked for: a new clip of the same keeps the pages loaded since
    let asked: StoredValue<Option<(u32, Range)>> = StoredValue::new(None);
    let list = NodeRef::<Ul>::new();

    let load = move || {
        let Some(d) = tl.loaded_untracked() else { return };
        let g = gen_.get_value() + 1;
        gen_.set_value(g);
        let path = list_path(d.from_ms, d.to_ms, &tl.filter.get_untracked(), None);
        let what = (tl.list_gen.get_untracked(), tl.range.get_untracked());
        let same = asked.with_value(|a| a.as_ref() == Some(&what));
        leptos::task::spawn_local(async move {
            let r = api::sv_get::<ClipList>(&path).await;
            if gen_.try_get_value() != Some(g) {
                return;
            }
            more_err.try_set(None);
            match r {
                Ok(l) => {
                    asked.set_value(Some(what));
                    let kept = if same { items.with_untracked(|v| v.as_ref().and_then(|v| v.as_ref().ok()).and_then(|v| refreshed(v, &l.clips))) } else { None };
                    if let Some(v) = kept {
                        // the cursor still names the end of the list
                        items.set(Some(Ok(v)));
                    } else {
                        cursor.set(l.next_cursor);
                        items.set(Some(Ok(l.clips)));
                    }
                }
                Err(e) => {
                    items.try_set(Some(Err(e)));
                }
            }
        });
    };
    let more = move || {
        let Some(c) = cursor.get_untracked() else { return };
        let Some(d) = tl.loaded_untracked() else { return };
        if busy.get_untracked() {
            return;
        }
        busy.set(true);
        let g = gen_.get_value();
        let path = list_path(d.from_ms, d.to_ms, &tl.filter.get_untracked(), Some(&c));
        leptos::task::spawn_local(async move {
            let r = api::sv_get::<ClipList>(&path).await;
            if gen_.try_get_value() == Some(g) {
                match r {
                    Ok(l) => {
                        items.try_update(|v| {
                            if let Some(Ok(v)) = v {
                                append(v, l.clips);
                            }
                        });
                        cursor.try_set(l.next_cursor);
                    }
                    Err(e) => {
                        more_err.try_set(Some(e));
                    }
                }
            }
            busy.try_set(false);
        });
    };
    // asked again when the range, the filter or the day's clips change
    let key = Memo::new(move |_| {
        let d = tl.loaded();
        (tl.list_gen.get(), tl.range.get(), d.map(|d| (d.clips.len(), d.clips.first().map(|c| (c.id, c.end_ms)))))
    });
    Effect::new(move |_| {
        key.track();
        load();
    });
    // the playing card: highlighted, followed inside the list
    let playing = Memo::new(move |_| tl.playing_clip().map(|c| c.id));
    Effect::new(move |_| {
        let Some(id) = playing.get() else { return };
        let Some(ul) = list.get_untracked() else { return };
        let Some(el) = ul.query_selector(&format!("#sv-ev-{id}")).ok().flatten().and_then(|e| e.dyn_into::<web_sys::HtmlElement>().ok()) else { return };
        let (top, h, st, ch) = (el.offset_top(), el.offset_height(), ul.scroll_top(), ul.client_height());
        // only a list that scrolls on its own (side by side) follows
        if ul.scroll_height() > ch && (top < st || top + h > st + ch) {
            ul.set_scroll_top((top - 40).max(0));
        }
    });
    let on_scroll = move |_| {
        if let Some(ul) = list.get_untracked()
            && ul.scroll_top() + ul.client_height() >= ul.scroll_height() - 200
        {
            more();
        }
    };

    view! {
        <div class="sv-evl">
            // V5: clips per day or week, with the same filters
            <crate::counts::CountBars tl=tl/>
            <div class="sv-evl-head">
                <h2 class="sv-h3 sv-evl-title">
                    {move || {
                        let n = new_count.get();
                        if n > 0 { tf("tl.events_new", &[("n", &n.to_string())]) } else { t("nav.events").to_string() }
                    }}
                </h2>
                <button type="button" class="sv-button sv-small sv-review-all" disabled=move || new_count.get() == 0 on:click=move |_| tl.review_all()>
                    {move || t("tl.review_all")}
                </button>
            </div>
            {move || match items.get() {
                None => loading(),
                Some(Err(e)) => err_note(&e, Some(Callback::new(move |_| load()))),
                Some(Ok(v)) if v.is_empty() => view! {
                    <div class="sv-evl-empty">
                        <p>{t("tl.list.empty")}</p>
                        <Show when=move || !tl.filter.with(Filter::is_empty)>
                            <button type="button" class="sv-button sv-small" on:click=move |_| tl.set_filter(Filter::default())>{t("tl.f.clear")}</button>
                        </Show>
                    </div>
                }
                .into_any(),
                Some(Ok(_)) => ().into_any(),
            }}
            <ul class="sv-evl-list" node_ref=list on:scroll=on_scroll>
                {move || {
                    let z = tl.zone.get();
                    let Some(Ok(v)) = items.get() else { return Vec::new() };
                    let mut out = Vec::with_capacity(v.len() + 24);
                    let mut hour = None;
                    for c in v {
                        let h = z.local(c.start_ms).div_euclid(HOUR_MS as i64);
                        if hour != Some(h) {
                            hour = Some(h);
                            let start = (h * HOUR_MS as i64 - z.offset(c.start_ms)).max(0) as u64;
                            let text = format!("{} · {}", zone::time_m(&z, start), zone::day_short(&z, start));
                            out.push(view! { <li class="sv-evl-hour" role="presentation">{text}</li> }.into_any());
                        }
                        out.push(card(tl, c, &z, playing).into_any());
                    }
                    out
                }}
            </ul>
            {move || more_err.get().map(|e| err_note(&e, Some(Callback::new(move |_| more()))))}
            <Show when=move || cursor.get().is_some()>
                <div class="sv-row sv-ev-more">
                    <button type="button" class="sv-button sv-small sv-evl-more" disabled=move || busy.get() on:click=move |_| more()>
                        {move || if busy.get() { t("loading") } else { t("ev.more") }}
                    </button>
                </div>
            </Show>
        </div>
    }
}

/// One event card.
fn card(tl: Tl, c: Clip, z: &zone::Zone, playing: Memo<Option<u64>>) -> impl IntoView + use<> {
    let id = c.id;
    let cam = c.camera_id;
    let start = c.start_ms;
    let was_reviewed = c.reviewed;
    let reviewed = move || was_reviewed || tl.reviewed.with(|r| r.contains(&id));
    let end = c.end_ms.unwrap_or_else(|| js_sys::Date::now() as u64);
    let length = zone::length(end.saturating_sub(c.start_ms));
    let time = zone::time_s(z, c.start_ms);
    let what = cause_text(&c);
    let camera = if c.camera.is_empty() { tl.cam_name(cam) } else { c.camera.clone() };
    let kind = if c.cause == ClipCause::Manual { EventKind::Manual } else { clip_kind(&c) };
    let thumb = format!("{}/cameras/{cam}/thumb.jpg?t={start}&w=320", api::BASE);
    let no_thumb = RwSignal::new(false);
    let label = tf("tl.card", &[("time", &time), ("what", &what), ("camera", &camera), ("length", &length)]);
    let mark_label = tf("tl.mark_one", &[("time", &time), ("camera", &camera)]);
    let manual = (c.cause == ClipCause::Manual).then(|| c.by_user.clone().unwrap_or_default());
    view! {
        <li
            class="sv-ev"
            id=format!("sv-ev-{id}")
            data-clip=id.to_string()
            class:sv-ev-new=move || !reviewed()
            class:sv-ev-playing=move || playing.get() == Some(id)
            class:sv-ev-picked=move || tl.selected.get() == Some(id)
            class:sv-ev-continuous=c.cause == ClipCause::Continuous
        >
            <button
                type="button"
                class="sv-ev-btn"
                aria-label=label
                aria-current=move || (playing.get() == Some(id)).then_some("true")
                on:click=move |_| {
                    tl.selected.set(Some(id));
                    tl.set_playing(true);
                    tl.seek(start, Some(cam));
                    // narrow screens: the list sits under the player, bring the player up
                    if let Some(p) = web_sys::window().and_then(|w| w.document()).and_then(|d| d.query_selector(".sv-pl").ok().flatten())
                        && p.get_bounding_client_rect().bottom() < 0.0
                    {
                        p.scroll_into_view();
                    }
                }
            >
                <Show when=move || !no_thumb.get() fallback=|| view! { <span class="sv-ev-thumb" aria-hidden="true"></span> }>
                    <img class="sv-ev-thumb" loading="lazy" decoding="async" src=thumb.clone() alt="" width="160" height="90" on:error=move |_| no_thumb.set(true)/>
                </Show>
                <span class="sv-ev-info">
                    <span class="sv-ev-line">
                        <span class=format!("sv-kdot {}", kind_class(kind)) aria-hidden="true"></span>
                        <span class="sv-ev-time">{time.clone()}</span>
                        <span class="sv-ev-what">{what}</span>
                    </span>
                    <span class="sv-ev-line sv-ev-meta">
                        <span class="sv-ev-cam">{camera}</span>
                        <span>{length}</span>
                        {c.locked.then(|| view! { <span class="sv-ev-lock" title=t("tl.locked")><span aria-hidden="true">"🔒"</span><span class="sv-sr">{t("tl.locked")}</span></span> })}
                        {manual.map(|u| view! { <span class="sv-ev-hand"><span aria-hidden="true">"✋ "</span>{u}</span> })}
                        {c.open.then(|| view! { <span class="sv-rec-badge"><span class="sv-rec-dot" aria-hidden="true">"●"</span>{t("ev.open")}</span> })}
                    </span>
                </span>
                <Show when=reviewed fallback=|| view! { <span class="sv-ev-dot" aria-hidden="true"></span> }>
                    <span class="sv-sr">{t("tl.reviewed")}</span>
                </Show>
            </button>
            <Show when=move || !reviewed()>
                <button type="button" class="sv-button sv-small sv-ghost sv-ev-mark" aria-label=mark_label.clone() title=mark_label.clone() on:click=move |_| tl.review(vec![id])>
                    <span aria-hidden="true">"✓"</span>
                </button>
            </Show>
        </li>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn clip(id: u64, at: u64) -> Clip {
        Clip { id, trigger_ms: at, start_ms: at, ..Default::default() }
    }

    #[test]
    fn paths() {
        let f = Filter { cameras: vec![1, 2], kinds: vec!["motion".into(), "manual".into()], unreviewed: true, locked: false };
        assert_eq!(list_path(10, 20, &Filter::default(), None), "/events?from=10&to=20&limit=50");
        assert_eq!(list_path(10, 20, &f, None), "/events?from=10&to=20&limit=50&cameras=1,2&kinds=motion,manual&unreviewed=1");
        assert_eq!(events_href(Some(2)), "/surveillance/events?cam=2");
        assert_eq!(crate::Section::of_path(&events_href(Some(2))), crate::Section::Events);
    }

    #[test]
    fn pages_append_without_twins() {
        let mut v = vec![clip(5, 500), clip(4, 400)];
        append(&mut v, vec![clip(4, 400), clip(3, 300)]);
        assert_eq!(v.iter().map(|c| c.id).collect::<Vec<_>>(), vec![5, 4, 3]);
        // a new clip while the list is scrolled further: the older ones stay
        let r = refreshed(&v, &[clip(6, 600), clip(5, 500)]).unwrap();
        assert_eq!(r.iter().map(|c| c.id).collect::<Vec<_>>(), vec![6, 5, 4, 3]);
        assert!(refreshed(&v, &[clip(6, 600), clip(3, 300)]).is_none(), "the page covers the list");
        assert!(refreshed(&v, &[clip(9, 900), clip(8, 800)]).is_none(), "clips missing in between");
        assert!(refreshed(&v, &[]).is_none());
    }
}
