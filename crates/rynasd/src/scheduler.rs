//! Task Scheduler endpoints of the internal API (`/v1/scheduler/...`, public under
//! `/api/v1/scheduler/...`).
//!
//! Writes stage the `scheduler` key of the session user (`POST /v1/config/apply` applies:
//! units, scripts, `daemon-reload`, timers); "run now" starts the applied unit. Two routes
//! are internal only (rynas-web never forwards them): `finished`, called by
//! `rynasctl task-finished` from `ExecStopPost=` of every task unit, `gate`, called by
//! `rynasctl gate` from `ExecCondition=` of every task unit ([`crate::gate`]), and `execute`,
//! called by `rynasctl job run` from the units of internal tasks. Pauses (`/pause`,
//! `/resume`, per task too) take effect at once, without an apply.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::rejection::JsonRejection;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use rynas_api_types::scheduler::{
    CalendarPreview, CalendarPreviewRequest, CalendarSyntax, CronEntry, NotifyPolicy, Overlap, PauseInfo,
    PauseRequest, QueueEntry, RunConflicts, RunNowRequest, RunTrigger, SchedulePreview,
    SchedulePreviewRequest, ScheduledTask, SchedulerConfig, SchedulerPause, SystemTimer,
    TaskAction, TaskRun, TaskStatus, TaskView, YieldInfo,
};
use rynas_scheduler::gate::{GateAnswer, GateRequest};
use rynas_api_types::snapshots::SnapshotsConfig;
use rynas_api_types::{StagedChanges, TaskStarted, error_codes};
use rynas_btrfs::SNAPSHOTS_KEY;
use rynas_notify::event::{code, field, firing, oneshot, resolved};
use rynas_notify::{BodyFormat, NewEvent, NotifyCategory, NotifySeverity};
use rynas_scheduler::calendar::{Converted, cron_to_calendar, plausible_calendar};
use rynas_scheduler::domain::{check_locked, normalize_task, valid_task_id};
use rynas_scheduler::history::{NewRun, OUTPUT_MAX};
use rynas_scheduler::units::{UNIT_PREFIX, service_name, timer_name};
use rynas_scheduler::{SCHEDULER_KEY, cron};
use serde::{Deserialize, Serialize};

use crate::error::created;
use crate::ops::{Error, Res, user};
use crate::protection::{
    Page, ProtState, Protection, Runtime, blocking, conflict, invalid, not_found, prot,
};
use crate::services::{docs, pending_op, stage};

/// Body of the internal `POST /v1/scheduler/tasks/{id}/finished` (`rynasctl task-finished`,
/// from the variables systemd gives `ExecStopPost=`).
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct TaskFinished {
    /// `$INVOCATION_ID`.
    pub invocation_id: String,
    /// `$SERVICE_RESULT`.
    pub result: String,
    /// `$EXIT_CODE`: `exited`, `killed`, `dumped`.
    #[serde(default)]
    pub exit_code: String,
    /// `$EXIT_STATUS`: a number or a signal name.
    #[serde(default)]
    pub exit_status: String,
}

pub fn router(st: ProtState) -> Router {
    Router::new()
        .route("/v1/scheduler/tasks", get(list).post(create))
        .route(
            "/v1/scheduler/tasks/preview-calendar",
            post(preview_calendar),
        )
        .route("/v1/scheduler/preview", post(preview))
        .route(
            "/v1/scheduler/tasks/{id}",
            get(get_one).put(put).delete(delete),
        )
        .route("/v1/scheduler/tasks/{id}/run", post(run_now))
        .route("/v1/scheduler/tasks/{id}/conflicts", get(conflicts))
        .route("/v1/scheduler/queue", get(queue))
        .route("/v1/scheduler/tasks/{id}/enable", post(enable))
        .route("/v1/scheduler/tasks/{id}/disable", post(disable))
        .route("/v1/scheduler/tasks/{id}/history", get(history))
        .route("/v1/scheduler/tasks/{id}/history/{n}", get(history_one))
        .route("/v1/scheduler/tasks/{id}/live", get(live))
        .route("/v1/scheduler/tasks/{id}/pause", post(pause_task))
        .route("/v1/scheduler/tasks/{id}/resume", post(resume_task))
        .route("/v1/scheduler/pause", get(pause_state).post(pause_all))
        .route("/v1/scheduler/resume", post(resume_all))
        .route("/v1/scheduler/system-timers", get(system_timers))
        .route("/v1/scheduler/cron-entries", get(cron_entries))
        .merge(crate::schedule_view::routes())
        .merge(root_routes())
        .with_state(st)
}

/// Internal only, called by `rynasctl` (root) from the task units: never forwarded by
/// rynas-web, and refused unless the connection's peer is uid 0.
fn root_routes() -> Router<ProtState> {
    Router::new()
        .route("/v1/scheduler/tasks/{id}/finished", post(finished))
        .route("/v1/scheduler/tasks/{id}/execute", post(execute))
        .route("/v1/scheduler/tasks/{id}/gate", post(gate))
        .route_layer(axum::middleware::from_fn(crate::server::require_root_peer))
}

fn check_id(id: &str) -> Res<()> {
    if valid_task_id(id) {
        Ok(())
    } else {
        Err(Error::bad_request("invalid task id"))
    }
}

fn json_body<T>(b: Result<Json<T>, JsonRejection>) -> Res<T> {
    b.map(|Json(v)| v).map_err(Error::from)
}

/// A user task running as `root`: only administrators create, change, delete, enable,
/// disable or run one (checked against the system groups, [`crate::roles`]).
fn guard_root_task(p: &Protection, who: &str, t: &ScheduledTask) -> Res<()> {
    if t.action.user() == Some("root") {
        p.ops
            .admins
            .require_admin(who, &format!("task {} runs as root", t.id))
    } else {
        Ok(())
    }
}

// ---------------------------------------------------------------------------------------------
// views
// ---------------------------------------------------------------------------------------------

fn status_of(
    t: &ScheduledTask,
    applied: bool,
    pending: Option<rynas_api_types::PendingOp>,
    rt: &Runtime,
    latest: &HashMap<String, TaskRun>,
) -> TaskStatus {
    let unit = service_name(&t.id);
    let timer = timer_name(&t.id);
    TaskStatus {
        pending,
        applied,
        running: rt.running.contains(&unit),
        next_run_ms: if applied && t.enabled {
            rt.timers
                .iter()
                .find(|x| x.unit == timer)
                .and_then(|x| x.next_ms)
        } else {
            None
        },
        last_run: latest.get(&t.id).cloned(),
        unit,
        // filled in by task_views
        paused: None,
        retry: None,
        system: false,
        queued: None,
        yielded: None,
    }
}

