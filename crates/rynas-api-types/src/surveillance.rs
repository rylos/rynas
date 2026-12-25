//! The Surveillance plugin's API (`rynas-surveillanced`, reached at
//! `/api/v1/plugins/surveillance/…`; `docs/surveillance/01-architecture.md`). V0: the daemon's
//! status and the camera summary. V1 (§"V1 API" there): cameras, global settings with
//! per-camera overrides (D-SV-FLEX), health, walk test, setup checks, discovery, probes,
//! per-camera permissions, rynasd's credential routes and the rynasd ↔ plugin contracts
//! ([`internal`]).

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
    /// The health indicator's colour (V1).
    #[serde(default)]
    pub level: HealthLevel,
    /// What the asking user may do with it (V1; all for administrators).
    #[serde(default)]
    pub rights: CameraRights,
}

/// `GET cameras`: the cameras the asking user may see.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct CameraList {
    pub cameras: Vec<CameraSummary>,
    /// Removed cameras whose recordings were kept (`DELETE cameras/{id}?recordings=keep`),
    /// for users who may play them back: browsable in the timeline until retention removes
    /// their last recording.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub removed: Vec<RemovedCamera>,
}

/// A removed camera with recordings left ([`CameraList::removed`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct RemovedCamera {
    pub id: u64,
    /// Its name when it was removed.
    pub name: String,
    /// When it was removed, Unix ms.
    pub removed_ms: u64,
    /// Bytes of its recordings left.
    #[serde(default)]
    pub bytes: u64,
    /// What the user may do with them (playback, export, manage).
    #[serde(default)]
    pub rights: CameraRights,
}

/// What `DELETE cameras/{id}` does with the camera's recordings (`?recordings=`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum RemoveRecordings {
    /// Deleted with the camera (locked ones too). The default when the query names nothing:
    /// what `DELETE cameras/{id}` always did.
    #[default]
    Delete,
    /// Kept: browsable as a removed camera, removed by the global `keep_days` and counted in
    /// their folder's limits.
    Keep,
}

/// Query of `DELETE cameras/{id}`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct RemoveCameraQuery {
    #[serde(default)]
    pub recordings: RemoveRecordings,
}

// ---------------------------------------------------------------------------------------------
// V1: cameras (docs/surveillance/01-architecture.md §4 and "V1 API")
// ---------------------------------------------------------------------------------------------

/// Which protocol reads and controls a camera (capabilities, streams, snapshot; `driver_ctl`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum CameraDriver {
    /// ONVIF device and media services.
    Onvif,
    /// The vendor HTTP API of the ISAPI family (`/ISAPI/...`).
    Isapi,
    /// The Foscam CGI (`/cgi-bin/CGIProxy.fcgi`).
    Foscam,
    /// Nothing read: streams typed by hand.
    #[default]
    None,
}

impl CameraDriver {
    /// Whether rynas can restart a camera read with this protocol (`POST cameras/{id}/restart`:
    /// ONVIF `SystemReboot`, ISAPI `PUT /ISAPI/System/reboot`, Foscam CGI `rebootSystem`). A
    /// camera without one has no restart button and no automatic restart.
    pub fn can_restart(self) -> bool {
        self != CameraDriver::None
    }
}

/// How a camera restart went (maintainer's decision 2026-12-15).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum RestartOutcome {
    /// The camera took the command; rynas waits for its video.
    #[default]
    Waiting,
    /// The video came back.
    VideoBack,
    /// The camera answered again but its video did not come back within 10 minutes: no more
    /// automatic restarts until the video comes back once or a user restarts it.
    NoVideo,
    /// The camera refused the command or could not be reached ([`CameraRestart::message`]).
    Failed,
    #[serde(other)]
    Other,
}

/// A camera's last restart (`Camera::restart`): by a user (`POST cameras/{id}/restart`) or by
/// rynas (`Camera::auto_restart`: the camera answers but its video has been missing for 10
/// minutes; at most one restart every 6 hours).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct CameraRestart {
    /// When the command was sent, Unix ms (NAS clock).
    pub at_ms: u64,
    /// Sent by rynas, not by a user.
    #[serde(default)]
    pub automatic: bool,
    /// The user who pressed the button (empty when automatic).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub user: String,
    #[serde(default)]
    pub outcome: RestartOutcome,
    /// Why it failed (English, never a credential).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub message: String,
    /// Automatic restarts are paused after one that did not bring the video back.
    #[serde(default)]
    pub auto_paused: bool,
}

/// The event source a user picks (D-SV-EVSRC, in priority order); `Auto` takes the best one the
/// camera offers at setup. The driver that really runs is an [`EventDriver`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum EventSourceChoice {
    /// The best offered: vendor stream, then ONVIF PullPoint, then polling (push only when the
    /// user chose it: D-SV-PUSH).
    #[default]
    Auto,
    /// The vendor's own event stream ([`EventDriver::Isapi`] today).
    VendorStream,
    /// ONVIF PullPoint ([`EventDriver::OnvifPull`]).
    OnvifPullpoint,
    /// The camera pushes to the NAS ([`EventDriver::OnvifPush`], [`EventDriver::HttpPush`]; V5).
    Push,
    /// A state query polled every second ([`EventDriver::FoscamPoll`]).
    Polling,
    /// Motion found by the NAS (V8).
    NasMotion,
    /// No events: continuous or manual recording only.
    None,
}

impl EventDriver {
    /// The choice this concrete driver belongs to (`Auto` for [`EventDriver::Auto`]).
    pub fn choice(self) -> EventSourceChoice {
        match self {
            EventDriver::Auto => EventSourceChoice::Auto,
            EventDriver::Isapi => EventSourceChoice::VendorStream,
            EventDriver::OnvifPull => EventSourceChoice::OnvifPullpoint,
            EventDriver::OnvifPush | EventDriver::HttpPush => EventSourceChoice::Push,
            EventDriver::FoscamPoll => EventSourceChoice::Polling,
            EventDriver::NasMotion => EventSourceChoice::NasMotion,
            EventDriver::None => EventSourceChoice::None,
        }
    }
}

/// How the camera is reached: **host and ports as the user typed them are the truth**
/// (D-SV-CAMHOST); URLs the camera returns give only path and query.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct CameraAddress {
    /// Host name or IP address, as typed (no scheme, no port).
    pub host: String,
    /// HTTP port of the camera's web API.
    #[serde(default = "default_http_port")]
    pub http_port: u16,
    /// HTTPS port when the camera offers it (then used, certificate pinned on first use).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub https_port: Option<u16>,
    /// ONVIF port when it is not the HTTP port (the home Foscams: 888).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub onvif_port: Option<u16>,
    /// Path of the ONVIF device service (`/onvif/device_service` when `None`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub onvif_path: Option<String>,
    /// RTSP port (554 when `None`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rtsp_port: Option<u16>,
}

fn default_http_port() -> u16 {
    80
}

/// Main (recorded by default) or sub stream (grid tiles, phones).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum StreamRole {
    #[default]
    Main,
    Sub,
}

/// Video codec of a stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum VideoCodec {
    H264,
    H265,
    Mjpeg,
    /// Not known yet, or one rynas does not record.
    #[default]
    #[serde(other)]
    Unknown,
}

/// One stream of a camera: what the camera says and what was measured on the wire.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct StreamInfo {
    pub role: StreamRole,
    /// RTSP path and query only (`/videoMain`, `/Streaming/Channels/101`): host and port stay
    /// the camera's (D-SV-CAMHOST).
    pub url_path: String,
    #[serde(default)]
    pub codec: VideoCodec,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub width: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub height: Option<u32>,
    /// Frames per second (configured, or measured once the stream ran).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fps: Option<f32>,
    /// Bit/s (configured, or measured).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bitrate: Option<u32>,
    /// Key-frame interval **measured** on the stream, milliseconds (warning when it is longer
    /// than the pre-roll).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gop_ms: Option<u32>,
    /// Audio codec name when the stream carries audio (`aac`, `pcmu`, `pcma`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio_codec: Option<String>,
}

/// When a camera records (D-SV-REC, D-SV-CONT).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum RecordMode {
    /// On events only (default).
    #[default]
    Events,
    /// All the time (the disks never sleep).
    Continuous,
    /// Never (live only).
    Off,
}

/// The global settings (D-SV-FLEX): every value a default that a camera overrides through
/// [`SettingsOverride`]. `GET`/`PUT settings`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Settings {
    pub record_mode: RecordMode,
    pub record_stream: StreamRole,
    /// Pre-roll, seconds (0–[`MAX_PRE_S`]).
    pub pre_s: u32,
    /// Post-roll, seconds.
    pub post_s: u32,
    /// An event without `inactive` ends after this many seconds without pulses.
    pub quiet_timeout_s: u32,
    /// Windows closer than this merge.
    pub merge_gap_s: u32,
    /// Longest file group of one window, seconds (recording goes on in a new file).
    pub max_clip_s: u32,
    /// Retention by age, days; 0: no age limit.
    pub keep_days: u32,
    /// Retention by size, bytes per camera; 0: no quota.
    pub quota_bytes: u64,
    /// Record the camera's audio (D-SV-AUDIO: off by default).
    pub audio: bool,
    /// Event source (`auto` by default).
    pub event_source: EventSourceChoice,
    /// "Quiet too long" warning after this many hours without events; 0: learned from the
    /// camera's own pattern.
    pub quiet_warn_h: u32,
    /// The recordings folder new recordings go to ([`StorageFolder::id`]); 0: the first
    /// folder. A camera moved to another folder keeps its older recordings where they are.
    #[serde(default)]
    pub folder_id: u64,
    /// What happens when the camera reaches its own `keep_days` or `quota_bytes`.
    #[serde(default)]
    pub limit_action: LimitAction,
}

/// What a camera does at its own retention limit (maintainer's decision 2026-12-15).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum LimitAction {
    /// The oldest unlocked recordings go (the default).
    #[default]
    Delete,
    /// Nothing is deleted: the camera stops recording (live goes on) and an alert says so
    /// once; it records again when it is back under its limit (recordings deleted, unlocked,
    /// or the limit raised).
    Stop,
}

/// Largest pre-roll (the RAM prebuffer).
pub const MAX_PRE_S: u32 = 30;

impl Default for Settings {
    /// The maintainer's answers of 2026-12-13: events only, main stream, pre and post 5 s,
    /// 30 days, no audio.
    fn default() -> Self {
        Self {
            record_mode: RecordMode::Events,
            record_stream: StreamRole::Main,
            pre_s: 5,
            post_s: 5,
            quiet_timeout_s: 10,
            merge_gap_s: 10,
            max_clip_s: 600,
            keep_days: 30,
            quota_bytes: 0,
            audio: false,
            event_source: EventSourceChoice::Auto,
            quiet_warn_h: 0,
            folder_id: 0,
            limit_action: LimitAction::Delete,
        }
    }
}

/// A camera's own values; `None`: the global default ([`Settings`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct SettingsOverride {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub record_mode: Option<RecordMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub record_stream: Option<StreamRole>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pre_s: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub post_s: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quiet_timeout_s: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merge_gap_s: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_clip_s: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keep_days: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quota_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event_source: Option<EventSourceChoice>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quiet_warn_h: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folder_id: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit_action: Option<LimitAction>,
}

