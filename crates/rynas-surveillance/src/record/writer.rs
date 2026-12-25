//! The writer thread of one recordings folder: fMP4 files through `rynas_mp4::Fragmenter`, one
//! `write` per fragment as soon as it is complete (a killed process loses only the fragment
//! being built: the page cache keeps what was written), `fdatasync` every 10 s while a file is
//! open and at its close, files ≤ 60 s (or `max_clip_s`) cut at key frames, rows through the
//! index thread. Idle, it blocks on its channel.
//!
//! The files of one clip share one decode-time origin (the clip's first frame: `tfdt` 0) and
//! continue the `mfhd` sequence numbers, so `api::recordings` serves them joined (the first
//! file whole, the next ones without their init segment). Fragments: one per GOP, at most 3 s
//! while the GOP is unknown or short, 1 s when the camera's GOP is longer than 3 s (the
//! fragment then starts with a non-key frame; how Moonfire NVR and the fMP4 spec allow it).

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex, TryLockError};
use std::time::{Duration, Instant};

use bytes::Bytes;
use rusqlite::Connection;
use rynas_api_types::surveillance::{CameraError, CameraErrorCode, StreamRole, VideoCodec};
use rynas_mp4::{FragmentMode, Fragmenter, ReadyFragment, Track, VideoConfig};
use tokio::sync::{mpsc, oneshot};

use super::files::{self, Frag, FragIndex};
use super::index::{BATCH, IMsg};
use crate::drivers::now_ms;
use crate::media::{Frame, TICKS_PER_MS, TICKS_PER_S, VideoParams};
use crate::storage::{Folder, Storage};

/// Commands queued for the writer (bounded: a slow disk holds the camera tasks back, and
/// their hub receivers lag, which they record as a gap).
pub(crate) const QUEUE: usize = 512;

/// Longest file, seconds.
pub(crate) const FILE_MAX_S: u32 = 60;

#[derive(Debug)]
pub(crate) enum WCmd {
    /// A frame of clip `clip`; `gap`: frames are missing before it (a new file starts).
    Frame { camera_id: u64, role: StreamRole, clip: u64, frame: Arc<Frame>, gap: bool, file_s: u32 },
    /// The camera's open file of clip `clip` closes (a file of another clip stays open: a
    /// replaced camera task's late close must not cut the new task's file); `end_90k`: when
    /// its last frame ends, if known.
    CloseFile { camera_id: u64, clip: u64, end_90k: Option<u64> },
    /// The clip is over (its file closes first); the index closes its row.
    EndClip { camera_id: u64, clip: u64, end_ms: u64 },
    /// The camera was deleted: its folder goes.
    Forget { camera_id: u64 },
    /// Every open file closes; answers when the index committed.
    Flush { reply: oneshot::Sender<()> },
}

/// What the writer shares with the recorder.
#[derive(Debug, Default)]
pub(crate) struct Common {
    pub errors: Mutex<HashMap<u64, CameraError>>,
    pub guard_since: Mutex<Option<u64>>,
    /// Cameras over their own limit with `stop` as their action → since when (Unix ms).
    pub stopped: Mutex<HashMap<u64, u64>>,
    /// Camera → when a folder's rotation last deleted its files.
    pub rotated: Mutex<HashMap<u64, u64>>,
    /// Folder → when its rotation last deleted files.
    pub folder_rotated: Mutex<HashMap<u64, u64>>,
    /// When the daily cleanup last ran.
    pub cleanup_ms: Mutex<Option<u64>>,
    /// Folder → what its deletions freed lately ([`Common::rotate`]).
    pub freed: Mutex<HashMap<u64, Freed>>,
    /// Folder → held while its rotation runs. One lock each: a slow volume, or one with a lot to
    /// delete, must not hold back the recordings of the others.
    pub rotating: Mutex<HashMap<u64, Arc<Mutex<()>>>>,
}

/// How long freed space is waited for: a btrfs commit interval (30 s) and the commit itself.
const FREED_WAIT: Duration = Duration::from_secs(60);

