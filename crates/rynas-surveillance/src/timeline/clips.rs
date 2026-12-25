//! Clip queries shared by `events`, `events/next`, `events/review`, `timeline/day` and
//! `timeline/calendar`: the [`ClipFilter`] as SQL, the per-user review state and the locks'
//! cover of a clip. Clips are ordered by their first recorded frame ([`START`]), newest first.

use std::collections::HashSet;

use rusqlite::Connection;
use rynas_api_types::surveillance::{Clip, ClipFilter, EventKind};

use crate::api::recordings::{CLIP_COLUMNS, clip_row};
use crate::record::files::{self, LockRange};

/// A clip's start as the lists order it (`Clip::start_ms`).
pub const START: &str = "coalesce(e.rec_start_ms, e.start_ms)";

/// The kinds [`ClipFilter::kinds`] takes besides the event kinds.
const CAUSES: [&str; 2] = ["manual", "continuous"];
/// The event kinds as the index stores them.
const KINDS: [&str; 8] = ["motion", "pir", "line", "field", "tamper", "io", "video_loss", "other"];

/// A SQL string literal (`'` doubled).
fn lit(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

fn id_list(ids: &[u64]) -> String {
    ids.iter().map(u64::to_string).collect::<Vec<_>>().join(",")
}

/// What a clip list selects: the cameras (already those the user may play), the filter, who
/// asks and when.
#[derive(Debug, Clone)]
pub struct Sel<'a> {
    pub cameras: &'a [u64],
    pub filter: &'a ClipFilter,
    pub user: &'a str,
    pub now_ms: u64,
}

impl Sel<'_> {
    /// The `WHERE` condition on `event e` (no parameters: every value is inlined, ids are
    /// numbers, kinds are checked against the known ones, the user is quoted).
    pub fn where_sql(&self, c: &Connection) -> Result<String, String> {
        if self.cameras.is_empty() {
            return Ok("0".into());
        }
        let mut w = vec![format!("e.camera_id IN ({})", id_list(self.cameras))];
        if !self.filter.kinds.is_empty() {
            let causes: Vec<&str> = self.filter.kinds.iter().map(String::as_str).filter(|k| CAUSES.contains(k)).collect();
            let kinds: Vec<&str> = self.filter.kinds.iter().map(String::as_str).filter(|k| KINDS.contains(k)).collect();
            let mut any = Vec::new();
            if !causes.is_empty() {
                any.push(format!("e.cause IN ({})", causes.iter().map(|k| lit(k)).collect::<Vec<_>>().join(",")));
            }
            for k in kinds {
                any.push(format!("instr(e.kinds, '\"{k}\"') > 0"));
            }
            w.push(if any.is_empty() { "0".into() } else { format!("({})", any.join(" OR ")) });
        }
        if self.filter.unreviewed {
            w.push(format!("NOT EXISTS (SELECT 1 FROM event_review v WHERE v.event_id = e.id AND v.user = {})", lit(self.user)));
        }
        if self.filter.locked {
            let end = format!("coalesce(e.rec_end_ms, {})", self.now_ms);
            let mut any = vec!["EXISTS (SELECT 1 FROM recording r WHERE r.event_id = e.id AND r.locked != 0)".to_string()];
            for l in files::locks(c, self.now_ms)? {
                let cams = if l.cameras.is_empty() { String::new() } else { format!("e.camera_id IN ({}) AND ", id_list(&l.cameras)) };
                any.push(format!("({cams}{START} <= {} AND {end} >= {})", l.to_ms, l.from_ms));
            }
            // in groups: SQLite refuses an expression 1000 levels deep (a lock is one level)
            let any: Vec<String> = any.chunks(200).map(|c| format!("({})", c.join(" OR "))).collect();
            w.push(format!("({})", any.join(" OR ")));
        }
        Ok(w.join(" AND "))
    }
}

/// Clips matching `where_` (on `event e`), in `order`, at most `limit`.
fn query(c: &Connection, where_: &str, order: &str, limit: u32) -> Result<Vec<Clip>, String> {
    let sql = format!("SELECT {CLIP_COLUMNS} FROM event e WHERE {where_} ORDER BY {order} LIMIT {limit}");
    let mut st = c.prepare(&sql).map_err(|e| e.to_string())?;
    let rows = st.query_map([], clip_row).map_err(|e| e.to_string())?;
    rows.collect::<Result<Vec<_>, _>>().map_err(|e| e.to_string())
}

/// Fills `reviewed` (by `user`) and sets `locked` for clips inside an unexpired lock.
pub fn decorate(c: &Connection, user: &str, now_ms: u64, clips: &mut [Clip]) -> Result<(), String> {
    if clips.is_empty() {
        return Ok(());
    }
    let locks = files::locks(c, now_ms)?;
    let reviewed = reviewed_of(c, user, &clips.iter().map(|c| c.id).collect::<Vec<_>>())?;
    for k in clips {
        k.reviewed = reviewed.contains(&k.id);
        k.locked |= in_lock(&locks, k, now_ms);
    }
    Ok(())
}

