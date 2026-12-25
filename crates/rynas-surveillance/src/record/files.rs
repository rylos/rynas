//! The recordings folder's layout and housekeeping (`docs/surveillance/01-architecture.md` §6
//! and §8): file names, the folder's meta file (`.rynas-surv-meta`, `flock` against two
//! writers), the per-fragment index stored in `recording.frag_index`, and the deletions of
//! retention and of the disk-full guard (whole files, oldest first, locked ones never).

use std::collections::{BTreeSet, HashSet};
use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use rusqlite::{Connection, OptionalExtension, params};
use rynas_api_types::surveillance::{StorageMargin, StreamRole};
use serde::{Deserialize, Serialize};

use crate::media::{TICKS_PER_MS, TICKS_PER_S};
use crate::storage::{Folder, Roots};

/// The meta file at the folder's root.
pub(crate) const META: &str = ".rynas-surv-meta";
/// The index's identity in its `meta` table (the meta file names it).
pub(crate) const INDEX_UUID: &str = "rec_index_uuid";
/// The folder's identity, as last seen by this index.
pub(crate) const DIR_UUID: &str = "rec_dir_uuid";

pub(crate) fn role_str(r: StreamRole) -> &'static str {
    match r {
        StreamRole::Main => "main",
        StreamRole::Sub => "sub",
    }
}

/// Unix days → (year, month, day) (H. Hinnant's civil-from-days).
fn civil(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (yoe + era * 400 + i64::from(m <= 2), m, d)
}

/// `<camera_id>/<main|sub>/YYYY/MM/DD/HHMMSS-<start_ms>.mp4` (UTC), relative to the folder.
pub(crate) fn rel_path(camera_id: u64, role: StreamRole, start_ms: u64) -> String {
    let secs = (start_ms / 1000) as i64;
    let (days, rem) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    let (y, m, d) = civil(days);
    format!("{camera_id}/{}/{y:04}/{m:02}/{d:02}/{:02}{:02}{:02}-{start_ms}.mp4", role_str(role), rem / 3600, rem % 3600 / 60, rem % 60)
}

/// The camera, role and start (ms) a file's relative path names.
pub(crate) fn parse_rel(rel: &str) -> Option<(u64, StreamRole, u64)> {
    let parts: Vec<&str> = rel.split('/').collect();
    let [cam, role, y, m, d, name] = parts[..] else { return None };
    let cam = cam.parse().ok()?;
    let role = match role {
        "main" => StreamRole::Main,
        "sub" => StreamRole::Sub,
        _ => return None,
    };
    if y.len() != 4 || m.len() != 2 || d.len() != 2 || ![y, m, d].iter().all(|s| s.bytes().all(|b| b.is_ascii_digit())) {
        return None;
    }
    let start = name.strip_suffix(".mp4")?.split_once('-')?.1.parse().ok()?;
    Some((cam, role, start))
}

/// `fsync` of a folder (a created or removed entry is durable).
pub(crate) fn sync_dir(dir: &Path) {
    if let Err(e) = File::open(dir).and_then(|d| d.sync_all()) {
        tracing::debug!("{}: fsync: {e}", dir.display());
    }
}

/// Creates `dir` and its missing parents below `root` (which must exist), then syncs the parent of every folder it made.
pub(crate) fn make_dirs(root: &Path, dir: &Path) -> std::io::Result<()> {
    if dir.is_dir() {
        return Ok(());
    }
    if !root.is_dir() {
        // its volume is gone: a folder made here would be on the system disk
        return Err(std::io::Error::new(std::io::ErrorKind::NotFound, format!("{}: not there", root.display())));
    }
    let mut missing = Vec::new();
    let mut p = dir;
    while !p.is_dir() && p.starts_with(root) && p != root {
        missing.push(p.to_path_buf());
        match p.parent() {
            Some(q) => p = q,
            None => break,
        }
    }
    std::fs::create_dir_all(dir)?;
    for m in missing.iter().rev() {
        if let Some(parent) = m.parent() {
            sync_dir(parent);
        }
    }
    Ok(())
}

/// A random 128-bit id, hex.
pub(crate) fn new_uuid() -> String {
    let mut b = [0u8; 16];
    if getrandom::fill(&mut b).is_err() {
        // never in practice; time-based is still unique enough for a folder identity
        b[..16].copy_from_slice(&(crate::media::now_90k() as u128).to_le_bytes());
    }
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// The meta file's content.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Meta {
    pub dir: String,
    pub index: String,
}

pub(crate) fn read_meta(root: &Path) -> Result<Option<Meta>, String> {
    let p = root.join(META);
    match std::fs::read(&p) {
        Ok(b) => Ok(serde_json::from_slice(&b).ok()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("{}: {e}", p.display())),
    }
}

/// Writes the meta file (temporary file, `fsync`, rename, folder `fsync`).
pub(crate) fn write_meta(root: &Path, m: &Meta) -> Result<(), String> {
    let tmp = root.join(format!("{META}.tmp"));
    let body = serde_json::to_vec(m).map_err(|e| e.to_string())?;
    (|| {
        let mut f = File::create(&tmp)?;
        f.write_all(&body)?;
        f.sync_all()?;
        std::fs::rename(&tmp, root.join(META))
    })()
    .map_err(|e| format!("{}: {e}", root.join(META).display()))?;
    sync_dir(root);
    Ok(())
}

pub(crate) fn db_meta(c: &Connection, key: &str) -> Option<String> {
    c.query_row("SELECT value FROM meta WHERE key = ?1", [key], |r| r.get(0)).optional().ok().flatten()
}

pub(crate) fn set_db_meta(c: &Connection, key: &str, value: &str) -> Result<(), String> {
    c.execute("INSERT INTO meta (key, value) VALUES (?1, ?2) ON CONFLICT (key) DO UPDATE SET value = excluded.value", params![key, value]).map(|_| ()).map_err(|e| e.to_string())
}

/// The exclusive lock on a folder's meta file, held while this process writes there.
pub(crate) type FolderLock = nix::fcntl::Flock<File>;

/// Takes the folder's lock. `create`: makes the meta file (and the index's identity) when
/// missing and writes the index's identity into it when it names another index; without it,
/// a missing meta file gives `Ok(None)` and nothing is written.
pub(crate) fn claim(root: &Path, db: &Mutex<Connection>, create: bool) -> Result<Option<FolderLock>, String> {
    let p = root.join(META);
    let current = read_meta(root)?;
    if current.is_none() && !create {
        return Ok(None);
    }
    if create {
        let c = db.lock().unwrap_or_else(|e| e.into_inner());
        let index = match db_meta(&c, INDEX_UUID) {
            Some(i) => i,
            None => {
                let i = new_uuid();
                set_db_meta(&c, INDEX_UUID, &i)?;
                i
            }
        };
        let want = Meta { dir: current.as_ref().map_or_else(new_uuid, |m| m.dir.clone()), index };
        if current.as_ref() != Some(&want) {
            write_meta(root, &want)?;
        }
        if db_meta(&c, DIR_UUID).as_deref() != Some(&want.dir) {
            set_db_meta(&c, DIR_UUID, &want.dir)?;
        }
    }
    let f = File::open(&p).map_err(|e| format!("{}: {e}", p.display()))?;
    nix::fcntl::Flock::lock(f, nix::fcntl::FlockArg::LockExclusiveNonblock)
        .map(Some)
        .map_err(|(_, e)| format!("{}: another process writes this recordings folder ({e})", root.display()))
}

// --- the fragment index (`recording.frag_index`) ----------------------------------------------

/// One fragment of a file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) struct Frag {
    /// Byte offset in the file.
    pub offset: u64,
    pub len: u64,
    /// Decode time (`tfdt`, 90 kHz from the clip's first frame).
    pub start: u64,
    pub duration: u64,
    pub key: bool,
}

