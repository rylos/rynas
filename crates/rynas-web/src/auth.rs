//! `/api/v1/auth/*` handlers and the session/CSRF middleware of the whole API.
//!
//! - The session token travels only in the `rynas_session` cookie (`HttpOnly`,
//!   `SameSite=Strict`, `Secure` over HTTPS or with `--secure-cookies`).
//! - Every `/api/v1` route except `auth/login` and `auth/session` needs a valid session; any
//!   method other than GET/HEAD/OPTIONS also needs the session's CSRF token in `X-CSRF-Token`.
//!   Login itself takes JSON only, which a cross-site form cannot send without a CORS
//!   preflight.
//! - Only user-initiated requests renew the idle timeout (like Proxmox VE: an open
//!   tab alone does not keep a session alive). SSE streams (`/events`, `*/stream`) and
//!   requests marked [`BACKGROUND_HEADER`]`: 1` — the UI's timers, polling and reconnects —
//!   are checked but do not renew it; streams end when their session does.

use std::net::{IpAddr, Ipv4Addr};

use axum::extract::rejection::JsonRejection;
use axum::extract::{Request, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use rynas_api_types::{
    ApiError, BACKGROUND_HEADER, CSRF_HEADER, LoginRequest, Role, SESSION_COOKIE, Session, TRUST_COOKIE,
    TotpCode, TotpConfirmed, TotpEnrollment, TotpRequiredError, TrustRevoked, TrustedBrowser, TrustedBrowsers,
    error_codes,
};
use rynas_auth::backend::TotpError;
use rynas_auth::service::{BrowserTrust, TotpOpError};
use rynas_auth::session::SessionData;
use rynas_auth::LoginError;
use rynas_auth::ipc::AccountState;

use crate::api::Error;
use crate::app::AppState;
use crate::conn::Client;
use crate::rynasd_client::PAM_REALM;

/// Shortest interval between two lockout notifications for the same account.
const LOCKOUT_NOTICE: std::time::Duration = std::time::Duration::from_secs(600);

/// The authenticated session of the current request (set by [`require_session`]).
#[derive(Clone)]
pub struct CurrentSession(pub SessionData);

/// The session token from the `Cookie` header(s).
pub fn session_token(headers: &HeaderMap) -> Option<&str> {
    cookie_value(headers, SESSION_COOKIE)
}

/// The value of the cookie `name` from the `Cookie` header(s).
fn cookie_value<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .filter_map(|kv| kv.trim().split_once('='))
        .find(|(k, _)| *k == name)
        .map(|(_, v)| v.trim_matches('"'))
        .filter(|v| !v.is_empty())
}

/// The remembered-browser token from the `Cookie` header(s) ([`TRUST_COOKIE`]).
pub fn trust_token(headers: &HeaderMap) -> Option<&str> {
    cookie_value(headers, TRUST_COOKIE)
}

/// The client's address for the rate limit, the failure log (fail2ban) and notifications:
/// the TCP peer, or the right-most untrusted `X-Forwarded-For` entry when the request came
/// from the reverse proxy on this host ([`crate::conn`]). Never a header from anyone else.
pub(crate) fn client_ip(client: Option<Extension<Client>>) -> IpAddr {
    client
        .map(|Extension(c)| c.ip)
        .unwrap_or(IpAddr::V4(Ipv4Addr::UNSPECIFIED))
}

/// Whether the session cookie gets `Secure`: over the HTTPS port, with `--secure-cookies`, or
/// with `X-Forwarded-Proto: https` (rynas-caddy sets it; a proxy on another host may too).
/// The header is honoured from anyone: a spoofed one can only make the cookie stricter (a
/// browser drops a `Secure` cookie set over plain HTTP, so the spoofer only logs itself out).
fn is_https(st: &AppState, headers: &HeaderMap, tls: bool) -> bool {
    st.secure_cookies
        || tls
        || headers
            .get("x-forwarded-proto")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.eq_ignore_ascii_case("https"))
}

fn cookie(value: &str, max_age_s: u64, secure: bool) -> HeaderValue {
    let secure = if secure { "; Secure" } else { "" };
    HeaderValue::from_str(&format!(
        "{SESSION_COOKIE}={value}; Path=/; HttpOnly; SameSite=Strict; Max-Age={max_age_s}{secure}"
    ))
    .expect("cookie made of token characters")
}

/// The remembered-browser cookie: only the sign-in routes see it.
fn trust_cookie(value: &str, max_age_s: u64, secure: bool) -> HeaderValue {
    let secure = if secure { "; Secure" } else { "" };
    HeaderValue::from_str(&format!(
        "{TRUST_COOKIE}={value}; Path=/api/v1/auth; HttpOnly; SameSite=Strict; Max-Age={max_age_s}{secure}"
    ))
    .expect("cookie made of token characters")
}

fn unauthenticated() -> Error {
    Error::new(
        StatusCode::UNAUTHORIZED,
        error_codes::UNAUTHENTICATED,
        "login required",
    )
}

