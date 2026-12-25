//! The footage index of package P (step 1): a camera's recording rows in time order with
//! their fragments at **absolute** times (`start_90k + (frag.start − first.start)`), from
//! `recording.frag_index`; the tail of a file still being written (the index lags ≤ 10 s) is
//! read with `rynas_mp4::reader::scan`. Paths come from the index only and stay below the
//! recordings root ([`path_of`]).

use std::path::PathBuf;
use std::sync::Arc;

pub use crate::storage::Roots;

use rusqlite::{Connection, params};
use rynas_api_types::surveillance::VideoCodec;

use crate::media::{TICKS_PER_MS, TICKS_PER_S, VideoParams};
use crate::record::files::decode_frag_index;

/// Longest a recording file spans (files are ≤ 60 s; margin for the lower bound of queries).
pub const FILE_SPAN_MAX_90K: u64 = 5 * 60 * TICKS_PER_S;
/// A hole between fragments longer than this is skipped with a `Jump`.
pub const HOLE_90K: u64 = TICKS_PER_S;

/// A file's decoder configuration (`sample_entry`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub id: i64,
    pub codec: VideoCodec,
    pub record: Vec<u8>,
    pub width: u32,
    pub height: u32,
}

impl Entry {
    /// The stream parameters [`crate::live::init_segment`] takes.
    pub fn params(&self) -> VideoParams {
        VideoParams { codec: self.codec, record: bytes::Bytes::from(self.record.clone()), width: self.width, height: self.height, rfc6381: String::new() }
    }

    /// The init segment (one video track, id 1, 90 kHz) and its MIME type.
    pub fn init(&self) -> Result<(Vec<u8>, String), String> {
        crate::live::init_segment(&self.params())
    }
}

/// One stored fragment at its absolute time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AbsFrag {
    /// Byte offset of its `moof` in the file.
    pub offset: u64,
    /// `moof` + `mdat` bytes.
    pub len: u64,
    /// Unix 90 kHz.
    pub start_90k: u64,
    pub duration: u64,
    pub key: bool,
}

impl AbsFrag {
    /// Its time in Unix ms (what `keyframes` answers and `keyframe?t=` takes).
    pub fn t_ms(&self) -> u64 {
        self.start_90k / TICKS_PER_MS
    }

    pub fn end_90k(&self) -> u64 {
        self.start_90k + self.duration
    }
}

/// One recording row and its fragments.
#[derive(Debug, Clone)]
pub struct FileRow {
    pub id: u64,
    /// Relative to its recordings folder's root.
    pub file: String,
    /// The recordings folder it is in (`recording.folder_id`).
    pub folder_id: u64,
    pub start_90k: u64,
    pub end_90k: u64,
    pub event_id: Option<u64>,
    pub open: bool,
    pub gap_before: bool,
    pub bytes: u64,
    pub entry: Option<Arc<Entry>>,
    /// Length of the init segment (the first fragment's offset), 0 when unknown.
    pub init_len: u64,
    pub frags: Vec<AbsFrag>,
    /// The scanned valid length of an open file (after [`FileRow::rescan`]).
    pub valid_len: Option<u64>,
}

impl FileRow {
    /// Reads the file's fragments again from the file itself (an open file's tail).
    pub fn rescan(&mut self, roots: &Roots) -> Result<(), String> {
        let Some(p) = path_of(roots, self) else { return Err(format!("{}: not below the recordings folder", self.file)) };
        let mut f = match std::fs::File::open(&p) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                self.frags.clear();
                self.valid_len = Some(0);
                return Ok(());
            }
            Err(e) => return Err(format!("{}: {e}", p.display())),
        };
        let idx = rynas_mp4::reader::scan(&mut f).map_err(|e| format!("{}: {e}", p.display()))?;
        super::remux::check_clock(&idx.init).map_err(|e| format!("{}: {e}", p.display()))?;
        let Some(vid) = idx.init.video_track().map(|t| t.id) else { return Err(format!("{}: no video track", p.display())) };
        let mut first = None;
        self.frags = idx
            .fragments
            .iter()
            .filter_map(|fr| {
                let t = fr.track(vid)?;
                let f0 = *first.get_or_insert(t.start);
                Some(AbsFrag { offset: fr.offset, len: fr.len, start_90k: self.start_90k + t.start.saturating_sub(f0), duration: t.duration, key: t.keyframe })
            })
            .collect();
        self.init_len = idx.init.len;
        self.valid_len = Some(idx.valid_len);
        Ok(())
    }
}

