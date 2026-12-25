//! The recordings location (D-SV-STORE, D-SV-STOREDEF; package U): a panel in Settings for
//! administrators and the one-time notice on the Cameras section while no location is set.
//!
//! The state comes from the plugin (`GET storage`: ready, folder, space, the disk-full guard);
//! the choice from rynasd (`GET`/`PUT /api/v1/surveillance/storage`: the data volumes, the one
//! suggested, whether the folder already holds recordings). The largest data volume is
//! preselected for the first folder.
//!
//! Several folders (maintainer's decisions of 2026-12-15): one per volume, each with a
//! free-space margin (percent or GB, default 10 %) and an optional size cap, the cameras that
//! record there, when rotation last deleted recordings; a folder is added on a volume without
//! one and removed after its recordings are deleted (rynasd refuses while any are left).

use leptos::prelude::*;
use rynas_api_types::surveillance::{
    CameraList, FolderStatus, MARGIN_PERCENT_DEFAULT, MarginUnit, StorageChoice, StorageFolder, StorageFolderInput, StorageFolderLimits, StorageMargin, StorageSet,
    StorageStatus, StorageVolume,
};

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

/// The Settings panel (administrators only: the caller shows it to them): the first choice
/// of a volume, then every recordings folder with its limits, adding and removing folders.
#[component]
pub fn StoragePanel() -> impl IntoView {
    let status: RwSignal<Option<Result<StorageStatus, api::Err>>> = RwSignal::new(None);
    let choice: RwSignal<Option<Result<StorageChoice, api::Err>>> = RwSignal::new(None);
    let names: RwSignal<Vec<(u64, String)>> = RwSignal::new(Vec::new());
    let picked = RwSignal::new(String::new());
    let load_status = move || {
        leptos::task::spawn_local(async move {
            let s = api::sv_get::<StorageStatus>("/storage").await;
            status.try_set(Some(s));
        });
    };
    let load_choice = move || {
        leptos::task::spawn_local(async move {
            let c = api::api_get::<StorageChoice>(&choice_url()).await;
            if let Ok(c) = &c {
                picked.try_set(preselect(c));
            }
            choice.try_set(Some(c));
        });
    };
    let load = move || {
        status.set(None);
        choice.set(None);
        load_status();
        load_choice();
        leptos::task::spawn_local(async move {
            if let Ok(l) = api::sv_get::<CameraList>("/cameras").await {
                names.try_set(l.cameras.into_iter().map(|c| (c.id, c.name)).collect());
            }
        });
    };
    load();
    // after a change: rynasd's answer at once, the plugin's state a moment later (it restarts
    // or reads the folders again)
    let changed = Callback::new(move |_: ()| {
        load_choice();
        let _ = set_timeout_with_handle(load_status, std::time::Duration::from_secs(2));
    });
    let busy = RwSignal::new(false);
    let err: RwSignal<Option<api::Err>> = RwSignal::new(None);
    let save = move || {
        let volume = picked.get_untracked();
        if volume.is_empty() || busy.get_untracked() {
            return;
        }
        busy.set(true);
        err.set(None);
        leptos::task::spawn_local(async move {
            match api::send_ignore("PUT", &choice_url(), &StorageSet { volume }).await {
                // the page may be gone
                Ok(()) => {
                    changed.try_run(());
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
            <p class="sv-help">{t("store.lead2")}</p>
            {move || match status.get() {
                Some(Err(e)) => err_note(&e, Some(Callback::new(move |_| load_status()))),
                Some(Ok(s)) if !s.ready && s.folders.is_empty() => {
                    let key = if s.volume.is_empty() { "store.not_set" } else { "store.not_ready" };
                    view! {
                        <div class="sv-error" role="note">
                            <p class="sv-error-text">{t(key)}</p>
                            {tech_details(s.error.clone().unwrap_or_default())}
                        </div>
                    }
                    .into_any()
                }
                _ => ().into_any(),
            }}
            {move || match choice.get() {
                None => loading(),
                Some(Err(e)) => err_note(&e, Some(Callback::new(move |_| load()))),
                Some(Ok(c)) if c.folders.is_empty() && c.volumes.is_empty() => view! { <p class="sv-note">{t("store.no_volumes")}</p> }.into_any(),
                // the first choice: a volume for the first folder
                Some(Ok(c)) if c.folders.is_empty() => view! {
                    <fieldset class="sv-radios">
                        <legend>{t("store.pick")}</legend>
                        {c.volumes.iter().map(|v| volume_radio(v, "sv-store-vol", picked)).collect_view()}
                    </fieldset>
                    {move || err.get().map(|e| err_note(&e, None))}
                    <div class="sv-foot">
                        <button
                            type="button"
                            class="sv-button sv-primary"
                            disabled=move || busy.get() || picked.with(String::is_empty)
                            on:click=move |_| save()
                        >
                            {move || if busy.get() { t("saving") } else { t("store.use") }}
                        </button>
                    </div>
                }
                .into_any(),
                Some(Ok(c)) => {
                    let only = c.folders.len() == 1;
                    let first = c.folders.first().map(|f| f.id);
                    let used: Vec<String> = c.folders.iter().map(|f| f.volume.clone()).collect();
                    let free: Vec<StorageVolume> = c.volumes.iter().filter(|v| !used.contains(&v.name)).cloned().collect();
                    let cards = c.folders.iter().map(|f| {
                        let f = f.clone();
                        let has = c.with_recordings.contains(&f.id);
                        let st = Signal::derive(move || status.with(|s| s.as_ref().and_then(|s| s.as_ref().ok()).and_then(|s| s.folders.iter().find(|x| x.id == f.id).cloned())));
                        view! { <FolderCard folder=f.clone() first=first == Some(f.id) only=only has_recordings=has status=st names=names changed=changed/> }
                    }).collect_view();
                    view! {
                        <h4 class="sv-h4">{t("store.folders")}</h4>
                        <ul class="sv-store-folders" role="list">{cards}</ul>
                        <AddFolder volumes=free changed=changed/>
                    }
                    .into_any()
                }
            }}
            {move || status.get().and_then(Result::ok).and_then(|s| s.cleanup_ms).map(|ms| view! {
                <p class="sv-help">{tf("store.cleanup", &[("time", &when(ms))])}</p>
            })}
        </section>
    }
}

/// A volume as a radio button (`name`: the group).
fn volume_radio(v: &StorageVolume, group: &'static str, picked: RwSignal<String>) -> impl IntoView + use<> {
    let name = v.name.clone();
    let name2 = name.clone();
    let line = tf("store.space.v", &[("free", &size_text(v.free_bytes)), ("total", &size_text(v.size_bytes))]);
    let fs = (!v.fs.is_empty()).then(|| v.fs.clone());
    let (shown, suggested) = (label(v), v.suggested);
    view! {
        <label class="sv-radio sv-store-vol">
            <input type="radio" name=group value=name.clone() prop:checked=move || picked.get() == name on:change=move |_| picked.set(name2.clone())/>
            <span class="sv-store-text">
                <span class="sv-store-name">{shown}</span>
                {suggested.then(|| view! { <span class="sv-chip">{t("store.suggested")}</span> })}
                <span class="sv-help sv-store-line">{line}{fs.map(|f| format!(" · {f}"))}</span>
            </span>
        </label>
    }
}

/// A margin as it reads ("10 %", "50 GB").
pub fn margin_text(m: &StorageMargin) -> String {
    match m.unit {
        MarginUnit::Percent => tf("store.margin.pct_v", &[("n", &m.value.to_string())]),
        MarginUnit::Bytes => size_text(m.value),
    }
}

/// The form's texts of a folder's limits: (unit `percent`/`gb`, value, cap in GB or "").
pub fn limits_texts(m: &StorageMargin, cap: u64) -> (String, String, String) {
    let gb = |b: u64| {
        let s = format!("{:.3}", b as f64 / 1e9);
        s.trim_end_matches('0').trim_end_matches('.').to_string()
    };
    let (u, v) = match m.unit {
        MarginUnit::Percent => ("percent", m.value.to_string()),
        MarginUnit::Bytes => ("gb", gb(m.value)),
    };
    (u.to_string(), v, if cap == 0 { String::new() } else { gb(cap) })
}

/// The form back to limits; `Err` with the error key.
pub fn limits_from(unit: &str, value: &str, cap: &str) -> Result<StorageFolderLimits, &'static str> {
    let gb = |s: &str| s.trim().replace(',', ".").parse::<f64>().ok().filter(|g| g.is_finite() && *g >= 0.0).map(|g| (g * 1e9).round() as u64);
    let margin = if unit == "gb" {
        StorageMargin { unit: MarginUnit::Bytes, value: gb(value).ok_or("store.err.margin")? }
    } else {
        StorageMargin { unit: MarginUnit::Percent, value: value.trim().parse::<u64>().map_err(|_| "store.err.margin")? }
    };
    if margin.invalid().is_some() {
        return Err("store.err.margin");
    }
    let cap_bytes = if cap.trim().is_empty() { 0 } else { gb(cap).ok_or("store.err.cap")? };
    Ok(StorageFolderLimits { margin, cap_bytes })
}

/// The margin and cap fields (shared by a folder's limits and a new folder).
fn limits_fields(prefix: &'static str, unit: RwSignal<String>, value: RwSignal<String>, cap: RwSignal<String>) -> impl IntoView {
    let (uid, vid, cid) = (format!("{prefix}-unit"), format!("{prefix}-margin"), format!("{prefix}-cap"));
    view! {
        <div class="sv-field">
            <label for=vid.clone()>{t("store.margin")}</label>
            <div class="sv-num">
                <input id=vid.clone() type="text" inputmode="decimal" aria-describedby=format!("{vid}-help") prop:value=move || value.get() on:input=move |ev| value.set(event_target_value(&ev))/>
                <select id=uid aria-label=t("store.margin.unit") on:change=move |ev| unit.set(event_target_value(&ev))>
                    <option value="percent" selected=move || unit.get() == "percent">{t("store.margin.pct")}</option>
                    <option value="gb" selected=move || unit.get() == "gb">{t("store.margin.gb")}</option>
                </select>
            </div>
            <p class="sv-help" id=format!("{vid}-help")>{t("store.margin.help")}</p>
        </div>
        <div class="sv-field">
            <label for=cid.clone()>{t("store.cap")}</label>
            <div class="sv-num">
                <input id=cid.clone() type="text" inputmode="decimal" aria-describedby=format!("{cid}-help") placeholder=t("store.cap.none") prop:value=move || cap.get() on:input=move |ev| cap.set(event_target_value(&ev))/>
                <span class="sv-unit" aria-hidden="true">{t("store.margin.gb")}</span>
            </div>
            <p class="sv-help" id=format!("{cid}-help")>{t("store.cap.help")}</p>
        </div>
    }
}

/// One recordings folder: its volume, space, recordings, limits and cameras; its limits
/// changed in place; removal (its recordings deleted first, after a confirmation).
#[component]
fn FolderCard(
    folder: StorageFolder,
    first: bool,
    only: bool,
    has_recordings: bool,
    #[prop(into)] status: Signal<Option<FolderStatus>>,
    names: RwSignal<Vec<(u64, String)>>,
    changed: Callback<()>,
) -> impl IntoView {
    let id = folder.id;
    let editing = RwSignal::new(false);
    let (u0, v0, c0) = limits_texts(&folder.margin, folder.cap_bytes);
    let (unit, value, cap) = (RwSignal::new(u0), RwSignal::new(v0), RwSignal::new(c0));
    let busy = RwSignal::new(false);
    let err: RwSignal<Option<api::Err>> = RwSignal::new(None);
    let bad: RwSignal<Option<&'static str>> = RwSignal::new(None);
    let save = move |_| {
        let l = match limits_from(&unit.get_untracked(), &value.get_untracked(), &cap.get_untracked()) {
            Ok(l) => l,
            Err(k) => {
                bad.set(Some(k));
                return;
            }
        };
        bad.set(None);
        busy.set(true);
        err.set(None);
        leptos::task::spawn_local(async move {
            match api::send_ignore("PUT", &format!("{}/folders/{id}", choice_url()), &l).await {
                Ok(()) => {
                    editing.try_set(false);
                    changed.try_run(());
                }
                Err(e) => {
                    err.try_set(Some(e));
                }
            }
            busy.try_set(false);
        });
    };
    let dlg: NodeRef<leptos::html::Dialog> = NodeRef::new();
    let remove = move |_| {
        busy.set(true);
        err.set(None);
        leptos::task::spawn_local(async move {
            let mut r = Ok(());
            if has_recordings {
                r = api::send_empty("DELETE", &format!("{}/storage/folders/{id}/recordings", api::BASE)).await;
            }
            if r.is_ok() {
                r = api::send_empty("DELETE", &format!("{}/folders/{id}", choice_url())).await;
            }
            match r {
                Ok(()) => {
                    if let Some(Some(d)) = dlg.try_get_untracked() {
                        d.close();
                    }
                    changed.try_run(());
                }
                Err(e) => {
                    err.try_set(Some(e));
                }
            }
            busy.try_set(false);
        });
    };
    let volume = folder.volume.clone();
    let title = tf("store.remove.title", &[("volume", &volume)]);
    let path = folder.path.clone();
    let cap_text = if folder.cap_bytes == 0 { t("store.cap.none").to_string() } else { size_text(folder.cap_bytes) };
    let margin = margin_text(&folder.margin);
    view! {
        <li class="sv-store-folder">
            <p class="sv-store-head">
                <span class="sv-store-name">{volume.clone()}</span>
                {first.then(|| view! { <span class="sv-chip">{t("store.default")}</span> })}
            </p>
            // the plugin's view of the folder (space, recordings, cameras) when it has one: rynasd
            // knows a folder before the plugin has read it again
            {move || status.get().filter(|s| !s.ready).map(|s| view! {
                <div class="sv-error" role="note">
                    <p class="sv-error-text">{t("store.folder.not_ready")}</p>
                    {tech_details(s.error.clone().unwrap_or_default())}
                </div>
            })}
            <dl class="sv-kv">
                {(!path.is_empty()).then(|| view! { <dt>{t("store.folder")}</dt><dd class="sv-mono">{path.clone()}</dd> })}
                {move || status.get().map(|s| {
                    let cams: Vec<String> = names.with(|n| s.cameras.iter().map(|c| n.iter().find(|x| x.0 == *c).map(|x| x.1.clone()).unwrap_or_else(|| format!("#{c}"))).collect());
                    let rec = if s.locked_bytes > 0 {
                        tf("store.recorded.v", &[("size", &size_text(s.recorded_bytes)), ("locked", &size_text(s.locked_bytes))])
                    } else {
                        size_text(s.recorded_bytes)
                    };
                    view! {
                        {s.ready.then(|| view! {
                            <dt>{t("store.space")}</dt>
                            <dd>{tf("store.space.v", &[("free", &size_text(s.free_bytes)), ("total", &size_text(s.total_bytes))])}</dd>
                        })}
                        <dt>{t("store.recorded")}</dt><dd>{rec}</dd>
                        <dt>{t("store.cameras")}</dt>
                        <dd>{if cams.is_empty() { t("store.cameras.none").to_string() } else { cams.join(", ") }}</dd>
                    }
                })}
                <dt>{t("store.margin")}</dt><dd>{margin.clone()}</dd>
                <dt>{t("store.cap")}</dt><dd>{cap_text.clone()}</dd>
            </dl>
            {move || status.get().and_then(|s| s.rotated_ms).map(|ms| view! {
                <p class="sv-warn-text" role="note"><span aria-hidden="true">"▲ "</span>{tf("store.rotated", &[("time", &when(ms))])}</p>
            })}
            <Show when=move || editing.get()>
                <div class="sv-store-edit">
                    {limits_fields(if first { "sv-store-f1" } else { "sv-store-fx" }, unit, value, cap)}
                    {move || bad.get().map(|k| view! { <p class="sv-error-text" role="alert">{t(k)}</p> })}
                    <div class="sv-row">
                        <button type="button" class="sv-button sv-primary" disabled=move || busy.get() on:click=save>{move || if busy.get() { t("saving") } else { t("save") }}</button>
                        <button type="button" class="sv-button sv-ghost" on:click=move |_| { editing.set(false); bad.set(None); }>{t("cancel")}</button>
                    </div>
                </div>
            </Show>
            {move || err.get().map(|e| err_note(&e, None))}
            <Show when=move || !editing.get()>
                <div class="sv-row">
                    <button type="button" class="sv-button" on:click=move |_| editing.set(true)>{t("store.edit")}</button>
                    {(!only).then(|| view! {
                        <button type="button" class="sv-button sv-danger" on:click=move |_| {
                            err.set(None);
                            if let Some(d) = dlg.get() {
                                let _ = d.show_modal();
                            }
                        }>{t("store.remove")}</button>
                    })}
                </div>
            </Show>
            <dialog node_ref=dlg class="sv-dialog" aria-labelledby=format!("sv-store-rm-{id}")>
                <h3 class="sv-h3" id=format!("sv-store-rm-{id}")>{title}</h3>
                <p>{t("store.remove.text")}</p>
                {has_recordings.then(|| view! {
                    <p class="sv-warn-text">{move || tf("store.remove.rec", &[("size", &size_text(status.get().map_or(0, |s| s.recorded_bytes)))])}</p>
                })}
                {move || err.get().map(|e| err_note(&e, None))}
                <div class="sv-foot">
                    <button type="button" class="sv-button sv-ghost" autofocus on:click=move |_| { if let Some(d) = dlg.get() { d.close(); } }>{t("cancel")}</button>
                    <button type="button" class="sv-button sv-danger" disabled=move || busy.get() on:click=remove>
                        {if has_recordings { t("store.remove.do_rec") } else { t("store.remove.do") }}
                    </button>
                </div>
            </dialog>
        </li>
    }
}

/// One more folder, on a volume that has none.
#[component]
fn AddFolder(volumes: Vec<StorageVolume>, changed: Callback<()>) -> impl IntoView {
    let open = RwSignal::new(false);
    let picked = RwSignal::new(volumes.iter().find(|v| v.suggested).or(volumes.first()).map(|v| v.name.clone()).unwrap_or_default());
    let (unit, value, cap) = (RwSignal::new("percent".to_string()), RwSignal::new(MARGIN_PERCENT_DEFAULT.to_string()), RwSignal::new(String::new()));
    let busy = RwSignal::new(false);
    let err: RwSignal<Option<api::Err>> = RwSignal::new(None);
    let bad: RwSignal<Option<&'static str>> = RwSignal::new(None);
    let add = move |_| {
        let l = match limits_from(&unit.get_untracked(), &value.get_untracked(), &cap.get_untracked()) {
            Ok(l) => l,
            Err(k) => {
                bad.set(Some(k));
                return;
            }
        };
        let volume = picked.get_untracked();
        if volume.is_empty() {
            return;
        }
        bad.set(None);
        busy.set(true);
        err.set(None);
        leptos::task::spawn_local(async move {
            let input = StorageFolderInput { volume, margin: l.margin, cap_bytes: l.cap_bytes };
            match api::send_ignore("POST", &format!("{}/folders", choice_url()), &input).await {
                Ok(()) => {
                    open.try_set(false);
                    changed.try_run(());
                }
                Err(e) => {
                    err.try_set(Some(e));
                }
            }
            busy.try_set(false);
        });
    };
    let none = volumes.is_empty();
    view! {
        <div class="sv-store-add">
            <h4 class="sv-h4">{t("store.add")}</h4>
            <p class="sv-help">{t("store.add.lead")}</p>
            {if none {
                view! { <p class="sv-help">{t("store.add.none")}</p> }.into_any()
            } else {
                view! {
                    <Show when=move || open.get() fallback=move || view! {
                        <div class="sv-row"><button type="button" class="sv-button" on:click=move |_| open.set(true)>{t("store.add.open")}</button></div>
                    }>
                        <fieldset class="sv-radios">
                            <legend>{t("store.add.volume")}</legend>
                            {volumes.iter().map(|v| volume_radio(v, "sv-store-add-vol", picked)).collect_view()}
                        </fieldset>
                        {limits_fields("sv-store-new", unit, value, cap)}
                        {move || bad.get().map(|k| view! { <p class="sv-error-text" role="alert">{t(k)}</p> })}
                        {move || err.get().map(|e| err_note(&e, None))}
                        <div class="sv-row">
                            <button type="button" class="sv-button sv-primary" disabled=move || busy.get() || picked.with(String::is_empty) on:click=add>
                                {move || if busy.get() { t("saving") } else { t("store.add.do") }}
                            </button>
                            <button type="button" class="sv-button sv-ghost" on:click=move |_| open.set(false)>{t("cancel")}</button>
                        </div>
                    </Show>
                }
                .into_any()
            }}
        </div>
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

    #[test]
    fn limits_read_and_write_back() {
        let pct = StorageMargin::default();
        assert_eq!(limits_texts(&pct, 0), ("percent".into(), "10".into(), String::new()));
        assert_eq!(limits_from("percent", "10", ""), Ok(StorageFolderLimits { margin: pct, cap_bytes: 0 }));
        let l = limits_from("gb", "2,5", "1500").unwrap();
        assert_eq!((l.margin.unit, l.margin.value, l.cap_bytes), (MarginUnit::Bytes, 2_500_000_000, 1_500_000_000_000));
        assert_eq!(limits_texts(&l.margin, l.cap_bytes), ("gb".into(), "2.5".into(), "1500".into()));
        for (u, v, c) in [("percent", "0", ""), ("percent", "91", ""), ("percent", "x", ""), ("gb", "0", ""), ("gb", "-1", "")] {
            assert_eq!(limits_from(u, v, c), Err("store.err.margin"), "{u} {v}");
        }
        assert_eq!(limits_from("percent", "5", "lots"), Err("store.err.cap"));
    }
}
