//! Alerts (V5, `docs/surveillance/v5-work-packages.md` package A; design in
//! `docs/surveillance/01-architecture.md` §11–§12): rules evaluated on every camera event,
//! snoozes, the history with its snapshots, the feed rynasd reads (`internal/feed`), the
//! per-day/week counts, the default rule made with the first camera.
//!
//! **Owner: work package A.** The signatures below are the frozen contract the integrator
//! wires (`server::Ctx::alerts`, `pipeline::Pipeline::event`, `main.rs`, `api::routes`) and
//! package M (MQTT) uses ([`Alerts::subscribe`], [`Alerts::snapshot`]).

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};

use axum::Router;
use axum::response::Response;
use rusqlite::Connection;
use rynas_api_types::surveillance::internal::AlertNotice;
use rynas_api_types::surveillance::{AlertProblem, AlertRecord, AlertRule, AlertState, EventDriver, EventKind};
use tokio::sync::broadcast;

use crate::camera::rights;
use crate::drivers::{NormalizedEvent, now_ms};
use crate::server::{Ctx, with_db};

mod api;
pub mod counts;
pub mod eval;
mod feed;
pub mod recipients;
mod snap;
pub mod store;
#[cfg(test)]
mod tests;
pub mod watch;

use eval::{Decision, EvIn, Evaluator, Slot};

/// Bumped when the rules change, also outside the alerts' own routes ([`ensure_default_rule`]
/// in the camera's insert, [`cameras_gone`]): the evaluator reads them again at the next event.
static RULES_GEN: AtomicU64 = AtomicU64::new(1);

/// What other parts follow (MQTT): motion as it happens, alerts as they fire.
#[derive(Debug, Clone)]
pub enum Signal {
    /// A camera event of an enabled camera (every kind but video loss), as received; `held`:
    /// it lasts until its end is reported (`pipeline::held`), else until the quiet timeout.
    Motion { camera: u64, kind: EventKind, active: bool, held: bool, at_ms: u64 },
    /// An alert fired (after its snapshot was taken or given up on).
    Alert(Arc<AlertRecord>),
}

/// The alerts' state.
pub struct Alerts {
    bus: broadcast::Sender<Signal>,
    /// `<state>/alerts`: the snapshots, `<id>.jpg`.
    dir: OnceLock<PathBuf>,
    /// Set by [`Alerts::attach`]: events before it are ignored.
    ctx: OnceLock<Ctx>,
    /// The rules as the evaluator uses them, with the [`RULES_GEN`] they were read at.
    rules: RwLock<(u64, Arc<Vec<AlertRule>>)>,
    eval: Mutex<Evaluator>,
    feed: feed::Feed,
    snaps: snap::Snaps,
    /// Alerts written as pending whose snapshot is being taken: they reach the feed live.
    inflight: Mutex<HashSet<u64>>,
    /// Ends the camera problems' watch ([`watch`]).
    watch_stop: tokio::sync::watch::Sender<bool>,
}

impl Default for Alerts {
    fn default() -> Self {
        Self {
            bus: broadcast::channel(256).0,
            dir: OnceLock::new(),
            ctx: OnceLock::new(),
            rules: RwLock::new((0, Arc::default())),
            eval: Mutex::default(),
            feed: feed::Feed::default(),
            snaps: snap::Snaps::default(),
            inflight: Mutex::default(),
            watch_stop: tokio::sync::watch::channel(false).0,
        }
    }
}

impl std::fmt::Debug for Alerts {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Alerts").field("attached", &self.ctx.get().is_some()).finish_non_exhaustive()
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Local weekday (0 Monday) and minute of `t_ms` in the NAS's zone.
fn local(t_ms: u64) -> (u8, u16) {
    jiff::Timestamp::from_millisecond(t_ms as i64)
        .map(|t| t.to_zoned(crate::timeline::nas_zone()))
        .map_or((0, 0), |z| (counts::weekday_index(z.weekday()), (z.hour() as u16) * 60 + z.minute() as u16))
}

impl Alerts {
    /// The folder of the snapshots (`<state>/alerts`), before [`Alerts::attach`].
    pub fn set_dir(&self, dir: PathBuf) {
        let _ = self.dir.set(dir);
    }

