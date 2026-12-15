//! Which camera runs which stream and recorder (integrator's file,
//! `docs/surveillance/v2-work-packages.md`): an enabled camera whose recording mode is not
//! `off` gets the session of its recorded stream ([`Ingest`], the RAM prebuffer) and its
//! [`Recorder`] task; anything else gets neither. The supervisor calls [`Pipeline::sync`]
//! whenever it (re)starts or stops a camera, and hands every camera event to
//! [`Pipeline::event`]. The health indicator gets the recorder's state and the stream's
//! measured values from [`Pipeline::decorate`].

use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use rusqlite::Connection;
use rynas_api_types::surveillance::{CameraError, CameraErrorCode, CameraHealth, EventDriver, RecordMode, RecorderState, StreamHealth};

use crate::camera::Registry;
use crate::drivers::{NormalizedEvent, now_ms};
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

/// The streams and recorders of every camera.
pub struct Pipeline {
    pub ingest: Arc<Ingest>,
    pub recorder: Arc<Recorder>,
    pub storage: Arc<Storage>,
    deps: OnceLock<(Arc<Registry>, Arc<SecretStore>)>,
    /// Cameras whose stream and recorder run, with the settings they run with.
    running: Mutex<std::collections::HashMap<u64, rynas_api_types::surveillance::Settings>>,
}

impl std::fmt::Debug for Pipeline {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Pipeline").field("ingest", &self.ingest).finish_non_exhaustive()
    }
}

impl Pipeline {
    /// Around the index and the recordings folder; [`Pipeline::attach`] before use.
    pub fn new(db: Arc<Mutex<Connection>>, storage: Arc<Storage>) -> Self {
        Self { ingest: Arc::default(), recorder: Arc::new(Recorder::new(db, storage.clone())), storage, deps: OnceLock::new(), running: Mutex::default() }
    }

    /// Connects it to the cameras and their credentials (once).
    pub fn attach(&self, registry: Arc<Registry>, secrets: Arc<SecretStore>) {
        let _ = self.deps.set((registry, secrets));
    }

    /// Starts, restarts or stops camera `id`'s stream and recorder after a change of the
    /// camera, its credentials or the settings (on the current runtime); streams held by live
    /// viewers follow a new address or login, a disabled or deleted camera ends them.
    pub fn sync(&self, id: u64) {
        let Some((registry, secrets)) = self.deps.get() else { return };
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
        self.stop(id);
        self.recorder.forget(id);
    }

    /// A camera event from `driver` (the recorder opens or extends a clip). Sources that
    /// report a state with its end (Foscam-type polling, ONVIF) hold the clip until the end;
    /// the vendor event stream repeats pulses while active and may never send an end, so the
    /// quiet timeout ends its events.
    pub fn event(&self, id: u64, driver: EventDriver, ev: &NormalizedEvent) {
        if ev.kind == rynas_api_types::surveillance::EventKind::VideoLoss {
            return;
        }
        if held_by(driver) {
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
            now.error = match self.storage.check() {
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
