//! The storage write side of the internal API: storage plans executed as tasks, LUKS
//! unlock/lock, subvolumes, per-disk and per-volume settings (see
//! `rynas_api_types::storage` for the routes and `rynas_storage::exec` for the execution).
//!
//! Every destructive request is checked here first, so the interface gets a plain error at
//! once: a valid plan on a fresh inventory, the typed confirmation (volume label and the
//! serials of the disks to erase), the kernel's word that the disks are free
//! (`open(O_EXCL)`), and no other running operation on the same disks or volume. The task
//! checks again with a fresh inventory before the first step. Secrets (passphrase, recovery
//! key) never reach a log: they travel on standard input, and the recovery key of a new
//! volume is kept in memory for one hour and handed out once.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::rejection::JsonRejection;
use axum::extract::{Path as UrlPath, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use axum::{Json, Router};
use rynas_api_types::storage::{
    ArrayTuning, BtrfsFilesystem, CompletePlanRequest, DiskOverride, DiskSettings, DiskSettingsState, DiskSummary, FlexChange,
    GrowPlanRequest, HealthAckRequest, HealthAckResult, MdArray, RecoveryKey, ReplacePlanRequest, ScrubAction, ScrubPlanRequest,
    StoragePlan, StorageTuning, StorageVolumes, SubvolumeCreateRequest, SubvolumeInfo, UnfinishedCleanRequest, UnfinishedVolume,
    SubvolumeSettings, UnlockRequest, VolumeCompleteRequest, VolumeCreateRequest, VolumeGrowRequest, VolumeRecord,
    VolumeReplaceRequest, VolumeScrubRequest, VolumeSettings, VolumeSettingsState, DiskKind, StandbyBlockers,
};
use rynas_api_types::{SharesConfig, TaskStarted, error_codes};
use rynas_config::Config;
use rynas_storage::domain::{
    TUNING_KEY, VOLUMES_KEY, effective, parse_tuning, parse_volumes, propose_stripe_cache,
    type_defaults, valid_serial,
};
use rynas_storage::exec::{
    self, LuksVolume, Machine, Output, RunOpts, Secrets, VolumeChange, check_confirmation,
    claim_targets,
};
use rynas_storage::unfinished::{self, Unfinished};
use rynas_storage::{Inventory, Storage, plan, subvol};
use rynas_tasks::{Cmd, TaskCtx, now_ms};
use serde::Deserialize;

use crate::ops::{Error, Ops, Res, user};

pub mod btrfs;
pub mod imports;

/// How long the recovery key of a new volume waits to be revealed.
const RECOVERY_KEY_TTL_MS: u64 = 3600 * 1000;
/// Recovery keys kept at once (one per volume created in the last hour).
const MAX_RECOVERY_KEYS: usize = 16;
/// Largest LUKS2 header backup served (16 MiB metadata area + keyslots).
const MAX_HEADER: u64 = 64 << 20;
/// Longest wait for a running inventory refresh.
const STORAGE_WAIT: Duration = Duration::from_secs(85);

/// What the storage write endpoints work on.
pub struct StorageOps {
    pub ops: Arc<Ops>,
    pub storage: Arc<Storage>,
    /// Shared with the read side: one inventory refresh at a time.
    pub storage_lock: Arc<tokio::sync::Mutex<()>>,
    /// `--dry-system`: commands are logged, not run.
    pub dry: bool,
    /// label → (expiry ms, recovery key). Capped at [`MAX_RECOVERY_KEYS`], expired entries
    /// dropped on every access.
    recovery: Mutex<HashMap<String, (u64, String)>>,
    /// Disks and volumes an operation is working on (`disk:sdb`, `volume:vol1`,
    /// `scrub:vol1`); bounded by the number of running tasks.
    reserved: Mutex<HashSet<String>>,
    /// label → id of its running scrub task.
    scrubs: Mutex<HashMap<String, String>>,
    /// The file of the btrfs degraded mounts done
    /// ([`rynas_storage::btrfs_repair::Guard`]); unset in tests and dry runs.
    pub btrfs_guard: std::sync::OnceLock<std::path::PathBuf>,
    /// The file of the volume creations under way ([`rynas_storage::unfinished`]); unset in
    /// tests.
    pub unfinished: std::sync::OnceLock<std::path::PathBuf>,
    /// One change of that file at a time.
    unfinished_lock: Mutex<()>,
}

impl StorageOps {
    pub fn new(
        ops: Arc<Ops>,
        storage: Arc<Storage>,
        storage_lock: Arc<tokio::sync::Mutex<()>>,
        dry: bool,
    ) -> Self {
        Self {
            ops,
            storage,
            storage_lock,
            dry,
            recovery: Mutex::default(),
            reserved: Mutex::default(),
            scrubs: Mutex::default(),
            btrfs_guard: std::sync::OnceLock::new(),
            unfinished: std::sync::OnceLock::new(),
            unfinished_lock: Mutex::default(),
        }
    }

    fn config(&self) -> &Arc<Config> {
        &self.ops.config
    }

    /// The inventory: cached (5 s) unless `fresh`, one refresh at a time.
    async fn inventory(&self, fresh: bool) -> Res<Arc<Inventory>> {
        if !fresh && let Some(i) = self.storage.cached_inventory() {
            return Ok(i);
        }
        let _guard = tokio::time::timeout(STORAGE_WAIT, self.storage_lock.lock())
            .await
            .map_err(|_| {
                Error::new(
                    StatusCode::GATEWAY_TIMEOUT,
                    error_codes::TIMEOUT,
                    "the storage inventory is still being read".into(),
                )
            })?;
        if !fresh && let Some(i) = self.storage.cached_inventory() {
            return Ok(i);
        }
        let s = self.storage.clone();
        tokio::task::spawn_blocking(move || {
            if fresh {
                s.invalidate();
            }
            s.refresh_inventory()
        })
        .await
        .map_err(Error::internal)?
        .map_err(Error::from)
    }

    fn reserve(self: &Arc<Self>, keys: Vec<String>) -> Res<Reservation> {
        let mut r = self.reserved.lock().unwrap();
        if let Some(k) = keys.iter().find(|k| r.contains(*k)) {
            return Err(Error::new(
                StatusCode::CONFLICT,
                error_codes::BUSY,
                format!(
                    "another storage operation is working on {}",
                    k.split_once(':').map(|(_, v)| v).unwrap_or(k)
                ),
            ));
        }
        r.extend(keys.iter().cloned());
        Ok(Reservation {
            ops: self.clone(),
            keys,
        })
    }

    /// Whether a storage operation works on a disk or a volume now (a quick look before the
    /// degraded start reads the inventory; [`StorageOps::reserve_for_recovery`] decides).
    pub fn storage_busy(&self) -> bool {
        let r = self.reserved.lock().unwrap();
        r.iter().any(|k| k.starts_with("disk:") || k.starts_with("volume:"))
    }

    /// Whether a storage operation works on volume `label` now.
    pub(crate) fn working_on(&self, label: &str) -> bool {
        self.reserved.lock().unwrap().contains(&format!("volume:{label}"))
    }

    /// The reservation the start of degraded volume `label` holds while it runs, taken in one
    /// step with the check: `None` while an operation works on any disk (it may stop or
    /// assemble arrays) or on that volume ([`recovery_blocked`]). Operations started
    /// meanwhile are refused as busy, as for any other operation on the volume.
    pub fn reserve_for_recovery(self: &Arc<Self>, label: &str) -> Option<Reservation> {
        let key = format!("volume:{label}");
        let mut r = self.reserved.lock().unwrap();
        if recovery_blocked(&r, label) {
            return None;
        }
        r.insert(key.clone());
        Some(Reservation {
            ops: self.clone(),
            keys: vec![key],
        })
    }

    fn keep_recovery_key(&self, label: &str, key: String) {
        let now = now_ms();
        let mut r = self.recovery.lock().unwrap();
        r.retain(|_, (exp, _)| *exp > now);
        if r.len() >= MAX_RECOVERY_KEYS
            && let Some(oldest) = r
                .iter()
                .min_by_key(|(_, (e, _))| *e)
                .map(|(k, _)| k.clone())
        {
            r.remove(&oldest);
        }
        r.insert(label.to_string(), (now + RECOVERY_KEY_TTL_MS, key));
    }

    fn take_recovery_key(&self, label: &str) -> Option<String> {
        let now = now_ms();
        let mut r = self.recovery.lock().unwrap();
        r.retain(|_, (exp, _)| *exp > now);
        r.remove(label).map(|(_, k)| k)
    }

    /// Changes the list of the creations under way; written only when it changed.
    fn change_unfinished(&self, f: impl FnOnce(&mut Vec<Unfinished>)) -> std::io::Result<Vec<Unfinished>> {
        let Some(path) = self.unfinished.get() else { return Ok(Vec::new()) };
        let _one = self.unfinished_lock.lock().unwrap();
        let old = unfinished::load(path);
        let mut new = old.clone();
        f(&mut new);
        if new != old {
            unfinished::save(path, &new)?;
        }
        Ok(new)
    }

    fn volumes_doc(&self) -> Result<StorageVolumes, String> {
        let v = self
            .config()
            .current(VOLUMES_KEY)
            .map_err(|e| e.to_string())?;
        parse_volumes(v.as_ref())
    }
}

/// A reservation in `reserved` keeps the degraded start of volume `label` away: one on any
/// disk (an operation that creates, grows or replaces may stop or assemble arrays) or on the
/// volume itself.
pub(crate) fn recovery_blocked(reserved: &HashSet<String>, label: &str) -> bool {
    reserved
        .iter()
        .any(|k| k.starts_with("disk:") || k.strip_prefix("volume:") == Some(label))
}

/// Released when the task that holds it ends.
pub struct Reservation {
    ops: Arc<StorageOps>,
    keys: Vec<String>,
}

impl Drop for Reservation {
    fn drop(&mut self) {
        let mut r = self.ops.reserved.lock().unwrap();
        for k in &self.keys {
            r.remove(k);
        }
    }
}

// ------------------------------------------------------------------------------- machine

/// [`Machine`] of a rynasd task: commands through [`Cmd`] (argv only, own process group,
/// timeout, killed on cancel), the task log and progress, the configuration store.
struct TaskMachine {
    ctx: TaskCtx,
    ops: Arc<StorageOps>,
    user: String,
}

/// Plausible outputs for `--dry-system`, where nothing runs.
fn dry_output(argv: &[String]) -> Output {
    let line = argv.join(" ");
    let stdout = if line.starts_with("mdadm --detail --export") {
        "MD_UUID=00000000:00000000:00000000:00000000\n".to_string()
    } else if line.starts_with("blkid") || line.starts_with("cryptsetup luksUUID") {
        "00000000-0000-0000-0000-000000000000\n".to_string()
    } else if line.starts_with("systemd-cryptenroll") {
        format!("{}\n", ["cccccccc"; 8].join("-"))
    } else {
        String::new()
    };
    Output {
        stdout,
        stderr: String::new(),
    }
}

impl Machine for TaskMachine {
    fn log(&self, line: &str) {
        self.ctx.log(line);
    }

    fn progress(&self, pct: u8) {
        self.ctx.progress(pct);
    }

    fn is_cancelled(&self) -> bool {
        self.ctx.is_cancelled()
    }

    fn run(
        &self,
        argv: Vec<String>,
        opts: RunOpts,
    ) -> impl std::future::Future<Output = Result<Output, String>> + Send {
        let ctx = self.ctx.clone();
        let dry = self.ops.dry;
        // a LUKS key derivation runs outside rynasd's cgroup (rynas_tasks::crypt_cmd)
        let systemd = !dry && self.systemd();
        async move {
            let mut cmd = rynas_tasks::crypt_cmd(&argv, opts.timeout, systemd);
            let unit = rynas_tasks::transient_unit(&cmd, rynas_tasks::CRYPT_UNIT);
            if let Some(s) = opts.stdin {
                cmd = cmd.stdin(s);
            }
            if !opts.silent {
                ctx.log(&format!(
                    "$ {}{}",
                    cmd.display(),
                    if opts.quiet {
                        "  (output not logged)"
                    } else {
                        ""
                    }
                ));
            }
            if dry {
                if !opts.silent {
                    ctx.log("(dry system: not run)");
                }
                return Ok(dry_output(&argv));
            }
            let token = ctx.token().clone();
            let sink = |l: &str| ctx.log(l);
            let r = cmd
                .run_checked(
                    opts.cancellable.then_some(&token),
                    if opts.quiet || opts.silent { None } else { Some(&sink) },
                )
                .await;
            if let Some(unit) = unit.filter(|_| r.is_err() && token.is_cancelled()) {
                // the client was killed, the unit is not: an undo must not race a luksFormat
                let stop = Cmd::new("systemctl")
                    .args(["stop", "--"])
                    .arg(&unit)
                    .env_clear()
                    .timeout(Duration::from_secs(60))
                    .run(None, None)
                    .await;
                if let Err(e) = stop {
                    ctx.log(&format!("stopping {unit}: {e}"));
                }
            }
            r.map(|o| Output {
                stdout: o.stdout,
                stderr: o.stderr,
            })
            .map_err(|e| e.to_string())
        }
    }

    fn write_file(&self, path: &str, value: &str) -> Result<(), String> {
        self.ctx.log(&format!("echo {value} > {path}"));
        if self.ops.dry {
            return Ok(());
        }
        std::fs::write(path, value).map_err(|e| format!("{path}: {e}"))
    }

    fn read_file(&self, path: &str) -> Option<String> {
        std::fs::read_to_string(path).ok()
    }

    fn exists(&self, path: &str) -> bool {
        Path::new(path).exists()
    }

    fn remove_file(&self, path: &str) {
        if !self.ops.dry {
            let _ = std::fs::remove_file(path);
        }
    }

    fn claim_free(&self, dev: &str) -> Result<(), String> {
        if self.ops.dry {
            return Ok(());
        }
        rynas_storage::host::claim_free(dev)
    }

    fn sleep(&self, d: Duration) -> impl std::future::Future<Output = ()> + Send {
        let token = self.ctx.token().clone();
        async move {
            tokio::select! {
                _ = tokio::time::sleep(d) => {}
                _ = token.cancelled() => {}
            }
        }
    }

    fn pause(&self, d: Duration) -> impl std::future::Future<Output = ()> + Send {
        tokio::time::sleep(d)
    }

    fn systemd(&self) -> bool {
        Path::new("/run/systemd/system").exists()
    }

    fn commit(
        &self,
        change: VolumeChange,
    ) -> impl std::future::Future<Output = Result<(), String>> + Send {
        let ops = self.ops.clone();
        let ctx = self.ctx.clone();
        let user = self.user.clone();
        async move {
            tokio::task::spawn_blocking(move || {
                let mut doc = ops.volumes_doc()?;
                let comment = match &change {
                    VolumeChange::Add(r) => {
                        doc.volumes.retain(|v| v.label != r.label);
                        doc.volumes.push(r.clone());
                        format!("volume {} created", r.label)
                    }
                    VolumeChange::Remove(l) => {
                        doc.volumes.retain(|v| &v.label != l);
                        format!("volume {l} removed (rollback)")
                    }
                    VolumeChange::Update(r) => {
                        if !doc.volumes.iter().any(|v| v.label == r.label) {
                            return Err(format!("volume {} is not recorded", r.label));
                        }
                        doc.volumes.retain(|v| v.label != r.label);
                        doc.volumes.push(r.clone());
                        format!("volume {} updated (tiers {})", r.label, r.tiers.len())
                    }
                };
                let volumes = doc.volumes.clone();
                let v = serde_json::to_value(doc).map_err(|e| e.to_string())?;
                ops.config()
                    .apply_value(&user, VOLUMES_KEY, Some(v), &comment, &|l| ctx.log(l))
                    .map(|rev| {
                        // the flexible RAID detection checks its tiers against the records
                        ops.storage.set_records(volumes);
                        ctx.log(&format!("configuration revision {rev}"))
                    })
                    .map_err(|e| e.to_string())
            })
            .await
            .map_err(|e| e.to_string())?
        }
    }
}

// ------------------------------------------------------------------------------- helpers

type StoState = Option<Arc<StorageOps>>;

fn sto(st: &StoState) -> Res<Arc<StorageOps>> {
    st.clone().ok_or_else(|| {
        Error::new(
            StatusCode::SERVICE_UNAVAILABLE,
            error_codes::BACKEND_UNAVAILABLE,
            "the storage write side is not enabled in this rynasd".into(),
        )
    })
}

fn bad(code: &'static str, msg: impl Into<String>) -> Error {
    Error::new(StatusCode::BAD_REQUEST, code, msg.into())
}

fn conflict(msg: impl Into<String>) -> Error {
    Error::new(StatusCode::CONFLICT, error_codes::CONFLICT, msg.into())
}

fn json_body<T>(b: Result<Json<T>, JsonRejection>) -> Res<T> {
    b.map(|Json(v)| v).map_err(Error::from)
}

fn started(id: String) -> Response {
    (StatusCode::ACCEPTED, Json(TaskStarted { task_id: id })).into_response()
}

/// 400 `invalid_value` with the plan's errors; `field` is the request field of the first
/// issue (the UI also gets every issue with a dry run or the plan endpoint).
fn invalid_plan(p: &StoragePlan) -> Error {
    let e = bad(error_codes::INVALID_VALUE, p.errors.join("; "));
    match p.issues.first().and_then(|i| i.field.clone()) {
        Some(f) => e.field(f),
        None => e,
    }
}

fn check_passphrase(p: &str) -> Res<()> {
    if p.chars().count() < exec::MIN_PASSPHRASE || p.len() > 512 || p.chars().any(char::is_control)
    {
        return Err(Error::invalid(
            "passphrase",
            format!(
                "the passphrase needs {}-512 characters, without control characters",
                exec::MIN_PASSPHRASE
            ),
        ));
    }
    Ok(())
}

/// Kernel claims of the disks, at request time (the task checks again).
fn check_free_now(s: &StorageOps, inv: &Inventory, disks: &[String]) -> Res<()> {
    if s.dry {
        return Ok(());
    }
    for d in disks {
        for dev in claim_targets(inv, d) {
            rynas_storage::host::claim_free(&dev).map_err(conflict)?;
        }
    }
    Ok(())
}

fn disks_of<'a>(inv: &'a Inventory, names: &[String]) -> Res<Vec<&'a DiskSummary>> {
    names
        .iter()
        .map(|n| {
            inv.disks
                .iter()
                .find(|d| &d.name == n)
                .ok_or_else(|| Error::not_found(format!("disk {n}")))
        })
        .collect()
}

