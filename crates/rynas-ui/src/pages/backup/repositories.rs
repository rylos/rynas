//! Existing repositories (B3, docs/backup/plan.md "Existing repositories" and "The job
//! definition in the repository"): a repository made by this NAS before a reinstall, by
//! another NAS or by restic on a PC, added with its destination and password
//! (`…/backup/restic/repositories`).
//!
//! - The "Repositories" section of the first tab: the added repositories, their drawer, remove.
//! - "Add existing repository" (the tab's header): the destination form of the job editor,
//!   the repositories found on this NAS' disks, the password.
//! - The drawer: what the repository holds (`…/scan`: the jobs whose description it keeps, the
//!   versions grouped by NAS and folders), browse and restore with the versions drawer,
//!   "New job here".
//! - Re-attach a found job: the plan (`…/adopt/plan`: sources mapped, problems, suggested
//!   folder mappings, editable), continue its history or start a new one (with the warning
//!   when the old NAS wrote recently), then `…/adopt` and apply; the job then waits for a
//!   confirmation in the job list.

use leptos::prelude::*;
use leptos::task::spawn_local;
use rynas_api_types::backup::{
    AdoptPlan, AdoptProblem, AdoptRequest, BackupJobCreated, FoundJob, FoundRepository, PathMapping, RepositoryAdd, RepositoryScan, RepositoryView, VersionGroup,
};
use rynas_api_types::error_codes;

use super::restic::{self, Form, Stored, VersionsOf, dest_name, source_text};
use crate::api;
use crate::form::{In, SaveBar, save_bar, save_bar_with, segmented, text_field};
use crate::i18n::{self, t, tf, tn, tr};
use crate::icons::{self, Icon};
use crate::pages::scheduler::trigger_text;
use crate::toast::{saved_applied, toast};
use crate::ui::{self, Confirm, Remote, Tone, confirm, drawer, drawer_wide};

pub(super) const REPOS: &str = "/api/v1/backup/restic/repositories";

fn repo_url(id: &str, rest: &str) -> String {
    format!("{REPOS}/{}{rest}", api::encode(id))
}

fn repo_title(r: &RepositoryView) -> String {
    if r.label.is_empty() { r.destination.summary() } else { r.label.clone() }
}

