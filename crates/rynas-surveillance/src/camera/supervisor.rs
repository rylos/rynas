//! The event-source supervisor: one task per wanted camera (enabled, or with a walk test
//! running), running the camera's [`EventSource`](crate::drivers::EventSource) and feeding its
//! events to the health tracker, the walk test and (V2) the state machine. It chooses the
//! driver from the user's choice and the camera's offer ([`pick`]), restarts the source when
//! the camera, its credentials or its choice change ([`Supervisor::start`] again: the old source
//! is told to stop and unsubscribes before the new one starts), and stops it when the camera is
//! disabled or deleted.
//!
//! **Owner: work package F.**
//!
//! Per camera: no credentials → `no_credentials`, the task ends (rynasd's delivery starts it
//! again); never probed (no offers) → a probe first ([`crate::probe::probe_with`]), kept in
//! the index, retried with back-off (1 s → 60 s) while nothing answers; then the picked
//! source runs until told to stop. A source that returns an error (what retrying cannot fix)
//! leaves the camera offline with that error until the next change; only "not offered" is
//! asked again every [`UNSUPPORTED_RETRY`] (a camera still booting answers it too). Events
//! lost since: the source's own `down_since_ms`, or the moment a connected source ended.
//!
//! The drivers come from [`crate::drivers::event_source`] and [`crate::drivers::probes`]
//! unless [`Supervisor::attach_with`] gave others (tests).

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use rusqlite::Connection;
use rynas_api_types::surveillance::{Camera, CameraAddress, CameraDriver, EventDriver, EventKind, EventSourceChoice, EventSourceOffer, ProbeResult};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;

use crate::camera::{Registry, store};
use crate::drivers::http::HttpClient;
use crate::drivers::{self, CameraProbe, CameraTarget, Credentials, DriverError, EventSink, EventSource, NormalizedEvent, SourceStatus, now_ms};
use crate::secrets::SecretStore;
use crate::server::Ctx;

/// Builds the event source of a driver.
pub type SourceFactory = Arc<dyn Fn(EventDriver) -> Option<Box<dyn EventSource>> + Send + Sync>;
/// Lists the probes in trial order.
pub type ProbeFactory = Arc<dyn Fn() -> Vec<Box<dyn CameraProbe>> + Send + Sync>;

/// Events waiting between a source and the supervisor (the source drops the oldest pulses
/// when it is full).
const EVENT_QUEUE: usize = 256;
/// Longest wait between probes of a camera that does not answer (doubling from 1 s, §4.1).
/// References (checked 2026-12-13): Home Assistant's ONVIF integration retries a failed
/// subscription after 60 s (`homeassistant/components/onvif/event_manager.py`,
/// `SUBSCRIPTION_RESTART_INTERVAL_ON_ERROR = 60`); Frigate restarts a dead camera stream every
/// `ffmpeg.retry_interval` (10 s default, `frigate/config/camera/ffmpeg.py`,
/// `frigate/video/ffmpeg.py`). Starting at 1 s reconnects fast after a blip; the 60 s cap
/// matches HA and keeps a camera that is off from being hammered (and its login lock-out).
const BACKOFF_MAX: Duration = Duration::from_secs(60);
/// How long a source the camera offered in its probe but now calls unsupported waits before it
/// is asked again: a camera whose web server is up before its API answers 404 for a moment
/// after a restart, and its events must come back without anybody touching it.
const UNSUPPORTED_RETRY: Duration = Duration::from_secs(5 * 60);
/// How long a restart waits for the old source to unsubscribe.
const STOP_WAIT: Duration = Duration::from_secs(10);
/// How long the daemon's stop waits for every source to unsubscribe and close its connections
/// ([`Supervisor::shutdown`]).
pub const SHUTDOWN_WAIT: Duration = Duration::from_secs(5);

/// What the camera tasks need (from the daemon's context).
#[derive(Clone)]
struct Deps {
    db: Arc<Mutex<Connection>>,
    registry: Arc<Registry>,
    secrets: Arc<SecretStore>,
    http: HttpClient,
    sources: SourceFactory,
    probes: ProbeFactory,
    /// Streams and recorders (V2): synced with every start and stop, fed the events.
    pipeline: Arc<crate::pipeline::Pipeline>,
}

struct Running {
    stop: watch::Sender<bool>,
    task: JoinHandle<()>,
    /// The task only waits [`UNSUPPORTED_RETRY`]: no source runs ([`Supervisor::ensure`]
    /// starts one at once).
    waiting: Arc<AtomicBool>,
}