impl Settings {
    /// The values a camera uses: its overrides over these defaults.
    pub fn with(&self, o: &SettingsOverride) -> Settings {
        Settings {
            record_mode: o.record_mode.unwrap_or(self.record_mode),
            record_stream: o.record_stream.unwrap_or(self.record_stream),
            pre_s: o.pre_s.unwrap_or(self.pre_s),
            post_s: o.post_s.unwrap_or(self.post_s),
            quiet_timeout_s: o.quiet_timeout_s.unwrap_or(self.quiet_timeout_s),
            merge_gap_s: o.merge_gap_s.unwrap_or(self.merge_gap_s),
            max_clip_s: o.max_clip_s.unwrap_or(self.max_clip_s),
            keep_days: o.keep_days.unwrap_or(self.keep_days),
            quota_bytes: o.quota_bytes.unwrap_or(self.quota_bytes),
            audio: o.audio.unwrap_or(self.audio),
            event_source: o.event_source.unwrap_or(self.event_source),
            quiet_warn_h: o.quiet_warn_h.unwrap_or(self.quiet_warn_h),
            folder_id: o.folder_id.unwrap_or(self.folder_id),
            limit_action: o.limit_action.unwrap_or(self.limit_action),
        }
    }
}

/// A camera as stored (`GET cameras/{id}`). Never holds a secret: credentials live in rynasd
/// (D-SV-SECFLOW); [`Camera::credentials_set`] only says whether some were delivered.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct Camera {
    pub id: u64,
    pub name: String,
    pub enabled: bool,
    pub address: CameraAddress,
    /// Read from the camera at setup (and on a new probe); empty when unknown.
    #[serde(default)]
    pub vendor: String,
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub firmware: String,
    #[serde(default)]
    pub control: CameraDriver,
    /// The source the user picked (or `auto`): the camera's override of
    /// [`Settings::event_source`] lives here, not in `overrides`.
    #[serde(default)]
    pub events: EventSourceChoice,
    /// The driver that runs now (resolved from `events` and the camera's offer).
    #[serde(default)]
    pub event_driver: EventDriver,
    #[serde(default)]
    pub streams: Vec<StreamInfo>,
    /// The camera's own settings (D-SV-FLEX); `effective` = the global ones with these over.
    #[serde(default)]
    pub overrides: SettingsOverride,
    #[serde(default)]
    pub effective: Settings,
    /// SHA-256 of the camera's certificate (hex), pinned on first use.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tls_pin: Option<String>,
    /// Camera clock minus NAS clock, ms (debug view, WS-UsernameToken).
    #[serde(default)]
    pub clock_offset_ms: i64,
    /// rynasd has delivered credentials for this camera.
    #[serde(default)]
    pub credentials_set: bool,
    /// `address.rtsp_port` was read from the camera (its own API), not typed by a user; a
    /// user's edit of the port clears it.
    #[serde(default)]
    pub rtsp_port_detected: bool,
    /// Restart the camera when it answers but its video has been missing for 10 minutes (at
    /// most once every 6 hours; maintainer's decision 2026-12-15). On by default; does
    /// nothing for a camera whose protocol cannot restart it ([`CameraDriver::can_restart`]).
    #[serde(default = "yes")]
    pub auto_restart: bool,
    /// The last restart (by a user or automatic), `None` before the first.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restart: Option<CameraRestart>,
}

/// `POST cameras` and `PUT cameras/{id}`: what a user sets. Vendor, model, firmware, pin and
/// measured values come from probes, never from here.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct CameraInput {
    pub name: String,
    #[serde(default)]
    pub enabled: bool,
    pub address: CameraAddress,
    #[serde(default)]
    pub control: CameraDriver,
    #[serde(default)]
    pub events: EventSourceChoice,
    /// Role and path of each stream (from the probe or typed); codec and sizes are measured.
    #[serde(default)]
    pub streams: Vec<StreamInfo>,
    #[serde(default)]
    pub overrides: SettingsOverride,
    /// From the probe of the add wizard (kept so the camera page shows them before the next
    /// probe); ignored on `PUT`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub probed: Option<ProbedIdentity>,
    /// [`Camera::auto_restart`]; `None`: on for a new camera, unchanged on `PUT`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_restart: Option<bool>,
}

/// Vendor, model, firmware and the camera's own name read by a probe.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ProbedIdentity {
    #[serde(default)]
    pub vendor: String,
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub firmware: String,
    /// The name set on the camera itself (Foscam `getDevInfo` `devName`, ISAPI `deviceInfo`
    /// `deviceName`, the ONVIF scope `onvif://www.onvif.org/name/…`); empty when the camera
    /// has none or only a factory name ([`is_factory_name`]). The add wizard proposes it.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub name: String,
}

/// Whether `name` is a factory default rather than a name someone gave the camera: empty, a
/// generic word the firmwares ship ("IPCam", "IP CAMERA", "Embedded Net DVR", …), or the
/// camera's own vendor or model (`vendor`, `model`; many firmwares put either in the ONVIF
/// name scope). Case, spaces, `-` and `_` are ignored.
pub fn is_factory_name(name: &str, vendor: &str, model: &str) -> bool {
    fn norm(s: &str) -> String {
        s.chars().filter(|c| !c.is_whitespace() && *c != '-' && *c != '_').flat_map(char::to_lowercase).collect()
    }
    // seen as shipped names: Hikvision and its OEMs ("IP CAMERA", NVRs "Embedded Net DVR",
    // `deviceDescription` "IPCamera"), Foscam's web client and CGI ("IPCam", the MJPEG
    // series "Anonymous"), ONVIF name scopes ("IPC", "IPC-model", "NetworkCamera",
    // "IPNC"), Dahua ("IPC", "DVR", "NVR")
    const GENERIC: &[&str] = &[
        "ipcam",
        "ipcamera",
        "ipc",
        "ipcmodel",
        "ipnc",
        "camera",
        "cam",
        "networkcamera",
        "netcam",
        "webcam",
        "anonymous",
        "embeddednetdvr",
        "embeddednetnvr",
        "dvr",
        "nvr",
        "networkvideorecorder",
        "device",
        "default",
        "name",
    ];
    let n = norm(name);
    n.is_empty() || GENERIC.contains(&n.as_str()) || (!vendor.trim().is_empty() && n == norm(vendor)) || (!model.trim().is_empty() && n == norm(model))
}

/// Answer of `POST cameras`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct CameraCreated {
    pub id: u64,
}

// --- events -----------------------------------------------------------------------------------

/// Kind of a normalized camera event (§4.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum EventKind {
    /// Video motion detection.
    #[default]
    Motion,
    /// Passive infrared sensor.
    Pir,
    /// Line crossing.
    Line,
    /// Intrusion / field detection.
    Field,
    /// Tampering, defocus, scene change.
    Tamper,
    /// Digital input.
    Io,
    /// Video loss (also the heartbeat of some event streams).
    VideoLoss,
    /// A recording started by a user (D-SV-MANUAL); never sent by a camera.
    Manual,
    /// Anything else (the topic or type is in the raw payload).
    #[serde(other)]
    Other,
}

/// One event as the walk test and the debug view show it: normalized, with the raw payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct RawEvent {
    pub kind: EventKind,
    /// Start / still active (`true`) or end (`false`); a pulse without end is `true`.
    pub active: bool,
    /// NAS receive time, Unix ms (D-SV-CLOCK): the only time used for recording.
    pub received_ms: u64,
    /// The camera's own time stamp as sent (debug only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub camera_time: Option<String>,
    pub source: EventDriver,
    /// Vendor event type or ONVIF topic (`VMD`, `PIR`, `RuleEngine/CellMotionDetector/Motion`).
    #[serde(default)]
    pub topic: String,
    /// The payload as received, credentials removed, cut at [`RAW_MAX`] bytes.
    #[serde(default)]
    pub raw: String,
}

/// Longest raw payload kept for the walk test and the debug view.
pub const RAW_MAX: usize = 4096;

/// `POST cameras/{id}/walk-test`: listen for this long (default 120 s, at most 600 s).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct WalkTestStart {
    #[serde(default)]
    pub seconds: u32,
}

/// `GET cameras/{id}/walk-test`: the events seen while the walk test runs (and after it, until
/// the next one or the daemon's exit; kept in RAM only).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct WalkTest {
    pub camera_id: u64,
    pub running: bool,
    #[serde(default)]
    pub started_ms: u64,
    #[serde(default)]
    pub until_ms: u64,
    /// Newest first, at most 50.
    #[serde(default)]
    pub events: Vec<RawEvent>,
    /// Kinds seen at least once (the "ticks" of the walk test).
    #[serde(default)]
    pub kinds_seen: Vec<EventKind>,
}

// --- status and health ------------------------------------------------------------------------

/// The colour of a camera's health indicator.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum HealthLevel {
    /// Disabled: grey.
    #[default]
    Off,
    /// Connected, events arriving as usual.
    Ok,
    /// Works but something needs a look (quiet too long, a setup finding, events lost).
    Warning,
    /// Not reachable, wrong password, no event source.
    Error,
}

/// Why a camera or a probe failed. The message is English, redacted (never a password or a
/// URL with credentials).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum CameraErrorCode {
    /// No answer (host down, wrong port, routing).
    Unreachable,
    /// Timed out after connecting.
    Timeout,
    /// The camera refused the user name or password.
    BadCredentials,
    /// Login attempts stopped after repeated refusals (§4.1 back-off), or the camera locked the
    /// account.
    LockedOut,
    /// The HTTPS certificate is not the pinned one.
    CertificateChanged,
    /// No credentials delivered yet.
    NoCredentials,
    /// The camera does not offer what was asked (driver, event source, stream).
    Unsupported,
    /// An answer rynas could not read.
    #[default]
    Protocol,
    /// No recordings folder yet (rynasd's storage not chosen), or it cannot be written.
    NoStorage,
    /// The video stream (RTSP) cannot be read.
    StreamFailed,
    /// The recordings volume is full: the disk-full guard deletes the oldest recordings.
    DiskFull,
    /// The camera reached its own retention limit and its [`LimitAction`] is `stop`: it does
    /// not record until it is back under the limit.
    LimitReached,
}

/// A failure with its time.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct CameraError {
    pub code: CameraErrorCode,
    pub message: String,
    /// Unix ms, NAS clock.
    pub at_ms: u64,
}

/// Live values of one stream.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct StreamHealth {
    pub role: StreamRole,
    pub connected: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bitrate: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fps: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gop_ms: Option<u32>,
}

/// `GET cameras/{id}/status`: the health indicator (§4.2 "must"). Kept in RAM; nothing written
/// to disk while idle.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct CameraHealth {
    pub camera_id: u64,
    pub level: HealthLevel,
    pub state: CameraState,
    /// The camera answers (its API, and the event source when one runs).
    pub connected: bool,
    pub event_driver: EventDriver,
    /// The event source is subscribed and alive (its heartbeat or poll answers arrive).
    pub events_arriving: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_event_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_recording_ms: Option<u64>,
    /// Longer than usual without events (or than [`Settings::quiet_warn_h`]).
    #[serde(default)]
    pub quiet_too_long: bool,
    /// The usual longest gap between events, learned, seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usual_gap_s: Option<u64>,
    /// The event source was down from this time on (events may be lost); `None` when whole.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub events_lost_since_ms: Option<u64>,
    #[serde(default)]
    pub streams: Vec<StreamHealth>,
    #[serde(default)]
    pub clock_offset_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<CameraError>,
    /// Setup findings of the last check.
    #[serde(default)]
    pub findings: Vec<SetupFinding>,
    /// When [`CameraHealth::findings`] were read from the camera (a probe or `checks`) since
    /// the plugin started; `None`: not read yet, the findings say nothing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub findings_checked_ms: Option<u64>,
    /// The recorder now (V2).
    #[serde(default)]
    pub recording: RecordingNow,
    /// Live viewers now (V3): open live WebSockets plus users fetching the live HLS.
    #[serde(default)]
    pub viewers: u32,
}

