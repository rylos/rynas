//! The API on the plugin socket: only rynas-web (or root) may connect, the user comes from
//! `x-rynas-user`. With no camera enabled the daemon leaves after `idle` without requests
//! (systemd keeps the socket and starts it again on the next one); with one it stays
//! (D-SV-PKG, `docs/surveillance/01-architecture.md` §1).

use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use axum::extract::connect_info::Connected;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Request, State};
use axum::http::StatusCode;
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::serve::IncomingStream;
use axum::{Json, Router};
use rusqlite::Connection;
use rynas_api_types::surveillance::{PLUGIN_ID, SurveillanceStatus, WS_ECHO};
use rynas_api_types::{ApiError, error_codes};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::Notify;

/// The header rynas-web puts the session user in.
pub const USER_HEADER: &str = "x-rynas-user";
/// Largest message the echo takes (the live view's fragments come the other way).
const ECHO_MAX: usize = 1 << 20;

/// Shared by the handlers.
#[derive(Clone)]
pub struct Ctx {
    pub db: Arc<std::sync::Mutex<Connection>>,
    pub version: &'static str,
    pub activity: Arc<Activity>,
    /// The cameras and their live state (V1, `crate::camera`).
    pub registry: Arc<crate::camera::Registry>,
    /// The event sources running (V1).
    pub supervisor: Arc<crate::camera::supervisor::Supervisor>,
    /// Credentials delivered by rynasd, RAM only (V1).
    pub secrets: Arc<crate::secrets::SecretStore>,
    /// rynasd's access list (V1).
    pub access: Arc<crate::access::AccessList>,
    /// The HTTP client the camera drivers share (V1).
    pub http: crate::drivers::http::HttpClient,
    /// The add wizard's last test probes, for the camera saved after them (V1).
    pub recent_probes: Arc<crate::probe::RecentProbes>,
    /// Streams, prebuffers, recorders and the recordings folder (V2).
    pub pipeline: Arc<crate::pipeline::Pipeline>,
    /// The live view's state (V3).
    pub live: Arc<crate::live::Live>,
    /// Playback's state: thumbnail cache, the cache folder (V4, `crate::playback`).
    pub playback: Arc<crate::playback::Playback>,
    /// The audit's view thinning (V4, `crate::audit`).
    pub views: Arc<crate::audit::Views>,
    /// Rules, snoozes, history, the feed to rynasd (V5, `crate::alerts`).
    pub alerts: Arc<crate::alerts::Alerts>,
    /// The MQTT client (V5, `crate::mqtt`).
    pub mqtt: Arc<crate::mqtt::Mqtt>,
    /// Camera restarts, by hand and automatic (`crate::restart`).
    pub restarts: Arc<crate::restart::Restarts>,
}

impl Ctx {
    /// A context around an open index, with empty V1 state (the daemon's start and tests).
    pub fn new(db: Connection, version: &'static str) -> Result<Self, String> {
        let db = Arc::new(std::sync::Mutex::new(db));
        let pipeline = Arc::new(crate::pipeline::Pipeline::new(db.clone(), Arc::default()));
        Ok(Self {
            pipeline,
            db,
            version,
            activity: Arc::default(),
            registry: Arc::default(),
            supervisor: Arc::default(),
            secrets: Arc::default(),
            access: Arc::default(),
            http: crate::drivers::http::HttpClient::new().map_err(|e| e.to_string())?,
            recent_probes: Arc::default(),
            live: Arc::default(),
            playback: Arc::default(),
            views: Arc::default(),
            alerts: Arc::default(),
            mqtt: Arc::default(),
            restarts: Arc::default(),
        })
    }
}

/// When the last request ended, how many are running (an open WebSocket counts until it
/// closes) and how many cameras are enabled: the idle exit waits for all three.
pub struct Activity {
    start: Instant,
    last_ms: AtomicU64,
    running: AtomicUsize,
    enabled: AtomicU32,
    changed: Notify,
}

impl Default for Activity {
    fn default() -> Self {
        Self { start: Instant::now(), last_ms: AtomicU64::new(0), running: AtomicUsize::new(0), enabled: AtomicU32::new(0), changed: Notify::new() }
    }
}

impl Activity {
    fn now_ms(&self) -> u64 {
        self.start.elapsed().as_millis() as u64
    }

    /// A request starts: the idle exit waits.
    pub fn begin(&self) {
        self.running.fetch_add(1, Ordering::SeqCst);
    }

    /// It ended: the idle time counts from now.
    pub fn end(&self) {
        self.last_ms.store(self.now_ms(), Ordering::SeqCst);
        self.running.fetch_sub(1, Ordering::SeqCst);
        self.changed.notify_one();
    }

