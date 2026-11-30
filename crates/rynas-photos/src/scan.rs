//! The discover stage: a walk of a library from its root's descriptor (links never
//! followed, never into another filesystem), then the difference with the index applied in
//! one transaction: new and changed files get `meta` and `hash` jobs, a file renamed inside
//! the library keeps its id, files gone are removed — only after a complete walk.

use std::collections::HashMap;
use std::io;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};
use std::sync::atomic::{AtomicBool, Ordering};

use rusqlite::{Connection, OptionalExtension, params};

use crate::fsafe;

/// Folders this deep are not walked (and count as not read).
const MAX_DEPTH: usize = 64;

/// What a file is, by its extension.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Media {
    Photo,
    /// A camera RAW (a photo, stacked under its JPEG when there is one).
    Raw,
    Video,
}

impl Media {
    /// The asset kind stored at discovery (`live` comes from the stacks).
    pub fn kind(self) -> &'static str {
        match self {
            Media::Photo | Media::Raw => "photo",
            Media::Video => "video",
        }
    }
}

/// The lower-case extension of a file name.
pub fn ext(name: &str) -> Option<String> {
    let (stem, e) = name.rsplit_once('.')?;
    (!stem.is_empty() && !e.is_empty()).then(|| e.to_ascii_lowercase())
}

/// Photos and videos by extension; anything else is not indexed.
pub fn media(name: &str) -> Option<Media> {
    Some(match ext(name)?.as_str() {
        "jpg" | "jpeg" | "png" | "webp" | "gif" | "tif" | "tiff" | "heic" | "heif" | "avif" => Media::Photo,
        "dng" | "cr2" | "cr3" | "nef" | "arw" | "orf" | "rw2" | "raf" | "srw" | "pef" => Media::Raw,
        "mp4" | "mov" | "m4v" | "3gp" | "mkv" | "avi" | "mts" | "m2ts" | "webm" => Media::Video,
        _ => return None,
    })
}

/// Names never walked: hidden ones, other NAS systems' thumbnails, snapshots and recycle bins.
pub fn skipped(name: &[u8]) -> bool {
    // hidden names, every `@…` (a NAS's own folders: `@eaDir`, `@Recycle`, `@__thumb`...), the
    // snapshot and recycle folders of shares
    name.starts_with(b".") || name.starts_with(b"@") || matches!(name, b"#snapshot" | b"#recycle" | b"lost+found")
}

/// A media file found by the walk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Found {
    pub rel: String,
    pub dev: u64,
    pub ino: u64,
    pub size: u64,
    pub mtime: i64,
}

/// The result of a walk.
#[derive(Debug, Default)]
pub struct Walk {
    pub files: Vec<Found>,
    /// Folders (relative, `""` for the root) that could not be read entirely: nothing below
    /// them is removed from the index.
    pub failed: Vec<String>,
}

/// The walk stopped because the daemon is stopping: nothing may be applied.
#[derive(Debug)]
pub struct Stopped;

/// Walks the library at `root`. `stop` ends it early.
pub fn walk(root: BorrowedFd, stop: &AtomicBool) -> Result<Walk, Stopped> {
    let mut out = Walk::default();
    let dev = match fsafe::fstat(root) {
        Ok(st) => st.st_dev,
        Err(_) => {
            out.failed.push(String::new());
            return Ok(out);
        }
    };
    // the walk owns a duplicate: fdopendir takes the descriptor it reads
    match root.try_clone_to_owned() {
        Ok(fd) => walk_dir(fd, "", dev as u64, 0, &mut out, stop)?,
        Err(_) => out.failed.push(String::new()),
    }
    Ok(out)
}

fn join(rel: &str, name: &str) -> String {
    if rel.is_empty() { name.to_string() } else { format!("{rel}/{name}") }
}

