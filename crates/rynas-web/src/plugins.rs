//! Optional plugins (`docs/photos/01-architecture.md` §1, [`rynas_api_types::plugins`]): a
//! plugin package brings its own daemon, socket-activated on
//! `/run/rynas/plugins/<id>.sock`, and a manifest in `/usr/share/rynas/plugins/<id>/`.
//!
//! - `GET /api/v1/plugins`: the installed manifests ([`PluginList`]).
//! - `/api/v1/plugins/<id>/…`: forwarded to that socket as `/v1/plugins/<id>/…` with the
//!   session user (`x-rynas-user`), streaming both ways like the file manager
//!   ([`crate::files`]); 404 [`error_codes::PLUGIN_NOT_INSTALLED`] without the socket.
//! - WebSocket handshakes on the same paths ([`forward_upgrade`], `docs/surveillance/01-architecture.md`
//!   §10): a browser session must come from the interface's own origin ([`same_origin`]), at
//!   most [`MAX_UPGRADES_PER_USER`] per user; on the plugin's `101` the two upgraded
//!   connections are joined until either side closes or the session ends.
//!
//! Open to every signed-in user: the plugin decides what each one may see, from the user it
//! is given. Session and CSRF checks have already run ([`crate::auth::require_session`]),
//! and so has the check of the routes a paired device may not use.
//!
//! The socket is trusted only when its server is root or rynas-web's own uid
//! ([`RynasdClient`]'s check): a socket activated by systemd belongs to root, and the folder
//! is root's, so only root can put a socket there. Not installed costs nothing: no process,
//! one `stat` per request.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::extract::{Path as UrlPath, Request, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, Version, header};
use hyper_util::rt::TokioIo;
use rynas_api_types::UserInfo;
use rynas_auth::AuthService;
use rynas_auth::session::{SessionData, SessionId};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, get};
use axum::{Extension, Json, Router};
use http_body_util::{BodyExt, Limited};
use rynas_api_types::error_codes;
use rynas_api_types::plugins::{API_VERSION, Manifest, PluginInfo, PluginList, RUN_DIR, SHARE_DIR, ui_url, valid_id, valid_ui_file};

use crate::app::AppState;
use crate::auth::CurrentSession;
use crate::error::Error;
use crate::rynasd_client::{RynasdClient, UpstreamError};

/// Largest request body forwarded to a plugin: an upload chunk, as for the file manager.
pub const MAX_BODY: usize = crate::files::MAX_UPLOAD;

/// Where the plugins' sockets and manifests are, and the upgraded connections open through
/// them.
#[derive(Debug, Clone)]
pub struct Plugins {
    run_dir: PathBuf,
    share_dir: PathBuf,
    /// Upgraded (WebSocket) connections open now, per user (realm, name).
    upgrades: Arc<Mutex<HashMap<(String, String), usize>>>,
}

impl Default for Plugins {
    fn default() -> Self {
        Self::new(RUN_DIR, SHARE_DIR)
    }
}

impl Plugins {
    pub fn new(run_dir: impl Into<PathBuf>, share_dir: impl Into<PathBuf>) -> Self {
        Self { run_dir: run_dir.into(), share_dir: share_dir.into(), upgrades: Default::default() }
    }

    /// A place for one more upgraded connection of `user`, or `None` at
    /// [`MAX_UPGRADES_PER_USER`]. The place is given back when the slot is dropped.
    fn take_upgrade(&self, user: &UserInfo) -> Option<UpgradeSlot> {
        let key = (user.realm.clone(), user.username.clone());
        let mut table = self.upgrades.lock().unwrap_or_else(|e| e.into_inner());
        let n = table.entry(key.clone()).or_insert(0);
        if *n >= MAX_UPGRADES_PER_USER {
            return None;
        }
        *n += 1;
        Some(UpgradeSlot { table: self.upgrades.clone(), key })
    }

    /// The socket of plugin `id` (a valid id).
    fn socket(&self, id: &str) -> PathBuf {
        self.run_dir.join(format!("{id}.sock"))
    }

    /// The interface files of plugin `id` (a valid id).
    fn ui_dir(&self, id: &str) -> PathBuf {
        self.share_dir.join(id).join("ui")
    }

    /// The installed plugins, sorted by id. A manifest that cannot be read or whose id is not
    /// its folder's is skipped (logged): a broken package never breaks the list.
    pub fn list(&self) -> PluginList {
        let Ok(dir) = std::fs::read_dir(&self.share_dir) else {
            return PluginList::default();
        };
        let mut plugins: Vec<PluginInfo> = dir
            .flatten()
            .filter_map(|e| {
                let id = e.file_name().into_string().ok().filter(|id| valid_id(id))?;
                let m = read_manifest(&e.path().join("manifest.toml"), &id)
                    .map_err(|err| tracing::warn!("plugin {id}: {err}"))
                    .ok()?;
                let (available, compatible) = (self.socket(&id).exists(), m.api <= API_VERSION);
                let ui = m
                    .ui
                    .filter(|f| available && compatible && valid_ui_file(f) && self.ui_dir(&id).join(f).is_file())
                    .map(|f| ui_url(&id, &f));
                Some(PluginInfo { available, compatible, id, name: m.name, version: m.version, ui })
            })
            .collect();
        plugins.sort_by(|a, b| a.id.cmp(&b.id));
        PluginList { plugins }
    }
}

