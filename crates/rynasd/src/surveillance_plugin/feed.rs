//! The alerts feed (V5, `docs/surveillance/01-architecture.md` §11 "notify relay",
//! `docs/surveillance/v5-work-packages.md` "The path of an alert").
//!
//! The plugin never calls rynasd: rynasd keeps `GET internal/feed` open on the plugin's socket
//! while the plugin's unit is active (on the test bench, `--dry-system`, while its socket
//! exists) and turns each [`AlertNotice`] into a notification of category `surveillance`
//! (code `surveillance.motion`, key `surveillance:alert:<id>`; quiet unless the rule sends to
//! the other targets) and a direct push to the devices of the users the plugin named
//! ([`rynas_notify::engine::Engine::push_direct_with`]): the plugin already applied its rules,
//! the `alerts` right and the snoozes, so no other device ever gets it. A connection is never
//! made to a stopped unit (it would start it): rynasd waits for the next start
//! ([`wake`], called when the unit becomes active and at rynasd's start). The plugin says
//! [`FeedMsg::Bye`] when it stops.

use std::sync::{Arc, OnceLock};
use std::time::Duration;

use rynas_api_types::notify::{NewEvent, NotifyCategory, NotifySeverity};
use rynas_api_types::surveillance::internal::{AlertNotice, FeedMsg, INTERNAL_FEED};
use rynas_api_types::surveillance::{AlertProblem, EventKind, PLUGIN_ID, SurveillancePush};
use rynas_notify::engine::Engine;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::sync::Notify;

use super::Svc;

/// The notification engine (set by rynasd's start once the engine is open).
static ENGINE: OnceLock<Engine> = OnceLock::new();
/// Woken when the plugin's unit starts and at rynasd's start.
static WAKE: Notify = Notify::const_new();

/// The longest line of the feed.
const LINE_MAX: usize = 64 * 1024;
/// The notification code of an alert (`docs/phase1/plan.md` "Event codes").
pub const CODE: &str = "surveillance.motion";
/// The codes of the camera problems' alerts.
pub const CODE_OFFLINE: &str = "surveillance.offline";
pub const CODE_ONLINE: &str = "surveillance.online";
pub const CODE_DISK_FULL: &str = "surveillance.disk_full";
/// A recordings folder's margin or cap deleted the camera's oldest recordings.
pub const CODE_ROTATION: &str = "surveillance.rotation";
/// The camera stopped recording at its own limit.
pub const CODE_LIMIT_REACHED: &str = "surveillance.limit_reached";
/// rynas restarted the camera: it answered but its video was missing.
pub const CODE_CAMERA_RESTARTED: &str = "surveillance.camera_restarted";
/// A camera restart did not bring its video back.
pub const CODE_RESTART_FAILED: &str = "surveillance.restart_failed";

/// Where alerts go (once).
pub fn set_engine(e: Engine) {
    let _ = ENGINE.set(e);
}

/// The plugin may be connected now (its unit started, or rynasd started).
pub(super) fn wake() {
    WAKE.notify_one();
}

/// How a connection ended.
#[derive(Debug, PartialEq, Eq)]
enum End {
    /// The plugin said it stops.
    Bye,
    /// The stream ended without a word (a crash, or a newer reader took over).
    Closed,
}

/// Follows the feed for as long as rynasd runs.
pub(super) async fn run(svc: Arc<Svc>) {
    let mut backoff = Duration::from_secs(1);
    let mut warned = false;
    loop {
        if !connectable(&svc).await {
            next_start().await;
            continue;
        }
        match follow(&svc).await {
            Ok(End::Bye) => {
                tracing::debug!("surveillance: the plugin stopped: the alerts feed waits for its next start");
                backoff = Duration::from_secs(1);
                warned = false;
                next_start().await;
            }
            Ok(End::Closed) => {
                // a unit that stopped shows up as stopped within this time
                backoff = Duration::from_secs(1);
                tokio::time::sleep(Duration::from_secs(3)).await;
            }
            Err(e) => {
                if !warned {
                    tracing::warn!("surveillance: alerts feed: {e}: trying again");
                    warned = true;
                }
                tokio::time::sleep(backoff).await;
                backoff = (backoff * 2).min(Duration::from_secs(60));
            }
        }
    }
}

