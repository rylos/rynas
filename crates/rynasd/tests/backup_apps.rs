//! B2 app restores (package C): the routes of an app version as rynas-web forwards them.
//!
//! The restore itself is tested where its pieces are reachable: the unit tests of
//! `restic_backup::app_restore` (plan, versions, mapping) and its end-to-end test with the
//! real worker and Docker (`a_stack_with_a_database_restores_on_a_clean_nas_and_starts`,
//! ignored without Docker: `RYNAS_TEST_WORKER=<rynas-backup-worker> cargo test -p rynasd --lib
//! a_stack_with_a_database -- --ignored`).

use axum::body::Body;
use axum::http::{Request, StatusCode};
use rynas_api_types::error_codes;
use serde_json::{Value, json};
use tower::ServiceExt;

async fn call(method: &str, uri: &str, body: Option<Value>) -> (StatusCode, Value) {
    let req = Request::builder()
        .method(method)
        .uri(uri)
        .header(rynas_auth::ipc::USER_HEADER, "admin")
        .header("content-type", "application/json")
        .body(body.map_or_else(Body::empty, |b| Body::from(b.to_string())))
        .unwrap();
    let r = rynasd::restic_backup::router(None).oneshot(req).await.unwrap();
    let status = r.status();
    let bytes = http_body_util::BodyExt::collect(r.into_body()).await.unwrap().to_bytes();
    (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

/// The four routes exist with their methods; without the backup service they say so
/// (not 404 or 405, which would mean a route rynas-web forwards is missing).
#[tokio::test]
async fn the_app_restore_routes_are_there() {
    let restore = json!({"snapshot": "0123abcd", "database": "dumps", "volume": "vol2"});
    for (method, uri, body) in [
        ("GET", "/v1/backup/restic/jobs/apps/apps", None),
        ("GET", "/v1/backup/restic/jobs/apps/apps/immich/manifest?snapshot=0123abcd", None),
        ("POST", "/v1/backup/restic/jobs/apps/apps/immich/plan", Some(restore.clone())),
        ("POST", "/v1/backup/restic/jobs/apps/apps/immich/restore", Some(restore.clone())),
    ] {
        let (status, v) = call(method, uri, body).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{method} {uri}: {v}");
        assert_eq!(v["code"], error_codes::BACKEND_UNAVAILABLE, "{method} {uri}");
    }
    for (method, uri) in [
        ("POST", "/v1/backup/restic/jobs/apps/apps"),
        ("GET", "/v1/backup/restic/jobs/apps/apps/immich/plan"),
        ("GET", "/v1/backup/restic/jobs/apps/apps/immich/restore"),
    ] {
        let (status, _) = call(method, uri, None).await;
        assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED, "{method} {uri}");
    }
}
