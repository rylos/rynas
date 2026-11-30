//! Notification endpoints of the internal API, the hardware module forward socket and the
//! background sources (finished tasks, periodic storage check).
//!
//! rynasd is the single owner of the engine ([`rynas_notify::engine`]). Public routes mirror
//! `/api/v1/notifications/...`; two are internal only: `POST /v1/notifications/events`
//! (rynas-web emits hardware and login events) and `GET /v1/notifications/stream` (SSE,
//! multiplexed by rynas-web into `/api/v1/events` as `notification`).

use std::convert::Infallible;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::rejection::JsonRejection;
use axum::extract::{DefaultBodyLimit, Path, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use futures_util::{Stream, stream};
use rynas_api_types::error_codes;
use rynas_api_types::notify::{
    AckAllResult, EventState, NewEvent, Notification, NotifyAccepted, NotifyCategory, NotifyRule,
    NotifySeverity, NotifyTarget, Silence, SilenceRequest, TargetRequest, TargetTestResult,
};
use rynas_notify::Notifier;
use rynas_notify::checks::{StorageWatch, task_event};
use rynas_notify::engine::{Engine, ListQuery, NotifyError};
use serde::Deserialize;
use tokio::sync::broadcast::error::RecvError;

use crate::error::{Error, created};
use crate::ops::{LIST_DEFAULT, LIST_MAX, RESYNC, user};

type Res<T> = Result<T, Error>;
type St = Option<Engine>;

impl From<NotifyError> for Error {
    fn from(e: NotifyError) -> Self {
        let msg = e.to_string();
        match e {
            NotifyError::NotFound(_) => {
                Error::new(StatusCode::NOT_FOUND, error_codes::NOT_FOUND, msg)
            }
            NotifyError::Invalid(_) => {
                Error::new(StatusCode::BAD_REQUEST, error_codes::INVALID_VALUE, msg)
            }
            NotifyError::Exists(_) => {
                Error::new(StatusCode::CONFLICT, error_codes::ALREADY_EXISTS, msg)
            }
            NotifyError::Conflict(_) => {
                Error::new(StatusCode::CONFLICT, error_codes::CONFLICT, msg)
            }
            NotifyError::Storage(_) => Error::internal(msg),
        }
    }
}

fn engine(st: &St) -> Res<Engine> {
    st.clone().ok_or_else(|| {
        Error::new(
            StatusCode::SERVICE_UNAVAILABLE,
            error_codes::BACKEND_UNAVAILABLE,
            "notifications are not enabled in this rynasd".into(),
        )
    })
}

/// Runs an engine call on the blocking pool (SQLite).
async fn blocking<T: Send + 'static>(
    e: &Engine,
    f: impl FnOnce(&Engine) -> rynas_notify::engine::Result<T> + Send + 'static,
) -> Res<T> {
    let e = e.clone();
    tokio::task::spawn_blocking(move || f(&e))
        .await
        .map_err(Error::internal)?
        .map_err(Error::from)
}

fn json_body<T>(b: Result<Json<T>, JsonRejection>) -> Res<T> {
    b.map(|Json(v)| v).map_err(Error::from)
}

fn id(s: &str) -> Res<u64> {
    s.parse()
        .map_err(|_| Error::bad_request("the id must be a number"))
}

pub fn router(st: St) -> Router {
    Router::new()
        .route("/v1/notifications", get(list))
        .route("/v1/notifications/events", post(emit))
        .route("/v1/notifications/stream", get(changes))
        .route("/v1/notifications/ack-all", post(ack_all))
        .route("/v1/notifications/silence", post(silence))
        .route("/v1/notifications/silences", get(silences))
        .route(
            "/v1/notifications/silences/{id}",
            axum::routing::delete(unsilence),
        )
        .route(
            "/v1/notifications/targets",
            get(targets).post(target_create),
        )
        .route(
            "/v1/notifications/targets/{id}",
            get(target_get).put(target_put).delete(target_delete),
        )
        .route("/v1/notifications/targets/{id}/test", post(target_test))
        .route("/v1/notifications/rules", get(rules).post(rule_create))
        .route(
            "/v1/notifications/rules/{id}",
            get(rule_get).put(rule_put).delete(rule_delete),
        )
        .route("/v1/notifications/{id}/ack", post(ack))
        .with_state(st)
}

/// `?limit=&before=&severity=&category=&state=&acked=&key=&source=`; `severity` means
/// "at least".
#[derive(Deserialize)]
struct ListParams {
    limit: Option<usize>,
    before: Option<u64>,
    severity: Option<NotifySeverity>,
    category: Option<NotifyCategory>,
    state: Option<EventState>,
    acked: Option<bool>,
    key: Option<String>,
    source: Option<String>,
}

async fn list(State(st): State<St>, Query(p): Query<ListParams>) -> Res<Json<Vec<Notification>>> {
    let e = engine(&st)?;
    let q = ListQuery {
        limit: p.limit.unwrap_or(LIST_DEFAULT).clamp(1, LIST_MAX),
        before: p.before,
        min_severity: p.severity,
        category: p.category,
        state: p.state,
        acked: p.acked,
        key: p.key,
        source: p.source,
    };
    Ok(Json(blocking(&e, move |e| e.list(&q)).await?))
}

/// Internal: an event from rynas-web (hardware, logins). Stored at once, so the answer
/// tells whether it was new.
async fn emit(State(st): State<St>, body: Result<Json<NewEvent>, JsonRejection>) -> Res<Response> {
    let e = engine(&st)?;
    let ev = json_body(body)?;
    let n = blocking(&e, move |e| e.ingest(ev, false)).await?;
    Ok((
        StatusCode::ACCEPTED,
        Json(NotifyAccepted {
            id: n.map(|n| n.id),
        }),
    )
        .into_response())
}