fn confirm(label: &str, confirm: &str, disks: &[&DiskSummary], serials: &[String]) -> Res<()> {
    check_confirmation(label, confirm, disks, serials)
        .map_err(|e| bad(error_codes::CONFIRMATION_REQUIRED, e))
}

/// A volume by label: its filesystem, the md array below and the LUKS mapping between.
struct VolumeRef {
    label: String,
    md: Option<MdArray>,
    fs: Option<BtrfsFilesystem>,
    /// Open mapping (kernel name of the dm device's mapper name).
    mapper: Option<String>,
    /// The md array (or the logical volume of a flexible RAID) holds a LUKS container (open
    /// or not).
    luks: bool,
    record: Option<VolumeRecord>,
    /// A flexible RAID: md tiers joined by the volume group `rynas_<label>`.
    flex: bool,
}

impl VolumeRef {
    fn mountpoint(&self) -> String {
        self.record
            .as_ref()
            .map(|r| r.mountpoint.clone())
            .or_else(|| self.fs.as_ref().and_then(|f| f.mountpoint.clone()))
            .unwrap_or_else(|| format!("/{}", self.label))
    }

    fn mounted(&self) -> Option<&BtrfsFilesystem> {
        self.fs.as_ref().filter(|f| f.mountpoint.is_some())
    }

    /// The filesystem holds the running system (one of its subvolumes is mounted at `/`).
    fn holds_system(&self) -> bool {
        self.fs.as_ref().is_some_and(|f| f.mountpoints.iter().any(|m| m == "/"))
    }
}

fn resolve(inv: &Inventory, doc: &StorageVolumes, label: &str) -> Res<VolumeRef> {
    if !plan::valid_label(label) {
        return Err(Error::bad_request("invalid volume name"));
    }
    let record = doc.volumes.iter().find(|v| v.label == label).cloned();
    let fs = inv
        .filesystems
        .iter()
        .find(|f| {
            f.label.as_deref() == Some(label)
                || record.as_ref().is_some_and(|r| r.fs_uuid == f.uuid)
        })
        .cloned();
    let md = inv
        .arrays
        .iter()
        .find(|a| {
            a.md_name
                .as_deref()
                .is_some_and(|n| n == label || n.ends_with(&format!(":{label}")))
                || record
                    .as_ref()
                    .is_some_and(|r| a.uuid.as_deref() == Some(r.md_uuid.as_str()))
        })
        .cloned();
    let layout = inv
        .flex
        .iter()
        .find(|l| l.vg == rynas_storage::flex::plan::vg_name(label));
    // the device under LUKS: the md array, or the logical volume of a flexible RAID
    let base = md.as_ref().map(|a| a.name.clone()).or_else(|| layout.map(|l| l.lv_device.clone()));
    let (mapper, luks) = match &base {
        Some(name) => {
            let above = inv.graph.above(name);
            let mapper = above
                .iter()
                .find(|d| d.kind == "crypt")
                .map(|d| d.name.clone());
            let luks = inv
                .graph
                .get(name)
                .is_some_and(|d| d.fstype.as_deref() == Some("crypto_LUKS"));
            (mapper, luks)
        }
        None => (None, false),
    };
    let flex = layout.is_some() || record.as_ref().is_some_and(|r| r.level.is_flexible());
    if fs.is_none() && md.is_none() && record.is_none() && layout.is_none() {
        return Err(Error::not_found(format!("volume {label}")));
    }
    Ok(VolumeRef {
        label: label.to_string(),
        md,
        fs,
        mapper,
        luks: luks || record.as_ref().is_some_and(|r| r.luks_uuid.is_some()),
        record,
        flex,
    })
}

async fn volume(s: &StorageOps, label: &str, fresh: bool) -> Res<(Arc<Inventory>, VolumeRef)> {
    let inv = s.inventory(fresh).await?;
    let doc = s.volumes_doc().map_err(Error::internal)?;
    let v = resolve(&inv, &doc, label)?;
    Ok((inv, v))
}

/// Spawns a storage task: the job gets a [`TaskMachine`]; the reservation is released and
/// the inventory forgotten when it ends.
fn spawn<F, Fut>(
    s: &Arc<StorageOps>,
    kind: &str,
    user: &str,
    reservation: Reservation,
    job: F,
) -> Res<String>
where
    F: FnOnce(TaskMachine) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = Result<(), String>> + Send + 'static,
{
    let ops = s.clone();
    let u = user.to_string();
    let id = s.ops.tasks.spawn(kind, user, move |ctx| async move {
        let _held = reservation;
        let storage = ops.storage.clone();
        let m = TaskMachine { ctx, ops, user: u };
        let r = job(m).await;
        storage.invalidate();
        r
    })?;
    Ok(id)
}

// ------------------------------------------------------------------------------- router

