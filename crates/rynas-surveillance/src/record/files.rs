//! The recordings folder's layout and housekeeping (`docs/surveillance/01-architecture.md` §6
//! and §8): file names, the folder's meta file (`.rynas-surv-meta`, `flock` against two
//! writers), the per-fragment index stored in `recording.frag_index`, and the deletions of
//! retention and of the disk-full guard (whole files, oldest first, locked ones never).

use std::collections::{BTreeSet, HashSet};
use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use rusqlite::{Connection, OptionalExtension, params};
use rynas_api_types::surveillance::StreamRole;
use serde::{Deserialize, Serialize};

use crate::media::{TICKS_PER_MS, TICKS_PER_S};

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

/// Creates `dir` and its missing parents, then syncs the parent of every folder it made.
pub(crate) fn make_dirs(root: &Path, dir: &Path) -> std::io::Result<()> {
    if dir.is_dir() {
        return Ok(());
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

/// Closed, unlocked files (of `camera`, or of every camera), oldest first, not in a lock.
fn candidates(c: &Connection, camera: Option<u64>, now_ms: u64) -> Result<Vec<FileRow>, String> {
    let l = locks(c, now_ms)?;
    let mut st = c
        .prepare(
            "SELECT id, file, bytes, camera_id, event_id, start_90k, end_90k FROM recording \
             WHERE open = 0 AND locked = 0 AND (?1 IS NULL OR camera_id = ?1) ORDER BY start_90k, id",
        )
        .map_err(|e| e.to_string())?;
    let rows = st
        .query_map([camera.map(|c| c as i64)], |r| {
            Ok(FileRow {
                id: r.get(0)?,
                file: r.get(1)?,
                bytes: r.get::<_, i64>(2)? as u64,
                camera_id: r.get::<_, i64>(3)? as u64,
                event_id: r.get(4)?,
                start_ms: r.get::<_, i64>(5)? as u64 / TICKS_PER_MS,
                end_ms: r.get::<_, i64>(6)? as u64 / TICKS_PER_MS,
            })
        })
        .map_err(|e| e.to_string())?;
    let mut out = Vec::new();
    for r in rows {
        let r = r.map_err(|e| e.to_string())?;
        if !protected(&l, &r) {
            out.push(r);
        }
    }
    Ok(out)
}

/// The files of clip `event_id` (open ones too: [`delete_files`] leaves those).
pub(crate) fn clip_rows(c: &Connection, event_id: u64) -> Result<Vec<FileRow>, String> {
    let mut st = c.prepare("SELECT id, file, bytes, camera_id, event_id, start_90k, end_90k FROM recording WHERE event_id = ?1 ORDER BY start_90k, id").map_err(|e| e.to_string())?;
    let rows = st.query_map([event_id as i64], file_row).map_err(|e| e.to_string())?;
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
    })
}

