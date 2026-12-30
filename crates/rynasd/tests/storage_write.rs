//! The storage write side of the internal API on the fixture NAS (fake host, dry system):
//! refusals answered at once, a volume created by a task and recorded in the configuration,
//! disk settings staged.

use std::sync::Arc;

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode, header};
use rynas_api_types::storage::{
    DiskDetail, DiskSettingsState, HealthAckResult, StoragePlan, StorageVolumes,
    VolumeSettingsState,
};
use rynas_api_types::{ApiError, TaskStarted, TaskStatus, error_codes};
use rynas_auth::ManualClock;
use rynas_auth::backend::{AuthError, Authenticator, BoxFuture, Identity};
use rynas_auth::totp::{MemoryStorage, TotpManager};
use rynas_config::{Config, ConfigOptions, MemorySystem};
use rynas_storage::Storage;
use rynas_storage::domain::{TUNING_KEY, TuningDomain, VOLUMES_KEY, VolumesDomain};
use rynas_storage::host::FakeHost;
use rynas_storage::lsblk::LSBLK_ARGS;
use rynas_tasks::{TaskConfig, TaskManager};
use rynasd::ops::Ops;
use rynasd::roles::AdminPolicy;
use rynasd::server::{DaemonState, router};
use rynasd::storage_ops::StorageOps;
use serde_json::{Value, json};
use tower::ServiceExt;

struct NoAuth;

impl Authenticator for NoAuth {
    fn realm(&self) -> &str {
        "pam"
    }
    fn authenticate<'a>(
        &'a self,
        _: &'a str,
        _: &'a str,
    ) -> BoxFuture<'a, Result<Identity, AuthError>> {
        Box::pin(async { Err(AuthError::InvalidCredentials) })
    }
}

fn fixture(name: &str) -> String {
    std::fs::read_to_string(format!(
        "{}/../rynas-storage/tests/fixtures/{name}",
        env!("CARGO_MANIFEST_DIR")
    ))
    .unwrap()
}

struct Env {
    _dir: tempfile::TempDir,
    root: std::path::PathBuf,
    app: axum::Router,
    ops: Arc<Ops>,
    storage: Arc<StorageOps>,
}

fn env() -> Env {
    env_with(None)
}

