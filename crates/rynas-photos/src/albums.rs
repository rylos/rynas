//! Albums (M3, D-PH-ALBUM): each user's own (sharing comes with M4). A manual album lists stack
//! tops; a smart one is a saved search ([`crate::search`]); a folder album is a folder of a
//! library with everything below it. All three show as a timeline through [`cond`], and only
//! what the user reads now: an album never hands out a photo its owner lost access to, and is
//! never deleted when rights change.

use rusqlite::{Connection, OptionalExtension, params};
use rynas_api_types::photos::{ALBUM_NAME_MAX, Album, AlbumChange, AlbumCreate, AlbumKind, AlbumList, AlbumPatch, MAX_ALBUMS};

use crate::search::{like_escape, sql_str};

/// Why an album request is refused.
#[derive(Debug, PartialEq, Eq)]
pub enum Refused {
    /// No such album of this user (404).
    Missing,
    /// A value that cannot be taken (400), with the field.
    Bad(&'static str, String),
    Db(String),
}

impl From<rusqlite::Error> for Refused {
    fn from(e: rusqlite::Error) -> Self {
        Refused::Db(e.to_string())
    }
}

fn now() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)
}

fn kind_str(k: AlbumKind) -> &'static str {
    match k {
        AlbumKind::Manual => "manual",
        AlbumKind::Smart => "smart",
        AlbumKind::Folder => "folder",
    }
}

fn kind_of(s: &str) -> AlbumKind {
    match s {
        "smart" => AlbumKind::Smart,
        "folder" => AlbumKind::Folder,
        _ => AlbumKind::Manual,
    }
}

fn clean_name(name: &str) -> Result<String, Refused> {
    let n = name.trim();
    if n.is_empty() || n.chars().count() > ALBUM_NAME_MAX || n.chars().any(char::is_control) {
        return Err(Refused::Bad("name", format!("1 to {ALBUM_NAME_MAX} characters, no control characters")));
    }
    Ok(n.to_string())
}

/// A folder path inside a library: `/`-separated, no `.` or `..`, no empty parts.
fn clean_path(p: &str) -> Result<String, Refused> {
    let p = p.trim_matches('/');
    if p.split('/').any(|s| s == "." || s == ".." || (s.is_empty() && !p.is_empty())) || p.chars().any(char::is_control) || p.len() > 1024 {
        return Err(Refused::Bad("path", "not a folder of the library".into()));
    }
    Ok(p.to_string())
}

/// The condition of an album's rows: what [`crate::timeline::Scope::Rows`] takes.
fn album_cond(id: i64, kind: &str, query: Option<&str>, library: Option<i64>, path: Option<&str>) -> String {
    match kind {
        "smart" => crate::search::parse(query.unwrap_or("")).map(|c| c.0).unwrap_or_else(|_| "0".into()),
        "folder" => {
            let p = path.unwrap_or("");
            let lib = library.unwrap_or(-1);
            if p.is_empty() {
                format!("a.library_id = {lib}")
            } else {
                format!("a.library_id = {lib} AND a.rel_path LIKE {} ESCAPE '\\'", sql_str(&format!("{}/%", like_escape(p))))
            }
        }
        _ => format!("COALESCE(a.stack_id, a.id) IN (SELECT asset_id FROM album_asset WHERE album_id = {id})"),
    }
}

/// The condition of the user's album `id`, `None` when they have no such album.
pub fn cond(c: &Connection, user: &str, id: i64) -> Result<Option<String>, String> {
    c.query_row("SELECT kind, query, library_id, path FROM album WHERE id = ?1 AND owner = ?2", params![id, user], |r| {
        Ok(album_cond(id, &r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?.as_deref(), r.get(2)?, r.get::<_, Option<String>>(3)?.as_deref()))
    })
    .optional()
    .map_err(|e| e.to_string())
}

/// What [`summary`] finds of an album.
struct Summary {
    items: u32,
    first: Option<i64>,
    last: Option<i64>,
    cover: Option<i64>,
    cover_v: String,
}

/// An item's id, hash and rendition recipe.
type Pick = Option<(i64, Option<Vec<u8>>, Option<i64>)>;

