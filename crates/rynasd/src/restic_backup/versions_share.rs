//! The read-only SMB share of the backup versions (docs/backup/plan.md "Browsing backups (File
//! and SMB)"): its settings (`backup` key, [`VersionsShare`]), and the FUSE mount behind it.
//!
//! The share's Samba section comes from the `backup` key ([`rynas_backup::versions_share`]).
//! Its folder is empty until a client opens the share: Samba's `root preexec` runs
//! `rynasctl backup-versions open <user>`, which asks rynasd (root only) to mount; the
//! connection is refused when that fails. The mount is the backup worker's
//! ([`WorkerOp::Mount`]) in a transient unit outside rynasd's mount namespace. It goes when:
//! the worker says it is idle (10 minutes without a request), a task changes one of the
//! repositories (a run, a prune: [`repository_changed`]), the share is turned off, rynasd stops
//! (the unit is bound to it). Before it goes the share's connections are closed
//! (`smbcontrol smbd close-share`): a client opens it again, and that mounts it again. At rest
//! nothing runs.
//!
//! Administrators only: the access list names administrators and the administrators' group
//! (checked when saved); the worker answers only those users' uids and that group's members
//! (defence in depth below Samba's `valid users`).

use std::sync::{Arc, OnceLock};
use std::time::Duration;

use axum::Json;
use axum::extract::rejection::JsonRejection;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use rynas_api_types::backup::{
    BACKUP_KEY, BackupConfig, RepoSpec, VersionsShare, VersionsShareView, WorkerEvent, WorkerOp, WorkerRequest,
};
use rynas_api_types::{ADMIN_GROUPS, SharesConfig, error_codes};
use rynas_backup::runner::{Launch, Limits};
use rynas_backup::versions_share::{IDLE_S, MOUNTPOINT};
use rynas_services::SHARES_KEY;
use rynas_tasks::CancellationToken;
use serde::Deserialize;
use tokio::sync::{mpsc, watch};

use super::{ResticSvc, RsState, audit, json_body, svc};
use crate::ops::{Error, Res, user};
use crate::protection::{blocking, invalid};
use crate::services::{docs, from_value, stage};

/// How long a client's connection waits for the mount.
const MOUNT_WAIT: Duration = Duration::from_secs(40);
/// How long it waits for the last mount's worker to end (its unit stops within 30 s).
const STOP_WAIT: Duration = Duration::from_secs(40);

/// What the mount's worker says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MountEvent {
    Mounted,
    Idle,
    Ended(Result<(), String>),
}

/// Starts and stops the mount's worker (the real one: a transient unit; tests: a fake).
pub trait MountRunner: Send + Sync + 'static {
    /// Starts the worker of `req`; its events go to `tx` until `cancel` stops it.
    fn start(&self, req: WorkerRequest, cancel: CancellationToken, tx: mpsc::UnboundedSender<MountEvent>);
    /// Closes the connections of the share `name`.
    fn close_share(&self, name: &str);
    /// A mount left by a worker that died (no FUSE server behind it) is removed.
    fn clear_stale(&self);
}

#[derive(Default)]
struct Inner {
    cancel: Option<CancellationToken>,
    generation: u64,
    share: String,
    /// The last worker's end (`true` once it ended): the next one starts after it, so a
    /// worker still unmounting never takes the next one's mount or files with it.
    done: Option<watch::Receiver<bool>>,
}

/// The mount's state: at most one, started by the first client.
pub struct Mounts<R: MountRunner> {
    runner: R,
    inner: tokio::sync::Mutex<Inner>,
    /// How long a client waits for the last worker to end.
    stop_wait: Duration,
}

impl<R: MountRunner> Mounts<R> {
    pub fn new(runner: R) -> Arc<Self> {
        Arc::new(Mounts { runner, inner: tokio::sync::Mutex::new(Inner::default()), stop_wait: STOP_WAIT })
    }

