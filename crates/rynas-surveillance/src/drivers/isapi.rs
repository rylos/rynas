//! The ISAPI family (Hikvision and OEMs such as the home ABUS): `GET /ISAPI/System/deviceInfo`
//! (identity), `/ISAPI/Streaming/channels` (streams), `/ISAPI/Streaming/channels/101/picture`
//! (snapshot), `/ISAPI/Event/triggers`, `/ISAPI/System/Video/inputs/channels/1/motionDetection`
//! and `/ISAPI/Event/schedules/motionDetections/VMD_video1` (setup checks: motion off, empty
//! schedule, "notify surveillance center" unticked), and the event stream
//! `GET /ISAPI/Event/notification/alertStream` (Digest, multipart; parts parsed by local name:
//! `eventType` VMD/PIR/linedetection/fielddetection/tamperdetection/IO/videoloss, `eventState`
//! active/inactive).
//!
//! **Owner: work package C** (also owns [`super::http`]).
//!
//! - [`IsapiProbe`]: identity, streams (`/Streaming/Channels/<n>01` main, `<n>02` sub as RTSP
//!   paths), snapshot, the event offer (the kinds `/ISAPI/Event/triggers` lists; VMD when it
//!   cannot be read), clock offset from the `Date` header, setup findings. Optional documents a
//!   firmware lacks (404, 403) are skipped, never an error. A camera that answers 404 to the
//!   `/ISAPI/…` paths is asked once without the prefix (older firmwares, as pyHik does) and the
//!   answer remembered. Alerts naming another video channel than [`VIDEO_CHANNEL`] are dropped.
//! - [`AlertStream`]: the alert documents are found by their root element's local name in the
//!   byte stream ([`AlertParser`]), so any boundary, content type (`multipart/mixed`,
//!   `x-mixed-replace`), namespace or prefix works, and picture parts between them are skipped.
//!   Many firmwares never send `inactive`: each `active` part is a pulse (`active: true`) that
//!   the state machine's quiet timeout ends. `videoloss inactive` parts are heartbeats (every
//!   10 s in pyHik's recorded stream): they (like every byte) only feed
//!   [`super::SourceStatus::last_alive_ms`]. JSON parts with the same fields (door stations) are
//!   read too. Watchdog: no byte for [`WATCHDOG`] → reconnect; that, or the camera ending a
//!   stream that worked, is not reported as down unless the reconnect fails (as pyHik does).
//!   Failures back off 1 s → 60 s (reset once a part arrives).

use std::time::Duration;

use rynas_api_types::surveillance::{
    CameraDriver, EventDriver, EventKind, EventSourceOffer, FindingKind, FindingLevel, ProbedIdentity, SetupFinding, Settings, StreamInfo, StreamRole, VideoCodec,
};
use tokio::sync::mpsc::error::TrySendError;
use tokio::sync::watch;

use super::http::{AuthMode, HttpAnswer, HttpClient, HttpRequest, redact, transport_error};
use super::{BoxFut, CameraProbe, CameraTarget, Capabilities, Credentials, DriverError, EventSink, EventSource, NormalizedEvent, now_ms};

const DEVICE_INFO: &str = "/ISAPI/System/deviceInfo";
const CHANNELS: &str = "/ISAPI/Streaming/channels";
/// Path of the main stream's snapshot.
pub const SNAPSHOT: &str = "/ISAPI/Streaming/channels/101/picture";
/// The camera's video channel: alerts naming another one are not its own. Every camera has
/// channel 1 (`CameraTarget` has no per-camera channel yet; when it gets one, it goes here).
pub const VIDEO_CHANNEL: u32 = 1;
const TRIGGERS: &str = "/ISAPI/Event/triggers";
const TRIGGERS_CAP: &str = "/ISAPI/Event/triggersCap";
const MOTION: &str = "/ISAPI/System/Video/inputs/channels/1/motionDetection";
const MOTION_SCHEDULE: &str = "/ISAPI/Event/schedules/motionDetections/VMD_video1";
const ALERT_STREAM: &str = "/ISAPI/Event/notification/alertStream";
/// The ports the camera serves each protocol on (`AdminAccessProtocolList`: one
/// `AdminAccessProtocol` per protocol, `protocol` HTTP/HTTPS/DEV_MANAGE/RTSP/…, `portNo`).
const ADMIN_ACCESSES: &str = "/ISAPI/Security/adminAccesses";
/// The camera's restart (`PUT`).
const REBOOT: &str = "/ISAPI/System/reboot";
/// No byte from the event stream for this long: reconnect (heartbeats come every few seconds).
pub const WATCHDOG: Duration = Duration::from_secs(30);
/// A camera clock further off than this is reported (events use the NAS time anyway).
pub const CLOCK_WARN_MS: i64 = 60_000;
const BACKOFF_MIN: Duration = Duration::from_secs(1);
const BACKOFF_MAX: Duration = Duration::from_secs(60);

/// The ISAPI probe.
pub struct IsapiProbe;

impl CameraProbe for IsapiProbe {
    fn driver(&self) -> CameraDriver {
        CameraDriver::Isapi
    }

    fn probe<'a>(&'a self, http: &'a HttpClient, target: &'a CameraTarget) -> BoxFut<'a, Result<Capabilities, DriverError>> {
        Box::pin(async move {
            let r = Reading::read(http, target).await?;
            let kinds = r.kinds();
            let findings = r.findings(&Settings::default());
            // a user that may not read the security settings still gets the channels' port
            let admin = optional(http, target, ADMIN_ACCESSES).await.ok().flatten();
            let rtsp_port = admin.as_ref().and_then(admin_rtsp_port).or(r.rtsp_port);
            Ok(Capabilities {
                rtsp_port,
                identity: r.identity.clone(),
                event_sources: vec![EventSourceOffer { driver: EventDriver::Isapi, kinds }],
                streams: r.channels.iter().map(|c| c.stream.clone()).collect(),
                snapshot_path: Some(isapi_path(target, SNAPSHOT).to_string()),
                clock_offset_ms: r.clock_offset_ms,
                tls_pin: r.tls_pin.clone(),
                findings,
            })
        })
    }

    fn snapshot<'a>(&'a self, http: &'a HttpClient, target: &'a CameraTarget) -> BoxFut<'a, Result<Vec<u8>, DriverError>> {
        Box::pin(async move {
            let a = get(http, target, SNAPSHOT).await?;
            match a.status {
                200 if a.body.starts_with(&[0xff, 0xd8]) => Ok(a.body),
                200 => Err(DriverError::Protocol("the snapshot is not a JPEG".into())),
                404 => Err(DriverError::Unsupported("ISAPI snapshot".into())),
                s => Err(DriverError::Protocol(format!("snapshot answered HTTP {s}"))),
            }
        })
    }

    fn checks<'a>(&'a self, http: &'a HttpClient, target: &'a CameraTarget, settings: &'a Settings) -> BoxFut<'a, Result<Vec<SetupFinding>, DriverError>> {
        Box::pin(async move { Ok(Reading::read(http, target).await?.findings(settings)) })
    }
}

/// One stream channel as the camera configures it.
#[derive(Debug, Clone, PartialEq)]
struct Channel {
    stream: StreamInfo,
    /// Configured key-frame interval, frames (`GovLength`).
    gov_frames: Option<u32>,
}

/// One event trigger: its type and whether "notify surveillance center" is ticked.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Trigger {
    event_type: String,
    center: bool,
}

/// Everything the probe and the checks read from one camera.
#[derive(Debug, Clone, Default)]
struct Reading {
    identity: ProbedIdentity,
    channels: Vec<Channel>,
    /// `None`: the list could not be read.
    triggers: Option<Vec<Trigger>>,
    /// The kinds `triggersCap` lists, read when the trigger list answers a server error.
    cap_kinds: Vec<EventKind>,
    /// `Some(false)`: motion detection is off.
    motion_enabled: Option<bool>,
    /// `Some(n)`: the motion schedule has `n` time blocks.
    schedule_blocks: Option<usize>,
    clock_offset_ms: Option<i64>,
    tls_pin: Option<String>,
    /// The channels' `Transport/rtspPortNo`.
    rtsp_port: Option<u16>,
}