fn system_upgrade_view(p: &Protection, owner: &str, rt: &Runtime, latest: &HashMap<String, TaskRun>) -> Option<TaskView> {
    use rynas_api_types::updates::AutoUpdates;
    let (eff, cur, applied): (AutoUpdates, AutoUpdates, Option<AutoUpdates>) =
        docs(&p.ops.config, owner, rynas_updates::domain::AUTO_KEY).ok()?;
    let task = rynas_api_types::scheduler::system::system_upgrade(&eff);
    let timer = rynas_updates::domain::UPGRADE_TIMER;
    let pending = (eff != cur).then_some(rynas_api_types::PendingOp::Change);
    Some(TaskView {
        status: TaskStatus {
            pending,
            applied: applied.is_some(),
            unit: "apt-daily-upgrade.service".into(),
            running: rt.running.iter().any(|u| u == "apt-daily-upgrade.service"),
            next_run_ms: if task.enabled && applied.is_some() {
                rt.timers.iter().find(|x| x.unit == timer).and_then(|x| x.next_ms)
            } else {
                None
            },
            last_run: latest.get(&task.id).cloned(),
            system: true,
            ..Default::default()
        },
        task,
    })
}

/// The md RAID checks of mdadm's own timers, gated by rynas (S4): listed while the system has
/// their timers (mdadm installed), read-only.
fn md_check_views(rt: &Runtime, latest: &HashMap<String, TaskRun>) -> Vec<TaskView> {
    use rynas_api_types::scheduler::system::{gated_unit, md_check};
    [false, true]
        .into_iter()
        .filter_map(|resume| {
            // (the schedule shown is Debian's; the timer itself says when it runs next)
            let task = md_check(resume);
            let (svc, timer) = gated_unit(&task.id)?;
            let t = rt.timers.iter().find(|x| x.unit == timer)?;
            Some(TaskView {
                status: TaskStatus {
                    applied: true,
                    unit: svc.into(),
                    running: rt.running.iter().any(|u| u == svc),
                    next_run_ms: t.next_ms,
                    last_run: latest.get(&task.id).cloned(),
                    system: true,
                    ..Default::default()
                },
                task,
            })
        })
        .collect()
}

/// A task as the API shows it: in the current model (owner, run policy) even when the
/// stored document predates it.
fn migrated(t: &ScheduledTask) -> ScheduledTask {
    let mut t = t.clone();
    t.migrate();
    t
}

pub(crate) fn task_views(p: &Protection, owner: &str, rt: &Runtime) -> Res<Vec<TaskView>> {
    let c = &p.ops.config;
    let (eff, cur, applied): (SchedulerConfig, SchedulerConfig, Option<SchedulerConfig>) =
        docs(c, owner, SCHEDULER_KEY)?;
    let latest = p.history.latest().map_err(Error::internal)?;
    let is_applied = |id: &str| {
        applied
            .as_ref()
            .is_some_and(|a| a.tasks.iter().any(|t| t.id == id))
    };
    let mut out: Vec<TaskView> = eff
        .tasks
        .iter()
        .map(|t| {
            let base = cur.tasks.iter().find(|x| x.id == t.id);
            TaskView {
                status: status_of(t, is_applied(&t.id), pending_op(Some(t), base), rt, &latest),
                task: migrated(t),
            }
        })
        .collect();
    for t in cur
        .tasks
        .iter()
        .filter(|t| !eff.tasks.iter().any(|x| x.id == t.id))
    {
        out.push(TaskView {
            status: status_of(t, is_applied(&t.id), pending_op(None, Some(t)), rt, &latest),
            task: migrated(t),
        });
    }
    out.extend(system_upgrade_view(p, owner, rt, &latest));
    out.extend(md_check_views(rt, &latest));
    let pause = p.gate.pause();
    let retries = p.history.retries().unwrap_or_default();
    let queued = p.gate.queued();
    let yields = p.gate.yields();
    for v in &mut out {
        v.status.paused = pause.tasks.get(&v.task.id).cloned();
        v.status.retry = retries
            .iter()
            .find(|(id, _)| *id == v.task.id)
            .map(|(_, a)| a.retry);
        v.status.queued = queued.iter().find(|(id, _)| *id == v.task.id).map(|(_, q)| q.clone());
        v.status.yielded = yields.get(&v.task.id).map(|e| YieldInfo { since_ms: e.since_ms, to: e.to.clone(), stopped: e.stopped });
    }
    Ok(out)
}

async fn view_of(p: &Arc<Protection>, owner: String, id: String) -> Res<TaskView> {
    let rt = p.runtime().await;
    blocking(p, move |p| {
        task_views(p, &owner, &rt)?
            .into_iter()
            .find(|v| v.task.id == id)
            .ok_or_else(|| not_found(format!("task {id}")))
    })
    .await
}

async fn list(State(st): State<ProtState>, h: HeaderMap) -> Res<Json<Vec<TaskView>>> {
    let (p, owner) = (prot(&st)?, user(&h)?);
    let rt = p.runtime().await;
    Ok(Json(
        blocking(&p, move |p| task_views(p, &owner, &rt)).await?,
    ))
}

async fn get_one(
    State(st): State<ProtState>,
    h: HeaderMap,
    Path(id): Path<String>,
) -> Res<Json<TaskView>> {
    let (p, owner) = (prot(&st)?, user(&h)?);
    check_id(&id)?;
    Ok(Json(view_of(&p, owner, id).await?))
}

// ---------------------------------------------------------------------------------------------
// writes (staged)
// ---------------------------------------------------------------------------------------------

/// Changes the user's effective `scheduler` document and stages it.
pub(crate) fn stage_tasks(
    p: &Protection,
    owner: &str,
    f: impl FnOnce(&mut SchedulerConfig) -> Res<()>,
) -> Res<()> {
    let c = &p.ops.config;
    let (mut doc, _, _): (SchedulerConfig, SchedulerConfig, _) = docs(c, owner, SCHEDULER_KEY)?;
    f(&mut doc)?;
    stage(c, owner, SCHEDULER_KEY, &doc)
}

/// Normalizes a task and checks it against the system (calendar with systemd-analyze,
/// users, root-owned programs) and the user's snapshot jobs.
pub(crate) fn checked_task(p: &Protection, owner: &str, t: ScheduledTask) -> Res<ScheduledTask> {
    check_task(p, owner, t, None)
}

/// [`checked_task`], with `new_job` counted as an existing snapshot job (a job and its task
/// are staged together).
pub(crate) fn check_task(
    p: &Protection,
    owner: &str,
    t: ScheduledTask,
    new_job: Option<&str>,
) -> Res<ScheduledTask> {
    let t = normalize_task(t).map_err(invalid)?;
    if let TaskAction::Snapshot { job } = &t.action
        && new_job != Some(job.as_str())
    {
        let (snaps, _, _): (SnapshotsConfig, SnapshotsConfig, _) =
            docs(&p.ops.config, owner, SNAPSHOTS_KEY)?;
        if !snaps.jobs.iter().any(|j| &j.name == job) {
            return Err(invalid(format!("there is no snapshot job {job}")));
        }
    }
    let probe = p.probe.clone();
    p.scheduler
        .check_value(std::slice::from_ref(&t), &|expr| {
            probe.analyze_calendar(expr, 1).map(|_| ())
        })
        .map_err(invalid)?;
    Ok(t)
}