/// Whether a clip lies (partly) inside one of `locks`.
pub(crate) fn in_lock(locks: &[LockRange], k: &Clip, now_ms: u64) -> bool {
    locks.iter().any(|l| l.covers(k.camera_id, k.start_ms, k.end_ms.unwrap_or(now_ms)))
}

/// The ids among `ids` that `user` reviewed.
fn reviewed_of(c: &Connection, user: &str, ids: &[u64]) -> Result<HashSet<u64>, String> {
    let mut out = HashSet::new();
    for chunk in ids.chunks(500) {
        let sql = format!("SELECT event_id FROM event_review WHERE user = ?1 AND event_id IN ({})", id_list(chunk));
        let mut st = c.prepare(&sql).map_err(|e| e.to_string())?;
        for r in st.query_map([user], |r| r.get::<_, i64>(0)).map_err(|e| e.to_string())? {
            out.insert(r.map_err(|e| e.to_string())? as u64);
        }
    }
    Ok(out)
}

/// Where a page of `events` starts.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Page {
    /// Clips starting at or after this (ms).
    pub from_ms: Option<u64>,
    /// Clips starting before this (ms).
    pub to_ms: Option<u64>,
    /// After this clip (`"<start_ms>.<id>"`).
    pub cursor: Option<(u64, u64)>,
}

/// Reads a cursor `"<start_ms>.<id>"`.
pub fn parse_cursor(s: &str) -> Option<(u64, u64)> {
    let (a, b) = s.split_once('.')?;
    Some((a.parse().ok()?, b.parse().ok()?))
}

/// The cursor after `k`.
pub fn cursor_of(k: &Clip) -> String {
    format!("{}.{}", k.start_ms, k.id)
}

/// One page of matching clips, newest first, decorated.
pub fn list(c: &Connection, sel: &Sel<'_>, page: Page, limit: u32) -> Result<Vec<Clip>, String> {
    let mut w = sel.where_sql(c)?;
    if let Some(f) = page.from_ms {
        w.push_str(&format!(" AND {START} >= {f}"));
    }
    if let Some(t) = page.to_ms {
        w.push_str(&format!(" AND {START} < {t}"));
    }
    if let Some((s, id)) = page.cursor {
        w.push_str(&format!(" AND ({START} < {s} OR ({START} = {s} AND e.id < {id}))"));
    }
    let mut out = query(c, &w, &format!("{START} DESC, e.id DESC"), limit)?;
    decorate(c, sel.user, sel.now_ms, &mut out)?;
    Ok(out)
}

/// The first matching clip starting after `t_ms` (`next`) or before it, any day.
pub fn next(c: &Connection, sel: &Sel<'_>, t_ms: u64, next: bool) -> Result<Option<Clip>, String> {
    let w = sel.where_sql(c)?;
    let (cond, order) = if next { (format!("{START} > {t_ms}"), format!("{START} ASC, e.id ASC")) } else { (format!("{START} < {t_ms}"), format!("{START} DESC, e.id DESC")) };
    let mut out = query(c, &format!("{w} AND {cond}"), &order, 1)?;
    decorate(c, sel.user, sel.now_ms, &mut out)?;
    Ok(out.pop())
}

/// The clips overlapping `[from_ms, to_ms)` of `cameras` (any kind), newest first, decorated.
pub fn overlapping(c: &Connection, cameras: &[u64], user: &str, from_ms: u64, to_ms: u64, now_ms: u64) -> Result<Vec<Clip>, String> {
    if cameras.is_empty() {
        return Ok(Vec::new());
    }
    let w = format!("e.camera_id IN ({}) AND e.rec_start_ms < {to_ms} AND coalesce(e.rec_end_ms, {now_ms}) >= {from_ms}", id_list(cameras));
    // a clip still without a first frame has no footage to draw
    let mut out = query(c, &w, &format!("{START} DESC, e.id DESC"), u32::MAX)?;
    decorate(c, user, now_ms, &mut out)?;
    Ok(out)
}

