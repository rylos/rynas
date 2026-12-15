//! B6 (part 3): the monthly restore test of a NAS job (docs/backup/plan.md "B6 (part 3) API").
//!
//! A sample of the job's files (worker `sample`: random regular files of the latest version
//! of each folder source, never below `#snapshot`, `#recycle` or `@eaDir`, within the size
//! budget) is restored by the worker into a private folder of rynasd (`<state>/backup/dl/`,
//! mode 0700, emptied at every rynasd start) and compared byte for byte with the source:
//!
//! - right after a regular run ([`after_run`], once [`restore_test_due`] says so: at most
//!   once per 30 days), inside the run itself: under its scheduler gate lease and volume
//!   claims, while the destination and the sources are awake anyway, and against the very
//!   read-only btrfs snapshot the version was read from (still there: the run deletes it
//!   after the test);
//! - with "Test now" ([`test_now`], task `backup.restore-test`): the run's snapshot is gone,
//!   so a file is compared with the live one only when its size and modification time are
//!   still those of the version; otherwise it is skipped (counted, listed).
//!
//! The result goes into the job's status ([`BackupStatus::restore_test`]); a file whose bytes
//! differ (or that did not restore) raises the notification `backup.restore_test_failed`
//! with the paths.

use std::collections::BTreeMap;
use std::io::Read;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path as FsPath, PathBuf};
use std::sync::Arc;

use axum::extract::{Path, State};
use axum::http::HeaderMap;
use axum::response::Response;
use rynas_api_types::backup::{
    APP_ROOT, BackupJob, RESTORE_TEST_LISTED, RepoSpec, RestoreTestResult, SampledFile, SnapshotEntry, WorkerEvent, WorkerOp,
    WorkerSource, restore_test_due,
};
use rynas_backup::{repo_spec, status};
use rynas_notify::event::{code, field, oneshot};
use rynas_notify::{NewEvent, NotifyCategory, NotifySeverity};
use rynas_tasks::TaskCtx;

use super::{ResticSvc, RsState, applied_job, audit, check_name, dl_dir, op, scope_of, short, source_paths, spawn_locked, started, svc};
use crate::ops::{Res, user};

/// What a version's path is compared with: the folder it was read from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Base {
    /// The run's read-only snapshot of the source (its path): compared whatever changed since.
    Snapshot(PathBuf),
    /// The live folder: compared only when the file still has the version's size and time.
    Live,
}

/// The folder sources of a run or a job: their path in the versions → what to compare with.
/// The configuration export, the apps' dumps and a removable drive are never sampled.
#[derive(Debug, Clone, Default)]
pub(crate) struct Sources(pub(crate) BTreeMap<String, Base>);

impl Sources {
    /// From a run's worker sources: read from one of `snapshots` (the run's temporary ones),
    /// or live when read where it lies.
    pub(crate) fn of_run(sources: &[WorkerSource], snapshots: &[PathBuf]) -> Self {
        let mut m = BTreeMap::new();
        for s in sources {
            if s.as_path == "/rynas-config" || s.as_path.starts_with(APP_ROOT) {
                continue;
            }
            let read = PathBuf::from(&s.read);
            if snapshots.contains(&read) {
                m.insert(s.as_path.clone(), Base::Snapshot(read));
            } else if s.read == s.as_path {
                m.insert(s.as_path.clone(), Base::Live);
            }
        }
        Sources(m)
    }

    /// The source a version path lies in (the longest that covers it) and the file to compare
    /// with.
    pub(crate) fn source_of(&self, path: &str) -> Option<(PathBuf, &Base)> {
        self.0
            .iter()
            .filter(|(src, _)| path.strip_prefix(src.as_str()).is_some_and(|r| r.starts_with('/')))
            .max_by_key(|(src, _)| src.len())
            .map(|(src, base)| match base {
                Base::Snapshot(read) => (read.join(path[src.len()..].trim_start_matches('/')), base),
                Base::Live => (PathBuf::from(path), base),
            })
    }
}