pub fn router(st: StoState) -> Router {
    Router::new()
        .route("/v1/storage/volumes", post(volume_create))
        .route("/v1/storage/volumes/{name}/grow", post(volume_grow))
        .route("/v1/storage/volumes/{name}/replace", post(volume_replace))
        .route("/v1/storage/volumes/{name}/complete", post(volume_complete))
        .route("/v1/storage/volumes/{name}/scrub", post(volume_scrub))
        .route("/v1/storage/volumes/{name}/unlock", post(volume_unlock))
        .route("/v1/storage/volumes/{name}/lock", post(volume_lock))
        .route(
            "/v1/storage/volumes/{name}/reveal-recovery-key",
            post(reveal_recovery_key),
        )
        .route("/v1/storage/volumes/{name}/new-recovery-key", post(new_recovery_key))
        .route("/v1/storage/unfinished", get(unfinished_list))
        .route("/v1/storage/unfinished/{name}/clean", post(unfinished_clean))
        .route(
            "/v1/storage/volumes/{name}/luks-header",
            get(header_get).delete(header_delete),
        )
        .route(
            "/v1/storage/volumes/{name}/settings",
            get(volume_settings_get).put(volume_settings_put),
        )
        .route(
            "/v1/storage/volumes/{name}/subvolumes",
            get(subvolumes_list).post(subvolume_create),
        )
        .route(
            "/v1/storage/volumes/{name}/subvolumes/{sub}",
            put(subvolume_put).delete(subvolume_delete),
        )
        .route(
            "/v1/storage/disks/{name}/settings",
            get(disk_settings_get).put(disk_settings_put),
        )
        .route(
            "/v1/storage/disks/{name}/health-ack",
            post(health_ack_post).delete(health_ack_delete),
        )
        .merge(btrfs::router())
        .merge(imports::router())
        .with_state(st)
}

// ------------------------------------------------------------------------------- SMART acks

/// Where the SMART acknowledgements live (`rynas_storage::health_ack`): runtime state of
/// rynasd, not configuration (nothing on the system is rendered from them).
pub fn health_acks_file(state_dir: &Path) -> std::path::PathBuf {
    state_dir.join("storage").join("health-acks.json")
}

fn check_disk_name(name: &str) -> Res<()> {
    if name.is_empty()
        || name.len() > 32
        || !name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
    {
        return Err(Error::bad_request("invalid disk name"));
    }
    Ok(())
}

/// The storage lock, as the inventory refresh takes it: an acknowledgement must not race a
/// refresh that would cache the verdict from before it.
async fn storage_guard(s: &StorageOps) -> Res<tokio::sync::MutexGuard<'_, ()>> {
    tokio::time::timeout(STORAGE_WAIT, s.storage_lock.lock())
        .await
        .map_err(|_| {
            Error::new(
                StatusCode::GATEWAY_TIMEOUT,
                error_codes::TIMEOUT,
                "the storage inventory is still being read".into(),
            )
        })
}

/// Largest number of codes in one acknowledgement (there are six acknowledgeable ones).
const MAX_ACK_CODES: usize = 32;

/// `POST /v1/storage/disks/{name}/health-ack`: marks as seen the acknowledgeable SMART
/// reasons the administrator saw ([`HealthAckRequest`]); rynasd reads SMART again and
/// records per code the lower of the seen and the current count. Administrators only; 409
/// when nothing seen can be acknowledged now, or SMART cannot be read now (standby,
/// smartctl failed), or the serial is shared by several disks.
async fn health_ack_post(
    State(st): State<StoState>,
    h: HeaderMap,
    UrlPath(name): UrlPath<String>,
    body: Result<Json<HealthAckRequest>, JsonRejection>,
) -> Res<Json<HealthAckResult>> {
    let (s, who) = (sto(&st)?, user(&h)?);
    s.ops.admins.require_admin(&who, "SMART acknowledgements")?;
    check_disk_name(&name)?;
    let req = json_body(body)?;
    if req.codes.len() > MAX_ACK_CODES {
        return Err(Error::invalid("codes", "too many codes"));
    }
    let storage = s.storage.clone();
    let _guard = storage_guard(&s).await?;
    let r = tokio::task::spawn_blocking(move || storage.acknowledge_health(&name, &who, &req.codes))
        .await
        .map_err(Error::internal)??;
    if r.acknowledged.is_empty() {
        return Err(conflict(format!(
            "{}: no SMART warning that can be marked as seen",
            r.disk
        )));
    }
    tracing::info!(
        disk = %r.disk,
        serial = %r.serial,
        codes = ?r.acknowledged.iter().map(|c| format!("{}={}", c.code, c.n)).collect::<Vec<_>>(),
        grew = ?r.grew,
        "SMART warnings marked as seen"
    );
    Ok(Json(r))
}

/// `DELETE /v1/storage/disks/{name}/health-ack`: the disk's SMART warnings count again.
/// Administrators only; 204 also when there was nothing to forget.
async fn health_ack_delete(
    State(st): State<StoState>,
    h: HeaderMap,
    UrlPath(name): UrlPath<String>,
) -> Res<StatusCode> {
    let (s, who) = (sto(&st)?, user(&h)?);
    s.ops.admins.require_admin(&who, "SMART acknowledgements")?;
    check_disk_name(&name)?;
    let storage = s.storage.clone();
    let n = name.clone();
    let _guard = storage_guard(&s).await?;
    let cleared = tokio::task::spawn_blocking(move || storage.clear_health_acks(&n))
        .await
        .map_err(Error::internal)??;
    if cleared {
        tracing::info!(disk = %name, by = %who, "SMART acknowledgements removed");
    }
    Ok(StatusCode::NO_CONTENT)
}

// ------------------------------------------------------------------------------- volumes

async fn volume_create(
    State(st): State<StoState>,
    h: HeaderMap,
    body: Result<Json<VolumeCreateRequest>, JsonRejection>,
) -> Res<Response> {
    let (s, user) = (sto(&st)?, user(&h)?);
    let mut req = json_body(body)?;
    let inv = s.inventory(true).await?;
    let p = plan::plan_volume(&inv, &req.plan);
    if !p.valid {
        return Err(invalid_plan(&p));
    }
    let label = req.plan.label.clone();
    confirm(
        &label,
        &req.confirm,
        &disks_of(&inv, &req.plan.disks)?,
        &req.serials,
    )?;
    let secrets = if req.plan.encrypt {
        let pass = req.passphrase.take().ok_or_else(|| {
            Error::invalid("passphrase", "an encrypted volume needs a passphrase")
        })?;
        check_passphrase(&pass)?;
        Secrets::new(Some(pass))
    } else {
        Secrets::default()
    };
    check_free_now(&s, &inv, &req.plan.disks)?;
    let mut keys: Vec<String> = req.plan.disks.iter().map(|d| format!("disk:{d}")).collect();
    keys.push(format!("volume:{label}"));
    let held = s.reserve(keys)?;
    if req.dry_run {
        return Ok(Json(p).into_response());
    }
    let plan_req = req.plan.clone();
    let ops = s.clone();
    let checked = inv.clone();
    let id = spawn(
        &s,
        "storage.volume-create",
        &user,
        held,
        move |m| async move {
            // the disks may have changed while the task waited in the queue
            let inv = ops.inventory(true).await.map_err(|e| e.2)?;
            let fresh = plan::plan_volume(&inv, &plan_req);
            if !fresh.valid || fresh.steps != p.steps {
                return Err(format!(
                    "the disks changed since the request: {}; plan again",
                    fresh.errors.join("; ")
                ));
            }
            same_disks(&checked, &inv, &plan_req.disks)?;
            // known after a power cut: what is left then can be cleaned up from the page
            let label = plan_req.label.clone();
            let started = Unfinished::new(&label, &disks_of(&inv, &plan_req.disks).map_err(|e| e.2)?, now_ms());
            if let Err(e) = ops.change_unfinished(|l| {
                l.retain(|u| u.label != label);
                l.push(started);
            }) {
                m.log(&format!("WARNING: the creation could not be written down ({e}): after a power cut it cannot be cleaned up from here"));
            }
            let out = exec::create_volume(
                &m,
                &inv,
                &fresh,
                plan_req.level,
                &plan_req.disks,
                &secrets,
                now_ms(),
            )
            .await?;
            // one that failed stays written down until nothing of it is found on the disks
            if let Err(e) = ops.change_unfinished(|l| l.retain(|u| u.label != label)) {
                tracing::warn!("storage: the creation of {label} stays written down as under way: {e}");
            }
            if let Some(k) = out.recovery_key {
                ops.keep_recovery_key(&plan_req.label, k);
                m.log(&format!(
                "the recovery key can be revealed once within the hour (reveal-recovery-key); the LUKS header backup waits for its download at {}",
                out.header_backup.as_deref().unwrap_or("?")
            ));
            }
            // the volume is there: without its scrub it is still a good volume
            let (cfg, who, ctx) = (ops.config().clone(), m.user.clone(), m.ctx.clone());
            let label = plan_req.label.clone();
            let added = tokio::task::spawn_blocking(move || {
                crate::system_tasks::add_scrub(&cfg, &who, &label, &format!("/{label}"), &|l| ctx.log(l))
            })
            .await
            .map_err(|e| e.to_string())
            .and_then(|r| r);
            match added {
                Ok(true) => m.log("a data scrub runs every month, on a Sunday at 02:00: it can be changed in Scheduled tasks"),
                Ok(false) => {}
                Err(e) => m.log(&format!("WARNING: the monthly data scrub was not scheduled ({e}): schedule it from the volume's page")),
            }
            Ok(())
        },
    )?;
    Ok(started(id))
}

/// `GET /v1/storage/unfinished`: the creations that stopped half way and left something on
/// their disks. The settled ones are forgotten here.
async fn unfinished_list(State(st): State<StoState>) -> Res<Json<Vec<UnfinishedVolume>>> {
    let s = sto(&st)?;
    let known = s.change_unfinished(|_| {}).map_err(Error::internal)?;
    if known.is_empty() {
        return Ok(Json(Vec::new()));
    }
    let inv = s.inventory(false).await?;
    let doc = s.volumes_doc().map_err(Error::internal)?;
    let recorded = |l: &str| doc.volumes.iter().any(|v| v.label == l);
    // a creation started after the inventory was read is under way, not settled
    let gone = |u: &Unfinished| known.contains(u) && !s.working_on(&u.label) && u.settled(&inv, recorded(&u.label));
    let list = s.change_unfinished(|l| l.retain(|u| !gone(u))).map_err(Error::internal)?;
    Ok(Json(list.iter().filter(|u| !s.working_on(&u.label) && !recorded(&u.label)).filter_map(|u| u.view(&inv)).collect()))
}

/// `POST /v1/storage/unfinished/{name}/clean`: erases what an interrupted creation left.
async fn unfinished_clean(
    State(st): State<StoState>,
    h: HeaderMap,
    UrlPath(name): UrlPath<String>,
    body: Result<Json<UnfinishedCleanRequest>, JsonRejection>,
) -> Res<Response> {
    let (s, user) = (sto(&st)?, user(&h)?);
    let req = json_body(body)?;
    let find = |s: &StorageOps| s.change_unfinished(|_| {}).map(|l| l.into_iter().find(|u| u.label == name));
    let u = find(&s).map_err(Error::internal)?.ok_or_else(|| Error::not_found(format!("unfinished volume {name}")))?;
    if s.working_on(&name) {
        return Err(Error::new(StatusCode::CONFLICT, error_codes::BUSY, format!("another storage operation is working on {name}")));
    }
    let inv = s.inventory(true).await?;
    let recorded = |s: &StorageOps| s.volumes_doc().map(|d| d.volumes.iter().any(|v| v.label == name));
    let p = unfinished::plan_clean(&inv, &u, recorded(&s).map_err(Error::internal)?);
    if req.dry_run {
        return Ok(Json(p).into_response());
    }
    if !p.valid {
        return Err(invalid_plan(&p));
    }
    let disks: Vec<String> = u.remains(&inv).iter().map(|d| d.name.clone()).collect();
    confirm(&name, &req.confirm, &disks_of(&inv, &disks)?, &req.serials)?;
    let mut keys: Vec<String> = disks.iter().map(|d| format!("disk:{d}")).collect();
    keys.push(format!("volume:{name}"));
    let held = s.reserve(keys)?;
    let is_recorded = recorded(&s).map_err(Error::internal)?;
    let ops = s.clone();
    let checked = inv.clone();
    let id = spawn(&s, "storage.volume-clean", &user, held, move |m| async move {
        let inv = ops.inventory(true).await.map_err(|e| e.2)?;
        let fresh = unfinished::plan_clean(&inv, &u, is_recorded);
        if !fresh.valid || fresh.steps != p.steps {
            return Err(format!("the disks changed since the request: {}; plan again", fresh.errors.join("; ")));
        }
        same_disks(&checked, &inv, &disks)?;
        unfinished::clean(&m, &inv, &fresh).await
    })?;
    Ok(started(id))
}

