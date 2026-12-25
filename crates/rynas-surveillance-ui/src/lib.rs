//! The interface of the rynas Surveillance plugin (`docs/surveillance/`): a Leptos app the
//! `<rynas-surveillance>` element (`rynas-surveillance.js`) mounts into itself. The rynas shell
//! shows it at `/surveillance` as a page of its own and handles the session; this bundle lives
//! in the plugin's package, so the shell's wasm carries none of it.
//!
//! The rail with its sections: Live (video, V3), Timeline and Events (one screen of recorded
//! footage, V4), Alerts (history, snoozes and rules, V5), Cameras and Settings.

pub mod android_app;
pub mod api;
pub mod camera_page;
pub mod cameras;
pub mod i18n;
pub mod live;
pub mod wizard;
// V2: recordings (work package U)
pub mod events;
pub mod storage;
// V3: live video (work package U)
pub mod player;
// V4: timeline and playback (work package U)
pub mod calendar;
pub mod export;
pub mod lanes;
pub mod playback;
pub mod scrub;
pub mod shortcuts;
pub mod timeline;
pub mod zone;
// V5: events, alerts, integrations (work package U)
pub mod alerts;
pub mod counts;
pub mod integrations;

use leptos::prelude::*;
use rynas_api_types::surveillance::SurveillanceStatus;
use wasm_bindgen::prelude::*;

use crate::i18n::t;

/// A mounted interface; dropping it (or `free()` from JavaScript) takes it out of the page.
#[wasm_bindgen]
pub struct App {
    _handle: Box<dyn std::any::Any>,
}

/// Mounts the interface into `host` (the `<rynas-surveillance>` element).
#[wasm_bindgen]
pub fn mount(host: web_sys::HtmlElement) -> App {
    console_error_panic_hook::set_once();
    let handle = leptos::mount::mount_to(host, Root);
    App { _handle: Box::new(handle) }
}

/// The sections of the left rail.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Section {
    Live,
    Timeline,
    Events,
    /// V5: the alert history, snoozes and rules.
    Alerts,
    Cameras,
    Settings,
}

impl Section {
    pub const ALL: [Section; 6] = [Section::Live, Section::Timeline, Section::Events, Section::Alerts, Section::Cameras, Section::Settings];

    pub fn slug(self) -> &'static str {
        match self {
            Section::Live => "",
            Section::Timeline => "timeline",
            Section::Events => "events",
            Section::Alerts => "alerts",
            Section::Cameras => "cameras",
            Section::Settings => "settings",
        }
    }

    fn key(self) -> &'static str {
        match self {
            Section::Live => "nav.live",
            Section::Timeline => "nav.timeline",
            Section::Events => "nav.events",
            Section::Alerts => "nav.alerts",
            Section::Cameras => "nav.cameras",
            Section::Settings => "nav.settings",
        }
    }

    /// The section of a page address (`/surveillance/<slug>/…`).
    pub fn of_path(path: &str) -> Section {
        let path = path.split(['?', '#']).next().unwrap_or(path);
        let rest = path.strip_prefix("/surveillance").unwrap_or("").trim_start_matches('/');
        let first = rest.split('/').next().unwrap_or("");
        Section::ALL.into_iter().find(|s| !s.slug().is_empty() && s.slug() == first).unwrap_or(Section::Live)
    }

    pub fn href(self) -> String {
        if self.slug().is_empty() { "/surveillance".into() } else { format!("/surveillance/{}", self.slug()) }
    }
}

fn pathname() -> String {
    web_sys::window().and_then(|w| w.location().pathname().ok()).unwrap_or_default()
}

/// Goes to `href` inside Surveillance without loading the page again.
fn go(href: &str, section: RwSignal<Section>) {
    if let Some(h) = web_sys::window().and_then(|w| w.history().ok()) {
        let _ = h.push_state_with_url(&JsValue::NULL, "", Some(href));
    }
    page_path().set(href.to_string());
    let to = Section::of_path(href);
    if section.get_untracked() != to {
        section.set(to);
    }
}

thread_local! {
    // reference-counted, not owned by whichever view read it first (that owner goes away)
    static PAGE_PATH: ArcRwSignal<String> = ArcRwSignal::new(pathname());
}

/// The page address inside Surveillance (`/surveillance/cameras/3`), following the rail, the
/// sections' own links and the back and forward buttons.
pub fn page_path() -> ArcRwSignal<String> {
    PAGE_PATH.with(|p| p.clone())
}

/// Goes to `href` inside Surveillance from a section's own view (a camera, the add wizard):
/// a history entry, then the same path as the back button.
pub fn navigate(href: &str) {
    let Some(w) = web_sys::window() else { return };
    if let Ok(h) = w.history() {
        let _ = h.push_state_with_url(&JsValue::NULL, "", Some(href));
    }
    if let Ok(e) = web_sys::PopStateEvent::new("popstate") {
        let _ = w.dispatch_event(&e);
    }
    if let Some(m) = w.document().and_then(|d| d.query_selector(".sv-main").ok().flatten()) {
        m.set_scroll_top(0);
    }
}