fn put_varint(out: &mut Vec<u8>, mut v: u64) {
    while v >= 0x80 {
        out.push((v as u8) | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

fn get_varint(b: &[u8], pos: &mut usize) -> Option<u64> {
    let mut v = 0u64;
    for shift in (0..64).step_by(7) {
        let x = *b.get(*pos)?;
        *pos += 1;
        v |= u64::from(x & 0x7f) << shift;
        if x & 0x80 == 0 {
            return Some(v);
        }
    }
    None
}

/// Builds `recording.frag_index`. Encoding (LEB128 varints): version `1`, the init segment's
/// length, the first fragment's `tfdt`; then per fragment `len << 1 | key`, the gap from the
/// previous fragment's end to its `tfdt` (0 when contiguous) and its duration. Offsets follow
/// from the init length and the lengths.
#[derive(Debug, Clone, Default)]
pub(crate) struct FragIndex {
    buf: Vec<u8>,
    end: u64,
}

impl FragIndex {
    pub(crate) fn new(init_len: u64) -> Self {
        let mut buf = vec![1];
        put_varint(&mut buf, init_len);
        Self { buf, end: 0 }
    }

    pub(crate) fn push(&mut self, f: Frag) {
        if self.first_missing() {
            put_varint(&mut self.buf, f.start);
            self.end = f.start;
        }
        put_varint(&mut self.buf, (f.len << 1) | u64::from(f.key));
        put_varint(&mut self.buf, f.start.saturating_sub(self.end));
        put_varint(&mut self.buf, f.duration);
        self.end = f.start + f.duration;
    }

    fn first_missing(&self) -> bool {
        // version + init length only: the first tfdt is not written yet
        let mut pos = 1;
        get_varint(&self.buf, &mut pos).is_some() && pos == self.buf.len()
    }

    pub(crate) fn bytes(&self) -> Vec<u8> {
        self.buf.clone()
    }

    pub(crate) fn from_scan(idx: &rynas_mp4::reader::FileIndex) -> Self {
        let mut f = Self::new(idx.init.len);
        let vid = idx.init.video_track().map(|t| t.id);
        for fr in &idx.fragments {
            let Some(t) = vid.and_then(|v| fr.track(v)) else { continue };
            f.push(Frag { offset: fr.offset, len: fr.len, start: t.start, duration: t.duration, key: t.keyframe });
        }
        f
    }
}

/// Reads `recording.frag_index` back (`None`: not this encoding). Playback (V4) reads it.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn decode_frag_index(b: &[u8]) -> Option<Vec<Frag>> {
    if b.first() != Some(&1) {
        return None;
    }
    let mut pos = 1;
    let mut offset = get_varint(b, &mut pos)?;
    let mut out = Vec::new();
    if pos == b.len() {
        return Some(out);
    }
    let mut end = get_varint(b, &mut pos)?;
    while pos < b.len() {
        let lk = get_varint(b, &mut pos)?;
        let gap = get_varint(b, &mut pos)?;
        let duration = get_varint(b, &mut pos)?;
        let start = end + gap;
        out.push(Frag { offset, len: lk >> 1, start, duration, key: lk & 1 == 1 });
        offset += lk >> 1;
        end = start + duration;
    }
    Some(out)
}

// --- deletions ----------------------------------------------------------------------------------

/// A file retention or the guard may delete.
#[derive(Debug, Clone)]
pub(crate) struct FileRow {
    pub id: i64,
    pub file: String,
    pub bytes: u64,
    pub camera_id: u64,
    pub event_id: Option<i64>,
    pub start_ms: u64,
    pub end_ms: u64,
    /// The recordings folder it is in.
    pub folder_id: u64,
}

/// A protected range of the `lock` table.
#[derive(Debug, Clone)]
pub(crate) struct LockRange {
    pub cameras: Vec<u64>,
    pub from_ms: u64,
    pub to_ms: u64,
}

impl LockRange {
    /// Whether the lock covers camera `camera` anywhere in `[from_ms, to_ms]`.
    pub(crate) fn covers(&self, camera: u64, from_ms: u64, to_ms: u64) -> bool {
        (self.cameras.is_empty() || self.cameras.contains(&camera)) && from_ms <= self.to_ms && to_ms >= self.from_ms
    }
}

/// The locks unexpired at `now_ms`.
pub(crate) fn locks(c: &Connection, now_ms: u64) -> Result<Vec<LockRange>, String> {
    let mut st = c.prepare("SELECT camera_ids, from_ms, to_ms, expires_ms FROM lock").map_err(|e| e.to_string())?;
    let rows = st
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?, r.get::<_, i64>(2)?, r.get::<_, Option<i64>>(3)?)))
        .map_err(|e| e.to_string())?;
    let mut out = Vec::new();
    for r in rows {
        let (cams, from, to, exp) = r.map_err(|e| e.to_string())?;
        if exp.is_some_and(|e| (e as u64) <= now_ms) {
            continue;
        }
        out.push(LockRange { cameras: serde_json::from_str(&cams).unwrap_or_default(), from_ms: from as u64, to_ms: to as u64 });
    }
    Ok(out)
}

fn protected(l: &[LockRange], f: &FileRow) -> bool {
    l.iter().any(|r| r.covers(f.camera_id, f.start_ms, f.end_ms))
}

/// Which files a deletion looks at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Scope {
    /// One camera's, in every folder.
    Camera(u64),
    /// Every camera's in one folder.
    Folder(u64),
}

const ROW_COLS: &str = "id, file, bytes, camera_id, event_id, start_90k, end_90k, folder_id";

/// Closed, unlocked files of `scope`, oldest first, not in a lock, for as long as `take` wants
/// more (the index keeps this order: the rows after the last one wanted are never read).
fn candidates(c: &Connection, scope: Scope, now_ms: u64, mut take: impl FnMut(&FileRow) -> bool) -> Result<Vec<FileRow>, String> {
    let l = locks(c, now_ms)?;
    let (cond, v) = match scope {
        Scope::Camera(id) => ("camera_id = ?1", id),
        Scope::Folder(id) => ("folder_id = ?1", id),
    };
    let mut st = c.prepare(&format!("SELECT {ROW_COLS} FROM recording WHERE open = 0 AND locked = 0 AND {cond} ORDER BY start_90k, id")).map_err(|e| e.to_string())?;
    let rows = st.query_map([v as i64], file_row).map_err(|e| e.to_string())?;
    let mut out = Vec::new();
    for r in rows {
        let r = r.map_err(|e| e.to_string())?;
        if protected(&l, &r) {
            continue;
        }
        if !take(&r) {
            break;
        }
        out.push(r);
    }
    Ok(out)
}

/// The files of clip `event_id` (open ones too: [`delete_files`] leaves those).
pub(crate) fn clip_rows(c: &Connection, event_id: u64) -> Result<Vec<FileRow>, String> {
    let mut st = c.prepare(&format!("SELECT {ROW_COLS} FROM recording WHERE event_id = ?1 ORDER BY start_90k, id")).map_err(|e| e.to_string())?;
    let rows = st.query_map([event_id as i64], file_row).map_err(|e| e.to_string())?;
    rows.collect::<Result<Vec<_>, _>>().map_err(|e| e.to_string())
}

/// Every file of folder `folder_id` (open ones too: [`delete_files`] leaves those), oldest
/// first.
pub(crate) fn folder_rows(c: &Connection, folder_id: u64) -> Result<Vec<FileRow>, String> {
    let mut st = c.prepare(&format!("SELECT {ROW_COLS} FROM recording WHERE folder_id = ?1 ORDER BY start_90k, id")).map_err(|e| e.to_string())?;
    let rows = st.query_map([folder_id as i64], file_row).map_err(|e| e.to_string())?;
    rows.collect::<Result<Vec<_>, _>>().map_err(|e| e.to_string())
}

fn file_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<FileRow> {
    Ok(FileRow {
        id: r.get(0)?,
        file: r.get(1)?,
        bytes: r.get::<_, i64>(2)? as u64,
        camera_id: r.get::<_, i64>(3)? as u64,
        event_id: r.get(4)?,
        start_ms: r.get::<_, i64>(5)? as u64 / TICKS_PER_MS,
        end_ms: r.get::<_, i64>(6)? as u64 / TICKS_PER_MS,
        folder_id: r.get::<_, i64>(7)? as u64,
    })
}