/// `GET status/cameras`: the health of every camera the user may see.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct HealthList {
    pub cameras: Vec<CameraHealth>,
}

// --- setup checks -----------------------------------------------------------------------------

/// A read-only check of the camera's own configuration (§4.2; D-SV-CAMWRITE: fixed only by an
/// explicit button, later).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FindingKind {
    /// The camera's motion detection is off.
    MotionOff,
    /// The detection schedule (arming time) is empty.
    EmptySchedule,
    /// "Notify surveillance center" is not ticked: the event stream stays silent.
    NotifyCenterOff,
    /// The key-frame interval is longer than the pre-roll ([`SetupFinding::value_ms`] = GOP,
    /// [`SetupFinding::limit_ms`] = pre-roll).
    LongGop,
    /// The camera clock is off ([`SetupFinding::value_ms`] = offset).
    ClockOffset,
    /// No event source offered: continuous or manual recording only.
    NoEventSource,
    /// No sub stream: live tiles use the main stream.
    NoSubStream,
}

/// How much a finding matters.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum FindingLevel {
    #[default]
    Info,
    Warning,
    /// Recording on events cannot work until fixed.
    Error,
}

/// One finding; the UI writes the text from `kind` and the values.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetupFinding {
    pub kind: FindingKind,
    pub level: FindingLevel,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stream: Option<StreamRole>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit_ms: Option<i64>,
    /// A "Fix on the camera" action exists for it (not offered in V1).
    #[serde(default)]
    pub fixable: bool,
}

/// `GET cameras/{id}/checks`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct SetupChecks {
    pub camera_id: u64,
    pub checked_ms: u64,
    pub findings: Vec<SetupFinding>,
}

// --- discovery and probe ----------------------------------------------------------------------

/// `POST /api/v1/surveillance/discovery` (rynasd, administrators): WS-Discovery. rynasd opens
/// the firewall's reply hole for the probe's port, the plugin probes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct DiscoveryRequest {
    /// Also a unicast probe to this host (works across firewalls that drop multicast replies).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    /// Multicast on this interface only; `None`: every LAN interface.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interface: Option<String>,
    /// How long to listen, ms (default 3000, at most 10000).
    #[serde(default)]
    pub timeout_ms: u32,
}

/// How a camera answered the discovery.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum DiscoveryVia {
    #[default]
    Multicast,
    Unicast,
}

/// One device that answered.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct DiscoveredCamera {
    /// The address the answer came from (what the wizard puts in [`CameraAddress::host`]).
    pub host: String,
    /// ONVIF port and path from the first XAddr.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub onvif_port: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub onvif_path: Option<String>,
    /// All XAddrs as sent (a NAT'd camera may name another host: shown, not used).
    #[serde(default)]
    pub xaddrs: Vec<String>,
    /// From the scopes (`onvif://www.onvif.org/name/…`, `/hardware/…`).
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub hardware: String,
    /// WS-Addressing endpoint reference (`urn:uuid:…`): the device's identity.
    #[serde(default)]
    pub endpoint: String,
    pub via: DiscoveryVia,
    /// Already configured as this camera.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub camera_id: Option<u64>,
}

/// Answer of the discovery.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct DiscoveryResult {
    pub cameras: Vec<DiscoveredCamera>,
    /// Interfaces the multicast probe went out on.
    #[serde(default)]
    pub interfaces: Vec<String>,
    /// What failed (English), without failing the whole scan.
    #[serde(default)]
    pub errors: Vec<String>,
}

/// What a camera offers as an event source, with the kinds it can report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct EventSourceOffer {
    pub driver: EventDriver,
    #[serde(default)]
    pub kinds: Vec<EventKind>,
}

/// Result of a capability probe (`POST cameras/{id}/probe`, or rynasd's test before save).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct ProbeResult {
    /// Something answered on the address.
    pub reachable: bool,
    /// The credentials were accepted (`false` also when none were given and the camera wants
    /// some).
    pub auth_ok: bool,
    #[serde(default)]
    pub identity: ProbedIdentity,
    /// Protocols that answered, best first.
    #[serde(default)]
    pub drivers: Vec<CameraDriver>,
    /// Event sources offered, in D-SV-EVSRC priority order.
    #[serde(default)]
    pub event_sources: Vec<EventSourceOffer>,
    /// What `auto` picks.
    #[serde(default)]
    pub recommended: EventDriver,
    #[serde(default)]
    pub streams: Vec<StreamInfo>,
    /// The camera has a snapshot URI.
    #[serde(default)]
    pub snapshot: bool,
    /// Camera clock minus NAS clock, ms (ONVIF `GetSystemDateAndTime`, HTTP `Date`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clock_offset_ms: Option<i64>,
    /// SHA-256 (hex) of the HTTPS certificate seen (the wizard pins it).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tls_pin: Option<String>,
    #[serde(default)]
    pub findings: Vec<SetupFinding>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<CameraError>,
    /// The RTSP port the camera says it serves its streams on (ISAPI `adminAccesses`, the
    /// Foscam `getPortInfo`, ONVIF `GetStreamUri`); a camera saved without an RTSP port takes it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rtsp_port: Option<u16>,
}

// --- permissions (D-SV-PERM) ------------------------------------------------------------------

/// The rights on a camera. Administrators have all of them on every camera.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
pub struct CameraRights {
    #[serde(default)]
    pub live: bool,
    #[serde(default)]
    pub playback: bool,
    #[serde(default)]
    pub export: bool,
    #[serde(default)]
    pub ptz: bool,
    /// Receives this camera's alerts (device push routing).
    #[serde(default)]
    pub alerts: bool,
    /// Edits this camera, runs probes, checks and walk tests.
    #[serde(default)]
    pub manage: bool,
}

impl CameraRights {
    pub const ALL: CameraRights = CameraRights { live: true, playback: true, export: true, ptz: true, alerts: true, manage: true };

    /// Any right at all: the camera is listed.
    pub fn any(self) -> bool {
        self.live || self.playback || self.export || self.ptz || self.alerts || self.manage
    }

    /// The union of two grants (a user's own and those of the groups).
    pub fn union(self, o: CameraRights) -> CameraRights {
        CameraRights {
            live: self.live || o.live,
            playback: self.playback || o.playback,
            export: self.export || o.export,
            ptz: self.ptz || o.ptz,
            alerts: self.alerts || o.alerts,
            manage: self.manage || o.manage,
        }
    }
}

/// One grant: a user or a group, on one camera or on all.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct PermissionEntry {
    /// `None`: every camera, present and future.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub camera_id: Option<u64>,
    pub kind: crate::PrincipalKind,
    pub name: String,
    pub rights: CameraRights,
}

/// `GET`/`PUT permissions` (administrators): the whole table, replaced as a whole.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct Permissions {
    pub entries: Vec<PermissionEntry>,
}

// --- rynasd's routes (credentials) ------------------------------------------------------------

/// `PUT /api/v1/surveillance/cameras/{id}/secret` (rynasd, administrators): sealed with
/// rynasd's key, never returned, delivered to the plugin over its socket.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct CameraSecretInput {
    pub username: String,
    pub password: String,
}

impl std::fmt::Debug for CameraSecretInput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CameraSecretInput").field("username", &self.username).field("password", &"***").finish()
    }
}

/// `GET /api/v1/surveillance/cameras/{id}/secret`: whether credentials are stored; the user name
/// only (it is not secret), never the password.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct CameraSecretState {
    pub camera_id: u64,
    pub set: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub username: Option<String>,
}

/// `POST /api/v1/surveillance/cameras/test` (rynasd, administrators): a probe with credentials
/// used once and never stored (the add wizard, before saving). Without `credentials` and with a
/// `camera_id` the stored ones are used (changing the address of a camera).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct CameraTestRequest {
    pub address: CameraAddress,
    /// Only this protocol; `None`: try them all.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub control: Option<CameraDriver>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credentials: Option<CameraSecretInput>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub camera_id: Option<u64>,
}

// --- recording (V2) ---------------------------------------------------------------------------

/// What a camera's recorder does now (RAM only; in [`CameraHealth::recording`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum RecorderState {
    /// Not recording; the prebuffer fills (or nothing runs: mode `off`, camera disabled).
    #[default]
    Idle,
    /// A window is open: an event, a manual recording or continuous mode.
    Recording,
    /// The last event ended; recording goes on for the post-roll.
    PostRoll,
}

/// Why a window (a clip) records.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ClipCause {
    /// Camera events (merged when they come close together).
    #[default]
    Event,
    /// Started by a user (D-SV-MANUAL).
    Manual,
    /// Continuous mode (D-SV-CONT).
    Continuous,
    /// Rebuilt from the files after the index was lost (cause unknown).
    #[serde(other)]
    Unknown,
}

/// A manual recording that runs (D-SV-MANUAL).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ManualRecording {
    pub camera_id: u64,
    /// Who started it.
    pub by_user: String,
    pub started_ms: u64,
    /// When it stops by itself; `None`: until someone stops it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub until_ms: Option<u64>,
    /// The clip it records into (see [`Clip::id`]).
    #[serde(default)]
    pub clip_id: u64,
}

/// `POST cameras/{id}/record` (start) and `PUT cameras/{id}/record` (extend or shorten): how
/// long. At most one of the two; neither: until stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ManualRecordInput {
    /// From now on, seconds (1 s – 7 days).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_s: Option<u32>,
    /// Until this time, Unix ms (in the future, at most 7 days ahead).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub until_ms: Option<u64>,
    /// V3: what the user picked from the list, remembered (on `POST` only) for the smart list
    /// of [`ManualState::recent`]; the time itself still comes from the two fields above.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub choice: Option<ManualChoice>,
}

/// Longest manual recording asked with a duration or an end time (7 days).
pub const MANUAL_MAX_S: u32 = 7 * 24 * 3600;

/// `GET cameras/{id}/record`: the manual recording running on the camera, if any.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ManualState {
    pub camera_id: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manual: Option<ManualRecording>,
    /// V3 (D-SV-MANUAL "smart list"): the choices the asking user made most often on this
    /// camera, most used first (ties: the latest first), at most [`MANUAL_RECENT_MAX`]. The
    /// clients show them first, then the fixed ones (30 min, 1 h, 2 h, 4 h, 8 h, "until
    /// <time>", a custom duration, "until I stop") without repeating these.
    #[serde(default)]
    pub recent: Vec<ManualChoice>,
}

/// How many remembered choices [`ManualState::recent`] gives.
pub const MANUAL_RECENT_MAX: usize = 3;

/// One entry of the manual-recording list as the user picked it (V3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ManualChoice {
    /// For this many seconds.
    For { duration_s: u32 },
    /// Until this time of day in the user's own time zone (minutes after midnight, 0–1439):
    /// today when still ahead, else tomorrow. The client turns it into `until_ms`.
    Until { minute: u16 },
    /// Until someone stops it.
    Open,
}

// --- live view (V3) ---------------------------------------------------------------------------

