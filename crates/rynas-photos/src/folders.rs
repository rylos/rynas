//! The folder view (M2, `GET folders`): a library as it is on the disk. One folder at a time:
//! its folders with how many items are below them and their newest item as a cover, and its
//! own photos as a month's columns. Read from the index alone (`UNIQUE (library_id,
//! rel_path)` gives the range of a folder; a library's root reads all of it), so a sleeping
//! disk stays asleep. Without a
//! library, the libraries the user reads are the top folders.

use std::collections::{BTreeMap, HashMap};

use base64::Engine;
use rusqlite::{Connection, OptionalExtension, params};
use rynas_api_types::photos::{FolderEntry, FolderList, LibraryKind, Month, flag};

use crate::timeline::{SHAPE, flags, ratio, version};

fn kind_of(s: &str) -> LibraryKind {
    if s == "shared" { LibraryKind::Shared } else { LibraryKind::Personal }
}

/// A clean folder path: plain components joined by `/`; `None` for `.`, `..` or empty parts
/// in the middle.
pub fn clean(path: &str) -> Option<String> {
    let parts: Vec<&str> = path.split('/').filter(|p| !p.is_empty()).collect();
    if parts.iter().any(|p| *p == "." || *p == ".." || p.contains('\0')) {
        return None;
    }
    Some(parts.join("/"))
}

/// The range of `rel_path` below `prefix` (`a/b/` → `[a/b/, a/b0)`: `0` follows `/`).
fn bounds(prefix: &str) -> (String, String) {
    let mut upper = prefix.to_string();
    if upper.ends_with('/') {
        upper.pop();
        upper.push('0');
    }
    (prefix.to_string(), upper)
}

/// `GET folders`: `None` when the user does not read `library` (or the path is not clean).
pub fn folder(c: &Connection, user: &str, library: Option<u64>, path: &str) -> Result<Option<FolderList>, String> {
    let Some(path) = clean(path) else { return Ok(None) };
    let Some(lib) = library else { return top(c, user).map(Some) };
    let found: Option<(String, String)> = c
        .prepare_cached("SELECT l.kind, l.name FROM library l JOIN library_reader r ON r.library_id = l.id AND r.user = ?2 WHERE l.id = ?1")
        .and_then(|mut st| st.query_row(params![lib as i64, user], |r| Ok((r.get(0)?, r.get(1)?))).optional())
        .map_err(|e| e.to_string())?;
    let Some((kind, name)) = found else { return Ok(None) };
    let prefix = if path.is_empty() { String::new() } else { format!("{path}/") };
    let (lo, hi) = bounds(&prefix);
    // two statements: a plain range lets SQLite walk only the folder's part of the
    // (library_id, rel_path) index; the root reads the whole library
    let range = if prefix.is_empty() { "" } else { "AND a.rel_path >= ?3 AND a.rel_path < ?4" };
    let sql = format!(
        "SELECT a.id, a.rel_path, COALESCE(a.taken_at_utc + COALESCE(a.taken_tz, 0) * 60, a.mtime), {SHAPE},
                CASE WHEN a.motion_length > 0 THEN 'live' ELSE a.kind END, a.stack_kind, a.duration_ms, a.thumbhash, a.thumb_rev, a.hash_b3, a.stack_id, COALESCE(k.favorite, 0), a.turn
         FROM asset a
         LEFT JOIN mark k ON k.user = ?2 AND k.asset_id = COALESCE(a.stack_id, a.id)
         WHERE a.library_id = ?1 {range}"
    );
    let mut st = c.prepare_cached(&sql).map_err(|e| e.to_string())?;
    let mut rows = if prefix.is_empty() { st.query(params![lib as i64, user]) } else { st.query(params![lib as i64, user, lo, hi]) }.map_err(|e| e.to_string())?;
    struct Row {
        id: i64,
        t: i64,
        r: u32,
        f: u8,
        dur: u32,
        th: String,
        tv: String,
    }
    // sub-folder name → (items, newest (t, id, version))
    type Sub = (u32, Option<(i64, i64, String)>);
    let mut subs: BTreeMap<String, Sub> = BTreeMap::new();
    let mut own: Vec<Row> = Vec::new();
    let mut stacks: HashMap<i64, u32> = HashMap::new();
    let b64 = base64::engine::general_purpose::STANDARD;
    while let Some(r) = rows.next().map_err(|e| e.to_string())? {
        let id: i64 = r.get(0).map_err(|e| e.to_string())?;
        let rel: String = r.get(1).map_err(|e| e.to_string())?;
        let t: i64 = r.get::<_, Option<i64>>(2).ok().flatten().unwrap_or(0);
        let stack: Option<i64> = r.get(12).ok().flatten();
        if let Some(s) = stack {
            *stacks.entry(s).or_default() += 1;
        }
        if stack.is_some_and(|s| s != id) {
            continue;
        }
        let hash: Option<Vec<u8>> = r.get(11).ok().flatten();
        let turn: i64 = r.get(14).unwrap_or(0);
        let tv = version(hash.as_deref(), r.get(10).ok().flatten(), turn);
        let rest = &rel[prefix.len().min(rel.len())..];
        if let Some((sub, _)) = rest.split_once('/') {
            let e = subs.entry(sub.to_string()).or_default();
            e.0 += 1;
            // the newest with a thumbnail, else the newest
            let better = match &e.1 {
                None => true,
                Some((bt, bid, bv)) => (!tv.is_empty(), t, id) > (!bv.is_empty(), *bt, *bid),
            };
            if better {
                e.1 = Some((t, id, tv));
            }
            continue;
        }
        let kind: String = r.get(6).unwrap_or_default();
        let sk: Option<String> = r.get(7).ok().flatten();
        let th: Option<Vec<u8>> = r.get(9).ok().flatten();
        let th = if turn != 0 { th.map(|b| crate::thumb::turn_thumbhash(&b, turn).unwrap_or(b)) } else { th };
        own.push(Row {
            id,
            t,
            r: ratio(r.get(3).ok().flatten(), r.get(4).ok().flatten(), r.get(5).ok().flatten()),
            f: flags(&kind, sk.as_deref()) | if r.get::<_, i64>(13).unwrap_or(0) != 0 { flag::FAVORITE } else { 0 },
            dur: r.get::<_, Option<i64>>(8).ok().flatten().unwrap_or(0).clamp(0, i64::from(u32::MAX)) as u32,
            th: th.map(|b| b64.encode(b)).unwrap_or_default(),
            tv,
        });
    }
    own.sort_by(|a, b| b.t.cmp(&a.t).then(b.id.cmp(&a.id)));
    let mut assets = Month::default();
    for row in own {
        assets.sk.push(stacks.get(&row.id).copied().unwrap_or(1).max(1));
        assets.id.push(row.id);
        assets.t.push(row.t);
        assets.r.push(row.r);
        assets.f.push(row.f);
        assets.dur.push(row.dur);
        assets.th.push(row.th);
        assets.tv.push(row.tv);
    }
    let folders = subs
        .into_iter()
        .map(|(name, (items, cover))| FolderEntry { name, library: None, kind: None, items, cover: cover.as_ref().map(|c| c.1), cover_v: cover.map(|c| c.2).unwrap_or_default() })
        .collect();
    Ok(Some(FolderList { library: Some(lib), kind: Some(kind_of(&kind)), name, path, folders, assets }))
}

