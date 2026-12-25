//! Export and lock dialogs of the Timeline screen (V4): the range is the selection (`I`/`O`)
//! or else the clip on screen; the cameras are the ones in the player the user may export.
//! An export (`POST exports`) answers download links (one MP4 per camera, or one zip with
//! "Merge into one zip"); a lock (`POST locks`) protects the range from retention, with a note
//! and an expiry (none, 7, 30 or 90 days). The locks already over the range can be removed.

use leptos::prelude::*;
use rynas_api_types::surveillance::{ExportInfo, ExportInput, LockInfo, LockInput};

use crate::api;
use crate::cameras::err_note;
use crate::events::size_text;
use crate::i18n::{t, tf};
use crate::shortcuts::Modal;
use crate::timeline::{Dialog, Tl};
use crate::zone::{self, DAY_MS};

/// The range as text in the NAS's zone.
fn range_text(tl: Tl, (a, b): (u64, u64)) -> String {
    let z = tl.zone.get_untracked();
    format!("{} {} – {} ({})", zone::day_short(&z, a), zone::time_s(&z, a), zone::time_s(&z, b), zone::length(b - a))
}

/// The cameras offered: the player's, else every lane's, those the user may export.
fn offered(tl: Tl) -> Vec<u64> {
    let mut v: Vec<u64> = tl.shown_cams_now();
    for l in tl.loaded_untracked().map(|d| d.lanes.clone()).unwrap_or_default() {
        if !v.contains(&l.camera_id) {
            v.push(l.camera_id);
        }
    }
    v.into_iter().filter(|c| tl.may_export(*c)).collect()
}

/// Camera check boxes.
fn camera_picks(tl: Tl, all: RwSignal<Vec<u64>>, picked: RwSignal<Vec<u64>>) -> impl IntoView {
    view! {
        <fieldset class="sv-radios sv-dlg-cams">
            <legend>{move || t("tl.f.cameras")}</legend>
            {move || {
                all.get()
                    .into_iter()
                    .map(|id| {
                        view! {
                            <label class="sv-check">
                                <input
                                    type="checkbox"
                                    data-camera=id.to_string()
                                    prop:checked=move || picked.with(|p| p.contains(&id))
                                    on:change=move |ev| {
                                        let on = event_target_checked(&ev);
                                        picked.update(|p| {
                                            p.retain(|x| *x != id);
                                            if on {
                                                p.push(id);
                                            }
                                        });
                                    }
                                />
                                <span>{tl.cam_name(id)}</span>
                            </label>
                        }
                    })
                    .collect_view()
            }}
        </fieldset>
    }
}

