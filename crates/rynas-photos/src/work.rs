//! The indexing engine: one coordinator thread owns the writing connection to the index;
//! a pool of low-priority worker threads (half the cores, at least one) walks libraries and
//! runs the jobs (`meta`, `hash`) on files opened beneath their library's root. Nothing runs
//! on the async runtime and nothing polls: the coordinator sleeps on its channel, with a
//! timer only while a failed job waits for its retry.
//!
//! While anything is queued or running the daemon counts as busy ([`Activity`]): the idle
//! exit starts counting when the queue drains.

use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::os::fd::{AsFd, OwnedFd};
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rusqlite::{Connection, OptionalExtension, params};

use crate::meta::Meta;
use crate::scan::{self, Walk};
use crate::server::Activity;
use crate::{fsafe, stacks, sync};

/// Attempts before a job is left failed.
const MAX_ATTEMPTS: i64 = 3;
/// Read size of the hash stage.
const HASH_BUF: usize = 1 << 20;

/// Talks to the coordinator.
#[derive(Clone)]
pub struct Handle {
    tx: Sender<Msg>,
}

impl Handle {
    /// Reads the libraries file again and applies it (in the background).
    pub fn sync(&self) {
        let _ = self.tx.send(Msg::Sync);
    }
}

enum Msg {
    Sync,
    Scanned { library: i64, root: String, walk: std::io::Result<Result<Walk, scan::Stopped>> },
    Done { job: i64, asset: i64, kind: Kind, size: i64, mtime: i64, out: Result<Out, String> },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Meta,
    Hash,
}

impl Kind {
    fn name(self) -> &'static str {
        match self {
            Kind::Meta => "meta",
            Kind::Hash => "hash",
        }
    }
}

enum Out {
    Meta(Box<Meta>),
    Hash([u8; 32]),
}

type Task = Box<dyn FnOnce() + Send>;

/// The worker threads.
struct Pool {
    tx: Sender<Task>,
    size: usize,
}

impl Pool {
    fn new(size: usize) -> Result<Self, String> {
        let (tx, rx) = mpsc::channel::<Task>();
        let rx = Arc::new(Mutex::new(rx));
        for i in 0..size {
            let rx = rx.clone();
            std::thread::Builder::new()
                .name(format!("photos-worker-{i}"))
                .spawn(move || {
                    lower_priority();
                    loop {
                        let task = rx.lock().unwrap_or_else(|e| e.into_inner()).recv();
                        match task {
                            Ok(t) => t(),
                            Err(_) => return,
                        }
                    }
                })
                .map_err(|e| e.to_string())?;
        }
        Ok(Self { tx, size })
    }

    fn run(&self, t: impl FnOnce() + Send + 'static) {
        let _ = self.tx.send(Box::new(t));
    }
}

/// This thread at the lowest CPU priority and the lowest best-effort I/O priority: Samba and
/// the interface always come first.
fn lower_priority() {
    // SAFETY: plain syscalls on the calling thread (a thread id is a process id for them)
    unsafe {
        let tid = libc::syscall(libc::SYS_gettid) as libc::id_t;
        libc::setpriority(libc::PRIO_PROCESS, tid, 19);
        // IOPRIO_WHO_PROCESS, best effort (2) level 7
        libc::syscall(libc::SYS_ioprio_set, 1, 0, (2 << 13) | 7);
    }
}

/// The pool size: half the cores, at least one.
pub fn pool_size() -> usize {
    (std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1) / 2).max(1)
}

fn now() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)
}

