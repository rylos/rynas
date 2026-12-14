//! The Surveillance plugin's credentials and access list, rynasd's side (work package E of V1,
//! `docs/surveillance/01-architecture.md` §11): sealed per camera in `<state>/surveillance`,
//! never answered, delivered to the plugin's socket on change, at start, when the plugin starts
//! and on sync, pruned by its answer; the test before save goes to `internal/probe` and stores
//! nothing; the access list follows the users. The plugin is a stand-in on a Unix socket that
//! records what it gets.

use std::collections::{BTreeMap, BTreeSet};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::{Body, to_bytes};
use axum::extract::{Path as UrlPath, State};
use axum::http::{HeaderMap, Request, StatusCode, header};
use axum::routing::{get, post};
use axum::{Json, Router};
use rynas_api_types::surveillance::internal::{
    AccessFile, AccessUser, INTERNAL_PROBE, INTERNAL_SECRETS, INTERNAL_SYNC, ProbeRequest, SecretsAck, SecretsDelivery,
};
use rynas_api_types::surveillance::{Camera, CameraAddress, CameraSecretState, PLUGIN_USER, ProbeResult};
use rynasd::roles::AdminPolicy;
use rynasd::surveillance_plugin::{self as sp, Svc};
use serde_json::{Value, json};
use tower::ServiceExt;

const PW: &str = "Rynasd-Test-Pass-9042";
const PW2: &str = "Second-Test-Pass-1187";

/// What the stand-in plugin got, and the cameras it knows.
#[derive(Default)]
struct Fake {
    deliveries: Vec<SecretsDelivery>,
    probes: Vec<ProbeRequest>,
    syncs: u32,
    known: BTreeSet<u64>,
    /// The cameras' saved hosts (`GET cameras/{id}`), and who asked.
    hosts: BTreeMap<u64, String>,
    asked_by: Vec<String>,
}

async fn fake_camera(State(f): State<Shared>, headers: HeaderMap, UrlPath(id): UrlPath<u64>) -> Result<Json<Camera>, StatusCode> {
    let mut f = f.lock().unwrap();
    f.asked_by.push(headers.get("x-rynas-user").and_then(|v| v.to_str().ok()).unwrap_or("").to_string());
    let host = f.hosts.get(&id).cloned().ok_or(StatusCode::NOT_FOUND)?;
    Ok(Json(Camera { id, address: CameraAddress { host, http_port: 80, ..Default::default() }, ..Default::default() }))
}

type Shared = Arc<Mutex<Fake>>;

async fn fake_secrets(State(f): State<Shared>, Json(d): Json<SecretsDelivery>) -> Json<SecretsAck> {
    let mut f = f.lock().unwrap();
    let unknown = d.secrets.iter().map(|s| s.camera_id).filter(|id| !f.known.contains(id)).collect();
    f.deliveries.push(d);
    Json(SecretsAck { unknown })
}

async fn fake_probe(State(f): State<Shared>, Json(r): Json<ProbeRequest>) -> Json<ProbeResult> {
    let auth_ok = r.credentials.is_some();
    f.lock().unwrap().probes.push(r);
    Json(ProbeResult { reachable: true, auth_ok, ..Default::default() })
}

async fn fake_sync(State(f): State<Shared>) -> StatusCode {
    f.lock().unwrap().syncs += 1;
    StatusCode::ACCEPTED
}

/// The stand-in plugin on `socket`.
fn serve_fake(socket: &Path, fake: Shared) {
    std::fs::create_dir_all(socket.parent().unwrap()).unwrap();
    let l = tokio::net::UnixListener::bind(socket).unwrap();
    let app = Router::new()
        .route(INTERNAL_SECRETS, post(fake_secrets))
        .route(INTERNAL_PROBE, post(fake_probe))
        .route(INTERNAL_SYNC, post(fake_sync))
        .route("/v1/plugins/surveillance/cameras/{id}", get(fake_camera))
        .with_state(fake);
    tokio::spawn(async move { axum::serve(l, app).await });
}

fn groups(u: &str) -> Option<Vec<String>> {
    match u {
        "admin" => Some(vec!["rynas-admin".into()]),
        "bob" => Some(vec!["family".into()]),
        _ => None,
    }
}

/// The users the access list names (the test's stand-in for passwd and NSS).
static USERS: Mutex<Vec<&'static str>> = Mutex::new(Vec::new());