/// Internal SSE: `notification` events (data `NotificationEvent`, serialized once),
/// `resync` after a lag.
async fn changes(State(st): State<St>) -> Res<Sse<impl Stream<Item = Result<Event, Infallible>>>> {
    let e = engine(&st)?;
    let rx = e.subscribe();
    let events = stream::unfold(rx, |mut rx| async move {
        let ev = match rx.recv().await {
            Ok(j) => Event::default().event("notification").data(&*j),
            Err(RecvError::Lagged(_)) => Event::default().event(RESYNC).data("{}"),
            Err(RecvError::Closed) => return None,
        };
        Some((Ok(ev), rx))
    });
    Ok(Sse::new(events).keep_alive(KeepAlive::new().interval(Duration::from_secs(15))))
}

async fn ack(State(st): State<St>, h: HeaderMap, Path(n): Path<String>) -> Res<Json<Notification>> {
    let (e, user, n) = (engine(&st)?, user(&h)?, id(&n)?);
    Ok(Json(blocking(&e, move |e| e.ack(n, &user)).await?))
}

async fn ack_all(State(st): State<St>, h: HeaderMap) -> Res<Json<AckAllResult>> {
    let (e, user) = (engine(&st)?, user(&h)?);
    let acked = blocking(&e, move |e| e.ack_all(&user)).await?;
    Ok(Json(AckAllResult { acked }))
}

async fn silence(
    State(st): State<St>,
    h: HeaderMap,
    body: Result<Json<SilenceRequest>, JsonRejection>,
) -> Res<Response> {
    let (e, user, req) = (engine(&st)?, user(&h)?, json_body(body)?);
    let s: Silence = blocking(&e, move |e| e.silence(&req, &user)).await?;
    Ok(created(
        "/api/v1/notifications/silences",
        &s.id.to_string(),
        s,
    ))
}

async fn silences(State(st): State<St>) -> Res<Json<Vec<Silence>>> {
    let e = engine(&st)?;
    Ok(Json(blocking(&e, |e| e.silences()).await?))
}

