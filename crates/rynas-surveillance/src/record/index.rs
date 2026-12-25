//! The index thread: every row the recorder writes goes through it, one SQLite transaction
//! per batch. Clip and file opens, closes and clip updates commit at once; the progress of open
//! files (`end_90k`, `bytes`, `frag_index`, sent by the writer at each 10 s `fdatasync`) is
//! held and committed ≈ every 10 s, with the activity pulses of open clips (V4). Idle, it blocks on its channel: no timer, no write.
//! What a full or failing system volume refuses is kept and tried again every 10 s: a file
//! whose close was lost would count as open, which nothing deletes, until the next start.
//! Retention runs here after a file's close is committed (the disk is awake then).

use std::collections::{HashMap, VecDeque};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bytes::Bytes;
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use rynas_api_types::surveillance::{ClipCause, EventKind, StreamRole};
use tokio::sync::oneshot;

use super::files;
use super::writer::Common;
use crate::drivers::now_ms;
use crate::storage::Storage;

/// How long open files' progress waits before it is committed.
pub(crate) const BATCH: Duration = Duration::from_secs(10);

/// snake_case of a serde enum (the index stores what the API parses back).
pub(crate) fn snake<T: serde::Serialize>(v: &T) -> String {
    match serde_json::to_value(v) {
        Ok(serde_json::Value::String(s)) => s,
        _ => "other".into(),
    }
}

/// A message to the index thread.
#[derive(Debug)]
pub(crate) enum IMsg {
    /// A new clip (`key`: the recorder's own id for it until the row has one).
    ClipOpen {
        key: u64,
        camera_id: u64,
        cause: ClipCause,
        kind: EventKind,
        by_user: Option<String>,
        start_ms: u64,
        triggers: u32,
        kinds: Vec<EventKind>,
        rec_start_ms: Option<u64>,
    },
    /// Events merged, a manual recording on it, its first frame known.
    ClipUpdate { key: u64, triggers: u32, kinds: Vec<EventKind>, by_user: Option<String>, rec_start_ms: Option<u64> },
    /// The clip is over (sent by the writer after the clip's last file closed).
    ClipClose { key: u64, end_ms: u64, rec_end_ms: Option<u64> },
    /// A file was created (its row has `open` = 1).
    FileOpen { row: u64, clip: u64, camera_id: u64, role: StreamRole, file: String, folder_id: u64, start_90k: u64, codec: String, record: Bytes, width: u32, height: u32, gap_before: bool },
    /// An open file's progress (batched).
    FileProgress { row: u64, end_90k: u64, bytes: u64, frag_index: Vec<u8> },
    /// A file was closed cleanly; retention runs for its camera afterwards.
    FileClose { row: u64, end_90k: u64, bytes: u64, frag_index: Vec<u8>, camera_id: u64 },
    /// One camera event of an open clip (its activity density, V4): batched like the
    /// progress, dropped once the clip has closed.
    Pulse { key: u64, t_ms: u64, kind: EventKind },
    /// The clip's row id, once it is known.
    WaitClip { key: u64, reply: oneshot::Sender<u64> },
    /// Commit everything pending, then answer.
    Flush { reply: oneshot::Sender<()> },
}

/// Most messages kept while nothing can be written (days of a full system volume: what does
/// not fit is indexed again from the files at the next start).
const QUEUE_MAX: usize = 10_000;

struct Progress {
    end_90k: u64,
    bytes: u64,
    frag_index: Vec<u8>,
}

/// The thread's state.
struct Index {
    db: Arc<Mutex<Connection>>,
    storage: Arc<Storage>,
    common: Arc<Common>,
    /// clip key → event id (shared with [`super::Recorder::now`]).
    ids: Arc<Mutex<HashMap<u64, u64>>>,
    /// file key → (recording id, event id)
    rows: HashMap<u64, (i64, Option<i64>)>,
    /// The immediate messages not committed yet: more than one only after a failed commit.
    queue: VecDeque<IMsg>,
    /// The last commit failed (logged once).
    failing: bool,
    pending: HashMap<u64, Progress>,
    /// Pulses waiting for the next commit: (event id, t_ms, kind).
    pulses: Vec<(u64, u64, String)>,
    since: Option<Instant>,
}

