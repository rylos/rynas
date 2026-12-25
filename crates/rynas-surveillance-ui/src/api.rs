//! Requests to the plugin through rynas-web (`/api/v1/plugins/surveillance/…`): the session
//! cookie travels with them; a 401 tells the shell that the session is over (window event
//! `rynas-surveillance:unauth`, the shell shows its sign-in).

use serde::de::DeserializeOwned;
use wasm_bindgen::JsCast;
use wasm_bindgen_futures::JsFuture;

/// Where the plugin's API is.
pub const BASE: &str = "/api/v1/plugins/surveillance";

/// Why a request failed.
#[derive(Debug, Clone, PartialEq)]
pub enum Fail {
    /// No network, or the answer could not be read.
    Network,
    /// The session is over.
    Unauth,
    /// The plugin is not there (not installed or not running).
    Missing,
    /// Another status.
    Status(u16),
}

/// Tells the shell that the session is over.
pub fn unauth() {
    if let (Some(w), Ok(e)) = (web_sys::window(), web_sys::Event::new("rynas-surveillance:unauth")) {
        let _ = w.dispatch_event(&e);
    }
}

/// `GET <BASE><path>` as JSON.
pub async fn get<T: DeserializeOwned>(path: &str) -> Result<T, Fail> {
    let w = web_sys::window().ok_or(Fail::Network)?;
    let init = web_sys::RequestInit::new();
    init.set_method("GET");
    init.set_credentials(web_sys::RequestCredentials::SameOrigin);
    let r = JsFuture::from(w.fetch_with_str_and_init(&format!("{BASE}{path}"), &init)).await.map_err(|_| Fail::Network)?;
    let r: web_sys::Response = r.dyn_into().map_err(|_| Fail::Network)?;
    match r.status() {
        200..=299 => {}
        401 => {
            unauth();
            return Err(Fail::Unauth);
        }
        404 | 502 | 503 => return Err(Fail::Missing),
        s => return Err(Fail::Status(s)),
    }
    let text = JsFuture::from(r.text().map_err(|_| Fail::Network)?).await.map_err(|_| Fail::Network)?;
    serde_json::from_str(&text.as_string().unwrap_or_default()).map_err(|_| Fail::Network)
}

// --- V1: every method, rynasd's routes, error codes (work package G) ----------------------------

/// Where rynasd's Surveillance routes are (credentials, test before save, discovery).
pub const RYNASD: &str = "/api/v1/surveillance";

/// A failed request of V1: status and the `ApiError` code when the answer had one.
#[derive(Debug, Clone, PartialEq)]
pub struct Err {
    /// HTTP status; 0: no network or an unreadable answer.
    pub status: u16,
    /// `ApiError::code` (`not_available`, `forbidden`…), empty when there was none.
    pub code: String,
    /// `ApiError::message` (English, shown only as a detail).
    pub message: String,
}

impl Err {
    fn network() -> Err {
        Err { status: 0, code: String::new(), message: String::new() }
    }

    /// The route is not written yet in this build of the plugin (501 `not_available`).
    pub fn not_yet(&self) -> bool {
        self.status == 501
    }

    /// The plugin is not installed or not running (rynas-web's proxy, rynasd's 409).
    pub fn missing(&self) -> bool {
        self.code == rynas_api_types::error_codes::PLUGIN_NOT_INSTALLED || (matches!(self.status, 404 | 502 | 503) && self.code.is_empty())
    }

    /// The i18n key of the main text for this failure.
    pub fn key(&self) -> &'static str {
        use rynas_api_types::error_codes as c;
        if self.status == 0 {
            return "err.network";
        }
        if self.not_yet() {
            return "err.not_yet";
        }
        if self.missing() {
            return "missing";
        }
        match self.code.as_str() {
            c::FORBIDDEN => "err.forbidden",
            c::NOT_FOUND => "err.not_found",
            c::BAD_REQUEST => "err.bad_request",
            c::CONFLICT => "err.conflict",
            c::BACKEND_UNAVAILABLE => "err.backend",
            c::INTERNAL => "err.internal",
            _ if self.status == 401 => "err.unauth",
            _ => "err.other",
        }
    }
}

thread_local! {
    /// The session's CSRF token and whether the user is an administrator, asked once.
    static SESSION: std::cell::RefCell<Option<(String, bool)>> = const { std::cell::RefCell::new(None) };
}

/// The CSRF token and the administrator flag (`GET /api/v1/auth/session`; `again` asks anew).
pub async fn session(again: bool) -> Result<(String, bool), Err> {
    if !again && let Some(s) = SESSION.with(|c| c.borrow().clone()) {
        return Ok(s);
    }
    let text = request("GET", "/api/v1/auth/session", None).await?;
    let s: rynas_api_types::Session = serde_json::from_str(&text).map_err(|_| Err::network())?;
    let v = (s.csrf_token, s.user.role == rynas_api_types::Role::Admin);
    SESSION.with(|c| *c.borrow_mut() = Some(v.clone()));
    Ok(v)
}

