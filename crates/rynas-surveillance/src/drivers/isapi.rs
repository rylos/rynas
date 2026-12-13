//! The ISAPI family (Hikvision and OEMs such as the home ABUS): `GET /ISAPI/System/deviceInfo`
//! (identity), `/ISAPI/Streaming/channels` (streams), `/ISAPI/Streaming/channels/101/picture`
//! (snapshot), `/ISAPI/Event/triggers` and `/ISAPI/System/Video/inputs/channels/1/motionDetection`
//! (setup checks: motion off, empty schedule, "notify surveillance center" unticked), and the
//! event stream `GET /ISAPI/Event/notification/alertStream` (Digest, multipart; parts parsed
//! by local name: `eventType` VMD/PIR/linedetection/fielddetection/tamperdetection/IO/
//! videoloss, `eventState` active/inactive).
//!
//! **Owner: work package C** (also owns [`super::http`]).
//!
//! Todo (C):
//! - [`IsapiProbe`]: identity, streams (`/Streaming/Channels/101` main, `102` sub as RTSP paths),
//!   snapshot, event offer (VMD, PIR when the triggers list it), setup checks.
//! - [`AlertStream`]: multipart reader tolerant of other boundaries, content types and
//!   namespaces (fakecam quirks); many firmwares never send `inactive` → `active: true` pulses
//!   (the state machine's quiet timeout ends them); `videoloss inactive` heartbeats only feed
//!   [`super::SourceStatus::last_alive_ms`] (watchdog: no byte for 30 s → reconnect).
//! - Tests on captured parts in `tests/fixtures/isapi/` and against fakecam.

use rynas_api_types::surveillance::{CameraDriver, EventDriver, SetupFinding, Settings};
use tokio::sync::watch;

use super::http::HttpClient;
use super::{BoxFut, CameraProbe, CameraTarget, Capabilities, DriverError, EventSink, EventSource};

/// The ISAPI probe.
pub struct IsapiProbe;

impl CameraProbe for IsapiProbe {
    fn driver(&self) -> CameraDriver {
        CameraDriver::Isapi
    }

    fn probe<'a>(&'a self, http: &'a HttpClient, target: &'a CameraTarget) -> BoxFut<'a, Result<Capabilities, DriverError>> {
        let _ = (http, target);
        Box::pin(async { Err(DriverError::NotImplemented("ISAPI probe")) })
    }

    fn snapshot<'a>(&'a self, http: &'a HttpClient, target: &'a CameraTarget) -> BoxFut<'a, Result<Vec<u8>, DriverError>> {
        let _ = (http, target);
        Box::pin(async { Err(DriverError::NotImplemented("ISAPI snapshot")) })
    }

    fn checks<'a>(&'a self, http: &'a HttpClient, target: &'a CameraTarget, settings: &'a Settings) -> BoxFut<'a, Result<Vec<SetupFinding>, DriverError>> {
        let _ = (http, target, settings);
        Box::pin(async { Err(DriverError::NotImplemented("ISAPI setup checks")) })
    }
}

/// Events from `alertStream`.
pub struct AlertStream;

impl EventSource for AlertStream {
    fn driver(&self) -> EventDriver {
        EventDriver::Isapi
    }

    fn run<'a>(&'a self, target: &'a CameraTarget, sink: &'a EventSink, stop: watch::Receiver<bool>) -> BoxFut<'a, Result<(), DriverError>> {
        let _ = (target, sink, stop);
        Box::pin(async { Err(DriverError::NotImplemented("ISAPI alertStream")) })
    }
}