/// Starts the coordinator on the index at `db_path`; it syncs the libraries at once.
pub fn start(db_path: PathBuf, libraries_file: PathBuf, activity: Arc<Activity>) -> Result<Handle, String> {
    let c = crate::db::open(&db_path)?;
    let pool = Pool::new(pool_size())?;
    let (tx, rx) = mpsc::channel();
    let handle = Handle { tx: tx.clone() };
    let mut co = Coordinator {
        c,
        file: libraries_file,
        pool,
        tx,
        activity,
        busy: false,
        scanning: HashMap::new(),
        rescan: HashSet::new(),
        in_flight: 0,
        meta_in_flight: 0,
        roots: HashMap::new(),
        stop: Arc::new(AtomicBool::new(false)),
    };
    // jobs a stopped daemon left running run again
    co.c.execute("UPDATE job SET state = 'queued' WHERE state = 'running'", []).map_err(|e| e.to_string())?;
    std::thread::Builder::new().name("photos-index".into()).spawn(move || co.run(rx)).map_err(|e| e.to_string())?;
    handle.sync();
    Ok(handle)
}

struct Coordinator {
    c: Connection,
    file: PathBuf,
    pool: Pool,
    tx: Sender<Msg>,
    activity: Arc<Activity>,
    busy: bool,
    /// Libraries being walked (with the root walked), and those to walk again when that ends
    /// because their root changed meanwhile.
    scanning: HashMap<i64, String>,
    rescan: HashSet<i64>,
    in_flight: usize,
    meta_in_flight: usize,
    /// Root descriptors of the libraries with jobs running, opened once.
    roots: HashMap<i64, Arc<OwnedFd>>,
    /// Never set yet: the process ends with the daemon, and an interrupted walk applies nothing.
    stop: Arc<AtomicBool>,
}

impl Coordinator {
    fn run(&mut self, rx: Receiver<Msg>) {
        loop {
            if let Err(e) = self.fill() {
                tracing::error!("index: {e}");
            }
            let retry = self.settle();
            let first = match retry {
                Some(wait) => match rx.recv_timeout(wait) {
                    Ok(m) => m,
                    Err(RecvTimeoutError::Timeout) => continue,
                    Err(RecvTimeoutError::Disconnected) => return,
                },
                None => match rx.recv() {
                    Ok(m) => m,
                    Err(_) => return,
                },
            };
            // everything already waiting goes in one go
            let mut batch = vec![first];
            batch.extend(rx.try_iter());
            if let Err(e) = self.handle(batch) {
                tracing::error!("index: {e}");
            }
        }
    }

    /// Every message is counted even when one fails: the counts decide the idle exit.
    fn handle(&mut self, batch: Vec<Msg>) -> Result<(), String> {
        let mut done = Vec::new();
        let mut synced = false;
        let mut first_err = Ok(());
        for m in batch {
            let r = match m {
                Msg::Sync if !synced => {
                    synced = true;
                    self.sync()
                }
                Msg::Sync => Ok(()),
                Msg::Scanned { library, root, walk } => self.scanned(library, &root, walk),
                Msg::Done { job, asset, kind, size, mtime, out } => {
                    self.in_flight -= 1;
                    if kind == Kind::Meta {
                        self.meta_in_flight -= 1;
                    }
                    done.push((job, asset, kind, size, mtime, out));
                    Ok(())
                }
            };
            if first_err.is_ok() {
                first_err = r;
            }
        }
        if !done.is_empty() {
            // jobs whose result could not be written stay 'running' until the next start
            self.apply(done)?;
        }
        first_err
    }

    fn sync(&mut self) -> Result<(), String> {
        match sync::read(&self.file) {
            Ok(Some(f)) => {
                if sync::apply(&mut self.c, &f)? {
                    tracing::info!("libraries: revision {} applied ({} libraries)", f.revision, f.libraries.len());
                    // roots may have changed: open them again when needed
                    self.roots.clear();
                }
            }
            Ok(None) => tracing::info!("no libraries file: the libraries stay as they are"),
            Err(e) => tracing::warn!("libraries: {e}"),
        }
        for (id, root) in sync::to_scan(&self.c)? {
            self.scan(id, root);
        }
        Ok(())
    }

