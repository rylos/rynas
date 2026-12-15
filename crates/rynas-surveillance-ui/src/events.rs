//! The Events section (`/surveillance/events`): the recorded clips, newest first. A clip is one
//! recording window of one camera: camera events close together, a manual recording or a piece
//! of continuous recording (`docs/surveillance/v2-work-packages.md`, package U).
//!
//! The list asks `GET events` page by page ("Load more" with `next_before`), filtered by camera
//! (`?camera=<id>` in the page address). Nothing is polled while every clip shown is closed; while
//! one records, the first page is asked again every few seconds and merged into what is shown.
//! Users with the `export` right on a camera download its clips (`events/{id}/clip.mp4`) under a
//! file name with the local start time.

use std::collections::HashSet;
use std::time::Duration;

use leptos::prelude::*;
use rynas_api_types::surveillance::{CameraList, Clip, ClipCause, ClipList, EventKind, StorageStatus};
use wasm_bindgen::JsValue;

use crate::api;
use crate::cameras::{err_note, kind_key, link, loading, poll};
use crate::i18n::{dur, t, tf, unit, when};

/// Where the section is.
pub const EVENTS: &str = "/surveillance/events";
/// Clips per request.
pub const PAGE: u32 = 50;
/// How often the first page is asked again while a clip shown records.
const OPEN_EVERY: Duration = Duration::from_secs(5);

/// The camera filter of a page address's query (`?camera=3`).
pub fn camera_of_query(search: &str) -> Option<u64> {
    search.trim_start_matches('?').split('&').filter_map(|kv| kv.split_once('=')).find(|(k, _)| *k == "camera").and_then(|(_, v)| v.parse().ok())
}

/// The address of the section, filtered by camera or not.
pub fn events_href(camera: Option<u64>) -> String {
    match camera {
        Some(c) => format!("{EVENTS}?camera={c}"),
        None => EVENTS.to_string(),
    }
}

/// The list request (below the plugin's base).
pub fn list_path(camera: Option<u64>, before: Option<u64>) -> String {
    let mut q = vec![format!("limit={PAGE}")];
    if let Some(c) = camera {
        q.push(format!("camera={c}"));
    }
    if let Some(b) = before {
        q.push(format!("before={b}"));
    }
    format!("/events?{}", q.join("&"))
}

/// A first page asked again, merged into what is shown: the page's clips (new and updated)
/// first, then the older ones already shown below it.
pub fn merge(first: Vec<Clip>, shown: &[Clip]) -> Vec<Clip> {
    let Some(oldest) = first.last().map(|c| (c.trigger_ms, c.id)) else { return first };
    let ids: HashSet<u64> = first.iter().map(|c| c.id).collect();
    let mut v = first;
    v.extend(shown.iter().filter(|c| !ids.contains(&c.id) && (c.trigger_ms, c.id) < oldest).cloned());
    v
}

/// The download's file name: the camera's name made safe and the local start time
/// (`Front_door_2026-12-15_08-30-05.mp4`).
pub fn file_name(camera: &str, t: (u32, u32, u32, u32, u32, u32)) -> String {
    let safe: String = camera.chars().map(|c| if c.is_alphanumeric() || c == '-' || c == '_' { c } else { '_' }).collect();
    let mut name = String::new();
    for part in safe.split('_').filter(|p| !p.is_empty()) {
        if !name.is_empty() {
            name.push('_');
        }
        name.push_str(part);
    }
    if name.is_empty() {
        name.push_str("camera");
    }
    let (y, mo, d, h, mi, s) = t;
    format!("{name}_{y:04}-{mo:02}-{d:02}_{h:02}-{mi:02}-{s:02}.mp4")
}

