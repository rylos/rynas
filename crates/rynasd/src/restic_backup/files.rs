//! B6 (part 2): restore you can rely on (`docs/backup/plan.md` "B6 (part 2) API").
//!
//! - Downloads streamed from the worker's standard output through rynasd and rynas-web
//!   without a size limit and never whole in memory ([`stream_in`], the PC backups'
//!   [`crate::pc_agent::maint::from_worker`]): one file (with its `Content-Length`), or a
//!   stored zip (zip64) of files and folders of one version. A client that goes away closes
//!   the pipe: the worker's next write fails and it ends. At most [`MAX_STREAMS`] at once.
//! - Search by name across the versions of a job (worker `find`: each folder tree read
//!   once, capped, time-limited, kept in [`crate::read_cache`] until the repository changes).
//! - The folders a restore may write into, one level at a time, for the restore dialog's
//!   folder picker (volumes, the system volume's folder, disks below `/media`; never a
//!   symbolic link).

use std::path::Path as FsPath;
use std::sync::{Arc, LazyLock};

use axum::Json;
use axum::body::Body;
use axum::extract::{Path, Query, RawQuery, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::Response;
use rynas_api_types::backup::{
    BackupJob, FIND_MAX, FIND_QUERY_MAX, FindResult, RESTORE_FOLDERS_MAX, RestoreFolders, SnapshotScope, WorkerEvent, WorkerOp,
};
use rynas_api_types::error_codes;
use rynas_backup::{JobSecrets, repo_spec};
use serde::Deserialize;

use super::{
    BrowseQuery, ResticSvc, RsState, applied_job, check_inner_path, check_name, check_snapshot_id, check_target, content_disposition,
    mountinfo, restore_roots, scope_of, svc,
};
use crate::ops::{Error, Res};
use rynas_tasks::CancellationToken;
use crate::protection::{blocking, invalid};

/// Downloads streaming at once from NAS jobs and added repositories (each is a worker).
const MAX_STREAMS: usize = 3;
static STREAMS: LazyLock<Arc<tokio::sync::Semaphore>> = LazyLock::new(|| Arc::new(tokio::sync::Semaphore::new(MAX_STREAMS)));
/// The most paths of one zip (the address carries them).
const MAX_ZIP_PATHS: usize = 1000;
/// A search stops looking at more versions after this long (inside the read timeout).
const FIND_TIME_LIMIT_S: u32 = 90;

/// `?snapshot=…&path=…&path=…` of a zip.
fn zip_query(raw: Option<&str>) -> Res<(String, Vec<String>)> {
    let (mut snapshot, mut paths) = (String::new(), Vec::new());
    for pair in raw.unwrap_or("").split('&').filter(|s| !s.is_empty()) {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        let v = crate::pc_agent::percent_decode(v).ok_or_else(|| invalid("bad query string"))?;
        match k {
            "snapshot" => snapshot = v,
            "path" => paths.push(v),
            _ => {}
        }
    }
    check_snapshot_id(&snapshot)?;
    if paths.is_empty() || paths.len() > MAX_ZIP_PATHS {
        return Err(invalid(format!("name 1–{MAX_ZIP_PATHS} paths")));
    }
    for p in &paths {
        check_inner_path(p)?;
    }
    Ok((snapshot, paths))
}

/// The zip's file name: the one item's name, else the job's.
fn zip_name(job: &str, paths: &[String]) -> String {
    match paths {
        [p] => match p.rsplit('/').find(|s| !s.is_empty()) {
            Some(b) => format!("{b}.zip"),
            None => format!("{job}.zip"),
        },
        _ => format!("{job}-files.zip"),
    }
}

/// `GET …/jobs/{name}/zip?snapshot=&path=…`.
pub(super) async fn zip(State(st): State<RsState>, Path(name): Path<String>, RawQuery(raw): RawQuery) -> Res<Response> {
    let s = svc(&st)?;
    check_name(&name)?;
    let (snapshot, paths) = zip_query(raw.as_deref())?;
    let scope = scope_of(&s, &name).await;
    let (job, sec) = {
        let (s2, n) = (s.clone(), name.clone());
        blocking(&s.prot, move |_| applied_job(&s2, &n)).await?
    };
    let file = zip_name(&job.name, &paths);
    stream_in(&s, &job, &sec, Some(scope), snapshot, paths, true, &file).await
}

/// `GET …/repositories/{id}/zip?snapshot=&path=…` (every owner's versions).
pub(super) async fn zip_repo(State(st): State<RsState>, Path(id): Path<String>, RawQuery(raw): RawQuery) -> Res<Response> {
    let s = svc(&st)?;
    let (snapshot, paths) = zip_query(raw.as_deref())?;
    let (_, job, sec) = super::repositories::find_async(&s, &id).await?;
    let file = zip_name("backup", &paths);
    stream_in(&s, &job, &sec, None, snapshot, paths, true, &file).await
}

/// One file of a version (`zip` false: `paths` is that file) or a zip of files and folders,
/// streamed from the worker's standard output.
#[allow(clippy::too_many_arguments)]
pub(super) async fn stream_in(
    s: &Arc<ResticSvc>,
    job: &BackupJob,
    sec: &JobSecrets,
    scope: Option<SnapshotScope>,
    snapshot: String,
    paths: Vec<String>,
    zip: bool,
    file: &str,
) -> Res<Response> {
    let permit = STREAMS.clone().try_acquire_owned().map_err(|_| {
        Error::new(StatusCode::TOO_MANY_REQUESTS, error_codes::RATE_LIMITED, format!("{MAX_STREAMS} downloads are running: wait for one to finish"))
    })?;
    let req = s.request(
        &job.name,
        repo_spec(&job.destination, sec, job.bandwidth_kib),
        WorkerOp::Stream {
            snapshot,
            paths,
            zip,
            scope,
        },
    );
    let (argv, _) = rynas_backup::runner::command(&s.launch, &job.name, &req, None).map_err(Error::internal)?;
    let mut cmd = tokio::process::Command::new(&argv[0]);
    cmd.args(&argv[1..])
        .env_clear()
        .env("PATH", "/usr/sbin:/usr/bin:/sbin:/bin")
        .env("LANG", "C.UTF-8")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    let child = cmd.spawn().map_err(|e| Error::internal(format!("cannot start the worker: {e}")))?;
    let body = serde_json::to_vec(&req).map_err(Error::internal)?;
    let (stream, size) = crate::pc_agent::maint::from_worker(child, &body, !zip, permit).await?;
    let mut r = Response::new(Body::from_stream(stream));
    let h = r.headers_mut();
    h.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static(if zip { "application/zip" } else { "application/octet-stream" }),
    );
    if let Ok(v) = HeaderValue::from_str(&content_disposition(file)) {
        h.insert(header::CONTENT_DISPOSITION, v);
    }
    if let Some(n) = size {
        // a body shorter than this is a broken download to the browser too
        h.insert(header::CONTENT_LENGTH, HeaderValue::from(n));
    }
    Ok(r)
}

