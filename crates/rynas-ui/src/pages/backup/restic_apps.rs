//! B2: the apps of a backup job ([`BackupSource::App`], docs/backup/plan.md "B2 API").
//!
//! - The editor's "Apps" part: the Docker stacks of this NAS (`GET /api/v1/backup/apps`), one
//!   check each; a chosen app starts from the settings the NAS proposes for it (the catalogue's
//!   dump presets, or the databases found in its images).
//! - The app dialog: how it is kept consistent (keep running, dumps first, stop), the folders
//!   a backup reads and those left out (and why), the database dumps, the hooks run inside its
//!   containers (point, mode, condition, time limit), and Test (`POST …/apps/{stack}/test`,
//!   task `backup.app_test`: every dump into a discarding sink, every hook's service checked).
//!
//! A chosen app keeps every field of its [`AppBackup`] as loaded: the dialog edits a copy of
//! the whole value, so fields this interface does not show stay as they are.
//!
//! [`BackupSource::App`]: rynas_api_types::backup::BackupSource::App

use leptos::prelude::*;
use leptos::task::spawn_local;
use rynas_api_types::backup::{
    APP_DUMPS_MAX, APP_HOOKS_MAX, AppBackup, AppCandidate, AppFolder, AppFolderRole, AppHook, AppMode, AppMount, DbDump, DbEngine,
    HOOK_TIMEOUT_DEFAULT_S, HOOK_TIMEOUT_MAX_S, HookCondition, HookMode, HookPoint, SkipReason, SkippedFolder,
};

use crate::api;
use crate::form::{In, SaveBar, area_field, number_field, save_bar_with, segmented, select_field, switch, text_field};
use crate::i18n::{t, tf, tn, tr};
use crate::icons::{self, Icon};
use crate::pages::user_homes::place_select;
use crate::ui::{self, DlgKind, Remote, Tone};

/// The stacks a job can back up.
pub const APPS: &str = "/api/v1/backup/apps";

const MODES: &[(&str, &str)] = &[("keep_running", "bk.app.mode.keep_running"), ("dump_first", "bk.app.mode.dump_first"), ("stop", "bk.app.mode.stop")];
const ENGINES: &[(&str, &str)] = &[("postgres", "bk.app.engine.postgres"), ("mariadb", "bk.app.engine.mariadb"), ("sqlite", "bk.app.engine.sqlite")];
const POINTS: &[(&str, &str)] = &[("before_backup", "bk.app.point.before_backup"), ("after_backup", "bk.app.point.after_backup"), ("after_restore", "bk.app.point.after_restore")];
const HOOK_MODES: &[(&str, &str)] = &[("essential", "bk.app.hmode.essential"), ("optional", "bk.app.hmode.optional"), ("async", "bk.app.hmode.async")];
const CONDITIONS: &[(&str, &str)] = &[("success_only", "bk.app.cond.success_only"), ("always", "bk.app.cond.always")];

pub fn mode_id(m: AppMode) -> &'static str {
    match m {
        AppMode::KeepRunning => "keep_running",
        AppMode::DumpFirst => "dump_first",
        AppMode::Stop => "stop",
    }
}

fn mode_of(s: &str) -> AppMode {
    match s {
        "dump_first" => AppMode::DumpFirst,
        "stop" => AppMode::Stop,
        _ => AppMode::KeepRunning,
    }
}

fn engine_id(e: DbEngine) -> &'static str {
    match e {
        DbEngine::Postgres => "postgres",
        DbEngine::Mariadb => "mariadb",
        DbEngine::Sqlite => "sqlite",
    }
}

fn engine_of(s: &str) -> DbEngine {
    match s {
        "mariadb" => DbEngine::Mariadb,
        "sqlite" => DbEngine::Sqlite,
        _ => DbEngine::Postgres,
    }
}

/// The engine's name (`bk.app.engine.*`).
pub fn engine_text(e: DbEngine) -> String {
    t(match e {
        DbEngine::Postgres => "bk.app.engine.postgres",
        DbEngine::Mariadb => "bk.app.engine.mariadb",
        DbEngine::Sqlite => "bk.app.engine.sqlite",
    })
    .to_string()
}

