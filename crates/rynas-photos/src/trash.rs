//! The Trash (`/photos/trash`): photos deleted from Photos. A deletion still goes through the
//! file manager into the shared folder's recycle bin (`<share>/#recycle/<folders>/<name>`,
//! `Copy #n of <name>` when the name is taken; the bin's own cleanup empties it after the days
//! set for the folder). Before that, Photos records here what it deletes ([`put`]): where each
//! file of the stack goes and came from, the picture's hash (its thumbnail stays in the cache)
//! and what belongs to the photo in Photos only: its albums, everyone's favorite and archive
//! marks, its edits. The page puts files back with a move of the file manager (as the user,
//! whose rights decide) and tells Photos ([`restore`]); once the photo is indexed again,
//! [`reattach`] gives it back its albums, marks and edits. Everyone who reads the library sees
//! its deleted photos, as the shared folder's recycle bin shows them.

use rusqlite::{Connection, OptionalExtension, params};
use rynas_api_types::photos::{TrashEntry, TrashFile, TrashList};
use serde_json::{Value, json};

use rynas_api_types::photos::MAX_IDS;

/// A restore that left no photo after this long is shown again (the move failed).
const RESTORE_WAIT_S: i64 = 3600;

fn now() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)
}

/// Where the file manager names a file of a library: the user's home share for their own
/// library (their `~/Photos`), the share of the same name for a shared one.
fn vpath(kind: &str, library: &str, rel: &str) -> String {
    if kind == "personal" { format!("/home/Photos/{rel}") } else { format!("/{library}/{rel}") }
}

/// The file of `vpath` in its share's recycle bin: `(bin folder, name, folder it came from)`.
fn in_bin(vpath: &str) -> Option<(String, String, String)> {
    let mut parts = vpath.trim_start_matches('/').splitn(2, '/');
    let share = parts.next().filter(|s| !s.is_empty())?;
    let rest = parts.next()?;
    let (dirs, name) = match rest.rsplit_once('/') {
        Some((d, n)) => (Some(d), n),
        None => (None, rest),
    };
    let bin = match dirs {
        Some(d) => format!("/{share}/{}/{d}", rynas_files_names::RECYCLE),
        None => format!("/{share}/{}", rynas_files_names::RECYCLE),
    };
    let dest = match dirs {
        Some(d) => format!("/{share}/{d}"),
        None => format!("/{share}"),
    };
    Some((bin, name.to_string(), dest))
}

/// The photo being recorded, read from the index.
struct Head {
    library: i64,
    lkind: String,
    lname: String,
    hash: Option<Vec<u8>>,
    kind: String,
    taken: Option<i64>,
    width: Option<u32>,
    height: Option<u32>,
    rel: String,
}

/// An entry waiting for its photo to come back.
struct Waiting {
    id: i64,
    library: i64,
    rel: String,
    hash: Option<Vec<u8>>,
    keep: String,
    since: i64,
}

/// The recycle bin's folder name (rynas-files' `shares::RECYCLE`, Samba's repository).
mod rynas_files_names {
    pub const RECYCLE: &str = "#recycle";
}

