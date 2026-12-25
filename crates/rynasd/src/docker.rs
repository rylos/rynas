//! Docker (`/v1/docker/...`, public under `/api/v1/docker/...`): phase 2 wave D1, the API
//! of `docs/phase2/docker-apps.md` §5. The engine side lives in [`rynas_docker`]; this module
//! holds the `docker` configuration key, the routes, the tasks, the event watcher and the
//! stats sampler.
//!
//! - Every route needs the administrator role (rynasd checks it again, [`crate::roles`]):
//!   the Docker socket is root on the box. Only whitelisted operations exist; nothing is
//!   forwarded to the engine as is.
//! - Every change runs as a task `docker.*` (user, time and log in the task history) and is
//!   written to the audit log (`rynas::audit` log target).
//! - Without Docker `GET /v1/docker/status` answers `installed: false`; the other routes
//!   answer 409 `docker_not_installed` (503 `docker_unavailable` when the daemon is down).
//! - `--dry-system`: reads go to the engine when its socket answers; changes (compose,
//!   start/stop, apt, systemctl, copies) are only logged, folders go below the dry root.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::convert::Infallible;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::extract::rejection::JsonRejection;
use axum::extract::{Path as UrlPath, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use futures_util::{Stream, StreamExt, stream};
use rynas_api_types::docker::*;
use rynas_api_types::notify::{NewEvent, Notification, NotifyCategory, NotifySeverity};
use rynas_api_types::{TaskStarted, error_codes};
use rynas_config::{Applier, ApplyCtx, Invalid, ManagedFile};
use rynas_docker::client::{DockerError, Engine, is_unavailable};
use rynas_docker::detect::{FactsStamp, InstallFacts, api_older, facts_stamp, install_facts};
use rynas_docker::events::{Alert, Backoff, DiskWatch, Tracker, UpdateWatch, parse_event};
use rynas_docker::model::Seen;
use rynas_docker::stacks::{
    ComposeAction, StackError, StackFs, compose_cmd, compose_error, parse_config,
};
use rynas_docker::{Layout, Runner, engine as eng, install, model, snapshots, stats, updates};
use rynas_notify::Notifier;
use rynas_notify::event::{code, field, firing, oneshot, resolved};
use rynas_tasks::{Cmd, CmdOutput, TaskCtx};
use serde::Deserialize;
use serde_json::Value;
use tokio::sync::{broadcast, watch};

use crate::ops::{Error, Ops, Res, user};
use crate::services::{docs, stage};

pub const DOCKER_KEY: &str = "docker";

/// Runs its function when dropped, also when the task holding it panics.
struct OnDrop<F: FnOnce()>(Option<F>);

impl<F: FnOnce()> Drop for OnDrop<F> {
    fn drop(&mut self) {
        if let Some(f) = self.0.take() {
            f();
        }
    }
}
/// Period of the stats sampler while somebody listens.
pub const STATS_TICK: Duration = Duration::from_secs(5);
/// Period of the event watcher's sweep (crash loops over, data-root fill level).
const SWEEP: Duration = Duration::from_secs(60);
/// Longest wait between reconnections of the event watcher.
const MAX_BACKOFF: Duration = Duration::from_secs(60);
/// How long the watcher gathers list-changing events into one `docker_changed`.
const HINT_DELAY: Duration = Duration::from_secs(1);
/// Longest data-root copy of a migration.
const COPY_TIMEOUT: Duration = Duration::from_secs(12 * 3600);
const SHORT: Duration = Duration::from_secs(60);
/// How long the `docker system df` answer is reused.
const DF_TTL: Duration = Duration::from_secs(60);

// ---------------------------------------------------------------------------------------------
// the configuration domain
// ---------------------------------------------------------------------------------------------

/// `docker`: the engine configuration on a volume (merged `daemon.json`, containerd root,
/// mount drop-ins) and the preferences of the module. An apply that moves the engine's
/// folders restarts containerd and the engine, and is refused while containers run.
pub struct DockerDomain {
    pub tx: watch::Sender<DockerSettings>,
    /// Folders are plain folders (no subvolumes) under `--dry-system`.
    pub dry: bool,
}

impl DockerDomain {
    pub fn new(dry: bool) -> (Self, watch::Receiver<DockerSettings>) {
        let (tx, rx) = watch::channel(DockerSettings::default());
        (Self { tx, dry }, rx)
    }
}

fn settings_of(v: &Value) -> Result<DockerSettings, Invalid> {
    serde_json::from_value(v.clone())
        .map_err(|e| Invalid::from(format!("invalid docker document: {e}")))
}

/// Checks a settings document.
pub fn normalize(s: DockerSettings) -> Result<DockerSettings, Invalid> {
    if let Some(v) = &s.volume
        && !rynas_api_types::validate::place_label(v)
    {
        return Err(Invalid::at("volume", "not a valid volume label"));
    }
    eng::check_pool(&s.address_pool).map_err(|m| Invalid::at("address_pool.base", m))?;
    let range = |f: &str, v: u32, lo: u32, hi: u32| {
        if (lo..=hi).contains(&v) {
            Ok(())
        } else {
            Err(Invalid::at(f, format!("must be between {lo} and {hi}")))
        }
    };
    range("keep_snapshots", s.keep_snapshots, 1, 50)?;
    range(
        "data_root_full_pct",
        u32::from(s.data_root_full_pct),
        50,
        99,
    )?;
    range("crash_restarts", s.crash_restarts, 2, 100)?;
    range("crash_window_min", s.crash_window_min, 1, 120)?;
    if let Some(v) = &s.apps_ssd_volume
        && !rynas_api_types::validate::place_label(v)
    {
        return Err(Invalid::at("apps_ssd_volume", "not a valid volume label"));
    }
    let a = &s.auto_update;
    range("auto_update.hour", u32::from(a.hour), 0, 23)?;
    range("auto_update.minute", u32::from(a.minute), 0, 59)?;
    range("auto_update.window_min", u32::from(a.window_min), 10, 360)?;
    if a.stacks.len() > 500 {
        return Err(Invalid::at("auto_update.stacks", "too many stacks"));
    }
    if let Some(n) = a.stacks.keys().find(|n| !valid_stack_name(n)) {
        return Err(Invalid::at(
            "auto_update.stacks",
            format!("{n:?} is not a stack name"),
        ));
    }
    let mut s = s;
    // entries that say nothing are dropped (off, policy by tag)
    s.auto_update
        .stacks
        .retain(|_, v| v.enabled || v.policy.is_some());
    if let Some(u) = &s.apps_catalog_url
        && let Err(m) = crate::apps::online::check_base_url(u)
    {
        return Err(Invalid::at("apps_catalog_url", m));
    }
    Ok(s)
}

/// The volume label of an engine folder `/<label>/docker/engine` (or the system volume's,
/// `<system folder>/docker/engine`).
fn label_of_data_root(p: &str) -> Option<String> {
    let (label, rest) = rynas_api_types::storage::split_volume_path(p)?;
    (rest == "docker/engine").then_some(label)
}

/// Running containers according to `docker ps -q` (0 when the engine does not answer).
fn running_by_cli(ctx: &ApplyCtx) -> usize {
    ctx.system
        .run(
            &Cmd::new("docker")
                .args(["ps", "-q"])
                .env_clear()
                .timeout(SHORT),
        )
        .map(|o| o.stdout.lines().filter(|l| !l.trim().is_empty()).count())
        .unwrap_or(0)
}

impl Applier for DockerDomain {
    fn key(&self) -> &str {
        DOCKER_KEY
    }

    /// After the storage volumes.
    fn order(&self) -> i32 {
        40
    }

    fn validate(&self, value: Value) -> Result<Value, Invalid> {
        let s = normalize(settings_of(&value)?)?;
        serde_json::to_value(s).map_err(|e| e.to_string().into())
    }

    fn render(&self, value: &Value, ctx: &ApplyCtx) -> Result<Vec<ManagedFile>, String> {
        let s = settings_of(value).map_err(|e| e.message)?;
        let read = |p: &str| ctx.read(Path::new(p));
        // the pool rynas wrote last may be replaced; any other one is the administrator's
        let previous = self.tx.borrow().clone();
        Ok(eng::engine_files(&s, Some(&previous), &read)?
            .into_iter()
            .map(|(path, content)| {
                // merged files keep the rest of their content: no "do not edit" header
                let header = path.ends_with(".conf");
                ManagedFile::whole(path, content, header)
            })
            .collect())
    }

    fn reconcile(
        &self,
        from: Option<&Value>,
        to: Option<&Value>,
        ctx: &ApplyCtx,
    ) -> Result<(), String> {
        let old = from
            .map(settings_of)
            .transpose()
            .map_err(|e| e.message)?
            .unwrap_or_default();
        let new = to
            .map(settings_of)
            .transpose()
            .map_err(|e| e.message)?
            .unwrap_or_default();
        if let Some(label) = &new.volume {
            let l = Layout::of_label(label);
            let fs = StackFs {
                root: ctx.root,
                runner: &rynas_docker::SystemRunner,
                subvolumes: !self.dry,
                owner: None,
            };
            // a rynas volume must be mounted; the system volume's folder is made (D-ROOTVOL)
            crate::places::ready_dir(label, ctx.root, !self.dry, ctx.log)?;
            for p in l.subvolumes() {
                fs.make_subvolume(&p, ctx.log)?;
            }
        }
        if old.volume != new.volume {
            ctx.system.daemon_reload()?;
            if ctx.system.unit_active("docker.service").unwrap_or(false) {
                let n = running_by_cli(ctx);
                if n > 0 {
                    return Err(format!(
                        "{n} containers are running: the engine folders cannot move now (stop them, or use the migration)"
                    ));
                }
                (ctx.log)("restarting containerd and Docker on the new folders");
                ctx.system.restart_unit("containerd.service")?;
                ctx.system.restart_unit("docker.service")?;
            }
        } else if old.logs_to_journal != new.logs_to_journal
            && new.volume.is_some()
            && ctx.system.unit_active("docker.service").unwrap_or(false)
        {
            // a new log driver needs the daemon restarted (live-restore keeps containers up)
            (ctx.log)("restarting Docker for the new log driver");
            ctx.system.restart_unit("docker.service")?;
        }
        (ctx.log)("docker: settings handed to the module");
        self.tx.send_replace(new);
        Ok(())
    }

    fn import(&self, ctx: &ApplyCtx) -> Result<Option<Value>, String> {
        let dr = eng::data_root_of(ctx.read(Path::new(eng::DAEMON_JSON)).as_deref());
        let Some(label) = dr.as_deref().and_then(label_of_data_root) else {
            return Ok(None);
        };
        let s = DockerSettings {
            volume: Some(label),
            ..Default::default()
        };
        serde_json::to_value(s).map(Some).map_err(|e| e.to_string())
    }
}

/// The applied settings at start.
pub fn initial_settings(cfg: &rynas_config::Config) -> DockerSettings {
    cfg.current(DOCKER_KEY)
        .ok()
        .flatten()
        .and_then(|v| serde_json::from_value(v).ok())
        .unwrap_or_default()
}

// ---------------------------------------------------------------------------------------------
// the service
// ---------------------------------------------------------------------------------------------

/// The install facts (packages, compose and buildx versions), see [`DockerSvc::facts`].
#[derive(Default)]
struct FactsCache {
    /// When the facts were read, the facts, and the host's [`FactsStamp`] taken just before.
    slot: Mutex<Option<(Instant, InstallFacts, FactsStamp)>>,
    /// Bumped by [`DockerSvc::invalidate`]: a read started before it stores nothing.
    generation: AtomicU64,
}

impl FactsCache {
    fn store(&self, generation: u64, f: InstallFacts, stamp: FactsStamp) {
        let mut slot = self.slot.lock().unwrap();
        if self.generation.load(Ordering::Acquire) == generation {
            *slot = Some((Instant::now(), f, stamp));
        }
    }
}

/// Reads the install facts with the stamp of the files they come from, taken first (a change
/// during the read makes the next stamp differ).
fn stamped_facts(host: &Path, runner: &dyn Runner) -> (InstallFacts, FactsStamp) {
    let stamp = facts_stamp(host);
    (install_facts(host, runner), stamp)
}

/// What the Docker endpoints work on.
pub struct DockerSvc {
    pub ops: Arc<Ops>,
    pub notifier: Arc<dyn Notifier>,
    /// The configuration root (`/`, or the dry root).
    pub root: PathBuf,
    pub dry: bool,
    /// The engine's socket; `None`: the engine is never contacted.
    pub socket: Option<String>,
    /// `<state>/docker`: the update report, validation scratch files.
    pub state_dir: PathBuf,
    pub(crate) runner: Arc<dyn Runner>,
    /// Where detection reads binaries and os-release (`/`; a fake tree in tests).
    pub(crate) host_root: PathBuf,
    settings: watch::Receiver<DockerSettings>,
    engine: tokio::sync::Mutex<Option<Engine>>,
    facts: Arc<FactsCache>,
    /// A running install or migration.
    engine_task: Mutex<Option<String>>,
    /// Stacks with an action in progress.
    busy: Mutex<HashSet<String>>,
    pub(crate) report: Mutex<UpdateReport>,
    update_watch: Mutex<UpdateWatch>,
    /// Automatic updates: results, held downloads, the last window, app candidates
    /// (`<state>/docker/auto.json`, [`crate::docker_auto`]).
    pub(crate) auto: Mutex<crate::docker_auto::AutoState>,
    /// When the next scheduled check is due (ms, 0: not scheduled).
    pub(crate) next_check_ms: AtomicU64,
    /// The app catalogue, for the automatic updates of installed apps.
    pub apps: std::sync::OnceLock<std::sync::Weak<crate::apps::AppsSvc>>,
    generation: AtomicU64,
    /// The task streams' Docker events (`docker_stats`, `docker_changed`): the stats sampler
    /// runs while a receiver of it lives, so only task streams subscribe to it.
    live: broadcast::Sender<(&'static str, Arc<str>)>,
    /// `docker_changed` alone, for consumers inside rynasd ([`DockerSvc::subscribe_changes`]):
    /// they never keep the stats sampler awake.
    hints: broadcast::Sender<(&'static str, Arc<str>)>,
    /// Wakes the idle stats sampler when a task stream subscribes ([`DockerSvc::subscribe`]).
    stats_wake: tokio::sync::Notify,
    last_stats: Mutex<Option<Arc<str>>>,
    df_cache: tokio::sync::Mutex<Option<(Instant, Arc<DfCache>)>>,
    /// A refresh of [`DockerSvc::df_cache`] is running in the background.
    df_refreshing: AtomicBool,
    /// Tests: task commands go to [`DockerSvc::runner`] instead of the system (a fake that
    /// answers by command line), with the dry system off.
    pub exec_via_runner: std::sync::atomic::AtomicBool,
    /// Adopted stacks (§5.7), saved in `<state>/docker/adopted.json`.
    pub(crate) adopted: Mutex<rynas_docker::adopt::Registry>,
    /// The files' hash of each adopted stack and the file facts it was computed from
    /// (listings hash again only what changed).
    pub(crate) adopted_hashes: Mutex<HashMap<String, HashedFiles>>,
}

/// What [`DockerSvc::adopted_hashes`] compares: modification and change time, size and
/// inode of a file (`None`: missing).
pub(crate) type FileKey = Option<(i64, i64, i64, i64, u64, u64)>;

/// The files' facts by path and the hash computed from them.
pub(crate) type HashedFiles = (Vec<(String, FileKey)>, String);

pub type DkState = Option<Arc<DockerSvc>>;

/// Events of the task stream (with `?docker=1`).
pub const EV_STATS: &str = "docker_stats";
pub const EV_CHANGED: &str = "docker_changed";
pub const EV_RESYNC: &str = "docker_resync";

pub(crate) fn not_installed() -> Error {
    Error::new(
        StatusCode::CONFLICT,
        error_codes::DOCKER_NOT_INSTALLED,
        "Docker is not installed".into(),
    )
}

fn unavailable(msg: impl Into<String>) -> Error {
    Error::new(
        StatusCode::SERVICE_UNAVAILABLE,
        error_codes::DOCKER_UNAVAILABLE,
        msg.into(),
    )
}

fn not_managed(name: &str) -> Error {
    Error::new(
        StatusCode::CONFLICT,
        error_codes::STACK_NOT_MANAGED,
        format!("stack {name} is not in the rynas stacks folder: its files are managed elsewhere"),
    )
}

pub(crate) fn conflict(msg: impl Into<String>) -> Error {
    Error::new(StatusCode::CONFLICT, error_codes::CONFLICT, msg.into())
}

pub(crate) fn busy(msg: impl Into<String>) -> Error {
    Error::new(StatusCode::CONFLICT, error_codes::BUSY, msg.into())
}

impl From<DockerError> for Error {
    fn from(e: DockerError) -> Self {
        match e {
            DockerError::Unavailable(m) => unavailable(m),
            DockerError::NotFound(m) => Error::not_found(m),
            DockerError::Conflict(m) => conflict(m),
            DockerError::Failed(m) => Error::internal(m),
        }
    }
}

impl From<StackError> for Error {
    fn from(e: StackError) -> Self {
        match e {
            StackError::Invalid(f, m) => Error::invalid(f, m),
            StackError::AlreadyExists(m) => {
                Error::new(StatusCode::CONFLICT, error_codes::ALREADY_EXISTS, m)
            }
            StackError::NotFound(m) => Error::not_found(m),
            StackError::Failed(m) => Error::internal(m),
        }
    }
}

pub(crate) fn dsvc(st: &DkState) -> Res<Arc<DockerSvc>> {
    st.clone().ok_or_else(|| {
        Error::new(
            StatusCode::SERVICE_UNAVAILABLE,
            error_codes::BACKEND_UNAVAILABLE,
            "Docker is not enabled in this rynasd".into(),
        )
    })
}

/// A line of the audit log.
pub(crate) fn audit(who: &str, action: &str, target: &str) {
    tracing::info!(target: "rynas::audit", "docker {action} {target} by {who}");
}

pub(crate) fn accepted(id: String) -> Response {
    (StatusCode::ACCEPTED, Json(TaskStarted { task_id: id })).into_response()
}

fn now_ms() -> u64 {
    rynas_tasks::now_ms()
}

/// Microseconds of a monotonic clock (stats deltas).
fn mono_us() -> u64 {
    static START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_micros() as u64
}

impl DockerSvc {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        ops: Arc<Ops>,
        notifier: Arc<dyn Notifier>,
        root: PathBuf,
        dry: bool,
        socket: Option<String>,
        state_dir: PathBuf,
        settings: watch::Receiver<DockerSettings>,
    ) -> Arc<Self> {
        Self::with_host(
            ops,
            notifier,
            root,
            dry,
            socket,
            state_dir,
            settings,
            PathBuf::from("/"),
            Arc::new(rynas_docker::SystemRunner),
        )
    }

    /// [`DockerSvc::new`] with the detection's host tree and command runner (tests).
    #[allow(clippy::too_many_arguments)]
    pub fn with_host(
        ops: Arc<Ops>,
        notifier: Arc<dyn Notifier>,
        root: PathBuf,
        dry: bool,
        socket: Option<String>,
        state_dir: PathBuf,
        settings: watch::Receiver<DockerSettings>,
        host_root: PathBuf,
        runner: Arc<dyn Runner>,
    ) -> Arc<Self> {
        let (live, _) = broadcast::channel(32);
        let (hints, _) = broadcast::channel(32);
        let report: UpdateReport = std::fs::read_to_string(state_dir.join("updates.json"))
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_default();
        let adopted = rynas_docker::adopt::Registry::load(&state_dir).unwrap_or_else(|e| {
            tracing::warn!("docker: adopted stacks not loaded: {e}");
            Default::default()
        });
        let auto = crate::docker_auto::AutoState::load(&state_dir);
        let mut uw = UpdateWatch::default();
        for i in &report.images {
            if let (true, Some(r)) = (i.update_available, &i.remote_digest) {
                uw.is_new(&i.image, r);
            }
        }
        Arc::new(Self {
            ops,
            notifier,
            root,
            dry,
            socket,
            state_dir,
            runner,
            host_root,
            settings,
            engine: tokio::sync::Mutex::new(None),
            facts: Arc::default(),
            engine_task: Mutex::new(None),
            busy: Mutex::new(HashSet::new()),
            report: Mutex::new(report),
            update_watch: Mutex::new(uw),
            auto: Mutex::new(auto),
            next_check_ms: AtomicU64::new(0),
            apps: std::sync::OnceLock::new(),
            generation: AtomicU64::new(1),
            live,
            hints,
            stats_wake: tokio::sync::Notify::new(),
            last_stats: Mutex::new(None),
            df_cache: tokio::sync::Mutex::new(None),
            df_refreshing: AtomicBool::new(false),
            exec_via_runner: std::sync::atomic::AtomicBool::new(false),
            adopted: Mutex::new(adopted),
            adopted_hashes: Mutex::new(HashMap::new()),
        })
    }

    pub fn settings(&self) -> DockerSettings {
        self.settings.borrow().clone()
    }

    /// The layout of the applied volume.
    pub fn layout(&self) -> Option<Layout> {
        self.settings().volume.as_deref().map(Layout::of_label)
    }

    /// Live events of the task stream: `docker_stats`, `docker_changed`. For task streams
    /// only: the stats sampler samples every [`STATS_TICK`] while any receiver of this lives
    /// (consumers inside rynasd take [`DockerSvc::subscribe_changes`]).
    pub fn subscribe(&self) -> broadcast::Receiver<(&'static str, Arc<str>)> {
        let rx = self.live.subscribe();
        self.stats_wake.notify_one();
        rx
    }

    /// The `docker_changed` hints alone (lists should be read again), for consumers inside
    /// rynasd: holding one never keeps the stats sampler running.
    pub fn subscribe_changes(&self) -> broadcast::Receiver<(&'static str, Arc<str>)> {
        self.hints.subscribe()
    }

    pub fn latest_stats(&self) -> Option<Arc<str>> {
        self.last_stats.lock().unwrap().clone()
    }

    /// Something changed: lists should be read again.
    pub fn changed(&self) {
        let g = self.generation.fetch_add(1, Ordering::Relaxed) + 1;
        let j: Arc<str> = serde_json::to_string(&DockerChanged { generation: g })
            .unwrap_or_default()
            .into();
        let _ = self.hints.send((EV_CHANGED, j.clone()));
        let _ = self.live.send((EV_CHANGED, j));
    }

    pub(crate) fn fs(&self, owner: Option<(u32, u32)>) -> StackFs<'_> {
        StackFs {
            root: &self.root,
            runner: self.runner.as_ref(),
            subvolumes: !self.dry,
            owner,
        }
    }

    /// The install facts; detection only reads the host. Kept for as long as the files they
    /// come from are unchanged ([`facts_stamp`]: a few stats on each call, no command): the
    /// read runs dpkg-query, docker compose and docker buildx (a second on a slow CPU, at
    /// every sign-in otherwise), and Docker installed, removed or upgraded outside rynas
    /// rewrites the dpkg database, a binary or a plugin folder. A changed stamp, rynas's own
    /// installs ([`DockerSvc::invalidate`]) and `fresh` read them again before answering.
    pub async fn facts(&self, fresh: bool) -> InstallFacts {
        let cached = if fresh { None } else { self.facts.slot.lock().unwrap().clone() };
        if let Some((_, f, stamp)) = cached {
            let host = self.host_root.clone();
            if tokio::task::spawn_blocking(move || facts_stamp(&host)).await.is_ok_and(|now| now == stamp) {
                return f;
            }
        }
        let generation = self.facts.generation.load(Ordering::Acquire);
        let (runner, host) = (self.runner.clone(), self.host_root.clone());
        let (f, stamp) = tokio::task::spawn_blocking(move || stamped_facts(&host, runner.as_ref()))
            .await
            .unwrap_or_default();
        self.facts.store(generation, f.clone(), stamp);
        f
    }

    fn invalidate(&self) {
        self.facts.generation.fetch_add(1, Ordering::AcqRel);
        *self.facts.slot.lock().unwrap() = None;
    }

    /// A connection to the engine when its socket answers.
    async fn engine_opt(&self) -> Result<Engine, DockerError> {
        let Some(sock) = &self.socket else {
            return Err(DockerError::Unavailable(
                "the Docker socket is disabled (--docker-socket)".into(),
            ));
        };
        let mut g = self.engine.lock().await;
        if let Some(e) = g.as_ref() {
            return Ok(e.clone());
        }
        let e = Engine::connect(sock).await?;
        *g = Some(e.clone());
        Ok(e)
    }

    /// Forgets the connection after a failure (the next call reconnects).
    async fn drop_engine(&self) {
        *self.engine.lock().await = None;
    }

    /// The engine, or 409 `docker_not_installed` / 503 `docker_unavailable`.
    pub async fn engine(&self) -> Res<Engine> {
        match self.engine_opt().await {
            Ok(e) => Ok(e),
            Err(e) => {
                if !self.facts(false).await.installed {
                    return Err(not_installed());
                }
                Err(unavailable(e.to_string()))
            }
        }
    }

    /// Runs `f` on the engine; a connection failure drops the cached client.
    pub(crate) async fn call<T, F, Fut>(&self, f: F) -> Res<T>
    where
        F: FnOnce(Engine) -> Fut,
        Fut: std::future::Future<Output = Result<T, DockerError>>,
    {
        let e = self.engine().await?;
        match f(e).await {
            Ok(v) => Ok(v),
            Err(err) => {
                if is_unavailable(&err) {
                    self.drop_engine().await;
                }
                Err(err.into())
            }
        }
    }

    /// The containers (every state).
    pub async fn containers(&self) -> Res<Vec<Seen>> {
        self.call(|e| async move { e.containers().await }).await
    }

    /// The bridges of the engine's networks (the firewall lets the containers' own traffic
    /// through on them).
    pub async fn bridges(&self) -> Res<Vec<String>> {
        self.call(|e| async move { e.bridges().await }).await
    }

    /// `docker inspect` of one container, as the engine's JSON.
    pub(crate) async fn inspect_json(&self, id: &str) -> Res<serde_json::Value> {
        let id = id.to_string();
        self.call(move |e| async move { e.inspect_json(&id).await }).await
    }

    /// The stack folders in the stacks folder: names with a compose file, and those that
    /// are subvolumes.
    pub fn folders(&self) -> (BTreeSet<String>, BTreeSet<String>) {
        let mut names = BTreeSet::new();
        let mut subs = BTreeSet::new();
        let Some(l) = self.layout() else {
            return (names, subs);
        };
        let dir = rynas_docker::under(&self.root, &l.stacks());
        for e in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
            let Some(n) = e.file_name().to_str().map(str::to_string) else {
                continue;
            };
            let p = e.path();
            if !valid_stack_name(&n) || rynas_docker::stacks::find_compose(&p).is_none() {
                continue;
            }
            if rynas_docker::stacks::is_subvolume(&p) {
                subs.insert(n.clone());
            }
            names.insert(n);
        }
        (names, subs)
    }

    /// The stacks.
    pub async fn stacks(self: &Arc<Self>) -> Res<Vec<StackSummary>> {
        let cs = self.containers().await?;
        Ok(self.summaries_blocking(cs).await?.0)
    }

    /// [`DockerSvc::summaries`] off the async threads (folders and files are read); the
    /// containers are handed back.
    pub(crate) async fn summaries_blocking(
        self: &Arc<Self>,
        cs: Vec<Seen>,
    ) -> Res<(Vec<StackSummary>, Vec<Seen>)> {
        let me = self.clone();
        tokio::task::spawn_blocking(move || {
            let v = me.summaries(&cs);
            (v, cs)
        })
        .await
        .map_err(Error::internal)
    }

    /// The stacks of these containers, rynas folders and adopted stacks included.
    pub(crate) fn summaries(&self, cs: &[Seen]) -> Vec<StackSummary> {
        let (f, s) = self.folders();
        let v = model::group_stacks(cs, self.layout().as_ref(), &f, &s);
        self.with_adopted(v)
    }

    /// A rynas stack: its layout and folder; 409 `stack_not_managed` for another one, 404
    /// for none.
    pub(crate) async fn managed(&self, name: &str) -> Res<Layout> {
        if !valid_stack_name(name) {
            return Err(Error::bad_request("invalid stack name"));
        }
        if let Some(l) = self.layout() {
            let dir = rynas_docker::under(&self.root, &l.stack(name));
            if rynas_docker::stacks::find_compose(&dir).is_some() {
                // a project of another tool with the same name: `-p <name>` would act on its
                // containers too
                let foreign = self.containers().await.is_ok_and(|cs| {
                    cs.iter().any(|s| {
                        s.c.stack.as_deref() == Some(name)
                            && rynas_docker::model::rynas_stack(s, Some(&l)).is_none()
                    })
                });
                if foreign {
                    return Err(Error::new(
                        StatusCode::CONFLICT,
                        error_codes::STACK_NOT_MANAGED,
                        format!(
                            "another compose project named {name} runs from a different folder: \
                             rename one of the two before acting on the stack"
                        ),
                    ));
                }
                return Ok(l);
            }
        }
        if let Some(a) = self.adopted_get(name) {
            if a.read_only {
                return Err(Error::new(
                    StatusCode::CONFLICT,
                    error_codes::STACK_NOT_MANAGED,
                    format!("stack {name} is adopted read-only: Portainer manages its files"),
                ));
            }
            return Ok(self.layout_or(&a.dir));
        }
        let known = self
            .containers()
            .await
            .map(|cs| cs.iter().any(|s| s.c.stack.as_deref() == Some(name)))
            .unwrap_or(false);
        if known {
            Err(not_managed(name))
        } else {
            Err(Error::not_found(format!("no stack {name}")))
        }
    }

    /// The `docker-apps` (uid, gid) below the root, `None` under `--dry-system` or when the
    /// account does not exist.
    pub(crate) fn apps_owner(&self) -> Option<(u32, u32)> {
        if self.dry {
            return None;
        }
        let read = |p: &str| {
            std::fs::read_to_string(rynas_docker::under(&self.root, p)).unwrap_or_default()
        };
        match install::apps_ids(&read("/etc/passwd"), &read("/etc/group")) {
            (Some(u), Some(g)) => Some((u, g)),
            _ => None,
        }
    }

    /// Runs a command of a task: logged and run, or only logged under `--dry-system`.
    pub(crate) async fn run(&self, ctx: &TaskCtx, cmd: &Cmd) -> Result<CmdOutput, String> {
        if self.exec_via_runner.load(Ordering::Relaxed) {
            ctx.log(&format!("$ {}", cmd.display()));
            let (r, c) = (self.runner.clone(), cmd.clone());
            return tokio::task::spawn_blocking(move || r.run(&c))
                .await
                .map_err(|e| e.to_string())?;
        }
        if self.dry {
            ctx.log(&format!("$ {} (dry system: not run)", cmd.display()));
            return Ok(CmdOutput {
                code: Some(0),
                stdout: String::new(),
                stderr: String::new(),
            });
        }
        if rynas_docker::stacks::is_json_pull(&cmd.argv_lossy()) {
            return pull_with_progress(ctx, cmd).await;
        }
        match ctx.run(cmd).await {
            Ok(o) => Ok(o),
            Err(e) => {
                // a cancelled or timed out apt step: stop its transient unit too
                if matches!(
                    e,
                    rynas_tasks::CmdError::Cancelled | rynas_tasks::CmdError::Timeout(_)
                ) && let Some(stop) = install::on_abort(cmd)
                {
                    ctx.log(&format!("$ {}", stop.display()));
                    if let Err(e2) = stop.run_checked(None, None).await {
                        ctx.log(&format!("stopping the apt unit: {e2}"));
                    }
                }
                Err(format!("{}: {e}", cmd.display()))
            }
        }
    }

    /// The `groupadd`/`useradd` lines still needed for `docker-apps` (none when it exists).
    fn missing_account_cmds(&self) -> Vec<Cmd> {
        let read = |p: &str| {
            std::fs::read_to_string(rynas_docker::under(&self.root, p)).unwrap_or_default()
        };
        let (u, g) = install::apps_ids(&read("/etc/passwd"), &read("/etc/group"));
        install::apps_account_cmds(g.is_some(), u.is_some())
    }

    /// After the account commands: its (uid, gid), `None` only under `--dry-system`. A
    /// missing account is an error: folders never get another owner (no `nobody`
    /// fallback).
    fn account_result(&self) -> Result<Option<(u32, u32)>, String> {
        if self.dry {
            return Ok(None);
        }
        self.apps_owner().map(Some).ok_or_else(|| {
            format!(
                "the {} account does not exist and could not be created: app folders are never given another owner",
                rynas_docker::APPS_USER
            )
        })
    }

    /// Makes sure the `docker-apps` account exists (before folders get its owner) and
    /// returns its (uid, gid); `None` only under `--dry-system`.
    pub(crate) async fn ensure_apps_account(
        &self,
        ctx: &TaskCtx,
    ) -> Result<Option<(u32, u32)>, String> {
        for c in self.missing_account_cmds() {
            let o = self.run(ctx, &c).await?;
            if !o.success() {
                return Err(format!("{}: {}", c.display(), o.stderr.trim()));
            }
        }
        self.account_result()
    }

    /// [`DockerSvc::ensure_apps_account`] outside a task (a blocking thread of a route):
    /// commands through the runner, logged to `log`.
    pub fn ensure_apps_account_blocking(
        &self,
        log: &dyn Fn(&str),
    ) -> Result<Option<(u32, u32)>, String> {
        for c in self.missing_account_cmds() {
            if self.dry && !self.exec_via_runner.load(Ordering::Relaxed) {
                log(&format!("$ {} (dry system: not run)", c.display()));
                continue;
            }
            log(&format!("$ {}", c.display()));
            let o = self.runner.run(&c)?;
            if !o.success() {
                return Err(format!("{}: {}", c.display(), o.stderr.trim()));
            }
        }
        self.account_result()
    }

    pub(crate) fn take_busy(&self, name: &str) -> Res<BusyGuard<'_>> {
        let mut b = self.busy.lock().unwrap();
        if !b.insert(name.to_string()) {
            return Err(busy(format!("an action on stack {name} is in progress")));
        }
        Ok(BusyGuard(self, name.to_string()))
    }
}

