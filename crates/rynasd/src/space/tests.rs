//! Space through rynasd's router, on a canned volume (fake subvolume markers): the overview
//! before and after a scan, pins, protected deletions refused, a preview, the settings and a
//! safe action, the low-space notification with its hysteresis.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use rynas_api_types::TaskStatus;
use rynas_api_types::space::{SpaceOverview, SpacePreview, SpaceSettings};
use rynas_auth::ManualClock;
use rynas_auth::backend::{AuthError, Authenticator, BoxFuture, Identity};
use rynas_auth::totp::{MemoryStorage, TotpManager};
use rynas_config::{Config, ConfigOptions, MemorySystem};
use rynas_notify::MemoryNotifier;
use rynas_tasks::{Cmd, TaskConfig, TaskManager};
use serde_json::{Value, json};
use tower::ServiceExt;

use super::discover::fake::{TreeProbe, subvol};
use super::discover::Probe;
use super::{Claim, DockerFacts, Env, Measured, ScanMode, Space};
use rynas_btrfs::extents::WalkError;
use rynas_btrfs::pcspace::{Checkpoint, Hooks, LineSpace, PairCursor, PairFacts, Snap, Source, candidate_list, count_candidates};
use rynas_api_types::notify::EventState;
use crate::ops::Ops;
use crate::roles::AdminPolicy;
use crate::server::{DaemonState, router};

struct NoAuth;

impl Authenticator for NoAuth {
    fn realm(&self) -> &str {
        "test"
    }
    fn authenticate<'a>(&'a self, _: &'a str, _: &'a str) -> BoxFuture<'a, Result<Identity, AuthError>> {
        Box::pin(async { Err(AuthError::InvalidCredentials) })
    }
}

fn groups(u: &str) -> Option<Vec<String>> {
    match u {
        "admin" => Some(vec!["rynas-admin".to_string()]),
        "bob" => Some(vec!["users".to_string()]),
        _ => None,
    }
}

/// A volume in a temporary folder; sizes set by the test.
struct TestEnv {
    vol: PathBuf,
    root: PathBuf,
    space: Mutex<(u64, u64)>,
    ran: Mutex<Vec<String>>,
    /// Folders a `btrfs receive` writes into now.
    receiving: Mutex<Vec<PathBuf>>,
    /// rynasd's state folder, and the day's count of automatic deletions the history file
    /// held at each deletion (it must be written after every one).
    state: PathBuf,
    count_at_delete: Mutex<Vec<u32>>,
    /// The kept members of every measurement.
    kept: Mutex<Vec<Vec<PathBuf>>>,
    /// The lines of every preview measurement.
    lines: Mutex<Vec<Vec<rynas_btrfs::freed::Line>>>,
    /// The extents `(start, size)` of the snapshots the neighbour comparison knows (by UUID;
    /// any other snapshot: not comparable here), the reference lists it read in all, and
    /// the count at which it stops as if its time ran out.
    line_sets: Mutex<BTreeMap<String, BTreeSet<(u64, u64)>>>,
    line_reads: AtomicUsize,
    line_stop_at: Mutex<Option<usize>>,
    /// How long building a pair's candidate list and reading one reference list take.
    line_delays: Mutex<(Duration, Duration)>,
    /// The next comparable line measured loses its newest snapshot meanwhile (a retention
    /// pass): it is deleted and the measure answers as the volume does.
    line_gone: AtomicBool,
    /// Run once at the next read of the free space (a scan reads it as it starts a volume):
    /// what other work does while the scan runs.
    on_space: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    /// The volume's disks are in standby.
    asleep: AtomicBool,
    /// Times the folders were asked to be probed (each probe reads the volume).
    probes: AtomicUsize,
}

/// A line of [`TestEnv::line_sets`] as a source of numbers: subvolume of snapshot `i` is
/// `i + 1`, every candidate counted through [`count_candidates`].
struct FakeLine<'a> {
    sets: Vec<BTreeSet<(u64, u64)>>,
    reads: &'a AtomicUsize,
    stop: &'a dyn Fn() -> bool,
    delays: (Duration, Duration),
}

impl Source for FakeLine<'_> {
    fn pair(&mut self, a: usize, b: usize) -> Result<PairFacts, WalkError> {
        self.pair_from(a, b, None, &mut |_| {})
    }
    fn distinct(&mut self, i: usize) -> Result<u64, WalkError> {
        Ok(self.sets[i].iter().map(|e| e.1).sum())
    }
    fn pair_from(&mut self, a: usize, b: usize, from: Option<&PairCursor>, at: &mut dyn FnMut(&PairCursor)) -> Result<PairFacts, WalkError> {
        let cb: BTreeMap<u64, u64> = self.sets[b].difference(&self.sets[a]).copied().collect();
        let ca: BTreeMap<u64, u64> = self.sets[a].difference(&self.sets[b]).copied().collect();
        let all = candidate_list(&cb, &ca);
        std::thread::sleep(self.delays.0);
        let (sets, reads, read_delay) = (&self.sets, self.reads, self.delays.1);
        let mut roots = |bytenr: u64| {
            if !read_delay.is_zero() {
                std::thread::sleep(read_delay);
            }
            reads.fetch_add(1, Ordering::SeqCst);
            Ok(Some(sets.iter().enumerate().filter(|(_, s)| s.range((bytenr, 0)..=(bytenr, u64::MAX)).next().is_some()).map(|(i, _)| i as u64 + 1).collect()))
        };
        let c = count_candidates(&all, from, (a as u64 + 1, b as u64 + 1), &mut roots, self.stop, at, &|_| {})?;
        Ok(PairFacts { born: c.born, died: c.died, excl_newer: c.excl_newer, excl_older: c.excl_older, distinct: None })
    }
}