async fn create(
    State(st): State<ProtState>,
    h: HeaderMap,
    body: Result<Json<ScheduledTask>, JsonRejection>,
) -> Res<Response> {
    let (p, owner) = (prot(&st)?, user(&h)?);
    let mut t = json_body(body)?;
    // a new task skips a start whose time came during its previous run; tasks written
    // before S2 keep systemd's behaviour (queue) by having no overlap stored
    t.policy.overlap.get_or_insert(Overlap::Skip);
    let id = t.id.trim().to_string();
    let o = owner.clone();
    blocking(&p, move |p| {
        let t = checked_task(p, &o, t)?;
        guard_root_task(p, &o, &t)?;
        if matches!(t.action, TaskAction::Snapshot { .. }) {
            return Err(invalid(
                "snapshot tasks are created with their job (/snapshots/jobs)",
            ));
        }
        if matches!(t.action, TaskAction::Replicate { .. }) {
            return Err(invalid(
                "replication tasks are created with their target (/snapshots/replication)",
            ));
        }
        if matches!(t.action, TaskAction::PowerShutdown { .. }) {
            return Err(invalid(
                "scheduled shutdowns are created with the power schedule (/power/schedule)",
            ));
        }
        if matches!(t.action, TaskAction::Backup { .. }) {
            return Err(invalid(
                "backup tasks are created with their job (/backup/restic/jobs)",
            ));
        }
        if matches!(t.action, TaskAction::Dedup { .. }) {
            return Err(invalid(
                "deduplication tasks are created with their settings (/storage/dedup)",
            ));
        }
        if !t.owner.is_user() {
            return Err(invalid(
                "this task is created by the feature that owns it, with its settings",
            ));
        }
        if rynas_api_types::scheduler::system::RESERVED.contains(&t.id.as_str()) {
            return Err(conflict(
                error_codes::ALREADY_EXISTS,
                format!("{} is the id of a job of rynas: choose another one", t.id),
            ));
        }
        stage_tasks(p, &o, |doc| {
            if doc.tasks.iter().any(|x| x.id == t.id) {
                return Err(conflict(
                    error_codes::ALREADY_EXISTS,
                    format!("task {} already exists", t.id),
                ));
            }
            doc.tasks.push(t);
            Ok(())
        })
    })
    .await?;
    let loc = id.clone();
    let v = view_of(&p, owner, id).await?;
    Ok(created("/api/v1/scheduler/tasks", &loc, v))
}

async fn put(
    State(st): State<ProtState>,
    h: HeaderMap,
    Path(id): Path<String>,
    body: Result<Json<ScheduledTask>, JsonRejection>,
) -> Res<Json<TaskView>> {
    let (p, owner) = (prot(&st)?, user(&h)?);
    check_id(&id)?;
    let mut t = json_body(body)?;
    if t.id.is_empty() {
        t.id = id.clone();
    }
    if t.id != id {
        return Err(invalid("the task id cannot change"));
    }
    let o = owner.clone();
    blocking(&p, move |p| {
        let t = checked_task(p, &o, t)?;
        guard_root_task(p, &o, &t)?;
        stage_tasks(p, &o, |doc| {
            let cur = doc
                .tasks
                .iter_mut()
                .find(|x| x.id == t.id)
                .ok_or_else(|| not_found(format!("task {}", t.id)))?;
            guard_root_task(p, &o, cur)?;
            if matches!(cur.action, TaskAction::Dedup { .. }) {
                return Err(invalid(
                    "a deduplication task follows its window: change it in Storage (/storage/dedup)",
                ));
            }
            if cur.action.is_internal() && cur.action != t.action {
                return Err(invalid(
                    "the action of an internal task cannot change (only its schedule and options)",
                ));
            }
            if !cur.action.is_internal() && t.action.is_internal() {
                return Err(invalid("a user task cannot become an internal one"));
            }
            // what the owner decides (schedule, catch-up) changes only with the owner
            check_locked(cur, &t).map_err(invalid)?;
            *cur = t;
            Ok(())
        })
    })
    .await?;
    Ok(Json(view_of(&p, owner, id).await?))
}

async fn delete(
    State(st): State<ProtState>,
    h: HeaderMap,
    Path(id): Path<String>,
) -> Res<Json<StagedChanges>> {
    let (p, owner) = (prot(&st)?, user(&h)?);
    check_id(&id)?;
    blocking(&p, move |p| {
        stage_tasks(p, &owner, |doc| {
            let t = doc
                .tasks
                .iter()
                .find(|x| x.id == id)
                .ok_or_else(|| not_found(format!("task {id}")))?;
            guard_root_task(p, &owner, t)?;
            if let TaskAction::Snapshot { job } = &t.action {
                return Err(conflict(
                    error_codes::CONFLICT,
                    format!("task {id} runs snapshot job {job}: delete the job instead"),
                ));
            }
            if let TaskAction::Replicate { job, target } = &t.action {
                return Err(conflict(
                    error_codes::CONFLICT,
                    format!("task {id} runs replica {target} of {job}: delete the target instead"),
                ));
            }
            if let TaskAction::Backup { job } = &t.action {
                return Err(conflict(
                    error_codes::CONFLICT,
                    format!("task {id} runs backup job {job}: delete the job instead"),
                ));
            }
            if let TaskAction::Dedup { volume } = &t.action {
                return Err(conflict(
                    error_codes::CONFLICT,
                    format!("task {id} runs the deduplication of {volume}: turn it off in Storage instead"),
                ));
            }
            if let TaskAction::PowerShutdown { rule } = &t.action {
                return Err(conflict(
                    error_codes::CONFLICT,
                    format!(
                        "task {id} runs power schedule rule {rule}: change the schedule instead"
                    ),
                ));
            }
            if !rynas_api_types::scheduler::TaskOwner::of_action(&t.action).is_user() {
                return Err(conflict(
                    error_codes::CONFLICT,
                    format!("task {id} is a job of rynas: turn it off instead, or change it on its page"),
                ));
            }
            doc.tasks.retain(|x| x.id != id);
            Ok(())
        })
    })
    .await?;
    Ok(Json(StagedChanges { staged: 1 }))
}

async fn set_enabled(st: ProtState, h: HeaderMap, id: String, on: bool) -> Res<Json<TaskView>> {
    let (p, owner) = (prot(&st)?, user(&h)?);
    check_id(&id)?;
    let (o, i) = (owner.clone(), id.clone());
    blocking(&p, move |p| {
        stage_tasks(p, &o, |doc| {
            let t = doc
                .tasks
                .iter_mut()
                .find(|x| x.id == i)
                .ok_or_else(|| not_found(format!("task {i}")))?;
            guard_root_task(p, &o, t)?;
            if matches!(t.action, TaskAction::Dedup { .. }) {
                return Err(invalid(
                    "a deduplication task is turned on and off with its settings in Storage",
                ));
            }
            if matches!(t.action, TaskAction::DockerAutoUpdate | TaskAction::AppsCatalog | TaskAction::KernelUpdate) {
                return Err(invalid(
                    "this task is on while its feature uses it: change it in Docker, Apps or Updates",
                ));
            }
            t.enabled = on;
            Ok(())
        })
    })
    .await?;
    Ok(Json(view_of(&p, owner, id).await?))
}

async fn enable(
    State(st): State<ProtState>,
    h: HeaderMap,
    Path(id): Path<String>,
) -> Res<Json<TaskView>> {
    set_enabled(st, h, id, true).await
}

async fn disable(
    State(st): State<ProtState>,
    h: HeaderMap,
    Path(id): Path<String>,
) -> Res<Json<TaskView>> {
    set_enabled(st, h, id, false).await
}

