//! B6 (part 3): file history in the file manager (docs/backup/plan.md "B6 (part 3) API").
//!
//! The file manager's routes (`/v1/files/versions…`, [`crate::files`]) decide who may see
//! what: the item must be readable by the user now (the file manager's own `stat`, run as
//! the user), reached without a symbolic link from its shared folder, and a restore needs
//! write access where it writes. Then this module lists, as root, every version of that one
//! path:
//!
//! - in the repositories of the NAS backup jobs whose folder sources cover it (worker
//!   `history`: the versions of this NAS, each with the item's size, time and a fingerprint
//!   of its contents; kept in [`crate::read_cache`] until the repository changes);
//! - in the btrfs snapshots of the snapshot jobs of its shared folder (the Snapshots page's
//!   jobs; reached name by name, never through a link).
//!
//! Nothing else of a version is reachable from here: a download, a diff or a restore names
//! the item's own path and a version the list holds.

use std::path::{Path as FsPath, PathBuf};
use std::sync::Arc;

use axum::body::Body;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::Response;
use rynas_api_types::backup::{
    BACKUP_KEY, BackupConfig, BackupJob, DIFF_MAX_BYTES, DiffSide, FileDiff, FileVersion, FileVersions, PathVersion, RestoreConflict,
    RestoreRequest, RestoreTarget, VersionRef, VersionRestoreMode, VersionRestoreRequest, VersionSource, VersionsProblem, WorkerEvent,
    WorkerOp,
};
use rynas_api_types::{TaskInfo, error_codes};
use rynas_backup::JobSecrets;
use sha2::Digest;

use super::{ResticSvc, RestoreQuery, SVC, applied_job, content_disposition, dl_dir, read_op_cached_in, read_op_in, restore_in, scope_of, source_paths};
use crate::ops::{Error, Res};
use crate::protection::{conflict, invalid, not_found};
use crate::services::from_value;

/// An item of the file manager, as checked by [`crate::files`] for the session's user.
#[derive(Debug, Clone)]
pub struct Item {
    /// The file manager's path (`/docs/report.odt`).
    pub vpath: String,
    /// Where it is on the NAS (`/volume1/docs/report.odt`), reached without a link.
    pub real: PathBuf,
    /// Its shared folder on the NAS (a restore writes below it).
    pub share_root: PathBuf,
    pub dir: bool,
    pub size: u64,
    /// Seconds, as the file manager's `stat` gives it.
    pub mtime_s: i64,
    pub admin: bool,
    pub user: String,
}

fn svc() -> Res<Arc<ResticSvc>> {
    SVC.get()
        .cloned()
        .ok_or_else(|| Error::new(StatusCode::SERVICE_UNAVAILABLE, error_codes::BACKEND_UNAVAILABLE, "versions are not available".into()))
}

fn real_text(item: &Item) -> Res<String> {
    item.real.to_str().map(str::to_string).ok_or_else(|| invalid("the path is not UTF-8"))
}

/// The applied NAS jobs whose folder sources hold `real` (a share or a folder; never the
/// configuration, an app or a removable drive).
async fn covering(s: &Arc<ResticSvc>, real: &FsPath) -> Res<Vec<(BackupJob, JobSecrets)>> {
    let (s2, real) = (s.clone(), real.to_path_buf());
    tokio::task::spawn_blocking(move || -> Res<Vec<(BackupJob, JobSecrets)>> {
        let b: BackupConfig = from_value(s2.prot.ops.config.applied(BACKUP_KEY)?)?;
        let mut out = Vec::new();
        for j in b.jobs {
            let covers = source_paths(&s2, &j)
                .unwrap_or_default()
                .into_iter()
                .filter(|(p, special)| special.is_none() && !p.is_empty())
                .any(|(p, _)| real.starts_with(FsPath::new(&p)));
            if covers && let Ok(pair) = applied_job(&s2, &j.name) {
                out.push(pair);
            }
        }
        Ok(out)
    })
    .await
    .map_err(Error::internal)?
}

/// The versions of `real` in `job`'s repository (this NAS' versions), newest first.
async fn history_of(s: &Arc<ResticSvc>, job: &BackupJob, sec: &JobSecrets, real: &str) -> Res<Vec<PathVersion>> {
    let scope = scope_of(s, &job.name).await;
    let key = format!("history:{real}");
    match read_op_cached_in(s, job, sec, WorkerOp::History { path: real.to_string(), scope: Some(scope) }, &key).await? {
        WorkerEvent::History { list } => Ok(list),
        _ => Err(Error::internal("unexpected answer")),
    }
}

