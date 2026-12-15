//! The index (`surv.db`, SQLite in WAL mode on the system volume;
//! `docs/surveillance/01-architecture.md` §4.1 and §7): cameras, their streams and settings,
//! recordings with their fragment index, events, locks and permissions. The schema grows by
//! [`MIGRATIONS`], one transaction each, tracked in `PRAGMA user_version`; an index written by a
//! newer plugin is refused rather than read wrong. Secrets are never here (rynasd seals them).
//!
//! Every setting has a global default (the one row of `setting_default`) that a camera
//! overrides where its `camera_setting` column is not NULL (D-SV-FLEX).

use std::path::Path;

use rusqlite::Connection;

/// The schema, step by step. Never edit a step that shipped: add one.
const MIGRATIONS: &[&str] = &[
    // 1: the base of docs/surveillance/01-architecture.md §4.1 and §7 (modes, schedules and
    // rules come with V5/V7 as their own steps)
    "CREATE TABLE camera (
        id INTEGER PRIMARY KEY,
        name TEXT NOT NULL,
        enabled INTEGER NOT NULL DEFAULT 0,
        vendor TEXT NOT NULL DEFAULT '',
        model TEXT NOT NULL DEFAULT '',
        firmware TEXT NOT NULL DEFAULT '',
        -- host and ports as the user typed them: the truth (§4.1)
        host TEXT NOT NULL,
        http_port INTEGER NOT NULL DEFAULT 80,
        https_port INTEGER,
        onvif_url TEXT,
        rtsp_port INTEGER,
        driver_events TEXT NOT NULL DEFAULT 'auto' CHECK (driver_events IN
            ('auto', 'isapi', 'onvif_pull', 'onvif_push', 'http_push', 'foscam_poll', 'nas_motion', 'none')),
        driver_ctl TEXT NOT NULL DEFAULT 'none' CHECK (driver_ctl IN ('onvif', 'isapi', 'foscam', 'none')),
        -- the camera's certificate pinned on first use (SHA-256, hex)
        tls_pin TEXT,
        clock_offset_ms INTEGER NOT NULL DEFAULT 0,
        state TEXT NOT NULL DEFAULT 'disabled' CHECK (state IN ('disabled', 'connecting', 'online', 'offline')),
        last_error TEXT
    );
    CREATE TABLE stream (
        id INTEGER PRIMARY KEY,
        camera_id INTEGER NOT NULL REFERENCES camera(id) ON DELETE CASCADE,
        role TEXT NOT NULL CHECK (role IN ('main', 'sub')),
        -- path and query only: the host and port stay the camera's (D-SV-CAMHOST)
        url_path TEXT NOT NULL,
        codec TEXT,
        width INTEGER,
        height INTEGER,
        fps REAL,
        gop_ms INTEGER,
        bitrate INTEGER,
        audio_codec TEXT,
        UNIQUE (camera_id, role)
    );
    -- the global defaults (one row, id 1): D-SV-PRE, D-SV-RETAIN, D-SV-AUDIO, D-SV-REC
    CREATE TABLE setting_default (
        id INTEGER PRIMARY KEY CHECK (id = 1),
        record_mode TEXT NOT NULL DEFAULT 'events' CHECK (record_mode IN ('events', 'continuous', 'off')),
        record_stream TEXT NOT NULL DEFAULT 'main' CHECK (record_stream IN ('main', 'sub')),
        pre_s INTEGER NOT NULL DEFAULT 5 CHECK (pre_s BETWEEN 0 AND 30),
        post_s INTEGER NOT NULL DEFAULT 5,
        quiet_timeout_s INTEGER NOT NULL DEFAULT 10,
        merge_gap_s INTEGER NOT NULL DEFAULT 10,
        max_clip_s INTEGER NOT NULL DEFAULT 600,
        keep_days INTEGER DEFAULT 30,
        quota_bytes INTEGER,
        audio INTEGER NOT NULL DEFAULT 0
    );
    INSERT INTO setting_default (id) VALUES (1);
    -- a camera's own values; NULL: the global default
    CREATE TABLE camera_setting (
        camera_id INTEGER PRIMARY KEY REFERENCES camera(id) ON DELETE CASCADE,
        record_mode TEXT CHECK (record_mode IN ('events', 'continuous', 'off')),
        record_stream TEXT CHECK (record_stream IN ('main', 'sub')),
        pre_s INTEGER CHECK (pre_s BETWEEN 0 AND 30),
        post_s INTEGER,
        quiet_timeout_s INTEGER,
        merge_gap_s INTEGER,
        max_clip_s INTEGER,
        keep_days INTEGER,
        quota_bytes INTEGER,
        audio INTEGER
    );
    CREATE TABLE sample_entry (
        id INTEGER PRIMARY KEY,
        codec TEXT NOT NULL,
        -- the decoder configuration record (avcC or hvcC)
        avcc_hvcc BLOB NOT NULL,
        width INTEGER NOT NULL,
        height INTEGER NOT NULL
    );
    CREATE TABLE event (
        id INTEGER PRIMARY KEY,
        camera_id INTEGER NOT NULL REFERENCES camera(id) ON DELETE CASCADE,
        kind TEXT NOT NULL,
        source TEXT NOT NULL,
        -- NAS receive time (D-SV-CLOCK)
        start_ms INTEGER NOT NULL,
        end_ms INTEGER,
        peak_state TEXT,
        snapshot TEXT,
        notified INTEGER NOT NULL DEFAULT 0,
        data_json TEXT
    );
    CREATE INDEX event_camera_start ON event (camera_id, start_ms);
    CREATE TABLE recording (
        id INTEGER PRIMARY KEY,
        camera_id INTEGER NOT NULL REFERENCES camera(id) ON DELETE CASCADE,
        stream_id INTEGER REFERENCES stream(id) ON DELETE SET NULL,
        -- relative to the recordings' subvolume
        file TEXT NOT NULL UNIQUE,
        -- Unix epoch in 90 kHz units, NAS clock
        start_90k INTEGER NOT NULL,
        end_90k INTEGER NOT NULL,
        bytes INTEGER NOT NULL DEFAULT 0,
        sample_entry_id INTEGER REFERENCES sample_entry(id),
        -- per fragment: byte offset, start, duration, key flag (varints)
        frag_index BLOB NOT NULL DEFAULT x'',
        event_id INTEGER REFERENCES event(id) ON DELETE SET NULL,
        locked INTEGER NOT NULL DEFAULT 0,
        gap_before INTEGER NOT NULL DEFAULT 0
    );
    CREATE INDEX recording_camera_start ON recording (camera_id, start_90k);
    -- per-day totals for the calendar (day: YYYY-MM-DD in the NAS's time zone)
    CREATE TABLE recording_day (
        camera_id INTEGER NOT NULL REFERENCES camera(id) ON DELETE CASCADE,
        day TEXT NOT NULL,
        recorded_s INTEGER NOT NULL DEFAULT 0,
        bytes INTEGER NOT NULL DEFAULT 0,
        events INTEGER NOT NULL DEFAULT 0,
        PRIMARY KEY (camera_id, day)
    ) WITHOUT ROWID;
    CREATE TABLE event_review (
        event_id INTEGER NOT NULL REFERENCES event(id) ON DELETE CASCADE,
        user TEXT NOT NULL,
        reviewed_ms INTEGER NOT NULL,
        PRIMARY KEY (event_id, user)
    ) WITHOUT ROWID;
    -- protected ranges: retention never deletes inside them
    CREATE TABLE lock (
        id INTEGER PRIMARY KEY,
        -- JSON array of camera ids, empty: every camera
        camera_ids TEXT NOT NULL DEFAULT '[]',
        from_ms INTEGER NOT NULL,
        to_ms INTEGER NOT NULL,
        note TEXT NOT NULL DEFAULT '',
        by_user TEXT NOT NULL,
        expires_ms INTEGER
    );
    -- per-camera rights (D-SV-PERM); camera_id NULL: every camera
    CREATE TABLE perm (
        id INTEGER PRIMARY KEY,
        camera_id INTEGER REFERENCES camera(id) ON DELETE CASCADE,
        principal_kind TEXT NOT NULL CHECK (principal_kind IN ('user', 'group')),
        principal TEXT NOT NULL,
        live INTEGER NOT NULL DEFAULT 0,
        playback INTEGER NOT NULL DEFAULT 0,
        export INTEGER NOT NULL DEFAULT 0,
        ptz INTEGER NOT NULL DEFAULT 0,
        alerts INTEGER NOT NULL DEFAULT 0,
        manage INTEGER NOT NULL DEFAULT 0
    );
    CREATE UNIQUE INDEX perm_one ON perm (ifnull(camera_id, 0), principal_kind, principal);
    CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL) WITHOUT ROWID;",
    // 2: V1 cameras (docs/surveillance/v1-work-packages.md, F): the ONVIF port and path as
    // typed, the event source the camera chose (NULL: the global default) and what its last
    // probe offered (JSON array of `EventSourceOffer`; `driver_events` stays the resolved
    // driver), the global event source and "quiet too long" threshold, and that threshold per
    // camera
    "ALTER TABLE camera ADD COLUMN onvif_port INTEGER;
    ALTER TABLE camera ADD COLUMN onvif_path TEXT;
    ALTER TABLE camera ADD COLUMN event_choice TEXT CHECK (event_choice IN
        ('auto', 'vendor_stream', 'onvif_pullpoint', 'push', 'polling', 'nas_motion', 'none'));
    ALTER TABLE camera ADD COLUMN event_offers TEXT NOT NULL DEFAULT '[]';
    ALTER TABLE setting_default ADD COLUMN event_source TEXT NOT NULL DEFAULT 'auto' CHECK (event_source IN
        ('auto', 'vendor_stream', 'onvif_pullpoint', 'push', 'polling', 'nas_motion', 'none'));
    ALTER TABLE setting_default ADD COLUMN quiet_warn_h INTEGER NOT NULL DEFAULT 0;
    ALTER TABLE camera_setting ADD COLUMN quiet_warn_h INTEGER;",
    // 3: camera ids are never reused (rynasd keeps sealed credentials by camera id: a new camera
    // must not inherit a deleted one's): the highest id ever given, kept by a trigger, the next
    // id taken above it (`camera::store::insert`); and `creds_revoked`, when (Unix ms, 0: never)
    // a camera's address last changed: a full delivery's credentials sealed before then were
    // given for the old address and are not kept (`api::internal`)
    "INSERT INTO meta (key, value) VALUES ('camera_id_max', (SELECT ifnull(max(id), 0) FROM camera));
    CREATE TRIGGER camera_id_max AFTER INSERT ON camera BEGIN
        UPDATE meta SET value = max(CAST(value AS INTEGER), NEW.id) WHERE key = 'camera_id_max';
    END;
    ALTER TABLE camera ADD COLUMN creds_revoked INTEGER NOT NULL DEFAULT 0;",
    // 4: V2 recording (docs/surveillance/v2-work-packages.md). An `event` row is a **clip**:
    // one recording window of a camera (merged camera events, a manual recording or a piece of
    // continuous recording); `start_ms`/`end_ms` stay the first trigger and the last trigger's
    // end, `rec_start_ms`/`rec_end_ms` the first and last recorded frame (NULL end: open).
    // `recording.open` is 1 from the file's creation until it is closed cleanly: at start the
    // plugin truncates such files to their last complete fragment (crash recovery).
    "ALTER TABLE event ADD COLUMN cause TEXT NOT NULL DEFAULT 'event' CHECK (cause IN ('event', 'manual', 'continuous', 'unknown'));
    ALTER TABLE event ADD COLUMN by_user TEXT;
    ALTER TABLE event ADD COLUMN triggers INTEGER NOT NULL DEFAULT 0;
    ALTER TABLE event ADD COLUMN kinds TEXT NOT NULL DEFAULT '[]';
    ALTER TABLE event ADD COLUMN rec_start_ms INTEGER;
    ALTER TABLE event ADD COLUMN rec_end_ms INTEGER;
    ALTER TABLE event ADD COLUMN bytes INTEGER NOT NULL DEFAULT 0;
    CREATE INDEX event_start ON event (start_ms);
    ALTER TABLE recording ADD COLUMN open INTEGER NOT NULL DEFAULT 0;
    ALTER TABLE recording ADD COLUMN role TEXT NOT NULL DEFAULT 'main' CHECK (role IN ('main', 'sub'));
    CREATE INDEX recording_event ON recording (event_id);
    CREATE INDEX recording_open ON recording (open) WHERE open != 0;",
    // 5: V3 (docs/surveillance/v3-work-packages.md): the manual-recording choices each user
    // made on each camera (`ManualChoice` as JSON), for the smart list (D-SV-MANUAL). Written
    // only when a user starts a manual recording.
    "CREATE TABLE manual_use (
        user TEXT NOT NULL,
        camera_id INTEGER NOT NULL REFERENCES camera(id) ON DELETE CASCADE,
        choice TEXT NOT NULL,
        uses INTEGER NOT NULL DEFAULT 0,
        last_ms INTEGER NOT NULL,
        PRIMARY KEY (user, camera_id, choice)
    ) WITHOUT ROWID;",
    // 6: V4 (docs/surveillance/v4-work-packages.md): the camera events merged into each clip
    // (one row per trigger: the timeline's activity density; written with the clip's own
    // update, while it records), the lock's creation time, the audit of views, exports,
    // downloads, locks and deletes (no camera reference: entries outlive their camera), the
    // export records (nothing copied: files are streamed from the recordings), and indexes for
    // the per-user review state and the time-ordered clip lists.
    "CREATE TABLE event_pulse (
        event_id INTEGER NOT NULL REFERENCES event(id) ON DELETE CASCADE,
        t_ms INTEGER NOT NULL,
        kind TEXT NOT NULL
    );
    CREATE INDEX event_pulse_event ON event_pulse (event_id, t_ms);
    ALTER TABLE lock ADD COLUMN created_ms INTEGER NOT NULL DEFAULT 0;
    CREATE TABLE audit (
        id INTEGER PRIMARY KEY,
        t_ms INTEGER NOT NULL,
        user TEXT NOT NULL,
        action TEXT NOT NULL,
        camera_id INTEGER,
        from_ms INTEGER,
        to_ms INTEGER,
        detail TEXT NOT NULL DEFAULT ''
    );
    CREATE INDEX audit_t ON audit (t_ms);
    CREATE TABLE export (
        id INTEGER PRIMARY KEY,
        by_user TEXT NOT NULL,
        created_ms INTEGER NOT NULL,
        camera_ids TEXT NOT NULL DEFAULT '[]',
        from_ms INTEGER NOT NULL,
        to_ms INTEGER NOT NULL,
        merge INTEGER NOT NULL DEFAULT 0,
        note TEXT NOT NULL DEFAULT ''
    );
    CREATE INDEX event_review_user ON event_review (user, event_id);
    CREATE INDEX event_camera_rec ON event (camera_id, rec_start_ms);",
    // 7: whether `camera.rtsp_port` was read from the camera (1) or typed by a user (0): a
    // camera saved without an RTSP port gets the one its own API names (probe, or the stream's
    // start: `crate::rtsp_port`), and a user's edit of the port clears the mark.
    "ALTER TABLE camera ADD COLUMN rtsp_port_auto INTEGER NOT NULL DEFAULT 0;",
    // 8: V5 (docs/surveillance/v5-work-packages.md): alert rules (`AlertRuleInput` fields as
    // JSON in `body`), the alerts fired (history; the snapshot is a file `<state>/alerts/<id>.jpg`),
    // the users' snoozes, the incoming webhooks (only the token's SHA-256 is kept) and the
    // MQTT settings (`meta` key `mqtt`). Written only on a user's action or when an alert fires.
    "CREATE TABLE alert_rule (
        id INTEGER PRIMARY KEY,
        body TEXT NOT NULL,
        created_ms INTEGER NOT NULL,
        is_default INTEGER NOT NULL DEFAULT 0
    );
    CREATE TABLE alert (
        id INTEGER PRIMARY KEY,
        rule_id INTEGER REFERENCES alert_rule(id) ON DELETE SET NULL,
        rule TEXT NOT NULL DEFAULT '',
        camera_id INTEGER NOT NULL REFERENCES camera(id) ON DELETE CASCADE,
        camera TEXT NOT NULL,
        kind TEXT NOT NULL,
        at_ms INTEGER NOT NULL,
        start_ms INTEGER NOT NULL,
        snapshot INTEGER NOT NULL DEFAULT 0,
        suppressed INTEGER NOT NULL DEFAULT 0,
        state TEXT NOT NULL DEFAULT 'pending',
        sent_ms INTEGER,
        -- the users the push went to (JSON array) and the rule's channels when it fired
        recipients TEXT NOT NULL DEFAULT '[]',
        push INTEGER NOT NULL DEFAULT 1,
        notify INTEGER NOT NULL DEFAULT 0,
        resent INTEGER NOT NULL DEFAULT 0
    );
    CREATE INDEX alert_at ON alert (at_ms);
    CREATE INDEX alert_camera_at ON alert (camera_id, at_ms);
    CREATE TABLE snooze (
        id INTEGER PRIMARY KEY,
        user TEXT NOT NULL,
        camera_id INTEGER REFERENCES camera(id) ON DELETE CASCADE,
        until_ms INTEGER NOT NULL,
        everyone INTEGER NOT NULL DEFAULT 0,
        created_ms INTEGER NOT NULL
    );
    CREATE UNIQUE INDEX snooze_one ON snooze (user, ifnull(camera_id, 0), everyone);
    CREATE TABLE webhook (
        id INTEGER PRIMARY KEY,
        name TEXT NOT NULL,
        camera_id INTEGER NOT NULL REFERENCES camera(id) ON DELETE CASCADE,
        kind TEXT NOT NULL,
        token_sha256 TEXT NOT NULL UNIQUE,
        created_ms INTEGER NOT NULL,
        last_ms INTEGER,
        uses INTEGER NOT NULL DEFAULT 0
    );",
    // 9: V5 camera problems (`AlertProblem`: offline, back online, disk full): the alert's
    // problem, NULL for a camera event's alert. The open episodes are in `meta` key
    // `alerts.problems`, written only when such an alert fires or its episode ends.
    "ALTER TABLE alert ADD COLUMN problem TEXT;",
    // 10: recording space and retention (maintainer's decisions 2026-12-15,
    // docs/surveillance/04-decisions.md D-SV-SPACE*): the folder each recording file is in
    // (`StorageFolder::id`; every file of an index made before several folders existed is in
    // folder 1), the folder new recordings go to and what a camera does at its own limit
    // (global default and per camera), and the removed cameras whose recordings were kept
    // (`removed_ms`: when; such a camera is not configured any more, its row stays while it
    // has recordings).
    "ALTER TABLE recording ADD COLUMN folder_id INTEGER NOT NULL DEFAULT 1;
    CREATE INDEX recording_folder_start ON recording (folder_id, start_90k);
    ALTER TABLE setting_default ADD COLUMN folder_id INTEGER NOT NULL DEFAULT 0;
    ALTER TABLE setting_default ADD COLUMN limit_action TEXT NOT NULL DEFAULT 'delete' CHECK (limit_action IN ('delete', 'stop'));
    ALTER TABLE camera_setting ADD COLUMN folder_id INTEGER;
    ALTER TABLE camera_setting ADD COLUMN limit_action TEXT CHECK (limit_action IN ('delete', 'stop'));
    ALTER TABLE camera ADD COLUMN removed_ms INTEGER;",
    // 11: camera restart (maintainer's decision 2026-12-15, docs/surveillance/04-decisions.md
    // D-SV-RESTART): the automatic restart is on for every camera, the existing ones too;
    // `restart` holds the last restart and what came of it (`crate::restart::Stored`, JSON),
    // NULL before the first, so the 6-hour spacing outlives a restart of the plugin.
    "ALTER TABLE camera ADD COLUMN auto_restart INTEGER NOT NULL DEFAULT 1;
    ALTER TABLE camera ADD COLUMN restart TEXT;",
];

