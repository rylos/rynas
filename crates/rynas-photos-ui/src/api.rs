//! Requests to the plugin through rynas-web (`/api/v1/plugins/photos/…`): the session cookie
//! travels with them; a 401 tells the shell that the session is over (window event
//! `rynas-photos:unauth`, the shell shows its sign-in).

use serde::Serialize;
use serde::de::DeserializeOwned;
use wasm_bindgen::JsCast;
use wasm_bindgen_futures::JsFuture;

/// Where the plugin's API is.
pub const BASE: &str = "/api/v1/plugins/photos";

thread_local! {
    /// The API this page talks to: [`BASE`], or a public link's (`/api/v1/public/photos/<key>`).
    static NOW: std::cell::RefCell<String> = std::cell::RefCell::new(BASE.to_string());
}

/// The API this page talks to.
pub fn base() -> String {
    NOW.with(|b| b.borrow().clone())
}

/// A public link's page: its API instead of the signed-in one.
pub fn set_base(b: String) {
    NOW.with(|n| *n.borrow_mut() = b);
}

thread_local! {
    /// Where a photo open over the grid has its address: `/photos/asset/`, or a public link's
    /// `/s/<key>/asset/`.
    static ASSETS: std::cell::RefCell<String> = std::cell::RefCell::new("/photos/asset/".to_string());
}

/// The address of photo `id` open over the grid.
pub fn asset_href(id: i64) -> String {
    ASSETS.with(|a| format!("{}{id}", a.borrow()))
}

/// The start of a photo's address.
pub fn asset_prefix() -> String {
    ASSETS.with(|a| a.borrow().clone())
}

/// A public link's page: its photos' addresses below the page's.
pub fn set_asset_prefix(p: String) {
    ASSETS.with(|a| *a.borrow_mut() = p);
}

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

fn window() -> web_sys::Window {
    web_sys::window().expect("a window")
}

/// Tells the shell that the session is over.
pub fn unauth() {
    if let Ok(e) = web_sys::Event::new("rynas-photos:unauth") {
        let _ = window().dispatch_event(&e);
    }
}

/// Asks the shell for its dialog with the RyNAS Photos app for Android.
pub fn android_app() {
    if let Ok(e) = web_sys::Event::new("rynas-photos:android-app") {
        let _ = window().dispatch_event(&e);
    }
}

/// `GET <BASE><path>` as JSON.
pub async fn get<T: DeserializeOwned>(path: &str) -> Result<T, Fail> {
    send("GET", &format!("{}{path}", base()), None).await
}

/// `POST <BASE><path>` with a JSON body, the answer as JSON.
pub async fn post<B: Serialize, T: DeserializeOwned>(path: &str, body: &B) -> Result<T, Fail> {
    send("POST", &format!("{}{path}", base()), Some(serde_json::to_string(body).map_err(|_| Fail::Network)?)).await
}

/// `GET` of another rynas API (`/api/v1/...`) as JSON.
pub async fn get_api<T: DeserializeOwned>(url: &str) -> Result<T, Fail> {
    send("GET", url, None).await
}

/// `POST` to another rynas API (`/api/v1/...`) with a JSON body.
pub async fn post_api<B: Serialize, T: DeserializeOwned>(url: &str, body: &B) -> Result<T, Fail> {
    send("POST", url, Some(serde_json::to_string(body).map_err(|_| Fail::Network)?)).await
}

/// `POST` to another rynas API (`/api/v1/...`) with a body sent as it is (a file's text).
pub async fn post_api_text<T: DeserializeOwned>(url: &str, text: String) -> Result<T, Fail> {
    send("POST", url, Some(text)).await
}

/// `PATCH <BASE><path>` with a JSON body.
pub async fn patch<B: Serialize, T: DeserializeOwned>(path: &str, body: &B) -> Result<T, Fail> {
    let b = serde_json::to_string(body).map_err(|_| Fail::Network)?;
    send("PATCH", &format!("{}{path}", base()), Some(b)).await
}

/// `PUT <BASE><path>` with a JSON body.
pub async fn put<B: Serialize, T: DeserializeOwned>(path: &str, body: &B) -> Result<T, Fail> {
    let b = serde_json::to_string(body).map_err(|_| Fail::Network)?;
    send("PUT", &format!("{}{path}", base()), Some(b)).await
}

/// `POST <base><path>` without a session (a public link's password): no CSRF token, an empty
/// answer.
pub async fn post_anon<B: Serialize>(path: &str, body: &B) -> Result<(), Fail> {
    let b = serde_json::to_string(body).map_err(|_| Fail::Network)?;
    raw("POST", &format!("{}{path}", base()), Some((&b, String::new()))).await.map(|_| ())
}

/// `POST <base><path>` with a body that is JSON already (a file the user picked).
pub async fn post_json_text<T: DeserializeOwned>(path: &str, text: String) -> Result<T, Fail> {
    send("POST", &format!("{}{path}", base()), Some(text)).await
}