    pub async fn mounted(&self) -> bool {
        self.inner.lock().await.cancel.is_some()
    }

    /// Mounts unless mounted (`req` builds the worker's request: the jobs and their
    /// passwords, only when needed). Waits for the last worker to end, then for the new
    /// one's "mounted".
    pub async fn open(self: &Arc<Self>, share: &str, req: impl FnOnce() -> Res<WorkerRequest>) -> Res<()> {
        let unavailable = |m: String| Error::new(StatusCode::SERVICE_UNAVAILABLE, error_codes::BACKEND_UNAVAILABLE, m);
        let mut g = loop {
            let g = self.inner.lock().await;
            if g.cancel.is_some() {
                return Ok(());
            }
            match g.done.clone() {
                Some(mut done) if !*done.borrow() => {
                    drop(g);
                    // a closed channel: that worker's events are over, it ended
                    if tokio::time::timeout(self.stop_wait, done.wait_for(|d| *d)).await.is_err() {
                        return Err(unavailable("the backup versions are still being unmounted: try again in a moment".into()));
                    }
                }
                _ => break g,
            }
        };
        self.runner.clear_stale();
        let req = req()?;
        let cancel = CancellationToken::new();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let (done_tx, done_rx) = watch::channel(false);
        g.generation += 1;
        g.done = Some(done_rx);
        let generation = g.generation;
        self.runner.start(req, cancel.clone(), tx);
        let first = tokio::time::timeout(MOUNT_WAIT, rx.recv()).await;
        let failed = match first {
            Ok(Some(MountEvent::Mounted)) => None,
            Ok(Some(MountEvent::Ended(Err(e)))) => Some(format!("the backup versions could not be mounted: {e}")),
            _ => Some("the backup versions could not be mounted".to_string()),
        };
        if failed.is_none() {
            g.cancel = Some(cancel.clone());
            g.share = share.to_string();
            tracing::info!("backup versions mounted at {MOUNTPOINT}");
        } else {
            cancel.cancel();
        }
        drop(g);
        // the worker's events until it ends (a failed one too: the next waits for its end)
        let (me, stopped) = (self.clone(), cancel.clone());
        tokio::spawn(async move {
            while let Some(ev) = rx.recv().await {
                match ev {
                    MountEvent::Idle => {
                        me.stop_generation(Some(generation), "idle").await;
                    }
                    MountEvent::Ended(r) => {
                        match r {
                            // stopped on purpose (idle, a run, new settings): already logged
                            Err(_) if stopped.is_cancelled() => {}
                            Err(e) => tracing::warn!("backup versions: {e}"),
                            Ok(_) => {}
                        }
                        break;
                    }
                    MountEvent::Mounted => {}
                }
            }
            let _ = done_tx.send(true);
            me.forget(generation).await;
        });
        match failed {
            None => Ok(()),
            Some(m) => Err(unavailable(m)),
        }
    }

    /// The worker ended by itself: nothing is mounted any more.
    async fn forget(&self, generation: u64) {
        let mut g = self.inner.lock().await;
        if g.generation == generation {
            g.cancel = None;
        }
    }

    /// Unmounts (the share's connections closed first); `generation`: only that mount.
    async fn stop_generation(&self, generation: Option<u64>, why: &str) {
        let mut g = self.inner.lock().await;
        if generation.is_some_and(|n| n != g.generation) {
            return;
        }
        let Some(c) = g.cancel.take() else { return };
        self.runner.close_share(&g.share);
        c.cancel();
        tracing::info!("backup versions unmounted ({why})");
    }

    pub async fn stop(&self, why: &str) {
        self.stop_generation(None, why).await;
    }
}

// ---- the real runner

struct UnitRunner {
    launch: Launch,
}