/// Route of the live WebSocket below the plugin's prefix, `{id}` the camera:
/// `GET cameras/{id}/live?stream=sub|main&codecs=h264,h265` with `Upgrade: websocket`
/// (right `live`). `stream`: the stream asked (default `sub`); `codecs`: what the browser's
/// `MediaSource.isTypeSupported` accepts (default `h264`).
///
/// Protocol (`docs/surveillance/v3-work-packages.md` "Live WebSocket"): the server sends a
/// text [`LiveMsg::Hello`], then a binary init segment (`ftyp`+`moov`), then one binary
/// fragment (`moof`+`mdat`) per frame, the first from the newest key frame of the RAM
/// prebuffer. Fragment decode times count from [`LiveHello::start_ms`] (tfdt 0). A new
/// `Hello` (new parameters, or the stream back after [`LiveMsg::Lost`]) starts a new
/// timeline: the client resets its `MediaSource`. The client sends [`LiveClientMsg::Ack`]
/// about every 250 ms (V3: the server's slow-client measure).
pub const LIVE_WS: &str = "cameras/{id}/live";

/// Server → client text messages of the live WebSocket (JSON, `type` tag).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum LiveMsg {
    /// A (new) timeline starts: the init segment follows as the next binary message.
    Hello(LiveHello),
    /// The client fell behind (its connection is slower than the stream): this many
    /// milliseconds of video were skipped; frames resume at the next key frame with decode
    /// times that keep counting from the same `start_ms` (a gap the client jumps).
    Drop { skipped_ms: u64 },
    /// The camera's stream dropped; a new `Hello` follows when it is back.
    Lost,
    /// No video can be served; the server closes after it.
    Error { code: LiveErrorCode, message: String },
}

/// Client → server text messages of the live WebSocket (JSON, `type` tag).
///
/// The bytes between the plugin and the browser sit in several buffers (the plugin's socket,
/// rynas-web's splice, the TCP send and receive buffers: megabytes), so the server cannot see a
/// slow client from its own writes alone. The client acknowledges what it received; the server
/// measures the lag from the acknowledgements (`docs/surveillance/v3-work-packages.md`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum LiveClientMsg {
    /// Sent about every 250 ms while fragments arrive: the decode time (ms from the current
    /// `Hello`'s `start_ms`) of the newest fragment received.
    Ack { t_ms: u64 },
}

/// The start of a live timeline.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct LiveHello {
    pub camera_id: u64,
    /// The stream served.
    pub stream: StreamRole,
    /// Why it is not the one asked, if so (the client shows a notice).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback: Option<LiveFallback>,
    pub codec: VideoCodec,
    /// For `MediaSource.isTypeSupported` / `addSourceBuffer`: `video/mp4; codecs="avc1.640028"`.
    pub mime: String,
    pub width: u32,
    pub height: u32,
    /// NAS time (Unix ms) of decode time 0: a frame shown at `currentTime` t was received by
    /// the NAS at `start_ms + t × 1000` (live latency = now − that).
    pub start_ms: u64,
}

/// Why a live view shows another stream than the one asked.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LiveFallback {
    /// The asked stream's codec is not in the client's `codecs` (H.265 in most browsers):
    /// the other stream is served (D-SV-H265).
    Codec,
    /// The camera has no such stream.
    Missing,
}

/// Why a live view cannot be served.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum LiveErrorCode {
    /// The camera is disabled.
    Disabled,
    /// No stream of the camera has a codec the client plays.
    UnsupportedCodec,
    /// The camera's stream does not come (unreachable, refused, no key frame in time).
    #[default]
    Unavailable,
    /// The user lost the `live` right on the camera while watching.
    Forbidden,
}

/// Route prefix of the live LL-HLS of a camera stream (Android, Safari; right `live`):
/// `cameras/{id}/hls/{stream}/index.m3u8` (`_HLS_msn`, `_HLS_part` blocking reloads),
/// `init-{gen}.mp4`, `s{msn}.m4s` (segment), `p{msn}.{part}.m4s` (partial segment); the
/// playlist names them relatively. `docs/surveillance/v3-work-packages.md` "LL-HLS".
pub const LIVE_HLS: &str = "cameras/{id}/hls/{stream}";

/// The recorder of one camera now (part of [`CameraHealth`]).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct RecordingNow {
    pub state: RecorderState,
    /// The open clip ([`Clip::id`]) while recording.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clip_id: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manual: Option<ManualRecording>,
    /// Bytes held in the RAM prebuffer.
    #[serde(default)]
    pub prebuffer_bytes: u64,
    /// Seconds of video the prebuffer covers (from its oldest key frame).
    #[serde(default)]
    pub prebuffer_s: f32,
    /// Why nothing can be recorded (no storage, stream down, disk full), if so.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<CameraError>,
    /// When the last clip closed (since the plugin started), Unix ms.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_end_ms: Option<u64>,
    /// When the free-space margin or the size cap of a recordings folder last deleted this
    /// camera's recordings (since the plugin started), Unix ms.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rotated_ms: Option<u64>,
}

/// A clip: one recording window of one camera (merged events, a manual recording, or a piece
/// of continuous recording), with its files. `GET events` lists them, newest first.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct Clip {
    pub id: u64,
    pub camera_id: u64,
    /// The camera's name (as it is now).
    #[serde(default)]
    pub camera: String,
    pub cause: ClipCause,
    /// The first event's kind (`Other` for manual and continuous clips).
    #[serde(default)]
    pub kind: EventKind,
    /// Every kind seen in the window.
    #[serde(default)]
    pub kinds: Vec<EventKind>,
    /// Camera events merged into the clip.
    #[serde(default)]
    pub events: u32,
    /// Who started a manual recording.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub by_user: Option<String>,
    /// First trigger (event start, manual start), Unix ms, NAS clock.
    pub trigger_ms: u64,
    /// First recorded frame (`trigger_ms` minus the pre-roll the prebuffer had), Unix ms.
    pub start_ms: u64,
    /// Last recorded frame; `None` while it records.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_ms: Option<u64>,
    /// Bytes of its files.
    #[serde(default)]
    pub bytes: u64,
    /// Number of files.
    #[serde(default)]
    pub files: u32,
    /// Recording goes on.
    #[serde(default)]
    pub open: bool,
    /// Protected from retention.
    #[serde(default)]
    pub locked: bool,
    /// V4: the asking user marked it reviewed (or watched enough of it, §9.1.6).
    #[serde(default)]
    pub reviewed: bool,
}

/// `GET events?camera=<id>&before=<ms>&limit=<n>`: clips, newest first (`limit` default 50,
/// at most 200); `next_before` continues the list.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct ClipList {
    pub clips: Vec<Clip>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_before: Option<u64>,
    /// V4: the `cursor` of the next page (opaque), `None` at the end.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

/// `GET storage`: where recordings go and how full it is (any user with a camera right).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct StorageStatus {
    /// rynasd gave a recordings folder and the plugin can write it.
    pub ready: bool,
    /// The folder (administrators only; empty for others).
    #[serde(default)]
    pub path: String,
    /// The volume it is on (`volume1`), empty when not set.
    #[serde(default)]
    pub volume: String,
    #[serde(default)]
    pub total_bytes: u64,
    #[serde(default)]
    pub free_bytes: u64,
    /// Bytes of the recordings in the index.
    #[serde(default)]
    pub recorded_bytes: u64,
    /// The disk-full guard deleted recordings regardless of retention since the plugin
    /// started (when, Unix ms).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub guard_since_ms: Option<u64>,
    /// Why it is not ready.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Every recordings folder (the fields above are the first one's, `recorded_bytes` the
    /// total).
    #[serde(default)]
    pub folders: Vec<FolderStatus>,
    /// When the daily cleanup last ran (since the plugin started), Unix ms.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cleanup_ms: Option<u64>,
}

/// One recordings folder in [`StorageStatus::folders`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct FolderStatus {
    pub id: u64,
    pub volume: String,
    /// Administrators only (empty for others).
    #[serde(default)]
    pub path: String,
    /// The plugin can write it.
    pub ready: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default)]
    pub total_bytes: u64,
    #[serde(default)]
    pub free_bytes: u64,
    /// Bytes of the recordings in it.
    #[serde(default)]
    pub recorded_bytes: u64,
    /// Bytes of locked recordings in it (never deleted by retention or rotation).
    #[serde(default)]
    pub locked_bytes: u64,
    #[serde(default)]
    pub margin: StorageMargin,
    /// Free space the margin asks for now (bytes), at least one hour of the current bitrate.
    #[serde(default)]
    pub need_free_bytes: u64,
    /// 0: no cap.
    #[serde(default)]
    pub cap_bytes: u64,
    /// Cameras whose new recordings go here.
    #[serde(default)]
    pub cameras: Vec<u64>,
    /// When rotation (margin or cap) last deleted recordings here, Unix ms.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rotated_ms: Option<u64>,
}

/// The unit of a [`StorageMargin`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum MarginUnit {
    /// Percent of the volume's size.
    #[default]
    Percent,
    /// A fixed amount, bytes (typed in GB).
    Bytes,
}

/// The free space a recordings folder's volume keeps: below it the oldest unlocked recordings
/// of the folder are deleted (rotation). Never less than one hour of the recording bitrate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct StorageMargin {
    pub unit: MarginUnit,
    /// Percent (1–[`MARGIN_PERCENT_MAX`]) or bytes.
    pub value: u64,
}

/// Default margin: 10 % (the maintainer's setting on his current recorder).
pub const MARGIN_PERCENT_DEFAULT: u64 = 10;
/// Largest margin in percent.
pub const MARGIN_PERCENT_MAX: u64 = 90;

impl Default for StorageMargin {
    fn default() -> Self {
        Self { unit: MarginUnit::Percent, value: MARGIN_PERCENT_DEFAULT }
    }
}

impl StorageMargin {
    /// The bytes it asks to keep free on a volume of `total` bytes.
    pub fn bytes_of(&self, total: u64) -> u64 {
        match self.unit {
            MarginUnit::Percent => (u128::from(total) * u128::from(self.value.min(100)) / 100) as u64,
            MarginUnit::Bytes => self.value,
        }
    }

    /// Why it is not acceptable, `None` when it is.
    pub fn invalid(&self) -> Option<String> {
        match self.unit {
            MarginUnit::Percent if !(1..=MARGIN_PERCENT_MAX).contains(&self.value) => Some(format!("a margin in percent goes from 1 to {MARGIN_PERCENT_MAX}")),
            MarginUnit::Bytes if self.value == 0 => Some("a margin in bytes must be above 0".into()),
            _ => None,
        }
    }
}

/// A recordings folder: `@surveillance` on a volume (one per volume), made by rynasd.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct StorageFolder {
    /// Stable, from 1 (the folder of an installation made before several folders existed).
    pub id: u64,
    pub volume: String,
    /// `/volume1/@surveillance`.
    pub path: String,
    #[serde(default)]
    pub margin: StorageMargin,
    /// Optional total size of all the cameras' recordings in it, bytes; 0: none.
    #[serde(default)]
    pub cap_bytes: u64,
}

/// `POST /v1/surveillance/storage/folders` (rynasd, administrators): one more folder.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct StorageFolderInput {
    pub volume: String,
    #[serde(default)]
    pub margin: StorageMargin,
    #[serde(default)]
    pub cap_bytes: u64,
}

/// `PUT /v1/surveillance/storage/folders/{id}` (rynasd, administrators): a folder's limits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct StorageFolderLimits {
    pub margin: StorageMargin,
    #[serde(default)]
    pub cap_bytes: u64,
}

/// A data volume recordings may go to (rynasd, `GET /v1/surveillance/storage`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct StorageVolume {
    /// Volume name (`volume1`); its mount point is `/<name>`.
    pub name: String,
    /// Label shown in the interface (the volume's own label, else its name).
    #[serde(default)]
    pub label: String,
    /// `btrfs` (subvolume, NOCOW) or another file system (a plain folder).
    #[serde(default)]
    pub fs: String,
    #[serde(default)]
    pub size_bytes: u64,
    #[serde(default)]
    pub free_bytes: u64,
    /// The one preselected: the largest data volume (D-SV-STOREDEF).
    #[serde(default)]
    pub suggested: bool,
}

