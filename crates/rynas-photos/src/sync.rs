//! The libraries rynasd decides (`rynas_api_types::photos::internal`): read from
//! [`LIBRARIES_FILE`](rynas_api_types::photos::internal::LIBRARIES_FILE) at every start and on
//! `POST internal/sync`, applied when its revision differs from the last one applied.

use std::collections::HashSet;
use std::path::Path;

use rusqlite::{Connection, OptionalExtension, params};
use rynas_api_types::photos::LibraryKind;
use rynas_api_types::photos::internal::{LibrariesFile, LibrarySpec};

/// The `meta` key of the last revision applied.
const REVISION: &str = "libraries_revision";

/// The file, or `None` when there is none.
///
/// A missing file leaves the index as it is: `/run` is empty for a moment after a boot and
/// dropping every library (and its index) then would cost a full indexing.
pub fn read(path: &Path) -> Result<Option<LibrariesFile>, String> {
    match std::fs::read(path) {
        Ok(b) => serde_json::from_slice(&b).map(Some).map_err(|e| format!("{}: {e}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

fn valid(s: &LibrarySpec) -> bool {
    let prefix = match s.kind {
        LibraryKind::Personal => "personal:",
        LibraryKind::Shared => "shared:",
    };
    s.key.len() > prefix.len() && s.key.starts_with(prefix) && !s.name.is_empty() && s.root.as_deref().is_none_or(|r| r.starts_with('/'))
}

/// Applies `f`; `false` when its revision was already applied.
pub fn apply(c: &mut Connection, f: &LibrariesFile) -> Result<bool, String> {
    let tx = c.transaction().map_err(|e| e.to_string())?;
    if crate::db::meta_get(&tx, REVISION)?.as_deref() == Some(f.revision.to_string().as_str()) {
        return Ok(false);
    }
    let mut keep = HashSet::new();
    for s in &f.libraries {
        if !valid(s) || !keep.insert(s.key.as_str()) {
            tracing::warn!("libraries file: library {:?} skipped", s.key);
            continue;
        }
        let kind = match s.kind {
            LibraryKind::Personal => "personal",
            LibraryKind::Shared => "shared",
        };
        let old: Option<(i64, Option<String>, String)> = tx
            .query_row("SELECT id, root, state FROM library WHERE key = ?1", params![s.key], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .optional()
            .map_err(|e| e.to_string())?;
        // missing without a root; otherwise kept, or ready again after being missing (the
        // scan, when one is due, makes it indexing)
        let state = match (&s.root, &old) {
            (None, _) => "missing",
            (Some(_), Some((_, _, st))) if st != "missing" => st.as_str(),
            _ => "ready",
        };
        if let Some(e) = &s.error {
            tracing::info!("library {}: {e}", s.key);
        }
        let id = match &old {
            Some((id, ..)) => {
                tx.execute(
                    "UPDATE library SET kind = ?2, name = ?3, root = ?4, state = ?5, error = ?6 WHERE id = ?1",
                    params![id, kind, s.name, s.root, state, s.error],
                )
                .map_err(|e| e.to_string())?;
                *id
            }
            None => {
                tx.execute(
                    "INSERT INTO library (key, kind, name, root, state, error) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                    params![s.key, kind, s.name, s.root, state, s.error],
                )
                .map_err(|e| e.to_string())?;
                tx.last_insert_rowid()
            }
        };
        tx.execute("DELETE FROM library_reader WHERE library_id = ?1", params![id]).map_err(|e| e.to_string())?;
        let mut add = tx
            .prepare_cached("INSERT OR IGNORE INTO library_reader (library_id, user, write) VALUES (?1, ?2, ?3)")
            .map_err(|e| e.to_string())?;
        for u in &s.readers {
            add.execute(params![id, u, s.writers.contains(u)]).map_err(|e| e.to_string())?;
        }
    }
    // libraries no longer listed go, with their assets and jobs (and rows of schema 1 without a key)
    let gone: Vec<i64> = {
        let mut st = tx.prepare("SELECT id, key FROM library").map_err(|e| e.to_string())?;
        let rows = st
            .query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, Option<String>>(1)?)))
            .map_err(|e| e.to_string())?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| e.to_string())?;
        rows.into_iter().filter(|(_, k)| k.as_deref().is_none_or(|k| !keep.contains(k))).map(|(id, _)| id).collect()
    };
    for id in gone {
        tx.execute("DELETE FROM library WHERE id = ?1", params![id]).map_err(|e| e.to_string())?;
    }
    crate::db::meta_set(&tx, REVISION, &f.revision.to_string())?;
    tx.commit().map_err(|e| e.to_string())?;
    Ok(true)
}

/// The libraries to walk: a readable root never walked completely, or walked under another root.
pub fn to_scan(c: &Connection) -> Result<Vec<(i64, String)>, String> {
    let mut st = c
        .prepare("SELECT id, root FROM library WHERE root IS NOT NULL AND (scanned_root IS NULL OR scanned_root != root) ORDER BY id")
        .map_err(|e| e.to_string())?;
    let rows = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?))).map_err(|e| e.to_string())?;
    rows.collect::<Result<_, _>>().map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(key: &str, root: Option<&str>, readers: &[&str], writers: &[&str]) -> LibrarySpec {
        let (kind, name) = match key.split_once(':').unwrap() {
            ("personal", n) => (LibraryKind::Personal, n),
            (_, n) => (LibraryKind::Shared, n),
        };
        LibrarySpec {
            key: key.into(),
            kind,
            name: name.into(),
            root: root.map(String::from),
            readers: readers.iter().map(|s| s.to_string()).collect(),
            writers: writers.iter().map(|s| s.to_string()).collect(),
            error: root.is_none().then(|| "no Photos folder".to_string()),
        }
    }

    fn names(c: &Connection, user: &str) -> Vec<String> {
        crate::db::libraries(c, user).unwrap().into_iter().map(|l| l.name).collect()
    }

    #[test]
    fn adds_changes_and_removes() {
        let d = tempfile::tempdir().unwrap();
        let mut c = crate::db::open(&d.path().join("index.db")).unwrap();
        assert_eq!(read(&d.path().join("none.json")).unwrap(), None);
        let f1 = LibrariesFile {
            revision: 1,
            libraries: vec![
                spec("personal:alice", Some("/run/rynas/photos/roots/alice"), &["alice"], &["alice"]),
                spec("personal:bob", None, &["bob"], &["bob"]),
                spec("shared:family", Some("/volume1/family"), &["alice", "bob"], &["alice"]),
                // invalid ones are skipped
                spec("shared:x", Some("relative/path"), &["alice"], &[]),
            ],
        };
        let path = d.path().join("libraries.json");
        std::fs::write(&path, serde_json::to_vec(&f1).unwrap()).unwrap();
        let f1 = read(&path).unwrap().unwrap();
        assert!(apply(&mut c, &f1).unwrap());
        assert!(!apply(&mut c, &f1).unwrap(), "same revision: skipped");
        assert_eq!(names(&c, "alice"), ["alice", "family"]);
        assert_eq!(names(&c, "bob"), ["bob", "family"]);
        let states: Vec<(String, String)> = {
            let mut st = c.prepare("SELECT name, state FROM library ORDER BY id").unwrap();
            st.query_map([], |r| Ok((r.get(0)?, r.get(1)?))).unwrap().map(Result::unwrap).collect()
        };
        assert_eq!(states, [("alice".into(), "ready".into()), ("bob".into(), "missing".into()), ("family".into(), "ready".into())]);
        let w: i64 = c.query_row("SELECT write FROM library_reader r JOIN library l ON l.id = r.library_id WHERE l.key = 'shared:family' AND r.user = 'bob'", [], |r| r.get(0)).unwrap();
        assert_eq!(w, 0);
        let scan: Vec<String> = to_scan(&c).unwrap().into_iter().map(|(_, r)| r).collect();
        assert_eq!(scan, ["/run/rynas/photos/roots/alice", "/volume1/family"]);

        // family scanned and holding an asset; then: bob gets a root, family loses bob and
        // moves, alice goes
        let family: i64 = c.query_row("SELECT id FROM library WHERE key = 'shared:family'", [], |r| r.get(0)).unwrap();
        c.execute("UPDATE library SET scanned_root = root WHERE id = ?1", params![family]).unwrap();
        c.execute("INSERT INTO asset (library_id, rel_path, dev, ino, size, mtime, kind) VALUES (?1, 'a.jpg', 1, 1, 1, 1, 'photo')", params![family]).unwrap();
        let alice: i64 = c.query_row("SELECT id FROM library WHERE key = 'personal:alice'", [], |r| r.get(0)).unwrap();
        c.execute("INSERT INTO asset (library_id, rel_path, dev, ino, size, mtime, kind) VALUES (?1, 'b.jpg', 1, 2, 1, 1, 'photo')", params![alice]).unwrap();
        assert_eq!(to_scan(&c).unwrap().len(), 1);
        let f2 = LibrariesFile {
            revision: 2,
            libraries: vec![
                spec("personal:bob", Some("/run/rynas/photos/roots/bob"), &["bob"], &["bob"]),
                spec("shared:family", Some("/volume2/family"), &["alice"], &["alice"]),
            ],
        };
        assert!(apply(&mut c, &f2).unwrap());
        assert_eq!(names(&c, "alice"), ["family"]);
        assert_eq!(names(&c, "bob"), ["bob"]);
        let n: i64 = c.query_row("SELECT COUNT(*) FROM asset", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 1, "alice's assets went with her library, family's stayed");
        let (state, id): (String, i64) = c.query_row("SELECT state, id FROM library WHERE key = 'personal:bob'", [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!(state, "ready");
        let scan = to_scan(&c).unwrap();
        assert_eq!(scan.len(), 2, "bob's new root and family's moved one: {scan:?}");
        assert!(scan.iter().any(|(i, _)| *i == id));
        assert!(scan.iter().any(|(i, r)| *i == family && r == "/volume2/family"));
        // a lower revision (rynasd restarted its count) is applied too
        let f0 = LibrariesFile { revision: 1, libraries: vec![] };
        assert!(apply(&mut c, &f0).unwrap());
        assert!(names(&c, "alice").is_empty());
    }
}