pub(crate) fn applied_task(p: &Protection, id: &str) -> Res<Option<ScheduledTask>> {
    let value = match p.ops.config.applying(SCHEDULER_KEY) {
        Some(v) => v,
        None => p.ops.config.applied(SCHEDULER_KEY)?,
    };
    let doc: SchedulerConfig = crate::services::from_value(value)?;
    let mut t = doc.tasks.into_iter().find(|t| t.id == id);
    if let Some(t) = &mut t {
        t.migrate();
    }
    if t.is_none() {
        t = gated_system_task(p, id);
    }
    Ok(t)
}

/// The global maintenance window of the applied configuration (S5, its own key), when set
/// (the value an apply in progress writes, like [`applied_task`]).
pub(crate) fn maintenance_window(p: &Protection) -> Option<String> {
    use rynas_api_types::scheduler::MAINTENANCE_KEY;
    let value = match p.ops.config.applying(MAINTENANCE_KEY) {
        Some(v) => v,
        None => p.ops.config.applied(MAINTENANCE_KEY).ok()?,
    };
    rynas_scheduler::maintenance::window_of(value.as_ref())
}

/// A system task whose unit rynas gates (S4: `apt-daily-upgrade`, `mdcheck_*`), as the gate
/// and the history see it. The automatic updates' start window is left out: Debian's timer
/// catches a missed run up at any time after boot, and the gate keeps that.
pub(crate) fn gated_system_task(p: &Protection, id: &str) -> Option<ScheduledTask> {
    use rynas_api_types::scheduler::system;
    match id {
        system::SYSTEM_UPGRADE => {
            let auto: rynas_api_types::updates::AutoUpdates = p
                .ops
                .config
                .applied(rynas_updates::domain::AUTO_KEY)
                .ok()
                .flatten()
                .and_then(|v| serde_json::from_value(v).ok())
                .unwrap_or_default();
            let mut t = system::system_upgrade(&auto);
            t.policy.window_min = None;
            Some(t)
        }
        system::MD_CHECK_START => Some(system::md_check(false)),
        system::MD_CHECK_CONTINUE => Some(system::md_check(true)),
        _ => None,
    }
}

/// The task `id` of the saved revision only (not one an apply in progress is adding: its unit
/// may not exist yet), for what a user starts.
fn committed_task(p: &Protection, id: &str) -> Res<Option<ScheduledTask>> {
    let doc: SchedulerConfig = crate::services::from_value(p.ops.config.applied(SCHEDULER_KEY)?)?;
    Ok(doc.tasks.into_iter().find(|t| t.id == id))
}

/// Run now: starts the applied unit (same environment as a scheduled run); 409
/// `not_applied` for a task that is only staged.
async fn run_now(
    State(st): State<ProtState>,
    h: HeaderMap,
    Path(id): Path<String>,
    body: axum::body::Bytes,
) -> Res<StatusCode> {
    let (p, who) = (prot(&st)?, user(&h)?);
    check_id(&id)?;
    // no body (older clients): the start waits in the queue like a scheduled one
    let ask: RunNowRequest = if body.is_empty() {
        RunNowRequest::default()
    } else {
        serde_json::from_slice(&body).map_err(|e| Error::bad_request(format!("invalid body: {e}")))?
    };
    blocking(&p, move |p| {
        let Some(t) = committed_task(p, &id)? else {
            return Err(conflict(
                error_codes::NOT_APPLIED,
                format!("task {id} is not applied yet: apply the pending changes first"),
            ));
        };
        guard_root_task(p, &who, &t)?;
        // the gate records it as run now, and lets it run while paused; a task that runs
        // already gets no request (the start is a no-op for systemd: the request would be
        // left for a later start)
        let unit = service_name(&id);
        // a start waiting in the queue: run now (confirmed) lets it through at its next
        // question; otherwise it keeps its place
        if p.gate.let_through(&id, ask.skip_queue) {
            return Ok(id);
        }
        if p.probe.current_run(&unit).ok().flatten().is_none() {
            p.gate.request_with(&id, RunTrigger::Manual, 0, ask.skip_queue);
        }
        p.ops
            .config
            .system()
            .start_unit(&unit)
            .map_err(Error::internal)?;
        Ok(id)
    })
    .await
    .map(|id| {
        // --dry-system: a scripted run stands in for the unit (live output, history)
        if let Some(d) = &p.live.demo {
            d.start(p.clone(), &id);
        }
    })?;
    p.invalidate();
    Ok(StatusCode::NO_CONTENT)
}

/// What a run now of the task would wait for (S4): the work holding the volume, disk or
/// package system it needs. The page asks before "Run now", and names what running at once
/// would slow down.
async fn conflicts(State(st): State<ProtState>, Path(id): Path<String>) -> Res<Json<RunConflicts>> {
    let p = prot(&st)?;
    check_id(&id)?;
    Ok(Json(
        blocking(&p, move |p| {
            let Some(t) = committed_task(p, &id)? else {
                return Ok(RunConflicts::default());
            };
            let claims = crate::claims::claims_of(p, &t);
            if claims.is_empty() || claims.iter().all(|c| *c == rynas_scheduler::queue::Claim::Power) {
                return Ok(RunConflicts::default());
            }
            let table = crate::gate::table_now(p);
            Ok(RunConflicts { busy: table.meeting(&id, &claims) })
        })
        .await?,
    ))
}

/// The starts waiting in the queue and the scrubs that gave way (the task panel lists them).
async fn queue(State(st): State<ProtState>, h: HeaderMap) -> Res<Json<Vec<QueueEntry>>> {
    let (p, owner) = (prot(&st)?, user(&h)?);
    // the task panel asks every few seconds and the queue is almost always empty: then no
    // view of every task is built (the same lists `task_views` fills these two fields from)
    if p.gate.queued().is_empty() && p.gate.yields().is_empty() {
        return Ok(Json(Vec::new()));
    }
    let rt = p.runtime().await;
    Ok(Json(
        blocking(&p, move |p| {
            let views = task_views(p, &owner, &rt)?;
            Ok(views
                .into_iter()
                .filter(|v| v.status.queued.is_some() || v.status.yielded.is_some())
                .map(|v| QueueEntry {
                    task: v.task.id.clone(),
                    name: v.task.name.clone(),
                    queued: v.status.queued,
                    yielded: v.status.yielded,
                })
                .collect())
        })
        .await?,
    ))
}

/// Live output of the run going on now (SSE, [`crate::scheduler_live`]): the same read
/// rights as the history. 429 `rate_limited` over the stream caps.
async fn live(
    State(st): State<ProtState>,
    h: HeaderMap,
    Path(id): Path<String>,
) -> Res<Response> {
    let p = prot(&st)?;
    check_id(&id)?;
    // the history needs no user: a caller without one shares a single count
    let who = user(&h).unwrap_or_default();
    let slot = p.live.take(&who).ok_or_else(|| {
        Error::new(
            StatusCode::TOO_MANY_REQUESTS,
            error_codes::RATE_LIMITED,
            "too many live output streams open: close one".into(),
        )
    })?;
    Ok(crate::scheduler_live::stream(p, rynas_scheduler::units::service_of(&id), slot)
        .await
        .into_response())
}