/// `GET /v1/surveillance/storage` (rynasd, administrators): the chosen location and the
/// volumes to choose from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct StorageChoice {
    /// The chosen volume's name, `None` until chosen.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub volume: Option<String>,
    /// The recordings folder (`/volume1/@surveillance`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(default)]
    pub volumes: Vec<StorageVolume>,
    /// The folder holds recordings: another volume cannot be chosen (moving comes later).
    #[serde(default)]
    pub has_recordings: bool,
    /// Every folder (`volume` and `path` above are the first one's).
    #[serde(default)]
    pub folders: Vec<StorageFolder>,
    /// The folders holding recordings (they cannot be removed).
    #[serde(default)]
    pub with_recordings: Vec<u64>,
}

/// `PUT /v1/surveillance/storage` (rynasd, administrators): put recordings on this volume.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct StorageSet {
    pub volume: String,
}

// --- timeline and playback (V4, `docs/surveillance/v4-work-packages.md`) ----------------------
//
// Every time is Unix ms (UTC, NAS clock). Days are computed in the NAS's time zone, which the
// summaries carry. The common query of the clip lists (`events`, `events/next`,
// `timeline/calendar`) is [`ClipFilter`]'s.

impl EventKind {
    /// How much a kind says (the colour of a block holding several: the strongest). Intrusion
    /// kinds first, then PIR, inputs, motion, tamper, video loss; manual and other last.
    pub fn strength(self) -> u8 {
        match self {
            EventKind::Line | EventKind::Field => 7,
            EventKind::Pir => 6,
            EventKind::Io => 5,
            EventKind::Motion => 4,
            EventKind::Tamper => 3,
            EventKind::VideoLoss => 2,
            EventKind::Manual => 1,
            EventKind::Other => 0,
        }
    }
}

/// What a piece of footage is (the look of a timeline span, §9.1.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum Footage {
    /// An event clip (solid, coloured by [`Span::kind`]).
    #[default]
    Event,
    /// Continuous mode (pale band).
    Continuous,
    /// A manual recording (outlined, with who started it).
    Manual,
}

/// The query of the clip lists, as query-string keys (absent or empty: no filter):
/// `cameras=1,2` (cameras the user may play), `kinds=motion,pir,manual,continuous` (event
/// kinds of [`EventKind`] in snake case, `manual` for manual clips, `continuous` for continuous
/// ones; a clip matches when its cause or one of its kinds is listed), `unreviewed=1` (not
/// reviewed by the asking user), `locked=1` (inside a lock or with a locked file).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ClipFilter {
    #[serde(default)]
    pub cameras: Vec<u64>,
    #[serde(default)]
    pub kinds: Vec<String>,
    #[serde(default)]
    pub unreviewed: bool,
    #[serde(default)]
    pub locked: bool,
}

/// One continuous run of recorded video of a camera inside one clip (consecutive files
/// without a gap between them).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct Span {
    pub start_ms: u64,
    pub end_ms: u64,
    pub clip_id: u64,
    pub footage: Footage,
    /// The strongest kind of the clip ([`EventKind::strength`]); `Other` for manual and
    /// continuous clips without events.
    #[serde(default)]
    pub kind: EventKind,
    /// The clip still records (the span grows).
    #[serde(default)]
    pub open: bool,
}

/// Why a camera has no footage where it should (a hatched strip with the reason, §9.1.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum GapReason {
    /// The stream was lost inside a clip (a file with `gap_before`).
    #[default]
    StreamLost,
}

/// A hole inside a clip.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct Gap {
    pub from_ms: u64,
    pub to_ms: u64,
    pub reason: GapReason,
}

/// One camera's lane of a [`TimelineDay`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct DayLane {
    pub camera_id: u64,
    pub camera: String,
    /// Oldest first.
    pub spans: Vec<Span>,
    #[serde(default)]
    pub gaps: Vec<Gap>,
    /// Activity density: `[minute, pulses]` pairs, `minute` counted from
    /// [`TimelineDay::from_ms`] (one-minute buckets), only buckets with pulses, in order. A
    /// pulse is one camera event (a trigger merged into a clip).
    #[serde(default)]
    pub density: Vec<[u32; 2]>,
    /// A removed camera whose recordings were kept (`camera` is its last name).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub removed: bool,
}

/// An hour boundary in the NAS's time zone (labels of the time axis; DST days have 23 or 25).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct HourMark {
    pub t_ms: u64,
    /// The local hour starting there (0–23).
    pub hour: u8,
}

/// `GET timeline/day?day=YYYY-MM-DD` (a day in the NAS's zone) or `?from=&to=` (at most 7
/// days; neither: the last 24 hours) `&cameras=1,2`: everything one screen draws, right
/// `playback` (cameras without it are left out; an asked camera without any right: 404,
/// with rights but not `playback`: 403). Clips are
/// those overlapping the range, every kind (the client filters the loaded day itself). Has
/// an `ETag`; `If-None-Match` → 304.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct TimelineDay {
    pub from_ms: u64,
    pub to_ms: u64,
    /// The day asked, if one was.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub day: Option<String>,
    /// The NAS's time zone (IANA name, `UTC` when unknown).
    pub tz: String,
    #[serde(default)]
    pub hours: Vec<HourMark>,
    /// In the order of the Live page (by name).
    pub lanes: Vec<DayLane>,
    /// The clips overlapping the range, newest first, with `camera` and `reviewed` filled.
    pub clips: Vec<Clip>,
    /// The locks overlapping the range on the shown cameras.
    #[serde(default)]
    pub locks: Vec<LockInfo>,
    /// The server's time when it answered (the "now" of a range ending now).
    pub now_ms: u64,
}

/// One day of a [`CalendarMonth`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct CalendarDay {
    /// `YYYY-MM-DD`.
    pub day: String,
    /// The day's bounds in the NAS's zone.
    pub start_ms: u64,
    pub end_ms: u64,
    /// Seconds of footage (every matching clip of the shown cameras, summed).
    #[serde(default)]
    pub recorded_s: u64,
    /// Matching clips.
    #[serde(default)]
    pub clips: u32,
    /// Matching clips the asking user has not reviewed.
    #[serde(default)]
    pub unreviewed: u32,
    /// The strongest kind among the unreviewed clips (the dot's colour).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unreviewed_kind: Option<EventKind>,
    /// A manual recording on that day.
    #[serde(default)]
    pub manual: bool,
    /// Matching clips starting in each local hour (23, 24 or 25 entries).
    #[serde(default)]
    pub hours: Vec<u32>,
    /// Before the oldest footage the retention keeps (struck out).
    #[serde(default)]
    pub beyond_retention: bool,
}

/// `GET timeline/calendar?month=YYYY-MM` + [`ClipFilter`] keys: per-day summaries of the
/// month (every day of the month, in order), right `playback`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct CalendarMonth {
    pub month: String,
    pub tz: String,
    pub days: Vec<CalendarDay>,
    /// The oldest footage of the shown cameras (any filter), if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_ms: Option<u64>,
    pub now_ms: u64,
}

/// `GET events/next?t=&dir=next|prev` + [`ClipFilter`] keys: the first matching clip
/// starting after `t` (`next`) or before it (`prev`), any day.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct NextClip {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clip: Option<Clip>,
}

/// `POST events/review`: mark clips reviewed (or not) for the asking user, by id or every
/// clip of a range (the "all shown" action). Clips without `playback` are skipped.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ReviewInput {
    #[serde(default)]
    pub ids: Vec<u64>,
    /// Every clip starting in this range matching the filter.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub range: Option<ReviewRange>,
    /// `false`: mark them not reviewed again.
    #[serde(default = "yes")]
    pub reviewed: bool,
}

fn yes() -> bool {
    true
}

/// The range of a [`ReviewInput`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ReviewRange {
    pub from_ms: u64,
    pub to_ms: u64,
    #[serde(default)]
    pub filter: ClipFilter,
}

/// The answer of `POST events/review`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ReviewResult {
    /// Clips whose state changed.
    pub changed: u32,
}

/// `GET cameras/{id}/keyframes?from=&to=&step_ms=`: the key frames (fragment starts) of a
/// camera, at most one per `step_ms` slot (the first in each; `step_ms` ≥ 1000, default
/// 60 000; at most 2000 answered), from the index only (no recording is read). Right
/// `playback`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct KeyframeList {
    pub camera_id: u64,
    pub frames: Vec<KeyframeRef>,
}

/// One key frame of a [`KeyframeList`]: `t_ms` is what `cameras/{id}/keyframe?t=` and
/// `thumb.jpg?t=` take to answer exactly this frame (`Cache-Control: immutable`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct KeyframeRef {
    pub t_ms: u64,
    /// Bytes of its fragment (a hint for slow links).
    pub bytes: u64,
}

/// Route of the playback WebSocket below the plugin's prefix (right `playback`):
/// `GET cameras/{id}/play?codecs=h264[,h265]` with `Upgrade: websocket`. The recorded stream
/// is played (the main stream, or whatever the camera records).
///
/// Protocol (`docs/surveillance/v4-work-packages.md` "Playback WebSocket"): the client sends
/// [`PlayClientMsg::Seek`]; the server cancels whatever it had not sent yet and answers a
/// text [`PlayMsg::Hello`] with the seek's `serial`, a binary init segment, then binary
/// fragments (`moof`+`mdat`) from the key frame at or before `t_ms`, in time order across
/// files and clips (gaps skipped: [`PlayMsg::Jump`]), decode times counted from
/// [`PlayHello::origin_ms`]. It sends ahead of the client's [`PlayClientMsg::Ack`] position
/// by a window that grows with the rate. A change of parameters (another resolution) sends a
/// new `Hello` (same serial): the client resets its source buffer. Binary messages carry the
/// serial of the last `Hello`; the client drops binaries that arrive before the `Hello` of
/// its newest seek.
pub const PLAY_WS: &str = "cameras/{id}/play";

/// Server → client text messages of the playback WebSocket (JSON, `type` tag).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum PlayMsg {
    /// A (new) timeline: the init segment follows as the next binary message.
    Hello(PlayHello),
    /// No footage from `from_ms` to `to_ms` (a quiet time or a gap): the next fragment
    /// starts at `to_ms`; the client jumps there (play through, §9.1.4).
    Jump { serial: u32, from_ms: u64, to_ms: u64 },
    /// No footage after `at_ms` (yet): the client stops there (or returns to live).
    End { serial: u32, at_ms: u64 },
    /// Nothing can be played; the server closes after it.
    Error { code: PlayErrorCode, message: String },
}

/// Client → server text messages of the playback WebSocket (JSON, `type` tag).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum PlayClientMsg {
    /// Play from `t_ms` (the key frame at or before it first; the client shows `t_ms`
    /// exactly). `serial` grows with every seek. `keyframes_only`: send only each fragment's
    /// key frame (scrubbing, 8× and 16×).
    Seek {
        t_ms: u64,
        serial: u32,
        #[serde(default)]
        keyframes_only: bool,
    },
    /// The playback rate (0.5–16): the window sent ahead grows with it; ≥ 8 switches to key
    /// frames only from the next fragment on, < 8 back to every frame.
    Rate { x: f32 },
    /// About every 250 ms while playing (also paused): the playhead's time.
    Ack { serial: u32, at_ms: u64 },
}