/// Deletes the files (unlinked first: a crash then leaves rows without files, which recovery
/// drops), the empty day/month/year folders above them (one `fsync` per folder touched), then
/// their rows and the closed clips left without files, in one transaction. Under the index
/// lock, the rows are checked again first: a row gone, open, flagged `locked` or inside a lock
/// unexpired at `now_ms` is left alone. Returns the files deleted.
pub(crate) fn delete_files(db: &Mutex<Connection>, root: &Path, rows: &[FileRow], now_ms: u64) -> Result<usize, String> {
    if rows.is_empty() {
        return Ok(0);
    }
    // the index lock is held from the re-check to the rows' deletion: a lock (or a locked
    // flag) committed after the candidates were chosen always wins
    let mut c = db.lock().unwrap_or_else(|e| e.into_inner());
    let l = locks(&c, now_ms)?;
    let mut keep = Vec::with_capacity(rows.len());
    {
        let mut st = c.prepare_cached("SELECT locked, open FROM recording WHERE id = ?1").map_err(|e| e.to_string())?;
        for r in rows {
            let now: Option<(i64, i64)> = st.query_row([r.id], |x| Ok((x.get(0)?, x.get(1)?))).optional().map_err(|e| e.to_string())?;
            if now == Some((0, 0)) && !protected(&l, r) {
                keep.push(r);
            }
        }
    }
    let mut touched: BTreeSet<PathBuf> = BTreeSet::new();
    for r in &keep {
        let p = root.join(&r.file);
        match std::fs::remove_file(&p) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => tracing::warn!("{}: {e}", p.display()),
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
    }
    for d in &touched {
        sync_dir(d);
    }
    let tx = c.transaction().map_err(|e| e.to_string())?;
    let mut clips = HashSet::new();
    for r in &keep {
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
    Ok(keep.len())
}

/// A camera's retention (D-SV-RETAINRUN): `keep_days` and `quota_bytes` from its effective
/// settings in the index (0 or NULL: no limit). Returns the files deleted.
pub(crate) fn retention(db: &Mutex<Connection>, root: &Path, camera: u64, now_ms: u64) -> Result<usize, String> {
    let doomed = {
        let c = db.lock().unwrap_or_else(|e| e.into_inner());
        let (keep_days, quota): (i64, i64) = c
            .query_row(
                "SELECT ifnull(coalesce(cs.keep_days, d.keep_days), 0), ifnull(coalesce(cs.quota_bytes, d.quota_bytes), 0) \
                 FROM setting_default d LEFT JOIN camera_setting cs ON cs.camera_id = ?1 WHERE d.id = 1",
                [camera as i64],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .map_err(|e| e.to_string())?;
        if keep_days <= 0 && quota <= 0 {
            return Ok(0);
        }
        let cands = candidates(&c, Some(camera), now_ms)?;
        let mut doomed = Vec::new();
        let mut rest = cands.as_slice();
        if keep_days > 0 {
            let limit = now_ms.saturating_sub(keep_days as u64 * 86_400_000);
            let n = rest.iter().take_while(|r| r.end_ms < limit).count();
            doomed.extend_from_slice(&rest[..n]);
            rest = &rest[n..];
        }
        if quota > 0 {
            let total: i64 = c.query_row("SELECT ifnull(sum(bytes), 0) FROM recording WHERE camera_id = ?1", [camera as i64], |r| r.get(0)).map_err(|e| e.to_string())?;
            let mut total = (total as u64).saturating_sub(doomed.iter().map(|r: &FileRow| r.bytes).sum());
            for r in rest {
                if total <= quota as u64 {
                    break;
                }
                total = total.saturating_sub(r.bytes);
                doomed.push(r.clone());
            }
        }
        doomed
    };
    let n = delete_files(db, root, &doomed, now_ms)?;
    if n > 0 {
        tracing::info!("camera {camera}: retention deleted {n} recording files");
    }
    Ok(n)
}

/// What the disk-full guard needs free: max(5 % of the volume, 1 h at `bytes_per_s`).
pub(crate) fn guard_need(total: u64, bytes_per_s: u64) -> u64 {
    (total / 20).max(bytes_per_s.saturating_mul(3600))
}

/// The disk-full guard: while free < [`guard_need`], the oldest unlocked files of every camera
/// go, whatever retention says. `space` gives (total, free). Returns (files deleted, enough
/// space now).
pub(crate) fn guard(db: &Mutex<Connection>, root: &Path, bytes_per_s: u64, now_ms: u64, space: impl Fn(&Path) -> Option<(u64, u64)>) -> Result<(usize, bool), String> {
    let Some((total, free)) = space(root) else { return Ok((0, true)) };
    let need = guard_need(total, bytes_per_s);
    if free >= need {
        return Ok((0, true));
    }
    let cands = {
        let c = db.lock().unwrap_or_else(|e| e.into_inner());
        candidates(&c, None, now_ms)?
    };
    let mut doomed = Vec::new();
    let mut est = free;
    for r in cands {
        if est >= need {
            break;
        }
        est += r.bytes;
        doomed.push(r);
    }
    let n = delete_files(db, root, &doomed, now_ms)?;
    if n > 0 {
        tracing::warn!("recordings folder nearly full: the disk-full guard deleted {n} files");
    }
    Ok((n, est >= need))
}

/// Every camera with recordings in the index.
pub(crate) fn cameras_with_files(c: &Connection) -> Result<Vec<u64>, String> {
    let mut st = c.prepare("SELECT DISTINCT camera_id FROM recording").map_err(|e| e.to_string())?;
    let rows = st.query_map([], |r| r.get::<_, i64>(0)).map_err(|e| e.to_string())?;
    rows.map(|r| r.map(|v| v as u64).map_err(|e| e.to_string())).collect()
}

/// The files below the folder that look like recordings (`<cam>/<role>/Y/M/D/*.mp4`),
/// relative paths.
pub(crate) fn walk(root: &Path) -> Vec<String> {
    fn dirs(p: &Path) -> Vec<(String, PathBuf)> {
        let Ok(rd) = std::fs::read_dir(p) else { return Vec::new() };
        rd.filter_map(Result::ok).map(|e| (e.file_name().to_string_lossy().into_owned(), e.path())).collect()
    }
    let mut out = Vec::new();
    for (cam, cp) in dirs(root) {
        if cam.parse::<u64>().is_err() || !cp.is_dir() {
            continue;
        }
        for (role, rp) in dirs(&cp) {
            for (y, yp) in dirs(&rp) {
                for (m, mp) in dirs(&yp) {
                    for (d, dp) in dirs(&mp) {
                        for (f, _) in dirs(&dp) {
                            let rel = format!("{cam}/{role}/{y}/{m}/{d}/{f}");
                            if parse_rel(&rel).is_some() {
                                out.push(rel);
                            }
                        }
                    }
                }
            }
        }
    }
    out.sort();
    out
}

/// Ticks per file limit.
pub(crate) fn secs_90k(s: u32) -> u64 {
    u64::from(s) * TICKS_PER_S
}

#[cfg(test)]
mod tests {
    use super::*;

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
        let n = retention(&db, &root, 1, now).unwrap();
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
        retention(&db, &root, 1, now).unwrap();
        let c = db.lock().unwrap();
        let total: i64 = c.query_row("SELECT sum(bytes) FROM recording", [], |r| r.get(0)).unwrap();
        assert!(total <= 10_000, "{total}");
        assert_eq!(c.query_row("SELECT count(*) FROM recording WHERE locked = 1", [], |r| r.get::<_, i64>(0)).unwrap(), 1);
        drop(c);
        // keep_days 0 and no quota: nothing
        db.lock().unwrap().execute("UPDATE camera_setting SET keep_days = 0, quota_bytes = 0", []).unwrap();
        assert_eq!(retention(&db, &root, 1, now).unwrap(), 0);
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
        // 100 MB volume with 2 MB free: needs 5 MB (5 %) → 3 files of 1 MB
        let space = |_: &Path| Some((100_000_000u64, 2_000_000u64));
        assert_eq!(guard(&db, &root, 0, now, space).unwrap(), (3, true));
        assert_eq!(count(&db.lock().unwrap(), "recording"), 7);
        // the bit rate rule: 1 h at 10 kB/s = 36 MB, more than everything left
        assert_eq!(guard(&db, &root, 10_000, now, space).unwrap(), (7, false));
        // enough space: nothing
        assert_eq!(guard(&db, &root, 0, now, |_: &Path| Some((100, 50))).unwrap(), (0, true));
        assert_eq!(guard_need(1000, 0), 50);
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
            candidates(&c, Some(1), now).unwrap()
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
        assert_eq!(delete_files(&db, &root, &cands, now).unwrap(), 3, "days 0, 4 and 5");
        for (i, r) in cands.iter().enumerate() {
            let kept = (1..=3).contains(&i);
            assert_eq!(root.join(&r.file).exists(), kept, "day {i}");
        }
        let c = db.lock().unwrap();
        assert_eq!(count(&c, "recording"), 3);
        assert_eq!(count(&c, "event"), 3);
        drop(c);
        // nothing left to delete twice
        assert_eq!(delete_files(&db, &root, &cands, now).unwrap(), 0);
    }
}
