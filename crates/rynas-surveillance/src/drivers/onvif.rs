//! ONVIF: device service (`GetSystemDateAndTime` pre-auth for the clock offset,
//! `GetDeviceInformation`, `GetServices`/`GetCapabilities`), media (`GetProfiles`,
//! `GetStreamUri`, `GetSnapshotUri`), snapshot, and events through a PullPoint subscription
//! (`CreatePullPointSubscription`, long-poll `PullMessages` PT60S, `Renew` at half the
//! termination, `Unsubscribe` on stop). Own SOAP over quick-xml (D-SV-ONVIF: `oxvif` may come
//! behind the same types later); elements matched by local name, whatever the prefix.
//!
//! **Owner: work package B.** Uses [`super::http`] (owner C) for transport; WS-Security lives
//! here ([`username_token`]).
//!
//! Todo (B):
//! - [`username_token`]: `PasswordDigest = Base64(SHA-1(nonce + created + password))`, `Created`
//!   = NAS now + the camera's clock offset (D-SV-CLOCK), 16-byte nonce from `getrandom`.
//! - [`OnvifProbe`]: identity, profiles → main/sub [`StreamInfo`] (path and query only from
//!   `GetStreamUri`, [`super::path_and_query`]), snapshot URI, event offer with the topics it
//!   lists (`GetEventProperties`) mapped to [`EventKind`]s.
//! - [`PullPoint`]: the topic table of `docs/surveillance/research/cameras-and-events.md` §4.2
//!   (`RuleEngine/CellMotionDetector/Motion` IsMotion, `VideoSource/MotionAlarm` State, line,
//!   field, tamper, digital input; unknown topics → [`EventKind::Other`] with the topic kept),
//!   watchdog on missing `PullMessages` answers, re-subscribe with back-off, no leaked pull
//!   points (the bench allows 10).
//! - Tests against `tools/ui-audit/fakecam.py` captures in `tests/fixtures/onvif/`.
//!
//! [`StreamInfo`]: rynas_api_types::surveillance::StreamInfo
//! [`EventKind`]: rynas_api_types::surveillance::EventKind
//! [`EventKind::Other`]: rynas_api_types::surveillance::EventKind::Other

use rynas_api_types::surveillance::{CameraDriver, EventDriver, SetupFinding, Settings};
use tokio::sync::watch;

use super::http::HttpClient;
use super::{BoxFut, CameraProbe, CameraTarget, Capabilities, Credentials, DriverError, EventSink, EventSource};

/// The `<wsse:Security>` header for one request: `now_ms` is the NAS clock, `clock_offset_ms`
/// the camera's offset. Todo (B).
pub fn username_token(creds: &Credentials, now_ms: u64, clock_offset_ms: i64) -> Result<String, DriverError> {
    let _ = (creds, now_ms, clock_offset_ms);
    Err(DriverError::NotImplemented("ONVIF WS-UsernameToken"))
}

/// The ONVIF probe.
pub struct OnvifProbe;

impl CameraProbe for OnvifProbe {
    fn driver(&self) -> CameraDriver {
        CameraDriver::Onvif
    }

    fn probe<'a>(&'a self, http: &'a HttpClient, target: &'a CameraTarget) -> BoxFut<'a, Result<Capabilities, DriverError>> {
        let _ = (http, target);
        Box::pin(async { Err(DriverError::NotImplemented("ONVIF probe")) })
    }

    fn snapshot<'a>(&'a self, http: &'a HttpClient, target: &'a CameraTarget) -> BoxFut<'a, Result<Vec<u8>, DriverError>> {
        let _ = (http, target);
        Box::pin(async { Err(DriverError::NotImplemented("ONVIF snapshot")) })
    }

    fn checks<'a>(&'a self, http: &'a HttpClient, target: &'a CameraTarget, settings: &'a Settings) -> BoxFut<'a, Result<Vec<SetupFinding>, DriverError>> {
        let _ = (http, target, settings);
        Box::pin(async { Err(DriverError::NotImplemented("ONVIF setup checks")) })
    }
}

/// Events through a PullPoint subscription.
pub struct PullPoint;

impl EventSource for PullPoint {
    fn driver(&self) -> EventDriver {
        EventDriver::OnvifPull
    }

    fn run<'a>(&'a self, target: &'a CameraTarget, sink: &'a EventSink, stop: watch::Receiver<bool>) -> BoxFut<'a, Result<(), DriverError>> {
        let _ = (target, sink, stop);
        Box::pin(async { Err(DriverError::NotImplemented("ONVIF PullPoint")) })
    }
}
