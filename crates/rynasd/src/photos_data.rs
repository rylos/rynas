//! Data the Photos plugin downloads when an administrator asks (`/v1/photos/map`,
//! `/v1/photos/faces`; docs/photos/02-roadmap.md M3 and M5): the offline world map (one
//! PMTiles archive of OpenStreetMap data, ~45 MB) and the face models (~39 MB).
//!
//! Each set is published at a fixed release of rynas with a description
//! (`<name>.json`: version and, for each file, its size, SHA-256 and address), refreshed by a
//! workflow. Nothing is downloaded until an administrator asks: the task streams each file to
//! a temporary name in the set's folder, checks its size and SHA-256, and only when all are good
//! puts them in place and writes what was installed ([`DATA_INFO`]); then the Photos daemon is
//! told (it reads the folder). No periodic check: the published version is read when an
//! administrator opens the page (kept [`SUCCESS_TTL`]); an update is the administrator's click.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use rynas_api_types::TaskStarted;
use rynas_api_types::photos::{DATA_INFO, DataFile, DataSet, DataState, faces, map};
use rynas_config::files;
use serde::Deserialize;

use crate::ops::{Error, Res};

const SUCCESS_TTL: Duration = Duration::from_secs(6 * 3600);
const FAILURE_TTL: Duration = Duration::from_secs(10 * 60);
const TIMEOUT: Duration = Duration::from_secs(8);
/// The whole download of a set: tens of MB on a slow line.
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(3600);
const MAX_BODY: usize = 16 * 1024;

/// A file of a description.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct PublishedFile {
    pub name: String,
    pub size: u64,
    pub sha256: String,
    pub url: String,
}

/// A description as published.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Published {
    pub version: String,
    pub files: Vec<PublishedFile>,
}

impl Published {
    pub fn size(&self) -> u64 {
        self.files.iter().map(|f| f.size).sum()
    }
}

/// The description, checked: a version of letters, digits and `.-_`; exactly the set's files,
/// each with a SHA-256 in hex and an HTTPS address among the set's release files; a plausible
/// total size.
pub fn parse(set: &DataSet, body: &[u8]) -> Result<Published, String> {
    if body.len() > MAX_BODY {
        return Err("too large".into());
    }
    let mut m: Published = serde_json::from_slice(body).map_err(|e| format!("not valid JSON: {e}"))?;
    m.version = m.version.trim().to_string();
    if m.version.is_empty() || m.version.len() > 32 || !m.version.bytes().all(|b| b.is_ascii_alphanumeric() || b".-_".contains(&b)) {
        return Err(format!("bad version {:?}", m.version));
    }
    let mut names: Vec<&str> = m.files.iter().map(|f| f.name.as_str()).collect();
    names.sort_unstable();
    let mut want = set.files.to_vec();
    want.sort_unstable();
    if names != want {
        return Err(format!("files {names:?}, expected {want:?}"));
    }
    let prefix = set.release_prefix();
    for f in &mut m.files {
        if f.sha256.len() != 64 || !f.sha256.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(format!("{}: bad sha256", f.name));
        }
        f.sha256 = f.sha256.to_ascii_lowercase();
        let rest = f.url.strip_prefix(&prefix).ok_or_else(|| format!("{}: url outside the {} release", f.name, set.name))?;
        if rest.is_empty() || rest.len() > 100 || rest.starts_with('.') || !rest.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b)) {
            return Err(format!("bad url {:?}", f.url));
        }
        if f.size == 0 {
            return Err(format!("{}: empty", f.name));
        }
    }
    if !(set.min_size..=set.max_size).contains(&m.size()) {
        return Err(format!("implausible size {}", m.size()));
    }
    Ok(m)
}

/// The last read of each published description (by set name) and when.
type Kept = HashMap<&'static str, (Instant, Option<Published>)>;

static PUBLISHED: LazyLock<tokio::sync::Mutex<Kept>> = LazyLock::new(Default::default);

fn client(timeout: Duration) -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .timeout(timeout)
        // a server that stops sending ends the task now, not after the whole hour
        .read_timeout(Duration::from_secs(60))
        .https_only(true)
        .user_agent(concat!("rynas/", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|e| e.to_string())
}

