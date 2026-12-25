//! The Foscam CGI (`/cgi-bin/CGIProxy.fcgi?cmd=…&usr=…&pwd=…`, XML `<CGI_Result>` with
//! `result` 0 ok, -1 format error, -2 bad user/password, -3 access denied (also "command not
//! supported"), -4 execution failed, -5 timeout, -7 unknown): `getDevState` (login check,
//! motion), `getDevInfo` / `getProductModelName` (identity), `getPortInfo` (the RTSP/media
//! port), `getMainVideoStreamType` + `getVideoStreamParam`, `getSubVideoStreamType` +
//! `getSubVideoStreamParam` (streams: RTSP `/videoMain`, `/videoSub`, frame and bit rate when
//! readable), `snapPicture2` (snapshot), `getMotionDetectConfig` (setup checks: motion off,
//! empty schedule) and motion by polling `getDevState` every second (`motionDetectAlarm`,
//! `IOAlarm`, `soundAlarm`: 0 disabled, 1 no alarm, 2 alarm), a fresh connection per poll
//! closed after the answer ([`HttpClient::per_request`]: these firmwares stall on a connection
//! kept alive across polls; Home Assistant's library and openHAB's binding do the same).
//! Camera clocks are often wrong (the home Foscams ~29 min): the clock offset comes from the
//! HTTP `Date` header, events carry only the NAS receive time.
//!
//! Sources (no home camera was available while writing this): Foscam "IPCamera CGI User Guide,
//! All Platforms" 2015-11-06 (commands, fields, privileges: `getDevState`, `getDevInfo`,
//! `getMotionDetectConfig`, `getVideoStreamParam`, `get*VideoStreamType`, `getPortInfo` admin;
//! `snapPicture2`, `getProductModelName`, `getSubVideoStreamParam` visitor); libpyfoscamcgi
//! 0.0.9, the library of Home Assistant's `foscam` integration, and python-foscam (result
//! codes, `quote`d `usr`/`pwd`, `unquote`d field values, 5 s request timeout); Home
//! Assistant's `foscam/camera.py` (RTSP `/videoMain`, `/videoSub` on a port the user gives,
//! -3 from `getMotionDetectConfig` = non-admin account); openHAB's ipcamera `FoscamHandler`
//! (polls `getDevState`, values 0/1/2). Frigate, go2rtc and Scrypted have nothing
//! Foscam-specific (plain RTSP/ONVIF).
//!
//! Credentials travel in the query string: every URL built here is logged only through
//! [`super::http::redact_url`], every error message passes [`scrub`] (requests use
//! [`super::http::AuthMode::InQuery`]); unlike both Python libraries, which log the full
//! command URL at debug level. HTTPS when the camera offers it (Foscam A: 443). No credential
//! goes to a camera before an unauthenticated `getDevState` answered a `<CGI_Result>`
//! ([`speaks_cgi`]): rynas probes unknown cameras, and another brand must never see the query.
//! Refusals (-2) go through the client's shared login back-off ([`HttpClient::login_refused`]).
//!
//! `linkage` (ring, mail, snapshot, record) is not a finding: the alarm state that
//! `getDevState` reports is set without any action ticked (research §2.3).
//!
//! **Owner: work package D.** Tests on answers in `tests/fixtures/foscam/` (written after the
//! CGI guide's format, identifiers scrubbed) and against `tools/ui-audit/fakecam.py`.

use std::time::{Duration, Instant};

use quick_xml::Reader;
use quick_xml::events::Event;
use rynas_api_types::surveillance::{
    CameraDriver, CameraError, CameraErrorCode, EventDriver, EventKind, EventSourceOffer, FindingKind, FindingLevel, ProbedIdentity, SetupFinding, Settings,
    StreamInfo, StreamRole,
};
use tokio::sync::watch;
use zeroize::Zeroizing;

use super::http::{self, AuthMode, HttpAnswer, HttpClient, HttpRequest, LoginUse};
use super::{BoxFut, CameraProbe, CameraTarget, Capabilities, Credentials, DriverError, EventSink, EventSource, NormalizedEvent, SourceStatus, now_ms};

/// Polling period of `getDevState`.
pub const POLL: std::time::Duration = std::time::Duration::from_secs(1);

/// Longest wait for one `getDevState` answer before the poll counts as missed (both Python
/// libraries give a CGI request 5 s; a 1 s poller gives up a little earlier).
pub const POLL_TIMEOUT: Duration = Duration::from_secs(4);

/// Longest wait between two tries after failures (§4.1: 1 s → 60 s).
pub const BACKOFF_MAX: Duration = Duration::from_secs(60);

/// A camera clock further off than this is reported as a finding (information only: events
/// use the NAS clock).
pub const CLOCK_WARN_MS: i64 = 60_000;

/// The CGI entry point.
pub const CGI_PATH: &str = "/cgi-bin/CGIProxy.fcgi";

/// Path and query of the snapshot (the credentials are added per request).
pub const SNAPSHOT_PATH: &str = "/cgi-bin/CGIProxy.fcgi?cmd=snapPicture2";

/// The RTSP paths of the FI98xx family.
pub const MAIN_PATH: &str = "/videoMain";
pub const SUB_PATH: &str = "/videoSub";

/// The status error while the camera's motion detection is off.
pub const MOTION_OFF_MESSAGE: &str = "motion detection is off on the camera: no motion events until it is enabled";

// --- CGI answers ---------------------------------------------------------------------------------

/// One `<CGI_Result>`: the result code and the flat fields, in order.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CgiResult {
    pub result: i32,
    pub fields: Vec<(String, String)>,
}

impl CgiResult {
    /// A field's text (trimmed).
    pub fn get(&self, key: &str) -> Option<&str> {
        self.fields.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str())
    }

    /// A numeric field.
    pub fn int(&self, key: &str) -> Option<i64> {
        self.get(key).and_then(|v| v.trim().parse().ok())
    }
}

