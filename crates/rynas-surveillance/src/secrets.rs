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
//! [`SecretStore::apply`] answers which cameras changed; `crate::api::internal` restarts their
//! event sources. Nothing holding a password derives `Debug`.
//!
//! [`CameraErrorCode::NoCredentials`]: rynas_api_types::surveillance::CameraErrorCode::NoCredentials

use std::collections::HashMap;
use std::sync::RwLock;

use rynas_api_types::surveillance::internal::{CameraSecret, SecretsAck, SecretsDelivery};
use zeroize::Zeroizing;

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
    /// and not kept. Returns the ack and the cameras whose credentials changed (added, replaced
    /// by different ones, or removed), sorted.
    pub fn apply(&self, delivery: SecretsDelivery, known: &dyn Fn(u64) -> bool) -> (SecretsAck, Vec<u64>) {
        let SecretsDelivery { full, secrets, removed } = delivery;
        let mut unknown = Vec::new();
        let mut incoming: HashMap<u64, Credentials> = HashMap::with_capacity(secrets.len());
        for s in secrets {
            let CameraSecret { camera_id, username, password, .. } = s;
            // moved, not copied: the heap copy is wiped when the Zeroizing drops
            let password = Zeroizing::new(password);
            if known(camera_id) {
                incoming.insert(camera_id, Credentials { username, password });
            } else {
                unknown.push(camera_id);
            }
        }
        let same = |a: &Credentials, b: &Credentials| a.username == b.username && *a.password == *b.password;
        let mut changed = Vec::new();
        let mut map = self.map.write().unwrap_or_else(|e| e.into_inner());
        if full {
            changed.extend(map.keys().copied().filter(|id| !incoming.contains_key(id)));
        } else {
            for id in removed {
                if map.remove(&id).is_some() {
                    changed.push(id);
                }
            }
        }
        for (id, c) in &incoming {
            if map.get(id).is_none_or(|old| !same(old, c)) {
                changed.push(*id);
            }
        }
        if full {
            *map = incoming;
        } else {
            map.extend(incoming);
        }
        drop(map);
        unknown.sort_unstable();
        unknown.dedup();
        changed.sort_unstable();
        changed.dedup();
        (SecretsAck { unknown }, changed)
    }

    /// Forgets a camera's credentials (the camera was deleted); whether it had some.
    pub fn forget(&self, camera: u64) -> bool {
        self.map.write().unwrap_or_else(|e| e.into_inner()).remove(&camera).is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn secret(id: u64, user: &str, pw: &str) -> CameraSecret {
        CameraSecret { camera_id: id, username: user.into(), password: pw.into(), updated_ms: 0 }
    }

    #[test]
    fn deliveries_replace_add_remove_and_report_unknown_cameras() {
        let s = SecretStore::default();
        let known = |id: u64| id < 10;
        let (ack, changed) = s.apply(SecretsDelivery { full: true, secrets: vec![secret(1, "a", "p1"), secret(2, "b", "p2"), secret(42, "x", "px")], removed: vec![] }, &known);
        assert_eq!((ack.unknown, changed), (vec![42], vec![1, 2]));
        assert_eq!(&*s.get(1).unwrap().password, "p1");
        assert!(!s.has(42));
        // the same again: nothing changed
        let (_, changed) = s.apply(SecretsDelivery { full: true, secrets: vec![secret(1, "a", "p1"), secret(2, "b", "p2")], removed: vec![] }, &known);
        assert!(changed.is_empty());
        // a partial delivery: one replaced, one removed, one added
        let (ack, changed) = s.apply(SecretsDelivery { full: false, secrets: vec![secret(1, "a", "new"), secret(3, "c", "p3")], removed: vec![2, 7] }, &known);
        assert_eq!((ack.unknown, changed), (vec![], vec![1, 2, 3]));
        assert_eq!(&*s.get(1).unwrap().password, "new");
        assert!(!s.has(2) && s.has(3));
        // a full delivery forgets the cameras it does not name
        let (_, changed) = s.apply(SecretsDelivery { full: true, secrets: vec![secret(3, "c", "p3")], removed: vec![] }, &known);
        assert_eq!(changed, vec![1]);
        assert!(!s.has(1) && s.has(3));
        assert!(s.forget(3) && !s.forget(3));
        assert!(!format!("{s:?}").contains("p3"));
    }
}
