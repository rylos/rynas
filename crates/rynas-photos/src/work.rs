//! The indexing engine: one coordinator thread owns the writing connection to the index;
//! a pool of low-priority worker threads (half the cores, at least one) walks the folders
//! recorded as changed ([`crate::dirty`]: what rynasd reports, a library never walked
//! completely) and runs the jobs (`meta`, `hash`, `thumb`) on files opened beneath their
//! library's root.
//! Nothing runs on the async runtime and nothing polls: the coordinator sleeps on its
//! channel, with a timer only while a failed job waits for its retry.
//!
//! While anything is queued or running the daemon counts as busy ([`Activity`]): the idle
//! exit starts counting when the queue drains. Once idle after a walk that changed or removed
//! files, the cache files no asset references are swept in the background.

use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::os::fd::{AsFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rusqlite::{Connection, OptionalExtension, params};

use rynas_api_types::photos::internal::Changed;

use crate::meta::Meta;
use crate::scan::{self, Walk};
use crate::server::Activity;
use crate::{child, dirty, fsafe, stacks, sync, thumb};

/// Attempts before a job is left failed.
const MAX_ATTEMPTS: i64 = 3;
/// Read size of the hash stage.
const HASH_BUF: usize = 1 << 20;
/// After a walk the index could not take (a full disk): no walk before this long (seconds), or
/// the disks would be read again and again.
const WALK_PAUSE_S: i64 = 60;
/// A library with folders the daemon may not read is walked whole again this long (seconds)
/// after the last time, or when rynasd hands the libraries out again: not at every start, which
/// is every visit after a quiet moment.
const UNREAD_RETRY_S: i64 = 12 * 3600;
/// Cache entries one sweep looks at.
const SWEEP_BUDGET: usize = 1_000_000;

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

    /// Records the changed folders rynasd reports and walks them (in the background).
    pub fn changed(&self, changes: Changed) {
        let _ = self.tx.send(Msg::Changed(changes));
    }

    /// Looks at the queue again (jobs added by a request: an edit's Reset).
    pub fn wake(&self) {
        let _ = self.tx.send(Msg::Wake);
    }
}

/// The walks of one batch of folders of a library: each folder with its walk.
type Walks = Vec<(String, std::io::Result<Result<Walk, scan::Stopped>>)>;

enum Msg {
    Sync,
    Wake,
    Changed(Changed),
    Scanned { library: i64, root: String, picked: Vec<(String, i64)>, walks: Walks },
    Done { job: i64, asset: i64, kind: Kind, size: i64, mtime: i64, out: Result<Out, String> },
    Swept { removed: usize },
    Faces { results: Vec<([u8; 32], Result<crate::people::Found, String>)>, broken: Option<String> },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Meta,
    Hash,
    Thumb,
}

impl Kind {
    fn name(self) -> &'static str {
        match self {
            Kind::Meta => "meta",
            Kind::Hash => "hash",
            Kind::Thumb => "thumb",
        }
    }
}

enum Out {
    Meta(Box<Meta>),
    Hash([u8; 32]),
    /// The hash the renditions were made for, and how it went.
    Thumb([u8; 32], thumb::Outcome),
}

