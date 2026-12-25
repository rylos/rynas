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
//!    new ones, the stored ones unsealed for that call, only when the address is the camera's
//!    saved one as the plugin gives it: another host, port or scheme needs new credentials, 400
//!    naming `credentials`) → the [`ProbeResult`] comes back. Nothing is stored; the password
//!    is dropped after the call.
//! 2. The wizard creates the camera on the plugin (`POST cameras`, no secret in the body) and
//!    gets its id, then `PUT /v1/surveillance/cameras/{id}/secret` ([`CameraSecretInput`],
//!    administrators): rynasd seals `{username, password}` with its age key ([`SecretBox`] in
//!    `<state>/notify`, the key of the backup, UPS and notification secrets) into
//!    `<state>/surveillance/secrets.json` ([`SealedFile`], 0600, written atomically) and
//!    delivers the change to the plugin (`internal/secrets`, [`SecretsDelivery`] not `full`).
//! 3. `GET …/secret` answers [`CameraSecretState`] (set, user name), never the password;
//!    `DELETE …/secret` removes it and delivers the removal.
//! 4. Full delivery (every stored camera, `full: true`) at rynasd's start, on
//!    `POST /v1/surveillance/sync`, and every time the plugin's process starts (installed, socket
//!    activated, restarted after a crash: the plugin keeps the secrets in RAM only and loses
//!    them on exit). Starts are seen on the system bus ([`UnitWatch`]: systemd's `ActiveState`
//!    of `rynas-surveillanced.service` becoming `active`; no polling); while the unit is known
//!    to be stopped nothing wakes it (it gets everything when it starts). The plugin answers
//!    [`SecretsAck`]: ids it does not know (deleted cameras) are dropped from the sealed file. No
//!    password is ever logged, put in an error message, a task log or an API answer.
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
//! ## V5: alerts feed, MQTT password, boot start
//!
//! [`feed`]: rynasd follows the plugin's `internal/feed` while its unit is active and turns
//! each alert into a notification of category `surveillance` and a direct push to the devices
//! of the users the plugin named (rights and snoozes are the plugin's). `mqtt`: the broker's
//! password sealed beside the cameras' credentials (`GET`/`PUT`/`DELETE
//! /v1/surveillance/mqtt/secret`), delivered to `internal/mqtt-secret`. At rynasd's start a
//! stopped plugin is started once ([`Svc::boot_start`]): with an enabled camera it stays.
//!
//! ## V2: recordings storage
//!
//! [`storage`] (package I): `GET`/`PUT /v1/surveillance/storage` (administrators) choose the
//! volume; `@surveillance` there (a NOCOW btrfs subvolume, else a plain folder) with the plugin
//! user's ACL, the unit's `ReadWritePaths=` drop-in and the choice handed to the plugin in
//! `/run/rynas/surveillance/storage.json`, written again at every rynasd start.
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
use std::io::{Read, Write};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::extract::Path as UrlPath;
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{get, post};
use axum::{Json, Router};
use base64::Engine as _;
use rynas_api_types::surveillance::internal::{
    ACCESS_FILE, AccessFile, AccessUser, CameraSecret, INTERNAL_PROBE, INTERNAL_SECRETS, INTERNAL_SYNC, ProbeRequest, SECRETS_FILE, SecretsAck, SecretsDelivery,
};
use rynas_api_types::surveillance::{Camera, CameraAddress, CameraSecretInput, CameraSecretState, CameraTestRequest, PLUGIN_ID, PLUGIN_USER, ProbeResult};
use rynas_api_types::{ApiError, error_codes};
use rynas_notify::engine::secrets::SecretBox;
use serde::{Deserialize, Serialize};
use zeroize::{Zeroize, Zeroizing};

use crate::roles::AdminPolicy;

mod discovery;
pub use discovery::{Discovery, init as init_discovery};
pub mod storage;
// V5: the alerts feed (notify relay, push routing) and the MQTT broker's password
pub mod feed;
pub use feed::set_engine;
mod mqtt;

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

/// The uid of a system user (NSS). Under `--dry-system` ([`set_dry`]) the plugin runs as the
/// user running rynasd (the ui-audit bench): that uid, without asking NSS.
pub fn system_user(name: &str) -> Option<u32> {
    if DRY.load(Ordering::SeqCst) {
        return Some(nix::unistd::getuid().as_raw());
    }
    nix::unistd::User::from_name(name).ok().flatten().map(|u| u.uid.as_raw())
}

/// `--dry-system`: rynasd is not root and the plugin is not a system user ([`system_user`]).
static DRY: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Marks this rynasd as a `--dry-system` one (never on a real system: main passes its flag).
pub fn set_dry(dry: bool) {
    DRY.store(dry, Ordering::SeqCst);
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

/// Plain requests to the plugin (sync, secrets) answer within this.
const CALL_TIMEOUT: Duration = Duration::from_secs(15);
/// A probe tries several protocols, each with its own timeouts.
const PROBE_TIMEOUT: Duration = Duration::from_secs(90);
/// Largest answer read from the plugin's socket.
const ANSWER_MAX: usize = 4 << 20;
/// systemd on the system bus.
const SYSTEMD: &str = "org.freedesktop.systemd1";
/// The plugin's unit (`rynas-surveillanced.service`, escaped as systemd does).
const UNIT_PATH: &str = "/org/freedesktop/systemd1/unit/rynas_2dsurveillanced_2eservice";
/// The plugin's process, as far as rynasd knows ([`UnitWatch`]).
const UNIT_UNKNOWN: u8 = 0;
const UNIT_ACTIVE: u8 = 1;
const UNIT_INACTIVE: u8 = 2;

fn audit(who: &str, action: &str, target: &str) {
    tracing::info!(target: "rynas::audit", "surveillance {action} {target} by {who}");
}

fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
}

fn b64() -> base64::engine::GeneralPurpose {
    base64::engine::general_purpose::STANDARD
}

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
    /// V5: the MQTT broker's password (`username` unused: the plugin's settings hold it).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mqtt: Option<SealedEntry>,
}

/// The sealed credentials of every camera: each change a read-modify-write of [`SealedFile`]
/// under one lock, written to a temporary file (0600, synced) renamed over the old one.
pub struct Vault {
    pub path: PathBuf,
    sb: SecretBox,
    lock: Mutex<()>,
}

impl Vault {
    /// The vault in `state` (`<state>/surveillance`), sealing with the key in `key_dir`
    /// (`<state>/notify`, [`crate::ups_netserver::secret_box`]).
    pub fn open(state: &Path, key_dir: &Path) -> Result<Self, String> {
        Ok(Self { path: state_dir(state).join(SECRETS_FILE), sb: crate::ups_netserver::secret_box(key_dir)?, lock: Mutex::new(()) })
    }

