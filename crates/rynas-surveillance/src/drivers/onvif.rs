//! ONVIF: device service (`GetSystemDateAndTime` pre-auth for the clock offset,
//! `GetDeviceInformation`, `GetScopes` for the camera's name, `GetServices`/`GetCapabilities`), media (`GetProfiles`,
//! `GetStreamUri`, `GetSnapshotUri`), snapshot, and events through a PullPoint subscription
//! (`CreatePullPointSubscription`, long-poll `PullMessages` PT60S, `Renew` at half the
//! termination, `Unsubscribe` on stop). Own SOAP over quick-xml (`soap`, D-SV-ONVIF: `oxvif`
//! may come behind the same types later); elements matched by local name, whatever the prefix.
//!
//! **Owner: work package B.** Uses [`super::http`] (owner C) for transport; WS-Security lives
//! here ([`username_token`]).
//!
//! - Every call carries a WS-UsernameToken (PasswordDigest) whose `Created` is the NAS clock plus
//!   the offset measured with the unauthenticated `GetSystemDateAndTime` (D-SV-CLOCK); a refused
//!   token measures the offset again once before counting as a refusal (the shared login
//!   back-off of [`super::http`]); a camera that answers 401 gets the same envelope again with
//!   HTTP Digest.
//! - Host and port are always the typed ones (D-SV-CAMHOST): XAddrs, stream, snapshot and
//!   subscription URLs contribute only their path and query.
//! - Without credentials the probe returns what the camera tells anyone (identity, clock).
//! - [`PullPoint`] lives in `events`: topic table, renew, re-subscribe, no leaked pull points.
//! - Tests: unit tests on scrubbed fixtures (`tests/fixtures/onvif/`) and end-to-end tests
//!   against `tools/ui-audit/fakecam.py` (`onvif` and `abus` cameras) in `onvif/tests.rs`.

mod events;
mod soap;

use std::time::Duration;

use rynas_api_types::surveillance::{
    CameraDriver, EventDriver, EventKind, EventSourceOffer, FindingKind, FindingLevel, ProbedIdentity, SetupFinding, Settings, StreamInfo, StreamRole,
    VideoCodec,
};
use tokio::sync::watch;

use self::soap::{Fault, Node};
use super::http::{AuthMode, HttpClient, HttpRequest, LoginUse};
use super::{BoxFut, CameraProbe, CameraTarget, Capabilities, Credentials, DriverError, EventSink, EventSource, now_ms, path_and_query};

/// A camera clock further off than this is reported ([`FindingKind::ClockOffset`]).
pub const CLOCK_WARN_MS: i64 = 60_000;

/// The `<wsse:Security>` header for one request: `now_ms` is the NAS clock, `clock_offset_ms`
/// the camera's offset. `PasswordDigest = Base64(SHA-1(nonce + created + password))`, 16-byte
/// nonce from the system's random source.
pub fn username_token(creds: &Credentials, now_ms: u64, clock_offset_ms: i64) -> Result<String, DriverError> {
    let mut nonce = [0u8; 16];
    getrandom::fill(&mut nonce).map_err(|_| DriverError::Protocol("no random source for the WS-Security nonce".into()))?;
    Ok(token_with(creds, &nonce, now_ms as i64 + clock_offset_ms))
}

/// `Created` in Zulu form with whole seconds: onvif-zeep-async (`onvif/client.py`,
/// `UsernameDigestTokenDtDiff`) forces `zulu_timestamp` because Hikvision firmware rejects a
/// `+00:00` offset; element names and types as go2rtc `pkg/onvif/envelope.go`.
fn token_with(creds: &Credentials, nonce: &[u8], created_ms: i64) -> String {
    use base64::Engine;
    use sha1::{Digest, Sha1};
    let b64 = base64::engine::general_purpose::STANDARD;
    let created = soap::format_datetime(created_ms);
    let mut buf = zeroize::Zeroizing::new(Vec::with_capacity(nonce.len() + created.len() + creds.password.len()));
    buf.extend_from_slice(nonce);
    buf.extend_from_slice(created.as_bytes());
    buf.extend_from_slice(creds.password.as_bytes());
    let digest = Sha1::digest(buf.as_slice());
    format!(
        "<wsse:Security s:mustUnderstand=\"1\" xmlns:wsse=\"{}\" xmlns:wsu=\"{}\"><wsse:UsernameToken><wsse:Username>{}</wsse:Username>\
         <wsse:Password Type=\"http://docs.oasis-open.org/wss/2004/01/oasis-200401-wss-username-token-profile-1.0#PasswordDigest\">{}</wsse:Password>\
         <wsse:Nonce EncodingType=\"http://docs.oasis-open.org/wss/2004/01/oasis-200401-wss-soap-message-security-1.0#Base64Binary\">{}</wsse:Nonce>\
         <wsu:Created>{created}</wsu:Created></wsse:UsernameToken></wsse:Security>",
        soap::NS_WSSE,
        soap::NS_WSU,
        soap::esc(&creds.username),
        b64.encode(digest.as_slice()),
        b64.encode(nonce),
    )
}

