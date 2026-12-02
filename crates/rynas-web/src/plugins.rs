//! Optional plugins (`docs/photos/01-architecture.md` §1, [`rynas_api_types::plugins`]): a
//! plugin package brings its own daemon, socket-activated on
//! `/run/rynas/plugins/<id>.sock`, and a manifest in `/usr/share/rynas/plugins/<id>/`.
//!
//! - `GET /api/v1/plugins`: the installed manifests ([`PluginList`]).
//! - `/api/v1/plugins/<id>/…`: forwarded to that socket as `/v1/plugins/<id>/…` with the
//!   session user (`x-rynas-user`), streaming both ways like the file manager
//!   ([`crate::files`]); 404 [`error_codes::PLUGIN_NOT_INSTALLED`] without the socket.
//!
//! Open to every signed-in user: the plugin decides what each one may see, from the user it
//! is given. Session and CSRF checks have already run ([`crate::auth::require_session`]),
//! and so has the check of the routes a paired device may not use.
//!
//! The socket is trusted only when its server is root or rynas-web's own uid
//! ([`RynasdClient`]'s check): a socket activated by systemd belongs to root, and the folder
//! is root's, so only root can put a socket there. Not installed costs nothing: no process,
//! one `stat` per request.

use std::path::{Path, PathBuf};

use axum::body::Body;
use axum::extract::{Path as UrlPath, Request, State};
use axum::http::{HeaderName, StatusCode, header};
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

/// Where the plugins' sockets and manifests are.
#[derive(Debug, Clone)]
pub struct Plugins {
    run_dir: PathBuf,
    share_dir: PathBuf,
}

impl Default for Plugins {
    fn default() -> Self {
        Self::new(RUN_DIR, SHARE_DIR)
    }
}

impl Plugins {
    pub fn new(run_dir: impl Into<PathBuf>, share_dir: impl Into<PathBuf>) -> Self {
        Self { run_dir: run_dir.into(), share_dir: share_dir.into() }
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
    let (parts, body) = req.into_parts();
    let declared = parts.headers.get(header::CONTENT_LENGTH).and_then(|v| v.to_str().ok()).and_then(|v| v.parse::<u64>().ok());
    if declared.is_some_and(|n| n > MAX_BODY as u64) {
        return Error::new(StatusCode::PAYLOAD_TOO_LARGE, error_codes::PAYLOAD_TOO_LARGE, format!("request body over {MAX_BODY} bytes")).into_response();
    }
    // inside the /api/v1 nest the path is relative: /plugins/photos/status -> /v1/plugins/photos/status
    let target = match parts.uri.query() {
        Some(q) => format!("/v1{}?{q}", parts.uri.path()),
        None => format!("/v1{}", parts.uri.path()),
    };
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

/// The Photos plugin's public links (D-PH-LINK), outside the session: the page `/s/<key>` and
/// its API `/api/v1/public/photos/<key>/…`, forwarded without a user (the plugin checks the key,
/// the link's end and its password). Only GET and POST, small bodies, a link's own cookie as a
/// header; the session cookie never goes.
pub fn public_routes() -> Router<AppState> {
    Router::new().route("/public/photos/{key}/{*rest}", any(forward_public))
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

    fn manifest(dir: &Path, folder: &str, text: &str) {
        std::fs::create_dir_all(dir.join(folder)).unwrap();
        std::fs::write(dir.join(folder).join("manifest.toml"), text).unwrap();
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
