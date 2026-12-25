//! System updates (`/v1/updates/...`, public under `/api/v1/updates/...`).
//!
//! - The list comes from `apt-get -s full-upgrade` and `apt-get -s autoremove` (simulations,
//!   no lock), cached until `/var/lib/dpkg/status`, `/var/cache/apt/pkgcache.bin` or the
//!   lists change, or an `updates.*` task ends; one refresh at a time (S8). Nothing heavy
//!   runs on page load once the cache is warm. While an update task runs apt's state changes
//!   at every package: no background refresh starts then (the task's end computes the status
//!   once apt is done), and outside of them (unattended-upgrades, apt on the console) at most
//!   one every 30 seconds, so an open page never follows dpkg file by file.
//! - Check, install, autoremove and changelog are tasks (`updates.check`, `updates.install`,
//!   `updates.autoremove`, `updates.changelog`), one at a time. Write runs of apt go
//!   through `systemd-run` ([`apt`]: rynasd's sandbox makes `/usr` and `/boot` read-only).
//!   apt runs non-interactively
//!   (`DEBIAN_FRONTEND=noninteractive`, `--force-confdef --force-confold`: local conffiles
//!   are kept), needrestart only lists (`NEEDRESTART_MODE=l`). Removals are confirmed by name,
//!   checked at once against the cached simulation and again by the task against a fresh one.
//!   autoremove never runs by itself.
//! - A changelog ([`changelog`]) comes from rynas' GitHub release notes, the origin's
//!   changelog server or the candidate `.deb`, only the entries newer than the installed
//!   version; none available ends the task well with a message (issue #112).
//! - The kernel card reads `uname -r`, `/boot/vmlinuz-*` and, where a hardware module has a
//!   boot layer (`rynas_module::BootLayer`), its boot device (may mount it): cached 6 hours
//!   or until `/boot` changes (a kernel installed or removed by any apt run), a manual refresh
//!   at most once a minute.
//! - A daily check emits `updates:available` (warning with security updates, notice
//!   otherwise; resolved when nothing is left). Package lists are refreshed by apt's own
//!   `apt-daily.timer` (on the root SSD); the check runs `apt-get update` only when they are
//!   older than 36 hours.
//!
//! `--dry-system`: apt is never run (nor the boot layer's tool); the simulations come from
//! fixtures and the tasks only log what they would run.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime};

use axum::extract::rejection::JsonRejection;
use axum::extract::{Path as UrlPath, RawQuery, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use rynas_api_types::notify::{EventAction, NotifyCategory, NotifySeverity};
use rynas_api_types::updates::{
    AutoUpdates, AutoUpdatesState, AutoremoveRequest, InstallRequest, KernelStatus,
    UpdatesStatus,
};
use rynas_api_types::{TaskStarted, TaskStatus, error_codes};
use rynas_notify::Notifier;
use rynas_notify::event::{code, field, firing, resolved};
use rynas_tasks::{Cmd, TaskCtx};
use rynas_updates::apt::{parse_reboot_pkgs, parse_simulation, valid_package_name};
use rynas_updates::domain::unattended_installed;
use rynas_updates::{AUTO_KEY, fixtures, kernels};

use crate::ops::{Error, Ops, Res, user};
use crate::services::{docs, stage};

mod changelog;

const APT_GET: &str = "/usr/bin/apt-get";
const SIM_TIMEOUT: Duration = Duration::from_secs(90);
const KERNEL_TTL: Duration = Duration::from_secs(6 * 3600);
const KERNEL_MIN_REFRESH: Duration = Duration::from_secs(60);
const LISTS_MAX_AGE: Duration = Duration::from_secs(36 * 3600);
const NOTIFY_KEY: &str = "updates:available";
/// The background recomputation of the status ([`Updates::status_now`]); it does not make
/// the update actions wait.
pub const STATUS_TASK: &str = "updates.status";
/// A background refresh starts at least this long after the previous one ended: while dpkg
/// runs outside rynas (unattended-upgrades, apt on the console) every answer sees a new
/// stamp, and an open page would otherwise run the simulations back to back.
const REFRESH_GAP: Duration = Duration::from_secs(30);

/// What decides whether the cached simulation is still good (also the kernel answers of
/// [`crate::kernel_updates`] read from apt and dpkg).
#[derive(Clone, PartialEq, Eq, Debug)]
pub(crate) struct Stamp {
    files: Vec<Option<SystemTime>>,
    generation: u64,
}

/// The last computed status, kept in the state directory for the next rynasd: rynasd starts
/// again at every upgrade of rynas, and its first answer would otherwise wait for apt's
/// simulations (seconds on a slow CPU).
const STATUS_FILE: &str = "updates-status.json";

/// [`STATUS_FILE`]: the status and the times of apt's and dpkg's files it was computed under.
#[derive(serde::Serialize, serde::Deserialize)]
struct SavedStatus {
    /// [`Stamp::files`] as (seconds, nanoseconds) since the epoch.
    files: Vec<Option<(u64, u32)>>,
    status: UpdatesStatus,
}

/// [`Stamp::files`] as [`SavedStatus::files`] keeps them.
fn file_times(files: &[Option<SystemTime>]) -> Vec<Option<(u64, u32)>> {
    files
        .iter()
        .map(|t| t.and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok()).map(|d| (d.as_secs(), d.subsec_nanos())))
        .collect()
}

pub struct Updates {
    pub ops: Arc<Ops>,
    pub notifier: Arc<dyn Notifier>,
    pub dry: bool,
    /// Where rynas writes configuration (`/`, the dry root): unattended-upgrades' presence.
    pub config_root: PathBuf,
    /// Bumped when an `updates.*` task ends, but a changelog's (the cache is then stale).
    generation: AtomicU64,
    cache: std::sync::Mutex<Option<(Stamp, UpdatesStatus)>>,
    refresh: tokio::sync::Mutex<()>,
    /// When the last background refresh ([`STATUS_TASK`]) ended ([`REFRESH_GAP`]).
    last_refresh: std::sync::Mutex<Option<Instant>>,
    /// A background refresh waits for its gap to pass: the answers meanwhile start no other.
    refresh_later: AtomicBool,
    /// Held over "is one running?" and the start of a task: two requests at once start one.
    starting: std::sync::Mutex<()>,
    /// The kernel card: when it was read, `/boot`'s modification time then, the status.
    pub(crate) kernel: std::sync::Mutex<Option<(Instant, Option<SystemTime>, KernelStatus)>>,
    kernel_lock: tokio::sync::Mutex<()>,
    /// apt's and dpkg's kernel answers, kept per [`Stamp`] ([`crate::kernel_updates`]).
    pub(crate) kapt: std::sync::Mutex<crate::kernel_updates::KernelApt>,
    /// A hardware module's boot layer.
    boot: Option<Arc<dyn rynas_module::BootLayer>>,
    /// A hardware module's kernel channel ([`crate::kernel_updates`]).
    pub(crate) channel: Option<Arc<dyn rynas_module::KernelChannel>>,
    /// rynasd's state directory (the kernel state file).
    pub(crate) state_dir: PathBuf,
    /// The kernel feed last read (shared with its background refresh).
    pub(crate) feed: Arc<crate::kernel_updates::FeedStore>,
    /// Held by the kernel state file's read-modify-write.
    pub(crate) kstate_lock: std::sync::Mutex<()>,
    /// A hardware module runs a system layer (UPS or boot): it manages its apt sources
    /// itself, so the Debian backports switch is not offered ([`crate::backports`]).
    system_layer: bool,
}