async fn fetch_published(set: &DataSet) -> Result<Published, String> {
    let mut resp = client(TIMEOUT)?.get(set.metadata_url()).send().await.map_err(|e| e.to_string())?;
    if !resp.status().is_success() {
        return Err(format!("HTTP {}", resp.status().as_u16()));
    }
    let mut body = Vec::new();
    while let Some(chunk) = resp.chunk().await.map_err(|e| e.to_string())? {
        if body.len() + chunk.len() > MAX_BODY {
            return Err("too large".into());
        }
        body.extend_from_slice(&chunk);
    }
    parse(set, &body)
}

/// The published set, read again when the kept answer is stale (`fresh`: always read).
async fn published(set: &DataSet, fresh: bool) -> Option<Published> {
    let mut g = PUBLISHED.lock().await;
    if !fresh
        && let Some((at, v)) = g.get(set.name)
        && at.elapsed() < if v.is_some() { SUCCESS_TTL } else { FAILURE_TTL }
    {
        return v.clone();
    }
    let v = match fetch_published(set).await {
        Ok(p) => Some(p),
        Err(e) => {
            tracing::warn!("photos {}: cannot read {}: {e}", set.name, set.metadata_url());
            None
        }
    };
    g.insert(set.name, (Instant::now(), v.clone()));
    v
}

fn dir(root: &Path, set: &DataSet) -> PathBuf {
    files::under_root(root, Path::new(set.dir))
}

/// What is installed: the info file, when every file of the set is there.
pub fn installed(dir: &Path, set: &DataSet) -> Option<DataFile> {
    let info: DataFile = serde_json::from_slice(&std::fs::read(dir.join(DATA_INFO)).ok()?).ok()?;
    let size: u64 = set.files.iter().map(|f| std::fs::metadata(dir.join(f)).map(|m| m.len())).sum::<Result<u64, _>>().ok()?;
    (size == info.size).then_some(info)
}

/// The folder 0755 and its files 0644, whatever rynasd's umask (0077) made of them: the Photos
/// daemon runs as its own user and reads them. Also mends what 0.9.57 wrote.
pub fn readable(dir: &Path, set: &DataSet) {
    use std::os::unix::fs::PermissionsExt;
    if !dir.is_dir() {
        return;
    }
    let set_mode = |p: &Path, m: u32| {
        if let Ok(meta) = std::fs::symlink_metadata(p)
            && !meta.file_type().is_symlink()
            && meta.permissions().mode() & 0o777 != m
            && let Err(e) = std::fs::set_permissions(p, std::fs::Permissions::from_mode(m))
        {
            tracing::warn!("photos {}: {}: {e}", set.name, p.display());
        }
    };
    set_mode(dir, 0o755);
    for f in set.files.iter().copied().chain([DATA_INFO]) {
        set_mode(&dir.join(f), 0o644);
    }
}

/// One download per set at a time (the task list's own guard is per subject).
static LOCKS: Mutex<Vec<&'static str>> = Mutex::new(Vec::new());

fn task_kind(set: &DataSet) -> String {
    format!("photos.{}", set.name)
}

async fn state(set: &'static DataSet, hd: HeaderMap) -> Res<Json<DataState>> {
    let who = crate::ops::user(&hd)?;
    let d = crate::photos_plugin::docker_svc()?;
    let manage = d.ops.admins.is_admin(&who);
    let path = dir(&d.root, set);
    let installed = tokio::task::spawn_blocking(move || {
        readable(&path, set);
        installed(&path, set)
    })
    .await
    .map_err(Error::internal)?;
    let available = if manage { published(set, false).await.map(|p| DataFile { size: p.size(), version: p.version }) } else { None };
    Ok(Json(DataState { installed, available, manage, task: d.ops.tasks.running(&task_kind(set), set.name).map(|t| t.id) }))
}

