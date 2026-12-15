//! The recordings location (D-SV-STORE, D-SV-STOREDEF; package U): a panel in Settings for
//! administrators and the one-time notice on the Cameras section while no location is set.
//!
//! The state comes from the plugin (`GET storage`: ready, folder, space, the disk-full guard);
//! the choice from rynasd (`GET`/`PUT /api/v1/surveillance/storage`: the data volumes, the one
//! suggested, whether the folder already holds recordings). The largest data volume is
//! preselected; once the folder holds recordings another volume cannot be picked (moving them
//! comes later).

use leptos::prelude::*;
use rynas_api_types::surveillance::{StorageChoice, StorageSet, StorageStatus, StorageVolume};

use crate::api;
use crate::cameras::{err_note, loading, tech_details};
use crate::events::size_text;
use crate::i18n::{t, tf, when};

/// rynasd's route of the choice.
fn choice_url() -> String {
    format!("{}/storage", api::RYNASD)
}

/// The volume preselected: the one chosen, else the suggested one, else the one with the most
/// free space.
pub fn preselect(c: &StorageChoice) -> String {
    if let Some(v) = &c.volume {
        return v.clone();
    }
    c.volumes
        .iter()
        .find(|v| v.suggested)
        .or_else(|| c.volumes.iter().max_by_key(|v| v.free_bytes))
        .map(|v| v.name.clone())
        .unwrap_or_default()
}

fn label(v: &StorageVolume) -> String {
    if v.label.trim().is_empty() { v.name.clone() } else { v.label.clone() }
}

/// The Settings panel (administrators only: the caller shows it to them).
#[component]
pub fn StoragePanel() -> impl IntoView {
    let status: RwSignal<Option<Result<StorageStatus, api::Err>>> = RwSignal::new(None);
    let choice: RwSignal<Option<Result<StorageChoice, api::Err>>> = RwSignal::new(None);
    let picked = RwSignal::new(String::new());
    let load_status = move || {
        leptos::task::spawn_local(async move {
            let s = api::sv_get::<StorageStatus>("/storage").await;
            status.try_set(Some(s));
        });
    };
    let load = move || {
        status.set(None);
        choice.set(None);
        load_status();
        leptos::task::spawn_local(async move {
            let c = api::api_get::<StorageChoice>(&choice_url()).await;
            if let Ok(c) = &c {
                picked.try_set(preselect(c));
            }
            choice.try_set(Some(c));
        });
    };
    load();
    let busy = RwSignal::new(false);
    let err: RwSignal<Option<api::Err>> = RwSignal::new(None);
    let saved = RwSignal::new(false);
    let save = move || {
        let volume = picked.get_untracked();
        if volume.is_empty() || busy.get_untracked() {
            return;
        }
        busy.set(true);
        err.set(None);
        saved.set(false);
        leptos::task::spawn_local(async move {
            match api::send_ignore("PUT", &choice_url(), &StorageSet { volume }).await {
                Ok(()) => {
                    saved.try_set(true);
                    if let Ok(c) = api::api_get::<StorageChoice>(&choice_url()).await {
                        picked.try_set(preselect(&c));
                        choice.try_set(Some(Ok(c)));
                    }
                    // the plugin restarts to reach the new folder: ask its state a moment later
                    let _ = set_timeout_with_handle(load_status, std::time::Duration::from_secs(2));
                }
                Err(e) => {
                    err.try_set(Some(e));
                }
            }
            busy.try_set(false);
        });
    };
    view! {
        <section class="sv-card" id="storage" aria-labelledby="sv-storage-h">
            <h3 class="sv-h3" id="sv-storage-h">{t("store.title")}</h3>
            <p class="sv-help">{t("store.lead")}</p>
            {move || match status.get() {
                None => loading(),
                Some(Err(e)) => err_note(&e, Some(Callback::new(move |_| load_status()))),
                Some(Ok(s)) if s.ready => {
                    let space = tf("store.space.v", &[("free", &size_text(s.free_bytes)), ("total", &size_text(s.total_bytes))]);
                    view! {
                        <dl class="sv-kv">
                            <dt>{t("store.volume")}</dt><dd>{s.volume.clone()}</dd>
                            {(!s.path.is_empty()).then(|| view! { <dt>{t("store.folder")}</dt><dd class="sv-mono">{s.path.clone()}</dd> })}
                            <dt>{t("store.space")}</dt><dd>{space}</dd>
                            <dt>{t("store.recorded")}</dt><dd>{size_text(s.recorded_bytes)}</dd>
                        </dl>
                        {s.guard_since_ms.map(|ms| view! {
                            <p class="sv-warn-text" role="note"><span aria-hidden="true">"▲ "</span>{tf("store.guard", &[("time", &when(ms))])}</p>
                        })}
                    }
                    .into_any()
                }
                Some(Ok(s)) => {
                    let key = if s.volume.is_empty() { "store.not_set" } else { "store.not_ready" };
                    view! {
                        <div class="sv-error" role="note">
                            <p class="sv-error-text">{t(key)}</p>
                            {tech_details(s.error.clone().unwrap_or_default())}
                        </div>
                    }
                    .into_any()
                }
            }}
            {move || match choice.get() {
                None => ().into_any(),
                Some(Err(e)) => err_note(&e, Some(Callback::new(move |_| load()))),
                Some(Ok(c)) if c.volumes.is_empty() => view! { <p class="sv-note">{t("store.no_volumes")}</p> }.into_any(),
                Some(Ok(c)) => {
                    let chosen = c.volume.clone();
                    let locked = c.has_recordings && chosen.is_some();
                    let unchanged = {
                        let chosen = chosen.clone();
                        Signal::derive(move || chosen.as_deref() == Some(picked.get().as_str()))
                    };
                    view! {
                        <fieldset class="sv-radios">
                            <legend>{t("store.pick")}</legend>
                            {c.volumes.iter().map(|v| {
                                let name = v.name.clone();
                                let name2 = name.clone();
                                let line = tf("store.space.v", &[("free", &size_text(v.free_bytes)), ("total", &size_text(v.size_bytes))]);
                                let fs = (!v.fs.is_empty()).then(|| v.fs.clone());
                                let disabled = locked && chosen.as_deref() != Some(name.as_str());
                                view! {
                                    <label class="sv-radio sv-store-vol">
                                        <input
                                            type="radio"
                                            name="sv-store-vol"
                                            value=name.clone()
                                            disabled=disabled
                                            prop:checked=move || picked.get() == name
                                            on:change=move |_| { picked.set(name2.clone()); saved.set(false); }
                                        />
                                        <span class="sv-store-text">
                                            <span class="sv-store-name">{label(v)}</span>
                                            {v.suggested.then(|| view! { <span class="sv-chip">{t("store.suggested")}</span> })}
                                            <span class="sv-help sv-store-line">{line}{fs.map(|f| format!(" · {f}"))}</span>
                                        </span>
                                    </label>
                                }
                            }).collect_view()}
                        </fieldset>
                        {locked.then(|| view! { <p class="sv-help">{t("store.locked")}</p> })}
                        {move || err.get().map(|e| err_note(&e, None))}
                        {move || saved.get().then(|| view! { <p class="sv-ok-line" role="status">{t("saved")}</p> })}
                        <div class="sv-foot">
                            <button
                                type="button"
                                class="sv-button sv-primary"
                                disabled=move || busy.get() || locked || unchanged.get() || picked.with(String::is_empty)
                                on:click=move |_| save()
                            >
                                {move || if busy.get() { t("saving") } else { t("store.use") }}
                            </button>
                        </div>
                    }
                    .into_any()
                }
            }}
        </section>
    }
}

