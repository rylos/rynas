//! B1 alerts and automatic retry in rynasd (package D — docs/backup/b1-work-packages.md):
//! the global defaults route, a run's alerts (growth, file changes, change spike over the
//! learned baseline) stored into its history entry and raised as notifications, the
//! restore-only notification, and the retry policy of a job's scheduler task.
//!
//! The retry itself is the scheduler gate's (`crate::gate::after_run`): a failed scheduled
//! run is tried again up to the effective cap with its back-off, and notified only after the
//! last attempt. The gate reads the job's effective retry at each failure
//! ([`rynas_backup::alerts::effective_retry`], so changed defaults count at once) and gives
//! up at once on a failure no retry can fix ([`rynas_backup::alerts::retry_may_help`]: a
//! wrong repository password, a job in restore-only, a run refused for the destination's
//! free space: notified once, tried again by the next scheduled run).

use axum::Json;
use axum::extract::rejection::JsonRejection;
use axum::extract::State;
use axum::http::HeaderMap;
use rynas_api_types::backup::{
    AlertKind, AlertSettings, BACKUP_KEY, BackupAlert, BackupConfig, BackupDefaults, BackupJob, RestoreOnly,
    RestoreOnlyCause, RunStats,
};
use rynas_api_types::scheduler::RunPolicy;
use rynas_api_types::units::human_bytes;
use rynas_backup::history;
use rynas_notify::event::{code, field, oneshot};
use rynas_notify::{NewEvent, NotifyCategory, NotifySeverity};
use rynas_tasks::TaskCtx;

use super::{ResticSvc, RsState, audit, json_body, svc};
use crate::ops::{Res, user};
use crate::protection::{Protection, blocking, invalid};
use crate::services::{docs, stage};

/// The applied global defaults (built-in ones when none were applied).
fn applied_defaults(p: &Protection) -> BackupDefaults {
    match p.ops.config.applied(BACKUP_KEY) {
        Ok(Some(v)) => serde_json::from_value::<BackupConfig>(v).map(|c| c.defaults).unwrap_or_default(),
        _ => BackupDefaults::default(),
    }
}

/// After a run: its alerts into the run's history entry (and `last_run_stats`) and the
/// notifications, one per alert.
pub(super) async fn after_run(s: &ResticSvc, job: &BackupJob, run: &RunStats, ctx: &TaskCtx) {
    let state_dir = &s.prot.state_dir;
    let settings = applied_defaults(&s.prot).with(&job.overrides).alerts;
    // the run itself is the newest entry of the history
    let earlier: Vec<RunStats> = history::read(state_dir, &job.name)
        .into_iter()
        .filter(|r| r.started_ms != run.started_ms)
        .collect();
    let alerts = rynas_backup::alerts::evaluate(run, &earlier, &settings);
    if alerts.is_empty() {
        return;
    }
    if let Err(e) = rynas_backup::alerts::store(state_dir, &job.name, run.started_ms, &alerts) {
        tracing::warn!("backup {}: alerts not stored with the run: {e}", job.name);
    }
    let baseline = rynas_backup::alerts::baseline(&earlier, &settings);
    for a in &alerts {
        let ev = alert_event(&job.name, run, a, &settings, baseline);
        ctx.log(&format!("alert: {}", ev.title));
        s.prot.notifier.emit(ev);
    }
}