/// Why an ONVIF call failed: a driver error, or the camera's SOAP fault (kept for the callers
/// that act on it: subscription gone, operation not offered).
#[derive(Debug, Clone)]
enum OnvifError {
    Driver(DriverError),
    Fault(Fault),
}

impl From<DriverError> for OnvifError {
    fn from(e: DriverError) -> Self {
        OnvifError::Driver(e)
    }
}

impl OnvifError {
    fn refused(&self) -> bool {
        matches!(self, OnvifError::Driver(DriverError::BadCredentials | DriverError::LockedOut))
    }

    fn into_driver(self, creds: Option<&Credentials>) -> DriverError {
        match self {
            OnvifError::Driver(e) => e,
            OnvifError::Fault(f) if f.is_auth() => DriverError::BadCredentials,
            OnvifError::Fault(f) if f.is_unsupported() => DriverError::Unsupported(super::http::redact(&f.describe(), creds)),
            OnvifError::Fault(f) => DriverError::Protocol(super::http::redact(&f.describe(), creds)),
        }
    }
}

/// Service addresses (path and query only) read from `GetServices` or `GetCapabilities`.
#[derive(Debug, Clone, Default, PartialEq)]
struct Services {
    media: Option<String>,
    events: Option<String>,
    /// The port the camera announced for its media service (tells whether a snapshot URI is on
    /// the ONVIF server or on the web server).
    media_port: Option<u16>,
}

/// One media profile with a video encoder.
#[derive(Debug, Clone, PartialEq)]
struct Profile {
    token: String,
    codec: VideoCodec,
    width: Option<u32>,
    height: Option<u32>,
    fps: Option<f32>,
    bitrate: Option<u32>,
    audio: Option<String>,
}

impl Profile {
    fn area(&self) -> u64 {
        u64::from(self.width.unwrap_or(0)) * u64::from(self.height.unwrap_or(0))
    }

    fn recordable(&self) -> bool {
        matches!(self.codec, VideoCodec::H264 | VideoCodec::H265)
    }

    fn stream(&self, role: StreamRole, url_path: String) -> StreamInfo {
        StreamInfo {
            role,
            url_path,
            codec: self.codec,
            width: self.width,
            height: self.height,
            fps: self.fps,
            bitrate: self.bitrate,
            gop_ms: None,
            audio_codec: self.audio.clone(),
        }
    }
}

/// One camera's ONVIF conversation: the typed address, the measured clock offset and whether
/// the camera wants HTTP Digest on top of (or instead of) WS-Security.
struct Session<'a> {
    http: &'a HttpClient,
    target: &'a CameraTarget,
    offset_ms: i64,
    http_digest: bool,
}

impl<'a> Session<'a> {
    fn new(http: &'a HttpClient, target: &'a CameraTarget) -> Self {
        Session { http, target, offset_ms: target.clock_offset_ms, http_digest: false }
    }