    /// The number of enabled cameras: with one or more the daemon stays resident.
    pub fn set_enabled(&self, n: u32) {
        if self.enabled.swap(n, Ordering::SeqCst) != n {
            // the idle time counts from the last camera turned off
            self.last_ms.store(self.now_ms(), Ordering::SeqCst);
            self.changed.notify_one();
        }
    }

    /// Returns once no camera is enabled and nothing ran for `idle`: one timer for the
    /// remaining time, no polling.
    pub async fn idle(&self, idle: Duration) {
        loop {
            if self.enabled.load(Ordering::SeqCst) > 0 {
                // resident: only a change wakes it
                self.changed.notified().await;
                continue;
            }
            let quiet = Duration::from_millis(self.now_ms().saturating_sub(self.last_ms.load(Ordering::SeqCst)));
            if self.running.load(Ordering::SeqCst) == 0 && quiet >= idle {
                return;
            }
            // the last request may end between the two reads: no time may be left then
            let wait = if self.running.load(Ordering::SeqCst) > 0 { idle } else { idle.saturating_sub(quiet) };
            // a request ending wakes it early, to measure again from that end
            let _ = tokio::time::timeout(wait, self.changed.notified()).await;
        }
    }
}

/// A counted request; dropped, it ended.
struct Counted(Arc<Activity>);

impl Drop for Counted {
    fn drop(&mut self) {
        self.0.end();
    }
}

/// Counts a request from its start to the end of its answer's head, or to its client's leaving
/// (a long poll cut by a closed page: its future is dropped here, never finished).
async fn track(State(ctx): State<Ctx>, req: Request, next: Next) -> Response {
    ctx.activity.begin();
    let _counted = Counted(ctx.activity.clone());
    next.run(req).await
}

/// An error answer: status, `error_codes` code, English message.
pub(crate) struct Fail(pub(crate) StatusCode, pub(crate) &'static str, pub(crate) String);

impl IntoResponse for Fail {
    fn into_response(self) -> Response {
        (self.0, Json(ApiError::new(self.1, self.2))).into_response()
    }
}

/// The user rynas-web forwards: a Linux user name, never empty.
pub(crate) fn user_of(req: &axum::http::HeaderMap) -> Result<String, Fail> {
    let u = req.get(USER_HEADER).and_then(|v| v.to_str().ok()).unwrap_or("");
    let ok = !u.is_empty() && u.len() <= 64 && !u.starts_with('-') && u.chars().all(|c| c.is_ascii_alphanumeric() || "._-@$".contains(c));
    if ok { Ok(u.to_string()) } else { Err(Fail(StatusCode::UNAUTHORIZED, error_codes::UNAUTHENTICATED, "no user given".into())) }
}

/// Runs `f` on the index off the async threads.
pub(crate) async fn with_db<T: Send + 'static>(ctx: &Ctx, f: impl FnOnce(&Connection) -> Result<T, String> + Send + 'static) -> Result<T, Fail> {
    let db = ctx.db.clone();
    tokio::task::spawn_blocking(move || f(&db.lock().unwrap_or_else(|e| e.into_inner())))
        .await
        .map_err(|e| e.to_string())
        .and_then(|r| r)
        .map_err(|e| {
            tracing::error!("index: {e}");
            Fail(StatusCode::INTERNAL_SERVER_ERROR, error_codes::INTERNAL, "the surveillance index could not be read".into())
        })
}

async fn status(State(ctx): State<Ctx>, headers: axum::http::HeaderMap) -> Result<Json<SurveillanceStatus>, Fail> {
    user_of(&headers)?;
    let version = ctx.version;
    let s = with_db(&ctx, move |c| {
        let (cameras, enabled) = crate::db::camera_counts(c)?;
        Ok(SurveillanceStatus { version: version.to_string(), schema: crate::db::schema(c)?, cameras, enabled })
    })
    .await?;
    Ok(Json(s))
}

/// `GET ws/echo`: a WebSocket that sends back every text and binary message (the test of
/// rynas-web's WebSocket pass-through, V0).
async fn ws_echo(State(ctx): State<Ctx>, headers: axum::http::HeaderMap, ws: WebSocketUpgrade) -> Result<Response, Fail> {
    user_of(&headers)?;
    let activity = ctx.activity.clone();
    Ok(ws.max_message_size(ECHO_MAX).on_upgrade(move |socket| async move {
        // an open socket keeps the daemon up, as a request does
        activity.begin();
        echo(socket).await;
        activity.end();
    }))
}

async fn echo(mut socket: WebSocket) {
    while let Some(Ok(m)) = socket.recv().await {
        let back = match m {
            Message::Text(_) | Message::Binary(_) => m,
            // pings are answered by the library, and a close too: reading on sends that answer,
            // then the stream ends
            Message::Ping(_) | Message::Pong(_) | Message::Close(_) => continue,
        };
        if socket.send(back).await.is_err() {
            break;
        }
    }
}

