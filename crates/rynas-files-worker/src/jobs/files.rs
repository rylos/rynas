//! What the job tells of its files one by one ([`Event::Files`]): the list the scan makes,
//! in the order they are done, and what each has come to.

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::ops::Range;
use std::path::{Path, PathBuf};

use rynas_files::jobs::filelist::MAX_FILES;
use rynas_files::jobs::protocol::{Event, FileState};

#[derive(Default)]
pub struct Files {
    /// off for the jobs that list no files (deletions, archives)
    pub on: bool,
    at: HashMap<PathBuf, u32>,
    /// the files under a folder: they follow each other
    trees: HashMap<PathBuf, Range<u32>>,
    more: u64,
    add: Vec<(String, u64)>,
    set: Vec<(u32, FileState)>,
    named: Vec<(u32, String)>,
    told: u64,
}

impl Files {
    pub fn new(on: bool) -> Files {
        Files { on, ..Files::default() }
    }

    pub fn count(&self) -> u32 {
        self.at.len() as u32
    }

    pub fn add(&mut self, path: &Path, size: u64, shown: impl FnOnce() -> String) {
        if !self.on {
            return;
        }
        if self.at.len() >= MAX_FILES {
            self.more += 1;
        } else {
            let place = self.count();
            // one met twice keeps its place: the next would be another file's
            if let Entry::Vacant(e) = self.at.entry(path.to_path_buf()) {
                e.insert(place);
                self.add.push((shown(), size));
            }
        }
    }

    /// The scan leaves the folder `dir`, entered when the list was `start` long.
    pub fn leave(&mut self, dir: &Path, start: u32) {
        if self.count() > start {
            self.trees.insert(dir.to_path_buf(), start..self.count());
        }
    }

    /// The place of a file, or of those under a folder.
    pub fn under(&self, path: &Path) -> Range<u32> {
        match self.at.get(path) {
            Some(&i) => i..i + 1,
            None => self.trees.get(path).cloned().unwrap_or(0..0),
        }
    }

    pub fn set(&mut self, path: &Path, state: FileState) {
        let range = self.under(path);
        self.set.extend(range.map(|i| (i, state)));
    }

    /// The name a file got, when not its own.
    pub fn named(&mut self, path: &Path, to: &str) {
        if let Some(&i) = self.at.get(path) {
            self.named.push((i, to.to_string()));
        }
    }

    /// What there is to tell since the last time.
    pub fn news(&mut self) -> Option<Event> {
        if self.add.is_empty() && self.set.is_empty() && self.named.is_empty() && self.more == self.told {
            return None;
        }
        self.told = self.more;
        Some(Event::Files { add: std::mem::take(&mut self.add), set: std::mem::take(&mut self.set), more: self.more, named: std::mem::take(&mut self.named) })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folders_are_the_files_under_them() {
        let mut f = Files::new(true);
        f.add(Path::new("/a"), 1, || "a".into());
        let start = f.count();
        f.add(Path::new("/d/b"), 1, || "d/b".into());
        f.add(Path::new("/d/c"), 1, || "d/c".into());
        f.leave(Path::new("/d"), start);
        assert_eq!((f.under(Path::new("/a")), f.under(Path::new("/d")), f.under(Path::new("/x"))), (0..1, 1..3, 0..0));
        f.set(Path::new("/d"), FileState::Done);
        assert!(matches!(f.news(), Some(Event::Files { add, set, more: 0, .. }) if add.len() == 3 && set.len() == 2));
        assert!(f.news().is_none());
        // met twice: its place stays its own
        f.add(Path::new("/a"), 1, || "a".into());
        f.add(Path::new("/e"), 1, || "e".into());
        assert_eq!((f.under(Path::new("/a")), f.under(Path::new("/e"))), (0..1, 3..4));
    }
}