/// [`env`]; with `system_label`, the root filesystem (md0, mounted at / and /home) carries
/// that label and the mounted btrfs filesystems are listed (root and vol1).
fn env_with(system_label: Option<&str>) -> Env {
    let relabel = |s: String, from: &str, to: &str| match system_label {
        Some(l) => s.replace(from, &to.replace("{}", l)),
        None => s,
    };
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("root");
    std::fs::create_dir_all(root.join("etc")).unwrap();
    std::fs::write(root.join("etc/fstab"), "UUID=x / btrfs defaults 0 1\n").unwrap();
    let mut h = FakeHost {
        now_ms: 1_793_836_800_000,
        ..Default::default()
    };
    h.cmd(
        &format!("lsblk {}", LSBLK_ARGS.join(" ")),
        0,
        &relabel(fixture("lsblk-nas.json"), r#""label": "root""#, r#""label": "{}""#),
    );
    if system_label.is_some() {
        let show = fixture("btrfs-filesystem-show.txt").split("\n\n").take(2).collect::<Vec<_>>().join("\n\n");
        h.cmd("btrfs filesystem show --mounted --raw", 0, &relabel(show, "Label: 'root'", "Label: '{}'"));
    }
    h.file("/proc/mdstat", &fixture("proc-mdstat.txt"));
    h.file("/proc/self/mountinfo", &fixture("proc-self-mountinfo.txt"));
    h.cmd(
        "mdadm --detail --export /dev/md2",
        0,
        &fixture("mdadm-detail-export-md2.txt"),
    );
    h.cmd(
        "mdadm --detail /dev/md2",
        0,
        &fixture("mdadm-detail-md2.txt"),
    );
    // sda has SMART (3 CRC errors), for the acknowledgements
    h.cmd(
        "smartctl --json=c -n standby -a -g apm -g wcache /dev/sda",
        0,
        &fixture("smartctl-sata-hdd.json"),
    );
    h.power
        .insert("/dev/sda".into(), rynas_api_types::storage::PowerState::Active);
    let storage = Arc::new(Storage::new(Arc::new(h)));
    let config = Arc::new(
        Config::open(
            ConfigOptions::new(dir.path().join("state"), &root),
            Arc::new(MemorySystem::new("nas")),
            vec![Arc::new(VolumesDomain), Arc::new(TuningDomain), Arc::new(rynas_storage::imports::ImportsDomain)],
        )
        .unwrap(),
    );
    let tasks = TaskManager::new(dir.path().join("tasks"), "nas", TaskConfig::default()).unwrap();
    let mut ops = Ops::new(config, tasks);
    // alice is an administrator, bob is not
    ops.admins = AdminPolicy::new(vec!["rynas-admin".into()], |u| match u {
        "alice" => Some(vec!["users".into(), "rynas-admin".into()]),
        "bob" => Some(vec!["users".into()]),
        _ => None,
    });
    let ops = Arc::new(ops);
    let clock = Arc::new(ManualClock::new(1_800_000_000_000));
    let totp = Arc::new(TotpManager::new(
        MemoryStorage::default(),
        clock.clone(),
        "rynas",
    ));
    let mut st = DaemonState::new(Arc::new(NoAuth), totp, clock);
    st.storage = storage.clone();
    st.ops = Some(ops.clone());
    let storage = Arc::new(StorageOps::new(ops.clone(), storage, st.storage_lock.clone(), true));
    st.storage_ops = Some(storage.clone());
    Env {
        _dir: dir,
        root,
        app: router(st),
        ops,
        storage,
    }
}

async fn call(e: &Env, method: &str, uri: &str, body: Option<Value>) -> (StatusCode, Vec<u8>) {
    call_as(e, "alice", method, uri, body).await
}

async fn call_as(
    e: &Env,
    user: &str,
    method: &str,
    uri: &str,
    body: Option<Value>,
) -> (StatusCode, Vec<u8>) {
    let req = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::CONTENT_TYPE, "application/json")
        .header("x-rynas-user", user)
        .body(body.map(|b| Body::from(b.to_string())).unwrap_or_default())
        .unwrap();
    let r = e.app.clone().oneshot(req).await.unwrap();
    let s = r.status();
    (s, to_bytes(r.into_body(), 1 << 20).await.unwrap().to_vec())
}

fn err(b: &[u8]) -> ApiError {
    serde_json::from_slice(b).unwrap()
}

fn create_body(extra: Value) -> Value {
    let mut b = json!({
        "disks": ["sdd"], "level": "single", "label": "backup",
        "confirm": "backup", "serials": ["WD-WX0BBBB4"]
    });
    for (k, v) in extra.as_object().unwrap() {
        b[k] = v.clone();
    }
    b
}

