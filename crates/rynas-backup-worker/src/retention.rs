//! B1 retention in the worker (package A — docs/backup/b1-work-packages.md).
//!
//! [`retain`] plans the versions in scope with the shared engine
//! ([`rynas_api_types::backup::retention::plan`]) and removes the ones it does not keep: the
//! same function the preview and the simulator use, so the preview is what is removed.
//! [`tag`] protects / labels a version with tags (restic keeps and honours them; rustic's
//! own delete protection is not written, restic would drop it on any rewrite).
//! A tag change rewrites the snapshot file (new id, `original` set as restic does) and
//! removes the old one; refused on an append-only repository (the old file would stay).
//! [`reclaim`] is the prune for a destination that is almost full.

use rustic_core::repofile::StringList;
use rustic_core::{FileType, LimitOption, PruneOptions};
use rynas_api_types::backup::{
    LABEL_TAG_PREFIX, PROTECTED_TAG, Retention, SnapshotEntry, SnapshotScope, WORKER_SNAPSHOT_MISSING, WorkerEvent,
    retention::{plan, plan_before_run},
    valid_label,
};
use rynas_api_types::units::human_bytes;

use crate::{Cx, Res, entry, err, host_ok, ms, open, pick, tag_ok};

/// The NAS' UTC offset at `ms_utc` (seconds east of UTC), from the system time zone.
pub(crate) fn offset_s(ms_utc: u64) -> i32 {
    use rustic_core::jiff::{Timestamp, tz::TimeZone};
    Timestamp::from_millisecond(ms_utc.min(i64::MAX as u64) as i64)
        .map(|t| t.to_zoned(TimeZone::system()).offset().seconds())
        .unwrap_or(0)
}

pub(crate) fn retain(
    cx: &Cx,
    scope: &SnapshotScope,
    retention: &Retention,
    dry_run: bool,
    min_age_days: u32,
    schedule_interval_s: Option<u64>,
    before_run: bool,
) -> Res<WorkerEvent> {
    if scope.tag.is_empty() {
        return Err("retention needs the job's tag".into());
    }
    let repo = open(cx)?;
    let in_scope: Vec<_> = repo
        .get_all_snapshots()
        .map_err(err)?
        .into_iter()
        .filter(|s| tag_ok(s, Some(scope)) && host_ok(s, Some(scope)))
        .collect();
    let entries: Vec<SnapshotEntry> = in_scope.iter().map(entry).collect();
    let now = ms(&rustic_core::jiff::Zoned::now());
    let mut timeline = if before_run {
        plan_before_run(&entries, retention, now, &offset_s)
    } else {
        plan(&entries, retention, now, &offset_s, schedule_interval_s)
    };
    // the PC repositories' minimum age: young versions always stay (rynasd sends 0 for NAS
    // jobs; the PC repositories still use `Forget`)
    let young_from = now.saturating_sub(u64::from(min_age_days) * 86_400_000);
    if min_age_days > 0 {
        for d in timeline.versions.iter_mut().filter(|d| !d.keep && d.snapshot.time_ms >= young_from) {
            d.keep = true;
            d.removed_by = None;
        }
    }
    let gone: std::collections::HashSet<&str> =
        timeline.versions.iter().filter(|d| !d.keep).map(|d| d.snapshot.id.as_str()).collect();
    let ids: Vec<_> = in_scope.iter().filter(|s| gone.contains(s.id.to_string().as_str())).map(|s| s.id).collect();
    timeline.kept = timeline.versions.iter().filter(|d| d.keep).count() as u32;
    timeline.removed = timeline.versions.len() as u32 - timeline.kept;
    timeline.oldest_kept_ms = timeline.versions.iter().filter(|d| d.keep).map(|d| d.snapshot.time_ms).min();
    if !dry_run && !ids.is_empty() {
        repo.delete_snapshots(&ids).map_err(err)?;
    }
    Ok(WorkerEvent::Retained { timeline })
}

/// Room kept beside the new index files of [`reclaim`].
const INDEX_MARGIN: u64 = 16 << 20;

