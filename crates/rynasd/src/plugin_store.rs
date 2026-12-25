//! Optional plugins installed from the interface (`/v1/plugin-store`, tasks `plugins.install`
//! and `plugins.remove`).
//!
//! rynas knows its own optional plugins ([`KNOWN`]): the package of the same release as rynas
//! is downloaded from rynas's releases (`<RELEASES>/v<version>/`), checked against that
//! release's `SHA256SUMS` (fetched over HTTPS from the same place) and installed with
//! `apt-get install --no-remove` in the rynas-apt transient unit, so its dependencies and
//! recommendations come from the system's apt sources. Removal is `apt-get remove`: the
//! package's data (index, thumbnails) stays until a purge. The downloaded file is deleted
//! after the install. One install or removal at a time. `--dry-system` downloads and runs
//! nothing and writes or removes the manifest below the dry root.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::{Path as UrlPath, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use rynas_api_types::plugins::{PluginOffer, PluginStore, SHARE_DIR};
use rynas_api_types::{TaskStarted, error_codes};
use rynas_config::files;
use rynas_tasks::TaskCtx;

use crate::ops::{Error, Ops, Res, user};

/// Where rynas's release packages are downloaded from: `<RELEASES>/v<version>/<file>`.
pub const RELEASES: &str = "https://github.com/rylos/rynas/releases/download";
/// Where a downloaded package waits for apt (root 0755).
pub const DOWNLOAD_DIR: &str = "/var/cache/rynas/plugins";
/// The version of this rynas: the plugin package of the same release is installed.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

const APT_TIMEOUT: Duration = Duration::from_secs(1800);

/// A plugin rynas can install: its id and Debian package.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Known {
    pub id: &'static str,
    pub package: &'static str,
}

/// rynas's optional plugins.
pub const KNOWN: &[Known] = &[
    Known { id: "photos", package: "rynas-photos" },
    Known { id: "surveillance", package: "rynas-surveillance" },
];

/// Debian's name of this machine's architecture, when rynas builds packages for it.
pub fn deb_arch(rust_arch: &str) -> Option<&'static str> {
    match rust_arch {
        "x86_64" => Some("amd64"),
        _ => None,
    }
}

/// The file name of a package in rynas's releases (`<package>_<version>-1_<arch>.deb`).
pub fn deb_name(package: &str, version: &str, arch: &str) -> String {
    format!("{package}_{version}-1_{arch}.deb")
}

/// The SHA-256 of `name` in a `SHA256SUMS` text (`<hex>  <name>` lines).
pub fn sum_of(sums: &str, name: &str) -> Option<String> {
    sums.lines().find_map(|l| {
        let (sum, file) = l.split_once(char::is_whitespace)?;
        let file = file.trim_start().trim_start_matches('*');
        (file == name && sum.len() == 64 && sum.bytes().all(|b| b.is_ascii_hexdigit())).then(|| sum.to_ascii_lowercase())
    })
}

pub struct PluginStoreSvc {
    pub ops: Arc<Ops>,
    /// Where the system's files are ("/", or the dry root).
    pub root: PathBuf,
    pub dry: bool,
    /// The running install or removal: plugin id and task id.
    running: Mutex<Option<(String, String)>>,
}

pub type PsState = Option<Arc<PluginStoreSvc>>;

impl PluginStoreSvc {
    pub fn new(ops: Arc<Ops>, root: PathBuf, dry: bool) -> Self {
        Self { ops, root, dry, running: Mutex::new(None) }
    }

    fn manifest(&self, id: &str) -> PathBuf {
        files::under_root(&self.root, &Path::new(SHARE_DIR).join(id).join("manifest.toml"))
    }

    fn blocked(&self) -> Option<String> {
        if deb_arch(std::env::consts::ARCH).is_none() {
            return Some("arch".into());
        }
        if !self.dry && !Path::new("/usr/bin/apt-get").exists() {
            return Some("apt".into());
        }
        None
    }