#[component]
pub fn ExportDialog(tl: Tl) -> impl IntoView {
    let range: RwSignal<Option<(u64, u64)>> = RwSignal::new(None);
    let all: RwSignal<Vec<u64>> = RwSignal::new(Vec::new());
    let picked: RwSignal<Vec<u64>> = RwSignal::new(Vec::new());
    let merge = RwSignal::new(false);
    let note = RwSignal::new(String::new());
    let busy = RwSignal::new(false);
    let err: RwSignal<Option<api::Err>> = RwSignal::new(None);
    let done: RwSignal<Option<ExportInfo>> = RwSignal::new(None);
    Effect::new(move |_| {
        if tl.dialog.get() != Dialog::Export {
            return;
        }
        range.set(tl.action_range_untracked());
        let a = offered(tl);
        let shown = tl.shown_cams_now();
        picked.set(a.iter().copied().filter(|c| shown.contains(c)).collect());
        merge.set(shown.len() > 1);
        all.set(a);
        note.set(String::new());
        err.set(None);
        done.set(None);
    });
    let submit = move |_| {
        let Some((from_ms, to_ms)) = range.get_untracked() else { return };
        let cameras = picked.get_untracked();
        if cameras.is_empty() || busy.get_untracked() {
            return;
        }
        busy.set(true);
        err.set(None);
        let body = ExportInput { cameras, from_ms, to_ms, merge: merge.get_untracked(), note: note.get_untracked() };
        leptos::task::spawn_local(async move {
            match api::send::<_, ExportInfo>("POST", &format!("{}/exports", api::BASE), Some(&body)).await {
                Ok(i) => {
                    done.try_set(Some(i));
                }
                Err(e) => {
                    err.try_set(Some(e));
                }
            }
            busy.try_set(false);
        });
    };
    view! {
        <Modal tl=tl kind=Dialog::Export title="tl.export.title" class="sv-export">
            <p class="sv-help sv-dlg-range">{move || range.get().map(|r| range_text(tl, r)).unwrap_or_else(|| t("tl.export.no_range").to_string())}</p>
            {move || match done.get() {
                Some(info) => view! {
                    <p class="sv-ok-line" role="status">{t("tl.export.ready")}</p>
                    <ul class="sv-export-files">
                        {info.zip.clone().map(|z| view! {
                            <li><a class="sv-button sv-small sv-primary sv-export-zip" href=format!("{}/{z}", api::BASE) download="">{t("tl.export.zip")}</a></li>
                        })}
                        {info
                            .files
                            .iter()
                            .map(|f| {
                                let text = if f.bytes == 0 { tf("tl.export.file_empty", &[("name", &f.camera)]) } else { format!("{} · {}", f.camera, size_text(f.bytes)) };
                                view! {
                                    <li>
                                        <a class="sv-button sv-small sv-export-file" href=format!("{}/{}", api::BASE, f.path) download=f.name.clone()>
                                            <span aria-hidden="true">"⤓ "</span>
                                            {text}
                                        </a>
                                    </li>
                                }
                            })
                            .collect_view()}
                    </ul>
                    <div class="sv-foot">
                        <button type="button" class="sv-button" on:click=move |_| tl.dialog.set(Dialog::None)>{t("tl.close")}</button>
                    </div>
                }
                .into_any(),
                None => view! {
                    {camera_picks(tl, all, picked)}
                    <label class="sv-check sv-export-merge">
                        <input type="checkbox" prop:checked=move || merge.get() on:change=move |ev| merge.set(event_target_checked(&ev))/>
                        <span>{t("tl.export.merge")}</span>
                    </label>
                    <div class="sv-field">
                        <label for="sv-export-note">{t("tl.note")}</label>
                        <input id="sv-export-note" type="text" maxlength="500" prop:value=move || note.get() on:input=move |ev| note.set(event_target_value(&ev))/>
                    </div>
                    {move || err.get().map(|e| err_note(&e, None))}
                    <div class="sv-foot">
                        <button type="button" class="sv-button sv-ghost" on:click=move |_| tl.dialog.set(Dialog::None)>{t("cancel")}</button>
                        <button
                            type="button"
                            class="sv-button sv-primary sv-export-go"
                            disabled=move || busy.get() || picked.with(Vec::is_empty) || range.get().is_none()
                            on:click=submit
                        >
                            {move || if busy.get() { t("loading") } else { t("tl.export.go") }}
                        </button>
                    </div>
                }
                .into_any(),
            }}
        </Modal>
    }
}

/// Lock expiry choices in days (0: never).
const EXPIRY_DAYS: [u64; 4] = [0, 7, 30, 90];

