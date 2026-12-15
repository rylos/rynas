//! B3 package A: the cloud-drive sign-in through rynasd's routes, with a fake OAuth provider
//! on the loopback (port 18700) and rclone's `local` backend for the backups. Never a real
//! account.
//!
//! Needs rclone (1.60 or newer): `RCLONE=<path to rclone>`; without it every test says so and
//! passes. The job run also needs the worker: `RYNAS_TEST_WORKER=<rynas-backup-worker>`
//! (skipped with a message without it). rclone's sign-in port (53682) is fixed: the tests
//! run one at a time.

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode, header};
use base64::Engine;
use rynas_api_types::backup::*;
use rynas_api_types::{ApiError, TaskStarted, TaskStatus, error_codes};
use rynas_btrfs::{MemorySnapshots, SnapshotsDomain};
use rynas_config::{Config, ConfigOptions, MemorySystem};
use rynas_notify::MemoryNotifier;
use rynas_scheduler::SchedulerDomain;
use rynas_scheduler::history::History;
use rynas_scheduler::probe::FakeProbe;
use rynas_scheduler::units::Paths;
use rynas_services::{MemoryAccounts, MemoryShares, SharesDomain, UsersDomain};
use rynas_tasks::{TaskConfig, TaskManager};
use rynasd::ops::Ops;
use rynasd::protection::Protection;
use rynasd::restic_backup::ResticSvc;
use rynasd::roles::AdminPolicy;
use serde_json::{Value, json};
use tower::ServiceExt;

const FAKE_PORT: u16 = 18700;
const TOKEN_ACCESS: &str = "fake-access-7f3a91";
const TOKEN_REFRESH: &str = "fake-refresh-c42b07";
const CLIENT_SECRET: &str = "own-secret-9d1e55";

/// One test at a time (rclone's fixed port, the sessions are the process').
static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

// ---- what tracing writes, to look for secrets ----

#[derive(Clone, Default)]
struct Captured(Arc<Mutex<Vec<u8>>>);

impl Write for Captured {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn tracing_output() -> &'static Captured {
    static C: OnceLock<Captured> = OnceLock::new();
    C.get_or_init(|| {
        let c = Captured::default();
        let w = c.clone();
        let _ = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::TRACE)
            .with_writer(move || w.clone())
            .try_init();
        c
    })
}

// ---- the fake OAuth provider ----

#[derive(Default)]
struct Seen {
    /// `client_id` of each `/authorize`.
    client_ids: Vec<String>,
    /// The bodies of `/token`.
    token_bodies: Vec<String>,
    /// `/authorize` answers `error=access_denied`.
    deny: bool,
}

fn seen() -> &'static Mutex<Seen> {
    static S: OnceLock<Mutex<Seen>> = OnceLock::new();
    S.get_or_init(Default::default)
}

fn query_value(q: &str, k: &str) -> Option<String> {
    q.split('&').find_map(|p| {
        let (a, b) = p.split_once('=')?;
        (a == k).then(|| b.to_string())
    })
}

fn decode(s: &str) -> String {
    let mut out = Vec::new();
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            out.push(u8::from_str_radix(&s[i + 1..i + 3], 16).unwrap());
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8(out).unwrap()
}

/// `/authorize` → 302 to the `redirect_uri` with a code and the state; `/token` → a token.
fn fake_provider() {
    static STARTED: OnceLock<()> = OnceLock::new();
    STARTED.get_or_init(|| {
        let l = TcpListener::bind(("127.0.0.1", FAKE_PORT)).expect("port 18700 for the fake provider");
        std::thread::spawn(move || {
            for c in l.incoming().flatten() {
                let _ = serve(c);
            }
        });
    });
}