/// Marks `ids` (those of `cameras`) reviewed or not for `user` at `now_ms`; the number changed.
pub fn review_ids(c: &Connection, cameras: &[u64], user: &str, ids: &[u64], reviewed: bool, now_ms: u64) -> Result<u32, String> {
    if ids.is_empty() || cameras.is_empty() {
        return Ok(0);
    }
    let tx = c.unchecked_transaction().map_err(|e| e.to_string())?;
    let mut n = 0;
    for chunk in ids.chunks(500) {
        let sel = format!("SELECT id FROM event WHERE id IN ({}) AND camera_id IN ({})", id_list(chunk), id_list(cameras));
        let sql = if reviewed {
            format!("INSERT OR IGNORE INTO event_review (event_id, user, reviewed_ms) SELECT id, ?1, ?2 FROM ({sel})")
        } else {
            format!("DELETE FROM event_review WHERE user = ?1 AND ?2 = ?2 AND event_id IN ({sel})")
        };
        n += tx.execute(&sql, rusqlite::params![user, now_ms as i64]).map_err(|e| e.to_string())?;
    }
    tx.commit().map_err(|e| e.to_string())?;
    Ok(n as u32)
}

/// The ids of every matching clip starting in `[from_ms, to_ms)`.
pub fn ids_in(c: &Connection, sel: &Sel<'_>, from_ms: u64, to_ms: u64) -> Result<Vec<u64>, String> {
    let w = sel.where_sql(c)?;
    let sql = format!("SELECT e.id FROM event e WHERE {w} AND {START} >= {from_ms} AND {START} < {to_ms}");
    let mut st = c.prepare(&sql).map_err(|e| e.to_string())?;
    let rows = st.query_map([], |r| r.get::<_, i64>(0)).map_err(|e| e.to_string())?;
    rows.map(|r| r.map(|v| v as u64).map_err(|e| e.to_string())).collect()
}