/// `POST trash`: records the photos of `ids` (whole stacks) the user is about to delete into
/// the recycle bin; only those in libraries they may change. Returns how many.
pub fn put(c: &Connection, user: &str, ids: &[i64]) -> Result<u32, String> {
    if ids.len() > MAX_IDS {
        return Err(format!("at most {MAX_IDS} items at once"));
    }
    let tops = crate::marks::tops(c, user, ids)?;
    let tx = c.unchecked_transaction().map_err(|e| e.to_string())?;
    let at = now();
    let mut n = 0;
    for top in tops {
        let head: Option<Head> = tx
            .query_row(
                "SELECT a.library_id, l.kind, l.name, a.hash_b3, a.kind, a.taken_at_utc, a.width, a.height, a.rel_path FROM asset a
                 JOIN library l ON l.id = a.library_id
                 JOIN library_reader r ON r.library_id = a.library_id AND r.user = ?2 AND r.write = 1
                 WHERE a.id = ?1",
                params![top, user],
                |r| {
                    Ok(Head {
                        library: r.get(0)?,
                        lkind: r.get(1)?,
                        lname: r.get(2)?,
                        hash: r.get(3)?,
                        kind: r.get(4)?,
                        taken: r.get(5)?,
                        width: r.get(6)?,
                        height: r.get(7)?,
                        rel: r.get(8)?,
                    })
                },
            )
            .optional()
            .map_err(|e| e.to_string())?;
        let Some(Head { library, lkind, lname, hash, kind, taken, width, height, rel }) = head else { continue };
        let files: Vec<TrashFile> = {
            let mut st = tx
                .prepare_cached("SELECT rel_path, size, mtime FROM asset WHERE (id = ?1 OR stack_id = ?1) AND library_id = ?2 ORDER BY id = ?1 DESC, rel_path")
                .map_err(|e| e.to_string())?;
            let rows = st
                .query_map(params![top, library], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?, r.get::<_, i64>(2)?)))
                .map_err(|e| e.to_string())?;
            let mut out = Vec::new();
            for r in rows {
                let (rel, size, mtime) = r.map_err(|e| e.to_string())?;
                if let Some((bin_dir, name, dest_dir)) = in_bin(&vpath(&lkind, &lname, &rel)) {
                    out.push(TrashFile { bin_dir, name, size: size.max(0) as u64, mtime, dest_dir });
                }
            }
            out
        };
        let files = serde_json::to_string(&files).map_err(|e| e.to_string())?;
        // the same files recorded before: a deletion that failed and is asked again
        tx.execute("DELETE FROM trash WHERE library_id = ?1 AND rel_path = ?2 AND files = ?3 AND restoring = 0", params![library, rel, files]).map_err(|e| e.to_string())?;
        tx.execute(
            "INSERT INTO trash (library_id, rel_path, hash, kind, taken, width, height, files, keep, by_user, deleted) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            params![library, rel, hash, kind, taken, width, height, files, keep(&tx, top)?.to_string(), user, at],
        )
        .map_err(|e| e.to_string())?;
        n += 1;
    }
    tx.commit().map_err(|e| e.to_string())?;
    Ok(n)
}

/// What belongs to photo `id` in Photos only, to give back when it returns.
fn keep(c: &Connection, id: i64) -> Result<Value, String> {
    let e = |x: rusqlite::Error| x.to_string();
    let marks: Vec<Value> = c
        .prepare_cached("SELECT user, favorite, archived FROM mark WHERE asset_id = ?1")
        .map_err(e)?
        .query_map(params![id], |r| Ok(json!([r.get::<_, String>(0)?, r.get::<_, i64>(1)?, r.get::<_, i64>(2)?])))
        .map_err(e)?
        .collect::<Result<_, _>>()
        .map_err(e)?;
    // with who added it and when (an album shows an item while its adder reads it), and when the
    // album was made: the id of a deleted album may be another one's by then
    let albums: Vec<Value> = c
        .prepare_cached("SELECT x.album_id, x.added_by, x.added, b.created FROM album_asset x JOIN album b ON b.id = x.album_id WHERE x.asset_id = ?1")
        .map_err(e)?
        .query_map(params![id], |r| Ok(json!([r.get::<_, i64>(0)?, r.get::<_, Option<String>>(1)?, r.get::<_, i64>(2)?, r.get::<_, i64>(3)?])))
        .map_err(e)?
        .collect::<Result<_, _>>()
        .map_err(e)?;
    let edit: Option<Value> = c
        .query_row(
            "SELECT rating, description, taken_utc, taken_tz, place, lat, lon, by_user FROM asset_edit WHERE asset_id = ?1",
            params![id],
            |r| {
                Ok(json!({
                    "rating": r.get::<_, Option<i64>>(0)?, "description": r.get::<_, Option<String>>(1)?,
                    "taken_utc": r.get::<_, Option<i64>>(2)?, "taken_tz": r.get::<_, Option<i64>>(3)?,
                    "place": r.get::<_, i64>(4)?, "lat": r.get::<_, Option<f64>>(5)?, "lon": r.get::<_, Option<f64>>(6)?,
                    "by": r.get::<_, String>(7)?,
                }))
            },
        )
        .optional()
        .map_err(e)?;
    let turn: i64 = c.query_row("SELECT turn FROM asset WHERE id = ?1", params![id], |r| r.get(0)).optional().map_err(e)?.unwrap_or(0);
    Ok(json!({ "marks": marks, "albums": albums, "edit": edit, "turn": turn }))
}

