//! The Photos plugin's libraries, rynasd's side (`docs/photos/01-architecture.md` §2, M1a).
//!
//! rynasd decides which libraries the plugin (`rynas-photosd`, own user `rynas-photos`) may
//! read and who may see them; the plugin only reads [`LIBRARIES_FILE`]:
//!
//! - **Installed**: the plugin's manifest ([`MANIFEST`]) exists and its system group resolves.
//!   Otherwise nothing at all happens: no mount, no ACL, no file.
//! - **Personal**: every NAS user's `~/Photos`, mounted read-only at `<ROOTS_DIR>/<user>`
//!   through the same helper as the photo apps' mounts (`rynasd photos-mount`, from a
//!   descriptor, [`crate::photos_mount`]), then opened to the plugin's group (only the user's
//!   files, walked once per start per target). A user who left passwd is unmounted.
//! - **Shared**: the shares an administrator chose (`<state>/photos/shared.json`): the plugin's
//!   group gets a read entry in the share's permissions (shown with the others, so later applies
//!   keep it) and a read ACL on the tree (walked once per start per share). Readers and writers
//!   are the NAS users whose effective permission on the share is RO or RW.
//! - **Sync**: one at a time; a request during a sync queues one more. Triggers: rynasd's start,
//!   the administrators' routes, an upload into a user's `Photos` (at most once a minute).
//!   No polling. After writing the file rynasd pokes the plugin's socket (systemd starts it).

use std::collections::BTreeSet;
use std::io::{Read, Write};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use axum::extract::rejection::JsonRejection;
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use axum::routing::{get, post, put};
use axum::{Json, Router};
use rynas_api_types::apps::ShareGrantAction;
use rynas_api_types::photos::LibraryKind;
use rynas_api_types::photos::internal::{INTERNAL_SYNC, LIBRARIES_FILE, LibrariesFile, LibrarySpec, PLUGIN_USER, PhotosAdmin, ROOTS_DIR, SharedLibraries};
use rynas_api_types::{EffectiveAccess, Permission, Share, SharesConfig, error_codes};
use rynas_tasks::{CancellationToken, TaskCtx};

use crate::apps::{AppsSvc, GrantSubject, blocking};
use crate::docker::{DockerSvc, accepted};
use crate::ops::{Error, Res};
use crate::photos::NasUser;

/// The plugin's manifest: installed when it exists (and the plugin's group resolves).
pub const MANIFEST: &str = "/usr/share/rynas/plugins/photos/manifest.toml";
/// The plugin's socket (systemd's, the daemon starts on a connection).
pub const SOCKET: &str = "/run/rynas/plugins/photos.sock";
/// The folder of [`LIBRARIES_FILE`] and [`ROOTS_DIR`] (root 0755).
pub const RUN_DIR: &str = "/run/rynas/photos";
/// The shared folders chosen as photo libraries, in rynasd's `<state>/photos`.
pub const SHARED_FILE: &str = "shared.json";
/// Uploads sync the libraries at most this often.
pub const UPLOAD_GAP: Duration = Duration::from_secs(60);
const POKE_TIMEOUT: Duration = Duration::from_secs(10);
/// The author of the share entries a sync without a requesting administrator adds.
const AUTHOR: &str = "rynas";

fn audit(who: &str, action: &str, target: &str) {
    tracing::info!(target: "rynas::audit", "photos {action} {target} by {who}");
}

// ---------------------------------------------------------------------------------------------
// paths, installed check, choices
// ---------------------------------------------------------------------------------------------

/// Where everything is, below the configuration root (`/`, or a dry or test root).
#[derive(Debug, Clone)]
pub struct Paths {
    pub manifest: PathBuf,
    pub run: PathBuf,
    pub libraries: PathBuf,
    pub roots: PathBuf,
    pub socket: PathBuf,
    /// `<state>/photos/shared.json`.
    pub shared: PathBuf,
}

impl Paths {
    /// `state`: rynasd's `<state>/photos`.
    pub fn new(root: &Path, state: &Path) -> Self {
        let u = |p: &str| rynas_docker::under(root, p);
        Self { manifest: u(MANIFEST), run: u(RUN_DIR), libraries: u(LIBRARIES_FILE), roots: u(ROOTS_DIR), socket: u(SOCKET), shared: state.join(SHARED_FILE) }
    }
}

/// The plugin's gid when it is installed: its manifest is a file and `group` resolves its
/// group ([`system_group`] on a real system).
pub fn installed_gid(manifest: &Path, group: &dyn Fn(&str) -> Option<u32>) -> Option<u32> {
    if !manifest.is_file() {
        return None;
    }
    group(PLUGIN_USER)
}