    /// Connects it to the index, the cameras, the access list and the drivers (once, at the
    /// daemon's start, after `camera::init`).
    pub fn attach(&self, ctx: &Ctx) {
        {
            let c = ctx.db.lock().unwrap_or_else(|e| e.into_inner());
            // an index made before the camera problems: their default rule, once
            if !ctx.registry.list().is_empty()
                && let Err(e) = store::ensure_default(&c, now_ms(), false).map(|made| made.then(|| RULES_GEN.fetch_add(1, Ordering::SeqCst)))
            {
                tracing::error!("alert rules: {e}");
            }
            // cameras deleted by a version that left them in the rules
            if let Err(e) = cameras_gone(&c) {
                tracing::error!("alert rules: {e}");
            }
            let generation = RULES_GEN.load(Ordering::SeqCst);
            match store::rules(&c) {
                Ok(r) => *self.rules.write().unwrap_or_else(|e| e.into_inner()) = (generation, Arc::new(r)),
                Err(e) => tracing::error!("alert rules: {e}"),
            }
        }
        if self.ctx.set(ctx.clone()).is_ok()
            && let Ok(rt) = tokio::runtime::Handle::try_current()
        {
            rt.spawn(watch_problems(ctx.clone(), self.watch_stop.subscribe()));
        }
    }

    /// A camera event (from `Pipeline::event`, on the runtime): rules evaluated at once, the
    /// alert's work spawned. Never blocks, never fails.
    pub fn on_event(&self, camera: u64, driver: EventDriver, ev: &NormalizedEvent) {
        let Some(ctx) = self.ctx.get() else { return };
        // a disabled camera's events (walk tests) alert nobody
        if !ctx.registry.get(camera).is_some_and(|e| e.camera.enabled) || ev.kind == EventKind::VideoLoss {
            return;
        }
        let held = crate::pipeline::held(driver, ev);
        let _ = self.bus.send(Signal::Motion { camera, kind: ev.kind, active: ev.active, held, at_ms: ev.received_at_ms });
        let repeat = !ev.pulse && lock(&self.eval).repeated(camera, ev.kind, ev.active, held, ev.received_at_ms);
        if !ev.active {
            return;
        }
        let rules = self.rules_now(ctx);
        let (weekday, minute) = local(ev.received_at_ms);
        let input = EvIn { camera, kind: ev.kind, active: ev.active, repeat, at_ms: ev.received_at_ms, weekday, minute };
        let decisions = lock(&self.eval).evaluate(&rules, &input);
        let Ok(rt) = tokio::runtime::Handle::try_current() else { return };
        for d in decisions {
            if let Decision::Fire { rule, slot, flush } = d {
                if let Some(old) = flush {
                    rt.spawn(write_suppressed(ctx.clone(), old));
                }
                let what = What { camera, kind: ev.kind, at_ms: ev.received_at_ms, problem: None };
                rt.spawn(fire(ctx.clone(), *rule, slot, what));
            }
        }
    }

    /// Motion and alerts from now on.
    pub fn subscribe(&self) -> broadcast::Receiver<Signal> {
        self.bus.subscribe()
    }

    /// A snapshot of `camera` now (the camera's own, else the prebuffer's last key frame),
    /// shared by callers within 5 s; `None` when none could be taken within 1.5 s.
    pub async fn snapshot(&self, camera: u64) -> Option<Arc<Vec<u8>>> {
        let ctx = self.ctx.get()?;
        self.snaps.get(ctx, camera).await
    }

    /// The daemon stops: the feed ends (with its last line, `bye`), folded events not
    /// written yet are.
    pub async fn shutdown(&self) {
        self.feed.stop();
        self.watch_stop.send_replace(true);
        let Some(ctx) = self.ctx.get() else { return };
        let dirty = lock(&self.eval).dirty();
        for s in dirty {
            write_suppressed(ctx.clone(), s).await;
        }
    }