fn read_manifest(path: &Path, id: &str) -> Result<Manifest, String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let m: Manifest = toml::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))?;
    if m.id != id {
        return Err(format!("{}: id {:?} differs from its folder", path.display(), m.id));
    }
    Ok(m)
}

/// `GET /plugin-ui/<id>/<file>`: the files of an installed plugin's interface (static, served
/// to anyone like the rynas interface itself; the plugin's API checks the session). Names with
/// a content hash are immutable, the rest revalidated; `.br`/`.gz` siblings are used.
async fn ui_file(State(plugins): State<std::sync::Arc<Plugins>>, UrlPath((id, file)): UrlPath<(String, String)>, req: Request) -> Response {
    use tower::ServiceExt;
    if !valid_id(&id) || !valid_ui_file(&file) {
        return StatusCode::NOT_FOUND.into_response();
    }
    let path = plugins.ui_dir(&id).join(&file);
    let wasm = file.ends_with(".wasm");
    let mut r = match tower_http::services::ServeFile::new(&path).precompressed_br().precompressed_gzip().oneshot(req).await {
        Ok(r) => r.map(Body::new),
        Err(e) => match e {},
    };
    if r.status().is_success() || r.status() == StatusCode::NOT_MODIFIED {
        let cache = if crate::static_files::is_hashed(&file) { "public, max-age=31536000, immutable" } else { "no-cache" };
        r.headers_mut().insert(header::CACHE_CONTROL, header::HeaderValue::from_static(cache));
        // some MIME tables lack .wasm: streaming compilation needs this type
        if wasm {
            r.headers_mut().insert(header::CONTENT_TYPE, header::HeaderValue::from_static("application/wasm"));
        }
    }
    r
}

/// The routes of the plugins' interface files (outside `/api`, no session needed).
pub fn ui_routes(plugins: std::sync::Arc<Plugins>) -> Router {
    Router::new().route("/plugin-ui/{id}/{*file}", get(ui_file)).with_state(plugins)
}

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/plugins", get(list))
        .route("/plugins/{id}", any(forward))
        .route("/plugins/{id}/{*rest}", any(forward))
}

async fn list(State(st): State<AppState>) -> Json<PluginList> {
    let plugins = st.plugins.clone();
    Json(tokio::task::spawn_blocking(move || plugins.list()).await.unwrap_or_default())
}

/// Request headers that reach the plugin.
const REQUEST_HEADERS: [HeaderName; 4] = [header::CONTENT_TYPE, header::CONTENT_LENGTH, header::RANGE, header::IF_NONE_MATCH];

/// Answer headers that reach the client: those of the file manager plus the entity tag of
/// cacheable answers (thumbnails).
fn answer_headers() -> [HeaderName; 11] {
    [
        HeaderName::from_static("x-accel-buffering"),
        header::CONTENT_TYPE,
        header::CONTENT_LENGTH,
        header::CONTENT_DISPOSITION,
        header::CONTENT_RANGE,
        header::ACCEPT_RANGES,
        header::CONTENT_SECURITY_POLICY,
        header::CACHE_CONTROL,
        header::LAST_MODIFIED,
        header::ETAG,
        header::VARY,
    ]
}

fn not_installed(id: &str) -> Response {
    Error::new(StatusCode::NOT_FOUND, error_codes::PLUGIN_NOT_INSTALLED, format!("plugin {id} is not installed")).into_response()
}

async fn forward(
    State(st): State<AppState>,
    Extension(CurrentSession(session)): Extension<CurrentSession>,
    UrlPath(params): UrlPath<Vec<(String, String)>>,
    req: Request,
) -> Response {
    let id = params.into_iter().find(|(k, _)| k == "id").map(|(_, v)| v).unwrap_or_default();
    if !valid_id(&id) {
        return not_installed(&id);
    }
    let socket = st.plugins.socket(&id);
    if !socket.exists() {
        return not_installed(&id);
    }
    if wants_websocket(&req) {
        return forward_upgrade(&st, session, &id, socket, req).await;
    }
    let (parts, body) = req.into_parts();
    let declared = parts.headers.get(header::CONTENT_LENGTH).and_then(|v| v.to_str().ok()).and_then(|v| v.parse::<u64>().ok());
    if declared.is_some_and(|n| n > MAX_BODY as u64) {
        return Error::new(StatusCode::PAYLOAD_TOO_LARGE, error_codes::PAYLOAD_TOO_LARGE, format!("request body over {MAX_BODY} bytes")).into_response();
    }
    let target = plugin_target(&parts.uri);
    let headers: Vec<_> = REQUEST_HEADERS.iter().filter_map(|n| parts.headers.get(n).map(|v| (n.clone(), v.clone()))).collect();
    let body = Body::new(Limited::new(body, MAX_BODY).map_err(axum::Error::new));
    let client = RynasdClient::new(socket);
    let resp = match client.send_stream(parts.method, &target, &session.user.username, &headers, body).await {
        Ok(r) => r,
        Err(UpstreamError::Unavailable(m)) => {
            tracing::warn!("plugin {id}: {m}");
            return Error::new(StatusCode::SERVICE_UNAVAILABLE, error_codes::BACKEND_UNAVAILABLE, format!("the {id} plugin does not answer")).into_response();
        }
        Err(e) => return Error::from(e).into_response(),
    };
    plugin_answer(resp)
}

