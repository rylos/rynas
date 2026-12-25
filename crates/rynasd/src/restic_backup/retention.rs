//! B1 retention in rynasd (package A — docs/backup/b1-work-packages.md): forget after each
//! run, the retention plan (real versions and the simulator) and protected / labelled
//! versions. The decisions come from [`rynas_api_types::backup::retention::plan`], run by
//! the worker (`WorkerOp::Retain`) for real versions and here for simulated ones.
//! The run's retention and the preview of a job's real versions both go through
//! `WorkerOp::Retain` (dry run for the preview), so the preview is what is removed. The PC
//! repositories keep `WorkerOp::Forget` (`pc_agent`).

use std::sync::Arc;

use axum::Json;
use axum::extract::rejection::JsonRejection;
use axum::extract::{Path, State};
use axum::http::HeaderMap;
use axum::response::Response;
use rynas_api_types::backup::{
    BackupJob, RepoSpec, RetentionPlanRequest, RetentionTimeline, SIMULATION_MAX_DAYS,
    SnapshotTagsRequest, WorkerEvent, WorkerOp, retention, valid_label,
};
use rynas_backup::{repo_spec, status};
use rynas_tasks::TaskCtx;

use super::{
    ResticSvc, RsState, applied_job, audit, check_name, check_snapshot_id, json_body, op, read_op, repo_changed,
    scope_of, spawn_locked, started, svc,
};
use crate::ops::{Error, Res, user};
use crate::protection::{blocking, invalid};

/// The NAS' UTC offset at `ms` (seconds east of UTC), from the system time zone.
pub(super) fn local_offset_s(ms: u64) -> i32 {
    let t = (ms / 1000) as libc::time_t;
    // SAFETY: localtime_r writes only into `tm`, which outlives the call
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    let ok = unsafe { !libc::localtime_r(&t, &mut tm).is_null() };
    if ok { tm.tm_gmtoff as i32 } else { 0 }
}

/// The job's own retention run by the worker.
async fn retain(
    s: &ResticSvc,
    job: &BackupJob,
    spec: &RepoSpec,
    dry_run: bool,
    before_run: bool,
    ctx: &TaskCtx,
) -> Result<RetentionTimeline, String> {
    let scope = scope_of(s, &job.name).await;
    let o = WorkerOp::Retain {
        scope,
        retention: job.retention,
        dry_run,
        min_age_days: 0,
        schedule_interval_s: None,
        before_run,
    };
    match op(s, job, spec, o, ctx).await? {
        WorkerEvent::Retained { timeline } => Ok(timeline),
        _ => Err("unexpected answer of the worker".into()),
    }
}

/// Retention after a run (step 5 of the run sequence): the worker plans with the engine and
/// removes what it does not keep.
pub(super) async fn apply(s: &ResticSvc, job: &BackupJob, spec: &RepoSpec, ctx: &TaskCtx) -> Result<(), String> {
    let t = retain(s, job, spec, false, false, ctx).await?;
    ctx.log(&format!("retention: {} kept, {} removed", t.kept, t.removed));
    let mut st = status::read(&s.prot.state_dir, &job.name);
    st.snapshots = t.kept;
    let _ = status::write(&s.prot.state_dir, &job.name, &st);
    Ok(())
}

/// Instead of [`apply`] while the newest version misses files that could not be read
/// ([`rynas_api_types::backup::BackupStatus::retention_hold`]): nothing is removed, the
/// versions that wait are counted.
pub(super) async fn held(s: &ResticSvc, job: &BackupJob, spec: &RepoSpec, ctx: &TaskCtx) -> Result<(), String> {
    let t = retain(s, job, spec, true, false, ctx).await?;
    ctx.log(&format!(
        "retention on hold, the newest version misses files that could not be read: {} versions kept, {} of them past the rules",
        t.kept + t.removed,
        t.removed
    ));
    let mut st = status::read(&s.prot.state_dir, &job.name);
    st.snapshots = t.kept + t.removed;
    if let Some(h) = &mut st.retention_hold {
        h.waiting = t.removed;
    }
    let _ = status::write(&s.prot.state_dir, &job.name, &st);
    Ok(())
}

