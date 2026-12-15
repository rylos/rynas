//! MQTT client and Home Assistant discovery (V5, D-SV-MQTT, `docs/surveillance/v5-work-packages.md`
//! package M; design in `docs/surveillance/01-architecture.md` §13).
//!
//! **Owner: work package M.** The signatures below are the frozen contract the integrator
//! wires (`server::Ctx::mqtt`, `main.rs`, `api::routes`, `server::serve`).
//!
//! - Settings in the index (`meta` key `mqtt`, JSON [`MqttSettings`]), `GET`/`PUT mqtt` for
//!   administrators; a `PUT` restarts the client. The broker's password comes from rynasd
//!   (`internal/mqtt-secret`, root only), stays in RAM (wiped on drop) and is never logged or
//!   answered: [`MqttStatus::password_set`] only.
//! - The client ([`client`]): last will `<base>/status` = `offline` (retained), `online` once
//!   connected; per camera one Home Assistant device (`rynas_<nas>_<camera id>`, `<nas>` from
//!   the machine id, hashed) with a motion `binary_sensor`, a `camera` fed with JPEG snapshots on
//!   `<base>/<cam>/snapshot`, a record mode `select` and a last event `sensor`; `<base>/<cam>/event`
//!   on each motion start and end; `<base>/<cam>/trigger` (`ON`/`OFF`/empty) makes a manual
//!   event. Anyone who may publish on the broker can switch record modes and trigger events:
//!   the broker's own access rules guard those topics.
//! - Camera changes reach discovery at the next camera signal, the next connection, or at once
//!   through [`Mqtt::cameras_changed`].

use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use axum::body::Bytes;
use axum::extract::State;
use axum::extract::rejection::JsonRejection;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use rusqlite::{Connection, OptionalExtension, params};
use rynas_api_types::error_codes;
use rynas_api_types::surveillance::internal::{INTERNAL_MQTT_SECRET, MqttSecretDelivery};
use rynas_api_types::surveillance::{CameraInput, MqttSettings, MqttState, MqttStatus, RecordMode};
use sha2::Digest;
use tokio::sync::broadcast;
use zeroize::Zeroizing;

use crate::alerts::Signal;
use crate::api::path;
use crate::api::settings::{forbidden, invalid};
use crate::camera::{Registry, rights, store};
use crate::drivers::now_ms;
use crate::pipeline::Pipeline;
use crate::server::{Ctx, Fail, user_of, with_db};

mod client;
mod discovery;
#[cfg(test)]
mod test_broker;
#[cfg(test)]
mod tests;

/// The `meta` key of the settings.
const META_KEY: &str = "mqtt";

/// A snapshot source (the alerts' in the daemon).
pub(crate) type SnapshotFn = Arc<dyn Fn(u64) -> Pin<Box<dyn Future<Output = Option<Arc<Vec<u8>>>> + Send>> + Send + Sync>;
/// A camera signal source (the alerts' in the daemon).
pub(crate) type SubscribeFn = Arc<dyn Fn() -> broadcast::Receiver<Signal> + Send + Sync>;

/// What the client uses of the daemon.
#[derive(Clone)]
pub(crate) struct Deps {
    db: Arc<Mutex<Connection>>,
    registry: Arc<Registry>,
    pipeline: Arc<Pipeline>,
    subscribe: SubscribeFn,
    snapshot: SnapshotFn,
    version: &'static str,
    /// This NAS in unique ids and topics.
    nas: String,
}

/// The status the routes show.
#[derive(Default)]
pub(crate) struct Shared {
    live: Mutex<(MqttState, Option<String>, Option<u64>)>,
    published: AtomicU64,
}

impl Shared {
    fn set(&self, state: MqttState, error: Option<String>) {
        let mut l = self.live.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(e) = &error
            && l.1.as_ref() != Some(e)
        {
            // once per new error, not at every retry
            tracing::warn!("mqtt: {e}");
        }
        if l.0 != state || l.1 != error {
            *l = (state, error, Some(now_ms()));
        }
    }