/// The section with its drawers and dialogs. `add`: the header's "Add existing repository";
/// `new_job`: the job editor for a new job into a repository (opened by the tab).
pub(super) fn section(add: RwSignal<bool>, new_job: RwSignal<Option<RepositoryView>>, diff: RwSignal<Option<(String, Vec<String>)>>) -> AnyView {
    let repos = Remote::<Vec<RepositoryView>>::new(REPOS);
    let open = RwSignal::new(None::<String>);
    let versions = RwSignal::new(None::<RepositoryView>);
    let removing = RwSignal::new(None::<RepositoryView>);
    let adopting = RwSignal::new(None::<(RepositoryView, FoundJob)>);
    let list = move || {
        let rows = repos.data.get().unwrap_or_default();
        if rows.is_empty() {
            return ui::empty_line("bk.rp.empty");
        }
        ui::table("", &["bk.rp.col.repo", "bk.col.where", "bk.rp.col.used_by", "bk.rp.col.added", ""], rows.into_iter().map(|r| repo_row(r, open, versions, removing)).collect::<Vec<_>>())
    };
    let remover = move || {
        removing.get().map(|r| {
            let busy = RwSignal::new(false);
            let error = RwSignal::new(None::<String>);
            let close = Callback::new(move |_| removing.set(None));
            let id = r.id.clone();
            confirm(Confirm {
                title: tf("bk.rp.remove_title", &[("name", &repo_title(&r))]),
                text: t("bk.rp.remove_text").to_string(),
                action: "bk.rp.remove",
                danger: true,
                extra: None,
                typed: Signal::stored(None),
                busy,
                error,
                on_confirm: Callback::new(move |_| {
                    busy.set(true);
                    let id = id.clone();
                    spawn_local(async move {
                        let r = api::delete_empty(&repo_url(&id, "")).await;
                        let _ = busy.try_set(false);
                        match r {
                            Ok(()) => {
                                toast(Tone::Ok, t("bk.rp.removed").to_string());
                                open.set(None);
                                repos.reload();
                                close.try_run(());
                            }
                            Err(e) => {
                                let _ = error.try_set(Some(e.text()));
                            }
                        }
                    });
                }),
                on_cancel: close,
            })
        })
    };
    view! {
        <div class="sec-head">
            <h3 class="mini-title">{tr("bk.rp.title")}</h3>
            <div class="sec-head-actions">
                <button type="button" class="btn ghost sm" on:click=move |_| add.set(true)>
                    <Icon icon=icons::IMPORT size=14 />{tr("bk.rp.add")}
                </button>
            </div>
        </div>
        <p class="small muted">{tr("bk.rp.help")}</p>
        {repos.view(3, list)}
        {move || add.get().then(|| add_drawer(
            Callback::new(move |r: RepositoryView| { repos.reload(); open.set(Some(r.id)); }),
            Callback::new(move |_| add.set(false)),
        ))}
        {move || open.get().map(|id| repo_drawer(id, repos, Drawers { versions, removing, adopting, new_job }, Callback::new(move |_| open.set(None))))}
        {move || versions.get().map(|r| restic::versions_drawer(
            VersionsOf { base: repo_url(&r.id, ""), title: tf("bk.versions_of", &[("name", &repo_title(&r))]), job: None, at: None },
            diff,
            Callback::new(move |_| versions.set(None)),
        ))}
        {move || adopting.get().map(|(r, j)| adopt_drawer(r, j, Callback::new(move |_| { adopting.set(None); open.set(None); repos.reload(); }), Callback::new(move |_| adopting.set(None))))}
        {remover}
    }
    .into_any()
}

/// What a repository's drawer opens.
#[derive(Clone, Copy)]
struct Drawers {
    versions: RwSignal<Option<RepositoryView>>,
    removing: RwSignal<Option<RepositoryView>>,
    adopting: RwSignal<Option<(RepositoryView, FoundJob)>>,
    new_job: RwSignal<Option<RepositoryView>>,
}

fn repo_row(r: RepositoryView, open: RwSignal<Option<String>>, versions: RwSignal<Option<RepositoryView>>, removing: RwSignal<Option<RepositoryView>>) -> AnyView {
    let title = repo_title(&r);
    let id = r.id.clone();
    let (r_ver, r_del) = (r.clone(), r.clone());
    let used = if r.used_by.is_empty() { t("bk.rp.unused").to_string() } else { r.used_by.join(", ") };
    ui::row(vec![
        ui::cell("bk.rp.col.repo", "", view! {
            <div class="cell-main">
                <button class="link-strong" on:click=move |_| open.set(Some(id.clone()))>{title.clone()}</button>
                <span class="cell-sub mono bk-wrap">{r.destination.summary()}</span>
            </div>
        }
        .into_any()),
        ui::text_cell("bk.col.where", "", dest_name(&r.destination, r.cloud_provider)),
        ui::text_cell("bk.rp.col.used_by", "", used),
        ui::text_cell("bk.rp.col.added", "tnum", i18n::short_when(r.added_ms)),
        ui::actions(view! {
            <button class="icon-btn sm" title=tr("bk.versions") aria-label=ui::verb_name("bk.versions", &title) on:click=move |_| versions.set(Some(r_ver.clone()))>
                <Icon icon=icons::HISTORY size=16 />
            </button>
            <button class="icon-btn sm danger" title=tr("bk.rp.remove") aria-label=ui::verb_name("bk.rp.remove", &title) on:click=move |_| removing.set(Some(r_del.clone()))>
                <Icon icon=icons::TRASH_2 size=16 />
            </button>
        }
        .into_any()),
    ])
}

