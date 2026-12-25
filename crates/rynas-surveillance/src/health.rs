//! The health indicator per camera (§4.2 "must"): connected, events arriving, last event, last
//! recording, quiet too long, stream bitrate and fps, last error, events lost since. Computed in
//! RAM from the event source's status and its events; nothing written to disk while idle (the
//! learned "usual gap" goes to the index only when an event row is written anyway, V2).
//!
//! **Owner: work package F.**
//!
//! "Quiet too long": with the effective `quiet_warn_h` above 0, more than that many hours
//! without an event; with 0 (learned), more than [`QUIET_FACTOR`] times the camera's usual
//! longest gap between events over the last [`LEARN_WINDOW_MS`] (at least [`MIN_QUIET_MS`]),
//! once it has [`MIN_HISTORY`] events; before that, one day ([`FIRST_DAY_MS`]) since the last
//! event, or since the source first subscribed when it never produced one (Foscam A's case).
//! Re-evaluated on reads ([`Tracker::refresh`]), never on a timer. `last_recording_ms` stays
//! empty until recording lands (V2).
//!
//! The quiet rule is rynas' own (the maintainer's requirement, §4.2): the projects checked on
//! 2026-12-13 have no equivalent: Frigate's `CameraWatchdog` (`frigate/video/ffmpeg.py`) only
//! watches frames ("No frames received ... in 20 seconds"), Home Assistant's ONVIF and Reolink
//! integrations only mark events stale when a subscription breaks. The factor, floor and
//! one-day start are therefore settings-free starting values, overridable per camera through
//! `quiet_warn_h` (D-SV-FLEX).

use std::collections::VecDeque;

use rynas_api_types::surveillance::{CameraError, CameraHealth, CameraState, EventDriver, EventKind, HealthLevel, SetupFinding};

use crate::drivers::{NormalizedEvent, SourceStatus};

/// A source with no sign of life for this long no longer counts as "events arriving".
/// References (checked 2026-12-13): Home Assistant's ONVIF integration long-polls
/// `PullMessages` with a 60 s timeout and bounds a subscription attempt at "90 * 2 = 180
/// seconds" (`homeassistant/components/onvif/event_manager.py`, `PULLPOINT_POLL_TIME`,
/// `SUBSCRIPTION_RENEW_INTERVAL`); pyHik, behind HA's `hikvision` integration, restarts the
/// ISAPI alert stream after 300 s without a message (`pyhik/hikvision.py`, `Watchdog(300.0)`).
/// 180 s = three PullPoint answers missed, within pyHik's window.
pub const ALIVE_MS: u64 = 180_000;
/// How far back the usual gap is learned.
pub const LEARN_WINDOW_MS: u64 = 7 * 86_400_000;
/// Event starts kept for learning.
const LEARN_MAX: usize = 512;
/// Starts closer than this are one event (pulses of the same motion).
const SAME_EVENT_MS: u64 = 60_000;
/// Starts needed before the learned gap is used.
pub const MIN_HISTORY: usize = 3;
/// The warning comes after this multiple of the usual longest gap.
pub const QUIET_FACTOR: u64 = 2;
/// The learned threshold is never shorter than this.
pub const MIN_QUIET_MS: u64 = 3_600_000;
/// Threshold without a history.
pub const FIRST_DAY_MS: u64 = 86_400_000;

/// The indicator's colour from the rest of the health record.
pub fn level(h: &CameraHealth) -> HealthLevel {
    match h.state {
        CameraState::Disabled => HealthLevel::Off,
        CameraState::Offline => HealthLevel::Error,
        CameraState::Connecting => HealthLevel::Warning,
        CameraState::Online if !h.connected => HealthLevel::Error,
        CameraState::Online => {
            if h.quiet_too_long || h.events_lost_since_ms.is_some() || !h.findings.is_empty() || h.last_error.is_some() {
                HealthLevel::Warning
            } else {
                HealthLevel::Ok
            }
        }
    }
}

/// Health of one camera, updated from its source (RAM only).
#[derive(Debug, Clone, Default)]
pub struct Tracker {
    pub health: CameraHealth,
    /// Kinds started and not ended (sources that never report an end leave theirs here).
    active: Vec<EventKind>,
    /// Event starts (NAS ms), oldest first, for the learned gap.
    starts: VecDeque<u64>,
    /// When the source first subscribed (the "never produced an event" clock).
    watching_since_ms: Option<u64>,
    last_alive_ms: Option<u64>,
}

impl Tracker {
    /// The source `driver` is being started.
    pub fn start(&mut self, driver: EventDriver) {
        let h = &mut self.health;
        h.event_driver = driver;
        h.state = CameraState::Connecting;
        h.connected = false;
        h.events_arriving = false;
    }