/// Counts, dates and cover of the rows of `cond` the user reads.
fn summary(c: &Connection, user: &str, cond: &str, cover: Option<i64>) -> Result<Summary, String> {
    let rows = "FROM asset a
         JOIN library_reader r ON r.library_id = a.library_id AND r.user = ?1
         LEFT JOIN mark k ON k.user = ?1 AND k.asset_id = COALESCE(a.stack_id, a.id)";
    let lt = "a.taken_at_utc + COALESCE(a.taken_tz, 0) * 60";
    let (n, first, last): (i64, Option<i64>, Option<i64>) = c
        .query_row(
            &format!("SELECT COUNT(CASE WHEN a.stack_id IS NULL OR a.stack_id = a.id THEN 1 END), MIN({lt}), MAX({lt}) {rows} WHERE a.taken_at_utc IS NOT NULL AND ({cond})"),
            params![user],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .map_err(|e| e.to_string())?;
    // the chosen cover while the user still reads it, else the newest top
    let pick = |extra: &str, order: &str| -> Result<Pick, String> {
        c.query_row(
            &format!("SELECT a.id, a.hash_b3, a.thumb_rev {rows} WHERE (a.stack_id IS NULL OR a.stack_id = a.id) AND {extra} {order} LIMIT 1"),
            params![user],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()
        .map_err(|e| e.to_string())
    };
    let mut found = match cover {
        Some(id) => pick(&format!("a.id = {id}"), "")?,
        None => None,
    };
    if found.is_none() && n > 0 {
        found = pick(&format!("a.taken_at_utc IS NOT NULL AND ({cond})"), &format!("ORDER BY {lt} DESC, a.id DESC"))?;
    }
    let (cover, v) = match found {
        Some((id, hash, rev)) => (Some(id), crate::timeline::version(hash.as_deref(), rev)),
        None => (None, String::new()),
    };
    Ok(Summary { items: n.clamp(0, i64::from(u32::MAX)) as u32, first, last, cover, cover_v: v })
}

/// `GET albums`.
pub fn list(c: &Connection, user: &str) -> Result<AlbumList, String> {
    let mut st = c
        .prepare_cached("SELECT id, name, kind, query, library_id, path, cover FROM album WHERE owner = ?1 ORDER BY updated DESC, id DESC")
        .map_err(|e| e.to_string())?;
    #[allow(clippy::type_complexity, reason = "one row of the query above")]
    let rows: Vec<(i64, String, String, Option<String>, Option<i64>, Option<String>, Option<i64>)> = st
        .query_map(params![user], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?)))
        .and_then(|it| it.collect())
        .map_err(|e| e.to_string())?;
    let mut albums = Vec::with_capacity(rows.len());
    for (id, name, kind, query, library, path, cover) in rows {
        let cond = album_cond(id, &kind, query.as_deref(), library, path.as_deref());
        let s = summary(c, user, &cond, cover)?;
        albums.push(Album {
            id,
            name,
            kind: kind_of(&kind),
            query,
            library: library.map(|l| l.max(0) as u64),
            path,
            items: s.items,
            cover: s.cover,
            cover_v: s.cover_v,
            first: s.first,
            last: s.last,
        });
    }
    Ok(AlbumList { albums })
}

/// One album of the user, as [`list`] gives it.
pub fn get(c: &Connection, user: &str, id: i64) -> Result<Option<Album>, String> {
    Ok(list(c, user)?.albums.into_iter().find(|a| a.id == id))
}

/// Adds the stack tops of `ids` the user reads to the album; how many were new.
fn put_in(c: &Connection, user: &str, album: i64, ids: &[i64]) -> Result<u32, String> {
    let tops = crate::marks::tops(c, user, ids)?;
    let mut st = c.prepare_cached("INSERT OR IGNORE INTO album_asset (album_id, asset_id, added) VALUES (?1, ?2, ?3)").map_err(|e| e.to_string())?;
    let at = now();
    let mut n = 0;
    for t in tops {
        n += st.execute(params![album, t, at]).map_err(|e| e.to_string())? as u32;
    }
    Ok(n)
}