    fn guard(&self) -> std::sync::MutexGuard<'_, ()> {
        self.lock.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn read(&self) -> Result<SealedFile, String> {
        match std::fs::read(&self.path) {
            Ok(b) => serde_json::from_slice(&b).map_err(|e| format!("{}: {e}", self.path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(SealedFile::default()),
            Err(e) => Err(format!("{}: {e}", self.path.display())),
        }
    }

    fn write(&self, f: &SealedFile) -> Result<(), String> {
        if let Some(dir) = self.path.parent() {
            std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)).map_err(|e| format!("{}: {e}", dir.display()))?;
        }
        let data = serde_json::to_vec_pretty(f).map_err(|e| e.to_string())?;
        let tmp = self.path.with_extension("json.tmp");
        rynas_config::files::write_synced(&tmp, &data, 0o600).map_err(|e| format!("{}: {e}", tmp.display()))?;
        // whatever the umask
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600)).map_err(|e| format!("{}: {e}", tmp.display()))?;
        rynas_config::files::rename_synced(&tmp, &self.path).map_err(|e| format!("{}: {e}", self.path.display()))
    }

    fn unseal(&self, e: &SealedEntry) -> Result<String, String> {
        let damaged = || "a sealed camera password is damaged".to_string();
        let raw = b64().decode(&e.sealed).map_err(|_| damaged())?;
        let mut m = self.sb.open_sealed(&raw).map_err(|_| damaged())?;
        let pw = m.remove("password").ok_or_else(damaged);
        m.values_mut().for_each(Zeroize::zeroize);
        pw
    }

    /// Seals and stores a camera's credentials.
    pub fn put(&self, camera: u64, input: &CameraSecretInput) -> Result<(), String> {
        let mut m = BTreeMap::from([("password".to_string(), input.password.clone())]);
        let sealed = self.sb.seal(&m).map(|s| b64().encode(s));
        m.values_mut().for_each(Zeroize::zeroize);
        let sealed = sealed?;
        let _g = self.guard();
        let mut f = self.read()?;
        f.cameras.insert(camera, SealedEntry { username: input.username.clone(), sealed, changed_ms: now_ms() });
        self.write(&f)
    }

    /// Whether a camera has credentials, and their user name.
    pub fn state(&self, camera: u64) -> Result<CameraSecretState, String> {
        let f = self.read()?;
        let e = f.cameras.get(&camera);
        Ok(CameraSecretState { camera_id: camera, set: e.is_some(), username: e.map(|e| e.username.clone()) })
    }

    /// Removes a camera's credentials; `false` when there were none.
    pub fn remove(&self, camera: u64) -> Result<bool, String> {
        let _g = self.guard();
        let mut f = self.read()?;
        if f.cameras.remove(&camera).is_none() {
            return Ok(false);
        }
        self.write(&f)?;
        Ok(true)
    }

    /// One camera's credentials unsealed (a test of a saved camera with its stored ones).
    pub fn secret(&self, camera: u64) -> Result<Option<CameraSecret>, String> {
        let f = self.read()?;
        let Some(e) = f.cameras.get(&camera) else { return Ok(None) };
        Ok(Some(CameraSecret { camera_id: camera, username: e.username.clone(), password: self.unseal(e)?, updated_ms: e.changed_ms }))
    }

    /// Every camera's credentials unsealed, for a full delivery (an entry that does not open is
    /// left out, with a warning naming the camera only).
    pub fn delivery(&self) -> Result<SecretsDelivery, String> {
        let f = self.read()?;
        let mut secrets = Vec::with_capacity(f.cameras.len());
        for (id, e) in &f.cameras {
            match self.unseal(e) {
                Ok(password) => secrets.push(CameraSecret { camera_id: *id, username: e.username.clone(), password, updated_ms: e.changed_ms }),
                Err(err) => tracing::warn!("surveillance: camera {id}: {err}: set its password again"),
            }
        }
        Ok(SecretsDelivery { full: true, secrets, removed: Vec::new() })
    }

    /// Drops the entries of the cameras the plugin does not know; returns their ids.
    pub fn prune(&self, ack: &SecretsAck) -> Result<Vec<u64>, String> {
        if ack.unknown.is_empty() {
            return Ok(Vec::new());
        }
        let _g = self.guard();
        let mut f = self.read()?;
        let gone: Vec<u64> = ack.unknown.iter().copied().filter(|id| f.cameras.remove(id).is_some()).collect();
        if !gone.is_empty() {
            self.write(&f)?;
        }
        Ok(gone)
    }
}

/// `POST <path>` with a JSON `body` on the plugin's socket (systemd starts the daemon): the
/// answer's status and body, `None` when there is no socket. Errors never carry the body.
pub fn call(socket: &Path, path: &str, body: &[u8], timeout: Duration) -> Result<Option<(u16, Vec<u8>)>, String> {
    request(socket, "POST", path, None, body, timeout)
}

/// `method path` on the plugin's socket, as `user` (`x-rynas-user`) when given: the answer's
/// status and body, `None` when there is no socket. Errors never carry the body.
pub fn request(socket: &Path, method: &str, path: &str, user: Option<&str>, body: &[u8], timeout: Duration) -> Result<Option<(u16, Vec<u8>)>, String> {
    if !socket.exists() {
        return Ok(None);
    }
    let mut s = std::os::unix::net::UnixStream::connect(socket).map_err(|e| format!("{}: {e}", socket.display()))?;
    s.set_read_timeout(Some(timeout)).map_err(|e| e.to_string())?;
    s.set_write_timeout(Some(CALL_TIMEOUT)).map_err(|e| e.to_string())?;
    // a user name rynas-web forwarded: never a line break into the head
    let user = match user {
        Some(u) if u.bytes().any(|b| b.is_ascii_control()) => return Err("a user name with control characters".into()),
        Some(u) => format!("x-rynas-user: {u}\r\n"),
        None => String::new(),
    };
    let head = format!("{method} {path} HTTP/1.1\r\nHost: rynasd\r\nConnection: close\r\n{user}Content-Type: application/json\r\nContent-Length: {}\r\n\r\n", body.len());
    s.write_all(head.as_bytes()).map_err(|e| format!("writing to the plugin: {e}"))?;
    s.write_all(body).map_err(|e| format!("writing to the plugin: {e}"))?;
    let mut raw = Vec::new();
    (&mut s).take(ANSWER_MAX as u64 + 1).read_to_end(&mut raw).map_err(|e| format!("reading the plugin's answer: {e}"))?;
    if raw.len() > ANSWER_MAX {
        return Err("the plugin's answer is too large".into());
    }
    parse_answer(&raw).map(Some)
}

/// Status and body of a whole HTTP/1.1 answer (`Content-Length` or chunked).
pub fn parse_answer(raw: &[u8]) -> Result<(u16, Vec<u8>), String> {
    let end = raw.windows(4).position(|w| w == b"\r\n\r\n").ok_or("no HTTP answer from the plugin")?;
    let head = String::from_utf8_lossy(&raw[..end]);
    let status = head.lines().next().and_then(|l| l.split_whitespace().nth(1)).and_then(|c| c.parse::<u16>().ok()).ok_or("no HTTP answer from the plugin")?;
    let body = &raw[end + 4..];
    let chunked = head.lines().skip(1).any(|l| {
        let l = l.to_ascii_lowercase();
        l.starts_with("transfer-encoding:") && l.contains("chunked")
    });
    Ok((status, if chunked { dechunk(body)? } else { body.to_vec() }))
}

fn dechunk(mut b: &[u8]) -> Result<Vec<u8>, String> {
    let bad = || "a damaged answer from the plugin".to_string();
    let mut out = Vec::new();
    loop {
        let eol = b.windows(2).position(|w| w == b"\r\n").ok_or_else(bad)?;
        let line = std::str::from_utf8(&b[..eol]).map_err(|_| bad())?;
        let size = usize::from_str_radix(line.split(';').next().unwrap_or("").trim(), 16).map_err(|_| bad())?;
        b = &b[eol + 2..];
        if size == 0 {
            return Ok(out);
        }
        if b.len().checked_sub(2).is_none_or(|n| n < size) {
            return Err(bad());
        }
        out.extend_from_slice(&b[..size]);
        b = &b[size + 2..];
    }
}

