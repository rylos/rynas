//! B1 change list in the worker (package C — docs/backup/b1-work-packages.md).
//!
//! [`diff`] walks the trees of two versions side by side (node names in order, subtrees with
//! the same id skipped whole: an unchanged folder costs nothing, whatever its size) and lists
//! what was added, removed, changed (other content ids, size, link target or kind of node)
//! or only touched in its metadata (mode, owner, modification time, extended attributes;
//! never the inode, device, access or change time, which differ between two btrfs snapshots
//! of the same file). A folder comes before its contents; an added or removed folder lists
//! every file in it.
//!
//! Memory stays flat on trees of millions of files: only the two trees of each folder on
//! the current path are held, and at most `limit` lines. With `csv` every line goes to the
//! standard output as CSV (RFC 4180, header
//! `kind,path,folder,size_before,size_after,size_delta,modified`), the events to the
//! standard error ([`crate::RAW_STDOUT`] is set for it in `main`); without, at most `limit`
//! lines after `after` in the event, `truncated` when more follow. The summary always counts
//! the whole list (with the filters applied). `from` `None`: the previous version of the
//! same source in `scope` (none: everything is added).

use std::cmp::Ordering;
use std::io::Write;

use rustic_core::TreeId;
use rustic_core::repofile::{Node, SnapshotFile};
use rynas_api_types::backup::{
    ChangeKind, DIFF_LIMIT_DEFAULT, DIFF_LIMIT_MAX, DiffEntry, DiffSummary, SnapshotDiff, SnapshotScope, WorkerEvent, WorkerOp,
};

use crate::{Cx, Res, err, host_ok, open, pick, tag_ok};

pub(crate) fn diff(cx: &Cx, op: WorkerOp) -> Res<WorkerEvent> {
    let WorkerOp::Diff {
        to,
        from,
        limit,
        csv,
        scope,
        after,
        filter,
        kinds,
    } = op
    else {
        return Err("not a change list".into());
    };
    let repo = open(cx)?.to_indexed_ids().map_err(err)?;
    let to = pick(&repo, &to, scope.as_ref())?;
    let from = match from.as_deref() {
        Some(f) => Some(pick(&repo, f, scope.as_ref())?),
        None => previous(&repo.get_all_snapshots().map_err(err)?, &to, scope.as_ref()),
    };
    let mut out = csv.then(|| std::io::BufWriter::with_capacity(256 << 10, std::io::stdout().lock()));
    if let Some(w) = out.as_mut() {
        // the header once both versions are found: an error before it leaves the standard
        // output empty, and rynasd answers the error instead of a download
        w.write_all(CSV_HEADER.as_bytes()).map_err(err)?;
    }
    let sink = match out.as_mut() {
        Some(w) => Sink::Csv(w),
        None => Sink::Page {
            limit: if limit == 0 { DIFF_LIMIT_DEFAULT } else { limit.min(DIFF_LIMIT_MAX) } as usize,
            after: after.filter(|a| !a.is_empty()),
            entries: Vec::new(),
            truncated: false,
        },
    };
    let mut walk = Walk {
        filter: Filter::new(&filter, kinds),
        summary: DiffSummary::default(),
        sink,
    };
    let load = |id: &TreeId| repo.get_tree(id).map(|t| t.nodes).map_err(err);
    walk.trees("", from.as_ref().map(|s| s.tree), Some(to.tree), &load)?;
    let Walk { summary, sink, .. } = walk;
    let (entries, truncated) = match sink {
        Sink::Csv(w) => {
            w.flush().map_err(err)?;
            (Vec::new(), false)
        }
        Sink::Page { entries, truncated, .. } => (entries, truncated),
    };
    drop(out);
    Ok(WorkerEvent::Diffed {
        diff: SnapshotDiff {
            from: from.map(|s| s.id.to_string()).unwrap_or_default(),
            to: to.id.to_string(),
            entries,
            summary,
            truncated,
        },
    })
}