    fn scan(&mut self, library: i64, root: String) {
        if let Some(walking) = self.scanning.get(&library) {
            if *walking != root {
                self.rescan.insert(library);
            }
            return;
        }
        if let Err(e) = self.c.execute("UPDATE library SET state = 'indexing' WHERE id = ?1", params![library]) {
            tracing::warn!("library {library}: {e}");
        }
        self.scanning.insert(library, root.clone());
        let tx = self.tx.clone();
        let stop = self.stop.clone();
        self.pool.run(move || {
            let walk = scan::walk_root(&root, &stop);
            let _ = tx.send(Msg::Scanned { library, root, walk });
        });
    }

    fn scanned(&mut self, library: i64, root: &str, walk: std::io::Result<Result<Walk, scan::Stopped>>) -> Result<(), String> {
        self.scanning.remove(&library);
        match walk {
            Ok(Ok(w)) => match scan::apply(&mut self.c, library, root, &w)? {
                Some(a) => tracing::info!(
                    "library {library}: {} files, {} new, {} changed, {} renamed, {} removed{}",
                    w.files.len(),
                    a.added,
                    a.changed,
                    a.renamed,
                    a.removed,
                    if w.failed.is_empty() { String::new() } else { format!(", {} folders not readable", w.failed.len()) }
                ),
                None => tracing::info!("library {library}: changed during the walk, walked again"),
            },
            Ok(Err(scan::Stopped)) => {}
            Err(e) => {
                tracing::warn!("library {library}: {root}: {e}");
                self.c
                    .execute("UPDATE library SET state = 'missing' WHERE id = ?1 AND root = ?2", params![library, root])
                    .map_err(|e| e.to_string())?;
            }
        }
        // its root changed during the walk: walk the new one
        if self.rescan.remove(&library) {
            let now: Option<Option<String>> = self
                .c
                .query_row("SELECT root FROM library WHERE id = ?1", params![library], |r| r.get(0))
                .optional()
                .map_err(|e| e.to_string())?;
            if let Some(r) = now.flatten() {
                self.scan(library, r);
            }
        }
        Ok(())
    }