/// The libraries the user reads, each with its items and its newest one.
fn top(c: &Connection, user: &str) -> Result<FolderList, String> {
    let libs: Vec<(i64, String, String)> = c
        .prepare_cached("SELECT l.id, l.kind, l.name FROM library l JOIN library_reader r ON r.library_id = l.id AND r.user = ?1 ORDER BY l.kind, l.name")
        .and_then(|mut st| st.query_map(params![user], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).and_then(|it| it.collect::<Result<Vec<_>, _>>()))
        .map_err(|e| e.to_string())?;
    let mut count = c
        .prepare_cached("SELECT COUNT(*) FROM asset WHERE library_id = ?1 AND (stack_id IS NULL OR stack_id = id)")
        .map_err(|e| e.to_string())?;
    let mut newest = c
        .prepare_cached(
            "SELECT id, hash_b3, thumb_rev, turn FROM asset WHERE library_id = ?1 AND (stack_id IS NULL OR stack_id = id) AND thumb_rev = ?2
             ORDER BY COALESCE(taken_at_utc, mtime) DESC, id DESC LIMIT 1",
        )
        .map_err(|e| e.to_string())?;
    let mut folders = Vec::new();
    for (id, kind, name) in libs {
        let items: i64 = count.query_row(params![id], |r| r.get(0)).map_err(|e| e.to_string())?;
        // id, hash, recipe, turn
        type Cover = (i64, Option<Vec<u8>>, Option<i64>, i64);
        let cover: Option<Cover> =
            newest.query_row(params![id, crate::thumb::RECIPE], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))).optional().map_err(|e| e.to_string())?;
        folders.push(FolderEntry {
            name,
            library: Some(id as u64),
            kind: Some(kind_of(&kind)),
            items: items.clamp(0, i64::from(u32::MAX)) as u32,
            cover: cover.as_ref().map(|c| c.0),
            cover_v: cover.map(|c| version(c.1.as_deref(), c.2, c.3)).unwrap_or_default(),
        });
    }
    Ok(FolderList { folders, ..Default::default() })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn db() -> Connection {
        let c = crate::db::open(std::path::Path::new(":memory:")).unwrap();
        c.execute_batch(
            "INSERT INTO library (id, key, kind, name, root) VALUES (1, 'personal:ann', 'personal', 'ann', '/r/ann'), (2, 'shared:Fam', 'shared', 'Fam', '/srv/Fam');
             INSERT INTO library_reader (library_id, user, write) VALUES (1, 'ann', 1), (2, 'ann', 0), (2, 'bob', 1);
             INSERT INTO asset (id, library_id, rel_path, dev, ino, size, mtime, kind, taken_at_utc, hash_b3, thumb_rev) VALUES
                (1, 1, 'top.jpg', 1, 1, 1, 50, 'photo', 100, x'01', 1),
                (2, 1, '2024/a.jpg', 1, 2, 1, 50, 'photo', 300, x'02', 1),
                (3, 1, '2024/b.dng', 1, 3, 1, 50, 'photo', 300, x'03', 1),
                (4, 1, '2024/July/c.jpg', 1, 4, 1, 50, 'photo', 500, x'04', NULL),
                (5, 1, '2024/July/d.mp4', 1, 5, 1, 70, 'video', NULL, NULL, NULL),
                (6, 1, '2024x/e.jpg', 1, 6, 1, 50, 'photo', 200, x'06', 1),
                (7, 2, 'x/f.jpg', 1, 7, 1, 50, 'photo', 200, x'07', 1);
             UPDATE asset SET stack_id = 2 WHERE id IN (2, 3);",
        )
        .unwrap();
        // thumbnails made with this build's recipe (a version needs a long enough hash)
        c.execute("UPDATE asset SET hash_b3 = randomblob(8), thumb_rev = ?1 WHERE thumb_rev IS NOT NULL", [crate::thumb::RECIPE]).unwrap();
        c
    }

    #[test]
    fn a_library_root_and_a_folder() {
        let c = db();
        let root = folder(&c, "ann", Some(1), "").unwrap().unwrap();
        assert_eq!((root.name.as_str(), root.kind, root.path.as_str()), ("ann", Some(LibraryKind::Personal), ""));
        let names: Vec<(&str, u32, Option<i64>)> = root.folders.iter().map(|f| (f.name.as_str(), f.items, f.cover)).collect();
        // 2024 holds the stack (once) and July's two; its cover has a thumbnail (a, not the newer c)
        assert_eq!(names, vec![("2024", 3, Some(2)), ("2024x", 1, Some(6))]);
        assert_eq!(root.assets.id, vec![1]);

        let y = folder(&c, "ann", Some(1), "/2024/").unwrap().unwrap();
        assert_eq!(y.path, "2024");
        assert_eq!(y.folders.iter().map(|f| (f.name.as_str(), f.items)).collect::<Vec<_>>(), vec![("July", 2)]);
        assert_eq!((y.assets.id.clone(), y.assets.sk.clone()), (vec![2], vec![2]), "the stack's top, with its size; 2024x is another folder");

        let july = folder(&c, "ann", Some(1), "2024/July").unwrap().unwrap();
        // the video not read yet takes its file time (70) and sorts after the photo taken at 500
        assert_eq!((july.assets.id.clone(), july.assets.t.clone()), (vec![4, 5], vec![500, 70]));
        assert_ne!(july.assets.f[1] & flag::VIDEO, 0);
    }

    #[test]
    fn only_what_the_user_reads() {
        let c = db();
        assert!(folder(&c, "bob", Some(1), "").unwrap().is_none());
        assert!(folder(&c, "ann", Some(9), "").unwrap().is_none());
        assert!(folder(&c, "ann", Some(1), "2024/../..").unwrap().is_none());
        let top = folder(&c, "ann", None, "").unwrap().unwrap();
        let libs: Vec<(&str, Option<u64>, u32, Option<i64>)> = top.folders.iter().map(|f| (f.name.as_str(), f.library, f.items, f.cover)).collect();
        // personal first; the cover is the newest with a thumbnail
        assert_eq!(libs, vec![("ann", Some(1), 5, Some(2)), ("Fam", Some(2), 1, Some(7))]);
        assert!(top.library.is_none() && top.assets.id.is_empty());
        assert_eq!(folder(&c, "bob", None, "").unwrap().unwrap().folders.len(), 1);
    }

    #[test]
    fn favorites_show_in_folders() {
        let c = db();
        crate::marks::mark(&c, "ann", &rynas_api_types::photos::MarkRequest { ids: vec![1], favorite: Some(true), archived: Some(true) }).unwrap();
        let root = folder(&c, "ann", Some(1), "").unwrap().unwrap();
        assert_eq!(root.assets.id, vec![1], "archived photos stay in their folder");
        assert_ne!(root.assets.f[0] & flag::FAVORITE, 0);
    }

    #[test]
    fn clean_paths() {
        assert_eq!(clean("/a//b/").as_deref(), Some("a/b"));
        assert_eq!(clean("").as_deref(), Some(""));
        assert!(clean("a/../b").is_none());
        assert_eq!(bounds("a/b/"), ("a/b/".to_string(), "a/b0".to_string()));
    }
}