/// The plugin's error answer as rynasd's (its code when it is a known one).
fn plugin_error(status: u16, answer: &[u8]) -> Error {
    let e: Option<ApiError> = serde_json::from_slice(answer).ok();
    let code = e.as_ref().and_then(|e| error_codes::ALL.iter().find(|c| **c == e.code).copied()).unwrap_or(error_codes::BAD_GATEWAY);
    let st = StatusCode::from_u16(status).ok().filter(|s| s.is_client_error() || s.is_server_error()).unwrap_or(StatusCode::BAD_GATEWAY);
    Error::new(st, code, e.map_or_else(|| format!("the Surveillance plugin answered {status}"), |e| e.message))
}

/// Sends a delivery to the plugin's socket (`POST internal/secrets`; systemd starts the daemon)
/// and reads its [`SecretsAck`]. `Ok(None)`: no socket (not installed or not started yet).
pub fn deliver(socket: &Path, delivery: &SecretsDelivery) -> Result<Option<SecretsAck>, String> {
    let body = Zeroizing::new(serde_json::to_vec(delivery).map_err(|e| e.to_string())?);
    let Some((status, answer)) = call(socket, INTERNAL_SECRETS, &body, CALL_TIMEOUT)? else { return Ok(None) };
    if !(200..300).contains(&status) {
        return Err(format!("the plugin answered {status} to the credentials"));
    }
    serde_json::from_slice(&answer).map(Some).map_err(|e| format!("the plugin's answer to the credentials: {e}"))
}

/// The access list as it is (`None`: missing or unreadable).
pub fn read_access(path: &Path) -> Option<AccessFile> {
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}

/// Writes [`ACCESS_FILE`] with the next revision (root 0644, atomically, its folder 0755) and
/// returns the revision; the caller then pokes `internal/sync`.
pub fn write_access(path: &Path, users: Vec<AccessUser>) -> Result<u64, String> {
    let revision = read_access(path).map_or(0, |f| f.revision) + 1;
    if let Some(dir) = path.parent() {
        crate::photos_plugin::root_dir(dir)?;
    }
    let data = serde_json::to_vec_pretty(&AccessFile { revision, users }).map_err(|e| e.to_string())?;
    let tmp = path.with_extension("json.tmp");
    rynas_config::files::write_synced(&tmp, &data, 0o644).map_err(|e| format!("{}: {e}", tmp.display()))?;
    // whatever the umask: the plugin's user reads it
    std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o644)).map_err(|e| format!("{}: {e}", tmp.display()))?;
    rynas_config::files::rename_synced(&tmp, path).map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(revision)
}

/// Who the access list names, with rynasd's notion of users and administrators (the roles'
/// [`AdminPolicy`]): `root` (always an administrator), the NAS users of `passwd` (as the
/// Photos libraries count them), with `directory` (a real system, not a dry root) also the
/// users NSS lists beyond the local files (LDAP, sssd, winbind when the directory enumerates)
/// and the members of the administrators' groups (a directory administrator is named even
/// when the directory does not enumerate). Each with its groups (NSS) and whether it is an
/// administrator. Never empty, never an error for "no NAS user": root is always there.
pub fn system_users(passwd: &Path, admins: &AdminPolicy, directory: bool) -> Result<Vec<AccessUser>, String> {
    let text = std::fs::read_to_string(passwd).unwrap_or_default();
    let (listed, members) = if directory {
        (directory_users(), admins.admin_groups().iter().flat_map(|g| group_members(g)).collect())
    } else {
        (Vec::new(), Vec::new())
    };
    let names = user_names(&text, listed, members);
    Ok(access_users(names, &crate::groups::user_groups_checked, admins))
}

/// The names of the access list: root, the NAS users of `passwd`, the directory's users and
/// the administrators' groups' members (names the plugin cannot take are left out).
pub fn user_names(passwd: &str, directory: Vec<String>, admin_members: Vec<String>) -> std::collections::BTreeSet<String> {
    let mut names: std::collections::BTreeSet<String> = crate::photos::nas_users(passwd).into_iter().map(|u| u.name).collect();
    names.insert("root".to_string());
    names.extend(directory.into_iter().chain(admin_members).filter(|n| plugin_user_name(n)));
    names
}

/// A name the plugin takes in `x-rynas-user` (its `server::user_of`).
fn plugin_user_name(u: &str) -> bool {
    !u.is_empty() && u.len() <= 64 && !u.starts_with('-') && u.chars().all(|c| c.is_ascii_alphanumeric() || "._-@$".contains(c))
}

/// A user's groups (`Ok(None)`: no such user; `Err`: the lookup failed).
pub type GroupsOf = dyn Fn(&str) -> Result<Option<Vec<String>>, String>;

/// Each name with its groups (`groups_of`: NSS; a lookup that failed leaves them empty, with
/// a warning) and whether it is an administrator.
pub fn access_users(
    names: std::collections::BTreeSet<String>,
    groups_of: &GroupsOf,
    admins: &AdminPolicy,
) -> Vec<AccessUser> {
    names
        .into_iter()
        .map(|name| {
            let groups = match groups_of(&name) {
                Ok(g) => g.unwrap_or_default(),
                Err(e) => {
                    tracing::warn!("surveillance: {name}: groups unknown ({e}): only the grants naming the user count");
                    Vec::new()
                }
            };
            let admin = admins.is_admin(&name);
            AccessUser { name, groups, admin }
        })
        .collect()
}

/// Most users read from NSS's list (a directory listing more is cut, with a warning).
const DIRECTORY_MAX: usize = 20_000;

/// The users NSS lists (`getpwent`: the local files and any directory that enumerates) with a
/// uid of a person (1000 and up, not `nobody`).
fn directory_users() -> Vec<String> {
    // getpwent walks one list per process
    static LOCK: Mutex<()> = Mutex::new(());
    let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut out = Vec::new();
    // SAFETY: setpwent/getpwent/endpwent under the lock; each entry is copied before the next call
    unsafe {
        libc::setpwent();
        loop {
            let p = libc::getpwent();
            if p.is_null() {
                break;
            }
            if out.len() >= DIRECTORY_MAX {
                tracing::warn!("surveillance: more than {DIRECTORY_MAX} users listed: the access list names the first ones");
                break;
            }
            let uid = (*p).pw_uid;
            if uid < 1000 || uid == 65534 || (*p).pw_name.is_null() {
                continue;
            }
            if let Ok(n) = std::ffi::CStr::from_ptr((*p).pw_name).to_str() {
                out.push(n.to_string());
            }
        }
        libc::endpwent();
    }
    out
}

/// The members a group lists (NSS: local or directory); none when it does not exist.
fn group_members(group: &str) -> Vec<String> {
    match nix::unistd::Group::from_name(group) {
        Ok(Some(g)) => g.mem,
        Ok(None) => Vec::new(),
        Err(e) => {
            tracing::warn!("surveillance: group {group}: {e}");
            Vec::new()
        }
    }
}

/// A camera's user name and password as the routes take them: refused with the field named,
/// never with the value.
///
/// Any other character is kept as typed: the drivers percent-encode the credentials where a
/// URL carries them (Frigate's `escape_special_characters`, frigate/util/builtin.py, runs
/// `urllib.parse.quote_plus` on the RTSP password; Home Assistant's generic camera builds the
/// stream URL with yarl's `with_user`/`with_password`, homeassistant/components/generic/
/// config_flow.py) and compute Digest/Basic from the raw values (go2rtc pkg/tcp/auth.go). Only
/// what HTTP Basic cannot carry is refused (RFC 7617 §2: no ':' in the user-id, no control
/// characters). A camera without authentication has no credentials at all (DELETE), where Home
/// Assistant's ONVIF flow takes an empty user name (homeassistant/components/onvif/
/// config_flow.py, which also never puts the stored password back into its form).
pub fn check_secret(input: &CameraSecretInput) -> Res<()> {
    let u = &input.username;
    if u.trim().is_empty() || u.len() > 128 || u.contains(':') || u.chars().any(char::is_control) {
        return Err(Error::invalid("username", "a user name of 1 to 128 characters, without ':' or control characters"));
    }
    if input.password.len() > 256 || input.password.chars().any(char::is_control) {
        return Err(Error::invalid("password", "a password of at most 256 characters, without control characters"));
    }
    Ok(())
}