fn rate_limited(retry: std::time::Duration) -> Response {
    let secs = retry.as_secs() + u64::from(retry.subsec_nanos() > 0);
    let mut r = Error::new(
        StatusCode::TOO_MANY_REQUESTS,
        error_codes::RATE_LIMITED,
        format!("too many failed attempts, retry in {secs} s"),
    )
    .into_response();
    r.headers_mut()
        .insert(header::RETRY_AFTER, HeaderValue::from(secs.max(1)));
    r
}

fn bad_json(e: JsonRejection) -> Error {
    Error::from(e)
}

/// Whether a request renews the session's idle timeout: not for event streams (metrics,
/// tasks, events, the live output of a scheduled task) nor for requests the client marks as
/// background ([`BACKGROUND_HEADER`]).
pub fn renews_idle(path: &str, headers: &HeaderMap) -> bool {
    let stream = path.ends_with("/stream") || path.ends_with("/events") || path.ends_with("/live");
    let background = headers
        .get(BACKGROUND_HEADER)
        .is_some_and(|v| v.as_bytes() == b"1");
    !(stream || background)
}

/// The bearer access token of a paired device (`Authorization: Bearer …`).
pub fn bearer_token(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer ").or_else(|| v.strip_prefix("bearer ")))
        .map(str::trim)
        .filter(|t| !t.is_empty())
}

/// `path` relative to `/api/v1` (the middleware sees it with or without the prefix).
fn api_path(path: &str) -> &str {
    path.strip_prefix("/api/v1").unwrap_or(path)
}

/// Whether `list` (`(method, path prefix)` pairs, `"*"` for any method) refuses this request
/// to a paired device. The production list is [`rynas_api_types::devices::NOT_FOR_DEVICES`].
pub fn refused_to_devices(list: &[(&str, &str)], method: &Method, path: &str) -> bool {
    let p = api_path(path);
    // a `*` segment of the prefix stands for any one segment of the path
    let under = |prefix: &str| {
        let want: Vec<&str> = prefix.trim_end_matches('/').split('/').collect();
        let have: Vec<&str> = p.split('/').collect();
        have.len() >= want.len() && want.iter().zip(&have).all(|(w, h)| *w == "*" || w == h)
    };
    list.iter().any(|(m, prefix)| (*m == "*" || m.eq_ignore_ascii_case(method.as_str())) && under(prefix))
}

/// A restart, shutdown or cancellation asked by a request: `restart`, `shutdown`, `cancel`.
fn power_action(method: &Method, path: &str, body: &[u8]) -> Option<&'static str> {
    if *method != Method::POST {
        return None;
    }
    match api_path(path) {
        "/system/power/cancel" => Some("cancel"),
        "/system/power" => {
            let r: rynas_api_types::power::SystemPowerRequest = serde_json::from_slice(body).ok()?;
            Some(match r.action {
                rynas_api_types::power::SystemPowerAction::Restart => "restart",
                rynas_api_types::power::SystemPowerAction::Shutdown => "shutdown",
            })
        }
        _ => None,
    }
}

/// A request with a device's access token: the device acts as its user (same role, no
/// CSRF: a bearer is not ambient), except the routes of
/// [`rynas_api_types::devices::NOT_FOR_DEVICES`]. Every write is written to the audit log
/// with the device; a restart or shutdown also raises a security notification.
async fn device_request(st: AppState, token: &str, mut req: Request, next: Next) -> Response {
    let Some(s) = st.auth.sessions().get_bearer(token) else {
        return unauthenticated().into_response();
    };
    let method = req.method().clone();
    let path = req.uri().path().to_string();
    if refused_to_devices(rynas_api_types::devices::NOT_FOR_DEVICES, &method, &path) {
        return Error::new(
            StatusCode::FORBIDDEN,
            error_codes::NOT_FOR_DEVICES,
            "not allowed from a paired device: use the web interface",
        )
        .into_response();
    }
    let Some(device) = s.device.clone() else {
        return unauthenticated().into_response();
    };
    let ip = req
        .extensions()
        .get::<Client>()
        .map(|c| c.ip)
        .unwrap_or(IpAddr::V4(Ipv4Addr::UNSPECIFIED));
    if st.devices.seen(&device.id, ip, st.auth.pairings().now_ms()) {
        crate::devices::mark_delivered(&st, &device.id);
    }
    let write = !matches!(method, Method::GET | Method::HEAD | Method::OPTIONS);
    let mut power = None;
    if write {
        tracing::info!(
            target: "rynas::audit",
            "device {} ({}) of {} from {ip}: {method} {}",
            device.id,
            crate::auth::log_name(&device.name),
            s.user.username,
            api_path(&path)
        );
        if api_path(&path).starts_with("/system/power") {
            let (parts, body) = req.into_parts();
            let Ok(bytes) = axum::body::to_bytes(body, 64 << 10).await else {
                return Error::new(
                    StatusCode::PAYLOAD_TOO_LARGE,
                    error_codes::PAYLOAD_TOO_LARGE,
                    "request body too large",
                )
                .into_response();
            };
            power = power_action(&method, &path, &bytes);
            req = Request::from_parts(parts, axum::body::Body::from(bytes));
        }
    }
    let user = s.user.username.clone();
    req.extensions_mut().insert(CurrentSession(s));
    let resp = next.run(req).await;
    if let Some(action) = power.filter(|_| resp.status().is_success()) {
        rynas_notify::Notifier::emit(&*st.notifier, rynas_notify::checks::device_power(
            &user,
            &device.id,
            &device.name,
            action,
        ));
    }
    resp
}