/// What a transaction opened and closed, known to the thread only once it is committed: a row
/// id rolled back is given again to another row.
#[derive(Default)]
struct Step {
    clips: HashMap<u64, u64>,
    clips_closed: Vec<u64>,
    rows: HashMap<u64, (i64, Option<i64>)>,
    rows_closed: Vec<u64>,
}

/// Whether the system volume refused it (full, read-only, failing): it may work later.
fn transient(e: &rusqlite::Error) -> bool {
    use rusqlite::ErrorCode::{CannotOpen, DatabaseBusy, DatabaseLocked, DiskFull, ReadOnly, SystemIoFailure};
    matches!(e.sqlite_error_code(), Some(CannotOpen | DatabaseBusy | DatabaseLocked | DiskFull | ReadOnly | SystemIoFailure))
}

/// Starts the index thread.
pub(crate) fn spawn(db: Arc<Mutex<Connection>>, storage: Arc<Storage>, common: Arc<Common>, ids: Arc<Mutex<HashMap<u64, u64>>>) -> Sender<IMsg> {
    let (tx, rx) = std::sync::mpsc::channel();
    let ix = Index { db, storage, common, ids, rows: HashMap::new(), queue: VecDeque::new(), failing: false, pending: HashMap::new(), pulses: Vec::new(), since: None };
    std::thread::Builder::new()
        .name("surv-index".into())
        .spawn(move || ix.run(rx))
        .expect("index thread");
    tx
}

impl Index {
    fn run(mut self, rx: Receiver<IMsg>) {
        loop {
            let msg = match self.since {
                None => rx.recv().map_err(|_| RecvTimeoutError::Disconnected),
                Some(t) => rx.recv_timeout(BATCH.saturating_sub(t.elapsed())),
            };
            match msg {
                Ok(m) => self.handle(m),
                Err(RecvTimeoutError::Timeout) => self.commit(),
                Err(RecvTimeoutError::Disconnected) => {
                    self.commit();
                    return;
                }
            }
        }
    }

    fn handle(&mut self, m: IMsg) {
        match m {
            IMsg::FileProgress { row, end_90k, bytes, frag_index } => {
                self.pending.insert(row, Progress { end_90k, bytes, frag_index });
                if self.since.is_none() {
                    self.since = Some(Instant::now());
                } else if self.since.is_some_and(|t| t.elapsed() >= BATCH) {
                    self.commit();
                }
            }
            IMsg::Pulse { key, t_ms, kind } => {
                let Some(id) = self.id(key) else { return };
                self.pulses.push((id, t_ms, snake(&kind)));
                if self.since.is_none() {
                    self.since = Some(Instant::now());
                }
            }
            IMsg::WaitClip { key, reply } => {
                if self.failing {
                    self.commit(); // somebody waits for the answer
                }
                if let Some(id) = self.ids.lock().unwrap_or_else(|e| e.into_inner()).get(&key) {
                    let _ = reply.send(*id);
                }
            }
            IMsg::Flush { reply } => {
                self.commit();
                let _ = reply.send(());
            }
            other => {
                let closed = match &other {
                    IMsg::FileClose { row, camera_id, .. } => {
                        self.pending.remove(row);
                        Some(*camera_id)
                    }
                    _ => None,
                };
                if self.queue.len() < QUEUE_MAX {
                    self.queue.push_back(other);
                }
                // while it fails, one try every [`BATCH`]: each is the whole queue again, under
                // the index lock
                if !self.failing || self.since.is_none_or(|t| t.elapsed() >= BATCH) {
                    self.commit();
                }
                if let Some(cam) = closed {
                    super::housekeep::camera(&self.db, &self.storage, &self.common, cam, now_ms());
                }
            }
        }
    }

