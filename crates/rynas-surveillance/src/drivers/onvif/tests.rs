//! ONVIF tests: scrubbed fixtures (`tests/fixtures/onvif/`, captured from fakecam.py with the
//! host replaced by 192.0.2.10:8899 and the serial removed) and end-to-end runs against
//! `tools/ui-audit/fakecam.py` (skipped when python3 is missing).

use std::time::Duration;

use rynas_api_types::surveillance::{CameraErrorCode, EventDriver, EventKind, FindingKind, StreamRole, VideoCodec};
use tokio::sync::{mpsc, watch};
use zeroize::Zeroizing;

use super::events::{self, Tuning};
use super::soap;
use super::*;
use crate::drivers::http::testbench::{FakeCam, PASSWORD, USER};
use crate::drivers::{NormalizedEvent, SourceStatus};

fn fixture(name: &str) -> Node {
    let path = format!("{}/tests/fixtures/onvif/{name}", env!("CARGO_MANIFEST_DIR"));
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{path}: {e}"));
    let root = soap::parse(&text).unwrap();
    root.child("Body").and_then(|b| b.children.first()).cloned().unwrap()
}

fn creds(pw: &str) -> Credentials {
    Credentials { username: USER.into(), password: Zeroizing::new(pw.into()) }
}

// --- fixtures ----------------------------------------------------------------------------------

#[test]
fn username_token_digest_matches_the_reference() {
    let nonce: Vec<u8> = (0u8..16).collect();
    let t = token_with(&creds(PASSWORD), &nonce, 1_797_187_625_000);
    // Base64(SHA-1(nonce + "2026-12-13T18:47:05Z" + password)), computed with Python
    assert!(t.contains(">3Ob79n1obPl16q9qmpBX2wa5+Zg=</wsse:Password>"), "{t}");
    assert!(t.contains(">AAECAwQFBgcICQoLDA0ODw==</wsse:Nonce>"));
    assert!(t.contains("<wsu:Created>2026-12-13T18:47:05Z</wsu:Created>"));
    assert!(!t.contains(PASSWORD));
    // Created = NAS clock + the camera's offset
    let t = username_token(&creds(PASSWORD), 1_797_187_625_000, 1_740_000).unwrap();
    assert!(t.contains("<wsu:Created>2026-12-13T19:16:05Z</wsu:Created>"));
    let r = soap::parse(&soap::envelope(Some(&t), "", "<x/>")).unwrap();
    assert_eq!(r.find("Username").unwrap().text, USER);
}

#[test]
fn clock_identity_services_from_fixtures() {
    let t = fixture("abus_system_date_time.xml");
    assert!(t.find("UTCDateTime").and_then(utc_of).is_some());
    let d = fixture("abus_device_information.xml");
    assert_eq!((d.text_at(&["Manufacturer"]), d.text_at(&["Model"])), (Some("ABUS"), Some("TVIP11561")));
    let s = parse_services(&fixture("abus_services.xml"));
    assert_eq!(
        s,
        Services { media: Some("/onvif/media_service".into()), events: Some("/onvif/events_service".into()), media_port: Some(8899) }
    );
    assert_eq!(parse_capabilities(&fixture("abus_capabilities.xml")), s);
    let body = soap::parse(&std::fs::read_to_string(format!("{}/tests/fixtures/onvif/abus_not_authorized.xml", env!("CARGO_MANIFEST_DIR"))).unwrap()).unwrap();
    assert!(soap::fault(body.child("Body").unwrap()).unwrap().is_auth());
    let gone = soap::parse(&std::fs::read_to_string(format!("{}/tests/fixtures/onvif/onvif_resource_unknown.xml", env!("CARGO_MANIFEST_DIR"))).unwrap()).unwrap();
    assert!(soap::fault(gone.child("Body").unwrap()).unwrap().is_unknown_resource());
}

