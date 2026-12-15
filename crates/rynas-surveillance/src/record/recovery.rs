//! Crash recovery at the daemon's start (`docs/surveillance/01-architecture.md` §6): files left
//! open are cut to their last complete fragment (`rynas_mp4::reader::scan`) and their rows
//! closed with the rebuilt fragment index; rows whose file is gone are dropped; when the
//! folder's meta file names another index (the index was lost or the disk swapped) the files
//! the index does not know are indexed again (`cause = unknown`, one clip per run of files that
//! share a decode-time origin, i.e. were written as one clip); clips left open are closed.
//! One folder at a time (`recording.folder_id`); a folder that cannot be read is skipped, its
//! rows kept. Retention and the folders' limits follow in the cleanup run
//! ([`super::housekeep::run`]). Nothing is written when nothing needs it.

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use rusqlite::{Connection, params};
use rynas_api_types::surveillance::StreamRole;

use super::RecoveryReport;
use super::files::{self, FolderLock, FragIndex};
use crate::media::{TICKS_PER_MS, ms_to_90k};

/// What a scan says about a file.
struct Scanned {
    valid_len: u64,
    cut: u64,
    /// (first tfdt, end tfdt) of the video
    span: (u64, u64),
    frag_index: Vec<u8>,
    codec: String,
    record: Vec<u8>,
    width: u32,
    height: u32,
}

/// Scans (and cuts back to its last complete fragment) a file; `None`: not a usable recording
/// (no init segment, no fragment).
fn scan_fix(path: &Path) -> Result<Option<Scanned>, String> {
    let mut f = match File::options().read(true).write(true).open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    let Ok(idx) = rynas_mp4::reader::scan(&mut f) else { return Ok(None) };
    let (Some(span), Some(v)) = (idx.video_span(), idx.init.video_track()) else { return Ok(None) };
    let codec = match &v.sample_entry {
        b"avc1" | b"avc3" => "h264",
        b"hvc1" | b"hev1" => "h265",
        _ => return Ok(None),
    };
    let cut = idx.file_len - idx.valid_len;
    if cut > 0 {
        f.set_len(idx.valid_len).and_then(|_| f.sync_all()).map_err(|e| format!("{}: {e}", path.display()))?;
    }
    Ok(Some(Scanned {
        valid_len: idx.valid_len,
        cut,
        span,
        frag_index: FragIndex::from_scan(&idx).bytes(),
        codec: codec.into(),
        record: v.codec_config.clone(),
        width: u32::from(v.width),
        height: u32::from(v.height),
    }))
}

fn q<T>(r: rusqlite::Result<T>) -> Result<T, String> {
    r.map_err(|e| e.to_string())
}

fn sample_entry(c: &Connection, s: &Scanned) -> Result<i64, String> {
    let found = c.query_row(
        "SELECT id FROM sample_entry WHERE codec = ?1 AND avcc_hvcc = ?2 AND width = ?3 AND height = ?4",
        params![s.codec, s.record, s.width, s.height],
        |r| r.get::<_, i64>(0),
    );
    match found {
        Ok(id) => Ok(id),
        Err(rusqlite::Error::QueryReturnedNoRows) => {
            q(c.execute("INSERT INTO sample_entry (codec, avcc_hvcc, width, height) VALUES (?1, ?2, ?3, ?4)", params![s.codec, s.record, s.width, s.height]))?;
            Ok(c.last_insert_rowid())
        }
        Err(e) => Err(e.to_string()),
    }
}

