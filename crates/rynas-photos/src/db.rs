//! The index (`index.db`, SQLite in WAL mode; D-PH-DB): libraries, assets and the work queue.
//! The schema grows by [`MIGRATIONS`], one transaction each, tracked in `PRAGMA user_version`;
//! an index written by a newer plugin is refused rather than read wrong.

use std::path::Path;

use rusqlite::{Connection, params};
use rynas_api_types::photos::{Library, LibraryKind, LibraryState};

/// The schema, step by step. Never edit a step that shipped: add one.
const MIGRATIONS: &[&str] = &[
    // 1: the base of docs/photos/01-architecture.md §3
    "CREATE TABLE library (
        id INTEGER PRIMARY KEY,
        kind TEXT NOT NULL CHECK (kind IN ('personal', 'shared')),
        -- personal: the owner's user name; shared: the shared folder's name
        name TEXT NOT NULL,
        root TEXT NOT NULL UNIQUE,
        state TEXT NOT NULL DEFAULT 'ready' CHECK (state IN ('ready', 'indexing', 'missing'))
    );
    CREATE TABLE asset (
        id INTEGER PRIMARY KEY,
        library_id INTEGER NOT NULL REFERENCES library(id) ON DELETE CASCADE,
        rel_path TEXT NOT NULL,
        dev INTEGER NOT NULL,
        ino INTEGER NOT NULL,
        size INTEGER NOT NULL,
        mtime INTEGER NOT NULL,
        hash_b3 BLOB,
        kind TEXT NOT NULL CHECK (kind IN ('photo', 'video', 'live')),
        mime TEXT,
        width INTEGER,
        height INTEGER,
        orientation INTEGER,
        taken_at_utc INTEGER,
        taken_tz INTEGER,
        duration_ms INTEGER,
        camera_make TEXT,
        camera_model TEXT,
        lens TEXT,
        iso INTEGER,
        fnum REAL,
        exposure REAL,
        focal REAL,
        lat REAL,
        lon REAL,
        flags INTEGER NOT NULL DEFAULT 0,
        stack_id INTEGER,
        indexed_rev INTEGER NOT NULL DEFAULT 0,
        UNIQUE (library_id, rel_path)
    );
    CREATE INDEX asset_timeline ON asset (library_id, taken_at_utc DESC, id);
    CREATE INDEX asset_hash ON asset (hash_b3);
    CREATE TABLE job (
        id INTEGER PRIMARY KEY,
        kind TEXT NOT NULL,
        asset_id INTEGER REFERENCES asset(id) ON DELETE CASCADE,
        state TEXT NOT NULL DEFAULT 'queued' CHECK (state IN ('queued', 'running', 'failed')),
        attempts INTEGER NOT NULL DEFAULT 0,
        not_before INTEGER NOT NULL DEFAULT 0
    );
    CREATE INDEX job_due ON job (state, not_before);",
];

/// The schema version this build writes.
pub const SCHEMA: u32 = MIGRATIONS.len() as u32;

/// Opens (creating it if needed) and migrates the index at `path`.
pub fn open(path: &Path) -> Result<Connection, String> {
    let c = Connection::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
    setup(&c).map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(c)
}

fn setup(c: &Connection) -> Result<(), String> {
    c.busy_timeout(std::time::Duration::from_secs(5)).map_err(|e| e.to_string())?;
    c.execute_batch("PRAGMA journal_mode = WAL; PRAGMA synchronous = NORMAL; PRAGMA foreign_keys = ON;")
        .map_err(|e| e.to_string())?;
    migrate(c)
}

fn migrate(c: &Connection) -> Result<(), String> {
    let at: u32 = c.query_row("PRAGMA user_version", [], |r| r.get(0)).map_err(|e| e.to_string())?;
    if at > SCHEMA {
        return Err(format!("index schema {at} is newer than this rynas-photos ({SCHEMA}): update the plugin"));
    }
    for (i, step) in MIGRATIONS.iter().enumerate().skip(at as usize) {
        let v = i + 1;
        let step = step.trim_end().trim_end_matches(';');
        c.execute_batch(&format!("BEGIN; {step}; PRAGMA user_version = {v}; COMMIT;"))
            .map_err(|e| {
                let _ = c.execute_batch("ROLLBACK");
                format!("migration {v}: {e}")
            })?;
        tracing::info!("index schema {v}");
    }
    Ok(())
}

