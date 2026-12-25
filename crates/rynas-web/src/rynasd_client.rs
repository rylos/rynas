//! The one client of the root daemon `rynasd` (HTTP/1.1 over its Unix socket, one
//! connection per call: logins, configuration changes and storage views are rare).
//!
//! Every call from rynas-web to rynasd goes through [`RynasdClient::send`]: one connection
//! setup with the `SO_PEERCRED` check, one table of deadlines ([`deadline`]), the session
//! user in `x-rynas-user` whenever there is one (guidelines A6), and one mapping of failures
//! to API errors ([`UpstreamError`]: unreachable → 503 `backend_unavailable`, no answer in
//! time → 504 `timeout`, garbage → 502 `bad_gateway`, rynasd's own `ApiError` as it is).
//! On top of it:
//! - [`RynasdClient::call`]: typed request/answer with a capped body, for what rynas-web
//!   must read (authentication, TOTP, storage disks enriched with bay numbers);
//! - [`RynasdClient::send`] itself for the pass-through proxy ([`crate::proxy`]), whose
//!   answers (JSON, task logs, SSE) stream back unchanged.
//!
//! The server end must run as root or as our own uid, so a process that managed to put a
//! socket in place cannot collect passwords.

use std::path::PathBuf;
use std::time::Duration;

use axum::http::{HeaderValue, Method, Request, StatusCode, header};
use http_body_util::{BodyExt, Full, Limited};
use hyper::body::{Bytes, Incoming};
use hyper::client::conn::http1::SendRequest;
use hyper_util::rt::TokioIo;
use rynas_api_types::{ApiError, TotpCode, TotpConfirmed, TotpEnrollment, error_codes};
use rynas_auth::TotpStatus;
use rynas_auth::backend::{AuthError, Authenticator, BoxFuture, Identity, TotpBackend, TotpError, TrustPolicy};
use rynas_auth::ipc::{AuthenticateRequest, EnrollRequest, TrustCheck, TrustChecked, TrustRequest, TrustRevoke, USER_HEADER};
use rynas_auth::trusted::{TrustClient, TrustGranted, TrustedRecord};
use serde::Serialize;
use serde::de::DeserializeOwned;
use tokio::net::UnixStream;

use crate::error::Error;