/// Field values come URL-escaped (`devName`, `wifiConnectedAP`): libpyfoscamcgi 0.0.9 (the
/// library of Home Assistant's foscam integration) and python-foscam both `unquote` every
/// field. Invalid escapes stay as they are; `+` is not a space there either.
fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        let hex = |c: u8| (c as char).to_digit(16);
        if b[i] == b'%'
            && i + 2 < b.len()
            && let (Some(h), Some(l)) = (hex(b[i + 1]), hex(b[i + 2]))
        {
            out.push((h * 16 + l) as u8);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Reads a `<CGI_Result>` answer; `None` when the text is not one (another camera's page).
pub fn parse_cgi(body: &str) -> Option<CgiResult> {
    // no trim_text: it would also eat the spaces around `&amp;` (values are trimmed whole)
    let mut reader = Reader::from_str(body);
    let mut depth = 0usize;
    let mut seen_root = false;
    let mut field: Option<(String, String)> = None;
    let mut fields = Vec::new();
    loop {
        match reader.read_event().ok()? {
            Event::Start(e) => {
                depth += 1;
                let name = e.local_name().as_ref().to_string();
                if depth == 1 {
                    if name != "CGI_Result" {
                        return None;
                    }
                    seen_root = true;
                } else if depth == 2 {
                    field = Some((name, String::new()));
                }
            }
            Event::Empty(e) => {
                if depth == 1 {
                    fields.push((e.local_name().as_ref().to_string(), String::new()));
                } else if depth == 0 {
                    return None;
                }
            }
            Event::Text(t) => {
                if let (2, Some((_, v))) = (depth, field.as_mut()) {
                    v.push_str(&t.xml10_content());
                }
            }
            Event::CData(t) => {
                if let (2, Some((_, v))) = (depth, field.as_mut()) {
                    v.push_str(&t.xml10_content());
                }
            }
            Event::GeneralRef(r) => {
                if let (2, Some((_, v))) = (depth, field.as_mut()) {
                    match r.resolve_char_ref() {
                        Ok(Some(c)) => v.push(c),
                        _ => v.push_str(match &*r.xml10_content() {
                            "amp" => "&",
                            "lt" => "<",
                            "gt" => ">",
                            "quot" => "\"",
                            "apos" => "'",
                            _ => "",
                        }),
                    }
                }
            }
            Event::End(_) => {
                if depth == 2
                    && let Some((k, v)) = field.take()
                {
                    fields.push((k, percent_decode(v.trim())));
                }
                depth = depth.saturating_sub(1);
            }
            Event::Eof => break,
            _ => {}
        }
    }
    if !seen_root {
        return None;
    }
    let result = fields.iter().find(|(k, _)| k == "result")?.1.trim().parse().ok()?;
    Some(CgiResult { result, fields })
}

/// The driver error of a non-zero `result` (codes as libpyfoscamcgi's `ERROR_FOSCAM_*`).
pub fn check_result(cmd: &str, r: CgiResult) -> Result<CgiResult, DriverError> {
    match r.result {
        0 => Ok(r),
        -1 => Err(DriverError::Protocol(format!("{cmd}: the camera called the request malformed (result -1)"))),
        -2 => Err(DriverError::BadCredentials),
        -3 => Err(DriverError::Unsupported(format!("{cmd} (result -3: no permission or not supported)"))),
        -5 => Err(DriverError::Timeout),
        n => Err(DriverError::Protocol(format!("{cmd}: result {n}"))),
    }
}

// --- credentials stay out of every text --------------------------------------------------------

/// Percent-encodes everything but the unreserved characters (RFC 3986): what libpyfoscamcgi
/// does for `usr`/`pwd` with Python's `quote` (which also keeps `/`; escaping it too is the
/// same to a decoding server), so passwords with `&`, `=`, `#`, `%` or spaces reach the camera.
fn encode(s: &str) -> Zeroizing<String> {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = Zeroizing::new(String::with_capacity(s.len() * 3));
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(b as char);
        } else {
            out.push('%');
            out.push(HEX[usize::from(b >> 4)] as char);
            out.push(HEX[usize::from(b & 15)] as char);
        }
    }
    out
}

/// The CGI URL of `cmd` with the credentials in the query: never logged as is
/// ([`http::redact_url`]).
pub fn cgi_url(target: &CameraTarget, creds: &Credentials, cmd: &str) -> Zeroizing<String> {
    Zeroizing::new(format!("{}{CGI_PATH}?cmd={}&usr={}&pwd={}", target.http_base(), encode(cmd).as_str(), encode(&creds.username).as_str(), encode(&creds.password).as_str()))
}

/// `text` without the password (plain and URL-escaped) and without any `usr=`/`pwd=` value
/// (an error that echoes the request URL).
pub fn scrub(text: &str, creds: Option<&Credentials>) -> String {
    let mut out = http::redact(text, creds);
    for key in ["usr=", "pwd="] {
        let mut from = 0;
        while let Some(i) = out[from..].to_ascii_lowercase().find(key) {
            let start = from + i + key.len();
            let len = out[start..].find(|c: char| c == '&' || c.is_whitespace() || "\"'()<>,;".contains(c)).unwrap_or(out.len() - start);
            out.replace_range(start..start + len, "***");
            from = start + 3;
        }
    }
    out
}

/// The same error with its message scrubbed.
pub fn scrub_error(e: DriverError, creds: Option<&Credentials>) -> DriverError {
    match e {
        DriverError::Unreachable(m) => DriverError::Unreachable(scrub(&m, creds)),
        DriverError::Unsupported(m) => DriverError::Unsupported(scrub(&m, creds)),
        DriverError::Protocol(m) => DriverError::Protocol(scrub(&m, creds)),
        other => other,
    }
}

// --- requests ----------------------------------------------------------------------------------

fn creds_of(target: &CameraTarget) -> Result<&Credentials, DriverError> {
    target.credentials.as_ref().ok_or(DriverError::NoCredentials)
}

/// One CGI request, the whole answer read.
async fn send(http: &HttpClient, target: &CameraTarget, cmd: &str) -> Result<HttpAnswer, DriverError> {
    let creds = creds_of(target)?;
    // the per-camera login back-off shared with the other drivers (§4.1): while it runs the
    // camera is not asked at all
    http.login_gate(target, LoginUse::FoscamCgi)?;
    let url = cgi_url(target, creds, cmd);
    tracing::debug!(url = %http::redact_url(&url), "foscam request");
    let answer = http.send(target, HttpRequest::get(String::clone(&url), AuthMode::InQuery)).await.map_err(|e| scrub_error(e, Some(creds)))?;
    match answer.status {
        200 => Ok(answer),
        s @ (401 | 403 | 404 | 405) => Err(DriverError::Unsupported(format!("no Foscam CGI on this port (HTTP {s})"))),
        s => Err(DriverError::Protocol(format!("{cmd}: HTTP {s}"))),
    }
}

/// One CGI command: the answer and its result (non-zero results as errors).
async fn call(http: &HttpClient, target: &CameraTarget, cmd: &str) -> Result<(HttpAnswer, CgiResult), DriverError> {
    let answer = send(http, target, cmd).await?;
    let body = String::from_utf8_lossy(&answer.body);
    let r = parse_cgi(&body).ok_or_else(|| DriverError::Unsupported("no Foscam CGI answer on this port".into()))?;
    match check_result(cmd, r) {
        Ok(r) => {
            http.login_accepted(target, LoginUse::FoscamCgi);
            Ok((answer, r))
        }
        Err(DriverError::BadCredentials) => Err(http.login_refused(target, LoginUse::FoscamCgi)),
        Err(e) => Err(e),
    }
}

/// A command whose refusal or odd answer only means "not readable here".
async fn optional(http: &HttpClient, target: &CameraTarget, cmd: &str) -> Result<Option<CgiResult>, DriverError> {
    match call(http, target, cmd).await {
        Ok((_, r)) => Ok(Some(r)),
        Err(DriverError::Unsupported(_) | DriverError::Protocol(_)) => Ok(None),
        Err(e) => Err(e),
    }
}

// --- identity, ports, streams, findings --------------------------------------------------------

/// Vendor, model (`getProductModelName`, else `getDevInfo`'s `productName`), firmware and the
/// name set on the camera (`getDevInfo`'s `devName`, URL-decoded by [`parse_cgi`]; a factory
/// name is left out, [`rynas_api_types::surveillance::is_factory_name`]).
pub fn identity(info: Option<&CgiResult>, model: Option<&CgiResult>) -> ProbedIdentity {
    let pick = |r: Option<&CgiResult>, k: &str| r.and_then(|r| r.get(k)).map(str::trim).filter(|v| !v.is_empty()).map(str::to_string);
    let mut id = ProbedIdentity {
        vendor: "Foscam".into(),
        model: pick(model, "modelName").or_else(|| pick(info, "productName")).unwrap_or_default(),
        firmware: pick(info, "firmwareVer").unwrap_or_default(),
        name: String::new(),
    };
    id.name = pick(info, "devName").filter(|n| !rynas_api_types::surveillance::is_factory_name(n, &id.vendor, &id.model)).unwrap_or_default();
    id
}