#[test]
fn profiles_give_main_and_sub_with_path_only() {
    let p = parse_profiles(&fixture("abus_profiles.xml"));
    assert_eq!(p.len(), 2);
    let (main, sub) = pick_streams(&p);
    let (main, sub) = (main.unwrap(), sub.unwrap());
    assert_eq!((main.token.as_str(), main.width, main.height, main.codec), ("Profile_1", Some(1280), Some(720), VideoCodec::H264));
    assert_eq!((main.bitrate, main.fps), (Some(2_048_000), Some(25.0)));
    assert_eq!(sub.token, "Profile_2");
    let uri = fixture("abus_stream_uri.xml").find("Uri").unwrap().text.clone();
    assert_eq!(path_and_query(&uri), "/Streaming/Channels/101");
    let snap = fixture("abus_snapshot_uri.xml").find("Uri").unwrap().text.clone();
    assert_eq!((path_and_query(&snap).as_str(), url_port(&snap)), ("/onvif/snapshot?token=Profile_1", Some(8899)));
    // one profile only: no sub stream; an MJPEG profile is never the main one when H.264 exists
    let one = vec![p[0].clone()];
    assert!(pick_streams(&one).1.is_none());
    let mut mixed = p.clone();
    mixed.push(Profile { token: "jpeg".into(), codec: VideoCodec::Mjpeg, width: Some(1920), height: Some(1080), fps: None, bitrate: None, audio: None });
    assert_eq!(pick_streams(&mixed).0.unwrap().token, "Profile_1");
    assert_eq!(url_port("rtsp://[fe80::1]:8554/x"), Some(8554));
    assert_eq!(url_port("http://cam/x"), Some(80));
}

#[test]
fn event_topics_and_notifications_from_fixtures() {
    assert_eq!(events::topic_kinds(&fixture("onvif_event_properties.xml")), vec![EventKind::Motion]);
    let ev = events::notifications(&fixture("onvif_pull_initialized.xml"), 7, 100);
    assert_eq!(ev.len(), 1);
    assert_eq!((ev[0].kind, ev[0].active, ev[0].camera, ev[0].received_at_ms), (EventKind::Motion, false, 7, 100));
    assert!(ev[0].raw.contains("Initialized") && ev[0].camera_time.is_some());
    let on = events::notifications(&fixture("onvif_pull_motion_on.xml"), 7, 1);
    assert_eq!((on.len(), on[0].kind, on[0].active), (1, EventKind::Motion, true));
    assert_eq!(on[0].topic, "tns1:RuleEngine/CellMotionDetector/Motion");
    assert!(!events::notifications(&fixture("onvif_pull_motion_off.xml"), 7, 1)[0].active);
    let alarm = events::notifications(&fixture("onvif_pull_motionalarm.xml"), 7, 1);
    assert_eq!((alarm[0].kind, alarm[0].active), (EventKind::Motion, true));
    assert!(events::notifications(&fixture("onvif_pull_empty.xml"), 7, 1).is_empty());

    let mixed = events::notifications(&fixture("vendor_pull_mixed.xml"), 1, 1);
    let got: Vec<(EventKind, bool)> = mixed.iter().map(|e| (e.kind, e.active)).collect();
    assert_eq!(
        got,
        [(EventKind::Tamper, true), (EventKind::Io, false), (EventKind::Line, true), (EventKind::Field, true), (EventKind::Other, false)],
        "the Deleted property is skipped"
    );
    // only the crossing carries no state: nothing will report its end
    assert_eq!(mixed.iter().map(|e| e.pulse).collect::<Vec<_>>(), [false, false, true, false, false]);
    assert!(!crate::pipeline::held(EventDriver::OnvifPull, &mixed[2]) && crate::pipeline::held(EventDriver::OnvifPull, &mixed[3]));
    assert_eq!(mixed[4].topic, "tnsvendor:RuleEngine/MyRuleDetector/PeopleDetect");
    assert_eq!(events::topic_path("tns1:RuleEngine/CellMotionDetector/Motion//."), "RuleEngine/CellMotionDetector/Motion");
    // Tapo names the kind in the data item, Hikvision's alarm input sits under its own prefix
    let tapo = [("IsLineCross".to_string(), "true".to_string())];
    assert_eq!(events::classify("RuleEngine/CellMotionDetector/LineCross", &tapo).0, EventKind::Line);
    assert_eq!(events::classify(&events::topic_path("tns1:Device/Trigger/tnshik:AlarmIn"), &[]).0, EventKind::Io);
    assert_eq!(events::classify("Device/Trigger/MotionDetector", &[]).0, EventKind::Motion);
    assert_eq!(events::classify("RuleEngine/tnsajax:PirMotionDetector/Detection", &[]).0, EventKind::Pir);
    assert_eq!(events::classify("Device/Trigger/Relay", &[]).0, EventKind::Other);
}