/// A user-supplied name made safe for one log line.
pub(crate) fn log_name(s: &str) -> String {
    rynas_auth::log_safe(s)
}

/// Middleware: a valid session for everything, the CSRF token for state-changing methods;
/// or a paired device's bearer access token ([`device_request`]).
pub async fn require_session(State(st): State<AppState>, mut req: Request, next: Next) -> Response {
    if let Some(token) = bearer_token(req.headers()).map(str::to_string) {
        return device_request(st, &token, req, next).await;
    }
    let touch = renews_idle(req.uri().path(), req.headers());
    let Some(s) = session_token(req.headers()).and_then(|t| st.auth.sessions().get(t, touch))
    else {
        return unauthenticated().into_response();
    };
    if !matches!(*req.method(), Method::GET | Method::HEAD | Method::OPTIONS) {
        let h = req.headers().get(CSRF_HEADER).and_then(|v| v.to_str().ok());
        if !s.check_csrf(h) {
            return Error::new(
                StatusCode::FORBIDDEN,
                error_codes::CSRF,
                "missing or invalid X-CSRF-Token header",
            )
            .into_response();
        }
    }
    req.extensions_mut().insert(CurrentSession(s));
    next.run(req).await
}

/// How often the accounts behind the web sessions are checked while there are some.
pub const ACCOUNTS_EVERY: std::time::Duration = std::time::Duration::from_secs(60);

/// Every [`ACCOUNTS_EVERY`] while a system account has a web session: the sessions of an
/// account removed, disabled or no longer an administrator end ([`sweep_accounts`]), as its
/// paired devices do ([`crate::devices::sweep`]); without it an open tab would stay an
/// administrator for up to 12 hours. Without a session it sleeps without a timer.
pub fn spawn_account_sweeper(st: AppState) {
    tokio::spawn(async move {
        loop {
            if st.auth.sessions().web_users(PAM_REALM).is_empty() {
                st.auth.sessions().created().notified().await;
                continue;
            }
            tokio::time::sleep(ACCOUNTS_EVERY).await;
            sweep_accounts(&st).await;
        }
    });
}

/// Asks rynasd for the state of each system account with a web session.
pub async fn sweep_accounts(st: &AppState) {
    for user in st.auth.sessions().web_users(PAM_REALM) {
        if !rynas_auth::valid_username(&user) {
            continue;
        }
        let path = format!("/v1/accounts/{user}/state");
        match st.rynasd.call::<AccountState>(Method::GET, &path, None, None::<&()>).await {
            Ok(a) => apply_account(&st.auth, &user, a),
            // rynasd restarting or busy: nothing is decided
            Err(e) => tracing::debug!("account check of {user}: {e:?}"),
        }
    }
}

/// Ends the web sessions of `user` when the account may no longer sign in.
fn apply_account(auth: &rynas_auth::AuthService, user: &str, a: AccountState) {
    let role = |groups| auth.role_of(&rynas_auth::Identity { username: user.to_string(), groups });
    let why = match a {
        AccountState { closed: true, .. } => "account removed or disabled",
        AccountState { groups: Some(g), .. } if role(g.clone()).is_none() => "no longer an administrator",
        _ => return,
    };
    auth.sessions().remove_user_except(user, PAM_REALM, None);
    tracing::info!(target: "rynas::audit", "web sessions of {user} ended ({why})");
}

/// Whether `role` may change the system. An exhaustive match: a new role cannot be added
/// without deciding here what it may do.
pub fn is_admin(role: Role) -> bool {
    match role {
        Role::Admin => true,
    }
}

/// Reads that are as sensitive as a change (they hand out key material, or anything of
/// Docker and the app catalogue: container logs and stack files hold secrets, and the
/// engine is root; Tailscale's tailnet names and addresses).
fn admin_read(path: &str) -> bool {
    path.ends_with("/luks-header")
        // another user's remembered browsers
        || (path.contains("/users/") && path.ends_with("/trusted-browsers"))
        || [
            "/api/v1/docker/",
            "/docker/",
            "/api/v1/apps/",
            "/apps/",
            "/api/v1/web-access",
            "/web-access",
            "/api/v1/tailscale",
            "/tailscale",
            // file names inside the backups, repository locations
            "/api/v1/backup/",
            "/backup/",
            // replication: the NAS' public key, remote hosts and replica contents
            "/api/v1/snapshots/replication",
            "/snapshots/replication",
            // the Photos plugin's libraries: folders and who may read them
            "/api/v1/photos/",
            "/photos/",
            // the Surveillance plugin's camera credentials (user names) and discovery
            "/api/v1/surveillance/",
            "/surveillance/",
        ]
        .iter()
        .any(|p| path.starts_with(p))
}