async fn start(set: &'static DataSet, hd: HeaderMap) -> Res<Response> {
    let who = crate::ops::user(&hd)?;
    let d = crate::photos_plugin::docker_svc()?;
    d.ops.admins.require_admin(&who, "the Photos downloads")?;
    tracing::info!(target: "rynas::audit", "photos {}-download by {who}", set.name);
    let path = dir(&d.root, set);
    let spawned = d.ops.tasks.spawn_once(&task_kind(set), set.name, &who, move |ctx| async move {
        {
            let mut l = LOCKS.lock().unwrap_or_else(|e| e.into_inner());
            if l.contains(&set.name) {
                return Err("a download of the same data runs".into());
            }
            l.push(set.name);
        }
        let r = async {
            let p = published(set, true).await.ok_or("cannot read the published description (no network?)")?;
            ctx.log(&format!("downloading {} {} ({} MB)", set.name, p.version, p.size() >> 20));
            download(&path, &p, &ctx).await?;
            readable(&path, set);
            ctx.log("in place");
            // the Photos daemon reads the folder again (a no-op when it is not installed)
            crate::photos_plugin::poke_daemon().await;
            Ok(())
        }
        .await;
        LOCKS.lock().unwrap_or_else(|e| e.into_inner()).retain(|n| *n != set.name);
        r
    })?;
    let id = match spawned {
        rynas_tasks::Spawned::New(id) | rynas_tasks::Spawned::Running(id) => id,
    };
    Ok((StatusCode::ACCEPTED, Json(TaskStarted { task_id: id })).into_response())
}

async fn remove(set: &'static DataSet, hd: HeaderMap) -> Res<StatusCode> {
    let who = crate::ops::user(&hd)?;
    let d = crate::photos_plugin::docker_svc()?;
    d.ops.admins.require_admin(&who, "the Photos downloads")?;
    tracing::info!(target: "rynas::audit", "photos {}-remove by {who}", set.name);
    let path = dir(&d.root, set);
    tokio::task::spawn_blocking(move || {
        let _ = std::fs::remove_file(path.join(DATA_INFO));
        for f in set.files {
            let _ = std::fs::remove_file(path.join(f));
        }
    })
    .await
    .map_err(Error::internal)?;
    crate::photos_plugin::poke_daemon().await;
    Ok(StatusCode::NO_CONTENT)
}