impl Env for TestEnv {
    fn volumes(&self) -> Vec<(String, PathBuf, PathBuf)> {
        vec![("vol1".into(), self.vol.clone(), self.vol.clone())]
    }
    fn space(&self, _: &Path) -> Option<(u64, u64)> {
        let hook = self.on_space.lock().unwrap().take();
        if let Some(h) = hook {
            h();
        }
        Some(*self.space.lock().unwrap())
    }
    fn probe(&self) -> &dyn Probe {
        self.probes.fetch_add(1, Ordering::SeqCst);
        &TreeProbe
    }
    fn asleep(&self, _: &Path) -> bool {
        self.asleep.load(Ordering::SeqCst)
    }
    fn measure(&self, _: &Path, set: &[PathBuf], keep: &[PathBuf], stop: &dyn Fn() -> bool, progress: &dyn Fn(&str)) -> Measured {
        self.kept.lock().unwrap().push(keep.to_vec());
        if stop() {
            return Measured::default();
        }
        progress("measured");
        Measured { freed: Some(set.len() as u64 * 100), at_least: Some(set.len() as u64 * 10), method: rynas_api_types::space::MeasureMethod::ExtentWalk }
    }
    fn measure_lines(&self, mount: &Path, lines: &[rynas_btrfs::freed::Line], keep: &[PathBuf], stop: &dyn Fn() -> bool, progress: &dyn Fn(&str)) -> Measured {
        self.lines.lock().unwrap().push(lines.to_vec());
        let set: Vec<PathBuf> = lines.iter().flatten().filter(|x| x.1).map(|x| x.0.clone()).collect();
        self.measure(mount, &set, keep, stop, progress)
    }
    fn tree_bytes(&self, path: &Path, stop: &dyn Fn() -> bool) -> Option<u64> {
        rynas_btrfs::extents::tree_bytes(path, stop).ok().map(|x| x.0)
    }
    fn delete_subvolume(&self, path: &Path) -> Result<(), String> {
        let h: Value = std::fs::read(self.state.join("space/history.json")).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
        self.count_at_delete.lock().unwrap().push(h["thin"]["vol1"]["count"].as_u64().unwrap_or(0) as u32);
        std::fs::remove_dir_all(path).map_err(|e| e.to_string())
    }
    fn remove_tree(&self, path: &Path) -> Result<(), String> {
        if path.is_dir() { std::fs::remove_dir_all(path) } else { std::fs::remove_file(path) }.map_err(|e| e.to_string())
    }
    fn sync(&self, _: &Path) -> Result<(), String> {
        Ok(())
    }
    fn root(&self) -> PathBuf {
        self.root.clone()
    }
    fn run(&self, c: Cmd) -> Result<String, String> {
        self.ran.lock().unwrap().push(c.display());
        Ok(String::new())
    }
    fn receiving(&self, dir: &Path) -> bool {
        self.receiving.lock().unwrap().iter().any(|r| r.starts_with(dir))
    }
    fn fs_id(&self, path: &Path) -> Option<String> {
        path.exists().then(|| "test-fs".to_string())
    }
    fn measure_line(&self, line: &[Snap], anchor: bool, stop: &dyn Fn() -> bool, _: &dyn Fn(&str), cp: &mut Checkpoint, hooks: &mut dyn Hooks) -> Result<LineSpace, WalkError> {
        let sets = {
            let known = self.line_sets.lock().unwrap();
            line.iter().map(|s| known.get(&s.uuid).cloned()).collect::<Option<Vec<_>>>()
        };
        let sets = sets.ok_or_else(|| WalkError::Unsupported("no neighbour comparison here".into()))?;
        if self.line_gone.swap(false, Ordering::SeqCst)
            && let Some(s) = line.last()
        {
            std::fs::remove_dir_all(&s.path).unwrap();
            return Err(WalkError::Gone(format!("{}: No such file or directory (os error 2)", s.path.display())));
        }
        let at = *self.line_stop_at.lock().unwrap();
        let stop = || stop() || at.is_some_and(|n| self.line_reads.load(Ordering::SeqCst) >= n);
        let mut src = FakeLine { sets, reads: &self.line_reads, stop: &stop, delays: *self.line_delays.lock().unwrap() };
        rynas_btrfs::pcspace::measure_resumable(line, &mut src, true, anchor, cp, hooks)
    }
}

struct World {
    app: axum::Router,
    ops: Arc<Ops>,
    env: Arc<TestEnv>,
    space: Arc<Space>,
    notes: Arc<MemoryNotifier>,
    _dir: tempfile::TempDir,
}

const RO: &str = r#"{"readonly": true}"#;

