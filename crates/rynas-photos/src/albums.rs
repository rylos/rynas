//! Albums (M3, D-PH-ALBUM; sharing M4, D-PH-ROLES). A manual album lists stack tops; a smart
//! one is a saved search ([`crate::search`]); a folder album is a folder of a library with
//! everything below it. All three show as a timeline through [`cond`]. Smart and folder albums
//! are their owner's and show what the reading user reads; a manual album can be shared with
//! other users of the NAS (viewer, contributor, editor), and each of its items shows to everyone
//! who sees the album while the user who put it in still reads it ([`reader_for`]): an album
//! never hands out a photo its adder lost access to, and is never deleted when rights change.

use rusqlite::{Connection, OptionalExtension, params};
use rynas_api_types::photos::{
    ALBUM_NAME_MAX, Album, AlbumChange, AlbumCreate, AlbumKind, AlbumList, AlbumMember, AlbumMembers, AlbumPatch, AlbumRole, MAX_ALBUMS, MAX_MEMBERS, UserList,
};

use crate::search::{like_escape, sql_str};

/// Why an album request is refused.
#[derive(Debug, PartialEq, Eq)]
pub enum Refused {
    /// No such album of this user, nor shared with them (404).
    Missing,
    /// Their role does not allow it (403).
    Forbidden,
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

/// The condition of an album's rows. A manual album's items show while the user who put each
/// in still reads it (for everyone who sees the album: its owner and its members); smart and
/// folder albums are their owner's and need the reading user's own rights on top.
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
        _ => format!(
            "COALESCE(a.stack_id, a.id) IN (SELECT x.asset_id FROM album_asset x WHERE x.album_id = {id}
              AND EXISTS (SELECT 1 FROM library_reader r2 WHERE r2.library_id = a.library_id AND r2.user = x.added_by))"
        ),
    }
}

/// The asking user's way to album `id`: its kind and owner and their role; `None` when they
/// have none (a smart or folder album is never shared).
fn access(c: &Connection, user: &str, id: i64) -> Result<Option<(String, String, AlbumRole)>, String> {
    c.query_row(
        "SELECT b.kind, b.owner, CASE WHEN b.owner = ?2 THEN 'owner' ELSE m.role END
         FROM album b LEFT JOIN album_member m ON m.album_id = b.id AND m.user = ?2
         WHERE b.id = ?1 AND (b.owner = ?2 OR (m.user IS NOT NULL AND b.kind = 'manual'))",
        params![id, user],
        |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, role_of(&r.get::<_, String>(2)?))),
    )
    .optional()
    .map_err(|e| e.to_string())
}

fn role_of(s: &str) -> AlbumRole {
    match s {
        "owner" => AlbumRole::Owner,
        "editor" => AlbumRole::Editor,
        "contributor" => AlbumRole::Contributor,
        _ => AlbumRole::Viewer,
    }
}

fn role_str(r: AlbumRole) -> &'static str {
    match r {
        AlbumRole::Owner => "owner",
        AlbumRole::Editor => "editor",
        AlbumRole::Contributor => "contributor",
        AlbumRole::Viewer => "viewer",
    }
}

/// The scope of an album row for the timeline: manual albums decide alone, the others add the
/// reading user's rights.
fn scope_of(id: i64, kind: &str, query: Option<&str>, library: Option<i64>, path: Option<&str>) -> crate::timeline::Scope {
    let c = album_cond(id, kind, query, library, path);
    if kind == "manual" { crate::timeline::Scope::Album(c) } else { crate::timeline::Scope::Rows(c) }
}

/// A scope as one SQL condition on the timeline's rows (`r` the asking user's reader row).
fn scope_sql(s: &crate::timeline::Scope) -> String {
    match s {
        crate::timeline::Scope::Album(c) => c.clone(),
        crate::timeline::Scope::Rows(c) => format!("r.user IS NOT NULL AND ({c})"),
        crate::timeline::Scope::View(_) => "0".into(),
    }
}

