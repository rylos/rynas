//! The alerts' rows in the index (migration 8): rules, the history, snoozes.

use rusqlite::{Connection, OptionalExtension, params};
use rynas_api_types::surveillance::{AlertProblem, AlertRecord, AlertRule, AlertRuleInput, AlertState, EventKind, Snooze};

use crate::api::recordings::kind_of;

/// History kept: 30 days, at most 2000 alerts.
pub const KEEP_MS: u64 = 30 * 86_400_000;
pub const KEEP_ROWS: u64 = 2000;
/// The meta key marking the default rule as made.
pub const DEFAULT_MADE: &str = "alerts.default_made";
/// The meta key marking the default camera problems rule as made.
pub const PROBLEMS_DEFAULT_MADE: &str = "alerts.problems_default_made";
/// The meta key marking the default problems rule as given the space problems (rotation and
/// the camera limit, 2026-12-15).
pub const SPACE_PROBLEMS_ADDED: &str = "alerts.space_problems_added";
/// The meta key marking the default problems rule as given the camera restarts (2026-12-15).
pub const RESTART_PROBLEMS_ADDED: &str = "alerts.restart_problems_added";
/// The meta key of the open camera problem episodes ([`super::watch::Saved`]).
pub const PROBLEMS: &str = "alerts.problems";

fn e(x: rusqlite::Error) -> String {
    x.to_string()
}

pub fn kind_str(k: EventKind) -> String {
    serde_json::to_value(k).ok().and_then(|v| v.as_str().map(String::from)).unwrap_or_else(|| "other".into())
}

pub fn state_str(s: AlertState) -> &'static str {
    match s {
        AlertState::Pending => "pending",
        AlertState::Sent => "sent",
        AlertState::Snoozed => "snoozed",
        AlertState::NoRecipients => "no_recipients",
        AlertState::Expired => "expired",
        AlertState::Other => "other",
    }
}

fn problem_of(s: Option<String>) -> Option<AlertProblem> {
    s.map(|s| serde_json::from_value(serde_json::Value::String(s)).unwrap_or(AlertProblem::Other))
}

fn state_of(s: &str) -> AlertState {
    serde_json::from_value(serde_json::Value::String(s.into())).unwrap_or(AlertState::Other)
}

/// The timeline's page of a moment.
pub fn link(camera: u64, start_ms: u64) -> String {
    format!("/surveillance/timeline?cam={camera}&t={start_ms}")
}

// --- rules ---------------------------------------------------------------------------------

fn rule_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<(i64, String, i64, bool)> {
    Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
}

fn rule_of((id, body, created, default): (i64, String, i64, bool)) -> Result<AlertRule, String> {
    let rule: AlertRuleInput = serde_json::from_str(&body).map_err(|x| format!("alert rule {id}: {x}"))?;
    Ok(AlertRule { id: id as u64, rule, created_ms: created as u64, default })
}

pub fn rules(c: &Connection) -> Result<Vec<AlertRule>, String> {
    let mut st = c.prepare("SELECT id, body, created_ms, is_default FROM alert_rule ORDER BY id").map_err(e)?;
    let rows = st.query_map([], rule_row).map_err(e)?.collect::<Result<Vec<_>, _>>().map_err(e)?;
    rows.into_iter().map(rule_of).collect()
}

pub fn rule(c: &Connection, id: u64) -> Result<Option<AlertRule>, String> {
    let r = c.query_row("SELECT id, body, created_ms, is_default FROM alert_rule WHERE id = ?1", [id as i64], rule_row).optional().map_err(e)?;
    r.map(rule_of).transpose()
}

pub fn insert_rule(c: &Connection, r: &AlertRuleInput, now: u64, default: bool) -> Result<AlertRule, String> {
    let body = serde_json::to_string(r).map_err(|x| x.to_string())?;
    c.execute("INSERT INTO alert_rule (body, created_ms, is_default) VALUES (?1, ?2, ?3)", params![body, now as i64, default]).map_err(e)?;
    Ok(AlertRule { id: c.last_insert_rowid() as u64, rule: r.clone(), created_ms: now, default })
}