/// `WorkerOp::Reclaim`: the prune for a destination with only `free_bytes` left. The engine
/// writes before it deletes: first the repacked data and the new index files, then the old
/// index files go, then the packs. So nothing is repacked, and it does not start when the
/// index may not fit twice: a file cut short by a full destination (SFTP writes in place)
/// would leave an index nobody can read. As every prune here, the packs that become unused
/// are only marked, and go with a prune at least 23 hours later: another computer may be
/// writing a version that uses them.
pub(crate) fn reclaim(cx: &Cx, free_bytes: u64) -> Res<WorkerEvent> {
    let repo = open(cx)?;
    let opts = PruneOptions::default().max_repack(LimitOption::Percentage(0));
    let plan = repo.prune_plan(&opts).map_err(err)?;
    let stats = &plan.stats;
    let freed_bytes = stats.size_to_delete.remove;
    // packs no index names (a run cut short): marked only along with an index rewrite
    let unindexed = if stats.index_files_rebuild > 0 { stats.size_unref } else { 0 };
    let marked = stats.size_sum().remove + unindexed;
    let waiting_bytes = stats.size_to_delete.keep + marked;
    if freed_bytes == 0 && marked == 0 {
        return Ok(WorkerEvent::Reclaimed { freed_bytes, waiting_bytes });
    }
    let index: u64 =
        repo.infos_files().map_err(err)?.repo.iter().filter(|i| i.tpe == FileType::Index).map(|i| i.size).sum();
    let needs = index.saturating_mul(2).saturating_add(INDEX_MARGIN);
    if free_bytes < needs {
        return Err(format!(
            "{} are not enough to write the repository's index again ({} needed)",
            human_bytes(free_bytes),
            human_bytes(needs)
        ));
    }
    repo.prune(&opts, plan).map_err(err)?;
    settle(&cx.spec.repository);
    Ok(WorkerEvent::Reclaimed { freed_bytes, waiting_bytes })
}

/// btrfs gives the space of deleted files back at its next commit: waited for on a local
/// repository, or the measurement that follows would not see it.
fn settle(repository: &str) {
    use std::os::fd::AsRawFd;
    if repository.starts_with('/')
        && let Ok(d) = std::fs::File::open(repository)
    {
        // SAFETY: an open descriptor, held for the call
        unsafe { libc::syncfs(d.as_raw_fd()) };
    }
}

pub(crate) fn tag(
    cx: &Cx,
    snapshot: &str,
    protected: Option<bool>,
    label: Option<&str>,
    scope: Option<&SnapshotScope>,
) -> Res<WorkerEvent> {
    let scope = scope.filter(|s| !s.tag.is_empty()).ok_or("changing a version's tags needs the job's tag")?;
    if snapshot == "latest" {
        return Err("name the version by its id".into());
    }
    if let Some(l) = label.filter(|l| !l.is_empty())
        && !valid_label(l)
    {
        return Err("a label of 1 to 64 characters, without commas".into());
    }
    let repo = open(cx)?;
    let mut snap = pick(&repo, snapshot, Some(scope))?;
    if !host_ok(&snap, Some(scope)) {
        // another NAS' version: none of this one's
        return Err(format!("{WORKER_SNAPSHOT_MISSING}{snapshot}"));
    }
    let before = snap.tags.clone();
    let list = |t: &str| t.parse::<StringList>().map_err(err);
    match protected {
        Some(true) => {
            snap.add_tags(vec![list(PROTECTED_TAG)?]);
        }
        Some(false) => {
            snap.remove_tags(&[list(PROTECTED_TAG)?]);
        }
        None => {}
    }
    if let Some(l) = label {
        let old: Vec<String> = snap.tags.iter().filter(|t| t.starts_with(LABEL_TAG_PREFIX)).cloned().collect();
        if !old.is_empty() {
            snap.remove_tags(&[list(&old.join(","))?]);
        }
        if !l.is_empty() {
            snap.add_tags(vec![list(&format!("{LABEL_TAG_PREFIX}{l}"))?]);
        }
    }
    if snap.tags == before {
        return Ok(WorkerEvent::Tagged { snapshot: entry(&snap) });
    }
    if repo.config().append_only == Some(true) {
        // the new file could be written but the old one never removed: two versions
        return Err("the repository is append-only: a version's tags cannot be changed".into());
    }
    // as restic's `tag`: the rewritten snapshot remembers the one it replaces
    let old = snap.id;
    if snap.original.is_none() {
        snap.original = Some(old);
    }
    repo.save_snapshots(vec![snap.clone()]).map_err(err)?;
    let new = repo
        .get_all_snapshots()
        .map_err(err)?
        .into_iter()
        .find(|s| {
            s.id != old
                && s.original == snap.original
                && s.time == snap.time
                && s.tags == snap.tags
                && s.hostname == snap.hostname
                && s.paths == snap.paths
        })
        .ok_or("the rewritten version was not found")?;
    repo.delete_snapshots(&[old]).map_err(err)?;
    Ok(WorkerEvent::Tagged { snapshot: entry(&new) })
}
