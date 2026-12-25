//! Crash recovery at the daemon's start (`docs/surveillance/01-architecture.md` §6): files left
//! open are cut to their last complete fragment (`rynas_mp4::reader::scan`) and their rows
//! closed with the rebuilt fragment index; rows whose file is gone are dropped; when the
//! folder's meta file names another index (the index was lost or the disk swapped) the files
//! the index does not know are indexed again (`cause = unknown`, one clip per run of files that
//! share a decode-time origin, i.e. were written as one clip), and so is a file whose row never
//! reached the disk (a power cut, the system volume full): without a row nothing would ever
//! show or delete it; clips left open are closed, but for those being recorded now.
//! One folder at a time (`recording.folder_id`); a folder that cannot be read is skipped, its
//! rows kept. Retention and the folders' limits follow in the cleanup run
//! ([`super::housekeep::run`]). Nothing is written when nothing needs it.

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use rusqlite::{Connection, OptionalExtension, params};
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
/// (no init segment, no fragment). An error: it could not be read, which says nothing about it.
fn scan_fix(path: &Path) -> Result<Option<Scanned>, String> {
    let mut f = match File::options().read(true).write(true).open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    let idx = match rynas_mp4::reader::scan(&mut f) {
        Ok(i) => i,
        Err(rynas_mp4::Error::Io(e)) => return Err(format!("{}: {e}", path.display())),
        Err(rynas_mp4::Error::Invalid(_)) => return Ok(None),
    };
    let (Some((from, to)), Some(v)) = (idx.video_span(), idx.init.video_track()) else { return Ok(None) };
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
        span: (from, to.max(from)),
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

/// See the module's documentation; `ids`: the clips being recorded now (key → row). No file of
/// this folder may be being written.
pub(crate) fn recover(db: &Mutex<Connection>, folder_id: u64, root: &Path, locks: &Mutex<HashMap<PathBuf, FolderLock>>, ids: &Mutex<HashMap<u64, u64>>) -> Result<RecoveryReport, String> {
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
        let s = scan_fix(&path);
        let c = db.lock().unwrap_or_else(|e| e.into_inner());
        match s {
            Err(e) => {
                // closed as the index last knew it (at most 10 s short): retention can delete it
                tracing::warn!("recovery: {e}");
                q(c.execute("UPDATE recording SET open = 0 WHERE id = ?1", [id]))?;
            }
            Ok(Some(s)) => {
                if s.cut > 0 {
                    rep.truncated += 1;
                    rep.cut_bytes += s.cut;
                }
                let end = start as u64 + (s.span.1 - s.span.0);
                q(c.execute("UPDATE recording SET end_90k = ?1, bytes = ?2, frag_index = ?3, open = 0 WHERE id = ?4", params![end as i64, s.valid_len as i64, s.frag_index, id]))?;
                // a clip closed already (this folder's volume came back later)
                q(c.execute(
                    "UPDATE event SET rec_end_ms = max(rec_end_ms, ?1), bytes = (SELECT ifnull(sum(bytes), 0) FROM recording r WHERE r.event_id = event.id) \
                     WHERE id = (SELECT event_id FROM recording WHERE id = ?2) AND rec_end_ms IS NOT NULL",
                    params![(end / TICKS_PER_MS) as i64, id],
                ))?;
            }
            Ok(None) => {
                // nothing usable in it (or gone)
                let _ = std::fs::remove_file(&path);
                q(c.execute("DELETE FROM recording WHERE id = ?1", [id]))?;
                rep.dropped += 1;
            }
        }
    }

    // 2. rows without their file. The files are looked at without the index lock: a folder that
    // comes back while others record may have hundreds of thousands
    let mut gone: Vec<i64> = Vec::new();
    let mut last = 0i64;
    loop {
        let page: Vec<(i64, String)> = {
            let c = db.lock().unwrap_or_else(|e| e.into_inner());
            // `+`: in the order of `id` from `last`, not through the folder's index each time
            let mut st = q(c.prepare_cached("SELECT id, file FROM recording WHERE id > ?1 AND +folder_id = ?2 ORDER BY id LIMIT 1000"))?;
            let rows = q(st.query_map([last, folder_id as i64], |r| Ok((r.get(0)?, r.get(1)?))))?;
            q(rows.collect::<Result<Vec<_>, _>>())?
        };
        let Some(end) = page.last().map(|r| r.0) else { break };
        last = end;
        for (id, file) in page {
            // only a file that is surely not there: one that cannot be looked at keeps its row
            if std::fs::symlink_metadata(root.join(&file)).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound) {
                gone.push(id);
            }
        }
    }
    // a volume that went away meanwhile makes every file look gone
    if !gone.is_empty() && root.is_dir() {
        let mut c = db.lock().unwrap_or_else(|e| e.into_inner());
        let tx = q(c.transaction())?;
        for id in &gone {
            // no row: deleted meanwhile
            let ev = q(tx.query_row("SELECT event_id FROM recording WHERE id = ?1", [id], |r| r.get::<_, Option<i64>>(0)).optional())?.flatten();
            q(tx.execute("DELETE FROM recording WHERE id = ?1", [id]))?;
            if let Some(e) = ev {
                q(tx.execute("DELETE FROM event WHERE id = ?1 AND rec_end_ms IS NOT NULL AND NOT EXISTS (SELECT 1 FROM recording WHERE event_id = ?1)", [e]))?;
            }
        }
        q(tx.commit())?;
        rep.dropped += gone.len() as u32;
    }

    // 3. files the index does not know; an index that is not the folder's names itself there
    let (mut any, mut unknown) = (false, Vec::new());
    files::walk(root, |day, mut found| {
        any = true;
        drop_known(db, day, &mut found)?;
        unknown.append(&mut found);
        Ok(())
    })?;
    if !unknown.is_empty() {
        rebuild(db, folder_id, root, &unknown, &mut rep)?;
    }
    if !matched && (meta.is_some() || any) {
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

    // 4. clips left open (a crash while recording or in a merge gap)
    {
        let c = db.lock().unwrap_or_else(|e| e.into_inner());
        let live = ids.lock().unwrap_or_else(|e| e.into_inner()).values().map(u64::to_string).collect::<Vec<_>>().join(",");
        let left = format!("rec_end_ms IS NULL AND id NOT IN ({live})");
        let n: i64 = q(c.query_row(&format!("SELECT count(*) FROM event WHERE {left}"), [], |r| r.get(0)))?;
        if n > 0 {
            q(c.execute(
                &format!("UPDATE event SET \
                   rec_end_ms = coalesce((SELECT max(end_90k) FROM recording r WHERE r.event_id = event.id) / 90, rec_start_ms, start_ms), \
                   rec_start_ms = coalesce(rec_start_ms, start_ms), \
                   end_ms = coalesce(end_ms, (SELECT max(end_90k) FROM recording r WHERE r.event_id = event.id) / 90, start_ms), \
                   bytes = (SELECT ifnull(sum(bytes), 0) FROM recording r WHERE r.event_id = event.id) \
                 WHERE {left}"),
                [],
            ))?;
        }
    }

    // retention and the folders' limits: the cleanup run after every folder is recovered
    Ok(rep)
}