pub fn update_rule(c: &Connection, id: u64, r: &AlertRuleInput) -> Result<Option<AlertRule>, String> {
    let body = serde_json::to_string(r).map_err(|x| x.to_string())?;
    if c.execute("UPDATE alert_rule SET body = ?1 WHERE id = ?2", params![body, id as i64]).map_err(e)? == 0 {
        return Ok(None);
    }
    rule(c, id)
}

pub fn delete_rule(c: &Connection, id: u64) -> Result<bool, String> {
    Ok(c.execute("DELETE FROM alert_rule WHERE id = ?1", [id as i64]).map_err(e)? > 0)
}

/// Takes the cameras that are no more (deleted, or removed with their recordings kept) out of
/// the rules that name them; a rule left without any is switched off, since an empty list means
/// every camera. The rules changed.
pub fn drop_gone_cameras(c: &Connection) -> Result<Vec<AlertRule>, String> {
    let named: Vec<AlertRule> = rules(c)?.into_iter().filter(|r| !r.rule.cameras.is_empty()).collect();
    if named.is_empty() {
        return Ok(Vec::new());
    }
    let mut st = c.prepare("SELECT id FROM camera WHERE removed_ms IS NULL").map_err(e)?;
    let there: Vec<i64> = st.query_map([], |r| r.get(0)).map_err(e)?.collect::<Result<_, _>>().map_err(e)?;
    let mut changed = Vec::new();
    for mut r in named {
        let before = r.rule.cameras.len();
        r.rule.cameras.retain(|id| there.contains(&(*id as i64)));
        if r.rule.cameras.len() == before {
            continue;
        }
        if r.rule.cameras.is_empty() {
            r.rule.enabled = false;
        }
        update_rule(c, r.id, &r.rule)?;
        changed.push(r);
    }
    Ok(changed)
}