#[allow(clippy::unnecessary_cast)] // the `stat` fields are narrower on some targets
fn walk_dir(fd: OwnedFd, rel: &str, dev: u64, depth: usize, out: &mut Walk, stop: &AtomicBool) -> Result<(), Stopped> {
    if stop.load(Ordering::Relaxed) {
        return Err(Stopped);
    }
    let mut dir = match nix::dir::Dir::from_fd(fd) {
        Ok(d) => d,
        Err(_) => {
            out.failed.push(rel.to_string());
            return Ok(());
        }
    };
    let mut entries = Vec::new();
    for e in dir.iter() {
        match e {
            Ok(e) => {
                let name = e.file_name().to_bytes();
                if name == b"." || name == b".." || skipped(name) {
                    continue;
                }
                entries.push((name.to_vec(), e.file_type()));
            }
            Err(_) => {
                // a folder read halfway: what was seen stays, nothing below is removed
                out.failed.push(rel.to_string());
                break;
            }
        }
    }
    let dfd = dir.as_fd().as_raw_fd();
    for (name, ty) in entries {
        // names the index cannot hold (not UTF-8) are left out
        let Ok(s) = std::str::from_utf8(&name) else {
            tracing::debug!("not UTF-8, skipped: {}", String::from_utf8_lossy(&name));
            continue;
        };
        use nix::dir::Type;
        let is_dir = match ty {
            Some(Type::Symlink) => continue,
            Some(Type::Directory) => true,
            Some(Type::File) => false,
            Some(_) => continue,
            // the filesystem does not say: ask (a link is reported as itself)
            None => match fsafe::lstat_at(dfd, &name) {
                Ok(st) if fsafe::is_dir(&st) => true,
                Ok(st) if fsafe::is_file(&st) => false,
                _ => continue,
            },
        };
        if is_dir {
            let child = join(rel, s);
            if depth + 1 >= MAX_DEPTH {
                out.failed.push(child);
                continue;
            }
            match fsafe::openat(dfd, &name, libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW) {
                Ok(cfd) => match fsafe::fstat(cfd.as_fd()) {
                    // another filesystem mounted inside: not this library
                    Ok(st) if st.st_dev as u64 != dev => {}
                    Ok(_) => walk_dir(cfd, &child, dev, depth + 1, out, stop)?,
                    Err(_) => out.failed.push(child),
                },
                // replaced by a link or a file since the listing: not a folder any more
                Err(e) if matches!(e.raw_os_error(), Some(libc::ELOOP) | Some(libc::ENOTDIR) | Some(libc::ENOENT)) => {}
                Err(_) => out.failed.push(child),
            }
        } else if media(s).is_some() {
            match fsafe::lstat_at(dfd, &name) {
                Ok(st) if fsafe::is_file(&st) && st.st_dev as u64 == dev => out.files.push(Found {
                    rel: join(rel, s),
                    dev: st.st_dev as u64,
                    ino: st.st_ino as u64,
                    size: st.st_size as u64,
                    mtime: st.st_mtime as i64,
                }),
                Ok(_) => {}
                Err(e) if e.raw_os_error() == Some(libc::ENOENT) => {}
                Err(_) => out.failed.push(rel.to_string()),
            }
        }
    }
    Ok(())
}

/// What applying a walk changed.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Applied {
    pub added: usize,
    pub changed: usize,
    pub renamed: usize,
    pub removed: usize,
}

/// Queues (or queues again) the jobs of a new or changed asset.
pub(crate) fn queue_jobs(c: &Connection, asset: i64) -> rusqlite::Result<()> {
    let mut st = c.prepare_cached(
        "INSERT INTO job (kind, asset_id) VALUES (?1, ?2)
         ON CONFLICT (asset_id, kind) DO UPDATE SET state = 'queued', attempts = 0, not_before = 0",
    )?;
    st.execute(params!["meta", asset])?;
    st.execute(params!["hash", asset])?;
    Ok(())
}

