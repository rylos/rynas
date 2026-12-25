//! B3 destination free space (docs/backup/plan.md "B3 API", docs/backup/b3-work-packages.md
//! package B): measured before each run (worker `Space`: `statvfs`, SFTP
//! `statvfs@openssh.com`, `rclone about`; unknown for REST, S3-like and B2), kept in
//! `<state>/backup/<job>.space.json` with the repository's size, and its trend.
//!
//! - `GET /v1/backup/restic/jobs/{name}/space` → `DestinationSpace` (no worker: the history);
//! - `POST /v1/backup/restic/jobs/{name}/space` → `SpaceSample` (a measurement now, 110 s,
//!   no repository lock: `Space` reads no repository).
//!
//! Before a run ([`before_run`], called by `run_job` after `Init`): below what the run needs
//! (`rynas_backup::space::next_run_needs`) the run fails with `backup_destination_full`
//! (notification `backup.destination_full`); below `low_free_pct` it goes on with a warning
//! and `backup.destination_low` (once per crossing). A destination that does not say is never
//! refused, a measurement that fails is a warning, and the job's `check_space: false` turns
//! the refusal off (the sample is still recorded).
//!
//! A run is refused only after [`make_room`]: the retention already due and the space of what
//! no version uses, then a second measurement. While the retention is on hold (files that
//! could not be read) the refusal and the warnings say so: it is why the destination fills.
//!
//! Samples are taken only at runs and when an administrator asks (idle rule: no polling).

use axum::Json;
use axum::extract::{Path, State};
use axum::http::HeaderMap;
use rynas_api_types::backup::{
    BACKUP_KEY, BackupConfig, BackupDefaults, BackupJob, DestinationSpace, RepoSpec, RetentionHold, SpaceSample,
    SpaceSettings, SpaceSource, WorkerEvent, WorkerOp, WorkerRequest,
};
use rynas_api_types::error_codes;
use rynas_api_types::units::human_bytes;
use rynas_backup::space::{self as pure, Verdict};
use rynas_backup::{Limits, history, repo_spec, run_worker, status};
use rynas_notify::event::{code, field, oneshot};
use rynas_notify::{NewEvent, NotifyCategory, NotifySeverity};
use rynas_tasks::{CancellationToken, TaskCtx};

use super::{READ_TIMEOUT, ResticSvc, RsState, applied_job, check_name, op, retention, store_changed, svc, worker_error};
use crate::ops::{Error, Res, user};
use crate::protection::blocking;

/// The job's effective space settings (the applied defaults with its overrides).
fn settings_of(s: &ResticSvc, job: &BackupJob) -> SpaceSettings {
    let defaults = match s.prot.ops.config.applied(BACKUP_KEY) {
        Ok(Some(v)) => serde_json::from_value::<BackupConfig>(v).map(|c| c.defaults).unwrap_or_default(),
        _ => BackupDefaults::default(),
    };
    defaults.with(&job.overrides).space
}

pub(super) async fn get_space(State(st): State<RsState>, Path(name): Path<String>) -> Res<Json<DestinationSpace>> {
    let s = svc(&st)?;
    check_name(&name)?;
    let s2 = s.clone();
    blocking(&s.prot, move |_| {
        let (job, _) = applied_job(&s2, &name)?;
        Ok(view(&s2, &job, rynas_tasks::now_ms()))
    })
    .await
    .map(Json)
}

fn view(s: &ResticSvc, job: &BackupJob, now_ms: u64) -> DestinationSpace {
    let state_dir = &s.prot.state_dir;
    let settings = settings_of(s, job);
    let history = pure::read(state_dir, &job.name);
    DestinationSpace {
        latest: history.first().copied(),
        trend: pure::trend(&history, now_ms),
        next_run_needs_bytes: pure::next_run_needs(&settings, &history::read(state_dir, &job.name)),
        settings,
        history,
    }
}

pub(super) async fn measure(State(st): State<RsState>, h: HeaderMap, Path(name): Path<String>) -> Res<Json<SpaceSample>> {
    let (s, _who) = (svc(&st)?, user(&h)?);
    check_name(&name)?;
    let (job, sec) = {
        let (s2, n) = (s.clone(), name.clone());
        blocking(&s.prot, move |_| applied_job(&s2, &n)).await?
    };
    let spec = repo_spec(&job.destination, &sec, job.bandwidth_kib);
    let sample = sample(&s, &job, &spec, None).await.map_err(worker_error)?;
    record(&s, &job.name, sample).map_err(|e| Error::internal(format!("destination space not recorded: {e}")))?;
    Ok(Json(sample))
}