/// The timeline scope of album `id` for the user, `None` when it is neither theirs nor shared
/// with them.
pub fn cond(c: &Connection, user: &str, id: i64) -> Result<Option<crate::timeline::Scope>, String> {
    if access(c, user, id)?.is_none() {
        return Ok(None);
    }
    c.query_row("SELECT kind, query, library_id, path FROM album WHERE id = ?1", params![id], |r| {
        Ok(scope_of(id, &r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?.as_deref(), r.get(2)?, r.get::<_, Option<String>>(3)?.as_deref()))
    })
    .optional()
    .map_err(|e| e.to_string())
}

/// Who may read asset `id` for the user: themselves, or the user who put it in an album shared
/// with them (whose rights then count); `None` when no one.
pub fn reader_for(c: &Connection, user: &str, id: i64) -> Result<Option<String>, String> {
    let own: bool = c
        .query_row(
            "SELECT EXISTS (SELECT 1 FROM asset a JOIN library_reader r ON r.library_id = a.library_id AND r.user = ?2 WHERE a.id = ?1)",
            params![id, user],
            |r| r.get(0),
        )
        .map_err(|e| e.to_string())?;
    if own {
        return Ok(Some(user.to_string()));
    }
    c.query_row(
        "SELECT x.added_by FROM asset a
         JOIN album_asset x ON x.asset_id = COALESCE(a.stack_id, a.id)
         JOIN album b ON b.id = x.album_id AND b.kind = 'manual'
         JOIN library_reader r ON r.library_id = a.library_id AND r.user = x.added_by
         WHERE a.id = ?1 AND (b.owner = ?2 OR EXISTS (SELECT 1 FROM album_member m WHERE m.album_id = b.id AND m.user = ?2))
         LIMIT 1",
        params![id, user],
        |r| r.get(0),
    )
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
type Pick = Option<(i64, Option<Vec<u8>>, Option<i64>, i64)>;

fn summary(c: &Connection, user: &str, cond: &str, cover: Option<i64>) -> Result<Summary, String> {
    let rows = "FROM asset a
         LEFT JOIN library_reader r ON r.library_id = a.library_id AND r.user = ?1
         LEFT JOIN mark k ON k.user = ?1 AND k.asset_id = COALESCE(a.stack_id, a.id)";
    let lt = "a.taken_at_utc + COALESCE(a.taken_tz, 0) * 60";
    let (n, first, last): (i64, Option<i64>, Option<i64>) = c
        .query_row(
            &format!("SELECT COUNT(CASE WHEN a.stack_id IS NULL OR a.stack_id = a.id THEN 1 END), MIN({lt}), MAX({lt}) {rows} WHERE a.taken_at_utc IS NOT NULL AND ({cond})"),
            params![user],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .map_err(|e| e.to_string())?;
    // the chosen cover while it still shows, else the newest top
    let pick = |extra: &str, order: &str| -> Result<Pick, String> {
        c.query_row(
            &format!("SELECT a.id, a.hash_b3, a.thumb_rev, a.turn {rows} WHERE (a.stack_id IS NULL OR a.stack_id = a.id) AND a.taken_at_utc IS NOT NULL AND ({cond}) AND {extra} {order} LIMIT 1"),
            params![user],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()
        .map_err(|e| e.to_string())
    };
    let mut found = match cover {
        Some(id) => pick(&format!("a.id = {id}"), "")?,
        None => None,
    };
    if found.is_none() && n > 0 {
        found = pick("1", &format!("ORDER BY {lt} DESC, a.id DESC"))?;
    }
    let (cover, v) = match found {
        Some((id, hash, rev, turn)) => (Some(id), crate::timeline::version(hash.as_deref(), rev, turn)),
        None => (None, String::new()),
    };
    Ok(Summary { items: n.clamp(0, i64::from(u32::MAX)) as u32, first, last, cover, cover_v: v })
}

pub fn list(c: &Connection, user: &str) -> Result<AlbumList, String> {
    list_of(c, user, None)
}

/// [`list`], or only album `only` of it: every album counted takes a while in a large library.
fn list_of(c: &Connection, user: &str, only: Option<i64>) -> Result<AlbumList, String> {
    let mut st = c
        .prepare_cached(
            "SELECT b.id, b.name, b.kind, b.query, b.library_id, b.path, b.cover, b.owner, CASE WHEN b.owner = ?1 THEN 'owner' ELSE m.role END
             FROM album b LEFT JOIN album_member m ON m.album_id = b.id AND m.user = ?1
             WHERE (b.owner = ?1 OR (m.user IS NOT NULL AND b.kind = 'manual')) AND (?2 IS NULL OR b.id = ?2)
             ORDER BY b.updated DESC, b.id DESC",
        )
        .map_err(|e| e.to_string())?;
    #[allow(clippy::type_complexity, reason = "one row of the query above")]
    let rows: Vec<(i64, String, String, Option<String>, Option<i64>, Option<String>, Option<i64>, String, String)> = st
        .query_map(params![user, only], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?, r.get(8)?)))
        .and_then(|it| it.collect())
        .map_err(|e| e.to_string())?;
    let mut members = c.prepare_cached("SELECT user, role FROM album_member WHERE album_id = ?1 ORDER BY user").map_err(|e| e.to_string())?;
    let mut albums = Vec::with_capacity(rows.len());
    for (id, name, kind, query, library, path, cover, owner, role) in rows {
        let scope = scope_of(id, &kind, query.as_deref(), library, path.as_deref());
        let s = summary(c, user, &scope_sql(&scope), cover)?;
        let role = role_of(&role);
        let members = if role == AlbumRole::Owner {
            members
                .query_map(params![id], |r| Ok(AlbumMember { user: r.get(0)?, role: role_of(&r.get::<_, String>(1)?) }))
                .and_then(|it| it.collect::<Result<Vec<_>, _>>())
                .map_err(|e| e.to_string())?
        } else {
            Vec::new()
        };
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
            owner: (role != AlbumRole::Owner).then_some(owner),
            role,
            members,
        });
    }
    Ok(AlbumList { albums })
}