/// PAM may sleep a few seconds on failure.
pub const AUTH_DEADLINE: Duration = Duration::from_secs(15);
/// A first storage view may read SMART from many disks (smartctl has 30 s per disk, in
/// parallel); rynasd serves cached inventories after that.
pub const STORAGE_DEADLINE: Duration = Duration::from_secs(90);
/// Everything else: configuration, tasks, users and shares (long work runs as a task).
pub const DEFAULT_DEADLINE: Duration = Duration::from_secs(30);
/// A test message to a notification target (SMTP may take 40 s to fail).
pub const NOTIFY_TEST_DEADLINE: Duration = Duration::from_secs(60);
/// A network diagnostic (traceroute runs up to 45 s in rynasd).
pub const DIAGNOSTICS_DEADLINE: Duration = Duration::from_secs(60);
/// The first read of the update list after apt's state changed runs two apt simulations;
/// the kernel card may run `synodeb-dom status` (mounts the DOM).
pub const UPDATES_DEADLINE: Duration = Duration::from_secs(90);
/// The file manager: until the worker starts answering (rynasd allows its workers 120 s).
pub const FILES_DEADLINE: Duration = Duration::from_secs(130);
/// File manager uploads and saves: the body travels before the answer starts (16 MiB
/// chunks on a slow link; rynasd allows 600 s).
pub const FILES_UPLOAD_DEADLINE: Duration = Duration::from_secs(610);
/// An optional plugin's daemon ([`crate::plugins`]): its start by socket activation on a slow
/// NAS, its database opening, then the answer head (long work runs in the plugin's queue).
pub const PLUGINS_DEADLINE: Duration = Duration::from_secs(130);
/// Backup reads (snapshot lists and folders of a cloud repository, connection tests;
/// rynasd gives the worker 110 s).
pub const BACKUP_DEADLINE: Duration = Duration::from_secs(120);
/// A settings file upload (`POST /v1/backup/config/import`): the body (up to
/// [`CONFIG_UPLOAD_MAX`](rynas_api_types::backup::CONFIG_UPLOAD_MAX), 64 MiB, four times a
/// file manager chunk) travels before the answer starts, so the same pace as
/// [`FILES_UPLOAD_DEADLINE`] for four chunks.
pub const CONFIG_UPLOAD_DEADLINE: Duration = Duration::from_secs(2400);
/// PC backup: an agent's upload of a repository file (up to 512 MiB on a home uplink).
pub const PC_REPO_DEADLINE: Duration = Duration::from_secs(3600);
/// PC backup, btrfs method: rynasd answers a receive when the whole stream is in (a first
/// full send of a large PC over a slow link takes hours; rynasd stops one after 10 minutes
/// without data and the receive unit after 48 h).
pub const PC_BTRFS_DEADLINE: Duration = Duration::from_secs(48 * 3600);
/// PC backup: pairing (creates a repository: two key derivations), the plan's long poll
/// (55 s), the console's reads and downloads of a repository (the worker has 110 s).
pub const PC_AGENT_DEADLINE: Duration = Duration::from_secs(120);
/// The interface's optional sections for the session answer ([`RynasdClient::ui_sections`]):
/// the shell waits for that answer, so never long (rynasd answers from caches in a few ms).
pub const SECTIONS_DEADLINE: Duration = Duration::from_millis(300);
/// How long the last sections rynasd gave stand in when it does not answer in time.
pub const SECTIONS_KEEP: Duration = Duration::from_secs(60);
/// Largest answer read into memory by [`RynasdClient::call`] (pass-through answers stream).
pub const MAX_ANSWER: usize = 8 << 20;

/// Deadline of a call to `path` (rynasd's `/v1/...`): until the whole answer for typed calls,
/// until the response head for pass-through ones (a task log or an SSE stream may last).
pub fn deadline(path: &str) -> Duration {
    if path.starts_with("/v1/authenticate") || path.starts_with("/v1/totp/") || path.starts_with("/v1/auth/") {
        AUTH_DEADLINE
    } else if path == "/v1/ui/sections" {
        SECTIONS_DEADLINE
    } else if path.starts_with("/v1/storage/") || (path.starts_with("/v1/shares/") && path.ends_with("/lock")) {
        // the lock of an encrypted share stops and starts the containers that use it
        STORAGE_DEADLINE
    } else if path.starts_with("/v1/notifications/targets/") && path.ends_with("/test") {
        NOTIFY_TEST_DEADLINE
    } else if path.starts_with("/v1/network/diagnostics/") {
        DIAGNOSTICS_DEADLINE
    } else if path.starts_with("/v1/updates") {
        UPDATES_DEADLINE
    } else if path.split('?').next() == Some("/v1/backup/config/import") {
        CONFIG_UPLOAD_DEADLINE
    } else if path.starts_with("/v1/backup/") {
        BACKUP_DEADLINE
    } else if path.starts_with("/v1/pcbackup/repo/") {
        PC_REPO_DEADLINE
    } else if path.starts_with("/v1/pcbackup/agent/btrfs/receive") {
        PC_BTRFS_DEADLINE
    } else if path.starts_with("/v1/pcbackup/") {
        PC_AGENT_DEADLINE
    } else if path.starts_with("/v1/files/upload") || path.starts_with("/v1/files/edit/save") {
        FILES_UPLOAD_DEADLINE
    } else if path.starts_with("/v1/files/") {
        FILES_DEADLINE
    } else if path.starts_with("/v1/plugins/") {
        PLUGINS_DEADLINE
    } else {
        DEFAULT_DEADLINE
    }
}