/// Route layer after [`require_session`] on every route except the user's own session
/// (logout, TOTP) and preferences (`/prefs/…`): any method other than GET/HEAD/OPTIONS — and the few reads of
/// [`admin_read`] — needs the administrator role (403 `forbidden`). Every session is an
/// administrator today; the guard makes adding other roles safe. A request that reaches it
/// without a session is refused too.
pub async fn require_admin(req: Request, next: Next) -> Response {
    let read = matches!(*req.method(), Method::GET | Method::HEAD | Method::OPTIONS);
    if read && !admin_read(req.uri().path()) {
        return next.run(req).await;
    }
    let role = req
        .extensions()
        .get::<CurrentSession>()
        .map(|s| s.0.user.role);
    if role.is_some_and(is_admin) {
        return next.run(req).await;
    }
    Error::new(
        StatusCode::FORBIDDEN,
        error_codes::FORBIDDEN,
        "administrators only",
    )
    .into_response()
}

/// `/api/v1` fallback: 404 for a logged-in client, 401 otherwise.
pub async fn fallback(State(st): State<AppState>, headers: HeaderMap) -> Error {
    let signed_in = match bearer_token(&headers) {
        Some(t) => st.auth.sessions().get_bearer(t).is_some(),
        None => session_token(&headers)
            .and_then(|t| st.auth.sessions().get(t, false))
            .is_some(),
    };
    if signed_in {
        Error::not_found("no such API endpoint")
    } else {
        unauthenticated()
    }
}

/// `POST /api/v1/auth/reauth`: the user's password (and TOTP code) again; the session counts
/// as freshly authenticated for the actions that need it (pairing a device). Same rate
/// limit, delay and errors as a login.
pub async fn reauth(
    State(st): State<AppState>,
    client: Option<Extension<Client>>,
    Extension(CurrentSession(s)): Extension<CurrentSession>,
    body: Result<Json<rynas_api_types::ReauthRequest>, JsonRejection>,
) -> Response {
    let Json(req) = match body {
        Ok(b) => b,
        Err(e) => return bad_json(e).into_response(),
    };
    let ip = client_ip(client);
    match st.auth.reauth(ip, &s, &req.password, req.totp.as_deref()).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => {
            let login = LoginRequest {
                username: s.user.username.clone(),
                password: String::new(),
                totp: None,
                remember: false,
            };
            login_failed(&st, &login, ip, e)
        }
    }
}

pub async fn login(
    State(st): State<AppState>,
    client: Option<Extension<Client>>,
    tls: Option<Extension<crate::tls::Https>>,
    headers: HeaderMap,
    body: Result<Json<LoginRequest>, JsonRejection>,
) -> Response {
    let Json(req) = match body {
        Ok(b) => b,
        Err(e) => return bad_json(e).into_response(),
    };
    let ip = client_ip(client);
    let browser = BrowserTrust {
        token: trust_token(&headers).map(str::to_string),
        user_agent: headers
            .get(header::USER_AGENT)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_string(),
    };
    match st.auth.login_browser(ip, &req, &browser).await {
        Ok(ok) => {
            // a session cookie from before is replaced: drop that session too
            if let Some(old) = session_token(&headers) {
                st.auth
                    .sessions()
                    .remove(&rynas_auth::session::session_id(old));
            }
            let secure = is_https(&st, &headers, tls.is_some());
            let max_age = st.auth.sessions().config().absolute_timeout.as_secs();
            let mut r = Json(session_answer(&st, &ok.session).await).into_response();
            r.headers_mut()
                .append(header::SET_COOKIE, cookie(&ok.token, max_age, secure));
            if let Some(g) = &ok.granted {
                let now = st.auth.pairings().now_ms();
                let left = g.expires_ms.saturating_sub(now) / 1000;
                r.headers_mut()
                    .append(header::SET_COOKIE, trust_cookie(&g.token, left, secure));
            }
            r
        }
        // with how long this browser may be remembered, for the box next to the code
        Err(LoginError::TotpRequired) => {
            let body = TotpRequiredError {
                error: ApiError::new(error_codes::TOTP_REQUIRED, "a TOTP code is required"),
                remember_days: st.auth.remember_days().await,
            };
            (StatusCode::UNAUTHORIZED, Json(body)).into_response()
        }
        Err(e) => login_failed(&st, &req, ip, e),
    }
}

