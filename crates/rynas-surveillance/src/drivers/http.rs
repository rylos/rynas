//! The HTTP client every camera driver shares: one `reqwest` client (keep-alive with at most
//! one idle connection per camera, closed after [`POOL_IDLE`]; native TLS),
//! HTTP Digest (MD5 and SHA-256, `qop=auth`, RFC 7616) preferred over Basic, certificate
//! pinning on first use, the login back-off of §4.1, and the one place where URLs and texts
//! lose their credentials ([`redact_url`], [`redact`]).
//!
//! **Owner: work package C** (ISAPI). B (ONVIF) and D (Foscam) call it and do not edit it; a
//! need of theirs goes to C.
//!
//! - [`HttpClient::send`] reads a whole answer (connect 5 s, answer 10 s;
//!   [`HttpClient::send_with_timeout`] for long polls); [`HttpClient::stream`] hands back the
//!   open response of a long-lived body (only the headers are timed).
//! - [`AuthMode::Challenge`]: the first request goes without credentials (or with a Digest
//!   answer to the camera's last `qop=auth` challenge, nonce count incremented); on 401 Digest
//!   (SHA-256 preferred, `stale=true` retried once), Basic only when the camera offers no
//!   usable Digest. A refused login backs off per camera and per [`LoginUse`] (the web API's
//!   Digest/Basic, ONVIF's WS-UsernameToken, Foscam's CGI query: an account refused by one
//!   service is not locked out of the others; 1 s, 2 s, then [`DriverError::LockedOut`] after
//!   [`LOGIN_ATTEMPTS`] refusals with one try per [`LOCKED_RETRY`]; new credentials start
//!   over): while backing off the camera is not asked at all. Inside [`in_probe`] (a probe
//!   trying every protocol with the same credentials) each (camera, use) counts one refusal at
//!   most, so a probe alone never burns the attempts. [`HttpClient::login_refused`] /
//!   [`HttpClient::login_accepted`] let drivers whose refusals are not HTTP 401 (Foscam
//!   `<result>-2`, ONVIF SOAP faults) share it.
//! - HTTPS: any certificate is accepted at the TLS layer (cameras ship self-signed, often
//!   expired certificates; native TLS has no custom verifier) and checked against
//!   [`CameraTarget::tls_pin`] (SHA-256 of the DER certificate, hex). On a pinned camera no
//!   credential (an `Authorization`, a [`AuthMode::InQuery`] URL, a [`AuthMode::InBody`] body)
//!   leaves before the certificate of the very connection that carries it was checked: such
//!   requests go through a [`Pinned`] client of their own that can open **one** connection
//!   (its resolver answers once, then fails, and IP literals are reached through it too), opened
//!   by an unauthenticated `HEAD /` whose certificate is checked first. The connection is kept
//!   and reused; when the camera closes it, the next request cannot silently open an unchecked
//!   one: it fails, and a new checked connection is opened (once per request). A camera that
//!   closes every connection after one answer cannot be asked with credentials over pinned
//!   HTTPS (the error says the checked connection closed). Without a pin the certificate seen
//!   is reported in [`HttpAnswer::tls_pin`] for the caller to store (pinning on first use: the
//!   first connection is trusted, as Home Assistant's camera integrations do with
//!   `verify_ssl=False`, e.g. homeassistant/components/hikvision and onvif's
//!   `onvif-zeep-async`, which do not pin at all). Every answer is still checked against the
//!   pin. Redirects are never followed (they could carry the credentials elsewhere).
//! - Errors never hold a password or a URL with credentials ([`transport_error`]).

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use reqwest::Method;
use reqwest::header::{AUTHORIZATION, CONTENT_TYPE, HeaderMap, HeaderValue, WWW_AUTHENTICATE};
use zeroize::Zeroizing;

use super::{CameraTarget, Credentials, DriverError};

/// TCP (and TLS) connection set-up.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// A whole answer of [`HttpClient::send`]; the headers of [`HttpClient::stream`].
pub const ANSWER_TIMEOUT: Duration = Duration::from_secs(10);
/// Refused logins before [`DriverError::LockedOut`] (§4.1). Kept below the cameras' own
/// lock-out (an account shared with Home Assistant must never be locked): pyHik stops at 2
/// refusals of the event stream and then tries every 30 min (pyhik/constants.py
/// `STREAM_AUTH_FAILURES`, `STREAM_AUTH_RETRY_INTERVAL`: "one attempt per interval does not
/// keep it locked").
pub const LOGIN_ATTEMPTS: u32 = 3;
/// Once locked out, one login is tried per this interval (pyHik's `STREAM_AUTH_RETRY_INTERVAL`).
pub const LOCKED_RETRY: Duration = Duration::from_secs(30 * 60);
/// How long an idle keep-alive connection to a camera stays open (see [`builder`]).
pub const POOL_IDLE: Duration = Duration::from_secs(4);
/// Largest answer [`HttpClient::send`] reads (snapshots are well below).
pub const BODY_MAX: usize = 16 * 1024 * 1024;

/// How a request authenticates.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AuthMode {
    /// No credentials (pre-auth calls: ONVIF `GetSystemDateAndTime`, WS-Discovery follow-ups).
    None,
    /// Digest when challenged, Basic as the fallback (§4.1).
    #[default]
    Challenge,
    /// The credentials are already in the URL's query (Foscam `usr`/`pwd`): only the logging
    /// changes.
    InQuery,
    /// The body carries them (ONVIF WS-Security header): no HTTP authentication.
    InBody,
}

/// One request; `url` is built by the driver from [`CameraTarget`] (typed host and port).
#[derive(Debug, Clone)]
pub struct HttpRequest {
    pub method: Method,
    pub url: String,
    pub content_type: Option<&'static str>,
    pub body: Option<Vec<u8>>,
    pub auth: AuthMode,
}

impl HttpRequest {
    pub fn get(url: String, auth: AuthMode) -> Self {
        Self { method: Method::GET, url, content_type: None, body: None, auth }
    }

    /// A SOAP 1.2 post (ONVIF).
    pub fn soap(url: String, envelope: String) -> Self {
        Self { method: Method::POST, url, content_type: Some("application/soap+xml; charset=utf-8"), body: Some(envelope.into_bytes()), auth: AuthMode::InBody }
    }
}

/// A complete answer.
#[derive(Debug, Clone, Default)]
pub struct HttpAnswer {
    pub status: u16,
    pub headers: HeaderMap,
    pub body: Vec<u8>,
    /// SHA-256 (hex) of the HTTPS certificate seen, when HTTPS.
    pub tls_pin: Option<String>,
}

impl HttpAnswer {
    /// The `Date` header (a clock-offset estimate when ONVIF is missing).
    pub fn date(&self) -> Option<&str> {
        self.headers.get(reqwest::header::DATE).and_then(|v| v.to_str().ok())
    }
}

/// The shared client (cheap to clone: clones share the connection pool and the Digest state).
#[derive(Debug, Clone)]
pub struct HttpClient {
    pub client: reqwest::Client,
    /// The last Digest challenge per camera (answered again without a round trip).
    digest: Arc<Mutex<HashMap<String, CachedDigest>>>,
    /// The checked connection per pinned camera (key: camera and pin).
    pinned: Arc<Mutex<HashMap<String, Pinned>>>,
}

/// Which login of a camera a refusal counts against (§4.1 back-off): the web API's HTTP
/// Digest/Basic (ISAPI, ONVIF snapshot URIs and ONVIF services that want HTTP Digest), ONVIF's
/// WS-UsernameToken, Foscam's CGI query. Some cameras keep separate accounts per service (ONVIF
/// users apart from web users on Hikvision and Foscam: Home Assistant's foscam and onvif
/// integrations ask for them apart, homeassistant/components/onvif/config_flow.py), so one
/// service refusing must not lock the others out.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LoginUse {
    Http,
    OnvifToken,
    FoscamCgi,
}

#[derive(Debug)]
struct CachedDigest {
    challenge: DigestChallenge,
    nc: u32,
}

impl HttpClient {
    /// The client with rynas' defaults: connect timeout, certificates checked by pin (see the
    /// module doc), no redirects.
    pub fn new() -> Result<Self, DriverError> {
        let client = builder().build().map_err(|e| DriverError::Protocol(format!("HTTP client: {e}")))?;
        Ok(Self { client, digest: Arc::new(Mutex::new(HashMap::new())), pinned: Arc::new(Mutex::new(HashMap::new())) })
    }