/// The plugin's path for a request inside the `/api/v1` nest, where the path is relative:
/// `/plugins/photos/status` → `/v1/plugins/photos/status`.
fn plugin_target(uri: &axum::http::Uri) -> String {
    match uri.query() {
        Some(q) => format!("/v1{}?{q}", uri.path()),
        None => format!("/v1{}", uri.path()),
    }
}

/// A plugin's answer as it reaches the client: status, the body streaming, the headers of
/// [`answer_headers`].
fn plugin_answer(resp: hyper::Response<hyper::body::Incoming>) -> Response {
    let (rparts, incoming) = resp.into_parts();
    let mut out = Response::new(Body::new(incoming));
    *out.status_mut() = rparts.status;
    for name in answer_headers() {
        if let Some(v) = rparts.headers.get(&name) {
            out.headers_mut().insert(name, v.clone());
        }
    }
    out
}

/// Upgraded (WebSocket) connections one user may hold through the plugin proxy at once (a
/// live grid of 16 cameras open in two tabs); one more is refused with 429.
pub const MAX_UPGRADES_PER_USER: usize = 32;
/// How often an upgraded connection checks that its session still exists: logout, the idle
/// or absolute timeout of a browser session, an expired or revoked device token end it, as
/// they end the event streams.
pub const UPGRADE_SESSION_CHECK: Duration = Duration::from_secs(30);
/// An upgraded connection with no byte in either direction for this long is closed (a
/// half-open TCP connection would otherwise hold its place for ever; WebSocket peers ping
/// well within it, and a live stream never idles).
pub const UPGRADE_IDLE: Duration = Duration::from_secs(300);
/// `Retry-After` of the answer over [`MAX_UPGRADES_PER_USER`].
const UPGRADE_RETRY_AFTER_S: u64 = 5;

/// Handshake headers of the client that reach the plugin (`Connection` and `Upgrade` are
/// set by the proxy itself: they are hop-by-hop).
const UPGRADE_REQUEST_HEADERS: [HeaderName; 4] = [
    header::SEC_WEBSOCKET_KEY,
    header::SEC_WEBSOCKET_VERSION,
    header::SEC_WEBSOCKET_PROTOCOL,
    header::SEC_WEBSOCKET_EXTENSIONS,
];
/// Handshake headers of the plugin's `101` that reach the client.
const UPGRADE_ANSWER_HEADERS: [HeaderName; 3] = [header::SEC_WEBSOCKET_ACCEPT, header::SEC_WEBSOCKET_PROTOCOL, header::SEC_WEBSOCKET_EXTENSIONS];

/// Whether `name` lists `token` (comma-separated, any case), as `Connection: keep-alive, Upgrade`.
fn has_token(headers: &HeaderMap, name: &HeaderName, token: &str) -> bool {
    headers.get_all(name).iter().filter_map(|v| v.to_str().ok()).flat_map(|v| v.split(',')).any(|t| t.trim().eq_ignore_ascii_case(token))
}

/// A WebSocket handshake (RFC 6455 §4.1): `GET` over HTTP/1.1 with `Connection: Upgrade` and
/// `Upgrade: websocket`. HTTP/2 has no `Upgrade` (and the HTTPS port does not offer RFC 8441's
/// extended CONNECT, so browsers open WebSockets over a separate HTTP/1.1 connection).
fn wants_websocket(req: &Request) -> bool {
    req.method() == Method::GET
        && req.version() == Version::HTTP_11
        && has_token(req.headers(), &header::CONNECTION, "upgrade")
        && has_token(req.headers(), &header::UPGRADE, "websocket")
}

/// Whether the browser's `Origin` is the interface itself (scheme `http`/`https`, same host
/// and port as `Host`; the default port of the scheme may be left out on either side). A
/// browser WebSocket carries the session cookie but cannot send the CSRF header, and the
/// WebSocket API is not bound by the same-origin policy: without this any page could open
/// one with the user's cookie (cross-site WebSocket hijacking). No `Origin`, `null` or
/// anything else is refused. Behind rynas-caddy the `Host` is the one the browser asked for.
pub fn same_origin(headers: &HeaderMap) -> bool {
    let (Some(origin), Some(host)) = (
        headers.get(header::ORIGIN).and_then(|v| v.to_str().ok()),
        headers.get(header::HOST).and_then(|v| v.to_str().ok()),
    ) else {
        return false;
    };
    let Some((scheme, authority)) = origin.split_once("://") else {
        return false;
    };
    let default_port = if scheme.eq_ignore_ascii_case("https") {
        ":443"
    } else if scheme.eq_ignore_ascii_case("http") {
        ":80"
    } else {
        return false;
    };
    if authority.is_empty() || authority.contains(['/', '@', '?', '#']) {
        return false;
    }
    let norm = |a: &str| {
        let a = a.trim().to_ascii_lowercase();
        match a.strip_suffix(default_port) {
            Some(bare) => bare.to_string(),
            None => a,
        }
    };
    norm(authority) == norm(host)
}