fn serve(mut c: std::net::TcpStream) -> std::io::Result<()> {
    let mut r = BufReader::new(c.try_clone()?);
    let mut line = String::new();
    r.read_line(&mut line)?;
    let target = line.split_whitespace().nth(1).unwrap_or("/").to_string();
    let mut len = 0usize;
    loop {
        let mut h = String::new();
        r.read_line(&mut h)?;
        if h.trim().is_empty() {
            break;
        }
        if let Some((k, v)) = h.split_once(':')
            && k.eq_ignore_ascii_case("content-length")
        {
            len = v.trim().parse().unwrap_or(0);
        }
    }
    let mut body = vec![0; len];
    r.read_exact(&mut body)?;
    let (path, q) = target.split_once('?').unwrap_or((&target, ""));
    let answer = if path == "/authorize" {
        let mut s = seen().lock().unwrap();
        s.client_ids.push(query_value(q, "client_id").map(|v| decode(&v)).unwrap_or_default());
        let to = decode(&query_value(q, "redirect_uri").unwrap_or_default());
        let state = query_value(q, "state").unwrap_or_default();
        let loc = if s.deny {
            format!("{to}?error=access_denied&state={state}")
        } else {
            format!("{to}?code=fake-code-1&state={state}")
        };
        format!("HTTP/1.1 302 Found\r\nLocation: {loc}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
    } else if path == "/token" {
        seen().lock().unwrap().token_bodies.push(String::from_utf8_lossy(&body).into_owned());
        let t = json!({"access_token": TOKEN_ACCESS, "token_type": "Bearer", "refresh_token": TOKEN_REFRESH, "expires_in": 3600})
            .to_string();
        format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{t}",
            t.len()
        )
    } else {
        "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".into()
    };
    c.write_all(answer.as_bytes())
}

// ---- the service ----

fn rclone() -> Option<PathBuf> {
    match std::env::var_os("RCLONE") {
        Some(p) if Path::new(&p).is_file() => Some(PathBuf::from(p)),
        _ => {
            eprintln!("SKIPPED: set RCLONE=<path to rclone 1.60 or newer> to run the cloud sign-in tests");
            None
        }
    }
}

struct Env {
    dir: tempfile::TempDir,
    app: axum::Router,
    config: Arc<Config>,
    ops: Arc<Ops>,
    svc: Arc<ResticSvc>,
}

fn env(rclone: &Path, worker: Option<PathBuf>) -> Env {
    let _ = tracing_output();
    fake_provider();
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("root");
    std::fs::create_dir_all(&root).unwrap();
    let acc = Arc::new(MemoryAccounts::new());
    let snapshots = Arc::new(SnapshotsDomain::new(Arc::new(MemorySnapshots::new())));
    let scheduler = Arc::new(SchedulerDomain::new(Paths::default(), Arc::new(|_: &str| None)));
    let config = Arc::new(
        Config::open(
            ConfigOptions::new(dir.path().join("state"), &root),
            Arc::new(MemorySystem::new("nas")),
            vec![
                Arc::new(UsersDomain::new(acc.clone())),
                Arc::new(SharesDomain::new(Arc::new(MemoryShares::new()), acc)),
                snapshots.clone(),
                scheduler.clone(),
                Arc::new(rynas_backup::BackupDomain),
            ],
        )
        .unwrap(),
    );
    let tasks = TaskManager::new(dir.path().join("tasks"), "nas", TaskConfig::default()).unwrap();
    let mut ops = Ops::new(config.clone(), tasks);
    ops.admins = AdminPolicy::new(vec!["rynas-admin".into()], |u| match u {
        "admin" | "admin2" => Some(vec!["rynas-admin".into()]),
        _ => None,
    });
    let ops = Arc::new(ops);
    let prot = Arc::new(Protection::new(
        ops.clone(),
        scheduler,
        snapshots,
        Arc::new(FakeProbe::default()),
        Arc::new(History::open(&dir.path().join("scheduler.db")).unwrap()),
        Arc::new(MemoryNotifier::default()),
        dir.path().join("state"),
    ));
    let exe = worker.unwrap_or_else(|| PathBuf::from("/nonexistent/rynas-backup-worker"));
    let svc = ResticSvc::new(
        prot,
        rynas_backup::Launch::Direct { exe },
        true,
        dir.path().join("state/notify"),
        "nas",
    );
    rynas_backup::cloud::set_test_hooks(Some(rynas_backup::cloud::TestHooks {
        rclone: Some(rclone.to_path_buf()),
        options: vec![
            ("auth_url".into(), format!("http://127.0.0.1:{FAKE_PORT}/authorize")),
            ("token_url".into(), format!("http://127.0.0.1:{FAKE_PORT}/token")),
        ],
        extra_config: "[rynas-local]\ntype = local\n".into(),
        ttl_s: None,
    }));
    let app = rynasd::restic_backup::router(Some(svc.clone()));
    Env { dir, app, config, ops, svc }
}