async fn volume_grow(
    State(st): State<StoState>,
    h: HeaderMap,
    UrlPath(name): UrlPath<String>,
    body: Result<Json<VolumeGrowRequest>, JsonRejection>,
) -> Res<Response> {
    let (s, user) = (sto(&st)?, user(&h)?);
    let mut req = json_body(body)?;
    let (inv, v) = volume(&s, &name, true).await?;
    let preq = if v.flex {
        // the disks join the tiers they cover (and may make a new top tier)
        GrowPlanRequest {
            array: String::new(),
            disks: req.disks.clone(),
            level: req.level,
            volume: Some(name.clone()),
        }
    } else {
        let md =
            v.md.as_ref()
                .ok_or_else(|| conflict(format!("volume {name} has no md array")))?;
        GrowPlanRequest {
            array: md.name.clone(),
            disks: req.disks.clone(),
            level: req.level,
            volume: None,
        }
    };
    let p = plan::plan_grow(&inv, &preq);
    if !p.valid {
        return Err(invalid_plan(&p));
    }
    // the serials name every disk the plan erases: the new ones and any other (a leftover
    // disk of the volume the growth reuses)
    confirm(
        &name,
        &req.confirm,
        &disks_of(&inv, &with_erased(&inv, &p, &req.disks))?,
        &req.serials,
    )?;
    let secrets = secrets_for(&p, req.passphrase.take())?;
    let flex = v.flex;
    // a growth going on again: its disks already holding members are the volume's
    let free = if flex { free_new_disks(&inv, &name, &req.disks) } else { req.disks.clone() };
    check_free_now(&s, &inv, &free)?;
    let mut keys: Vec<String> = req.disks.iter().map(|d| format!("disk:{d}")).collect();
    keys.extend(erased_disks(&inv, &p).iter().map(|d| format!("disk:{d}")));
    keys.sort();
    keys.dedup();
    keys.push(format!("volume:{name}"));
    let held = s.reserve(keys)?;
    if req.dry_run {
        return Ok(Json(p).into_response());
    }
    let ops = s.clone();
    let disks = req.disks.clone();
    let mnt = v.mounted().and_then(|f| f.mountpoint.clone());
    let checked = inv.clone();
    let id = spawn(
        &s,
        "storage.volume-grow",
        &user,
        held,
        move |m| async move {
            // deduplication of the volume gives way (D-DEDUP)
            let _fs = heavy_on(mnt.as_deref(), "storage.volume-grow").await;
            let inv = ops.inventory(true).await.map_err(|e| e.2)?;
            let fresh = plan::plan_grow(&inv, &preq);
            if !fresh.valid || fresh.steps != p.steps {
                return Err(format!(
                    "the array or the disks changed since the request: {}; plan again",
                    fresh.errors.join("; ")
                ));
            }
            let mut names = disks.clone();
            names.extend(erased_disks(&inv, &fresh));
            same_disks(&checked, &inv, &names)?;
            if !flex {
                return exec::run_plan_with(&m, &inv, &fresh, &disks, &secrets, None).await;
            }
            let change = rynas_storage::flex::plan::change_record(&inv, None, &disks);
            let record = record_change(&m, &ops, &name, change).await?;
            let free = free_new_disks(&inv, &name, &disks);
            let r = exec::run_plan_with(&m, &inv, &fresh, &free, &secrets, record).await;
            end_change(&m, &ops, &name, r).await
        },
    )?;
    Ok(started(id))
}

/// The passphrase a plan needs (a step feeds it on standard input: the LUKS mapping of an
/// encrypted volume grows).
fn secrets_for(p: &StoragePlan, passphrase: Option<String>) -> Res<Secrets> {
    let needs = p.steps.iter().any(|s| {
        matches!(
            &s.action,
            rynas_api_types::storage::PlanAction::Command { stdin: Some(_), .. }
        )
    });
    match (needs, passphrase) {
        (true, None) => Err(Error::invalid(
            "passphrase",
            "the volume is encrypted: the passphrase is needed to grow its LUKS mapping",
        )),
        (_, pass) => Ok(Secrets::new(pass)),
    }
}

/// The record of a flexible volume, which its growth updates tier by tier.
fn record_of(ops: &StorageOps, label: &str) -> Result<Option<VolumeRecord>, String> {
    let doc = ops.volumes_doc()?;
    let r = doc.volumes.into_iter().find(|v| v.label == label);
    if r.is_none() {
        return Err(format!("volume {label} is not recorded: its new tiers could not be recorded"));
    }
    Ok(r)
}

/// The growth or replace of a flexible volume recorded as under way before its first step
/// ([`VolumeRecord::change`]): after a stop at any step, the same request again or complete
/// goes on with it. Returns the record the plan then updates.
async fn record_change<M: Machine>(
    m: &M,
    ops: &StorageOps,
    label: &str,
    change: FlexChange,
) -> Result<Option<VolumeRecord>, String> {
    let Some(mut r) = record_of(ops, label)? else {
        return Ok(None);
    };
    if r.change.as_ref() != Some(&change) {
        r.change = Some(change);
        m.commit(VolumeChange::Update(r.clone())).await?;
    }
    Ok(Some(r))
}

/// The change recorded on volume `label` ended, or never started: its record goes.
async fn clear_change<M: Machine>(m: &M, ops: &StorageOps, label: &str) -> Result<(), String> {
    let Some(mut r) = record_of(ops, label)? else {
        return Ok(());
    };
    if let Some(c) = r.change.take() {
        m.commit(VolumeChange::Update(r)).await?;
        let names: Vec<&str> = c.new.iter().map(|d| d.name.as_str()).collect();
        m.log(&format!("the change by {} is recorded as ended", names.join(", ")));
    }
    Ok(())
}

/// The end of a growth or replace task of a flexible volume: done, its record of the change
/// goes; failed, it stays unless nothing was done (no new disk holds a slice of the volume:
/// stopped before the first step, or rolled back), so that the same request or complete goes
/// on with it.
async fn end_change<M: Machine>(m: &M, ops: &StorageOps, label: &str, r: Result<(), String>) -> Result<(), String> {
    let started = match &r {
        Ok(()) => false,
        Err(_) => match ops.inventory(true).await {
            Ok(inv) => rynas_storage::flex::plan::recorded_change(&inv, label).is_some(),
            Err(_) => true,
        },
    };
    if !started && let Err(e) = clear_change(m, ops, label).await {
        m.log(&format!("WARNING: the record of the change could not be cleared: {e}"));
    }
    r
}

/// Whole disks a plan erases (in the inventory it was made from).
fn erased_disks(inv: &Inventory, p: &StoragePlan) -> Vec<String> {
    let mut v: Vec<String> = p
        .steps
        .iter()
        .flat_map(|s| s.destroys.iter())
        .filter(|d| inv.disks.iter().any(|x| &x.name == *d))
        .cloned()
        .collect();
    v.sort();
    v.dedup();
    v
}

/// `disks` and the disks the plan erases besides them, each once: the disks whose serials
/// confirm a grow or replace.
fn with_erased(inv: &Inventory, p: &StoragePlan, disks: &[String]) -> Vec<String> {
    let mut v = disks.to_vec();
    for d in erased_disks(inv, p) {
        if !v.contains(&d) {
            v.push(d);
        }
    }
    v
}

/// The disks a task works on are still the ones its request was checked against (serial or
/// name, WWN, size): a disk swapped under the same kernel name while the task waited in the
/// queue gets the same steps, so comparing the plans cannot tell.
fn same_disks(before: &Inventory, now: &Inventory, names: &[String]) -> Result<(), String> {
    for n in names {
        let a = before.disks.iter().find(|d| &d.name == n);
        let b = now.disks.iter().find(|d| &d.name == n);
        let same = match (a, b) {
            (Some(a), Some(b)) => {
                exec::identity(a) == exec::identity(b) && a.wwn == b.wwn && a.size == b.size
            }
            (None, None) => true,
            _ => false,
        };
        if !same {
            return Err(format!(
                "{n} is not the disk the request was checked against any more: plan again"
            ));
        }
    }
    Ok(())
}

/// The new disks of a flexible growth or replace that the executor checks as free disks:
/// not those already holding members of the volume (the same change requested again, or
/// completed, after a stop).
fn free_new_disks(inv: &Inventory, label: &str, disks: &[String]) -> Vec<String> {
    disks
        .iter()
        .filter(|d| !rynas_storage::flex::plan::holds_slice(inv, label, d, true))
        .cloned()
        .collect()
}

async fn volume_replace(
    State(st): State<StoState>,
    h: HeaderMap,
    UrlPath(name): UrlPath<String>,
    body: Result<Json<VolumeReplaceRequest>, JsonRejection>,
) -> Res<Response> {
    let (s, user) = (sto(&st)?, user(&h)?);
    let mut req = json_body(body)?;
    let (inv, v) = volume(&s, &name, true).await?;
    let preq = if v.flex {
        // the new disk takes the old one's place in every tier ("missing": the disk gone)
        ReplacePlanRequest {
            array: String::new(),
            old: req.old.clone(),
            new_disk: req.new_disk.clone(),
            volume: Some(name.clone()),
        }
    } else {
        let md =
            v.md.as_ref()
                .ok_or_else(|| conflict(format!("volume {name} has no md array")))?;
        ReplacePlanRequest {
            array: md.name.clone(),
            old: req.old.clone(),
            new_disk: req.new_disk.clone(),
            volume: None,
        }
    };
    let p = plan::plan_replace(&inv, &preq);
    if !p.valid {
        return Err(invalid_plan(&p));
    }
    let disks = vec![req.new_disk.clone()];
    // the serials name every disk the plan erases: the new one, and the old one when it is
    // still attached and cleared at the end
    confirm(
        &name,
        &req.confirm,
        &disks_of(&inv, &with_erased(&inv, &p, &disks))?,
        &req.serials,
    )?;
    let secrets = secrets_for(&p, req.passphrase.take())?;
    let flex = v.flex;
    // a replace going on again: a new disk already holding members is the volume's
    let free = if flex { free_new_disks(&inv, &name, &disks) } else { disks.clone() };
    check_free_now(&s, &inv, &free)?;
    // the disks it works on: the new one, the old one (cleared at the end) and whatever the
    // plan erases
    let old = req.old.trim_start_matches("/dev/").to_string();
    let mut keys = vec![format!("disk:{}", req.new_disk)];
    if inv.disks.iter().any(|d| d.name == old) {
        keys.push(format!("disk:{old}"));
    }
    keys.extend(erased_disks(&inv, &p).iter().map(|d| format!("disk:{d}")));
    keys.sort();
    keys.dedup();
    keys.push(format!("volume:{name}"));
    let held = s.reserve(keys)?;
    if req.dry_run {
        return Ok(Json(p).into_response());
    }
    let ops = s.clone();
    let mnt = v.mounted().and_then(|f| f.mountpoint.clone());
    let checked = inv.clone();
    let id = spawn(
        &s,
        "storage.volume-replace",
        &user,
        held,
        move |m| async move {
            // deduplication of the volume gives way (D-DEDUP)
            let _fs = heavy_on(mnt.as_deref(), "storage.volume-replace").await;
            let inv = ops.inventory(true).await.map_err(|e| e.2)?;
            let fresh = plan::plan_replace(&inv, &preq);
            if !fresh.valid || fresh.steps != p.steps {
                return Err(format!(
                    "the array or the disks changed since the request: {}; plan again",
                    fresh.errors.join("; ")
                ));
            }
            let mut names = disks.clone();
            names.push(old.clone());
            names.extend(erased_disks(&inv, &fresh));
            same_disks(&checked, &inv, &names)?;
            if !flex {
                return exec::run_plan_with(&m, &inv, &fresh, &disks, &secrets, None).await;
            }
            let change = rynas_storage::flex::plan::change_record(&inv, Some(&old), &disks);
            let record = record_change(&m, &ops, &name, change).await?;
            let free = free_new_disks(&inv, &name, &disks);
            let r = exec::run_plan_with(&m, &inv, &fresh, &free, &secrets, record).await;
            end_change(&m, &ops, &name, r).await
        },
    )?;
    Ok(started(id))
}