/// The default rules, once each (see [`super::ensure_default_rule`]): "Motion on any camera"
/// and "Camera problems" (offline for [`rynas_api_types::surveillance::ALERT_OFFLINE_MIN`]
/// minutes and back online, recording stopped on a full disk), both to the administrators'
/// devices. `motion`: the first one too (with the first camera; the plugin's start makes only
/// the second, for an index older than it). Whether one was made now.
pub fn ensure_default(c: &Connection, now: u64, motion: bool) -> Result<bool, String> {
    let made = |key: &str| -> Result<bool, String> {
        Ok(c.query_row("SELECT value FROM meta WHERE key = ?1", [key], |r| r.get::<_, String>(0)).optional().map_err(e)?.is_some())
    };
    let mark = |key: &str| c.execute("INSERT INTO meta (key, value) VALUES (?1, ?2)", params![key, now.to_string()]).map(|_| ()).map_err(e);
    let admins = rynas_api_types::surveillance::AlertAudience { admins: true, ..Default::default() };
    let mut any = false;
    if motion && !made(DEFAULT_MADE)? {
        let r = AlertRuleInput { name: "Motion on any camera".into(), audience: admins.clone(), ..Default::default() };
        insert_rule(c, &r, now, true)?;
        mark(DEFAULT_MADE)?;
        any = true;
    }
    if !made(PROBLEMS_DEFAULT_MADE)? {
        let r = AlertRuleInput {
            name: "Camera problems".into(),
            audience: admins,
            events: false,
            problems: AlertProblem::RULE.to_vec(),
            cooldown_s: 0,
            ..Default::default()
        };
        insert_rule(c, &r, now, true)?;
        mark(PROBLEMS_DEFAULT_MADE)?;
        mark(SPACE_PROBLEMS_ADDED)?;
        mark(RESTART_PROBLEMS_ADDED)?;
        any = true;
    }
    // an index made before the space problems (2026-12-15): the default problems rule as it
    // was made (offline and disk full) names rotation and the camera limit too, once; a rule
    // the administrator changed stays as it is
    if !made(SPACE_PROBLEMS_ADDED)? {
        let mut st = c.prepare("SELECT id, body FROM alert_rule WHERE is_default != 0").map_err(e)?;
        let rows: Vec<(i64, String)> = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?))).map_err(e)?.collect::<Result<_, _>>().map_err(e)?;
        for (id, body) in rows {
            let Ok(mut r) = serde_json::from_str::<AlertRuleInput>(&body) else { continue };
            let mut had = r.problems.clone();
            had.sort_by_key(|p| p.as_str());
            if !r.events && had == [AlertProblem::DiskFull, AlertProblem::Offline] {
                r.problems = AlertProblem::RULE.to_vec();
                update_rule(c, id as u64, &r)?;
                any = true;
            }
        }
        mark(SPACE_PROBLEMS_ADDED)?;
    }
    // an index made before the camera restarts (2026-12-15): the default problems rule as it
    // was made names them too, once; a rule the administrator changed stays as it is
    if !made(RESTART_PROBLEMS_ADDED)? {
        let mut st = c.prepare("SELECT id, body FROM alert_rule WHERE is_default != 0").map_err(e)?;
        let rows: Vec<(i64, String)> = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?))).map_err(e)?.collect::<Result<_, _>>().map_err(e)?;
        let before = [AlertProblem::DiskFull, AlertProblem::LimitReached, AlertProblem::Offline, AlertProblem::Rotation];
        for (id, body) in rows {
            let Ok(mut r) = serde_json::from_str::<AlertRuleInput>(&body) else { continue };
            let mut had = r.problems.clone();
            had.sort_by_key(|p| p.as_str());
            if !r.events && had == before {
                r.problems = AlertProblem::RULE.to_vec();
                update_rule(c, id as u64, &r)?;
                any = true;
            }
        }
        mark(RESTART_PROBLEMS_ADDED)?;
    }
    Ok(any)
}

/// The open camera problem episodes as saved (empty when none).
pub fn problems(c: &Connection) -> Result<String, String> {
    Ok(c.query_row("SELECT value FROM meta WHERE key = ?1", [PROBLEMS], |r| r.get::<_, String>(0)).optional().map_err(e)?.unwrap_or_default())
}

pub fn set_problems(c: &Connection, json: &str) -> Result<(), String> {
    c.execute("INSERT INTO meta (key, value) VALUES (?1, ?2) ON CONFLICT (key) DO UPDATE SET value = excluded.value", params![PROBLEMS, json]).map(|_| ()).map_err(e)
}

// --- history -------------------------------------------------------------------------------

/// A history row with what the record does not show.
#[derive(Debug, Clone, Default)]
pub struct Row {
    pub rec: AlertRecord,
    pub recipients: Vec<String>,
    pub push: bool,
    pub notify: bool,
}

const COLUMNS: &str = "id, rule_id, rule, camera_id, camera, kind, at_ms, start_ms, snapshot, suppressed, state, sent_ms, recipients, push, notify, resent, problem";

fn row_of(r: &rusqlite::Row<'_>) -> rusqlite::Result<Row> {
    let recipients: Vec<String> = serde_json::from_str(&r.get::<_, String>(12)?).unwrap_or_default();
    let camera_id = r.get::<_, i64>(3)? as u64;
    let start_ms = r.get::<_, i64>(7)? as u64;
    Ok(Row {
        rec: AlertRecord {
            id: r.get::<_, i64>(0)? as u64,
            rule_id: r.get::<_, Option<i64>>(1)?.map(|v| v as u64),
            rule: r.get(2)?,
            camera_id,
            camera: r.get(4)?,
            kind: kind_of(&r.get::<_, String>(5)?),
            at_ms: r.get::<_, i64>(6)? as u64,
            start_ms,
            snapshot: r.get(8)?,
            suppressed: r.get::<_, i64>(9)? as u32,
            state: state_of(&r.get::<_, String>(10)?),
            sent_ms: r.get::<_, Option<i64>>(11)?.map(|v| v as u64),
            recipients: recipients.len() as u32,
            resent: r.get::<_, i64>(15)? as u32,
            link: link(camera_id, start_ms),
            problem: problem_of(r.get::<_, Option<String>>(16)?),
        },
        recipients,
        push: r.get(13)?,
        notify: r.get(14)?,
    })
}