    /// The offers, with the running task.
    pub fn list(&self) -> PluginStore {
        let running = self.running.lock().unwrap().clone();
        let blocked = self.blocked();
        PluginStore {
            plugins: KNOWN
                .iter()
                .map(|k| PluginOffer {
                    id: k.id.into(),
                    package: k.package.into(),
                    installed: self.manifest(k.id).is_file(),
                    version: VERSION.into(),
                    blocked: blocked.clone(),
                    task_id: running.as_ref().filter(|(id, _)| id == k.id).map(|(_, t)| t.clone()),
                })
                .collect(),
        }
    }
}

/// Clears the running task when it ends, however it ends.
struct Running(Arc<PluginStoreSvc>);

impl Drop for Running {
    fn drop(&mut self) {
        *self.0.running.lock().unwrap() = None;
    }
}

fn svc(st: &PsState) -> Res<Arc<PluginStoreSvc>> {
    st.clone().ok_or_else(|| {
        Error::new(StatusCode::SERVICE_UNAVAILABLE, error_codes::BACKEND_UNAVAILABLE, "configuration and tasks are not enabled in this rynasd".into())
    })
}

fn conflict(msg: String) -> Error {
    Error::new(StatusCode::CONFLICT, error_codes::CONFLICT, msg)
}

pub fn router(st: PsState) -> Router {
    let admins = st.as_ref().map(|s| s.ops.admins.clone()).unwrap_or_default();
    Router::new()
        .route("/v1/plugin-store", get(list_get))
        .route("/v1/plugin-store/{id}/install", post(install_post))
        .route("/v1/plugin-store/{id}/remove", post(remove_post))
        .with_state(st)
        .route_layer(axum::middleware::from_fn_with_state(
            crate::roles::AdminGate { policy: admins, what: "plugins" },
            crate::roles::admin_only,
        ))
}

async fn list_get(State(st): State<PsState>) -> Res<Json<PluginStore>> {
    let s = svc(&st)?;
    tokio::task::spawn_blocking(move || s.list()).await.map(Json).map_err(Error::internal)
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Op {
    Install,
    Remove,
}

async fn install_post(State(st): State<PsState>, UrlPath(id): UrlPath<String>, hd: HeaderMap) -> Res<Response> {
    start(st, id, hd, Op::Install).await
}

async fn remove_post(State(st): State<PsState>, UrlPath(id): UrlPath<String>, hd: HeaderMap) -> Res<Response> {
    start(st, id, hd, Op::Remove).await
}

async fn start(st: PsState, id: String, hd: HeaderMap, op: Op) -> Res<Response> {
    let (s, who) = (svc(&st)?, user(&hd)?);
    let k = *KNOWN.iter().find(|k| k.id == id).ok_or_else(|| Error::not_found(format!("no plugin {id}")))?;
    let installed = s.manifest(k.id).is_file();
    match op {
        Op::Install => {
            if let Some(b) = s.blocked() {
                return Err(conflict(format!("the plugin cannot be installed on this machine ({b})")));
            }
            if installed {
                return Err(conflict(format!("the plugin {id} is installed already")));
            }
        }
        Op::Remove if !installed => return Err(conflict(format!("the plugin {id} is not installed"))),
        Op::Remove => {}
    }
    {
        // taken before the task starts (its id follows): the guard clears it however it ends
        let mut running = s.running.lock().unwrap();
        if running.is_some() {
            return Err(conflict("another plugin install or removal is running".into()));
        }
        *running = Some((k.id.to_string(), String::new()));
    }
    tracing::info!(target: "rynas::audit", "plugin {} {:?} by {who}", k.id, op);
    let guard = Running(s.clone());
    let s2 = s.clone();
    let kind = if op == Op::Install { "plugins.install" } else { "plugins.remove" };
    let task = s.ops.tasks.spawn(kind, &who, move |ctx| async move {
        let _guard = guard;
        match op {
            Op::Install => install(&s2, &ctx, k).await,
            Op::Remove => remove(&s2, &ctx, k).await,
        }
    })?;
    if let Some((_, t)) = s.running.lock().unwrap().as_mut().filter(|(id, t)| id == k.id && t.is_empty()) {
        *t = task.clone();
    }
    Ok((StatusCode::ACCEPTED, Json(TaskStarted { task_id: task })).into_response())
}

fn client() -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(20))
        .https_only(true)
        .user_agent(concat!("rynas/", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|e| e.to_string())
}