/// Why a call to rynasd failed.
#[derive(Debug)]
pub enum UpstreamError {
    /// Could not connect or the connection broke (503 `backend_unavailable`).
    Unavailable(String),
    /// No answer within the deadline (504 `timeout`).
    Timeout,
    /// An answer rynas-web cannot read (502 `bad_gateway`).
    BadGateway(String),
    /// rynasd answered with an error of its own.
    Api(StatusCode, ApiError),
}

impl From<UpstreamError> for Error {
    fn from(e: UpstreamError) -> Self {
        match e {
            UpstreamError::Unavailable(m) => {
                tracing::warn!("rynasd: {m}");
                Error::new(
                    StatusCode::SERVICE_UNAVAILABLE,
                    error_codes::BACKEND_UNAVAILABLE,
                    "the rynas daemon (rynasd) is not reachable",
                )
            }
            UpstreamError::Timeout => Error::new(
                StatusCode::GATEWAY_TIMEOUT,
                error_codes::TIMEOUT,
                "the rynas daemon (rynasd) did not answer in time",
            ),
            UpstreamError::BadGateway(m) => {
                tracing::error!("rynasd: unexpected answer: {m}");
                Error::new(
                    StatusCode::BAD_GATEWAY,
                    error_codes::BAD_GATEWAY,
                    "unexpected answer from the rynas daemon (rynasd)",
                )
            }
            UpstreamError::Api(s, a) => Error(s, a),
        }
    }
}

pub struct RynasdClient {
    socket: PathBuf,
    /// Upper bound on every deadline (tests).
    cap: Option<Duration>,
    /// The last sections rynasd gave and when ([`RynasdClient::ui_sections`]).
    sections: std::sync::Mutex<Option<(std::time::Instant, Vec<String>)>>,
}

impl RynasdClient {
    pub fn new(socket: impl Into<PathBuf>) -> Self {
        Self {
            socket: socket.into(),
            cap: None,
            sections: std::sync::Mutex::new(None),
        }
    }

    /// The interface's optional sections present now ([`rynas_api_types::sections`]), for the
    /// session answer: rynasd's `GET /v1/ui/sections` within [`SECTIONS_DEADLINE`]; when it
    /// does not answer in time, its last answer if younger than [`SECTIONS_KEEP`]; else `None`
    /// (unknown: the interface uses what it remembers, then its own reads).
    pub async fn ui_sections(&self, user: &str) -> Option<Vec<String>> {
        let r = self
            .call::<rynas_api_types::UiSections>(Method::GET, "/v1/ui/sections", Some(user), None::<&()>)
            .await;
        let mut last = self.sections.lock().unwrap_or_else(|e| e.into_inner());
        match r {
            Ok(a) => {
                *last = Some((std::time::Instant::now(), a.sections.clone()));
                Some(a.sections)
            }
            Err(e) => {
                tracing::debug!("interface sections: {e:?}");
                last.as_ref().filter(|(at, _)| at.elapsed() < SECTIONS_KEEP).map(|(_, s)| s.clone())
            }
        }
    }

    /// Never wait longer than `max`, whatever the route (tests of the timeout path).
    pub fn with_deadline_cap(mut self, max: Duration) -> Self {
        self.cap = Some(max);
        self
    }

    fn deadline(&self, path: &str) -> Duration {
        let d = deadline(path);
        self.cap.map_or(d, |c| d.min(c))
    }