async fn volume_complete(
    State(st): State<StoState>,
    h: HeaderMap,
    UrlPath(name): UrlPath<String>,
    body: Result<Json<VolumeCompleteRequest>, JsonRejection>,
) -> Res<Response> {
    let (s, user) = (sto(&st)?, user(&h)?);
    let mut req = json_body(body)?;
    let (inv, v) = volume(&s, &name, true).await?;
    // a classic volume: only what its interrupted growth left
    if !v.flex && plan::classic_pending(&inv, &name).is_empty() {
        return Err(conflict(format!("volume {name} has nothing left to complete")));
    }
    let preq = CompletePlanRequest {
        volume: name.clone(),
    };
    let p = rynas_storage::flex::plan::plan_complete(&inv, &preq);
    if !p.valid {
        return Err(invalid_plan(&p));
    }
    // a change recorded as under way: complete goes on with it (its disks were confirmed when
    // it was requested), or, with nothing left, only its record goes
    let recorded = inv.record(&name).and_then(|r| r.change.clone());
    let change = rynas_storage::flex::plan::recorded_change(&inv, &name);
    if p.steps.is_empty() && recorded.is_none() {
        return Err(conflict(format!("volume {name} has nothing left to complete")));
    }
    let secrets = secrets_for(&p, req.passphrase.take())?;
    let new: Vec<String> = change.as_ref().map(|c| c.new.clone()).unwrap_or_default();
    let mut keys: Vec<String> = new.iter().map(|d| format!("disk:{d}")).collect();
    if let Some(old) = change.as_ref().and_then(|c| c.old.clone())
        && inv.disks.iter().any(|d| d.name == old)
    {
        keys.push(format!("disk:{old}"));
    }
    keys.extend(erased_disks(&inv, &p).iter().map(|d| format!("disk:{d}")));
    keys.sort();
    keys.dedup();
    keys.push(format!("volume:{name}"));
    let held = s.reserve(keys)?;
    if req.dry_run {
        return Ok(Json(p).into_response());
    }
    let ops = s.clone();
    let mnt = v.mounted().and_then(|f| f.mountpoint.clone());
    let checked = inv.clone();
    let id = spawn(
        &s,
        "storage.volume-complete",
        &user,
        held,
        move |m| async move {
            let _fs = heavy_on(mnt.as_deref(), "storage.volume-complete").await;
            let inv = ops.inventory(true).await.map_err(|e| e.2)?;
            let fresh = rynas_storage::flex::plan::plan_complete(&inv, &preq);
            if !fresh.valid || fresh.steps != p.steps {
                return Err(format!(
                    "the volume changed since the request: {}; plan again",
                    fresh.errors.join("; ")
                ));
            }
            let mut names = new.clone();
            names.extend(erased_disks(&inv, &fresh));
            same_disks(&checked, &inv, &names)?;
            let record = record_of(&ops, &name)?;
            if fresh.steps.is_empty() {
                // nothing was left: the change ended, or never started
                return clear_change(&m, &ops, &name).await;
            }
            let free = free_new_disks(&inv, &name, &new);
            let r = exec::run_plan_with(&m, &inv, &fresh, &free, &secrets, record).await;
            end_change(&m, &ops, &name, r).await
        },
    )?;
    Ok(started(id))
}

/// The filesystem lock of heavy work on the volume mounted at `mnt` ([`crate::fslock`]):
/// a deduplication run there stops first.
async fn heavy_on(mnt: Option<&str>, what: &str) -> Option<crate::fslock::HeavyGuard> {
    match mnt {
        Some(p) => Some(crate::fslock::FsLocks::global().heavy_paths(&[p], what).await),
        None => None,
    }
}

/// The md arrays under a filesystem's devices (kernel names), walked down the block graph
/// as `plan::plan_scrub` does when it starts their check: the array of a plain volume, every
/// tier below the logical volume of a flexible RAID.
fn arrays_under(inv: &Inventory, fs: &BtrfsFilesystem) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut seen = HashSet::new();
    for dev in &fs.devices {
        let Some(d) = inv.graph.find(&dev.path) else { continue };
        let mut stack = vec![d.kname.clone()];
        while let Some(k) = stack.pop() {
            if !seen.insert(k.clone()) {
                continue;
            }
            if inv.arrays.iter().any(|a| a.name == k) {
                out.push(k.clone());
            }
            if let Some(x) = inv.graph.get(&k) {
                stack.extend(x.parents.iter().cloned());
            }
        }
    }
    out
}

async fn volume_scrub(
    State(st): State<StoState>,
    h: HeaderMap,
    UrlPath(name): UrlPath<String>,
    body: Result<Json<VolumeScrubRequest>, JsonRejection>,
) -> Res<Response> {
    let (s, user) = (sto(&st)?, user(&h)?);
    let req = json_body(body)?;
    let (inv, v) = volume(&s, &name, false).await?;
    let fs = v
        .mounted()
        .ok_or_else(|| conflict(format!("volume {name} is not mounted")))?;
    let mnt = fs.mountpoint.clone().unwrap_or_default();
    if req.action == ScrubAction::Stop {
        // the scrub task of rynas, if any, and whatever runs in the kernel
        let running = s.scrubs.lock().unwrap().get(&name).cloned();
        if let Some(id) = &running {
            let _ = s.ops.tasks.cancel(id);
        }
        // every array the scrub may have started a check on: the tiers of a flexible RAID too
        let mut arrays = arrays_under(&inv, fs);
        if let Some(a) = &v.md
            && !arrays.contains(&a.name)
        {
            arrays.push(a.name.clone());
        }
        let held = s.reserve(vec![format!("scrub-stop:{name}")])?;
        let id = spawn(&s, "storage.scrub-stop", &user, held, move |m| async move {
            let mut o = RunOpts::new(Duration::from_secs(60));
            o.cancellable = false;
            match m
                .run(
                    vec!["btrfs".into(), "scrub".into(), "cancel".into(), mnt],
                    o,
                )
                .await
            {
                Ok(_) => {}
                Err(e) if e.contains("exit code 2") => m.log("no btrfs scrub was running"),
                Err(e) => return Err(e),
            }
            for a in arrays {
                let p = format!("/sys/block/{a}/md/sync_action");
                if m.read_file(&p).is_some_and(|x| x.trim() == "check") {
                    m.write_file(&p, "idle")?;
                }
            }
            Ok(())
        })?;
        return Ok(started(id));
    }
    let p = plan::plan_scrub(
        &inv,
        &ScrubPlanRequest {
            filesystem: mnt,
            md_check: req.md_check,
        },
    );
    if !p.valid {
        return Err(invalid_plan(&p));
    }
    let held = s.reserve(vec![format!("scrub:{name}")])?;
    if req.dry_run {
        return Ok(Json(p).into_response());
    }
    let ops = s.clone();
    let label = name.clone();
    let mnt = fs.mountpoint.clone();
    // held while the task is spawned: on another worker thread it could end and remove its
    // entry before it is inserted, leaving a finished task behind as the running scrub
    let mut scrubs = s.scrubs.lock().unwrap();
    let id = spawn(&s, "storage.scrub", &user, held, move |m| async move {
        // deduplication of the volume gives way (D-DEDUP)
        let _fs = heavy_on(mnt.as_deref(), "storage.scrub").await;
        let inv = ops.inventory(false).await.map_err(|e| e.2)?;
        let r = exec::run_plan(&m, &inv, &p, &[], &Secrets::default()).await;
        ops.scrubs.lock().unwrap().remove(&label);
        r
    })?;
    scrubs.insert(name, id.clone());
    drop(scrubs);
    Ok(started(id))
}

fn luks_volume(v: &VolumeRef) -> Res<LuksVolume> {
    if !v.luks {
        return Err(conflict(format!("volume {} is not encrypted", v.label)));
    }
    if v.record.is_none() {
        return Err(conflict(format!(
            "volume {} was not created by rynas: it has no fstab entry to mount it from",
            v.label
        )));
    }
    if v.flex {
        // LUKS sits on the logical volume; LVM activates it once every tier is assembled
        let device = rynas_storage::flex::plan::lv_path(&v.label);
        if !Path::new(&device).exists() {
            return Err(conflict(format!(
                "the volume group of volume {} is not active (a tier array missing?)",
                v.label
            )));
        }
        return Ok(LuksVolume {
            label: v.label.clone(),
            device,
            mapper: v
                .mapper
                .clone()
                .unwrap_or_else(|| exec::mapper_name(&v.label)),
            mountpoint: v.mountpoint(),
        });
    }
    let device = format!("/dev/md/{}", v.label);
    let device = match (&v.md, Path::new(&device).exists()) {
        (_, true) => device,
        (Some(a), false) => a.path.clone(),
        (None, false) => {
            return Err(conflict(format!(
                "the array of volume {} is not assembled",
                v.label
            )));
        }
    };
    Ok(LuksVolume {
        label: v.label.clone(),
        device,
        mapper: v
            .mapper
            .clone()
            .unwrap_or_else(|| exec::mapper_name(&v.label)),
        mountpoint: v.mountpoint(),
    })
}

async fn volume_unlock(
    State(st): State<StoState>,
    h: HeaderMap,
    UrlPath(name): UrlPath<String>,
    body: Result<Json<UnlockRequest>, JsonRejection>,
) -> Res<Response> {
    let (s, user) = (sto(&st)?, user(&h)?);
    let req = json_body(body)?;
    if req.passphrase.is_empty() {
        return Err(Error::invalid("passphrase", "the passphrase is empty"));
    }
    if req.passphrase.len() > 512 {
        return Err(Error::invalid("passphrase", "the passphrase is longer than 512 characters"));
    }
    let (_, v) = volume(&s, &name, true).await?;
    let lv = luks_volume(&v)?;
    let held = s.reserve(vec![format!("volume:{name}")])?;
    let secrets = Secrets::new(Some(req.passphrase.clone()));
    drop(req);
    let id = spawn(&s, "storage.unlock", &user, held, move |m| async move {
        exec::unlock(&m, &lv, &secrets).await
    })?;
    Ok(started(id))
}

/// `POST /v1/storage/volumes/{name}/new-recovery-key`: a new recovery key in place of the
/// old one, made with the passphrase (or the old key). The task never shows it: it waits to
/// be revealed once, as after a creation.
async fn new_recovery_key(
    State(st): State<StoState>,
    h: HeaderMap,
    UrlPath(name): UrlPath<String>,
    body: Result<Json<UnlockRequest>, JsonRejection>,
) -> Res<Response> {
    let (s, user) = (sto(&st)?, user(&h)?);
    let req = json_body(body)?;
    if req.passphrase.is_empty() || req.passphrase.len() > 512 {
        return Err(Error::invalid("passphrase", "the passphrase is empty or longer than 512 characters"));
    }
    let (_, v) = volume(&s, &name, true).await?;
    let lv = luks_volume(&v)?;
    let held = s.reserve(vec![format!("volume:{name}")])?;
    let secrets = Secrets::new(Some(req.passphrase.clone()));
    drop(req);
    let ops = s.clone();
    let id = spawn(&s, "storage.recovery-key", &user, held, move |m| async move {
        let out = exec::new_recovery_key(&m, &lv, &secrets).await?;
        ops.keep_recovery_key(&lv.label, out.key);
        match out.problem {
            Some(e) => Err(e),
            None => Ok(()),
        }
    })?;
    Ok(started(id))
}

