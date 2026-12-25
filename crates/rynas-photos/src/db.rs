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
    // 2: libraries from rynasd (M1): a stable key, a root that may be missing, readers; the
    // table is rebuilt to drop root's NOT NULL and UNIQUE (foreign keys are off meanwhile)
    "CREATE TABLE library_new (
        id INTEGER PRIMARY KEY,
        -- LibrarySpec.key: personal:<user> or shared:<share>
        key TEXT UNIQUE,
        kind TEXT NOT NULL CHECK (kind IN ('personal', 'shared')),
        name TEXT NOT NULL,
        -- NULL while rynasd cannot hand out a readable folder
        root TEXT,
        state TEXT NOT NULL DEFAULT 'ready' CHECK (state IN ('ready', 'indexing', 'missing')),
        -- rynasd's reason when root is NULL
        error TEXT,
        -- the root of the last complete walk: a different root is walked again
        scanned_root TEXT,
        stacks_dirty INTEGER NOT NULL DEFAULT 0
    );
    INSERT INTO library_new (id, kind, name, root, state) SELECT id, kind, name, root, state FROM library;
    DROP TABLE library;
    ALTER TABLE library_new RENAME TO library;
    CREATE TABLE library_reader (
        library_id INTEGER NOT NULL REFERENCES library(id) ON DELETE CASCADE,
        user TEXT NOT NULL,
        write INTEGER NOT NULL DEFAULT 0,
        PRIMARY KEY (library_id, user)
    ) WITHOUT ROWID;
    CREATE INDEX library_reader_user ON library_reader (user, library_id);
    -- the libraries of schema 1 were personal ones: their owner reads them until rynasd says
    INSERT INTO library_reader (library_id, user, write) SELECT id, name, 1 FROM library WHERE kind = 'personal';
    CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL) WITHOUT ROWID;
    ALTER TABLE asset ADD COLUMN stack_kind TEXT CHECK (stack_kind IN ('raw', 'live', 'burst', 'edit'));
    ALTER TABLE asset ADD COLUMN taken_src TEXT;
    DELETE FROM job WHERE rowid NOT IN (SELECT MIN(rowid) FROM job GROUP BY asset_id, kind);
    CREATE UNIQUE INDEX job_asset ON job (asset_id, kind);
    CREATE INDEX job_next ON job (state, kind, id);",
    // 3: HEIF files whose metadata sits after the image data are read through their `meta` box
    // now (crate::heif): read again the ones that got no camera date
    "INSERT INTO job (kind, asset_id)
        SELECT 'meta', id FROM asset
        WHERE (taken_src IS NULL OR taken_src != 'exif')
          AND (lower(rel_path) LIKE '%.heic' OR lower(rel_path) LIKE '%.heif' OR lower(rel_path) LIKE '%.hif' OR lower(rel_path) LIKE '%.avif')
        ON CONFLICT (asset_id, kind) DO UPDATE SET state = 'queued', attempts = 0, not_before = 0;",
    // 4: thumbnails and previews (M1b, crate::thumb): their sizes, the thumbhash, the recipe of
    // the cached files, why they could not be made; every hashed asset gets a `thumb` job
    "ALTER TABLE asset ADD COLUMN thumbhash BLOB;
    ALTER TABLE asset ADD COLUMN thumb_w INTEGER;
    ALTER TABLE asset ADD COLUMN thumb_h INTEGER;
    ALTER TABLE asset ADD COLUMN preview_w INTEGER;
    ALTER TABLE asset ADD COLUMN preview_h INTEGER;
    ALTER TABLE asset ADD COLUMN thumb_rev INTEGER;
    ALTER TABLE asset ADD COLUMN thumb_error TEXT;
    INSERT INTO job (kind, asset_id)
        SELECT 'thumb', id FROM asset WHERE hash_b3 IS NOT NULL
        ON CONFLICT (asset_id, kind) DO UPDATE SET state = 'queued', attempts = 0, not_before = 0;",
    // 5: folders to walk again (M1c, crate::dirty): what rynasd reports changed, kept across
    // idle exits; `seq` tells a request that came during the walk from the one walked. A
    // library was walked only once before, so every library walked is walked again once.
    "CREATE TABLE dirty (
        library_id INTEGER NOT NULL REFERENCES library(id) ON DELETE CASCADE,
        -- relative folder, '' for the whole library
        rel_dir TEXT NOT NULL,
        seq INTEGER NOT NULL,
        not_before INTEGER NOT NULL DEFAULT 0,
        PRIMARY KEY (library_id, rel_dir)
    ) WITHOUT ROWID;
    CREATE INDEX asset_inode ON asset (library_id, dev, ino);
    INSERT INTO dirty (library_id, rel_dir, seq) SELECT id, '', 1 FROM library WHERE scanned_root IS NOT NULL;",
    // 6: MP4 / QuickTime boxes read by hand when the metadata library refuses a brand
    // (crate::mp4): read again the videos that got no duration or size
    "INSERT INTO job (kind, asset_id)
        SELECT 'meta', id FROM asset WHERE kind = 'video' AND (duration_ms IS NULL OR width IS NULL)
        ON CONFLICT (asset_id, kind) DO UPDATE SET state = 'queued', attempts = 0, not_before = 0;",
    // 7: fragmented MP4 files give their length in `mvex/mehd` (crate::mp4): read again the
    // videos still without a duration
    "INSERT INTO job (kind, asset_id)
        SELECT 'meta', id FROM asset WHERE kind = 'video' AND duration_ms IS NULL
        ON CONFLICT (asset_id, kind) DO UPDATE SET state = 'queued', attempts = 0, not_before = 0;",
    // 8: a picture without a size in its metadata takes the one of its header
    // (crate::meta::read): read again the pictures without one
    "INSERT INTO job (kind, asset_id)
        SELECT 'meta', id FROM asset WHERE kind <> 'video' AND (width IS NULL OR height IS NULL)
        ON CONFLICT (asset_id, kind) DO UPDATE SET state = 'queued', attempts = 0, not_before = 0;",
    // 9: each user's own marks (M2, crate::marks): favorites and the archive are per user, so
    // two readers of a shared library keep theirs apart; a row exists only while one is set
    "CREATE TABLE mark (
        user TEXT NOT NULL,
        asset_id INTEGER NOT NULL REFERENCES asset(id) ON DELETE CASCADE,
        favorite INTEGER NOT NULL DEFAULT 0,
        archived INTEGER NOT NULL DEFAULT 0,
        PRIMARY KEY (user, asset_id)
    ) WITHOUT ROWID;
    CREATE INDEX mark_asset ON mark (asset_id);",
    // 10: motion photos with their clip inside the picture (crate::motion): where it is; the
    // pictures that may hold one are read again (their first 256 KiB and their trailer); stack
    // members found by their stack (marks, downloads, deletions, the info panel)
    "CREATE INDEX asset_stack ON asset (stack_id) WHERE stack_id IS NOT NULL;
    ALTER TABLE asset ADD COLUMN motion_offset INTEGER;
    ALTER TABLE asset ADD COLUMN motion_length INTEGER;
    INSERT INTO job (kind, asset_id)
        SELECT 'meta', id FROM asset WHERE mime IN ('image/jpeg', 'image/heic', 'image/heif')
        ON CONFLICT (asset_id, kind) DO UPDATE SET state = 'queued', attempts = 0, not_before = 0;",
    // 11: pictures known by their content (a HEIC exported as .jpg, crate::meta::sniff), damaged
    // JPEGs drawn by ffmpeg, videos whose color description says "reserved" (crate::thumb):
    // the items without renditions are read again
    "INSERT INTO job (kind, asset_id)
        SELECT 'meta', id FROM asset WHERE thumb_error IS NOT NULL
        ON CONFLICT (asset_id, kind) DO UPDATE SET state = 'queued', attempts = 0, not_before = 0;
    INSERT INTO job (kind, asset_id)
        SELECT 'thumb', id FROM asset WHERE thumb_error IS NOT NULL AND hash_b3 IS NOT NULL
        ON CONFLICT (asset_id, kind) DO UPDATE SET state = 'queued', attempts = 0, not_before = 0;",
    // 12: albums (M3, crate::albums): each user's own, manual (a list of stack tops), smart (a
    // saved search) or from a folder (a live view of it); search (crate::search) on an FTS5
    // index of the paths, cameras and lenses, kept by triggers
    "CREATE TABLE album (
        id INTEGER PRIMARY KEY,
        owner TEXT NOT NULL,
        name TEXT NOT NULL,
        kind TEXT NOT NULL CHECK (kind IN ('manual', 'smart', 'folder')),
        query TEXT,
        library_id INTEGER REFERENCES library(id) ON DELETE CASCADE,
        path TEXT,
        cover INTEGER REFERENCES asset(id) ON DELETE SET NULL,
        created INTEGER NOT NULL,
        updated INTEGER NOT NULL
    );
    CREATE INDEX album_owner ON album (owner);
    CREATE TABLE album_asset (
        album_id INTEGER NOT NULL REFERENCES album(id) ON DELETE CASCADE,
        asset_id INTEGER NOT NULL REFERENCES asset(id) ON DELETE CASCADE,
        added INTEGER NOT NULL,
        PRIMARY KEY (album_id, asset_id)
    ) WITHOUT ROWID;
    CREATE INDEX album_asset_asset ON album_asset (asset_id);
    CREATE VIRTUAL TABLE asset_fts USING fts5(path, camera, lens, tokenize = 'unicode61 remove_diacritics 2');
    INSERT INTO asset_fts (rowid, path, camera, lens)
        SELECT id, rel_path, trim(COALESCE(camera_make, '') || ' ' || COALESCE(camera_model, '')), COALESCE(lens, '') FROM asset;
    CREATE TRIGGER asset_fts_insert AFTER INSERT ON asset BEGIN
        INSERT INTO asset_fts (rowid, path, camera, lens)
            VALUES (new.id, new.rel_path, trim(COALESCE(new.camera_make, '') || ' ' || COALESCE(new.camera_model, '')), COALESCE(new.lens, ''));
    END;
    CREATE TRIGGER asset_fts_update AFTER UPDATE OF rel_path, camera_make, camera_model, lens ON asset BEGIN
        DELETE FROM asset_fts WHERE rowid = old.id;
        INSERT INTO asset_fts (rowid, path, camera, lens)
            VALUES (new.id, new.rel_path, trim(COALESCE(new.camera_make, '') || ' ' || COALESCE(new.camera_model, '')), COALESCE(new.lens, ''));
    END;
    CREATE TRIGGER asset_fts_delete AFTER DELETE ON asset BEGIN
        DELETE FROM asset_fts WHERE rowid = old.id;
    END;",
    // 13: edits (M3, crate::edits): rating and description of a stack top, date and place of
    // every member, shared by who reads the library and made by who writes it; a trigger puts
    // the edited date and place back whenever the metadata are read again. The rating and the
    // description the file itself carries (XMP, crate::xmp) go in `asset`; an edit wins over
    // them (rating 0 and "" are edits too). The search index gets the descriptions (column
    // `text`). The photos are read again for their XMP.
    "ALTER TABLE asset ADD COLUMN rating INTEGER;
    ALTER TABLE asset ADD COLUMN description TEXT;
    CREATE TABLE asset_edit (
        asset_id INTEGER PRIMARY KEY REFERENCES asset(id) ON DELETE CASCADE,
        rating INTEGER CHECK (rating BETWEEN 0 AND 5),
        description TEXT,
        taken_utc INTEGER,
        taken_tz INTEGER,
        place INTEGER NOT NULL DEFAULT 0,
        lat REAL,
        lon REAL,
        by_user TEXT NOT NULL,
        updated INTEGER NOT NULL
    );
    CREATE TRIGGER asset_edit_keep AFTER UPDATE OF taken_at_utc, taken_tz, taken_src, lat, lon ON asset
    WHEN EXISTS (SELECT 1 FROM asset_edit e WHERE e.asset_id = new.id AND (e.taken_utc IS NOT NULL OR e.place = 1))
    BEGIN
        UPDATE asset SET
            taken_at_utc = COALESCE((SELECT taken_utc FROM asset_edit WHERE asset_id = new.id), new.taken_at_utc),
            taken_tz = CASE WHEN (SELECT taken_utc FROM asset_edit WHERE asset_id = new.id) IS NOT NULL
                THEN (SELECT taken_tz FROM asset_edit WHERE asset_id = new.id) ELSE new.taken_tz END,
            taken_src = CASE WHEN (SELECT taken_utc FROM asset_edit WHERE asset_id = new.id) IS NOT NULL
                THEN 'edit' ELSE new.taken_src END,
            lat = CASE WHEN (SELECT place FROM asset_edit WHERE asset_id = new.id) = 1
                THEN (SELECT lat FROM asset_edit WHERE asset_id = new.id) ELSE new.lat END,
            lon = CASE WHEN (SELECT place FROM asset_edit WHERE asset_id = new.id) = 1
                THEN (SELECT lon FROM asset_edit WHERE asset_id = new.id) ELSE new.lon END
        WHERE id = new.id;
    END;
    ALTER TABLE asset ADD COLUMN place_city TEXT;
    ALTER TABLE asset ADD COLUMN place_admin TEXT;
    ALTER TABLE asset ADD COLUMN place_cc TEXT;
    ALTER TABLE asset ADD COLUMN place_country TEXT;
    ALTER TABLE asset ADD COLUMN place_local TEXT;
    CREATE INDEX asset_place ON asset (place_cc, place_city) WHERE place_city IS NOT NULL;
    DROP TRIGGER asset_fts_insert;
    DROP TRIGGER asset_fts_update;
    DROP TRIGGER asset_fts_delete;
    DROP TABLE asset_fts;
    CREATE VIRTUAL TABLE asset_fts USING fts5(path, camera, lens, text, place, tokenize = 'unicode61 remove_diacritics 2');
    CREATE VIEW asset_fts_src AS
        SELECT a.id, a.rel_path AS path,
            trim(COALESCE(a.camera_make, '') || ' ' || COALESCE(a.camera_model, '')) AS camera,
            COALESCE(a.lens, '') AS lens,
            COALESCE(e.description, a.description, '') AS text,
            trim(COALESCE(a.place_city, '') || ' ' || COALESCE(a.place_admin, '') || ' ' || COALESCE(a.place_country, '') || ' '
                || replace(replace(COALESCE(a.place_local, ''), char(9), ' '), char(10), ' ')) AS place
        FROM asset a LEFT JOIN asset_edit e ON e.asset_id = a.id;
    INSERT INTO asset_fts (rowid, path, camera, lens, text, place) SELECT id, path, camera, lens, text, place FROM asset_fts_src;
    CREATE TRIGGER asset_fts_insert AFTER INSERT ON asset BEGIN
        INSERT INTO asset_fts (rowid, path, camera, lens, text, place) SELECT id, path, camera, lens, text, place FROM asset_fts_src WHERE id = new.id;
    END;
    CREATE TRIGGER asset_fts_update AFTER UPDATE OF rel_path, camera_make, camera_model, lens, description, place_city, place_admin, place_country, place_local ON asset BEGIN
        DELETE FROM asset_fts WHERE rowid = old.id;
        INSERT INTO asset_fts (rowid, path, camera, lens, text, place) SELECT id, path, camera, lens, text, place FROM asset_fts_src WHERE id = new.id;
    END;
    CREATE TRIGGER asset_fts_delete AFTER DELETE ON asset BEGIN
        DELETE FROM asset_fts WHERE rowid = old.id;
    END;
    CREATE TRIGGER asset_fts_text AFTER UPDATE OF description ON asset_edit BEGIN
        DELETE FROM asset_fts WHERE rowid = new.asset_id;
        INSERT INTO asset_fts (rowid, path, camera, lens, text, place) SELECT id, path, camera, lens, text, place FROM asset_fts_src WHERE id = new.asset_id;
    END;
    CREATE TRIGGER asset_fts_text_new AFTER INSERT ON asset_edit WHEN new.description IS NOT NULL BEGIN
        DELETE FROM asset_fts WHERE rowid = new.asset_id;
        INSERT INTO asset_fts (rowid, path, camera, lens, text, place) SELECT id, path, camera, lens, text, place FROM asset_fts_src WHERE id = new.asset_id;
    END;
    CREATE TRIGGER asset_fts_text_gone AFTER DELETE ON asset_edit WHEN old.description IS NOT NULL BEGIN
        DELETE FROM asset_fts WHERE rowid = old.asset_id;
        INSERT INTO asset_fts (rowid, path, camera, lens, text, place) SELECT id, path, camera, lens, text, place FROM asset_fts_src WHERE id = old.asset_id;
    END;
    INSERT INTO job (kind, asset_id)
        SELECT 'meta', id FROM asset WHERE kind <> 'video'
        ON CONFLICT (asset_id, kind) DO UPDATE SET state = 'queued', attempts = 0, not_before = 0;",
    // 14: shared albums (M4, crate::albums): members with a role (viewer, contributor, editor);
    // each item remembers who put it in (its owner before), and members see it while that user
    // still reads it
    "CREATE TABLE album_member (
        album_id INTEGER NOT NULL REFERENCES album(id) ON DELETE CASCADE,
        user TEXT NOT NULL,
        role TEXT NOT NULL CHECK (role IN ('viewer', 'contributor', 'editor')),
        PRIMARY KEY (album_id, user)
    ) WITHOUT ROWID;
    CREATE INDEX album_member_user ON album_member (user);
    ALTER TABLE album_asset ADD COLUMN added_by TEXT;
    UPDATE album_asset SET added_by = (SELECT owner FROM album WHERE album.id = album_asset.album_id);",
    // 15: public links (M4, crate::share): an album shown to whoever has the link, with what its
    // owner reads now; a password (argon2), an end, downloads and the location are the link's
    "CREATE TABLE share_link (
        key TEXT PRIMARY KEY,
        album_id INTEGER NOT NULL REFERENCES album(id) ON DELETE CASCADE,
        created INTEGER NOT NULL,
        expires INTEGER,
        pass_hash TEXT,
        allow_download INTEGER NOT NULL DEFAULT 1,
        show_location INTEGER NOT NULL DEFAULT 0
    ) WITHOUT ROWID;
    CREATE INDEX share_link_album ON share_link (album_id);",
    // 16: faces (M5, crate::faces, crate::people): the faces of a picture by its content (the
    // same photo in two libraries is looked at once), each with its description; people are
    // groups of faces, named by each user for themselves (person_name); face_scan says which
    // pictures were looked at with which models
    "CREATE TABLE person (
        id INTEGER PRIMARY KEY,
        centroid BLOB NOT NULL,
        faces INTEGER NOT NULL DEFAULT 0,
        created INTEGER NOT NULL
    );
    CREATE TABLE face (
        id INTEGER PRIMARY KEY,
        hash BLOB NOT NULL,
        x REAL NOT NULL,
        y REAL NOT NULL,
        w REAL NOT NULL,
        h REAL NOT NULL,
        score REAL NOT NULL,
        embedding BLOB NOT NULL,
        person_id INTEGER REFERENCES person(id) ON DELETE SET NULL
    );
    CREATE INDEX face_hash ON face (hash);
    CREATE INDEX face_person ON face (person_id);
    CREATE TABLE face_scan (
        hash BLOB PRIMARY KEY,
        rev INTEGER NOT NULL,
        faces INTEGER NOT NULL DEFAULT 0,
        error TEXT
    ) WITHOUT ROWID;
    CREATE TABLE person_name (
        person_id INTEGER NOT NULL REFERENCES person(id) ON DELETE CASCADE,
        user TEXT NOT NULL,
        name TEXT NOT NULL DEFAULT '',
        hidden INTEGER NOT NULL DEFAULT 0,
        PRIMARY KEY (person_id, user)
    ) WITHOUT ROWID;",
    // a face placed by hand (moved, "not this person"): the grouping leaves it where it is
    "ALTER TABLE face ADD COLUMN manual INTEGER NOT NULL DEFAULT 0;",
    // 18: the Trash (crate::trash): photos deleted from Photos into their shared folder's
    // recycle bin, with what to give back when they return (albums, marks, edits)
    "CREATE TABLE trash (
        id INTEGER PRIMARY KEY,
        library_id INTEGER NOT NULL REFERENCES library(id) ON DELETE CASCADE,
        rel_path TEXT NOT NULL,
        hash BLOB,
        kind TEXT NOT NULL,
        taken INTEGER,
        width INTEGER,
        height INTEGER,
        files TEXT NOT NULL,
        keep TEXT NOT NULL,
        by_user TEXT NOT NULL,
        deleted INTEGER NOT NULL,
        restoring INTEGER NOT NULL DEFAULT 0
    );
    CREATE INDEX trash_library ON trash (library_id, deleted);",
    // 19: a photo turned in Photos (crate::edits, AssetEdit::turn): quarter turns clockwise
    // over what its file says; the renditions are served turned (crate::thumb::turned)
    "ALTER TABLE asset ADD COLUMN turn INTEGER NOT NULL DEFAULT 0;",
    // 20: photos put back from the Trash returned to their albums without who had added them,
    // so no album showed them: the album's owner; and the stacks are computed again once, to
    // hand the albums and edits of their members to their tops (crate::stacks::recompute)
    "UPDATE album_asset SET added_by = (SELECT owner FROM album WHERE album.id = album_asset.album_id) WHERE added_by IS NULL;
    UPDATE library SET stacks_dirty = 1;",
    // 21: a scanned photo keeps its date before 1990, which was taken for a clock never set
    // (crate::meta). Which photos those are does not show here (a scan often has the date it was
    // digitized too, used instead), so all are read again, their headers only. And a date that is
    // an instant without a zone gets the NAS's zone at that instant: the videos at once, without
    // opening them, the photos as they are read
    "UPDATE asset SET taken_tz = (CAST(strftime('%s', taken_at_utc, 'unixepoch', 'localtime') AS INTEGER) - taken_at_utc) / 60
        WHERE kind = 'video' AND taken_at_utc IS NOT NULL
          AND ((taken_tz IS NULL AND (taken_src IN ('track', 'mtime') OR (taken_src = 'name' AND taken_at_utc = mtime)))
               OR (taken_tz = 0 AND taken_src = 'name'));
    INSERT INTO job (kind, asset_id)
        SELECT 'meta', id FROM asset WHERE kind <> 'video' AND COALESCE(taken_src, '') <> 'edit'
        ON CONFLICT (asset_id, kind) DO UPDATE SET state = 'queued', attempts = 0, not_before = 0;",
];