    /// One queued message, inside the transaction.
    fn apply(&self, tx: &Transaction<'_>, step: &mut Step, m: &IMsg) -> rusqlite::Result<()> {
        match m {
            IMsg::ClipOpen { key, camera_id, cause, kind, by_user, start_ms, triggers, kinds, rec_start_ms } => {
                let source = match cause {
                    ClipCause::Manual => Some("manual"),
                    ClipCause::Continuous => Some("continuous"),
                    ClipCause::Event | ClipCause::Unknown => None,
                };
                let kind = if *cause == ClipCause::Event { snake(kind) } else { "other".into() };
                let kinds = serde_json::to_string(&kinds.iter().map(snake).collect::<Vec<_>>()).unwrap_or_else(|_| "[]".into());
                let n = tx.execute(
                    "INSERT INTO event (camera_id, kind, source, start_ms, cause, by_user, triggers, kinds, rec_start_ms) \
                     SELECT ?1, ?2, coalesce(?3, c.driver_events), ?4, ?5, ?6, ?7, ?8, ?9 FROM camera c WHERE c.id = ?1",
                    params![*camera_id as i64, kind, source, *start_ms as i64, snake(cause), by_user, triggers, kinds, rec_start_ms.map(|v| v as i64)],
                )?;
                if n == 1 {
                    step.clips.insert(*key, tx.last_insert_rowid() as u64);
                } else {
                    tracing::warn!("camera {camera_id}: no such camera in the index, clip not kept");
                }
            }
            IMsg::ClipUpdate { key, triggers, kinds, by_user, rec_start_ms } => {
                let Some(id) = self.clip(step, *key) else { return Ok(()) };
                let kinds = serde_json::to_string(&kinds.iter().map(snake).collect::<Vec<_>>()).unwrap_or_else(|_| "[]".into());
                tx.execute(
                    "UPDATE event SET triggers = ?1, kinds = ?2, by_user = coalesce(by_user, ?3), rec_start_ms = coalesce(rec_start_ms, ?4) WHERE id = ?5",
                    params![triggers, kinds, by_user, rec_start_ms.map(|v| v as i64), id as i64],
                )?;
            }
            IMsg::ClipClose { key, end_ms, rec_end_ms } => {
                let Some(id) = self.clip(step, *key) else { return Ok(()) };
                // nothing recorded (stream down): the clip spans its triggers
                tx.execute(
                    "UPDATE event SET end_ms = ?1, rec_end_ms = coalesce(?2, rec_start_ms, start_ms), rec_start_ms = coalesce(rec_start_ms, start_ms), \
                     bytes = (SELECT ifnull(sum(bytes), 0) FROM recording WHERE event_id = ?3) WHERE id = ?3",
                    params![*end_ms as i64, rec_end_ms.map(|v| v as i64), id as i64],
                )?;
                step.clips_closed.push(*key);
            }
            IMsg::FileOpen { row, clip, camera_id, role, file, folder_id, start_90k, codec, record, width, height, gap_before } => {
                let se: Option<i64> = tx
                    .query_row(
                        "SELECT id FROM sample_entry WHERE codec = ?1 AND avcc_hvcc = ?2 AND width = ?3 AND height = ?4",
                        params![codec, record.as_ref(), width, height],
                        |r| r.get(0),
                    )
                    .optional()?;
                let se = match se {
                    Some(s) => s,
                    None => {
                        tx.execute("INSERT INTO sample_entry (codec, avcc_hvcc, width, height) VALUES (?1, ?2, ?3, ?4)", params![codec, record.as_ref(), width, height])?;
                        tx.last_insert_rowid()
                    }
                };
                let ev = self.clip(step, *clip).map(|v| v as i64);
                let role = files::role_str(*role);
                let n = tx.execute(
                    "INSERT INTO recording (camera_id, stream_id, file, start_90k, end_90k, bytes, sample_entry_id, event_id, open, role, gap_before, folder_id) \
                     SELECT ?1, (SELECT id FROM stream WHERE camera_id = ?1 AND role = ?2), ?3, ?4, ?4, 0, ?5, ?6, 1, ?2, ?7, ?8 FROM camera WHERE id = ?1",
                    params![*camera_id as i64, role, file, *start_90k as i64, se, ev, gap_before, *folder_id as i64],
                )?;
                if n == 1 {
                    step.rows.insert(*row, (tx.last_insert_rowid(), ev));
                }
            }
            IMsg::FileClose { row, end_90k, bytes, frag_index, .. } => {
                let Some((id, ev)) = step.rows.get(row).or_else(|| self.rows.get(row)).copied() else { return Ok(()) };
                tx.execute("UPDATE recording SET end_90k = ?1, bytes = ?2, frag_index = ?3, open = 0 WHERE id = ?4", params![*end_90k as i64, *bytes as i64, frag_index, id])?;
                event_bytes(tx, ev)?;
                step.rows_closed.push(*row);
            }
            IMsg::FileProgress { .. } | IMsg::Pulse { .. } | IMsg::WaitClip { .. } | IMsg::Flush { .. } => {}
        }
        Ok(())
    }

