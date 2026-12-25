//! Which camera runs which stream and recorder (integrator's file,
//! `docs/surveillance/v2-work-packages.md`): an enabled camera whose recording mode is not
//! `off` gets the session of its recorded stream ([`Ingest`], the RAM prebuffer) and its
//! [`Recorder`] task; anything else gets neither. The supervisor calls [`Pipeline::sync`]
//! whenever it (re)starts or stops a camera, and hands every camera event to
//! [`Pipeline::event`]. The health indicator gets the recorder's state and the stream's
//! measured values from [`Pipeline::decorate`]. A camera without an RTSP port, or whose stream
//! cannot connect, is asked for its port ([`Pipeline::find_rtsp_port`], `crate::rtsp_port`).

use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::Duration;

use rusqlite::Connection;
use rynas_api_types::surveillance::{CameraDriver, CameraError, CameraErrorCode, CameraHealth, EventDriver, RecordMode, RecorderState, StreamHealth};

use crate::camera::{Registry, store};
use crate::drivers::http::HttpClient;
use crate::drivers::{NormalizedEvent, now_ms};
use crate::rtsp_port::{Found, PortFinder, START_DELAY, Why, look_up};
use crate::ingest::Ingest;
use crate::record::Recorder;
use crate::secrets::SecretStore;
use crate::storage::Storage;

/// Whether `driver` reports each event's end (a state that changes), so an event holds a
/// clip until it ends: the Foscam-type poll sends edges only (`drivers::foscam::edges`),
/// ONVIF sends property changes (`IsMotion` true … false).
pub fn held_by(driver: EventDriver) -> bool {
    matches!(driver, EventDriver::FoscamPoll | EventDriver::OnvifPull | EventDriver::OnvifPush)
}

/// Whether `ev` from `driver` lasts until the camera reports its end ([`held_by`], but for the
/// events that never have one: an ONVIF line crossing ends with the quiet timeout).
pub fn held(driver: EventDriver, ev: &NormalizedEvent) -> bool {
    held_by(driver) && !ev.pulse
}

/// The streams and recorders of every camera.
pub struct Pipeline {
    pub ingest: Arc<Ingest>,
    pub recorder: Arc<Recorder>,
    pub storage: Arc<Storage>,
    deps: OnceLock<(Arc<Registry>, Arc<SecretStore>, HttpClient)>,
    /// Cameras whose stream and recorder run, with the settings they run with.
    running: Mutex<std::collections::HashMap<u64, rynas_api_types::surveillance::Settings>>,
    /// The index (the RTSP port read from a camera is kept there).
    db: Arc<Mutex<Connection>>,
    /// Look-ups of cameras' RTSP ports ([`crate::rtsp_port`]).
    ports: PortFinder,
    /// Itself, for the tasks it starts.
    me: OnceLock<Weak<Pipeline>>,
    /// V5: every camera event also goes to the alerts ([`Pipeline::set_alerts`]).
    alerts: OnceLock<Arc<crate::alerts::Alerts>>,
}

impl std::fmt::Debug for Pipeline {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Pipeline").field("ingest", &self.ingest).finish_non_exhaustive()
    }
}

impl Pipeline {
    /// Around the index and the recordings folder; [`Pipeline::attach`] before use.
    pub fn new(db: Arc<Mutex<Connection>>, storage: Arc<Storage>) -> Self {
        Self {
            ingest: Arc::default(),
            recorder: Arc::new(Recorder::new(db.clone(), storage.clone())),
            storage,
            deps: OnceLock::new(),
            running: Mutex::default(),
            db,
            ports: PortFinder::default(),
            me: OnceLock::new(),
            alerts: OnceLock::new(),
        }
    }

    /// V5: camera events go to `alerts` too (once, at the daemon's start).
    pub fn set_alerts(&self, alerts: Arc<crate::alerts::Alerts>) {
        let _ = self.alerts.set(alerts);
    }