/// The user list of the access file (tests give their own).
pub type UsersFn = Arc<dyn Fn(&AdminPolicy) -> Result<Vec<AccessUser>, String> + Send + Sync>;

/// rynasd's side of the plugin: paths, the vault, the administrators, the plugin's process.
pub struct Svc {
    pub paths: Paths,
    pub vault: Arc<Vault>,
    admins: AdminPolicy,
    user: fn(&str) -> Option<u32>,
    users: UsersFn,
    /// One change of the credentials or of the access list at a time, delivered in order.
    lock: tokio::sync::Mutex<()>,
    /// [`UNIT_UNKNOWN`], [`UNIT_ACTIVE`] or [`UNIT_INACTIVE`].
    unit: AtomicU8,
}

static SVC: OnceLock<Arc<Svc>> = OnceLock::new();
/// For [`config_changed`], called on a blocking thread.
static RT: OnceLock<tokio::runtime::Handle> = OnceLock::new();

impl Svc {
    /// The service for the configuration root `root` and rynasd's state folder `state` (the
    /// sealing key in `<state>/notify`).
    pub fn new(root: &Path, state: &Path, admins: AdminPolicy) -> Result<Self, String> {
        let passwd = rynas_docker::under(root, "/etc/passwd");
        // NSS answers for the real system only, not for a dry or test root
        let directory = root == Path::new("/") && !DRY.load(Ordering::SeqCst);
        Ok(Self {
            paths: Paths::new(root),
            vault: Arc::new(Vault::open(state, &state.join("notify"))?),
            admins,
            user: system_user,
            users: Arc::new(move |a| system_users(&passwd, a, directory)),
            lock: tokio::sync::Mutex::new(()),
            unit: AtomicU8::new(UNIT_UNKNOWN),
        })
    }

    /// Another lookup of the plugin's system user (tests).
    pub fn with_user_lookup(mut self, f: fn(&str) -> Option<u32>) -> Self {
        self.user = f;
        self
    }

    /// Another source of the access list's users (tests).
    pub fn with_users(mut self, f: impl Fn(&AdminPolicy) -> Result<Vec<AccessUser>, String> + Send + Sync + 'static) -> Self {
        self.users = Arc::new(f);
        self
    }

    /// Whether the plugin is installed (its manifest and its system user).
    pub async fn installed(&self) -> bool {
        let (m, u) = (self.paths.manifest.clone(), self.user);
        tokio::task::spawn_blocking(move || installed_uid(&m, &u).is_some()).await.unwrap_or(false)
    }

    /// 409 `plugin_not_installed` unless the plugin is installed.
    pub(crate) async fn require(&self) -> Res<()> {
        if self.installed().await { Ok(()) } else { Err(Error::new(StatusCode::CONFLICT, error_codes::PLUGIN_NOT_INSTALLED, "the Surveillance plugin is not installed".into())) }
    }

    /// The asking user, who must be an administrator.
    pub(crate) async fn admin(&self, hd: &HeaderMap, what: &str) -> Res<String> {
        let who = crate::ops::user(hd)?;
        self.admins.require_admin_async(&who, what).await?;
        Ok(who)
    }

    /// The plugin's process is known to be stopped: nothing wakes it, it gets everything when
    /// it starts.
    fn asleep(&self) -> bool {
        self.unit.load(Ordering::SeqCst) == UNIT_INACTIVE
    }

    /// Rewrites the access list (nothing while the plugin is not installed) and tells the
    /// plugin, unless its process is stopped (it reads the file when it starts).
    pub async fn refresh_access(&self) -> Result<(), String> {
        if !self.installed().await {
            return Ok(());
        }
        let _g = self.lock.lock().await;
        let (path, users, admins) = (self.paths.access.clone(), self.users.clone(), self.admins.clone());
        let rev = crate::apps::blocking(move || write_access(&path, users(&admins)?)).await?;
        tracing::debug!("surveillance: access list written (revision {rev})");
        if self.asleep() {
            return Ok(());
        }
        let sock = self.paths.socket.clone();
        match crate::apps::blocking(move || call(&sock, INTERNAL_SYNC, b"", CALL_TIMEOUT)).await {
            Ok(None) => tracing::debug!("surveillance: no socket: the access list was not announced"),
            Ok(Some((s, _))) if (200..300).contains(&s) => {}
            Ok(Some((s, _))) => tracing::warn!("surveillance: the plugin answered {s} to the access list"),
            Err(e) => tracing::warn!("surveillance: the access list was not announced: {e}"),
        }
        Ok(())
    }

    /// Every stored camera's credentials to the plugin (`full`), then the entries it does not
    /// know dropped. `wake`: also when none are stored (the plugin forgets the ones it holds).
    pub async fn deliver_all(&self, why: &str, wake: bool) -> Result<(), String> {
        if !self.installed().await {
            return Ok(());
        }
        let _g = self.lock.lock().await;
        let v = self.vault.clone();
        let mut d = crate::apps::blocking(move || v.delivery()).await?;
        if d.secrets.is_empty() && !wake {
            return Ok(());
        }
        let (sock, n) = (self.paths.socket.clone(), d.secrets.len());
        let ack = crate::apps::blocking(move || {
            let r = deliver(&sock, &d);
            d.secrets.iter_mut().for_each(|s| s.password.zeroize());
            r
        })
        .await?;
        let Some(ack) = ack else {
            tracing::debug!("surveillance: no socket: credentials not delivered");
            return Ok(());
        };
        let v = self.vault.clone();
        let gone = crate::apps::blocking(move || v.prune(&ack)).await?;
        tracing::info!("surveillance: credentials of {n} cameras delivered ({why})");
        if !gone.is_empty() {
            tracing::info!("surveillance: credentials dropped for cameras the plugin no longer has: {gone:?}");
        }
        Ok(())
    }

    /// One camera's change to the plugin (not while its process is stopped); a camera it does
    /// not know has its entry dropped and answers 404.
    async fn deliver_one(&self, camera: u64, delivery: SecretsDelivery) -> Res<()> {
        if self.asleep() {
            return Ok(());
        }
        let sock = self.paths.socket.clone();
        let mut d = delivery;
        let r = crate::apps::blocking(move || {
            let r = deliver(&sock, &d);
            d.secrets.iter_mut().for_each(|s| s.password.zeroize());
            r
        })
        .await;
        match r {
            Ok(Some(ack)) => {
                let v = self.vault.clone();
                let unknown = ack.unknown.contains(&camera);
                crate::apps::blocking(move || v.prune(&ack)).await.map_err(Error::internal)?;
                if unknown {
                    return Err(Error::not_found(format!("the Surveillance plugin has no camera {camera}")));
                }
            }
            Ok(None) => tracing::debug!("surveillance: no socket: camera {camera}'s credentials are delivered when the plugin starts"),
            Err(e) => tracing::warn!("surveillance: camera {camera}'s credentials not delivered now ({e}): they are when the plugin starts"),
        }
        Ok(())
    }

