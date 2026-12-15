//! B6 (part 2), restore you can rely on (`docs/backup/plan.md` "B6 (part 2) API"): the
//! restore dialog (original place or another folder chosen in a folder picker, what happens
//! to what is already there, then the task with its progress and summary), the zip download
//! of a selection or a folder, and the search by name across the versions of a job.

use leptos::prelude::*;
use leptos::task::spawn_local;
use rynas_api_types::TaskStatus;
use rynas_api_types::backup::{FindHit, FindResult, RestoreConflict, RestoreFolders, RestoreRequest, RestoreTarget, SnapshotEntry};

use crate::api;
use crate::form::{In, SaveBar, save_bar_with, segmented, text_field};
use crate::i18n::{self, t, tf, tr};
use crate::icons::{self, Icon};
use crate::tasks::{self, TaskRun};
use crate::toast::toast;
use crate::ui::{self, DlgKind, Tone, dialog};

const FOLDERS: &str = "/api/v1/backup/restic/folders";
const TARGETS: &[(&str, &str)] = &[("original", "bk.restore.original"), ("folder", "bk.restore.folder")];
const CONFLICTS: &[(&str, &str)] = &[("keep_both", "bk.rc.keep_both"), ("skip", "bk.rc.skip"), ("overwrite", "bk.rc.overwrite")];
/// Longest download address of a zip selection (proxies and browsers start refusing near
/// 8 KiB).
const MAX_ZIP_LINK: usize = 7000;
/// Versions of a search hit shown as links (the rest counted).
const HIT_VERSIONS: usize = 6;

fn conflict_of(v: &str) -> RestoreConflict {
    match v {
        "skip" => RestoreConflict::Skip,
        "overwrite" => RestoreConflict::Overwrite,
        _ => RestoreConflict::KeepBoth,
    }
}

/// The download address of a zip of `paths` of version `snapshot` (`base`: the job's or
/// added repository's URL).
pub(super) fn zip_link(base: &str, snapshot: &str, paths: &[String]) -> String {
    let mut q = format!("{base}/zip?snapshot={}", api::encode(snapshot));
    for p in paths {
        q.push_str(&format!("&path={}", api::encode(p)));
    }
    q
}

/// "Download" of the browser: the selection, or the folder shown when nothing is selected,
/// as one zip streamed by the NAS (a plain link: the browser saves it as it comes, whatever
/// its size).
pub(super) fn zip_button(base: String, snapshot: String, picked: RwSignal<Vec<String>>, folder: Signal<String>) -> AnyView {
    let href = move || {
        let sel = picked.get();
        let paths = if sel.is_empty() { vec![folder.get()] } else { sel };
        zip_link(&base, &snapshot, &paths)
    };
    let too_long = {
        let h = href.clone();
        move || h().len() > MAX_ZIP_LINK
    };
    let t2 = too_long.clone();
    view! {
        {move || {
            let label = if picked.with(Vec::is_empty) { t("bk.zip_folder").to_string() } else { tf("bk.zip_selected", &[("n", &picked.with(Vec::len).to_string())]) };
            if too_long() {
                view! { <button type="button" class="btn ghost sm" disabled=true><Icon icon=icons::DOWNLOAD size=14 />{label}</button> }.into_any()
            } else {
                view! { <a class="btn ghost sm" href=href.clone() download=""><Icon icon=icons::DOWNLOAD size=14 />{label}</a> }.into_any()
            }
        }}
        <Show when=t2.clone()>{ui::note(Tone::Warn, icons::TRIANGLE_ALERT, ui::text(t("bk.zip_too_long").to_string()))}</Show>
    }
    .into_any()
}

