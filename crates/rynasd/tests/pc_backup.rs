//! PC backup, receive side (`/v1/pc-backups/...`) on the memory host: administrators only,
//! new and adopted folders, key lines with the filter and the NAS rules, settings, removal
//! (data kept), the late notification, browse and copy-out, setup problems. Nothing here
//! touches a disk, sshd or the system's accounts.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode, header};
use rynas_api_types::notify::EventState;
use rynas_api_types::pcbackup::*;
use rynas_api_types::snapshots::SnapshotListing;
use rynas_api_types::{ApiError, TaskInfo, TaskStarted, TaskStatus};
use rynas_auth::ManualClock;
use rynas_auth::backend::{AuthError, Authenticator, BoxFuture, Identity};
use rynas_auth::totp::{MemoryStorage, TotpManager};
use rynas_btrfs::ioctl::SubvolInfo;
use rynas_btrfs::receive::Entry;
use rynas_config::{Config, ConfigOptions, MemorySystem};
use rynas_notify::MemoryNotifier;
use rynas_tasks::{TaskConfig, TaskManager};
use rynasd::ops::Ops;
use rynasd::pc_backup::{MemoryReceive, PcBackup, ReceiveHost};
use rynasd::roles::AdminPolicy;
use rynasd::server::{DaemonState, router};
use serde_json::{Value, json};
use tower::ServiceExt;

struct NoAuth;

impl Authenticator for NoAuth {
    fn realm(&self) -> &str {
        "none"
    }
    fn authenticate<'a>(&'a self, _: &'a str, _: &'a str) -> BoxFuture<'a, Result<Identity, AuthError>> {
        Box::pin(async { Err(AuthError::InvalidCredentials) })
    }
}

struct Env {
    _dir: tempfile::TempDir,
    app: axum::Router,
    ops: Arc<Ops>,
    host: Arc<MemoryReceive>,
    svc: Arc<PcBackup>,
    notifier: Arc<MemoryNotifier>,
}

fn groups(u: &str) -> Option<Vec<String>> {
    match u {
        "admin" => Some(vec!["rynas-admin".into()]),
        "bob" => Some(vec!["users".into()]),
        _ => None,
    }
}

const KEY: &str = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIOMqqnkVzrm0SdG6UOoqKLsabgH5C9okWi0dh2l9GKJl marco@laptop";

fn now_s() -> i64 {
    (rynas_tasks::now_ms() / 1000) as i64
}

fn snap(group: &str, days_ago: i64) -> Entry {
    let t = now_s() - days_ago * 86_400;
    Entry {
        name: format!("{group}.{}", rynas_btrfs::name::long_timestamp(t)),
        info: Some(SubvolInfo {
            readonly: true,
            received_uuid: Some("6f1c2a8e-0d3b-4c5e-9a7f-000000000001".into()),
            otime: t,
            ..Default::default()
        }),
    }
}

fn env() -> Env {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("root");
    let state_dir = dir.path().join("state");
    std::fs::create_dir_all(&root).unwrap();
    let sys = Arc::new(MemorySystem::new("nas"));
    let config = Arc::new(Config::open(ConfigOptions::new(&state_dir, &root), sys, Vec::new()).unwrap());
    let tasks = TaskManager::new(dir.path().join("tasks"), "nas", TaskConfig::default()).unwrap();
    let ops = Arc::new(Ops::new(config, tasks));
    let notifier = Arc::new(MemoryNotifier::default());
    let clock = Arc::new(ManualClock::new(1_800_000_000_000));
    let totp = Arc::new(TotpManager::new(MemoryStorage::default(), clock.clone(), "rynas"));
    let mut st = DaemonState::new(Arc::new(NoAuth), totp, clock);
    st.ops = Some(ops.clone());
    let host = Arc::new(MemoryReceive::new());
    let svc = PcBackup::new(
        ops.clone(),
        host.clone(),
        notifier.clone(),
        state_dir,
        AdminPolicy::new(vec!["rynas-admin".into()], groups),
        "nas".into(),
    );
    st.pc_backup = Some(svc.clone());
    Env { _dir: dir, app: router(st), ops, host, svc, notifier }
}

async fn call_as(e: &Env, who: &str, method: &str, uri: &str, body: Option<Value>) -> (StatusCode, Vec<u8>) {
    let req = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::CONTENT_TYPE, "application/json")
        .header("x-rynas-user", who)
        .body(body.map(|b| Body::from(b.to_string())).unwrap_or_default())
        .unwrap();
    let r = e.app.clone().oneshot(req).await.unwrap();
    let s = r.status();
    (s, to_bytes(r.into_body(), 1 << 20).await.unwrap().to_vec())
}

async fn call(e: &Env, method: &str, uri: &str, body: Option<Value>) -> (StatusCode, Vec<u8>) {
    call_as(e, "admin", method, uri, body).await
}

fn err(b: &[u8]) -> ApiError {
    serde_json::from_slice(b).unwrap_or_else(|_| panic!("{}", String::from_utf8_lossy(b)))
}