    fn count(&self) {
        self.published.fetch_add(1, Ordering::Relaxed);
    }
}

/// The MQTT client's state.
#[derive(Default)]
pub struct Mqtt {
    deps: OnceLock<Deps>,
    settings: Mutex<MqttSettings>,
    password: Mutex<Option<Zeroizing<String>>>,
    shared: Arc<Shared>,
    /// The running client; restarts are serialized here.
    runner: tokio::sync::Mutex<Option<client::Runner>>,
    /// The running client's commands, for [`Mqtt::cameras_changed`].
    cmd: Mutex<Option<tokio::sync::mpsc::UnboundedSender<client::Cmd>>>,
}

impl std::fmt::Debug for Mqtt {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Mqtt").finish_non_exhaustive()
    }
}

impl Mqtt {
    /// Reads the settings and starts the client when enabled (once, at the daemon's start,
    /// after `Alerts::attach`).
    pub fn attach(&self, ctx: &Ctx) {
        let alerts = ctx.alerts.clone();
        let snap = ctx.alerts.clone();
        let subscribe: SubscribeFn = Arc::new(move || alerts.subscribe());
        let snapshot: SnapshotFn = Arc::new(move |camera| {
            let a = snap.clone();
            Box::pin(async move { a.snapshot(camera).await })
        });
        self.attach_with(ctx, subscribe, snapshot, nas_id());
    }

    /// [`Mqtt::attach`] with the signal and snapshot sources and the NAS id given (tests).
    pub(crate) fn attach_with(&self, ctx: &Ctx, subscribe: SubscribeFn, snapshot: SnapshotFn, nas: String) {
        let deps = Deps { db: ctx.db.clone(), registry: ctx.registry.clone(), pipeline: ctx.pipeline.clone(), subscribe, snapshot, version: ctx.version, nas };
        if self.deps.set(deps).is_err() {
            return;
        }
        let saved = {
            let c = ctx.db.lock().unwrap_or_else(|e| e.into_inner());
            load(&c)
        };
        let s = match saved {
            Ok(s) => s,
            Err(e) => {
                tracing::error!("mqtt: the settings could not be read: {e}");
                MqttSettings::default()
            }
        };
        let enabled = s.enabled;
        let needs_password = !s.username.is_empty();
        *self.settings.lock().unwrap_or_else(|e| e.into_inner()) = s;
        if !enabled {
            return;
        }
        let me = ctx.mqtt.clone();
        tokio::spawn(async move {
            // rynasd delivers the password right after the start: wait a little for it rather
            // than knock on the broker without it
            if needs_password {
                for _ in 0..50 {
                    if me.password.lock().unwrap_or_else(|e| e.into_inner()).is_some() {
                        break;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                }
            }
            if me.runner.lock().await.is_none() {
                me.restart().await;
            }
        });
    }

    /// The daemon stops: offline published, the connection closed.
    pub async fn shutdown(&self) {
        *self.cmd.lock().unwrap_or_else(|e| e.into_inner()) = None;
        if let Some(r) = self.runner.lock().await.take() {
            r.stop().await;
        }
    }

    /// Cameras were added, renamed, changed or deleted: discovery follows at once (without
    /// this call, at the next camera signal or connection).
    pub fn cameras_changed(&self) {
        if let Some(tx) = self.cmd.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
            let _ = tx.send(client::Cmd::Resync);
        }
    }

    /// Stops the running client and starts one with the current settings when enabled.
    async fn restart(&self) {
        let mut runner = self.runner.lock().await;
        *self.cmd.lock().unwrap_or_else(|e| e.into_inner()) = None;
        if let Some(r) = runner.take() {
            r.stop().await;
        }
        let s = self.settings.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let Some(deps) = self.deps.get() else { return };
        if !s.enabled {
            self.shared.set(MqttState::Off, None);
            return;
        }
        let password = self.password.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let r = client::start(deps.clone(), s, password, self.shared.clone());
        *self.cmd.lock().unwrap_or_else(|e| e.into_inner()) = Some(r.cmd.clone());
        *runner = Some(r);
    }