    /// Connects it to the cameras, their credentials and the drivers' HTTP client (once); a
    /// stream whose connection fails from then on has its camera asked for its RTSP port.
    pub fn attach(self: &Arc<Self>, registry: Arc<Registry>, secrets: Arc<SecretStore>, http: HttpClient) {
        if self.deps.set((registry, secrets, http)).is_err() {
            return;
        }
        let _ = self.me.set(Arc::downgrade(self));
        let me = Arc::downgrade(self);
        self.ingest.on_connect_failure(Arc::new(move |id| {
            if let Some(p) = me.upgrade() {
                p.find_rtsp_port(id, Why::Refused);
            }
        }));
    }

    /// Asks camera `id` for its RTSP port unless one look-up runs or ran too recently
    /// ([`crate::rtsp_port`]); a new port that answers is kept and the camera's streams restart.
    pub fn find_rtsp_port(self: &Arc<Self>, id: u64, why: Why) {
        let Some((registry, _, _)) = self.deps.get() else { return };
        let Some(e) = registry.get(id) else { return };
        if !e.camera.enabled || e.camera.control == CameraDriver::None || !self.ports.begin(&e.camera, now_ms()) {
            return;
        }
        let Ok(rt) = tokio::runtime::Handle::try_current() else {
            self.ports.end(id, false, false, now_ms());
            return;
        };
        let me = self.clone();
        rt.spawn(async move {
            let (asked, changed) = me.rtsp_look_up(id, why).await;
            me.ports.end(id, asked, changed, now_ms());
        });
    }

    /// One look-up: whether the camera was asked, and whether its port changed.
    async fn rtsp_look_up(self: &Arc<Self>, id: u64, why: Why) -> (bool, bool) {
        if why == Why::Start {
            tokio::time::sleep(START_DELAY).await;
        }
        let Some((registry, secrets, http)) = self.deps.get() else { return (false, false) };
        let Some(e) = registry.get(id) else { return (false, false) };
        // disabled meanwhile, or the probe filled the port
        if !e.camera.enabled || (why == Why::Start && e.camera.address.rtsp_port.is_some()) {
            return (false, false);
        }
        let Some(creds) = secrets.get(id) else { return (false, false) };
        let old = e.camera.address.rtsp_port;
        let port = match look_up(http, &e.camera, creds).await {
            Found::Port(p) => p,
            Found::Same | Found::Nothing => return (true, false),
            Found::Silent(p) => {
                tracing::info!("camera {id}: the camera names RTSP port {p}, which does not answer: the port is kept");
                return (true, false);
            }
            Found::Failed(m) => {
                tracing::info!("camera {id}: its RTSP port could not be read: {m}");
                return (true, false);
            }
        };
        let (db, asked) = (self.db.clone(), e.camera.address.clone());
        let saved = tokio::task::spawn_blocking(move || store::keep_rtsp_port(&db.lock().unwrap_or_else(|e| e.into_inner()), id, &asked, port))
            .await
            .map_err(|e| e.to_string())
            .and_then(|r| r);
        match saved {
            Ok(Some(cam)) => {
                let was = old.map_or_else(|| "none, 554 tried".to_string(), |p| p.to_string());
                tracing::info!("camera {id}: RTSP port {port} read from the camera (was {was})");
                registry.upsert(cam, None);
                self.sync(id);
                (true, true)
            }
            Ok(None) => (true, false),
            Err(m) => {
                tracing::error!("camera {id}: keeping its RTSP port: {m}");
                (true, false)
            }
        }
    }

    /// Starts, restarts or stops camera `id`'s stream and recorder after a change of the
    /// camera, its credentials or the settings (on the current runtime); streams held by live
    /// viewers follow a new address or login, a disabled or deleted camera ends them.
    pub fn sync(&self, id: u64) {
        let Some((registry, secrets, _)) = self.deps.get() else { return };
        let entry = registry.get(id);
        let enabled = entry.as_ref().filter(|e| e.camera.enabled);
        let mut running = self.running.lock().unwrap_or_else(|e| e.into_inner());
        let Some(e) = enabled else {
            // disabled or deleted: no recording and no live view
            if running.remove(&id).is_some() {
                self.recorder.detach(id);
            }
            self.ingest.stop(id);
            return;
        };
        // V3: streams held by live viewers follow a new address or login
        self.ingest.refresh(&e.camera, secrets.get(id));
        // a camera saved without an RTSP port (554 is tried meanwhile): ask it for its own
        if e.camera.address.rtsp_port.is_none()
            && let Some(me) = self.me.get().and_then(Weak::upgrade)
        {
            me.find_rtsp_port(id, Why::Start);
        }
        let s = e.camera.effective.clone();
        if s.record_mode == RecordMode::Off {
            if let Some(old) = running.remove(&id) {
                self.recorder.detach(id);
                self.ingest.unrecord(id, old.record_stream);
            }
            return;
        }
        if let Some(old) = running.get(&id)
            && old.record_stream != s.record_stream
        {
            // another stream recorded now: the old one's session goes unless viewers hold it
            self.recorder.detach(id);
            self.ingest.unrecord(id, old.record_stream);
            running.remove(&id);
        }
        let hub = self.ingest.start(&e.camera, secrets.get(id), s.record_stream, s.pre_s);
        if running.get(&id).is_some_and(|old| old.record_stream == s.record_stream) {
            self.recorder.set_settings(id, s.clone());
        } else {
            self.recorder.attach(id, hub, s.clone());
        }
        running.insert(id, s);
    }