/// One file of a version, streamed whatever its size.
pub(super) async fn download_file(s: &Arc<ResticSvc>, job: &BackupJob, sec: &JobSecrets, scope: Option<SnapshotScope>, q: BrowseQuery) -> Res<Response> {
    check_snapshot_id(&q.snapshot)?;
    check_inner_path(&q.path)?;
    let file = q.path.rsplit('/').find(|s| !s.is_empty()).unwrap_or("file").to_string();
    stream_in(s, job, sec, scope, q.snapshot, vec![q.path], false, &file).await
}

#[derive(Deserialize)]
pub(super) struct FindQuery {
    q: String,
    #[serde(default)]
    max: u32,
    /// The page's name for this search (`find/cancel?id=` stops it), fresh for each one.
    #[serde(default)]
    id: String,
}

/// The searches under way that the page named (`id`), for Stop: id → (run, token).
static FINDS: LazyLock<std::sync::Mutex<std::collections::HashMap<String, (u64, CancellationToken)>>> = LazyLock::new(Default::default);
static FIND_RUN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// The most named searches kept at once (more: the oldest is stopped).
const MAX_FINDS: usize = 32;

fn check_find_id(id: &str) -> Res<()> {
    if (1..=64).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_') {
        Ok(())
    } else {
        Err(invalid("invalid search id"))
    }
}

/// A search under way: dropping it (the answer came, or the request was dropped because the
/// browser went away) stops its worker; its id leaves [`FINDS`].
struct FindRun {
    id: Option<(String, u64)>,
    token: CancellationToken,
}

