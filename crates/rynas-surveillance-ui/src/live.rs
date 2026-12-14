//! The Live section (`/surveillance`): until the video of V3, a grid of stills of the cameras
//! the user may watch (the `live` right). Each still is fetched about every 5 s while the page is
//! visible, one request at a time per camera (old cameras are slow and the event sources already
//! ask them every second), decoded off the page and then swapped in, so a tile never flashes. A
//! tile opens the camera's page. Also the honest empty states of Timeline and Events, which come
//! with the next version: the plugin keeps no recordings or events yet.

use std::collections::HashMap;
use std::time::Duration;

use leptos::prelude::*;
use rynas_api_types::surveillance::{CameraHealth, CameraList, HealthLevel, HealthList};
use wasm_bindgen_futures::JsFuture;

use crate::Section;
use crate::api;
use crate::cameras::{LIST, camera_href, connecting_badge, err_note, health_badge, link, loading, poll, settling};
use crate::i18n::{t, tf};

/// How often a still is fetched again.
const STILL_EVERY: Duration = Duration::from_secs(5);

/// One tile as shown: rebuilt only when something in it changed.
#[derive(Debug, Clone, PartialEq, Eq)]
struct TileRow {
    id: u64,
    name: String,
    enabled: bool,
    level: HealthLevel,
    /// No first result yet: a neutral badge instead of the level.
    connecting: bool,
}

/// What the section shows: changes only when the shape does, so a poll keeps the tiles.
#[derive(Debug, Clone, PartialEq)]
enum Phase {
    Loading,
    Failed(api::Err),
    /// No camera to watch; `true`: the user is an administrator.
    Empty(bool),
    Grid,
}

fn visible() -> bool {
    web_sys::window().and_then(|w| w.document()).map(|d| d.visibility_state() == web_sys::VisibilityState::Visible).unwrap_or(true)
}

fn revoke(url: &str) {
    let _ = web_sys::Url::revoke_object_url(url);
}

/// The camera's still as an object URL, already decoded (`None`: it could not be had).
async fn still(id: u64) -> Option<String> {
    let url = api::sv_blob_url(&format!("/cameras/{id}/snapshot.jpg")).await.ok()?;
    let Ok(img) = web_sys::HtmlImageElement::new() else {
        revoke(&url);
        return None;
    };
    img.set_src(&url);
    if JsFuture::from(img.decode()).await.is_err() {
        revoke(&url);
        return None;
    }
    Some(url)
}

#[component]
pub fn LiveSection() -> impl IntoView {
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
    poll(Duration::from_secs(10), move || load(true));
    // the list carries the asking user's rights (all of them for administrators)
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
                }
            })
            .collect::<Vec<_>>()
    });
    let ids = Memo::new(move |_| rows.with(|r| r.iter().map(|r| r.id).collect::<Vec<_>>()));
    let phase = Memo::new(move |_| match (list.get(), admin.get()) {
        (None, _) | (_, None) => Phase::Loading,
        (Some(Err(e)), _) => Phase::Failed(e),
        (Some(Ok(_)), Some(a)) if ids.with(Vec::is_empty) => Phase::Empty(a),
        _ => Phase::Grid,
    });
    move || match phase.get() {
        Phase::Loading => loading(),
        Phase::Failed(e) => err_note(&e, Some(Callback::new(move |_| load(false)))),
        Phase::Empty(true) => view! {
            <div class="sv-empty">
                <p class="sv-empty-title">{t("live.empty.admin")}</p>
                <p class="sv-empty-text">{t("live.empty.admin.text")}</p>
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
        Phase::Grid => view! {
            <p class="sv-lead sv-live-note">{t("live.note")}</p>
            <ul class="sv-tiles">
                <For each=move || ids.get() key=|id| *id let:id>
                    <Tile id=id rows=rows/>
                </For>
            </ul>
        }
        .into_any(),
    }
}

/// One camera: its still, name and health; the whole tile opens the camera's page.
#[component]
fn Tile(id: u64, rows: Memo<Vec<TileRow>>) -> impl IntoView {
    let row = Memo::new(move |_| rows.with(|rs| rs.iter().find(|r| r.id == id).cloned()));
    let enabled = Memo::new(move |_| row.with(|r| r.as_ref().is_some_and(|r| r.enabled)));
    let shown: RwSignal<Option<String>> = RwSignal::new(None);
    let failed = RwSignal::new(false);
    let busy = RwSignal::new(false);
    let fetch = move || {
        // a disabled camera is not contacted; never two requests to the same camera
        if busy.get_untracked() || !enabled.get_untracked() {
            return;
        }
        busy.set(true);
        leptos::task::spawn_local(async move {
            match still(id).await {
                Some(url) => {
                    let old = shown.try_get_untracked().flatten();
                    match shown.try_set(Some(url)) {
                        // the tile is gone
                        Some(Some(url)) => revoke(&url),
                        _ => {
                            if let Some(o) = old {
                                revoke(&o);
                            }
                            failed.try_set(false);
                        }
                    }
                }
                None => {
                    failed.try_set(true);
                }
            }
            busy.try_set(false);
        });
    };
    fetch();
    poll(STILL_EVERY, fetch);
    // back to the tab: a fresh still at once, not one up to 5 s old
    let back = window_event_listener(leptos::ev::visibilitychange, move |_| {
        if visible() {
            fetch()
        }
    });
    on_cleanup(move || {
        back.remove();
        if let Some(u) = shown.try_get_untracked().flatten() {
            revoke(&u);
        }
    });
    let href = camera_href(id);
    let to = href.clone();
    let name = move || row.with(|r| r.as_ref().map(|r| r.name.clone()).unwrap_or_default());
    view! {
        <li class="sv-tile">
            <a
                class="sv-tile-link"
                href=href
                on:click=move |ev: leptos::ev::MouseEvent| {
                    if !(ev.ctrl_key() || ev.meta_key() || ev.shift_key()) {
                        ev.prevent_default();
                        crate::navigate(&to);
                    }
                }
            >
                <div class="sv-tile-frame" aria-busy=move || (enabled.get() && !failed.get() && shown.with(Option::is_none)).then_some("true")>
                    <Show when=move || enabled.get() && !failed.get() && shown.with(Option::is_some)>
                        <img class="sv-tile-img" src=move || shown.get().unwrap_or_default() alt=move || tf("cam.snapshot", &[("name", &name())])/>
                    </Show>
                    <Show when=move || !enabled.get()>
                        <span class="sv-tile-ph">{t("state.disabled")}</span>
                    </Show>
                    <Show when=move || enabled.get() && failed.get()>
                        <span class="sv-tile-ph">{t("live.unavailable")}</span>
                    </Show>
                </div>
                <div class="sv-tile-foot">
                    <span class="sv-tile-name">{name}</span>
                    {move || row.get().map(|r| if r.connecting { connecting_badge() } else { health_badge(r.level).into_any() })}
                </div>
            </a>
        </li>
    }
}

/// Timeline and Events until the next version: what comes, not "no cameras".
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
