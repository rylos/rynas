//! The advanced search (Ctrl+Alt+F of the interface): the name by words, wildcards or a
//! regular expression, text inside files, a size and a date range, a type, folders to
//! skip. Walked like the plain search ([`crate::fsops::search`]): breadth first, as the
//! user inside the jail, bounded by a number of hits and a time budget, so a client that
//! goes away (the worker is killed with its connection) or a huge tree never runs long.
//! Text is looked for only in files that are not binary (a NUL in their first block) and
//! not larger than the limit asked for; ASCII letters match in either case.

use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, UNIX_EPOCH};

use crate::fsops::{self, Hit, Pattern, SearchResult};
use crate::wire::{ApiError, Request};

/// The largest file read for text, whatever the request asks (MiB).
pub const MAX_TEXT_MB: u64 = 1024;
/// Folder names to skip, at most.
const MAX_SKIP: usize = 64;
/// The longest name pattern or text accepted (characters).
const MAX_QUERY: usize = 1000;
/// How much is read at once when looking for text.
const CHUNK: usize = 64 * 1024;

enum Name {
    Any,
    Pattern(Pattern),
    Regex(regex_lite::Regex),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    Any,
    File,
    Dir,
    Image,
    Video,
    Audio,
    Document,
    Archive,
}

/// What the advanced search looks for (see the module).
pub struct Find {
    name: Name,
    /// the text, its ASCII letters in lower case
    text: Option<Vec<u8>>,
    max_text_bytes: u64,
    min_size: Option<u64>,
    max_size: Option<u64>,
    after: Option<i64>,
    before: Option<i64>,
    kind: Kind,
    /// folder names (lower case) or wildcard patterns not walked into
    skip: Vec<Pattern>,
}

impl Find {
    /// From the parameters of the `find` route: `name`, `mode` (words, glob, regex), `text`,
    /// `max_mb`, `min`, `max` (bytes), `after`, `before` (seconds since 1970), `type`, `skip`
    /// (folder names, one per line).
    pub fn from_request(req: &Request) -> Result<Self, ApiError> {
        let num = |k: &str| -> Result<Option<u64>, ApiError> {
            match req.param(k).map(str::trim).filter(|v| !v.is_empty()) {
                None => Ok(None),
                Some(v) => v.parse().map(Some).map_err(|_| ApiError::invalid(k, t!("not a number"))),
            }
        };
        let time = |k: &str| -> Result<Option<i64>, ApiError> {
            match req.param(k).map(str::trim).filter(|v| !v.is_empty()) {
                None => Ok(None),
                Some(v) => v.parse().map(Some).map_err(|_| ApiError::invalid(k, t!("not a date"))),
            }
        };
        let query = req.param("name").unwrap_or("").trim();
        if query.chars().count() > MAX_QUERY {
            return Err(ApiError::invalid("name", t!("the name to look for is too long")));
        }
        let name = match (query, req.param("mode").unwrap_or("words")) {
            ("", _) => Name::Any,
            (q, "regex") => Name::Regex(
                regex_lite::RegexBuilder::new(q)
                    .case_insensitive(true)
                    .size_limit(1 << 20)
                    .nest_limit(64)
                    .build()
                    .map_err(|_| ApiError::invalid("name", t!("invalid regular expression")))?,
            ),
            (q, "glob") => Name::Pattern(Pattern::glob(q)),
            (q, _) => Name::Pattern(Pattern::new(q)),
        };
        let text = req.param("text").filter(|s| !s.is_empty());
        if text.is_some_and(|s| s.chars().count() > MAX_QUERY) {
            return Err(ApiError::invalid("text", t!("the text to look for is too long")));
        }
        let kind = match req.param("type").unwrap_or("") {
            "" | "any" => Kind::Any,
            "file" => Kind::File,
            "dir" => Kind::Dir,
            "image" => Kind::Image,
            "video" => Kind::Video,
            "audio" => Kind::Audio,
            "doc" => Kind::Document,
            "archive" => Kind::Archive,
            _ => return Err(ApiError::invalid("type", t!("unknown type"))),
        };
        let skip: Vec<Pattern> = req.param("skip").unwrap_or("").lines().map(str::trim).filter(|s| !s.is_empty()).take(MAX_SKIP).map(Pattern::glob).collect();
        let find = Self {
            name,
            text: text.map(|s| s.as_bytes().to_ascii_lowercase()),
            max_text_bytes: num("max_mb")?.unwrap_or(10).clamp(1, MAX_TEXT_MB) << 20,
            min_size: num("min")?,
            max_size: num("max")?,
            after: time("after")?,
            before: time("before")?,
            kind,
            skip,
        };
        if matches!(find.name, Name::Any) && find.text.is_none() && find.min_size.is_none() && find.max_size.is_none() && find.after.is_none() && find.before.is_none() && find.kind == Kind::Any {
            return Err(ApiError::invalid("name", t!("say what to look for")));
        }
        Ok(find)
    }

