//! Retention and rotation runs (maintainer's decisions of 2026-12-15, D-SV-SPACE-*): a
//! camera's own limits after each of its files closes and after a change that may bring it
//! back under them (settings, a deletion, an unlock); the whole **cleanup** at the plugin's
//! start, once a day and after a settings or storage change: every camera with recordings
//! (stopped, offline, disabled and removed ones too), every camera stopped at its limit, every
//! folder's free-space margin and size cap, then the removed cameras left without recordings.
//! First, the rows of folders rynasd removed (it removes only empty ones) leave the index.
//! For a day after the wall clock jumped forward nothing goes by age ([`clock`]).
//!
//! Cheap when nothing is due: index queries and one `statvfs` per folder; files are deleted
//! (the only disk writes) only when something expired or a folder is over its limits. A
//! folder that cannot be written now (its volume is gone) is skipped: its files and rows stay.

use std::sync::Mutex;

use rusqlite::Connection;

use super::{clock, files};
use super::writer::Common;
use crate::storage::Storage;

/// What a cleanup run did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Cleanup {
    /// Cameras looked at.
    pub cameras: u32,
    /// Files deleted by the cameras' own limits.
    pub deleted: usize,
    /// Files deleted by the folders' margins and caps.
    pub rotated: usize,
    /// Removed cameras deleted for good (their last recording went).
    pub purged: Vec<u64>,
}

/// Looks at the wall clock before anything is deleted by age.
fn look_at_clock(db: &Mutex<Connection>, now_ms: u64) {
    if let Err(e) = clock::look(&db.lock().unwrap_or_else(|e| e.into_inner()), now_ms, clock::boot_ms()) {
        tracing::warn!("retention: the clock's state: {e}");
    }
}

/// Camera `cam`'s own limits now: deletes what they say and starts or ends its stop.
pub(crate) fn camera(db: &Mutex<Connection>, storage: &Storage, common: &Common, cam: u64, now_ms: u64) -> usize {
    look_at_clock(db, now_ms);
    match files::retention(db, &storage.ready_roots(), cam, now_ms) {
        Ok(r) => {
            let n = r.deleted;
            common.note_retained(cam, r);
            n
        }
        Err(e) => {
            tracing::warn!("camera {cam}: retention: {e}");
            0
        }
    }
}

/// Every folder's margin and cap (`bytes_per_s` 0: the writers add the bitrate floor while
/// they record).
pub(crate) fn folders(db: &Mutex<Connection>, storage: &Storage, common: &Common, now_ms: u64, space: &dyn Fn(&std::path::Path) -> Option<(u64, u64)>) -> usize {
    let mut n = 0;
    for f in storage.folders() {
        let Ok(root) = f.check() else { continue };
        match common.rotate(db, &f, &root, 0, now_ms, space) {
            Ok(g) => n += g.deleted,
            Err(e) => tracing::warn!("recordings folder {}: rotation: {e}", f.id),
        }
    }
    n
}

/// The whole cleanup (see the module's documentation).
pub(crate) fn run(db: &Mutex<Connection>, storage: &Storage, common: &Common, now_ms: u64, space: &dyn Fn(&std::path::Path) -> Option<(u64, u64)>) -> Cleanup {
    look_at_clock(db, now_ms);
    // rows of folders rynasd removed (it removes only empty ones): first, so a removed camera
    // left without recordings goes below
    if let Err(e) = files::drop_removed_folders(db, &storage.folders().iter().map(|f| f.id).collect::<Vec<_>>()) {
        tracing::warn!("cleanup: removed folders: {e}");
    }
    let mut cams = files::cameras_with_files(&db.lock().unwrap_or_else(|e| e.into_inner())).unwrap_or_else(|e| {
        tracing::warn!("cleanup: {e}");
        Vec::new()
    });
    cams.extend(common.stopped.lock().unwrap_or_else(|e| e.into_inner()).keys().copied());
    cams.sort_unstable();
    cams.dedup();
    let mut out = Cleanup { cameras: cams.len() as u32, ..Default::default() };
    for cam in cams {
        out.deleted += camera(db, storage, common, cam, now_ms);
    }
    out.rotated = folders(db, storage, common, now_ms, space);
    if let Err(e) = files::drop_empty_clips(&db.lock().unwrap_or_else(|e| e.into_inner()), now_ms) {
        tracing::warn!("cleanup: old clips without recordings: {e}");
    }
    out.purged = crate::camera::store::purge_removed(&db.lock().unwrap_or_else(|e| e.into_inner())).unwrap_or_else(|e| {
        tracing::warn!("cleanup: removed cameras: {e}");
        Vec::new()
    });
    *common.cleanup_ms.lock().unwrap_or_else(|e| e.into_inner()) = Some(now_ms);
    if out.deleted + out.rotated > 0 || !out.purged.is_empty() {
        tracing::info!("cleanup: {} files past the cameras' limits, {} by the folders' margins and caps, {} removed cameras gone", out.deleted, out.rotated, out.purged.len());
    }
    out
}