    /// Opens a connection, refusing a server that is neither root nor our own uid.
    async fn connect<B>(&self) -> Result<SendRequest<B>, String>
    where
        B: hyper::body::Body + Send + 'static,
        B::Data: Send,
        B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
    {
        let stream = UnixStream::connect(&self.socket)
            .await
            .map_err(|e| e.to_string())?;
        let peer = stream.peer_cred().map_err(|e| e.to_string())?;
        let me = current_uid();
        if peer.uid() != 0 && peer.uid() != me {
            return Err(format!("socket owned by uid {}, refusing", peer.uid()));
        }
        let (sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
            .await
            .map_err(|e| e.to_string())?;
        tokio::spawn(async move {
            let _ = conn.await;
        });
        Ok(sender)
    }

    /// Sends a request to rynasd as `user` and returns its answer with the body still
    /// streaming. The deadline ([`deadline`]) covers the connection and the response head.
    pub async fn send(
        &self,
        method: Method,
        path_and_query: &str,
        user: Option<&str>,
        content_type: Option<HeaderValue>,
        body: Bytes,
    ) -> Result<hyper::Response<Incoming>, UpstreamError> {
        self.send_within(
            self.deadline(path_and_query),
            method,
            path_and_query,
            user,
            content_type,
            body,
            &[],
        )
        .await
    }

    /// [`RynasdClient::send`] with extra internal headers (the session's local address for
    /// the network endpoints).
    pub async fn send_with_headers(
        &self,
        method: Method,
        path_and_query: &str,
        user: Option<&str>,
        content_type: Option<HeaderValue>,
        body: Bytes,
        extra: &[(&'static str, String)],
    ) -> Result<hyper::Response<Incoming>, UpstreamError> {
        self.send_within(
            self.deadline(path_and_query),
            method,
            path_and_query,
            user,
            content_type,
            body,
            extra,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn send_within(
        &self,
        limit: Duration,
        method: Method,
        path_and_query: &str,
        user: Option<&str>,
        content_type: Option<HeaderValue>,
        body: Bytes,
        extra: &[(&'static str, String)],
    ) -> Result<hyper::Response<Incoming>, UpstreamError> {
        let what = call_name(&method, path_and_query);
        let fut = async {
            let mut sender = self
                .connect()
                .await
                .map_err(|e| UpstreamError::Unavailable(format!("{what}: {e}")))?;
            let mut req = Request::builder()
                .method(method)
                .uri(path_and_query)
                .header(header::HOST, "rynasd");
            if let Some(u) = user {
                req = req.header(USER_HEADER, u);
            }
            if let Some(ct) = content_type {
                req = req.header(header::CONTENT_TYPE, ct);
            }
            for (k, v) in extra {
                req = req.header(*k, v.as_str());
            }
            let req = req
                .body(Full::new(body))
                .map_err(|e| UpstreamError::BadGateway(e.to_string()))?;
            sender
                .send_request(req)
                .await
                .map_err(|e| UpstreamError::Unavailable(format!("{what}: {e}")))
        };
        tokio::time::timeout(limit, fut)
            .await
            .unwrap_or(Err(UpstreamError::Timeout))
    }

    /// [`RynasdClient::send`] with a body that streams (the file manager: uploads go on to
    /// rynasd and its worker as they arrive, never whole in memory) and the given request
    /// headers. The deadline covers the connection, the body and the response head.
    pub async fn send_stream(
        &self,
        method: Method,
        path_and_query: &str,
        user: &str,
        headers: &[(header::HeaderName, HeaderValue)],
        body: axum::body::Body,
    ) -> Result<hyper::Response<Incoming>, UpstreamError> {
        let limit = self.deadline(path_and_query);
        let what = call_name(&method, path_and_query);
        let fut = async {
            let mut sender = self
                .connect::<axum::body::Body>()
                .await
                .map_err(|e| UpstreamError::Unavailable(format!("{what}: {e}")))?;
            let mut req = Request::builder()
                .method(method)
                .uri(path_and_query)
                .header(header::HOST, "rynasd")
                .header(USER_HEADER, user);
            for (k, v) in headers {
                req = req.header(k, v);
            }
            let req = req.body(body).map_err(|e| UpstreamError::BadGateway(e.to_string()))?;
            sender
                .send_request(req)
                .await
                .map_err(|e| UpstreamError::Unavailable(format!("{what}: {e}")))
        };
        tokio::time::timeout(limit, fut)
            .await
            .unwrap_or(Err(UpstreamError::Timeout))
    }

    /// [`RynasdClient::send_stream`] without a user: the PC agents' calls, which rynasd
    /// authenticates by their own token or code.
    pub async fn send_stream_anonymous(
        &self,
        method: Method,
        path_and_query: &str,
        headers: &[(header::HeaderName, HeaderValue)],
        body: axum::body::Body,
    ) -> Result<hyper::Response<Incoming>, UpstreamError> {
        let limit = self.deadline(path_and_query);
        let what = call_name(&method, path_and_query);
        let fut = async {
            let mut sender = self
                .connect::<axum::body::Body>()
                .await
                .map_err(|e| UpstreamError::Unavailable(format!("{what}: {e}")))?;
            let mut req = Request::builder()
                .method(method)
                .uri(path_and_query)
                .header(header::HOST, "rynasd");
            for (k, v) in headers {
                req = req.header(k, v);
            }
            let req = req.body(body).map_err(|e| UpstreamError::BadGateway(e.to_string()))?;
            sender
                .send_request(req)
                .await
                .map_err(|e| UpstreamError::Unavailable(format!("{what}: {e}")))
        };
        tokio::time::timeout(limit, fut)
            .await
            .unwrap_or(Err(UpstreamError::Timeout))
    }

    /// An HTTP/1.1 upgrade request (a WebSocket handshake through the plugin proxy) as
    /// `user`, with no body. The connection is served with upgrades, so on a `101` answer
    /// `hyper::upgrade::on` gives the raw stream to the server. The deadline covers the
    /// connection and the answer's head only, never the upgraded stream.
    pub async fn send_upgrade(
        &self,
        path_and_query: &str,
        user: &str,
        headers: &[(header::HeaderName, HeaderValue)],
    ) -> Result<hyper::Response<Incoming>, UpstreamError> {
        let limit = self.deadline(path_and_query);
        let what = call_name(&Method::GET, path_and_query);
        let fut = async {
            let stream = UnixStream::connect(&self.socket)
                .await
                .map_err(|e| UpstreamError::Unavailable(format!("{what}: {e}")))?;
            let peer = stream
                .peer_cred()
                .map_err(|e| UpstreamError::Unavailable(format!("{what}: {e}")))?;
            if peer.uid() != 0 && peer.uid() != current_uid() {
                return Err(UpstreamError::Unavailable(format!(
                    "{what}: socket owned by uid {}, refusing",
                    peer.uid()
                )));
            }
            let (mut sender, conn) =
                hyper::client::conn::http1::handshake::<_, Full<Bytes>>(TokioIo::new(stream))
                    .await
                    .map_err(|e| UpstreamError::Unavailable(format!("{what}: {e}")))?;
            tokio::spawn(async move {
                let _ = conn.with_upgrades().await;
            });
            let mut req = Request::builder()
                .method(Method::GET)
                .uri(path_and_query)
                .header(header::HOST, "rynasd")
                .header(USER_HEADER, user);
            for (k, v) in headers {
                req = req.header(k, v);
            }
            let req = req
                .body(Full::new(Bytes::new()))
                .map_err(|e| UpstreamError::BadGateway(e.to_string()))?;
            sender
                .send_request(req)
                .await
                .map_err(|e| UpstreamError::Unavailable(format!("{what}: {e}")))
        };
        tokio::time::timeout(limit, fut)
            .await
            .unwrap_or(Err(UpstreamError::Timeout))
    }

    /// A typed call: JSON body (if any) in, JSON answer out, read with a cap of
    /// [`MAX_ANSWER`] and within the route's deadline. An empty 2xx answer decodes as `null`
    /// (so `T = ()` fits 204).
    pub async fn call<T: DeserializeOwned>(
        &self,
        method: Method,
        path: &str,
        user: Option<&str>,
        body: Option<&impl Serialize>,
    ) -> Result<T, UpstreamError> {
        let limit = self.deadline(path);
        let fut = async {
            let bytes = match body {
                Some(b) => {
                    serde_json::to_vec(b).map_err(|e| UpstreamError::BadGateway(e.to_string()))?
                }
                None => Vec::new(),
            };
            let resp = self
                .send_within(
                    limit,
                    method,
                    path,
                    user,
                    Some(HeaderValue::from_static("application/json")),
                    Bytes::from(bytes),
                    &[],
                )
                .await?;
            let status = resp.status();
            let body = Limited::new(resp.into_body(), MAX_ANSWER)
                .collect()
                .await
                .map_err(|e| UpstreamError::BadGateway(format!("reading the answer: {e}")))?
                .to_bytes();
            if status.is_success() {
                let body: &[u8] = if body.is_empty() { b"null" } else { &body };
                serde_json::from_slice(body).map_err(|e| UpstreamError::BadGateway(e.to_string()))
            } else {
                match serde_json::from_slice::<ApiError>(&body) {
                    Ok(err) => Err(UpstreamError::Api(status, err)),
                    Err(_) => Err(UpstreamError::BadGateway(format!(
                        "{status}: {}",
                        String::from_utf8_lossy(&body[..body.len().min(200)])
                    ))),
                }
            }
        };
        tokio::time::timeout(limit, fut)
            .await
            .unwrap_or(Err(UpstreamError::Timeout))
    }
}

fn current_uid() -> u32 {
    // SAFETY: getuid cannot fail and has no preconditions.
    unsafe { libc::getuid() }
}

/// A call as the log names it when rynasd cannot be reached: method and path, never the
/// query (file names, filters), so a reader knows what failed ("GET /v1/tasks/stream").
fn call_name(method: &Method, path_and_query: &str) -> String {
    let path = path_and_query.split('?').next().unwrap_or(path_and_query);
    format!("{method} {path}")
}

fn totp_err(e: UpstreamError) -> TotpError {
    match e {
        UpstreamError::Api(_, a) => match a.code.as_str() {
            error_codes::TOTP_ALREADY_ENABLED => TotpError::AlreadyEnabled,
            error_codes::TOTP_NOT_ENROLLED => TotpError::NotEnrolled,
            error_codes::INVALID_TOTP => TotpError::InvalidCode,
            error_codes::BAD_REQUEST => TotpError::InvalidUser,
            _ => TotpError::Unavailable(format!("rynasd: {}", a.message)),
        },
        UpstreamError::Timeout => TotpError::Unavailable("rynasd: timeout".into()),
        UpstreamError::Unavailable(m) | UpstreamError::BadGateway(m) => {
            TotpError::Unavailable(format!("rynasd: {m}"))
        }
    }
}

fn user_path(user: &str, tail: &str) -> Result<String, TotpError> {
    // the name goes into a URL path: only accept the safe charset
    if !rynas_auth::valid_username(user) {
        return Err(TotpError::InvalidUser);
    }
    Ok(format!("/v1/totp/{user}{tail}"))
}

const NONE: Option<&()> = None;

/// The realm of the system (PAM) accounts rynasd checks: the only accounts that own paired
/// devices.
pub const PAM_REALM: &str = "pam";

impl Authenticator for RynasdClient {
    fn realm(&self) -> &str {
        PAM_REALM
    }

    fn authenticate<'a>(
        &'a self,
        username: &'a str,
        password: &'a str,
    ) -> BoxFuture<'a, Result<Identity, AuthError>> {
        Box::pin(async move {
            let req = AuthenticateRequest {
                username: username.into(),
                password: password.into(),
            };
            match self
                .call(Method::POST, "/v1/authenticate", None, Some(&req))
                .await
            {
                Ok(id) => Ok(id),
                Err(UpstreamError::Api(StatusCode::UNAUTHORIZED, _)) => {
                    Err(AuthError::InvalidCredentials)
                }
                // rynasd's own throttling: treat as a failure, the web limiter reports it
                Err(UpstreamError::Api(StatusCode::TOO_MANY_REQUESTS, _)) => {
                    Err(AuthError::InvalidCredentials)
                }
                Err(UpstreamError::Api(s, e)) => {
                    Err(AuthError::Unavailable(format!("rynasd: {s} {}", e.message)))
                }
                Err(UpstreamError::Timeout) => {
                    Err(AuthError::Unavailable("rynasd: timeout".into()))
                }
                Err(UpstreamError::Unavailable(m) | UpstreamError::BadGateway(m)) => {
                    Err(AuthError::Unavailable(format!("rynasd: {m}")))
                }
            }
        })
    }
}

impl TotpBackend for RynasdClient {
    fn status<'a>(&'a self, user: &'a str) -> BoxFuture<'a, Result<TotpStatus, TotpError>> {
        Box::pin(async move {
            self.call(Method::GET, &user_path(user, "")?, Some(user), NONE)
                .await
                .map_err(totp_err)
        })
    }

    fn enroll<'a>(
        &'a self,
        user: &'a str,
        account: &'a str,
    ) -> BoxFuture<'a, Result<TotpEnrollment, TotpError>> {
        Box::pin(async move {
            let body = EnrollRequest {
                account: account.into(),
            };
            self.call(
                Method::POST,
                &user_path(user, "/enroll")?,
                Some(user),
                Some(&body),
            )
            .await
            .map_err(totp_err)
        })
    }

    fn confirm<'a>(
        &'a self,
        user: &'a str,
        code: &'a str,
    ) -> BoxFuture<'a, Result<Vec<String>, TotpError>> {
        Box::pin(async move {
            let body = TotpCode { code: code.into() };
            self.call::<TotpConfirmed>(
                Method::POST,
                &user_path(user, "/confirm")?,
                Some(user),
                Some(&body),
            )
            .await
            .map(|c| c.recovery_codes)
            .map_err(totp_err)
        })
    }

    fn disable<'a>(&'a self, user: &'a str, code: &'a str) -> BoxFuture<'a, Result<(), TotpError>> {
        Box::pin(async move {
            let body = TotpCode { code: code.into() };
            self.call::<()>(
                Method::POST,
                &user_path(user, "/disable")?,
                Some(user),
                Some(&body),
            )
            .await
            .map_err(totp_err)
        })
    }

    fn verify<'a>(&'a self, user: &'a str, code: &'a str) -> BoxFuture<'a, Result<(), TotpError>> {
        Box::pin(async move {
            let body = TotpCode { code: code.into() };
            self.call::<()>(
                Method::POST,
                &user_path(user, "/verify")?,
                Some(user),
                Some(&body),
            )
            .await
            .map_err(totp_err)
        })
    }

    fn trust<'a>(
        &'a self,
        user: &'a str,
        client: &'a TrustClient,
        days: u32,
        replace: Option<&'a str>,
    ) -> BoxFuture<'a, Result<Option<TrustGranted>, TotpError>> {
        Box::pin(async move {
            let body = TrustRequest {
                client: client.clone(),
                days,
                replace: replace.map(str::to_string),
            };
            self.call(Method::POST, &user_path(user, "/trust")?, Some(user), Some(&body))
                .await
                .map_err(totp_err)
        })
    }

    fn check_trusted<'a>(
        &'a self,
        user: &'a str,
        token: &'a str,
        client: &'a TrustClient,
        days: u32,
    ) -> BoxFuture<'a, Result<Option<String>, TotpError>> {
        Box::pin(async move {
            let body = TrustCheck {
                token: token.into(),
                client: client.clone(),
                days,
            };
            self.call::<TrustChecked>(Method::POST, &user_path(user, "/trusted/check")?, Some(user), Some(&body))
                .await
                .map(|c| c.id)
                .map_err(totp_err)
        })
    }

    fn trusted_browsers<'a>(
        &'a self,
        user: &'a str,
        days: u32,
    ) -> BoxFuture<'a, Result<Vec<TrustedRecord>, TotpError>> {
        Box::pin(async move {
            self.call(Method::GET, &user_path(user, &format!("/trusted?days={days}"))?, Some(user), NONE)
                .await
                .map_err(totp_err)
        })
    }

    fn revoke_trusted<'a>(
        &'a self,
        user: &'a str,
        id: Option<&'a str>,
    ) -> BoxFuture<'a, Result<usize, TotpError>> {
        Box::pin(async move {
            let body = TrustRevoke { id: id.map(str::to_string) };
            self.call::<rynas_api_types::TrustRevoked>(Method::POST, &user_path(user, "/trusted/revoke")?, Some(user), Some(&body))
                .await
                .map(|r| r.revoked as usize)
                .map_err(totp_err)
        })
    }
}

