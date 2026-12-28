//! Backup to another NAS, a disk or the cloud (D-BACKUP, `/api/v1/backup/restic/…`):
//! encrypted, deduplicated, versioned restic-format repositories.
//!
//! - The job list: destination, schedule and next run, last result, repository size and
//!   versions; Back up now, versions, integrity check, edit, delete.
//! - The job editor (one drawer, in the order of the questions): a preset for a new job
//!   (everything chosen by hand, or the settings only), what (shares, the rynas configuration,
//!   apps with their databases and hooks ([`super::restic_apps`]), other folders), where (destination type and its fields, a connection
//!   test), when, how many versions to keep, the encryption password, options.
//! - A generated repository password is shown once, with the warning that without it the
//!   backup cannot be read; the dialog closes only after "I have saved it".
//! - Versions: the snapshots of the repository, their folders, restore of files and folders
//!   to the original place or to another folder, download of one file; protect (pin) and
//!   label a version, its change list; an app's version restores the app
//!   ([`super::app_restore`]), a version with the configuration restores settings by group
//!   ([`super::config_restore`]).
//! - The job drawer (the job's name): state, restore-only banner, the last run's statistics,
//!   the run history, verification, retention and the alert / retry values it uses (B1).
//! - B1 parts live in their own modules: [`super::restic_retention`] (retention editor and
//!   timeline), [`super::restic_runs`] (runs, change lists), [`super::restic_verify`]
//!   (verification, restore-only), [`super::restic_defaults`] (global defaults, overrides).
//! - B3: cloud drives as destinations with a sign-in started on the NAS
//!   ([`super::cloud_signin`]); the destination's free space, its trend and the refusal of a
//!   run without enough space ([`super::restic_space`]); the job's description kept in the
//!   repository (Advanced); existing repositories added, browsed and their jobs re-attached
//!   ([`super::repositories`]), with a re-attached job waiting for confirmation here.

use leptos::prelude::*;
use leptos::task::spawn_local;
use rynas_api_types::backup::{
    APP_ROOT, AppBackup, BackupJob, BackupJobCreated, BackupJobRequest, CONFIG_ARCHIVE_PATH, BackupJobView, BackupSource, CheckRequest, CloudProviderId, CloudProviders, DefinitionPolicy,
    Destination, DestinationSecrets, Maintenance, NodeEntry, OwnClient, RepositoryView, RestoreTestSettings, RetentionHold, SnapshotEntry, SnapshotTagsRequest, SshKeyCreated, TestOutcome,
    TestRequest, TestResult, valid_label,
};

use super::cloud_signin::{self, SignedIn};
use super::restic_defaults::{self, OverrideDraft};
use super::restic_retention::{self, RetentionDraft};
use super::restic_space::{self, SpaceOverrides};
use super::{repositories, restic_keys, restic_runs, restic_usb, restic_verify};
use rynas_api_types::backup::RemovableBinding;
use rynas_api_types::scheduler::TaskTrigger;
use rynas_api_types::{ShareView, TaskStatus};

use crate::api;
use crate::form::{In, SaveBar, area_field, number_field, save_bar, save_bar_with, segmented, switch, text_field};
use crate::i18n::{self, t, tf, tn, tr};
use crate::icons::{self, Icon};
use crate::schedule::ScheduleEditor;
use crate::pages::scheduler::{run_status, trigger_text};
use crate::tasks;
use crate::toast::{saved_applied, saved_pending, toast};
use crate::ui::{self, Confirm, DlgKind, EmptyState, Remote, Tone, confirm, dialog, drawer};

pub(super) const JOBS: &str = "/api/v1/backup/restic/jobs";

pub(super) fn job_url(name: &str, rest: &str) -> String {
    format!("{JOBS}/{}{rest}", api::encode(name))
}

/// `[a-z0-9][a-z0-9-]{0,31}`.
pub(super) fn valid_name(n: &str) -> bool {
    let b = n.as_bytes();
    !b.is_empty() && b.len() <= 32 && (b[0].is_ascii_lowercase() || b[0].is_ascii_digit()) && b.iter().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'-')
}

fn kind_key(d: &Destination) -> &'static str {
    match d {
        Destination::Local { .. } => "bk.dest.local",
        Destination::Rest { .. } => "bk.dest.rest",
        Destination::Sftp { .. } => "bk.dest.sftp",
        Destination::S3 { .. } => "bk.dest.s3",
        Destination::B2 { .. } => "bk.dest.b2",
        Destination::Rclone { .. } => "bk.dest.rclone",
    }
}

/// The destination's kind as the lists show it: a cloud drive by its own name.
pub(super) fn dest_name(d: &Destination, cloud: Option<CloudProviderId>) -> String {
    match (d, cloud) {
        (Destination::Rclone { .. }, Some(p)) => p.display_name().to_string(),
        _ => t(kind_key(d)).to_string(),
    }
}

/// The job waits for a confirmation after a re-attach (runs refused until then).
pub(super) fn waits_confirmation(v: &BackupJobView) -> bool {
    v.status.adopted.as_ref().is_some_and(|a| a.confirmed_ms.is_none())
}

pub(super) fn source_text(s: &BackupSource) -> String {
    match s {
        BackupSource::Share { name } => name.clone(),
        BackupSource::Folder { path } => path.clone(),
        BackupSource::Config => t("bk.src.config").to_string(),
        BackupSource::App(a) => a.stack.clone(),
        BackupSource::Removable(b) => tf("bk.usb.source", &[("drive", b.display_name()), ("folder", &format!("/{}", b.folder))]),
    }
}

pub fn create_button(edit: RwSignal<Option<Option<BackupJobView>>>, defaults: RwSignal<bool>) -> AnyView {
    view! {
        {restic_defaults::defaults_button(defaults)}
        <button class="btn primary" on:click=move |_| edit.set(Some(None))>
            <Icon icon=icons::PLUS size=16 /><span class="btn-label">{tr("bk.create")}</span>
        </button>
    }
    .into_any()
}

/// The tab: the job list, the added repositories (B3) and their dialogs.
pub fn panel(edit: RwSignal<Option<Option<BackupJobView>>>, defaults: RwSignal<bool>, add_repo: RwSignal<bool>) -> AnyView {
    let jobs = Remote::<Vec<BackupJobView>>::with_config(JOBS);
    let del = RwSignal::new(None::<String>);
    let versions = RwSignal::new(None::<String>);
    let check = RwSignal::new(None::<BackupJobView>);
    let detail = RwSignal::new(None::<String>);
    // the change list open: the job and the versions of a run (one per source)
    let diff = RwSignal::new(None::<(String, Vec<String>)>);
    let shown_password = RwSignal::new(None::<String>);
    // B3: the confirmation of a re-attached job, and a new job into an added repository
    let confirming = RwSignal::new(None::<BackupJobView>);
    let from_repo = RwSignal::new(None::<RepositoryView>);
    let ctx = Ctx { jobs, edit, del, versions, check, detail, diff, confirming };
    restic_usb::follow_drives(jobs);
    // B6 (part 3): `?job=…&snapshot=…&path=…` (the file manager's "Open in Backup") opens the
    // job's versions at that version's folder, once
    let query = leptos_router::hooks::use_query_map();
    let at = RwSignal::new(None::<(String, String)>);
    let asked = StoredValue::new(false);
    Effect::new(move |_| {
        let (job, snap, path) = query.with(|q| (q.get("job"), q.get("snapshot"), q.get("path")));
        let Some(job) = job else { return };
        if asked.get_value() {
            return;
        }
        asked.set_value(true);
        at.set(snap.map(|s| (s, path.unwrap_or_else(|| "/".into()))));
        versions.set(Some(job));
    });
    let table = move || {
        if let Some(v) = jobs.gate(4) {
            return v;
        }
        let rows = jobs.data.get().unwrap_or_default();
        if rows.is_empty() {
            return view! {
                // Create is in the tab's action row: not repeated here
                <EmptyState icon=icons::ARCHIVE_RESTORE title=Signal::derive(|| t("bk.empty").to_string()) text=Signal::derive(|| t("bk.empty_text").to_string()) />
            }
            .into_any();
        }
        let offsite = rows.iter().any(|v| v.job.destination.offsite());
        view! {
            {(!offsite).then(|| ui::note(Tone::Warn, icons::TRIANGLE_ALERT, view! { <span>{tr("bk.no_offsite")}</span> }.into_any()))}
            {ui::table("", &["bk.col.job", "bk.col.where", "sch.col.schedule", "sch.col.last", "bk.col.size", "bk.sp.col", ""], rows.into_iter().map(|v| job_row(v, ctx)).collect::<Vec<_>>())}
        }
        .into_any()
    };
    let deleter = move || {
        del.get().map(|name| {
            let busy = RwSignal::new(false);
            let error = RwSignal::new(None::<String>);
            let close = Callback::new(move |_| del.set(None));
            let n = name.clone();
            confirm(Confirm {
                title: tf("bk.delete", &[("name", &name)]),
                text: t("bk.delete_text").to_string(),
                action: "delete",
                danger: true,
                // the repository password goes with the job: without a copy the versions left
                // at the destination cannot be read
                extra: Some(ui::note(Tone::Warn, icons::TRIANGLE_ALERT, view! { <span>{tr("bk.delete_password")}</span> }.into_any())),
                typed: Signal::stored(None),
                busy,
                error,
                on_confirm: Callback::new(move |_| {
                    busy.set(true);
                    let n = n.clone();
                    spawn_local(async move {
                        let r = api::delete_empty(&job_url(&n, "")).await;
                        busy.set(false);
                        match r {
                            Ok(()) => {
                                saved_pending();
                                crate::config::changed();
                                detail.set(None);
                                close.try_run(());
                            }
                            Err(e) => error.set(Some(e.text())),
                        }
                    });
                }),
                on_cancel: close,
            })
        })
    };
    view! {
        <p class="sec-note"><Icon icon=icons::INFO size=16 />{tr("bk.help")}</p>
        {table}
        {repositories::section(add_repo, from_repo, diff)}
        {move || detail.get().map(|n| job_drawer(n, ctx))}
        {deleter}
        {move || confirming.get().map(|v| confirm_dialog(v, jobs, Callback::new(move |_| confirming.set(None))))}
        {move || edit.get().map(|v| job_editor(v, None, shown_password, Callback::new(move |_| edit.set(None))))}
        {move || from_repo.get().map(|r| job_editor(None, Some(r), shown_password, Callback::new(move |_| from_repo.set(None))))}
        {move || versions.get().map(|n| {
            let of = VersionsOf { at: at.get_untracked(), ..VersionsOf::job(&n) };
            versions_drawer(of, diff, Callback::new(move |_| { at.set(None); versions.set(None); }))
        })}
        {move || check.get().map(|v| check_dialog(v, jobs, Callback::new(move |_| check.set(None))))}
        {move || diff.get().map(|(n, list)| restic_runs::diff_dialog(n, list, Callback::new(move |_| diff.set(None))))}
        {move || defaults.get().then(|| restic_defaults::defaults_drawer(Callback::new(move |_| defaults.set(false))))}
        {move || shown_password.get().map(|pw| password_dialog(pw, Callback::new(move |_| shown_password.set(None))))}
    }
    .into_any()
}

/// The tab's shared state: the list and which dialog is open.
#[derive(Clone, Copy)]
struct Ctx {
    jobs: Remote<Vec<BackupJobView>>,
    edit: RwSignal<Option<Option<BackupJobView>>>,
    del: RwSignal<Option<String>>,
    versions: RwSignal<Option<String>>,
    check: RwSignal<Option<BackupJobView>>,
    detail: RwSignal<Option<String>>,
    diff: RwSignal<Option<(String, Vec<String>)>>,
    /// B3: the confirmation of a re-attached job that is open.
    confirming: RwSignal<Option<BackupJobView>>,
}

/// Starts a run of `name` and follows it (toasts), `running` while it lasts.
fn run_job(name: String, running: RwSignal<bool>, jobs: Remote<Vec<BackupJobView>>) {
    running.set(true);
    spawn_local(async move {
        let r = api::start_task(&job_url(&name, "/run"), None).await;
        match r {
            Ok(id) => {
                toast(Tone::Info, tf("bk.run.started", &[("name", &name)]));
                let done = tasks::follow(&id).await;
                running.try_set(false);
                match done {
                    // files that could not be read: a version was made, but it is not complete
                    Ok(task) if task.is_partial() => toast(Tone::Warn, tasks::task_error(&task)),
                    Ok(task) if task.status == TaskStatus::Ok => toast(Tone::Ok, tf("bk.run.ok", &[("name", &name)])),
                    Ok(task) => toast(Tone::Err, tf("bk.run.failed", &[("name", &name), ("why", &tasks::task_error(&task))])),
                    Err(_) => {}
                }
                jobs.reload();
            }
            Err(e) => {
                running.set(false);
                toast(Tone::Err, e.text());
            }
        }
    });
}