    /// A client that opens a connection per request and closes it after the answer
    /// (`Connection: close`, nothing kept idle), for the Foscam poller: old Foscam firmware
    /// (lighttpd 1.4.31 in front of the CGI, very few connection slots) stalls now and then on
    /// a connection kept alive across 1 s polls. The mature integrations poll it this way:
    /// Home Assistant's foscam library (`urlopen` per command, which sends
    /// `Connection: close`) and openHAB's ipcamera binding (a new channel per `getDevState`,
    /// closed after the answer). Requests with credentials to a pinned HTTPS camera still go
    /// over its one checked connection ([`Pinned`]).
    pub fn per_request() -> Result<Self, DriverError> {
        let mut headers = HeaderMap::new();
        headers.insert(reqwest::header::CONNECTION, HeaderValue::from_static("close"));
        let client = builder().pool_max_idle_per_host(0).default_headers(headers).build().map_err(|e| DriverError::Protocol(format!("HTTP client: {e}")))?;
        Ok(Self { client, digest: Arc::new(Mutex::new(HashMap::new())), pinned: Arc::new(Mutex::new(HashMap::new())) })
    }

    /// Sends `req` with `target`'s credentials as `req.auth` says, reading the whole body
    /// (answer timeout [`ANSWER_TIMEOUT`]). Any status but a refused login is an answer: the
    /// driver reads it.
    pub async fn send(&self, target: &CameraTarget, req: HttpRequest) -> Result<HttpAnswer, DriverError> {
        self.send_with_timeout(target, req, ANSWER_TIMEOUT).await
    }

    /// [`HttpClient::send`] with another answer timeout (ONVIF `PullMessages` long polls).
    pub async fn send_with_timeout(&self, target: &CameraTarget, req: HttpRequest, timeout: Duration) -> Result<HttpAnswer, DriverError> {
        let creds = target.credentials.as_ref();
        let exchange = async {
            let (resp, tls_pin) = self.exchange(target, &req).await?;
            let status = resp.status().as_u16();
            let headers = resp.headers().clone();
            let body = read_body(resp, BODY_MAX, creds).await?;
            Ok(HttpAnswer { status, headers, body, tls_pin })
        };
        tokio::time::timeout(timeout, exchange).await.map_err(|_| DriverError::Timeout)?
    }

    /// Like [`HttpClient::send`] but hands back the open response for a long-lived body (ISAPI
    /// `alertStream`, multipart): the caller reads chunks (`Response::chunk`, mapping errors
    /// with [`transport_error`]) until it stops, with its own watchdog. Only the answer's
    /// headers are timed ([`ANSWER_TIMEOUT`]). The status is the caller's to check.
    pub async fn stream(&self, target: &CameraTarget, req: HttpRequest) -> Result<reqwest::Response, DriverError> {
        let (resp, _) = tokio::time::timeout(ANSWER_TIMEOUT, self.exchange(target, &req)).await.map_err(|_| DriverError::Timeout)??;
        Ok(resp)
    }

    /// Whether a login of `what` may be tried now: `Err(LockedOut)` after [`LOGIN_ATTEMPTS`]
    /// refusals, `Err(BadCredentials)` while backing off (the camera is not asked). Always `Ok`
    /// without credentials.
    pub fn login_gate(&self, target: &CameraTarget, what: LoginUse) -> Result<(), DriverError> {
        match &target.credentials {
            Some(c) => with_login(&login_key(target, what), c, |s| s.gate(Instant::now())),
            None => Ok(()),
        }
    }

    /// Records a refused login of `what` (for drivers whose refusal is not an HTTP 401) and
    /// returns the error to report: [`DriverError::BadCredentials`], or
    /// [`DriverError::LockedOut`] at the last attempt. Inside [`in_probe`] only the first
    /// refusal per (camera, use) counts.
    pub fn login_refused(&self, target: &CameraTarget, what: LoginUse) -> DriverError {
        let Some(c) = &target.credentials else { return DriverError::NoCredentials };
        let key = login_key(target, what);
        let counts = PROBE_REFUSALS.try_with(|seen| seen.lock().unwrap_or_else(|e| e.into_inner()).insert(key.clone())).unwrap_or(true);
        with_login(&key, c, |s| if counts { s.refused(Instant::now()) } else { s.error() })
    }

    /// Records an accepted login of `what`: its back-off starts over.
    pub fn login_accepted(&self, target: &CameraTarget, what: LoginUse) {
        if let Some(c) = &target.credentials {
            with_login(&login_key(target, what), c, |s| *s = LoginState { fingerprint: s.fingerprint, ..LoginState::default() });
        }
    }

    /// The challenge/response: returns the final response (body unread) and the certificate
    /// pin seen.
    async fn exchange(&self, target: &CameraTarget, req: &HttpRequest) -> Result<(reqwest::Response, Option<String>), DriverError> {
        let creds = target.credentials.as_ref();
        let url = reqwest::Url::parse(&req.url).map_err(|_| DriverError::Protocol(format!("not a URL: {}", redact(&redact_url(&req.url), creds))))?;
        let challenge = req.auth == AuthMode::Challenge;
        let key = camera_key(target);
        let uri = match url.query() {
            Some(q) => format!("{}?{q}", url.path()),
            None => url.path().to_string(),
        };
        let method = req.method.as_str().to_string();
        let mut authz = None;
        if let (true, Some(c)) = (challenge, creds) {
            self.login_gate(target, LoginUse::Http)?;
            authz = self.next_digest(&key, None, &method, &uri, c);
        }
        let mut preemptive = authz.is_some();
        let mut sent = authz.is_some();
        let mut stale_retried = false;
        loop {
            let resp = self.send_one(target, req, &url, authz.as_ref().map(|a| a.as_str()), creds).await?;
            let pin = check_pin(target, seen_pin(&resp))?;
            if !challenge || resp.status() != reqwest::StatusCode::UNAUTHORIZED {
                if challenge && sent {
                    self.login_accepted(target, LoginUse::Http);
                }
                return Ok((resp, pin));
            }
            let offered: Vec<String> = resp.headers().get_all(WWW_AUTHENTICATE).iter().filter_map(|v| v.to_str().ok()).map(str::to_string).collect();
            drain(resp).await;
            let Some(c) = creds else { return Err(DriverError::NoCredentials) };
            let digest = pick_digest(&offered);
            if sent && !preemptive {
                if digest.as_ref().is_some_and(|d| d.stale) && !stale_retried {
                    stale_retried = true;
                } else {
                    self.forget_digest(&key);
                    return Err(self.login_refused(target, LoginUse::Http));
                }
            }
            // a refused answer to the cached challenge is not a refusal yet: answer the fresh one
            preemptive = false;
            authz = match digest {
                Some(d) => self.next_digest(&key, Some(d), &method, &uri, c),
                None if offered.iter().any(|h| scheme_of(h).eq_ignore_ascii_case("basic")) => Some(Zeroizing::new(basic(c))),
                None => None,
            };
            if authz.is_none() {
                return Err(DriverError::Unsupported("the camera's HTTP authentication scheme".into()));
            }
            sent = true;
        }
    }

    /// One request on the wire. On a pinned HTTPS camera a request that carries credentials (an
    /// `Authorization`, a query or a body with them) goes only over the camera's [`Pinned`]
    /// connection, whose certificate was checked before (see the module doc).
    async fn send_one(&self, target: &CameraTarget, req: &HttpRequest, url: &reqwest::Url, authz: Option<&str>, creds: Option<&Credentials>) -> Result<reqwest::Response, DriverError> {
        let carries = authz.is_some() || (creds.is_some() && matches!(req.auth, AuthMode::InQuery | AuthMode::InBody));
        let Some(pin) = target.tls_pin.as_deref().filter(|_| carries && url.scheme() == "https") else {
            return request(&self.client, req, url.clone(), None, authz)?.send().await.map_err(|e| transport_error(e, creds));
        };
        let key = format!("{}|{}", camera_key(target), pin.trim().to_ascii_lowercase());
        let mut reopened = false;
        loop {
            let session = self.pinned_session(&key, target, url, creds).await?;
            match request(&session.client, req, session.url(url)?, Some(&session.host), authz)?.send().await {
                Ok(r) => return Ok(r),
                Err(e) => {
                    self.pinned.lock().unwrap_or_else(|e| e.into_inner()).remove(&key);
                    // the checked connection closed: open (and check) another one, once
                    if spent(&e) && !reopened {
                        reopened = true;
                        continue;
                    }
                    return Err(transport_error(e, creds));
                }
            }
        }
    }