/// Writes a new alert; returns its id and the ids pruned (their snapshots to delete).
pub fn insert_alert(c: &Connection, row: &Row, now: u64) -> Result<(u64, Vec<u64>), String> {
    let a = &row.rec;
    let recipients = serde_json::to_string(&row.recipients).map_err(|x| x.to_string())?;
    let tx = c.unchecked_transaction().map_err(e)?;
    tx.execute(
        "INSERT INTO alert (rule_id, rule, camera_id, camera, kind, at_ms, start_ms, snapshot, suppressed, state, recipients, push, notify, problem) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 0, ?8, ?9, ?10, ?11, ?12, ?13)",
        params![
            a.rule_id.map(|v| v as i64),
            a.rule,
            a.camera_id as i64,
            a.camera,
            kind_str(a.kind),
            a.at_ms as i64,
            a.start_ms as i64,
            a.suppressed as i64,
            state_str(a.state),
            recipients,
            row.push,
            row.notify,
            a.problem.map(AlertProblem::as_str)
        ],
    )
    .map_err(e)?;
    let id = tx.last_insert_rowid() as u64;
    let cut = now.saturating_sub(KEEP_MS) as i64;
    let old: Vec<u64> = {
        let mut st = tx
            .prepare("SELECT id FROM alert WHERE at_ms < ?1 OR id <= (SELECT id FROM alert ORDER BY id DESC LIMIT 1 OFFSET ?2)")
            .map_err(e)?;
        st.query_map(params![cut, KEEP_ROWS as i64], |r| r.get::<_, i64>(0)).map_err(e)?.map(|r| r.map(|v| v as u64)).collect::<Result<_, _>>().map_err(e)?
    };
    for chunk in old.chunks(500) {
        let ids = chunk.iter().map(u64::to_string).collect::<Vec<_>>().join(",");
        tx.execute(&format!("DELETE FROM alert WHERE id IN ({ids})"), []).map_err(e)?;
    }
    tx.commit().map_err(e)?;
    Ok((id, old))
}

pub fn alert(c: &Connection, id: u64) -> Result<Option<Row>, String> {
    c.query_row(&format!("SELECT {COLUMNS} FROM alert WHERE id = ?1"), [id as i64], row_of).optional().map_err(e)
}

/// Newest first, of `cameras` (`None`: every one), ids below `before`.
pub fn history(c: &Connection, cameras: Option<&[u64]>, before: Option<u64>, limit: u32) -> Result<Vec<Row>, String> {
    let mut w = vec!["id < ?1".to_string()];
    if let Some(cams) = cameras {
        if cams.is_empty() {
            return Ok(Vec::new());
        }
        w.push(format!("camera_id IN ({})", cams.iter().map(u64::to_string).collect::<Vec<_>>().join(",")));
    }
    let sql = format!("SELECT {COLUMNS} FROM alert WHERE {} ORDER BY id DESC LIMIT ?2", w.join(" AND "));
    let mut st = c.prepare(&sql).map_err(e)?;
    let before = before.map_or(i64::MAX, |b| b.min(i64::MAX as u64) as i64);
    st.query_map(params![before, limit as i64], row_of).map_err(e)?.collect::<Result<_, _>>().map_err(e)
}