/// The folders a restore may write into, one level at a time; a click chooses the folder
/// and opens it. The path stays editable (a new folder is made by the restore).
fn folder_picker(folder: RwSignal<String>) -> AnyView {
    let at = RwSignal::new(String::new());
    let list = RwSignal::new(None::<Result<RestoreFolders, String>>);
    Effect::new(move |_| {
        let p = at.get();
        list.set(None);
        spawn_local(async move {
            let r = api::get::<RestoreFolders>(&format!("{FOLDERS}?path={}", api::encode(&p))).await.map_err(|e| e.text());
            if at.try_with_untracked(|c| *c == p) == Some(true) {
                list.set(Some(r));
            }
        });
    });
    let parent = move || list.with(|l| l.as_ref().and_then(|r| r.as_ref().ok()).and_then(|r| r.parent.clone()));
    let up = move |_| {
        if let Some(p) = parent() {
            if !p.is_empty() {
                folder.set(p.clone());
            }
            at.set(p);
        }
    };
    let rows = move || match list.get() {
        None => view! { <crate::ui::Skeleton lines=3 /> }.into_any(),
        Some(Err(e)) => ui::error_box_text(e, Callback::new(move |_| at.update(|_| {}))),
        Some(Ok(r)) if r.folders.is_empty() => ui::empty_line("bk.rf.none"),
        Some(Ok(r)) => {
            let top = r.path.is_empty();
            view! {
                <ul class="bk-list bk-picker-list">
                    {r.folders.into_iter().map(|f| {
                        let name = if top { f.clone() } else { f.rsplit('/').next().unwrap_or(&f).to_string() };
                        let f2 = f.clone();
                        view! {
                            <li>
                                <button type="button" class="bk-item" aria-label=ui::verb_name("bk.rf.open", &name) on:click=move |_| { folder.set(f2.clone()); at.set(f2.clone()); }>
                                    <Icon icon=icons::FOLDER size=16 />
                                    <span class="cell-main bk-wrap">{name.clone()}</span>
                                    <Icon icon=icons::CHEVRON_RIGHT size=16 />
                                </button>
                            </li>
                        }
                    }).collect_view()}
                </ul>
                {r.truncated.then(|| ui::note(Tone::Info, icons::INFO, ui::text(t("bk.rf.truncated").to_string())))}
            }
            .into_any()
        }
    };
    view! {
        {text_field(
            "bk.restore.folder_path",
            folder.into(),
            Callback::new(move |v| folder.set(v)),
            Signal::derive(|| None::<String>),
            In { mono: true, placeholder: "/volume1/restore", help: Some("bk.restore.folder_help"), maxlength: 1024, ..In::default() },
        )}
        <div class="bk-picker">
            <div class="toolbar browse-bar">
                <button type="button" class="icon-btn sm" title=tr("bk.up") aria-label=tr("bk.up") disabled=move || parent().is_none() on:click=up><Icon icon=icons::ARROW_UP size=16 /></button>
                <span class=move || if at.with(String::is_empty) { "small muted bk-where" } else { "mono small bk-where" }>{move || at.with(|a| if a.is_empty() { t("bk.rf.top").to_string() } else { a.clone() })}</span>
            </div>
            {rows}
        </div>
    }
    .into_any()
}