/// The newest version in scope of the same source (same paths) older than `to`.
fn previous(all: &[SnapshotFile], to: &SnapshotFile, scope: Option<&SnapshotScope>) -> Option<SnapshotFile> {
    all.iter()
        .filter(|s| tag_ok(s, scope) && host_ok(s, scope))
        .filter(|s| s.id != to.id && s.paths.iter().eq(to.paths.iter()))
        .filter(|s| (s.time.timestamp(), s.id) < (to.time.timestamp(), to.id))
        .max_by_key(|s| (s.time.timestamp(), s.id))
        .cloned()
}

const CSV_HEADER: &str = "kind,path,folder,size_before,size_after,size_delta,modified\r\n";

/// Where the lines go: every line as CSV, or one page.
enum Sink<'a, W: Write> {
    Csv(&'a mut W),
    Page {
        limit: usize,
        after: Option<String>,
        entries: Vec<DiffEntry>,
        truncated: bool,
    },
}

struct Filter {
    /// Lowercase; empty: any path.
    text: String,
    kinds: Vec<ChangeKind>,
}

impl Filter {
    fn new(text: &str, kinds: Vec<ChangeKind>) -> Self {
        Filter {
            text: text.trim().to_lowercase(),
            kinds,
        }
    }

    fn matches(&self, e: &DiffEntry) -> bool {
        (self.kinds.is_empty() || self.kinds.contains(&e.kind))
            && (self.text.is_empty() || e.path.to_lowercase().contains(&self.text))
    }
}

/// The order of the walk: paths compared folder by folder (`/a/x` before `/a-b`, a folder
/// before its contents), as the trees list their nodes by name.
fn path_order(a: &str, b: &str) -> Ordering {
    a.split('/').cmp(b.split('/'))
}

struct Walk<'a, W: Write> {
    filter: Filter,
    summary: DiffSummary,
    sink: Sink<'a, W>,
}

/// A node with its name as shown (UTF-8, lossy), the key of the walk's order.
fn named(nodes: Vec<Node>) -> Vec<(String, Node)> {
    let mut v: Vec<(String, Node)> = nodes
        .into_iter()
        .map(|n| (n.name().to_string_lossy().into_owned(), n))
        .collect();
    // trees are written sorted; sorted again by the shown name, which the order of pages
    // relies on (names that are not UTF-8 may sort otherwise)
    v.sort_by(|a, b| a.0.cmp(&b.0));
    v
}

fn file_size(n: &Node) -> Option<u64> {
    (!n.is_dir()).then_some(n.meta.size)
}

fn mtime_ms(n: &Node) -> Option<u64> {
    n.meta.mtime.as_ref().map(|t| t.as_millisecond().max(0) as u64)
}

/// Same contents: content ids, size, and the kind of node with its link target or device.
fn same_contents(a: &Node, b: &Node) -> bool {
    a.node_type == b.node_type && a.content == b.content && a.meta.size == b.meta.size
}

/// Same metadata, leaving out what differs between two snapshots of the same file.
fn same_metadata(a: &Node, b: &Node, dir: bool) -> bool {
    let (x, y) = (&a.meta, &b.meta);
    // a folder's modification time follows its contents: listed through them
    x.mode == y.mode
        && x.uid == y.uid
        && x.gid == y.gid
        && x.user == y.user
        && x.group == y.group
        && (dir || x.mtime == y.mtime)
        && x.extended_attributes == y.extended_attributes
}