async fn unsilence(State(st): State<St>, Path(n): Path<String>) -> Res<StatusCode> {
    let (e, n) = (engine(&st)?, id(&n)?);
    blocking(&e, move |e| e.delete_silence(n)).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn targets(State(st): State<St>) -> Res<Json<Vec<NotifyTarget>>> {
    let e = engine(&st)?;
    Ok(Json(blocking(&e, |e| e.targets()).await?))
}

async fn target_create(
    State(st): State<St>,
    body: Result<Json<TargetRequest>, JsonRejection>,
) -> Res<Response> {
    let (e, req) = (engine(&st)?, json_body(body)?);
    let t = blocking(&e, move |e| e.create_target(&req)).await?;
    Ok(created(
        "/api/v1/notifications/targets",
        &t.id.to_string(),
        t,
    ))
}

async fn target_get(State(st): State<St>, Path(n): Path<String>) -> Res<Json<NotifyTarget>> {
    let (e, n) = (engine(&st)?, id(&n)?);
    Ok(Json(blocking(&e, move |e| e.target(n)).await?))
}

async fn target_put(
    State(st): State<St>,
    Path(n): Path<String>,
    body: Result<Json<TargetRequest>, JsonRejection>,
) -> Res<Json<NotifyTarget>> {
    let (e, n, req) = (engine(&st)?, id(&n)?, json_body(body)?);
    Ok(Json(blocking(&e, move |e| e.update_target(n, &req)).await?))
}

async fn target_delete(State(st): State<St>, Path(n): Path<String>) -> Res<StatusCode> {
    let (e, n) = (engine(&st)?, id(&n)?);
    blocking(&e, move |e| e.delete_target(n)).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Sends a test message (at most ~40 s: the channel timeouts) and reports the outcome.
async fn target_test(
    State(st): State<St>,
    h: HeaderMap,
    Path(n): Path<String>,
) -> Res<Json<TargetTestResult>> {
    let (e, user, n) = (engine(&st)?, user(&h)?, id(&n)?);
    Ok(Json(e.test_target(n, &user).await?))
}

async fn rules(State(st): State<St>) -> Res<Json<Vec<NotifyRule>>> {
    let e = engine(&st)?;
    Ok(Json(blocking(&e, |e| e.rules()).await?))
}

async fn rule_create(
    State(st): State<St>,
    body: Result<Json<NotifyRule>, JsonRejection>,
) -> Res<Response> {
    let (e, rule) = (engine(&st)?, json_body(body)?);
    let r = blocking(&e, move |e| e.create_rule(&rule)).await?;
    Ok(created("/api/v1/notifications/rules", &r.id.to_string(), r))
}

async fn rule_get(State(st): State<St>, Path(n): Path<String>) -> Res<Json<NotifyRule>> {
    let (e, n) = (engine(&st)?, id(&n)?);
    Ok(Json(blocking(&e, move |e| e.rule(n)).await?))
}

async fn rule_put(
    State(st): State<St>,
    Path(n): Path<String>,
    body: Result<Json<NotifyRule>, JsonRejection>,
) -> Res<Json<NotifyRule>> {
    let (e, n, rule) = (engine(&st)?, id(&n)?, json_body(body)?);
    Ok(Json(blocking(&e, move |e| e.update_rule(n, &rule)).await?))
}

async fn rule_delete(State(st): State<St>, Path(n): Path<String>) -> Res<StatusCode> {
    let (e, n) = (engine(&st)?, id(&n)?);
    blocking(&e, move |e| e.delete_rule(n)).await?;
    Ok(StatusCode::NO_CONTENT)
}

// ------------------------------------------------------------------- module forward socket

/// The router of `/run/rynas/notify.sock`, opened only when a hardware module provides an
/// `EventForward` (D-MODULE): `POST /v1/notify` with a body the module parses, `GET
/// /v1/health`.
pub fn socket_router(engine: Engine, parser: Arc<dyn rynas_module::EventForward>) -> Router {
    let max = parser.max_body();
    Router::new()
        .route("/v1/notify", post(forward))
        .route(
            "/v1/health",
            get(|| async {
                Json(rynas_auth::ipc::Health {
                    version: env!("CARGO_PKG_VERSION").into(),
                })
            }),
        )
        .layer(DefaultBodyLimit::max(max))
        .fallback(|| async { Error::not_found("no such endpoint") })
        .layer(axum::middleware::from_fn(crate::error::json_errors))
        .with_state((engine, parser))
}

type ForwardState = (Engine, Arc<dyn rynas_module::EventForward>);

async fn forward(State((e, f)): State<ForwardState>, h: HeaderMap, body: Bytes) -> Res<Response> {
    let ct = h.get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok());
    let (ev, force) = f.parse(ct, &body).map_err(Error::bad_request)?;
    let n = blocking(&e, move |e| e.ingest(ev, force)).await?;
    Ok((
        StatusCode::ACCEPTED,
        Json(NotifyAccepted {
            id: n.map(|n| n.id),
        }),
    )
        .into_response())
}

// ------------------------------------------------------------------- background sources

/// Task types that notify each of their runs themselves, per subject: the automatic update of
/// one stack tells `docker.auto_*` for that stack (`docker_auto::auto_event`). A `task:<type>`
/// condition shared by every stack would repeat its failure without the stack's name, and the
/// next stack's success would resolve another stack's failure.
const NOTIFIED_PER_SUBJECT: &[&str] = &["docker.auto-update", "apps.auto-update"];

/// Whether a finished task gets the generic `task:<type>` notification ([`task_event`]).
fn generic_task_notice(t: &rynas_api_types::TaskInfo) -> bool {
    // tasks started by scheduler units are notified by their run, with the task's own
    // policy (crate::scheduler::run_event)
    t.user != crate::scheduler::SCHEDULER_USER && !NOTIFIED_PER_SUBJECT.contains(&t.kind.as_str())
}

/// Finished tasks: a failure opens `task:<type>` (`config:apply` for configuration
/// applies; `task:<type>:<subject>` for a task about one thing), the next success of the same
/// type (and subject) resolves it. Tasks of user [`crate::scheduler::SCHEDULER_USER`] are left
/// to the scheduler's run notification, the types of [`NOTIFIED_PER_SUBJECT`] to their own; a
/// `task:<type>` of those that an older rynas left firing is resolved at start, quietly.
///
/// `firing`: the `task:` notifications still firing at start. An older rynas opened
/// `task:<type>` for every failure; a type whose tasks name their subject now opens
/// `task:<type>:<subject>`, so its old key would never close. It is resolved quietly: at start
/// when the failed task's record names a subject, else at the first run of that type that
/// names one ([`leftover_resolved`]).
pub fn spawn_task_watch(tasks: &rynas_tasks::TaskManager, notifier: Arc<dyn Notifier>, firing: Vec<Notification>) {
    for kind in NOTIFIED_PER_SUBJECT {
        let ev = rynas_notify::event::resolved(rynas_api_types::notify::NotifyCategory::Task, "task", format!("task:{kind}"), format!("Task {kind}: now notified for each stack"));
        let ev = rynas_notify::event::field(rynas_notify::event::code(ev, "task.per_stack"), "type", kind);
        notifier.emit(rynas_notify::event::quietly(ev));
    }
    let mut leftover = std::collections::HashSet::new();
    for n in &firing {
        let Some(kind) = n.key.strip_prefix("task:").filter(|k| !k.is_empty() && !k.contains(':')) else { continue };
        if NOTIFIED_PER_SUBJECT.contains(&kind) {
            continue;
        }
        if n.fields.get("task_id").and_then(|id| tasks.get(id)).is_some_and(|t| has_subject(&t)) {
            notifier.emit(per_subject_resolved(kind));
        } else {
            leftover.insert(kind.to_string());
        }
    }
    let mut rx = tasks.subscribe();
    tokio::spawn(async move {
        loop {
            match rx.recv().await {
                Ok(ev) if ev.kind == rynas_api_types::TaskEventKind::Finished => {
                    if let Some(n) = leftover_resolved(&mut leftover, &ev.task) {
                        notifier.emit(n);
                    }
                    if generic_task_notice(&ev.task)
                        && let Some(n) = task_event(&ev.task)
                    {
                        notifier.emit(n);
                    }
                }
                Ok(_) | Err(RecvError::Lagged(_)) => {}
                Err(RecvError::Closed) => return,
            }
        }
    });
}

/// The task names a subject (its notification key is `task:<type>:<subject>`).
fn has_subject(t: &rynas_api_types::TaskInfo) -> bool {
    t.subject.as_deref().is_some_and(|s| !s.trim().is_empty())
}

/// The quiet resolution of an old `task:<type>` whose type now notifies per subject.
fn per_subject_resolved(kind: &str) -> NewEvent {
    let ev = rynas_notify::event::resolved(NotifyCategory::Task, "task", format!("task:{kind}"), format!("Task {kind}: now notified for each item"));
    rynas_notify::event::quietly(rynas_notify::event::field(rynas_notify::event::code(ev, "task.per_subject"), "type", kind))
}

/// A finished task against the `task:<type>` keys an older rynas left firing (`leftover`,
/// types): a run of that type naming a subject shows the type notifies per subject now, so
/// the old key is resolved quietly; a run without one first takes the key over (its own
/// success or failure decides it from then on).
fn leftover_resolved(leftover: &mut std::collections::HashSet<String>, t: &rynas_api_types::TaskInfo) -> Option<NewEvent> {
    if !leftover.remove(&t.kind) || !has_subject(t) {
        return None;
    }
    Some(per_subject_resolved(&t.kind))
}

/// Every `interval`: disk verdicts, md arrays, btrfs device errors and volume usage from
/// the shared storage inventory (the same 5 s snapshot and single-flight lock as the
/// storage pages; nothing in it wakes a disk: SMART is only the cached on-demand reading,
/// md details and btrfs usage are skipped while a disk sleeps). `firing`: the `storage:`
/// notifications still firing at start: the watch takes up its own among them, so a disk,
/// array or volume that left while rynasd was down is resolved like one that leaves while
/// watched ([`StorageWatch::adopt_firing`]).
pub fn spawn_storage_watch(
    st: crate::server::DaemonState,
    notifier: Arc<dyn Notifier>,
    interval: Duration,
    modules: rynas_module::Modules,
    firing: Vec<Notification>,
) {
    tokio::spawn(async move {
        let mut watch = StorageWatch::default();
        watch.adopt_firing(&firing);
        // let the system settle after boot (arrays assembling, mounts)
        tokio::time::sleep(Duration::from_secs(60).min(interval)).await;
        let mut tick = tokio::time::interval(interval);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        // a disk that went or an array that changed is told at once (the kernel's storage
        // events, once the inventory was read again after them: never the one cached before
        // the change); the timer stays for what has no event (SMART verdicts, fill levels)
        let mut changes = Some(crate::server::inventory_refreshed());
        loop {
            tokio::select! {
                _ = tick.tick() => {}
                r = async { changes.as_mut().expect("guarded").recv().await }, if changes.is_some() => {
                    if matches!(r, Err(RecvError::Closed)) {
                        changes = None;
                    }
                }
            }
            match crate::server::inventory(&st).await {
                Ok(inv) => {
                    let health: Vec<_> = inv
                        .disks
                        .iter()
                        .map(|d| rynas_module::DiskHealth { name: d.name.clone(), serial: d.serial.clone(), verdict: d.health })
                        .collect();
                    modules.storage_update(&health);
                    // degraded btrfs mounts: a filesystem whole again keeps its record until a
                    // clean scrub, and says so (scrub needed) meanwhile
                    let mut fss = inv.filesystems.clone();
                    if let Some(path) = st.storage_ops.as_ref().and_then(|o| o.btrfs_guard.get())
                        && path.exists()
                    {
                        let all = fss.clone();
                        match rynas_storage::btrfs_repair::Guard::update(path, |g| {
                            g.settle(&all);
                            g.clone()
                        }) {
                            Ok(g) => g.annotate(&mut fss),
                            Err(e) => tracing::error!("{e}"),
                        }
                    }
                    for ev in watch.check(&inv.disks, &inv.arrays, &fss, &inv.flex) {
                        notifier.emit(ev);
                    }
                }
                Err(e) => tracing::warn!("storage check: {}", e.2),
            }
        }
    });
}

/// How often the arrays left inactive after boot are looked for (a glance at /proc/mdstat;
/// the inventory is read only when an array is inactive).
const DEGRADED_START_INTERVAL: Duration = Duration::from_secs(60);

/// Starts the arrays of rynas volumes that stayed inactive because a drive is missing, once
/// the boot has settled, then the volume group and the mount of the volume; tells the
/// administrators. The decisions and the reasons are in [`rynas_storage::recover`]. Never
/// under `--dry-system`, only for arrays seen inactive soon after boot, never while a storage
/// operation holds a disk or the volume (it may stop arrays on purpose): the start holds the
/// volume's reservation itself.
pub fn spawn_degraded_start(st: crate::server::DaemonState, notifier: Arc<dyn Notifier>) {
    use rynas_storage::host::SystemHost;
    use rynas_storage::recover::{self, Recovery};
    tokio::spawn(async move {
        let mut seen = Recovery::default();
        let mut tick = tokio::time::interval(DEGRADED_START_INTERVAL);
        loop {
            tick.tick().await;
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0);
            let uptime = recover::uptime_s(&SystemHost);
            // only what the boot left inactive (an array stopped later stays stopped)
            if seen.finished(uptime) {
                tracing::debug!("degraded start: past the boot window, no longer watching");
                return;
            }
            let mdstat = tokio::fs::read_to_string("/proc/mdstat").await.unwrap_or_default();
            if !mdstat.lines().any(|l| l.contains(" : inactive ")) {
                seen.due(Vec::new(), now, uptime);
                continue;
            }
            // a quick look first; the reservation below decides
            if st.storage_ops.as_ref().is_some_and(|o| o.storage_busy()) {
                continue;
            }
            let inv = match crate::server::inventory(&st).await {
                Ok(i) => i,
                Err(e) => {
                    tracing::warn!("degraded start: {}", e.2);
                    continue;
                }
            };
            // without the records nothing is known to be rynas's
            let Some(records) = inv.records.clone() else { continue };
            for v in seen.due(recover::startable(&inv, &records), now, uptime) {
                // the volume reserved for the start, checked in the same step: never while an
                // operation works on a disk or on this volume (it may stop arrays on purpose)
                let held = match &st.storage_ops {
                    Some(o) => match o.reserve_for_recovery(&v.label) {
                        Some(h) => Some(h),
                        None => continue,
                    },
                    // no write side: no operation can run
                    None => None,
                };
                // what was read before the reservation may be stale: read again under it
                st.storage.invalidate();
                let still = match crate::server::inventory(&st).await {
                    Ok(i) => i.records.as_ref().is_some_and(|r| recover::startable(&i, r).contains(&v)),
                    Err(_) => false,
                };
                if !still {
                    continue;
                }
                seen.forget(&v);
                let names = degraded_arrays(&v);
                tracing::warn!("volume {}: starting {} without the missing drives", v.label, names);
                let job = v.clone();
                let r = tokio::task::spawn_blocking(move || recover::start(&SystemHost, &job))
                    .await
                    .unwrap_or_else(|e| Err(e.to_string()));
                drop(held);
                st.storage.invalidate();
                notifier.emit(degraded_start_event(&v.label, &names, r));
            }
        }
    });
}

