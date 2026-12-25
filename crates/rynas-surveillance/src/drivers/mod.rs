//! Camera drivers: the contracts every protocol implements (`docs/surveillance/01-architecture.md`
//! §4, D-SV-EVSRC, D-SV-CLOCK, D-SV-CAMHOST).
//!
//! **Owner: work package F** (registry and supervisor), **frozen for V1**: B (ONVIF), C (ISAPI,
//! HTTP auth) and D (Foscam) implement these traits in their own files and do not change them
//! without agreeing with F (`docs/surveillance/v1-work-packages.md`).
//!
//! - [`CameraProbe`]: reads identity, capabilities, streams, the snapshot and the setup checks
//!   of a camera. One per [`CameraDriver`]; [`probes`] lists them in trial order.
//! - [`EventSource`]: one subscription per camera (shared by every consumer), producing
//!   [`NormalizedEvent`]s with the **NAS receive time**. One per concrete [`EventDriver`];
//!   [`event_source`] builds it. The source reconnects by itself (exponential back-off,
//!   1 s → 60 s, login refusals stop after 5: §4.1) and reports through
//!   [`EventSink::status`]; it ends only when told to stop.
//! - [`http`] (owner C): the HTTP client every driver shares, Digest/Basic authentication,
//!   certificate pinning and URL redaction. The ONVIF WS-UsernameToken (with the measured
//!   clock offset) is [`onvif::username_token`] (owner B).
//!
//! Host and port always come from [`CameraTarget::address`] (as the user typed them); a URL a
//! camera returns contributes only its path and query ([`path_and_query`]).

use std::future::Future;
use std::pin::Pin;

use rynas_api_types::surveillance::{
    CameraAddress, CameraDriver, CameraError, CameraErrorCode, EventDriver, EventKind, EventSourceOffer, ProbedIdentity, RAW_MAX, RawEvent, SetupFinding,
    Settings, StreamInfo,
};
use tokio::sync::{mpsc, watch};
use zeroize::Zeroizing;

pub mod foscam;
pub mod http;
pub mod isapi;
pub mod onvif;

/// A boxed future, so the traits stay object safe (`Box<dyn EventSource>`).
pub type BoxFut<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Now, Unix ms on the NAS clock: the only time events and recordings carry (D-SV-CLOCK).
pub fn now_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
}

/// A camera's credentials, in RAM only (from [`crate::secrets`]); the password is wiped on drop
/// and never printed.
#[derive(Clone)]
pub struct Credentials {
    pub username: String,
    pub password: Zeroizing<String>,
}

impl std::fmt::Debug for Credentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Credentials").field("username", &self.username).field("password", &"***").finish()
    }
}

/// Everything a driver needs to talk to one camera.
#[derive(Debug, Clone, Default)]
pub struct CameraTarget {
    /// `None` while probing a camera not saved yet (rynasd's test before save).
    pub camera_id: Option<u64>,
    pub address: CameraAddress,
    pub credentials: Option<Credentials>,
    /// Camera clock minus NAS clock, ms (measured pre-auth; WS-UsernameToken `Created`).
    pub clock_offset_ms: i64,
    /// SHA-256 (hex) of the pinned HTTPS certificate.
    pub tls_pin: Option<String>,
}

impl CameraTarget {
    /// `http://host:port` or, when the camera offers HTTPS, `https://host:port`, from the typed
    /// address (IPv6 literals bracketed).
    pub fn http_base(&self) -> String {
        let a = &self.address;
        match a.https_port {
            Some(p) => format!("https://{}:{p}", host_part(&a.host)),
            None => format!("http://{}:{}", host_part(&a.host), a.http_port),
        }
    }

    /// The ONVIF device service URL from the typed host, the ONVIF port (else the HTTP port)
    /// and the path (`/onvif/device_service` by default).
    pub fn onvif_device_url(&self) -> String {
        let a = &self.address;
        let path = a.onvif_path.as_deref().unwrap_or("/onvif/device_service");
        let path = if path.starts_with('/') { path.to_string() } else { format!("/{path}") };
        format!("http://{}:{}{path}", host_part(&a.host), a.onvif_port.unwrap_or(a.http_port))
    }

    /// `rtsp://host:port<path>`, without credentials (the RTSP client authenticates itself).
    pub fn rtsp_url(&self, url_path: &str) -> String {
        let a = &self.address;
        format!("rtsp://{}:{}{url_path}", host_part(&a.host), a.rtsp_port.unwrap_or(554))
    }
}