async fn history(
    State(st): State<ProtState>,
    Path(id): Path<String>,
    Query(q): Query<Page>,
) -> Res<Json<Vec<TaskRun>>> {
    let p = prot(&st)?;
    check_id(&id)?;
    let (limit, before) = (q.limit(), q.before);
    Ok(Json(
        blocking(&p, move |p| {
            p.history.list(&id, limit, before).map_err(Error::internal)
        })
        .await?,
    ))
}

async fn history_one(
    State(st): State<ProtState>,
    Path((id, n)): Path<(String, String)>,
) -> Res<Json<TaskRun>> {
    let p = prot(&st)?;
    check_id(&id)?;
    let n: u64 = n
        .parse()
        .map_err(|_| Error::bad_request("the run must be a number"))?;
    Ok(Json(
        blocking(&p, move |p| {
            p.history
                .get(&id, n)
                .map_err(Error::internal)?
                .ok_or_else(|| not_found(format!("run {n} of task {id}")))
        })
        .await?,
    ))
}

// ---------------------------------------------------------------------------------------------
// previews and read-only views of the system
// ---------------------------------------------------------------------------------------------

/// Validation and next runs of a calendar or cron expression; always 200, `valid: false`
/// with the reason when it is not usable.
async fn preview_calendar(
    State(st): State<ProtState>,
    body: Result<Json<CalendarPreviewRequest>, JsonRejection>,
) -> Res<Json<CalendarPreview>> {
    let p = prot(&st)?;
    let req = json_body(body)?;
    let count = req.count.unwrap_or(5).clamp(1, 20);
    let bad = |e: String| CalendarPreview {
        valid: false,
        error: Some(e),
        ..Default::default()
    };
    let expr = match req.syntax {
        CalendarSyntax::Calendar => req.expression.trim().to_string(),
        CalendarSyntax::Cron => match cron_to_calendar(&req.expression) {
            Ok(Converted::Calendar(c)) => c,
            Ok(Converted::Boot) => {
                return Ok(Json(
                    bad("@reboot is a boot trigger, not a calendar".into()),
                ));
            }
            Err(e) => return Ok(Json(bad(e))),
        },
    };
    if let Err(e) = plausible_calendar(&expr) {
        return Ok(Json(bad(e)));
    }
    let probe = p.probe.clone();
    let e2 = expr.clone();
    let r = tokio::task::spawn_blocking(move || probe.analyze_calendar(&e2, count))
        .await
        .map_err(Error::internal)?;
    Ok(Json(match r {
        Ok(a) => CalendarPreview {
            valid: true,
            on_calendar: expr,
            normalized: a.normalized,
            next_ms: a.next_ms,
            error: None,
        },
        Err(e) => CalendarPreview {
            on_calendar: expr,
            ..bad(e)
        },
    }))
}

/// A schedule as the NAS will run it, in its time zone ([`rynas_scheduler::preview`]: next
/// runs with systemd's DST rules, clock changes that touch it, "no next run"); always 200,
/// `valid: false` with the reason when it is not usable.
async fn preview(
    State(st): State<ProtState>,
    body: Result<Json<SchedulePreviewRequest>, JsonRejection>,
) -> Res<Json<SchedulePreview>> {
    prot(&st)?;
    let req = json_body(body)?;
    let p = tokio::task::spawn_blocking(move || {
        rynas_scheduler::preview::preview(&req, &rynas_power::system_tz(), jiff::Timestamp::now())
    })
    .await
    .map_err(Error::internal)?;
    Ok(Json(p))
}

async fn system_timers(State(st): State<ProtState>) -> Res<Json<Vec<SystemTimer>>> {
    let p = prot(&st)?;
    let rt = p.runtime().await;
    let theirs: Vec<_> = rt
        .timers
        .iter()
        .filter(|t| !t.unit.starts_with(UNIT_PREFIX))
        .cloned()
        .collect();
    Ok(Json(
        blocking(&p, move |p| {
            let units: Vec<String> = theirs.iter().map(|t| t.unit.clone()).collect();
            let cals = p.probe.timer_calendars(&units).unwrap_or_default();
            Ok(theirs
                .into_iter()
                .map(|t| SystemTimer {
                    on_calendar: cals.get(&t.unit).cloned().unwrap_or_default(),
                    unit: t.unit,
                    activates: t.activates,
                    next_ms: t.next_ms,
                    last_ms: t.last_ms,
                })
                .collect())
        })
        .await?,
    ))
}

async fn cron_entries(State(st): State<ProtState>) -> Res<Json<Vec<CronEntry>>> {
    let p = prot(&st)?;
    Ok(Json(
        blocking(&p, |_| Ok(cron::list(std::path::Path::new("/")))).await?,
    ))
}

// ---------------------------------------------------------------------------------------------
// internal: rynasctl
// ---------------------------------------------------------------------------------------------

/// `rynasctl task-finished <id>`: records the run, then (in the background, once journald
/// has the last lines) its output, and notifies.
async fn finished(
    State(st): State<ProtState>,
    Path(id): Path<String>,
    body: Result<Json<TaskFinished>, JsonRejection>,
) -> Res<StatusCode> {
    let p = prot(&st)?;
    check_id(&id)?;
    let f = json_body(body)?;
    if f.invocation_id.is_empty()
        || f.invocation_id.len() > 64
        || !f.invocation_id.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return Err(Error::bad_request("invalid invocation id"));
    }
    let tid = id.clone();
    let recorded = blocking(&p, move |p| {
        crate::gate::import_spool(p);
        // (a gated system task runs in the system's unit, not in one of rynas's)
        let start = p.probe.start_ms(&rynas_scheduler::units::service_of(&tid));
        let r = record_end(p, &tid, &f, start, rynas_tasks::now_ms());
        // a snapshot job or a replication made or removed snapshots: Storage › Space brings
        // their volume up to date (its disks are awake: the job just wrote)
        for dir in snapshot_dirs_of(p, &tid) {
            crate::space::snapshots_changed(Some(std::path::Path::new(&dir)));
        }
        r
    })
    .await?;
    p.invalidate();
    let Some((run_id, notify)) = recorded else {
        return Ok(StatusCode::NO_CONTENT);
    };
    let p2 = p.clone();
    tokio::spawn(async move {
        // journald may still be processing the last lines of the stream
        tokio::time::sleep(Duration::from_millis(500)).await;
        let _ = tokio::task::spawn_blocking(move || collect_output(&p2, &id, run_id, notify)).await;
    });
    Ok(StatusCode::NO_CONTENT)
}

/// The snapshot folders a run of task `id` changes: a snapshot job's, and for a replication
/// also its local destination (applied configuration; empty for any other task).
fn snapshot_dirs_of(p: &Protection, id: &str) -> Vec<String> {
    let read = |key: &str| p.ops.config.applied(key).ok().flatten();
    let Some(task) = read(SCHEDULER_KEY).and_then(|v| serde_json::from_value::<SchedulerConfig>(v).ok()).and_then(|c| c.tasks.into_iter().find(|t| t.id == id)) else {
        return Vec::new();
    };
    let (job, target) = match &task.action {
        TaskAction::Snapshot { job } => (job.clone(), None),
        TaskAction::Replicate { job, target } => (job.clone(), Some(target.clone())),
        _ => return Vec::new(),
    };
    let snaps: SnapshotsConfig = read(SNAPSHOTS_KEY).and_then(|v| serde_json::from_value(v).ok()).unwrap_or_default();
    let Some(j) = snaps.jobs.iter().find(|j| j.name == job) else { return Vec::new() };
    let mut out = vec![j.snapshot_dir.clone()];
    if let Some(t) = target.and_then(|t| j.replicas.iter().find(|r| r.id == t))
        && let rynas_api_types::replication::ReplicaDestination::Local { path } = &t.destination
    {
        out.push(path.clone());
    }
    out
}

