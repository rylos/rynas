//! Locks (§7 `lock`, §8): protected ranges retention and the disk-full guard never delete in
//! (`record::files::delete_files` checks them again under the index lock). Rows only; the
//! routes are in [`super`].

use rusqlite::{Connection, OptionalExtension, params};
use rynas_api_types::surveillance::{LockInfo, LockInput};

/// Longest note.
pub const NOTE_MAX: usize = 500;

fn row(r: &rusqlite::Row<'_>) -> rusqlite::Result<LockInfo> {
    let cams: String = r.get(1)?;
    Ok(LockInfo {
        id: r.get::<_, i64>(0)? as u64,
        cameras: serde_json::from_str(&cams).unwrap_or_default(),
        from_ms: r.get::<_, i64>(2)? as u64,
        to_ms: r.get::<_, i64>(3)? as u64,
        note: r.get(4)?,
        by_user: r.get(5)?,
        created_ms: r.get::<_, i64>(6)? as u64,
        expires_ms: r.get::<_, Option<i64>>(7)?.map(|v| v as u64),
    })
}

const COLUMNS: &str = "id, camera_ids, from_ms, to_ms, note, by_user, created_ms, expires_ms";

/// Checks a lock's note and expiry (`range`: also its range).
pub fn check(i: &LockInput, now_ms: u64, range: bool) -> Result<(), String> {
    if range && i.to_ms <= i.from_ms {
        return Err("to_ms must be after from_ms".into());
    }
    // the index keeps signed numbers: a larger one comes back negative, and the lock is listed
    // nowhere while it still protects
    if (range && i64::try_from(i.to_ms).is_err()) || i.expires_ms.is_some_and(|e| i64::try_from(e).is_err()) {
        return Err("a time is out of range".into());
    }
    if i.note.chars().count() > NOTE_MAX {
        return Err(format!("the note is longer than {NOTE_MAX} characters"));
    }
    if i.expires_ms.is_some_and(|e| e <= now_ms) {
        return Err("expires_ms must be in the future".into());
    }
    Ok(())
}

/// The locks unexpired at `now_ms` overlapping `[from_ms, to_ms]` (each bound optional), by
/// start.
pub fn list(c: &Connection, from_ms: Option<u64>, to_ms: Option<u64>, now_ms: u64) -> Result<Vec<LockInfo>, String> {
    let sql = format!(
        "SELECT {COLUMNS} FROM lock WHERE (expires_ms IS NULL OR expires_ms > ?1) AND (?2 IS NULL OR to_ms >= ?2) AND (?3 IS NULL OR from_ms <= ?3) ORDER BY from_ms, id"
    );
    let mut st = c.prepare(&sql).map_err(|e| e.to_string())?;
    let rows = st.query_map(params![now_ms as i64, from_ms.map(|v| v as i64), to_ms.map(|v| v as i64)], row).map_err(|e| e.to_string())?;
    rows.collect::<Result<Vec<_>, _>>().map_err(|e| e.to_string())
}

pub fn get(c: &Connection, id: u64) -> Result<Option<LockInfo>, String> {
    c.query_row(&format!("SELECT {COLUMNS} FROM lock WHERE id = ?1"), [id as i64], row).optional().map_err(|e| e.to_string())
}

/// A new lock by `user` (cameras sorted, without repeats).
pub fn insert(c: &Connection, i: &LockInput, user: &str, now_ms: u64) -> Result<LockInfo, String> {
    let mut cams = i.cameras.clone();
    cams.sort_unstable();
    cams.dedup();
    c.execute(
        "INSERT INTO lock (camera_ids, from_ms, to_ms, note, by_user, expires_ms, created_ms) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![serde_json::to_string(&cams).map_err(|e| e.to_string())?, i.from_ms as i64, i.to_ms as i64, i.note, user, i.expires_ms.map(|v| v as i64), now_ms as i64],
    )
    .map_err(|e| e.to_string())?;
    get(c, c.last_insert_rowid() as u64)?.ok_or_else(|| "the lock vanished".into())
}