/// Space freed by deletions that the file system may not show yet: btrfs gives it back when it
/// commits. Without it, every guard run until then would delete as much again.
#[derive(Debug, Default)]
pub(crate) struct Freed {
    /// When, and the bytes still to be seen.
    wait: Vec<(Instant, u64)>,
    /// The free space at the last look (`None`: not looked at yet).
    last: Option<u64>,
}

impl Freed {
    fn add(&mut self, bytes: u64, now: Instant) {
        self.wait.retain(|(at, b)| *b > 0 && now.saturating_duration_since(*at) < FREED_WAIT);
        if bytes > 0 {
            self.wait.push((now, bytes));
        }
    }

    /// `free` as the file system says it, plus what it does not show yet.
    fn credit(&mut self, free: u64, now: Instant) -> u64 {
        let mut grown = self.last.map_or(0, |l| free.saturating_sub(l));
        self.last = Some(free);
        for (_, b) in &mut self.wait {
            let n = grown.min(*b);
            *b -= n;
            grown -= n;
        }
        self.add(0, now);
        self.wait.iter().fold(free, |f, (_, b)| f.saturating_add(*b))
    }
}

fn lk<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl Common {
    /// Whether camera `cam` is stopped at its own limit.
    pub(crate) fn is_stopped(&self, cam: u64) -> bool {
        lk(&self.stopped).contains_key(&cam)
    }

    /// A camera's retention outcome: stopped (with its error) while over its limit with
    /// `stop`, recording again once under it.
    pub(crate) fn note_retained(&self, cam: u64, r: files::Retained) {
        if !r.freed.is_empty() {
            let mut all = lk(&self.freed);
            for (folder, bytes) in r.freed {
                all.entry(folder).or_default().add(bytes, Instant::now());
            }
        }
        if r.over {
            let fresh = lk(&self.stopped).insert(cam, now_ms()).is_none();
            if fresh || lk(&self.errors).get(&cam).is_none_or(|e| e.code != CameraErrorCode::LimitReached) {
                self.set_error(cam, CameraErrorCode::LimitReached, "the camera reached its own retention limit and stops recording until it is back under it".into());
            }
        } else if lk(&self.stopped).remove(&cam).is_some() {
            tracing::info!("camera {cam}: back under its retention limit, recording again");
            let mut e = lk(&self.errors);
            if e.get(&cam).is_some_and(|x| x.code == CameraErrorCode::LimitReached) {
                e.remove(&cam);
            }
        }
    }

    /// [`files::guard`] of `folder`, one run at a time (its writer and the cleanup may ask
    /// together), counting the space of the last deletions the file system does not show yet.
    pub(crate) fn rotate(&self, db: &Mutex<Connection>, folder: &Folder, root: &Path, bytes_per_s: u64, now_ms: u64, space: &dyn Fn(&Path) -> Option<(u64, u64)>) -> Result<files::Guarded, String> {
        let one = self.rotation_of(folder.id);
        let _run = lk(&one);
        self.rotate_now(db, folder, root, bytes_per_s, now_ms, space)
    }

    /// [`Common::rotate`] for the folder's writer, which never waits: `None` while a run of the
    /// cleanup is on, which does the same work.
    pub(crate) fn try_rotate(&self, db: &Mutex<Connection>, folder: &Folder, root: &Path, bytes_per_s: u64, now_ms: u64, space: &dyn Fn(&Path) -> Option<(u64, u64)>) -> Option<Result<files::Guarded, String>> {
        let one = self.rotation_of(folder.id);
        let _run = match one.try_lock() {
            Ok(g) => g,
            Err(TryLockError::Poisoned(e)) => e.into_inner(),
            Err(TryLockError::WouldBlock) => return None,
        };
        Some(self.rotate_now(db, folder, root, bytes_per_s, now_ms, space))
    }

    fn rotation_of(&self, folder: u64) -> Arc<Mutex<()>> {
        lk(&self.rotating).entry(folder).or_default().clone()
    }

    fn rotate_now(&self, db: &Mutex<Connection>, folder: &Folder, root: &Path, bytes_per_s: u64, now_ms: u64, space: &dyn Fn(&Path) -> Option<(u64, u64)>) -> Result<files::Guarded, String> {
        let late = crate::storage::frees_late(root);
        // `freed` only for a moment: the index thread and the other folders use it too
        let seen = space(root).map(|(total, free)| (total, if late { lk(&self.freed).entry(folder.id).or_default().credit(free, Instant::now()) } else { free }));
        let g = files::guard(db, folder, root, bytes_per_s, now_ms, |_| seen)?;
        if late {
            lk(&self.freed).entry(folder.id).or_default().add(g.bytes, Instant::now());
        }
        self.note_guard(folder.id, &g);
        Ok(g)
    }

    /// A folder's rotation outcome.
    fn note_guard(&self, folder: u64, g: &files::Guarded) {
        if g.deleted == 0 {
            return;
        }
        let now = now_ms();
        *lk(&self.guard_since) = Some(now);
        lk(&self.folder_rotated).insert(folder, now);
        let mut r = lk(&self.rotated);
        for c in &g.cameras {
            r.insert(*c, now);
        }
    }

    /// A camera deleted: nothing of it is kept.
    pub(crate) fn forget(&self, cam: u64) {
        self.clear_error(cam);
        lk(&self.stopped).remove(&cam);
        lk(&self.rotated).remove(&cam);
    }

    pub(crate) fn set_error(&self, cam: u64, code: CameraErrorCode, message: String) {
        let mut e = self.errors.lock().unwrap_or_else(|e| e.into_inner());
        if e.get(&cam).is_none_or(|x| x.code != code) {
            tracing::warn!("camera {cam}: recording: {message}");
        }
        e.insert(cam, CameraError { code, message, at_ms: now_ms() });
    }

    pub(crate) fn clear_error(&self, cam: u64) {
        self.errors.lock().unwrap_or_else(|e| e.into_inner()).remove(&cam);
    }
}