    /// The rules, read again when one was made elsewhere.
    fn rules_now(&self, ctx: &Ctx) -> Arc<Vec<AlertRule>> {
        let generation = RULES_GEN.load(Ordering::SeqCst);
        {
            let r = self.rules.read().unwrap_or_else(|e| e.into_inner());
            if r.0 == generation {
                return r.1.clone();
            }
        }
        // once after the first camera made the default rule: a short read
        match store::rules(&ctx.db.lock().unwrap_or_else(|e| e.into_inner())) {
            Ok(r) => {
                let r = Arc::new(r);
                *self.rules.write().unwrap_or_else(|e| e.into_inner()) = (generation, r.clone());
                r
            }
            Err(e) => {
                tracing::error!("alert rules: {e}");
                self.rules.read().unwrap_or_else(|e| e.into_inner()).1.clone()
            }
        }
    }

    /// The rules after a change through the routes, read after [`next_generation`] gave
    /// `generation`; `changed`: its windows start again.
    pub(crate) fn set_rules(&self, generation: u64, rules: Vec<AlertRule>, changed: Option<u64>) {
        *self.rules.write().unwrap_or_else(|e| e.into_inner()) = (generation, Arc::new(rules));
        if let Some(id) = changed {
            lock(&self.eval).forget_rule(id);
        }
    }

    /// Events folded into alert `id` so far (RAM; 0 when it is not the last of its rule and
    /// camera).
    pub(crate) fn suppressed_of(&self, id: u64) -> u32 {
        lock(&self.eval).slot_of(id).map_or(0, |s| s.suppressed())
    }

    pub(crate) fn inflight(&self) -> HashSet<u64> {
        lock(&self.inflight).clone()
    }

    pub(crate) fn feed_connected(&self) -> bool {
        self.feed.connected()
    }

    pub(crate) fn feed_push(&self, n: AlertNotice) -> bool {
        self.feed.push(n)
    }

    pub(crate) fn feed_connect(&self, ctx: Ctx) -> Response {
        self.feed.connect(ctx)
    }

    /// Where alert `id`'s snapshot is kept.
    pub(crate) fn snapshot_path(&self, id: u64) -> Option<PathBuf> {
        self.dir.get().map(|d| d.join(format!("{id}.jpg")))
    }
}

/// Writes the events folded into an alert.
async fn write_suppressed(ctx: Ctx, slot: Arc<Slot>) {
    let Some(id) = slot.id() else { return };
    let n = slot.suppressed();
    if with_db(&ctx, move |c| store::set_suppressed(c, id, n)).await.is_ok() {
        slot.written(n);
    }
}

/// Keeps a snapshot (folder 0700, file 0600).
fn keep_snapshot(path: &std::path::Path, jpeg: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
    if let Some(dir) = path.parent() {
        std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
    }
    let tmp = path.with_extension("tmp");
    let mut f = std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&tmp)?;
    f.write_all(jpeg)?;
    drop(f);
    std::fs::rename(&tmp, path)
}

/// What fired an alert: a camera event (`problem` `None`), or a camera problem (`at_ms` when
/// its episode started).
struct What {
    camera: u64,
    kind: EventKind,
    at_ms: u64,
    problem: Option<AlertProblem>,
}