/// Files deleted under one hold of the index lock: a mass deletion lets the API and the
/// recorder in between.
const DELETE_BATCH: usize = 256;

/// Deletes the files (unlinked first: a crash then leaves rows without files, which recovery
/// drops), the empty day/month/year folders above them (one `fsync` per folder touched), then
/// their rows and the closed clips left without files, in one transaction per
/// [`DELETE_BATCH`]. Under the index lock, the rows are checked again first: a row gone, open,
/// flagged `locked` or inside a lock unexpired at `now_ms` is left alone, and so is a row whose
/// folder is not in `roots` (a folder whose volume is gone: its rows stay until it is back) or
/// whose file could not be removed (it is still there: without its row nothing would ever
/// delete it). Returns the files deleted.
pub(crate) fn delete_files(db: &Mutex<Connection>, roots: &Roots, rows: &[FileRow], now_ms: u64) -> Result<usize, String> {
    let gone = delete_rows(db, roots, rows, now_ms)?;
    if let Some(why) = &gone.why {
        tracing::warn!("{why} ({} recording files could not be deleted: they stay in the index)", gone.failed);
    }
    Ok(gone.files.len())
}

/// What [`delete_rows`] did.
#[derive(Debug, Default)]
struct Gone {
    /// (folder, bytes) of every file deleted.
    files: Vec<(u64, u64)>,
    /// How many could not be removed, and why the first of them.
    failed: usize,
    why: Option<String>,
}

impl Gone {
    /// For retention and the guard, which try a file that cannot be removed again at every run:
    /// said at most once an hour.
    fn log_stuck(&self) {
        static LAST: Mutex<Option<Instant>> = Mutex::new(None);
        let Some(why) = &self.why else { return };
        let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
        if last.is_none_or(|t| t.elapsed() >= Duration::from_secs(3600)) {
            *last = Some(Instant::now());
            tracing::warn!("{why} (recording files that cannot be deleted stay in the index and are tried again)");
        }
    }
}

/// [`delete_files`], returning what went and what could not.
fn delete_rows(db: &Mutex<Connection>, roots: &Roots, rows: &[FileRow], now_ms: u64) -> Result<Gone, String> {
    let mut gone = Gone::default();
    for (i, batch) in rows.chunks(DELETE_BATCH).enumerate() {
        if i > 0 {
            // the lock is not a fair one: taken again at once, nobody waiting would get it
            std::thread::sleep(Duration::from_millis(1));
        }
        delete_batch(db, roots, batch, now_ms, &mut gone)?;
    }
    Ok(gone)
}

/// Why some of `rows` are still there after [`delete_files`]: how many are protected or still
/// being written, and how many could not be removed (the log says why, or their folder cannot
/// be written now).
pub(crate) fn left_of(c: &Connection, rows: &[FileRow], now_ms: u64) -> Result<(usize, usize), String> {
    let l = locks(c, now_ms)?;
    let mut st = c.prepare_cached("SELECT locked, open FROM recording WHERE id = ?1").map_err(|e| e.to_string())?;
    let (mut held, mut failed) = (0, 0);
    for r in rows {
        match st.query_row([r.id], |x| Ok((x.get::<_, i64>(0)?, x.get::<_, i64>(1)?))).optional().map_err(|e| e.to_string())? {
            None => {}
            Some((0, 0)) if !protected(&l, r) => failed += 1,
            Some(_) => held += 1,
        }
    }
    Ok((held, failed))
}

/// One batch of [`delete_rows`].
fn delete_batch(db: &Mutex<Connection>, roots: &Roots, rows: &[FileRow], now_ms: u64, gone: &mut Gone) -> Result<(), String> {
    // the index lock is held from the re-check to the rows' deletion: a lock (or a locked
    // flag) committed after the candidates were chosen always wins
    let mut c = db.lock().unwrap_or_else(|e| e.into_inner());
    let l = locks(&c, now_ms)?;
    let mut keep = Vec::with_capacity(rows.len());
    {
        let mut st = c.prepare_cached("SELECT locked, open FROM recording WHERE id = ?1").map_err(|e| e.to_string())?;
        for r in rows {
            let Some(p) = roots.path_of(r.folder_id, &r.file) else { continue };
            let now: Option<(i64, i64)> = st.query_row([r.id], |x| Ok((x.get(0)?, x.get(1)?))).optional().map_err(|e| e.to_string())?;
            if now == Some((0, 0)) && !protected(&l, r) {
                keep.push((r, p));
            }
        }
    }
    let mut touched: BTreeSet<PathBuf> = BTreeSet::new();
    keep.retain(|(_, p)| {
        match std::fs::remove_file(p) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                gone.failed += 1;
                gone.why.get_or_insert_with(|| format!("{}: {e}", p.display()));
                return false;
            }
        }
        // up to three empty folders (DD, MM, YYYY); the role folder stays
        let mut dir = p.parent().map(Path::to_path_buf);
        for _ in 0..3 {
            let Some(d) = dir else { break };
            if std::fs::remove_dir(&d).is_err() {
                touched.insert(d);
                break;
            }
            dir = d.parent().map(Path::to_path_buf);
        }
        true
    });
    for d in &touched {
        sync_dir(d);
    }
    let tx = c.transaction().map_err(|e| e.to_string())?;
    let mut clips = HashSet::new();
    for (r, _) in &keep {
        tx.execute("DELETE FROM recording WHERE id = ?1", [r.id]).map_err(|e| e.to_string())?;
        if let Some(e) = r.event_id {
            clips.insert(e);
        }
    }
    for e in clips {
        tx.execute(
            "DELETE FROM event WHERE id = ?1 AND rec_end_ms IS NOT NULL AND NOT EXISTS (SELECT 1 FROM recording WHERE event_id = ?1)",
            [e],
        )
        .map_err(|e| e.to_string())?;
        tx.execute("UPDATE event SET bytes = (SELECT ifnull(sum(bytes), 0) FROM recording WHERE event_id = ?1) WHERE id = ?1", [e]).map_err(|e| e.to_string())?;
    }
    tx.commit().map_err(|e| e.to_string())?;
    gone.files.extend(keep.iter().map(|(r, _)| (r.folder_id, r.bytes)));
    Ok(())
}

/// A camera's own limits: `keep_days` and `quota_bytes` (0: none) and what happens at them. A
/// removed camera whose recordings were kept: the global `keep_days`, no quota, delete.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct Limits {
    pub keep_days: u64,
    pub quota: u64,
    pub stop: bool,
}

pub(crate) fn limits(c: &Connection, camera: u64) -> Result<Limits, String> {
    c.query_row(
        "SELECT ifnull(CASE WHEN cam.removed_ms IS NULL THEN coalesce(cs.keep_days, d.keep_days) ELSE d.keep_days END, 0), \
                CASE WHEN cam.removed_ms IS NULL THEN ifnull(coalesce(cs.quota_bytes, d.quota_bytes), 0) ELSE 0 END, \
                CASE WHEN cam.removed_ms IS NULL THEN coalesce(cs.limit_action, d.limit_action) ELSE 'delete' END \
         FROM setting_default d LEFT JOIN camera cam ON cam.id = ?1 LEFT JOIN camera_setting cs ON cs.camera_id = ?1 WHERE d.id = 1",
        [camera as i64],
        |r| Ok(Limits { keep_days: r.get::<_, i64>(0)?.max(0) as u64, quota: r.get::<_, i64>(1)?.max(0) as u64, stop: r.get::<_, String>(2)? == "stop" }),
    )
    .map_err(|e| e.to_string())
}

/// What a camera's retention did: files deleted, and whether the camera is over its own
/// limit with `stop` as its action (it must not record until this is `false` again).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct Retained {
    pub deleted: usize,
    pub over: bool,
    /// (folder, bytes) of every file deleted.
    pub freed: Vec<(u64, u64)>,
}