/// The gid of a system group (NSS).
pub fn system_group(name: &str) -> Option<u32> {
    nix::unistd::Group::from_name(name).ok().flatten().map(|g| g.gid.as_raw())
}

/// The chosen shared folders: none when the file does not exist yet; a file that cannot be
/// read or parsed is an error (never "nothing chosen").
pub fn load_shared(path: &Path) -> Result<Vec<String>, String> {
    let bytes = match std::fs::read(path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(format!("the shared photo libraries {} cannot be read: {e}", path.display())),
    };
    serde_json::from_slice::<SharedLibraries>(&bytes).map(|s| s.shares).map_err(|e| format!("the shared photo libraries {} are damaged: {e}", path.display()))
}

/// Writes the chosen shared folders (root 0600), replacing the old file atomically.
pub fn save_shared(path: &Path, shares: &[String]) -> Result<(), String> {
    let tmp = path.with_extension("json.tmp");
    let data = serde_json::to_vec_pretty(&SharedLibraries { shares: shares.to_vec() }).map_err(|e| e.to_string())?;
    rynas_config::files::write_synced(&tmp, &data, 0o600).map_err(|e| format!("{}: {e}", tmp.display()))?;
    rynas_config::files::rename_synced(&tmp, path).map_err(|e| format!("{}: {e}", path.display()))
}

/// An administrator's choice checked against the shares: every name must be a share; doubles
/// are dropped, the order is kept.
pub fn check_shares(names: &[String], cfg: &SharesConfig) -> Result<Vec<String>, String> {
    let mut out: Vec<String> = Vec::new();
    for n in names {
        if !cfg.shares.iter().any(|s| &s.name == n) {
            return Err(format!("no share {n}"));
        }
        if !out.contains(n) {
            out.push(n.clone());
        }
    }
    Ok(out)
}

/// The chosen names that are still shares (a deleted share leaves the choice).
pub fn existing_shares(names: &[String], cfg: &SharesConfig) -> Vec<String> {
    names.iter().filter(|n| cfg.shares.iter().any(|s| &s.name == *n)).cloned().collect()
}

/// The applied shares document (empty when never applied).
fn applied_shares(cfg: &rynas_config::Config) -> Result<SharesConfig, String> {
    match cfg.applied(rynas_services::shares::SHARES_KEY).map_err(|e| e.to_string())? {
        Some(v) => serde_json::from_value(v).map_err(|e| format!("the shares configuration: {e}")),
        None => Ok(SharesConfig::default()),
    }
}

// ---------------------------------------------------------------------------------------------
// what a sync computes
// ---------------------------------------------------------------------------------------------

/// Readers and writers of a share: the users (with their groups) whose effective permission is
/// RO or RW (writers: RW); a deny wins, an empty matrix names nobody.
pub fn access_lists(share: &str, perms: &[Permission], users: &[(String, Vec<String>)]) -> (Vec<String>, Vec<String>) {
    use rynas_services::perm::{Principal, effective};
    let (mut readers, mut writers) = (Vec::new(), Vec::new());
    for (u, groups) in users {
        match effective(share, perms, Principal::User(u), groups).access {
            EffectiveAccess::Rw => {
                readers.push(u.clone());
                writers.push(u.clone());
            }
            EffectiveAccess::Ro => readers.push(u.clone()),
            EffectiveAccess::None | EffectiveAccess::Deny => {}
        }
    }
    (readers, writers)
}

/// The mounted personal libraries whose user is no longer a NAS user: to unmount.
pub fn gone_users(users: &[NasUser], mounted: &BTreeSet<String>) -> Vec<String> {
    mounted.iter().filter(|m| !users.iter().any(|u| &u.name == *m)).cloned().collect()
}

/// A personal library.
pub fn personal_spec(user: &str, root: Option<String>, error: Option<String>) -> LibrarySpec {
    LibrarySpec { key: format!("personal:{user}"), kind: LibraryKind::Personal, name: user.to_string(), root, readers: vec![user.to_string()], writers: vec![user.to_string()], error }
}

/// A shared library (readers and writers from [`access_lists`]).
pub fn shared_spec(share: &Share, users: &[(String, Vec<String>)], root: Option<String>, error: Option<String>) -> LibrarySpec {
    let (readers, writers) = access_lists(&share.name, &share.permissions, users);
    LibrarySpec { key: format!("shared:{}", share.name), kind: LibraryKind::Shared, name: share.name.clone(), root, readers, writers, error }
}

