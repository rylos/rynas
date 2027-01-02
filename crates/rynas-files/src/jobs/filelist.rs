//! The files of a transfer, one by one, as the interface lists them, and the items that
//! failed, to try them again. rynasd keeps what the worker tells ([`Event::Files`],
//! [`Event::Failed`]); the interface asks for what changed since it last did.
//!
//! [`Event::Files`]: super::protocol::Event::Files
//! [`Event::Failed`]: super::protocol::Event::Failed

use serde_json::{Value, json};

use super::protocol::{FileState, RetryItem};

/// The list keeps this many files; of the others only the number.
pub const MAX_FILES: usize = 20_000;
/// Files kept over all jobs: past it the oldest finished ones lose their list.
pub const MAX_KEPT: usize = 100_000;
/// Failed items kept for another try: past it only the whole job can be repeated.
const MAX_FAILED: usize = 20_000;
/// Rows in one answer.
const PAGE: usize = 5_000;

struct Row {
    path: Box<str>,
    size: u64,
    state: FileState,
    rev: u32,
}

#[derive(Default)]
pub struct FileList {
    rows: Vec<Row>,
    more: u64,
    rev: u32,
    failed: Vec<RetryItem>,
    /// the names files got, when not their own, each as of a revision
    named: Vec<(u32, String, u32)>,
}

impl FileList {
    pub fn update(&mut self, add: Vec<(String, u64)>, set: Vec<(u32, FileState)>, more: u64) {
        self.rev += 1;
        let rev = self.rev;
        for (path, size) in add {
            if self.rows.len() < MAX_FILES {
                self.rows.push(Row { path: path.into(), size, state: FileState::Waiting, rev });
            }
        }
        for (i, state) in set {
            if let Some(r) = self.rows.get_mut(i as usize) {
                (r.state, r.rev) = (state, rev);
            }
        }
        self.more = more;
    }

    pub fn named(&mut self, names: Vec<(u32, String)>) {
        if !names.is_empty() {
            self.rev += 1;
            self.named.extend(names.into_iter().map(|(i, to)| (i, to, self.rev)));
        }
    }

    pub fn fail(&mut self, item: RetryItem) {
        if self.failed.len() < MAX_FAILED {
            self.failed.push(item);
        }
    }

    /// Takes a file out, or puts it back; false once its turn has come.
    pub fn take_out(&mut self, i: u32, out: bool) -> bool {
        let (from, to) = if out { (FileState::Waiting, FileState::Out) } else { (FileState::Out, FileState::Waiting) };
        match self.rows.get_mut(i as usize) {
            Some(r) if r.state == from => {
                self.rev += 1;
                (r.state, r.rev) = (to, self.rev);
                true
            }
            Some(r) => r.state == to,
            None => false,
        }
    }

    pub fn len(&self) -> usize {
        self.rows.len()
    }

    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    /// The items another try would repeat after `errors` errors; none when one of those has
    /// no item: that try would leave something out.
    pub fn failed(&self, errors: u64) -> &[RetryItem] {
        if self.failed.len() as u64 == errors { &self.failed } else { &[] }
    }

    pub fn drop_rows(&mut self) {
        self.rows = Vec::new();
        self.named = Vec::new();
        self.more = 0;
        self.rev += 1;
    }

    /// What changed for an interface that has the first `have` rows as of `rev`: new rows
    /// (path, size, state), the state of those it has, the new names (also of rows to come), how
    /// many files are not listed.
    pub fn since(&self, have: usize, rev: u32) -> Value {
        let have = have.min(self.rows.len());
        let end = self.rows.len().min(have + PAGE);
        let rows: Vec<Value> = self.rows[have..end].iter().map(|r| json!([r.path, r.size, r.state])).collect();
        let set: Vec<Value> = self.rows[..have].iter().enumerate().filter(|(_, r)| r.rev > rev).map(|(i, r)| json!([i, r.state])).collect();
        let named: Vec<Value> = self.named.iter().filter(|n| n.2 > rev).map(|n| json!([n.0, n.1])).collect();
        json!({ "rev": self.rev, "rows": rows, "set": set, "named": named, "total": self.rows.len(), "more": self.more })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn answers_only_what_changed() {
        let mut l = FileList::default();
        l.update(vec![("a".into(), 1), ("b".into(), 2)], vec![], 0);
        let v = l.since(0, 0);
        assert_eq!(v["rows"], json!([["a", 1, "waiting"], ["b", 2, "waiting"]]));
        let rev = v["rev"].as_u64().unwrap() as u32;
        l.update(vec![("c".into(), 3)], vec![(0, FileState::Done)], 7);
        let v = l.since(2, rev);
        assert_eq!((&v["rows"], &v["set"], &v["more"]), (&json!([["c", 3, "waiting"]]), &json!([[0, "done"]]), &json!(7)));
        let rev = v["rev"].as_u64().unwrap() as u32;
        assert_eq!(l.since(3, rev)["set"], json!([]));
        l.named(vec![(1, "b_".into())]);
        let v = l.since(3, rev);
        assert_eq!(v["named"], json!([[1, "b_"]]));
        assert_eq!(l.since(3, v["rev"].as_u64().unwrap() as u32)["named"], json!([]));
    }

    #[test]
    fn a_file_is_taken_out_only_before_its_turn() {
        let mut l = FileList::default();
        l.update(vec![("a".into(), 1)], vec![], 0);
        assert!(l.take_out(0, true) && l.take_out(0, true) && l.take_out(0, false));
        l.update(vec![], vec![(0, FileState::Running)], 0);
        assert!(!l.take_out(0, true) && !l.take_out(5, true));
    }

    #[test]
    fn no_partial_retry_when_it_would_leave_something_out() {
        let mut l = FileList::default();
        l.fail(RetryItem { top: 0, rel: PathBuf::from("a"), target: PathBuf::from("x/a"), copied: false });
        assert_eq!(l.failed(1).len(), 1);
        assert!(l.failed(2).is_empty());
    }
}