/// The driver to run: the user's choice when the camera offers it, otherwise (and for `Auto`)
/// the first offer in D-SV-EVSRC priority order, push excluded unless chosen (D-SV-PUSH);
/// `None` when nothing fits.
///
/// The order follows mature integrations (checked 2026-12-13): Home Assistant's Reolink
/// integration tries the vendor's own push first, then ONVIF push, then ONVIF long polling
/// (PullPoint), and falls back to polling only when none delivers
/// (`homeassistant/components/reolink/host.py`: `_async_check_tcp_push` →
/// `_async_check_onvif` → `_async_check_onvif_long_poll` → "using fast polling instead");
/// HA's ONVIF integration prefers its webhook and keeps PullPoint as the fallback
/// (`homeassistant/components/onvif/event_manager.py`, `async_webhook_failed`). rynas puts
/// push behind PullPoint and off unless chosen (D-SV-PUSH: an inbound port and a camera change).
pub fn pick(choice: EventSourceChoice, offers: &[EventSourceOffer]) -> EventDriver {
    const ORDER: [EventDriver; 3] = [EventDriver::Isapi, EventDriver::OnvifPull, EventDriver::FoscamPoll];
    match choice {
        EventSourceChoice::None => return EventDriver::None,
        EventSourceChoice::Auto => {}
        chosen => {
            if let Some(o) = offers.iter().find(|o| o.driver.choice() == chosen) {
                return o.driver;
            }
        }
    }
    ORDER.into_iter().find(|d| offers.iter().any(|o| o.driver == *d)).unwrap_or(EventDriver::None)
}

/// The target a driver talks to for `c` (typed host and ports, pin, clock offset).
pub fn target_of(c: &Camera, credentials: Option<Credentials>) -> CameraTarget {
    CameraTarget { camera_id: Some(c.id), address: c.address.clone(), credentials, clock_offset_ms: c.clock_offset_ms, tls_pin: c.tls_pin.clone() }
}

/// The running sources, one task per camera.
#[derive(Default)]
pub struct Supervisor {
    deps: OnceLock<Deps>,
    running: Mutex<HashMap<u64, Running>>,
    /// The daemon is stopping ([`Supervisor::shutdown`]): nothing starts any more.
    closed: AtomicBool,
}

impl std::fmt::Debug for Supervisor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let n = self.running.lock().map(|r| r.values().filter(|r| !r.task.is_finished()).count()).unwrap_or(0);
        f.debug_struct("Supervisor").field("attached", &self.deps.get().is_some()).field("running", &n).finish()
    }
}

impl Supervisor {
    /// Connects the supervisor to the daemon's state with the real drivers (once; later calls
    /// change nothing). Until then [`Supervisor::start`] does nothing.
    pub fn attach(&self, ctx: &Ctx) {
        let sources: SourceFactory = Arc::new(drivers::event_source);
        let probes: ProbeFactory = Arc::new(drivers::probes);
        self.attach_with(ctx, sources, probes);
    }

    /// [`Supervisor::attach`] with other drivers (tests).
    pub fn attach_with(&self, ctx: &Ctx, sources: SourceFactory, probes: ProbeFactory) {
        ctx.pipeline.attach(ctx.registry.clone(), ctx.secrets.clone(), ctx.http.clone());
        ctx.registry.set_pipeline(ctx.pipeline.clone());
        let _ = self.deps.set(Deps { db: ctx.db.clone(), registry: ctx.registry.clone(), secrets: ctx.secrets.clone(), http: ctx.http.clone(), sources, probes, pipeline: ctx.pipeline.clone() });
    }

    /// The probes in trial order (the attached ones, else the real drivers).
    pub fn probes(&self) -> Vec<Box<dyn CameraProbe>> {
        match self.deps.get() {
            Some(d) => (d.probes)(),
            None => drivers::probes(),
        }
    }

    /// Starts (or restarts) camera `id`'s source: after a change of the camera, its
    /// credentials or the global event source. A camera not wanted (disabled, no walk test)
    /// is only stopped.
    pub fn start(&self, id: u64) {
        let Some(d) = self.deps.get() else { return };
        let Ok(rt) = tokio::runtime::Handle::try_current() else {
            tracing::warn!("camera {id}: no runtime to start its event source on");
            return;
        };
        let mut running = self.running.lock().unwrap_or_else(|e| e.into_inner());
        // under the lock [`Supervisor::shutdown`] sets it in: a start racing the stop either
        // runs before its drain (and is stopped by it) or sees it closed
        if self.closed.load(std::sync::atomic::Ordering::SeqCst) {
            return;
        }
        // the stream and the recorder follow the same changes (V2)
        d.pipeline.sync(id);
        let prev = running.remove(&id);
        if let Some(p) = &prev {
            let _ = p.stop.send(true);
        }
        if !d.registry.get(id).is_some_and(|e| e.wanted(now_ms())) {
            d.registry.update(id, |e| e.tracker.disabled());
            // kept, so a later start waits for its unsubscribe
            if let Some(p) = prev {
                running.insert(id, p);
            }
            return;
        }
        let (tx, rx) = watch::channel(false);
        let deps = d.clone();
        let waiting = Arc::new(AtomicBool::new(false));
        let w = waiting.clone();
        let task = rt.spawn(async move {
            if let Some(mut p) = prev
                && tokio::time::timeout(STOP_WAIT, &mut p.task).await.is_err()
            {
                tracing::warn!("camera {id}: the previous event source did not stop in time");
                // never two sources on one camera (every event would count twice)
                p.task.abort();
            }
            run_camera(deps, id, rx, &w).await;
        });
        running.insert(id, Running { stop: tx, task, waiting });
    }

