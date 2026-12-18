//! Browsing backups (docs/backup/plan.md "Browsing backups (File and SMB)"): what the file
//! manager's "Backups" (`/@versions`, [`crate::files`]) and the SMB share of the versions
//! read, as root. Who may see what is decided by the file manager (its users) and by the
//! share's access list (administrators); this module lists jobs, versions and folders, reads
//! files and starts restores.
//!
//! A job's versions and the folders of a version are the restore browser's reads (worker
//! `snapshots` and `ls`), kept in [`crate::read_cache`] until a task changes the repository
//! (a run, a prune, a forget), so a click reads one folder once and nothing walks a whole
//! version.

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::Response;
use rynas_api_types::backup::{
    BACKUP_KEY, BackupConfig, BackupJob, BackupSource, MountJob, NodeEntry, RestoreConflict, RestoreRequest, RestoreTarget, WorkerOp,
};
use rynas_api_types::backup_browse::{self as bb, BrowseVersion};
use rynas_api_types::{SharesConfig, error_codes};
use rynas_services::SHARES_KEY;

use super::{BrowseQuery, FromFiles, ResticSvc, RestoreQuery, SVC, applied_job, backup_path, browse_in, removable, restore_in, scope_of, snapshots_in, source_paths};
use crate::ops::{Error, Res};
use crate::protection::invalid;
use crate::services::from_value;

fn svc() -> Res<Arc<ResticSvc>> {
    SVC.get()
        .cloned()
        .ok_or_else(|| Error::new(StatusCode::SERVICE_UNAVAILABLE, error_codes::BACKEND_UNAVAILABLE, "backups are not enabled in this rynasd".into()))
}

/// A NAS job as the place shows it.
#[derive(Debug, Clone)]
pub struct JobLook {
    pub name: String,
    /// A removable drive's job: the drive's name.
    pub drive: Option<String>,
    /// The recorded paths of its shares and folders (what a user may be shown).
    pub folders: Vec<String>,
}

/// The applied NAS jobs.
pub fn jobs() -> Res<Vec<JobLook>> {
    let s = svc()?;
    let b: BackupConfig = from_value(s.prot.ops.config.applied(BACKUP_KEY)?)?;
    Ok(b
        .jobs
        .iter()
        .map(|j| JobLook {
            name: j.name.clone(),
            drive: removable::binding_of(j).map(|b| b.display_name().to_string()),
            folders: source_paths(&s, j).unwrap_or_default().into_iter().filter(|(p, special)| special.is_none() && !p.is_empty()).map(|(p, _)| p).collect(),
        })
        .collect())
}

/// The folder names of a job's recorded paths: its shares by name (an encrypted one marked),
/// a drive by its label, the configuration and the apps by what they are.
pub fn names(job: &BackupJob, shares: &SharesConfig) -> BTreeMap<String, String> {
    let mut m = BTreeMap::new();
    for sh in &shares.shares {
        if sh.path.is_empty() {
            continue;
        }
        if let Ok(p) = backup_path(&sh.path, sh.encrypted) {
            let name = if p == sh.path { sh.name.clone() } else { format!("{} (encrypted)", sh.name) };
            m.insert(p, name);
        }
    }
    for src in &job.sources {
        if let BackupSource::Removable(b) = src {
            m.insert(b.as_path(), b.display_name().to_string());
        }
    }
    m.insert("/rynas-config".into(), "rynas configuration".into());
    m
}

/// The source names of `job` from the applied shares.
pub fn names_of(job: &BackupJob) -> BTreeMap<String, String> {
    let shares: SharesConfig = svc()
        .and_then(|s| from_value(s.prot.ops.config.applied(SHARES_KEY)?))
        .unwrap_or_default();
    names(job, &shares)
}

/// The name of the source folder of the recorded path `p`: from [`names_of`], an app's
/// folder as `<stack> (app)`; `None`: its last component.
pub fn source_name(names: &BTreeMap<String, String>, p: &str) -> Option<String> {
    if let Some(n) = names.get(p) {
        return Some(n.clone());
    }
    let stack = p.strip_prefix(rynas_api_types::backup::APP_ROOT)?.strip_prefix('/')?;
    (!stack.is_empty() && !stack.contains('/')).then(|| format!("{stack} (app)"))
}

/// `YYYY-MM-DD HH.MM` in the NAS' time zone.
pub fn minute(ms: u64) -> String {
    let tz = rynas_power::system_tz();
    jiff::Timestamp::from_millisecond(ms as i64)
        .map(|t| {
            let z = t.to_zoned(tz);
            bb::minute_label(z.year().into(), z.month() as u32, z.day() as u32, z.hour() as u32, z.minute() as u32)
        })
        .unwrap_or_else(|_| ms.to_string())
}

