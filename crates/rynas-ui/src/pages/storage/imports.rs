//! "Disks from other systems" on the storage overview (issue #148): the imported disks, what
//! can be imported and the arrays not open yet. The card shows only when there is something
//! in it, and only to administrators. Importing never formats: the dialog says what happens.

use leptos::prelude::*;
use leptos::task::spawn_local;
use rynas_api_types::TaskStarted;
use rynas_api_types::imports::{
    ImportAccessRequest, ImportArray, ImportCandidate, ImportRequest, ImportView, ImportsState, import_dir, valid_import_name,
};

use crate::api;
use crate::form::{In, SaveBar, form_error, save_bar_with, switch_lockable, text_field};
use crate::i18n::{self, t, tf, tr};
use crate::icons::{self, Icon};
use crate::toast::toast;
use crate::ui::{self, Confirm, Modal, Remote, Status, Tone};

const URL: &str = "/api/v1/storage/imports";

#[derive(Clone, PartialEq)]
enum Ask {
    Import(ImportCandidate),
    Folders(ImportView),
    Write(ImportView),
    Remove(ImportView),
}

fn one(name: &str) -> String {
    format!("{URL}/{}", api::encode(name))
}

type Started = std::pin::Pin<Box<dyn std::future::Future<Output = Result<TaskStarted, api::ApiErr>>>>;

fn post(url: String) -> Started {
    Box::pin(async move { api::post::<(), TaskStarted>(&url, None).await })
}

fn set_access(name: &str, read_only: bool) -> Started {
    let url = one(name);
    Box::pin(async move { api::put::<_, TaskStarted>(&url, &ImportAccessRequest { read_only }).await })
}

/// Starts a task from a button without a dialog: its end is told by the task's own toast.
fn launch(busy: RwSignal<bool>, f: Started) {
    busy.set(true);
    spawn_local(async move {
        let r = f.await;
        let _ = busy.try_set(false);
        if let Err(e) = r {
            toast(Tone::Err, e.text());
        }
    });
}

/// Starts a task from a dialog: closes it, or shows why it was refused.
fn launch_in(busy: RwSignal<bool>, error: RwSignal<Option<String>>, close: Callback<()>, f: Started) {
    busy.set(true);
    error.set(None);
    spawn_local(async move {
        let r = f.await;
        let _ = busy.try_set(false);
        match r {
            Ok(_) => close.run(()),
            Err(e) => {
                let _ = error.try_set(Some(e.text()));
            }
        }
    });
}

#[component]
pub fn ImportsCard(state: RwSignal<Option<ImportsState>>) -> impl IntoView {
    let ask = RwSignal::new(None::<Ask>);
    let busy = RwSignal::new(false);
    let close = Callback::new(move |()| ask.set(None));
    let some = Memo::new(move |_| state.with(|s| s.as_ref().is_some_and(|s| !(s.imports.is_empty() && s.candidates.is_empty() && s.arrays.is_empty()))));
    view! {
        <Show when=move || some.get()>
            <section class="card widget w-12 imports-card">
                <h2 class="section-title"><Icon icon=icons::HARD_DRIVE size=16 />{tr("imp.title")}</h2>
                <p class="sec-note">{tr("imp.help")}</p>
                {move || {
                    let s = state.get().unwrap_or_default();
                    let rows = s.imports.into_iter().map(|v| import_row(v, ask, busy))
                        .chain(s.candidates.into_iter().map(|c| candidate_row(c, ask)))
                        .chain(s.arrays.into_iter().map(|a| array_row(a, busy)))
                        .collect::<Vec<_>>();
                    ui::table("imports-table", &["imp.disk", "imp.contents", "shares.size", "col.status", ""], rows)
                }}
            </section>
        </Show>
        {move || ask.get().map(|a| match a {
            Ask::Import(c) => view! { <ImportDialog c=c on_close=close /> }.into_any(),
            Ask::Folders(v) => view! { <FoldersDialog v=v on_close=close /> }.into_any(),
            Ask::Write(v) => {
                let c = Confirm::new(tf("imp.write_title", &[("name", &v.name)]), t("imp.write_text").to_string(), "imp.write", false, Callback::new(|_| ()), close);
                let (b, e, name) = (c.busy, c.error, v.name);
                ui::confirm(Confirm { on_confirm: Callback::new(move |_| launch_in(b, e, close, set_access(&name, false))), ..c })
            }
            Ask::Remove(v) => {
                let c = Confirm::new(tf("imp.remove_title", &[("name", &v.name)]), t("imp.remove_text").to_string(), "imp.remove", false, Callback::new(|_| ()), close);
                let (b, e, url) = (c.busy, c.error, one(&v.name));
                ui::confirm(Confirm {
                    on_confirm: Callback::new(move |_| {
                        let url = url.clone();
                        launch_in(b, e, close, Box::pin(async move { api::delete::<TaskStarted>(&url).await }))
                    }),
                    ..c
                })
            }
        })}
    }
}