/// Gives a user's place for an upgraded connection back when dropped.
#[derive(Debug)]
struct UpgradeSlot {
    table: Arc<Mutex<HashMap<(String, String), usize>>>,
    key: (String, String),
}

impl Drop for UpgradeSlot {
    fn drop(&mut self) {
        let mut table = self.table.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(n) = table.get_mut(&self.key) {
            *n = n.saturating_sub(1);
            if *n == 0 {
                table.remove(&self.key);
            }
        }
    }
}

/// A WebSocket handshake to a plugin: the session (cookie or device bearer) has been checked
/// by [`crate::auth::require_session`]; a browser session must also come from the interface's
/// own origin ([`same_origin`]; a bearer is not ambient, so a device needs no `Origin`). The
/// handshake goes to the plugin with the same `x-rynas-user`; a `101` answer joins the two
/// upgraded connections ([`splice`]), anything else is passed on as a normal answer.
async fn forward_upgrade(st: &AppState, session: SessionData, id: &str, socket: PathBuf, mut req: Request) -> Response {
    if session.device.is_none() && !same_origin(req.headers()) {
        return Error::new(StatusCode::FORBIDDEN, error_codes::CSRF, "WebSocket from another origin".to_string()).into_response();
    }
    let Some(slot) = st.plugins.take_upgrade(&session.user) else {
        let mut r = Error::new(
            StatusCode::TOO_MANY_REQUESTS,
            error_codes::RATE_LIMITED,
            format!("at most {MAX_UPGRADES_PER_USER} WebSocket connections per user"),
        )
        .into_response();
        r.headers_mut().insert(header::RETRY_AFTER, HeaderValue::from(UPGRADE_RETRY_AFTER_S));
        return r;
    };
    let target = plugin_target(req.uri());
    let mut headers = vec![
        (header::CONNECTION, HeaderValue::from_static("Upgrade")),
        (header::UPGRADE, HeaderValue::from_static("websocket")),
    ];
    headers.extend(UPGRADE_REQUEST_HEADERS.iter().filter_map(|n| req.headers().get(n).map(|v| (n.clone(), v.clone()))));
    let client_side = hyper::upgrade::on(&mut req);
    let resp = match RynasdClient::new(socket).send_upgrade(&target, &session.user.username, &headers).await {
        Ok(r) => r,
        Err(UpstreamError::Unavailable(m)) => {
            tracing::warn!("plugin {id}: {m}");
            return Error::new(StatusCode::SERVICE_UNAVAILABLE, error_codes::BACKEND_UNAVAILABLE, format!("the {id} plugin does not answer")).into_response();
        }
        Err(e) => return Error::from(e).into_response(),
    };
    if resp.status() != StatusCode::SWITCHING_PROTOCOLS {
        return plugin_answer(resp);
    }
    let mut out = Response::new(Body::empty());
    *out.status_mut() = StatusCode::SWITCHING_PROTOCOLS;
    out.headers_mut().insert(header::CONNECTION, HeaderValue::from_static("Upgrade"));
    out.headers_mut().insert(header::UPGRADE, HeaderValue::from_static("websocket"));
    for name in UPGRADE_ANSWER_HEADERS {
        if let Some(v) = resp.headers().get(&name) {
            out.headers_mut().insert(name, v.clone());
        }
    }
    let plugin_side = hyper::upgrade::on(resp);
    tokio::spawn(splice(client_side, plugin_side, st.auth.clone(), session.id, slot, id.to_string()));
    out
}

/// Copies bytes both ways between the client's and the plugin's upgraded connections until
/// either side closes, the session ends (checked every [`UPGRADE_SESSION_CHECK`]) or nothing
/// moves for [`UPGRADE_IDLE`]. No request deadline applies: a live stream lasts as long as it
/// is watched. The user's place ([`UpgradeSlot`]) is given back at the end.
async fn splice(
    client: hyper::upgrade::OnUpgrade,
    plugin: hyper::upgrade::OnUpgrade,
    auth: Arc<AuthService>,
    session: SessionId,
    slot: UpgradeSlot,
    id: String,
) {
    let _slot = slot;
    let (client, plugin) = match tokio::try_join!(client, plugin) {
        Ok(both) => both,
        Err(e) => {
            tracing::debug!("plugin {id}: upgrade: {e}");
            return;
        }
    };
    let start = Instant::now();
    let last = Arc::new(AtomicU64::new(0));
    let mut client = Activity { inner: TokioIo::new(client), last: last.clone(), start };
    let mut plugin = TokioIo::new(plugin);
    let mut check = tokio::time::interval_at(tokio::time::Instant::now() + UPGRADE_SESSION_CHECK, UPGRADE_SESSION_CHECK);
    check.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let copy = tokio::io::copy_bidirectional(&mut client, &mut plugin);
    let mut copy = std::pin::pin!(copy);
    loop {
        tokio::select! {
            r = copy.as_mut() => {
                if let Err(e) = r {
                    tracing::debug!("plugin {id}: upgraded connection: {e}");
                }
                break;
            }
            _ = check.tick() => {
                if !auth.sessions().is_valid(&session) {
                    break;
                }
                let idle_ms = (start.elapsed().as_millis() as u64).saturating_sub(last.load(Ordering::Relaxed));
                if idle_ms >= UPGRADE_IDLE.as_millis() as u64 {
                    break;
                }
            }
        }
    }
}