/// What the daemon said about itself.
#[derive(Clone, PartialEq)]
enum Status {
    Loading,
    Ready(SurveillanceStatus),
    Failed(api::Fail),
}

#[component]
fn Root() -> impl IntoView {
    // left on a camera and opened again from the shell: the address counts, not the last page
    page_path().set(pathname());
    let section = RwSignal::new(Section::of_path(&pathname()));
    // back and forward buttons
    let listener = window_event_listener(leptos::ev::popstate, move |_| {
        page_path().set(pathname());
        let s = Section::of_path(&pathname());
        if section.get_untracked() != s {
            section.set(s);
        }
    });
    on_cleanup(move || listener.remove());
    let status = RwSignal::new(Status::Loading);
    let load = move || {
        status.set(Status::Loading);
        leptos::task::spawn_local(async move {
            status.set(match api::get::<SurveillanceStatus>("/status").await {
                Ok(s) => Status::Ready(s),
                Err(e) => Status::Failed(e),
            });
        });
    };
    load();
    view! {
        <div class="sv-app">
            <nav class="sv-rail" aria-label=move || t("title")>
                // back to the NAS's management pages: said in words, not only the name
                <a class="sv-back" href="/"><span aria-hidden="true">"← "</span>{move || t("back")}</a>
                {Section::ALL
                    .into_iter()
                    .map(|s| {
                        let href = s.href();
                        let href2 = href.clone();
                        view! {
                            <a
                                class="sv-rail-item"
                                class:active=move || section.get() == s
                                aria-current=move || (section.get() == s).then_some("page")
                                href=href
                                on:click=move |ev: leptos::ev::MouseEvent| {
                                    if !(ev.ctrl_key() || ev.meta_key() || ev.shift_key()) {
                                        ev.prevent_default();
                                        go(&href2, section);
                                    }
                                }
                            >
                                {move || t(s.key())}
                            </a>
                        }
                    })
                    .collect_view()}
                // V6: where to get the phone app
                <android_app::AndroidAppButton/>
            </nav>
            <main class="sv-main">
                // a camera's page and the add wizard carry their own title under the back link
                // so does the Live section's single view (V3)
                <Show when=move || {
                    let p = page_path().get();
                    match section.get() {
                        Section::Cameras => cameras::Route::of_path(&p) == cameras::Route::List,
                        Section::Live => live::single_of_path(&p).is_none(),
                        _ => true,
                    }
                }>
                    <h1 class="sv-title">{move || t(section.get().key())}</h1>
                </Show>
                {move || match status.get() {
                    Status::Loading => view! { <p class="sv-note sv-loading" role="status">{t("loading")}</p> }.into_any(),
                    Status::Failed(api::Fail::Missing) => view! { <p class="sv-note" role="alert">{t("missing")}</p> }.into_any(),
                    // the shell shows its sign-in
                    Status::Failed(api::Fail::Unauth) => ().into_any(),
                    Status::Failed(_) => view! {
                        <div class="sv-note" role="alert">
                            <p>{t("error")}</p>
                            <button type="button" class="sv-button" on:click=move |_| load()>{t("retry")}</button>
                        </div>
                    }
                    .into_any(),
                    Status::Ready(_) if section.get() == Section::Cameras => view! { <cameras::CamerasSection/> }.into_any(),
                    Status::Ready(_) if section.get() == Section::Settings => view! { <camera_page::SettingsSection/> }.into_any(),
                    // V5: alert history, snoozes, rules
                    Status::Ready(_) if section.get() == Section::Alerts => view! { <alerts::AlertsSection/> }.into_any(),
                    // the live video (V3)
                    Status::Ready(_) if section.get() == Section::Live => view! { <live::LiveSection/> }.into_any(),
                    // the recordings: one screen, the list in front from the rail's Events (V4)
                    Status::Ready(_) if section.get() == Section::Events => view! { <timeline::TimelineSection list=true/> }.into_any(),
                    Status::Ready(_) => view! { <timeline::TimelineSection list=false/> }.into_any(),
                }}
            </main>
        </div>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sections_of_paths() {
        assert_eq!(Section::of_path("/surveillance"), Section::Live);
        assert_eq!(Section::of_path("/surveillance/"), Section::Live);
        assert_eq!(Section::of_path("/surveillance/timeline?day=2026-12-13"), Section::Timeline);
        assert_eq!(Section::of_path("/surveillance/events/12"), Section::Events);
        assert_eq!(Section::of_path("/surveillance/cameras"), Section::Cameras);
        assert_eq!(Section::of_path(alerts::ALERTS), Section::Alerts);
        assert_eq!(Section::of_path("/surveillance/settings#x"), Section::Settings);
        assert_eq!(Section::of_path("/surveillance/nope"), Section::Live);
        for s in Section::ALL {
            assert_eq!(Section::of_path(&s.href()), s);
        }
        assert_eq!(Section::Live.href(), "/surveillance");
    }
}