    /// Hands due jobs to the pool, the metadata first, up to twice the pool size in flight.
    fn fill(&mut self) -> Result<(), String> {
        let cap = self.pool.size * 2;
        for kind in [Kind::Meta, Kind::Hash] {
            if self.in_flight >= cap {
                return Ok(());
            }
            let rows: Vec<(i64, i64, i64, String, String, i64, i64)> = {
                let mut st = self
                    .c
                    .prepare_cached(
                        "SELECT j.id, j.asset_id, a.library_id, a.rel_path, l.root, a.size, a.mtime
                         FROM job j JOIN asset a ON a.id = j.asset_id JOIN library l ON l.id = a.library_id
                         WHERE j.state = 'queued' AND j.kind = ?1 AND j.not_before <= ?2
                           AND l.root IS NOT NULL AND l.state != 'missing'
                         ORDER BY j.id LIMIT ?3",
                    )
                    .map_err(|e| e.to_string())?;
                let rows = st
                    .query_map(params![kind.name(), now(), (cap - self.in_flight) as i64], |r| {
                        Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?))
                    })
                    .map_err(|e| e.to_string())?;
                rows.collect::<Result<_, _>>().map_err(|e| e.to_string())?
            };
            if kind == Kind::Meta && rows.is_empty() && self.meta_in_flight == 0 {
                self.stacks()?;
            }
            for (job, asset, library, rel, root, size, mtime) in rows {
                let fd = match self.root(library, &root) {
                    Some(fd) => fd,
                    None => continue,
                };
                self.c.execute("UPDATE job SET state = 'running' WHERE id = ?1", params![job]).map_err(|e| e.to_string())?;
                self.in_flight += 1;
                if kind == Kind::Meta {
                    self.meta_in_flight += 1;
                }
                let tx = self.tx.clone();
                self.pool.run(move || {
                    let out = run_job(kind, &fd, &rel, mtime);
                    let _ = tx.send(Msg::Done { job, asset, kind, size, mtime, out });
                });
            }
        }
        Ok(())
    }

    /// The root descriptor of `library`; an unreadable root makes the library missing.
    fn root(&mut self, library: i64, root: &str) -> Option<Arc<OwnedFd>> {
        if let Some(fd) = self.roots.get(&library) {
            return Some(fd.clone());
        }
        match fsafe::open_root(std::path::Path::new(root)) {
            Ok(fd) => {
                let fd = Arc::new(fd);
                self.roots.insert(library, fd.clone());
                Some(fd)
            }
            Err(e) => {
                tracing::warn!("library {library}: {root}: {e}");
                let _ = self.c.execute("UPDATE library SET state = 'missing' WHERE id = ?1", params![library]);
                None
            }
        }
    }

    /// Writes the results of finished jobs, in one transaction.
    #[allow(clippy::type_complexity)]
    fn apply(&mut self, done: Vec<(i64, i64, Kind, i64, i64, Result<Out, String>)>) -> Result<(), String> {
        let tx = self.c.transaction().map_err(|e| e.to_string())?;
        {
            let mut meta = tx
                .prepare_cached(
                    "UPDATE asset SET mime = ?2, width = ?3, height = ?4, orientation = ?5, taken_at_utc = ?6, taken_tz = ?7,
                        taken_src = ?8, duration_ms = ?9, camera_make = ?10, camera_model = ?11, lens = ?12, iso = ?13,
                        fnum = ?14, exposure = ?15, focal = ?16, lat = ?17, lon = ?18
                     WHERE id = ?1 AND size = ?19 AND mtime = ?20",
                )
                .map_err(|e| e.to_string())?;
            let mut hash = tx
                .prepare_cached("UPDATE asset SET hash_b3 = ?2 WHERE id = ?1 AND size = ?3 AND mtime = ?4")
                .map_err(|e| e.to_string())?;
            let mut ok = tx.prepare_cached("DELETE FROM job WHERE id = ?1 AND state = 'running'").map_err(|e| e.to_string())?;
            let mut retry = tx
                .prepare_cached(
                    "UPDATE job SET attempts = attempts + 1,
                        state = CASE WHEN attempts + 1 >= ?2 THEN 'failed' ELSE 'queued' END,
                        not_before = ?3 + 30 * (1 << (2 * attempts))
                     WHERE id = ?1 AND state = 'running'",
                )
                .map_err(|e| e.to_string())?;
            let mut dirty = tx
                .prepare_cached("UPDATE library SET stacks_dirty = 1 WHERE id = (SELECT library_id FROM asset WHERE id = ?1) AND stacks_dirty = 0")
                .map_err(|e| e.to_string())?;
            for (job, asset, kind, size, mtime, out) in done {
                match out {
                    Ok(Out::Meta(m)) => {
                        meta.execute(params![
                            asset,
                            m.mime,
                            m.width,
                            m.height,
                            m.orientation,
                            m.taken_at_utc,
                            m.taken_tz,
                            m.taken_src,
                            m.duration_ms.map(|d| d as i64),
                            m.camera_make,
                            m.camera_model,
                            m.lens,
                            m.iso,
                            m.fnum,
                            m.exposure,
                            m.focal,
                            m.lat,
                            m.lon,
                            size,
                            mtime
                        ])
                        .map_err(|e| e.to_string())?;
                        dirty.execute(params![asset]).map_err(|e| e.to_string())?;
                        ok.execute(params![job]).map_err(|e| e.to_string())?;
                    }
                    Ok(Out::Hash(h)) => {
                        hash.execute(params![asset, &h[..], size, mtime]).map_err(|e| e.to_string())?;
                        ok.execute(params![job]).map_err(|e| e.to_string())?;
                    }
                    Err(e) => {
                        tracing::warn!("{} of asset {asset}: {e}", kind.name());
                        retry.execute(params![job, MAX_ATTEMPTS, now()]).map_err(|e| e.to_string())?;
                    }
                }
            }
        }
        tx.commit().map_err(|e| e.to_string())
    }

    /// Recomputes the stacks of the libraries whose metadata changed (none being walked).
    fn stacks(&mut self) -> Result<(), String> {
        let dirty: Vec<i64> = {
            let mut st = self.c.prepare_cached("SELECT id FROM library WHERE stacks_dirty = 1").map_err(|e| e.to_string())?;
            let rows = st.query_map([], |r| r.get(0)).map_err(|e| e.to_string())?;
            rows.collect::<Result<_, _>>().map_err(|e| e.to_string())?
        };
        for id in dirty.into_iter().filter(|id| !self.scanning.contains_key(id)) {
            let n = stacks::recompute(&mut self.c, id)?;
            tracing::debug!("library {id}: stacks, {n} assets changed");
        }
        Ok(())
    }

    /// Marks the daemon busy or idle and the libraries ready once their work is done. Returns
    /// how long to wait for the next retry when only retries are left.
    fn settle(&mut self) -> Option<Duration> {
        let mut retry = None;
        let busy = if self.in_flight > 0 || !self.scanning.is_empty() {
            true
        } else {
            let next: Option<i64> = self
                .c
                .query_row(
                    "SELECT MIN(j.not_before) FROM job j JOIN asset a ON a.id = j.asset_id JOIN library l ON l.id = a.library_id
                     WHERE j.state = 'queued' AND l.root IS NOT NULL AND l.state != 'missing'",
                    [],
                    |r| r.get(0),
                )
                .unwrap_or(None);
            match next {
                Some(t) => {
                    retry = Some(Duration::from_secs((t - now()).clamp(1, 3600) as u64));
                    true
                }
                None => {
                    if let Err(e) = self.c.execute("UPDATE library SET state = 'ready' WHERE state = 'indexing'", []) {
                        tracing::warn!("index: {e}");
                    }
                    false
                }
            }
        };
        if busy != self.busy {
            self.busy = busy;
            if busy {
                self.activity.begin();
            } else {
                tracing::info!("index: nothing left to do");
                self.activity.end();
            }
        }
        retry
    }
}