pub type UpdState = Option<Arc<Updates>>;

fn upd(st: &UpdState) -> Res<Arc<Updates>> {
    st.clone().ok_or_else(|| {
        Error::new(
            StatusCode::SERVICE_UNAVAILABLE,
            error_codes::BACKEND_UNAVAILABLE,
            "updates are not enabled in this rynasd".into(),
        )
    })
}

fn ms(t: SystemTime) -> u64 {
    t.duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn now_ms() -> u64 {
    ms(SystemTime::now())
}

async fn mtime(p: &str) -> Option<SystemTime> {
    tokio::fs::metadata(p).await.ok()?.modified().ok()
}

/// apt-get with the options of every real run, in a transient unit outside rynasd's sandbox.
///
/// rynasd runs with `ProtectSystem=yes` (`/usr`, `/boot` read-only), `MemoryMax=256M` and
/// `NoNewPrivileges`: dpkg could not write packages, `update-initramfs` could not write
/// `/boot`, and a big upgrade could hit the memory limit. So the write runs of apt go through
/// `systemd-run --wait --pipe --collect` (a unit `rynas-apt-<n>` with the default service
/// environment); its output streams into the task log as usual. Simulations stay in rynasd
/// (read-only). Cancelling the task stops following the unit, not dpkg: an interrupted dpkg
/// is worse than a finished upgrade, and apt's own lock keeps a second run out meanwhile.
pub(crate) fn apt(args: &[&str], timeout: Duration) -> Cmd {
    apt_unit(timeout).cmd(
        [
            APT_GET,
            "-q",
            "-y",
            "-o",
            "Dpkg::Options::=--force-confdef",
            "-o",
            "Dpkg::Options::=--force-confold",
        ]
        .into_iter()
        .chain(args.iter().copied()),
    )
}

/// The transient unit of [`apt`] and [`dpkg_repair`].
fn apt_unit(timeout: Duration) -> rynas_tasks::Outside<'static> {
    rynas_tasks::Outside::new("rynas-apt", "rynas: apt-get (System > Updates)", timeout)
        .keep_running()
        .setenv(&[
            "DEBIAN_FRONTEND=noninteractive",
            "NEEDRESTART_MODE=l",
            "APT_LISTCHANGES_FRONTEND=none",
            "LC_ALL=C",
            DEFER_RESTART_ENV,
        ])
        .properties(&["Nice=5"])
}

/// dpkg's journal: numbered files are there only while dpkg runs, or after one that was cut
/// short (a power cut in the middle of an upgrade).
const DPKG_JOURNAL: &str = "/var/lib/dpkg/updates";

/// The test apt makes before it refuses every change with "dpkg was interrupted".
fn dpkg_interrupted(journal: &Path) -> bool {
    std::fs::read_dir(journal).is_ok_and(|d| {
        d.flatten()
            .any(|e| e.file_name().to_str().is_some_and(|n| n.bytes().all(|b| b.is_ascii_digit())))
    })
}

/// What apt asks for then: dpkg finishes the packages it had unpacked.
fn dpkg_repair() -> Cmd {
    apt_unit(Duration::from_secs(3600)).cmd(["dpkg", "--force-confdef", "--force-confold", "--configure", "-a"])
}

/// The repair a change of packages needs first: `None` unless a dpkg below `root` was cut
/// short.
pub(crate) fn interrupted_dpkg_repair(root: &Path) -> Option<Cmd> {
    dpkg_interrupted(&rynas_config::files::under_root(root, Path::new(DPKG_JOURNAL))).then(dpkg_repair)
}

/// Finishes what an interrupted dpkg left, or apt would refuse every change until somebody
/// runs `dpkg --configure -a` on the console: before every install or removal of a task. A
/// failure is only logged: apt then says what is wrong (another dpkg that runs right now, for
/// one). `dry`: a dry system, nothing is run.
pub(crate) async fn finish_interrupted_dpkg(ctx: &TaskCtx, dry: bool) {
    let Some(cmd) = (!dry).then(|| interrupted_dpkg_repair(Path::new("/"))).flatten() else { return };
    ctx.log("dpkg was interrupted: finishing the packages it had unpacked first");
    if let Err(e) = ctx.run(&cmd).await {
        ctx.log(&format!("dpkg --configure -a: {e}"));
    }
}

/// A simulation (no lock, so it also works while dpkg runs).
fn apt_sim(args: &[&str]) -> Cmd {
    Cmd::new(APT_GET)
        .args(["-s", "-q", "-o", "Debug::NoLocking=true"])
        .args(args)
        .env_clear()
        .timeout(SIM_TIMEOUT)
}

/// In the environment of every apt run of rynasd ([`apt`]). rynas's postinst then does not
/// restart rynasd in the middle of the run: that stopped the task following apt ("interrupted:
/// rynasd stopped while it was running"), and the end of the `--pipe` it read apt's output
/// from made apt fail with code 100 after the packages were in (issue #92). The postinst
/// writes [`RESTART_PENDING`] instead, and rynasd restarts once the run has ended
/// ([`spawn_deferred_restart`]). Unattended upgrades and apt on the console restart it at once,
/// as before.
pub const DEFER_RESTART_ENV: &str = "RYNAS_DEFER_RESTART=1";

/// Written by rynas's postinst when an apt run of rynasd upgraded it (see [`DEFER_RESTART_ENV`]).
pub const RESTART_PENDING: &str = "/run/rynas/restart-pending";

/// An apt run of rynasd ([`apt`], units `rynas-apt-*`) is still going.
fn apt_running(sys: &dyn rynas_config::System) -> bool {
    let list = Cmd::new("systemctl").args([
        "list-units",
        "--no-legend",
        "--plain",
        "--state=active,activating,deactivating",
        "--",
        "rynas-apt-*",
    ]);
    // not known: as if it still ran (the next check, a little later, decides)
    sys.output(&list).map(|o| !o.stdout.trim().is_empty()).unwrap_or(true)
}

/// Restarts rynasd when an apt run upgraded it ([`RESTART_PENDING`]) and no apt run of rynasd
/// is going on any more. True once the restart is asked of systemd.
fn restart_if_pending(sys: &dyn rynas_config::System, pending: &Path) -> bool {
    if !pending.exists() || apt_running(sys) {
        return false;
    }
    tracing::info!("rynas was upgraded by an apt run of rynasd, now over: restarting rynasd");
    // --no-block: systemd stops this rynasd after the answer, the way any stop goes
    match sys.run(&Cmd::new("systemctl").args(["restart", "--no-block", "rynasd.service"])) {
        Ok(_) => {
            // only now: a restart systemd did not take is asked again at the next look
            let _ = std::fs::remove_file(pending);
            true
        }
        Err(e) => {
            tracing::warn!("restart of rynasd after the upgrade: {e}");
            false
        }
    }
}