/// A row's file below its folder's root, only when it stays below it (no absolute path, no
/// `..`) and the folder is known ([`Roots::path_of`]).
pub fn path_of(roots: &Roots, row: &FileRow) -> Option<PathBuf> {
    roots.path_of(row.folder_id, &row.file)
}

fn codec_of(s: &str) -> VideoCodec {
    match s {
        "h264" => VideoCodec::H264,
        "h265" => VideoCodec::H265,
        _ => VideoCodec::Unknown,
    }
}

const COLS: &str = "r.id, r.file, r.start_90k, r.end_90k, r.event_id, r.open, r.gap_before, r.bytes, r.frag_index, \
    r.sample_entry_id, s.codec, s.avcc_hvcc, s.width, s.height, r.folder_id";

/// Rows read from the index; the sample entries shared by id.
struct Rows {
    entries: Vec<Arc<Entry>>,
}

impl Rows {
    fn row(&mut self, r: &rusqlite::Row<'_>) -> rusqlite::Result<FileRow> {
        let blob: Vec<u8> = r.get(8)?;
        let entry = match r.get::<_, Option<i64>>(9)? {
            Some(id) => match self.entries.iter().find(|e| e.id == id) {
                Some(e) => Some(e.clone()),
                None => match r.get::<_, Option<String>>(10)? {
                    Some(codec) => {
                        let e = Arc::new(Entry {
                            id,
                            codec: codec_of(&codec),
                            record: r.get(11)?,
                            width: r.get::<_, i64>(12)? as u32,
                            height: r.get::<_, i64>(13)? as u32,
                        });
                        self.entries.push(e.clone());
                        Some(e)
                    }
                    None => None,
                },
            },
            None => None,
        };
        let start_90k = r.get::<_, i64>(2)? as u64;
        let frags = decode_frag_index(&blob).unwrap_or_default();
        let init_len = frags.first().map(|f| f.offset).unwrap_or(0);
        let first = frags.first().map(|f| f.start).unwrap_or(0);
        Ok(FileRow {
            id: r.get::<_, i64>(0)? as u64,
            file: r.get(1)?,
            folder_id: r.get::<_, i64>(14)? as u64,
            start_90k,
            end_90k: r.get::<_, i64>(3)? as u64,
            event_id: r.get::<_, Option<i64>>(4)?.map(|v| v as u64),
            open: r.get::<_, i64>(5)? != 0,
            gap_before: r.get::<_, i64>(6)? != 0,
            bytes: r.get::<_, i64>(7)? as u64,
            entry,
            init_len,
            frags: frags
                .iter()
                .map(|f| AbsFrag { offset: f.offset, len: f.len, start_90k: start_90k + f.start.saturating_sub(first), duration: f.duration, key: f.key })
                .collect(),
            valid_len: None,
        })
    }
}

fn collect(c: &Connection, sql: &str, p: impl rusqlite::Params) -> Result<Vec<FileRow>, String> {
    let mut st = c.prepare_cached(sql).map_err(|e| e.to_string())?;
    let mut rows = Rows { entries: Vec::new() };
    let mut q = st.query(p).map_err(|e| e.to_string())?;
    let mut out = Vec::new();
    while let Some(r) = q.next().map_err(|e| e.to_string())? {
        out.push(rows.row(r).map_err(|e| e.to_string())?);
    }
    Ok(out)
}

/// The rows of `camera` that end after `from_90k` (or are open) and start before `to_90k`,
/// in time order, at most `limit`. Whatever stream they are of: one is recorded at a time, and
/// a camera changed from the main to the sub stream has both, one after the other.
pub fn rows_from(c: &Connection, camera: u64, from_90k: u64, to_90k: u64, limit: usize) -> Result<Vec<FileRow>, String> {
    let sql = format!(
        "SELECT {COLS} FROM recording r LEFT JOIN sample_entry s ON s.id = r.sample_entry_id \
         WHERE r.camera_id = ?1 AND r.start_90k >= ?2 AND r.start_90k < ?3 AND (r.end_90k > ?4 OR r.open = 1) \
         ORDER BY r.start_90k, r.id LIMIT ?5"
    );
    let big = i64::MAX as u64;
    let lower = from_90k.saturating_sub(FILE_SPAN_MAX_90K).min(big);
    collect(c, &sql, params![camera as i64, lower as i64, to_90k.min(big) as i64, from_90k.min(big) as i64, limit as i64])
}