/// The RTSP port of an `AdminAccessProtocolList`: the `portNo` of the `AdminAccessProtocol`
/// whose `protocol` is `RTSP` (not disabled).
fn admin_rtsp_port(doc: &XmlNode) -> Option<u16> {
    doc.descendants("AdminAccessProtocol")
        .into_iter()
        .filter(|p| p.text_of("protocol").is_some_and(|v| v.eq_ignore_ascii_case("RTSP")))
        .filter(|p| !p.text_of("enabled").is_some_and(|v| v.eq_ignore_ascii_case("false")))
        .find_map(|p| p.text_of("portNo").and_then(|v| v.parse::<u16>().ok()).filter(|p| *p != 0))
}

/// The first `Transport/rtspPortNo` of a `StreamingChannelList` (or one `StreamingChannel`).
fn channels_rtsp_port(doc: &XmlNode) -> Option<u16> {
    doc.descendants("rtspPortNo").into_iter().find_map(|n| n.text.trim().parse::<u16>().ok().filter(|p| *p != 0))
}

/// The RTSP port the camera says it serves: [`ADMIN_ACCESSES`] (`protocol` RTSP, `portNo`),
/// else the channels' `Transport/rtspPortNo` (a user that may not read the security settings).
pub async fn rtsp_port(http: &HttpClient, target: &CameraTarget) -> Result<Option<u16>, DriverError> {
    if let Some(p) = optional(http, target, ADMIN_ACCESSES).await?.as_ref().and_then(admin_rtsp_port) {
        return Ok(Some(p));
    }
    Ok(optional(http, target, CHANNELS).await?.as_ref().and_then(channels_rtsp_port))
}

/// Restarts the camera: `PUT /ISAPI/System/reboot` without a body (ISAPI core protocol, the
/// `System/reboot` resource; Home Assistant's hikvision library `pyhik` has no restart, the
/// camera's own web page sends this). The camera answers 200 with a `ResponseStatus` and
/// leaves the network for a minute or two.
pub async fn reboot(http: &HttpClient, target: &CameraTarget) -> Result<(), DriverError> {
    let url = format!("{}{}", target.http_base(), isapi_path(target, REBOOT));
    let req = HttpRequest { method: reqwest::Method::PUT, url, content_type: None, body: Some(Vec::new()), auth: AuthMode::Challenge };
    let a = http.send(target, req).await?;
    match a.status {
        200 => Ok(()),
        403 => Err(DriverError::Protocol("the camera user may not restart the camera (HTTP 403): it needs an administrator account".into())),
        404 | 405 | 501 => Err(DriverError::Unsupported("restart over ISAPI".into())),
        s => Err(DriverError::Protocol(format!("the restart request answered HTTP {s}"))),
    }
}

impl Reading {
    async fn read(http: &HttpClient, target: &CameraTarget) -> Result<Self, DriverError> {
        let sent_at = now_ms();
        let info = get(http, target, DEVICE_INFO).await?;
        if let Some(e) = not_activated(&info) {
            return Err(e);
        }
        let doc = match info.status {
            200 => document(&info).filter(|d| d.name.eq_ignore_ascii_case("DeviceInfo")).ok_or_else(|| DriverError::Unsupported("ISAPI".into()))?,
            404 | 405 | 501 => return Err(DriverError::Unsupported("ISAPI".into())),
            403 => return Err(DriverError::Protocol("the camera user may not read the device information (HTTP 403)".into())),
            s => return Err(DriverError::Protocol(format!("deviceInfo answered HTTP {s}"))),
        };
        let mut r = Reading { identity: identity(&doc), tls_pin: info.tls_pin.clone(), ..Default::default() };
        let mid = (sent_at + now_ms()) / 2;
        r.clock_offset_ms = info.date().and_then(parse_http_date).map(|cam| cam - mid as i64);
        let doc = optional(http, target, CHANNELS).await?;
        r.rtsp_port = doc.as_ref().and_then(channels_rtsp_port);
        r.channels = doc.map(|d| channels(&d)).unwrap_or_default();
        if r.channels.is_empty() {
            r.channels = default_channels();
        }
        let tr = get(http, target, TRIGGERS).await?;
        r.triggers = if tr.status == 200 { document(&tr).map(|d| triggers(&d)) } else { None };
        if (500..600).contains(&tr.status) {
            // Some cameras answer 500 here without storage but still list their events in
            // triggersCap (pyHik `get_event_triggers_from_capabilities`: DS-2CD3366WDV3-I V5.8.22)
            r.cap_kinds = optional(http, target, TRIGGERS_CAP).await?.map(|d| trigger_caps(&d)).unwrap_or_default();
        }
        r.motion_enabled = optional(http, target, MOTION).await?.and_then(|d| d.text_of("enabled").map(|v| !v.eq_ignore_ascii_case("false")));
        if r.motion_enabled != Some(false) {
            r.schedule_blocks = optional(http, target, MOTION_SCHEDULE).await?.map(|d| d.descendants("TimeBlock").len());
        }
        Ok(r)
    }

    /// The event kinds the triggers (or `triggersCap`) list; VMD when neither could be read.
    fn kinds(&self) -> Vec<EventKind> {
        let mut kinds = Vec::new();
        let listed = self.triggers.iter().flatten().map(|t| event_kind(&t.event_type));
        for k in listed.chain(self.cap_kinds.iter().copied()) {
            if !matches!(k, EventKind::VideoLoss | EventKind::Other) && !kinds.contains(&k) {
                kinds.push(k);
            }
        }
        if kinds.is_empty() {
            kinds.push(EventKind::Motion);
        }
        kinds
    }

    fn findings(&self, settings: &Settings) -> Vec<SetupFinding> {
        let finding = |kind, level| SetupFinding { kind, level, stream: None, value_ms: None, limit_ms: None, fixable: false };
        let mut out = Vec::new();
        let has_pir = self.triggers.iter().flatten().any(|t| event_kind(&t.event_type) == EventKind::Pir && t.center);
        if self.motion_enabled == Some(false) {
            out.push(finding(FindingKind::MotionOff, if has_pir { FindingLevel::Warning } else { FindingLevel::Error }));
        }
        if self.schedule_blocks == Some(0) {
            out.push(finding(FindingKind::EmptySchedule, if has_pir { FindingLevel::Warning } else { FindingLevel::Error }));
        }
        if let Some(ts) = &self.triggers {
            let motion: Vec<&Trigger> = ts.iter().filter(|t| matches!(event_kind(&t.event_type), EventKind::Motion | EventKind::Pir)).collect();
            let missing = motion.iter().filter(|t| !t.center).count();
            if missing > 0 {
                out.push(finding(FindingKind::NotifyCenterOff, if missing == motion.len() { FindingLevel::Error } else { FindingLevel::Warning }));
            }
        }
        if let Some(off) = self.clock_offset_ms.filter(|o| o.abs() > CLOCK_WARN_MS) {
            out.push(SetupFinding { value_ms: Some(off), ..finding(FindingKind::ClockOffset, FindingLevel::Info) });
        }
        let pre_ms = i64::from(settings.pre_s) * 1000;
        for c in &self.channels {
            let (Some(gov), Some(fps)) = (c.gov_frames, c.stream.fps.filter(|f| *f > 0.0)) else { continue };
            let gop_ms = (f64::from(gov) * 1000.0 / f64::from(fps)).round() as i64;
            if c.stream.role == settings.record_stream && gop_ms > pre_ms {
                out.push(SetupFinding { stream: Some(c.stream.role), value_ms: Some(gop_ms), limit_ms: Some(pre_ms), ..finding(FindingKind::LongGop, FindingLevel::Warning) });
            }
        }
        if !self.channels.iter().any(|c| c.stream.role == StreamRole::Sub) {
            out.push(finding(FindingKind::NoSubStream, FindingLevel::Info));
        }
        out
    }
}

/// A document a firmware may lack: `None` on 403, 404 and the like, or when it is not XML.
async fn optional(http: &HttpClient, target: &CameraTarget, path: &str) -> Result<Option<XmlNode>, DriverError> {
    let a = get(http, target, path).await?;
    Ok(if a.status == 200 { document(&a) } else { None })
}

/// Cameras known to serve the documents without the `/ISAPI` prefix (`true`) or with it, by
/// [`CameraTarget::http_base`].
fn legacy_paths() -> std::sync::MutexGuard<'static, std::collections::HashMap<String, bool>> {
    static LEGACY: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<String, bool>>> = std::sync::OnceLock::new();
    LEGACY.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner())
}

/// `path` (an `/ISAPI/…` constant) as this camera serves it.
fn isapi_path<'a>(target: &CameraTarget, path: &'a str) -> &'a str {
    match legacy_paths().get(&target.http_base()) {
        Some(true) => path.strip_prefix("/ISAPI").unwrap_or(path),
        _ => path,
    }
}

