//! Event recording (`docs/surveillance/01-architecture.md` §4.3, §6–§8): per camera a task
//! that runs the recording state machine on the camera's events and its [`StreamHub`], a
//! writer thread for the recordings folder (fMP4 files through `rynas-mp4`), an index thread
//! (SQLite, batched), crash recovery, retention and the disk-full guard.
//!
//! **Owner: package R** (`docs/surveillance/v2-work-packages.md`); the public API of
//! [`Recorder`] below is the frozen contract the rest of the daemon uses.
//!
//! - [`machine`]: the state machine (pure, unit-tested with a fake clock).
//! - [`task`]: one async task per camera (hub subscriber, its own GOP ring, RAM timers).
//! - [`writer`]: one std thread per recordings folder (bounded channel), fMP4 files.
//! - [`index`]: one std thread for the index (batched transactions, retention after closes).
//! - [`files`]: layout, meta file and lock, fragment index, retention and the folders'
//!   rotation (free-space margin, size cap).
//! - [`housekeep`]: when retention and rotation run (file close, the daily cleanup).
//! - [`clock`]: no deletion by age right after the wall clock jumped forward.
//! - [`recovery`]: crash recovery at start, per folder.
//!
//! Idle (no clip open) nothing writes: the threads block on their channels and the camera
//! tasks only keep frames in RAM (D-SV-IDLE).

mod clock;
pub(crate) mod files;
mod housekeep;

/// How often the cleanup runs besides the start and changes of settings or folders.
pub const CLEANUP_EVERY: std::time::Duration = std::time::Duration::from_secs(86_400);
mod index;
mod machine;
mod recovery;
mod task;
mod writer;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rusqlite::Connection;
use rynas_api_types::surveillance::{ManualRecording, RecorderState, RecordingNow, Settings};
use tokio::sync::{mpsc, oneshot};

use crate::drivers::{self, NormalizedEvent};
use crate::ingest::StreamHub;
use crate::storage::{Folder, Storage};
use files::FolderLock;
pub use housekeep::Cleanup;
use index::IMsg;
use machine::Manual;
use task::Ctl;
use writer::{Common, WCmd};

/// Why a recorder call was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecordError {
    /// The camera does not record (disabled, mode `off`, no stream yet).
    NotRunning,
    /// No recordings folder, or it cannot be written.
    NoStorage(String),
    /// No manual recording runs on the camera.
    NoManual,
    /// A bad value (the message names it).
    Invalid(String),
}

impl std::fmt::Display for RecordError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RecordError::NotRunning => write!(f, "the camera does not record now (disabled, recording off, or its video stream is not connected)"),
            RecordError::NoStorage(e) => write!(f, "no recordings folder: {e}"),
            RecordError::NoManual => write!(f, "no manual recording runs on this camera"),
            RecordError::Invalid(e) => write!(f, "{e}"),
        }
    }
}

/// What recovery did at the daemon's start.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RecoveryReport {
    /// Files left open by a crash, truncated to their last complete fragment.
    pub truncated: u32,
    /// Bytes cut from their tails.
    pub cut_bytes: u64,
    /// Rows rebuilt from files (the index was lost or did not know them).
    pub rebuilt: u32,
    /// Rows whose file is gone, dropped.
    pub dropped: u32,
}

/// A camera's recorder now, as its task last published it.
#[derive(Debug, Clone, Default)]
pub(crate) struct Status {
    pub state: RecorderState,
    pub clip_key: Option<u64>,
    pub since_ms: Option<u64>,
    pub manual: Option<Manual>,
    pub last_end_ms: Option<u64>,
}

/// What the recorder, its camera tasks and its threads share.
pub(crate) struct Shared {
    db: Arc<Mutex<Connection>>,
    storage: Arc<Storage>,
    common: Arc<Common>,
    /// clip key → its row id (kept by the index thread while the clip is open)
    ids: Arc<Mutex<HashMap<u64, u64>>>,
    status: Mutex<HashMap<u64, Status>>,
    index: Mutex<Option<std::sync::mpsc::Sender<IMsg>>>,
    /// (folder id, root) → its writer: a folder removed and added again at the same place has
    /// another id, which its rows must carry.
    writers: Mutex<HashMap<(u64, PathBuf), mpsc::Sender<WCmd>>>,
    locks: Mutex<HashMap<PathBuf, FolderLock>>,
    /// Folders that could not be read when they should have been recovered (their volume was
    /// missing) → whether that runs now.
    unrecovered: Mutex<HashMap<u64, bool>>,
    next_key: AtomicU64,
}