/// An alert fired: its row (with recipients and state), its snapshot, the signal, the feed.
async fn fire(ctx: Ctx, rule: AlertRule, slot: Arc<Slot>, what: What) {
    let me = ctx.alerts.clone();
    let What { camera, kind, problem, .. } = what;
    let Some(e) = ctx.registry.get(camera) else { return };
    // a problem's alert is dated now and opens the timeline where its episode started
    let (at_ms, start_ms) = match problem {
        None => (what.at_ms, what.at_ms.saturating_sub(u64::from(e.camera.effective.pre_s) * 1000)),
        Some(_) => (now_ms(), what.at_ms),
    };
    let (users, grants, access) = (ctx.access.users(), ctx.registry.grants(), ctx.access.clone());
    let now = now_ms();
    let name = e.camera.name.clone();
    let me2 = me.clone();
    let made = with_db(&ctx, move |c| {
        let snoozes = store::snoozes(c, now)?;
        let rights_of = |u: &str| rights::rights(&access, &grants, u, camera);
        let r = &rule.rule;
        let routing = recipients::route(&r.audience, r.push, r.notify, &users, &rights_of, &snoozes, camera, now);
        let rec = AlertRecord { rule_id: Some(rule.id), rule: r.name.clone(), camera_id: camera, camera: name, kind, at_ms, start_ms, state: routing.state, problem, ..Default::default() };
        let row = store::Row { rec, recipients: routing.recipients, push: r.push, notify: r.notify };
        let (id, pruned) = store::insert_alert(c, &row, now)?;
        // under the index's lock: a feed reading the pending ones now sees it in flight
        if row.rec.state == AlertState::Pending {
            lock(&me2.inflight).insert(id);
        }
        Ok((id, pruned, row))
    })
    .await;
    let Ok((id, pruned, mut row)) = made else { return };
    slot.set_id(id);
    row.rec.id = id;
    row.rec.link = store::link(camera, start_ms);
    let pending = row.rec.state == AlertState::Pending;
    tracing::info!("alert {id}: camera {camera}, rule {} ({:?}, {} recipients)", row.rec.rule_id.unwrap_or(0), row.rec.state, row.recipients.len());
    if !pruned.is_empty() {
        let paths: Vec<PathBuf> = pruned.iter().filter_map(|p| me.snapshot_path(*p)).collect();
        tokio::task::spawn_blocking(move || {
            for p in paths {
                let _ = std::fs::remove_file(p);
            }
        });
    }
    // an unreachable camera has no picture to give (a stale prebuffer frame would mislead)
    let picture = matches!(problem, None | Some(AlertProblem::Online));
    if picture && let (Some(jpeg), Some(path)) = (me.snapshot(camera).await, me.snapshot_path(id)) {
        let kept = tokio::task::spawn_blocking(move || keep_snapshot(&path, &jpeg)).await;
        match kept {
            Ok(Ok(())) => {
                if with_db(&ctx, move |c| store::set_snapshot(c, id)).await.is_ok() {
                    row.rec.snapshot = true;
                }
            }
            Ok(Err(e)) => tracing::warn!("alert {id}: the snapshot could not be kept: {e}"),
            Err(_) => {}
        }
    }
    let suppressed = slot.suppressed();
    row.rec.suppressed = suppressed;
    row.rec.recipients = row.recipients.len() as u32;
    let _ = me.bus.send(Signal::Alert(Arc::new(row.rec.clone())));
    if pending {
        // not taken now (no reader): pending, sent when rynasd connects within 10 minutes
        me.feed.push(feed::notice(&row, suppressed));
        lock(&me.inflight).remove(&id);
    }
}