fn point_id(p: HookPoint) -> &'static str {
    match p {
        HookPoint::BeforeBackup => "before_backup",
        HookPoint::AfterBackup => "after_backup",
        HookPoint::AfterRestore => "after_restore",
    }
}

fn point_of(s: &str) -> HookPoint {
    match s {
        "after_backup" => HookPoint::AfterBackup,
        "after_restore" => HookPoint::AfterRestore,
        _ => HookPoint::BeforeBackup,
    }
}

fn hook_mode_id(m: HookMode) -> &'static str {
    match m {
        HookMode::Essential => "essential",
        HookMode::Optional => "optional",
        HookMode::Async => "async",
    }
}

fn hook_mode_of(s: &str) -> HookMode {
    match s {
        "optional" => HookMode::Optional,
        "async" => HookMode::Async,
        _ => HookMode::Essential,
    }
}

fn condition_id(c: HookCondition) -> &'static str {
    match c {
        HookCondition::SuccessOnly => "success_only",
        HookCondition::Always => "always",
    }
}

fn condition_of(s: &str) -> HookCondition {
    if s == "always" { HookCondition::Always } else { HookCondition::SuccessOnly }
}

/// One line about how an app is backed up: its mode, then its dumps and hooks when it has any.
pub fn summary(a: &AppBackup) -> String {
    let mut parts = vec![t(MODES.iter().find(|(v, _)| *v == mode_id(a.mode)).map(|(_, k)| *k).unwrap_or("bk.app.mode.keep_running")).to_string()];
    if !a.dumps.is_empty() {
        parts.push(tn("bk.app.n_dumps", a.dumps.len() as u64, &[]));
    }
    if !a.hooks.is_empty() {
        parts.push(tn("bk.app.n_hooks", a.hooks.len() as u64, &[]));
    }
    parts.join(" · ")
}

/// What a folder of an app is, in words.
pub fn role_text(role: &AppFolderRole) -> String {
    match role {
        AppFolderRole::Stack => t("bk.app.role.stack").to_string(),
        AppFolderRole::Outside { mounts } => match mounts_text(mounts) {
            m if m.is_empty() => t("bk.app.role.outside").to_string(),
            m => tf("bk.app.role.outside_at", &[("mounts", &m)]),
        },
        AppFolderRole::Volume { name } => tf("bk.app.role.volume", &[("name", name)]),
    }
}

fn mounts_text(mounts: &[AppMount]) -> String {
    mounts.iter().map(|m| format!("{}:{}", m.service, m.target)).collect::<Vec<_>>().join(", ")
}

fn reason_text(r: SkipReason) -> &'static str {
    match r {
        SkipReason::Share => "bk.app.skip.share",
        SkipReason::System => "bk.app.skip.system",
        SkipReason::TurnedOff => "bk.app.skip.turned_off",
        SkipReason::Cache => "bk.app.skip.cache",
    }
}

fn folders_for(cand: &AppCandidate, a: &AppBackup) -> (Vec<AppFolder>, Vec<SkippedFolder>) {
    let mut read = Vec::new();
    let mut skipped = Vec::new();
    for f in &cand.folders {
        let off = match &f.role {
            AppFolderRole::Stack => false,
            AppFolderRole::Outside { .. } => !a.outside_folders,
            AppFolderRole::Volume { .. } => !a.named_volumes,
        };
        if off {
            let mounts = if let AppFolderRole::Outside { mounts } = &f.role { mounts.clone() } else { Vec::new() };
            skipped.push(SkippedFolder { path: f.path.clone(), reason: SkipReason::TurnedOff, mounts });
        } else {
            read.push(f.clone());
        }
    }
    skipped.extend(cand.skipped.iter().cloned());
    (read, skipped)
}

