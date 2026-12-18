//! The audit of who watched, exported, downloaded, locked and deleted recordings (V4,
//! `docs/surveillance/v4-work-packages.md`). Rows go to the index (`audit`, migration 6) on
//! the system volume, never to the recordings folder; entries outlive their camera and are
//! pruned after [`KEEP_DAYS`] when new ones are written (no timer).
//!
//! Views are many (every seek of a review session): [`Views`] lets one entry per user and
//! camera through every [`VIEW_EVERY_MS`].

use std::collections::HashMap;
use std::sync::Mutex;

use rusqlite::{Connection, params};
use rynas_api_types::surveillance::{AuditAction, AuditEntry};

/// How long entries are kept.
pub const KEEP_DAYS: u64 = 400;
/// One `view` entry per user and camera per this many ms.
pub const VIEW_EVERY_MS: u64 = 10 * 60_000;

fn action_str(a: AuditAction) -> &'static str {
    match a {
        AuditAction::View => "view",
        AuditAction::Export => "export",
        AuditAction::Download => "download",
        AuditAction::Lock => "lock",
        AuditAction::Unlock => "unlock",
        AuditAction::Delete => "delete",
        AuditAction::Restart => "restart",
        AuditAction::Other => "other",
    }
}

/// One audit entry at `t_ms`; entries older than [`KEEP_DAYS`] go in the same transaction
/// about once in 64 writes.
#[allow(clippy::too_many_arguments)]
pub fn record(c: &Connection, t_ms: u64, user: &str, action: AuditAction, camera_id: Option<u64>, from_ms: Option<u64>, to_ms: Option<u64>, detail: &str) -> Result<(), String> {
    c.execute(
        "INSERT INTO audit (t_ms, user, action, camera_id, from_ms, to_ms, detail) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![t_ms as i64, user, action_str(action), camera_id.map(|v| v as i64), from_ms.map(|v| v as i64), to_ms.map(|v| v as i64), detail],
    )
    .map_err(|e| e.to_string())?;
    if c.last_insert_rowid() % 64 == 0 {
        let limit = t_ms.saturating_sub(KEEP_DAYS * 86_400_000);
        c.execute("DELETE FROM audit WHERE t_ms < ?1", [limit as i64]).map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// Entries newest first, before id `before`, optionally of one user or camera.
pub fn list(c: &Connection, before: Option<u64>, limit: u32, user: Option<&str>, camera: Option<u64>) -> Result<Vec<AuditEntry>, String> {
    let mut st = c
        .prepare(
            "SELECT id, t_ms, user, action, camera_id, from_ms, to_ms, detail FROM audit \
             WHERE id < ?1 AND (?2 IS NULL OR user = ?2) AND (?3 IS NULL OR camera_id = ?3) ORDER BY id DESC LIMIT ?4",
        )
        .map_err(|e| e.to_string())?;
    let rows = st
        .query_map(params![before.unwrap_or(i64::MAX as u64) as i64, user, camera.map(|v| v as i64), i64::from(limit)], |r| {
            let action: String = r.get(3)?;
            Ok(AuditEntry {
                id: r.get::<_, i64>(0)? as u64,
                t_ms: r.get::<_, i64>(1)? as u64,
                user: r.get(2)?,
                action: serde_json::from_value(serde_json::Value::String(action)).unwrap_or(AuditAction::Other),
                camera_id: r.get::<_, Option<i64>>(4)?.map(|v| v as u64),
                from_ms: r.get::<_, Option<i64>>(5)?.map(|v| v as u64),
                to_ms: r.get::<_, Option<i64>>(6)?.map(|v| v as u64),
                detail: r.get(7)?,
            })
        })
        .map_err(|e| e.to_string())?;
    rows.collect::<Result<Vec<_>, _>>().map_err(|e| e.to_string())
}

/// The last `view` entry per (user, camera), RAM only.
#[derive(Debug, Default)]
pub struct Views(Mutex<HashMap<(String, u64), u64>>);

impl Views {
    /// Whether a `view` of `camera` by `user` at `now_ms` gets an entry (then it is counted).
    pub fn due(&self, user: &str, camera: u64, now_ms: u64) -> bool {
        let mut m = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if m.len() > 4096 {
            m.retain(|_, t| now_ms.saturating_sub(*t) < VIEW_EVERY_MS);
        }
        let k = (user.to_string(), camera);
        match m.get(&k) {
            Some(t) if now_ms.saturating_sub(*t) < VIEW_EVERY_MS => false,
            _ => {
                m.insert(k, now_ms);
                true
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entries_are_listed_newest_first_and_views_are_thinned() {
        let d = tempfile::tempdir().unwrap();
        let c = crate::db::open(&d.path().join(crate::db::FILE)).unwrap();
        record(&c, 1000, "ann", AuditAction::View, Some(1), Some(10), Some(20), "").unwrap();
        record(&c, 2000, "bob", AuditAction::Export, Some(2), Some(10), Some(20), "export 1").unwrap();
        record(&c, 3000, "ann", AuditAction::Delete, None, None, None, "clip 9").unwrap();
        let all = list(&c, None, 10, None, None).unwrap();
        assert_eq!(all.iter().map(|e| e.action).collect::<Vec<_>>(), [AuditAction::Delete, AuditAction::Export, AuditAction::View]);
        assert_eq!(list(&c, None, 10, Some("ann"), None).unwrap().len(), 2);
        assert_eq!(list(&c, None, 10, None, Some(2)).unwrap()[0].detail, "export 1");
        assert_eq!(list(&c, Some(all[1].id), 10, None, None).unwrap().len(), 1);
        let v = Views::default();
        assert!(v.due("ann", 1, 0));
        assert!(!v.due("ann", 1, VIEW_EVERY_MS - 1));
        assert!(v.due("bob", 1, 1) && v.due("ann", 2, 1));
        assert!(v.due("ann", 1, VIEW_EVERY_MS));
    }
}
