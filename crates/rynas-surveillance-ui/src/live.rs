//! The Live section (`/surveillance`, V3): the live video of the cameras the user may watch
//! (the `live` right) in a grid (1 column below 700 px, 2 up to 4 cameras, 3 beyond), each tile
//! with its name, health, the "Recording" badge, the Record control and a button to show it
//! large; the single view (`/surveillance/live/{id}`) shows one camera's main stream large with
//! its name, Record control, viewers, picture size and a link to its settings. The tile that
//! becomes the single view keeps its player, which switches from the sub to the main stream
//! without a black frame. Disabled cameras show a placeholder and open no socket. Also the
//! honest empty states of the sections that come later.

use std::collections::HashMap;
use std::time::Duration;

use leptos::prelude::*;
use rynas_api_types::surveillance::{CameraHealth, CameraList, HealthLevel, HealthList, LiveFallback, LiveHello, ManualRecording, StreamRole};
use wasm_bindgen::JsCast;

use crate::Section;
use crate::api;
use crate::cameras::{LIST, RecordControl, camera_href, connecting_badge, err_note, health_badge, link, loading, poll, recording_badge, recording_now, settling};
use crate::i18n::{t, tf};
use crate::player::Player;

/// The Live section's address (the grid).
pub const LIVE: &str = "/surveillance";
/// Below this the single view's address.
const SINGLE: &str = "/surveillance/live";

/// The single view of camera `id`.
pub fn single_href(id: u64) -> String {
    format!("{SINGLE}/{id}")
}

/// The camera of the single view in a page address, if it is one.
pub fn single_of_path(path: &str) -> Option<u64> {
    let path = path.split(['?', '#']).next()?;
    path.strip_prefix(SINGLE)?.strip_prefix('/')?.split('/').next()?.parse().ok()
}

/// One tile as shown: rebuilt only when something in it changed.
#[derive(Debug, Clone, PartialEq, Eq)]
struct TileRow {
    id: u64,
    name: String,
    enabled: bool,
    level: HealthLevel,
    /// No first result yet: a neutral badge instead of the level.
    connecting: bool,
    /// Recording now (`true`: by hand).
    rec: Option<bool>,
    manual: Option<ManualRecording>,
    viewers: u32,
    /// V5: the user gets this camera's alerts (the Snooze control).
    alerts: bool,
}

/// What the section shows: changes only when the shape does, so a poll keeps the tiles (and
/// their players).
#[derive(Debug, Clone, PartialEq)]
enum Phase {
    Loading,
    Failed(api::Err),
    /// No camera to watch; `true`: the user is an administrator.
    Empty(bool),
    /// The single view's camera is not there (or not to be watched).
    NotFound,
    Grid,
}

/// A key pressed in a field types into it: Escape there is the field's own.
fn typing(e: &web_sys::KeyboardEvent) -> bool {
    e.target()
        .and_then(|t| t.dyn_into::<web_sys::Element>().ok())
        .is_some_and(|el| matches!(el.tag_name().as_str(), "INPUT" | "SELECT" | "TEXTAREA"))
}