/// The schema version this build writes.
pub const SCHEMA: u32 = MIGRATIONS.len() as u32;

/// The index's file name in the state folder.
pub const FILE: &str = "surv.db";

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
    let at = schema(c)?;
    if at > SCHEMA {
        return Err(format!("index schema {at} is newer than this rynas-surveillance ({SCHEMA}): update the plugin"));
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

/// Cameras configured and cameras enabled.
pub fn camera_counts(c: &Connection) -> Result<(u32, u32), String> {
    c.query_row("SELECT COUNT(*), COALESCE(SUM(enabled != 0), 0) FROM camera WHERE removed_ms IS NULL", [], |r| Ok((r.get::<_, i64>(0)? as u32, r.get::<_, i64>(1)? as u32)))
        .map_err(|e| e.to_string())
}

/// Leaves the index whole as the daemon leaves: the journal goes into the main file (best
/// effort; nothing to do when nothing was written).
pub fn tidy(c: &Connection) {
    let _ = c.busy_timeout(std::time::Duration::from_secs(1));
    if let Err(e) = c.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(())) {
        tracing::warn!("index: checkpoint: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::params;

    #[test]
    fn creates_migrates_and_refuses_newer() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join(FILE);
        let c = open(&p).unwrap();
        assert_eq!(schema(&c).unwrap(), SCHEMA);
        let mode: String = c.query_row("PRAGMA journal_mode", [], |r| r.get(0)).unwrap();
        assert_eq!(mode, "wal");
        assert_eq!(camera_counts(&c).unwrap(), (0, 0));
        c.execute("INSERT INTO camera (name, host, enabled) VALUES ('Door', '192.0.2.10', 1), ('Yard', '192.0.2.11', 0)", []).unwrap();
        drop(c);
        // opened again: nothing migrated twice, data kept
        let c = open(&p).unwrap();
        assert_eq!(camera_counts(&c).unwrap(), (2, 1));
        c.execute_batch(&format!("PRAGMA user_version = {}", SCHEMA + 1)).unwrap();
        drop(c);
        let e = open(&p).unwrap_err();
        assert!(e.contains("newer"), "{e}");
    }

    #[test]
    fn has_the_tables_of_the_architecture() {
        let d = tempfile::tempdir().unwrap();
        let c = open(&d.path().join(FILE)).unwrap();
        for t in ["camera", "stream", "setting_default", "camera_setting", "sample_entry", "recording", "recording_day", "event", "event_review", "lock", "perm", "meta"] {
            let n: i64 = c.query_row("SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = ?1", params![t], |r| r.get(0)).unwrap();
            assert_eq!(n, 1, "table {t}");
        }
        // the defaults of the maintainer's answers: events only, pre and post 5 s, 30 days, no audio
        let row: (String, i64, i64, Option<i64>, i64) = c
            .query_row("SELECT record_mode, pre_s, post_s, keep_days, audio FROM setting_default", [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))
            .unwrap();
        assert_eq!(row, ("events".into(), 5, 5, Some(30), 0));
        // one row only
        assert!(c.execute("INSERT INTO setting_default (id) VALUES (2)", []).is_err());
    }

    #[test]
    fn a_camera_takes_its_rows_with_it() {
        let d = tempfile::tempdir().unwrap();
        let c = open(&d.path().join(FILE)).unwrap();
        c.execute("INSERT INTO camera (id, name, host) VALUES (1, 'Door', 'cam.example.lan')", []).unwrap();
        c.execute("INSERT INTO stream (id, camera_id, role, url_path) VALUES (1, 1, 'main', '/Streaming/Channels/101')", []).unwrap();
        c.execute("INSERT INTO camera_setting (camera_id, pre_s) VALUES (1, 10)", []).unwrap();
        c.execute("INSERT INTO event (id, camera_id, kind, source, start_ms) VALUES (1, 1, 'motion', 'isapi', 1000)", []).unwrap();
        c.execute(
            "INSERT INTO recording (camera_id, stream_id, file, start_90k, end_90k, event_id) VALUES (1, 1, '1/main/2026/12/13/000000-1.mp4', 0, 90000, 1)",
            [],
        )
        .unwrap();
        c.execute("INSERT INTO event_review (event_id, user, reviewed_ms) VALUES (1, 'alice', 2000)", []).unwrap();
        c.execute("INSERT INTO perm (camera_id, principal_kind, principal, live) VALUES (1, 'user', 'alice', 1), (NULL, 'group', 'family', 1)", []).unwrap();
        // the same principal twice on the same camera (or on all) is one row
        assert!(c.execute("INSERT INTO perm (camera_id, principal_kind, principal) VALUES (NULL, 'group', 'family')", []).is_err());
        // a pre-roll above 30 s is refused
        assert!(c.execute("UPDATE camera_setting SET pre_s = 31", []).is_err());
        // an unknown event driver is refused
        assert!(c.execute("UPDATE camera SET driver_events = 'x'", []).is_err());
        c.execute("DELETE FROM camera WHERE id = 1", []).unwrap();
        for t in ["stream", "camera_setting", "event", "recording", "event_review"] {
            let n: i64 = c.query_row(&format!("SELECT COUNT(*) FROM {t}"), [], |r| r.get(0)).unwrap();
            assert_eq!(n, 0, "{t}");
        }
        // the rights on every camera stay
        let n: i64 = c.query_row("SELECT COUNT(*) FROM perm", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 1);
    }

    /// Migration 2 (V1): a schema-1 index keeps its cameras and gains the new columns.
    #[test]
    fn migration_2_adds_the_v1_columns() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join(FILE);
        let c = Connection::open(&p).unwrap();
        c.execute_batch(&format!("BEGIN; {}; PRAGMA user_version = 1; COMMIT;", MIGRATIONS[0].trim_end().trim_end_matches(';'))).unwrap();
        c.execute("INSERT INTO camera (id, name, host) VALUES (1, 'Door', 'cam.example.lan')", []).unwrap();
        drop(c);
        let c = open(&p).unwrap();
        assert_eq!(schema(&c).unwrap(), SCHEMA);
        let row: (Option<i64>, Option<String>, Option<String>, String) =
            c.query_row("SELECT onvif_port, onvif_path, event_choice, event_offers FROM camera WHERE id = 1", [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))).unwrap();
        assert_eq!(row, (None, None, None, "[]".into()));
        let g: (String, i64) = c.query_row("SELECT event_source, quiet_warn_h FROM setting_default", [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!(g, ("auto".into(), 0));
        assert!(c.execute("UPDATE camera SET event_choice = 'x'", []).is_err());
        c.execute("INSERT INTO camera_setting (camera_id, quiet_warn_h) VALUES (1, 48)", []).unwrap();
    }

    /// Migration 3: the highest camera id survives deletes (ids already used before the step
    /// count too) and cameras gain `creds_revoked`.
    #[test]
    fn migration_3_remembers_the_highest_camera_id() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join(FILE);
        let c = Connection::open(&p).unwrap();
        let two = format!("{}; {}", MIGRATIONS[0].trim_end().trim_end_matches(';'), MIGRATIONS[1].trim_end().trim_end_matches(';'));
        c.execute_batch(&format!("BEGIN; {two}; PRAGMA user_version = 2; COMMIT;")).unwrap();
        c.execute("INSERT INTO camera (id, name, host) VALUES (4, 'Door', 'cam.example.lan')", []).unwrap();
        drop(c);
        let c = open(&p).unwrap();
        let max = |c: &Connection| c.query_row("SELECT CAST(value AS INTEGER) FROM meta WHERE key = 'camera_id_max'", [], |r| r.get::<_, i64>(0)).unwrap();
        assert_eq!(max(&c), 4);
        c.execute("INSERT INTO camera (id, name, host) VALUES (7, 'Yard', 'cam2.example.lan')", []).unwrap();
        c.execute("DELETE FROM camera", []).unwrap();
        assert_eq!(max(&c), 7, "a delete keeps the highest id");
        c.execute("INSERT INTO camera (id, name, host) VALUES (2, 'Low', 'cam3.example.lan')", []).unwrap();
        assert_eq!(max(&c), 7, "a lower id does not lower it");
        let revoked: i64 = c.query_row("SELECT creds_revoked FROM camera WHERE id = 2", [], |r| r.get(0)).unwrap();
        assert_eq!(revoked, 0);
    }
}