/// `getPortInfo`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PortInfo {
    pub web: Option<u16>,
    pub media: Option<u16>,
    pub https: Option<u16>,
    pub onvif: Option<u16>,
    /// Newer firmware only.
    pub rtsp: Option<u16>,
}

impl PortInfo {
    pub fn from_cgi(r: &CgiResult) -> Self {
        let port = |k: &str| r.int(k).filter(|p| (1..=65535).contains(p)).map(|p| p as u16);
        PortInfo { web: port("webPort"), media: port("mediaPort"), https: port("httpsPort"), onvif: port("onvifPort"), rtsp: port("rtspPort") }
    }

    /// The port RTSP answers on: `rtspPort`, else `mediaPort`, else the web port (the FI98xx
    /// serve RTSP on their HTTP/media port: 8887 and 8889 at home).
    pub fn rtsp_port(&self) -> Option<u16> {
        self.rtsp.or(self.media).or(self.web)
    }
}

/// Reads `getPortInfo` (admin; defaults 88 web and media, 443 HTTPS, 888 ONVIF per the CGI
/// guide; Home Assistant instead asks the user for the RTSP port). The add wizard and the
/// probe merger use [`PortInfo::rtsp_port`] for
/// [`rynas_api_types::surveillance::CameraAddress::rtsp_port`].
pub async fn port_info(http: &HttpClient, target: &CameraTarget) -> Result<PortInfo, DriverError> {
    let (_, r) = call(http, target, "getPortInfo").await?;
    Ok(PortInfo::from_cgi(&r))
}

/// Restarts the camera: `rebootSystem` (CGI guide 2015, "System"; libpyfoscamcgi
/// `reboot_system`). The camera answers `result` 0, then leaves the network for about two
/// minutes (measured on an FI98xx on 2026-12-15: RTSP answered again after the restart).
pub async fn reboot(http: &HttpClient, target: &CameraTarget) -> Result<(), DriverError> {
    call(http, target, "rebootSystem").await.map(|_| ())
}

/// Frame rate and bit rate of parameter set `n` (`frameRateN`, `bitRateN`: bit/s, 20480 to
/// 2097152, CGI guide 2015 `getVideoStreamParam` / `getSubVideoStreamParam`). Width, height
/// and codec are left to the RTSP stream: the guide does not list the `resolutionN` codes, and
/// neither libpyfoscamcgi nor python-foscam decode them.
fn stream_values(info: &mut StreamInfo, p: &CgiResult, n: &str) {
    info.fps = p.int(&format!("frameRate{n}")).filter(|f| (1..=120).contains(f)).map(|f| f as f32);
    info.bitrate = p.int(&format!("bitRate{n}")).filter(|b| *b > 0 && *b <= i64::from(u32::MAX)).map(|b| b as u32);
}

/// The active parameter set `N` (0–3) from `getMainVideoStreamType` / `getSubVideoStreamType`
/// (`streamType`; both need admin rights, so 0 when refused).
fn stream_index(kind: Option<&CgiResult>) -> String {
    kind.and_then(|k| k.int("streamType")).filter(|i| (0..=3).contains(i)).unwrap_or(0).to_string()
}

/// The main stream: `/videoMain` (Home Assistant's foscam `camera.py`: `rtsp://…/video{Main,Sub}`)
/// with `getVideoStreamParam`'s values when readable (admin).
pub fn main_stream(kind: Option<&CgiResult>, params: Option<&CgiResult>) -> StreamInfo {
    let mut s = StreamInfo { role: StreamRole::Main, url_path: MAIN_PATH.into(), ..Default::default() };
    if let Some(p) = params {
        stream_values(&mut s, p, &stream_index(kind));
    }
    s
}

/// The sub stream: `/videoSub` with `getSubVideoStreamParam`'s values (visitor) when readable.
pub fn sub_stream(kind: Option<&CgiResult>, params: Option<&CgiResult>) -> StreamInfo {
    let mut s = StreamInfo { role: StreamRole::Sub, url_path: SUB_PATH.into(), ..Default::default() };
    if let Some(p) = params {
        stream_values(&mut s, p, &stream_index(kind));
    }
    s
}

/// The main stream's configured key-frame interval, ms (`GOP` frames at `frameRate`).
pub fn configured_gop_ms(kind: Option<&CgiResult>, params: &CgiResult) -> Option<i64> {
    let i = stream_index(kind);
    let gop = params.int(&format!("GOP{i}")).filter(|g| *g > 0)?;
    let fps = params.int(&format!("frameRate{i}")).filter(|f| *f > 0)?;
    Some(gop * 1000 / fps)
}

fn finding(kind: FindingKind, level: FindingLevel) -> SetupFinding {
    SetupFinding { kind, level, stream: None, value_ms: None, limit_ms: None, fixable: false }
}

/// The findings of `getMotionDetectConfig`: detection off (`isEnable` 0: `getDevState` stays
/// at 0, no event ever) and an empty arming schedule (`schedule0..6` all 0).
pub fn motion_findings(cfg: &CgiResult) -> Vec<SetupFinding> {
    let mut out = Vec::new();
    if cfg.int("isEnable") == Some(0) {
        out.push(finding(FindingKind::MotionOff, FindingLevel::Error));
    }
    let days: Vec<i64> = (0..7).filter_map(|d| cfg.int(&format!("schedule{d}"))).collect();
    if !days.is_empty() && days.iter().all(|d| *d == 0) {
        out.push(finding(FindingKind::EmptySchedule, FindingLevel::Warning));
    }
    out
}

/// A clock-offset finding when the camera is more than [`CLOCK_WARN_MS`] off.
pub fn clock_finding(offset_ms: i64) -> Option<SetupFinding> {
    (offset_ms.abs() >= CLOCK_WARN_MS).then(|| SetupFinding { value_ms: Some(offset_ms), ..finding(FindingKind::ClockOffset, FindingLevel::Info) })
}

/// Unix seconds of an HTTP date (`Sun, 06 Nov 1994 08:49:37 GMT`).
pub fn parse_http_date(s: &str) -> Option<i64> {
    let rest = s.trim().split_once(',')?.1;
    let mut it = rest.split_whitespace();
    let day: i64 = it.next()?.parse().ok()?;
    let name = it.next()?;
    let mon = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"].iter().position(|m| m.eq_ignore_ascii_case(name))? as i64 + 1;
    let year: i64 = it.next()?.parse().ok()?;
    let mut hms = it.next()?.split(':').map(|v| v.parse::<i64>().ok());
    let (h, m, sec) = (hms.next()??, hms.next()??, hms.next()??);
    if !(1..=31).contains(&day) || !(0..=23).contains(&h) || !(0..=59).contains(&m) || !(0..=60).contains(&sec) {
        return None;
    }
    let y = if mon <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * ((mon + 9) % 12) + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    Some((era * 146_097 + doe - 719_468) * 86_400 + h * 3600 + m * 60 + sec)
}

/// Camera clock minus NAS clock, ms, from the answer's `Date` header (1 s resolution).
pub fn clock_offset(answer: &HttpAnswer, received_ms: u64) -> Option<i64> {
    Some(parse_http_date(answer.date()?)? * 1000 - received_ms as i64)
}

/// The event source this driver offers.
pub fn offer() -> EventSourceOffer {
    EventSourceOffer { driver: EventDriver::FoscamPoll, kinds: vec![EventKind::Motion, EventKind::Io, EventKind::Other] }
}