/// A camera's retention (D-SV-RETAINRUN, D-SV-SPACE-LIMIT): with `delete`, its unlocked files
/// older than `keep_days` go, then the oldest until its files fit `quota_bytes` (locked ones
/// count, never go); with `stop` nothing is deleted and [`Retained::over`] says whether an
/// unlocked file is older than `keep_days` or its files reach `quota_bytes`. Index queries
/// only when nothing is due. Files in folders not in `roots` are not deleted. Right after the
/// wall clock jumped forward (`super::clock`) only the quota counts.
pub(crate) fn retention(db: &Mutex<Connection>, roots: &Roots, camera: u64, now_ms: u64) -> Result<Retained, String> {
    let (doomed, over) = {
        let c = db.lock().unwrap_or_else(|e| e.into_inner());
        let lim = limits(&c, camera)?;
        if lim.keep_days == 0 && lim.quota == 0 {
            return Ok(Retained::default());
        }
        let total = || -> Result<u64, String> {
            c.query_row("SELECT ifnull(sum(bytes), 0) FROM recording WHERE camera_id = ?1", [camera as i64], |r| r.get::<_, i64>(0)).map(|t| t as u64).map_err(|e| e.to_string())
        };
        let age_limit = now_ms.saturating_sub(lim.keep_days.saturating_mul(86_400_000));
        let by_age = lim.keep_days > 0 && !super::clock::holds(&c, now_ms);
        let old = |r: &FileRow| by_age && r.end_ms < age_limit;
        if lim.stop {
            // the oldest one says it
            let mut first = true;
            let oldest = candidates(&c, Scope::Camera(camera), now_ms, |_| std::mem::take(&mut first))?;
            let over = oldest.first().is_some_and(old) || (lim.quota > 0 && total()? >= lim.quota);
            (Vec::new(), over)
        } else {
            // the old ones, then the oldest until the rest fits the quota
            let mut left = if lim.quota > 0 { total()? } else { 0 };
            let mut aging = true;
            let doomed = candidates(&c, Scope::Camera(camera), now_ms, |r| {
                aging = aging && old(r);
                let go = aging || (lim.quota > 0 && left > lim.quota);
                if go {
                    left = left.saturating_sub(r.bytes);
                }
                go
            })?;
            (doomed, false)
        }
    };
    let gone = delete_rows(db, roots, &doomed, now_ms)?;
    gone.log_stuck();
    let freed = gone.files;
    let deleted = freed.len();
    if deleted > 0 {
        tracing::info!("camera {camera}: retention deleted {deleted} recording files");
    }
    Ok(Retained { deleted, over, freed })
}

/// What a folder's volume must keep free: its margin, at least 1 h at `bytes_per_s`.
pub(crate) fn guard_need(total: u64, bytes_per_s: u64, margin: &StorageMargin) -> u64 {
    margin.bytes_of(total).max(bytes_per_s.saturating_mul(3600))
}

/// What a folder's guard did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Guarded {
    pub deleted: usize,
    /// The folder is within its margin and cap now.
    pub ok: bool,
    /// The cameras whose files went.
    pub cameras: Vec<u64>,
    /// Bytes of the files deleted.
    pub bytes: u64,
}

/// Rounds of one guard run at most (see [`guard`]).
const GUARD_ROUNDS: usize = 64;

/// The rotation of one recordings folder (D-SV-SPACE-MARGIN, D-SV-SPACE-CAP): while its
/// volume's free space is below [`guard_need`], or its files (every camera's, locked ones
/// included) are above `cap_bytes`, the folder's oldest unlocked files go, whatever the
/// cameras' own retention says. `space` gives (total, free) of `root`. Nothing is read from
/// the disk but `statvfs`, and the index only when something must go. A file that cannot be
/// removed stays the oldest for ever: the next ones go in its place in another round, or
/// nothing would be deleted any more and the volume would fill up.
pub(crate) fn guard(db: &Mutex<Connection>, folder: &Folder, root: &Path, bytes_per_s: u64, now_ms: u64, space: impl Fn(&Path) -> Option<(u64, u64)>) -> Result<Guarded, String> {
    let (total, free) = space(root).unwrap_or((0, u64::MAX));
    let need = if total == 0 { 0 } else { guard_need(total, bytes_per_s, &folder.margin) };
    let fits = |f: u64, r: u64| f >= need && (folder.cap_bytes == 0 || r <= folder.cap_bytes);
    let recorded = if folder.cap_bytes > 0 {
        let c = db.lock().unwrap_or_else(|e| e.into_inner());
        c.query_row("SELECT ifnull(sum(bytes), 0) FROM recording WHERE folder_id = ?1", [folder.id as i64], |r| r.get::<_, i64>(0)).map_err(|e| e.to_string())? as u64
    } else {
        0
    };
    let mut out = Guarded { ok: fits(free, recorded), ..Default::default() };
    let roots = Roots::of([(folder.id, root.to_path_buf())]);
    let mut tried: HashSet<i64> = HashSet::new();
    for _ in 0..GUARD_ROUNDS {
        if out.ok {
            break;
        }
        let (mut est_free, mut est_rec) = (free.saturating_add(out.bytes), recorded.saturating_sub(out.bytes));
        let mut doomed = candidates(&db.lock().unwrap_or_else(|e| e.into_inner()), Scope::Folder(folder.id), now_ms, |r| {
            if tried.contains(&r.id) {
                return true; // passed over below
            }
            let go = !fits(est_free, est_rec);
            if go {
                est_free = est_free.saturating_add(r.bytes);
                est_rec = est_rec.saturating_sub(r.bytes);
            }
            go
        })?;
        doomed.retain(|r| tried.insert(r.id));
        if doomed.is_empty() {
            break;
        }
        out.cameras.extend(doomed.iter().map(|r| r.camera_id));
        let gone = delete_rows(db, &roots, &doomed, now_ms)?;
        gone.log_stuck();
        // only what really went counts
        out.deleted += gone.files.len();
        out.bytes += gone.files.iter().map(|(_, b)| b).sum::<u64>();
        out.ok = fits(free.saturating_add(out.bytes), recorded.saturating_sub(out.bytes));
    }
    out.cameras.sort_unstable();
    out.cameras.dedup();
    if out.deleted > 0 {
        tracing::warn!("recordings folder {} ({}): below its free-space margin or over its cap: {} of the oldest files deleted", folder.id, folder.volume, out.deleted);
    }
    Ok(out)
}

/// Drops the rows of recordings folders rynasd no longer lists (`known`: the folders now): it
/// removes a folder only once no recording is left in it (folder ids are never given again),
/// so these rows name files that are gone. Rows only, never a file; the closed clips left
/// without files go with them, and a removed camera left without recordings then goes in
/// the cleanup. Nothing while no folder is known (no storage file: nothing chosen, or not
/// read yet). Returns the rows dropped.
pub(crate) fn drop_removed_folders(db: &Mutex<Connection>, known: &[u64]) -> Result<usize, String> {
    if known.is_empty() {
        return Ok(0);
    }
    let ids = known.iter().map(u64::to_string).collect::<Vec<_>>().join(",");
    let mut c = db.lock().unwrap_or_else(|e| e.into_inner());
    let tx = c.transaction().map_err(|e| e.to_string())?;
    let clips: Vec<i64> = {
        let mut st = tx
            .prepare(&format!("SELECT DISTINCT event_id FROM recording WHERE folder_id NOT IN ({ids}) AND event_id IS NOT NULL"))
            .map_err(|e| e.to_string())?;
        let rows = st.query_map([], |r| r.get(0)).map_err(|e| e.to_string())?;
        rows.collect::<Result<_, _>>().map_err(|e| e.to_string())?
    };
    let n = tx.execute(&format!("DELETE FROM recording WHERE folder_id NOT IN ({ids})"), []).map_err(|e| e.to_string())?;
    for e in clips {
        tx.execute(
            "DELETE FROM event WHERE id = ?1 AND rec_end_ms IS NOT NULL AND NOT EXISTS (SELECT 1 FROM recording WHERE event_id = ?1)",
            [e],
        )
        .map_err(|e| e.to_string())?;
        tx.execute("UPDATE event SET bytes = (SELECT ifnull(sum(bytes), 0) FROM recording WHERE event_id = ?1) WHERE id = ?1", [e]).map_err(|e| e.to_string())?;
    }
    tx.commit().map_err(|e| e.to_string())?;
    if n > 0 {
        tracing::info!("{n} recordings of removed recordings folders dropped from the index");
    }
    Ok(n)
}