/// A measurement of the destination now (worker `Space`, at most [`READ_TIMEOUT`]) with the
/// repository's size from the job's status. A token the worker's rclone refreshed is sealed
/// as after any operation.
async fn sample(s: &ResticSvc, job: &BackupJob, spec: &RepoSpec, ctx: Option<&TaskCtx>) -> Result<SpaceSample, String> {
    // no cache folder: `Space` opens no repository
    let req = WorkerRequest { repo: spec.clone(), op: WorkerOp::Space, cache_dir: None };
    let limits = Limits { timeout: Some(READ_TIMEOUT), ..Default::default() };
    let token = ctx.map_or_else(CancellationToken::new, |c| c.token().clone());
    let mut changed = Vec::new();
    let r = run_worker(&s.launch, &job.name, &req, &token, &limits, |ev| {
        if let WorkerEvent::SecretChanged { name, content } = ev {
            changed.push((name.clone(), content.clone()));
        }
    })
    .await;
    store_changed(s, job, &changed, ctx);
    // the worker's text is redacted already (`run_worker`)
    let WorkerEvent::Space { source, total_bytes, free_bytes } = r? else {
        return Err("unexpected answer of the worker".into());
    };
    Ok(SpaceSample {
        at_ms: rynas_tasks::now_ms(),
        source,
        total_bytes,
        free_bytes,
        repository_bytes: status::read(&s.prot.state_dir, &job.name).repository_bytes,
    })
}

/// Into the history and the job's status ([`rynas_api_types::backup::BackupStatus::space`]).
fn record(s: &ResticSvc, job: &str, sample: SpaceSample) -> std::io::Result<()> {
    let state_dir = &s.prot.state_dir;
    pure::push(state_dir, job, sample)?;
    let mut st = status::read(state_dir, job);
    st.space = Some(sample);
    status::write(state_dir, job, &st)
}

/// Room on a destination with only `free_bytes` left, before its run is refused: the retention
/// the last good run left due ([`rynas_backup::retention::early_due`]: never more than the
/// retention after this run would remove), then the space of what no version uses
/// ([`WorkerOp::Reclaim`]: nothing repacked, never without room for the index). The bytes
/// already marked for a later prune. A failure is only logged: the refusal says the rest.
async fn make_room(s: &ResticSvc, job: &BackupJob, spec: &RepoSpec, free_bytes: u64, ctx: &TaskCtx) -> Result<u64, String> {
    let state_dir = &s.prot.state_dir;
    ctx.log("the destination is too full for this run: making room first");
    let st = status::read(state_dir, &job.name);
    if rynas_backup::retention::early_due(&st, &history::read(state_dir, &job.name))
        && let Err(e) = retention::early(s, job, spec, ctx).await
    {
        if ctx.is_cancelled() {
            return Err("cancelled".into());
        }
        ctx.log(&format!("warning: the retention did not run: {e}"));
    }
    match op(s, job, spec, WorkerOp::Reclaim { free_bytes }, ctx).await {
        Ok(WorkerEvent::Reclaimed { freed_bytes, waiting_bytes }) => {
            ctx.log(&format!(
                "{} freed, {} marked to go a day later",
                human_bytes(freed_bytes),
                human_bytes(waiting_bytes)
            ));
            Ok(waiting_bytes)
        }
        Ok(_) => Ok(0),
        Err(_) if ctx.is_cancelled() => Err("cancelled".into()),
        Err(e) => {
            ctx.log(&format!("warning: the unused data was not removed: {e}"));
            Ok(0)
        }
    }
}

