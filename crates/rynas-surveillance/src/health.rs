//! The health indicator per camera (§4.2 "must"): connected, events arriving, last event, last
//! recording, quiet too long, stream bitrate and fps, last error, events lost since. Computed in
//! RAM from the event source's status and its events; nothing written to disk while idle (the
//! learned "usual gap" goes to the index only when an event row is written anyway, V2).
//!
//! **Owner: work package F.**
//!
//! Todo (F): [`Tracker::event`], [`Tracker::source_status`] and the quiet-too-long rule: warn
//! when the time since the last event exceeds `quiet_warn_h` hours, or (0 = learned) a multiple
//! of the camera's usual longest gap over the last days, once the camera has a history (a camera
//! that never produced an event warns after one day: Foscam A's case).

use rynas_api_types::surveillance::{CameraHealth, CameraState, HealthLevel};

use crate::drivers::{NormalizedEvent, SourceStatus};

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

/// Health of one camera, updated from its source. Todo (F).
#[derive(Debug, Default)]
pub struct Tracker {
    pub health: CameraHealth,
}

impl Tracker {
    /// An event arrived. Todo (F).
    pub fn event(&mut self, e: &NormalizedEvent) {
        let _ = e;
    }

    /// The source's state changed. Todo (F).
    pub fn source_status(&mut self, s: &SourceStatus) {
        let _ = s;
    }

    /// Re-evaluates "quiet too long" at `now_ms` (called on reads, never on a timer). Todo (F).
    pub fn refresh(&mut self, now_ms: u64) {
        let _ = now_ms;
        self.health.level = level(&self.health);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