impl FindRun {
    fn start(id: &str) -> Res<Self> {
        let token = CancellationToken::new();
        if id.is_empty() {
            return Ok(FindRun { id: None, token });
        }
        check_find_id(id)?;
        let run = FIND_RUN.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let mut g = FINDS.lock().unwrap_or_else(|p| p.into_inner());
        if g.len() >= MAX_FINDS
            && let Some(k) = g.iter().min_by_key(|(_, (r, _))| *r).map(|(k, _)| k.clone())
            && let Some((_, t)) = g.remove(&k)
        {
            t.cancel();
        }
        if let Some((_, old)) = g.insert(id.to_string(), (run, token.clone())) {
            old.cancel();
        }
        Ok(FindRun { id: Some((id.to_string(), run)), token })
    }
}

impl Drop for FindRun {
    fn drop(&mut self) {
        self.token.cancel();
        if let Some((id, run)) = &self.id {
            let mut g = FINDS.lock().unwrap_or_else(|p| p.into_inner());
            if g.get(id).is_some_and(|(r, _)| r == run) {
                g.remove(id);
            }
        }
    }
}

#[derive(Deserialize)]
pub(super) struct CancelQuery {
    id: String,
}

/// `POST /v1/backup/restic/find/cancel?id=`: stops the search the page named `id` (its
/// worker's unit is stopped); nothing when it already ended.
pub(super) async fn find_cancel(State(st): State<RsState>, Query(q): Query<CancelQuery>) -> Res<StatusCode> {
    svc(&st)?;
    check_find_id(&q.id)?;
    let t = FINDS.lock().unwrap_or_else(|p| p.into_inner()).remove(&q.id);
    if let Some((_, t)) = t {
        t.cancel();
    }
    Ok(StatusCode::NO_CONTENT)
}

/// `GET …/jobs/{name}/find?q=`.
pub(super) async fn find(State(st): State<RsState>, Path(name): Path<String>, Query(q): Query<FindQuery>) -> Res<Json<FindResult>> {
    let s = svc(&st)?;
    check_name(&name)?;
    let scope = scope_of(&s, &name).await;
    let (job, sec) = {
        let (s2, n) = (s.clone(), name.clone());
        blocking(&s.prot, move |_| applied_job(&s2, &n)).await?
    };
    Ok(Json(find_in(&s, &job, &sec, Some(scope), q).await?))
}

/// `GET …/repositories/{id}/find?q=` (every owner's versions).
pub(super) async fn find_repo(State(st): State<RsState>, Path(id): Path<String>, Query(q): Query<FindQuery>) -> Res<Json<FindResult>> {
    let s = svc(&st)?;
    let (_, job, sec) = super::repositories::find_async(&s, &id).await?;
    Ok(Json(find_in(&s, &job, &sec, None, q).await?))
}

async fn find_in(s: &Arc<ResticSvc>, job: &BackupJob, sec: &JobSecrets, scope: Option<SnapshotScope>, q: FindQuery) -> Res<FindResult> {
    let pattern = q.q.trim().to_string();
    if pattern.is_empty() || pattern.len() > FIND_QUERY_MAX || pattern.chars().any(char::is_control) {
        return Err(invalid(format!("a name or part of one, 1–{FIND_QUERY_MAX} characters")));
    }
    let max = if q.max == 0 { FIND_MAX } else { q.max.min(FIND_MAX) };
    let key = format!("find:{max}:{}:{pattern}", serde_json::to_string(&scope).unwrap_or_default());
    let op = WorkerOp::Find {
        pattern,
        max,
        time_limit_s: FIND_TIME_LIMIT_S,
        scope,
    };
    // in a task of its own, so that a dropped request (the browser left) or Stop stops the
    // worker's unit through the token instead of leaving it to run until its next line
    let run = FindRun::start(&q.id)?;
    let (s2, job2, sec2, token) = (s.clone(), job.clone(), sec.clone(), run.token.clone());
    let repo = super::repo_cache_key(job);
    let task = tokio::spawn(async move { crate::read_cache::cached(&repo, &key, super::read_op_until(&s2, &job2, &sec2, op, &token)).await });
    let r = task.await.map_err(Error::internal)?;
    drop(run);
    match r? {
        WorkerEvent::Found { result } => Ok(result),
        _ => Err(Error::internal("unexpected answer")),
    }
}

#[derive(Deserialize, Default)]
pub(super) struct FoldersQuery {
    #[serde(default)]
    path: String,
}

/// `GET /v1/backup/restic/folders?path=`: the folders a restore may write into.
pub(super) async fn folders(State(st): State<RsState>, Query(q): Query<FoldersQuery>) -> Res<Json<RestoreFolders>> {
    let s = svc(&st)?;
    blocking(&s.prot, move |_| folders_at(&q.path, &restore_roots(&mountinfo())).map_err(invalid))
        .await
        .map(Json)
}

