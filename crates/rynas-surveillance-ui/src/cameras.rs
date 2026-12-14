//! The Cameras section (`/surveillance/cameras`): the list with each camera's health colour
//! and event state, the empty state, and the routes to the add wizard (`…/cameras/add`) and a
//! camera's page (`…/cameras/<id>`). Shared pieces of the section's views live here too:
//! the health badge, the error note, polling and the names of drivers and event kinds.

use std::collections::HashMap;
use std::time::Duration;

use leptos::prelude::*;
use rynas_api_types::surveillance::{
    CameraErrorCode, CameraHealth, CameraList, CameraState, EventDriver, EventKind, EventSourceChoice, HealthLevel, HealthList,
};

use crate::api;
use crate::i18n::{ago, t, tf, when};

/// Where the list is.
pub const LIST: &str = "/surveillance/cameras";

/// What the Cameras section shows for a page address.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Route {
    List,
    Add,
    Camera(u64),
}

impl Route {
    pub fn of_path(path: &str) -> Route {
        let path = path.split(['?', '#']).next().unwrap_or(path);
        let rest = path.strip_prefix(LIST).unwrap_or("").trim_matches('/');
        match rest {
            "" => Route::List,
            "add" => Route::Add,
            r => r.split('/').next().and_then(|id| id.parse().ok()).map(Route::Camera).unwrap_or(Route::List),
        }
    }
}

/// The address of camera `id`'s page.
pub fn camera_href(id: u64) -> String {
    format!("{LIST}/{id}")
}

#[component]
pub fn CamerasSection() -> impl IntoView {
    let route = Memo::new(move |_| Route::of_path(&crate::page_path().get()));
    move || match route.get() {
        Route::List => view! { <CameraListView/> }.into_any(),
        Route::Add => view! { <crate::wizard::AddWizard/> }.into_any(),
        Route::Camera(id) => view! { <crate::camera_page::CameraPage id=id/> }.into_any(),
    }
}

// --- shared pieces ------------------------------------------------------------------------------

/// A link inside Surveillance that does not load the page again.
pub fn link(href: String, class: &'static str, text: impl IntoView + 'static) -> impl IntoView {
    let to = href.clone();
    view! {
        <a
            class=class
            href=href
            on:click=move |ev: leptos::ev::MouseEvent| {
                if !(ev.ctrl_key() || ev.meta_key() || ev.shift_key()) {
                    ev.prevent_default();
                    crate::navigate(&to);
                }
            }
        >
            {text}
        </a>
    }
}

/// Calls `tick` every `every` while the tab is visible, until the view goes away.
pub fn poll(every: Duration, tick: impl Fn() + 'static) {
    let visible = || web_sys::window().and_then(|w| w.document()).map(|d| d.visibility_state() == web_sys::VisibilityState::Visible).unwrap_or(true);
    if let Ok(h) = set_interval_with_handle(
        move || {
            if visible() {
                tick()
            }
        },
        every,
    ) {
        on_cleanup(move || h.clear());
    }
}

/// The health colour as a badge: shape, word and colour (never colour alone).
pub fn health_badge(level: HealthLevel) -> impl IntoView {
    let (class, mark, key) = match level {
        HealthLevel::Off => ("sv-health sv-h-off", "○", "health.off"),
        HealthLevel::Ok => ("sv-health sv-h-ok", "●", "health.ok"),
        HealthLevel::Warning => ("sv-health sv-h-warn", "▲", "health.warning"),
        HealthLevel::Error => ("sv-health sv-h-err", "✕", "health.error"),
    };
    view! {
        <span class=class>
            <span class="sv-health-mark" aria-hidden="true">{mark}</span>
            {t(key)}
        </span>
    }
}

/// How long after adding a camera a missing password counts as "not delivered yet": the plugin
/// may try the camera a moment before rynasd hands it the credentials.
pub const SETTLE_MS: f64 = 15_000.0;

/// The camera has no first result yet (or is waiting for the credentials just saved): shown as
/// neutral "Connecting", never as an error.
pub fn settling(h: &CameraHealth, settle_until: f64) -> bool {
    if h.connected || h.state == CameraState::Disabled {
        return false;
    }
    match &h.last_error {
        None => true,
        Some(e) => e.code == CameraErrorCode::NoCredentials && js_sys::Date::now() < settle_until,
    }
}

/// The health badge, or a neutral "Connecting…" while [`settling`].
pub fn health_view(h: &CameraHealth, settle_until: f64) -> AnyView {
    if settling(h, settle_until) { connecting_badge() } else { health_badge(h.level).into_any() }
}