fn host_part(host: &str) -> String {
    if host.contains(':') && !host.starts_with('[') { format!("[{host}]") } else { host.to_string() }
}

/// Path and query of a URL a camera returned (XAddrs, `GetStreamUri`, snapshot URI): its host
/// and port are dropped (D-SV-CAMHOST). A bare path is returned as is.
pub fn path_and_query(url: &str) -> String {
    let rest = match url.find("://") {
        Some(i) => &url[i + 3..],
        None => return if url.starts_with('/') { url.to_string() } else { format!("/{url}") },
    };
    match rest.find('/') {
        Some(i) => rest[i..].to_string(),
        None => "/".to_string(),
    }
}

/// Why a driver call failed. Messages are English and must never hold a password or a URL
/// with credentials ([`http::redact_url`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DriverError {
    Unreachable(String),
    Timeout,
    BadCredentials,
    LockedOut,
    /// The certificate is not the pinned one (`seen`: its SHA-256, hex).
    CertificateChanged { seen: String },
    NoCredentials,
    Unsupported(String),
    Protocol(String),
    /// A V1 stub not written yet (never reached once the packages are done).
    NotImplemented(&'static str),
}

impl DriverError {
    /// The API's error code.
    pub fn code(&self) -> CameraErrorCode {
        match self {
            DriverError::Unreachable(_) => CameraErrorCode::Unreachable,
            DriverError::Timeout => CameraErrorCode::Timeout,
            DriverError::BadCredentials => CameraErrorCode::BadCredentials,
            DriverError::LockedOut => CameraErrorCode::LockedOut,
            DriverError::CertificateChanged { .. } => CameraErrorCode::CertificateChanged,
            DriverError::NoCredentials => CameraErrorCode::NoCredentials,
            DriverError::Unsupported(_) | DriverError::NotImplemented(_) => CameraErrorCode::Unsupported,
            DriverError::Protocol(_) => CameraErrorCode::Protocol,
        }
    }

    /// As the API shows it, stamped now.
    pub fn to_api(&self) -> CameraError {
        CameraError { code: self.code(), message: self.to_string(), at_ms: now_ms() }
    }
}

impl std::fmt::Display for DriverError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DriverError::Unreachable(m) => write!(f, "camera not reachable: {m}"),
            DriverError::Timeout => f.write_str("the camera did not answer in time"),
            DriverError::BadCredentials => f.write_str("the camera refused the user name or password"),
            DriverError::LockedOut => f.write_str("login attempts stopped after repeated refusals: check the password"),
            DriverError::CertificateChanged { .. } => f.write_str("the camera's HTTPS certificate is not the pinned one"),
            DriverError::NoCredentials => f.write_str("no credentials stored for this camera"),
            DriverError::Unsupported(m) => write!(f, "not offered by the camera: {m}"),
            DriverError::Protocol(m) => write!(f, "unexpected answer from the camera: {m}"),
            DriverError::NotImplemented(m) => write!(f, "not available yet: {m}"),
        }
    }
}

impl std::error::Error for DriverError {}

/// One normalized event (§4.2). `received_at_ms` is the NAS receive time; the camera's own time
/// stamp is kept for the debug view only.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NormalizedEvent {
    pub camera: u64,
    pub kind: EventKind,
    /// Start or still active (`true`, also a pulse without end) / end (`false`).
    pub active: bool,
    /// Vendor event type or ONVIF topic.
    pub topic: String,
    /// The payload as received, credentials removed (cut to [`RAW_MAX`] when shown).
    pub raw: String,
    pub received_at_ms: u64,
    pub camera_time: Option<String>,
    /// From a source that reports ends, an event that has none (an ONVIF line crossing carries
    /// no state): it must not be waited for.
    pub pulse: bool,
}

impl NormalizedEvent {
    /// As the walk test shows it.
    pub fn to_raw(&self, source: EventDriver) -> RawEvent {
        let mut raw = self.raw.clone();
        if raw.len() > RAW_MAX {
            let mut cut = RAW_MAX;
            while !raw.is_char_boundary(cut) {
                cut -= 1;
            }
            raw.truncate(cut);
        }
        RawEvent { kind: self.kind, active: self.active, received_ms: self.received_at_ms, camera_time: self.camera_time.clone(), source, topic: self.topic.clone(), raw }
    }
}

/// The state of an event source, for the health indicator.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SourceStatus {
    /// Subscribed / polling successfully.
    pub subscribed: bool,
    /// Last sign of life: an event, a heartbeat, a poll answer, a renew (NAS ms).
    pub last_alive_ms: Option<u64>,
    /// Down since (events may be lost from then on).
    pub down_since_ms: Option<u64>,
    pub error: Option<CameraError>,
}