#[test]
fn reference_parameters_are_echoed_and_the_address_keeps_only_its_path() {
    let r = fixture("vendor_create_pull_point_refparams.xml");
    let reference = r.find("SubscriptionReference").unwrap();
    assert_eq!(path_and_query(reference.text_at(&["Address"]).unwrap()), "/onvif/Events/PullSubManager_2026-12-13T18:47:05Z_0");
    let mut refs = String::new();
    for c in &reference.child("ReferenceParameters").unwrap().children {
        c.to_xml(&mut refs);
    }
    assert_eq!(refs, r#"<rp:SubscriptionId xmlns:rp="http://www.example.org/subscription">42</rp:SubscriptionId>"#);
    // asked PT600S, granted 2 min: absolute termination times from now on
    assert!(events::broken_relative(&r, &Tuning::default()));
    assert!(!events::broken_relative(&fixture("onvif_create_pull_point.xml"), &Tuning { termination_s: 60, ..Tuning::default() }));
    let env = soap::envelope(None, &soap::addressing("a", "http://192.0.2.1:80/x", &refs), "<b/>");
    assert_eq!(soap::parse(&env).unwrap().path(&["Header", "SubscriptionId"]).unwrap().text, "42");
}

// --- fakecam -----------------------------------------------------------------------------------

fn http() -> HttpClient {
    HttpClient::new().unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn probe_reads_a_generic_onvif_camera() {
    let Some(cam) = FakeCam::start("onvif", &[]) else { return };
    let http = http();
    let caps = OnvifProbe.probe(&http, &cam.target(Some(PASSWORD))).await.unwrap();
    assert_eq!((caps.identity.vendor.as_str(), caps.identity.model.as_str(), caps.identity.firmware.as_str()), ("BenchCam", "ONVIF-S", "1.0.0"));
    assert_eq!(caps.identity.name, "Driveway", "the name scope from GetScopes");
    let roles: Vec<(StreamRole, &str, Option<u32>)> = caps.streams.iter().map(|s| (s.role, s.url_path.as_str(), s.width)).collect();
    assert_eq!(roles, [(StreamRole::Main, "/main", Some(1280)), (StreamRole::Sub, "/sub", Some(640))]);
    assert_eq!(caps.snapshot_path.as_deref(), Some("/onvif/snapshot?token=Profile_1"));
    assert_eq!(caps.event_sources.len(), 1);
    assert_eq!((caps.event_sources[0].driver, caps.event_sources[0].kinds.as_slice()), (EventDriver::OnvifPull, &[EventKind::Motion][..]));
    assert!(caps.clock_offset_ms.unwrap().abs() < 2_000, "{:?}", caps.clock_offset_ms);
    assert!(caps.findings.is_empty(), "{:?}", caps.findings);
    let jpeg = OnvifProbe.snapshot(&http, &cam.target(Some(PASSWORD))).await.unwrap();
    assert_eq!(&jpeg[..2], &[0xff, 0xd8]);
    let checks = OnvifProbe.checks(&http, &cam.target(Some(PASSWORD)), &Settings::default()).await.unwrap();
    assert!(checks.is_empty(), "{checks:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn probe_reads_the_abus_and_keeps_the_typed_host() {
    let Some(cam) = FakeCam::start("abus", &["--quirk", "abus=wronghost"]) else { return };
    let http = http();
    let caps = OnvifProbe.probe(&http, &cam.target(Some(PASSWORD))).await.unwrap();
    assert_eq!((caps.identity.vendor.as_str(), caps.identity.model.as_str()), ("ABUS", "TVIP11561"));
    let paths: Vec<&str> = caps.streams.iter().map(|s| s.url_path.as_str()).collect();
    assert_eq!(paths, ["/Streaming/Channels/101", "/Streaming/Channels/102"]);
    // the camera announces 192.0.2.10 everywhere: the snapshot still comes from 127.0.0.1
    let jpeg = OnvifProbe.snapshot(&http, &cam.target(Some(PASSWORD))).await.unwrap();
    assert_eq!(&jpeg[..2], &[0xff, 0xd8]);
    // without credentials: the clock only (the ABUS refuses GetDeviceInformation)
    let anon = OnvifProbe.probe(&http, &cam.target(None)).await.unwrap();
    assert!(anon.streams.is_empty() && anon.identity.model.is_empty() && anon.clock_offset_ms.is_some());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_wrong_password_is_refused_and_never_shown() {
    let Some(cam) = FakeCam::start("abus", &[]) else { return };
    let http = http();
    let e = OnvifProbe.probe(&http, &cam.target(Some("wrong-secret-pw"))).await.unwrap_err();
    assert_eq!(e, DriverError::BadCredentials);
    assert!(!format!("{e} {e:?}").contains("wrong-secret-pw"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_token_uses_the_measured_clock_offset() {
    let Some(cam) = FakeCam::start("onvif", &["--clock-offset", "onvif=1740"]) else { return };
    let http = http();
    let target = cam.target(Some(PASSWORD));
    // a token with the NAS clock is refused by the camera (29 min off)
    let raw = HttpRequest::soap(target.onvif_device_url(), soap::envelope(Some(&username_token(target.credentials.as_ref().unwrap(), now_ms(), 0).unwrap()), "", "<tds:GetDeviceInformation/>"));
    let a = http.send(&target, raw).await.unwrap();
    assert!(String::from_utf8_lossy(&a.body).contains("NotAuthorized"));
    // a session that starts with a stale offset measures it again once and goes on
    let mut s = Session::new(&http, &target);
    assert_eq!(s.identity().await.unwrap().model, "ONVIF-S");
    assert!((s.offset_ms - 1_740_000).abs() < 2_000, "{}", s.offset_ms);
    let caps = OnvifProbe.probe(&http, &target).await.unwrap();
    let off = caps.clock_offset_ms.unwrap();
    assert!((off - 1_740_000).abs() < 2_000, "{off}");
    assert!(caps.findings.iter().any(|f| f.kind == FindingKind::ClockOffset && f.value_ms == Some(off)));
}

struct Running {
    events: mpsc::Receiver<NormalizedEvent>,
    status: watch::Receiver<SourceStatus>,
    stop: watch::Sender<bool>,
    task: tokio::task::JoinHandle<Result<(), DriverError>>,
}

fn start_source(target: CameraTarget, tune: Tuning) -> Running {
    let (etx, events) = mpsc::channel(256);
    let (stx, status) = watch::channel(SourceStatus::default());
    let (stop, srx) = watch::channel(false);
    let task = tokio::spawn(async move {
        let sink = EventSink { events: etx, status: stx };
        events::run(&target, &sink, srx, tune).await
    });
    Running { events, status, stop, task }
}

fn quick() -> Tuning {
    Tuning {
        termination_s: 4,
        min_granted_s: 0,
        pull_s: 1,
        cooldown: Duration::from_millis(100),
        backoff_min: Duration::from_millis(200),
        backoff_max: Duration::from_secs(1),
        unsubscribe_budget: Duration::from_secs(3),
    }
}

/// The next event with this state, skipping others; panics after 10 s.
async fn next_event(r: &mut Running, kind: EventKind, active: bool) -> NormalizedEvent {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let e = tokio::time::timeout_at(deadline, r.events.recv()).await.expect("no event in time").expect("source ended");
        if e.kind == kind && e.active == active {
            return e;
        }
    }
}

async fn pullpoints(cam: &FakeCam) -> Vec<String> {
    let st = cam.ctl("").await;
    st["pullpoints"].as_object().map(|m| m.keys().cloned().collect()).unwrap_or_default()
}

async fn wait_until<F: AsyncFnMut() -> bool>(mut f: F) -> bool {
    for _ in 0..100 {
        if f().await {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    false
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pull_point_delivers_renews_resubscribes_and_unsubscribes() {
    let Some(cam) = FakeCam::start("onvif", &["--clock-offset", "onvif=1740"]) else { return };
    let mut r = start_source(cam.target(Some(PASSWORD)), quick());
    // Initialized IsMotion=false first
    next_event(&mut r, EventKind::Motion, false).await;
    assert!(r.status.borrow().subscribed);
    let first = pullpoints(&cam).await;
    assert_eq!(first.len(), 1);

    cam.ctl("motion?on=1").await;
    let on = next_event(&mut r, EventKind::Motion, true).await;
    assert_eq!(on.camera, u64::from(cam.port));
    assert!(on.received_at_ms.abs_diff(now_ms()) < 5_000, "NAS receive time, not the camera's");
    cam.ctl("motion?on=0").await;
    next_event(&mut r, EventKind::Motion, false).await;

    // renewed at half the 4 s termination: the same pull point is still there after 6 s
    tokio::time::sleep(Duration::from_secs(6)).await;
    assert_eq!(pullpoints(&cam).await, first, "renewed, not re-created");

    cam.ctl("quirk?set=motionalarm").await;
    cam.ctl("motion?on=1").await;
    let alarm = next_event(&mut r, EventKind::Motion, true).await;
    assert!(alarm.topic.contains("MotionAlarm"));
    cam.ctl("motion?on=0").await;
    cam.ctl("quirk?set=").await;

    // the camera reboots: pending pull reset, pull point forgotten → a new subscription
    cam.ctl("reboot").await;
    assert!(wait_until(async || { let p = pullpoints(&cam).await; p.len() == 1 && p != first }).await, "re-subscribed after the reboot");
    cam.ctl("motion?on=1").await;
    next_event(&mut r, EventKind::Motion, true).await;
    assert!(r.status.borrow().subscribed);

    r.stop.send(true).unwrap();
    assert_eq!(tokio::time::timeout(Duration::from_secs(10), r.task).await.unwrap().unwrap(), Ok(()));
    assert!(pullpoints(&cam).await.is_empty(), "unsubscribed on stop");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pull_point_on_the_abus_and_none_on_the_foscam() {
    let Some(cam) = FakeCam::start("abus", &[]) else { return };
    let mut r = start_source(cam.target(Some(PASSWORD)), quick());
    next_event(&mut r, EventKind::Motion, false).await;
    cam.ctl("motion?on=1").await;
    next_event(&mut r, EventKind::Motion, true).await;
    r.stop.send(true).unwrap();
    assert_eq!(tokio::time::timeout(Duration::from_secs(10), r.task).await.unwrap().unwrap(), Ok(()));
    assert!(pullpoints(&cam).await.is_empty());

    let Some(fos) = FakeCam::start("foscam", &[]) else { return };
    let r = start_source(fos.target(Some(PASSWORD)), quick());
    let res = tokio::time::timeout(Duration::from_secs(10), r.task).await.unwrap().unwrap();
    assert!(matches!(res, Err(DriverError::Unsupported(_))), "{res:?}");
    assert_eq!(r.status.borrow().error.as_ref().map(|e| e.code), Some(CameraErrorCode::Unsupported));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pull_point_reports_a_wrong_password_without_leaking_it() {
    let Some(cam) = FakeCam::start("onvif", &[]) else { return };
    let mut r = start_source(cam.target(Some("not-the-pass-123")), quick());
    assert!(
        wait_until(async || r.status.borrow().error.as_ref().is_some_and(|e| e.code == CameraErrorCode::BadCredentials)).await,
        "{:?}",
        r.status.borrow()
    );
    let msg = r.status.borrow().error.clone().unwrap().message;
    assert!(!msg.contains("not-the-pass-123"));
    assert!(!r.status.borrow().subscribed);
    // after the gate's refusals: locked out, reported, and the source keeps running (one try
    // per LOCKED_RETRY, the gate answers without asking the camera)
    let locked = tokio::time::timeout(
        Duration::from_secs(30),
        r.status.wait_for(|s| s.error.as_ref().is_some_and(|e| e.code == CameraErrorCode::LockedOut)),
    )
    .await
    .is_ok_and(|w| w.is_ok());
    assert!(locked, "locked out in time: {:?}", r.status.borrow());
    let requests = cam.ctl("").await["requests"].as_u64().unwrap();
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert!(!r.task.is_finished(), "a lock-out does not end the source");
    assert_eq!(cam.ctl("").await["requests"].as_u64().unwrap(), requests, "the locked-out camera is not asked");
    r.stop.send(true).unwrap();
    assert_eq!(tokio::time::timeout(Duration::from_secs(10), &mut r.task).await.unwrap().unwrap(), Ok(()));
    assert!(pullpoints(&cam).await.is_empty());
}
