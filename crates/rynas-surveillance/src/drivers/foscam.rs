//! The Foscam CGI (`/cgi-bin/CGIProxy.fcgi?cmd=…&usr=…&pwd=…`, XML `<CGI_Result>` with
//! `result` 0 ok, -2 bad user/password, -3 denied or unsupported): `getDevInfo` (identity),
//! `getMainVideoStreamType` / `getSubVideoStreamParam` (streams: RTSP `/videoMain`,
//! `/videoSub`), `snapPicture2` (snapshot), `getMotionDetectConfig` (setup checks: motion off,
//! empty schedule) and motion by polling `getDevState` every second (`motionDetectAlarm`
//! 0 disabled, 1 no alarm, 2 motion; `IOAlarm`, `soundAlarm` likewise) over one keep-alive
//! connection, visitor rights suffice.
//!
//! Credentials travel in the query string: every URL built here goes through
//! [`super::http::redact_url`] before any log or error (requests use
//! [`super::http::AuthMode::InQuery`]). HTTPS when the camera offers it (Foscam A: 443).
//!
//! **Owner: work package D.**
//!
//! Todo (D):
//! - [`FoscamProbe`]: identity, streams, snapshot, event offer (`FoscamPoll` with Motion, Io;
//!   sound as Other), checks; the reason Foscam A never recorded and Foscam B stopped on
//!   2026-12-05 (`docs/surveillance/research/cameras-and-events.md`, Appendix) shows up here as
//!   a finding if it is a camera setting.
//! - [`DevStatePoll`]: 1 s period, edges 1→2 (`active: true`) and 2→1 (`active: false`),
//!   `motionDetectAlarm == 0` → finding "motion off" through the status error, -2 → back-off
//!   (§4.1), no disk work, a missed answer only marks the source not alive.
//! - Tests on captured answers in `tests/fixtures/foscam/` and against fakecam.

use rynas_api_types::surveillance::{CameraDriver, EventDriver, SetupFinding, Settings};
use tokio::sync::watch;

use super::http::HttpClient;
use super::{BoxFut, CameraProbe, CameraTarget, Capabilities, DriverError, EventSink, EventSource};

/// Polling period of `getDevState`.
pub const POLL: std::time::Duration = std::time::Duration::from_secs(1);

/// The Foscam CGI probe.
pub struct FoscamProbe;

impl CameraProbe for FoscamProbe {
    fn driver(&self) -> CameraDriver {
        CameraDriver::Foscam
    }

    fn probe<'a>(&'a self, http: &'a HttpClient, target: &'a CameraTarget) -> BoxFut<'a, Result<Capabilities, DriverError>> {
        let _ = (http, target);
        Box::pin(async { Err(DriverError::NotImplemented("Foscam probe")) })
    }

    fn snapshot<'a>(&'a self, http: &'a HttpClient, target: &'a CameraTarget) -> BoxFut<'a, Result<Vec<u8>, DriverError>> {
        let _ = (http, target);
        Box::pin(async { Err(DriverError::NotImplemented("Foscam snapshot")) })
    }

    fn checks<'a>(&'a self, http: &'a HttpClient, target: &'a CameraTarget, settings: &'a Settings) -> BoxFut<'a, Result<Vec<SetupFinding>, DriverError>> {
        let _ = (http, target, settings);
        Box::pin(async { Err(DriverError::NotImplemented("Foscam setup checks")) })
    }
}

/// Motion by polling `getDevState`.
pub struct DevStatePoll;

impl EventSource for DevStatePoll {
    fn driver(&self) -> EventDriver {
        EventDriver::FoscamPoll
    }

    fn run<'a>(&'a self, target: &'a CameraTarget, sink: &'a EventSink, stop: watch::Receiver<bool>) -> BoxFut<'a, Result<(), DriverError>> {
        let _ = (target, sink, stop);
        Box::pin(async { Err(DriverError::NotImplemented("Foscam polling")) })
    }
}