impl Shared {
    /// The index thread (started on first use).
    fn index(&self) -> std::sync::mpsc::Sender<IMsg> {
        let mut i = self.index.lock().unwrap_or_else(|e| e.into_inner());
        i.get_or_insert_with(|| index::spawn(self.db.clone(), self.storage.clone(), self.common.clone(), self.ids.clone())).clone()
    }

    /// The writer of the folder a camera set to `folder_id` records into
    /// ([`Storage::resolve`]; started, and the folder claimed, on first use).
    fn writer(self: &Arc<Self>, folder_id: u64) -> Result<mpsc::Sender<WCmd>, String> {
        let folder = self.storage.check_folder(folder_id)?;
        if let Some(mine) = self.claim_late(folder.id) {
            if mine {
                // off the runtime: it reads every file left open; the clip is tried again
                let (sh, f) = (self.clone(), folder.clone());
                if std::thread::Builder::new().name("surv-recover".into()).spawn(move || sh.recover_late(&f)).is_err() {
                    self.unrecovered.lock().unwrap_or_else(|e| e.into_inner()).insert(folder.id, false);
                }
            }
            return Err(format!("{}: its volume is back, the recordings there are being checked", folder.path.display()));
        }
        let root = folder.path.clone();
        let key = (folder.id, root.clone());
        let mut w = self.writers.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(tx) = w.get(&key)
            && !tx.is_closed()
        {
            return Ok(tx.clone());
        }
        {
            let mut l = self.locks.lock().unwrap_or_else(|e| e.into_inner());
            if !l.contains_key(&root)
                && let Some(lock) = files::claim(&root, &self.db, true)?
            {
                l.insert(root.clone(), lock);
            }
        }
        let tx = writer::spawn(root, folder.id, self.storage.clone(), self.db.clone(), self.index(), self.common.clone());
        w.insert(key, tx.clone());
        Ok(tx)
    }

    /// Whether folder `id` still waits for its recovery (`None`: no); `Some(true)`: the caller
    /// must run it now ([`Shared::recover_late`]), `Some(false)`: it runs already.
    fn claim_late(&self, id: u64) -> Option<bool> {
        self.unrecovered.lock().unwrap_or_else(|e| e.into_inner()).get_mut(&id).map(|running| !std::mem::replace(running, true))
    }

    /// The recovery of a folder whose volume was missing until now (blocking), before anything
    /// is written there again.
    fn recover_late(&self, f: &Folder) {
        let root = match f.check() {
            Ok(r) => r,
            Err(_) => {
                // gone again
                self.unrecovered.lock().unwrap_or_else(|e| e.into_inner()).insert(f.id, false);
                return;
            }
        };
        match recovery::recover(&self.db, f.id, &root, &self.locks, &self.ids) {
            Ok(r) => tracing::info!("recordings folder {}: back; {} files cut, {} indexed again, {} rows dropped", f.id, r.truncated, r.rebuilt, r.dropped),
            Err(e) => tracing::error!("recordings folder {}: recovery: {e}", f.id),
        }
        self.unrecovered.lock().unwrap_or_else(|e| e.into_inner()).remove(&f.id);
    }

    /// Lets go of the folders rynasd removed: their writer threads end (once no clip uses
    /// them) and their meta files close, which would keep the volume busy.
    fn drop_removed(&self) {
        let now = self.storage.folders();
        if now.is_empty() {
            return; // nothing chosen, or not read yet
        }
        let known = |id: u64, root: &Path| now.iter().any(|f| f.id == id && f.path == root);
        self.writers.lock().unwrap_or_else(|e| e.into_inner()).retain(|(id, root), _| known(*id, root));
        self.locks.lock().unwrap_or_else(|e| e.into_inner()).retain(|root, _| now.iter().any(|f| f.path == *root));
        self.unrecovered.lock().unwrap_or_else(|e| e.into_inner()).retain(|id, _| now.iter().any(|f| f.id == *id));
    }

