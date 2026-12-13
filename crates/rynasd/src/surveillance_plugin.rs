//! The Surveillance plugin, rynasd's side (`docs/surveillance/01-architecture.md` §11).
//!
//! rynasd → plugin only (as for Photos): rynasd calls the plugin's socket as root, the plugin
//! (`rynas-surveillanced`, own user `rynas-surveillance`) never calls rynasd. Installed = its
//! manifest ([`MANIFEST`]) exists and its system user resolves; not installed, nothing happens
//! and the routes answer 409 `plugin_not_installed` ([`require_installed`]).
//!
//! ## V1: credentials, access list, discovery (work package E; discovery: A)
//!
//! **Credentials** (D-SV-SECRET, D-SV-SECFLOW). The camera's user name and password never live
//! in the plugin's index:
//!
//! 1. The add wizard tests before saving: `POST /v1/surveillance/cameras/test`
//!    ([`CameraTestRequest`], administrators) → rynasd forwards it to the plugin's
//!    `internal/probe` with the credentials in the body (or, for an existing camera without
//!    new ones, the stored ones unsealed for that call) → the [`ProbeResult`] comes back. Nothing
//!    is stored; the password is dropped after the call.
//! 2. The wizard creates the camera on the plugin (`POST cameras`, no secret in the body) and
//!    gets its id, then `PUT /v1/surveillance/cameras/{id}/secret` ([`CameraSecretInput`],
//!    administrators): rynasd seals `{username, password}` with its age key ([`SecretBox`] in
//!    `<state>/notify`, the key of the backup, UPS and notification secrets) into
//!    `<state>/surveillance/secrets.json` ([`SealedFile`], 0600, written atomically) and
//!    delivers the change to the plugin (`internal/secrets`, [`SecretsDelivery`] not `full`).
//! 3. `GET …/secret` answers [`CameraSecretState`] (set, user name), never the password;
//!    `DELETE …/secret` removes it and delivers the removal.
//! 4. Full delivery (every stored camera, `full: true`) at rynasd's start, after the plugin
//!    was (re)installed, on `POST /v1/surveillance/sync`, and whenever a request to the plugin
//!    finds it restarted (its status `started_ms` changed: V1 todo of E, the plugin keeps the
//!    secrets in RAM only and loses them on exit). The plugin answers [`SecretsAck`]: ids it
//!    does not know (deleted cameras) are dropped from the sealed file. No password is ever
//!    logged, put in an error message, a task log or an API answer.
//!
//! **Access list**: `/run/rynas/surveillance/access.json` ([`AccessFile`]: users, groups,
//! administrator flag, revision; root 0644, atomically replaced), rewritten when users or groups
//! change (an applied change, as Photos' `config_changed`) and on sync, then `internal/sync`.
//! The per-camera rights stay in the plugin.
//!
//! **Discovery** ([`discovery`], owner A): `POST /v1/surveillance/discovery`
//! ([`DiscoveryRequest`], administrators): rynasd picks a free UDP port, opens the firewall for
//! replies to it while the scan runs (only when the rynas firewall is on), calls the plugin's
//! `internal/discover` with that port, closes the hole and answers the [`DiscoveryResult`].
//!
//! Recording storage, the notify relay and the boot start come with V2/V5.
//!
//! [`CameraTestRequest`]: rynas_api_types::surveillance::CameraTestRequest
//! [`ProbeResult`]: rynas_api_types::surveillance::ProbeResult
//! [`CameraSecretInput`]: rynas_api_types::surveillance::CameraSecretInput
//! [`CameraSecretState`]: rynas_api_types::surveillance::CameraSecretState
//! [`SecretsDelivery`]: rynas_api_types::surveillance::internal::SecretsDelivery
//! [`SecretsAck`]: rynas_api_types::surveillance::internal::SecretsAck
//! [`AccessFile`]: rynas_api_types::surveillance::internal::AccessFile
//! [`DiscoveryRequest`]: rynas_api_types::surveillance::DiscoveryRequest
//! [`DiscoveryResult`]: rynas_api_types::surveillance::DiscoveryResult

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use axum::extract::Path as UrlPath;
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{get, post};
use axum::{Json, Router};
use rynas_api_types::error_codes;
use rynas_api_types::surveillance::internal::{ACCESS_FILE, AccessUser, SECRETS_FILE, SecretsAck, SecretsDelivery};
use rynas_api_types::surveillance::{CameraSecretInput, CameraSecretState, CameraTestRequest, PLUGIN_USER, ProbeResult};
use rynas_notify::engine::secrets::SecretBox;
use serde::{Deserialize, Serialize};