async fn install(s: &PluginStoreSvc, ctx: &TaskCtx, k: Known) -> Result<(), String> {
    let arch = deb_arch(std::env::consts::ARCH).ok_or("no package for this architecture")?;
    let name = deb_name(k.package, VERSION, arch);
    let base = format!("{RELEASES}/v{VERSION}");
    if s.dry {
        ctx.log(&format!("dry system, not downloaded: {base}/{name}"));
        ctx.log(&format!("dry system, not run: apt-get install --no-remove -- {DOWNLOAD_DIR}/{name}"));
        tokio::time::sleep(Duration::from_millis(600)).await;
        let m = s.manifest(k.id);
        std::fs::create_dir_all(m.parent().unwrap_or(&m)).map_err(|e| format!("dry root: {e}"))?;
        std::fs::write(&m, format!("id = \"{}\"\nname = \"{}\"\napi = 1\nversion = \"{VERSION}\"\n", k.id, k.id)).map_err(|e| format!("dry root: {e}"))?;
        return Ok(());
    }
    ctx.log(&format!("downloading {base}/SHA256SUMS"));
    let resp = client()?
        .get(format!("{base}/SHA256SUMS"))
        .timeout(Duration::from_secs(60))
        .send()
        .await
        .map_err(|e| format!("cannot download the release's checksums: {e} (no network?)"))?;
    if !resp.status().is_success() {
        return Err(format!("cannot download the release's checksums: HTTP {}", resp.status().as_u16()));
    }
    let sums = resp.text().await.map_err(|e| e.to_string())?;
    let sum = sum_of(&sums, &name).ok_or_else(|| format!("the release v{VERSION} has no {name}"))?;
    let dir = files::under_root(&s.root, Path::new(DOWNLOAD_DIR));
    let log = |l: &str| ctx.log(l);
    let files = crate::ups_update::fetch_release(&dir, &[(name.as_str(), sum.as_str())], &base, &log).await?;
    let path = files.into_iter().next().ok_or("nothing downloaded")?;
    let target = path.to_string_lossy().into_owned();
    ctx.log(&format!("installing {name}"));
    crate::updates::finish_interrupted_dpkg(ctx, s.dry).await;
    let r = ctx.run(&crate::updates::apt(&["install", "--no-remove", "--", &target], APT_TIMEOUT)).await.map_err(|e| e.to_string());
    let _ = std::fs::remove_file(&path);
    r?;
    if !s.manifest(k.id).is_file() {
        return Err(format!("{} is installed but its manifest is missing", k.package));
    }
    ctx.log(&format!("{} {VERSION} installed", k.package));
    Ok(())
}

async fn remove(s: &PluginStoreSvc, ctx: &TaskCtx, k: Known) -> Result<(), String> {
    if s.dry {
        ctx.log(&format!("dry system, not run: apt-get remove -- {}", k.package));
        tokio::time::sleep(Duration::from_millis(600)).await;
        let _ = std::fs::remove_file(s.manifest(k.id));
        return Ok(());
    }
    crate::updates::finish_interrupted_dpkg(ctx, s.dry).await;
    ctx.run(&crate::updates::apt(&["remove", "--", k.package], APT_TIMEOUT)).await.map_err(|e| e.to_string())?;
    ctx.log(&format!("{} removed; its index and thumbnails stay until a purge", k.package));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_and_sums() {
        assert_eq!(deb_name("rynas-photos", "0.9.48", "amd64"), "rynas-photos_0.9.48-1_amd64.deb");
        assert_eq!(deb_arch("x86_64"), Some("amd64"));
        assert_eq!(deb_arch("riscv64"), None);
        let a = "a".repeat(64);
        let sums = format!("{}  rynas_0.9.48-1_amd64.deb\n{a}  rynas-photos_0.9.48-1_amd64.deb\nzz  bad.deb\n", "b".repeat(64));
        assert_eq!(sum_of(&sums, "rynas-photos_0.9.48-1_amd64.deb"), Some(a));
        assert_eq!(sum_of(&sums, "bad.deb"), None);
        assert_eq!(sum_of(&sums, "missing.deb"), None);
        assert!(KNOWN.iter().all(|k| rynas_api_types::plugins::valid_id(k.id)));
    }
}