    /// rynasd started: the access list, and the credentials when there are some (not while
    /// the plugin's process is known to be stopped); V5: the MQTT password, and the alerts
    /// feed may connect.
    pub async fn startup(&self) {
        if let Err(e) = self.refresh_access().await {
            tracing::warn!("surveillance: access list: {e}");
        }
        if !self.asleep()
            && let Err(e) = self.deliver_all("rynasd started", false).await
        {
            tracing::warn!("surveillance: credentials: {e}");
        }
        self.deliver_mqtt("rynasd started").await;
        feed::wake();
        self.boot_start().await;
    }

    /// §11 "Boot": the plugin's unit is stopped at rynasd's start (after a boot): one request
    /// to its socket starts it; with an enabled camera it stays (recording, alerts), without
    /// one it leaves again after its idle time. Its start is seen on the bus and brings the
    /// credentials, the MQTT password and the feed. Nothing under `--dry-system` (the bench
    /// runs the plugin by hand) or when the unit's state is unknown.
    async fn boot_start(&self) {
        if DRY.load(Ordering::SeqCst) || !self.asleep() || !self.installed().await {
            return;
        }
        let sock = self.paths.socket.clone();
        let path = format!("/v1/plugins/{PLUGIN_ID}/status");
        match crate::apps::blocking(move || request(&sock, "GET", &path, None, b"", CALL_TIMEOUT)).await {
            Ok(Some((s, _))) if (200..300).contains(&s) => tracing::info!("surveillance: the plugin was started (it stays while a camera is enabled)"),
            Ok(Some((s, _))) => tracing::warn!("surveillance: the plugin answered {s} at its start"),
            Ok(None) => tracing::debug!("surveillance: no socket: the plugin was not started"),
            Err(e) => tracing::warn!("surveillance: the plugin was not started: {e}"),
        }
    }

    /// The plugin's process started (installed, activated, restarted): it has no credentials
    /// (nor, V5, the MQTT password), and its alerts feed is followed again.
    pub async fn plugin_started(&self) {
        if let Err(e) = self.refresh_access().await {
            tracing::warn!("surveillance: access list: {e}");
        }
        if let Err(e) = self.deliver_all("the plugin started", true).await {
            tracing::warn!("surveillance: credentials: {e}");
        }
        self.deliver_mqtt("the plugin started").await;
        feed::wake();
    }
}

/// The plugin's unit on the system bus: its `ActiveState`, and its changes.
struct UnitWatch {
    _conn: zbus::Connection,
    unit: zbus::Proxy<'static>,
}

impl UnitWatch {
    async fn connect() -> zbus::Result<Self> {
        let conn = zbus::Connection::system().await?;
        let mgr = zbus::Proxy::new(&conn, SYSTEMD, "/org/freedesktop/systemd1", "org.freedesktop.systemd1.Manager").await?;
        // systemd sends the units' property changes only while a client is subscribed
        mgr.call_method("Subscribe", &()).await?;
        let unit = zbus::Proxy::new(&conn, SYSTEMD, UNIT_PATH, "org.freedesktop.systemd1.Unit").await?;
        Ok(Self { _conn: conn, unit })
    }

    fn state_of(s: &str) -> u8 {
        if s == "active" { UNIT_ACTIVE } else { UNIT_INACTIVE }
    }

    async fn seen(unit: &zbus::Proxy<'static>, state: Option<String>) -> UnitSeen {
        let state = match state {
            Some(s) => Self::state_of(&s),
            None => unit.get_property::<String>("ActiveState").await.map_or(UNIT_UNKNOWN, |s| Self::state_of(&s)),
        };
        let since = unit.get_property::<u64>("ActiveEnterTimestampMonotonic").await.unwrap_or(0);
        UnitSeen { state, since }
    }

    /// The unit as it is now.
    async fn state(&self) -> UnitSeen {
        Self::seen(&self.unit, None).await
    }

    /// The unit's changes from now on (zbus yields the current value first and folds updates a
    /// slow reader missed into the last one: the start time tells a folded restart).
    async fn changes(&self) -> std::pin::Pin<Box<dyn futures_util::Stream<Item = UnitSeen> + Send>> {
        use futures_util::StreamExt;
        let unit = self.unit.clone();
        let s = self.unit.receive_property_changed::<String>("ActiveState").await;
        Box::pin(s.filter_map(move |c| {
            let unit = unit.clone();
            async move {
                let s = c.get().await.ok()?;
                Some(Self::seen(&unit, Some(s)).await)
            }
        }))
    }
}

/// The plugin's unit as seen on the bus: [`UNIT_ACTIVE`] or not, and since when (systemd's
/// `ActiveEnterTimestampMonotonic`, another value at every start; 0 when unknown).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct UnitSeen {
    state: u8,
    since: u64,
}

/// Records `now` in `unit`; true when it is a start whose process has not had the credentials
/// yet: the unit became active, or it is active with another start time (a stop and a start
/// folded into one update). `last_start`: the start time the credentials went to.
fn unit_changed(unit: &AtomicU8, last_start: &mut u64, now: UnitSeen) -> bool {
    let before = unit.swap(now.state, Ordering::SeqCst);
    if now.state != UNIT_ACTIVE {
        return false;
    }
    let start = before != UNIT_ACTIVE || now.since != *last_start;
    *last_start = now.since;
    start
}

/// Calls `started` for every start [`unit_changed`] sees in `changes`; returns when they end.
async fn follow_states<S, F, Fut>(unit: &AtomicU8, mut last_start: u64, mut changes: S, mut started: F)
where
    S: futures_util::Stream<Item = UnitSeen> + Unpin,
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    use futures_util::StreamExt;
    while let Some(now) = changes.next().await {
        if unit_changed(unit, &mut last_start, now) {
            started().await;
        }
    }
}

/// rynasd's start with the unit followed, in the order that loses no start: `changes` was
/// subscribed before `initial` was read (a start after the read is in `changes`), then the
/// startup delivery (skipped while the unit is stopped), then every start in `changes`. A
/// start both read and in `changes` is delivered once ([`unit_changed`]); deliveries are full,
/// so one more would be harmless.
async fn run_watched<S, A, AFut, B, BFut>(unit: &AtomicU8, changes: S, initial: UnitSeen, startup: A, started: B)
where
    S: futures_util::Stream<Item = UnitSeen> + Unpin,
    A: FnOnce() -> AFut,
    AFut: std::future::Future<Output = ()>,
    B: FnMut() -> BFut,
    BFut: std::future::Future<Output = ()>,
{
    unit.store(initial.state, Ordering::SeqCst);
    let last_start = if initial.state == UNIT_ACTIVE { initial.since } else { 0 };
    startup().await;
    follow_states(unit, last_start, changes, started).await;
    unit.store(UNIT_UNKNOWN, Ordering::SeqCst);
}

/// Makes `svc` the service the routes use (once per process; later calls return the first).
pub fn install(svc: Arc<Svc>) -> Arc<Svc> {
    if let Ok(h) = tokio::runtime::Handle::try_current() {
        let _ = RT.set(h);
    }
    SVC.get_or_init(|| svc).clone()
}

