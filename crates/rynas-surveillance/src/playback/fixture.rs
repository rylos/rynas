//! Test recordings: an index with camera 1 and real fMP4 files below a temporary root.
//!
//! Clip A (event 10): `a1` 0–4 s and `a2` 4–8 s (2 GOPs of 2 s each, decode times going on
//! across the files); a hole; clip B (event 11): `b1` 20–26 s (3 GOPs). Times from [`T0`].
//! 64×64 H.264, 25 fps, 50 frames per GOP, one fragment per GOP.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use rusqlite::{Connection, params};

use super::footage::Entry;
use super::remux::tests::{avc, write_file};
use crate::media::TICKS_PER_MS;
use crate::record::files::{Frag, FragIndex};

/// The fixture's time 0 (Unix ms).
pub(crate) const T0: u64 = 1_765_791_000_000;
/// Frames per GOP (2 s at 25 fps).
pub(crate) const GOP: usize = 50;

pub(crate) struct Fx {
    pub _dir: tempfile::TempDir,
    pub root: PathBuf,
    pub db: Arc<Mutex<Connection>>,
}

impl Fx {
    pub(crate) fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("rec");
        std::fs::create_dir_all(&root).unwrap();
        let c = crate::db::open(&dir.path().join(crate::db::FILE)).unwrap();
        c.execute_batch(
            "INSERT INTO camera (id, name, host) VALUES (1, 'Camera 1', 'h'), (2, 'Camera 2', 'h');
             INSERT INTO event (id, camera_id, kind, source, start_ms) VALUES (10, 1, 'motion', 'x', 0), (11, 1, 'motion', 'x', 0),
               (12, 1, 'motion', 'x', 0), (13, 1, 'motion', 'x', 0);",
        )
        .unwrap();
        c.execute("INSERT INTO sample_entry (id, codec, avcc_hvcc, width, height) VALUES (1, 'h264', ?1, 64, 64)", [avc().record()]).unwrap();
        let fx = Self { _dir: dir, root, db: Arc::new(Mutex::new(c)) };
        fx.add_file(1, 10, "1/main/a1.mp4", T0, 0, 2, false);
        fx.add_file(2, 10, "1/main/a2.mp4", T0 + 4_000, 4 * 90_000, 2, false);
        fx.add_file(3, 11, "1/main/b1.mp4", T0 + 20_000, 0, 3, false);
        fx
    }

    /// Writes a file of `gops` GOPs and its row; an `open` one is indexed up to its first
    /// fragment only (the index lags).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn add_file(&self, id: u64, event: u64, rel: &str, start_ms: u64, tfdt0: u64, gops: usize, open: bool) {
        let path = self.root.join(rel);
        let bytes = write_file(&path, tfdt0, gops, GOP, false);
        let idx = rynas_mp4::reader::scan(&mut std::io::Cursor::new(&bytes)).unwrap();
        let fi = if open {
            let mut f = FragIndex::new(idx.init.len);
            let fr = &idx.fragments[0];
            let t = fr.tracks[0];
            f.push(Frag { offset: fr.offset, len: fr.len, start: t.start, duration: t.duration, key: t.keyframe });
            f
        } else {
            FragIndex::from_scan(&idx)
        };
        let start_90k = start_ms * TICKS_PER_MS;
        let end_90k = start_90k + if open { 2 * 90_000 } else { (gops * GOP) as u64 * 3600 };
        self.db
            .lock()
            .unwrap()
            .execute(
                "INSERT INTO recording (id, camera_id, file, start_90k, end_90k, bytes, sample_entry_id, frag_index, event_id, open, role) \
                 VALUES (?1, 1, ?2, ?3, ?4, ?5, 1, ?6, ?7, ?8, 'main')",
                params![id as i64, rel, start_90k as i64, end_90k as i64, bytes.len() as i64, fi.bytes(), event as i64, open],
            )
            .unwrap();
    }

    /// The init segment playback sends for these recordings.
    pub(crate) fn init(&self) -> Vec<u8> {
        Entry { id: 1, codec: rynas_api_types::surveillance::VideoCodec::H264, record: avc().record(), width: 64, height: 64 }.init().unwrap().0
    }
}
