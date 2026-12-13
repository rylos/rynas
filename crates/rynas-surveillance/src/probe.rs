//! A capability probe across drivers: measures the clock offset pre-auth, tries the probes of
//! [`crate::drivers::probes`] (or only the asked one), merges identity, streams and event offers
//! into one [`ProbeResult`] with the recommended event driver
//! ([`crate::camera::supervisor::pick`]) and the setup findings (long GOP against the effective
//! pre-roll, clock offset above 2 s, no sub stream, no event source). Read-only on the camera.
//!
//! Used by `POST cameras/{id}/probe` (stored credentials) and by rynasd's test before save
//! (`internal/probe`, credentials in the body, used once and dropped).
//!
//! **Owner: work package F.**

use rynas_api_types::surveillance::{CameraDriver, ProbeResult, Settings};

use crate::drivers::CameraTarget;
use crate::drivers::http::HttpClient;

/// Probes `target`. Todo (F): the merge described above; a driver's failure is kept as the
/// result's error only when no driver answered.
pub async fn probe(http: &HttpClient, target: &CameraTarget, only: Option<CameraDriver>, settings: &Settings) -> ProbeResult {
    let _ = (http, target, only, settings);
    ProbeResult { error: Some(crate::drivers::DriverError::NotImplemented("camera probe").to_api()), ..Default::default() }
}