/// The strongest of `kinds` ([`EventKind::strength`]); `None` when empty.
pub fn strongest(kinds: &[EventKind]) -> Option<EventKind> {
    kinds.iter().copied().max_by_key(|k| k.strength())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use rynas_api_types::surveillance::ClipCause;

    /// Cameras 1 and 2; clips 10 (cam 1, motion+pir, 1000–9000), 11 (cam 2, manual, open from
    /// 1000), 12 (cam 1, pir, 2000–4000), 13 (cam 1, continuous, 5000–6000).
    pub(crate) fn fixture() -> (tempfile::TempDir, Connection) {
        let d = tempfile::tempdir().unwrap();
        let c = crate::db::open(&d.path().join(crate::db::FILE)).unwrap();
        c.execute_batch(
            "INSERT INTO camera (id, name, host) VALUES (1, 'A', 'h'), (2, 'B', 'h');
             INSERT INTO event (id, camera_id, kind, source, start_ms, cause, kinds, triggers, rec_start_ms, rec_end_ms, by_user) VALUES
               (10, 1, 'motion', 'isapi', 1500, 'event', '[\"motion\",\"pir\"]', 3, 1000, 9000, NULL),
               (11, 2, 'other', 'manual', 1000, 'manual', '[]', 0, 1000, NULL, 'ann'),
               (12, 1, 'pir', 'isapi', 3000, 'event', '[\"pir\"]', 1, 2000, 4000, NULL),
               (13, 1, 'other', 'continuous', 5000, 'continuous', '[]', 0, 5000, 6000, NULL);
             INSERT INTO recording (camera_id, file, start_90k, end_90k, bytes, event_id) VALUES
               (1, 'a/1.mp4', 90000, 450000, 100, 10), (1, 'a/2.mp4', 450000, 810000, 50, 10);",
        )
        .unwrap();
        (d, c)
    }

    fn ids(v: &[Clip]) -> Vec<u64> {
        v.iter().map(|c| c.id).collect()
    }

    fn f(kinds: &[&str], unreviewed: bool, locked: bool) -> ClipFilter {
        ClipFilter { cameras: Vec::new(), kinds: kinds.iter().map(|s| s.to_string()).collect(), unreviewed, locked }
    }

    #[test]
    fn the_filter_selects_kinds_causes_review_and_locks() {
        let (_d, c) = fixture();
        let none = ClipFilter::default();
        fn sel(filter: &ClipFilter) -> Sel<'_> {
            Sel { cameras: &[1, 2], filter, user: "ann", now_ms: 20_000 }
        }
        let all = list(&c, &sel(&none), Page::default(), 50).unwrap();
        assert_eq!(ids(&all), [13, 12, 11, 10], "newest first by the first frame");
        assert!(all.iter().all(|k| !k.reviewed && !k.locked));
        assert_eq!(ids(&list(&c, &sel(&f(&["pir"], false, false)), Page::default(), 50).unwrap()), [12, 10]);
        assert_eq!(ids(&list(&c, &sel(&f(&["manual", "continuous"], false, false)), Page::default(), 50).unwrap()), [13, 11]);
        assert!(list(&c, &sel(&f(&["nonsense'--"], false, false)), Page::default(), 50).unwrap().is_empty());
        assert_eq!(ids(&list(&c, &Sel { cameras: &[2], ..sel(&none) }, Page::default(), 50).unwrap()), [11]);
        assert!(list(&c, &Sel { cameras: &[], ..sel(&none) }, Page::default(), 50).unwrap().is_empty());
        // review
        assert_eq!(review_ids(&c, &[1, 2], "ann", &[10, 12, 99], true, 5).unwrap(), 2);
        assert_eq!(review_ids(&c, &[1, 2], "ann", &[10], true, 6).unwrap(), 0, "already");
        assert_eq!(review_ids(&c, &[2], "ann", &[13], true, 6).unwrap(), 0, "not a camera of the user");
        assert_eq!(ids(&list(&c, &sel(&f(&[], true, false)), Page::default(), 50).unwrap()), [13, 11]);
        let mine = list(&c, &sel(&none), Page::default(), 50).unwrap();
        assert_eq!(mine.iter().filter(|k| k.reviewed).map(|k| k.id).collect::<Vec<_>>(), [12, 10]);
        let bob = list(&c, &Sel { user: "bob", ..sel(&none) }, Page::default(), 50).unwrap();
        assert!(bob.iter().all(|k| !k.reviewed), "per user");
        assert_eq!(review_ids(&c, &[1, 2], "ann", &[12], false, 7).unwrap(), 1);
        // locks: a file flag, then a range of camera 2 only, an expired one
        assert!(list(&c, &sel(&f(&[], false, true)), Page::default(), 50).unwrap().is_empty());
        c.execute("UPDATE recording SET locked = 1 WHERE file = 'a/2.mp4'", []).unwrap();
        c.execute("INSERT INTO lock (camera_ids, from_ms, to_ms, by_user) VALUES ('[2]', 15000, 16000, 'a')", []).unwrap();
        c.execute("INSERT INTO lock (camera_ids, from_ms, to_ms, by_user, expires_ms) VALUES ('[]', 5500, 5600, 'a', 10)", []).unwrap();
        let locked = list(&c, &sel(&f(&[], false, true)), Page::default(), 50).unwrap();
        assert_eq!(ids(&locked), [11, 10], "the open manual clip reaches into the lock");
        assert!(locked.iter().all(|k| k.locked));
        // thousands of locks
        c.execute_batch(
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 3000)
             INSERT INTO lock (camera_ids, from_ms, to_ms, by_user) SELECT '[1]', 100000 + i, 100000 + i, 'a' FROM n;",
        )
        .unwrap();
        assert_eq!(ids(&list(&c, &sel(&f(&[], false, true)), Page::default(), 50).unwrap()), [11, 10]);
    }

    #[test]
    fn pages_follow_the_cursor_and_next_crosses_days() {
        let (_d, c) = fixture();
        let none = ClipFilter::default();
        let sel = Sel { cameras: &[1, 2], filter: &none, user: "ann", now_ms: 20_000 };
        let p1 = list(&c, &sel, Page::default(), 2).unwrap();
        assert_eq!(ids(&p1), [13, 12]);
        let cur = parse_cursor(&cursor_of(&p1[1])).unwrap();
        assert_eq!(cur, (2000, 12));
        let p2 = list(&c, &sel, Page { cursor: Some(cur), ..Page::default() }, 2).unwrap();
        assert_eq!(ids(&p2), [11, 10], "11 and 10 both start at 1000: by id");
        let p3 = list(&c, &sel, Page { cursor: Some(parse_cursor(&cursor_of(&p2[0])).unwrap()), ..Page::default() }, 2).unwrap();
        assert_eq!(ids(&p3), [10]);
        assert_eq!(ids(&list(&c, &sel, Page { from_ms: Some(2000), to_ms: Some(5000), cursor: None }, 9).unwrap()), [12]);
        assert!(parse_cursor("x.1").is_none() && parse_cursor("12").is_none());
        assert_eq!(next(&c, &sel, 2000, true).unwrap().map(|k| k.id), Some(13));
        assert_eq!(next(&c, &sel, 2000, false).unwrap().map(|k| k.id), Some(11));
        assert_eq!(next(&c, &sel, 999, false).unwrap(), None);
        let pir = f(&["pir"], false, false);
        assert_eq!(next(&c, &Sel { filter: &pir, ..sel.clone() }, 2000, true).unwrap(), None);
        assert_eq!(ids_in(&c, &sel, 1000, 2001).unwrap().len(), 3);
        let k = overlapping(&c, &[1, 2], "ann", 3000, 5000, 20_000).unwrap();
        assert_eq!(ids(&k), [12, 11, 10], "13 starts at 5000 (excluded), 11 is open");
        assert_eq!(k[1].cause, ClipCause::Manual);
        assert_eq!(strongest(&[EventKind::Motion, EventKind::Line, EventKind::Pir]), Some(EventKind::Line));
    }
}