/// A file found below the folder: relative path, start (90 kHz), decode-time origin, scan.
type Found = (String, u64, u64, Scanned);

/// Leaves in `found`, the files of the folder `day` (with its last `/`), those the index does
/// not know. It looks at every folder's rows: `recording.file` is unique, and a file another
/// folder's row names is not indexed twice.
fn drop_known(db: &Mutex<Connection>, day: &str, found: &mut Vec<String>) -> Result<(), String> {
    // '0' comes right after '/': up to there everything is below `day`
    let end = format!("{}0", day.trim_end_matches('/'));
    let known: HashSet<String> = {
        let c = db.lock().unwrap_or_else(|e| e.into_inner());
        let mut st = q(c.prepare_cached("SELECT file FROM recording WHERE file >= ?1 AND file < ?2"))?;
        let rows = q(st.query_map([day, end.as_str()], |r| r.get::<_, String>(0)))?;
        q(rows.collect::<Result<HashSet<_>, _>>())?
    };
    found.retain(|f| !known.contains(f));
    Ok(())
}

/// Indexes `unknown`, the files the index does not know. One clip at a time: with an index that
/// was lost they are all the files there are, too many to hold with their fragment indexes, and
/// what an interrupted start has done stays done.
fn rebuild(db: &Mutex<Connection>, folder_id: u64, root: &Path, unknown: &[String], rep: &mut RecoveryReport) -> Result<(), String> {
    let mut sorted: Vec<(u64, StreamRole, u64, &String)> = unknown.iter().filter_map(|f| files::parse_rel(f).map(|(c, r, s)| (c, r, s, f))).collect();
    sorted.sort_by_key(|x| (x.0, files::role_str(x.1), x.2));
    // files of one camera and role sharing an origin (± 2 ms: names are in ms) are one clip
    let mut run: Vec<Found> = Vec::new();
    let mut of: Option<(u64, StreamRole)> = None;
    for (cam, role, start_ms, rel) in sorted {
        let exists = {
            let c = db.lock().unwrap_or_else(|e| e.into_inner());
            q(c.query_row("SELECT count(*) FROM camera WHERE id = ?1", [cam as i64], |r| r.get::<_, i64>(0)))? > 0
        };
        if !exists {
            continue; // a deleted camera's files: left alone
        }
        let s = match scan_fix(&root.join(rel)) {
            Ok(Some(s)) => s,
            Ok(None) => continue,
            Err(e) => {
                // the others are indexed all the same
                tracing::warn!("recovery: {e}");
                continue;
            }
        };
        if s.cut > 0 {
            rep.truncated += 1;
            rep.cut_bytes += s.cut;
        }
        let start = ms_to_90k(start_ms);
        let origin = start.saturating_sub(s.span.0);
        if of != Some((cam, role)) || run.first().is_some_and(|f| f.2.abs_diff(origin) > 2 * TICKS_PER_MS) {
            if let Some(key) = of {
                index_run(db, folder_id, key, &run, rep)?;
            }
            run.clear();
            of = Some((cam, role));
        }
        run.push((rel.clone(), start, origin, s));
    }
    match of {
        Some(key) => index_run(db, folder_id, key, &run, rep),
        None => Ok(()),
    }
}

/// Indexes the files `run` of a camera's stream as one clip.
fn index_run(db: &Mutex<Connection>, folder_id: u64, (cam, role): (u64, StreamRole), run: &[Found], rep: &mut RecoveryReport) -> Result<(), String> {
    let Some(head) = run.first() else { return Ok(()) };
    let first = head.1 / TICKS_PER_MS;
    let last = run.iter().map(|f| f.1 + (f.3.span.1 - f.3.span.0)).max().unwrap_or(head.1) / TICKS_PER_MS;
    let bytes: u64 = run.iter().map(|f| f.3.valid_len).sum();
    let mut c = db.lock().unwrap_or_else(|e| e.into_inner());
    let tx = q(c.transaction())?;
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
    }
    q(tx.commit())?;
    rep.rebuilt += run.len() as u32;
    Ok(())
}