/// `GET` of an ISAPI document. While it is not known which paths the camera serves, a 404 is
/// tried once more without the `/ISAPI` prefix and the answer remembered: pyHik falls back to
/// `/System/deviceInfo`, `/Event/triggers` and `/Event/notification/alertStream` the same way
/// (hikvision.py `get_device_info`, `get_event_triggers`, `alert_stream`).
async fn get(http: &HttpClient, target: &CameraTarget, path: &str) -> Result<HttpAnswer, DriverError> {
    let base = target.http_base();
    let a = http.send(target, HttpRequest::get(format!("{base}{}", isapi_path(target, path)), AuthMode::Challenge)).await?;
    let known = legacy_paths().get(&base).copied();
    match (known, a.status) {
        (None, 404) => match path.strip_prefix("/ISAPI") {
            Some(old) => {
                let b = http.send(target, HttpRequest::get(format!("{base}{old}"), AuthMode::Challenge)).await?;
                if b.status == 200 {
                    legacy_paths().insert(base, true);
                    return Ok(b);
                }
                Ok(a)
            }
            None => Ok(a),
        },
        (None, 200) => {
            legacy_paths().insert(base, false);
            Ok(a)
        }
        _ => Ok(a),
    }
}

/// A camera never set up answers `notActivated` instead of its device information (Scrypted
/// checks for it before the status: plugins/hikvision/src/probe.ts).
fn not_activated(a: &HttpAnswer) -> Option<DriverError> {
    (a.status != 200 && String::from_utf8_lossy(&a.body).contains("notActivated"))
        .then(|| DriverError::Protocol("the camera is not activated: set its admin password in its own web page first".into()))
}

fn document(a: &HttpAnswer) -> Option<XmlNode> {
    XmlNode::parse(std::str::from_utf8(&a.body).ok()?)
}

fn identity(doc: &XmlNode) -> ProbedIdentity {
    let model = doc.text_of("model").unwrap_or_default().to_string();
    let vendor = match doc.text_of("manufacturer") {
        Some(m) => m.to_string(),
        None => vendor_of(&model).to_string(),
    };
    let firmware = match (doc.text_of("firmwareVersion"), doc.text_of("firmwareReleasedDate")) {
        (Some(v), Some(d)) if d.to_ascii_lowercase().starts_with("build") => format!("{v} {d}"),
        (Some(v), Some(d)) => format!("{v} build {d}"),
        (Some(v), None) => v.to_string(),
        (None, _) => String::new(),
    };
    // `deviceName`: "IP CAMERA" (cameras) or "Embedded Net DVR" (recorders) from the factory
    let name = doc.text_of("deviceName").map(str::trim).filter(|n| !rynas_api_types::surveillance::is_factory_name(n, &vendor, &model)).unwrap_or_default().to_string();
    ProbedIdentity { vendor, model, firmware, name }
}

/// ISAPI cameras without a `manufacturer` field: OEM by model prefix, else Hikvision.
fn vendor_of(model: &str) -> &'static str {
    let m = model.to_ascii_uppercase();
    if ["TVIP", "TVAC", "IPCS", "IPCB"].iter().any(|p| m.starts_with(p)) { "ABUS" } else { "Hikvision" }
}

/// Main (`<n>01`) and sub (`<n>02`) of the first video input.
fn channels(doc: &XmlNode) -> Vec<Channel> {
    let mut found: Vec<(u32, Channel)> = Vec::new();
    for ch in doc.descendants("StreamingChannel") {
        let Some(id) = ch.text_of("id").and_then(|i| i.parse::<u32>().ok()) else { continue };
        if ch.text_of("enabled").is_some_and(|e| e.eq_ignore_ascii_case("false")) {
            continue;
        }
        let role = match id % 100 {
            1 => StreamRole::Main,
            2 => StreamRole::Sub,
            _ => continue,
        };
        let video = ch.child("Video");
        let num = |name: &str| video.and_then(|v| v.text_of(name)).and_then(|t| t.parse::<u32>().ok());
        let codec = match video.and_then(|v| v.text_of("videoCodecType")).map(|c| c.to_ascii_uppercase().replace(['.', '-'], "")) {
            Some(c) if c == "H264" => VideoCodec::H264,
            Some(c) if c == "H265" => VideoCodec::H265,
            Some(c) if c == "MJPEG" => VideoCodec::Mjpeg,
            _ => VideoCodec::Unknown,
        };
        let kbps = if video.and_then(|v| v.text_of("videoQualityControlType")).is_some_and(|t| t.eq_ignore_ascii_case("VBR")) {
            num("vbrUpperCap").or(num("constantBitRate"))
        } else {
            num("constantBitRate").or(num("vbrUpperCap"))
        };
        let stream = StreamInfo {
            role,
            url_path: format!("/Streaming/Channels/{id}"),
            codec,
            width: num("videoResolutionWidth"),
            height: num("videoResolutionHeight"),
            fps: num("maxFrameRate").map(|f| f as f32 / 100.0),
            bitrate: kbps.map(|k| k.saturating_mul(1000)),
            ..Default::default()
        };
        found.push((id, Channel { stream, gov_frames: num("GovLength") }));
    }
    let Some(input) = found.iter().map(|(id, _)| id / 100).min() else { return Vec::new() };
    let mut out: Vec<Channel> = found.into_iter().filter(|(id, _)| id / 100 == input).map(|(_, c)| c).collect();
    out.sort_by_key(|c| c.stream.role == StreamRole::Sub);
    out.dedup_by_key(|c| c.stream.role);
    out
}

/// When the channel list cannot be read: the paths every ISAPI camera serves.
fn default_channels() -> Vec<Channel> {
    [(StreamRole::Main, 101), (StreamRole::Sub, 102)]
        .into_iter()
        .map(|(role, id)| Channel { stream: StreamInfo { role, url_path: format!("/Streaming/Channels/{id}"), ..Default::default() }, gov_frames: None })
        .collect()
}

fn triggers(doc: &XmlNode) -> Vec<Trigger> {
    doc.descendants("EventTrigger")
        .into_iter()
        .filter_map(|t| {
            let event_type = t.text_of("eventType")?.to_string();
            let center = t.descendants("notificationMethod").iter().any(|m| m.text.trim().eq_ignore_ascii_case("center"));
            Some(Trigger { event_type, center })
        })
        .collect()
}

/// The kinds of the `<Name>TriggerCap` children of `triggersCap` (`MotionDetectionTriggerCap`
/// is VMD, as in pyHik's `TRIGGERS_CAP_EVENTS`).
fn trigger_caps(doc: &XmlNode) -> Vec<EventKind> {
    doc.children.iter().filter_map(|c| c.name.strip_suffix("TriggerCap")).map(event_kind).collect()
}

/// The normalized kind of an ISAPI `eventType`.
pub fn event_kind(event_type: &str) -> EventKind {
    match event_type.trim().to_ascii_lowercase().as_str() {
        "vmd" | "motion" | "motiondetection" => EventKind::Motion,
        "pir" | "pira" | "piralarm" => EventKind::Pir,
        "linedetection" | "linecrossing" => EventKind::Line,
        // `regionExiting` as pyHik's SENSOR_MAP has it, `regionExit` as Scrypted's
        // HikvisionCameraEvent matches it (plugins/hikvision/src/hikvision-camera-api.ts)
        "fielddetection" | "regionentrance" | "regionexiting" | "regionexit" | "intrusion" => EventKind::Field,
        "tamperdetection" | "shelteralarm" | "scenechangedetection" | "defocus" => EventKind::Tamper,
        "io" | "alarminput" => EventKind::Io,
        "videoloss" => EventKind::VideoLoss,
        _ => EventKind::Other,
    }
}

/// An IMF-fixdate (`Sun, 06 Nov 1994 08:49:37 GMT`) as Unix ms.
fn parse_http_date(s: &str) -> Option<i64> {
    let parts: Vec<&str> = s.split_whitespace().collect();
    let [_, day, month, year, time, zone] = parts[..] else { return None };
    if !zone.eq_ignore_ascii_case("GMT") && !zone.eq_ignore_ascii_case("UTC") {
        return None;
    }
    let month = ["jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec"].iter().position(|m| month.eq_ignore_ascii_case(m))? as i64 + 1;
    let (day, year): (i64, i64) = (day.parse().ok()?, year.parse().ok()?);
    let hms: Vec<i64> = time.split(':').map(|x| x.parse().ok()).collect::<Option<_>>()?;
    let [h, m, sec] = hms[..] else { return None };
    // days from civil (H. Hinnant)
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (if month > 2 { month - 3 } else { month + 9 }) + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    Some(((days * 86_400) + h * 3600 + m * 60 + sec) * 1000)
}