/// The notification of one alert of a run of `job` (`backup.growth`, `backup.file_changes`,
/// `backup.change_spike`).
fn alert_event(
    job: &str,
    run: &RunStats,
    a: &BackupAlert,
    settings: &AlertSettings,
    baseline: Option<rynas_backup::alerts::Baseline>,
) -> NewEvent {
    let cat = NotifyCategory::Backup;
    let ev = match a.kind {
        AlertKind::Growth => {
            let (added, threshold) = (human_bytes(a.value), human_bytes(a.threshold));
            let mut ev = oneshot(
                cat,
                NotifySeverity::Warning,
                "backup",
                format!("backup:job:{job}:growth"),
                format!("Backup job {job} added {added}"),
            );
            ev.body = format!("The run added {added} to the repository, more than the alert threshold of {threshold}.");
            field(field(code(ev, "backup.growth"), "added", added), "threshold", threshold)
        }
        AlertKind::FileChanges => {
            let previous = rynas_backup::alerts::previous_files(run);
            let mut ev = oneshot(
                cat,
                NotifySeverity::Warning,
                "backup",
                format!("backup:job:{job}:file_changes"),
                format!("Backup job {job}: many files changed"),
            );
            ev.body = format!(
                "Files added, changed or removed: {}, of {previous} in the previous version (the alert is set above {}%).",
                a.value, settings.change_pct
            );
            let ev = field(code(ev, "backup.file_changes"), "changes", a.value);
            field(field(ev, "previous", previous), "pct", settings.change_pct)
        }
        AlertKind::ChangeSpike => {
            let mut ev = oneshot(
                cat,
                NotifySeverity::Error,
                "backup",
                format!("backup:job:{job}:change_spike"),
                format!("Backup job {job}: far more changes than usual"),
            );
            let advice = "So many changes at once can mean files being encrypted by ransomware or a wrong disk mounted in place of a source: look at the change list of the newest version before the older versions are removed.";
            let ev = if a.files {
                let usual = baseline.map_or(0, |b| b.files);
                ev.body = format!(
                    "Files added, changed or removed: {}; usually about {usual}, and the alert is set above {}. {advice}",
                    a.value, a.threshold
                );
                field(field(field(ev, "changes", a.value), "usual_files", usual), "threshold_files", a.threshold)
            } else {
                let (added, threshold) = (human_bytes(a.value), human_bytes(a.threshold));
                let usual = human_bytes(baseline.map_or(0, |b| b.bytes));
                ev.body = format!("The run added {added}; it usually adds about {usual}, and the alert is set above {threshold}. {advice}");
                field(field(field(ev, "added", added), "usual", usual), "threshold", threshold)
            };
            field(code(ev, "backup.change_spike"), "factor", settings.spike_factor)
        }
    };
    field(ev, "name", job)
}

/// The `backup.restore_only` notification: a check of `job`'s repository found errors and
/// its backups stop until an administrator acknowledges (package B calls it when it sets
/// [`RestoreOnly`]).
pub(super) fn restore_only(s: &ResticSvc, job: &BackupJob, ro: &RestoreOnly) {
    s.prot.notifier.emit(restore_only_event(&job.name, ro));
}

fn restore_only_event(job: &str, ro: &RestoreOnly) -> NewEvent {
    let (cause, what) = match ro.cause {
        RestoreOnlyCause::Check => ("check", "repository check"),
        RestoreOnlyCause::Verify => ("verify", "data verification"),
    };
    let mut ev = oneshot(
        NotifyCategory::Backup,
        NotifySeverity::Error,
        "backup",
        format!("backup:job:{job}:restore_only"),
        format!("Backup job {job} only restores"),
    );
    ev.body = format!(
        "The {what} found errors in its repository: no backup runs until an administrator acknowledges them in Backup. Restores and browsing still work."
    );
    if let Some(first) = ro.errors.first() {
        ev.body.push_str(&format!("\nFirst error: {first}"));
    }
    field(field(code(ev, "backup.restore_only"), "name", job), "cause", cause)
}

/// `count` files or folders of `job`'s sources could not be read by a run (`first`: one of
/// them with its cause): the new version misses them, and the older versions, which may hold
/// them, stay until a run reads everything again.
pub(super) fn unread(s: &ResticSvc, job: &str, count: u64, first: &str) {
    s.prot.notifier.emit(unread_event(job, count, first));
}