/// `changed` for a list of one job's versions, newest first: each differs from the next older.
fn mark_changed(list: &mut [FileVersion], fingerprints: &[String]) {
    for i in 0..list.len() {
        list[i].changed = fingerprints.get(i + 1).is_none_or(|older| *older != fingerprints[i]);
    }
}

fn same_as_current(item: &Item, dir: bool, size: u64, mtime_ms: Option<u64>) -> bool {
    !item.dir && !dir && size == item.size && mtime_ms.is_some_and(|m| (m / 1000) as i64 == item.mtime_s)
}

/// `GET /v1/files/versions?path=`.
pub async fn versions(item: &Item) -> Res<FileVersions> {
    let s = svc()?;
    let real = real_text(item)?;
    let mut out = FileVersions { path: item.vpath.clone(), dir: item.dir, backup_path: item.admin.then(|| real.clone()), ..Default::default() };
    for (job, sec) in covering(&s, &item.real).await? {
        out.jobs.push(job.name.clone());
        let list = match history_of(&s, &job, &sec, &real).await {
            Ok(l) => l,
            Err(e) => {
                out.problems.push(VersionsProblem { job: job.name.clone(), message: e.2 });
                continue;
            }
        };
        let fps: Vec<String> = list.iter().map(|v| v.fingerprint.clone()).collect();
        let mut vs: Vec<FileVersion> = list
            .into_iter()
            .map(|v| FileVersion {
                source: VersionSource::Backup,
                job: job.name.clone(),
                same_as_current: same_as_current(item, v.dir, v.size, v.mtime_ms),
                version: v.snapshot,
                time_ms: v.time_ms,
                dir: v.dir,
                size: v.size,
                mtime_ms: v.mtime_ms,
                changed: false,
            })
            .collect();
        mark_changed(&mut vs, &fps);
        out.versions.extend(vs);
    }
    let (p, real_path) = (s.prot.clone(), item.real.clone());
    let snaps = tokio::task::spawn_blocking(move || crate::snapshots::file_versions(&p, &real_path)).await.map_err(Error::internal)?;
    match snaps {
        Ok((jobs, list)) => {
            out.jobs.extend(jobs.iter().cloned());
            for job in jobs {
                let mine: Vec<_> = list.iter().filter(|v| v.job == job).collect();
                let fps: Vec<String> = mine.iter().map(|v| v.fingerprint.clone()).collect();
                let mut vs: Vec<FileVersion> = mine
                    .iter()
                    .map(|v| FileVersion {
                        source: VersionSource::Snapshot,
                        job: v.job.clone(),
                        version: v.name.clone(),
                        time_ms: v.created_ms,
                        dir: v.dir,
                        size: v.size,
                        mtime_ms: Some(v.mtime_ms),
                        changed: false,
                        same_as_current: same_as_current(item, v.dir, v.size, Some(v.mtime_ms)),
                    })
                    .collect();
                mark_changed(&mut vs, &fps);
                out.versions.extend(vs);
            }
        }
        Err(e) => out.problems.push(VersionsProblem { job: "snapshots".into(), message: e.2 }),
    }
    out.versions.sort_by_key(|v| std::cmp::Reverse(v.time_ms));
    Ok(out)
}

/// A backup version of the item, checked: a job that covers it and a version that holds it.
async fn backup_version(s: &Arc<ResticSvc>, item: &Item, job: &str, version: &str) -> Res<(BackupJob, JobSecrets, PathVersion)> {
    let real = real_text(item)?;
    let (job, sec) = covering(s, &item.real)
        .await?
        .into_iter()
        .find(|(j, _)| j.name == job)
        .ok_or_else(|| not_found(format!("backup job {job} for this item")))?;
    let v = history_of(s, &job, &sec, &real)
        .await?
        .into_iter()
        .find(|v| v.snapshot == version || (version.len() >= 8 && v.snapshot.starts_with(version)))
        .ok_or_else(|| not_found(format!("version {version} of this item")))?;
    Ok((job, sec, v))
}