// --- XML --------------------------------------------------------------------------------------

/// A small element tree by local name (namespaces and prefixes vary between firmwares).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct XmlNode {
    pub name: String,
    pub text: String,
    pub children: Vec<XmlNode>,
}

/// Deepest nesting read (a real answer has under ten levels): the tree is freed recursively, a
/// hostile one must not run the daemon out of stack.
const XML_DEPTH_MAX: usize = 64;

impl XmlNode {
    /// The root element; `None` when `xml` is not well formed or too deep.
    pub fn parse(xml: &str) -> Option<XmlNode> {
        use quick_xml::events::Event;
        let mut reader = quick_xml::Reader::from_str(xml);
        let mut stack: Vec<XmlNode> = Vec::new();
        let name_of = |n: &str| n.to_string();
        loop {
            match reader.read_event().ok()? {
                Event::Start(_) if stack.len() >= XML_DEPTH_MAX => return None,
                Event::Start(e) => stack.push(XmlNode { name: name_of(e.local_name().as_ref()), ..Default::default() }),
                Event::Empty(e) => {
                    let node = XmlNode { name: name_of(e.local_name().as_ref()), ..Default::default() };
                    match stack.last_mut() {
                        Some(p) => p.children.push(node),
                        None => return Some(node),
                    }
                }
                Event::Text(t) => {
                    if let Some(top) = stack.last_mut() {
                        top.text.push_str(&t.xml10_content());
                    }
                }
                Event::CData(t) => {
                    if let Some(top) = stack.last_mut() {
                        top.text.push_str(&t);
                    }
                }
                Event::GeneralRef(r) => {
                    let c = match r.resolve_char_ref().ok()? {
                        Some(c) => Some(c),
                        None => match &*r {
                            "amp" => Some('&'),
                            "lt" => Some('<'),
                            "gt" => Some('>'),
                            "quot" => Some('"'),
                            "apos" => Some('\''),
                            _ => None,
                        },
                    };
                    if let (Some(c), Some(top)) = (c, stack.last_mut()) {
                        top.text.push(c);
                    }
                }
                Event::End(_) => {
                    let node = stack.pop()?;
                    match stack.last_mut() {
                        Some(p) => p.children.push(node),
                        None => return Some(node),
                    }
                }
                Event::Eof => return None,
                _ => {}
            }
        }
    }

    /// The first direct child named `name` (case-insensitive).
    pub fn child(&self, name: &str) -> Option<&XmlNode> {
        self.children.iter().find(|c| c.name.eq_ignore_ascii_case(name))
    }

    /// The trimmed, non-empty text of the first direct child named `name`.
    pub fn text_of(&self, name: &str) -> Option<&str> {
        self.child(name).map(|c| c.text.trim()).filter(|t| !t.is_empty())
    }

    /// Every element named `name` below this one, depth first.
    pub fn descendants(&self, name: &str) -> Vec<&XmlNode> {
        let mut out = Vec::new();
        let mut todo: Vec<&XmlNode> = self.children.iter().rev().collect();
        while let Some(n) = todo.pop() {
            if n.name.eq_ignore_ascii_case(name) {
                out.push(n);
            }
            todo.extend(n.children.iter().rev());
        }
        out
    }
}

// --- alertStream ------------------------------------------------------------------------------

/// One `EventNotificationAlert`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Alert {
    pub event_type: String,
    /// `eventState` is not `inactive`.
    pub active: bool,
    pub date_time: Option<String>,
    /// The video channel it is about (`channelID`, else `dynChannelID`: the order pyHik's
    /// `ID_TYPES` and Scrypted's `listenEvents` read them in), when it says.
    pub channel: Option<u32>,
    pub raw: String,
}

impl Alert {
    fn parse(doc: &str) -> Option<Alert> {
        let n = XmlNode::parse(doc)?;
        Some(Alert {
            event_type: n.text_of("eventType")?.to_string(),
            active: !n.text_of("eventState").is_some_and(|s| s.eq_ignore_ascii_case("inactive")),
            date_time: n.text_of("dateTime").map(str::to_string),
            channel: ["channelID", "dynChannelID"].iter().find_map(|k| n.text_of(k)?.parse().ok()),
            raw: doc.to_string(),
        })
    }

    /// A JSON part with the same fields (door stations and other firmwares send their whole
    /// stream as JSON: pyHik issue #148, its fixture `test/fixtures/alert_stream_json-VDM10.txt`).
    fn from_json(v: &serde_json::Value, raw: &str) -> Option<Alert> {
        let text = |k: &str| v.get(k).and_then(|x| x.as_str()).map(str::trim).filter(|t| !t.is_empty());
        Some(Alert {
            event_type: text("eventType")?.to_string(),
            active: !text("eventState").is_some_and(|s| s.eq_ignore_ascii_case("inactive")),
            date_time: text("dateTime").map(str::to_string),
            channel: ["channelID", "dynChannelID"].iter().find_map(|k| {
                let x = v.get(*k)?;
                x.as_u64().and_then(|c| u32::try_from(c).ok()).or_else(|| x.as_str()?.trim().parse().ok())
            }),
            raw: raw.to_string(),
        })
    }

    /// Whether it is about the camera's video `channel` (an alert that names none is).
    pub fn is_for(&self, channel: u32) -> bool {
        self.channel.is_none_or(|c| c == channel)
    }

    pub fn kind(&self) -> EventKind {
        event_kind(&self.event_type)
    }

    /// `videoloss inactive`: the stream's heartbeat, not an event.
    pub fn is_heartbeat(&self) -> bool {
        self.kind() == EventKind::VideoLoss && !self.active
    }

    /// The normalized event (`None` for a heartbeat), stamped with the NAS time.
    fn to_event(&self, camera: u64, received_at_ms: u64, creds: Option<&Credentials>) -> Option<NormalizedEvent> {
        if self.is_heartbeat() {
            return None;
        }
        Some(NormalizedEvent {
            camera,
            kind: self.kind(),
            active: self.active,
            topic: self.event_type.clone(),
            raw: redact(&self.raw, creds),
            received_at_ms,
            camera_time: self.date_time.clone(),
            pulse: false,
        })
    }
}

/// Bytes kept while an alert document is incomplete.
const ALERT_BUF_MAX: usize = 256 * 1024;
const ALERT_ROOT: &[u8] = b"EventNotificationAlert";
/// Bytes kept while a JSON alert is incomplete (pyHik's `JSON_PART_LIMIT`: real events are a
/// few hundred bytes).
const JSON_PART_MAX: usize = 64 * 1024;

/// Finds the alert documents in the stream's bytes, whatever the multipart framing.
#[derive(Debug, Default)]
pub(crate) struct AlertParser {
    buf: Vec<u8>,
}

impl AlertParser {
    pub fn feed(&mut self, data: &[u8]) -> Vec<Alert> {
        self.buf.extend_from_slice(data);
        let mut out = Vec::new();
        loop {
            // the first alert document, XML or JSON
            let next = match (find_open(&self.buf), find_json_open(&self.buf)) {
                (Some(x), Some(j)) if j < x => Some((j, true)),
                (Some(x), _) => Some((x, false)),
                (None, j) => j.map(|j| (j, true)),
            };
            let Some((start, json)) = next else {
                // keep what could be the beginning of a split start tag (or a line start)
                let keep_from = self.buf.len().saturating_sub(128);
                self.buf.drain(..keep_from);
                break;
            };
            if !json {
                match find_close(&self.buf, start) {
                    Some(end) => {
                        if let Some(a) = std::str::from_utf8(&self.buf[start..end]).ok().and_then(Alert::parse) {
                            out.push(a);
                        }
                        self.buf.drain(..end);
                        continue;
                    }
                    None => {
                        self.buf.drain(..start);
                        if self.buf.len() > ALERT_BUF_MAX {
                            self.buf.clear();
                        }
                        break;
                    }
                }
            }
            let mut it = serde_json::Deserializer::from_slice(&self.buf[start..]).into_iter::<serde_json::Value>();
            match it.next() {
                Some(Ok(v)) => {
                    let end = start + it.byte_offset();
                    if let Some(a) = std::str::from_utf8(&self.buf[start..end]).ok().and_then(|raw| Alert::from_json(&v, raw)) {
                        out.push(a);
                    }
                    self.buf.drain(..end);
                }
                Some(Err(e)) if !e.is_eof() => {
                    // not JSON after all (picture bytes): look past this brace
                    self.buf.drain(..=start);
                }
                _ => {
                    self.buf.drain(..start);
                    if self.buf.len() <= JSON_PART_MAX {
                        break;
                    }
                    // pyHik drops a JSON part over 64 KiB too (JSON_PART_LIMIT)
                    self.buf.drain(..1);
                }
            }
        }
        out
    }
}