/// Starts the service (rynasd's start, inside the runtime): the plugin's unit followed on the
/// system bus (not with `dry`), then the access list and the credentials delivered.
pub fn spawn(root: &Path, state: &Path, admins: AdminPolicy, dry: bool) {
    set_dry(dry);
    // V2: the recordings folder's file again from the state (`/run` is empty after a boot)
    storage::init(root, state, dry);
    let svc = match Svc::new(root, state, admins) {
        Ok(s) => install(Arc::new(s)),
        Err(e) => {
            tracing::warn!("surveillance: camera credentials unavailable: {e}");
            return;
        }
    };
    // V5: the alerts feed, connected while the plugin runs (woken by its starts)
    tokio::spawn(feed::run(svc.clone()));
    tokio::spawn(async move {
        let watch = if dry {
            None
        } else {
            match UnitWatch::connect().await {
                Ok(w) => Some(w),
                Err(e) => {
                    tracing::warn!("surveillance: system bus: {e}: the plugin's restarts are not seen");
                    None
                }
            }
        };
        match watch {
            Some(w) => {
                // subscribed first: a start between the read and the delivery is not lost
                let changes = w.changes().await;
                let initial = w.state().await;
                let s = svc.clone();
                run_watched(&svc.unit, changes, initial, || svc.startup(), move || {
                    let s = s.clone();
                    async move { s.plugin_started().await }
                })
                .await;
                drop(w);
                tracing::warn!("surveillance: the system bus closed: the plugin's restarts are not seen until rynasd restarts");
            }
            None => svc.startup().await,
        }
    });
}

/// The users and groups were applied (rynasd's `after_apply`, on a blocking thread): the
/// access list is written again.
pub fn config_changed(keys: &[String]) {
    if !keys.iter().any(|k| k == rynas_services::USERS_KEY) {
        return;
    }
    let (Some(svc), Some(rt)) = (SVC.get().cloned(), RT.get()) else { return };
    rt.spawn(async move {
        if let Err(e) = svc.refresh_access().await {
            tracing::warn!("surveillance: access list: {e}");
        }
    });
}

/// The service (503 when this rynasd does not manage the plugin).
pub fn svc() -> Res<Arc<Svc>> {
    SVC.get().cloned().ok_or_else(|| Error::new(StatusCode::SERVICE_UNAVAILABLE, error_codes::BACKEND_UNAVAILABLE, "the Surveillance plugin is not managed by this rynasd".into()))
}

/// 501 for a V1 route whose package has not landed yet.
#[allow(dead_code)]
fn not_yet(what: &str) -> Error {
    Error::new(StatusCode::NOT_IMPLEMENTED, error_codes::NOT_AVAILABLE, format!("{what} is not available yet"))
}

/// `GET /v1/surveillance/cameras/{id}/secret` (administrators): set or not, user name.
async fn secret_get(hd: HeaderMap, UrlPath(id): UrlPath<u64>) -> Res<Json<CameraSecretState>> {
    let s = svc()?;
    s.admin(&hd, "camera credentials").await?;
    s.require().await?;
    let v = s.vault.clone();
    Ok(Json(crate::apps::blocking(move || v.state(id)).await.map_err(Error::internal)?))
}

/// `PUT /v1/surveillance/cameras/{id}/secret` (administrators): seal, store, deliver.
async fn secret_put(hd: HeaderMap, UrlPath(id): UrlPath<u64>, Json(body): Json<CameraSecretInput>) -> Res<Json<CameraSecretState>> {
    let s = svc()?;
    let who = s.admin(&hd, "camera credentials").await?;
    s.require().await?;
    check_secret(&body)?;
    let _g = s.lock.lock().await;
    let v = s.vault.clone();
    let state = crate::apps::blocking(move || {
        let mut input = body;
        let r = v.put(id, &input).and_then(|_| v.state(id));
        input.password.zeroize();
        r
    })
    .await
    .map_err(Error::internal)?;
    let v = s.vault.clone();
    let Some(secret) = crate::apps::blocking(move || v.secret(id)).await.map_err(Error::internal)? else {
        return Err(Error::internal("the credentials just stored are gone"));
    };
    s.deliver_one(id, SecretsDelivery { full: false, secrets: vec![secret], removed: Vec::new() }).await?;
    audit(&who, "credentials-set", &format!("camera {id}"));
    Ok(Json(state))
}

/// `DELETE /v1/surveillance/cameras/{id}/secret` (administrators).
async fn secret_delete(hd: HeaderMap, UrlPath(id): UrlPath<u64>) -> Res<Json<CameraSecretState>> {
    let s = svc()?;
    let who = s.admin(&hd, "camera credentials").await?;
    s.require().await?;
    let _g = s.lock.lock().await;
    let v = s.vault.clone();
    let had = crate::apps::blocking(move || v.remove(id)).await.map_err(Error::internal)?;
    if had {
        // a camera the plugin no longer has: nothing more to drop
        match s.deliver_one(id, SecretsDelivery { full: false, secrets: Vec::new(), removed: vec![id] }).await {
            Ok(()) => {}
            Err(e) if e.code() == error_codes::NOT_FOUND => {}
            Err(e) => return Err(e),
        }
        audit(&who, "credentials-removed", &format!("camera {id}"));
    }
    Ok(Json(CameraSecretState { camera_id: id, set: false, username: None }))
}

/// Whether a test's address reaches the same camera endpoints as the saved one: same host
/// (case and IPv6 brackets aside) and the same HTTP, HTTPS, ONVIF and RTSP ports (HTTPS on or
/// off is the scheme). The ONVIF path may differ: it is a path on the same host and port.
pub fn same_endpoint(saved: &CameraAddress, asked: &CameraAddress) -> bool {
    let host = |h: &str| h.trim().trim_start_matches('[').trim_end_matches(']').to_ascii_lowercase();
    host(&saved.host) == host(&asked.host)
        && saved.http_port == asked.http_port
        && saved.https_port == asked.https_port
        && saved.onvif_port == asked.onvif_port
        && saved.rtsp_port == asked.rtsp_port
}

impl Svc {
    /// A saved camera's address, from the plugin (`GET cameras/{id}` as `who`, an
    /// administrator).
    async fn saved_address(&self, who: &str, id: u64) -> Res<CameraAddress> {
        let (sock, who) = (self.paths.socket.clone(), who.to_string());
        let path = format!("/v1/plugins/{PLUGIN_ID}/cameras/{id}");
        let answer = crate::apps::blocking(move || request(&sock, "GET", &path, Some(&who), b"", CALL_TIMEOUT)).await.map_err(|e| {
            tracing::warn!("surveillance: camera {id}'s address: {e}");
            Error::new(StatusCode::BAD_GATEWAY, error_codes::BAD_GATEWAY, "the Surveillance plugin did not give the camera's address".into())
        })?;
        let Some((status, answer)) = answer else {
            return Err(Error::new(StatusCode::SERVICE_UNAVAILABLE, error_codes::BACKEND_UNAVAILABLE, "the Surveillance plugin's socket is not there".into()));
        };
        if !(200..300).contains(&status) {
            return Err(plugin_error(status, &answer));
        }
        serde_json::from_slice::<Camera>(&answer)
            .map(|c| c.address)
            .map_err(|e| Error::new(StatusCode::BAD_GATEWAY, error_codes::BAD_GATEWAY, format!("the plugin's camera {id}: {e}")))
    }
}