/// Findings from `getDevState` (motion 0), `getMotionDetectConfig`, the clock and, with a
/// pre-roll, the configured key-frame interval.
async fn findings(http: &HttpClient, target: &CameraTarget, state: &CgiResult, clock: Option<i64>, pre_s: Option<u32>) -> Result<Vec<SetupFinding>, DriverError> {
    let mut out = match optional(http, target, "getMotionDetectConfig").await? {
        Some(cfg) => motion_findings(&cfg),
        None => Vec::new(),
    };
    if state.int("motionDetectAlarm") == Some(0) && !out.iter().any(|f| f.kind == FindingKind::MotionOff) {
        out.push(finding(FindingKind::MotionOff, FindingLevel::Error));
    }
    if let Some(f) = clock.and_then(clock_finding) {
        out.push(f);
    }
    if let Some(pre) = pre_s {
        let kind = optional(http, target, "getMainVideoStreamType").await?;
        if let Some(gop) = optional(http, target, "getVideoStreamParam").await?.and_then(|p| configured_gop_ms(kind.as_ref(), &p))
            && gop > i64::from(pre) * 1000
        {
            out.push(SetupFinding { stream: Some(StreamRole::Main), value_ms: Some(gop), limit_ms: Some(i64::from(pre) * 1000), ..finding(FindingKind::LongGop, FindingLevel::Warning) });
        }
    }
    Ok(out)
}

/// Whether the camera speaks the Foscam CGI, asked **without** credentials: `getDevState`
/// without `usr`/`pwd` answers a `<CGI_Result>` (result -1 or -2: no or bad login) only on a
/// Foscam. The CGI puts the password in the query string, so it is sent to no camera before
/// this says it is a Foscam (another brand's server would log it). Home Assistant's foscam
/// integration only ever talks to a host the user declared a Foscam
/// (homeassistant/components/foscam/config_flow.py); rynas probes unknown cameras, hence the
/// unauthenticated check. Over HTTPS when the camera has an HTTPS port (`http_base`).
pub async fn speaks_cgi(http: &HttpClient, target: &CameraTarget) -> Result<bool, DriverError> {
    let url = format!("{}{CGI_PATH}?cmd=getDevState", target.http_base());
    let a = http.send(target, HttpRequest::get(url, AuthMode::None)).await?;
    Ok(a.status == 200 && parse_cgi(&String::from_utf8_lossy(&a.body)).is_some())
}

async fn probe_camera(http: &HttpClient, target: &CameraTarget) -> Result<Capabilities, DriverError> {
    if !speaks_cgi(http, target).await? {
        return Err(DriverError::Unsupported("no Foscam CGI on this camera".into()));
    }
    // `getDevState` checks the login and the CGI at once. The CGI guide (2015) gives it admin
    // privilege; refused with -3 (a lower account) the camera is still a Foscam if the visitor
    // command `getProductModelName` answers, but it cannot be polled
    let (answer, state, pollable) = match call(http, target, "getDevState").await {
        Ok((a, s)) => (a, s, true),
        Err(DriverError::Unsupported(m)) if m.starts_with("getDevState") => {
            let (a, _) = call(http, target, "getProductModelName").await?;
            (a, CgiResult::default(), false)
        }
        Err(e) => return Err(e),
    };
    let clock = clock_offset(&answer, now_ms());
    let info = optional(http, target, "getDevInfo").await?;
    let model = optional(http, target, "getProductModelName").await?;
    let main_kind = optional(http, target, "getMainVideoStreamType").await?;
    let main = optional(http, target, "getVideoStreamParam").await?;
    let sub_kind = optional(http, target, "getSubVideoStreamType").await?;
    let sub = optional(http, target, "getSubVideoStreamParam").await?;
    // admin only: a lower account leaves the port to the source's own discovery
    let ports = optional(http, target, "getPortInfo").await?.map(|r| PortInfo::from_cgi(&r));
    let mut findings = findings(http, target, &state, clock, None).await?;
    if !pollable {
        findings.push(finding(FindingKind::NoEventSource, FindingLevel::Warning));
    }
    Ok(Capabilities {
        identity: identity(info.as_ref(), model.as_ref()),
        event_sources: if pollable { vec![offer()] } else { Vec::new() },
        streams: vec![main_stream(main_kind.as_ref(), main.as_ref()), sub_stream(sub_kind.as_ref(), sub.as_ref())],
        snapshot_path: Some(SNAPSHOT_PATH.into()),
        clock_offset_ms: clock,
        tls_pin: answer.tls_pin.clone(),
        findings,
        rtsp_port: ports.and_then(|p| p.rtsp_port()),
    })
}

async fn snapshot_jpeg(http: &HttpClient, target: &CameraTarget) -> Result<Vec<u8>, DriverError> {
    let answer = send(http, target, "snapPicture2").await?;
    if answer.body.starts_with(&[0xff, 0xd8]) {
        return Ok(answer.body);
    }
    let not_jpeg = || DriverError::Protocol("snapPicture2: no JPEG in the answer".into());
    match parse_cgi(&String::from_utf8_lossy(&answer.body)) {
        Some(r) => match check_result("snapPicture2", r) {
            Err(DriverError::BadCredentials) => Err(http.login_refused(target, LoginUse::FoscamCgi)),
            other => other.and_then(|_| Err(not_jpeg())),
        },
        None => Err(not_jpeg()),
    }
}

/// The Foscam CGI probe.
pub struct FoscamProbe;

impl CameraProbe for FoscamProbe {
    fn driver(&self) -> CameraDriver {
        CameraDriver::Foscam
    }

    fn probe<'a>(&'a self, http: &'a HttpClient, target: &'a CameraTarget) -> BoxFut<'a, Result<Capabilities, DriverError>> {
        Box::pin(probe_camera(http, target))
    }

    fn snapshot<'a>(&'a self, http: &'a HttpClient, target: &'a CameraTarget) -> BoxFut<'a, Result<Vec<u8>, DriverError>> {
        Box::pin(snapshot_jpeg(http, target))
    }

    fn checks<'a>(&'a self, http: &'a HttpClient, target: &'a CameraTarget, settings: &'a Settings) -> BoxFut<'a, Result<Vec<SetupFinding>, DriverError>> {
        Box::pin(async move {
            let (answer, state) = call(http, target, "getDevState").await?;
            let clock = clock_offset(&answer, now_ms());
            findings(http, target, &state, clock, Some(settings.pre_s)).await
        })
    }
}

// --- polling -----------------------------------------------------------------------------------

/// The alarm fields of one `getDevState` answer (0 disabled, 1 idle, 2 alarm).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DevState {
    pub motion: Option<u8>,
    pub io: Option<u8>,
    pub sound: Option<u8>,
    /// Newer models' smart detection (`humanDetectAlarmState`, `carDetectAlarmState`, 2 =
    /// alarm): read by openHAB's ipcamera `FoscamHandler` and by a commercial NAS recorder's
    /// Foscam parser; absent on the FI98xx.
    pub human: Option<u8>,
    pub car: Option<u8>,
}

impl DevState {
    pub fn from_cgi(r: &CgiResult) -> Self {
        let v = |k: &str| r.int(k).filter(|v| (0..=255).contains(v)).map(|v| v as u8);
        DevState {
            motion: v("motionDetectAlarm"),
            io: v("IOAlarm"),
            sound: v("soundAlarm"),
            human: v("humanDetectAlarmState"),
            car: v("carDetectAlarmState"),
        }
    }