/// The client's upgraded connection, noting when a byte last moved either way (milliseconds
/// since `start`).
struct Activity<T> {
    inner: T,
    last: Arc<AtomicU64>,
    start: Instant,
}

impl<T> Activity<T> {
    fn touch(&self) {
        self.last.store(self.start.elapsed().as_millis() as u64, Ordering::Relaxed);
    }
}

impl<T: AsyncRead + Unpin> AsyncRead for Activity<T> {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<std::io::Result<()>> {
        let before = buf.filled().len();
        let r = Pin::new(&mut self.inner).poll_read(cx, buf);
        if matches!(r, Poll::Ready(Ok(()))) && buf.filled().len() > before {
            self.touch();
        }
        r
    }
}

impl<T: AsyncWrite + Unpin> AsyncWrite for Activity<T> {
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, data: &[u8]) -> Poll<std::io::Result<usize>> {
        let r = Pin::new(&mut self.inner).poll_write(cx, data);
        if matches!(r, Poll::Ready(Ok(n)) if n > 0) {
            self.touch();
        }
        r
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

/// The Photos plugin's public links (D-PH-LINK), outside the session: the page `/s/<key>` and
/// its API `/api/v1/public/photos/<key>/…`, forwarded without a user (the plugin checks the key,
/// the link's end and its password). Only GET and POST, small bodies, a link's own cookie as a
/// header; the session cookie never goes. V5: the Surveillance plugin's webhooks.
pub fn public_routes() -> Router<AppState> {
    Router::new()
        .route("/public/photos/{key}/{*rest}", any(forward_public))
        // V5: the Surveillance plugin's incoming webhooks (their token, checked by the plugin)
        .route("/public/surveillance/hooks/{token}", any(forward_hook))
}

/// Calls of the public webhook route per second, every hook and caller together, before
/// anything reaches the plugin (each hook has its own limit there, 10 a second): a flood of
/// guessed tokens neither keeps the plugin busy nor wakes it again and again.
pub const HOOK_CALLS_PER_S: u32 = 30;

/// A fixed one-second window over every call.
#[derive(Debug)]
pub struct SecondWindow {
    max: u32,
    cur: Mutex<Option<(Instant, u32)>>,
}

impl SecondWindow {
    pub const fn new(max: u32) -> Self {
        Self { max, cur: Mutex::new(None) }
    }

    /// Whether one more call fits in the second that `now` falls in.
    pub fn admit(&self, now: Instant) -> bool {
        let mut cur = self.cur.lock().unwrap_or_else(|e| e.into_inner());
        match cur.as_mut() {
            Some((start, n)) if now.saturating_duration_since(*start) < Duration::from_secs(1) => {
                if *n >= self.max {
                    return false;
                }
                *n += 1;
            }
            _ => *cur = Some((now, 1)),
        }
        true
    }
}

static HOOK_CALLS: SecondWindow = SecondWindow::new(HOOK_CALLS_PER_S);

/// A webhook's token as the Surveillance plugin makes them (URL-safe characters).
fn valid_hook_token(t: &str) -> bool {
    t.len() == rynas_api_types::surveillance::WEBHOOK_TOKEN_LEN && t.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// `POST /api/v1/public/surveillance/hooks/<token>`: an outside system's event for a camera,
/// forwarded without a user (no session, no cookie) to the plugin's `public/hooks/<token>`,
/// which checks the token (only its hash is stored) and limits the rate. A small JSON body
/// at most; nothing but the status and a JSON answer comes back.
async fn forward_hook(State(st): State<AppState>, UrlPath(token): UrlPath<String>, req: Request) -> Response {
    let gone = || Error::new(StatusCode::NOT_FOUND, error_codes::NOT_FOUND, "no such webhook".to_string()).into_response();
    if !valid_hook_token(&token) {
        return gone();
    }
    if req.method() != axum::http::Method::POST {
        return Error::new(StatusCode::METHOD_NOT_ALLOWED, error_codes::BAD_REQUEST, "POST only".to_string()).into_response();
    }
    if !HOOK_CALLS.admit(Instant::now()) {
        let mut r = Error::new(StatusCode::TOO_MANY_REQUESTS, error_codes::RATE_LIMITED, "too many webhook calls: try again in a second".to_string()).into_response();
        r.headers_mut().insert(header::RETRY_AFTER, HeaderValue::from_static("1"));
        return r;
    }
    let id = rynas_api_types::surveillance::PLUGIN_ID;
    let socket = st.plugins.socket(id);
    if !socket.exists() {
        return gone();
    }
    let (parts, body) = req.into_parts();
    let declared = parts.headers.get(header::CONTENT_LENGTH).and_then(|v| v.to_str().ok()).and_then(|v| v.parse::<u64>().ok());
    if declared.is_some_and(|n| n > PUBLIC_BODY as u64) {
        return Error::new(StatusCode::PAYLOAD_TOO_LARGE, error_codes::PAYLOAD_TOO_LARGE, "request body too large".to_string()).into_response();
    }
    let target = format!("/v1/plugins/{id}/public/hooks/{token}");
    let headers: Vec<_> = [header::CONTENT_TYPE].iter().filter_map(|n| parts.headers.get(n).map(|v| (n.clone(), v.clone()))).collect();
    let body = Body::new(Limited::new(body, PUBLIC_BODY).map_err(axum::Error::new));
    let client = RynasdClient::new(socket);
    let resp = match client.send_stream_anonymous(parts.method, &target, &headers, body).await {
        Ok(r) => r,
        Err(UpstreamError::Unavailable(m)) => {
            tracing::warn!("plugin {id}: {m}");
            return Error::new(StatusCode::SERVICE_UNAVAILABLE, error_codes::BACKEND_UNAVAILABLE, format!("the {id} plugin does not answer")).into_response();
        }
        Err(e) => return Error::from(e).into_response(),
    };
    let (rparts, incoming) = resp.into_parts();
    let mut out = Response::new(Body::new(incoming));
    *out.status_mut() = rparts.status;
    for name in [header::CONTENT_TYPE, header::RETRY_AFTER] {
        if let Some(v) = rparts.headers.get(&name) {
            out.headers_mut().insert(name, v.clone());
        }
    }
    out
}

/// The page of a public link (outside `/api`).
pub fn share_page_routes(plugins: std::sync::Arc<Plugins>) -> Router {
    // a photo open over the page has its address below it (`/s/<key>/asset/<id>`)
    Router::new().route("/s/{key}", get(share_page)).route("/s/{key}/{*rest}", get(share_page_below)).with_state(plugins)
}

/// A link's key as the plugin makes them (22 URL-safe characters).
fn valid_share_key(key: &str) -> bool {
    key.len() == 22 && key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// What follows the key: the plugin's public routes only (letters, digits, `/`, `-`, `_`).
fn valid_share_rest(rest: &str) -> bool {
    !rest.is_empty() && rest.len() <= 128 && !rest.contains("//") && rest.bytes().all(|b| b.is_ascii_alphanumeric() || b"/-_".contains(&b))
}

/// The value of cookie `name` in the request's Cookie headers.
fn cookie_value(headers: &axum::http::HeaderMap, name: &str) -> Option<String> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .filter_map(|kv| kv.trim().split_once('='))
        .find(|(k, _)| *k == name)
        .map(|(_, v)| v.to_string())
}

/// Largest body of a public request (a password).
const PUBLIC_BODY: usize = 4096;

async fn forward_public(State(st): State<AppState>, UrlPath((key, rest)): UrlPath<(String, String)>, req: Request) -> Response {
    let gone = || Error::new(StatusCode::NOT_FOUND, error_codes::NOT_FOUND, "this link does not work any more".to_string()).into_response();
    if !valid_share_key(&key) || !valid_share_rest(&rest) {
        return gone();
    }
    if req.method() != axum::http::Method::GET && req.method() != axum::http::Method::HEAD && req.method() != axum::http::Method::POST {
        return Error::new(StatusCode::METHOD_NOT_ALLOWED, error_codes::BAD_REQUEST, "not allowed".to_string()).into_response();
    }
    let id = rynas_api_types::photos::PLUGIN_ID;
    let socket = st.plugins.socket(id);
    if !socket.exists() {
        return gone();
    }
    let (parts, body) = req.into_parts();
    let declared = parts.headers.get(header::CONTENT_LENGTH).and_then(|v| v.to_str().ok()).and_then(|v| v.parse::<u64>().ok());
    if declared.is_some_and(|n| n > PUBLIC_BODY as u64) {
        return Error::new(StatusCode::PAYLOAD_TOO_LARGE, error_codes::PAYLOAD_TOO_LARGE, "request body too large".to_string()).into_response();
    }
    let target = match parts.uri.query() {
        Some(q) => format!("/v1/plugins/{id}/public/{key}/{rest}?{q}"),
        None => format!("/v1/plugins/{id}/public/{key}/{rest}"),
    };
    let mut headers: Vec<_> = REQUEST_HEADERS.iter().filter_map(|n| parts.headers.get(n).map(|v| (n.clone(), v.clone()))).collect();
    if let Some(t) = cookie_value(&parts.headers, rynas_api_types::photos::SHARE_COOKIE)
        && let Ok(v) = header::HeaderValue::from_str(&t)
    {
        headers.push((HeaderName::from_static(rynas_api_types::photos::SHARE_TOKEN_HEADER), v));
    }
    let body = Body::new(Limited::new(body, PUBLIC_BODY).map_err(axum::Error::new));
    let client = RynasdClient::new(socket);
    let resp = match client.send_stream_anonymous(parts.method, &target, &headers, body).await {
        Ok(r) => r,
        Err(UpstreamError::Unavailable(m)) => {
            tracing::warn!("plugin {id}: {m}");
            return Error::new(StatusCode::SERVICE_UNAVAILABLE, error_codes::BACKEND_UNAVAILABLE, format!("the {id} plugin does not answer")).into_response();
        }
        Err(e) => return Error::from(e).into_response(),
    };
    let (rparts, incoming) = resp.into_parts();
    let mut out = Response::new(Body::new(incoming));
    *out.status_mut() = rparts.status;
    for name in answer_headers() {
        if let Some(v) = rparts.headers.get(&name) {
            out.headers_mut().insert(name, v.clone());
        }
    }
    // the link's cookie, only for its own API path
    if let Some(v) = rparts.headers.get(header::SET_COOKIE)
        && v.to_str().is_ok_and(|s| s.starts_with(&format!("{}=", rynas_api_types::photos::SHARE_COOKIE)) && s.contains(&format!("Path=/api/v1/public/photos/{key};")))
    {
        out.headers_mut().insert(header::SET_COOKIE, v.clone());
    }
    out
}

/// `GET /s/<key>`: a page with the Photos interface in its link mode; 404 without the plugin.
async fn share_page(State(plugins): State<std::sync::Arc<Plugins>>, UrlPath(key): UrlPath<String>, headers: axum::http::HeaderMap) -> Response {
    if !valid_share_key(&key) {
        return (StatusCode::NOT_FOUND, "Not found").into_response();
    }
    let p = plugins.clone();
    let ui = tokio::task::spawn_blocking(move || p.list())
        .await
        .ok()
        .and_then(|l| l.plugins.into_iter().find(|p| p.id == rynas_api_types::photos::PLUGIN_ID).and_then(|p| p.ui));
    let Some(ui) = ui else { return (StatusCode::NOT_FOUND, "Not found").into_response() };
    // the page's language from the browser's (the interface's texts follow it)
    let lang = headers
        .get(header::ACCEPT_LANGUAGE)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(',').next())
        .map(|l| l.split(';').next().unwrap_or("").trim().to_string())
        .filter(|l| l.len() <= 16 && l.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'))
        .unwrap_or_else(|| "en".into());
    let html = format!(
        "<!doctype html><html lang=\"{lang}\"><head><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\
<meta name=\"referrer\" content=\"no-referrer\"><meta name=\"robots\" content=\"noindex\"><title>Photos</title>\
<style>html,body{{margin:0;height:100%;background:#14171c;color:#e6e7ed;font-family:system-ui,sans-serif}}rynas-photos{{display:block;height:100%}}</style>\
<script type=\"module\" src=\"{ui}\"></script></head><body><rynas-photos share=\"{key}\"></rynas-photos></body></html>"
    );
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "text/html; charset=utf-8"),
            (header::CACHE_CONTROL, "no-store"),
            (header::REFERRER_POLICY, "no-referrer"),
        ],
        html,
    )
        .into_response()
}