/// The local date and time parts of a Unix time in milliseconds.
fn local_parts(ms: u64) -> (u32, u32, u32, u32, u32, u32) {
    let d = js_sys::Date::new(&JsValue::from_f64(ms as f64));
    (d.get_full_year(), d.get_month() + 1, d.get_date(), d.get_hours(), d.get_minutes(), d.get_seconds())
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
fn cause_text(c: &Clip) -> String {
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

/// A camera of the filter.
#[derive(Debug, Clone, PartialEq)]
struct Cam {
    id: u64,
    name: String,
    export: bool,
}

#[component]
pub fn EventsSection() -> impl IntoView {
    let search = web_sys::window().and_then(|w| w.location().search().ok()).unwrap_or_default();
    let camera = RwSignal::new(camera_of_query(&search));
    let admin = RwSignal::new(false);
    // the cameras whose recordings the user may see
    let cams: RwSignal<Vec<Cam>> = RwSignal::new(Vec::new());
    let storage: RwSignal<Option<StorageStatus>> = RwSignal::new(None);
    let clips: RwSignal<Option<Result<Vec<Clip>, api::Err>>> = RwSignal::new(None);
    let next: RwSignal<Option<u64>> = RwSignal::new(None);
    let more_busy = RwSignal::new(false);
    let more_err: RwSignal<Option<api::Err>> = RwSignal::new(None);
    // a filter change makes older answers stale
    let generation = StoredValue::new(0u32);
    let current = move |g: u32| generation.try_with_value(|v| *v == g) == Some(true);

    let load = move || {
        let g = generation.with_value(|v| v + 1);
        generation.set_value(g);
        clips.set(None);
        next.set(None);
        more_err.set(None);
        let cam = camera.get_untracked();
        leptos::task::spawn_local(async move {
            let r = api::sv_get::<ClipList>(&list_path(cam, None)).await;
            if !current(g) {
                return;
            }
            match r {
                Ok(l) => {
                    next.try_set(l.next_before);
                    clips.try_set(Some(Ok(l.clips)));
                }
                Err(e) => {
                    clips.try_set(Some(Err(e)));
                }
            }
        });
    };
    // the cameras first: they say who may download what
    leptos::task::spawn_local(async move {
        let a = api::session(false).await.map(|s| s.1).unwrap_or(false);
        admin.try_set(a);
        if let Ok(l) = api::sv_get::<CameraList>("/cameras").await {
            let v = l.cameras.into_iter().filter(|c| c.rights.playback).map(|c| Cam { id: c.id, name: c.name, export: c.rights.export }).collect();
            cams.try_set(v);
        }
        if let Ok(s) = api::sv_get::<StorageStatus>("/storage").await {
            storage.try_set(Some(s));
        }
        if clips.try_with_untracked(Option::is_none) == Some(true) {
            load();
        }
    });

    // while a clip shown records: its state, length and size change, and new clips may come
    let refreshing = StoredValue::new(false);
    poll(OPEN_EVERY, move || {
        let open = clips.with_untracked(|c| matches!(c, Some(Ok(v)) if v.iter().any(|c| c.open)));
        if !open || refreshing.get_value() {
            return;
        }
        refreshing.set_value(true);
        let g = generation.get_value();
        let cam = camera.get_untracked();
        leptos::task::spawn_local(async move {
            if let Ok(l) = api::sv_get::<ClipList>(&list_path(cam, None)).await
                && current(g)
            {
                clips.try_update(|c| {
                    if let Some(Ok(v)) = c {
                        let merged = merge(l.clips, v);
                        if *v != merged {
                            *v = merged;
                        }
                    }
                });
            }
            refreshing.try_set_value(false);
        });
    });

    let more = move || {
        let Some(before) = next.get_untracked() else { return };
        if more_busy.get_untracked() {
            return;
        }
        more_busy.set(true);
        more_err.set(None);
        let g = generation.get_value();
        let cam = camera.get_untracked();
        leptos::task::spawn_local(async move {
            let r = api::sv_get::<ClipList>(&list_path(cam, Some(before))).await;
            if current(g) {
                match r {
                    Ok(l) => {
                        clips.try_update(|c| {
                            if let Some(Ok(v)) = c {
                                let ids: HashSet<u64> = v.iter().map(|c| c.id).collect();
                                v.extend(l.clips.into_iter().filter(|c| !ids.contains(&c.id)));
                            }
                        });
                        next.try_set(l.next_before);
                    }
                    Err(e) => {
                        more_err.try_set(Some(e));
                    }
                }
            }
            more_busy.try_set(false);
        });
    };

    let pick = move |v: String| {
        let c = v.parse::<u64>().ok();
        if c == camera.get_untracked() {
            return;
        }
        camera.set(c);
        if let Some(h) = web_sys::window().and_then(|w| w.history().ok()) {
            let _ = h.replace_state_with_url(&JsValue::NULL, "", Some(&events_href(c)));
        }
        load();
    };

    // the rail, a link or the back button changed the address while the section stays
    let path = crate::page_path();
    Effect::new(move |first: Option<()>| {
        path.track();
        if first.is_some() {
            let search = web_sys::window().and_then(|w| w.location().search().ok()).unwrap_or_default();
            let c = camera_of_query(&search);
            if c != camera.get_untracked() {
                camera.set(c);
                load();
            }
        }
    });

    let no_storage = Memo::new(move |_| storage.with(|s| s.as_ref().is_some_and(|s| !s.ready)));
    let show_filter = Memo::new(move |_| cams.with(|c| c.len() > 1) || camera.get().is_some());
    let export_of = move |id: u64| cams.with_untracked(|c| c.iter().any(|c| c.id == id && c.export));

    view! {
        <div class="sv-head sv-ev-head">
            <p class="sv-lead">{t("ev.lead")}</p>
            <Show when=move || show_filter.get()>
                <label class="sv-ev-filter">
                    <span>{t("ev.filter")}</span>
                    <select on:change=move |ev| pick(event_target_value(&ev)) prop:value=move || camera.get().map(|c| c.to_string()).unwrap_or_default()>
                        <option value="">{t("ev.all")}</option>
                        {move || {
                            let mut v = cams.get();
                            // a camera asked in the address but not listed (no right) still shows by number
                            if let Some(c) = camera.get() && !v.iter().any(|x| x.id == c) {
                                v.push(Cam { id: c, name: format!("#{c}"), export: false });
                            }
                            v.into_iter()
                                .map(|c| view! { <option value=c.id.to_string() selected=camera.get_untracked() == Some(c.id)>{c.name}</option> })
                                .collect_view()
                        }}
                    </select>
                </label>
            </Show>
        </div>
        {move || match clips.get() {
            None => loading(),
            Some(Err(e)) => err_note(&e, Some(Callback::new(move |_| load()))),
            Some(Ok(v)) if v.is_empty() && no_storage.get() => view! {
                <div class="sv-empty">
                    <p class="sv-empty-title">{t("ev.nostore.title")}</p>
                    <p class="sv-empty-text">{move || if admin.get() { t("ev.nostore.admin") } else { t("ev.nostore.user") }}</p>
                    <Show when=move || admin.get()>
                        {link(crate::Section::Settings.href(), "sv-button sv-primary", t("store.choose"))}
                    </Show>
                </div>
            }
            .into_any(),
            Some(Ok(v)) if v.is_empty() => view! {
                <div class="sv-empty">
                    <p class="sv-empty-title">{t("ev.empty.title")}</p>
                    <p class="sv-empty-text">{t("ev.empty.text")}</p>
                </div>
            }
            .into_any(),
            Some(Ok(_)) => view! {
                <Show when=move || no_storage.get()>
                    <p class="sv-warn-text" role="note"><span aria-hidden="true">"▲ "</span>{t("ev.nostore.warn")}</p>
                </Show>
                <ul class="sv-clips">
                    <For
                        each=move || clips.with(|c| match c { Some(Ok(v)) => v.clone(), _ => Vec::new() })
                        key=|c| (c.id, c.end_ms, c.bytes, c.open, c.events, c.files)
                        let:c
                    >
                        {clip_row(c.clone(), export_of(c.camera_id))}
                    </For>
                </ul>
                {move || more_err.get().map(|e| err_note(&e, Some(Callback::new(move |_| more()))))}
                <Show when=move || next.get().is_some()>
                    <div class="sv-row sv-ev-more">
                        <button type="button" class="sv-button" disabled=move || more_busy.get() on:click=move |_| more()>
                            {move || if more_busy.get() { t("loading") } else { t("ev.more") }}
                        </button>
                    </div>
                </Show>
            }
            .into_any(),
        }}
    }
}

/// One clip: camera, what started it, local start, length, size, recording state, download.
fn clip_row(c: Clip, export: bool) -> impl IntoView {
    let what = cause_text(&c);
    let end = c.end_ms.unwrap_or_else(|| js_sys::Date::now() as u64);
    let length = dur(end.saturating_sub(c.start_ms) as f64 / 1000.0);
    let start = when(c.start_ms);
    let trigger = tf("ev.trigger", &[("time", &when(c.trigger_ms))]);
    let size = size_text(c.bytes);
    let events = ((c.cause != ClipCause::Event && c.events > 0) || c.events > 1).then(|| tf("ev.events", &[("n", &c.events.to_string())]));
    let cause_class = match c.cause {
        ClipCause::Event => "sv-chip",
        ClipCause::Manual => "sv-chip sv-chip-manual",
        ClipCause::Continuous | ClipCause::Unknown => "sv-chip sv-chip-plain",
    };
    let href = format!("{}/events/{}/clip.mp4", api::BASE, c.id);
    let name = file_name(&c.camera, local_parts(c.start_ms));
    let camera = if c.camera.is_empty() { format!("#{}", c.camera_id) } else { c.camera.clone() };
    view! {
        <li class="sv-clip" class:sv-clip-open=c.open>
            <div class="sv-clip-top">
                <span class="sv-clip-cam">{camera}</span>
                <span class=cause_class>{what}</span>
                {c.open.then(|| view! {
                    <span class="sv-rec-badge" role="status"><span class="sv-rec-dot" aria-hidden="true">"●"</span>{t("ev.open")}</span>
                })}
            </div>
            <p class="sv-clip-meta">
                <span class="sv-clip-time" title=trigger>{start}</span>
                <span>{length}</span>
                <span>{size}</span>
                {events.map(|e| view! { <span>{e}</span> })}
            </p>
            {export.then(|| view! {
                <div class="sv-clip-actions">
                    <a class="sv-button sv-small" href=href download=name>{t("ev.download")}</a>
                </div>
            })}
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
    fn query_and_paths() {
        assert_eq!(camera_of_query("?camera=3"), Some(3));
        assert_eq!(camera_of_query("?x=1&camera=12"), Some(12));
        assert_eq!(camera_of_query("?camera=nope"), None);
        assert_eq!(camera_of_query(""), None);
        assert_eq!(list_path(None, None), "/events?limit=50");
        assert_eq!(list_path(Some(4), Some(99)), "/events?limit=50&camera=4&before=99");
        assert_eq!(events_href(Some(2)), "/surveillance/events?camera=2");
        assert_eq!(crate::Section::of_path(&events_href(Some(2))), crate::Section::Events);
    }

    #[test]
    fn merge_keeps_older_pages() {
        let shown = vec![clip(5, 500), clip(4, 400), clip(3, 300), clip(2, 200)];
        // a new clip came, 5 changed, the page now ends at 4
        let mut five = clip(5, 500);
        five.open = false;
        let first = vec![clip(6, 600), five.clone(), clip(4, 400)];
        let m = merge(first, &shown);
        assert_eq!(m.iter().map(|c| c.id).collect::<Vec<_>>(), vec![6, 5, 4, 3, 2]);
        assert!(merge(Vec::new(), &shown).is_empty());
    }

    #[test]
    fn download_names() {
        assert_eq!(file_name("Front door", (2026, 12, 15, 8, 30, 5)), "Front_door_2026-12-15_08-30-05.mp4");
        assert_eq!(file_name("a/b:c", (2026, 1, 2, 3, 4, 5)), "a_b_c_2026-01-02_03-04-05.mp4");
        assert_eq!(file_name("  ", (2026, 1, 2, 3, 4, 5)), "camera_2026-01-02_03-04-05.mp4");
        assert_eq!(file_name("Ingresso è", (2026, 1, 2, 3, 4, 5)), "Ingresso_è_2026-01-02_03-04-05.mp4");
    }
}