struct ClipW {
    camera_id: u64,
    origin: u64,
    next_seq: u32,
    /// Last frame time written, end of the last fragment (absolute 90 kHz).
    last_90k: Option<u64>,
    end_90k: Option<u64>,
}

struct Open {
    clip: u64,
    row: u64,
    file: File,
    path: PathBuf,
    frag: Fragmenter<Bytes>,
    params: Arc<VideoParams>,
    start_90k: u64,
    end_90k: u64,
    bytes: u64,
    index: FragIndex,
    last_sync: Instant,
    dirty: bool,
}

struct Writer {
    root: PathBuf,
    /// The folder's id (its limits are read from `storage` at each guard run).
    folder_id: u64,
    storage: Arc<Storage>,
    db: Arc<Mutex<Connection>>,
    idx: Sender<IMsg>,
    common: Arc<Common>,
    files: HashMap<u64, Open>,
    clips: HashMap<u64, ClipW>,
    /// camera → (last key frame, measured GOP), 90 kHz
    gop: HashMap<u64, (u64, Option<u64>)>,
    /// camera → bytes per second of its last file
    rate: HashMap<u64, u64>,
    forgotten: HashSet<u64>,
    next_row: u64,
    last_guard: Instant,
}

/// Starts the writer thread of folder `folder_id` at `root`.
pub(crate) fn spawn(root: PathBuf, folder_id: u64, storage: Arc<Storage>, db: Arc<Mutex<Connection>>, idx: Sender<IMsg>, common: Arc<Common>) -> mpsc::Sender<WCmd> {
    let (tx, rx) = mpsc::channel(QUEUE);
    let w = Writer {
        root,
        folder_id,
        storage,
        db,
        idx,
        common,
        files: HashMap::new(),
        clips: HashMap::new(),
        gop: HashMap::new(),
        rate: HashMap::new(),
        forgotten: HashSet::new(),
        next_row: 1,
        last_guard: Instant::now(),
    };
    std::thread::Builder::new().name("surv-writer".into()).spawn(move || w.run(rx)).expect("writer thread");
    tx
}