/// How one sampled file compared.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Outcome {
    Equal,
    Differs(String),
    Skipped(String),
}

/// Opens a regular file without following a link at its last name.
pub(crate) fn open_file(p: &FsPath) -> std::io::Result<std::fs::File> {
    let f = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NOCTTY | libc::O_NONBLOCK).open(p)?;
    if !f.metadata()?.is_file() {
        return Err(std::io::Error::other("not a regular file"));
    }
    Ok(f)
}

/// Whether two readers give the same bytes (read 1 MiB at a time, never whole).
fn same_bytes(mut a: impl Read, mut b: impl Read) -> std::io::Result<bool> {
    let (mut ba, mut bb) = (vec![0u8; 1 << 20], vec![0u8; 1 << 20]);
    loop {
        let na = read_full(&mut a, &mut ba)?;
        let nb = read_full(&mut b, &mut bb)?;
        if na != nb || ba[..na] != bb[..nb] {
            return Ok(false);
        }
        if na == 0 {
            return Ok(true);
        }
    }
}

fn read_full(r: &mut impl Read, buf: &mut [u8]) -> std::io::Result<usize> {
    let mut n = 0;
    while n < buf.len() {
        match r.read(&mut buf[n..]) {
            Ok(0) => break,
            Ok(k) => n += k,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(n)
}

/// The file's modification time in ms (as the versions keep it).
fn mtime_ms(m: &std::fs::Metadata) -> u64 {
    (m.mtime().max(0) as u64) * 1000 + (m.mtime_nsec().max(0) as u64) / 1_000_000
}

/// Compares the restored copy of `f` (below `restored_root`, at its version path) with its
/// source.
pub(crate) fn compare(restored_root: &FsPath, f: &SampledFile, sources: &Sources) -> Outcome {
    let Some((src, base)) = sources.source_of(&f.path) else {
        return Outcome::Skipped("not in a folder source of the job".into());
    };
    let restored = restored_root.join(f.path.trim_start_matches('/'));
    let copy = match open_file(&restored) {
        Ok(c) => c,
        Err(e) => return Outcome::Differs(format!("not restored: {e}")),
    };
    match copy.metadata() {
        Ok(m) if m.len() == f.size => {}
        Ok(m) => return Outcome::Differs(format!("restored with {} bytes instead of {}", m.len(), f.size)),
        Err(e) => return Outcome::Differs(format!("not restored: {e}")),
    }
    let source = match open_file(&src) {
        Ok(s) => s,
        Err(e) if matches!(base, Base::Live) => return Outcome::Skipped(format!("gone or not readable now ({e})")),
        Err(e) => return Outcome::Differs(format!("the snapshot's copy cannot be read: {e}")),
    };
    let meta = match source.metadata() {
        Ok(m) => m,
        Err(e) => return Outcome::Skipped(e.to_string()),
    };
    if matches!(base, Base::Live) && (meta.len() != f.size || f.mtime_ms.is_some_and(|t| t != mtime_ms(&meta))) {
        return Outcome::Skipped("changed since the version was made".into());
    }
    if meta.len() != f.size {
        return Outcome::Differs(format!("{} bytes in the source, {} in the version", meta.len(), f.size));
    }
    match same_bytes(copy, source) {
        Ok(true) => Outcome::Equal,
        Ok(false) => Outcome::Differs("the restored bytes differ from the source".into()),
        Err(e) => Outcome::Differs(format!("read error: {e}")),
    }
}

/// Adds one comparison to the result.
pub(crate) fn count(r: &mut RestoreTestResult, f: &SampledFile, o: Outcome) {
    match o {
        Outcome::Equal => {
            r.checked += 1;
            r.bytes += f.size;
        }
        Outcome::Differs(why) => {
            r.checked += 1;
            r.mismatched += 1;
            if r.mismatches.len() < RESTORE_TEST_LISTED {
                r.mismatches.push(format!("{}: {why}", f.path));
            }
        }
        Outcome::Skipped(why) => {
            r.skipped += 1;
            if r.skipped_paths.len() < RESTORE_TEST_LISTED {
                r.skipped_paths.push(format!("{}: {why}", f.path));
            }
        }
    }
}

/// rynasd's private folder of one restore test (removed when dropped; the whole `dl` folder
/// goes at every rynasd start too).
struct Private(PathBuf);

impl Private {
    fn new(state_dir: &FsPath, job: &str) -> std::io::Result<Self> {
        let dl = dl_dir(state_dir);
        std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&dl)?;
        // the worker's restore checks this name and mode (its staging folders)
        let p = dl.join(format!(".rynas-restore-test-{job}-{}", rynas_tasks::now_ms()));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::DirBuilder::new().mode(0o700).create(&p)?;
        Ok(Private(p))
    }
}

impl Drop for Private {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// The versions to sample when none were just written: the latest of each folder source.
fn latest_per_source(list: &[SnapshotEntry], sources: &Sources) -> Vec<String> {
    let mut out = Vec::new();
    for src in sources.0.keys() {
        // newest first
        if let Some(s) = list.iter().find(|s| s.paths.iter().any(|p| p == src)) {
            out.push(s.id.clone());
        }
    }
    out
}

/// Runs one test: sample, restore, compare. `versions` empty: the latest of each source.
async fn run(
    s: &Arc<ResticSvc>,
    job: &BackupJob,
    spec: &RepoSpec,
    sources: &Sources,
    versions: Vec<String>,
    manual: bool,
    ctx: &TaskCtx,
) -> RestoreTestResult {
    let mut r = RestoreTestResult { manual, against_snapshot: sources.0.values().any(|b| matches!(b, Base::Snapshot(_))), ..Default::default() };
    if let Err(e) = run_in(s, job, spec, sources, versions, ctx, &mut r).await {
        ctx.log(&format!("warning: restore test: {e}"));
        r.error = Some(e);
    }
    r.ms = rynas_tasks::now_ms();
    r
}

async fn run_in(
    s: &Arc<ResticSvc>,
    job: &BackupJob,
    spec: &RepoSpec,
    sources: &Sources,
    versions: Vec<String>,
    ctx: &TaskCtx,
    r: &mut RestoreTestResult,
) -> Result<(), String> {
    if sources.0.is_empty() {
        return Err("the job has no folder to test (only the configuration, apps or a removable drive)".into());
    }
    let scope = scope_of(s, &job.name).await;
    let versions = if versions.is_empty() {
        let WorkerEvent::Snapshots { list } = op(s, job, spec, WorkerOp::Snapshots { scope: Some(scope.clone()) }, ctx).await? else {
            return Err("unexpected answer".into());
        };
        latest_per_source(&list, sources)
    } else {
        versions
    };
    if versions.is_empty() {
        return Err("no version of the job's folders yet".into());
    }
    r.versions = versions.clone();
    let t = job.restore_test;
    ctx.log(&format!(
        "restore test: sampling up to {} files ({} MiB) of version(s) {}",
        t.files,
        t.max_mib,
        versions.iter().map(|v| short(v)).collect::<Vec<_>>().join(", ")
    ));
    let sample = WorkerOp::Sample { snapshots: versions, n: t.files, max_bytes: u64::from(t.max_mib) << 20, scope: Some(scope.clone()) };
    let WorkerEvent::Sampled { files } = op(s, job, spec, sample, ctx).await? else {
        return Err("unexpected answer".into());
    };
    if files.is_empty() {
        ctx.log("restore test: no file to sample (the folders are empty or every file is larger than the budget)");
        return Ok(());
    }
    let private = {
        let (sd, j) = (s.prot.state_dir.clone(), job.name.clone());
        tokio::task::spawn_blocking(move || Private::new(&sd, &j)).await.map_err(|e| e.to_string())?.map_err(|e| format!("private folder: {e}"))?
    };
    let mut by_version: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for f in &files {
        by_version.entry(f.snapshot.clone()).or_default().push(f.path.clone());
    }
    for (version, paths) in by_version {
        ctx.log(&format!("restore test: restoring {} file(s) of version {}", paths.len(), short(&version)));
        let restore = WorkerOp::Restore { snapshot: version, paths, target: Some(private.0.display().to_string()), scope: Some(scope.clone()) };
        op(s, job, spec, restore, ctx).await?;
    }
    let (root, sources2) = (private.0.clone(), sources.clone());
    let outcomes = tokio::task::spawn_blocking(move || files.into_iter().map(|f| {
        let o = compare(&root, &f, &sources2);
        (f, o)
    }).collect::<Vec<_>>())
    .await
    .map_err(|e| e.to_string())?;
    drop(private);
    for (f, o) in outcomes {
        count(r, &f, o);
    }
    ctx.log(&format!(
        "restore test: {} file(s) compared, {} differ, {} skipped ({} restored)",
        r.checked,
        r.mismatched,
        r.skipped,
        rynas_api_types::units::human_bytes(r.bytes)
    ));
    for m in &r.mismatches {
        ctx.log(&format!("error: restore test: {m}"));
    }
    Ok(())
}

/// Stores the result in the job's status and raises the alert of a mismatch.
fn record(s: &ResticSvc, job: &str, r: &RestoreTestResult) {
    let mut st = status::read(&s.prot.state_dir, job);
    st.restore_test = Some(r.clone());
    if let Err(e) = status::write(&s.prot.state_dir, job, &st) {
        tracing::warn!("backup {job}: restore test result not stored: {e}");
    }
    if r.mismatched > 0 {
        tracing::warn!(target: "rynas::audit", "backup {job}: restore test found {} file(s) that differ", r.mismatched);
        s.prot.notifier.emit(failed_event(job, r));
    }
}

/// The notification of a restore test that found files restored with other bytes.
pub(crate) fn failed_event(job: &str, r: &RestoreTestResult) -> NewEvent {
    let mut ev = oneshot(
        NotifyCategory::Backup,
        NotifySeverity::Error,
        "backup",
        format!("backup:job:{job}:restore_test"),
        format!("Backup job {job}: the restore test found files that differ"),
    );
    let paths: Vec<&str> = r.mismatches.iter().take(10).map(|m| m.split_once(": ").map_or(m.as_str(), |(p, _)| p)).collect();
    ev.body = format!(
        "{} of {} restored file(s) do not match the source. Check the repository (Backup, Check) and the disk of the destination.\n{}",
        r.mismatched,
        r.checked,
        paths.join("\n")
    );
    let n = r.mismatched.to_string();
    field(field(field(code(ev, "backup.restore_test_failed"), "name", job), "count", &n), "paths", paths.join(", "))
}

/// After a regular run that succeeded: the test, when due ([`restore_test_due`]), against
/// the run's own snapshots (`snapshots`, deleted by the run afterwards) and the versions it
/// wrote. A failed test never fails the run.
pub(super) async fn after_run(
    s: &Arc<ResticSvc>,
    job: &BackupJob,
    spec: &RepoSpec,
    sources: &[WorkerSource],
    snapshots: &[PathBuf],
    written: &[SnapshotEntry],
    ctx: &TaskCtx,
) {
    let last = status::read(&s.prot.state_dir, &job.name).restore_test;
    if !restore_test_due(&job.restore_test, last.as_ref(), rynas_tasks::now_ms()) {
        return;
    }
    let sources = Sources::of_run(sources, snapshots);
    let versions: Vec<String> = written
        .iter()
        .filter(|w| w.paths.iter().any(|p| sources.0.contains_key(p)))
        .map(|w| w.id.clone())
        .collect();
    if sources.0.is_empty() || versions.is_empty() {
        return;
    }
    let r = run(s, job, spec, &sources, versions, false, ctx).await;
    record(s, &job.name, &r);
}

/// `POST /api/v1/backup/restic/jobs/{name}/restore-test` → 202, task `backup.restore-test`.
pub(super) async fn test_now(State(st): State<RsState>, h: HeaderMap, Path(name): Path<String>) -> Res<Response> {
    let (s, owner) = (svc(&st)?, user(&h)?);
    check_name(&name)?;
    let (job, sec) = applied_job(&s, &name)?;
    let s2 = s.clone();
    let id = spawn_locked(&s, "backup.restore-test", &owner, &job.clone(), move |ctx| async move {
        let spec = repo_spec(&job.destination, &sec, job.bandwidth_kib);
        let sources = Sources(
            source_paths(&s2, &job)?
                .into_iter()
                .filter(|(_, special)| special.is_none())
                .map(|(p, _)| (p, Base::Live))
                .collect(),
        );
        let r = run(&s2, &job, &spec, &sources, Vec::new(), true, &ctx).await;
        record(&s2, &job.name, &r);
        ctx.progress(100);
        match (&r.error, r.mismatched) {
            (Some(e), _) => Err(e.clone()),
            (None, 0) => Ok(()),
            (None, n) => Err(format!("{n} file(s) restored with other bytes than the source")),
        }
    })?;
    audit(&owner, &format!("restore test of {name} started"));
    Ok(started(id))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sampled(path: &str, size: u64, mtime_ms: Option<u64>) -> SampledFile {
        SampledFile { snapshot: "ab".into(), path: path.into(), size, mtime_ms }
    }

    fn mtime_of(p: &FsPath) -> u64 {
        mtime_ms(&std::fs::metadata(p).unwrap())
    }

    /// A source folder (`live`, standing for `/volume1/docs`), its snapshot, and the restore
    /// folder with the same file restored.
    fn setup(t: &FsPath) -> (PathBuf, PathBuf, PathBuf) {
        let live = t.join("volume1/docs");
        let snap = t.join("snap");
        let restored = t.join("restored");
        for d in [&live, &snap] {
            std::fs::create_dir_all(d.join("sub")).unwrap();
            std::fs::write(d.join("sub/a.txt"), "hello").unwrap();
        }
        let r = restored.join(live.strip_prefix("/").unwrap()).join("sub");
        std::fs::create_dir_all(&r).unwrap();
        std::fs::write(r.join("a.txt"), "hello").unwrap();
        (live, snap, restored)
    }

    #[test]
    fn equal_files_pass_against_the_snapshot_and_the_live_file() {
        let t = tempfile::tempdir().unwrap();
        let (live, snap, restored) = setup(t.path());
        let path = format!("{}/sub/a.txt", live.display());
        let f = sampled(&path, 5, Some(mtime_of(&live.join("sub/a.txt"))));
        let from_snapshot = Sources([(live.display().to_string(), Base::Snapshot(snap.clone()))].into());
        assert_eq!(compare(&restored, &f, &from_snapshot), Outcome::Equal);
        let from_live = Sources([(live.display().to_string(), Base::Live)].into());
        assert_eq!(compare(&restored, &f, &from_live), Outcome::Equal);
        let mut r = RestoreTestResult::default();
        count(&mut r, &f, Outcome::Equal);
        assert!(r.passed() && r.checked == 1 && r.bytes == 5);
    }

    #[test]
    fn a_restored_file_with_other_bytes_is_a_mismatch() {
        let t = tempfile::tempdir().unwrap();
        let (live, snap, restored) = setup(t.path());
        let path = format!("{}/sub/a.txt", live.display());
        // the repository gave back other bytes of the same length
        std::fs::write(restored.join(path.trim_start_matches('/')), "hellO").unwrap();
        let f = sampled(&path, 5, None);
        let sources = Sources([(live.display().to_string(), Base::Snapshot(snap))].into());
        let o = compare(&restored, &f, &sources);
        assert!(matches!(o, Outcome::Differs(_)), "{o:?}");
        // not restored at all
        let missing = sampled(&format!("{}/sub/none.txt", live.display()), 5, None);
        assert!(matches!(compare(&restored, &missing, &sources), Outcome::Differs(w) if w.starts_with("not restored")));
        let mut r = RestoreTestResult::default();
        count(&mut r, &f, o);
        assert!(!r.passed() && r.mismatched == 1 && r.mismatches[0].starts_with(&path));
        let ev = failed_event("docs", &r);
        assert!(ev.body.contains(&path), "{}", ev.body);
    }

    #[test]
    fn a_live_file_changed_since_the_version_is_skipped() {
        let t = tempfile::tempdir().unwrap();
        let (live, snap, restored) = setup(t.path());
        let path = format!("{}/sub/a.txt", live.display());
        let before = mtime_of(&live.join("sub/a.txt"));
        // changed after the backup: other size
        std::fs::write(live.join("sub/a.txt"), "hello, changed").unwrap();
        let f = sampled(&path, 5, Some(before));
        let from_live = Sources([(live.display().to_string(), Base::Live)].into());
        assert!(matches!(compare(&restored, &f, &from_live), Outcome::Skipped(_)));
        // same size, other time: skipped too (never a false mismatch)
        std::fs::write(live.join("sub/a.txt"), "HELLO").unwrap();
        let f2 = sampled(&path, 5, Some(before.saturating_sub(60_000)));
        assert!(matches!(compare(&restored, &f2, &from_live), Outcome::Skipped(_)));
        // gone
        std::fs::remove_file(live.join("sub/a.txt")).unwrap();
        assert!(matches!(compare(&restored, &f, &from_live), Outcome::Skipped(_)));
        // against the run's snapshot the change does not matter: compared
        let from_snapshot = Sources([(live.display().to_string(), Base::Snapshot(snap))].into());
        assert_eq!(compare(&restored, &f, &from_snapshot), Outcome::Equal);
        let mut r = RestoreTestResult::default();
        count(&mut r, &f, Outcome::Skipped("changed".into()));
        assert!(r.passed() && r.skipped == 1 && r.checked == 0);
    }

    #[test]
    fn run_sources_map_to_their_snapshots_and_leave_out_the_rest() {
        let snap = PathBuf::from("/volume1/.rynas-backup/docs-0");
        let ws = |read: &str, as_path: &str| WorkerSource { read: read.into(), as_path: as_path.into(), excludes: vec![], ignore_ctime: false };
        let s = Sources::of_run(
            &[
                ws(&snap.display().to_string(), "/volume1/docs"),
                ws("/volume1/photos", "/volume1/photos"),
                ws("/var/lib/rynas/backup/config-x", "/rynas-config"),
                ws("/volume1/.rynas-backup/apps-x/web", "/rynas-apps/web"),
                ws("/media/usb1", "/rynas-usb/1234/data"),
            ],
            std::slice::from_ref(&snap),
        );
        assert_eq!(s.0.len(), 2);
        let (p, b) = s.source_of("/volume1/docs/sub/a.txt").unwrap();
        assert_eq!(p, snap.join("sub/a.txt"));
        assert!(matches!(b, Base::Snapshot(_)));
        assert_eq!(s.source_of("/volume1/photos/x.jpg").unwrap().0, PathBuf::from("/volume1/photos/x.jpg"));
        assert!(s.source_of("/volume1/docs2/a").is_none());
        let list = vec![
            SnapshotEntry { id: "new".into(), paths: vec!["/volume1/docs".into()], ..Default::default() },
            SnapshotEntry { id: "old".into(), paths: vec!["/volume1/docs".into()], ..Default::default() },
            SnapshotEntry { id: "ph".into(), paths: vec!["/volume1/photos".into()], ..Default::default() },
        ];
        assert_eq!(latest_per_source(&list, &s), vec!["new".to_string(), "ph".to_string()]);
    }

    #[test]
    fn the_private_folder_goes_away() {
        let t = tempfile::tempdir().unwrap();
        let p = Private::new(t.path(), "docs").unwrap();
        let path = p.0.clone();
        assert!(path.file_name().unwrap().to_string_lossy().starts_with(".rynas-restore-"));
        assert_eq!(std::fs::metadata(&path).unwrap().mode() & 0o777, 0o700);
        std::fs::write(path.join("x"), "x").unwrap();
        drop(p);
        assert!(!path.exists());
    }
}