/// The start of a playback timeline.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct PlayHello {
    pub serial: u32,
    pub camera_id: u64,
    pub codec: VideoCodec,
    /// For `MediaSource.isTypeSupported` / `addSourceBuffer`.
    pub mime: String,
    pub width: u32,
    pub height: u32,
    /// NAS time (Unix ms) of decode time 0: `currentTime` t shows the frame recorded at
    /// `origin_ms + t × 1000`.
    pub origin_ms: u64,
    /// The first fragment's time (the key frame at or before the seek).
    pub start_ms: u64,
    /// Key frames only (as asked, or because of the rate).
    #[serde(default)]
    pub keyframes_only: bool,
}

/// Why playback cannot be served.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum PlayErrorCode {
    /// No recording at or after the time asked.
    #[default]
    NoFootage,
    /// The recorded codec is not in the client's `codecs`.
    UnsupportedCodec,
    /// The recordings folder is not available.
    Unavailable,
    /// The user lost the `playback` right while watching.
    Forbidden,
}

/// One lock: a protected range retention never deletes in (§7 `lock`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct LockInfo {
    pub id: u64,
    /// Empty: every camera.
    #[serde(default)]
    pub cameras: Vec<u64>,
    pub from_ms: u64,
    pub to_ms: u64,
    #[serde(default)]
    pub note: String,
    pub by_user: String,
    #[serde(default)]
    pub created_ms: u64,
    /// When it stops protecting; `None`: never.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_ms: Option<u64>,
}

/// `POST locks`: lock a range of cameras (right `export` on each; an empty list = every
/// camera, administrators only). `GET locks?from=&to=` lists the locks overlapping a range
/// on cameras the user may play ([`LockList`]); `DELETE locks/{id}`: its author or an
/// administrator; `PUT locks/{id}` ([`LockInput`]): note and expiry only.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct LockInput {
    #[serde(default)]
    pub cameras: Vec<u64>,
    pub from_ms: u64,
    pub to_ms: u64,
    #[serde(default)]
    pub note: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_ms: Option<u64>,
}

/// `GET locks`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct LockList {
    pub locks: Vec<LockInfo>,
}

/// `POST exports`: a range of footage of one or more cameras to download (right `export` on
/// each; at most 7 days). Nothing is copied: the export is a record whose files are
/// streamed from the recordings when downloaded (`exports/{id}/{camera}.mp4`, or
/// `exports/{id}/export.zip` with one MP4 per camera when `merge`). `GET exports` lists the
/// user's own (administrators: all), `DELETE exports/{id}` removes the record. An export
/// does not protect its range: lock it for that.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ExportInput {
    pub cameras: Vec<u64>,
    pub from_ms: u64,
    pub to_ms: u64,
    /// One zip with every camera's file.
    #[serde(default)]
    pub merge: bool,
    #[serde(default)]
    pub note: String,
}

/// One export.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ExportInfo {
    pub id: u64,
    pub by_user: String,
    pub created_ms: u64,
    pub from_ms: u64,
    pub to_ms: u64,
    #[serde(default)]
    pub merge: bool,
    #[serde(default)]
    pub note: String,
    pub files: Vec<ExportFile>,
    /// Path of the zip below the plugin's prefix when `merge` (`exports/{id}/export.zip`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub zip: Option<String>,
}

/// One camera's file of an [`ExportInfo`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ExportFile {
    pub camera_id: u64,
    pub camera: String,
    /// The download's file name (`Camera_2026-12-15_09-30-00Z.mp4`).
    pub name: String,
    /// Path below the plugin's prefix (`exports/{id}/{camera}.mp4`).
    pub path: String,
    /// Bytes of the file (0: no footage in the range).
    pub bytes: u64,
    /// Footage actually covered (key frame at or before `from_ms` to the last fragment).
    #[serde(default)]
    pub start_ms: u64,
    #[serde(default)]
    pub end_ms: u64,
}

/// `GET exports`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ExportList {
    pub exports: Vec<ExportInfo>,
}

/// What an audit entry records.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum AuditAction {
    /// Watched recordings (playback, `view.mp4`, HLS VOD; one entry per user and camera per
    /// 10 minutes of watching).
    #[default]
    View,
    /// Created an export.
    Export,
    /// Downloaded footage (an export's file or zip, a clip, `view.mp4?download=1`).
    Download,
    Lock,
    Unlock,
    /// Deleted a clip.
    Delete,
    /// Restarted a camera (`POST cameras/{id}/restart`).
    Restart,
    #[serde(other)]
    Other,
}

/// One audit entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct AuditEntry {
    pub id: u64,
    pub t_ms: u64,
    pub user: String,
    pub action: AuditAction,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub camera_id: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to_ms: Option<u64>,
    #[serde(default)]
    pub detail: String,
}

/// `GET audit?before=&limit=&user=&camera=` (administrators): newest first.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct AuditList {
    pub entries: Vec<AuditEntry>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_before: Option<u64>,
}

// --- events, alerts, integrations (V5, `docs/surveillance/v5-work-packages.md`) ---------------

/// When an [`AlertRule`] applies, in the NAS's time zone: days of the week and a window of the
/// day. `from_min == to_min`: the whole day; `from_min > to_min`: across midnight (22:00–06:00
/// belongs to the day it starts on).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct AlertSchedule {
    /// Bit 0 Monday … bit 6 Sunday; `0x7f` every day.
    pub days: u8,
    /// Minutes after midnight, 0–1439.
    #[serde(default)]
    pub from_min: u16,
    #[serde(default)]
    pub to_min: u16,
}

impl Default for AlertSchedule {
    fn default() -> Self {
        Self { days: 0x7f, from_min: 0, to_min: 0 }
    }
}

impl AlertSchedule {
    /// Whether local `weekday` (0 Monday … 6 Sunday) at `minute` (0–1439) is inside.
    pub fn contains(&self, weekday: u8, minute: u16) -> bool {
        let day = |d: u8| self.days & (1 << (d % 7)) != 0;
        if self.from_min == self.to_min {
            return day(weekday);
        }
        if self.from_min < self.to_min {
            return day(weekday) && minute >= self.from_min && minute < self.to_min;
        }
        // across midnight: the evening of a selected day, or the morning after one
        (day(weekday) && minute >= self.from_min) || (day((weekday + 6) % 7) && minute < self.to_min)
    }
}

/// Who an alert goes to. Only users with the `alerts` right on the camera ever get it
/// (administrators have every right): the audience is intersected with them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct AlertAudience {
    /// Every administrator.
    #[serde(default)]
    pub admins: bool,
    /// Every user with the `alerts` right on the camera.
    #[serde(default)]
    pub everyone_with_right: bool,
    #[serde(default)]
    pub users: Vec<String>,
    #[serde(default)]
    pub groups: Vec<String>,
}

/// Default cooldown of a rule, seconds (§12: one push per camera per minute).
pub const ALERT_COOLDOWN_S: u32 = 60;
/// Most events of an "N in T" rule.
pub const ALERT_COUNT_MAX: u32 = 100;
/// Longest "T" of an "N in T" rule, seconds.
pub const ALERT_WINDOW_MAX_S: u32 = 3600;
/// Longest cooldown, seconds.
pub const ALERT_COOLDOWN_MAX_S: u32 = 86_400;
/// Default minutes a camera must be unreachable before [`AlertProblem::Offline`] fires.
pub const ALERT_OFFLINE_MIN: u32 = 10;
/// Longest [`AlertRuleInput::offline_min`], minutes (one day).
pub const ALERT_OFFLINE_MAX_MIN: u32 = 1440;

/// A camera problem a rule can alert on ([`AlertRuleInput::problems`]) and that an alert
/// reports ([`AlertRecord::problem`]). One alert per episode and rule: `offline` once the
/// camera's stream and event source have been unreachable for the rule's
/// [`AlertRuleInput::offline_min`], `online` when it is reachable again after an `offline`
/// alert (implied by `offline` in a rule), `disk_full` when its recording stopped because the
/// recordings volume is full and the disk-full guard could free nothing more, `rotation` when
/// the free-space margin or the size cap of its recordings folder deleted its oldest
/// recordings (the episode ends after a day without such deletions), `limit_reached` when it
/// stopped recording at its own limit ([`LimitAction::Stop`]), `camera_restarted` when rynas
/// restarted it because it answered but its video was missing ([`Camera::auto_restart`]),
/// `restart_failed` when such a restart did not bring the video back (the camera refused the
/// command, or answered again without video for 10 minutes).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum AlertProblem {
    #[default]
    Offline,
    Online,
    DiskFull,
    Rotation,
    LimitReached,
    CameraRestarted,
    RestartFailed,
    #[serde(other)]
    Other,
}

impl AlertProblem {
    /// The problems a rule names (`online` comes with `offline`; `restart_failed` with
    /// `camera_restarted`).
    pub const RULE: [AlertProblem; 5] = [AlertProblem::Offline, AlertProblem::DiskFull, AlertProblem::Rotation, AlertProblem::LimitReached, AlertProblem::CameraRestarted];

    /// As the API and the index name it.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Offline => "offline",
            Self::Online => "online",
            Self::DiskFull => "disk_full",
            Self::Rotation => "rotation",
            Self::LimitReached => "limit_reached",
            Self::CameraRestarted => "camera_restarted",
            Self::RestartFailed => "restart_failed",
            Self::Other => "other",
        }
    }
}

/// `POST alerts/rules`, `PUT alerts/rules/{id}` (administrators): what fires an alert and
/// where it goes. A camera event qualifies when the rule is enabled, the camera and the kind
/// match, it starts or repeats (an event's end never fires) and the schedule contains its NAS
/// receive time. `count` qualifying events within `window_s` fire the alert (`count` 1: the
/// first one); for `cooldown_s` after an alert the same rule and camera only count the events
/// folded into it ([`AlertRecord::suppressed`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AlertRuleInput {
    pub name: String,
    #[serde(default = "yes")]
    pub enabled: bool,
    /// Empty: any camera event (not video loss, not a manual recording).
    #[serde(default)]
    pub kinds: Vec<EventKind>,
    /// Empty: every camera, present and future. A deleted camera is taken out of the list; a
    /// rule left without any is switched off.
    #[serde(default)]
    pub cameras: Vec<u64>,
    /// `None`: always.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schedule: Option<AlertSchedule>,
    /// N of "N in T", 1–[`ALERT_COUNT_MAX`].
    #[serde(default = "one")]
    pub count: u32,
    /// T of "N in T", seconds, 0–[`ALERT_WINDOW_MAX_S`] (ignored when `count` is 1).
    #[serde(default)]
    pub window_s: u32,
    /// 0–[`ALERT_COOLDOWN_MAX_S`].
    #[serde(default = "cooldown")]
    pub cooldown_s: u32,
    pub audience: AlertAudience,
    /// Push to the audience's paired devices (the rynas app).
    #[serde(default = "yes")]
    pub push: bool,
    /// Also to rynas' other notification targets (e-mail, ntfy, …) through the notification
    /// rules that name the category `surveillance`. They get the camera's name and the link,
    /// never the picture.
    #[serde(default)]
    pub notify: bool,
    /// Camera events fire it (`kinds`, `count`, `window_s`, `cooldown_s` and `schedule` apply
    /// to them). `false`: only the `problems`.
    #[serde(default = "yes")]
    pub events: bool,
    /// Camera problems it alerts on ([`AlertProblem::RULE`]), once per episode, whatever the
    /// schedule and the cooldown (cameras, audience, snoozes and channels apply).
    #[serde(default)]
    pub problems: Vec<AlertProblem>,
    /// Minutes unreachable before `offline` fires, 1–[`ALERT_OFFLINE_MAX_MIN`].
    #[serde(default = "offline_min")]
    pub offline_min: u32,
}