/// The editor's "Apps" part: one check per stack of this NAS, Settings for each chosen one.
/// `apps` holds the chosen apps with all their fields; `job` is the job being edited (its own
/// name is not listed among the jobs that already back an app up).
pub fn apps_section(apps: RwSignal<Vec<AppBackup>>, job: Option<String>) -> AnyView {
    let list = Remote::<Vec<AppCandidate>>::new(APPS);
    // the app whose settings are open: its candidate (when the NAS still has it) and value
    let open = RwSignal::new(None::<(Option<AppCandidate>, AppBackup)>);
    let job = StoredValue::new(job);
    let body = move || {
        if let Some(v) = list.gate(3) {
            return v;
        }
        let cands = list.data.get().unwrap_or_default();
        // chosen apps the NAS no longer lists stay (kept, shown as missing)
        let gone: Vec<AppBackup> = apps.with(|l| l.iter().filter(|a| !cands.iter().any(|c| c.stack == a.stack)).cloned().collect());
        if cands.is_empty() && gone.is_empty() {
            return view! { <p class="field-help">{tr("bk.app.none")}</p> }.into_any();
        }
        let rows = cands
            .into_iter()
            .map(|c| app_row(c.stack.clone(), Some(c), apps, open, job))
            .chain(gone.into_iter().map(|a| app_row(a.stack.clone(), None, apps, open, job)))
            .collect::<Vec<_>>();
        ui::table("", &["bk.app.col.app", "bk.app.col.how", ""], rows)
    };
    view! {
        <div class="field">
            <span class="field-label">{tr("bk.app.title")}</span>
            <span class="field-help">{tr("bk.app.help")}</span>
            {body}
        </div>
        {move || open.get().map(|(c, a)| {
            let close = Callback::new(move |_| open.set(None));
            let save = Callback::new(move |v: AppBackup| {
                apps.update(|l| if let Some(x) = l.iter_mut().find(|x| x.stack == v.stack) { *x = v.clone(); } else { l.push(v.clone()); });
                open.set(None);
            });
            app_dialog(c, a, save, close)
        })}
    }
    .into_any()
}

fn app_row(
    stack: String,
    cand: Option<AppCandidate>,
    apps: RwSignal<Vec<AppBackup>>,
    open: RwSignal<Option<(Option<AppCandidate>, AppBackup)>>,
    job: StoredValue<Option<String>>,
) -> AnyView {
    let s1 = stack.clone();
    let chosen = Memo::new(move |_| apps.with(|l| l.iter().find(|a| a.stack == s1).cloned()));
    let suggested = cand.as_ref().map(|c| c.suggested.clone()).unwrap_or_else(|| AppBackup::new(stack.clone()));
    let s2 = stack.clone();
    let toggle = move |ev: leptos::ev::Event| {
        let on = event_target_checked(&ev);
        let s = suggested.clone();
        apps.update(|l| {
            l.retain(|a| a.stack != s2);
            if on {
                l.push(s);
            }
        });
    };
    let others: Vec<String> = cand.as_ref().map(|c| c.jobs.iter().filter(|j| job.with_value(|me| me.as_deref() != Some(j.as_str()))).cloned().collect()).unwrap_or_default();
    let catalog = cand.as_ref().and_then(|c| c.catalog.as_ref()).map(|cat| format!("{} {}", cat.app, cat.version));
    let dir = cand.as_ref().and_then(|c| c.stack_dir.clone());
    let no_dir = cand.as_ref().is_some_and(|c| c.stack_dir.is_none());
    let known = cand.as_ref().is_some_and(|c| c.stack_dir.is_some());
    let running = cand.as_ref().map(|c| c.running);
    let c_open = cand.clone();
    let s3 = stack.clone();
    let settings = ui::icon_btn(
        icons::SETTINGS,
        ui::verb_name("bk.app.settings", &stack),
        false,
        Signal::derive(move || chosen.with(Option::is_none)),
        Callback::new(move |_| {
            if let Some(a) = chosen.get_untracked() {
                open.set(Some((c_open.clone(), a)));
            }
        }),
    );
    let label = ui::verb_name("bk.app.include", &s3);
    ui::row(vec![
        ui::cell("bk.app.col.app", "", view! {
            <label class="check">
                // a stack without a folder rynas knows cannot be an app (its folders can be
                // chosen as folders); one already chosen can still be removed
                <input type="checkbox" aria-label=label disabled=move || !known && chosen.with(Option::is_none) prop:checked=move || chosen.with(Option::is_some) on:change=toggle />
                <span class="cell-main">
                    <span class="mono">{stack.clone()}</span>
                    {catalog.map(|c| view! { <span class="cell-sub bk-wrap">{c}</span> })}
                    {dir.map(|d| view! { <span class="cell-sub mono bk-wrap">{d}</span> })}
                    {no_dir.then(|| view! { <span class="cell-sub bk-wrap">{tr("bk.app.no_folder")}</span> })}
                    {(!others.is_empty()).then(|| view! { <span class="cell-sub bk-wrap">{tf("bk.app.in_jobs", &[("jobs", &others.join(", "))])}</span> })}
                </span>
            </label>
        }.into_any()),
        ui::cell("bk.app.col.how", "", view! {
            <div class="cell-main">
                {move || match chosen.get() {
                    Some(a) => view! { <span class="bk-wrap">{summary(&a)}</span> }.into_any(),
                    None => view! { <span class="muted">{tr("bk.app.not_included")}</span> }.into_any(),
                }}
                {match (cand.is_some(), running) {
                    (false, _) => Some(ui::status(Tone::Warn, t("bk.app.gone").to_string())),
                    (true, Some(false)) => Some(ui::status(Tone::Unknown, t("bk.app.stopped").to_string())),
                    _ => None,
                }}
            </div>
        }.into_any()),
        ui::actions(settings),
    ])
}