    /// `now` over `self`: a field missing in `now` keeps its last value.
    pub fn merge(&self, now: &DevState) -> DevState {
        DevState {
            motion: now.motion.or(self.motion),
            io: now.io.or(self.io),
            sound: now.sound.or(self.sound),
            human: now.human.or(self.human),
            car: now.car.or(self.car),
        }
    }
}

/// The edges from `prev` to `now`: `(kind, topic, active)`, start on entering 2, end on
/// leaving it (to 1 or 0). An unknown field changes nothing. Human and car detection are
/// motion of a kind (the closest normalized kind); the topic keeps the camera's field name.
pub fn edges(prev: &DevState, now: &DevState) -> Vec<(EventKind, &'static str, bool)> {
    let mut out = Vec::new();
    for (kind, topic, was, is) in [
        (EventKind::Motion, "motionDetectAlarm", prev.motion, now.motion),
        (EventKind::Io, "IOAlarm", prev.io, now.io),
        (EventKind::Other, "soundAlarm", prev.sound, now.sound),
        (EventKind::Motion, "humanDetectAlarmState", prev.human, now.human),
        (EventKind::Motion, "carDetectAlarmState", prev.car, now.car),
    ] {
        let Some(is) = is else { continue };
        let was = was == Some(2);
        if is == 2 && !was {
            out.push((kind, topic, true));
        } else if is != 2 && was {
            out.push((kind, topic, false));
        }
    }
    out
}

/// Periods of the poller (shortened by the tests).
#[derive(Debug, Clone, Copy)]
struct Timing {
    poll: Duration,
    timeout: Duration,
    backoff_base: Duration,
    backoff_max: Duration,
}

const TIMING: Timing = Timing { poll: POLL, timeout: POLL_TIMEOUT, backoff_base: Duration::from_secs(1), backoff_max: BACKOFF_MAX };

impl Timing {
    /// The wait after `n` consecutive failures (0: the normal period).
    fn backoff(&self, n: u32) -> Duration {
        if n == 0 { self.poll } else { self.backoff_base.saturating_mul(1 << (n - 1).min(16)).min(self.backoff_max) }
    }
}

/// The poller's memory between answers.
struct Poller {
    camera: u64,
    prev: DevState,
    refusals: u32,
    failures: u32,
    down_since: Option<u64>,
}

impl Poller {
    /// One good answer: edges out, the source alive. `false` when nobody reads the events.
    fn answer(&mut self, raw: &str, r: &CgiResult, sink: &EventSink) -> bool {
        let now = now_ms();
        let state = DevState::from_cgi(r);
        for (kind, topic, active) in edges(&self.prev, &state) {
            tracing::debug!(camera = self.camera, topic, active, "foscam event");
            let ev = NormalizedEvent { camera: self.camera, kind, active, topic: topic.into(), raw: raw.to_string(), received_at_ms: now, camera_time: None, pulse: false };
            match sink.events.try_send(ev) {
                Ok(()) => {}
                Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => tracing::warn!(camera = self.camera, topic, active, "event channel full: event dropped"),
                Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => return false,
            }
        }
        if state.motion == Some(0) && self.prev.motion != Some(0) {
            tracing::info!(camera = self.camera, "{MOTION_OFF_MESSAGE}");
        }
        if self.down_since.is_some() {
            tracing::info!(camera = self.camera, "foscam polling answers again");
        }
        self.prev = self.prev.merge(&state);
        (self.refusals, self.failures, self.down_since) = (0, 0, None);
        let error = (state.motion == Some(0)).then(|| CameraError { code: CameraErrorCode::Unsupported, message: MOTION_OFF_MESSAGE.into(), at_ms: now });
        sink.status.send_replace(SourceStatus { subscribed: true, last_alive_ms: Some(now), down_since_ms: None, error });
        true
    }

    /// One failed poll: the wait before the next try, or the error that ends the source.
    fn failure(&mut self, e: DriverError, sink: &EventSink, timing: &Timing) -> Result<Duration, DriverError> {
        let now = now_ms();
        let down_since = *self.down_since.get_or_insert(now);
        let last_alive_ms = sink.status.borrow().last_alive_ms;
        let (wait, error) = match e {
            // `result` -2: the shared login back-off counts the refusals and turns the last
            // one into `LockedOut` (http::LOGIN_ATTEMPTS); the wait follows the same steps
            DriverError::BadCredentials => {
                self.refusals += 1;
                (Some(timing.backoff(self.refusals)), e)
            }
            // locked out (http::LOGIN_ATTEMPTS refusals) is not the end: the shared login gate
            // lets one try through every http::LOCKED_RETRY and answers `LockedOut` without
            // asking the camera until then; asking the gate again costs nothing on the network
            DriverError::LockedOut => (Some(timing.backoff_max), e),
            // -3 (the account may not read `getDevState`: admin in the CGI guide) or no Foscam
            // CGI on this port: retrying cannot fix either
            DriverError::NoCredentials | DriverError::Unsupported(_) | DriverError::NotImplemented(_) => (None, e),
            e => {
                self.failures += 1;
                (Some(timing.backoff(self.failures)), e)
            }
        };
        sink.status.send_replace(SourceStatus { subscribed: false, last_alive_ms, down_since_ms: Some(down_since), error: Some(error.to_api()) });
        match wait {
            Some(w) => {
                tracing::warn!(camera = self.camera, "foscam getDevState: {error}; next try in {} ms", w.as_millis());
                Ok(w)
            }
            None => {
                tracing::warn!(camera = self.camera, "foscam polling stopped: {error}");
                Err(error)
            }
        }
    }
}

/// Polls until `stop`; `Err` only for what retrying cannot fix (no credentials, `-3`, no
/// Foscam CGI), never for a lock-out.
async fn poll_loop(target: &CameraTarget, sink: &EventSink, mut stop: watch::Receiver<bool>, timing: Timing) -> Result<(), DriverError> {
    let camera = target.camera_id.unwrap_or(0);
    let mut poller = Poller { camera, prev: DevState::default(), refusals: 0, failures: 0, down_since: None };
    let creds = match creds_of(target) {
        Ok(c) => c,
        Err(e) => return poller.failure(e, sink, &timing).map(|_| ()),
    };
    // a fresh connection per poll, closed after the answer (HttpClient::per_request)
    let http = HttpClient::per_request()?;
    loop {
        if *stop.borrow() {
            break;
        }
        let started = Instant::now();
        let res = tokio::select! {
            r = tokio::time::timeout(timing.timeout, call(&http, target, "getDevState")) => r.unwrap_or(Err(DriverError::Timeout)),
            ch = stop.changed() => {
                if ch.is_err() { break }
                continue;
            }
        };
        // a good answer keeps the 1 s rhythm; after a failure the wait counts from now, so the
        // next try comes after the shared login back-off has run out
        let next = match res {
            Ok((answer, r)) => {
                let raw = scrub(&String::from_utf8_lossy(&answer.body), Some(creds));
                if !poller.answer(&raw, &r, sink) {
                    break;
                }
                started + timing.poll
            }
            Err(e) => Instant::now() + poller.failure(e, sink, &timing)?,
        };
        tokio::select! {
            _ = tokio::time::sleep_until(next.into()) => {}
            ch = stop.changed() => if ch.is_err() { break },
        }
    }
    sink.status.send_modify(|s| s.subscribed = false);
    Ok(())
}

/// Motion by polling `getDevState`.
pub struct DevStatePoll;

impl EventSource for DevStatePoll {
    fn driver(&self) -> EventDriver {
        EventDriver::FoscamPoll
    }