pub fn set_snapshot(c: &Connection, id: u64) -> Result<(), String> {
    c.execute("UPDATE alert SET snapshot = 1 WHERE id = ?1", [id as i64]).map(|_| ()).map_err(e)
}

pub fn set_suppressed(c: &Connection, id: u64, n: u32) -> Result<(), String> {
    c.execute("UPDATE alert SET suppressed = max(suppressed, ?2) WHERE id = ?1", params![id as i64, n as i64]).map(|_| ()).map_err(e)
}

/// Written to the feed at `now`.
pub fn set_sent(c: &Connection, id: u64, now: u64, suppressed: u32) -> Result<(), String> {
    c.execute(
        "UPDATE alert SET state = 'sent', sent_ms = ?2, suppressed = max(suppressed, ?3) WHERE id = ?1",
        params![id as i64, now as i64, suppressed as i64],
    )
    .map(|_| ())
    .map_err(e)
}

pub fn add_resent(c: &Connection, id: u64) -> Result<(), String> {
    c.execute("UPDATE alert SET resent = resent + 1 WHERE id = ?1", [id as i64]).map(|_| ()).map_err(e)
}

/// Pending alerts: those at or after `since` (oldest first), after marking the older ones
/// expired.
pub fn pending(c: &Connection, since: u64) -> Result<Vec<Row>, String> {
    c.execute("UPDATE alert SET state = 'expired' WHERE state = 'pending' AND at_ms < ?1", [since as i64]).map_err(e)?;
    let mut st = c.prepare(&format!("SELECT {COLUMNS} FROM alert WHERE state = 'pending' ORDER BY id")).map_err(e)?;
    st.query_map([], row_of).map_err(e)?.collect::<Result<_, _>>().map_err(e)
}

// --- snoozes -------------------------------------------------------------------------------

fn snooze_of(r: &rusqlite::Row<'_>) -> rusqlite::Result<Snooze> {
    Ok(Snooze {
        id: r.get::<_, i64>(0)? as u64,
        user: r.get(1)?,
        camera_id: r.get::<_, Option<i64>>(2)?.map(|v| v as u64),
        until_ms: r.get::<_, i64>(3)? as u64,
        everyone: r.get(4)?,
        created_ms: r.get::<_, i64>(5)? as u64,
    })
}

/// Snoozes in force at `now`.
pub fn snoozes(c: &Connection, now: u64) -> Result<Vec<Snooze>, String> {
    let mut st = c.prepare("SELECT id, user, camera_id, until_ms, everyone, created_ms FROM snooze WHERE until_ms > ?1 ORDER BY id").map_err(e)?;
    st.query_map([now as i64], snooze_of).map_err(e)?.collect::<Result<_, _>>().map_err(e)
}

pub fn snooze(c: &Connection, id: u64) -> Result<Option<Snooze>, String> {
    c.query_row("SELECT id, user, camera_id, until_ms, everyone, created_ms FROM snooze WHERE id = ?1", [id as i64], snooze_of).optional().map_err(e)
}

/// A new snooze, replacing the user's one of the same camera and scope; expired ones go.
pub fn put_snooze(c: &Connection, user: &str, camera: Option<u64>, everyone: bool, until: u64, now: u64) -> Result<Snooze, String> {
    let tx = c.unchecked_transaction().map_err(e)?;
    tx.execute("DELETE FROM snooze WHERE until_ms <= ?1", [now as i64]).map_err(e)?;
    tx.execute(
        "DELETE FROM snooze WHERE user = ?1 AND ifnull(camera_id, 0) = ?2 AND everyone = ?3",
        params![user, camera.map_or(0, |v| v as i64), everyone],
    )
    .map_err(e)?;
    tx.execute(
        "INSERT INTO snooze (user, camera_id, until_ms, everyone, created_ms) VALUES (?1, ?2, ?3, ?4, ?5)",
        params![user, camera.map(|v| v as i64), until as i64, everyone, now as i64],
    )
    .map_err(e)?;
    let id = tx.last_insert_rowid() as u64;
    tx.commit().map_err(e)?;
    Ok(Snooze { id, user: user.into(), camera_id: camera, until_ms: until, everyone, created_ms: now })
}