/// Clears the busy mark of a stack when dropped.
pub(crate) struct BusyGuard<'a>(&'a DockerSvc, String);

impl Drop for BusyGuard<'_> {
    fn drop(&mut self) {
        self.0.busy.lock().unwrap().remove(&self.1);
    }
}

/// An owned busy mark that a task carries.
pub(crate) struct OwnedBusy(Arc<DockerSvc>, String);

impl Drop for OwnedBusy {
    fn drop(&mut self) {
        self.0.busy.lock().unwrap().remove(&self.1);
        self.0.changed();
    }
}

pub(crate) fn mark_busy(s: &Arc<DockerSvc>, name: &str) -> Res<OwnedBusy> {
    if !s.busy.lock().unwrap().insert(name.to_string()) {
        return Err(busy(format!("an action on stack {name} is in progress")));
    }
    Ok(OwnedBusy(s.clone(), name.to_string()))
}

/// Takes the one slot of an install or a migration (`""` until the task has its id). The
/// slot is freed when the returned guard is dropped: when the task ends, and also when it
/// never runs (cancelled while queued) or panics.
fn reserve_engine_task(s: &Arc<DockerSvc>) -> Res<OnDrop<Box<dyn FnOnce() + Send>>> {
    let mut slot = s.engine_task.lock().unwrap();
    if slot.is_some() {
        return Err(busy("an install or migration is running"));
    }
    *slot = Some(String::new());
    let s2 = s.clone();
    let free: Box<dyn FnOnce() + Send> = Box::new(move || {
        *s2.engine_task.lock().unwrap() = None;
    });
    Ok(OnDrop(Some(free)))
}

/// Gives the reserved slot its task id (unless the task is over already).
fn name_engine_task(s: &DockerSvc, id: &str) {
    let mut slot = s.engine_task.lock().unwrap();
    if slot.as_deref() == Some("") {
        *slot = Some(id.to_string());
    }
}

// ---------------------------------------------------------------------------------------------
// status and settings
// ---------------------------------------------------------------------------------------------

fn fs_usage(path: &str) -> Option<FsUsage> {
    let s = rynas_storage::overview::statvfs(path)?;
    Some(FsUsage {
        total_bytes: s.size,
        used_bytes: s.used,
        avail_bytes: s.avail,
    })
}

/// The places of the running system: the mounted rynas volumes and the system volume
/// (D-ROOTVOL).
fn rynas_volumes() -> Vec<(String, String)> {
    crate::places::host_places()
}

/// Mount points of the system (`/proc/self/mountinfo`).
pub(crate) fn mount_points() -> Vec<String> {
    rynas_storage::mounts::parse_mountinfo(
        &std::fs::read_to_string("/proc/self/mountinfo").unwrap_or_default(),
    )
    .into_iter()
    .map(|m| m.mountpoint)
    .collect()
}

impl DockerSvc {
    /// Is `/<label>` a mounted rynas volume? On the real system the mount table decides (an
    /// unmounted volume's empty folder, or `/lib`, never counts); below a dry or test root,
    /// an existing folder there.
    pub(crate) fn volume_mounted(&self, label: &str) -> bool {
        if !rynas_api_types::validate::place_label(label) {
            return false;
        }
        if self.root == Path::new("/") {
            rynas_volumes().iter().any(|(l, _)| l == label)
        } else {
            // the system volume is always there (its folder is made on first use)
            label == rynas_api_types::storage::SYSTEM_VOLUME
                || rynas_docker::under(&self.root, &format!("/{label}")).is_dir()
        }
    }

    /// The folder of a place, made when it is the system volume (D-ROOTVOL); an error when
    /// `label` is no mounted volume.
    pub(crate) fn ready_volume(&self, label: &str, log: &dyn Fn(&str)) -> Result<String, String> {
        crate::places::ready_dir(label, &self.root, !self.dry, log)
    }

    /// The mount points at or below which nothing may be deleted recursively (the real
    /// system only; a dry or test root has none).
    pub(crate) fn mounts(&self) -> Vec<String> {
        if self.root == Path::new("/") {
            mount_points()
        } else {
            Vec::new()
        }
    }
}

impl DockerSvc {
    /// Docker is installed or its installation runs: what [`DockerSvc::status`] reports as
    /// `installed || task_id`, without the engine's details (the interface's optional
    /// sections, [`rynas_api_types::sections`]). Cheap after the first call: the install facts
    /// come from their cache and the engine answers `version` on its socket. Runs in a task of
    /// its own, so a caller that stops waiting (rynas-web's short deadline) still leaves the
    /// facts cached for the next one.
    pub async fn present(self: &Arc<Self>) -> bool {
        if self.engine_task.lock().unwrap().as_ref().is_some_and(|t| !t.is_empty()) {
            return true;
        }
        let me = self.clone();
        tokio::spawn(async move {
            if me.facts(false).await.installed {
                return true;
            }
            // the engine answers although the host shows no installation (status says
            // installed then too)
            let Ok(e) = me.engine_opt().await else { return false };
            let up = e.version().await.is_ok();
            if !up {
                me.drop_engine().await;
            }
            up
        })
        .await
        .unwrap_or(false)
    }

    pub async fn status(&self) -> DockerStatus {
        let f = self.facts(false).await;
        let mut st = DockerStatus {
            installed: f.installed,
            source: f.source,
            packages: f.packages.clone(),
            compose_version: f.compose_version.clone(),
            buildx_version: f.buildx_version.clone(),
            install_block: f.install_block,
            install_incomplete: f.incomplete.clone(),
            // "": reserved, the task has no id yet
            task_id: self.engine_task.lock().unwrap().clone().filter(|t| !t.is_empty()),
            read_at_ms: now_ms(),
            ..Default::default()
        };
        if let Ok(e) = self.engine_opt().await {
            let (v, i, cs) = tokio::join!(e.version(), e.info(), e.containers());
            match (v, i) {
                (Ok(v), Ok(i)) => {
                    st.running = true;
                    st.installed = true;
                    st.version = v.version;
                    st.api_version = v.api_version;
                    st.min_api_version = v.min_api_version;
                    st.containerd_snapshotter = i.driver_status.iter().flatten().any(|kv| {
                        kv.len() == 2
                            && kv[0] == "driver-type"
                            && kv[1].contains("containerd.snapshotter")
                    });
                    st.storage_driver = i.driver;
                    st.data_root = i.docker_root_dir;
                    st.cgroup_driver = i.cgroup_driver.map(|c| c.to_string());
                    st.live_restore = i.live_restore_enabled;
                    st.logging_driver = i.logging_driver;
                    let n = |x: Option<i64>| x.unwrap_or(0).max(0) as u32;
                    st.counts = DockerCounts {
                        containers: n(i.containers),
                        running: n(i.containers_running),
                        paused: n(i.containers_paused),
                        stopped: n(i.containers_stopped),
                        images: n(i.images),
                    };
                    if let Ok(cs) = cs {
                        st.managers = model::detected_managers(&cs);
                    }
                }
                (Err(e), _) | (_, Err(e)) => {
                    tracing::debug!("docker status: {e}");
                    self.drop_engine().await;
                }
            }
        }
        if let Some(dr) = &st.data_root {
            let p = dr.clone();
            st.data_root_usage = tokio::task::spawn_blocking(move || fs_usage(&p))
                .await
                .ok()
                .flatten();
        }
        let set = self.settings();
        let mut w = Vec::new();
        if st.installed && !st.running {
            w.push(DockerWarning::DaemonDown);
        }
        if st.installed && st.compose_version.is_none() {
            w.push(DockerWarning::ComposeMissing);
        }
        if let Some(dr) = &st.data_root {
            let vols = rynas_volumes();
            if !vols
                .iter()
                .any(|(_, m)| rynas_docker::stacks::is_below(dr, m))
            {
                w.push(DockerWarning::DataRootOnSystem);
            }
        }
        if let Some(u) = st.data_root_usage
            && u.total_bytes > 0
            && (u.used_bytes as f64 * 100.0 / u.total_bytes as f64)
                >= f64::from(set.data_root_full_pct)
        {
            w.push(DockerWarning::DataRootAlmostFull);
        }
        if st.source == EngineSource::DockerCe
            && !rynas_docker::under(&self.root, install::PREFERENCES).exists()
        {
            w.push(DockerWarning::NotPinned);
        }
        if st
            .api_version
            .as_deref()
            .is_some_and(|v| api_older(v, (1, 44)))
        {
            w.push(DockerWarning::EngineTooOld);
        }
        st.warnings = w;
        st
    }