/// A due job, with what the thumb stage needs of its asset.
struct Row {
    job: i64,
    asset: i64,
    library: i64,
    rel: String,
    root: String,
    size: i64,
    mtime: i64,
    orientation: Option<i64>,
    width: Option<i64>,
    height: Option<i64>,
    duration_ms: Option<i64>,
    hash: Option<Vec<u8>>,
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

/// Starts the coordinator on the index at `db_path`, keeping renditions in `cache_dir`; it
/// looks after what changed since the last run, then syncs the libraries. All of that on its
/// own thread: the first request, which started the daemon, does not wait for it.
pub fn start(db_path: PathBuf, libraries_file: PathBuf, cache_dir: PathBuf, activity: Arc<Activity>) -> Result<Handle, String> {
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
        in_flight: 0,
        meta_in_flight: 0,
        thumb_in_flight: 0,
        thumb_slots: thumb::slots(),
        cache: Arc::new(cache_dir),
        sweep_due: false,
        sweeping: false,
        roots: HashMap::new(),
        walks_after: 0,
        stop: Arc::new(AtomicBool::new(false)),
        faces_running: false,
        // a start groups the loose faces once the pictures are looked at
        faces_new: 1,
        faces_broken: false,
    };
    // the idle exit waits for the upkeep too
    co.activity.begin();
    std::thread::Builder::new()
        .name("photos-index".into())
        .spawn(move || {
            let r = co.upkeep();
            co.activity.end();
            match r {
                Ok(()) => co.run(rx),
                // without it a file that brings the daemon down would do so at every start
                Err(e) => tracing::error!("index: {e}: no indexing until the next start"),
            }
        })
        .map_err(|e| e.to_string())?;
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
    /// Libraries being walked (one batch of folders at a time), with the root walked.
    scanning: HashMap<i64, String>,
    in_flight: usize,
    meta_in_flight: usize,
    /// Thumb jobs running, at most `thumb_slots` (big images allocate a lot).
    thumb_in_flight: usize,
    thumb_slots: usize,
    /// Where the renditions live.
    cache: Arc<PathBuf>,
    /// A walk or a sync left cache files nobody may need: sweep them once idle.
    sweep_due: bool,
    sweeping: bool,
    /// Root descriptors of the libraries with jobs running, opened once.
    roots: HashMap<i64, Arc<OwnedFd>>,
    /// No walk starts before this time ([`WALK_PAUSE_S`]).
    walks_after: i64,
    /// Never set yet: the process ends with the daemon, and an interrupted walk applies nothing.
    stop: Arc<AtomicBool>,
    /// A batch of pictures is in the faces thread.
    faces_running: bool,
    /// Faces stored since the loose ones were last grouped.
    faces_new: usize,
    /// The models did not load: no faces until the next start.
    faces_broken: bool,
}

impl Coordinator {
/// What a start looks after before any job runs: leftovers of the last run, and what an
    /// update of the plugin or of its helper programs asks to do again.
    fn upkeep(&mut self) -> Result<(), String> {
        thumb::clean_tmp(&self.cache);
        // jobs a stopped daemon left running run again; that counts as an attempt, so a file that
        // brings the daemon down (panic = abort) is left failed instead of crashing every start
        self.c
            .execute(
                "UPDATE job SET attempts = attempts + 1, state = CASE WHEN attempts + 1 >= ?1 THEN 'failed' ELSE 'queued' END
                 WHERE state = 'running'",
                params![MAX_ATTEMPTS],
            )
            .map_err(|e| e.to_string())?;
        // a new places file: every photo with coordinates is looked up again
        if let Err(e) = crate::geo::refresh(&self.c) {
            tracing::warn!("places: {e}");
        }
        // renditions of an older recipe are made again (and their files swept once idle)
        let stale = self
            .c
            .execute(
                "INSERT INTO job (kind, asset_id)
                    SELECT 'thumb', id FROM asset WHERE hash_b3 IS NOT NULL AND thumb_rev IS NOT NULL AND thumb_rev != ?1
                    ON CONFLICT (asset_id, kind) DO UPDATE SET state = 'queued', attempts = 0, not_before = 0",
                params![thumb::RECIPE],
            )
            .map_err(|e| e.to_string())?;
        self.sweep_due = stale > 0;
        // a helper program installed since: the items it was missing for are tried again
        for (prog, missing) in [(child::HEIF_DEC, thumb::HEIF_MISSING), (child::FFMPEG, thumb::FFMPEG_MISSING)] {
            if child::installed(prog) {
                self.c
                    .execute(
                        "UPDATE job SET state = 'queued', attempts = 0, not_before = 0
                         WHERE kind = 'thumb' AND state = 'failed' AND asset_id IN (SELECT id FROM asset WHERE thumb_error = ?1)",
                        params![missing],
                    )
                    .map_err(|e| e.to_string())?;
            }
        }
        Ok(())
    }