/// A folder of root's that everybody may enter and only root may change (0755); a link or
/// a file there is refused.
pub fn root_dir(dir: &Path) -> Result<(), String> {
    match std::fs::symlink_metadata(dir) {
        Ok(m) if m.is_dir() => {}
        Ok(_) => return Err(format!("{} is not a folder", dir.display())),
        Err(_) => std::fs::DirBuilder::new().recursive(true).mode(0o755).create(dir).map_err(|e| format!("{}: {e}", dir.display()))?,
    }
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o755)).map_err(|e| format!("{}: {e}", dir.display()))
}

/// The libraries file as it is (`None`: missing or unreadable).
pub fn read_libraries(path: &Path) -> Option<LibrariesFile> {
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}

/// Writes the libraries file with the next revision (0644, its folder root's 0755), replacing
/// the old one atomically; returns the revision.
pub fn write_libraries(path: &Path, libraries: Vec<LibrarySpec>) -> Result<u64, String> {
    let revision = read_libraries(path).map_or(0, |f| f.revision) + 1;
    if let Some(dir) = path.parent() {
        root_dir(dir)?;
    }
    let data = serde_json::to_vec_pretty(&LibrariesFile { revision, libraries }).map_err(|e| e.to_string())?;
    let tmp = path.with_extension("json.tmp");
    rynas_config::files::write_synced(&tmp, &data, 0o644).map_err(|e| format!("{}: {e}", tmp.display()))?;
    // whatever the umask: the plugin's user reads it
    std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o644)).map_err(|e| format!("{}: {e}", tmp.display()))?;
    rynas_config::files::rename_synced(&tmp, path).map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(revision)
}

/// Tells the plugin the file changed: `POST INTERNAL_SYNC` on its socket (only when the socket
/// exists). Returns the answer's status (`None`: no socket).
pub fn poke(socket: &Path) -> Result<Option<u16>, String> {
    if !socket.exists() {
        return Ok(None);
    }
    let mut s = std::os::unix::net::UnixStream::connect(socket).map_err(|e| format!("{}: {e}", socket.display()))?;
    s.set_read_timeout(Some(POKE_TIMEOUT)).map_err(|e| e.to_string())?;
    s.set_write_timeout(Some(POKE_TIMEOUT)).map_err(|e| e.to_string())?;
    let req = format!("POST {INTERNAL_SYNC} HTTP/1.1\r\nHost: rynasd\r\nConnection: close\r\nContent-Length: 0\r\n\r\n");
    s.write_all(req.as_bytes()).map_err(|e| e.to_string())?;
    let mut head = Vec::new();
    let mut buf = [0u8; 512];
    while !head.windows(2).any(|w| w == b"\r\n") && head.len() < 4096 {
        let n = s.read(&mut buf).map_err(|e| format!("reading the answer: {e}"))?;
        if n == 0 {
            break;
        }
        head.extend_from_slice(&buf[..n]);
    }
    let line = String::from_utf8_lossy(&head);
    line.lines().next().and_then(|l| l.split_whitespace().nth(1)).and_then(|c| c.parse::<u16>().ok()).map(Some).ok_or_else(|| "no HTTP answer".to_string())
}

/// How long an upload waits before its sync: nothing after a quiet minute, else the rest of
/// the minute since the last upload sync.
pub fn upload_wait(last: Option<Instant>, now: Instant) -> Duration {
    last.map_or(Duration::ZERO, |l| (l + UPLOAD_GAP).saturating_duration_since(now))
}

// ---------------------------------------------------------------------------------------------
// the service
// ---------------------------------------------------------------------------------------------

/// The shares whose tree this rynasd opened to the plugin's group in full (real path): walked
/// again only once per start.
static GRANTED: Mutex<BTreeSet<PathBuf>> = Mutex::new(BTreeSet::new());

static PLUGIN: OnceLock<Arc<Plugin>> = OnceLock::new();

#[derive(Debug, Default)]
struct UploadGate {
    /// A sync after an upload is waiting.
    armed: bool,
    last: Option<Instant>,
}

pub struct Plugin {
    apps: Arc<AppsSvc>,
    paths: Paths,
    /// One sync at a time.
    lock: tokio::sync::Mutex<()>,
    /// A background sync waits for the lock (more requests join it).
    queued: Mutex<bool>,
    upload: Mutex<UploadGate>,
    /// The libraries of the last sync.
    last: Mutex<Option<Vec<LibrarySpec>>>,
}

