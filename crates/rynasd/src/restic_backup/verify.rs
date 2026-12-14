//! B1 verification in rynasd (docs/backup/b1-work-packages.md, package B): the scheduled
//! and manual checks, the rotating data verification with its persisted slice and time
//! limit, and the restore-only state with its acknowledgement.
//!
//! Every check runs inside a task holding the job's repository lock (`spawn_locked`, or
//! the run's own lock for the scheduled check at the end of a run's maintenance). Errors
//! put the job in restore-only (no backup until acknowledged, restores and checks still
//! run) and raise `backup.restore_only` once.

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use rynas_api_types::backup::{
    BackupJob, BackupStatus, CheckRequest, Maintenance, RepoSpec, VERIFY_SLICES, WorkerEvent, WorkerOp,
};
use rynas_api_types::error_codes;
use rynas_backup::status;
use rynas_backup::verify::{Outcome, next_slices, record, record_check, record_share, share_slices};
use rynas_tasks::TaskCtx;

use super::{ResticSvc, RsState, audit, check_name, op, svc};
use crate::ops::{Error, Res, user};
use crate::protection::{blocking, conflict};

/// A job in restore-only runs no backup (409 `backup_restore_only`).
pub(super) fn refuse_if_restore_only(state_dir: &std::path::Path, job: &str) -> Res<()> {
    match status::read(state_dir, job).restore_only {
        Some(_) => Err(conflict(
            error_codes::BACKUP_RESTORE_ONLY,
            format!("backup job {job}: its last check found errors; acknowledge them first"),
        )),
        None => Ok(()),
    }
}

/// The check of the run sequence, when due (step 7): the rotating verification when the
/// job has a window or a time limit, else the random share of before B1.
pub(super) async fn scheduled(s: &ResticSvc, job: &BackupJob, spec: &RepoSpec, ctx: &TaskCtx) -> Result<(), String> {
    let st = status::read(&s.prot.state_dir, &job.name);
    if !status::due(st.last_check_ms, job.maintenance.check_every_days, rynas_tasks::now_ms()) {
        return Ok(());
    }
    match next_slices(&job.maintenance, &st) {
        Some((from, max)) => {
            verify_into_status(s, job, spec, from, max, job.maintenance.check_time_limit_s, true, ctx).await
        }
        None => check_into_status(s, job, spec, job.maintenance.check_read_percent, ctx).await,
    }
}

/// `POST …/jobs/{name}/check`: `rotate` continues the rotating verification (the job's
/// slices, or every slice when the job has no window), `time_limit_s` (absent: the job's
/// own, 0: none) stops it; without `rotate`, `read_percent` % of the data at random, read by slices and
/// stopped at the same time limit when there is one ([`manual_read`]).
pub(super) async fn manual(
    s: &ResticSvc,
    job: &BackupJob,
    spec: &RepoSpec,
    req: CheckRequest,
    ctx: &TaskCtx,
) -> Result<(), String> {
    let st = status::read(&s.prot.state_dir, &job.name);
    let mut b = [0u8; 4];
    let _ = getrandom::fill(&mut b);
    match manual_read(&job.maintenance, &st, &req, u32::from_le_bytes(b)) {
        ManualRead::Check(pct) => check_into_status(s, job, spec, pct, ctx).await,
        ManualRead::Slices { from, max, limit_s, rotate } => {
            verify_into_status(s, job, spec, from, max, limit_s, rotate, ctx).await
        }
    }
}

/// What a manual check reads.
#[derive(Debug, PartialEq, Eq)]
enum ManualRead {
    /// rustic's check of the structure and `read_percent` % of the data at random, in one go
    /// (no time limit, or nothing to stop: the structure alone).
    Check(u8),
    /// Slices `from`, `from + 1` … (at most `max`), stopped cleanly after `limit_s` (0:
    /// none). `rotate`: the job's rotation, which moves on; else a share of the data read
    /// by slices so that the time limit can stop it (the rotation keeps its place).
    Slices { from: u32, max: u32, limit_s: u32, rotate: bool },
}

/// The read of a manual check: the request's time limit (absent: the job's own, 0: none,
/// read until done) bounds the
/// rotating verification and, as it does on a paid-egress destination, the "5 %" and "all
/// data" reads too. `seed`: the random start of a share.
fn manual_read(m: &Maintenance, st: &BackupStatus, req: &CheckRequest, seed: u32) -> ManualRead {
    let limit_s = match req.time_limit_s {
        Some(s) => s.min(rynas_backup::verify::MAX_TIME_LIMIT_S),
        None => m.check_time_limit_s,
    };
    if req.rotate {
        let (from, max) =
            next_slices(m, st).unwrap_or((st.verify.next_slice % VERIFY_SLICES, VERIFY_SLICES));
        return ManualRead::Slices { from, max, limit_s, rotate: true };
    }
    if req.read_percent == 0 || limit_s == 0 {
        return ManualRead::Check(req.read_percent);
    }
    let (from, max) = share_slices(req.read_percent, seed);
    ManualRead::Slices { from, max, limit_s, rotate: false }
}