    fn creds(&self) -> Option<&'a Credentials> {
        self.target.credentials.as_ref()
    }

    /// `http://host:onvif_port` as typed.
    fn base(&self) -> String {
        let d = self.target.onvif_device_url();
        match d.find("://").and_then(|i| d[i + 3..].find('/').map(|j| i + 3 + j)) {
            Some(end) => d[..end].to_string(),
            None => d,
        }
    }

    fn device_url(&self) -> String {
        self.target.onvif_device_url()
    }

    /// A camera URL (or path) on the typed host and ONVIF port.
    fn url(&self, camera_url: &str) -> String {
        format!("{}{}", self.base(), path_and_query(camera_url))
    }

    /// One POST; `long` is the answer budget of a long poll instead of the client's default.
    async fn post(&self, url: &str, envelope: String, long: Option<Duration>) -> Result<(u16, Vec<u8>), DriverError> {
        let mut req = HttpRequest::soap(url.to_string(), envelope);
        if self.http_digest {
            req.auth = AuthMode::Challenge;
        }
        let a = match long {
            Some(d) => self.http.send_with_timeout(self.target, req, d).await?,
            None => self.http.send(self.target, req).await?,
        };
        Ok((a.status, a.body))
    }

    /// One SOAP call; answers the operation's response element (the first child of `Body`).
    async fn call(&mut self, url: &str, headers: &str, body: &str, auth: bool, long: Option<Duration>) -> Result<Node, OnvifError> {
        if auth {
            self.http.login_gate(self.target, LoginUse::OnvifToken)?;
        }
        let mut resynced = false;
        loop {
            let security = match (auth, self.creds()) {
                (true, Some(c)) => Some(username_token(c, now_ms(), self.offset_ms)?),
                (true, None) => return Err(DriverError::NoCredentials.into()),
                (false, _) => None,
            };
            let (status, raw) = self.post(url, soap::envelope(security.as_deref(), headers, body), long).await?;
            if raw.len() > soap::MAX_ANSWER {
                return Err(DriverError::Protocol("answer too large".into()).into());
            }
            let text = String::from_utf8_lossy(&raw);
            let root = soap::parse(&text).ok();
            let soap_body = root.as_ref().filter(|r| r.name == "Envelope").and_then(|r| r.child("Body"));
            let fault = soap_body.and_then(soap::fault);
            if status == 401 || fault.as_ref().is_some_and(Fault::is_auth) {
                if !auth {
                    return Err(DriverError::BadCredentials.into());
                }
                if !resynced {
                    resynced = true;
                    if self.measure_clock().await.is_ok() {
                        continue;
                    }
                }
                if status == 401 && !self.http_digest {
                    self.http_digest = true;
                    continue;
                }
                return Err(self.http.login_refused(self.target, LoginUse::OnvifToken).into());
            }
            if let Some(f) = fault {
                return Err(OnvifError::Fault(f));
            }
            if !(200..300).contains(&status) {
                return Err(DriverError::Protocol(format!("HTTP {status} from the ONVIF service")).into());
            }
            let Some(b) = soap_body else { return Err(DriverError::Protocol("not a SOAP answer".into()).into()) };
            if auth {
                self.http.login_accepted(self.target, LoginUse::OnvifToken);
            }
            return b.children.first().cloned().ok_or_else(|| DriverError::Protocol("empty SOAP body".into()).into());
        }
    }

    /// `GetSystemDateAndTime`: camera clock minus NAS clock (the middle of the request), from
    /// `UTCDateTime`, else from the HTTP `Date` header. Asked without credentials first, then
    /// with them when refused (onvif-zeep-async `onvif/client.py`: `authless_GetSystemDateAndTime`,
    /// on a fault the authenticated call; its offset is the camera's UTC time minus now, ours
    /// takes the middle of the round trip and half a second for the whole seconds).
    async fn measure_clock(&mut self) -> Result<i64, DriverError> {
        let mut with_token = false;
        loop {
            let t0 = now_ms() as i64;
            let security = match (with_token, self.creds()) {
                (true, Some(c)) => Some(username_token(c, now_ms(), self.offset_ms)?),
                _ => None,
            };
            let mut req = HttpRequest::soap(self.device_url(), soap::envelope(security.as_deref(), "", "<tds:GetSystemDateAndTime/>"));
            req.auth = AuthMode::None;
            let a = self.http.send(self.target, req).await?;
            let mid = (t0 + now_ms() as i64) / 2;
            let text = String::from_utf8_lossy(&a.body);
            let root = soap::parse(&text).ok();
            if let Some(cam) = root.as_ref().and_then(|r| r.find("UTCDateTime")).and_then(utc_of) {
                self.offset_ms = cam + 500 - mid;
                return Ok(self.offset_ms);
            }
            let refused = a.status == 401 || root.as_ref().and_then(|r| r.child("Body")).and_then(soap::fault).is_some();
            if refused && !with_token && self.creds().is_some() {
                with_token = true;
                continue;
            }
            // last resort, the Date header (whole seconds; Hikvision writes its local time there
            // labelled GMT: research/cameras-and-events.md §1.3, so only without UTCDateTime)
            if let Some(cam) = a.date().and_then(soap::parse_http_date) {
                self.offset_ms = cam + 500 - mid;
                return Ok(self.offset_ms);
            }
            return Err(DriverError::Protocol(format!("no time in the GetSystemDateAndTime answer (HTTP {})", a.status)));
        }
    }

    fn auth(&self) -> bool {
        self.creds().is_some()
    }

    async fn identity(&mut self) -> Result<ProbedIdentity, OnvifError> {
        let dev = self.device_url();
        let r = self.call(&dev, "", "<tds:GetDeviceInformation/>", self.auth(), None).await?;
        let mut id = ProbedIdentity {
            vendor: r.text_at(&["Manufacturer"]).unwrap_or("").to_string(),
            model: r.text_at(&["Model"]).unwrap_or("").to_string(),
            firmware: r.text_at(&["FirmwareVersion"]).unwrap_or("").to_string(),
            name: String::new(),
        };
        // the name scope (`GetScopes`, the same scopes WS-Discovery announces); a camera that
        // refuses or lacks it just has no name
        if let Ok(r) = self.call(&dev, "", "<tds:GetScopes/>", self.auth(), None).await {
            let mut items = Vec::new();
            r.find_all("ScopeItem", &mut items);
            id.name = crate::discovery::name_scope(items.iter().map(|n| n.text.as_str()), &id.vendor, &id.model);
        }
        Ok(id)
    }

    /// `GetServices`, else `GetCapabilities` (older firmware).
    async fn services(&mut self) -> Result<Services, OnvifError> {
        let dev = self.device_url();
        let auth = self.auth();
        match self.call(&dev, "", "<tds:GetServices><tds:IncludeCapability>false</tds:IncludeCapability></tds:GetServices>", auth, None).await {
            Ok(r) => {
                let s = parse_services(&r);
                if s.media.is_some() {
                    return Ok(s);
                }
            }
            Err(e) if e.refused() => return Err(e),
            Err(_) => {}
        }
        let r = self.call(&dev, "", "<tds:GetCapabilities><tds:Category>All</tds:Category></tds:GetCapabilities>", auth, None).await?;
        Ok(parse_capabilities(&r))
    }

    fn media_url(&self, svc: &Services) -> String {
        self.url(svc.media.as_deref().unwrap_or("/onvif/media_service"))
    }

    async fn profiles(&mut self, svc: &Services) -> Result<Vec<Profile>, OnvifError> {
        let url = self.media_url(svc);
        let r = self.call(&url, "", "<trt:GetProfiles/>", self.auth(), None).await?;
        Ok(parse_profiles(&r))
    }

    async fn media_uri(&mut self, svc: &Services, op: &str, token: &str) -> Result<String, OnvifError> {
        let url = self.media_url(svc);
        let setup = if op == "GetStreamUri" {
            "<trt:StreamSetup><tt:Stream>RTP-Unicast</tt:Stream><tt:Transport><tt:Protocol>RTSP</tt:Protocol></tt:Transport></trt:StreamSetup>"
        } else {
            ""
        };
        let body = format!("<trt:{op}>{setup}<trt:ProfileToken>{}</trt:ProfileToken></trt:{op}>", soap::esc(token));
        let r = self.call(&url, "", &body, self.auth(), None).await?;
        r.find("Uri").map(|u| u.text.clone()).filter(|u| !u.is_empty()).ok_or_else(|| DriverError::Protocol(format!("no URI in the {op} answer")).into())
    }

    async fn event_kinds(&mut self, events_path: &str) -> Result<Vec<EventKind>, OnvifError> {
        let url = self.url(events_path);
        let r = self.call(&url, "", "<tev:GetEventProperties/>", self.auth(), None).await?;
        Ok(events::topic_kinds(&r))
    }

    /// Profiles → main and sub streams with their RTSP path and query, and the port of the
    /// first `rtsp://` URI (554 when it names none).
    async fn streams(&mut self, svc: &Services) -> Result<(Vec<StreamInfo>, Vec<Profile>, Option<u16>), OnvifError> {
        let profiles = self.profiles(svc).await?;
        let (main, sub) = pick_streams(&profiles);
        let mut out = Vec::new();
        let mut port = None;
        for (role, p) in [(StreamRole::Main, main), (StreamRole::Sub, sub)] {
            let Some(p) = p else { continue };
            match self.media_uri(svc, "GetStreamUri", &p.token).await {
                Ok(uri) => {
                    if port.is_none() && uri.trim().to_ascii_lowercase().starts_with("rtsp://") {
                        port = url_port(uri.trim()).filter(|p| *p != 0);
                    }
                    out.push(p.stream(role, path_and_query(&uri)));
                }
                Err(e) if e.refused() => return Err(e),
                Err(e) => tracing::debug!("ONVIF GetStreamUri {}: {}", p.token, e.into_driver(self.creds())),
            }
        }
        Ok((out, profiles, port))
    }

    /// The snapshot URL on the typed host: on the ONVIF port when the camera announced its
    /// snapshot on the same server as its media service, else on the typed web port; and its
    /// path and query.
    async fn snapshot_url(&mut self, svc: &Services, profiles: &[Profile]) -> Result<Option<(String, String)>, OnvifError> {
        let (main, sub) = pick_streams(profiles);
        for p in [main, sub].into_iter().flatten() {
            match self.media_uri(svc, "GetSnapshotUri", &p.token).await {
                Ok(uri) => {
                    let path = path_and_query(&uri);
                    let same_server = !uri.starts_with("https") && (svc.media_port.is_none() || url_port(&uri) == svc.media_port);
                    let base = if same_server { self.base() } else { self.target.http_base() };
                    return Ok(Some((format!("{base}{path}"), path)));
                }
                Err(e) if e.refused() => return Err(e),
                Err(_) => {}
            }
        }
        Ok(None)
    }
}