/// Restore of a version's paths (all without a selection) to the original place or into a
/// folder, with the choice for what is already there; then the task (progress, log, the
/// summary line) in the same dialog. `name`: the base URL of the job or added repository.
pub(super) fn restore_dialog(name: String, snapshot: String, paths: Vec<String>, close: Callback<()>) -> AnyView {
    let target = RwSignal::new("folder".to_string());
    let conflict = RwSignal::new("keep_both".to_string());
    let folder = RwSignal::new(String::new());
    let busy = RwSignal::new(false);
    let error = RwSignal::new(None::<String>);
    let running = RwSignal::new(None::<String>);
    // replacing files at the original place: an explicit confirmation
    let overwrite_ok = RwSignal::new(false);
    let original = move || target.get() == "original";
    let replaces = move || original() && conflict.get() == "overwrite";
    let count = paths.len();
    let from_drive = paths.iter().any(|p| p == "/removable" || p.starts_with("/removable/"));
    let go = move |_| {
        let to_original = target.get_untracked() == "original";
        let t2 = if to_original {
            RestoreTarget::Original
        } else {
            let f = folder.get_untracked().trim().to_string();
            if !f.starts_with('/') {
                error.set(Some(t("bk.v.restore_folder").to_string()));
                return;
            }
            RestoreTarget::Folder { path: f }
        };
        let req = RestoreRequest {
            snapshot: snapshot.clone(),
            paths: paths.clone(),
            target: t2,
            conflict: conflict_of(&conflict.get_untracked()),
            // the chosen items directly inside the folder, with their own names
            keep_paths: false,
        };
        // the original place always asks for the confirmation (?confirm=true)
        let url = format!("{name}/restore{}", if to_original { "?confirm=true" } else { "" });
        busy.set(true);
        error.set(None);
        spawn_local(async move {
            match api::start_task(&url, serde_json::to_string(&req).ok()).await {
                Ok(id) => {
                    busy.set(false);
                    running.set(Some(id));
                }
                Err(e) => {
                    busy.set(false);
                    error.set(Some(e.text()));
                }
            }
        });
    };
    let help = move || match conflict.get().as_str() {
        "skip" => "bk.rc.skip_help",
        "overwrite" => "bk.rc.overwrite_help",
        _ => "bk.rc.keep_both_help",
    };
    let form = move || {
        view! {
            <p class="dialog-text">{if count == 0 { t("bk.restore.all_text").to_string() } else { tf("bk.restore.n_text", &[("n", &count.to_string())]) }}</p>
            // issue #114: a USB drive's files have no original place on the NAS
            {(!from_drive).then(|| segmented("bk.restore.to", TARGETS, target.into(), Callback::new(move |v| { overwrite_ok.set(false); target.set(v); })))}
            {move || (!original()).then(|| folder_picker(folder))}
            {segmented("bk.rc.label", CONFLICTS, conflict.into(), Callback::new(move |v| { overwrite_ok.set(false); conflict.set(v); }))}
            <p class="small muted">{move || tr(help())}</p>
            {move || replaces().then(|| view! {
                {ui::note(Tone::Warn, icons::TRIANGLE_ALERT, view! { <span>{tr("bk.restore.original_warn")}</span> }.into_any())}
                <label class="check">
                    <input type="checkbox" prop:checked=move || overwrite_ok.get() on:change=move |ev| overwrite_ok.set(event_target_checked(&ev)) />
                    <span>{tr("bk.restore.original_confirm")}</span>
                </label>
            })}
            {crate::form::form_error(error)}
        }
        .into_any()
    };
    let body = view! {
        {move || match running.get() {
            None => form(),
            Some(id) => view! {
                <TaskRun id=id on_done=Callback::new(move |t2: rynas_api_types::TaskInfo| {
                    if t2.status == TaskStatus::Ok && t2.partial.is_none() {
                        toast(Tone::Ok, t("bk.restore.done").to_string());
                    } else if t2.status != TaskStatus::Ok {
                        toast(Tone::Err, tasks::task_error(&t2));
                    }
                }) />
            }
            .into_any(),
        }}
    }
    .into_any();
    let foot = view! {
        {move || match running.get() {
            Some(_) => view! { <button type="button" class="btn ghost" on:click=move |_| close.run(())>{tr("close")}</button> }.into_any(),
            None => save_bar_with(SaveBar {
                can_save: Signal::derive(move || !(replaces() && !overwrite_ok.get())),
                danger: Signal::derive(replaces),
                label: Signal::derive(move || if replaces() { t("bk.restore.overwrite") } else { t("bk.restore") }.to_string()),
                ..SaveBar::new(busy, "bk.restore", close, Callback::new(go.clone()))
            }),
        }}
    }
    .into_any();
    dialog(DlgKind::Normal, Signal::derive(|| t("bk.restore").to_string()), close, body, Some(foot))
}

