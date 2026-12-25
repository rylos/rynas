//! The client against the test broker ([`super::test_broker`]) and, when
//! `RYNAS_TEST_MQTT_BROKER` names one (`host:port`, no authentication), a real broker.

use std::sync::Arc;
use std::time::Duration;

use axum::extract::State;
use axum::http::HeaderMap;
use rynas_api_types::surveillance::internal::{AccessFile, AccessUser};
use rynas_api_types::surveillance::{AlertRecord, CameraAddress, CameraInput, EventKind, MqttSettings, MqttState, RecordMode, SettingsOverride};
use serde_json::Value;
use tokio::sync::broadcast;

use super::test_broker::Broker;
use super::*;

const NAS: &str = "0123456789ab";
const JPEG: &[u8] = b"\xff\xd8\xff\xe0 test picture \xff\xd9";

fn as_user(user: &str) -> HeaderMap {
    let mut h = HeaderMap::new();
    h.insert(crate::server::USER_HEADER, user.parse().unwrap());
    h
}

struct Bench {
    _dir: tempfile::TempDir,
    ctx: Ctx,
    bus: broadcast::Sender<Signal>,
    cam: u64,
}

/// A context with an administrator, one enabled camera (quiet timeout 1 s) and the client
/// attached to a test signal bus and a fake snapshot source, settings `s` saved first.
fn bench(s: &MqttSettings) -> Bench {
    let d = tempfile::tempdir().unwrap();
    let ctx = Ctx::new(crate::db::open(&d.path().join(crate::db::FILE)).unwrap(), "9.9.9").unwrap();
    ctx.access.replace(AccessFile { revision: 1, users: vec![AccessUser { name: "admin".into(), groups: Vec::new(), admin: true }, AccessUser { name: "bob".into(), groups: Vec::new(), admin: false }] });
    let cam = {
        let c = ctx.db.lock().unwrap();
        let input = CameraInput {
            name: "Camera one".into(),
            enabled: true,
            address: CameraAddress { host: "198.51.100.7".into(), http_port: 80, ..Default::default() },
            overrides: SettingsOverride { quiet_timeout_s: Some(1), ..Default::default() },
            ..Default::default()
        };
        let id = store::insert(&c, &input).unwrap();
        save(&c, s).unwrap();
        ctx.registry.fill(&c).unwrap();
        id
    };
    let bus = broadcast::channel(64).0;
    let tx = bus.clone();
    let subscribe: SubscribeFn = Arc::new(move || tx.subscribe());
    let snapshot: SnapshotFn = Arc::new(|_| Box::pin(async { Some(Arc::new(JPEG.to_vec())) }));
    ctx.mqtt.attach_with(&ctx, subscribe, snapshot, NAS.into());
    Bench { _dir: d, ctx, bus, cam }
}

fn settings(host: &str, port: u16, base: &str, prefix: &str) -> MqttSettings {
    MqttSettings { enabled: true, host: host.into(), port, base_topic: base.into(), discovery_prefix: prefix.into(), ..Default::default() }
}

fn json(b: &[u8]) -> Value {
    serde_json::from_slice(b).unwrap()
}