    fn next_key(&self) -> u64 {
        self.next_key.fetch_add(1, Ordering::Relaxed)
    }
}

struct Handle {
    ctl: mpsc::UnboundedSender<Ctl>,
}

/// Every camera's recorder.
pub struct Recorder {
    sh: Arc<Shared>,
    tasks: Mutex<HashMap<u64, Handle>>,
}

impl std::fmt::Debug for Recorder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Recorder").finish_non_exhaustive()
    }
}

impl Recorder {
    /// A recorder writing below `storage`'s folder and indexing in `db`. Its threads start with
    /// the first clip (or [`Recorder::recover`]); idle, nothing runs that touches a disk.
    pub fn new(db: Arc<Mutex<Connection>>, storage: Arc<Storage>) -> Self {
        let sh = Shared {
            db,
            storage,
            common: Arc::default(),
            ids: Arc::default(),
            status: Mutex::default(),
            index: Mutex::default(),
            writers: Mutex::default(),
            locks: Mutex::default(),
            unrecovered: Mutex::default(),
            next_key: AtomicU64::new(1),
        };
        Self { sh: Arc::new(sh), tasks: Mutex::default() }
    }

    fn ctl(&self, camera_id: u64) -> Option<mpsc::UnboundedSender<Ctl>> {
        self.tasks.lock().unwrap_or_else(|e| e.into_inner()).get(&camera_id).map(|h| h.ctl.clone())
    }

    /// The daemon's start, before any camera is attached (blocking; call off the runtime):
    /// files left open are truncated to their last complete fragment and their rows closed;
    /// rows without a file dropped; when the folder's meta file says the index is not the one
    /// that wrote it (or the index is empty while files exist) the rows are rebuilt from the
    /// files. Each folder that can be written now, one after the other (one that cannot keeps
    /// its rows and is recovered once its volume is back); then the cleanup run ([`Recorder::cleanup`]). Without storage it does
    /// nothing.
    pub fn recover(&self) -> Result<RecoveryReport, String> {
        self.recover_new(&[])
    }

    /// [`Recorder::recover`] of the folders not in `known` (id, path) only: after rynasd added
    /// or moved a folder, those still recorded into are left alone (their open files are
    /// being written).
    pub fn recover_new(&self, known: &[(u64, std::path::PathBuf)]) -> Result<RecoveryReport, String> {
        let mut rep = RecoveryReport::default();
        let mut first_err = None;
        for f in self.sh.storage.folders() {
            if known.iter().any(|(id, p)| *id == f.id && *p == f.path) {
                continue;
            }
            let Ok(root) = f.check() else {
                // recovered when its volume is back, before anything is written there
                self.sh.unrecovered.lock().unwrap_or_else(|e| e.into_inner()).entry(f.id).or_insert(false);
                continue;
            };
            let r = recovery::recover(&self.sh.db, f.id, &root, &self.sh.locks, &self.sh.ids);
            self.sh.unrecovered.lock().unwrap_or_else(|e| e.into_inner()).remove(&f.id);
            match r {
                Ok(r) => {
                    rep.truncated += r.truncated;
                    rep.cut_bytes += r.cut_bytes;
                    rep.rebuilt += r.rebuilt;
                    rep.dropped += r.dropped;
                }
                Err(e) => {
                    tracing::error!("recordings folder {}: recovery: {e}", f.id);
                    first_err.get_or_insert(e);
                }
            }
        }
        if self.sh.storage.folders().is_empty() {
            return Ok(rep);
        }
        self.cleanup();
        match first_err {
            Some(e) => Err(e),
            None => Ok(rep),
        }
    }

    /// The cleanup run (blocking; call off the runtime): every camera's own limits (removed,
    /// stopped and offline ones too), every folder's margin and cap, the removed cameras left
    /// without recordings deleted. At start, daily and after a settings or storage change.
    pub fn cleanup(&self) -> Cleanup {
        self.sh.drop_removed();
        for f in self.sh.storage.folders() {
            if self.sh.claim_late(f.id) == Some(true) {
                self.sh.recover_late(&f);
            }
        }
        housekeep::run(&self.sh.db, &self.sh.storage, &self.sh.common, drivers::now_ms(), &crate::storage::space)
    }