/// Search by name across the versions of a job or added repository (`base`); a version of
/// a hit opens the browser on it at the hit's folder (`open`).
/// `q` and `found` belong to the caller: the results stay while a version is browsed.
pub(super) fn search_panel(
    base: String,
    q: RwSignal<String>,
    found: RwSignal<Option<Result<FindResult, String>>>,
    open: Callback<(SnapshotEntry, String)>,
) -> AnyView {
    let busy = RwSignal::new(false);
    // a newer search or Stop makes an older answer stale
    let round = StoredValue::new(0u32);
    // the id of the search under way on the NAS
    let running = StoredValue::new(None::<String>);
    let base = StoredValue::new(base);
    let run = move || {
        let text = q.get_untracked().trim().to_string();
        if text.is_empty() {
            return;
        }
        round.update_value(|n| *n += 1);
        let mine = round.get_value();
        // the search's name on the NAS, for Stop: fresh for each search of this page
        let id = format!("f{}-{mine}", js_sys::Date::now() as u64);
        if let Some(old) = running.get_value() {
            spawn_local(cancel_find(old));
        }
        running.set_value(Some(id.clone()));
        let url = base.with_value(|b| format!("{b}/find?q={}&id={id}", api::encode(&text)));
        busy.set(true);
        found.set(None);
        spawn_local(async move {
            let r = api::get_long::<FindResult>(&url).await.map_err(|e| e.text());
            if round.try_get_value() == Some(mine) {
                running.set_value(None);
                busy.set(false);
                found.set(Some(r));
            }
        });
    };
    let stop = move |_| {
        round.update_value(|n| *n += 1);
        // the worker on the NAS stops too, not only the wait here
        if let Some(id) = running.get_value() {
            running.set_value(None);
            spawn_local(cancel_find(id));
        }
        busy.set(false);
        found.set(None);
    };
    let results = move || match found.get() {
        None if busy.get() => view! { <crate::ui::Skeleton lines=3 /> }.into_any(),
        None => ().into_any(),
        Some(Err(e)) => ui::error_box_text(e, Callback::new(move |_| run())),
        Some(Ok(r)) if r.hits.is_empty() => view! {
            {ui::empty_line("bk.find.none")}
            {r.truncated.then(|| ui::note(Tone::Info, icons::INFO, ui::text(t("bk.find.truncated").to_string())))}
        }
        .into_any(),
        Some(Ok(r)) => {
            let summary = tf(
                "bk.find.summary",
                &[("n", &r.hits.len().to_string()), ("done", &r.versions_searched.to_string()), ("total", &r.versions_total.to_string())],
            );
            view! {
                <p class="small muted">{summary}</p>
                {r.truncated.then(|| ui::note(Tone::Info, icons::INFO, ui::text(t("bk.find.truncated").to_string())))}
                <ul class="bk-list">{r.hits.into_iter().map(|h| hit_row(h, open)).collect_view()}</ul>
            }
            .into_any()
        }
    };
    view! {
        <form class="bk-search" on:submit=move |ev| { ev.prevent_default(); run(); }>
            <div class="table-search">
                <Icon icon=icons::SEARCH size=16 />
                <input class="input" type="search" maxlength="200" placeholder=tr("bk.find.label") aria-label=tr("bk.find.label") prop:value=move || q.get() on:input=move |ev| q.set(event_target_value(&ev)) />
            </div>
            <button type="submit" class="btn sm" disabled=move || busy.get() || q.with(|s| s.trim().is_empty())>{crate::form::spinner_when(busy.into())}{tr("bk.find.go")}</button>
            {move || busy.get().then(|| view! { <button type="button" class="btn ghost sm" on:click=stop>{tr("bk.find.stop")}</button> })}
        </form>
        <p class="small muted">{tr("bk.find.help")}</p>
        {results}
    }
    .into_any()
}

/// Stops the search the NAS knows as `id` (its worker ends; nothing when it already ended).
async fn cancel_find(id: String) {
    let _ = api::post_empty::<()>(&format!("/api/v1/backup/restic/find/cancel?id={id}"), None).await;
}

/// One search hit: its path, then its newest versions (a click browses it there).
fn hit_row(h: FindHit, open: Callback<(SnapshotEntry, String)>) -> AnyView {
    // a folder opens on itself, a file on its folder
    let folder = if h.dir {
        h.path.clone()
    } else {
        h.path.rsplit_once('/').map(|(a, _)| if a.is_empty() { "/".to_string() } else { a.to_string() }).unwrap_or_else(|| "/".into())
    };
    let more = h.versions.len().saturating_sub(HIT_VERSIONS);
    let dir = h.dir;
    view! {
        <li class="bk-hit">
            <div class="bk-entry">
                <Icon icon=if dir { icons::FOLDER } else { icons::FILE } size=16 />
                <span class="bk-wrap"><span class="strong">{h.name.clone()}</span><br /><span class="mono small muted">{h.path.clone()}</span></span>
            </div>
            <div class="bk-hit-vers">
                {h.versions.into_iter().take(HIT_VERSIONS).map(|v| {
                    let when = i18n::short_when(v.time_ms);
                    let label = if dir { when.clone() } else { format!("{when} · {}", i18n::bytes(v.size)) };
                    let snap = SnapshotEntry { id: v.snapshot.clone(), time_ms: v.time_ms, ..Default::default() };
                    let f = folder.clone();
                    view! {
                        <button type="button" class="btn ghost sm tnum" aria-label=ui::verb_name("bk.find.open", &when) on:click=move |_| open.run((snap.clone(), f.clone()))>
                            <Icon icon=icons::HISTORY size=14 />{label}
                        </button>
                    }
                }).collect_view()}
                {(more > 0).then(|| view! { <span class="small muted">{tf("bk.find.more", &[("n", &more.to_string())])}</span> })}
            </div>
        </li>
    }
    .into_any()
}