async fn until(what: &str, mut f: impl FnMut() -> bool) {
    for _ in 0..100 {
        if f() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("timed out waiting for {what}");
}

#[test]
fn settings_are_checked() {
    let ok = settings("broker.lan", 1883, "rynas/surveillance", "homeassistant");
    assert_eq!(check_settings(&ok), Ok(()));
    for bad in [
        MqttSettings { host: String::new(), ..ok.clone() },
        MqttSettings { host: "a b".into(), ..ok.clone() },
        MqttSettings { host: "user@host".into(), ..ok.clone() },
        MqttSettings { port: 0, ..ok.clone() },
        MqttSettings { base_topic: "a/#".into(), ..ok.clone() },
        MqttSettings { base_topic: "a//b".into(), ..ok.clone() },
        MqttSettings { base_topic: "/a".into(), ..ok.clone() },
        MqttSettings { base_topic: "$SYS/x".into(), ..ok.clone() },
        MqttSettings { discovery_prefix: "home+".into(), ..ok.clone() },
        MqttSettings { discovery_prefix: "rynas/surveillance".into(), ..ok.clone() },
        MqttSettings { username: "a\nb".into(), ..ok.clone() },
    ] {
        assert!(check_settings(&bad).is_err(), "{bad:?}");
    }
    // a disabled client may be saved without a host
    assert_eq!(check_settings(&MqttSettings { enabled: false, host: String::new(), ..ok }), Ok(()));
    assert_eq!(nas_id().len(), 12);
}

/// Discovery, motion on and off (end and quiet timeout), snapshots (rate and alerts), the
/// record mode command, a deleted camera's discovery removed, the last will, the stop.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn discovery_state_commands_and_will() {
    let broker = Broker::start().await;
    // left by a camera deleted while the plugin was away, and an object no longer made
    let stale = format!("homeassistant/binary_sensor/rynas_{NAS}_99/motion/config");
    let old_object = format!("homeassistant/switch/rynas_{NAS}_1/old/config");
    let foreign = "homeassistant/binary_sensor/other_device/motion/config";
    for t in [stale.as_str(), old_object.as_str(), foreign] {
        broker.inject(t, b"{}", true);
    }
    let b = bench(&settings("127.0.0.1", broker.port, "rynas/surveillance", "homeassistant"));
    let id = b.cam;
    let base = format!("rynas/surveillance/{id}");
    let config = |c: &str, o: &str| format!("homeassistant/{c}/rynas_{NAS}_{id}/{o}/config");

    broker.until(10, "online and discovery", |br| br.retained("rynas/surveillance/status").as_deref() == Some(b"online") && br.retained(&config("sensor", "last_event")).is_some() && br.retained(&format!("{base}/motion")).is_some()).await;
    let motion = json(&broker.retained(&config("binary_sensor", "motion")).unwrap());
    assert_eq!(motion["unique_id"], format!("rynas_{NAS}_{id}_motion"));
    assert_eq!(motion["device"]["identifiers"][0], format!("rynas_{NAS}_{id}"));
    assert_eq!(motion["device"]["name"], "Camera one");
    assert_eq!(motion["state_topic"], format!("{base}/motion"));
    assert_eq!(motion["availability_topic"], "rynas/surveillance/status");
    assert_eq!(json(&broker.retained(&config("camera", "snapshot")).unwrap())["topic"], format!("{base}/snapshot"));
    assert_eq!(json(&broker.retained(&config("select", "record_mode")).unwrap())["command_topic"], format!("{base}/record_mode/set"));
    assert_eq!(broker.retained(&format!("{base}/record_mode")).as_deref(), Some(&b"events"[..]));
    assert_eq!(broker.retained(&format!("{base}/motion")).as_deref(), Some(&b"OFF"[..]));
    broker.until(10, "the sweep", |br| br.retained(&stale).is_none() && br.retained(&old_object).is_none()).await;
    assert!(broker.retained(foreign).is_some(), "another device's config is left alone");
    let s = b.ctx.mqtt.status();
    assert_eq!(s.state, MqttState::Connected);
    assert!(!s.password_set);

    // idle: nothing published
    let before = broker.log().len();
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(broker.log().len(), before, "nothing while idle");

    // motion: on, event, last event, snapshot; pulses keep it on; the quiet timeout ends it
    let snap_topic = format!("{base}/snapshot");
    b.bus.send(Signal::Motion { camera: id, kind: EventKind::Motion, active: true, held: false, at_ms: 1_700_000_000_000 }).unwrap();
    broker.until(5, "motion on", |br| br.retained(&format!("{base}/motion")).as_deref() == Some(b"ON") && br.retained(&snap_topic).is_some()).await;
    assert_eq!(broker.retained(&snap_topic).as_deref(), Some(JPEG));
    let ev = broker.log().into_iter().find(|l| l.topic == format!("{base}/event")).unwrap();
    assert!(!ev.retain);
    let ev = json(&ev.payload);
    assert_eq!((ev["active"].as_bool(), ev["kind"].as_str(), ev["camera_id"].as_u64()), (Some(true), Some("motion"), Some(id)));
    let last = json(&broker.retained(&format!("{base}/last_event")).unwrap());
    assert_eq!(last["time"], "2023-11-14T22:13:20Z");
    b.bus.send(Signal::Motion { camera: id, kind: EventKind::Motion, active: true, held: false, at_ms: 1_700_000_000_500 }).unwrap();
    broker.until(5, "motion off after the quiet timeout", |br| br.retained(&format!("{base}/motion")).as_deref() == Some(b"OFF")).await;
    broker.until(5, "the event's end", |br| br.count(&format!("{base}/event")) == 2).await;
    // a new start within 10 s: no new snapshot; an alert: one
    b.bus.send(Signal::Motion { camera: id, kind: EventKind::Line, active: true, held: false, at_ms: 1_700_000_010_000 }).unwrap();
    broker.until(5, "motion on again", |br| br.retained(&format!("{base}/motion")).as_deref() == Some(b"ON")).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(broker.count(&snap_topic), 1);
    let rec = AlertRecord { id: 1, camera_id: id, camera: "Camera one".into(), kind: EventKind::Line, ..Default::default() };
    b.bus.send(Signal::Alert(Arc::new(rec))).unwrap();
    broker.until(5, "the alert's snapshot", |br| br.count(&snap_topic) == 2).await;
    b.bus.send(Signal::Motion { camera: id, kind: EventKind::Line, active: false, held: false, at_ms: 1_700_000_011_000 }).unwrap();
    broker.until(5, "motion off at the end", |br| br.retained(&format!("{base}/motion")).as_deref() == Some(b"OFF")).await;

    // events that report their end: a trigger's pulse and its quiet timeout do not end them,
    // nor does another kind's end
    let send = |kind, active, held| b.bus.send(Signal::Motion { camera: id, kind, active, held, at_ms: 1_700_000_020_000 }).unwrap();
    send(EventKind::Motion, true, true);
    send(EventKind::Pir, true, true);
    send(EventKind::Manual, true, false);
    broker.until(5, "a held motion on", |br| br.retained(&format!("{base}/motion")).as_deref() == Some(b"ON")).await;
    tokio::time::sleep(Duration::from_millis(1300)).await;
    send(EventKind::Motion, false, true);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(broker.retained(&format!("{base}/motion")).as_deref(), Some(&b"ON"[..]), "the PIR still reports");
    send(EventKind::Pir, false, true);
    broker.until(5, "off at the last end", |br| br.retained(&format!("{base}/motion")).as_deref() == Some(b"OFF")).await;
    // a camera disabled during an event: nothing will report its end
    send(EventKind::Motion, true, true);
    broker.until(5, "on before it is disabled", |br| br.retained(&format!("{base}/motion")).as_deref() == Some(b"ON")).await;
    b.ctx.registry.update(id, |e| e.camera.enabled = false);
    b.ctx.mqtt.cameras_changed();
    broker.until(5, "off once disabled", |br| br.retained(&format!("{base}/motion")).as_deref() == Some(b"OFF")).await;
    b.ctx.registry.update(id, |e| e.camera.enabled = true);

    // the record mode: a bad value is ignored, a good one saved, applied and its state retained
    broker.inject(&format!("{base}/record_mode/set"), b"always", false);
    broker.inject("rynas/surveillance/77/record_mode/set", b"off", false);
    broker.inject(&format!("{base}/record_mode/set"), b"continuous", false);
    broker.until(5, "record mode state", |br| br.retained(&format!("{base}/record_mode")).as_deref() == Some(b"continuous")).await;
    assert_eq!(b.ctx.registry.get(id).unwrap().camera.effective.record_mode, RecordMode::Continuous);
    let saved = store::one(&b.ctx.db.lock().unwrap(), id).unwrap().unwrap();
    assert_eq!((saved.overrides.record_mode, saved.overrides.quiet_timeout_s, saved.name.as_str()), (Some(RecordMode::Continuous), Some(1), "Camera one"));
    // a trigger for a camera reaches the pipeline (no recorder here: nothing to see but no harm)
    broker.inject(&format!("{base}/trigger"), b"ON", false);

    // the last will on a cut connection, then the reconnection says online again
    broker.kill();
    broker.until(5, "the last will", |br| br.retained("rynas/surveillance/status").as_deref() == Some(b"offline")).await;
    broker.until(10, "back online", |br| br.retained("rynas/surveillance/status").as_deref() == Some(b"online")).await;

    // a camera deleted: its discovery and states emptied
    {
        let c = b.ctx.db.lock().unwrap();
        store::delete(&c, id).unwrap();
    }
    b.ctx.registry.remove(id);
    b.ctx.mqtt.cameras_changed();
    broker.until(5, "discovery removed", |br| br.retained(&config("binary_sensor", "motion")).is_none() && br.retained(&snap_topic).is_none()).await;
    assert!(broker.retained(&config("select", "record_mode")).is_none());

    // the stop: offline, a clean disconnect
    let published = b.ctx.mqtt.status().published;
    assert!(published > 10, "{published}");
    b.ctx.mqtt.shutdown().await;
    // sent before the stop ends, read by the broker a moment later
    broker.until(5, "offline at the stop", |br| br.retained("rynas/surveillance/status").as_deref() == Some(b"offline")).await;
    broker.until(5, "the disconnect", |br| br.disconnects() >= 1).await;
    assert_eq!(b.ctx.mqtt.status().state, MqttState::Off);
}