fn cell_two(head: &'static str, main: String, sub: String, mono: bool) -> AnyView {
    ui::cell(head, "", view! {
        <div class="cell-main">
            <strong class:mono=mono>{main}</strong>
            <span class="cell-sub">{sub}</span>
        </div>
    }
    .into_any())
}

fn import_row(v: ImportView, ask: RwSignal<Option<Ask>>, busy: RwSignal<bool>) -> AnyView {
    let (tone, state) = match (v.mounted, v.present) {
        (true, _) if v.read_only => (Tone::Ok, "imp.st.read_only"),
        (true, _) => (Tone::Ok, "imp.st.writable"),
        (false, true) => (Tone::Err, "rm.not_mounted"),
        (false, false) => (Tone::Warn, "imp.st.missing"),
    };
    let size = match (v.size_bytes, v.avail_bytes) {
        (Some(s), Some(a)) => tf("imp.size_free", &[("size", &i18n::bytes_si(s)), ("free", &i18n::bytes_si(a))]),
        _ => ui::DASH.to_string(),
    };
    let shares = if v.shares.is_empty() { t("imp.no_shares").to_string() } else { tf("imp.shares", &[("names", &v.shares.join(", "))]) };
    let (v1, v2, v3) = (v.clone(), v.clone(), v.clone());
    let (n1, n2) = (v.name.clone(), v.name.clone());
    let actions = view! {
        <div class="row-actions">
            {v.mounted.then(|| view! {
                <button class="btn primary sm" type="button" on:click=move |_| ask.set(Some(Ask::Folders(v1.clone())))>{tr("imp.share")}</button>
            })}
            {(!v.mounted && v.present).then(|| view! {
                <button class="btn primary sm" type="button" disabled=move || busy.get() on:click=move |_| launch(busy, post(format!("{}/mount", one(&n1))))>{tr("imp.mount")}</button>
            })}
            {(v.mounted && v.can_write && v.read_only).then(|| view! {
                <button class="btn ghost sm" type="button" on:click=move |_| ask.set(Some(Ask::Write(v2.clone())))>{tr("imp.write")}</button>
            })}
            {(v.mounted && !v.read_only).then(|| view! {
                <button class="btn ghost sm" type="button" disabled=move || busy.get() on:click=move |_| launch(busy, set_access(&n2, true))>{tr("imp.make_ro")}</button>
            })}
            <button class="btn ghost sm" type="button" on:click=move |_| ask.set(Some(Ask::Remove(v3.clone())))>{tr("imp.remove")}</button>
        </div>
    }
    .into_any();
    ui::row(vec![
        cell_two("imp.disk", v.name.clone(), [v.path.clone(), v.disks.join(", ")].into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join(" · "), false),
        cell_two("imp.contents", v.fs_type.clone(), shares, false),
        ui::cell("shares.size", "tnum", size.into_any()),
        ui::cell("col.status", "", view! { <Status tone=tone text=t(state).to_string() /> }.into_any()),
        ui::cell("", "actions-col", actions),
    ])
}

fn candidate_row(c: ImportCandidate, ask: RwSignal<Option<Ask>>) -> AnyView {
    let c2 = c.clone();
    let name = c.label.clone().unwrap_or_else(|| c.device.clone());
    let actions = if c.duplicate {
        view! { <span class="muted small">{tr("imp.duplicate")}</span> }.into_any()
    } else {
        view! {
            <div class="row-actions">
                <button class="btn primary sm" type="button" on:click=move |_| ask.set(Some(Ask::Import(c2.clone())))>{tr("imp.import")}</button>
            </div>
        }
        .into_any()
    };
    ui::row(vec![
        cell_two("imp.disk", name, c.disks.join(", "), false),
        cell_two("imp.contents", c.fs_type.clone(), c.device.clone(), false),
        ui::cell("shares.size", "tnum", i18n::bytes_si(c.size_bytes).into_any()),
        ui::cell("col.status", "", view! { <Status tone=Tone::Unknown text=t("imp.st.found").to_string() /> }.into_any()),
        ui::cell("", "actions-col", actions),
    ])
}

