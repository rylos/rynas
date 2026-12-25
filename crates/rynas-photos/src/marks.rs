//! What a user does with a selection of photos (M2): their own marks ([`mark`]: favorite,
//! archive), the files to delete through the file manager ([`files`]) and the originals of a
//! download ([`originals`]). Every id is checked against the libraries the user reads; ids
//! they do not read are left out silently (the answer counts what was done). A stack goes as
//! a whole: its marks sit on its top, its files are all its members'.

use std::collections::{BTreeSet, HashSet};

use rusqlite::{Connection, OptionalExtension, params};
use rynas_api_types::photos::{AssetFiles, MAX_IDS, MarkRequest, MarkResult};

/// The stack tops of `ids` the user reads, each once, in the order asked.
pub(crate) fn tops(c: &Connection, user: &str, ids: &[i64]) -> Result<Vec<i64>, String> {
    if ids.len() > MAX_IDS {
        return Err(format!("at most {MAX_IDS} items at once"));
    }
    let mut st = c
        .prepare_cached(
            "SELECT COALESCE(a.stack_id, a.id) FROM asset a
             JOIN library_reader r ON r.library_id = a.library_id AND r.user = ?2
             WHERE a.id = ?1",
        )
        .map_err(|e| e.to_string())?;
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for &id in ids {
        if let Some(t) = st.query_row(params![id, user], |r| r.get::<_, i64>(0)).optional().map_err(|e| e.to_string())?
            && seen.insert(t)
        {
            out.push(t);
        }
    }
    Ok(out)
}

/// `POST assets/mark`.
pub fn mark(c: &Connection, user: &str, req: &MarkRequest) -> Result<MarkResult, String> {
    let tops = tops(c, user, &req.ids)?;
    if req.favorite.is_none() && req.archived.is_none() {
        return Ok(MarkResult { marked: tops.len() as u32 });
    }
    let tx = c.unchecked_transaction().map_err(|e| e.to_string())?;
    {
        let mut up = tx
            .prepare_cached(
                "INSERT INTO mark (user, asset_id, favorite, archived) VALUES (?1, ?2, COALESCE(?3, 0), COALESCE(?4, 0))
                 ON CONFLICT (user, asset_id) DO UPDATE SET favorite = COALESCE(?3, favorite), archived = COALESCE(?4, archived)",
            )
            .map_err(|e| e.to_string())?;
        let (f, a) = (req.favorite.map(i64::from), req.archived.map(i64::from));
        for &t in &tops {
            up.execute(params![user, t, f, a]).map_err(|e| e.to_string())?;
        }
        tx.execute("DELETE FROM mark WHERE user = ?1 AND favorite = 0 AND archived = 0", params![user]).map_err(|e| e.to_string())?;
    }
    tx.commit().map_err(|e| e.to_string())?;
    Ok(MarkResult { marked: tops.len() as u32 })
}

/// One member of a selected stack: its library and where it is.
struct Member {
    kind: String,
    library: String,
    root: Option<String>,
    rel: String,
    write: bool,
}

/// Every member of the stacks of `ids` the user reads, in a stable order.
fn members(c: &Connection, user: &str, ids: &[i64]) -> Result<Vec<Member>, String> {
    let tops = tops(c, user, ids)?;
    let mut st = c
        .prepare_cached(
            "SELECT l.kind, l.name, l.root, a.rel_path, r.write FROM asset a
             JOIN library_reader r ON r.library_id = a.library_id AND r.user = ?2
             JOIN library l ON l.id = a.library_id
             WHERE a.id = ?1 OR a.stack_id = ?1
             ORDER BY a.id = ?1 DESC, a.rel_path",
        )
        .map_err(|e| e.to_string())?;
    let mut out = Vec::new();
    for t in tops {
        let rows = st
            .query_map(params![t, user], |r| {
                Ok(Member { kind: r.get(0)?, library: r.get(1)?, root: r.get(2)?, rel: r.get(3)?, write: r.get::<_, i64>(4)? != 0 })
            })
            .and_then(|it| it.collect::<Result<Vec<_>, _>>())
            .map_err(|e| e.to_string())?;
        out.extend(rows);
    }
    Ok(out)
}