// ------------------------------------------------------------------ add

/// "Add existing repository": the destination (the job editor's form), the repositories
/// found on this NAS for a local folder, the password. Adding opens it first (400
/// `backup_repository_locked` on a wrong password, 404 without a repository there).
fn add_drawer(added: Callback<RepositoryView>, close: Callback<()>) -> AnyView {
    let f = Form::for_repository();
    let label = RwSignal::new(String::new());
    let password = RwSignal::new(String::new());
    let pw_err = RwSignal::new(None::<String>);
    let busy = RwSignal::new(false);
    let error = RwSignal::new(None::<String>);
    let found = RwSignal::new(None::<Result<Vec<FoundRepository>, String>>);
    let finding = RwSignal::new(false);
    let find = move |_| {
        finding.set(true);
        found.set(None);
        spawn_local(async move {
            let r = api::get_long::<Vec<FoundRepository>>(&format!("{REPOS}/discover")).await.map_err(|e| e.text());
            let _ = finding.try_set(false);
            let _ = found.try_set(Some(r));
        });
    };
    let discover = move || {
        (f.kind().get() == "local").then(|| {
            let list = move || {
                found.get().map(|r| match r {
                    Err(e) => ui::err_view(e),
                    Ok(l) if l.is_empty() => ui::empty_line("bk.rp.none_found"),
                    Ok(l) => view! {
                        <ul class="bk-list">
                            {l.into_iter().map(|x| {
                                let p = x.path.clone();
                                view! {
                                    <li>
                                        <button type="button" class="bk-item" on:click=move |_| f.local_path().set(p.clone())>
                                            <Icon icon=icons::DATABASE size=16 />
                                            <span class="cell-main">
                                                <span class="mono bk-wrap">{x.path.clone()}</span>
                                                <span class="cell-sub">{tf("bk.rp.found_on", &[("place", &x.on)])}</span>
                                            </span>
                                            {x.known.then(|| ui::chip(Tone::Info, ui::text(t("bk.rp.known").to_string())))}
                                        </button>
                                    </li>
                                }
                            }).collect_view()}
                        </ul>
                    }
                    .into_any(),
                })
            };
            view! {
                <div class="field">
                    <div class="btn-row">
                        <button type="button" class="btn ghost sm" disabled=move || finding.get() on:click=find>
                            {crate::form::spinner_icon(finding.into(), icons::SEARCH)}{tr("bk.rp.find")}
                        </button>
                    </div>
                    <span class="field-help">{tr("bk.rp.find_help")}</span>
                    {list}
                </div>
            }
        })
    };
    let save = Callback::new(move |_| {
        if busy.get_untracked() {
            return;
        }
        if let Err(k) = f.check_destination() {
            error.set(Some(t(k).to_string()));
            return;
        }
        let pw = password.get_untracked();
        if pw.is_empty() {
            pw_err.set(Some(t("bk.rp.password_needed").to_string()));
            return;
        }
        let req = RepositoryAdd { label: label.get_untracked().trim().to_string(), destination: f.destination(), secrets: f.secrets(), repository_password: pw, ssh_public_key: f.ssh_public_key() };
        busy.set(true);
        error.set(None);
        pw_err.set(None);
        spawn_local(async move {
            let r = api::post_long::<_, RepositoryView>(REPOS, Some(&req)).await;
            let _ = busy.try_set(false);
            match r {
                Ok(v) => {
                    toast(Tone::Ok, t("bk.rp.added").to_string());
                    close.try_run(());
                    added.try_run(v);
                }
                Err(e) if e.code() == error_codes::BACKUP_REPOSITORY_LOCKED => {
                    let _ = pw_err.try_set(Some(e.text()));
                }
                Err(e) => {
                    let _ = error.try_set(Some(e.text()));
                }
            }
        });
    });
    let body = view! {
        <form class="form" on:submit=move |ev| { ev.prevent_default(); save.run(()); }>
            <p class="field-help">{tr("bk.rp.add_help")}</p>
            <h3 class="form-section">{tr("bk.sec.where")}</h3>
            {restic::destination_fields(f, Stored::default(), error)}
            {discover}
            <h3 class="form-section">{tr("bk.sec.encryption")}</h3>
            {text_field("bk.f.repo_password", password.into(), Callback::new(move |v| { password.set(v); pw_err.set(None); }), pw_err.into(), In { kind: "password", autocomplete: "off", help: Some("bk.rp.password_help"), ..In::default() })}
            {text_field("bk.rp.label", label.into(), Callback::new(move |v| label.set(v)), Signal::stored(None), In { maxlength: 64, help: Some("bk.rp.label_help"), ..In::default() })}
            <button type="submit" hidden=true></button>
        </form>
    }
    .into_any();
    let foot = save_bar(busy, Signal::derive(|| true), "bk.rp.add_go", close, save, error);
    drawer(Signal::derive(|| t("bk.rp.add").to_string()), close, body, foot)
}