    fn name_matches(&self, name: &str) -> bool {
        match &self.name {
            Name::Any => true,
            Name::Pattern(p) => p.matches(name),
            Name::Regex(r) => r.is_match(name),
        }
    }

    fn kind_matches(&self, name: &str, dir: bool) -> bool {
        let ext = name.rsplit_once('.').map_or(String::new(), |(_, e)| e.to_ascii_lowercase());
        let is = |list: &[&str]| !dir && list.contains(&ext.as_str());
        match self.kind {
            Kind::Any => true,
            Kind::File => !dir,
            Kind::Dir => dir,
            Kind::Image => is(&["jpg", "jpeg", "png", "gif", "webp", "heic", "heif", "avif", "bmp", "tif", "tiff", "svg", "raw", "cr2", "cr3", "nef", "arw", "dng", "orf", "rw2", "jxl"]),
            Kind::Video => is(&["mp4", "m4v", "mov", "mkv", "webm", "avi", "wmv", "flv", "mpg", "mpeg", "ts", "m2ts", "mts", "3gp", "ogv"]),
            Kind::Audio => is(&["mp3", "m4a", "aac", "flac", "wav", "ogg", "opus", "wma", "aiff", "aif", "alac", "ape", "dsf"]),
            Kind::Document => is(&["pdf", "doc", "docx", "odt", "rtf", "txt", "md", "xls", "xlsx", "ods", "csv", "ppt", "pptx", "odp", "epub", "html", "htm"]),
            Kind::Archive => is(&["zip", "7z", "rar", "tar", "gz", "tgz", "bz2", "xz", "zst", "iso"]),
        }
    }

    /// Whether an item passes every test but the text; `meta` is its own (links not followed).
    fn passes(&self, name: &str, meta: &fs::Metadata) -> bool {
        let dir = meta.is_dir();
        if !self.name_matches(name) || !self.kind_matches(name, dir) {
            return false;
        }
        // sizes say nothing about a folder: a size range finds files only, as text does
        if (self.min_size.is_some() || self.max_size.is_some() || self.text.is_some()) && dir {
            return false;
        }
        if self.min_size.is_some_and(|m| meta.len() < m) || self.max_size.is_some_and(|m| meta.len() > m) {
            return false;
        }
        let mtime = meta.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map_or(0, |d| d.as_secs() as i64);
        !(self.after.is_some_and(|a| mtime < a) || self.before.is_some_and(|b| mtime > b))
    }

    fn skipped(&self, name: &str) -> bool {
        self.skip.iter().any(|p| p.matches(name))
    }
}

/// Whether the file holds `needle` (ASCII letters in lower case): read in blocks, a binary
/// file (a NUL in the first block) or one past the limit never; `false` once `deadline` passes.
fn holds(path: &Path, size: u64, find: &Find, needle: &[u8], deadline: Instant) -> bool {
    if size > find.max_text_bytes || size < needle.len() as u64 {
        return false;
    }
    let Ok(mut file) = crate::confine::open(path) else { return false };
    let keep = needle.len().saturating_sub(1);
    let mut buf = vec![0u8; CHUNK + keep];
    let mut have = 0usize;
    let mut first = true;
    loop {
        if Instant::now() > deadline {
            return false;
        }
        let n = match file.read(&mut buf[have..]) {
            Ok(0) => return false,
            Ok(n) => n,
            Err(_) => return false,
        };
        if first && buf[have..have + n].contains(&0) {
            return false;
        }
        first = false;
        buf[have..have + n].make_ascii_lowercase();
        let end = have + n;
        if buf[..end].windows(needle.len()).any(|w| w == needle) {
            return true;
        }
        // the last bytes stay: a match may cross into the next block
        let tail = end.saturating_sub(keep);
        buf.copy_within(tail..end, 0);
        have = end - tail;
    }
}

