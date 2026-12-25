//! The RTSP port of a camera, read from the camera itself.
//!
//! A camera saved without an RTSP port was streamed from 554, which many cameras do not serve
//! (an ISAPI camera set to another port; the Foscam-type firmwares that serve RTSP on their web
//! port). The probe fills a missing port (`camera::store::set_probed`); for cameras saved
//! before that, and for a camera whose stream connection is refused on its port, the
//! [`crate::pipeline::Pipeline`] asks the camera's control protocol for its port
//! ([`crate::drivers::discover_rtsp_port`]: same host, the stored credentials) when the
//! stream starts without a port ([`Why::Start`], after [`START_DELAY`]) and when its
//! connection fails ([`Why::Refused`]).
//!
//! A port the camera names is kept only when it accepts a TCP connection on the typed host
//! (a port behind a NAT may differ), and only when it differs from the stored one: nothing is
//! written when nothing changes. It is stored marked as read from the camera
//! (`Camera::rtsp_port_detected`), **not** as a user's address change: the credentials stay
//! (the rule of `api::cameras::credentials_move` is for users' edits, which may send the
//! password to another host; this is the same host the credentials were given for).
//!
//! Rate: one look-up at a time per camera; after one, the next waits [`RETRY_MIN`], doubling
//! up to [`RETRY_MAX`] while nothing changes. A change of the camera's host, ports or control
//! protocol starts over. Nothing runs for a camera without credentials or without a known
//! control protocol, or while it is disabled.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;

use rynas_api_types::surveillance::{Camera, CameraDriver};

use crate::camera::supervisor::target_of;
use crate::drivers::http::HttpClient;
use crate::drivers::{Credentials, discover_rtsp_port};

/// A stream that starts without a port waits this long first (the add wizard's probe, or the
/// supervisor's first one, usually fills it meanwhile: the camera is not asked twice at once).
pub const START_DELAY: Duration = Duration::from_secs(10);
/// The wait after a look-up before the next one.
pub const RETRY_MIN: Duration = Duration::from_secs(60);
/// The longest wait between look-ups.
pub const RETRY_MAX: Duration = Duration::from_secs(3600);
/// How long the check that a named port answers may take.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);

/// Why a look-up is asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Why {
    /// The stream starts and the camera has no RTSP port.
    Start,
    /// The stream's connection was refused (or could not be made) on its port.
    Refused,
}

/// What a look-up found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Found {
    /// The camera names the port it already has.
    Same,
    /// A new port that answers.
    Port(u16),
    /// The camera names a port that does not answer on the typed host.
    Silent(u16),
    /// The camera does not say (or has no known control protocol).
    Nothing,
    /// The camera could not be asked (its error, without credentials).
    Failed(String),
}

/// Asks `camera` for its RTSP port with its control protocol and checks that a new one
/// answers on the typed host.
pub async fn look_up(http: &HttpClient, camera: &Camera, creds: Credentials) -> Found {
    if camera.control == CameraDriver::None {
        return Found::Nothing;
    }
    let target = target_of(camera, Some(creds));
    let port = match discover_rtsp_port(http, &target, camera.control).await {
        Ok(Some(p)) => p,
        Ok(None) => return Found::Nothing,
        Err(e) => return Found::Failed(e.to_string()),
    };
    if camera.address.rtsp_port == Some(port) {
        return Found::Same;
    }
    if answers(&camera.address.host, port).await { Found::Port(port) } else { Found::Silent(port) }
}

/// Whether `host:port` accepts a TCP connection within [`CONNECT_TIMEOUT`].
pub async fn answers(host: &str, port: u16) -> bool {
    let host = host.trim().trim_start_matches('[').trim_end_matches(']');
    matches!(tokio::time::timeout(CONNECT_TIMEOUT, tokio::net::TcpStream::connect((host, port))).await, Ok(Ok(_)))
}

/// Whether a stream session's error says the connection itself failed (refused, no route,
/// timed out), not the camera's answer.
pub fn is_connect_failure(message: &str) -> bool {
    let m = message.to_ascii_lowercase();
    m.contains("unable to connect") || m.contains("connection refused")
}

/// What decides whether earlier look-ups still count: host, ports but RTSP, control protocol.
fn key_of(c: &Camera) -> String {
    let a = &c.address;
    format!("{}|{}|{:?}|{:?}|{:?}", a.host.trim().to_ascii_lowercase(), a.http_port, a.https_port, a.onvif_port, c.control)
}

#[derive(Debug, Default)]
struct State {
    key: String,
    busy: bool,
    /// No look-up before this (Unix ms).
    next_ms: u64,
    retry: Duration,
}

/// The look-ups' rate per camera.
#[derive(Debug, Default)]
pub struct PortFinder {
    state: Mutex<HashMap<u64, State>>,
}

