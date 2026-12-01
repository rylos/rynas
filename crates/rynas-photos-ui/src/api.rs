//! Requests to the plugin through rynas-web (`/api/v1/plugins/photos/…`): the session cookie
//! travels with them; a 401 tells the shell that the session is over (window event
//! `rynas-photos:unauth`, the shell shows its sign-in).

use serde::de::DeserializeOwned;
use wasm_bindgen::JsCast;
use wasm_bindgen_futures::JsFuture;

/// Where the plugin's API is.
pub const BASE: &str = "/api/v1/plugins/photos";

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

/// `GET <BASE><path>` as JSON.
pub async fn get<T: DeserializeOwned>(path: &str) -> Result<T, Fail> {
    let init = web_sys::RequestInit::new();
    init.set_method("GET");
    init.set_credentials(web_sys::RequestCredentials::SameOrigin);
    let r = JsFuture::from(window().fetch_with_str_and_init(&format!("{BASE}{path}"), &init)).await.map_err(|_| Fail::Network)?;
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

/// URL of a thumbnail (`v`: the rendition version from the month).
pub fn thumb(id: i64, v: &str) -> String {
    format!("{BASE}/asset/{id}/thumb?v={v}")
}

/// URL of a preview (1440 px on the short side).
pub fn preview(id: i64, v: &str) -> String {
    format!("{BASE}/asset/{id}/preview?v={v}")
}

/// URL of the original file; `download` asks for it as an attachment.
pub fn original(id: i64, download: bool) -> String {
    if download { format!("{BASE}/asset/{id}/original?download=1") } else { format!("{BASE}/asset/{id}/original") }
}