async fn volume_lock(
    State(st): State<StoState>,
    h: HeaderMap,
    UrlPath(name): UrlPath<String>,
) -> Res<Response> {
    let (s, user) = (sto(&st)?, user(&h)?);
    let (_, v) = volume(&s, &name, true).await?;
    let lv = luks_volume(&v)?;
    let held = s.reserve(vec![format!("volume:{name}")])?;
    let mnt = v.mounted().and_then(|f| f.mountpoint.clone());
    let id = spawn(&s, "storage.lock", &user, held, move |m| async move {
        // a deduplication run would keep the volume busy: it stops first (D-DEDUP)
        let _fs = heavy_on(mnt.as_deref(), "storage.lock").await;
        // what would keep LUKS in use after the unmount is known before anything is touched
        let v = lv.clone();
        let keepers = tokio::task::spawn_blocking(move || mount_keepers(&v)).await.map_err(|e| e.to_string())?;
        if !keepers.is_empty() {
            return Err(format!(
                "volume {} is in use by {}: stop them, then lock it again; nothing was changed",
                lv.label,
                keepers.join(", ")
            ));
        }
        let r = exec::lock(&m, &lv).await;
        if r.is_err() {
            // mounted again: the Photos plugin's folders that went before the failure come back
            crate::photos_plugin::config_changed(&[rynas_services::SHARES_KEY.to_string()]);
        }
        r
    })?;
    Ok(started(id))
}

/// Who would keep the volume's filesystem after the host unmounted it everywhere: a mount
/// namespace with a copy of its own ([`rynas_storage::mounts::Superblock::kept_by`]). The
/// running containers by name, the units that bind one of its folders by theirs. Reads
/// `/proc` only (Docker is asked for names when a container is among them).
fn mount_keepers(v: &LuksVolume) -> Vec<String> {
    let host = rynas_storage::mounts::host_mountinfo();
    let Some(fs) = rynas_storage::mounts::Superblock::find(&host, &v.mountpoint, &format!("/dev/mapper/{}", v.mapper)) else {
        return Vec::new();
    };
    let ns_of = |pid: &str| std::fs::read_link(format!("/proc/{pid}/ns/mnt")).ok();
    let mut seen: HashSet<std::path::PathBuf> = ns_of("1").into_iter().collect();
    let mut found = Vec::new();
    for e in std::fs::read_dir("/proc").into_iter().flatten().flatten() {
        let name = e.file_name();
        let Some(pid) = name.to_str().filter(|n| n.bytes().all(|b| b.is_ascii_digit())) else { continue };
        let Some(ns) = ns_of(pid).filter(|ns| !seen.contains(ns)) else { continue };
        let read = |f: &str| std::fs::read_to_string(format!("/proc/{pid}/{f}"));
        let Ok(table) = read("mountinfo") else { continue };
        if fs.kept_by(&host, &table) {
            let cgroup = read("cgroup").unwrap_or_default();
            let path = cgroup.lines().find_map(|l| l.strip_prefix("0::")).unwrap_or_default();
            found.push((ns.clone(), crate::processes::classify(path, false)));
        }
        seen.insert(ns);
    }
    let container = rynas_api_types::processes::GroupKind::Container;
    let names: HashMap<std::path::PathBuf, String> = if found.iter().any(|(_, (kind, _))| *kind == container) {
        crate::services::inspect_containers(true)
            .unwrap_or_default()
            .iter()
            .filter_map(|c| {
                let pid = c.pointer("/State/Pid").and_then(serde_json::Value::as_u64)?;
                Some((ns_of(&pid.to_string())?, crate::services::container_name(c)?))
            })
            .collect()
    } else {
        HashMap::new()
    };
    let mut out: Vec<String> = found.into_iter().map(|(ns, (_, key))| names.get(&ns).cloned().unwrap_or(key)).collect();
    out.sort();
    out.dedup();
    out
}

async fn reveal_recovery_key(
    State(st): State<StoState>,
    UrlPath(name): UrlPath<String>,
) -> Res<Json<RecoveryKey>> {
    let s = sto(&st)?;
    s.take_recovery_key(&name)
        .map(|key| Json(RecoveryKey { key }))
        .ok_or_else(|| {
            Error::not_found(format!(
                "no recovery key waiting for volume {name} (shown once, kept one hour)"
            ))
        })
}

fn header_path(name: &str) -> Res<String> {
    if !plan::valid_label(name) {
        return Err(Error::bad_request("invalid volume name"));
    }
    Ok(exec::header_backup_path(name))
}

async fn header_get(State(st): State<StoState>, UrlPath(name): UrlPath<String>) -> Res<Response> {
    sto(&st)?;
    let path = header_path(&name)?;
    let data = tokio::task::spawn_blocking(move || -> std::io::Result<Option<Vec<u8>>> {
        match std::fs::metadata(&path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
            Ok(m) if m.len() > MAX_HEADER => Err(std::io::Error::other("header backup too large")),
            Ok(_) => std::fs::read(&path).map(Some),
        }
    })
    .await
    .map_err(Error::internal)?
    .map_err(Error::internal)?
    .ok_or_else(|| Error::not_found(format!("no LUKS header backup waiting for volume {name}")))?;
    let mut r = data.into_response();
    let hd = r.headers_mut();
    hd.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/octet-stream"),
    );
    if let Ok(v) =
        HeaderValue::from_str(&format!("attachment; filename=\"luks-header-{name}.img\""))
    {
        hd.insert(header::CONTENT_DISPOSITION, v);
    }
    Ok(r)
}

async fn header_delete(
    State(st): State<StoState>,
    UrlPath(name): UrlPath<String>,
) -> Res<StatusCode> {
    sto(&st)?;
    let path = header_path(&name)?;
    match std::fs::remove_file(&path) {
        Ok(()) => Ok(StatusCode::NO_CONTENT),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Err(Error::not_found(format!(
            "no LUKS header backup waiting for volume {name}"
        ))),
        Err(e) => Err(Error::internal(e)),
    }
}

// ------------------------------------------------------------------------------- settings

/// `storage.disks` as `user` sees it: staged value if any, else current.
fn tuning_for(c: &Config, user: &str) -> Result<(StorageTuning, StorageTuning, bool), String> {
    let cur = parse_tuning(c.current(TUNING_KEY).map_err(|e| e.to_string())?.as_ref())?;
    match c
        .pending_value(user, TUNING_KEY)
        .map_err(|e| e.to_string())?
    {
        Some(v) => Ok((parse_tuning(v.as_ref())?, cur, true)),
        None => Ok((cur.clone(), cur, false)),
    }
}

fn mem_total() -> u64 {
    std::fs::read_to_string("/proc/meminfo")
        .ok()
        .and_then(|m| {
            m.lines()
                .find_map(|l| l.strip_prefix("MemTotal:"))
                .and_then(|v| v.trim().trim_end_matches("kB").trim().parse::<u64>().ok())
        })
        .map(|kb| kb * 1024)
        .unwrap_or(0)
}

/// The hard disks of a volume and what keeps it awake (`hdds`: kernel name and serial).
struct VolumeHdds {
    hdds: Vec<(String, String)>,
    blockers: Option<StandbyBlockers>,
}

/// The rotational disks under the filesystem mounted at `mountpoint`, kernel names: the walk
/// of `Storage::mount_hdds` on the inventory's block graph and mount table, which were read
/// together, instead of a new lsblk for every mount asked (a settings view asks several).
fn mount_hdds_in(inv: &Inventory, mountpoint: &str) -> Vec<String> {
    let Some(m) = inv.mounts.iter().rev().find(|m| m.mountpoint == mountpoint) else {
        return Vec::new();
    };
    let g = &inv.graph;
    let Some(src) = g.find(&m.source) else {
        return Vec::new();
    };
    let mut devs = vec![src.kname.clone()];
    if src.fstype.as_deref() == Some("btrfs")
        && let Some(u) = &src.uuid
    {
        devs.extend(g.with_fs_uuid(u).into_iter().map(|d| d.kname.clone()));
    }
    let mut out: Vec<String> = devs
        .iter()
        .flat_map(|d| g.disks_under(d))
        .filter(|k| g.get(k).is_some_and(|d| d.rotational))
        .collect();
    out.sort();
    out.dedup();
    out
}

/// Every container as Docker's own service lists them, for what keeps a volume's disks awake
/// ([`crate::disk_standby::blockers`]): one request to the engine, no command. `None` when
/// Docker is not managed by this rynasd or does not answer, and in a dry run.
async fn docker_containers(s: &StorageOps) -> Option<Vec<rynas_docker::model::Seen>> {
    if s.dry {
        return None;
    }
    let d = s.ops.docker.get()?.clone();
    d.containers().await.ok()
}

/// [`VolumeHdds`] of a mounted volume (blocking: the configuration, sysfs; `containers` from
/// [`docker_containers`]). Nothing when it is not mounted; no blockers in a dry run (they
/// read the machine).
fn volume_hdds(s: &StorageOps, inv: &Inventory, v: &VolumeRef, containers: Option<&[rynas_docker::model::Seen]>) -> VolumeHdds {
    let Some(mnt) = v.mounted().and_then(|f| f.mountpoint.clone()) else {
        return VolumeHdds { hdds: Vec::new(), blockers: None };
    };
    let hdds: Vec<(String, String)> = mount_hdds_in(inv, &mnt)
        .into_iter()
        .map(|k| {
            let serial = inv.disks.iter().find(|d| d.name == k).map(|d| d.serial.clone()).unwrap_or_default();
            (k, serial)
        })
        .collect();
    let blockers = (!hdds.is_empty() && !s.dry).then(|| crate::disk_standby::blockers(&s.ops, &mnt, containers));
    VolumeHdds { hdds, blockers }
}

fn volume_settings_state(
    c: &Config,
    user: &str,
    v: &VolumeRef,
    h: &VolumeHdds,
) -> Result<VolumeSettingsState, String> {
    let md = v.md.as_ref();
    let uuid = md.and_then(|a| a.uuid.clone());
    let (eff, cur, staged) = tuning_for(c, user)?;
    let pick = |t: &StorageTuning| VolumeSettings {
        stripe_cache_size: uuid.as_ref().and_then(|u| {
            t.arrays
                .iter()
                .find(|a| &a.md_uuid == u)
                .map(|a| a.stripe_cache_size)
        }),
        standby: None,
    };
    let applied = pick(&cur);
    let pending = (staged && pick(&eff) != applied).then(|| pick(&eff));
    let proposal = md.and_then(|a| propose_stripe_cache(&a.level, a.raid_disks, mem_total()));
    // each disk's delay as its own settings show it (staged, else applied)
    let delays: Vec<Option<u32>> = h
        .hdds
        .iter()
        .map(|(_, serial)| effective(DiskKind::Hdd, eff.disks.iter().find(|o| &o.serial == serial).map(|o| &o.settings)).standby_s)
        .collect();
    let standby_mixed = delays.windows(2).any(|w| w[0] != w[1]);
    Ok(VolumeSettingsState {
        hdds: h.hdds.iter().map(|(k, _)| k.clone()).collect(),
        standby_s: if standby_mixed { None } else { delays.first().copied().flatten() },
        standby_mixed,
        blockers: h.blockers.clone(),
        system: v.holds_system(),
        volume: v.label.clone(),
        applied,
        pending,
        proposed_stripe_cache_size: proposal.map(|p| p.0),
        proposed_memory_bytes: proposal.map(|p| p.1),
        current_stripe_cache_size: md.and_then(|a| {
            std::fs::read_to_string(format!("/sys/block/{}/md/stripe_cache_size", a.name))
                .ok()
                .and_then(|s| s.trim().parse().ok())
        }),
    })
}

async fn volume_settings_get(
    State(st): State<StoState>,
    h: HeaderMap,
    UrlPath(name): UrlPath<String>,
) -> Res<Json<VolumeSettingsState>> {
    let (s, user) = (sto(&st)?, user(&h)?);
    let (inv, v) = volume(&s, &name, false).await?;
    let containers = docker_containers(&s).await;
    let c = s.config().clone();
    tokio::task::spawn_blocking(move || {
        let h = volume_hdds(&s, &inv, &v, containers.as_deref());
        volume_settings_state(&c, &user, &v, &h)
    })
    .await
    .map_err(Error::internal)?
    .map(Json)
    .map_err(Error::internal)
}

