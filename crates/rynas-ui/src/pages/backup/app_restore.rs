//! B2: restore of an app from a job's versions (docs/backup/plan.md "B2 API").
//!
//! "Restore app" of a version `/rynas-apps/<stack>`: the app's versions of the job
//! (`GET …/jobs/{name}/apps`, complete or with folders missing), then the choices (the volume
//! when the original one is not here or to move it, another stack name, the database from the
//! files or from the dumps, replace an existing stack, start it), with the plan the NAS makes of
//! them (`POST …/plan`, no side effects: where each folder goes, the dumps, the problems) read
//! again after every change; Restore starts task `backup.app_restore`.

use leptos::prelude::*;
use leptos::task::spawn_local;
use rynas_api_types::backup::{AppRestorePlan, AppRestoreProblemKind, AppRestoreRequest, AppVersion, DbRestore};
use rynas_api_types::storage::VolumePlace;
use rynas_api_types::TaskStatus;

use super::restic::job_url;
use super::restic_apps::{engine_text, role_text};
use crate::api;
use crate::form::{In, SaveBar, save_bar_with, segmented, switch, text_field};
use crate::i18n::{self, t, tf, tn, tr};
use crate::icons::{self, Icon};
use crate::pages::user_homes::place_select;
use crate::tasks;
use crate::toast::toast;
use crate::ui::{self, DlgKind, Remote, Tone};

const DATABASE: &[(&str, &str)] = &[("files", "bk.ar.db.files"), ("dumps", "bk.ar.db.dumps")];

fn problem_text(k: AppRestoreProblemKind) -> &'static str {
    match k {
        AppRestoreProblemKind::VolumeMissing => "bk.ar.p.volume_missing",
        AppRestoreProblemKind::Exists => "bk.ar.p.exists",
        AppRestoreProblemKind::DockerMissing => "bk.ar.p.docker_missing",
        AppRestoreProblemKind::FolderMissing => "bk.ar.p.folder_missing",
        AppRestoreProblemKind::FolderAbsent => "bk.ar.p.folder_absent",
        AppRestoreProblemKind::NoDumps => "bk.ar.p.no_dumps",
        AppRestoreProblemKind::NewerFormat => "bk.ar.p.newer_format",
        AppRestoreProblemKind::Space => "bk.ar.p.space",
        AppRestoreProblemKind::VolumeShared => "bk.ar.p.volume_shared",
    }
}

/// A problem that stops the restore (a missing folder only means those files do not come back).
fn blocks(k: AppRestoreProblemKind) -> bool {
    !matches!(k, AppRestoreProblemKind::FolderMissing | AppRestoreProblemKind::FolderAbsent)
}

/// A problem about one folder of the plan without a version: already said by the version's
/// note and the folder's chip, so not listed again.
fn said_by_folder(p: &AppRestorePlan, x: &rynas_api_types::backup::AppRestoreProblem) -> bool {
    !blocks(x.kind) && p.folders.iter().any(|f| f.snapshot.is_none() && x.detail.starts_with(&format!("{}: ", f.from)))
}

/// The plan's problems that stop the restore, none: it can start.
pub fn can_restore(p: &AppRestorePlan) -> bool {
    !p.problems.iter().any(|x| blocks(x.kind))
}

/// The text of a version in the version choice: its date, and what is missing.
fn version_text(v: &AppVersion) -> String {
    let when = i18n::short_when(v.time_ms);
    if v.complete { when } else { tf("bk.ar.incomplete_at", &[("when", &when)]) }
}