    /// The checked connection of a pinned camera, opened (and its certificate checked) when
    /// there is none.
    async fn pinned_session(&self, key: &str, target: &CameraTarget, url: &reqwest::Url, creds: Option<&Credentials>) -> Result<Pinned, DriverError> {
        if let Some(s) = self.pinned.lock().unwrap_or_else(|e| e.into_inner()).get(key) {
            return Ok(s.clone());
        }
        let s = Pinned::open(target, url, creds).await?;
        self.pinned.lock().unwrap_or_else(|e| e.into_inner()).insert(key.to_string(), s.clone());
        Ok(s)
    }

    /// The next Digest `Authorization` for `key`: with `fresh` the camera's new challenge (nonce
    /// count from 1), else the cached one when it allows `qop=auth` reuse.
    fn next_digest(&self, key: &str, fresh: Option<DigestChallenge>, method: &str, uri: &str, creds: &Credentials) -> Option<Zeroizing<String>> {
        let mut map = self.digest.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(d) = fresh {
            map.insert(key.to_string(), CachedDigest { challenge: d, nc: 0 });
        } else if !map.get(key).is_some_and(|d| d.challenge.qop_auth) {
            return None;
        }
        let entry = map.get_mut(key)?;
        entry.nc = entry.nc.wrapping_add(1);
        let cnonce = cnonce()?;
        entry.challenge.authorization(method, uri, creds, entry.nc, &cnonce).map(Zeroizing::new)
    }

    fn forget_digest(&self, key: &str) {
        self.digest.lock().unwrap_or_else(|e| e.into_inner()).remove(key);
    }
}

/// One camera for the back-off and the Digest cache: the typed host and ports (a camera
/// probed before it is saved is the same camera afterwards).
fn camera_key(t: &CameraTarget) -> String {
    let a = &t.address;
    format!("{}|{}|{}", a.host.to_ascii_lowercase(), a.http_port, a.https_port.unwrap_or(0))
}

/// The back-off's key: the camera and the login used.
fn login_key(t: &CameraTarget, what: LoginUse) -> String {
    format!("{}|{what:?}", camera_key(t))
}

tokio::task_local! {
    /// The (camera, use) keys already refused during the current [`in_probe`].
    static PROBE_REFUSALS: Mutex<std::collections::HashSet<String>>;
}

/// Runs a probe: inside it each (camera, [`LoginUse`]) counts one refused login at most, so a
/// probe trying every protocol (and, within one, every path) with the same wrong credentials
/// moves the back-off by one step per use, never to the lock-out by itself.
pub async fn in_probe<F: std::future::Future>(f: F) -> F::Output {
    PROBE_REFUSALS.scope(Mutex::new(std::collections::HashSet::new()), f).await
}

/// The client builder with rynas' defaults: connect timeout, certificates checked by pin (see
/// the module doc), no redirects.
fn builder() -> reqwest::ClientBuilder {
    reqwest::Client::builder()
        .connect_timeout(CONNECT_TIMEOUT)
        .tls_danger_accept_invalid_certs(true)
        .tls_danger_accept_invalid_hostnames(true)
        .tls_info(true)
        .redirect(reqwest::redirect::Policy::none())
        // at most one idle connection per camera, closed soon: old Foscam firmware serves very
        // few connections at once, and an idle one held by a snapshot or a check would leave
        // its 1 s poller waiting (Home Assistant's foscam library opens a connection per
        // request and closes it); below lighttpd's 5 s keep-alive idle default, so a reused
        // connection is not one the camera is closing
        .pool_max_idle_per_host(1)
        .pool_idle_timeout(POOL_IDLE)
        .user_agent(concat!("rynas-surveillance/", env!("CARGO_PKG_VERSION")))
}

/// `req` as a request of `client` to `url` (`host`: the `Host` header when the URL's host is
/// not the camera's, see [`Pinned`]).
fn request(client: &reqwest::Client, req: &HttpRequest, url: reqwest::Url, host: Option<&HeaderValue>, authz: Option<&str>) -> Result<reqwest::RequestBuilder, DriverError> {
    let mut b = client.request(req.method.clone(), url);
    if let Some(h) = host {
        b = b.header(reqwest::header::HOST, h.clone());
    }
    if let Some(ct) = req.content_type {
        b = b.header(CONTENT_TYPE, ct);
    }
    if let Some(body) = &req.body {
        b = b.body(body.clone());
    }
    if let Some(a) = authz {
        let mut v = HeaderValue::from_str(a).map_err(|_| DriverError::Protocol("the user name cannot go in an HTTP header".into()))?;
        v.set_sensitive(true);
        b = b.header(AUTHORIZATION, v);
    }
    Ok(b)
}

/// The name a [`Pinned`] client's URLs carry instead of the camera's host, so that every new
/// connection goes through its one-shot resolver (an IP literal would skip it). Never sent:
/// SNI is off and `Host` is the camera's.
const PINNED_HOST: &str = "camera.pinned.invalid";

/// A pinned camera's checked connection: a client of its own that can open one connection
/// only ([`OneShot`]), opened by an unauthenticated `HEAD /` whose certificate matched the pin.
/// Requests with credentials go over it; when it closes, the next request fails with
/// [`Spent`] instead of opening an unchecked connection (rustls' custom verifiers would do
/// this at the handshake, but rynas uses native TLS as rynasd does).
#[derive(Debug, Clone)]
struct Pinned {
    client: reqwest::Client,
    /// The camera's authority, as typed (`Host`).
    host: HeaderValue,
}

impl Pinned {
    async fn open(target: &CameraTarget, url: &reqwest::Url, creds: Option<&Credentials>) -> Result<Self, DriverError> {
        let host = url.host_str().ok_or_else(|| DriverError::Protocol("a camera URL without host".into()))?;
        let port = url.port_or_known_default().unwrap_or(443);
        let bare = host.trim_start_matches('[').trim_end_matches(']');
        let addrs: Vec<std::net::SocketAddr> = match bare.parse::<std::net::IpAddr>() {
            Ok(ip) => vec![std::net::SocketAddr::new(ip, port)],
            Err(_) => tokio::net::lookup_host((bare, port)).await.map_err(|e| DriverError::Unreachable(format!("{bare}: {e}")))?.collect(),
        };
        if addrs.is_empty() {
            return Err(DriverError::Unreachable(format!("{bare}: no address")));
        }
        let client = builder()
            .dns_resolver(Arc::new(OneShot(Mutex::new(Some(addrs)))))
            .tls_sni(false)
            .pool_max_idle_per_host(1)
            .build()
            .map_err(|e| DriverError::Protocol(format!("HTTP client: {e}")))?;
        let authority = match url.port() {
            Some(p) => format!("{host}:{p}"),
            None => host.to_string(),
        };
        let host = HeaderValue::from_str(&authority).map_err(|_| DriverError::Protocol("the camera's host cannot go in an HTTP header".into()))?;
        let s = Self { client, host };
        let mut root = url.clone();
        root.set_path("/");
        root.set_query(None);
        let head = HttpRequest { method: Method::HEAD, url: String::new(), content_type: None, body: None, auth: AuthMode::None };
        let resp = request(&s.client, &head, s.url(&root)?, Some(&s.host), None)?.send().await.map_err(|e| transport_error(e, creds))?;
        let seen = seen_pin(&resp);
        drain(resp).await;
        match seen {
            Some(seen) => check_pin(target, Some(seen)).map(|_| s),
            None => Err(DriverError::Protocol("no certificate seen on the camera's HTTPS connection".into())),
        }
    }

    /// `url` with [`PINNED_HOST`] for its host.
    fn url(&self, url: &reqwest::Url) -> Result<reqwest::Url, DriverError> {
        let mut u = url.clone();
        u.set_host(Some(PINNED_HOST)).map_err(|_| DriverError::Protocol("camera URL".into()))?;
        Ok(u)
    }
}

/// A resolver that answers once (the camera's addresses), then fails with [`Spent`].
struct OneShot(Mutex<Option<Vec<std::net::SocketAddr>>>);

impl reqwest::dns::Resolve for OneShot {
    fn resolve(&self, _: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let addrs = self.0.lock().unwrap_or_else(|e| e.into_inner()).take();
        Box::pin(async move {
            match addrs {
                Some(a) => Ok(Box::new(a.into_iter()) as reqwest::dns::Addrs),
                None => Err(Box::new(Spent) as Box<dyn std::error::Error + Send + Sync>),
            }
        })
    }
}

/// A [`Pinned`] client asked for a second connection.
#[derive(Debug)]
struct Spent;