/// `GET /v1/files/versions/download?path=&source=&job=&version=`: a file (streamed, any
/// size), a backup's folder as a zip.
pub async fn download(item: &Item, source: VersionSource, job: &str, version: &str) -> Res<Response> {
    let s = svc()?;
    let name = item.real.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "file".into());
    match source {
        VersionSource::Backup => {
            let (job, sec, v) = backup_version(&s, item, job, version).await?;
            // a folder's zip would hold what is inside it then, also items the user may not
            // read now (checked was the folder alone): for administrators only; a user
            // restores a copy next to it, which keeps every item's own owner and permissions
            if v.dir && !item.admin {
                return Err(Error::new(StatusCode::FORBIDDEN, error_codes::FORBIDDEN, "a folder's version is restored as a copy, not downloaded".into()));
            }
            let scope = scope_of(&s, &job.name).await;
            let real = real_text(item)?;
            let file = if v.dir { format!("{name}.zip") } else { name };
            super::files::stream_in(&s, &job, &sec, Some(scope), v.snapshot, vec![real], v.dir, &file).await
        }
        VersionSource::Snapshot => {
            let (p, n, real) = (s.prot.clone(), version.to_string(), item.real.clone());
            let f = tokio::task::spawn_blocking(move || crate::snapshots::open_in_snapshot(&p, &n, &real)).await.map_err(Error::internal)??;
            let size = f.metadata().map_err(Error::internal)?.len();
            let stream = tokio_util::io::ReaderStream::with_capacity(tokio::fs::File::from_std(f), 1 << 20);
            let mut r = Response::new(Body::from_stream(stream));
            let h = r.headers_mut();
            h.insert(header::CONTENT_TYPE, HeaderValue::from_static("application/octet-stream"));
            h.insert(header::CONTENT_LENGTH, HeaderValue::from(size));
            if let Ok(v) = HeaderValue::from_str(&content_disposition(&name)) {
                h.insert(header::CONTENT_DISPOSITION, v);
            }
            Ok(r)
        }
    }
}

/// A private folder for one diff's backup sides (removed when dropped; `dl` is emptied at
/// every rynasd start too).
struct Scratch(PathBuf);