/// Where the notice's "Not now" is kept (this browser).
const LATER_KEY: &str = "rynas-sv-storage-later";

fn local() -> Option<web_sys::Storage> {
    web_sys::window()?.local_storage().ok()?
}

/// The notice on the Cameras section (administrators, once there is a camera): no location for
/// recordings yet. Shown until one is chosen or "Not now" is pressed in this browser.
#[component]
pub fn StorageNotice(#[prop(into)] show: Signal<bool>) -> impl IntoView {
    let unset = RwSignal::new(false);
    let later = RwSignal::new(local().and_then(|s| s.get_item(LATER_KEY).ok().flatten()).is_some());
    Effect::new(move |asked: Option<bool>| {
        // asked once, when the notice could first show
        if asked == Some(true) || !show.get() || later.get_untracked() {
            return asked.unwrap_or(false);
        }
        leptos::task::spawn_local(async move {
            if let Ok(s) = api::sv_get::<StorageStatus>("/storage").await {
                unset.try_set(!s.ready && s.volume.is_empty());
            }
        });
        true
    });
    view! {
        <Show when=move || show.get() && unset.get() && !later.get()>
            <div class="sv-notice" role="note">
                <p class="sv-notice-title">{t("store.notice.title")}</p>
                <p class="sv-help">{t("store.notice.text")}</p>
                <div class="sv-row">
                    {crate::cameras::link(crate::Section::Settings.href(), "sv-button sv-primary", t("store.choose"))}
                    <button type="button" class="sv-button sv-ghost" on:click=move |_| {
                        if let Some(s) = local() {
                            let _ = s.set_item(LATER_KEY, "1");
                        }
                        later.set(true);
                    }>{t("store.later")}</button>
                </div>
            </div>
        </Show>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vol(name: &str, free: u64, suggested: bool) -> StorageVolume {
        StorageVolume { name: name.into(), free_bytes: free, suggested, ..Default::default() }
    }

    #[test]
    fn preselection() {
        let mut c = StorageChoice { volumes: vec![vol("volume1", 10, false), vol("volume2", 50, false)], ..Default::default() };
        assert_eq!(preselect(&c), "volume2");
        c.volumes[0].suggested = true;
        assert_eq!(preselect(&c), "volume1");
        c.volume = Some("volume2".into());
        assert_eq!(preselect(&c), "volume2");
        assert_eq!(preselect(&StorageChoice::default()), "");
    }
}