/// `POST albums`.
pub fn create(c: &Connection, user: &str, req: &AlbumCreate) -> Result<Album, Refused> {
    let name = clean_name(&req.name)?;
    let count: i64 = c.query_row("SELECT COUNT(*) FROM album WHERE owner = ?1", params![user], |r| r.get(0))?;
    if count as usize >= MAX_ALBUMS {
        return Err(Refused::Bad("name", format!("at most {MAX_ALBUMS} albums")));
    }
    let (mut query, mut library, mut path) = (None, None, None);
    match req.kind {
        AlbumKind::Manual => {}
        AlbumKind::Smart => {
            let q = req.query.as_deref().unwrap_or("").trim().to_string();
            crate::search::parse(&q).map_err(|b| Refused::Bad("query", b.0))?;
            if q.is_empty() {
                return Err(Refused::Bad("query", "a smart album needs a search".into()));
            }
            query = Some(q);
        }
        AlbumKind::Folder => {
            let lib = req.library.ok_or_else(|| Refused::Bad("library", "a folder album needs a library".into()))? as i64;
            let reads: bool = c.query_row("SELECT EXISTS (SELECT 1 FROM library_reader WHERE library_id = ?1 AND user = ?2)", params![lib, user], |r| r.get(0))?;
            if !reads {
                return Err(Refused::Bad("library", "not a library you read".into()));
            }
            library = Some(lib);
            path = Some(clean_path(req.path.as_deref().unwrap_or(""))?);
        }
    }
    let tx = c.unchecked_transaction()?;
    let at = now();
    tx.execute(
        "INSERT INTO album (owner, name, kind, query, library_id, path, created, updated) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7)",
        params![user, name, kind_str(req.kind), query, library, path, at],
    )?;
    let id = tx.last_insert_rowid();
    if req.kind == AlbumKind::Manual && !req.ids.is_empty() {
        put_in(&tx, user, id, &req.ids).map_err(Refused::Db)?;
    }
    tx.commit()?;
    get(c, user, id).map_err(Refused::Db)?.ok_or(Refused::Missing)
}

fn owned_kind(c: &Connection, user: &str, id: i64) -> Result<String, Refused> {
    c.query_row("SELECT kind FROM album WHERE id = ?1 AND owner = ?2", params![id, user], |r| r.get(0)).optional()?.ok_or(Refused::Missing)
}

fn touch(c: &Connection, id: i64) -> Result<(), Refused> {
    c.execute("UPDATE album SET updated = ?2 WHERE id = ?1", params![id, now()])?;
    Ok(())
}

/// `PATCH albums/{id}`.
pub fn update(c: &Connection, user: &str, id: i64, p: &AlbumPatch) -> Result<Album, Refused> {
    let kind = owned_kind(c, user, id)?;
    if let Some(n) = &p.name {
        c.execute("UPDATE album SET name = ?2 WHERE id = ?1", params![id, clean_name(n)?])?;
    }
    if let Some(cover) = p.cover {
        let cover = if cover == 0 {
            None
        } else {
            let top = crate::marks::tops(c, user, &[cover]).map_err(Refused::Db)?;
            Some(*top.first().ok_or_else(|| Refused::Bad("cover", "not an item you read".into()))?)
        };
        c.execute("UPDATE album SET cover = ?2 WHERE id = ?1", params![id, cover])?;
    }
    if let Some(q) = &p.query {
        if kind != "smart" {
            return Err(Refused::Bad("query", "only a smart album has a search".into()));
        }
        let q = q.trim();
        crate::search::parse(q).map_err(|b| Refused::Bad("query", b.0))?;
        if q.is_empty() {
            return Err(Refused::Bad("query", "a smart album needs a search".into()));
        }
        c.execute("UPDATE album SET query = ?2 WHERE id = ?1", params![id, q])?;
    }
    touch(c, id)?;
    get(c, user, id).map_err(Refused::Db)?.ok_or(Refused::Missing)
}

/// `DELETE albums/{id}`: the album only, never a photo.
pub fn delete(c: &Connection, user: &str, id: i64) -> Result<(), Refused> {
    if c.execute("DELETE FROM album WHERE id = ?1 AND owner = ?2", params![id, user])? == 0 {
        return Err(Refused::Missing);
    }
    Ok(())
}

fn items(c: &Connection, user: &str, id: i64) -> Result<u32, Refused> {
    let cond = cond(c, user, id).map_err(Refused::Db)?.ok_or(Refused::Missing)?;
    Ok(summary(c, user, &cond, None).map_err(Refused::Db)?.items)
}