mod discovery;

use crate::ops::{Error, Res};

/// The plugin's manifest: installed when it exists (and the plugin's user resolves).
pub const MANIFEST: &str = "/usr/share/rynas/plugins/surveillance/manifest.toml";
/// The plugin's socket (systemd's: the daemon starts on a connection).
pub const SOCKET: &str = "/run/rynas/plugins/surveillance.sock";

/// Where everything is, below the configuration root (`/`, or a dry or test root).
#[derive(Debug, Clone)]
pub struct Paths {
    pub manifest: PathBuf,
    pub socket: PathBuf,
    /// [`ACCESS_FILE`] (its folder root 0755).
    pub access: PathBuf,
}

impl Paths {
    pub fn new(root: &Path) -> Self {
        let u = |p: &str| rynas_docker::under(root, p);
        Self { manifest: u(MANIFEST), socket: u(SOCKET), access: u(ACCESS_FILE) }
    }
}

/// rynasd's folder for the plugin: `<state>/surveillance` (root 0700).
pub fn state_dir(state: &Path) -> PathBuf {
    state.join("surveillance")
}

/// The plugin's uid when it is installed: its manifest is a file and `user` resolves its
/// system user ([`system_user`] on a real system).
pub fn installed_uid(manifest: &Path, user: &dyn Fn(&str) -> Option<u32>) -> Option<u32> {
    if !manifest.is_file() {
        return None;
    }
    user(PLUGIN_USER)
}

/// The uid of a system user (NSS).
pub fn system_user(name: &str) -> Option<u32> {
    nix::unistd::User::from_name(name).ok().flatten().map(|u| u.uid.as_raw())
}

/// Whether the plugin is installed below `root` (blocking: reads the file system and NSS).
pub fn installed(root: &Path) -> bool {
    installed_uid(&Paths::new(root).manifest, &system_user).is_some()
}

/// 409 `plugin_not_installed` unless the plugin is installed below `root`.
pub async fn require_installed(root: PathBuf) -> Res<()> {
    let ok = tokio::task::spawn_blocking(move || installed(&root)).await.map_err(Error::internal)?;
    if ok { Ok(()) } else { Err(Error::new(StatusCode::CONFLICT, error_codes::PLUGIN_NOT_INSTALLED, "the Surveillance plugin is not installed".into())) }
}

// ---------------------------------------------------------------------------------------------
// V1 credentials (work package E)
// ---------------------------------------------------------------------------------------------

/// One camera's sealed credentials in [`SealedFile`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct SealedEntry {
    /// Not secret: shown on the camera page.
    pub username: String,
    /// age envelope of `{"password": …}` with rynasd's key, base64.
    pub sealed: String,
    /// When it was set, Unix ms.
    #[serde(default)]
    pub changed_ms: u64,
}

/// `<state>/surveillance/secrets.json` ([`SECRETS_FILE`], root 0600).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct SealedFile {
    pub cameras: BTreeMap<u64, SealedEntry>,
}

/// The sealed credentials of every camera. Todo (E): every method (read-modify-write of
/// [`SealedFile`] under one lock, written with `rynas_config::files::write_synced` +
/// `rename_synced`, 0600).
pub struct Vault {
    pub path: PathBuf,
    sb: SecretBox,
}

impl Vault {
    /// The vault in `state` (`<state>/surveillance`), sealing with the key in `key_dir`
    /// (`<state>/notify`, [`crate::ups_netserver::secret_box`]).
    pub fn open(state: &Path, key_dir: &Path) -> Result<Self, String> {
        Ok(Self { path: state_dir(state).join(SECRETS_FILE), sb: crate::ups_netserver::secret_box(key_dir)? })
    }

    /// Seals and stores a camera's credentials. Todo (E).
    pub fn put(&self, camera: u64, input: &CameraSecretInput) -> Result<(), String> {
        let _ = (camera, input, &self.sb);
        Err("camera credentials are not available yet".into())
    }

    /// Whether a camera has credentials, and their user name. Todo (E).
    pub fn state(&self, camera: u64) -> Result<CameraSecretState, String> {
        Ok(CameraSecretState { camera_id: camera, set: false, username: None })
    }

    /// Removes a camera's credentials; `false` when there were none. Todo (E).
    pub fn remove(&self, camera: u64) -> Result<bool, String> {
        let _ = camera;
        Err("camera credentials are not available yet".into())
    }