/// Records the end of run `f.invocation_id` of task `id` (from `task-finished`, or from the
/// spool when rynasd was away), drops its lease and moves its retry chain on
/// ([`crate::gate::after_run`]). `None` when there is nothing more to do: a start the gate
/// skipped (recorded then: nothing ran), or an end recorded before (a spooled end imported
/// again). Otherwise the run and whether it notifies now (`false`: an armed retry holds its
/// failure back).
pub(crate) fn record_end(
    p: &Protection,
    id: &str,
    f: &TaskFinished,
    start_ms: Option<u64>,
    end_ms: u64,
) -> Res<Option<((u64, NewRun), bool)>> {
    // the run is over whatever happens below: its lease goes now (a heavy lock, a scrub's
    // filesystem lock, its task panel entry), never left behind by an error
    p.gate.release(id, &f.invocation_id, &f.result);
    if f.result == "exec-condition" {
        return Ok(None);
    }
    // stopped while it waited in the queue (S4): its gate ended the start, nothing ran. When
    // the NAS is shutting down (or this end comes from a boot before, spooled), the start
    // stays kept on disk: recorded and started again after the boot (`gate::parked_tick`)
    // (whether the NAS shuts down is asked only for such a start: not at every end)
    let mut keep = false;
    let waited = p.gate.ended_waiting(id, &f.invocation_id, || {
        let earlier_boot = p.gate.parked().get(id).is_some_and(|w| w.invocation_id == f.invocation_id && w.boot_id != p.gate.boot());
        keep = earlier_boot || crate::gate::shutting_down(p);
        keep
    });
    if waited {
        tracing::info!(
            "scheduler: task {id}: stopped while waiting in the queue{}",
            if keep { " by a shutdown: it is started again after the boot when it may still run" } else { "" }
        );
        return Ok(None);
    }
    let (exit_code, signal) = match f.exit_code.as_str() {
        "exited" => (f.exit_status.parse().ok(), None),
        "killed" | "dumped" => (None, Some(f.exit_status.clone()).filter(|s| !s.is_empty())),
        _ => (None, None),
    };
    // a scrub that gave way waits to be resumed; any other run ends its yield (S4)
    let yielded = p.gate.run_ended(id, &f.invocation_id);
    let note = p.history.gate_note(&f.invocation_id).ok().flatten();
    // no note: a skipped row of this start (a late answer) still knows how it came about
    let prior = match note {
        Some(_) => None,
        None => p.history.by_invocation(&f.invocation_id).ok().flatten().and_then(|r| r.trigger),
    };
    let run = NewRun {
        start_ms: start_ms.or(note.as_ref().map(|n| n.at_ms)),
        end_ms,
        task_id: id.to_string(),
        invocation_id: f.invocation_id.clone(),
        result: if f.result.is_empty() {
            "unknown".into()
        } else {
            f.result.chars().take(32).collect()
        },
        exit_code,
        signal,
        trigger: note.as_ref().and_then(|n| n.trigger).or(prior),
        attempt: note.as_ref().map_or(0, |n| n.attempt),
        ungated: note.as_ref().is_some_and(|n| n.ungated),
        queued_ms: note.as_ref().map_or(0, |n| n.queued_ms),
        yielded,
        detail: yielded.then(|| "gave way to more urgent work on its volume; it resumes by itself".to_string()),
        ..NewRun::default()
    };
    // a skipped row of this start (a gate answer that came too late) gives way to the run
    let (run_id, written) = p.history.record_once(&run).map_err(Error::internal)?;
    if !written {
        return Ok(None);
    }
    let task = applied_task(p, id)?;
    // a long SMART test goes on in the drive after `smartctl -t long` returned: its disk
    // stays claimed until the drive is done (S4)
    if let Some(t) = &task
        && let TaskAction::SmartTest { disk, test: rynas_api_types::scheduler::SmartTestKind::Long } = &t.action
        && run.ok()
    {
        crate::gate::hold_disk_test(p, t, disk);
    }
    let notify = match task {
        Some(task) => crate::gate::after_run(p, &task, &run),
        None => true,
    };
    Ok(Some(((run_id, run), notify)))
}

/// Stores the output of a recorded run and notifies following the task's policy: now
/// (`notify`), or held in the task's armed retry until its chain ends
/// ([`crate::gate::hold`]).
pub(crate) fn collect_output(p: &Protection, task_id: &str, (run_id, run): (u64, NewRun), notify: bool) {
    p.probe.sync_journal();
    let out = match p.probe.journal(&run.invocation_id, OUTPUT_MAX) {
        Ok(o) => o,
        Err(e) => {
            tracing::warn!("output of task {task_id}: {e}");
            Default::default()
        }
    };
    if let Err(e) = p.history.set_output(run_id, &out.text, out.truncated) {
        tracing::warn!("output of task {task_id}: {e}");
    }
    let Ok(Some(task)) = applied_task(p, task_id) else {
        return;
    };
    // a scrub that gave way is neither a failure nor the end of its work: nothing to tell
    if run.yielded {
        return;
    }
    // skipped starts are not failures
    let failed_before = p.history.failed_before(task_id, run_id).unwrap_or(false);
    let Some(ev) = run_event(&task, &run, &out.text, failed_before) else {
        return;
    };
    if notify {
        p.notifier.emit(ev);
    } else {
        // a failure that will be tried again: sent once if its retries end without success
        crate::gate::hold(p, task_id, ev);
    }
}

/// User of the rynasd tasks that scheduler units start (`rynasctl job run`): their outcome
/// is notified once, by the unit's run ([`run_event`], with the task's policy), so the
/// generic task watch skips them.
pub const SCHEDULER_USER: &str = "scheduler";

/// Longest output attached to a notification (the engine keeps 4000 characters of a body):
/// the end of the output, where the error usually is.
const NOTIFY_OUTPUT_MAX: usize = 3500;

/// What the runs of a task are notified as.
struct NotifiedAs {
    cat: NotifyCategory,
    source: &'static str,
    /// Of the condition a failure opens.
    key: String,
    /// In the English titles.
    what: String,
    /// Event codes: `<family>_failed`, `_ok`, `_finished`, `_deleted`; field `name`.
    family: &'static str,
    name: String,
}

fn notified_as(task: &ScheduledTask) -> NotifiedAs {
    match &task.action {
        TaskAction::Snapshot { job } => NotifiedAs {
            cat: NotifyCategory::Backup,
            source: "snapshots",
            key: format!("snapshot:job:{job}"),
            what: format!("Snapshot job {job}"),
            family: "snapshot.job",
            name: job.clone(),
        },
        TaskAction::Backup { job } => NotifiedAs {
            cat: NotifyCategory::Backup,
            source: "backup",
            key: format!("backup:job:{job}"),
            what: format!("Backup job {job}"),
            family: "backup.job",
            name: job.clone(),
        },
        _ => NotifiedAs {
            cat: NotifyCategory::Task,
            source: "scheduler",
            key: format!("scheduler:task:{}", task.id),
            what: format!("Task {}", task.name),
            family: "sched.task",
            name: task.name.clone(),
        },
    }
}