/// The rows of `camera` after the row (`start_90k`, `id`), in time order, at most `limit`.
pub fn rows_after(c: &Connection, camera: u64, start_90k: u64, id: u64, limit: usize) -> Result<Vec<FileRow>, String> {
    let sql = format!(
        "SELECT {COLS} FROM recording r LEFT JOIN sample_entry s ON s.id = r.sample_entry_id \
         WHERE r.camera_id = ?1 AND r.start_90k >= ?2 AND (r.start_90k > ?2 OR r.id > ?3) \
         ORDER BY r.start_90k, r.id LIMIT ?4"
    );
    collect(c, &sql, params![camera as i64, start_90k as i64, id as i64, limit as i64])
}

/// The (at most two) last rows of `camera` starting at or before `t_ms`, in time order. Also
/// one that starts within that millisecond: a clip's start is its first frame's time rounded
/// down, and must find its own recording, not the one before.
pub fn rows_before(c: &Connection, camera: u64, t_ms: u64) -> Result<Vec<FileRow>, String> {
    let t_90k = t_ms.saturating_add(1).saturating_mul(TICKS_PER_MS) - 1;
    let sql = format!(
        "SELECT {COLS} FROM recording r LEFT JOIN sample_entry s ON s.id = r.sample_entry_id \
         WHERE r.camera_id = ?1 AND r.start_90k <= ?2 ORDER BY r.start_90k DESC, r.id DESC LIMIT 2"
    );
    let mut v = collect(c, &sql, params![camera as i64, t_90k.min(i64::MAX as u64) as i64])?;
    v.reverse();
    Ok(v)
}

/// One row of `camera` (any role): `None` when it is not this camera's.
pub fn row(c: &Connection, camera: u64, id: u64) -> Result<Option<FileRow>, String> {
    let sql = format!("SELECT {COLS} FROM recording r LEFT JOIN sample_entry s ON s.id = r.sample_entry_id WHERE r.id = ?1 AND r.camera_id = ?2");
    Ok(collect(c, &sql, params![id as i64, camera as i64])?.pop())
}

/// Rescans the open rows (their tails past the index).
pub fn refresh_open(roots: &Roots, rows: &mut [FileRow]) {
    for r in rows.iter_mut().filter(|r| r.open) {
        if let Err(e) = r.rescan(roots) {
            tracing::debug!("recording {}: {e}", r.id);
        }
    }
}

/// A fragment's place: (row, fragment) indexes into a slice of rows.
pub type Pos = (usize, usize);

/// The fragment after `p` (crossing rows).
pub fn next(rows: &[FileRow], p: Pos) -> Option<Pos> {
    let (mut r, mut f) = (p.0, p.1 + 1);
    while r < rows.len() {
        if f < rows[r].frags.len() {
            return Some((r, f));
        }
        r += 1;
        f = 0;
    }
    None
}

fn normalize(rows: &[FileRow], p: Pos) -> Option<Pos> {
    if rows.get(p.0).is_some_and(|r| p.1 < r.frags.len()) { Some(p) } else { first_from(rows, p.0 + 1) }
}

fn first_from(rows: &[FileRow], r: usize) -> Option<Pos> {
    (r..rows.len()).find(|&i| !rows[i].frags.is_empty()).map(|i| (i, 0))
}

/// The first key fragment at or after `p`.
pub fn key_from(rows: &[FileRow], p: Pos) -> Option<Pos> {
    let mut cur = normalize(rows, p)?;
    loop {
        if rows[cur.0].frags[cur.1].key {
            return Some(cur);
        }
        cur = next(rows, cur)?;
    }
}