/// Before a run the destination has no room for (`space`): removes the versions the
/// retention after that run would remove too, once after each good run
/// ([`rynas_backup::retention::early_due`]).
pub(super) async fn early(s: &ResticSvc, job: &BackupJob, spec: &RepoSpec, ctx: &TaskCtx) -> Result<(), String> {
    let t = retain(s, job, spec, false, true, ctx).await?;
    ctx.log(&format!("retention before the run: {} kept, {} removed", t.kept, t.removed));
    let mut st = status::read(&s.prot.state_dir, &job.name);
    st.snapshots = t.kept;
    st.retention_early_ms = Some(rynas_tasks::now_ms());
    let _ = status::write(&s.prot.state_dir, &job.name, &st);
    Ok(())
}

/// `POST /v1/backup/restic/plan/retention`: what these rules keep (no side effects).
pub(super) async fn plan_retention(
    State(st): State<RsState>,
    body: Result<Json<RetentionPlanRequest>, JsonRejection>,
) -> Res<Json<RetentionTimeline>> {
    let s = svc(&st)?;
    let req = json_body(body)?;
    rynas_backup::retention::validate(&req.retention).map_err(invalid)?;
    let now = rynas_tasks::now_ms();
    if let Some(name) = &req.job {
        check_name(name)?;
        let ev = read_op(
            &s,
            name,
            WorkerOp::Retain {
                scope: scope_of(&s, name).await,
                retention: req.retention,
                dry_run: true,
                min_age_days: 0,
                schedule_interval_s: req.schedule_interval_s,
                before_run: false,
            },
        )
        .await?;
        return match ev {
            WorkerEvent::Retained { timeline } => Ok(Json(timeline)),
            _ => Err(Error::internal("unexpected answer")),
        };
    }
    let sim = req.simulate.ok_or_else(|| invalid("give a job or a simulation"))?;
    if sim.days == 0 || sim.days > SIMULATION_MAX_DAYS || sim.interval_s < 60 {
        return Err(invalid("simulate 1 to 3660 days, at least a minute between versions"));
    }
    let versions = retention::simulate(&sim, now);
    let mut t = retention::plan(&versions, &req.retention, now, &local_offset_s, req.schedule_interval_s);
    t.simulated = true;
    Ok(Json(t))
}

/// `POST /v1/backup/restic/jobs/{name}/snapshots/{id}/tags`: protect / label a version
/// (task `backup.tag`, 202).
pub(super) async fn tag_snapshot(
    State(st): State<RsState>,
    h: HeaderMap,
    Path((name, id)): Path<(String, String)>,
    body: Result<Json<SnapshotTagsRequest>, JsonRejection>,
) -> Res<Response> {
    let (s, owner) = (svc(&st)?, user(&h)?);
    check_name(&name)?;
    check_snapshot_id(&id)?;
    if id == "latest" {
        return Err(invalid("name the version by its id"));
    }
    let req = json_body(body)?;
    if let Some(l) = req.label.as_deref().filter(|l| !l.is_empty())
        && !valid_label(l)
    {
        return Err(invalid("a label of 1 to 64 characters, without commas").field("label"));
    }
    if req.protected.is_none() && req.label.is_none() {
        return Err(invalid("nothing to change"));
    }
    let (job, sec) = {
        let (s2, n) = (s.clone(), name.clone());
        blocking(&s.prot, move |_| applied_job(&s2, &n)).await?
    };
    let s2: Arc<ResticSvc> = s.clone();
    let tid = spawn_locked(&s, "backup.tag", &owner, &job.clone(), move |ctx| async move {
        let spec = repo_spec(&job.destination, &sec, job.bandwidth_kib);
        let scope = scope_of(&s2, &job.name).await;
        let r = op(
            &s2,
            &job,
            &spec,
            WorkerOp::Tag { snapshot: id, protected: req.protected, label: req.label, scope: Some(scope) },
            &ctx,
        )
        .await;
        repo_changed(&job);
        match r? {
            WorkerEvent::Tagged { snapshot } => {
                ctx.log(&format!("version {} saved", &snapshot.id[..snapshot.id.len().min(8)]));
                Ok(())
            }
            _ => Err("unexpected answer".into()),
        }
    })?;
    audit(&owner, &format!("tags of a version of {name} changed"));
    Ok(started(tid))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_offset_is_within_a_day() {
        // the offset is within a day either way
        assert!(local_offset_s(1_800_000_000_000).abs() <= 14 * 3600);
    }
}
