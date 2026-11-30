//! The API on the plugin socket: only rynas-web (or root) may connect, the user comes from
//! `x-rynas-user`, and the daemon leaves after `idle` without requests (systemd keeps the
//! socket and starts it again on the next one; D-PH-PKG).

use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use axum::extract::{Request, State};
use axum::http::StatusCode;
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use rusqlite::Connection;
use rynas_api_types::photos::{LibraryList, PLUGIN_ID, PhotosStatus};
use rynas_api_types::{ApiError, error_codes};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::Notify;

/// The header rynas-web puts the session user in.
pub const USER_HEADER: &str = "x-rynas-user";

/// Shared by the handlers.
#[derive(Clone)]
pub struct Ctx {
    pub db: Arc<std::sync::Mutex<Connection>>,
    pub version: &'static str,
    pub activity: Arc<Activity>,
}

/// When the last request ended and how many are running: the idle exit waits for both.
pub struct Activity {
    start: Instant,
    last_ms: AtomicU64,
    running: AtomicUsize,
    changed: Notify,
}

impl Default for Activity {
    fn default() -> Self {
        Self { start: Instant::now(), last_ms: AtomicU64::new(0), running: AtomicUsize::new(0), changed: Notify::new() }
    }
}

impl Activity {
    fn now_ms(&self) -> u64 {
        self.start.elapsed().as_millis() as u64
    }

    fn begin(&self) {
        self.running.fetch_add(1, Ordering::SeqCst);
    }

    fn end(&self) {
        self.last_ms.store(self.now_ms(), Ordering::SeqCst);
        self.running.fetch_sub(1, Ordering::SeqCst);
        self.changed.notify_one();
    }

    /// Returns once nothing ran for `idle`: one timer for the remaining time, no polling.
    pub async fn idle(&self, idle: Duration) {
        loop {
            let quiet = Duration::from_millis(self.now_ms().saturating_sub(self.last_ms.load(Ordering::SeqCst)));
            if self.running.load(Ordering::SeqCst) == 0 && quiet >= idle {
                return;
            }
            let wait = if self.running.load(Ordering::SeqCst) > 0 { idle } else { idle - quiet };
            // a request ending wakes it early, to measure again from that end
            let _ = tokio::time::timeout(wait, self.changed.notified()).await;
        }
    }
}

/// Counts a request from its start to the end of its answer's head.
async fn track(State(ctx): State<Ctx>, req: Request, next: Next) -> Response {
    ctx.activity.begin();
    let r = next.run(req).await;
    ctx.activity.end();
    r
}

/// An error answer: `{code, message}` with its status.
struct Fail(StatusCode, &'static str, String);

impl IntoResponse for Fail {
    fn into_response(self) -> Response {
        (self.0, Json(ApiError::new(self.1, self.2))).into_response()
    }
}

fn error(status: StatusCode, code: &'static str, message: impl Into<String>) -> Response {
    Fail(status, code, message.into()).into_response()
}

/// The user rynas-web forwards: a Linux user name, never empty.
fn user_of(req: &axum::http::HeaderMap) -> Result<String, Fail> {
    let u = req.get(USER_HEADER).and_then(|v| v.to_str().ok()).unwrap_or("");
    let ok = !u.is_empty() && u.len() <= 64 && !u.starts_with('-') && u.chars().all(|c| c.is_ascii_alphanumeric() || "._-@$".contains(c));
    if ok { Ok(u.to_string()) } else { Err(Fail(StatusCode::UNAUTHORIZED, error_codes::UNAUTHENTICATED, "no user given".into())) }
}

/// Runs `f` on the index off the async threads.
async fn with_db<T: Send + 'static>(ctx: &Ctx, f: impl FnOnce(&Connection) -> Result<T, String> + Send + 'static) -> Result<T, Fail> {
    let db = ctx.db.clone();
    tokio::task::spawn_blocking(move || f(&db.lock().unwrap_or_else(|e| e.into_inner())))
        .await
        .map_err(|e| e.to_string())
        .and_then(|r| r)
        .map_err(|e| {
            tracing::error!("index: {e}");
            Fail(StatusCode::INTERNAL_SERVER_ERROR, error_codes::INTERNAL, "the photo index could not be read".into())
        })
}

async fn status(State(ctx): State<Ctx>, headers: axum::http::HeaderMap) -> Result<Json<PhotosStatus>, Fail> {
    let user = user_of(&headers)?;
    let version = ctx.version;
    let s = with_db(&ctx, move |c| {
        let libs = crate::db::libraries(c, &user)?;
        Ok(PhotosStatus {
            version: version.to_string(),
            schema: crate::db::schema(c)?,
            libraries: libs.len() as u32,
            assets: libs.iter().map(|l| l.assets).sum(),
        })
    })
    .await?;
    Ok(Json(s))
}