/// The restart of rynasd that rynas's postinst left for after an apt run of rynasd (see
/// [`DEFER_RESTART_ENV`]): looked at when a task ends (its result is saved by then) and, while a
/// restart is pending, every 30 seconds. Nothing on a dry system.
pub fn spawn_deferred_restart(ops: Arc<Ops>, dry: bool) {
    if dry {
        return;
    }
    // this rynasd is the one any pending restart was for
    let _ = std::fs::remove_file(RESTART_PENDING);
    let mut rx = ops.tasks.subscribe();
    tokio::spawn(async move {
        loop {
            let pending = Path::new(RESTART_PENDING).exists();
            let ended = async {
                loop {
                    match rx.recv().await {
                        Ok(ev) if ev.kind == rynas_api_types::TaskEventKind::Finished => return true,
                        Ok(_) => {}
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => return true,
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => return false,
                    }
                }
            };
            tokio::select! {
                more = ended => if !more { return },
                _ = tokio::time::sleep(Duration::from_secs(30)), if pending => {}
            }
            let o = ops.clone();
            let done = tokio::task::spawn_blocking(move || restart_if_pending(o.config.system(), Path::new(RESTART_PENDING)))
                .await
                .unwrap_or(false);
            if done {
                return;
            }
        }
    });
}

impl Updates {
    pub fn new(ops: Arc<Ops>, notifier: Arc<dyn Notifier>, dry: bool, config_root: PathBuf) -> Self {
        Self {
            ops,
            notifier,
            dry,
            config_root,
            generation: AtomicU64::new(0),
            cache: std::sync::Mutex::new(None),
            refresh: tokio::sync::Mutex::new(()),
            last_refresh: std::sync::Mutex::new(None),
            refresh_later: AtomicBool::new(false),
            starting: std::sync::Mutex::new(()),
            kernel: std::sync::Mutex::new(None),
            kernel_lock: tokio::sync::Mutex::new(()),
            kapt: std::sync::Mutex::new(Default::default()),
            boot: None,
            channel: None,
            state_dir: PathBuf::from("/var/lib/rynas"),
            feed: Arc::default(),
            kstate_lock: std::sync::Mutex::new(()),
            system_layer: false,
        }
    }

    /// A hardware module's kernel channel.
    pub fn with_kernel_channel(mut self, c: Option<Arc<dyn rynas_module::KernelChannel>>) -> Self {
        self.channel = c;
        self
    }

    /// rynasd's state directory.
    pub fn with_state_dir(mut self, dir: PathBuf) -> Self {
        self.state_dir = dir;
        self
    }

    /// A hardware module's system layer is present (no backports switch then).
    pub fn with_system_layer(mut self, on: bool) -> Self {
        self.system_layer = on;
        self
    }

    pub fn system_layer(&self) -> bool {
        self.system_layer
    }

    /// The boot layer of a hardware module (its boot device on the kernel card).
    pub fn with_boot(mut self, boot: Option<Arc<dyn rynas_module::BootLayer>>) -> Self {
        self.boot = boot;
        self
    }

    pub(crate) fn apt_present(&self) -> bool {
        self.dry || Path::new(APT_GET).exists()
    }

    pub(crate) async fn stamp(&self) -> Stamp {
        let mut files = Vec::new();
        if !self.dry {
            for p in [
                "/var/lib/dpkg/status",
                "/var/cache/apt/pkgcache.bin",
                "/var/lib/apt/lists",
            ] {
                files.push(mtime(p).await);
            }
        }
        Stamp {
            files,
            generation: self.generation.load(Ordering::Relaxed),
        }
    }

    /// Runs a simulation (or answers the fixture on a dry system).
    pub(crate) async fn simulate(&self, args: &[&str], fixture: &'static str) -> Result<String, String> {
        if self.dry {
            return Ok(fixture.to_string());
        }
        let o = apt_sim(args)
            .run(None, None)
            .await
            .map_err(|e| format!("apt-get -s {}: {e}", args.join(" ")))?;
        if !o.success() {
            let last = o.stderr.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("");
            return Err(format!("apt-get -s {}: exit code {:?}: {last}", args.join(" "), o.code));
        }
        Ok(o.stdout)
    }

    async fn compute(&self) -> UpdatesStatus {
        let mut s = UpdatesStatus {
            apt: self.apt_present(),
            read_at_ms: now_ms(),
            ..Default::default()
        };
        if !s.apt {
            return s;
        }
        s.lists_updated_ms = if self.dry {
            Some(now_ms().saturating_sub(3 * 3600 * 1000))
        } else {
            let a = mtime("/var/lib/apt/lists").await;
            let b = mtime("/var/cache/apt/pkgcache.bin").await;
            a.max(b).map(ms)
        };
        // both read-only and independent: the first answer after a start waits for the
        // longer of the two, not their sum
        let (full, auto) = tokio::join!(
            self.simulate(&["full-upgrade"], fixtures::FULL_UPGRADE),
            self.simulate(&["autoremove"], fixtures::AUTOREMOVE)
        );
        match full {
            Ok(text) => {
                let sim = parse_simulation(&text);
                s.packages = sim.packages;
                s.removals = sim.removals;
                s.held = sim.held;
            }
            Err(e) => s.error = Some(e),
        }
        match auto {
            Ok(text) => s.autoremovable = parse_simulation(&text).removals,
            Err(e) => {
                s.error.get_or_insert(e);
            }
        }
        s
    }

    /// A running or queued `updates.*` task (not [`STATUS_TASK`]) other than `except`. Every
    /// task is looked at, not only the newest ones: an upgrade may run for hours while other
    /// tasks come and go, and the busy lock must still see it.
    fn active_update(&self, except: Option<&str>) -> Option<String> {
        self.ops
            .tasks
            .list(usize::MAX)
            .into_iter()
            .find(|t| {
                Some(t.id.as_str()) != except
                    && t.kind.starts_with("updates.") && t.kind != STATUS_TASK
                    && matches!(t.status, TaskStatus::Running | TaskStatus::Queued)
            })
            .map(|t| t.id)
    }

    /// A running or queued `updates.*` task other than `me`.
    pub(crate) fn running_other(&self, me: &str) -> Option<String> {
        self.active_update(Some(me))
    }

    pub(crate) fn running_task(&self) -> Option<String> {
        self.active_update(None)
    }

