//! Users, groups and shares end to end: rynas-web (session, CSRF, proxy) → a real rynasd
//! router → rynas-config with the `users` and `shares` domains on in-memory accounts,
//! filesystem and system.

mod common;

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use axum::http::{Method, StatusCode, header};
use common::{Creds, FakeAuth, TestApp, build_with_rynasd};
use rynas_api_types::{
    DriftReport, EffectiveAccess, EffectivePermission, GroupView, PendingChanges, PendingOp,
    ShareView, SmbState, StagedChanges, StateDriftKind, TaskInfo, TaskStarted, TaskStatus,
    UserView, error_codes,
};
use rynas_auth::ManualClock;
use rynas_auth::totp::{MemoryStorage, TotpManager};
use rynas_config::{Config, ConfigOptions, HostnameDomain, MemorySystem};
use rynas_services::crypt::{CryptHost, MemoryCrypt};
use rynas_services::{MemoryAccounts, MemoryShares, SharesDomain, UsersDomain};
use rynas_tasks::{TaskConfig, TaskManager};
use rynas_web::hardware::NoProvider;
use rynasd::ops::Ops;
use rynasd::server::{DaemonState, PeerCheckedListener, router};
use rynasd::services::Services;
use serde_json::json;
use tempfile::TempDir;

/// `ApiError.field` of an error answer.
fn field(r: &common::Resp) -> Option<String> {
    r.json::<rynas_api_types::ApiError>().field
}

struct Rig {
    app: TestApp,
    sys: Arc<MemorySystem>,
    acc: Arc<MemoryAccounts>,
    host: Arc<MemoryShares>,
    crypt: Arc<MemoryCrypt>,
    services: Arc<Services>,
    root: PathBuf,
    _dir: TempDir,
}

async fn rig() -> Rig {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("root");
    std::fs::create_dir_all(root.join("etc")).unwrap();
    std::fs::write(root.join("etc/hostname"), "nas\n").unwrap();
    let sys = Arc::new(MemorySystem::new("nas"));
    let acc = Arc::new(MemoryAccounts::new());
    let host = Arc::new(MemoryShares::new());
    host.add_dir(
        "/srv/vol1/docs",
        Some("11111111-2222-4333-8444-555555555555"),
    );
    let users = Arc::new(UsersDomain::new(acc.clone()));
    let crypt = Arc::new(MemoryCrypt::new(true).with_shares(host.clone()));
    let shares = Arc::new(SharesDomain::new(host.clone(), acc.clone()).with_crypt(crypt.clone()));
    let state_dir = dir.path().join("state");
    let config = Config::open(
        ConfigOptions::new(&state_dir, &root),
        sys.clone(),
        vec![Arc::new(HostnameDomain::new()), users.clone(), shares.clone()],
    )
    .unwrap();
    let tasks =
        TaskManager::new(state_dir.join("tasks"), "testnas", TaskConfig::default()).unwrap();
    let clock = Arc::new(ManualClock::new(common::T0_MS));
    let totp = Arc::new(TotpManager::new(
        MemoryStorage::default(),
        clock.clone(),
        "rynas",
    ));
    let mut st = DaemonState::new(Arc::new(FakeAuth), totp, clock);
    let mut ops = Ops::new(Arc::new(config), tasks);
    // rynasd checks administrators itself (encrypted folders...): the test login is one
    ops.admins = rynasd::roles::AdminPolicy::new(vec!["rynas-admin".into()], |u| {
        (u == "admin").then(|| vec!["rynas-admin".to_string()])
    });
    let ops = Arc::new(ops);
    let services = Arc::new(Services {
        ops: ops.clone(),
        users,
        shares,
        homes: Arc::new(rynas_services::HomesDomain::new(
            Arc::new(rynas_services::MemoryHomes::new()),
            acc.clone(),
        )),
        moves: Arc::new(rynas_services::homes::MoveStore::memory()),
    });
    st.services = Some(services.clone());
    st.ops = Some(ops);
    let socket = dir.path().join("rynasd.sock");
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();
    // SAFETY: getuid cannot fail and has no preconditions.
    let me = unsafe { libc::getuid() };
    let allowed: HashSet<u32> = [me].into();
    tokio::spawn(async move {
        axum::serve(PeerCheckedListener::new(listener, allowed), router(st))
            .await
            .unwrap();
    });
    let app = build_with_rynasd(Arc::new(NoProvider), Arc::new(FakeAuth), socket);
    Rig {
        app,
        sys,
        acc,
        host,
        crypt,
        services,
        root,
        _dir: dir,
    }
}