fn same_params(a: &Arc<VideoParams>, b: &Arc<VideoParams>) -> bool {
    Arc::ptr_eq(a, b) || **a == **b
}

fn video_config(p: &VideoParams) -> Result<VideoConfig, String> {
    match p.codec {
        VideoCodec::H264 => rynas_mp4::h264::AvcConfig::from_record(&p.record).map(VideoConfig::H264).map_err(|e| e.to_string()),
        VideoCodec::H265 => rynas_mp4::h265::HevcConfig::from_record(&p.record).map(VideoConfig::H265).map_err(|e| e.to_string()),
        other => Err(format!("{other:?} is not recorded")),
    }
}

impl Writer {
    fn run(mut self, mut rx: mpsc::Receiver<WCmd>) {
        while let Some(cmd) = rx.blocking_recv() {
            match cmd {
                WCmd::Frame { camera_id, role, clip, frame, gap, file_s } => self.frame(camera_id, role, clip, frame, gap, file_s),
                WCmd::CloseFile { camera_id, clip, end_90k } => {
                    if self.files.get(&camera_id).is_some_and(|o| o.clip == clip)
                        && let Some(o) = self.files.remove(&camera_id)
                    {
                        self.close(camera_id, o, end_90k);
                    }
                }
                WCmd::EndClip { camera_id, clip, end_ms } => {
                    if self.files.get(&camera_id).is_some_and(|o| o.clip == clip)
                        && let Some(o) = self.files.remove(&camera_id)
                    {
                        self.close(camera_id, o, None);
                    }
                    let rec_end = self.clips.remove(&clip).and_then(|c| c.end_90k).map(|t| t / TICKS_PER_MS);
                    let _ = self.idx.send(IMsg::ClipClose { key: clip, end_ms, rec_end_ms: rec_end });
                }
                WCmd::Forget { camera_id } => {
                    self.forgotten.insert(camera_id);
                    if let Some(o) = self.files.remove(&camera_id) {
                        drop(o.file);
                    }
                    self.clips.retain(|_, c| c.camera_id != camera_id);
                    self.gop.remove(&camera_id);
                    self.rate.remove(&camera_id);
                    let dir = self.root.join(camera_id.to_string());
                    match std::fs::remove_dir_all(&dir) {
                        Ok(()) => files::sync_dir(&self.root),
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                        Err(e) => tracing::warn!("{}: {e}", dir.display()),
                    }
                    self.common.forget(camera_id);
                }
                WCmd::Flush { reply } => {
                    let cams: Vec<u64> = self.files.keys().copied().collect();
                    for c in cams {
                        if let Some(o) = self.files.remove(&c) {
                            self.close(c, o, None);
                        }
                    }
                    let _ = self.idx.send(IMsg::Flush { reply });
                }
            }
        }
        // the recorder is gone: close what is open
        let cams: Vec<u64> = self.files.keys().copied().collect();
        for c in cams {
            if let Some(o) = self.files.remove(&c) {
                self.close(c, o, None);
            }
        }
    }