    fn status(&self) -> MqttStatus {
        let (state, error, since_ms) = self.shared.live.lock().unwrap_or_else(|e| e.into_inner()).clone();
        MqttStatus {
            settings: self.settings.lock().unwrap_or_else(|e| e.into_inner()).clone(),
            state,
            password_set: self.password.lock().unwrap_or_else(|e| e.into_inner()).is_some(),
            error,
            since_ms,
            published: self.shared.published.load(Ordering::Relaxed),
        }
    }
}

/// This NAS's id in unique ids and topics: the machine id, hashed (never the id itself), 12
/// hex characters; the host name when there is no machine id.
fn nas_id() -> String {
    let read = |p: &str| std::fs::read_to_string(p).ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
    let src = read("/etc/machine-id").or_else(|| read("/var/lib/dbus/machine-id")).or_else(|| read("/proc/sys/kernel/hostname")).unwrap_or_default();
    let h = sha2::Sha256::digest(format!("rynas-surveillance-mqtt:{src}").as_bytes());
    h.iter().take(6).map(|b| format!("{b:02x}")).collect()
}

/// The saved settings (defaults when none).
fn load(c: &Connection) -> Result<MqttSettings, String> {
    let v: Option<String> = c.query_row("SELECT value FROM meta WHERE key = ?1", params![META_KEY], |r| r.get(0)).optional().map_err(|e| e.to_string())?;
    Ok(v.and_then(|v| serde_json::from_str(&v).ok()).unwrap_or_default())
}

fn save(c: &Connection, s: &MqttSettings) -> Result<(), String> {
    let v = serde_json::to_string(s).map_err(|e| e.to_string())?;
    c.execute("INSERT INTO meta (key, value) VALUES (?1, ?2) ON CONFLICT (key) DO UPDATE SET value = excluded.value", params![META_KEY, v]).map_err(|e| e.to_string())?;
    Ok(())
}

/// A topic prefix: levels without wildcards, `$`, NUL or empty levels.
fn check_topic(t: &str, what: &str) -> Result<(), String> {
    let ok = !t.is_empty()
        && t.len() <= 128
        && !t.starts_with('$')
        && !t.chars().any(|c| matches!(c, '+' | '#' | '\0') || c.is_control() || c.is_whitespace())
        && t.split('/').all(|l| !l.is_empty());
    if ok { Ok(()) } else { Err(format!("{what} must be 1 to 128 characters of topic levels, without wildcards, spaces or empty levels")) }
}

/// The settings' bounds (trimmed first).
pub(crate) fn check_settings(s: &MqttSettings) -> Result<(), String> {
    let host_ok = s.host.len() <= 253 && s.host.chars().all(|c| c.is_ascii_alphanumeric() || ".-_:[]".contains(c)) && !s.host.starts_with('-');
    if !host_ok {
        return Err("host must be a host name or an IP address".into());
    }
    if s.enabled && s.host.is_empty() {
        return Err("host is needed to connect".into());
    }
    if s.port == 0 {
        return Err("port must be between 1 and 65535".into());
    }
    if s.username.len() > 256 || s.username.chars().any(char::is_control) {
        return Err("username must be at most 256 characters, without control characters".into());
    }
    check_topic(&s.base_topic, "base_topic")?;
    check_topic(&s.discovery_prefix, "discovery_prefix")?;
    if s.base_topic == s.discovery_prefix {
        return Err("base_topic and discovery_prefix must differ".into());
    }
    Ok(())
}

