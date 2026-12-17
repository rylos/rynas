//! B6 part 1 (docs/backup/plan.md "B6 (part 1) API"): a NAS job's recovery kit and its
//! repository's keys, through rynasd's routes with the real worker.
//!
//! A job with a generated password runs once; its recovery kit needs a recent sign-in and
//! gives the password that opens the repository; a key added for an administrator opens it
//! too and is listed with its label; rynas' own key and the last key are never removed; a
//! second job on the same repository keeps its key; changing rynas' password gives a new
//! kit, the old password stops opening the repository, the new one opens it and the next
//! run works; the other job on the same repository was switched with it.
//!
//! Needs the worker: `RYNAS_TEST_WORKER=<rynas-backup-worker> cargo test -p rynasd --test
//! backup_keys` (skipped without).

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode, header};
use rynas_api_types::TaskStarted;
use rynas_api_types::backup::*;
use rynas_api_types::error_codes;
use rynas_backup::{Launch, Limits, run_worker};
use rynas_config::{Config, ConfigOptions, MemorySystem};
use rynas_scheduler::SchedulerDomain;
use rynas_scheduler::units::Paths;
use rynas_tasks::{CancellationToken, TaskConfig, TaskManager};
use rynasd::ops::Ops;
use rynasd::restic_backup::{ResticSvc, router};
use serde_json::{Value, json};
use tower::ServiceExt;

async fn call(app: &axum::Router, method: &str, uri: &str, body: Option<Value>, fresh: bool) -> (StatusCode, Vec<u8>) {
    let mut req = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::CONTENT_TYPE, "application/json")
        .header(rynas_auth::ipc::USER_HEADER, "admin");
    if fresh {
        req = req.header(rynas_auth::ipc::AUTH_FRESH_HEADER, "1");
    }
    let req = req.body(body.map(|b| Body::from(b.to_string())).unwrap_or_default()).unwrap();
    let r = app.clone().oneshot(req).await.unwrap();
    let s = r.status();
    (s, to_bytes(r.into_body(), 16 << 20).await.unwrap().to_vec())
}

async fn json_ok(app: &axum::Router, method: &str, uri: &str, body: Option<Value>, fresh: bool, want: StatusCode) -> Value {
    let (s, b) = call(app, method, uri, body, fresh).await;
    assert_eq!(s, want, "{method} {uri}: {}", String::from_utf8_lossy(&b));
    serde_json::from_slice(&b).unwrap_or(Value::Null)
}

async fn code_of(app: &axum::Router, method: &str, uri: &str, body: Option<Value>, fresh: bool, want: StatusCode) -> String {
    json_ok(app, method, uri, body, fresh, want).await["code"].as_str().unwrap_or_default().to_string()
}

struct Nas {
    app: axum::Router,
    ops: Arc<Ops>,
}

impl Nas {
    fn new(base: &Path, exe: &Path) -> (Nas, Arc<ResticSvc>) {
        let (root, state) = (base.join("root"), base.join("state"));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(state.join("backup")).unwrap();
        std::fs::write(
            state.join("backup/snapshot-identity"),
            json!({"host": "nas", "machine": "rynas-machine:0123456789abcdef"}).to_string(),
        )
        .unwrap();
        let sched = || Arc::new(SchedulerDomain::new(Paths::default(), Arc::new(|_: &str| None)));
        let config = Arc::new(
            Config::open(
                ConfigOptions::new(&state, &root),
                Arc::new(MemorySystem::new("nas")),
                vec![
                    Arc::new(rynas_backup::BackupDomain),
                    sched(),
                    Arc::new(rynas_services::SharesDomain::new(
                        Arc::new(rynas_services::MemoryShares::new()),
                        Arc::new(rynas_services::MemoryAccounts::new()),
                    )),
                ],
            )
            .unwrap(),
        );
        let ops = Arc::new(Ops::new(
            config,
            TaskManager::new(base.join("tasks"), "nas", TaskConfig::default()).unwrap(),
        ));
        let prot = Arc::new(rynasd::protection::Protection::new(
            ops.clone(),
            sched(),
            Arc::new(rynas_btrfs::SnapshotsDomain::new(Arc::new(rynas_btrfs::MemorySnapshots::new()))),
            Arc::new(rynas_scheduler::probe::FakeProbe::default()),
            Arc::new(rynas_scheduler::history::History::open(&base.join("scheduler.db")).unwrap()),
            Arc::new(rynas_notify::MemoryNotifier::default()),
            state.clone(),
        ));
        let svc = ResticSvc::new(prot, Launch::Direct { exe: exe.to_path_buf() }, true, state.join("notify"), "nas");
        (Nas { app: router(Some(svc.clone())), ops }, svc)
    }

    fn apply(&self) {
        self.ops.config.apply("admin", "admin", "test", &|_| {}, &|| false).unwrap();
    }