/// The sub-folders of `path` (empty: the roots themselves), `roots` the places a restore
/// may write ([`restore_roots`]).
fn folders_at(path: &str, roots: &[String]) -> Result<RestoreFolders, String> {
    let path = path.trim().trim_end_matches('/');
    if path.is_empty() {
        let mut folders: Vec<String> = roots.iter().filter(|r| FsPath::new(r).is_dir()).cloned().collect();
        folders.sort();
        return Ok(RestoreFolders { path: String::new(), parent: None, folders, truncated: false });
    }
    let parent = if roots.iter().any(|r| r.trim_end_matches('/') == path) {
        if std::fs::symlink_metadata(path).map(|m| !m.is_dir()).unwrap_or(true) {
            return Err(format!("{path} is not a folder"));
        }
        Some(String::new())
    } else {
        check_target(path, roots)?;
        if !std::fs::symlink_metadata(path).is_ok_and(|m| m.is_dir()) {
            return Err(format!("{path} is not a folder"));
        }
        Some(path.rsplit_once('/').map(|(a, _)| a.to_string()).unwrap_or_default())
    };
    let mut folders = Vec::new();
    let mut truncated = false;
    for e in std::fs::read_dir(path).map_err(|e| format!("{path}: {e}"))?.flatten() {
        // the entry itself, never what a symlink points to
        if !e.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        let Some(n) = e.file_name().to_str().map(str::to_string) else { continue };
        // hidden folders, snapshots, recycle bins, rynas' own temporary folders
        if n.starts_with(['.', '#', '@']) {
            continue;
        }
        if folders.len() >= RESTORE_FOLDERS_MAX {
            truncated = true;
            break;
        }
        folders.push(format!("{path}/{n}"));
    }
    folders.sort_by_key(|f| f.to_lowercase());
    Ok(RestoreFolders { path: path.to_string(), parent, folders, truncated })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zip_queries_and_names() {
        let (s, p) = zip_query(Some("snapshot=abc123&path=%2Fvolume1%2Fdocs&path=%2Fvolume1%2Fa%20b.txt")).unwrap();
        assert_eq!(s, "abc123");
        assert_eq!(p, vec!["/volume1/docs".to_string(), "/volume1/a b.txt".to_string()]);
        assert!(zip_query(Some("snapshot=abc")).is_err());
        assert!(zip_query(Some("snapshot=zz&path=%2Fa")).is_err());
        assert!(zip_query(Some("snapshot=abc&path=%2Fa%2F..%2Fb")).is_err());
        assert_eq!(zip_name("docs", &["/volume1/docs/2024".into()]), "2024.zip");
        assert_eq!(zip_name("docs", &["/".into()]), "docs.zip");
        assert_eq!(zip_name("docs", &["/a".into(), "/b".into()]), "docs-files.zip");
    }

    #[test]
    fn restore_folders_one_level_without_links() {
        let t = tempfile::tempdir().unwrap();
        let vol = t.path().join("volume1");
        std::fs::create_dir_all(vol.join("docs/sub")).unwrap();
        std::fs::create_dir_all(vol.join("#snapshot")).unwrap();
        std::fs::create_dir_all(vol.join(".rynas-restore-1-0")).unwrap();
        std::fs::create_dir_all(t.path().join("elsewhere")).unwrap();
        std::fs::write(vol.join("file.txt"), "x").unwrap();
        std::os::unix::fs::symlink(t.path().join("elsewhere"), vol.join("link")).unwrap();
        let v = vol.display().to_string();
        let roots = vec![v.clone()];
        let top = folders_at("", &roots).unwrap();
        assert_eq!((top.folders, top.parent), (vec![v.clone()], None));
        let r = folders_at(&v, &roots).unwrap();
        assert_eq!(r.folders, vec![format!("{v}/docs")]);
        assert_eq!(r.parent.as_deref(), Some(""));
        let d = folders_at(&format!("{v}/docs/"), &roots).unwrap();
        assert_eq!((d.folders, d.parent), (vec![format!("{v}/docs/sub")], Some(v.clone())));
        assert!(folders_at(&format!("{v}/link"), &roots).is_err());
        assert!(folders_at(&format!("{v}/file.txt"), &roots).is_err());
        assert!(folders_at("/etc", &roots).is_err());
    }
}