/// One album of the user, as [`list`] gives it.
pub fn get(c: &Connection, user: &str, id: i64) -> Result<Option<Album>, String> {
    Ok(list_of(c, user, Some(id))?.albums.pop())
}

fn put_in(c: &Connection, user: &str, album: i64, ids: &[i64]) -> Result<u32, String> {
    let tops = crate::marks::tops(c, user, ids)?;
    let mut st = c
        .prepare_cached("INSERT OR IGNORE INTO album_asset (album_id, asset_id, added, added_by) VALUES (?1, ?2, ?3, ?4)")
        .map_err(|e| e.to_string())?;
    let at = now();
    let mut n = 0;
    for t in tops {
        n += st.execute(params![album, t, at, user]).map_err(|e| e.to_string())? as u32;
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

fn touch(c: &Connection, id: i64) -> Result<(), Refused> {
    c.execute("UPDATE album SET updated = ?2 WHERE id = ?1", params![id, now()])?;
    Ok(())
}

/// `PATCH albums/{id}`: name and cover by its owner and editors, the search by its owner.
pub fn update(c: &Connection, user: &str, id: i64, p: &AlbumPatch) -> Result<Album, Refused> {
    let (kind, role) = need(c, user, id, |r| matches!(r, AlbumRole::Owner | AlbumRole::Editor))?;
    // all of it or, when a value is refused, nothing
    let tx = c.unchecked_transaction()?;
    if let Some(n) = &p.name {
        tx.execute("UPDATE album SET name = ?2 WHERE id = ?1", params![id, clean_name(n)?])?;
    }
    if let Some(cover) = p.cover {
        let cover = if cover == 0 {
            None
        } else {
            if reader_for(&tx, user, cover).map_err(Refused::Db)?.is_none() {
                return Err(Refused::Bad("cover", "not an item you see".into()));
            }
            let top: i64 = tx.query_row("SELECT COALESCE(stack_id, id) FROM asset WHERE id = ?1", params![cover], |r| r.get(0))?;
            Some(top)
        };
        tx.execute("UPDATE album SET cover = ?2 WHERE id = ?1", params![id, cover])?;
    }
    if let Some(q) = &p.query {
        if kind != "smart" || role != AlbumRole::Owner {
            return Err(Refused::Bad("query", "only a smart album has a search".into()));
        }
        let q = q.trim();
        crate::search::parse(q).map_err(|b| Refused::Bad("query", b.0))?;
        if q.is_empty() {
            return Err(Refused::Bad("query", "a smart album needs a search".into()));
        }
        tx.execute("UPDATE album SET query = ?2 WHERE id = ?1", params![id, q])?;
    }
    touch(&tx, id)?;
    tx.commit()?;
    get(c, user, id).map_err(Refused::Db)?.ok_or(Refused::Missing)
}

/// The album's kind and the user's role when the role allows `ok`: Missing without access,
/// Forbidden with a role too small.
fn need(c: &Connection, user: &str, id: i64, ok: impl Fn(AlbumRole) -> bool) -> Result<(String, AlbumRole), Refused> {
    let (kind, _, role) = access(c, user, id).map_err(Refused::Db)?.ok_or(Refused::Missing)?;
    if !ok(role) {
        return Err(Refused::Forbidden);
    }
    Ok((kind, role))
}

/// `PUT albums/{id}/members`: a manual album's members, by its owner. Every member must read a
/// photo library on this NAS (a known user).
pub fn set_members(c: &Connection, user: &str, id: i64, req: &AlbumMembers) -> Result<Album, Refused> {
    let (kind, _) = need(c, user, id, |r| r == AlbumRole::Owner)?;
    if kind != "manual" {
        return Err(Refused::Bad("members", "only a manual album is shared".into()));
    }
    if req.members.len() > MAX_MEMBERS {
        return Err(Refused::Bad("members", format!("at most {MAX_MEMBERS}")));
    }
    let known = users(c, user).map_err(Refused::Db)?.users;
    for m in &req.members {
        if m.user == user || !known.contains(&m.user) {
            return Err(Refused::Bad("members", format!("{}: not a user to share with", m.user)));
        }
        if m.role == AlbumRole::Owner {
            return Err(Refused::Bad("members", "an album has one owner".into()));
        }
    }
    let tx = c.unchecked_transaction()?;
    tx.execute("DELETE FROM album_member WHERE album_id = ?1", params![id])?;
    for m in &req.members {
        tx.execute("INSERT OR REPLACE INTO album_member (album_id, user, role) VALUES (?1, ?2, ?3)", params![id, m.user, role_str(m.role)])?;
    }
    tx.commit()?;
    touch(c, id)?;
    get(c, user, id).map_err(Refused::Db)?.ok_or(Refused::Missing)
}

/// `GET users`: who an album can be shared with: the users who read a photo library here.
pub fn users(c: &Connection, user: &str) -> Result<UserList, String> {
    let users = c
        .prepare_cached("SELECT DISTINCT user FROM library_reader WHERE user != ?1 ORDER BY user")
        .and_then(|mut st| st.query_map(params![user], |r| r.get(0)).and_then(|it| it.collect::<Result<Vec<String>, _>>()))
        .map_err(|e| e.to_string())?;
    Ok(UserList { users })
}

/// `DELETE albums/{id}`: its owner deletes the album (never a photo); a member leaves it.
pub fn delete(c: &Connection, user: &str, id: i64) -> Result<(), Refused> {
    let (_, role) = need(c, user, id, |_| true)?;
    if role == AlbumRole::Owner {
        c.execute("DELETE FROM album WHERE id = ?1", params![id])?;
    } else {
        c.execute("DELETE FROM album_member WHERE album_id = ?1 AND user = ?2", params![id, user])?;
    }
    Ok(())
}

fn items(c: &Connection, user: &str, id: i64) -> Result<u32, Refused> {
    let scope = cond(c, user, id).map_err(Refused::Db)?.ok_or(Refused::Missing)?;
    Ok(summary(c, user, &scope_sql(&scope), None).map_err(Refused::Db)?.items)
}

/// `POST albums/{id}/add`: into a manual album, by its owner, editors and contributors; only
/// photos they read go in, and they show to the members while the adder still reads them.
pub fn add(c: &Connection, user: &str, id: i64, ids: &[i64]) -> Result<AlbumChange, Refused> {
    let (kind, _) = need(c, user, id, AlbumRole::can_add)?;
    if kind != "manual" {
        return Err(Refused::Bad("ids", "photos go only into a manual album".into()));
    }
    let changed = put_in(c, user, id, ids).map_err(|e| Refused::Bad("ids", e))?;
    touch(c, id)?;
    Ok(AlbumChange { changed, items: items(c, user, id)? })
}

/// `POST albums/{id}/remove`: out of a manual album (the photos stay where they are), by its
/// owner and editors; a contributor takes out only what they put in.
pub fn remove(c: &Connection, user: &str, id: i64, ids: &[i64]) -> Result<AlbumChange, Refused> {
    let (kind, role) = need(c, user, id, AlbumRole::can_add)?;
    if kind != "manual" {
        return Err(Refused::Bad("ids", "only a manual album has photos to take out".into()));
    }
    if ids.len() > rynas_api_types::photos::MAX_IDS {
        return Err(Refused::Bad("ids", "too many items at once".into()));
    }
    let mut top_of = c.prepare_cached("SELECT COALESCE(stack_id, id) FROM asset WHERE id = ?1")?;
    let mut st = c.prepare_cached("DELETE FROM album_asset WHERE album_id = ?1 AND asset_id = ?2 AND (?3 OR added_by = ?4)")?;
    let any = role != AlbumRole::Contributor;
    let mut changed = 0;
    for &i in ids {
        if let Some(t) = top_of.query_row(params![i], |r| r.get::<_, i64>(0)).optional()? {
            changed += st.execute(params![id, t, any, user])? as u32;
        }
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
        count_in(c, user, crate::timeline::Scope::Rows(cond))
    }

    fn count_in(c: &Connection, user: &str, scope: crate::timeline::Scope) -> u32 {
        crate::timeline::timeline(c, user, rynas_api_types::photos::Space::All, scope).unwrap().buckets.iter().map(|b| b.n).sum()
    }

    #[test]
    fn manual_album() {
        let c = index();
        let a = create(&c, "ann", &AlbumCreate { name: " Estate ".into(), ids: vec![10, 12, 12, 20, 999], ..Default::default() }).unwrap();
        // the member 12 goes in as its top 11; 999 does not exist
        assert_eq!((a.name.as_str(), a.items, a.kind), ("Estate", 3, AlbumKind::Manual));
        assert_eq!(a.cover, Some(11), "the newest");
        let cnd = cond(&c, "ann", a.id).unwrap().unwrap();
        assert_eq!(count_in(&c, "ann", cnd), 3);
        // bob cannot see ann's album until she shares it
        assert_eq!(cond(&c, "bob", a.id).unwrap(), None);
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
    fn shared_album() {
        let c = index();
        c.execute_batch("INSERT INTO library_reader (library_id, user, write) VALUES (1, 'eve', 0);").unwrap();
        // ann shares a photo of her personal library (20, bob never reads it) and one shared
        let a = create(&c, "ann", &AlbumCreate { name: "Famiglia".into(), ids: vec![20, 10], ..Default::default() }).unwrap();
        let m = |u: &str, r: AlbumRole| AlbumMember { user: u.into(), role: r };
        assert_eq!(users(&c, "ann").unwrap().users, ["bob", "eve"]);
        let a = set_members(&c, "ann", a.id, &AlbumMembers { members: vec![m("bob", AlbumRole::Contributor), m("eve", AlbumRole::Viewer)] }).unwrap();
        assert_eq!(a.members.len(), 2);
        // bob sees both, his album list says whose it is
        let b = list(&c, "bob").unwrap().albums;
        assert_eq!((b.len(), b[0].owner.as_deref(), b[0].role, b[0].items, b[0].members.len()), (1, Some("ann"), AlbumRole::Contributor, 2, 0));
        assert_eq!(count_in(&c, "bob", cond(&c, "bob", a.id).unwrap().unwrap()), 2);
        assert_eq!(reader_for(&c, "bob", 20).unwrap().as_deref(), Some("ann"));
        assert_eq!(reader_for(&c, "bob", 10).unwrap().as_deref(), Some("bob"));
        assert_eq!(reader_for(&c, "mallory", 20).unwrap(), None);
        // the contributor adds what he reads, takes out only his own
        assert_eq!(add(&c, "bob", a.id, &[13, 20]).unwrap(), AlbumChange { changed: 1, items: 3 });
        assert_eq!(remove(&c, "bob", a.id, &[20, 13]).unwrap().changed, 1);
        // the viewer only looks
        assert_eq!(add(&c, "eve", a.id, &[13]), Err(Refused::Forbidden));
        assert_eq!(update(&c, "eve", a.id, &AlbumPatch { name: Some("x".into()), ..Default::default() }).map(|_| ()), Err(Refused::Forbidden));
        assert_eq!(set_members(&c, "bob", a.id, &AlbumMembers::default()).map(|_| ()), Err(Refused::Forbidden));
        // ann loses her library: her photo leaves the album for everyone
        c.execute("DELETE FROM library_reader WHERE library_id = 2", []).unwrap();
        assert_eq!(count_in(&c, "bob", cond(&c, "bob", a.id).unwrap().unwrap()), 1);
        assert_eq!(reader_for(&c, "bob", 20).unwrap(), None);
        // unknown users, the owner, a second owner are refused
        assert!(matches!(set_members(&c, "ann", a.id, &AlbumMembers { members: vec![m("zed", AlbumRole::Viewer)] }), Err(Refused::Bad("members", _))));
        assert!(matches!(set_members(&c, "ann", a.id, &AlbumMembers { members: vec![m("bob", AlbumRole::Owner)] }), Err(Refused::Bad("members", _))));
        // a member leaves; the owner deletes
        delete(&c, "eve", a.id).unwrap();
        assert!(list(&c, "eve").unwrap().albums.is_empty());
        assert_eq!(list(&c, "bob").unwrap().albums.len(), 1);
        delete(&c, "ann", a.id).unwrap();
        assert!(list(&c, "bob").unwrap().albums.is_empty());
        // smart albums are never shared
        let s = create(&c, "ann", &AlbumCreate { name: "s".into(), kind: AlbumKind::Smart, query: Some("mare".into()), ..Default::default() }).unwrap();
        assert!(matches!(set_members(&c, "ann", s.id, &AlbumMembers { members: vec![m("bob", AlbumRole::Viewer)] }), Err(Refused::Bad("members", _))));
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

    #[test]
    fn memories_and_duplicates() {
        let c = index();
        // 10 and 11 were taken on 2024-06-01 and 2024-06-02 (UTC), 20 on 2023-11-14
        let m = crate::timeline::memories(&c, "ann", "11-14", 2026).unwrap().unwrap();
        assert_eq!(m.years.iter().map(|y| (y.year, y.count, y.cover)).collect::<Vec<_>>(), [(2023, 1, 20)]);
        assert!(crate::timeline::memories(&c, "ann", "11-14", 2023).unwrap().unwrap().years.is_empty(), "not this year");
        assert!(crate::timeline::memories(&c, "bob", "11-14", 2026).unwrap().unwrap().years.is_empty(), "not his library");
        assert!(crate::timeline::memories(&c, "ann", "13-01", 2026).unwrap().is_none());
        // the same bytes twice: one in each library
        c.execute_batch("UPDATE asset SET hash_b3 = x'01' WHERE id IN (10, 20); UPDATE asset SET hash_b3 = x'02' WHERE id = 13;").unwrap();
        assert_eq!(count(&c, "ann", crate::search::parse("duplicate:yes").unwrap().0), 2);
        // bob reads one of the two only: no duplicate for him
        assert_eq!(count(&c, "bob", crate::search::parse("duplicate:yes").unwrap().0), 0);
    }
}