    /// An event arrived.
    pub fn event(&mut self, e: &NormalizedEvent) {
        let t = e.received_at_ms;
        // "no motion" without a start before it is no event: ONVIF cameras say it on every
        // subscribe and renew, and a camera whose detection is off would never look quiet
        let ends = self.active.iter().position(|k| *k == e.kind);
        if e.active || ends.is_some() {
            self.health.last_event_ms = self.health.last_event_ms.max(Some(t));
        }
        match (e.active, ends) {
            (true, None) => self.active.push(e.kind),
            (false, Some(i)) => {
                self.active.swap_remove(i);
            }
            _ => {}
        }
        self.last_alive_ms = Some(self.last_alive_ms.map_or(t, |l| l.max(t)));
        if e.active && self.starts.back().is_none_or(|&l| t.saturating_sub(l) >= SAME_EVENT_MS) {
            self.starts.push_back(t);
        }
        while self.starts.len() > 1 && self.starts.front().is_some_and(|&f| t.saturating_sub(f) > LEARN_WINDOW_MS) {
            self.starts.pop_front();
        }
        while self.starts.len() > LEARN_MAX {
            self.starts.pop_front();
        }
    }

    /// The source's state changed.
    pub fn source_status(&mut self, s: &SourceStatus, now_ms: u64) {
        let h = &mut self.health;
        h.connected = s.subscribed;
        h.state = if s.subscribed {
            CameraState::Online
        } else if s.error.is_some() {
            CameraState::Offline
        } else {
            CameraState::Connecting
        };
        if s.last_alive_ms.is_some() {
            self.last_alive_ms = s.last_alive_ms;
        }
        h.events_lost_since_ms = s.down_since_ms;
        h.last_error = s.error.clone();
        if s.subscribed && self.watching_since_ms.is_none() {
            self.watching_since_ms = Some(s.last_alive_ms.unwrap_or(now_ms));
        }
    }

    /// The source ended while the camera is still wanted (`error`: why); events are lost from
    /// now on if it was connected.
    pub fn stopped(&mut self, error: Option<CameraError>, now_ms: u64) {
        let h = &mut self.health;
        if h.connected && h.events_lost_since_ms.is_none() {
            h.events_lost_since_ms = Some(now_ms);
        }
        h.connected = false;
        h.events_arriving = false;
        h.state = CameraState::Offline;
        h.last_error = error;
    }

    /// The camera runs without an event source by choice (continuous or manual recording).
    pub fn without_events(&mut self) {
        let h = &mut self.health;
        h.event_driver = EventDriver::None;
        h.state = CameraState::Online;
        h.connected = true;
        h.events_arriving = false;
        h.events_lost_since_ms = None;
        h.last_error = None;
    }

    /// The camera is off: nothing talks to it (the last event and the findings stay).
    pub fn disabled(&mut self) {
        let h = &mut self.health;
        h.state = CameraState::Disabled;
        h.connected = false;
        h.events_arriving = false;
        h.events_lost_since_ms = None;
        h.last_error = None;
        h.quiet_too_long = false;
        self.watching_since_ms = None;
    }

    /// The findings of a probe or check that read the camera at `at_ms`.
    pub fn set_findings(&mut self, f: Vec<SetupFinding>, at_ms: u64) {
        self.health.findings = f;
        self.health.findings_checked_ms = Some(at_ms);
    }

    /// The usual longest gap between events, once there is a history.
    pub fn usual_gap_ms(&self) -> Option<u64> {
        if self.starts.len() < MIN_HISTORY {
            return None;
        }
        self.starts.iter().zip(self.starts.iter().skip(1)).map(|(a, b)| b - a).max()
    }

    /// After how long without events the camera counts as quiet too long.
    pub fn quiet_limit_ms(&self, quiet_warn_h: u32) -> u64 {
        if quiet_warn_h > 0 {
            return u64::from(quiet_warn_h) * 3_600_000;
        }
        match self.usual_gap_ms() {
            Some(g) => (g.saturating_mul(QUIET_FACTOR)).max(MIN_QUIET_MS),
            None => FIRST_DAY_MS,
        }
    }