/// The confirmation of a job re-attached from a repository (B3): what it came from, what to
/// check, then `POST …/confirm` (no configuration change, no apply).
fn confirm_dialog(v: BackupJobView, jobs: Remote<Vec<BackupJobView>>, close: Callback<()>) -> AnyView {
    let name = v.job.name.clone();
    let a = v.status.adopted.clone().unwrap_or_default();
    let busy = RwSignal::new(false);
    let error = RwSignal::new(None::<String>);
    let sources = v.job.sources.iter().map(source_text).collect::<Vec<_>>().join(", ");
    let schedule = if v.enabled { v.schedule.as_ref().map(trigger_text).unwrap_or_else(|| ui::DASH.into()) } else { t("bk.paused").to_string() };
    let extra = view! {
        <dl class="kvs">
            {ui::kv("bk.ra.from", ui::text(tf("bk.ra.from_text", &[("host", &a.from_host), ("when", &i18n::short_when(a.adopted_ms))])))}
            {ui::kv("bk.col.job", view! { <span class="bk-wrap">{sources}</span> }.into_any())}
            {ui::kv("bk.col.where", view! { <span class="mono bk-wrap">{v.job.destination.summary()}</span> }.into_any())}
            {ui::kv("sch.col.schedule", ui::text(schedule))}
        </dl>
    }
    .into_any();
    let n = name.clone();
    confirm(Confirm {
        title: tf("bk.ra.confirm_title", &[("name", &name)]),
        text: t("bk.ra.confirm_text").to_string(),
        action: "bk.ra.confirm",
        danger: false,
        extra: Some(extra),
        typed: Signal::stored(None),
        busy,
        error,
        on_confirm: Callback::new(move |_| {
            busy.set(true);
            let n = n.clone();
            spawn_local(async move {
                let r = api::post_empty::<()>(&job_url(&n, "/confirm"), None).await;
                let _ = busy.try_set(false);
                match r {
                    Ok(()) => {
                        toast(Tone::Ok, tf("bk.ra.confirmed", &[("name", &n)]));
                        jobs.reload();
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
}

/// The job's description kept in its repository (B3): when it was last stored, or why not.
fn definition_line(v: &BackupJobView) -> AnyView {
    let text = if !v.job.definition.store {
        t("bk.dn.off").to_string()
    } else {
        match &v.status.definition {
            Some(d) => tf("bk.dn.stored", &[("when", &i18n::short_when(d.written_ms))]),
            None => t("bk.dn.not_yet").to_string(),
        }
    };
    let secrets = (v.job.definition.store && v.job.definition.include_secrets).then(|| view! { <span class="cell-sub">{tr("bk.dn.with_secrets")}</span> });
    view! {
        <dl class="kvs">
            {ui::kv("bk.dn.title", view! { <div class="cell-main"><span>{text}</span>{secrets}</div> }.into_any())}
        </dl>
    }
    .into_any()
}

/// Why no old version of the job is removed, since when, and how that ends.
fn hold_note(h: &RetentionHold) -> AnyView {
    let when = i18n::short_when(h.since_ms);
    let text = tn("bk.hold.text", h.count, &[("when", &when), ("first", &h.first)]);
    let waiting = (h.waiting > 0).then(|| tn("bk.hold.waiting", u64::from(h.waiting), &[]));
    ui::note(Tone::Warn, icons::TRIANGLE_ALERT, view! {
        <div class="cell-main">
            <span class="bk-wrap">{text}</span>
            <span class="cell-sub bk-wrap">{waiting.map(|w| format!("{w} "))}{tr("bk.hold.help")}</span>
        </div>
    }.into_any())
}

/// The last result of a job: a status pill and a line under it.
fn last_view(v: &BackupJobView) -> AnyView {
    let st = &v.status;
    match (&v.last_run, &st.last_error) {
        // rynasd stopped in the middle of a run and put the system back at its next start (the
        // flag says so; the server's English sentence is only the tooltip)
        (_, Some(err)) if st.interrupted => {
            let when = st.last_end_ms.map(i18n::short_when).unwrap_or_default();
            view! { <div class="cell-main">{ui::status(Tone::Warn, t("bk.interrupted").to_string())}<span class="cell-sub bk-wrap" title=err.clone()>{tf("bk.interrupted_text", &[("when", &when)])}</span></div> }.into_any()
        }
        (_, Some(err)) if st.last_end_ms.is_some_and(|e| Some(e) != st.last_ok_ms) => {
            let when = st.last_end_ms.map(i18n::short_when).unwrap_or_default();
            view! { <div class="cell-main">{ui::status(Tone::Err, t("bk.failed").to_string())}<span class="cell-sub bk-err" title=err.clone()>{format!("{when} · {err}")}</span></div> }.into_any()
        }
        // a run started by hand is not in the scheduler's history: a success after the last
        // scheduled run counts, or a failure already fixed would show until the next one
        (Some(r), _) if st.last_ok_ms.is_none_or(|ok| ok <= r.end_ms) => {
            let (tone, text) = run_status(r);
            view! { <div class="cell-main">{ui::status(tone, text)}<span class="cell-sub tnum">{i18n::short_when(r.end_ms)}</span></div> }.into_any()
        }
        _ => match st.last_ok_ms {
            Some(ms) => view! { <div class="cell-main">{ui::status(Tone::Ok, t("sch.run.ok").to_string())}<span class="cell-sub tnum">{i18n::short_when(ms)}</span></div> }.into_any(),
            None => view! { <span class="muted">{tr("bk.never")}</span> }.into_any(),
        },
    }
}

/// The job drawer: the state with Run now and Versions, the restore-only banner, the last
/// run's statistics, the run history, verification, retention and the alert / retry values.
/// Built from the live list, so a run, a check or an acknowledge shows at once.
fn job_drawer(name: String, ctx: Ctx) -> AnyView {
    let close = Callback::new(move |_| ctx.detail.set(None));
    let running = RwSignal::new(false);
    let n0 = name.clone();
    let current = Memo::new(move |_| ctx.jobs.data.with(|l| l.as_ref().and_then(|l| l.iter().find(|v| v.job.name == n0).cloned())));
    Effect::new(move |_| {
        if current.with(|v| v.as_ref().is_some_and(|v| v.running_task.is_some())) {
            running.set(true);
        }
    });
    let folds = ui::Folds::new();
    // B6: the Recovery section's state and dialogs outlive the body's rebuilds
    let rk = restic_keys::Rk::new(name.clone(), Callback::new(move |_| ctx.jobs.reload()));
    let body = move || {
        let Some(v) = current.get() else {
            return ctx.jobs.gate(6).unwrap_or_else(|| ui::empty_line("bk.gone"));
        };
        let name = v.job.name.clone();
        let st = v.status.clone();
        let not_applied = v.pending == Some(rynas_api_types::PendingOp::Add);
        let deleting = v.pending == Some(rynas_api_types::PendingOp::Delete);
        let restore_only = st.restore_only.is_some();
        let waiting = waits_confirmation(&v);
        let (n1, n2) = (name.clone(), name.clone());
        let meta = [
            st.repository_bytes.map(i18n::bytes),
            Some(tn("bk.versions_count", u64::from(st.snapshots), &[])),
            v.next_run_ms.filter(|_| v.enabled).map(|m| tf("sch.next", &[("when", &i18n::short_when(m))])),
        ];
        let status = view! {
            <section class="status-card">
                <div class="status-card-head">
                    {last_view(&v)}
                    {restore_only.then(|| ui::status(Tone::Err, t("bk.ro.title").to_string()))}
                    {ui::pending_status(v.pending)}
                </div>
                <p class="status-meta small">{meta.into_iter().flatten().map(|m| view! { <span>{m}</span> }).collect_view()}</p>
                <div class="btn-row">
                    <button type="button" class="btn ghost sm" disabled=move || running.get() || not_applied || deleting || restore_only || waiting
                        on:click=move |_| run_job(n1.clone(), running, ctx.jobs)>
                        {crate::form::spinner_icon(running.into(), icons::PLAY)}{tr("run_now")}
                    </button>
                    <button type="button" class="btn ghost sm" disabled=not_applied on:click=move |_| ctx.versions.set(Some(n2.clone()))>
                        <Icon icon=icons::HISTORY size=14 />{tr("bk.versions")}
                    </button>
                </div>
            </section>
        };
        let banner = st.restore_only.clone().map(|ro| restic_verify::restore_only_banner(name.clone(), ro, Callback::new(move |_| ctx.jobs.reload())));
        let hold = st.retention_hold.as_ref().map(hold_note);
        // B3: re-attached from a repository, runs wait for a confirmation
        let v_confirm = v.clone();
        let adopted = st.adopted.clone().filter(|_| waiting).map(|a| {
            ui::note(Tone::Warn, icons::TRIANGLE_ALERT, view! {
                <div class="cell-main">
                    <span class="bk-wrap">{tf("bk.ra.waiting_text", &[("host", &a.from_host), ("when", &i18n::short_when(a.adopted_ms))])}</span>
                    <div class="btn-row">
                        <button type="button" class="btn primary sm" disabled=not_applied on:click=move |_| ctx.confirming.set(Some(v_confirm.clone()))>
                            <Icon icon=icons::CHECK size=14 />{tr("bk.ra.confirm")}
                        </button>
                    </div>
                </div>
            }.into_any())
        });
        let stored = definition_line(&v);
        let space = restic_space::space_card(name.clone(), st.retention_hold.as_ref().map(|h| h.first.clone()));
        let space_rules = restic_space::effective_section(&v);
        let last = st.last_run_stats.clone().map(|r| {
            let versions = r.snapshots.clone();
            let n3 = name.clone();
            view! {
                <div class="sec-head">
                    <h3 class="mini-title">{tr("sch.col.last")}</h3>
                    {(!versions.is_empty()).then(|| view! {
                        <div class="sec-head-actions">
                            <button type="button" class="btn ghost sm" on:click=move |_| ctx.diff.set(Some((n3.clone(), versions.clone())))>
                                <Icon icon=icons::FILE_DIFF size=14 />{tr("bk.diff.open")}
                            </button>
                        </div>
                    })}
                </div>
                {restic_runs::alerts_view(&r.alerts)}
                {restic_runs::stats_kvs(&r)}
            }
        });
        let v_check = v.clone();
        let check = Callback::new(move |_| ctx.check.set(Some(v_check.clone())));
        let n4 = name.clone();
        let runs = ui::fold(Some(folds), "bk.run.title", false, None, restic_runs::runs_section(name.clone(), Callback::new(move |list| ctx.diff.set(Some((n4.clone(), list))))));
        let sentences = restic_retention::sentences(&v.job.retention);
        view! {
            {status}
            {adopted}
            {banner}
            {hold}
            {last}
            <div class="folds">{runs}</div>
            {space}
            {space_rules}
            {restic_verify::section(&v, check, Signal::derive(move || running.get() || not_applied))}
            {restic_verify::restore_test_section(&v, Signal::derive(move || running.get() || not_applied || restore_only), Callback::new(move |_| ctx.jobs.reload()))}
            <div class="sec-head"><h3 class="mini-title">{tr("bk.sec.versions")}</h3></div>
            <ul class="bkr-say">{sentences.into_iter().map(|s| view! { <li>{s}</li> }).collect_view()}<li>{tr("bk.ret.say.floor")}</li></ul>
            {stored}
            {restic_defaults::effective_section(&v)}
            <div class="folds">{restic_keys::section(&v, rk)}</div>
        }
        .into_any()
    };
    let body = view! { {body} {restic_keys::dialogs(rk)} };
    let n5 = name.clone();
    let edit = move || {
        current.get().map(|v| {
            let deleting = v.pending == Some(rynas_api_types::PendingOp::Delete);
            view! {
                <button type="button" class="btn ghost" disabled=deleting on:click=move |_| { ctx.detail.set(None); ctx.edit.set(Some(Some(v.clone()))); }>
                    <Icon icon=icons::PENCIL size=16 />{tr("edit")}
                </button>
            }
        })
    };
    let danger = ui::Danger::new("delete", Callback::new(move |_| ctx.del.set(Some(n5.clone()))));
    ui::detail_drawer(Signal::derive(move || name.clone()), close, true, body.into_any(), Some(danger), Some(edit.into_any()))
}

fn job_row(v: BackupJobView, ctx: Ctx) -> AnyView {
    let name = v.job.name.clone();
    let deleting = v.pending == Some(rynas_api_types::PendingOp::Delete);
    let not_applied = v.pending == Some(rynas_api_types::PendingOp::Add);
    let restore_only = v.status.restore_only.is_some();
    let running = RwSignal::new(v.running_task.is_some());
    let n2 = name.clone();
    let run = move |_| run_job(n2.clone(), running, ctx.jobs);
    let st = v.status.clone();
    let warnings = st.last_warnings.clone();
    let held = st.retention_hold.is_some();
    let last = last_view(&v);
    let check_line = st.last_check_ms.map(|ms| {
        let ok = st.last_check_ok.unwrap_or(false);
        tf(if ok { "wa.test.at" } else { "bk.check.bad_at" }, &[("when", &i18n::short_when(ms))])
    });
    let alerts = st.last_run_stats.as_ref().map(|r| r.alerts.len()).unwrap_or(0);
    // B6: the last restore test
    let rt_line = restic_verify::restore_test_line(st.restore_test.as_ref());
    let sources = v.job.sources.iter().map(source_text).collect::<Vec<_>>().join(", ");
    let size = st.repository_bytes.map(i18n::bytes).unwrap_or_else(|| ui::DASH.into());
    let v_edit = v.clone();
    let v_check = v.clone();
    let v_confirm = v.clone();
    let waiting = waits_confirmation(&v);
    let space = restic_space::space_cell(&v);
    let where_name = dest_name(&v.job.destination, v.cloud_provider);
    let (n3, n4, n5, n6, n7, n8) = (name.clone(), name.clone(), name.clone(), name.clone(), name.clone(), name.clone());
    ui::row_class(
        vec![
            ui::cell("bk.col.job", "", view! {
                <div class="cell-main">
                    <button class="link-strong mono" on:click=move |_| ctx.detail.set(Some(n8.clone()))>{name.clone()}</button>
                    <span class="cell-sub bk-wrap">{sources}</span>
                </div>
            }
            .into_any()),
            ui::cell("bk.col.where", "", view! {
                <div class="cell-main">
                    <span>{where_name}</span>
                    <span class="cell-sub mono bk-wrap">{v.job.destination.summary()}</span>
                </div>
            }
            .into_any()),
            // issue #114: a USB job's "schedule" is its drive
            ui::cell("sch.col.schedule", "", restic_usb::drive_cell(&v).unwrap_or_else(|| view! {
                <div class="cell-main">
                    <span>{if v.enabled { v.schedule.as_ref().map(trigger_text).unwrap_or_else(|| ui::DASH.into()) } else { t("bk.paused").to_string() }}</span>
                    <span class="cell-sub tnum">{v.next_run_ms.filter(|_| v.enabled).map(|m| tf("sch.next", &[("when", &i18n::short_when(m))]))}</span>
                </div>
            }
            .into_any())),
            ui::cell("sch.col.last", "", view! {
                <div class="cell-main">
                    <div class="chips">{last}{restore_only.then(|| ui::status(Tone::Err, t("bk.ro.title").to_string()))}{held.then(|| ui::status(Tone::Warn, t("bk.hold.title").to_string()))}{ui::pending_status(v.pending)}</div>
                    {waiting.then(|| view! {
                        <div class="chips">
                            {ui::status(Tone::Warn, t("bk.ra.waiting").to_string())}
                            <button type="button" class="btn ghost sm" disabled=not_applied on:click=move |_| ctx.confirming.set(Some(v_confirm.clone()))>
                                <Icon icon=icons::CHECK size=14 />{tr("bk.ra.confirm")}
                            </button>
                        </div>
                    })}
                    {(alerts > 0).then(|| view! { <span class="cell-sub warn-text bk-wrap">{tn("bk.al.n_alerts", alerts as u64, &[])}</span> })}
                    {(!warnings.is_empty()).then(|| view! {
                        <span class="cell-sub warn-text bk-wrap">{tf("bk.warnings_n", &[("n", &warnings.len().to_string())])}</span>
                        <span class="cell-sub bk-wrap">{ui::tech_detail(warnings.join("; "))}</span>
                    })}
                </div>
            }
            .into_any()),
            ui::cell("bk.col.size", "", view! {
                <div class="cell-main">
                    <span class="tnum">{size}</span>
                    <span class="cell-sub tnum">{tn("bk.versions_count", u64::from(st.snapshots), &[])}</span>
                    <span class="cell-sub tnum">{restic_retention::short_text(&v.job.retention)}</span>
                    {check_line.map(|c| view! { <span class="cell-sub">{c}</span> })}
                    {rt_line.map(|(tone, c)| view! { <span class=if tone == Tone::Err { "cell-sub err-text bk-wrap" } else { "cell-sub bk-wrap" }>{c}</span> })}
                </div>
            }
            .into_any()),
            ui::cell("bk.sp.col", "", space),
            ui::actions(view! {
                <button class="icon-btn sm" title=tr("run_now") aria-label=ui::verb_name("run_now", &n3)
                    disabled=move || running.get() || not_applied || deleting || restore_only || waiting on:click=run>
                    {crate::form::spinner_icon(running.into(), icons::PLAY)}
                </button>
                <button class="icon-btn sm" title=tr("bk.versions") aria-label=ui::verb_name("bk.versions", &n4) disabled=not_applied
                    on:click=move |_| ctx.versions.set(Some(n4.clone()))>
                    <Icon icon=icons::HISTORY size=16 />
                </button>
                <button class="icon-btn sm" title=tr("bk.check") aria-label=ui::verb_name("bk.check", &n5) disabled=move || not_applied || running.get()
                    on:click=move |_| ctx.check.set(Some(v_check.clone()))>
                    <Icon icon=icons::SHIELD_CHECK size=16 />
                </button>
                <button class="icon-btn sm" title=tr("edit") aria-label=ui::verb_name("edit", &n6) disabled=deleting on:click=move |_| ctx.edit.set(Some(Some(v_edit.clone())))>
                    <Icon icon=icons::PENCIL size=16 />
                </button>
                <button class="icon-btn sm danger" title=tr("delete") aria-label=ui::verb_name("delete", &n7) disabled=deleting on:click=move |_| ctx.del.set(Some(n7.clone()))>
                    <Icon icon=icons::TRASH_2 size=16 />
                </button>
            }
            .into_any()),
        ],
        if !v.enabled { "muted-row" } else { "" },
    )
}

// ------------------------------------------------------------------ editor

const DESTS: &[(&str, &str)] = &[
    ("local", "bk.dest.local"),
    ("rest", "bk.dest.rest"),
    ("sftp", "bk.dest.sftp"),
    ("s3", "bk.dest.s3"),
    ("b2", "bk.dest.b2"),
    ("rclone", "bk.dest.rclone"),
];
const PW_MODES: &[(&str, &str)] = &[("generate", "bk.pw.generate"), ("own", "bk.pw.own")];
const PRESETS: &[(&str, &str)] = &[("custom", "bk.preset.custom"), ("settings", "bk.preset.settings"), ("usb", "bk.preset.usb")];

/// The editor's fields, one signal each.
#[derive(Clone, Copy)]
pub(super) struct Form {
    name: RwSignal<String>,
    description: RwSignal<String>,
    shares: RwSignal<Vec<String>>,
    config: RwSignal<bool>,
    folders: RwSignal<String>,
    /// B2: the chosen apps ([`super::restic_apps`]).
    apps: RwSignal<Vec<AppBackup>>,
    kind: RwSignal<String>,
    path: RwSignal<String>,
    url: RwSignal<String>,
    user: RwSignal<String>,
    host: RwSignal<String>,
    port: RwSignal<String>,
    folder: RwSignal<String>,
    endpoint: RwSignal<String>,
    region: RwSignal<String>,
    bucket: RwSignal<String>,
    bucket_id: RwSignal<String>,
    prefix: RwSignal<String>,
    key_id: RwSignal<String>,
    remote: RwSignal<String>,
    secret: RwSignal<String>,
    rclone_config: RwSignal<String>,
    public_key: RwSignal<String>,
    pw_mode: RwSignal<String>,
    password: RwSignal<String>,
    retention: RetentionDraft,
    verify_months: RwSignal<String>,
    limit_min: RwSignal<String>,
    /// B6: the monthly restore test (on, files, MiB).
    rt_on: RwSignal<bool>,
    rt_files: RwSignal<String>,
    rt_mib: RwSignal<String>,
    overrides: OverrideDraft,
    /// The job as loaded: what the editor does not show (B1 fields of a newer client) is
    /// kept from it.
    base: StoredValue<Option<BackupJob>>,
    use_snapshot: RwSignal<bool>,
    stop_stacks: RwSignal<String>,
    excludes: RwSignal<String>,
    bandwidth: RwSignal<String>,
    prune_days: RwSignal<String>,
    check_days: RwSignal<String>,
    read_pct: RwSignal<String>,
    enabled: RwSignal<bool>,
    /// B3: a cloud drive's sign-in made in this editor (its id goes in `secrets.cloud_session`).
    cloud_session: RwSignal<Option<SignedIn>>,
    /// The remote name of the drive the job already uses (`rynas-drive-…` of its stored
    /// configuration), and the folder on the drive.
    cloud_remote: RwSignal<String>,
    cloud_stored: StoredValue<Option<CloudProviderId>>,
    cloud_folder: RwSignal<String>,
    /// The next sign-in: the user's own app instead of rclone's, Google Drive's whole drive.
    own_client: RwSignal<bool>,
    client_id: RwSignal<String>,
    client_secret: RwSignal<String>,
    whole_drive: RwSignal<bool>,
    /// Issue #114: the job backs up a USB drive (its only source), and the drive bound.
    usb_mode: RwSignal<bool>,
    usb: RwSignal<Option<RemovableBinding>>,
    /// The form adds a repository that exists (B3): its cloud folder is read, not created.
    existing: StoredValue<bool>,
    /// B3: an added repository whose secrets the job takes (`secrets.from_repository`).
    from_repository: StoredValue<Option<String>>,
    /// B3: the job's description kept in its repository, and the destination's secrets in it.
    def_store: RwSignal<bool>,
    def_secrets: RwSignal<bool>,
    space: SpaceOverrides,
}

/// The editor's choices of destination that are cloud drives (the value is rclone's type).
fn cloud_kind(kind: &str) -> Option<CloudProviderId> {
    CloudProviderId::from_rclone_type(kind)
}

fn s(v: impl Into<String>) -> RwSignal<String> {
    RwSignal::new(v.into())
}

impl Form {
    /// The editor of `v` (a new job without), or a new job into the added repository `repo`.
    pub(super) fn from(v: Option<&BackupJobView>, repo: Option<&RepositoryView>) -> Self {
        let j = v.map(|v| v.job.clone());
        let r = j.as_ref().map(|j| j.retention).unwrap_or_default();
        let m = j.as_ref().map(|j| j.maintenance).unwrap_or_default();
        let f = Form {
            name: s(j.as_ref().map(|j| j.name.clone()).unwrap_or_default()),
            description: s(j.as_ref().map(|j| j.description.clone()).unwrap_or_default()),
            shares: RwSignal::new(j.as_ref().map(|j| j.sources.iter().filter_map(|s| if let BackupSource::Share { name } = s { Some(name.clone()) } else { None }).collect()).unwrap_or_default()),
            config: RwSignal::new(j.as_ref().is_none_or(|j| j.sources.contains(&BackupSource::Config))),
            folders: s(j
                .as_ref()
                .map(|j| j.sources.iter().filter_map(|s| if let BackupSource::Folder { path } = s { Some(path.clone()) } else { None }).collect::<Vec<_>>().join("\n"))
                .unwrap_or_default()),
            apps: RwSignal::new(j.as_ref().map(|j| j.sources.iter().filter_map(|s| if let BackupSource::App(a) = s { Some(a.clone()) } else { None }).collect()).unwrap_or_default()),
            kind: s("local"),
            path: s(""),
            url: s(""),
            user: s(""),
            host: s(""),
            port: s("22"),
            folder: s(""),
            endpoint: s(""),
            region: s(""),
            bucket: s(""),
            bucket_id: s(""),
            prefix: s(""),
            key_id: s(""),
            remote: s(""),
            secret: s(""),
            rclone_config: s(""),
            public_key: s(j.as_ref().map(|j| j.ssh_public_key.clone()).unwrap_or_default()),
            pw_mode: s("generate"),
            password: s(""),
            retention: RetentionDraft::new(&r),
            verify_months: s(m.verify_months.to_string()),
            limit_min: s((m.check_time_limit_s / 60).to_string()),
            rt_on: RwSignal::new(j.as_ref().is_none_or(|j| j.restore_test.enabled)),
            rt_files: s(j.as_ref().map(|j| j.restore_test.files).unwrap_or(RestoreTestSettings::default().files).to_string()),
            rt_mib: s(j.as_ref().map(|j| j.restore_test.max_mib).unwrap_or(RestoreTestSettings::default().max_mib).to_string()),
            overrides: OverrideDraft::new(&j.as_ref().map(|j| j.overrides).unwrap_or_default(), &v.map(|v| v.effective).unwrap_or_default()),
            base: StoredValue::new(j.clone()),
            use_snapshot: RwSignal::new(j.as_ref().is_none_or(|j| j.use_snapshot)),
            stop_stacks: s(j.as_ref().map(|j| j.stop_stacks.join(", ")).unwrap_or_default()),
            excludes: s(j.as_ref().map(|j| j.excludes.join("\n")).unwrap_or_default()),
            bandwidth: s(j.as_ref().map(|j| j.bandwidth_kib.to_string()).unwrap_or_else(|| "0".into())),
            prune_days: s(m.prune_every_days.to_string()),
            check_days: s(m.check_every_days.to_string()),
            read_pct: s(m.check_read_percent.to_string()),
            enabled: RwSignal::new(v.is_none_or(|v| v.enabled)),
            cloud_session: RwSignal::new(None),
            cloud_remote: s(""),
            cloud_stored: StoredValue::new(None),
            cloud_folder: s(""),
            own_client: RwSignal::new(false),
            client_id: s(""),
            client_secret: s(""),
            // a repository another program made on Google Drive needs the whole drive
            whole_drive: RwSignal::new(repo.is_some()),
            usb_mode: RwSignal::new(j.as_ref().is_some_and(|j| j.sources.iter().any(|s| matches!(s, BackupSource::Removable(_))))),
            usb: RwSignal::new(j.as_ref().and_then(|j| j.sources.iter().find_map(|s| if let BackupSource::Removable(b) = s { Some(b.clone()) } else { None }))),
            existing: StoredValue::new(false),
            from_repository: StoredValue::new(repo.map(|r| r.id.clone())),
            def_store: RwSignal::new(j.as_ref().is_none_or(|j| j.definition.store)),
            def_secrets: RwSignal::new(j.as_ref().is_some_and(|j| j.definition.include_secrets)),
            space: SpaceOverrides::new(&j.as_ref().map(|j| j.overrides).unwrap_or_default(), &v.map(|v| v.effective.space).unwrap_or_default()),
        };
        if let Some(j) = &j {
            f.set_destination(&j.destination, v.and_then(|v| v.cloud_provider));
        } else if let Some(r) = repo {
            f.set_destination(&r.destination, r.cloud_provider);
        }
        f
    }

    /// The destination's fields from `d`; a cloud drive's remote is split into the stored
    /// section's name and the folder.
    fn set_destination(&self, d: &Destination, cloud: Option<CloudProviderId>) {
        let f = self;
        {
            match d {
                Destination::Rclone { remote } if cloud.is_some() => {
                    let (name, folder) = remote.split_once(':').unwrap_or((remote.as_str(), ""));
                    f.kind.set(cloud.map(CloudProviderId::rclone_type).unwrap_or("rclone").into());
                    f.cloud_remote.set(name.to_string());
                    f.cloud_stored.set_value(cloud);
                    f.cloud_folder.set(folder.to_string());
                    f.remote.set(remote.clone());
                }
                Destination::Local { path } => {
                    f.kind.set("local".into());
                    f.path.set(path.clone());
                }
                Destination::Rest { url, user } => {
                    f.kind.set("rest".into());
                    f.url.set(url.clone());
                    f.user.set(user.clone());
                }
                Destination::Sftp { host, port, user, path } => {
                    f.kind.set("sftp".into());
                    f.host.set(host.clone());
                    f.port.set(port.to_string());
                    f.user.set(user.clone());
                    f.folder.set(path.clone());
                }
                Destination::S3 { endpoint, region, bucket, prefix, access_key_id } => {
                    f.kind.set("s3".into());
                    f.endpoint.set(endpoint.clone());
                    f.region.set(region.clone());
                    f.bucket.set(bucket.clone());
                    f.prefix.set(prefix.clone());
                    f.key_id.set(access_key_id.clone());
                }
                Destination::B2 { bucket, bucket_id, prefix, key_id } => {
                    f.kind.set("b2".into());
                    f.bucket.set(bucket.clone());
                    f.bucket_id.set(bucket_id.clone());
                    f.prefix.set(prefix.clone());
                    f.key_id.set(key_id.clone());
                }
                Destination::Rclone { remote } => {
                    f.kind.set("rclone".into());
                    f.remote.set(remote.clone());
                }
            }
        }
    }

    pub(super) fn destination(&self) -> Destination {
        let g = |s: RwSignal<String>| s.get_untracked().trim().to_string();
        match self.kind.get_untracked().as_str() {
            "rest" => Destination::Rest { url: g(self.url), user: g(self.user) },
            "sftp" => Destination::Sftp { host: g(self.host), port: g(self.port).parse().unwrap_or(22), user: g(self.user), path: g(self.folder) },
            "s3" => Destination::S3 { endpoint: g(self.endpoint), region: g(self.region), bucket: g(self.bucket), prefix: g(self.prefix), access_key_id: g(self.key_id) },
            "b2" => Destination::B2 { bucket: g(self.bucket), bucket_id: g(self.bucket_id), prefix: g(self.prefix), key_id: g(self.key_id) },
            "rclone" => Destination::Rclone { remote: g(self.remote) },
            k => match cloud_kind(k) {
                Some(p) => {
                    let remote = self.signed_in(p).map(|s| s.account.remote_name).or_else(|| self.stored_remote(p)).unwrap_or_default();
                    Destination::Rclone { remote: format!("{remote}:{}", g(self.cloud_folder).trim_matches('/')) }
                }
                None => Destination::Local { path: g(self.path) },
            },
        }
    }

    /// The sign-in made in this editor for drive `p`.
    fn signed_in(&self, p: CloudProviderId) -> Option<SignedIn> {
        self.cloud_session.with_untracked(|s| s.clone().filter(|s| s.account.provider == p))
    }

    /// The stored configuration's section name when the job (or repository) is on drive `p`.
    fn stored_remote(&self, p: CloudProviderId) -> Option<String> {
        (self.cloud_stored.get_value() == Some(p)).then(|| self.cloud_remote.get_untracked()).filter(|r| !r.is_empty())
    }

    /// What a cloud drive still lacks: a sign-in (or the one the job has), a folder.
    pub(super) fn check_destination(&self) -> Result<(), &'static str> {
        if let Some(p) = cloud_kind(&self.kind.get_untracked()) {
            if self.signed_in(p).is_none() && self.stored_remote(p).is_none() {
                return Err("bk.v.cloud_signin");
            }
            if self.cloud_folder.with_untracked(|f| f.trim().trim_matches('/').is_empty()) {
                return Err("bk.v.cloud_folder");
            }
        }
        Ok(())
    }

    pub(super) fn secrets(&self) -> DestinationSecrets {
        let kind = self.kind.get_untracked();
        let cloud = cloud_kind(&kind);
        DestinationSecrets {
            password: self.secret.get_untracked(),
            // a cloud drive's configuration comes from its sign-in, never pasted
            rclone_config: if cloud.is_some() { String::new() } else { self.rclone_config.get_untracked() },
            cloud_session: cloud.and_then(|p| self.signed_in(p)).map(|s| s.id).unwrap_or_default(),
            from_repository: self.from_repository.get_value().unwrap_or_default(),
        }
    }

    /// An empty destination form for adding an existing repository (B3): Google Drive asks
    /// for the whole drive there (another program's folders).
    pub(super) fn for_repository() -> Self {
        let f = Form::from(None, None);
        f.whole_drive.set(true);
        f.existing.set_value(true);
        f
    }

    /// The SFTP public key of the pair made in the form.
    pub(super) fn ssh_public_key(&self) -> String {
        self.public_key.get_untracked().trim().to_string()
    }

    /// Kind of destination chosen (`local`, `sftp`, a cloud drive's rclone type…).
    pub(super) fn kind(&self) -> RwSignal<String> {
        self.kind
    }

    /// The local folder field (filled by the repositories found on this NAS).
    pub(super) fn local_path(&self) -> RwSignal<String> {
        self.path
    }

    /// The next sign-in's own app, when the user gives one.
    fn own_client(&self) -> Option<OwnClient> {
        let id = self.client_id.get_untracked().trim().to_string();
        (self.own_client.get_untracked() && !id.is_empty()).then(|| OwnClient { client_id: id, client_secret: self.client_secret.get_untracked().trim().to_string() })
    }

    fn job(&self) -> Result<BackupJob, &'static str> {
        let name = self.name.get_untracked().trim().to_string();
        if !valid_name(&name) {
            return Err("bk.v.name");
        }
        self.check_destination()?;
        // issue #114: a USB drive is the job's only source
        let usb = self.usb_mode.get_untracked().then(|| self.usb.get_untracked());
        let mut sources: Vec<BackupSource> = match usb.clone() {
            Some(None) => return Err("bk.v.usb"),
            Some(Some(b)) => {
                if b.fs_uuid.is_empty() {
                    return Err("bk.v.usb");
                }
                if b.folder.split('/').any(|c| c == "..") {
                    return Err("bk.v.usb_folder");
                }
                vec![BackupSource::Removable(b)]
            }
            None => Vec::new(),
        };
        if usb.is_none() {
            sources.extend(self.shares.get_untracked().into_iter().map(|name| BackupSource::Share { name }));
            for l in self.folders.get_untracked().lines().map(str::trim).filter(|l| !l.is_empty()) {
                if !l.starts_with('/') {
                    return Err("bk.v.folder");
                }
                sources.push(BackupSource::Folder { path: l.to_string() });
            }
            if self.config.get_untracked() {
                sources.push(BackupSource::Config);
            }
            // B2: the chosen apps, each with every field it was loaded with
            sources.extend(self.apps.get_untracked().into_iter().map(BackupSource::App));
        }
        if sources.is_empty() {
            return Err("bk.v.sources");
        }
        let n = |s: RwSignal<String>| s.get_untracked().trim().parse::<u32>().unwrap_or(0);
        let retention = self.retention.value();
        if retention.is_empty() {
            return Err("bk.v.retention");
        }
        if untrack(|| self.retention.needs_cap()) {
            return Err("bk.v.thin_cap");
        }
        // a rotation window is read by the scheduled checks
        if n(self.verify_months) > 0 && n(self.check_days) == 0 {
            return Err("bk.v.window_check");
        }
        let list = |s: RwSignal<String>, sep: char| s.get_untracked().split(sep).map(|x| x.trim().to_string()).filter(|x| !x.is_empty()).collect::<Vec<_>>();
        let base = self.base.get_value();
        // fields this editor does not show are kept from the job
        #[allow(clippy::needless_update)]
        let maintenance = Maintenance {
            prune_every_days: n(self.prune_days).max(1),
            check_every_days: n(self.check_days),
            check_read_percent: n(self.read_pct).min(100) as u8,
            verify_months: n(self.verify_months),
            check_time_limit_s: n(self.limit_min).saturating_mul(60),
            ..base.as_ref().map(|j| j.maintenance).unwrap_or_default()
        };
        // the loaded job with the shown fields written over it: fields this editor does not
        // know stay as they are
        let mut job = base.unwrap_or_else(|| BackupJob {
            name: String::new(),
            description: String::new(),
            sources: Vec::new(),
            destination: Destination::Local { path: String::new() },
            retention,
            maintenance,
            excludes: Vec::new(),
            use_snapshot: true,
            stop_stacks: Vec::new(),
            bandwidth_kib: 0,
            sealed: None,
            ssh_public_key: String::new(),
            overrides: Default::default(),
            definition: Default::default(),
            adoption: None,
            restore_test: Default::default(),
        });
        job.name = name;
        job.description = self.description.get_untracked().trim().to_string();
        job.sources = sources;
        job.destination = self.destination();
        job.retention = retention;
        job.maintenance = maintenance;
        job.excludes = list(self.excludes, '\n');
        job.use_snapshot = self.use_snapshot.get_untracked();
        job.stop_stacks = list(self.stop_stacks, ',');
        job.bandwidth_kib = n(self.bandwidth);
        job.restore_test = RestoreTestSettings { enabled: self.rt_on.get_untracked(), files: n(self.rt_files), max_mib: n(self.rt_mib) };
        if job.restore_test.invalid().is_some() {
            return Err("bk.rtest.v.limits");
        }
        job.sealed = None;
        job.ssh_public_key = self.public_key.get_untracked().trim().to_string();
        job.overrides = self.overrides.value();
        self.space.apply(&mut job.overrides);
        #[allow(clippy::needless_update)]
        let definition = DefinitionPolicy { store: self.def_store.get_untracked(), include_secrets: self.def_store.get_untracked() && self.def_secrets.get_untracked(), ..job.definition };
        job.definition = definition;
        Ok(job)
    }
}

fn field(label: &'static str, sig: RwSignal<String>, o: In) -> AnyView {
    text_field(label, sig.into(), Callback::new(move |v| sig.set(v)), Signal::derive(|| None::<String>), o)
}

/// Shortcuts below a local folder: a segmented choice of the volumes (the system volume
/// included, D-ROOTVOL) filling `<volume folder>/backup`, and the same-disk note when the
/// folder is in the system volume and that is on the system disk.
fn place_picks(path: RwSignal<String>) -> AnyView {
    use rynas_api_types::storage::{SYSTEM_VOLUME_DIR, VolumePlace};
    let places = Remote::<Vec<VolumePlace>>::new(crate::places::PATH);
    let own_disk = move || places.data.with(|p| p.iter().flatten().any(|p| p.system && !p.on_system_disk()));
    let in_system = move || path.with(|p| p.strip_prefix(SYSTEM_VOLUME_DIR).is_some_and(|r| r.starts_with('/'))) && !own_disk();
    let on = Callback::new(move |v: VolumePlace| path.with(|p| p.strip_prefix(v.path.as_str()).is_some_and(|r| r.starts_with('/'))));
    let pick = Callback::new(move |v: VolumePlace| path.set(format!("{}/backup", v.path)));
    view! {
        {move || places.data.with(|p| p.as_ref().filter(|p| !p.is_empty()).map(|p| crate::places::picker("bk.f.path_on", p.clone(), on, pick)))}
        {move || in_system().then(|| ui::note(Tone::Warn, icons::TRIANGLE_ALERT, ui::text(t("bk.f.same_disk").to_string())))}
    }
    .into_any()
}

/// What the server already keeps for the destination (fields left empty keep it).
#[derive(Clone, Copy, Default)]
pub(super) struct Stored {
    pub secret: bool,
    pub rclone: bool,
}

/// The destination choice and its fields, shared by the job editor and "Add existing
/// repository": the kinds, the cloud drives by name, "Other rclone remote".
pub(super) fn destination_fields(f: Form, stored: Stored, error: RwSignal<Option<String>>) -> AnyView {
    let keygen = RwSignal::new(false);
    // a new pair replaces the key already on the server's authorized_keys: asked first
    let regen_ask = RwSignal::new(false);
    let gen_key = move |_| {
        if !f.public_key.with_untracked(String::is_empty) && !regen_ask.get_untracked() {
            regen_ask.set(true);
            return;
        }
        regen_ask.set(false);
        keygen.set(true);
        spawn_local(async move {
            let r = api::post::<(), SshKeyCreated>("/api/v1/backup/restic/ssh-key", None).await;
            keygen.set(false);
            match r {
                Ok(k) => f.public_key.set(k.public_key),
                Err(e) => error.set(Some(e.text())),
            }
        });
    };
    let copy_key = move |_| {
        let k = f.public_key.get_untracked();
        // the shared copy (also on a plain-HTTP LAN address, where the Clipboard API is missing)
        if ui::copy_text(&k) {
            toast(Tone::Ok, t("bk.copied").to_string());
        }
    };
    let secret_help = if stored.secret { "bk.f.secret_kept" } else { "bk.f.secret_help" };
    let has_rclone = stored.rclone;
    let kind_select = {
        let id = crate::form::fid();
        let opt = move |v: &'static str, label: String| view! { <option value=v selected=move || f.kind.with(|k| k == v)>{label}</option> };
        view! {
            <div class="field">
                <label class="field-label" for=id.clone()>{tr("bk.f.dest")}</label>
                <select id=id class="input" on:change=move |ev| f.kind.set(event_target_value(&ev))>
                    {DESTS.iter().filter(|(v, _)| *v != "rclone").map(|(v, k)| opt(v, t(k).to_string())).collect_view()}
                    <optgroup label=tr("bk.dest.cloud")>
                        {CloudProviderId::ALL.into_iter().map(|p| opt(p.rclone_type(), p.display_name().to_string())).collect_view()}
                        {opt("rclone", t("bk.dest.rclone").to_string())}
                    </optgroup>
                </select>
            </div>
        }
    };
    let fields = move || match f.kind.get().as_str() {
        "rest" => view! {
            {field("bk.f.url", f.url, In { mono: true, placeholder: "https://nas2.lan:8000/nas1", help: Some("bk.f.url_help"), ..In::default() })}
            <div class="form-row">
                {field("bk.f.user", f.user, In { autocomplete: "off", ..In::default() })}
                {field("bk.f.password", f.secret, In { kind: "password", autocomplete: "new-password", help: Some(secret_help), ..In::default() })}
            </div>
        }
        .into_any(),
        "sftp" => view! {
            <div class="form-row">
                {field("bk.f.host", f.host, In { mono: true, placeholder: "192.168.1.20", ..In::default() })}
                {field("bk.f.port", f.port, In { kind: "number", ..In::default() })}
            </div>
            <div class="form-row">
                {field("bk.f.user", f.user, In::default())}
                {field("bk.f.folder", f.folder, In { mono: true, placeholder: "/volume1/backup/nas1", ..In::default() })}
            </div>
            <div class="field">
                <span class="field-label">{tr("bk.f.ssh_key")}</span>
                {move || {
                    let k = f.public_key.get();
                    if k.is_empty() {
                        view! { <span class="field-help">{tr("bk.f.ssh_key_help")}</span> }.into_any()
                    } else {
                        view! { <code class="secret">{k}</code><span class="field-help">{tr("bk.f.ssh_key_paste")}</span> }.into_any()
                    }
                }}
                <div class="btn-row">
                    <button type="button" class="btn ghost sm" disabled=move || keygen.get() on:click=gen_key>
                        {crate::form::spinner(keygen)}<Icon icon=icons::KEY size=14 />{tr("bk.f.ssh_generate")}
                    </button>
                    <button type="button" class="btn ghost sm" disabled=move || f.public_key.with(String::is_empty) on:click=copy_key>
                        <Icon icon=icons::COPY size=14 />{tr("bk.copy")}
                    </button>
                </div>
                <Show when=move || regen_ask.get()>
                    {ui::note(Tone::Warn, icons::TRIANGLE_ALERT, view! {
                        <div class="cell-main">
                            <span>{tr("bk.f.ssh_replace")}</span>
                            <div class="btn-row">
                                <button type="button" class="btn danger sm" on:click=gen_key>{tr("bk.f.ssh_replace_go")}</button>
                                <button type="button" class="btn ghost sm" on:click=move |_| regen_ask.set(false)>{tr("cancel")}</button>
                            </div>
                        </div>
                    }.into_any())}
                </Show>
            </div>
        }
        .into_any(),
        "s3" => view! {
            {field("bk.f.endpoint", f.endpoint, In { mono: true, placeholder: "https://s3.example.com", help: Some("bk.f.endpoint_help"), ..In::default() })}
            <div class="form-row">
                {field("bk.f.bucket", f.bucket, In { mono: true, ..In::default() })}
                {field("bk.f.region", f.region, In { mono: true, placeholder: "us-east-1", ..In::default() })}
            </div>
            {field("bk.f.prefix", f.prefix, In { mono: true, placeholder: "nas1", ..In::default() })}
            <div class="form-row">
                {field("bk.f.access_key", f.key_id, In { mono: true, ..In::default() })}
                {field("bk.f.secret_key", f.secret, In { kind: "password", autocomplete: "new-password", help: Some(secret_help), ..In::default() })}
            </div>
        }
        .into_any(),
        "b2" => view! {
            <div class="form-row">
                {field("bk.f.bucket", f.bucket, In { mono: true, ..In::default() })}
                {field("bk.f.bucket_id", f.bucket_id, In { mono: true, ..In::default() })}
            </div>
            {field("bk.f.prefix", f.prefix, In { mono: true, placeholder: "nas1", ..In::default() })}
            <div class="form-row">
                {field("bk.f.key_id", f.key_id, In { mono: true, ..In::default() })}
                {field("bk.f.app_key", f.secret, In { kind: "password", autocomplete: "new-password", help: Some(secret_help), ..In::default() })}
            </div>
        }
        .into_any(),
        "rclone" => view! {
            {field("bk.f.remote", f.remote, In { mono: true, placeholder: "remote:backup/nas1", help: Some("bk.f.remote_help"), ..In::default() })}
            {area_field("bk.f.rclone_config", f.rclone_config.into(), Callback::new(move |v| f.rclone_config.set(v)), Some(if has_rclone { "bk.f.rclone_kept" } else { "bk.f.rclone_help" }), "[remote]\ntype = …\ntoken = {…}")}
        }
        .into_any(),
        k => match cloud_kind(k) {
            Some(p) => cloud_fields(f, p),
            None => view! {
                {field("bk.f.path", f.path, In { mono: true, placeholder: "/media/usb1/backup", help: Some("bk.f.path_help"), ..In::default() })}
                {place_picks(f.path)}
            }
            .into_any(),
        },
    };
    view! { {kind_select}{fields} }.into_any()
}

/// The steps to make an own client ID for Google Drive (rclone's guide).
const DRIVE_CLIENT_GUIDE: &str = "https://rclone.org/drive/#making-your-own-client-id";

/// A cloud drive: rclone on this NAS, the account (sign in, or the one the job has, "Sign in
/// again"), the folder on the drive, and the next sign-in's options.
fn cloud_fields(f: Form, p: CloudProviderId) -> AnyView {
    let providers = Remote::<CloudProviders>::new(format!("{}/providers", cloud_signin::CLOUD));
    let unsupported = move || providers.data.with(|d| d.as_ref().filter(|d| !d.supported).map(|d| d.rclone_version.clone()));
    let open = RwSignal::new(false);
    let name = p.display_name();
    let account = move || {
        let session = f.cloud_session.get().filter(|s| s.account.provider == p);
        let stored = (f.cloud_stored.get_value() == Some(p)).then(|| f.cloud_remote.get()).filter(|r| !r.is_empty());
        let (text, remote, again) = match (session, stored) {
            (Some(s), _) => (tf("bk.cs.signed_in", &[("name", name)]), Some(s.account.remote_name), true),
            (None, Some(r)) => (tf("bk.cs.signed_in_stored", &[("name", name)]), Some(r), true),
            (None, None) => (tf("bk.cs.not_signed_in", &[("name", name)]), None, false),
        };
        view! {
            <div class="field">
                <span class="field-label">{tr("bk.cs.account")}</span>
                <div class="cell-main">
                    <span>{text}</span>
                    {remote.map(|r| view! { <span class="cell-sub mono bk-wrap">{r}</span> })}
                </div>
                <div class="btn-row">
                    <button type="button" class=if again { "btn ghost sm" } else { "btn primary sm" } disabled=move || unsupported().is_some() on:click=move |_| open.set(true)>
                        <Icon icon=icons::KEY size=14 />{if again { t("session.renew").to_string() } else { tf("bk.cs.title", &[("name", name)]) }}
                    </button>
                </div>
                {(!again).then(|| view! { <span class="field-help">{tr("bk.cs.how")}</span> })}
            </div>
        }
    };
    view! {
        {move || unsupported().map(|v| {
            let text = match v {
                Some(v) => tf("bk.cs.rclone_old", &[("version", &v), ("min", rynas_api_types::backup::RCLONE_MIN_VERSION)]),
                None => t("bk.cs.rclone_missing").to_string(),
            };
            ui::note(Tone::Warn, icons::TRIANGLE_ALERT, ui::text(text))
        })}
        // rclone's shared app for this provider is being retired: steer to an own client ID
        {move || (p == CloudProviderId::Drive && !f.own_client.get()).then(|| ui::note(Tone::Warn, icons::TRIANGLE_ALERT, view! {
            <span>{move || format!("{} ", t("bk.cs.drive_shared"))}</span>
            <a href=DRIVE_CLIENT_GUIDE target="_blank" rel="noopener noreferrer">{tr("bk.cs.drive_guide")}</a>
        }.into_any()))}
        {account}
        {field("bk.cs.folder", f.cloud_folder, In { mono: true, placeholder: "rynas/nas1", help: Some(if f.existing.get_value() { "bk.rp.folder_help" } else { "bk.cs.folder_help" }), ..In::default() })}
        {ui::fold(None, "bk.cs.options", p == CloudProviderId::Drive, None, view! {
            <p class="field-help">{tr("bk.cs.options_help")}</p>
            {(p == CloudProviderId::Drive).then(|| switch("bk.cs.whole_drive", Some("bk.cs.whole_drive_help"), f.whole_drive.into(), Callback::new(move |v| f.whole_drive.set(v))))}
            {switch("bk.cs.own_client", Some("bk.cs.own_client_help"), f.own_client.into(), Callback::new(move |v| f.own_client.set(v)))}
            <Show when=move || f.own_client.get()>
                <div class="form-row">
                    {field("bk.cs.client_id", f.client_id, In { mono: true, ..In::default() })}
                    {field("bk.cs.client_secret", f.client_secret, In { kind: "password", autocomplete: "new-password", ..In::default() })}
                </div>
            </Show>
        }.into_any())}
        {move || open.get().then(|| cloud_signin::signin_dialog(
            p,
            f.own_client(),
            !f.whole_drive.get_untracked(),
            Callback::new(move |s: SignedIn| f.cloud_session.set(Some(s))),
            Callback::new(move |_| open.set(false)),
        ))}
    }
    .into_any()
}

/// The job editor: `init` the job (a new one without), `repo` an added repository a new job
/// goes into (B3: its destination and secrets, its own password).
fn job_editor(init: Option<BackupJobView>, repo: Option<RepositoryView>, shown_password: RwSignal<Option<String>>, close: Callback<()>) -> AnyView {
    let is_new = init.is_none();
    let f = Form::from(init.as_ref(), repo.as_ref());
    let into_repo = repo.is_some();
    let has_secret = init.as_ref().is_some_and(|v| v.has_destination_secret) || repo.as_ref().is_some_and(|r| r.has_destination_secret);
    let has_rclone = init.as_ref().is_some_and(|v| v.has_rclone_config);
    if let Some(r) = &repo {
        f.public_key.set(r.ssh_public_key.clone());
    }
    let shares = Remote::<Vec<ShareView>>::with_config("/api/v1/shares");
    let trig = ScheduleEditor::new(&init.as_ref().and_then(|v| v.schedule.clone()).unwrap_or(TaskTrigger::Calendar {
        on_calendar: "*-*-* 02:00:00".into(),
        cron: None,
        persistent: true,
        randomized_delay_s: 600,
    }));
    let busy = RwSignal::new(false);
    let error = RwSignal::new(None::<String>);
    let testing = RwSignal::new(false);
    let tested = RwSignal::new(None::<TestResult>);
    let orig_name = init.as_ref().map(|v| v.job.name.clone());
    // a new job starts from a preset ("Settings": the configuration only)
    let preset = RwSignal::new("custom".to_string());

    let share_list = move || {
        // an encrypted share is backed up as its encrypted data: that folder is shown
        let names: Vec<(String, String)> = shares.data.with(|l| {
            l.iter()
                .flatten()
                .map(|s| {
                    let p = s.status.crypt.as_ref().filter(|c| s.share.encrypted && !c.cipher_dir.is_empty()).map(|c| c.cipher_dir.clone());
                    (s.share.name.clone(), p.unwrap_or_else(|| s.share.path.clone()))
                })
                .collect()
        });
        if names.is_empty() {
            return view! { <p class="field-help">{tr("apps.w.no_shares_yet")}</p> }.into_any();
        }
        let any_crypt = shares.data.with(|l| l.iter().flatten().any(|s| s.share.encrypted));
        view! {
            {any_crypt.then(|| view! { <p class="field-help">{tr("bk.crypt_note")}</p> })}
            <fieldset class="bk-checks">
                <legend class="field-label">{tr("nav.shares")}</legend>
                {names.into_iter().map(|(n, p)| {
                    let n2 = n.clone();
                    let checked = move || f.shares.with(|l| l.contains(&n2));
                    let n3 = n.clone();
                    view! {
                        <label class="check">
                            <input type="checkbox" prop:checked=checked on:change=move |ev| {
                                let on = event_target_checked(&ev);
                                f.shares.update(|l| { l.retain(|x| x != &n3); if on { l.push(n3.clone()); } });
                            } />
                            <span>{n.clone()}</span><span class="muted mono small bk-wrap">{p}</span>
                        </label>
                    }
                }).collect_view()}
            </fieldset>
        }
        .into_any()
    };

    let dest_fields = destination_fields(f, Stored { secret: has_secret, rclone: has_rclone }, error);
    // another destination: the last test said nothing about it
    Effect::new(move |_| {
        f.kind.track();
        tested.set(None);
    });

    let job_name = orig_name.clone();
    let run_test = move |_| {
        let dest = f.destination();
        let mut secrets = f.secrets();
        if let Destination::Sftp { .. } = dest {
            secrets.password = f.public_key.get_untracked();
        }
        let req = TestRequest {
            destination: dest,
            secrets,
            job: job_name.clone(),
            repository_password: if f.pw_mode.get_untracked() == "own" { f.password.get_untracked() } else { String::new() },
        };
        testing.set(true);
        tested.set(None);
        spawn_local(async move {
            let r = api::post::<_, TestResult>("/api/v1/backup/restic/test", Some(&req)).await;
            testing.set(false);
            match r {
                Ok(r) => tested.set(Some(r)),
                Err(e) => tested.set(Some(TestResult { outcome: TestOutcome::Failed, message: e.text(), snapshots: None, host_key_fingerprints: None })),
            }
        });
    };
    let test_view = move || {
        tested.get().map(|r| {
            let (tone, text) = match r.outcome {
                TestOutcome::Empty => (Tone::Ok, t("bk.test.empty").to_string()),
                TestOutcome::Opens => (Tone::Ok, tn("bk.test.opens", u64::from(r.snapshots.unwrap_or(0)), &[])),
                TestOutcome::Locked => (Tone::Warn, t("bk.test.locked").to_string()),
                TestOutcome::Failed => (Tone::Err, t("bk.test.failed").to_string()),
            };
            let failed = r.outcome == TestOutcome::Failed;
            let guidance = match r.host_key_fingerprints.as_deref() {
                Some("") => Some(t("bk.test.host_key_missing").to_string()),
                Some(fingerprints) => Some(tf("bk.test.host_key", &[("fingerprints", fingerprints)])),
                None if !failed && !r.message.is_empty() => Some(r.message.clone()), // older daemon
                None => None,
            };
            view! {
                <div class="bk-test" aria-live="polite">
                    // a sentence: a note, not a status pill (pills stay on one line)
                    {ui::note(tone, tone.icon(), ui::text(text))}
                    {(!r.message.is_empty() && failed).then(|| ui::tech_detail(r.message.clone()))}
                    {guidance.map(|guidance| view! { <p class="small bk-wrap">{guidance}</p> })}
                </div>
            }
        })
    };

    let save = Callback::new(move |_| {
        // Enter in a field while the request is out
        if busy.get_untracked() {
            return;
        }
        let job = match f.job() {
            Ok(j) => j,
            Err(k) => {
                error.set(Some(t(k).to_string()));
                return;
            }
        };
        // issue #114: a USB job runs when its drive is plugged in (or by hand), no timer
        let schedule = match trig.trigger() {
            _ if f.usb_mode.get_untracked() => TaskTrigger::Manual,
            Ok(s) => s,
            Err(k) => {
                error.set(Some(t(k).to_string()));
                return;
            }
        };
        let own = f.pw_mode.get_untracked() == "own";
        let password = f.password.get_untracked();
        if is_new && own && password.chars().count() < 8 {
            error.set(Some(t("bk.v.password").to_string()));
            return;
        }
        let req = BackupJobRequest {
            job,
            secrets: f.secrets(),
            repository_password: if own { password } else { String::new() },
            schedule: Some(schedule),
            enabled: Some(f.enabled.get_untracked()),
            notify: None,
        };
        busy.set(true);
        error.set(None);
        spawn_local(async move {
            let r = if is_new {
                api::post::<_, BackupJobCreated>(JOBS, Some(&req)).await.map(|c| c.repository_password)
            } else {
                api::put::<_, serde_json::Value>(&job_url(&req.job.name, ""), &req).await.map(|_| None)
            };
            match r {
                Ok(pw) => {
                    // shown once: kept by the page even when the apply below fails
                    if let Some(pw) = pw {
                        shown_password.set(Some(pw));
                    }
                    let keys = [crate::config::keys::BACKUP, crate::config::keys::SCHEDULER];
                    if crate::config::apply_now(&keys, error).await {
                        saved_applied();
                        close.try_run(());
                    }
                }
                Err(e) => error.set(Some(e.text())),
            }
            let _ = busy.try_set(false);
        });
    });

    let title = {
        let n = f.name.get_untracked();
        Signal::derive(move || if is_new { t("bk.create").to_string() } else { tf("edit_named", &[("name", &n)]) })
    };
    let num = |label: &'static str, sig: RwSignal<String>, max: i64| number_field(label, None, sig.into(), Callback::new(move |v| sig.set(v)), 0, max);
    // the real versions of a saved, applied job can be planned; the schedule's interval flags
    // rules that do nothing
    let plan_job = init.as_ref().filter(|v| v.pending != Some(rynas_api_types::PendingOp::Add)).map(|v| v.job.name.clone());
    // what the scheduled checks would read back, for a destination that may charge for it
    let repo = init.as_ref().and_then(|v| v.status.repository_bytes);
    #[allow(clippy::needless_update)]
    let estimate = Signal::derive(move || {
        let repo = repo?;
        f.kind.track();
        f.endpoint.track();
        if !untrack(|| f.destination()).paid_egress() {
            return None;
        }
        let n = |s: RwSignal<String>| s.with(|v| v.trim().parse::<u32>().unwrap_or(0));
        let base = f.base.with_value(|b| b.as_ref().map(|j| j.maintenance)).unwrap_or_default();
        let m = Maintenance {
            check_every_days: n(f.check_days),
            check_read_percent: n(f.read_pct).min(100) as u8,
            verify_months: n(f.verify_months),
            check_time_limit_s: n(f.limit_min).saturating_mul(60),
            ..base
        };
        restic_verify::estimate_text(m.check_read_bytes(repo))
    });
    let interval = Signal::derive(move || trig.expression_now().as_deref().and_then(restic_retention::calendar_interval_s));
    let body = view! {
        <form class="form" on:submit=move |ev| { ev.prevent_default(); save.run(()); }>
            <h3 class="form-section">{tr("bk.sec.what")}</h3>
            {is_new.then(|| view! {
                {segmented("bk.preset", PRESETS, preset.into(), Callback::new(move |v: String| {
                    // issue #114: "A USB drive": the drive is the only source
                    f.usb_mode.set(v == "usb");
                    if v == "usb" {
                        f.config.set(false);
                        if f.name.with_untracked(String::is_empty) {
                            f.name.set("usb".into());
                        }
                    } else {
                        f.usb.set(None);
                    }
                    // "Settings": the configuration only, daily (the schedule's default)
                    if v == "settings" {
                        f.shares.set(Vec::new());
                        f.folders.set(String::new());
                        f.apps.set(Vec::new());
                        f.config.set(true);
                        if f.name.with_untracked(String::is_empty) {
                            f.name.set("settings".into());
                        }
                        if f.description.with_untracked(String::is_empty) {
                            f.description.set(t("bk.preset.settings_desc").to_string());
                        }
                    }
                    preset.set(v);
                }))}
                <p class="field-help">{move || t(match preset.get().as_str() { "settings" => "bk.preset.settings_help", "usb" => "bk.preset.usb_help", _ => "bk.preset.custom_help" })}</p>
            })}
            {is_new.then(|| field("snap.f.name", f.name, In { mono: true, help: Some("bk.f.name_help"), maxlength: 32, ..In::default() }))}
            {field("bk.f.description", f.description, In { maxlength: 200, ..In::default() })}
            <Show when=move || f.usb_mode.get()>{restic_usb::usb_section(f.usb)}</Show>
            <Show when=move || preset.get() != "settings" && !f.usb_mode.get()>{share_list}</Show>
            <Show when=move || !f.usb_mode.get()>
                {switch("bk.src.config", Some("bk.src.config_help"), f.config.into(), Callback::new(move |v| f.config.set(v)))}
            </Show>
            <Show when=move || preset.get() != "settings" && !f.usb_mode.get()>
                {super::restic_apps::apps_section(f.apps, orig_name.clone())}
                {area_field("bk.f.folders", f.folders.into(), Callback::new(move |v| f.folders.set(v)), Some("bk.f.folders_help"), "/volume1/docker")}
            </Show>

            <h3 class="form-section">{tr("bk.sec.where")}</h3>
            {into_repo.then(|| view! { <p class="field-help">{tr("bk.rp.new_job_help")}</p> })}
            {(!is_new).then(|| view! { <p class="field-help">{tr("bk.f.dest_change")}</p> })}
            {dest_fields}
            <div class="btn-row">
                <button type="button" class="btn ghost sm" disabled=move || testing.get() on:click=run_test>
                    {crate::form::spinner(testing)}<Icon icon=icons::UNPLUG size=14 />{tr("bk.test")}
                </button>
            </div>
            {test_view}

            <h3 class="form-section">{tr("bk.sec.encryption")}</h3>
            {if into_repo {
                // the added repository's own password: nothing is generated
                view! { <p class="field-help">{tr("bk.rp.password_kept")}</p> }.into_any()
            } else if is_new {
                view! {
                    {segmented("bk.f.pw_mode", PW_MODES, f.pw_mode.into(), Callback::new(move |v| f.pw_mode.set(v)))}
                    {move || if f.pw_mode.get() == "own" {
                        field("bk.f.repo_password", f.password, In { kind: "password", autocomplete: "new-password", help: Some("bk.f.repo_password_help"), ..In::default() })
                    } else {
                        view! { <p class="field-help">{tr("bk.pw.generate_help")}</p> }.into_any()
                    }}
                }
                .into_any()
            } else {
                // the key of the repository's versions: it cannot change (400)
                field("bk.f.repo_password", RwSignal::new("••••••••".to_string()), In { kind: "password", disabled: true, help: Some("bk.pw.kept"), ..In::default() })
            }}

            <h3 class="form-section">{tr("sch.sec.schedule")}</h3>
            {switch("bk.f.enabled", Some("bk.f.enabled_help"), f.enabled.into(), Callback::new(move |v| f.enabled.set(v)))}
            <Show when=move || f.usb_mode.get() fallback=move || trig.view(true)>{restic_usb::when_plugged()}</Show>

            <h3 class="form-section">{tr("bk.sec.versions")}</h3>
            {restic_retention::editor(f.retention, plan_job, interval)}

            <h3 class="form-section">{tr("bk.vf.title")}</h3>
            {restic_verify::settings_fields(f.verify_months, f.limit_min, estimate)}
            {restic_verify::restore_test_fields(f.rt_on, f.rt_files, f.rt_mib)}

            {ui::fold(None, "bk.al.title_retry", false, None, restic_defaults::overrides_editor(f.overrides))}

            {ui::fold(None, "bk.sp.title", false, None, restic_space::overrides_editor(f.space))}

            {ui::fold(None, "advanced", false, None, view! {
                {switch("bk.dn.store", Some("bk.dn.store_help"), f.def_store.into(), Callback::new(move |v| f.def_store.set(v)))}
                <Show when=move || f.def_store.get()>
                    {switch("bk.dn.secrets", Some("bk.dn.secrets_help"), f.def_secrets.into(), Callback::new(move |v| f.def_secrets.set(v)))}
                </Show>
                {switch("bk.f.use_snapshot", Some("bk.f.use_snapshot_help"), f.use_snapshot.into(), Callback::new(move |v| f.use_snapshot.set(v)))}
                {field("bk.f.stop_stacks", f.stop_stacks, In { mono: true, help: Some("bk.f.stop_stacks_help"), ..In::default() })}
                {area_field("bk.f.excludes", f.excludes.into(), Callback::new(move |v| f.excludes.set(v)), Some("bk.f.excludes_help"), "*.tmp\n**/cache")}
                <div class="form-row three">
                    {num("bk.f.bandwidth", f.bandwidth, 10_000_000)}
                    {num("bk.f.prune_days", f.prune_days, 365)}
                    {num("bk.f.check_days", f.check_days, 365)}
                    {num("bk.f.read_pct", f.read_pct, 100)}
                </div>
                <p class="field-help">{tr("bk.f.maintenance_help")}</p>
             }.into_any())}
            <button type="submit" hidden=true></button>
        </form>
    }
    .into_any();
    let foot = save_bar(busy, Signal::derive(|| true), if is_new { "create" } else { "save" }, close, save, error);
    drawer(title, close, body, foot)
}

/// The generated repository password, shown once.
fn password_dialog(pw: String, close: Callback<()>) -> AnyView {
    let saved = RwSignal::new(false);
    let p2 = pw.clone();
    let copy = move |_| {
        if ui::copy_text(&p2) {
            toast(Tone::Ok, t("bk.copied").to_string());
        }
    };
    let p3 = pw.clone();
    let download = move |_| api::save_text("rynas-backup-password.txt", &format!("{}\n\n{p3}\n", t("bk.pw.file_note")));
    let body = view! {
        {ui::note(Tone::Err, icons::TRIANGLE_ALERT, view! { <span>{tr("bk.pw.warning")}</span> }.into_any())}
        <code class="secret rk" aria-label=tr("bk.f.repo_password")>{pw.clone()}</code>
        <div class="btn-row">
            <button type="button" class="btn ghost sm" on:click=copy><Icon icon=icons::COPY size=14 />{tr("bk.copy")}</button>
            <button type="button" class="btn ghost sm" on:click=download><Icon icon=icons::DOWNLOAD size=14 />{tr("bk.pw.download")}</button>
        </div>
        <label class="check">
            <input type="checkbox" prop:checked=move || saved.get() on:change=move |ev| saved.set(event_target_checked(&ev)) />
            <span>{tr("bk.pw.saved")}</span>
        </label>
    }
    .into_any();
    let foot = view! {
        <button type="button" class="btn primary" disabled=move || !saved.get() on:click=move |_| close.run(())>{tr("bk.pw.done")}</button>
    }
    .into_any();
    // closing without the confirmation is refused: Esc and the backdrop do nothing
    dialog(DlgKind::Alert, Signal::derive(|| t("bk.pw.title").to_string()), Callback::new(move |_| if saved.get_untracked() { close.run(()) }), body, Some(foot))
}

// ------------------------------------------------------------------ check

const READS: &[(&str, &str)] = &[("0", "bk.check.structure"), ("5", "bk.check.five"), ("100", "bk.check.all")];
const READS_ROTATING: &[(&str, &str)] = &[("rotate", "bk.check.rotate"), ("0", "bk.check.structure"), ("100", "bk.check.all")];

/// The check dialog's time limit (minutes, prefilled with the job's own) as the request
/// sends it: 0 reads until done in every mode, an empty field leaves the job's own limit.
fn check_limit_s(minutes: &str) -> Option<u32> {
    minutes.trim().parse::<u32>().ok().map(|m| m.saturating_mul(60))
}

fn check_dialog(v: BackupJobView, jobs: Remote<Vec<BackupJobView>>, close: Callback<()>) -> AnyView {
    let name = v.job.name.clone();
    // a job with the rotating verification continues it by default (B1)
    let rotating = v.job.maintenance.verify_months > 0;
    let read = RwSignal::new(if rotating { "rotate" } else { "0" }.to_string());
    let limit_min = RwSignal::new((v.job.maintenance.check_time_limit_s / 60).to_string());
    let busy = RwSignal::new(false);
    let error = RwSignal::new(None::<String>);
    let n = name.clone();
    let go = move |_| {
        let choice = read.get_untracked();
        let rotate = choice == "rotate";
        let req = CheckRequest {
            read_percent: if rotate { 0 } else { choice.parse().unwrap_or(0) },
            rotate,
            time_limit_s: limit_min.with_untracked(|m| check_limit_s(m)),
        };
        let n = n.clone();
        busy.set(true);
        error.set(None);
        spawn_local(async move {
            let body = serde_json::to_string(&req).ok();
            match api::start_task(&job_url(&n, "/check"), body).await {
                Ok(id) => {
                    toast(Tone::Info, tf("bk.check.started", &[("name", &n)]));
                    close.try_run(());
                    let done = tasks::follow(&id).await;
                    match done {
                        Ok(t2) if t2.status == TaskStatus::Ok => toast(Tone::Ok, tf("bk.check.done", &[("name", &n)])),
                        Ok(t2) => toast(Tone::Err, tasks::task_error(&t2)),
                        Err(_) => {}
                    }
                    jobs.reload();
                }
                Err(e) => {
                    busy.set(false);
                    error.set(Some(e.text()));
                }
            }
        });
    };
    let body = view! {
        <p class="dialog-text">{tr("bk.check.text")}</p>
        {segmented("bk.check.read", if rotating { READS_ROTATING } else { READS }, read.into(), Callback::new(move |v| read.set(v)))}
        {move || (read.get() != "0").then(|| number_field("bk.vf.limit", Some("bk.check.limit_help"), limit_min.into(), Callback::new(move |v| limit_min.set(v)), 0, 10_080))}
        {crate::form::form_error(error)}
    }
    .into_any();
    let foot = save_bar_with(SaveBar::new(busy, "bk.check", close, Callback::new(go)));
    dialog(DlgKind::Normal, Signal::derive(move || tf("bk.check.title", &[("name", &name)])), close, body, Some(foot))
}

// ------------------------------------------------------------------ versions and restore

/// Whose versions a drawer shows: a job's, or an added repository's (B3: every owner's,
/// browse and restore only).
#[derive(Clone)]
pub(super) struct VersionsOf {
    /// `…/jobs/{name}` or `…/repositories/{id}`: the snapshots, browse, download and restore
    /// routes below it.
    pub base: String,
    pub title: String,
    /// The job: its versions can be protected, labelled, compared, and restore apps and
    /// settings.
    pub job: Option<String>,
    /// B6 (part 3): the version (id or its first 8+ characters) and the folder to open at
    /// (the file manager's "Open in Backup").
    pub at: Option<(String, String)>,
}

impl VersionsOf {
    pub(super) fn job(name: &str) -> Self {
        VersionsOf { base: job_url(name, ""), title: tf("bk.versions_of", &[("name", name)]), job: Some(name.to_string()), at: None }
    }
}

pub(super) fn versions_drawer(of: VersionsOf, diff: RwSignal<Option<(String, Vec<String>)>>, close: Callback<()>) -> AnyView {
    let VersionsOf { base, title, job, at } = of;
    let at = StoredValue::new(at);
    let is_job = job.is_some();
    let name = job.unwrap_or_default();
    // only this NAS' versions unless asked (?all_hosts=true: a repository shared with
    // another NAS); an added repository lists every owner's
    let all_hosts = RwSignal::new(!is_job);
    let open = RwSignal::new(None::<SnapshotEntry>);
    // B6: the folder the browser opens on (a search hit's), the search and its results
    let start = RwSignal::new(None::<String>);
    let find_q = RwSignal::new(String::new());
    let found = RwSignal::new(None::<Result<rynas_api_types::backup::FindResult, String>>);
    let picked = RwSignal::new(Vec::<String>::new());
    let restore = RwSignal::new(false);
    // the version being protected / labelled (its id), and the one whose label is edited
    let tagging = RwSignal::new(None::<String>);
    let labelling = RwSignal::new(None::<SnapshotEntry>);
    // B2: the app restore (stack, version) and the settings restore (version) open
    let app_restore = RwSignal::new(None::<(String, String)>);
    let cfg_restore = RwSignal::new(None::<String>);
    let again = RwSignal::new(0u32);
    let n0 = name.clone();
    let b0 = base.clone();
    let list = move || {
        again.track();
        let all = all_hosts.get();
        let url = format!("{b0}/snapshots{}", if all && is_job { "?all_hosts=true" } else { "" });
        let snaps = Remote::<Vec<SnapshotEntry>>::new(url);
        let n1 = n0.clone();
        // B6 (part 3): opened at a version's folder (from the file manager): once the list is in
        Effect::new(move |_| {
            let Some((id, folder)) = at.get_value() else { return };
            let found = snaps.data.with(|d| d.as_ref().map(|l| l.iter().find(|s| s.id == id || (id.len() >= 8 && s.id.starts_with(&id))).cloned()));
            if let Some(found) = found {
                at.set_value(None);
                if let Some(s) = found {
                    picked.set(Vec::new());
                    start.set(Some(folder));
                    open.set(Some(s));
                }
            }
        });
        let rows = move || {
            if let Some(v) = snaps.gate(5) {
                return v;
            }
            let rows = snaps.data.get().unwrap_or_default();
            if rows.is_empty() {
                return view! { <EmptyState icon=icons::HISTORY title=Signal::derive(|| t("bk.no_versions").to_string()) text=Signal::derive(|| t("bk.no_versions_text").to_string()) /> }.into_any();
            }
            view! {
                <ul class="bk-list">
                    {rows.into_iter().map(|s| {
                        let s2 = s.clone();
                        let mut sub = s.paths.join(", ");
                        if let Some(b) = s.bytes {
                            sub = format!("{sub} · {}", i18n::bytes(b));
                        }
                        if all {
                            sub = format!("{} · {sub}", s.hostname);
                        }
                        let when = i18n::short_when(s.time_ms);
                        let pinned = s.is_protected();
                        let label = s.label().map(str::to_string);
                        let busy = { let id = s.id.clone(); Signal::derive(move || tagging.with(|t| t.as_ref() == Some(&id))) };
                        let (id_pin, id_diff, n_pin, n_diff) = (s.id.clone(), s.id.clone(), n1.clone(), n1.clone());
                        let s_label = s.clone();
                        let pin = ui::icon_btn(
                            if pinned { icons::PIN_OFF } else { icons::PIN },
                            ui::verb_name(if pinned { "bk.ver.unprotect" } else { "bk.ver.protect" }, &when),
                            false,
                            Signal::derive(move || tagging.with(Option::is_some)),
                            Callback::new(move |_| {
                                let req = SnapshotTagsRequest { protected: Some(!pinned), label: None };
                                tag_version(n_pin.clone(), id_pin.clone(), req, tagging, snaps);
                            }),
                        );
                        let label_btn = ui::icon_btn(icons::PENCIL, ui::verb_name("bk.ver.label", &when), false, Signal::derive(move || tagging.with(Option::is_some)), Callback::new(move |_| labelling.set(Some(s_label.clone()))));
                        let changes = ui::icon_btn(icons::FILE_DIFF, ui::verb_name("bk.diff.open", &when), false, Signal::stored(false), Callback::new(move |_| diff.set(Some((n_diff.clone(), vec![id_diff.clone()])))));
                        // B2: an app's version (`/rynas-apps/<stack>`) and the configuration's
                        let app = match s.paths.as_slice() {
                            [p] => p.strip_prefix(APP_ROOT).and_then(|r| r.strip_prefix('/')).filter(|st| !st.is_empty() && !st.contains('/')).map(str::to_string),
                            _ => None,
                        };
                        let restore_app = app.map(|stack| {
                            let id = s.id.clone();
                            ui::icon_btn(icons::CONTAINER, ui::verb_name("bk.ar.open", &stack), false, Signal::stored(false), Callback::new(move |_| app_restore.set(Some((stack.clone(), id.clone())))))
                        });
                        let cfg_path = CONFIG_ARCHIVE_PATH.rsplit_once('/').map(|(d, _)| d).unwrap_or(CONFIG_ARCHIVE_PATH);
                        let restore_cfg = s.paths.iter().any(|p| p == cfg_path).then(|| {
                            let id = s.id.clone();
                            ui::icon_btn(icons::SETTINGS, ui::verb_name("bk.cfg.open", &when), false, Signal::stored(false), Callback::new(move |_| cfg_restore.set(Some(id.clone()))))
                        });
                        view! {
                            <li class="bk-ver">
                                <button class="bk-item" on:click=move |_| { picked.set(Vec::new()); start.set(None); open.set(Some(s2.clone())); }>
                                    <Icon icon=icons::HISTORY size=16 />
                                    <span class="cell-main">
                                        <span class="tnum">{when.clone()}<span class="muted mono small">{format!(" · {}", s.id.get(..8).unwrap_or(&s.id))}</span></span>
                                        {(pinned || label.is_some()).then(|| view! {
                                            <span class="chips">
                                                {pinned.then(|| ui::chip(Tone::Info, view! { <Icon icon=icons::PIN size=12 />{tr("bk.ver.protected")} }.into_any()))}
                                                {label.clone().map(|l| ui::chip(Tone::Info, ui::text(l)))}
                                            </span>
                                        })}
                                        <span class="cell-sub bk-wrap">{sub}</span>
                                    </span>
                                    <Icon icon=icons::CHEVRON_RIGHT size=16 />
                                </button>
                                {is_job.then(|| view! {
                                    <span class="bk-ver-acts">
                                        {crate::form::spinner_when(busy)}
                                        {restore_app}{restore_cfg}{pin}{label_btn}{changes}
                                    </span>
                                })}
                            </li>
                        }
                    }).collect_view()}
                </ul>
            }
            .into_any()
        };
        view! {
            {is_job.then(|| switch("bk.all_hosts", Some("bk.all_hosts_help"), all_hosts.into(), Callback::new(move |v| all_hosts.set(v))))}
            <p class="small muted">{tr(if is_job { "bk.ver.help" } else { "bk.rp.versions_help" })}</p>
            {rows}
        }
        .into_any()
    };
    let b1 = base.clone();
    let b_find = base.clone();
    let body = view! {
        {move || match open.get() {
            None => view! {
                {super::restic_restore::search_panel(b_find.clone(), find_q, found, Callback::new(move |(s, folder): (SnapshotEntry, String)| {
                    picked.set(Vec::new());
                    start.set(Some(folder));
                    open.set(Some(s));
                }))}
                {list()}
            }
            .into_any(),
            Some(s) => browser(b1.clone(), s, start.get_untracked(), picked, Callback::new(move |_| open.set(None))),
        }}
    }
    .into_any();
    let n2 = base.clone();
    let n3 = name.clone();
    let (n4, n5) = (name.clone(), name.clone());
    let foot = view! {
        <button type="button" class="btn ghost" on:click=move |_| close.run(())>{tr("close")}</button>
        {move || open.get().is_some().then(|| view! {
            <button type="button" class="btn primary" on:click=move |_| restore.set(true)>
                <Icon icon=icons::ARCHIVE_RESTORE size=16 />
                {move || if picked.with(Vec::is_empty) { t("bk.restore_all").to_string() } else { tf("bk.restore_n", &[("n", &picked.with(Vec::len).to_string())]) }}
            </button>
        })}
        {move || restore.get().then(|| {
            let id = open.with_untracked(|s| s.as_ref().map(|s| s.id.clone()).unwrap_or_default());
            super::restic_restore::restore_dialog(n2.clone(), id, picked.get_untracked(), Callback::new(move |_| restore.set(false)))
        })}
        {move || labelling.get().map(|s| label_dialog(n3.clone(), s, tagging, Callback::new(move |_| labelling.set(None)), Callback::new(move |_| again.update(|n| *n += 1))))}
        {move || app_restore.get().map(|(stack, id)| super::app_restore::app_restore_dialog(n4.clone(), stack, id, Callback::new(move |_| app_restore.set(None))))}
        {move || cfg_restore.get().map(|id| super::config_restore::config_restore_dialog(n5.clone(), id, Callback::new(move |_| cfg_restore.set(None))))}
    }
    .into_any();
    drawer(Signal::derive(move || title.clone()), close, body, foot)
}

/// Protects / labels a version (task `backup.tag`) and reads the list again: the version gets
/// a new id (restic rewrites its snapshot file).
fn tag_version(name: String, id: String, req: SnapshotTagsRequest, tagging: RwSignal<Option<String>>, snaps: Remote<Vec<SnapshotEntry>>) {
    tagging.set(Some(id.clone()));
    spawn_local(async move {
        let url = job_url(&name, &format!("/snapshots/{}/tags", api::encode(&id)));
        match api::start_task(&url, serde_json::to_string(&req).ok()).await {
            Ok(task) => match tasks::follow(&task).await {
                Ok(t2) if t2.status == TaskStatus::Ok => toast(Tone::Ok, t("bk.ver.saved").to_string()),
                Ok(t2) => toast(Tone::Err, tasks::task_error(&t2)),
                Err(_) => {}
            },
            Err(e) => toast(Tone::Err, e.text()),
        }
        let _ = tagging.try_set(None);
        snaps.reload();
    });
}

/// The label of a version: a short text ("before upgrade"), empty removes it.
fn label_dialog(name: String, s: SnapshotEntry, tagging: RwSignal<Option<String>>, close: Callback<()>, done: Callback<()>) -> AnyView {
    let text = RwSignal::new(s.label().unwrap_or_default().to_string());
    let busy = RwSignal::new(false);
    let error = RwSignal::new(None::<String>);
    let field_err = Signal::derive(move || text.with(|l| (!l.is_empty() && !valid_label(l)).then(|| t("bk.ver.label_bad").to_string())));
    let id = s.id.clone();
    let save = Callback::new(move |_| {
        let l = text.get_untracked().trim().to_string();
        if !l.is_empty() && !valid_label(&l) {
            error.set(Some(t("bk.ver.label_bad").to_string()));
            return;
        }
        let (name, id) = (name.clone(), id.clone());
        busy.set(true);
        error.set(None);
        tagging.set(Some(id.clone()));
        spawn_local(async move {
            let url = job_url(&name, &format!("/snapshots/{}/tags", api::encode(&id)));
            let req = SnapshotTagsRequest { protected: None, label: Some(l) };
            match api::start_task(&url, serde_json::to_string(&req).ok()).await {
                Ok(task) => {
                    let r = tasks::follow(&task).await;
                    let _ = tagging.try_set(None);
                    match r {
                        Ok(t2) if t2.status == TaskStatus::Ok => {
                            toast(Tone::Ok, t("bk.ver.saved").to_string());
                            close.try_run(());
                            done.try_run(());
                        }
                        Ok(t2) => {
                            let _ = error.try_set(Some(tasks::task_error(&t2)));
                        }
                        Err(_) => {}
                    }
                }
                Err(e) => {
                    let _ = tagging.try_set(None);
                    let _ = error.try_set(Some(e.text()));
                }
            }
            let _ = busy.try_set(false);
        });
    });
    let body = view! {
        <form class="form" on:submit=move |ev| { ev.prevent_default(); save.run(()); }>
            <p class="dialog-text tnum">{i18n::datetime(s.time_ms)}</p>
            {text_field("bk.ver.label", text.into(), Callback::new(move |v| text.set(v)), field_err, In { maxlength: 64, help: Some("bk.ver.label_help"), placeholder: "", ..In::default() })}
            <button type="submit" hidden=true></button>
        </form>
    }
    .into_any();
    let foot = save_bar(busy, Signal::derive(move || field_err.with(Option::is_none)), "save", close, save, error);
    dialog(DlgKind::Normal, Signal::derive(|| t("bk.ver.label_title").to_string()), close, body, Some(foot))
}

/// One snapshot: its folders (from `start`, else the version's top), a selection
/// (`picked`, restored from the drawer's footer), downloads of a file and zips of the
/// selection or the folder. `name`: the base URL of the job or added repository
/// ([`VersionsOf::base`]).
fn browser(name: String, snap: SnapshotEntry, start: Option<String>, picked: RwSignal<Vec<String>>, back: Callback<()>) -> AnyView {
    let root = if snap.paths.len() == 1 { snap.paths[0].clone() } else { "/".to_string() };
    let path = RwSignal::new(start.unwrap_or_else(|| root.clone()));
    let entries = RwSignal::new(None::<Result<Vec<NodeEntry>, String>>);
    let (n, id) = (name.clone(), snap.id.clone());
    Effect::new(move |_| {
        let p = path.get();
        let url = format!("{n}/browse?snapshot={}&path={}", api::encode(&id), api::encode(&p));
        entries.set(None);
        spawn_local(async move {
            let r = api::get::<Vec<NodeEntry>>(&url).await.map_err(|e| e.text());
            // another folder was opened meanwhile: its own answer is the one to show
            if path.try_with_untracked(|cur| *cur == p) == Some(true) {
                entries.set(Some(r));
            }
        });
    });
    let (n2, id2) = (name.clone(), snap.id.clone());
    let rows = move || match entries.get() {
        None => view! { <crate::ui::Skeleton lines=5 /> }.into_any(),
        Some(Err(e)) => ui::error_box_text(e, Callback::new(move |_| path.update(|_| {}))),
        Some(Ok(list)) if list.is_empty() => ui::empty_line("snap.empty_dir"),
        Some(Ok(list)) => view! {
            <ul class="bk-list">
                {list.into_iter().map(|e| {
                    let p = e.path.clone();
                    let p2 = p.clone();
                    let p3 = p.clone();
                    let checked = move || picked.with(|l| l.contains(&p2));
                    // B6: a plain link, streamed by the NAS whatever the file's size
                    let dl = (!e.dir && !e.special).then(|| {
                        let url = format!("{n2}/download?snapshot={}&path={}", api::encode(&id2), api::encode(&p));
                        view! {
                            <a class="icon-btn sm" href=url title=tr("bk.download") aria-label=ui::verb_name("bk.download", &e.name) download="">
                                <Icon icon=icons::DOWNLOAD size=16 />
                            </a>
                        }
                    });
                    let open_dir = e.dir.then(|| {
                        let p4 = p.clone();
                        view! {
                            <button class="link-btn bk-wrap" on:click=move |_| path.set(p4.clone())>{e.name.clone()}</button>
                        }
                    });
                    view! {
                        <li class="bk-entry">
                            <input type="checkbox" aria-label=ui::verb_name("bk.pick", &e.name) prop:checked=checked on:change=move |ev| {
                                let on = event_target_checked(&ev);
                                picked.update(|l| { l.retain(|x| x != &p3); if on { l.push(p3.clone()); } });
                            } />
                            <Icon icon=if e.dir { icons::FOLDER } else { icons::FILE } size=16 />
                            {match open_dir { Some(v) => v.into_any(), None => view! { <span class="bk-wrap">{e.name.clone()}</span> }.into_any() }}
                            <span class="muted small tnum bk-size">{(!e.dir).then(|| i18n::bytes(e.size))}</span>
                            {dl}
                        </li>
                    }
                }).collect_view()}
            </ul>
        }
        .into_any(),
    };
    let r2 = root.clone();
    let up = move |_| {
        let p = path.get_untracked();
        if p != r2 && p != "/" {
            let parent = p.rsplit_once('/').map(|(a, _)| if a.is_empty() { "/".to_string() } else { a.to_string() }).unwrap_or_else(|| "/".into());
            path.set(parent);
        }
    };
    let r3 = root.clone();
    let zip = super::restic_restore::zip_button(name.clone(), snap.id.clone(), picked, path.into());
    view! {
        <div class="bk-browser">
            <div class="btn-row">
                <button type="button" class="btn ghost sm" on:click=move |_| back.run(())><Icon icon=icons::ARROW_LEFT size=14 />{tr("bk.all_versions")}</button>
                <button type="button" class="btn ghost sm" disabled=move || path.with(|p| *p == r3 || p == "/") on:click=up><Icon icon=icons::ARROW_UP size=14 />{tr("bk.up")}</button>
                {zip}
            </div>
            <p class="strong">{i18n::short_when(snap.time_ms)}</p>
            <p class="mono small bk-wrap">{move || path.get()}</p>
            {rows}
        </div>
    }
    .into_any()
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_check_limit_zero_means_until_done() {
        assert_eq!(check_limit_s("0"), Some(0));
        assert_eq!(check_limit_s(" 30 "), Some(1800));
        assert_eq!(check_limit_s(""), None);
        let req = CheckRequest { read_percent: 100, rotate: false, time_limit_s: check_limit_s("0") };
        assert!(serde_json::to_string(&req).unwrap().contains("\"time_limit_s\":0"));
    }
}