    /// Starts camera `id`'s source unless it runs already (a walk test on a running camera
    /// keeps its subscription).
    pub fn ensure(&self, id: u64) {
        if !self.is_running(id) {
            self.start(id);
        }
    }

    /// Whether camera `id`'s source task runs, was not told to stop and does not only wait to
    /// ask an unsupported source again.
    pub fn is_running(&self, id: u64) -> bool {
        self.running.lock().unwrap_or_else(|e| e.into_inner()).get(&id).is_some_and(|r| !r.task.is_finished() && !*r.stop.borrow() && !r.waiting.load(Ordering::SeqCst))
    }

    /// Stops camera `id`'s source (it unsubscribes on its way out).
    pub fn stop(&self, id: u64) {
        if let Some(r) = self.running.lock().unwrap_or_else(|e| e.into_inner()).get(&id) {
            let _ = r.stop.send(true);
        }
        if let Some(d) = self.deps.get() {
            d.registry.update(id, |e| {
                if !e.wanted(now_ms()) {
                    e.tracker.disabled();
                }
            });
            // a camera still enabled keeps its stream and recorder (credentials removed: the
            // session reports it); a deleted one is stopped by `Pipeline::forget`
            if !d.registry.get(id).is_some_and(|e| e.camera.enabled) {
                d.pipeline.sync(id);
            }
        }
    }

    /// The daemon's stop (SIGTERM, idle exit): every source is told to stop, unsubscribes and
    /// drops its connections while the process still runs, waiting at most `wait`; nothing
    /// starts afterwards. Cameras with few HTTP connection slots (old Foscam firmware) then
    /// find them free when the next process starts, instead of held by a process still
    /// draining its own requests.
    pub async fn shutdown(&self, wait: Duration) {
        let tasks: Vec<(u64, JoinHandle<()>)> = {
            let mut running = self.running.lock().unwrap_or_else(|e| e.into_inner());
            // set under the lock [`Supervisor::start`] checks it under: no start slips in
            // between the flag and the drain
            self.closed.store(true, std::sync::atomic::Ordering::SeqCst);
            running
                .drain()
                .map(|(id, r)| {
                    let _ = r.stop.send(true);
                    (id, r.task)
                })
                .collect()
        };
        let deadline = tokio::time::Instant::now() + wait;
        for (id, mut task) in tasks {
            if tokio::time::timeout_at(deadline, &mut task).await.is_err() {
                tracing::warn!("camera {id}: its event source did not stop in {} s", wait.as_secs());
                task.abort();
            }
        }
    }

    /// Starts every wanted camera (the daemon's start).
    pub fn start_all(&self) {
        let Some(d) = self.deps.get() else { return };
        let now = now_ms();
        for e in d.registry.list().into_iter().filter(|e| e.wanted(now)) {
            self.start(e.camera.id);
        }
    }
}

/// Runs `f` on the index off the async threads.
async fn blocking<T: Send + 'static>(d: &Deps, f: impl FnOnce(&Connection) -> Result<T, String> + Send + 'static) -> Result<T, String> {
    let db = d.db.clone();
    tokio::task::spawn_blocking(move || f(&db.lock().unwrap_or_else(|e| e.into_inner()))).await.map_err(|e| e.to_string())?
}

/// Waits `d`, or less when told to stop; `false` when told to stop.
async fn pause(stop: &mut watch::Receiver<bool>, d: Duration) -> bool {
    tokio::select! {
        _ = tokio::time::sleep(d) => !*stop.borrow(),
        r = stop.changed() => r.is_ok() && !*stop.borrow(),
    }
}

/// Keeps what a probe of the camera at `at` read (index first, then the registry).
async fn keep_probe(d: &Deps, id: u64, at: CameraAddress, r: &ProbeResult) {
    let rr = r.clone();
    match blocking(d, move |c| store::keep_probed(c, id, &at, &rr)).await {
        Ok(Some(cam)) => {
            // the probe filled a missing RTSP port: the stream restarts on it
            let moved = d.registry.get(id).is_some_and(|e| e.camera.address != cam.address);
            d.registry.upsert(cam, Some(r.event_sources.clone()));
            d.registry.update(id, |e| e.tracker.set_findings(r.findings.clone(), now_ms()));
            if moved {
                d.pipeline.sync(id);
            }
        }
        Ok(None) => {}
        Err(e) => tracing::error!("camera {id}: keeping the probe: {e}"),
    }
}