    fn run<'a>(&'a self, target: &'a CameraTarget, sink: &'a EventSink, stop: watch::Receiver<bool>) -> BoxFut<'a, Result<(), DriverError>> {
        Box::pin(poll_loop(target, sink, stop, TIMING))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use rynas_api_types::surveillance::VideoCodec;
    use tokio::sync::mpsc;

    use super::super::http::testbench::{self, FakeCam};
    use super::*;

    macro_rules! fixture {
        ($name:literal) => {
            include_str!(concat!("../../tests/fixtures/foscam/", $name))
        };
    }

    fn cgi(s: &str) -> CgiResult {
        parse_cgi(s).expect("a CGI_Result")
    }

    fn creds(user: &str, pw: &str) -> Credentials {
        Credentials { username: user.into(), password: Zeroizing::new(pw.into()) }
    }

    #[test]
    fn answers_parse() {
        let info = cgi(fixture!("getDevInfo.xml"));
        assert_eq!((info.result, info.get("devName"), info.int("timeZone")), (0, Some("Bench & Garden"), Some(-3600)));
        assert_eq!(cgi(fixture!("getDevState_idle.xml")).get("url"), Some(""));
        assert_eq!(cgi("<CGI_Result><result>-2</result><x/></CGI_Result>").get("x"), Some(""));
        let escaped = cgi("<CGI_Result><result>0</result><a>x &amp; y</a><b>100%</b><c>%zz%4</c><d>caf%C3%A9+1</d></CGI_Result>");
        assert_eq!([escaped.get("a"), escaped.get("b"), escaped.get("c"), escaped.get("d")], [Some("x & y"), Some("100%"), Some("%zz%4"), Some("café+1")]);
        for not_cgi in ["", "<html><body>404</body></html>", "<CGI_Result><foo>1</foo></CGI_Result>", "plain text"] {
            assert!(parse_cgi(not_cgi).is_none(), "{not_cgi}");
        }
        assert_eq!(check_result("x", cgi(fixture!("result_bad_login.xml"))), Err(DriverError::BadCredentials));
        assert!(matches!(check_result("x", cgi(fixture!("result_denied.xml"))), Err(DriverError::Unsupported(_))));
        assert_eq!(check_result("x", cgi("<CGI_Result><result>-5</result></CGI_Result>")), Err(DriverError::Timeout));
        assert!(matches!(check_result("x", cgi("<CGI_Result><result>-4</result></CGI_Result>")), Err(DriverError::Protocol(_))));
    }

    #[test]
    fn identity_streams_and_ports_from_answers() {
        let (info, model) = (cgi(fixture!("getDevInfo.xml")), cgi(fixture!("getProductModelName.xml")));
        assert_eq!(identity(Some(&info), Some(&model)), ProbedIdentity { vendor: "Foscam".into(), model: "FI9821W V2".into(), firmware: "2.14.1.118".into(), name: "Bench & Garden".into() });
        assert_eq!(identity(Some(&info), None).model, "FI9805W");
        // factory names and the model itself are no name
        for factory in ["IPCam", "ipcam", "Anonymous", "FI9805W", "%20"] {
            let i = cgi(&format!("<CGI_Result><result>0</result><productName>FI9805W</productName><devName>{factory}</devName></CGI_Result>"));
            assert_eq!(identity(Some(&i), None).name, "", "{factory}");
        }

        let (kind, params) = (cgi(fixture!("getMainVideoStreamType.xml")), cgi(fixture!("getVideoStreamParam.xml")));
        let main = main_stream(Some(&kind), Some(&params));
        assert_eq!((main.url_path.as_str(), main.codec, main.width, main.fps, main.bitrate), ("/videoMain", VideoCodec::Unknown, None, Some(25.0), Some(2_097_152)));
        let third = main_stream(Some(&cgi("<CGI_Result><result>0</result><streamType>2</streamType></CGI_Result>")), Some(&params));
        assert_eq!((third.fps, third.bitrate), (Some(15.0), Some(524_288)));
        assert_eq!(configured_gop_ms(Some(&kind), &params), Some(4000));

        let sub = sub_stream(Some(&cgi(fixture!("getSubVideoStreamType.xml"))), Some(&cgi(fixture!("getSubVideoStreamParam.xml"))));
        assert_eq!((sub.role, sub.url_path.as_str(), sub.fps, sub.bitrate), (StreamRole::Sub, "/videoSub", Some(10.0), Some(262_144)));
        assert_eq!(sub_stream(None, Some(&cgi(fixture!("getSubVideoStreamParam.xml")))).fps, Some(15.0), "set 0 without the admin-only type");
        let bare = (main_stream(None, None), sub_stream(None, None));
        assert_eq!((bare.0.fps, bare.1.bitrate, bare.1.url_path.as_str()), (None, None, "/videoSub"));

        let ports = PortInfo::from_cgi(&cgi(fixture!("getPortInfo.xml")));
        assert_eq!((ports.web, ports.https, ports.onvif, ports.rtsp, ports.rtsp_port()), (Some(8889), Some(443), Some(888), None, Some(8889)));
    }

    #[test]
    fn motion_config_and_clock_findings() {
        assert!(motion_findings(&cgi(fixture!("getMotionDetectConfig.xml"))).is_empty());
        let f = motion_findings(&cgi(fixture!("getMotionDetectConfig_off_empty.xml")));
        let kinds: Vec<_> = f.iter().map(|f| (f.kind, f.level)).collect();
        assert_eq!(kinds, [(FindingKind::MotionOff, FindingLevel::Error), (FindingKind::EmptySchedule, FindingLevel::Warning)]);
        assert_eq!(clock_finding(29 * 60_000).map(|f| (f.kind, f.value_ms)), Some((FindingKind::ClockOffset, Some(29 * 60_000))));
        assert_eq!(clock_finding(-5_000), None);
    }

    #[test]
    fn http_dates() {
        assert_eq!(parse_http_date("Sun, 06 Nov 1994 08:49:37 GMT"), Some(784_111_777));
        assert_eq!(parse_http_date("Thu, 01 Jan 1970 00:00:00 GMT"), Some(0));
        assert_eq!(parse_http_date("Tue, 29 Feb 2028 00:00:00 GMT"), Some(1_835_395_200));
        for bad in ["", "yesterday", "Sun, 06 Foo 1994 08:49:37 GMT", "Sun, 06 Nov 1994 25:00:00 GMT"] {
            assert_eq!(parse_http_date(bad), None, "{bad}");
        }
    }

    #[test]
    fn dev_state_edges_both_ways() {
        let idle = DevState::from_cgi(&cgi(fixture!("getDevState_idle.xml")));
        let motion = DevState::from_cgi(&cgi(fixture!("getDevState_motion.xml")));
        let off = DevState::from_cgi(&cgi(fixture!("getDevState_disabled.xml")));
        assert_eq!((idle.motion, motion.motion, off.motion), (Some(1), Some(2), Some(0)));
        assert!(edges(&DevState::default(), &idle).is_empty());
        assert_eq!(edges(&idle, &motion), [(EventKind::Motion, "motionDetectAlarm", true), (EventKind::Io, "IOAlarm", true)]);
        assert_eq!(edges(&motion, &idle), [(EventKind::Motion, "motionDetectAlarm", false), (EventKind::Io, "IOAlarm", false)]);
        assert_eq!(edges(&motion, &off)[0], (EventKind::Motion, "motionDetectAlarm", false));
        assert_eq!(edges(&DevState::default(), &motion).len(), 2, "motion already on at the first answer starts an event");
        assert!(edges(&motion, &motion).is_empty());
        let unknown = DevState::default();
        assert!(edges(&motion, &unknown).is_empty(), "a missing field ends nothing");
        assert_eq!(motion.merge(&unknown), motion);

        // newer models: human and car detection, motion of a kind under their own topics
        let human = DevState::from_cgi(&cgi(fixture!("getDevState_human.xml")));
        assert_eq!((idle.human, human.human, human.car), (None, Some(2), Some(1)));
        assert_eq!(edges(&idle, &human), [(EventKind::Motion, "humanDetectAlarmState", true)]);
        let car = DevState { car: Some(2), ..human };
        assert_eq!(edges(&human, &car), [(EventKind::Motion, "carDetectAlarmState", true)]);
        let both_end = DevState { human: Some(1), car: Some(1), ..human };
        assert_eq!(edges(&car, &both_end), [(EventKind::Motion, "humanDetectAlarmState", false), (EventKind::Motion, "carDetectAlarmState", false)]);
        assert_eq!(human.merge(&idle).human, Some(2), "a field the answer lacks keeps its value");
    }

    #[test]
    fn credentials_never_in_urls_or_texts() {
        let t = CameraTarget { address: rynas_api_types::surveillance::CameraAddress { host: "192.0.2.10".into(), http_port: 8887, ..Default::default() }, ..Default::default() };
        let c = creds("adm in", "p&ss=w0rd");
        let url = cgi_url(&t, &c, "getDevState");
        assert_eq!(url.as_str(), "http://192.0.2.10:8887/cgi-bin/CGIProxy.fcgi?cmd=getDevState&usr=adm%20in&pwd=p%26ss%3Dw0rd");
        let shown = http::redact_url(&url);
        assert!(!shown.contains("adm%20in") && !shown.contains("p%26ss"), "{shown}");

        let bench = creds(testbench::USER, testbench::PASSWORD);
        let echoed = "error sending request for url (http://127.0.0.1:1/cgi-bin/CGIProxy.fcgi?cmd=getDevState&usr=bench&pwd=bench-pass)";
        assert_eq!(scrub(echoed, Some(&bench)), "error sending request for url (http://127.0.0.1:1/cgi-bin/CGIProxy.fcgi?cmd=getDevState&usr=***&pwd=***)");
        assert_eq!(scrub("USR=x PWD=y", None), "USR=*** PWD=***");
        let e = scrub_error(DriverError::Unreachable(format!("{echoed} / bench-pass")), Some(&bench));
        let text = format!("{e} {e:?} {}", e.to_api().message);
        assert!(!text.contains(testbench::PASSWORD) && !text.contains("usr=bench"), "{text}");
    }

    #[test]
    fn backoff_follows_the_shared_login_steps() {
        assert_eq!(TIMING.backoff(0), POLL);
        for n in 1..=10 {
            assert_eq!(TIMING.backoff(n), http::login_backoff(n), "{n}");
        }
        assert_eq!(TIMING.backoff(30), BACKOFF_MAX);
    }

    #[test]
    fn misses_back_off_and_refused_commands_end_the_poller() {
        let (etx, _erx) = mpsc::channel(1);
        let (stx, srx) = watch::channel(SourceStatus { last_alive_ms: Some(7), ..Default::default() });
        let sink = EventSink { events: etx, status: stx };
        let mut p = Poller { camera: 1, prev: DevState::default(), refusals: 0, failures: 0, down_since: None };
        assert_eq!(p.failure(DriverError::Timeout, &sink, &FAST), Ok(Duration::from_millis(50)));
        assert_eq!(p.failure(DriverError::Unreachable("reset".into()), &sink, &FAST), Ok(Duration::from_millis(100)));
        let first_down = srx.borrow().down_since_ms;
        let end = p.failure(DriverError::Unsupported("getDevState (result -3: no permission or not supported)".into()), &sink, &FAST);
        assert!(matches!(end, Err(DriverError::Unsupported(_))), "{end:?}");
        let s = srx.borrow().clone();
        assert_eq!((s.subscribed, s.last_alive_ms, s.down_since_ms, s.error.map(|e| e.code)), (false, Some(7), first_down, Some(CameraErrorCode::Unsupported)));
    }

    // --- against tools/ui-audit/fakecam.py ----------------------------------------------------

    /// Everything the tests' tracing writes.
    #[derive(Clone, Default)]
    struct Logs(Arc<Mutex<Vec<u8>>>);

    impl std::io::Write for Logs {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Logs {
        type Writer = Logs;
        fn make_writer(&'a self) -> Logs {
            self.clone()
        }
    }

    impl Logs {
        fn text(&self) -> String {
            String::from_utf8_lossy(&self.0.lock().unwrap()).into_owned()
        }
    }

    /// Captures every log line of this (current-thread) test, every level.
    fn capture() -> (Logs, crate::testlog::Guard) {
        let logs = Logs::default();
        let sub = tracing_subscriber::fmt().with_writer(logs.clone()).with_ansi(false).with_max_level(tracing::Level::TRACE).finish();
        (logs, crate::testlog::set_default(sub))
    }

    fn assert_clean(what: &str, text: &str) {
        for secret in [testbench::PASSWORD, "usr=bench", "pwd=bench", "wrong-secret"] {
            assert!(!text.contains(secret), "{what} holds {secret:?}: {text}");
        }
    }

    const FAST: Timing = Timing { poll: POLL, timeout: Duration::from_millis(1000), backoff_base: Duration::from_millis(50), backoff_max: Duration::from_millis(200) };

    struct Running {
        events: mpsc::Receiver<NormalizedEvent>,
        status: watch::Receiver<SourceStatus>,
        stop: watch::Sender<bool>,
        task: tokio::task::JoinHandle<Result<(), DriverError>>,
    }

    fn start(target: CameraTarget, timing: Timing) -> Running {
        let (etx, events) = mpsc::channel(64);
        let (stx, status) = watch::channel(SourceStatus::default());
        let (stop, stop_rx) = watch::channel(false);
        let task = tokio::spawn(async move {
            let sink = EventSink { events: etx, status: stx };
            poll_loop(&target, &sink, stop_rx, timing).await
        });
        Running { events, status, stop, task }
    }

    async fn wait_status(rx: &mut watch::Receiver<SourceStatus>, secs: u64, what: &str, f: impl Fn(&SourceStatus) -> bool) -> SourceStatus {
        let got = tokio::time::timeout(Duration::from_secs(secs), rx.wait_for(|s| f(s))).await.ok().and_then(|r| r.ok().map(|s| s.clone()));
        got.unwrap_or_else(|| panic!("status never became {what}: {:?}", *rx.borrow()))
    }

    async fn next_event(r: &mut Running, max: Duration) -> (NormalizedEvent, Duration) {
        let t0 = Instant::now();
        let ev = tokio::time::timeout(max, r.events.recv()).await.expect("an event in time").expect("events open");
        (ev, t0.elapsed())
    }

    #[tokio::test(flavor = "current_thread")]
    async fn probe_snapshot_ports_and_checks_against_fakecam() {
        let (logs, _guard) = capture();
        let Some(cam) = FakeCam::start("foscam", &["--rtsp-port", "18554"]) else { return };
        let http = HttpClient::new().unwrap();
        let t = cam.target(Some(testbench::PASSWORD));

        let caps = FoscamProbe.probe(&http, &t).await.expect("probe");
        assert_eq!(caps.identity, ProbedIdentity { vendor: "Foscam".into(), model: "FI9831W".into(), firmware: "2.11.1.120_p5".into(), name: "Front door".into() });
        let paths: Vec<_> = caps.streams.iter().map(|s| (s.role, s.url_path.as_str())).collect();
        assert_eq!(paths, [(StreamRole::Main, "/videoMain"), (StreamRole::Sub, "/videoSub")]);
        assert_eq!((caps.event_sources, caps.snapshot_path.as_deref()), (vec![offer()], Some(SNAPSHOT_PATH)));
        assert!(caps.findings.is_empty(), "{:?}", caps.findings);
        assert!(caps.clock_offset_ms.is_some_and(|o| o.abs() < 3000), "{:?}", caps.clock_offset_ms);

        let jpg = FoscamProbe.snapshot(&http, &t).await.expect("snapshot");
        assert_eq!(jpg[..2], [0xff, 0xd8]);
        let ports = port_info(&http, &t).await.expect("getPortInfo");
        assert_eq!((ports.web, ports.rtsp_port()), (Some(cam.port), Some(18554)));

        // the home Foscams: clock ~29 min off; motion detection switched off on the camera
        cam.ctl("clock?offset=1740").await;
        cam.ctl("quirk?set=motionoff").await;
        let f = FoscamProbe.checks(&http, &t, &Settings::default()).await.expect("checks");
        assert!(f.iter().any(|f| f.kind == FindingKind::MotionOff && f.level == FindingLevel::Error), "{f:?}");
        let clock = f.iter().find(|f| f.kind == FindingKind::ClockOffset).and_then(|f| f.value_ms).expect("clock finding");
        assert!((clock - 1_740_000).abs() < 3000, "{clock}");

        assert_eq!(FoscamProbe.probe(&http, &cam.target(None)).await, Err(DriverError::NoCredentials));
        let e = FoscamProbe.probe(&http, &cam.target(Some("wrong-secret"))).await.expect_err("refused");
        assert_eq!(e, DriverError::BadCredentials);
        assert_clean("the error", &format!("{e} {e:?}"));

        let text = logs.text();
        assert!(text.contains("foscam request") && text.contains("usr=***&pwd=***"), "logs not captured: {text}");
        assert_clean("the logs", &text);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn polling_shows_motion_within_1_5_s_both_ways() {
        let Some(cam) = FakeCam::start("foscam", &[]) else { return };
        let mut r = start(cam.target(Some(testbench::PASSWORD)), TIMING);
        wait_status(&mut r.status, 5, "subscribed", |s| s.subscribed).await;

        cam.ctl("motion?on=1").await;
        let (ev, took) = next_event(&mut r, Duration::from_secs(3)).await;
        assert!(took <= Duration::from_millis(1500), "motion seen after {took:?}");
        assert_eq!((ev.camera, ev.kind, ev.active, ev.topic.as_str()), (u64::from(cam.port), EventKind::Motion, true, "motionDetectAlarm"));
        assert!(ev.raw.contains("<motionDetectAlarm>2</motionDetectAlarm>") && ev.camera_time.is_none());
        assert!(ev.received_at_ms.abs_diff(now_ms()) < 2000);

        cam.ctl("motion?on=0").await;
        let (ev, took) = next_event(&mut r, Duration::from_secs(3)).await;
        assert!(took <= Duration::from_millis(1500), "end seen after {took:?}");
        assert_eq!((ev.kind, ev.active), (EventKind::Motion, false));

        let s = r.status.borrow().clone();
        assert!(s.subscribed && s.last_alive_ms.is_some() && s.error.is_none() && s.down_since_ms.is_none(), "{s:?}");

        cam.ctl("quirk?set=motionoff").await;
        let s = wait_status(&mut r.status, 3, "motion off", |s| s.error.is_some()).await;
        assert_eq!(s.error.map(|e| e.message), Some(MOTION_OFF_MESSAGE.to_string()));
        assert!(s.subscribed);

        r.stop.send(true).unwrap();
        let res = tokio::time::timeout(Duration::from_secs(3), r.task).await.expect("stops").expect("joins");
        assert_eq!(res, Ok(()));
        assert!(!r.status.borrow().subscribed);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn polling_survives_resets_slowness_and_a_changed_password() {
        let (logs, _guard) = capture();
        let Some(cam) = FakeCam::start("foscam", &[]) else { return };
        let mut r = start(cam.target(Some(testbench::PASSWORD)), FAST);
        wait_status(&mut r.status, 5, "subscribed", |s| s.subscribed).await;

        cam.ctl("fault?mode=reset").await;
        let s = wait_status(&mut r.status, 5, "down", |s| !s.subscribed && s.error.is_some()).await;
        assert!(s.down_since_ms.is_some() && s.last_alive_ms.is_some(), "{s:?}");
        assert_clean("the status", &format!("{s:?}"));
        cam.ctl("fault?mode=none").await;
        let s = wait_status(&mut r.status, 5, "back", |s| s.subscribed).await;
        assert!(s.down_since_ms.is_none() && s.error.is_none());

        cam.ctl("fault?mode=slow&delay=2").await;
        let s = wait_status(&mut r.status, 5, "timed out", |s| !s.subscribed).await;
        assert_eq!(s.error.map(|e| e.code), Some(CameraErrorCode::Timeout));
        cam.ctl("fault?mode=none").await;
        wait_status(&mut r.status, 8, "back after slowness", |s| s.subscribed).await;

        cam.ctl("fault?mode=wrongpass").await;
        let s = wait_status(&mut r.status, 5, "refused", |s| !s.subscribed).await;
        assert_eq!(s.error.as_ref().map(|e| e.code), Some(CameraErrorCode::BadCredentials));
        assert_clean("the status", &format!("{s:?}"));
        cam.ctl("fault?mode=none").await;
        wait_status(&mut r.status, 10, "back after the password came back", |s| s.subscribed).await;

        r.stop.send(true).unwrap();
        assert_eq!(tokio::time::timeout(Duration::from_secs(5), r.task).await.expect("stops").expect("joins"), Ok(()));
        let text = logs.text();
        assert!(text.contains("foscam getDevState"), "failures not logged: {text}");
        assert_clean("the logs", &text);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn polling_waits_out_a_lockout_and_stops_without_credentials() {
        let Some(cam) = FakeCam::start("foscam", &[]) else { return };
        let t = cam.target(Some("wrong-secret"));
        let http = HttpClient::new().unwrap();
        for _ in 0..http::LOGIN_ATTEMPTS {
            http.login_refused(&t, LoginUse::FoscamCgi);
        }
        // locked out: the source keeps running, reports it and never asks the camera until the
        // gate opens again (http::LOCKED_RETRY)
        let mut r = start(t, FAST);
        let s = wait_status(&mut r.status, 3, "locked out", |s| s.error.is_some()).await;
        assert_eq!((s.subscribed, s.error.map(|e| e.code)), (false, Some(CameraErrorCode::LockedOut)));
        assert!(s.down_since_ms.is_some());
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert!(!r.task.is_finished(), "a lock-out does not end the source");
        assert_eq!(r.status.borrow().error.as_ref().map(|e| e.code), Some(CameraErrorCode::LockedOut));
        assert_eq!(cam.ctl("").await["requests"], 0, "a locked-out camera is not asked");
        r.stop.send(true).unwrap();
        assert_eq!(tokio::time::timeout(Duration::from_secs(3), &mut r.task).await.expect("stops").expect("joins"), Ok(()));

        let r = start(cam.target(None), FAST);
        assert_eq!(r.task.await.unwrap(), Err(DriverError::NoCredentials));
        assert_eq!(r.status.borrow().error.as_ref().map(|e| e.code), Some(CameraErrorCode::NoCredentials));
    }
}