/// See the module's documentation.
pub(crate) fn recover(db: &Mutex<Connection>, folder_id: u64, root: &Path, locks: &Mutex<HashMap<PathBuf, FolderLock>>) -> Result<RecoveryReport, String> {
    let mut rep = RecoveryReport::default();
    let meta = files::read_meta(root)?;
    {
        let mut l = locks.lock().unwrap_or_else(|e| e.into_inner());
        if meta.is_some()
            && !l.contains_key(root)
            && let Some(lock) = files::claim(root, db, false)?
        {
            l.insert(root.to_path_buf(), lock);
        }
    }
    let db_index = files::db_meta(&db.lock().unwrap_or_else(|e| e.into_inner()), files::INDEX_UUID);
    let matched = meta.as_ref().is_some_and(|m| Some(&m.index) == db_index.as_ref());

    // 1. files left open
    let open: Vec<(i64, String, i64)> = {
        let c = db.lock().unwrap_or_else(|e| e.into_inner());
        let mut st = q(c.prepare("SELECT id, file, start_90k FROM recording WHERE open != 0 AND folder_id = ?1"))?;
        let rows = q(st.query_map([folder_id as i64], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))))?;
        q(rows.collect::<Result<Vec<_>, _>>())?
    };
    for (id, file, start) in open {
        let path = root.join(&file);
        let s = scan_fix(&path)?;
        let c = db.lock().unwrap_or_else(|e| e.into_inner());
        match s {
            Some(s) => {
                if s.cut > 0 {
                    rep.truncated += 1;
                    rep.cut_bytes += s.cut;
                }
                let end = start as u64 + (s.span.1 - s.span.0);
                q(c.execute("UPDATE recording SET end_90k = ?1, bytes = ?2, frag_index = ?3, open = 0 WHERE id = ?4", params![end as i64, s.valid_len as i64, s.frag_index, id]))?;
            }
            None => {
                // nothing usable in it (or gone)
                let _ = std::fs::remove_file(&path);
                q(c.execute("DELETE FROM recording WHERE id = ?1", [id]))?;
                rep.dropped += 1;
            }
        }
    }

    // 2. rows without their file
    let gone: Vec<i64> = {
        let c = db.lock().unwrap_or_else(|e| e.into_inner());
        let mut st = q(c.prepare("SELECT id, file FROM recording WHERE folder_id = ?1"))?;
        let rows = q(st.query_map([folder_id as i64], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))))?;
        let mut gone = Vec::new();
        for r in rows {
            let (id, file) = q(r)?;
            if !root.join(&file).exists() {
                gone.push(id);
            }
        }
        gone
    };
    if !gone.is_empty() {
        let mut c = db.lock().unwrap_or_else(|e| e.into_inner());
        let tx = q(c.transaction())?;
        for id in &gone {
            let ev: Option<i64> = q(tx.query_row("SELECT event_id FROM recording WHERE id = ?1", [id], |r| r.get(0)))?;
            q(tx.execute("DELETE FROM recording WHERE id = ?1", [id]))?;
            if let Some(e) = ev {
                q(tx.execute("DELETE FROM event WHERE id = ?1 AND rec_end_ms IS NOT NULL AND NOT EXISTS (SELECT 1 FROM recording WHERE event_id = ?1)", [e]))?;
            }
        }
        q(tx.commit())?;
        rep.dropped += gone.len() as u32;
    }

    // 3. an index that is not the folder's: rebuild what it does not know
    if !matched {
        let on_disk = files::walk(root);
        if meta.is_some() || !on_disk.is_empty() {
            rebuild(db, folder_id, root, &on_disk, &mut rep)?;
            let mut l = locks.lock().unwrap_or_else(|e| e.into_inner());
            if l.contains_key(root) {
                // locked already (a meta file of another index): name this index in it
                let c = db.lock().unwrap_or_else(|e| e.into_inner());
                let index = match files::db_meta(&c, files::INDEX_UUID) {
                    Some(i) => i,
                    None => {
                        let i = files::new_uuid();
                        files::set_db_meta(&c, files::INDEX_UUID, &i)?;
                        i
                    }
                };
                let m = files::Meta { dir: meta.as_ref().map_or_else(files::new_uuid, |m| m.dir.clone()), index };
                files::write_meta(root, &m)?;
                files::set_db_meta(&c, files::DIR_UUID, &m.dir)?;
            } else if let Some(lock) = files::claim(root, db, true)? {
                l.insert(root.to_path_buf(), lock);
            }
        }
    }

    // 4. clips left open (a crash while recording or in a merge gap)
    {
        let c = db.lock().unwrap_or_else(|e| e.into_inner());
        let n: i64 = q(c.query_row("SELECT count(*) FROM event WHERE rec_end_ms IS NULL", [], |r| r.get(0)))?;
        if n > 0 {
            q(c.execute(
                "UPDATE event SET \
                   rec_end_ms = coalesce((SELECT max(end_90k) FROM recording r WHERE r.event_id = event.id) / 90, rec_start_ms, start_ms), \
                   rec_start_ms = coalesce(rec_start_ms, start_ms), \
                   end_ms = coalesce(end_ms, (SELECT max(end_90k) FROM recording r WHERE r.event_id = event.id) / 90, start_ms), \
                   bytes = (SELECT ifnull(sum(bytes), 0) FROM recording r WHERE r.event_id = event.id) \
                 WHERE rec_end_ms IS NULL",
                [],
            ))?;
        }
    }

    // retention and the folders' limits: the cleanup run after every folder is recovered
    Ok(rep)
}