/// The camera problems' watch ([`watch`]): every [`watch::TICK`] while an enabled rule names
/// a problem or an episode is open, the enabled cameras' health in RAM; the index written only
/// when an alert fires or an episode that alerted ends.
async fn watch_problems(ctx: Ctx, mut stop: tokio::sync::watch::Receiver<bool>) {
    let saved = with_db(&ctx, store::problems).await.unwrap_or_default();
    let mut w = watch::Watch::restore(&saved);
    // the test bench's shorter timers shorten the tick too (`crate::restart::timers`)
    let every = crate::restart::timers().tick;
    let mut tick = tokio::time::interval_at(tokio::time::Instant::now() + every, every);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            _ = tick.tick() => {}
            r = stop.changed() => {
                if r.is_err() || *stop.borrow() {
                    return;
                }
                continue;
            }
        }
        // automatic camera restarts, on the same look at the cameras' health (RAM)
        crate::restart::tick(&ctx, now_ms()).await;
        let rules = ctx.alerts.rules_now(&ctx);
        if w.is_empty() && !rules.iter().any(|r| r.rule.enabled && !r.rule.problems.is_empty()) {
            continue;
        }
        let now = now_ms();
        let cams: Vec<watch::CamNow> = ctx
            .registry
            .list()
            .into_iter()
            .map(|e| {
                let id = e.camera.id;
                match e.camera.enabled.then(|| ctx.registry.health(id, now)).flatten() {
                    Some(h) => watch::CamNow::of(&h),
                    None => watch::CamNow { id, ..Default::default() },
                }
            })
            .collect();
        let (due, changed) = w.step(&rules, &cams, now);
        if changed {
            let json = w.saved_json();
            if with_db(&ctx, move |c| store::set_problems(c, &json)).await.is_err() {
                tracing::error!("alerts: the camera problems could not be saved");
            }
        }
        for d in due {
            tracing::info!("camera {}: {} (rule {})", d.camera, d.problem.as_str(), d.rule.id);
            let what = What { camera: d.camera, kind: EventKind::Other, at_ms: d.since_ms, problem: Some(d.problem) };
            tokio::spawn(fire(ctx.clone(), d.rule, Arc::new(Slot::default()), what));
        }
    }
}

impl Alerts {
    /// A camera problem that is its own episode (`crate::restart`: a restart, a restart that
    /// did not help): one alert per rule that names it, now; `since_ms` opens the timeline.
    pub(crate) fn problem(&self, camera: u64, problem: AlertProblem, since_ms: u64) {
        let Some(ctx) = self.ctx.get() else { return };
        let Ok(rt) = tokio::runtime::Handle::try_current() else { return };
        let rules = self.rules_now(ctx);
        for r in rules.iter().filter(|r| watch::applies(r, problem, camera)) {
            tracing::info!("camera {camera}: {} (rule {})", problem.as_str(), r.id);
            let what = What { camera, kind: EventKind::Other, at_ms: since_ms, problem: Some(problem) };
            rt.spawn(fire(ctx.clone(), r.clone(), Arc::new(Slot::default()), what));
        }
    }
}

/// The rules changed in the index: the number to read them under. Taken before the read, so
/// rules read before a later change never pass for the newest.
pub(crate) fn next_generation() -> u64 {
    RULES_GEN.fetch_add(1, Ordering::SeqCst) + 1
}

/// Cameras were deleted: the rules that named them no longer do, and one left without cameras
/// is switched off ([`store::drop_gone_cameras`]).
pub fn cameras_gone(c: &Connection) -> Result<(), String> {
    let changed = store::drop_gone_cameras(c)?;
    for r in &changed {
        let off = if r.rule.cameras.is_empty() { ", switched off: no camera left" } else { "" };
        tracing::info!("alert rule {} ({}): deleted cameras taken out{off}", r.id, r.rule.name);
    }
    if !changed.is_empty() {
        next_generation();
    }
    Ok(())
}

/// Makes the default rule ("motion on any camera → administrators' devices", cooldown
/// [`rynas_api_types::surveillance::ALERT_COOLDOWN_S`]) unless it was made once already (a
/// deleted default rule is not made again). Called in the transaction that inserts a camera.
pub fn ensure_default_rule(c: &Connection) -> Result<(), String> {
    if store::ensure_default(c, now_ms(), true)? {
        RULES_GEN.fetch_add(1, Ordering::SeqCst);
    }
    Ok(())
}

/// The user routes: `alerts/rules`, `alerts/snoozes`, `alerts/history`, `alerts/{id}/snapshot.jpg`,
/// `events/counts`.
pub fn routes() -> Router<Ctx> {
    api::routes()
}

/// The root-only routes (merged under `api::root_only`): `internal/feed`.
pub fn internal_routes() -> Router<Ctx> {
    api::internal_routes()
}