fn is_name_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.')
}

/// After `<` or `</` at `i`: the end of an optional `prefix:` and the root name, when they
/// are there.
fn root_name_end(buf: &[u8], i: usize) -> Option<usize> {
    let mut j = i;
    while j < buf.len() && is_name_byte(buf[j]) {
        j += 1;
    }
    let name_at = if j < buf.len() && buf[j] == b':' { j + 1 } else { i };
    let end = name_at + ALERT_ROOT.len();
    (buf.len() > end && &buf[name_at..end] == ALERT_ROOT).then_some(end)
}

/// The `<` of the first alert start tag.
fn find_open(buf: &[u8]) -> Option<usize> {
    (0..buf.len()).filter(|&i| buf[i] == b'<').find(|&i| {
        root_name_end(buf, i + 1).is_some_and(|end| buf[end].is_ascii_whitespace() || buf[end] == b'>')
    })
}

/// Just past the `>` of the matching end tag.
fn find_close(buf: &[u8], from: usize) -> Option<usize> {
    (from..buf.len().saturating_sub(1)).filter(|&i| buf[i] == b'<' && buf[i + 1] == b'/').find_map(|i| {
        let mut end = root_name_end(buf, i + 2)?;
        while end < buf.len() && buf[end].is_ascii_whitespace() {
            end += 1;
        }
        (end < buf.len() && buf[end] == b'>').then_some(end + 1)
    })
}

/// The `{` of the first JSON alert: at the start of a line (as pyHik looks for it), followed
/// by a `"` (or by nothing yet).
fn find_json_open(buf: &[u8]) -> Option<usize> {
    (0..buf.len()).filter(|&i| buf[i] == b'{').find(|&i| {
        let line_start = buf[..i].iter().rev().find(|b| !matches!(b, b' ' | b'\t')).is_none_or(|&b| b == b'\n');
        line_start && buf[i + 1..].iter().find(|b| !b.is_ascii_whitespace()).is_none_or(|&b| b == b'"')
    })
}

/// Events from `alertStream`.
pub struct AlertStream;

impl EventSource for AlertStream {
    fn driver(&self) -> EventDriver {
        EventDriver::Isapi
    }

    fn run<'a>(&'a self, target: &'a CameraTarget, sink: &'a EventSink, stop: watch::Receiver<bool>) -> BoxFut<'a, Result<(), DriverError>> {
        Box::pin(run_alert_stream(target, sink, stop))
    }
}

/// Resolves once `stop` is `true` (or its sender is gone).
async fn stopped(stop: &mut watch::Receiver<bool>) {
    while !*stop.borrow_and_update() {
        if stop.changed().await.is_err() {
            return;
        }
    }
}

async fn run_alert_stream(target: &CameraTarget, sink: &EventSink, mut stop: watch::Receiver<bool>) -> Result<(), DriverError> {
    let http = HttpClient::new()?;
    let mut delay = BACKOFF_MIN;
    let result = loop {
        let ended = tokio::select! {
            r = session(&http, target, sink, &mut delay) => r,
            _ = stopped(&mut stop) => break Ok(()),
        };
        // The pause keeps a camera that ends every stream at once from being hammered.
        if ended.as_ref().is_ok_and(|e| e.is_routine()) {
            tokio::select! {
                _ = tokio::time::sleep(BACKOFF_MIN) => {}
                _ = stopped(&mut stop) => break Ok(()),
            }
            continue;
        }
        // A lock-out is not the end: the login gate lets one try through every 30 min (it
        // answers `LockedOut` without asking the camera until then), as pyHik keeps its stream.
        let fatal = matches!(ended, Err(DriverError::Unsupported(_) | DriverError::NoCredentials | DriverError::CertificateChanged { .. }));
        let now = now_ms();
        sink.status.send_modify(|s| {
            s.subscribed = false;
            s.down_since_ms.get_or_insert(now);
            s.error = Some(match &ended {
                Err(e) => e.to_api(),
                Ok(_) => DriverError::Unreachable("the camera closed the event stream".into()).to_api(),
            });
        });
        if fatal {
            break ended.map(|_| ());
        }
        tokio::select! {
            _ = tokio::time::sleep(delay) => {}
            _ = stopped(&mut stop) => break Ok(()),
        }
        delay = (delay * 2).min(BACKOFF_MAX);
    };
    sink.status.send_modify(|s| s.subscribed = false);
    result
}

/// One connection: returns how the open stream ended (an error when it could not be opened or
/// broke).
async fn session(http: &HttpClient, target: &CameraTarget, sink: &EventSink, delay: &mut Duration) -> Result<Ended, DriverError> {
    let creds = target.credentials.as_ref();
    let base = target.http_base();
    let open = |path: &str| http.stream(target, HttpRequest::get(format!("{base}{path}"), AuthMode::Challenge));
    let mut resp = open(isapi_path(target, ALERT_STREAM)).await?;
    // the path without `/ISAPI` once, as in [`get`] (pyHik `alert_stream`)
    if resp.status().as_u16() == 404 && !legacy_paths().contains_key(&base) {
        drop(resp);
        resp = open(ALERT_STREAM.trim_start_matches("/ISAPI")).await?;
        if resp.status().as_u16() == 200 {
            legacy_paths().insert(base.clone(), true);
        }
    }
    match resp.status().as_u16() {
        200 => {}
        404 | 405 | 501 => return Err(DriverError::Unsupported("ISAPI alertStream".into())),
        // the user right Home Assistant's Hikvision page names for the event stream
        403 => return Err(DriverError::Protocol("the camera user may not open the event stream (HTTP 403): give it the right \"Remote: Notify Surveillance Center/Trigger Alarm Output\"".into())),
        s => return Err(DriverError::Protocol(format!("alertStream answered HTTP {s}"))),
    }
    let camera = target.camera_id.unwrap_or(0);
    let mut last_mark = now_ms();
    sink.status.send_modify(|s| {
        s.subscribed = true;
        s.last_alive_ms = Some(last_mark);
        s.down_since_ms = None;
        s.error = None;
    });
    let mut parser = AlertParser::default();
    let mut parts = false;
    loop {
        let chunk = match tokio::time::timeout(WATCHDOG, resp.chunk()).await {
            Err(_) => return Ok(Ended::Silent),
            Ok(Err(e)) => return Err(transport_error(e, creds)),
            Ok(Ok(None)) => return Ok(Ended::Closed { parts }),
            Ok(Ok(Some(c))) => c,
        };
        let now = now_ms();
        for alert in parser.feed(&chunk) {
            *delay = BACKOFF_MIN;
            parts = true;
            // a recorder's stream carries every channel's alerts (Scrypted filters by camera
            // number the same way: plugins/hikvision/src/main.ts `checkCameraNumber`)
            if !alert.is_for(VIDEO_CHANNEL) {
                continue;
            }
            if let Some(ev) = alert.to_event(camera, now, creds) {
                deliver(sink, ev).await;
            }
        }
        if now.saturating_sub(last_mark) >= 1000 {
            last_mark = now;
            sink.status.send_modify(|s| s.last_alive_ms = Some(now));
        }
    }
}

/// How a connection that was open ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ended {
    /// No byte for [`WATCHDOG`].
    Silent,
    /// The camera ended the response (`parts`: after at least one alert).
    Closed { parts: bool },
}

impl Ended {
    /// A stream that went quiet, or that the camera ended after it had worked: reconnect
    /// without reporting the source down (it is reported once the reconnect fails). pyHik
    /// (hikvision.py `alert_stream`): "Some devices end the response normally from time to
    /// time", and a watchdog reset "is routine maintenance on a quiet stream". A stream ended
    /// before any part (pyHik's broken 40-byte DS-KV8113 stream) is a failure.
    fn is_routine(self) -> bool {
        matches!(self, Ended::Silent | Ended::Closed { parts: true })
    }
}