fn utc_of(n: &Node) -> Option<i64> {
    let num = |path: &[&str]| n.text_at(path).and_then(|t| t.parse::<i64>().ok());
    soap::utc_ms(
        num(&["Date", "Year"])?,
        num(&["Date", "Month"])?,
        num(&["Date", "Day"])?,
        num(&["Time", "Hour"])?,
        num(&["Time", "Minute"])?,
        num(&["Time", "Second"])?,
    )
}

/// The port of a URL (scheme default when absent).
fn url_port(url: &str) -> Option<u16> {
    let (scheme, rest) = url.split_once("://")?;
    let auth = rest.split(['/', '?']).next()?;
    let auth = auth.rsplit_once('@').map_or(auth, |(_, h)| h);
    let port = if auth.starts_with('[') { auth.rsplit_once("]:").map(|(_, p)| p) } else { auth.rsplit_once(':').map(|(_, p)| p) };
    match port {
        Some(p) => p.parse().ok(),
        None => match scheme.to_ascii_lowercase().as_str() {
            "https" => Some(443),
            "rtsp" => Some(554),
            _ => Some(80),
        },
    }
}

fn parse_services(r: &Node) -> Services {
    let mut s = Services::default();
    for svc in r.children_named("Service") {
        let (Some(ns), Some(x)) = (svc.text_at(&["Namespace"]), svc.text_at(&["XAddr"])) else { continue };
        match ns {
            soap::NS_MEDIA => {
                s.media = Some(path_and_query(x));
                s.media_port = url_port(x);
            }
            soap::NS_EVENTS => s.events = Some(path_and_query(x)),
            _ => {}
        }
    }
    s
}