/// `POST albums/{id}/add`: manual albums only.
pub fn add(c: &Connection, user: &str, id: i64, ids: &[i64]) -> Result<AlbumChange, Refused> {
    if owned_kind(c, user, id)? != "manual" {
        return Err(Refused::Bad("ids", "photos go only into a manual album".into()));
    }
    let changed = put_in(c, user, id, ids).map_err(|e| Refused::Bad("ids", e))?;
    touch(c, id)?;
    Ok(AlbumChange { changed, items: items(c, user, id)? })
}

/// `POST albums/{id}/remove`: out of a manual album (the photos stay where they are).
pub fn remove(c: &Connection, user: &str, id: i64, ids: &[i64]) -> Result<AlbumChange, Refused> {
    if owned_kind(c, user, id)? != "manual" {
        return Err(Refused::Bad("ids", "only a manual album has photos to take out".into()));
    }
    let tops = crate::marks::tops(c, user, ids).map_err(|e| Refused::Bad("ids", e))?;
    let mut st = c.prepare_cached("DELETE FROM album_asset WHERE album_id = ?1 AND asset_id = ?2")?;
    let mut changed = 0;
    for t in tops {
        changed += st.execute(params![id, t])? as u32;
    }
    touch(c, id)?;
    Ok(AlbumChange { changed, items: items(c, user, id)? })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An index with one shared library read by ann and bob (bob may write), a personal one
    /// of ann, a stack (11 top, 12 member) and photos in folders.
    fn index() -> Connection {
        let dir = tempfile::tempdir().unwrap();
        let c = crate::db::open(&dir.path().join("i.db")).unwrap();
        std::mem::forget(dir);
        c.execute_batch(
            "INSERT INTO library (id, key, kind, name, root) VALUES (1, 'shared:Foto', 'shared', 'Foto', '/x'), (2, 'personal:ann', 'personal', 'ann', '/y');
             INSERT INTO library_reader (library_id, user, write) VALUES (1, 'ann', 0), (1, 'bob', 1), (2, 'ann', 1);
             INSERT INTO asset (id, library_id, rel_path, dev, ino, size, mtime, kind, taken_at_utc, camera_make, camera_model) VALUES
               (10, 1, '2024/Mare/IMG_1.jpg', 1, 10, 1, 1, 'photo', 1717200000, 'Canon', 'EOS R6'),
               (11, 1, '2024/Mare/IMG_2.jpg', 1, 11, 1, 1, 'photo', 1717300000, 'Apple', 'iPhone 15'),
               (12, 1, '2024/Mare/IMG_2.dng', 1, 12, 1, 1, 'photo', 1717300000, 'Apple', 'iPhone 15'),
               (13, 1, '2023/Neve/VID_1.mp4', 1, 13, 1, 1, 'video', 1680000000, NULL, NULL),
               (20, 2, 'Phone/IMG_9.jpg', 1, 20, 1, 1, 'photo', 1700000000, 'Google', 'Pixel 8');
             UPDATE asset SET stack_id = 11, stack_kind = 'raw' WHERE id IN (11, 12);",
        )
        .unwrap();
        c
    }

    fn count(c: &Connection, user: &str, cond: String) -> u32 {
        crate::timeline::timeline(c, user, rynas_api_types::photos::Space::All, crate::timeline::Scope::Rows(cond)).unwrap().buckets.iter().map(|b| b.n).sum()
    }

    #[test]
    fn manual_album() {
        let c = index();
        let a = create(&c, "ann", &AlbumCreate { name: " Estate ".into(), ids: vec![10, 12, 12, 20, 999], ..Default::default() }).unwrap();
        // the member 12 goes in as its top 11; 999 does not exist
        assert_eq!((a.name.as_str(), a.items, a.kind), ("Estate", 3, AlbumKind::Manual));
        assert_eq!(a.cover, Some(11), "the newest");
        let cnd = cond(&c, "ann", a.id).unwrap().unwrap();
        assert_eq!(count(&c, "ann", cnd.clone()), 3);
        // bob cannot see ann's album, and reads only the shared photos of it anyway
        assert_eq!(cond(&c, "bob", a.id).unwrap(), None);
        assert_eq!(count(&c, "bob", cnd), 2);
        assert_eq!(add(&c, "ann", a.id, &[13]).unwrap(), AlbumChange { changed: 1, items: 4 });
        assert_eq!(add(&c, "ann", a.id, &[13]).unwrap().changed, 0);
        assert_eq!(remove(&c, "ann", a.id, &[12, 20]).unwrap(), AlbumChange { changed: 2, items: 2 });
        assert_eq!(add(&c, "bob", a.id, &[13]), Err(Refused::Missing));
        let a = update(&c, "ann", a.id, &AlbumPatch { name: Some("Mare".into()), cover: Some(10), ..Default::default() }).unwrap();
        assert_eq!((a.name.as_str(), a.cover), ("Mare", Some(10)));
        assert!(matches!(update(&c, "ann", a.id, &AlbumPatch { name: Some("  ".into()), ..Default::default() }), Err(Refused::Bad("name", _))));
        assert!(matches!(update(&c, "ann", a.id, &AlbumPatch { query: Some("x".into()), ..Default::default() }), Err(Refused::Bad("query", _))));
        // search by album name
        assert_eq!(count(&c, "ann", crate::search::parse("album:ma").unwrap().0), 2);
        assert_eq!(count(&c, "bob", crate::search::parse("album:ma").unwrap().0), 0);
        delete(&c, "ann", a.id).unwrap();
        assert_eq!(delete(&c, "ann", a.id), Err(Refused::Missing));
        assert!(list(&c, "ann").unwrap().albums.is_empty());
    }

    #[test]
    fn smart_and_folder_albums() {
        let c = index();
        let s = create(&c, "ann", &AlbumCreate { name: "iPhone".into(), kind: AlbumKind::Smart, query: Some("camera:iphone".into()), ..Default::default() }).unwrap();
        assert_eq!(s.items, 1, "the stack counts once");
        assert!(matches!(create(&c, "ann", &AlbumCreate { name: "x".into(), kind: AlbumKind::Smart, query: Some("date:nope".into()), ..Default::default() }), Err(Refused::Bad("query", _))));
        let s = update(&c, "ann", s.id, &AlbumPatch { query: Some("type:video".into()), ..Default::default() }).unwrap();
        assert_eq!((s.items, s.query.as_deref()), (1, Some("type:video")));
        let f = create(&c, "ann", &AlbumCreate { name: "Mare".into(), kind: AlbumKind::Folder, library: Some(1), path: Some("/2024/Mare/".into()), ..Default::default() }).unwrap();
        assert_eq!((f.items, f.path.as_deref()), (2, Some("2024/Mare")));
        let whole = create(&c, "bob", &AlbumCreate { name: "Tutto".into(), kind: AlbumKind::Folder, library: Some(1), ..Default::default() }).unwrap();
        assert_eq!(whole.items, 3);
        // a library bob does not read, a path that climbs out
        assert!(matches!(create(&c, "bob", &AlbumCreate { name: "x".into(), kind: AlbumKind::Folder, library: Some(2), ..Default::default() }), Err(Refused::Bad("library", _))));
        assert!(matches!(create(&c, "ann", &AlbumCreate { name: "x".into(), kind: AlbumKind::Folder, library: Some(1), path: Some("../etc".into()), ..Default::default() }), Err(Refused::Bad("path", _))));
        // a folder whose name has LIKE characters matches only itself
        assert_eq!(album_cond(1, "folder", None, Some(1), Some("50%_x")), "a.library_id = 1 AND a.rel_path LIKE '50\\%\\_x/%' ESCAPE '\\'");
        assert!(matches!(add(&c, "ann", f.id, &[10]), Err(Refused::Bad("ids", _))));
        assert_eq!(list(&c, "ann").unwrap().albums.len(), 2);
    }

    #[test]
    fn search_conditions_run() {
        let c = index();
        let n = |q: &str| count(&c, "ann", crate::search::parse(q).unwrap().0);
        assert_eq!(n("mare"), 2);
        assert_eq!(n("MARE img"), 2);
        assert_eq!(n("camera:canon"), 1);
        assert_eq!(n("canon eos"), 1);
        assert_eq!(n("type:video"), 1);
        assert_eq!(n("type:raw"), 1);
        assert_eq!(n("date:2023"), 2);
        assert_eq!(n("date:2023-03"), 1);
        assert_eq!(n("date:2023..2024"), 5 - 1, "the stack counts once");
        assert_eq!(n("folder:neve type:video"), 1);
        assert_eq!(n("pixel"), 1);
        assert_eq!(count(&c, "bob", crate::search::parse("pixel").unwrap().0), 0, "not a library bob reads");
        assert_eq!(n(r#"x" OR "y"#), 0);
    }
}