    /// Camera `camera_id`'s own limits again (blocking): after its settings changed, or a
    /// recording of it was deleted or unlocked (a camera stopped at its limit may record
    /// again).
    pub fn recheck(&self, camera_id: u64) {
        housekeep::camera(&self.sh.db, &self.sh.storage, &self.sh.common, camera_id, drivers::now_ms());
    }

    /// The cameras stopped at their own limit looked at again (blocking; after an unlock).
    pub fn recheck_stopped(&self) {
        let cams: Vec<u64> = self.sh.common.stopped.lock().unwrap_or_else(|e| e.into_inner()).keys().copied().collect();
        for c in cams {
            self.recheck(c);
        }
    }

    /// Whether the camera is stopped at its own limit.
    pub fn limit_stopped(&self, camera_id: u64) -> bool {
        self.sh.common.is_stopped(camera_id)
    }

    /// When rotation last deleted recordings in folder `folder_id` (since the start).
    pub fn folder_rotated_ms(&self, folder_id: u64) -> Option<u64> {
        self.sh.common.folder_rotated.lock().unwrap_or_else(|e| e.into_inner()).get(&folder_id).copied()
    }

    /// When the cleanup last ran.
    pub fn cleanup_ms(&self) -> Option<u64> {
        *self.sh.common.cleanup_ms.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The free space folder `folder_id`'s margin asks for on a volume of `total` bytes (while
    /// recording its writer also keeps at least one hour of the bitrate free).
    pub fn folder_need(&self, folder_id: u64, total: u64) -> u64 {
        self.sh.storage.folder(folder_id).map_or(0, |f| files::guard_need(total, 0, &f.margin))
    }

    /// Deletes every unlocked, closed recording of folder `folder_id` (blocking; the folder
    /// can then be removed in rynasd). Returns the files deleted, and those left because they
    /// are locked or open, or because they could not be removed.
    pub fn delete_folder_recordings(&self, folder_id: u64) -> Result<(usize, usize, usize), String> {
        let rows = files::folder_rows(&self.sh.db.lock().unwrap_or_else(|e| e.into_inner()), folder_id)?;
        let roots = self.sh.storage.ready_roots();
        if roots.get(folder_id).is_none() {
            return Err(format!("recordings folder {folder_id} cannot be written now"));
        }
        let now = drivers::now_ms();
        let n = files::delete_files(&self.sh.db, &roots, &rows, now)?;
        let (held, failed) = files::left_of(&self.sh.db.lock().unwrap_or_else(|e| e.into_inner()), &rows, now)?;
        Ok((n, held, failed))
    }

    /// Starts (or replaces) camera `camera_id`'s recorder task on `hub` with these settings
    /// (on the current tokio runtime). Mode `continuous` opens a clip at once; `events` waits
    /// for events; `off` is never attached.
    pub fn attach(&self, camera_id: u64, hub: Arc<StreamHub>, settings: Settings) {
        let (tx, rx) = mpsc::unbounded_channel();
        let old = self.tasks.lock().unwrap_or_else(|e| e.into_inner()).insert(camera_id, Handle { ctl: tx });
        if let Some(old) = old {
            let _ = old.ctl.send(Ctl::Stop);
        }
        tokio::spawn(task::run(camera_id, hub, settings, rx, self.sh.clone()));
    }

    /// Stops camera `camera_id`'s recorder: an open clip is closed (its post-roll is not
    /// waited for), its files flushed.
    pub fn detach(&self, camera_id: u64) {
        if let Some(h) = self.tasks.lock().unwrap_or_else(|e| e.into_inner()).remove(&camera_id) {
            let _ = h.ctl.send(Ctl::Stop);
        }
    }

    /// The camera's settings changed (pre/post-roll, quiet timeout, merge gap, max clip,
    /// retention, mode between `events` and `continuous`).
    pub fn set_settings(&self, camera_id: u64, settings: Settings) {
        if let Some(c) = self.ctl(camera_id) {
            let _ = c.send(Ctl::Settings(settings));
        }
    }

    /// A camera event (from the supervisor, NAS receive time): opens or extends a clip. An
    /// event without its end holds the clip for the quiet timeout after its last pulse.
    pub fn event(&self, camera_id: u64, ev: &NormalizedEvent) {
        self.send_event(camera_id, ev, false);
    }

    /// A camera event from a source that reports each event's end (a state: polling, ONVIF):
    /// it holds the clip until that end (at most 10 minutes without news), however long.
    pub fn event_held(&self, camera_id: u64, ev: &NormalizedEvent) {
        self.send_event(camera_id, ev, true);
    }

    fn send_event(&self, camera_id: u64, ev: &NormalizedEvent, held: bool) {
        if let Some(c) = self.ctl(camera_id) {
            let _ = c.send(Ctl::Event { kind: ev.kind, active: ev.active, at_ms: ev.received_at_ms, held });
        }
    }

    fn manual_of(&self, camera_id: u64, m: &Manual) -> ManualRecording {
        let st = self.sh.status.lock().unwrap_or_else(|e| e.into_inner());
        let key = st.get(&camera_id).and_then(|s| s.clip_key);
        let clip_id = key.and_then(|k| self.sh.ids.lock().unwrap_or_else(|e| e.into_inner()).get(&k).copied()).unwrap_or(0);
        ManualRecording { camera_id, by_user: m.by_user.clone(), started_ms: m.started_ms, until_ms: m.until_ms, clip_id }
    }

    /// Starts a manual recording by `user` until `until_ms` (`None`: until stopped). Recording
    /// is continuous from now (with the pre-roll) whatever the events; events in the window
    /// are counted on the clip. A manual recording already running is replaced (same clip,
    /// new end, new user).
    pub async fn manual_start(&self, camera_id: u64, user: &str, until_ms: Option<u64>) -> Result<ManualRecording, RecordError> {
        let ctl = self.ctl(camera_id).ok_or(RecordError::NotRunning)?;
        if self.sh.storage.folders().is_empty() {
            return Err(RecordError::NoStorage("no recordings folder chosen yet".into()));
        }
        let (tx, rx) = oneshot::channel();
        ctl.send(Ctl::ManualStart { user: user.to_string(), until_ms, reply: tx }).map_err(|_| RecordError::NotRunning)?;
        let (m, key) = rx.await.map_err(|_| RecordError::NotRunning)?.map_err(RecordError::NoStorage)?;
        let mut clip_id = 0;
        if let Some(key) = key {
            let (tx, rx) = oneshot::channel();
            let _ = self.sh.index().send(IMsg::WaitClip { key, reply: tx });
            clip_id = tokio::time::timeout(Duration::from_secs(5), rx).await.ok().and_then(Result::ok).unwrap_or(0);
        }
        Ok(ManualRecording { camera_id, by_user: m.by_user, started_ms: m.started_ms, until_ms: m.until_ms, clip_id })
    }

    /// Moves the end of the running manual recording (`None`: until stopped).
    pub fn manual_set_until(&self, camera_id: u64, until_ms: Option<u64>) -> Result<ManualRecording, RecordError> {
        let ctl = self.ctl(camera_id).ok_or(RecordError::NoManual)?;
        let mut m = self.sh.status.lock().unwrap_or_else(|e| e.into_inner()).get(&camera_id).and_then(|s| s.manual.clone()).ok_or(RecordError::NoManual)?;
        ctl.send(Ctl::ManualSet { until_ms }).map_err(|_| RecordError::NoManual)?;
        m.until_ms = until_ms;
        if let Some(s) = self.sh.status.lock().unwrap_or_else(|e| e.into_inner()).get_mut(&camera_id) {
            s.manual = Some(m.clone());
        }
        Ok(self.manual_of(camera_id, &m))
    }

    /// Stops the running manual recording (the clip ends after the post-roll unless events
    /// or continuous mode keep it open).
    pub fn manual_stop(&self, camera_id: u64) -> Result<(), RecordError> {
        let ctl = self.ctl(camera_id).ok_or(RecordError::NoManual)?;
        let mut st = self.sh.status.lock().unwrap_or_else(|e| e.into_inner());
        let s = st.get_mut(&camera_id).filter(|s| s.manual.is_some()).ok_or(RecordError::NoManual)?;
        ctl.send(Ctl::ManualStop).map_err(|_| RecordError::NoManual)?;
        s.manual = None;
        Ok(())
    }

    /// The camera's recorder now (RAM only).
    pub fn now(&self, camera_id: u64) -> RecordingNow {
        let s = self.sh.status.lock().unwrap_or_else(|e| e.into_inner()).get(&camera_id).cloned().unwrap_or_default();
        let clip_id = s.clip_key.and_then(|k| self.sh.ids.lock().unwrap_or_else(|e| e.into_inner()).get(&k).copied());
        let manual = s.manual.as_ref().map(|m| ManualRecording { camera_id, by_user: m.by_user.clone(), started_ms: m.started_ms, until_ms: m.until_ms, clip_id: clip_id.unwrap_or(0) });
        let error = self.sh.common.errors.lock().unwrap_or_else(|e| e.into_inner()).get(&camera_id).cloned();
        RecordingNow {
            state: s.state,
            clip_id: if s.state == RecorderState::Idle { None } else { clip_id },
            since_ms: s.since_ms,
            manual,
            prebuffer_bytes: 0,
            prebuffer_s: 0.0,
            error,
            last_end_ms: s.last_end_ms,
            rotated_ms: self.sh.common.rotated.lock().unwrap_or_else(|e| e.into_inner()).get(&camera_id).copied(),
        }
    }

    /// When the disk-full guard last had to delete recordings regardless of retention (since
    /// the daemon started), Unix ms.
    pub fn guard_since_ms(&self) -> Option<u64> {
        *self.sh.common.guard_since.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// A camera was deleted with its recordings (its rows went with it): its folder below each
    /// recordings folder is removed by that folder's writer thread.
    pub fn forget(&self, camera_id: u64) {
        self.sh.common.forget(camera_id);
        for f in self.sh.storage.folders() {
            let Ok(tx) = self.sh.writer(f.id) else { continue };
            if let Err(mpsc::error::TrySendError::Full(cmd)) = tx.try_send(WCmd::Forget { camera_id }) {
                // a busy writer: queued from a plain thread (this may run on the runtime)
                let queued = std::thread::Builder::new().name("surv-forget".into()).spawn(move || {
                    let _ = tx.blocking_send(cmd);
                });
                if let Err(e) = queued {
                    tracing::warn!("camera {camera_id}: its folder in recordings folder {} stays: {e}", f.id);
                }
            }
        }
    }

    /// A camera was removed with its recordings kept: its recorder state goes, its files stay.
    pub fn forget_kept(&self, camera_id: u64) {
        self.sh.common.forget(camera_id);
    }

    /// The daemon's stop: open clips closed, files synced and closed, the index written,
    /// within `wait`.
    pub async fn shutdown(&self, wait: Duration) {
        let deadline = tokio::time::Instant::now() + wait;
        let tasks: Vec<Handle> = self.tasks.lock().unwrap_or_else(|e| e.into_inner()).drain().map(|(_, h)| h).collect();
        let mut done = Vec::new();
        for h in tasks {
            let (tx, rx) = oneshot::channel();
            if h.ctl.send(Ctl::Shutdown(tx)).is_ok() {
                done.push(rx);
            }
        }
        for rx in done {
            let _ = tokio::time::timeout_at(deadline, rx).await;
        }
        let writers: Vec<mpsc::Sender<WCmd>> = self.sh.writers.lock().unwrap_or_else(|e| e.into_inner()).values().cloned().collect();
        let mut flushed = false;
        for w in writers {
            let (tx, rx) = oneshot::channel();
            if tokio::time::timeout_at(deadline, w.send(WCmd::Flush { reply: tx })).await.is_ok_and(|r| r.is_ok()) {
                let _ = tokio::time::timeout_at(deadline, rx).await;
                flushed = true;
            }
        }
        let index = self.sh.index.lock().unwrap_or_else(|e| e.into_inner()).clone();
        if !flushed && let Some(i) = index {
            let (tx, rx) = oneshot::channel();
            let _ = i.send(IMsg::Flush { reply: tx });
            let _ = tokio::time::timeout_at(deadline, rx).await;
        }
    }
}

#[cfg(test)]
mod tests;