fn parse_capabilities(r: &Node) -> Services {
    let mut s = Services::default();
    let Some(c) = r.child("Capabilities") else { return s };
    if let Some(x) = c.text_at(&["Media", "XAddr"]) {
        s.media = Some(path_and_query(x));
        s.media_port = url_port(x);
    }
    if let Some(ev) = c.child("Events") {
        let pull = ev.text_at(&["WSPullPointSupport"]).is_none_or(|v| v.eq_ignore_ascii_case("true") || v == "1");
        if pull {
            s.events = ev.text_at(&["XAddr"]).map(path_and_query);
        }
    }
    s
}

fn parse_profiles(r: &Node) -> Vec<Profile> {
    let mut out = Vec::new();
    for p in r.children_named("Profiles") {
        let Some(token) = p.attr("token") else { continue };
        let Some(v) = p.child("VideoEncoderConfiguration") else { continue };
        let codec = match v.text_at(&["Encoding"]).unwrap_or("").to_ascii_uppercase().as_str() {
            "H264" => VideoCodec::H264,
            "H265" | "HEVC" => VideoCodec::H265,
            "JPEG" | "MJPEG" => VideoCodec::Mjpeg,
            _ => VideoCodec::Unknown,
        };
        let num = |path: &[&str]| v.text_at(path).and_then(|t| t.parse::<u32>().ok()).filter(|n| *n > 0);
        let audio = p.child("AudioEncoderConfiguration").and_then(|a| a.text_at(&["Encoding"])).map(|e| match e.to_ascii_uppercase().as_str() {
            "G711" | "PCMU" => "pcmu".to_string(),
            "PCMA" => "pcma".to_string(),
            "AAC" | "MP4A-LATM" | "MPEG4-GENERIC" => "aac".to_string(),
            other => other.to_ascii_lowercase(),
        });
        out.push(Profile {
            token: token.to_string(),
            codec,
            width: num(&["Resolution", "Width"]),
            height: num(&["Resolution", "Height"]),
            fps: num(&["RateControl", "FrameRateLimit"]).map(|f| f as f32),
            bitrate: num(&["RateControl", "BitrateLimit"]).map(|k| k.saturating_mul(1000)),
            audio,
        });
    }
    out
}

