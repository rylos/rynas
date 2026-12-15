//! B3 package D (docs/backup/b3-work-packages.md): a reinstalled NAS re-attaches to the
//! repository of its old self, and any restic repository is browsed and read once added.
//!
//! The old NAS is played by the worker itself (its job's version and its job definition, as
//! rynasd and package C write them); the new one is a rynasd with a fresh state and another
//! machine tag, whose folder moved to another volume path. It adds the repository, scans it,
//! plans with a mapping, adopts with `continue_history`, cannot run before `confirm`,
//! confirms and runs: its version continues the old history (the old machine tag, the
//! unchanged folder's parent, few bytes added for the moved one) and the job sees one
//! history; a second adopt under another name with `continue_history: false` writes a new
//! history next to it.
//!
//! Needs the worker: `RYNAS_TEST_WORKER=<rynas-backup-worker> cargo test -p rynasd --test
//! backup_reattach` (skipped without).

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode, header};
use rynas_api_types::TaskStarted;
use rynas_api_types::backup::*;
use rynas_api_types::error_codes;
use rynas_api_types::scheduler::TaskTrigger;
use rynas_backup::{Launch, Limits, run_worker};
use rynas_config::{Config, ConfigOptions, MemorySystem};
use rynas_scheduler::SchedulerDomain;
use rynas_scheduler::units::Paths;
use rynas_tasks::{CancellationToken, TaskConfig, TaskManager};
use rynasd::ops::Ops;
use rynasd::restic_backup::{ResticSvc, router};
use serde_json::{Value, json};
use tower::ServiceExt;

const PASSWORD: &str = "correct-horse-battery-staple";
const OLD_MACHINE: &str = "rynas-machine:0123456789abcdef";
const NEW_MACHINE: &str = "rynas-machine:fedcba9876543210";

async fn call(app: &axum::Router, method: &str, uri: &str, body: Option<Value>) -> (StatusCode, Vec<u8>) {
    let req = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::CONTENT_TYPE, "application/json")
        .header(rynas_auth::ipc::USER_HEADER, "admin")
        .body(body.map(|b| Body::from(b.to_string())).unwrap_or_default())
        .unwrap();
    let r = app.clone().oneshot(req).await.unwrap();
    let s = r.status();
    (s, to_bytes(r.into_body(), 16 << 20).await.unwrap().to_vec())
}

async fn json_ok(app: &axum::Router, method: &str, uri: &str, body: Option<Value>, want: StatusCode) -> Value {
    let (s, b) = call(app, method, uri, body).await;
    assert_eq!(s, want, "{method} {uri}: {}", String::from_utf8_lossy(&b));
    serde_json::from_slice(&b).unwrap_or(Value::Null)
}

async fn code_of(app: &axum::Router, method: &str, uri: &str, body: Option<Value>, want: StatusCode) -> String {
    json_ok(app, method, uri, body, want).await["code"].as_str().unwrap_or_default().to_string()
}

/// The new NAS: rynasd's backup service on a fresh state with its own machine tag.
struct Nas {
    app: axum::Router,
    ops: Arc<Ops>,
}