/// Clips that never got a file (their camera's stream was down, their folder missing) go once
/// older than their camera's `keep_days`, as the recorded ones do with their last file: nothing
/// else would ever delete them. None with `stop` as the limit's action, nor right after the
/// wall clock jumped forward (`super::clock`). Returns how many went.
pub(crate) fn drop_empty_clips(c: &Connection, now_ms: u64) -> Result<usize, String> {
    if super::clock::holds(c, now_ms) {
        return Ok(0);
    }
    let cams: Vec<i64> = {
        let mut st = c.prepare("SELECT DISTINCT camera_id FROM event").map_err(|e| e.to_string())?;
        let rows = st.query_map([], |r| r.get(0)).map_err(|e| e.to_string())?;
        rows.collect::<Result<_, _>>().map_err(|e| e.to_string())?
    };
    let mut n = 0;
    for cam in cams {
        let lim = limits(c, cam as u64)?;
        if lim.keep_days == 0 || lim.stop {
            continue;
        }
        let before = now_ms.saturating_sub(lim.keep_days.saturating_mul(86_400_000));
        n += c
            .execute(
                "DELETE FROM event WHERE camera_id = ?1 AND start_ms < ?2 AND rec_end_ms < ?2 AND NOT EXISTS (SELECT 1 FROM recording WHERE event_id = event.id)",
                [cam, before as i64],
            )
            .map_err(|e| e.to_string())?;
    }
    Ok(n)
}

/// Every camera with recordings in the index.
pub(crate) fn cameras_with_files(c: &Connection) -> Result<Vec<u64>, String> {
    let mut st = c.prepare("SELECT DISTINCT camera_id FROM recording").map_err(|e| e.to_string())?;
    let rows = st.query_map([], |r| r.get::<_, i64>(0)).map_err(|e| e.to_string())?;
    rows.map(|r| r.map(|v| v as u64).map_err(|e| e.to_string())).collect()
}

/// The files below the folder that look like recordings (`<cam>/<role>/Y/M/D/*.mp4`), one day's
/// folder at a time: `each` gets that folder with its last `/` and the relative paths of its
/// files. Never all at once: with a file a minute a big installation has millions.
pub(crate) fn walk(root: &Path, mut each: impl FnMut(&str, Vec<String>) -> Result<(), String>) -> Result<(), String> {
    fn dirs(p: &Path) -> Vec<(String, PathBuf)> {
        let Ok(rd) = std::fs::read_dir(p) else { return Vec::new() };
        rd.filter_map(Result::ok).map(|e| (e.file_name().to_string_lossy().into_owned(), e.path())).collect()
    }
    for (cam, cp) in dirs(root) {
        if cam.parse::<u64>().is_err() || !cp.is_dir() {
            continue;
        }
        for (role, rp) in dirs(&cp) {
            for (y, yp) in dirs(&rp) {
                for (m, mp) in dirs(&yp) {
                    for (d, dp) in dirs(&mp) {
                        let day = format!("{cam}/{role}/{y}/{m}/{d}/");
                        let found: Vec<String> = dirs(&dp).into_iter().map(|(f, _)| format!("{day}{f}")).filter(|rel| parse_rel(rel).is_some()).collect();
                        if !found.is_empty() {
                            each(&day, found)?;
                        }
                    }
                }
            }
        }
    }
    Ok(())
}

/// Ticks per file limit.
pub(crate) fn secs_90k(s: u32) -> u64 {
    u64::from(s) * TICKS_PER_S
}

#[cfg(test)]
mod tests {
    use super::*;
    use rynas_api_types::surveillance::MarginUnit;

    #[test]
    fn paths_are_utc_dates_and_read_back() {
        // 2025-12-15 09:30:45.123 UTC
        let rel = rel_path(7, StreamRole::Main, 1_765_791_045_123);
        assert_eq!(rel, "7/main/2025/12/15/093045-1765791045123.mp4");
        assert_eq!(parse_rel(&rel), Some((7, StreamRole::Main, 1_765_791_045_123)));
        assert_eq!(rel_path(1, StreamRole::Sub, 951_782_400_000), "1/sub/2000/02/29/000000-951782400000.mp4");
        assert_eq!(parse_rel("x/main/2025/12/15/a-1.mp4"), None);
        assert_eq!(parse_rel("7/main/2025/12/15/093045-1.txt"), None);
    }

    #[test]
    fn the_fragment_index_round_trips() {
        let mut f = FragIndex::new(700);
        let frags = [
            Frag { offset: 700, len: 5000, start: 0, duration: 180_000, key: true },
            Frag { offset: 5700, len: 4000, start: 180_000, duration: 90_000, key: false },
            Frag { offset: 9700, len: 3000, start: 300_000, duration: 180_000, key: true },
        ];
        for x in frags {
            f.push(x);
        }
        assert_eq!(decode_frag_index(&f.bytes()).unwrap(), frags);
        assert_eq!(decode_frag_index(&FragIndex::new(5).bytes()).unwrap(), []);
        assert!(decode_frag_index(&[]).is_none());
    }

    #[test]
    fn the_meta_file_is_claimed_once() {
        let d = tempfile::tempdir().unwrap();
        let db = Mutex::new(crate::db::open(&d.path().join("surv.db")).unwrap());
        let root = d.path().join("rec");
        std::fs::create_dir(&root).unwrap();
        assert!(claim(&root, &db, false).unwrap().is_none(), "no meta file, nothing written");
        assert!(!root.join(META).exists());
        let lock = claim(&root, &db, true).unwrap().unwrap();
        let m = read_meta(&root).unwrap().unwrap();
        assert_eq!(Some(m.index.clone()), db_meta(&db.lock().unwrap(), INDEX_UUID));
        assert_eq!(Some(m.dir.clone()), db_meta(&db.lock().unwrap(), DIR_UUID));
        let again = claim(&root, &db, false).unwrap_err();
        assert!(again.contains("another process"), "{again}");
        drop(lock);
        assert!(claim(&root, &db, false).unwrap().is_some());
        assert_eq!(read_meta(&root).unwrap().unwrap(), m, "unchanged");
    }

    fn seed(c: &Connection, n: usize, bytes: i64, day0_ms: u64) {
        c.execute("INSERT OR IGNORE INTO camera (id, name, host) VALUES (1, 'A', 'h'), (2, 'B', 'h')", []).unwrap();
        for i in 0..n {
            let s = (day0_ms + i as u64 * 86_400_000) as i64 * 90;
            c.execute("INSERT INTO event (camera_id, kind, source, start_ms, rec_end_ms) VALUES (1, 'motion', 'isapi', ?1, ?1)", [s / 90]).unwrap();
            let ev = c.last_insert_rowid();
            c.execute(
                "INSERT INTO recording (camera_id, file, start_90k, end_90k, bytes, event_id) VALUES (1, ?1, ?2, ?3, ?4, ?5)",
                params![rel_path(1, StreamRole::Main, (s / 90) as u64), s, s + 90_000 * 60, bytes, ev],
            )
            .unwrap();
        }
    }