async fn call_as(e: &Env, user: &str, method: &str, uri: &str, body: Option<Value>) -> (StatusCode, Value) {
    let req = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::CONTENT_TYPE, "application/json")
        .header(rynas_auth::ipc::USER_HEADER, user)
        .body(body.map(|b| Body::from(b.to_string())).unwrap_or_default())
        .unwrap();
    let r = e.app.clone().oneshot(req).await.unwrap();
    let s = r.status();
    let b = to_bytes(r.into_body(), 4 << 20).await.unwrap();
    (s, serde_json::from_slice(&b).unwrap_or(Value::Null))
}

async fn call(e: &Env, method: &str, uri: &str, body: Option<Value>) -> (StatusCode, Value) {
    call_as(e, "admin", method, uri, body).await
}

fn code(v: &Value) -> String {
    serde_json::from_value::<ApiError>(v.clone()).map(|e| e.code).unwrap_or_default()
}

async fn start(e: &Env, user: &str, body: Value) -> CloudSignIn {
    let (s, v) = call_as(e, user, "POST", "/v1/backup/cloud/signin", Some(body)).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    serde_json::from_value(v).unwrap()
}

fn open_link(si: &CloudSignIn) -> String {
    match &si.step {
        CloudSignInStep::OpenLink { url } => url.clone(),
        other => panic!("not open_link: {other:?}"),
    }
}

/// What a browser does with the provider's page: "allow", then the provider's redirect,
/// which is not followed (nothing listens there on the user's machine).
async fn browser(url: &str) -> String {
    assert!(url.starts_with(&format!("http://127.0.0.1:{FAKE_PORT}/authorize?")), "{url}");
    let c = reqwest::Client::builder().redirect(reqwest::redirect::Policy::none()).no_proxy().build().unwrap();
    let r = c.get(url).send().await.unwrap();
    assert_eq!(r.status(), 302);
    r.headers()[reqwest::header::LOCATION].to_str().unwrap().to_string()
}

async fn redirect(e: &Env, id: &str, url: &str) -> (StatusCode, Value) {
    call(e, "POST", &format!("/v1/backup/cloud/signin/{id}/redirect"), Some(json!({"url": url}))).await
}