/// What a sync reads before it changes anything (off the runtime thread).
struct Facts {
    gid: u32,
    users: Vec<NasUser>,
    groups: Vec<(String, Vec<String>)>,
    shares: SharesConfig,
    chosen: Vec<String>,
    dropped: Vec<String>,
    mounted: BTreeSet<String>,
    warnings: Vec<String>,
}

/// Starts the service and its first sync (`state`: rynasd's `<state>/photos`).
pub fn spawn(apps: Arc<AppsSvc>, state: PathBuf) {
    let paths = Paths::new(&apps.docker.root, &state);
    let p = Arc::new(Plugin { apps, paths, lock: tokio::sync::Mutex::new(()), queued: Mutex::new(false), upload: Mutex::new(UploadGate::default()), last: Mutex::new(None) });
    if PLUGIN.set(p.clone()).is_err() {
        return;
    }
    p.kick();
}

/// A user's upload landed in their `Photos` ([`crate::photos::uploaded`]): a sync within a
/// minute (one for a whole batch).
pub fn uploaded() {
    let Some(p) = PLUGIN.get().cloned() else { return };
    if tokio::runtime::Handle::try_current().is_err() || !p.paths.manifest.exists() {
        return;
    }
    let wait = {
        let mut g = p.upload.lock().unwrap();
        if g.armed {
            return;
        }
        g.armed = true;
        upload_wait(g.last, Instant::now())
    };
    tokio::spawn(async move {
        tokio::time::sleep(wait).await;
        {
            let mut g = p.upload.lock().unwrap();
            g.armed = false;
            g.last = Some(Instant::now());
        }
        p.kick();
    });
}

impl Plugin {
    /// A sync in the background: joins one already waiting.
    fn kick(self: &Arc<Self>) {
        {
            let mut q = self.queued.lock().unwrap();
            if *q {
                return;
            }
            *q = true;
        }
        let me = self.clone();
        tokio::spawn(async move {
            let _g = me.lock.lock().await;
            *me.queued.lock().unwrap() = false;
            if let Err(e) = me.sync(AUTHOR, None).await {
                tracing::warn!("photos plugin: {e}");
            }
        });
    }

    fn docker(&self) -> &Arc<DockerSvc> {
        &self.apps.docker
    }

    fn admin(&self, hd: &HeaderMap) -> Res<String> {
        let who = crate::ops::user(hd)?;
        self.docker().ops.admins.require_admin(&who, "the Photos libraries")?;
        Ok(who)
    }

    async fn facts(&self) -> Result<Option<Facts>, String> {
        let (paths, root, cfg) = (self.paths.clone(), self.docker().root.clone(), self.docker().ops.config.clone());
        blocking(move || {
            let Some(gid) = installed_gid(&paths.manifest, &system_group) else { return Ok(None) };
            let passwd = std::fs::read_to_string(rynas_docker::under(&root, "/etc/passwd")).unwrap_or_default();
            let users = crate::photos::users_checked(&passwd)?;
            let mut warnings = Vec::new();
            let groups: Vec<(String, Vec<String>)> = users
                .iter()
                .map(|u| {
                    let g = match crate::groups::user_groups_checked(&u.name) {
                        Ok(g) => g.unwrap_or_default(),
                        Err(e) => {
                            warnings.push(format!("{}: groups unknown ({e}): only the entries naming the user count", u.name));
                            Vec::new()
                        }
                    };
                    (u.name.clone(), g)
                })
                .collect();
            let shares = applied_shares(&cfg)?;
            let chosen = load_shared(&paths.shared)?;
            let kept = existing_shares(&chosen, &shares);
            let dropped: Vec<String> = chosen.iter().filter(|n| !kept.contains(n)).cloned().collect();
            if !dropped.is_empty() {
                save_shared(&paths.shared, &kept)?;
            }
            let mounted = crate::photos::mounted_users(&crate::photos::mountinfo(), &paths.roots);
            Ok(Some(Facts { gid, users, groups, shares, chosen: kept, dropped, mounted, warnings }))
        })
        .await
    }