fn offline_min() -> u32 {
    ALERT_OFFLINE_MIN
}

fn one() -> u32 {
    1
}

fn cooldown() -> u32 {
    ALERT_COOLDOWN_S
}

impl Default for AlertRuleInput {
    fn default() -> Self {
        Self {
            name: String::new(),
            enabled: true,
            kinds: Vec::new(),
            cameras: Vec::new(),
            schedule: None,
            count: 1,
            window_s: 0,
            cooldown_s: ALERT_COOLDOWN_S,
            audience: AlertAudience::default(),
            push: true,
            notify: false,
            events: true,
            problems: Vec::new(),
            offline_min: ALERT_OFFLINE_MIN,
        }
    }
}

/// One rule (`GET alerts/rules`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct AlertRule {
    pub id: u64,
    #[serde(flatten)]
    pub rule: AlertRuleInput,
    #[serde(default)]
    pub created_ms: u64,
    /// The rule made with the first camera ("motion on any camera → administrators").
    #[serde(default)]
    pub default: bool,
}

/// `GET alerts/rules` (administrators).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct AlertRuleList {
    pub rules: Vec<AlertRule>,
}

/// The snooze choices (§12): 20 minutes, 1/2/4/8 hours, the rest of the day (until midnight
/// in the NAS's zone).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum SnoozePreset {
    #[default]
    M20,
    H1,
    H2,
    H4,
    H8,
    RestOfDay,
}

impl SnoozePreset {
    pub const ALL: [SnoozePreset; 6] = [Self::M20, Self::H1, Self::H2, Self::H4, Self::H8, Self::RestOfDay];

    /// The fixed length, seconds (`None`: the rest of the day, computed by the plugin).
    pub fn seconds(self) -> Option<u64> {
        match self {
            Self::M20 => Some(20 * 60),
            Self::H1 => Some(3600),
            Self::H2 => Some(2 * 3600),
            Self::H4 => Some(4 * 3600),
            Self::H8 => Some(8 * 3600),
            Self::RestOfDay => None,
        }
    }
}

/// `POST alerts/snoozes`: silence one camera (or all) for the asking user, for a preset or
/// until a time (at most 7 days ahead). `everyone` (administrators only): nobody gets the
/// camera's alerts meanwhile, on any channel. A new snooze of the same user, camera and scope
/// replaces the old one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct SnoozeInput {
    /// `None`: every camera.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub camera_id: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preset: Option<SnoozePreset>,
    /// Instead of a preset, Unix ms.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub until_ms: Option<u64>,
    #[serde(default)]
    pub everyone: bool,
}

/// Longest snooze, ms.
pub const SNOOZE_MAX_MS: u64 = 7 * 24 * 3600 * 1000;

/// One snooze in force.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct Snooze {
    pub id: u64,
    pub user: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub camera_id: Option<u64>,
    pub until_ms: u64,
    #[serde(default)]
    pub everyone: bool,
    pub created_ms: u64,
}

/// `GET alerts/snoozes`: the asking user's own snoozes and the ones for everyone, in force
/// (`DELETE alerts/snoozes/{id}`: its user, or an administrator for one for everyone).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct SnoozeList {
    pub snoozes: Vec<Snooze>,
}

/// What happened to an alert.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum AlertState {
    /// Waiting for rynasd to take it (rynasd reads the plugin's feed while the plugin runs).
    #[default]
    Pending,
    /// Handed to rynas' notifications.
    Sent,
    /// Every recipient had snoozed the camera (or a snooze for everyone): kept here only.
    Snoozed,
    /// Nobody of the audience has the `alerts` right on the camera, and no other target.
    NoRecipients,
    /// Not taken by rynasd within 10 minutes (rynasd not running): kept here only.
    Expired,
    #[serde(other)]
    Other,
}

/// One alert of the history (§12 "notification history").
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct AlertRecord {
    pub id: u64,
    /// `None`: the rule was deleted since.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rule_id: Option<u64>,
    /// The rule's name when it fired.
    #[serde(default)]
    pub rule: String,
    pub camera_id: u64,
    /// The camera's name when it fired.
    pub camera: String,
    pub kind: EventKind,
    /// The event that fired it, NAS receive time, Unix ms.
    pub at_ms: u64,
    /// Where playback of the moment starts (`at_ms` minus the camera's pre-roll).
    pub start_ms: u64,
    /// A snapshot is kept (`alerts/{id}/snapshot.jpg`).
    #[serde(default)]
    pub snapshot: bool,
    /// Qualifying events folded into it during the cooldown.
    #[serde(default)]
    pub suppressed: u32,
    pub state: AlertState,
    /// When rynasd took it (the last time, after a "send again").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sent_ms: Option<u64>,
    /// How many users it went to (the device push audience after rights and snoozes).
    #[serde(default)]
    pub recipients: u32,
    /// Times it was sent again.
    #[serde(default)]
    pub resent: u32,
    /// The moment in the timeline: `/surveillance/timeline?cam=<id>&t=<start_ms>`.
    pub link: String,
    /// A camera problem's alert (`kind` is then `other`); `None` for a camera event's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub problem: Option<AlertProblem>,
}

/// `GET alerts/history?before=&limit=&camera=`: newest first, cameras the user has the
/// `alerts` right on (administrators: all); `POST alerts/history/{id}/resend` sends it again
/// (administrators: to its first audience and targets; anyone else with the right: to their
/// own devices only).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct AlertHistory {
    pub alerts: Vec<AlertRecord>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_before: Option<u64>,
}

/// How [`EventCounts`] groups.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum CountBucket {
    #[default]
    Day,
    /// ISO weeks, Monday to Sunday.
    Week,
}

/// One day or week of [`EventCounts`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct CountRow {
    /// `YYYY-MM-DD` (a week: its Monday), NAS zone.
    pub day: String,
    pub start_ms: u64,
    /// Clips (review items: merged events).
    pub clips: u32,
    /// Camera events merged into them.
    pub events: u32,
    /// Clips per kind (a clip counts once per kind it saw), `[kind, n]`.
    #[serde(default)]
    pub kinds: Vec<(EventKind, u32)>,
    /// Alerts fired.
    #[serde(default)]
    pub alerts: u32,
    /// Clips the asking user has not reviewed.
    #[serde(default)]
    pub unreviewed: u32,
}

/// `GET events/counts?from=&to=&bucket=day|week` + [`ClipFilter`] keys (right `playback`;
/// at most 400 days): per day or week in the NAS's zone, oldest first, every bucket of the
/// range present (zeros included).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct EventCounts {
    pub zone: String,
    pub bucket: CountBucket,
    pub rows: Vec<CountRow>,
}

/// The MQTT client's settings (D-SV-MQTT; `GET`/`PUT mqtt`, administrators). The broker's
/// password is not here: rynasd seals it (`PUT /v1/surveillance/mqtt/secret`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MqttSettings {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub host: String,
    #[serde(default = "mqtt_port")]
    pub port: u16,
    /// MQTT over TLS (the broker's certificate checked against the system's roots).
    #[serde(default)]
    pub tls: bool,
    #[serde(default)]
    pub username: String,
    /// Prefix of every topic (`rynas/surveillance`).
    #[serde(default = "mqtt_base")]
    pub base_topic: String,
    /// Home Assistant's discovery messages.
    #[serde(default = "yes")]
    pub discovery: bool,
    #[serde(default = "mqtt_discovery")]
    pub discovery_prefix: String,
    /// The snapshot of each alert (and each motion start, at most every 10 s per camera) as a
    /// camera entity's picture (retained).
    #[serde(default = "yes")]
    pub snapshots: bool,
}

fn mqtt_port() -> u16 {
    1883
}

fn mqtt_base() -> String {
    "rynas/surveillance".into()
}

fn mqtt_discovery() -> String {
    "homeassistant".into()
}

impl Default for MqttSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            host: String::new(),
            port: mqtt_port(),
            tls: false,
            username: String::new(),
            base_topic: mqtt_base(),
            discovery: true,
            discovery_prefix: mqtt_discovery(),
            snapshots: true,
        }
    }
}

/// The MQTT client's state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum MqttState {
    #[default]
    Off,
    Connecting,
    Connected,
    Error,
}

/// `GET mqtt`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct MqttStatus {
    pub settings: MqttSettings,
    pub state: MqttState,
    /// Whether rynasd delivered a password.
    #[serde(default)]
    pub password_set: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since_ms: Option<u64>,
    /// Messages published since the plugin started.
    #[serde(default)]
    pub published: u64,
}

/// `PUT /v1/surveillance/mqtt/secret` (rynasd, administrators): the broker's password, sealed.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct MqttSecretInput {
    pub password: String,
}

impl std::fmt::Debug for MqttSecretInput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MqttSecretInput").field("password", &"***").finish()
    }
}

/// Answer of rynasd's MQTT secret routes: never the password.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct MqttSecretState {
    pub set: bool,
}

/// One incoming webhook (`GET webhooks`, administrators): an outside system (a doorbell, an
/// alarm panel, a home automation) posts an event for a camera to
/// `/api/v1/public/surveillance/hooks/<token>`, without a session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct Webhook {
    pub id: u64,
    pub name: String,
    pub camera_id: u64,
    pub kind: EventKind,
    pub created_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_ms: Option<u64>,
    #[serde(default)]
    pub uses: u64,
}

/// `POST webhooks` (administrators).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct WebhookInput {
    pub name: String,
    pub camera_id: u64,
    #[serde(default)]
    pub kind: EventKind,
}

/// Answer of `POST webhooks`: the token, shown this once (only its hash is kept).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct WebhookCreated {
    pub hook: Webhook,
    pub token: String,
    /// `/api/v1/public/surveillance/hooks/<token>`.
    pub path: String,
}

/// `GET webhooks`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct WebhookList {
    pub hooks: Vec<Webhook>,
}

/// Optional JSON body of a webhook call: without one, a pulse of the hook's kind. `active`
/// false ends a held event ("motion stopped").
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct WebhookCall {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active: Option<bool>,
}

/// Length of a webhook token (URL-safe characters, 192 random bits).
pub const WEBHOOK_TOKEN_LEN: usize = 32;

/// A device push's surveillance part ([`crate::devices::PushPayload::surveillance`]): the app
/// fetches the snapshot with its bearer (the plugin checks the user's rights again) and opens
/// playback at `start_ms`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct SurveillancePush {
    pub alert_id: u64,
    pub camera_id: u64,
    pub camera: String,
    pub kind: EventKind,
    pub at_ms: u64,
    pub start_ms: u64,
    /// `/api/v1/plugins/surveillance/alerts/<id>/snapshot.jpg`, empty without a snapshot.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub snapshot: String,
    /// The web page of the moment (`/surveillance/timeline?cam=…&t=…`).
    pub link: String,
    /// A camera problem's alert ([`AlertRecord::problem`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub problem: Option<AlertProblem>,
}

/// Contracts between rynasd and the plugin (root only on the plugin socket).
pub mod internal {
    use serde::{Deserialize, Serialize};

