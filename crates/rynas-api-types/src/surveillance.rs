//! The Surveillance plugin's API (`rynas-surveillanced`, reached at
//! `/api/v1/plugins/surveillance/…`; `docs/surveillance/01-architecture.md`). V0: the daemon's
//! status and the camera summary the later milestones fill.

use serde::{Deserialize, Serialize};

/// The plugin id ([`crate::plugins::valid_id`]).
pub const PLUGIN_ID: &str = "surveillance";
/// The plugin's system user (and group), `packaging/surveillance/rynas-surveillance.sysusers`.
pub const PLUGIN_USER: &str = "rynas-surveillance";
/// Route of the WebSocket echo below the plugin's prefix: what it receives it sends back, to
/// test the WebSocket pass-through of rynas-web's plugin proxy.
pub const WS_ECHO: &str = "ws/echo";

/// `GET status`: what the daemon is and holds.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct SurveillanceStatus {
    /// Version of the plugin package.
    pub version: String,
    /// Version of the index schema (its migrations).
    pub schema: u32,
    /// Cameras configured.
    pub cameras: u32,
    /// Cameras enabled: while there is one the daemon stays resident, else it leaves when idle.
    #[serde(default)]
    pub enabled: u32,
}

/// Connection state of a camera (§4.1 `state`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum CameraState {
    /// Not enabled: nothing talks to it.
    #[default]
    Disabled,
    /// Enabled, being reached.
    Connecting,
    /// Streams and events arrive.
    Online,
    /// Enabled but not reachable or refusing (see the camera's last error).
    Offline,
}

/// How a camera's events reach the NAS (§4.2, `driver_events`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum EventDriver {
    /// Chosen at setup from what the camera offers.
    #[default]
    Auto,
    /// The camera's own event stream (`alertStream`-like, multipart).
    Isapi,
    /// ONVIF PullPoint subscription.
    OnvifPull,
    /// ONVIF Basic Notification to the NAS.
    OnvifPush,
    /// The camera posts to the NAS over HTTP.
    HttpPush,
    /// A state query polled every second.
    FoscamPoll,
    /// Motion found by the NAS on the decoded sub-stream (V8).
    NasMotion,
    /// No events: continuous recording or manual events only.
    None,
}

/// One camera as lists show it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct CameraSummary {
    pub id: u64,
    pub name: String,
    pub enabled: bool,
    #[serde(default)]
    pub vendor: String,
    #[serde(default)]
    pub model: String,
    pub state: CameraState,
    #[serde(default)]
    pub events: EventDriver,
}

/// `GET cameras`: the cameras the asking user may see.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct CameraList {
    pub cameras: Vec<CameraSummary>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plugin_id_is_valid() {
        assert!(crate::plugins::valid_id(PLUGIN_ID));
    }

    #[test]
    fn status_reads_without_enabled() {
        let s: SurveillanceStatus = serde_json::from_str(r#"{"version":"1","schema":1,"cameras":0}"#).unwrap();
        assert_eq!(s, SurveillanceStatus { version: "1".into(), schema: 1, cameras: 0, enabled: 0 });
    }

    #[test]
    fn enums_are_snake_case() {
        assert_eq!(serde_json::to_string(&EventDriver::OnvifPull).unwrap(), r#""onvif_pull""#);
        assert_eq!(serde_json::to_string(&CameraState::Online).unwrap(), r#""online""#);
        let c: CameraSummary = serde_json::from_str(r#"{"id":1,"name":"Door","enabled":true,"state":"connecting"}"#).unwrap();
        assert_eq!((c.state, c.events), (CameraState::Connecting, EventDriver::Auto));
    }
}