/// Main = the largest recordable (H.264/H.265) profile, else the largest; sub = the largest of
/// the smaller ones, recordable preferred.
fn pick_streams(profiles: &[Profile]) -> (Option<&Profile>, Option<&Profile>) {
    fn largest<'p>(it: impl Iterator<Item = &'p Profile>) -> Option<&'p Profile> {
        let mut pick: Option<&Profile> = None;
        for p in it {
            if pick.is_none_or(|q| p.area() > q.area()) {
                pick = Some(p);
            }
        }
        pick
    }
    let Some(m) = largest(profiles.iter().filter(|p| p.recordable())).or_else(|| largest(profiles.iter())) else { return (None, None) };
    let smaller = |p: &&Profile| p.token != m.token && p.area() < m.area();
    let sub = largest(profiles.iter().filter(smaller).filter(|p| p.recordable())).or_else(|| largest(profiles.iter().filter(smaller)));
    (Some(m), sub)
}

fn clock_finding(offset_ms: i64) -> Option<SetupFinding> {
    (offset_ms.abs() >= CLOCK_WARN_MS).then_some(SetupFinding {
        kind: FindingKind::ClockOffset,
        level: FindingLevel::Warning,
        stream: None,
        value_ms: Some(offset_ms),
        limit_ms: Some(CLOCK_WARN_MS),
        fixable: false,
    })
}

fn no_sub_finding() -> SetupFinding {
    SetupFinding { kind: FindingKind::NoSubStream, level: FindingLevel::Info, stream: None, value_ms: None, limit_ms: None, fixable: false }
}

async fn probe(http: &HttpClient, target: &CameraTarget) -> Result<Capabilities, OnvifError> {
    let mut s = Session::new(http, target);
    s.measure_clock().await?;
    let mut caps = Capabilities { clock_offset_ms: Some(s.offset_ms), ..Default::default() };
    // without credentials: what the camera tells anyone, nothing else
    let anonymous = |e: OnvifError, caps: Capabilities| if e.refused() && target.credentials.is_none() { Ok(caps) } else { Err(e) };
    match s.identity().await {
        Ok(id) => caps.identity = id,
        Err(e) => return anonymous(e, caps),
    }
    let svc = match s.services().await {
        Ok(svc) => svc,
        Err(e) => return anonymous(e, caps),
    };
    let profiles = match s.streams(&svc).await {
        Ok((streams, profiles, port)) => {
            caps.streams = streams;
            caps.rtsp_port = port;
            profiles
        }
        Err(e) => return anonymous(e, caps),
    };
    caps.clock_offset_ms = Some(s.offset_ms);
    if let Ok(Some((_, path))) = s.snapshot_url(&svc, &profiles).await {
        caps.snapshot_path = Some(path);
    }
    if let Some(ev) = svc.events.clone() {
        let kinds = match s.event_kinds(&ev).await {
            Ok(k) => k,
            Err(e) if e.refused() => return Err(e),
            Err(_) => Vec::new(),
        };
        caps.event_sources.push(EventSourceOffer { driver: EventDriver::OnvifPull, kinds });
    }
    caps.findings.extend(clock_finding(s.offset_ms));
    if !caps.streams.is_empty() && !caps.streams.iter().any(|st| st.role == StreamRole::Sub) {
        caps.findings.push(no_sub_finding());
    }
    Ok(caps)
}