/// rclone's sign-in port answers no more (rclone stopped).
async fn port_free() -> bool {
    for _ in 0..100 {
        if tokio::net::TcpStream::connect(("127.0.0.1", RCLONE_REDIRECT_PORT)).await.is_err() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    false
}

/// A whole sign-in: open the link, "allow", paste the address.
async fn sign_in(e: &Env, body: Value) -> CloudSignIn {
    let si = start(e, "admin", body).await;
    let back = browser(&open_link(&si)).await;
    let (s, v) = redirect(e, &si.id, &back).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    serde_json::from_value(v).unwrap()
}

fn unsealed(e: &Env, job: &str) -> BTreeMap<String, String> {
    let b: BackupConfig = serde_json::from_value(e.config.applied(BACKUP_KEY).unwrap().unwrap()).unwrap();
    let j = b.jobs.iter().find(|j| j.name == job).unwrap();
    let bytes = base64::engine::general_purpose::STANDARD.decode(j.sealed.as_deref().unwrap()).unwrap();
    rynas_notify::engine::secrets::SecretBox::open(&e.dir.path().join("state/notify"))
        .unwrap()
        .open_sealed(&bytes)
        .unwrap()
}

fn job(name: &str, src: &Path, repo: &Path) -> BackupJob {
    BackupJob {
        name: name.into(),
        description: String::new(),
        sources: vec![BackupSource::Folder { path: src.display().to_string() }],
        destination: Destination::Rclone { remote: format!("rynas-local:{}", repo.display()) },
        retention: Retention::SMART,
        maintenance: Maintenance::default(),
        excludes: vec![],
        use_snapshot: false,
        stop_stacks: vec![],
        bandwidth_kib: 0,
        sealed: None,
        ssh_public_key: String::new(),
        overrides: Default::default(),
        definition: Default::default(),
        adoption: None,
        restore_test: Default::default(),
    }
}

fn apply(e: &Env) {
    e.config.apply("admin", "admin", "test", &|l| eprintln!("{l}"), &|| false).unwrap();
}

/// No sign-in id (a handle to the finished configuration) in the tracing output.
fn no_id_traced(ids: &[&str]) {
    let traced = String::from_utf8_lossy(&tracing_output().0.lock().unwrap()).into_owned();
    for id in ids {
        assert!(!traced.contains(id), "sign-in id {id} in the tracing output");
    }
}

/// No secret of the sign-in in what rynasd wrote: tracing and the task logs.
fn no_secret_anywhere(e: &Env) {
    let traced = String::from_utf8_lossy(&tracing_output().0.lock().unwrap()).into_owned();
    let mut logs = String::new();
    for f in walk(&e.dir.path().join("tasks")) {
        logs.push_str(&String::from_utf8_lossy(&std::fs::read(f).unwrap_or_default()));
    }
    for secret in [TOKEN_ACCESS, TOKEN_REFRESH, CLIENT_SECRET, "fake-code-1"] {
        assert!(!traced.contains(secret), "{secret} in the tracing output");
        assert!(!logs.contains(secret), "{secret} in a task log");
    }
}

fn walk(d: &Path) -> Vec<PathBuf> {
    let mut v = Vec::new();
    for e in std::fs::read_dir(d).into_iter().flatten().flatten() {
        let p = e.path();
        if p.is_dir() {
            v.extend(walk(&p));
        } else {
            v.push(p);
        }
    }
    v
}

// ---- the tests ----

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_drive_sign_in_through_the_routes_gives_a_configuration_with_the_token() {
    let _g = SERIAL.lock().await;
    let Some(rc) = rclone() else { return };
    let e = env(&rc, None);
    let (s, v) = call(&e, "GET", "/v1/backup/cloud/providers", None).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let p: CloudProviders = serde_json::from_value(v).unwrap();
    assert!(p.supported, "{p:?}");
    assert_eq!(p.providers, CloudProviderId::ALL.to_vec());

    seen().lock().unwrap().client_ids.clear();
    let si = start(
        &e,
        "admin",
        json!({"provider": "drive", "own_client": {"client_id": "own-client-id", "client_secret": CLIENT_SECRET}}),
    )
    .await;
    assert_eq!(si.provider, CloudProviderId::Drive);
    let link = open_link(&si);
    // the limited Drive access and the own client went to the provider
    assert!(link.contains("drive.file"), "{link}");
    assert!(link.contains("client_id=own-client-id"), "{link}");
    // GET shows the same step to its owner only
    let (s, v) = call(&e, "GET", &format!("/v1/backup/cloud/signin/{}", si.id), None).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(serde_json::from_value::<CloudSignIn>(v).unwrap().step, si.step);
    let (s, v) = call_as(&e, "admin2", "GET", &format!("/v1/backup/cloud/signin/{}", si.id), None).await;
    assert_eq!((s, code(&v)), (StatusCode::NOT_FOUND, error_codes::CLOUD_SIGNIN_EXPIRED.into()));

    let back = browser(&link).await;
    assert!(back.starts_with("http://127.0.0.1:53682/?code=fake-code-1&state="), "{back}");
    // pasted without the scheme, as some browsers show it
    let (s, v) = redirect(&e, &si.id, back.trim_start_matches("http://")).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let done: CloudSignIn = serde_json::from_value(v).unwrap();
    let CloudSignInStep::Done { account } = &done.step else { panic!("{done:?}") };
    assert_eq!(account.provider, CloudProviderId::Drive);
    assert!(account.remote_name.starts_with("rynas-drive-"), "{account:?}");
    assert_eq!(seen().lock().unwrap().client_ids, ["own-client-id"]);
    // the code was exchanged by rclone on the NAS
    assert!(seen().lock().unwrap().token_bodies.iter().any(|b| b.contains("code=fake-code-1")));
    assert!(port_free().await, "rclone authorize still listening");

    // a job names the sign-in: its sealed configuration holds the token; the view the drive
    let src = e.dir.path().join("src");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::write(src.join("a.txt"), "hello").unwrap();
    let repo = e.dir.path().join("repo");
    let req = json!({"job": job("cloud", &src, &repo), "secrets": {"cloud_session": si.id}, "repository_password": "a-long-password"});
    // another administrator cannot use this user's sign-in (review: the owner is checked)
    let (s, v) = call_as(&e, "admin2", "POST", "/v1/backup/restic/jobs", Some(req.clone())).await;
    assert_eq!((s, code(&v)), (StatusCode::NOT_FOUND, error_codes::CLOUD_SIGNIN_EXPIRED.into()), "{v}");
    let (s, v) = call(&e, "POST", "/v1/backup/restic/jobs", Some(req)).await;
    assert_eq!(s, StatusCode::CREATED, "{v}");
    let created: BackupJobCreated = serde_json::from_value(v).unwrap();
    assert_eq!(created.view.cloud_provider, Some(CloudProviderId::Drive));
    apply(&e);
    let sec = unsealed(&e, "cloud");
    let cfg = &sec["rclone_config"];
    assert!(cfg.contains(&format!("[{}]", account.remote_name)), "{cfg}");
    assert!(cfg.contains("type = drive") && cfg.contains("scope = drive.file"), "{cfg}");
    assert!(cfg.contains(TOKEN_ACCESS) && cfg.contains(TOKEN_REFRESH), "no token in the configuration");
    assert!(cfg.contains("client_id = own-client-id") && cfg.contains(CLIENT_SECRET), "{cfg}");
    let (s, v) = call(&e, "GET", "/v1/backup/restic/jobs/cloud", None).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["cloud_provider"], "drive");

    // a second sign-in, then PUT with its session replaces the configuration
    let again = sign_in(&e, json!({"provider": "drive", "limited_access": false})).await;
    let CloudSignInStep::Done { account: a2 } = &again.step else { panic!("{again:?}") };
    let req = json!({"job": job("cloud", &src, &repo), "secrets": {"cloud_session": again.id}});
    let (s, v) = call(&e, "PUT", "/v1/backup/restic/jobs/cloud", Some(req)).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    apply(&e);
    let cfg = unsealed(&e, "cloud")["rclone_config"].clone();
    assert!(cfg.contains(&format!("[{}]", a2.remote_name)) && !cfg.contains(&format!("[{}]", account.remote_name)));
    assert!(cfg.contains("scope = drive\n") && !cfg.contains(CLIENT_SECRET), "{cfg}");
    // a finished sign-in is named until it expires; cancelled, it is gone
    let (s, _) = call(&e, "DELETE", &format!("/v1/backup/cloud/signin/{}", again.id), None).await;
    assert_eq!(s, StatusCode::NO_CONTENT);
    let req = json!({"job": job("cloud", &src, &repo), "secrets": {"cloud_session": again.id}});
    let (s, v) = call(&e, "PUT", "/v1/backup/restic/jobs/cloud", Some(req)).await;
    assert_eq!((s, code(&v)), (StatusCode::NOT_FOUND, error_codes::CLOUD_SIGNIN_EXPIRED.into()));
    no_secret_anywhere(&e);
    no_id_traced(&[&si.id, &again.id]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn wrong_addresses_are_refused_and_a_denial_ends_the_sign_in() {
    let _g = SERIAL.lock().await;
    let Some(rc) = rclone() else { return };
    let e = env(&rc, None);
    let si = start(&e, "admin", json!({"provider": "dropbox"})).await;
    let back = browser(&open_link(&si)).await;
    let state = back.split("state=").nth(1).unwrap().to_string();
    for (bad, why) in [
        (format!("http://127.0.0.1:53682/?code=x&state=not-{state}"), "another state"),
        (format!("http://10.0.0.5:53682/?code=x&state={state}"), "another host"),
        (format!("http://127.0.0.1:53682/?state={state}"), "no code"),
        ("https://www.example.com/".to_string(), "another address"),
    ] {
        let (s, v) = redirect(&e, &si.id, &bad).await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "{why}: {v}");
        assert_eq!(code(&v), error_codes::CLOUD_REDIRECT_INVALID, "{why}");
        assert_eq!(v["field"], "url", "{why}");
    }
    // still waiting after wrong addresses
    let (s, v) = call(&e, "GET", &format!("/v1/backup/cloud/signin/{}", si.id), None).await;
    assert_eq!(s, StatusCode::OK);
    assert!(matches!(serde_json::from_value::<CloudSignIn>(v).unwrap().step, CloudSignInStep::OpenLink { .. }));
    // the user said no
    let (s, v) = redirect(&e, &si.id, &format!("http://localhost:53682/?error=access_denied&state={state}")).await;
    assert_eq!((s, code(&v)), (StatusCode::BAD_REQUEST, error_codes::CLOUD_SIGNIN_DENIED.into()), "{v}");
    assert!(port_free().await, "rclone authorize still listening after a denial");
    // the page polling it sees the real failure, every time, until a cancel (review)
    for _ in 0..2 {
        let (s, v) = call(&e, "GET", &format!("/v1/backup/cloud/signin/{}", si.id), None).await;
        assert_eq!(s, StatusCode::OK, "{v}");
        let step = serde_json::from_value::<CloudSignIn>(v).unwrap().step;
        assert!(matches!(&step, CloudSignInStep::Failed { code, .. } if code == error_codes::CLOUD_SIGNIN_DENIED), "{step:?}");
    }
    let (s, _) = call(&e, "DELETE", &format!("/v1/backup/cloud/signin/{}", si.id), None).await;
    assert_eq!(s, StatusCode::NO_CONTENT);
    let (s, v) = call(&e, "GET", &format!("/v1/backup/cloud/signin/{}", si.id), None).await;
    assert_eq!((s, code(&v)), (StatusCode::NOT_FOUND, error_codes::CLOUD_SIGNIN_EXPIRED.into()));

    // the provider's own denial, followed by a browser
    seen().lock().unwrap().deny = true;
    let si = start(&e, "admin", json!({"provider": "box"})).await;
    let back = browser(&open_link(&si)).await;
    seen().lock().unwrap().deny = false;
    let (s, v) = redirect(&e, &si.id, &back).await;
    assert_eq!((s, code(&v)), (StatusCode::BAD_REQUEST, error_codes::CLOUD_SIGNIN_DENIED.into()), "{v}");
    no_secret_anywhere(&e);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn one_waiting_sign_in_per_nas_and_cancel_stops_rclone() {
    let _g = SERIAL.lock().await;
    let Some(rc) = rclone() else { return };
    let e = env(&rc, None);
    let first = start(&e, "admin", json!({"provider": "pcloud"})).await;
    open_link(&first);
    // another administrator waits for the port
    let (s, v) = call_as(&e, "admin2", "POST", "/v1/backup/cloud/signin", Some(json!({"provider": "drive"}))).await;
    assert_eq!((s, code(&v)), (StatusCode::CONFLICT, error_codes::CLOUD_SIGNIN_BUSY.into()), "{v}");
    // nor can they cancel it
    let (s, _) = call_as(&e, "admin2", "DELETE", &format!("/v1/backup/cloud/signin/{}", first.id), None).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    // the same user starting again replaces their own
    let second = start(&e, "admin", json!({"provider": "onedrive"})).await;
    open_link(&second);
    let (s, _) = call(&e, "GET", &format!("/v1/backup/cloud/signin/{}", first.id), None).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    // cancel: rclone stopped, the port free, the sign-in gone
    let (s, _) = call(&e, "DELETE", &format!("/v1/backup/cloud/signin/{}", second.id), None).await;
    assert_eq!(s, StatusCode::NO_CONTENT);
    assert!(port_free().await, "rclone authorize still listening after a cancel");
    let (s, v) = call(&e, "GET", &format!("/v1/backup/cloud/signin/{}", second.id), None).await;
    assert_eq!((s, code(&v)), (StatusCode::NOT_FOUND, error_codes::CLOUD_SIGNIN_EXPIRED.into()));
    let (s, v) = call(&e, "DELETE", &format!("/v1/backup/cloud/signin/{}", second.id), None).await;
    assert_eq!((s, code(&v)), (StatusCode::NOT_FOUND, error_codes::CLOUD_SIGNIN_EXPIRED.into()));
    // now the other administrator can
    let theirs = start(&e, "admin2", json!({"provider": "drive"})).await;
    open_link(&theirs);
    let (s, _) = call_as(&e, "admin2", "DELETE", &format!("/v1/backup/cloud/signin/{}", theirs.id), None).await;
    assert_eq!(s, StatusCode::NO_CONTENT);
    assert!(port_free().await);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_expired_sign_in_stops_rclone() {
    let _g = SERIAL.lock().await;
    let Some(rc) = rclone() else { return };
    let e = env(&rc, None);
    // a sign-in that lives 3 s (test hook)
    let mut h = rynas_backup::cloud::test_hooks().unwrap();
    h.ttl_s = Some(3);
    rynas_backup::cloud::set_test_hooks(Some(h));
    let si = start(&e, "admin", json!({"provider": "drive"})).await;
    open_link(&si);
    assert!(si.expires_ms <= rynas_tasks::now_ms() + 3000);
    tokio::time::sleep(Duration::from_millis(3500)).await;
    let (s, v) = call(&e, "GET", &format!("/v1/backup/cloud/signin/{}", si.id), None).await;
    assert_eq!((s, code(&v)), (StatusCode::NOT_FOUND, error_codes::CLOUD_SIGNIN_EXPIRED.into()));
    assert!(port_free().await, "rclone authorize still listening after the expiry");
    let (s, v) = call(&e, "POST", "/v1/backup/restic/test", Some(json!({
        "destination": {"kind": "rclone", "remote": "rynas-local:/tmp/x"},
        "secrets": {"cloud_session": si.id},
    })))
    .await;
    assert_eq!((s, code(&v)), (StatusCode::NOT_FOUND, error_codes::CLOUD_SIGNIN_EXPIRED.into()), "{v}");
}

/// Done when (package A): a job created through `cloud_session` with the fake provider's
/// configuration runs, against rclone's `local` backend; nothing secret in its task log.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_job_made_from_a_sign_in_runs() {
    let _g = SERIAL.lock().await;
    let Some(rc) = rclone() else { return };
    let Some(worker) = std::env::var_os("RYNAS_TEST_WORKER").map(PathBuf::from) else {
        eprintln!("SKIPPED: set RYNAS_TEST_WORKER=<rynas-backup-worker> to run a job made from a sign-in");
        return;
    };
    // the worker finds rclone on its PATH (rynasd gives it the system one)
    let wdir = tempfile::tempdir().unwrap();
    let wrapper = wdir.path().join("worker");
    std::fs::write(
        &wrapper,
        format!(
            "#!/bin/sh\nPATH='{}':\"$PATH\" exec '{}' \"$@\"\n",
            rc.parent().unwrap().display(),
            worker.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&wrapper, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    let e = env(&rc, Some(wrapper));
    let _ = rynasd::restic_backup::SVC.set(e.svc.clone());
    let si = sign_in(&e, json!({"provider": "drive"})).await;
    assert!(matches!(si.step, CloudSignInStep::Done { .. }), "{si:?}");
    let src = e.dir.path().join("src");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::write(src.join("a.txt"), "hello from the NAS").unwrap();
    let repo = e.dir.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    let req = json!({"job": job("drivejob", &src, &repo), "secrets": {"cloud_session": si.id}, "repository_password": "a-long-password"});
    let (s, v) = call(&e, "POST", "/v1/backup/restic/jobs", Some(req)).await;
    assert_eq!(s, StatusCode::CREATED, "{v}");
    apply(&e);
    let (s, v) = call(&e, "POST", "/v1/backup/restic/jobs/drivejob/run", None).await;
    assert_eq!(s, StatusCode::ACCEPTED, "{v}");
    let id = serde_json::from_value::<TaskStarted>(v).unwrap().task_id;
    let mut info = None;
    for _ in 0..1200 {
        let i = e.ops.tasks.get(&id).unwrap();
        if i.end_ms.is_some() {
            info = Some(i);
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let info = info.expect("the run did not end in 120 s");
    let log = e.ops.tasks.read_log(&id, 0, 1 << 20).unwrap().text;
    assert_eq!(info.status, TaskStatus::Ok, "{:?}\n{log}", info.error);
    // the repository is on the local remote
    assert!(repo.join("config").is_file() && repo.join("data").is_dir(), "no repository in {}", repo.display());
    let (s, v) = call(&e, "GET", "/v1/backup/restic/jobs/drivejob/snapshots", None).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v.as_array().map(Vec::len), Some(1), "{v}");
    let (s, v) = call(&e, "GET", "/v1/backup/restic/jobs/drivejob", None).await;
    assert_eq!((s, v["cloud_provider"].clone()), (StatusCode::OK, json!("drive")));
    no_secret_anywhere(&e);
}