impl PortFinder {
    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<u64, State>> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Whether a look-up for `camera` may start at `now_ms`; when it may, it is marked running
    /// until [`PortFinder::end`].
    pub fn begin(&self, camera: &Camera, now_ms: u64) -> bool {
        let key = key_of(camera);
        let mut m = self.lock();
        let s = m.entry(camera.id).or_default();
        if s.key != key {
            *s = State { key, ..Default::default() };
        }
        // a longer wait than the longest one: the wall clock went back meanwhile
        let waits = now_ms < s.next_ms && s.next_ms - now_ms <= RETRY_MAX.as_millis() as u64;
        if s.busy || waits {
            return false;
        }
        s.busy = true;
        true
    }

    /// A look-up ended; `asked`: the camera was asked (else nothing was tried: no credentials,
    /// disabled, the port filled meanwhile) and the next one waits.
    pub fn end(&self, id: u64, asked: bool, changed: bool, now_ms: u64) {
        let mut m = self.lock();
        let Some(s) = m.get_mut(&id) else { return };
        s.busy = false;
        if !asked {
            return;
        }
        s.retry = if changed { RETRY_MIN } else { (s.retry * 2).clamp(RETRY_MIN, RETRY_MAX) };
        s.next_ms = now_ms + s.retry.as_millis() as u64;
    }

    /// Camera `id` was deleted.
    pub fn forget(&self, id: u64) {
        self.lock().remove(&id);
    }
}

#[cfg(test)]
mod tests {
    use rynas_api_types::surveillance::CameraAddress;
    use zeroize::Zeroizing;

    use super::*;
    use crate::drivers::http::testbench::{FakeCam, PASSWORD, USER};

    fn camera(port: u16, control: CameraDriver, rtsp: Option<u16>) -> Camera {
        Camera { id: 7, control, address: CameraAddress { host: "127.0.0.1".into(), http_port: port, rtsp_port: rtsp, ..Default::default() }, ..Default::default() }
    }

    fn creds() -> Credentials {
        Credentials { username: USER.into(), password: Zeroizing::new(PASSWORD.into()) }
    }

    #[test]
    fn look_ups_are_spaced_and_start_over_on_a_new_address() {
        let f = PortFinder::default();
        let c = camera(80, CameraDriver::Isapi, None);
        assert!(f.begin(&c, 0));
        assert!(!f.begin(&c, 0), "one at a time");
        f.end(7, true, false, 0);
        assert!(!f.begin(&c, 59_999));
        assert!(f.begin(&c, 60_000));
        f.end(7, true, false, 60_000);
        assert!(!f.begin(&c, 60_000 + 119_999), "the wait doubles");
        assert!(f.begin(&c, 180_000));
        f.end(7, false, false, 180_000);
        assert!(f.begin(&c, 180_000), "nothing asked: no wait");
        f.end(7, true, false, 180_000);
        // another host: earlier look-ups no longer count
        assert!(f.begin(&camera(81, CameraDriver::Isapi, None), 180_001));
        f.end(7, true, false, 10 * 365 * 86_400_000);
        assert!(f.begin(&camera(81, CameraDriver::Isapi, None), 180_002), "the clock was put back");
        assert!(is_connect_failure("video stream: Unable to connect to RTSP server: Connection refused (os error 111)"));
        assert!(!is_connect_failure("the camera answered 404 to the video stream request"));
    }

    #[tokio::test]
    async fn an_isapi_camera_names_its_rtsp_port() {
        // a listener standing in for the camera's RTSP server on a port that is not 554
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let rtsp = l.local_addr().unwrap().port();
        let Some(cam) = FakeCam::start("abus", &["--rtsp-port", &rtsp.to_string()]) else { return };
        let http = HttpClient::new().unwrap();
        assert_eq!(look_up(&http, &camera(cam.port, CameraDriver::Isapi, None), creds()).await, Found::Port(rtsp));
        assert_eq!(look_up(&http, &camera(cam.port, CameraDriver::Isapi, Some(rtsp)), creds()).await, Found::Same);
        assert_eq!(look_up(&http, &camera(cam.port, CameraDriver::None, None), creds()).await, Found::Nothing);
        drop(l);
        assert_eq!(look_up(&http, &camera(cam.port, CameraDriver::Isapi, Some(554)), creds()).await, Found::Silent(rtsp));
    }

    #[tokio::test]
    async fn a_foscam_camera_streams_on_its_web_port() {
        let Some(cam) = FakeCam::start("foscam", &["--quirk", "foscam=rtsphttp"]) else { return };
        let http = HttpClient::new().unwrap();
        assert_eq!(look_up(&http, &camera(cam.port, CameraDriver::Foscam, None), creds()).await, Found::Port(cam.port));
    }
}