/// The arrays of a degraded start as the notification lists them: each with the drives it
/// started on (`md127 (raid1) on 1 of 2 drives`).
fn degraded_arrays(v: &rynas_storage::recover::VolumeStart) -> String {
    v.arrays
        .iter()
        .map(|a| format!("{} ({}) on {} of {} drives", a.array, a.level, a.present, a.raid_disks))
        .collect::<Vec<_>>()
        .join(", ")
}

fn degraded_start_event(volume: &str, arrays: &str, r: Result<bool, String>) -> rynas_api_types::notify::NewEvent {
    use rynas_api_types::notify::{NotifyCategory, NotifySeverity};
    use rynas_notify::event::{code, field, oneshot};
    let key = format!("storage:degraded-start:{volume}");
    let ev = match r {
        Ok(_) => {
            tracing::warn!("volume {volume} started degraded");
            let mut ev = oneshot(
                NotifyCategory::Storage,
                NotifySeverity::Warning,
                "storage",
                key,
                format!("Volume {volume} started degraded"),
            );
            ev.body = format!(
                "Started degraded: {arrays}. They stayed inactive after boot because a drive is missing and were started on the drives present so that the volume is available. If the missing drive had dropped out earlier and came back later, the drives present may hold older data than it. Reconnect or replace the missing drive to restore redundancy: it is rebuilt from the drives present."
            );
            code(ev, "storage.volume_started_degraded")
        }
        Err(e) => {
            tracing::error!("volume {volume}: degraded start failed: {e}");
            let mut ev = oneshot(
                NotifyCategory::Storage,
                NotifySeverity::Error,
                "storage",
                key,
                format!("Volume {volume} could not be started"),
            );
            ev.body = format!("{arrays} stayed inactive after boot because a drive is missing, and starting them without it failed: {e}");
            field(code(ev, "storage.volume_start_failed"), "error", e)
        }
    };
    field(field(ev, "volume", volume), "arrays", arrays)
}