/// The routes: administrators only, checked settings, the password set but never shown,
/// settings saved and applied (the client follows a new base topic).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn routes_and_password() {
    let broker = Broker::start().await;
    let b = bench(&MqttSettings::default());
    let ctx = b.ctx.clone();
    assert_eq!(ctx.mqtt.status().state, MqttState::Off);
    assert!(get_settings(State(ctx.clone()), as_user("bob")).await.is_err());
    let r = put_settings(State(ctx.clone()), as_user("bob"), Ok(Json(settings("127.0.0.1", broker.port, "a/b", "homeassistant")))).await;
    assert_eq!(r.err().map(|f| f.0), Some(StatusCode::FORBIDDEN));
    let r = put_settings(State(ctx.clone()), as_user("admin"), Ok(Json(settings("127.0.0.1", broker.port, "a/#", "homeassistant")))).await;
    assert_eq!(r.err().map(|f| f.0), Some(StatusCode::BAD_REQUEST));

    let body = Bytes::from_static(br#"{"password":"broker-secret-1"}"#);
    assert_eq!(secret(State(ctx.clone()), body).await.ok().map(|r| r.status()), Some(StatusCode::NO_CONTENT));
    assert!(secret(State(ctx.clone()), Bytes::from_static(b"{\"password\":7}")).await.is_err());
    let mut s = settings(" 127.0.0.1 ", broker.port, "site/cams", "homeassistant");
    s.username = "nas".into();
    let st = put_settings(State(ctx.clone()), as_user("admin"), Ok(Json(s))).await.ok().unwrap().0;
    assert!(st.password_set);
    assert_eq!(st.settings.host, "127.0.0.1");
    let shown = serde_json::to_string(&get_settings(State(ctx.clone()), as_user("admin")).await.ok().unwrap().0).unwrap();
    assert!(!shown.contains("broker-secret-1"));
    broker.until(10, "online under the new base", |br| br.retained("site/cams/status").as_deref() == Some(b"online") && br.retained(&format!("site/cams/{}/record_mode", b.cam)).is_some()).await;
    // saved in the index
    let saved = load(&ctx.db.lock().unwrap()).unwrap();
    assert_eq!((saved.enabled, saved.base_topic.as_str(), saved.username.as_str()), (true, "site/cams", "nas"));
    assert!(!serde_json::to_string(&saved).unwrap().contains("broker-secret"));

    // turned off: offline, stopped
    let mut off = saved.clone();
    off.enabled = false;
    let st = put_settings(State(ctx.clone()), as_user("admin"), Ok(Json(off))).await.ok().unwrap().0;
    assert_eq!(st.state, MqttState::Off);
    assert_eq!(broker.retained("site/cams/status").as_deref(), Some(&b"offline"[..]));
    // a password removed
    assert!(secret(State(ctx.clone()), Bytes::from_static(b"{}")).await.is_ok());
    assert!(!ctx.mqtt.status().password_set);
    let _ = &b.bus;
}