// ------------------------------------------------------------------ drawer

/// One repository: what it is, what it holds (the scan, read when the drawer opens), browse,
/// "New job here", re-attach a found job, remove.
fn repo_drawer(id: String, repos: Remote<Vec<RepositoryView>>, d: Drawers, close: Callback<()>) -> AnyView {
    let i0 = id.clone();
    let current = Memo::new(move |_| repos.data.with(|l| l.as_ref().and_then(|l| l.iter().find(|r| r.id == i0).cloned())));
    let scan = RwSignal::new(None::<Result<RepositoryScan, String>>);
    let again = RwSignal::new(0u32);
    let i1 = id.clone();
    Effect::new(move |_| {
        again.track();
        let url = repo_url(&i1, "/scan");
        scan.set(None);
        spawn_local(async move {
            // a task (a slow repository can take longer than a request may wait): started,
            // followed, then its result read
            let r = async {
                let task = api::start_task(&url, None).await.map_err(|e| e.text())?;
                let done = crate::tasks::follow(&task).await.map_err(|e| e.text())?;
                if done.status != rynas_api_types::TaskStatus::Ok {
                    return Err(crate::tasks::task_error(&done));
                }
                api::get::<RepositoryScan>(&format!("{url}/{}", api::encode(&task))).await.map_err(|e| e.text())
            }
            .await;
            let _ = scan.try_set(Some(r));
        });
    });
    let body = move || {
        let Some(r) = current.get() else {
            return repos.gate(4).unwrap_or_else(|| ui::empty_line("bk.rp.gone"));
        };
        let (r_ver, r_job, r_adopt) = (r.clone(), r.clone(), r.clone());
        let used = if r.used_by.is_empty() { t("bk.rp.unused").to_string() } else { r.used_by.join(", ") };
        let status = view! {
            <section class="status-card">
                <dl class="kvs">
                    {ui::kv("bk.col.where", view! { <div class="cell-main"><span>{dest_name(&r.destination, r.cloud_provider)}</span><span class="cell-sub mono bk-wrap">{r.destination.summary()}</span></div> }.into_any())}
                    {ui::kv("bk.rp.col.added", ui::text(i18n::short_when(r.added_ms)))}
                    {ui::kv("bk.rp.col.used_by", ui::text(used))}
                </dl>
                <div class="btn-row">
                    <button type="button" class="btn ghost sm" on:click=move |_| d.versions.set(Some(r_ver.clone()))>
                        <Icon icon=icons::HISTORY size=14 />{tr("bk.versions")}
                    </button>
                    <button type="button" class="btn ghost sm" on:click=move |_| { close.run(()); d.new_job.set(Some(r_job.clone())); }>
                        <Icon icon=icons::PLUS size=14 />{tr("bk.rp.new_job")}
                    </button>
                </div>
            </section>
        };
        let held = move || match scan.get() {
            None => view! {
                <p class="small muted">{tr("bk.rp.scanning")}</p>
                <crate::ui::Skeleton lines=4 />
            }
            .into_any(),
            Some(Err(e)) => ui::error_box_text(e, Callback::new(move |_| again.update(|n| *n += 1))),
            Some(Ok(s)) => scan_view(s, r_adopt.clone(), d.adopting),
        };
        view! {
            {status}
            <div class="sec-head">
                <h3 class="mini-title">{tr("bk.rp.held")}</h3>
                <div class="sec-head-actions">
                    <button type="button" class="btn ghost sm" disabled=move || scan.with(Option::is_none) on:click=move |_| again.update(|n| *n += 1)>
                        <Icon icon=icons::REFRESH_CW size=14 />{tr("bk.rp.scan_again")}
                    </button>
                </div>
            </div>
            {held}
        }
        .into_any()
    };
    let title = Signal::derive(move || current.with(|r| r.as_ref().map(repo_title)).unwrap_or_default());
    let danger = ui::Danger::new("bk.rp.remove", Callback::new(move |_| if let Some(r) = current.get_untracked() { d.removing.set(Some(r)) }));
    ui::detail_drawer(title, close, true, body.into_any(), Some(danger), None)
}