/// The answer to a refused login (the web login and the restore TUI's administrator login).
pub(crate) fn login_failed(st: &AppState, req: &LoginRequest, ip: IpAddr, e: LoginError) -> Response {
    match e {
        LoginError::TotpNotEnabled => Error::new(
            StatusCode::UNAUTHORIZED,
            error_codes::TOTP_NOT_ENROLLED,
            "this login needs an administrator account with TOTP turned on",
        )
        .into_response(),
        LoginError::InvalidCredentials => Error::new(
            StatusCode::UNAUTHORIZED,
            error_codes::INVALID_CREDENTIALS,
            "invalid user name or password",
        )
        .into_response(),
        LoginError::TotpRequired => Error::new(
            StatusCode::UNAUTHORIZED,
            error_codes::TOTP_REQUIRED,
            "a TOTP code is required",
        )
        .into_response(),
        LoginError::InvalidTotp => Error::new(
            StatusCode::UNAUTHORIZED,
            error_codes::INVALID_TOTP,
            "invalid TOTP or recovery code",
        )
        .into_response(),
        LoginError::RateLimited(d) => {
            // once per account and lockout window, not for every refused attempt; when only
            // the client's address is locked, once per address: a locked client that goes on
            // with other names must not send a notice for each of them. Nothing for a login
            // refused only because others are being checked (no lock)
            let window = d.max(LOCKOUT_NOTICE);
            let from = format!("auth:lockout:from:{}", rynas_auth::ratelimit::ip_key(ip));
            if st.auth.user_locked(&req.username)
                || (st.auth.ip_locked(ip) && st.notifier.first_within(from, window))
            {
                st.notifier.emit_once(
                    rynas_notify::checks::auth_lockout(&req.username, &ip.to_string(), d.as_secs()),
                    window,
                );
            }
            rate_limited(d)
        }
        LoginError::Unavailable(e) => {
            tracing::error!("login unavailable: {e}");
            Error::new(
                StatusCode::SERVICE_UNAVAILABLE,
                error_codes::AUTH_UNAVAILABLE,
                "authentication service unavailable",
            )
            .into_response()
        }
    }
}

pub async fn session(
    State(st): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Session>, Error> {
    let touch = renews_idle("/auth/session", &headers);
    let s = session_token(&headers)
        .and_then(|t| st.auth.sessions().get(t, touch))
        .ok_or_else(unauthenticated)?;
    Ok(Json(session_answer(&st, &s).await))
}

/// The public view of a session with the interface's optional sections (the shell draws its
/// navigation from this answer: no entry appears a moment later). Asking rynasd costs at most
/// [`crate::rynasd_client::SECTIONS_DEADLINE`]; unknown sections are left out.
async fn session_answer(st: &AppState, s: &SessionData) -> Session {
    let mut a = st.auth.sessions().to_api(s);
    a.sections = st.rynasd.ui_sections(&s.user.username).await;
    // the plugins with an interface are known here, not in rynasd
    let plugins = st.plugins.clone();
    let list = tokio::task::spawn_blocking(move || plugins.list()).await.ok();
    let with_ui = |id: &str| list.as_ref().is_some_and(|l| l.plugins.iter().any(|p| p.id == id && p.ui.is_some()));
    let present = [
        (rynas_api_types::photos::PLUGIN_ID, rynas_api_types::sections::PHOTOS),
        (rynas_api_types::surveillance::PLUGIN_ID, rynas_api_types::sections::SURVEILLANCE),
    ];
    if let Some(s) = a.sections.as_mut() {
        s.extend(present.iter().filter(|(id, _)| with_ui(id)).map(|(_, section)| section.to_string()));
    }
    a
}

pub async fn logout(
    State(st): State<AppState>,
    Extension(CurrentSession(s)): Extension<CurrentSession>,
    tls: Option<Extension<crate::tls::Https>>,
    headers: HeaderMap,
) -> Response {
    st.auth.logout(&s.id);
    let mut r = StatusCode::NO_CONTENT.into_response();
    r.headers_mut().insert(
        header::SET_COOKIE,
        cookie("", 0, is_https(&st, &headers, tls.is_some())),
    );
    r
}

fn totp_error(e: TotpOpError) -> Response {
    let (status, code, msg) = match e {
        TotpOpError::RateLimited(d) => return rate_limited(d),
        TotpOpError::NoBackend => (
            StatusCode::SERVICE_UNAVAILABLE,
            error_codes::AUTH_UNAVAILABLE,
            "no authentication backend for this session".to_string(),
        ),
        TotpOpError::Totp(t) => {
            let msg = t.to_string();
            match t {
                TotpError::AlreadyEnabled => {
                    (StatusCode::CONFLICT, error_codes::TOTP_ALREADY_ENABLED, msg)
                }
                TotpError::NotEnrolled => {
                    (StatusCode::CONFLICT, error_codes::TOTP_NOT_ENROLLED, msg)
                }
                TotpError::InvalidCode => (StatusCode::BAD_REQUEST, error_codes::INVALID_TOTP, msg),
                TotpError::InvalidUser => (StatusCode::BAD_REQUEST, error_codes::BAD_REQUEST, msg),
                TotpError::Unavailable(m) => {
                    tracing::error!("TOTP backend: {m}");
                    (
                        StatusCode::SERVICE_UNAVAILABLE,
                        error_codes::AUTH_UNAVAILABLE,
                        "TOTP storage unavailable".to_string(),
                    )
                }
            }
        }
    };
    Error::new(status, code, msg).into_response()
}

pub async fn totp_enroll(
    State(st): State<AppState>,
    Extension(CurrentSession(s)): Extension<CurrentSession>,
) -> Response {
    match st.auth.totp_enroll(&s).await {
        Ok(e) => Json::<TotpEnrollment>(e).into_response(),
        Err(e) => totp_error(e),
    }
}

pub async fn totp_confirm(
    State(st): State<AppState>,
    client: Option<Extension<Client>>,
    Extension(CurrentSession(s)): Extension<CurrentSession>,
    body: Result<Json<TotpCode>, JsonRejection>,
) -> Response {
    let Json(req) = match body {
        Ok(b) => b,
        Err(e) => return bad_json(e).into_response(),
    };
    match st.auth.totp_confirm(client_ip(client), &s, &req.code).await {
        Ok(recovery_codes) => Json(TotpConfirmed { recovery_codes }).into_response(),
        Err(e) => totp_error(e),
    }
}

pub async fn totp_disable(
    State(st): State<AppState>,
    client: Option<Extension<Client>>,
    Extension(CurrentSession(s)): Extension<CurrentSession>,
    body: Result<Json<TotpCode>, JsonRejection>,
) -> Response {
    let Json(req) = match body {
        Ok(b) => b,
        Err(e) => return bad_json(e).into_response(),
    };
    match st.auth.totp_disable(client_ip(client), &s, &req.code).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => totp_error(e),
    }
}