/// `GET /s/<key>/asset/<id>`: the same page (the interface opens the photo).
async fn share_page_below(State(plugins): State<std::sync::Arc<Plugins>>, UrlPath((key, rest)): UrlPath<(String, String)>, headers: axum::http::HeaderMap) -> Response {
    let ok = rest.strip_prefix("asset/").is_some_and(|id| !id.is_empty() && id.len() <= 20 && id.bytes().all(|b| b.is_ascii_digit()));
    if !ok {
        return (StatusCode::NOT_FOUND, "Not found").into_response();
    }
    share_page(State(plugins), UrlPath(key), headers).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_public_webhook_route_takes_a_bounded_number_of_calls_a_second() {
        let w = SecondWindow::new(HOOK_CALLS_PER_S);
        let t0 = Instant::now();
        let took = (0..100).filter(|i| w.admit(t0 + Duration::from_millis(*i))).count();
        assert_eq!(took, HOOK_CALLS_PER_S as usize);
        // the next second takes calls again
        assert!(w.admit(t0 + Duration::from_millis(1000)));
        assert!(!valid_hook_token("short") && !valid_hook_token(&"a".repeat(31)) && valid_hook_token(&"a-_9".repeat(8)));
    }

    fn manifest(dir: &Path, folder: &str, text: &str) {
        std::fs::create_dir_all(dir.join(folder)).unwrap();
        std::fs::write(dir.join(folder).join("manifest.toml"), text).unwrap();
    }

    #[test]
    fn same_origin_compares_host_and_port() {
        let h = |origin: Option<&str>, host: &str| {
            let mut m = HeaderMap::new();
            m.insert(header::HOST, HeaderValue::from_str(host).unwrap());
            if let Some(o) = origin {
                m.insert(header::ORIGIN, HeaderValue::from_str(o).unwrap());
            }
            same_origin(&m)
        };
        assert!(h(Some("https://nas.example.lan"), "nas.example.lan"));
        assert!(h(Some("https://nas.example.lan:8443"), "nas.example.lan:8443"));
        assert!(h(Some("https://NAS.example.lan:443"), "nas.example.lan"));
        assert!(h(Some("http://192.0.2.10:8080"), "192.0.2.10:8080"));
        assert!(h(Some("http://[2001:db8::1]:8080"), "[2001:db8::1]:8080"));
        assert!(!h(Some("https://nas.example.lan:8443"), "nas.example.lan"));
        assert!(!h(Some("https://evil.example"), "nas.example.lan"));
        assert!(!h(Some("https://nas.example.lan.evil.example"), "nas.example.lan"));
        assert!(!h(Some("null"), "nas.example.lan"));
        assert!(!h(Some("ftp://nas.example.lan"), "nas.example.lan"));
        assert!(!h(Some("https://user@nas.example.lan"), "nas.example.lan"));
        assert!(!h(None, "nas.example.lan"));
    }

    #[test]
    fn lists_valid_manifests_only() {
        let t = tempfile::tempdir().unwrap();
        let (run, share) = (t.path().join("run"), t.path().join("share"));
        std::fs::create_dir_all(&run).unwrap();
        let p = Plugins::new(&run, &share);
        assert!(p.list().plugins.is_empty(), "no folder, nothing installed");
        manifest(&share, "photos", "id = \"photos\"\nname = \"Photos\"\napi = 1\nversion = \"0.9.28\"\n");
        manifest(&share, "newer", "id = \"newer\"\nname = \"Newer\"\napi = 99\n");
        // the id must be its folder's; unknown keys and bad folder names are refused
        manifest(&share, "other", "id = \"photos\"\nname = \"x\"\napi = 1\n");
        manifest(&share, "extra", "id = \"extra\"\nname = \"x\"\napi = 1\nexec = \"/bin/sh\"\n");
        manifest(&share, "Bad", "id = \"Bad\"\nname = \"x\"\napi = 1\n");
        std::fs::write(run.join("photos.sock"), "").unwrap();
        let l = p.list().plugins;
        assert_eq!(l.iter().map(|i| i.id.as_str()).collect::<Vec<_>>(), ["newer", "photos"]);
        assert_eq!((l[1].available, l[1].compatible, l[1].version.as_str()), (true, true, "0.9.28"));
        assert_eq!((l[0].available, l[0].compatible), (false, false));
    }

    #[tokio::test]
    async fn interface_files() {
        use tower::ServiceExt;
        let t = tempfile::tempdir().unwrap();
        let (run, share) = (t.path().join("run"), t.path().join("share"));
        std::fs::create_dir_all(&run).unwrap();
        manifest(&share, "photos", "id = \"photos\"\nname = \"Photos\"\napi = 1\nui = \"photos-ui-0123456789abcdef.js\"\n");
        let p = std::sync::Arc::new(Plugins::new(&run, &share));
        // no file, no socket: no interface
        assert_eq!(p.list().plugins[0].ui, None);
        std::fs::create_dir_all(share.join("photos/ui")).unwrap();
        std::fs::write(share.join("photos/ui/photos-ui-0123456789abcdef.js"), "export {}").unwrap();
        std::fs::write(share.join("photos/ui/plain.wasm"), "\0asm").unwrap();
        assert_eq!(p.list().plugins[0].ui, None, "not available without its socket");
        std::fs::write(run.join("photos.sock"), "").unwrap();
        assert_eq!(p.list().plugins[0].ui.as_deref(), Some("/plugin-ui/photos/photos-ui-0123456789abcdef.js"));

        let get = |uri: &str| {
            let app = ui_routes(p.clone());
            let req = axum::http::Request::builder().uri(uri).body(Body::empty()).unwrap();
            async move { app.oneshot(req).await.unwrap() }
        };
        let r = get("/plugin-ui/photos/photos-ui-0123456789abcdef.js").await;
        assert_eq!(r.status(), StatusCode::OK);
        assert_eq!(r.headers()[header::CACHE_CONTROL], "public, max-age=31536000, immutable");
        let r = get("/plugin-ui/photos/plain.wasm").await;
        assert_eq!((r.status(), r.headers()[header::CACHE_CONTROL].to_str().unwrap(), r.headers()[header::CONTENT_TYPE].to_str().unwrap()), (StatusCode::OK, "no-cache", "application/wasm"));
        for bad in ["/plugin-ui/photos/../manifest.toml", "/plugin-ui/photos/%2e%2e/manifest.toml", "/plugin-ui/Photos/x.js", "/plugin-ui/photos/.x", "/plugin-ui/photos/missing.js"] {
            assert_eq!(get(bad).await.status(), StatusCode::NOT_FOUND, "{bad}");
        }
    }
}