pub fn delete_snooze(c: &Connection, id: u64) -> Result<bool, String> {
    Ok(c.execute("DELETE FROM snooze WHERE id = ?1", [id as i64]).map_err(e)? > 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An index made before the space problems: the default problems rule as made gets
    /// rotation and the camera limit, once; one the administrator changed stays.
    #[test]
    fn the_old_default_problems_rule_gets_the_space_problems_once() {
        let d = tempfile::tempdir().unwrap();
        let c = crate::db::open(&d.path().join(crate::db::FILE)).unwrap();
        let old = |p: Vec<AlertProblem>| AlertRuleInput { name: "Camera problems".into(), events: false, problems: p, ..Default::default() };
        let a = insert_rule(&c, &old(vec![AlertProblem::Offline, AlertProblem::DiskFull]), 1, true).unwrap();
        let b = insert_rule(&c, &old(vec![AlertProblem::Offline]), 1, true).unwrap();
        c.execute("INSERT INTO meta (key, value) VALUES (?1, '1')", [PROBLEMS_DEFAULT_MADE]).unwrap();
        assert!(ensure_default(&c, 2, false).unwrap());
        assert_eq!(rule(&c, a.id).unwrap().unwrap().rule.problems, AlertProblem::RULE.to_vec());
        assert_eq!(rule(&c, b.id).unwrap().unwrap().rule.problems, [AlertProblem::Offline]);
        // once: taken away again by the administrator, it stays away
        update_rule(&c, a.id, &old(vec![AlertProblem::Offline, AlertProblem::DiskFull])).unwrap();
        assert!(!ensure_default(&c, 3, false).unwrap());
        assert_eq!(rule(&c, a.id).unwrap().unwrap().rule.problems.len(), 2);
    }

    /// An index made before the camera restarts: the default problems rule as it was gets the
    /// restart alerts, once; one the administrator changed stays.
    #[test]
    fn the_default_problems_rule_gets_the_restarts_once() {
        let d = tempfile::tempdir().unwrap();
        let c = crate::db::open(&d.path().join(crate::db::FILE)).unwrap();
        let old = |p: Vec<AlertProblem>| AlertRuleInput { name: "Camera problems".into(), events: false, problems: p, ..Default::default() };
        let space = vec![AlertProblem::Offline, AlertProblem::DiskFull, AlertProblem::Rotation, AlertProblem::LimitReached];
        let a = insert_rule(&c, &old(space.clone()), 1, true).unwrap();
        let b = insert_rule(&c, &old(vec![AlertProblem::Offline, AlertProblem::Rotation]), 1, true).unwrap();
        for k in [PROBLEMS_DEFAULT_MADE, SPACE_PROBLEMS_ADDED] {
            c.execute("INSERT INTO meta (key, value) VALUES (?1, '1')", [k]).unwrap();
        }
        assert!(ensure_default(&c, 2, false).unwrap());
        let got = rule(&c, a.id).unwrap().unwrap().rule.problems;
        assert!(got.contains(&AlertProblem::CameraRestarted) && got.len() == 5, "{got:?}");
        assert_eq!(rule(&c, b.id).unwrap().unwrap().rule.problems.len(), 2);
        update_rule(&c, a.id, &old(space)).unwrap();
        assert!(!ensure_default(&c, 3, false).unwrap());
        // a new index: the default rule names them from the start
        let d2 = tempfile::tempdir().unwrap();
        let c2 = crate::db::open(&d2.path().join(crate::db::FILE)).unwrap();
        assert!(ensure_default(&c2, 1, false).unwrap());
        assert!(rules(&c2).unwrap().iter().any(|r| r.rule.problems.contains(&AlertProblem::CameraRestarted)));
    }
}