/// A file found below the folder: relative path, start (90 kHz), decode-time origin, scan.
type Found = (String, u64, u64, Scanned);

/// Indexes the files the index does not know.
fn rebuild(db: &Mutex<Connection>, folder_id: u64, root: &Path, on_disk: &[String], rep: &mut RecoveryReport) -> Result<(), String> {
    let known: HashSet<String> = {
        let c = db.lock().unwrap_or_else(|e| e.into_inner());
        // every folder's: `recording.file` is unique, and a file another folder's row names is
        // not indexed twice
        let mut st = q(c.prepare("SELECT file FROM recording"))?;
        let rows = q(st.query_map([], |r| r.get::<_, String>(0)))?;
        q(rows.collect::<Result<HashSet<_>, _>>())?
    };
    // (camera, role) → files in time order: (rel, start_90k, origin, scan)
    let mut groups: Vec<((u64, StreamRole), Vec<Found>)> = Vec::new();
    let mut by_key: HashMap<(u64, StreamRole), usize> = HashMap::new();
    let mut sorted: Vec<(u64, StreamRole, u64, &String)> = on_disk.iter().filter(|f| !known.contains(*f)).filter_map(|f| files::parse_rel(f).map(|(c, r, s)| (c, r, s, f))).collect();
    sorted.sort_by_key(|x| (x.0, files::role_str(x.1), x.2));
    for (cam, role, start_ms, rel) in sorted {
        let exists = {
            let c = db.lock().unwrap_or_else(|e| e.into_inner());
            q(c.query_row("SELECT count(*) FROM camera WHERE id = ?1", [cam as i64], |r| r.get::<_, i64>(0)))? > 0
        };
        if !exists {
            continue; // a deleted camera's files: left alone
        }
        let Some(s) = scan_fix(&root.join(rel))? else { continue };
        if s.cut > 0 {
            rep.truncated += 1;
            rep.cut_bytes += s.cut;
        }
        let start = ms_to_90k(start_ms);
        let origin = start.saturating_sub(s.span.0);
        let i = *by_key.entry((cam, role)).or_insert_with(|| {
            groups.push(((cam, role), Vec::new()));
            groups.len() - 1
        });
        groups[i].1.push((rel.clone(), start, origin, s));
    }
    let mut c = db.lock().unwrap_or_else(|e| e.into_inner());
    let tx = q(c.transaction())?;
    for ((cam, role), list) in groups {
        // runs of files sharing an origin (± 2 ms: names are in ms) are one clip
        let mut runs: Vec<Vec<Found>> = Vec::new();
        for f in list {
            match runs.last_mut() {
                Some(r) if r[0].2.abs_diff(f.2) <= 2 * TICKS_PER_MS => r.push(f),
                _ => runs.push(vec![f]),
            }
        }
        for run in runs {
            let first = run[0].1 / TICKS_PER_MS;
            let last = run.iter().map(|f| f.1 + (f.3.span.1 - f.3.span.0)).max().unwrap_or(run[0].1) / TICKS_PER_MS;
            let bytes: u64 = run.iter().map(|f| f.3.valid_len).sum();
            q(tx.execute(
                "INSERT INTO event (camera_id, kind, source, start_ms, end_ms, cause, rec_start_ms, rec_end_ms, bytes) VALUES (?1, 'other', 'none', ?2, ?3, 'unknown', ?2, ?3, ?4)",
                params![cam as i64, first as i64, last as i64, bytes as i64],
            ))?;
            let ev = tx.last_insert_rowid();
            for (i, (rel, start, _, s)) in run.iter().enumerate() {
                let se = sample_entry(&tx, s)?;
                let end = start + (s.span.1 - s.span.0);
                let gap = i > 0 && run[i - 1].1 + (run[i - 1].3.span.1 - run[i - 1].3.span.0) < *start;
                q(tx.execute(
                    "INSERT INTO recording (camera_id, stream_id, file, start_90k, end_90k, bytes, sample_entry_id, frag_index, event_id, open, role, gap_before, folder_id) \
                     VALUES (?1, (SELECT id FROM stream WHERE camera_id = ?1 AND role = ?2), ?3, ?4, ?5, ?6, ?7, ?8, ?9, 0, ?2, ?10, ?11)",
                    params![cam as i64, files::role_str(role), rel, *start as i64, end as i64, s.valid_len as i64, se, s.frag_index, ev, gap, folder_id as i64],
                ))?;
                rep.rebuilt += 1;
            }
        }
    }
    q(tx.commit())
}