/// Never blocks the camera connection on a pulse: a full channel drops it (the next one comes
/// within a second); an end waits up to a second.
async fn deliver(sink: &EventSink, ev: NormalizedEvent) {
    match sink.events.try_send(ev) {
        Ok(()) | Err(TrySendError::Closed(_)) => {}
        Err(TrySendError::Full(ev)) => {
            if !ev.active {
                let _ = tokio::time::timeout(Duration::from_secs(1), sink.events.send(ev)).await;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::drivers::SourceStatus;
    use crate::drivers::http::testbench::{FakeCam, PASSWORD};
    use tokio::sync::mpsc;

    fn fixture(name: &str) -> String {
        let path = format!("{}/tests/fixtures/isapi/{name}", env!("CARGO_MANIFEST_DIR"));
        std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{path}: {e}"))
    }

    #[test]
    fn a_too_deep_answer_is_refused() {
        let nested = |n: usize| format!("{}{}", "<a>".repeat(n), "</a>".repeat(n));
        assert!(XmlNode::parse(&nested(XML_DEPTH_MAX)).is_some());
        assert!(XmlNode::parse(&nested(XML_DEPTH_MAX + 1)).is_none());
        assert!(XmlNode::parse(&nested(200_000)).is_none());
    }

    #[test]
    fn alerts_are_found_whatever_the_framing() {
        let stream = fixture("alertstream-mixed.txt");
        let whole = AlertParser::default().feed(stream.as_bytes());
        let summary: Vec<(EventKind, bool)> = whole.iter().map(|a| (a.kind(), a.active)).collect();
        assert_eq!(
            summary,
            [
                (EventKind::VideoLoss, false),
                (EventKind::Motion, true),
                (EventKind::Motion, true),
                (EventKind::Pir, true),
                (EventKind::Motion, false),
                (EventKind::Line, true),
                (EventKind::VideoLoss, false),
            ]
        );
        assert!(whole[0].is_heartbeat() && !whole[1].is_heartbeat());
        assert_eq!(whole[1].date_time.as_deref(), Some("2026-12-13T10:00:01+01:00"));
        // the same bytes in every split give the same alerts
        for size in [1, 2, 7, 64, 333] {
            let mut p = AlertParser::default();
            let got: Vec<Alert> = stream.as_bytes().chunks(size).flat_map(|c| p.feed(c)).collect();
            assert_eq!(got, whole, "chunks of {size}");
        }
        assert!(AlertParser::default().feed(b"--boundary\r\n<EventNotificationAlertX>no</EventNotificationAlertX>").is_empty());
    }

    #[test]
    fn json_alerts_are_found_like_xml_ones() {
        // pyHik's recorded door-station stream (scrubbed), with its stray header line, a doubled
        // boundary and a picture part holding braces
        let path = format!("{}/tests/fixtures/isapi/alertstream-json.txt", env!("CARGO_MANIFEST_DIR"));
        let stream = std::fs::read(&path).unwrap();
        let whole = AlertParser::default().feed(&stream);
        let summary: Vec<(&str, bool)> = whole.iter().map(|a| (a.event_type.as_str(), a.active)).collect();
        assert_eq!(summary, [("videoloss", false), ("AccessControllerEvent", true), ("videoloss", false), ("VMD", true)]);
        assert!(whole[0].is_heartbeat() && whole[3].kind() == EventKind::Motion);
        assert_eq!(whole[3].date_time.as_deref(), Some("2026-12-13T10:00:07+01:00"));
        assert!(whole[1].raw.starts_with('{') && whole[1].raw.ends_with('}') && whole[1].raw.contains("\"Door\""));
        for size in [1, 2, 7, 64, 333] {
            let mut p = AlertParser::default();
            let got: Vec<Alert> = stream.chunks(size).flat_map(|c| p.feed(c)).collect();
            assert_eq!(got, whole, "chunks of {size}");
        }
        // XML and JSON in one stream keep their order; an endless JSON part is dropped
        let mixed = format!("--b\r\n{}\r\n--b\r\n{{\"eventType\": \"PIR\"}}\r\n", fixture("alert-pir-active.xml"));
        let kinds: Vec<EventKind> = AlertParser::default().feed(mixed.as_bytes()).iter().map(Alert::kind).collect();
        assert_eq!(kinds, [EventKind::Pir, EventKind::Pir]);
        let mut p = AlertParser::default();
        let mut endless = b"--b\r\n{\"eventType\": \"VMD\", \"x\": [".to_vec();
        endless.extend(std::iter::repeat_n(b'1', JSON_PART_MAX + 10).flat_map(|d| [d, b',']));
        assert!(p.feed(&endless).is_empty());
        assert!(p.buf.len() <= 128, "{}", p.buf.len());
        assert_eq!(p.feed(b"\n{\"eventType\": \"VMD\"}\n").len(), 1);
    }

    #[test]
    fn quiet_or_closed_streams_that_worked_reconnect_without_going_down() {
        assert!(Ended::Silent.is_routine());
        assert!(Ended::Closed { parts: true }.is_routine());
        assert!(!Ended::Closed { parts: false }.is_routine());
    }

    #[test]
    fn a_camera_not_activated_says_so() {
        let body = b"<?xml version=\"1.0\"?><ResponseStatus><subStatusCode>notActivated</subStatusCode></ResponseStatus>".to_vec();
        let a = HttpAnswer { status: 401, body, ..Default::default() };
        assert!(matches!(not_activated(&a), Some(DriverError::Protocol(m)) if m.contains("not activated")));
        assert!(not_activated(&HttpAnswer { status: 200, ..a.clone() }).is_none());
        assert!(not_activated(&HttpAnswer { status: 404, body: Vec::new(), ..Default::default() }).is_none());
    }

    #[test]
    fn trigger_caps_stand_in_for_an_unreadable_trigger_list() {
        let caps = trigger_caps(&XmlNode::parse(&fixture("triggerscap.xml")).unwrap());
        assert_eq!(caps, [EventKind::Other, EventKind::Motion, EventKind::Pir, EventKind::Line]);
        let r = Reading { cap_kinds: caps, ..Default::default() };
        assert_eq!(r.kinds(), [EventKind::Motion, EventKind::Pir, EventKind::Line]);
        // no trigger list: no "notify center" finding from the capabilities
        assert!(!r.findings(&Settings::default()).iter().any(|f| f.kind == FindingKind::NotifyCenterOff));
        assert_eq!(["regionExit", "regionExiting", "regionEntrance"].map(event_kind), [EventKind::Field; 3]);
    }

    #[test]
    fn alerts_become_events_with_the_nas_time() {
        let a = Alert::parse(&fixture("alert-pir-active.xml")).unwrap();
        let creds = Credentials { username: "bench".into(), password: zeroize::Zeroizing::new("secret-pw".into()) };
        let mut a2 = a.clone();
        a2.raw.push_str("<!-- secret-pw -->");
        let e = a2.to_event(7, 1234, Some(&creds)).unwrap();
        assert_eq!((e.camera, e.kind, e.active, e.topic.as_str(), e.received_at_ms), (7, EventKind::Pir, true, "PIR", 1234));
        assert!(!e.raw.contains("secret-pw"));
        let hb = Alert { event_type: "videoloss".into(), active: false, date_time: None, channel: Some(1), raw: String::new() };
        // alerts of another channel (a recorder's stream) are not this camera's
        assert!(hb.is_for(VIDEO_CHANNEL) && !Alert { channel: Some(2), ..hb.clone() }.is_for(1) && Alert { channel: None, ..hb.clone() }.is_for(1));
        let xml = |inner: &str| format!("<EventNotificationAlert><eventType>VMD</eventType>{inner}</EventNotificationAlert>");
        assert_eq!(Alert::parse(&xml("<channelID>3</channelID>")).unwrap().channel, Some(3));
        assert_eq!(Alert::parse(&xml("<dynChannelID>2</dynChannelID>")).unwrap().channel, Some(2));
        assert_eq!(Alert::parse(&xml("")).unwrap().channel, None);
        let v: serde_json::Value = serde_json::from_str(r#"{"eventType":"VMD","channelID":4}"#).unwrap();
        assert_eq!(Alert::from_json(&v, "").unwrap().channel, Some(4));
        assert!(hb.to_event(7, 1, None).is_none());
        let loss = Alert { active: true, ..hb };
        assert_eq!(loss.to_event(7, 1, None).unwrap().kind, EventKind::VideoLoss);
        assert_eq!(
            ["VMD", "PIR", "linedetection", "fielddetection", "shelteralarm", "IO", "videoloss", "facedetection"].map(event_kind),
            [EventKind::Motion, EventKind::Pir, EventKind::Line, EventKind::Field, EventKind::Tamper, EventKind::Io, EventKind::VideoLoss, EventKind::Other]
        );
    }

    #[test]
    fn documents_are_read_by_local_name() {
        let info = XmlNode::parse(&fixture("deviceinfo.xml")).unwrap();
        // the factory "IP CAMERA" is no name
        assert_eq!(identity(&info), ProbedIdentity { vendor: "ABUS".into(), model: "TVIP11561".into(), firmware: "V5.5.82 build 190220".into(), name: String::new() });
        let ch = channels(&XmlNode::parse(&fixture("channels.xml")).unwrap());
        assert_eq!(ch.len(), 2);
        assert_eq!((ch[0].stream.role, ch[0].stream.url_path.as_str(), ch[0].stream.codec), (StreamRole::Main, "/Streaming/Channels/101", VideoCodec::H264));
        assert_eq!((ch[0].stream.width, ch[0].stream.fps, ch[0].stream.bitrate, ch[0].gov_frames), (Some(1280), Some(25.0), Some(2_048_000), Some(50)));
        assert_eq!((ch[1].stream.role, ch[1].stream.codec, ch[1].stream.bitrate), (StreamRole::Sub, VideoCodec::H265, Some(512_000)));
        let tr = triggers(&XmlNode::parse(&fixture("triggers-nocenter.xml")).unwrap());
        assert_eq!(tr, [Trigger { event_type: "VMD".into(), center: false }, Trigger { event_type: "PIR".into(), center: true }]);
        let n = XmlNode::parse("<a:x xmlns:a=\"u\"><a:t>1 &amp; 2 &#65;</a:t><e/></a:x>").unwrap();
        assert_eq!((n.name.as_str(), n.text_of("t"), n.child("e").is_some()), ("x", Some("1 & 2 A"), true));
        assert!(XmlNode::parse("<a><b></a>").is_none());
        assert_eq!(parse_http_date("Sun, 06 Nov 1994 08:49:37 GMT"), Some(784_111_777_000));
        assert_eq!(parse_http_date("Thu, 01 Jan 1970 00:00:00 GMT"), Some(0));
        assert!(parse_http_date("yesterday").is_none());
    }

    #[test]
    fn the_rtsp_port_comes_from_admin_accesses_else_the_channels() {
        let admin = XmlNode::parse(
            r#"<AdminAccessProtocolList version="2.0" xmlns="http://www.hikvision.com/ver20/XMLSchema">
            <AdminAccessProtocol><id>1</id><enabled>true</enabled><protocol>HTTP</protocol><portNo>8890</portNo></AdminAccessProtocol>
            <AdminAccessProtocol><id>2</id><enabled>true</enabled><protocol>HTTPS</protocol><portNo>443</portNo></AdminAccessProtocol>
            <AdminAccessProtocol><id>4</id><enabled>true</enabled><protocol>RTSP</protocol><portNo>8554</portNo></AdminAccessProtocol>
            </AdminAccessProtocolList>"#,
        )
        .unwrap();
        assert_eq!(admin_rtsp_port(&admin), Some(8554));
        let off = XmlNode::parse("<AdminAccessProtocolList><AdminAccessProtocol><enabled>false</enabled><protocol>rtsp</protocol><portNo>10554</portNo></AdminAccessProtocol></AdminAccessProtocolList>").unwrap();
        assert_eq!(admin_rtsp_port(&off), None);
        let ch = XmlNode::parse("<StreamingChannelList><StreamingChannel><id>101</id><Transport><rtspPortNo>10554</rtspPortNo></Transport></StreamingChannel></StreamingChannelList>").unwrap();
        assert_eq!(channels_rtsp_port(&ch), Some(10554));
        assert_eq!(channels_rtsp_port(&admin), None);
    }

    #[test]
    fn findings_follow_what_the_camera_says() {
        let mut r = Reading {
            channels: channels(&XmlNode::parse(&fixture("channels.xml")).unwrap()),
            triggers: Some(vec![Trigger { event_type: "VMD".into(), center: false }, Trigger { event_type: "PIR".into(), center: false }]),
            motion_enabled: Some(false),
            clock_offset_ms: Some(1_740_000),
            ..Default::default()
        };
        let kinds: Vec<(FindingKind, FindingLevel)> = r.findings(&Settings::default()).iter().map(|f| (f.kind, f.level)).collect();
        assert_eq!(kinds, [(FindingKind::MotionOff, FindingLevel::Error), (FindingKind::NotifyCenterOff, FindingLevel::Error), (FindingKind::ClockOffset, FindingLevel::Info)]);
        // GOP 2 s against a 1 s pre-roll on the recorded stream; no sub stream
        r = Reading { channels: r.channels[..1].to_vec(), triggers: Some(vec![]), schedule_blocks: Some(0), ..Default::default() };
        let f = r.findings(&Settings { pre_s: 1, ..Settings::default() });
        assert_eq!(f.iter().map(|f| f.kind).collect::<Vec<_>>(), [FindingKind::EmptySchedule, FindingKind::LongGop, FindingKind::NoSubStream]);
        assert_eq!((f[1].value_ms, f[1].limit_ms, f[1].stream), (Some(2000), Some(1000), Some(StreamRole::Main)));
        assert_eq!(r.kinds(), [EventKind::Motion]);
    }

    #[tokio::test]
    async fn probe_reads_the_bench_camera() {
        let Some(cam) = FakeCam::start("abus", &["--clock-offset", "abus=1740"]) else { return };
        let http = HttpClient::new().unwrap();
        let t = cam.target(Some(PASSWORD));
        let c = IsapiProbe.probe(&http, &t).await.unwrap();
        assert_eq!(c.identity, ProbedIdentity { vendor: "ABUS".into(), model: "TVIP11561".into(), firmware: "V5.5.82 build 190220".into(), name: "Garden".into() });
        assert_eq!(c.streams.iter().map(|s| (s.role, s.url_path.as_str())).collect::<Vec<_>>(), [(StreamRole::Main, "/Streaming/Channels/101"), (StreamRole::Sub, "/Streaming/Channels/102")]);
        assert_eq!(c.event_sources, [EventSourceOffer { driver: EventDriver::Isapi, kinds: vec![EventKind::Motion, EventKind::Pir] }]);
        assert_eq!(c.snapshot_path.as_deref(), Some(SNAPSHOT));
        // the bench's relay port, from adminAccesses
        assert_eq!(c.rtsp_port, Some(18554));
        let off = c.clock_offset_ms.unwrap();
        assert!((1_738_000..=1_742_000).contains(&off), "{off}");
        assert_eq!(c.findings.iter().map(|f| f.kind).collect::<Vec<_>>(), [FindingKind::ClockOffset]);
        let jpg = IsapiProbe.snapshot(&http, &t).await.unwrap();
        assert_eq!(&jpg[..2], &[0xff, 0xd8]);
        // quirks: "notify center" unticked, ver10 namespace
        cam.ctl("quirk?set=nocenter,ns10").await;
        let f = IsapiProbe.checks(&http, &t, &Settings::default()).await.unwrap();
        assert!(f.iter().any(|f| f.kind == FindingKind::NotifyCenterOff && f.level == FindingLevel::Error), "{f:?}");
        // wrong password
        let e = IsapiProbe.probe(&http, &cam.target(Some("not-the-password"))).await.unwrap_err();
        assert_eq!(e, DriverError::BadCredentials);
        assert!(IsapiProbe.probe(&http, &cam.target(None)).await.unwrap_err() == DriverError::NoCredentials);
    }

    #[tokio::test]
    async fn probe_says_unsupported_on_a_camera_without_isapi() {
        let Some(cam) = FakeCam::start("onvif", &[]) else { return };
        let e = IsapiProbe.probe(&HttpClient::new().unwrap(), &cam.target(Some(PASSWORD))).await.unwrap_err();
        assert!(matches!(e, DriverError::Unsupported(_)), "{e:?}");
    }

    /// A camera that serves its documents only without `/ISAPI`: answers `paths` (path →
    /// body), 404 to anything else, and logs the paths asked.
    async fn legacy_cam(paths: Vec<(&'static str, String)>) -> (CameraTarget, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let asked = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let log = asked.clone();
        tokio::spawn(async move {
            while let Ok((mut s, _)) = listener.accept().await {
                let mut req = Vec::new();
                let mut b = [0u8; 1024];
                while !req.windows(4).any(|w| w == b"\r\n\r\n") {
                    match s.read(&mut b).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => req.extend_from_slice(&b[..n]),
                    }
                }
                let line = String::from_utf8_lossy(&req).lines().next().unwrap_or_default().to_string();
                let path = line.split(' ').nth(1).unwrap_or_default().to_string();
                log.lock().unwrap().push(path.clone());
                let (status, body) = match paths.iter().find(|(p, _)| *p == path) {
                    Some((_, b)) => ("200 OK", b.clone()),
                    None => ("404 Not Found", String::new()),
                };
                let head = format!("HTTP/1.1 {status}\r\nContent-Type: application/xml\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
                let _ = s.write_all(format!("{head}{body}").as_bytes()).await;
            }
        });
        let t = CameraTarget { address: rynas_api_types::surveillance::CameraAddress { host: "127.0.0.1".into(), http_port: port, ..Default::default() }, ..Default::default() };
        (t, asked)
    }

    #[tokio::test]
    async fn legacy_paths_without_isapi_are_tried_once_and_remembered() {
        let (t, asked) = legacy_cam(vec![("/System/deviceInfo", fixture("deviceinfo.xml")), ("/Event/triggers", fixture("triggers-nocenter.xml"))]).await;
        let http = HttpClient::new().unwrap();
        let c = IsapiProbe.probe(&http, &t).await.unwrap();
        assert_eq!(c.identity.model, "TVIP11561");
        assert_eq!(c.event_sources[0].kinds, [EventKind::Motion, EventKind::Pir]);
        assert_eq!(c.snapshot_path.as_deref(), Some("/Streaming/channels/101/picture"));
        let first: Vec<String> = asked.lock().unwrap().drain(..).collect();
        assert_eq!(&first[..2], ["/ISAPI/System/deviceInfo", "/System/deviceInfo"]);
        assert!(first[2..].iter().all(|p| !p.starts_with("/ISAPI")), "{first:?}");
        // remembered: straight to the old paths
        IsapiProbe.probe(&http, &t).await.unwrap();
        assert!(asked.lock().unwrap().iter().all(|p| !p.starts_with("/ISAPI")));
        // a camera without either answers unsupported, after one try of each
        let (t, asked) = legacy_cam(vec![]).await;
        assert!(matches!(IsapiProbe.probe(&http, &t).await, Err(DriverError::Unsupported(_))));
        assert_eq!(*asked.lock().unwrap(), ["/ISAPI/System/deviceInfo", "/System/deviceInfo"]);
    }

    struct Running {
        events: mpsc::Receiver<NormalizedEvent>,
        status: watch::Receiver<SourceStatus>,
        stop: watch::Sender<bool>,
        task: tokio::task::JoinHandle<Result<(), DriverError>>,
    }

    fn start(t: CameraTarget) -> Running {
        let (etx, events) = mpsc::channel(64);
        let (stx, status) = watch::channel(SourceStatus::default());
        let (stop, srx) = watch::channel(false);
        let task = tokio::spawn(async move {
            let sink = EventSink { events: etx, status: stx };
            AlertStream.run(&t, &sink, srx).await
        });
        Running { events, status, stop, task }
    }

    async fn next(r: &mut Running) -> NormalizedEvent {
        tokio::time::timeout(Duration::from_secs(10), r.events.recv()).await.expect("an event in time").expect("the source is running")
    }

    async fn until_status(r: &mut Running, what: &str, f: impl Fn(&SourceStatus) -> bool) {
        tokio::time::timeout(Duration::from_secs(15), r.status.wait_for(|s| f(s))).await.unwrap_or_else(|_| panic!("status: {what}")).unwrap();
    }

    /// Waits until the bench saw a request after `before` and has a stream open again.
    async fn reopened(cam: &FakeCam, before: u64) {
        for _ in 0..100 {
            let s = cam.ctl("").await;
            if s["requests"].as_u64().unwrap() > before && s["streams_open"].as_u64() == Some(1) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        panic!("the stream was not opened again");
    }

    #[tokio::test]
    async fn alert_stream_delivers_vmd_and_pir_and_reconnects() {
        let Some(cam) = FakeCam::start("abus", &["--heartbeat", "0.3"]) else { return };
        let mut r = start(cam.target(Some(PASSWORD)));
        until_status(&mut r, "subscribed", |s| s.subscribed).await;
        cam.ctl("motion?on=1&kind=pir&secs=1.5").await;
        let first = next(&mut r).await;
        assert_eq!((first.kind, first.active, first.topic.as_str(), first.camera), (EventKind::Pir, true, "PIR", u64::from(cam.port)));
        assert!(first.raw.contains("EventNotificationAlert") && first.camera_time.is_some());
        let mut ev = next(&mut r).await;
        while ev.active {
            assert_eq!(ev.kind, EventKind::Pir);
            ev = next(&mut r).await;
        }
        assert_eq!(ev.kind, EventKind::Pir);
        // heartbeats: liveness only, never an event
        let alive = r.status.borrow().last_alive_ms.unwrap();
        tokio::time::sleep(Duration::from_millis(1500)).await;
        assert!(r.events.try_recv().is_err());
        assert!(r.status.borrow().last_alive_ms.unwrap() > alive);
        // the camera ends a stream that worked: back at once, never reported down (pyHik)
        let before = cam.ctl("").await["requests"].as_u64().unwrap();
        cam.ctl("drop").await;
        reopened(&cam, before).await;
        assert!(r.status.borrow().subscribed && r.status.borrow().down_since_ms.is_none());
        // the reconnect fails: down, then back by itself
        cam.ctl("fault?mode=reset").await;
        cam.ctl("drop").await;
        until_status(&mut r, "down", |s| !s.subscribed && s.down_since_ms.is_some()).await;
        cam.ctl("fault?mode=none").await;
        until_status(&mut r, "subscribed again", |s| s.subscribed && s.down_since_ms.is_none()).await;
        // a firmware without `inactive`, framed as x-mixed-replace
        cam.ctl("quirk?set=noinactive,xmixed").await;
        let before = cam.ctl("").await["requests"].as_u64().unwrap();
        cam.ctl("drop").await;
        reopened(&cam, before).await;
        cam.ctl("motion?on=1&kind=vmd&secs=1.2").await;
        let e = next(&mut r).await;
        assert_eq!((e.kind, e.active), (EventKind::Motion, true));
        tokio::time::sleep(Duration::from_millis(2000)).await;
        while let Ok(e) = r.events.try_recv() {
            assert!(e.active, "no inactive with the quirk");
        }
        r.stop.send(true).unwrap();
        let out = tokio::time::timeout(Duration::from_secs(5), r.task).await.unwrap().unwrap();
        assert_eq!(out, Ok(()));
        assert!(!r.status.borrow().subscribed);
        tokio::time::sleep(Duration::from_millis(1000)).await;
        assert_eq!(cam.ctl("").await["streams_open"].as_u64(), Some(0));
    }

    #[tokio::test]
    async fn alert_stream_locks_out_after_refusals() {
        use rynas_api_types::surveillance::CameraErrorCode;
        let Some(cam) = FakeCam::start("abus", &["--heartbeat", "0.3"]) else { return };
        // a wrong password ends in a lock-out after 3 refusals, never hammering the camera
        let mut r = start(cam.target(Some("not-the-password")));
        tokio::time::timeout(Duration::from_secs(20), r.status.wait_for(|s| s.error.as_ref().is_some_and(|e| e.code == CameraErrorCode::LockedOut)))
            .await
            .expect("locked out in time")
            .unwrap();
        let asked = cam.ctl("").await["requests"].as_u64().unwrap();
        assert!(asked <= 8, "{asked}");
        // the source keeps running (one try per 30 min) without asking the camera meanwhile
        tokio::time::sleep(Duration::from_secs(6)).await;
        assert!(!r.task.is_finished());
        assert_eq!(cam.ctl("").await["requests"].as_u64().unwrap(), asked);
        assert_eq!(r.status.borrow().error.as_ref().map(|e| e.code), Some(CameraErrorCode::LockedOut));
        r.stop.send(true).unwrap();
        let out = tokio::time::timeout(Duration::from_secs(5), r.task).await.unwrap().unwrap();
        assert_eq!(out, Ok(()));
    }
}