async fn not_found() -> Response {
    Fail(StatusCode::NOT_FOUND, error_codes::NOT_FOUND, "no such route".into()).into_response()
}

pub fn router(ctx: Ctx) -> Router {
    let base = format!("/v1/plugins/{PLUGIN_ID}");
    Router::new()
        .route(&format!("{base}/status"), get(status))
        .route(&format!("{base}/{WS_ECHO}"), get(ws_echo))
        .merge(crate::api::routes())
        .fallback(not_found)
        .layer(middleware::from_fn_with_state(ctx.clone(), track))
        .with_state(ctx)
}

/// The uids allowed to connect: root, this process (tests, a manual run) and the user rynas-web
/// runs as (`rynas`, when it exists).
pub fn allowed_uids() -> HashSet<u32> {
    let mut s = HashSet::from([0, nix::unistd::getuid().as_raw()]);
    if let Ok(Some(u)) = nix::unistd::User::from_name("rynas") {
        s.insert(u.uid.as_raw());
    }
    s
}

/// The plugin socket, accepting only peers in `allowed`.
pub struct PeerChecked {
    pub listener: UnixListener,
    pub allowed: HashSet<u32>,
}

/// Who is at the other end of a connection (`SO_PEERCRED`), for the handlers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Peer {
    pub uid: u32,
}

impl Connected<IncomingStream<'_, PeerChecked>> for Peer {
    fn connect_info(stream: IncomingStream<'_, PeerChecked>) -> Self {
        *stream.remote_addr()
    }
}

impl axum::serve::Listener for PeerChecked {
    type Io = UnixStream;
    type Addr = Peer;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        loop {
            match self.listener.accept().await {
                Ok((s, _)) => match s.peer_cred() {
                    Ok(p) if self.allowed.contains(&p.uid()) => return (s, Peer { uid: p.uid() }),
                    Ok(p) => tracing::warn!("refused a connection from uid {}", p.uid()),
                    Err(e) => tracing::warn!("refused a connection: {e}"),
                },
                // out of descriptors and the like: wait a little rather than spin
                Err(e) => {
                    tracing::warn!("accept: {e}");
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            }
        }
    }

    /// This process, as the listening end.
    fn local_addr(&self) -> std::io::Result<Self::Addr> {
        self.listener.local_addr().map(|_| Peer { uid: nix::unistd::getuid().as_raw() })
    }
}

/// How long running requests may take to end once the daemon stops (an open WebSocket would
/// otherwise keep it up until systemd kills it).
const DRAIN: Duration = Duration::from_secs(5);

