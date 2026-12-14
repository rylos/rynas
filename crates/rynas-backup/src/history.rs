//! B1 per-run statistics (package C — docs/backup/b1-work-packages.md): each job's run
//! history `<state>/backup/<job>.runs.json` (root, 0600, newest first, at most
//! [`RUN_HISTORY_MAX`]), read by the runs list and by the alerts' baseline, the run's
//! numbers from the versions it wrote, and `<state>/backup/<job>.sources.json`: the latest
//! version of each source with its total files, the previous version of the next run.

use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use rynas_api_types::backup::{RUN_HISTORY_MAX, RunStats, SnapshotEntry};

use crate::status::dir;
use crate::valid_job_name;

fn path(state_dir: &Path, job: &str) -> Option<PathBuf> {
    valid_job_name(job).then(|| dir(state_dir).join(format!("{job}.runs.json")))
}

/// The runs of `job`, newest first (empty when there are none).
pub fn read(state_dir: &Path, job: &str) -> Vec<RunStats> {
    path(state_dir, job)
        .and_then(|p| std::fs::read(p).ok())
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

/// Adds a run in front, keeping at most [`RUN_HISTORY_MAX`].
pub fn push(state_dir: &Path, job: &str, run: RunStats) -> std::io::Result<()> {
    let p = path(state_dir, job).ok_or_else(|| std::io::Error::other("invalid job name"))?;
    let mut runs = read(state_dir, job);
    runs.insert(0, run);
    runs.truncate(RUN_HISTORY_MAX);
    write_atomic(&p, &serde_json::to_vec(&runs).map_err(std::io::Error::other)?)
}

/// Forgets a removed job's history and its latest version per source.
pub fn remove(state_dir: &Path, job: &str) {
    for p in [path(state_dir, job), sources_path(state_dir, job)].into_iter().flatten() {
        let _ = std::fs::remove_file(p);
    }
}

/// A run's numbers from rustic's summary of the versions it wrote (one per source) and
/// each one's previous version of the same source ([`latest_per_source`] before the run):
/// files removed = previous total − changed − unmodified, summed per source (rustic's
/// summary has no removed count; 0 for a source without a known previous version).
pub fn stats_of(started_ms: u64, ended_ms: u64, written: &[SnapshotEntry], previous: &[SnapshotEntry]) -> RunStats {
    let sum = |f: fn(&SnapshotEntry) -> u64| written.iter().map(f).sum::<u64>();
    let removed = |w: &SnapshotEntry| -> u64 {
        let (Some(s), Some(prev)) = (
            w.summary.as_ref(),
            previous.iter().find(|p| p.paths == w.paths && p.id != w.id).and_then(|p| p.files),
        ) else {
            return 0;
        };
        prev.saturating_sub(s.files_changed + s.files_unmodified)
    };
    RunStats {
        started_ms,
        ended_ms,
        ok: true,
        attempt: 1,
        snapshots: written.iter().map(|s| s.id.clone()).collect(),
        files_new: sum(|s| s.summary.map_or(0, |x| x.files_new)),
        files_changed: sum(|s| s.summary.map_or(0, |x| x.files_changed)),
        files_removed: written.iter().map(removed).sum(),
        files_total: sum(|s| s.summary.map(|x| x.total_files).or(s.files).unwrap_or(0)),
        bytes_added: sum(|s| s.summary.map(|x| x.data_added_bytes).or(s.added_bytes).unwrap_or(0)),
        bytes_added_packed: sum(|s| s.summary.map_or(0, |x| x.data_added_packed_bytes)),
        bytes_total: sum(|s| s.summary.map(|x| x.total_bytes).or(s.bytes).unwrap_or(0)),
        ..Default::default()
    }
}

fn sources_path(state_dir: &Path, job: &str) -> Option<PathBuf> {
    valid_job_name(job).then(|| dir(state_dir).join(format!("{job}.sources.json")))
}

/// The latest version this NAS wrote of each source of `job` (id, paths, time and total
/// files only): the previous versions of the next run, for its files removed.
pub fn latest_per_source(state_dir: &Path, job: &str) -> Vec<SnapshotEntry> {
    sources_path(state_dir, job)
        .and_then(|p| std::fs::read(p).ok())
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

/// Records the versions a run wrote as the latest of their sources.
pub fn remember_latest(state_dir: &Path, job: &str, written: &[SnapshotEntry]) -> std::io::Result<()> {
    let p = sources_path(state_dir, job).ok_or_else(|| std::io::Error::other("invalid job name"))?;
    let mut list = latest_per_source(state_dir, job);
    for w in written {
        list.retain(|s| s.paths != w.paths);
        list.push(SnapshotEntry {
            id: w.id.clone(),
            time_ms: w.time_ms,
            paths: w.paths.clone(),
            files: w.summary.map(|x| x.total_files).or(w.files),
            ..Default::default()
        });
    }
    write_atomic(&p, &serde_json::to_vec(&list).map_err(std::io::Error::other)?)
}

/// Written to a temporary file (root, 0600), synced, renamed over `p`.
fn write_atomic(p: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(d) = p.parent() {
        std::fs::create_dir_all(d)?;
    }
    let tmp = p.with_extension("json.tmp");
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&tmp)?;
    f.write_all(bytes)?;
    f.sync_all()?;
    std::fs::rename(tmp, p)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn history_is_newest_first_and_capped() {
        let t = tempfile::tempdir().unwrap();
        assert!(read(t.path(), "docs").is_empty());
        for i in 0..(RUN_HISTORY_MAX as u64 + 3) {
            push(t.path(), "docs", RunStats { started_ms: i, ok: true, ..Default::default() }).unwrap();
        }
        let r = read(t.path(), "docs");
        assert_eq!(r.len(), RUN_HISTORY_MAX);
        assert_eq!(r[0].started_ms, RUN_HISTORY_MAX as u64 + 2);
        assert!(push(t.path(), "../x", RunStats::default()).is_err());
        remove(t.path(), "docs");
        assert!(read(t.path(), "docs").is_empty());
        let s = stats_of(1, 2, &[SnapshotEntry { id: "a".into(), added_bytes: Some(5), ..Default::default() }], &[]);
        assert_eq!((s.bytes_added, s.snapshots.len()), (5, 1));
    }

    /// Files removed per source from the previous version's total, summed over sources;
    /// the latest version per source remembered for the next run and removed with the job.
    #[test]
    fn removed_files_from_the_previous_version() {
        use rynas_api_types::backup::SnapshotSummary;
        let t = tempfile::tempdir().unwrap();
        let snap = |id: &str, path: &str, new: u64, changed: u64, unmodified: u64| SnapshotEntry {
            id: id.into(),
            paths: vec![path.into()],
            summary: Some(SnapshotSummary {
                files_new: new,
                files_changed: changed,
                files_unmodified: unmodified,
                total_files: new + changed + unmodified,
                data_added_bytes: 100,
                data_added_packed_bytes: 40,
                total_bytes: 1000,
                ..Default::default()
            }),
            ..Default::default()
        };
        // first run: no previous version, nothing removed
        let first = [snap("a1", "/v/a", 10, 0, 0), snap("b1", "/v/b", 4, 0, 0)];
        let s = stats_of(1, 2, &first, &latest_per_source(t.path(), "docs"));
        assert_eq!((s.files_new, s.files_removed, s.files_total), (14, 0, 14));
        remember_latest(t.path(), "docs", &first).unwrap();
        // a: 10 → 2 new, 3 changed, 5 unmodified (2 removed); b: 4 → 1 changed (3 removed)
        let second = [snap("a2", "/v/a", 2, 3, 5), snap("b2", "/v/b", 0, 1, 0)];
        let prev = latest_per_source(t.path(), "docs");
        assert_eq!(prev.len(), 2);
        let s = stats_of(1, 2, &second, &prev);
        assert_eq!((s.files_new, s.files_changed, s.files_removed, s.files_total), (2, 4, 5, 11));
        assert_eq!((s.bytes_added, s.bytes_added_packed, s.bytes_total), (200, 80, 2000));
        remember_latest(t.path(), "docs", &second[..1]).unwrap();
        let prev = latest_per_source(t.path(), "docs");
        assert_eq!(prev.iter().map(|p| (p.id.as_str(), p.files)).collect::<Vec<_>>(), [("b1", Some(4)), ("a2", Some(10))]);
        remove(t.path(), "docs");
        assert!(latest_per_source(t.path(), "docs").is_empty());
    }
}