async fn snapshot(http: &HttpClient, target: &CameraTarget) -> Result<Vec<u8>, OnvifError> {
    let mut s = Session::new(http, target);
    let _ = s.measure_clock().await;
    let svc = s.services().await?;
    let profiles = s.profiles(&svc).await?;
    let Some((url, _)) = s.snapshot_url(&svc, &profiles).await? else { return Err(DriverError::Unsupported("ONVIF snapshot URI".into()).into()) };
    let a = http.send(target, HttpRequest::get(url, AuthMode::Challenge)).await?;
    match a.status {
        200 if a.body.starts_with(&[0xff, 0xd8]) => Ok(a.body),
        200 => Err(DriverError::Protocol("the snapshot is not a JPEG".into()).into()),
        401 | 403 => Err(DriverError::BadCredentials.into()),
        st => Err(DriverError::Protocol(format!("HTTP {st} from the snapshot URI")).into()),
    }
}

/// The port of the camera's `GetStreamUri` (only the port: the host stays the typed one).
pub async fn rtsp_port(http: &HttpClient, target: &CameraTarget) -> Result<Option<u16>, DriverError> {
    let creds = target.credentials.as_ref();
    let run = async {
        let mut s = Session::new(http, target);
        let _ = s.measure_clock().await;
        let svc = s.services().await?;
        Ok::<_, OnvifError>(s.streams(&svc).await?.2)
    };
    run.await.map_err(|e| e.into_driver(creds))
}

/// Restarts the camera: the device service's `SystemReboot` (ONVIF Core, "System", every
/// profile; onvif-zeep-async exposes it as `devicemgmt.SystemReboot`). The camera answers a
/// message ("Rebooting in 30 seconds") and leaves the network for a minute or two.
pub async fn reboot(http: &HttpClient, target: &CameraTarget) -> Result<(), DriverError> {
    let creds = target.credentials.as_ref();
    if creds.is_none() {
        return Err(DriverError::NoCredentials);
    }
    let run = async {
        let mut s = Session::new(http, target);
        let _ = s.measure_clock().await;
        let dev = s.device_url();
        s.call(&dev, "", "<tds:SystemReboot/>", true, None).await.map(|_| ())
    };
    run.await.map_err(|e| e.into_driver(creds))
}

async fn checks(http: &HttpClient, target: &CameraTarget) -> Result<Vec<SetupFinding>, OnvifError> {
    let mut s = Session::new(http, target);
    let offset = s.measure_clock().await?;
    let mut out: Vec<SetupFinding> = clock_finding(offset).into_iter().collect();
    let svc = s.services().await?;
    let profiles = s.profiles(&svc).await?;
    if pick_streams(&profiles).1.is_none() {
        out.push(no_sub_finding());
    }
    Ok(out)
}

/// The ONVIF probe.
pub struct OnvifProbe;

impl CameraProbe for OnvifProbe {
    fn driver(&self) -> CameraDriver {
        CameraDriver::Onvif
    }

    fn probe<'a>(&'a self, http: &'a HttpClient, target: &'a CameraTarget) -> BoxFut<'a, Result<Capabilities, DriverError>> {
        Box::pin(async move { probe(http, target).await.map_err(|e| e.into_driver(target.credentials.as_ref())) })
    }

    fn snapshot<'a>(&'a self, http: &'a HttpClient, target: &'a CameraTarget) -> BoxFut<'a, Result<Vec<u8>, DriverError>> {
        Box::pin(async move { snapshot(http, target).await.map_err(|e| e.into_driver(target.credentials.as_ref())) })
    }

    fn checks<'a>(&'a self, http: &'a HttpClient, target: &'a CameraTarget, settings: &'a Settings) -> BoxFut<'a, Result<Vec<SetupFinding>, DriverError>> {
        // the GOP check needs a measured stream (V2); ONVIF has no standard motion-off reading
        let _ = settings;
        Box::pin(async move { checks(http, target).await.map_err(|e| e.into_driver(target.credentials.as_ref())) })
    }
}

/// Events through a PullPoint subscription.
pub struct PullPoint;

impl EventSource for PullPoint {
    fn driver(&self) -> EventDriver {
        EventDriver::OnvifPull
    }

    fn run<'a>(&'a self, target: &'a CameraTarget, sink: &'a EventSink, stop: watch::Receiver<bool>) -> BoxFut<'a, Result<(), DriverError>> {
        Box::pin(events::run(target, sink, stop, events::Tuning::default()))
    }
}

#[cfg(test)]
mod tests;