#[component]
pub fn LockDialog(tl: Tl) -> impl IntoView {
    let range: RwSignal<Option<(u64, u64)>> = RwSignal::new(None);
    let all: RwSignal<Vec<u64>> = RwSignal::new(Vec::new());
    let picked: RwSignal<Vec<u64>> = RwSignal::new(Vec::new());
    let note = RwSignal::new(String::new());
    let days = RwSignal::new(0u64);
    let busy = RwSignal::new(false);
    let err: RwSignal<Option<api::Err>> = RwSignal::new(None);
    Effect::new(move |_| {
        if tl.dialog.get() != Dialog::Lock {
            return;
        }
        range.set(tl.action_range_untracked());
        let a = offered(tl);
        let shown = tl.shown_cams_now();
        picked.set(a.iter().copied().filter(|c| shown.contains(c)).collect());
        all.set(a);
        note.set(String::new());
        days.set(0);
        err.set(None);
    });
    let existing = move || -> Vec<LockInfo> {
        let Some((a, b)) = range.get() else { return Vec::new() };
        tl.loaded().map(|d| d.locks.iter().filter(|l| l.from_ms < b && l.to_ms > a).cloned().collect()).unwrap_or_default()
    };
    let submit = move |_| {
        let Some((from_ms, to_ms)) = range.get_untracked() else { return };
        let cameras = picked.get_untracked();
        if cameras.is_empty() || busy.get_untracked() {
            return;
        }
        busy.set(true);
        err.set(None);
        let d = days.get_untracked();
        let expires_ms = (d > 0).then(|| js_sys::Date::now() as u64 + d * DAY_MS);
        let body = LockInput { cameras, from_ms, to_ms, note: note.get_untracked(), expires_ms };
        leptos::task::spawn_local(async move {
            match api::send::<_, LockInfo>("POST", &format!("{}/locks", api::BASE), Some(&body)).await {
                Ok(_) => {
                    tl.dialog.set(Dialog::None);
                    tl.show_toast(t("tl.lock.done").to_string());
                    tl.load(true);
                    tl.list_gen.update(|g| *g += 1);
                }
                Err(e) => {
                    err.try_set(Some(e));
                }
            }
            busy.try_set(false);
        });
    };
    let unlock = move |id: u64| {
        leptos::task::spawn_local(async move {
            match api::send_empty("DELETE", &format!("{}/locks/{id}", api::BASE)).await {
                Ok(()) => {
                    tl.show_toast(t("tl.unlock.done").to_string());
                    tl.load(true);
                    // the padlocks of the event cards
                    tl.list_gen.update(|g| *g += 1);
                }
                Err(e) => {
                    err.try_set(Some(e));
                }
            }
        });
    };
    view! {
        <Modal tl=tl kind=Dialog::Lock title="tl.lock.title" class="sv-lock">
            <p class="sv-help sv-dlg-range">{move || range.get().map(|r| range_text(tl, r)).unwrap_or_else(|| t("tl.export.no_range").to_string())}</p>
            <p class="sv-help">{move || t("tl.lock.lead")}</p>
            {camera_picks(tl, all, picked)}
            <div class="sv-field">
                <label for="sv-lock-note">{move || t("tl.note")}</label>
                <input id="sv-lock-note" type="text" maxlength="500" prop:value=move || note.get() on:input=move |ev| note.set(event_target_value(&ev))/>
            </div>
            <div class="sv-field">
                <label for="sv-lock-expiry">{move || t("tl.lock.expiry")}</label>
                <select id="sv-lock-expiry" on:change=move |ev| days.set(event_target_value(&ev).parse().unwrap_or(0)) prop:value=move || days.get().to_string()>
                    {EXPIRY_DAYS
                        .iter()
                        .map(|d| {
                            let d = *d;
                            let text = if d == 0 { t("tl.lock.never").to_string() } else { tf("tl.lock.days", &[("n", &d.to_string())]) };
                            view! { <option value=d.to_string()>{text}</option> }
                        })
                        .collect_view()}
                </select>
            </div>
            {move || {
                let v = existing();
                (!v.is_empty()).then(|| {
                    let z = tl.zone.get_untracked();
                    view! {
                        <p class="sv-h3">{t("tl.lock.existing")}</p>
                        <ul class="sv-lock-list">
                            {v.into_iter()
                                .map(|l| {
                                    let id = l.id;
                                    let text = format!(
                                        "{} – {} · {}{}",
                                        zone::time_s(&z, l.from_ms),
                                        zone::time_s(&z, l.to_ms),
                                        l.by_user,
                                        if l.note.is_empty() { String::new() } else { format!(" · {}", l.note) }
                                    );
                                    view! {
                                        <li class="sv-lock-item">
                                            <span class="sv-wrap"><span aria-hidden="true">"🔒 "</span>{text}</span>
                                            <button type="button" class="sv-button sv-small sv-unlock" on:click=move |_| unlock(id)>{t("tl.unlock")}</button>
                                        </li>
                                    }
                                })
                                .collect_view()}
                        </ul>
                    }
                })
            }}
            {move || err.get().map(|e| err_note(&e, None))}
            <div class="sv-foot">
                <button type="button" class="sv-button sv-ghost" on:click=move |_| tl.dialog.set(Dialog::None)>{move || t("cancel")}</button>
                <button
                    type="button"
                    class="sv-button sv-primary sv-lock-go"
                    disabled=move || busy.get() || picked.with(Vec::is_empty) || range.get().is_none()
                    on:click=submit
                >
                    <span aria-hidden="true">"🔒 "</span>
                    {move || t("tl.lock.go")}
                </button>
            </div>
        </Modal>
    }
}