/// The scan: the jobs whose description the repository keeps (re-attach), then every group
/// of versions (by NAS, job and folders).
fn scan_view(s: RepositoryScan, r: RepositoryView, adopting: RwSignal<Option<(RepositoryView, FoundJob)>>) -> AnyView {
    let jobs = if s.jobs.is_empty() {
        ui::empty_line("bk.rp.no_jobs")
    } else {
        view! {
            <ul class="bk-list">
                {s.jobs.into_iter().map(|j| {
                    let d = &j.definition;
                    let sources = d.job.sources.iter().map(source_text).collect::<Vec<_>>().join(", ");
                    let from = tf("bk.rp.job_from", &[("host", &d.hostname), ("when", &i18n::short_when(d.written_ms))]);
                    let newer = j.newer_format;
                    let (r2, j2) = (r.clone(), j.clone());
                    let name = d.job.name.clone();
                    view! {
                        <li class="bk-ver">
                            <div class="bk-item">
                                <Icon icon=icons::ARCHIVE_RESTORE size=16 />
                                <span class="cell-main">
                                    <span class="mono strong">{name.clone()}</span>
                                    {(!d.job.description.is_empty()).then(|| view! { <span class="cell-sub bk-wrap">{d.job.description.clone()}</span> })}
                                    <span class="cell-sub bk-wrap">{from}</span>
                                    <span class="cell-sub bk-wrap">{sources}</span>
                                    <span class="cell-sub tnum">{tn("bk.versions_count", u64::from(j.versions), &[])}</span>
                                    {(j.name_taken || newer).then(|| view! {
                                        <span class="chips">
                                            {j.name_taken.then(|| ui::chip(Tone::Warn, ui::text(t("bk.rp.name_taken").to_string())))}
                                            {newer.then(|| ui::chip(Tone::Err, ui::text(t("bk.rp.newer").to_string())))}
                                        </span>
                                    })}
                                </span>
                            </div>
                            <span class="bk-ver-acts">
                                <button type="button" class="btn primary sm" disabled=newer aria-label=ui::verb_name("bk.ra.go", &name)
                                    on:click=move |_| adopting.set(Some((r2.clone(), j2.clone())))>
                                    <Icon icon=icons::IMPORT size=14 />{tr("bk.ra.go")}
                                </button>
                            </span>
                        </li>
                    }
                }).collect_view()}
            </ul>
        }
        .into_any()
    };
    let groups = (!s.groups.is_empty()).then(|| ui::table("", &["bk.rp.col.host", "bk.rp.col.paths", "bk.rp.col.versions", "bk.col.newest"], s.groups.into_iter().map(group_row).collect::<Vec<_>>()));
    view! {
        <h4 class="mini-title">{tr("bk.rp.jobs")}</h4>
        <p class="small muted">{tr("bk.rp.jobs_help")}</p>
        {jobs}
        <h4 class="mini-title">{tn("bk.rp.groups", u64::from(s.total_versions), &[])}</h4>
        {groups}
    }
    .into_any()
}