    fn run(&mut self, rx: Receiver<Msg>) {
        loop {
            let filled = self.fill();
            if let Err(e) = &filled {
                tracing::error!("index: {e}");
            }
            // an index that cannot be written (a full disk) is not tried every second
            let retry = self.settle().map(|wait| if filled.is_err() { wait.max(Duration::from_secs(WALK_PAUSE_S as u64)) } else { wait });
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
                Msg::Sync | Msg::Wake => Ok(()),
                Msg::Changed(ch) => self.changed(ch),
                Msg::Scanned { library, root, picked, walks } => self.scanned(library, &root, &picked, walks),
                Msg::Done { job, asset, kind, size, mtime, out } => {
                    self.in_flight -= 1;
                    match kind {
                        Kind::Meta => self.meta_in_flight -= 1,
                        Kind::Thumb => self.thumb_in_flight -= 1,
                        Kind::Hash => {}
                    }
                    done.push((job, asset, kind, size, mtime, out));
                    Ok(())
                }
                Msg::Faces { results, broken } => self.faces_done(results, broken),
                Msg::Swept { removed } => {
                    self.sweeping = false;
                    if removed > 0 {
                        tracing::info!("cache: {removed} files no item needs removed");
                    }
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
        let mut applied = false;
        match sync::read(&self.file) {
            Ok(Some(f)) => {
                if sync::apply(&mut self.c, &f)? {
                    applied = true;
                    tracing::info!("libraries: revision {} applied ({} libraries)", f.revision, f.libraries.len());
                    // roots may have changed: open them again when needed
                    self.roots.clear();
                    // a library may be gone with its assets
                    self.sweep_due = true;
                }
            }
            Ok(None) => tracing::info!("no libraries file: the libraries stay as they are"),
            Err(e) => tracing::warn!("libraries: {e}"),
        }
        self.back()?;
        // never walked completely under its current root: the whole library
        for (id, _) in sync::to_scan(&self.c)? {
            let unread = crate::db::meta_get(&self.c, &unread_key(id))?.and_then(|t| t.parse::<i64>().ok());
            if !applied && unread.is_some_and(|t| (0..UNREAD_RETRY_S).contains(&(now() - t))) {
                continue;
            }
            dirty::add(&self.c, id, "", 0).map_err(|e| e.to_string())?;
        }
        Ok(())
    }

    /// The missing libraries whose root opens again (their disk is back): ready, and the jobs
    /// that failed for want of the files are tried again.
    fn back(&mut self) -> Result<(), String> {
        let missing: Vec<(i64, String)> = {
            let mut st = self.c.prepare_cached("SELECT id, root FROM library WHERE state = 'missing' AND root IS NOT NULL").map_err(|e| e.to_string())?;
            let rows = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?))).map_err(|e| e.to_string())?;
            rows.collect::<Result<_, _>>().map_err(|e| e.to_string())?
        };
        for (id, root) in missing {
            if fsafe::open_root(Path::new(&root)).is_err() {
                continue;
            }
            tracing::info!("library {id}: {root} is back");
            self.roots.remove(&id);
            self.c.execute("UPDATE library SET state = 'ready' WHERE id = ?1", params![id]).map_err(|e| e.to_string())?;
            // a file that cannot be rendered has its reason on the asset: not those
            self.c
                .execute(
                    "UPDATE job SET state = 'queued', attempts = 0, not_before = 0 WHERE state = 'failed'
                     AND EXISTS (SELECT 1 FROM asset a WHERE a.id = job.asset_id AND a.library_id = ?1 AND (job.kind <> 'thumb' OR a.thumb_error IS NULL))",
                    params![id],
                )
                .map_err(|e| e.to_string())?;
        }
        Ok(())
    }

    /// Records the folders rynasd reports changed; [`Coordinator::fill`] walks them.
    fn changed(&mut self, ch: Changed) -> Result<(), String> {
        // rynasd saw a change in it: its disk is there
        self.back()?;
        for lc in ch.changes {
            let id: Option<i64> =
                self.c.query_row("SELECT id FROM library WHERE key = ?1", params![lc.library], |r| r.get(0)).optional().map_err(|e| e.to_string())?;
            let Some(id) = id else {
                tracing::debug!("changes of an unknown library {}: ignored", lc.library);
                continue;
            };
            let dirs = if lc.dirs.is_empty() { vec![String::new()] } else { lc.dirs };
            for d in dirs {
                match scan::normalize(&d) {
                    Some(n) => dirty::add(&self.c, id, &n, 0).map_err(|e| e.to_string())?,
                    None => tracing::debug!("library {}: folder {d:?} ignored", lc.library),
                }
            }
        }
        Ok(())
    }

    /// Starts a walk of the due folders of every library not being walked.
    fn walk_dirty(&mut self) -> Result<(), String> {
        if now() < self.walks_after {
            return Ok(());
        }
        let scanning = &self.scanning;
        let batches = dirty::due(&self.c, now(), &|id| scanning.contains_key(&id)).map_err(|e| e.to_string())?;
        for b in batches {
            if let Err(e) = self.c.execute("UPDATE library SET state = 'indexing' WHERE id = ?1", params![b.library]) {
                tracing::warn!("library {}: {e}", b.library);
            }
            self.scanning.insert(b.library, b.root.clone());
            let tx = self.tx.clone();
            let stop = self.stop.clone();
            let dirty::Batch { library, root, picked, walk } = b;
            self.pool.run(move || {
                let mut walks: Walks = Vec::new();
                for prefix in walk {
                    let w = scan::walk_root(&root, &prefix, now() - scan::YOUNG_S + 1, &stop);
                    let end = !matches!(w, Ok(Ok(_)));
                    walks.push((prefix, w));
                    if end {
                        break;
                    }
                }
                let _ = tx.send(Msg::Scanned { library, root, picked, walks });
            });
        }
        Ok(())
    }

    fn scanned(&mut self, library: i64, root: &str, picked: &[(String, i64)], walks: Walks) -> Result<(), String> {
        self.scanning.remove(&library);
        let r = self.apply_walks(library, root, picked, walks);
        if r.is_err() {
            // the folders stay recorded: walked again, but not at once
            self.walks_after = now() + WALK_PAUSE_S;
        }
        r
    }

    fn apply_walks(&mut self, library: i64, root: &str, picked: &[(String, i64)], walks: Walks) -> Result<(), String> {
        let root_fd = fsafe::open_root(Path::new(root)).ok();
        let gone = |rel: &str| root_fd.as_ref().is_some_and(|fd| scan::gone(fd.as_fd(), rel));
        // everything walked and applied: the rows can go
        let mut complete = true;
        let mut young = Vec::new();
        let mut moves = scan::Moves::of(walks.iter().filter_map(|(_, w)| w.as_ref().ok()?.as_ref().ok()));
        for (prefix, walk) in walks {
            let shown = if prefix.is_empty() { String::new() } else { format!(" {prefix}:") };
            match walk {
                Ok(Ok(w)) => match scan::apply_moves(&mut self.c, library, root, &prefix, &w, &gone, &mut moves)? {
                    Some(a) => {
                        if a.changed > 0 || a.removed > 0 {
                            self.sweep_due = true;
                        }
                        let what = format!(
                            "library {library}:{shown} {} files, {} new, {} changed, {} renamed, {} removed{}",
                            w.files.len(),
                            a.added,
                            a.changed,
                            a.renamed,
                            a.removed,
                            if w.failed.is_empty() { String::new() } else { format!(", {} folders not readable", w.failed.len()) }
                        );
                        if prefix.is_empty() || a != scan::Applied::default() || !w.failed.is_empty() {
                            tracing::info!("{what}");
                        } else {
                            tracing::debug!("{what}");
                        }
                        young.extend(w.young.iter().map(|r| scan::parent(r).to_string()));
                        if prefix.is_empty() && !w.failed.is_empty() {
                            crate::db::meta_set(&self.c, &unread_key(library), &now().to_string())?;
                        }
                    }
                    None => {
                        tracing::info!("library {library}: changed during the walk, walked again");
                        complete = false;
                    }
                },
                Ok(Err(scan::Stopped)) => complete = false,
                Err(e) => {
                    tracing::warn!("library {library}: {root}: {e}");
                    self.c
                        .execute("UPDATE library SET state = 'missing' WHERE id = ?1 AND root = ?2", params![library, root])
                        .map_err(|e| e.to_string())?;
                    complete = false;
                }
            }
        }
        // a walk that did not reach every folder (a stop, an unreadable root) left rows for later
        if complete {
            if scan::leave(&mut self.c, library, moves)? > 0 {
                self.sweep_due = true;
            }
            dirty::done(&self.c, library, picked).map_err(|e| e.to_string())?;
        }
        // files still being written: their folders again a little later
        young.sort();
        young.dedup();
        for dir in young {
            dirty::add(&self.c, library, &dir, now() + scan::YOUNG_S + 1).map_err(|e| e.to_string())?;
        }
        Ok(())
    }

    /// Hands due jobs to the pool, the metadata first, up to twice the pool size in flight;
    /// thumbnails at most `thumb_slots` at once.
    fn fill(&mut self) -> Result<(), String> {
        self.walk_dirty()?;
        let cap = self.pool.size * 2;
        for kind in [Kind::Meta, Kind::Hash, Kind::Thumb] {
            if self.in_flight >= cap {
                return Ok(());
            }
            let room = match kind {
                Kind::Thumb => (cap - self.in_flight).min(self.thumb_slots.saturating_sub(self.thumb_in_flight)),
                _ => cap - self.in_flight,
            };
            if room == 0 {
                continue;
            }
            let rows: Vec<Row> = {
                let mut st = self
                    .c
                    .prepare_cached(
                        "SELECT j.id, j.asset_id, a.library_id, a.rel_path, l.root, a.size, a.mtime,
                                a.orientation, a.width, a.height, a.duration_ms, a.hash_b3
                         FROM job j JOIN asset a ON a.id = j.asset_id JOIN library l ON l.id = a.library_id
                         WHERE j.state = 'queued' AND j.kind = ?1 AND j.not_before <= ?2
                           AND l.root IS NOT NULL AND l.state != 'missing'
                         ORDER BY j.id LIMIT ?3",
                    )
                    .map_err(|e| e.to_string())?;
                let rows = st
                    .query_map(params![kind.name(), now(), room as i64], |r| {
                        Ok(Row {
                            job: r.get(0)?,
                            asset: r.get(1)?,
                            library: r.get(2)?,
                            rel: r.get(3)?,
                            root: r.get(4)?,
                            size: r.get(5)?,
                            mtime: r.get(6)?,
                            orientation: r.get(7)?,
                            width: r.get(8)?,
                            height: r.get(9)?,
                            duration_ms: r.get(10)?,
                            hash: r.get(11)?,
                        })
                    })
                    .map_err(|e| e.to_string())?;
                rows.collect::<Result<_, _>>().map_err(|e| e.to_string())?
            };
            if kind == Kind::Meta && rows.is_empty() && self.meta_in_flight == 0 {
                self.stacks()?;
            }
            for row in rows {
                // renditions are named by the hash: without one (the file changed since), the
                // hash job queues the thumb job again
                let input = match kind {
                    Kind::Thumb => match row.hash.as_deref().and_then(|h| <[u8; 32]>::try_from(h).ok()) {
                        Some(hash) => Some(thumb::Input {
                            rel: row.rel.clone(),
                            orientation: row.orientation.and_then(|o| u8::try_from(o).ok()),
                            width: row.width.and_then(|w| u32::try_from(w).ok()),
                            height: row.height.and_then(|h| u32::try_from(h).ok()),
                            duration_ms: row.duration_ms,
                            mtime: row.mtime,
                            hash,
                        }),
                        None => {
                            self.c.execute("DELETE FROM job WHERE id = ?1", params![row.job]).map_err(|e| e.to_string())?;
                            continue;
                        }
                    },
                    _ => None,
                };
                let fd = match self.root(row.library, &row.root) {
                    Some(fd) => fd,
                    None => continue,
                };
                self.c.execute("UPDATE job SET state = 'running' WHERE id = ?1", params![row.job]).map_err(|e| e.to_string())?;
                self.in_flight += 1;
                match kind {
                    Kind::Meta => self.meta_in_flight += 1,
                    Kind::Thumb => self.thumb_in_flight += 1,
                    Kind::Hash => {}
                }
                let tx = self.tx.clone();
                let cache = self.cache.clone();
                let Row { job, asset, rel, size, mtime, .. } = row;
                self.pool.run(move || {
                    let out = run_job(kind, &fd, &rel, mtime, input.as_ref(), &cache);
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
                        fnum = ?14, exposure = ?15, focal = ?16, lat = ?17, lon = ?18,
                        motion_offset = ?21, motion_length = ?22, rating = ?23, description = ?24
                     WHERE id = ?1 AND size = ?19 AND mtime = ?20",
                )
                .map_err(|e| e.to_string())?;
            // a new hash names other renditions: the old recipe and placeholder are dropped
            let mut hash = tx
                .prepare_cached(
                    "UPDATE asset SET hash_b3 = ?2,
                        thumb_rev = CASE WHEN hash_b3 IS ?2 THEN thumb_rev END,
                        thumbhash = CASE WHEN hash_b3 IS ?2 THEN thumbhash END
                     WHERE id = ?1 AND size = ?3 AND mtime = ?4",
                )
                .map_err(|e| e.to_string())?;
            let mut queue_thumb = tx
                .prepare_cached(
                    "INSERT INTO job (kind, asset_id) VALUES ('thumb', ?1)
                     ON CONFLICT (asset_id, kind) DO UPDATE SET state = 'queued', attempts = 0, not_before = 0",
                )
                .map_err(|e| e.to_string())?;
            let mut thumb_made = tx
                .prepare_cached(
                    "UPDATE asset SET thumbhash = ?2, thumb_w = ?3, thumb_h = ?4, preview_w = ?5, preview_h = ?6,
                        thumb_rev = ?7, thumb_error = NULL
                     WHERE id = ?1 AND hash_b3 = ?8",
                )
                .map_err(|e| e.to_string())?;
            let mut thumb_failed = tx
                .prepare_cached("UPDATE asset SET thumb_error = ?2, thumb_rev = NULL WHERE id = ?1 AND hash_b3 = ?3")
                .map_err(|e| e.to_string())?;
            let mut give_up = tx
                .prepare_cached("UPDATE job SET state = 'failed', attempts = attempts + 1 WHERE id = ?1 AND state = 'running'")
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
                            mtime,
                            m.motion.map(|c| c.offset as i64),
                            m.motion.map(|c| c.length as i64),
                            m.xmp.rating,
                            m.xmp.description
                        ])
                        .map_err(|e| e.to_string())?;
                        // its place follows its coordinates (an edited place included)
                        crate::geo::set_place(&tx, asset)?;
                        dirty.execute(params![asset]).map_err(|e| e.to_string())?;
                        ok.execute(params![job]).map_err(|e| e.to_string())?;
                    }
                    Ok(Out::Hash(h)) => {
                        if hash.execute(params![asset, &h[..], size, mtime]).map_err(|e| e.to_string())? > 0 {
                            queue_thumb.execute(params![asset]).map_err(|e| e.to_string())?;
                        }
                        ok.execute(params![job]).map_err(|e| e.to_string())?;
                    }
                    Ok(Out::Thumb(h, thumb::Outcome::Made(m))) => {
                        thumb_made
                            .execute(params![asset, m.thumbhash, m.thumb.0, m.thumb.1, m.preview.0, m.preview.1, thumb::RECIPE, &h[..]])
                            .map_err(|e| e.to_string())?;
                        ok.execute(params![job]).map_err(|e| e.to_string())?;
                    }
                    // the file cannot be rendered: no retry, the reason kept on the asset
                    Ok(Out::Thumb(h, thumb::Outcome::Failed(why))) => {
                        tracing::debug!("thumb of asset {asset}: {why}");
                        thumb_failed.execute(params![asset, why, &h[..]]).map_err(|e| e.to_string())?;
                        give_up.execute(params![job]).map_err(|e| e.to_string())?;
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
        // photos put back from the Trash, indexed with their stacks: their albums, marks, edits
        let back = crate::trash::reattach(&self.c)?;
        if back > 0 {
            tracing::info!("trash: {back} photos back");
        }
        Ok(())
    }

    /// Deletes, in the background, the cache files of hashes no asset has (idle only: the
    /// files a job writes meanwhile are young and stay).
    fn sweep(&mut self) {
        let keep: Result<HashSet<[u8; 32]>, String> = (|| {
            // the Trash's pictures keep their thumbnails
            let mut st = self
                .c
                .prepare("SELECT DISTINCT hash_b3 FROM asset WHERE hash_b3 IS NOT NULL UNION SELECT hash FROM trash WHERE hash IS NOT NULL")
                .map_err(|e| e.to_string())?;
            let rows = st.query_map([], |r| r.get::<_, Vec<u8>>(0)).map_err(|e| e.to_string())?;
            let mut keep = HashSet::new();
            for h in rows {
                if let Ok(h) = <[u8; 32]>::try_from(h.map_err(|e| e.to_string())?.as_slice()) {
                    keep.insert(h);
                }
            }
            Ok(keep)
        })();
        let keep = match keep {
            Ok(k) => k,
            Err(e) => {
                tracing::warn!("cache: {e}");
                return;
            }
        };
        self.sweep_due = false;
        self.sweeping = true;
        let cache = self.cache.clone();
        let tx = self.tx.clone();
        let started = std::time::SystemTime::now();
        self.pool.run(move || {
            let removed = thumb::sweep(&cache, &keep, started, SWEEP_BUDGET);
            let _ = tx.send(Msg::Swept { removed });
        });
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
            // folders waiting for files still being written, or for the index to take a walk
            let next = match (next, dirty::next_due(&self.c).unwrap_or(None).map(|t| t.max(self.walks_after))) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (a, b) => a.or(b),
            };
            match next {
                Some(t) => {
                    retry = Some(Duration::from_secs((t - now()).clamp(1, 3600) as u64));
                    true
                }
                None => {
                    if let Err(e) = self.c.execute("UPDATE library SET state = 'ready' WHERE state = 'indexing'", []) {
                        tracing::warn!("index: {e}");
                    }
                    // nothing kept open on the disks: a volume can be unmounted
                    self.roots.clear();
                    false
                }
            }
        };
        // faces once the index has nothing else to do
        let busy = busy || self.faces();
        if !busy && self.sweep_due && !self.sweeping {
            self.sweep();
        }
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

    /// Faces (crate::people): while the models are there, the next pictures go to one thread at
    /// the lowest priority, a batch at a time; when none is left the loose faces are grouped.
    /// Whether faces work is going on (the daemon stays up for it).
    fn faces(&mut self) -> bool {
        if self.faces_running {
            return true;
        }
        if self.faces_broken || !crate::people::enabled() {
            return false;
        }
        let todo = match crate::people::pending(&self.c, crate::people::BATCH) {
            Ok(t) => t,
            Err(e) => {
                tracing::warn!("faces: {e}");
                return false;
            }
        };
        if todo.is_empty() {
            if self.faces_new > 0 {
                self.faces_new = 0;
                match crate::people::group_loose(&self.c).and_then(|n| crate::people::sweep(&self.c).map(|()| n)) {
                    Ok(n) => tracing::info!("faces: every picture looked at; {n} new people"),
                    Err(e) => tracing::warn!("faces: {e}"),
                }
            }
            return false;
        }
        self.faces_running = true;
        let (tx, cache) = (self.tx.clone(), self.cache.clone());
        let spawned = std::thread::Builder::new().name("photos-faces".into()).spawn(move || {
            lower_priority();
            // models that do not load: nothing is marked looked at, faces wait for a restart
            if let Err(e) = crate::people::models() {
                let _ = tx.send(Msg::Faces { results: Vec::new(), broken: Some(e) });
                return;
            }
            let results = todo.into_iter().map(|h| (h, crate::people::analyze(&cache, &h))).collect();
            let _ = tx.send(Msg::Faces { results, broken: None });
        });
        if let Err(e) = spawned {
            tracing::warn!("faces: {e}");
            self.faces_running = false;
            return false;
        }
        true
    }

    fn faces_done(&mut self, results: Vec<([u8; 32], Result<crate::people::Found, String>)>, broken: Option<String>) -> Result<(), String> {
        self.faces_running = false;
        if let Some(e) = broken {
            tracing::warn!("faces: the models do not load ({e}); faces wait for the next start");
            self.faces_broken = true;
            return Ok(());
        }
        for (h, r) in results {
            if let Err(e) = &r {
                tracing::debug!("faces of {}: {e}", thumb::hex(&h[..6]));
            }
            self.faces_new += crate::people::store(&self.c, &h, r)?;
        }
        if self.faces_new >= crate::people::REGROUP_EVERY {
            self.faces_new = 0;
            crate::people::group_loose(&self.c)?;
        }
        Ok(())
    }
}

