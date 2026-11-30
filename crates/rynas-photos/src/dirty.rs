//! Folders to walk again (M1c): what rynasd reports changed (`internal/changed`), the whole
//! library when it was never walked completely, and the folders of files that were still
//! being written. Kept in the index (`dirty`), so an idle exit or a crash loses nothing.
//!
//! - A folder covers what is below it, `""` the whole library: recording one drops the rows
//!   below it, and a batch walks only the folders no other due folder covers.
//! - Every recording takes a new `seq`: a row is cleared after its walk only when its `seq` is
//!   still the one walked, so a change reported during the walk gets its own walk.

use rusqlite::{Connection, params};

/// Whether folder `a` covers folder `b` (itself, or `b` lies below it).
pub fn covers(a: &str, b: &str) -> bool {
    a.is_empty() || a == b || (b.len() > a.len() && b.starts_with(a) && b.as_bytes()[a.len()] == b'/')
}

/// Records that folder `dir` (normalized, see [`crate::scan::normalize`]) of `library` is to be
/// walked again, not before `not_before` (seconds).
pub fn add(c: &Connection, library: i64, dir: &str, not_before: i64) -> rusqlite::Result<()> {
    let seq: i64 = c.query_row("SELECT COALESCE(MAX(seq), 0) + 1 FROM dirty", [], |r| r.get(0))?;
    if dir.is_empty() {
        c.execute("DELETE FROM dirty WHERE library_id = ?1 AND rel_dir != ''", params![library])?;
    } else {
        c.execute(
            "DELETE FROM dirty WHERE library_id = ?1 AND rel_dir >= ?2 AND rel_dir < ?3",
            params![library, format!("{dir}/"), format!("{dir}0")],
        )?;
    }
    c.execute(
        "INSERT INTO dirty (library_id, rel_dir, seq, not_before) VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT (library_id, rel_dir) DO UPDATE SET seq = excluded.seq, not_before = MIN(not_before, excluded.not_before)",
        params![library, dir, seq, not_before],
    )?;
    Ok(())
}

/// The due folders of one library.
#[derive(Debug, PartialEq, Eq)]
pub struct Batch {
    pub library: i64,
    pub root: String,
    /// Every due row with its `seq`, cleared by [`done`] after the walk.
    pub picked: Vec<(String, i64)>,
    /// The folders to walk: the due ones no other due one covers.
    pub walk: Vec<String>,
}

/// The due folders (at `now`) of the readable libraries `busy` does not exclude.
pub fn due(c: &Connection, now: i64, busy: &dyn Fn(i64) -> bool) -> rusqlite::Result<Vec<Batch>> {
    let mut st = c.prepare_cached(
        "SELECT d.library_id, l.root, d.rel_dir, d.seq FROM dirty d JOIN library l ON l.id = d.library_id
         WHERE l.root IS NOT NULL AND l.state != 'missing' AND d.not_before <= ?1
         ORDER BY d.library_id, length(d.rel_dir), d.rel_dir",
    )?;
    let rows = st.query_map(params![now], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, i64>(3)?)))?;
    let mut out: Vec<Batch> = Vec::new();
    for row in rows {
        let (library, root, dir, seq) = row?;
        if busy(library) {
            continue;
        }
        if out.last().is_none_or(|b| b.library != library) {
            out.push(Batch { library, root, picked: Vec::new(), walk: Vec::new() });
        }
        let b = out.last_mut().expect("pushed above");
        // shorter folders come first: a covering one is already there
        if !b.walk.iter().any(|w| covers(w, &dir)) {
            b.walk.push(dir.clone());
        }
        b.picked.push((dir, seq));
    }
    Ok(out)
}

/// Clears the rows walked, unless recorded again since.
pub fn done(c: &Connection, library: i64, picked: &[(String, i64)]) -> rusqlite::Result<()> {
    let mut st = c.prepare_cached("DELETE FROM dirty WHERE library_id = ?1 AND rel_dir = ?2 AND seq = ?3")?;
    for (dir, seq) in picked {
        st.execute(params![library, dir, seq])?;
    }
    Ok(())
}

/// When the next folder of a readable library is due, if any.
pub fn next_due(c: &Connection) -> rusqlite::Result<Option<i64>> {
    c.query_row(
        "SELECT MIN(d.not_before) FROM dirty d JOIN library l ON l.id = d.library_id WHERE l.root IS NOT NULL AND l.state != 'missing'",
        [],
        |r| r.get(0),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rows(c: &Connection) -> Vec<(String, i64)> {
        c.prepare("SELECT rel_dir, not_before FROM dirty ORDER BY rel_dir")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    }

    #[test]
    fn covering() {
        assert!(covers("", "a/b"));
        assert!(covers("a", "a"));
        assert!(covers("a", "a/b"));
        assert!(!covers("a", "ab"));
        assert!(!covers("a/b", "a"));
    }

    #[test]
    fn coalesces_and_keeps_requests_made_during_a_walk() {
        let d = tempfile::tempdir().unwrap();
        let c = crate::db::open(&d.path().join("index.db")).unwrap();
        let lib = crate::db::add_personal(&c, "alice", "/p").unwrap() as i64;
        let other = crate::db::add_personal(&c, "bob", "/q").unwrap() as i64;
        add(&c, lib, "a/b", 0).unwrap();
        add(&c, lib, "a-x", 0).unwrap();
        add(&c, lib, "c", 50).unwrap();
        // a folder drops those below it
        add(&c, lib, "a", 0).unwrap();
        assert_eq!(rows(&c), [("a".to_string(), 0), ("a-x".to_string(), 0), ("c".to_string(), 50)]);
        // recorded again: the earlier time wins
        add(&c, lib, "c", 10).unwrap();
        add(&c, lib, "c", 90).unwrap();
        assert_eq!(rows(&c)[2], ("c".to_string(), 10));
        // below a folder already there: kept, the batch walks only the covering one
        add(&c, lib, "a/d", 0).unwrap();
        add(&c, other, "", 0).unwrap();
        let b = due(&c, 5, &|_| false).unwrap();
        assert_eq!(b.len(), 2);
        assert_eq!((b[0].library, b[0].root.as_str()), (lib, "/p"));
        assert_eq!(b[0].walk, ["a", "a-x"], "c is not due yet, a/d is covered");
        assert_eq!(b[0].picked.len(), 3);
        assert_eq!(due(&c, 5, &|id| id == other).unwrap().len(), 1, "a library being walked waits");
        // a request during the walk survives it
        add(&c, lib, "a", 0).unwrap();
        done(&c, lib, &b[0].picked).unwrap();
        assert_eq!(rows(&c).iter().map(|r| r.0.as_str()).collect::<Vec<_>>(), ["", "a", "c"]);
        // the whole library drops every folder of it, not those of others
        add(&c, lib, "", 0).unwrap();
        let n: i64 = c.query_row("SELECT COUNT(*) FROM dirty WHERE library_id = ?1", [lib], |r| r.get(0)).unwrap();
        assert_eq!(n, 1);
        assert_eq!(next_due(&c).unwrap(), Some(0));
        // a library without a readable root waits
        c.execute("UPDATE library SET root = NULL", []).unwrap();
        assert!(due(&c, 100, &|_| false).unwrap().is_empty());
        assert_eq!(next_due(&c).unwrap(), None);
    }
}