fn run_job(kind: Kind, root: &OwnedFd, rel: &str, mtime: i64) -> Result<Out, String> {
    let f = fsafe::open_beneath(root.as_fd(), rel).map_err(|e| format!("{rel}: {e}"))?;
    match kind {
        Kind::Meta => {
            let name = rel.rsplit('/').next().unwrap_or(rel);
            Ok(Out::Meta(Box::new(crate::meta::read(f, name, mtime))))
        }
        Kind::Hash => hash(f).map(Out::Hash).map_err(|e| format!("{rel}: {e}")),
    }
}

thread_local! {
    static BUF: std::cell::RefCell<Vec<u8>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// BLAKE3 of the whole file, read sequentially and dropped from the page cache behind.
pub fn hash(mut f: std::fs::File) -> std::io::Result<[u8; 32]> {
    use std::os::fd::AsRawFd;
    // SAFETY: advice on an open descriptor
    unsafe { libc::posix_fadvise(f.as_raw_fd(), 0, 0, libc::POSIX_FADV_SEQUENTIAL) };
    let mut h = blake3::Hasher::new();
    let r = BUF.with(|b| {
        let mut b = b.borrow_mut();
        b.resize(HASH_BUF, 0);
        loop {
            match f.read(&mut b[..]) {
                Ok(0) => return Ok(()),
                Ok(n) => {
                    h.update(&b[..n]);
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
    });
    // SAFETY: as above; the file was read once and is not needed in memory
    unsafe { libc::posix_fadvise(f.as_raw_fd(), 0, 0, libc::POSIX_FADV_DONTNEED) };
    r.map(|()| *h.finalize().as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;
    use rynas_api_types::photos::LibraryKind;
    use rynas_api_types::photos::internal::{LibrariesFile, LibrarySpec};

    #[test]
    fn hashes_like_blake3() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("a.jpg");
        let data: Vec<u8> = (0..(3 * HASH_BUF + 17)).map(|i| (i % 251) as u8).collect();
        std::fs::write(&p, &data).unwrap();
        assert_eq!(hash(std::fs::File::open(&p).unwrap()).unwrap(), *blake3::hash(&data).as_bytes());
    }

    fn wait_for(c: &Connection, sql: &str, want: i64) {
        let start = std::time::Instant::now();
        loop {
            let n: i64 = c.query_row(sql, [], |r| r.get(0)).unwrap();
            if n == want {
                return;
            }
            assert!(start.elapsed() < Duration::from_secs(20), "{sql}: {n}, want {want}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn indexes_a_library_end_to_end() {
        let d = tempfile::tempdir().unwrap();
        let lib = d.path().join("lib");
        std::fs::create_dir_all(lib.join("2024/05")).unwrap();
        std::fs::create_dir_all(lib.join("@eaDir")).unwrap();
        std::fs::write(lib.join("2024/05/DSC_0001.JPG"), crate::meta::tests::jpeg_with_exif("Canon", "EOS R6", "2024:05:06 07:08:09", "+02:00")).unwrap();
        std::fs::write(lib.join("2024/05/IMG_20240101_101010.HEIC"), b"heic").unwrap();
        std::fs::write(lib.join("2024/05/IMG_20240101_101010.MOV"), b"mov").unwrap();
        std::fs::write(lib.join("@eaDir/x.jpg"), b"x").unwrap();
        let file = d.path().join("libraries.json");
        let f = LibrariesFile {
            revision: 3,
            libraries: vec![LibrarySpec {
                key: "personal:alice".into(),
                kind: LibraryKind::Personal,
                name: "alice".into(),
                root: Some(lib.to_str().unwrap().into()),
                readers: vec!["alice".into()],
                writers: vec!["alice".into()],
                error: None,
            }],
        };
        std::fs::write(&file, serde_json::to_vec(&f).unwrap()).unwrap();
        let db = d.path().join("index.db");
        let activity = Arc::new(Activity::default());
        let h = start(db.clone(), file.clone(), activity).unwrap();
        let c = crate::db::open(&db).unwrap();
        wait_for(&c, "SELECT COUNT(*) FROM asset", 3);
        wait_for(&c, "SELECT COUNT(*) FROM job", 0);
        wait_for(&c, "SELECT COUNT(*) FROM library WHERE state = 'ready' AND stacks_dirty = 0", 1);
        let (src, tz, hash): (String, i64, Vec<u8>) = c
            .query_row("SELECT taken_src, taken_tz, hash_b3 FROM asset WHERE rel_path = '2024/05/DSC_0001.JPG'", [], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })
            .unwrap();
        assert_eq!((src.as_str(), tz, hash.len()), ("exif", 120, 32));
        let (kind, stack, src): (String, Option<i64>, String) = c
            .query_row("SELECT kind, stack_id, taken_src FROM asset WHERE rel_path LIKE '%.HEIC'", [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap();
        assert_eq!((kind.as_str(), stack.is_some(), src.as_str()), ("live", true, "name"));
        assert_eq!(crate::db::queued(&c, "alice").unwrap(), 0);

        // a file removed and one added, then a sync with a new revision and a new root walks again
        std::fs::remove_file(lib.join("2024/05/IMG_20240101_101010.MOV")).unwrap();
        let lib2 = d.path().join("lib2");
        std::fs::rename(&lib, &lib2).unwrap();
        std::fs::write(lib2.join("new.png"), b"png").unwrap();
        let mut f = f;
        f.revision = 4;
        f.libraries[0].root = Some(lib2.to_str().unwrap().into());
        std::fs::write(&file, serde_json::to_vec(&f).unwrap()).unwrap();
        h.sync();
        wait_for(&c, "SELECT COUNT(*) FROM asset WHERE rel_path = 'new.png' AND hash_b3 IS NOT NULL", 1);
        wait_for(&c, "SELECT COUNT(*) FROM asset", 3);
        wait_for(&c, "SELECT COUNT(*) FROM asset WHERE rel_path LIKE '%.HEIC' AND kind = 'photo' AND stack_id IS NULL", 1);
    }
}
