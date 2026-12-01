//! Optional plugins through rynas-web: the list from the manifests, the forward to the
//! plugin's socket with the session user, 404 `plugin_not_installed` without the socket. The
//! plugin is a stub on a Unix socket here; rynas-photosd has its own tests.

mod common;

use std::sync::Arc;

use axum::extract::Request as AxumRequest;
use axum::http::StatusCode;
use axum::routing::any;
use common::{FakeAuth, build_with_rynasd, plugins_dir};
use rynas_api_types::error_codes;
use rynas_web::hardware::NoProvider;
use serde_json::{Value, json};

async fn stub(req: AxumRequest) -> axum::Json<Value> {
    let user = req.headers().get("x-rynas-user").and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
    axum::Json(json!({ "path": req.uri().path(), "query": req.uri().query(), "user": user }))
}

#[tokio::test]
async fn plugins_listed_and_forwarded_with_the_session_user() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("rynasd.sock");
    let plugins = plugins_dir(&socket);
    std::fs::create_dir_all(plugins.join("run")).unwrap();
    std::fs::create_dir_all(plugins.join("share/photos")).unwrap();
    std::fs::write(plugins.join("share/photos/manifest.toml"), "id = \"photos\"\nname = \"Photos\"\napi = 1\n").unwrap();
    let app = build_with_rynasd(Arc::new(NoProvider), Arc::new(FakeAuth), socket);

    // no session: 401 like every route
    let r = app.get("/api/v1/plugins", &Default::default()).await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);
    let creds = app.login().await;

    // installed (manifest) but its socket is not there yet
    let r = app.get("/api/v1/plugins", &creds).await;
    assert_eq!(r.status, StatusCode::OK);
    let v: Value = r.json();
    assert_eq!(v, json!({ "plugins": [{ "id": "photos", "name": "Photos", "version": "", "available": false, "compatible": true, "ui": null }] }));
    let r = app.get("/api/v1/plugins/photos/status", &creds).await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
    assert_eq!(r.json::<Value>()["code"], error_codes::PLUGIN_NOT_INSTALLED);
    // ids that could leave the folder never reach the file system
    for bad in ["/api/v1/plugins/..%2Fx/status", "/api/v1/plugins/Photos/status", "/api/v1/plugins/a.b/status"] {
        let r = app.get(bad, &creds).await;
        assert_eq!(r.status, StatusCode::NOT_FOUND, "{bad}");
    }

    let listener = tokio::net::UnixListener::bind(plugins.join("run/photos.sock")).unwrap();
    tokio::spawn(async move {
        axum::serve(listener, axum::Router::new().route("/v1/plugins/photos/{*r}", any(stub))).await.unwrap();
    });
    let r = app.get("/api/v1/plugins/photos/libraries?space=mine", &creds).await;
    assert_eq!(r.status, StatusCode::OK, "{}", String::from_utf8_lossy(&r.body));
    assert_eq!(r.json::<Value>(), json!({ "path": "/v1/plugins/photos/libraries", "query": "space=mine", "user": "admin" }));
    let r = app.get("/api/v1/plugins", &creds).await;
    assert_eq!(r.json::<Value>()["plugins"][0]["available"], true);
    // another id: no socket, not installed
    let r = app.get("/api/v1/plugins/other/status", &creds).await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
}