impl std::fmt::Display for Spent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the checked HTTPS connection to the camera closed")
    }
}

impl std::error::Error for Spent {}

/// Whether `e` is a [`Pinned`] client refusing a new connection.
fn spent(e: &reqwest::Error) -> bool {
    let mut src: Option<&(dyn std::error::Error + 'static)> = Some(e);
    while let Some(s) = src {
        if s.is::<Spent>() || s.to_string().contains("checked HTTPS connection to the camera closed") {
            return true;
        }
        src = s.source();
    }
    false
}

/// 16 random bytes, hex.
fn cnonce() -> Option<String> {
    let mut b = [0u8; 16];
    getrandom::fill(&mut b).ok()?;
    Some(hex(&b))
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    bytes.iter().fold(String::with_capacity(bytes.len() * 2), |mut s, b| {
        let _ = write!(s, "{b:02x}");
        s
    })
}

/// The scheme of a `WWW-Authenticate` value (`Digest`, `Basic`).
fn scheme_of(header: &str) -> &str {
    header.trim_start().split(|c: char| c.is_whitespace() || c == ',').next().unwrap_or("")
}

/// The best Digest challenge offered: SHA-256 before MD5 (and their `-sess` forms); `None`
/// when no supported one is there.
fn pick_digest(offered: &[String]) -> Option<DigestChallenge> {
    let rank = |d: &DigestChallenge| match d.algorithm.to_ascii_uppercase().as_str() {
        "SHA-256" => Some(0),
        "SHA-256-SESS" => Some(1),
        "MD5" => Some(2),
        "MD5-SESS" => Some(3),
        _ => None,
    };
    offered.iter().filter_map(|h| DigestChallenge::parse(h)).filter_map(|d| rank(&d).map(|r| (r, d))).min_by_key(|(r, _)| *r).map(|(_, d)| d)
}

/// SHA-256 (hex) of a DER certificate: what [`CameraTarget::tls_pin`] holds.
pub fn cert_pin(der: &[u8]) -> String {
    use sha2::Digest;
    hex(&sha2::Sha256::digest(der))
}

fn seen_pin(resp: &reqwest::Response) -> Option<String> {
    resp.extensions().get::<reqwest::tls::TlsInfo>().and_then(|i| i.peer_certificate()).map(cert_pin)
}

/// `Err(CertificateChanged)` when a certificate was seen and differs from the pin; otherwise
/// the pin seen (to store on first use).
fn check_pin(target: &CameraTarget, seen: Option<String>) -> Result<Option<String>, DriverError> {
    match (&target.tls_pin, seen) {
        (Some(pin), Some(seen)) if !pin.trim().eq_ignore_ascii_case(&seen) => Err(DriverError::CertificateChanged { seen }),
        (_, seen) => Ok(seen),
    }
}

/// A `reqwest` error as a [`DriverError`]: without its URL, the password removed.
pub fn transport_error(e: reqwest::Error, creds: Option<&Credentials>) -> DriverError {
    if e.is_timeout() {
        return DriverError::Timeout;
    }
    let connect = e.is_connect() || e.is_request();
    let e = e.without_url();
    let mut msg = e.to_string();
    let mut src = std::error::Error::source(&e);
    while let Some(s) = src {
        let t = s.to_string();
        if !msg.contains(&t) {
            msg.push_str(": ");
            msg.push_str(&t);
        }
        src = s.source();
    }
    let msg = redact(&msg, creds);
    if connect { DriverError::Unreachable(msg) } else { DriverError::Protocol(msg) }
}

/// The whole body, at most `max` bytes.
async fn read_body(mut resp: reqwest::Response, max: usize, creds: Option<&Credentials>) -> Result<Vec<u8>, DriverError> {
    let mut body = Vec::new();
    while let Some(chunk) = resp.chunk().await.map_err(|e| transport_error(e, creds))? {
        if body.len() + chunk.len() > max {
            return Err(DriverError::Protocol(format!("answer larger than {max} bytes")));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

/// Reads and drops a small refusal body, so the connection can be kept.
async fn drain(mut resp: reqwest::Response) {
    let mut n = 0;
    while let Ok(Some(c)) = resp.chunk().await {
        n += c.len();
        if n > 64 * 1024 {
            break;
        }
    }
}

/// Login refusals of one camera with one set of credentials.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct LoginState {
    /// SHA-256 of user and password: other credentials start over.
    fingerprint: [u8; 32],
    refusals: u32,
    retry_at: Option<Instant>,
}

impl LoginState {
    /// `Err(LockedOut)` while locked out (one try per [`LOCKED_RETRY`] after that),
    /// `Err(BadCredentials)` while backing off.
    fn gate(&self, now: Instant) -> Result<(), DriverError> {
        match self.retry_at {
            Some(t) if now < t && self.refusals >= LOGIN_ATTEMPTS => Err(DriverError::LockedOut),
            Some(t) if now < t => Err(DriverError::BadCredentials),
            _ => Ok(()),
        }
    }

    /// The error a refusal that does not count answers (see [`in_probe`]).
    fn error(&self) -> DriverError {
        if self.refusals >= LOGIN_ATTEMPTS { DriverError::LockedOut } else { DriverError::BadCredentials }
    }

    fn refused(&mut self, now: Instant) -> DriverError {
        self.refusals = self.refusals.saturating_add(1);
        let locked = self.refusals >= LOGIN_ATTEMPTS;
        self.retry_at = Some(now + if locked { LOCKED_RETRY } else { login_backoff(self.refusals) });
        if locked { DriverError::LockedOut } else { DriverError::BadCredentials }
    }
}

/// The wait after `refusals` refused logins: 1 s, 2 s, 4 s … at most 60 s.
pub fn login_backoff(refusals: u32) -> Duration {
    Duration::from_secs(1u64 << refusals.saturating_sub(1).min(6)).min(Duration::from_secs(60))
}

fn fingerprint(c: &Credentials) -> [u8; 32] {
    use sha2::Digest;
    let mut h = sha2::Sha256::new();
    h.update(c.username.as_bytes());
    h.update([0u8]);
    h.update(c.password.as_bytes());
    let mut out = [0u8; 32];
    out.copy_from_slice(&h.finalize());
    out
}

/// Runs `f` on the login state of `key` ([`login_key`]; process-wide: every client and driver
/// shares it).
fn with_login<T>(key: &str, c: &Credentials, f: impl FnOnce(&mut LoginState) -> T) -> T {
    static LOGINS: OnceLock<Mutex<HashMap<String, LoginState>>> = OnceLock::new();
    let fp = fingerprint(c);
    let mut map = LOGINS.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner());
    let state = map.entry(key.to_string()).or_default();
    if state.fingerprint != fp {
        *state = LoginState { fingerprint: fp, ..LoginState::default() };
    }
    f(state)
}

/// A `WWW-Authenticate: Digest …` challenge.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DigestChallenge {
    pub realm: String,
    pub nonce: String,
    pub opaque: Option<String>,
    /// `MD5` (default), `SHA-256`, and their `-sess` variants.
    pub algorithm: String,
    pub qop_auth: bool,
    pub stale: bool,
}

impl DigestChallenge {
    /// Reads a challenge header; `None` when it is not Digest or has no nonce. Parameters after
    /// another scheme in the same header (`Digest …, Basic realm=…`) are not mixed in.
    pub fn parse(www_authenticate: &str) -> Option<Self> {
        let h = www_authenticate.trim_start();
        let scheme = scheme_of(h);
        if !scheme.eq_ignore_ascii_case("digest") {
            return None;
        }
        let params = auth_params(&h[scheme.len()..]);
        let get = |k: &str| params.iter().find(|(n, _)| n.eq_ignore_ascii_case(k)).map(|(_, v)| v.clone());
        Some(Self {
            realm: get("realm").unwrap_or_default(),
            nonce: get("nonce").filter(|n| !n.is_empty())?,
            opaque: get("opaque"),
            algorithm: get("algorithm").unwrap_or_else(|| "MD5".into()),
            qop_auth: get("qop").is_some_and(|q| q.split(',').any(|x| x.trim().eq_ignore_ascii_case("auth"))),
            stale: get("stale").is_some_and(|s| s.eq_ignore_ascii_case("true")),
        })
    }

    /// The `Authorization` header for one request (`nc`: nonce count, `cnonce`: client nonce;
    /// `uri`: path and query as sent). `None` for an algorithm rynas does not speak.
    pub fn authorization(&self, method: &str, uri: &str, creds: &Credentials, nc: u32, cnonce: &str) -> Option<String> {
        let (h, sess): (fn(&str) -> String, bool) = match self.algorithm.to_ascii_uppercase().as_str() {
            "MD5" => (md5_hex, false),
            "MD5-SESS" => (md5_hex, true),
            "SHA-256" => (sha256_hex, false),
            "SHA-256-SESS" => (sha256_hex, true),
            _ => return None,
        };
        let secret = Zeroizing::new(format!("{}:{}:{}", creds.username, self.realm, creds.password.as_str()));
        let mut ha1 = Zeroizing::new(h(&secret));
        if sess {
            ha1 = Zeroizing::new(h(&format!("{}:{}:{cnonce}", ha1.as_str(), self.nonce)));
        }
        let ha2 = h(&format!("{method}:{uri}"));
        let nc = format!("{nc:08x}");
        let response = if self.qop_auth {
            h(&format!("{}:{}:{nc}:{cnonce}:auth:{ha2}", ha1.as_str(), self.nonce))
        } else {
            h(&format!("{}:{}:{ha2}", ha1.as_str(), self.nonce))
        };
        let mut out = format!(
            "Digest username=\"{}\", realm=\"{}\", nonce=\"{}\", uri=\"{}\", algorithm={}, response=\"{response}\"",
            quoted(&creds.username),
            quoted(&self.realm),
            quoted(&self.nonce),
            quoted(uri),
            self.algorithm
        );
        if self.qop_auth {
            out.push_str(&format!(", qop=auth, nc={nc}, cnonce=\"{cnonce}\""));
        }
        if let Some(o) = &self.opaque {
            out.push_str(&format!(", opaque=\"{}\"", quoted(o)));
        }
        Some(out)
    }
}

fn md5_hex(s: &str) -> String {
    use md5::Digest;
    hex(&md5::Md5::digest(s.as_bytes()))
}

fn sha256_hex(s: &str) -> String {
    use sha2::Digest;
    hex(&sha2::Sha256::digest(s.as_bytes()))
}

/// A quoted-string's content (`"` and `\` escaped).
fn quoted(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}

/// `key=value` / `key="quoted, value"` pairs after the scheme, up to the next scheme.
fn auth_params(s: &str) -> Vec<(String, String)> {
    let b = s.as_bytes();
    let mut i = 0;
    let mut out = Vec::new();
    loop {
        while i < b.len() && (b[i] == b',' || b[i].is_ascii_whitespace()) {
            i += 1;
        }
        if i >= b.len() {
            break;
        }
        let start = i;
        while i < b.len() && b[i] != b'=' && b[i] != b',' && !b[i].is_ascii_whitespace() {
            i += 1;
        }
        let key = s[start..i].to_string();
        while i < b.len() && b[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= b.len() || b[i] != b'=' {
            break; // the next scheme
        }
        i += 1;
        while i < b.len() && b[i].is_ascii_whitespace() {
            i += 1;
        }
        let mut val = Vec::new();
        if i < b.len() && b[i] == b'"' {
            i += 1;
            while i < b.len() && b[i] != b'"' {
                if b[i] == b'\\' && i + 1 < b.len() {
                    i += 1;
                }
                val.push(b[i]);
                i += 1;
            }
            i += 1;
        } else {
            while i < b.len() && b[i] != b',' && !b[i].is_ascii_whitespace() {
                val.push(b[i]);
                i += 1;
            }
        }
        out.push((key, String::from_utf8_lossy(&val).into_owned()));
    }
    out
}

/// `Authorization: Basic …` for `creds`.
pub fn basic(creds: &Credentials) -> String {
    use base64::Engine;
    let raw = zeroize::Zeroizing::new(format!("{}:{}", creds.username, creds.password.as_str()));
    format!("Basic {}", base64::engine::general_purpose::STANDARD.encode(raw.as_bytes()))
}

/// Query keys whose values never reach a log, an error or the API.
const SECRET_KEYS: &[&str] = &["pwd", "password", "passwd", "pass", "usr", "user", "username", "auth", "token"];

/// `url` without credentials: user info (`user:pass@`) and the values of credential-like query
/// keys (Foscam `usr`/`pwd`) become `***`.
pub fn redact_url(url: &str) -> String {
    let (head, query) = match url.split_once('?') {
        Some((h, q)) => (h, Some(q)),
        None => (url, None),
    };
    let mut out = match head.find("://") {
        Some(i) => {
            let (scheme, rest) = head.split_at(i + 3);
            let auth_end = rest.find('/').unwrap_or(rest.len());
            match rest[..auth_end].rfind('@') {
                Some(at) => format!("{scheme}***@{}", &rest[at + 1..]),
                None => head.to_string(),
            }
        }
        None => head.to_string(),
    };
    if let Some(q) = query {
        let parts: Vec<String> = q
            .split('&')
            .map(|kv| match kv.split_once('=') {
                Some((k, _)) if SECRET_KEYS.contains(&k.to_ascii_lowercase().as_str()) => format!("{k}=***"),
                _ => kv.to_string(),
            })
            .collect();
        out.push('?');
        out.push_str(&parts.join("&"));
    }
    out
}

/// `text` with the password (and URL-escaped forms of it) replaced by `***` (camera answers may
/// echo the request).
pub fn redact(text: &str, creds: Option<&Credentials>) -> String {
    let Some(c) = creds.filter(|c| !c.password.is_empty()) else { return text.to_string() };
    let mut out = text.replace(c.password.as_str(), "***");
    let escaped: String = c.password.bytes().map(|b| if b.is_ascii_alphanumeric() { (b as char).to_string() } else { format!("%{b:02X}") }).collect();
    if escaped != *c.password {
        out = out.replace(&escaped, "***");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use zeroize::Zeroizing;

    fn creds(pw: &str) -> Credentials {
        Credentials { username: "admin".into(), password: Zeroizing::new(pw.into()) }
    }

    #[test]
    fn urls_lose_their_credentials() {
        assert_eq!(
            redact_url("http://192.0.2.10:8887/cgi-bin/CGIProxy.fcgi?cmd=getDevState&usr=admin&pwd=s3cret"),
            "http://192.0.2.10:8887/cgi-bin/CGIProxy.fcgi?cmd=getDevState&usr=***&pwd=***"
        );
        assert_eq!(redact_url("rtsp://admin:s3cret@cam:554/videoMain"), "rtsp://***@cam:554/videoMain");
        assert_eq!(redact_url("http://cam/onvif/device_service"), "http://cam/onvif/device_service");
        assert_eq!(redact_url("http://cam/x?PWD=a"), "http://cam/x?PWD=***");
    }

    #[test]
    fn texts_lose_the_password() {
        let c = creds("p@ss w");
        assert_eq!(redact("bad pwd=p%40ss%20w or p@ss w", Some(&c)), "bad pwd=*** or ***");
        assert_eq!(redact("nothing", None), "nothing");
    }

    #[test]
    fn basic_header() {
        assert_eq!(basic(&creds("pw")), "Basic YWRtaW46cHc=");
    }

    #[test]
    fn soap_requests_carry_their_credentials_in_the_body() {
        let r = HttpRequest::soap("http://cam/onvif/device_service".into(), "<e/>".into());
        assert_eq!((r.method, r.auth), (Method::POST, AuthMode::InBody));
        assert!(HttpClient::new().is_ok());
    }

    fn mufasa() -> Credentials {
        Credentials { username: "Mufasa".into(), password: Zeroizing::new("Circle of Life".into()) }
    }

    #[test]
    fn digest_answers_match_rfc_7616() {
        let h = |alg: &str| {
            format!(
                "Digest realm=\"http-auth@example.org\", qop=\"auth, auth-int\", algorithm={alg}, \
                 nonce=\"7ypf/xlj9XXwfDPEoM4URrv/xwf94BcCAzFZH4GiTo0v\", opaque=\"FQhe/qaU925kfnzjCev0ciny7QMkPqMAFRtzCUYo5tdS\""
            )
        };
        let cnonce = "f2/wE4q74E6zIJEtWaHKaf5wv/H5QzzpXusqGemxURZJ";
        let md5 = DigestChallenge::parse(&h("MD5")).unwrap();
        assert!(md5.qop_auth && !md5.stale);
        assert_eq!(md5.opaque.as_deref(), Some("FQhe/qaU925kfnzjCev0ciny7QMkPqMAFRtzCUYo5tdS"));
        let a = md5.authorization("GET", "/dir/index.html", &mufasa(), 1, cnonce).unwrap();
        assert!(a.contains("response=\"8ca523f5e9506fed4657c9700eebdbec\""), "{a}");
        assert!(a.contains("nc=00000001") && a.contains("qop=auth") && a.contains("opaque=\"FQhe"));
        assert!(!a.contains("Circle"));
        let sha = DigestChallenge::parse(&h("SHA-256")).unwrap();
        let a = sha.authorization("GET", "/dir/index.html", &mufasa(), 1, cnonce).unwrap();
        assert!(a.contains("response=\"753927fa0e85d155564e2e272a28d1802ca10daf4496794697cf8db5856cb6c1\""), "{a}");
        // RFC 2617's example (MD5, no algorithm parameter)
        let c = DigestChallenge::parse("Digest realm=\"testrealm@host.com\", qop=\"auth,auth-int\", nonce=\"dcd98b7102dd2f0e8b11d0f600bfb0c093\"").unwrap();
        let creds = Credentials { username: "Mufasa".into(), password: Zeroizing::new("Circle Of Life".into()) };
        assert!(c.authorization("GET", "/dir/index.html", &creds, 1, "0a4f113b").unwrap().contains("6629fae49393a05397450978507c4ef1"));
        assert!(DigestChallenge { algorithm: "SHA-512-256".into(), ..md5 }.authorization("GET", "/", &mufasa(), 1, "x").is_none());
    }

    #[test]
    fn challenges_parse_and_the_best_digest_wins() {
        assert!(DigestChallenge::parse("Basic realm=\"TVIP11561\"").is_none());
        assert!(DigestChallenge::parse("Digest realm=\"x\"").is_none());
        let c = DigestChallenge::parse("digest qop=\"auth\", realm=\"TVIP\\\"1\", nonce=\"abc\", stale=TRUE, Basic realm=\"y\"").unwrap();
        assert_eq!((c.realm.as_str(), c.nonce.as_str(), c.algorithm.as_str(), c.qop_auth, c.stale), ("TVIP\"1", "abc", "MD5", true, true));
        let offered = vec![
            "Basic realm=\"cam\"".to_string(),
            "Digest realm=\"cam\", nonce=\"n1\", qop=\"auth\"".to_string(),
            "Digest realm=\"cam\", nonce=\"n2\", qop=\"auth\", algorithm=SHA-256".to_string(),
            "Digest realm=\"cam\", nonce=\"n3\", algorithm=SHA-512-256".to_string(),
        ];
        assert_eq!(pick_digest(&offered).unwrap().nonce, "n2");
        assert!(pick_digest(&offered[..1]).is_none());
        assert_eq!(scheme_of("  Basic realm=x"), "Basic");
        let creds = Credentials { username: "a\"b".into(), password: Zeroizing::new("p".into()) };
        let a = DigestChallenge::parse("Digest realm=\"r\", nonce=\"n\"").unwrap().authorization("GET", "/x?y=1", &creds, 3, "c").unwrap();
        assert!(a.contains("username=\"a\\\"b\"") && a.contains("uri=\"/x?y=1\"") && !a.contains("qop="));
    }

    #[test]
    fn hikvision_style_challenges_parse() {
        // Hikvision sends `stale="FALSE"` and, with "WEB Digest Algorithm" set to SHA-256 on newer
        // firmwares (Frigate's camera_specific.md, Hikvision section), a quoted algorithm
        let c = DigestChallenge::parse("Digest qop=\"auth\", realm=\"IP Camera(C0000)\", nonce=\"4e45-n\", stale=\"FALSE\", algorithm=\"SHA-256\"").unwrap();
        assert_eq!((c.realm.as_str(), c.algorithm.as_str(), c.qop_auth, c.stale, c.opaque.is_none()), ("IP Camera(C0000)", "SHA-256", true, false, true));
        assert!(c.authorization("GET", "/ISAPI/Event/notification/alertStream", &mufasa(), 1, "c").unwrap().contains("algorithm=SHA-256"));
    }

    #[test]
    fn logins_back_off_and_lock_out() {
        assert_eq!([1, 2, 3, 4, 5, 6, 7, 30].map(|n| login_backoff(n).as_secs()), [1, 2, 4, 8, 16, 32, 60, 60]);
        let t0 = Instant::now();
        let mut s = LoginState::default();
        assert!(s.gate(t0).is_ok());
        assert_eq!(s.refused(t0), DriverError::BadCredentials);
        assert_eq!(s.gate(t0), Err(DriverError::BadCredentials));
        assert!(s.gate(t0 + Duration::from_secs(1)).is_ok());
        assert_eq!(s.refused(t0), DriverError::BadCredentials);
        assert_eq!(s.refused(t0), DriverError::LockedOut);
        assert_eq!(LOGIN_ATTEMPTS, 3);
        // locked out: one try every 30 min, never more
        assert_eq!(s.gate(t0 + Duration::from_secs(60)), Err(DriverError::LockedOut));
        assert_eq!(s.gate(t0 + LOCKED_RETRY - Duration::from_secs(1)), Err(DriverError::LockedOut));
        let t1 = t0 + LOCKED_RETRY;
        assert!(s.gate(t1).is_ok());
        assert_eq!(s.refused(t1), DriverError::LockedOut);
        assert_eq!(s.gate(t1 + Duration::from_secs(1)), Err(DriverError::LockedOut));
        assert!(s.gate(t1 + LOCKED_RETRY).is_ok());
        // shared per camera; new credentials start over; an accepted login resets
        let http = HttpClient::new().unwrap();
        let mut t = CameraTarget { address: rynas_api_types::surveillance::CameraAddress { host: "lockout.invalid".into(), http_port: 1, ..Default::default() }, ..Default::default() };
        t.credentials = Some(creds("one"));
        for _ in 0..LOGIN_ATTEMPTS - 1 {
            http.login_refused(&t, LoginUse::Http);
        }
        assert_eq!(http.login_refused(&t, LoginUse::Http), DriverError::LockedOut);
        assert_eq!(HttpClient::new().unwrap().login_gate(&t, LoginUse::Http), Err(DriverError::LockedOut));
        t.credentials = Some(creds("two"));
        assert!(http.login_gate(&t, LoginUse::Http).is_ok());
        http.login_refused(&t, LoginUse::Http);
        http.login_accepted(&t, LoginUse::Http);
        assert!(http.login_gate(&t, LoginUse::Http).is_ok());
    }

    #[test]
    fn certificates_are_checked_against_the_pin() {
        let pin = cert_pin(b"certificate");
        assert_eq!(pin.len(), 64);
        let mut t = CameraTarget::default();
        assert_eq!(check_pin(&t, Some(pin.clone())), Ok(Some(pin.clone())));
        assert_eq!(check_pin(&t, None), Ok(None));
        t.tls_pin = Some(pin.to_uppercase());
        assert_eq!(check_pin(&t, Some(pin.clone())), Ok(Some(pin.clone())));
        let other = cert_pin(b"another");
        assert_eq!(check_pin(&t, Some(other.clone())), Err(DriverError::CertificateChanged { seen: other }));
    }

    /// Per (camera, use): an ONVIF refusal does not lock the web API or the CGI out, and a probe
    /// counts one refusal per use however many protocols and paths it tries.
    #[tokio::test]
    async fn logins_back_off_per_use_and_once_per_probe() {
        use rynas_api_types::surveillance::CameraAddress;
        let http = HttpClient::new().unwrap();
        let t = CameraTarget { address: CameraAddress { host: "per-use.invalid".into(), http_port: 1, ..Default::default() }, credentials: Some(creds("wrong")), ..Default::default() };
        for _ in 0..LOGIN_ATTEMPTS - 1 {
            http.login_refused(&t, LoginUse::OnvifToken);
        }
        assert_eq!(http.login_refused(&t, LoginUse::OnvifToken), DriverError::LockedOut);
        assert_eq!(http.login_gate(&t, LoginUse::OnvifToken), Err(DriverError::LockedOut));
        assert!(http.login_gate(&t, LoginUse::Http).is_ok() && http.login_gate(&t, LoginUse::FoscamCgi).is_ok());
        // one probe: three refusals of the web API (ONVIF over Digest, ISAPI, a second path) and
        // one of the CGI move each back-off by one step only
        let t = CameraTarget { address: CameraAddress { host: "per-probe.invalid".into(), http_port: 1, ..Default::default() }, credentials: Some(creds("wrong")), ..Default::default() };
        let errs = in_probe(async {
            let mut v: Vec<DriverError> = (0..3).map(|_| http.login_refused(&t, LoginUse::Http)).collect();
            v.push(http.login_refused(&t, LoginUse::FoscamCgi));
            v
        })
        .await;
        assert!(errs.iter().all(|e| *e == DriverError::BadCredentials), "{errs:?}");
        // outside a probe every refusal counts: two more to the lock-out
        assert_eq!(http.login_refused(&t, LoginUse::Http), DriverError::BadCredentials);
        assert_eq!(http.login_refused(&t, LoginUse::Http), DriverError::LockedOut);
        assert_eq!(http.login_refused(&t, LoginUse::FoscamCgi), DriverError::BadCredentials);
    }

    /// A TLS camera: python3's `ssl` with a certificate made by `openssl`; prints one line per
    /// request (client port, method, path, `auth` when it carried an `Authorization`). Paths
    /// under `/auth` want Digest.
    const TLSCAM: &str = r#"
import http.server, socketserver, ssl, sys
class H(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    def log_message(self, *a):
        pass
    def answer(self):
        n = int(self.headers.get("Content-Length") or 0)
        if n:
            self.rfile.read(n)
        auth = self.headers.get("Authorization")
        print(f"{self.client_address[1]} {self.command} {self.path} {'auth' if auth else '-'}", flush=True)
        if self.path.startswith("/auth") and not auth:
            body = b"no"
            self.send_response(401)
            self.send_header("WWW-Authenticate", 'Digest realm="tls", nonce="n0nce", qop="auth"')
        else:
            body = b"<CGI_Result><result>0</result></CGI_Result>"
            self.send_response(200)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        if self.command != "HEAD":
            self.wfile.write(body)
    do_GET = do_HEAD = do_POST = answer
class S(socketserver.ThreadingMixIn, http.server.HTTPServer):
    daemon_threads = True
s = S(("127.0.0.1", 0), H)
ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
ctx.load_cert_chain(sys.argv[1], sys.argv[2])
s.socket = ctx.wrap_socket(s.socket, server_side=True)
print(f"port {s.server_address[1]}", flush=True)
s.serve_forever()
"#;

    struct TlsCam {
        child: std::process::Child,
        port: u16,
        der: Vec<u8>,
        seen: Arc<Mutex<Vec<String>>>,
        _dir: tempfile::TempDir,
    }

    impl TlsCam {
        fn start() -> Option<Self> {
            use std::io::BufRead;
            use std::process::{Command, Stdio};
            let dir = tempfile::tempdir().ok()?;
            let (key, cert, script) = (dir.path().join("k.pem"), dir.path().join("c.pem"), dir.path().join("tlscam.py"));
            let made = Command::new("openssl")
                .args(["req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "1", "-subj", "/CN=cam", "-keyout"])
                .arg(&key)
                .arg("-out")
                .arg(&cert)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .is_ok_and(|s| s.success());
            if !made {
                eprintln!("skipped: openssl");
                return None;
            }
            let der = Command::new("openssl").args(["x509", "-outform", "DER", "-in"]).arg(&cert).output().ok()?.stdout;
            std::fs::write(&script, TLSCAM).ok()?;
            let mut child = match Command::new("python3").arg("-I").arg(&script).arg(&cert).arg(&key).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn() {
                Ok(c) => c,
                Err(e) => {
                    eprintln!("skipped: python3: {e}");
                    return None;
                }
            };
            let mut lines = std::io::BufReader::new(child.stdout.take()?).lines();
            let port = lines.next().and_then(Result::ok).and_then(|l| l.strip_prefix("port ").and_then(|p| p.parse().ok())).expect("the TLS camera did not start");
            let seen = Arc::new(Mutex::new(Vec::new()));
            let s = seen.clone();
            std::thread::spawn(move || lines.map_while(Result::ok).for_each(|l| s.lock().unwrap().push(l)));
            Some(Self { child, port, der, seen, _dir: dir })
        }

        fn target(&self, pin: &str) -> CameraTarget {
            CameraTarget {
                camera_id: Some(1),
                address: rynas_api_types::surveillance::CameraAddress { host: "127.0.0.1".into(), http_port: 1, https_port: Some(self.port), ..Default::default() },
                credentials: Some(Credentials { username: "bench".into(), password: Zeroizing::new("tls-bench-pass".into()) }),
                tls_pin: Some(pin.into()),
                ..Default::default()
            }
        }

        async fn lines(&self) -> Vec<String> {
            tokio::time::sleep(Duration::from_millis(200)).await;
            self.seen.lock().unwrap().clone()
        }
    }

    impl Drop for TlsCam {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    /// A pinned HTTPS camera: no password (query, Digest, SOAP body) is sent before the
    /// certificate of the connection carrying it matched the pin.
    #[tokio::test]
    async fn no_credential_leaves_before_the_pin_is_checked() {
        let Some(cam) = TlsCam::start() else { return };
        let http = HttpClient::new().unwrap();
        let (good, bad) = (cert_pin(&cam.der), cert_pin(b"another certificate"));
        let t = cam.target(&bad);
        let base = t.http_base();
        assert!(base.starts_with("https://"));
        let query = format!("{base}/cgi-bin/CGIProxy.fcgi?cmd=getDevState&usr=bench&pwd=tls-bench-pass");
        let changed = |r: Result<HttpAnswer, DriverError>| matches!(r, Err(DriverError::CertificateChanged { .. }));
        assert!(changed(http.send(&t, HttpRequest::get(query.clone(), AuthMode::InQuery)).await));
        assert!(changed(http.send(&t, HttpRequest::get(format!("{base}/auth/x"), AuthMode::Challenge)).await));
        assert!(changed(http.send(&t, HttpRequest::soap(format!("{base}/onvif/device_service"), "<e/>".into())).await));
        let seen = cam.lines().await;
        assert!(!seen.is_empty());
        assert!(seen.iter().all(|l| !l.contains("pwd=") && !l.ends_with(" auth") && !l.contains(" POST ")), "{seen:?}");

        // the right pin: one HEAD / checks the connection, the requests with credentials follow on it
        let t = cam.target(&good);
        let before = seen.len();
        let a = http.send(&t, HttpRequest::get(query.clone(), AuthMode::InQuery)).await.unwrap();
        assert_eq!((a.status, a.tls_pin.as_deref()), (200, Some(good.as_str())));
        assert_eq!(http.send(&t, HttpRequest::get(format!("{base}/auth/x"), AuthMode::Challenge)).await.unwrap().status, 200);
        let seen = cam.lines().await[before..].to_vec();
        let port = |l: &str| l.split(' ').next().unwrap_or_default().to_string();
        assert!(seen.first().is_some_and(|l| l.ends_with(" HEAD / -")), "{seen:?}");
        let checked = port(&seen[0]);
        let carrying: Vec<&String> = seen.iter().filter(|l| l.contains("pwd=") || l.ends_with(" auth")).collect();
        assert_eq!(carrying.len(), 2, "{seen:?}");
        assert!(carrying.iter().all(|l| port(l) == checked), "credentials only over the checked connection: {seen:?}");
        assert_eq!(seen.iter().filter(|l| l.contains(" HEAD ")).count(), 1, "{seen:?}");
    }

    use super::testbench::FakeCam;

    #[tokio::test]
    async fn digest_login_against_the_bench_camera() {
        let Some(cam) = FakeCam::start("abus", &[]) else { return };
        let http = HttpClient::new().unwrap();
        let url = format!("{}/ISAPI/System/deviceInfo", cam.target(None).http_base());
        // no credentials: the camera's challenge needs some
        assert_eq!(http.send(&cam.target(None), HttpRequest::get(url.clone(), AuthMode::Challenge)).await.unwrap_err(), DriverError::NoCredentials);
        // AuthMode::None hands the 401 back
        assert_eq!(http.send(&cam.target(None), HttpRequest::get(url.clone(), AuthMode::None)).await.unwrap().status, 401);
        let t = cam.target(Some(testbench::PASSWORD));
        let a = http.send(&t, HttpRequest::get(url.clone(), AuthMode::Challenge)).await.unwrap();
        assert_eq!(a.status, 200);
        assert!(String::from_utf8_lossy(&a.body).contains("<model>TVIP11561</model>"));
        assert!(a.date().is_some() && a.tls_pin.is_none());
        // the cached challenge answers the next requests without a 401 round trip
        let before = cam.ctl("").await["requests"].as_u64().unwrap();
        for _ in 0..3 {
            assert_eq!(http.send(&t, HttpRequest::get(url.clone(), AuthMode::Challenge)).await.unwrap().status, 200);
        }
        assert_eq!(cam.ctl("").await["requests"].as_u64().unwrap() - before, 3);
        // the password changed on the camera: refused, then not asked again while backing off
        cam.ctl("fault?mode=wrongpass").await;
        assert_eq!(http.send(&t, HttpRequest::get(url.clone(), AuthMode::Challenge)).await.unwrap_err(), DriverError::BadCredentials);
        let before = cam.ctl("").await["requests"].as_u64().unwrap();
        assert_eq!(http.send(&t, HttpRequest::get(url.clone(), AuthMode::Challenge)).await.unwrap_err(), DriverError::BadCredentials);
        assert_eq!(cam.ctl("").await["requests"].as_u64().unwrap(), before);
        // fixed: after the back-off the login works and starts over
        cam.ctl("fault?mode=none").await;
        tokio::time::sleep(Duration::from_millis(1100)).await;
        assert_eq!(http.send(&t, HttpRequest::get(url.clone(), AuthMode::Challenge)).await.unwrap().status, 200);
        assert!(http.login_gate(&t, LoginUse::Http).is_ok());
    }

    #[tokio::test]
    async fn stale_nonces_are_answered_again_and_errors_carry_no_secret() {
        let Some(cam) = FakeCam::start("abus", &[]) else { return };
        let http = HttpClient::new().unwrap();
        let t = cam.target(Some(testbench::PASSWORD));
        let url = format!("{}/ISAPI/System/deviceInfo", t.http_base());
        // a cached challenge the camera no longer knows: stale=true, answered once more
        let fake = DigestChallenge { realm: "TVIP11561".into(), nonce: "0123456789abcdef".into(), algorithm: "MD5".into(), qop_auth: true, ..Default::default() };
        http.digest.lock().unwrap().insert(camera_key(&t), CachedDigest { challenge: fake, nc: 7 });
        assert_eq!(http.send(&t, HttpRequest::get(url.clone(), AuthMode::Challenge)).await.unwrap().status, 200);
        // query-string credentials never reach an error
        let dead = format!("http://127.0.0.1:1/cgi-bin/CGIProxy.fcgi?cmd=getDevState&usr=bench&pwd={}", testbench::PASSWORD);
        let e = http.send(&t, HttpRequest::get(dead, AuthMode::InQuery)).await.unwrap_err();
        assert!(matches!(e, DriverError::Unreachable(_)), "{e:?}");
        assert!(!format!("{e:?}").contains(testbench::PASSWORD));
        // a silent camera times out
        cam.ctl("fault?mode=slow&delay=3").await;
        let e = http.send_with_timeout(&t, HttpRequest::get(url.clone(), AuthMode::Challenge), Duration::from_millis(500)).await.unwrap_err();
        assert_eq!(e, DriverError::Timeout);
    }

    /// The per-request client (the Foscam poller's) asks the camera to close after each answer
    /// and opens a new connection for the next one, even when the camera would keep it alive;
    /// the shared client reuses its one.
    #[tokio::test]
    async fn the_per_request_client_never_keeps_a_connection() {
        use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = l.local_addr().unwrap().port();
        let (accepted, closes) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
        let (a, c) = (accepted.clone(), closes.clone());
        tokio::spawn(async move {
            while let Ok((mut s, _)) = l.accept().await {
                a.fetch_add(1, SeqCst);
                let c = c.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    let mut got = Vec::new();
                    // answers every request of the connection, keep-alive
                    while let Ok(n) = s.read(&mut buf).await {
                        if n == 0 {
                            break;
                        }
                        got.extend_from_slice(&buf[..n]);
                        while let Some(end) = got.windows(4).position(|w| w == b"\r\n\r\n") {
                            let head = String::from_utf8_lossy(&got[..end]).to_ascii_lowercase();
                            if head.contains("connection: close") {
                                c.fetch_add(1, SeqCst);
                            }
                            got.drain(..end + 4);
                            let body = "<CGI_Result><result>0</result></CGI_Result>";
                            let _ = s.write_all(format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}", body.len()).as_bytes()).await;
                        }
                    }
                });
            }
        });
        let t = CameraTarget { address: rynas_api_types::surveillance::CameraAddress { host: "127.0.0.1".into(), http_port: port, ..Default::default() }, ..Default::default() };
        let url = format!("http://127.0.0.1:{port}/cgi-bin/CGIProxy.fcgi?cmd=getDevState");
        let fresh = HttpClient::per_request().unwrap();
        for _ in 0..3 {
            assert_eq!(fresh.send(&t, HttpRequest::get(url.clone(), AuthMode::None)).await.unwrap().status, 200);
        }
        assert_eq!((accepted.load(SeqCst), closes.load(SeqCst)), (3, 3));
        let shared = HttpClient::new().unwrap();
        for _ in 0..3 {
            assert_eq!(shared.send(&t, HttpRequest::get(url.clone(), AuthMode::None)).await.unwrap().status, 200);
        }
        assert_eq!((accepted.load(SeqCst), closes.load(SeqCst)), (4, 3), "the shared client keeps its connection");
    }
}

/// The fake camera bench of `tools/ui-audit/fakecam.py` for driver tests: one process per
/// test on an ephemeral 127.0.0.1 port, killed (by its own PID) on drop.
#[cfg(test)]
pub(crate) mod testbench {
    use std::io::{BufRead, BufReader};
    use std::process::{Child, Command, Stdio};

    use rynas_api_types::surveillance::CameraAddress;
    use zeroize::Zeroizing;

    use super::super::{CameraTarget, Credentials};

    /// The bench's test-only login (fakecam.py), never a real one.
    pub const USER: &str = "bench";
    pub const PASSWORD: &str = "bench-pass";

    pub struct FakeCam {
        child: Child,
        pub port: u16,
        /// The camera's name in the control API (`abus`, `foscam`, `onvif`).
        pub name: String,
    }

    impl FakeCam {
        /// Starts one camera of `kind` with fakecam's extra arguments; `None` (test skipped,
        /// said on stderr) when python3 or the script is missing.
        pub fn start(kind: &str, extra: &[&str]) -> Option<Self> {
            let script = concat!(env!("CARGO_MANIFEST_DIR"), "/../../tools/ui-audit/fakecam.py");
            if !std::path::Path::new(script).exists() {
                eprintln!("skipped: {script} missing");
                return None;
            }
            let spawned = Command::new("python3")
                .arg("-I")
                .arg(script)
                .args(["--port", "0", "--bind", "127.0.0.1", "--cameras", kind])
                .args(extra)
                .env("FAKECAM_NO_FFMPEG", "1")
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn();
            let mut child = match spawned {
                Ok(c) => c,
                Err(e) => {
                    eprintln!("skipped: python3: {e}");
                    return None;
                }
            };
            let mut lines = BufReader::new(child.stdout.take()?).lines();
            let needle = format!("fakecam {kind} ({kind}) on http://127.0.0.1:");
            let port = loop {
                match lines.next() {
                    Some(Ok(l)) => {
                        if let Some(rest) = l.strip_prefix(&needle) {
                            break rest.split('/').next().and_then(|p| p.parse::<u16>().ok());
                        }
                    }
                    _ => break None,
                }
            };
            let Some(port) = port else {
                let _ = child.kill();
                let _ = child.wait();
                panic!("fakecam.py did not start");
            };
            // keep the pipe drained
            std::thread::spawn(move || lines.for_each(drop));
            Some(Self { child, port, name: kind.to_string() })
        }

        /// The camera as a driver sees it, with the bench password or another one.
        pub fn target(&self, password: Option<&str>) -> CameraTarget {
            CameraTarget {
                camera_id: Some(u64::from(self.port)),
                address: CameraAddress { host: "127.0.0.1".into(), http_port: self.port, ..Default::default() },
                credentials: password.map(|p| Credentials { username: USER.into(), password: Zeroizing::new(p.into()) }),
                ..Default::default()
            }
        }

        /// `POST /_ctl/<cam>/<op>` (`""`: the camera's state), as JSON.
        pub async fn ctl(&self, op: &str) -> serde_json::Value {
            let sep = if op.is_empty() { "" } else { "/" };
            let url = format!("http://127.0.0.1:{}/_ctl/{}{sep}{op}", self.port, self.name);
            let r = reqwest::Client::new().post(url).send().await.expect("fakecam control");
            serde_json::from_slice(&r.bytes().await.expect("fakecam control body")).expect("fakecam control JSON")
        }
    }

    impl Drop for FakeCam {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}