    fn settings_state(&self, owner: &str) -> Res<DockerSettingsState> {
        let (eff, cur, _): (DockerSettings, DockerSettings, Option<DockerSettings>) =
            docs(&self.ops.config, owner, DOCKER_KEY)?;
        let volumes: Vec<VolumeChoice> = crate::places::host_described();
        Ok(DockerSettingsState {
            stacks_dir: cur.volume.as_deref().map(|v| Layout::of_label(v).stacks()),
            pending: (eff != cur).then_some(eff),
            applied: cur,
            volumes,
        })
    }
}

async fn status(State(st): State<DkState>) -> Res<Json<DockerStatus>> {
    Ok(Json(dsvc(&st)?.status().await))
}

async fn settings_get(State(st): State<DkState>, hd: HeaderMap) -> Res<Json<DockerSettingsState>> {
    let (s, owner) = (dsvc(&st)?, user(&hd)?);
    let r = tokio::task::spawn_blocking(move || s.settings_state(&owner))
        .await
        .map_err(Error::internal)??;
    Ok(Json(r))
}

async fn settings_put(
    State(st): State<DkState>,
    hd: HeaderMap,
    body: Result<Json<DockerSettings>, JsonRejection>,
) -> Res<Json<DockerSettingsState>> {
    let (s, owner) = (dsvc(&st)?, user(&hd)?);
    s.ops.admins.require_admin(&owner, "Docker settings")?;
    let Json(v) = body?;
    let v = normalize(v).map_err(|e| match e.field {
        Some(f) => Error::invalid(f, e.message),
        None => Error::invalid("volume", e.message),
    })?;
    if v.volume != s.settings().volume
        && let Ok(e) = s.engine_opt().await
        && let Ok(i) = e.info().await
        && (i.containers.unwrap_or(0) > 0 || i.images.unwrap_or(0) > 0)
    {
        return Err(conflict(
            "the engine holds containers or images: move it with the migration (POST /api/v1/docker/engine/migrate)",
        )
        .field("volume"));
    }
    audit(&owner, "settings", "stage");
    let r = tokio::task::spawn_blocking(move || {
        stage(&s.ops.config, &owner, DOCKER_KEY, &v)?;
        // the update window and the catalog refresh are scheduler tasks: they go live with it
        crate::system_tasks::stage_docker(&s.ops.config, &owner, &v)?;
        s.settings_state(&owner)
    })
    .await
    .map_err(Error::internal)??;
    Ok(Json(r))
}

/// What applying `settings` writes and runs (no side effects).
async fn plan_engine(
    State(st): State<DkState>,
    body: Result<Json<DockerSettings>, JsonRejection>,
) -> Res<Json<EnginePlan>> {
    let s = dsvc(&st)?;
    let Json(v) = body?;
    let v = normalize(v)
        .map_err(|e| Error::invalid(e.field.unwrap_or_else(|| "volume".into()), e.message))?;
    let root = s.root.clone();
    let old = s.settings();
    let plan = tokio::task::spawn_blocking(move || -> Result<EnginePlan, String> {
        let read = |p: &str| std::fs::read_to_string(rynas_docker::under(&root, p)).ok();
        let files = eng::engine_files(&v, Some(&old), &read)?
            .into_iter()
            .map(|(p, after)| PlannedFile {
                path: p.into(),
                before: read(p),
                after,
            })
            .filter(|f| f.before.as_deref() != Some(f.after.as_str()))
            .collect();
        let create = v
            .volume
            .as_deref()
            .map(|l| {
                Layout::of_label(l)
                    .subvolumes()
                    .into_iter()
                    .filter(|p| !rynas_docker::under(&root, p).exists())
                    .collect()
            })
            .unwrap_or_default();
        let moved = old.volume != v.volume && v.volume.is_some();
        let logs = !moved && old.logs_to_journal != v.logs_to_journal && v.volume.is_some();
        let restart = moved || logs;
        let commands = if moved {
            vec![
                "systemctl daemon-reload".into(),
                "systemctl restart containerd.service".into(),
                "systemctl restart docker.service".into(),
            ]
        } else if logs {
            vec!["systemctl restart docker.service".into()]
        } else {
            Vec::new()
        };
        Ok(EnginePlan {
            files,
            create,
            commands,
            restart,
        })
    })
    .await
    .map_err(Error::internal)?
    .map_err(|e| Error::invalid("volume", e))?;
    Ok(Json(plan))
}

// ---------------------------------------------------------------------------------------------
// install and migration
// ---------------------------------------------------------------------------------------------

pub(crate) fn optional_body<T: serde::de::DeserializeOwned + Default>(
    body: &axum::body::Bytes,
) -> Res<T> {
    if body.iter().all(u8::is_ascii_whitespace) {
        Ok(T::default())
    } else {
        rynas_http::from_slice(body).map_err(Error::from)
    }
}

pub(crate) fn check_volume(label: &str) -> Res<()> {
    if !rynas_api_types::validate::place_label(label) {
        return Err(Error::invalid("volume", "not a valid volume label"));
    }
    Ok(())
}

async fn install_route(
    State(st): State<DkState>,
    hd: HeaderMap,
    body: axum::body::Bytes,
) -> Res<Response> {
    let (s, who) = (dsvc(&st)?, user(&hd)?);
    s.ops.admins.require_admin(&who, "Docker install")?;
    let req: InstallRequest = optional_body(&body)?;
    if let Some(v) = &req.volume {
        check_volume(v)?;
    }
    let f = s.facts(true).await;
    match f.install_block {
        Some(InstallBlock::Installed) => {
            return Err(conflict(
                "Docker is already installed: it is adopted, not reinstalled",
            ));
        }
        Some(b) => {
            return Err(Error::new(
                StatusCode::NOT_IMPLEMENTED,
                error_codes::NOT_AVAILABLE,
                format!(
                    "Docker cannot be installed here ({b:?}, release {:?}, architecture {:?})",
                    f.codename, f.arch
                ),
            ));
        }
        None => {}
    }
    let reserved = reserve_engine_task(&s)?;
    audit(&who, "install", req.volume.as_deref().unwrap_or("-"));
    let (s2, who2) = (s.clone(), who.clone());
    let id = s
        .ops
        .tasks
        .spawn("docker.install", &who, move |ctx| async move {
            let r = install_task(&s2, &ctx, &who2, f, req).await;
            drop(reserved);
            s2.invalidate();
            s2.drop_engine().await;
            s2.changed();
            r
        })?;
    name_engine_task(&s, &id);
    Ok(accepted(id))
}

fn write_root_file(root: &Path, path: &str, content: &str, mode: u32) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    let p = rynas_docker::under(root, path);
    if let Some(d) = p.parent() {
        std::fs::create_dir_all(d).map_err(|e| format!("{}: {e}", d.display()))?;
    }
    let tmp = p.with_extension("rynas-new");
    std::fs::write(&tmp, content).map_err(|e| format!("{}: {e}", tmp.display()))?;
    std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(mode))
        .map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, &p).map_err(|e| format!("{}: {e}", p.display()))
}

async fn install_task(
    s: &Arc<DockerSvc>,
    ctx: &TaskCtx,
    who: &str,
    f: InstallFacts,
    req: InstallRequest,
) -> Result<(), String> {
    let (Some(code), Some(arch)) = (f.codename.clone(), f.arch.clone()) else {
        return Err("unknown Debian release or architecture".into());
    };
    // a previous install died inside dpkg: repair first (apt refuses to install anything
    // while dpkg is interrupted)
    if !f.incomplete.is_empty() {
        ctx.log(&format!(
            "repairing an interrupted install: {}",
            f.incomplete
                .iter()
                .map(|p| format!("{} {} ({})", p.name, p.version, p.status))
                .collect::<Vec<_>>()
                .join(", ")
        ));
        for c in install::repair_cmds() {
            if ctx.is_cancelled() {
                return Err("cancelled".into());
            }
            s.run(ctx, &c).await?;
        }
        if !f
            .incomplete
            .iter()
            .any(|p| install::PACKAGES.contains(&p.name.as_str()))
        {
            // another engine's packages (docker.io...): repaired, then adopted
            s.ensure_apps_account(ctx).await?;
            ctx.log("the engine's packages are complete again; it is adopted, not replaced");
            return Ok(());
        }
    }
    // (another package's interrupted dpkg refuses this install too)
    crate::updates::finish_interrupted_dpkg(ctx, s.dry).await;
    if f.resumable {
        ctx.log("finishing an install that did not complete");
    }
    ctx.log(&format!(
        "installing Docker from {} ({code}, {arch})",
        install::REPO_URL
    ));
    // a keyring that already holds Docker's key (a resumed install) is kept
    let key_ok = std::fs::read_to_string(rynas_docker::under(&s.root, install::KEYRING))
        .is_ok_and(|k| install::check_key(&k).is_ok());
    if key_ok {
        ctx.log(&format!(
            "{} holds Docker's key ({}): kept",
            install::KEYRING,
            install::KEY_FINGERPRINT
        ));
    }
    let steps = install::repo_steps(&code, &arch, key_ok);
    let n = steps.len() + 4;
    for (i, step) in steps.into_iter().enumerate() {
        if ctx.is_cancelled() {
            return Err("cancelled".into());
        }
        match step {
            install::InstallStep::Run(c) => {
                s.run(ctx, &c).await?;
            }
            install::InstallStep::CheckKey { staged, dest } => {
                let p = rynas_docker::under(&s.root, staged);
                if s.dry && !p.exists() {
                    ctx.log(&format!(
                        "checking the key fingerprint {} (dry system: not downloaded)",
                        install::KEY_FINGERPRINT
                    ));
                } else {
                    let text = std::fs::read_to_string(&p).unwrap_or_default();
                    let _ = std::fs::remove_file(&p);
                    install::check_key(&text)?;
                    ctx.log(&format!(
                        "key fingerprint {} checked, writing {dest}",
                        install::KEY_FINGERPRINT
                    ));
                    write_root_file(&s.root, dest, &text, 0o644)?;
                }
            }
            install::InstallStep::Write {
                path,
                content,
                mode,
            } => {
                ctx.log(&format!("writing {path}"));
                write_root_file(&s.root, path, &content, mode)?;
            }
        }
        ctx.progress(((i + 1) * 100 / n) as u8);
    }
    // the pin to the major version apt offers now
    let policy = install::policy_cmd();
    let out = if s.dry {
        String::new()
    } else {
        ctx.log(&format!("$ {}", policy.display()));
        policy
            .run(Some(ctx.token()), None)
            .await
            .map(|o| o.stdout)
            .unwrap_or_default()
    };
    // a pin written by an earlier attempt keeps its major
    let pinned = std::fs::read_to_string(rynas_docker::under(&s.root, install::PREFERENCES))
        .ok()
        .and_then(|t| install::pinned_major(&t));
    match pinned.or_else(|| install::candidate_major(&out)) {
        Some(major) => {
            ctx.log(&format!(
                "pinning docker-ce to major version {major} ({})",
                install::PREFERENCES
            ));
            write_root_file(
                &s.root,
                install::PREFERENCES,
                &install::preferences_content(major),
                0o644,
            )?;
        }
        None if s.dry => ctx.log("no candidate version (dry system: the repository was not added)"),
        None => return Err("apt offers no docker-ce version for this system".into()),
    }
    if let Some(vol) = req.volume.clone() {
        ctx.log(&format!(
            "engine on volume {vol}: applying the docker key before the packages"
        ));
        let (cfg, who, log_ctx) = (s.ops.config.clone(), who.to_string(), ctx.clone());
        tokio::task::spawn_blocking(move || {
            cfg.apply_update(
                &who,
                DOCKER_KEY,
                "Docker engine on the volume (install)",
                &|l| log_ctx.log(l),
                |old| {
                    let mut v: DockerSettings = old
                        .and_then(|v| serde_json::from_value(v).ok())
                        .unwrap_or_default();
                    v.volume = Some(vol);
                    serde_json::to_value(v).map(Some).map_err(|e| e.to_string())
                },
            )
        })
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())?;
    }
    ctx.progress(80);
    // apt skips what is installed already
    s.run(ctx, &install::install_cmd()).await?;
    s.ensure_apps_account(ctx).await?;
    ctx.progress(90);
    s.run(ctx, &install::enable_cmd()).await?;
    ctx.progress(100);
    ctx.log("Docker installed");
    Ok(())
}

async fn migrate_route(
    State(st): State<DkState>,
    hd: HeaderMap,
    body: Result<Json<MigrateRequest>, JsonRejection>,
) -> Res<Response> {
    let (s, who) = (dsvc(&st)?, user(&hd)?);
    s.ops.admins.require_admin(&who, "Docker migration")?;
    let Json(req) = body?;
    check_volume(&req.volume)?;
    if !s.volume_mounted(&req.volume) {
        return Err(Error::invalid(
            "volume",
            format!("volume {} is not mounted", req.volume),
        ));
    }
    let e = s.engine().await?;
    let running = e
        .info()
        .await
        .map_err(Error::from)?
        .containers_running
        .unwrap_or(0);
    if running > 0 {
        return Err(Error::new(
            StatusCode::CONFLICT,
            error_codes::CONTAINERS_RUNNING,
            format!("{running} containers are running: stop them before moving the engine"),
        ));
    }
    if s.settings().volume.as_deref() == Some(req.volume.as_str()) {
        return Err(conflict(format!("the engine is already on {}", req.volume)).field("volume"));
    }
    let reserved = reserve_engine_task(&s)?;
    audit(&who, "migrate", &req.volume);
    let (s2, who2) = (s.clone(), who.clone());
    let id = s
        .ops
        .tasks
        .spawn("docker.migrate", &who, move |ctx| async move {
            let r = migrate_task(&s2, &ctx, &who2, &req.volume, req.unmeasured_ok).await;
            drop(reserved);
            s2.drop_engine().await;
            s2.changed();
            r
        })?;
    name_engine_task(&s, &id);
    Ok(accepted(id))
}

/// `cp -a --reflink=auto <from>/. <to>/`.
pub fn copy_cmd(from: &str, to: &str) -> Cmd {
    Cmd::new("cp")
        .args([
            "-a",
            "--reflink=auto",
            &format!("{from}/."),
            &format!("{to}/"),
        ])
        .env_clear()
        .timeout(COPY_TIMEOUT)
}

/// The engine's units, in start order.
const ENGINE_UNITS_START: [&str; 3] = ["containerd.service", "docker.socket", "docker.service"];

fn systemctl(verb: &str, units: &[&str]) -> Cmd {
    Cmd::new("systemctl")
        .arg(verb)
        .args(units)
        .env_clear()
        .timeout(Duration::from_secs(180))
}

/// The bytes `du` measured (`None`: not measured on a dry system, the copy goes on), or why
/// it could not (the caller logs it: [`space_unmeasured`]). A non-zero exit that still
/// printed a total (GNU du exits 1 after a file vanished during the walk of a running
/// stack) gives that total, with du's complaint logged.
pub(crate) async fn measure_du(s: &DockerSvc, ctx: &TaskCtx, du: &Cmd) -> Result<Option<u64>, String> {
    if s.dry && !s.exec_via_runner.load(Ordering::Relaxed) {
        ctx.log("space: not measured on a dry system");
        return Ok(None);
    }
    // unchecked: a checked run ([`DockerSvc::run`]) turns du's exit 1 into an error before
    // [`du_total`] can take the total it still printed
    let o = if s.exec_via_runner.load(Ordering::Relaxed) {
        s.run(ctx, du).await?
    } else {
        ctx.log(&format!("$ {}", du.display()));
        du.run(Some(ctx.token()), None)
            .await
            .map_err(|e| format!("{}: {e}", du.display()))?
    };
    let n = du_total(&o)?;
    if !o.success() {
        let last = o.stderr.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("").trim();
        ctx.log(&format!("space: du warned ({last}); its total is used"));
    }
    Ok(Some(n))
}

/// The total of a `du` run: see [`measure_du`].
pub(crate) fn du_total(o: &CmdOutput) -> Result<u64, String> {
    let last = o.stderr.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("").trim().to_string();
    match (o.code, du_bytes(o)) {
        (Some(0), Some(n)) => Ok(n),
        (Some(1), Some(n)) => Ok(n),
        (Some(0), None) => Err("du printed no size".to_string()),
        (Some(c), _) => Err(format!("du exited with {c}: {last}")),
        (None, _) => Err(format!("du was stopped: {last}")),
    }
}

/// A space check that could not measure: logged (task log and journal), and the copy goes on
/// only when the request said so (`unmeasured_ok`, asked after such a stop); else the task
/// stops before anything changed (`nothing`: "changed", "moved").
pub(crate) fn space_unmeasured(ctx: &TaskCtx, why: &str, ok: bool, nothing: &str) -> Result<(), String> {
    ctx.log(&format!("space: could not be measured: {why}"));
    tracing::warn!("docker: the space a copy needs could not be measured: {why}");
    if ok {
        ctx.log("space: copying without the space check, as confirmed");
        return Ok(());
    }
    Err(format!(
        "the space the copy needs could not be measured ({why}): nothing was {nothing}; start it again with \"Copy without the space check\" to go on"
    ))
}

pub(crate) fn du_bytes(out: &CmdOutput) -> Option<u64> {
    let mut sum = 0u64;
    let mut any = false;
    for l in out.stdout.lines() {
        if let Some(n) = l.split_whitespace().next().and_then(|n| n.parse::<u64>().ok()) {
            sum += n;
            any = true;
        }
    }
    any.then_some(sum)
}

/// `docker.migrate` (review 2026-11-07, M4): the volume must be mounted (mount table), the
/// copy must fit (`du` of the old folders against the free space of the volume, plus 10 %),
/// and once the engine is stopped, **any** failure starts it again on its old folders (the
/// configuration is only switched after a complete copy; its apply rolls back by itself).
pub async fn migrate_task(
    s: &Arc<DockerSvc>,
    ctx: &TaskCtx,
    who: &str,
    volume: &str,
    unmeasured_ok: bool,
) -> Result<(), String> {
    let l = Layout::of_label(volume);
    let (old_data, old_ctd) = eng::effective_roots(&s.root);
    ctx.log(&format!(
        "moving the engine: data-root {old_data} → {}, containerd {old_ctd} → {}",
        l.engine(),
        l.containerd()
    ));
    let (s2, c2, v2) = (s.clone(), ctx.clone(), volume.to_string());
    let ready = tokio::task::spawn_blocking(move || s2.ready_volume(&v2, &|m| c2.log(m)))
        .await
        .map_err(|e| e.to_string())?;
    if let Err(e) = ready {
        return Err(format!("{e}: nothing was changed"));
    }
    if let Ok(e) = s.engine_opt().await
        && e.info()
            .await
            .ok()
            .and_then(|i| i.containers_running)
            .unwrap_or(0)
            > 0
    {
        return Err("containers are running: stop them first".into());
    }
    let copies: Vec<(String, String)> = [
        (old_data.clone(), l.engine()),
        (old_ctd.clone(), l.containerd()),
    ]
    .into_iter()
    .filter(|(from, to)| from != to && rynas_docker::under(&s.root, from).is_dir())
    .collect();
    // the space check runs before anything stops
    if !copies.is_empty() {
        let du = crate::heavy::heavy_cmd("du")
            .args(["-sx", "--block-size=1"])
            .args(copies.iter().map(|(f, _)| rynas_docker::under(&s.root, f)))
            .timeout(Duration::from_secs(30 * 60));
        let need = measure_du(s, ctx, &du).await;
        let avail = rynas_storage::overview::statvfs(
            &rynas_docker::under(&s.root, &l.volume).to_string_lossy(),
        )
        .map(|v| v.avail)
        .ok_or_else(|| format!("the free space of {volume} could not be read"));
        match (need, avail) {
            (Ok(None), _) => {}
            (Ok(Some(n)), Ok(a)) if n.saturating_add(n / 10) > a => {
                return Err(format!(
                    "not enough space on {volume}: the engine's folders hold {} MiB, {} MiB are free (10 % margin): nothing was changed",
                    n >> 20,
                    a >> 20
                ));
            }
            (Ok(Some(n)), Ok(a)) => ctx.log(&format!(
                "space: {} MiB to copy, {} MiB free on {volume}",
                n >> 20,
                a >> 20
            )),
            (Err(e), _) | (_, Err(e)) => space_unmeasured(ctx, &e, unmeasured_ok, "changed")?,
        }
    }
    s.drop_engine().await;
    let stopped = s
        .run(
            ctx,
            &systemctl("stop", &["docker.socket", "docker.service", "containerd.service"]),
        )
        .await;
    let stopped = match stopped {
        Ok(o) if o.success() => Ok(()),
        Ok(o) => Err(compose_error(&o.stderr)),
        Err(e) => Err(e),
    };
    if let Err(e) = stopped {
        // a unit that did not stop (a job timeout) can leave the others stopped already: the
        // engine starts again on its old folders, as after any other failure past this point
        ctx.log(&format!("stopping the engine failed: {e}; starting it again"));
        let started = match s.run(ctx, &systemctl("start", &ENGINE_UNITS_START)).await {
            Ok(o) if o.success() => Ok(()),
            Ok(o) => Err(compose_error(&o.stderr)),
            Err(e2) => Err(e2),
        };
        return Err(match started {
            Ok(()) => format!("stopping the engine failed: {e}. Nothing was moved; the engine runs on its old folders again"),
            Err(e2) => format!("stopping the engine failed: {e}; starting it again failed too: {e2} (systemctl start containerd docker)"),
        });
    }
    let moved = migrate_stopped(s, ctx, who, volume, &l, &copies).await;
    // started in every case: on the new folders after a success, on the old ones otherwise
    let started = s.run(ctx, &systemctl("start", &ENGINE_UNITS_START)).await;
    let started = match started {
        Ok(o) if o.success() => Ok(()),
        Ok(o) => Err(compose_error(&o.stderr)),
        Err(e) => Err(e),
    };
    match (moved, started) {
        (Ok(()), Ok(())) => {
            ctx.progress(100);
            ctx.log(&format!(
                "done: the old folders {old_data} and {old_ctd} are kept; delete them once the containers work"
            ));
            Ok(())
        }
        (Ok(()), Err(e)) => Err(format!(
            "the engine moved to {volume} but did not start: {e} (see journalctl -u docker)"
        )),
        (Err(e), Ok(())) => {
            ctx.log(&format!(
                "the move failed; the engine was started again on {old_data}"
            ));
            Err(format!(
                "{e}. The engine runs on its old folders again; the partial copy stays in {} and {} (delete it before trying again)",
                l.engine(),
                l.containerd()
            ))
        }
        (Err(e), Err(e2)) => Err(format!(
            "{e}; starting the engine again failed too: {e2} (systemctl start containerd docker)"
        )),
    }
}