/// Configured btrfs volumes (`/etc/fstab`, `/<label>`) that are not mounted now, from the
/// files alone: the boot watcher reads the inventory only when there is one.
fn btrfs_volume_unmounted(fstab: &str, mountinfo: &str) -> bool {
    let mounted: Vec<String> = rynas_storage::mounts::parse_mountinfo(mountinfo).into_iter().map(|m| m.mountpoint).collect();
    rynas_storage::btrfs_repair::parse_fstab(fstab).iter().any(|e| {
        e.fstype == "btrfs"
            && e.mountpoint.strip_prefix('/').is_some_and(rynas_storage::plan::valid_label)
            && !mounted.contains(&e.mountpoint)
    })
}

/// Mounts degraded, once the boot has settled, the configured btrfs volumes that stayed
/// unmounted because a device is missing, when every chunk still has a copy (the kernel's
/// check of a degraded read-write mount) and the setting of the filesystem allows it; tells
/// the administrators either way. Same timing and reservation as the md arrays
/// ([`spawn_degraded_start`]), a record of each degraded mount against a split brain
/// ([`rynas_storage::btrfs_repair::Guard`]). Never under `--dry-system`.
pub fn spawn_btrfs_degraded_mount(st: crate::server::DaemonState, notifier: Arc<dyn Notifier>) {
    use rynas_storage::btrfs_repair::{self as br, Guard, Waiting};
    use rynas_storage::host::SystemHost;
    use rynas_storage::recover;
    tokio::spawn(async move {
        let mut waiting = Waiting::default();
        let mut told: std::collections::HashSet<String> = Default::default();
        let mut tick = tokio::time::interval(DEGRADED_START_INTERVAL);
        loop {
            tick.tick().await;
            let now = rynas_tasks::now_ms();
            let uptime = recover::uptime_s(&SystemHost);
            if waiting.finished(uptime) {
                tracing::debug!("btrfs degraded mount: past the boot window, no longer watching");
                return;
            }
            let fstab = tokio::fs::read_to_string("/etc/fstab").await.unwrap_or_default();
            if !btrfs_volume_unmounted(&fstab, &rynas_storage::mounts::host_mountinfo()) {
                waiting.due(Vec::new(), now, uptime);
                continue;
            }
            if st.storage_ops.as_ref().is_some_and(|o| o.storage_busy()) {
                continue;
            }
            let inv = match crate::server::inventory(&st).await {
                Ok(i) => i,
                Err(e) => {
                    tracing::warn!("btrfs degraded mount: {}", e.2);
                    continue;
                }
            };
            let manual = st
                .ops
                .as_ref()
                .and_then(|o| o.config.current(rynas_storage::domain::TUNING_KEY).ok())
                .and_then(|v| rynas_storage::domain::parse_tuning(v.as_ref()).ok())
                .map(|t| t.btrfs_manual)
                .unwrap_or_default();
            let guard_file = st.storage_ops.as_ref().and_then(|o| o.btrfs_guard.get().cloned());
            // an unreadable record stops every degraded mount: it may be the one that tells a
            // split brain
            let guard = match guard_file.as_deref().map(Guard::load).transpose() {
                Ok(g) => g.unwrap_or_default(),
                Err(e) => {
                    if told.insert(String::new()) {
                        tracing::error!("{e}");
                        notifier.emit(btrfs_guard_event(&e));
                    }
                    continue;
                }
            };
            let volumes = crate::storage_ops::btrfs::fstab_volumes(&inv, &fstab);
            let (ok, blocked) = br::candidates(&inv.filesystems, &manual, &guard, &volumes);
            for (c, why) in blocked {
                if why == rynas_api_types::storage::BtrfsBlocker::SplitBrain && told.insert(c.uuid.clone()) {
                    notifier.emit(btrfs_split_brain_event(&c.label));
                }
            }
            for c in waiting.due(ok, now, uptime) {
                let held = match &st.storage_ops {
                    Some(o) => match o.reserve_for_recovery(&c.label) {
                        Some(h) => Some(h),
                        None => continue,
                    },
                    None => None,
                };
                // read again under the reservation: still unmounted, same devices
                st.storage.invalidate();
                let still = match crate::server::inventory(&st).await {
                    Ok(i) => br::candidates(&i.filesystems, &manual, &guard, &volumes).0.contains(&c),
                    Err(_) => false,
                };
                if !still {
                    continue;
                }
                waiting.forget(&c.uuid);
                tracing::warn!("volume {}: mounting it degraded on {} of {} devices", c.label, c.present.len(), c.total);
                // recorded before the mount, put back when it failed and nothing is mounted
                let prev = match &guard_file {
                    Some(path) => match br::begin_record(path, &c, now) {
                        Ok(p) => Some(p),
                        Err(e) => {
                            tracing::error!("volume {}: degraded mount not done, the record failed: {e}", c.label);
                            drop(held);
                            continue;
                        }
                    },
                    None => None,
                };
                let systemd = std::path::Path::new("/run/systemd/system").exists();
                let job = c.clone();
                let suffix = format!("{}-{now}", &c.uuid[..8.min(c.uuid.len())]);
                let r = tokio::task::spawn_blocking(move || br::mount_now(&SystemHost, &job, systemd, &suffix))
                    .await
                    .unwrap_or_else(|e| Err(e.to_string()));
                if r.is_err()
                    && let (Some(path), Some(prev)) = (&guard_file, prev)
                {
                    let mounted = br::mounted_at(&rynas_storage::mounts::host_mountinfo(), &c.mountpoint);
                    if let Err(e) = br::undo_record(path, &c, prev, mounted) {
                        tracing::error!("volume {}: the record of the failed degraded mount stays: {e}", c.label);
                    }
                }
                drop(held);
                st.storage.invalidate();
                notifier.emit(btrfs_degraded_mount_event(&c, r));
            }
        }
    });
}