/// Waits for the plugin's next start: woken by its unit's start; under `--dry-system` (no unit
/// to watch: the bench runs the plugin by hand) at the latest after a few seconds, to look at
/// its socket again.
async fn next_start() {
    if super::DRY.load(std::sync::atomic::Ordering::SeqCst) {
        let _ = tokio::time::timeout(Duration::from_secs(5), WAKE.notified()).await;
    } else {
        WAKE.notified().await;
    }
}

/// The plugin runs: installed, its socket there, and its unit active (`--dry-system`: the
/// socket is enough; the bench runs the plugin by hand).
async fn connectable(svc: &Svc) -> bool {
    if !svc.paths.socket.exists() || !svc.installed().await {
        return false;
    }
    super::DRY.load(std::sync::atomic::Ordering::SeqCst) || svc.unit.load(std::sync::atomic::Ordering::SeqCst) == super::UNIT_ACTIVE
}

/// One connection: the head, then each line until the end.
async fn follow(svc: &Svc) -> Result<End, String> {
    let s = tokio::net::UnixStream::connect(&svc.paths.socket).await.map_err(|e| format!("{}: {e}", svc.paths.socket.display()))?;
    let mut s = BufReader::new(s);
    let head = format!("GET {INTERNAL_FEED} HTTP/1.1\r\nHost: rynasd\r\nConnection: close\r\nAccept: application/x-ndjson\r\n\r\n");
    s.get_mut().write_all(head.as_bytes()).await.map_err(|e| format!("writing to the plugin: {e}"))?;
    let mut chunked = false;
    let mut status = String::new();
    read_line(&mut s, &mut status).await?;
    if !status.starts_with("HTTP/1.1 200") && !status.starts_with("HTTP/1.0 200") {
        return Err(format!("the plugin answered {}", status.trim()));
    }
    loop {
        let mut h = String::new();
        read_line(&mut s, &mut h).await?;
        let h = h.trim_end();
        if h.is_empty() {
            break;
        }
        if let Some((k, v)) = h.split_once(':')
            && k.trim().eq_ignore_ascii_case("transfer-encoding")
            && v.trim().eq_ignore_ascii_case("chunked")
        {
            chunked = true;
        }
    }
    tracing::info!("surveillance: alerts feed connected");
    let mut body = Body { r: s, chunked, left: 0, done: false };
    let mut buf: Vec<u8> = Vec::new();
    let mut chunk = vec![0u8; 8192];
    loop {
        let n = body.read(&mut chunk).await?;
        if n == 0 {
            return Ok(End::Closed);
        }
        buf.extend_from_slice(&chunk[..n]);
        while let Some(i) = buf.iter().position(|b| *b == b'\n') {
            let line: Vec<u8> = buf.drain(..=i).collect();
            let line = line.trim_ascii();
            if line.is_empty() {
                continue;
            }
            match serde_json::from_slice::<FeedMsg>(line) {
                Ok(FeedMsg::Hello { version }) => tracing::debug!("surveillance: alerts feed of plugin {version}"),
                Ok(FeedMsg::Alert(a)) => {
                    tokio::spawn(deliver(a));
                }
                Ok(FeedMsg::Bye) => return Ok(End::Bye),
                Err(e) => tracing::warn!("surveillance: alerts feed: a line not understood: {e}"),
            }
        }
        if buf.len() > LINE_MAX {
            return Err("a line of the alerts feed is too long".into());
        }
    }
}

async fn read_line<R: tokio::io::AsyncBufRead + Unpin>(r: &mut R, out: &mut String) -> Result<(), String> {
    let n = r.read_line(out).await.map_err(|e| format!("reading the plugin's answer: {e}"))?;
    if n == 0 {
        return Err("the plugin closed the connection".into());
    }
    if out.len() > 8192 {
        return Err("the plugin's answer head is too long".into());
    }
    Ok(())
}

/// The answer's body, chunked or not.
struct Body<R> {
    r: R,
    chunked: bool,
    /// Bytes left in the current chunk.
    left: usize,
    done: bool,
}