    fn frame(&mut self, cam: u64, role: StreamRole, clip: u64, f: Arc<Frame>, gap: bool, file_s: u32) {
        if self.forgotten.contains(&cam) {
            return;
        }
        if f.key {
            // measured inside one file: between two clips it would be the time without footage
            let same = !gap && self.files.get(&cam).is_some_and(|o| o.clip == clip);
            let g = self.gop.entry(cam).or_insert((f.time_90k, None));
            *g = (f.time_90k, if same && f.time_90k > g.0 { Some(f.time_90k - g.0) } else { g.1 });
        }
        let cw = self.clips.entry(clip).or_insert(ClipW { camera_id: cam, origin: f.time_90k, next_seq: 1, last_90k: None, end_90k: None });
        if cw.last_90k.is_some_and(|l| f.time_90k <= l) {
            return; // never back in time inside a clip
        }
        let limit = files::secs_90k(file_s.clamp(1, FILE_MAX_S));
        let rotate = match self.files.get(&cam) {
            None => true,
            Some(o) => o.clip != clip || gap || !same_params(&o.params, &f.params) || (f.key && f.time_90k.saturating_sub(o.start_90k) >= limit),
        };
        if rotate {
            if let Some(o) = self.files.remove(&cam) {
                let contiguous = o.clip == clip && !gap;
                self.close(cam, o, contiguous.then_some(f.time_90k));
            }
            if !f.key {
                return; // a file starts at a key frame
            }
            if self.common.is_stopped(cam) {
                // at its own limit with `stop`: no new file (the error is set by retention)
                return;
            }
            match self.open(cam, role, clip, &f, gap) {
                Ok(o) => {
                    self.files.insert(cam, o);
                }
                Err((code, e)) => {
                    self.common.set_error(cam, code, e);
                    return;
                }
            }
        }
        let Some(cw) = self.clips.get_mut(&clip) else { return };
        let origin = cw.origin;
        cw.last_90k = Some(f.time_90k);
        let Some(o) = self.files.get_mut(&cam) else { return };
        match o.frag.push_video(f.data.clone(), f.time_90k - origin, f.key) {
            Ok(Some(ready)) => {
                if let Err(e) = self.write(cam, clip, ready) {
                    self.fail(cam, e);
                }
            }
            Ok(None) => {}
            Err(e) => tracing::warn!("camera {cam}: frame not recorded: {e}"),
        }
    }

    /// A new file for `clip` starting with key frame `f`.
    fn open(&mut self, cam: u64, role: StreamRole, clip: u64, f: &Frame, gap: bool) -> Result<Open, (CameraErrorCode, String)> {
        // frames are missing also after a failed write, a full disk or the camera's own limit:
        // the timeline must not draw footage over that time
        let gap = gap || self.clips.get(&clip).and_then(|c| c.end_90k).is_some_and(|end| f.time_90k > end + TICKS_PER_S);
        let cfg = video_config(&f.params).map_err(|e| (CameraErrorCode::StreamFailed, e))?;
        let init = rynas_mp4::init_segment(&[Track::video(1, cfg)]).map_err(|e| (CameraErrorCode::StreamFailed, e.to_string()))?;
        let room = self.run_guard(cam, true);
        let mut start_ms = f.time_90k / TICKS_PER_MS;
        let mut vanished = false;
        let (rel, path, mut file) = loop {
            let rel = files::rel_path(cam, role, start_ms);
            let path = self.root.join(&rel);
            let dir = path.parent().map(PathBuf::from).unwrap_or_else(|| self.root.clone());
            files::make_dirs(&self.root, &dir).map_err(|e| (CameraErrorCode::NoStorage, format!("{}: {e}", dir.display())))?;
            match File::options().write(true).create_new(true).open(&path) {
                Ok(file) => {
                    files::sync_dir(&dir);
                    break (rel, path, file);
                }
                // a name taken (a clock step back): the next millisecond
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => start_ms += 1,
                // retention (index thread) removed the day's folder it had just emptied: once more
                Err(e) if e.kind() == std::io::ErrorKind::NotFound && !vanished => vanished = true,
                Err(e) => return Err((code_of(&e), format!("{}: {e}", path.display()))),
            }
        };
        if let Err(e) = file.write_all(&init) {
            let _ = std::fs::remove_file(&path);
            return Err((code_of(&e), format!("{}: {e}", path.display())));
        }
        // cleared only now: a disk that stays full keeps its error (and logs it once), not
        // once per key frame
        if room {
            self.common.clear_error(cam);
        }
        let gop = self.gop.get(&cam).and_then(|g| g.1);
        let max = if gop.is_some_and(|g| g > 3 * TICKS_PER_S) { TICKS_PER_S } else { 3 * TICKS_PER_S };
        let mut frag = Fragmenter::new(1, FragmentMode::PerGop { max_duration: Some(max as u32) });
        let cw = self.clips.get(&clip).map(|c| c.next_seq).unwrap_or(1);
        frag.set_next_sequence(cw);
        let row = self.next_row;
        self.next_row += 1;
        let p = &f.params;
        let _ = self.idx.send(IMsg::FileOpen {
            row,
            clip,
            camera_id: cam,
            role,
            file: rel,
            folder_id: self.folder_id,
            start_90k: f.time_90k,
            codec: super::index::snake(&p.codec),
            record: p.record.clone(),
            width: p.width,
            height: p.height,
            gap_before: gap,
        });
        Ok(Open {
            clip,
            row,
            file,
            path,
            frag,
            params: f.params.clone(),
            start_90k: f.time_90k,
            end_90k: f.time_90k,
            bytes: init.len() as u64,
            index: FragIndex::new(init.len() as u64),
            last_sync: Instant::now(),
            dirty: true,
        })
    }