fn group_row(g: VersionGroup) -> AnyView {
    let who = if g.job.is_empty() { t("bk.rp.other_writer").to_string() } else { tf("bk.rp.job_named", &[("name", &g.job)]) };
    ui::row(vec![
        ui::cell("bk.rp.col.host", "", view! { <div class="cell-main"><span class="bk-wrap">{g.hostname.clone()}</span><span class="cell-sub bk-wrap">{who}</span></div> }.into_any()),
        ui::cell("bk.rp.col.paths", "", view! { <span class="mono small bk-wrap">{g.paths.join(", ")}</span> }.into_any()),
        ui::text_cell("bk.rp.col.versions", "tnum", i18n::count(u64::from(g.versions))),
        ui::text_cell("bk.col.newest", "tnum", i18n::short_when(g.newest_ms)),
    ])
}

// ------------------------------------------------------------------ re-attach

const HISTORY: &[(&str, &str)] = &[("continue", "bk.ra.continue"), ("new", "bk.ra.new_history")];

fn problem_key(p: AdoptProblem) -> &'static str {
    match p {
        AdoptProblem::ShareMissing => "bk.ra.p.share_missing",
        AdoptProblem::FolderMissing => "bk.ra.p.folder_missing",
        AdoptProblem::AppMissing => "bk.ra.p.app_missing",
        AdoptProblem::StackMissing => "bk.ra.p.stack_missing",
    }
}

/// One folder mapping being edited.
#[derive(Clone, Copy)]
struct Mapping {
    from: RwSignal<String>,
    to: RwSignal<String>,
}