    /// Every camera's credentials unsealed, for a full delivery. Todo (E).
    pub fn delivery(&self) -> Result<SecretsDelivery, String> {
        Err("camera credentials are not available yet".into())
    }

    /// Drops the entries of the cameras the plugin does not know. Todo (E).
    pub fn prune(&self, ack: &SecretsAck) -> Result<(), String> {
        let _ = ack;
        Ok(())
    }
}

/// Sends a delivery to the plugin's socket (`POST internal/secrets`; systemd starts the daemon)
/// and reads its [`SecretsAck`]. `Ok(None)`: no socket (not installed or not started yet).
/// Todo (E).
pub fn deliver(socket: &Path, delivery: &SecretsDelivery) -> Result<Option<SecretsAck>, String> {
    let _ = (socket, delivery);
    Err("credentials delivery is not available yet".into())
}

/// Writes [`ACCESS_FILE`] with the next revision (root 0644, atomically, its folder 0755) and
/// returns the revision; the caller then pokes `internal/sync`. Todo (E): as Photos'
/// `write_libraries`.
pub fn write_access(path: &Path, users: Vec<AccessUser>) -> Result<u64, String> {
    let _ = (path, users);
    Err("the access list is not available yet".into())
}

/// 501 for a V1 route whose package has not landed yet.
fn not_yet(what: &str) -> Error {
    Error::new(StatusCode::NOT_IMPLEMENTED, error_codes::NOT_AVAILABLE, format!("{what} is not available yet"))
}

/// `GET /v1/surveillance/cameras/{id}/secret` (administrators): set or not, user name.
async fn secret_get(hd: HeaderMap, UrlPath(_id): UrlPath<u64>) -> Res<Json<CameraSecretState>> {
    crate::ops::user(&hd)?;
    Err(not_yet("camera credentials"))
}

/// `PUT /v1/surveillance/cameras/{id}/secret` (administrators): seal, store, deliver.
async fn secret_put(hd: HeaderMap, UrlPath(_id): UrlPath<u64>, Json(_body): Json<CameraSecretInput>) -> Res<Json<CameraSecretState>> {
    crate::ops::user(&hd)?;
    Err(not_yet("camera credentials"))
}

/// `DELETE /v1/surveillance/cameras/{id}/secret` (administrators).
async fn secret_delete(hd: HeaderMap, UrlPath(_id): UrlPath<u64>) -> Res<Json<CameraSecretState>> {
    crate::ops::user(&hd)?;
    Err(not_yet("camera credentials"))
}

/// `POST /v1/surveillance/cameras/test` (administrators): a probe with credentials used once.
async fn camera_test(hd: HeaderMap, Json(_body): Json<CameraTestRequest>) -> Res<Json<ProbeResult>> {
    crate::ops::user(&hd)?;
    Err(not_yet("camera tests"))
}

/// `POST /v1/surveillance/sync` (administrators): access list and full credentials delivery
/// again.
async fn sync_post(hd: HeaderMap) -> Res<StatusCode> {
    crate::ops::user(&hd)?;
    Err(not_yet("the surveillance sync"))
}

pub fn router() -> Router {
    Router::new()
        .route("/v1/surveillance/cameras/{id}/secret", get(secret_get).put(secret_put).delete(secret_delete))
        .route("/v1/surveillance/cameras/test", post(camera_test))
        .route("/v1/surveillance/sync", post(sync_post))
        .merge(discovery::router())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn installed_needs_the_manifest_and_the_user() {
        let d = tempfile::tempdir().unwrap();
        let p = Paths::new(d.path());
        assert!(p.manifest.starts_with(d.path()));
        assert!(p.socket.ends_with("run/rynas/plugins/surveillance.sock"));
        let user = |n: &str| (n == PLUGIN_USER).then_some(990);
        let none = |_: &str| None;
        assert_eq!(installed_uid(&p.manifest, &user), None, "no manifest");
        std::fs::create_dir_all(p.manifest.parent().unwrap()).unwrap();
        std::fs::write(&p.manifest, "id = \"surveillance\"\n").unwrap();
        assert_eq!(installed_uid(&p.manifest, &user), Some(990));
        assert_eq!(installed_uid(&p.manifest, &none), None, "no system user");
    }

    #[tokio::test]
    async fn not_installed_is_a_conflict() {
        let d = tempfile::tempdir().unwrap();
        let e = require_installed(d.path().to_path_buf()).await.unwrap_err();
        let r = axum::response::IntoResponse::into_response(e);
        assert_eq!(r.status(), StatusCode::CONFLICT);
    }
}