/// A text of a list (databases, a command, excludes) edited as one field: the typed text stays
/// as typed (an Enter or a comma being typed is not taken away), the list is set from it.
fn list_field(label: &'static str, help: Option<&'static str>, init: Vec<String>, sep: char, set: Callback<Vec<String>>, mono: bool) -> AnyView {
    let text = RwSignal::new(init.join(if sep == '\n' { "\n" } else { ", " }));
    let split = move |s: &str| s.split(sep).map(|x| x.trim().to_string()).filter(|x| !x.is_empty()).collect::<Vec<_>>();
    if sep == '\n' {
        // (a text area is always in the interface's text font)
        area_field(label, text.into(), Callback::new(move |v: String| { set.run(split(&v)); text.set(v); }), help, "")
    } else {
        text_field(label, text.into(), Callback::new(move |v: String| { set.run(split(&v)); text.set(v); }), Signal::derive(|| None), In { mono, help, ..In::default() })
    }
}

/// The first problem of an app's settings (an i18n key), checked before the dialog closes; the
/// NAS checks them again when the job is saved.
fn check(a: &AppBackup) -> Option<&'static str> {
    if a.dumps.len() > APP_DUMPS_MAX || a.hooks.len() > APP_HOOKS_MAX {
        return Some("bk.app.v.too_many");
    }
    for d in &a.dumps {
        if d.service.trim().is_empty() {
            return Some("bk.app.v.service");
        }
        if d.engine == DbEngine::Sqlite && !d.path.starts_with('/') {
            return Some("bk.app.v.sqlite_path");
        }
    }
    for h in &a.hooks {
        if h.service.trim().is_empty() {
            return Some("bk.app.v.service");
        }
        if h.command.is_empty() {
            return Some("bk.app.v.command");
        }
        if h.timeout_s == 0 || h.timeout_s > HOOK_TIMEOUT_MAX_S {
            return Some("bk.app.v.timeout");
        }
    }
    None
}