/// The free-space check of a run (after the repository exists, before anything stops):
/// measures, records the sample, makes room, refuses or warns.
pub(super) async fn before_run(
    s: &ResticSvc,
    job: &BackupJob,
    spec: &RepoSpec,
    ctx: &TaskCtx,
    warnings: &mut Vec<String>,
) -> Result<(), String> {
    let settings = settings_of(s, job);
    let state_dir = &s.prot.state_dir;
    let previous = pure::read(state_dir, &job.name).first().copied();
    let mut now = match sample(s, job, spec, Some(ctx)).await {
        Ok(x) => x,
        Err(_) if ctx.is_cancelled() => return Err("cancelled".into()),
        Err(e) => {
            let w = format!("the destination's free space was not measured: {e}");
            ctx.log(&format!("warning: {w}"));
            warnings.push(w);
            return Ok(());
        }
    };
    if let Err(e) = record(s, &job.name, now) {
        tracing::warn!("backup {}: destination space not recorded: {e}", job.name);
    }
    let needs = pure::next_run_needs(&settings, &history::read(state_dir, &job.name));
    let st = status::read(state_dir, &job.name);
    let refused_before = st.last_error.as_deref().is_some_and(rynas_backup::alerts::space_refusal);
    let mut room = Room { hold: st.retention_hold, waiting_bytes: 0 };
    // a job without a good run has no version to let go
    if settings.check_before_run
        && st.last_ok_ms.is_some()
        && pure::verdict(&now, needs, &settings) == Verdict::Full
    {
        room.waiting_bytes = Box::pin(make_room(s, job, spec, now.free_bytes.unwrap_or(0), ctx)).await?;
        match sample(s, job, spec, Some(ctx)).await {
            Ok(x) => {
                now = x;
                if let Err(e) = record(s, &job.name, now) {
                    tracing::warn!("backup {}: destination space not recorded: {e}", job.name);
                }
            }
            Err(_) if ctx.is_cancelled() => return Err("cancelled".into()),
            // the first measurement decides
            Err(e) => ctx.log(&format!("warning: the destination's free space was not measured again: {e}")),
        }
    }
    let decision = decide(&job.name, &now, previous.as_ref(), needs, &settings, refused_before, &room);
    if let Some(line) = &decision.log {
        ctx.log(line);
    }
    if let Some(w) = decision.warning {
        ctx.log(&format!("warning: {w}"));
        warnings.push(w);
    }
    if let Some(ev) = decision.event {
        s.prot.notifier.emit(ev);
    }
    match decision.refuse {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

/// Why old versions still take room at the destination.
#[derive(Debug, Default)]
struct Room {
    /// The retention is on hold.
    hold: Option<RetentionHold>,
    /// Marked by a prune, removed by one a day later.
    waiting_bytes: u64,
}

impl Room {
    /// Sentences for a refusal or a warning, each with a space after it.
    fn why(&self) -> String {
        let mut out = String::new();
        if let Some(h) = &self.hold {
            // the job's status keeps 500 characters of the whole error
            let first: String = h.first.chars().take(120).collect();
            out.push_str(&format!(
                "Old versions are not being removed because the newest one misses {} item(s) that could not be read \
                 (first: {first}): repair them or leave them out of the job. ",
                h.count
            ));
        }
        if self.waiting_bytes > 0 {
            out.push_str(&format!("{} of unused data go with the first run a day from now. ", human_bytes(self.waiting_bytes)));
        }
        out
    }
}

/// What a sample means for the run (pure: the tests call it with made-up samples).
#[derive(Debug, Default)]
struct Decision {
    /// The task log's line about the space.
    log: Option<String>,
    /// A warning of the run.
    warning: Option<String>,
    /// The run's error: it is refused.
    refuse: Option<String>,
    event: Option<NewEvent>,
}

/// `refused_before`: the job's last run was refused for its destination's space (its
/// `backup.destination_full` was sent then).
fn decide(
    job: &str,
    now: &SpaceSample,
    previous: Option<&SpaceSample>,
    needs: u64,
    settings: &SpaceSettings,
    refused_before: bool,
    room: &Room,
) -> Decision {
    let (Some(free), total) = (now.free_bytes, now.total_bytes) else {
        return Decision {
            log: Some(match now.source {
                SpaceSource::Unknown => "the destination does not report its free space: not checked".into(),
                _ => "the destination did not report its free space: not checked".into(),
            }),
            ..Default::default()
        };
    };
    let of_total = total.map(|t| format!(" of {}", human_bytes(t))).unwrap_or_default();
    let log = Some(format!(
        "destination: {} free{of_total}; this run needs at least {}",
        human_bytes(free),
        human_bytes(needs)
    ));
    match pure::verdict(now, needs, settings) {
        Verdict::Full if settings.check_before_run => {
            let msg = format!(
                "not enough free space at the destination ({}): {} free, the run needs at least {}. \
                 {}Free some space there, or turn off the job's free-space check to run anyway",
                error_codes::BACKUP_DESTINATION_FULL,
                human_bytes(free),
                human_bytes(needs),
                room.why()
            );
            // notified once until a run passes the check: the next scheduled runs are refused
            // again quietly (no automatic retry either: `rynas_backup::alerts::space_refusal`)
            let event = (!refused_before).then(|| full_event(job, free, needs, room.hold.as_ref()));
            Decision { log, refuse: Some(msg), event, ..Default::default() }
        }
        Verdict::Full => Decision {
            log,
            warning: Some(format!(
                "the destination has {} free, less than the {} this run may need (the free-space check is off). {}",
                human_bytes(free),
                human_bytes(needs),
                room.why()
            )
            .trim_end()
            .to_string()),
            ..Default::default()
        },
        Verdict::Low => {
            let total = total.unwrap_or(0);
            // once per crossing: not again while it stays below the mark
            let was_low = previous.is_some_and(|p| pure::below_low_mark(p, settings));
            Decision {
                log,
                warning: Some(format!(
                    "the destination is almost full: {} free of {}, below the {}% mark. {}",
                    human_bytes(free),
                    human_bytes(total),
                    settings.low_free_pct,
                    room.why()
                )
                .trim_end()
                .to_string()),
                event: (!was_low).then(|| low_event(job, free, total, settings.low_free_pct, room.hold.as_ref())),
                ..Default::default()
            }
        }
        Verdict::Ok => Decision { log, ..Default::default() },
    }
}

/// The fields `held` (items that could not be read) and `first` (one of them) of a
/// destination event while the retention is on hold, and the sentence of its English text.
fn with_hold(mut ev: NewEvent, hold: Option<&RetentionHold>) -> NewEvent {
    let Some(h) = hold else { return ev };
    ev.body.push_str(&format!(
        " Old versions are not being removed, because the newest one misses items that could not be read: {}. The first: {}. Repair them or leave them out of the job.",
        h.count, h.first
    ));
    field(field(ev, "held", h.count), "first", &h.first)
}

/// `backup.destination_full`: a run was refused (fields `name`, `free`, `needs`, those of
/// [`with_hold`]).
fn full_event(job: &str, free: u64, needs: u64, hold: Option<&RetentionHold>) -> NewEvent {
    let (free, needs) = (human_bytes(free), human_bytes(needs));
    let mut ev = oneshot(
        NotifyCategory::Backup,
        NotifySeverity::Error,
        "backup",
        format!("backup:job:{job}:destination_full"),
        format!("Backup job {job}: the destination is full"),
    );
    ev.body = format!(
        "The run did not start: the destination has {free} free and the run needs at least {needs}. Free some space there, or turn off the job's free-space check."
    );
    let ev = with_hold(code(ev, "backup.destination_full"), hold);
    field(field(field(ev, "name", job), "free", free), "needs", needs)
}

/// `backup.destination_low`: the destination went below the low mark (fields `name`,
/// `free`, `total`, `pct`, those of [`with_hold`]).
fn low_event(job: &str, free: u64, total: u64, pct: u32, hold: Option<&RetentionHold>) -> NewEvent {
    let (free, total) = (human_bytes(free), human_bytes(total));
    let mut ev = oneshot(
        NotifyCategory::Backup,
        NotifySeverity::Warning,
        "backup",
        format!("backup:job:{job}:destination_low"),
        format!("Backup job {job}: the destination is almost full"),
    );
    ev.body = format!("The destination has {free} free of {total}, below the warning mark of {pct}%. The backups still run.");
    let ev = with_hold(code(ev, "backup.destination_low"), hold);
    let ev = field(field(ev, "name", job), "free", free);
    field(field(ev, "total", total), "pct", pct)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(free: Option<u64>, total: Option<u64>) -> SpaceSample {
        SpaceSample {
            at_ms: 1,
            source: if free.is_some() { SpaceSource::Filesystem } else { SpaceSource::Unknown },
            total_bytes: total,
            free_bytes: free,
            repository_bytes: None,
        }
    }

    const S: SpaceSettings = SpaceSettings { check_before_run: true, min_free_bytes: 1000, low_free_pct: 10 };

    #[test]
    fn a_full_destination_refuses_unless_the_check_is_off() {
        let d = decide("docs", &at(Some(500), Some(100_000)), None, 1000, &S, false, &Room::default());
        let e = d.refuse.unwrap();
        assert!(e.contains(error_codes::BACKUP_DESTINATION_FULL) && e.contains("500 B free"), "{e}");
        let ev = d.event.unwrap();
        assert_eq!(ev.code, "backup.destination_full");
        assert_eq!(ev.fields["name"], "docs");
        // the last run was refused already: refused again, not notified again
        let d = decide("docs", &at(Some(400), Some(100_000)), Some(&at(Some(500), Some(100_000))), 1000, &S, true, &Room::default());
        assert!(d.refuse.is_some() && d.event.is_none());
        // the last run passed (or failed otherwise): a new refusal is notified, whatever the
        // previous sample said under an older need
        let d = decide("docs", &at(Some(400), Some(100_000)), Some(&at(Some(500), Some(100_000))), 1000, &S, false, &Room::default());
        assert!(d.refuse.is_some() && d.event.is_some());
        let off = SpaceSettings { check_before_run: false, ..S };
        let d = decide("docs", &at(Some(500), Some(100_000)), None, 1000, &off, false, &Room::default());
        assert!(d.refuse.is_none() && d.event.is_none() && d.warning.unwrap().contains("check is off"));
    }

    #[test]
    fn a_destination_filled_by_the_hold_says_so() {
        let first = format!("/volume1/docs/{}: Input/output error", "a".repeat(400));
        let hold = RetentionHold { since_ms: 1, count: 3, first: first.clone(), waiting: 40 };
        let room = Room { hold: Some(hold), waiting_bytes: 5 << 30 };
        let full = decide("docs", &at(Some(500), Some(100_000)), None, 1000, &S, false, &room);
        let e = full.refuse.unwrap();
        assert!(e.contains("3 item(s) that could not be read") && e.contains("/volume1/docs/aaa"), "{e}");
        // the whole reason fits the status, which keeps 500 characters
        assert!(e.find("of unused data").is_some_and(|at| at < 500) && e.contains("5.00 GiB"), "{e}");
        let ev = full.event.unwrap();
        assert_eq!((ev.fields["held"].as_str(), ev.fields["first"].as_str()), ("3", first.as_str()));
        assert!(ev.body.contains("Old versions are not being removed"), "{}", ev.body);
        let low = decide("docs", &at(Some(5_000), Some(100_000)), None, 1000, &S, false, &room);
        assert!(low.warning.unwrap().contains("3 item(s)") && low.event.unwrap().fields["held"] == "3");
        // without a hold neither field is there (the shorter text)
        let d = decide("docs", &at(Some(500), Some(100_000)), None, 1000, &S, false, &Room::default());
        assert!(!d.event.unwrap().fields.contains_key("held") && !d.refuse.unwrap().contains("Old versions"));
    }

    #[test]
    fn unknown_space_never_refuses() {
        let d = decide("docs", &at(None, None), None, u64::MAX, &S, false, &Room::default());
        assert!(d.refuse.is_none() && d.event.is_none() && d.warning.is_none());
        assert!(d.log.unwrap().contains("does not report"));
    }

    #[test]
    fn low_space_warns_and_notifies_once_per_crossing() {
        let low = at(Some(5_000), Some(100_000));
        let d = decide("docs", &low, Some(&at(Some(50_000), Some(100_000))), 1000, &S, false, &Room::default());
        assert!(d.refuse.is_none() && d.warning.is_some());
        let ev = d.event.unwrap();
        assert_eq!((ev.code.as_str(), ev.fields["pct"].as_str()), ("backup.destination_low", "10"));
        // still low: a warning, no second notification
        let d = decide("docs", &low, Some(&low), 1000, &S, false, &Room::default());
        assert!(d.warning.is_some() && d.event.is_none());
        // first sample ever: notified
        assert!(decide("docs", &low, None, 1000, &S, false, &Room::default()).event.is_some());
        // enough: nothing
        let d = decide("docs", &at(Some(50_000), Some(100_000)), Some(&low), 1000, &S, false, &Room::default());
        assert!(d.warning.is_none() && d.event.is_none() && d.refuse.is_none());
    }

    // ---- a run through `run_job` with a worker whose `Space` answer is made up ----

    use std::path::{Path as FsPath, PathBuf};
    use std::sync::Arc;

    use rynas_api_types::backup::{
        BackupSource, BackupStatus, Destination, JobOverrides, RetentionTimeline, RunStats, SnapshotEntry,
    };
    use rynas_backup::{JobSecrets, Launch};
    use rynas_notify::MemoryNotifier;

    struct Bench {
        _dir: tempfile::TempDir,
        base: PathBuf,
        s: Arc<ResticSvc>,
        notes: Arc<MemoryNotifier>,
    }

    /// A rynasd backup service in a temporary folder whose worker is a script: an operation
    /// with a file `<base>/<op>.json` answers it (then `<base>/<op>.next.json` when there is
    /// one), every other operation goes to the real worker (`RYNAS_TEST_WORKER`) or, without
    /// one, `init` succeeds and anything else fails with its name. Each operation is recorded
    /// in `<base>/ops`, its request in `<base>/requests`.
    fn bench(real: Option<&FsPath>) -> Bench {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().to_path_buf();
        let root = base.join("root");
        std::fs::create_dir_all(&root).unwrap();
        let script = format!(
            "#!/bin/sh\nreq=$(cat)\nop=$(printf '%s' \"$req\" | grep -o '\"op\":{{\"op\":\"[a-z_]*\"' | sed 's/.*\"op\":\"//;s/\"$//')\n\
             echo \"$op\" >> '{b}/ops'\nprintf '%s\\n' \"$req\" >> '{b}/requests'\n\
             f='{b}/'$op\nif [ -f \"$f.json\" ]; then cat \"$f.json\"; if [ -f \"$f.next.json\" ]; then mv \"$f.next.json\" \"$f.json\"; fi; exit 0; fi\n\
             REAL='{real}'\nif [ -n \"$REAL\" ]; then printf '%s' \"$req\" | \"$REAL\"; exit $?; fi\n\
             if [ \"$op\" = init ]; then echo '{{\"event\":\"initialized\",\"created\":true}}'; exit 0; fi\n\
             echo \"{{\\\"event\\\":\\\"error\\\",\\\"message\\\":\\\"fake worker: $op\\\"}}\"; exit 1\n",
            b = base.display(),
            real = real.map(|p| p.display().to_string()).unwrap_or_default(),
        );
        let exe = base.join("worker");
        std::fs::write(&exe, script).unwrap();
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
        let state = base.join("state");
        let config = Arc::new(
            rynas_config::Config::open(
                rynas_config::ConfigOptions::new(&state, &root),
                Arc::new(rynas_config::MemorySystem::new("nas")),
                vec![],
            )
            .unwrap(),
        );
        let tasks = rynas_tasks::TaskManager::new(base.join("tasks"), "nas", rynas_tasks::TaskConfig::default()).unwrap();
        let ops = Arc::new(crate::ops::Ops::new(config, tasks));
        let uid = |_: &str| -> Option<u32> { None };
        let scheduler = Arc::new(rynas_scheduler::SchedulerDomain::new(
            rynas_scheduler::units::Paths::default(),
            Arc::new(uid),
        ));
        let snapshots = Arc::new(rynas_btrfs::SnapshotsDomain::new(Arc::new(rynas_btrfs::MemorySnapshots::new())));
        let notes = Arc::new(MemoryNotifier::default());
        let prot = crate::protection::Protection::new(
            ops,
            scheduler,
            snapshots,
            Arc::new(rynas_scheduler::probe::FakeProbe::default()),
            Arc::new(rynas_scheduler::history::History::open(&base.join("scheduler.db")).unwrap()),
            notes.clone(),
            state,
        );
        let s = ResticSvc::new(Arc::new(prot), Launch::Direct { exe }, true, base.join("notify"), "nas");
        Bench { _dir: dir, base, s, notes }
    }

    impl Bench {
        fn job(&self, check_space: Option<bool>) -> BackupJob {
            let src = self.base.join("data");
            std::fs::create_dir_all(&src).unwrap();
            std::fs::write(src.join("a.txt"), "hello").unwrap();
            BackupJob {
                name: "docs".into(),
                description: String::new(),
                sources: vec![BackupSource::Folder { path: src.display().to_string() }],
                destination: Destination::Local { path: self.base.join("repo").display().to_string() },
                retention: Default::default(),
                maintenance: Default::default(),
                excludes: vec![],
                use_snapshot: false,
                stop_stacks: vec![],
                bandwidth_kib: 0,
                sealed: None,
                ssh_public_key: String::new(),
                overrides: JobOverrides { check_space, min_free_bytes: Some(1_000_000), ..Default::default() },
                definition: Default::default(),
                adoption: None,
                restore_test: Default::default(),
            }
        }

        /// Runs `job` as a task: its error and log.
        async fn run(&self, job: BackupJob, space: &str) -> (Option<String>, String) {
            std::fs::write(self.base.join("space.json"), space).unwrap();
            let s2 = self.s.clone();
            let id = self
                .s
                .prot
                .ops
                .tasks
                .spawn("backup.run", "admin", move |ctx| async move {
                    let sec = JobSecrets { repository_password: "correct-horse-battery-staple".into(), ..Default::default() };
                    let (mut warnings, mut written) = (Vec::new(), Vec::new());
                    super::super::run_job(&s2, &job, &sec, &ctx, &mut warnings, &mut written).await
                })
                .unwrap();
            let info = self.s.prot.ops.tasks.wait(&id).await.unwrap();
            let log = self.s.prot.ops.tasks.read_log(&id, 0, 1 << 20).unwrap().text;
            (info.error, log)
        }

        fn ops(&self) -> Vec<String> {
            std::fs::read_to_string(self.base.join("ops")).unwrap_or_default().lines().map(str::to_string).collect()
        }

        /// The operations since the last call, and their requests.
        fn take_ops(&self) -> (Vec<String>, String) {
            let ops = self.ops();
            let requests = std::fs::read_to_string(self.base.join("requests")).unwrap_or_default();
            let _ = std::fs::remove_file(self.base.join("ops"));
            let _ = std::fs::remove_file(self.base.join("requests"));
            (ops, requests)
        }

        /// What the worker answers to `op` from now on (`op` = "space.next": to the one
        /// after the next).
        fn answer(&self, op: &str, events: &[WorkerEvent]) {
            let lines: Vec<String> = events.iter().map(|e| serde_json::to_string(e).unwrap()).collect();
            std::fs::write(self.base.join(format!("{op}.json")), lines.join("\n") + "\n").unwrap();
        }

        fn status(&self) -> BackupStatus {
            status::read(&self.s.prot.state_dir, "docs")
        }

        /// A job that ran well once, with nothing else around its runs than the backup and
        /// the maintenance.
        fn job_with_a_good_run(&self) -> BackupJob {
            let state_dir = &self.s.prot.state_dir;
            status::write(state_dir, "docs", &BackupStatus { last_ok_ms: Some(100), ..Default::default() }).unwrap();
            history::push(state_dir, "docs", RunStats { ok: true, started_ms: 50, ..Default::default() }).unwrap();
            let mut job = self.job(None);
            job.definition.store = false;
            job.restore_test.enabled = false;
            job.maintenance.check_every_days = 0;
            job
        }
    }

    const NEARLY_FULL: &str = r#"{"event":"space","source":"filesystem","total_bytes":100000000000,"free_bytes":1000}"#;
    const UNKNOWN: &str = r#"{"event":"space","source":"unknown"}"#;

    fn real_worker() -> Option<PathBuf> {
        let p = std::env::var_os("RYNAS_TEST_WORKER").map(PathBuf::from).filter(|p| p.is_file());
        if p.is_none() {
            eprintln!("RYNAS_TEST_WORKER not set: the runs past the check stop at the fake worker's backup");
        }
        p
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_run_below_the_need_is_refused_and_writes_nothing() {
        let real = real_worker();
        let b = bench(real.as_deref());
        let (err, log) = b.run(b.job(None), NEARLY_FULL).await;
        let err = err.expect("refused");
        assert!(err.contains(error_codes::BACKUP_DESTINATION_FULL), "{err}");
        assert!(log.contains("not enough free space at the destination"), "{log}");
        // the check comes before any backup: nothing was written
        assert_eq!(b.ops(), ["init", "space"]);
        let events = b.notes.take();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].code, "backup.destination_full");
        // the sample is in the history and the status
        let st = status::read(&b.s.prot.state_dir, "docs");
        assert_eq!(st.space.and_then(|x| x.free_bytes), Some(1000));
        let v = view(&b.s, &b.job(None), rynas_tasks::now_ms());
        assert_eq!((v.history.len(), v.next_run_needs_bytes), (1, 1_000_000));
        if let Some(real) = real {
            // and the repository holds no version
            let spec = RepoSpec {
                repository: b.base.join("repo").display().to_string(),
                password: "correct-horse-battery-staple".into(),
                ..Default::default()
            };
            let req = WorkerRequest { repo: spec, op: WorkerOp::Snapshots { scope: None }, cache_dir: None };
            let r = run_worker(&Launch::Direct { exe: real }, "docs", &req, &CancellationToken::new(), &Limits::default(), |_| {})
                .await
                .unwrap();
            assert_eq!(r, WorkerEvent::Snapshots { list: vec![] });
        }
    }

    fn retained(kept: u32, removed: u32) -> WorkerEvent {
        WorkerEvent::Retained { timeline: RetentionTimeline { kept, removed, ..Default::default() } }
    }

    fn free(bytes: u64) -> WorkerEvent {
        WorkerEvent::Space { source: SpaceSource::Filesystem, total_bytes: Some(100_000_000_000), free_bytes: Some(bytes) }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_full_destination_gets_room_before_a_refusal() {
        let b = bench(None);
        let job = b.job_with_a_good_run();
        b.answer("retain", &[retained(3, 2)]);
        b.answer("reclaim", &[WorkerEvent::Reclaimed { freed_bytes: 0, waiting_bytes: 5 << 30 }]);
        // still full after it: refused, and the error says what is on its way
        let (err, log) = b.run(job.clone(), NEARLY_FULL).await;
        let err = err.expect("refused");
        assert!(err.contains(error_codes::BACKUP_DESTINATION_FULL) && err.contains("5.00 GiB of unused data"), "{err}");
        assert!(log.contains("retention before the run: 3 kept, 2 removed"), "{log}");
        let (ops, requests) = b.take_ops();
        assert_eq!(ops, ["init", "space", "retain", "reclaim", "space"]);
        assert!(requests.contains(r#""before_run":true"#) && requests.contains(r#""free_bytes":1000"#));
        assert_eq!(b.status().snapshots, 3);
        // the next refused run removes no more versions: none was written since
        let (err, _) = b.run(job.clone(), NEARLY_FULL).await;
        assert!(err.is_some());
        assert_eq!(b.take_ops().0, ["init", "space", "reclaim", "space"]);
        // room now: the run goes on (to the fake worker's backup)
        b.answer("space.next", &[free(50_000_000_000)]);
        let (err, log) = b.run(job.clone(), NEARLY_FULL).await;
        assert!(err.as_deref().is_some_and(|e| e.contains("fake worker: backup")), "{err:?} {log}");
        assert_eq!(b.take_ops().0, ["init", "space", "reclaim", "space", "backup"]);
        // a prune that fails is not the run's error: the refusal is
        std::fs::remove_file(b.base.join("reclaim.json")).unwrap();
        let (err, log) = b.run(job, NEARLY_FULL).await;
        assert!(err.is_some_and(|e| e.contains(error_codes::BACKUP_DESTINATION_FULL)));
        assert!(log.contains("the unused data was not removed"), "{log}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_retention_waits_while_files_cannot_be_read() {
        let b = bench(None);
        let job = b.job_with_a_good_run();
        let plenty = serde_json::to_string(&free(50_000_000_000)).unwrap();
        let version = |id: &str| WorkerEvent::BackedUp { snapshot: SnapshotEntry { id: id.into(), ..Default::default() } };
        let unread = WorkerEvent::Unread { as_path: "/v/docs".into(), count: 2, samples: vec!["/v/docs/a: Input/output error".into()] };
        b.answer("backup", &[unread, version("one")]);
        b.answer("retain", &[retained(3, 4)]);
        b.answer("prune", &[WorkerEvent::Pruned { removed_packs: 0, freed_bytes: 0 }]);
        let (err, log) = b.run(job.clone(), &plenty).await;
        assert_eq!(err, None, "{log}");
        assert!(log.contains("retention on hold"), "{log}");
        let (ops, requests) = b.take_ops();
        assert_eq!(ops, ["init", "space", "backup", "retain", "prune", "stats"]);
        assert!(requests.contains(r#""dry_run":true"#) && !requests.contains(r#""dry_run":false"#), "{requests}");
        // the job says why: how many, which, and the versions that wait
        let st = b.status();
        let hold = st.retention_hold.expect("on hold");
        assert_eq!((hold.count, hold.first.as_str(), hold.waiting), (2, "/v/docs/a: Input/output error", 4));
        assert_eq!(st.snapshots, 7);
        let told = |b: &Bench| b.notes.take().iter().filter(|e| e.code == "backup.unread").count();
        assert_eq!(told(&b), 1);
        // the same file at the next run: still on hold since the first one, not told again
        let (err, log) = b.run(job.clone(), &plenty).await;
        assert_eq!(err, None, "{log}");
        assert_eq!(b.status().retention_hold.map(|h| h.since_ms), Some(hold.since_ms));
        assert_eq!(told(&b), 0);
        b.take_ops();
        // the destination full meanwhile: no version goes, and the refusal names the file
        b.answer("reclaim", &[WorkerEvent::Reclaimed { freed_bytes: 0, waiting_bytes: 0 }]);
        let (err, _) = b.run(job.clone(), NEARLY_FULL).await;
        assert!(err.is_some_and(|e| e.contains("/v/docs/a: Input/output error")));
        assert_eq!(b.take_ops().0, ["init", "space", "reclaim", "space"]);
        let ev = b.notes.take();
        assert!(ev.iter().any(|e| e.code == "backup.destination_full" && e.fields["held"] == "2"), "{ev:?}");
        // a run that reads everything: the retention runs again by itself
        b.answer("backup", &[version("two")]);
        let (err, log) = b.run(job, &plenty).await;
        assert_eq!(err, None, "{log}");
        assert!(b.take_ops().1.contains(r#""dry_run":false"#));
        assert_eq!((b.status().retention_hold, b.status().snapshots), (None, 3));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn unknown_space_or_the_check_off_runs() {
        let real = real_worker();
        let b = bench(real.as_deref());
        // the job's override turns the check off: a warning, the run goes on
        let (err, log) = b.run(b.job(Some(false)), NEARLY_FULL).await;
        assert!(log.contains("the free-space check is off"), "{log}");
        assert!(b.ops().contains(&"backup".to_string()), "{:?}", b.ops());
        assert!(b.notes.take().iter().all(|e| e.code != "backup.destination_full"));
        if real.is_some() {
            assert_eq!(err, None, "{log}");
        }
        // a destination that does not say: never refused
        std::fs::remove_file(b.base.join("ops")).unwrap();
        let (err, log) = b.run(b.job(None), UNKNOWN).await;
        assert!(log.contains("does not report its free space"), "{log}");
        assert!(b.ops().contains(&"backup".to_string()), "{:?}", b.ops());
        match real {
            Some(_) => assert_eq!(err, None, "{log}"),
            None => assert!(err.as_deref().is_some_and(|e| e.contains("fake worker: backup")), "{err:?}"),
        }
        assert_eq!(pure::read(&b.s.prot.state_dir, "docs").len(), 2);
    }
}