/// The verification of `max` slices from `from`, stopped after `time_limit_s` (0: none);
/// its result into the status. `rotate`: the job's rotation (moves on), else a manual share
/// read by slices (partial coverage reported when the limit stopped it).
#[allow(clippy::too_many_arguments)]
async fn verify_into_status(
    s: &ResticSvc,
    job: &BackupJob,
    spec: &RepoSpec,
    from: u32,
    max: u32,
    time_limit_s: u32,
    rotate: bool,
    ctx: &TaskCtx,
) -> Result<(), String> {
    let limit = if time_limit_s > 0 { format!(", at most {time_limit_s} s") } else { String::new() };
    ctx.log(&format!("data verification: up to {max} of {VERIFY_SLICES} slices from slice {from}{limit}"));
    let started = rynas_tasks::now_ms();
    let wop = WorkerOp::Verify { total: VERIFY_SLICES, from, max, time_limit_s };
    let r = op(s, job, spec, wop, ctx).await?;
    let WorkerEvent::Verified { slices, next, read_bytes, stopped_at_limit, errors, warnings } = r else {
        return Err("unexpected answer to the verification".into());
    };
    for w in &warnings {
        ctx.log(&format!("verification warning: {w}"));
    }
    let now = rynas_tasks::now_ms();
    // slices attempted: from the start to the next one (all of them when it came round)
    let (f, n) = (from % VERIFY_SLICES, next % VERIFY_SLICES);
    let went_round = n == f && (!slices.is_empty() || !errors.is_empty());
    let o = Outcome {
        attempted: if went_round { VERIFY_SLICES } else { (n + VERIFY_SLICES - f) % VERIFY_SLICES },
        slices,
        next,
        read_bytes,
        duration_s: now.saturating_sub(started) / 1000,
        stopped_at_limit,
        errors,
    };
    let state_dir = &s.prot.state_dir;
    let mut st = status::read(state_dir, &job.name);
    let entered = if rotate { record(&mut st, from, &o, now) } else { record_share(&mut st, &o, now) };
    let _ = status::write(state_dir, &job.name, &st);
    if !rotate {
        ctx.log(&format!(
            "data read: {} of the {max} slices asked ({:.1} % of the data){}",
            o.slices.len(),
            o.slices.len() as f64 * 100.0 / f64::from(VERIFY_SLICES),
            if o.stopped_at_limit { ", partial: stopped at the time limit" } else { "" }
        ));
        return finish(s, job, &st, entered, &o.errors, ctx);
    }
    ctx.log(&format!(
        "data verification: {} slices read without error, {} read{}; next slice {}",
        o.slices.len(),
        super::bytes(o.read_bytes),
        if o.stopped_at_limit { ", stopped at the time limit" } else { "" },
        o.next
    ));
    finish(s, job, &st, entered, &o.errors, ctx)
}

/// A check reading `read_percent` % of the data at random, its result into the status.
pub(super) async fn check_into_status(
    s: &ResticSvc,
    job: &BackupJob,
    spec: &RepoSpec,
    read_percent: u8,
    ctx: &TaskCtx,
) -> Result<(), String> {
    let started = rynas_tasks::now_ms();
    let r = op(s, job, spec, WorkerOp::Check { read_percent, slice: None }, ctx).await?;
    let WorkerEvent::Checked { errors, warnings, read_bytes } = r else {
        return Err("unexpected answer to the check".into());
    };
    for w in &warnings {
        ctx.log(&format!("check warning: {w}"));
    }
    let state_dir = &s.prot.state_dir;
    let now = rynas_tasks::now_ms();
    let mut st = status::read(state_dir, &job.name);
    let entered = record_check(&mut st, &errors, read_bytes, now.saturating_sub(started) / 1000, now);
    let _ = status::write(state_dir, &job.name, &st);
    if errors.is_empty() {
        ctx.log(&format!("check: no errors ({read_percent} % of the data, {} read)", super::bytes(read_bytes)));
    }
    finish(s, job, &st, entered, &errors, ctx)
}