    /// Writes a fragment of the camera's open file (one vectored write).
    fn write(&mut self, cam: u64, clip: u64, ready: ReadyFragment<Bytes>) -> std::io::Result<()> {
        let Some(o) = self.files.get_mut(&cam) else { return Ok(()) };
        ready.write_to(&mut o.file).map_err(|e| match e {
            rynas_mp4::Error::Io(io) => io,
            other => std::io::Error::other(other.to_string()),
        })?;
        let origin = self.clips.get(&clip).map_or(0, |c| c.origin);
        o.index.push(Frag { offset: o.bytes, len: ready.len(), start: ready.start_time, duration: ready.duration, key: ready.keyframe });
        o.bytes += ready.len();
        o.end_90k = origin + ready.start_time + ready.duration;
        o.dirty = true;
        if let Some(c) = self.clips.get_mut(&clip) {
            c.next_seq = ready.sequence.wrapping_add(1).max(1);
            c.end_90k = Some(o.end_90k);
        }
        if o.last_sync.elapsed() >= BATCH {
            o.file.sync_data()?;
            o.last_sync = Instant::now();
            o.dirty = false;
            let _ = self.idx.send(IMsg::FileProgress { row: o.row, end_90k: o.end_90k, bytes: o.bytes, frag_index: o.index.bytes() });
            self.run_guard(cam, false);
        }
        Ok(())
    }

    /// A write failed: the file is cut back to its last whole fragment and closed; the next
    /// key frame tries a new file.
    fn fail(&mut self, cam: u64, e: std::io::Error) {
        let Some(o) = self.files.remove(&cam) else { return };
        self.common.set_error(cam, code_of(&e), format!("{}: {e}", o.path.display()));
        let _ = o.file.set_len(o.bytes);
        let _ = o.file.sync_data();
        self.finish_row(cam, &o);
    }

    /// Finishes the camera's file: the last fragment (its last frame ending at `end_90k` when
    /// the next frame follows on), `fdatasync`, the row closed.
    fn close(&mut self, cam: u64, mut o: Open, end_90k: Option<u64>) {
        let origin = self.clips.get(&o.clip).map_or(o.start_90k, |c| c.origin);
        match o.frag.finish(end_90k.map(|e| e.saturating_sub(origin))) {
            Ok(Some(ready)) => {
                let clip = o.clip;
                let seq = ready.sequence;
                let r = ready.write_to(&mut o.file);
                match r {
                    Ok(()) => {
                        o.index.push(Frag { offset: o.bytes, len: ready.len(), start: ready.start_time, duration: ready.duration, key: ready.keyframe });
                        o.bytes += ready.len();
                        o.end_90k = origin + ready.start_time + ready.duration;
                        if let Some(c) = self.clips.get_mut(&clip) {
                            c.next_seq = seq.wrapping_add(1).max(1);
                            c.end_90k = Some(o.end_90k);
                        }
                    }
                    Err(e) => {
                        tracing::warn!("{}: {e}", o.path.display());
                        let _ = o.file.set_len(o.bytes);
                    }
                }
                o.dirty = true;
            }
            Ok(None) => {}
            Err(e) => tracing::warn!("{}: last fragment: {e}", o.path.display()),
        }
        if o.dirty
            && let Err(e) = o.file.sync_data()
        {
            tracing::warn!("{}: {e}", o.path.display());
        }
        let secs = (o.end_90k.saturating_sub(o.start_90k) / TICKS_PER_S).max(1);
        self.rate.insert(cam, o.bytes / secs);
        self.finish_row(cam, &o);
    }