/// `DELETE <BASE><path>` (an empty answer).
pub async fn delete(path: &str) -> Result<(), Fail> {
    let url = format!("{}{path}", base());
    // with a body only to carry the CSRF token, as every request that changes something
    let b = String::from("{}");
    match raw("DELETE", &url, Some((&b, csrf(false).await?))).await {
        Err(Fail::Status(403)) => raw("DELETE", &url, Some((&b, csrf(true).await?))).await.map(|_| ()),
        r => r.map(|_| ()),
    }
}

thread_local! {
    /// The session's CSRF token, asked once (`GET /api/v1/auth/session`); the shell keeps its
    /// own copy, this bundle has no access to it.
    static CSRF: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
}

/// The token every change needs in `X-CSRF-Token`.
async fn csrf(again: bool) -> Result<String, Fail> {
    if !again && let Some(t) = CSRF.with(|c| c.borrow().clone()) {
        return Ok(t);
    }
    let text = raw("GET", "/api/v1/auth/session", None).await?;
    let s: rynas_api_types::Session = serde_json::from_str(&text).map_err(|_| Fail::Network)?;
    CSRF.with(|c| *c.borrow_mut() = Some(s.csrf_token.clone()));
    Ok(s.csrf_token)
}

async fn send<T: DeserializeOwned>(method: &str, url: &str, body: Option<String>) -> Result<T, Fail> {
    let text = match &body {
        None => raw(method, url, None).await?,
        Some(b) => match raw(method, url, Some((b, csrf(false).await?))).await {
            // a token of a session renewed meanwhile: asked again, once
            Err(Fail::Status(403)) => raw(method, url, Some((b, csrf(true).await?))).await?,
            r => r?,
        },
    };
    serde_json::from_str(&text).map_err(|_| Fail::Network)
}

/// One request; the answer's text.
async fn raw(method: &str, url: &str, body: Option<(&String, String)>) -> Result<String, Fail> {
    let init = web_sys::RequestInit::new();
    init.set_method(method);
    init.set_credentials(web_sys::RequestCredentials::SameOrigin);
    if let Some((b, token)) = body {
        let h = web_sys::Headers::new().map_err(|_| Fail::Network)?;
        let _ = h.set("Content-Type", "application/json");
        let _ = h.set(rynas_api_types::CSRF_HEADER, &token);
        init.set_headers(&h);
        init.set_body(&wasm_bindgen::JsValue::from_str(b));
    }
    let r = JsFuture::from(window().fetch_with_str_and_init(url, &init)).await.map_err(|_| Fail::Network)?;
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
    Ok(text.as_string().unwrap_or_default())
}

/// The status `url` would be answered with (`HEAD`); `None` without an answer.
pub async fn head(url: &str) -> Option<u16> {
    let init = web_sys::RequestInit::new();
    init.set_method("HEAD");
    init.set_credentials(web_sys::RequestCredentials::SameOrigin);
    let r = JsFuture::from(window().fetch_with_str_and_init(url, &init)).await.ok()?;
    r.dyn_into::<web_sys::Response>().ok().map(|r| r.status())
}

/// URL of a thumbnail (`v`: the rendition version from the month).
pub fn thumb(id: i64, v: &str) -> String {
    format!("{}/asset/{id}/thumb?v={v}", base())
}

/// URL of a preview (1440 px on the short side).
pub fn preview(id: i64, v: &str) -> String {
    format!("{}/asset/{id}/preview?v={v}", base())
}

/// URL of a video's hover preview (a few silent seconds, made by the NAS on the first request).
pub fn hover(id: i64, v: &str) -> String {
    format!("{}/asset/{id}/hover?v={v}", base())
}

/// URL of the clip of a live or motion photo.
pub fn motion(id: i64) -> String {
    format!("{}/asset/{id}/motion", base())
}

/// URL of a video's playable copy (made by the NAS for a browser that cannot play the original).
pub fn play(id: i64) -> String {
    format!("{}/asset/{id}/play", base())
}

/// Waits `ms` milliseconds.
pub async fn sleep_ms(ms: i32) {
    let p = js_sys::Promise::new(&mut |res, _| {
        if let Some(w) = web_sys::window() {
            let _ = w.set_timeout_with_callback_and_timeout_and_arguments_0(&res, ms);
        }
    });
    let _ = JsFuture::from(p).await;
}

/// URL of the original file; `download` asks for it as an attachment.
pub fn original(id: i64, download: bool) -> String {
    if download { format!("{}/asset/{id}/original?download=1", base()) } else { format!("{}/asset/{id}/original", base()) }
}

/// URL of a zip of several photos' originals (stacks whole).
pub fn download(ids: &[i64]) -> String {
    let list: Vec<String> = ids.iter().map(i64::to_string).collect();
    format!("{}/assets/download?ids={}", base(), list.join(","))
}

/// Starts downloading `url` as a file, without leaving the page.
pub fn save(url: &str) {
    if let Some(doc) = window().document()
        && let Ok(a) = doc.create_element("a")
    {
        let _ = a.set_attribute("href", url);
        let _ = a.set_attribute("download", "");
        if let Some(a) = a.dyn_ref::<web_sys::HtmlElement>() {
            a.click();
        }
    }
}