/// The schema version of an open index.
pub fn schema(c: &Connection) -> Result<u32, String> {
    c.query_row("PRAGMA user_version", [], |r| r.get(0)).map_err(|e| e.to_string())
}

/// The libraries `user` can see, with their asset counts. Personal libraries are their
/// owner's; shared ones follow the shared folder's rights, which rynasd tells the plugin from
/// M1 on: until then none is listed.
pub fn libraries(c: &Connection, user: &str) -> Result<Vec<Library>, String> {
    let mut st = c
        .prepare(
            "SELECT l.id, l.kind, l.name, l.state, (SELECT COUNT(*) FROM asset a WHERE a.library_id = l.id)
             FROM library l WHERE l.kind = 'personal' AND l.name = ?1 ORDER BY l.id",
        )
        .map_err(|e| e.to_string())?;
    let rows = st
        .query_map(params![user], |r| {
            Ok(Library {
                id: r.get::<_, i64>(0)? as u64,
                kind: match r.get::<_, String>(1)?.as_str() {
                    "shared" => LibraryKind::Shared,
                    _ => LibraryKind::Personal,
                },
                name: r.get(2)?,
                state: match r.get::<_, String>(3)?.as_str() {
                    "indexing" => LibraryState::Indexing,
                    "missing" => LibraryState::Missing,
                    _ => LibraryState::Ready,
                },
                assets: r.get::<_, i64>(4)? as u64,
            })
        })
        .map_err(|e| e.to_string())?;
    rows.collect::<Result<_, _>>().map_err(|e| e.to_string())
}

/// Adds a personal library (tests; M1 makes them from rynasd's list).
#[cfg(test)]
pub fn add_personal(c: &Connection, user: &str, root: &str) -> Result<u64, String> {
    use rusqlite::OptionalExtension;
    c.execute("INSERT INTO library (kind, name, root) VALUES ('personal', ?1, ?2)", params![user, root])
        .map_err(|e| e.to_string())?;
    let id: Option<i64> = c
        .query_row("SELECT id FROM library WHERE root = ?1", params![root], |r| r.get(0))
        .optional()
        .map_err(|e| e.to_string())?;
    id.map(|i| i as u64).ok_or_else(|| "library not stored".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn creates_migrates_and_refuses_newer() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("index.db");
        let c = open(&p).unwrap();
        assert_eq!(schema(&c).unwrap(), SCHEMA);
        let mode: String = c.query_row("PRAGMA journal_mode", [], |r| r.get(0)).unwrap();
        assert_eq!(mode, "wal");
        let id = add_personal(&c, "alice", "/home/alice/Photos").unwrap();
        c.execute(
            "INSERT INTO asset (library_id, rel_path, dev, ino, size, mtime, kind) VALUES (?1, '2026/11/a.jpg', 1, 2, 3, 4, 'photo')",
            params![id as i64],
        )
        .unwrap();
        add_personal(&c, "bob", "/home/bob/Photos").unwrap();
        drop(c);
        // opened again: nothing migrated twice, data kept
        let c = open(&p).unwrap();
        let mine = libraries(&c, "alice").unwrap();
        assert_eq!(mine.len(), 1);
        assert_eq!((mine[0].kind, mine[0].assets, mine[0].name.as_str()), (LibraryKind::Personal, 1, "alice"));
        assert!(libraries(&c, "carol").unwrap().is_empty());
        // deleting a library takes its assets
        c.execute("DELETE FROM library WHERE id = ?1", params![id as i64]).unwrap();
        let n: i64 = c.query_row("SELECT COUNT(*) FROM asset", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 0);
        c.execute_batch(&format!("PRAGMA user_version = {}", SCHEMA + 1)).unwrap();
        drop(c);
        let e = open(&p).unwrap_err();
        assert!(e.contains("newer"), "{e}");
    }
}
