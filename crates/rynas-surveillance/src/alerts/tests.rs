//! The alerts end to end on an in-process server: flood, snoozes, rights on the history and
//! the snapshots, the feed (order, one reader, expiry, bye), the default rule.

use std::time::Duration;

use axum::http::StatusCode;
use http_body_util::BodyExt;
use rynas_api_types::surveillance::internal::{AccessFile, AccessUser, FeedMsg};
use rynas_api_types::surveillance::{AlertState, EventKind};
use tokio::net::{UnixListener, UnixStream};

use super::*;
use crate::server::USER_HEADER;

const B: &str = "/v1/plugins/surveillance";

struct Bench {
    _dir: tempfile::TempDir,
    sock: std::path::PathBuf,
    ctx: Ctx,
}

/// Cameras 1 "Door" and 2 "Yard" enabled, 3 "Shed" disabled; admin (administrator), ann
/// (alerts on 1 and 2), lea (live only on 1), bob (nothing).
async fn bench() -> Bench {
    let dir = tempfile::tempdir().unwrap();
    let c = crate::db::open(&dir.path().join(crate::db::FILE)).unwrap();
    c.execute_batch(
        "INSERT INTO camera (id, name, host, enabled) VALUES (1, 'Door', '192.0.2.10', 1), (2, 'Yard', '192.0.2.11', 1), (3, 'Shed', '192.0.2.12', 0);
         INSERT INTO perm (camera_id, principal_kind, principal, alerts) VALUES (NULL, 'user', 'ann', 1);
         INSERT INTO perm (camera_id, principal_kind, principal, live) VALUES (1, 'user', 'lea', 1);",
    )
    .unwrap();
    let ctx = Ctx::new(c, "9.9.9").unwrap();
    ctx.registry.fill(&ctx.db.lock().unwrap()).unwrap();
    let user = |n: &str, admin: bool| AccessUser { name: n.into(), groups: vec![], admin };
    ctx.access.replace(AccessFile { revision: 1, users: vec![user("admin", true), user("ann", false), user("lea", false), user("bob", false)] });
    ctx.alerts.set_dir(dir.path().join("alerts"));
    ctx.alerts.attach(&ctx);
    let sock = dir.path().join("s.sock");
    let app = axum::Router::new().merge(routes()).merge(internal_routes()).with_state(ctx.clone());
    let l = UnixListener::bind(&sock).unwrap();
    tokio::spawn(async move { axum::serve(l, app).await });
    Bench { _dir: dir, sock, ctx }
}

async fn send(sock: &std::path::Path, method: &str, path: &str, user: Option<&str>, body: &str) -> axum::http::Response<hyper::body::Incoming> {
    let s = UnixStream::connect(sock).await.unwrap();
    let (mut tx, conn) = hyper::client::conn::http1::handshake(hyper_util::rt::TokioIo::new(s)).await.unwrap();
    tokio::spawn(conn);
    let mut req = axum::http::Request::builder().method(method).uri(format!("{B}/{path}")).header("host", "surveillance").header("content-type", "application/json");
    if let Some(u) = user {
        req = req.header(USER_HEADER, u);
    }
    tx.send_request(req.body(http_body_util::Full::new(axum::body::Bytes::from(body.to_string()))).unwrap()).await.unwrap()
}

async fn call(b: &Bench, method: &str, path: &str, user: &str, body: &str) -> (StatusCode, serde_json::Value) {
    let r = send(&b.sock, method, path, Some(user), body).await;
    let st = r.status();
    let bytes = r.into_body().collect().await.unwrap().to_bytes();
    (st, serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null))
}

/// An open feed: its lines as they come.
struct FeedReader {
    body: hyper::body::Incoming,
    buf: Vec<u8>,
}

impl FeedReader {
    async fn open(b: &Bench) -> Self {
        let r = send(&b.sock, "GET", "internal/feed", None, "").await;
        assert_eq!(r.status(), StatusCode::OK);
        Self { body: r.into_body(), buf: Vec::new() }
    }