#[component]
pub fn LiveSection() -> impl IntoView {
    let single = Memo::new(move |_| single_of_path(&crate::page_path().get()));
    let admin: RwSignal<Option<bool>> = RwSignal::new(None);
    let list: RwSignal<Option<Result<CameraList, api::Err>>> = RwSignal::new(None);
    let health: RwSignal<HashMap<u64, CameraHealth>> = RwSignal::new(HashMap::new());
    let load = move |quiet: bool| {
        if !quiet {
            list.set(None);
        }
        leptos::task::spawn_local(async move {
            if admin.get_untracked().is_none() {
                let a = api::session(false).await.map(|s| s.1).unwrap_or(false);
                admin.try_set(Some(a));
            }
            let r = api::sv_get::<CameraList>("/cameras").await;
            // a poll that fails keeps what is shown, unless nothing is
            if list.try_with_untracked(|l| (r.is_ok() || !quiet || !matches!(l, Some(Ok(_)))) && l.as_ref() != Some(&r)) == Some(true) {
                list.try_set(Some(r));
            }
            if let Ok(h) = api::sv_get::<HealthList>("/status/cameras").await {
                let m: HashMap<u64, CameraHealth> = h.cameras.into_iter().map(|c| (c.camera_id, c)).collect();
                if health.try_with_untracked(|old| *old != m) == Some(true) {
                    health.try_set(m);
                }
            }
        });
    };
    load(false);
    // the status is in RAM: the recording badge and the viewers follow within seconds
    poll(Duration::from_secs(5), move || load(true));
    let rows = Memo::new(move |_| {
        let Some(Ok(l)) = list.get() else { return Vec::new() };
        let hs = health.get();
        l.cameras
            .iter()
            .filter(|c| c.rights.live)
            .map(|c| {
                let h = hs.get(&c.id);
                TileRow {
                    id: c.id,
                    name: c.name.clone(),
                    enabled: c.enabled,
                    level: h.map(|h| h.level).unwrap_or(c.level),
                    connecting: h.is_some_and(|h| settling(h, 0.0)),
                    rec: h.and_then(|h| recording_now(&h.recording)),
                    manual: h.and_then(|h| h.recording.manual.clone()),
                    viewers: h.map(|h| h.viewers).unwrap_or(0),
                    alerts: c.rights.alerts || admin.get() == Some(true),
                }
            })
            .collect::<Vec<_>>()
    });
    let count = Memo::new(move |_| rows.with(Vec::len));
    let ids = Memo::new(move |_| {
        let s = single.get();
        rows.with(|r| r.iter().filter(|r| s.is_none_or(|s| s == r.id)).map(|r| r.id).collect::<Vec<_>>())
    });
    let phase = Memo::new(move |_| match (list.get(), admin.get()) {
        (None, _) | (_, None) => Phase::Loading,
        (Some(Err(e)), _) => Phase::Failed(e),
        (Some(Ok(_)), Some(a)) if count.get() == 0 && single.get().is_none() => Phase::Empty(a),
        (Some(Ok(_)), _) if ids.with(Vec::is_empty) => Phase::NotFound,
        _ => Phase::Grid,
    });
    // whose Record list is open (one at a time)
    let open: RwSignal<Option<u64>> = RwSignal::new(None);
    // Escape: back to the grid
    let esc = window_event_listener(leptos::ev::keydown, move |e| {
        if e.key() == "Escape" && !typing(&e) && single.get_untracked().is_some() {
            crate::navigate(LIVE);
        }
    });
    on_cleanup(move || esc.remove());
    let refresh = Callback::new(move |_| load(true));
    // V5: the snoozes in force, asked once for every tile
    crate::alerts::load_snoozes(true);
    let is_admin = Signal::derive(move || admin.get() == Some(true));
    move || match phase.get() {
        Phase::Loading => loading(),
        Phase::Failed(e) => err_note(&e, Some(Callback::new(move |_| load(false)))),
        Phase::Empty(true) => view! {
            <div class="sv-empty">
                <p class="sv-empty-title">{t("live.empty.admin")}</p>
                <p class="sv-empty-text">{t("live.empty.admin.video")}</p>
                {link(format!("{LIST}/add"), "sv-button sv-primary", t("cams.add"))}
            </div>
        }
        .into_any(),
        Phase::Empty(false) => view! {
            <div class="sv-empty">
                <p class="sv-empty-title">{t("live.empty.user")}</p>
                <p class="sv-empty-text">{t("cams.empty.user")}</p>
            </div>
        }
        .into_any(),
        Phase::NotFound => view! {
            <div class="sv-page-head">{back_link()}</div>
            <div class="sv-empty">
                <p class="sv-empty-title">{t("live.not_found")}</p>
            </div>
        }
        .into_any(),
        Phase::Grid => view! {
            <ul class=move || {
                if single.get().is_some() {
                    "sv-live sv-live-single"
                } else if count.get() > 4 {
                    "sv-live sv-live-3"
                } else {
                    "sv-live"
                }
            }>
                <For each=move || ids.get() key=|id| *id let:id>
                    <LiveTile id=id rows=rows single=single open=open refresh=refresh admin=is_admin/>
                </For>
            </ul>
        }
        .into_any(),
    }
}

/// "← All cameras" (the grid).
fn back_link() -> impl IntoView {
    link(LIVE.to_string(), "sv-crumb", view! { <span aria-hidden="true">"← "</span>{t("live.back")} })
}

/// The camera's badges: recording, then health.
fn badges(r: &TileRow) -> impl IntoView + use<> {
    view! {
        <span class="sv-cam-badges">
            {r.rec.map(recording_badge)}
            {if r.connecting { connecting_badge() } else { health_badge(r.level).into_any() }}
        </span>
    }
}