    /// Stops camera `id`'s stream, recorder and live viewers.
    pub fn stop(&self, id: u64) {
        if self.running.lock().unwrap_or_else(|e| e.into_inner()).remove(&id).is_some() {
            self.recorder.detach(id);
        }
        // live viewers too (V3)
        self.ingest.stop(id);
    }

    /// Camera `id` was deleted: stopped, its recordings' folder removed.
    pub fn forget(&self, id: u64) {
        self.ports.forget(id);
        self.stop(id);
        self.recorder.forget(id);
    }

    /// A camera removed with its recordings kept: its streams and recorder go, its files
    /// stay.
    pub fn forget_kept(&self, id: u64) {
        self.ports.forget(id);
        self.stop(id);
        self.recorder.forget_kept(id);
    }

    /// A camera event from `driver` (the recorder opens or extends a clip). Sources that
    /// report a state with its end (Foscam-type polling, ONVIF) hold the clip until the end;
    /// the vendor event stream repeats pulses while active and may never send an end, so the
    /// quiet timeout ends its events.
    pub fn event(&self, id: u64, driver: EventDriver, ev: &NormalizedEvent) {
        if ev.kind == rynas_api_types::surveillance::EventKind::VideoLoss {
            return;
        }
        // V5: rules, MQTT (the alerts skip disabled cameras: a walk test alerts nobody)
        if let Some(a) = self.alerts.get() {
            a.on_event(id, driver, ev);
        }
        if held(driver, ev) {
            self.recorder.event_held(id, ev);
        } else {
            self.recorder.event(id, ev);
        }
    }

    /// The recorder's state and the stream's live values into a camera's health.
    pub fn decorate(&self, h: &mut CameraHealth) {
        let id = h.camera_id;
        h.viewers = self.ingest.viewers(id);
        let running = self.running.lock().unwrap_or_else(|e| e.into_inner()).get(&id).cloned();
        let Some(s) = running else { return };
        let mut now = self.recorder.now(id);
        let hub = self.ingest.hub(id, s.record_stream);
        if let Some(hub) = &hub {
            let (bytes, secs) = hub.prebuffer_stats();
            now.prebuffer_bytes = bytes;
            now.prebuffer_s = secs;
            let sh: StreamHealth = hub.health();
            h.streams.retain(|x| x.role != sh.role);
            h.streams.push(sh);
        }
        if now.error.is_none() {
            now.error = match self.storage.check_folder(s.folder_id).map(|_| ()) {
                Err(e) => Some(CameraError { code: CameraErrorCode::NoStorage, message: e, at_ms: now_ms() }),
                Ok(_) if !hub.as_ref().is_some_and(|h| h.health().connected) => self.ingest.error(id),
                Ok(_) => None,
            };
        }
        if now.state != RecorderState::Idle {
            h.last_recording_ms = Some(now_ms());
        } else if let Some(end) = now.last_end_ms {
            h.last_recording_ms = Some(h.last_recording_ms.map_or(end, |l| l.max(end)));
        }
        h.recording = now;
    }

    /// The daemon's stop: recorders close their clips, then the sessions end.
    pub async fn shutdown(&self, wait: Duration) {
        self.recorder.shutdown(wait).await;
        self.ingest.shutdown(wait).await;
    }
}