    /// Computes the libraries, makes them readable by the plugin, writes the file and pokes
    /// the plugin. Called under [`Plugin::lock`].
    async fn sync(&self, who: &str, ctx: Option<&TaskCtx>) -> Result<(), String> {
        let say = |m: &str| {
            tracing::info!("photos plugin: {m}");
            if let Some(c) = ctx {
                c.log(m);
            }
        };
        let Some(f) = self.facts().await? else {
            tracing::debug!("photos plugin: not installed: nothing to do");
            if let Some(c) = ctx {
                c.log("the Photos plugin is not installed: nothing to do");
            }
            return Ok(());
        };
        for w in &f.warnings {
            say(&format!("warning: {w}"));
        }
        if !f.dropped.is_empty() {
            say(&format!("no longer shares, left out of the photo libraries: {}", f.dropped.join(", ")));
        }
        let d = self.docker().clone();
        let (run, roots) = (self.paths.run.clone(), self.paths.roots.clone());
        blocking(move || {
            root_dir(&run)?;
            root_dir(&roots)
        })
        .await?;
        let cancel = ctx.map(|c| c.token().clone());
        // personal libraries
        for name in gone_users(&f.users, &f.mounted) {
            match crate::photos::unmount_user(&d, &self.paths.roots, &name).await {
                Ok(()) => say(&format!("{name} is no longer a NAS user: Photos folder unmounted")),
                Err(e) => say(&format!("warning: {name}'s Photos folder: {e}")),
            }
        }
        let mut libs = Vec::new();
        for u in &f.users {
            let (root, error) = match self.personal_root(&d, u, f.gid, cancel.as_ref()).await {
                Ok(r) => (Some(r), None),
                Err(e) => (None, Some(e)),
            };
            libs.push(personal_spec(&u.name, root, error));
        }
        // shared libraries
        for name in &f.chosen {
            let Some(share) = f.shares.shares.iter().find(|s| &s.name == name) else { continue };
            let (root, error) = match self.shared_root(&d, who, share, f.gid, ctx).await {
                Ok(r) => (Some(r), None),
                Err(e) => (None, Some(e)),
            };
            libs.push(shared_spec(share, &f.groups, root, error));
        }
        for l in libs.iter().filter(|l| l.error.is_some()) {
            tracing::debug!("photos plugin: {}: {}", l.key, l.error.as_deref().unwrap_or_default());
        }
        let (path, all) = (self.paths.libraries.clone(), libs.clone());
        let rev = blocking(move || write_libraries(&path, all)).await?;
        say(&format!("{} libraries written (revision {rev})", libs.len()));
        *self.last.lock().unwrap() = Some(libs);
        let sock = self.paths.socket.clone();
        match blocking(move || poke(&sock)).await {
            Ok(None) => tracing::debug!("photos plugin: no socket: not told"),
            Ok(Some(s)) if (200..300).contains(&s) => tracing::debug!("photos plugin: told ({s})"),
            Ok(Some(s)) => tracing::warn!("photos plugin: the plugin answered {s} to the sync"),
            Err(e) => tracing::warn!("photos plugin: the plugin was not told: {e}"),
        }
        Ok(())
    }

    /// Mounts a user's `Photos` at `<roots>/<user>` and opens it to the plugin's group; `Err`:
    /// why the library cannot be read.
    async fn personal_root(&self, d: &Arc<DockerSvc>, u: &NasUser, gid: u32, cancel: Option<&CancellationToken>) -> Result<String, String> {
        // checked here first: the helper's own error is for the log, this one for the page
        let (root, user) = (d.root.clone(), u.clone());
        blocking(move || {
            let home = crate::photos::real_home(&root, &user)?;
            crate::photos_mount::open_photos(&home, user.uid).map(drop)
        })
        .await?;
        crate::photos::mount_user(d, &self.paths.roots, u, Some(gid), cancel).await?;
        Ok(self.paths.roots.join(&u.name).to_string_lossy().into_owned())
    }