/// The quiet end of what a deleted task's last failure left open: no success will ever close
/// it, and its reminders would go on (the engine ignores it when nothing is open). `None` when
/// one of the tasks still `applied` notifies under the same key (a job's new task).
pub(crate) fn deleted_event(task: &ScheduledTask, applied: &[ScheduledTask]) -> Option<NewEvent> {
    let n = notified_as(task);
    if still_notified(&n.key, applied) {
        return None;
    }
    let ev = resolved(n.cat, n.source, &n.key, format!("{} deleted", n.what));
    let ev = code(ev, &format!("{}_deleted", n.family));
    Some(rynas_notify::event::quietly(field(ev, "name", n.name)))
}

/// The quiet end of what the last failure of `task`, now set to never notify, left open: its
/// next success says nothing, so nothing else would close it ([`deleted_event`]).
pub(crate) fn silenced_event(task: &ScheduledTask, applied: &[ScheduledTask]) -> Option<NewEvent> {
    let n = notified_as(task);
    if still_notified(&n.key, applied) {
        return None;
    }
    let ev = resolved(n.cat, n.source, &n.key, format!("{}: notifications turned off", n.what));
    let ev = code(ev, "sched.notify_off");
    Some(rynas_notify::event::quietly(field(ev, "name", n.name)))
}

/// One of the tasks `applied` notifies under `key`: its next success closes what is open.
fn still_notified(key: &str, applied: &[ScheduledTask]) -> bool {
    applied.iter().any(|t| t.notify != NotifyPolicy::Never && notified_as(t).key == key)
}

/// The notification of a finished run, following the task's policy:
/// - a failure opens the condition (`firing`, error);
/// - a success resolves it (the engine ignores a resolution when nothing was open);
/// - with `always`, a success that resolves nothing is a `oneshot` info event.
///
/// Stable keys: `snapshot:job:<job>` (category backup) for snapshot jobs,
/// `scheduler:task:<id>` (category task) for every other task.
pub fn run_event(
    task: &ScheduledTask,
    run: &NewRun,
    output: &str,
    failed_before: bool,
) -> Option<NewEvent> {
    // a transfer notifies by itself (`replication.*`, also after a snapshot run)
    if task.notify == NotifyPolicy::Never || matches!(task.action, TaskAction::Replicate { .. }) {
        return None;
    }
    let NotifiedAs { cat, source, key, what, family, name } = notified_as(task);
    let how = match (run.exit_code, &run.signal) {
        (Some(c), _) => format!("exit code {c}"),
        (None, Some(s)) => format!("killed by SIG{s}"),
        _ => run.result.clone(),
    };
    let (mut ev, outcome) = if !run.ok() {
        let title = format!("{what} failed ({how})");
        (
            firing(cat, NotifySeverity::Error, source, &key, title),
            "failed",
        )
    } else if failed_before || task.notify == NotifyPolicy::OnFailure {
        (
            resolved(cat, source, &key, format!("{what} succeeded")),
            "ok",
        )
    } else {
        let title = format!("{what} finished");
        let ev = oneshot(
            cat,
            NotifySeverity::Info,
            source,
            format!("{key}:ok"),
            title,
        );
        (ev, "finished")
    };
    if task.notify_output && !output.is_empty() {
        ev.body = tail(output, NOTIFY_OUTPUT_MAX);
        ev.body_format = BodyFormat::Log;
    } else {
        ev.body = format!(
            "Result: {} ({how}). See the task history for the output.",
            run.result
        );
    }
    let ev = code(ev, &format!("{family}_{outcome}"));
    let ev = field(field(ev, "task", &task.id), "result", &run.result);
    let ev = field(ev, "name", name);
    let ev = match &run.signal {
        Some(s) => field(ev, "signal", s),
        None => ev,
    };
    Some(match run.exit_code {
        Some(c) => field(ev, "exit_code", c),
        None => ev,
    })
}

/// The last `max` characters of `s`, marked when cut.
fn tail(s: &str, max: usize) -> String {
    let n = s.chars().count();
    if n <= max {
        return s.to_string();
    }
    let cut: String = s.chars().skip(n - max).collect();
    format!("[…]\n{cut}")
}

/// `rynasctl job run <id>`: an applied internal task. The actions that are one command
/// (scrub, SMART self-test, a snapshot job without targets that follow it) are answered 200
/// with the command ([`crate::jobs::JobPlan`]): the unit runs it itself, so a restart of
/// rynasd no longer ends it; the others start their rynasd task (as user
/// [`SCHEDULER_USER`]), answered 202 with its UPID.
async fn execute(
    State(st): State<ProtState>,
    Path(id): Path<String>,
    body: axum::body::Bytes,
) -> Res<Response> {
    // an empty body (a unit written by an older release): no plan
    let req: ExecuteRequest = serde_json::from_slice(&body).unwrap_or_default();
    let p = prot(&st)?;
    check_id(&id)?;
    let i = id.clone();
    let task = blocking(&p, move |p| applied_task(p, &i))
        .await?
        .ok_or_else(|| not_found(format!("applied task {id}")))?;
    if !task.action.is_internal() {
        return Err(invalid(format!("task {id} is not an internal task")));
    }
    if req.plan && let Some(plan) = crate::jobs::plan(&p, &task).await? {
        // in the task panel as before, cancellable (stops the unit)
        crate::jobs::track(&p, &task);
        return Ok((StatusCode::OK, Json(plan)).into_response());
    }
    let upid = crate::jobs::spawn(&p, &task, SCHEDULER_USER).await?;
    p.gate.attach_upid(&id, &upid);
    Ok((StatusCode::ACCEPTED, Json(TaskStarted { task_id: upid })).into_response())
}

/// Body of the internal `POST /v1/scheduler/tasks/{id}/execute`.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ExecuteRequest {
    /// The unit can run a planned command itself (rynasctl of this release).
    #[serde(default)]
    pub plan: bool,
}

/// `rynasctl gate <id>`: the scheduling gate's answer for a start ([`crate::gate::answer`]).
async fn gate(
    State(st): State<ProtState>,
    Path(id): Path<String>,
    body: Result<Json<GateRequest>, JsonRejection>,
) -> Res<Json<GateAnswer>> {
    let p = prot(&st)?;
    check_id(&id)?;
    let req = json_body(body)?;
    if req.invocation_id.is_empty()
        || req.invocation_id.len() > 64
        || !req.invocation_id.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return Err(Error::bad_request("invalid invocation id"));
    }
    Ok(Json(
        blocking(&p, move |p| crate::gate::answer(p, &id, &req)).await?,
    ))
}