/// The setting of remembered browsers, read from rynasd at each sign-in that needs it; 0 when
/// rynasd does not answer (a browser is then not remembered and the code is asked).
impl TrustPolicy for RynasdClient {
    fn remember_days(&self) -> BoxFuture<'_, u32> {
        Box::pin(async move {
            match self
                .call::<rynas_api_types::TrustSettings>(Method::GET, "/v1/auth/trust-settings", None, NONE)
                .await
            {
                Ok(s) => s.remember_days.min(rynas_api_types::MAX_REMEMBER_DAYS),
                Err(e) => {
                    tracing::warn!("the setting of remembered browsers could not be read: {e:?}: off");
                    0
                }
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deadlines_per_route() {
        assert_eq!(deadline("/v1/authenticate"), AUTH_DEADLINE);
        assert_eq!(deadline("/v1/totp/alice/verify"), AUTH_DEADLINE);
        assert_eq!(deadline("/v1/storage/disks/sda"), STORAGE_DEADLINE);
        assert_eq!(deadline("/v1/tasks?limit=5"), DEFAULT_DEADLINE);
        assert_eq!(deadline("/v1/shares/secret/lock"), STORAGE_DEADLINE);
        // a settings file upload gets an upload's time, its import and the other backup
        // routes the backup reads' deadline
        assert_eq!(deadline("/v1/backup/config/import"), CONFIG_UPLOAD_DEADLINE);
        assert!(CONFIG_UPLOAD_DEADLINE >= FILES_UPLOAD_DEADLINE * 4 - Duration::from_secs(40));
        assert_eq!(deadline("/v1/backup/config/import/abc"), BACKUP_DEADLINE);
        assert_eq!(deadline("/v1/backup/restic/jobs"), BACKUP_DEADLINE);
    }

    #[test]
    fn failed_calls_are_named_without_their_query() {
        assert_eq!(call_name(&Method::GET, "/v1/tasks/stream?config=1"), "GET /v1/tasks/stream");
        assert_eq!(call_name(&Method::POST, "/v1/config/apply"), "POST /v1/config/apply");
    }

    #[tokio::test]
    async fn unreachable_is_backend_unavailable() {
        let c = RynasdClient::new("/nonexistent/rynasd.sock");
        let e = c
            .call::<()>(Method::GET, "/v1/health?x=1", None, NONE)
            .await
            .unwrap_err();
        // the log line names the call
        assert!(matches!(&e, UpstreamError::Unavailable(m) if m.starts_with("GET /v1/health: ")), "{e:?}");
        let Error(status, api) = Error::from(e);
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(api.code, error_codes::BACKEND_UNAVAILABLE);
    }

    #[tokio::test]
    async fn no_answer_in_time_is_timeout() {
        let dir = std::env::temp_dir().join(format!("rynas-web-slow-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let socket = dir.join("s.sock");
        let _ = std::fs::remove_file(&socket);
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let slow = axum::Router::new().route(
            "/v1/tasks",
            axum::routing::get(|| async {
                tokio::time::sleep(Duration::from_secs(30)).await;
                "[]"
            }),
        );
        tokio::spawn(async move { axum::serve(listener, slow).await });
        let c = RynasdClient::new(&socket).with_deadline_cap(Duration::from_millis(200));
        let e = c
            .call::<()>(Method::GET, "/v1/tasks", Some("alice"), NONE)
            .await
            .unwrap_err();
        let Error(status, api) = Error::from(e);
        assert_eq!(status, StatusCode::GATEWAY_TIMEOUT);
        assert_eq!(api.code, error_codes::TIMEOUT);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