/// A job's versions, newest first (this NAS' snapshots).
pub async fn versions(job: &str) -> Res<(BackupJob, Vec<BrowseVersion>)> {
    let s = svc()?;
    let (j, sec) = {
        let (s2, n) = (s.clone(), job.to_string());
        tokio::task::spawn_blocking(move || applied_job(&s2, &n)).await.map_err(Error::internal)??
    };
    let scope = scope_of(&s, &j.name).await;
    let list = snapshots_in(&s, &j, &sec, Some(scope)).await?;
    Ok((j, bb::versions(&list, minute)))
}

/// The entries of the folder `real` in snapshot `snap` of `job` (sorted: folders first).
pub async fn list(job: &str, snap: &str, real: &str) -> Res<Vec<NodeEntry>> {
    let s = svc()?;
    let (j, sec) = {
        let (s2, n) = (s.clone(), job.to_string());
        tokio::task::spawn_blocking(move || applied_job(&s2, &n)).await.map_err(Error::internal)??
    };
    let scope = scope_of(&s, &j.name).await;
    browse_in(&s, &j, &sec, Some(scope), BrowseQuery { snapshot: snap.to_string(), path: real.to_string() }).await
}

/// The entry of `real` itself (from its folder's listing); `None`: not in that version.
pub async fn entry(job: &str, snap: &str, real: &str) -> Res<Option<NodeEntry>> {
    let Some((parent, name)) = real.trim_end_matches('/').rsplit_once('/') else { return Ok(None) };
    let parent = if parent.is_empty() { "/" } else { parent };
    Ok(list(job, snap, parent).await?.into_iter().find(|e| e.name == name))
}

/// A file of a version, streamed (`inline`: shown by the browser, with a type from its name).
pub async fn file(job: &str, snap: &str, real: &str, inline: bool) -> Res<Response> {
    let s = svc()?;
    let (j, sec) = {
        let (s2, n) = (s.clone(), job.to_string());
        tokio::task::spawn_blocking(move || applied_job(&s2, &n)).await.map_err(Error::internal)??
    };
    let scope = scope_of(&s, &j.name).await;
    let name = real.rsplit('/').find(|x| !x.is_empty()).unwrap_or("file").to_string();
    let mut r = super::files::stream_in(&s, &j, &sec, Some(scope), snap.to_string(), vec![real.to_string()], false, &name).await?;
    if inline {
        let h = r.headers_mut();
        h.insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type(&name)));
        h.insert(header::CONTENT_DISPOSITION, HeaderValue::from_static("inline"));
        h.insert(header::CACHE_CONTROL, HeaderValue::from_static("private, max-age=3600"));
        h.insert("X-Content-Type-Options", HeaderValue::from_static("nosniff"));
        // a document of a backup never runs scripts in the interface's origin
        h.insert(header::CONTENT_SECURITY_POLICY, HeaderValue::from_static("sandbox; default-src 'none'; img-src 'self' data:; media-src 'self'; style-src 'unsafe-inline'"));
    }
    Ok(r)
}

/// The type a preview is shown with; anything else downloads (`application/octet-stream`).
fn content_type(name: &str) -> &'static str {
    let ext = name.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase()).unwrap_or_default();
    match ext.as_str() {
        "jpg" | "jpeg" => "image/jpeg",
        "png" => "image/png",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "avif" => "image/avif",
        "bmp" => "image/bmp",
        "pdf" => "application/pdf",
        "mp4" | "m4v" => "video/mp4",
        "webm" => "video/webm",
        "mp3" => "audio/mpeg",
        "ogg" | "oga" => "audio/ogg",
        "flac" => "audio/flac",
        "wav" => "audio/wav",
        "txt" | "log" | "md" | "csv" => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    }
}

/// Items of a version as one zip (folders whole).
pub async fn zip(job: &str, snap: &str, reals: Vec<String>, name: &str) -> Res<Response> {
    let s = svc()?;
    let (j, sec) = {
        let (s2, n) = (s.clone(), job.to_string());
        tokio::task::spawn_blocking(move || applied_job(&s2, &n)).await.map_err(Error::internal)??
    };
    let scope = scope_of(&s, &j.name).await;
    super::files::stream_in(&s, &j, &sec, Some(scope), snap.to_string(), reals, true, name).await
}