    /// The cached status (recomputed when apt's state changed), with the live fields.
    pub async fn status(&self, force: bool) -> UpdatesStatus {
        let stamp = self.stamp().await;
        let cached = |stamp: &Stamp| {
            self.cache
                .lock()
                .expect("cache lock")
                .as_ref()
                .filter(|(s, _)| s == stamp)
                .map(|(_, v)| v.clone())
        };
        let mut s = match (force, cached(&stamp)) {
            (false, Some(v)) => v,
            _ => {
                let _g = self.refresh.lock().await;
                // another request may have refreshed it meanwhile
                match (force, cached(&stamp)) {
                    (false, Some(v)) => v,
                    _ => {
                        let v = self.compute().await;
                        *self.cache.lock().expect("cache lock") = Some((stamp.clone(), v.clone()));
                        self.save(&stamp, &v).await;
                        v
                    }
                }
            }
        };
        self.live(&mut s).await;
        s
    }

    /// The answer of `GET /v1/updates`: the cached status when apt's state did not change;
    /// when it did, the last status marked `refreshing` while task `updates.status` computes
    /// the new one (apt's simulations never run inside the request). After a start of rynasd
    /// the last status is the one an earlier rynasd saved ([`STATUS_FILE`]); only a first
    /// answer with none (a new install) waits for the simulations.
    ///
    /// While an update task runs, the last status is answered as it is (with that task in
    /// `running_task`): dpkg changes the stamp at every package, and the task's end computes
    /// the status anyway once apt is done.
    pub async fn status_now(self: &Arc<Self>) -> UpdatesStatus {
        let stamp = self.stamp().await;
        let mut last = self.cache.lock().expect("cache lock").clone();
        if last.is_none() {
            last = self.load_saved(&stamp).await;
        }
        match last {
            Some((st, mut v)) => {
                if st != stamp && self.running_task().is_none() {
                    v.refreshing = true;
                    self.refresh_in_background();
                }
                self.live(&mut v).await;
                v
            }
            None => self.status(false).await,
        }
    }

    /// The status an earlier rynasd saved ([`STATUS_FILE`]), put in the cache: under `stamp`
    /// when apt's and dpkg's files are those it was computed under and no update task ended
    /// since this start, else under a stamp nothing matches (answered `refreshing` while it is
    /// computed again). A status computed meanwhile wins. Never on a dry system.
    async fn load_saved(&self, stamp: &Stamp) -> Option<(Stamp, UpdatesStatus)> {
        if self.dry {
            return None;
        }
        let bytes = tokio::fs::read(self.state_dir.join(STATUS_FILE)).await.ok()?;
        let saved: SavedStatus = serde_json::from_slice(&bytes).ok()?;
        let same = stamp.generation == 0 && saved.files == file_times(&stamp.files);
        let under = if same { stamp.clone() } else { Stamp { files: Vec::new(), generation: u64::MAX } };
        let mut cache = self.cache.lock().expect("cache lock");
        Some(cache.get_or_insert((under, saved.status)).clone())
    }

    /// Keeps `s`, computed under `stamp`, for the next rynasd ([`STATUS_FILE`], written whole
    /// then renamed); a failure only costs that rynasd's first answer its wait.
    async fn save(&self, stamp: &Stamp, s: &UpdatesStatus) {
        if self.dry {
            return;
        }
        let Ok(j) = serde_json::to_vec(&SavedStatus { files: file_times(&stamp.files), status: s.clone() }) else { return };
        let path = self.state_dir.join(STATUS_FILE);
        let new = self.state_dir.join(format!("{STATUS_FILE}.new"));
        let r = match tokio::fs::write(&new, &j).await {
            Ok(()) => tokio::fs::rename(&new, &path).await,
            Err(e) => Err(e),
        };
        if let Err(e) = r {
            tracing::info!("updates: {}: {e}", path.display());
        }
    }

    /// How long a background refresh waits: until [`REFRESH_GAP`] after the end of the last one.
    fn refresh_wait(last: Option<Instant>, now: Instant) -> Duration {
        last.map_or(Duration::ZERO, |l| REFRESH_GAP.saturating_sub(now.saturating_duration_since(l)))
    }

    /// Task [`STATUS_TASK`]: recomputes the cached status and re-evaluates the notification;
    /// one at a time, started at least [`REFRESH_GAP`] after the last one ended (meanwhile
    /// one delayed start waits, outside the task list). Neither runs when an update task
    /// started meanwhile: apt's state is half written then, and that task's end does both.
    pub fn refresh_in_background(self: &Arc<Self>) {
        let last = *self.last_refresh.lock().unwrap_or_else(|e| e.into_inner());
        let wait = Self::refresh_wait(last, Instant::now());
        if wait.is_zero() {
            self.start_refresh();
            return;
        }
        if self.refresh_later.swap(true, Ordering::AcqRel) {
            return;
        }
        let me = self.clone();
        tokio::spawn(async move {
            tokio::time::sleep(wait).await;
            me.refresh_later.store(false, Ordering::Release);
            me.start_refresh();
        });
    }

    fn start_refresh(self: &Arc<Self>) {
        let me = self.clone();
        let r = self.ops.tasks.spawn_once(STATUS_TASK, "apt", crate::scheduler::SCHEDULER_USER, move |ctx| async move {
            if let Some(id) = me.running_task() {
                ctx.log(&format!("an update task runs ({id}): its end reads the available updates"));
                return Ok(());
            }
            ctx.log("apt's state changed: reading the available updates again");
            let s = me.status(false).await;
            *me.last_refresh.lock().unwrap_or_else(|e| e.into_inner()) = Some(Instant::now());
            if me.running_task().is_none() {
                me.notify(&s);
            }
            Ok(())
        });
        if let Err(e) = r {
            tracing::warn!("updates: {STATUS_TASK}: {e}");
        }
    }

    /// The fields read live at every answer (reboot, running task, unattended-upgrades,
    /// kernel holds).
    async fn live(&self, s: &mut UpdatesStatus) {
        if self.dry {
            s.reboot_required = true;
            s.reboot_packages = vec!["linux-image-amd64".into()];
        } else {
            s.reboot_required = tokio::fs::metadata("/var/run/reboot-required").await.is_ok();
            s.reboot_packages = tokio::fs::read_to_string("/var/run/reboot-required.pkgs")
                .await
                .map(|t| parse_reboot_pkgs(&t))
                .unwrap_or_default();
        }
        s.running_task = self.running_task();
        s.unattended_installed = unattended_installed(&self.config_root);
        s.kernel_held = self.kernel_held().await;
    }

    pub(crate) fn task_done(&self) {
        self.generation.fetch_add(1, Ordering::Relaxed);
    }