async fn wait_task(app: &TestApp, c: &Creds, id: &str) -> TaskInfo {
    for _ in 0..200 {
        let t: TaskInfo = app.get(&format!("/api/v1/tasks/{id}"), c).await.json();
        if t.status.is_finished() {
            return t;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("task {id} did not finish");
}

async fn started(app: &TestApp, c: &Creds, r: common::Resp) -> TaskInfo {
    assert_eq!(
        r.status,
        StatusCode::ACCEPTED,
        "{}",
        String::from_utf8_lossy(&r.body)
    );
    let s: TaskStarted = r.json();
    wait_task(app, c, &s.task_id).await
}

async fn apply(app: &TestApp, c: &Creds) -> TaskInfo {
    let r = app
        .send(
            Method::POST,
            "/api/v1/config/apply",
            c,
            Some(json!({ "comment": "t" })),
        )
        .await;
    started(app, c, r).await
}

#[tokio::test]
async fn encrypted_folder_lifecycle() {
    use rynas_api_types::{CryptInfo, CryptState, ShareWarningCode, storage::RecoveryKey};
    let rig = rig().await;
    let app = &rig.app;
    let c = app.login().await;
    let pw = "correct horse battery";

    let i: CryptInfo = app.get("/api/v1/crypt", &c).await.json();
    assert!(i.installed);
    // a weak password is refused before anything happens
    let r = app
        .send(Method::POST, "/api/v1/crypt/folders", &c, Some(json!({ "volume": "vol1", "name": "secret", "password": "short" })))
        .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "{}", String::from_utf8_lossy(&r.body));
    assert_eq!(field(&r).as_deref(), Some("password"));
    let r = app
        .send(Method::POST, "/api/v1/crypt/folders", &c, Some(json!({ "volume": "vol1", "name": "secret", "password": pw })))
        .await;
    let t = started(app, &c, r).await;
    assert_eq!(t.status, TaskStatus::Ok, "{t:?}");
    // the task log never carries the password
    let log = app.get(&format!("/api/v1/tasks/{}/log", t.id), &c).await;
    assert!(!String::from_utf8_lossy(&log.body).contains(pw));
    // again: it exists
    let r = app
        .send(Method::POST, "/api/v1/crypt/folders", &c, Some(json!({ "volume": "vol1", "name": "secret", "password": pw })))
        .await;
    assert_eq!((r.status, r.code()), (StatusCode::CONFLICT, error_codes::ALREADY_EXISTS.into()));

    // the recovery key, kept until its creator says it is saved (a closed browser loses nothing)
    let pending: Vec<rynas_api_types::CryptPendingKey> = app.get("/api/v1/crypt/recovery-pending", &c).await.json();
    assert_eq!(pending.iter().map(|p| (p.volume.as_str(), p.name.as_str())).collect::<Vec<_>>(), [("vol1", "secret")]);
    assert!(!serde_json::to_string(&pending).unwrap().contains('-'), "no key in the list");
    let url = "/api/v1/crypt/folders/vol1/secret/reveal-recovery-key";
    let r = app.send(Method::POST, url, &c, None).await;
    assert_eq!(r.status, StatusCode::OK, "{}", String::from_utf8_lossy(&r.body));
    let key: RecoveryKey = r.json();
    assert_eq!(key.key.len(), 64 + 7);
    let again: RecoveryKey = app.send(Method::POST, url, &c, None).await.json();
    assert_eq!(again.key, key.key);
    let saved = "/api/v1/crypt/folders/vol1/secret/recovery-key-saved";
    assert_eq!(app.send(Method::POST, saved, &c, None).await.status, StatusCode::NO_CONTENT);
    assert_eq!(app.send(Method::POST, url, &c, None).await.status, StatusCode::NOT_FOUND);
    let pending: Vec<rynas_api_types::CryptPendingKey> = app.get("/api/v1/crypt/recovery-pending", &c).await.json();
    assert!(pending.is_empty());

    // the share on it, marked encrypted by the validation
    let r = app
        .send(Method::POST, "/api/v1/shares", &c, Some(json!({ "name": "secret", "path": "/vol1/secret" })))
        .await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", String::from_utf8_lossy(&r.body));
    let v: ShareView = r.json();
    assert!(v.share.encrypted);
    // actions need the applied share
    let r = app.send(Method::POST, "/api/v1/shares/secret/lock", &c, None).await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
    assert_eq!(apply(app, &c).await.status, TaskStatus::Ok);
    let v: ShareView = app.get("/api/v1/shares/secret", &c).await.json();
    let st = v.status.crypt.clone().unwrap();
    assert_eq!((st.state, st.auto_unlock), (CryptState::Unlocked, false));
    assert_eq!(st.cipher_dir, "/vol1/.rynas-crypt/secret");

    // lock: refused while busy, then locked with its warning
    rig.crypt.set_busy("/vol1/secret", true);
    let r = app.send(Method::POST, "/api/v1/shares/secret/lock", &c, None).await;
    assert_eq!((r.status, r.code()), (StatusCode::CONFLICT, error_codes::CRYPT_BUSY.into()));
    rig.crypt.set_busy("/vol1/secret", false);
    let r = app.send(Method::POST, "/api/v1/shares/secret/lock", &c, None).await;
    assert_eq!(r.status, StatusCode::OK, "{}", String::from_utf8_lossy(&r.body));
    let v: ShareView = r.json();
    assert_eq!(v.status.crypt.unwrap().state, CryptState::Locked);
    assert!(v.status.warning_items.iter().any(|w| w.code == ShareWarningCode::CryptLocked));

    // unlock: a wrong password, then the right one
    let r = app.send(Method::POST, "/api/v1/shares/secret/unlock", &c, Some(json!({ "password": "not the password" }))).await;
    assert_eq!((r.status, r.code()), (StatusCode::BAD_REQUEST, error_codes::CRYPT_WRONG_PASSWORD.into()));
    let r = app.send(Method::POST, "/api/v1/shares/secret/unlock", &c, Some(json!({ "password": pw }))).await;
    assert_eq!(r.status, StatusCode::OK, "{}", String::from_utf8_lossy(&r.body));
    let u: rynas_api_types::CryptUnlockResponse = r.json();
    assert_eq!(u.share.status.crypt.unwrap().state, CryptState::Unlocked);
    assert!(u.containers.is_empty());

    // the recovery key again, with the password only
    let again = "/api/v1/crypt/folders/vol1/secret/recovery-key";
    let r = app.send(Method::POST, again, &c, Some(json!({ "password": "not the password" }))).await;
    assert_eq!(r.code(), error_codes::CRYPT_WRONG_PASSWORD);
    let r = app.send(Method::POST, again, &c, Some(json!({ "password": pw }))).await;
    assert_eq!(r.status, StatusCode::OK, "{}", String::from_utf8_lossy(&r.body));
    assert_eq!(r.json::<RecoveryKey>().key, key.key);

    // a copy still served elsewhere is never reported as locked
    rig.crypt.set_elsewhere("/vol1/secret", true);
    let r = app.send(Method::POST, "/api/v1/shares/secret/lock", &c, None).await;
    assert_eq!((r.status, r.code()), (StatusCode::CONFLICT, error_codes::CRYPT_BUSY.into()));
    let v: ShareView = app.get("/api/v1/shares/secret", &c).await.json();
    assert_eq!(v.status.crypt.unwrap().state, CryptState::InUse);
    let r = app.send(Method::POST, "/api/v1/shares/secret/unlock", &c, Some(json!({ "password": pw }))).await;
    assert_eq!(r.status, StatusCode::OK, "{}", String::from_utf8_lossy(&r.body));

    // a new password from the recovery key (typed with spaces), the old one stops working
    let new = "a much better passphrase";
    let r = app
        .send(
            Method::POST,
            "/api/v1/shares/secret/crypt/password",
            &c,
            Some(json!({ "current": key.key.replace('-', " "), "recovery": true, "new_password": new })),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", String::from_utf8_lossy(&r.body));
    assert_eq!(r.json::<rynas_api_types::CryptPasswordResponse>().auto_unlock_off, None);
    let r = app
        .send(Method::POST, "/api/v1/shares/secret/crypt/password", &c, Some(json!({ "current": pw, "new_password": "whatever else" })))
        .await;
    assert_eq!(r.code(), error_codes::CRYPT_WRONG_PASSWORD);

    // automatic unlock: needs the right password
    let r = app
        .send(Method::PUT, "/api/v1/shares/secret/crypt/auto-unlock", &c, Some(json!({ "enabled": true, "password": pw })))
        .await;
    assert_eq!(r.code(), error_codes::CRYPT_WRONG_PASSWORD);
    let r = app
        .send(Method::PUT, "/api/v1/shares/secret/crypt/auto-unlock", &c, Some(json!({ "enabled": true, "password": new })))
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", String::from_utf8_lossy(&r.body));
    assert!(r.json::<ShareView>().status.crypt.unwrap().auto_unlock);
    // rynasd starts again (an update): a folder locked by hand stays locked; one that is
    // locked for another reason is unlocked
    let start = || {
        let s = rig.services.clone();
        tokio::task::spawn_blocking(move || rynasd::services::crypt::unlock_sealed(&s))
    };
    let r = app.send(Method::POST, "/api/v1/shares/secret/lock", &c, None).await;
    assert_eq!(r.status, StatusCode::OK, "{}", String::from_utf8_lossy(&r.body));
    assert!(start().await.unwrap().is_empty());
    assert_eq!(rig.crypt.state("/vol1/secret"), CryptState::Locked);
    let r = app.send(Method::POST, "/api/v1/shares/secret/unlock", &c, Some(json!({ "password": new }))).await;
    assert_eq!(r.status, StatusCode::OK, "{}", String::from_utf8_lossy(&r.body));
    rig.crypt.lock("/vol1/secret", &|_| {}).unwrap();
    assert_eq!(start().await.unwrap(), ["/vol1/secret"]);
    // a password change whose new seal fails: changed, auto-unlock reported off
    rig.crypt.set_seal_fails(true);
    let r = app
        .send(Method::POST, "/api/v1/shares/secret/crypt/password", &c, Some(json!({ "current": new, "new_password": "third password!" })))
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", String::from_utf8_lossy(&r.body));
    assert!(r.json::<rynas_api_types::CryptPasswordResponse>().auto_unlock_off.is_some());
    rig.crypt.set_seal_fails(false);
    let v: ShareView = app.get("/api/v1/shares/secret", &c).await.json();
    assert!(!v.status.crypt.unwrap().auto_unlock);
    let r = app
        .send(Method::PUT, "/api/v1/shares/secret/crypt/auto-unlock", &c, Some(json!({ "enabled": false })))
        .await;
    assert!(!r.json::<ShareView>().status.crypt.unwrap().auto_unlock);
    // a plain share has no lock
    let r = app.send(Method::POST, "/api/v1/shares/docs/lock", &c, None).await;
    assert_ne!(r.status, StatusCode::OK);
    assert!(rig.crypt.log.lock().unwrap().iter().all(|l| !l.contains(pw) && !l.contains(new)));
}

#[tokio::test]
async fn users_groups_shares_lifecycle() {
    let rig = rig().await;
    let app = &rig.app;
    let c = app.login().await;

    // group and user are staged
    let r = app
        .send(
            Method::POST,
            "/api/v1/groups",
            &c,
            Some(json!({ "name": "office", "description": "Office" })),
        )
        .await;
    assert_eq!(
        r.status,
        StatusCode::CREATED,
        "{}",
        String::from_utf8_lossy(&r.body)
    );
    let g: GroupView = r.json();
    assert_eq!((g.group.gid, g.pending), (1000, Some(PendingOp::Add)));
    assert_eq!(r.headers[header::LOCATION], "/api/v1/groups/office");
    let r = app
        .send(
            Method::POST,
            "/api/v1/users",
            &c,
            Some(json!({ "name": "alice", "full_name": "Alice Smith", "groups": ["office"] })),
        )
        .await;
    assert_eq!(
        r.status,
        StatusCode::CREATED,
        "{}",
        String::from_utf8_lossy(&r.body)
    );
    let u: UserView = r.json();
    assert_eq!(u.user.uid, 1000);
    assert_eq!(r.headers[header::LOCATION], "/api/v1/users/alice");
    assert_eq!(u.user.home, "/home/alice");
    assert_eq!(u.status.pending, Some(PendingOp::Add));
    assert!(!u.status.on_system);
    // duplicates and invalid values
    let r = app
        .send(
            Method::POST,
            "/api/v1/users",
            &c,
            Some(json!({ "name": "alice" })),
        )
        .await;
    assert_eq!(
        (r.status, r.code()),
        (StatusCode::CONFLICT, error_codes::ALREADY_EXISTS.into())
    );
    let r = app
        .send(
            Method::POST,
            "/api/v1/users",
            &c,
            Some(json!({ "name": "Bad Name" })),
        )
        .await;
    assert_eq!(r.code(), error_codes::INVALID_VALUE);
    assert_eq!(field(&r).as_deref(), Some("name"));
    let r = app
        .send(
            Method::POST,
            "/api/v1/users",
            &c,
            Some(json!({ "name": "bob", "email": "not-an-address" })),
        )
        .await;
    assert_eq!(r.code(), error_codes::INVALID_VALUE);
    assert_eq!(field(&r).as_deref(), Some("email"));

    // the password needs the user on the system
    let r = app
        .send(
            Method::POST,
            "/api/v1/users/alice/password",
            &c,
            Some(json!({ "password": "correct horse" })),
        )
        .await;
    assert_eq!(
        (r.status, r.code()),
        (StatusCode::CONFLICT, error_codes::NOT_APPLIED.into())
    );

    // share: unknown principals are refused
    let share = |perms: serde_json::Value| {
        json!({
            "name": "docs",
            "path": "/srv/vol1/docs",
            "smb": { "enabled": true, "preset": "multiprotocol" },
            "nfs": { "enabled": true, "rules": [ { "client": "192.168.1.0/24" } ] },
            "permissions": perms,
        })
    };
    let r = app
        .send(
            Method::POST,
            "/api/v1/shares",
            &c,
            Some(share(
                json!([{ "kind": "user", "name": "ghost", "access": "ro" }]),
            )),
        )
        .await;
    assert_eq!(r.code(), error_codes::INVALID_VALUE);
    assert_eq!(field(&r).as_deref(), Some("permissions"));
    assert!(String::from_utf8_lossy(&r.body).contains("unknown user ghost"));
    let r = app
        .send(
            Method::POST,
            "/api/v1/shares",
            &c,
            Some(share(json!([
                { "kind": "group", "name": "office", "access": "rw" },
                { "kind": "user", "name": "alice", "access": "ro" }
            ]))),
        )
        .await;
    assert_eq!(
        r.status,
        StatusCode::CREATED,
        "{}",
        String::from_utf8_lossy(&r.body)
    );
    let s: ShareView = r.json();
    assert_eq!(s.share.nfs.fsid, "11111111-2222-4333-8444-555555555555");
    assert!(
        r.headers[header::LOCATION]
            .to_str()
            .unwrap()
            .starts_with("/api/v1/shares/")
    );
    assert!(s.status.subvolume && s.status.path_ok);
    assert!(s.status.warnings.iter().any(|w| w.contains("same uids")));

    // effective permission with provenance, computed on the staged configuration
    let e: EffectivePermission = app
        .get("/api/v1/shares/docs/effective?principal=alice", &c)
        .await
        .json();
    assert_eq!(e.access, EffectiveAccess::Rw);
    assert_eq!(
        e.explanation,
        "RW from group office (also RO from user alice)"
    );
    let e: EffectivePermission = app
        .get("/api/v1/shares/docs/effective?principal=@office", &c)
        .await
        .json();
    assert_eq!(e.access, EffectiveAccess::Rw);

    // one apply for both keys
    let p: PendingChanges = app.get("/api/v1/config/pending", &c).await.json();
    assert_eq!(
        p.changes.iter().map(|c| c.key.as_str()).collect::<Vec<_>>(),
        ["shares", "users"]
    );
    let t = apply(app, &c).await;
    assert_eq!(t.status, TaskStatus::Ok, "{:?}", t.error);
    assert!(rig.acc.state().users.iter().any(|u| u.name == "alice"));
    assert!(rig.host.state().acls["/srv/vol1/docs"].contains("user:alice:rwx"));
    let smb = std::fs::read_to_string(rig.root.join("etc/samba/smb.conf")).unwrap();
    assert!(smb.contains("[docs]") && smb.contains("write list = @office"));
    assert!(
        rig.sys
            .state()
            .calls
            .iter()
            .any(|c| c == "run exportfs -ra")
    );

    let u: UserView = app.get("/api/v1/users/alice", &c).await.json();
    assert!(u.status.managed && u.status.on_system && u.status.needs_password);
    assert!(
        u.status
            .badges
            .contains(&rynas_api_types::UserBadge::SmbPasswordReset)
    );
    let d: DriftReport = app.get("/api/v1/config/drift", &c).await.json();
    assert!(
        d.state
            .iter()
            .any(|s| s.object == "user:alice" && s.kind == StateDriftKind::MissingInSamba)
    );

    // password: a task, Linux then Samba; the user's other web sessions end with the old one
    let alice = || {
        let u = rynas_api_types::UserInfo {
            username: "alice".into(),
            realm: "pam".into(),
            role: rynas_api_types::Role::Admin,
        };
        app.auth.sessions().create(u, false).0
    };
    let old = alice();
    let r = app
        .send(
            Method::POST,
            "/api/v1/users/alice/password",
            &c,
            Some(json!({ "password": "short" })),
        )
        .await;
    assert_eq!(r.code(), error_codes::INVALID_VALUE);
    assert_eq!(field(&r).as_deref(), Some("password"));
    assert!(app.auth.sessions().get(&old, false).is_some(), "a refused password changes nothing");
    let r = app
        .send(
            Method::POST,
            "/api/v1/users/alice/password",
            &c,
            Some(json!({ "password": "correct horse" })),
        )
        .await;
    assert!(app.auth.sessions().get(&old, false).is_none());
    let t = started(app, &c, r).await;
    assert_eq!(
        (t.status, t.kind.as_str()),
        (TaskStatus::Ok, "user.password"),
        "{:?}",
        t.error
    );
    let log = String::from_utf8(
        app.get(&format!("/api/v1/tasks/{}/log", t.id), &c)
            .await
            .body,
    )
    .unwrap();
    assert!(log.contains("chpasswd: new password for alice"), "{log}");
    assert!(
        !log.contains("correct horse"),
        "the password never reaches the log"
    );
    let u: UserView = app.get("/api/v1/users/alice", &c).await.json();
    assert_eq!(u.status.in_samba, Some(true));
    assert!(!u.status.needs_password);

    // SMB settings
    let r = app
        .send(
            Method::PUT,
            "/api/v1/services/smb",
            &c,
            Some(json!({ "enabled": true, "workgroup": "bad group!" })),
        )
        .await;
    assert_eq!(r.code(), error_codes::INVALID_VALUE);
    assert_eq!(field(&r).as_deref(), Some("workgroup"));
    let r = app
        .send(
            Method::PUT,
            "/api/v1/services/smb",
            &c,
            Some(json!({ "enabled": true, "workgroup": "office", "netbios": true })),
        )
        .await;
    let st: SmbState = r.json();
    assert!(st.pending && st.settings.workgroup == "OFFICE");
    app.send(Method::POST, "/api/v1/config/discard", &c, None)
        .await;

    // delete: CSRF, confirmation, staged with the matrix entry
    let no_csrf = Creds {
        cookie: c.cookie.clone(),
        csrf: None,
    };
    let r = app
        .send(Method::DELETE, "/api/v1/users/alice", &no_csrf, None)
        .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    let r = app
        .send(
            Method::DELETE,
            "/api/v1/users/alice?remove_home=true",
            &c,
            None,
        )
        .await;
    assert_eq!(r.code(), error_codes::CONFIRMATION_REQUIRED);
    let r = app
        .send(
            Method::DELETE,
            "/api/v1/users/alice?remove_home=true&confirm=alice",
            &c,
            None,
        )
        .await;
    assert_eq!(
        r.status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&r.body)
    );
    assert_eq!(
        r.json::<StagedChanges>().staged,
        2,
        "users and the share matrix"
    );
    let u: UserView = app.get("/api/v1/users/alice", &c).await.json();
    assert_eq!(u.status.pending, Some(PendingOp::Delete));
    let t = apply(app, &c).await;
    assert_eq!(t.status, TaskStatus::Ok, "{:?}", t.error);
    let st = rig.acc.state();
    assert!(!st.users.iter().any(|u| u.name == "alice"));
    assert!(st.log.contains(&"userdel alice (home removed)".to_string()));
    assert!(st.samba.as_ref().unwrap().is_empty());
}