/// A broker that refuses connections: the state says so and the client keeps trying.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unreachable_broker_is_an_error() {
    let port = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    };
    let b = bench(&settings("127.0.0.1", port, "rynas/surveillance", "homeassistant"));
    until("the error state", || b.ctx.mqtt.status().state == MqttState::Error).await;
    assert!(b.ctx.mqtt.status().error.is_some());
    b.ctx.mqtt.shutdown().await;
    assert_eq!(b.ctx.mqtt.status().state, MqttState::Off);
}

/// Against a real broker when `RYNAS_TEST_MQTT_BROKER=host:port` is set (the bench check):
/// discovery retained, motion on and the snapshot, the select command, offline at the stop.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn real_broker() {
    let Ok(addr) = std::env::var("RYNAS_TEST_MQTT_BROKER") else { return };
    let (host, port) = addr.rsplit_once(':').unwrap();
    let base = "rynastest/surveillance";
    let b = bench(&settings(host, port.parse().unwrap(), base, "homeassistant"));
    until("connected", || b.ctx.mqtt.status().state == MqttState::Connected).await;
    // a watcher on the broker, as Home Assistant would be
    let mut o = rumqttc::MqttOptions::new("rynas-test-watcher", host, port.parse().unwrap());
    o.set_max_packet_size(1 << 20, 1 << 20);
    let (watcher, mut ev) = rumqttc::AsyncClient::new(o, 16);
    watcher.subscribe("homeassistant/+/+/+/config", rumqttc::QoS::AtLeastOnce).await.unwrap();
    watcher.subscribe(format!("{base}/#"), rumqttc::QoS::AtLeastOnce).await.unwrap();
    let seen = Arc::new(std::sync::Mutex::new(std::collections::HashMap::<String, Vec<u8>>::new()));
    let s2 = seen.clone();
    let t = tokio::spawn(async move {
        while let Ok(e) = ev.poll().await {
            if let rumqttc::Event::Incoming(rumqttc::Packet::Publish(p)) = e {
                s2.lock().unwrap().insert(p.topic.clone(), p.payload.to_vec());
            }
        }
    });
    let id = b.cam;
    let has = |t: &str, v: Option<&[u8]>| seen.lock().unwrap().get(t).is_some_and(|x| v.is_none_or(|v| x == v));
    until("discovery", || has(&format!("homeassistant/binary_sensor/rynas_{NAS}_{id}/motion/config"), None)).await;
    b.bus.send(Signal::Motion { camera: id, kind: EventKind::Motion, active: true, held: false, at_ms: now_ms() }).unwrap();
    until("motion on and the snapshot", || has(&format!("{base}/{id}/motion"), Some(b"ON")) && has(&format!("{base}/{id}/snapshot"), Some(JPEG))).await;
    watcher.publish(format!("{base}/{id}/record_mode/set"), rumqttc::QoS::AtLeastOnce, false, "off").await.unwrap();
    until("record mode off", || has(&format!("{base}/{id}/record_mode"), Some(b"off"))).await;
    until("motion off", || has(&format!("{base}/{id}/motion"), Some(b"OFF"))).await;
    b.ctx.mqtt.shutdown().await;
    until("offline", || has(&format!("{base}/status"), Some(b"offline"))).await;
    t.abort();
}