async fn libraries(State(ctx): State<Ctx>, headers: axum::http::HeaderMap) -> Result<Json<LibraryList>, Fail> {
    let user = user_of(&headers)?;
    let libraries = with_db(&ctx, move |c| crate::db::libraries(c, &user)).await?;
    Ok(Json(LibraryList { libraries }))
}

async fn not_found() -> Response {
    error(StatusCode::NOT_FOUND, error_codes::NOT_FOUND, "no such route")
}

pub fn router(ctx: Ctx) -> Router {
    let base = format!("/v1/plugins/{PLUGIN_ID}");
    Router::new()
        .route(&format!("{base}/status"), get(status))
        .route(&format!("{base}/libraries"), get(libraries))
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

impl axum::serve::Listener for PeerChecked {
    type Io = UnixStream;
    type Addr = tokio::net::unix::SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        loop {
            match self.listener.accept().await {
                Ok((s, a)) => match s.peer_cred() {
                    Ok(p) if self.allowed.contains(&p.uid()) => return (s, a),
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

    fn local_addr(&self) -> std::io::Result<Self::Addr> {
        self.listener.local_addr()
    }
}

/// Serves until `idle` passes without requests, or SIGTERM/SIGINT; running requests end first.
pub async fn serve(listener: PeerChecked, ctx: Ctx, idle: Duration) -> std::io::Result<()> {
    let activity = ctx.activity.clone();
    let stop = async move {
        let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).ok();
        tokio::select! {
            _ = activity.idle(idle) => tracing::info!("idle for {} s: leaving", idle.as_secs()),
            _ = async { match term.as_mut() { Some(t) => { t.recv().await; } None => std::future::pending().await } } => tracing::info!("stopping"),
            _ = tokio::signal::ctrl_c() => tracing::info!("stopping"),
        }
    };
    axum::serve(listener, router(ctx)).with_graceful_shutdown(stop).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use http_body_util::BodyExt;

    async fn get(sock: &std::path::Path, path: &str, user: Option<&str>) -> (StatusCode, serde_json::Value) {
        let s = UnixStream::connect(sock).await.unwrap();
        let (mut tx, conn) = hyper::client::conn::http1::handshake(hyper_util::rt::TokioIo::new(s)).await.unwrap();
        tokio::spawn(conn);
        let mut req = axum::http::Request::get(path).header("host", "photos");
        if let Some(u) = user {
            req = req.header(USER_HEADER, u);
        }
        let r = tx.send_request(req.body(http_body_util::Empty::<axum::body::Bytes>::new()).unwrap()).await.unwrap();
        let status = r.status();
        let body = r.into_body().collect().await.unwrap().to_bytes();
        (status, serde_json::from_slice(&body).unwrap_or(serde_json::Value::Null))
    }

    #[tokio::test]
    async fn answers_then_leaves_when_idle() {
        let d = tempfile::tempdir().unwrap();
        let c = crate::db::open(&d.path().join("index.db")).unwrap();
        crate::db::add_personal(&c, "alice", "/home/alice/Photos").unwrap();
        let ctx = Ctx { db: Arc::new(std::sync::Mutex::new(c)), version: "9.9.9", activity: Arc::default() };
        let sock = d.path().join("photos.sock");
        let listener = PeerChecked { listener: UnixListener::bind(&sock).unwrap(), allowed: allowed_uids() };
        let started = Instant::now();
        let server = tokio::spawn(serve(listener, ctx, Duration::from_millis(600)));

        let (s, v) = get(&sock, "/v1/plugins/photos/status", Some("alice")).await;
        assert_eq!(s, StatusCode::OK, "{v}");
        assert_eq!((v["version"].as_str(), v["schema"].as_u64(), v["libraries"].as_u64()), (Some("9.9.9"), Some(crate::db::SCHEMA as u64), Some(1)));
        let (s, v) = get(&sock, "/v1/plugins/photos/libraries", Some("bob")).await;
        assert_eq!((s, v["libraries"].as_array().map(Vec::len)), (StatusCode::OK, Some(0)));
        let (s, v) = get(&sock, "/v1/plugins/photos/status", None).await;
        assert_eq!((s, v["code"].as_str()), (StatusCode::UNAUTHORIZED, Some(error_codes::UNAUTHENTICATED)));
        let (s, v) = get(&sock, "/v1/plugins/photos/nope", Some("alice")).await;
        assert_eq!((s, v["code"].as_str()), (StatusCode::NOT_FOUND, Some(error_codes::NOT_FOUND)));
        let (s, _) = get(&sock, "/v1/plugins/photos/status", Some("../x")).await;
        assert_eq!(s, StatusCode::UNAUTHORIZED);

        // requests keep it alive; then it leaves on its own
        tokio::time::timeout(Duration::from_secs(5), server).await.expect("left when idle").unwrap().unwrap();
        assert!(started.elapsed() >= Duration::from_millis(600));
    }
}