    /// `updates:available` firing or resolved.
    pub fn notify(&self, s: &UpdatesStatus) {
        if !s.apt || s.error.is_some() {
            return;
        }
        let n = s.packages.len();
        if n == 0 {
            self.notifier.emit(code(
                resolved(NotifyCategory::Update, "updates", NOTIFY_KEY, "The system is up to date"),
                "updates.up_to_date",
            ));
            return;
        }
        let sec = s.security_count();
        let updates = rynas_api_types::notify::english_plural(n as u64, "update", "updates");
        let (sev, title) = if sec > 0 {
            (
                NotifySeverity::Warning,
                format!("{n} {updates} available, {sec} for security"),
            )
        } else {
            (NotifySeverity::Notice, format!("{n} {updates} available"))
        };
        let mut ev = firing(NotifyCategory::Update, sev, "updates", NOTIFY_KEY, title);
        let mut names: Vec<&str> = s.packages.iter().map(|p| p.name.as_str()).take(20).collect();
        if n > 20 {
            names.push("…");
        }
        ev.body = format!("Packages: {}.", names.join(", "));
        ev.actions = vec![EventAction {
            label: "Open updates".into(),
            url: "/system/updates".into(),
        }];
        let ev = field(code(ev, "updates.available"), "updates", n);
        let ev = field(ev, "packages", names.join(", "));
        // no field when there are none: the title without the security part is chosen
        self.notifier.emit(if sec > 0 { field(ev, "security", sec) } else { ev });
    }

    /// Starts an `updates.*` task, refusing a second one (409 `busy`). When it ends the cache
    /// is refreshed and the notification re-evaluated.
    pub(crate) fn spawn<F, Fut>(self: &Arc<Self>, kind: &str, who: &str, job: F) -> Res<Response>
    where
        F: FnOnce(Arc<Updates>, TaskCtx) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = Result<(), String>> + Send + 'static,
    {
        // the task is in the list (queued) when its start returns: the next caller sees it
        let _starting = self.starting.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(id) = self.running_task() {
            return Err(Error::new(
                StatusCode::CONFLICT,
                error_codes::BUSY,
                format!("another update task is running ({id})"),
            ));
        }
        let me = self.clone();
        // reading a changelog changes nothing in apt's state: the cached status stays good
        let notify = kind != "updates.changelog";
        let id = self.ops.tasks.spawn(kind, who, move |ctx| async move {
            let r = job(me.clone(), ctx).await;
            if notify {
                me.task_done();
                let s = me.status(false).await;
                me.notify(&s);
            }
            r
        })?;
        Ok((StatusCode::ACCEPTED, Json(TaskStarted { task_id: id })).into_response())
    }

    /// Runs `cmd` in the task, or only logs it on a dry system.
    pub(crate) async fn run(&self, ctx: &TaskCtx, cmd: Cmd) -> Result<String, String> {
        if self.dry {
            ctx.log(&format!("dry system, not run: {}", cmd.display()));
            tokio::time::sleep(Duration::from_millis(600)).await;
            return Ok(String::new());
        }
        ctx.run(&cmd).await.map(|o| o.stdout).map_err(|e| e.to_string())
    }

    // ------------------------------------------------------------------ kernel

    /// The kernel status already read (no boot device access), however old.
    pub fn kernel_cached(&self) -> Option<KernelStatus> {
        self.kernel
            .lock()
            .expect("kernel lock")
            .as_ref()
            .map(|(_, _, k)| k.clone())
    }

    /// The kernel card: kept [`KERNEL_TTL`] (a refresh: [`KERNEL_MIN_REFRESH`]) unless `/boot`
    /// changed since it was read: "Install all", "Clean up", a kernel task that failed after
    /// apt ran, unattended-upgrades or apt on the console add or remove kernel images there.
    pub async fn kernel(&self, refresh: bool) -> KernelStatus {
        let boot = if self.dry { None } else { mtime("/boot").await };
        let fresh = |max: Duration| {
            self.kernel
                .lock()
                .expect("kernel lock")
                .as_ref()
                .filter(|(t, b, _)| t.elapsed() < max && *b == boot)
                .map(|(_, _, k)| k.clone())
        };
        if let Some(k) = fresh(if refresh { KERNEL_MIN_REFRESH } else { KERNEL_TTL }) {
            return k;
        }
        let _g = self.kernel_lock.lock().await;
        if let Some(k) = fresh(KERNEL_MIN_REFRESH) {
            return k;
        }
        // `/boot` as it was before the read: a change during it is seen by the next one
        let k = self.read_kernel().await;
        *self.kernel.lock().expect("kernel lock") = Some((Instant::now(), boot, k.clone()));
        k
    }

    async fn read_kernel(&self) -> KernelStatus {
        let mut k = KernelStatus {
            read_at_ms: Some(now_ms()),
            ..Default::default()
        };
        if self.dry {
            k.running = "6.12.48-amd64".into();
            k.installed = vec!["6.12.48-amd64".into(), "6.12.41-amd64".into()];
        } else {
            k.running = tokio::fs::read_to_string("/proc/sys/kernel/osrelease")
                .await
                .map(|s| s.trim().to_string())
                .unwrap_or_default();
            let mut names = Vec::new();
            if let Ok(mut rd) = tokio::fs::read_dir("/boot").await {
                while let Ok(Some(e)) = rd.next_entry().await {
                    names.push(e.file_name().to_string_lossy().into_owned());
                }
            }
            k.installed = kernels::installed_kernels(names);
        }
        let Some(boot) = self.boot.clone() else {
            return k;
        };
        k.boot_layer = true;
        let read = tokio::task::spawn_blocking(move || boot.status())
            .await
            .map_err(|e| e.to_string())
            .and_then(|r| r);
        match read {
            Ok(d) => {
                // the dry system's kernels are the boot device's
                if self.dry {
                    let rel = |k: &Option<rynas_api_types::updates::BootKernel>| {
                        k.as_ref().and_then(|k| k.release.clone())
                    };
                    if let Some(r) = rel(&d.kernel) {
                        k.running = r;
                        k.installed = [rel(&d.kernel), rel(&d.kernel_old)]
                            .into_iter()
                            .flatten()
                            .collect();
                    }
                }
                k.boot = Some(d)
            }
            Err(e) => {
                tracing::warn!("boot layer: {e}");
                k.error = Some(e);
            }
        }
        k
    }
}

pub fn router(st: UpdState) -> Router {
    Router::new()
        .route("/v1/updates", get(status_get))
        .route("/v1/updates/check", post(check))
        .route("/v1/updates/install", post(install))
        .route("/v1/updates/autoremove", post(autoremove))
        .route("/v1/updates/packages/{name}/changelog", post(changelog))
        .route("/v1/updates/auto", get(auto_get).put(auto_put))
        .route("/v1/updates/kernel", get(kernel_get))
        .with_state(st.clone())
        .merge(crate::kernel_updates::router(st.clone()))
        .merge(crate::backports::router(st.clone()))
        .merge(crate::repositories::router(st))
}

async fn status_get(State(st): State<UpdState>) -> Res<Json<UpdatesStatus>> {
    let u = upd(&st)?;
    Ok(Json(u.status_now().await))
}

fn no_apt() -> Error {
    Error::not_found("apt is not installed on this machine")
}

async fn check(State(st): State<UpdState>, hd: HeaderMap) -> Res<Response> {
    let (u, who) = (upd(&st)?, user(&hd)?);
    if !u.apt_present() {
        return Err(no_apt());
    }
    u.spawn("updates.check", &who, |u, ctx| async move {
        u.run(&ctx, apt(&["update"], Duration::from_secs(600))).await?;
        Ok(())
    })
}