impl<W: Write> Walk<'_, W> {
    /// The changes between the folders `before` and `after` at `path` (`""`: the root).
    fn trees(
        &mut self,
        path: &str,
        before: Option<TreeId>,
        after: Option<TreeId>,
        load: &dyn Fn(&TreeId) -> Res<Vec<Node>>,
    ) -> Res<()> {
        if before == after {
            return Ok(());
        }
        let a = named(before.map(|id| load(&id)).transpose()?.unwrap_or_default());
        let b = named(after.map(|id| load(&id)).transpose()?.unwrap_or_default());
        let (mut a, mut b) = (a.into_iter().peekable(), b.into_iter().peekable());
        loop {
            let ord = match (a.peek(), b.peek()) {
                (None, None) => break,
                (Some(_), None) => Ordering::Less,
                (None, Some(_)) => Ordering::Greater,
                (Some(x), Some(y)) => x.0.cmp(&y.0),
            };
            match ord {
                Ordering::Less => {
                    let (name, n) = a.next().expect("peeked");
                    self.removed_node(&format!("{path}/{name}"), &n, load)?;
                }
                Ordering::Greater => {
                    let (name, n) = b.next().expect("peeked");
                    self.added_node(&format!("{path}/{name}"), &n, load)?;
                }
                Ordering::Equal => {
                    let (name, x) = a.next().expect("peeked");
                    let (_, y) = b.next().expect("peeked");
                    self.both(&format!("{path}/{name}"), &x, &y, load)?;
                }
            }
        }
        Ok(())
    }

    fn removed_node(&mut self, path: &str, n: &Node, load: &dyn Fn(&TreeId) -> Res<Vec<Node>>) -> Res<()> {
        self.line(DiffEntry {
            path: path.to_string(),
            kind: ChangeKind::Removed,
            dir: n.is_dir(),
            size_before: file_size(n),
            size_after: None,
            mtime_ms: mtime_ms(n),
        })?;
        if n.is_dir() {
            self.trees(path, n.subtree, None, load)?;
        }
        Ok(())
    }

    fn added_node(&mut self, path: &str, n: &Node, load: &dyn Fn(&TreeId) -> Res<Vec<Node>>) -> Res<()> {
        self.line(DiffEntry {
            path: path.to_string(),
            kind: ChangeKind::Added,
            dir: n.is_dir(),
            size_before: None,
            size_after: file_size(n),
            mtime_ms: mtime_ms(n),
        })?;
        if n.is_dir() {
            self.trees(path, None, n.subtree, load)?;
        }
        Ok(())
    }

    fn both(&mut self, path: &str, x: &Node, y: &Node, load: &dyn Fn(&TreeId) -> Res<Vec<Node>>) -> Res<()> {
        let line = |kind| DiffEntry {
            path: path.to_string(),
            kind,
            dir: y.is_dir(),
            size_before: file_size(x),
            size_after: file_size(y),
            mtime_ms: mtime_ms(y),
        };
        match (x.is_dir(), y.is_dir()) {
            (true, true) => {
                if !same_metadata(x, y, true) {
                    self.line(line(ChangeKind::Metadata))?;
                }
                self.trees(path, x.subtree, y.subtree, load)
            }
            (false, false) => {
                if !same_contents(x, y) {
                    self.line(line(ChangeKind::Changed))
                } else if !same_metadata(x, y, false) {
                    self.line(line(ChangeKind::Metadata))
                } else {
                    Ok(())
                }
            }
            // a file became a folder or the other way round: the folder's files are listed
            // as added (or removed) below it
            (was_dir, _) => {
                self.line(line(ChangeKind::TypeChanged))?;
                if was_dir {
                    self.trees(path, x.subtree, None, load)
                } else {
                    self.trees(path, None, y.subtree, load)
                }
            }
        }
    }

    fn line(&mut self, e: DiffEntry) -> Res<()> {
        if !self.filter.matches(&e) {
            return Ok(());
        }
        count(&mut self.summary, &e);
        match &mut self.sink {
            Sink::Csv(w) => write_csv(*w, &e).map_err(err),
            Sink::Page {
                limit,
                after,
                entries,
                truncated,
            } => {
                if after.as_deref().is_some_and(|a| path_order(&e.path, a) != Ordering::Greater) {
                    return Ok(());
                }
                if entries.len() < *limit {
                    entries.push(e);
                } else {
                    *truncated = true;
                }
                Ok(())
            }
        }
    }
}

fn count(s: &mut DiffSummary, e: &DiffEntry) {
    let (b, a) = (e.size_before.unwrap_or(0), e.size_after.unwrap_or(0));
    match e.kind {
        ChangeKind::Added => s.added += 1,
        ChangeKind::Removed => s.removed += 1,
        ChangeKind::Changed | ChangeKind::TypeChanged => s.changed += 1,
        ChangeKind::Metadata => s.metadata += 1,
    }
    s.bytes_added += a.saturating_sub(b);
    s.bytes_removed += b.saturating_sub(a);
}

