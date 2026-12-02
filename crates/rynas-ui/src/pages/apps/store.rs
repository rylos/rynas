//! rynas's optional plugins installed from the interface (`/api/v1/plugin-store`): the Photos
//! card of the Plugins section (what it does, Install, then Open and Remove) and the
//! dashboard's one-time tip that points to it. Administrators only.

use leptos::prelude::*;
use leptos::task::spawn_local;
use rynas_api_types::plugins::{PluginOffer, PluginStore};

use crate::api;
use crate::form::{form_error, spinner};
use crate::i18n::{t, tr};
use crate::icons::{self, Icon};
use crate::prefs::{storage_get, storage_set};
use crate::tasks::TaskRun;
use crate::ui::{self, Remote, Tone, WidgetHead};

const STORE: &str = "/api/v1/plugin-store";
/// The dashboard tip was closed (this browser).
const TIP_KEY: &str = "rynas.tip.photos";

fn photos(s: &PluginStore) -> Option<PluginOffer> {
    s.plugins.iter().find(|p| p.id == "photos").cloned()
}

/// The Photos card of the Plugins section.
#[component]
pub fn PhotosCard() -> impl IntoView {
    let store = Remote::<PluginStore>::new(STORE);
    let offer = move || store.data.with(|s| s.as_ref().and_then(photos));
    let started = RwSignal::new(None::<String>);
    let busy = RwSignal::new(false);
    let error = RwSignal::new(None::<String>);
    let asking = RwSignal::new(false);
    let task = move || started.get().or_else(|| offer().and_then(|o| o.task_id));
    let run = move |op: &'static str| {
        busy.set(true);
        error.set(None);
        spawn_local(async move {
            let r = api::start_task(&format!("{STORE}/photos/{op}"), None).await;
            let _ = busy.try_set(false);
            let _ = asking.try_set(false);
            match r {
                Ok(id) => {
                    let _ = started.try_set(Some(id));
                }
                Err(e) => {
                    let _ = error.try_set(Some(e.text()));
                }
            }
        });
    };
    let done = Callback::new(move |_| {
        started.set(None);
        store.reload();
    });
    // the menu follows the plugin as soon as the list says so
    Effect::new(move |_| {
        if let Some(o) = offer() {
            crate::sections::photos_seen(o.installed);
        }
    });
    let body = move || {
        if let Some(id) = task() {
            return view! { <TaskRun id=id on_done=done /> }.into_any();
        }
        let Some(o) = offer() else {
            return ui::loading(store.err.into(), store.retry(), 3);
        };
        if o.installed {
            return view! {
                {form_error(error)}
                <div class="sec-actions">
                    {ui::status(Tone::Ok, t("apps.plg.ready").to_string())}
                    <button type="button" class="btn ghost" disabled=move || busy.get() on:click=move |_| asking.set(true)>
                        <Icon icon=icons::TRASH_2 size=16 />{tr("plg.photos.remove")}
                    </button>
                    <a class="btn primary" href="/photos"><Icon icon=icons::IMAGES size=16 />{tr("plg.photos.open")}</a>
                </div>
            }
            .into_any();
        }
        if let Some(b) = o.blocked.as_deref() {
            let key = if b == "arch" { "plg.blocked_arch" } else { "plg.blocked_apt" };
            return ui::note(Tone::Info, icons::INFO, ui::text(t(key).to_string()));
        }
        view! {
            <ul class="dk-steps small muted">
                <li>{tr("plg.photos.p1")}</li>
                <li>{tr("plg.photos.p2")}</li>
                <li>{tr("plg.photos.p3")}</li>
            </ul>
            {form_error(error)}
            <div class="sec-actions">
                <button type="button" class="btn primary" disabled=move || busy.get() on:click=move |_| run("install")>
                    {spinner(busy)}<Icon icon=icons::DOWNLOAD size=16 />{tr("plg.install")}
                </button>
            </div>
        }
        .into_any()
    };
    view! {
        <section class="card widget w-12 plg-offer" id="plugin-photos">
            <WidgetHead icon=icons::IMAGES title="plg.photos.title" />
            <p class="muted">{tr("plg.photos.text")}</p>
            {body}
            {move || asking.get().then(|| ui::confirm(ui::Confirm::new(
                t("plg.photos.remove_q").to_string(),
                t("plg.photos.remove_text").to_string(),
                "plg.photos.remove",
                true,
                Callback::new(move |_| run("remove")),
                Callback::new(move |_| asking.set(false)),
            )))}
        </section>
    }
    .into_any()
}

/// The dashboard's tip: Photos can be installed. Administrators, until closed in this browser.
#[component]
pub fn PhotosTip() -> impl IntoView {
    let closed = RwSignal::new(storage_get(TIP_KEY).is_some());
    if closed.get_untracked() || !crate::shell::is_admin() {
        return ().into_any();
    }
    let store = Remote::<PluginStore>::new(STORE);
    let show = move || !closed.get() && store.data.with(|s| s.as_ref().and_then(photos).is_some_and(|o| !o.installed && o.blocked.is_none()));
    view! {
        <Show when=show>
            <section class="card plg-tip" aria-labelledby="plg-tip-title">
                <span class="plg-tip-icon"><Icon icon=icons::IMAGES size=22 /></span>
                <div class="plg-tip-text">
                    <h2 id="plg-tip-title"><span class="chip accent2"><Icon icon=icons::SPARKLES size=12 />{tr("plg.tip.new")}</span>{tr("plg.photos.title")}</h2>
                    <p class="muted small">{tr("plg.tip.text")}</p>
                </div>
                <a class="btn primary sm" href="/plugins">{tr("plg.tip.go")}</a>
                <button type="button" class="icon-btn sm" aria-label=tr("close") title=tr("close") on:click=move |_| {
                    storage_set(TIP_KEY, "1");
                    closed.set(true);
                }>
                    <Icon icon=icons::X size=16 />
                </button>
            </section>
        </Show>
    }
    .into_any()
}