/// Where the file manager finds a member: the user's home share for their own library (it
/// is their `~/Photos`), the share of the same name for a shared one.
fn files_path(m: &Member) -> String {
    if m.kind == "personal" { format!("/home/Photos/{}", m.rel) } else { format!("/{}/{}", m.library, m.rel) }
}

/// `POST assets/files`.
pub fn files(c: &Connection, user: &str, ids: &[i64]) -> Result<AssetFiles, String> {
    let all = members(c, user, ids)?;
    let writable = !all.is_empty() && all.iter().all(|m| m.write);
    let mut seen = BTreeSet::new();
    let paths = all.iter().map(files_path).filter(|p| seen.insert(p.clone())).collect();
    Ok(AssetFiles { paths, writable })
}

/// One file of a download: its library's root, its path inside, its name in the archive.
pub struct Original {
    pub root: String,
    pub rel: String,
    pub name: String,
}

pub fn originals(c: &Connection, user: &str, ids: &[i64]) -> Result<Vec<Original>, String> {
    if ids.len() > MAX_IDS {
        return Err(format!("at most {MAX_IDS} items at once"));
    }
    let mut used = HashSet::new();
    let mut out = Vec::new();
    // each one with the rights that let the user see it: their own, or those of who put it
    // in an album shared with them (downloading only: marks and deletions never go this way)
    for &id in ids {
        let Some(reader) = crate::albums::reader_for(c, user, id)? else { continue };
        for m in members(c, &reader, &[id])? {
            let Some(root) = m.root else { continue };
            let base = m.rel.rsplit('/').next().unwrap_or(&m.rel).to_string();
            if !used.contains(&format!("\0{root}/{}", m.rel)) {
                used.insert(format!("\0{root}/{}", m.rel));
                let name = unique(&base, &mut used);
                out.push(Original { root, rel: m.rel, name });
            }
        }
    }
    Ok(out)
}

