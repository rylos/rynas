//! What the engine leaves out without failing.
//!
//! `rustic_core` goes on past a file it cannot read (a disk or checksum error, a refused
//! open) and past an owner or an ACL it cannot restore, and says so only through the `log`
//! crate. Nobody listened: a version without the file looked as good as the others, and the
//! retention would in time remove the last one that holds it. The logger here keeps those
//! lines for the operation to report.

use std::sync::Mutex;

/// Texts kept of each kind; the rest is only counted.
const SAMPLES: usize = 5;

/// Items of one kind: how many, and the first ones.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Skipped {
    pub count: u64,
    pub samples: Vec<String>,
}

impl Skipped {
    const fn new() -> Self {
        Skipped { count: 0, samples: Vec::new() }
    }

    fn add(&mut self, text: String) {
        self.count += 1;
        if self.samples.len() < SAMPLES {
            self.samples.push(text);
        }
    }
}

/// Files and folders a backup could not read.
static UNREAD: Mutex<Skipped> = Mutex::new(Skipped::new());
/// Files that went away between the listing and the read (a source read live): no error.
static VANISHED: Mutex<Skipped> = Mutex::new(Skipped::new());
/// Restored entries without all of their owner, mode, attributes or times.
static METADATA: Mutex<Skipped> = Mutex::new(Skipped::new());

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Unread,
    Vanished,
    Metadata,
}

/// What a line of the engine says, `None` for one that loses nothing.
fn kind_of(target: &str, text: &str) -> Option<Kind> {
    // the walk that only sums the sizes (`backend::ignore`) meets the same errors: the
    // archiver's own lines are the ones that count
    if target == "rustic_core::archiver" && text.starts_with("ignoring error") {
        return Some(if text.contains("(os error 2)") { Kind::Vanished } else { Kind::Unread });
    }
    (target == "rustic_core::commands::restore" && text.starts_with("restore ") && text.ends_with(" failed."))
        .then_some(Kind::Metadata)
}

/// `<path>: <cause>` of the engine's error text (its first quoted path and its last cause),
/// else the text on one line.
fn plain(text: &str) -> String {
    let path = text.split('`').nth(1).filter(|p| !p.is_empty());
    let cause = text.rsplit_once("caused by: ").map(|(_, c)| c.trim());
    let t = match (path, cause) {
        (Some(p), Some(c)) => format!("{p}: {c}"),
        _ => text
            .trim_start_matches("ignoring error: ")
            .trim_start_matches("Error: ")
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" "),
    };
    t.chars().take(300).collect()
}

struct EngineLog;

impl log::Log for EngineLog {
    fn enabled(&self, m: &log::Metadata) -> bool {
        m.level() <= log::Level::Warn && m.target().starts_with("rustic_core")
    }

    fn log(&self, r: &log::Record) {
        if !self.enabled(r.metadata()) {
            return;
        }
        let text = r.args().to_string();
        let slot = match kind_of(r.target(), &text) {
            Some(Kind::Unread) => &UNREAD,
            Some(Kind::Vanished) => &VANISHED,
            Some(Kind::Metadata) => &METADATA,
            None => return,
        };
        slot.lock().unwrap_or_else(|p| p.into_inner()).add(plain(&text));
    }

    fn flush(&self) {}
}

pub(crate) fn install() {
    if log::set_logger(&EngineLog).is_ok() {
        log::set_max_level(log::LevelFilter::Warn);
    }
}

fn take(slot: &Mutex<Skipped>) -> Skipped {
    std::mem::take(&mut *slot.lock().unwrap_or_else(|p| p.into_inner()))
}

/// What the backup of the source read from `read` left out since the last call: (not
/// readable, gone meanwhile), named by the path they are recorded under (`as_path`).
pub(crate) fn take_backup(read: &str, as_path: &str) -> (Skipped, Skipped) {
    let mut u = take(&UNREAD);
    if read != as_path {
        for s in &mut u.samples {
            *s = s.replace(read, as_path);
        }
    }
    (u, take(&VANISHED))
}

/// The restored entries without all of their metadata, since the last call.
pub(crate) fn take_metadata() -> Skipped {
    take(&METADATA)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn engine_lines_are_told_apart() {
        let open = "ignoring error: Error: Failed to open ReadSourceOpen at `/v/.rynas-backup/docs-0/a b.txt`\nFailed to open file at `/v/.rynas-backup/docs-0/a b.txt`. Please make sure the file exists and is accessible. (kind: related to input/output operations): caused by: Input/output error (os error 5)";
        assert_eq!(kind_of("rustic_core::archiver", open), Some(Kind::Unread));
        assert_eq!(plain(open), "/v/.rynas-backup/docs-0/a b.txt: Input/output error (os error 5)");
        let gone = open.replace("Input/output error (os error 5)", "No such file or directory (os error 2)");
        assert_eq!(kind_of("rustic_core::archiver", &gone), Some(Kind::Vanished));
        // the size walk repeats the archiver's errors
        assert_eq!(kind_of("rustic_core::backend::ignore", "ignoring error x"), None);
        assert_eq!(kind_of("rustic_core::archiver::parent", "ignoring parent node a: is no tree!"), None);
        assert_eq!(kind_of("rustic_core::commands::restore", "restore a/b: chmod failed."), Some(Kind::Metadata));
        assert_eq!(kind_of("rustic_core::commands::restore", "Note: additional entries exist in destination"), None);
        assert_eq!(plain("ignoring error: Error: no\n path"), "no path");
    }

    #[test]
    fn only_the_first_are_kept() {
        let mut s = Skipped::new();
        for i in 0..9 {
            s.add(i.to_string());
        }
        assert_eq!((s.count, s.samples.len()), (9, SAMPLES));
    }
}