impl MountRunner for UnitRunner {
    fn start(&self, req: WorkerRequest, cancel: CancellationToken, tx: mpsc::UnboundedSender<MountEvent>) {
        let launch = self.launch.clone();
        tokio::spawn(async move {
            let t2 = tx.clone();
            let limits = Limits { unit: Some(rynas_backup::runner::unit_name("versions")), ..Default::default() };
            let r = rynas_backup::runner::run_worker(&launch, "versions", &req, &cancel, &limits, |ev| match ev {
                WorkerEvent::Mounted { .. } => {
                    let _ = t2.send(MountEvent::Mounted);
                }
                WorkerEvent::Idle { .. } => {
                    let _ = t2.send(MountEvent::Idle);
                }
                _ => {}
            })
            .await;
            let _ = tx.send(MountEvent::Ended(r.map(|_| ())));
        });
    }

    fn close_share(&self, name: &str) {
        let name = name.to_string();
        tokio::spawn(async move {
            let _ = tokio::process::Command::new("smbcontrol")
                .args(["smbd", "close-share", &name])
                .env_clear()
                .env("PATH", "/usr/sbin:/usr/bin:/sbin:/bin")
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .await;
        });
    }

    fn clear_stale(&self) {
        let mounted = std::fs::read_to_string("/proc/self/mountinfo")
            .unwrap_or_default()
            .lines()
            .any(|l| l.split(' ').nth(4) == Some(MOUNTPOINT));
        if !mounted {
            return;
        }
        // the system's mount namespace (rynasd has its own): a transient unit
        let _ = std::process::Command::new("systemd-run")
            .args(["--wait", "--quiet", "--collect", "--unit=rynas-backup-versions-clear", "--", "umount", "-l", MOUNTPOINT])
            .env_clear()
            .env("PATH", "/usr/sbin:/usr/bin:/sbin:/bin")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
    }
}

static MOUNTS: OnceLock<Arc<Mounts<UnitRunner>>> = OnceLock::new();

fn mounts(s: &ResticSvc) -> &'static Arc<Mounts<UnitRunner>> {
    MOUNTS.get_or_init(|| Mounts::new(UnitRunner { launch: s.launch.clone() }))
}

/// A task may have changed a repository: the mount (if any) goes, so the next visit sees
/// the new versions and never a pack a prune removed.
pub fn repository_changed() {
    if let (Some(m), Ok(h)) = (MOUNTS.get(), tokio::runtime::Handle::try_current()) {
        let m = m.clone();
        h.spawn(async move {
            if m.mounted().await {
                m.stop("a repository changed").await;
            }
        });
    }
}

/// The applied `backup` settings last seen ([`settings_changed`]).
static APPLIED: std::sync::Mutex<Option<u64>> = std::sync::Mutex::new(None);

/// Called with every change of the settings (staged, applied, discarded, restored,
/// imported): when the applied `backup` settings changed (jobs, passwords, the share, who may
/// open it), the mount goes; the next client mounts what is applied now.
pub fn settings_changed(s: &ResticSvc) {
    use std::hash::{Hash, Hasher};
    let Ok(v) = s.prot.ops.config.applied(BACKUP_KEY) else { return };
    let mut h = std::collections::hash_map::DefaultHasher::new();
    v.map(|v| v.to_string()).hash(&mut h);
    let now = h.finish();
    let before = APPLIED.lock().unwrap_or_else(|p| p.into_inner()).replace(now);
    if before.is_some_and(|b| b != now)
        && let (Some(m), Ok(rt)) = (MOUNTS.get(), tokio::runtime::Handle::try_current())
    {
        let m = m.clone();
        rt.spawn(async move { m.stop("the backup settings changed").await });
    }
}

/// Why the share cannot work here, if it cannot: FUSE (`/dev/fuse`) and Samba are needed.
pub fn unavailable(dev_fuse: bool, smbd: bool) -> Option<String> {
    if !dev_fuse {
        return Some("this system has no FUSE (/dev/fuse is missing): the backup versions cannot be mounted".into());
    }
    if !smbd {
        return Some("Samba is not installed".into());
    }
    None
}