fn kind_text(k: ChangeKind) -> &'static str {
    match k {
        ChangeKind::Added => "added",
        ChangeKind::Removed => "removed",
        ChangeKind::Changed => "changed",
        ChangeKind::Metadata => "metadata",
        ChangeKind::TypeChanged => "type_changed",
    }
}

/// A CSV field (RFC 4180): quoted when it holds a comma, a quote or a line break, quotes
/// doubled. A field a spreadsheet would read as a formula gets a leading `'`.
fn csv_field(s: &str) -> std::borrow::Cow<'_, str> {
    let formula = s.starts_with(['=', '+', '-', '@', '\t', '\r']);
    if !formula && !s.contains([',', '"', '\n', '\r']) {
        return s.into();
    }
    let body = if formula { format!("'{s}") } else { s.to_string() };
    format!("\"{}\"", body.replace('"', "\"\"")).into()
}

fn write_csv(w: &mut impl Write, e: &DiffEntry) -> std::io::Result<()> {
    let opt = |v: Option<u64>| v.map(|n| n.to_string()).unwrap_or_default();
    let delta = match (e.size_before, e.size_after) {
        (None, None) => String::new(),
        (b, a) => (i128::from(a.unwrap_or(0)) - i128::from(b.unwrap_or(0))).to_string(),
    };
    let modified = e
        .mtime_ms
        .and_then(|ms| rustic_core::jiff::Timestamp::from_millisecond(ms as i64).ok())
        .map(|t| t.strftime("%Y-%m-%dT%H:%M:%SZ").to_string())
        .unwrap_or_default();
    write!(
        w,
        "{},{},{},{},{},{},{}\r\n",
        kind_text(e.kind),
        csv_field(&e.path),
        if e.dir { "yes" } else { "no" },
        opt(e.size_before),
        opt(e.size_after),
        delta,
        modified,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn e(path: &str, kind: ChangeKind, before: Option<u64>, after: Option<u64>) -> DiffEntry {
        DiffEntry {
            path: path.into(),
            kind,
            dir: false,
            size_before: before,
            size_after: after,
            mtime_ms: Some(0),
        }
    }

    #[test]
    fn walk_order_is_folder_by_folder() {
        assert_eq!(path_order("/a/x", "/a-b"), Ordering::Less);
        assert_eq!(path_order("/a", "/a/x"), Ordering::Less);
        assert_eq!(path_order("/a/x", "/a/x"), Ordering::Equal);
        assert_eq!(path_order("/b", "/a/zz"), Ordering::Greater);
    }

    #[test]
    fn csv_lines_are_quoted() {
        let mut out = Vec::new();
        write_csv(&mut out, &e("/v/a,\"b\".txt", ChangeKind::Changed, Some(10), Some(4))).unwrap();
        write_csv(&mut out, &e("/v/=cmd", ChangeKind::Added, None, Some(3))).unwrap();
        write_csv(&mut out, &DiffEntry { dir: true, mtime_ms: None, ..e("/v/d", ChangeKind::Removed, None, None) }).unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "changed,\"/v/a,\"\"b\"\".txt\",no,10,4,-6,1970-01-01T00:00:00Z\r\n\
             added,/v/=cmd,no,,3,3,1970-01-01T00:00:00Z\r\n\
             removed,/v/d,yes,,,,\r\n"
        );
        assert_eq!(csv_field("=1+1"), "\"'=1+1\"");
    }

    #[test]
    fn summary_and_filters() {
        let mut s = DiffSummary::default();
        count(&mut s, &e("/a", ChangeKind::Added, None, Some(5)));
        count(&mut s, &e("/b", ChangeKind::Changed, Some(10), Some(4)));
        count(&mut s, &e("/c", ChangeKind::Removed, Some(7), None));
        assert_eq!((s.added, s.changed, s.removed, s.bytes_added, s.bytes_removed), (1, 1, 1, 5, 13));
        let f = Filter::new(" Docs ", vec![ChangeKind::Added]);
        assert!(f.matches(&e("/v/DOCS/a", ChangeKind::Added, None, None)));
        assert!(!f.matches(&e("/v/DOCS/a", ChangeKind::Removed, None, None)));
        assert!(!f.matches(&e("/v/x", ChangeKind::Added, None, None)));
    }
}