/// The errors into the task log and, when the job has just entered restore-only, the
/// notification.
fn finish(
    s: &ResticSvc,
    job: &BackupJob,
    st: &rynas_api_types::backup::BackupStatus,
    entered: bool,
    errors: &[String],
    ctx: &TaskCtx,
) -> Result<(), String> {
    if errors.is_empty() {
        return Ok(());
    }
    for e in errors {
        ctx.log(&format!("check error: {e}"));
    }
    if let Some(ro) = &st.restore_only {
        ctx.log("the job only restores until its errors are acknowledged");
        if entered {
            super::alerts::restore_only(s, job, ro);
        }
    }
    Err(format!("the repository check found {} errors", errors.len()))
}

/// `POST /v1/backup/restic/jobs/{name}/acknowledge`: the errors that put the job in
/// restore-only are known; backups run again (204).
pub(super) async fn acknowledge(State(st): State<RsState>, h: HeaderMap, Path(name): Path<String>) -> Res<StatusCode> {
    let (s, owner) = (svc(&st)?, user(&h)?);
    check_name(&name)?;
    let n = name.clone();
    let was = blocking(&s.prot, move |p| {
        let mut st = status::read(&p.state_dir, &n);
        let was = st.restore_only.take();
        if was.is_some() {
            status::write(&p.state_dir, &n, &st).map_err(Error::internal)?;
        }
        Ok(was)
    })
    .await?;
    if was.is_some() {
        audit(&owner, &format!("check errors of {name} acknowledged"));
    }
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rynas_api_types::backup::{BackupStatus, RestoreOnly, RestoreOnlyCause};

    #[test]
    fn restore_only_refuses_runs() {
        let t = tempfile::tempdir().unwrap();
        assert!(refuse_if_restore_only(t.path(), "docs").is_ok());
        let st = BackupStatus {
            restore_only: Some(RestoreOnly { since_ms: 1, cause: RestoreOnlyCause::Check, errors: vec!["x".into()] }),
            ..Default::default()
        };
        status::write(t.path(), "docs", &st).unwrap();
        assert!(refuse_if_restore_only(t.path(), "docs").is_err());
    }

    /// The dialog's time limit bounds the "5 %" and "all data" reads too, not only the
    /// rotating verification: they are then read by slices, stopped cleanly at the limit.
    /// Absent: the job's own limit; 0: no limit in every mode ("0 reads until done").
    #[test]
    fn the_time_limit_bounds_every_data_read() {
        let st = BackupStatus::default();
        let none = Maintenance { check_time_limit_s: 0, verify_months: 0, ..Default::default() };
        let req = |read_percent, rotate, time_limit_s| CheckRequest { read_percent, rotate, time_limit_s };
        // all data with a limit: every slice from the first, stopped after 10 minutes
        assert_eq!(
            manual_read(&none, &st, &req(100, false, Some(600)), 7),
            ManualRead::Slices { from: 0, max: VERIFY_SLICES, limit_s: 600, rotate: false }
        );
        // 5 % with a limit: 13 of the 256 slices from the random start
        assert_eq!(
            manual_read(&none, &st, &req(5, false, Some(600)), 300),
            ManualRead::Slices { from: 300 % VERIFY_SLICES, max: 13, limit_s: 600, rotate: false }
        );
        // the job's own limit when the request gives none
        let limited = Maintenance { check_time_limit_s: 1800, ..none };
        assert!(matches!(manual_read(&limited, &st, &req(5, false, None), 0), ManualRead::Slices { limit_s: 1800, .. }));
        assert!(matches!(manual_read(&limited, &st, &req(0, true, None), 0), ManualRead::Slices { limit_s: 1800, rotate: true, .. }));
        // 0: no limit, even when the job has one — every mode reads until done
        assert_eq!(manual_read(&limited, &st, &req(5, false, Some(0)), 0), ManualRead::Check(5));
        assert_eq!(manual_read(&limited, &st, &req(100, false, Some(0)), 0), ManualRead::Check(100));
        assert!(matches!(
            manual_read(&limited, &st, &req(0, true, Some(0)), 0),
            ManualRead::Slices { limit_s: 0, rotate: true, .. }
        ));
        // nothing to stop: the structure alone
        assert_eq!(manual_read(&limited, &st, &req(0, false, Some(600)), 0), ManualRead::Check(0));
        // the rotation with the dialog's limit
        assert!(matches!(
            manual_read(&none, &st, &req(0, true, Some(600)), 0),
            ManualRead::Slices { from: 0, max: VERIFY_SLICES, limit_s: 600, rotate: true }
        ));
        // an older client's number is read as given
        let old: CheckRequest = serde_json::from_str(r#"{"read_percent":5,"time_limit_s":0}"#).unwrap();
        assert_eq!(old.time_limit_s, Some(0));
        let bare: CheckRequest = serde_json::from_str(r#"{"read_percent":5}"#).unwrap();
        assert_eq!(bare.time_limit_s, None);
    }
}