fn here_unavailable() -> Option<String> {
    use std::os::unix::fs::FileTypeExt;
    let fuse = std::fs::metadata("/dev/fuse").is_ok_and(|m| m.file_type().is_char_device());
    let smbd = ["/usr/sbin/smbd", "/usr/bin/smbd"].iter().any(|p| std::path::Path::new(p).exists());
    unavailable(fuse, smbd)
}

/// The administrators of this NAS (accounts from 1000 up that are administrators).
fn administrators(s: &ResticSvc) -> Vec<String> {
    let passwd = std::fs::read_to_string("/etc/passwd").unwrap_or_default();
    let mut v: Vec<String> = passwd
        .lines()
        .filter_map(|l| {
            let f: Vec<&str> = l.split(':').collect();
            let uid: u32 = f.get(2)?.parse().ok()?;
            ((1000..60000).contains(&uid)).then(|| f[0].to_string())
        })
        .filter(|u| s.prot.ops.admins.is_admin(u))
        .collect();
    v.sort();
    v
}

/// The access list may only name administrators and the administrators' groups.
pub fn check_access(access: &[String], is_admin: impl Fn(&str) -> bool) -> Result<(), String> {
    for a in access {
        match a.strip_prefix('@') {
            Some(g) if ADMIN_GROUPS.contains(&g) => {}
            Some(g) => {
                let all = ADMIN_GROUPS.join(", @");
                return Err(format!("@{g}: only the administrators' groups (@{all}) may open the share of the backup versions"));
            }
            None if is_admin(a) => {}
            None => return Err(format!("{a} is not an administrator: the share of the backup versions is for administrators only")),
        }
    }
    Ok(())
}

/// The names the mount answers, checked again when it starts (the settings may have been
/// restored or imported, a user may no longer be an administrator): the users named who are
/// administrators now, and the administrators' groups named (all of them when nobody is
/// named: an administrator through `sudo` only reads it too).
pub fn allowed_names(access: &[String], is_admin: impl Fn(&str) -> bool) -> (Vec<String>, Vec<String>) {
    let mut users = Vec::new();
    let mut groups: Vec<String> =
        if access.is_empty() { ADMIN_GROUPS.iter().map(|g| g.to_string()).collect() } else { Vec::new() };
    for a in access {
        match a.strip_prefix('@') {
            Some(g) if ADMIN_GROUPS.contains(&g) && !groups.iter().any(|x| x == g) => groups.push(g.to_string()),
            Some(_) => {}
            None if is_admin(a) => users.push(a.clone()),
            None => {}
        }
    }
    (users, groups)
}

/// uids and gids the mount answers ([`allowed_names`]).
fn allowed_ids(access: &[String], is_admin: impl Fn(&str) -> bool) -> (Vec<u32>, Vec<u32>) {
    use nix::unistd::{Group, User};
    let (users, groups) = allowed_names(access, is_admin);
    let uids = users.iter().filter_map(|u| User::from_name(u).ok().flatten()).map(|u| u.uid.as_raw()).collect();
    let gids = groups.iter().filter_map(|g| Group::from_name(g).ok().flatten()).map(|g| g.gid.as_raw()).collect();
    (uids, gids)
}

/// `GET /v1/backup/restic/versions-share`.
pub(super) async fn get_share(State(st): State<RsState>, h: HeaderMap) -> Res<Json<VersionsShareView>> {
    let (s, owner) = (svc(&st)?, user(&h)?);
    let s2 = s.clone();
    let (settings, admins) = blocking(&s.prot, move |p| {
        let (eff, _, _): (BackupConfig, BackupConfig, _) = docs(&p.ops.config, &owner, BACKUP_KEY)?;
        Ok((eff.versions_share, administrators(&s2)))
    })
    .await?;
    let reason = here_unavailable();
    Ok(Json(VersionsShareView { settings, available: reason.is_none(), reason, mounted: mounts(&s).mounted().await, administrators: admins }))
}