    /// Re-evaluates "events arriving", "quiet too long" and the colour at `now_ms` (called on
    /// reads, never on a timer); `quiet_warn_h` is the camera's effective setting.
    pub fn refresh(&mut self, now_ms: u64, quiet_warn_h: u32) {
        let limit = self.quiet_limit_ms(quiet_warn_h);
        let usual = self.usual_gap_ms();
        // never from before the camera was watched (again): one enabled after a month off is
        // not quiet at once
        let since = self.health.last_event_ms.max(self.watching_since_ms);
        let alive = self.last_alive_ms.is_none_or(|a| now_ms.saturating_sub(a) <= ALIVE_MS);
        let h = &mut self.health;
        let watching = h.state != CameraState::Disabled && h.event_driver != EventDriver::None;
        h.events_arriving = watching && h.connected && alive;
        h.usual_gap_s = usual.map(|g| g / 1000);
        h.quiet_too_long = watching && since.is_some_and(|s| now_ms.saturating_sub(s) > limit);
        h.level = level(h);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rynas_api_types::surveillance::CameraErrorCode;

    const H: u64 = 3_600_000;

    fn ev(t: u64, active: bool) -> NormalizedEvent {
        NormalizedEvent { camera: 1, kind: EventKind::Motion, active, topic: "VMD".into(), raw: String::new(), received_at_ms: t, camera_time: None, pulse: false }
    }

    fn online(t: &mut Tracker, at: u64) {
        t.start(EventDriver::Isapi);
        t.source_status(&SourceStatus { subscribed: true, last_alive_ms: Some(at), ..Default::default() }, at);
    }

    #[test]
    fn colours() {
        let mut h = CameraHealth::default();
        assert_eq!(level(&h), HealthLevel::Off);
        h.state = CameraState::Online;
        h.connected = true;
        assert_eq!(level(&h), HealthLevel::Ok);
        h.quiet_too_long = true;
        assert_eq!(level(&h), HealthLevel::Warning);
        h.state = CameraState::Offline;
        assert_eq!(level(&h), HealthLevel::Error);
    }

    #[test]
    fn connected_arriving_and_lost() {
        let mut t = Tracker::default();
        t.start(EventDriver::Isapi);
        t.refresh(0, 0);
        assert_eq!((t.health.state, t.health.level), (CameraState::Connecting, HealthLevel::Warning));
        online(&mut t, 1000);
        t.event(&ev(2000, true));
        t.refresh(3000, 0);
        assert!(t.health.connected && t.health.events_arriving);
        assert_eq!((t.health.last_event_ms, t.health.level), (Some(2000), HealthLevel::Ok));
        // no sign of life for longer than ALIVE_MS: connected, but nothing arrives
        t.refresh(2000 + ALIVE_MS + 1, 0);
        assert!(!t.health.events_arriving);
        // the source goes down: lost since then, red
        t.source_status(&SourceStatus { down_since_ms: Some(5000), error: Some(CameraError { code: CameraErrorCode::Unreachable, ..Default::default() }), ..Default::default() }, 6000);
        t.refresh(6000, 0);
        assert_eq!((t.health.state, t.health.events_lost_since_ms, t.health.level), (CameraState::Offline, Some(5000), HealthLevel::Error));
        // a source that ends without saying when: lost from its end
        let mut t = Tracker::default();
        online(&mut t, 0);
        t.stopped(None, 7000);
        assert_eq!(t.health.events_lost_since_ms, Some(7000));
        t.disabled();
        t.refresh(8000, 0);
        assert_eq!((t.health.level, t.health.events_lost_since_ms), (HealthLevel::Off, None));
    }

    #[test]
    fn quiet_too_long_by_setting_by_history_and_never() {
        // never an event: one day after the source subscribed
        let mut t = Tracker::default();
        online(&mut t, 0);
        t.refresh(FIRST_DAY_MS, 0);
        assert!(!t.health.quiet_too_long);
        t.refresh(FIRST_DAY_MS + 1, 0);
        assert!(t.health.quiet_too_long && t.health.level == HealthLevel::Warning);
        // "no motion" repeated by the camera is no event
        t.event(&ev(FIRST_DAY_MS, false));
        t.refresh(FIRST_DAY_MS + 1, 0);
        assert!(t.health.quiet_too_long && t.health.last_event_ms.is_none());
        // a fixed threshold
        t.refresh(5 * H, 4);
        assert!(t.health.quiet_too_long);
        t.refresh(3 * H, 4);
        assert!(!t.health.quiet_too_long);

        // learned: events every 2 h, pulses within a minute are one event
        let mut t = Tracker::default();
        online(&mut t, 0);
        for i in 0..5 {
            t.event(&ev(i * 2 * H, true));
            t.event(&ev(i * 2 * H + 10_000, true));
            t.event(&ev(i * 2 * H + 20_000, false));
        }
        assert_eq!(t.usual_gap_ms(), Some(2 * H));
        let last = 8 * H + 20_000;
        t.refresh(last + 4 * H, 0);
        assert!(!t.health.quiet_too_long);
        assert_eq!(t.health.usual_gap_s, Some(2 * H / 1000));
        t.refresh(last + 4 * H + 1, 0);
        assert!(t.health.quiet_too_long);
        // a disabled camera is never quiet
        t.disabled();
        t.refresh(last + 100 * H, 0);
        assert!(!t.health.quiet_too_long);
        // enabled again: the quiet time counts from then, not from the old last event
        online(&mut t, last + 100 * H);
        t.refresh(last + 104 * H, 0);
        assert!(!t.health.quiet_too_long);
        t.refresh(last + 104 * H + 1, 0);
        assert!(t.health.quiet_too_long);
    }
}