/// `POST /v1/surveillance/cameras/test` (administrators): a probe with credentials used once
/// (or a saved camera's stored ones), nothing stored.
///
/// Stored credentials only ever go to the camera's saved address ([`same_endpoint`], the
/// address read from the plugin): a test of another host, port or scheme needs credentials in
/// the request (400 naming `credentials`), so an administrator's session cannot send a
/// camera's password to a host of its choice.
async fn camera_test(hd: HeaderMap, Json(body): Json<CameraTestRequest>) -> Res<Json<ProbeResult>> {
    let s = svc()?;
    let who = s.admin(&hd, "camera tests").await?;
    s.require().await?;
    let CameraTestRequest { address, control, credentials, camera_id } = body;
    let credentials = match (credentials, camera_id) {
        (Some(c), _) => {
            check_secret(&c)?;
            let CameraSecretInput { username, password } = c;
            Some(CameraSecret { camera_id: camera_id.unwrap_or(0), username, password, updated_ms: 0 })
        }
        (None, Some(id)) => {
            let v = s.vault.clone();
            match crate::apps::blocking(move || v.secret(id)).await.map_err(Error::internal)? {
                Some(mut stored) => {
                    let same = match s.saved_address(&who, id).await {
                        Ok(saved) => Ok(same_endpoint(&saved, &address)),
                        Err(e) => Err(e),
                    };
                    if !matches!(same, Ok(true)) {
                        stored.password.zeroize();
                        same?;
                        return Err(Error::invalid(
                            "credentials",
                        format!("the address is not camera {id}'s saved one: enter the user name and password for the new address (stored credentials are only used with the saved address)"),
                        ));
                    }
                    Some(stored)
                }
                None => None,
            }
        }
        (None, None) => None,
    };
    let mut req = ProbeRequest { address, control, credentials, camera_id };
    let body = Zeroizing::new(serde_json::to_vec(&req).map_err(Error::internal)?);
    if let Some(c) = req.credentials.as_mut() {
        c.password.zeroize();
    }
    let sock = s.paths.socket.clone();
    let answer = crate::apps::blocking(move || call(&sock, INTERNAL_PROBE, &body, PROBE_TIMEOUT)).await.map_err(|e| {
        tracing::warn!("surveillance: camera test: {e}");
        Error::new(StatusCode::BAD_GATEWAY, error_codes::BAD_GATEWAY, "the Surveillance plugin did not answer the test".into())
    })?;
    let Some((status, answer)) = answer else {
        return Err(Error::new(StatusCode::SERVICE_UNAVAILABLE, error_codes::BACKEND_UNAVAILABLE, "the Surveillance plugin's socket is not there".into()));
    };
    if !(200..300).contains(&status) {
        return Err(plugin_error(status, &answer));
    }
    serde_json::from_slice(&answer).map(Json).map_err(|e| Error::new(StatusCode::BAD_GATEWAY, error_codes::BAD_GATEWAY, format!("the plugin's answer to the test: {e}")))
}

/// `POST /v1/surveillance/sync` (administrators): access list and full credentials delivery
/// again.
async fn sync_post(hd: HeaderMap) -> Res<StatusCode> {
    let s = svc()?;
    let who = s.admin(&hd, "the surveillance sync").await?;
    s.require().await?;
    s.refresh_access().await.map_err(Error::internal)?;
    s.deliver_all("sync", true).await.map_err(Error::internal)?;
    audit(&who, "sync", "all");
    Ok(StatusCode::NO_CONTENT)
}