/// The schema version this build writes.
pub const SCHEMA: u32 = MIGRATIONS.len() as u32;

/// Opens (creating it if needed) and migrates the index at `path`.
pub fn open(path: &Path) -> Result<Connection, String> {
    let c = Connection::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
    setup(&c).map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(c)
}

/// The most [`warm`] asks for: the indexes of very large libraries are read as they are needed.
const WARM_MAX: i64 = 64 << 20;

/// Asks the kernel for the whole index at once, before it is opened: the timeline reads every
/// row, and page by page from a hard disk that took seconds. Call it before any connection to
/// `path` is open in this process (closing the file drops SQLite's locks on it).
pub fn warm(path: &Path) {
    use std::os::fd::AsRawFd;
    if let Ok(f) = std::fs::File::open(path) {
        // SAFETY: a valid descriptor; the call only gives advice
        unsafe { libc::posix_fadvise(f.as_raw_fd(), 0, WARM_MAX, libc::POSIX_FADV_WILLNEED) };
    }
}

/// Leaves the index quick to read at the next start, as the daemon leaves: the journal goes
/// into it, and on btrfs its pieces are joined (every page written goes to a new place: an
/// index of 15 MB in 2700 pieces took 6 s to read from a hard disk). Best effort.
pub fn tidy(c: &Connection, path: &Path) {
    let _ = c.busy_timeout(std::time::Duration::from_secs(1));
    if let Err(e) = c.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(())) {
        tracing::warn!("index: checkpoint: {e}");
    }
    if let Err(e) = defragment(path) {
        // not btrfs: nothing to join
        if e.raw_os_error() != Some(libc::ENOTTY) && e.raw_os_error() != Some(libc::EOPNOTSUPP) {
            tracing::warn!("index: defragmentation: {e}");
        }
    }
}