fn world() -> World {
    let dir = tempfile::tempdir().unwrap();
    let (root, state_dir, vol) = (dir.path().join("root"), dir.path().join("state"), dir.path().join("vol1"));
    std::fs::create_dir_all(&root).unwrap();
    // a deleted job's snapshots, a removed PC's received snapshots, a rollback copy
    for t in ["20261001T0100", "20261002T0100"] {
        subvol(&vol.join(format!(".snapshots/old/old.{t}")), RO);
    }
    subvol(&vol.join("pcs/gone/root.20261001T0100"), r#"{"readonly": true, "received_uuid": "x"}"#);
    subvol(&vol.join("pcs/gone/root.20260901T0100"), r#"{"readonly": true, "received_uuid": "y"}"#);
    std::fs::create_dir_all(vol.join("docs.rynas-rollback-20261105T101010/sub")).unwrap();
    std::fs::write(vol.join("docs.rynas-rollback-20261105T101010/sub/f"), vec![1u8; 9000]).unwrap();
    let config = Arc::new(
        Config::open(ConfigOptions::new(&state_dir, &root), Arc::new(MemorySystem::new("nas")), vec![Arc::new(super::domain::SpaceDomain)]).unwrap(),
    );
    let mut ops = Ops::new(config, TaskManager::new(dir.path().join("tasks"), "nas", TaskConfig::default()).unwrap());
    ops.admins = AdminPolicy::new(vec!["rynas-admin".into()], groups);
    let ops = Arc::new(ops);
    let notes = Arc::new(MemoryNotifier::default());
    let env = Arc::new(TestEnv {
        vol,
        root,
        space: Mutex::new((1000, 500)),
        ran: Mutex::new(Vec::new()),
        receiving: Mutex::new(Vec::new()),
        state: state_dir.clone(),
        count_at_delete: Mutex::new(Vec::new()),
        kept: Mutex::new(Vec::new()),
        lines: Mutex::new(Vec::new()),
        line_sets: Mutex::new(BTreeMap::new()),
        line_reads: AtomicUsize::new(0),
        line_stop_at: Mutex::new(None),
        line_delays: Mutex::new((Duration::ZERO, Duration::ZERO)),
        line_gone: AtomicBool::new(false),
        on_space: Mutex::new(None),
        asleep: AtomicBool::new(false),
        probes: AtomicUsize::new(0),
    });
    let thumbs = dir.path().join("thumbs");
    std::fs::create_dir_all(thumbs.join("1000")).unwrap();
    std::fs::write(thumbs.join("1000/a.jpg"), vec![0u8; 4096]).unwrap();
    let pins = Arc::new(super::pins::Pins::at(super::pins::file(&state_dir)));
    let space = Space::new(ops.clone(), notes.clone(), env.clone(), state_dir, thumbs, dir.path().join("catalog"), pins);
    let clock = Arc::new(ManualClock::new(1_800_000_000_000));
    let totp = Arc::new(TotpManager::new(MemoryStorage::default(), clock.clone(), "rynas"));
    let mut st = DaemonState::new(Arc::new(NoAuth), totp, clock);
    st.ops = Some(ops.clone());
    st.space = Some(space.clone());
    World { app: router(st), ops, env, space, notes, _dir: dir }
}

async fn call(w: &World, who: &str, method: &str, uri: &str, body: Option<Value>) -> (StatusCode, Vec<u8>) {
    let mut req = Request::builder().method(method).uri(uri).header("x-rynas-user", who);
    if body.is_some() {
        req = req.header("content-type", "application/json");
    }
    let body = body.map_or(Body::empty(), |b| Body::from(b.to_string()));
    let r = w.app.clone().oneshot(req.body(body).unwrap()).await.unwrap();
    let s = r.status();
    (s, to_bytes(r.into_body(), 1 << 22).await.unwrap().to_vec())
}

async fn task(w: &World, b: &[u8]) -> rynas_api_types::TaskInfo {
    let id = serde_json::from_slice::<Value>(b).unwrap()["task_id"].as_str().unwrap().to_string();
    for _ in 0..500 {
        if let Some(t) = w.ops.tasks.get(&id)
            && t.status.is_finished()
        {
            return t;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("task {id} still running");
}

async fn overview(w: &World) -> SpaceOverview {
    let (s, b) = call(w, "admin", "GET", "/v1/space", None).await;
    assert_eq!(s, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
    serde_json::from_slice(&b).unwrap()
}

#[tokio::test]
async fn scan_pin_preview_delete() {
    let w = world();
    let (s, _) = call(&w, "bob", "GET", "/v1/space", None).await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    let o = overview(&w).await;
    assert_eq!(o.volumes.len(), 1);
    assert_eq!((o.volumes[0].total_bytes, o.volumes[0].free_bytes), (1000, 500));
    assert!(o.volumes[0].scanned_at_ms.is_none());

    let (s, b) = call(&w, "admin", "POST", "/v1/space/scan", None).await;
    assert_eq!(s, StatusCode::ACCEPTED);
    assert_eq!(task(&w, &b).await.status, TaskStatus::Ok);
    let o = overview(&w).await;
    let v = &o.volumes[0];
    assert!(v.scanned_at_ms.is_some());
    let old = v.sources.iter().find(|s| s.name == "old").expect("orphaned job");
    assert_eq!((old.count, old.freed_bytes, old.freed_at_least_bytes), (2, Some(200), Some(20)));
    // received snapshots of a PC rynas has no record of: "owner unknown", the newest kept
    let received = v.sources.iter().find(|s| s.id.starts_with("received:")).expect("received source");
    assert_eq!(received.snapshots[0].protected, Some(rynas_api_types::space::Protection::Newest));
    assert_eq!(received.snapshots[1].protected, None);
    let kinds: Vec<String> = o.review.iter().map(|r| format!("{:?}", r.kind)).collect();
    assert!(kinds.contains(&"OrphanSnapshots".to_string()) && kinds.contains(&"RollbackCopy".to_string()), "{kinds:?}");
    assert!(kinds.contains(&"ReceivedUnknownOwner".to_string()), "{kinds:?}");
    // never while a receive writes into the folder
    let old_received = received.snapshots[1].path.clone();
    w.env.receiving.lock().unwrap().push(w.env.vol.join("pcs/gone/.incoming"));
    let (_, b) = call(&w, "admin", "POST", "/v1/space/delete", Some(json!({"paths": [old_received], "confirm": 1}))).await;
    assert_eq!(task(&w, &b).await.status, TaskStatus::Error);
    assert!(Path::new(&old_received).exists());
    w.env.receiving.lock().unwrap().clear();
    let leftover = o.review.iter().find(|r| r.label.contains("rynas-rollback")).unwrap();
    assert!(leftover.bytes.unwrap_or(0) > 0);
    let thumbs = o.safe_actions.iter().find(|a| a.kind == rynas_api_types::space::SafeActionKind::Thumbnails).unwrap();
    assert!(thumbs.available && thumbs.items == 1);

    // pins: only read-only snapshots; a pinned one is never deleted
    let first = old.snapshots[0].path.clone();
    let second = old.snapshots[1].path.clone();
    let (s, b) = call(&w, "admin", "POST", "/v1/space/pin", Some(json!({"path": w.env.vol.join("pcs").display().to_string()}))).await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{}", String::from_utf8_lossy(&b));
    assert_eq!(serde_json::from_slice::<Value>(&b).unwrap()["field"], "path");
    let (s, _) = call(&w, "admin", "POST", "/v1/space/pin", Some(json!({"path": first}))).await;
    assert_eq!(s, StatusCode::NO_CONTENT);
    let (_, b) = call(&w, "admin", "GET", "/v1/space/pins", None).await;
    assert_eq!(serde_json::from_slice::<Value>(&b).unwrap()["paths"], json!([first]));
    let o = overview(&w).await;
    let snap = o.volumes[0].sources.iter().flat_map(|s| &s.snapshots).find(|x| x.path == first).unwrap();
    assert!(snap.pinned);

    // confirm must be the number of snapshots
    let (s, b) = call(&w, "admin", "POST", "/v1/space/delete", Some(json!({"paths": [first, second], "confirm": 1}))).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    assert_eq!(serde_json::from_slice::<Value>(&b).unwrap()["code"], rynas_api_types::error_codes::CONFIRMATION_REQUIRED);
    // a pinned one in the set: nothing at all is deleted
    let (s, b) = call(&w, "admin", "POST", "/v1/space/delete", Some(json!({"paths": [first, second], "confirm": 2}))).await;
    assert_eq!(s, StatusCode::ACCEPTED);
    let t = task(&w, &b).await;
    assert_eq!(t.status, TaskStatus::Error);
    assert!(Path::new(&first).exists() && Path::new(&second).exists());

    // the preview tells what can go and what is kept
    let (s, b) = call(&w, "admin", "POST", "/v1/space/preview", Some(json!({"paths": [first, second, "/vol9/nothing"]}))).await;
    assert_eq!(s, StatusCode::ACCEPTED);
    let id = serde_json::from_slice::<Value>(&b).unwrap()["task_id"].as_str().unwrap().to_string();
    assert_eq!(task(&w, &b).await.status, TaskStatus::Ok);
    let (_, b) = call(&w, "admin", "GET", &format!("/v1/space/previews/{id}"), None).await;
    let p: SpacePreview = serde_json::from_slice(&b).unwrap();
    assert!(p.done);
    assert_eq!(p.paths, std::slice::from_ref(&second));
    assert_eq!(p.refused.len(), 2);
    assert_eq!(p.freed_bytes, Some(100));

    // unpinned: both go
    let (s, _) = call(&w, "admin", "POST", "/v1/space/unpin", Some(json!({"path": first}))).await;
    assert_eq!(s, StatusCode::NO_CONTENT);
    let (_, b) = call(&w, "admin", "POST", "/v1/space/delete", Some(json!({"paths": [first, second], "confirm": 2}))).await;
    let t = task(&w, &b).await;
    assert_eq!(t.status, TaskStatus::Ok, "{:?}", t.error);
    assert!(!Path::new(&first).exists() && !Path::new(&second).exists());

    // review: the rollback copy, by its id
    let (_, b) = call(&w, "admin", "POST", "/v1/space/review/delete", Some(json!({"ids": [leftover.id], "confirm": 1}))).await;
    assert_eq!(task(&w, &b).await.status, TaskStatus::Ok);
    assert!(!w.env.vol.join("docs.rynas-rollback-20261105T101010").exists());
}

/// The review list of an older scan names a kernel apt removed since and an image: the
/// kernel counts as done ("already removed"), the image that cannot go fails on its own
/// and names why, the rollback copy is still removed, and what went leaves the cached list.
#[tokio::test]
async fn review_delete_goes_on_past_a_failed_item_and_gone_items_are_done() {
    let w = world();
    let (_, b) = call(&w, "admin", "POST", "/v1/space/scan", None).await;
    assert_eq!(task(&w, &b).await.status, TaskStatus::Ok);
    let leftover = overview(&w).await.review.into_iter().find(|r| r.label.contains("rynas-rollback")).unwrap();
    // what a scan of weeks ago left in the cache
    let gone_kernel = "kernel:linux-image-0.0.1-1-gone".to_string();
    let image = "image:sha256:e88415a90dd2f7efecdbc18de0490aff292764a3ac471531bf1d0481725591bd".to_string();
    let path = w.env.state.join("space/_global.json");
    let mut g: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    for (id, kind) in [(&gone_kernel, "old_kernel"), (&image, "unused_image")] {
        g["review"].as_array_mut().unwrap().push(json!({"id": id, "kind": kind, "volume": "system", "label": id, "bytes": 1, "created_ms": null}));
    }
    std::fs::write(&path, g.to_string()).unwrap();

    let ids = [gone_kernel.clone(), image.clone(), leftover.id.clone()];
    let (_, b) = call(&w, "admin", "POST", "/v1/space/review/delete", Some(json!({"ids": ids, "confirm": 3}))).await;
    let t = task(&w, &b).await;
    assert_eq!(t.status, TaskStatus::Error);
    let err = t.error.unwrap_or_default();
    // only the image failed (this world has no Docker), and the error says which and why
    assert!(err.starts_with("1 of 3 not removed: image:sha256:e884") && err.contains("Docker is not installed"), "{err}");
    assert!(!w.env.vol.join("docs.rynas-rollback-20261105T101010").exists(), "the others go on");
    let left: Vec<String> = overview(&w).await.review.into_iter().map(|r| r.id).collect();
    assert!(!left.contains(&gone_kernel) && !left.contains(&leftover.id), "{left:?}");
    assert!(left.contains(&image), "a failed item stays to be reviewed: {left:?}");
}

#[tokio::test]
async fn pins_go_only_with_their_snapshot_and_unreadable_config_stops_everything() {
    let w = world();
    let snaps = w.env.vol.join(".snapshots/old");
    let gone = snaps.join("old.20260101T0100").display().to_string();
    let kept_parent_missing = w.env.vol.join(".snapshots/nofolder/x.20260101T0100").display().to_string();
    let elsewhere = "/vol9/.snapshots/a/a.20260101T0100".to_string();
    let here = snaps.join("old.20261001T0100").display().to_string();
    for p in [&gone, &kept_parent_missing, &elsewhere, &here] {
        w.space.pins.set(p, true).unwrap();
    }
    w.space.prune_pins();
    let left = w.space.pins.all();
    // the folder is there on the mounted volume, the snapshot is not: forgotten
    assert!(!left.contains(&gone));
    // no folder, or a volume rynas does not see mounted: kept
    assert!(left.contains(&kept_parent_missing) && left.contains(&elsewhere) && left.contains(&here), "{left:?}");

    // a `snapshots` value that does not read: discovery stops, nothing is called "deleted job"
    let db = rusqlite::Connection::open(w._dir.path().join("state/config.db")).unwrap();
    db.execute("INSERT OR REPLACE INTO config (key, value, rev) VALUES ('snapshots', '{\"jobs\": 5}', 1)", []).unwrap();
    assert!(w.space.discover().is_err());
    let (_, b) = call(&w, "admin", "POST", "/v1/space/scan", None).await;
    assert_eq!(task(&w, &b).await.status, TaskStatus::Error);
    let (_, b) = call(&w, "admin", "POST", "/v1/space/delete", Some(json!({"paths": [here], "confirm": 1}))).await;
    assert_eq!(task(&w, &b).await.status, TaskStatus::Error);
    assert!(Path::new(&here).exists());
}

#[tokio::test]
async fn settings_actions_and_low_space() {
    let w = world();
    let (s, b) = call(&w, "admin", "PUT", "/v1/space/settings", Some(json!({"low_free_pct": 30, "recover_pct": 20}))).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    assert_eq!(serde_json::from_slice::<Value>(&b).unwrap()["field"], "recover_pct");
    let (s, b) = call(&w, "admin", "PUT", "/v1/space/settings", Some(json!({"auto_free": ["vol1"]}))).await;
    assert_eq!(s, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
    let back: SpaceSettings = serde_json::from_slice(&b).unwrap();
    assert_eq!(back.auto_free, ["vol1"]);
    let (_, b) = call(&w, "admin", "GET", "/v1/space/settings", None).await;
    assert_eq!(serde_json::from_slice::<SpaceSettings>(&b).unwrap().auto_free, ["vol1"]);

    let (s, _) = call(&w, "admin", "POST", "/v1/space/actions/format-disk", None).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    let (s, b) = call(&w, "admin", "POST", "/v1/space/actions/thumbnails", None).await;
    assert_eq!(s, StatusCode::ACCEPTED);
    assert_eq!(task(&w, &b).await.status, TaskStatus::Ok);
    assert!(!w.space.thumbs.join("1000/a.jpg").exists());
    let (_, b) = call(&w, "admin", "POST", "/v1/space/actions/apt-clean", None).await;
    assert_eq!(task(&w, &b).await.status, TaskStatus::Ok);
    assert!(w.env.ran.lock().unwrap().iter().any(|c| c.contains("apt-get clean")));

    // free space: 50 % → 5 %: low (once), 12 %: still low, 20 %: back to normal
    w.space.guard(&|_| {});
    assert!(w.notes.take().is_empty());
    *w.env.space.lock().unwrap() = (1000, 50);
    w.space.guard(&|_| {});
    w.space.guard(&|_| {});
    let n = w.notes.take();
    assert_eq!(n.iter().filter(|e| e.code == "space.low_free").count(), 1, "{n:?}");
    assert_eq!(n[0].actions[0].url, "/storage/space");
    *w.env.space.lock().unwrap() = (1000, 120);
    w.space.guard(&|_| {});
    assert!(w.notes.take().iter().all(|e| e.code != "space.free_ok"));
    *w.env.space.lock().unwrap() = (1000, 200);
    w.space.guard(&|_| {});
    assert_eq!(w.notes.take().iter().filter(|e| e.code == "space.free_ok").count(), 1);
}

/// The claim of the automatic cleanup in the tests: given back when dropped.
struct Held(Arc<AtomicBool>);

impl Drop for Held {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

#[tokio::test]
async fn automatic_cleanup_one_deletion_at_a_time() {
    let w = world();
    // a share job with four snapshots (its own lock file name: tests run in parallel)
    let job = format!("thin{}", std::process::id());
    let snaps = w.env.vol.join(format!(".snapshots/{job}"));
    subvol(&w.env.vol.join("docs"), r#"{"generation": 9}"#);
    for t in ["20261001T0100", "20261002T0100", "20261003T0100", "20261004T0100"] {
        subvol(&snaps.join(format!("{job}.{t}")), RO);
    }
    let cfg = json!({"jobs": [{"name": job, "subvolume": w.env.vol.join("docs"), "snapshot_dir": snaps}]});
    let db = rusqlite::Connection::open(w._dir.path().join("state/config.db")).unwrap();
    db.execute("INSERT OR REPLACE INTO config (key, value, rev) VALUES ('snapshots', ?1, 1)", [cfg.to_string()]).unwrap();
    *w.env.space.lock().unwrap() = (1000, 50);
    let settings = SpaceSettings { auto_free: vec!["vol1".into()], ..Default::default() };
    let (held, claims) = (Arc::new(AtomicBool::new(false)), Arc::new(AtomicUsize::new(0)));
    let claim = || -> Result<Claim, String> {
        assert!(!held.swap(true, Ordering::SeqCst), "the volume is given back between deletions");
        claims.fetch_add(1, Ordering::SeqCst);
        Ok(Box::new(Held(held.clone())))
    };
    // the space never comes back: everything but the protected newest goes, one at a time
    let gone = w.space.thin("vol1", &w.env.vol, &settings, &claim, &|_| {});
    assert_eq!(gone.len(), 3, "{gone:?}");
    assert!(snaps.join(format!("{job}.20261004T0100")).exists());
    // the day's count was on disk before each next deletion
    assert_eq!(*w.env.count_at_delete.lock().unwrap(), [0, 1, 2]);
    assert_eq!(claims.load(Ordering::SeqCst), 4);
    let n = w.notes.take();
    assert_eq!(n.iter().filter(|e| e.code == "space.auto_freed").count(), 1, "{n:?}");
    let stuck: Vec<&rynas_api_types::notify::NewEvent> = n.iter().filter(|e| e.code == "space.auto_free_stuck").collect();
    assert_eq!(stuck.len(), 1);
    assert_eq!(stuck[0].key.as_deref(), Some("space:vol1:auto_free_stuck"));
    assert_eq!(stuck[0].state, EventState::Firing);
    // the next pass waits an hour; run anyway, it notifies nothing more within the hour
    assert!(w.space.thin("vol1", &w.env.vol, &settings, &claim, &|_| {}).is_empty());
    assert_eq!(claims.load(Ordering::SeqCst), 4);
    w.space.history.lock().unwrap().thin.get_mut("vol1").unwrap().cooldown_until_ms = 0;
    assert!(w.space.thin("vol1", &w.env.vol, &settings, &claim, &|_| {}).is_empty());
    assert!(w.notes.take().iter().all(|e| e.code != "space.auto_free_stuck"));
    // free space back: the problem resolves, quietly
    w.space.guard(&|_| {});
    *w.env.space.lock().unwrap() = (1000, 200);
    w.space.guard(&|_| {});
    let n = w.notes.take();
    assert!(n.iter().any(|e| e.key.as_deref() == Some("space:vol1:auto_free_stuck") && e.quiet && e.state == EventState::Resolved), "{n:?}");
    assert!(w.space.history.lock().unwrap().stuck_notified_ms.is_empty());
    // discovery of the affected volume only
    assert!(w.space.discover_in(Some("vol9")).unwrap().sources.is_empty());
    assert!(!w.space.discover_in(Some("vol1")).unwrap().sources.is_empty());
    // a pass out of time deletes nothing; a suspended volume is not thinned
    *w.env.space.lock().unwrap() = (1000, 50);
    w.space.history.lock().unwrap().thin.get_mut("vol1").unwrap().cooldown_until_ms = 0;
    let before = claims.load(Ordering::SeqCst);
    let (gone, stop) = w.space.thin_within("vol1", &w.env.vol, &settings, &claim, &|_| {}, Duration::ZERO);
    assert!(gone.is_empty());
    // the reason the task turns into "partial"
    assert_eq!(stop, Some(super::model::ThinStop::TimeCap));
    assert_eq!(w.space.thin_waits("vol1"), None);
    // a pass a person stopped: none at the next turn, until tomorrow or new settings
    w.space.thin_stopped_by_user("vol1");
    assert_eq!(w.space.thin_waits("vol1"), Some(super::model::ThinStop::Cooldown));
    db.execute("INSERT OR REPLACE INTO config (key, value, rev) VALUES ('space', ?1, 1)", [json!({"low_free_pct": 7}).to_string()]).unwrap();
    assert_eq!(w.space.thin_waits("vol1"), None, "changed settings release the wait");
    w.space.history.lock().unwrap().thin_suspended.insert("vol1".into());
    assert!(w.space.thin("vol1", &w.env.vol, &settings, &claim, &|_| {}).is_empty());
    assert_eq!(claims.load(Ordering::SeqCst), before);
    assert!(w.notes.take().is_empty());
}

#[tokio::test]
async fn the_preview_keeps_only_the_neighbours_and_has_a_time_limit() {
    let w = world();
    for t in ["20261003T0100", "20261004T0100", "20261005T0100", "20261006T0100"] {
        subvol(&w.env.vol.join(format!(".snapshots/old/old.{t}")), RO);
    }
    let p = |t: &str| w.env.vol.join(format!(".snapshots/old/old.{t}"));
    let set: Vec<String> = [p("20261004T0100"), p("20261003T0100")].iter().map(|x| x.display().to_string()).collect();
    let lines = Mutex::new(Vec::<String>::new());
    let log = |l: &str| lines.lock().unwrap().push(l.to_string());
    let r = w.space.run_preview(&set, &|| false, &log);
    assert_eq!(r.paths.len(), 2, "{:?}", r.refused);
    assert_eq!(r.freed_bytes, Some(200));
    assert_eq!(r.timed_out_minutes, None);
    // the kept snapshot on each side of the run, not the farther ones
    let mut kept = w.env.kept.lock().unwrap().last().cloned().unwrap();
    kept.sort();
    assert_eq!(kept, vec![p("20261002T0100"), p("20261005T0100")]);
    assert!(lines.lock().unwrap().iter().any(|l| l == "measured"));
    // the diff gets the whole line, oldest first, the selection marked
    let line = w.env.lines.lock().unwrap().last().cloned().unwrap();
    let marks: Vec<(String, bool)> = line[0].iter().map(|(x, s)| (x.file_name().unwrap().to_string_lossy().into_owned(), *s)).collect();
    let want: Vec<(String, bool)> = ["01", "02", "03", "04", "05", "06"].iter().map(|d| (format!("old.202610{d}T0100"), *d == "03" || *d == "04")).collect();
    assert_eq!((line.len(), marks), (1, want));

    // past the time limit: no number, and why
    let r = w.space.run_preview_within(&set, &|| false, &log, Duration::ZERO);
    assert_eq!((r.freed_bytes, r.freed_at_least_bytes), (None, None));
    assert_eq!(r.method, rynas_api_types::space::MeasureMethod::None);
    assert_eq!(r.timed_out_minutes, Some(0));
    assert!(r.done && r.error.is_none());
    assert!(lines.lock().unwrap().iter().any(|l| l.starts_with("not measured")));
}

/// A line of snapshots of thousands of extents, about 1900 candidates per pair.
fn big_line(n: usize) -> Vec<BTreeSet<(u64, u64)>> {
    let mut out = Vec::new();
    let mut cur: BTreeSet<(u64, u64)> = (0..3000u64).map(|i| (i * 16, 4096 * (1 + i % 7))).collect();
    let mut next = 1_000_000u64;
    for s in 0..n as u64 {
        out.push(cur.clone());
        cur.retain(|e| (e.0 / 16 + s) % 3 != 0);
        for j in 0..900 {
            cur.insert((next, 8192 + 4096 * (j % 5)));
            next += 16;
        }
    }
    out
}

#[tokio::test]
async fn measures_go_on_from_where_they_stopped() {
    let w = world();
    let sets = big_line(5);
    for (i, s) in sets.iter().enumerate() {
        w.env.line_sets.lock().unwrap().insert(format!("u{i}"), s.clone());
    }
    let add = |i: usize| subvol(&w.env.vol.join(format!(".snapshots/big/big.2026110{}T0100", i + 1)), &format!(r#"{{"readonly": true, "uuid": "u{i}"}}"#));
    for i in 0..4 {
        add(i);
    }
    // a line without a live folder takes each extent once
    let truth = |n: usize| -> u64 { sets[..n].iter().flatten().collect::<BTreeSet<_>>().iter().map(|e| e.1).sum() };
    let candidates = |a: usize, b: usize| sets[a].symmetric_difference(&sets[b]).count();
    let logs = Mutex::new(Vec::<String>::new());
    let log = |l: &str| logs.lock().unwrap().push(l.to_string());
    let scan = |mode, reads: Option<usize>| {
        *w.env.line_stop_at.lock().unwrap() = reads.map(|n| w.env.line_reads.load(Ordering::SeqCst) + n);
        w.space.scan(Some("vol1"), mode, &DockerFacts::default(), &log, &|_| {}, &|| false).unwrap()
    };
    let progress = || -> Value { serde_json::from_slice(&std::fs::read(w.env.state.join("space/measure-progress.json")).unwrap()).unwrap() };
    let unfinished = |p: &Value| p["unfinished"].as_array().is_some_and(|a| a.iter().any(|v| v == "vol1"));

    // a person's Measure out of time: partial, with what it compared kept
    let end = scan(ScanMode::Full, Some(2500));
    assert!(end.partial.as_deref().is_some_and(|p| p.contains("big")), "{end:?}");
    let p = progress();
    assert_eq!(p["volumes"]["vol1"]["pairs"].as_array().map(Vec::len), Some(1), "{p}");
    assert_eq!(p["volumes"]["vol1"]["partial"].as_array().map(Vec::len), Some(1), "{p}");
    assert!(unfinished(&p));
    assert!(logs.lock().unwrap().iter().any(|l| l.contains("stopped at 768 of")), "{:?}", logs.lock().unwrap());

    // the next one goes on from there: nothing read twice, the numbers of one never stopped
    let end = scan(ScanMode::Full, None);
    assert_eq!(end.partial, None);
    assert_eq!(w.env.line_reads.load(Ordering::SeqCst), candidates(0, 1) + candidates(1, 2) + candidates(2, 3));
    let freed = |o: &SpaceOverview| o.volumes[0].sources.iter().find(|s| s.dir.ends_with(".snapshots/big")).and_then(|s| s.freed_bytes);
    assert_eq!(freed(&overview(&w).await), Some(truth(4)));
    let p = progress();
    assert!(p["volumes"].get("vol1").is_none() && !unfinished(&p), "{p}");

    // a new snapshot: the automatic update stops part way, ends Ok (not partial), says what
    // is left, and the volume's numbers show as pending
    add(4);
    logs.lock().unwrap().clear();
    let end = scan(ScanMode::Changes, Some(300));
    assert_eq!(end.partial, None);
    assert!(logs.lock().unwrap().iter().any(|l| l.contains("left for next time")), "{:?}", logs.lock().unwrap());
    assert!(unfinished(&progress()));
    assert_eq!(overview(&w).await.pending, ["vol1"]);
    // the next update ends it
    let end = scan(ScanMode::Changes, None);
    assert_eq!(end.partial, None);
    assert_eq!(freed(&overview(&w).await), Some(truth(5)));
    assert!(!unfinished(&progress()) && overview(&w).await.pending.is_empty());
}

#[tokio::test]
async fn automatic_updates_hand_over_after_their_slice_and_still_finish() {
    let w = world();
    let sets = big_line(7);
    for (i, s) in sets.iter().enumerate() {
        w.env.line_sets.lock().unwrap().insert(format!("u{i}"), s.clone());
    }
    let add = |i: usize| subvol(&w.env.vol.join(format!(".snapshots/big/big.2026110{}T0100", i + 1)), &format!(r#"{{"readonly": true, "uuid": "u{i}"}}"#));
    let truth = |n: usize| -> u64 { sets[..n].iter().flatten().collect::<BTreeSet<_>>().iter().map(|e| e.1).sum() };
    let candidates = |a: usize, b: usize| sets[a].symmetric_difference(&sets[b]).count();
    let freed = |o: &SpaceOverview| o.volumes[0].sources.iter().find(|s| s.dir.ends_with(".snapshots/big")).and_then(|s| s.freed_bytes);
    let unfinished = || w.space.progress.lock().unwrap().unfinished.contains("vol1");
    let logs = Mutex::new(Vec::<String>::new());
    let log = |l: &str| logs.lock().unwrap().push(l.to_string());
    let scan = |mode, cancelled: bool| w.space.scan(Some("vol1"), mode, &DockerFacts::default(), &log, &|_| {}, &|| cancelled).unwrap();
    for i in 0..4 {
        add(i);
    }
    assert_eq!(scan(ScanMode::Full, false).partial, None);
    assert_eq!(freed(&overview(&w).await), Some(truth(4)));

    // a slice already over: each pass still counts something before it hands over (taking
    // a finished pair from the checkpoint is not enough), ends Ok, and the passes finish
    w.space.changes_slice_ms.store(0, Ordering::Release);
    add(4);
    add(5);
    let before = w.env.line_reads.load(Ordering::SeqCst);
    let mut passes = 0;
    loop {
        passes += 1;
        assert!(passes < 40, "never finished");
        assert_eq!(scan(ScanMode::Changes, false).partial, None);
        if !unfinished() {
            break;
        }
    }
    assert!(passes > 3, "{passes}");
    assert_eq!(freed(&overview(&w).await), Some(truth(6)));
    // the two new pairs, each candidate read once
    assert_eq!(w.env.line_reads.load(Ordering::SeqCst) - before, candidates(3, 4) + candidates(4, 5));

    // an update someone cancelled: its numbers show as not up to date, nothing takes it up
    // by itself
    add(6);
    scan(ScanMode::Changes, true);
    assert!(!unfinished());
    assert_eq!(overview(&w).await.pending, ["vol1"]);
    // an update that goes on next time, then cancelled: it still goes on next time
    assert_eq!(scan(ScanMode::Changes, false).partial, None);
    assert!(unfinished());
    scan(ScanMode::Changes, true);
    assert!(unfinished());
    assert_eq!(overview(&w).await.pending, ["vol1"]);
    w.space.changes_slice_ms.store(super::CHANGES_SLICE.as_millis() as u64, Ordering::Release);
    scan(ScanMode::Changes, false);
    assert_eq!(freed(&overview(&w).await), Some(truth(7)));
    assert!(!unfinished() && overview(&w).await.pending.is_empty());
    assert!(logs.lock().unwrap().iter().any(|l| l.contains("left for next time")));
}

#[tokio::test]
async fn an_automatic_update_counts_a_third_of_its_slice_before_it_hands_over() {
    let w = world();
    let sets = big_line(6);
    for (i, s) in sets.iter().enumerate() {
        w.env.line_sets.lock().unwrap().insert(format!("u{i}"), s.clone());
    }
    let add = |i: usize| subvol(&w.env.vol.join(format!(".snapshots/big/big.2026110{}T0100", i + 1)), &format!(r#"{{"readonly": true, "uuid": "u{i}"}}"#));
    let truth: u64 = sets.iter().flatten().collect::<BTreeSet<_>>().iter().map(|e| e.1).sum();
    let freed = |o: &SpaceOverview| o.volumes[0].sources.iter().find(|s| s.dir.ends_with(".snapshots/big")).and_then(|s| s.freed_bytes);
    let scan = || w.space.scan(Some("vol1"), ScanMode::Changes, &DockerFacts::default(), &|_| {}, &|_| {}, &|| false).unwrap();
    for i in 0..4 {
        add(i);
    }
    w.space.scan(Some("vol1"), ScanMode::Full, &DockerFacts::default(), &|_| {}, &|_| {}, &|| false).unwrap();
    add(4);
    add(5);
    // a slice of 150 ms (so at least 50 ms of counting), building a pair's candidates takes
    // longer than the whole slice, each reference list 100 µs
    let slice = Duration::from_millis(150);
    w.space.changes_slice_ms.store(slice.as_millis() as u64, Ordering::Release);
    *w.env.line_delays.lock().unwrap() = (Duration::from_millis(200), Duration::from_micros(100));
    let mut passes = 0;
    loop {
        passes += 1;
        assert!(passes < 40, "never finished");
        let (t, reads) = (std::time::Instant::now(), w.env.line_reads.load(Ordering::SeqCst));
        let end = scan();
        assert_eq!(end.partial, None);
        if !w.space.progress.lock().unwrap().unfinished.contains("vol1") {
            break;
        }
        // handed over only after counting long enough, never right after building the list
        assert!(t.elapsed() >= Duration::from_millis(200) + slice / 3, "{:?}", t.elapsed());
        assert!(w.env.line_reads.load(Ordering::SeqCst) > reads);
    }
    assert!(passes >= 2, "{passes}");
    assert_eq!(freed(&overview(&w).await), Some(truth));
}

#[tokio::test]
async fn a_snapshot_that_goes_away_during_a_measure_is_measured_again() {
    let w = world();
    let sets = big_line(5);
    for (i, s) in sets.iter().enumerate() {
        w.env.line_sets.lock().unwrap().insert(format!("u{i}"), s.clone());
    }
    let add = |i: usize| subvol(&w.env.vol.join(format!(".snapshots/big/big.2026110{}T0100", i + 1)), &format!(r#"{{"readonly": true, "uuid": "u{i}"}}"#));
    let truth = |n: usize| -> u64 { sets[..n].iter().flatten().collect::<BTreeSet<_>>().iter().map(|e| e.1).sum() };
    let freed = |o: &SpaceOverview| o.volumes[0].sources.iter().find(|s| s.dir.ends_with(".snapshots/big")).and_then(|s| s.freed_bytes);
    let unfinished = || w.space.progress.lock().unwrap().unfinished.contains("vol1");
    let logs = Mutex::new(Vec::<String>::new());
    let log = |l: &str| logs.lock().unwrap().push(l.to_string());
    let scan = |mode| w.space.scan(Some("vol1"), mode, &DockerFacts::default(), &log, &|_| {}, &|| false).unwrap();
    for i in 0..4 {
        add(i);
    }
    assert_eq!(scan(ScanMode::Full).partial, None);
    assert_eq!(freed(&overview(&w).await), Some(truth(4)));

    // an automatic update after a new snapshot, which a retention pass deletes while it is
    // measured: no number now and the last one is not passed off as current; the update
    // ends Ok and the volume is left for the next one, which measures what is there
    add(4);
    w.env.line_gone.store(true, Ordering::SeqCst);
    assert_eq!(scan(ScanMode::Changes).partial, None);
    assert!(logs.lock().unwrap().iter().any(|l| l.contains("went away")), "{:?}", logs.lock().unwrap());
    assert!(unfinished());
    assert_eq!(overview(&w).await.pending, ["vol1"]);
    assert_eq!(scan(ScanMode::Changes).partial, None);
    assert!(!unfinished() && overview(&w).await.pending.is_empty());
    assert_eq!(freed(&overview(&w).await), Some(truth(4)));

    // a person's Measure that meets the same ends partial, and the next one finishes
    add(4);
    w.env.line_gone.store(true, Ordering::SeqCst);
    let end = scan(ScanMode::Full);
    assert!(end.partial.as_deref().is_some_and(|p| p.contains("big")), "{end:?}");
    add(4);
    assert_eq!(scan(ScanMode::Full).partial, None);
    assert_eq!(freed(&overview(&w).await), Some(truth(5)));
}

#[tokio::test]
async fn a_scan_keeps_what_the_cleanup_and_the_watch_saved_while_it_ran() {
    let w = world();
    // while the scan runs, a person stops a cleanup pass (a pause until tomorrow) and the
    // low-space watch marks the volume low
    let s = w.space.clone();
    *w.env.on_space.lock().unwrap() = Some(Box::new(move || {
        s.thin_stopped_by_user("vol1");
        s.history.lock().unwrap().low.push("vol1".into());
        s.save_history();
    }));
    w.space.scan(Some("vol1"), ScanMode::Full, &DockerFacts::default(), &|_| {}, &|_| {}, &|| false).unwrap();
    assert!(w.env.on_space.lock().unwrap().is_none(), "the other work ran during the scan");
    assert_eq!(w.space.thin_waits("vol1"), Some(super::model::ThinStop::Cooldown), "the pause stays");
    let h = w.space.history.lock().unwrap().clone();
    assert!(h.low.iter().any(|l| l == "vol1"), "{h:?}");
    // the scan's own numbers are there too, and the file holds the same
    assert!(h.series.contains_key("volume:vol1"), "{h:?}");
    let disk: super::model::History = serde_json::from_slice(&std::fs::read(w.env.state.join("space/history.json")).unwrap()).unwrap();
    assert_eq!(disk, h);
    assert!(overview(&w).await.volumes[0].low_free);
}

#[tokio::test]
async fn the_history_file_is_whole_with_writers_at_once_and_a_damaged_one_is_kept_aside() {
    let w = world();
    // several threads change and save the history at once: the file is always whole and
    // ends with the newest state
    std::thread::scope(|sc| {
        for t in 0..8u64 {
            let s = &w.space;
            sc.spawn(move || {
                for i in 0..40u64 {
                    s.history.lock().unwrap().stuck_notified_ms.insert(format!("vol{t}"), i);
                    s.save_history();
                }
            });
        }
    });
    let dir = w.env.state.join("space");
    let disk: super::model::History = serde_json::from_slice(&std::fs::read(dir.join("history.json")).unwrap()).unwrap();
    assert_eq!(disk, *w.space.history.lock().unwrap());
    assert!((0..8).all(|t| disk.stuck_notified_ms.get(&format!("vol{t}")) == Some(&39)), "{disk:?}");
    let names: Vec<String> = std::fs::read_dir(&dir).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
    assert!(!names.iter().any(|n| n.ends_with(".new")), "no temporary file left: {names:?}");
    // a file that cannot be read: an empty history, the file kept aside for a look
    std::fs::write(dir.join("history.json"), b"{\"thin_suspended\": [\"vol1\"").unwrap();
    assert_eq!(super::load_history(&dir), super::model::History::default());
    let aside: Vec<PathBuf> = std::fs::read_dir(&dir).unwrap().flatten().map(|e| e.path()).filter(|p| p.to_string_lossy().contains("history.json.damaged-")).collect();
    assert_eq!(aside.len(), 1, "{aside:?}");
    assert_eq!(std::fs::read(&aside[0]).unwrap(), b"{\"thin_suspended\": [\"vol1\"");
    assert!(!dir.join("history.json").exists());
    // no file: an empty history, nothing said
    assert_eq!(super::load_history(&dir), super::model::History::default());
}

#[tokio::test]
async fn a_scan_cancelled_while_queued_does_not_stay_running() {
    let w = world();
    // other work holds every task slot: the scan waits in the queue
    let gate = rynas_tasks::CancellationToken::new();
    let mut blockers = Vec::new();
    for _ in 0..TaskConfig::default().max_concurrent {
        let g = gate.clone();
        blockers.push(w.ops.tasks.spawn("block", "admin", move |_| async move {
            g.cancelled().await;
            Ok(())
        }).unwrap());
    }
    for _ in 0..50 {
        if blockers.iter().all(|b| w.ops.tasks.get(b).is_some_and(|i| i.status == TaskStatus::Running)) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let id = w.space.spawn_scan("admin", None, ScanMode::Full).unwrap();
    assert_eq!(w.ops.tasks.get(&id).unwrap().status, TaskStatus::Queued);
    assert!(overview(&w).await.scanning);
    // cancelled from the task list: its job never runs, yet the scan is over
    w.ops.tasks.cancel(&id).unwrap();
    assert_eq!(w.ops.tasks.wait(&id).await.unwrap().status, TaskStatus::Cancelled);
    assert!(!overview(&w).await.scanning);
    gate.cancel();
    for b in blockers {
        w.ops.tasks.wait(&b).await.unwrap();
    }
    // and the next one starts
    let (s, b) = call(&w, "admin", "POST", "/v1/space/scan", None).await;
    assert_eq!(s, StatusCode::ACCEPTED, "{}", String::from_utf8_lossy(&b));
    assert_eq!(task(&w, &b).await.status, TaskStatus::Ok);
}

#[tokio::test]
async fn an_automatic_update_reads_nothing_on_a_volume_whose_disks_sleep() {
    let w = world();
    w.space.pending.lock().unwrap().insert("vol1".into());
    w.env.asleep.store(true, Ordering::SeqCst);
    let probes = w.env.probes.load(Ordering::SeqCst);
    let scan = |mode| w.space.scan(Some("vol1"), mode, &DockerFacts::default(), &|_| {}, &|_| {}, &|| false).unwrap();
    assert_eq!(scan(ScanMode::Changes), super::ScanEnd::default());
    // no folder of it was looked at, and it stays pending for when its disks are awake
    assert_eq!(w.env.probes.load(Ordering::SeqCst), probes);
    assert!(w.space.pending.lock().unwrap().contains("vol1"));
    // awake: it is brought up to date
    w.env.asleep.store(false, Ordering::SeqCst);
    scan(ScanMode::Changes);
    assert!(w.env.probes.load(Ordering::SeqCst) > probes);
    assert!(!w.space.pending.lock().unwrap().contains("vol1"));
}