/// The neutral "Connecting…" badge of a camera with no first result yet.
pub fn connecting_badge() -> AnyView {
    view! {
        <span class="sv-health sv-h-off">
            <span class="sv-health-mark" aria-hidden="true">"◌"</span>
            {t("health.connecting")}
        </span>
    }
    .into_any()
}

/// The server's own English detail, folded away under "Technical details": the translated
/// text above it is what people read.
pub fn tech_details(detail: String) -> Option<AnyView> {
    (!detail.trim().is_empty()).then(|| {
        view! {
            <details class="sv-tech">
                <summary>{t("tech.details")}</summary>
                <p class="sv-detail" lang="en">{detail}</p>
            </details>
        }
        .into_any()
    })
}

/// A failed request: the translated text, the server's English detail folded away, and Try again.
pub fn err_note(e: &api::Err, retry: Option<Callback<()>>) -> AnyView {
    view! {
        <div class="sv-error" role="alert">
            <p class="sv-error-text">{t(e.key())}</p>
            {tech_details(e.message.clone())}
            {retry.map(|r| view! { <button type="button" class="sv-button" on:click=move |_| r.run(())>{t("retry")}</button> })}
        </div>
    }
    .into_any()
}

/// A loading line inside the card it stands for.
pub fn loading() -> AnyView {
    view! { <p class="sv-note sv-loading" role="status">{t("loading")}</p> }.into_any()
}

pub fn state_key(s: CameraState) -> &'static str {
    match s {
        CameraState::Disabled => "state.disabled",
        CameraState::Connecting => "state.connecting",
        CameraState::Online => "state.online",
        CameraState::Offline => "state.offline",
    }
}

pub fn driver_key(d: EventDriver) -> &'static str {
    match d {
        EventDriver::Auto => "drv.auto",
        EventDriver::Isapi => "drv.isapi",
        EventDriver::OnvifPull => "drv.onvif_pull",
        EventDriver::OnvifPush => "drv.onvif_push",
        EventDriver::HttpPush => "drv.http_push",
        EventDriver::FoscamPoll => "drv.foscam_poll",
        EventDriver::NasMotion => "drv.nas_motion",
        EventDriver::None => "drv.none",
    }
}

pub fn choice_key(c: EventSourceChoice) -> &'static str {
    match c {
        EventSourceChoice::Auto => "src.auto",
        EventSourceChoice::VendorStream => "src.vendor_stream",
        EventSourceChoice::OnvifPullpoint => "src.onvif_pullpoint",
        EventSourceChoice::Push => "src.push",
        EventSourceChoice::Polling => "src.polling",
        EventSourceChoice::NasMotion => "src.nas_motion",
        EventSourceChoice::None => "src.none",
    }
}

pub fn kind_key(k: EventKind) -> &'static str {
    match k {
        EventKind::Motion => "kind.motion",
        EventKind::Pir => "kind.pir",
        EventKind::Line => "kind.line",
        EventKind::Field => "kind.field",
        EventKind::Tamper => "kind.tamper",
        EventKind::Io => "kind.io",
        EventKind::VideoLoss => "kind.video_loss",
        EventKind::Other => "kind.other",
    }
}

pub fn cam_err_key(c: CameraErrorCode) -> &'static str {
    match c {
        CameraErrorCode::Unreachable => "camerr.unreachable",
        CameraErrorCode::Timeout => "camerr.timeout",
        CameraErrorCode::BadCredentials => "camerr.bad_credentials",
        CameraErrorCode::LockedOut => "camerr.locked_out",
        CameraErrorCode::CertificateChanged => "camerr.certificate_changed",
        CameraErrorCode::NoCredentials => "camerr.no_credentials",
        CameraErrorCode::Unsupported => "camerr.unsupported",
        CameraErrorCode::Protocol => "camerr.protocol",
    }
}

/// An event within this counts as "events arriving".
const RECENT_MS: f64 = 3_600_000.0;

/// The one-line event state of a camera ("Events arriving · last event 5 minutes ago").
pub fn events_line(enabled: bool, h: Option<&CameraHealth>, settle_until: f64) -> String {
    if !enabled {
        return t("cams.events.disabled").to_string();
    }
    let Some(h) = h else { return String::new() };
    if settling(h, settle_until) {
        return t("cams.events.connecting").to_string();
    }
    // "arriving" only once events did arrive lately; a live source without them is listening
    let recent = h.last_event_ms.is_some_and(|ms| js_sys::Date::now() - (ms as f64) < RECENT_MS);
    let first = match (h.events_arriving, recent) {
        (true, true) => t("cams.events.arriving"),
        (true, false) => t("cams.events.listening"),
        (false, _) => t("cams.events.not_arriving"),
    };
    let last = match h.last_event_ms {
        Some(ms) => tf("cams.events.last", &[("time", &ago(ms))]),
        None => t("cams.events.none_yet").to_string(),
    };
    tf("cams.events.join", &[("a", first), ("b", &last)])
}

