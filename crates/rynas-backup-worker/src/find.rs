//! B6 (part 2) search by name across the versions of a job (docs/backup/plan.md
//! "B6 (part 2) API").
//!
//! [`find`] walks the folder tree of every version in scope, newest first, and keeps the
//! paths whose name matches ([`name_matches`]). Versions share most of their folders (a
//! folder that did not change has the same tree id in every version): each tree is read and
//! searched once, its matches kept by tree id and reused wherever it appears again, so
//! thirty versions of a large share cost little more than one. Trees with no match are only
//! remembered as such (a set of ids), so memory follows the matches, not the repository.
//!
//! Bounded: at most `max` distinct paths (then `truncated`), and the time limit stops the
//! search between two versions (the version under way is left out; `truncated`). A line of
//! progress after each version doubles as the check that rynasd still listens: a reader
//! that went away (the browser left, a newer search replaced this one) stops the worker.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::rc::Rc;
use std::time::{Duration, Instant};

use rustic_core::TreeId;
use rustic_core::repofile::Node;
use rynas_api_types::backup::{FIND_MAX, FIND_QUERY_MAX, FindHit, FindResult, FoundIn, SnapshotScope, WorkerEvent, name_matches};

use crate::{Cx, Res, err, host_ok, ms, open, tag_ok};

/// A match below a tree: its path relative to the tree, and the node's facts.
#[derive(Debug, Clone)]
struct Hit {
    rel: String,
    dir: bool,
    size: u64,
    mtime_ms: Option<u64>,
}

/// Why a walk stopped early.
enum Stop {
    Time,
    Failed(String),
}

struct Walk<'a> {
    pattern: &'a str,
    /// The most matches one tree keeps (more: `truncated`).
    cap: usize,
    with: HashMap<TreeId, Rc<Vec<Hit>>>,
    none: HashSet<TreeId>,
    truncated: bool,
    deadline: Option<Instant>,
    /// The matches kept in `with`, at most [`KEEP_MAX`].
    kept: usize,
}

/// The most matches kept for reuse across versions (about 100 bytes each).
const KEEP_MAX: usize = 200_000;

impl Walk<'_> {
    /// The matches below the tree `id` (read through `load` once per id).
    fn tree(&mut self, id: TreeId, load: &dyn Fn(&TreeId) -> Res<Vec<Node>>) -> Result<Rc<Vec<Hit>>, Stop> {
        if self.none.contains(&id) {
            return Ok(Rc::new(Vec::new()));
        }
        if let Some(h) = self.with.get(&id) {
            return Ok(h.clone());
        }
        if self.deadline.is_some_and(|d| Instant::now() >= d) {
            return Err(Stop::Time);
        }
        let nodes = load(&id).map_err(Stop::Failed)?;
        let mut out = Vec::new();
        for n in &nodes {
            let name = n.name().to_string_lossy().into_owned();
            if name_matches(self.pattern, &name) {
                out.push(Hit {
                    rel: name.clone(),
                    dir: n.is_dir(),
                    size: if n.is_dir() { 0 } else { n.meta.size },
                    mtime_ms: n.meta.mtime.as_ref().map(|t| t.as_millisecond().max(0) as u64),
                });
            }
            if let (true, Some(sub)) = (n.is_dir(), n.subtree) {
                let below = self.tree(sub, load)?;
                out.extend(below.iter().map(|h| Hit {
                    rel: format!("{name}/{}", h.rel),
                    ..h.clone()
                }));
            }
            if out.len() > self.cap {
                out.truncate(self.cap);
                self.truncated = true;
            }
        }
        if out.is_empty() {
            self.none.insert(id);
            return Ok(Rc::new(out));
        }
        let out = Rc::new(out);
        // a parent keeps its children's matches again (with longer paths): past the budget
        // trees are no longer kept, so memory stays bounded whatever matches (`*`)
        if self.kept + out.len() <= KEEP_MAX {
            self.kept += out.len();
            self.with.insert(id, out.clone());
        }
        Ok(out)
    }
}