    async fn run(&self, job: &str) {
        let b = json_ok(&self.app, "POST", &format!("/v1/backup/restic/jobs/{job}/run"), None, false, StatusCode::ACCEPTED).await;
        let id = serde_json::from_value::<TaskStarted>(b).unwrap().task_id;
        for _ in 0..3000 {
            if self.ops.tasks.get(&id).is_some_and(|t| t.status.is_finished()) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let t = self.ops.tasks.get(&id).unwrap();
        assert!(t.error.is_none(), "{:?}", t.error);
    }
}

/// Whether `password` opens the repository at `repo` (as restic on a PC would).
async fn opens(exe: &Path, repo: &Path, password: &str) -> bool {
    let req = WorkerRequest {
        repo: RepoSpec {
            repository: repo.display().to_string(),
            password: password.into(),
            ..Default::default()
        },
        op: WorkerOp::Snapshots { scope: None },
        cache_dir: None,
    };
    run_worker(&Launch::Direct { exe: exe.to_path_buf() }, "test", &req, &CancellationToken::new(), &Limits::default(), |_| {})
        .await
        .is_ok()
}

fn job(name: &str, src: &Path, repo: &Path) -> Value {
    json!({
        "name": name,
        "sources": [{"kind": "folder", "path": src.display().to_string()}],
        "destination": {"kind": "local", "path": repo.display().to_string()},
        "retention": Retention::SMART,
    })
}

fn worker_exe() -> Option<PathBuf> {
    match std::env::var_os("RYNAS_TEST_WORKER") {
        Some(e) => Some(PathBuf::from(e)),
        None => {
            eprintln!("skipped: RYNAS_TEST_WORKER=<rynas-backup-worker> not set");
            None
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn recovery_kit_keys_and_a_new_password() {
    let Some(exe) = worker_exe() else { return };
    let dir = tempfile::tempdir().unwrap();
    let b = dir.path();
    let (src, repo) = (b.join("docs"), b.join("repo"));
    std::fs::create_dir_all(&src).unwrap();
    std::fs::write(src.join("a.txt"), "hello").unwrap();
    let (nas, svc) = Nas::new(&b.join("nas"), &exe);
    assert!(rynasd::restic_backup::SVC.set(svc).is_ok(), "one backup service per test process");
    let app = &nas.app;

    let created = json_ok(app, "POST", "/v1/backup/restic/jobs", Some(json!({"job": job("docs", &src, &repo)})), false, StatusCode::CREATED).await;
    let generated = created["repository_password"].as_str().unwrap().to_string();
    nas.apply();
    // issue #114: before its first run there is no repository: no versions, not an error
    let none = json_ok(app, "GET", "/v1/backup/restic/jobs/docs/snapshots", None, false, StatusCode::OK).await;
    assert_eq!(none, json!([]));
    assert!(!repo.join("config").exists());
    nas.run("docs").await;

    // the kit: only after a recent sign-in
    let kit_url = "/v1/backup/restic/jobs/docs/recovery-kit";
    assert_eq!(code_of(app, "POST", kit_url, Some(json!({})), false, StatusCode::FORBIDDEN).await, error_codes::REAUTH_REQUIRED);
    let kit: JobRecoveryKit = serde_json::from_value(json_ok(app, "POST", kit_url, Some(json!({})), true, StatusCode::OK).await).unwrap();
    assert_eq!(kit.password, generated);
    assert_eq!(kit.repository, repo.display().to_string());
    assert_eq!((kit.tag.as_str(), kit.destination_kind.as_str()), ("rynas-job:docs", "local"));
    assert_eq!(kit.notes, vec![KitNote::LocalFolder]);
    assert!(opens(&exe, Path::new(&kit.repository), &kit.password).await);
    // no body: the defaults
    json_ok(app, "POST", kit_url, None, true, StatusCode::OK).await;
    let view = json_ok(app, "GET", "/v1/backup/restic/jobs/docs", None, false, StatusCode::OK).await;
    assert!(view["status"]["recovery"]["kit_ms"].is_u64(), "{view}");

    // a key for an administrator: shown once, opens the repository
    let url = "/v1/backup/restic/jobs/docs/keys";
    let add = |l: &str| Some(json!({"label": l}));
    assert_eq!(code_of(app, "POST", url, add("laptop"), false, StatusCode::FORBIDDEN).await, error_codes::REAUTH_REQUIRED);
    assert_eq!(code_of(app, "POST", url, add("  "), true, StatusCode::BAD_REQUEST).await, error_codes::INVALID_VALUE);
    let k: KeyCreated = serde_json::from_value(json_ok(app, "POST", url, add("Marco's laptop"), true, StatusCode::CREATED).await).unwrap();
    assert!(opens(&exe, &repo, &k.password).await);
    let keys: Vec<RepositoryKey> = serde_json::from_value(json_ok(app, "GET", url, None, false, StatusCode::OK).await).unwrap();
    assert_eq!(keys.len(), 2);
    let own = keys.iter().find(|x| x.current).unwrap().clone();
    let laptop = keys.iter().find(|x| x.id == k.key.id).unwrap();
    assert_eq!((laptop.hostname.as_str(), laptop.username.as_str(), laptop.current, laptop.in_use), ("Marco's laptop", "admin", false, false));
    // the list never carries a password
    let raw = String::from_utf8_lossy(&call(app, "GET", url, None, false).await.1).into_owned();
    assert!(!raw.contains(&generated) && !raw.contains(&k.password));

    // two more jobs on the same repository: one with the laptop's password, one with docs'
    let with = |n: &str, pw: &str| Some(json!({"job": job(n, &src, &repo), "repository_password": pw}));
    json_ok(app, "POST", "/v1/backup/restic/jobs", with("other", &k.password), false, StatusCode::CREATED).await;
    json_ok(app, "POST", "/v1/backup/restic/jobs", with("third", &generated), false, StatusCode::CREATED).await;
    nas.apply();
    nas.run("other").await;
    let keys: Vec<RepositoryKey> = serde_json::from_value(json_ok(app, "GET", url, None, false, StatusCode::OK).await).unwrap();
    assert!(keys.iter().find(|x| x.id == k.key.id).unwrap().in_use, "{keys:?}");

    // never rynas' own key, nor a key another job opens with; bad and unknown ids
    for id in [&own.id, &k.key.id] {
        assert_eq!(
            code_of(app, "DELETE", &format!("{url}/{id}"), None, false, StatusCode::CONFLICT).await,
            error_codes::BACKUP_KEY_IN_USE
        );
    }
    assert_eq!(code_of(app, "DELETE", &format!("{url}/nope"), None, false, StatusCode::BAD_REQUEST).await, error_codes::INVALID_VALUE);
    let (st, _) = call(app, "DELETE", &format!("{url}/{}", "0".repeat(64)), None, false).await;
    assert_eq!(st, StatusCode::NOT_FOUND);

    // a new password for rynas: a new kit, the old password stops opening the repository;
    // the job with the same password switched with it, the other one keeps its key
    let rotate = "/v1/backup/restic/jobs/docs/keys/rotate";
    assert_eq!(code_of(app, "POST", rotate, None, false, StatusCode::FORBIDDEN).await, error_codes::REAUTH_REQUIRED);
    let kit2: JobRecoveryKit = serde_json::from_value(json_ok(app, "POST", rotate, None, true, StatusCode::OK).await).unwrap();
    assert_ne!(kit2.password, generated);
    assert!(opens(&exe, &repo, &kit2.password).await);
    assert!(!opens(&exe, &repo, &generated).await, "the old key is gone");
    assert!(opens(&exe, &repo, &k.password).await, "the administrator's key stays");
    let keys: Vec<RepositoryKey> = serde_json::from_value(json_ok(app, "GET", url, None, false, StatusCode::OK).await).unwrap();
    assert_eq!(keys.len(), 2, "{keys:?}");
    assert!(keys.iter().all(|x| x.id != own.id));
    assert_eq!(keys.iter().find(|x| x.current).unwrap().username, "rynas");
    let kit3: JobRecoveryKit = serde_json::from_value(json_ok(app, "POST", kit_url, None, true, StatusCode::OK).await).unwrap();
    assert_eq!(kit3.password, kit2.password, "the sealed password switched");
    let third: JobRecoveryKit =
        serde_json::from_value(json_ok(app, "POST", "/v1/backup/restic/jobs/third/recovery-kit", None, true, StatusCode::OK).await).unwrap();
    assert_eq!(third.password, kit2.password, "the job with the same password switched too");
    let other: JobRecoveryKit =
        serde_json::from_value(json_ok(app, "POST", "/v1/backup/restic/jobs/other/recovery-kit", None, true, StatusCode::OK).await).unwrap();
    assert_eq!(other.password, k.password);
    let view = json_ok(app, "GET", "/v1/backup/restic/jobs/docs", None, false, StatusCode::OK).await;
    assert!(view["status"]["recovery"]["password_changed_ms"].is_u64(), "{view}");
    for j in ["docs", "third", "other"] {
        nas.run(j).await;
    }

    // an offline key added and removed
    let off: KeyCreated = serde_json::from_value(json_ok(app, "POST", url, add("offline copy"), true, StatusCode::CREATED).await).unwrap();
    let (st, _) = call(app, "DELETE", &format!("{url}/{}", off.key.id), None, false).await;
    assert_eq!(st, StatusCode::NO_CONTENT);
    assert!(!opens(&exe, &repo, &off.password).await);
}
