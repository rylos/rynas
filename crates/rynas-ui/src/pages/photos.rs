//! Photos (the optional plugin, `docs/photos/03-ui.md`): its interface is a module of the
//! plugin's own package (`GET /api/v1/plugins` gives its URL, rynas-web serves it at
//! `/plugin-ui/photos/`), which defines `<rynas-photos>`; this page adds that module once and
//! shows the element. `/photos…` is a page of its own, without the shell's bars (the address
//! given to family members); the session stays the shell's: the element tells it with the
//! window event `rynas-photos:unauth` when it is over. Its rail's "Android app" asks with
//! `rynas-photos:android-app` for the shell's dialog with the RyNAS Photos app.

use std::cell::Cell;

use leptos::prelude::*;
use rynas_api_types::plugins::PluginList;
use wasm_bindgen::JsCast;
use wasm_bindgen::closure::Closure;

use crate::i18n::t;
use crate::ui::Skeleton;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Load {
    Idle,
    Loading,
    Ready,
    Missing,
    Failed,
}

thread_local! {
    /// The module's state for the life of the page (it is added once).
    static LOAD: Cell<Option<RwSignal<Load>>> = const { Cell::new(None) };
}

/// The state, made under the app's root owner (a page's owner goes when the page is left).
fn load_state() -> RwSignal<Load> {
    LOAD.with(|c| match c.get() {
        Some(s) => s,
        None => {
            let mut owner = Owner::current().expect("the photos page needs a reactive owner");
            while let Some(p) = owner.parent() {
                owner = p;
            }
            let s = owner.with(|| RwSignal::new(Load::Idle));
            c.set(Some(s));
            // the element says when the session is over
            let _ = window_event_listener_untyped("rynas-photos:unauth", |_| crate::auth::session_lost());
            s
        }
    })
}

/// Adds the module `src` (once).
fn add_script(state: RwSignal<Load>, src: &str) {
    let doc = document();
    if let Some(old) = doc.query_selector("script[data-rynas-photos]").ok().flatten() {
        old.remove();
    }
    let Ok(script) = doc.create_element("script") else {
        state.set(Load::Failed);
        return;
    };
    let _ = script.set_attribute("type", "module");
    let _ = script.set_attribute("src", src);
    let _ = script.set_attribute("data-rynas-photos", "");
    let ok = Closure::<dyn Fn()>::new(move || state.set(Load::Ready));
    let err = Closure::<dyn Fn()>::new(move || state.set(Load::Failed));
    let _ = script.add_event_listener_with_callback("load", ok.as_ref().unchecked_ref());
    let _ = script.add_event_listener_with_callback("error", err.as_ref().unchecked_ref());
    ok.forget();
    err.forget();
    if let Some(head) = doc.head() {
        let _ = head.append_child(&script);
    }
}

/// Finds the module's URL and adds it, unless it is already there or on its way.
fn load(state: RwSignal<Load>) {
    if matches!(state.get_untracked(), Load::Loading | Load::Ready) {
        return;
    }
    state.set(Load::Loading);
    leptos::task::spawn_local(async move {
        match crate::api::get::<PluginList>("/api/v1/plugins").await {
            Ok(l) => match l.plugins.into_iter().find(|p| p.id == rynas_api_types::photos::PLUGIN_ID).and_then(|p| p.ui) {
                Some(src) => add_script(state, &src),
                None => state.set(Load::Missing),
            },
            Err(_) => state.set(Load::Failed),
        }
    });
}

#[component]
pub fn Photos() -> impl IntoView {
    let state = load_state();
    load(state);
    // Photos asks for the Android app dialog (its rail's "Android app") with this event
    let app_open = RwSignal::new(false);
    let listener = window_event_listener_untyped("rynas-photos:android-app", move |_| app_open.set(true));
    on_cleanup(move || listener.remove());
    view! {
        <div class="photos-page">
            <Show when=move || matches!(state.get(), Load::Idle | Load::Loading)>
                <div class="card photos-wait" aria-label=move || t("photos.loading")><Skeleton lines=6 /></div>
            </Show>
            <Show when=move || state.get() == Load::Missing>
                <div class="card photos-wait">
                    <p>{move || t("photos.missing")}</p>
                    <a href="/">{move || t("photos.back")}</a>
                </div>
            </Show>
            <Show when=move || state.get() == Load::Failed>
                <div class="card photos-wait">
                    <crate::ui::ErrorBox code=Signal::derive(|| "network".to_string()) on_retry=Callback::new(move |_| { let _ = window().location().reload(); }) />
                </div>
            </Show>
            <rynas-photos class=move || if state.get() == Load::Ready { "photos-app" } else { "photos-app photos-hidden" } aria-label=move || t("nav.photos")></rynas-photos>
            <Show when=move || app_open.get()>
                <crate::android_app::AndroidAppDialog photos_only=true on_close=Callback::new(move |_| app_open.set(false)) />
            </Show>
        </div>
    }
}