impl Nas {
    fn new(base: &Path, exe: &Path) -> (Nas, Arc<ResticSvc>) {
        let (root, state) = (base.join("root"), base.join("state"));
        std::fs::create_dir_all(&root).unwrap();
        // another NAS: its own machine tag (the test host's machine id would be the old one's too)
        std::fs::create_dir_all(state.join("backup")).unwrap();
        std::fs::write(
            state.join("backup/snapshot-identity"),
            json!({"host": "newnas", "machine": NEW_MACHINE}).to_string(),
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
        let svc = ResticSvc::new(prot, Launch::Direct { exe: exe.to_path_buf() }, true, state.join("notify"), "newnas");
        (
            Nas {
                app: router(Some(svc.clone())),
                ops,
            },
            svc,
        )
    }

    fn apply(&self) {
        self.ops.config.apply("admin", "admin", "test", &|_| {}, &|| false).unwrap();
    }

    /// The scan of repository route `base`: a task, then its result.
    async fn scan(&self, base: &str) -> RepositoryScan {
        let started = json_ok(&self.app, "POST", &format!("{base}/scan"), None, StatusCode::ACCEPTED).await;
        self.wait(&started).await;
        let task = serde_json::from_value::<TaskStarted>(started).unwrap().task_id;
        serde_json::from_value(json_ok(&self.app, "GET", &format!("{base}/scan/{task}"), None, StatusCode::OK).await).unwrap()
    }

    /// Waits for the task a call started; it must end without error.
    async fn wait(&self, b: &Value) {
        let id = serde_json::from_value::<TaskStarted>(b.clone()).unwrap().task_id;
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

/// One worker operation on the repository at `repo`, as the old NAS (or restic on a PC).
async fn worker(exe: &Path, repo: &Path, op: WorkerOp) -> WorkerEvent {
    let req = WorkerRequest {
        repo: RepoSpec {
            repository: repo.display().to_string(),
            password: PASSWORD.into(),
            ..Default::default()
        },
        op,
        cache_dir: None,
    };
    run_worker(&Launch::Direct { exe: exe.to_path_buf() }, "test", &req, &CancellationToken::new(), &Limits::default(), |_| {})
        .await
        .unwrap()
}

fn src(p: &Path) -> WorkerSource {
    WorkerSource {
        read: p.display().to_string(),
        as_path: p.display().to_string(),
        excludes: vec![],
        ignore_ctime: false,
    }
}

fn s(p: &Path) -> String {
    p.display().to_string()
}

/// Bytes that do not compress or deduplicate by chance.
fn noise(n: usize, seed: u64) -> Vec<u8> {
    let mut x = seed | 1;
    (0..n)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x as u8
        })
        .collect()
}

/// The old NAS: a version of its job `docs` (two folders) and the job's definition.
async fn old_nas(exe: &Path, base: &Path, repo: &Path, stay: &Path, moved: &Path) {
    let _ = worker(exe, repo, WorkerOp::Init).await;
    let scope = SnapshotScope {
        tag: "rynas-job:docs".into(),
        host: "oldnas".into(),
        machine: OLD_MACHINE.into(),
        legacy: false,
    };
    let WorkerEvent::BackedUp { .. } = worker(
        exe,
        repo,
        WorkerOp::Backup {
            sources: vec![src(stay), src(moved)],
            tags: vec!["rynas".into(), "rynas-job:docs".into(), OLD_MACHINE.into()],
            host: "oldnas".into(),
            excludes: vec![],
            scope: Some(scope),
        },
    )
    .await
    else {
        panic!("no version")
    };
    let def = JobDefinition {
        format: DEFINITION_FORMAT,
        written_ms: rynas_tasks::now_ms(),
        rynas_version: "0.9.84".into(),
        hostname: "oldnas".into(),
        machine: OLD_MACHINE.into(),
        job: BackupJob {
            name: "docs".into(),
            description: "documents".into(),
            sources: vec![BackupSource::Folder { path: s(stay) }, BackupSource::Folder { path: s(moved) }],
            destination: Destination::Local { path: s(repo) },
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
        },
        schedule: Some(TaskTrigger::Calendar {
            on_calendar: "*-*-* 03:00:00".into(),
            cron: None,
            persistent: true,
            randomized_delay_s: 0,
        }),
        enabled: true,
        notify: None,
        volumes: vec![DefinitionVolume {
            path: s(&base.join("old")),
            uuid: String::new(),
            label: String::new(),
        }],
        shares: vec![],
        secrets: None,
    };
    let staging = base.join("def-staging");
    std::fs::create_dir_all(&staging).unwrap();
    std::fs::write(staging.join(DEFINITION_FILE), serde_json::to_vec_pretty(&def).unwrap()).unwrap();
    let WorkerEvent::BackedUp { .. } = worker(
        exe,
        repo,
        WorkerOp::Backup {
            sources: vec![WorkerSource {
                read: s(&staging),
                as_path: definition_path("docs"),
                excludes: vec![],
                ignore_ctime: false,
            }],
            tags: vec!["rynas".into(), DEFINITION_TAG.into(), definition_tag("docs"), OLD_MACHINE.into()],
            host: "oldnas".into(),
            excludes: vec![],
            scope: Some(SnapshotScope {
                tag: definition_tag("docs"),
                host: "oldnas".into(),
                machine: OLD_MACHINE.into(),
                legacy: false,
            }),
        },
    )
    .await
    else {
        panic!("no definition version")
    };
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

fn machine_of(v: &Value) -> String {
    v["tags"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .find(|t| t.starts_with(MACHINE_TAG_PREFIX))
        .unwrap_or_default()
        .to_string()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reinstalled_nas_reattaches_and_continues_its_history() {
    let Some(exe) = worker_exe() else { return };
    let dir = tempfile::tempdir().unwrap();
    let b = dir.path();
    // the old NAS' folders: one stays where it was, one is on a volume that moves
    let (stay, moved) = (b.join("shared/stay"), b.join("old/docs"));
    for (d, seed) in [(&stay, 1u64), (&moved, 2)] {
        std::fs::create_dir_all(d).unwrap();
        std::fs::write(d.join("a.bin"), noise(300_000, seed)).unwrap();
        std::fs::write(d.join("note.txt"), format!("note {seed}")).unwrap();
    }
    let repo = b.join("repo");
    old_nas(&exe, b, &repo, &stay, &moved).await;

    // the reinstalled NAS: the moved folder is on another volume path now
    let new_moved = b.join("new/docs");
    std::fs::create_dir_all(&new_moved).unwrap();
    for f in ["a.bin", "note.txt"] {
        std::fs::copy(moved.join(f), new_moved.join(f)).unwrap();
    }
    std::fs::remove_dir_all(b.join("old")).unwrap();
    let (nas, svc) = Nas::new(&b.join("nas2"), &exe);
    assert!(rynasd::restic_backup::SVC.set(svc).is_ok(), "one backup service per test process");
    let app = &nas.app;

    // adding: it must be there and open
    let add = |path: &Path, pw: &str| json!({"label": "old NAS", "destination": {"kind": "local", "path": s(path)}, "repository_password": pw});
    let empty = b.join("empty");
    std::fs::create_dir_all(&empty).unwrap();
    assert_eq!(code_of(app, "POST", "/v1/backup/restic/repositories", Some(add(&empty, PASSWORD)), StatusCode::NOT_FOUND).await, error_codes::NOT_FOUND);
    assert_eq!(
        code_of(app, "POST", "/v1/backup/restic/repositories", Some(add(&repo, "wrong-password-1")), StatusCode::BAD_REQUEST).await,
        error_codes::BACKUP_REPOSITORY_LOCKED
    );
    let v = json_ok(app, "POST", "/v1/backup/restic/repositories", Some(add(&repo, PASSWORD)), StatusCode::CREATED).await;
    let id = v["id"].as_str().unwrap().to_string();
    assert_eq!(v["label"], "old NAS");
    assert_eq!(code_of(app, "POST", "/v1/backup/restic/repositories", Some(add(&repo, PASSWORD)), StatusCode::CONFLICT).await, error_codes::ALREADY_EXISTS);
    let list = json_ok(app, "GET", "/v1/backup/restic/repositories", None, StatusCode::OK).await;
    assert_eq!(list.as_array().unwrap().len(), 1);
    // the stored secrets never leave
    assert!(!String::from_utf8_lossy(&call(app, "GET", "/v1/backup/restic/repositories", None).await.1).contains(PASSWORD));

    // the scan: the job found, one group of versions (the definition is not one)
    let base = format!("/v1/backup/restic/repositories/{id}");
    let scan: RepositoryScan = nas.scan(&base).await;
    assert_eq!(scan.jobs.len(), 1, "{scan:?}");
    let found = &scan.jobs[0];
    // one version per folder
    assert_eq!((found.definition.job.name.as_str(), found.versions, found.name_taken, found.newer_format), ("docs", 2, false, false));
    assert_eq!((scan.groups.len(), scan.total_versions), (2, 2));
    assert!(scan.groups.iter().all(|g| g.machine == OLD_MACHINE && g.job == "docs" && g.hostname == "oldnas"));
    // every owner's versions, browsable at once
    let snaps = json_ok(app, "GET", &format!("{base}/snapshots"), None, StatusCode::OK).await;
    assert_eq!(snaps.as_array().unwrap().len(), 3, "the versions and the definition");

    // the plan: the moved folder is missing until mapped; no side effects
    // the definition named by its version, as the scan showed it
    let def_snapshot = found.snapshot.clone();
    let plan_req = |paths: Value, cont: bool, rename: Option<&str>| {
        json!({"job": "docs", "snapshot": def_snapshot, "paths": paths, "continue_history": cont, "rename": rename})
    };
    // without the version: refused (review: never "the newest job of that name")
    assert_eq!(
        code_of(app, "POST", &format!("{base}/adopt/plan"), Some(json!({"job": "docs"})), StatusCode::BAD_REQUEST).await,
        error_codes::INVALID_VALUE
    );
    let plan: AdoptPlan = serde_json::from_value(json_ok(app, "POST", &format!("{base}/adopt/plan"), Some(plan_req(json!([]), true, None)), StatusCode::OK).await).unwrap();
    assert_eq!(plan.sources[0].problem, None);
    assert_eq!(plan.sources[1].problem, Some(AdoptProblem::FolderMissing));
    assert!(plan.writer_recent, "the old NAS wrote just now");
    assert_eq!(plan.continues_versions, 2);
    assert!(matches!(&plan.schedule, Some(TaskTrigger::Calendar { on_calendar, .. }) if on_calendar == "*-*-* 03:00:00"));
    let maps = json!([{"from": s(&b.join("old")), "to": s(&b.join("new"))}]);
    let plan: AdoptPlan = serde_json::from_value(json_ok(app, "POST", &format!("{base}/adopt/plan"), Some(plan_req(maps.clone(), true, None)), StatusCode::OK).await).unwrap();
    assert!(plan.sources.iter().all(|x| x.problem.is_none()), "{:?}", plan.sources);
    assert_eq!(plan.job.sources[1], BackupSource::Folder { path: s(&new_moved) });
    assert_eq!(plan.job.destination, Destination::Local { path: s(&repo) });
    let jobs = json_ok(app, "GET", "/v1/backup/restic/jobs", None, StatusCode::OK).await;
    assert!(jobs.as_array().unwrap().is_empty(), "a plan saves nothing");
    // a renamed job cannot continue the history (its versions carry the name)
    assert_eq!(
        code_of(app, "POST", &format!("{base}/adopt/plan"), Some(plan_req(maps.clone(), true, Some("other"))), StatusCode::BAD_REQUEST).await,
        error_codes::INVALID_VALUE
    );
    assert_eq!(code_of(app, "POST", &format!("{base}/adopt/plan"), Some(json!({"job": "nope", "snapshot": def_snapshot})), StatusCode::NOT_FOUND).await, error_codes::NOT_FOUND);

    // adopt, apply: it waits for a confirmation
    let created = json_ok(app, "POST", &format!("{base}/adopt"), Some(plan_req(maps.clone(), true, None)), StatusCode::CREATED).await;
    assert_eq!(created["view"]["job"]["name"], "docs");
    assert!(created["repository_password"].is_null(), "nothing generated");
    assert_eq!(code_of(app, "POST", &format!("{base}/adopt"), Some(plan_req(maps.clone(), true, None)), StatusCode::CONFLICT).await, error_codes::ALREADY_EXISTS);
    nas.apply();
    let jobs = json_ok(app, "GET", "/v1/backup/restic/jobs", None, StatusCode::OK).await;
    let view = &jobs.as_array().unwrap()[0];
    assert_eq!(view["status"]["adopted"]["from_machine"], OLD_MACHINE);
    assert!(view["status"]["adopted"]["confirmed_ms"].is_null());
    assert_eq!(view["schedule"]["on_calendar"], "*-*-* 03:00:00");
    assert_eq!(view["enabled"], true);
    assert_eq!(
        code_of(app, "POST", "/v1/backup/restic/jobs/docs/run", None, StatusCode::CONFLICT).await,
        error_codes::BACKUP_ADOPT_UNCONFIRMED
    );
    // browse works at once: the old NAS' version is the job's
    let own = json_ok(app, "GET", "/v1/backup/restic/jobs/docs/snapshots", None, StatusCode::OK).await;
    assert_eq!(own.as_array().unwrap().len(), 2, "{own}");

    // confirm, run: the history goes on
    let (st, _) = call(app, "POST", "/v1/backup/restic/jobs/docs/confirm", None).await;
    assert_eq!(st, StatusCode::NO_CONTENT);
    let started = json_ok(app, "POST", "/v1/backup/restic/jobs/docs/run", None, StatusCode::ACCEPTED).await;
    nas.wait(&started).await;
    let own = json_ok(app, "GET", "/v1/backup/restic/jobs/docs/snapshots", None, StatusCode::OK).await;
    let own = own.as_array().unwrap();
    assert_eq!(own.len(), 4, "one history: {own:?}");
    assert_eq!(own.iter().filter(|v| v["paths"][0] == s(&stay)).count(), 2);
    assert_eq!(own.iter().filter(|v| v["paths"][0] == s(&new_moved)).count(), 1);
    assert!(own.iter().all(|v| machine_of(v) == OLD_MACHINE), "the old machine tag: {own:?}");
    assert!(own.iter().all(|v| v["hostname"] == "oldnas"));
    // few bytes added: the unchanged folder from its parent, the moved one deduplicated
    let status = json_ok(app, "GET", "/v1/backup/restic/jobs/docs", None, StatusCode::OK).await;
    assert!(status["status"]["added_bytes"].as_u64().unwrap() < 50_000, "{status}");
    assert!(status["status"]["adopted"]["confirmed_ms"].is_u64());

    // another name and a new history next to it
    let plan: AdoptPlan = serde_json::from_value(
        json_ok(app, "POST", &format!("{base}/adopt/plan"), Some(plan_req(maps.clone(), false, Some("docs2"))), StatusCode::OK).await,
    )
    .unwrap();
    assert_eq!(plan.continues_versions, 0);
    json_ok(app, "POST", &format!("{base}/adopt"), Some(plan_req(maps.clone(), false, Some("docs2"))), StatusCode::CREATED).await;
    nas.apply();
    let _ = json_ok(app, "GET", "/v1/backup/restic/jobs", None, StatusCode::OK).await;
    let (st, _) = call(app, "POST", "/v1/backup/restic/jobs/docs2/confirm", None).await;
    assert_eq!(st, StatusCode::NO_CONTENT);
    let started = json_ok(app, "POST", "/v1/backup/restic/jobs/docs2/run", None, StatusCode::ACCEPTED).await;
    nas.wait(&started).await;
    let own2 = json_ok(app, "GET", "/v1/backup/restic/jobs/docs2/snapshots", None, StatusCode::OK).await;
    assert!(!own2.as_array().unwrap().is_empty());
    assert!(own2.as_array().unwrap().iter().all(|v| machine_of(v) == NEW_MACHINE && v["hostname"] == "newnas"), "{own2}");
    let scan: RepositoryScan = nas.scan(&base).await;
    assert!(scan.groups.iter().any(|g| g.machine == NEW_MACHINE && g.job == "docs2"), "{:?}", scan.groups);
    assert!(scan.groups.iter().any(|g| g.machine == OLD_MACHINE && g.job == "docs"));
    let list = json_ok(app, "GET", "/v1/backup/restic/repositories", None, StatusCode::OK).await;
    let used: Vec<&str> = list[0]["used_by"].as_array().unwrap().iter().filter_map(Value::as_str).collect();
    assert_eq!(used, ["docs", "docs2"]);

    // a repository made by restic on a PC (no rynas tags): browse and download
    let pc_repo = b.join("pc-repo");
    let pc = b.join("pc/home");
    std::fs::create_dir_all(&pc).unwrap();
    std::fs::write(pc.join("letter.txt"), "dear NAS").unwrap();
    let _ = worker(&exe, &pc_repo, WorkerOp::Init).await;
    let WorkerEvent::BackedUp { snapshot } = worker(
        &exe,
        &pc_repo,
        WorkerOp::Backup {
            sources: vec![src(&pc)],
            tags: vec![],
            host: "pc".into(),
            excludes: vec![],
            scope: None,
        },
    )
    .await
    else {
        panic!("no version")
    };
    let v = json_ok(app, "POST", "/v1/backup/restic/repositories", Some(add(&pc_repo, PASSWORD)), StatusCode::CREATED).await;
    let pid = v["id"].as_str().unwrap().to_string();
    let pbase = format!("/v1/backup/restic/repositories/{pid}");
    let scan: RepositoryScan = nas.scan(&pbase).await;
    assert!(scan.jobs.is_empty());
    assert_eq!((scan.groups.len(), scan.groups[0].hostname.as_str(), scan.groups[0].job.as_str()), (1, "pc", ""));
    let ls = json_ok(app, "GET", &format!("{pbase}/browse?snapshot={}&path={}", snapshot.id, s(&pc)), None, StatusCode::OK).await;
    assert_eq!(ls[0]["name"], "letter.txt", "{ls}");
    let (st, body) = call(app, "GET", &format!("{pbase}/download?snapshot={}&path={}/letter.txt", snapshot.id, s(&pc)), None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body, b"dear NAS");
    // a new job taking it as its destination: its secrets, nothing generated
    let job = json!({"job": {"name": "pcjob", "sources": [{"kind": "folder", "path": s(&pc)}], "destination": {"kind": "local", "path": s(&pc_repo)}},
        "secrets": {"from_repository": pid}});
    let c = json_ok(app, "POST", "/v1/backup/restic/jobs", Some(job), StatusCode::CREATED).await;
    assert!(c["repository_password"].is_null(), "{c}");
    let other = json!({"job": {"name": "pcjob2", "sources": [{"kind": "folder", "path": s(&pc)}], "destination": {"kind": "local", "path": s(&b.join("elsewhere"))}},
        "secrets": {"from_repository": pid}});
    assert_eq!(code_of(app, "POST", "/v1/backup/restic/jobs", Some(other), StatusCode::BAD_REQUEST).await, error_codes::INVALID_VALUE);
    // forgotten: the data stays
    let (st, _) = call(app, "DELETE", &pbase, None).await;
    assert_eq!(st, StatusCode::NO_CONTENT);
    assert!(pc_repo.join("config").is_file());
    let (st, _) = call(app, "GET", &format!("{pbase}/snapshots"), None).await;
    assert_eq!(st, StatusCode::NOT_FOUND);
}
