//! Cameras, streams, settings and permissions on the index (`surv.db`).
//!
//! **Owner: work package F.**
//!
//! Todo (F): every function below; host and ports stored as typed (D-SV-CAMHOST); stream URLs
//! as path and query only; NULL in `camera_setting` = the global default (D-SV-FLEX);
//! `keep_days`/`quota_bytes` 0 in the API = NULL in the index. Never a credential column.

use rusqlite::Connection;
use rynas_api_types::surveillance::{Camera, CameraInput, Permissions, Settings};

/// Every camera, by id.
pub fn cameras(c: &Connection) -> Result<Vec<Camera>, String> {
    let _ = c;
    Err("cameras: not written yet".into())
}

/// Inserts a camera; returns its id.
pub fn insert(c: &Connection, input: &CameraInput) -> Result<u64, String> {
    let _ = (c, input);
    Err("insert camera: not written yet".into())
}

/// Updates a camera; `false` when it does not exist.
pub fn update(c: &Connection, id: u64, input: &CameraInput) -> Result<bool, String> {
    let _ = (c, id, input);
    Err("update camera: not written yet".into())
}

/// Deletes a camera and its rows (cascade); `false` when it did not exist.
pub fn delete(c: &Connection, id: u64) -> Result<bool, String> {
    let _ = (c, id);
    Err("delete camera: not written yet".into())
}

/// The global settings (`setting_default`).
pub fn defaults(c: &Connection) -> Result<Settings, String> {
    let _ = c;
    Err("settings: not written yet".into())
}

/// Replaces the global settings.
pub fn set_defaults(c: &Connection, s: &Settings) -> Result<(), String> {
    let _ = (c, s);
    Err("settings: not written yet".into())
}

/// The permission table.
pub fn permissions(c: &Connection) -> Result<Permissions, String> {
    let _ = c;
    Err("permissions: not written yet".into())
}

/// Replaces the permission table (one transaction).
pub fn set_permissions(c: &Connection, p: &Permissions) -> Result<(), String> {
    let _ = (c, p);
    Err("permissions: not written yet".into())
}