/// One request, the answer's text; a body travels with the CSRF token.
async fn request(method: &str, url: &str, body: Option<(&str, &str)>) -> Result<String, Err> {
    let w = web_sys::window().ok_or_else(Err::network)?;
    let init = web_sys::RequestInit::new();
    init.set_method(method);
    init.set_credentials(web_sys::RequestCredentials::SameOrigin);
    if let Some((b, token)) = body {
        let h = web_sys::Headers::new().map_err(|_| Err::network())?;
        let _ = h.set("Content-Type", "application/json");
        let _ = h.set(rynas_api_types::CSRF_HEADER, token);
        init.set_headers(&h);
        init.set_body(&wasm_bindgen::JsValue::from_str(b));
    }
    let r = JsFuture::from(w.fetch_with_str_and_init(url, &init)).await.map_err(|_| Err::network())?;
    let r: web_sys::Response = r.dyn_into().map_err(|_| Err::network())?;
    let status = r.status();
    let text = match r.text() {
        Ok(p) => JsFuture::from(p).await.ok().and_then(|t| t.as_string()).unwrap_or_default(),
        Err(_) => String::new(),
    };
    if (200..300).contains(&status) {
        return Ok(text);
    }
    if status == 401 {
        unauth();
    }
    let e: Option<rynas_api_types::ApiError> = serde_json::from_str(&text).ok();
    Err(Err { status, code: e.as_ref().map(|e| e.code.clone()).unwrap_or_default(), message: e.map(|e| e.message).unwrap_or_default() })
}

/// A request with an optional JSON body; a stale CSRF token is asked again once.
async fn call_text(method: &str, url: &str, body: Option<String>) -> Result<String, Err> {
    match body {
        None => request(method, url, None).await,
        Some(b) => {
            let (token, _) = session(false).await?;
            match request(method, url, Some((&b, &token))).await {
                Err(e) if e.status == 403 && e.code == rynas_api_types::error_codes::CSRF => {
                    let (token, _) = session(true).await?;
                    request(method, url, Some((&b, &token))).await
                }
                r => r,
            }
        }
    }
}

/// A request whose answer is JSON (`()`-like answers: use [`send_empty`]).
pub async fn send<B: serde::Serialize, T: DeserializeOwned>(method: &str, url: &str, body: Option<&B>) -> Result<T, Err> {
    let b = match body {
        Some(b) => Some(serde_json::to_string(b).map_err(|_| Err::network())?),
        None if method != "GET" => Some("{}".to_string()),
        None => None,
    };
    let text = call_text(method, url, b).await?;
    serde_json::from_str(&text).map_err(|_| Err::network())
}

/// A request whose answer is empty (204).
pub async fn send_empty(method: &str, url: &str) -> Result<(), Err> {
    call_text(method, url, Some("{}".to_string())).await.map(|_| ())
}

/// `GET <BASE><path>`.
pub async fn sv_get<T: DeserializeOwned>(path: &str) -> Result<T, Err> {
    send::<(), T>("GET", &format!("{BASE}{path}"), None).await
}

/// `GET <BASE><path>` of an image, as an object URL of its bytes: shown without a second
/// request; revoke it (`web_sys::Url::revoke_object_url`) once it is no longer shown.
pub async fn sv_blob_url(path: &str) -> Result<String, Err> {
    let w = web_sys::window().ok_or_else(Err::network)?;
    let init = web_sys::RequestInit::new();
    init.set_method("GET");
    init.set_credentials(web_sys::RequestCredentials::SameOrigin);
    let r = JsFuture::from(w.fetch_with_str_and_init(&format!("{BASE}{path}"), &init)).await.map_err(|_| Err::network())?;
    let r: web_sys::Response = r.dyn_into().map_err(|_| Err::network())?;
    let status = r.status();
    if !(200..300).contains(&status) {
        if status == 401 {
            unauth();
        }
        return Err(Err { status, code: String::new(), message: String::new() });
    }
    let blob = JsFuture::from(r.blob().map_err(|_| Err::network())?).await.map_err(|_| Err::network())?;
    let blob: web_sys::Blob = blob.dyn_into().map_err(|_| Err::network())?;
    web_sys::Url::create_object_url_with_blob(&blob).map_err(|_| Err::network())
}

/// `GET` of another rynas API (`/api/v1/...`).
pub async fn api_get<T: DeserializeOwned>(url: &str) -> Result<T, Err> {
    send::<(), T>("GET", url, None).await
}

// --- V2: recordings (work package U) ------------------------------------------------------------

/// A request with a JSON body whose answer is not read (an empty 204 or a body the caller
/// does not need).
pub async fn send_ignore<B: serde::Serialize>(method: &str, url: &str, body: &B) -> Result<(), Err> {
    let b = serde_json::to_string(body).map_err(|_| Err::network())?;
    call_text(method, url, Some(b)).await.map(|_| ())
}