fn under(rel: &str, failed: &[String]) -> bool {
    failed.iter().any(|f| f.is_empty() || (rel.len() > f.len() && rel.starts_with(f.as_str()) && rel.as_bytes()[f.len()] == b'/'))
}

/// Applies a complete walk of `library` made from `root`. Nothing happens when the library
/// is gone or its root changed meanwhile (`None`).
pub fn apply(c: &mut Connection, library: i64, root: &str, walk: &Walk) -> Result<Option<Applied>, String> {
    let tx = c.transaction().map_err(|e| e.to_string())?;
    let now_root: Option<Option<String>> =
        tx.query_row("SELECT root FROM library WHERE id = ?1", params![library], |r| r.get(0)).optional().map_err(|e| e.to_string())?;
    if now_root.flatten().as_deref() != Some(root) {
        return Ok(None);
    }
    // what the index holds: rel_path -> (id, dev, ino, size, mtime)
    let mut known: HashMap<String, (i64, u64, u64, u64, i64)> = HashMap::new();
    {
        let mut st = tx.prepare("SELECT id, rel_path, dev, ino, size, mtime FROM asset WHERE library_id = ?1").map_err(|e| e.to_string())?;
        let rows = st
            .query_map(params![library], |r| {
                Ok((r.get::<_, String>(1)?, (r.get::<_, i64>(0)?, r.get::<_, i64>(2)? as u64, r.get::<_, i64>(3)? as u64, r.get::<_, i64>(4)? as u64, r.get::<_, i64>(5)?)))
            })
            .map_err(|e| e.to_string())?;
        for row in rows {
            let (k, v) = row.map_err(|e| e.to_string())?;
            known.insert(k, v);
        }
    }
    let mut out = Applied::default();
    let mut fresh = Vec::new();
    {
        let mut update = tx
            .prepare("UPDATE asset SET dev = ?2, ino = ?3, size = ?4, mtime = ?5, hash_b3 = NULL WHERE id = ?1")
            .map_err(|e| e.to_string())?;
        for f in &walk.files {
            match known.remove(&f.rel) {
                Some((_, dev, ino, size, mtime)) if (dev, ino, size, mtime) == (f.dev, f.ino, f.size, f.mtime) => {}
                Some((id, ..)) => {
                    update.execute(params![id, f.dev as i64, f.ino as i64, f.size as i64, f.mtime]).map_err(|e| e.to_string())?;
                    queue_jobs(&tx, id).map_err(|e| e.to_string())?;
                    out.changed += 1;
                }
                None => fresh.push(f),
            }
        }
    }
    // the rows left in `known` were not seen: a new file with the same inode, size and
    // modification time is the same file renamed
    let mut by_inode: HashMap<(u64, u64), (String, i64, u64, i64)> = HashMap::new();
    for (rel, (id, dev, ino, size, mtime)) in &known {
        by_inode.insert((*dev, *ino), (rel.clone(), *id, *size, *mtime));
    }
    {
        let mut rename = tx.prepare("UPDATE asset SET rel_path = ?2 WHERE id = ?1").map_err(|e| e.to_string())?;
        let mut insert = tx
            .prepare("INSERT INTO asset (library_id, rel_path, dev, ino, size, mtime, kind) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)")
            .map_err(|e| e.to_string())?;
        for f in fresh {
            let moved = by_inode.get(&(f.dev, f.ino)).filter(|(_, _, size, mtime)| (*size, *mtime) == (f.size, f.mtime)).cloned();
            if let Some((old, id, ..)) = moved {
                rename.execute(params![id, f.rel]).map_err(|e| e.to_string())?;
                known.remove(&old);
                by_inode.remove(&(f.dev, f.ino));
                out.renamed += 1;
                continue;
            }
            let kind = media(&f.rel).map_or("photo", Media::kind);
            insert.execute(params![library, f.rel, f.dev as i64, f.ino as i64, f.size as i64, f.mtime, kind]).map_err(|e| e.to_string())?;
            queue_jobs(&tx, tx.last_insert_rowid()).map_err(|e| e.to_string())?;
            out.added += 1;
        }
        let mut delete = tx.prepare("DELETE FROM asset WHERE id = ?1").map_err(|e| e.to_string())?;
        for (rel, (id, ..)) in &known {
            if !under(rel, &walk.failed) {
                delete.execute(params![id]).map_err(|e| e.to_string())?;
                out.removed += 1;
            }
        }
    }
    let dirty = out != Applied::default();
    // a walk with unread folders is not a complete scan: it runs again at the next start
    let scanned: Option<&str> = walk.failed.is_empty().then_some(root);
    tx.execute(
        "UPDATE library SET scanned_root = COALESCE(?2, scanned_root), stacks_dirty = MAX(stacks_dirty, ?3) WHERE id = ?1",
        params![library, scanned, dirty as i64],
    )
    .map_err(|e| e.to_string())?;
    tx.commit().map_err(|e| e.to_string())?;
    Ok(Some(out))
}

