//! The HTTP client every camera driver shares: one `reqwest` client (keep-alive, native TLS),
//! HTTP Digest (MD5 and SHA-256, `qop=auth`) preferred over Basic, certificate pinning on first
//! use, and the one place where URLs and texts lose their credentials ([`redact_url`],
//! [`redact`]).
//!
//! **Owner: work package C** (ISAPI). B (ONVIF) and D (Foscam) call it and do not edit it; a
//! need of theirs goes to C.
//!
//! Todo (C):
//! - [`HttpClient::new`]: accept self-signed certificates and check the pin instead
//!   (`tls_info(true)`, SHA-256 of the peer certificate against [`CameraTarget::tls_pin`];
//!   first use: report it in [`HttpAnswer::tls_pin`] for the caller to store); timeouts
//!   (connect 5 s, answer 10 s; none on [`HttpClient::stream`] bodies).
//! - [`HttpClient::send`]: first request without credentials, then on 401 Digest from the
//!   challenge (nonce count, cnonce from `getrandom`, `stale=true` retried once), else Basic
//!   only over HTTPS or when the camera offers nothing else; the login back-off of §4.1
//!   (1 s → 60 s, [`DriverError::LockedOut`] after 5 refusals) per camera.
//! - [`DigestChallenge::parse`] / [`DigestChallenge::authorization`] (RFC 7616).
//! - Never log a request URL without [`redact_url`]; never put a password in an error.

use reqwest::Method;
use reqwest::header::HeaderMap;

use super::{CameraTarget, Credentials, DriverError};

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

/// The shared client (cheap to clone).
#[derive(Debug, Clone)]
pub struct HttpClient {
    pub client: reqwest::Client,
}

impl HttpClient {
    /// The client with rynas' defaults. Todo (C): TLS pinning and timeouts, see the module doc.
    pub fn new() -> Result<Self, DriverError> {
        let client = reqwest::Client::builder()
            .connect_timeout(std::time::Duration::from_secs(5))
            .build()
            .map_err(|e| DriverError::Protocol(format!("HTTP client: {e}")))?;
        Ok(Self { client })
    }

    /// Sends `req` with `target`'s credentials as `req.auth` says, reading the whole body.
    /// Todo (C): the challenge/response, pin check and back-off.
    pub async fn send(&self, target: &CameraTarget, req: HttpRequest) -> Result<HttpAnswer, DriverError> {
        let _ = (target, req);
        Err(DriverError::NotImplemented("camera HTTP requests"))
    }

    /// Like [`HttpClient::send`] but hands back the open response for a long-lived body (ISAPI
    /// `alertStream`, multipart): the caller reads chunks until it stops. Todo (C).
    pub async fn stream(&self, target: &CameraTarget, req: HttpRequest) -> Result<reqwest::Response, DriverError> {
        let _ = (target, req);
        Err(DriverError::NotImplemented("camera HTTP streams"))
    }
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
    /// Reads a challenge header; `None` when it is not Digest. Todo (C).
    pub fn parse(www_authenticate: &str) -> Option<Self> {
        let _ = www_authenticate;
        None
    }

    /// The `Authorization` header for one request (`nc`: nonce count, `cnonce`: client nonce).
    /// `None` until written. Todo (C).
    pub fn authorization(&self, method: &str, uri: &str, creds: &Credentials, nc: u32, cnonce: &str) -> Option<String> {
        let _ = (method, uri, creds, nc, cnonce);
        None
    }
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
}