pub fn router() -> Router {
    Router::new()
        .route("/v1/surveillance/cameras/{id}/secret", get(secret_get).put(secret_put).delete(secret_delete))
        .route("/v1/surveillance/cameras/test", post(camera_test))
        .route("/v1/surveillance/sync", post(sync_post))
        .merge(discovery::router())
        .merge(storage::router())
        .merge(mqtt::router())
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

    /// Production asks NSS for the plugin's system user; only `--dry-system` takes rynasd's own
    /// uid (the bench, where the plugin runs as the same user).
    #[test]
    fn only_a_dry_rynasd_skips_the_user_lookup() {
        assert!(!DRY.load(Ordering::SeqCst), "off unless main passes --dry-system");
        assert_eq!(system_user("no-such-user-rynas-test"), None);
        set_dry(true);
        let dry = system_user("no-such-user-rynas-test");
        set_dry(false);
        assert_eq!(dry, Some(nix::unistd::getuid().as_raw()));
        assert_eq!(system_user("no-such-user-rynas-test"), None);
    }

    /// The bench-only paths stay off in production: the packaged rynasd unit never passes
    /// `--dry-system` (the plugin user's uid would be rynasd's own) and the plugin's unit never
    /// passes `--trust-uid` (a uid besides root on its internal routes); neither takes options
    /// from the environment.
    #[test]
    fn the_packaged_units_never_enable_the_bench_paths() {
        let pkg = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../packaging");
        for (unit, flag) in [("systemd/rynasd.service", "--dry-system"), ("surveillance/rynas-surveillanced.service", "--trust-uid")] {
            let text = std::fs::read_to_string(pkg.join(unit)).unwrap();
            let exec: Vec<&str> = text.lines().filter(|l| l.trim_start().starts_with("ExecStart")).collect();
            assert!(!exec.is_empty(), "{unit}");
            for l in exec {
                assert!(!l.contains(flag) && !l.contains('$'), "{unit}: {l}");
            }
            assert!(!text.contains(flag), "{unit} mentions {flag}");
        }
    }

    #[tokio::test]
    async fn not_installed_is_a_conflict() {
        let d = tempfile::tempdir().unwrap();
        let e = require_installed(d.path().to_path_buf()).await.unwrap_err();
        let r = axum::response::IntoResponse::into_response(e);
        assert_eq!(r.status(), StatusCode::CONFLICT);
    }

    const PW: &str = "Vault-Test-Pass-7731";

    #[test]
    fn the_vault_seals_lists_and_prunes() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let v = Vault::open(d.path(), &d.path().join("notify")).unwrap();
        assert_eq!(v.state(3).unwrap(), CameraSecretState { camera_id: 3, set: false, username: None });
        assert!(v.delivery().unwrap().secrets.is_empty());
        v.put(3, &CameraSecretInput { username: "viewer".into(), password: PW.into() }).unwrap();
        v.put(4, &CameraSecretInput { username: "admin".into(), password: "other-pass".into() }).unwrap();
        let raw = std::fs::read_to_string(&v.path).unwrap();
        assert!(!raw.contains(PW) && raw.contains("viewer"), "{raw}");
        assert_eq!(std::fs::metadata(&v.path).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(std::fs::metadata(v.path.parent().unwrap()).unwrap().permissions().mode() & 0o777, 0o700);
        assert_eq!(v.state(3).unwrap(), CameraSecretState { camera_id: 3, set: true, username: Some("viewer".into()) });
        assert_eq!(v.secret(3).unwrap().unwrap().password, PW);
        let all = v.delivery().unwrap();
        assert!(all.full);
        assert_eq!(all.secrets.iter().map(|s| s.camera_id).collect::<Vec<_>>(), vec![3, 4]);
        // the same key opens it again (rynasd restarted)
        let v2 = Vault::open(d.path(), &d.path().join("notify")).unwrap();
        assert_eq!(v2.secret(3).unwrap().unwrap().password, PW);
        assert_eq!(v.prune(&SecretsAck { unknown: vec![4, 9] }).unwrap(), vec![4]);
        assert!(!v.state(4).unwrap().set);
        assert!(v.remove(3).unwrap());
        assert!(!v.remove(3).unwrap());
        assert!(v.secret(3).unwrap().is_none());
    }

    #[test]
    fn answers_are_read_whole_or_chunked() {
        let (s, b) = parse_answer(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\n{}").unwrap();
        assert_eq!((s, b.as_slice()), (200, b"{}".as_slice()));
        let (s, b) = parse_answer(b"HTTP/1.1 202 Accepted\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n2;x=y\r\nde\r\n0\r\n\r\n").unwrap();
        assert_eq!((s, b.as_slice()), (202, b"abcde".as_slice()));
        assert!(parse_answer(b"garbage").is_err());
        assert!(parse_answer(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\nff\r\nab").is_err());
        // a chunk size near the largest number is a cut answer, not a crash
        assert!(parse_answer(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\nffffffffffffffff\r\nab\r\n").is_err());
    }

    #[test]
    fn the_access_list_grows_its_revision() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let p = Paths::new(d.path()).access;
        let u = AccessUser { name: "bob".into(), groups: vec!["family".into()], admin: false };
        assert_eq!(write_access(&p, vec![u.clone()]).unwrap(), 1);
        assert_eq!(write_access(&p, vec![u.clone()]).unwrap(), 2);
        assert_eq!(read_access(&p).unwrap(), AccessFile { revision: 2, users: vec![u] });
        assert_eq!(std::fs::metadata(&p).unwrap().permissions().mode() & 0o777, 0o644);
    }

    #[test]
    fn bad_credentials_name_the_field_not_the_value() {
        let ok = CameraSecretInput { username: "admin".into(), password: String::new() };
        assert!(check_secret(&ok).is_ok(), "an empty password is allowed (some cameras ship so)");
        for (u, p, field) in [("", "x", "username"), ("a:b", "x", "username"), ("admin", "bad\npass", "password")] {
            let e = check_secret(&CameraSecretInput { username: u.into(), password: p.into() }).unwrap_err();
            let r = axum::response::IntoResponse::into_response(e);
            assert_eq!(r.status(), StatusCode::BAD_REQUEST, "{field}");
        }
    }

    #[test]
    fn plugin_errors_keep_known_codes() {
        let e = plugin_error(404, br#"{"code":"not_found","message":"no camera"}"#);
        assert_eq!(e.code(), error_codes::NOT_FOUND);
        let e = plugin_error(500, br#"{"code":"made_up","message":"x"}"#);
        assert_eq!(e.code(), error_codes::BAD_GATEWAY);
        assert_eq!(plugin_error(200, b"").code(), error_codes::BAD_GATEWAY);
    }

    /// How many deliveries the plugin gets: one at the start when it was running (`startup`
    /// skips them while the unit is stopped), then one per start in `changes`.
    async fn deliveries(initial: UnitSeen, changes: Vec<UnitSeen>) -> u32 {
        let unit = AtomicU8::new(UNIT_UNKNOWN);
        let n = std::cell::Cell::new(0u32);
        let (u, c) = (&unit, &n);
        let startup = move || async move {
            if u.load(Ordering::SeqCst) != UNIT_INACTIVE {
                c.set(c.get() + 1);
            }
        };
        let started = move || async move { c.set(c.get() + 1) };
        run_watched(&unit, futures_util::stream::iter(changes), initial, startup, started).await;
        assert_eq!(unit.load(Ordering::SeqCst), UNIT_UNKNOWN, "unknown once the bus closed");
        n.get()
    }

    /// The subscription comes before the read, and zbus yields the current value first and
    /// folds what a slow reader missed: a start is never lost, nor delivered twice.
    #[tokio::test]
    async fn no_start_is_lost_or_delivered_twice() {
        let (on, off) = (|since| UnitSeen { state: UNIT_ACTIVE, since }, UnitSeen { state: UNIT_INACTIVE, since: 0 });
        // running: the start delivery; the stream's first value is the same start
        assert_eq!(deliveries(on(10), vec![on(10)]).await, 1);
        // stopped when read, started before the startup ran: seen in the stream
        assert_eq!(deliveries(off, vec![off, on(20)]).await, 1);
        // started between the subscription and the read: read active, the stream repeats it
        assert_eq!(deliveries(on(30), vec![on(30)]).await, 1);
        // restarted while the startup delivered (stop and start folded into one update)
        assert_eq!(deliveries(on(10), vec![on(10), on(40)]).await, 2);
        // stopped and started again
        assert_eq!(deliveries(on(10), vec![on(10), off, on(50)]).await, 2);
        // stopped all along
        assert_eq!(deliveries(off, vec![off]).await, 0);
        // start time unknown (0): a change of the state still counts
        assert_eq!(deliveries(off, vec![on(0), on(0)]).await, 1);
    }

    #[test]
    fn stored_credentials_need_the_saved_endpoint() {
        let saved = CameraAddress { host: "Cam.Lan".into(), http_port: 80, https_port: Some(443), onvif_port: Some(888), onvif_path: None, rtsp_port: None };
        assert!(same_endpoint(&saved, &saved.clone()));
        assert!(same_endpoint(&saved, &CameraAddress { host: " cam.lan ".into(), onvif_path: Some("/onvif/x".into()), ..saved.clone() }));
        let v6 = CameraAddress { host: "fe80::1".into(), ..saved.clone() };
        assert!(same_endpoint(&v6, &CameraAddress { host: "[FE80::1]".into(), ..saved.clone() }));
        for other in [
            CameraAddress { host: "evil.example".into(), ..saved.clone() },
            CameraAddress { http_port: 8080, ..saved.clone() },
            CameraAddress { https_port: None, ..saved.clone() },
            CameraAddress { onvif_port: None, ..saved.clone() },
            CameraAddress { rtsp_port: Some(10554), ..saved.clone() },
        ] {
            assert!(!same_endpoint(&saved, &other), "{other:?}");
        }
    }

    fn no_groups(_: &str) -> Option<Vec<String>> {
        None
    }

    fn lookup(u: &str) -> Option<Vec<String>> {
        match u {
            "ad-admin" => Some(vec!["rynas-admin".into()]),
            "alice" => Some(vec!["family".into()]),
            _ => None,
        }
    }

    /// root is always named (an administrator), with no NAS user too; directory users and the
    /// administrators' groups' members come in; names the plugin refuses stay out.
    #[test]
    fn the_access_list_names_root_directory_users_and_admins() {
        let passwd = "root:x:0:0:root:/root:/bin/bash\ndaemon:x:1:1::/usr/sbin:/usr/sbin/nologin\n";
        let names = user_names(passwd, Vec::new(), Vec::new());
        assert_eq!(names.iter().map(String::as_str).collect::<Vec<_>>(), vec!["root"]);
        let admins = AdminPolicy::new(vec!["rynas-admin".into()], no_groups);
        let users = access_users(names, &|_| Ok(None), &admins);
        assert_eq!(users, vec![AccessUser { name: "root".into(), groups: Vec::new(), admin: true }]);
        let passwd = format!("{passwd}bob:x:1000:1000::/home/bob:/bin/bash\n");
        let names = user_names(&passwd, vec!["alice".into(), "EXAMPLE\\carol".into()], vec!["ad-admin".into(), "bob".into()]);
        assert_eq!(names.iter().map(String::as_str).collect::<Vec<_>>(), vec!["ad-admin", "alice", "bob", "root"]);
        let admins = AdminPolicy::new(vec!["rynas-admin".into()], lookup);
        let groups = |u: &str| if u == "bob" { Err("directory down".to_string()) } else { Ok(lookup(u)) };
        let users = access_users(names, &groups, &admins);
        assert_eq!(
            users.iter().map(|u| (u.name.as_str(), u.groups.clone(), u.admin)).collect::<Vec<_>>(),
            vec![
                ("ad-admin", vec!["rynas-admin".to_string()], true),
                ("alice", vec!["family".to_string()], false),
                ("bob", Vec::new(), false),
                ("root", Vec::new(), true),
            ]
        );
        // the real lookups answer for a dry root without asking NSS's list
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("passwd");
        std::fs::write(&p, "root:x:0:0:root:/root:/bin/bash\n").unwrap();
        let users = system_users(&p, &AdminPolicy::new(vec!["rynas-admin".into()], no_groups), false).unwrap();
        assert_eq!(users.iter().map(|u| (u.name.as_str(), u.admin)).collect::<Vec<_>>(), vec![("root", true)]);
    }
}