impl<R: tokio::io::AsyncBufRead + Unpin> Body<R> {
    /// Some bytes of the body; 0 at its end.
    async fn read(&mut self, out: &mut [u8]) -> Result<usize, String> {
        let io = |e: std::io::Error| format!("reading the alerts feed: {e}");
        if !self.chunked {
            return self.r.read(out).await.map_err(io);
        }
        if self.done {
            return Ok(0);
        }
        if self.left == 0 {
            let mut size = String::new();
            if self.r.read_line(&mut size).await.map_err(io)? == 0 {
                return Ok(0);
            }
            let hex = size.trim().split(';').next().unwrap_or("");
            let n = usize::from_str_radix(hex, 16).map_err(|_| "the alerts feed is not valid chunked data".to_string())?;
            if n == 0 {
                self.done = true;
                return Ok(0);
            }
            if n > LINE_MAX * 16 {
                return Err("a chunk of the alerts feed is too large".into());
            }
            self.left = n;
        }
        let want = out.len().min(self.left);
        let n = self.r.read(&mut out[..want]).await.map_err(io)?;
        if n == 0 {
            return Ok(0);
        }
        self.left -= n;
        if self.left == 0 {
            let mut crlf = String::new();
            self.r.read_line(&mut crlf).await.map_err(io)?;
        }
        Ok(n)
    }
}

/// English words of an event kind (the fallback; clients translate from the code and fields).
fn kind_label(k: EventKind) -> &'static str {
    match k {
        EventKind::Motion => "Motion",
        EventKind::Pir => "Motion (infrared)",
        EventKind::Line => "Line crossing",
        EventKind::Field => "Intrusion",
        EventKind::Tamper => "Tampering",
        EventKind::Io => "Alarm input",
        EventKind::VideoLoss => "Video loss",
        EventKind::Manual => "Manual recording",
        EventKind::Other => "Camera event",
    }
}

/// The kind as the API names it (`motion`, `pir`, …).
fn kind_name(k: EventKind) -> String {
    serde_json::to_value(k).ok().and_then(|v| v.as_str().map(str::to_string)).unwrap_or_else(|| "other".into())
}

/// The notification an alert becomes.
pub fn event_of(a: &AlertNotice) -> NewEvent {
    let (code, severity, title) = match a.problem {
        None | Some(AlertProblem::Other) => (CODE, NotifySeverity::Warning, format!("{}: {}", kind_label(a.kind), a.camera)),
        Some(AlertProblem::Offline) => (CODE_OFFLINE, NotifySeverity::Error, format!("Camera offline: {}", a.camera)),
        Some(AlertProblem::Online) => (CODE_ONLINE, NotifySeverity::Notice, format!("Camera back online: {}", a.camera)),
        Some(AlertProblem::DiskFull) => (CODE_DISK_FULL, NotifySeverity::Error, format!("Recording stopped, the volume is full: {}", a.camera)),
        Some(AlertProblem::Rotation) => (CODE_ROTATION, NotifySeverity::Warning, format!("Oldest recordings deleted to free space: {}", a.camera)),
        Some(AlertProblem::LimitReached) => (CODE_LIMIT_REACHED, NotifySeverity::Error, format!("Recording stopped at the camera's limit: {}", a.camera)),
        Some(AlertProblem::CameraRestarted) => (CODE_CAMERA_RESTARTED, NotifySeverity::Warning, format!("Camera restarted, its video was missing: {}", a.camera)),
        Some(AlertProblem::RestartFailed) => (CODE_RESTART_FAILED, NotifySeverity::Error, format!("Camera restart did not bring the video back: {}", a.camera)),
    };
    let mut ev = rynas_notify::event::oneshot(NotifyCategory::Surveillance, severity, "surveillance", format!("surveillance:alert:{}", a.alert_id), title);
    ev.code = code.into();
    for (k, v) in [
        ("camera", a.camera.clone()),
        ("camera_id", a.camera_id.to_string()),
        ("kind", kind_name(a.kind)),
        ("alert_id", a.alert_id.to_string()),
        ("at_ms", a.at_ms.to_string()),
        ("start_ms", a.start_ms.to_string()),
        ("rule", a.rule.clone()),
        ("link", a.link.clone()),
    ] {
        ev.fields.insert(k.into(), v);
    }
    if a.suppressed > 0 {
        ev.fields.insert("suppressed".into(), a.suppressed.to_string());
    }
    if let Some(p) = a.problem {
        ev.fields.insert("problem".into(), p.as_str().into());
    }
    // the other targets only when the rule asks; the devices get the direct push anyway
    ev.quiet = !a.notify;
    ev
}