/// A pause request checked: end in the future, reason of at most 200 characters.
fn pause_info(who: &str, r: PauseRequest) -> Res<PauseInfo> {
    let now = rynas_tasks::now_ms();
    if r.until_ms.is_some_and(|u| u <= now) {
        return Err(invalid("the end of the pause is in the past"));
    }
    let reason = r.reason.trim().to_string();
    if reason.chars().count() > 200 || reason.chars().any(char::is_control) {
        return Err(invalid("the reason is one line of at most 200 characters"));
    }
    Ok(PauseInfo {
        since_ms: now,
        until_ms: r.until_ms,
        reason,
        by: who.to_string(),
    })
}

/// `GET /v1/scheduler/pause`.
async fn pause_state(State(st): State<ProtState>) -> Res<Json<SchedulerPause>> {
    Ok(Json(prot(&st)?.gate.pause()))
}

/// `POST /v1/scheduler/pause`: every scheduled start is skipped (recorded as `paused_all`)
/// until `/resume` or `until_ms`. Run now still runs.
async fn pause_all(
    State(st): State<ProtState>,
    h: HeaderMap,
    body: Result<Json<PauseRequest>, JsonRejection>,
) -> Res<Json<SchedulerPause>> {
    let (p, who) = (prot(&st)?, user(&h)?);
    let info = pause_info(&who, json_body(body)?)?;
    tracing::info!("scheduler: every task paused by {who}");
    let out = p.gate.set_pause_all(Some(info))?;
    p.invalidate();
    wake_agents(&p);
    Ok(Json(out))
}

/// `POST /v1/scheduler/resume`.
async fn resume_all(State(st): State<ProtState>, h: HeaderMap) -> Res<Json<SchedulerPause>> {
    let (p, who) = (prot(&st)?, user(&h)?);
    tracing::info!("scheduler: tasks resumed by {who}");
    let out = p.gate.set_pause_all(None)?;
    p.invalidate();
    wake_agents(&p);
    Ok(Json(out))
}

/// The PC agents' long polls answer at once: their plans follow Pause all (S6).
fn wake_agents(p: &Protection) {
    if let Some(a) = p.ops.pc_agent.get().and_then(std::sync::Weak::upgrade) {
        a.changed.notify_waiters();
    }
}

/// `POST /v1/scheduler/tasks/{id}/pause`: the task's scheduled starts are skipped (recorded
/// as `paused`). The task must exist (staged or applied).
async fn pause_task(
    State(st): State<ProtState>,
    h: HeaderMap,
    Path(id): Path<String>,
    body: Result<Json<PauseRequest>, JsonRejection>,
) -> Res<Json<SchedulerPause>> {
    let (p, who) = (prot(&st)?, user(&h)?);
    check_id(&id)?;
    let info = pause_info(&who, json_body(body)?)?;
    let (i, w) = (id.clone(), who.clone());
    let exists = blocking(&p, move |p| {
        let rt = Runtime::default();
        // the system's own gated timers too (listed only while their timer exists)
        Ok(rynas_api_types::scheduler::system::gated_unit(&i).is_some()
            || task_views(p, &w, &rt)?.iter().any(|v| v.task.id == i))
    })
    .await?;
    if !exists {
        return Err(not_found(format!("task {id}")));
    }
    let out = p.gate.set_pause_task(&id, Some(info))?;
    p.invalidate();
    Ok(Json(out))
}

/// `POST /v1/scheduler/tasks/{id}/resume`.
async fn resume_task(
    State(st): State<ProtState>,
    Path(id): Path<String>,
) -> Res<Json<SchedulerPause>> {
    let p = prot(&st)?;
    check_id(&id)?;
    let out = p.gate.set_pause_task(&id, None)?;
    p.invalidate();
    Ok(Json(out))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rynas_notify::EventState;

    fn task(action: serde_json::Value, notify: &str, output: bool) -> ScheduledTask {
        serde_json::from_value(serde_json::json!({
            "id": "t1", "name": "Nightly", "action": action, "trigger": {"kind": "manual"},
            "notify": notify, "notify_output": output,
        }))
        .unwrap()
    }

    fn run(result: &str, code: Option<i32>) -> NewRun {
        NewRun {
            task_id: "t1".into(),
            result: result.into(),
            exit_code: code,
            ..Default::default()
        }
    }

    #[test]
    fn run_events_follow_the_policy() {
        let cmd = serde_json::json!({"kind": "command", "command": "false", "user": "alice"});
        let t = task(cmd.clone(), "on_failure", false);
        let e = run_event(&t, &run("exit-code", Some(1)), "boom", false).unwrap();
        assert_eq!(
            (e.state, e.severity, e.key.as_deref()),
            (
                EventState::Firing,
                NotifySeverity::Error,
                Some("scheduler:task:t1")
            )
        );
        assert!(e.title.contains("exit code 1"), "{}", e.title);
        assert!(!e.body.contains("boom"), "no output without notify_output");
        // a success resolves (the engine ignores it when nothing is open)
        let e = run_event(&t, &run("success", Some(0)), "", false).unwrap();
        assert_eq!(e.state, EventState::Resolved);
        let never = task(cmd.clone(), "never", true);
        assert!(run_event(&never, &run("exit-code", Some(1)), "x", false).is_none());
        // always: a plain success is a oneshot info, a recovery a resolution
        let t = task(cmd, "always", true);
        let e = run_event(&t, &run("success", Some(0)), "ok", false).unwrap();
        assert_eq!(
            (e.state, e.severity, e.key.as_deref(), e.body.as_str()),
            (
                EventState::Oneshot,
                NotifySeverity::Info,
                Some("scheduler:task:t1:ok"),
                "ok"
            )
        );
        let e = run_event(&t, &run("success", Some(0)), "ok", true).unwrap();
        assert_eq!(e.state, EventState::Resolved);
    }

    /// A task set to never notify, or deleted, closes what it left open, unless another task
    /// notifies under the same key.
    #[test]
    fn a_silenced_task_closes_its_failure() {
        let job = |id: &str, notify: &str| ScheduledTask {
            id: id.into(),
            ..task(serde_json::json!({"kind": "snapshot", "job": "docs"}), notify, false)
        };
        let off = job("a", "never");
        let ev = silenced_event(&off, std::slice::from_ref(&off)).unwrap();
        assert_eq!((ev.state, ev.quiet, ev.key.as_deref()), (EventState::Resolved, true, Some("snapshot:job:docs")));
        assert!(silenced_event(&off, &[off.clone(), job("b", "on_failure")]).is_none());
        assert!(deleted_event(&job("b", "on_failure"), std::slice::from_ref(&off)).is_some());
    }

    #[test]
    fn snapshot_jobs_have_their_own_key_and_long_output_keeps_its_end() {
        let action = serde_json::json!({"kind": "snapshot", "job": "docs"});
        let t = task(action, "on_failure", true);
        let out = format!("{}\nbtrbk: ERROR: no space", "x".repeat(10_000));
        let e = run_event(&t, &run("exit-code", Some(10)), &out, false).unwrap();
        assert_eq!(e.key.as_deref(), Some("snapshot:job:docs"));
        assert_eq!(e.category, NotifyCategory::Backup);
        assert!(e.body.ends_with("no space") && e.body.starts_with("[…]"));
        assert!(e.body.chars().count() < 4000);
        let e = run_event(&t, &run("signal", None), "", false).unwrap();
        assert!(e.title.contains("signal") && !e.fields.contains_key("exit_code"));
    }
}