/// Records the driver that runs (index, registry).
async fn keep_driver(d: &Deps, id: u64, driver: EventDriver) {
    if let Err(e) = blocking(d, move |c| store::set_driver(c, id, driver)).await {
        tracing::error!("camera {id}: keeping its event driver: {e}");
    }
    d.registry.update(id, |e| e.camera.event_driver = driver);
}

async fn run_camera(d: Deps, id: u64, mut stop: watch::Receiver<bool>, waiting: &AtomicBool) {
    let mut backoff = Duration::from_secs(1);
    // the source's last answer was `Unsupported`: it is asked again for ever, but said once
    let mut unsupported = false;
    loop {
        if *stop.borrow() {
            break;
        }
        let Some(e) = d.registry.get(id) else { return };
        if !e.wanted(now_ms()) {
            break;
        }
        let choice = e.camera.effective.event_source;
        if choice == EventSourceChoice::None {
            if e.camera.event_driver != EventDriver::None {
                keep_driver(&d, id, EventDriver::None).await;
            }
            d.registry.update(id, |e| e.tracker.without_events());
            return;
        }
        let Some(creds) = d.secrets.get(id) else {
            d.registry.update(id, |e| e.tracker.stopped(Some(DriverError::NoCredentials.to_api()), now_ms()));
            return;
        };
        let mut offers: Vec<EventSourceOffer> = e.offers.clone();
        if offers.is_empty() {
            let target = target_of(&e.camera, Some(creds.clone()));
            let probes = (d.probes)();
            let settings = e.camera.effective.clone();
            let r = tokio::select! {
                r = crate::probe::probe_with(&probes, &d.http, &target, None, &settings, e.camera.control) => r,
                _ = stop.changed() => break,
            };
            if r.drivers.is_empty() {
                // the control protocol's own error when it is known (probe::probe_with)
                let err = r.error.unwrap_or_else(|| DriverError::Unsupported("no protocol answered".into()).to_api());
                let over = if e.camera.control == CameraDriver::None { String::new() } else { format!(" over {:?}", e.camera.control) };
                tracing::info!("camera {id}: probe{over}: {} (again in {} s)", err.message, backoff.as_secs());
                d.registry.update(id, |e| e.tracker.stopped(Some(err), now_ms()));
                if !pause(&mut stop, backoff).await {
                    break;
                }
                backoff = (backoff * 2).min(BACKOFF_MAX);
                continue;
            }
            keep_probe(&d, id, target.address, &r).await;
            offers = r.event_sources;
            backoff = Duration::from_secs(1); // it answers again
        }
        let driver = pick(choice, &offers);
        if driver != e.camera.event_driver {
            keep_driver(&d, id, driver).await;
        }
        let Some(source) = (d.sources)(driver) else {
            let what = if driver == EventDriver::None { "no event source".to_string() } else { format!("the {driver:?} event source") };
            d.registry.update(id, |e| {
                e.tracker.start(driver);
                e.tracker.stopped(Some(DriverError::Unsupported(what).to_api()), now_ms());
            });
            return;
        };
        let camera = d.registry.get(id).map_or(e.camera, |e| e.camera);
        d.registry.update(id, |e| e.tracker.start(driver));
        let target = target_of(&camera, Some(creds));
        if !unsupported {
            tracing::info!("camera {id}: {driver:?} event source starting");
        }
        let result = run_source(&d, id, driver, source.as_ref(), &target, &mut stop).await;
        let stopped = *stop.borrow();
        match result {
            Ok(()) if stopped => break,
            Ok(()) => {
                // ended without being told: as a connection lost
                unsupported = false;
                d.registry.update(id, |e| e.tracker.stopped(None, now_ms()));
                if !pause(&mut stop, backoff).await {
                    break;
                }
                backoff = (backoff * 2).min(BACKOFF_MAX);
            }
            Err(err) => {
                let again = matches!(err, DriverError::Unsupported(_));
                if !(again && unsupported) {
                    tracing::warn!("camera {id}: {driver:?} event source stopped: {err}");
                }
                d.registry.update(id, |e| e.tracker.stopped(Some(err.to_api()), now_ms()));
                if !again {
                    return;
                }
                unsupported = true;
                waiting.store(true, Ordering::SeqCst);
                let go = pause(&mut stop, UNSUPPORTED_RETRY).await;
                waiting.store(false, Ordering::SeqCst);
                if !go {
                    break;
                }
            }
        }
    }
    // told to stop: a camera no longer wanted shows as off, one whose credentials were removed
    // says so (a restart's new task takes over otherwise)
    let creds = d.secrets.has(id);
    d.registry.update(id, |e| {
        if !e.wanted(now_ms()) {
            e.tracker.disabled();
        } else if !creds {
            e.tracker.stopped(Some(DriverError::NoCredentials.to_api()), now_ms());
        }
    });
}