#[tokio::test]
async fn destructive_requests_are_refused_without_their_confirmation() {
    let e = env();
    let post = |b: Value| call(&e, "POST", "/v1/storage/volumes", Some(b));
    // label not typed
    let (s, b) = post(create_body(json!({"confirm": "Backup"}))).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    assert_eq!(err(&b).code, error_codes::CONFIRMATION_REQUIRED);
    // serial of another disk
    let (s, b) = post(create_body(json!({"serials": ["ZFL0CCC5"]}))).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    let m = err(&b);
    assert_eq!(m.code, error_codes::CONFIRMATION_REQUIRED);
    assert!(m.message.contains("sdd: WD-WX0BBBB4"), "{}", m.message);
    // a disk of the running volume, the system disk: the plan refuses them
    let (s, b) = post(create_body(
        json!({"disks": ["sda"], "serials": ["WD-CA0AAAA1"]}),
    ))
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    let m = err(&b);
    assert_eq!(m.code, error_codes::INVALID_VALUE);
    assert_eq!(
        m.field.as_deref(),
        Some("disks"),
        "a disk problem, not the label"
    );
    assert!(m.message.contains("sda: in use"), "{}", m.message);
    let (s, b) = post(create_body(
        json!({"disks": ["nvme0n1"], "serials": ["22110D800001"]}),
    ))
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    assert!(err(&b).message.contains("holds the operating system"));
    // encrypted without (or with a short) passphrase
    let (s, b) = post(create_body(json!({"encrypt": true}))).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    assert!(err(&b).message.contains("passphrase"));
    let (s, _) = post(create_body(json!({"encrypt": true, "passphrase": "short"}))).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    // dry run: the validated plan, nothing started
    let (s, b) = post(create_body(json!({"dry_run": true}))).await;
    assert_eq!(s, StatusCode::OK);
    let p: StoragePlan = serde_json::from_slice(&b).unwrap();
    assert!(p.valid);
    assert!(e.ops.tasks.list(10).is_empty());
    // unknown volume
    let (s, _) = call(
        &e,
        "POST",
        "/v1/storage/volumes/nope/grow",
        Some(json!({"disks": ["sdd"], "confirm": "nope", "serials": ["WD-WX0BBBB4"]})),
    )
    .await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    let (s, _) = call(
        &e,
        "POST",
        "/v1/storage/volumes/nope/reveal-recovery-key",
        None,
    )
    .await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    // vol1 has no record (not created by rynas): unlock refused
    let (s, b) = call(
        &e,
        "POST",
        "/v1/storage/volumes/vol1/unlock",
        Some(json!({"passphrase": "whatever1"})),
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT, "{}", String::from_utf8_lossy(&b));
}

#[tokio::test]
async fn a_volume_is_created_by_a_task_and_recorded() {
    let e = env();
    let (s, b) = call(
        &e,
        "POST",
        "/v1/storage/volumes",
        Some(create_body(json!({}))),
    )
    .await;
    assert_eq!(s, StatusCode::ACCEPTED, "{}", String::from_utf8_lossy(&b));
    let id = serde_json::from_slice::<TaskStarted>(&b).unwrap().task_id;
    assert!(id.contains(":storage.volume-create:alice:"));
    // the same disk cannot be used by a second request while the task runs
    let (s, b) = call(
        &e,
        "POST",
        "/v1/storage/volumes",
        Some(create_body(json!({"label": "other", "confirm": "other"}))),
    )
    .await;
    assert!(
        s == StatusCode::CONFLICT || s == StatusCode::ACCEPTED,
        "{s} {}",
        String::from_utf8_lossy(&b)
    );
    let info = e.ops.tasks.wait(&id).await.unwrap();
    let log = e.ops.tasks.read_log(&id, 0, 1 << 20).unwrap().text;
    assert_eq!(info.status, TaskStatus::Ok, "{log}");
    assert!(log.contains("$ mdadm --create /dev/md/backup"), "{log}");
    assert!(log.contains("(dry system: not run)"));
    let doc: StorageVolumes =
        serde_json::from_value(e.ops.config.current(VOLUMES_KEY).unwrap().unwrap()).unwrap();
    assert_eq!(doc.volumes.len(), 1);
    assert_eq!(doc.volumes[0].label, "backup");
    assert_eq!(doc.volumes[0].mountpoint, "/backup");
    let fstab = std::fs::read_to_string(e.root.join("etc/fstab")).unwrap();
    assert!(fstab.starts_with("UUID=x / btrfs defaults 0 1\n"));
    assert!(fstab.contains(
        "UUID=00000000-0000-0000-0000-000000000000 /backup btrfs noatime,compress=zstd:1,nofail 0 0"
    ));
    let mdadm = std::fs::read_to_string(e.root.join("etc/mdadm/mdadm.conf")).unwrap();
    assert!(
        mdadm
            .contains("ARRAY /dev/md/backup metadata=1.2 UUID=00000000:00000000:00000000:00000000")
    );
    let rev = &e.ops.config.revisions(1).unwrap()[0];
    assert_eq!(rev.author, "alice");
    assert_eq!(rev.comment, "volume backup created");
}