/// `GET trash`: the deleted photos of the libraries the user reads.
pub fn list(c: &Connection, user: &str) -> Result<TrashList, String> {
    let mut st = c
        .prepare_cached(
            "SELECT t.id, t.kind, t.taken, t.width, t.height, t.deleted, t.by_user, t.files, r.write FROM trash t
             JOIN library_reader r ON r.library_id = t.library_id AND r.user = ?1
             WHERE t.restoring = 0 ORDER BY t.deleted DESC, t.id DESC LIMIT 10000",
        )
        .map_err(|e| e.to_string())?;
    let entries = st
        .query_map(params![user], |r| {
            let files: String = r.get(7)?;
            Ok(TrashEntry {
                id: r.get(0)?,
                kind: r.get(1)?,
                taken: r.get(2)?,
                width: r.get(3)?,
                height: r.get(4)?,
                deleted: r.get(5)?,
                by: r.get(6)?,
                files: serde_json::from_str(&files).unwrap_or_default(),
                writable: r.get::<_, i64>(8)? != 0,
            })
        })
        .map_err(|e| e.to_string())?
        .collect::<Result<_, _>>()
        .map_err(|e| e.to_string())?;
    Ok(TrashList { entries })
}

/// The ids of `ids` the user may change (their library is writable for them).
fn writable(c: &Connection, user: &str, ids: &[i64]) -> Result<Vec<i64>, String> {
    if ids.len() > MAX_IDS {
        return Err(format!("at most {MAX_IDS} items at once"));
    }
    let mut st = c
        .prepare_cached("SELECT 1 FROM trash t JOIN library_reader r ON r.library_id = t.library_id AND r.user = ?2 AND r.write = 1 WHERE t.id = ?1")
        .map_err(|e| e.to_string())?;
    let mut out = Vec::new();
    for &id in ids {
        if st.exists(params![id, user]).map_err(|e| e.to_string())? {
            out.push(id);
        }
    }
    Ok(out)
}

/// `POST trash/restore`: the page has moved the files back; the entries wait for the photos to
/// be indexed again ([`reattach`]). Returns how many.
pub fn restore(c: &Connection, user: &str, ids: &[i64]) -> Result<u32, String> {
    let ids = writable(c, user, ids)?;
    let at = now();
    for id in &ids {
        // the time the restore started, to show the entry again if nothing comes back
        c.execute("UPDATE trash SET restoring = ?2 WHERE id = ?1", params![id, at]).map_err(|e| e.to_string())?;
    }
    Ok(ids.len() as u32)
}

/// `POST trash/forget`: entries whose files are gone (deleted for good, emptied by the bin's
/// cleanup). Returns how many.
pub fn forget(c: &Connection, user: &str, ids: &[i64]) -> Result<u32, String> {
    let ids = writable(c, user, ids)?;
    for id in &ids {
        c.execute("DELETE FROM trash WHERE id = ?1", params![id]).map_err(|e| e.to_string())?;
    }
    Ok(ids.len() as u32)
}

/// The cached picture of entry `id` for `user`: its hash, when they read its library.
pub fn hash_of(c: &Connection, user: &str, id: i64) -> Result<Option<[u8; 32]>, String> {
    let h: Option<Option<Vec<u8>>> = c
        .query_row(
            "SELECT t.hash FROM trash t JOIN library_reader r ON r.library_id = t.library_id AND r.user = ?2 WHERE t.id = ?1",
            params![id, user],
            |r| r.get(0),
        )
        .optional()
        .map_err(|e| e.to_string())?;
    Ok(h.flatten().and_then(|h| <[u8; 32]>::try_from(h.as_slice()).ok()))
}