/// Sets camera `id`'s record mode override, saves it as `PUT cameras/{id}` does and syncs its
/// recorder; the effective mode, or `None` when the camera is gone.
async fn set_record_mode(deps: &Deps, id: u64, mode: RecordMode) -> Result<Option<RecordMode>, String> {
    let db = deps.db.clone();
    let saved = tokio::task::spawn_blocking(move || {
        let c = db.lock().unwrap_or_else(|e| e.into_inner());
        let Some(cam) = store::one(&c, id)? else { return Ok(None) };
        let mut overrides = cam.overrides.clone();
        overrides.record_mode = Some(mode);
        let input = CameraInput { name: cam.name, enabled: cam.enabled, address: cam.address, control: cam.control, events: cam.events, streams: cam.streams, overrides, probed: None, auto_restart: None };
        if !store::update(&c, id, &input)? {
            return Ok(None);
        }
        store::one(&c, id)
    })
    .await
    .map_err(|e| e.to_string())??;
    let Some(cam) = saved else { return Ok(None) };
    let now = cam.effective.record_mode;
    deps.registry.upsert(cam, None);
    deps.pipeline.sync(id);
    Ok(Some(now))
}

fn admin(ctx: &Ctx, h: &HeaderMap) -> Result<(), Fail> {
    let user = user_of(h)?;
    if rights::is_admin(&ctx.access, &user) { Ok(()) } else { Err(forbidden("the MQTT settings")) }
}

/// `GET mqtt` (administrators).
async fn get_settings(State(ctx): State<Ctx>, h: HeaderMap) -> Result<Json<MqttStatus>, Fail> {
    admin(&ctx, &h)?;
    Ok(Json(ctx.mqtt.status()))
}

/// `PUT mqtt` (administrators): saved, then the client restarted with them.
async fn put_settings(State(ctx): State<Ctx>, h: HeaderMap, body: Result<Json<MqttSettings>, JsonRejection>) -> Result<Json<MqttStatus>, Fail> {
    admin(&ctx, &h)?;
    let Ok(Json(mut s)) = body else { return Err(Fail(StatusCode::BAD_REQUEST, error_codes::BAD_REQUEST, "the MQTT settings could not be read".into())) };
    s.host = s.host.trim().to_string();
    s.username = s.username.trim().to_string();
    s.base_topic = s.base_topic.trim().to_string();
    s.discovery_prefix = s.discovery_prefix.trim().to_string();
    check_settings(&s).map_err(invalid)?;
    let saved = s.clone();
    with_db(&ctx, move |c| save(c, &saved)).await?;
    *ctx.mqtt.settings.lock().unwrap_or_else(|e| e.into_inner()) = s;
    ctx.mqtt.restart().await;
    Ok(Json(ctx.mqtt.status()))
}

/// `POST internal/mqtt-secret` (root): the broker's password, RAM only. A body that does not
/// read answers a fixed message (serde's own could quote a value).
async fn secret(State(ctx): State<Ctx>, body: Bytes) -> Result<Response, Fail> {
    let Ok(d) = serde_json::from_slice::<MqttSecretDelivery>(&body) else {
        return Err(Fail(StatusCode::BAD_REQUEST, error_codes::BAD_REQUEST, "the MQTT secret could not be read".into()));
    };
    drop(body);
    let new = d.password.map(Zeroizing::new).filter(|p| !p.is_empty());
    let changed = {
        let mut p = ctx.mqtt.password.lock().unwrap_or_else(|e| e.into_inner());
        let changed = *p != new;
        *p = new;
        changed
    };
    let enabled = ctx.mqtt.settings.lock().unwrap_or_else(|e| e.into_inner()).enabled;
    if changed && enabled {
        tracing::info!("mqtt: the broker's password changed: reconnecting");
        ctx.mqtt.restart().await;
    }
    Ok(StatusCode::NO_CONTENT.into_response())
}

/// The administrators' routes: `GET`/`PUT mqtt`.
pub fn routes() -> Router<Ctx> {
    Router::new().route(&path("mqtt"), get(get_settings).put(put_settings))
}

/// The root-only routes (merged under `api::root_only`): `internal/mqtt-secret`.
pub fn internal_routes() -> Router<Ctx> {
    Router::new().route(INTERNAL_MQTT_SECRET, post(secret))
}