/// The part of the migration that runs with the engine stopped.
async fn migrate_stopped(
    s: &Arc<DockerSvc>,
    ctx: &TaskCtx,
    who: &str,
    volume: &str,
    l: &Layout,
    copies: &[(String, String)],
) -> Result<(), String> {
    {
        let fs = s.fs(None);
        for p in l.subvolumes() {
            fs.make_subvolume(&p, &|m| ctx.log(m))?;
        }
    }
    ctx.progress(10);
    for (from, to) in copies {
        let c = copy_cmd(
            &rynas_docker::under(&s.root, from).to_string_lossy(),
            &rynas_docker::under(&s.root, to).to_string_lossy(),
        );
        let o = s.run(ctx, &c).await?;
        if !o.success() {
            return Err(format!(
                "copying {from} to {to} failed: {}",
                compose_error(&o.stderr)
            ));
        }
    }
    ctx.progress(80);
    let (cfg, who, log_ctx, vol) = (
        s.ops.config.clone(),
        who.to_string(),
        ctx.clone(),
        volume.to_string(),
    );
    tokio::task::spawn_blocking(move || {
        cfg.apply_update(
            &who,
            DOCKER_KEY,
            "Docker engine moved to the volume",
            &|m| log_ctx.log(m),
            |old| {
                let mut v: DockerSettings = old
                    .and_then(|v| serde_json::from_value(v).ok())
                    .unwrap_or_default();
                v.volume = Some(vol);
                serde_json::to_value(v).map(Some).map_err(|e| e.to_string())
            },
        )
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| e.to_string())?;
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// listings
// ---------------------------------------------------------------------------------------------

async fn containers(State(st): State<DkState>) -> Res<Json<Vec<ContainerSummary>>> {
    let s = dsvc(&st)?;
    let mut v: Vec<ContainerSummary> = s.containers().await?.into_iter().map(|x| x.c).collect();
    v.sort_by(|a, b| (&a.stack, &a.name).cmp(&(&b.stack, &b.name)));
    Ok(Json(v))
}

async fn stacks(State(st): State<DkState>) -> Res<Json<Vec<StackSummary>>> {
    Ok(Json(dsvc(&st)?.stacks().await?))
}

async fn images(State(st): State<DkState>) -> Res<Json<Vec<ImageSummary>>> {
    let s = dsvc(&st)?;
    let mut v = s.call(|e| async move { e.images().await }).await?;
    v.sort_by(|a, b| a.tags.first().cmp(&b.tags.first()));
    Ok(Json(v))
}

/// A command run outside a task (the image cleanup's preview): the test runner, nothing on a
/// dry system, else the system.
async fn run_quiet(s: &DockerSvc, cmd: &Cmd) -> Result<Option<CmdOutput>, String> {
    if s.exec_via_runner.load(Ordering::Relaxed) {
        let (r, c) = (s.runner.clone(), cmd.clone());
        return tokio::task::spawn_blocking(move || r.run(&c)).await.map_err(|e| e.to_string())?.map(Some);
    }
    if s.dry {
        return Ok(None);
    }
    cmd.run(None, None).await.map(Some).map_err(|e| format!("{}: {e}", cmd.display()))
}

/// The images every stack rynas runs names in its compose model (`docker compose config`):
/// a stack taken down has no containers but needs its images to start again. A service
/// with `build:` and no `image:` names the image compose builds (`<stack>-<service>`, the
/// older `<stack>_<service>` too). A read-only adopted stack's model is read from its
/// recorded files (reading changes nothing). A stack whose model cannot be read stops the
/// cleanup (its images are unknown). The models are read a few at a time (one `compose
/// config` per stack, each waiting on compose's own start-up: one after another, many stacks
/// would keep the preview of the cleanup waiting).
async fn stack_image_refs(s: &Arc<DockerSvc>, cs: Vec<Seen>) -> Res<Vec<String>> {
    let Some(l) = s.layout() else { return Ok(Vec::new()) };
    let (stacks, _) = s.summaries_blocking(cs).await?;
    let mut cmds = Vec::new();
    for st in stacks.iter().filter(|x| x.manager == StackManager::Rynas) {
        let cmd_of: Box<dyn Fn(ComposeAction) -> Cmd + Send + Sync> = match (stack_cmd_of(s, &st.name, &l), s.adopted_get(&st.name)) {
            (Ok((c, _)), _) => c,
            (Err(_), Some(ad)) if ad.read_only => Box::new(crate::docker_adopt::cmd_of(&s.root, &st.name, &ad)),
            (Err(e), _) => return Err(conflict(format!("stack {}: {e}: no image is removed", st.name))),
        };
        cmds.push((st.name.clone(), cmd_of(ComposeAction::Config)));
    }
    let width = std::thread::available_parallelism().map_or(2, |n| n.get()).clamp(2, 4);
    // in the stacks' order, so the first stack that cannot be read is the one reported
    let outs: Vec<(String, Result<Option<CmdOutput>, String>)> = stream::iter(cmds)
        .map(|(name, cmd)| async move {
            let out = run_quiet(s, &cmd).await;
            (name, out)
        })
        .buffered(width)
        .collect()
        .await;
    let mut refs = Vec::new();
    for (name, out) in outs {
        let Some(out) = out.map_err(Error::internal)? else { continue };
        if !out.success() {
            return Err(conflict(format!(
                "the compose files of stack {name} cannot be read ({}): no image is removed",
                compose_error(&out.stderr)
            )));
        }
        let svcs = parse_config(&out.stdout).map_err(|e| conflict(format!("stack {name}: {e}: no image is removed")))?;
        for x in svcs {
            match x.image {
                Some(i) => refs.push(i),
                None => refs.extend([format!("{name}-{}", x.name), format!("{name}_{}", x.name)]),
            }
        }
    }
    Ok(refs)
}

/// The images [`updates::removable_images`] finds now.
pub(crate) async fn removable_now(s: &Arc<DockerSvc>) -> Res<Vec<ImageSummary>> {
    let images = s.call(|e| async move { e.images().await }).await?;
    let cs = s.containers().await?;
    let used: BTreeSet<String> = cs.iter().map(|x| x.c.image_id.clone()).collect();
    let kept = match s.layout() {
        Some(l) => {
            let root = s.root.clone();
            tokio::task::spawn_blocking(move || snapshots::all_images(&root, &l)).await.map_err(Error::internal)?
        }
        None => BTreeSet::new(),
    };
    let refs = stack_image_refs(s, cs).await?;
    let mut v = updates::removable_images(&images, &used, &kept, &refs);
    v.sort_by_key(|i| std::cmp::Reverse(i.size_bytes));
    Ok(v)
}

/// Removes the images nothing needs ([`removable_now`]); the bytes freed. The image cleanup
/// the administrator asks for (`POST /docker/images/prune`, after its preview).
pub(crate) async fn prune_images(s: &Arc<DockerSvc>, ctx: &TaskCtx) -> Result<u64, String> {
    let v = removable_now(s).await.map_err(|e| e.2)?;
    if v.is_empty() {
        ctx.log("no unused image to remove");
        return Ok(0);
    }
    remove_images(s, ctx, &v).await
}

/// After an update: removes only the images it replaced, the ones the stack's services ran
/// `before` it that nothing needs now ([`removable_now`]) and that a registry holds (a
/// digest: they can be pulled again). Images built or loaded on this machine, those of other
/// compose projects and any other image the update did not replace stay; the image cleanup
/// removes them on request.
pub(crate) async fn prune_replaced(s: &Arc<DockerSvc>, ctx: &TaskCtx, before: &[ServiceImage]) -> Result<u64, String> {
    let v = replaced_images(removable_now(s).await.map_err(|e| e.2)?, before);
    if v.is_empty() {
        ctx.log("no image replaced by the update to remove");
        return Ok(0);
    }
    remove_images(s, ctx, &v).await
}

/// After snapshots of a stack are deleted (the retention after a new one, or by hand):
/// removes the images they recorded that nothing needs now ([`removable_now`]: no container,
/// stack or kept rollback point) and that a registry holds. A snapshot taken before an
/// update holds the images that update replaced, so [`prune_replaced`] leaves them; they go
/// here once the retention lets that rollback point go.
pub(crate) async fn prune_released(s: &Arc<DockerSvc>, ctx: &TaskCtx, gone: &[StackSnapshot]) -> Result<u64, String> {
    let released = released_images(gone);
    if released.is_empty() {
        return Ok(0);
    }
    let v = replaced_images(removable_now(s).await.map_err(|e| e.2)?, &released);
    if v.is_empty() {
        ctx.log("no image of the deleted snapshots to remove");
        return Ok(0);
    }
    remove_images(s, ctx, &v).await
}

/// [`prune_released`] whose trouble is only logged: the cleanup never fails the task that
/// deleted the snapshots.
async fn prune_released_logged(s: &Arc<DockerSvc>, ctx: &TaskCtx, gone: &[StackSnapshot]) {
    if let Err(e) = prune_released(s, ctx, gone).await {
        ctx.log(&format!("images of the deleted snapshots not removed: {e}"));
    }
}

/// [`prune_released`] in a task of its own, for snapshots deleted outside a task (by hand,
/// or the retention after a manual snapshot). Nothing starts when they held no image.
fn spawn_prune_released(s: &Arc<DockerSvc>, who: &str, gone: Vec<StackSnapshot>) {
    if released_images(&gone).is_empty() {
        return;
    }
    let s2 = s.clone();
    if let Err(e) = s.ops.tasks.spawn("docker.image-prune", who, move |ctx| async move {
        prune_released(&s2, &ctx, &gone).await.map(|_| ())
    }) {
        tracing::warn!("docker: images of the deleted snapshots not removed: {e:?}");
    }
}

/// The images the snapshots `gone` recorded.
fn released_images(gone: &[StackSnapshot]) -> Vec<ServiceImage> {
    gone.iter().flat_map(|g| g.images.iter().cloned()).filter(|i| !i.image_id.is_empty()).collect()
}

/// The removable images an update replaced: see [`prune_replaced`].
fn replaced_images(removable: Vec<ImageSummary>, before: &[ServiceImage]) -> Vec<ImageSummary> {
    let old: BTreeSet<&str> = before.iter().map(|i| i.image_id.as_str()).collect();
    removable.into_iter().filter(|i| old.contains(i.id.as_str()) && !i.digests.is_empty()).collect()
}

/// Removes `v`; the bytes freed. An image the engine refuses to remove (taken into use
/// meanwhile, several names) is logged and kept.
async fn remove_images(s: &Arc<DockerSvc>, ctx: &TaskCtx, v: &[ImageSummary]) -> Result<u64, String> {
    let mut freed = 0u64;
    for (n, i) in v.iter().enumerate() {
        if ctx.is_cancelled() {
            break;
        }
        let name = i.tags.first().or(i.digests.first()).cloned().unwrap_or_else(|| i.id.clone());
        let id = i.id.clone();
        match s.call(move |e| async move { e.remove_image(&id).await }).await {
            Ok(()) => {
                freed += i.size_bytes;
                ctx.log(&format!("removed {name} ({} MiB)", i.size_bytes >> 20));
            }
            Err(e) => ctx.log(&format!("{name}: kept ({})", e.2)),
        }
        ctx.progress(((n + 1) * 100 / v.len()) as u8);
    }
    ctx.log(&format!("{} MiB freed", freed >> 20));
    s.changed();
    Ok(freed)
}

async fn images_prune(
    State(st): State<DkState>,
    hd: HeaderMap,
    body: Result<Json<ImagePruneRequest>, JsonRejection>,
) -> Res<Response> {
    let (s, who) = (dsvc(&st)?, user(&hd)?);
    s.ops.admins.require_admin(&who, "Docker images")?;
    let Json(req) = body?;
    if req.dry_run {
        let images = removable_now(&s).await?;
        let bytes = images.iter().map(|i| i.size_bytes).sum();
        return Ok(Json(ImagePrunePlan { images, bytes }).into_response());
    }
    s.engine().await?;
    audit(&who, "image-prune", "-");
    let s2 = s.clone();
    let id = s
        .ops
        .tasks
        .spawn("docker.image-prune", &who, move |ctx| async move { prune_images(&s2, &ctx).await.map(|_| ()) })?;
    Ok(accepted(id))
}

async fn volumes(State(st): State<DkState>) -> Res<Json<Vec<VolumeSummary>>> {
    let s = dsvc(&st)?;
    // sizes from the cached `df` (a failure only leaves them out)
    let df = s.df().await.ok();
    Ok(Json(
        s.call(|e| async move { e.volumes(df.as_ref().map(|d| &d.volumes)).await })
            .await?,
    ))
}

async fn networks(State(st): State<DkState>) -> Res<Json<Vec<NetworkSummary>>> {
    let s = dsvc(&st)?;
    Ok(Json(s.call(|e| async move { e.networks().await }).await?))
}

async fn disk_usage(State(st): State<DkState>) -> Res<Json<DockerDiskUsage>> {
    let s = dsvc(&st)?;
    Ok(Json(s.df().await?.usage))
}

/// What rynas keeps of `docker system df`: the totals and the volume sizes (the full
/// answer, with every image and container, is dropped at once).
pub(crate) struct DfCache {
    pub(crate) usage: DockerDiskUsage,
    pub(crate) volumes: HashMap<String, (i64, i64)>,
}

/// Volumes no container (running or stopped) uses, by the engine's disk usage, without the
/// volumes of a stack rynas knows (Storage > Space lists them for review). `fresh` reads
/// `docker system df` again instead of the cached answer: what a removal checks right before
/// `docker volume rm`.
pub(crate) async fn unused_volume_names(s: &Arc<DockerSvc>, fresh: bool) -> Res<Vec<String>> {
    let df = if fresh { s.df_read().await? } else { s.df().await? };
    let vols = s.call(move |e| async move { e.volumes(Some(&df.volumes)).await }).await?;
    Ok(review_volumes(&vols, &s.known_stacks()))
}

/// The volumes a person may review for removal: no container uses them (the disk usage
/// says 0, not unknown) and they do not carry the compose project label of a stack rynas
/// knows (a rynas stack or an adopted one): a stopped and removed stack's data is still
/// its data.
pub(crate) fn review_volumes(vols: &[VolumeSummary], known: &BTreeSet<String>) -> Vec<String> {
    vols.iter()
        .filter(|v| v.in_use == Some(0))
        .filter(|v| !v.stack.as_ref().is_some_and(|p| known.contains(p)))
        .map(|v| v.name.clone())
        .collect()
}

impl DockerSvc {
    /// The stacks rynas knows: its stack folders and the adopted stacks.
    pub(crate) fn known_stacks(&self) -> BTreeSet<String> {
        let mut v = self.folders().0;
        v.extend(self.adopted.lock().unwrap().stacks.keys().cloned());
        v
    }
}

impl DockerSvc {
    /// `docker system df`, read at most once per [`DF_TTL`] (review 2026-11-07, M6): it walks
    /// every volume's files, takes seconds and spins up sleeping disks. Concurrent callers
    /// (the volumes list and the disk-usage card of one page load) share the first call;
    /// afterwards an older answer is returned at once and read again in the background, so
    /// a page never waits for it again.
    pub(crate) async fn df(self: &Arc<Self>) -> Res<Arc<DfCache>> {
        let mut g = self.df_cache.lock().await;
        // any age: only shown (sizes), and a failed background read drops it (engine gone);
        // waiting for it again after a while cost a Docker page 7 s on a two-core NAS
        if let Some((t, d)) = g.as_ref() {
            if t.elapsed() >= DF_TTL && !self.df_refreshing.swap(true, Ordering::AcqRel) {
                let s = self.clone();
                tokio::spawn(async move {
                    let s2 = s.clone();
                    let _unflag = OnDrop(Some(move || s2.df_refreshing.store(false, Ordering::Release)));
                    match s.df_read().await {
                        Ok(d) => *s.df_cache.lock().await = Some((Instant::now(), d)),
                        // the engine stopped: the next call asks it again and reports it
                        Err(_) => *s.df_cache.lock().await = None,
                    }
                });
            }
            return Ok(d.clone());
        }
        let d = self.df_read().await?;
        *g = Some((Instant::now(), d.clone()));
        Ok(d)
    }

    pub(crate) async fn df_read(&self) -> Res<Arc<DfCache>> {
        let df = self.call(|e| async move { e.df().await }).await?;
        Ok(Arc::new(DfCache {
            usage: model::disk_usage_of(&df),
            volumes: model::df_volumes(&df),
        }))
    }
}

async fn stats_get(State(st): State<DkState>) -> Res<Response> {
    let s = dsvc(&st)?;
    if let Some(j) = s.latest_stats() {
        return Ok(([("content-type", "application/json")], j.to_string()).into_response());
    }
    // nobody listened yet: one sample now (CPU needs two: 0 % until the next)
    let cs = s.containers().await?;
    let sample = sample_once(&mut stats::Sampler::new(crate::cgroup::host_tree()), &cs);
    Ok(Json(sample).into_response())
}

// ---------------------------------------------------------------------------------------------
// containers: actions and logs
// ---------------------------------------------------------------------------------------------

/// Resolves a route's container reference (id, id prefix of 12+, or name).
async fn resolve(s: &DockerSvc, r: &str) -> Res<ContainerSummary> {
    if !valid_container_ref(r) {
        return Err(Error::bad_request("invalid container reference"));
    }
    let cs = s.containers().await?;
    if let Some(c) = cs.iter().find(|x| x.c.id == r || x.c.name == r) {
        return Ok(c.c.clone());
    }
    let pre: Vec<&Seen> = if r.len() >= 12 {
        cs.iter().filter(|x| x.c.id.starts_with(r)).collect()
    } else {
        Vec::new()
    };
    match pre.as_slice() {
        [one] => Ok(one.c.clone()),
        [] => Err(Error::not_found(format!("no container {r}"))),
        _ => Err(Error::bad_request(format!(
            "{r} matches several containers"
        ))),
    }
}

async fn container_action(
    State(st): State<DkState>,
    hd: HeaderMap,
    UrlPath((r, action)): UrlPath<(String, String)>,
) -> Res<Response> {
    let (s, who) = (dsvc(&st)?, user(&hd)?);
    s.ops.admins.require_admin(&who, "Docker containers")?;
    if !matches!(action.as_str(), "start" | "stop" | "restart") {
        return Err(Error::not_found("no such container action"));
    }
    let c = resolve(&s, &r).await?;
    audit(&who, &format!("container.{action}"), &c.name);
    let s2 = s.clone();
    let id = s.ops.tasks.spawn(
        &format!("docker.container.{action}"),
        &who,
        move |ctx| async move {
            ctx.log(&format!(
                "{action} container {} ({})",
                c.name,
                &c.id[..c.id.len().min(12)]
            ));
            let r = if s2.dry {
                ctx.log("(dry system: not done)");
                Ok(())
            } else {
                let e = s2.engine().await.map_err(|e| e.2)?;
                match action.as_str() {
                    "start" => e.start(&c.id).await,
                    "stop" => e.stop(&c.id).await,
                    _ => e.restart(&c.id).await,
                }
                .map_err(|e| e.to_string())
            };
            s2.changed();
            r
        },
    )?;
    Ok(accepted(id))
}

#[derive(Deserialize, Default)]
struct LogQuery {
    tail: Option<u32>,
    timestamps: Option<String>,
}

fn flag(v: &Option<String>) -> bool {
    matches!(v.as_deref(), Some("1" | "true"))
}

/// The last lines of a container's log (`?tail=N`, default 200, max 5000;
/// `?timestamps=1`).
async fn logs(
    State(st): State<DkState>,
    hd: HeaderMap,
    UrlPath(r): UrlPath<String>,
    Query(q): Query<LogQuery>,
) -> Res<Json<Vec<LogLine>>> {
    let (s, who) = (dsvc(&st)?, user(&hd)?);
    s.ops.admins.require_admin(&who, "Docker logs")?;
    let c = resolve(&s, &r).await?;
    let e = s.engine().await?;
    let mut st = Box::pin(e.logs(&c.id, q.tail.unwrap_or(200), false, flag(&q.timestamps)));
    let mut out = Vec::new();
    while let Some(l) = st.next().await {
        out.push(l.map_err(Error::from)?);
    }
    Ok(Json(out))
}

/// SSE: the last `tail` lines (default 100), then new lines as they come (`log`, data
/// `LogLine`); `end` (data `{}`) when the container stops logging.
async fn logs_stream(
    State(st): State<DkState>,
    hd: HeaderMap,
    UrlPath(r): UrlPath<String>,
    Query(q): Query<LogQuery>,
) -> Res<Sse<impl Stream<Item = Result<Event, Infallible>>>> {
    let (s, who) = (dsvc(&st)?, user(&hd)?);
    s.ops.admins.require_admin(&who, "Docker logs")?;
    let c = resolve(&s, &r).await?;
    let e = s.engine().await?;
    let lines = e
        .logs(&c.id, q.tail.unwrap_or(100), true, flag(&q.timestamps))
        .map(|l| match l {
            Ok(l) => Ok(Event::default()
                .event("log")
                .data(serde_json::to_string(&l).unwrap_or_default())),
            Err(e) => Ok(Event::default()
                .event("error")
                .data(serde_json::json!({"message": e.to_string()}).to_string())),
        });
    let end = stream::once(async { Ok(Event::default().event("end").data("{}")) });
    Ok(Sse::new(lines.chain(end)).keep_alive(KeepAlive::new().interval(Duration::from_secs(15))))
}

// ---------------------------------------------------------------------------------------------
// stacks
// ---------------------------------------------------------------------------------------------

impl DockerSvc {
    /// Validates compose files with `docker compose config` (read-only): `compose`/`env`
    /// are written to a scratch folder, relative paths resolve against `dir`.
    ///
    /// The text comes from an administrator but compose runs as root, so the run is kept
    /// narrow (review 2026-11-07, M1): at most [`rynas_docker::stacks::MAX_FILE`] each, a
    /// top-level `include:` is refused (it reads, or downloads, other compose files),
    /// services' `env_file:` are not read (`--no-env-resolution`: a root file never ends up
    /// in the error text), 30 s timeout, the scratch files are `0600` in rynasd's state and
    /// removed afterwards; `config` writes nothing in the project folder.
    pub(crate) async fn validate(
        &self,
        project: &str,
        dir: &str,
        compose: &str,
        env: &str,
        volume: &str,
    ) -> Res<StackValidation> {
        self.validate_with(project, dir, compose, env, volume, &Extra::default())
            .await
    }

    /// [`DockerSvc::validate`] with the other files of an adopted stack: more `-f` files
    /// and `--env-file` files after the edited ones, and its profiles.
    pub(crate) async fn validate_with(
        &self,
        project: &str,
        dir: &str,
        compose: &str,
        env: &str,
        volume: &str,
        extra: &Extra,
    ) -> Res<StackValidation> {
        let f = self.facts(false).await;
        if !f.installed {
            return Err(not_installed());
        }
        if f.compose_version.is_none() {
            return Err(Error::new(
                StatusCode::SERVICE_UNAVAILABLE,
                error_codes::TOOL_MISSING,
                "the docker compose plugin is not installed".into(),
            ));
        }
        let max = rynas_docker::stacks::MAX_FILE;
        if compose.len() > max || env.len() > max {
            return Err(Error::invalid(
                if compose.len() > max { "compose" } else { "env" },
                format!("at most {} KiB", max >> 10),
            ));
        }
        if let Some(e) = refused_compose_keys(compose) {
            return Ok(StackValidation {
                ok: false,
                error: Some(e),
                ..Default::default()
            });
        }
        // two validations of the same millisecond never share (and remove) one folder
        static SCRATCH_SEQ: AtomicU64 = AtomicU64::new(0);
        let scratch = self.state_dir.join(format!(
            "validate-{}-{}-{}",
            std::process::id(),
            now_ms(),
            SCRATCH_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&scratch).map_err(Error::internal)?;
        let _ = std::fs::set_permissions(&scratch, std::os::unix::fs::PermissionsExt::from_mode(0o700));
        let cf = scratch.join("compose.yaml");
        let ef = scratch.join(".env");
        let w = crate::tls::write_atomic(&cf, compose.as_bytes(), 0o600, None)
            .and_then(|_| crate::tls::write_atomic(&ef, env.as_bytes(), 0o600, None));
        if let Err(e) = w {
            let _ = std::fs::remove_dir_all(&scratch);
            return Err(Error::internal(e));
        }
        let real = |v: &[String]| -> Vec<String> {
            v.iter()
                .map(|p| rynas_docker::under(&self.root, p).to_string_lossy().into_owned())
                .collect()
        };
        let mut files = vec![cf.to_string_lossy().into_owned()];
        files.extend(real(&extra.files));
        let mut envs = vec![ef.to_string_lossy().into_owned()];
        envs.extend(real(&extra.env_files));
        let cmd = |narrow: bool| {
            let c = rynas_docker::stacks::compose_cmd_files(
                project,
                &rynas_docker::under(&self.root, dir).to_string_lossy(),
                &files,
                &envs,
                &extra.profiles,
                ComposeAction::Config,
            );
            if narrow { c.arg("--no-env-resolution") } else { c }
        };
        let mut out = cmd(true).run(None, None).await;
        if out
            .as_ref()
            .is_ok_and(|o| !o.success() && o.stderr.contains("--no-env-resolution"))
        {
            // compose older than 2.24 (2024): no such flag
            tracing::info!("docker compose has no --no-env-resolution: validating without it");
            out = cmd(false).run(None, None).await;
        }
        let _ = std::fs::remove_dir_all(&scratch);
        let out = out.map_err(|e| Error::internal(format!("docker compose config: {e}")))?;
        if !out.success() {
            return Ok(StackValidation {
                ok: false,
                error: Some(compose_error(&out.stderr)),
                ..Default::default()
            });
        }
        let services = parse_config(&out.stdout).map_err(Error::internal)?;
        let used = match self.containers().await {
            Ok(cs) => rynas_docker::stacks::used_ports(
                cs.iter()
                    .flat_map(|s| s.c.ports.iter().map(move |p| (&s.c.stack, p))),
                Some(project),
            ),
            Err(_) => BTreeSet::new(),
        };
        let root = self.root.clone();
        Ok(rynas_docker::stacks::validation(
            &services,
            volume,
            &used,
            &move |p| rynas_docker::under(&root, p).exists(),
        ))
    }

    /// The layout for a new stack: the request's volume or the applied one.
    /// The system volume's folder is made ready first (D-ROOTVOL: a subvolume and a mount
    /// the first time), off the async threads; its failure is the answer.
    async fn layout_for(self: &Arc<Self>, volume: Option<&str>) -> Res<Layout> {
        match volume {
            Some(v) => {
                check_volume(v)?;
                if v == rynas_api_types::storage::SYSTEM_VOLUME {
                    let (s, label) = (self.clone(), v.to_string());
                    tokio::task::spawn_blocking(move || {
                        s.ready_volume(&label, &|m| tracing::info!("system volume: {m}"))
                    })
                    .await
                    .map_err(Error::internal)?
                    .map_err(|e| {
                        Error::new(
                            StatusCode::CONFLICT,
                            error_codes::CONFLICT,
                            format!("the system volume is not ready: {e}"),
                        )
                    })?;
                }
                Ok(Layout::of_label(v))
            }
            None => self.layout().ok_or_else(|| {
                Error::invalid("volume", "choose a volume for Docker first (settings)")
            }),
        }
    }
}

/// The other files of an adopted stack for a validation (system paths).
#[derive(Debug, Clone, Default)]
pub(crate) struct Extra {
    pub files: Vec<String>,
    pub env_files: Vec<String>,
    pub profiles: Vec<String>,
}

/// Compose features a validation refuses before running compose: a top-level `include:`
/// (reads or downloads other compose files as root), found by parsing the YAML, so every
/// way of writing the key counts (flow and JSON style, indented, quoted, tagged, explicit,
/// merged). A text that does not parse is refused when `include` followed by a colon
/// appears anywhere (compose would not read it anyway).
fn refused_compose_keys(compose: &str) -> Option<String> {
    rynas_apps::compose::has_top_level_key(compose, "include")
        .unwrap_or_else(|_| mentions_include_key(compose))
        .then(|| "include: is not supported in a rynas stack (put the services in this file)".into())
}

/// `include`, maybe quoted, then blanks and a colon, anywhere but in a comment line.
fn mentions_include_key(text: &str) -> bool {
    text.lines().filter(|l| !l.trim_start().starts_with('#')).any(|l| {
        l.match_indices("include").any(|(i, w)| {
            let rest = l[i + w.len()..].trim_start_matches(['"', '\'']);
            rest.trim_start().starts_with(':')
        })
    })
}

async fn stack_create(
    State(st): State<DkState>,
    hd: HeaderMap,
    body: Result<Json<CreateStackRequest>, JsonRejection>,
) -> Res<Response> {
    let (s, who) = (dsvc(&st)?, user(&hd)?);
    s.ops.admins.require_admin(&who, "Docker stacks")?;
    let Json(req) = body?;
    rynas_docker::stacks::check_name(&req.name)?;
    let l = s.layout_for(req.volume.as_deref()).await?;
    if s.adopted_get(&req.name).is_some() {
        return Err(Error::new(
            StatusCode::CONFLICT,
            error_codes::ALREADY_EXISTS,
            format!("{} is an adopted stack", req.name),
        ));
    }
    // a compose project of that name that exists only as containers (another tool, another
    // folder, a stack folder deleted by hand): `compose -p <name> up` would take its
    // containers over for the new file's services. Unknown while the engine does not answer
    // (not installed, stopped): the folder is made as before.
    if let Ok(cs) = s.containers().await
        && cs.iter().any(|c| c.c.stack.as_deref() == Some(req.name.as_str()))
    {
        return Err(Error::new(
            StatusCode::CONFLICT,
            error_codes::ALREADY_EXISTS,
            format!("containers of a compose project named {} exist: choose another name, or remove that project first", req.name),
        )
        .field("name"));
    }
    let _busy = s.take_busy(&req.name)?;
    let validation = s
        .validate(
            &req.name,
            &l.stack(&req.name),
            &req.compose,
            &req.env,
            &l.volume,
        )
        .await?;
    if !validation.ok {
        return Err(Error::invalid(
            "compose",
            validation.error.clone().unwrap_or_default(),
        ));
    }
    audit(&who, "stack.create", &req.name);
    let (s2, l2, r2) = (s.clone(), l.clone(), req.clone());
    let path = tokio::task::spawn_blocking(move || {
        // the account first: the folder and its files are made with its owner
        let owner = s2
            .ensure_apps_account_blocking(&|m| tracing::info!("docker: {m}"))
            .map_err(Error::internal)?;
        s2.fs(owner)
            .create_stack(&l2, &r2.name, &r2.compose, &r2.env, &r2.files, &|m| {
                tracing::info!("docker: {m}")
            })
            .map_err(Error::from)
    })
    .await
    .map_err(Error::internal)??;
    drop(_busy);
    s.changed();
    let task_id = if req.start {
        Some(start_compose(
            &s,
            &who,
            &req.name,
            l,
            StackOp::Compose(ComposeAction::Up),
        )?)
    } else {
        None
    };
    let body = StackCreated {
        name: req.name.clone(),
        path,
        task_id,
        validation,
    };
    Ok(crate::error::created(
        "/api/v1/docker/stacks",
        &req.name,
        body,
    ))
}

async fn stack_validate(
    State(st): State<DkState>,
    body: Result<Json<ValidateStackRequest>, JsonRejection>,
) -> Res<Json<StackValidation>> {
    let s = dsvc(&st)?;
    let Json(req) = body?;
    let name = req.name.clone().unwrap_or_else(|| "new-stack".into());
    rynas_docker::stacks::check_name(&name)?;
    let l = s.layout_for(None).await?;
    Ok(Json(
        s.validate(&name, &l.stack(&name), &req.compose, &req.env, &l.volume)
            .await?,
    ))
}

/// `POST /v1/docker/convert-run`: a `docker run` command line as a compose file (text only:
/// nothing runs).
async fn convert_run(
    State(st): State<DkState>,
    hd: HeaderMap,
    body: Result<Json<rynas_api_types::docker::ConvertRunRequest>, JsonRejection>,
) -> Res<Json<rynas_api_types::docker::ConvertRunResult>> {
    let (s, who) = (dsvc(&st)?, user(&hd)?);
    s.ops.admins.require_admin(&who, "Docker stacks")?;
    let Json(req) = body?;
    if req.command.len() > 64 * 1024 {
        return Err(Error::invalid("command", "the command line is too long"));
    }
    let c = rynas_docker::run::convert(&req.command).map_err(|e| Error::invalid("command", e))?;
    Ok(Json(rynas_api_types::docker::ConvertRunResult {
        compose: c.compose,
        name: c.name,
        ignored: c.ignored,
        config_error: None,
    }))
}

#[derive(Debug, serde::Deserialize)]
struct ImageQuery {
    #[serde(default)]
    q: String,
    #[serde(default)]
    image: String,
}

fn registry_err(e: rynas_docker::registry::RegistryError) -> Error {
    Error::invalid("image", e.to_string())
}

/// `GET /v1/docker/images/search?q=`: Docker Hub's search through the engine, 25 results.
async fn image_search(
    State(st): State<DkState>,
    hd: HeaderMap,
    Query(q): Query<ImageQuery>,
) -> Res<Json<Vec<rynas_api_types::docker::ImageSearchHit>>> {
    let (s, who) = (dsvc(&st)?, user(&hd)?);
    s.ops.admins.require_admin(&who, "Docker stacks")?;
    let term = q.q.trim().to_string();
    if term.is_empty() || term.len() > 100 || term.chars().any(char::is_control) {
        return Err(Error::invalid("q", "a search of 1 to 100 characters"));
    }
    let hits = s.call(move |e| async move { e.search_images(&term, 25).await }).await?;
    Ok(Json(
        hits.into_iter()
            .filter_map(|h| {
                Some(rynas_api_types::docker::ImageSearchHit {
                    name: h.name?,
                    description: h.description.unwrap_or_default(),
                    stars: h.star_count.unwrap_or(0).max(0) as u64,
                    official: h.is_official.unwrap_or(false),
                })
            })
            .collect(),
    ))
}

/// `GET /v1/docker/images/tags?image=`: the tags of a repository, newest version first.
async fn image_tags(
    State(st): State<DkState>,
    hd: HeaderMap,
    Query(q): Query<ImageQuery>,
) -> Res<Json<Vec<String>>> {
    let (s, who) = (dsvc(&st)?, user(&hd)?);
    s.ops.admins.require_admin(&who, "Docker stacks")?;
    if !rynas_api_types::docker::valid_image_ref(&q.image) {
        return Err(Error::invalid("image", "not an image name"));
    }
    let reg = rynas_docker::registry::Registry::new().map_err(Error::internal)?;
    Ok(Json(reg.tags(&q.image).await.map_err(registry_err)?))
}

/// `POST /v1/docker/images/compose`: a compose file for one image, from the configuration
/// its registry gives (ports, volumes); the image alone when that cannot be read.
async fn image_compose(
    State(st): State<DkState>,
    hd: HeaderMap,
    body: Result<Json<rynas_api_types::docker::ImageComposeRequest>, JsonRejection>,
) -> Res<Json<rynas_api_types::docker::ConvertRunResult>> {
    let (s, who) = (dsvc(&st)?, user(&hd)?);
    s.ops.admins.require_admin(&who, "Docker stacks")?;
    let Json(req) = body?;
    let image = req.image.trim().to_string();
    if !rynas_api_types::docker::valid_image_ref(&image) {
        return Err(Error::invalid("image", "not an image name"));
    }
    let reg = rynas_docker::registry::Registry::new().map_err(Error::internal)?;
    let (cfg, config_error) = match reg.config(&image).await {
        Ok(c) => (Some(c), None),
        Err(e) => (None, Some(e.to_string())),
    };
    let c = rynas_docker::run::from_image(&image, cfg.as_ref());
    Ok(Json(rynas_api_types::docker::ConvertRunResult {
        compose: c.compose,
        name: c.name,
        ignored: c.ignored,
        config_error,
    }))
}

async fn stack_get(
    State(st): State<DkState>,
    UrlPath(name): UrlPath<String>,
) -> Res<Json<StackDetail>> {
    let s = dsvc(&st)?;
    if !valid_stack_name(&name) {
        return Err(Error::bad_request("invalid stack name"));
    }
    let cs = s.containers().await?;
    let l = s.layout();
    let (summaries, cs) = s.summaries_blocking(cs).await?;
    let summary = summaries
        .into_iter()
        .find(|x| x.name == name)
        .ok_or_else(|| Error::not_found(format!("no stack {name}")))?;
    let snapshots = match (l, summary.manager) {
        (Some(l), StackManager::Rynas) if summary.adopted.is_none() => {
            // up to 50 metadata files on the stacks volume: off the event-loop thread
            let (root, n2) = (s.root.clone(), name.clone());
            tokio::task::spawn_blocking(move || snapshots::list(&root, &l, &n2))
                .await
                .map_err(Error::internal)?
        }
        _ => Vec::new(),
    };
    let containers = cs
        .into_iter()
        .filter(|x| x.c.stack.as_deref() == Some(name.as_str()))
        .map(|x| x.c)
        .collect();
    Ok(Json(StackDetail {
        summary,
        containers,
        snapshots,
    }))
}

async fn stack_files_get(
    State(st): State<DkState>,
    hd: HeaderMap,
    UrlPath(name): UrlPath<String>,
) -> Res<Json<StackFiles>> {
    let (s, who) = (dsvc(&st)?, user(&hd)?);
    // .env holds secrets
    s.ops.admins.require_admin(&who, "Docker stack files")?;
    if valid_stack_name(&name)
        && let Some(a) = s.adopted_get(&name)
    {
        let root = s.root.clone();
        return Ok(Json(
            tokio::task::spawn_blocking(move || crate::docker_adopt::read_files(&root, &a))
                .await
                .map_err(Error::internal)??,
        ));
    }
    let l = s.managed(&name).await?;
    let s2 = s.clone();
    let mut f = tokio::task::spawn_blocking(move || s2.fs(None).read_files(&l, &name))
        .await
        .map_err(Error::internal)??;
    f.hash = rynas_docker::adopt::editor_hash(&f.compose_file, &f.compose, &f.env);
    Ok(Json(f))
}

async fn stack_files_put(
    State(st): State<DkState>,
    hd: HeaderMap,
    UrlPath(name): UrlPath<String>,
    body: Result<Json<StackFiles>, JsonRejection>,
) -> Res<Json<StackValidation>> {
    let (s, who) = (dsvc(&st)?, user(&hd)?);
    s.ops.admins.require_admin(&who, "Docker stack files")?;
    let Json(req) = body?;
    let l = s.managed(&name).await?;
    if let Some(a) = s.adopted_get(&name) {
        return crate::docker_adopt::write_files(&s, &who, &name, a, l, req)
            .await
            .map(Json);
    }
    let _busy = s.take_busy(&name)?;
    if !req.hash.is_empty() {
        let (s2, l2, n2) = (s.clone(), l.clone(), name.clone());
        let now = tokio::task::spawn_blocking(move || s2.fs(None).read_files(&l2, &n2))
            .await
            .map_err(Error::internal)??;
        if rynas_docker::adopt::editor_hash(&now.compose_file, &now.compose, &now.env) != req.hash
        {
            return Err(crate::docker_adopt::changed_on_disk());
        }
    }
    let v = s
        .validate(&name, &l.stack(&name), &req.compose, &req.env, &l.volume)
        .await?;
    if !v.ok {
        return Err(Error::invalid(
            "compose",
            v.error.clone().unwrap_or_default(),
        ));
    }
    audit(&who, "stack.edit", &name);
    let s2 = s.clone();
    tokio::task::spawn_blocking(move || {
        let owner = s2
            .ensure_apps_account_blocking(&|m| tracing::info!("docker: {m}"))
            .map_err(Error::internal)?;
        s2.fs(owner)
            .write_files(&l, &name, &req.compose, &req.env)
            .map_err(Error::from)
    })
    .await
    .map_err(Error::internal)??;
    s.changed();
    Ok(Json(v))
}

/// What a stack task does.
#[derive(Debug, Clone)]
pub(crate) enum StackOp {
    Compose(ComposeAction),
    /// Snapshot (optional), pull, up -d; rolled back on failure.
    Update {
        snapshot: bool,
        stop_first: bool,
    },
    /// Snapshot (optional) and pull only.
    Pull {
        snapshot: bool,
        stop_first: bool,
    },
    Remove {
        delete_files: bool,
    },
    Rollback {
        snapshot: String,
    },
}

impl StackOp {
    fn task(&self) -> String {
        match self {
            StackOp::Compose(a) => format!("docker.stack.{}", a.as_str()),
            StackOp::Update { .. } => "docker.stack.update".into(),
            StackOp::Pull { .. } => "docker.stack.pull".into(),
            StackOp::Remove { .. } => "docker.stack.remove".into(),
            StackOp::Rollback { .. } => "docker.stack.rollback".into(),
        }
    }
}

pub(crate) fn start_compose(s: &Arc<DockerSvc>, who: &str, name: &str, l: Layout, op: StackOp) -> Res<String> {
    let guard = mark_busy(s, name)?;
    let (s2, n2) = (s.clone(), name.to_string());
    let update = matches!(op, StackOp::Update { .. });
    let id = s.ops.tasks.spawn(&op.task(), who, move |ctx| async move {
        let _guard = guard;
        let before = if update { current_images(&s2, &n2).await } else { Vec::new() };
        stack_task(&s2, &ctx, &n2, &l, op).await?;
        // after an update the images it replaced go once nothing needs them (the snapshot
        // taken before it keeps the old ones for a rollback)
        if update {
            drop(_guard);
            if let Err(e) = prune_replaced(&s2, &ctx, &before).await {
                ctx.log(&format!("replaced images not removed: {e}"));
            }
        }
        Ok(())
    })?;
    Ok(id)
}

/// Runs one compose action of a rynas stack.
pub(crate) async fn compose(
    s: &DockerSvc,
    ctx: &TaskCtx,
    name: &str,
    l: &Layout,
    a: ComposeAction,
) -> Result<(), String> {
    compose_for(s, ctx, name, l, a, &[]).await
}

/// A compose pull with JSON progress: its events become a few task log lines
/// ([`rynas_docker::stacks::PullProgress`]) instead of hundreds of repeated layer states; a
/// failure keeps compose's own message.
async fn pull_with_progress(ctx: &TaskCtx, cmd: &Cmd) -> Result<CmdOutput, String> {
    ctx.log(&format!("$ {}", cmd.display()));
    let progress = std::sync::Mutex::new(rynas_docker::stacks::PullProgress::default());
    let sink = |l: &str| {
        let line = progress.lock().unwrap().feed(l);
        if let Some(line) = line {
            ctx.log(&line);
        }
    };
    match cmd.run_checked(Some(ctx.token()), Some(&sink)).await {
        Ok(o) => Ok(o),
        Err(rynas_tasks::CmdError::Failed(o)) => Err(format!(
            "{}: exit code {}: {}",
            cmd.display(),
            o.code.map_or_else(|| "?".to_string(), |c| c.to_string()),
            rynas_docker::stacks::compose_error(&o.stderr)
        )),
        Err(e) => Err(format!("{}: {e}", cmd.display())),
    }
}

/// The same for some services only (`pull <svc…>`, `up <svc…>`); empty: the whole stack.
pub(crate) async fn compose_for(
    s: &DockerSvc,
    ctx: &TaskCtx,
    name: &str,
    l: &Layout,
    a: ComposeAction,
    services: &[String],
) -> Result<(), String> {
    let (cmd_of, own_file) = stack_cmd_of(s, name, l)?;
    if matches!(a, ComposeAction::Up | ComposeAction::Create) {
        prepare_up(s, ctx, cmd_of(ComposeAction::Config), own_file.then_some(l)).await?;
    }
    // `--` keeps a service name from being read as an option
    let cmd = if services.is_empty() {
        cmd_of(a)
    } else {
        cmd_of(a).arg("--").args(services)
    };
    let out = s.run(ctx, &cmd).await?;
    // a failing pull or up must fail the task (and trigger the update's rollback)
    if !out.success() {
        return Err(format!(
            "docker compose {} failed: {}",
            a.as_str(),
            compose_error(&out.stderr)
        ));
    }
    Ok(())
}

/// The compose command builder of a rynas stack, and whether the stack has its own compose
/// file in its folder (`false`: adopted read-write).
#[allow(clippy::type_complexity)]
fn stack_cmd_of(
    s: &DockerSvc,
    name: &str,
    l: &Layout,
) -> Result<(Box<dyn Fn(ComposeAction) -> Cmd + Send + Sync>, bool), String> {
    let native = rynas_docker::under(&s.root, &l.stack(name));
    match (rynas_docker::stacks::find_compose(&native), s.adopted_get(name)) {
        // moved here and still adopted: its record names files, env files or profiles the
        // folder alone does not tell
        (Some(_), Some(ad)) if !ad.read_only && ad.dir == l.stack(name) => {
            Ok((Box::new(crate::docker_adopt::cmd_of(&s.root, name, &ad)), true))
        }
        (Some(file), _) => {
            let (dir_s, n) = (native.to_string_lossy().into_owned(), name.to_string());
            Ok((
                Box::new(move |a| {
                    rynas_docker::stacks::native_cmd(&n, &native, a)
                        .unwrap_or_else(|| compose_cmd(&n, &dir_s, file, None, a))
                }),
                true,
            ))
        }
        (None, Some(ad)) => {
            if ad.read_only {
                return Err(format!(
                    "stack {name} is adopted read-only: Portainer manages its files"
                ));
            }
            Ok((Box::new(crate::docker_adopt::cmd_of(&s.root, name, &ad)), false))
        }
        (None, None) => Err(format!("stack {name} has no compose file")),
    }
}

/// The services of a rynas stack and their image references, from `docker compose config`.
pub(crate) async fn stack_services(
    s: &DockerSvc,
    ctx: &TaskCtx,
    name: &str,
    l: &Layout,
) -> Result<Vec<(String, Option<String>)>, String> {
    let (cmd_of, _) = stack_cmd_of(s, name, l)?;
    let out = s.run(ctx, &cmd_of(ComposeAction::Config)).await?;
    if !out.success() {
        return Err(format!(
            "the compose files are not valid: {}",
            compose_error(&out.stderr)
        ));
    }
    Ok(parse_config(&out.stdout)?
        .into_iter()
        .map(|svc| (svc.name, svc.image))
        .collect())
}

/// Before `up`: the `docker-apps` account, and the missing bind folders below the volume
/// created with its owner (Docker would make them as root); binds outside the volume are
/// warned about. `l`: `None` for an adopted stack (its folders are left as they are: a
/// missing bind folder is only logged).
async fn prepare_up(
    s: &DockerSvc,
    ctx: &TaskCtx,
    cmd: Cmd,
    l: Option<&Layout>,
) -> Result<(), String> {
    let Some(l) = l else {
        let out = s.run(ctx, &cmd).await?;
        if !out.success() {
            return Err(format!(
                "the compose files are not valid: {}",
                compose_error(&out.stderr)
            ));
        }
        if let Ok(services) = parse_config(&out.stdout) {
            for b in services.iter().flat_map(|s| s.binds.iter()) {
                if !rynas_docker::under(&s.root, &b.source).exists() {
                    ctx.log(&format!(
                        "note: bind folder {} of {} does not exist (compose creates it as root)",
                        b.source, b.service
                    ));
                }
            }
        }
        return Ok(());
    };
    let owner = s.ensure_apps_account(ctx).await?;
    let out = if s.exec_via_runner.load(Ordering::Relaxed) {
        s.run(ctx, &cmd).await?
    } else {
        cmd.run(Some(ctx.token()), None)
            .await
            .map_err(|e| e.to_string())?
    };
    if !out.success() {
        return Err(format!(
            "the compose file is not valid: {}",
            compose_error(&out.stderr)
        ));
    }
    let services = parse_config(&out.stdout)?;
    let binds: Vec<_> = services.iter().flat_map(|s| s.binds.clone()).collect();
    for b in &binds {
        if !rynas_docker::stacks::is_below(&b.source, &l.volume) {
            ctx.log(&format!(
                "warning: service {} binds {} outside the volume {}",
                b.service, b.source, l.volume
            ));
        }
    }
    let fs = s.fs(owner);
    fs.create_bind_dirs(&binds, &l.volume, &|m| ctx.log(m))?;
    Ok(())
}

/// Whether a stack is down because somebody stopped it, took it down or never started it
/// ([`rynas_docker::health::stopped_on_purpose`] for every container; none is left after a
/// `down`). `false` when something of it runs, when a container crashed or could not start,
/// and when the engine does not answer.
pub(crate) async fn stopped_by_owner(s: &DockerSvc, stack: &str) -> bool {
    let Ok(e) = s.engine().await else {
        return false;
    };
    let Ok(cs) = e.containers().await else {
        return false;
    };
    for x in cs.iter().filter(|x| x.c.stack.as_deref() == Some(stack)) {
        if !matches!(x.c.state, ContainerState::Created | ContainerState::Exited) {
            return false;
        }
        match e.container_rest(&x.c.id).await {
            Ok(r) if rynas_docker::health::stopped_on_purpose(&r) => {}
            _ => return false,
        }
    }
    true
}

/// How an update by hand brings the new version up: `up`, or only its containers for a stack
/// its owner stopped ([`stopped_by_owner`]), which stays stopped and starts on the new
/// version when its owner starts it. One a failed automatic update left down comes up.
pub(crate) async fn up_or_create(s: &DockerSvc, ctx: &TaskCtx, stack: &str) -> ComposeAction {
    let left_down = crate::docker_auto::left_down(&s.auto.lock().unwrap(), stack);
    if !left_down && stopped_by_owner(s, stack).await {
        ctx.log(&format!("{stack} is stopped: it is updated and stays stopped"));
        ComposeAction::Create
    } else {
        ComposeAction::Up
    }
}

/// The images the stack's services run now.
pub(crate) async fn current_images(s: &DockerSvc, name: &str) -> Vec<ServiceImage> {
    let Ok(e) = s.engine().await else {
        return Vec::new();
    };
    let (cs, imgs) = tokio::join!(e.containers(), e.images());
    let (Ok(cs), Ok(imgs)) = (cs, imgs) else {
        return Vec::new();
    };
    let mine: Vec<&ContainerSummary> = cs
        .iter()
        .filter(|x| x.c.stack.as_deref() == Some(name))
        .map(|x| &x.c)
        .collect();
    model::service_images(&mine, &imgs)
}

/// The images the services of every stack run now, by stack (one engine call); `None` when
/// the engine does not answer.
pub(crate) async fn all_current_images(s: &DockerSvc) -> Option<BTreeMap<String, Vec<ServiceImage>>> {
    let e = s.engine().await.ok()?;
    let (cs, imgs) = tokio::join!(e.containers(), e.images());
    let (cs, imgs) = (cs.ok()?, imgs.ok()?);
    let mut by_stack: BTreeMap<String, Vec<&ContainerSummary>> = BTreeMap::new();
    for x in &cs {
        if let Some(st) = x.c.stack.as_deref() {
            by_stack.entry(st.to_string()).or_default().push(&x.c);
        }
    }
    Some(by_stack.into_iter().map(|(k, v)| (k, model::service_images(&v, &imgs))).collect())
}

/// A pre-update snapshot (stack stopped first when asked); `None` when the folder is not a
/// subvolume. The retention then deletes the oldest snapshots, and the images only they
/// held go ([`prune_released`]). A stack it stopped is started again whatever happens, a
/// cancelled task included.
pub(crate) async fn pre_snapshot(
    s: &Arc<DockerSvc>,
    ctx: &TaskCtx,
    name: &str,
    l: &Layout,
    reason: &str,
    stop_first: bool,
) -> Result<Option<StackSnapshot>, String> {
    let images = current_images(s, name).await;
    pre_snapshot_of(s, ctx, name, l, reason, stop_first, images).await
}

/// [`pre_snapshot`] with the images the stack runs (`images`) read by the caller before a
/// pull: afterwards the engine lists the ones whose tag moved by bare id only.
pub(crate) async fn pre_snapshot_of(
    s: &Arc<DockerSvc>,
    ctx: &TaskCtx,
    name: &str,
    l: &Layout,
    reason: &str,
    stop_first: bool,
    images: Vec<ServiceImage>,
) -> Result<Option<StackSnapshot>, String> {
    let (root, l2, n2) = (s.root.clone(), l.clone(), name.to_string());
    let supported = tokio::task::spawn_blocking(move || snapshots::supported(&root, &l2, &n2))
        .await
        .map_err(|e| e.to_string())?;
    if !supported {
        ctx.log("no snapshot: the stack folder is not a btrfs subvolume");
        return Ok(None);
    }
    // nothing runs: nothing to stop, and `compose start` afterwards would start a stack its
    // owner stopped (and fails on one without containers); an engine that does not answer
    // leaves the request as it was
    let stop_first = stop_first
        && s.containers().await.map_or(true, |cs| {
            cs.iter().any(|x| {
                x.c.stack.as_deref() == Some(name) && x.c.state == ContainerState::Running
            })
        });
    if stop_first
        && let Err(e) = compose(s, ctx, name, l, ComposeAction::Stop).await
    {
        // some of its services may have stopped before the failure (or the task's Stop)
        if let Err(e2) = compose(s, &ctx.recovery(), name, l, ComposeAction::Start).await {
            ctx.log(&format!("warning: {name} was not started again: {e2}"));
        }
        return Err(e);
    }
    let (root, l2, n2, r2, keep) = (
        s.root.clone(),
        l.clone(),
        name.to_string(),
        reason.to_string(),
        s.settings().keep_snapshots,
    );
    let log = ctx.clone();
    let snap = tokio::task::spawn_blocking(move || {
        let snap = snapshots::take(&root, &l2, &n2, &r2, images, rynas_docker::now_s())?;
        let gone = snapshots::prune(&root, &l2, &n2, keep as usize, &|p, _| crate::space::pins::is_pinned(p), &|m| log.log(m));
        for g in &gone {
            log.log(&format!("old snapshot {} deleted (keep {keep})", g.id));
        }
        Ok::<_, String>((snap, gone))
    })
    .await
    .map_err(|e| e.to_string())?;
    let (r, gone) = match snap {
        Ok((sn, gone)) => {
            ctx.log(&format!("snapshot {} of {name} taken", sn.id));
            (Ok(Some(sn)), gone)
        }
        Err(e) => (Err(e), Vec::new()),
    };
    if stop_first {
        compose(s, &ctx.recovery(), name, l, ComposeAction::Start).await?;
    }
    prune_released_logged(s, ctx, &gone).await;
    r
}

/// Restores the folder from a snapshot, puts the images back and starts the stack. The
/// retention then deletes the oldest snapshots, and the images only they held go
/// ([`prune_released`]). Once started it runs to its end: it is also the recovery of an
/// update that was cancelled, and a Stop in the middle would leave the stack down.
pub(crate) async fn do_rollback(
    s: &Arc<DockerSvc>,
    ctx: &TaskCtx,
    name: &str,
    l: &Layout,
    id: &str,
) -> Result<(), String> {
    do_rollback_to(s, ctx, name, l, id, ComposeAction::Up).await
}

/// [`do_rollback`] that brings the stack back with `up`: [`ComposeAction::Create`] leaves one
/// its owner had stopped before the update as it was ([`up_or_create`]).
pub(crate) async fn do_rollback_to(
    s: &Arc<DockerSvc>,
    ctx: &TaskCtx,
    name: &str,
    l: &Layout,
    id: &str,
    up: ComposeAction,
) -> Result<(), String> {
    let again = if up == ComposeAction::Create { "put back, stopped," } else { "started again" };
    // the snapshot listing and the subvolume check read the stacks volume: on the blocking
    // pool, never on the daemon's only event-loop thread
    let (root, l2, n2, i2) = (s.root.clone(), l.clone(), name.to_string(), id.to_string());
    let (snap, supported) = tokio::task::spawn_blocking(move || {
        (snapshots::get(&root, &l2, &n2, &i2), snapshots::supported(&root, &l2, &n2))
    })
    .await
    .map_err(|e| e.to_string())?;
    let snap = snap.ok_or_else(|| format!("no snapshot {id} of {name}"))?;
    // before anything stops: the restore swaps subvolumes (snapshots left behind by an
    // earlier stack of this name do not make this folder one)
    if !s.dry && !supported {
        return Err(format!(
            "{} is not a btrfs subvolume: it cannot be restored from a snapshot",
            l.stack(name)
        ));
    }
    let ctx = &ctx.recovery();
    let now = current_images(s, name).await;
    if let Err(e) = compose(s, ctx, name, l, ComposeAction::Down).await {
        // part of the stack may be down already: it starts again as it is
        return Err(match compose(s, ctx, name, l, up).await {
            Ok(()) => format!("{e}; the stack was {again} on its current files"),
            Err(e2) => format!("{e}; starting the stack again on its current files failed too: {e2}"),
        });
    }
    let mut gone = Vec::new();
    if s.dry {
        ctx.log(&format!(
            "restore of {} from snapshot {id} (dry system: not done)",
            l.stack(name)
        ));
    } else {
        let (root, l2, n2, i2, log, keep) = (
            s.root.clone(),
            l.clone(),
            name.to_string(),
            id.to_string(),
            ctx.clone(),
            s.settings().keep_snapshots,
        );
        let restored = tokio::task::spawn_blocking(move || {
            let before = snapshots::rollback(&root, &l2, &n2, &i2, now, rynas_docker::now_s(), &|m| {
                log.log(m)
            })?;
            // the retention applies to the "before rollback" snapshot too: never that one nor
            // the snapshot just gone back to
            let gone = snapshots::prune(&root, &l2, &n2, keep as usize, &|p, id| id == before.id || id == i2 || crate::space::pins::is_pinned(p), &|m| log.log(m));
            for g in &gone {
                log.log(&format!("old snapshot {} deleted (keep {keep})", g.id));
            }
            Ok::<_, String>(gone)
        })
        .await
        .map_err(|e| e.to_string())
        .and_then(|r| r);
        match restored {
            Ok(g) => gone = g,
            Err(e) => {
                // every failure of the restore leaves the live folder as it was (the
                // "before rollback" snapshot, the writable copy and the renames undo
                // themselves): the stack taken down above starts again on its current files
                // instead of staying down (this is also the recovery of a failed update)
                ctx.log(&format!("the restore of snapshot {id} failed: {e}; starting {name} again on its current files"));
                return Err(match compose(s, ctx, name, l, up).await {
                    Ok(()) => format!("the restore of snapshot {id} failed: {e}; the stack was {again} on its current files"),
                    Err(e2) => format!("the restore of snapshot {id} failed: {e}; starting the stack again on its current files failed too: {e2}"),
                });
            }
        }
    }
    let mut present = HashSet::new();
    if let Ok(e) = s.engine().await {
        for i in &snap.images {
            if e.image_exists(&i.image_id).await {
                present.insert(i.image_id.clone());
            }
        }
    }
    // the folder is restored: an image that cannot be put back never leaves the stack down
    // (the stack is started with what is there, and the trouble is the task's error)
    let mut images_err: Option<String> = None;
    // a service the engine listed by image id (its tag had moved) gets back the reference
    // the restored compose file names, when that surely is its image's repository; one that
    // gets none cannot be put back by tag, and the rollback is not a success
    let images = if snapshots::has_bare_ids(&snap.images) {
        match stack_services(s, ctx, name, l).await {
            Ok(svcs) => {
                let local = s.call(|e| async move { e.images().await }).await.unwrap_or_default();
                let digests = |id: &str| local.iter().find(|i| i.id == id).map(|i| i.digests.clone()).unwrap_or_default();
                let (images, unresolved) = snapshots::with_compose_refs(&snap.images, name, &svcs, &digests);
                if !unresolved.is_empty() {
                    let e = format!("the image of {} cannot be tagged back: the compose file names no reference of its repository", unresolved.join(", "));
                    ctx.log(&format!("warning: {e}"));
                    images_err.get_or_insert(e);
                }
                images
            }
            Err(e) => {
                let e = format!("the image references of the compose file are unknown, so the images listed by id cannot be tagged back: {e}");
                ctx.log(&format!("warning: {e}"));
                images_err.get_or_insert(e);
                snap.images.clone()
            }
        }
    } else {
        snap.images.clone()
    };
    for c in snapshots::retag_cmds(&images, &|id| present.contains(id)) {
        // a tag that did not move back (refused, or the command did not run) leaves `up`
        // on the newer image: the rollback is not a success
        let failed = match s.run(ctx, &c).await {
            Ok(o) if o.success() => continue,
            Ok(o) => format!("{}: {}", c.display(), compose_error(&o.stderr)),
            Err(e) => e,
        };
        ctx.log(&format!("warning: {failed}"));
        images_err.get_or_insert(failed);
    }
    let up = compose(s, ctx, name, l, up).await;
    prune_released_logged(s, ctx, &gone).await;
    match (up, images_err) {
        (Ok(()), None) => Ok(()),
        (Ok(()), Some(e)) => Err(format!(
            "the folder is the snapshot's again and the stack was {again} on it, but an image of the snapshot was not put back: {e}"
        )),
        (Err(e), None) => Err(e),
        (Err(e), Some(e2)) => Err(format!("{e} (an image of the snapshot was not put back: {e2})")),
    }
}

async fn stack_task(
    s: &Arc<DockerSvc>,
    ctx: &TaskCtx,
    name: &str,
    l: &Layout,
    op: StackOp,
) -> Result<(), String> {
    match op {
        StackOp::Compose(a) => {
            compose(s, ctx, name, l, a).await?;
            s.acted_by_hand(name);
            Ok(())
        }
        StackOp::Pull {
            snapshot,
            stop_first,
        } => {
            if snapshot {
                pre_snapshot(s, ctx, name, l, "pull", stop_first).await?;
            }
            compose(s, ctx, name, l, ComposeAction::Pull).await
        }
        StackOp::Update {
            snapshot,
            stop_first,
        } => {
            // what runs now, read before the pull moves the tags
            let before = current_images(s, name).await;
            let up = up_or_create(s, ctx, name).await;
            // the download first: it can take long, and what the stack writes meanwhile must
            // be in the snapshot a failed update goes back to
            if let Err(e) = compose(s, ctx, name, l, ComposeAction::Pull).await {
                // the previous version still runs: only the tags a partial download moved
                // go back, nothing is stopped or restored
                if let Err(e2) = crate::docker_auto::retag(s, ctx, &before).await {
                    ctx.log(&format!("warning: {e2}"));
                }
                return Err(format!("download failed, the previous version stays as it was: {e}"));
            }
            let snap = if snapshot {
                match pre_snapshot_of(s, ctx, name, l, "update", stop_first, before.clone()).await {
                    Ok(sn) => sn,
                    Err(e) => {
                        if let Err(e2) = crate::docker_auto::retag(s, ctx, &before).await {
                            ctx.log(&format!("warning: {e2}"));
                        }
                        return Err(format!("snapshot failed, nothing was updated: {e}"));
                    }
                }
            } else {
                None
            };
            let r = compose(s, ctx, name, l, up).await;
            match (r, snap) {
                (Ok(()), _) => {
                    s.acted_by_hand(name);
                    Ok(())
                }
                (Err(e), Some(sn)) => {
                    ctx.log(&format!(
                        "update failed ({e}): rolling back to snapshot {}",
                        sn.id
                    ));
                    match do_rollback_to(s, ctx, name, l, &sn.id, up).await {
                        Ok(()) => Err(format!("update failed and was rolled back: {e}")),
                        Err(e2) => Err(format!(
                            "update failed ({e}) and the rollback failed too: {e2}"
                        )),
                    }
                }
                // nothing ran before (or the engine does not answer): nothing to put back
                (Err(e), None) if before.is_empty() => Err(e),
                (Err(e), None) => {
                    ctx.log(&format!("update failed ({e}): no snapshot, putting the previous images back"));
                    let back = match crate::docker_auto::retag(s, ctx, &before).await {
                        Ok(()) => compose(s, &ctx.recovery(), name, l, up).await,
                        Err(e2) => Err(e2),
                    };
                    match back {
                        Ok(()) => Err(format!("update failed and the previous images were put back: {e}")),
                        Err(e2) => Err(format!(
                            "update failed ({e}) and putting the previous images back failed too: {e2}"
                        )),
                    }
                }
            }
        }
        StackOp::Rollback { snapshot } => {
            do_rollback(s, ctx, name, l, &snapshot).await?;
            // an app stack runs another version: the last check's plan for it is stale
            s.forget_app_candidate(name);
            Ok(())
        }
        StackOp::Remove { delete_files } => {
            compose(s, ctx, name, l, ComposeAction::Down).await?;
            // a removed app stack is not updated automatically
            s.forget_app_candidate(name);
            // an adopted stack is released: its files stay where they are
            crate::docker_adopt::forget(s, ctx, name);
            if delete_files {
                if s.dry {
                    ctx.log(&format!(
                        "deleting {} (dry system: not done)",
                        l.stack(name)
                    ));
                    return Ok(());
                }
                let (s2, l2, n2, log) = (s.clone(), l.clone(), name.to_string(), ctx.clone());
                tokio::task::spawn_blocking(move || {
                    s2.fs(None).remove_stack_dir(&l2, &n2, &|m| log.log(m))
                })
                .await
                .map_err(|e| e.to_string())??;
            }
            Ok(())
        }
    }
}

/// start/stop/restart of a stack rynas does not manage: per container, through the engine.
async fn foreign_action(
    s: &Arc<DockerSvc>,
    who: &str,
    name: &str,
    action: ComposeAction,
) -> Res<String> {
    let cs = s.containers().await?;
    let ids: Vec<(String, String)> = cs
        .iter()
        .filter(|x| x.c.stack.as_deref() == Some(name))
        .map(|x| (x.c.id.clone(), x.c.name.clone()))
        .collect();
    if ids.is_empty() {
        return Err(Error::not_found(format!("no stack {name}")));
    }
    let guard = mark_busy(s, name)?;
    let s2 = s.clone();
    let id = s.ops.tasks.spawn(
        &format!("docker.stack.{}", action.as_str()),
        who,
        move |ctx| async move {
            let _guard = guard;
            let e = s2.engine().await.map_err(|e| e.2)?;
            for (id, n) in ids {
                ctx.log(&format!("{} {n}", action.as_str()));
                if s2.dry {
                    continue;
                }
                match action {
                    ComposeAction::Start => e.start(&id).await,
                    ComposeAction::Stop => e.stop(&id).await,
                    _ => e.restart(&id).await,
                }
                .map_err(|e| format!("{n}: {e}"))?;
            }
            Ok(())
        },
    )?;
    Ok(id)
}

async fn stack_action(
    State(st): State<DkState>,
    hd: HeaderMap,
    UrlPath((name, action)): UrlPath<(String, String)>,
    body: axum::body::Bytes,
) -> Res<Response> {
    let (s, who) = (dsvc(&st)?, user(&hd)?);
    s.ops.admins.require_admin(&who, "Docker stacks")?;
    if !valid_stack_name(&name) {
        return Err(Error::bad_request("invalid stack name"));
    }
    let set = s.settings();
    let op = match action.as_str() {
        "up" | "down" | "restart" | "stop" | "start" => {
            let a = ComposeAction::parse(&action).expect("listed");
            match s.managed(&name).await {
                Ok(_) => StackOp::Compose(a),
                Err(e)
                    if e.1 == error_codes::STACK_NOT_MANAGED
                        && matches!(
                            a,
                            ComposeAction::Start | ComposeAction::Stop | ComposeAction::Restart
                        ) =>
                {
                    audit(&who, &format!("stack.{action}"), &name);
                    return Ok(accepted(foreign_action(&s, &who, &name, a).await?));
                }
                Err(e) => return Err(e),
            }
        }
        "pull" | "update" => {
            let r: UpdateStackRequest = optional_body(&body)?;
            let snapshot = r.snapshot.unwrap_or(set.snapshot_before_update);
            let stop_first = r.stop_first.unwrap_or(set.stop_for_snapshot);
            if action == "pull" {
                StackOp::Pull {
                    snapshot,
                    stop_first,
                }
            } else {
                StackOp::Update {
                    snapshot,
                    stop_first,
                }
            }
        }
        "remove" => {
            let r: RemoveStackRequest = optional_body(&body)?;
            if r.delete_files && r.confirm.as_deref() != Some(name.as_str()) {
                return Err(Error::new(
                    StatusCode::BAD_REQUEST,
                    error_codes::CONFIRMATION_REQUIRED,
                    "deleting the stack folder needs the stack name as confirm".into(),
                )
                .field("confirm"));
            }
            if r.delete_files && s.adopted_get(&name).is_some() {
                return Err(Error::invalid(
                    "delete_files",
                    "the files of an adopted stack are never deleted here (release it)",
                ));
            }
            StackOp::Remove {
                delete_files: r.delete_files,
            }
        }
        "rollback" => {
            let r: RollbackRequest = rynas_http::from_slice(&body).map_err(Error::from)?;
            if rynas_docker::parse_stamp(&r.snapshot).is_none() {
                return Err(Error::invalid("snapshot", "not a snapshot id"));
            }
            StackOp::Rollback {
                snapshot: r.snapshot,
            }
        }
        _ => return Err(Error::not_found("no such stack action")),
    };
    let l = s.managed(&name).await?;
    if let StackOp::Rollback { snapshot } = &op {
        let (root, l2, n2, i2) = (s.root.clone(), l.clone(), name.clone(), snapshot.clone());
        let found = tokio::task::spawn_blocking(move || snapshots::get(&root, &l2, &n2, &i2).is_some())
            .await
            .map_err(Error::internal)?;
        if !found {
            return Err(Error::not_found(format!(
                "no snapshot {snapshot} of {name}"
            )));
        }
    }
    audit(&who, &format!("stack.{action}"), &name);
    Ok(accepted(start_compose(&s, &who, &name, l, op)?))
}

async fn snapshots_get(
    State(st): State<DkState>,
    UrlPath(name): UrlPath<String>,
) -> Res<Json<Vec<StackSnapshot>>> {
    let s = dsvc(&st)?;
    let l = s.managed(&name).await?;
    let root = s.root.clone();
    let v = tokio::task::spawn_blocking(move || snapshots::list(&root, &l, &name))
        .await
        .map_err(Error::internal)?;
    Ok(Json(v))
}

async fn snapshot_take(
    State(st): State<DkState>,
    hd: HeaderMap,
    UrlPath(name): UrlPath<String>,
) -> Res<Response> {
    let (s, who) = (dsvc(&st)?, user(&hd)?);
    s.ops.admins.require_admin(&who, "Docker snapshots")?;
    let l = s.managed(&name).await?;
    let (root, l2, n2) = (s.root.clone(), l.clone(), name.clone());
    let supported = tokio::task::spawn_blocking(move || snapshots::supported(&root, &l2, &n2))
        .await
        .map_err(Error::internal)?;
    if !supported {
        return Err(conflict(format!(
            "{} is not a btrfs subvolume: no snapshots",
            l.stack(&name)
        )));
    }
    let _busy = s.take_busy(&name)?;
    audit(&who, "stack.snapshot", &name);
    let images = current_images(&s, &name).await;
    let (root, n2, keep) = (s.root.clone(), name.clone(), s.settings().keep_snapshots);
    let (snap, gone) = tokio::task::spawn_blocking(move || {
        let snap = snapshots::take(&root, &l, &n2, "manual", images, rynas_docker::now_s())?;
        // the retention applies to manual snapshots too, counting the one just taken as the
        // pre-update snapshots do (it is the newest, and the newest always stays)
        let gone = snapshots::prune(&root, &l, &n2, keep as usize, &|p, _| crate::space::pins::is_pinned(p), &|_| {});
        for g in &gone {
            tracing::info!("stack {n2}: old snapshot {} deleted (keep {keep})", g.id);
        }
        Ok::<_, String>((snap, gone))
    })
    .await
    .map_err(Error::internal)?
    .map_err(Error::internal)?;
    spawn_prune_released(&s, &who, gone);
    Ok(crate::error::created(
        &format!("/api/v1/docker/stacks/{name}/snapshots"),
        &snap.id.clone(),
        snap,
    ))
}

async fn snapshot_delete(
    State(st): State<DkState>,
    hd: HeaderMap,
    UrlPath((name, id)): UrlPath<(String, String)>,
) -> Res<StatusCode> {
    let (s, who) = (dsvc(&st)?, user(&hd)?);
    s.ops.admins.require_admin(&who, "Docker snapshots")?;
    let l = s.managed(&name).await?;
    let (root, l2, n2, i2) = (s.root.clone(), l.clone(), name.clone(), id.clone());
    let snap = tokio::task::spawn_blocking(move || snapshots::get(&root, &l2, &n2, &i2))
        .await
        .map_err(Error::internal)?;
    let Some(snap) = snap else {
        return Err(Error::not_found(format!("no snapshot {id} of {name}")));
    };
    audit(&who, "stack.snapshot-delete", &format!("{name}/{id}"));
    let root = s.root.clone();
    tokio::task::spawn_blocking(move || {
        snapshots::delete(&root, &l, &name, &id, &|m| tracing::info!("docker: {m}"))
    })
    .await
    .map_err(Error::internal)?
    .map_err(Error::internal)?;
    // the images only that rollback point held are not needed any more
    spawn_prune_released(&s, &who, vec![snap]);
    Ok(StatusCode::NO_CONTENT)
}

// ---------------------------------------------------------------------------------------------
// updates
// ---------------------------------------------------------------------------------------------

async fn updates_get(State(st): State<DkState>) -> Res<Json<UpdateReport>> {
    let s = dsvc(&st)?;
    let mut r = s.report.lock().unwrap().clone();
    // a stack updated, rolled back or removed since the check: its lines follow what runs
    // now (an engine that does not answer leaves them as the check wrote them)
    if !r.images.is_empty()
        && let Ok(e) = s.engine().await
        && let Ok(used) = images_in_use(&e).await
    {
        r.images = updates::refresh(&r.images, used);
    }
    let s2 = s.clone();
    // folders are looked at (which stacks rynas can update): off the async threads
    let r = tokio::task::spawn_blocking(move || crate::docker_auto::enrich(&s2, r))
        .await
        .map_err(Error::internal)?;
    Ok(Json(r))
}

async fn updates_check(State(st): State<DkState>, hd: HeaderMap) -> Res<Response> {
    let (s, who) = (dsvc(&st)?, user(&hd)?);
    s.ops.admins.require_admin(&who, "Docker update check")?;
    s.engine().await?;
    audit(&who, "update-check", "-");
    let s2 = s.clone();
    let id = s
        .ops
        .tasks
        .spawn("docker.update-check", &who, move |ctx| async move {
            check_updates(&s2, &ctx, false).await
        })?;
    Ok(accepted(id))
}

/// The registry digest of `image`: a manifest HEAD to its registry (no pull counted), else
/// the engine's distribution endpoint. A `429` waits as the registry asks (at most 5
/// minutes, once) and is retried; `limited` then holds the host and the error is kept for the
/// other images of that registry.
async fn remote_digest(
    reg: Option<&rynas_docker::registry::Registry>,
    e: &Engine,
    ctx: &TaskCtx,
    image: &str,
    limited: &mut HashMap<String, String>,
) -> Result<String, String> {
    use rynas_docker::registry::RegistryError;
    let host = rynas_docker::registry::host_of(image);
    if let Some(m) = limited.get(&host) {
        return Err(m.clone());
    }
    let Some(reg) = reg else {
        return e.registry_digest(image).await;
    };
    let mut waited = false;
    loop {
        match reg.digest(image).await {
            Ok(d) => return Ok(d),
            Err(RegistryError::RateLimited(d)) if !waited && d <= Duration::from_secs(300) => {
                ctx.log(&format!(
                    "{host} limits requests: waiting {} s as it asks",
                    d.as_secs()
                ));
                tokio::select! {
                    _ = tokio::time::sleep(d) => {}
                    _ = ctx.token().cancelled() => return Err("cancelled".into()),
                }
                waited = true;
            }
            Err(RegistryError::RateLimited(d)) => {
                let m = format!(
                    "{host} limits requests (retry in {} s): checked again next time",
                    d.as_secs()
                );
                limited.insert(host, m.clone());
                return Err(m);
            }
            // a private image or a registry without the header: the engine may know better
            Err(RegistryError::Unsupported(why)) => {
                return e
                    .registry_digest(image)
                    .await
                    .map_err(|e2| format!("{why}; through Docker: {e2}"));
            }
            Err(RegistryError::Failed(m)) => return Err(m),
        }
    }
}

/// The images the containers run now, with their registry digests.
async fn images_in_use(e: &Engine) -> Result<Vec<updates::InUse>, String> {
    let (cs, imgs) = tokio::join!(e.containers_by_ref(), e.images());
    let (cs, imgs) = (cs.map_err(|e| e.to_string())?, imgs.map_err(|e| e.to_string())?);
    let digests: HashMap<&str, &[String]> = imgs
        .iter()
        .map(|i| (i.id.as_str(), i.digests.as_slice()))
        .collect();
    Ok(updates::in_use(cs.iter().map(|x| {
        (
            x.c.image.as_str(),
            digests.get(x.c.image_id.as_str()).copied().unwrap_or(&[]),
            x.c.stack.as_deref(),
            x.c.name.as_str(),
        )
    })))
}

/// Compares the registry digest of every image in use with the local one (no pull), one
/// request per distinct image. `spread` (the scheduled check): 1-4 s at random between
/// requests, so a NAS never bursts at a registry. Also refreshes the installed apps with a
/// newer catalogue entry. Notifications follow the state: an update notified once per new
/// digest, resolved when the image is up to date.
pub async fn check_updates(s: &Arc<DockerSvc>, ctx: &TaskCtx, spread: bool) -> Result<(), String> {
    let e = s.engine().await.map_err(|e| e.2)?;
    let used = images_in_use(&e).await?;
    let n = used.len().max(1);
    let reg = match rynas_docker::registry::Registry::new() {
        Ok(r) => Some(r),
        Err(e) => {
            ctx.log(&format!("no HTTPS client ({e}): asking Docker for every image"));
            None
        }
    };
    let mut limited = HashMap::new();
    let mut out = Vec::new();
    for (i, u) in used.into_iter().enumerate() {
        if ctx.is_cancelled() {
            return Err("cancelled".into());
        }
        if i > 0 {
            let pause = if spread {
                1000 + updates::random_below(3000)
            } else {
                100 + updates::random_below(300)
            };
            tokio::time::sleep(Duration::from_millis(pause)).await;
        }
        let remote = remote_digest(reg.as_ref(), &e, ctx, &u.image, &mut limited).await;
        let line = updates::compare(u, remote);
        match (&line.error, line.update_available) {
            (Some(err), _) => ctx.log(&format!("{}: {err}", line.image)),
            (None, true) => ctx.log(&format!("{}: update available", line.image)),
            (None, false) => ctx.log(&format!("{}: up to date", line.image)),
        }
        out.push(line);
        ctx.progress(((i + 1) * 90 / n) as u8);
    }
    for l in &out {
        match (l.update_available, &l.remote_digest, &l.error) {
            (true, Some(r), _) => {
                if s.update_watch.lock().unwrap().is_new(&l.image, r) {
                    s.notifier.emit(update_event(l));
                }
            }
            // up to date now (a failed check says nothing)
            (false, _, None) => s.resolve_updates(std::slice::from_ref(&l.image)),
            _ => {}
        }
    }
    // images no container uses any more
    let gone: Vec<String> = s
        .update_watch
        .lock()
        .unwrap()
        .images()
        .into_iter()
        .filter(|i| !out.iter().any(|l| &l.image == i))
        .collect();
    s.resolve_updates(&gone);
    // the app candidates read every stack's compose files: not while the stacks' disks sleep
    // (the last ones stay; the next check with the disks awake brings them up to date)
    let stacks_asleep = match s.layout() {
        Some(l) => {
            let dir = l.stacks();
            !tokio::task::spawn_blocking(move || crate::disk_standby::path_awake(&dir)).await.unwrap_or(true)
        }
        None => false,
    };
    if stacks_asleep {
        ctx.log("the stacks' disks sleep: the app updates found by the last check stay");
    } else if let Some(apps) = s.apps.get().and_then(|w| w.upgrade()) {
        let c = apps.auto_candidates().await;
        for a in &c {
            ctx.log(&format!(
                "app {}: catalog update {} → {}",
                a.stack, a.plan.from_version, a.plan.to_version
            ));
        }
        s.auto_change(|st| st.apps = c);
    }
    ctx.progress(100);
    let report = UpdateReport {
        checked_at_ms: now_ms(),
        images: out,
        ..Default::default()
    };
    let _ = std::fs::create_dir_all(&s.state_dir);
    // whole or not at all: a file cut short by a crash or a full disk reads as "never checked"
    if let Ok(text) = serde_json::to_vec(&report)
        && let Err(e) = crate::tls::write_atomic(&s.state_dir.join("updates.json"), &text, 0o600, None)
    {
        tracing::warn!("docker: updates.json: {e}");
    }
    *s.report.lock().unwrap() = report;
    s.changed();
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// notifications
// ---------------------------------------------------------------------------------------------

fn with_stack(ev: NewEvent, stack: &Option<String>) -> NewEvent {
    match stack {
        Some(s) => field(ev, "stack", s),
        None => ev,
    }
}

/// The notification of an event transition.
pub fn alert_event(a: &Alert) -> NewEvent {
    const SRC: &str = "docker";
    match a {
        Alert::Unhealthy { name, stack } => {
            let mut ev = firing(
                NotifyCategory::App,
                NotifySeverity::Warning,
                SRC,
                format!("docker:health:{name}"),
                format!("Container {name} is unhealthy"),
            );
            ev.body = "Its health check fails. Look at its logs on the Docker page.".into();
            with_stack(
                field(code(ev, "docker.unhealthy"), "container", name),
                stack,
            )
        }
        Alert::Recovered { name, stack } => {
            let ev = resolved(
                NotifyCategory::App,
                SRC,
                format!("docker:health:{name}"),
                format!("Container {name} is healthy again"),
            );
            with_stack(
                field(code(ev, "docker.recovered"), "container", name),
                stack,
            )
        }
        Alert::Oom { name, stack } => {
            let mut ev = oneshot(
                NotifyCategory::App,
                NotifySeverity::Warning,
                SRC,
                format!("docker:oom:{name}"),
                format!("Container {name} ran out of memory"),
            );
            ev.body =
                "The kernel stopped a process of the container because it used up its memory."
                    .into();
            with_stack(field(code(ev, "docker.oom"), "container", name), stack)
        }
        Alert::CrashLoop {
            name,
            stack,
            restarts,
            minutes,
        } => {
            let mut ev = firing(
                NotifyCategory::App,
                NotifySeverity::Error,
                SRC,
                format!("docker:loop:{name}"),
                format!("Container {name} keeps restarting"),
            );
            ev.body = format!(
                "{restarts} restarts in {minutes} minutes. Look at its logs on the Docker page."
            );
            let ev = field(
                field(code(ev, "docker.crash_loop"), "container", name),
                "restarts",
                restarts,
            );
            with_stack(field(ev, "minutes", minutes), stack)
        }
        Alert::CrashLoopOver { name, stack } => {
            let ev = resolved(
                NotifyCategory::App,
                SRC,
                format!("docker:loop:{name}"),
                format!("Container {name} stopped restarting"),
            );
            with_stack(
                field(code(ev, "docker.crash_loop_over"), "container", name),
                stack,
            )
        }
    }
}

fn disk_event(full: bool, path: &str, used_pct: f64, limit: u8) -> NewEvent {
    if full {
        let mut ev = firing(
            NotifyCategory::Storage,
            NotifySeverity::Warning,
            "docker",
            "docker:disk",
            format!("Docker storage {used_pct:.0}% full"),
        );
        ev.body = format!(
            "The filesystem of {path} is almost full: images and containers may stop working. Remove unused images or move Docker to a larger volume."
        );
        let ev = field(
            field(code(ev, "docker.disk_full"), "path", path),
            "used_pct",
            format!("{used_pct:.0}"),
        );
        field(ev, "limit_pct", limit)
    } else {
        let ev = resolved(
            NotifyCategory::Storage,
            "docker",
            "docker:disk",
            format!("Docker storage back under {limit}%"),
        );
        field(
            field(code(ev, "docker.disk_ok"), "path", path),
            "limit_pct",
            limit,
        )
    }
}

impl DockerSvc {
    /// These images are up to date (or no longer used): their update notifications are
    /// resolved and a later new digest notifies again.
    pub(crate) fn resolve_updates(&self, images: &[String]) {
        for i in images {
            if self.update_watch.lock().unwrap().forget(i) {
                self.notifier.emit(update_done_event(i));
            }
        }
    }
}

fn update_done_event(image: &str) -> NewEvent {
    let ev = resolved(
        NotifyCategory::Update,
        "docker",
        format!("docker:update:{image}"),
        format!("Image {image} is up to date"),
    );
    field(code(ev, "docker.update_done"), "image", image)
}

/// An image update (open until the image is up to date: [`DockerSvc::resolve_updates`]).
fn update_event(u: &ImageUpdate) -> NewEvent {
    let mut ev = firing(
        NotifyCategory::Update,
        NotifySeverity::Info,
        "docker",
        format!("docker:update:{}", u.image),
        format!("Image update available: {}", u.image),
    );
    ev.body = if u.stacks.is_empty() {
        "A newer image is in the registry. Update from the Docker page.".into()
    } else {
        format!(
            "Used by {}. Update from the Docker page (a snapshot is taken first).",
            u.stacks.join(", ")
        )
    };
    let ev = field(code(ev, "docker.update_available"), "image", &u.image);
    field(ev, "stacks", u.stacks.join(", "))
}

// ---------------------------------------------------------------------------------------------
// the event watcher and the stats sampler
// ---------------------------------------------------------------------------------------------

/// Follows the engine's events: notifications on transitions, `docker_changed` hints, a
/// sweep every minute (crash loops over, data-root fill level). Reconnects with backoff
/// ([`Backoff`]: grows on quick failures, resets after a stable stream); sleeps while
/// Docker is absent.
///
/// Hints are coalesced: the first event that changes the lists
/// ([`rynas_docker::events::changes_lists`]) arms a [`HINT_DELAY`] timer, and one
/// `docker_changed` covers every event until it fires. Nothing wakes up while the engine is
/// quiet (no per-second tick).
///
/// `left`: the `docker:` notifications a restart left firing. The tracker lives in memory, so
/// without them one that ended meanwhile would stay open for good.
pub fn spawn_watch(s: Arc<DockerSvc>, left: Vec<Notification>) {
    tokio::spawn(async move {
        let set = s.settings();
        let mut tracker = Tracker::new(set.crash_restarts, set.crash_window_min);
        for n in &left {
            let stack = n.fields.get("stack").cloned();
            if let Some(name) = n.key.strip_prefix("docker:health:") {
                tracker.restore(name, stack, false, rynas_docker::now_s());
            } else if let Some(name) = n.key.strip_prefix("docker:loop:") {
                tracker.restore(name, stack, true, rynas_docker::now_s());
            }
        }
        let mut disk = DiskWatch::new(left.iter().any(|n| n.key == "docker:disk"));
        let mut backoff = Backoff::new(MAX_BACKOFF);
        loop {
            let e = match s.engine_opt().await {
                Ok(e) => e,
                Err(_) => {
                    s.drop_engine().await;
                    tokio::time::sleep(backoff.after(Duration::ZERO)).await;
                    continue;
                }
            };
            let up = Instant::now();
            // first reading after a (re)connection
            if let Ok(cs) = e.containers().await {
                let un: Vec<(String, Option<String>)> = cs
                    .iter()
                    .filter(|x| x.c.health == Some(ContainerHealth::Unhealthy))
                    .map(|x| (x.c.name.clone(), x.c.stack.clone()))
                    .collect();
                for a in tracker.seed(&un) {
                    s.notifier.emit(alert_event(&a));
                }
            }
            s.changed();
            let mut events = Box::pin(e.events());
            let mut sweep = tokio::time::interval(SWEEP);
            sweep.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            let mut hint: Option<tokio::time::Instant> = None;
            loop {
                tokio::select! {
                    ev = events.next() => match ev {
                        Some(Ok(m)) => {
                            if hint.is_none() && rynas_docker::events::changes_lists(&m) {
                                hint = Some(tokio::time::Instant::now() + HINT_DELAY);
                            }
                            if let Some(ev) = parse_event(&m) {
                                for a in tracker.on_event(&ev) {
                                    s.notifier.emit(alert_event(&a));
                                }
                            }
                        }
                        Some(Err(err)) => {
                            tracing::debug!("docker events: {err}");
                            break;
                        }
                        None => break,
                    },
                    _ = tokio::time::sleep_until(hint.unwrap_or_else(tokio::time::Instant::now)), if hint.is_some() => {
                        hint = None;
                        s.changed();
                    }
                    _ = sweep.tick() => {
                        let set = s.settings();
                        tracker.set_limits(set.crash_restarts, set.crash_window_min);
                        if let Ok(cs) = e.containers().await {
                            let present: HashSet<String> = cs.iter().map(|x| x.c.name.clone()).collect();
                            let running: HashSet<String> = cs
                                .iter()
                                .filter(|x| !matches!(x.c.state, ContainerState::Exited | ContainerState::Created | ContainerState::Dead))
                                .map(|x| x.c.name.clone())
                                .collect();
                            for a in tracker.sweep(rynas_docker::now_s(), &present, &running) {
                                s.notifier.emit(alert_event(&a));
                            }
                        }
                        if let Ok(i) = e.info().await
                            && let Some(dr) = i.docker_root_dir
                        {
                            let p = dr.clone();
                            let u = tokio::task::spawn_blocking(move || fs_usage(&p)).await.ok().flatten();
                            if let Some(u) = u.filter(|u| u.total_bytes > 0) {
                                let pct = u.used_bytes as f64 * 100.0 / u.total_bytes as f64;
                                if let Some(full) = disk.check(pct, set.data_root_full_pct) {
                                    s.notifier.emit(disk_event(full, &dr, pct, set.data_root_full_pct));
                                }
                            }
                        }
                    }
                }
            }
            if hint.is_some() {
                s.changed();
            }
            s.drop_engine().await;
            let wait = backoff.after(up.elapsed());
            tracing::debug!("docker events: reconnecting in {wait:?}");
            tokio::time::sleep(wait).await;
        }
    });
}

fn sample_once(sampler: &mut stats::Sampler, cs: &[Seen]) -> DockerStats {
    let targets: Vec<stats::Target> = cs
        .iter()
        .filter(|x| x.c.state == ContainerState::Running)
        .map(|x| (x.c.id.clone(), x.c.name.clone(), x.c.stack.clone()))
        .collect();
    let running = targets.len() as u32;
    let total = cs.len() as u32;
    let per = sampler.sample(&targets, mono_us());
    let cpus = std::thread::available_parallelism()
        .map(|n| n.get() as u32)
        .unwrap_or(1);
    let mem = stats::mem_total(&std::fs::read_to_string("/proc/meminfo").unwrap_or_default());
    stats::aggregate(per, running, total, cpus, mem, now_ms())
}

/// The stats sampler: every [`STATS_TICK`] while a task stream listens with `?docker=1`;
/// the container list is read again on `docker_changed` or every 30 s. Idle otherwise: no
/// timer runs until a task stream subscribes ([`DockerSvc::subscribe`] wakes it), and the
/// change hints rynasd's own consumers hold are another channel, so they never keep it awake.
pub fn spawn_stats(s: Arc<DockerSvc>) {
    tokio::spawn(async move {
        let mut sampler = stats::Sampler::new(crate::cgroup::host_tree());
        let mut tick = tokio::time::interval(STATS_TICK);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut cached: Option<(Instant, u64, Vec<Seen>)> = None;
        loop {
            if s.live.receiver_count() == 0 {
                cached = None;
                // a subscription between the count and this wait leaves a permit: not missed
                s.stats_wake.notified().await;
                tick.reset_immediately();
                continue;
            }
            tick.tick().await;
            if s.live.receiver_count() == 0 {
                continue;
            }
            let g = s.generation.load(Ordering::Relaxed);
            let stale = cached
                .as_ref()
                .is_none_or(|(t, cg, _)| *cg != g || t.elapsed() > Duration::from_secs(30));
            if stale {
                match s.engine_opt().await {
                    Ok(e) => match e.containers().await {
                        Ok(cs) => cached = Some((Instant::now(), g, cs)),
                        Err(_) => {
                            s.drop_engine().await;
                            continue;
                        }
                    },
                    Err(_) => continue,
                }
            }
            let Some((_, _, cs)) = cached.as_ref() else {
                continue;
            };
            let sample = sample_once(&mut sampler, cs);
            let j: Arc<str> = serde_json::to_string(&sample).unwrap_or_default().into();
            *s.last_stats.lock().unwrap() = Some(j.clone());
            let _ = s.live.send((EV_STATS, j));
        }
    });
}

// ---------------------------------------------------------------------------------------------
// routes
// ---------------------------------------------------------------------------------------------

pub fn router(st: DkState) -> Router {
    // every route, reads included, needs an administrator (§5.1 "rynasd checks it again")
    let gate = st.as_ref().map(|s| crate::roles::AdminGate {
        policy: s.ops.admins.clone(),
        what: "Docker",
    });
    let r = docker_routes(st);
    match gate {
        Some(g) => r.route_layer(axum::middleware::from_fn_with_state(
            g,
            crate::roles::admin_only,
        )),
        None => r,
    }
}

fn docker_routes(st: DkState) -> Router {
    Router::new()
        .route("/v1/docker/status", get(status))
        .route("/v1/docker/settings", get(settings_get).put(settings_put))
        .route("/v1/docker/plan/engine", post(plan_engine))
        .route("/v1/docker/install", post(install_route))
        .route("/v1/docker/engine/migrate", post(migrate_route))
        .route("/v1/docker/containers", get(containers))
        .route("/v1/docker/containers/{id}/logs", get(logs))
        .route("/v1/docker/containers/{id}/logs/stream", get(logs_stream))
        .route(
            "/v1/docker/containers/{id}/{action}",
            post(container_action),
        )
        .route("/v1/docker/stacks", get(stacks).post(stack_create))
        .route("/v1/docker/stacks/validate", post(stack_validate))
        .route("/v1/docker/convert-run", post(convert_run))
        .route("/v1/docker/images/search", get(image_search))
        .route("/v1/docker/images/tags", get(image_tags))
        .route("/v1/docker/images/compose", post(image_compose))
        .route(
            "/v1/docker/stacks/import/preview",
            post(crate::docker_adopt::import_preview),
        )
        .route("/v1/docker/stacks/import", post(crate::docker_adopt::import))
        .route(
            "/v1/docker/stacks/{name}/adopt",
            get(crate::docker_adopt::adopt_preview).post(crate::docker_adopt::adopt),
        )
        .route(
            "/v1/docker/stacks/{name}/release",
            post(crate::docker_adopt::release),
        )
        .route(
            "/v1/docker/stacks/{name}/move",
            post(crate::docker_adopt::move_route),
        )
        .route("/v1/docker/stacks/{name}", get(stack_get))
        .route(
            "/v1/docker/stacks/{name}/files",
            get(stack_files_get).put(stack_files_put),
        )
        .route(
            "/v1/docker/stacks/{name}/snapshots",
            get(snapshots_get).post(snapshot_take),
        )
        .route(
            "/v1/docker/stacks/{name}/snapshots/{id}",
            delete(snapshot_delete),
        )
        .route("/v1/docker/stacks/{name}/{action}", post(stack_action))
        .route("/v1/docker/images", get(images))
        .route("/v1/docker/images/prune", post(images_prune))
        .route("/v1/docker/volumes", get(volumes))
        .route("/v1/docker/networks", get(networks))
        .route("/v1/docker/df", get(disk_usage))
        .route("/v1/docker/stats", get(stats_get))
        .route("/v1/docker/updates", get(updates_get))
        .route("/v1/docker/updates/check", post(updates_check))
        .with_state(st)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn review_volumes_skip_used_unknown_and_known_stacks() {
        let v = |name: &str, stack: Option<&str>, in_use: Option<u32>| VolumeSummary {
            name: name.into(),
            stack: stack.map(str::to_string),
            in_use,
            ..Default::default()
        };
        let vols = [
            v("loose", None, Some(0)),
            v("used", None, Some(1)),
            v("unknown", None, None),
            v("web_db", Some("web"), Some(0)),
            v("adopted_data", Some("photos"), Some(0)),
            v("gone_data", Some("gone"), Some(0)),
        ];
        let known: BTreeSet<String> = ["web".to_string(), "photos".to_string()].into();
        assert_eq!(review_volumes(&vols, &known), ["loose", "gone_data"]);
    }

    #[test]
    fn settings_ranges() {
        assert!(normalize(DockerSettings::default()).is_ok());
        let bad = |f: &dyn Fn(&mut DockerSettings), field: &str| {
            let mut s = DockerSettings::default();
            f(&mut s);
            assert_eq!(normalize(s).unwrap_err().field.as_deref(), Some(field));
        };
        bad(&|s| s.volume = Some("Bad Label".into()), "volume");
        bad(&|s| s.keep_snapshots = 0, "keep_snapshots");
        bad(&|s| s.data_root_full_pct = 100, "data_root_full_pct");
        bad(&|s| s.crash_restarts = 1, "crash_restarts");
        bad(&|s| s.auto_update.hour = 24, "auto_update.hour");
        bad(&|s| s.auto_update.window_min = 5, "auto_update.window_min");
        bad(
            &|s| {
                s.auto_update
                    .stacks
                    .insert("Bad Name".into(), Default::default());
            },
            "auto_update.stacks",
        );
        let mut s = DockerSettings::default();
        s.auto_update.stacks.insert("idle".into(), Default::default());
        assert!(normalize(s).unwrap().auto_update.stacks.is_empty());
        bad(
            &|s| s.address_pool.base = "10.0.0.1/16".into(),
            "address_pool.base",
        );
    }

    #[test]
    fn data_root_labels() {
        assert_eq!(
            label_of_data_root("/vol1/docker/engine").as_deref(),
            Some("vol1")
        );
        assert_eq!(label_of_data_root("/var/lib/docker"), None);
        assert_eq!(label_of_data_root("/a/b/docker/engine"), None);
    }

    #[test]
    fn notification_codes() {
        let a = alert_event(&Alert::CrashLoop {
            name: "web".into(),
            stack: Some("site".into()),
            restarts: 5,
            minutes: 10,
        });
        assert_eq!(a.code, "docker.crash_loop");
        assert_eq!(a.fields.get("restarts").map(String::as_str), Some("5"));
        assert_eq!(a.fields.get("stack").map(String::as_str), Some("site"));
        let r = alert_event(&Alert::CrashLoopOver {
            name: "web".into(),
            stack: None,
        });
        assert_eq!(
            (r.key.as_deref(), r.code.as_str()),
            (Some("docker:loop:web"), "docker.crash_loop_over")
        );
        let d = disk_event(true, "/vol1/docker/engine", 93.4, 90);
        assert_eq!(
            (d.code.as_str(), d.fields["used_pct"].as_str()),
            ("docker.disk_full", "93")
        );
        let u = update_event(&ImageUpdate {
            image: "nginx:1".into(),
            stacks: vec!["web".into()],
            ..Default::default()
        });
        assert_eq!(u.category, NotifyCategory::Update);
        assert_eq!(u.fields["stacks"], "web");
        let r = update_done_event("nginx:1");
        assert_eq!(
            (r.key.as_deref(), r.code.as_str()),
            (u.key.as_deref(), "docker.update_done")
        );
    }

    #[test]
    fn copy_line() {
        assert_eq!(
            copy_cmd("/var/lib/docker", "/vol1/docker/engine").display(),
            "cp -a --reflink=auto /var/lib/docker/. /vol1/docker/engine/"
        );
    }

    #[test]
    fn include_is_refused_however_it_is_written() {
        for bad in [
            "include:\n  - other.yaml\n",
            "services: {}\ninclude : [x.yaml]\n",
            "\"include\": [x.yaml]\n",
            "'include' :\n  - x.yaml\n",
            "{\"include\": [\"/root/other.yaml\"], \"services\": {}}",
            "{include: [x], services: {}}",
            "  include:\n    - x.yaml\n  services: {}\n",
            "? include\n: [x.yaml]\n",
            "!!str include: [x.yaml]\n",
            // not YAML: refused when the key appears anywhere
            "include: [x\nservices: {\n",
        ] {
            assert!(refused_compose_keys(bad).is_some(), "{bad}");
        }
        for ok in [
            "services:\n  web:\n    image: x\n",
            "services:\n  include:\n    image: x\n",
            "includes: 1\n",
            "# include: x\n",
        ] {
            assert!(refused_compose_keys(ok).is_none(), "{ok}");
        }
    }

    #[test]
    fn after_an_update_only_the_replaced_pulled_images_go() {
        let img = |id: &str, digests: &[&str]| ImageSummary {
            id: id.into(),
            digests: digests.iter().map(|s| s.to_string()).collect(),
            ..Default::default()
        };
        let removable = vec![
            img("old", &["nginx@sha256:old"]),     // the stack ran it: replaced
            img("built", &[]),                     // the stack ran it, built here: kept
            img("other", &["redis@sha256:x"]),     // another project's: kept
            img("loaded", &[]),                    // `docker load`: kept
        ];
        let before = |id: &str| ServiceImage { service: "web".into(), image: "x".into(), image_id: id.into(), digest: None };
        let v = replaced_images(removable, &[before("old"), before("built")]);
        assert_eq!(v.iter().map(|i| i.id.as_str()).collect::<Vec<_>>(), ["old"]);
    }

    #[test]
    fn images_go_once_the_retention_lets_their_last_rollback_point_go() {
        let img = |id: &str| ImageSummary { id: id.into(), digests: vec![format!("nginx@sha256:{id}")], ..Default::default() };
        let si = |id: &str| ServiceImage { service: "web".into(), image: "nginx:1".into(), image_id: id.into(), digest: None };
        let snap = |id: &str, images: &[&str]| StackSnapshot {
            id: id.into(),
            created_s: 0,
            reason: "update".into(),
            images: images.iter().map(|i| si(i)).collect(),
        };
        let images = [img("v1"), img("v2"), img("v3"), img("v4"), img("other")];
        // v4 runs; the snapshots kept hold v2 and v3
        let used = BTreeSet::from(["v4".to_string()]);
        let kept = BTreeSet::from(["v2".to_string(), "v3".to_string()]);
        let removable = updates::removable_images(&images, &used, &kept, &[]);
        // the update itself replaced v3: held by the snapshot taken before it
        assert!(replaced_images(removable.clone(), &[si("v3")]).is_empty());
        // the retention deleted the snapshots of v1 and v2: v1 goes, v2 is still a rollback
        // point of a kept snapshot, and an image no snapshot of the stack held stays
        let gone = [snap("20261101T000000", &["v1"]), snap("20261102T000000", &["v2"])];
        let v = replaced_images(removable, &released_images(&gone));
        assert_eq!(v.iter().map(|i| i.id.as_str()).collect::<Vec<_>>(), ["v1"]);
        assert!(released_images(&[snap("20261103T000000", &[""])]).is_empty());
    }

    #[test]
    fn du_total_takes_a_total_after_a_vanished_file() {
        let out = |code: Option<i32>, stdout: &str| CmdOutput { code, stdout: stdout.into(), stderr: "du: cannot access 'x': No such file or directory\n".into() };
        assert_eq!(du_total(&out(Some(0), "4096\t/a\n8192\t/b\n")), Ok(12288));
        assert_eq!(du_total(&out(Some(1), "4096\t/a\n")), Ok(4096));
        assert!(du_total(&out(Some(1), "")).unwrap_err().contains("exited with 1"));
        assert!(du_total(&out(Some(2), "4096\t/a\n")).is_err());
        assert_eq!(du_total(&out(Some(0), "")), Err("du printed no size".into()));
        assert!(du_total(&out(None, "4096\t/a\n")).unwrap_err().contains("stopped"));
    }
}