/// `name`, or `stem (n).ext` with the first `n` not used yet (case does not matter: archives
/// are opened on case-insensitive disks too).
fn unique(name: &str, used: &mut HashSet<String>) -> String {
    if used.insert(name.to_lowercase()) {
        return name.to_string();
    }
    let (stem, ext) = match name.rsplit_once('.') {
        Some((s, e)) if !s.is_empty() => (s, format!(".{e}")),
        _ => (name, String::new()),
    };
    (2..)
        .map(|n| format!("{stem} ({n}){ext}"))
        .find(|c| used.insert(c.to_lowercase()))
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn db() -> Connection {
        let c = crate::db::open(std::path::Path::new(":memory:")).unwrap();
        c.execute_batch(
            "INSERT INTO library (id, key, kind, name, root) VALUES (1, 'personal:ann', 'personal', 'ann', '/r/ann'),
                                                            (2, 'shared:Fam', 'shared', 'Fam', '/srv/Fam');
             INSERT INTO library_reader (library_id, user, write) VALUES (1, 'ann', 1), (2, 'ann', 0), (2, 'bob', 1);
             INSERT INTO asset (id, library_id, rel_path, dev, ino, size, mtime, kind) VALUES
                (10, 1, 'a/IMG_1.JPG', 1, 10, 1, 1, 'photo'), (11, 1, 'a/IMG_1.DNG', 1, 11, 1, 1, 'photo'),
                (20, 2, 'x/IMG_1.jpg', 1, 20, 1, 1, 'photo'), (21, 2, 'y/clip.mp4', 1, 21, 1, 1, 'video');
             UPDATE asset SET stack_id = 10 WHERE id IN (10, 11);",
        )
        .unwrap();
        c
    }

    #[test]
    fn marks_are_per_user_and_go_on_the_stack_top() {
        let c = db();
        let r = mark(&c, "ann", &MarkRequest { ids: vec![11, 20, 99, 10], favorite: Some(true), archived: None }).unwrap();
        assert_eq!(r.marked, 2, "11 and 10 are one stack, 99 does not exist");
        let rows: Vec<(String, i64, i64, i64)> = c
            .prepare("SELECT user, asset_id, favorite, archived FROM mark ORDER BY asset_id")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(rows, vec![("ann".into(), 10, 1, 0), ("ann".into(), 20, 1, 0)]);
        // bob does not read ann's library: nothing for him there
        assert_eq!(mark(&c, "bob", &MarkRequest { ids: vec![10], favorite: Some(true), archived: None }).unwrap().marked, 0);
        // archiving keeps the favorite; clearing both drops the row
        mark(&c, "ann", &MarkRequest { ids: vec![20], favorite: None, archived: Some(true) }).unwrap();
        mark(&c, "ann", &MarkRequest { ids: vec![10], favorite: Some(false), archived: None }).unwrap();
        let left: Vec<(i64, i64, i64)> =
            c.prepare("SELECT asset_id, favorite, archived FROM mark").unwrap().query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap().collect::<Result<_, _>>().unwrap();
        assert_eq!(left, vec![(20, 1, 1)]);
        assert!(mark(&c, "ann", &MarkRequest { ids: vec![1; MAX_IDS + 1], favorite: Some(true), archived: None }).is_err());
    }

    #[test]
    fn the_timeline_views_follow_the_marks() {
        use rynas_api_types::photos::{Space, View};
        let c = db();
        c.execute_batch("UPDATE asset SET taken_at_utc = 1700000000").unwrap();
        let count = |v: View| crate::timeline::timeline(&c, "ann", Space::All, v).unwrap().buckets.iter().map(|b| b.n).sum::<u32>();
        assert_eq!((count(View::Timeline), count(View::Favorites), count(View::Archive)), (3, 0, 0));
        let before = crate::timeline::timeline(&c, "ann", Space::All, View::Timeline).unwrap().buckets[0].v.clone();
        mark(&c, "ann", &MarkRequest { ids: vec![11], favorite: Some(true), archived: None }).unwrap();
        let after = crate::timeline::timeline(&c, "ann", Space::All, View::Timeline).unwrap().buckets[0].v.clone();
        assert_ne!(before, after, "a favorite changes the month's version");
        mark(&c, "ann", &MarkRequest { ids: vec![21], favorite: None, archived: Some(true) }).unwrap();
        assert_eq!((count(View::Timeline), count(View::Favorites), count(View::Archive)), (2, 1, 1));
        let m = crate::timeline::month(&c, "ann", Space::All, View::Favorites, "2023-11").unwrap().unwrap().0;
        assert_eq!(m.id, vec![10]);
        assert_eq!(m.sk, vec![2], "the stack keeps its members");
        assert_ne!(m.f[0] & rynas_api_types::photos::flag::FAVORITE, 0);
        let info = crate::timeline::asset(&c, "ann", 10).unwrap().unwrap();
        assert!(info.favorite && !info.archived);
        // bob's timeline is his own
        assert_eq!(crate::timeline::timeline(&c, "bob", Space::All, View::Timeline).unwrap().buckets.iter().map(|b| b.n).sum::<u32>(), 2);
    }

    #[test]
    fn files_as_the_file_manager_names_them() {
        let c = db();
        let f = files(&c, "ann", &[10, 20]).unwrap();
        assert_eq!(f.paths, vec!["/home/Photos/a/IMG_1.JPG", "/home/Photos/a/IMG_1.DNG", "/Fam/x/IMG_1.jpg"]);
        assert!(!f.writable, "ann only reads Fam");
        assert!(files(&c, "ann", &[11]).unwrap().writable);
        assert!(!files(&c, "bob", &[10]).unwrap().writable, "nothing is not writable");
        assert!(files(&c, "bob", &[10]).unwrap().paths.is_empty());
    }

    #[test]
    fn download_names_are_unique() {
        let c = db();
        let o = originals(&c, "ann", &[10, 20, 21]).unwrap();
        let names: Vec<&str> = o.iter().map(|o| o.name.as_str()).collect();
        assert_eq!(names, vec!["IMG_1.JPG", "IMG_1.DNG", "IMG_1 (2).jpg", "clip.mp4"]);
        assert_eq!((o[2].root.as_str(), o[2].rel.as_str()), ("/srv/Fam", "x/IMG_1.jpg"));
        let mut used = HashSet::new();
        assert_eq!([unique("a", &mut used), unique("A", &mut used), unique(".x", &mut used), unique(".X", &mut used)], ["a", "A (2)", ".x", ".X (2)"]);
    }
}