    fn finish_row(&self, cam: u64, o: &Open) {
        let _ = self.idx.send(IMsg::FileClose { row: o.row, end_90k: o.end_90k, bytes: o.bytes, frag_index: o.index.bytes(), camera_id: cam });
    }

    /// The disk-full guard before a file opens (`opening`) and at each 10 s batch; `false`
    /// when it could not free enough space (the camera's error is then `DiskFull`).
    fn run_guard(&mut self, cam: u64, opening: bool) -> bool {
        if !opening && self.last_guard.elapsed() < BATCH {
            return true;
        }
        self.last_guard = Instant::now();
        let rate: u64 = self.rate.values().sum();
        let folder = self.storage.folder(self.folder_id).unwrap_or_else(|| Folder::plain(self.folder_id, &self.root, ""));
        match self.common.try_rotate(&self.db, &folder, &self.root, rate, now_ms(), &crate::storage::space) {
            None => true,
            Some(Ok(g)) => {
                if !g.ok {
                    self.common.set_error(cam, CameraErrorCode::DiskFull, "the recordings folder is full (free-space margin or size cap) and nothing more can be deleted".into());
                }
                g.ok
            }
            Some(Err(e)) => {
                tracing::warn!("disk-full guard: {e}");
                true
            }
        }
    }
}

fn code_of(e: &std::io::Error) -> CameraErrorCode {
    if e.raw_os_error() == Some(nix::libc::ENOSPC) || e.kind() == std::io::ErrorKind::StorageFull {
        CameraErrorCode::DiskFull
    } else {
        CameraErrorCode::NoStorage
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A rotation that takes long holds back only its own folder, and its writer does not wait.
    #[test]
    fn a_rotation_does_not_hold_back_the_other_folders() {
        let c = Common::default();
        let db = Mutex::new(Connection::open_in_memory().unwrap());
        let room = |_: &Path| Some((1_000_000_000_000u64, 900_000_000_000u64));
        let root = Path::new("/nonexistent");
        let one = c.rotation_of(1);
        let run = lk(&one);
        assert!(c.try_rotate(&db, &Folder::plain(1, root, "a"), root, 0, 0, &room).is_none());
        assert!(c.rotate(&db, &Folder::plain(2, root, "b"), root, 0, 0, &room).unwrap().ok);
        drop(run);
        assert!(c.try_rotate(&db, &Folder::plain(1, root, "a"), root, 0, 0, &room).unwrap().unwrap().ok);
    }

    /// btrfs shows the space of deleted files as free only when it commits: until then the
    /// guard counts it, and no longer than [`FREED_WAIT`].
    #[test]
    fn space_freed_but_not_shown_yet_is_counted_once() {
        let t = Instant::now();
        let at = |s: u64| t + Duration::from_secs(s);
        let mut f = Freed::default();
        assert_eq!(f.credit(1000, at(0)), 1000, "nothing deleted: as the file system says");
        f.add(500, at(0));
        assert_eq!(f.credit(900, at(10)), 1400, "not shown yet (100 written meanwhile)");
        f.add(200, at(10));
        assert_eq!(f.credit(1300, at(20)), 1600, "400 shown: 100 and 200 to come");
        assert_eq!(f.credit(1600, at(30)), 1600, "all shown");
        f.add(300, at(30));
        assert_eq!(f.credit(1500, at(89)), 1800);
        assert_eq!(f.credit(1500, at(91)), 1500, "waited long enough: it is not coming back");
        // a camera's own limit deleted before the first look at the folder
        let mut f = Freed::default();
        f.add(300, at(0));
        assert_eq!(f.credit(1000, at(1)), 1300);
    }
}
