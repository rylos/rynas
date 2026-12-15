//! B6 (part 3): the history of one path across the versions of a job (the file manager's
//! "Versions"), and the sample of a restore test (docs/backup/plan.md "B6 (part 3) API").
//!
//! [`history`] walks from each version's root tree down the path's names only: a folder on
//! the way that did not change between versions has the same tree id, so its listing is read
//! once and reused (thirty versions of a deep path cost little more than one).
//!
//! [`sample`] walks the whole tree of the chosen versions (never below the NAS' own folders,
//! [`sample_excluded`]) and keeps random regular files: a reservoir of candidates, then as
//! many as fit the size budget, at most `n`.

use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::rc::Rc;
use std::time::Instant;

use rustic_core::TreeId;
use rustic_core::repofile::Node;
use rynas_api_types::backup::{PathVersion, SampledFile, SnapshotScope, WorkerEvent, sample_excluded};

use crate::{Cx, Res, clean, emit, err, host_ok, ms, open, pick, tag_ok};

/// The facts of a node for the history: equal fingerprints, equal contents.
fn facts(n: &Node) -> (bool, u64, Option<u64>, String) {
    let mtime = n.meta.mtime.as_ref().map(|t| t.as_millisecond().max(0) as u64);
    if n.is_dir() {
        let fp = n.subtree.map(|t| t.to_string()).unwrap_or_default();
        return (true, 0, mtime, format!("d:{fp}"));
    }
    let mut h = std::collections::hash_map::DefaultHasher::new();
    n.meta.size.hash(&mut h);
    if let Some(c) = &n.content {
        for id in c {
            id.to_string().hash(&mut h);
        }
    } else {
        // a link or a device: its target / numbers are its contents
        format!("{:?}", n.node_type).hash(&mut h);
    }
    (false, n.meta.size, mtime, format!("f:{:016x}", h.finish()))
}

/// The names of an absolute path (`/volume1/docs/a.txt` → `volume1`, `docs`, `a.txt`).
fn names(path: &str) -> Vec<String> {
    path.split('/').filter(|s| !s.is_empty()).map(str::to_string).collect()
}

/// The node named `names[depth..]` below the tree `id`, read through `load` once per tree
/// (`memo` keeps each tree's listing for the walk).
fn lookup(
    id: TreeId,
    names: &[String],
    memo: &mut HashMap<TreeId, Rc<Vec<Node>>>,
    load: &dyn Fn(&TreeId) -> Res<Vec<Node>>,
) -> Res<Option<Node>> {
    let mut tree = id;
    for (i, name) in names.iter().enumerate() {
        let nodes = match memo.get(&tree) {
            Some(n) => n.clone(),
            None => {
                let n = Rc::new(load(&tree)?);
                memo.insert(tree, n.clone());
                n
            }
        };
        let Some(node) = nodes.iter().find(|n| n.name().to_string_lossy() == name.as_str()) else {
            return Ok(None);
        };
        if i + 1 == names.len() {
            return Ok(Some(node.clone()));
        }
        match (node.is_dir(), node.subtree) {
            (true, Some(sub)) => tree = sub,
            _ => return Ok(None),
        }
    }
    Ok(None)
}

pub(crate) fn history(cx: &Cx, path: &str, scope: Option<&SnapshotScope>) -> Res<WorkerEvent> {
    let path = clean(path);
    if path == "/" || path.split('/').any(|c| c == "..") || path.chars().any(char::is_control) {
        return Err("give the path of a file or folder".into());
    }
    let names = names(&path);
    let repo = open(cx)?.to_indexed_ids().map_err(err)?;
    let mut snaps: Vec<_> = repo
        .get_all_snapshots()
        .map_err(err)?
        .into_iter()
        .filter(|s| tag_ok(s, scope) && host_ok(s, scope))
        // a version holds the path only when one of its sources covers it
        .filter(|s| s.paths.iter().any(|p| covers(p, &path)))
        .collect();
    snaps.sort_by(|a, b| b.time.cmp(&a.time));
    let load = |id: &TreeId| repo.get_tree(id).map(|t| t.nodes).map_err(err);
    let mut memo = HashMap::new();
    let mut list = Vec::new();
    for s in &snaps {
        let Some(node) = lookup(s.tree, &names, &mut memo, &load)? else { continue };
        let (dir, size, mtime_ms, fingerprint) = facts(&node);
        list.push(PathVersion { snapshot: s.id.to_string(), time_ms: ms(&s.time), dir, size, mtime_ms, fingerprint });
    }
    Ok(WorkerEvent::History { list })
}

/// Whether the source path `src` of a version covers `path` (itself or below it).
fn covers(src: &str, path: &str) -> bool {
    let src = src.trim_end_matches('/');
    src.is_empty() || path == src || path.strip_prefix(src).is_some_and(|r| r.starts_with('/'))
}

/// A small random generator (xorshift64*): the sample needs no cryptographic quality.
struct Rng(u64);

impl Rng {
    fn seeded() -> Self {
        let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos() as u64).unwrap_or(1);
        Rng((t ^ (u64::from(std::process::id()) << 32)) | 1)
    }

    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    /// A number in `0..n` (`n` > 0).
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