    fn touch_all(c: &Connection, root: &Path) {
        let mut st = c.prepare("SELECT file FROM recording").unwrap();
        for f in st.query_map([], |r| r.get::<_, String>(0)).unwrap() {
            let p = root.join(f.unwrap());
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, b"x").unwrap();
        }
    }

    fn count(c: &Connection, t: &str) -> i64 {
        c.query_row(&format!("SELECT count(*) FROM {t}"), [], |r| r.get(0)).unwrap()
    }

    #[test]
    fn retention_deletes_old_files_and_keeps_locked_ones() {
        let d = tempfile::tempdir().unwrap();
        let db = Mutex::new(crate::db::open(&d.path().join("surv.db")).unwrap());
        let root = d.path().join("rec");
        let now = 1_765_791_045_000u64;
        let day0 = now - 40 * 86_400_000;
        {
            let c = db.lock().unwrap();
            seed(&c, 40, 1000, day0); // one file a day for 40 days
            touch_all(&c, &root);
            // day 2 locked by flag, day 3 inside a lock range of every camera, day 4 in an
            // expired lock
            c.execute("UPDATE recording SET locked = 1 WHERE start_90k = ?1", [(day0 + 2 * 86_400_000) as i64 * 90]).unwrap();
            c.execute("INSERT INTO lock (camera_ids, from_ms, to_ms, by_user) VALUES ('[]', ?1, ?1, 'a')", [(day0 + 3 * 86_400_000 + 1000) as i64]).unwrap();
            c.execute("INSERT INTO lock (camera_ids, from_ms, to_ms, by_user, expires_ms) VALUES ('[1]', ?1, ?1, 'a', 5)", [(day0 + 4 * 86_400_000 + 1000) as i64]).unwrap();
        }
        // default 30 days
        let roots = Roots::from(&root);
        let n = retention(&db, &roots, 1, now).unwrap().deleted;
        assert_eq!(n, 8, "days 0..10 minus the two protected");
        let c = db.lock().unwrap();
        assert_eq!(count(&c, "recording"), 32);
        assert_eq!(count(&c, "event"), 32, "empty clips went with their files");
        let first = rel_path(1, StreamRole::Main, day0);
        assert!(!root.join(&first).exists());
        assert!(!root.join(&first).parent().unwrap().exists(), "the empty day folder went");
        drop(c);
        // a quota of 10 files' bytes on top
        db.lock().unwrap().execute("INSERT INTO camera_setting (camera_id, quota_bytes) VALUES (1, 10000)", []).unwrap();
        retention(&db, &roots, 1, now).unwrap();
        let c = db.lock().unwrap();
        let total: i64 = c.query_row("SELECT sum(bytes) FROM recording", [], |r| r.get(0)).unwrap();
        assert!(total <= 10_000, "{total}");
        assert_eq!(c.query_row("SELECT count(*) FROM recording WHERE locked = 1", [], |r| r.get::<_, i64>(0)).unwrap(), 1);
        drop(c);
        // keep_days 0 and no quota: nothing
        db.lock().unwrap().execute("UPDATE camera_setting SET keep_days = 0, quota_bytes = 0", []).unwrap();
        assert_eq!(retention(&db, &roots, 1, now).unwrap(), Retained::default());
    }

    #[test]
    fn rows_of_a_removed_folder_are_dropped() {
        let d = tempfile::tempdir().unwrap();
        let db = Mutex::new(crate::db::open(&d.path().join("surv.db")).unwrap());
        {
            let c = db.lock().unwrap();
            seed(&c, 6, 1000, 1_765_791_045_000 - 6 * 86_400_000);
            // files 4..6 in folder 2, file 6 locked; clip 3 has a file in each folder
            c.execute("UPDATE recording SET folder_id = 2 WHERE id > 3", []).unwrap();
            c.execute("UPDATE recording SET locked = 1 WHERE id = 6", []).unwrap();
            c.execute("UPDATE recording SET event_id = 3 WHERE id = 4", []).unwrap();
            c.execute("DELETE FROM event WHERE id = 4", []).unwrap();
        }
        assert_eq!(drop_removed_folders(&db, &[]).unwrap(), 0, "no folder known: nothing");
        assert_eq!(drop_removed_folders(&db, &[1, 2]).unwrap(), 0, "both still there");
        assert_eq!(drop_removed_folders(&db, &[1]).unwrap(), 3);
        let c = db.lock().unwrap();
        assert_eq!(count(&c, "recording"), 3);
        let left: Vec<i64> = c.prepare("SELECT id FROM event ORDER BY id").unwrap().query_map([], |r| r.get(0)).unwrap().map(Result::unwrap).collect();
        assert_eq!(left, [1, 2, 3], "the clips left without files went; clip 3 keeps its file in folder 1");
        let bytes: i64 = c.query_row("SELECT bytes FROM event WHERE id = 3", [], |r| r.get(0)).unwrap();
        assert_eq!(bytes, 1000);
    }

    #[test]
    fn the_guard_frees_space_oldest_first_across_cameras() {
        let d = tempfile::tempdir().unwrap();
        let db = Mutex::new(crate::db::open(&d.path().join("surv.db")).unwrap());
        let root = d.path().join("rec");
        let now = 1_765_791_045_000u64;
        {
            let c = db.lock().unwrap();
            seed(&c, 10, 1_000_000, now - 10 * 86_400_000);
            c.execute("UPDATE recording SET camera_id = 2 WHERE id % 2 = 0", []).unwrap();
            touch_all(&c, &root);
        }
        // 100 MB volume with 2 MB free, a 5 % margin: needs 5 MB → 3 files of 1 MB
        let five = Folder { margin: StorageMargin { unit: MarginUnit::Percent, value: 5 }, ..Folder::plain(1, &root, "v") };
        let space = |_: &Path| Some((100_000_000u64, 2_000_000u64));
        let g = guard(&db, &five, &root, 0, now, space).unwrap();
        assert_eq!((g.deleted, g.ok, g.cameras), (3, true, vec![1, 2]));
        assert_eq!(count(&db.lock().unwrap(), "recording"), 7);
        // the bit rate rule: 1 h at 10 kB/s = 36 MB, more than everything left
        let g = guard(&db, &five, &root, 10_000, now, space).unwrap();
        assert_eq!((g.deleted, g.ok), (7, false));
        // enough space: nothing
        assert!(guard(&db, &five, &root, 0, now, |_: &Path| Some((100, 50))).unwrap().ok);
        assert_eq!(guard_need(1000, 0, &five.margin), 50);
        assert_eq!(guard_need(1000, 0, &StorageMargin::default()), 100, "10 % by default");
        assert_eq!(guard_need(1000, 1, &StorageMargin::default()), 3600, "never less than 1 h of bit rate");
    }

    #[test]
    fn the_margin_in_percent_or_bytes_and_the_cap_rotate_one_folder() {
        let d = tempfile::tempdir().unwrap();
        let db = Mutex::new(crate::db::open(&d.path().join("surv.db")).unwrap());
        let (r1, r2) = (d.path().join("rec1"), d.path().join("rec2"));
        let now = 1_765_791_045_000u64;
        {
            let c = db.lock().unwrap();
            seed(&c, 10, 1_000_000, now - 10 * 86_400_000);
            // days 5..9 are in folder 2
            c.execute("UPDATE recording SET folder_id = 2 WHERE id > 5", []).unwrap();
            c.execute("UPDATE recording SET locked = 1 WHERE id = 1", []).unwrap();
            touch_all(&c, &r1);
            touch_all(&c, &r2);
        }
        let in_folder = |f: i64| db.lock().unwrap().query_row("SELECT count(*) FROM recording WHERE folder_id = ?1", [f], |r| r.get::<_, i64>(0)).unwrap();
        // 10 % of 100 MB = 10 MB wanted, 8 MB free: folder 1 gives 2 files (not the locked one)
        let f1 = Folder::plain(1, &r1, "volume1");
        let g = guard(&db, &f1, &r1, 0, now, |_: &Path| Some((100_000_000, 8_000_000))).unwrap();
        assert_eq!((g.deleted, g.ok), (2, true));
        assert_eq!((in_folder(1), in_folder(2)), (3, 5), "folder 2 untouched");
        assert!(r1.join(rel_path(1, StreamRole::Main, now - 10 * 86_400_000)).exists(), "the locked file stays");
        // a fixed margin of 3 GB on folder 2 with 1 GB free: everything unlocked goes and it
        // still is not enough
        let f2 = Folder { margin: StorageMargin { unit: MarginUnit::Bytes, value: 3_000_000_000 }, ..Folder::plain(2, &r2, "volume2") };
        let g = guard(&db, &f2, &r2, 0, now, |_: &Path| Some((1_000_000_000_000, 1_000_000_000))).unwrap();
        assert_eq!((g.deleted, g.ok), (5, false));
        assert_eq!(in_folder(2), 0);
        // the cap: folder 1 holds 3 MB (one locked); a 1.5 MB cap with plenty of space: the
        // two unlocked files go (3 → 2 → 1 MB), the locked one stays
        let capped = Folder { cap_bytes: 1_500_000, ..f1.clone() };
        let g = guard(&db, &capped, &r1, 0, now, |_: &Path| Some((100_000_000, 90_000_000))).unwrap();
        assert_eq!((g.deleted, g.ok), (2, true));
        assert_eq!(in_folder(1), 1);
        // under a cap only locked files are left: not ok, nothing more deleted
        let tiny = Folder { cap_bytes: 10, ..f1 };
        let g = guard(&db, &tiny, &r1, 0, now, |_: &Path| Some((100_000_000, 90_000_000))).unwrap();
        assert_eq!((g.deleted, g.ok), (0, false));
    }

    #[test]
    fn stop_at_the_limit_deletes_nothing_and_says_over() {
        let d = tempfile::tempdir().unwrap();
        let db = Mutex::new(crate::db::open(&d.path().join("surv.db")).unwrap());
        let root = d.path().join("rec");
        let roots = Roots::from(&root);
        let now = 1_765_791_045_000u64;
        {
            let c = db.lock().unwrap();
            seed(&c, 5, 1000, now - 5 * 86_400_000);
            touch_all(&c, &root);
            c.execute("INSERT INTO camera_setting (camera_id, keep_days, quota_bytes, limit_action) VALUES (1, 30, 10000, 'stop')", []).unwrap();
        }
        // under both limits
        assert_eq!(retention(&db, &roots, 1, now).unwrap(), Retained::default());
        // the quota reached: over, nothing deleted
        db.lock().unwrap().execute("UPDATE camera_setting SET quota_bytes = 5000", []).unwrap();
        assert_eq!(retention(&db, &roots, 1, now).unwrap(), Retained { over: true, ..Default::default() });
        // the age limit: a file older than 2 days is over; locked old files do not count
        db.lock().unwrap().execute("UPDATE camera_setting SET quota_bytes = NULL, keep_days = 2", []).unwrap();
        assert!(retention(&db, &roots, 1, now).unwrap().over);
        db.lock().unwrap().execute("UPDATE recording SET locked = 1 WHERE end_90k < ?1", [((now - 2 * 86_400_000) * 90) as i64]).unwrap();
        assert!(!retention(&db, &roots, 1, now).unwrap().over, "only locked files are old: under");
        assert_eq!(count(&db.lock().unwrap(), "recording"), 5);
        // the same with delete: the unlocked old ones go, never over
        db.lock().unwrap().execute("UPDATE recording SET locked = 0", []).unwrap();
        db.lock().unwrap().execute("UPDATE camera_setting SET limit_action = 'delete'", []).unwrap();
        assert_eq!(retention(&db, &roots, 1, now).unwrap(), Retained { deleted: 3, over: false, freed: vec![(1, 1000); 3] });
    }

    #[test]
    fn a_removed_camera_follows_the_global_days_and_a_missing_folder_keeps_its_rows() {
        let d = tempfile::tempdir().unwrap();
        let db = Mutex::new(crate::db::open(&d.path().join("surv.db")).unwrap());
        let root = d.path().join("rec");
        let now = 1_765_791_045_000u64;
        {
            let c = db.lock().unwrap();
            seed(&c, 40, 1000, now - 40 * 86_400_000);
            touch_all(&c, &root);
            // its own settings said 90 days and stop: a removed camera has none any more
            c.execute("INSERT INTO camera_setting (camera_id, keep_days, limit_action) VALUES (1, 90, 'stop')", []).unwrap();
            assert!(crate::camera::store::remove_keep(&c, 1, now).unwrap());
            assert_eq!(c.query_row("SELECT count(*) FROM camera_setting", [], |r| r.get::<_, i64>(0)).unwrap(), 0);
        }
        // its folder's volume is gone: nothing deleted, rows kept
        assert_eq!(retention(&db, &Roots::default(), 1, now).unwrap(), Retained::default());
        assert_eq!(count(&db.lock().unwrap(), "recording"), 40);
        // back: the global 30 days
        assert_eq!(retention(&db, &Roots::from(&root), 1, now).unwrap().deleted, 10);
        let c = db.lock().unwrap();
        assert_eq!(crate::camera::store::removed(&c).unwrap().len(), 1);
        assert!(crate::camera::store::purge_removed(&c).unwrap().is_empty(), "recordings left: kept");
        c.execute("DELETE FROM recording", []).unwrap();
        assert_eq!(crate::camera::store::purge_removed(&c).unwrap(), vec![1]);
        assert_eq!(count(&c, "camera"), 1, "camera 2 is a configured one");
    }

    /// The daily cleanup: a camera that is not running (no recorder ever closes a file of it)
    /// still loses what is past its days; a camera stopped at its limit records again once
    /// under it; a second run with nothing due deletes nothing.
    #[test]
    fn the_cleanup_run_covers_cameras_that_do_not_record() {
        let d = tempfile::tempdir().unwrap();
        let db = Mutex::new(crate::db::open(&d.path().join("surv.db")).unwrap());
        let root = d.path().join("rec");
        let now = 1_765_791_045_000u64;
        {
            let c = db.lock().unwrap();
            seed(&c, 40, 1000, now - 40 * 86_400_000);
            touch_all(&c, &root);
        }
        let storage = crate::storage::Storage::fixed(&root, "volume1");
        let common = super::super::writer::Common::default();
        let space = |_: &Path| Some((100_000_000_000u64, 90_000_000_000u64));
        let r = super::super::housekeep::run(&db, &storage, &common, now, &space);
        assert_eq!((r.cameras, r.deleted, r.rotated), (1, 10, 0), "the global 30 days");
        assert_eq!(*common.cleanup_ms.lock().unwrap(), Some(now));
        let r = super::super::housekeep::run(&db, &storage, &common, now + 1000, &space);
        assert_eq!((r.deleted, r.rotated), (0, 0));
        assert_eq!(count(&db.lock().unwrap(), "recording"), 30);
        // stop at 20 days: stopped (nothing deleted), then the limit raised: records again
        db.lock().unwrap().execute("INSERT INTO camera_setting (camera_id, keep_days, limit_action) VALUES (1, 20, 'stop')", []).unwrap();
        super::super::housekeep::run(&db, &storage, &common, now, &space);
        assert!(common.is_stopped(1));
        assert_eq!(count(&db.lock().unwrap(), "recording"), 30);
        db.lock().unwrap().execute("UPDATE camera_setting SET keep_days = 60", []).unwrap();
        super::super::housekeep::camera(&db, &storage, &common, 1, now);
        assert!(!common.is_stopped(1));
    }

    /// The clock jumps two years ahead: for a day nothing goes by age, also after a restart of
    /// the daemon; the quota still deletes, and a camera that stops at its limit records on.
    #[test]
    fn a_step_of_the_clock_holds_the_deletion_by_age() {
        let d = tempfile::tempdir().unwrap();
        let index = d.path().join("surv.db");
        let root = d.path().join("rec");
        let storage = crate::storage::Storage::fixed(&root, "volume1");
        let now = 1_765_791_045_000u64;
        let wrong = now + 730 * 86_400_000;
        let run = |db: &Mutex<Connection>, at: u64| {
            let common = super::super::writer::Common::default();
            let n = super::super::housekeep::camera(db, &storage, &common, 1, at);
            (n, common.is_stopped(1))
        };
        let clips = |db: &Mutex<Connection>, at: u64| drop_empty_clips(&db.lock().unwrap(), at).unwrap();
        {
            let db = Mutex::new(crate::db::open(&index).unwrap());
            {
                let c = db.lock().unwrap();
                seed(&c, 10, 1000, now - 10 * 86_400_000);
                touch_all(&c, &root);
                c.execute("INSERT INTO event (camera_id, kind, source, start_ms, rec_end_ms) VALUES (1, 'motion', 'isapi', ?1, ?1)", [now as i64]).unwrap();
            }
            assert_eq!(run(&db, now), (0, false));
            assert_eq!(run(&db, wrong), (0, false));
        }
        let db = Mutex::new(crate::db::open(&index).unwrap());
        assert_eq!((run(&db, wrong + 3_600_000), clips(&db, wrong + 3_600_000)), ((0, false), 0));
        db.lock().unwrap().execute("INSERT INTO camera_setting (camera_id, limit_action) VALUES (1, 'stop')", []).unwrap();
        assert_eq!(run(&db, wrong + 3_700_000), (0, false));
        db.lock().unwrap().execute("UPDATE camera_setting SET limit_action = 'delete', quota_bytes = 4000", []).unwrap();
        assert_eq!(run(&db, wrong + 3_800_000), (6, false), "the quota");
        // the clock was right after all
        assert_eq!((run(&db, wrong + 86_400_000), clips(&db, wrong + 86_400_000)), ((4, false), 1));
    }

    #[test]
    fn a_lock_taken_while_retention_runs_wins() {
        let d = tempfile::tempdir().unwrap();
        let db = Mutex::new(crate::db::open(&d.path().join("surv.db")).unwrap());
        let root = d.path().join("rec");
        let now = 1_765_791_045_000u64;
        let day0 = now - 10 * 86_400_000;
        let cands = {
            let c = db.lock().unwrap();
            seed(&c, 6, 1000, day0);
            touch_all(&c, &root);
            candidates(&c, Scope::Camera(1), now, |_| true).unwrap()
        };
        assert_eq!(cands.len(), 6);
        {
            // between the choice and the deletion: a lock on day 1, the flag on day 2, day 3
            // reopened (never in practice, still never deleted), an expired lock on day 4
            let c = db.lock().unwrap();
            c.execute("INSERT INTO lock (camera_ids, from_ms, to_ms, by_user) VALUES ('[1]', ?1, ?1, 'a')", [(day0 + 86_400_000 + 1000) as i64]).unwrap();
            c.execute("UPDATE recording SET locked = 1 WHERE id = ?1", [cands[2].id]).unwrap();
            c.execute("UPDATE recording SET open = 1 WHERE id = ?1", [cands[3].id]).unwrap();
            c.execute("INSERT INTO lock (camera_ids, from_ms, to_ms, by_user, expires_ms) VALUES ('[]', ?1, ?1, 'a', 5)", [(day0 + 4 * 86_400_000 + 1000) as i64]).unwrap();
        }
        assert_eq!(delete_files(&db, &Roots::from(&root), &cands, now).unwrap(), 3, "days 0, 4 and 5");
        for (i, r) in cands.iter().enumerate() {
            let kept = (1..=3).contains(&i);
            assert_eq!(root.join(&r.file).exists(), kept, "day {i}");
        }
        let c = db.lock().unwrap();
        assert_eq!(count(&c, "recording"), 3);
        assert_eq!(count(&c, "event"), 3);
        drop(c);
        // nothing left to delete twice
        assert_eq!(delete_files(&db, &Roots::from(&root), &cands, now).unwrap(), 0);
    }

    /// A file that cannot be removed keeps its row (without it nothing would ever delete the
    /// file) and does not count as freed; the others go.
    #[test]
    fn a_file_that_cannot_be_removed_keeps_its_row() {
        let d = tempfile::tempdir().unwrap();
        let db = Mutex::new(crate::db::open(&d.path().join("surv.db")).unwrap());
        let root = d.path().join("rec");
        let now = 1_765_791_045_000u64;
        let stuck = rel_path(1, StreamRole::Main, now - 10 * 86_400_000);
        {
            let c = db.lock().unwrap();
            seed(&c, 3, 1_000_000, now - 10 * 86_400_000);
            touch_all(&c, &root);
        }
        // a folder in its place: unlink fails, also for root
        std::fs::remove_file(root.join(&stuck)).unwrap();
        std::fs::create_dir(root.join(&stuck)).unwrap();
        let ten = Folder::plain(1, &root, "v");
        let g = guard(&db, &ten, &root, 0, now, |_: &Path| Some((100_000_000, 8_000_000))).unwrap();
        assert_eq!((g.deleted, g.bytes, g.ok), (2, 2_000_000, true), "two were needed: the next one went in its place");
        let left: Vec<String> = db.lock().unwrap().prepare("SELECT file FROM recording ORDER BY start_90k").unwrap().query_map([], |r| r.get(0)).unwrap().map(Result::unwrap).collect();
        assert_eq!(left, [stuck]);
        // nothing else to delete: not freed, and it ends
        let g = guard(&db, &ten, &root, 0, now, |_: &Path| Some((100_000_000, 8_000_000))).unwrap();
        assert_eq!((g.deleted, g.bytes, g.ok), (0, 0, false));
    }

    #[test]
    fn a_mass_deletion_goes_in_batches() {
        let d = tempfile::tempdir().unwrap();
        let db = Mutex::new(crate::db::open(&d.path().join("surv.db")).unwrap());
        let root = d.path().join("rec");
        let n = DELETE_BATCH + 10;
        let rows = {
            let c = db.lock().unwrap();
            seed(&c, n, 10, 1_765_791_045_000);
            folder_rows(&c, 1).unwrap()
        };
        assert_eq!(delete_files(&db, &Roots::from(&root), &rows, 1).unwrap(), n);
        let c = db.lock().unwrap();
        assert_eq!((count(&c, "recording"), count(&c, "event")), (0, 0));
    }

    #[test]
    fn old_clips_without_a_file_go_with_the_camera_s_days() {
        const DAY: u64 = 86_400_000;
        let now = 1_765_791_045_000u64;
        let d = tempfile::tempdir().unwrap();
        let c = crate::db::open(&d.path().join("surv.db")).unwrap();
        seed(&c, 1, 10, now - 40 * DAY);
        c.execute("DELETE FROM event WHERE id NOT IN (SELECT event_id FROM recording)", []).unwrap();
        for (id, days, closed) in [(100, 31, true), (101, 29, true), (102, 31, false)] {
            let t = (now - days * DAY) as i64;
            c.execute(
                "INSERT INTO event (id, camera_id, kind, source, start_ms, rec_start_ms, rec_end_ms) VALUES (?1, 1, 'motion', 'camera', ?2, ?2, ?3)",
                params![id, t, closed.then_some(t + 1000)],
            )
            .unwrap();
        }
        c.execute("UPDATE setting_default SET keep_days = 0, limit_action = 'delete'", []).unwrap();
        assert_eq!(drop_empty_clips(&c, now).unwrap(), 0, "kept forever");
        c.execute("UPDATE setting_default SET keep_days = 30, limit_action = 'stop'", []).unwrap();
        assert_eq!(drop_empty_clips(&c, now).unwrap(), 0, "nothing is deleted at the limit");
        c.execute("UPDATE setting_default SET limit_action = 'delete'", []).unwrap();
        assert_eq!(drop_empty_clips(&c, now).unwrap(), 1);
        let left: Vec<i64> = c.prepare("SELECT id FROM event WHERE id >= 100 ORDER BY id").unwrap().query_map([], |r| r.get(0)).unwrap().map(Result::unwrap).collect();
        assert_eq!(left, [101, 102], "the recent one and the one still open stay");
        assert_eq!(count(&c, "event"), 3, "a clip with a file is the retention's");
    }
}