fn unread_event(job: &str, count: u64, first: &str) -> NewEvent {
    let mut ev = oneshot(
        NotifyCategory::Backup,
        NotifySeverity::Warning,
        "backup",
        format!("backup:job:{job}:unread"),
        format!("Backup job {job}: some files could not be read"),
    );
    ev.body = format!(
        "Files and folders that could not be read and are missing from the new version: {count}. The first: {first}. A failing disk can be the cause: check the disks. The older versions, which may still have these files, are kept until a run reads everything again."
    );
    field(field(field(code(ev, "backup.unread"), "name", job), "count", count), "first", first)
}

/// The `always` after-backup hooks of `stacks` a run of `job` cut short by a rynasd stop
/// owed did not all run at the next start (`failures`): the apps may be left in their
/// backup state (maintenance mode on, say).
pub(super) fn hooks_owed(s: &ResticSvc, job: &str, stacks: &[String], failures: &[String]) {
    tracing::warn!(target: "rynas::audit", "backup {job}: owed after-backup hooks failed: {}", failures.join("; "));
    s.prot.notifier.emit(hooks_owed_event(job, stacks, failures));
}

fn hooks_owed_event(job: &str, stacks: &[String], failures: &[String]) -> NewEvent {
    let apps = stacks.join(", ");
    let mut ev = oneshot(
        NotifyCategory::Backup,
        NotifySeverity::Error,
        "backup",
        format!("backup:job:{job}:hooks_owed"),
        format!("Backup job {job}: after-backup hooks did not run"),
    );
    ev.body = format!(
        "rynasd stopped during a run of the job after the before-backup hooks of {apps} began; at its start the after-backup hooks marked always did not all run. Check those apps: they may still be in their backup state."
    );
    if let Some(first) = failures.first() {
        ev.body.push_str(&format!("\nFirst error: {first}"));
    }
    field(field(code(ev, "backup.hooks_owed"), "name", job), "apps", apps)
}

/// The run policy of a job's scheduler task: the job's effective retry (the applied defaults
/// with its overrides). The gate reads the current value again at each failure.
pub(super) fn task_policy(job: &BackupJob) -> RunPolicy {
    let defaults = match super::SVC.get() {
        Some(s) => applied_defaults(&s.prot),
        None => BackupDefaults::default(),
    };
    RunPolicy {
        retry: Some(defaults.with(&job.overrides).retry),
        ..RunPolicy::default()
    }
}

/// `GET /v1/backup/restic/defaults`: the global defaults (the session user's staged ones
/// when there are).
pub(super) async fn defaults_get(State(st): State<RsState>, h: HeaderMap) -> Res<Json<BackupDefaults>> {
    let (s, owner) = (svc(&st)?, user(&h)?);
    let d = blocking(&s.prot, move |p| {
        let (eff, _, _): (BackupConfig, BackupConfig, _) = docs(&p.ops.config, &owner, BACKUP_KEY)?;
        Ok(eff.defaults)
    })
    .await?;
    Ok(Json(d))
}

/// `PUT /v1/backup/restic/defaults`: stages new global defaults (key `backup`).
pub(super) async fn defaults_put(
    State(st): State<RsState>,
    h: HeaderMap,
    body: Result<Json<BackupDefaults>, JsonRejection>,
) -> Res<Json<BackupDefaults>> {
    let (s, owner) = (svc(&st)?, user(&h)?);
    let d = json_body(body)?;
    rynas_backup::alerts::check_defaults(&d).map_err(|(f, e)| invalid(e).field(f))?;
    let o = owner.clone();
    blocking(&s.prot, move |p| {
        let (mut eff, _, _): (BackupConfig, BackupConfig, _) = docs(&p.ops.config, &o, BACKUP_KEY)?;
        eff.defaults = d;
        stage(&p.ops.config, &o, BACKUP_KEY, &eff)
    })
    .await?;
    audit(&owner, "defaults staged");
    Ok(Json(d))
}