/// `BTRFS_IOC_DEFRAG_RANGE` on the whole file: only pieces below 1 MiB are written again.
fn defragment(path: &Path) -> std::io::Result<()> {
    use std::os::fd::AsRawFd;
    /// `struct btrfs_ioctl_defrag_range_args`
    #[repr(C)]
    struct Range {
        start: u64,
        len: u64,
        flags: u64,
        extent_thresh: u32,
        compress_type: u32,
        unused: [u32; 4],
    }
    // _IOW(0x94, 16, struct btrfs_ioctl_defrag_range_args)
    const DEFRAG_RANGE: u32 = 0x4030_9410;
    let f = std::fs::File::options().read(true).write(true).open(path)?;
    let r = Range { start: 0, len: u64::MAX, flags: 0, extent_thresh: 1 << 20, compress_type: 0, unused: [0; 4] };
    // SAFETY: a valid descriptor and a struct of the size the request names, only read
    let rc = unsafe { libc::ioctl(f.as_raw_fd(), DEFRAG_RANGE as _, &r) };
    let e = std::io::Error::last_os_error();
    // left open: closing it would drop the locks SQLite holds on the file in this process,
    // which is about to end
    std::mem::forget(f);
    // a positive value is not an error
    if rc < 0 { Err(e) } else { Ok(()) }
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
    if at == SCHEMA {
        return Ok(());
    }
    // foreign keys off while tables are rebuilt (a dropped table would take its rows'
    // children with it), checked before each commit; the pragma is a no-op inside a transaction
    c.execute_batch("PRAGMA foreign_keys = OFF").map_err(|e| e.to_string())?;
    let r = (|| {
        for (i, step) in MIGRATIONS.iter().enumerate().skip(at as usize) {
            let v = i + 1;
            let step = step.trim_end().trim_end_matches(';');
            let fail = |e: String| {
                let _ = c.execute_batch("ROLLBACK");
                format!("migration {v}: {e}")
            };
            c.execute_batch(&format!("BEGIN; {step};")).map_err(|e| fail(e.to_string()))?;
            let broken: i64 =
                c.query_row("SELECT COUNT(*) FROM pragma_foreign_key_check", [], |r| r.get(0)).map_err(|e| fail(e.to_string()))?;
            if broken > 0 {
                return Err(fail(format!("{broken} broken references")));
            }
            c.execute_batch(&format!("PRAGMA user_version = {v}; COMMIT;")).map_err(|e| fail(e.to_string()))?;
            tracing::info!("index schema {v}");
        }
        Ok(())
    })();
    c.execute_batch("PRAGMA foreign_keys = ON").map_err(|e| e.to_string())?;
    r
}