/// The photo of an entry once it is back and indexed (its stack's top): the file at its path, or
/// the same picture under a new name in the same folder (`Copy #n of`, a name taken meanwhile).
/// A copy of it elsewhere in the library is another photo, and so is a different picture that
/// took its path.
fn returned(c: &Connection, library: i64, rel: &str, hash: Option<&[u8]>) -> rusqlite::Result<Option<i64>> {
    let mut st = c.prepare_cached(
        "SELECT COALESCE(stack_id, id), rel_path, hash_b3 FROM asset
         WHERE library_id = ?1 AND (rel_path = ?3 OR (?2 IS NOT NULL AND hash_b3 = ?2)) ORDER BY rel_path = ?3 DESC, id",
    )?;
    let rows = st.query_map(params![library, hash, rel], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, Option<Vec<u8>>>(2)?)))?;
    for row in rows {
        let (id, path, h) = row?;
        // not read yet at its path (no hash): decided once it is
        let same = hash.is_none() || h.as_deref() == hash;
        if same && crate::scan::parent(&path) == crate::scan::parent(rel) {
            return Ok(Some(id));
        }
    }
    Ok(None)
}

/// The restored photos found again: each gets back its albums, marks and edits and leaves the
/// Trash; a restore that brought nothing back within [`RESTORE_WAIT_S`] is shown again.
/// Returns how many came back.
pub fn reattach(c: &Connection) -> Result<usize, String> {
    let e = |x: rusqlite::Error| x.to_string();
    let waiting: Vec<Waiting> = c
        .prepare_cached("SELECT id, library_id, rel_path, hash, keep, restoring FROM trash WHERE restoring != 0")
        .map_err(e)?
        .query_map([], |r| Ok(Waiting { id: r.get(0)?, library: r.get(1)?, rel: r.get(2)?, hash: r.get(3)?, keep: r.get(4)?, since: r.get(5)? }))
        .map_err(e)?
        .collect::<Result<_, _>>()
        .map_err(e)?;
    let mut back = 0;
    for Waiting { id, library, rel, hash, keep, since } in waiting {
        let Some(asset) = returned(c, library, &rel, hash.as_deref()).map_err(e)? else {
            if now() - since > RESTORE_WAIT_S {
                c.execute("UPDATE trash SET restoring = 0 WHERE id = ?1", params![id]).map_err(e)?;
            }
            continue;
        };
        let k: Value = serde_json::from_str(&keep).unwrap_or(Value::Null);
        let tx = c.unchecked_transaction().map_err(e)?;
        for m in k["marks"].as_array().into_iter().flatten() {
            tx.execute(
                "INSERT INTO mark (user, asset_id, favorite, archived) VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT (user, asset_id) DO UPDATE SET favorite = excluded.favorite, archived = excluded.archived",
                params![m[0].as_str().unwrap_or_default(), asset, m[1].as_i64().unwrap_or(0), m[2].as_i64().unwrap_or(0)],
            )
            .map_err(e)?;
        }
        for a in k["albums"].as_array().into_iter().flatten() {
            // [album, who added it, when, when the album was made], a number alone in older entries
            let Some(album) = a.as_i64().or_else(|| a[0].as_i64()) else { continue };
            tx.execute(
                "INSERT OR IGNORE INTO album_asset (album_id, asset_id, added, added_by)
                 SELECT id, ?2, COALESCE(?4, ?5), COALESCE(?3, owner) FROM album WHERE id = ?1 AND (?6 IS NULL OR created = ?6)",
                params![album, asset, a[1].as_str(), a[2].as_i64(), now(), a[3].as_i64()],
            )
            .map_err(e)?;
        }
        if let Some(t) = k["turn"].as_i64().filter(|t| *t != 0) {
            // the members of its stack come back on their own: the top only, as it was
            tx.execute("UPDATE asset SET turn = ?2 WHERE id = ?1 AND kind != 'video'", params![asset, i64::from(crate::thumb::quarter(t))]).map_err(e)?;
        }
        if let Some(ed) = k.get("edit").filter(|v| v.is_object()) {
            tx.execute(
                "INSERT OR IGNORE INTO asset_edit (asset_id, rating, description, taken_utc, taken_tz, place, lat, lon, by_user, updated)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
                params![
                    asset,
                    ed["rating"].as_i64(),
                    ed["description"].as_str(),
                    ed["taken_utc"].as_i64(),
                    ed["taken_tz"].as_i64(),
                    ed["place"].as_i64().unwrap_or(0),
                    ed["lat"].as_f64(),
                    ed["lon"].as_f64(),
                    ed["by"].as_str().unwrap_or_default(),
                    now()
                ],
            )
            .map_err(e)?;
            // the trigger copies an edited date and place into the asset
            tx.execute("UPDATE asset SET taken_src = taken_src WHERE id = ?1", params![asset]).map_err(e)?;
            if ed["place"].as_i64() == Some(1) {
                crate::geo::set_place(&tx, asset)?;
            }
        }
        tx.execute("DELETE FROM trash WHERE id = ?1", params![id]).map_err(e)?;
        tx.commit().map_err(e)?;
        back += 1;
    }
    Ok(back)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bin_paths_follow_the_recycle_layout() {
        assert_eq!(
            in_bin("/home/Photos/2024/Mare/a.jpg"),
            Some(("/home/#recycle/Photos/2024/Mare".into(), "a.jpg".into(), "/home/Photos/2024/Mare".into()))
        );
        assert_eq!(in_bin("/Fam/b.jpg"), Some(("/Fam/#recycle".into(), "b.jpg".into(), "/Fam".into())));
        assert_eq!(in_bin("/"), None);
    }

    #[test]
    fn a_deletion_asked_again_is_recorded_once() {
        let c = crate::db::open(std::path::Path::new(":memory:")).unwrap();
        c.execute_batch(
            "INSERT INTO library (id, key, kind, name, root) VALUES (1, 'personal:ann', 'personal', 'ann', '/r/ann');
             INSERT INTO library_reader (library_id, user, write) VALUES (1, 'ann', 1);
             INSERT INTO asset (id, library_id, rel_path, dev, ino, size, mtime, kind) VALUES (10, 1, 'a.jpg', 1, 10, 5, 7, 'photo');",
        )
        .unwrap();
        put(&c, "ann", &[10]).unwrap();
        put(&c, "ann", &[10]).unwrap();
        assert_eq!(list(&c, "ann").unwrap().entries.len(), 1);
        // another photo deleted from the same path later is another entry
        c.execute("UPDATE asset SET mtime = 8", []).unwrap();
        put(&c, "ann", &[10]).unwrap();
        assert_eq!(list(&c, "ann").unwrap().entries.len(), 2);
    }

    #[test]
    fn a_deleted_photo_comes_back_with_its_albums_marks_and_edits() {
        let c = crate::db::open(std::path::Path::new(":memory:")).unwrap();
        c.execute_batch(
            "INSERT INTO library (id, key, kind, name, root) VALUES (1, 'personal:ann', 'personal', 'ann', '/r/ann'), (2, 'shared:Fam', 'shared', 'Fam', '/srv/Fam');
             INSERT INTO library_reader (library_id, user, write) VALUES (1, 'ann', 1), (2, 'ann', 0), (2, 'bob', 1);
             INSERT INTO asset (id, library_id, rel_path, dev, ino, size, mtime, kind, hash_b3) VALUES
                (10, 1, 'a/IMG_1.JPG', 1, 10, 5, 7, 'photo', x'0a'), (11, 1, 'a/IMG_1.DNG', 1, 11, 9, 7, 'photo', x'0b'),
                (20, 2, 'x/c.jpg', 1, 20, 1, 1, 'photo', x'14');
             UPDATE asset SET stack_id = 10 WHERE id = 11;
             INSERT INTO album (id, owner, name, kind, created, updated) VALUES (3, 'ann', 'Mare', 'manual', 0, 0);
             INSERT INTO album_asset (album_id, asset_id, added, added_by) VALUES (3, 10, 0, 'ann');
             INSERT INTO mark (user, asset_id, favorite, archived) VALUES ('ann', 10, 1, 0);
             INSERT INTO asset_edit (asset_id, rating, by_user, updated) VALUES (10, 4, 'ann', 0);",
        )
        .unwrap();
        // ann may delete her own photo (both files of its stack), not one of Fam (read only)
        assert_eq!(put(&c, "ann", &[11, 20]).unwrap(), 1);
        let l = list(&c, "ann").unwrap();
        assert_eq!(l.entries.len(), 1);
        let names: Vec<_> = l.entries[0].files.iter().map(|f| (f.bin_dir.as_str(), f.name.as_str(), f.mtime)).collect();
        assert_eq!(names, [("/home/#recycle/Photos/a", "IMG_1.JPG", 7), ("/home/#recycle/Photos/a", "IMG_1.DNG", 7)]);
        assert!(list(&c, "bob").unwrap().entries.is_empty(), "bob does not read ann's library");
        let id = l.entries[0].id;
        // the files go; the photo is gone from the index with its albums, marks and edits
        c.execute("DELETE FROM asset WHERE library_id = 1", []).unwrap();
        assert_eq!(restore(&c, "bob", &[id]).unwrap(), 0);
        assert_eq!(restore(&c, "ann", &[id]).unwrap(), 1);
        assert!(list(&c, "ann").unwrap().entries.is_empty(), "hidden while it comes back");
        assert_eq!(reattach(&c).unwrap(), 0, "not indexed yet");
        // a copy of it in another folder is not the photo coming back, nor another picture at its path
        c.execute_batch(
            "INSERT INTO asset (id, library_id, rel_path, dev, ino, size, mtime, kind, hash_b3) VALUES
                (25, 1, 'b/copy.JPG', 1, 25, 5, 7, 'photo', x'0a'), (26, 1, 'a/IMG_1.JPG', 1, 26, 5, 8, 'photo', x'0c');",
        )
        .unwrap();
        assert_eq!(reattach(&c).unwrap(), 0);
        c.execute("DELETE FROM asset WHERE id = 26", []).unwrap();
        // indexed again under a new id
        c.execute_batch(
            "INSERT INTO asset (id, library_id, rel_path, dev, ino, size, mtime, kind, hash_b3) VALUES
                (30, 1, 'a/IMG_1.JPG', 1, 30, 5, 7, 'photo', x'0a'), (31, 1, 'a/IMG_1.DNG', 1, 31, 9, 7, 'photo', x'0b');
             UPDATE asset SET stack_id = 30 WHERE id = 31;",
        )
        .unwrap();
        assert_eq!(reattach(&c).unwrap(), 1);
        assert_eq!(c.query_row("SELECT COUNT(*) FROM album_asset WHERE album_id = 3 AND asset_id = 30", [], |r| r.get::<_, i64>(0)).unwrap(), 1);
        // and the album shows it: it knows who added it
        c.execute("UPDATE asset SET taken_at_utc = 100", []).unwrap();
        assert_eq!(crate::albums::get(&c, "ann", 3).unwrap().unwrap().items, 1);
        assert_eq!(c.query_row("SELECT favorite FROM mark WHERE user = 'ann' AND asset_id = 30", [], |r| r.get::<_, i64>(0)).unwrap(), 1);
        assert_eq!(c.query_row("SELECT rating FROM asset_edit WHERE asset_id = 30", [], |r| r.get::<_, i64>(0)).unwrap(), 4);
        assert_eq!(c.query_row("SELECT COUNT(*) FROM trash", [], |r| r.get::<_, i64>(0)).unwrap(), 0);
    }
}