/// Serves until no camera is enabled and `idle` passes without requests, or SIGTERM/SIGINT.
/// On the way out the camera sources stop first (they unsubscribe and close their camera
/// connections, [`crate::camera::supervisor::Supervisor::shutdown`]), then running requests
/// get [`DRAIN`] to end.
pub async fn serve(listener: PeerChecked, ctx: Ctx, idle: Duration) -> std::io::Result<()> {
    let activity = ctx.activity.clone();
    let supervisor = ctx.supervisor.clone();
    let pipeline = ctx.pipeline.clone();
    let (alerts, mqtt) = (ctx.alerts.clone(), ctx.mqtt.clone());
    let stopped = Arc::new(tokio::sync::Notify::new());
    let stopped_tx = stopped.clone();
    let stop = async move {
        let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).ok();
        tokio::select! {
            _ = activity.idle(idle) => tracing::info!("idle for {} s without an enabled camera: leaving", idle.as_secs()),
            _ = async { match term.as_mut() { Some(t) => { t.recv().await; } None => std::future::pending().await } } => tracing::info!("stopping"),
            _ = tokio::signal::ctrl_c() => tracing::info!("stopping"),
        }
        supervisor.shutdown(crate::camera::supervisor::SHUTDOWN_WAIT).await;
        pipeline.shutdown(crate::camera::supervisor::SHUTDOWN_WAIT).await;
        // V5: the feed to rynasd ends (it is a streaming answer the drain would wait for),
        // MQTT says offline
        alerts.shutdown().await;
        mqtt.shutdown().await;
        stopped_tx.notify_one();
    };
    let serving = axum::serve(listener, router(ctx).into_make_service_with_connect_info::<Peer>()).with_graceful_shutdown(stop).into_future();
    tokio::select! {
        r = serving => r,
        _ = async { stopped.notified().await; tokio::time::sleep(DRAIN).await } => {
            tracing::info!("requests still open after {} s: leaving anyway", DRAIN.as_secs());
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use http_body_util::BodyExt;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    async fn get(sock: &std::path::Path, path: &str, user: Option<&str>) -> (StatusCode, serde_json::Value) {
        let s = UnixStream::connect(sock).await.unwrap();
        let (mut tx, conn) = hyper::client::conn::http1::handshake(hyper_util::rt::TokioIo::new(s)).await.unwrap();
        tokio::spawn(conn);
        let mut req = axum::http::Request::builder().method("GET").uri(path).header("host", "surveillance");
        if let Some(u) = user {
            req = req.header(USER_HEADER, u);
        }
        let r = tx.send_request(req.body(http_body_util::Empty::<axum::body::Bytes>::new()).unwrap()).await.unwrap();
        let status = r.status();
        let body = r.into_body().collect().await.unwrap().to_bytes();
        (status, serde_json::from_slice(&body).unwrap_or(serde_json::Value::Null))
    }

    fn ctx(dir: &std::path::Path) -> Ctx {
        let c = crate::db::open(&dir.join(crate::db::FILE)).unwrap();
        Ctx::new(c, "9.9.9").unwrap()
    }

    fn listen(sock: &std::path::Path) -> PeerChecked {
        PeerChecked { listener: UnixListener::bind(sock).unwrap(), allowed: allowed_uids() }
    }

    #[tokio::test]
    async fn answers_then_leaves_when_idle() {
        let d = tempfile::tempdir().unwrap();
        let sock = d.path().join("surveillance.sock");
        let started = Instant::now();
        let server = tokio::spawn(serve(listen(&sock), ctx(d.path()), Duration::from_millis(600)));

        let (s, v) = get(&sock, "/v1/plugins/surveillance/status", Some("alice")).await;
        assert_eq!(s, StatusCode::OK, "{v}");
        assert_eq!((v["version"].as_str(), v["schema"].as_u64(), v["cameras"].as_u64()), (Some("9.9.9"), Some(crate::db::SCHEMA as u64), Some(0)));
        let (s, v) = get(&sock, "/v1/plugins/surveillance/status", None).await;
        assert_eq!((s, v["code"].as_str()), (StatusCode::UNAUTHORIZED, Some(error_codes::UNAUTHENTICATED)));
        let (s, _) = get(&sock, "/v1/plugins/surveillance/status", Some("../x")).await;
        assert_eq!(s, StatusCode::UNAUTHORIZED);
        let (s, v) = get(&sock, "/v1/plugins/surveillance/nope", Some("alice")).await;
        assert_eq!((s, v["code"].as_str()), (StatusCode::NOT_FOUND, Some(error_codes::NOT_FOUND)));

        tokio::time::timeout(Duration::from_secs(5), server).await.expect("left when idle").unwrap().unwrap();
        assert!(started.elapsed() >= Duration::from_millis(600));
    }

    async fn call(sock: &std::path::Path, method: &str, path: &str, user: Option<&str>, body: &str) -> (StatusCode, serde_json::Value) {
        let s = UnixStream::connect(sock).await.unwrap();
        let (mut tx, conn) = hyper::client::conn::http1::handshake(hyper_util::rt::TokioIo::new(s)).await.unwrap();
        tokio::spawn(conn);
        let mut req = axum::http::Request::builder().method(method).uri(path).header("host", "surveillance").header("content-type", "application/json");
        if let Some(u) = user {
            req = req.header(USER_HEADER, u);
        }
        let r = tx.send_request(req.body(http_body_util::Full::new(axum::body::Bytes::from(body.to_string()))).unwrap()).await.unwrap();
        let status = r.status();
        let body = r.into_body().collect().await.unwrap().to_bytes();
        (status, serde_json::from_slice(&body).unwrap_or(serde_json::Value::Null))
    }

    /// The V1 routes exist (501 until their package lands) and the internal ones refuse anyone
    /// but root (the tests do not run as root).
    #[tokio::test]
    async fn v1_routes_are_there_and_internal_ones_need_root() {
        let d = tempfile::tempdir().unwrap();
        let sock = d.path().join("surveillance.sock");
        let server = tokio::spawn(serve(listen(&sock), ctx(d.path()), Duration::from_millis(300)));
        let base = "/v1/plugins/surveillance";
        // a user missing from the access list sees no camera and may not read settings (F)
        for (m, p, want) in [
            ("GET", "cameras", StatusCode::OK),
            ("GET", "cameras/1", StatusCode::NOT_FOUND),
            ("GET", "cameras/1/status", StatusCode::NOT_FOUND),
            ("GET", "status/cameras", StatusCode::OK),
            ("GET", "settings", StatusCode::FORBIDDEN),
            ("GET", "permissions", StatusCode::FORBIDDEN),
            ("GET", "cameras/1/walk-test", StatusCode::NOT_FOUND),
        ] {
            let (s, v) = call(&sock, m, &format!("{base}/{p}"), Some("alice"), "").await;
            assert_eq!(s, want, "{m} {p}: {v}");
        }
        let (s, _) = call(&sock, "GET", &format!("{base}/cameras"), None, "").await;
        assert_eq!(s, StatusCode::UNAUTHORIZED);
        if nix::unistd::getuid().as_raw() != 0 {
            for p in ["internal/sync", "internal/secrets", "internal/probe", "internal/discover"] {
                let (s, v) = call(&sock, "POST", &format!("{base}/{p}"), None, "{}").await;
                assert_eq!((s, v["code"].as_str()), (StatusCode::FORBIDDEN, Some(error_codes::FORBIDDEN)), "{p}");
            }
        }
        tokio::time::timeout(Duration::from_secs(5), server).await.expect("left when idle").unwrap().unwrap();
    }

    #[tokio::test]
    async fn stays_while_a_camera_is_enabled() {
        let d = tempfile::tempdir().unwrap();
        let sock = d.path().join("surveillance.sock");
        let ctx = ctx(d.path());
        let activity = ctx.activity.clone();
        activity.set_enabled(1);
        let server = tokio::spawn(serve(listen(&sock), ctx, Duration::from_millis(200)));
        tokio::time::sleep(Duration::from_millis(700)).await;
        assert!(!server.is_finished(), "resident with a camera enabled");
        // the last camera turned off: idle counts from then
        let off = Instant::now();
        activity.set_enabled(0);
        tokio::time::timeout(Duration::from_secs(5), server).await.expect("left when idle").unwrap().unwrap();
        assert!(off.elapsed() >= Duration::from_millis(200));
    }

    /// One client frame (masked, as clients must send them).
    fn frame(opcode: u8, payload: &[u8]) -> Vec<u8> {
        assert!(payload.len() < 126);
        let mask = [0x12u8, 0x34, 0x56, 0x78];
        let mut f = vec![0x80 | opcode, 0x80 | payload.len() as u8];
        f.extend_from_slice(&mask);
        f.extend(payload.iter().enumerate().map(|(i, b)| b ^ mask[i % 4]));
        f
    }

    /// One server frame (unmasked, short): opcode and payload.
    async fn read_frame(s: &mut UnixStream) -> (u8, Vec<u8>) {
        let mut head = [0u8; 2];
        s.read_exact(&mut head).await.unwrap();
        assert_eq!(head[1] & 0x80, 0, "server frames are not masked");
        let len = (head[1] & 0x7f) as usize;
        assert!(len < 126);
        let mut p = vec![0u8; len];
        s.read_exact(&mut p).await.unwrap();
        (head[0] & 0x0f, p)
    }

    async fn upgrade(sock: &std::path::Path, user: Option<&str>) -> (UnixStream, String) {
        let mut s = UnixStream::connect(sock).await.unwrap();
        let user = user.map(|u| format!("{USER_HEADER}: {u}\r\n")).unwrap_or_default();
        let req = format!(
            "GET /v1/plugins/surveillance/ws/echo HTTP/1.1\r\nHost: surveillance\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n\
             Sec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n{user}\r\n"
        );
        s.write_all(req.as_bytes()).await.unwrap();
        let mut head = Vec::new();
        let mut b = [0u8; 1];
        while !head.ends_with(b"\r\n\r\n") {
            s.read_exact(&mut b).await.unwrap();
            head.push(b[0]);
        }
        (s, String::from_utf8(head).unwrap())
    }

    /// A client that leaves in the middle of a request no longer counts: the daemon can leave.
    #[tokio::test]
    async fn a_request_given_up_by_its_client_ends() {
        let d = tempfile::tempdir().unwrap();
        let sock = d.path().join("surveillance.sock");
        let ctx = ctx(d.path());
        let activity = ctx.activity.clone();
        let app: Router = Router::new()
            .route("/poll", axum::routing::get(std::future::pending::<StatusCode>))
            .layer(axum::middleware::from_fn_with_state(ctx.clone(), track))
            .with_state(ctx);
        let server = tokio::spawn(axum::serve(UnixListener::bind(&sock).unwrap(), app).into_future());
        let mut s = UnixStream::connect(&sock).await.unwrap();
        s.write_all(b"GET /poll HTTP/1.1\r\nhost: surveillance\r\n\r\n").await.unwrap();
        wait_for("the request to run", async || activity.running.load(Ordering::SeqCst) == 1).await;
        drop(s);
        wait_for("the request given up", async || activity.running.load(Ordering::SeqCst) == 0).await;
        server.abort();
    }

    #[tokio::test]
    async fn echoes_text_and_binary_over_a_websocket() {
        let d = tempfile::tempdir().unwrap();
        let sock = d.path().join("surveillance.sock");
        let ctx = ctx(d.path());
        let activity = ctx.activity.clone();
        let server = tokio::spawn(serve(listen(&sock), ctx, Duration::from_millis(300)));

        // without a user: refused before the upgrade
        let (_, head) = upgrade(&sock, None).await;
        assert!(head.starts_with("HTTP/1.1 401"), "{head}");

        let (mut s, head) = upgrade(&sock, Some("alice")).await;
        assert!(head.starts_with("HTTP/1.1 101"), "{head}");
        // RFC 6455's example key and its answer
        assert!(head.to_ascii_lowercase().contains("sec-websocket-accept: s3pplmbitxaq9kygzzhzrbk+xoo="), "{head}");
        s.write_all(&frame(0x1, b"hello")).await.unwrap();
        assert_eq!(read_frame(&mut s).await, (0x1, b"hello".to_vec()));
        s.write_all(&frame(0x2, &[0, 1, 2, 255])).await.unwrap();
        assert_eq!(read_frame(&mut s).await, (0x2, vec![0, 1, 2, 255]));
        // a ping gets its pong
        s.write_all(&frame(0x9, b"p")).await.unwrap();
        assert_eq!(read_frame(&mut s).await, (0xA, b"p".to_vec()));
        // the open socket keeps the daemon up past its idle time
        tokio::time::sleep(Duration::from_millis(700)).await;
        assert!(!server.is_finished(), "an open WebSocket keeps it up");
        // close: answered, then the idle time runs
        s.write_all(&frame(0x8, &[0x03, 0xe8])).await.unwrap();
        assert_eq!(read_frame(&mut s).await.0, 0x8);
        drop(s);
        tokio::time::timeout(Duration::from_secs(5), server).await.expect("left when idle").unwrap().unwrap();
        assert_eq!(activity.running.load(Ordering::SeqCst), 0);
    }

    async fn wait_for(what: &str, mut ok: impl AsyncFnMut() -> bool) {
        for _ in 0..150 {
            if ok().await {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("timed out waiting for {what}");
    }

    /// V1 (F): camera CRUD with rights, settings and permissions round-trip, the supervisor
    /// probing and running the picked source with the delivered credentials, health, the walk
    /// test (long-poll), restart on change, the enabled count.
    #[tokio::test]
    async fn cameras_rights_health_and_walk_test() {
        use rynas_api_types::surveillance::EventDriver;
        use rynas_api_types::surveillance::internal::{AccessFile, AccessUser, CameraSecret, SecretsDelivery};
        use std::sync::atomic::Ordering::SeqCst;

        let d = tempfile::tempdir().unwrap();
        let sock = d.path().join("surveillance.sock");
        let ctx = ctx(d.path());
        ctx.access.replace(AccessFile {
            revision: 1,
            users: vec![
                AccessUser { name: "admin".into(), groups: vec![], admin: true },
                AccessUser { name: "ann".into(), groups: vec!["family".into()], admin: false },
                AccessUser { name: "bob".into(), groups: vec![], admin: false },
            ],
        });
        let (sources, probes, stats) = crate::camera::supervisor::fake::drivers(vec![EventDriver::OnvifPull, EventDriver::Isapi]);
        ctx.supervisor.attach_with(&ctx, sources, probes);
        crate::camera::init(&ctx).unwrap();
        let (activity, secrets, supervisor) = (ctx.activity.clone(), ctx.secrets.clone(), ctx.supervisor.clone());
        let server = tokio::spawn(serve(listen(&sock), ctx, Duration::from_secs(30)));
        let b = "/v1/plugins/surveillance";
        let s = sock.as_path();

        // create: administrators only, values checked
        let cam = r#"{"name":"Door","enabled":true,"address":{"host":"192.0.2.10","http_port":8890},"overrides":{"pre_s":10}}"#;
        assert_eq!(call(s, "POST", &format!("{b}/cameras"), Some("ann"), cam).await.0, StatusCode::FORBIDDEN);
        for bad in [r#"{"name":"D","address":{"host":"http://x"}}"#, r#"{"name":"D","address":{"host":"x"},"overrides":{"pre_s":31}}"#] {
            assert_eq!(call(s, "POST", &format!("{b}/cameras"), Some("admin"), bad).await.0, StatusCode::BAD_REQUEST, "{bad}");
        }
        let (st, v) = call(s, "POST", &format!("{b}/cameras"), Some("admin"), cam).await;
        assert_eq!(st, StatusCode::OK, "{v}");
        let id = v["id"].as_u64().unwrap();
        assert_eq!(activity.enabled.load(SeqCst), 1, "an enabled camera keeps the daemon up");

        // no right: as if it did not exist
        let (_, v) = call(s, "GET", &format!("{b}/cameras"), Some("ann"), "").await;
        assert_eq!(v["cameras"].as_array().unwrap().len(), 0);
        for (m, body) in [("GET", ""), ("PUT", cam), ("DELETE", "")] {
            assert_eq!(call(s, m, &format!("{b}/cameras/{id}"), Some("ann"), body).await.0, StatusCode::NOT_FOUND, "{m}");
        }

        // permissions: administrators, names checked, round-trip
        let bad = r#"{"entries":[{"kind":"user","name":"zed","rights":{"live":true}}]}"#;
        assert_eq!(call(s, "PUT", &format!("{b}/permissions"), Some("admin"), bad).await.0, StatusCode::BAD_REQUEST);
        let perms = format!(r#"{{"entries":[{{"camera_id":{id},"kind":"group","name":"family","rights":{{"live":true}}}},{{"kind":"user","name":"bob","rights":{{}}}}]}}"#);
        assert_eq!(call(s, "PUT", &format!("{b}/permissions"), Some("ann"), &perms).await.0, StatusCode::FORBIDDEN);
        let (st, v) = call(s, "PUT", &format!("{b}/permissions"), Some("admin"), &perms).await;
        assert_eq!((st, v["entries"].as_array().map(Vec::len)), (StatusCode::OK, Some(1)), "{v}");
        assert_eq!(call(s, "GET", &format!("{b}/permissions"), Some("admin"), "").await.1, v);

        // live only: sees it, may not edit or delete it
        let (_, v) = call(s, "GET", &format!("{b}/cameras"), Some("ann"), "").await;
        assert_eq!((v["cameras"][0]["id"].as_u64(), v["cameras"][0]["rights"]["live"].as_bool(), v["cameras"][0]["rights"]["manage"].as_bool()), (Some(id), Some(true), Some(false)));
        let (st, v) = call(s, "GET", &format!("{b}/cameras/{id}"), Some("ann"), "").await;
        assert_eq!((st, v["effective"]["pre_s"].as_u64(), v["effective"]["post_s"].as_u64(), v["credentials_set"].as_bool()), (StatusCode::OK, Some(10), Some(5), Some(false)));
        for (m, p, body) in [("PUT", "", cam), ("DELETE", "", ""), ("POST", "/walk-test", "{}"), ("POST", "/probe", "")] {
            assert_eq!(call(s, m, &format!("{b}/cameras/{id}{p}"), Some("ann"), body).await.0, StatusCode::FORBIDDEN, "{m} {p}");
        }
        assert_eq!(call(s, "GET", &format!("{b}/cameras/{id}"), Some("bob"), "").await.0, StatusCode::NOT_FOUND);
        assert_eq!(call(s, "GET", &format!("{b}/settings"), Some("ann"), "").await.0, StatusCode::FORBIDDEN);

        // global settings: the camera's own pre-roll stays, the post-roll follows
        let (st, mut g) = call(s, "GET", &format!("{b}/settings"), Some("admin"), "").await;
        assert_eq!(st, StatusCode::OK);
        g["post_s"] = 7.into();
        assert_eq!(call(s, "PUT", &format!("{b}/settings"), Some("ann"), &g.to_string()).await.0, StatusCode::FORBIDDEN);
        let (st, v) = call(s, "PUT", &format!("{b}/settings"), Some("admin"), &g.to_string()).await;
        assert_eq!((st, v), (StatusCode::OK, g.clone()));
        let (_, v) = call(s, "GET", &format!("{b}/cameras/{id}"), Some("admin"), "").await;
        assert_eq!((v["effective"]["pre_s"].as_u64(), v["effective"]["post_s"].as_u64()), (Some(10), Some(7)));

        // no credentials yet: offline with the reason
        let (_, v) = call(s, "GET", &format!("{b}/cameras/{id}/status"), Some("ann"), "").await;
        assert_eq!((v["state"].as_str(), v["last_error"]["code"].as_str(), v["level"].as_str()), (Some("offline"), Some("no_credentials"), Some("error")), "{v}");

        // rynasd delivers credentials (package E) and restarts the source: probe, pick, run
        let delivery = SecretsDelivery { full: false, secrets: vec![CameraSecret { camera_id: id, username: "bench".into(), password: "bench-pass".into(), updated_ms: 0 }], removed: vec![] };
        let (_, changed) = secrets.apply(delivery, &|c| c == id);
        for c in changed {
            supervisor.start(c);
        }
        wait_for("events arriving", async || {
            let (_, v) = call(s, "GET", &format!("{b}/cameras/{id}/status"), Some("ann"), "").await;
            v["events_arriving"].as_bool() == Some(true) && v["last_event_ms"].is_u64()
        })
        .await;
        let (_, v) = call(s, "GET", &format!("{b}/cameras/{id}"), Some("admin"), "").await;
        assert_eq!((v["vendor"].as_str(), v["event_driver"].as_str(), v["control"].as_str(), v["credentials_set"].as_bool()), (Some("Bench"), Some("isapi"), Some("onvif"), Some(true)));
        assert_eq!(v["streams"].as_array().map(Vec::len), Some(2), "the probe's streams kept");
        assert_eq!(stats.user.lock().unwrap().as_deref(), Some("bench"));
        let (_, v) = call(s, "GET", &format!("{b}/status/cameras"), Some("ann"), "").await;
        assert_eq!((v["cameras"][0]["connected"].as_bool(), v["cameras"][0]["level"].as_str()), (Some(true), Some("ok")), "{v}");
        let (_, v) = call(s, "GET", &format!("{b}/cameras/{id}/checks"), Some("admin"), "").await;
        assert!(v["findings"].as_array().is_some_and(|f| f.is_empty()), "{v}");

        // walk test: raw events by long-poll, kinds ticked
        let (st, w) = call(s, "POST", &format!("{b}/cameras/{id}/walk-test"), Some("admin"), r#"{"seconds":30}"#).await;
        assert_eq!((st, w["running"].as_bool()), (StatusCode::OK, Some(true)));
        let (_, w) = call(s, "GET", &format!("{b}/cameras/{id}/walk-test?after=0&wait=5"), Some("admin"), "").await;
        let first = w["events"][0]["received_ms"].as_u64().expect("an event");
        assert_eq!(w["events"][0]["source"].as_str(), Some("isapi"));
        assert!(w["events"][0]["raw"].as_str().unwrap().starts_with("<event"));
        let (_, w) = call(s, "GET", &format!("{b}/cameras/{id}/walk-test?after={first}&wait=5"), Some("admin"), "").await;
        assert!(w["events"][0]["received_ms"].as_u64().unwrap() > first);
        let kinds = w["kinds_seen"].as_array().unwrap();
        assert!(kinds.contains(&"motion".into()) && kinds.contains(&"pir".into()), "{w}");
        let (_, w) = call(s, "DELETE", &format!("{b}/cameras/{id}/walk-test"), Some("admin"), "").await;
        assert_eq!(w["running"].as_bool(), Some(false));
        assert_eq!(stats.runs.load(SeqCst), 1, "the walk test used the running subscription");

        // a new address restarts the source (the old one stops first, the camera is probed again)
        let moved = r#"{"name":"Door","enabled":true,"address":{"host":"192.0.2.11","http_port":8890},"overrides":{"pre_s":10}}"#;
        let (st, v) = call(s, "PUT", &format!("{b}/cameras/{id}"), Some("admin"), moved).await;
        assert_eq!((st, v["address"]["host"].as_str(), v["credentials_set"].as_bool()), (StatusCode::OK, Some("192.0.2.11"), Some(false)), "{v}");
        // the credentials were given for the old address: dropped until rynasd delivers new ones
        let delivery = SecretsDelivery { full: false, secrets: vec![CameraSecret { camera_id: id, username: "bench".into(), password: "bench-pass".into(), updated_ms: 0 }], removed: vec![] };
        let (_, changed) = secrets.apply(delivery, &|c| c == id);
        for c in changed {
            supervisor.start(c);
        }
        wait_for("the restart", async || stats.runs.load(SeqCst) == 2).await;
        assert_eq!((stats.stops.load(SeqCst), stats.probes.load(SeqCst)), (1, 2));

        // disabled: the source stops, the daemon may leave
        let off = moved.replace(r#""enabled":true"#, r#""enabled":false"#);
        assert_eq!(call(s, "PUT", &format!("{b}/cameras/{id}"), Some("admin"), &off).await.0, StatusCode::OK);
        wait_for("the stop", async || stats.stops.load(SeqCst) == 2).await;
        let (_, v) = call(s, "GET", &format!("{b}/cameras/{id}/status"), Some("admin"), "").await;
        assert_eq!((v["state"].as_str(), v["level"].as_str()), (Some("disabled"), Some("off")));
        assert_eq!(activity.enabled.load(SeqCst), 0);

        // delete: administrators only (403 for a user who sees it), then gone
        assert_eq!(call(s, "DELETE", &format!("{b}/cameras/{id}"), Some("ann"), "").await.0, StatusCode::FORBIDDEN);
        assert_eq!(call(s, "DELETE", &format!("{b}/cameras/{id}"), Some("admin"), "").await.0, StatusCode::NO_CONTENT);
        assert_eq!(call(s, "GET", &format!("{b}/cameras/{id}"), Some("admin"), "").await.0, StatusCode::NOT_FOUND);
        let (_, v) = call(s, "GET", &format!("{b}/permissions"), Some("admin"), "").await;
        assert_eq!(v["entries"].as_array().map(Vec::len), Some(0), "the camera's grants went with it");
        server.abort();
    }
}