async fn volume_settings_put(
    State(st): State<StoState>,
    h: HeaderMap,
    UrlPath(name): UrlPath<String>,
    body: Result<Json<VolumeSettings>, JsonRejection>,
) -> Res<Json<VolumeSettingsState>> {
    let (s, user) = (sto(&st)?, user(&h)?);
    let req = json_body(body)?;
    let (inv, v) = volume(&s, &name, false).await?;
    // the md tuning of one array (a flexible RAID has none): stripe_cache_size for RAID4/5/6
    let md = v.md.clone();
    if req.stripe_cache_size.is_some() && !md.as_ref().is_some_and(|m| matches!(m.level.as_str(), "raid4" | "raid5" | "raid6"))
    {
        return Err(Error::invalid(
            "stripe_cache_size",
            "stripe_cache_size exists for RAID4/5/6 only",
        ));
    }
    let uuid = match &md {
        Some(m) => Some(m.uuid.clone().ok_or_else(|| Error::internal("the array has no UUID"))?),
        None => None,
    };
    let containers = docker_containers(&s).await;
    let c = s.config().clone();
    tokio::task::spawn_blocking(move || -> Res<VolumeSettingsState> {
        let h = volume_hdds(&s, &inv, &v, containers.as_deref());
        let (mut doc, _, _) = tuning_for(&c, &user).map_err(Error::internal)?;
        if let Some(uuid) = uuid {
            doc.arrays.retain(|a| a.md_uuid != uuid);
            if let Some(n) = req.stripe_cache_size {
                doc.arrays.push(ArrayTuning {
                    md_uuid: uuid,
                    stripe_cache_size: n,
                });
            }
        }
        if let Some(sb) = req.standby {
            // the system writes to its volume all the time: a spin-down only cycles the disks
            // up and down (wear); taking a delay away stays possible
            if v.holds_system() && sb.standby_s.is_some_and(|n| n > 0) {
                return Err(conflict(format!(
                    "volume {name} holds the system, which writes to it all the time: its disks are not spun down"
                )));
            }
            if h.hdds.is_empty() {
                return Err(conflict(format!("volume {name} has no hard disk to spin down (or it is not mounted)")));
            }
            if let Some((k, _)) = h.hdds.iter().find(|(_, serial)| !valid_serial(serial)) {
                return Err(bad(
                    error_codes::INVALID_VALUE,
                    format!("{k} has no serial number usable in a udev rule: its spin-down cannot be set"),
                ));
            }
            set_standby(&mut doc, h.hdds.iter().map(|(_, s)| s.as_str()), sb.standby_s);
        }
        let value = serde_json::to_value(doc).map_err(Error::internal)?;
        c.stage(&user, TUNING_KEY, Some(value))?;
        volume_settings_state(&c, &user, &v, &h).map_err(Error::internal)
    })
    .await
    .map_err(Error::internal)?
    .map(Json)
}

/// Sets the spin-down delay of the disks `serials` as their own value (their other settings
/// stay; an override left empty goes).
fn set_standby<'a>(doc: &mut StorageTuning, serials: impl IntoIterator<Item = &'a str>, standby_s: Option<u32>) {
    for serial in serials {
        match doc.disks.iter_mut().find(|o| o.serial == serial) {
            Some(o) => o.settings.standby_s = standby_s,
            None if standby_s.is_some() => doc.disks.push(DiskOverride {
                serial: serial.to_string(),
                settings: DiskSettings { standby_s, ..Default::default() },
            }),
            None => {}
        }
    }
    doc.disks.retain(|o| !o.settings.is_empty());
}

/// What keeps the volume holding the hard disk `d` awake (`None`: no hard disk of a mounted
/// volume, or a dry run). Blocking; `containers` from [`docker_containers`].
fn disk_blockers(s: &StorageOps, inv: &Inventory, d: &DiskSummary, containers: Option<&[rynas_docker::model::Seen]>) -> Option<StandbyBlockers> {
    if s.dry || d.kind != DiskKind::Hdd {
        return None;
    }
    // the system disk, and the disk of its own that holds the system volume (`/srv`)
    let home = crate::places::system_home(&crate::places::mountinfo()).filter(|h| h.separate());
    crate::places::host_places()
        .into_iter()
        .map(|(label, path)| if label == rynas_api_types::storage::SYSTEM_VOLUME { "/".to_string() } else { path })
        .chain(home.map(|h| h.point))
        .find(|m| mount_hdds_in(inv, m).contains(&d.name))
        .map(|m| crate::disk_standby::blockers(&s.ops, &m, containers))
}

/// The hard disk `d` holds the running system (it is under the filesystem mounted at `/`).
fn disk_on_system(inv: &Inventory, d: &DiskSummary) -> bool {
    d.kind == DiskKind::Hdd && mount_hdds_in(inv, "/").contains(&d.name)
}

fn disk_settings_state(
    c: &Config,
    user: &str,
    d: &DiskSummary,
    blockers: Option<StandbyBlockers>,
    system: bool,
) -> Result<DiskSettingsState, String> {
    let (eff, cur, staged) = tuning_for(c, user)?;
    let find = |t: &StorageTuning| {
        t.disks
            .iter()
            .find(|o| o.serial == d.serial)
            .map(|o| o.settings.clone())
    };
    let applied = find(&cur);
    let pending = if staged && find(&eff) != applied {
        Some(find(&eff).unwrap_or_default())
    } else {
        None
    };
    let q = format!("/sys/block/{}/queue", d.name);
    Ok(DiskSettingsState {
        disk: d.name.clone(),
        serial: d.serial.clone(),
        kind: d.kind,
        defaults: type_defaults(d.kind),
        effective: effective(d.kind, applied.as_ref()),
        applied,
        pending,
        current_scheduler: std::fs::read_to_string(format!("{q}/scheduler"))
            .ok()
            .and_then(|s| rynas_storage::tuning::active_scheduler(&s)),
        current_read_ahead_kb: std::fs::read_to_string(format!("{q}/read_ahead_kb"))
            .ok()
            .and_then(|s| s.trim().parse().ok()),
        blockers,
        system,
    })
}

/// The disk `name` and the inventory it was found in.
async fn disk_of(s: &StorageOps, name: &str) -> Res<(Arc<Inventory>, DiskSummary)> {
    check_disk_name(name)?;
    let inv = s.inventory(false).await?;
    let d = inv
        .disks
        .iter()
        .find(|d| d.name == name)
        .cloned()
        .ok_or_else(|| Error::not_found(format!("disk {name}")))?;
    Ok((inv, d))
}

async fn disk_settings_get(
    State(st): State<StoState>,
    h: HeaderMap,
    UrlPath(name): UrlPath<String>,
) -> Res<Json<DiskSettingsState>> {
    let (s, user) = (sto(&st)?, user(&h)?);
    let (inv, d) = disk_of(&s, &name).await?;
    let containers = if d.kind == DiskKind::Hdd { docker_containers(&s).await } else { None };
    let c = s.config().clone();
    tokio::task::spawn_blocking(move || {
        let b = disk_blockers(&s, &inv, &d, containers.as_deref());
        disk_settings_state(&c, &user, &d, b, disk_on_system(&inv, &d))
    })
    .await
    .map_err(Error::internal)?
    .map(Json)
    .map_err(Error::internal)
}

async fn disk_settings_put(
    State(st): State<StoState>,
    h: HeaderMap,
    UrlPath(name): UrlPath<String>,
    body: Result<Json<DiskSettings>, JsonRejection>,
) -> Res<Json<DiskSettingsState>> {
    let (s, user) = (sto(&st)?, user(&h)?);
    let req = json_body(body)?;
    let (inv, d) = disk_of(&s, &name).await?;
    if !valid_serial(&d.serial) {
        return Err(bad(
            error_codes::INVALID_VALUE,
            format!(
                "{name} has no serial number usable in a udev rule: per-disk settings cannot follow it"
            ),
        ));
    }
    if (req.apm.is_some() || req.standby_s.is_some())
        && d.kind != rynas_api_types::storage::DiskKind::Hdd
    {
        return Err(Error::invalid(
            if req.apm.is_some() {
                "apm"
            } else {
                "standby_s"
            },
            "APM and spin-down apply to hard disks only",
        ));
    }
    let containers = if d.kind == DiskKind::Hdd { docker_containers(&s).await } else { None };
    let c = s.config().clone();
    tokio::task::spawn_blocking(move || -> Res<DiskSettingsState> {
        let (mut doc, _, _) = tuning_for(&c, &user).map_err(Error::internal)?;
        doc.disks.retain(|o| o.serial != d.serial);
        if !req.is_empty() {
            doc.disks.push(DiskOverride {
                serial: d.serial.clone(),
                settings: req,
            });
        }
        let value = serde_json::to_value(doc).map_err(Error::internal)?;
        c.stage(&user, TUNING_KEY, Some(value))?;
        let b = disk_blockers(&s, &inv, &d, containers.as_deref());
        disk_settings_state(&c, &user, &d, b, disk_on_system(&inv, &d)).map_err(Error::internal)
    })
    .await
    .map_err(Error::internal)?
    .map(Json)
}

// ------------------------------------------------------------------------------- subvolumes

fn mounted_fs(v: &VolumeRef) -> Res<(&BtrfsFilesystem, String)> {
    let fs = v
        .mounted()
        .ok_or_else(|| conflict(format!("volume {} is not mounted", v.label)))?;
    let mnt = fs.mountpoint.clone().unwrap_or_default();
    Ok((fs, mnt))
}

async fn subvolumes_list(
    State(st): State<StoState>,
    UrlPath(name): UrlPath<String>,
) -> Res<Json<Vec<SubvolumeInfo>>> {
    let s = sto(&st)?;
    let (_, v) = volume(&s, &name, false).await?;
    let (fs, _) = mounted_fs(&v)?;
    let fs = fs.clone();
    let host = s.storage.host().clone();
    tokio::task::spawn_blocking(move || subvol::list(host.as_ref(), &fs))
        .await
        .map(Json)
        .map_err(Error::internal)
}

fn sub_name(sub: &str) -> Res<()> {
    if subvol::valid_name(sub) {
        Ok(())
    } else {
        Err(bad(
            error_codes::INVALID_VALUE,
            "subvolume names have 1-64 letters, digits, '.', '_' or '-', starting with a letter or digit",
        ))
    }
}

async fn subvolume_create(
    State(st): State<StoState>,
    h: HeaderMap,
    UrlPath(name): UrlPath<String>,
    body: Result<Json<SubvolumeCreateRequest>, JsonRejection>,
) -> Res<Response> {
    let (s, user) = (sto(&st)?, user(&h)?);
    let req = json_body(body)?;
    sub_name(&req.name).map_err(|e| e.field("name"))?;
    let (_, v) = volume(&s, &name, true).await?;
    let (fs, mnt) = mounted_fs(&v)?;
    if fs.subvolumes.iter().any(|x| x.path == req.name) {
        return Err(Error::new(
            StatusCode::CONFLICT,
            error_codes::ALREADY_EXISTS,
            format!("subvolume {} already exists", req.name),
        ));
    }
    let path = format!("{}/{}", mnt.trim_end_matches('/'), req.name);
    if Path::new(&path).exists() {
        return Err(Error::new(
            StatusCode::CONFLICT,
            error_codes::ALREADY_EXISTS,
            format!("{path} already exists"),
        ));
    }
    let held = s.reserve(vec![format!("volume:{name}")])?;
    let cmds = subvol::create_commands(&path, &req.settings);
    let id = spawn(
        &s,
        "storage.subvolume-create",
        &user,
        held,
        move |m| async move { exec::run_commands(&m, cmds).await },
    )?;
    Ok(started(id))
}

/// An existing, non-system subvolume of a mounted volume.
async fn existing_sub(s: &StorageOps, name: &str, sub: &str) -> Res<(VolumeRef, String)> {
    sub_name(sub)?;
    let (_, v) = volume(s, name, true).await?;
    let (fs, mnt) = mounted_fs(&v)?;
    if !fs
        .subvolumes
        .iter()
        .any(|x| x.path == sub && x.parent_id == 5)
    {
        return Err(Error::not_found(format!("subvolume {sub}")));
    }
    let path = format!("{}/{sub}", mnt.trim_end_matches('/'));
    Ok((v, path))
}