    /// Lets the plugin's group read a shared folder: a read entry in the share's permissions,
    /// then a read ACL on what is already there; `Err`: why the library cannot be read.
    async fn shared_root(&self, d: &Arc<DockerSvc>, who: &str, share: &Share, gid: u32, ctx: Option<&TaskCtx>) -> Result<String, String> {
        if share.path.is_empty() {
            return Err("the share has no folder yet".into());
        }
        let real = rynas_docker::under(&d.root, &share.path);
        let r = real.clone();
        if !blocking(move || Ok(r.is_dir())).await.unwrap_or(false) {
            return Err(format!("the share's folder {} is not there (a volume not mounted, or an encrypted folder locked)", share.path));
        }
        let subject = GrantSubject::Group(PLUGIN_USER.to_string());
        let (cfg, path, who2, log, sname) = (d.ops.config.clone(), share.path.clone(), who.to_string(), ctx.cloned(), share.name.clone());
        let what = format!("{PLUGIN_USER} gets read access to {sname} for the Photos plugin");
        let (denied, applied) = blocking(move || {
            let mut denied = false;
            let applied = cfg
                .apply_update(&who2, rynas_services::shares::SHARES_KEY, &what, &|l| log.as_ref().map_or((), |c| c.log(l)), |cur| {
                    let Some(cur) = cur else { return Ok(None) };
                    let doc: SharesConfig = serde_json::from_value(cur).map_err(|e| e.to_string())?;
                    denied = crate::apps::share_grant_action(&doc.shares, &path, &subject, false).1 == ShareGrantAction::Denied;
                    crate::apps::with_share_grant(&doc, &path, &subject, false).map(|d| serde_json::to_value(d).map_err(|e| e.to_string())).transpose()
                })
                .map_err(|e| e.to_string())?;
            Ok((denied, applied.is_some()))
        })
        .await?;
        if denied {
            return Err(format!("the share denies the group {PLUGIN_USER}"));
        }
        let say = |m: &str| {
            tracing::info!("photos plugin: {m}");
            if let Some(c) = ctx {
                c.log(m);
            }
        };
        if applied {
            say(&format!("the share {} has a read entry for the group {PLUGIN_USER} (the Photos plugin)", share.name));
        }
        let done = GRANTED.lock().unwrap().contains(&real);
        if !done {
            let (dry, r, token) = (d.dry, real.clone(), ctx.map(|c| c.token().clone()));
            let c = blocking(move || {
                use rynas_services::idremap::{DryRemap, GroupGrant, HostRemap, RemapFs, grant};
                let fs: &dyn RemapFs = if dry { &DryRemap } else { &HostRemap };
                Ok(grant(fs, &[r], GroupGrant { gid, user: false, write: false, owner: None }, &|| token.as_ref().is_some_and(|t| t.is_cancelled())))
            })
            .await?;
            say(&format!("{}: read access for {PLUGIN_USER} on {} of {} entries", share.path, c.acl_entries, c.scanned));
            if c.errors > 0 {
                say(&format!("warning: {}: {} entries could not be changed: {}", share.path, c.errors, c.error_samples.join("; ")));
            } else if !c.cancelled {
                GRANTED.lock().unwrap().insert(real.clone());
            }
        }
        Ok(real.to_string_lossy().into_owned())
    }

    /// Answers 409 `plugin_not_installed` when the plugin is not installed.
    async fn require_installed(&self) -> Res<()> {
        let m = self.paths.manifest.clone();
        let ok = tokio::task::spawn_blocking(move || installed_gid(&m, &system_group).is_some()).await.map_err(Error::internal)?;
        if ok { Ok(()) } else { Err(Error::new(StatusCode::CONFLICT, error_codes::PLUGIN_NOT_INSTALLED, "the Photos plugin is not installed".into())) }
    }

    /// A sync as a task (`photos.libraries`), after saving `shared` when given.
    fn start(self: &Arc<Self>, who: &str, shared: Option<Vec<String>>) -> Res<Response> {
        let (p, who2) = (self.clone(), who.to_string());
        let id = self.docker().ops.tasks.spawn("photos.libraries", who, move |ctx| async move {
            let _g = p.lock.lock().await;
            if let Some(shares) = shared {
                let path = p.paths.shared.clone();
                let list = if shares.is_empty() { "none".to_string() } else { shares.join(", ") };
                blocking(move || save_shared(&path, &shares)).await?;
                ctx.log(&format!("shared photo libraries: {list}"));
            }
            p.sync(&who2, Some(&ctx)).await
        })?;
        Ok(accepted(id))
    }
}

// ---------------------------------------------------------------------------------------------
// routes
// ---------------------------------------------------------------------------------------------

fn plugin() -> Res<Arc<Plugin>> {
    PLUGIN.get().cloned().ok_or_else(|| Error::new(StatusCode::SERVICE_UNAVAILABLE, error_codes::BACKEND_UNAVAILABLE, "the Photos libraries are not managed by this rynasd".into()))
}

/// `GET /v1/photos/libraries` (administrators).
async fn libraries_get(hd: HeaderMap) -> Res<Json<PhotosAdmin>> {
    let p = plugin()?;
    p.admin(&hd)?;
    let (paths, last) = (p.paths.clone(), p.last.lock().unwrap().clone());
    let out = tokio::task::spawn_blocking(move || -> Result<PhotosAdmin, String> {
        let installed = installed_gid(&paths.manifest, &system_group).is_some();
        let shared = load_shared(&paths.shared)?;
        let libraries = last.or_else(|| read_libraries(&paths.libraries).map(|f| f.libraries)).unwrap_or_default();
        Ok(PhotosAdmin { installed, shared, libraries })
    })
    .await
    .map_err(Error::internal)?
    .map_err(Error::internal)?;
    Ok(Json(out))
}