/// Where a source delivers. Events go on a bounded channel (the state machine, the walk test
/// and the health tracker read it through the supervisor); a full channel drops the oldest
/// pulses, never blocks the camera connection.
pub struct EventSink {
    pub events: mpsc::Sender<NormalizedEvent>,
    pub status: watch::Sender<SourceStatus>,
}

/// One camera's event subscription.
pub trait EventSource: Send + Sync {
    /// The concrete driver.
    fn driver(&self) -> EventDriver;

    /// Runs until `stop` becomes `true`: subscribes, delivers events, renews, reconnects with
    /// back-off and reports its state on `sink.status`. Returns `Err` only for what retrying
    /// cannot fix (unsupported, locked out); unsubscribes on the way out (no pull-point leaks).
    fn run<'a>(&'a self, target: &'a CameraTarget, sink: &'a EventSink, stop: watch::Receiver<bool>) -> BoxFut<'a, Result<(), DriverError>>;
}

/// What a probe read from one camera with one driver.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Capabilities {
    pub identity: ProbedIdentity,
    /// Event sources this driver found, best first.
    pub event_sources: Vec<EventSourceOffer>,
    pub streams: Vec<StreamInfo>,
    /// Path and query of the snapshot URI.
    pub snapshot_path: Option<String>,
    pub clock_offset_ms: Option<i64>,
    pub tls_pin: Option<String>,
    pub findings: Vec<SetupFinding>,
    /// The RTSP port the camera says it streams on (only the port: the host stays the typed
    /// one, D-SV-CAMHOST).
    pub rtsp_port: Option<u16>,
}

/// The RTSP port camera `target` says it streams on, read with its control protocol's own API
/// (the same host and stored credentials): ISAPI `GET /ISAPI/Security/adminAccesses` (the
/// `RTSP` protocol's `portNo`, else the channels' `Transport/rtspPortNo`), the Foscam CGI
/// `getPortInfo` (else the web port, where those firmwares serve RTSP), ONVIF `GetStreamUri`.
/// `Ok(None)` when the camera does not say; never anything for a camera without a known
/// control protocol (no vendor API is tried blind: the Foscam CGI carries the password in the
/// query string).
pub async fn discover_rtsp_port(http: &http::HttpClient, target: &CameraTarget, control: CameraDriver) -> Result<Option<u16>, DriverError> {
    match control {
        CameraDriver::Isapi => isapi::rtsp_port(http, target).await,
        CameraDriver::Foscam => match foscam::port_info(http, target).await {
            Ok(p) => Ok(p.rtsp_port()),
            // a user that may not read the ports: these firmwares stream on the web port
            Err(DriverError::Unsupported(_) | DriverError::Protocol(_)) => Ok(Some(target.address.http_port)),
            Err(e) => Err(e),
        },
        CameraDriver::Onvif => onvif::rtsp_port(http, target).await,
        CameraDriver::None => Ok(None),
    }
}

/// Restarts the camera with its control protocol (`crate::restart`): ONVIF `SystemReboot`,
/// ISAPI `PUT /ISAPI/System/reboot`, Foscam CGI `rebootSystem`. `Unsupported` for a camera
/// without one ([`CameraDriver::can_restart`]).
pub async fn reboot(http: &http::HttpClient, target: &CameraTarget, control: CameraDriver) -> Result<(), DriverError> {
    match control {
        CameraDriver::Onvif => onvif::reboot(http, target).await,
        CameraDriver::Isapi => isapi::reboot(http, target).await,
        CameraDriver::Foscam => foscam::reboot(http, target).await.map_err(|e| foscam::scrub_error(e, target.credentials.as_ref())),
        CameraDriver::None => Err(DriverError::Unsupported("a restart: the camera has no control protocol".into())),
    }
}

/// Reads a camera with one protocol.
pub trait CameraProbe: Send + Sync {
    fn driver(&self) -> CameraDriver;

    /// Identity, event sources, streams, snapshot URI, clock offset (read-only).
    fn probe<'a>(&'a self, http: &'a http::HttpClient, target: &'a CameraTarget) -> BoxFut<'a, Result<Capabilities, DriverError>>;

    /// One JPEG from the camera's snapshot URI.
    fn snapshot<'a>(&'a self, http: &'a http::HttpClient, target: &'a CameraTarget) -> BoxFut<'a, Result<Vec<u8>, DriverError>>;

    /// The read-only setup checks (motion off, empty schedule, "notify center" unticked, clock
    /// offset); `settings` are the camera's effective ones (the pre-roll for the GOP check).
    fn checks<'a>(&'a self, http: &'a http::HttpClient, target: &'a CameraTarget, settings: &'a Settings) -> BoxFut<'a, Result<Vec<SetupFinding>, DriverError>>;
}