/// The push's surveillance part.
pub fn push_of(a: &AlertNotice) -> SurveillancePush {
    SurveillancePush {
        alert_id: a.alert_id,
        camera_id: a.camera_id,
        camera: a.camera.clone(),
        kind: a.kind,
        at_ms: a.at_ms,
        start_ms: a.start_ms,
        snapshot: if a.snapshot { format!("/api/v1/plugins/{PLUGIN_ID}/alerts/{}/snapshot.jpg", a.alert_id) } else { String::new() },
        link: a.link.clone(),
        problem: a.problem,
    }
}

/// One alert: stored as a notification (to the other targets through the rules when the
/// rule asks), then pushed to the named users' devices.
async fn deliver(a: AlertNotice) {
    let Some(engine) = ENGINE.get().cloned() else {
        tracing::warn!("surveillance: alert {} not delivered: notifications are not running", a.alert_id);
        return;
    };
    deliver_with(&engine, a).await;
}

/// [`deliver`] with this engine; returns how many devices accepted the push (tests).
pub async fn deliver_with(engine: &Engine, a: AlertNotice) -> usize {
    let ev = event_of(&a);
    let (e, force) = (engine.clone(), a.resend);
    let stored = tokio::task::spawn_blocking(move || e.ingest(ev, force)).await;
    let n = match stored {
        Ok(Ok(Some(n))) => n,
        Ok(Ok(None)) => {
            tracing::debug!("surveillance: alert {} not stored (a repeat)", a.alert_id);
            return 0;
        }
        Ok(Err(e)) => {
            tracing::warn!("surveillance: alert {}: {e}", a.alert_id);
            return 0;
        }
        Err(e) => {
            tracing::warn!("surveillance: alert {}: {e}", a.alert_id);
            return 0;
        }
    };
    if !a.push || a.recipients.is_empty() {
        return 0;
    }
    let who = a.recipients.clone();
    let sent = engine.push_direct_with(&n, "surveillance", None, Some(push_of(&a)), &|owner| who.iter().any(|u| u == owner)).await;
    tracing::info!("surveillance: alert {} ({}) pushed to {sent} devices", a.alert_id, a.camera);
    sent
}

#[cfg(test)]
mod tests {
    use super::*;

    fn notice() -> AlertNotice {
        AlertNotice {
            alert_id: 12,
            camera_id: 3,
            camera: "Gate".into(),
            kind: EventKind::Pir,
            at_ms: 5_000,
            start_ms: 0,
            rule: "Motion on any camera".into(),
            recipients: vec!["alice".into()],
            push: true,
            notify: false,
            resend: false,
            suppressed: 0,
            snapshot: true,
            link: "/surveillance/timeline?cam=3&t=0".into(),
            problem: None,
        }
    }

    #[test]
    fn an_alert_becomes_a_quiet_surveillance_notification() {
        let ev = event_of(&notice());
        assert_eq!((ev.category, ev.code.as_str(), ev.key.as_deref()), (NotifyCategory::Surveillance, CODE, Some("surveillance:alert:12")));
        assert_eq!(ev.title, "Motion (infrared): Gate");
        assert_eq!(ev.fields["kind"], "pir");
        assert_eq!(ev.fields["camera"], "Gate");
        assert!(!ev.fields.contains_key("suppressed"));
        assert!(ev.quiet, "no other target unless the rule asks");
        assert!(!event_of(&AlertNotice { notify: true, ..notice() }).quiet);
        assert!(!ev.fields.values().any(|v| v.contains("alice")), "recipients never in the fields");
        let p = push_of(&notice());
        assert_eq!(p.snapshot, "/api/v1/plugins/surveillance/alerts/12/snapshot.jpg");
        assert!(push_of(&AlertNotice { snapshot: false, ..notice() }).snapshot.is_empty());
        assert_eq!(p.problem, None);
    }

