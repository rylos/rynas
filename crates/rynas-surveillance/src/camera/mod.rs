//! The camera registry: every configured camera with its live state, in RAM, loaded from the
//! index at start and kept in step with every change the API makes (the API writes the index
//! first, then the registry). Nothing here is written to disk while idle: health, walk tests and
//! measured stream values stay in RAM (§4.2, D-SV-IDLE).
//!
//! **Owner: work package F** (with [`supervisor`], [`rights`], [`store`], `crate::health`,
//! `crate::probe` and `crate::api::cameras`/`crate::api::settings`).
//!
//! Todo (F):
//! - [`store`]: camera CRUD on `surv.db` (`camera`, `stream`, `camera_setting`,
//!   `setting_default`, `perm`), a schema migration 2 for what V1 adds (`onvif_port`,
//!   `onvif_path`, the global `event_source` and `quiet_warn_h`, the camera's chosen event
//!   source next to the resolved driver) appended to `crate::db::MIGRATIONS`.
//! - [`Registry::load`] from the store; [`crate::server::Activity::set_enabled`] after each
//!   change of `enabled`.
//! - The supervisor started for each enabled camera that has credentials.

use std::collections::BTreeMap;
use std::sync::RwLock;

use rynas_api_types::surveillance::{Camera, CameraHealth, Settings, WalkTest};
use rusqlite::Connection;

pub mod rights;
pub mod store;
pub mod supervisor;

/// One camera and what is known about it now.
#[derive(Debug, Clone, Default)]
pub struct Entry {
    pub camera: Camera,
    pub health: CameraHealth,
    /// The last walk test (RAM only).
    pub walk: Option<WalkTest>,
}

/// Every camera, by id.
#[derive(Debug, Default)]
pub struct Registry {
    cameras: RwLock<BTreeMap<u64, Entry>>,
    defaults: RwLock<Settings>,
}

impl Registry {
    /// The registry from the index. Todo (F): read through [`store`]; empty until then.
    pub fn load(conn: &Connection) -> Result<Self, String> {
        let _ = conn;
        Ok(Self::default())
    }

    /// One camera.
    pub fn get(&self, id: u64) -> Option<Entry> {
        self.cameras.read().unwrap_or_else(|e| e.into_inner()).get(&id).cloned()
    }

    /// Every camera, by id.
    pub fn list(&self) -> Vec<Entry> {
        self.cameras.read().unwrap_or_else(|e| e.into_inner()).values().cloned().collect()
    }

    /// Whether a camera with this id exists (rynasd's secrets delivery drops the others).
    pub fn contains(&self, id: u64) -> bool {
        self.cameras.read().unwrap_or_else(|e| e.into_inner()).contains_key(&id)
    }

    /// Adds or replaces a camera's entry.
    pub fn put(&self, entry: Entry) {
        self.cameras.write().unwrap_or_else(|e| e.into_inner()).insert(entry.camera.id, entry);
    }

    /// Removes a camera; returns it.
    pub fn remove(&self, id: u64) -> Option<Entry> {
        self.cameras.write().unwrap_or_else(|e| e.into_inner()).remove(&id)
    }

    /// Cameras enabled (the daemon stays resident while there is one).
    pub fn enabled(&self) -> u32 {
        self.cameras.read().unwrap_or_else(|e| e.into_inner()).values().filter(|e| e.camera.enabled).count() as u32
    }

    /// The global settings.
    pub fn defaults(&self) -> Settings {
        self.defaults.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Replaces the global settings (after the index has them).
    pub fn set_defaults(&self, s: Settings) {
        *self.defaults.write().unwrap_or_else(|e| e.into_inner()) = s;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_cameras_by_id() {
        let r = Registry::default();
        let mut e = Entry::default();
        e.camera.id = 2;
        e.camera.enabled = true;
        r.put(e.clone());
        e.camera.id = 1;
        e.camera.enabled = false;
        r.put(e);
        assert_eq!(r.list().iter().map(|e| e.camera.id).collect::<Vec<_>>(), [1, 2]);
        assert_eq!(r.enabled(), 1);
        assert!(r.contains(2) && r.remove(2).is_some() && !r.contains(2));
        assert_eq!(r.defaults(), Settings::default());
    }
}