/// The probes in trial order: ONVIF (generic), then the vendor APIs.
pub fn probes() -> Vec<Box<dyn CameraProbe>> {
    vec![Box::new(onvif::OnvifProbe), Box::new(isapi::IsapiProbe), Box::new(foscam::FoscamProbe)]
}

/// The probe of one driver.
pub fn probe_for(driver: CameraDriver) -> Option<Box<dyn CameraProbe>> {
    probes().into_iter().find(|p| p.driver() == driver)
}

/// The event source of a concrete driver; `None` for `Auto`, `None`, push and NAS motion
/// (push is V5, NAS motion V8).
pub fn event_source(driver: EventDriver) -> Option<Box<dyn EventSource>> {
    match driver {
        EventDriver::Isapi => Some(Box::new(isapi::AlertStream)),
        EventDriver::OnvifPull => Some(Box::new(onvif::PullPoint)),
        EventDriver::FoscamPoll => Some(Box::new(foscam::DevStatePoll)),
        EventDriver::Auto | EventDriver::OnvifPush | EventDriver::HttpPush | EventDriver::NasMotion | EventDriver::None => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target(host: &str) -> CameraTarget {
        CameraTarget { address: CameraAddress { host: host.into(), http_port: 8890, ..Default::default() }, ..Default::default() }
    }

    #[test]
    fn urls_keep_the_typed_host_and_port() {
        let mut t = target("192.0.2.10");
        assert_eq!(t.http_base(), "http://192.0.2.10:8890");
        assert_eq!(t.onvif_device_url(), "http://192.0.2.10:8890/onvif/device_service");
        t.address.onvif_port = Some(888);
        t.address.onvif_path = Some("onvif/device_service".into());
        assert_eq!(t.onvif_device_url(), "http://192.0.2.10:888/onvif/device_service");
        t.address.https_port = Some(443);
        assert_eq!(t.http_base(), "https://192.0.2.10:443");
        assert_eq!(target("fe80::1").rtsp_url("/videoMain"), "rtsp://[fe80::1]:554/videoMain");
    }

    #[test]
    fn camera_urls_give_only_path_and_query() {
        assert_eq!(path_and_query("http://10.0.0.5:80/onvif/device_service"), "/onvif/device_service");
        assert_eq!(path_and_query("rtsp://cam/Streaming/Channels/101?transportmode=unicast"), "/Streaming/Channels/101?transportmode=unicast");
        assert_eq!(path_and_query("http://cam:8080"), "/");
        assert_eq!(path_and_query("videoSub"), "/videoSub");
    }

    #[test]
    fn credentials_and_errors_never_print_the_password() {
        let c = Credentials { username: "admin".into(), password: Zeroizing::new("hunter22".into()) };
        assert!(!format!("{c:?}").contains("hunter22"));
        assert_eq!(DriverError::BadCredentials.code(), CameraErrorCode::BadCredentials);
        assert_eq!(DriverError::NotImplemented("x").to_api().code, CameraErrorCode::Unsupported);
    }

    #[test]
    fn every_driver_has_a_probe_and_the_pollable_ones_a_source() {
        let ds: Vec<_> = probes().iter().map(|p| p.driver()).collect();
        assert_eq!(ds, [CameraDriver::Onvif, CameraDriver::Isapi, CameraDriver::Foscam]);
        for d in [EventDriver::Isapi, EventDriver::OnvifPull, EventDriver::FoscamPoll] {
            assert_eq!(event_source(d).map(|s| s.driver()), Some(d));
        }
        assert!(event_source(EventDriver::Auto).is_none());
    }

    #[test]
    fn raw_payloads_are_cut_on_a_char_boundary() {
        let e = NormalizedEvent { camera: 1, kind: EventKind::Pir, active: true, topic: "PIR".into(), raw: "é".repeat(RAW_MAX), received_at_ms: 5, camera_time: None, pulse: false };
        let r = e.to_raw(EventDriver::Isapi);
        assert!(r.raw.len() <= RAW_MAX && r.raw.len() >= RAW_MAX - 1);
        assert_eq!((r.kind, r.received_ms, r.source), (EventKind::Pir, 5, EventDriver::Isapi));
    }
}