/// `PUT /v1/backup/restic/versions-share`: stages the share's settings (key `backup`).
pub(super) async fn put_share(State(st): State<RsState>, h: HeaderMap, body: Result<Json<VersionsShare>, JsonRejection>) -> Res<Json<VersionsShare>> {
    let (s, owner) = (svc(&st)?, user(&h)?);
    let v = json_body(body)?;
    v.check().map_err(|(f, e)| invalid(e).field(f))?;
    if v.enabled && let Some(r) = here_unavailable() {
        return Err(invalid(r).field("enabled"));
    }
    let admins = s.prot.ops.admins.clone();
    check_access(&v.access, |u| admins.is_admin(u)).map_err(|e| invalid(e).field("access"))?;
    let (o, v2) = (owner.clone(), v.clone());
    blocking(&s.prot, move |p| {
        // the shared folders as saved and as applied
        let (eff, cur, _): (SharesConfig, SharesConfig, _) = docs(&p.ops.config, &o, SHARES_KEY)?;
        if eff.shares.iter().chain(&cur.shares).any(|sh| sh.name.eq_ignore_ascii_case(&v2.name)) {
            return Err(invalid(format!("a shared folder is already called {}", v2.name)).field("name"));
        }
        let (mut eff, _, _): (BackupConfig, BackupConfig, _) = docs(&p.ops.config, &o, BACKUP_KEY)?;
        eff.versions_share = v2;
        stage(&p.ops.config, &o, BACKUP_KEY, &eff)
    })
    .await?;
    // a mount of the old settings (who may read it) never outlives them
    mounts(&s).stop("the share's settings changed").await;
    audit(&owner, &format!("versions share staged (enabled: {})", v.enabled));
    Ok(Json(v))
}

#[derive(Deserialize)]
pub(super) struct OpenQuery {
    #[serde(default)]
    user: String,
}