/// The first `max` bytes of a file of a version and its size (the text preview).
pub async fn head(job: &str, snap: &str, real: &str, size: u64, max: usize) -> Res<Vec<u8>> {
    use futures_util::StreamExt;
    let r = file(job, snap, real, false).await?;
    let mut body = r.into_body().into_data_stream();
    let mut out = Vec::with_capacity(max.min(size as usize));
    while out.len() < max {
        match body.next().await {
            Some(Ok(b)) => out.extend_from_slice(&b[..b.len().min(max - out.len())]),
            Some(Err(e)) => return Err(Error::internal(e)),
            None => break,
        }
    }
    // the rest is not read: dropping the body ends the worker
    Ok(out)
}

/// A restore of items of a version into the folder `dest` of a shared folder (`share_root`),
/// checked by the file manager for its user: task `backup.restore` owned by `user`.
#[allow(clippy::too_many_arguments)]
pub async fn restore(user: &str, job: &str, snap: &str, reals: Vec<String>, dest: &str, share_root: &str, conflict: RestoreConflict, time_ms: u64) -> Res<String> {
    let s = svc()?;
    let (j, sec) = {
        let (s2, n) = (s.clone(), job.to_string());
        tokio::task::spawn_blocking(move || applied_job(&s2, &n)).await.map_err(Error::internal)??
    };
    if reals.is_empty() {
        return Err(invalid("choose what to restore"));
    }
    let scope = scope_of(&s, &j.name).await;
    let date = jiff::Timestamp::from_millisecond(time_ms as i64)
        .map(|t| t.to_zoned(rynas_power::system_tz()).date().to_string())
        .map_err(Error::internal)?;
    let rr = RestoreRequest { snapshot: snap.to_string(), paths: reals, target: RestoreTarget::Folder { path: dest.to_string() }, conflict, keep_paths: false };
    let from = FromFiles { label: date, share_root: share_root.to_string() };
    restore_in(&s, user, j, sec, Some(scope), RestoreQuery { confirm: false }, rr, Some(from))
}

/// The mount's jobs: every applied NAS job with its repository and source names.
pub fn mount_jobs() -> Res<Vec<MountJob>> {
    let s = svc()?;
    let b: BackupConfig = from_value(s.prot.ops.config.applied(BACKUP_KEY)?)?;
    let mut out = Vec::new();
    for j in &b.jobs {
        let Ok((job, sec)) = applied_job(&s, &j.name) else { continue };
        let req = s.request(&job.name, super::repo_spec(&job.destination, &sec, job.bandwidth_kib), WorkerOp::Space);
        out.push(MountJob { name: job.name.clone(), repo: req.repo, cache_dir: req.cache_dir, scope: None, names: names_of(&job) });
    }
    Ok(out)
}

/// [`mount_jobs`] with each job's scope (this NAS' versions only).
pub async fn mount_jobs_scoped() -> Res<Vec<MountJob>> {
    let s = svc()?;
    let mut list = tokio::task::spawn_blocking(mount_jobs).await.map_err(Error::internal)??;
    for j in &mut list {
        j.scope = Some(scope_of(&s, &j.name).await);
    }
    Ok(list)
}

/// A plain body for a few small answers.
pub fn bytes_response(b: Vec<u8>) -> Response {
    let mut r = Response::new(Body::from(b));
    r.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static("application/octet-stream"));
    r
}

#[cfg(test)]
mod tests {
    use super::*;
    use rynas_api_types::Share;

    #[test]
    fn sources_are_named_for_people() {
        let shares = SharesConfig {
            shares: vec![Share { name: "docs".into(), path: "/volume1/docs".into(), ..Default::default() }],
            ..Default::default()
        };
        let mut job: BackupJob =
            serde_json::from_value(serde_json::json!({"name": "usb", "sources": [], "destination": {"kind": "local", "path": "/volume1/bk"}})).unwrap();
        job.sources = vec![BackupSource::Removable(rynas_api_types::backup::RemovableBinding {
            fs_uuid: "AB12-CD34".into(),
            label: "STICK".into(),
            folder: "Photos".into(),
            ..Default::default()
        })];
        let n = names(&job, &shares);
        assert_eq!(n.get("/volume1/docs").map(String::as_str), Some("docs"));
        assert_eq!(n.get("/removable/AB12-CD34/Photos").map(String::as_str), Some("STICK"));
        assert_eq!(source_name(&n, "/rynas-apps/media").as_deref(), Some("media (app)"));
        assert_eq!(source_name(&n, "/volume1/other"), None);
        assert_eq!(content_type("a.PDF"), "application/pdf");
        assert_eq!(content_type("a.html"), "application/octet-stream", "never rendered as a page");
    }
}