/// Walks below `root` breadth first, the hits with their folder relative to `root` (the
/// shape of the plain search's answer).
pub fn run(root: &Path, find: &Find, limit: usize, budget: Duration) -> SearchResult {
    let deadline = Instant::now() + budget;
    let mut hits = Vec::new();
    let mut scanned = 0u64;
    let mut queue = std::collections::VecDeque::from([PathBuf::new()]);
    while let Some(rel) = queue.pop_front() {
        let Ok(rd) = crate::confine::read_dir(&root.join(&rel)) else { continue };
        for item in rd.flatten() {
            if (scanned.is_multiple_of(64) && Instant::now() > deadline) || hits.len() >= limit {
                return SearchResult::new(hits, scanned, true);
            }
            let name = item.file_name().to_string_lossy().into_owned();
            if fsops::is_system_name(&name) || name == crate::shares::RECYCLE || name == "#snapshot" {
                continue;
            }
            scanned += 1;
            let Ok(kind) = item.file_type() else { continue };
            if kind.is_dir() && !find.skipped(&name) {
                queue.push_back(rel.join(&name));
            }
            let Ok(meta) = fs::symlink_metadata(item.path()) else { continue };
            if !find.passes(&name, &meta) {
                continue;
            }
            // text only in a real file (a link is not followed out of where it points)
            if let Some(needle) = &find.text
                && !(kind.is_file() && holds(&item.path(), meta.len(), find, needle, deadline))
            {
                continue;
            }
            hits.push(Hit { dir: rel.to_string_lossy().into_owned(), entry: fsops::entry(&item.path(), name, &meta) });
        }
    }
    // a deadline passed inside the last file read is a partial answer too
    let partial = Instant::now() > deadline;
    SearchResult::new(hits, scanned, partial)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn find(q: &[(&str, &str)]) -> Result<Find, ApiError> {
        let query = q.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        Find::from_request(&Request::in_memory("GET", "find", query, Vec::new()))
    }

    fn names(root: &Path, f: &Find) -> Vec<String> {
        let mut v: Vec<String> = run(root, f, 100, Duration::from_secs(10)).hits.into_iter().map(|h| if h.dir.is_empty() { h.entry.name } else { format!("{}/{}", h.dir, h.entry.name) }).collect();
        v.sort();
        v
    }

    fn tree() -> tempfile::TempDir {
        let t = tempfile::tempdir().unwrap();
        let p = t.path();
        fs::create_dir_all(p.join("docs/node_modules")).unwrap();
        fs::write(p.join("docs/Report 2026.txt"), "The quarterly REPORT says hello").unwrap();
        fs::write(p.join("docs/notes.md"), "nothing here").unwrap();
        fs::write(p.join("docs/node_modules/hello.txt"), "hello").unwrap();
        fs::write(p.join("blob.bin"), b"hello\0world").unwrap();
        fs::write(p.join("big.txt"), vec![b'a'; 3 << 20]).unwrap();
        // a match that crosses two blocks
        let mut cross = vec![b'x'; CHUNK - 3];
        cross.extend_from_slice(b"needle");
        fs::write(p.join("cross.log"), cross).unwrap();
        t
    }

    #[test]
    fn names_by_words_wildcards_and_regex() {
        let t = tree();
        assert_eq!(names(t.path(), &find(&[("name", "report")]).unwrap()), ["docs/Report 2026.txt"]);
        assert_eq!(names(t.path(), &find(&[("name", "*.md"), ("mode", "glob")]).unwrap()), ["docs/notes.md"]);
        // a wildcard pattern without wildcards is the whole name
        assert!(names(t.path(), &find(&[("name", "notes"), ("mode", "glob")]).unwrap()).is_empty());
        assert_eq!(names(t.path(), &find(&[("name", r"^report \d{4}"), ("mode", "regex")]).unwrap()), ["docs/Report 2026.txt"]);
        assert_eq!(find(&[("name", "(["), ("mode", "regex")]).err().unwrap().code, rynas_api_types::error_codes::INVALID_VALUE);
        assert!(find(&[]).is_err());
    }

    #[test]
    fn text_inside_files_skips_binaries_big_files_and_skipped_folders() {
        let t = tree();
        let f = find(&[("text", "Hello"), ("skip", "node_modules")]).unwrap();
        assert_eq!(names(t.path(), &f), ["docs/Report 2026.txt"]);
        let f = find(&[("text", "hello")]).unwrap();
        assert_eq!(names(t.path(), &f), ["docs/Report 2026.txt", "docs/node_modules/hello.txt"]);
        assert_eq!(names(t.path(), &find(&[("text", "NEEDLE")]).unwrap()), ["cross.log"]);
        assert!(names(t.path(), &find(&[("text", "aaaa"), ("max_mb", "2")]).unwrap()).is_empty());
        assert_eq!(names(t.path(), &find(&[("text", "aaaa"), ("max_mb", "4")]).unwrap()), ["big.txt"]);
    }

    #[test]
    fn sizes_dates_and_types() {
        let t = tree();
        assert_eq!(names(t.path(), &find(&[("min", "1048576")]).unwrap()), ["big.txt"]);
        assert_eq!(names(t.path(), &find(&[("type", "dir")]).unwrap()), ["docs", "docs/node_modules"]);
        assert_eq!(names(t.path(), &find(&[("type", "doc"), ("name", "notes")]).unwrap()), ["docs/notes.md"]);
        assert!(names(t.path(), &find(&[("after", "4102444800")]).unwrap()).is_empty());
        assert_eq!(names(t.path(), &find(&[("before", "4102444800"), ("name", "blob")]).unwrap()), ["blob.bin"]);
    }
}