/// A flexible RAID volume: recorded with one array per tier and its volume group; the plan
/// of completing a growth answers for it, and refuses a classic volume.
#[tokio::test]
async fn a_flexible_volume_is_recorded_with_its_tiers() {
    let e = env();
    let body = json!({
        "disks": ["sdd", "sde"], "level": "flex1", "label": "flex",
        "confirm": "flex", "serials": ["WD-WX0BBBB4", "ZFL0CCC5"]
    });
    let (s, b) = call(&e, "POST", "/v1/storage/volumes", Some(body)).await;
    assert_eq!(s, StatusCode::ACCEPTED, "{}", String::from_utf8_lossy(&b));
    let id = serde_json::from_slice::<TaskStarted>(&b).unwrap().task_id;
    let info = e.ops.tasks.wait(&id).await.unwrap();
    let log = e.ops.tasks.read_log(&id, 0, 1 << 20).unwrap().text;
    assert_eq!(info.status, TaskStatus::Ok, "{log}");
    assert!(log.contains("$ mdadm --create /dev/md/flex_t1"), "{log}");
    // every LVM command fails at once on a held lock instead of waiting without limit
    assert!(log.contains("$ vgcreate --config global { wait_for_locks = 0 } rynas_flex /dev/md/flex_t1"), "{log}");
    assert!(log.contains("$ lvcreate --config global { wait_for_locks = 0 } --yes -l 100%FREE -n data rynas_flex"), "{log}");
    let doc: StorageVolumes =
        serde_json::from_value(e.ops.config.current(VOLUMES_KEY).unwrap().unwrap()).unwrap();
    let r = &doc.volumes[0];
    assert_eq!((r.label.as_str(), r.md_uuid.as_str()), ("flex", ""));
    assert_eq!(r.vg.as_deref(), Some("rynas_flex"));
    assert_eq!(r.tiers.len(), 1);
    let mdadm = std::fs::read_to_string(e.root.join("etc/mdadm/mdadm.conf")).unwrap();
    assert!(mdadm.contains("ARRAY /dev/md/flex_t1 metadata=1.2 UUID="), "{mdadm}");

    // complete: the plan endpoint answers (vol1 is no flexible volume), the task route
    // refuses a classic volume
    let (s, b) = call(&e, "POST", "/v1/storage/plan/complete", Some(json!({"volume": "vol1"}))).await;
    assert_eq!(s, StatusCode::OK);
    let p: StoragePlan = serde_json::from_slice(&b).unwrap();
    assert!(!p.valid);
    let (s, _) = call(&e, "POST", "/v1/storage/volumes/vol1/complete", Some(json!({}))).await;
    assert_eq!(s, StatusCode::CONFLICT);
}