fn btrfs_degraded_mount_event(c: &rynas_storage::btrfs_repair::MountCandidate, r: Result<(), String>) -> NewEvent {
    use rynas_notify::event::{code, field, oneshot};
    let volume = c.label.as_str();
    let (present, total) = (c.present.len().to_string(), c.total.to_string());
    let key = format!("storage:btrfs-degraded-mount:{volume}");
    let ev = match r {
        Ok(()) => {
            tracing::warn!("volume {volume} mounted degraded");
            let mut ev = oneshot(NotifyCategory::Storage, NotifySeverity::Warning, "storage", key, format!("Volume {volume} mounted degraded"));
            ev.body = format!(
                "Volume {volume} stayed unmounted after boot because devices are missing, so it was mounted degraded on the {present} of its {total} devices present: every chunk still has a copy there. Until the missing device is replaced or removed (Storage, the volume's page), a further lost device may cost data, and new data may be written with less redundancy; the repair converts it back."
            );
            code(ev, "storage.btrfs_mounted_degraded")
        }
        Err(e) => {
            tracing::error!("volume {volume}: degraded mount failed: {e}");
            let mut ev = oneshot(NotifyCategory::Storage, NotifySeverity::Error, "storage", key, format!("Volume {volume} could not be mounted degraded"));
            let devices = rynas_api_types::notify::english_plural(c.present.len() as u64, "device", "devices");
            ev.body = format!(
                "Volume {volume} stayed unmounted after boot because devices are missing, and mounting it degraded on the {present} {devices} present failed: {e}. The kernel refuses a degraded mount when a chunk has no complete copy left: reconnect the missing devices."
            );
            field(code(ev, "storage.btrfs_mount_failed"), "error", e)
        }
    };
    field(field(field(ev, "volume", volume), "present", present), "total", total)
}

fn btrfs_split_brain_event(volume: &str) -> NewEvent {
    use rynas_notify::event::{code, field, oneshot};
    let mut ev = oneshot(
        NotifyCategory::Storage,
        NotifySeverity::Error,
        "storage",
        format!("storage:btrfs-split-brain:{volume}"),
        format!("Volume {volume} not mounted: its devices may hold older data"),
    );
    ev.body = format!(
        "The devices of volume {volume} present now were the missing ones when it was last mounted degraded: they may hold older data than the others, and mounting them degraded would let the two halves drift apart for good. Reconnect the devices of the last degraded mount. Only if they are lost for good, mount these by hand (see the documentation on degraded btrfs volumes)."
    );
    field(code(ev, "storage.btrfs_split_brain"), "volume", volume)
}