// --- the list -----------------------------------------------------------------------------------

/// One row as shown: rebuilt only when something in it changed.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct Row {
    id: u64,
    name: String,
    what: String,
    level: HealthLevel,
    /// No first result yet: a neutral badge instead of the level.
    connecting: bool,
    state: &'static str,
    events: String,
    last_title: Option<String>,
}

#[component]
fn CameraListView() -> impl IntoView {
    let admin = RwSignal::new(false);
    leptos::task::spawn_local(async move {
        if let Ok((_, a)) = api::session(false).await {
            admin.set(a);
        }
    });
    let list: RwSignal<Option<Result<CameraList, api::Err>>> = RwSignal::new(None);
    let health: RwSignal<HashMap<u64, CameraHealth>> = RwSignal::new(HashMap::new());
    let load = move |quiet: bool| {
        if !quiet {
            list.set(None);
        }
        leptos::task::spawn_local(async move {
            let r = api::sv_get::<CameraList>("/cameras").await;
            // a poll that fails keeps what is shown, unless nothing is
            if (r.is_ok() || !quiet || !matches!(list.get_untracked(), Some(Ok(_)))) && list.get_untracked().as_ref() != Some(&r) {
                list.set(Some(r));
            }
            if let Ok(h) = api::sv_get::<HealthList>("/status/cameras").await {
                let m: HashMap<u64, CameraHealth> = h.cameras.into_iter().map(|c| (c.camera_id, c)).collect();
                if health.get_untracked() != m {
                    health.set(m);
                }
            }
        });
    };
    load(false);
    poll(Duration::from_secs(10), move || load(true));
    let rows = Memo::new(move |_| {
        let Some(Ok(l)) = list.get() else { return Vec::new() };
        let hs = health.get();
        l.cameras
            .iter()
            .map(|c| {
                let h = hs.get(&c.id);
                let what = [c.vendor.as_str(), c.model.as_str()].into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join(" ");
                Row {
                    id: c.id,
                    name: c.name.clone(),
                    what,
                    level: h.map(|h| h.level).unwrap_or(c.level),
                    connecting: h.is_some_and(|h| settling(h, 0.0)),
                    state: state_key(h.map(|h| h.state).unwrap_or(c.state)),
                    events: events_line(c.enabled, h, 0.0),
                    last_title: h.and_then(|h| h.last_event_ms).map(when),
                }
            })
            .collect::<Vec<_>>()
    });
    view! {
        <div class="sv-head">
            <p class="sv-lead">{t("cams.lead")}</p>
            <Show when=move || admin.get()>
                <button type="button" class="sv-button sv-primary" on:click=move |_| crate::navigate(&format!("{LIST}/add"))>
                    {t("cams.add")}
                </button>
            </Show>
        </div>
        {move || match list.get() {
            None => loading(),
            Some(Err(e)) => err_note(&e, Some(Callback::new(move |_| load(false)))),
            Some(Ok(l)) if l.cameras.is_empty() => view! {
                <div class="sv-empty">
                    <p class="sv-empty-title">{t("empty.title")}</p>
                    <p class="sv-empty-text">{move || if admin.get() { t("cams.empty.admin") } else { t("cams.empty.user") }}</p>
                </div>
            }
            .into_any(),
            Some(Ok(_)) => view! {
                <ul class="sv-cams">
                    <For each=move || rows.get() key=|r| r.clone() let:r>
                        <li class="sv-cam">
                            <div class="sv-cam-top">
                                {link(camera_href(r.id), "sv-cam-name", r.name.clone())}
                                {if r.connecting { connecting_badge() } else { health_badge(r.level).into_any() }}
                            </div>
                            <p class="sv-cam-meta">
                                {(!r.what.is_empty()).then(|| view! { <span>{r.what.clone()}</span> })}
                                <span>{t(r.state)}</span>
                            </p>
                            <p class="sv-cam-events" title=r.last_title.clone()>{r.events.clone()}</p>
                        </li>
                    </For>
                </ul>
            }
            .into_any(),
        }}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn routes_of_paths() {
        assert_eq!(Route::of_path("/surveillance/cameras"), Route::List);
        assert_eq!(Route::of_path("/surveillance/cameras/"), Route::List);
        assert_eq!(Route::of_path("/surveillance/cameras/add"), Route::Add);
        assert_eq!(Route::of_path("/surveillance/cameras/12?x=1"), Route::Camera(12));
        assert_eq!(Route::of_path("/surveillance/cameras/nope"), Route::List);
        assert_eq!(Route::of_path(&camera_href(3)), Route::Camera(3));
    }
}