fn browser_views(days: u32, list: &[rynas_auth::trusted::TrustedRecord], current: Option<&str>) -> Vec<TrustedBrowser> {
    let current = current.and_then(rynas_auth::trusted::token_id);
    list.iter().map(|r| r.view(days, current == Some(r.id.as_str()))).collect()
}

/// `id` of a remembered browser as it appears in a path: the shape of a token id.
fn browser_id(id: &str) -> Result<&str, Error> {
    let ok = id.len() == 16 && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    if ok { Ok(id) } else { Err(Error::not_found("no such trusted browser")) }
}

/// `GET /api/v1/auth/trusted-browsers`: the signed-in user's remembered browsers, this one
/// marked.
pub async fn trusted_browsers(
    State(st): State<AppState>,
    Extension(CurrentSession(s)): Extension<CurrentSession>,
    headers: HeaderMap,
) -> Response {
    match st.auth.trusted_browsers(&s.user.realm, &s.user.username).await {
        Ok((days, list)) => Json(TrustedBrowsers {
            remember_days: days,
            browsers: browser_views(days, &list, trust_token(&headers)),
        })
        .into_response(),
        Err(e) => totp_error(e),
    }
}

fn audit_revoked(by: &SessionData, user: &str, what: &str, n: usize) {
    tracing::info!(
        target: "rynas::audit",
        "trusted browsers: {} revoked {what} of {} ({n} forgotten)",
        log_name(&by.user.username),
        log_name(user)
    );
}