async fn task(e: &Env, method: &str, uri: &str, body: Option<Value>) -> TaskInfo {
    let (s, b) = call(e, method, uri, body).await;
    assert_eq!(s, StatusCode::ACCEPTED, "{}", String::from_utf8_lossy(&b));
    let id = serde_json::from_slice::<TaskStarted>(&b).unwrap().task_id;
    for _ in 0..250 {
        if let Some(t) = e.ops.tasks.get(&id)
            && t.status.is_finished()
        {
            return t;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("task {id} still running");
}

async fn list(e: &Env) -> Vec<PcTarget> {
    let (s, b) = call(e, "GET", "/v1/pc-backups/targets", None).await;
    assert_eq!(s, StatusCode::OK);
    serde_json::from_slice(&b).unwrap()
}

fn keys(e: &Env) -> String {
    e.host.keys.lock().unwrap().clone()
}

#[tokio::test]
async fn administrators_only() {
    let e = env();
    for (m, uri) in [("GET", "/v1/pc-backups/targets"), ("GET", "/v1/pc-backups/setup"), ("POST", "/v1/pc-backups/targets")] {
        let (s, _) = call_as(&e, "bob", m, uri, Some(json!({}))).await;
        assert_eq!(s, StatusCode::FORBIDDEN, "{m} {uri}");
    }
}

#[tokio::test]
async fn new_folder_with_key_line() {
    let e = env();
    let body = json!({"device": "laptop", "description": "Marco's laptop", "path": "/volume1/backup/laptop", "public_key": KEY, "delete": {"allowed": true, "keep_last": 3, "min_age_days": 7}});
    let t = task(&e, "POST", "/v1/pc-backups/targets", Some(body.clone())).await;
    assert_eq!(t.status, TaskStatus::Ok, "{:?}", t.error);
    assert!(*e.host.account.lock().unwrap());
    assert!(e.host.folders.lock().unwrap().contains_key(&PathBuf::from("/volume1/backup/laptop")));
    let k = keys(&e);
    assert!(k.contains(&format!("restrict,command=\"{FILTER} --device laptop --root /volume1/backup/laptop --delete --keep-last 3 --min-age-days 7\" ssh-ed25519 AAAAC3")), "{k}");
    assert!(k.trim_end().ends_with("rynas:laptop") && !k.contains("marco@laptop"));
    let l = list(&e).await;
    assert_eq!(l.len(), 1);
    assert_eq!(l[0].state, ReceiveState::Waiting);
    assert_eq!(l[0].alert_days, 3);
    assert!(l[0].key_fingerprint.as_deref().unwrap().starts_with("ssh-ed25519 SHA256:"));
    // same device, overlapping folder, bad key, bad path
    let (s, b) = call(&e, "POST", "/v1/pc-backups/targets", Some(body)).await;
    assert_eq!((s, err(&b).field.as_deref()), (StatusCode::CONFLICT, Some("device")));
    let (s, b) = call(&e, "POST", "/v1/pc-backups/targets", Some(json!({"device": "other", "path": "/volume1/backup/laptop/x"}))).await;
    assert_eq!((s, err(&b).field.as_deref()), (StatusCode::BAD_REQUEST, Some("path")));
    let (s, b) = call(&e, "POST", "/v1/pc-backups/targets", Some(json!({"device": "other", "path": "/volume1/backup/other", "public_key": "ssh-ed25519 nope"}))).await;
    assert_eq!((s, err(&b).field.as_deref()), (StatusCode::BAD_REQUEST, Some("public_key")));
    let (s, b) = call(&e, "POST", "/v1/pc-backups/targets", Some(json!({"device": "other", "path": "/volume1/backup/my pc"}))).await;
    assert_eq!((s, err(&b).field.as_deref()), (StatusCode::BAD_REQUEST, Some("path")));
    let (s, b) = call(&e, "POST", "/v1/pc-backups/targets", Some(json!({"device": "Bad_Name", "path": "/volume1/backup/x"}))).await;
    assert_eq!((s, err(&b).field.as_deref()), (StatusCode::BAD_REQUEST, Some("device")));
    // an existing folder is never taken over by "new"
    e.host.folders.lock().unwrap().insert("/volume1/backup/desk".into(), (true, vec![snap("home", 1)]));
    let t = task(&e, "POST", "/v1/pc-backups/targets", Some(json!({"device": "desk", "path": "/volume1/backup/desk"}))).await;
    assert_eq!(t.status, TaskStatus::Error);
    assert!(t.error.unwrap().contains("adopt"));
    assert_eq!(list(&e).await.len(), 1);
}

#[tokio::test]
async fn adopt_keeps_the_chain() {
    let e = env();
    let entries = vec![snap("home", 1), snap("home", 2), snap("home", 9), snap("rootfs", 1)];
    let mut sorted = entries.clone();
    sorted.sort_by(|a, b| rynas_btrfs::name::compare_names(&b.name, &a.name));
    e.host.folders.lock().unwrap().insert("/volume1/backup/Old_Laptop".into(), (true, sorted));
    let (s, b) = call(&e, "POST", "/v1/pc-backups/plan/adopt", Some(json!({"path": "/volume1/backup/Old_Laptop"}))).await;
    assert_eq!(s, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
    let p: AdoptPreview = serde_json::from_slice(&b).unwrap();
    assert_eq!(p.suggested_device.as_deref(), Some("old-laptop"));
    assert_eq!(p.list.len(), 4);
    assert_eq!(p.groups.iter().map(|g| (g.name.as_str(), g.snapshots)).collect::<Vec<_>>(), [("home", 3), ("rootfs", 1)]);
    let (s, _) = call(&e, "POST", "/v1/pc-backups/plan/adopt", Some(json!({"path": "/volume1/backup/none"}))).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);

    let t = task(&e, "POST", "/v1/pc-backups/targets", Some(json!({"device": "old-laptop", "path": "/volume1/backup/Old_Laptop", "adopt": true, "public_key": KEY}))).await;
    assert_eq!(t.status, TaskStatus::Ok, "{:?}", t.error);
    // nothing inside changed
    assert_eq!(e.host.folders.lock().unwrap()["/volume1/backup/Old_Laptop".as_ref() as &std::path::Path].1.len(), 4);
    let (s, b) = call(&e, "GET", "/v1/pc-backups/targets/old-laptop?host=nas.lan", None).await;
    assert_eq!(s, StatusCode::OK);
    let d: PcTargetDetail = serde_json::from_slice(&b).unwrap();
    assert!(d.target.adopted);
    assert!(d.client_config.contains("target ssh://nas.lan/volume1/backup/Old_Laptop"));
    assert!(d.key_line.as_deref().unwrap().starts_with("restrict,command="));
    assert!(d.test_commands.contains("rynas-pcbackup@nas.lan"));
    assert_eq!(d.target.state, ReceiveState::Ok);
    assert_eq!(d.target.snapshots, 4);
    // default rules: the newest of each subvolume is protected
    let mut protected: Vec<&str> = d.list.iter().filter(|s| s.protected).map(|s| s.group.as_str()).collect();
    protected.sort();
    assert_eq!(protected, ["home", "rootfs"]);
    // missing folder
    let t = task(&e, "POST", "/v1/pc-backups/targets", Some(json!({"device": "ghost", "path": "/volume1/backup/ghost", "adopt": true}))).await;
    assert_eq!(t.status, TaskStatus::Error);
}

#[tokio::test]
async fn settings_rules_and_removal() {
    let e = env();
    task(&e, "POST", "/v1/pc-backups/targets", Some(json!({"device": "laptop", "path": "/volume1/backup/laptop", "public_key": KEY}))).await;
    assert!(keys(&e).contains("--delete --keep-last 1"));
    let t = task(&e, "PUT", "/v1/pc-backups/targets/laptop", Some(json!({"public_key": KEY, "alert_days": 0, "delete": {"allowed": false, "keep_last": 5, "min_age_days": 30}}))).await;
    assert_eq!(t.status, TaskStatus::Ok);
    let k = keys(&e);
    // deletes off: the PC can only remove its own interrupted receives
    assert!(k.contains("--root /volume1/backup/laptop --delete-interrupted\" ssh-ed25519") && !k.contains("--delete "), "{k}");
    // no key: no line, the PC cannot log in
    task(&e, "PUT", "/v1/pc-backups/targets/laptop", Some(json!({"public_key": "", "alert_days": 3, "delete": {"allowed": true, "keep_last": 1, "min_age_days": 0}}))).await;
    assert!(!keys(&e).contains("ssh-ed25519"));
    let (s, b) = call(&e, "PUT", "/v1/pc-backups/targets/laptop", Some(json!({"alert_days": 999, "delete": {"allowed": true, "keep_last": 1, "min_age_days": 0}}))).await;
    assert_eq!((s, err(&b).field.as_deref()), (StatusCode::BAD_REQUEST, Some("alert_days")));
    let (s, _) = call(&e, "PUT", "/v1/pc-backups/targets/nope", Some(json!({"alert_days": 1, "delete": {"allowed": true, "keep_last": 1, "min_age_days": 0}}))).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    // removal: the key goes, the folder stays
    task(&e, "PUT", "/v1/pc-backups/targets/laptop", Some(json!({"public_key": KEY, "alert_days": 3, "delete": {"allowed": true, "keep_last": 1, "min_age_days": 0}}))).await;
    let t = task(&e, "DELETE", "/v1/pc-backups/targets/laptop", None).await;
    assert_eq!(t.status, TaskStatus::Ok);
    assert!(!keys(&e).contains("rynas:laptop"));
    assert!(e.host.folders.lock().unwrap().contains_key(&PathBuf::from("/volume1/backup/laptop")));
    assert!(list(&e).await.is_empty());
}

#[tokio::test]
async fn quiet_notice_opens_once_and_closes() {
    let e = env();
    e.host.folders.lock().unwrap().insert("/volume1/backup/pc".into(), (true, vec![snap("home", 5)]));
    task(&e, "POST", "/v1/pc-backups/targets", Some(json!({"device": "pc", "path": "/volume1/backup/pc", "adopt": true, "alert_days": 2}))).await;
    // btrbk: nothing tells whether the PC is on, so never late, only a notice after the
    // alert time
    assert_eq!(list(&e).await[0].state, ReceiveState::Ok);
    e.svc.check_freshness();
    e.svc.check_freshness();
    {
        let evs = e.notifier.0.lock().unwrap();
        assert_eq!(evs.len(), 1);
        assert_eq!(evs[0].code, "pcbackup.quiet");
        assert_eq!(evs[0].state, EventState::Firing);
        assert_eq!(evs[0].severity, rynas_api_types::notify::NotifySeverity::Info);
        assert_eq!(evs[0].fields["device"], "pc");
        assert_eq!(evs[0].fields["hours"], "120");
    }
    e.host.folders.lock().unwrap().get_mut(&PathBuf::from("/volume1/backup/pc")).unwrap().1.insert(0, snap("home", 0));
    e.svc.check_freshness();
    let evs = e.notifier.0.lock().unwrap();
    assert_eq!(evs.len(), 2);
    assert_eq!((evs[1].code.as_str(), evs[1].state), ("pcbackup.resumed", EventState::Resolved));
}

#[tokio::test]
async fn browse_copy_out_usage_and_setup() {
    let e = env();
    let s1 = snap_u("home", 1);
    e.host.folders.lock().unwrap().insert("/volume1/backup/pc".into(), (true, vec![s1.clone()]));
    task(&e, "POST", "/v1/pc-backups/targets", Some(json!({"device": "pc", "path": "/volume1/backup/pc", "adopt": true}))).await;
    let (s, b) = call(&e, "GET", &format!("/v1/pc-backups/targets/pc/browse?snapshot={}&path=", s1.name), None).await;
    assert_eq!(s, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
    let l: SnapshotListing = serde_json::from_slice(&b).unwrap();
    assert_eq!(l.entries.len(), 3);
    for bad in ["../x", "home.20261108T0100/x", "notasnapshot"] {
        let (s, _) = call(&e, "GET", &format!("/v1/pc-backups/targets/pc/browse?snapshot={bad}"), None).await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "{bad}");
    }
    let (s, _) = call(&e, "GET", &format!("/v1/pc-backups/targets/pc/browse?snapshot={}&path=../etc", s1.name), None).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    let t = task(&e, "POST", "/v1/pc-backups/targets/pc/copy-out", Some(json!({"snapshot": s1.name, "path": "Documents", "destination": "/volume1/Restore Here"}))).await;
    assert_eq!(t.status, TaskStatus::Ok, "{:?}", t.error);
    assert_eq!(e.host.copies.lock().unwrap().len(), 1);
    // another PC's folder (or its staging folder), or a folder above a PC's folder: refused
    e.host.folders.lock().unwrap().insert("/volume1/backup/desk".into(), (true, vec![snap("home", 2)]));
    task(&e, "POST", "/v1/pc-backups/targets", Some(json!({"device": "desk", "path": "/volume1/backup/desk", "adopt": true}))).await;
    for dest in ["/volume1/backup/pc/x", "/volume1/backup/desk", "/volume1/backup/desk/.incoming/x", "/volume1/backup", "/etc/x", "relative/x"] {
        let (s, b) = call(&e, "POST", "/v1/pc-backups/targets/pc/copy-out", Some(json!({"snapshot": s1.name, "path": "Documents", "destination": dest}))).await;
        assert_eq!((s, err(&b).field.as_deref()), (StatusCode::BAD_REQUEST, Some("destination")), "{dest}");
    }
    let t = task(&e, "POST", "/v1/pc-backups/targets/pc/usage", None).await;
    assert_eq!(t.status, TaskStatus::Ok);
    assert!(list(&e).await.iter().find(|t| t.device == "pc").unwrap().usage.is_some_and(|u| u.total_bytes > 0));

    let (_, b) = call(&e, "GET", "/v1/pc-backups/setup", None).await;
    let s: ReceiveSetup = serde_json::from_slice(&b).unwrap();
    assert!(s.problems.is_empty());
    assert_eq!((s.account.as_str(), s.host.as_str(), s.volumes.len()), (ACCOUNT, "nas", 1));
    {
        let mut f = e.host.facts.lock().unwrap();
        f.sshd_config = "port 2222\nallowusers marco\n".into();
        f.sudo = false;
    }
    let (_, b) = call(&e, "GET", "/v1/pc-backups/setup", None).await;
    let s: ReceiveSetup = serde_json::from_slice(&b).unwrap();
    assert_eq!(s.ssh_port, Some(2222));
    let codes: Vec<SetupProblemCode> = s.problems.iter().map(|p| p.code).collect();
    assert_eq!(codes, [SetupProblemCode::SshdAllowList, SetupProblemCode::SudoMissing]);
}

#[tokio::test]
async fn adopt_refuses_homes_and_asks_before_changing_permissions() {
    let e = env();
    e.host.homes.lock().unwrap().push("/volume1/homes/marco".into());
    for p in ["/volume1/homes/marco", "/volume1/homes", "/volume1/backup/pc"] {
        e.host.folders.lock().unwrap().insert(p.into(), (true, vec![snap("home", 1)]));
    }
    // a user's home, or a folder holding homes: never adopted
    for p in ["/volume1/homes/marco", "/volume1/homes"] {
        let (s, b) = call(&e, "POST", "/v1/pc-backups/plan/adopt", Some(json!({"path": p}))).await;
        assert_eq!((s, err(&b).field.as_deref()), (StatusCode::BAD_REQUEST, Some("path")), "{p}");
        let (s, _) = call(&e, "POST", "/v1/pc-backups/targets", Some(json!({"device": "x", "path": p, "adopt": true}))).await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "{p}");
    }
    let (s, b) = call(&e, "POST", "/v1/pc-backups/plan/adopt", Some(json!({"path": "/var/backups/pc"}))).await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{}", String::from_utf8_lossy(&b));
    // a new folder inside a user's home: refused too (the home's user writes there)
    let (s, b) = call(&e, "POST", "/v1/pc-backups/targets", Some(json!({"device": "x", "path": "/volume1/homes/marco/pc", "agent": true}))).await;
    assert_eq!((s, err(&b).field.as_deref()), (StatusCode::BAD_REQUEST, Some("path")), "{}", String::from_utf8_lossy(&b));
    assert!(err(&b).message.contains("home"));
    // owned by marco 0755: the plan shows the change, the create needs the confirmation
    e.host.meta.lock().unwrap().insert("/volume1/backup/pc".into(), (1000, 1000, 0o755));
    let (s, b) = call(&e, "POST", "/v1/pc-backups/plan/adopt", Some(json!({"path": "/volume1/backup/pc"}))).await;
    assert_eq!(s, StatusCode::OK);
    let p: AdoptPreview = serde_json::from_slice(&b).unwrap();
    let c = p.permission_change.expect("a change");
    assert_eq!((c.uid, c.gid, c.mode, c.owner.as_deref()), (1000, 1000, 0o755, Some("marco")));
    assert_eq!((c.new_owner.as_str(), c.new_group.as_str(), c.new_mode), ("root", "rynas-pcbackup", 0o750));
    let body = json!({"device": "pc", "path": "/volume1/backup/pc", "adopt": true, "public_key": KEY});
    let (s, b) = call(&e, "POST", "/v1/pc-backups/targets", Some(body.clone())).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    assert!(err(&b).message.contains("confirm"));
    let t = task(&e, "POST", "/v1/pc-backups/targets?confirm_permission_change=true", Some(body)).await;
    assert_eq!(t.status, TaskStatus::Ok, "{:?}", t.error);
    // done: nothing left to change
    let (_, b) = call(&e, "POST", "/v1/pc-backups/plan/adopt", Some(json!({"path": "/volume1/backup/pc"}))).await;
    assert!(serde_json::from_slice::<AdoptPreview>(&b).unwrap().permission_change.is_none());
}

#[tokio::test]
async fn sudoers_follow_the_devices_and_the_last_removal_cleans_up() {
    let e = env();
    task(&e, "POST", "/v1/pc-backups/targets", Some(json!({"device": "a", "path": "/volume1/backup/a", "public_key": KEY}))).await;
    task(&e, "POST", "/v1/pc-backups/targets", Some(json!({"device": "b", "path": "/volume1/backup/b", "public_key": KEY}))).await;
    let mut roots = e.host.sudo_roots.lock().unwrap().clone().unwrap();
    roots.sort();
    assert_eq!(roots, ["/volume1/backup/a", "/volume1/backup/b"]);
    // an overlapping folder is refused before the task starts
    let (s, _) = call(&e, "POST", "/v1/pc-backups/targets", Some(json!({"device": "c", "path": "/volume1/backup/a/sub"}))).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    task(&e, "DELETE", "/v1/pc-backups/targets/a", None).await;
    assert_eq!(e.host.sudo_roots.lock().unwrap().clone().unwrap(), ["/volume1/backup/b"]);
    assert!(*e.host.account.lock().unwrap());
    task(&e, "DELETE", "/v1/pc-backups/targets/b", None).await;
    // the last one: account, sudoers and keys go; the folders go back to root
    assert!(!*e.host.account.lock().unwrap());
    assert!(e.host.sudo_roots.lock().unwrap().is_none());
    assert!(keys(&e).is_empty());
    assert_eq!(e.host.released.lock().unwrap().len(), 2);
}

/// A complete snapshot received `days_ago` with its own subvolume UUID.
fn snap_u(group: &str, days_ago: i64) -> Entry {
    let mut s = snap(group, days_ago);
    s.info.as_mut().unwrap().uuid = Some(format!("{group}-{days_ago}"));
    s
}

fn folder(e: &Env, path: &str, mut entries: Vec<Entry>) {
    entries.sort_by(|a, b| rynas_btrfs::name::compare_names(&b.name, &a.name));
    e.host.folders.lock().unwrap().insert(path.into(), (true, entries));
}

async fn detail(e: &Env, device: &str) -> PcTargetDetail {
    let (s, b) = call(e, "GET", &format!("/v1/pc-backups/targets/{device}"), None).await;
    assert_eq!(s, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
    serde_json::from_slice(&b).unwrap()
}

#[tokio::test]
async fn nas_retention_keeps_the_parent_and_the_pc_can_only_add() {
    let e = env();
    let path = "/volume1/backup/pc";
    // one run a day for 20 days, home and root
    let entries: Vec<Entry> = (1..=20).flat_map(|d| [snap_u("home", d), snap_u("root", d)]).collect();
    // the name of the oldest home snapshot as the folder has it (a name made again later may
    // fall on the next second on a busy machine)
    let oldest_home = entries[38].name.clone();
    folder(&e, path, entries);
    let retention = json!({"owner": "nas", "gfs": {"hourly": 0, "daily": 6, "weekly": 0, "monthly": 0, "yearly": 0, "min": "latest"}});
    let t = task(&e, "POST", "/v1/pc-backups/targets", Some(json!({"device": "pc", "path": path, "adopt": true, "public_key": KEY, "retention": retention}))).await;
    assert_eq!(t.status, TaskStatus::Ok, "{:?}", t.error);
    // the key cannot delete snapshots, only interrupted receives
    let k = keys(&e);
    assert!(k.contains("--root /volume1/backup/pc --delete-interrupted\"") && !k.contains("--delete "), "{k}");
    let d = detail(&e, "pc").await;
    assert!(d.client_config.contains("target_preserve_min    all"));
    assert_eq!(d.runs.len(), 20);
    assert!(d.runs.iter().all(|r| r.lacks.is_empty()));
    // the preview: per subvolume the parent and 4 more dailies stay
    let (s, b) = call(&e, "POST", "/v1/pc-backups/plan/retention", Some(json!({"device": "pc", "retention": retention}))).await;
    assert_eq!(s, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
    let p: PcRetentionPreview = serde_json::from_slice(&b).unwrap();
    assert_eq!(p.items.len(), 40);
    assert_eq!(p.delete, 30, "{:?}", p.items);
    assert_eq!(p.frees_at_least_bytes, None);
    let parents: Vec<&RetentionItem> = p.items.iter().filter(|i| i.reason == RetentionReason::Parent).collect();
    assert_eq!(parents.len(), 2);
    let (s, b) = call(&e, "POST", "/v1/pc-backups/plan/retention", Some(json!({"device": "pc", "retention": {"owner": "nas", "gfs": {"min": "1x"}}}))).await;
    assert_eq!((s, err(&b).field.as_deref()), (StatusCode::BAD_REQUEST, Some("retention.gfs.min")));
    // the parent cannot be deleted by hand; an old snapshot can
    let parent = parents[0].name.clone();
    let (s, b) = call(&e, "DELETE", &format!("/v1/pc-backups/targets/pc/snapshots/{parent}"), None).await;
    assert_eq!((s, err(&b).field.as_deref()), (StatusCode::CONFLICT, Some("snapshot")));
    let old = oldest_home;
    assert!(old.starts_with("home."));
    let t = task(&e, "DELETE", &format!("/v1/pc-backups/targets/pc/snapshots/{old}"), None).await;
    assert_eq!(t.status, TaskStatus::Ok, "{:?}", t.error);
    // a pass while a receive runs does nothing and is postponed, not failed; then it deletes
    // what the preview said
    e.host.busy.lock().unwrap().push(path.into());
    let t = task(&e, "POST", "/v1/pc-backups/targets/pc/prune", None).await;
    assert_eq!(t.status, TaskStatus::Ok, "{:?}", t.error);
    let skipped = list(&e).await[0].clone();
    assert!(skipped.prune_postponed_ms.is_some() && skipped.last_prune.is_none(), "{skipped:?}");
    e.host.busy.lock().unwrap().clear();
    let t = task(&e, "POST", "/v1/pc-backups/targets/pc/prune", None).await;
    assert_eq!(t.status, TaskStatus::Ok, "{:?}", t.error);
    assert_eq!(e.host.deleted.lock().unwrap().len(), 30);
    let d = detail(&e, "pc").await;
    assert_eq!(d.list.len(), 10);
    assert!(d.list.iter().any(|s| s.name == parent && s.parent));
    assert_eq!(d.target.last_prune.as_ref().map(|r| (r.deleted, r.error.is_none())), Some((29, true)));
    assert!(d.target.prune_postponed_ms.is_none());
    // a pass postponed after it keeps that real pass
    e.host.busy.lock().unwrap().push(path.into());
    task(&e, "POST", "/v1/pc-backups/targets/pc/prune", None).await;
    e.host.busy.lock().unwrap().clear();
    let d = detail(&e, "pc").await;
    assert!(d.target.prune_postponed_ms.is_some() && d.target.last_prune.as_ref().is_some_and(|r| r.deleted == 29));
    // a PC that deletes for itself has no NAS passes
    task(&e, "PUT", "/v1/pc-backups/targets/pc", Some(json!({"public_key": KEY, "alert_days": 3, "delete": {"allowed": true, "keep_last": 1, "min_age_days": 0}, "retention": {"owner": "pc"}}))).await;
    let (s, _) = call(&e, "POST", "/v1/pc-backups/targets/pc/prune", None).await;
    assert_eq!(s, StatusCode::CONFLICT);
    assert!(keys(&e).contains("--delete --keep-last 1"));
}

/// The hourly pass waits while the folder's disks sleep; the end of a receive runs it at once.
#[tokio::test]
async fn retention_waits_for_sleeping_disks_and_follows_each_receive() {
    let e = env();
    let path = "/volume1/backup/pc";
    folder(&e, path, (1..=20).flat_map(|d| [snap_u("home", d), snap_u("root", d)]).collect());
    let retention = json!({"owner": "nas", "gfs": {"hourly": 0, "daily": 6, "weekly": 0, "monthly": 0, "yearly": 0, "min": "latest"}});
    let t = task(&e, "POST", "/v1/pc-backups/targets", Some(json!({"device": "pc", "path": path, "adopt": true, "public_key": KEY, "retention": retention}))).await;
    assert_eq!(t.status, TaskStatus::Ok, "{:?}", t.error);
    let asleep = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let a = asleep.clone();
    e.svc.set_awake_probe(Arc::new(move |_| !a.load(std::sync::atomic::Ordering::SeqCst)));
    e.svc.prune_all();
    e.svc.prune_all();
    assert!(e.host.deleted.lock().unwrap().is_empty(), "nothing read or deleted while asleep");
    // a receive ended (its disks are awake): the pass runs at once
    e.svc.after_receive("pc");
    assert_eq!(e.host.deleted.lock().unwrap().len(), 30);
    // awake: the hourly pass runs (nothing more to delete)
    asleep.store(false, std::sync::atomic::Ordering::SeqCst);
    e.svc.prune_all();
    assert_eq!(e.host.deleted.lock().unwrap().len(), 30);
}

/// While the disks sleep the freshness check uses the view of the last receive: a backup that
/// arrived is never reported late from an older view.
#[tokio::test]
async fn freshness_while_asleep_follows_the_last_receive() {
    let e = env();
    let path = "/volume1/backup/pc";
    e.host.folders.lock().unwrap().insert(path.into(), (true, vec![snap("home", 5)]));
    task(&e, "POST", "/v1/pc-backups/targets", Some(json!({"device": "pc", "path": path, "adopt": true, "alert_days": 2}))).await;
    let asleep = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let a = asleep.clone();
    e.svc.set_awake_probe(Arc::new(move |_| !a.load(std::sync::atomic::Ordering::SeqCst)));
    e.svc.check_freshness();
    assert_eq!(e.notifier.0.lock().unwrap().last().map(|x| x.code.clone()).as_deref(), Some("pcbackup.quiet"));
    // a new backup, then the disks sleep: the alert closes from the receive's view
    e.host.folders.lock().unwrap().get_mut(&PathBuf::from(path)).unwrap().1.insert(0, snap("home", 0));
    e.svc.after_receive("pc");
    asleep.store(true, std::sync::atomic::Ordering::SeqCst);
    e.svc.check_freshness();
    e.svc.check_freshness();
    let evs = e.notifier.0.lock().unwrap();
    assert_eq!(evs.len(), 2, "{evs:?}");
    assert_eq!((evs[1].code.as_str(), evs[1].state), ("pcbackup.resumed", EventState::Resolved));
}

/// An agent PC whose backups stop while its folder's disks sleep: the agent's word makes it
/// late from the last receive's view, with the alert time set now, and the folder is never
/// read for it, neither to raise the notification nor while it stays open. The PC turned off
/// does not close it: this test once asked for that, but it said "backups arrive again" with
/// no backup received; only a snapshot or a pause closes it, as with the files method.
#[tokio::test]
async fn freshness_while_asleep_follows_the_agent() {
    use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
    let e = env();
    let path = "/volume1/backup/laptop";
    e.host.folders.lock().unwrap().insert(path.into(), (true, vec![snap("@home", 3)]));
    let t = task(&e, "POST", "/v1/pc-backups/targets", Some(json!({"device": "laptop", "path": path, "adopt": true, "agent": true, "alert_days": 7}))).await;
    assert_eq!(t.status, TaskStatus::Ok, "{:?}", t.error);
    let missed = Arc::new(AtomicBool::new(false));
    let m = missed.clone();
    let _ = e.svc.agent_missed.set(Box::new(move |_| Some(m.load(SeqCst))));
    let paused = Arc::new(AtomicBool::new(false));
    let p = paused.clone();
    let _ = e.svc.agent_paused.set(Box::new(move |_| p.load(SeqCst)));
    let asleep = Arc::new(AtomicBool::new(false));
    let a = asleep.clone();
    e.svc.set_awake_probe(Arc::new(move |_| !a.load(SeqCst)));
    // the last receive's view, then the disks sleep; the folder read now would look gone
    e.svc.after_receive("laptop");
    asleep.store(true, SeqCst);
    let saved = e.host.folders.lock().unwrap().remove(&PathBuf::from(path)).unwrap();
    // backups stop while the PC is on: within the 7 days, nothing yet
    missed.store(true, SeqCst);
    e.svc.check_freshness();
    assert!(e.notifier.0.lock().unwrap().is_empty());
    // the alert time lowered to 2 days: late at the next check, from the same view
    e.host.folders.lock().unwrap().insert(path.into(), saved);
    let t = task(&e, "PUT", "/v1/pc-backups/targets/laptop", Some(json!({"agent": true, "alert_days": 2, "delete": {"allowed": false, "keep_last": 1, "min_age_days": 0}}))).await;
    assert_eq!(t.status, TaskStatus::Ok, "{:?}", t.error);
    e.host.folders.lock().unwrap().remove(&PathBuf::from(path));
    e.svc.check_freshness();
    e.svc.check_freshness();
    let evs = e.notifier.0.lock().unwrap().clone();
    assert_eq!(evs.len(), 1, "{evs:?}");
    assert_eq!((evs[0].code.as_str(), evs[0].state), ("pcbackup.late", EventState::Firing));
    // the PC turned off (the agent no longer says it missed one): still open, and the timer
    // has nothing to do about it
    missed.store(false, SeqCst);
    e.svc.check_freshness();
    assert_eq!(e.notifier.0.lock().unwrap().len(), 1);
    e.svc.prune_all();
    let now = rynas_tasks::now_ms();
    assert!(e.svc.next_pass_ms(now).is_none_or(|t| t > now));
    // its backups paused: closed without a read, and never as "backups arrive again"
    paused.store(true, SeqCst);
    e.svc.check_freshness();
    let evs = e.notifier.0.lock().unwrap().clone();
    assert_eq!(evs.len(), 2, "{evs:?}");
    assert_eq!((evs[1].code.as_str(), evs[1].state), ("pcbackup.late_closed", EventState::Resolved));
}

/// A folder that cannot be read (its volume locked, a disk missing): the late alert goes on
/// from the last backup received, for a PC with rynas-agent and for one with btrbk.
#[tokio::test]
async fn the_late_alert_counts_on_while_the_folder_is_gone() {
    let e = env();
    let pcs = [("desk", false), ("laptop", true)];
    for (d, agent) in pcs {
        let path = format!("/volume1/backup/{d}");
        e.host.folders.lock().unwrap().insert(path.clone().into(), (true, vec![snap("@home", 3)]));
        let t = task(&e, "POST", "/v1/pc-backups/targets", Some(json!({"device": d, "path": path, "adopt": true, "agent": agent, "alert_days": 7}))).await;
        assert_eq!(t.status, TaskStatus::Ok, "{:?}", t.error);
    }
    // the laptop's agent missed a backup while the PC was on; nothing tells of the other one
    let _ = e.svc.agent_missed.set(Box::new(|d: &str| (d == "laptop").then_some(true)));
    e.svc.set_awake_probe(Arc::new(|_| true));
    e.svc.check_freshness();
    for (d, _) in pcs {
        let last = record(&e, d)["last_received_ms"].as_u64().expect("recorded");
        assert!(rynas_tasks::now_ms() - last >= 3 * 86_400_000, "{last}");
    }
    let saved = std::mem::take(&mut *e.host.folders.lock().unwrap());
    // three days of the seven: nothing yet
    e.svc.check_freshness();
    assert!(e.notifier.0.lock().unwrap().is_empty());
    assert_eq!(detail(&e, "desk").await.target.state, ReceiveState::Missing);
    // past the alert time: told once each, as with the folder there
    for (d, agent) in pcs {
        let body = json!({"agent": agent, "alert_days": 2, "delete": {"allowed": false, "keep_last": 1, "min_age_days": 0}});
        let t = task(&e, "PUT", &format!("/v1/pc-backups/targets/{d}"), Some(body)).await;
        assert_eq!(t.status, TaskStatus::Ok, "{:?}", t.error);
    }
    e.svc.check_freshness();
    e.svc.check_freshness();
    let evs = e.notifier.0.lock().unwrap().clone();
    let told: Vec<_> = evs.iter().map(|x| (x.code.as_str(), x.fields["device"].as_str(), x.fields["hours"].as_str(), x.state)).collect();
    assert_eq!(told, [("pcbackup.quiet", "desk", "72", EventState::Firing), ("pcbackup.late", "laptop", "72", EventState::Firing)]);
    // the timer has nothing left to do at once
    e.svc.prune_all();
    let now = rynas_tasks::now_ms();
    assert!(e.svc.next_pass_ms(now).is_none_or(|t| t > now));
    // the folders are back as they were: still open; a new snapshot closes them
    *e.host.folders.lock().unwrap() = saved;
    e.svc.check_freshness();
    assert_eq!(e.notifier.0.lock().unwrap().len(), 2);
    for f in e.host.folders.lock().unwrap().values_mut() {
        f.1.insert(0, snap("@home", 0));
    }
    e.svc.check_freshness();
    let evs = e.notifier.0.lock().unwrap().clone();
    assert_eq!(evs[2..].iter().map(|x| x.code.as_str()).collect::<Vec<_>>(), ["pcbackup.resumed", "pcbackup.resumed"]);
}

/// A snapshot sent days after it was taken (the PC was offline, or its clock is wrong) carries
/// a manifest as old as itself, never a stale one.
#[tokio::test]
async fn a_snapshot_sent_late_has_no_stale_manifest() {
    let e = env();
    let path = "/volume1/backup/pc";
    // taken ten days ago, received now
    let mut s = snap_u("@", 10);
    s.info.as_mut().unwrap().otime = now_s();
    let name = s.name.clone();
    folder(&e, path, vec![s]);
    let taken_ms = (now_s() - 10 * 86_400) * 1000;
    e.host.manifests.lock().unwrap().insert(
        PathBuf::from(path).join(&name),
        serde_json::to_vec(&json!({"format": 1, "written_at_ms": taken_ms, "boot": {"loader": "grub"}, "btrbk": {"subvolumes": [{"name": "@", "mount": "/"}]}})).unwrap(),
    );
    task(&e, "POST", "/v1/pc-backups/targets", Some(json!({"device": "pc", "path": path, "adopt": true}))).await;
    let b = detail(&e, "pc").await.target.bare_metal;
    assert!(b.ready && b.warnings.is_empty(), "{b:?}");
}

#[tokio::test]
async fn sizes_bare_metal_and_the_new_alerts() {
    let e = env();
    let path = "/volume1/backup/pc";
    let mut entries: Vec<Entry> = (1..=3).flat_map(|d| [snap_u("@", d), snap_u("@home", d)]).collect();
    // @games stopped 10 days ago; an interrupted receive from yesterday
    entries.push(snap_u("@games", 10));
    let mut broken = snap_u("@home", 0);
    broken.info.as_mut().unwrap().readonly = false;
    broken.info.as_mut().unwrap().received_uuid = None;
    broken.info.as_mut().unwrap().otime -= 3600;
    entries.push(broken);
    // (names as the folder has them: one made again later may fall on the next second)
    let newest_root = entries[0].name.clone();
    folder(&e, path, entries);
    // the newest @ snapshot carries a manifest that needs @ and @home
    e.host.manifests.lock().unwrap().insert(
        PathBuf::from(path).join(&newest_root),
        serde_json::to_vec(&json!({"format": 1, "boot": {"loader": "grub"}, "btrbk": {"subvolumes": [{"name": "@", "mount": "/"}, {"name": "@home", "mount": "/home"}, {"name": "@games", "mount": "/home/games"}]}})).unwrap(),
    );
    *e.host.space.lock().unwrap() = Some((10 << 30, 1 << 40));
    task(&e, "POST", "/v1/pc-backups/targets", Some(json!({"device": "pc", "path": path, "adopt": true, "alert_hours": 48}))).await;
    let d = detail(&e, "pc").await;
    let b = &d.target.bare_metal;
    assert_eq!(b.manifest_snapshot.as_deref(), Some(newest_root.as_str()));
    assert_eq!(b.loader.as_deref(), Some("grub"));
    // @games has a snapshot: ready, but the newest run lacks it
    assert!(b.ready, "{b:?}");
    assert_eq!(b.warnings.iter().map(|w| (w.code, w.subject.clone())).collect::<Vec<_>>(), [(BareMetalCode::LatestRunIncomplete, Some("@games".into()))]);
    let codes: Vec<PcIssueCode> = d.target.issues.iter().map(|i| i.code).collect();
    assert_eq!(codes, [PcIssueCode::SubvolumeLate, PcIssueCode::ReceiveFailed, PcIssueCode::LowSpace]);
    assert!(d.list.iter().all(|s| s.size.is_none()) && !d.sizes_from_quota);
    // measure: per subvolume one full search and each pair of neighbours (@ and @home: 1 +
    // 2 each, @games: 1); the second run has nothing to do
    let t = task(&e, "POST", "/v1/pc-backups/targets/pc/sizes", None).await;
    assert_eq!(t.status, TaskStatus::Ok, "{:?}", t.error);
    assert_eq!(e.host.measured.lock().unwrap().len(), 7);
    task(&e, "POST", "/v1/pc-backups/targets/pc/usage", None).await;
    assert_eq!(e.host.measured.lock().unwrap().len(), 7);
    let p = list(&e).await.into_iter().find(|t| t.device == "pc").unwrap();
    assert_eq!(p.measure, PcMeasure::default());
    assert!(p.usage.is_some_and(|u| u.on_disk_bytes() > 0 && u.on_disk_bytes() < u.total_bytes) && !p.usage_stale);
    let d = detail(&e, "pc").await;
    assert!(d.list.iter().filter(|s| !s.incomplete).all(|s| s.size.is_some_and(|z| !z.from_quota)));
    assert!(d.runs[1].referenced_bytes.is_some());
    // the alerts fire once each and close when it is over
    e.svc.check_freshness();
    e.svc.check_freshness();
    let codes = |e: &Env| e.notifier.0.lock().unwrap().iter().map(|ev| (ev.code.clone(), ev.state)).collect::<Vec<_>>();
    // the folder gone (its volume locked): nothing is "backed up again", and it is looked at
    // again once it is back
    assert!(!e.svc.folder_back());
    let saved = e.host.folders.lock().unwrap().remove(&PathBuf::from(path)).unwrap();
    e.svc.check_freshness();
    assert!(!e.svc.folder_back());
    e.host.folders.lock().unwrap().insert(path.into(), saved);
    assert!(e.svc.folder_back());
    e.svc.check_freshness();
    assert!(!e.svc.folder_back());
    let c = codes(&e);
    assert_eq!(c.len(), 3, "{c:?}");
    assert!(c.iter().all(|x| x.1 == EventState::Firing));
    assert!(c.iter().any(|x| x.0 == "pcbackup.subvolume_late") && c.iter().any(|x| x.0 == "pcbackup.receive_failed") && c.iter().any(|x| x.0 == "pcbackup.low_space"));
    *e.host.space.lock().unwrap() = Some((900 << 30, 1 << 40));
    task(&e, "PUT", "/v1/pc-backups/targets/pc", Some(json!({"alert_days": 2, "alert_hours": 48, "delete": {"allowed": true, "keep_last": 1, "min_age_days": 0}, "ignored_groups": ["@games"]}))).await;
    e.svc.check_freshness();
    let c = codes(&e);
    assert_eq!(c.len(), 5, "{c:?}");
    assert!(c[3..].iter().all(|x| x.1 == EventState::Resolved));
    assert!(c[3..].iter().any(|x| x.0 == "pcbackup.space_ok") && c[3..].iter().any(|x| x.0 == "pcbackup.subvolume_resumed"));
    // quota groups win when they are on
    *e.host.quota.lock().unwrap() = Some(d.list.iter().map(|s| (s.name.clone(), (5, 1))).collect());
    let d = detail(&e, "pc").await;
    assert!(d.sizes_from_quota && d.list.iter().all(|s| s.size.is_some_and(|z| z.from_quota && z.referenced_bytes == 5)));
}

#[tokio::test]
async fn the_space_follows_new_backups_where_they_changed() {
    let e = env();
    let path = "/volume1/backup/pc";
    folder(&e, path, (2..=4).map(|d| snap_u("home", d)).collect());
    task(&e, "POST", "/v1/pc-backups/targets", Some(json!({"device": "pc", "path": path, "adopt": true}))).await;
    let pc = |l: Vec<PcTarget>| l.into_iter().find(|t| t.device == "pc").unwrap();
    assert!(pc(list(&e).await).usage.is_none());
    // before: one full search of a 256 MiB tree at the reference speed (1.5 MB/s) and two
    // pairs at 10 s each
    let plan = detail(&e, "pc").await.measure_plan.unwrap();
    assert_eq!(plan, PcMeasurePlan { pairs: 2, walks: 1, walk_tree_bytes: 256 << 20, estimate_s: 199, measured_here: false });
    // one full search and two pairs
    let t = task(&e, "POST", "/v1/pc-backups/targets/pc/usage", None).await;
    assert_eq!(t.status, TaskStatus::Ok, "{:?}", t.error);
    assert_eq!(e.host.measured.lock().unwrap().len(), 3);
    // nothing left to do, and the made-up measure was too quick to teach a speed
    let plan = detail(&e, "pc").await.measure_plan.unwrap();
    assert_eq!((plan.pairs, plan.walks, plan.estimate_s, plan.measured_here), (0, 0, 0, false));
    let first = pc(list(&e).await).usage.unwrap();
    // a new backup: stale until measured; then only the new pair (it also reads what the
    // previous newest holds alone)
    let mut entries = e.host.folders.lock().unwrap().get(std::path::Path::new(path)).unwrap().1.clone();
    entries.push(snap_u("home", 1));
    folder(&e, path, entries);
    assert!(pc(list(&e).await).usage_stale);
    task(&e, "POST", "/v1/pc-backups/targets/pc/usage", None).await;
    assert_eq!(e.host.measured.lock().unwrap().len(), 4);
    let p = pc(list(&e).await);
    assert!(!p.usage_stale && p.usage.unwrap().total_bytes > first.total_bytes);
    assert_eq!((p.measure.task, p.measure.error), (None, None));
}

/// The log of a task.
fn task_log(e: &Env, id: &str) -> String {
    e.ops.tasks.read_log(id, 0, 1 << 20).unwrap().text
}

/// The name of the snapshot with subvolume UUID `uuid` in the folder `path`.
fn name_of(e: &Env, path: &str, uuid: &str) -> String {
    let f = e.host.folders.lock().unwrap();
    f.get(std::path::Path::new(path)).unwrap().1.iter().find(|x| x.info.as_ref().and_then(|i| i.uuid.as_deref()) == Some(uuid)).unwrap().name.clone()
}

/// What the PC folder records in the state directory (the registry file as written).
fn record(e: &Env, device: &str) -> Value {
    let reg: Value = serde_json::from_slice(&std::fs::read(e._dir.path().join("state/pcbackup/targets.json")).unwrap()).unwrap();
    reg["targets"][device].clone()
}

#[tokio::test]
async fn a_snapshot_deleted_during_a_measure_is_listed_again_not_a_failure() {
    let e = env();
    let path = "/volume1/backup/pc";
    folder(&e, path, (1..=4).flat_map(|d| [snap_u("@", d), snap_u("@home", d)]).collect());
    task(&e, "POST", "/v1/pc-backups/targets", Some(json!({"device": "pc", "path": path, "adopt": true}))).await;
    let t = task(&e, "POST", "/v1/pc-backups/targets/pc/usage", None).await;
    assert_eq!(t.status, TaskStatus::Ok, "{:?}", t.error);
    // a new backup; while its space is measured the retention pass deletes the oldest @home
    // snapshot, and the measure meets it in the next line (as a test NAS did on 2026-11-27)
    let mut entries = e.host.folders.lock().unwrap().get(std::path::Path::new(path)).unwrap().1.clone();
    entries.extend([snap_u("@", 0), snap_u("@home", 0)]);
    folder(&e, path, entries);
    let (newest_root, oldest_home) = (name_of(&e, path, "@-0"), name_of(&e, path, "@home-4"));
    e.host.measured.lock().unwrap().clear();
    let dir = PathBuf::from(path);
    *e.host.after_pair.lock().unwrap() = Some(Box::new(move |f| f.get_mut(&dir).unwrap().1.retain(|x| x.name != oldest_home)));
    let t = task(&e, "POST", "/v1/pc-backups/targets/pc/usage", None).await;
    *e.host.after_pair.lock().unwrap() = None;
    assert_eq!((t.status, t.partial.as_deref()), (TaskStatus::Ok, None), "{:?}", t.error);
    let log = task_log(&e, &t.id);
    assert!(log.contains("went away") && log.contains("listed again"), "{log}");
    // the pair compared before the delete is not compared again
    let measured = e.host.measured.lock().unwrap().clone();
    assert_eq!(measured.iter().filter(|m| **m == PathBuf::from(path).join(&newest_root)).count(), 1, "{measured:?}");
    // the figures of the snapshots there now, complete; no error kept
    let p = list(&e).await.into_iter().find(|t| t.device == "pc").unwrap();
    assert!(p.usage.is_some() && !p.usage_stale, "{p:?}");
    assert_eq!(p.measure, PcMeasure::default());
    assert!(detail(&e, "pc").await.list.iter().all(|s| s.size.is_some_and(|z| !z.from_quota)));
    assert!(record(&e, "pc").get("measure_progress").is_none());
}

#[tokio::test]
async fn pairs_compared_before_a_failure_are_kept() {
    let e = env();
    let path = "/volume1/backup/pc";
    folder(&e, path, (1..=5).map(|d| snap_u("home", d)).collect());
    task(&e, "POST", "/v1/pc-backups/targets", Some(json!({"device": "pc", "path": path, "adopt": true}))).await;
    // the third of four pairs fails: a real failure, said as such; the two pairs before it
    // are in the record (so also after a restart of rynasd), the figures are not
    *e.host.fail_after.lock().unwrap() = Some(2);
    let t = task(&e, "POST", "/v1/pc-backups/targets/pc/usage", None).await;
    assert_eq!(t.status, TaskStatus::Error);
    assert!(t.error.as_deref().is_some_and(|x| x.contains("Input/output error")), "{:?}", t.error);
    assert_eq!(e.host.measured.lock().unwrap().len(), 2);
    assert_eq!(record(&e, "pc")["measure_progress"]["pairs"].as_array().map(Vec::len), Some(2));
    let p = list(&e).await.into_iter().find(|t| t.device == "pc").unwrap();
    assert!(p.usage.is_none() && p.measure.error.as_deref().is_some_and(|x| x.contains("Input/output error")), "{p:?}");
    // the next measure compares only the other two, then makes the full search of the anchor
    let t = task(&e, "POST", "/v1/pc-backups/targets/pc/usage", None).await;
    assert_eq!(t.status, TaskStatus::Ok, "{:?}", t.error);
    assert_eq!(e.host.measured.lock().unwrap().len(), 2 + 2 + 1);
    assert!(task_log(&e, &t.id).contains("2 pairs taken from an earlier measure"));
    assert!(record(&e, "pc").get("measure_progress").is_none());
    let p = list(&e).await.into_iter().find(|t| t.device == "pc").unwrap();
    assert!(p.usage.is_some() && !p.usage_stale && p.measure.error.is_none(), "{p:?}");
}

/// A Measure asked while one runs is owed even when the running one fails: it runs at its end.
#[tokio::test]
async fn a_measure_asked_during_one_that_fails_still_runs() {
    use std::sync::mpsc;
    let e = env();
    let path = "/volume1/backup/pc";
    folder(&e, path, (1..=5).map(|d| snap_u("home", d)).collect());
    task(&e, "POST", "/v1/pc-backups/targets", Some(json!({"device": "pc", "path": path, "adopt": true}))).await;
    // the first pair waits until the second Measure is asked; the pair after it fails
    let (in_pair, wait_in_pair) = mpsc::channel::<()>();
    let (go, wait_go) = mpsc::channel::<()>();
    let mut first = Some((in_pair, wait_go));
    *e.host.after_pair.lock().unwrap() = Some(Box::new(move |_| {
        if let Some((tx, rx)) = first.take() {
            let _ = tx.send(());
            let _ = rx.recv();
        }
    }));
    *e.host.fail_after.lock().unwrap() = Some(1);
    async fn measure(e: &Env) -> String {
        let (s, b) = call(e, "POST", "/v1/pc-backups/targets/pc/usage", None).await;
        assert_eq!(s, StatusCode::ACCEPTED, "{}", String::from_utf8_lossy(&b));
        serde_json::from_slice::<TaskStarted>(&b).unwrap().task_id
    }
    let id = measure(&e).await;
    let mut waited = 0;
    while wait_in_pair.try_recv().is_err() {
        waited += 1;
        assert!(waited < 250, "the measure never reached its first pair");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(measure(&e).await, id, "the running measure answers");
    go.send(()).unwrap();
    for _ in 0..250 {
        if e.ops.tasks.get(&id).is_some_and(|t| t.status.is_finished()) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    *e.host.after_pair.lock().unwrap() = None;
    let t = e.ops.tasks.get(&id).unwrap();
    assert_eq!(t.status, TaskStatus::Ok, "{:?}", t.error);
    assert!(task_log(&e, &id).contains("once more"), "{}", task_log(&e, &id));
    let p = list(&e).await.into_iter().find(|t| t.device == "pc").unwrap();
    assert!(p.usage.is_some() && p.measure.error.is_none(), "{p:?}");
}

/// The space measures rynas started by itself, once there are at least `n` and none runs.
async fn auto_measures(e: &Env, n: usize) -> Vec<TaskInfo> {
    for _ in 0..250 {
        let mut all: Vec<TaskInfo> = e.ops.tasks.list(1000).into_iter().filter(|t| t.kind == "pcbackup.usage" && t.user == "rynas").collect();
        if all.len() >= n && all.iter().all(|t| t.status.is_finished()) {
            all.sort_by_key(|t| t.start_ms);
            return all;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("no {n} automatic measures ended");
}

/// An agent folder `laptop` at `path` with a paired PC, a first backup received and measured
/// by a person: (the agent's token, the snapshot's name, its received UUID).
async fn measured_agent_pc(e: &Env, path: &str) -> (String, String, String) {
    use rynas_btrfs::send_stream::fake::stream;
    let t = task(e, "POST", "/v1/pc-backups/targets", Some(json!({"device": "laptop", "path": path, "agent": true}))).await;
    assert_eq!(t.status, TaskStatus::Ok, "{:?}", t.error);
    let (s, b) = call(e, "POST", "/v1/pcbackup/pairings", Some(json!({"btrfs_target": "laptop"}))).await;
    assert_eq!(s, StatusCode::CREATED, "{}", String::from_utf8_lossy(&b));
    let code = serde_json::from_slice::<rynas_api_types::pcagent::PairingCreated>(&b).unwrap().code;
    let (s, b) = agent_call(e, None, "POST", "/v1/pcbackup/agent/pair", json!({"code": code, "hostname": "laptop"}).to_string().into_bytes()).await;
    assert_eq!(s, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
    let tok = serde_json::from_slice::<rynas_api_types::pcagent::PairResponse>(&b).unwrap().token;
    let n1 = agent_name("@home", 3);
    let uri = format!("/v1/pcbackup/agent/btrfs/receive?snapshot={n1}&parent=none");
    let (s, b) = agent_call(e, Some(&tok), "POST", &uri, zst(&stream(&n1, "0d7dc2d7-878a-5446-8596-6b5b6b0214a1", None))).await;
    assert_eq!(s, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
    let r1 = serde_json::from_slice::<rynas_api_types::pcagent::AgentBtrfsReceived>(&b).unwrap();
    // (the pass after that receive ends first: a folder never measured is not measured then)
    tokio::time::sleep(Duration::from_millis(300)).await;
    let t = task(e, "POST", "/v1/pc-backups/targets/laptop/usage", None).await;
    assert_eq!(t.status, TaskStatus::Ok, "{:?}", t.error);
    (tok, n1, r1.received_uuid)
}

/// The agent's progress report of run `run_id`, then a check that it was taken.
async fn agent_status(e: &Env, tok: &str, run_id: &str) {
    let (s, _) = agent_call(e, Some(tok), "POST", "/v1/pcbackup/agent/status", json!({"run_id": run_id, "phase": "uploading"}).to_string().into_bytes()).await;
    assert_eq!(s, StatusCode::NO_CONTENT);
}

/// The agent's report of the end of run `run_id`.
async fn agent_report(e: &Env, tok: &str, run_id: &str, ok: bool) {
    let now = rynas_tasks::now_ms();
    let report = json!({"run_id": run_id, "started_ms": now - 60_000, "ended_ms": now, "ok": ok, "error": (!ok).then_some("the network went away")});
    let (s, b) = agent_call(e, Some(tok), "POST", "/v1/pcbackup/agent/report", report.to_string().into_bytes()).await;
    assert_eq!(s, StatusCode::NO_CONTENT, "{}", String::from_utf8_lossy(&b));
}

#[tokio::test]
async fn the_space_is_measured_once_a_backup_run_is_over() {
    use rynas_btrfs::send_stream::fake::stream;
    let (e, _agent) = env_agent();
    let path = "/volume1/backup/laptop";
    let recv = |snap: &str, parent: &str| format!("/v1/pcbackup/agent/btrfs/receive?snapshot={snap}&parent={parent}");
    let received = |b: &[u8]| serde_json::from_slice::<rynas_api_types::pcagent::AgentBtrfsReceived>(b).unwrap();
    let (tok, n1, r1_uuid) = measured_agent_pc(&e, path).await;

    // a run going on (the agent reports its progress): a receive is not measured yet, the
    // run's other subvolumes and the retention pass may follow
    let run_id = format!("run-{}", rynas_tasks::now_ms());
    agent_status(&e, &tok, &run_id).await;
    let n2 = agent_name("@home", 2);
    let (s, b) = agent_call(&e, Some(&tok), "POST", &recv(&n2, &n1), zst(&stream(&n2, "0d7dc2d7-878a-5446-8596-6b5b6b0214a2", Some(&r1_uuid)))).await;
    assert_eq!(s, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
    let r2 = received(&b);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(e.ops.tasks.list(1000).iter().all(|t| t.kind != "pcbackup.usage" || t.user != "rynas"));
    assert_eq!(record(&e, "laptop")["measure_pending"], true);
    // the run's report: one measure of the whole backup, by rynas
    agent_report(&e, &tok, &run_id, true).await;
    let done = auto_measures(&e, 1).await;
    assert_eq!((done.len(), done[0].status, done[0].partial.as_deref()), (1, TaskStatus::Ok, None), "{:?}", done[0].error);
    assert!(e.host.measured.lock().unwrap().contains(&PathBuf::from(path).join(&n2)));
    assert!(!detail(&e, "laptop").await.target.usage_stale);
    assert!(record(&e, "laptop").get("measure_pending").is_none());

    // a run that received nothing (the PC failed before sending): its report touches nothing
    // of the folder, not even the record (the folder's disks may sleep)
    let file = e._dir.path().join("state/pcbackup/targets.json");
    let written = std::fs::metadata(&file).unwrap().modified().unwrap();
    let empty_run = format!("run-{}", rynas_tasks::now_ms() + 1);
    agent_status(&e, &tok, &empty_run).await;
    agent_report(&e, &tok, &empty_run, false).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(auto_measures(&e, 1).await.len(), 1);
    assert_eq!(std::fs::metadata(&file).unwrap().modified().unwrap(), written);

    // no run reported (an agent between runs, or one that does not report progress): measured
    // after the receive's retention pass. Snapshots that keep coming while it measures end it
    // in part, which is no news for rynas's own measure (no notification), unlike a failure
    let dir = PathBuf::from(path);
    let mut k = 0i64;
    *e.host.after_pair.lock().unwrap() = Some(Box::new(move |f| {
        k += 1;
        let mut s = snap_u("@home", 0);
        s.name = format!("@home.{}", rynas_btrfs::name::long_timestamp(now_s() + k * 3600));
        s.info.as_mut().unwrap().uuid = Some(format!("arrived-{k}"));
        f.get_mut(&dir).unwrap().1.push(s);
    }));
    let n3 = agent_name("@home", 1);
    let (s, b) = agent_call(&e, Some(&tok), "POST", &recv(&n3, &n2), zst(&stream(&n3, "0d7dc2d7-878a-5446-8596-6b5b6b0214a3", Some(&r2.received_uuid)))).await;
    assert_eq!(s, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
    let done = auto_measures(&e, 2).await;
    *e.host.after_pair.lock().unwrap() = None;
    let t = done.iter().find(|t| t.id != done[0].id).unwrap();
    assert_eq!(t.status, TaskStatus::Ok, "{:?}", t.error);
    assert!(t.partial.as_deref().is_some_and(|p| p.contains("kept changing")), "{:?}", t.partial);
    assert!(rynas_notify::checks::task_event(t).is_none());
    assert!(detail(&e, "laptop").await.target.usage_stale);
    // a person's measure then finishes it, from the pairs already compared
    let t = task(&e, "POST", "/v1/pc-backups/targets/laptop/usage", None).await;
    assert_eq!((t.status, t.partial.as_deref()), (TaskStatus::Ok, None), "{:?}", t.error);
    assert!(!detail(&e, "laptop").await.target.usage_stale);
}

#[tokio::test]
async fn a_backup_whose_run_never_reports_is_measured_by_the_hourly_pass() {
    use rynas_btrfs::send_stream::fake::stream;
    let (e, agent) = env_agent();
    let path = "/volume1/backup/laptop";
    let (tok, n1, r1_uuid) = measured_agent_pc(&e, path).await;
    // the last subvolume of a run arrives, then the agent goes away without its report
    let run_id = format!("run-{}", rynas_tasks::now_ms());
    agent_status(&e, &tok, &run_id).await;
    let n2 = agent_name("@home", 2);
    let uri = format!("/v1/pcbackup/agent/btrfs/receive?snapshot={n2}&parent={n1}");
    let (s, b) = agent_call(&e, Some(&tok), "POST", &uri, zst(&stream(&n2, "0d7dc2d7-878a-5446-8596-6b5b6b0214a2", Some(&r1_uuid)))).await;
    assert_eq!(s, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(record(&e, "laptop")["measure_pending"], true);
    let none = |e: &Env| e.ops.tasks.list(1000).iter().all(|t| t.kind != "pcbackup.usage" || t.user != "rynas");
    // the hourly pass while the run still looks alive (its progress is recent): nothing
    e.svc.set_awake_probe(Arc::new(|_| true));
    e.svc.measure_left_backups();
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(none(&e));
    // the run's progress grew old (here: dropped), but the folder's disks sleep: nothing,
    // they are never woken for it, and it stays noted (also across a restart: in the record)
    agent.clear_progress("laptop");
    e.svc.set_awake_probe(Arc::new(|_| false));
    e.svc.measure_left_backups();
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(none(&e));
    assert_eq!(record(&e, "laptop")["measure_pending"], true);
    // the first hourly pass with the disks awake measures the backup it left
    e.svc.set_awake_probe(Arc::new(|_| true));
    e.svc.measure_left_backups();
    let done = auto_measures(&e, 1).await;
    assert_eq!((done.len(), done[0].status, done[0].partial.as_deref()), (1, TaskStatus::Ok, None), "{:?}", done[0].error);
    assert!(e.host.measured.lock().unwrap().contains(&PathBuf::from(path).join(&n2)));
    assert!(record(&e, "laptop").get("measure_pending").is_none());
    assert!(!detail(&e, "laptop").await.target.usage_stale);
    // taken up once: the next pass has nothing to do
    e.svc.measure_left_backups();
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(auto_measures(&e, 1).await.len(), 1);
}

#[tokio::test]
async fn no_manifest_is_not_ready() {
    let e = env();
    folder(&e, "/volume1/backup/pc", vec![snap_u("@", 1)]);
    task(&e, "POST", "/v1/pc-backups/targets", Some(json!({"device": "pc", "path": "/volume1/backup/pc", "adopt": true}))).await;
    let b = list(&e).await.remove(0).bare_metal;
    assert!(!b.ready);
    assert_eq!(b.missing.iter().map(|g| g.code).collect::<Vec<_>>(), [BareMetalCode::NoManifest]);
}

/// The PC agent's settings as `GET /v1/pcbackup` shows them can be saved back as they are
/// (a derived default once showed a share of memory of 0, which the PUT refused), and 0 is
/// taken as the default share.
#[tokio::test]
async fn agent_settings_round_trip() {
    let (e, _agent) = env_agent();
    let (s, b) = call(&e, "GET", "/v1/pcbackup", None).await;
    assert_eq!(s, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
    let o: Value = serde_json::from_slice(&b).unwrap();
    let settings = o["settings"].clone();
    assert_eq!(settings["maintenance_memory_pct"], 40, "{settings}");
    assert_eq!(settings["maintenance_hour"], 4, "{settings}");
    let (s, b) = call(&e, "PUT", "/v1/pcbackup/settings", Some(settings.clone())).await;
    assert_eq!(s, StatusCode::NO_CONTENT, "{}", String::from_utf8_lossy(&b));
    let mut zero = settings;
    zero["maintenance_memory_pct"] = json!(0);
    let (s, b) = call(&e, "PUT", "/v1/pcbackup/settings", Some(zero)).await;
    assert_eq!(s, StatusCode::NO_CONTENT, "{}", String::from_utf8_lossy(&b));
    let (_, b) = call(&e, "GET", "/v1/pcbackup", None).await;
    assert_eq!(serde_json::from_slice::<Value>(&b).unwrap()["settings"]["maintenance_memory_pct"], 40);
}

/// Cancel takes back a "Back up now" the PC has not taken yet (off, asleep): nothing stays
/// waiting; once the PC took it, Cancel is queued for the run.
#[tokio::test]
async fn cancel_takes_back_an_untaken_backup_now() {
    let (e, _agent) = env_agent();
    let t = task(&e, "POST", "/v1/pc-backups/targets", Some(json!({"device": "laptop", "path": "/volume1/backup/laptop", "agent": true}))).await;
    assert_eq!(t.status, TaskStatus::Ok, "{:?}", t.error);
    let (_, b) = call(&e, "POST", "/v1/pcbackup/pairings", Some(json!({"btrfs_target": "laptop"}))).await;
    let code = serde_json::from_slice::<rynas_api_types::pcagent::PairingCreated>(&b).unwrap().code;
    let (s, b) = agent_call(&e, None, "POST", "/v1/pcbackup/agent/pair", json!({"code": code, "hostname": "laptop"}).to_string().into_bytes()).await;
    assert_eq!(s, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
    let token = serde_json::from_slice::<rynas_api_types::pcagent::PairResponse>(&b).unwrap().token;
    let command = |e: &Env| {
        let app = e.app.clone();
        async move {
            let req = Request::builder().uri("/v1/pcbackup/devices/laptop").header("x-rynas-user", "admin").body(Body::empty()).unwrap();
            let r = app.oneshot(req).await.unwrap();
            let v: Value = serde_json::from_slice(&to_bytes(r.into_body(), 1 << 20).await.unwrap()).unwrap();
            v["device"]["command"].clone()
        }
    };
    // (a later millisecond than the pairing's contact: the PC has not seen the command)
    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    let (s, _) = call(&e, "POST", "/v1/pcbackup/devices/laptop/backup-now", None).await;
    assert_eq!(s, StatusCode::NO_CONTENT);
    assert!(!command(&e).await.is_null());
    let (s, _) = call(&e, "POST", "/v1/pcbackup/devices/laptop/cancel", None).await;
    assert_eq!(s, StatusCode::NO_CONTENT);
    assert!(command(&e).await.is_null(), "{}", command(&e).await);
    // taken by the PC (its plan read after the command): Cancel is queued
    call(&e, "POST", "/v1/pcbackup/devices/laptop/backup-now", None).await;
    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    let (s, _) = agent_call(&e, Some(&token), "GET", "/v1/pcbackup/agent/plan", Vec::new()).await;
    assert_eq!(s, StatusCode::OK);
    call(&e, "POST", "/v1/pcbackup/devices/laptop/cancel", None).await;
    assert!(!command(&e).await.is_null());
}

// ------------------------------------------------------------------ rynas-agent's btrfs method

/// The memory host plus the agent side (`/v1/pcbackup/…`) linked to it, as rynasd wires them.
fn env_agent() -> (Env, Arc<rynasd::pc_agent::PcAgent>) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("root");
    let state_dir = dir.path().join("state");
    std::fs::create_dir_all(&root).unwrap();
    let sys = Arc::new(MemorySystem::new("nas"));
    let config = Arc::new(Config::open(ConfigOptions::new(&state_dir, &root), sys, Vec::new()).unwrap());
    let tasks = TaskManager::new(dir.path().join("tasks"), "nas", TaskConfig::default()).unwrap();
    let mut ops = Ops::new(config, tasks);
    // the agent side's console takes the administrators from Ops
    ops.admins = AdminPolicy::new(vec!["rynas-admin".into()], groups);
    let ops = Arc::new(ops);
    let notifier = Arc::new(MemoryNotifier::default());
    let clock = Arc::new(ManualClock::new(1_800_000_000_000));
    let totp = Arc::new(TotpManager::new(MemoryStorage::default(), clock.clone(), "rynas"));
    let mut st = DaemonState::new(Arc::new(NoAuth), totp, clock);
    st.ops = Some(ops.clone());
    let host = Arc::new(MemoryReceive::new());
    let svc = PcBackup::new(
        ops.clone(),
        host.clone(),
        notifier.clone(),
        state_dir.clone(),
        AdminPolicy::new(vec!["rynas-admin".into()], groups),
        "nas".into(),
    );
    // no worker is ever started: a btrfs PC has no repository
    let agent = rynasd::pc_agent::PcAgent::new(
        ops.clone(),
        notifier.clone(),
        state_dir,
        true,
        rynas_backup::Launch::Direct { exe: "/nonexistent/rynas-backup-worker".into() },
        Arc::new(tokio::sync::Semaphore::new(1)),
        None,
        "nas".into(),
    );
    agent.bind_btrfs(svc.clone());
    st.pc_backup = Some(svc.clone());
    st.pc_agent = Some(agent.clone());
    (Env { _dir: dir, app: router(st), ops, host, svc, notifier }, agent)
}

/// An agent call: device token (or none), raw body.
async fn agent_call(e: &Env, token: Option<&str>, method: &str, uri: &str, body: Vec<u8>) -> (StatusCode, Vec<u8>) {
    let ct = if body.first() == Some(&b'{') { "application/json" } else { "application/zstd" };
    let mut req = Request::builder().method(method).uri(uri).header(header::CONTENT_TYPE, ct);
    if let Some(t) = token {
        req = req.header(header::AUTHORIZATION, format!("Bearer {t}"));
    }
    let r = e.app.clone().oneshot(req.body(Body::from(body)).unwrap()).await.unwrap();
    let s = r.status();
    (s, to_bytes(r.into_body(), 1 << 20).await.unwrap().to_vec())
}

fn zst(data: &[u8]) -> Vec<u8> {
    zstd::stream::encode_all(data, 3).unwrap()
}

/// A btrbk `long` name for the subvolume, `hours_ago` back (the receive refuses future names).
fn agent_name(prefix: &str, hours_ago: i64) -> String {
    format!("{prefix}.{}", rynas_btrfs::name::long_timestamp(now_s() - hours_ago * 3600))
}

async fn listing(e: &Env, token: &str) -> rynas_api_types::pcagent::AgentBtrfsListing {
    let (s, b) = agent_call(e, Some(token), "GET", "/v1/pcbackup/agent/btrfs/snapshots", Vec::new()).await;
    assert_eq!(s, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
    serde_json::from_slice(&b).unwrap()
}

#[tokio::test]
async fn agent_folder_pairing_listing_and_receive() {
    use rynas_btrfs::send_stream::fake::stream;
    let (e, _agent) = env_agent();
    let path = "/volume1/backup/laptop";
    // an agent folder takes no key
    let (s, b) = call(&e, "POST", "/v1/pc-backups/targets", Some(json!({"device": "laptop", "path": path, "agent": true, "public_key": KEY}))).await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{}", String::from_utf8_lossy(&b));
    let t = task(&e, "POST", "/v1/pc-backups/targets", Some(json!({"device": "laptop", "path": path, "agent": true, "retention": {"owner": "pc"}}))).await;
    assert_eq!(t.status, TaskStatus::Ok, "{:?}", t.error);
    let tg = list(&e).await.remove(0);
    assert!(tg.agent);
    assert_eq!(tg.retention.owner, RetentionOwner::Nas, "the agent never deletes: retention is the NAS's");
    // no SSH account, key line or sudoers line for it
    assert!(!keys(&e).contains("laptop"));
    assert!(e.host.sudo_roots.lock().unwrap().is_none());
    assert_eq!(e.host.folder_meta(std::path::Path::new(path)), Some((0, 0, 0o700)));
    assert!(detail(&e, "laptop").await.manifest_hook.is_empty());

    // pairing into it: the device takes the folder's name, no repository
    let (s, _) = call(&e, "POST", "/v1/pcbackup/pairings", Some(json!({"btrfs_target": "nope"}))).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    let (s, b) = call(&e, "POST", "/v1/pcbackup/pairings", Some(json!({"btrfs_target": "laptop", "description": "desk"}))).await;
    assert_eq!(s, StatusCode::CREATED, "{}", String::from_utf8_lossy(&b));
    let code = serde_json::from_slice::<rynas_api_types::pcagent::PairingCreated>(&b).unwrap().code;
    let pair = json!({"code": code, "hostname": "some-host"}).to_string().into_bytes();
    let (s, b) = agent_call(&e, None, "POST", "/v1/pcbackup/agent/pair", pair).await;
    assert_eq!(s, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
    let p: rynas_api_types::pcagent::PairResponse = serde_json::from_slice(&b).unwrap();
    assert_eq!((p.device.as_str(), p.group.as_str(), p.repo_password.as_str()), ("laptop", "", ""));
    assert_eq!(p.plan.method, rynas_api_types::pcagent::PcMethod::Btrfs);
    let first = p.token.clone();
    // paired again (agent reinstalled): same device, new token, the old one stops
    let (s, b) = call(&e, "POST", "/v1/pcbackup/pairings", Some(json!({"btrfs_target": "laptop"}))).await;
    assert_eq!(s, StatusCode::CREATED, "{}", String::from_utf8_lossy(&b));
    let code = serde_json::from_slice::<rynas_api_types::pcagent::PairingCreated>(&b).unwrap().code;
    let pair = json!({"code": code, "hostname": "new-host"}).to_string().into_bytes();
    let (s, b) = agent_call(&e, None, "POST", "/v1/pcbackup/agent/pair", pair).await;
    assert_eq!(s, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
    let p: rynas_api_types::pcagent::PairResponse = serde_json::from_slice(&b).unwrap();
    assert_eq!(p.device, "laptop");
    let tok = p.token.clone();
    assert_ne!(tok, first);
    // no local CA in this NAS (no TLS service): the agent keeps the certificate pin
    assert!(p.trust.is_none());
    let (s, _) = agent_call(&e, Some(&tok), "GET", "/v1/pcbackup/agent/trust", Vec::new()).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    let (s, _) = agent_call(&e, None, "GET", "/v1/pcbackup/agent/trust", Vec::new()).await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
    let (s, _) = agent_call(&e, Some(&first), "GET", "/v1/pcbackup/agent/btrfs/snapshots", Vec::new()).await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
    let dev: Value = serde_json::from_slice(&call(&e, "GET", "/v1/pcbackup/devices/laptop", None).await.1).unwrap();
    assert_eq!(dev["device"]["hostname"], "new-host");
    assert_eq!(dev["device"]["description"], "desk");

    // listing: token needed
    let (s, _) = agent_call(&e, None, "GET", "/v1/pcbackup/agent/btrfs/snapshots", Vec::new()).await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
    let (s, _) = agent_call(&e, Some("0000"), "GET", "/v1/pcbackup/agent/btrfs/snapshots", Vec::new()).await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
    assert!(listing(&e, &tok).await.snapshots.is_empty());

    // a full send, then an incremental one on it
    let n1 = agent_name("@home", 2);
    let recv = |snap: &str, parent: &str| format!("/v1/pcbackup/agent/btrfs/receive?snapshot={snap}&parent={parent}");
    let u1 = "0d7dc2d7-878a-5446-8596-6b5b6b021473";
    let (s, b) = agent_call(&e, Some(&tok), "POST", &recv(&n1, "none"), zst(&stream(&n1, u1, None))).await;
    assert_eq!(s, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
    let r1: rynas_api_types::pcagent::AgentBtrfsReceived = serde_json::from_slice(&b).unwrap();
    assert_eq!(r1.name, n1);
    assert!(r1.bytes > 0);
    let l = listing(&e, &tok).await;
    assert_eq!(l.snapshots.len(), 1);
    assert!(l.snapshots[0].complete);
    assert_eq!(l.snapshots[0].received_uuid.as_deref(), Some(r1.received_uuid.as_str()));
    // the same name again
    let (s, b) = agent_call(&e, Some(&tok), "POST", &recv(&n1, "none"), zst(&stream(&n1, u1, None))).await;
    assert_eq!((s, err(&b).code.as_str()), (StatusCode::CONFLICT, "already_exists"));
    let n2 = agent_name("@home", 1);
    let u2 = "4704ff2c-f735-d741-b649-cc1f58aea7f6";
    let (s, b) = agent_call(&e, Some(&tok), "POST", &recv(&n2, &n1), zst(&stream(&n2, u2, Some(&r1.received_uuid)))).await;
    assert_eq!(s, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
    assert_eq!(listing(&e, &tok).await.snapshots.len(), 2);
    let r2: rynas_api_types::pcagent::AgentBtrfsReceived = serde_json::from_slice(&b).unwrap();
    // what each backup sent stays with its snapshot
    let sent: Vec<(String, Option<u64>)> = detail(&e, "laptop").await.list.into_iter().map(|s| (s.name, s.sent_bytes)).collect();
    assert!(sent.contains(&(n1.clone(), Some(r1.bytes))) && sent.contains(&(n2.clone(), Some(r2.bytes))), "{sent:?}");

    // a PC whose clock went back: a name dated two days before the last one is refused
    let back = agent_name("@home", 49);
    let (s, b) = agent_call(&e, Some(&tok), "POST", &recv(&back, "none"), zst(&stream(&back, u1, None))).await;
    assert_eq!((s, err(&b).code.as_str()), (StatusCode::CONFLICT, "snapshot_backdated"));
    assert!(err(&b).message.contains(&n2), "{}", err(&b).message);
    assert_eq!(listing(&e, &tok).await.snapshots.len(), 2);

    // refused before anything is received: bad names, another subvolume's parent, a parent
    // the NAS does not have, a busy folder
    let n3 = agent_name("@home", 0);
    for (uri, code) in [
        (recv("x", "none"), StatusCode::BAD_REQUEST),
        (recv("@home.29991231T0000", "none"), StatusCode::BAD_REQUEST),
        (recv("../x.20261112T0300", "none"), StatusCode::BAD_REQUEST),
        (recv(&n3, &agent_name("@", 2)), StatusCode::BAD_REQUEST),
        (recv(&n3, &n3), StatusCode::BAD_REQUEST),
    ] {
        let (s, b) = agent_call(&e, Some(&tok), "POST", &uri, zst(&stream(&n3, u2, None))).await;
        assert_eq!(s, code, "{uri}: {}", String::from_utf8_lossy(&b));
    }
    // a parent the NAS does not have: its own code, so the agent sends in full
    let (s, b) = agent_call(&e, Some(&tok), "POST", &recv(&n3, &agent_name("@home", 30)), zst(&stream(&n3, u2, None))).await;
    assert_eq!((s, err(&b).code.as_str()), (StatusCode::CONFLICT, rynas_api_types::pcagent::PARENT_MISSING));
    e.host.busy.lock().unwrap().push(path.into());
    let (s, b) = agent_call(&e, Some(&tok), "POST", &recv(&n3, "none"), zst(&stream(&n3, u2, None))).await;
    assert_eq!((s, err(&b).code.as_str()), (StatusCode::CONFLICT, "busy"));
    e.host.busy.lock().unwrap().clear();

    // streams that do not match what was announced fail, and what they left goes at once
    for body in [
        zst(&stream("evil.20261112T0300", u2, None)),
        zst(&stream(&n3, u2, Some(u1))),
        zst(b"not a stream"),
        b"not zstd".to_vec(),
        Vec::new(),
    ] {
        let (s, b) = agent_call(&e, Some(&tok), "POST", &recv(&n3, "none"), body).await;
        assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{}", String::from_utf8_lossy(&b));
    }
    let l = listing(&e, &tok).await;
    assert_eq!(l.snapshots.len(), 2, "{l:?}");
    // what they left was in the staging folder, and went with it
    let deleted = e.host.deleted.lock().unwrap().clone();
    assert!(!deleted.is_empty());
    assert!(deleted.iter().all(|d| d.starts_with(&format!("{path}/.incoming/"))), "{deleted:?}");
    assert!(e.host.staged.lock().unwrap().is_empty());
    // a stream that leaves something next to its subvolume (a file through a symlink, say):
    // the snapshot never reaches the folder
    e.host.staged_extra.lock().unwrap().push("big-file".into());
    let (s, b) = agent_call(&e, Some(&tok), "POST", &recv(&n3, "none"), zst(&stream(&n3, u2, None))).await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{}", String::from_utf8_lossy(&b));
    assert!(err(&b).message.contains("entries"), "{}", String::from_utf8_lossy(&b));
    assert_eq!(listing(&e, &tok).await.snapshots.len(), 2);
    assert!(e.host.staged.lock().unwrap().is_empty());
    e.host.staged_extra.lock().unwrap().clear();
    // a stream that names another subvolume (the receive created another name)
    *e.host.receive_as.lock().unwrap() = Some("other.20261112T0300".into());
    let (s, _) = agent_call(&e, Some(&tok), "POST", &recv(&n3, "none"), zst(&stream(&n3, u2, None))).await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
    *e.host.receive_as.lock().unwrap() = None;
    assert_eq!(listing(&e, &tok).await.snapshots.len(), 2);
    // incremental on a parent whose UUID the stream does not carry
    let (s, _) = agent_call(&e, Some(&tok), "POST", &recv(&n3, &n2), zst(&stream(&n3, u2, Some(u1)))).await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
    // not enough room on the volume
    *e.host.space.lock().unwrap() = Some((512 << 20, 4 << 30));
    let (s, _) = agent_call(&e, Some(&tok), "POST", &recv(&n3, "none"), zst(&stream(&n3, u2, None))).await;
    assert_eq!(s, StatusCode::PAYLOAD_TOO_LARGE);
    *e.host.space.lock().unwrap() = None;

    // the PC keeps the btrfs method (no repository to fall back to), gets a restore code
    // for its btrfs snapshots (B3), and its folder's runs and retention are the B1 ones
    let dev: Value = serde_json::from_slice(&call(&e, "GET", "/v1/pcbackup/devices/laptop", None).await.1).unwrap();
    let mut settings = dev["device"]["settings"].clone();
    settings["method"] = json!("files");
    let (s, _) = call(&e, "PUT", "/v1/pcbackup/devices/laptop", Some(settings)).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    let (s, _) = call(&e, "POST", "/v1/pcbackup/devices/laptop/restore-code", None).await;
    assert_eq!(s, StatusCode::CREATED);
    let d = detail(&e, "laptop").await;
    assert_eq!(d.list.len(), 2);
    assert_eq!(d.runs.len(), 2);
    assert!(d.list.iter().any(|x| x.parent && x.name == n2));

    // switching the folder to btrbk over SSH: the key line comes, the agent's receive stops
    task(&e, "PUT", "/v1/pc-backups/targets/laptop", Some(json!({"agent": false, "public_key": KEY, "alert_days": 3, "delete": {"allowed": false, "keep_last": 1, "min_age_days": 0}}))).await;
    assert!(keys(&e).contains("--device laptop"));
    let (s, _) = agent_call(&e, Some(&tok), "GET", "/v1/pcbackup/agent/btrfs/snapshots", Vec::new()).await;
    assert_eq!(s, StatusCode::CONFLICT);
    // and back: the key line goes, the chain is still there
    let t = task(&e, "PUT", "/v1/pc-backups/targets/laptop", Some(json!({"agent": true, "alert_days": 3, "delete": {"allowed": false, "keep_last": 1, "min_age_days": 0}}))).await;
    assert_eq!(t.status, TaskStatus::Ok, "{:?}", t.error);
    assert!(!keys(&e).contains("--device laptop"));
    assert_eq!(listing(&e, &tok).await.snapshots.len(), 2);

    // revoked: the token stops, the snapshots stay
    let t = task(&e, "DELETE", "/v1/pcbackup/devices/laptop", None).await;
    assert_eq!(t.status, TaskStatus::Ok, "{:?}", t.error);
    let (s, _) = agent_call(&e, Some(&tok), "GET", "/v1/pcbackup/agent/btrfs/snapshots", Vec::new()).await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
    assert_eq!(detail(&e, "laptop").await.list.len(), 2);
}

#[tokio::test]
async fn an_agent_folder_removed_and_made_again_does_not_take_the_old_token() {
    use rynas_btrfs::send_stream::fake::stream;
    let (e, agent) = env_agent();
    let mk = |dev: &'static str| json!({"device": dev, "path": format!("/volume1/backup/{dev}"), "agent": true});
    for d in ["laptop", "desk"] {
        let t = task(&e, "POST", "/v1/pc-backups/targets", Some(mk(d))).await;
        assert_eq!(t.status, TaskStatus::Ok, "{:?}", t.error);
    }
    let (_, b) = call(&e, "POST", "/v1/pcbackup/pairings", Some(json!({"btrfs_target": "laptop"}))).await;
    let code = serde_json::from_slice::<rynas_api_types::pcagent::PairingCreated>(&b).unwrap().code;
    let (_, b) = agent_call(&e, None, "POST", "/v1/pcbackup/agent/pair", json!({"code": code, "hostname": "h"}).to_string().into_bytes()).await;
    let tok = serde_json::from_slice::<rynas_api_types::pcagent::PairResponse>(&b).unwrap().token;
    let n1 = agent_name("@", 2);
    let uri = format!("/v1/pcbackup/agent/btrfs/receive?snapshot={n1}&parent=none");
    let (s, b) = agent_call(&e, Some(&tok), "POST", &uri, zst(&stream(&n1, "0d7dc2d7-878a-5446-8596-6b5b6b021473", None))).await;
    assert_eq!(s, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
    // the receive did not see the other PC's folder
    assert_eq!(*e.host.hidden.lock().unwrap(), ["/volume1/backup/desk"]);

    // the folder goes: the PC (btrfs method only) is revoked with it
    let t = task(&e, "DELETE", "/v1/pc-backups/targets/laptop", None).await;
    assert_eq!(t.status, TaskStatus::Ok, "{:?}", t.error);
    assert!(agent.snapshot().devices["laptop"].revoked);
    // made again under the same name: the old token gets nowhere
    let t = task(&e, "POST", "/v1/pc-backups/targets", Some(json!({"device": "laptop", "path": "/volume1/backup/laptop2", "agent": true}))).await;
    assert_eq!(t.status, TaskStatus::Ok, "{:?}", t.error);
    let (s, _) = agent_call(&e, Some(&tok), "GET", "/v1/pcbackup/agent/btrfs/snapshots", Vec::new()).await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);

    // a PC still bound to an older folder of the same name (the binding is the folder's
    // identity, not its name) is refused until the method is chosen again
    agent
        .edit(|r| {
            let d = r.devices.get_mut("laptop").unwrap();
            d.revoked = false;
            d.token_sha = rynasd::pc_agent::sha_hex(tok.as_bytes());
            Ok(())
        })
        .unwrap();
    let (s, b) = agent_call(&e, Some(&tok), "GET", "/v1/pcbackup/agent/btrfs/snapshots", Vec::new()).await;
    assert_eq!(s, StatusCode::CONFLICT, "{}", String::from_utf8_lossy(&b));
    let dev: Value = serde_json::from_slice(&call(&e, "GET", "/v1/pcbackup/devices/laptop", None).await.1).unwrap();
    let mut settings = dev["device"]["settings"].clone();
    settings["method"] = json!("files");
    // (no repository: files is refused) — choosing btrfs again rebinds only when it changes
    let (s, _) = call(&e, "PUT", "/v1/pcbackup/devices/laptop", Some(settings.clone())).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    agent.edit(|r| {
        r.devices.get_mut("laptop").unwrap().btrfs_folder = None;
        Ok(())
    })
    .unwrap();
    settings["method"] = json!("btrfs");
    let (s, b) = call(&e, "PUT", "/v1/pcbackup/devices/laptop", Some(settings)).await;
    assert_eq!(s, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
    assert_eq!(listing(&e, &tok).await.snapshots.len(), 0);
}

#[tokio::test]
async fn switching_a_btrbk_folder_to_the_agent_keeps_the_chain() {
    let (e, agent) = env_agent();
    folder(&e, "/volume1/backup/pc", vec![snap_u("@", 2), snap_u("@home", 2)]);
    task(&e, "POST", "/v1/pc-backups/targets", Some(json!({"device": "pc", "path": "/volume1/backup/pc", "adopt": true, "public_key": KEY}))).await;
    assert!(keys(&e).contains("--device pc"));
    // a file PC of that name cannot switch to btrfs while the folder is btrbk's
    assert!(!agent.btrfs.get().unwrap().has_agent_target("pc"));
    let t = task(&e, "PUT", "/v1/pc-backups/targets/pc", Some(json!({"agent": true, "public_key": "", "alert_days": 3, "delete": {"allowed": true, "keep_last": 1, "min_age_days": 0}}))).await;
    assert_eq!(t.status, TaskStatus::Ok, "{:?}", t.error);
    assert!(agent.btrfs.get().unwrap().has_agent_target("pc"));
    // the last SSH PC went: no account, sudoers or keys left behind
    assert!(e.host.sudo_roots.lock().unwrap().is_none());
    let tg = list(&e).await.remove(0);
    assert!(tg.agent && tg.public_key.is_empty());
    assert_eq!(tg.retention.owner, RetentionOwner::Nas);
    assert_eq!(tg.snapshots, 2);
    // a key with the agent is refused
    let (s, _) = call(&e, "PUT", "/v1/pc-backups/targets/pc", Some(json!({"public_key": KEY, "alert_days": 3, "delete": {"allowed": true, "keep_last": 1, "min_age_days": 0}}))).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
}


/// B3: a restore session reads the btrfs snapshots of its own PC only (a btrbk folder with
/// no PC record here): a new code replacing the earlier one, listing with runs, the
/// manifest, the legacy files, the send stream, its refusals, the scope, the report that
/// ends it.
#[tokio::test]
async fn btrfs_restore_session_reads_only_its_own_pc() {
    use rynas_api_types::pcagent::{RestoreBtrfsListing, RestoreChoice, RestoreLegacy, RestoreSession};
    let (e, _agent) = env_agent();
    let (path, other) = ("/volume1/backup/casa", "/volume1/backup/other");
    for (d, p) in [("casa", path), ("other", other)] {
        let t = task(&e, "POST", "/v1/pc-backups/targets", Some(json!({"device": d, "path": p, "public_key": KEY}))).await;
        assert_eq!(t.status, TaskStatus::Ok, "{:?}", t.error);
    }
    let mut broken = snap_u("@home", 0);
    broken.info.as_mut().unwrap().readonly = false;
    broken.info.as_mut().unwrap().received_uuid = None;
    let broken_name = broken.name.clone();
    let snaps = vec![snap_u("@", 1), snap_u("@home", 1), snap_u("@", 2), snap_u("@home", 2), broken];
    // (names as the folder has them: one made again later may fall on the next second)
    let (newest, older, home) = (snaps[0].name.clone(), snaps[2].name.clone(), snaps[1].name.clone());
    folder(&e, path, snaps);
    folder(&e, other, vec![snap_u("@", 1)]);
    e.host.manifests.lock().unwrap().insert(
        PathBuf::from(path).join(&newest),
        serde_json::to_vec(&json!({"format": 1, "written_at_ms": 1, "hostname": "casa", "boot": {"uefi": true, "loader": "systemd_boot", "initramfs": "mkinitcpio"}, "disks": [], "btrbk": {"snapshot_dir": "/mnt/pool/btrbk_snapshots", "subvolumes": [{"name": "@", "path": "@", "mount": "/"}, {"name": "@home", "path": "@home", "mount": "/home"}]}})).unwrap(),
    );
    e.host.legacy.lock().unwrap().insert(
        PathBuf::from(path).join(&older),
        RestoreLegacy { snapshot: older.clone(), fstab: Some("UUID=x / btrfs subvol=@ 0 0\n".into()), boot_backups: vec!["20261101_post".into()], ..Default::default() },
    );

    // a restore code for a folder of btrfs snapshots only (no PC record), none for nothing
    let (s, _) = call(&e, "POST", "/v1/pcbackup/devices/nope/restore-code", None).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    let (s, b) = call(&e, "POST", "/v1/pcbackup/devices/casa/restore-code", None).await;
    assert_eq!(s, StatusCode::CREATED, "{}", String::from_utf8_lossy(&b));
    let first = serde_json::from_slice::<Value>(&b).unwrap()["code"].as_str().unwrap().to_string();
    // a new code replaces the earlier one
    let (s, b) = call(&e, "POST", "/v1/pcbackup/devices/casa/restore-code", None).await;
    assert_eq!(s, StatusCode::CREATED);
    let code = serde_json::from_slice::<Value>(&b).unwrap()["code"].as_str().unwrap().to_string();
    let (s, _) = agent_call(&e, None, "POST", "/v1/pcbackup/agent/restore/login", json!({"code": first}).to_string().into_bytes()).await;
    assert_eq!(s, StatusCode::UNAUTHORIZED, "the earlier code no longer works");
    let (s, b) = agent_call(&e, None, "POST", "/v1/pcbackup/agent/restore/login", json!({"code": code}).to_string().into_bytes()).await;
    assert_eq!(s, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
    let sess: RestoreSession = serde_json::from_slice(&b).unwrap();
    let d = &sess.devices[0];
    assert_eq!((d.device.as_str(), d.group.as_str(), d.repo_password.as_str(), d.btrfs), ("casa", "", "", true));
    let tok = sess.token.clone();
    // the code was used up
    let (s, _) = agent_call(&e, None, "POST", "/v1/pcbackup/agent/restore/login", json!({"code": code}).to_string().into_bytes()).await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);

    let base = "/v1/pcbackup/agent/restore/btrfs";
    // the listing: every snapshot with its subvolume, the runs, the manifest's snapshot
    let (s, b) = agent_call(&e, Some(&tok), "GET", &format!("{base}/casa/snapshots"), Vec::new()).await;
    assert_eq!(s, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
    let l: RestoreBtrfsListing = serde_json::from_slice(&b).unwrap();
    assert_eq!(l.snapshots.len(), 5);
    assert!(l.snapshots.iter().any(|x| x.name == broken_name && x.incomplete));
    assert!(l.runs.len() >= 2);
    assert_eq!(l.manifest_snapshot.as_deref(), Some(newest.as_str()));
    assert!(!l.agent);
    // scope: only this session's PC, only with the session's token
    let (s, _) = agent_call(&e, Some(&tok), "GET", &format!("{base}/other/snapshots"), Vec::new()).await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    let (s, _) = agent_call(&e, None, "GET", &format!("{base}/casa/snapshots"), Vec::new()).await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
    let (s, _) = agent_call(&e, Some("0000"), "GET", &format!("{base}/casa/send?snapshot={newest}"), Vec::new()).await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);

    // the manifest as the PC wrote it; none, or a bad name
    let (s, b) = agent_call(&e, Some(&tok), "GET", &format!("{base}/casa/manifest?snapshot={newest}"), Vec::new()).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(serde_json::from_slice::<Value>(&b).unwrap()["format"], 1);
    let (s, _) = agent_call(&e, Some(&tok), "GET", &format!("{base}/casa/manifest?snapshot={home}"), Vec::new()).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    for bad in ["../x.20261101T0300", "x", ""] {
        let (s, _) = agent_call(&e, Some(&tok), "GET", &format!("{base}/casa/manifest?snapshot={bad}"), Vec::new()).await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "{bad}");
    }
    // the legacy files of a root snapshot without manifest
    let (s, b) = agent_call(&e, Some(&tok), "GET", &format!("{base}/casa/legacy?snapshot={older}"), Vec::new()).await;
    assert_eq!(s, StatusCode::OK);
    let lg: RestoreLegacy = serde_json::from_slice(&b).unwrap();
    assert_eq!(lg.boot_backups, vec!["20261101_post".to_string()]);

    // the stream: zstd of what btrfs send writes for a received snapshot
    let r = e.app.clone().oneshot(Request::builder().uri(format!("{base}/casa/send?snapshot={newest}")).header(header::AUTHORIZATION, format!("Bearer {tok}")).body(Body::empty()).unwrap()).await.unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    assert_eq!(r.headers().get(header::CONTENT_TYPE).unwrap(), "application/zstd");
    let raw = zstd::stream::decode_all(&to_bytes(r.into_body(), 1 << 20).await.unwrap()[..]).unwrap();
    let (name, uuid, clone) = rynas_btrfs::send_stream::first_subvolume(&raw).unwrap();
    assert_eq!((name.as_str(), uuid.as_deref(), clone), (newest.as_str(), Some("6f1c2a8e-0d3b-4c5e-9a7f-000000000001"), None));
    assert_eq!(e.host.sent.lock().unwrap().len(), 1);
    // refused: an interrupted receive, a missing one, a bad name
    for (q, code) in [
        (format!("snapshot={broken_name}"), StatusCode::NOT_FOUND),
        ("snapshot=@.20200101T0000".to_string(), StatusCode::NOT_FOUND),
        ("snapshot=../x.20261101T0300".to_string(), StatusCode::BAD_REQUEST),
    ] {
        let (s, b) = agent_call(&e, Some(&tok), "GET", &format!("{base}/casa/send?{q}"), Vec::new()).await;
        assert_eq!(s, code, "{q}: {}", String::from_utf8_lossy(&b));
    }
    // a receive or a retention pass holds the folder: busy
    e.host.busy.lock().unwrap().push(path.into());
    let (s, b) = agent_call(&e, Some(&tok), "GET", &format!("{base}/casa/send?snapshot={newest}"), Vec::new()).await;
    assert_eq!((s, err(&b).code.as_str()), (StatusCode::CONFLICT, "busy"));
    e.host.busy.lock().unwrap().clear();
    assert_eq!(e.host.sent.lock().unwrap().len(), 1, "nothing was sent while busy");

    // the report ends the session (a btrbk folder has no PC history: the log is kept)
    let rep = json!({"device": "casa", "version": "btrfs x", "ok": true, "message": "restored", "log": "..."}).to_string().into_bytes();
    let (s, _) = agent_call(&e, Some(&tok), "POST", "/v1/pcbackup/agent/restore/report", rep).await;
    assert_eq!(s, StatusCode::NO_CONTENT);
    let (s, _) = agent_call(&e, Some(&tok), "GET", &format!("{base}/casa/snapshots"), Vec::new()).await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);

    // the administrator login's choice lists the btrfs folders too
    let (s, b) = call(&e, "POST", "/v1/pcbackup/restore-choice", None).await;
    assert_eq!(s, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
    let c: RestoreChoice = serde_json::from_slice(&b).unwrap();
    let names: Vec<&str> = c.devices.iter().map(|d| d.device.as_str()).collect();
    assert_eq!(names, vec!["casa", "other"]);
}

// ------------------------------------------------------------------ restore approved from a phone

/// A call of the restore TUI from `ip`: poll token (or none), JSON body; `tls`: rynas-web
/// says the connection was TLS.
async fn tui_req(e: &Env, ip: &str, tls: bool, token: Option<&str>, method: &str, uri: &str, body: Option<Value>) -> (StatusCode, Vec<u8>) {
    let mut req = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::CONTENT_TYPE, "application/json")
        .header(rynas_auth::ipc::CLIENT_ADDR_HEADER, ip);
    if tls {
        req = req.header(rynas_auth::ipc::CLIENT_TLS_HEADER, "1");
    }
    if let Some(t) = token {
        req = req.header(header::AUTHORIZATION, format!("Bearer {t}"));
    }
    let r = e.app.clone().oneshot(req.body(body.map(|b| Body::from(b.to_string())).unwrap_or_default()).unwrap()).await.unwrap();
    let s = r.status();
    (s, to_bytes(r.into_body(), 1 << 20).await.unwrap().to_vec())
}

async fn tui_call(e: &Env, ip: &str, token: Option<&str>, method: &str, uri: &str, body: Option<Value>) -> (StatusCode, Vec<u8>) {
    tui_req(e, ip, false, token, method, uri, body).await
}

const REQS: &str = "/v1/pcbackup/agent/restore-requests";

/// The test NAS has no TLS: the flow runs over plain HTTP, allowed here.
fn allow_http(agent: &rynasd::pc_agent::PcAgent) {
    agent
        .edit(|r| {
            r.settings.restore_requests_over_http = true;
            Ok(())
        })
        .unwrap();
}

/// A request as the TUI makes it: commitment, then the secret revealed. Returns what the NAS
/// answered and the code the TUI shows.
struct Asked {
    c: rynas_api_types::pcagent::RestoreRequestCreated,
    code: String,
}

async fn create(e: &Env, ip: &str, pc: &str, secret: &str) -> rynas_api_types::pcagent::RestoreRequestCreated {
    use rynasd::pc_agent::approval;
    let (s, b) = tui_call(e, ip, None, "POST", REQS, Some(json!({"pc": pc, "fingerprint": "", "commit": approval::commitment(secret)}))).await;
    assert_eq!(s, StatusCode::CREATED, "{}", String::from_utf8_lossy(&b));
    // nothing but these five: no PC, no match, no code
    let v: Value = serde_json::from_slice(&b).unwrap();
    let mut keys: Vec<&str> = v.as_object().unwrap().keys().map(String::as_str).collect();
    keys.sort();
    assert_eq!(keys, ["expires_ms", "id", "nonce", "poll_token", "sid"]);
    serde_json::from_slice(&b).unwrap()
}

async fn ask(e: &Env, ip: &str, pc: &str) -> Asked {
    use rynasd::pc_agent::approval;
    let secret = format!("{:064x}", rynas_tasks::now_ms() as u128 * 7919 + pc.len() as u128 + ip.len() as u128 * 31);
    let c = create(e, ip, pc, &secret).await;
    let (s, b) = tui_call(e, ip, Some(&c.poll_token), "POST", &format!("{REQS}/{}/reveal", c.id), Some(json!({"secret": secret}))).await;
    assert_eq!(s, StatusCode::NO_CONTENT, "{}", String::from_utf8_lossy(&b));
    let code = approval::compare_code(&secret, &c.nonce, "");
    Asked { c, code }
}

async fn poll(e: &Env, c: &rynas_api_types::pcagent::RestoreRequestCreated, wait: u64) -> (StatusCode, Option<rynas_api_types::pcagent::RestoreRequestPoll>) {
    let (s, b) = tui_call(e, "192.168.1.10", Some(&c.poll_token), "GET", &format!("{REQS}/{}?wait={wait}", c.id), None).await;
    (s, serde_json::from_slice(&b).ok())
}

async fn pending(e: &Env) -> Vec<rynas_api_types::pcagent::RestoreRequestView> {
    let (s, b) = call(e, "GET", "/v1/pcbackup/restore-requests", None).await;
    assert_eq!(s, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
    serde_json::from_slice(&b).unwrap()
}

/// A btrfs folder "casa" (no PC record): a PC the NAS can restore.
async fn casa(e: &Env) {
    let path = "/volume1/backup/casa";
    let t = task(e, "POST", "/v1/pc-backups/targets", Some(json!({"device": "casa", "path": path, "public_key": KEY}))).await;
    assert_eq!(t.status, TaskStatus::Ok, "{:?}", t.error);
    folder(e, path, vec![snap_u("@", 1)]);
}

/// The whole life of a request: what the requester learns, the match, the list (no code in
/// it), the event, the push, the long poll woken by the approval with the typed code, the
/// restore code that works once for that PC only, the security notification, double
/// decisions.
#[tokio::test]
async fn a_restore_request_approved_from_a_phone_opens_one_restore() {
    use rynas_api_types::devices::PushAction;
    use rynas_api_types::notify::{NewEvent, NotifyCategory};
    use rynas_api_types::pcagent::*;
    use rynasd::pc_agent::approval;
    let (e, agent) = env_agent();
    allow_http(&agent);
    casa(&e).await;
    let pushed: Arc<std::sync::Mutex<Vec<(NewEvent, PushAction)>>> = Arc::default();
    let p2 = pushed.clone();
    assert!(agent.restore_push.set(Arc::new(move |ev, a| p2.lock().unwrap().push((ev, a)))).is_ok());
    let mut events = agent.approvals.subscribe();
    e.notifier.take();

    // bad names, a bad commitment, a bad fingerprint
    for bad in ["", "   ", "a\u{7}b"] {
        let (s, _) = tui_call(&e, "192.168.1.10", None, "POST", REQS, Some(json!({"pc": bad, "commit": "ab".repeat(32)}))).await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "{bad:?}");
    }
    let (s, _) = tui_call(&e, "192.168.1.10", None, "POST", REQS, Some(json!({"pc": "casa", "commit": "xyz"}))).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    let (s, _) = tui_call(&e, "192.168.1.10", None, "POST", REQS, Some(json!({"pc": "casa", "fingerprint": "AB:CD", "commit": "ab".repeat(32)}))).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    assert!(pending(&e).await.is_empty());

    let a = ask(&e, "192.168.1.10", "CASA").await;
    let c = a.c.clone();
    assert!(c.id.len() == 16 && c.id.bytes().all(|b| b.is_ascii_hexdigit()));
    assert_eq!(c.poll_token.len(), 64);
    assert_eq!(c.sid.len(), 22);
    // the administrators see it: claim, match, address, plain HTTP; never the code
    let list = pending(&e).await;
    assert_eq!(list.len(), 1);
    let v = &list[0];
    assert_eq!((v.id.as_str(), v.pc.as_str(), v.device.as_deref(), v.from_ip.as_str(), v.tls, v.same_pc), (c.id.as_str(), "CASA", Some("casa"), "192.168.1.10", false, 0));
    assert_eq!(v.expires_ms - v.created_ms, RESTORE_REQUEST_TTL_MS);
    let (_, raw) = call(&e, "GET", "/v1/pcbackup/restore-requests", None).await;
    assert!(!String::from_utf8_lossy(&raw).contains(&a.code), "the code is never in the list");
    // not for other users
    let (s, _) = call_as(&e, "bob", "GET", "/v1/pcbackup/restore-requests", None).await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    let (s, _) = call_as(&e, "bob", "POST", &format!("/v1/pcbackup/restore-requests/{}/approve", c.id), Some(json!({"code": a.code}))).await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    // the event and the push with its action (no code)
    let (name, data) = events.try_recv().unwrap();
    assert_eq!(name, approval::EV_REQUEST);
    assert_eq!(&serde_json::from_str::<RestoreRequestView>(&data).unwrap(), v);
    let (ev, action) = pushed.lock().unwrap().remove(0);
    assert_eq!(
        action,
        PushAction {
            kind: "pc_restore".into(),
            request: c.id.clone(),
            pc: "CASA".into(),
            device: Some("casa".into()),
            from_ip: "192.168.1.10".into(),
            tls: false,
            same_pc: 0,
            expires_ms: c.expires_ms,
        }
    );
    assert!(!serde_json::to_string(&action).unwrap().contains(&a.code));
    // stored quietly (the phones get this push, no channel a copy), the HTTP variant
    assert_eq!((ev.code.as_str(), ev.category, ev.state, ev.quiet), ("pcbackup.restore_request_http", NotifyCategory::Backup, EventState::Firing, true));
    assert_eq!(ev.fields.get("request"), Some(&c.id));
    assert!(!ev.fields.values().any(|f| f.contains(&a.code)) && !ev.body.contains(&a.code));
    assert!(ev.actions[0].url.contains(&c.id));

    // the poll needs the token; a wrong one is "unknown" too
    let (s, _) = tui_call(&e, "192.168.1.10", None, "GET", &format!("{REQS}/{}", c.id), None).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    let (s, _) = tui_call(&e, "192.168.1.10", Some(&"0".repeat(64)), "GET", &format!("{REQS}/{}", c.id), None).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    let (s, p) = poll(&e, &c, 0).await;
    assert_eq!((s, p.unwrap().state), (StatusCode::OK, RestoreRequestState::Pending));

    // the approver must type the code: missing → 400, wrong → code_mismatch
    let url = format!("/v1/pcbackup/restore-requests/{}/approve", c.id);
    let (s, b) = call(&e, "POST", &url, Some(json!({}))).await;
    assert_eq!((s, err(&b).field.as_deref()), (StatusCode::BAD_REQUEST, Some("code")));
    let wrong = if a.code == "000000" { "111111" } else { "000000" };
    let (s, b) = call(&e, "POST", &url, Some(json!({"code": wrong}))).await;
    assert_eq!((s, err(&b).code.as_str()), (StatusCode::BAD_REQUEST, "code_mismatch"));

    // a long poll waits, and the approval wakes it with a restore code for that PC
    let started = std::time::Instant::now();
    let waiting = {
        let (app, c) = (e.app.clone(), c.clone());
        tokio::spawn(async move {
            let req = Request::builder()
                .uri(format!("{REQS}/{}?wait=20", c.id))
                .header(header::AUTHORIZATION, format!("Bearer {}", c.poll_token))
                .header(rynas_auth::ipc::CLIENT_ADDR_HEADER, "192.168.1.10")
                .body(Body::empty())
                .unwrap();
            let r = app.oneshot(req).await.unwrap();
            serde_json::from_slice::<RestoreRequestPoll>(&to_bytes(r.into_body(), 1 << 20).await.unwrap()).unwrap()
        })
    };
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!waiting.is_finished(), "the poll waits while pending");
    let typed = restore_code_text(&a.code);
    let (s, b) = call(&e, "POST", &url, Some(json!({"code": typed}))).await;
    assert_eq!(s, StatusCode::NO_CONTENT, "{}", String::from_utf8_lossy(&b));
    let p = waiting.await.unwrap();
    assert!(started.elapsed() < Duration::from_secs(10));
    assert_eq!(p.state, RestoreRequestState::Approved);
    let ap = p.approval.unwrap();
    assert_eq!(ap.device, "casa");
    assert!(ap.expires_ms > rynas_tasks::now_ms() + RESTORE_REQUEST_TTL_MS);
    let (name, data) = events.try_recv().unwrap();
    assert_eq!(name, approval::EV_RESOLVED);
    assert_eq!(serde_json::from_str::<RestoreRequestResolved>(&data).unwrap(), RestoreRequestResolved { id: c.id.clone(), outcome: RestoreRequestState::Approved });
    assert!(pending(&e).await.is_empty());
    // decided once: approve, deny again → 409; unknown → 404
    for what in ["approve", "deny"] {
        let (s, _) = call(&e, "POST", &format!("/v1/pcbackup/restore-requests/{}/{what}", c.id), Some(json!({"code": a.code}))).await;
        assert_eq!(s, StatusCode::CONFLICT, "{what}");
    }
    let (s, _) = call(&e, "POST", "/v1/pcbackup/restore-requests/00000000000000ff/approve", Some(json!({"device": "casa", "code": "123456"}))).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    let sent = e.notifier.take();
    let resolved = sent.iter().find(|n| n.code.starts_with("pcbackup.restore_request")).unwrap();
    assert!(resolved.state == EventState::Resolved && resolved.quiet);
    let sec = sent.iter().find(|n| n.code == "pcbackup.restore_approved").unwrap();
    assert_eq!(sec.category, NotifyCategory::Security);
    assert!(!sec.quiet, "the security notification reaches every channel");
    assert_eq!((sec.fields["device"].as_str(), sec.fields["user"].as_str(), sec.fields["from_ip"].as_str()), ("casa", "admin", "192.168.1.10"));

    // the code opens one read-only session for that PC only, once
    let (s, b) = agent_call(&e, None, "POST", "/v1/pcbackup/agent/restore/login", json!({"code": ap.code}).to_string().into_bytes()).await;
    assert_eq!(s, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
    let sess: RestoreSession = serde_json::from_slice(&b).unwrap();
    assert_eq!(sess.devices.iter().map(|d| d.device.as_str()).collect::<Vec<_>>(), ["casa"]);
    let now = rynas_tasks::now_ms();
    assert!(sess.expires_ms <= now + 3600 * 1000 && sess.expires_ms > now + 3500 * 1000);
    let (s, _) = agent_call(&e, Some(&sess.token), "GET", "/v1/pcbackup/agent/restore/btrfs/other/snapshots", Vec::new()).await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    let (s, _) = agent_call(&e, None, "POST", "/v1/pcbackup/agent/restore/login", json!({"code": ap.code}).to_string().into_bytes()).await;
    assert_eq!(s, StatusCode::UNAUTHORIZED, "one-time");
    assert_eq!(poll(&e, &c, 0).await.0, StatusCode::NOT_FOUND, "its request is done");

    // the PC list for the approver's choice
    let (s, b) = call(&e, "GET", "/v1/pcbackup/devices", None).await;
    assert_eq!(s, StatusCode::OK);
    let pcs: Vec<RestorablePc> = serde_json::from_slice(&b).unwrap();
    assert_eq!(pcs, vec![RestorablePc { device: "casa".into(), description: pcs[0].description.clone(), hostname: String::new(), files: false, btrfs: true }]);
}

/// B1, commit-reveal: a request is invisible until its secret is revealed; a secret that does
/// not match the commitment is refused and the request is gone (one chance); a party in the
/// middle that relays with its own secret and shows the TUI another nonce cannot make the
/// two codes agree, so its approval needs the NAS' code, which the TUI never shows.
#[tokio::test]
async fn a_party_in_the_middle_cannot_match_the_code() {
    use rynas_api_types::pcagent::*;
    use rynasd::pc_agent::approval;
    let (e, agent) = env_agent();
    allow_http(&agent);
    casa(&e).await;
    // the TUI commits to its secret and talks to the MITM, which talks to the NAS with its own
    let r_t = "7".repeat(64);
    let r_m = "3".repeat(64);
    let mitm_fp = "BB".repeat(32);
    let c = create(&e, "192.168.1.66", "casa", &r_m).await;
    assert!(pending(&e).await.is_empty(), "nothing shown before the reveal");
    // the MITM would like the NAS to use the TUI's secret: it does not match its commitment
    let (s, _) = tui_call(&e, "192.168.1.66", Some(&c.poll_token), "POST", &format!("{REQS}/{}/reveal", c.id), Some(json!({"secret": r_t}))).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    assert_eq!(poll(&e, &c, 0).await.0, StatusCode::NOT_FOUND, "the one chance is spent");
    // again, honestly with its own secret: the NAS' code is fixed by r_m and the NAS' nonce
    let c = create(&e, "192.168.1.66", "casa", &r_m).await;
    let (s, _) = tui_call(&e, "192.168.1.66", Some(&c.poll_token), "POST", &format!("{REQS}/{}/reveal", c.id), Some(json!({"secret": r_m}))).await;
    assert_eq!(s, StatusCode::NO_CONTENT);
    let (s, _) = tui_call(&e, "192.168.1.66", Some(&c.poll_token), "POST", &format!("{REQS}/{}/reveal", c.id), Some(json!({"secret": r_m}))).await;
    assert_eq!(s, StatusCode::CONFLICT, "revealed once");
    let nas_code = approval::compare_code(&r_m, &c.nonce, "");
    // the TUI's code: its own secret (unknown to the MITM when it chose the nonce), the MITM's
    // certificate; whatever nonce the MITM shows, none of these give the NAS' digits
    let tui_codes: Vec<String> = (0..64u32).map(|n| approval::compare_code(&r_t, &format!("{n:032x}"), &mitm_fp)).collect();
    let shown = tui_codes.iter().find(|x| **x != nas_code).unwrap().clone();
    // the administrator types what the PC shows: refused
    let (s, b) = call(&e, "POST", &format!("/v1/pcbackup/restore-requests/{}/approve", c.id), Some(json!({"code": shown}))).await;
    assert_eq!((s, err(&b).code.as_str()), (StatusCode::BAD_REQUEST, "code_mismatch"));
    // three wrong codes deny the request
    for _ in 0..2 {
        let (s, _) = call(&e, "POST", &format!("/v1/pcbackup/restore-requests/{}/approve", c.id), Some(json!({"code": shown}))).await;
        assert_eq!(s, StatusCode::BAD_REQUEST);
    }
    assert_eq!(poll(&e, &c, 0).await.1.unwrap().state, RestoreRequestState::Denied);
    // over TLS the TUI must name the certificate it sees, and it must be the NAS' own
    let (s, b) = tui_req(&e, "192.168.1.67", true, None, "POST", REQS, Some(json!({"pc": "casa", "fingerprint": "", "commit": approval::commitment(&r_t)}))).await;
    assert_eq!((s, err(&b).field.as_deref()), (StatusCode::BAD_REQUEST, Some("fingerprint")));
    let (s, b) = tui_req(&e, "192.168.1.67", true, None, "POST", REQS, Some(json!({"pc": "casa", "fingerprint": mitm_fp, "commit": approval::commitment(&r_t)}))).await;
    assert_eq!((s, err(&b).code.as_str()), (StatusCode::CONFLICT, "certificate_mismatch"));
}

/// N1: the certificate a TUI pins is the one served for the address it used: the interface's
/// own over its HTTPS port, rynas-caddy's (the `.local` leaf, an ACME or imported one) through
/// the proxy. A request over TLS is accepted with any certificate this NAS presents, the code
/// is made from that one, the overview lists them all; another certificate is refused.
#[tokio::test]
async fn a_request_pins_the_certificate_served_on_its_path() {
    use rynas_api_types::pcagent::*;
    use rynasd::pc_agent::approval;
    let (e, agent) = env_agent();
    casa(&e).await;
    let interface = format!("{}AA", "AA:".repeat(31));
    let caddy = format!("{}CC", "CC:".repeat(31));
    let served = vec![
        ServedCertificate { fingerprint: interface.clone(), names: vec!["192.168.1.5".into()] },
        ServedCertificate { fingerprint: caddy.clone(), names: vec!["nas.local".into(), "*.nas.example.org".into()] },
    ];
    let s2 = served.clone();
    assert!(agent.served_certs.set(Arc::new(move || s2.clone())).is_ok());
    // what the web interface shows for the restore code's command comes from the same list
    let (_, b) = call(&e, "GET", "/v1/pcbackup", None).await;
    let o: PcBackupOverview = serde_json::from_slice(&b).unwrap();
    assert_eq!(o.served_certificates, served);
    // plain HTTP stays off: these requests are TLS (directly, or rynas-caddy saying so)
    for (ip, fp) in [("192.168.1.20", &interface), ("192.168.1.21", &caddy)] {
        let secret = "4".repeat(64);
        let (s, b) = tui_req(&e, ip, true, None, "POST", REQS, Some(json!({"pc": "casa", "fingerprint": fp.to_lowercase(), "commit": approval::commitment(&secret)}))).await;
        assert_eq!(s, StatusCode::CREATED, "{}", String::from_utf8_lossy(&b));
        let c: RestoreRequestCreated = serde_json::from_slice(&b).unwrap();
        let (s, _) = tui_req(&e, ip, true, Some(&c.poll_token), "POST", &format!("{REQS}/{}/reveal", c.id), Some(json!({"secret": secret}))).await;
        assert_eq!(s, StatusCode::NO_CONTENT);
        let v = pending(&e).await.into_iter().find(|v| v.id == c.id).unwrap();
        assert!(v.tls);
        // the code the TUI shows (from the certificate it saw) is the one the NAS checks
        let code = approval::compare_code(&secret, &c.nonce, fp);
        let (s, b) = call(&e, "POST", &format!("/v1/pcbackup/restore-requests/{}/approve", c.id), Some(json!({"code": code}))).await;
        assert_eq!(s, StatusCode::NO_CONTENT, "{}", String::from_utf8_lossy(&b));
    }
    // a certificate this NAS does not present
    let (s, b) = tui_req(&e, "192.168.1.22", true, None, "POST", REQS, Some(json!({"pc": "casa", "fingerprint": "EE:".repeat(31) + "EE", "commit": approval::commitment(&"4".repeat(64))}))).await;
    assert_eq!((s, err(&b).code.as_str()), (StatusCode::CONFLICT, "certificate_mismatch"));
}

/// M4 and M2: plain HTTP needs the setting; only the allowed addresses may ask; "Deny and
/// block".
#[tokio::test]
async fn where_restore_requests_may_come_from() {
    use rynasd::pc_agent::approval;
    let (e, agent) = env_agent();
    let body = || Some(json!({"pc": "casa", "commit": approval::commitment(&"1".repeat(64))}));
    // plain HTTP is off by default
    let (s, b) = tui_call(&e, "192.168.1.10", None, "POST", REQS, body()).await;
    assert_eq!((s, err(&b).code.as_str()), (StatusCode::FORBIDDEN, "forbidden"));
    allow_http(&agent);
    // the Internet is not the local network
    let (s, _) = tui_call(&e, "203.0.113.7", None, "POST", REQS, body()).await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    let (s, _) = tui_call(&e, "2001:db8::7", None, "POST", REQS, body()).await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    // an own list replaces the defaults (and is checked)
    let (_, b) = call(&e, "GET", "/v1/pcbackup", None).await;
    let mut settings = serde_json::from_slice::<Value>(&b).unwrap()["settings"].clone();
    settings["restore_request_sources"] = json!(["10.0.0.0/33"]);
    let (s, b) = call(&e, "PUT", "/v1/pcbackup/settings", Some(settings.clone())).await;
    assert_eq!((s, err(&b).field.as_deref()), (StatusCode::BAD_REQUEST, Some("restore_request_sources")));
    agent
        .edit(|r| {
            r.settings.restore_request_sources = vec!["203.0.113.0/24".into()];
            Ok(())
        })
        .unwrap();
    let (s, b) = tui_call(&e, "203.0.113.7", None, "POST", REQS, body()).await;
    assert_eq!(s, StatusCode::CREATED, "{}", String::from_utf8_lossy(&b));
    let (s, _) = tui_call(&e, "192.168.1.10", None, "POST", REQS, body()).await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    agent
        .edit(|r| {
            r.settings.restore_request_sources.clear();
            Ok(())
        })
        .unwrap();
    // deny and block: that address makes no new requests for an hour, others still may
    let a = ask(&e, "192.168.5.5", "casa").await;
    let (s, _) = call(&e, "POST", &format!("/v1/pcbackup/restore-requests/{}/deny", a.c.id), Some(json!({"block": true}))).await;
    assert_eq!(s, StatusCode::NO_CONTENT);
    let (s, b) = tui_call(&e, "192.168.5.5", None, "POST", REQS, body()).await;
    assert_eq!((s, err(&b).code.as_str()), (StatusCode::FORBIDDEN, "forbidden"));
    ask(&e, "192.168.5.6", "casa").await;
}

/// Denied, withdrawn, no match (the approver must choose), a PC that does not exist, an
/// approval withdrawn before its code was used (the code is revoked), two requests for the
/// same PC.
#[tokio::test]
async fn denied_withdrawn_and_unmatched_requests() {
    use rynas_api_types::pcagent::*;
    use rynasd::pc_agent::approval;
    let (e, agent) = env_agent();
    allow_http(&agent);
    casa(&e).await;
    let mut events = agent.approvals.subscribe();

    // denied
    let d = ask(&e, "192.168.1.10", "casa").await;
    let (s, _) = call(&e, "POST", &format!("/v1/pcbackup/restore-requests/{}/deny", d.c.id), None).await;
    assert_eq!(s, StatusCode::NO_CONTENT);
    assert_eq!(poll(&e, &d.c, 5).await.1.unwrap().state, RestoreRequestState::Denied);
    let (s, _) = call(&e, "POST", &format!("/v1/pcbackup/restore-requests/{}/approve", d.c.id), Some(json!({"device": "casa", "code": d.code}))).await;
    assert_eq!(s, StatusCode::CONFLICT);

    // two waiting for the same PC: each says the other exists
    let x = ask(&e, "192.168.1.11", "casa").await;
    let y = ask(&e, "192.168.1.12", "Casa").await;
    let list = pending(&e).await;
    assert!(list.iter().all(|v| v.same_pc == 1), "{list:?}");
    for r in [&x, &y] {
        let (s, _) = tui_call(&e, "192.168.1.11", Some(&r.c.poll_token), "DELETE", &format!("{REQS}/{}", r.c.id), None).await;
        assert_eq!(s, StatusCode::NO_CONTENT);
    }

    // a claim that matches nothing: same answer to the requester, the approver must choose
    let u = ask(&e, "192.168.1.13", "some-laptop").await;
    assert_eq!(pending(&e).await.iter().find(|v| v.id == u.c.id).unwrap().device, None);
    let url = format!("/v1/pcbackup/restore-requests/{}/approve", u.c.id);
    let (s, b) = call(&e, "POST", &url, Some(json!({"code": u.code}))).await;
    assert_eq!((s, err(&b).field.as_deref()), (StatusCode::BAD_REQUEST, Some("device")));
    let (s, _) = call(&e, "POST", &url, Some(json!({"device": "nope", "code": u.code}))).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    let (s, _) = call(&e, "POST", &url, Some(json!({"device": "../x", "code": u.code}))).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    assert_eq!(poll(&e, &u.c, 0).await.1.unwrap().state, RestoreRequestState::Pending, "a refused approval decides nothing");
    let (s, _) = call(&e, "POST", &url, Some(json!({"device": "casa", "code": u.code}))).await;
    assert_eq!(s, StatusCode::NO_CONTENT);
    let ap = poll(&e, &u.c, 0).await.1.unwrap().approval.unwrap();
    // withdrawn after the approval: the code no longer works
    let (s, _) = tui_call(&e, "192.168.1.13", Some(&u.c.poll_token), "DELETE", &format!("{REQS}/{}", u.c.id), None).await;
    assert_eq!(s, StatusCode::NO_CONTENT);
    let (s, _) = agent_call(&e, None, "POST", "/v1/pcbackup/agent/restore/login", json!({"code": ap.code}).to_string().into_bytes()).await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);

    // withdrawn while pending (needs the token)
    let w = ask(&e, "192.168.1.14", "casa").await;
    let (s, _) = tui_call(&e, "192.168.1.14", None, "DELETE", &format!("{REQS}/{}", w.c.id), None).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    let (s, _) = tui_call(&e, "192.168.1.14", Some(&w.c.poll_token), "DELETE", &format!("{REQS}/{}", w.c.id), None).await;
    assert_eq!(s, StatusCode::NO_CONTENT);
    assert_eq!(poll(&e, &w.c, 0).await.1.unwrap().state, RestoreRequestState::Canceled);
    let (s, _) = call(&e, "POST", &format!("/v1/pcbackup/restore-requests/{}/deny", w.c.id), None).await;
    assert_eq!(s, StatusCode::CONFLICT);

    let mut outcomes = Vec::new();
    while let Ok((name, data)) = events.try_recv() {
        if name == approval::EV_RESOLVED {
            outcomes.push(serde_json::from_str::<RestoreRequestResolved>(&data).unwrap().outcome);
        }
    }
    use RestoreRequestState::*;
    assert_eq!(outcomes, [Denied, Canceled, Canceled, Approved, Canceled]);
}

/// The one-shot timer expires a request nobody decided: the poll hears it, a late approval
/// is 410, the event says expired.
#[tokio::test(start_paused = true)]
async fn an_undecided_restore_request_expires() {
    use rynas_api_types::pcagent::*;
    use rynasd::pc_agent::approval;
    let (e, agent) = env_agent();
    allow_http(&agent);
    let mut events = agent.approvals.subscribe();
    let a = ask(&e, "192.168.1.10", "casa").await;
    let _ = events.recv().await.unwrap();
    tokio::time::advance(Duration::from_millis(RESTORE_REQUEST_TTL_MS + 1000)).await;
    let (name, data) = tokio::time::timeout(Duration::from_secs(5), events.recv()).await.unwrap().unwrap();
    assert_eq!(name, approval::EV_RESOLVED);
    assert_eq!(serde_json::from_str::<RestoreRequestResolved>(&data).unwrap().outcome, RestoreRequestState::Expired);
    assert_eq!(poll(&e, &a.c, 0).await.1.unwrap().state, RestoreRequestState::Expired);
    let (s, b) = call(&e, "POST", &format!("/v1/pcbackup/restore-requests/{}/approve", a.c.id), Some(json!({"device": "casa", "code": a.code}))).await;
    assert_eq!((s, err(&b).code.as_str()), (StatusCode::GONE, "request_expired"));
    assert!(pending(&e).await.is_empty());
}

/// Flooding: two waiting per address, 16 in all, 6 new ones per address in ten minutes;
/// wrong poll tokens lock the address out, but never the real TUI holding its token (M1).
#[tokio::test]
async fn restore_requests_are_limited() {
    use rynasd::pc_agent::approval::{MAX_CREATED_PER_SOURCE, MAX_PENDING, MAX_PENDING_PER_SOURCE};
    let (e, agent) = env_agent();
    allow_http(&agent);
    let a = ask(&e, "192.168.1.10", "pc").await;
    for _ in 1..MAX_PENDING_PER_SOURCE {
        ask(&e, "192.168.1.10", "pc").await;
    }
    let body = json!({"pc": "pc", "commit": "ab".repeat(32)});
    let (s, b) = tui_call(&e, "192.168.1.10", None, "POST", REQS, Some(body.clone())).await;
    assert_eq!((s, err(&b).code.as_str()), (StatusCode::TOO_MANY_REQUESTS, "rate_limited"));
    // an IPv6 /64 is one client
    ask(&e, "fd00::1", "pc").await;
    ask(&e, "fd00::2", "pc").await;
    let (s, _) = tui_call(&e, "fd00::3", None, "POST", REQS, Some(body.clone())).await;
    assert_eq!(s, StatusCode::TOO_MANY_REQUESTS);
    // withdrawing one makes room, until the address made too many in the window
    let (s, _) = tui_call(&e, "192.168.1.10", Some(&a.c.poll_token), "DELETE", &format!("{REQS}/{}", a.c.id), None).await;
    assert_eq!(s, StatusCode::NO_CONTENT);
    let mut made = MAX_PENDING_PER_SOURCE;
    while made < MAX_CREATED_PER_SOURCE {
        let c = ask(&e, "192.168.1.10", "pc").await;
        made += 1;
        let (s, _) = tui_call(&e, "192.168.1.10", Some(&c.c.poll_token), "DELETE", &format!("{REQS}/{}", c.c.id), None).await;
        assert_eq!(s, StatusCode::NO_CONTENT);
    }
    let (s, _) = tui_call(&e, "192.168.1.10", None, "POST", REQS, Some(body.clone())).await;
    assert_eq!(s, StatusCode::TOO_MANY_REQUESTS, "six new ones in ten minutes");
    // everybody together: at most 16 waiting
    let mut waiting = 3; // 192.168.1.10 (1 left) and the /64 (2)
    let mut i = 20;
    let mut first = None;
    while waiting < MAX_PENDING {
        let x = ask(&e, &format!("10.0.0.{i}"), "pc").await;
        first.get_or_insert(x.c);
        waiting += 1;
        i += 1;
    }
    let (s, _) = tui_call(&e, "10.9.9.9", None, "POST", REQS, Some(body.clone())).await;
    assert_eq!(s, StatusCode::TOO_MANY_REQUESTS);
    // M1: someone behind the same NAT guesses tokens: the address is locked out of guesses
    // and new requests, but the real TUI there keeps polling with its valid token
    let real = first.unwrap();
    for _ in 0..12 {
        let (s, _) = tui_call(&e, "10.0.0.20", Some("guess"), "GET", &format!("{REQS}/{}", real.id), None).await;
        assert!(s == StatusCode::NOT_FOUND || s == StatusCode::TOO_MANY_REQUESTS);
    }
    let (s, _) = tui_call(&e, "10.0.0.20", Some("guess"), "GET", &format!("{REQS}/{}", real.id), None).await;
    assert_eq!(s, StatusCode::TOO_MANY_REQUESTS);
    let (s, _) = tui_call(&e, "10.0.0.20", Some(&real.poll_token), "GET", &format!("{REQS}/{}", real.id), None).await;
    assert_eq!(s, StatusCode::OK, "a valid token is no guess");
    // at most two long polls of one request at once
    let polls: Vec<_> = (0..2)
        .map(|_| {
            let (app, real) = (e.app.clone(), real.clone());
            tokio::spawn(async move {
                let req = Request::builder()
                    .uri(format!("{REQS}/{}?wait=2", real.id))
                    .header(header::AUTHORIZATION, format!("Bearer {}", real.poll_token))
                    .body(Body::empty())
                    .unwrap();
                app.oneshot(req).await.unwrap().status()
            })
        })
        .collect();
    tokio::time::sleep(Duration::from_millis(200)).await;
    let (s, _) = tui_call(&e, "10.0.0.20", Some(&real.poll_token), "GET", &format!("{REQS}/{}?wait=1", real.id), None).await;
    assert_eq!(s, StatusCode::TOO_MANY_REQUESTS, "a third poll");
    for p in polls {
        assert_eq!(p.await.unwrap(), StatusCode::OK);
    }
}