/// A lock's note and expiry.
pub fn update(c: &Connection, id: u64, note: &str, expires_ms: Option<u64>) -> Result<Option<LockInfo>, String> {
    c.execute("UPDATE lock SET note = ?1, expires_ms = ?2 WHERE id = ?3", params![note, expires_ms.map(|v| v as i64), id as i64]).map_err(|e| e.to_string())?;
    get(c, id)
}

pub fn delete(c: &Connection, id: u64) -> Result<bool, String> {
    c.execute("DELETE FROM lock WHERE id = ?1", [id as i64]).map(|n| n > 0).map_err(|e| e.to_string())
}

/// Whether a user who may play `playable` sees lock `l` (one of its cameras, or every camera).
pub fn visible(l: &LockInfo, playable: &[u64]) -> bool {
    if l.cameras.is_empty() { !playable.is_empty() } else { l.cameras.iter().any(|c| playable.contains(c)) }
}

/// Lock `l` as a user who may play `playable` sees it: `None` when hidden, else with only the
/// cameras among `playable` (a lock of several cameras never names one the user may not see;
/// a lock of every camera stays as it is).
pub fn seen_by(mut l: LockInfo, playable: &[u64]) -> Option<LockInfo> {
    if !visible(&l, playable) {
        return None;
    }
    l.cameras.retain(|c| playable.contains(c));
    Some(l)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn locks_are_checked_stored_listed_and_changed() {
        let d = tempfile::tempdir().unwrap();
        let c = crate::db::open(&d.path().join(crate::db::FILE)).unwrap();
        let now = 1_000_000;
        let i = LockInput { cameras: vec![2, 1, 2], from_ms: 100, to_ms: 200, note: "door".into(), expires_ms: None };
        assert!(check(&i, now, true).is_ok());
        assert!(check(&LockInput { to_ms: 100, ..i.clone() }, now, true).is_err());
        assert!(check(&LockInput { to_ms: 100, ..i.clone() }, now, false).is_ok(), "a change keeps the range");
        assert!(check(&LockInput { note: "x".repeat(NOTE_MAX + 1), ..i.clone() }, now, true).is_err());
        assert!(check(&LockInput { note: "è".repeat(NOTE_MAX), ..i.clone() }, now, true).is_ok());
        assert!(check(&LockInput { expires_ms: Some(now), ..i.clone() }, now, true).is_err());
        assert!(check(&LockInput { to_ms: u64::MAX, ..i.clone() }, now, true).is_err());
        assert!(check(&LockInput { expires_ms: Some(u64::MAX), ..i.clone() }, now, false).is_err());
        assert!(check(&LockInput { to_ms: i64::MAX as u64, ..i.clone() }, now, true).is_ok());
        let a = insert(&c, &i, "ann", now).unwrap();
        assert_eq!((a.cameras.clone(), a.by_user.as_str(), a.created_ms), (vec![1, 2], "ann", now));
        let b = insert(&c, &LockInput { cameras: vec![], from_ms: 500, to_ms: 600, note: String::new(), expires_ms: Some(now + 10) }, "bob", now).unwrap();
        assert_eq!(list(&c, None, None, now).unwrap().len(), 2);
        assert_eq!(list(&c, Some(150), Some(400), now).unwrap(), std::slice::from_ref(&a));
        assert_eq!(list(&c, Some(600), None, now).unwrap(), std::slice::from_ref(&b));
        assert_eq!(list(&c, None, None, now + 10).unwrap(), std::slice::from_ref(&a), "expired");
        assert!(visible(&a, &[2]) && !visible(&a, &[3]) && visible(&b, &[3]) && !visible(&b, &[]));
        // a user who may play camera 2 only never learns that camera 1 is in the lock
        assert_eq!(seen_by(a.clone(), &[2, 7]).map(|l| l.cameras), Some(vec![2]));
        assert!(seen_by(a.clone(), &[3]).is_none());
        assert_eq!(seen_by(b.clone(), &[3]).map(|l| l.cameras), Some(vec![]));
        let a2 = update(&c, a.id, "gate", Some(now + 5)).unwrap().unwrap();
        assert_eq!((a2.note.as_str(), a2.expires_ms, a2.from_ms), ("gate", Some(now + 5), 100));
        assert!(delete(&c, a.id).unwrap() && !delete(&c, a.id).unwrap());
        assert!(get(&c, a.id).unwrap().is_none());
    }
}