/// The schema version of an open index.
pub fn schema(c: &Connection) -> Result<u32, String> {
    c.query_row("PRAGMA user_version", [], |r| r.get(0)).map_err(|e| e.to_string())
}

/// The libraries `user` can see (a reader in rynasd's list, personal and shared alike),
/// with their asset counts.
pub fn libraries(c: &Connection, user: &str) -> Result<Vec<Library>, String> {
    let mut st = c
        .prepare_cached(
            "SELECT l.id, l.kind, l.name, l.state, (SELECT COUNT(*) FROM asset a WHERE a.library_id = l.id), r.write
             FROM library_reader r JOIN library l ON l.id = r.library_id WHERE r.user = ?1 ORDER BY l.id",
        )
        .map_err(|e| e.to_string())?;
    let rows = st
        .query_map(params![user], |r| {
            let kind = match r.get::<_, String>(1)?.as_str() {
                "shared" => LibraryKind::Shared,
                _ => LibraryKind::Personal,
            };
            let name: String = r.get(2)?;
            Ok(Library {
                id: r.get::<_, i64>(0)? as u64,
                path: if kind == LibraryKind::Personal { "/home/Photos".into() } else { format!("/{name}") },
                writable: r.get::<_, i64>(5)? != 0,
                kind,
                name,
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

/// Work left (queued or running jobs) in the libraries `user` can see.
pub fn queued(c: &Connection, user: &str) -> Result<u64, String> {
    c.prepare_cached(
        "SELECT COUNT(*) FROM job j JOIN asset a ON a.id = j.asset_id
         WHERE j.state != 'failed' AND a.library_id IN (SELECT library_id FROM library_reader WHERE user = ?1)",
    )
    .and_then(|mut st| st.query_row(params![user], |r| r.get::<_, i64>(0)))
    .map(|n| n as u64)
    .map_err(|e| e.to_string())
}

/// A value of the `meta` table.
pub fn meta_get(c: &Connection, key: &str) -> Result<Option<String>, String> {
    use rusqlite::OptionalExtension;
    c.query_row("SELECT value FROM meta WHERE key = ?1", params![key], |r| r.get(0)).optional().map_err(|e| e.to_string())
}

/// Sets a value of the `meta` table.
pub fn meta_set(c: &Connection, key: &str, value: &str) -> Result<(), String> {
    c.execute("INSERT INTO meta (key, value) VALUES (?1, ?2) ON CONFLICT (key) DO UPDATE SET value = excluded.value", params![key, value])
        .map(drop)
        .map_err(|e| e.to_string())
}

/// Adds a personal library read by its owner (tests; the daemon makes them from rynasd's list).
#[cfg(test)]
pub fn add_personal(c: &Connection, user: &str, root: &str) -> Result<u64, String> {
    c.execute(
        "INSERT INTO library (key, kind, name, root) VALUES ('personal:' || ?1, 'personal', ?1, ?2)",
        params![user, root],
    )
    .map_err(|e| e.to_string())?;
    let id = c.last_insert_rowid();
    c.execute("INSERT INTO library_reader (library_id, user, write) VALUES (?1, ?2, 1)", params![id, user]).map_err(|e| e.to_string())?;
    Ok(id as u64)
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

    #[test]
    fn migration_2_keeps_schema_1_data() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("index.db");
        {
            let c = Connection::open(&p).unwrap();
            c.execute_batch(&format!("PRAGMA foreign_keys = ON; BEGIN; {}; PRAGMA user_version = 1; COMMIT;", MIGRATIONS[0].trim_end().trim_end_matches(';')))
                .unwrap();
            c.execute("INSERT INTO library (id, kind, name, root) VALUES (7, 'personal', 'alice', '/home/alice/Photos')", []).unwrap();
            c.execute(
                "INSERT INTO asset (id, library_id, rel_path, dev, ino, size, mtime, kind) VALUES (3, 7, 'a.jpg', 1, 2, 3, 4, 'photo')",
                [],
            )
            .unwrap();
            c.execute("INSERT INTO job (kind, asset_id) VALUES ('meta', 3), ('meta', 3)", []).unwrap();
        }
        let c = open(&p).unwrap();
        assert_eq!(schema(&c).unwrap(), SCHEMA);
        // the asset survived the rebuild of its library, and still cascades
        let n: i64 = c.query_row("SELECT COUNT(*) FROM asset WHERE library_id = 7", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 1);
        let (key, root): (Option<String>, Option<String>) = c.query_row("SELECT key, root FROM library WHERE id = 7", [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!((key, root.as_deref()), (None, Some("/home/alice/Photos")));
        // the owner reads it; duplicate jobs were folded
        let mine = libraries(&c, "alice").unwrap();
        assert_eq!((mine.len(), mine[0].assets), (1, 1));
        let jobs: i64 = c.query_row("SELECT COUNT(*) FROM job", [], |r| r.get(0)).unwrap();
        assert_eq!(jobs, 1);
        assert_eq!(queued(&c, "alice").unwrap(), 1);
        assert_eq!(queued(&c, "bob").unwrap(), 0);
        // root may be missing now, twice
        c.execute("INSERT INTO library (key, kind, name) VALUES ('shared:a', 'shared', 'a'), ('shared:b', 'shared', 'b')", []).unwrap();
        let fk: i64 = c.query_row("PRAGMA foreign_keys", [], |r| r.get(0)).unwrap();
        assert_eq!(fk, 1);
        c.execute("DELETE FROM library WHERE id = 7", []).unwrap();
        let n: i64 = c.query_row("SELECT COUNT(*) FROM asset", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 0);
        let n: i64 = c.query_row("SELECT COUNT(*) FROM library_reader", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 0);
        meta_set(&c, "k", "1").unwrap();
        meta_set(&c, "k", "2").unwrap();
        assert_eq!(meta_get(&c, "k").unwrap().as_deref(), Some("2"));
        assert_eq!(meta_get(&c, "none").unwrap(), None);
    }

    #[test]
    fn migration_4_queues_thumbs_of_hashed_assets() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("index.db");
        {
            let c = Connection::open(&p).unwrap();
            // as migrate() runs them: foreign keys off while tables are rebuilt
            c.execute_batch("PRAGMA foreign_keys = OFF").unwrap();
            for (i, step) in MIGRATIONS[..3].iter().enumerate() {
                c.execute_batch(&format!("BEGIN; {}; PRAGMA user_version = {}; COMMIT;", step.trim_end().trim_end_matches(';'), i + 1)).unwrap();
            }
            add_personal(&c, "alice", "/home/alice/Photos").unwrap();
            c.execute(
                "INSERT INTO asset (id, library_id, rel_path, dev, ino, size, mtime, kind, hash_b3)
                 VALUES (1, 1, 'a.jpg', 1, 1, 1, 1, 'photo', x'00'), (2, 1, 'b.jpg', 1, 2, 1, 1, 'photo', NULL),
                        (3, 1, 'c.mp4', 1, 3, 1, 1, 'video', x'01')",
                [],
            )
            .unwrap();
            // a thumb job left failed by hand: queued again
            c.execute("INSERT INTO job (kind, asset_id, state, attempts) VALUES ('thumb', 3, 'failed', 3)", []).unwrap();
        }
        let c = open(&p).unwrap();
        assert_eq!(schema(&c).unwrap(), SCHEMA);
        let queued: Vec<i64> = c
            .prepare("SELECT asset_id FROM job WHERE kind = 'thumb' AND state = 'queued' AND attempts = 0 ORDER BY asset_id")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(queued, [1, 3]);
        let (rev, err): (Option<i64>, Option<String>) = c.query_row("SELECT thumb_rev, thumb_error FROM asset WHERE id = 1", [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!((rev, err), (None, None));
    }

    #[test]
    fn migration_20_gives_restored_photos_back_to_their_albums() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("index.db");
        {
            let c = Connection::open(&p).unwrap();
            c.execute_batch("PRAGMA foreign_keys = OFF").unwrap();
            for (i, step) in MIGRATIONS[..19].iter().enumerate() {
                c.execute_batch(&format!("BEGIN; {}; PRAGMA user_version = {}; COMMIT;", step.trim_end().trim_end_matches(';'), i + 1)).unwrap();
            }
            add_personal(&c, "alice", "/a").unwrap();
            c.execute_batch(
                "INSERT INTO asset (id, library_id, rel_path, dev, ino, size, mtime, kind, taken_at_utc) VALUES (1, 1, 'a.jpg', 1, 1, 1, 1, 'photo', 5);
                 INSERT INTO album (id, owner, name, kind, created, updated) VALUES (3, 'alice', 'Mare', 'manual', 0, 0);
                 INSERT INTO album_asset (album_id, asset_id, added) VALUES (3, 1, 0);",
            )
            .unwrap();
            assert_eq!(crate::albums::list(&c, "alice").unwrap().albums[0].items, 0);
        }
        let c = open(&p).unwrap();
        assert_eq!(crate::albums::list(&c, "alice").unwrap().albums[0].items, 1);
        assert_eq!(c.query_row("SELECT stacks_dirty FROM library", [], |r| r.get::<_, i64>(0)).unwrap(), 1);
    }

    #[test]
    fn migration_21_gives_videos_the_nas_zone_and_reads_photos_again() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("index.db");
        // a summer and a winter evening
        let (summer, winter) = (1_720_999_800i64, 1_705_275_000i64);
        {
            let c = Connection::open(&p).unwrap();
            c.execute_batch("PRAGMA foreign_keys = OFF").unwrap();
            for (i, step) in MIGRATIONS[..20].iter().enumerate() {
                c.execute_batch(&format!("BEGIN; {}; PRAGMA user_version = {}; COMMIT;", step.trim_end().trim_end_matches(';'), i + 1)).unwrap();
            }
            add_personal(&c, "alice", "/a").unwrap();
            c.execute_batch(&format!(
                "INSERT INTO asset (id, library_id, rel_path, dev, ino, size, mtime, kind, taken_at_utc, taken_tz, taken_src) VALUES
                   (1, 1, 'a.mp4', 1, 1, 1, 1, 'video', {summer}, NULL, 'track'),
                   (2, 1, 'b.mp4', 1, 2, 1, 1, 'video', {winter}, NULL, 'mtime'),
                   (3, 1, 'PXL_1.mp4', 1, 3, 1, 1, 'video', {winter}, 0, 'name'),
                   (4, 1, 'VID_1.mp4', 1, 4, 1, 1, 'video', {winter}, NULL, 'name'),
                   (5, 1, 'c.mov', 1, 5, 1, 1, 'video', {summer}, -240, 'track'),
                   (6, 1, 'd.mp4', 1, 6, 1, 1, 'video', {summer}, NULL, 'edit'),
                   (7, 1, 'e.jpg', 1, 7, 1, 1, 'photo', {summer}, NULL, 'exif'),
                   (8, 1, 'f.jpg', 1, 8, 1, 1, 'photo', {summer}, NULL, 'edit');"
            ))
            .unwrap();
        }
        let c = open(&p).unwrap();
        assert_eq!(schema(&c).unwrap(), SCHEMA);
        let tz = |id: i64| c.query_row("SELECT taken_tz FROM asset WHERE id = ?1", [id], |r| r.get::<_, Option<i32>>(0)).unwrap();
        // the same offsets the metadata stage gives, whatever the zone of this machine
        assert_eq!(tz(1), crate::meta::nas_offset(summer));
        assert_eq!(tz(2), crate::meta::nas_offset(winter));
        assert_eq!(tz(3), crate::meta::nas_offset(winter));
        // a name's wall clock, the file's own zone and a date set by hand stay
        assert_eq!((tz(4), tz(5), tz(6)), (None, Some(-240), None));
        let read: Vec<i64> = c
            .prepare("SELECT asset_id FROM job WHERE kind = 'meta' AND state = 'queued' ORDER BY asset_id")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(read, [7]);
    }

    #[test]
    fn migration_5_walks_again_the_libraries_walked() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("index.db");
        {
            let c = Connection::open(&p).unwrap();
            c.execute_batch("PRAGMA foreign_keys = OFF").unwrap();
            for (i, step) in MIGRATIONS[..4].iter().enumerate() {
                c.execute_batch(&format!("BEGIN; {}; PRAGMA user_version = {}; COMMIT;", step.trim_end().trim_end_matches(';'), i + 1)).unwrap();
            }
            add_personal(&c, "alice", "/a").unwrap();
            add_personal(&c, "bob", "/b").unwrap();
            c.execute("UPDATE library SET scanned_root = root WHERE name = 'alice'", []).unwrap();
        }
        let c = open(&p).unwrap();
        assert_eq!(schema(&c).unwrap(), SCHEMA);
        let rows: Vec<(String, String)> = c
            .prepare("SELECT l.name, d.rel_dir FROM dirty d JOIN library l ON l.id = d.library_id")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(rows, [("alice".to_string(), String::new())]);
        // the rows go with their library
        c.execute("DELETE FROM library WHERE name = 'alice'", []).unwrap();
        let n: i64 = c.query_row("SELECT COUNT(*) FROM dirty", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 0);
    }
}