/// `DELETE /api/v1/auth/trusted-browsers/{id}`: forget one of the user's own browsers.
pub async fn trusted_browser_revoke(
    State(st): State<AppState>,
    Extension(CurrentSession(s)): Extension<CurrentSession>,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> Response {
    let id = match browser_id(&id) {
        Ok(id) => id,
        Err(e) => return e.into_response(),
    };
    match st.auth.revoke_trusted(&s.user.realm, &s.user.username, Some(id)).await {
        Ok(0) => Error::not_found("no such trusted browser").into_response(),
        Ok(n) => {
            audit_revoked(&s, &s.user.username, &format!("browser {id}"), n);
            Json(TrustRevoked { revoked: n as u32 }).into_response()
        }
        Err(e) => totp_error(e),
    }
}

/// `POST /api/v1/auth/trusted-browsers/revoke-all`: forget all of the user's own browsers.
pub async fn trusted_browsers_revoke_all(
    State(st): State<AppState>,
    Extension(CurrentSession(s)): Extension<CurrentSession>,
) -> Response {
    match st.auth.revoke_trusted(&s.user.realm, &s.user.username, None).await {
        Ok(n) => {
            audit_revoked(&s, &s.user.username, "all browsers", n);
            Json(TrustRevoked { revoked: n as u32 }).into_response()
        }
        Err(e) => totp_error(e),
    }
}

/// The user name of an administrator's request, checked.
fn named_user(name: &str) -> Result<&str, Error> {
    if rynas_auth::valid_username(name) { Ok(name) } else { Err(Error::not_found("no such user")) }
}

/// `GET /api/v1/users/{name}/trusted-browsers` (administrators): the browsers that user
/// remembered, in every realm of that name.
pub async fn user_trusted_browsers(
    State(st): State<AppState>,
    axum::extract::Path(name): axum::extract::Path<String>,
) -> Response {
    let user = match named_user(&name) {
        Ok(u) => u,
        Err(e) => return e.into_response(),
    };
    let mut out = TrustedBrowsers::default();
    for realm in st.auth.realms() {
        match st.auth.trusted_browsers(&realm, user).await {
            Ok((days, list)) => {
                out.remember_days = days;
                out.browsers.extend(browser_views(days, &list, None));
            }
            Err(e) => return totp_error(e),
        }
    }
    out.browsers.sort_by_key(|b| std::cmp::Reverse(b.last_used_ms));
    Json(out).into_response()
}

/// `DELETE /api/v1/users/{name}/trusted-browsers/{id}` (administrators).
pub async fn user_trusted_browser_revoke(
    State(st): State<AppState>,
    Extension(CurrentSession(s)): Extension<CurrentSession>,
    axum::extract::Path((name, id)): axum::extract::Path<(String, String)>,
) -> Response {
    let (user, id) = match (named_user(&name), browser_id(&id)) {
        (Ok(u), Ok(i)) => (u, i),
        (Err(e), _) | (_, Err(e)) => return e.into_response(),
    };
    let mut n = 0;
    for realm in st.auth.realms() {
        match st.auth.revoke_trusted(&realm, user, Some(id)).await {
            Ok(k) => n += k,
            Err(e) => return totp_error(e),
        }
    }
    if n == 0 {
        return Error::not_found("no such trusted browser").into_response();
    }
    audit_revoked(&s, user, &format!("browser {id}"), n);
    Json(TrustRevoked { revoked: n as u32 }).into_response()
}

/// `POST /api/v1/users/{name}/trusted-browsers/revoke-all` (administrators).
pub async fn user_trusted_browsers_revoke_all(
    State(st): State<AppState>,
    Extension(CurrentSession(s)): Extension<CurrentSession>,
    axum::extract::Path(name): axum::extract::Path<String>,
) -> Response {
    let user = match named_user(&name) {
        Ok(u) => u,
        Err(e) => return e.into_response(),
    };
    let mut n = 0;
    for realm in st.auth.realms() {
        match st.auth.revoke_trusted(&realm, user, None).await {
            Ok(k) => n += k,
            Err(e) => return totp_error(e),
        }
    }
    audit_revoked(&s, user, "all browsers", n);
    Json(TrustRevoked { revoked: n as u32 }).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::Router;
    use axum::body::Body;
    use axum::routing::any;
    use rynas_api_types::UserInfo;
    use tower::ServiceExt;

    async fn status(with_session: bool, method: Method, path: &str) -> StatusCode {
        let app = Router::new()
            .route("/{*p}", any(|| async { StatusCode::OK }))
            .route_layer(axum::middleware::from_fn(require_admin));
        let mut req = Request::builder()
            .method(method)
            .uri(path)
            .body(Body::empty())
            .unwrap();
        if with_session {
            req.extensions_mut().insert(CurrentSession(SessionData {
                id: [0; 32],
                user: UserInfo {
                    username: "alice".into(),
                    realm: "pam".into(),
                    role: Role::Admin,
                },
                csrf_token: String::new(),
                totp_enabled: false,
                created_ms: 0,
                last_seen_ms: 0,
                auth_ms: 0,
                device: None,
                created_mono_ms: 0,
                seen_mono_ms: 0,
            }));
        }
        app.oneshot(req).await.unwrap().status()
    }

    #[test]
    fn sessions_end_with_the_account_or_its_role() {
        let auth = rynas_auth::AuthService::new(Vec::new(), rynas_auth::AuthConfig::default());
        let open = |name: &str, realm: &str| {
            let u = UserInfo { username: name.into(), realm: realm.into(), role: Role::Admin };
            auth.sessions().create(u, false).0
        };
        let live = |t: &str| auth.sessions().get(t, false).is_some();
        let (alice, bob, other) = (open("alice", "pam"), open("bob", "pam"), open("alice", "rynas"));
        let groups = |g: &str| AccountState { closed: false, groups: Some(vec![g.into()]) };
        // still an administrator, or a check that failed: nothing changes
        apply_account(&auth, "alice", groups("rynas-admin"));
        apply_account(&auth, "alice", AccountState::default());
        assert!(live(&alice));
        apply_account(&auth, "alice", groups("users"));
        assert!(!live(&alice), "no longer an administrator");
        assert!(live(&other), "the same name in another realm is another account");
        assert!(live(&bob));
        apply_account(&auth, "bob", AccountState { closed: true, groups: None });
        assert!(!live(&bob));
    }

    #[tokio::test]
    async fn changes_need_an_administrator() {
        for m in [Method::POST, Method::PUT, Method::DELETE, Method::PATCH] {
            assert_eq!(status(true, m.clone(), "/users").await, StatusCode::OK);
            assert_eq!(status(false, m, "/users").await, StatusCode::FORBIDDEN);
        }
        // plain reads pass the guard (the session middleware already ran)
        assert_eq!(status(false, Method::GET, "/users").await, StatusCode::OK);
        assert_eq!(status(false, Method::HEAD, "/system").await, StatusCode::OK);
        // key material is read by administrators only
        let header = "/storage/volumes/vol1/luks-header";
        assert_eq!(
            status(false, Method::GET, header).await,
            StatusCode::FORBIDDEN
        );
        assert_eq!(status(true, Method::GET, header).await, StatusCode::OK);
        // replication reads hand out the NAS' key and remote hosts
        for p in ["/snapshots/replication", "/api/v1/snapshots/replication/ssh-key"] {
            assert_eq!(status(false, Method::GET, p).await, StatusCode::FORBIDDEN);
            assert_eq!(status(true, Method::GET, p).await, StatusCode::OK);
        }
        // issue #114: only administrators bind a USB drive to a job, or even list the
        // drives and the folders on them
        for p in ["/api/v1/backup/restic/removable", "/api/v1/backup/restic/removable/sdc1/folders"] {
            assert_eq!(status(false, Method::GET, p).await, StatusCode::FORBIDDEN);
            assert_eq!(status(true, Method::GET, p).await, StatusCode::OK);
        }
        for m in [Method::POST, Method::PUT] {
            assert_eq!(status(false, m.clone(), "/api/v1/backup/restic/jobs/usb").await, StatusCode::FORBIDDEN);
        }
        assert!(is_admin(Role::Admin));
    }

    #[test]
    fn the_device_refusal_list_matches_method_and_prefix() {
        // a device acts as its user, but never shows an encrypted folder's recovery key; all a
        // bare-metal PC restore needs stays allowed
        let prod = |m: Method, p: &str| refused_to_devices(rynas_api_types::devices::NOT_FOR_DEVICES, &m, p);
        assert!(prod(Method::POST, "/api/v1/crypt/folders/vol1/secret/reveal-recovery-key"));
        assert!(prod(Method::POST, "/crypt/folders/vol1/secret/recovery-key"));
        assert!(!prod(Method::POST, "/crypt/folders/vol1/secret/recovery-key-saved"));
        // nor a backup repository's password, nor the settings with their secrets
        assert!(prod(Method::POST, "/api/v1/backup/restic/jobs/docs/recovery-kit"));
        assert!(prod(Method::POST, "/api/v1/pcbackup/groups/home/recovery-kit"));
        assert!(!prod(Method::POST, "/api/v1/pcbackup/groups/home/maintenance"));
        assert!(prod(Method::POST, "/api/v1/backup/restic/jobs/docs/keys/rotate"));
        assert!(prod(Method::POST, "/api/v1/backup/config/export"));
        assert!(!prod(Method::GET, "/api/v1/backup/restic/jobs/docs/keys"));
        assert!(!prod(Method::POST, "/api/v1/backup/restic/jobs/docs/run"));
        assert!(!prod(Method::POST, "/crypt/folders"));
        assert!(!prod(Method::POST, "/api/v1/pcbackup/devices/laptop/restore-code"));
        assert!(!prod(Method::GET, "/pcbackup/devices/laptop/browse"));
        // the approval of a restore from a phone: the list, the PCs, the decision
        assert!(!prod(Method::GET, "/api/v1/pcbackup/restore-requests"));
        assert!(!prod(Method::GET, "/api/v1/pcbackup/devices"));
        assert!(!prod(Method::POST, "/api/v1/pcbackup/restore-requests/0123456789abcdef/approve"));
        assert!(!prod(Method::POST, "/api/v1/pcbackup/restore-requests/0123456789abcdef/deny"));
        // nor an encrypted volume's one-time recovery key or its LUKS header backup
        assert!(prod(Method::POST, "/storage/volumes/vol1/reveal-recovery-key"));
        assert!(prod(Method::POST, "/api/v1/storage/volumes/vol1/reveal-recovery-key"));
        assert!(prod(Method::POST, "/storage/volumes/vol1/new-recovery-key"));
        assert!(prod(Method::GET, "/api/v1/storage/volumes/vol1/luks-header"));
        assert!(!prod(Method::GET, "/storage/volumes/vol1/settings"));
        assert!(!prod(Method::POST, "/storage/volumes/vol1/unlock"));
        let list = [("*", "/updates"), ("POST", "/system/power")];
        let r = |m: Method, p: &str| refused_to_devices(&list, &m, p);
        assert!(r(Method::GET, "/updates"));
        assert!(r(Method::POST, "/api/v1/updates/apply"));
        assert!(!r(Method::GET, "/updatesx"));
        assert!(r(Method::POST, "/system/power"));
        assert!(r(Method::POST, "/system/power/cancel"));
        assert!(!r(Method::GET, "/system/power"));
        assert!(!refused_to_devices(rynas_api_types::devices::NOT_FOR_DEVICES, &Method::POST, "/system/power"));
    }

    #[test]
    fn power_actions_from_requests() {
        let body = br#"{"action":"shutdown","delay_min":1}"#;
        assert_eq!(power_action(&Method::POST, "/system/power", body), Some("shutdown"));
        assert_eq!(power_action(&Method::POST, "/api/v1/system/power/cancel", b""), Some("cancel"));
        assert_eq!(power_action(&Method::GET, "/system/power", body), None);
        assert_eq!(power_action(&Method::POST, "/system/power", b"{}"), None);
        let mut h = HeaderMap::new();
        h.insert(header::AUTHORIZATION, HeaderValue::from_static("Bearer abc"));
        assert_eq!(bearer_token(&h), Some("abc"));
        h.insert(header::AUTHORIZATION, HeaderValue::from_static("Basic abc"));
        assert_eq!(bearer_token(&h), None);
    }

    #[test]
    fn event_streams_do_not_keep_a_session_alive() {
        let none = HeaderMap::new();
        for p in ["/api/v1/events", "/api/v1/metrics/stream", "/api/v1/tasks/stream", "/api/v1/scheduler/tasks/backup/live"] {
            assert!(!renews_idle(p, &none), "{p}");
        }
        for p in ["/api/v1/scheduler/tasks/backup/history", "/api/v1/scheduler/tasks", "/api/v1/system"] {
            assert!(renews_idle(p, &none), "{p}");
        }
        let mut bg = HeaderMap::new();
        bg.insert(BACKGROUND_HEADER, HeaderValue::from_static("1"));
        assert!(!renews_idle("/api/v1/system", &bg));
    }
}