fn not_confirmed(missing: &[String]) -> Error {
    Error::new(
        StatusCode::BAD_REQUEST,
        error_codes::CONFIRMATION_REQUIRED,
        format!("the upgrade would remove {}: confirm them", missing.join(", ")),
    )
    .field("confirm_removals")
}

async fn install(
    State(st): State<UpdState>,
    hd: HeaderMap,
    body: Result<Json<InstallRequest>, JsonRejection>,
) -> Res<Response> {
    let (u, who) = (upd(&st)?, user(&hd)?);
    let Json(req) = body?;
    if !u.apt_present() {
        return Err(no_apt());
    }
    if req.packages.len() > 2000 {
        return Err(Error::invalid("packages", "too many packages"));
    }
    if let Some(bad) = req.packages.iter().find(|p| !valid_package_name(p)) {
        return Err(Error::invalid("packages", format!("{bad:?} is not a package name")));
    }
    // checked at once against the cached simulation (a full upgrade), then by the task
    if req.packages.is_empty() {
        let s = u.status(false).await;
        let missing: Vec<String> = s
            .removals
            .iter()
            .filter(|r| !req.confirm_removals.contains(r))
            .cloned()
            .collect();
        if !missing.is_empty() {
            return Err(not_confirmed(&missing));
        }
    }
    u.spawn("updates.install", &who, move |u, ctx| async move {
        let mut args: Vec<&str> = Vec::new();
        if req.packages.is_empty() {
            args.push("full-upgrade");
        } else {
            args.extend(["install", "--only-upgrade", "--"]);
            args.extend(req.packages.iter().map(String::as_str));
        }
        finish_interrupted_dpkg(&ctx, u.dry).await;
        ctx.log("simulating first: packages to remove must have been confirmed");
        let sim = u
            .simulate(&args, fixtures::FULL_UPGRADE)
            .await
            .map(|t| parse_simulation(&t))?;
        let missing: Vec<&String> = sim
            .removals
            .iter()
            .filter(|r| !req.confirm_removals.contains(r))
            .collect();
        if !missing.is_empty() {
            return Err(format!(
                "the upgrade would now also remove {}: nothing done, check again and confirm",
                missing.iter().map(|s| s.as_str()).collect::<Vec<_>>().join(", ")
            ));
        }
        ctx.log(&format!(
            "{} packages to upgrade or install, {} to remove",
            sim.packages.len(),
            sim.removals.len()
        ));
        u.run(&ctx, apt(&args, Duration::from_secs(3 * 3600))).await?;
        Ok(())
    })
}

async fn autoremove(
    State(st): State<UpdState>,
    hd: HeaderMap,
    body: Result<Json<AutoremoveRequest>, JsonRejection>,
) -> Res<Response> {
    let (u, who) = (upd(&st)?, user(&hd)?);
    let Json(req) = body?;
    if !u.apt_present() {
        return Err(no_apt());
    }
    let mut want = req.packages.clone();
    want.sort();
    want.dedup();
    if want.is_empty() {
        return Err(Error::invalid("packages", "nothing to remove"));
    }
    let s = u.status(false).await;
    if s.autoremovable != want {
        return Err(Error::new(
            StatusCode::BAD_REQUEST,
            error_codes::CONFIRMATION_REQUIRED,
            format!("autoremove would remove {}", s.autoremovable.join(", ")),
        )
        .field("packages"));
    }
    u.spawn("updates.autoremove", &who, move |u, ctx| async move {
        finish_interrupted_dpkg(&ctx, u.dry).await;
        let now = u
            .simulate(&["autoremove"], fixtures::AUTOREMOVE)
            .await
            .map(|t| parse_simulation(&t).removals)?;
        if now != want {
            return Err(format!(
                "autoremove would now remove {}: nothing done",
                now.join(", ")
            ));
        }
        ctx.log(&format!("removing {}", want.join(", ")));
        u.run(&ctx, apt(&["autoremove"], Duration::from_secs(1800))).await?;
        Ok(())
    })
}

async fn changelog(
    State(st): State<UpdState>,
    hd: HeaderMap,
    UrlPath(name): UrlPath<String>,
) -> Res<Response> {
    let (u, who) = (upd(&st)?, user(&hd)?);
    if !valid_package_name(&name) {
        return Err(Error::bad_request("invalid package name"));
    }
    if !u.apt_present() {
        return Err(no_apt());
    }
    u.spawn("updates.changelog", &who, move |u, ctx| async move {
        if u.dry {
            ctx.log(&format!("{name} (1.0-2) trixie; urgency=medium\n\n  * Dry system: no changelog downloaded.\n"));
            return Ok(());
        }
        // network: GitHub (rynas' own packages), the origin's changelog server, the archive
        changelog::read(&ctx, &name).await
    })
}

fn auto_state(u: &Updates, owner: &str) -> Res<AutoUpdatesState> {
    let (eff, cur, _): (AutoUpdates, AutoUpdates, Option<AutoUpdates>) =
        docs(&u.ops.config, owner, AUTO_KEY)?;
    Ok(AutoUpdatesState {
        pending: (eff != cur).then_some(eff),
        applied: cur,
        unattended_installed: unattended_installed(&u.config_root),
    })
}

async fn auto_get(State(st): State<UpdState>, hd: HeaderMap) -> Res<Json<AutoUpdatesState>> {
    let (u, owner) = (upd(&st)?, user(&hd)?);
    let r = tokio::task::spawn_blocking(move || auto_state(&u, &owner))
        .await
        .map_err(Error::internal)??;
    Ok(Json(r))
}

async fn auto_put(
    State(st): State<UpdState>,
    hd: HeaderMap,
    body: Result<Json<AutoUpdates>, JsonRejection>,
) -> Res<Json<AutoUpdatesState>> {
    let (u, owner) = (upd(&st)?, user(&hd)?);
    let Json(req) = body?;
    let r = tokio::task::spawn_blocking(move || {
        stage(&u.ops.config, &owner, AUTO_KEY, &req)?;
        // the automatic kernel installation runs in the same window
        crate::system_tasks::stage_kernel(&u.ops.config, &owner, AUTO_KEY)?;
        auto_state(&u, &owner)
    })
    .await
    .map_err(Error::internal)??;
    Ok(Json(r))
}

async fn kernel_get(State(st): State<UpdState>, RawQuery(q): RawQuery) -> Res<Json<KernelStatus>> {
    let u = upd(&st)?;
    let refresh = q.is_some_and(|q| q.split('&').any(|kv| kv == "refresh=1"));
    Ok(Json(u.kernel(refresh).await))
}

/// The updates service of this rynasd, for its scheduled check.
pub static SVC: std::sync::OnceLock<Arc<Updates>> = std::sync::OnceLock::new();

