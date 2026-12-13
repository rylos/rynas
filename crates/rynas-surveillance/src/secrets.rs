//! Camera credentials, in RAM only (D-SV-SECFLOW, §11): rynasd seals them with its age key in
//! its own state and delivers them unsealed over this socket (`POST internal/secrets`, root
//! only) at the plugin's start (rynasd's first request after a socket activation) and on every
//! change. They never reach the index, a log, an export or an API answer; passwords are wiped
//! on drop ([`Credentials`] holds a `Zeroizing` string). After a restart the plugin has none
//! until rynasd delivers them again: cameras then show [`CameraErrorCode::NoCredentials`].
//!
//! **Owner: work package E** (with `crate::access`, `crate::api::internal` and rynasd's
//! `surveillance_plugin.rs`).
//!
//! Todo (E): [`SecretStore::apply`]; tell the supervisor which cameras changed; never derive
//! `Debug` on anything holding a password.
//!
//! [`CameraErrorCode::NoCredentials`]: rynas_api_types::surveillance::CameraErrorCode::NoCredentials

use std::collections::HashMap;
use std::sync::RwLock;

use rynas_api_types::surveillance::internal::{SecretsAck, SecretsDelivery};

use crate::drivers::Credentials;

/// The delivered credentials, by camera id.
#[derive(Default)]
pub struct SecretStore {
    map: RwLock<HashMap<u64, Credentials>>,
}

impl std::fmt::Debug for SecretStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SecretStore").field("cameras", &self.map.read().map(|m| m.len()).unwrap_or(0)).finish()
    }
}

impl SecretStore {
    /// A camera's credentials.
    pub fn get(&self, camera: u64) -> Option<Credentials> {
        self.map.read().unwrap_or_else(|e| e.into_inner()).get(&camera).cloned()
    }

    /// Whether a camera has credentials.
    pub fn has(&self, camera: u64) -> bool {
        self.map.read().unwrap_or_else(|e| e.into_inner()).contains_key(&camera)
    }

    /// Applies a delivery: `full` replaces everything, otherwise adds/replaces and removes.
    /// `known` tells which camera ids exist; the others are answered in [`SecretsAck::unknown`]
    /// and not kept. Returns the ack and the cameras whose credentials changed. Todo (E).
    pub fn apply(&self, delivery: SecretsDelivery, known: &dyn Fn(u64) -> bool) -> (SecretsAck, Vec<u64>) {
        let _ = (delivery, known);
        (SecretsAck::default(), Vec::new())
    }
}