    /// Written by rynasd (root, 0644, replaced atomically), read by the plugin: who exists,
    /// their groups and who is an administrator. The per-camera rights are the plugin's
    /// (its `perm` table); the plugin joins the two on every request.
    pub const ACCESS_FILE: &str = "/run/rynas/surveillance/access.json";
    /// rynasd's sealed credentials, below its state folder (`<state>/surveillance/`).
    pub const SECRETS_FILE: &str = "secrets.json";
    /// `POST`: read [`ACCESS_FILE`] again.
    pub const INTERNAL_SYNC: &str = "/v1/plugins/surveillance/internal/sync";
    /// `POST` [`SecretsDelivery`]: the credentials, unsealed, kept in RAM only. Answers
    /// [`SecretsAck`].
    pub const INTERNAL_SECRETS: &str = "/v1/plugins/surveillance/internal/secrets";
    /// `POST` [`ProbeRequest`]: a probe with credentials in the body, used once. Answers
    /// [`super::ProbeResult`].
    pub const INTERNAL_PROBE: &str = "/v1/plugins/surveillance/internal/probe";
    /// `POST` [`DiscoverRequest`]: WS-Discovery from the port rynasd opened. Answers
    /// [`super::DiscoveryResult`].
    pub const INTERNAL_DISCOVER: &str = "/v1/plugins/surveillance/internal/discover";
    /// Written by rynasd (root, 0644, replaced atomically), read by the plugin at its start
    /// and on [`INTERNAL_SYNC`]: the recordings folder ([`StorageFile`]). Rewritten at
    /// rynasd's start from its own state (`<state>/surveillance/storage.json`).
    pub const STORAGE_FILE: &str = "/run/rynas/surveillance/storage.json";

    /// One user of [`ACCESS_FILE`].
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
    pub struct AccessUser {
        pub name: String,
        #[serde(default)]
        pub groups: Vec<String>,
        #[serde(default)]
        pub admin: bool,
    }

    /// [`ACCESS_FILE`].
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
    pub struct AccessFile {
        /// Grows at every write: the plugin skips a file it already applied.
        pub revision: u64,
        pub users: Vec<AccessUser>,
    }

    /// One camera's credentials, unsealed (only on the plugin socket).
    #[derive(Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
    pub struct CameraSecret {
        pub camera_id: u64,
        pub username: String,
        pub password: String,
        /// When rynasd stored these credentials, Unix ms (0: unknown). The plugin keeps a
        /// full delivery's entry for a camera whose address changed only when it is newer
        /// than the change (credentials set again while the plugin was not running).
        #[serde(default)]
        pub updated_ms: u64,
    }

    impl std::fmt::Debug for CameraSecret {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("CameraSecret").field("camera_id", &self.camera_id).field("username", &self.username).field("password", &"***").finish()
        }
    }

    /// Body of [`INTERNAL_SECRETS`]. `full`: these are all of them (the plugin forgets the
    /// others; at the plugin's start and after a sync); otherwise only the changed ones, and
    /// `removed` the cameras whose credentials were deleted.
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
    pub struct SecretsDelivery {
        pub full: bool,
        #[serde(default)]
        pub secrets: Vec<CameraSecret>,
        #[serde(default)]
        pub removed: Vec<u64>,
    }

    /// Answer of [`INTERNAL_SECRETS`]: camera ids the plugin does not know (deleted cameras):
    /// rynasd drops their sealed entries. The plugin never calls rynasd, so this is how a
    /// deleted camera's credentials leave rynasd's state.
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
    pub struct SecretsAck {
        #[serde(default)]
        pub unknown: Vec<u64>,
    }

    /// [`STORAGE_FILE`]: where recordings go. rynasd created the folder (`@surveillance`, a
    /// btrfs subvolume with NOCOW, or a plain folder on another file system), gave the plugin
    /// user rw on it and let the plugin's unit write it (`ReadWritePaths` drop-in).
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
    pub struct StorageFile {
        /// Grows at every write.
        pub revision: u64,
        /// The recordings folder, absolute (`/volume1/@surveillance`).
        pub path: String,
        /// The volume's name (`volume1`).
        #[serde(default)]
        pub volume: String,
        /// Every recordings folder, the first one being `path` above (a file written before
        /// several folders existed has none: `path` is then folder 1, with the default
        /// margin and no cap).
        #[serde(default)]
        pub folders: Vec<super::StorageFolder>,
    }

    impl StorageFile {
        /// The folders, with the old single-folder form read as folder 1.
        pub fn all(&self) -> Vec<super::StorageFolder> {
            if !self.folders.is_empty() || self.path.is_empty() {
                return self.folders.clone();
            }
            vec![super::StorageFolder { id: 1, volume: self.volume.clone(), path: self.path.clone(), ..Default::default() }]
        }
    }

    /// Body of [`INTERNAL_PROBE`].
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
    pub struct ProbeRequest {
        pub address: super::CameraAddress,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub control: Option<super::CameraDriver>,
        /// From the test request, or rynasd's stored ones for `camera_id`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub credentials: Option<CameraSecret>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub camera_id: Option<u64>,
    }

    /// Body of [`INTERNAL_DISCOVER`]: the request plus the UDP port rynasd opened replies to.
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
    pub struct DiscoverRequest {
        #[serde(flatten)]
        pub request: super::DiscoveryRequest,
        /// The local UDP port the probe must be sent from.
        pub port: u16,
    }

    // --- V5: the alerts feed and the MQTT password ----------------------------------------

    /// `GET`: the alerts feed (§11 "notify relay"), NDJSON, one [`FeedMsg`] per line, open as
    /// long as rynasd reads it (one reader: a new connection ends the older one). rynasd opens
    /// it while the plugin's unit is active (never to wake it); the plugin sends a
    /// [`FeedMsg::Hello`] first, then each alert not taken yet (pending ones up to 10 minutes
    /// old), then new ones as they fire. The stream is not counted as the plugin's activity and
    /// ends when the plugin stops.
    pub const INTERNAL_FEED: &str = "/v1/plugins/surveillance/internal/feed";
    /// `POST` [`MqttSecretDelivery`]: the broker's password, unsealed, RAM only (at the
    /// plugin's start, with the credentials, and on change). Answers 204.
    pub const INTERNAL_MQTT_SECRET: &str = "/v1/plugins/surveillance/internal/mqtt-secret";

    /// One line of [`INTERNAL_FEED`].
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(tag = "type", rename_all = "snake_case")]
    pub enum FeedMsg {
        Hello { version: String },
        Alert(AlertNotice),
        /// The plugin stops (idle exit, SIGTERM): rynasd does not reconnect until the unit
        /// starts again (a connection would start it).
        Bye,
    }

    /// An alert for rynas' notifications. rynasd stores it as a notification (category
    /// `surveillance`, code `surveillance.motion`, key `surveillance:alert:<id>`; `resend`
    /// stores it again even when the key was just seen), sends it to the other targets through
    /// the notification rules naming the category when `notify`, and pushes it to the devices
    /// of `recipients` when `push` (rules aside: the plugin already applied its rules, rights
    /// and snoozes; a device of anyone else never gets it).
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
    pub struct AlertNotice {
        pub alert_id: u64,
        pub camera_id: u64,
        pub camera: String,
        pub kind: super::EventKind,
        pub at_ms: u64,
        pub start_ms: u64,
        #[serde(default)]
        pub rule: String,
        /// Users whose devices get the push: the rule's audience with the `alerts` right on
        /// the camera, minus their snoozes.
        #[serde(default)]
        pub recipients: Vec<String>,
        #[serde(default)]
        pub push: bool,
        #[serde(default)]
        pub notify: bool,
        #[serde(default)]
        pub resend: bool,
        /// Events folded into it so far.
        #[serde(default)]
        pub suppressed: u32,
        #[serde(default)]
        pub snapshot: bool,
        /// [`super::AlertRecord::link`].
        pub link: String,
        /// [`super::AlertRecord::problem`].
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub problem: Option<super::AlertProblem>,
    }

    /// Body of [`INTERNAL_MQTT_SECRET`]. `None`: no password stored.
    #[derive(Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
    pub struct MqttSecretDelivery {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub password: Option<String>,
    }

    impl std::fmt::Debug for MqttSecretDelivery {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("MqttSecretDelivery").field("password", &self.password.as_ref().map(|_| "***")).finish()
        }
    }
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
        assert_eq!((c.level, c.rights), (HealthLevel::Off, CameraRights::default()));
    }

    #[test]
    fn overrides_win_over_the_defaults() {
        let g = Settings::default();
        assert_eq!((g.pre_s, g.post_s, g.keep_days, g.audio, g.record_mode), (5, 5, 30, false, RecordMode::Events));
        let o = SettingsOverride { pre_s: Some(10), keep_days: Some(0), event_source: Some(EventSourceChoice::Polling), ..Default::default() };
        let e = g.with(&o);
        assert_eq!((e.pre_s, e.post_s, e.keep_days, e.event_source), (10, 5, 0, EventSourceChoice::Polling));
        // an empty override is the defaults, and serializes to nothing
        assert_eq!(g.with(&SettingsOverride::default()), g);
        assert_eq!(serde_json::to_string(&SettingsOverride::default()).unwrap(), "{}");
    }

    #[test]
    fn drivers_map_to_choices() {
        assert_eq!(EventDriver::Isapi.choice(), EventSourceChoice::VendorStream);
        assert_eq!(EventDriver::FoscamPoll.choice(), EventSourceChoice::Polling);
        assert_eq!(EventDriver::HttpPush.choice(), EventSourceChoice::Push);
        assert_eq!(serde_json::to_string(&EventSourceChoice::OnvifPullpoint).unwrap(), r#""onvif_pullpoint""#);
    }

    #[test]
    fn camera_input_reads_minimal_and_refuses_unknown_fields() {
        let i: CameraInput = serde_json::from_str(r#"{"name":"Door","address":{"host":"192.0.2.10"}}"#).unwrap();
        assert_eq!((i.address.http_port, i.control, i.events), (80, CameraDriver::None, EventSourceChoice::Auto));
        // a password never travels in a camera body
        assert!(serde_json::from_str::<CameraInput>(r#"{"name":"D","address":{"host":"h"},"password":"x"}"#).is_err());
    }

    #[test]
    fn unknown_codecs_and_kinds_read_as_other() {
        assert_eq!(serde_json::from_str::<VideoCodec>(r#""av1""#).unwrap(), VideoCodec::Unknown);
        assert_eq!(serde_json::from_str::<EventKind>(r#""face""#).unwrap(), EventKind::Other);
        assert_eq!(serde_json::to_string(&EventKind::VideoLoss).unwrap(), r#""video_loss""#);
    }

    #[test]
    fn secrets_never_print() {
        let s = CameraSecretInput { username: "admin".into(), password: "hunter22".into() };
        assert!(!format!("{s:?}").contains("hunter22"));
        let s = internal::CameraSecret { camera_id: 1, username: "admin".into(), password: "hunter22".into(), updated_ms: 0 };
        assert!(!format!("{s:?}").contains("hunter22"));
    }

    #[test]
    fn rights_union_and_any() {
        let live = CameraRights { live: true, ..Default::default() };
        let alerts = CameraRights { alerts: true, ..Default::default() };
        let u = live.union(alerts);
        assert!(u.live && u.alerts && !u.manage && u.any());
        assert!(!CameraRights::default().any());
        assert!(CameraRights::ALL.union(CameraRights::default()).manage);
        let e: PermissionEntry = serde_json::from_str(r#"{"kind":"group","name":"family","rights":{"live":true}}"#).unwrap();
        assert_eq!((e.camera_id, e.kind, e.rights), (None, crate::PrincipalKind::Group, live));
    }

    #[test]
    fn discover_request_flattens() {
        let d = internal::DiscoverRequest { request: DiscoveryRequest { host: Some("192.0.2.9".into()), ..Default::default() }, port: 40000 };
        let v = serde_json::to_value(&d).unwrap();
        assert_eq!(v["host"], "192.0.2.9");
        assert_eq!(v["port"], 40000);
    }
}