    /// The clip's row id, also one opened in this transaction.
    fn clip(&self, step: &Step, key: u64) -> Option<u64> {
        step.clips.get(&key).copied().or_else(|| self.id(key))
    }

    fn id(&self, key: u64) -> Option<u64> {
        self.ids.lock().unwrap_or_else(|e| e.into_inner()).get(&key).copied()
    }

    /// One transaction: the pulses, the open files' progress, the queued messages.
    fn commit(&mut self) {
        self.since = None;
        if self.queue.is_empty() && self.pending.is_empty() && self.pulses.is_empty() {
            return;
        }
        let db = self.db.clone();
        let mut c = db.lock().unwrap_or_else(|e| e.into_inner());
        let mut step = Step::default();
        let r = (|| {
            let tx = c.transaction()?;
            for (ev, t, kind) in &self.pulses {
                tx.execute("INSERT INTO event_pulse (event_id, t_ms, kind) SELECT ?1, ?2, ?3 WHERE EXISTS (SELECT 1 FROM event WHERE id = ?1)", params![*ev as i64, *t as i64, kind])?;
            }
            for (row, p) in &self.pending {
                if let Some((id, ev)) = self.rows.get(row).copied() {
                    tx.execute("UPDATE recording SET end_90k = ?1, bytes = ?2, frag_index = ?3 WHERE id = ?4", params![p.end_90k as i64, p.bytes as i64, p.frag_index, id])?;
                    event_bytes(&tx, ev)?;
                }
            }
            for m in &self.queue {
                match self.apply(&tx, &mut step, m) {
                    // refused for what it says: never again, the others go on
                    Err(e) if !transient(&e) => tracing::warn!("recordings index: {e}"),
                    r => r?,
                }
            }
            tx.commit()
        })();
        match r {
            Ok(()) => {
                self.rows.extend(step.rows);
                for k in step.rows_closed {
                    self.rows.remove(&k);
                }
                // under the index lock: recovery tells the clips being recorded by it
                let mut ids = self.ids.lock().unwrap_or_else(|e| e.into_inner());
                ids.extend(step.clips);
                for k in step.clips_closed {
                    ids.remove(&k);
                }
                if std::mem::take(&mut self.failing) {
                    tracing::info!("recordings index: written again");
                }
            }
            Err(e) if transient(&e) => {
                if !std::mem::replace(&mut self.failing, true) {
                    tracing::warn!("recordings index: {e}: tried again");
                }
                if self.pulses.len() > QUEUE_MAX {
                    self.pulses.clear();
                }
                self.since = Some(Instant::now());
                return;
            }
            Err(e) => tracing::warn!("recordings index: {e}"),
        }
        self.pending.clear();
        self.pulses.clear();
        self.queue.clear();
    }
}

fn event_bytes(tx: &Transaction<'_>, ev: Option<i64>) -> rusqlite::Result<()> {
    if let Some(e) = ev {
        tx.execute("UPDATE event SET bytes = (SELECT ifnull(sum(bytes), 0) FROM recording WHERE event_id = ?1) WHERE id = ?1", [e])?;
    }
    Ok(())
}
