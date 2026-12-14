//! rynas's optional plugins installed from the interface (`/api/v1/plugin-store`): the Photos and Surveillance
//! cards of the Plugins section (what each does, Install, then Open and Remove; the dashboard's
//! tip that points to Photos is in [`crate::news::TIPS`]). Administrators only.

use leptos::prelude::*;
use leptos::task::spawn_local;
use rynas_api_types::plugins::PluginStore;

use crate::api;
use crate::form::{form_error, spinner};
use crate::i18n::{t, tr};
use crate::icons::{self, Icon};
use crate::tasks::TaskRun;
use crate::ui::{self, Remote, Tone, WidgetHead};

const STORE: &str = "/api/v1/plugin-store";

/// What differs between rynas's plugin cards: the id in the store, the menu section it adds,
/// the page it opens, its icon and its texts.
#[derive(Clone, Copy)]
struct Spec {
    id: &'static str,
    section: &'static str,
    href: &'static str,
    icon: &'static str,
    title: &'static str,
    text: &'static str,
    steps: [&'static str; 3],
    open: &'static str,
    remove: &'static str,
    remove_q: &'static str,
    remove_text: &'static str,
}

const PHOTOS: Spec = Spec {
    id: "photos",
    section: rynas_api_types::sections::PHOTOS,
    href: "/photos",
    icon: icons::IMAGES,
    title: "plg.photos.title",
    text: "plg.photos.text",
    steps: ["plg.photos.p1", "plg.photos.p2", "plg.photos.p3"],
    open: "plg.photos.open",
    remove: "plg.photos.remove",
    remove_q: "plg.photos.remove_q",
    remove_text: "plg.photos.remove_text",
};

const SURVEILLANCE: Spec = Spec {
    id: "surveillance",
    section: rynas_api_types::sections::SURVEILLANCE,
    href: "/surveillance",
    icon: icons::CCTV,
    title: "plg.surv.title",
    text: "plg.surv.text",
    steps: ["plg.surv.p1", "plg.surv.p2", "plg.surv.p3"],
    open: "plg.surv.open",
    remove: "plg.surv.remove",
    remove_q: "plg.surv.remove_q",
    remove_text: "plg.surv.remove_text",
};

/// The ids of the plugins with their own card (the list of other installed plugins leaves them out).
pub const CARDS: &[&str] = &[PHOTOS.id, SURVEILLANCE.id];

/// The Photos card of the Plugins section.
#[component]
pub fn PhotosCard() -> impl IntoView {
    plugin_card(PHOTOS)
}

/// The Surveillance card of the Plugins section.
#[component]
pub fn SurveillanceCard() -> impl IntoView {
    plugin_card(SURVEILLANCE)
}

/// A plugin's card: what it does, Install, then Open and Remove.
fn plugin_card(spec: Spec) -> AnyView {
    let store = Remote::<PluginStore>::new(STORE);
    let offer = move || store.data.with(|s| s.as_ref().and_then(|s| s.plugins.iter().find(|p| p.id == spec.id).cloned()));
    let started = RwSignal::new(None::<String>);
    let busy = RwSignal::new(false);
    let error = RwSignal::new(None::<String>);
    let asking = RwSignal::new(false);
    let task = move || started.get().or_else(|| offer().and_then(|o| o.task_id));
    let run = move |op: &'static str| {
        busy.set(true);
        error.set(None);
        spawn_local(async move {
            let r = api::start_task(&format!("{STORE}/{}/{op}", spec.id), None).await;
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
            crate::sections::plugin_seen(spec.section, o.installed);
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
                        <Icon icon=icons::TRASH_2 size=16 />{tr(spec.remove)}
                    </button>
                    <a class="btn primary" href=spec.href><Icon icon=spec.icon size=16 />{tr(spec.open)}</a>
                </div>
            }
            .into_any();
        }
        if let Some(b) = o.blocked.as_deref() {
            let k = if b == "arch" { "plg.blocked_arch" } else { "plg.blocked_apt" };
            return ui::note(Tone::Info, icons::INFO, ui::text(t(k).to_string()));
        }
        view! {
            <ul class="dk-steps small muted">
                <li>{tr(spec.steps[0])}</li>
                <li>{tr(spec.steps[1])}</li>
                <li>{tr(spec.steps[2])}</li>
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
        <section class="card widget w-12 plg-offer" id=format!("plugin-{}", spec.id)>
            <WidgetHead icon=spec.icon title=spec.title />
            <p class="muted">{tr(spec.text)}</p>
            {body}
            {move || asking.get().then(|| ui::confirm(ui::Confirm::new(
                t(spec.remove_q).to_string(),
                t(spec.remove_text).to_string(),
                spec.remove,
                true,
                Callback::new(move |_| run("remove")),
                Callback::new(move |_| asking.set(false)),
            )))}
        </section>
    }
    .into_any()
}