/// The `meta` key of when a walk of the whole of `library` last met folders it could not read.
fn unread_key(library: i64) -> String {
    format!("unread:{library}")
}

/// The XMP of the first sidecar of `rel` there is (opened beneath the root, at most
/// [`crate::xmp::MAX_XMP`]).
fn sidecar_xmp(root: &OwnedFd, rel: &str) -> Option<crate::xmp::Xmp> {
    use std::io::Read;
    for s in crate::xmp::sidecars(rel) {
        if let Ok(f) = fsafe::open_beneath(root.as_fd(), &s) {
            let mut text = String::new();
            f.take(crate::xmp::MAX_XMP as u64).read_to_string(&mut text).ok()?;
            return Some(crate::xmp::parse(&text));
        }
    }
    None
}

fn run_job(kind: Kind, root: &OwnedFd, rel: &str, mtime: i64, thumb_input: Option<&thumb::Input>, cache: &Path) -> Result<Out, String> {
    if kind == Kind::Thumb {
        let input = thumb_input.ok_or("no thumb input")?;
        return thumb::make(root, cache, input).map(|o| Out::Thumb(input.hash, o)).map_err(|e| format!("{rel}: {e}"));
    }
    let f = fsafe::open_beneath(root.as_fd(), rel).map_err(|e| format!("{rel}: {e}"))?;
    if kind == Kind::Meta {
        let name = rel.rsplit('/').next().unwrap_or(rel);
        let mut m = crate::meta::read(f, name, mtime);
        // an editor's sidecar wins over the XMP inside the file
        if let Some(x) = sidecar_xmp(root, rel)
            && !x.is_empty()
        {
            m.xmp = x;
        }
        Ok(Out::Meta(Box::new(m)))
    } else {
        hash(f).map(Out::Hash).map_err(|e| format!("{rel}: {e}"))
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
    use rynas_api_types::photos::internal::{LibrariesFile, LibraryChanges, LibrarySpec};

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
        let h = start(db.clone(), file.clone(), d.path().join("cache"), activity).unwrap();
        let c = crate::db::open(&db).unwrap();
        wait_for(&c, "SELECT COUNT(*) FROM asset", 3);
        // these test files cannot be rendered: their thumb jobs end failed
        wait_for(&c, "SELECT COUNT(*) FROM job WHERE state != 'failed'", 0);
        wait_for(&c, "SELECT COUNT(*) FROM job WHERE kind = 'thumb'", 3);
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

        // changes rynasd reports: only the folders named are walked
        wait_for(&c, "SELECT COUNT(*) FROM dirty", 0);
        std::fs::create_dir_all(lib2.join("trip")).unwrap();
        let old = std::time::SystemTime::now() - Duration::from_secs(60);
        for n in ["trip/a.jpg", "trip/b.jpg"] {
            let p = lib2.join(n);
            std::fs::write(&p, b"jpg").unwrap();
            std::fs::File::options().write(true).open(&p).unwrap().set_modified(old).unwrap();
        }
        // at the root, which is not walked: stays in the index
        std::fs::remove_file(lib2.join("new.png")).unwrap();
        let trip = || Changed {
            changes: vec![
                LibraryChanges { library: "personal:alice".into(), dirs: vec!["/trip/".into()] },
                LibraryChanges { library: "personal:nobody".into(), dirs: vec![] },
            ],
        };
        h.changed(trip());
        wait_for(&c, "SELECT COUNT(*) FROM asset WHERE rel_path LIKE 'trip/%'", 2);
        wait_for(&c, "SELECT COUNT(*) FROM dirty", 0);
        wait_for(&c, "SELECT COUNT(*) FROM asset WHERE rel_path = 'new.png'", 1);
        // a file still being written is indexed by a later walk of its folder
        std::fs::write(lib2.join("trip/c.jpg"), b"jpg").unwrap();
        h.changed(trip());
        wait_for(&c, "SELECT COUNT(*) FROM asset WHERE rel_path = 'trip/c.jpg'", 1);
        wait_for(&c, "SELECT COUNT(*) FROM dirty", 0);
    }

    #[test]
    fn makes_thumbnails_after_the_hash() {
        let d = tempfile::tempdir().unwrap();
        let lib = d.path().join("lib");
        std::fs::create_dir_all(&lib).unwrap();
        std::fs::write(lib.join("a.jpg"), crate::thumb::tests::halves_jpeg(640, 480)).unwrap();
        let file = d.path().join("libraries.json");
        let f = LibrariesFile {
            revision: 1,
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
        let cache = d.path().join("cache");
        let _h = start(db.clone(), file, cache.clone(), Arc::new(Activity::default())).unwrap();
        let c = crate::db::open(&db).unwrap();
        wait_for(&c, &format!("SELECT COUNT(*) FROM asset WHERE thumb_rev = {}", thumb::RECIPE), 1);
        wait_for(&c, "SELECT COUNT(*) FROM job", 0);
        let (hash, tw, th, pw, ph, th_len): (Vec<u8>, u32, u32, u32, u32, i64) = c
            .query_row("SELECT hash_b3, thumb_w, thumb_h, preview_w, preview_h, length(thumbhash) FROM asset", [], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?))
            })
            .unwrap();
        assert_eq!((tw, th, pw, ph), (480, 360, 640, 480));
        assert!(th_len > 0);
        let hash: [u8; 32] = hash.try_into().unwrap();
        assert!(thumb::cache_path(&cache, thumb::Which::Thumb, &hash).is_file());
        assert!(thumb::cache_path(&cache, thumb::Which::Preview, &hash).is_file());
    }
}