impl Scratch {
    fn new(state_dir: &FsPath) -> std::io::Result<Self> {
        use std::os::unix::fs::DirBuilderExt;
        let dl = dl_dir(state_dir);
        std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&dl)?;
        static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let p = dl.join(format!("diff-{}-{n}", rynas_tasks::now_ms()));
        std::fs::DirBuilder::new().mode(0o700).create(&p)?;
        Ok(Scratch(p))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Reads at most [`DIFF_MAX_BYTES`] + 1 bytes (one more says "too large").
fn read_capped(f: std::fs::File) -> std::io::Result<Vec<u8>> {
    use std::io::Read;
    let mut v = Vec::new();
    f.take(DIFF_MAX_BYTES + 1).read_to_end(&mut v)?;
    Ok(v)
}

/// One side of a diff: its size and, when not larger than the cap, its bytes.
async fn side(s: &Arc<ResticSvc>, item: &Item, r: &VersionRef) -> Res<(u64, Option<Vec<u8>>)> {
    match r {
        VersionRef::Current => {
            let real = item.real.clone();
            tokio::task::spawn_blocking(move || -> Res<(u64, Option<Vec<u8>>)> {
                let f = super::restore_test::open_file(&real).map_err(|e| not_found(format!("the item now ({e})")))?;
                let size = f.metadata().map_err(Error::internal)?.len();
                if size > DIFF_MAX_BYTES {
                    return Ok((size, None));
                }
                Ok((size, Some(read_capped(f).map_err(Error::internal)?)))
            })
            .await
            .map_err(Error::internal)?
        }
        VersionRef::Snapshot { name } => {
            let (p, n, real) = (s.prot.clone(), name.clone(), item.real.clone());
            tokio::task::spawn_blocking(move || -> Res<(u64, Option<Vec<u8>>)> {
                let f = crate::snapshots::open_in_snapshot(&p, &n, &real)?;
                let size = f.metadata().map_err(Error::internal)?.len();
                if size > DIFF_MAX_BYTES {
                    return Ok((size, None));
                }
                Ok((size, Some(read_capped(f).map_err(Error::internal)?)))
            })
            .await
            .map_err(Error::internal)?
        }
        VersionRef::Backup { job, version } => {
            let (job, sec, v) = backup_version(s, item, job, version).await?;
            if v.dir {
                return Err(invalid("a folder has no text to compare"));
            }
            if v.size > DIFF_MAX_BYTES {
                return Ok((v.size, None));
            }
            let scratch = {
                let sd = s.prot.state_dir.clone();
                tokio::task::spawn_blocking(move || Scratch::new(&sd)).await.map_err(Error::internal)?.map_err(Error::internal)?
            };
            let out = scratch.0.join("side");
            let scope = scope_of(s, &job.name).await;
            let dump = WorkerOp::Dump {
                snapshot: v.snapshot.clone(),
                path: real_text(item)?,
                out: out.display().to_string(),
                max_bytes: DIFF_MAX_BYTES,
                scope: Some(scope),
            };
            read_op_in(s, &job, &sec, dump).await?;
            let bytes = tokio::task::spawn_blocking(move || {
                let r = std::fs::File::open(&out).and_then(read_capped);
                drop(scratch);
                r
            })
            .await
            .map_err(Error::internal)?
            .map_err(Error::internal)?;
            Ok((v.size, Some(bytes)))
        }
    }
}

fn sha256_hex(b: &[u8]) -> String {
    sha2::Sha256::digest(b).iter().map(|x| format!("{x:02x}")).collect()
}

/// The comparison of two sides already read (pure: the caps, binary, the unified diff).
pub(crate) fn compare_sides(a: (u64, Option<Vec<u8>>), b: (u64, Option<Vec<u8>>), a_label: &str, b_label: &str) -> FileDiff {
    let mut d = FileDiff { a: DiffSide { size: a.0, sha256: None }, b: DiffSide { size: b.0, sha256: None }, ..Default::default() };
    let (Some(xa), Some(xb)) = (a.1, b.1) else {
        d.too_large = true;
        return d;
    };
    if xa.len() as u64 > DIFF_MAX_BYTES || xb.len() as u64 > DIFF_MAX_BYTES {
        d.too_large = true;
        return d;
    }
    d.a.sha256 = Some(sha256_hex(&xa));
    d.b.sha256 = Some(sha256_hex(&xb));
    d.same = xa == xb;
    if d.same {
        return d;
    }
    if !rynas_backup::textdiff::is_text(&xa) || !rynas_backup::textdiff::is_text(&xb) {
        d.binary = true;
        return d;
    }
    let (ta, tb) = (String::from_utf8_lossy(&xa), String::from_utf8_lossy(&xb));
    let u = rynas_backup::textdiff::unified(&ta, &tb, a_label, b_label, 3, rynas_backup::textdiff::MAX_D);
    d.approximate = u.approximate;
    d.unified = Some(u.text);
    d
}

/// `GET /v1/files/versions/diff?path=&a=&b=`.
pub async fn diff(item: &Item, a: VersionRef, b: VersionRef) -> Res<FileDiff> {
    if item.dir {
        return Err(invalid("a folder has no text to compare"));
    }
    let s = svc()?;
    let sa = side(&s, item, &a).await?;
    let sb = side(&s, item, &b).await?;
    Ok(compare_sides(sa, sb, &a.text(), &b.text()))
}

/// `POST /v1/files/versions/restore` (the caller checked the user's write access): the task
/// id. Next to the item: a copy named after the version's date; over it: confirmed.
pub async fn restore(item: &Item, req: &VersionRestoreRequest) -> Res<String> {
    let overwrite = req.mode == VersionRestoreMode::Overwrite;
    if overwrite && !req.confirm {
        return Err(conflict(error_codes::CONFIRMATION_REQUIRED, "restoring over the item replaces it: confirm"));
    }
    let s = svc()?;
    let parent = item.real.parent().ok_or_else(|| invalid("not a file or folder"))?.to_path_buf();
    match req.source {
        VersionSource::Backup => {
            let (job, sec, v) = backup_version(&s, item, &req.job, &req.version).await?;
            let scope = scope_of(&s, &job.name).await;
            let real = real_text(item)?;
            let date = jiff::Timestamp::from_millisecond(v.time_ms as i64)
                .map(|t| t.to_zoned(rynas_power::system_tz()).date().to_string())
                .map_err(Error::internal)?;
            let rr = RestoreRequest {
                snapshot: v.snapshot,
                paths: vec![real],
                target: if overwrite { RestoreTarget::Original } else { RestoreTarget::Folder { path: parent.display().to_string() } },
                conflict: if overwrite { RestoreConflict::Overwrite } else { RestoreConflict::KeepBoth },
                keep_paths: false,
            };
            let from = super::FromFiles { label: date, share_root: item.share_root.display().to_string() };
            restore_in(&s, &item.user, job, sec, Some(scope), RestoreQuery { confirm: overwrite }, rr, Some(from))
        }
        VersionSource::Snapshot => {
            let mode = if overwrite { rynas_api_types::snapshots::RestoreMode::Replace } else { rynas_api_types::snapshots::RestoreMode::Copy };
            // the copy is named after the snapshot's time
            let label_s = rynas_btrfs::name::split_snapshot_name(&req.version)
                .and_then(|(_, ts)| rynas_btrfs::name::parse_timestamp(ts))
                .map(|t| t.epoch_ms() / 1000)
                .unwrap_or_else(|| (rynas_tasks::now_ms() / 1000) as i64);
            crate::snapshots::restore_for_files(&s.prot, &item.user, &req.version, &item.real, mode, label_s)
        }
    }
}

/// `GET /v1/files/versions/task?id=`: a restore the user started (no one else's).
pub fn task(ops: &crate::ops::Ops, user: &str, id: &str) -> Res<TaskInfo> {
    ops.tasks
        .get(id)
        .filter(|t| t.user == user && (t.kind == "backup.restore" || t.kind == "snapshot.restore"))
        .ok_or_else(|| not_found("task"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn version(fp_size: u64) -> FileVersion {
        FileVersion {
            source: VersionSource::Backup,
            job: "docs".into(),
            version: "ab".into(),
            time_ms: 0,
            dir: false,
            size: fp_size,
            mtime_ms: Some(5_000),
            changed: false,
            same_as_current: false,
        }
    }

    #[test]
    fn changed_against_the_next_older_version() {
        let mut list = vec![version(3), version(3), version(1)];
        let fps = vec!["b".to_string(), "b".into(), "a".into()];
        mark_changed(&mut list, &fps);
        assert_eq!(list.iter().map(|v| v.changed).collect::<Vec<_>>(), vec![false, true, true]);
        let item = Item { vpath: "/docs/a".into(), real: "/volume1/docs/a".into(), share_root: "/volume1/docs".into(), dir: false, size: 3, mtime_s: 5, admin: false, user: "anna".into() };
        assert!(same_as_current(&item, false, 3, Some(5_999)));
        assert!(!same_as_current(&item, false, 3, Some(6_000)));
        assert!(!same_as_current(&item, false, 4, Some(5_000)));
    }

    #[test]
    fn diffs_keep_to_their_caps() {
        let small = |s: &str| (s.len() as u64, Some(s.as_bytes().to_vec()));
        // two texts: a unified diff with hashes
        let d = compare_sides(small("a\nb\n"), small("a\nc\n"), "old", "new");
        assert!(!d.same && !d.binary && !d.too_large);
        assert!(d.unified.as_deref().unwrap().contains("-b\n+c\n"));
        assert_eq!(d.a.sha256.as_deref().map(str::len), Some(64));
        // equal: no diff
        let d = compare_sides(small("x"), small("x"), "a", "b");
        assert!(d.same && d.unified.is_none());
        // binary: only "they differ" with sizes and hashes
        let d = compare_sides((3, Some(vec![0, 1, 2])), (3, Some(vec![0, 1, 3])), "a", "b");
        assert!(d.binary && !d.same && d.unified.is_none() && d.b.sha256.is_some());
        // a side over the cap: sizes only, nothing read
        let big = DIFF_MAX_BYTES + 1;
        let d = compare_sides((big, None), small("x"), "a", "b");
        assert!(d.too_large && d.a.size == big && d.a.sha256.is_none() && d.unified.is_none());
        // a side read past the cap (it grew meanwhile): too large as well
        let d = compare_sides((1, Some(vec![b'a'; (DIFF_MAX_BYTES + 1) as usize])), small("x"), "a", "b");
        assert!(d.too_large);
    }


    #[test]
    fn replacing_with_a_version_is_confirmed() {
        use futures_util::FutureExt;
        let item = Item { vpath: "/docs/a".into(), real: "/volume1/docs/a".into(), share_root: "/volume1/docs".into(), dir: false, size: 3, mtime_s: 5, admin: false, user: "anna".into() };
        let req = VersionRestoreRequest {
            path: "/docs/a".into(),
            source: VersionSource::Backup,
            job: "docs".into(),
            version: "abcdef01".into(),
            mode: VersionRestoreMode::Overwrite,
            confirm: false,
        };
        // refused before anything is looked up
        let e = restore(&item, &req).now_or_never().expect("answers at once").unwrap_err();
        assert_eq!(e.code(), error_codes::CONFIRMATION_REQUIRED);
        let snap = VersionRestoreRequest { source: VersionSource::Snapshot, version: "docs.2026-12-01_0300".into(), ..req };
        assert_eq!(restore(&item, &snap).now_or_never().expect("answers at once").unwrap_err().code(), error_codes::CONFIRMATION_REQUIRED);
    }
}