/// Streams each file to a temporary name and checks it; all good, puts them in place.
async fn download(dir: &Path, p: &Published, ctx: &rynas_tasks::TaskCtx) -> Result<(), String> {
    use sha2::Digest;
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
    use tokio::io::AsyncWriteExt;
    std::fs::DirBuilder::new().recursive(true).mode(0o755).create(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let total = p.size().max(1);
    let (mut before, mut last) = (0u64, 0u8);
    let parts: Vec<PathBuf> = p.files.iter().map(|f| dir.join(format!(".{}.part", f.name))).collect();
    let clean = || parts.iter().for_each(|x| drop(std::fs::remove_file(x)));
    for (f, part) in p.files.iter().zip(&parts) {
        let r: Result<(), String> = async {
            let mut resp = client(DOWNLOAD_TIMEOUT)?.get(&f.url).send().await.map_err(|e| format!("cannot download {}: {e}", f.url))?;
            if !resp.status().is_success() {
                return Err(format!("cannot download {}: HTTP {}", f.url, resp.status().as_u16()));
            }
            let file = std::fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(0o644)
                .custom_flags(libc::O_NOFOLLOW)
                .open(part)
                .map_err(|e| format!("{}: {e}", part.display()))?;
            let mut file = tokio::fs::File::from_std(file);
            let (mut n, mut hash) = (0u64, sha2::Sha256::new());
            while let Some(chunk) = resp.chunk().await.map_err(|e| format!("download interrupted: {e}"))? {
                if ctx.is_cancelled() {
                    return Err("cancelled".into());
                }
                n += chunk.len() as u64;
                if n > f.size {
                    return Err(format!("{} is larger than published", f.name));
                }
                hash.update(&chunk);
                file.write_all(&chunk).await.map_err(|e| format!("{}: {e}", part.display()))?;
                let pct = ((before + n) * 100 / total).min(99) as u8;
                if pct != last {
                    last = pct;
                    ctx.progress(pct);
                }
            }
            file.sync_all().await.map_err(|e| e.to_string())?;
            if n != f.size {
                return Err(format!("{}: {n} bytes downloaded, {} published", f.name, f.size));
            }
            let got: String = hash.finalize().iter().map(|x| format!("{x:02x}")).collect();
            if got != f.sha256 {
                return Err(format!("{}: SHA-256 {got} is not the published {}", f.name, f.sha256));
            }
            before += n;
            Ok(())
        }
        .await;
        if let Err(e) = r {
            clean();
            return Err(e);
        }
    }
    let _ = std::fs::remove_file(dir.join(DATA_INFO));
    for (f, part) in p.files.iter().zip(&parts) {
        std::fs::rename(part, dir.join(&f.name)).map_err(|e| e.to_string())?;
    }
    let info = serde_json::to_vec(&DataFile { version: p.version.clone(), size: p.size() }).map_err(|e| e.to_string())?;
    files::write_synced(&dir.join(DATA_INFO), &info, 0o644).map_err(|e| e.to_string())?;
    Ok(())
}

macro_rules! routes {
    ($set:expr, $get:ident, $post:ident, $del:ident) => {
        async fn $get(hd: HeaderMap) -> Res<Json<DataState>> {
            state(&$set, hd).await
        }
        async fn $post(hd: HeaderMap) -> Res<Response> {
            start(&$set, hd).await
        }
        async fn $del(hd: HeaderMap) -> Res<StatusCode> {
            remove(&$set, hd).await
        }
    };
}
routes!(map::SET, map_get, map_post, map_delete);
routes!(faces::SET, faces_get, faces_post, faces_delete);

pub fn router() -> Router {
    Router::new()
        .route("/v1/photos/map", get(map_get).post(map_post).delete(map_delete))
        .route("/v1/photos/faces", get(faces_get).post(faces_post).delete(faces_delete))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn descriptions_are_checked() {
        let sha = "ab".repeat(32);
        let file = |name: &str, url: &str, size: u64| serde_json::json!({"name": name, "size": size, "sha256": sha, "url": url});
        let doc = |files: Vec<serde_json::Value>| serde_json::json!({"version": "2026-12-01", "files": files}).to_string();
        let ok = doc(vec![file("world.pmtiles", "https://github.com/rylos/rynas/releases/download/map/world-20261201.pmtiles", 45 << 20)]);
        let p = parse(&map::SET, ok.as_bytes()).unwrap();
        assert_eq!((p.version.as_str(), p.size()), ("2026-12-01", 45 << 20));
        for bad in [
            doc(vec![file("world.pmtiles", "https://github.com/other/rynas/releases/download/map/w.pmtiles", 45 << 20)]),
            doc(vec![file("world.pmtiles", "https://github.com/rylos/rynas/releases/download/map/../x", 45 << 20)]),
            doc(vec![file("world.pmtiles", "https://github.com/rylos/rynas/releases/download/faces/w.pmtiles", 45 << 20)]),
            doc(vec![file("world.pmtiles", "https://github.com/rylos/rynas/releases/download/map/a?b", 45 << 20)]),
            doc(vec![file("world.pmtiles", "https://github.com/rylos/rynas/releases/download/map/w.pmtiles", 10)]),
            doc(vec![file("evil.so", "https://github.com/rylos/rynas/releases/download/map/w.pmtiles", 45 << 20)]),
            doc(vec![]),
            "{}".to_string(),
        ] {
            assert!(parse(&map::SET, bad.as_bytes()).is_err(), "{bad}");
        }
        let two = doc(vec![
            file("yunet.onnx", "https://github.com/rylos/rynas/releases/download/faces/yunet.onnx", 232_589),
            file("sface.onnx", "https://github.com/rylos/rynas/releases/download/faces/sface.onnx", 38_696_353),
        ]);
        assert_eq!(parse(&faces::SET, two.as_bytes()).unwrap().files.len(), 2);

        let dir = tempfile::tempdir().unwrap();
        assert_eq!(installed(dir.path(), &map::SET), None);
        std::fs::write(dir.path().join(map::FILE), vec![0u8; 10]).unwrap();
        std::fs::write(dir.path().join(DATA_INFO), br#"{"version":"v","size":11}"#).unwrap();
        assert_eq!(installed(dir.path(), &map::SET), None, "a size that differs is not the set");
        std::fs::write(dir.path().join(DATA_INFO), br#"{"version":"v","size":10}"#).unwrap();
        assert_eq!(installed(dir.path(), &map::SET), Some(DataFile { version: "v".into(), size: 10 }));
    }

    #[test]
    fn files_are_made_readable_whatever_the_umask() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        let d = root.path().join("maps");
        std::fs::create_dir(&d).unwrap();
        std::fs::set_permissions(&d, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::write(d.join(map::FILE), b"x").unwrap();
        std::fs::set_permissions(d.join(map::FILE), std::fs::Permissions::from_mode(0o600)).unwrap();
        readable(&d, &map::SET);
        assert_eq!(std::fs::metadata(&d).unwrap().permissions().mode() & 0o777, 0o755);
        assert_eq!(std::fs::metadata(d.join(map::FILE)).unwrap().permissions().mode() & 0o777, 0o644);
    }
}