fn btrfs_guard_event(error: &str) -> NewEvent {
    use rynas_notify::event::{code, field, oneshot};
    let mut ev = oneshot(
        NotifyCategory::Storage,
        NotifySeverity::Error,
        "storage",
        "storage:btrfs-guard".to_string(),
        "Degraded btrfs mounts stopped: their record is unreadable".to_string(),
    );
    ev.body = format!(
        "No btrfs volume is mounted degraded after boot while the record of the past degraded mounts cannot be read: {error}. Check which devices hold the newest data before fixing or removing the file."
    );
    field(code(ev, "storage.btrfs_guard_unreadable"), "error", error)
}

/// Tells the administrators when regenerating the initramfs after a change of the arrays
/// failed or was rejected: the change itself is kept (never under `--dry-system`). The alert
/// ([`rynas_storage::domain::INITRAMFS_ALERT`]) is left by the storage domain's apply, which
/// runs only inside rynasd's own tasks (a configuration apply, a storage operation): it is
/// looked for once at start (one left before a restart) and after every task that ends,
/// never on a timer.
pub fn spawn_initramfs_alerts(notifier: Arc<dyn Notifier>, tasks: &rynas_tasks::TaskManager) {
    let mut rx = tasks.subscribe();
    tokio::spawn(async move {
        let mut look = true;
        loop {
            if look {
                let found = tokio::task::spawn_blocking(|| rynas_storage::domain::take_initramfs_alert(std::path::Path::new("/")))
                    .await
                    .ok()
                    .flatten();
                if let Some(a) = found {
                    notifier.emit(initramfs_event(&a));
                }
            }
            look = match rx.recv().await {
                Ok(ev) => ev.kind == rynas_api_types::TaskEventKind::Finished,
                // a missed end may be the one
                Err(RecvError::Lagged(_)) => true,
                Err(RecvError::Closed) => return,
            };
        }
    });
}

fn initramfs_event(a: &rynas_storage::domain::InitramfsAlert) -> NewEvent {
    use rynas_notify::event::{code, field, oneshot};
    use rynas_storage::domain::InitramfsAlertKind as K;
    let release = if a.release.is_empty() { "-" } else { a.release.as_str() };
    let d = &a.detail;
    let (severity, c, title, body) = match a.kind {
        K::Failed => (
            NotifySeverity::Warning,
            "storage.initramfs_refresh_failed",
            "Boot image not brought up to date".to_string(),
            format!(
                "Regenerating the initial boot image (initramfs) of kernel {release} after a change of the arrays failed: {d}. The change was kept and the volumes work; the boot image still lists the arrays from before, which matters only for an array needed before the system starts. Run update-initramfs -u from a root shell."
            ),
        ),
        K::Rejected => (
            NotifySeverity::Warning,
            "storage.initramfs_refresh_rejected",
            "Boot image not updated: the new one was unusable".to_string(),
            format!(
                "The regenerated initial boot image (initramfs) of kernel {release} was unusable ({d}), so the previous one was put back and the NAS still starts. The change was kept; the boot image still lists the arrays from before. Run update-initramfs -u -k {release} from a root shell and check the result."
            ),
        ),
        K::NotRestored => (
            NotifySeverity::Error,
            "storage.initramfs_restore_failed",
            "The NAS may not start: its boot image is unusable".to_string(),
            format!(
                "The regenerated initial boot image (initramfs) of kernel {release} is unusable and the previous one could not be put back: {d}. Fix it from a root shell before restarting the NAS."
            ),
        ),
    };
    match a.kind {
        K::NotRestored => tracing::error!("initramfs of {release}: {d}"),
        _ => tracing::warn!("initramfs of {release}: {d}"),
    }
    let mut ev = oneshot(NotifyCategory::Storage, severity, "storage", format!("storage:initramfs:{release}"), title);
    ev.body = body;
    field(field(code(ev, c), "release", release), "detail", d.as_str())
}

#[cfg(test)]
mod tests {
    use super::*;
    use rynas_storage::domain::{InitramfsAlert, InitramfsAlertKind};
    use rynas_storage::recover::{Runnable, VolumeStart};

    fn fields(ev: &NewEvent) -> String {
        serde_json::to_string(ev).unwrap()
    }

    /// An old `task:<type>` left firing closes quietly at the first run of its type that names
    /// a subject; a run without one takes the key over, and nothing else is touched.
    #[test]
    fn old_task_keys_of_types_now_per_subject_close_quietly() {
        let task = |kind: &str, subject: Option<&str>| rynas_api_types::TaskInfo {
            kind: kind.into(),
            subject: subject.map(str::to_string),
            ..Default::default()
        };
        let mut left: std::collections::HashSet<String> = ["replication.run", "updates.check"].into_iter().map(String::from).collect();
        // another type: nothing
        assert!(leftover_resolved(&mut left, &task("scrub", Some("vol1"))).is_none());
        let ev = leftover_resolved(&mut left, &task("replication.run", Some("job/target"))).unwrap();
        assert_eq!((ev.key.as_deref(), ev.state, ev.quiet), (Some("task:replication.run"), EventState::Resolved, true));
        assert!(leftover_resolved(&mut left, &task("replication.run", Some("job/target"))).is_none(), "once");
        // a run without a subject: its own key from now on, never closed behind its back
        assert!(leftover_resolved(&mut left, &task("updates.check", None)).is_none());
        assert!(leftover_resolved(&mut left, &task("updates.check", Some("x"))).is_none());
        assert!(left.is_empty());
    }