/// The settings of one app: mode, folders, dumps, hooks and Test.
fn app_dialog(cand: Option<AppCandidate>, init: AppBackup, save: Callback<AppBackup>, close: Callback<()>) -> AnyView {
    let stack = init.stack.clone();
    let draft = RwSignal::new(init);
    let error = RwSignal::new(None::<String>);
    let busy = RwSignal::new(false);
    let testing = RwSignal::new(false);
    let test_task = RwSignal::new(None::<String>);
    let mut services: Vec<String> = cand.as_ref().map(|c| c.services.clone()).unwrap_or_default();
    draft.with_untracked(|a| {
        for s in a.dumps.iter().map(|d| &d.service).chain(a.hooks.iter().map(|h| &h.service)) {
            if !s.is_empty() && !services.contains(s) {
                services.push(s.clone());
            }
        }
    });
    let services = StoredValue::new(services);
    let first_service = move || services.with_value(|s| s.first().cloned().unwrap_or_default());
    let service_opts = move || services.with_value(|s| s.iter().map(|x| (x.clone(), x.clone())).collect::<Vec<_>>());

    let mode = Signal::derive(move || draft.with(|a| mode_id(a.mode).to_string()));
    let mode_help = move || {
        t(match draft.with(|a| a.mode) {
            AppMode::KeepRunning => "bk.app.mode.keep_running_help",
            AppMode::DumpFirst => "bk.app.mode.dump_first_help",
            AppMode::Stop => "bk.app.mode.stop_help",
        })
    };
    let has_db = cand.as_ref().is_some_and(|c| !c.suggested.dumps.is_empty());
    let folders = {
        let cand = cand.clone();
        move || {
            let Some(c) = cand.clone() else {
                return ui::note(Tone::Warn, icons::TRIANGLE_ALERT, ui::text(t("bk.app.gone_text").to_string()));
            };
            let (read, skipped) = draft.with(|a| folders_for(&c, a));
            view! {
                <ul class="bk-list">
                    {read.into_iter().map(|f| view! {
                        <li class="bk-entry">
                            <Icon icon=if matches!(f.role, AppFolderRole::Volume { .. }) { icons::DATABASE } else { icons::FOLDER } size=16 />
                            <span class="cell-main">
                                <span class="mono bk-wrap">{f.path.clone()}</span>
                                <span class="cell-sub bk-wrap">{role_text(&f.role)}</span>
                            </span>
                        </li>
                    }).collect_view()}
                </ul>
                {(!skipped.is_empty()).then(|| view! {
                    <h4 class="mini-title">{tr("bk.app.left_out")}</h4>
                    <ul class="bk-list">
                        {skipped.into_iter().map(|s| view! {
                            <li class="bk-entry">
                                <Icon icon=icons::EYE_OFF size=16 />
                                <span class="cell-main">
                                    <span class="mono bk-wrap">{s.path.clone()}</span>
                                    <span class="cell-sub bk-wrap">{tr(reason_text(s.reason))}{(!s.mounts.is_empty()).then(|| format!(" · {}", mounts_text(&s.mounts)))}</span>
                                </span>
                            </li>
                        }).collect_view()}
                    </ul>
                })}
            }
            .into_any()
        }
    };

    // ---- dumps: rows rebuilt only when one is added or removed
    let n_dumps = Memo::new(move |_| draft.with(|a| a.dumps.len()));
    let dump_get = move |i: usize, f: fn(&DbDump) -> String| Signal::derive(move || draft.with(|a| a.dumps.get(i).map(f).unwrap_or_default()));
    let dump_set = move |i: usize, f: fn(&mut DbDump, String)| Callback::new(move |v: String| draft.update(|a| if let Some(d) = a.dumps.get_mut(i) { f(d, v) }));
    let dumps = move || {
        let n = n_dumps.get();
        if n == 0 {
            return ui::empty_line(if has_db { "bk.app.no_dumps_db" } else { "bk.app.no_dumps" });
        }
        (0..n)
            .map(|i| {
                let sqlite = Memo::new(move |_| draft.with(|a| a.dumps.get(i).is_some_and(|d| d.engine == DbEngine::Sqlite)));
                let remove = ui::icon_btn(icons::TRASH_2, ui::verb_name("delete", &tf("bk.app.dump_n", &[("n", &(i + 1).to_string())])), true, Signal::stored(false), Callback::new(move |_| draft.update(|a| { if i < a.dumps.len() { a.dumps.remove(i); } })));
                view! {
                    <div class="sec-head"><h4 class="mini-title">{tf("bk.app.dump_n", &[("n", &(i + 1).to_string())])}</h4><div class="sec-head-actions">{remove}</div></div>
                    <div class="form-row">
                        {select_field("bk.app.engine", None, ENGINES, dump_get(i, |d| engine_id(d.engine).to_string()), dump_set(i, |d, v| d.engine = engine_of(&v)))}
                        {place_select("bk.app.service", None, service_opts(), dump_get(i, |d| d.service.clone()), dump_set(i, |d, v| d.service = v))}
                    </div>
                    {move || if sqlite.get() {
                        text_field("bk.app.sqlite_path", dump_get(i, |d| d.path.clone()), dump_set(i, |d, v| d.path = v.trim().to_string()), Signal::derive(|| None), In { mono: true, placeholder: "/config/app.db", help: Some("bk.app.sqlite_path_help"), ..In::default() })
                    } else {
                        // as they are now: the engine may have been changed and changed back
                        let dbs = draft.with_untracked(|a| a.dumps.get(i).map(|d| d.databases.clone()).unwrap_or_default());
                        view! {
                            {list_field("bk.app.databases", Some("bk.app.databases_help"), dbs, ',', Callback::new(move |v| draft.update(|a| if let Some(d) = a.dumps.get_mut(i) { d.databases = v; })), true)}
                            <div class="form-row">
                                {text_field("bk.app.db_user", dump_get(i, |d| d.user.clone()), dump_set(i, |d, v| d.user = v.trim().to_string()), Signal::derive(|| None), In { mono: true, help: Some("bk.app.db_user_help"), ..In::default() })}
                                {text_field("bk.app.password_env", dump_get(i, |d| d.password_env.clone()), dump_set(i, |d, v| d.password_env = v.trim().to_string()), Signal::derive(|| None), In { mono: true, placeholder: "POSTGRES_PASSWORD", help: Some("bk.app.password_env_help"), ..In::default() })}
                            </div>
                        }
                        .into_any()
                    }}
                }
                .into_any()
            })
            .collect_view()
            .into_any()
    };
    let add_dump = move |_: leptos::ev::MouseEvent| {
        let service = first_service();
        draft.update(|a| a.dumps.push(DbDump { engine: DbEngine::Postgres, service, databases: Vec::new(), user: String::new(), password_env: String::new(), path: String::new() }));
    };

    // ---- hooks
    let n_hooks = Memo::new(move |_| draft.with(|a| a.hooks.len()));
    let hook_get = move |i: usize, f: fn(&AppHook) -> String| Signal::derive(move || draft.with(|a| a.hooks.get(i).map(f).unwrap_or_default()));
    let hook_set = move |i: usize, f: fn(&mut AppHook, String)| Callback::new(move |v: String| draft.update(|a| if let Some(h) = a.hooks.get_mut(i) { f(h, v) }));
    let hooks = move || {
        let n = n_hooks.get();
        if n == 0 {
            return ui::empty_line("bk.app.no_hooks");
        }
        (0..n)
            .map(|i| {
                let h0 = draft.with_untracked(|a| a.hooks[i].clone());
                let after = Memo::new(move |_| draft.with(|a| a.hooks.get(i).is_some_and(|h| h.point != HookPoint::BeforeBackup)));
                let remove = ui::icon_btn(icons::TRASH_2, ui::verb_name("delete", &tf("bk.app.hook_n", &[("n", &(i + 1).to_string())])), true, Signal::stored(false), Callback::new(move |_| draft.update(|a| { if i < a.hooks.len() { a.hooks.remove(i); } })));
                view! {
                    <div class="sec-head"><h4 class="mini-title">{tf("bk.app.hook_n", &[("n", &(i + 1).to_string())])}</h4><div class="sec-head-actions">{remove}</div></div>
                    <div class="form-row">
                        {select_field("bk.app.point", None, POINTS, hook_get(i, |h| point_id(h.point).to_string()), hook_set(i, |h, v| h.point = point_of(&v)))}
                        {place_select("bk.app.service", None, service_opts(), hook_get(i, |h| h.service.clone()), hook_set(i, |h, v| h.service = v))}
                    </div>
                    {list_field("bk.app.command", Some("bk.app.command_help"), h0.command.clone(), '\n', Callback::new(move |v| draft.update(|a| if let Some(h) = a.hooks.get_mut(i) { h.command = v; })), true)}
                    {segmented("bk.app.hmode", HOOK_MODES, hook_get(i, |h| hook_mode_id(h.mode).to_string()), hook_set(i, |h, v| h.mode = hook_mode_of(&v)))}
                    {move || after.get().then(|| segmented("bk.app.cond", CONDITIONS, hook_get(i, |h| condition_id(h.condition).to_string()), hook_set(i, |h, v| h.condition = condition_of(&v))))}
                    {number_field("bk.app.timeout", Some("bk.app.timeout_help"), hook_get(i, |h| h.timeout_s.to_string()), hook_set(i, |h, v| h.timeout_s = v.trim().parse().unwrap_or(0)), 1, i64::from(HOOK_TIMEOUT_MAX_S))}
                }
                .into_any()
            })
            .collect_view()
            .into_any()
    };
    let add_hook = move |_: leptos::ev::MouseEvent| {
        let service = first_service();
        draft.update(|a| {
            a.hooks.push(AppHook {
                point: HookPoint::BeforeBackup,
                service,
                command: Vec::new(),
                mode: HookMode::Essential,
                condition: HookCondition::SuccessOnly,
                timeout_s: HOOK_TIMEOUT_DEFAULT_S,
            })
        });
    };

    // ---- Test: the dumps into a discarding sink, the hooks' services checked
    let s_test = stack.clone();
    let test = Callback::new(move |_| {
        if let Some(k) = draft.with_untracked(check) {
            error.set(Some(t(k).to_string()));
            return;
        }
        error.set(None);
        testing.set(true);
        test_task.set(None);
        let url = format!("{APPS}/{}/test", api::encode(&s_test));
        let body = draft.with_untracked(|a| serde_json::to_string(a).ok());
        spawn_local(async move {
            match api::start_task(&url, body).await {
                Ok(id) => {
                    let _ = test_task.try_set(Some(id));
                }
                Err(e) => {
                    let _ = testing.try_set(false);
                    let _ = error.try_set(Some(e.text()));
                }
            }
        });
    });
    let can_test = cand.as_ref().is_some_and(|c| c.stack_dir.is_some());
    // the test's progress is at the end of a long dialog: brought into sight when it starts
    let test_node = NodeRef::<leptos::html::Div>::new();
    Effect::new(move |_| {
        if test_task.with(Option::is_some)
            && let Some(el) = test_node.get()
        {
            let o = web_sys::ScrollIntoViewOptions::new();
            o.set_block(web_sys::ScrollLogicalPosition::Nearest);
            el.scroll_into_view_with_scroll_into_view_options(&o);
        }
    });
    // a problem found by Done or Test is shown at the end too: brought into sight
    let err_node = NodeRef::<leptos::html::Div>::new();
    Effect::new(move |_| {
        if error.with(Option::is_some)
            && let Some(el) = err_node.get()
        {
            let o = web_sys::ScrollIntoViewOptions::new();
            o.set_block(web_sys::ScrollLogicalPosition::Nearest);
            el.scroll_into_view_with_scroll_into_view_options(&o);
        }
    });
    let test_view = move || {
        test_task.get().map(|id| {
            view! {
                <div aria-live="polite" node_ref=test_node>
                    <crate::tasks::TaskRun id=id on_done=Callback::new(move |_| { let _ = testing.try_set(false); }) />
                </div>
            }
        })
    };

    let body = view! {
        {cand.as_ref().and_then(|c| c.stack_dir.clone()).map(|d| view! { <p class="small muted mono bk-wrap">{d}</p> })}
        {segmented("bk.app.mode", MODES, mode, Callback::new(move |v: String| draft.update(|a| a.mode = mode_of(&v))))}
        <p class="field-help">{mode_help}</p>
        {move || (draft.with(|a| a.mode == AppMode::DumpFirst && a.dumps.is_empty())).then(|| ui::note(Tone::Warn, icons::TRIANGLE_ALERT, ui::text(t("bk.app.dump_first_none").to_string())))}

        <h3 class="form-section">{tr("bk.app.folders")}</h3>
        {folders}
        {switch("bk.app.named_volumes", Some("bk.app.named_volumes_help"), Signal::derive(move || draft.with(|a| a.named_volumes)), Callback::new(move |v| draft.update(|a| a.named_volumes = v)))}
        {switch("bk.app.outside_folders", Some("bk.app.outside_folders_help"), Signal::derive(move || draft.with(|a| a.outside_folders)), Callback::new(move |v| draft.update(|a| a.outside_folders = v)))}
        {list_field("bk.app.excludes", Some("bk.app.excludes_help"), draft.with_untracked(|a| a.excludes.clone()), '\n', Callback::new(move |v| draft.update(|a| a.excludes = v)), true)}

        <div class="sec-head">
            <h3 class="form-section">{tr("bk.app.dumps")}</h3>
            <div class="sec-head-actions">
                <button type="button" class="btn ghost sm" disabled=move || { n_dumps.get() >= APP_DUMPS_MAX } on:click=add_dump><Icon icon=icons::PLUS size=14 />{tr("bk.app.add_dump")}</button>
            </div>
        </div>
        <p class="field-help">{tr("bk.app.dumps_help")}</p>
        {dumps}

        <div class="sec-head">
            <h3 class="form-section">{tr("bk.app.hooks")}</h3>
            <div class="sec-head-actions">
                <button type="button" class="btn ghost sm" disabled=move || { n_hooks.get() >= APP_HOOKS_MAX } on:click=add_hook><Icon icon=icons::PLUS size=14 />{tr("bk.app.add_hook")}</button>
            </div>
        </div>
        <p class="field-help">{tr("bk.app.hooks_help")}</p>
        {hooks}
        {test_view}
        <div node_ref=err_node>{crate::form::form_error(error)}</div>
    }
    .into_any();
    let secondary = can_test.then(|| {
        view! {
            <button type="button" class="btn ghost" disabled=move || testing.get() on:click=move |_| test.run(())>
                {crate::form::spinner(testing)}<Icon icon=icons::PLAY size=16 />{tr("bk.app.test")}
            </button>
        }
        .into_any()
    });
    let done = Callback::new(move |_| match draft.with_untracked(check) {
        Some(k) => error.set(Some(t(k).to_string())),
        None => save.run(draft.get_untracked()),
    });
    let foot = save_bar_with(SaveBar { secondary, icon: Some(icons::CHECK), ..SaveBar::new(busy, "bk.app.done", close, done) });
    ui::dialog(DlgKind::Wide, Signal::derive(move || tf("bk.app.title_of", &[("name", &stack)])), close, body, Some(foot))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cand() -> AppCandidate {
        AppCandidate {
            stack: "immich".into(),
            stack_dir: Some("/vol1/docker/stacks/immich".into()),
            catalog: None,
            services: vec!["db".into(), "server".into()],
            running: true,
            folders: vec![
                AppFolder { path: "/vol1/docker/stacks/immich".into(), role: AppFolderRole::Stack },
                AppFolder { path: "/vol2/immich-ml".into(), role: AppFolderRole::Outside { mounts: vec![] } },
                AppFolder { path: "/var/lib/docker/volumes/immich_pg/_data".into(), role: AppFolderRole::Volume { name: "immich_pg".into() } },
            ],
            skipped: vec![SkippedFolder { path: "/vol1/photos".into(), reason: SkipReason::Share, mounts: vec![] }],
            suggested: AppBackup::new("immich"),
            jobs: vec![],
        }
    }

    #[test]
    fn the_switches_move_folders_to_the_left_out_list() {
        let c = cand();
        let mut a = AppBackup::new("immich");
        let (read, skipped) = folders_for(&c, &a);
        assert_eq!(read.len(), 3);
        assert_eq!(skipped.len(), 1);
        a.named_volumes = false;
        a.outside_folders = false;
        let (read, skipped) = folders_for(&c, &a);
        assert_eq!(read.len(), 1);
        assert_eq!(skipped.iter().filter(|s| s.reason == SkipReason::TurnedOff).count(), 2);
    }

    #[test]
    fn a_check_finds_a_hook_without_a_command_and_a_bad_sqlite_path() {
        let mut a = AppBackup::new("x");
        assert_eq!(check(&a), None);
        a.hooks.push(AppHook { point: HookPoint::BeforeBackup, service: "db".into(), command: vec![], mode: HookMode::Essential, condition: HookCondition::SuccessOnly, timeout_s: 300 });
        assert_eq!(check(&a), Some("bk.app.v.command"));
        a.hooks[0].command = vec!["true".into()];
        a.hooks[0].timeout_s = HOOK_TIMEOUT_MAX_S + 1;
        assert_eq!(check(&a), Some("bk.app.v.timeout"));
        a.hooks.clear();
        a.dumps.push(DbDump { engine: DbEngine::Sqlite, service: "app".into(), databases: vec![], user: String::new(), password_env: String::new(), path: "relative/path".into() });
        assert_eq!(check(&a), Some("bk.app.v.sqlite_path"));
    }
}