/// Re-attach `found` from `repo`: the plan (asked again after each change of the name, the
/// mappings or the history choice, with "Check the plan"), then `…/adopt` and apply.
fn adopt_drawer(repo: RepositoryView, found: FoundJob, done: Callback<()>, close: Callback<()>) -> AnyView {
    let job = found.definition.job.name.clone();
    let rename = RwSignal::new(if found.name_taken { String::new() } else { job.clone() });
    let history = RwSignal::new("continue".to_string());
    let mappings = RwSignal::new(Vec::<Mapping>::new());
    let plan = RwSignal::new(None::<Result<AdoptPlan, String>>);
    let planning = RwSignal::new(false);
    let busy = RwSignal::new(false);
    let error = RwSignal::new(None::<String>);
    let name_err = RwSignal::new(None::<String>);
    let seeded = StoredValue::new(false);
    let id = repo.id.clone();
    let j0 = StoredValue::new(job.clone());
    // exactly the definition the scan showed (another NAS may have a job of that name)
    let snap = StoredValue::new(found.snapshot.clone());
    let request = move || {
        let r = rename.get_untracked().trim().to_string();
        AdoptRequest {
            job: j0.get_value(),
            snapshot: snap.get_value(),
            rename: (!r.is_empty() && j0.with_value(|j| r != *j)).then_some(r),
            paths: mappings.get_untracked().iter().map(|m| PathMapping { from: m.from.get_untracked().trim().to_string(), to: m.to.get_untracked().trim().to_string() }).filter(|m| !m.from.is_empty()).collect(),
            continue_history: history.get_untracked() == "continue",
        }
    };
    let i1 = id.clone();
    let ask_plan = move || {
        let req = request();
        let url = repo_url(&i1, "/adopt/plan");
        planning.set(true);
        spawn_local(async move {
            let r = api::post_long::<_, AdoptPlan>(&url, Some(&req)).await.map_err(|e| e.text());
            let _ = planning.try_set(false);
            // the first plan proposes the folder mappings: they become editable rows
            if let Ok(p) = &r
                && !seeded.get_value()
            {
                seeded.set_value(true);
                if mappings.with_untracked(Vec::is_empty) && !p.suggested.is_empty() {
                    mappings.set(p.suggested.iter().map(|m| Mapping { from: RwSignal::new(m.from.clone()), to: RwSignal::new(m.to.clone()) }).collect());
                }
            }
            let _ = plan.try_set(Some(r));
        });
    };
    ask_plan();
    let ask = ask_plan.clone();
    let check = move |_| ask();

    let mapping_rows = move || {
        mappings
            .get()
            .into_iter()
            .enumerate()
            .map(|(i, m)| {
                view! {
                    <div class="form-row">
                        {text_field("bk.ra.map_from", m.from.into(), Callback::new(move |v| m.from.set(v)), Signal::stored(None), In { mono: true, placeholder: "/volume1/docs", ..In::default() })}
                        {text_field("bk.ra.map_to", m.to.into(), Callback::new(move |v| m.to.set(v)), Signal::stored(None), In { mono: true, placeholder: "/volume2/docs", ..In::default() })}
                        <div class="btn-row">
                            <button type="button" class="btn ghost sm" on:click=move |_| mappings.update(|l| { l.remove(i); })>
                                <Icon icon=icons::TRASH_2 size=14 />{tr("bk.rp.remove")}
                            </button>
                        </div>
                    </div>
                }
            })
            .collect_view()
    };

    let plan_view = move || match plan.get() {
        None => view! { <crate::ui::Skeleton lines=4 /> }.into_any(),
        Some(Err(e)) => ui::err_view(e),
        Some(Ok(p)) => {
            let problems = p.sources.iter().filter(|s| s.problem.is_some()).count();
            view! {
                {p.writer_recent.then(|| ui::note(Tone::Warn, icons::TRIANGLE_ALERT, ui::text(t("bk.ra.writer_recent").to_string())))}
                {p.name_taken.then(|| ui::note(Tone::Err, icons::CIRCLE_X, ui::text(t("bk.ra.name_taken").to_string())))}
                {(problems > 0).then(|| ui::note(Tone::Warn, icons::TRIANGLE_ALERT, ui::text(tn("bk.ra.problems", problems as u64, &[]))))}
                <ul class="bk-list">
                    {p.sources.into_iter().map(|s| {
                        let from = source_text(&s.source);
                        let to = s.becomes.as_ref().map(source_text);
                        let changed = to.as_ref().is_some_and(|t| *t != from);
                        view! {
                            <li class="bk-entry">
                                <Icon icon=if s.problem.is_some() { icons::TRIANGLE_ALERT } else { icons::CIRCLE_CHECK } size=16 />
                                <span class="cell-main">
                                    <span class="mono bk-wrap">{from}</span>
                                    {changed.then(|| view! { <span class="cell-sub mono bk-wrap">{tf("bk.ra.becomes", &[("path", &to.clone().unwrap_or_default())])}</span> })}
                                    {s.problem.map(|pr| view! { <span class="cell-sub warn-text bk-wrap">{tr(problem_key(pr))}</span> })}
                                </span>
                            </li>
                        }
                    }).collect_view()}
                </ul>
                <dl class="kvs">
                    {ui::kv("sch.col.schedule", ui::text(p.schedule.as_ref().map(trigger_text).unwrap_or_else(|| ui::DASH.into())))}
                    {(p.continues_versions > 0 && history.get_untracked() == "continue").then(|| ui::kv("bk.ra.history", ui::text(tn("bk.ra.continues", u64::from(p.continues_versions), &[]))))}
                </dl>
            }
            .into_any()
        }
    };

    let i2 = id.clone();
    let go = Callback::new(move |_| {
        if busy.get_untracked() {
            return;
        }
        let req = request();
        if req.rename.as_deref().is_some_and(|n| !super::restic::valid_name(n)) || rename.with_untracked(|r| r.trim().is_empty()) {
            name_err.set(Some(t("bk.v.name").to_string()));
            return;
        }
        let url = repo_url(&i2, "/adopt");
        busy.set(true);
        error.set(None);
        spawn_local(async move {
            match api::post_long::<_, BackupJobCreated>(&url, Some(&req)).await {
                Ok(c) => {
                    // staged: the backup and the schedule become the configuration
                    let keys = [crate::config::keys::BACKUP, crate::config::keys::SCHEDULER];
                    if crate::config::apply_now(&keys, error).await {
                        saved_applied();
                        toast(Tone::Info, tf("bk.ra.done", &[("name", &c.view.job.name)]));
                        done.try_run(());
                    }
                }
                Err(e) if e.code() == error_codes::ALREADY_EXISTS => {
                    let _ = name_err.try_set(Some(e.text()));
                }
                Err(e) => {
                    let _ = error.try_set(Some(e.text()));
                }
            }
            let _ = busy.try_set(false);
        });
    });

    let d = &found.definition;
    let from = tf("bk.ra.from_text", &[("host", &d.hostname), ("when", &i18n::short_when(d.written_ms))]);
    let body = view! {
        <form class="form" on:submit=move |ev| { ev.prevent_default(); go.run(()); }>
            <p class="field-help">{tr("bk.ra.help")}</p>
            <dl class="kvs">
                {ui::kv("bk.ra.from", ui::text(from))}
                {ui::kv("bk.col.where", view! { <span class="mono bk-wrap">{repo.destination.summary()}</span> }.into_any())}
            </dl>
            {text_field("snap.f.name", rename.into(), Callback::new(move |v| { rename.set(v); name_err.set(None); }), name_err.into(), In { mono: true, maxlength: 32, help: Some("bk.ra.name_help"), ..In::default() })}
            {segmented("bk.ra.history", HISTORY, history.into(), Callback::new(move |v| history.set(v)))}
            <p class="field-help">{move || t(if history.get() == "continue" { "bk.ra.continue_help" } else { "bk.ra.new_history_help" })}</p>
            <h3 class="form-section">{tr("bk.ra.folders")}</h3>
            <p class="field-help">{tr("bk.ra.folders_help")}</p>
            {mapping_rows}
            <div class="btn-row">
                <button type="button" class="btn ghost sm" on:click=move |_| mappings.update(|l| l.push(Mapping { from: RwSignal::new(String::new()), to: RwSignal::new(String::new()) }))>
                    <Icon icon=icons::PLUS size=14 />{tr("ids.add_folder")}
                </button>
            </div>
            <div class="sec-head">
                <h3 class="mini-title">{tr("bk.ra.plan")}</h3>
                <div class="sec-head-actions">
                    <button type="button" class="btn ghost sm" disabled=move || planning.get() on:click=check>
                        {crate::form::spinner_icon(planning.into(), icons::REFRESH_CW)}{tr("bk.ra.check")}
                    </button>
                </div>
            </div>
            {plan_view}
            <p class="small muted">{tr("bk.ra.after")}</p>
            <button type="submit" hidden=true></button>
        </form>
    }
    .into_any();
    let foot = save_bar_with(SaveBar {
        can_save: Signal::derive(move || plan.with(|p| matches!(p, Some(Ok(_)))) && !planning.get()),
        icon: Some(icons::IMPORT),
        error: Some(error),
        ..SaveBar::new(busy, "bk.ra.go", close, go)
    });
    drawer_wide(Signal::derive(move || tf("bk.ra.title", &[("name", &job)])), close, body, foot)
}