/// `POST /v1/backup/versions-share/open?user=` (root only: `rynasctl` from Samba's
/// `root preexec`): mounts the versions unless mounted. 204, or an error that makes Samba
/// refuse the connection.
pub(super) async fn open(State(st): State<RsState>, Query(q): Query<OpenQuery>) -> Res<StatusCode> {
    let s = svc(&st)?;
    let b: BackupConfig = from_value(s.prot.ops.config.applied(BACKUP_KEY)?)?;
    let share = b.versions_share;
    if !share.enabled {
        return Err(Error::new(StatusCode::FORBIDDEN, error_codes::FORBIDDEN, "the share of the backup versions is off".into()));
    }
    if let Some(r) = here_unavailable() {
        return Err(Error::new(StatusCode::SERVICE_UNAVAILABLE, error_codes::NOT_AVAILABLE, r));
    }
    // Samba checked `valid users`; this checks again that the user is an administrator
    s.prot.ops.admins.warm(&q.user).await;
    if !s.prot.ops.admins.is_admin(&q.user) {
        tracing::warn!(target: "rynas::audit", "backup versions refused to {}: not an administrator", q.user);
        return Err(Error::new(StatusCode::FORBIDDEN, error_codes::FORBIDDEN, "administrators only".into()));
    }
    if mounts(&s).mounted().await {
        return Ok(StatusCode::NO_CONTENT);
    }
    let jobs = super::browse::mount_jobs_scoped().await?;
    for a in share.access.iter().filter(|a| !a.starts_with('@')) {
        s.prot.ops.admins.warm(a).await;
    }
    let admins = s.prot.ops.admins.clone();
    let (allow_uids, allow_gids) = allowed_ids(&share.access, |u| admins.is_admin(u));
    let tz = rynas_power::system_tz().iana_name().unwrap_or_default().to_string();
    std::fs::create_dir_all(MOUNTPOINT).map_err(Error::internal)?;
    mounts(&s)
        .open(&share.name, move || {
            Ok(WorkerRequest {
                repo: RepoSpec { repository: String::new(), options: Default::default(), password: String::new(), files: Default::default(), env: Default::default() },
                op: WorkerOp::Mount { mountpoint: MOUNTPOINT.into(), jobs, idle_s: IDLE_S, allow_uids, allow_gids, tz },
                cache_dir: None,
            })
        })
        .await?;
    tracing::info!(target: "rynas::audit", "{} opened the backup versions over SMB", q.user);
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rynas_api_types::ADMIN_GROUP;
    use std::sync::Mutex;

    /// Answers like the worker: "mounted" at once (or an error), "idle" when told.
    #[derive(Default, Clone)]
    struct Fake {
        log: Arc<Mutex<Vec<String>>>,
        fail: bool,
        /// Stopped, it does not end by itself (a unit still unmounting): the test ends it.
        manual_end: bool,
        tx: Arc<Mutex<Option<mpsc::UnboundedSender<MountEvent>>>>,
        cancels: Arc<Mutex<Vec<CancellationToken>>>,
    }

    impl MountRunner for Fake {
        fn start(&self, req: WorkerRequest, cancel: CancellationToken, tx: mpsc::UnboundedSender<MountEvent>) {
            assert!(matches!(req.op, WorkerOp::Mount { .. }));
            self.log.lock().unwrap().push("start".into());
            if self.fail {
                let _ = tx.send(MountEvent::Ended(Err("no fuse".into())));
                return;
            }
            let _ = tx.send(MountEvent::Mounted);
            if !self.manual_end {
                let (c, t) = (cancel.clone(), tx.clone());
                tokio::spawn(async move {
                    c.cancelled().await;
                    let _ = t.send(MountEvent::Ended(Ok(())));
                });
            }
            *self.tx.lock().unwrap() = Some(tx);
            self.cancels.lock().unwrap().push(cancel);
        }
        fn close_share(&self, name: &str) {
            self.log.lock().unwrap().push(format!("close {name}"));
        }
        fn clear_stale(&self) {
            self.log.lock().unwrap().push("clear".into());
        }
    }

    fn req() -> Res<WorkerRequest> {
        Ok(WorkerRequest {
            repo: RepoSpec { repository: String::new(), options: Default::default(), password: String::new(), files: Default::default(), env: Default::default() },
            op: WorkerOp::Mount { mountpoint: "/x".into(), jobs: vec![], idle_s: 600, allow_uids: vec![], allow_gids: vec![], tz: String::new() },
            cache_dir: None,
        })
    }

    async fn settle() {
        for _ in 0..20 {
            tokio::task::yield_now().await;
        }
    }

    #[tokio::test]
    async fn mounted_on_demand_and_gone_when_idle() {
        let fake = Fake::default();
        let m = Mounts::new(fake.clone());
        assert!(!m.mounted().await);
        m.open("Backup versions", req).await.unwrap();
        assert!(m.mounted().await);
        // a second client: nothing started again, the request not even built
        m.open("Backup versions", || panic!("not built when mounted")).await.unwrap();
        assert_eq!(*fake.log.lock().unwrap(), ["clear", "start"]);
        // the worker says it is idle: the connections closed, the worker stopped
        fake.tx.lock().unwrap().as_ref().unwrap().send(MountEvent::Idle).unwrap();
        settle().await;
        assert!(!m.mounted().await);
        assert!(fake.cancels.lock().unwrap()[0].is_cancelled());
        assert_eq!(fake.log.lock().unwrap().last().unwrap(), "close Backup versions");
        // the next client mounts again
        m.open("Backup versions", req).await.unwrap();
        assert!(m.mounted().await);
        assert_eq!(fake.log.lock().unwrap().iter().filter(|l| *l == "start").count(), 2);
        // a repository changed: stopped the same way
        m.stop("a repository changed").await;
        assert!(!m.mounted().await && fake.cancels.lock().unwrap()[1].is_cancelled());
        // a worker that ended by itself (its own idle limit): forgotten
        m.open("Backup versions", req).await.unwrap();
        fake.tx.lock().unwrap().as_ref().unwrap().send(MountEvent::Ended(Ok(()))).unwrap();
        settle().await;
        assert!(!m.mounted().await);
    }

    #[test]
    fn only_administrators_are_let_in_by_the_mount() {
        let admin = |u: &str| u == "anna";
        // nobody named: the administrators' group
        let all: Vec<String> = ADMIN_GROUPS.iter().map(|g| g.to_string()).collect();
        assert_eq!(allowed_names(&[], admin), (vec![], all), "every administrators' group, sudo too");
        // a user no longer an administrator (settings restored or imported): left out
        assert_eq!(allowed_names(&["anna".into(), "bob".into()], admin), (vec!["anna".to_string()], vec![]));
        // another group never
        let named = allowed_names(&["@users".into(), format!("@{ADMIN_GROUP}"), "@sudo".into()], admin);
        assert_eq!(named, (vec![], vec![ADMIN_GROUP.to_string(), "sudo".into()]));
        assert_eq!(allowed_names(&["@users".into()], admin), (vec![], vec![]));
    }

    #[tokio::test]
    async fn the_next_mount_waits_for_the_last_one_to_end() {
        let fake = Fake { manual_end: true, ..Default::default() };
        let m = Mounts::new(fake.clone());
        m.open("Backup versions", req).await.unwrap();
        m.stop("a repository changed").await;
        let first = fake.tx.lock().unwrap().clone().unwrap();
        // a client while the last worker is still unmounting: nothing started yet
        let m2 = m.clone();
        let waiting = tokio::spawn(async move { m2.open("Backup versions", req).await });
        settle().await;
        assert_eq!(fake.log.lock().unwrap().iter().filter(|l| *l == "start").count(), 1);
        assert!(!waiting.is_finished());
        // it ended: the next one starts
        first.send(MountEvent::Ended(Ok(()))).unwrap();
        waiting.await.unwrap().unwrap();
        assert!(m.mounted().await);
        assert_eq!(fake.log.lock().unwrap().iter().filter(|l| *l == "start").count(), 2);
        // one that never ends: the client is refused, nothing else is started
        m.stop("the backup settings changed").await;
        let m3 = Arc::new(Mounts { runner: fake.clone(), inner: tokio::sync::Mutex::new(Inner::default()), stop_wait: Duration::from_millis(50) });
        m3.open("Backup versions", req).await.unwrap();
        m3.stop("test").await;
        let e = m3.open("Backup versions", req).await.unwrap_err();
        assert!(e.2.contains("still being unmounted"), "{}", e.2);
        assert_eq!(fake.log.lock().unwrap().iter().filter(|l| *l == "start").count(), 3);
    }

    #[tokio::test]
    async fn a_failed_mount_refuses_the_connection() {
        let fake = Fake { fail: true, ..Default::default() };
        let m = Mounts::new(fake);
        let e = m.open("Backup versions", req).await.unwrap_err();
        assert!(e.2.contains("no fuse"), "{}", e.2);
        assert!(!m.mounted().await);
    }

    #[test]
    fn administrators_only() {
        let admin = |u: &str| u == "anna";
        assert!(check_access(&[], admin).is_ok());
        assert!(check_access(&["anna".into(), format!("@{ADMIN_GROUP}")], admin).is_ok());
        assert!(check_access(&["@sudo".into()], admin).is_ok());
        assert!(check_access(&["bob".into()], admin).unwrap_err().contains("not an administrator"));
        assert!(check_access(&["@users".into()], admin).unwrap_err().contains("administrators' group"));
        assert!(unavailable(false, true).unwrap().contains("FUSE"));
        assert!(unavailable(true, false).unwrap().contains("Samba"));
        assert!(unavailable(true, true).is_none());
    }
}