async fn call(app: &Router, method: &str, uri: &str, user: &str, body: Option<Value>, answers: &mut Vec<String>) -> (StatusCode, Value) {
    let req = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::CONTENT_TYPE, "application/json")
        .header("x-rynas-user", user)
        .body(body.map(|b| Body::from(b.to_string())).unwrap_or_default())
        .unwrap();
    let r = app.clone().oneshot(req).await.unwrap();
    let s = r.status();
    let b = to_bytes(r.into_body(), 1 << 20).await.unwrap();
    answers.push(String::from_utf8_lossy(&b).into_owned());
    (s, serde_json::from_slice(&b).unwrap_or(Value::Null))
}

fn mode(p: &Path) -> u32 {
    std::fs::metadata(p).unwrap().permissions().mode() & 0o777
}

async fn until(what: &str, f: impl Fn() -> bool) {
    for _ in 0..250 {
        if f() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("timed out waiting for {what}");
}

/// One process, one service (the routes use the one rynasd installs): the whole story in order.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn credentials_are_sealed_delivered_pruned_and_never_answered() {
    let d = tempfile::tempdir().unwrap();
    let (root, state) = (d.path().join("root"), d.path().join("state"));
    let paths = sp::Paths::new(&root);
    std::fs::create_dir_all(paths.manifest.parent().unwrap()).unwrap();
    std::fs::write(&paths.manifest, "id = \"surveillance\"\n").unwrap();
    *USERS.lock().unwrap() = vec!["admin", "bob"];
    let svc = Svc::new(&root, &state, AdminPolicy::new(vec!["rynas-admin".into()], groups))
        .unwrap()
        .with_user_lookup(|n| (n == PLUGIN_USER).then_some(990))
        .with_users(|a| {
            Ok(USERS.lock().unwrap().iter().map(|n| AccessUser { name: (*n).into(), groups: groups(n).unwrap_or_default(), admin: a.is_admin(n) }).collect())
        });
    let svc = sp::install(Arc::new(svc));
    let app = sp::router();
    let fake: Shared = Arc::default();
    fake.lock().unwrap().known = [7, 8].into();
    let mut answers = Vec::new();
    let secret = |id: u64| format!("/v1/surveillance/cameras/{id}/secret");

    // the plugin not running (no socket): stored, delivered later
    let (s, v) = call(&app, "PUT", &secret(7), "admin", Some(json!({"username": "cam-user", "password": PW})), &mut answers).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(serde_json::from_value::<CameraSecretState>(v).unwrap(), CameraSecretState { camera_id: 7, set: true, username: Some("cam-user".into()) });

    serve_fake(&paths.socket, fake.clone());

    // administrators only; bad input names the field
    let (s, _) = call(&app, "GET", &secret(7), "bob", None, &mut answers).await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    let (s, _) = call(&app, "PUT", &secret(7), "bob", Some(json!({"username": "x", "password": PW})), &mut answers).await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    let (s, v) = call(&app, "PUT", &secret(7), "admin", Some(json!({"username": "", "password": PW})), &mut answers).await;
    assert_eq!((s, v["field"].as_str()), (StatusCode::BAD_REQUEST, Some("username")), "{v}");
    let (s, v) = call(&app, "GET", &secret(9), "admin", None, &mut answers).await;
    assert_eq!((s, v["set"].as_bool()), (StatusCode::OK, Some(false)));

    // rynasd's start: the access list, then everything to the plugin
    svc.startup().await;
    let access = read_access(&paths.access);
    assert_eq!(access.revision, 1);
    assert_eq!(access.users.iter().map(|u| (u.name.as_str(), u.admin)).collect::<Vec<_>>(), vec![("admin", true), ("bob", false)]);
    assert_eq!(mode(&paths.access), 0o644);
    {
        let f = fake.lock().unwrap();
        assert_eq!(f.syncs, 1);
        let last = f.deliveries.last().unwrap();
        assert!(last.full);
        assert_eq!(last.secrets.iter().map(|s| (s.camera_id, s.username.as_str(), s.password.as_str())).collect::<Vec<_>>(), vec![(7, "cam-user", PW)]);
    }

    // a change: sealed (0600, no password in it) and delivered alone
    let (s, v) = call(&app, "PUT", &secret(8), "admin", Some(json!({"username": "viewer", "password": PW2})), &mut answers).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    {
        let f = fake.lock().unwrap();
        let last = f.deliveries.last().unwrap();
        assert!(!last.full);
        assert_eq!(last.secrets.iter().map(|s| (s.camera_id, s.password.as_str())).collect::<Vec<_>>(), vec![(8, PW2)]);
    }
    let file = state.join("surveillance").join("secrets.json");
    let raw = std::fs::read_to_string(&file).unwrap();
    assert!(!raw.contains(PW) && !raw.contains(PW2) && raw.contains("cam-user"), "{raw}");
    assert_eq!((mode(&file), mode(file.parent().unwrap())), (0o600, 0o700));

    // a camera the plugin does not have: refused, nothing kept
    let (s, _) = call(&app, "PUT", &secret(99), "admin", Some(json!({"username": "u", "password": PW})), &mut answers).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    let (_, v) = call(&app, "GET", &secret(99), "admin", None, &mut answers).await;
    assert_eq!(v["set"].as_bool(), Some(false));

    // test before save: to internal/probe, nothing stored
    let before = std::fs::read(&file).unwrap();
    let (s, v) = call(
        &app,
        "POST",
        "/v1/surveillance/cameras/test",
        "admin",
        Some(json!({"address": {"host": "192.0.2.10"}, "credentials": {"username": "probe-user", "password": PW}})),
        &mut answers,
    )
    .await;
    assert_eq!((s, v["reachable"].as_bool(), v["auth_ok"].as_bool()), (StatusCode::OK, Some(true), Some(true)), "{v}");
    {
        let f = fake.lock().unwrap();
        let p = f.probes.last().unwrap();
        let c = p.credentials.as_ref().unwrap();
        assert_eq!((p.address.host.as_str(), c.username.as_str(), c.password.as_str(), p.camera_id), ("192.0.2.10", "probe-user", PW, None));
    }
    assert_eq!(std::fs::read(&file).unwrap(), before, "a test stores nothing");
    // a saved camera without new credentials: its stored ones, at its saved address only (read
    // from the plugin as the asking administrator)
    fake.lock().unwrap().hosts.insert(8, "Cam8.lan".into());
    let (s, _) = call(&app, "POST", "/v1/surveillance/cameras/test", "admin", Some(json!({"address": {"host": "cam8.LAN"}, "camera_id": 8})), &mut answers).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(fake.lock().unwrap().probes.last().unwrap().credentials.as_ref().map(|c| c.password.clone()), Some(PW2.to_string()));
    assert_eq!(fake.lock().unwrap().asked_by.last().map(String::as_str), Some("admin"));
    // another host, port or scheme: the stored ones are never sent, new ones are asked for
    let probes = fake.lock().unwrap().probes.len();
    for addr in [json!({"host": "203.0.113.9"}), json!({"host": "cam8.lan", "http_port": 8080}), json!({"host": "cam8.lan", "https_port": 443})] {
        let (s, v) = call(&app, "POST", "/v1/surveillance/cameras/test", "admin", Some(json!({"address": addr, "camera_id": 8})), &mut answers).await;
        assert_eq!((s, v["field"].as_str()), (StatusCode::BAD_REQUEST, Some("credentials")), "{addr}: {v}");
    }
    assert_eq!(fake.lock().unwrap().probes.len(), probes, "nothing probed with the stored credentials");
    // with new credentials the new address is tested
    let (s, _) = call(
        &app,
        "POST",
        "/v1/surveillance/cameras/test",
        "admin",
        Some(json!({"address": {"host": "203.0.113.9"}, "camera_id": 8, "credentials": {"username": "new-user", "password": "typed-now"}})),
        &mut answers,
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(fake.lock().unwrap().probes.last().unwrap().credentials.as_ref().map(|c| c.username.clone()), Some("new-user".to_string()));
    // the plugin does not know the camera: its answer, nothing probed
    fake.lock().unwrap().hosts.clear();
    let (s, _) = call(&app, "POST", "/v1/surveillance/cameras/test", "admin", Some(json!({"address": {"host": "cam8.lan"}, "camera_id": 8})), &mut answers).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    assert_eq!(fake.lock().unwrap().probes.len(), probes + 1);
    let (s, _) = call(&app, "POST", "/v1/surveillance/cameras/test", "bob", Some(json!({"address": {"host": "h"}})), &mut answers).await;
    assert_eq!(s, StatusCode::FORBIDDEN);

    // the plugin restarted and camera 8 was deleted meanwhile: full delivery, 8 dropped
    fake.lock().unwrap().known = [7].into();
    let syncs = fake.lock().unwrap().syncs;
    svc.plugin_started().await;
    {
        let f = fake.lock().unwrap();
        assert_eq!(f.syncs, syncs + 1, "the access list is announced again");
        let last = f.deliveries.last().unwrap();
        assert!(last.full);
        assert_eq!(last.secrets.iter().map(|s| s.camera_id).collect::<Vec<_>>(), vec![7, 8]);
    }
    let (_, v) = call(&app, "GET", &secret(8), "admin", None, &mut answers).await;
    assert_eq!(v["set"].as_bool(), Some(false), "pruned by the plugin's answer");

    // users changed: the access list follows
    let rev = read_access(&paths.access).revision;
    assert_eq!(rev, 2, "written again when the plugin started");
    USERS.lock().unwrap().push("carol");
    sp::config_changed(&["users".to_string()]);
    until("the access list", || read_access_opt(&paths.access).is_some_and(|a| a.revision == rev + 1)).await;
    assert!(read_access(&paths.access).users.iter().any(|u| u.name == "carol"));
    sp::config_changed(&["shares".to_string()]);

    // removed: delivered as a removal
    let (s, v) = call(&app, "DELETE", &secret(7), "admin", None, &mut answers).await;
    assert_eq!((s, v["set"].as_bool()), (StatusCode::OK, Some(false)));
    assert_eq!(fake.lock().unwrap().deliveries.last().unwrap().removed, vec![7]);

    // sync: access list and an (empty) full delivery
    let n = fake.lock().unwrap().deliveries.len();
    let (s, _) = call(&app, "POST", "/v1/surveillance/sync", "admin", None, &mut answers).await;
    assert_eq!(s, StatusCode::NO_CONTENT);
    {
        let f = fake.lock().unwrap();
        assert_eq!(f.deliveries.len(), n + 1);
        assert!(f.deliveries.last().unwrap().full && f.deliveries.last().unwrap().secrets.is_empty());
    }
    assert_eq!(read_access(&paths.access).revision, rev + 2);

    // the password is in no answer and in no file rynasd wrote
    for a in &answers {
        assert!(!a.contains(PW) && !a.contains(PW2), "an answer carries a password: {a}");
    }
    for p in walk(d.path()) {
        let b = std::fs::read(&p).unwrap();
        for pw in [PW, PW2] {
            assert!(!b.windows(pw.len()).any(|w| w == pw.as_bytes()), "{} carries a password", p.display());
        }
    }

    // not installed: 409
    std::fs::remove_file(&paths.manifest).unwrap();
    let (s, v) = call(&app, "GET", &secret(7), "admin", None, &mut answers).await;
    assert_eq!((s, v["code"].as_str()), (StatusCode::CONFLICT, Some("plugin_not_installed")));
}

/// The service's own user list (not a test's): with no NAS user at all the access list is
/// still written, naming root as an administrator.
#[tokio::test]
async fn the_access_list_is_written_without_nas_users() {
    let d = tempfile::tempdir().unwrap();
    let (root, state) = (d.path().join("root"), d.path().join("state"));
    let paths = sp::Paths::new(&root);
    std::fs::create_dir_all(paths.manifest.parent().unwrap()).unwrap();
    std::fs::write(&paths.manifest, "id = \"surveillance\"\n").unwrap();
    std::fs::create_dir_all(root.join("etc")).unwrap();
    std::fs::write(root.join("etc/passwd"), "root:x:0:0:root:/root:/bin/bash\ndaemon:x:1:1::/usr/sbin:/usr/sbin/nologin\n").unwrap();
    let svc = Svc::new(&root, &state, AdminPolicy::new(vec!["rynas-admin".into()], groups)).unwrap().with_user_lookup(|n| (n == PLUGIN_USER).then_some(990));
    svc.startup().await;
    let access = read_access(&paths.access);
    assert_eq!(access.users.iter().map(|u| (u.name.as_str(), u.admin)).collect::<Vec<_>>(), vec![("root", true)]);
    // no passwd at all: the same
    std::fs::remove_file(root.join("etc/passwd")).unwrap();
    svc.refresh_access().await.unwrap();
    let again = read_access(&paths.access);
    assert_eq!((again.revision, again.users.len()), (access.revision + 1, 1));
}

fn read_access_opt(p: &Path) -> Option<AccessFile> {
    serde_json::from_slice(&std::fs::read(p).ok()?).ok()
}

fn read_access(p: &Path) -> AccessFile {
    read_access_opt(p).expect("the access list")
}

/// Every regular file below `dir`.
fn walk(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for e in std::fs::read_dir(dir).unwrap() {
        let p = e.unwrap().path();
        let t = std::fs::symlink_metadata(&p).unwrap().file_type();
        if t.is_dir() {
            out.extend(walk(&p));
        } else if t.is_file() {
            out.push(p);
        }
    }
    out
}