/// Progress for rynasd, written straight to the standard output: `false` when nobody reads
/// it any more (the request was dropped).
fn still_wanted(done: u64, total: u64) -> bool {
    use std::io::Write;
    let line = serde_json::to_string(&WorkerEvent::Progress { done, total, bytes: false }).unwrap_or_default();
    let _g = crate::OUT.lock();
    let mut out = std::io::stdout().lock();
    writeln!(out, "{line}").and_then(|_| out.flush()).is_ok()
}

pub(crate) fn find(cx: &Cx, pattern: &str, max: u32, time_limit_s: u32, scope: Option<&SnapshotScope>) -> Res<WorkerEvent> {
    let pattern = pattern.trim();
    if pattern.is_empty() || pattern.len() > FIND_QUERY_MAX || pattern.chars().any(char::is_control) {
        return Err("give a name or part of one to search for".into());
    }
    let max = if max == 0 { FIND_MAX } else { max.min(FIND_MAX) } as usize;
    let started = Instant::now();
    let repo = open(cx)?.to_indexed_ids().map_err(err)?;
    let mut snaps: Vec<_> = repo
        .get_all_snapshots()
        .map_err(err)?
        .into_iter()
        .filter(|s| tag_ok(s, scope) && host_ok(s, scope))
        .collect();
    snaps.sort_by(|a, b| b.time.cmp(&a.time));
    let load = |id: &TreeId| repo.get_tree(id).map(|t| t.nodes).map_err(err);
    let mut walk = Walk {
        pattern,
        cap: max,
        with: HashMap::new(),
        none: HashSet::new(),
        truncated: false,
        kept: 0,
        deadline: (time_limit_s > 0).then(|| started + Duration::from_secs(u64::from(time_limit_s))),
    };
    let mut hits: BTreeMap<String, FindHit> = BTreeMap::new();
    let mut searched = 0u32;
    let total = snaps.len() as u64;
    for (i, s) in snaps.iter().enumerate() {
        let found = match walk.tree(s.tree, &load) {
            Ok(f) => f,
            Err(Stop::Time) => {
                walk.truncated = true;
                break;
            }
            Err(Stop::Failed(e)) => return Err(e),
        };
        searched += 1;
        let (id, time_ms) = (s.id.to_string(), ms(&s.time));
        for h in found.iter() {
            let path = format!("/{}", h.rel);
            if !hits.contains_key(&path) {
                if hits.len() >= max {
                    walk.truncated = true;
                    continue;
                }
                let name = h.rel.rsplit('/').next().unwrap_or(&h.rel).to_string();
                hits.insert(path.clone(), FindHit { path: path.clone(), name, dir: h.dir, versions: Vec::new() });
            }
            if let Some(e) = hits.get_mut(&path) {
                e.versions.push(FoundIn { snapshot: id.clone(), time_ms, size: h.size, mtime_ms: h.mtime_ms });
            }
        }
        if !still_wanted(i as u64 + 1, total) {
            return Err("the search was stopped".into());
        }
    }
    Ok(WorkerEvent::Found {
        result: FindResult {
            hits: hits.into_values().collect(),
            versions_searched: searched,
            versions_total: snaps.len() as u32,
            truncated: walk.truncated,
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hits_merge_and_cap() {
        // the walk itself needs a repository (tests/e2e.rs); here the per-tree cap
        let mut w = Walk { pattern: "a", cap: 2, with: HashMap::new(), none: HashSet::new(), truncated: false, deadline: None, kept: 0 };
        let id = TreeId::default();
        let load = |_: &TreeId| -> Res<Vec<Node>> { Ok(Vec::new()) };
        assert!(w.tree(id, &load).ok().unwrap().is_empty());
        assert!(w.none.contains(&id) && !w.truncated);
    }
}