/// Runs one source until it returns: its events and status into the registry; a stop request,
/// or the end of the walk test that alone wanted it, tells it to stop (it unsubscribes). What
/// it reported active and will not see end any more ends with it.
async fn run_source(d: &Deps, id: u64, driver: EventDriver, source: &dyn EventSource, target: &CameraTarget, stop: &mut watch::Receiver<bool>) -> Result<(), DriverError> {
    let (etx, mut erx) = mpsc::channel(EVENT_QUEUE);
    let (stx, mut srx) = watch::channel(SourceStatus::default());
    let sink = EventSink { events: etx, status: stx };
    let (ltx, lrx) = watch::channel(false);
    let run = source.run(target, &sink, lrx);
    tokio::pin!(run);
    // the kinds active until their end is reported (`pipeline::held`)
    let mut held: Vec<EventKind> = Vec::new();
    let mut take = |ev: NormalizedEvent| {
        if crate::pipeline::held(driver, &ev) {
            held.retain(|k| *k != ev.kind);
            if ev.active {
                held.push(ev.kind);
            }
        }
        d.registry.on_event(id, driver, &ev);
        // a disabled camera's walk test records nothing (the pipeline does not run it)
        d.pipeline.event(id, driver, &ev);
    };
    let result = loop {
        // a disabled camera runs only for its walk test
        let until = d.registry.get(id).and_then(|e| if e.camera.enabled { None } else { Some(e.walk.map_or(0, |w| if w.running { w.until_ms } else { 0 })) });
        let wait = Duration::from_millis(until.unwrap_or(0).saturating_sub(now_ms()));
        let stopping = *ltx.borrow();
        tokio::select! {
            r = &mut run => break r,
            Some(ev) = erx.recv() => take(ev),
            Ok(()) = srx.changed() => {
                let s = srx.borrow_and_update().clone();
                d.registry.update(id, |e| e.tracker.source_status(&s, now_ms()));
            }
            r = stop.changed(), if !stopping => {
                if r.is_err() || *stop.borrow() {
                    let _ = ltx.send(true);
                }
            }
            _ = tokio::time::sleep(wait), if until.is_some() && !stopping => {
                if !d.registry.get(id).is_some_and(|e| e.wanted(now_ms())) {
                    let _ = ltx.send(true);
                }
            }
        }
    };
    while let Ok(ev) = erx.try_recv() {
        take(ev);
    }
    // nobody reports these ends any more: the clip and MQTT would hold the motion for minutes.
    // Not into the registry: the camera sent nothing. A source started again reports what is
    // still active as a new start.
    for kind in held {
        let end = NormalizedEvent { camera: id, kind, active: false, topic: "source stopped".into(), raw: String::new(), received_at_ms: now_ms(), camera_time: None, pulse: false };
        d.pipeline.event(id, driver, &end);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn offer(d: EventDriver) -> EventSourceOffer {
        EventSourceOffer { driver: d, kinds: vec![] }
    }

    #[test]
    fn auto_takes_the_best_and_a_choice_wins_when_offered() {
        let abus = [offer(EventDriver::OnvifPull), offer(EventDriver::Isapi)];
        assert_eq!(pick(EventSourceChoice::Auto, &abus), EventDriver::Isapi);
        assert_eq!(pick(EventSourceChoice::OnvifPullpoint, &abus), EventDriver::OnvifPull);
        // a choice the camera does not offer falls back to auto
        assert_eq!(pick(EventSourceChoice::Polling, &abus), EventDriver::Isapi);
        let foscam = [offer(EventDriver::FoscamPoll), offer(EventDriver::OnvifPush)];
        assert_eq!(pick(EventSourceChoice::Auto, &foscam), EventDriver::FoscamPoll, "push never by auto");
        assert_eq!(pick(EventSourceChoice::Push, &foscam), EventDriver::OnvifPush);
        assert_eq!(pick(EventSourceChoice::Auto, &[]), EventDriver::None);
        assert_eq!(pick(EventSourceChoice::None, &abus), EventDriver::None);
    }

    async fn until(what: &str, mut ok: impl FnMut() -> bool) {
        for _ in 0..100 {
            if ok() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("timed out waiting for {what}");
    }

    #[tokio::test]
    async fn without_credentials_or_without_events_no_source_runs() {
        use rynas_api_types::surveillance::{CameraAddress, CameraErrorCode, CameraInput, CameraState};
        let dir = tempfile::tempdir().unwrap();
        let ctx = Ctx::new(crate::db::open(&dir.path().join(crate::db::FILE)).unwrap(), "t").unwrap();
        let (a, b) = {
            let c = ctx.db.lock().unwrap();
            let mut i = CameraInput { name: "A".into(), enabled: true, address: CameraAddress { host: "192.0.2.10".into(), http_port: 80, ..Default::default() }, ..Default::default() };
            let a = store::insert(&c, &i).unwrap();
            i.name = "B".into();
            i.events = EventSourceChoice::None;
            (a, store::insert(&c, &i).unwrap())
        };
        let (sources, probes, stats) = fake::drivers(vec![EventDriver::Isapi]);
        ctx.supervisor.attach_with(&ctx, sources, probes);
        crate::camera::init(&ctx).unwrap();
        let r = ctx.registry.clone();
        until("no credentials", || r.health(a, now_ms()).is_some_and(|h| h.state == CameraState::Offline)).await;
        let h = r.health(a, now_ms()).unwrap();
        assert_eq!((h.last_error.map(|e| e.code), h.level), (Some(CameraErrorCode::NoCredentials), rynas_api_types::surveillance::HealthLevel::Error));
        until("no events by choice", || r.health(b, now_ms()).is_some_and(|h| h.state == CameraState::Online)).await;
        assert_eq!(r.get(b).unwrap().camera.event_driver, EventDriver::None);
        assert_eq!(stats.runs.load(std::sync::atomic::Ordering::SeqCst), 0);
        // disabled: off, and the supervisor does nothing
        r.update(a, |e| e.camera.enabled = false);
        ctx.supervisor.start(a);
        assert_eq!(r.health(a, now_ms()).unwrap().state, CameraState::Disabled);
        assert!(!ctx.supervisor.is_running(a));
    }

    /// "Not offered" from a source the probe offered (a camera still booting) is not the end:
    /// the task waits to ask again, and a start asked meanwhile (a walk test) does not wait.
    #[tokio::test]
    async fn an_unsupported_source_is_asked_again_and_a_walk_test_does_not_wait_for_it() {
        use std::sync::atomic::AtomicUsize;

        use rynas_api_types::surveillance::internal::{CameraSecret, SecretsDelivery};
        use rynas_api_types::surveillance::{CameraAddress, CameraErrorCode, CameraInput, CameraState};

        struct Booting(Arc<AtomicUsize>);
        impl EventSource for Booting {
            fn driver(&self) -> EventDriver {
                EventDriver::Isapi
            }

            fn run<'a>(&'a self, _: &'a CameraTarget, _: &'a EventSink, _: watch::Receiver<bool>) -> drivers::BoxFut<'a, Result<(), DriverError>> {
                Box::pin(async move {
                    self.0.fetch_add(1, Ordering::SeqCst);
                    Err(DriverError::Unsupported("the event stream (HTTP 404)".into()))
                })
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let ctx = Ctx::new(crate::db::open(&dir.path().join(crate::db::FILE)).unwrap(), "t").unwrap();
        let a = {
            let c = ctx.db.lock().unwrap();
            let i = CameraInput { name: "A".into(), enabled: true, address: CameraAddress { host: "192.0.2.10".into(), http_port: 80, ..Default::default() }, ..Default::default() };
            store::insert(&c, &i).unwrap()
        };
        let secret = CameraSecret { camera_id: a, username: "admin".into(), password: "pw".into(), updated_ms: 0 };
        ctx.secrets.apply(SecretsDelivery { full: true, secrets: vec![secret], removed: vec![] }, &|_| true);
        let (_, probes, _stats) = fake::drivers(vec![EventDriver::Isapi]);
        let runs = Arc::new(AtomicUsize::new(0));
        let r = runs.clone();
        let sources: SourceFactory = Arc::new(move |_| Some(Box::new(Booting(r.clone())) as Box<dyn EventSource>));
        ctx.supervisor.attach_with(&ctx, sources, probes);
        crate::camera::init(&ctx).unwrap();
        let waits = || ctx.supervisor.running.lock().unwrap().get(&a).is_some_and(|r| !r.task.is_finished() && r.waiting.load(Ordering::SeqCst));
        until("the wait after the refusal", || runs.load(Ordering::SeqCst) == 1 && waits()).await;
        let h = ctx.registry.health(a, now_ms()).unwrap();
        assert_eq!((h.state, h.last_error.map(|e| e.code)), (CameraState::Offline, Some(CameraErrorCode::Unsupported)));
        ctx.supervisor.ensure(a);
        until("the source asked at once", || runs.load(Ordering::SeqCst) == 2 && waits()).await;
        ctx.supervisor.shutdown(Duration::from_secs(2)).await;
    }

    /// A source that reports ends, stopped during motion: what it held active ends with it.
    #[tokio::test]
    async fn a_source_stopped_during_motion_ends_it() {
        use crate::alerts::Signal;
        use rynas_api_types::surveillance::internal::{CameraSecret, SecretsDelivery};
        use rynas_api_types::surveillance::{CameraAddress, CameraInput};
        let dir = tempfile::tempdir().unwrap();
        let ctx = Ctx::new(crate::db::open(&dir.path().join(crate::db::FILE)).unwrap(), "t").unwrap();
        let a = {
            let c = ctx.db.lock().unwrap();
            let i = CameraInput { name: "A".into(), enabled: true, address: CameraAddress { host: "192.0.2.10".into(), http_port: 80, ..Default::default() }, ..Default::default() };
            store::insert(&c, &i).unwrap()
        };
        let secret = CameraSecret { camera_id: a, username: "admin".into(), password: "pw".into(), updated_ms: 0 };
        ctx.secrets.apply(SecretsDelivery { full: true, secrets: vec![secret], removed: vec![] }, &|_| true);
        ctx.pipeline.set_alerts(ctx.alerts.clone());
        // the fake reports motion and PIR as active, never their end
        let (sources, probes, _stats) = fake::drivers(vec![EventDriver::FoscamPoll]);
        ctx.supervisor.attach_with(&ctx, sources, probes);
        crate::camera::init(&ctx).unwrap();
        ctx.alerts.attach(&ctx);
        let mut bus = ctx.alerts.subscribe();
        let (mut started, mut ended) = (Vec::new(), Vec::new());
        while ended.len() < 2 {
            let s = tokio::time::timeout(Duration::from_secs(5), bus.recv()).await.expect("a signal in time").unwrap();
            let Signal::Motion { kind, active, held, .. } = s else { continue };
            assert!(held);
            if active && !started.contains(&kind) {
                started.push(kind);
                if started.len() == 2 {
                    ctx.supervisor.stop(a);
                }
            } else if !active {
                ended.push(kind);
            }
        }
        assert!(ended.contains(&EventKind::Motion) && ended.contains(&EventKind::Pir), "{ended:?}");
        ctx.alerts.shutdown().await;
        ctx.supervisor.shutdown(Duration::from_secs(2)).await;
    }

    /// A start that reached the supervisor before its stop but got the lock only after the
    /// stop's flag leaves nothing running: it checks the flag under the lock.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_start_racing_the_shutdown_leaves_nothing_running() {
        use rynas_api_types::surveillance::{CameraAddress, CameraInput};
        let dir = tempfile::tempdir().unwrap();
        let ctx = Ctx::new(crate::db::open(&dir.path().join(crate::db::FILE)).unwrap(), "t").unwrap();
        let a = {
            let c = ctx.db.lock().unwrap();
            let i = CameraInput { name: "A".into(), enabled: true, address: CameraAddress { host: "192.0.2.10".into(), http_port: 80, ..Default::default() }, ..Default::default() };
            store::insert(&c, &i).unwrap()
        };
        let (sources, probes, _stats) = fake::drivers(vec![EventDriver::Isapi]);
        ctx.supervisor.attach_with(&ctx, sources, probes);
        crate::camera::init(&ctx).unwrap();
        ctx.supervisor.shutdown(Duration::from_secs(2)).await;
        ctx.supervisor.closed.store(false, std::sync::atomic::Ordering::SeqCst);
        // the start waits on the lock the test holds while the stop's flag goes up
        let guard = ctx.supervisor.running.lock().unwrap();
        let (sup, rt) = (ctx.supervisor.clone(), tokio::runtime::Handle::current());
        let starter = std::thread::spawn(move || {
            let _rt = rt.enter();
            sup.start(a);
        });
        std::thread::sleep(Duration::from_millis(200));
        ctx.supervisor.closed.store(true, std::sync::atomic::Ordering::SeqCst);
        drop(guard);
        starter.join().unwrap();
        assert!(ctx.supervisor.running.lock().unwrap().is_empty(), "a source started after the stop");
        assert!(!ctx.supervisor.is_running(a));
        // and after a stop nothing starts at all
        ctx.supervisor.start(a);
        ctx.supervisor.start_all();
        assert!(ctx.supervisor.running.lock().unwrap().is_empty());
    }
}

/// Fake drivers for the tests: a probe offering the given drivers, and sources that report
/// themselves subscribed and send a motion or PIR pulse every 50 ms until told to stop.
#[cfg(test)]
pub(crate) mod fake {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use rynas_api_types::surveillance::{CameraDriver, ProbedIdentity, SetupFinding, Settings, StreamInfo, StreamRole};

    use super::*;
    use crate::drivers::{BoxFut, Capabilities};

    /// What the fakes saw.
    #[derive(Default)]
    pub(crate) struct Stats {
        pub runs: AtomicUsize,
        pub stops: AtomicUsize,
        pub probes: AtomicUsize,
        /// The user name the last source got.
        pub user: Mutex<Option<String>>,
    }

    struct FakeSource {
        driver: EventDriver,
        stats: Arc<Stats>,
    }

    impl EventSource for FakeSource {
        fn driver(&self) -> EventDriver {
            self.driver
        }

        fn run<'a>(&'a self, target: &'a CameraTarget, sink: &'a EventSink, mut stop: watch::Receiver<bool>) -> BoxFut<'a, Result<(), DriverError>> {
            Box::pin(async move {
                self.stats.runs.fetch_add(1, Ordering::SeqCst);
                *self.stats.user.lock().unwrap() = target.credentials.as_ref().map(|c| c.username.clone());
                let _ = sink.status.send(SourceStatus { subscribed: true, last_alive_ms: Some(now_ms()), ..Default::default() });
                let mut n = 0u32;
                loop {
                    tokio::select! {
                        r = stop.changed() => if r.is_err() || *stop.borrow() { break },
                        _ = tokio::time::sleep(Duration::from_millis(50)) => {
                            n += 1;
                            let kind = if n.is_multiple_of(2) { EventKind::Pir } else { EventKind::Motion };
                            let e = NormalizedEvent {
                                camera: target.camera_id.unwrap_or(0),
                                kind,
                                active: true,
                                topic: format!("{kind:?}"),
                                raw: format!("<event n=\"{n}\"/>"),
                                received_at_ms: now_ms(),
                                camera_time: None,
                                pulse: false,
                            };
                            let _ = sink.events.try_send(e);
                        }
                    }
                }
                self.stats.stops.fetch_add(1, Ordering::SeqCst);
                Ok(())
            })
        }
    }

    struct FakeProbe {
        offers: Vec<EventDriver>,
        stats: Arc<Stats>,
    }

    impl CameraProbe for FakeProbe {
        fn driver(&self) -> CameraDriver {
            CameraDriver::Onvif
        }

        fn probe<'a>(&'a self, _: &'a HttpClient, t: &'a CameraTarget) -> BoxFut<'a, Result<Capabilities, DriverError>> {
            Box::pin(async move {
                self.stats.probes.fetch_add(1, Ordering::SeqCst);
                if t.credentials.is_none() {
                    return Err(DriverError::NoCredentials);
                }
                Ok(Capabilities {
                    identity: ProbedIdentity { vendor: "Bench".into(), model: "FakeCam".into(), firmware: "1.0".into(), ..Default::default() },
                    event_sources: self.offers.iter().map(|d| EventSourceOffer { driver: *d, kinds: vec![EventKind::Motion] }).collect(),
                    streams: vec![
                        StreamInfo { role: StreamRole::Main, url_path: "/videoMain".into(), ..Default::default() },
                        StreamInfo { role: StreamRole::Sub, url_path: "/videoSub".into(), ..Default::default() },
                    ],
                    snapshot_path: Some("/snapshot.jpg".into()),
                    clock_offset_ms: Some(120),
                    tls_pin: None,
                    findings: vec![],
                    rtsp_port: None,
                })
            })
        }

        fn snapshot<'a>(&'a self, _: &'a HttpClient, _: &'a CameraTarget) -> BoxFut<'a, Result<Vec<u8>, DriverError>> {
            Box::pin(async { Ok(vec![0xff, 0xd8, 0xff, 0xd9]) })
        }

        fn checks<'a>(&'a self, _: &'a HttpClient, _: &'a CameraTarget, _: &'a Settings) -> BoxFut<'a, Result<Vec<SetupFinding>, DriverError>> {
            Box::pin(async { Ok(vec![]) })
        }
    }

    /// Factories for [`Supervisor::attach_with`] and what they saw.
    pub(crate) fn drivers(offers: Vec<EventDriver>) -> (SourceFactory, ProbeFactory, Arc<Stats>) {
        let stats = Arc::new(Stats::default());
        let s = stats.clone();
        let sources: SourceFactory = Arc::new(move |d| {
            matches!(d, EventDriver::Isapi | EventDriver::OnvifPull | EventDriver::FoscamPoll)
                .then(|| Box::new(FakeSource { driver: d, stats: s.clone() }) as Box<dyn EventSource>)
        });
        let s = stats.clone();
        let probes: ProbeFactory = Arc::new(move || vec![Box::new(FakeProbe { offers: offers.clone(), stats: s.clone() }) as Box<dyn CameraProbe>]);
        (sources, probes, stats)
    }
}