    /// The next message; `None` when the feed ended.
    async fn next(&mut self) -> Option<FeedMsg> {
        loop {
            if let Some(i) = self.buf.iter().position(|b| *b == b'\n') {
                let line: Vec<u8> = self.buf.drain(..=i).collect();
                return Some(serde_json::from_slice(&line).unwrap());
            }
            let f = tokio::time::timeout(Duration::from_secs(5), self.body.frame()).await.expect("a feed line in time")?;
            if let Ok(d) = f.unwrap().into_data() {
                self.buf.extend_from_slice(&d);
            }
        }
    }

    async fn alert(&mut self) -> AlertNotice {
        match self.next().await {
            Some(FeedMsg::Alert(n)) => n,
            other => panic!("not an alert: {other:?}"),
        }
    }
}

fn event(camera: u64, at_ms: u64, active: bool) -> NormalizedEvent {
    NormalizedEvent { camera, kind: EventKind::Motion, active, topic: "t".into(), raw: String::new(), received_at_ms: at_ms, camera_time: None, pulse: false }
}

async fn wait_for(what: &str, mut ok: impl AsyncFnMut() -> bool) {
    for _ in 0..250 {
        if ok().await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("timed out waiting for {what}");
}

/// A rule through the route; its id.
async fn rule(b: &Bench, body: serde_json::Value) -> u64 {
    let (st, v) = call(b, "POST", "alerts/rules", "admin", &body.to_string()).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    v["id"].as_u64().unwrap()
}

async fn history(b: &Bench, user: &str, q: &str) -> Vec<serde_json::Value> {
    let (st, v) = call(b, "GET", &format!("alerts/history{q}"), user, "").await;
    assert_eq!(st, StatusCode::OK, "{v}");
    v["alerts"].as_array().unwrap().clone()
}

#[tokio::test]
async fn a_flood_is_one_alert_and_only_enabled_cameras_alert() {
    let b = bench().await;
    // before the default rule there is nothing to fire
    {
        let c = b.ctx.db.lock().unwrap();
        ensure_default_rule(&c).unwrap();
    }
    let mut feed = FeedReader::open(&b).await;
    assert!(matches!(feed.next().await, Some(FeedMsg::Hello { version }) if version == "9.9.9"));
    let mut bus = b.ctx.alerts.subscribe();
    let t0 = now_ms();
    // 20 events in 10 s, each told twice, then its end
    for i in 0..20u64 {
        for (ms, active) in [(0, true), (200, true), (400, false)] {
            b.ctx.alerts.on_event(1, EventDriver::Isapi, &event(1, t0 + i * 500 + ms, active));
        }
    }
    // a disabled camera (walk test) alerts nobody and signals nothing
    b.ctx.alerts.on_event(3, EventDriver::Isapi, &event(3, t0, true));
    let n = feed.alert().await;
    assert_eq!((n.camera_id, n.camera.as_str(), n.recipients.clone(), n.push, n.notify), (1, "Door", vec!["admin".to_string()], true, false));
    assert_eq!(n.link, format!("/surveillance/timeline?cam=1&t={}", n.start_ms));
    wait_for("sent", async || history(&b, "admin", "").await.first().is_some_and(|a| a["state"] == "sent")).await;
    let h = history(&b, "admin", "").await;
    assert_eq!(h.len(), 1, "{h:?}");
    assert_eq!((h[0]["suppressed"].as_u64(), h[0]["state"].as_str(), h[0]["recipients"].as_u64()), (Some(19), Some("sent"), Some(1)));
    assert!(h[0]["sent_ms"].is_u64());
    // signals: all 60 of camera 1, then the alert
    let mut motions = 0;
    let mut alerts = 0;
    while let Ok(s) = bus.try_recv() {
        match s {
            Signal::Motion { camera, .. } => {
                assert_eq!(camera, 1);
                motions += 1;
            }
            Signal::Alert(a) => {
                assert_eq!(a.camera_id, 1);
                alerts += 1;
            }
        }
    }
    assert_eq!((motions, alerts), (60, 1));
    // the folded events reach the index at the daemon's stop
    b.ctx.alerts.shutdown().await;
    assert_eq!(feed.next().await, Some(FeedMsg::Bye));
    assert_eq!(feed.next().await, None);
    let id = h[0]["id"].as_u64().unwrap();
    let s: i64 = b.ctx.db.lock().unwrap().query_row("SELECT suppressed FROM alert WHERE id = ?1", [id as i64], |r| r.get(0)).unwrap();
    assert_eq!(s, 19);
}

#[tokio::test]
async fn events_before_attach_are_ignored() {
    let a = Alerts::default();
    let mut bus = a.subscribe();
    a.on_event(1, EventDriver::Isapi, &event(1, 1, true));
    assert!(bus.try_recv().is_err());
}

#[tokio::test]
async fn a_snooze_silences_one_camera_for_one_user_until_it_ends() {
    let b = bench().await;
    let r = rule(&b, serde_json::json!({"name": "All", "cooldown_s": 0, "audience": {"everyone_with_right": true}})).await;
    let mut feed = FeedReader::open(&b).await;
    feed.next().await;
    // only for themselves, on a camera they get alerts of
    assert_eq!(call(&b, "POST", "alerts/snoozes", "bob", r#"{"camera_id":1,"preset":"m20"}"#).await.0, StatusCode::NOT_FOUND);
    assert_eq!(call(&b, "POST", "alerts/snoozes", "lea", r#"{"camera_id":1,"preset":"m20"}"#).await.0, StatusCode::FORBIDDEN);
    assert_eq!(call(&b, "POST", "alerts/snoozes", "ann", r#"{"camera_id":1,"preset":"m20","everyone":true}"#).await.0, StatusCode::FORBIDDEN);
    assert_eq!(call(&b, "POST", "alerts/snoozes", "ann", r#"{"camera_id":1}"#).await.0, StatusCode::BAD_REQUEST);
    let too_far = now_ms() + 8 * 86_400_000;
    assert_eq!(call(&b, "POST", "alerts/snoozes", "ann", &format!(r#"{{"camera_id":1,"until_ms":{too_far}}}"#)).await.0, StatusCode::BAD_REQUEST);
    let (st, s) = call(&b, "POST", "alerts/snoozes", "ann", r#"{"camera_id":1,"preset":"m20"}"#).await;
    assert_eq!(st, StatusCode::OK, "{s}");
    let left = s["until_ms"].as_u64().unwrap() - now_ms();
    assert!((20 * 60_000 - 5_000..=20 * 60_000).contains(&left), "{left}");
    // the same again replaces it
    let (_, s2) = call(&b, "POST", "alerts/snoozes", "ann", r#"{"camera_id":1,"preset":"h1"}"#).await;
    let (_, list) = call(&b, "GET", "alerts/snoozes", "ann", "").await;
    assert_eq!(list["snoozes"].as_array().unwrap().len(), 1);
    assert_eq!(list["snoozes"][0]["id"], s2["id"]);
    // another user does not see it, nor may delete it
    let (_, other) = call(&b, "GET", "alerts/snoozes", "admin", "").await;
    assert_eq!(other["snoozes"].as_array().unwrap().len(), 0);
    let sid = s2["id"].as_u64().unwrap();
    assert_eq!(call(&b, "DELETE", &format!("alerts/snoozes/{sid}"), "admin", "").await.0, StatusCode::NOT_FOUND);

    let t0 = now_ms();
    b.ctx.alerts.on_event(1, EventDriver::Isapi, &event(1, t0, true));
    let n = feed.alert().await;
    assert_eq!((n.camera_id, n.recipients.clone()), (1, vec!["admin".to_string()]), "ann snoozed camera 1");
    b.ctx.alerts.on_event(2, EventDriver::Isapi, &event(2, t0, true));
    let n = feed.alert().await;
    assert_eq!((n.camera_id, n.recipients.clone()), (2, vec!["admin".to_string(), "ann".into()]), "not camera 2");
    // over: ann gets camera 1 again
    b.ctx.db.lock().unwrap().execute("UPDATE snooze SET until_ms = ?1", [(now_ms() - 1) as i64]).unwrap();
    b.ctx.alerts.on_event(1, EventDriver::Isapi, &event(1, t0 + 1000, true));
    assert_eq!(feed.alert().await.recipients, vec!["admin".to_string(), "ann".into()]);
    // a snooze for everyone: kept here only, nothing on the feed
    let (st, _) = call(&b, "POST", "alerts/snoozes", "admin", r#"{"camera_id":2,"preset":"rest_of_day","everyone":true}"#).await;
    assert_eq!(st, StatusCode::OK);
    b.ctx.alerts.on_event(2, EventDriver::Isapi, &event(2, t0 + 2000, true));
    b.ctx.alerts.on_event(1, EventDriver::Isapi, &event(1, t0 + 2000, true));
    assert_eq!(feed.alert().await.camera_id, 1, "camera 2's alert stayed here");
    wait_for("the snoozed alert", async || history(&b, "admin", "?camera=2").await.first().is_some_and(|a| a["state"] == "snoozed")).await;
    let _ = r;
}

#[tokio::test]
async fn history_and_snapshots_follow_rights() {
    let b = bench().await;
    rule(&b, serde_json::json!({"name": "All", "cooldown_s": 0, "audience": {"admins": true}})).await;
    let t0 = now_ms();
    b.ctx.alerts.on_event(1, EventDriver::Isapi, &event(1, t0, true));
    b.ctx.alerts.on_event(2, EventDriver::Isapi, &event(2, t0, true));
    wait_for("two alerts", async || history(&b, "admin", "").await.len() == 2).await;
    // no reader: they stay pending
    assert!(history(&b, "admin", "").await.iter().all(|a| a["state"] == "pending"));
    let h = history(&b, "admin", "?limit=1").await;
    let (st, page) = call(&b, "GET", "alerts/history?limit=1", "admin", "").await;
    assert_eq!((st, page["next_before"].as_u64()), (StatusCode::OK, h[0]["id"].as_u64()));
    let older = history(&b, "admin", &format!("?before={}", h[0]["id"])).await;
    assert_eq!(older.len(), 1);
    // ann has the right on both, lea and bob on none
    assert_eq!(history(&b, "ann", "").await.len(), 2);
    assert!(history(&b, "lea", "").await.is_empty());
    assert!(history(&b, "bob", "").await.is_empty());
    assert_eq!(call(&b, "GET", "alerts/history?camera=1", "bob", "").await.0, StatusCode::NOT_FOUND);
    assert_eq!(call(&b, "GET", "alerts/history?camera=1", "lea", "").await.0, StatusCode::NOT_FOUND);
    // a snapshot of camera 1's alert, kept as the alerts keep them
    let id1 = history(&b, "admin", "?camera=1").await[0]["id"].as_u64().unwrap();
    let path = b.ctx.alerts.snapshot_path(id1).unwrap();
    keep_snapshot(&path, &[0xff, 0xd8, 0xff, 0xd9]).unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(path.parent().unwrap()).unwrap().permissions().mode() & 0o777, 0o700);
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
    }
    b.ctx.db.lock().unwrap().execute("UPDATE alert SET snapshot = 1 WHERE id = ?1", [id1 as i64]).unwrap();
    for (user, want) in [("admin", StatusCode::OK), ("ann", StatusCode::OK), ("lea", StatusCode::OK), ("bob", StatusCode::NOT_FOUND)] {
        let r = send(&b.sock, "GET", &format!("alerts/{id1}/snapshot.jpg"), Some(user), "").await;
        assert_eq!(r.status(), want, "{user}");
        if want == StatusCode::OK {
            assert_eq!(r.headers()["cache-control"], "private, max-age=86400, immutable");
        }
    }
    assert_eq!(call(&b, "GET", "alerts/999/snapshot.jpg", "admin", "").await.0, StatusCode::NOT_FOUND);
    // resend: nobody reads the feed
    assert_eq!(call(&b, "POST", &format!("alerts/history/{id1}/resend"), "ann", "").await.0, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(call(&b, "POST", &format!("alerts/history/{id1}/resend"), "bob", "").await.0, StatusCode::NOT_FOUND);
    // with a reader: the pending ones first, then the resends (ann: to herself only)
    let mut feed = FeedReader::open(&b).await;
    feed.next().await;
    let (a, c) = (feed.alert().await, feed.alert().await);
    assert!(a.alert_id < c.alert_id && !a.resend);
    let (st, v) = call(&b, "POST", &format!("alerts/history/{id1}/resend"), "ann", "").await;
    assert_eq!((st, v["resent"].as_u64()), (StatusCode::OK, Some(1)), "{v}");
    let n = feed.alert().await;
    assert_eq!((n.alert_id, n.resend, n.recipients.clone(), n.notify, n.snapshot), (id1, true, vec!["ann".to_string()], false, true));
    let (st, _) = call(&b, "POST", &format!("alerts/history/{id1}/resend"), "admin", "").await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(feed.alert().await.recipients, vec!["admin".to_string()]);
}

#[tokio::test]
async fn the_feed_sends_pending_ones_in_order_to_one_reader_and_expires_old_ones() {
    let b = bench().await;
    let now = now_ms();
    {
        let c = b.ctx.db.lock().unwrap();
        for (cam, at) in [(1i64, now - 20 * 60_000), (2, now - 120_000), (1, now - 60_000)] {
            c.execute("INSERT INTO alert (camera_id, camera, kind, at_ms, start_ms, recipients) VALUES (?1, 'X', 'motion', ?2, ?2, '[\"admin\"]')", (cam, at as i64)).unwrap();
        }
    }
    let mut first = FeedReader::open(&b).await;
    assert!(matches!(first.next().await, Some(FeedMsg::Hello { .. })));
    let (a, c) = (first.alert().await, first.alert().await);
    assert_eq!((a.alert_id, c.alert_id), (2, 3), "oldest first, the 20-minute-old one expired");
    wait_for("sent", async || history(&b, "admin", "").await.iter().filter(|a| a["state"] == "sent").count() == 2).await;
    let h = history(&b, "admin", "").await;
    let state = |id: u64| h.iter().find(|x| x["id"] == id).unwrap()["state"].as_str().unwrap().to_string();
    assert_eq!((state(1), state(2), state(3)), ("expired".into(), "sent".into(), "sent".into()));
    // a second reader ends the first, gets nothing again
    let mut second = FeedReader::open(&b).await;
    assert!(matches!(second.next().await, Some(FeedMsg::Hello { .. })));
    assert_eq!(first.next().await, None, "the older reader's feed ended");
    rule(&b, serde_json::json!({"name": "All", "audience": {"admins": true}})).await;
    b.ctx.alerts.on_event(2, EventDriver::Isapi, &event(2, now_ms(), true));
    let n = second.alert().await;
    assert_eq!((n.alert_id, n.camera_id), (4, 2));
    wait_for("sent", async || serde_json::from_value::<AlertState>(history(&b, "admin", "").await[0]["state"].clone()).unwrap() == AlertState::Sent).await;
    b.ctx.alerts.shutdown().await;
    assert_eq!(second.next().await, Some(FeedMsg::Bye));
    // after the stop a new reader is told at once
    let mut late = FeedReader::open(&b).await;
    late.next().await;
    assert_eq!(late.next().await, Some(FeedMsg::Bye));
}

#[tokio::test]
async fn rules_are_checked_and_the_default_one_is_made_once() {
    let b = bench().await;
    let make = || ensure_default_rule(&b.ctx.db.lock().unwrap()).unwrap();
    make();
    make();
    let (st, v) = call(&b, "GET", "alerts/rules", "admin", "").await;
    assert_eq!(st, StatusCode::OK);
    let rules = v["rules"].as_array().unwrap();
    // the camera problems' rule came with the start (the index had cameras), the motion one
    // with the first camera
    assert_eq!(rules.len(), 2);
    let p = &rules[0];
    assert_eq!((p["default"].as_bool(), p["events"].as_bool(), p["problems"].clone(), p["offline_min"].as_u64()), (Some(true), Some(false), serde_json::json!(["offline", "disk_full", "rotation", "limit_reached", "camera_restarted"]), Some(10)));
    let r = &rules[1];
    assert_eq!((r["default"].as_bool(), r["cooldown_s"].as_u64(), r["count"].as_u64(), r["audience"]["admins"].as_bool(), r["push"].as_bool(), r["notify"].as_bool()), (Some(true), Some(60), Some(1), Some(true), Some(true), Some(false)));
    assert_eq!((r["events"].as_bool(), r["problems"].as_array().map(Vec::len)), (Some(true), Some(0)));
    let id = r["id"].as_u64().unwrap();
    assert_eq!(call(&b, "GET", "alerts/rules", "ann", "").await.0, StatusCode::FORBIDDEN);
    assert_eq!(call(&b, "DELETE", &format!("alerts/rules/{id}"), "ann", "").await.0, StatusCode::FORBIDDEN);
    assert_eq!(call(&b, "DELETE", &format!("alerts/rules/{id}"), "admin", "").await.0, StatusCode::NO_CONTENT);
    make();
    assert_eq!(call(&b, "GET", "alerts/rules", "admin", "").await.1["rules"].as_array().unwrap().len(), 1, "not made again");
    for bad in [
        serde_json::json!({"name": "", "audience": {"admins": true}}),
        serde_json::json!({"name": "x".repeat(81), "audience": {"admins": true}}),
        serde_json::json!({"name": "N", "count": 3, "audience": {"admins": true}}),
        serde_json::json!({"name": "N", "count": 101, "window_s": 10, "audience": {"admins": true}}),
        serde_json::json!({"name": "N", "cameras": [9], "audience": {"admins": true}}),
        serde_json::json!({"name": "N", "kinds": ["video_loss"], "audience": {"admins": true}}),
        serde_json::json!({"name": "N", "audience": {"users": ["zed"]}}),
        serde_json::json!({"name": "N", "schedule": {"days": 0}, "audience": {"admins": true}}),
        serde_json::json!({"name": "N", "push": false, "audience": {"admins": true}}),
        serde_json::json!({"name": "N", "events": false, "audience": {"admins": true}}),
        serde_json::json!({"name": "N", "problems": ["online"], "audience": {"admins": true}}),
        serde_json::json!({"name": "N", "problems": ["offline"], "offline_min": 0, "audience": {"admins": true}}),
        serde_json::json!({"name": "N", "problems": ["offline"], "offline_min": 1441, "audience": {"admins": true}}),
    ] {
        assert_eq!(call(&b, "POST", "alerts/rules", "admin", &bad.to_string()).await.0, StatusCode::BAD_REQUEST, "{bad}");
    }
    let id = rule(&b, serde_json::json!({"name": " Night ", "kinds": ["pir", "motion", "pir"], "cameras": [2, 1], "schedule": {"days": 127, "from_min": 1320, "to_min": 360}, "count": 2, "window_s": 30, "audience": {"admins": true}})).await;
    let (st, v) = call(&b, "PUT", &format!("alerts/rules/{id}"), "admin", r#"{"name":"Night 2","enabled":false,"audience":{"admins":true}}"#).await;
    assert_eq!((st, v["name"].as_str(), v["enabled"].as_bool()), (StatusCode::OK, Some("Night 2"), Some(false)));
    let (_, v) = call(&b, "GET", "alerts/rules", "admin", "").await;
    assert_eq!(v["rules"][1]["name"], "Night 2");
    let id = rule(&b, serde_json::json!({"name": "Down", "events": false, "problems": ["disk_full", "offline", "offline"], "offline_min": 3, "audience": {"admins": true}})).await;
    let (_, v) = call(&b, "GET", "alerts/rules", "admin", "").await;
    let made = v["rules"].as_array().unwrap().iter().find(|r| r["id"].as_u64() == Some(id)).unwrap().clone();
    assert_eq!((made["problems"].clone(), made["offline_min"].as_u64()), (serde_json::json!(["disk_full", "offline"]), Some(3)));
    assert_eq!(call(&b, "PUT", "alerts/rules/999", "admin", r#"{"name":"x","audience":{"admins":true}}"#).await.0, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_rule_naming_a_deleted_camera_or_user_can_still_be_changed() {
    let b = bench().await;
    let mut body = serde_json::json!({"name": "Shed", "cameras": [1, 3], "audience": {"users": ["ann", "bob"]}});
    let id = rule(&b, body.clone()).await;
    assert!(b.ctx.registry.remove(3).is_some());
    let user = |n: &str, admin: bool| AccessUser { name: n.into(), groups: vec![], admin };
    b.ctx.access.replace(AccessFile { revision: 2, users: vec![user("admin", true), user("ann", false)] });
    assert_eq!(call(&b, "POST", "alerts/rules", "admin", &body.to_string()).await.0, StatusCode::BAD_REQUEST, "a new rule");
    body["enabled"] = false.into();
    let (st, v) = call(&b, "PUT", &format!("alerts/rules/{id}"), "admin", &body.to_string()).await;
    assert_eq!((st, v["enabled"].as_bool()), (StatusCode::OK, Some(false)), "{v}");
    // others that do not exist are still refused
    body["cameras"] = serde_json::json!([1, 9]);
    assert_eq!(call(&b, "PUT", &format!("alerts/rules/{id}"), "admin", &body.to_string()).await.0, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn the_evaluator_follows_a_deleted_camera() {
    let b = bench().await;
    let both = rule(&b, serde_json::json!({"name": "Both", "cameras": [1, 2], "audience": {"admins": true}})).await;
    let one = rule(&b, serde_json::json!({"name": "Door", "cameras": [1], "audience": {"admins": true}})).await;
    let seen = || b.ctx.alerts.rules_now(&b.ctx).iter().filter(|r| r.id == both || r.id == one).map(|r| (r.rule.cameras.clone(), r.rule.enabled)).collect::<Vec<_>>();
    assert_eq!(seen(), [(vec![1, 2], true), (vec![1], true)]);
    {
        let c = b.ctx.db.lock().unwrap();
        assert!(crate::camera::store::delete(&c, 1).unwrap());
        cameras_gone(&c).unwrap();
        assert!(store::drop_gone_cameras(&c).unwrap().is_empty(), "nothing left to take out");
    }
    assert_eq!(seen(), [(vec![2], true), (vec![], false)]);
}

#[tokio::test]
async fn counts_need_playback() {
    let b = bench().await;
    let (st, v) = call(&b, "GET", "events/counts?bucket=week", "admin", "").await;
    assert_eq!((st, v["rows"].as_array().map(Vec::len)), (StatusCode::OK, Some(12)), "{v}");
    let (st, v) = call(&b, "GET", "events/counts?from=2026-03-01&to=2026-03-14", "admin", "").await;
    assert_eq!((st, v["rows"].as_array().map(Vec::len)), (StatusCode::OK, Some(14)));
    assert_eq!(call(&b, "GET", "events/counts?from=2024-01-01&to=2026-03-14", "admin", "").await.0, StatusCode::BAD_REQUEST);
    assert_eq!(call(&b, "GET", "events/counts?bucket=year", "admin", "").await.0, StatusCode::BAD_REQUEST);
    assert_eq!(call(&b, "GET", "events/counts?camera=1", "bob", "").await.0, StatusCode::NOT_FOUND);
    assert_eq!(call(&b, "GET", "events/counts?camera=1", "lea", "").await.0, StatusCode::FORBIDDEN);
}