/// The reservoir of candidates: every file offered has the same chance to be kept.
struct Reservoir {
    cap: usize,
    seen: u64,
    kept: Vec<SampledFile>,
}

impl Reservoir {
    fn offer(&mut self, f: SampledFile, rng: &mut Rng) {
        self.seen += 1;
        if self.kept.len() < self.cap {
            self.kept.push(f);
        } else {
            let j = rng.below(self.seen) as usize;
            if j < self.cap {
                self.kept[j] = f;
            }
        }
    }
}

/// Up to `n` of `candidates` in random order whose sizes add up to at most `max_bytes`.
fn choose(mut candidates: Vec<SampledFile>, n: usize, max_bytes: u64, rng: &mut Rng) -> Vec<SampledFile> {
    // Fisher–Yates
    for i in (1..candidates.len()).rev() {
        let j = rng.below(i as u64 + 1) as usize;
        candidates.swap(i, j);
    }
    let (mut out, mut total) = (Vec::new(), 0u64);
    for c in candidates {
        if out.len() >= n {
            break;
        }
        if total + c.size <= max_bytes {
            total += c.size;
            out.push(c);
        }
    }
    out.sort_by(|a, b| a.path.cmp(&b.path));
    out
}

/// The largest file a sample of `n` files within `max_bytes` takes: a quarter of the files
/// may use the whole budget, so one huge file never crowds out the others.
fn file_cap(n: u32, max_bytes: u64) -> u64 {
    max_bytes / u64::from(n.div_ceil(4).max(1))
}

pub(crate) fn sample(cx: &Cx, snapshots: &[String], n: u32, max_bytes: u64, scope: Option<&SnapshotScope>) -> Res<WorkerEvent> {
    if snapshots.is_empty() || n == 0 || max_bytes == 0 {
        return Err("a sample needs versions, a number of files and a size".into());
    }
    let repo = open(cx)?.to_indexed_ids().map_err(err)?;
    let mut rng = Rng::seeded();
    let cap = file_cap(n, max_bytes);
    let mut pool = Reservoir { cap: (n as usize).saturating_mul(4), seen: 0, kept: Vec::new() };
    let mut last = Instant::now();
    let mut trees = 0u64;
    for id in snapshots {
        let snap = pick(&repo, id, scope)?;
        let sid = snap.id.to_string();
        let mut stack: Vec<(TreeId, String)> = vec![(snap.tree, String::new())];
        while let Some((tree, base)) = stack.pop() {
            let nodes = repo.get_tree(&tree).map_err(err)?.nodes;
            trees += 1;
            for node in nodes {
                let name = node.name().to_string_lossy().into_owned();
                let path = format!("{base}/{name}");
                if node.is_dir() {
                    if let (false, Some(sub)) = (sample_excluded(&name), node.subtree) {
                        stack.push((sub, path));
                    }
                } else if node.is_file() && node.meta.size > 0 && node.meta.size <= cap {
                    let mtime_ms = node.meta.mtime.as_ref().map(|t| t.as_millisecond().max(0) as u64);
                    pool.offer(SampledFile { snapshot: sid.clone(), path, size: node.meta.size, mtime_ms }, &mut rng);
                }
            }
            // a line now and then: rynasd stops a worker that says nothing for long
            if last.elapsed().as_secs() >= 5 {
                emit(&WorkerEvent::Progress { done: trees, total: 0, bytes: false });
                last = Instant::now();
            }
        }
    }
    Ok(WorkerEvent::Sampled { files: choose(pool.kept, n as usize, max_bytes, &mut rng) })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn f(path: &str, size: u64) -> SampledFile {
        SampledFile { snapshot: "s".into(), path: path.into(), size, mtime_ms: None }
    }

    #[test]
    fn sources_cover_their_own_paths_only() {
        assert!(covers("/volume1/docs", "/volume1/docs/a.txt"));
        assert!(covers("/volume1/docs", "/volume1/docs"));
        assert!(covers("/volume1/docs/", "/volume1/docs/a"));
        assert!(!covers("/volume1/docs", "/volume1/docs2/a"));
        assert!(!covers("/volume1/docs", "/volume1"));
        assert_eq!(names("/volume1/docs/a.txt"), vec!["volume1", "docs", "a.txt"]);
    }

    #[test]
    fn the_sample_keeps_to_its_budget() {
        let mut rng = Rng(42);
        let mut pool = Reservoir { cap: 8, seen: 0, kept: Vec::new() };
        for i in 0..1000 {
            pool.offer(f(&format!("/v/{i}"), 10 + i), &mut rng);
        }
        assert_eq!(pool.kept.len(), 8);
        assert_eq!(pool.seen, 1000);
        // not only the first files offered
        assert!(pool.kept.iter().any(|x| x.size > 20));
        let chosen = choose(pool.kept, 3, 10_000, &mut rng);
        assert_eq!(chosen.len(), 3);
        let chosen = choose(vec![f("/a", 60), f("/b", 50), f("/c", 40)], 3, 100, &mut rng);
        assert!(chosen.iter().map(|x| x.size).sum::<u64>() <= 100 && !chosen.is_empty());
        assert_eq!(file_cap(20, 200), 40);
        assert_eq!(file_cap(1, 200), 200);
    }
}