/// `PUT /v1/photos/libraries/shared` (administrators): saves the choice and syncs, as a task.
async fn shared_put(hd: HeaderMap, body: Result<Json<SharedLibraries>, JsonRejection>) -> Res<Response> {
    let p = plugin()?;
    let who = p.admin(&hd)?;
    let Json(req) = body?;
    p.require_installed().await?;
    let cfg = p.docker().ops.config.clone();
    let doc = tokio::task::spawn_blocking(move || applied_shares(&cfg)).await.map_err(Error::internal)?.map_err(Error::internal)?;
    let shares = check_shares(&req.shares, &doc).map_err(|e| Error::invalid("shares", e))?;
    audit(&who, "libraries-shared", &if shares.is_empty() { "none".to_string() } else { shares.join(",") });
    p.start(&who, Some(shares))
}

/// `POST /v1/photos/sync` (administrators): a sync as a task.
async fn sync_post(hd: HeaderMap) -> Res<Response> {
    let p = plugin()?;
    let who = p.admin(&hd)?;
    p.require_installed().await?;
    audit(&who, "libraries-sync", "all");
    p.start(&who, None)
}

pub fn router() -> Router {
    Router::new()
        .route("/v1/photos/libraries", get(libraries_get))
        .route("/v1/photos/libraries/shared", put(shared_put))
        .route("/v1/photos/sync", post(sync_post))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rynas_api_types::{Access, PrincipalKind};

    fn user(name: &str) -> NasUser {
        NasUser { name: name.into(), uid: 1000, gid: 100, home: format!("/home/{name}") }
    }

    fn perm(kind: PrincipalKind, name: &str, access: Access) -> Permission {
        Permission { kind, name: name.into(), access }
    }

    fn share(name: &str, permissions: Vec<Permission>) -> Share {
        Share { name: name.into(), path: format!("/volume1/{name}"), permissions, ..Default::default() }
    }

    #[test]
    fn readers_and_writers_follow_the_share_matrix() {
        use rynas_api_types::PrincipalKind::{Group, User};
        let users = vec![
            ("ann".to_string(), vec!["family".to_string()]),
            ("bob".to_string(), vec!["family".to_string(), "staff".to_string()]),
            ("cid".to_string(), vec!["family".to_string()]),
            ("dan".to_string(), vec![]),
        ];
        let perms = vec![perm(Group, "family", Access::Ro), perm(Group, "staff", Access::Rw), perm(User, "cid", Access::Deny)];
        let (r, w) = access_lists("photos", &perms, &users);
        assert_eq!(r, ["ann", "bob"], "a deny wins over a group's read, no entry no access");
        assert_eq!(w, ["bob"], "writers are a subset of the readers");
        // an explicit RO of the user does not hide the RW of a group
        let perms = vec![perm(User, "ann", Access::Ro), perm(Group, "family", Access::Rw)];
        let (r, w) = access_lists("photos", &perms, &users);
        assert_eq!((r.len(), w.len()), (3, 3));
        // an empty matrix names nobody
        assert_eq!(access_lists("photos", &[], &users), (vec![], vec![]));
        // the spec carries them
        let s = shared_spec(&share("photos", vec![perm(Group, "staff", Access::Rw)]), &users, Some("/volume1/photos".into()), None);
        assert_eq!((s.key.as_str(), s.kind, s.readers.as_slice(), s.writers.as_slice()), ("shared:photos", LibraryKind::Shared, &["bob".to_string()][..], &["bob".to_string()][..]));
        let p = personal_spec("ann", None, Some("no Photos folder yet".into()));
        assert_eq!((p.key.as_str(), p.readers, p.writers, p.root), ("personal:ann", vec!["ann".to_string()], vec!["ann".to_string()], None));
    }

    #[test]
    fn libraries_file_grows_its_revision_and_is_readable_by_all() {
        use std::os::unix::fs::MetadataExt;
        let t = tempfile::tempdir().unwrap();
        let p = t.path().join("run/rynas/photos/libraries.json");
        assert!(read_libraries(&p).is_none());
        assert_eq!(write_libraries(&p, vec![personal_spec("ann", Some("/r/ann".into()), None)]).unwrap(), 1);
        assert_eq!(write_libraries(&p, vec![]).unwrap(), 2);
        let f = read_libraries(&p).unwrap();
        assert_eq!((f.revision, f.libraries.len()), (2, 0));
        assert_eq!(std::fs::metadata(&p).unwrap().mode() & 0o777, 0o644);
        assert_eq!(std::fs::metadata(p.parent().unwrap()).unwrap().mode() & 0o777, 0o755);
        assert!(!p.with_extension("json.tmp").exists());
        // a damaged file starts again from 1
        std::fs::write(&p, "{").unwrap();
        assert_eq!(write_libraries(&p, vec![]).unwrap(), 1);
        // a link where the folder should be is refused
        let link = t.path().join("link");
        std::os::unix::fs::symlink(t.path(), &link).unwrap();
        assert!(root_dir(&link).unwrap_err().contains("not a folder"));
    }

    #[test]
    fn installed_needs_the_manifest_and_the_group() {
        let t = tempfile::tempdir().unwrap();
        let paths = Paths::new(t.path(), &t.path().join("state/photos"));
        assert_eq!(paths.libraries, t.path().join("run/rynas/photos/libraries.json"));
        assert_eq!(paths.roots, t.path().join("run/rynas/photos/roots"));
        assert_eq!(paths.shared, t.path().join("state/photos/shared.json"));
        let group = |n: &str| (n == PLUGIN_USER).then_some(990);
        let none = |_: &str| None;
        assert_eq!(installed_gid(&paths.manifest, &group), None, "no manifest");
        std::fs::create_dir_all(paths.manifest.parent().unwrap()).unwrap();
        std::fs::write(&paths.manifest, "id = \"photos\"\n").unwrap();
        assert_eq!(installed_gid(&paths.manifest, &none), None, "no group");
        assert_eq!(installed_gid(&paths.manifest, &group), Some(990));
    }

    #[test]
    fn gone_users_are_unmounted_and_the_choice_follows_the_shares() {
        let mounted: BTreeSet<String> = ["ann".to_string(), "old".to_string()].into();
        assert_eq!(gone_users(&[user("ann"), user("bob")], &mounted), ["old"]);
        assert!(gone_users(&[user("ann"), user("old")], &mounted).is_empty());
        let cfg = SharesConfig { shares: vec![share("photos", vec![]), share("family", vec![])], ..Default::default() };
        let names = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(check_shares(&names(&["family", "photos", "family"]), &cfg).unwrap(), ["family", "photos"]);
        assert_eq!(check_shares(&names(&["gone"]), &cfg).unwrap_err(), "no share gone");
        assert_eq!(existing_shares(&names(&["gone", "photos"]), &cfg), ["photos"]);
        // the choice survives on disk; a damaged file is an error, never "nothing chosen"
        let t = tempfile::tempdir().unwrap();
        let p = t.path().join("photos/shared.json");
        assert!(load_shared(&p).unwrap().is_empty());
        save_shared(&p, &names(&["photos"])).unwrap();
        assert_eq!(load_shared(&p).unwrap(), ["photos"]);
        std::fs::write(&p, "[").unwrap();
        assert!(load_shared(&p).unwrap_err().contains("damaged"));
    }

    #[test]
    fn uploads_sync_at_most_once_a_minute() {
        let now = Instant::now();
        assert_eq!(upload_wait(None, now), Duration::ZERO);
        assert_eq!(upload_wait(Some(now), now + Duration::from_secs(20)), Duration::from_secs(40));
        assert_eq!(upload_wait(Some(now), now + Duration::from_secs(90)), Duration::ZERO);
    }

    #[test]
    fn the_plugin_is_poked_only_through_its_socket() {
        let t = tempfile::tempdir().unwrap();
        let sock = t.path().join("photos.sock");
        assert_eq!(poke(&sock).unwrap(), None, "no socket: nobody to tell");
        let l = std::os::unix::net::UnixListener::bind(&sock).unwrap();
        let h = std::thread::spawn(move || {
            let (mut s, _) = l.accept().unwrap();
            let mut buf = [0u8; 1024];
            let n = s.read(&mut buf).unwrap();
            s.write_all(b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\n\r\n").unwrap();
            String::from_utf8_lossy(&buf[..n]).into_owned()
        });
        assert_eq!(poke(&sock).unwrap(), Some(204));
        let req = h.join().unwrap();
        assert!(req.starts_with(&format!("POST {INTERNAL_SYNC} HTTP/1.1\r\n")), "{req}");
        assert!(req.contains("Content-Length: 0"));
    }
}