fn array_row(a: ImportArray, busy: RwSignal<bool>) -> AnyView {
    let url = format!("{URL}/arrays/{}/open", api::encode(&a.uuid));
    let actions = view! {
        <div class="row-actions">
            <button class="btn primary sm" type="button" disabled=move || busy.get() on:click=move |_| launch(busy, post(url.clone()))>{tr("imp.open")}</button>
        </div>
    }
    .into_any();
    ui::row(vec![
        cell_two("imp.disk", a.name.clone().unwrap_or_else(|| "RAID".into()), a.disks.join(", "), false),
        cell_two("imp.contents", "RAID".into(), t("imp.array_help").to_string(), false),
        ui::cell("shares.size", "tnum", ui::DASH.into_any()),
        ui::cell("col.status", "", view! { <Status tone=Tone::Unknown text=t("imp.st.closed").to_string() /> }.into_any()),
        ui::cell("", "actions-col", actions),
    ])
}

#[component]
fn ImportDialog(c: ImportCandidate, on_close: Callback<()>) -> impl IntoView {
    let name = RwSignal::new(c.suggested_name.clone());
    let read_only = RwSignal::new(true);
    let busy = RwSignal::new(false);
    let error = RwSignal::new(None::<String>);
    let name_err = Signal::derive(move || name.with(|n| (!valid_import_name(n)).then(|| t("imp.name_bad").to_string())));
    let uuid = StoredValue::new(c.fs_uuid.clone());
    let go = Callback::new(move |()| {
        let req = ImportRequest { fs_uuid: uuid.get_value(), name: name.get_untracked(), read_only: read_only.get_untracked() };
        launch_in(busy, error, on_close, Box::pin(async move { api::post::<_, TaskStarted>(URL, Some(&req)).await }));
    });
    let foot = move || {
        save_bar_with(SaveBar { can_save: Signal::derive(move || name_err.with(Option::is_none)), ..SaveBar::new(busy, "imp.import", on_close, go) })
    };
    let locked = c.read_only;
    let what = tf("imp.what", &[("fs", &c.fs_type), ("size", &i18n::bytes_si(c.size_bytes)), ("disks", &c.disks.join(", "))]);
    view! {
        <Modal title=tr("imp.import_title") on_close=on_close foot=foot>
            <p class="dialog-text">{what}</p>
            {ui::note(Tone::Info, icons::INFO, view! { <span>{tr("imp.safe")}</span> }.into_any())}
            {text_field("imp.name", name.into(), Callback::new(move |v: String| name.set(v.trim().to_string())), name_err, In { mono: true, maxlength: 16, ..In::default() })}
            {move || name.with(|n| valid_import_name(n)).then(|| view! { <p class="field-help">{tf("imp.where", &[("path", &import_dir(&name.get()))])}</p> })}
            {switch_lockable("imp.read_only", Some(if locked { "imp.read_only_locked" } else { "imp.read_only_help" }), read_only.into(), Callback::new(move |v| read_only.set(v)), locked)}
            {form_error(error)}
        </Modal>
    }
}

/// The folders at the top of the disk, each with the way to share it.
#[component]
fn FoldersDialog(v: ImportView, on_close: Callback<()>) -> impl IntoView {
    let list = Remote::<Vec<String>>::new(format!("{}/folders", one(&v.name)));
    let dir = StoredValue::new(v.path.clone());
    let link = move |path: String| format!("/shares?folder={}", api::encode(&path));
    let body = move || {
        let names = list.data.get().unwrap_or_default();
        let empty = names.is_empty();
        view! {
            <ul class="plain-list import-folders">
                {names.into_iter().map(|n| {
                    let href = link(format!("{}/{n}", dir.get_value()));
                    view! {
                        <li class="row">
                            <Icon icon=icons::FOLDER size=16 />
                            <span class="mono ellipsis">{n}</span>
                            <a class="btn ghost sm row-end" href=href>{tr("imp.share_this")}</a>
                        </li>
                    }
                }).collect_view()}
            </ul>
            {empty.then(|| view! { <p class="muted">{tr("imp.no_folders")}</p> })}
        }
        .into_any()
    };
    let foot = move || view! {
        <button class="btn ghost" type="button" on:click=move |_| on_close.run(())>{tr("close")}</button>
        <a class="btn ghost" href=link(dir.get_value())>{tr("imp.share_all")}</a>
    }
    .into_any();
    view! {
        <Modal title=tf("imp.folders_title", &[("name", &v.name)]) on_close=on_close foot=foot>
            <p class="dialog-text">{tr("imp.folders_text")}</p>
            {list.view(4, body)}
        </Modal>
    }
}