/// Opens `root` and walks it.
pub fn walk_root(root: &str, stop: &AtomicBool) -> io::Result<Result<Walk, Stopped>> {
    let fd = fsafe::open_root(std::path::Path::new(root))?;
    Ok(walk(fd.as_fd(), stop))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn rels(w: &Walk) -> Vec<String> {
        let mut v: Vec<String> = w.files.iter().map(|f| f.rel.clone()).collect();
        v.sort();
        v
    }

    #[test]
    fn media_and_skips() {
        assert_eq!(media("IMG_1.JPG"), Some(Media::Photo));
        assert_eq!(media("a.b.HeIc"), Some(Media::Photo));
        assert_eq!(media("x.CR3"), Some(Media::Raw));
        assert_eq!(media("v.MTS"), Some(Media::Video));
        assert_eq!(media("notes.txt"), None);
        assert_eq!(media(".jpg"), None);
        assert_eq!(media("jpg"), None);
        for n in [&b".hidden"[..], b"@eaDir", b"#snapshot", b"#recycle", b"@Recycle", b".@__thumb", b"lost+found"] {
            assert!(skipped(n), "{}", String::from_utf8_lossy(n));
        }
        assert!(!skipped(b"2024"));
    }

    #[test]
    fn walks_without_leaving_the_root() {
        let d = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        fs::write(outside.path().join("secret.jpg"), b"s").unwrap();
        let r = d.path();
        fs::create_dir_all(r.join("2024/01/deep")).unwrap();
        fs::create_dir_all(r.join(".hidden")).unwrap();
        fs::create_dir_all(r.join("@eaDir/a.jpg")).unwrap();
        fs::create_dir_all(r.join("#recycle")).unwrap();
        fs::write(r.join("2024/01/a.jpg"), b"a").unwrap();
        fs::write(r.join("2024/01/deep/b.MOV"), b"bb").unwrap();
        fs::write(r.join("2024/notes.txt"), b"n").unwrap();
        fs::write(r.join(".hidden/h.jpg"), b"h").unwrap();
        fs::write(r.join("@eaDir/a.jpg/SYNOPHOTO_THUMB_M.jpg"), b"t").unwrap();
        fs::write(r.join("#recycle/r.jpg"), b"r").unwrap();
        fs::write(r.join(".x.jpg"), b"x").unwrap();
        std::os::unix::fs::symlink(outside.path(), r.join("out")).unwrap();
        std::os::unix::fs::symlink(outside.path().join("secret.jpg"), r.join("link.jpg")).unwrap();
        let stop = AtomicBool::new(false);
        let w = walk_root(r.to_str().unwrap(), &stop).unwrap().unwrap();
        assert_eq!(rels(&w), ["2024/01/a.jpg", "2024/01/deep/b.MOV"]);
        assert!(w.failed.is_empty(), "{:?}", w.failed);
        // a stop request ends the walk without a result
        stop.store(true, Ordering::Relaxed);
        assert!(walk_root(r.to_str().unwrap(), &stop).unwrap().is_err());
    }

    fn count(c: &Connection, sql: &str) -> i64 {
        c.query_row(sql, [], |r| r.get(0)).unwrap()
    }

    #[test]
    fn applies_changes_renames_and_removals() {
        let d = tempfile::tempdir().unwrap();
        let mut c = crate::db::open(&d.path().join("index.db")).unwrap();
        let lib = crate::db::add_personal(&c, "alice", "/p").unwrap() as i64;
        let f = |rel: &str, ino: u64, size: u64| Found { rel: rel.into(), dev: 1, ino, size, mtime: 100 };
        let w1 = Walk { files: vec![f("a.jpg", 1, 10), f("b.jpg", 2, 20), f("x/c.mov", 3, 30), f("y/d.jpg", 4, 40)], failed: vec![] };
        let a = apply(&mut c, lib, "/p", &w1).unwrap().unwrap();
        assert_eq!(a, Applied { added: 4, ..Default::default() });
        assert_eq!(count(&c, "SELECT COUNT(*) FROM job WHERE state = 'queued'"), 8);
        assert_eq!(count(&c, "SELECT COUNT(*) FROM asset WHERE kind = 'video'"), 1);
        let b_id = count(&c, "SELECT id FROM asset WHERE rel_path = 'b.jpg'");
        c.execute("DELETE FROM job", []).unwrap();
        c.execute("UPDATE library SET stacks_dirty = 0", []).unwrap();

        // unchanged: no work
        assert_eq!(apply(&mut c, lib, "/p", &w1).unwrap().unwrap(), Applied::default());
        assert_eq!(count(&c, "SELECT COUNT(*) FROM job"), 0);
        assert_eq!(count(&c, "SELECT stacks_dirty FROM library"), 0);

        // a changed, b renamed, c deleted, d under an unreadable folder: kept
        let w2 = Walk { files: vec![f("a.jpg", 1, 11), f("z/b2.jpg", 2, 20)], failed: vec!["y".into()] };
        let a = apply(&mut c, lib, "/p", &w2).unwrap().unwrap();
        assert_eq!(a, Applied { changed: 1, renamed: 1, removed: 1, added: 0 });
        assert_eq!(count(&c, "SELECT id FROM asset WHERE rel_path = 'z/b2.jpg'"), b_id, "renamed keeps its id");
        assert_eq!(count(&c, "SELECT COUNT(*) FROM asset WHERE rel_path = 'y/d.jpg'"), 1);
        assert_eq!(count(&c, "SELECT COUNT(*) FROM asset WHERE rel_path = 'x/c.mov'"), 0);
        assert_eq!(count(&c, "SELECT COUNT(*) FROM job"), 2, "the changed file only");
        assert_eq!(count(&c, "SELECT stacks_dirty FROM library"), 1);
        // the root changed meanwhile: nothing applied
        assert!(apply(&mut c, lib, "/other", &w2).unwrap().is_none());
        // a complete walk removes what is gone and marks the root scanned
        let w3 = Walk { files: vec![f("a.jpg", 1, 11)], failed: vec![] };
        let a = apply(&mut c, lib, "/p", &w3).unwrap().unwrap();
        assert_eq!(a.removed, 2);
        let scanned: String = c.query_row("SELECT scanned_root FROM library", [], |r| r.get(0)).unwrap();
        assert_eq!(scanned, "/p");
    }

    #[test]
    fn under_failed_folders() {
        let failed = vec!["a/b".to_string()];
        assert!(under("a/b/c.jpg", &failed));
        assert!(!under("a/bc.jpg", &failed));
        assert!(!under("a/b", &failed));
        assert!(under("x.jpg", &[String::new()]));
    }
}