/// "Restore app" of `stack` from job `job`, starting at version `snapshot`.
pub fn app_restore_dialog(job: String, stack: String, snapshot: String, close: Callback<()>) -> AnyView {
    let versions = Remote::<Vec<AppVersion>>::new(job_url(&job, "/apps"));
    let places = Remote::<Vec<VolumePlace>>::new(crate::places::PATH);
    let snap = RwSignal::new(snapshot);
    let volume = RwSignal::new(String::new());
    let rename = RwSignal::new(String::new());
    let database = RwSignal::new("files".to_string());
    let replace = RwSignal::new(false);
    let start = RwSignal::new(true);
    let plan = RwSignal::new(None::<Result<AppRestorePlan, String>>);
    let busy = RwSignal::new(false);
    let error = RwSignal::new(None::<String>);
    let seq = StoredValue::new(0u32);
    let request = move || AppRestoreRequest {
        snapshot: snap.get_untracked(),
        volume: Some(volume.get_untracked()).filter(|v| !v.is_empty()),
        rename: Some(rename.get_untracked().trim().to_string()).filter(|v| !v.is_empty()),
        database: if database.get_untracked() == "dumps" { DbRestore::Dumps } else { DbRestore::Files },
        replace: replace.get_untracked(),
        start: start.get_untracked(),
    };
    let plan_url = job_url(&job, &format!("/apps/{}/plan", api::encode(&stack)));
    // the plan follows every choice; a name being typed waits until the typing stops
    Effect::new(move |_| {
        snap.track();
        volume.track();
        rename.track();
        database.track();
        replace.track();
        start.track();
        seq.update_value(|n| *n += 1);
        let mine = seq.get_value();
        let (url, req) = (plan_url.clone(), request());
        spawn_local(async move {
            api::sleep(300).await;
            if seq.try_get_value() != Some(mine) {
                return;
            }
            let r = api::post::<_, AppRestorePlan>(&url, Some(&req)).await.map_err(|e| e.text());
            if seq.try_get_value() == Some(mine) {
                let _ = plan.try_set(Some(r));
            }
        });
    });
    let restore_url = job_url(&job, &format!("/apps/{}/restore", api::encode(&stack)));
    let go = Callback::new(move |_| {
        let (url, req) = (restore_url.clone(), request());
        busy.set(true);
        error.set(None);
        spawn_local(async move {
            match api::start_task(&url, serde_json::to_string(&req).ok()).await {
                Ok(id) => {
                    let name = req.rename.clone().unwrap_or_default();
                    toast(Tone::Info, t("bk.ar.started").to_string());
                    close.try_run(());
                    match tasks::follow(&id).await {
                        Ok(t2) if t2.status == TaskStatus::Ok => toast(Tone::Ok, if name.is_empty() { t("bk.ar.done").to_string() } else { tf("bk.ar.done_as", &[("name", &name)]) }),
                        Ok(t2) => toast(Tone::Err, tasks::task_error(&t2)),
                        Err(_) => {}
                    }
                }
                Err(e) => {
                    let _ = busy.try_set(false);
                    let _ = error.try_set(Some(e.text()));
                }
            }
        });
    });

    let s1 = stack.clone();
    let version_pick = move || {
        let list: Vec<AppVersion> = versions.data.with(|l| l.iter().flatten().filter(|v| v.stack == s1).cloned().collect());
        let current = snap.get();
        let this = list.iter().find(|v| v.snapshot == current).cloned();
        let opts: Vec<(String, String)> = list.iter().map(|v| (v.snapshot.clone(), version_text(v))).collect();
        view! {
            {(opts.len() > 1).then(|| place_select("bk.ar.version", None, opts, snap.into(), Callback::new(move |v| snap.set(v))))}
            {this.map(|v| {
                let meta = [
                    Some(i18n::short_when(v.time_ms)),
                    (v.dumps > 0).then(|| tn("bk.app.n_dumps", u64::from(v.dumps), &[])),
                    v.bytes.map(i18n::bytes),
                ];
                view! {
                    <p class="small muted">{meta.into_iter().flatten().collect::<Vec<_>>().join(" · ")}</p>
                    {(!v.missing.is_empty()).then(|| ui::note(Tone::Warn, icons::TRIANGLE_ALERT, view! {
                        <div class="cell-main">
                            <span>{tr("bk.ar.incomplete")}</span>
                            <span class="small mono bk-wrap">{v.missing.join(", ")}</span>
                        </div>
                    }.into_any()))}
                    {(!v.absent.is_empty()).then(|| ui::note(Tone::Warn, icons::TRIANGLE_ALERT, view! {
                        <div class="cell-main">
                            <span>{tr("bk.ar.absent")}</span>
                            <span class="small mono bk-wrap">{v.absent.join(", ")}</span>
                        </div>
                    }.into_any()))}
                }
            })}
            {move || versions.err.get().map(|e| ui::error_box_text(crate::i18n::err_text(&e).to_string(), versions.retry()))}
        }
    };
    let volume_pick = move || {
        let mut opts = vec![(String::new(), t("bk.ar.original").to_string())];
        opts.extend(places.data.with(|p| p.iter().flatten().filter(|p| p.unavailable.is_none() && !p.on_system_disk()).map(|p| (p.label.clone(), crate::places::name(&p.label))).collect::<Vec<_>>()));
        place_select("bk.ar.volume", Some("bk.ar.volume_help"), opts, volume.into(), Callback::new(move |v| volume.set(v)))
    };
    let plan_view = move || match plan.get() {
        None => view! { <crate::ui::Skeleton lines=4 /> }.into_any(),
        Some(Err(e)) => ui::error_box_text(e, Callback::new(move |_| replace.update(|_| {}))),
        Some(Ok(p)) => {
            let exists = p.exists;
            let has_dumps = !p.dumps.is_empty();
            // also while "dumps" is chosen and this version has none: the way back to the files
            let db_choice = has_dumps || database.with_untracked(|d| d == "dumps");
            view! {
                {p.problems.iter().filter(|x| !said_by_folder(&p, x)).map(|x| {
                    let tone = if blocks(x.kind) { Tone::Err } else { Tone::Warn };
                    let detail = x.detail.clone();
                    ui::note(tone, tone.icon(), view! {
                        <div class="cell-main">
                            <span>{tr(problem_text(x.kind))}</span>
                            {(!detail.is_empty()).then(|| ui::tech_detail(detail))}
                        </div>
                    }.into_any())
                }).collect_view()}
                {exists.then(|| switch("bk.ar.replace", Some("bk.ar.replace_help"), replace.into(), Callback::new(move |v| replace.set(v))))}
                {db_choice.then(|| view! {
                    {segmented("bk.ar.database", DATABASE, database.into(), Callback::new(move |v| database.set(v)))}
                    <p class="field-help">{move || t(if database.get() == "dumps" { "bk.ar.db.dumps_help" } else { "bk.ar.db.files_help" })}</p>
                })}
                <h3 class="form-section">{tr("bk.ar.folders")}</h3>
                <p class="small muted mono bk-wrap">{p.stack_dir.clone()}</p>
                <ul class="bk-list">
                    {p.folders.iter().map(|f| {
                        let missing = f.snapshot.is_none();
                        let moved = f.from != f.to;
                        view! {
                            <li class="bk-entry">
                                <Icon icon=if missing { icons::CIRCLE_X } else { icons::FOLDER } size=16 />
                                <span class="cell-main">
                                    <span class="mono bk-wrap">{f.to.clone()}</span>
                                    <span class="cell-sub bk-wrap">{role_text(&f.role)}</span>
                                    {moved.then(|| view! { <span class="cell-sub mono bk-wrap">{tf("bk.ar.from", &[("path", &f.from)])}</span> })}
                                </span>
                                {missing.then(|| ui::chip(Tone::Err, ui::text(t(if f.absent { "bk.ar.chip_absent" } else { "bk.ar.chip_missing" }).to_string())))}
                                {(f.exists && !missing).then(|| ui::chip(Tone::Warn, ui::text(t("bk.ar.chip_exists").to_string())))}
                            </li>
                        }
                    }).collect_view()}
                </ul>
                {has_dumps.then(|| view! {
                    <h3 class="form-section">{tr("bk.app.dumps")}</h3>
                    <ul class="bk-list">
                        {p.dumps.iter().map(|d| {
                            let what = match (&d.database, d.globals) {
                                (_, true) => t("bk.ar.globals").to_string(),
                                (Some(db), _) => db.clone(),
                                (None, _) => t("bk.ar.all_dbs").to_string(),
                            };
                            let sub = [Some(engine_text(d.engine)), Some(d.service.clone()), Some(i18n::bytes(d.bytes)), Some(d.tool_version.clone()).filter(|v| !v.is_empty())];
                            view! {
                                <li class="bk-entry">
                                    <Icon icon=icons::DATABASE size=16 />
                                    <span class="cell-main">
                                        <span class="bk-wrap">{what}</span>
                                        <span class="cell-sub bk-wrap">{sub.into_iter().flatten().collect::<Vec<_>>().join(" · ")}</span>
                                    </span>
                                </li>
                            }
                        }).collect_view()}
                    </ul>
                })}
            }
            .into_any()
        }
    };
    let body = view! {
        {version_pick}
        {volume_pick}
        // replacing was agreed for the stack shown until now, not for one of another name
        {text_field("bk.ar.rename", rename.into(), Callback::new(move |v| { replace.set(false); rename.set(v); }), Signal::derive(|| None), In { mono: true, maxlength: 64, help: Some("bk.ar.rename_help"), ..In::default() })}
        {switch("bk.ar.start", Some("bk.ar.start_help"), start.into(), Callback::new(move |v| start.set(v)))}
        {plan_view}
        {crate::form::form_error(error)}
    }
    .into_any();
    let ready = Signal::derive(move || plan.with(|p| matches!(p, Some(Ok(p)) if can_restore(p))));
    let foot = save_bar_with(SaveBar {
        can_save: ready,
        danger: replace.into(),
        icon: Some(icons::ARCHIVE_RESTORE),
        label: Signal::derive(move || t(if replace.get() { "bk.ar.replace_go" } else { "bk.restore" }).to_string()),
        ..SaveBar::new(busy, "bk.restore", close, go)
    });
    ui::dialog(DlgKind::Wide, Signal::derive(move || tf("bk.ar.title", &[("name", &stack)])), close, body, Some(foot))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rynas_api_types::backup::AppRestoreProblem;

    #[test]
    fn only_a_missing_folder_lets_the_restore_start() {
        let mut p = AppRestorePlan { stack: "x".into(), stack_dir: "/vol1/docker/stacks/x".into(), folders: vec![], dumps: vec![], exists: false, docker_ready: true, problems: vec![] };
        assert!(can_restore(&p));
        p.problems.push(AppRestoreProblem { kind: AppRestoreProblemKind::FolderMissing, detail: String::new() });
        assert!(can_restore(&p));
        p.problems.push(AppRestoreProblem { kind: AppRestoreProblemKind::Exists, detail: String::new() });
        assert!(!can_restore(&p));
    }

    #[test]
    fn a_folder_without_its_version_is_said_once() {
        use rynas_api_types::backup::{AppFolderRole, AppRestoreFolder};
        let folder = AppRestoreFolder { from: "/volume1/media".into(), to: "/volume1/media".into(), role: AppFolderRole::Outside { mounts: vec![] }, snapshot: None, exists: false, absent: true };
        let p = AppRestorePlan { stack: "media".into(), stack_dir: "/volume1/docker/stacks/media".into(), folders: vec![folder], dumps: vec![], exists: false, docker_ready: true, problems: vec![] };
        let absent = AppRestoreProblem { kind: AppRestoreProblemKind::FolderAbsent, detail: "/volume1/media: missing at backup time, not backed up".into() };
        assert!(said_by_folder(&p, &absent));
        assert!(can_restore(&AppRestorePlan { problems: vec![absent], ..p.clone() }));
        let other = AppRestoreProblem { kind: AppRestoreProblemKind::FolderMissing, detail: "the manifest has no stack folder".into() };
        assert!(!said_by_folder(&p, &other));
    }
}