    /// The notification says on how many of how many drives each array started.
    #[test]
    fn degraded_start_says_on_how_many_drives() {
        let a = |name: &str, level: &str, present: u32, raid_disks: u32| Runnable {
            array: name.into(),
            path: format!("/dev/{name}"),
            uuid: "AA:01".into(),
            level: level.into(),
            present,
            raid_disks,
            members: Vec::new(),
        };
        let v = VolumeStart {
            label: "vol2".into(),
            arrays: vec![a("md126", "raid1", 1, 2), a("md127", "raid5", 2, 3)],
            vg: Some("rynas_vol2".into()),
            mount_unit: None,
        };
        let names = degraded_arrays(&v);
        assert_eq!(names, "md126 (raid1) on 1 of 2 drives, md127 (raid5) on 2 of 3 drives");
        let ev = degraded_start_event("vol2", &names, Ok(true));
        assert_eq!(ev.title, "Volume vol2 started degraded");
        assert!(ev.body.starts_with("Started degraded: md126 (raid1) on 1 of 2 drives"), "{}", ev.body);
        assert!(ev.body.contains("older data"), "{}", ev.body);
        assert!(fields(&ev).contains("storage.volume_started_degraded"));
    }

    /// The boot watcher looks at the inventory only while a configured btrfs volume is not
    /// mounted; its notifications say on how many devices and why.
    #[test]
    fn btrfs_degraded_mount_after_boot() {
        let fstab = "UUID=1 / btrfs defaults 0 0\nUUID=2 /photos btrfs noatime,nofail 0 0\nUUID=3 /mnt/x btrfs nofail 0 0\n";
        let mi = |mp: &str| format!("30 1 0:30 / {mp} rw,noatime - btrfs /dev/sdb1 rw\n");
        assert!(btrfs_volume_unmounted(fstab, &mi("/")));
        assert!(!btrfs_volume_unmounted(fstab, &mi("/photos")));
        assert!(!btrfs_volume_unmounted("UUID=3 /mnt/x btrfs nofail 0 0\n", ""));
        let c = rynas_storage::btrfs_repair::MountCandidate {
            uuid: "u".into(),
            label: "photos".into(),
            mountpoint: "/photos".into(),
            options: Vec::new(),
            present: vec![rynas_api_types::storage::BtrfsMember { devid: 1, path: "/dev/sdb1".into(), generation: 9 }],
            total: 2,
        };
        let ev = btrfs_degraded_mount_event(&c, Ok(()));
        assert_eq!(ev.severity, NotifySeverity::Warning);
        assert_eq!(ev.title, "Volume photos mounted degraded");
        assert!(ev.body.contains("on the 1 of its 2 devices"), "{}", ev.body);
        let j = fields(&ev);
        assert!(j.contains("storage.btrfs_mounted_degraded") && j.contains("\"present\":\"1\""), "{j}");
        let ev = btrfs_degraded_mount_event(&c, Err("wrong fs type".into()));
        assert_eq!(ev.severity, NotifySeverity::Error);
        assert!(fields(&ev).contains("storage.btrfs_mount_failed"));
        assert!(ev.body.contains("wrong fs type"));
        let ev = btrfs_split_brain_event("photos");
        assert!(fields(&ev).contains("storage.btrfs_split_brain"));
    }

    /// An automatic update of a stack is notified for that stack alone, never also as a
    /// `task:<type>` failure shared by every stack.
    #[test]
    fn per_stack_tasks_get_no_generic_notice() {
        let task = |kind: &str, user: &str| rynas_api_types::TaskInfo { kind: kind.into(), user: user.into(), ..Default::default() };
        assert!(!generic_task_notice(&task("apps.auto-update", "rynas")));
        assert!(!generic_task_notice(&task("docker.auto-update", "rynas")));
        assert!(!generic_task_notice(&task("config.apply", crate::scheduler::SCHEDULER_USER)));
        assert!(generic_task_notice(&task("config.apply", "admin")));
        assert!(generic_task_notice(&task("apps.update", "admin")));
    }

    /// Each outcome of an initramfs refresh has its code; only an initramfs left unusable
    /// is an error.
    #[test]
    fn initramfs_alerts_become_notifications() {
        let alert = |kind| InitramfsAlert { kind, release: "6.12.10-amd64".into(), detail: "no kernel modules".into() };
        let ev = initramfs_event(&alert(InitramfsAlertKind::Rejected));
        assert_eq!(ev.severity, NotifySeverity::Warning);
        let j = fields(&ev);
        assert!(j.contains("storage.initramfs_refresh_rejected"), "{j}");
        assert!(j.contains("6.12.10-amd64") && j.contains("no kernel modules"), "{j}");
        let ev = initramfs_event(&alert(InitramfsAlertKind::Failed));
        assert!(fields(&ev).contains("storage.initramfs_refresh_failed"));
        let ev = initramfs_event(&alert(InitramfsAlertKind::NotRestored));
        assert_eq!(ev.severity, NotifySeverity::Error);
        assert!(fields(&ev).contains("storage.initramfs_restore_failed"));
        let ev = initramfs_event(&InitramfsAlert { kind: InitramfsAlertKind::Failed, release: String::new(), detail: "x".into() });
        assert!(ev.body.contains("of kernel -"), "{}", ev.body);
    }
}