/// The scheduled "updates available" check (scheduler task `updates-check`: ten minutes
/// after boot, then every 24 hours; before S3 a loop of rynasd): the task `updates.check`
/// refreshes the package lists when they are older than [`LISTS_MAX_AGE`] and no other
/// update task runs, then the notification is re-evaluated (by the other task's end when
/// one runs).
pub fn spawn_scheduled_check(who: &str) -> Res<String> {
    let u = SVC
        .get()
        .cloned()
        .ok_or_else(|| Error::internal("updates are not enabled in this rynasd"))?;
    let me = u.clone();
    Ok(u.ops.tasks.spawn("updates.check", who, move |ctx| async move {
        if !me.apt_present() {
            ctx.log("apt is not installed: nothing to check");
            return Ok(());
        }
        let s = me.status(false).await;
        let old = s
            .lists_updated_ms
            .is_none_or(|t| now_ms().saturating_sub(t) > LISTS_MAX_AGE.as_millis() as u64);
        // another update task (an upgrade, an install) runs: its apt must not be disturbed
        let other = me.running_other(ctx.id()).is_some();
        let r = if old && !me.dry && !other {
            ctx.log("the package lists are old: refreshing them");
            let r = me.run(&ctx, apt(&["update"], Duration::from_secs(600))).await.map(|_| ());
            me.task_done();
            r
        } else {
            ctx.log("the package lists are recent");
            Ok(())
        };
        // while another update task runs apt's state is half written: that task's end
        // re-evaluates the notification with the final one
        if !other {
            let s = me.status(false).await;
            me.notify(&s);
        }
        // unsupported software sources (System › Software repositories)
        crate::repositories::notify_now(&me).await;
        // the kernel holds, and a newer kernel in the kernel policy's notify mode
        if !other {
            crate::kernel_updates::check_holds(&me, &ctx).await;
        }
        me.kernel_notify().await;
        r
    })?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn apt_runs_outside_the_sandbox() {
        let c = apt(&["full-upgrade"], Duration::from_secs(1)).display();
        assert!(c.starts_with("systemd-run --wait --pipe --collect --quiet"), "{c}");
        assert!(c.contains("--setenv=DEBIAN_FRONTEND=noninteractive"), "{c}");
        // an upgrade is never cut short by systemd: dpkg runs to its end
        assert!(!c.contains("RuntimeMaxSec"), "{c}");
        assert!(c.contains("--property=Nice=5"), "{c}");
        // rynas's postinst leaves the restart of rynasd for after the run
        assert!(c.contains("--setenv=RYNAS_DEFER_RESTART=1"), "{c}");
        assert!(
            c.contains("-- /usr/bin/apt-get -q -y -o Dpkg::Options::=--force-confdef -o Dpkg::Options::=--force-confold full-upgrade"),
            "{c}"
        );
        // simulations stay in rynasd
        assert!(apt_sim(&["autoremove"]).display().starts_with("/usr/bin/apt-get -s"));
    }

    #[test]
    fn an_interrupted_dpkg_is_seen_the_way_apt_sees_it() {
        let dir = tempfile::tempdir().unwrap();
        let journal = dir.path().join(DPKG_JOURNAL.trim_start_matches('/'));
        assert!(interrupted_dpkg_repair(dir.path()).is_none());
        std::fs::create_dir_all(&journal).unwrap();
        std::fs::write(journal.join("tmp.i"), "").unwrap();
        assert!(interrupted_dpkg_repair(dir.path()).is_none());
        std::fs::write(journal.join("0003"), "").unwrap();
        let c = interrupted_dpkg_repair(dir.path()).expect("cut short").display();
        assert!(c.ends_with("-- dpkg --force-confdef --force-confold --configure -a"), "{c}");
        assert!(c.contains("--setenv=RYNAS_DEFER_RESTART=1"), "{c}");
    }

    /// An upgrade of rynas by an apt run of rynasd restarts rynasd once, after the run.
    #[test]
    fn a_restart_left_by_the_postinst_happens_once() {
        let dir = tempfile::tempdir().unwrap();
        let pending = dir.path().join("restart-pending");
        let sys = rynas_config::MemorySystem::new("nas");
        // nothing pending: nothing asked of systemd
        assert!(!restart_if_pending(&sys, &pending));
        assert!(sys.state().calls.is_empty());
        std::fs::write(&pending, "").unwrap();
        assert!(restart_if_pending(&sys, &pending));
        let calls = sys.state().calls.clone();
        assert!(calls[0].starts_with("run systemctl list-units"), "{calls:?}");
        assert_eq!(calls[1], "run systemctl restart --no-block rynasd.service");
        assert!(!pending.exists());
        assert!(!restart_if_pending(&sys, &pending));
        assert_eq!(sys.state().calls.len(), 2);
    }

    /// The scheduled check sees an upgrade that runs (the check itself is not "another update
    /// task"): it must not refresh the lists under it.
    #[tokio::test]
    async fn the_check_sees_another_update_task_not_itself() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = Arc::new(
            rynas_config::Config::open(
                rynas_config::ConfigOptions::new(dir.path().join("state"), dir.path()),
                Arc::new(rynas_config::MemorySystem::new("nas")),
                vec![],
            )
            .unwrap(),
        );
        let tasks = rynas_tasks::TaskManager::new(dir.path().join("tasks"), "nas", rynas_tasks::TaskConfig::default()).unwrap();
        let ops = Arc::new(Ops::new(cfg, tasks));
        let u = Updates::new(ops.clone(), Arc::new(rynas_notify::MemoryNotifier::default()), true, dir.path().into());
        let gate = Arc::new(tokio::sync::Notify::new());
        let g = gate.clone();
        let check = ops.tasks.spawn("updates.check", "rynas", move |_| async move {
            g.notified().await;
            Ok(())
        }).unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(u.running_other(&check), None, "the check alone");
        let g2 = gate.clone();
        let install = ops.tasks.spawn("updates.install", "admin", move |_| async move {
            g2.notified().await;
            Ok(())
        }).unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(u.running_other(&check), Some(install));
        gate.notify_waiters();
    }

    /// The English title reads right for one package; the count goes as a field for the
    /// translated texts (`nev.updates.available.title.updates.<category>`).
    #[test]
    fn one_update_is_singular() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = Arc::new(
            rynas_config::Config::open(
                rynas_config::ConfigOptions::new(dir.path().join("state"), dir.path()),
                Arc::new(rynas_config::MemorySystem::new("nas")),
                vec![],
            )
            .unwrap(),
        );
        let tasks = rynas_tasks::TaskManager::new(dir.path().join("tasks"), "nas", rynas_tasks::TaskConfig::default()).unwrap();
        let notes = Arc::new(rynas_notify::MemoryNotifier::default());
        let u = Updates::new(Arc::new(Ops::new(cfg, tasks)), notes.clone(), true, dir.path().into());
        let pkg = |name: &str, security: bool| rynas_api_types::updates::UpdatePackage { name: name.into(), security, ..Default::default() };
        let titles = |packages: Vec<rynas_api_types::updates::UpdatePackage>| {
            u.notify(&UpdatesStatus { apt: true, packages, ..Default::default() });
            notes.take().into_iter().map(|e| (e.title, e.fields.get("updates").cloned())).collect::<Vec<_>>()
        };
        assert_eq!(titles(vec![pkg("curl", false)]), [("1 update available".to_string(), Some("1".to_string()))]);
        assert_eq!(titles(vec![pkg("curl", true)])[0].0, "1 update available, 1 for security");
        assert_eq!(titles(vec![pkg("curl", false), pkg("git", true)])[0].0, "2 updates available, 1 for security");
    }

    /// A dry updates service on a fresh task manager.
    fn dry_service(dir: &Path) -> (Arc<Ops>, Arc<Updates>) {
        let cfg = Arc::new(
            rynas_config::Config::open(
                rynas_config::ConfigOptions::new(dir.join("state"), dir),
                Arc::new(rynas_config::MemorySystem::new("nas")),
                vec![],
            )
            .unwrap(),
        );
        let tasks = rynas_tasks::TaskManager::new(dir.join("tasks"), "nas", rynas_tasks::TaskConfig::default()).unwrap();
        let ops = Arc::new(Ops::new(cfg, tasks));
        let u = Arc::new(Updates::new(ops.clone(), Arc::new(rynas_notify::MemoryNotifier::default()), true, dir.into()));
        (ops, u)
    }

    /// The busy lock still sees an upgrade that started before many other tasks.
    #[tokio::test]
    async fn the_busy_check_sees_an_upgrade_behind_many_newer_tasks() {
        let dir = tempfile::tempdir().unwrap();
        let (ops, u) = dry_service(dir.path());
        let gate = Arc::new(tokio::sync::Notify::new());
        let g = gate.clone();
        let install = ops.tasks.spawn("updates.install", "admin", move |_| async move {
            g.notified().await;
            Ok(())
        }).unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        for _ in 0..120 {
            let id = ops.tasks.spawn("files.copy", "admin", |_| async { Ok(()) }).unwrap();
            ops.tasks.wait(&id).await;
        }
        assert_eq!(u.running_task(), Some(install.clone()));
        assert_eq!(u.running_other("another"), Some(install.clone()));
        assert_eq!(u.running_other(&install), None);
        gate.notify_waiters();
    }

    /// apt's state changing under an update task starts no background refresh (the page
    /// would follow dpkg package by package); once the task ended it does.
    #[tokio::test]
    async fn no_background_refresh_while_an_update_task_runs() {
        let dir = tempfile::tempdir().unwrap();
        let (ops, u) = dry_service(dir.path());
        // the first answer computes the status
        assert!(!u.status_now().await.refreshing);
        let status_tasks = || ops.tasks.list(usize::MAX).into_iter().filter(|t| t.kind == STATUS_TASK).count();
        let gate = Arc::new(tokio::sync::Notify::new());
        let g = gate.clone();
        let install = ops.tasks.spawn("updates.install", "admin", move |_| async move {
            g.notified().await;
            Ok(())
        }).unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        // the stamp changes while it runs
        u.task_done();
        let s = u.status_now().await;
        assert!(!s.refreshing);
        assert_eq!(s.running_task.as_deref(), Some(install.as_str()));
        assert_eq!(status_tasks(), 0);
        gate.notify_waiters();
        ops.tasks.wait(&install).await;
        let s = u.status_now().await;
        assert!(s.refreshing);
        assert_eq!(status_tasks(), 1);
    }

    /// The status one rynasd computed is the next one's first answer: as it is while apt's and
    /// dpkg's files are those it was computed under, else under a stamp nothing matches (it is
    /// answered `refreshing` and read again); a status computed meanwhile wins.
    #[tokio::test]
    async fn the_last_status_survives_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let n = std::cell::Cell::new(0u32);
        // each rynasd its own configuration and tasks, the state directory shared
        let service = || {
            n.set(n.get() + 1);
            let own = dir.path().join(format!("rynasd{}", n.get()));
            std::fs::create_dir_all(&own).unwrap();
            let cfg = Arc::new(
                rynas_config::Config::open(
                    rynas_config::ConfigOptions::new(own.join("state"), &own),
                    Arc::new(rynas_config::MemorySystem::new("nas")),
                    vec![],
                )
                .unwrap(),
            );
            let tasks = rynas_tasks::TaskManager::new(own.join("tasks"), "nas", rynas_tasks::TaskConfig::default()).unwrap();
            Updates::new(Arc::new(Ops::new(cfg, tasks)), Arc::new(rynas_notify::MemoryNotifier::default()), false, own.clone())
                .with_state_dir(dir.path().to_path_buf())
        };
        let at = |s: u64| Some(SystemTime::UNIX_EPOCH + Duration::from_secs(s));
        let stamp = Stamp { files: vec![at(5), None, at(7)], generation: 0 };
        let status = UpdatesStatus { apt: true, read_at_ms: 42, ..Default::default() };
        let first = service();
        assert!(first.load_saved(&stamp).await.is_none(), "nothing saved yet");
        first.save(&stamp, &status).await;
        // the next rynasd, apt's files unchanged
        let next = service();
        assert_eq!(next.load_saved(&stamp).await, Some((stamp.clone(), status.clone())));
        // apt's files changed meanwhile, or an update task ended since this start
        for other in [Stamp { files: vec![at(5), None, at(8)], generation: 0 }, Stamp { generation: 1, ..stamp.clone() }] {
            let next = service();
            let (under, s) = next.load_saved(&other).await.unwrap();
            assert_ne!(under, other);
            assert_eq!(s, status);
        }
        // computed meanwhile: kept
        let next = service();
        let newer = UpdatesStatus { read_at_ms: 99, ..status.clone() };
        *next.cache.lock().unwrap() = Some((stamp.clone(), newer.clone()));
        assert_eq!(next.load_saved(&stamp).await.unwrap().1, newer);
    }

    #[test]
    fn background_refreshes_keep_their_gap() {
        let now = Instant::now();
        assert_eq!(Updates::refresh_wait(None, now), Duration::ZERO);
        assert_eq!(Updates::refresh_wait(Some(now), now), REFRESH_GAP);
        assert_eq!(Updates::refresh_wait(Some(now), now + Duration::from_secs(10)), REFRESH_GAP - Duration::from_secs(10));
        assert_eq!(Updates::refresh_wait(Some(now), now + REFRESH_GAP * 2), Duration::ZERO);
    }

    /// Reading a changelog keeps the cached status; another update task makes it stale.
    #[tokio::test]
    async fn a_changelog_keeps_the_cached_status() {
        let dir = tempfile::tempdir().unwrap();
        let (ops, u) = dry_service(dir.path());
        let ended = |kind: &'static str| {
            let ops = ops.clone();
            async move {
                let id = ops.tasks.list(usize::MAX).into_iter().find(|t| t.kind == kind).unwrap().id;
                ops.tasks.wait(&id).await;
            }
        };
        let before = u.stamp().await;
        u.spawn("updates.changelog", "admin", |_, _| async { Ok(()) }).unwrap();
        ended("updates.changelog").await;
        assert_eq!(u.stamp().await, before);
        u.spawn("updates.check", "admin", |_, _| async { Ok(()) }).unwrap();
        ended("updates.check").await;
        assert_ne!(u.stamp().await, before);
    }
}