/// One camera: a tile of the grid, or the single view when it is the one shown large. The
/// player stays the same across both.
#[component]
fn LiveTile(id: u64, rows: Memo<Vec<TileRow>>, single: Memo<Option<u64>>, open: RwSignal<Option<u64>>, refresh: Callback<()>, admin: Signal<bool>) -> impl IntoView {
    let alerts = Memo::new(move |_| rows.with(|rs| rs.iter().any(|r| r.id == id && r.alerts)));
    let row = Memo::new(move |_| rows.with(|rs| rs.iter().find(|r| r.id == id).cloned()));
    let is_single = Memo::new(move |_| single.get() == Some(id));
    let enabled = Memo::new(move |_| row.with(|r| r.as_ref().is_some_and(|r| r.enabled)));
    let name = move || row.with(|r| r.as_ref().map(|r| r.name.clone()).unwrap_or_default());
    let stream = Signal::derive(move || if is_single.get() { StreamRole::Main } else { StreamRole::Sub });
    let hello: RwSignal<Option<LiveHello>> = RwSignal::new(None);
    let enlarge = move || crate::navigate(&single_href(id));
    let manual = Signal::derive(move || row.with(|r| r.as_ref().and_then(|r| r.manual.clone())));
    let badge_view = move || row.with(|r| r.as_ref().map(badges));
    view! {
        <li class="sv-ltile" class:sv-ltile-single=move || is_single.get()>
            <Show when=move || is_single.get()>
                <div class="sv-page-head">{back_link()}</div>
                <div class="sv-cam-head">
                    <h1 class="sv-title sv-sub-title">{name}</h1>
                    {badge_view}
                    {move || {
                        let n = row.with(|r| r.as_ref().map(|r| r.viewers).unwrap_or(0));
                        (n > 1).then(|| view! { <span class="sv-chip">{tf("live.viewers", &[("n", &n.to_string())])}</span> })
                    }}
                </div>
            </Show>
            <div
                class="sv-lframe"
                on:click=move |_| {
                    if !is_single.get_untracked() {
                        enlarge()
                    }
                }
            >
                {move || {
                    if enabled.get() {
                        let label = tf("live.video", &[("name", &row.with_untracked(|r| r.as_ref().map(|r| r.name.clone()).unwrap_or_default()))]);
                        view! { <Player id=id stream=stream label=label hello=hello/> }.into_any()
                    } else {
                        view! { <div class="sv-ov"><span class="sv-ov-text">{t("live.disabled")}</span></div> }.into_any()
                    }
                }}
            </div>
            <Show when=move || !is_single.get()>
                <div class="sv-ltile-foot">
                    {move || link(single_href(id), "sv-tile-name sv-ltile-name", name())}
                    {badge_view}
                </div>
            </Show>
            <Show when=move || is_single.get()>
                {move || hello.get().map(|h| {
                    let notice = match h.fallback {
                        Some(LiveFallback::Codec) if h.stream == StreamRole::Sub => Some(t("live.fallback.codec")),
                        Some(LiveFallback::Missing) if h.stream == StreamRole::Sub => Some(t("live.fallback.missing")),
                        _ => None,
                    };
                    view! {
                        <p class="sv-help sv-live-size">{tf("live.size", &[("w", &h.width.to_string()), ("h", &h.height.to_string())])}</p>
                        {notice.map(|n| view! { <p class="sv-live-notice" role="note"><span aria-hidden="true">"ⓘ "</span>{n}</p> })}
                    }
                })}
            </Show>
            <div class="sv-ltile-actions">
                <Show when=move || enabled.get()>
                    <RecordControl id=id manual=manual open=open on_done=refresh/>
                </Show>
                // V5: silence this camera's alerts for a while
                <Show when=move || alerts.get()>
                    <crate::alerts::SnoozeControl camera=Some(id) admin=admin/>
                </Show>
                <Show when=move || !is_single.get()>
                    <button type="button" class="sv-button sv-small sv-enlarge" on:click=move |_| enlarge()>
                        <span aria-hidden="true">"⤢"</span>
                        {t("live.enlarge")}
                    </button>
                </Show>
                <Show when=move || is_single.get()>
                    // V4: the recordings of this camera, the last half minute first
                    <button
                        type="button"
                        class="sv-button sv-small sv-to-timeline"
                        on:click=move |_| crate::navigate(&crate::timeline::timeline_href(Some(id), (js_sys::Date::now() as u64).saturating_sub(30_000), None))
                    >
                        {t("tl.open_here")}
                    </button>
                    {link(camera_href(id), "sv-button sv-small", t("live.settings"))}
                </Show>
            </div>
        </li>
    }
}

/// Timeline and Events until their version: what comes, not "no cameras".
pub fn soon(section: Section) -> AnyView {
    let (title, text) = match section {
        Section::Events => ("soon.events.title", "soon.events.text"),
        _ => ("soon.timeline.title", "soon.timeline.text"),
    };
    view! {
        <div class="sv-empty">
            <p class="sv-empty-title">{t(title)}</p>
            <p class="sv-empty-text">{t(text)}</p>
        </div>
    }
    .into_any()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn single_view_addresses() {
        assert_eq!(single_of_path("/surveillance/live/3"), Some(3));
        assert_eq!(single_of_path("/surveillance/live/12?x=1"), Some(12));
        assert_eq!(single_of_path(&single_href(7)), Some(7));
        assert_eq!(single_of_path("/surveillance"), None);
        assert_eq!(single_of_path("/surveillance/live"), None);
        assert_eq!(single_of_path("/surveillance/live/x"), None);
        assert_eq!(single_of_path("/surveillance/cameras/3"), None);
        assert_eq!(crate::Section::of_path(&single_href(3)), crate::Section::Live);
    }
}