    #[test]
    fn camera_problems_have_their_own_codes() {
        let down = AlertNotice { problem: Some(AlertProblem::Offline), kind: EventKind::Other, snapshot: false, ..notice() };
        let ev = event_of(&down);
        assert_eq!((ev.code.as_str(), ev.severity, ev.title.as_str(), ev.fields["problem"].as_str()), (CODE_OFFLINE, NotifySeverity::Error, "Camera offline: Gate", "offline"));
        let up = event_of(&AlertNotice { problem: Some(AlertProblem::Online), ..down.clone() });
        assert_eq!((up.code.as_str(), up.severity), (CODE_ONLINE, NotifySeverity::Notice));
        let full = event_of(&AlertNotice { problem: Some(AlertProblem::DiskFull), ..down.clone() });
        assert_eq!(full.code, CODE_DISK_FULL);
        let rot = event_of(&AlertNotice { problem: Some(AlertProblem::Rotation), ..down.clone() });
        assert_eq!((rot.code.as_str(), rot.severity, rot.fields["problem"].as_str()), (CODE_ROTATION, NotifySeverity::Warning, "rotation"));
        let lim = event_of(&AlertNotice { problem: Some(AlertProblem::LimitReached), ..down.clone() });
        assert_eq!((lim.code.as_str(), lim.fields["problem"].as_str()), (CODE_LIMIT_REACHED, "limit_reached"));
        let rs = event_of(&AlertNotice { problem: Some(AlertProblem::CameraRestarted), ..down.clone() });
        assert_eq!((rs.code.as_str(), rs.severity, rs.fields["problem"].as_str()), (CODE_CAMERA_RESTARTED, NotifySeverity::Warning, "camera_restarted"));
        let rf = event_of(&AlertNotice { problem: Some(AlertProblem::RestartFailed), ..down.clone() });
        assert_eq!((rf.code.as_str(), rf.severity), (CODE_RESTART_FAILED, NotifySeverity::Error));
        assert_eq!(push_of(&down).problem, Some(AlertProblem::Offline));
    }

    #[tokio::test]
    async fn chunked_lines_are_split_and_read_to_the_end() {
        // the lines cut across chunks of odd sizes, then the last chunk
        let text: &[u8] = b"{\"type\":\"hello\",\"version\":\"1\"}\n{\"type\":\"bye\"}\n";
        let mut raw = Vec::new();
        for piece in text.chunks(7) {
            raw.extend_from_slice(format!("{:x}\r\n", piece.len()).as_bytes());
            raw.extend_from_slice(piece);
            raw.extend_from_slice(b"\r\n");
        }
        raw.extend_from_slice(b"0\r\n\r\n");
        let mut b = Body { r: BufReader::new(raw.as_slice()), chunked: true, left: 0, done: false };
        let mut all = Vec::new();
        let mut c = [0u8; 4];
        loop {
            let n = b.read(&mut c).await.unwrap();
            if n == 0 {
                break;
            }
            all.extend_from_slice(&c[..n]);
        }
        let lines: Vec<FeedMsg> = all.split(|b| *b == b'\n').filter(|l| !l.is_empty()).map(|l| serde_json::from_slice(l).unwrap()).collect();
        assert_eq!(lines, vec![FeedMsg::Hello { version: "1".into() }, FeedMsg::Bye]);
    }

    #[tokio::test]
    async fn an_alert_is_stored_once_and_again_when_resent() {
        let d = tempfile::tempdir().unwrap();
        let engine = Engine::open(rynas_notify::engine::EngineOptions::new(d.path(), "nas")).unwrap();
        // no devices: stored, nothing pushed
        assert_eq!(deliver_with(&engine, notice()).await, 0);
        let q = rynas_notify::engine::ListQuery::default();
        let list = engine.list(&q).unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!((list[0].category, list[0].code.as_str(), list[0].fields["camera"].as_str()), (NotifyCategory::Surveillance, CODE, "Gate"));
        // the same alert again is a repeat; sent again by hand it is stored again
        let first = list[0].id;
        deliver_with(&engine, notice()).await;
        assert_eq!(engine.list(&q).unwrap()[0].id, first, "a repeat is folded into the first");
        deliver_with(&engine, AlertNotice { resend: true, ..notice() }).await;
        let list = engine.list(&q).unwrap();
        assert!(list.iter().any(|n| n.id > first), "the resend is stored anew: {list:?}");
    }
}