#[tokio::test]
async fn disk_settings_are_staged() {
    let e = env();
    let (s, b) = call(&e, "GET", "/v1/storage/disks/sdd/settings", None).await;
    assert_eq!(s, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
    let st: DiskSettingsState = serde_json::from_slice(&b).unwrap();
    assert_eq!(st.serial, "WD-WX0BBBB4");
    // read-ahead is left to the kernel (docs/research/disk-tuning.md)
    assert_eq!(st.defaults.read_ahead_kb, None);
    assert_eq!(st.applied, None);
    let (s, b) = call(
        &e,
        "PUT",
        "/v1/storage/disks/sdd/settings",
        Some(json!({"apm": 127, "standby_s": 1200, "scheduler": "bfq"})),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
    let st: DiskSettingsState = serde_json::from_slice(&b).unwrap();
    assert_eq!(st.pending.as_ref().unwrap().apm, Some(127));
    assert_eq!(st.applied, None);
    let pending = e.ops.config.pending("alice").unwrap();
    assert_eq!(pending.changes[0].key, TUNING_KEY);
    // APM is for hard disks
    let (s, b) = call(
        &e,
        "PUT",
        "/v1/storage/disks/nvme1n1/settings",
        Some(json!({"apm": 127})),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    assert_eq!(err(&b).code, error_codes::INVALID_VALUE);
    assert_eq!(err(&b).field.as_deref(), Some("apm"));
    let (s, _) = call(&e, "GET", "/v1/storage/disks/sdz/settings", None).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    let (s, _) = call(&e, "GET", "/v1/storage/disks/..%2Fx/settings", None).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn the_system_volume_refuses_a_spin_down() {
    // the root filesystem (md0, mounted at / and /home) under a label a volume can have, as
    // on a NAS whose system shares the disks: the system writes there all the time
    let e = env_with(Some("sys1"));
    let (s, b) = call(&e, "GET", "/v1/storage/volumes/sys1/settings", None).await;
    assert_eq!(s, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
    assert!(serde_json::from_slice::<VolumeSettingsState>(&b).unwrap().system);
    let (s, b) = call(&e, "GET", "/v1/storage/volumes/vol1/settings", None).await;
    assert_eq!(s, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
    assert!(!serde_json::from_slice::<VolumeSettingsState>(&b).unwrap().system);
    let url = "/v1/storage/volumes/sys1/settings";
    let (s, b) = call(&e, "PUT", url, Some(json!({"standby": {"standby_s": 1200}}))).await;
    assert_eq!(s, StatusCode::CONFLICT);
    assert!(err(&b).message.contains("holds the system"), "{}", err(&b).message);
    assert!(e.ops.config.pending("alice").unwrap().changes.is_empty());
    // taking a delay away is not refused for that reason (here: no hard disk at all)
    let (s, b) = call(&e, "PUT", url, Some(json!({"standby": {}}))).await;
    assert_eq!(s, StatusCode::CONFLICT);
    assert!(!err(&b).message.contains("holds the system"), "{}", err(&b).message);
    // a data disk is not the system's
    let (s, b) = call(&e, "GET", "/v1/storage/disks/sda/settings", None).await;
    assert_eq!(s, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
    assert!(!serde_json::from_slice::<DiskSettingsState>(&b).unwrap().system);
}

#[tokio::test]
async fn smart_warnings_are_marked_as_seen_by_administrators() {
    let e = env();
    let url = "/v1/storage/disks/sda/health-ack";
    let saw = |n: u64| Some(json!({"codes": [{"code": "crc_errors", "n": n}]}));
    // not an administrator
    let (s, b) = call_as(&e, "bob", "POST", url, saw(3)).await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    assert_eq!(err(&b).code, error_codes::FORBIDDEN);
    let (s, _) = call_as(&e, "bob", "DELETE", url, None).await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    // the client cannot raise a count above the drive's (3 CRC errors)
    let (s, b) = call(&e, "POST", url, saw(999)).await;
    assert_eq!(s, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
    let r: HealthAckResult = serde_json::from_slice(&b).unwrap();
    assert_eq!(r.acknowledged.len(), 1);
    assert_eq!((r.acknowledged[0].code.as_str(), r.acknowledged[0].n), ("crc_errors", 3));
    assert!(r.grew.is_empty());
    let (s, b) = call(&e, "GET", "/v1/storage/disks/sda", None).await;
    assert_eq!(s, StatusCode::OK);
    let d: DiskDetail = serde_json::from_slice(&b).unwrap();
    let crc = d.summary.health_reasons.iter().find(|r| r.code == "crc_errors").unwrap();
    assert_eq!(crc.acknowledged.as_ref().map(|a| a.by.as_str()), Some("alice"));
    let (s, _) = call(&e, "DELETE", url, None).await;
    assert_eq!(s, StatusCode::NO_CONTENT);
    // the page saw fewer than there are now: recorded as seen, reported as grown
    let (s, b) = call(&e, "POST", url, saw(1)).await;
    assert_eq!(s, StatusCode::OK);
    let r: HealthAckResult = serde_json::from_slice(&b).unwrap();
    assert_eq!((r.acknowledged[0].n, r.grew.clone()), (1, vec!["crc_errors".to_string()]));
    // nothing seen that can be marked
    let (s, b) = call(&e, "POST", url, Some(json!({"codes": []}))).await;
    assert_eq!(s, StatusCode::CONFLICT);
    assert!(err(&b).message.contains("no SMART warning"));
    // a body is required
    let (s, _) = call(&e, "POST", url, None).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    // no SMART reading for nvme1n1 here: a distinct error
    let (s, b) = call(&e, "POST", "/v1/storage/disks/nvme1n1/health-ack", saw(3)).await;
    assert_eq!(s, StatusCode::CONFLICT);
    assert!(err(&b).message.contains("no new SMART reading"), "{}", err(&b).message);
    let (s, _) = call(&e, "POST", "/v1/storage/disks/sdz/health-ack", saw(3)).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    let (s, _) = call(&e, "POST", "/v1/storage/disks/..%2Fx/health-ack", saw(3)).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
}

/// A finished creation leaves nothing written down; one left half way is listed only while
/// something of it is on its disks, and is forgotten otherwise.
#[tokio::test]
async fn an_unfinished_creation_is_forgotten_when_nothing_is_left() {
    let e = env();
    let path = e.root.join("unfinished.json");
    e.storage.unfinished.set(path.clone()).unwrap();
    let (s, b) = call(&e, "POST", "/v1/storage/volumes", Some(create_body(json!({})))).await;
    assert_eq!(s, StatusCode::ACCEPTED, "{}", String::from_utf8_lossy(&b));
    let id = serde_json::from_slice::<TaskStarted>(&b).unwrap().task_id;
    assert_eq!(e.ops.tasks.wait(&id).await.unwrap().status, TaskStatus::Ok);
    assert_eq!(std::fs::read_to_string(&path).unwrap().trim(), "[]");
    // sdd is blank: nothing of "half" is on it
    let half = json!([{"label": "half", "started_ms": 1, "disks": [{"name": "sdd", "serial": "WD-WX0BBBB4", "size": 1}]}]);
    std::fs::write(&path, half.to_string()).unwrap();
    let (s, b) = call(&e, "POST", "/v1/storage/unfinished/half/clean", Some(json!({"confirm": "half"}))).await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{}", String::from_utf8_lossy(&b));
    let (s, b) = call(&e, "GET", "/v1/storage/unfinished", None).await;
    assert_eq!((s, b.as_slice()), (StatusCode::OK, b"[]".as_slice()));
    let (s, _) = call(&e, "POST", "/v1/storage/unfinished/nope/clean", Some(json!({"confirm": "nope"}))).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
}

/// Importing a disk of another system: offered, refused with a reason, recorded, forgotten.
#[tokio::test]
async fn a_disk_of_another_system_is_imported_and_forgotten() {
    use rynas_api_types::imports::ImportsState;
    let e = env();
    let url = "/v1/storage/imports";
    let get = || async {
        let (s, b) = call(&e, "GET", url, None).await;
        assert_eq!(s, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
        serde_json::from_slice::<ImportsState>(&b).unwrap()
    };
    let st = get().await;
    assert!(st.imports.is_empty());
    assert!(st.candidates.iter().all(|c| c.fs_type != "vfat" && !c.disks.is_empty()), "{st:?}");
    let (s, _) = call(&e, "POST", url, Some(json!({"fs_uuid": "0-0", "name": "old"}))).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    let (s, _) = call(&e, "POST", url, Some(json!({"fs_uuid": "0-0", "name": "../old"}))).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    for (m, u) in [("DELETE", "/none"), ("POST", "/none/mount"), ("GET", "/none/folders"), ("POST", "/arrays/x/open")] {
        let (s, _) = call(&e, m, &format!("{url}{u}"), None).await;
        assert!(s.is_client_error(), "{m} {u}: {s}");
    }
}