async fn subvolume_put(
    State(st): State<StoState>,
    h: HeaderMap,
    UrlPath((name, sub)): UrlPath<(String, String)>,
    body: Result<Json<SubvolumeSettings>, JsonRejection>,
) -> Res<Response> {
    let (s, user) = (sto(&st)?, user(&h)?);
    let req = json_body(body)?;
    let (_, path) = existing_sub(&s, &name, &sub).await?;
    let held = s.reserve(vec![format!("volume:{name}")])?;
    let cmds = subvol::settings_commands(&path, &req);
    let id = spawn(
        &s,
        "storage.subvolume-settings",
        &user,
        held,
        move |m| async move { exec::run_commands(&m, cmds).await },
    )?;
    Ok(started(id))
}

#[derive(Deserialize)]
struct ConfirmQuery {
    confirm: Option<String>,
}

async fn subvolume_delete(
    State(st): State<StoState>,
    h: HeaderMap,
    UrlPath((name, sub)): UrlPath<(String, String)>,
    Query(q): Query<ConfirmQuery>,
) -> Res<Response> {
    let (s, user) = (sto(&st)?, user(&h)?);
    let (_, path) = existing_sub(&s, &name, &sub).await?;
    // an applied share on it keeps it (a share only staged does not: its apply makes the
    // subvolume again)
    let c = s.config().clone();
    let p = path.clone();
    let used_by: Option<String> = tokio::task::spawn_blocking(move || -> Res<Option<String>> {
        // shares that cannot be read refuse the deletion: they are not "no shares"
        let shares: SharesConfig = match c.current(rynas_services::SHARES_KEY).map_err(Error::internal)? {
            Some(v) => serde_json::from_value(v).map_err(Error::internal)?,
            None => SharesConfig::default(),
        };
        Ok(shares
            .shares
            .iter()
            .find(|sh| sh.path == p || sh.path.starts_with(&format!("{p}/")))
            .map(|sh| sh.name.clone()))
    })
    .await
    .map_err(Error::internal)??;
    if let Some(share) = used_by {
        return Err(conflict(format!(
            "share {share} uses {path}: delete the share first"
        )));
    }
    let empty = std::fs::read_dir(&path)
        .map(|mut d| d.next().is_none())
        .unwrap_or(false);
    if !empty && q.confirm.as_deref() != Some(sub.as_str()) {
        return Err(bad(
            error_codes::CONFIRMATION_REQUIRED,
            format!("{path} is not empty: add confirm={sub} to delete it with its content"),
        ));
    }
    let held = s.reserve(vec![format!("volume:{name}")])?;
    let cmds = subvol::delete_commands(&path);
    let id = spawn(
        &s,
        "storage.subvolume-delete",
        &user,
        held,
        move |m| async move {
            // a deduplication run may hold files of it open: it stops first (D-DEDUP)
            let _fs = heavy_on(Some(&path), "storage.subvolume-delete").await;
            exec::run_commands(&m, cmds).await
        },
    )?;
    Ok(started(id))
}

// ------------------------------------------------------------------------------- shares hook

/// Creates the subvolumes that shares ask for, during the apply of `shares`.
pub struct HostSubvolumes {
    pub dry: bool,
    /// Power states of the disks ([`rynas_services::SubvolumeCreator::asleep`]).
    pub storage: Option<Arc<Storage>>,
}

/// rynas volumes in a mountinfo text: btrfs top levels mounted at `/<label>`.
pub fn volumes_in(mountinfo: &str) -> Vec<(String, String)> {
    let mut v: Vec<(String, String)> = rynas_storage::mounts::parse_mountinfo(mountinfo)
        .into_iter()
        .filter(|m| m.fstype == "btrfs" && m.root == "/")
        .filter_map(|m| {
            let label = m.mountpoint.strip_prefix('/')?.to_string();
            plan::valid_label(&label).then_some((label, m.mountpoint))
        })
        .collect();
    v.sort();
    v.dedup();
    v
}

impl rynas_services::SubvolumeCreator for HostSubvolumes {
    /// The places: the rynas volumes and the system volume (D-ROOTVOL).
    fn volumes(&self) -> Vec<(String, String)> {
        crate::places::host_places()
    }

    fn asleep(&self, mount: &str) -> bool {
        self.storage.as_ref().is_some_and(|s| s.mount_asleep(mount))
    }

    fn volume_path(&self, volume: &str) -> Result<String, String> {
        // the system volume: its folder, made by `create` (D-ROOTVOL)
        if volume == rynas_api_types::storage::SYSTEM_VOLUME {
            return if crate::places::root_is_disk(&crate::places::mountinfo()) {
                Ok(rynas_api_types::storage::SYSTEM_VOLUME_DIR.into())
            } else {
                Err("the root filesystem is not a disk: it cannot hold the system volume".into())
            };
        }
        if !plan::valid_label(volume) {
            return Err(format!("invalid volume name {volume:?}"));
        }
        let want = format!("/{volume}");
        let mounts = rynas_storage::mounts::parse_mountinfo(&rynas_storage::mounts::host_mountinfo());
        if mounts
            .iter()
            .any(|m| m.mountpoint == want && m.fstype == "btrfs")
        {
            Ok(want)
        } else {
            Err(format!("volume {volume} is not mounted"))
        }
    }

    fn create(&self, path: &str, compression: bool, nocow: bool, log: &dyn Fn(&str)) -> Result<(), String> {
        // in the system volume: its folder first; a plain folder when its disk is no btrfs
        if crate::places::in_system_dir(path) && !self.dry {
            let dir = crate::places::ensure_system_dir(Path::new("/"), true, log)?;
            let btrfs = rynas_btrfs::ioctl::open_dir(&dir)
                .is_ok_and(|f| rynas_btrfs::ioctl::is_btrfs(&f));
            if !btrfs {
                use std::os::unix::fs::DirBuilderExt;
                log(&format!("mkdir {path}"));
                return std::fs::DirBuilder::new()
                    .mode(0o755)
                    .create(path)
                    .map_err(|e| format!("mkdir {path}: {e}"));
            }
        }
        let settings = SubvolumeSettings {
            compression,
            readonly: false,
            nocow,
        };
        for argv in subvol::create_commands(path, &settings) {
            let cmd = Cmd::new(&argv[0])
                .args(&argv[1..])
                .env_clear()
                .timeout(Duration::from_secs(60));
            log(&format!("$ {}", cmd.display()));
            if self.dry {
                log("(dry system: not run)");
                continue;
            }
            cmd.run_blocking()
                .map_err(|e| format!("{}: {e}", argv[0]))?;
        }
        Ok(())
    }
}


#[cfg(test)]
mod tests {
    use super::*;
    use rynas_api_types::storage::{PlanAction, PlanStep};

    fn inv(disks: &[(&str, &str, u64)]) -> Inventory {
        let mut i = Inventory::default();
        for (name, serial, size) in disks {
            i.disks.push(DiskSummary {
                name: name.to_string(),
                serial: serial.to_string(),
                size: *size,
                ..Default::default()
            });
        }
        i
    }

    /// A disk swapped under the same kernel name while a task waited is refused, whatever the
    /// plans say; "missing" names no disk.
    #[test]
    fn a_disk_swapped_under_its_name_is_refused() {
        let before = inv(&[("sdb", "AAA", 8), ("sdd", "DDD", 12)]);
        let names = vec!["sdb".to_string(), "sdd".into(), "missing".into()];
        assert!(same_disks(&before, &before, &names).is_ok());
        for now in [
            inv(&[("sdb", "AAA", 8), ("sdd", "EEE", 12)]),
            inv(&[("sdb", "AAA", 8), ("sdd", "DDD", 10)]),
            inv(&[("sdb", "AAA", 8)]),
        ] {
            let e = same_disks(&before, &now, &names).unwrap_err();
            assert!(e.contains("sdd is not the disk the request was checked against"), "{e}");
        }
        let mut now = before.clone();
        now.disks[1].wwn = Some("0x5000".into());
        assert!(same_disks(&before, &now, &names).is_err());
    }

    /// The degraded start of a volume waits for every operation on a disk or on that volume;
    /// an operation on another volume's subvolumes or a scrub does not hold it back.
    #[test]
    fn degraded_start_is_kept_away_from_storage_operations() {
        let set = |keys: &[&str]| keys.iter().map(|k| k.to_string()).collect::<HashSet<String>>();
        assert!(!recovery_blocked(&set(&[]), "vol2"));
        assert!(recovery_blocked(&set(&["disk:sdd", "volume:vol1"]), "vol2"));
        assert!(recovery_blocked(&set(&["volume:vol2"]), "vol2"));
        assert!(!recovery_blocked(&set(&["volume:vol1", "scrub:vol2"]), "vol2"));
        assert!(!recovery_blocked(&set(&["volume:vol22"]), "vol2"));
    }

    /// The whole disks a plan erases, for their reservation and the identity check.
    #[test]
    fn the_disks_a_plan_erases() {
        let i = inv(&[("sda", "A", 4), ("sdd", "D", 12)]);
        let step = |destroys: &[&str]| PlanStep {
            description: String::new(),
            kind: None,
            args: Default::default(),
            action: PlanAction::Command { argv: vec!["true".into()], stdin: None },
            destroys: destroys.iter().map(|s| s.to_string()).collect(),
            best_effort: false,
        };
        let p = StoragePlan {
            steps: vec![step(&["sdd"]), step(&["sdd1", "sdc2"]), step(&["sda"]), step(&["sdd"])],
            ..Default::default()
        };
        assert_eq!(erased_disks(&i, &p), ["sda", "sdd"]);
    }

    /// A scrub's Stop finds the arrays the way the scrub's check found them: through the
    /// block graph, so the tiers of a flexible RAID (named `<label>_t<n>`) are included.
    #[test]
    fn the_arrays_under_a_flexible_raid_volume() {
        use rynas_api_types::storage::BtrfsDevice;
        use rynas_storage::lsblk::BlockDev;
        let mut i = Inventory::default();
        let mut dev = |kname: &str, name: &str, kind: &str, parents: &[&str]| {
            i.graph.devs.insert(
                kname.to_string(),
                BlockDev {
                    kname: kname.into(),
                    name: name.into(),
                    path: format!("/dev/{}", if kind == "lvm" { format!("mapper/{name}") } else { kname.to_string() }),
                    kind: kind.into(),
                    parents: parents.iter().map(|p| p.to_string()).collect(),
                    ..Default::default()
                },
            );
        };
        for d in ["sda", "sdb", "sdc"] {
            dev(d, d, "disk", &[]);
        }
        dev("sda1", "sda1", "part", &["sda"]);
        dev("sdb1", "sdb1", "part", &["sdb"]);
        dev("sdb2", "sdb2", "part", &["sdb"]);
        dev("sdc1", "sdc1", "part", &["sdc"]);
        dev("md126", "md126", "raid1", &["sda1", "sdb1"]);
        dev("md127", "md127", "raid1", &["sdb2", "sdc1"]);
        dev("dm-0", "rynas_vol1-data", "lvm", &["md126", "md127"]);
        for (n, t) in [("md126", "vol1_t0"), ("md127", "vol1_t1")] {
            i.arrays.push(MdArray { name: n.into(), md_name: Some(format!("nas:{t}")), ..Default::default() });
        }
        // another volume's array is not under this filesystem
        i.arrays.push(MdArray { name: "md2".into(), md_name: Some("nas:vol2".into()), ..Default::default() });
        let fs = BtrfsFilesystem {
            devices: vec![BtrfsDevice { path: "/dev/mapper/rynas_vol1-data".into(), ..Default::default() }],
            ..Default::default()
        };
        let mut got = arrays_under(&i, &fs);
        got.sort();
        assert_eq!(got, ["md126", "md127"]);
        // its hard disks, from the same graph (sdc is a solid-state disk)
        for d in ["sda", "sdb"] {
            i.graph.devs.get_mut(d).unwrap().rotational = true;
        }
        i.mounts.push(rynas_storage::mounts::Mount {
            mountpoint: "/vol1".into(),
            source: "/dev/mapper/rynas_vol1-data".into(),
            fstype: "btrfs".into(),
            ..Default::default()
        });
        assert_eq!(mount_hdds_in(&i, "/vol1"), ["sda", "sdb"]);
        assert!(mount_hdds_in(&i, "/vol2").is_empty());
    }
}