/// Where playing from `t_ms` starts: the key fragment at or before `t_ms` when `t_ms` falls
/// inside footage (looking back within that file), else the first key fragment after it.
pub fn locate(rows: &[FileRow], t_ms: u64) -> Option<Pos> {
    let mut last: Option<Pos> = None;
    for (ri, r) in rows.iter().enumerate() {
        for (fi, f) in r.frags.iter().enumerate() {
            if f.t_ms() <= t_ms {
                last = Some((ri, fi));
            }
        }
    }
    let Some((ri, fi)) = last else { return first_from(rows, 0).and_then(|p| key_from(rows, p)) };
    let f = &rows[ri].frags[fi];
    if t_ms.saturating_mul(TICKS_PER_MS) < f.end_90k()
        && let Some(k) = (0..=fi).rev().find(|&i| rows[ri].frags[i].key)
    {
        return Some((ri, k));
    }
    key_from(rows, (ri, fi + 1))
}

/// The key fragment at or before `t_ms` (index only: `keyframe`, `thumb.jpg`).
pub fn key_at_or_before(rows: &[FileRow], t_ms: u64) -> Option<Pos> {
    let mut found = None;
    for (ri, r) in rows.iter().enumerate() {
        for (fi, f) in r.frags.iter().enumerate() {
            if f.key && f.t_ms() <= t_ms {
                found = Some((ri, fi));
            }
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(id: u64, start_s: u64, frags: &[(u64, u64, bool)]) -> FileRow {
        FileRow {
            id,
            file: format!("1/main/{id}.mp4"),
            folder_id: 1,
            start_90k: start_s * TICKS_PER_S,
            end_90k: 0,
            event_id: None,
            open: false,
            gap_before: false,
            bytes: 0,
            entry: None,
            init_len: 100,
            frags: frags.iter().map(|&(s, d, key)| AbsFrag { offset: 0, len: 1, start_90k: s * TICKS_PER_S, duration: d * TICKS_PER_S, key }).collect(),
            valid_len: None,
        }
    }

    #[test]
    fn paths_stay_below_the_root() {
        let roots = Roots::of([(1, PathBuf::from("/rec")), (2, PathBuf::from("/other/rec"))]);
        let mut r = row(4, 0, &[]);
        r.file = "1/main/2026/12/15/093000-4.mp4".into();
        assert_eq!(path_of(&roots, &r), Some(PathBuf::from("/rec/1/main/2026/12/15/093000-4.mp4")));
        r.folder_id = 2;
        assert_eq!(path_of(&roots, &r), Some(PathBuf::from("/other/rec/1/main/2026/12/15/093000-4.mp4")), "its own folder");
        r.folder_id = 3;
        assert_eq!(path_of(&roots, &r), None, "a folder not known");
        r.folder_id = 1;
        for bad in ["", "/etc/passwd", "../x", "1/../../x", "./1", "1//.."] {
            r.file = bad.into();
            assert_eq!(path_of(&roots, &r), None, "{bad}");
        }
    }

    #[test]
    fn fragments_are_located_across_files_and_holes() {
        // file 1: 100..106 (keys at 100, 104; 102 not key); file 2 after a hole: 200..204
        let rows = vec![row(1, 100, &[(100, 2, true), (102, 2, false), (104, 2, true)]), row(2, 200, &[(200, 2, true), (202, 2, true)])];
        assert_eq!(locate(&rows, 99_000), Some((0, 0)), "before everything: the first key");
        assert_eq!(locate(&rows, 103_500), Some((0, 0)), "inside a GOP: back to its key frame");
        assert_eq!(locate(&rows, 105_000), Some((0, 2)));
        assert_eq!(locate(&rows, 150_000), Some((1, 0)), "in a hole: the next footage");
        assert_eq!(locate(&rows, 203_000), Some((1, 1)));
        assert_eq!(locate(&rows, 300_000), None, "past the end");
        assert_eq!(key_at_or_before(&rows, 150_000), Some((0, 2)));
        assert_eq!(key_at_or_before(&rows, 99_000), None);
        assert_eq!(next(&rows, (0, 2)), Some((1, 0)));
        assert_eq!(next(&rows, (1, 1)), None);
        assert_eq!(key_from(&rows, (0, 1)), Some((0, 2)));
        assert_eq!(key_from(&rows, (0, 3)), Some((1, 0)));
    }
}
