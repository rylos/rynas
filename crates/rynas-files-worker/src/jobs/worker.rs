//! The process that moves the data. The daemon starts one per job, already
//! running as the user who asked, and reads its progress from stdout; the
//! commands (pause, cancel, an answer to a conflict) arrive on stdin.
//!
//! Copies go through a hidden temporary name beside the destination and
//! are renamed into place once complete, so an interrupted copy never
//! leaves a half file under the real name. On btrfs a copy is first tried
//! as a reflink clone, which shares the data and takes no time; moves are
//! renames whenever source and destination are the same subvolume.

use std::collections::HashMap;
use std::ffi::{CString, OsStr, OsString};
use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{self, BufRead, Read, Seek, Write};
use std::os::fd::AsRawFd;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use rynas_files::confine::{self, Jail};
use rynas_files::destname;
use rynas_files::jobs::protocol::{Command, ConflictInfo, Event, Expected, FileState, Landed, Op, Policy, Progress, RecycleRoot, RetryItem, Seen, Side, Spec, Status};
use crate::fsops::{describe, rename_noreplace};
use crate::jobs::files::Files;
use crate::jobs::writeback::{self, WriteBehind};
use rynas_api_types::error_codes as c;

#[path = "remote_jobs.rs"]
mod remote_jobs;

const EMIT_EVERY: Duration = Duration::from_millis(150);
const CHUNK: usize = 4 * 1024 * 1024;
/// Suffix of the hidden names copies are written under (see `part_name`).
const PART_TAG: &str = "rynas-part";
/// The same, as SynoFile named them: cleaned up as well.
const LEGACY_PART_TAG: &str = "synofile-part";
/// FICLONE, _IOW(0x94, 9, int): same as BTRFS_IOC_CLONE, in every Linux kernel.
const FICLONE: libc::c_ulong = 0x4004_9409;

#[derive(Default)]
struct Control {
    paused: bool,
    cancel: bool,
    limit: u64,
    answer: Option<(u64, Policy, bool)>,
    limit_changed: bool,
    /// a new rule for the names already there, not taken yet
    policy: Option<Policy>,
    /// files of the list taken out before their turn
    out: std::collections::HashSet<u32>,
}

struct Shared {
    state: Mutex<Control>,
    wake: Condvar,
    /// the local temporary file being written now, for a cancel that cannot wait
    part: Mutex<Option<PathBuf>>,
    /// the same on a server, and the folders the job made there
    remote: Mutex<remote_jobs::RemoteLeft>,
    /// set by whoever reports the end first: the engine, or the cancel watchdog
    ended: Mutex<bool>,
}

impl Shared {
    fn new(limit: u64) -> Self {
        Self {
            state: Mutex::new(Control { limit, ..Default::default() }),
            wake: Condvar::new(),
            part: Mutex::new(None),
            remote: Mutex::new(remote_jobs::RemoteLeft::default()),
            ended: Mutex::new(false),
        }
    }

    /// Whether the caller is the one to report the end of the job.
    fn claim_end(&self) -> bool {
        !std::mem::replace(&mut *self.ended.lock().unwrap(), true)
    }
}

/// How long a cancel waits for the engine to stop by itself (it does between two chunks)
/// before the process ends anyway: a call blocked on a server must not keep the job alive.
const CANCEL_GRACE: Duration = Duration::from_secs(3);
/// How long the cancel watchdog spends removing a copy's leftovers on a server (connecting
/// included) before the process ends anyway; rynasd's clean-up run catches what is left.
const REMOTE_CLEANUP: Duration = Duration::from_secs(10);

/// After a cancel (or the daemon gone): gives the engine [`CANCEL_GRACE`] to stop, then
/// removes the temporary file it was writing, reports the job cancelled and ends the
/// process. rynasd also signals a worker that outlives a cancel (`rynas_files::jobs`).
fn watch_cancel(shared: Arc<Shared>) {
    let deadline = Instant::now() + CANCEL_GRACE;
    while Instant::now() < deadline {
        if *shared.ended.lock().unwrap() {
            return;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    if !shared.claim_end() {
        return;
    }
    if let Some(part) = shared.part.lock().unwrap().take() {
        let _ = fs::remove_file(part);
    }
    // a copy to a server: its temporary file and empty folders, over a new connection
    // (the engine's may be the one that hangs); bounded, logged
    std::mem::take(&mut *shared.remote.lock().unwrap()).clean(REMOTE_CLEANUP);
    emit(&Event::Done { status: Status::Cancelled, msg: t!("cancelled").to_string(), code: String::new(), path: String::new() });
    std::process::exit(0);
}

/// Stops the whole job; per-item failures are recorded and skipped.
struct Cancelled;

type Step<T> = Result<T, Cancelled>;

pub fn run() -> std::process::ExitCode {
    let stdin = io::stdin();
    let mut first = String::new();
    if stdin.lock().read_line(&mut first).is_err() {
        return std::process::ExitCode::FAILURE;
    }
    let spec: Spec = match serde_json::from_str(&first) {
        Ok(spec) => spec,
        Err(e) => {
            emit(&Event::Done { status: Status::Failed, msg: t!("invalid request: {}", e), code: c::INTERNAL.into(), path: String::new() });
            return std::process::ExitCode::FAILURE;
        }
    };
    // a job's SMB connections say once what they negotiated (rynasd's journal)
    crate::remote::smb::log_connections();
    crate::remote::sftp::log_connections();
    // every local path inside its own share, links included (rynas_files::confine)
    let _jail = Jail::enter();
    // an administrator's job never writes in a PC's backup folder (confine::refuse_pc_write)
    confine::set_guard(spec.pc_roots.clone());
    let Confined { spec, tops, refused } = match confine_spec(spec) {
        Ok(confined) => confined,
        Err(e) => {
            emit(&Event::Done { status: Status::Failed, msg: describe(&e), code: crate::fsops::io_code(&e).into(), path: String::new() });
            return std::process::ExitCode::SUCCESS;
        }
    };
    let shared = Arc::new(Shared::new(spec.limit));
    let reader = Arc::clone(&shared);
    // an extraction stopped removes what came out before it ends, maybe for a while: rynasd
    // ends it if it takes too long, and its clean-up run removes the rest
    let extracting = spec.op == Op::Extract;
    std::thread::spawn(move || {
        let watch = |shared: &Arc<Shared>| {
            if extracting {
                return;
            }
            let shared = Arc::clone(shared);
            std::thread::spawn(move || watch_cancel(shared));
        };
        for line in io::stdin().lock().lines() {
            let Ok(line) = line else { break };
            let Ok(cmd) = serde_json::from_str::<Command>(&line) else { continue };
            let mut s = reader.state.lock().unwrap();
            match cmd {
                Command::Pause => s.paused = true,
                Command::Resume => s.paused = false,
                Command::Cancel => {
                    if !s.cancel {
                        watch(&reader);
                    }
                    s.cancel = true;
                }
                Command::Limit { bps } => {
                    s.limit = bps;
                    s.limit_changed = true;
                }
                Command::Answer { id, action, all } => s.answer = Some((id, action, all)),
                Command::Policy { policy } => s.policy = Some(policy),
                Command::Skip { file, out: true } => {
                    s.out.insert(file);
                }
                Command::Skip { file, out: false } => {
                    s.out.remove(&file);
                }
            }
            reader.wake.notify_all();
        }
        // the daemon went away: nobody can answer or watch, stop cleanly
        let mut s = reader.state.lock().unwrap();
        if !s.cancel {
            watch(&reader);
        }
        s.cancel = true;
        reader.wake.notify_all();
    });

    let mut engine = Engine::new(spec, Arc::clone(&shared));
    engine.tops = tops;
    for (top, path, e) in refused {
        engine.error(&path, &e);
        let target = path.file_name().map(PathBuf::from).unwrap_or_default();
        emit(&Event::Failed { item: RetryItem { top, rel: PathBuf::new(), target, copied: false } });
    }
    let outcome = engine.run();
    // a cancel watchdog that already reported the end is ending the process
    if !shared.claim_end() {
        return std::process::ExitCode::SUCCESS;
    }
    let cancelled = shared.state.lock().unwrap().cancel;
    let (status, msg) = match outcome {
        Ok(()) => (Status::Ok, engine.summary()),
        // stopped by an error (a server out of reach), not by the user
        Err(Cancelled) if engine.fatal.is_some() && !cancelled => (Status::Failed, String::new()),
        Err(Cancelled) => {
            // deepest first; remove_dir leaves any folder that holds something
            for dir in engine.made_dirs.iter().rev() {
                let _ = fs::remove_dir(dir);
            }
            (Status::Cancelled, t!("cancelled").to_string())
        }
    };
    let status = if status == Status::Ok && engine.fatal.is_some() { Status::Failed } else { status };
    let (code, msg, path) = match engine.fatal.take() {
        Some((code, msg)) => (code.to_string(), msg, std::mem::take(&mut engine.fatal_path)),
        None => (String::new(), msg, String::new()),
    };
    engine.emit_progress(true);
    emit(&Event::Done { status, msg, code, path });
    std::process::ExitCode::SUCCESS
}

/// The job's local paths as real paths inside their shares ([`Spec::roots`]): a source is
/// the item itself (a link stays a link: copied, moved, deleted as one), the destination is
/// followed. Sources a link leads out of the share are left out, each with its error; a
/// destination out of the share fails the job. Remote paths stay as they are.
struct Confined {
    /// its `retry` items are real paths too ([`RetryItem::rel`])
    spec: Spec,
    /// the place each source had in the job's list
    tops: Vec<u32>,
    refused: Vec<(u32, PathBuf, io::Error)>,
}

/// See [`Confined`].
fn confine_spec(mut spec: Spec) -> io::Result<Confined> {
    let roots: Vec<_> = spec.roots.iter().filter_map(|p| Jail::admit(p).ok()).collect();
    let resolve = |path: &Path, follow: bool| -> io::Result<PathBuf> {
        let (root, rel) = roots
            .iter()
            .filter_map(|r| Some((r, r.rel_of(path)?)))
            .max_by_key(|(_, rel)| std::cmp::Reverse(rel.as_os_str().len()))
            .ok_or_else(confine::outside)?;
        root.resolve(rel, follow)
    };
    let mut refused = Vec::new();
    let mut sources = Vec::new();
    let mut tops = Vec::new();
    let given = std::mem::take(&mut spec.sources);
    for (top, src) in (0u32..).zip(given.iter().cloned()) {
        // a clean-up only takes the sources' names, below the destination
        if crate::remote::is_remote(&src) || spec.op == Op::Cleanup {
            sources.push(src);
            tops.push(top);
            continue;
        }
        // a synchronization's source is the folder it reads from: followed, as a destination
        match resolve(&src, spec.op == Op::Sync) {
            Ok(real) => {
                sources.push(real);
                tops.push(top);
            }
            Err(e) => refused.push((top, src, e)),
        }
    }
    spec.sources = sources;
    // of the items of a copy or a move: one for each that is left
    if matches!(spec.op, Op::Copy | Op::Move) && !spec.into.is_empty() {
        spec.into = tops.iter().filter_map(|&t| spec.into.get(t as usize).cloned()).collect();
    }
    for mut item in std::mem::take(&mut spec.retry) {
        // under a source refused above, which said so
        if !tops.contains(&item.top) {
            continue;
        }
        let below = |p: &Path| p.components().all(|c| matches!(c, std::path::Component::Normal(_)));
        let top = &given[item.top as usize];
        if !below(&item.rel) || !below(&item.target) || item.target.as_os_str().is_empty() {
            return Err(confine::outside());
        }
        let path = if item.rel.as_os_str().is_empty() { top.clone() } else { top.join(&item.rel) };
        item.rel = if crate::remote::is_remote(&path) { path } else { resolve(&path, false)? };
        spec.retry.push(item);
    }
    // a deletion's checks name its sources and their groups: resolved the same way, so they
    // match (one that does not resolve matches nothing, and its source stays)
    if spec.op == Op::Delete {
        for e in spec.expect.iter_mut().chain(spec.keep.iter_mut().flatten()) {
            if let Ok(real) = resolve(&e.path, false) {
                e.path = real;
            }
        }
    }
    if let Some(dest) = spec.dest.take() {
        spec.dest = Some(if crate::remote::is_remote(&dest) { dest } else { resolve(&dest, true)? });
    }
    Ok(Confined { spec, tops, refused })
}

fn emit(event: &Event) {
    let mut out = io::stdout().lock();
    let _ = serde_json::to_writer(&mut out, event);
    let _ = out.write_all(b"\n");
    let _ = out.flush();
}

/// How a whole copy gets its name: over what is there ([`rename_over`]) or never over
/// anything (`rename_noreplace`).
type Place = fn(&Path, &Path) -> io::Result<()>;

fn rename_over(from: &Path, to: &Path) -> io::Result<()> {
    fs::rename(from, to)
}

/// How long the originals of what a move to another disk copied may wait for the copies to be
/// written down ([`Engine::settle`]): one wait for the disk serves all the files of that time.
const LEAVE_AFTER: Duration = Duration::from_secs(5);
/// The same where the wait itself is long (a disk others are writing to): a move must not spend
/// most of its time waiting.
const LEAVE_AFTER_MAX: Duration = Duration::from_secs(60);

/// An item a move copied, its original still there.
struct Leaving {
    src: PathBuf,
    target: PathBuf,
    dir: bool,
    /// what a file was when it was copied: size, modification time (of a server: as its
    /// [`crate::remote::Ident`] says them)
    was: Option<(u64, i64, i64)>,
}

/// The original of `item` goes, on this NAS; a file that changed since it was copied stays.
fn leave(item: &Leaving) -> io::Result<()> {
    if item.dir {
        return fs::remove_dir(&item.src);
    }
    let now = match fs::symlink_metadata(&item.src) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        found => found?,
    };
    if item.was.is_some_and(|was| was != (now.len(), now.mtime(), now.mtime_nsec())) {
        return Err(changed_meanwhile());
    }
    fs::remove_file(&item.src)
}

/// The error of an original that is no longer the file that was copied.
fn changed_meanwhile() -> io::Error {
    rynas_files::fsops::coded(io::ErrorKind::Other, c::CONFLICT, t!("the original changed while it was being moved: it stays, copy it again"))
}

/// All that was written where `items` went is on its disk, the names too. `held`: the
/// destination as it was opened before anything was written ([`writeback::sync_fs`]).
fn sync_disks(items: &[Leaving], held: Option<&File>) -> io::Result<()> {
    let mut synced: Vec<u64> = Vec::new();
    if let Some(f) = held {
        writeback::sync_fs(f)?;
        synced.push(f.metadata()?.dev());
    }
    let mut last = None;
    for item in items {
        let Some(dir) = item.target.parent() else { continue };
        if last == Some(dir) {
            continue;
        }
        last = Some(dir);
        let dev = fs::metadata(dir)?.dev();
        if synced.contains(&dev) {
            continue;
        }
        synced.push(dev);
        // a folder that can be written in and not read: through what was made there
        match confine::open(dir).or_else(|_| File::open(&item.target)) {
            Ok(f) => writeback::sync_fs(&f)?,
            // SAFETY: no arguments, no errors
            Err(_) => unsafe { libc::sync() },
        }
    }
    Ok(())
}

struct Engine {
    spec: Spec,
    shared: Arc<Shared>,
    p: Progress,
    last_emit: Instant,
    apply_all: Option<Policy>,
    conflicts: u64,
    /// conflicts the user settled one by one
    answers: u64,
    /// folder the first source lives in: names of paths under no source are relative to it
    base: PathBuf,
    /// index of the source the last named path was under: jobs walk the sources in order,
    /// so the next path is almost always under it or the one after
    top: std::cell::Cell<usize>,
    window: (Instant, u64),
    buf: Vec<u8>,
    clone_works: Option<bool>,
    /// what stopped the job: an error code and the message
    fatal: Option<(&'static str, String)>,
    /// the item that stopped it, for the interface's own words ([`Engine::fail_about`])
    fatal_path: String,
    /// folders this job made: on cancel the ones left empty go
    made_dirs: Vec<PathBuf>,
    /// of the bytes to do, the holes of the files ([`has_holes`]): a local copy keeps them
    holes: u64,
    /// what a move copied, the originals still there ([`Engine::settle`]), and since when
    leaving: Vec<Leaving>,
    leaving_since: Instant,
    /// how long they may wait: [`LEAVE_AFTER`], more after a long wait for the disk
    leave_after: Duration,
    /// the local folder written in, open since before the first write
    held: Option<File>,
    /// what was finished on a removable drive and may not be on it yet
    ahead: writeback::Ahead,
    /// of a move: the files the drive did not take, until [`Engine::settle`] keeps their originals
    not_taken: HashMap<PathBuf, io::Error>,
    /// Items with an adapted name kept beside another of that name, and where they went.
    beside: HashMap<PathBuf, PathBuf>,
    files: Files,
    /// whether the item in hand gets names the destination takes, and those of the folders
    /// items were picked in
    adapt: bool,
    siblings: HashMap<PathBuf, HashMap<String, String>>,
    /// [`Confined::tops`]
    tops: Vec<u32>,
}

impl Engine {
    fn new(spec: Spec, shared: Arc<Shared>) -> Self {
        let base = spec.sources.first().and_then(|s| s.parent()).map(Path::to_path_buf).unwrap_or_default();
        Self {
            not_taken: HashMap::new(),
            beside: HashMap::new(),
            files: Files::new(matches!(spec.op, Op::Copy | Op::Move | Op::Sync)),
            tops: (0..spec.sources.len() as u32).collect(),
            spec,
            shared,
            p: Progress::default(),
            last_emit: Instant::now() - EMIT_EVERY,
            apply_all: None,
            conflicts: 0,
            answers: 0,
            base,
            top: std::cell::Cell::new(0),
            window: (Instant::now(), 0),
            buf: Vec::new(),
            clone_works: None,
            fatal: None,
            fatal_path: String::new(),
            made_dirs: Vec::new(),
            holes: 0,
            leaving: Vec::new(),
            leaving_since: Instant::now(),
            leave_after: LEAVE_AFTER,
            held: None,
            ahead: writeback::Ahead::default(),
            adapt: false,
            siblings: HashMap::new(),
        }
    }

    /// `path` as progress and errors name it: relative to the folder of the source it is
    /// under, so a job over items of several folders (flat view, search hits) never shows a
    /// real path of the NAS.
    fn display(&self, path: &Path) -> String {
        let rel = match self.top_of(path) {
            Some(i) => under_top(&self.spec.sources[i], path),
            None => path.strip_prefix(&self.base).unwrap_or(path),
        };
        rel.to_string_lossy().into_owned()
    }

    /// The source `path` is, or is under.
    fn top_of(&self, path: &Path) -> Option<usize> {
        let sources = &self.spec.sources;
        let n = sources.len();
        let hint = self.top.get();
        // from the last source onwards: one or two comparisons per path, not one per source
        let found = (0..n).map(|k| (hint + k) % n).find(|&i| path.starts_with(&sources[i]));
        if let Some(i) = found {
            self.top.set(i);
        }
        found
    }

    /// After the error that said why: `src`, a file or a folder with all in it, is not at
    /// `target`; told apart so that it can be tried again on its own. `copied`: it is, but
    /// its original could not be removed.
    fn failed(&mut self, src: &Path, target: &Path, copied: bool) {
        self.files.set(src, FileState::Failed);
        if !matches!(self.spec.op, Op::Copy | Op::Move) {
            return;
        }
        let Some(i) = self.top_of(src) else { return };
        let rel = src.strip_prefix(&self.spec.sources[i]).unwrap_or(Path::new("")).to_path_buf();
        let Some(target) = self.spec.dest.as_ref().and_then(|d| target.strip_prefix(d).ok()).map(Path::to_path_buf) else { return };
        emit(&Event::Failed { item: RetryItem { top: self.tops[i], rel, target, copied } });
    }

    /// Whether what is copied from `src` to `dest` gets names that place takes.
    fn adapts(&self, src: &Path, dest: &Path) -> bool {
        destname::refuses(dest, &self.spec.remotes) && !src.parent().is_some_and(|d| destname::same_place(d, dest))
    }

    /// The name a source gets in `dest`. `list` tells what is in its folder: an item of it may
    /// have the adapted name already.
    fn top_name(&mut self, src: &Path, dest: &Path, list: impl FnOnce(&Path) -> Vec<String>) -> OsString {
        let own = src.file_name().unwrap_or_default().to_os_string();
        self.adapt = self.adapts(src, dest);
        if matches!(self.spec.op, Op::Copy | Op::Move)
            && let Some(to) = self.top_of(src).filter(|&i| self.spec.sources[i] == src).and_then(|i| self.spec.into.get(i))
        {
            return to.into();
        }
        let Some(name) = own.to_str().filter(|n| self.adapt && destname::fit(n) != *n) else { return own };
        let dir = src.parent().unwrap_or(Path::new("/"));
        let all = self.siblings.entry(dir.to_path_buf()).or_insert_with(|| {
            let names = list(dir);
            destname::fit_all(names.iter().map(String::as_str))
        });
        all.get(name).cloned().unwrap_or_else(|| destname::fit(name).into_owned()).into()
    }

    /// Whether `name` is not the item's own but one the destination takes.
    fn renamed(&self, src: &Path, name: &OsStr) -> bool {
        self.adapt && src.file_name() != Some(name) && src.file_name().and_then(OsStr::to_str).is_some_and(|n| destname::fit(n) != n)
    }

    /// `src` goes to `other`, its `target` being taken: remembered when that name was adapted.
    fn keep_beside(&mut self, src: &Path, target: &Path, other: &Path) {
        if target.file_name().is_some_and(|n| self.renamed(src, n)) {
            self.beside.insert(src.to_path_buf(), other.to_path_buf());
        }
    }

    /// `src` is at the destination under an adapted name; `fresh`: nothing had it before.
    fn note_name(&mut self, src: &Path, to: &str, fresh: bool) {
        self.p.adapted += 1;
        self.files.named(src, to);
        if matches!(self.spec.op, Op::Copy | Op::Move)
            && self.top_of(src).is_some_and(|i| self.spec.sources[i] == src)
            && let Some(src) = src.file_name().and_then(OsStr::to_str)
        {
            emit(&Event::Landed(Landed { src: src.to_string(), to: to.to_string(), fresh }));
        }
    }

    /// Whether the user took out `src`, or a file in it.
    fn taken_out(&self, src: &Path) -> bool {
        let mut range = self.files.under(src);
        let s = self.shared.state.lock().unwrap();
        !s.out.is_empty() && range.any(|i| s.out.contains(&i))
    }

    /// The state of an item skipped because of its name: without an answer of its own (they
    /// were `asked` before it), it was there already.
    fn skipped_state(&self, asked: u64) -> FileState {
        if self.answers == asked { FileState::Exists } else { FileState::Skipped }
    }

    fn emit_progress(&mut self, force: bool) {
        if force || self.last_emit.elapsed() >= EMIT_EVERY {
            self.last_emit = Instant::now();
            if let Some(news) = self.files.news() {
                emit(&news);
            }
            emit(&Event::Progress(self.p.clone()));
        }
    }

    fn error(&mut self, path: &Path, e: &io::Error) {
        self.error_code(path, crate::fsops::io_code(e), describe(e));
    }

    fn error_msg(&mut self, path: &Path, msg: String) {
        self.error_code(path, c::INTERNAL, msg);
    }

    fn error_code(&mut self, path: &Path, code: &'static str, msg: String) {
        self.p.errors += 1;
        emit(&Event::Error { path: self.display(path), msg, code: code.into() });
        // a deletion, a change of permissions: tried again from the item picked
        if matches!(self.spec.op, Op::Delete | Op::Perms)
            && let Some(i) = self.top_of(path)
        {
            emit(&Event::Failed { item: RetryItem { top: self.tops[i], rel: PathBuf::new(), target: PathBuf::new(), copied: false } });
        }
    }

    /// Whether `src` is the top of a read-only snapshot, which is never moved nor deleted
    /// ([`crate::fsops::refuse_snapshot`]): the error is counted for it.
    fn snapshot_refused(&mut self, src: &Path) -> bool {
        match crate::fsops::refuse_snapshot(src) {
            Ok(()) => false,
            Err(e) => {
                self.error_code(src, c::READ_ONLY, e.message);
                self.p.files_done += 1;
                true
            }
        }
    }

    /// An item that failed while being written to `target`. When the user may not write
    /// into the destination folder, the error names that place (`<destination>/…`, the way
    /// the file manager shows it) instead of the source item, so the interface can point at
    /// the permissions of the shared folder there.
    fn write_error(&mut self, src: &Path, target: &Path, e: &io::Error) {
        let code = crate::fsops::io_code(e);
        if code == c::PERMISSION_DENIED
            && let Some(dir) = target.parent()
            && !crate::fsops::access(dir, libc::W_OK | libc::X_OK)
        {
            self.p.errors += 1;
            let msg = t!("you are not allowed to write to the folder “{}”", self.dest_display(dir));
            emit(&Event::Error { path: self.dest_display(target), msg, code: code.into() });
            return;
        }
        self.error(src, e);
    }

    /// A path under the destination, as `<destination folder name>/<path below it>`.
    fn dest_display(&self, p: &Path) -> String {
        let Some(dest) = &self.spec.dest else { return p.display().to_string() };
        let top = dest.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| dest.display().to_string());
        match p.strip_prefix(dest) {
            Ok(rel) if rel.as_os_str().is_empty() => top,
            Ok(rel) => format!("{top}/{}", rel.display()),
            Err(_) => p.display().to_string(),
        }
    }

    /// Stops the job with this error.
    fn fail(&mut self, code: &'static str, msg: String) {
        self.fatal = Some((code, msg));
        self.fatal_path.clear();
    }

    /// [`Engine::fail`] about one item (a folder), named apart from the English message
    /// (`Event::Done::path`) so the interface can say it in its own language.
    fn fail_about(&mut self, code: &'static str, msg: String, path: String) {
        self.fatal = Some((code, msg));
        self.fatal_path = path;
    }

    /// Between two chunks: honours pause, cancel and the speed limit, and
    /// reports progress now and then.
    fn checkpoint(&mut self) -> Step<()> {
        let mut paused_here = false;
        {
            let mut s = self.shared.state.lock().unwrap();
            loop {
                if s.cancel {
                    return Err(Cancelled);
                }
                if !s.paused {
                    break;
                }
                if !self.p.paused {
                    self.p.paused = true;
                    drop(s);
                    self.emit_progress(true);
                    s = self.shared.state.lock().unwrap();
                }
                paused_here = true;
                s = self.shared.wake.wait_timeout(s, Duration::from_millis(500)).unwrap().0;
            }
            if s.limit_changed {
                s.limit_changed = false;
                paused_here = true;
            }
        }
        if paused_here {
            self.p.paused = false;
            self.window = (Instant::now(), 0);
            self.emit_progress(true);
        }
        self.throttle()?;
        self.emit_progress(false);
        Ok(())
    }

    fn throttle(&mut self) -> Step<()> {
        loop {
            let limit = self.shared.state.lock().unwrap().limit;
            if limit == 0 {
                return Ok(());
            }
            let due = Duration::from_secs_f64(self.window.1 as f64 / limit as f64);
            let elapsed = self.window.0.elapsed();
            if due <= elapsed {
                // a fresh window every few seconds keeps a change of limit quick to take effect
                if elapsed > Duration::from_secs(3) {
                    self.window = (Instant::now(), 0);
                }
                return Ok(());
            }
            std::thread::sleep((due - elapsed).min(Duration::from_millis(200)));
            if self.shared.state.lock().unwrap().cancel {
                return Err(Cancelled);
            }
            self.emit_progress(false);
        }
    }

    fn advance(&mut self, n: u64) {
        self.p.bytes_done += n;
        self.p.current_done += n;
        self.window.1 += n;
    }

    /// `n` bytes done without moving data (a reflink clone, a rename): the bar moves, the
    /// speed and the bandwidth limit's window do not.
    fn free(&mut self, n: u64) {
        self.p.bytes_done += n;
        self.p.bytes_free += n;
        self.p.current_done += n;
    }

    /// `n` bytes counted as done that the verification will never read (skipped, renamed):
    /// with verification on they count towards its share too, so it reaches the end.
    fn unverified(&mut self, n: u64) {
        if self.spec.verify {
            self.p.verify_skip += n;
        }
    }

    /// A file of `len` bytes failed after `bytes_done` and `verify_bytes` were `start`: it
    /// counts as handled, whatever part of it was copied or verified, so the bar and the
    /// verify share still reach their end. The phase it was in (the verify pass) is undone.
    fn file_failed(&mut self, start: (u64, u64), len: u64, phase: String) {
        // the part never copied is counted as done, not as moved
        let rest = (start.0 + len).saturating_sub(self.p.bytes_done);
        self.p.bytes_done += rest;
        self.p.bytes_free += rest;
        let verified = self.p.verify_bytes.saturating_sub(start.1);
        self.unverified(len.saturating_sub(verified));
        self.p.phase = phase;
    }

    fn run(&mut self) -> Step<()> {
        if !matches!(self.spec.op, Op::Delete | Op::Cleanup | Op::Perms)
            && let Some(dest) = self.spec.dest.clone().filter(|d| !crate::remote::is_remote(d))
        {
            self.held = confine::open(&dest).ok();
            self.p.removable = rynas_files::jobs::queue::removable(&dest);
            if self.p.removable {
                writeback::on_removable();
            }
        }
        self.work()?;
        if self.p.removable && self.fatal.is_none() { self.flush() } else { Ok(()) }
    }

    /// The file `target` is whole on a removable drive: it goes there now, and the copy waits
    /// when too much is still on its way ([`writeback::Ahead`]).
    fn finished(&mut self, src: &Path, target: &Path) {
        if !self.p.removable {
            return;
        }
        // one that cannot be read back is left to the last wait
        let Ok(file) = confine::open(target) else { return };
        let lost = self.ahead.push(file, src, target);
        self.not_written(lost);
    }

    /// Files counted as done that the drive did not take after all: failed, to be tried again.
    /// Those of a move are told by [`Engine::settle`], which keeps their originals: the system
    /// may say such an error only once, here.
    fn not_written(&mut self, lost: Vec<writeback::Lost>) {
        if self.spec.op == Op::Move {
            self.not_taken.extend(lost.into_iter().map(|l| (l.src, l.error)));
            return;
        }
        for l in lost {
            self.error(&l.src, &l.error);
            self.failed(&l.src, &l.target, false);
        }
    }

    /// The end of a job on a removable drive: done only once the drive has everything. The wait
    /// cannot be stopped, so it is a thread's; a cancel only stops waiting for it.
    fn flush(&mut self) -> Step<()> {
        self.p.phase = "flush".into();
        self.p.method = "flush".into();
        self.emit_progress(true);
        let mut ahead = std::mem::take(&mut self.ahead);
        let held = self.held.take();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let lost = ahead.finish();
            let synced = match held {
                Some(f) => writeback::sync_fs(&f),
                // a folder that can be written in and not read
                // SAFETY: no arguments, no errors
                None => {
                    unsafe { libc::sync() };
                    Ok(())
                }
            };
            let _ = tx.send((lost, synced));
        });
        loop {
            match rx.recv_timeout(Duration::from_millis(200)) {
                Ok((lost, synced)) => {
                    self.not_written(lost);
                    let Err(e) = synced else { return Ok(()) };
                    self.fail(crate::fsops::io_code(&e), t!("the drive did not write down everything it was given: {}", describe(&e)));
                    return Ok(());
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                    self.fail(c::INTERNAL, t!("the drive did not write down everything it was given: {}", "?"));
                    return Ok(());
                }
            }
            if self.shared.state.lock().unwrap().cancel {
                return Err(Cancelled);
            }
            self.emit_progress(false);
        }
    }

    fn work(&mut self) -> Step<()> {
        // a local destination is cleaned whatever the sources were (a copy from a server
        // cancelled mid-file leaves its temporary file here)
        if self.spec.op == Op::Cleanup && self.spec.dest.as_deref().is_some_and(|d| !crate::remote::is_remote(d)) {
            self.cleanup();
            return Ok(());
        }
        if self.spec.sources.iter().chain(&self.spec.dest).any(|p| crate::remote::is_remote(p)) {
            return self.remote_run();
        }
        match self.spec.op {
            Op::Delete => self.delete(),
            Op::Copy | Op::Move => self.transfer(),
            Op::Sync => self.sync(),
            Op::Compress => self.compress(),
            Op::Extract => self.extract(),
            Op::Perms => self.perms(),
            Op::Cleanup => {
                self.cleanup();
                Ok(())
            }
        }
    }

    /// The leftovers of a job the restart cut short: ".name.rynas-part"
    /// files and ".rynas-x-…" extraction folders, in the destination and
    /// in the trees it was copying into. Browser uploads abandoned there for
    /// a day go too. Nothing else is touched.
    fn cleanup(&mut self) {
        let Some(dest) = self.spec.dest.clone() else { return };
        let clean = |dir: &Path, deep: bool, stack: &mut Vec<PathBuf>, seen: &mut usize| {
            let Ok(items) = confine::read_dir(dir) else { return };
            // an administrator's clean-up has the job's powers: never in a PC's backup folder
            if confine::refuse_pc_write(dir, false).is_err() {
                return;
            }
            for item in items.flatten() {
                *seen += 1;
                let name = item.file_name();
                let Ok(kind) = item.file_type() else { continue };
                // a temporary file a live job is writing (another job into the same folder)
                // is never taken away: held ones and live workers' folders stay
                if leftover(&name, &kind, || item.metadata().ok(), std::time::SystemTime::now()) && !in_use(&item.path(), &name) {
                    let _ = if kind.is_dir() { fs::remove_dir_all(item.path()) } else { fs::remove_file(item.path()) };
                } else if deep && kind.is_dir() {
                    stack.push(item.path());
                }
            }
        };
        let mut seen = 0usize;
        let mut stack = Vec::new();
        // the destination at its top level, the trees of the job's items in full
        clean(&dest, false, &mut stack, &mut seen);
        for src in self.spec.sources.clone() {
            if src.file_name().is_some() {
                stack.push(dest.join(self.top_name(&src, &dest, names_in)));
            }
            // an archive whose names the destination does not take was opened beside itself
            if self.spec.cleanup_of == Some(Op::Extract)
                && self.adapt
                && let Some(dir) = src.parent()
            {
                clean(dir, false, &mut Vec::new(), &mut seen);
            }
        }
        stack.extend(self.spec.into.iter().filter_map(|n| plain_rel(n)).map(|n| dest.join(n)).filter(|p| fs::symlink_metadata(p).is_ok_and(|m| m.is_dir())));
        // an extraction into a folder made for it: one of the names it could get, known by
        // what was left in it, gone too when nothing else is there
        if self.spec.cleanup_of == Some(Op::Extract) && self.spec.into_folder {
            for name in self.spec.sources.iter().filter_map(|s| s.file_name()) {
                let name = name.to_string_lossy();
                for dir in names_tried(&dest, OsStr::new(&folder_name(&dest, &name)), "").take_while(|d| fs::symlink_metadata(d).is_ok()) {
                    if confine::read_dir(&dir).is_ok_and(|rd| rd.flatten().any(|e| e.file_name().as_bytes().starts_with(b".rynas-x-"))) {
                        clean(&dir, false, &mut stack, &mut seen);
                        let _ = fs::remove_dir(&dir);
                    }
                }
            }
        }
        // the clean-up of a synchronization (its members kept, `cleanup_of` says it was one;
        // an extraction's members are paths inside its archive, never walked here): it wrote
        // at its members' paths, deep in dest — their folders at their top level, the
        // folders it was copying in full (only leftovers not in use ever go)
        if self.spec.cleanup_of == Some(Op::Sync) {
            let members = if self.spec.into.is_empty() { &self.spec.members } else { &self.spec.into };
            let rels: Vec<PathBuf> = members.iter().filter_map(|m| plain_rel(m)).collect();
            let mut dirs: Vec<PathBuf> = rels.iter().filter_map(|r| r.parent().map(|p| dest.join(p))).collect();
            dirs.sort();
            dirs.dedup();
            for d in dirs {
                clean(&d, false, &mut stack, &mut seen);
            }
            stack.extend(rels.iter().map(|r| dest.join(r)).filter(|p| fs::symlink_metadata(p).is_ok_and(|m| m.is_dir())));
        }
        while let Some(dir) = stack.pop() {
            if seen > 500_000 {
                return;
            }
            clean(&dir, true, &mut stack, &mut seen);
        }
    }

    fn summary(&self) -> String {
        let mut parts = vec![];
        if self.p.skipped > 0 {
            parts.push(t!("{} skipped", self.p.skipped));
        }
        if self.p.errors > 0 {
            parts.push(t!("{} errors", self.p.errors));
        }
        if parts.is_empty() { t!("complete") } else { t!("complete: {}", parts.join(", ")) }
    }

    // ---- copy and move ----

    fn transfer(&mut self) -> Step<()> {
        let Some(dest) = self.spec.dest.clone() else {
            self.fail(c::INVALID_VALUE, t!("no destination"));
            return Ok(());
        };
        let moving = self.spec.op == Op::Move;
        let sources = self.spec.sources.clone();

        if !self.can_write(&dest) {
            return Ok(());
        }
        // refuse a folder into itself before touching anything
        let dest_real = fs::canonicalize(&dest).unwrap_or_else(|_| dest.clone());
        for src in &sources {
            let src_real = fs::canonicalize(src).unwrap_or_else(|_| src.clone());
            if fs::symlink_metadata(src).is_ok_and(|m| m.is_dir()) && dest_real.starts_with(&src_real) {
                let name = self.display(src);
                self.fail_about(c::INTO_ITSELF, t!("“{}” cannot be copied or moved into itself", name), name);
                return Ok(());
            }
        }

        if !self.spec.retry.is_empty() {
            return self.transfer_failed(&dest, moving);
        }
        // moves inside one subvolume are renames: no scan, no data
        let mut slow = Vec::new();
        if moving {
            self.p.phase = "move".into();
            self.p.method = "rename".into();
            self.p.files_total = sources.len() as u64;
            for src in sources {
                self.checkpoint()?;
                if src.file_name().is_none() {
                    continue;
                }
                let target = dest.join(self.top_name(&src, &dest, names_in));
                if src == target {
                    self.p.skipped += 1;
                    self.p.files_done += 1;
                    continue;
                }
                // a PC's backup folder, or one that holds it, never moves away
                if let Err(e) = confine::refuse_pc_write(&src, true) {
                    self.error(&src, &e);
                    self.failed(&src, &target, false);
                    self.p.files_done += 1;
                    continue;
                }
                if self.snapshot_refused(&src) {
                    self.failed(&src, &target, false);
                    continue;
                }
                self.p.current = self.display(&src);
                match rename_noreplace(&src, &target) {
                    Ok(()) => {
                        self.p.files_done += 1;
                        self.p.instant += 1;
                    }
                    Err(e) if e.raw_os_error() == Some(libc::EXDEV) || e.kind() == io::ErrorKind::AlreadyExists => {
                        slow.push(src)
                    }
                    Err(e) => {
                        self.write_error(&src, &target, &e);
                        self.failed(&src, &target, false);
                        self.p.files_done += 1;
                    }
                }
            }
            if slow.is_empty() {
                return Ok(());
            }
            // what is left is counted again by the scan
            self.p.files_total = self.p.files_done;
        } else {
            slow = sources;
        }

        self.scan(&slow)?;
        if !self.room_for(&slow, &dest) {
            return Ok(());
        }
        self.p.phase = if moving { "move" } else { "copy" }.into();
        let result: Step<()> = slow.iter().filter(|s| s.file_name().is_some()).try_for_each(|src| {
            let name = self.top_name(src, &dest, names_in);
            self.item(src, &dest, &name, moving, true)
        });
        // after a cancel too: what was copied whole has moved (or, when the disk takes longer than
        // `CANCEL_GRACE`, is in both places)
        self.settle(&leave);
        result?;
        self.p.current.clear();
        self.p.current_size = 0;
        self.p.current_done = 0;
        Ok(())
    }

    /// Only the items that failed the time before ([`Spec::retry`]), each to its own place.
    fn transfer_failed(&mut self, dest: &Path, moving: bool) -> Step<()> {
        let items = self.spec.retry.clone();
        let mut todo = Vec::new();
        for item in &items {
            let (src, target) = (&item.rel, dest.join(&item.target));
            if moving && self.snapshot_refused(src) {
                self.failed(src, &target, false);
                continue;
            }
            // copied already: only the original is left to remove
            let same = |a: Metadata, b: Metadata| a.is_file() && b.is_file() && a.len() == b.len() && (a.mtime() - b.mtime()).abs() <= 2;
            if moving && item.copied && fs::symlink_metadata(src).and_then(|a| Ok(same(a, fs::symlink_metadata(&target)?))).unwrap_or(false) {
                self.checkpoint()?;
                self.p.files_total += 1;
                self.p.files_done += 1;
                if let Err(e) = confine::refuse_pc_write(src, true).and_then(|()| fs::remove_file(src)) {
                    self.error_msg(src, t!("copied, but the original cannot be deleted: {}", describe(&e)));
                    self.failed(src, &target, true);
                }
                continue;
            }
            todo.push((src.clone(), target));
        }
        let sources: Vec<PathBuf> = todo.iter().map(|(s, _)| s.clone()).collect();
        self.scan(&sources)?;
        if !self.room_for(&sources, dest) {
            return Ok(());
        }
        self.p.phase = if moving { "move" } else { "copy" }.into();
        let result: Step<()> = todo.iter().try_for_each(|(src, target)| {
            let (Some(name), Some(dir)) = (target.file_name(), target.parent().and_then(|d| d.strip_prefix(dest).ok())) else { return Ok(()) };
            // a private folder is made only by its own copy, closed from the start
            let made = if self.private(src) { Ok(dest.join(dir)) } else { sync_dir(dest, dir) };
            match made {
                Ok(dir) => {
                    self.adapt = self.adapts(src, &dir);
                    self.item(src, &dir, name, moving, false)?;
                }
                Err(e) => {
                    self.write_error(src, target, &e);
                    self.failed(src, target, false);
                    self.pass_tree(src);
                }
            }
            Ok(())
        });
        self.settle(&leave);
        result?;
        if moving {
            for item in &items {
                let Some(top) = self.top_of(&item.rel).map(|i| self.spec.sources[i].clone()) else { continue };
                // the folders kept for what had failed go once empty
                for dir in item.rel.ancestors().skip(1).take_while(|d| d.starts_with(&top)) {
                    if confine::refuse_pc_write(dir, true).and_then(|()| fs::remove_dir(dir)).is_err() {
                        break;
                    }
                }
            }
        }
        self.p.current.clear();
        self.p.current_size = 0;
        self.p.current_done = 0;
        Ok(())
    }

    /// Keeps `item` for the next [`Engine::settle`]: true when that is due.
    fn leave_later(&mut self, item: Leaving) -> bool {
        if self.leaving.is_empty() {
            self.leaving_since = Instant::now();
        }
        self.leaving.push(item);
        self.leaving_since.elapsed() >= self.leave_after
    }

    /// The originals of what a move copied go, once the copies and their names are on the
    /// disk: a power cut or a disk pulled out right after must not leave neither. `leave`
    /// removes one of them.
    fn settle(&mut self, leave: &dyn Fn(&Leaving) -> io::Result<()>) {
        let items = std::mem::take(&mut self.leaving);
        if items.is_empty() {
            return;
        }
        let method = std::mem::replace(&mut self.p.method, "flush".into());
        self.emit_progress(true);
        let started = Instant::now();
        let lost = self.ahead.finish();
        self.not_written(lost);
        let synced = sync_disks(&items, self.held.as_ref());
        self.leave_after = (started.elapsed() * 4).clamp(LEAVE_AFTER, LEAVE_AFTER_MAX);
        self.p.method = method;
        let mut lost: Option<String> = None;
        for item in &items {
            let not_taken = self.not_taken.remove(&item.src);
            if let Err(e) = synced.as_ref().and(not_taken.as_ref().map_or(Ok(&()), Err)) {
                // not surely there: every original stays
                if !item.dir {
                    self.error(&item.src, e);
                    self.failed(&item.src, &item.target, false);
                }
                continue;
            }
            // a server that stopped answering is not asked again for each of them
            let result = match &lost {
                Some(why) => Err(io::Error::other(why.clone())),
                None => leave(item),
            };
            if let Err(e) = &result
                && crate::remote::retryable(e)
            {
                lost = Some(describe(e));
            }
            self.left(item, result);
        }
    }

    /// What became of the original of `item`.
    fn left(&mut self, item: &Leaving, result: io::Result<()>) {
        match result {
            Ok(()) if item.dir => {
                // the folder itself moved: a cancel takes away only those made for what was
                // not copied, never the only one left
                if let Some(i) = self.made_dirs.iter().rposition(|d| *d == item.target) {
                    self.made_dirs.remove(i);
                }
                if let Some((_, parts)) = crate::remote::split_path(&item.target) {
                    self.shared.remote.lock().unwrap().dirs.retain(|d| *d != parts);
                }
            }
            Ok(()) => {}
            // a skipped or failed child keeps the source folder: that is right
            Err(_) if item.dir => {}
            Err(e) if crate::fsops::io_code(&e) == c::CONFLICT => {
                self.error(&item.src, &e);
                self.failed(&item.src, &item.target, false);
            }
            Err(e) => {
                self.error_msg(&item.src, t!("copied, but the original cannot be deleted: {}", describe(&e)));
                self.failed(&item.src, &item.target, true);
            }
        }
    }

    /// Folder synchronization: each of `members`, a path below the one source, copied to
    /// the same path below dest (its folders made as needed), replacing a file there.
    /// Nothing is deleted here: what the other side lacks goes with a deletion job of its
    /// own. Every member is resolved inside the source's share and every folder made or
    /// entered in dest inside its share ([`confine`]): a link planted on the way leads
    /// nowhere else.
    fn sync(&mut self) -> Step<()> {
        let (Some(dest), [root]) = (self.spec.dest.clone(), self.spec.sources.as_slice()) else {
            self.fail(c::INVALID_VALUE, t!("invalid synchronization"));
            return Ok(());
        };
        let root = root.clone();
        if !self.can_write(&dest) {
            return Ok(());
        }
        let (src_real, dest_real) = (fs::canonicalize(&root).unwrap_or_else(|_| root.clone()), fs::canonicalize(&dest).unwrap_or_else(|_| dest.clone()));
        if src_real.starts_with(&dest_real) || dest_real.starts_with(&src_real) {
            self.fail(c::INVALID_VALUE, t!("a folder is not synchronized with one inside it or holding it"));
            return Ok(());
        }
        let share = match share_of(&src_real, &src_real) {
            Ok(share) => share,
            Err(e) => {
                self.fail(crate::fsops::io_code(&e), describe(&e));
                return Ok(());
            }
        };
        // plain relative paths only, each resolved inside the source's share
        self.adapt = destname::refuses(&dest, &[]) && !destname::same_place(&root, &dest);
        let mut items: Vec<(PathBuf, PathBuf, PathBuf)> = Vec::new();
        for (i, m) in self.spec.members.clone().into_iter().enumerate() {
            let (Some(rel), Some(to)) = (plain_rel(&m), plain_rel(self.spec.into.get(i).unwrap_or(&m))) else {
                self.error_msg(&root.join(&m), t!("invalid path"));
                continue;
            };
            let joined = root.join(&rel);
            let found = share.rel_of(&joined).ok_or_else(confine::outside).and_then(|r| share.resolve(r, false));
            match found {
                Ok(src) => items.push((rel, to, src)),
                Err(e) => self.error(&joined, &e),
            }
        }
        let sources: Vec<PathBuf> = items.iter().map(|(.., src)| src.clone()).collect();
        self.scan(&sources)?;
        if !self.room_for(&sources, &dest) {
            return Ok(());
        }
        self.p.phase = "copy".into();
        // what the comparison saw of both sides, by member
        let seen_src: std::collections::HashMap<PathBuf, Option<Seen>> = self.spec.expect.iter().map(|e| (e.path.clone(), e.seen)).collect();
        let seen_dest: std::collections::HashMap<PathBuf, Option<Seen>> = self.spec.expect_dest.iter().map(|e| (e.path.clone(), e.seen)).collect();
        let checked = !seen_src.is_empty();
        let recycle = self.spec.recycle.clone();
        for (rel, to, src) in items {
            let Some(name) = to.file_name().map(OsStr::to_os_string) else { continue };
            // either side changed since the comparison: left alone (the choice was made on
            // what it was)
            if checked {
                let src_ok = seen_src.get(&rel).is_some_and(|was| Seen::still(was.as_ref(), &src));
                let dest_ok = seen_dest.get(&rel).is_none_or(|was| Seen::still(was.as_ref(), &dest.join(&to)));
                if !src_ok || !dest_ok {
                    self.error_msg(&src, t!("changed since the comparison: not synchronized"));
                    self.files.set(&src, FileState::Failed);
                    match fs::symlink_metadata(&src) {
                        Ok(meta) if meta.is_dir() => self.skip_tree(&src),
                        Ok(meta) => self.skip(&meta),
                        Err(_) => {}
                    }
                    continue;
                }
            }
            let made = match to.parent() {
                Some(parent) if !parent.as_os_str().is_empty() => sync_dir(&dest, parent),
                _ => Ok(dest.clone()),
            };
            let dest_dir = match made {
                Ok(d) => d,
                Err(e) => {
                    self.error(&dest.join(to.parent().unwrap_or(Path::new(""))), &e);
                    self.files.set(&src, FileState::Failed);
                    match fs::symlink_metadata(&src) {
                        Ok(meta) if meta.is_dir() => self.skip_tree(&src),
                        Ok(meta) => self.skip(&meta),
                        Err(_) => {}
                    }
                    continue;
                }
            };
            // a file about to be replaced goes to the destination's recycle bin first (asked
            // for when the share has one: never replaced for good then)
            let target = dest_dir.join(&name);
            if !recycle.is_empty() && fs::symlink_metadata(&target).is_ok_and(|m| !m.is_dir()) {
                let binned = match recycle_target(&recycle, &target) {
                    Bin::Recycle(root, rel_in) => to_recycle(&root, &rel_in, &target),
                    Bin::Permanent => Ok(()),
                    Bin::Missing => Err(t!("the recycle bin cannot take the file it would replace: not replaced")),
                };
                if let Err(why) = binned {
                    self.error_msg(&src, why);
                    self.files.set(&src, FileState::Failed);
                    match fs::symlink_metadata(&src) {
                        Ok(meta) if meta.is_dir() => self.skip_tree(&src),
                        Ok(meta) => self.skip(&meta),
                        Err(_) => {}
                    }
                    continue;
                }
            }
            self.item(&src, &dest_dir, &name, false, false)?;
        }
        self.p.current.clear();
        self.p.current_size = 0;
        self.p.current_done = 0;
        Ok(())
    }

    fn scan(&mut self, sources: &[PathBuf]) -> Step<()> {
        self.p.phase = "scan".into();
        self.p.scanning = true;
        let mut seen = 0u64;
        // the folders the walk is in: how long the list was when it entered them
        let mut within = Vec::new();
        walk_in_order(sources, |path, meta| {
            let Some(meta) = meta else {
                self.files.leave(path, within.pop().unwrap_or_default());
                return Ok(());
            };
            seen += 1;
            if seen.is_multiple_of(512) {
                self.checkpoint()?;
            }
            if meta.is_dir() {
                self.p.dirs += 1;
                within.push(self.files.count());
            } else {
                let size = if meta.is_file() { meta.len() } else { 0 };
                self.p.files_total += 1;
                self.p.bytes_total += size;
                self.holes += size.saturating_sub(meta.blocks().saturating_mul(512));
                if self.files.on {
                    let shown = self.display(path);
                    self.files.add(path, size, || shown);
                }
            }
            Ok(())
        })?;
        self.p.scanning = false;
        self.emit_progress(true);
        Ok(())
    }

    /// Fails the job at once when the user may not write into `dest`: else
    /// every item would fail on its own, after the whole scan.
    fn can_write(&mut self, dest: &Path) -> bool {
        // never into a PC's backup folder, whatever path leads there
        if let Err(e) = confine::refuse_pc_write(dest, false) {
            self.fail(crate::fsops::io_code(&e), describe(&e));
            return false;
        }
        if crate::fsops::access(dest, libc::W_OK | libc::X_OK) {
            return true;
        }
        let name = dest.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| dest.display().to_string());
        self.fail_about(c::PERMISSION_DENIED, t!("you are not allowed to write to the folder “{}”", name), name);
        false
    }

    /// Fails the job early when the data cannot fit. A copy inside one
    /// btrfs mount may become clones that take no room, so it is let go.
    fn room_for(&mut self, sources: &[PathBuf], dest: &Path) -> bool {
        let Some((free, _)) = crate::fsops::space(dest) else { return true };
        if free >= self.p.bytes_total {
            return true;
        }
        // a move inside one filesystem renames, into folders already there too
        let dev = |p: &Path| fs::symlink_metadata(p).ok().map(|m| m.dev());
        if self.spec.op == Op::Move && dev(dest).is_some_and(|d| sources.iter().all(|s| dev(s) == Some(d))) {
            return true;
        }
        let mounts = fs::read_to_string("/proc/self/mounts").unwrap_or_default();
        let target = mount_of(&mounts, dest);
        // holes take no room where the filesystem has them (an archive stores them as zeros)
        let keeps_holes = target.as_ref().is_some_and(|t| !matches!(t.1.as_str(), "vfat" | "msdos" | "exfat"));
        if self.spec.op != Op::Compress && keeps_holes && free >= self.p.bytes_total.saturating_sub(self.holes) {
            return true;
        }
        let all_clonable = sources.iter().all(|s| {
            let m = mount_of(&mounts, s);
            m.is_some() && m == target && target.as_ref().is_some_and(|t| t.1 == "btrfs")
        });
        if all_clonable && !self.spec.verify {
            return true;
        }
        self.fail(c::INSUFFICIENT_STORAGE, t!("not enough space: {} needed, {} free",
            human(self.p.bytes_total),
            human(free)
        ));
        false
    }

    /// One item of the tree: `src` lands in `dest_dir` as `name`.
    fn item(&mut self, src: &Path, dest_dir: &Path, name: &OsStr, moving: bool, top: bool) -> Step<()> {
        if !self.renamed(src, name) {
            return self.item_in(src, dest_dir, name, moving, top);
        }
        let there = |p: &Path| fs::symlink_metadata(p).is_ok();
        let target = dest_dir.join(name);
        let (fresh, before) = (!there(&target), (self.p.errors, self.p.skipped));
        let result = self.item_in(src, dest_dir, name, moving, top);
        // kept beside one of the adapted name: it is there under a free one
        let (target, fresh) = self.beside.remove(src).map_or((target, fresh), |p| (p, true));
        if there(&target) && (fresh || before == (self.p.errors, self.p.skipped)) {
            self.note_name(src, &target.file_name().unwrap_or(name).to_string_lossy(), fresh);
        }
        result
    }

    fn item_in(&mut self, src: &Path, dest_dir: &Path, name: &OsStr, moving: bool, top: bool) -> Step<()> {
        self.checkpoint()?;
        let meta = match fs::symlink_metadata(src) {
            Ok(meta) => meta,
            Err(e) => {
                self.error(src, &e);
                self.failed(src, &dest_dir.join(name), false);
                return Ok(());
            }
        };
        // the final guard: the folder written in (a folder merged into may be a link or a
        // mount elsewhere) is never a PC's backup, and a move never takes one away
        if let Err(e) = confine::refuse_pc_write(dest_dir, false).and_then(|()| if moving { confine::refuse_pc_write(src, true) } else { Ok(()) }) {
            self.error(src, &e);
            self.failed(src, &dest_dir.join(name), false);
            self.pass_tree(src);
            return Ok(());
        }
        let mut target = dest_dir.join(name);
        if top && !moving && target == src {
            // copy onto itself: keep both, the way every file manager does
            target = unique_name(dest_dir, name, &t!(" - Copy"));
        }
        self.p.current = self.display(src);
        self.p.current_size = if meta.is_file() { meta.len() } else { 0 };
        self.p.current_done = 0;

        let existing = fs::symlink_metadata(&target).ok();
        if meta.is_dir() {
            return self.dir(src, &meta, &target, existing, moving);
        }
        if self.taken_out(src) {
            self.files.set(src, FileState::Skipped);
            self.skip(&meta);
            return Ok(());
        }
        let mut replace = false;
        if let Some(old) = existing {
            // the answer may take hours: what moved so far is over with first
            if self.policy() == Policy::Ask {
                self.settle(&leave);
            }
            let asked = self.answers;
            match self.decide(src, &meta, &target, &old)? {
                Decision::Skip => {
                    self.files.set(src, self.skipped_state(asked));
                    self.skip(&meta);
                    return Ok(());
                }
                Decision::Rename(other) => {
                    self.keep_beside(src, &target, &other);
                    target = other;
                }
                Decision::Overwrite => {
                    if old.is_dir() {
                        self.error_msg(src, t!("a folder with the same name is in its place"));
                        self.failed(src, &target, false);
                        self.pass(&meta);
                        return Ok(());
                    }
                    // the item itself, reached by another way (a folder mounted twice, a hard
                    // link): replaced, then removed as the original, nothing would be left
                    if moving && (old.dev(), old.ino()) == (meta.dev(), meta.ino()) {
                        self.files.set(src, FileState::Exists);
                        self.skip(&meta);
                        return Ok(());
                    }
                    replace = true;
                }
            }
        }
        // nothing was there: what appeared meanwhile is not replaced
        let place: Place = if replace { rename_over } else { rename_noreplace };
        if moving {
            match place(src, &target) {
                Ok(()) => {
                    self.p.method = "rename".into();
                    self.p.instant += 1;
                    self.p.files_done += 1;
                    let len = if meta.is_file() { meta.len() } else { 0 };
                    self.free(len);
                    self.unverified(len);
                    self.files.set(src, FileState::Done);
                    return Ok(());
                }
                Err(e) if e.raw_os_error() == Some(libc::EXDEV) => {}
                Err(e) => {
                    self.write_error(src, &target, &e);
                    self.failed(src, &target, false);
                    self.pass(&meta);
                    return Ok(());
                }
            }
        }
        self.files.set(src, FileState::Running);
        let t = meta.file_type();
        let start = (self.p.bytes_done, self.p.verify_bytes);
        let phase = self.p.phase.clone();
        let instant = self.p.instant;
        let result = if t.is_file() {
            self.file(src, &meta, &target, place)
        } else if t.is_symlink() {
            fs::read_link(src).and_then(|link| {
                // beside the file it replaces first: that one goes only once the link is made
                // (a file system without links refuses it)
                let made = if replace { dest_dir.join(part_name(name)) } else { target.clone() };
                if replace {
                    let _ = fs::remove_file(&made);
                }
                let mut done = std::os::unix::fs::symlink(link, &made).and_then(|()| confine::adopt_link(&made));
                if replace {
                    done = done.and_then(|()| fs::rename(&made, &target));
                    if done.is_err() {
                        let _ = fs::remove_file(&made);
                    }
                }
                done
            })
        } else {
            Err(io::Error::other(t!("special file (device, socket or pipe): skipped")))
        };
        match result {
            Ok(()) => {
                self.p.files_done += 1;
                self.files.set(src, FileState::Done);
                if t.is_file() {
                    self.finished(src, &target);
                }
                if moving {
                    let item = Leaving { src: src.to_path_buf(), target, dir: false, was: Some((meta.len(), meta.mtime(), meta.mtime_nsec())) };
                    if self.p.instant > instant {
                        // cloned: both are in one filesystem, which writes the copy down with
                        // the removal or before it
                        let result = leave(&item);
                        self.left(&item, result);
                    } else if self.leave_later(item) {
                        self.settle(&leave);
                    }
                }
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => return Err(Cancelled),
            Err(e) => {
                self.write_error(src, &target, &e);
                self.failed(src, &target, false);
                self.p.files_done += 1;
                self.file_failed(start, if t.is_file() { meta.len() } else { 0 }, phase);
            }
        }
        Ok(())
    }

    fn skip(&mut self, meta: &Metadata) {
        self.p.skipped += 1;
        self.pass(meta);
    }

    /// An item over without a copy: skipped, or failed.
    fn pass(&mut self, meta: &Metadata) {
        self.p.files_done += 1;
        if meta.is_file() {
            // skipped bytes count as handled, so the bar and the time left stay true
            self.p.bytes_done += meta.len();
            self.p.bytes_free += meta.len();
            self.unverified(meta.len());
        }
    }

    fn dir(&mut self, src: &Path, meta: &Metadata, target: &Path, existing: Option<Metadata>, moving: bool) -> Step<()> {
        let mut target = target.to_path_buf();
        let asked = self.answers;
        match existing {
            // the folder itself, reached by another way (see `item`): it stays where it is
            Some(old) if moving && (old.dev(), old.ino()) == (meta.dev(), meta.ino()) => {
                self.files.set(src, FileState::Exists);
                self.skip_tree(src);
                return Ok(());
            }
            Some(old) if old.is_dir() => {} // merge into it
            Some(old) => match self.decide(src, meta, &target, &old)? {
                Decision::Skip => {
                    self.files.set(src, self.skipped_state(asked));
                    self.skip_tree(src);
                    return Ok(());
                }
                Decision::Rename(other) => {
                    self.keep_beside(src, &target, &other);
                    target = other;
                }
                Decision::Overwrite => {
                    if let Err(e) = fs::remove_file(&target) {
                        self.write_error(src, &target, &e);
                        self.failed(src, &target, false);
                        self.pass_tree(src);
                        return Ok(());
                    }
                }
            },
            None => {
                // whole, unless a file in it is to stay
                if moving && !self.taken_out(src) {
                    match fs::rename(src, &target) {
                        Ok(()) => {
                            // the scan counted it: credit the whole tree at once
                            self.p.method = "rename".into();
                            self.credit_tree(&target);
                            self.files.set(src, FileState::Done);
                            return Ok(());
                        }
                        Err(e) if e.raw_os_error() == Some(libc::EXDEV) => {}
                        Err(e) => {
                            self.write_error(src, &target, &e);
                            self.failed(src, &target, false);
                            self.pass_tree(src);
                            return Ok(());
                        }
                    }
                }
            }
        }
        let created = fs::symlink_metadata(&target).is_err();
        if created {
            // a private folder (a PC's backup): closed to group and others as its source is
            // while it fills, then no more owner bits than the source either
            let private = self.private(src);
            let made = fs::create_dir(&target).and_then(|()| confine::made_dir(&target)).and_then(|()| {
                if private { File::open(&target).and_then(|d| keep_private(&d, meta.mode(), Some(meta.gid()), 0o700)) } else { Ok(()) }
            });
            if let Err(e) = made {
                self.write_error(src, &target, &e);
                self.failed(src, &target, false);
                self.pass_tree(src);
                return Ok(());
            }
            self.made_dirs.push(target.clone());
        }
        let list = match confine::read_dir(src) {
            Ok(rd) => rd,
            Err(e) => {
                self.error(src, &e);
                self.failed(src, &target, false);
                return Ok(());
            }
        };
        let mut children: Vec<OsString> = Vec::new();
        for item in list {
            match item {
                Ok(item) => children.push(item.file_name()),
                // a list cut short (a bad disk): what it told is copied, the folder is not
                // whole
                Err(e) => {
                    self.error(src, &e);
                    self.failed(src, &target, false);
                    break;
                }
            }
        }
        rynas_files::names::sort_natural(&mut children, |c| c);
        let names = if self.adapt { destname::fit_all(children.iter().filter_map(|c| c.to_str())) } else { HashMap::new() };
        for child in children {
            let name = child.to_str().and_then(|c| names.get(c)).map_or(child.as_os_str(), OsStr::new);
            self.item(&src.join(&child), &target, name, moving, false)?;
        }
        if created {
            if self.private(src)
                && let Err(e) = File::open(&target).and_then(|d| keep_private(&d, meta.mode(), Some(meta.gid()), 0))
            {
                self.write_error(src, &target, &e);
            }
            if let (Ok(old), Ok(new)) = (confine::open(src), confine::open(&target)) {
                rynas_files::marks::copy_user(&old, &new);
            }
            set_times(&target, meta);
        }
        if moving {
            let item = Leaving { src: src.to_path_buf(), target, dir: true, was: None };
            if self.leaving.is_empty() {
                let result = leave(&item);
                self.left(&item, result);
            } else {
                // after the files in it
                self.leaving.push(item);
            }
        }
        Ok(())
    }

    /// Whether `src` lies in a place whose copies stay as private as it ([`Spec::private_roots`]).
    fn private(&self, src: &Path) -> bool {
        self.spec.private_roots.iter().any(|r| src.starts_with(r))
    }

    fn walk_counts(path: &Path) -> (u64, u64) {
        let (mut files, mut bytes) = (0, 0);
        let _ = walk::<()>(&[path.to_path_buf()], |_, m| {
            if !m.is_dir() {
                files += 1;
                if m.is_file() {
                    bytes += m.len();
                }
            }
            Ok(())
        });
        (files, bytes)
    }

    fn credit_tree(&mut self, path: &Path) {
        let (files, bytes) = Self::walk_counts(path);
        self.p.files_done += files;
        self.p.instant += files;
        self.p.bytes_done += bytes;
        self.p.bytes_free += bytes;
        self.unverified(bytes);
    }

    fn skip_tree(&mut self, path: &Path) {
        self.p.skipped += self.pass_tree(path);
    }

    /// [`Engine::pass`] for all the files under `path`: how many they are.
    fn pass_tree(&mut self, path: &Path) -> u64 {
        let (files, bytes) = Self::walk_counts(path);
        self.p.files_done += files;
        self.p.bytes_done += bytes;
        self.p.bytes_free += bytes;
        self.unverified(bytes);
        files
    }

    /// The rule for the names already there, as it is now.
    fn policy(&mut self) -> Policy {
        if let Some(new) = self.shared.state.lock().unwrap().policy.take() {
            self.apply_all = Some(new);
        }
        self.apply_all.unwrap_or(self.spec.conflict)
    }

    fn decide(&mut self, src: &Path, meta: &Metadata, target: &Path, old: &Metadata) -> Step<Decision> {
        let dir = target.parent().unwrap_or(Path::new("/"));
        let name = target.file_name().unwrap_or_default();
        let policy = match self.policy() {
            Policy::Ask => self.ask(src, meta, target, old)?,
            p => p,
        };
        Ok(match policy {
            Policy::Skip => Decision::Skip,
            Policy::Overwrite => Decision::Overwrite,
            Policy::Rename | Policy::Ask => Decision::Rename(unique_name(dir, name, "")),
            Policy::Newer => {
                if meta.mtime() > old.mtime() {
                    Decision::Overwrite
                } else {
                    Decision::Skip
                }
            }
        })
    }

    /// Asks the user through the daemon, and waits.
    fn ask(&mut self, src: &Path, meta: &Metadata, target: &Path, old: &Metadata) -> Step<Policy> {
        self.conflicts += 1;
        let id = self.conflicts;
        let dir = target.parent().unwrap_or(Path::new("/"));
        let name = target.file_name().unwrap_or_default();
        let info = ConflictInfo {
            id,
            name: name.to_string_lossy().into_owned(),
            path: self.display(src),
            source: Side { size: meta.len(), mtime: meta.mtime(), dir: meta.is_dir() },
            target: Side { size: old.len(), mtime: old.mtime(), dir: old.is_dir() },
            rename_to: unique_name(dir, name, "").file_name().unwrap_or_default().to_string_lossy().into_owned(),
        };
        self.ask_info(info)
    }

    /// Sends a conflict to the daemon and waits for the answer.
    fn ask_info(&mut self, info: ConflictInfo) -> Step<Policy> {
        let id = info.id;
        self.emit_progress(true);
        emit(&Event::Conflict(info));
        let mut s = self.shared.state.lock().unwrap();
        loop {
            if s.cancel {
                return Err(Cancelled);
            }
            // a rule for all of them answers this one too
            if let Some(policy) = s.policy.take() {
                self.apply_all = Some(policy);
                if policy != Policy::Ask {
                    drop(s);
                    self.window = (Instant::now(), 0);
                    return Ok(policy);
                }
            }
            if let Some((answer_id, action, all)) = s.answer.take()
                && answer_id == id {
                    drop(s);
                    self.answers += 1;
                    if all {
                        self.apply_all = Some(action);
                    }
                    // the time spent waiting is not transfer time
                    self.window = (Instant::now(), 0);
                    return Ok(if action == Policy::Ask { Policy::Rename } else { action });
                }
            s = self.shared.wake.wait_timeout(s, Duration::from_millis(500)).unwrap().0;
        }
    }

    fn file(&mut self, src: &Path, meta: &Metadata, target: &Path, place: Place) -> io::Result<()> {
        let dir = target.parent().unwrap_or(Path::new("/"));
        let part = dir.join(part_name(target.file_name().unwrap_or_default()));
        let input = confine::open(src)?;
        // a leftover goes; the temporary file another live job holds (the same name copied
        // into the same folder at once) is that job's, never taken away
        if in_use(&part, part.file_name().unwrap_or_default()) {
            return Err(io::Error::from_raw_os_error(libc::EBUSY));
        }
        let _ = fs::remove_file(&part);
        let output = OpenOptions::new().write(true).create_new(true).mode(0o666).open(&part)?;
        confine::check_made(&output, &part)?;
        hold(&output);
        // a cancel that cannot wait for the copy to notice (a clone or a copy the filesystem
        // does on its own, which a large file keeps busy past the grace) removes it
        // (`watch_cancel`): never left behind
        *self.shared.part.lock().unwrap() = Some(part.clone());
        // out of a private place (a PC's backup): before a byte is written, no more mode bits
        // than the source has, but the owner's reading and writing while it fills and is read
        // back (a verified copy of a 0000 file), narrowed fully once it is whole
        let private = self.private(src);
        let result = if private { keep_private(&output, meta.mode(), Some(meta.gid()), 0o600) } else { Ok(()) };
        let result = result.and_then(|()| self.fill(&input, &output, meta.len(), &part));
        let result = result.and_then(|()| {
            if private {
                keep_private(&output, meta.mode(), Some(meta.gid()), 0)?;
            }
            rynas_files::marks::copy_user(&input, &output);
            set_file_times(&output, meta);
            if self.spec.op == Op::Move {
                writeback::start(&output);
            }
            drop(output);
            place(&part, target)
        });
        if result.is_err() {
            let _ = fs::remove_file(&part);
        }
        *self.shared.part.lock().unwrap() = None;
        result
    }

    fn fill(&mut self, input: &File, mut output: &File, size: u64, part: &Path) -> io::Result<()> {
        if self.clone_works != Some(false) && !self.spec.verify {
            // SAFETY: two open descriptors
            let rc = unsafe { libc::ioctl(output.as_raw_fd(), FICLONE as _, input.as_raw_fd()) };
            if rc == 0 {
                self.clone_works = Some(true);
                self.p.method = "clone".into();
                self.p.instant += 1;
                self.free(size);
                return Ok(());
            }
            let e = io::Error::last_os_error();
            match e.raw_os_error() {
                Some(err @ (libc::EXDEV | libc::EOPNOTSUPP | libc::EINVAL | libc::ENOTTY | libc::EPERM)) => {
                    // other volume, or a filesystem without reflinks: stream the bytes. EINVAL
                    // is about this file alone (one without checksums on btrfs): the next may
                    // be cloned
                    if self.clone_works.is_none() && err != libc::EINVAL {
                        self.clone_works = Some(false);
                    }
                }
                _ => return Err(e),
            }
        }
        // SAFETY: an open descriptor; advice only
        unsafe { libc::posix_fadvise(input.as_raw_fd(), 0, 0, libc::POSIX_FADV_SEQUENTIAL) };
        self.p.method = "copy".into();
        if self.spec.verify {
            return self.fill_verified(input, output, size, part);
        }
        let mut left = size;
        let mut behind = WriteBehind::new();
        // a file with holes keeps them (a virtual machine's disk): only its data is copied
        let sparse = input.metadata().is_ok_and(|m| has_holes(&m));
        let mut data_end = if sparse { 0 } else { size };
        let mut sent = false;
        while left > 0 {
            let at = size - left;
            if at >= data_end {
                let (start, end) = next_data(input, at, size)?;
                output.seek(io::SeekFrom::Start(start))?;
                behind.hole(output, start - at)?;
                self.free(start - at);
                left = size - start;
                data_end = end;
                continue;
            }
            let want = (data_end - at).min(CHUNK as u64) as usize;
            // SAFETY: two open descriptors, offset taken from the input
            let n = unsafe { libc::sendfile(output.as_raw_fd(), input.as_raw_fd(), std::ptr::null_mut(), want) };
            if n < 0 {
                let e = io::Error::last_os_error();
                if matches!(e.raw_os_error(), Some(libc::EINVAL) | Some(libc::ENOSYS)) && !sent {
                    return self.fill_plain(input, output, at, size, behind);
                }
                if e.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(e);
            }
            if n == 0 {
                // the file shrank while we copied it
                break;
            }
            sent = true;
            left -= n as u64;
            behind.wrote(output, n as usize)?;
            self.advance(n as u64);
            if self.checkpoint().is_err() {
                return Err(io::Error::from(io::ErrorKind::Interrupted));
            }
        }
        if left > 0 {
            return Err(remote_jobs::size_changed(size - left, size));
        }
        // sendfile stops at the size seen at the start: a file that grew meanwhile is cut
        let now = input.metadata()?.len();
        if now != size {
            return Err(remote_jobs::size_changed(now, size));
        }
        if sparse {
            // the hole at its end
            output.set_len(size)?;
        }
        behind.finish(output)
    }

    /// Like the stream of [`Engine::fill`], with read and write, from where it got (`copied`):
    /// until the end of the file, which must be where it was when the copy started.
    fn fill_plain(&mut self, mut input: &File, mut output: &File, mut copied: u64, size: u64, mut behind: WriteBehind) -> io::Result<()> {
        if self.buf.len() != CHUNK {
            self.buf = vec![0; CHUNK];
        }
        loop {
            let n = input.read(&mut self.buf)?;
            if n == 0 {
                if copied != size {
                    return Err(remote_jobs::size_changed(copied, size));
                }
                return behind.finish(output);
            }
            copied += n as u64;
            output.write_all(&self.buf[..n])?;
            behind.wrote(output, n)?;
            self.advance(n as u64);
            if self.checkpoint().is_err() {
                return Err(io::Error::from(io::ErrorKind::Interrupted));
            }
        }
    }

    /// Copies while hashing, then reads the copy back and compares.
    fn fill_verified(&mut self, mut input: &File, mut output: &File, size: u64, part: &Path) -> io::Result<()> {
        if self.buf.len() != CHUNK {
            self.buf = vec![0; CHUNK];
        }
        let mut hash = xxhash_rust::xxh3::Xxh3::new();
        let mut behind = WriteBehind::new();
        let mut copied = 0u64;
        // its holes are read as the zeros they are, checked like the rest, and not written
        let sparse = input.metadata().is_ok_and(|m| has_holes(&m));
        loop {
            let n = input.read(&mut self.buf)?;
            if n == 0 {
                break;
            }
            copied += n as u64;
            hash.update(&self.buf[..n]);
            if sparse {
                for piece in self.buf[..n].chunks(ZEROS.len()) {
                    if *piece == ZEROS[..piece.len()] {
                        output.seek(io::SeekFrom::Current(piece.len() as i64))?;
                    } else {
                        output.write_all(piece)?;
                    }
                }
            } else {
                output.write_all(&self.buf[..n])?;
            }
            behind.wrote(output, n)?;
            self.advance(n as u64);
            if self.checkpoint().is_err() {
                return Err(io::Error::from(io::ErrorKind::Interrupted));
            }
        }
        // the hash of a file that shrank or grew meanwhile matches the short read: never a copy of it
        if copied != size {
            return Err(remote_jobs::size_changed(copied, size));
        }
        if sparse {
            // the hole at its end
            output.set_len(size)?;
        }
        output.sync_data()?;
        // SAFETY: drop the copy from the page cache, so the check reads the disk
        unsafe { libc::posix_fadvise(output.as_raw_fd(), 0, 0, libc::POSIX_FADV_DONTNEED) };
        let phase = std::mem::replace(&mut self.p.phase, "verify".into());
        self.p.current_done = 0;
        self.p.current_size = size;
        let mut check = xxhash_rust::xxh3::Xxh3::new();
        let mut back = File::open(part)?;
        loop {
            let n = back.read(&mut self.buf)?;
            if n == 0 {
                break;
            }
            check.update(&self.buf[..n]);
            self.p.verify_bytes += n as u64;
            self.p.current_done += n as u64;
            if self.checkpoint().is_err() {
                return Err(io::Error::from(io::ErrorKind::Interrupted));
            }
        }
        self.p.phase = phase;
        if check.digest128() != hash.digest128() {
            return Err(remote_jobs::verify_failed());
        }
        Ok(())
    }

    // ---- archives ----

    fn compress(&mut self) -> Step<()> {
        let Some(dest) = self.spec.dest.clone() else {
            self.fail(c::INVALID_VALUE, t!("no destination"));
            return Ok(());
        };
        let sources = self.spec.sources.clone();
        let tar = self.spec.format.as_deref() == Some("tar.zst");
        let level = self.spec.level.clone().unwrap_or_else(|| "normal".into());
        let mut name = archive_name(self.spec.name.as_deref(), tar);
        if destname::refuses(&dest, &[]) {
            name = destname::fit(&name).into_owned();
        }
        if !self.can_write(&dest) {
            return Ok(());
        }
        self.scan(&sources)?;
        if !self.room_for(&[], &dest) {
            return Ok(());
        }
        self.p.phase = "compress".into();
        let zip_level = crate::zip::Level::parse(&level);
        self.p.method = if tar {
            "zstd"
        } else if zip_level == crate::zip::Level::Store {
            "store"
        } else {
            "deflate"
        }
        .into();
        let mut target = dest.join(&name);
        if fs::symlink_metadata(&target).is_ok() {
            target = unique_name(&dest, OsStr::new(&name), "");
        }
        let part = dest.join(part_name(target.file_name().unwrap_or_default()));
        // a leftover of an archive cut short goes, another live job's does not (as in `file`)
        if in_use(&part, part.file_name().unwrap_or_default()) {
            let e = io::Error::from_raw_os_error(libc::EBUSY);
            self.fail(crate::fsops::io_code(&e), describe(&e));
            return Ok(());
        }
        let _ = fs::remove_file(&part);
        // an archive of private files (out of a PC's backup) is the owner's alone
        let private = sources.iter().any(|s| self.private(s));
        let file = match OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o666)
            .open(&part)
            .and_then(|f| confine::check_made(&f, &part).map(|()| f))
            .inspect(hold)
            .and_then(|f| if private { keep_private(&f, 0o600, None, 0).map(|()| f) } else { Ok(f) })
        {
            Ok(f) => f,
            Err(e) => {
                self.fail(crate::fsops::io_code(&e), describe(&e));
                return Ok(());
            }
        };
        let out = io::BufWriter::with_capacity(1 << 20, file);
        // removed by a cancel that cannot wait as well (`watch_cancel`)
        *self.shared.part.lock().unwrap() = Some(part.clone());
        let result = if tar { self.write_tar_zstd(out, &sources, zstd_level(&level), &target) } else { self.write_zip(out, &sources, zip_level, &target) };
        *self.shared.part.lock().unwrap() = None;
        match result {
            Ok(()) => {
                if let Err(e) = fs::rename(&part, &target) {
                    let _ = fs::remove_file(&part);
                    self.fail(crate::fsops::io_code(&e), describe(&e));
                }
                self.p.current.clear();
                Ok(())
            }
            Err(e) => {
                let _ = fs::remove_file(&part);
                if e.kind() == io::ErrorKind::Interrupted || self.shared.state.lock().unwrap().cancel {
                    return Err(Cancelled);
                }
                self.fail(crate::fsops::io_code(&e), describe(&e));
                Ok(())
            }
        }
    }

    fn write_zip(&mut self, out: io::BufWriter<File>, sources: &[PathBuf], level: crate::zip::Level, target: &Path) -> io::Result<()> {
        let mut zip = crate::zip::ZipWriter::new(out);
        self.zip_sources(&mut zip, sources, level, target)?;
        zip.finish()?.into_inner().map_err(|e| e.into_error())?;
        Ok(())
    }

    /// A tar stream through zstd, both in this process: the same walk, progress, pause,
    /// cancel and speed limit as the zip.
    fn write_tar_zstd(&mut self, out: io::BufWriter<File>, sources: &[PathBuf], level: i32, target: &Path) -> io::Result<()> {
        let mut enc = zstd::stream::write::Encoder::new(out, level)?;
        // A libzstd built without threads refuses the workers: it compresses in this thread.
        if enc.multithread(zstd_workers()).is_ok() {
            // jobs of 8 MiB: half the memory of the default at level 9 (some 110 MB with
            // three workers instead of 175), for 0.2% of size
            let _ = enc.set_parameter(zstd::zstd_safe::CParameter::JobSize(8 << 20));
        }
        enc.include_checksum(true)?;
        let mut tar = tar::Builder::new(enc);
        self.tar_sources(&mut tar, sources, target)?;
        tar.into_inner()?.finish()?.into_inner().map_err(|e| e.into_error())?;
        Ok(())
    }

    /// Like `zip_sources`: symbolic links are stored as links and never followed (out of
    /// the share or anywhere else), long names go as GNU long-name entries, every entry
    /// keeps its permissions, owner ids and modification time.
    fn tar_sources<W: Write>(&mut self, tar: &mut tar::Builder<W>, sources: &[PathBuf], target: &Path) -> io::Result<()> {
        // every path with the index of the source it is under, which names it (`under_top`)
        let mut stack: Vec<(PathBuf, usize)> = sources.iter().cloned().enumerate().map(|(i, p)| (p, i)).rev().collect();
        while let Some((path, top)) = stack.pop() {
            if path == target {
                continue;
            }
            let meta = match fs::symlink_metadata(&path) {
                Ok(meta) => meta,
                // left out: said, not dropped
                Err(e) => {
                    self.error(&path, &e);
                    continue;
                }
            };
            let rel = under_top(&sources[top], &path).to_path_buf();
            self.p.current = rel.to_string_lossy().into_owned();
            self.p.current_size = if meta.is_file() { meta.len() } else { 0 };
            self.p.current_done = 0;
            let mut header = tar::Header::new_gnu();
            header.set_mode(meta.mode() & 0o7777);
            header.set_mtime(meta.mtime().max(0) as u64);
            header.set_uid(u64::from(meta.uid()));
            header.set_gid(u64::from(meta.gid()));
            header.set_size(0);
            if meta.is_dir() {
                header.set_entry_type(tar::EntryType::Directory);
                tar.append_data(&mut header, &rel, io::empty())?;
                let mut children: Vec<PathBuf> = match confine::read_dir(&path) {
                    Ok(rd) => rd
                        .flatten()
                        .filter(|e| !crate::fsops::is_system_name(&e.file_name().to_string_lossy()))
                        .map(|e| e.path())
                        .collect(),
                    Err(e) => {
                        self.error(&path, &e);
                        continue;
                    }
                };
                children.sort();
                stack.extend(children.into_iter().rev().map(|c| (c, top)));
            } else if meta.is_file() {
                let mut file = match confine::open(&path) {
                    Ok(f) => f,
                    Err(e) => {
                        self.error(&path, &e);
                        self.skip(&meta);
                        continue;
                    }
                };
                // SAFETY: an open descriptor; advice only
                unsafe { libc::posix_fadvise(file.as_raw_fd(), 0, 0, libc::POSIX_FADV_SEQUENTIAL) };
                header.set_entry_type(tar::EntryType::Regular);
                header.set_size(meta.len());
                let short = {
                    let progress = |n: u64| -> io::Result<()> {
                        self.advance(n);
                        self.checkpoint().map_err(|_| io::Error::other(t!("cancelled")))
                    };
                    let mut data = Exact { inner: &mut file, left: meta.len(), short: false, progress };
                    tar.append_data(&mut header, &rel, &mut data)?;
                    data.short
                };
                if short {
                    self.error_msg(&path, t!("the file got shorter while it was archived: the rest is zeros"));
                }
                self.p.files_done += 1;
            } else if meta.file_type().is_symlink() {
                let link = match fs::read_link(&path) {
                    Ok(l) => l,
                    Err(e) => {
                        self.error(&path, &e);
                        self.p.files_done += 1;
                        continue;
                    }
                };
                header.set_entry_type(tar::EntryType::Symlink);
                tar.append_link(&mut header, &rel, &link)?;
                self.p.files_done += 1;
            } else {
                // sockets, pipes, devices: not data, left out as in the zip
                self.p.files_done += 1;
            }
        }
        Ok(())
    }

    fn zip_sources<W: Write>(&mut self, zip: &mut crate::zip::ZipWriter<W>, sources: &[PathBuf], level: crate::zip::Level, target: &Path) -> io::Result<()> {
        // every path with the index of the source it is under, which names it (`under_top`)
        let mut stack: Vec<(PathBuf, usize)> = sources.iter().cloned().enumerate().map(|(i, p)| (p, i)).rev().collect();
        while let Some((path, top)) = stack.pop() {
            if path == target {
                continue;
            }
            let meta = match fs::symlink_metadata(&path) {
                Ok(meta) => meta,
                // left out: said, not dropped
                Err(e) => {
                    self.error(&path, &e);
                    continue;
                }
            };
            let name = under_top(&sources[top], &path).to_string_lossy().into_owned();
            self.p.current = name.clone();
            self.p.current_size = if meta.is_file() { meta.len() } else { 0 };
            self.p.current_done = 0;
            let mode = meta.mode();
            if meta.is_dir() {
                zip.add_dir(&name, meta.mtime(), mode)?;
                let mut children: Vec<PathBuf> = match confine::read_dir(&path) {
                    Ok(rd) => rd
                        .flatten()
                        .filter(|e| !crate::fsops::is_system_name(&e.file_name().to_string_lossy()))
                        .map(|e| e.path())
                        .collect(),
                    Err(e) => {
                        self.error(&path, &e);
                        continue;
                    }
                };
                children.sort();
                stack.extend(children.into_iter().rev().map(|c| (c, top)));
            } else if meta.is_file() {
                let mut file = match confine::open(&path) {
                    Ok(f) => f,
                    Err(e) => {
                        self.error(&path, &e);
                        self.skip(&meta);
                        continue;
                    }
                };
                // SAFETY: an open descriptor; advice only
                unsafe { libc::posix_fadvise(file.as_raw_fd(), 0, 0, libc::POSIX_FADV_SEQUENTIAL) };
                let mut progress = |n: u64| -> io::Result<()> {
                    self.advance(n);
                    self.checkpoint().map_err(|_| io::Error::from(io::ErrorKind::Interrupted))
                };
                zip.add_file(&name, meta.mtime(), mode, &mut file, level, &mut progress)?;
                self.p.files_done += 1;
            } else if meta.file_type().is_symlink() {
                let link = fs::read_link(&path).map(|l| l.to_string_lossy().into_owned()).unwrap_or_default();
                zip.add_symlink(&name, meta.mtime(), &link)?;
                self.p.files_done += 1;
            } else {
                self.p.files_done += 1;
            }
        }
        Ok(())
    }

    fn extract(&mut self) -> Step<()> {
        let (Some(archive), Some(dest)) = (self.spec.sources.first().cloned(), self.spec.dest.clone()) else {
            self.fail(c::INVALID_VALUE, t!("no destination"));
            return Ok(());
        };
        if !self.can_write(&dest) {
            return Ok(());
        }
        let size = fs::metadata(&archive).map(|m| m.len()).unwrap_or(0);
        self.p.phase = "extract".into();
        self.p.bytes_total = size;
        self.p.files_total = 0;
        let name = archive.file_name().unwrap_or_default().to_string_lossy().into_owned();
        let format = crate::archive::format(&name);
        // GNU tar would only say that it could not run the decompressor
        if let Some(program) = crate::archive::missing(format.unwrap_or(crate::archive::Format::SevenZip)) {
            self.fail(c::TOOL_MISSING, crate::archive::tool_missing(program).message);
            return Ok(());
        }
        let tool = Tool::of(format);
        self.p.method = match tool {
            Tool::Unrar => "unrar",
            Tool::Tar(_) => "tar",
            Tool::SevenZip => "7z",
        }
        .into();
        // names the destination does not take would stop the tool: opened beside the archive
        // then, and copied from there
        let fits = || crate::archive::members(&archive).is_ok_and(|all| all.iter().all(|m| m.path.split('/').all(|n| destname::fit(n) == n)));
        let mut stage = None;
        if destname::refuses(&dest, &[]) && !fits() {
            stage = archive.parent().filter(|d| !destname::refuses(d, &[]) && confine::refuse_pc_write(d, false).is_ok());
            if stage.is_none() {
                self.fail(c::ARCHIVE_NAMES, archive_names());
                return Ok(());
            }
        }
        let work = match Unpack::prepare(&dest, &folder_name(&dest, &name), self.spec.into_folder, stage) {
            Ok(work) => work,
            Err(e) if stage.is_some() && matches!(e.kind(), io::ErrorKind::PermissionDenied | io::ErrorKind::ReadOnlyFilesystem) => {
                self.fail(c::ARCHIVE_NAMES, archive_names());
                return Ok(());
            }
            Err(e) => {
                self.fail(crate::fsops::io_code(&e), describe(&e));
                return Ok(());
            }
        };
        let list = match self.extract_list(&archive, &work) {
            Ok(list) => list,
            Err(msg) => {
                work.discard();
                self.fail(c::INTERNAL, msg);
                return Ok(());
            }
        };
        let password = self.spec.password.clone().unwrap_or_default();
        // 7z and unrar read the descriptor checked here (tar its stdin, fed by `run_tool`)
        let input = match tool {
            Tool::Tar(_) => None,
            _ => match crate::archive::Input::open(&archive) {
                Ok(input) => Some(input),
                Err(e) => {
                    work.discard();
                    self.fail(crate::fsops::io_code(&e), describe(&e));
                    return Ok(());
                }
            },
        };
        let mut cmd = tool_command(tool, input.as_ref().map_or(archive.as_path(), |i| i.name()), &work.tmp, list.as_deref(), password.is_empty());
        // the tool writes below its folder only, whatever links the archive holds
        let rules = super::landlock::writes_below(&work.tmp);
        if let Some(rules) = &rules {
            rules.apply(&mut cmd);
        }
        // after the ruleset (the steps between fork and exec run in this order): the archive
        // put on descriptor 3 can never take the place of the ruleset's descriptor
        if let Some(input) = input {
            input.give(&mut cmd);
        }
        let (code, out) = match self.run_tool(cmd, tool, &archive, size, &password) {
            Ok(Ok(done)) => done,
            Ok(Err(msg)) => {
                work.discard();
                self.fail(c::INTERNAL, msg);
                return Ok(());
            }
            Err(Cancelled) => {
                work.discard();
                return Err(Cancelled);
            }
        };
        self.p.files_done = out.files;
        self.p.files_total = self.p.files_total.max(out.files);
        self.p.current.clear();
        if out.password && code != 0 {
            work.discard();
            self.fail(c::PASSWORD_REQUIRED, rynas_files::jobs::protocol::NEED_PASSWORD.into());
            return Ok(());
        }
        // 7z: 1 = warnings (some files), 2+ = fatal; unrar and tar: 0 ok
        if code == 0 || (tool == Tool::SevenZip && code == 1) {
            if code == 1 {
                self.error_msg(&archive, out.tail.last().cloned().unwrap_or_default());
            }
            if stage.is_some() {
                let placed = self.place_adapted(&work, &archive);
                if placed.is_err() || self.fatal.is_some() {
                    work.discard();
                    return placed;
                }
            } else {
                self.place_extracted(&work);
            }
            work.tidy();
            self.p.bytes_done = self.p.bytes_total;
            return Ok(());
        }
        let why = out.tail.iter().rev().find(|l| l.to_ascii_lowercase().contains("error")).or(out.tail.last()).cloned().unwrap_or_default();
        self.fail(c::INTERNAL, t!("extraction failed: {}", why));
        // an empty folder is no use to anybody
        work.discard();
        Ok(())
    }

    /// Only some items: the tools get the list of their names in a file,
    /// and the totals become theirs.
    fn extract_list(&mut self, archive: &Path, work: &Unpack) -> Result<Option<PathBuf>, String> {
        if self.spec.members.is_empty() {
            return Ok(None);
        }
        let all = crate::archive::members(archive).map_err(|e| e.message)?;
        let wanted: Vec<&crate::archive::Member> = all
            .iter()
            .filter(|m| self.spec.members.iter().any(|sel| m.path == *sel || (m.path.starts_with(sel.as_str()) && m.path.as_bytes().get(sel.len()) == Some(&b'/'))))
            .collect();
        self.p.bytes_total = wanted.iter().map(|m| m.size).sum();
        self.p.files_total = wanted.iter().filter(|m| !m.dir).count() as u64;
        let file = work.list_file();
        let text: String = wanted.iter().map(|m| format!("{}\n", m.raw)).collect();
        // a name planted beside the folder (a link) is never written through
        let _ = fs::remove_file(&file);
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&file)
            .and_then(|mut f| f.write_all(text.as_bytes()))
            .map_err(|e| describe(&e))?;
        Ok(Some(file))
    }

    /// Runs the extraction tool to the end, following its output for the
    /// progress and honouring pause and cancel. The exit code and what the
    /// tool said, or why it could not start.
    fn run_tool(&mut self, mut cmd: std::process::Command, tool: Tool, archive: &Path, size: u64, password: &str) -> Step<Result<(i32, ToolOutput), String>> {
        use std::os::unix::process::CommandExt;
        use std::process::Stdio;
        use std::sync::atomic::{AtomicU64, Ordering};
        // p7zip reads UTF-8 names right only in a UTF-8 locale
        cmd.env("LC_ALL", "en_US.utf8").env("LANG", "en_US.utf8").env("PATH", "/usr/bin:/bin:/usr/local/bin");
        let tar = matches!(tool, Tool::Tar(_));
        let password_on_stdin = !tar && !password.is_empty();
        cmd.stdin(if tar || password_on_stdin { Stdio::piped() } else { Stdio::null() });
        cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
        // Without a controlling terminal unrar's getpass() reads the
        // password from stdin instead of a tty.
        // And the tool ends with this worker, however that ends: paused, it would stay
        // stopped for good; running, it would write under the clean-up.
        // SAFETY: only system calls; a fresh child is never a group leader
        unsafe {
            cmd.pre_exec(|| {
                libc::setsid();
                libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL as libc::c_ulong);
                Ok(())
            });
        }
        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => return Ok(Err(t!("extraction tool not available: {}", describe(&e)))),
        };
        if password_on_stdin
            && let Some(mut stdin) = child.stdin.take() {
                let _ = stdin.write_all(format!("{password}\n").as_bytes());
            }
        // tar is fed through stdin, so the bytes read give the progress
        let fed = Arc::new(AtomicU64::new(0));
        // opened here, where the jail is (the feeding thread has none)
        let opened = confine::open(archive);
        let feeder = child.stdin.take().map(|mut stdin| {
            let fed = Arc::clone(&fed);
            std::thread::spawn(move || {
                let Ok(mut f) = opened else { return };
                let mut buf = vec![0u8; 1 << 20];
                while let Ok(n) = f.read(&mut buf) {
                    if n == 0 || stdin.write_all(&buf[..n]).is_err() {
                        break;
                    }
                    fed.fetch_add(n as u64, Ordering::Relaxed);
                }
            })
        });
        let seen = Arc::new(Mutex::new(ToolOutput::default()));
        let mut readers = Vec::new();
        for stream in [child.stdout.take().map(|s| Box::new(s) as Box<dyn Read + Send>), child.stderr.take().map(|s| Box::new(s) as Box<dyn Read + Send>)].into_iter().flatten() {
            let seen = Arc::clone(&seen);
            readers.push(std::thread::spawn(move || {
                let mut stream = stream;
                let mut line = Vec::new();
                let mut byte = [0u8; 4096];
                let take = |line: &mut Vec<u8>| {
                    let text = String::from_utf8_lossy(line).trim().to_string();
                    line.clear();
                    if !text.is_empty() {
                        seen.lock().unwrap().take(&text, tool);
                    }
                };
                while let Ok(n) = stream.read(&mut byte) {
                    if n == 0 {
                        break;
                    }
                    for &b in &byte[..n] {
                        // the tools redraw their progress with \r and backspaces
                        if b == b'\n' || b == b'\r' || b == 8 {
                            take(&mut line);
                        } else {
                            line.push(b);
                        }
                    }
                }
                take(&mut line);
            }));
        }
        let pid = child.id() as libc::pid_t;
        let mut stopped = false;
        let status = loop {
            if let Ok(Some(status)) = child.try_wait() {
                break Some(status);
            }
            let (paused, cancel) = {
                let s = self.shared.state.lock().unwrap();
                (s.paused, s.cancel)
            };
            if cancel {
                // SAFETY: signalling our own child
                unsafe { libc::kill(pid, libc::SIGKILL) };
                let _ = child.wait();
                return Err(Cancelled);
            }
            if paused != stopped {
                // SAFETY: signalling our own child
                unsafe { libc::kill(pid, if paused { libc::SIGSTOP } else { libc::SIGCONT }) };
                stopped = paused;
                self.p.paused = paused;
                self.emit_progress(true);
            }
            {
                let s = seen.lock().unwrap();
                // in 128 bits: the product of two sizes passes 64 from a 4 GiB archive on
                self.p.bytes_done = if tar {
                    (u128::from(fed.load(Ordering::Relaxed).min(size)) * u128::from(self.p.bytes_total.max(1)) / u128::from(size.max(1))) as u64
                } else {
                    (u128::from(self.p.bytes_total) * u128::from(s.percent) / 100) as u64
                };
                self.p.files_done = s.files;
                self.p.current = s.last.clone();
            }
            self.emit_progress(false);
            std::thread::sleep(Duration::from_millis(150));
        };
        for r in readers {
            let _ = r.join();
        }
        if let Some(f) = feeder {
            let _ = f.join();
        }
        let out = std::mem::take(&mut *seen.lock().unwrap());
        Ok(Ok((status.and_then(|st| st.code()).unwrap_or(-1), out)))
    }

    /// Into place under the conflict rule: the chosen items, or all that
    /// came out.
    fn place_extracted(&mut self, work: &Unpack) {
        let policy = self.spec.conflict;
        // in the apps' data: what the tool made (as the user) gets the folder's owner
        if let Err(e) = confine::adopt_tree(&work.tmp, &work.target) {
            self.error_msg(&work.target, describe(&e));
        }
        let picked = !self.spec.members.is_empty();
        let moves: Vec<(PathBuf, PathBuf)> = if picked {
            self.spec.members.iter().map(|m| (work.tmp.join(m), work.target.join(m.rsplit('/').next().unwrap_or(m)))).collect()
        } else {
            confine::read_dir(&work.tmp).map(|d| d.flatten().map(|e| (e.path(), work.target.join(e.file_name()))).collect()).unwrap_or_default()
        };
        for (from, to) in moves {
            // a folder merged into may lead elsewhere: never into a PC's backup
            if let Err(e) = confine::refuse_pc_write(to.parent().unwrap_or(&work.target), false) {
                self.error_msg(&to, describe(&e));
                continue;
            }
            if fs::symlink_metadata(&from).is_err() {
                // the tool said fine, yet the item is not there
                if picked {
                    self.error_msg(&to, t!("not extracted from the archive"));
                }
                continue;
            }
            if let Err(e) = merge(&from, &to, policy) {
                self.error_msg(&to, describe(&e));
            }
        }
    }

    /// What was extracted elsewhere, copied to the destination under names it takes.
    fn place_adapted(&mut self, work: &Unpack, archive: &Path) -> Step<()> {
        let tops: Vec<(PathBuf, OsString)> = if self.spec.members.is_empty() {
            let here = names_in(&work.tmp);
            let names = destname::fit_all(here.iter().map(String::as_str));
            here.iter().map(|n| (work.tmp.join(n), names.get(n).unwrap_or(n).into())).collect()
        } else {
            // the others of each one's folder count too, as when all of it is taken
            let all = crate::archive::members(archive).unwrap_or_default();
            let split = |m: &str| m.rsplit_once('/').map_or((String::new(), m.to_string()), |(d, n)| (d.to_string(), n.to_string()));
            let mut folders: HashMap<String, std::collections::BTreeSet<String>> = HashMap::new();
            for m in all.iter().map(|m| m.path.as_str()).chain(self.spec.members.iter().map(String::as_str)) {
                let (dir, name) = split(m);
                folders.entry(dir).or_default().insert(name);
            }
            let fitted: HashMap<&String, HashMap<String, String>> = folders.iter().map(|(d, n)| (d, destname::fit_all(n.iter().map(String::as_str)))).collect();
            self.spec
                .members
                .iter()
                .map(|m| {
                    let (dir, name) = split(m);
                    let to = fitted.get(&dir).and_then(|f| f.get(&name)).unwrap_or(&name).into();
                    (work.tmp.join(m), to)
                })
                .collect()
        };
        let sources: Vec<PathBuf> = tops.iter().map(|t| t.0.clone()).collect();
        // from here it is a copy: its own totals, its names relative to that folder
        (self.p.bytes_total, self.p.bytes_done, self.p.files_total, self.p.files_done) = (0, 0, 0, 0);
        self.base = work.tmp.clone();
        self.window = (Instant::now(), 0);
        self.scan(&sources)?;
        if !self.room_for(&sources, &work.target) {
            return Ok(());
        }
        self.p.phase = "copy".into();
        self.adapt = true;
        // asking is not possible here, as in `merge`
        self.apply_all = Some(if self.spec.conflict == Policy::Ask { Policy::Rename } else { self.spec.conflict });
        for (from, name) in tops {
            self.item(&from, &work.target, &name, false, true)?;
        }
        self.p.current.clear();
        Ok(())
    }

    // ---- delete ----

    /// Permissions, owner and group of the sources ([`rynas_files::perms`]), or each item as it
    /// was before the job this one undoes.
    fn perms(&mut self) -> Step<()> {
        use rynas_files::perms::{self, KEPT, Was};
        let sources = self.spec.sources.clone();
        // only what is under the items left to do (Retry)
        let back: Vec<Was> = std::mem::take(&mut self.spec.back).into_iter().filter(|w| self.top_of(&w.path).is_some()).collect();
        let change = self.spec.perms.unwrap_or_default();
        self.p.phase = "scan".into();
        self.p.scanning = true;
        self.p.files_total = match self.spec.perms {
            None => back.len() as u64,
            Some(_) => {
                let counted = perms::count(&sources, change.deep, &mut |n| {
                    self.p.files_total = n;
                    self.checkpoint().is_ok()
                });
                counted.ok_or(Cancelled)?
            }
        };
        self.p.scanning = false;
        self.p.phase = "perms".into();
        self.p.method = "perms".into();
        let (mut kept, mut batch) = (0usize, Vec::new());
        let undo = self.spec.perms.is_some();
        let mut tell = |path: &Path, was: Option<Was>, done: io::Result<()>| {
            if let Some(was) = was.filter(|_| undo) {
                kept += 1;
                if kept <= KEPT {
                    batch.push(was);
                } else if kept == KEPT + 1 {
                    emit(&Event::Was { items: Vec::new(), over: true });
                }
                if batch.len() >= 200 {
                    emit(&Event::Was { items: std::mem::take(&mut batch), over: false });
                }
            }
            if let Err(e) = done {
                self.error(path, &e);
            }
            self.p.files_done = (self.p.files_done + 1).min(self.p.files_total);
            self.p.current = self.display(path);
            self.checkpoint().is_ok()
        };
        let whole = if undo { perms::change(&change, &sources, &mut tell) } else { perms::back(back.iter(), &mut tell) };
        // also when it was stopped half-way: what was done can be undone
        if !batch.is_empty() {
            emit(&Event::Was { items: batch, over: false });
        }
        if whole { Ok(()) } else { Err(Cancelled) }
    }

    fn delete(&mut self) -> Step<()> {
        let sources = self.spec.sources.clone();
        let recycle = self.spec.recycle.clone();
        let mut permanent = Vec::new();
        self.p.phase = "delete".into();
        self.p.files_total = sources.len() as u64;
        let refused = delete_guard(&sources, &self.spec.expect, &self.spec.keep);
        for src in sources {
            if let Some(why) = refused.get(&src) {
                self.error_msg(&src, why.clone());
                self.p.files_done += 1;
                continue;
            }
            if self.snapshot_refused(&src) {
                continue;
            }
            // nothing in or above a PC's backup folder goes, whatever path names it
            if let Err(e) = confine::refuse_pc_write(&src, true) {
                self.error(&src, &e);
                self.p.files_done += 1;
                continue;
            }
            // no shares at all: the user asked to delete for good
            let bin = if recycle.is_empty() { Bin::Permanent } else { recycle_target(&recycle, &src) };
            match bin {
                Bin::Recycle(root, rel) => {
                    self.p.method = "recycle".into();
                    self.p.current = self.display(&src);
                    self.checkpoint()?;
                    if let Err(e) = to_recycle(&root, &rel, &src) {
                        self.error_msg(&src, e);
                    }
                    self.p.files_done += 1;
                }
                Bin::Missing => {
                    // the bin was asked for: deleting for good instead is not for us to decide
                    self.error_msg(
                        &src,
                        t!("the recycle bin cannot take it (reached through a symbolic link out of the shared folder?): it was not deleted"
                        ),
                    );
                    self.p.files_done += 1;
                }
                Bin::Permanent => {
                    // counted again below, with everything inside
                    self.p.files_total -= 1;
                    permanent.push(src);
                }
            }
        }
        if permanent.is_empty() {
            return Ok(());
        }
        self.p.method = "delete".into();
        // count first, so the bar means something
        self.p.scanning = true;
        let mut total = 0u64;
        walk(&permanent, |_, _| {
            total += 1;
            if total.is_multiple_of(512) {
                self.p.files_total = self.p.files_done + total;
                self.checkpoint()?;
            }
            Ok(())
        })?;
        self.p.scanning = false;
        self.p.files_total = self.p.files_done + total;
        for src in permanent {
            self.remove_tree(&src)?;
        }
        Ok(())
    }

    fn remove_tree(&mut self, root: &Path) -> Step<()> {
        // (path, children already removed)
        let mut stack = vec![(root.to_path_buf(), false)];
        while let Some((path, expanded)) = stack.pop() {
            self.checkpoint()?;
            let Ok(meta) = fs::symlink_metadata(&path) else {
                self.p.files_done += 1;
                continue;
            };
            if meta.is_dir() && !expanded {
                stack.push((path.clone(), true));
                match confine::read_dir(&path) {
                    Ok(rd) => stack.extend(rd.flatten().map(|e| (e.path(), false))),
                    Err(e) => self.error(&path, &e),
                }
                continue;
            }
            self.p.current = self.display(&path);
            let result = if meta.is_dir() { fs::remove_dir(&path) } else { fs::remove_file(&path) };
            if let Err(e) = result {
                // a folder that kept a failed child says so once, for the child
                if !(meta.is_dir() && e.raw_os_error() == Some(libc::ENOTEMPTY)) {
                    self.error(&path, &e);
                }
            }
            self.p.files_done += 1;
            if meta.is_file() {
                self.p.bytes_done += meta.len();
            }
        }
        Ok(())
    }
}

enum Decision {
    Skip,
    Overwrite,
    Rename(PathBuf),
}

/// Where a deleted item goes when the recycle bin was asked for.
#[derive(Debug, PartialEq)]
enum Bin {
    /// the share whose bin takes it, and its path inside the share
    Recycle(RecycleRoot, PathBuf),
    /// already in a recycle bin, or in a thumbnail folder (`@eaDir`): deleted
    /// for good
    Permanent,
    /// under none of the shares: left alone, never deleted for good
    Missing,
}

/// The program that unpacks an archive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tool {
    SevenZip,
    Unrar,
    /// with the flag GNU tar needs for the compression
    Tar(Option<&'static str>),
}

impl Tool {
    fn of(format: Option<crate::archive::Format>) -> Self {
        match format {
            Some(crate::archive::Format::Rar) => Tool::Unrar,
            Some(crate::archive::Format::Tar(flag)) => Tool::Tar(flag),
            _ => Tool::SevenZip,
        }
    }
}

/// The command that unpacks `archive` (the name the tool opens it by: `archive::Input`,
/// unused by tar, which reads stdin) into the folder `into`. A password
/// never goes on the command line, where `ps` shows it to everybody: 7z
/// and unrar read it from stdin (`run_tool` writes it there).
fn tool_command(tool: Tool, archive: &Path, into: &Path, list: Option<&Path>, no_password: bool) -> std::process::Command {
    match tool {
        Tool::Unrar => {
            let mut c = std::process::Command::new("unrar");
            // -y answers "use current password?" for every file after the first
            c.args(["x", "-o+", "-y"]);
            if no_password {
                // fail at once instead of asking
                c.arg("-p-");
            }
            // a list after "--" would be taken for a file name
            if let Some(l) = list {
                c.arg(OsString::from_vec([b"-n@".as_slice(), l.as_os_str().as_bytes()].concat()));
            }
            c.arg("--").arg(archive).arg(OsString::from_vec([into.as_os_str().as_bytes(), b"/"].concat()));
            c
        }
        Tool::Tar(flag) => {
            // the archive comes on stdin
            let mut c = std::process::Command::new("tar");
            c.args(["-x", "-v", "--no-same-owner", "--no-same-permissions"]);
            if let Some(flag) = flag {
                c.arg(flag);
            }
            c.arg("-f").arg("-").arg("-C").arg(into);
            if let Some(l) = list {
                c.args(["--no-recursion", "--verbatim-files-from", "-T"]).arg(l);
            }
            c
        }
        Tool::SevenZip => {
            let mut c = std::process::Command::new("7z");
            c.args(["x", "-y", "-bsp1", "-bb1", "-bse1", "-aoa", "-spd", "-scsUTF-8"]);
            if no_password {
                // an empty -p makes 7z fail at once instead of asking
                c.arg("-p");
            }
            if let Some(l) = list {
                c.arg(OsString::from_vec([b"-i@".as_slice(), l.as_os_str().as_bytes()].concat()));
            }
            c.arg(OsString::from_vec([b"-o".as_slice(), into.as_os_str().as_bytes()].concat())).arg("--").arg(archive);
            c
        }
    }
}

/// What an extraction tool said, as far as the progress cares.
#[derive(Debug, Default)]
struct ToolOutput {
    percent: u64,
    files: u64,
    /// the item in hand
    last: String,
    /// the last lines, for the error message
    tail: Vec<String>,
    /// it wants a (better) password
    password: bool,
}

impl ToolOutput {
    fn take(&mut self, text: &str, tool: Tool) {
        let low = text.to_ascii_lowercase();
        if ["wrong password", "incorrect password", "encrypted archive", "password is incorrect", "enter password"].iter().any(|w| low.contains(w)) {
            self.password = true;
        }
        // 7z: " 45% 12 - dir/file"; unrar: "Extracting  dir/file   45%"
        if let Some(pct) = text.split_whitespace().find_map(|w| w.strip_suffix('%').and_then(|n| n.parse::<u64>().ok())) {
            self.percent = self.percent.max(pct.min(100));
        }
        let file = match tool {
            // tar -v prints just the names
            Tool::Tar(_) => Some(text.to_string()).filter(|f| !f.ends_with('/')),
            // only its "Extracting" lines name files: "b.txt - use current
            // password ?" is a question
            Tool::Unrar => text
                .strip_prefix("Extracting")
                .map(|r| r.trim().trim_end_matches(|c: char| c.is_ascii_digit() || c == '%' || c == ' ' || c == '\u{8}').trim().to_string()),
            Tool::SevenZip => text.strip_prefix("- ").map(str::to_string).or_else(|| text.split_once(" - ").map(|(_, f)| f.to_string())),
        };
        if let Some(f) = file.filter(|f| !f.is_empty() && !f.starts_with("from "))
            && f != self.last {
                self.files += 1;
                self.last = f;
            }
        self.tail.push(text.to_string());
        if self.tail.len() > 12 {
            self.tail.remove(0);
        }
    }
}

/// Where an extraction happens: everything lands in a hidden folder inside
/// the target first, then moves into place under the conflict rule. The
/// same for every tool, and it lets a few items come out on their own.
struct Unpack {
    target: PathBuf,
    /// the folder made for the archive ("into a new folder")
    created: Option<PathBuf>,
    tmp: PathBuf,
}

impl Unpack {
    /// `stem`: the name of the new folder. `stage`: where the archive is opened, when not in
    /// the destination.
    fn prepare(dest: &Path, stem: &str, into_folder: bool, stage: Option<&Path>) -> io::Result<Self> {
        let mut created = None;
        let target = if into_folder {
            let dir = unique_name(dest, OsStr::new(stem), "");
            fs::create_dir(&dir)?;
            confine::made_dir(&dir)?;
            created = Some(dir.clone());
            dir
        } else {
            dest.to_path_buf()
        };
        let tmp = stage.unwrap_or(&target).join(format!(".rynas-x-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        if let Err(e) = fs::create_dir(&tmp) {
            if let Some(dir) = &created {
                let _ = fs::remove_dir(dir);
            }
            return Err(e);
        }
        Ok(Self { target, created, tmp })
    }

    fn list_file(&self) -> PathBuf {
        self.tmp.with_extension("list")
    }

    /// The hidden folder and the list go.
    fn tidy(&self) {
        let _ = fs::remove_dir_all(&self.tmp);
        let _ = fs::remove_file(self.list_file());
    }

    /// Nothing of the extraction stays, the folder made for it included.
    fn discard(&self) {
        self.tidy();
        if let Some(dir) = &self.created {
            let _ = fs::remove_dir_all(dir);
        }
    }
}


/// Whether a name is a copy's temporary file (".name.rynas-part"), SynoFile's names too: a
/// volume may come from a NAS that ran it.
fn part_leftover(b: &[u8]) -> bool {
    b.starts_with(b".")
        && [PART_TAG, LEGACY_PART_TAG]
            .iter()
            .any(|tag| b.strip_suffix(tag.as_bytes()).is_some_and(|rest| rest.len() > 1 && rest.ends_with(b".")))
}

/// Whether a cleanup removes this item: a job's temporary file or
/// extraction folder, or an upload's temporary file nobody wrote to for a
/// day. `meta` is asked for only when the age matters.
fn leftover(name: &OsStr, kind: &fs::FileType, meta: impl FnOnce() -> Option<Metadata>, now: std::time::SystemTime) -> bool {
    let b = name.as_bytes();
    if !b.starts_with(b".") {
        return false;
    }
    if part_leftover(b) || b.starts_with(b".rynas-x-") || b.starts_with(b".synofile-x-") {
        return true;
    }
    kind.is_file()
        && (b.ends_with(b".rynas-upload") || b.ends_with(b".synofile-upload"))
        && meta().is_some_and(|m| crate::names::abandoned(&m, now))
}

/// Every item of the trees under `roots`, folders included and symlinks
/// not followed, in no set order. `visit` may stop the walk.
fn walk<E>(roots: &[PathBuf], mut visit: impl FnMut(&Path, &Metadata) -> Result<(), E>) -> Result<(), E> {
    let mut stack = roots.to_vec();
    while let Some(path) = stack.pop() {
        let Ok(meta) = fs::symlink_metadata(&path) else { continue };
        visit(&path, &meta)?;
        if meta.is_dir()
            && let Ok(rd) = confine::read_dir(&path) {
                stack.extend(rd.flatten().map(|e| e.path()));
            }
    }
    Ok(())
}

/// Every item of the trees under `roots` in the order [`Engine::item`] does them; a folder
/// again, without its metadata, once all in it was visited.
fn walk_in_order<E>(roots: &[PathBuf], mut visit: impl FnMut(&Path, Option<&Metadata>) -> Result<(), E>) -> Result<(), E> {
    let mut stack: Vec<(PathBuf, bool)> = roots.iter().rev().map(|r| (r.clone(), false)).collect();
    while let Some((path, over)) = stack.pop() {
        if over {
            visit(&path, None)?;
            continue;
        }
        let Ok(meta) = fs::symlink_metadata(&path) else { continue };
        visit(&path, Some(&meta))?;
        if meta.is_dir() {
            let mut names: Vec<OsString> = confine::read_dir(&path).map(|rd| rd.flatten().map(|e| e.file_name()).collect()).unwrap_or_default();
            rynas_files::names::sort_natural(&mut names, |n| n);
            let inside: Vec<(PathBuf, bool)> = names.iter().rev().map(|n| (path.join(n), false)).collect();
            stack.push((path, true));
            stack.extend(inside);
        }
    }
    Ok(())
}

/// The share whose recycle bin takes `src`, and the path inside it.
fn recycle_target(roots: &[RecycleRoot], src: &Path) -> Bin {
    let (Some(parent), Some(name)) = (src.parent(), src.file_name()) else { return Bin::Missing };
    // a personal home is reached through a symlink: compare real paths first
    if let Ok(real_parent) = fs::canonicalize(parent) {
        let real = real_parent.join(name);
        for root in roots {
            let base = fs::canonicalize(&root.path).unwrap_or_else(|_| root.path.clone());
            if let Some(bin) = locate(root, &real, &base) {
                return bin;
            }
        }
    }
    // reached through a symlink that leaves the share: the path as given
    // still names the share, and the bin can take the item as long as it
    // lives on the share's own file system (a rename, nothing copied)
    let item_dev = fs::symlink_metadata(src).ok().map(|m| m.dev());
    for root in roots {
        let same_fs = item_dev.is_some() && fs::metadata(&root.path).ok().map(|m| m.dev()) == item_dev;
        if let Some(bin) = locate(root, src, &root.path).filter(|_| same_fs) {
            return bin;
        }
    }
    Bin::Missing
}

/// Where `path` falls under `base`, the folder of `root`.
fn locate(root: &RecycleRoot, path: &Path, base: &Path) -> Option<Bin> {
    let rel = path.strip_prefix(base).ok()?;
    if rel.as_os_str().is_empty() {
        return None;
    }
    let inside_bin = rel.components().any(|c| c.as_os_str() == crate::shares::RECYCLE || c.as_os_str() == "@eaDir");
    Some(if inside_bin { Bin::Permanent } else { Bin::Recycle(root.clone(), rel.to_path_buf()) })
}

/// Moves `src` into the share's recycle bin with the layout Samba's `vfs_recycle` uses as
/// rynas configures it (`recycle:repository = #recycle`, `keeptree`, `versions`, `touch`):
/// `<share>/#recycle/<folders of the item>/<name>`, and when that name is taken
/// `Copy #1 of <name>`, `Copy #2 of <name>`… Folders made on the way get mode 0770 (minus
/// the share's default ACL, as Samba's `directory_mode`). The access time becomes the
/// deletion time (`touch`); the move itself sets the ctime the cleanup task
/// (`smb.recycle-cleanup`) reads. A rename only: an item on another filesystem (a mount
/// inside the share) is refused, never copied nor deleted for good. Runs as the user.
pub fn to_recycle(root: &RecycleRoot, rel: &Path, src: &Path) -> Result<(), String> {
    let bin = root.path.join(crate::shares::RECYCLE);
    let target = bin.join(rel);
    let parent = target.parent().unwrap_or(&bin).to_path_buf();
    make_bin_dirs(&root.path, parent.strip_prefix(&root.path).unwrap_or(Path::new(crate::shares::RECYCLE))).map_err(|e| describe(&e))?;
    let name = target.file_name().unwrap_or_default().to_os_string();
    let mut candidate = target;
    let mut n = 1u32;
    loop {
        match rename_noreplace(src, &candidate) {
            Ok(()) => break,
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists || e.raw_os_error() == Some(libc::EEXIST) || e.raw_os_error() == Some(libc::ENOTEMPTY) => {
                let mut versioned = OsString::from(format!("Copy #{n} of "));
                versioned.push(&name);
                candidate = parent.join(versioned);
                n += 1;
                if n > 10_000 {
                    return Err(describe(&e));
                }
            }
            Err(e) if e.raw_os_error() == Some(libc::EXDEV) => {
                return Err(t!("the recycle bin is on another filesystem: it was not deleted"));
            }
            Err(e) => return Err(describe(&e)),
        }
    }
    // touch: the access time is when it went to the bin (the modification time stays)
    if let Ok(c) = CString::new(candidate.as_os_str().as_bytes()) {
        let times = [libc::timespec { tv_sec: 0, tv_nsec: libc::UTIME_NOW }, libc::timespec { tv_sec: 0, tv_nsec: libc::UTIME_OMIT }];
        // SAFETY: a valid C string and two timespecs
        unsafe { libc::utimensat(libc::AT_FDCWD, c.as_ptr(), times.as_ptr(), libc::AT_SYMLINK_NOFOLLOW) };
        // what is in a folder keeps its old ctime, and the folder's own no longer tells once
        // something is restored from it: the time stays on it for the cleanup task
        // (rynas-services, `recycle::DELETED_XATTR`). Best effort: not every filesystem has them
        if let Ok(meta) = fs::symlink_metadata(&candidate)
            && meta.is_dir()
        {
            let at = meta.ctime().to_string();
            // SAFETY: valid C strings and a value of the length given
            unsafe { libc::lsetxattr(c.as_ptr(), c"user.rynas.deleted".as_ptr(), at.as_ptr().cast(), at.len(), 0) };
        }
    }
    Ok(())
}

/// The folders of the recycle bin down to an item's: made one at a time, each a real folder
/// (a link planted as `#recycle` or below it would carry the deleted items out of the share).
fn make_bin_dirs(share: &Path, rel: &Path) -> io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    let mut at = share.to_path_buf();
    for part in rel.components() {
        at.push(part);
        match fs::DirBuilder::new().mode(0o770).create(&at) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
        if !fs::symlink_metadata(&at)?.is_dir() {
            return Err(confine::outside());
        }
    }
    Ok(())
}

/// The file name of a new archive: the user's, with the format's extension added when
/// it does not end with one already.
fn archive_name(name: Option<&str>, tar_zstd: bool) -> String {
    let mut name = name.map(str::to_string).unwrap_or_else(|| t!("Archive"));
    let lower = name.to_ascii_lowercase();
    if tar_zstd {
        if !crate::archive::TAR_ZSTD.iter().any(|ext| lower.ends_with(ext)) {
            name.push_str(crate::archive::TAR_ZSTD[0]);
        }
    } else if !lower.ends_with(".zip") {
        name.push_str(".zip");
    }
    name
}

/// The zstd level for the dialog's choice. Measured with three workers: level 3 (zstd's
/// own default) goes faster than a hard disk writes even on a 4-core Celeron; 9 makes
/// archives some 9% smaller at a fifth of the speed; above it the gain is a few percent
/// more for many times the time (19 is some 85 times slower than 3): not offered. The
/// zip's "store" has no place in a .tar.zst; it gets the normal level.
fn zstd_level(level: &str) -> i32 {
    match level {
        "fast" => 1,
        "best" => 9,
        _ => 3,
    }
}

/// zstd's worker threads: every core but one, which stays for the file services and
/// the web interface (three on a 4-core NAS), at most four (some 36 MB each).
fn zstd_workers() -> u32 {
    let cores = std::thread::available_parallelism().map_or(1, |n| n.get());
    cores.saturating_sub(1).clamp(1, 4) as u32
}

/// A file's data exactly as long as its tar header says: zeros after the end
/// when the file got shorter meanwhile (`short`), nothing past it when it
/// grew, so the archive stays readable. `progress` hears of every chunk and
/// may stop the archive with an error.
struct Exact<R, F> {
    inner: R,
    left: u64,
    short: bool,
    progress: F,
}

impl<R: Read, F: FnMut(u64) -> io::Result<()>> Read for Exact<R, F> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.left == 0 || buf.is_empty() {
            return Ok(0);
        }
        let want = buf.len().min(usize::try_from(self.left).unwrap_or(usize::MAX));
        let mut n = if self.short { 0 } else { self.inner.read(&mut buf[..want])? };
        if n == 0 {
            self.short = true;
            buf[..want].fill(0);
            n = want;
        }
        self.left -= n as u64;
        (self.progress)(n as u64)?;
        Ok(n)
    }
}

/// "Foto.tar.gz" → "Foto", "dati.zip" → "dati"
pub fn archive_stem(name: &str) -> &str {
    let lower = name.to_ascii_lowercase();
    for ext in [".tar.gz", ".tar.bz2", ".tar.xz", ".tar.zst", ".tar.zstd", ".tar.lz", ".tgz", ".tbz2", ".tbz", ".txz", ".tzst", ".tzstd"] {
        if lower.ends_with(ext) && name.len() > ext.len() {
            return &name[..name.len() - ext.len()];
        }
    }
    match name.rfind('.') {
        Some(i) if i > 0 => &name[..i],
        _ => name,
    }
}

/// The sources a deletion leaves alone, with the reason: with checks (`expect`), every
/// source must still be what the interface saw (a source without a check, or changed since,
/// stays); with groups of copies alike (`keep`, the duplicate finder), the last copy of a
/// group still as seen never goes, whatever was picked.
fn delete_guard(sources: &[PathBuf], expect: &[Expected], keep: &[Vec<Expected>]) -> std::collections::HashMap<PathBuf, String> {
    use std::collections::{HashMap, HashSet};
    let mut refused = HashMap::new();
    if !expect.is_empty() {
        let seen: HashMap<&Path, Option<&Seen>> = expect.iter().map(|e| (e.path.as_path(), e.seen.as_ref())).collect();
        for src in sources {
            match seen.get(src.as_path()) {
                Some(was) if Seen::still(*was, src) => {}
                _ => {
                    refused.insert(src.clone(), t!("changed since it was looked at: not deleted"));
                }
            }
        }
    }
    let mut going: HashSet<&Path> = sources.iter().filter(|s| !refused.contains_key(*s)).map(PathBuf::as_path).collect();
    for group in keep {
        let survivors = group.iter().filter(|m| !going.contains(m.path.as_path()) && Seen::still(m.seen.as_ref(), &m.path)).count();
        if survivors == 0
            && let Some(spare) = group.iter().find(|m| going.contains(m.path.as_path()))
        {
            going.remove(spare.path.as_path());
            refused.insert(spare.path.clone(), t!("the last copy of its group stays: not deleted"));
        }
    }
    refused
}

/// Marks a temporary file as this live job's: an exclusive lock held as long as the file
/// is open, so the clean-up of another job ([`in_use`]) leaves it alone.
fn hold(file: &File) {
    // SAFETY: a valid descriptor; a filesystem without locks just leaves it unmarked
    unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
}

/// Whether a leftover belongs to a job still running: a temporary file another worker
/// holds ([`hold`]), or the extraction folder (`.rynas-x-<pid>`) of a worker still alive.
fn in_use(path: &Path, name: &OsStr) -> bool {
    let b = name.as_bytes();
    if let Some(pid) = b.strip_prefix(b".rynas-x-") {
        let digits: Vec<u8> = pid.iter().copied().take_while(u8::is_ascii_digit).collect();
        return std::str::from_utf8(&digits).ok().and_then(|d| d.parse().ok()).is_some_and(crate::fsops::alive);
    }
    let Ok(file) = OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(path) else { return false };
    if !file.metadata().is_ok_and(|m| m.is_file()) {
        return false;
    }
    // SAFETY: a valid descriptor; the lock (if taken) goes with the descriptor
    let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    rc != 0 && io::Error::last_os_error().raw_os_error() == Some(libc::EWOULDBLOCK)
}

/// The admitted share root that holds `real`; outside a jail (tests), a root at `fallback`.
fn share_of(real: &Path, fallback: &Path) -> io::Result<Arc<confine::Root>> {
    match confine::root_of(real) {
        Some(root) => Ok(root),
        None if !confine::active() => Ok(Arc::new(confine::Root::open(fallback)?)),
        None => Err(confine::outside()),
    }
}

/// A synchronization's member as a relative path of plain components (never `..`, `.`,
/// a root, or an empty path); `None` for anything else.
fn plain_rel(member: &str) -> Option<PathBuf> {
    let rel = PathBuf::from(member);
    let plain = !member.is_empty() && !member.contains('\0') && rel.components().all(|c| matches!(c, std::path::Component::Normal(_)));
    plain.then_some(rel)
}

/// The folder `parent` (plain components) below `dest`, made as needed: each folder made is
/// checked to lie in the jail ([`confine::made_dir`]); an existing link on the way is
/// followed only while it stays inside its share ([`confine::Root::resolve`]); a file in
/// the way is an error.
fn sync_dir(dest: &Path, parent: &Path) -> io::Result<PathBuf> {
    let mut at = dest.to_path_buf();
    for part in parent.components() {
        let std::path::Component::Normal(name) = part else { return Err(io::Error::from(io::ErrorKind::InvalidInput)) };
        let next = at.join(name);
        match fs::symlink_metadata(&next) {
            Ok(meta) if meta.is_dir() => at = next,
            Ok(meta) if meta.file_type().is_symlink() => {
                let root = share_of(&at, dest)?;
                let real = root.resolve(root.rel_of(&next).ok_or_else(confine::outside)?, true)?;
                if !fs::symlink_metadata(&real)?.is_dir() {
                    return Err(io::Error::from_raw_os_error(libc::ENOTDIR));
                }
                at = real;
            }
            Ok(_) => return Err(io::Error::from_raw_os_error(libc::ENOTDIR)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                fs::create_dir(&next)?;
                confine::made_dir(&next)?;
                at = next;
            }
            Err(e) => return Err(e),
        }
    }
    Ok(at)
}

/// `path`, found under the selected item `top`, relative to the folder `top` is in: the
/// name of an archive member and of a progress line. Items picked in several folders (flat
/// view, search hits) sit side by side by their own names and never carry a real path.
fn under_top<'a>(top: &Path, path: &'a Path) -> &'a Path {
    top.parent().and_then(|base| path.strip_prefix(base).ok()).unwrap_or(path)
}

/// Hidden name a copy is written under before the rename into place.
fn part_name(name: &OsStr) -> OsString {
    crate::names::part_os(name, PART_TAG)
}

/// Moves an extracted item into place: folders are merged, a clash is
/// settled by the conflict rule (asking is not possible here: "ask" keeps
/// both, like the NAS does).
fn merge(from: &Path, to: &Path, policy: Policy) -> io::Result<()> {
    let Ok(old) = fs::symlink_metadata(to) else { return fs::rename(from, to) };
    let new = fs::symlink_metadata(from)?;
    if old.is_dir() && new.is_dir() {
        // an existing folder merged into may be a mount of somewhere else
        confine::refuse_pc_write(to, false)?;
        // one item that fails does not keep the others out: the first error is the answer
        let mut failed = None;
        for item in confine::read_dir(from)?.flatten() {
            if let Err(e) = merge(&item.path(), &to.join(item.file_name()), policy) {
                failed.get_or_insert(e);
            }
        }
        return failed.map_or(Ok(()), Err);
    }
    // a file where a folder is (or the other way round) is never replaced: said, not dropped
    if policy == Policy::Overwrite && old.is_dir() != new.is_dir() {
        return Err(io::Error::other(if old.is_dir() { t!("a folder with the same name is in its place") } else { t!("a file with the same name is in its place") }));
    }
    let replace = !old.is_dir()
        && !new.is_dir()
        && match policy {
            Policy::Overwrite => true,
            Policy::Newer => new.mtime() > old.mtime(),
            _ => false,
        };
    if replace {
        return fs::rename(from, to);
    }
    if matches!(policy, Policy::Skip | Policy::Newer | Policy::Overwrite) {
        return Ok(());
    }
    let parent = to.parent().unwrap_or(Path::new("."));
    fs::rename(from, unique_name(parent, to.file_name().unwrap_or_default(), ""))
}

/// The names in a folder, those that are text.
fn names_in(dir: &Path) -> Vec<String> {
    confine::read_dir(dir).map(|d| d.flatten().filter_map(|e| e.file_name().into_string().ok()).collect()).unwrap_or_default()
}

/// The name of the folder made for an archive, one the destination takes.
fn folder_name(dest: &Path, archive: &str) -> String {
    let stem = archive_stem(archive);
    if destname::refuses(dest, &[]) { destname::fit(stem).into_owned() } else { stem.to_string() }
}

fn archive_names() -> String {
    t!("the archive holds names this disk does not take: copy it first to a folder of the NAS you can write in")
}

/// "name.ext" if free, else "name (1).ext", "name (2).ext"... With a `tag`,
/// "name - Copia.ext", then "name - Copia (1).ext".
pub fn unique_name(dir: &Path, name: &OsStr, tag: &str) -> PathBuf {
    names_tried(dir, name, tag).find(|p| fs::symlink_metadata(p).is_err()).unwrap()
}

/// The names [`unique_name`] tries, in their order.
fn names_tried(dir: &Path, name: &OsStr, tag: &str) -> impl Iterator<Item = PathBuf> {
    let text = name.to_string_lossy();
    // "a.tar.zst" → "a (1).tar.zst": a compressed tar's extension is one
    let stem = archive_stem(&text);
    let (dir, start, ext) = (dir.to_path_buf(), format!("{stem}{tag}"), text[stem.len()..].to_string());
    // the plain name first, when it is free
    std::iter::once(dir.join(format!("{start}{ext}"))).chain((1u64..).map(move |n| dir.join(format!("{start} ({n}){ext}"))))
}

fn timespec(sec: i64, nsec: i64) -> libc::timespec {
    libc::timespec { tv_sec: sec as _, tv_nsec: nsec as _ }
}

fn set_file_times(file: &File, meta: &Metadata) {
    let times = [timespec(meta.atime(), meta.atime_nsec()), timespec(meta.mtime(), meta.mtime_nsec())];
    // SAFETY: an open descriptor and two timespecs
    unsafe { libc::futimens(file.as_raw_fd(), times.as_ptr()) };
}

fn set_times(path: &Path, meta: &Metadata) {
    let Ok(c) = CString::new(path.as_os_str().as_bytes()) else { return };
    let times = [timespec(meta.atime(), meta.atime_nsec()), timespec(meta.mtime(), meta.mtime_nsec())];
    // SAFETY: a valid C string and two timespecs
    unsafe { libc::utimensat(libc::AT_FDCWD, c.as_ptr(), times.as_ptr(), libc::AT_SYMLINK_NOFOLLOW) };
}

/// Narrows what was just made (`made`, open) to no more mode bits than its source has
/// (`source_mode`, in group `source_gid`), `keep` bits aside (the owner's, while a folder
/// fills or a file is verified): whatever the umask or a default ACL of the destination
/// gave, a copy is never more open than its original. Owner and others keep at most the
/// source's bits; the group the source's group bits when the copy has the source's group,
/// else the source's "other" bits (0644 root:root stays 0644, 0640 root:shadow becomes
/// 0600). With an ACL the group bits are its mask, so named entries narrow too. Copies to a server (SFTP, SMB) take the server's
/// modes: SMB has none, and the file manager's SFTP client sets none.
fn keep_private(made: &File, source_mode: u32, source_gid: Option<u32>, keep: u32) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let m = made.metadata()?;
    let now = m.mode() & 0o7777;
    // a copy in another group than its source's: that group's members get what anybody
    // could do with the source (its "other" bits), never what its own group could
    let group = match source_gid {
        Some(gid) if gid != m.gid() => (source_mode & 0o007) << 3,
        _ => source_mode & 0o070,
    };
    let allowed = (source_mode & 0o700) | group | (source_mode & 0o007);
    // a setgid the folder inherited from its parent stays (new files keep the parent's group)
    let mode = (now & (allowed | keep) & 0o777) | (now & 0o2000);
    if mode != now {
        made.set_permissions(fs::Permissions::from_mode(mode))?;
    }
    Ok(())
}

/// What a hole reads as, compared a piece at a time.
static ZEROS: [u8; 64 * 1024] = [0; 64 * 1024];

/// Whether a file has holes: fewer blocks on the disk than its length asks for.
fn has_holes(meta: &Metadata) -> bool {
    meta.blocks().saturating_mul(512) < meta.len()
}

/// The next stretch of data of a file with holes, from `at` on: its start, where the
/// descriptor is left, and its end; both `size` when only a hole is left. Where the
/// filesystem cannot tell, all of it is data.
fn next_data(file: &File, at: u64, size: u64) -> io::Result<(u64, u64)> {
    let seek = |to: u64, whence: libc::c_int| {
        // SAFETY: an open descriptor
        let found = unsafe { libc::lseek(file.as_raw_fd(), to as libc::off_t, whence) };
        u64::try_from(found).map_err(|_| io::Error::last_os_error())
    };
    let (start, end) = match seek(at, libc::SEEK_DATA) {
        Ok(start) if start < size => (start, seek(start, libc::SEEK_HOLE).ok().filter(|end| *end > start).unwrap_or(size).min(size)),
        Ok(_) => (size, size),
        Err(e) if e.raw_os_error() == Some(libc::ENXIO) => (size, size),
        Err(_) => (at, size),
    };
    seek(start, libc::SEEK_SET)?;
    Ok((start, end))
}

/// The mount a path lives on: (mount point, filesystem type), longest match.
fn mount_of(mounts: &str, path: &Path) -> Option<(PathBuf, String)> {
    mounts
        .lines()
        .filter_map(|line| {
            let mut f = line.split(' ');
            let (_, point, kind) = (f.next()?, f.next()?, f.next()?);
            let point = PathBuf::from(point.replace("\\040", " "));
            path.starts_with(&point).then(|| (point, kind.to_string()))
        })
        .max_by_key(|(p, _)| p.as_os_str().len())
}

/// A size in the worker's messages: the shared server rule (`1.50 GiB`, binary units, `.`).
pub fn human(bytes: u64) -> String {
    rynas_api_types::units::human_bytes(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unique_names() {
        let dir = std::env::temp_dir().join(format!("rynas-files-unique-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("a.txt"), "").unwrap();
        assert_eq!(unique_name(&dir, OsStr::new("a.txt"), ""), dir.join("a (1).txt"));
        fs::write(dir.join("a (1).txt"), "").unwrap();
        assert_eq!(unique_name(&dir, OsStr::new("a.txt"), ""), dir.join("a (2).txt"));
        assert_eq!(unique_name(&dir, OsStr::new("a.txt"), " - Copia"), dir.join("a - Copia.txt"));
        assert_eq!(unique_name(&dir, OsStr::new(".bashrc"), ""), dir.join(".bashrc"));
        fs::write(dir.join(".bashrc"), "").unwrap();
        assert_eq!(unique_name(&dir, OsStr::new(".bashrc"), ""), dir.join(".bashrc (1)"));
        fs::write(dir.join("b.tar.zst"), "").unwrap();
        assert_eq!(unique_name(&dir, OsStr::new("b.tar.zst"), ""), dir.join("b (1).tar.zst"));
        assert_eq!(unique_name(&dir, OsStr::new("b.tar.zst"), " - Copia"), dir.join("b - Copia.tar.zst"));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn part_names_stay_short() {
        let long = "è".repeat(120);
        let part = part_name(OsStr::new(&long));
        assert!(part.len() <= 255);
        assert!(part.to_str().is_some());
        assert_eq!(part_name(OsStr::new("a.txt")), OsString::from(".a.txt.rynas-part"));
    }

    fn scratch(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("rynas-files-worker-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn delete_spec(sources: Vec<PathBuf>, recycle: Vec<RecycleRoot>) -> Spec {
        serde_json::from_value(serde_json::json!({ "op": "delete", "sources": sources, "recycle": recycle })).unwrap()
    }

    fn engine(spec: Spec) -> Engine {
        Engine::new(spec, Arc::new(Shared::new(0)))
    }

    #[test]
    fn permissions_change_and_go_back_only_under_the_sources() {
        use std::os::unix::fs::PermissionsExt;
        let dir = scratch("perms");
        fs::create_dir_all(dir.join("d")).unwrap();
        let (a, b) = (dir.join("d/a"), dir.join("b"));
        for f in [&a, &b] {
            fs::write(f, b"x").unwrap();
            fs::set_permissions(f, fs::Permissions::from_mode(0o600)).unwrap();
        }
        let mode = |p: &Path| fs::metadata(p).unwrap().mode() & 0o777;
        let mut e = engine(serde_json::from_value(serde_json::json!({ "op": "perms", "sources": [dir.join("d")], "perms": { "mask": 0o040, "bits": 0o040, "deep": true } })).unwrap());
        assert!(e.run().is_ok());
        assert_eq!((mode(&a), mode(&b), e.p.files_total, e.p.files_done, e.p.errors), (0o640, 0o600, 2, 2, 0));
        // the second item is under none of the sources: not touched
        let was = |p: &Path| serde_json::json!({ "path": p, "ino": fs::metadata(p).unwrap().ino(), "mode": 0o644, "uid": fs::metadata(p).unwrap().uid(), "gid": fs::metadata(p).unwrap().gid() });
        let mut e = engine(serde_json::from_value(serde_json::json!({ "op": "perms", "sources": [dir.join("d")], "back": [was(&a), was(&b)] })).unwrap());
        assert!(e.run().is_ok());
        assert_eq!((mode(&a), mode(&b), e.p.files_total), (0o644, 0o600, 1));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_refused_write_names_the_destination() {
        use std::os::unix::fs::PermissionsExt;
        let dir = scratch("denied");
        let (src, dest) = (dir.join("src"), dir.join("sistema"));
        fs::create_dir_all(src.join("a")).unwrap();
        fs::write(src.join("a/f.txt"), b"x").unwrap();
        fs::create_dir_all(dest.join("a")).unwrap();
        let spec: Spec = serde_json::from_value(serde_json::json!({ "op": "copy", "sources": [src.join("a")], "dest": dest })).unwrap();
        let mut e = engine(spec);
        assert_eq!(e.dest_display(&dest), "sistema");
        assert_eq!(e.dest_display(&dest.join("a/f.txt")), "sistema/a/f.txt");
        assert_eq!(e.dest_display(Path::new("/elsewhere/x")), "/elsewhere/x");
        // a folder below the destination the user may not write to (root writes anyway)
        if unsafe { libc::geteuid() } != 0 {
            fs::set_permissions(dest.join("a"), fs::Permissions::from_mode(0o500)).unwrap();
            let denied = io::Error::from_raw_os_error(libc::EACCES);
            e.write_error(&src.join("a/f.txt"), &dest.join("a/f.txt"), &denied);
            assert_eq!(e.p.errors, 1);
            fs::set_permissions(dest.join("a"), fs::Permissions::from_mode(0o755)).unwrap();
        }
        let _ = fs::remove_dir_all(&dir);
    }

    /// A folder copied into itself stops the job before anything is touched, with a code of
    /// its own and the folder named apart from the English message (the interface's words).
    #[test]
    fn a_folder_into_itself_is_refused_with_its_name() {
        let dir = scratch("itself");
        let src = dir.join("photos");
        fs::create_dir_all(src.join("2024")).unwrap();
        fs::write(src.join("a.jpg"), b"jpg").unwrap();
        for op in ["copy", "move"] {
            let spec: Spec = serde_json::from_value(serde_json::json!({ "op": op, "sources": [src], "dest": src.join("2024") })).unwrap();
            let mut e = engine(spec);
            let _ = e.run();
            assert_eq!(e.fatal.as_ref().map(|f| f.0), Some(c::INTO_ITSELF), "{op}");
            assert_eq!(e.fatal_path, "photos", "{op}");
            assert!(!src.join("2024/photos").exists() && src.join("a.jpg").is_file(), "{op}");
        }
        // a later failure of another kind names no item
        let spec: Spec = serde_json::from_value(serde_json::json!({ "op": "copy", "sources": [src], "dest": src.join("2024") })).unwrap();
        let mut e = engine(spec);
        let _ = e.run();
        e.fail(c::INTERNAL, "x".into());
        assert!(e.fatal_path.is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    /// A copy that differs from its original once read back fails with its own code, and is
    /// never taken for a connection's fault (no new connection, no retry).
    #[test]
    fn a_failed_verification_has_its_own_code() {
        let e = remote_jobs::verify_failed();
        assert_eq!(crate::fsops::io_code(&e), c::VERIFY_FAILED);
        assert!(!crate::remote::retryable(&e));
        assert_eq!(describe(&e), "verification failed: the copy differs from the original");
    }

    #[test]
    fn syncs_members_at_their_paths_and_never_out() {
        let dir = scratch("sync");
        let (a, b, outside) = (dir.join("a"), dir.join("b"), dir.join("outside"));
        for d in [&a, &b, &outside] {
            fs::create_dir_all(d).unwrap();
        }
        fs::create_dir_all(a.join("sub/deep")).unwrap();
        fs::write(a.join("sub/deep/f.txt"), b"deep").unwrap();
        fs::create_dir_all(a.join("newdir/in")).unwrap();
        fs::write(a.join("newdir/in/g.txt"), b"g").unwrap();
        fs::write(a.join("top.txt"), b"new").unwrap();
        fs::write(b.join("top.txt"), b"old").unwrap();
        fs::write(outside.join("secret"), b"s").unwrap();
        std::os::unix::fs::symlink(&outside, a.join("link")).unwrap();
        fs::create_dir_all(a.join("evil")).unwrap();
        fs::write(a.join("evil/x.txt"), b"x").unwrap();
        std::os::unix::fs::symlink(&outside, b.join("evil")).unwrap();
        let members = ["sub/deep/f.txt", "newdir", "top.txt", "../outside/secret", "link/secret", "evil/x.txt"];
        let spec: Spec = serde_json::from_value(serde_json::json!({ "op": "sync", "sources": [&a], "dest": &b, "members": members, "conflict": "overwrite" })).unwrap();
        let mut e = engine(spec);
        assert!(e.sync().is_ok());
        assert_eq!(fs::read(b.join("sub/deep/f.txt")).unwrap(), b"deep");
        assert_eq!(fs::read(b.join("newdir/in/g.txt")).unwrap(), b"g");
        assert_eq!(fs::read(b.join("top.txt")).unwrap(), b"new");
        // a member with "..", one through a link out of the source, one into a link out of
        // the destination: each an error, nothing read or written out there
        assert_eq!(e.p.errors, 3, "{:?}", e.p);
        assert!(!b.join("secret").exists() && !b.join("link").exists());
        assert!(!outside.join("x.txt").exists());
        assert_eq!(fs::read_dir(&outside).unwrap().count(), 1);
        // nested folders are refused whole
        let spec: Spec = serde_json::from_value(serde_json::json!({ "op": "sync", "sources": [&a], "dest": a.join("sub"), "members": ["top.txt"], "conflict": "overwrite" })).unwrap();
        let mut e = engine(spec);
        assert!(e.sync().is_ok());
        assert!(!a.join("sub/top.txt").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn syncs_only_what_is_still_as_compared_and_bins_what_it_replaces() {
        let dir = scratch("sync-checks");
        let (a, b) = (dir.join("a"), dir.join("b"));
        fs::create_dir_all(&a).unwrap();
        fs::create_dir_all(&b).unwrap();
        for (n, t) in [("same", "new"), ("changed", "new"), ("dest-changed", "new")] {
            fs::write(a.join(n), t).unwrap();
            fs::write(b.join(n), "old").unwrap();
        }
        let seen = |p: &Path| Some(Seen::of(&fs::symlink_metadata(p).unwrap()));
        let expect: Vec<_> = ["same", "changed", "dest-changed"].iter().map(|n| serde_json::json!({ "path": n, "seen": seen(&a.join(n)) })).collect();
        let expect_dest: Vec<_> = ["same", "changed", "dest-changed"].iter().map(|n| serde_json::json!({ "path": n, "seen": seen(&b.join(n)) })).collect();
        // after the comparison: a source and a destination change
        fs::write(a.join("changed"), "newer still").unwrap();
        fs::write(b.join("dest-changed"), "edited on the right").unwrap();
        let recycle = [RecycleRoot { name: "B".into(), path: b.clone() }];
        let spec: Spec = serde_json::from_value(serde_json::json!({ "op": "sync", "sources": [&a], "dest": &b, "members": ["same", "changed", "dest-changed"], "conflict": "overwrite", "recycle": recycle, "expect": expect, "expect_dest": expect_dest })).unwrap();
        let mut e = engine(spec);
        assert!(e.sync().is_ok());
        assert_eq!(fs::read_to_string(b.join("same")).unwrap(), "new");
        // the file it replaced is in the bin, not lost
        assert_eq!(fs::read_to_string(b.join("#recycle/same")).unwrap(), "old");
        assert_eq!(fs::read_to_string(b.join("changed")).unwrap(), "old");
        assert_eq!(fs::read_to_string(b.join("dest-changed")).unwrap(), "edited on the right");
        assert_eq!(e.p.errors, 2);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_last_copy_of_a_group_and_changed_files_stay() {
        let dir = scratch("keep");
        let p: Vec<PathBuf> = ["a", "b", "c"].iter().map(|n| dir.join(n)).collect();
        for f in &p {
            fs::write(f, "same").unwrap();
        }
        let ex = |f: &Path| Expected { path: f.to_path_buf(), seen: Some(Seen::of(&fs::symlink_metadata(f).unwrap())) };
        let expect: Vec<Expected> = p.iter().map(|f| ex(f)).collect();
        let group = vec![expect.clone()];
        // all three picked: one stays
        let refused = delete_guard(&p, &expect, &group);
        assert_eq!(refused.len(), 1, "{refused:?}");
        // two picked, the third changed since: the group would be gone, one picked stays
        fs::write(&p[2], "edited").unwrap();
        let refused = delete_guard(&p[..2], &expect[..2], &group);
        assert_eq!(refused.len(), 1, "{refused:?}");
        // a source changed since it was looked at stays, a source without a check too
        let refused = delete_guard(&p, &expect, &[]);
        assert!(refused.contains_key(&p[2]) && refused.len() == 1);
        let refused = delete_guard(&p, &expect[..1], &[]);
        assert_eq!(refused.len(), 2);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_held_temporary_file_is_in_use() {
        let dir = scratch("held");
        let part = dir.join(".a.rynas-part");
        let f = OpenOptions::new().write(true).create_new(true).open(&part).unwrap();
        hold(&f);
        assert!(in_use(&part, OsStr::new(".a.rynas-part")));
        drop(f);
        assert!(!in_use(&part, OsStr::new(".a.rynas-part")));
        assert!(in_use(&dir, OsStr::new(&format!(".rynas-x-{}", std::process::id()))));
        assert!(!in_use(&dir, OsStr::new(".rynas-x-999999999")));
        let _ = fs::remove_dir_all(&dir);
    }

    /// Moved onto itself through another way (a hard link stands for a folder mounted twice):
    /// "overwrite" replaces nothing and removes nothing.
    #[test]
    fn names_the_destination_does_not_take_are_adapted_all_the_way_down() {
        let dir = scratch("adapt");
        let (src, dest) = (dir.join("s: 1"), dir.join("d"));
        fs::create_dir_all(src.join("in?")).unwrap();
        fs::create_dir_all(&dest).unwrap();
        for (f, text) in [("a:b.txt", "1"), ("a?b.txt", "2"), ("a_b.txt", "3"), ("in?/end.", "4")] {
            fs::write(src.join(f), text).unwrap();
        }
        let mut e = engine(serde_json::from_value(serde_json::json!({ "op": "copy", "sources": [&src], "dest": &dest })).unwrap());
        e.adapt = true;
        assert!(e.item(&src, &dest, OsStr::new("s_ 1"), false, true).is_ok());
        let read = |f: &str| fs::read_to_string(dest.join("s_ 1").join(f)).unwrap();
        assert_eq!([read("a_b (2).txt"), read("a_b (3).txt"), read("a_b.txt"), read("in_/end_")], ["1", "2", "3", "4"]);
        assert_eq!((e.p.adapted, e.p.errors), (5, 0));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn an_item_goes_under_the_name_it_is_given() {
        let dir = scratch("into");
        for d in ["a", "b"] {
            fs::create_dir_all(dir.join(d)).unwrap();
        }
        fs::write(dir.join("a/x_y"), "1").unwrap();
        fs::write(dir.join("a/z"), "2").unwrap();
        for op in ["copy", "move"] {
            let to = dir.join("b").join(op);
            fs::create_dir(&to).unwrap();
            let mut e = engine(serde_json::from_value(serde_json::json!({ "op": op, "sources": [dir.join("a/x_y"), dir.join("a/z")], "into": ["x:y", "z"], "dest": &to })).unwrap());
            assert!(e.transfer().is_ok() && e.fatal.is_none());
            assert_eq!((fs::read_to_string(to.join("x:y")).unwrap(), fs::read_to_string(to.join("z")).unwrap()), ("1".into(), "2".into()), "{op}");
        }
        assert!(!dir.join("a/x_y").exists());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_move_onto_the_same_file_removes_nothing() {
        let dir = scratch("same");
        let (src, dest) = (dir.join("src"), dir.join("dest"));
        fs::create_dir_all(&src).unwrap();
        fs::create_dir_all(&dest).unwrap();
        fs::write(src.join("a"), "only").unwrap();
        fs::hard_link(src.join("a"), dest.join("a")).unwrap();
        let spec: Spec = serde_json::from_value(serde_json::json!({ "op": "move", "sources": [src.join("a")], "dest": &dest, "conflict": "overwrite" })).unwrap();
        let mut e = engine(spec);
        assert!(e.transfer().is_ok());
        assert_eq!((e.p.skipped, e.p.errors), (1, 0));
        assert!(src.join("a").exists() && dest.join("a").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    /// The originals of a move go after their copies are on the disk: one that changed
    /// meanwhile stays, with its folder; a folder that moved is no longer one to clean up.
    #[test]
    fn originals_go_once_their_copies_are_safe() {
        let dir = scratch("settle");
        let (src, dest) = (dir.join("src"), dir.join("dest"));
        for d in ["d", "e"] {
            fs::create_dir_all(src.join(d)).unwrap();
            fs::create_dir_all(dest.join(d)).unwrap();
        }
        for f in ["d/f", "d/g", "d/h"] {
            fs::write(src.join(f), "1").unwrap();
            fs::write(dest.join(f), "1").unwrap();
        }
        let spec: Spec = serde_json::from_value(serde_json::json!({ "op": "move", "sources": [src.join("d"), src.join("e")], "dest": &dest })).unwrap();
        let mut e = engine(spec);
        e.made_dirs = vec![dest.join("d"), dest.join("e")];
        // the drive said once, before, that it did not take this one
        e.not_taken.insert(src.join("d/h"), io::Error::from_raw_os_error(libc::EIO));
        for item in ["d/f", "d/g", "d/h", "d", "e"] {
            let meta = fs::symlink_metadata(src.join(item)).unwrap();
            let was = meta.is_file().then(|| (meta.len(), meta.mtime(), meta.mtime_nsec()));
            e.leaving.push(Leaving { src: src.join(item), target: dest.join(item), dir: meta.is_dir(), was });
        }
        fs::write(src.join("d/g"), "edited").unwrap();
        e.settle(&leave);
        assert!(!src.join("d/f").exists() && src.join("d/g").exists() && src.join("d/h").exists() && !src.join("e").exists());
        assert_eq!(e.p.errors, 2);
        assert_eq!(e.made_dirs, [dest.join("d")]);
        assert!(e.leaving.is_empty());
        assert!((LEAVE_AFTER..=LEAVE_AFTER_MAX).contains(&e.leave_after));
        let _ = fs::remove_dir_all(&dir);
    }

    /// An extraction ended hard in the folder made for it: what came out goes, and that
    /// folder; the one of the same name that was there stays.
    #[test]
    fn the_folder_of_a_killed_extraction_goes() {
        let dir = scratch("unpacked");
        fs::create_dir_all(dir.join("photos")).unwrap();
        fs::create_dir_all(dir.join("photos (1)/.rynas-x-999999999/in")).unwrap();
        fs::write(dir.join("photos (1)/.rynas-x-999999999/in/a"), "a").unwrap();
        fs::write(dir.join("photos (1)/.rynas-x-999999999.list"), "a").unwrap();
        let spec: Spec = serde_json::from_value(serde_json::json!({ "op": "cleanup", "cleanup_of": "extract", "into_folder": true, "sources": ["/x/photos.zip"], "dest": &dir })).unwrap();
        engine(spec).cleanup();
        assert!(dir.join("photos").exists() && !dir.join("photos (1)").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn skipped_and_renamed_bytes_are_done_without_moving_data() {
        let dir = scratch("free");
        let (src, dest) = (dir.join("src"), dir.join("dest"));
        fs::create_dir_all(&src).unwrap();
        fs::create_dir_all(&dest).unwrap();
        fs::write(src.join("old"), vec![1u8; 3000]).unwrap();
        fs::write(dest.join("old"), vec![1u8; 3000]).unwrap();
        fs::write(src.join("new"), vec![2u8; 5000]).unwrap();
        let spec: Spec = serde_json::from_value(serde_json::json!({ "op": "copy", "sources": [src.join("old"), src.join("new")], "dest": &dest, "conflict": "skip" })).unwrap();
        let mut e = engine(spec);
        assert!(e.transfer().is_ok());
        // the skipped file is done, not moved; the copied one moved (or was cloned: free too)
        assert_eq!(e.p.bytes_done, 8000);
        assert!(e.p.bytes_free == 3000 || (e.p.method == "clone" && e.p.bytes_free == 8000), "{:?}", e.p);
        // a move inside one filesystem is a rename: all free
        let spec: Spec = serde_json::from_value(serde_json::json!({ "op": "move", "sources": [dest.join("new")], "dest": &src.join("sub"), "conflict": "skip" })).unwrap();
        fs::create_dir_all(src.join("sub")).unwrap();
        let mut e = engine(spec);
        assert!(e.transfer().is_ok());
        assert_eq!(e.p.bytes_done, e.p.bytes_free);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn copies_out_of_a_private_place_stay_private() {
        use std::os::unix::fs::PermissionsExt;
        let dir = scratch("private");
        let backup = dir.join("pc-backups/laptop");
        let src = backup.join("@.20261113T1543/etc");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("shadow"), b"root:secret").unwrap();
        fs::write(src.join("hostname"), b"laptop").unwrap();
        fs::set_permissions(src.join("shadow"), fs::Permissions::from_mode(0o600)).unwrap();
        fs::set_permissions(src.join("hostname"), fs::Permissions::from_mode(0o644)).unwrap();
        fs::set_permissions(&src, fs::Permissions::from_mode(0o750)).unwrap();
        let mode = |p: &Path| fs::metadata(p).unwrap().mode() & 0o777;
        let copy = |dest: &Path, private: bool| {
            fs::create_dir_all(dest).unwrap();
            let roots: Vec<PathBuf> = if private { vec![backup.clone()] } else { Vec::new() };
            let spec: Spec = serde_json::from_value(serde_json::json!({ "op": "copy", "sources": [src], "dest": dest, "private_roots": roots })).unwrap();
            let mut e = engine(spec);
            assert!(e.run().is_ok());
            assert_eq!(e.p.errors, 0);
        };
        let out = dir.join("out");
        copy(&out, true);
        // never more bits than the source: the secret stays the owner's, the folder closed to others
        assert_eq!(mode(&out.join("etc/shadow")) & !0o600, 0);
        assert_eq!(mode(&out.join("etc/hostname")) & !0o644, 0);
        assert_eq!(mode(&out.join("etc")) & !0o750, 0);
        assert_eq!(fs::read(out.join("etc/shadow")).unwrap(), b"root:secret");
        // an ordinary copy takes the destination's usual modes (the umask), as before
        let plain = dir.join("plain");
        copy(&plain, false);
        let umask = {
            // SAFETY: read and put back at once
            let m = unsafe { libc::umask(0o022) };
            unsafe { libc::umask(m) };
            m
        };
        assert_eq!(mode(&plain.join("etc/shadow")), 0o666 & !umask);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn private_modes_follow_the_group_the_owner_and_setgid() {
        use std::os::unix::fs::PermissionsExt;
        let dir = scratch("narrow");
        let mode = |p: &Path| fs::metadata(p).unwrap().mode() & 0o7777;
        let made = |name: &str, m: u32| {
            let p = dir.join(name);
            fs::write(&p, b"x").unwrap();
            fs::set_permissions(&p, fs::Permissions::from_mode(m)).unwrap();
            p
        };
        let gid = |p: &Path| fs::metadata(p).unwrap().gid();
        // same group as the source: its group bits stay
        let p = made("same", 0o664);
        keep_private(&File::open(&p).unwrap(), 0o640, Some(gid(&p)), 0).unwrap();
        assert_eq!(mode(&p), 0o640);
        // another group: its bits are what anybody could do with the source
        let other = |name: &str, source: u32| {
            let p = made(name, 0o664);
            keep_private(&File::open(&p).unwrap(), source, Some(gid(&p).wrapping_add(1)), 0).unwrap();
            mode(&p)
        };
        // /etc/hostname 0644 root:root: readable by the share's users as before
        assert_eq!(other("hostname", 0o644), 0o644);
        // /etc/shadow-like 0640 root:shadow, a 0600 key: the owner's only
        assert_eq!(other("shadow", 0o640), 0o600);
        assert_eq!(other("key", 0o600), 0o600);
        // never more than what would be made (0664 here, the umask's)
        assert_eq!(other("open", 0o777), 0o664);
        // a source nobody may read (0200, read by the administrator's powers): the copy keeps
        // the owner's reading and writing while it is verified, then the source's bits
        let p = made("verified", 0o644);
        keep_private(&File::open(&p).unwrap(), 0o200, Some(gid(&p)), 0o600).unwrap();
        assert_eq!(mode(&p), 0o600);
        assert_eq!(fs::read(&p).unwrap(), b"x");
        keep_private(&File::open(&p).unwrap(), 0o200, Some(gid(&p)), 0).unwrap();
        assert_eq!(mode(&p), 0o200);
        // a folder's setgid (from its parent) stays
        let d = dir.join("sgid");
        fs::create_dir(&d).unwrap();
        fs::set_permissions(&d, fs::Permissions::from_mode(0o2775)).unwrap();
        if mode(&d) & 0o2000 != 0 {
            keep_private(&File::open(&d).unwrap(), 0o750, Some(gid(&d)), 0).unwrap();
            assert_eq!(mode(&d), 0o2750);
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn jobs_never_write_in_a_pc_folder() {
        use std::os::unix::fs::MetadataExt;
        let dir = scratch("guard");
        let src = dir.join("src/photos");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("a.jpg"), b"jpg").unwrap();
        let dest = dir.join("share");
        // dest/photos exists: the copy merges into it; it stands for a mount of a PC's folder
        // (its identity is a guarded one, its path is not)
        fs::create_dir_all(dest.join("photos")).unwrap();
        let m = fs::metadata(dest.join("photos")).unwrap();
        let pc = confine::PcRoot { path: PathBuf::from("/elsewhere/laptop"), dev: m.dev(), ino: m.ino() };
        let copy = |dest: &Path, op: &str| {
            confine::set_guard(Some(vec![pc.clone()]));
            let spec: Spec = serde_json::from_value(serde_json::json!({ "op": op, "sources": [src], "dest": dest })).unwrap();
            let mut e = engine(spec);
            let _ = e.run();
            confine::set_guard(None);
            e
        };
        let e = copy(&dest, "copy");
        assert!(e.p.errors > 0, "the merge into the guarded folder is refused");
        assert!(!dest.join("photos/a.jpg").exists());
        // a destination that is a link to it: the whole job is refused
        std::os::unix::fs::symlink(dest.join("photos"), dir.join("lnk")).unwrap();
        let e = copy(&dir.join("lnk"), "copy");
        assert_eq!(e.fatal.as_ref().map(|f| f.0), Some(c::READ_ONLY));
        // a deletion of it, or of the folder that holds it
        let spec: Spec = serde_json::from_value(serde_json::json!({ "op": "delete", "sources": [dest] })).unwrap();
        confine::set_guard(Some(vec![confine::PcRoot::of(&dest.join("photos")).unwrap()]));
        let mut e = engine(spec);
        let _ = e.run();
        confine::set_guard(None);
        assert!(dest.join("photos").is_dir() && e.p.errors > 0);
        // nor moved away by a rename (the fast move inside one volume), itself or its holder
        let other = dir.join("other");
        fs::create_dir_all(&other).unwrap();
        for src in [dest.join("photos"), dest.clone()] {
            let spec: Spec = serde_json::from_value(serde_json::json!({ "op": "move", "sources": [src], "dest": other })).unwrap();
            confine::set_guard(Some(vec![confine::PcRoot::of(&dest.join("photos")).unwrap()]));
            let mut e = engine(spec);
            let _ = e.run();
            confine::set_guard(None);
            assert!(e.p.errors > 0, "{}", src.display());
            assert!(dest.join("photos").is_dir() && fs::read_dir(&other).unwrap().next().is_none());
        }
        // elsewhere, the copy is a copy
        let e = copy(&other, "copy");
        assert_eq!(e.p.errors, 0);
        assert!(other.join("photos/a.jpg").is_file());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn finds_the_recycle_bin() {
        let dir = scratch("bin");
        let share = dir.join("share");
        fs::create_dir_all(share.join("docs")).unwrap();
        fs::create_dir_all(share.join(crate::shares::RECYCLE)).unwrap();
        fs::create_dir_all(dir.join("elsewhere")).unwrap();
        fs::create_dir_all(share.join("docs/@eaDir")).unwrap();
        for f in ["docs/a.txt", "docs/@eaDir/x", "#recycle/old.txt"] {
            fs::write(share.join(f), "").unwrap();
        }
        fs::write(dir.join("elsewhere/b.txt"), "").unwrap();
        // a folder of the share that is a symlink out of it
        std::os::unix::fs::symlink(dir.join("elsewhere"), share.join("link")).unwrap();
        let root = RecycleRoot { name: "share".into(), path: share.clone() };
        let roots = [root.clone()];
        assert_eq!(recycle_target(&roots, &share.join("docs/a.txt")), Bin::Recycle(root.clone(), PathBuf::from("docs/a.txt")));
        // already in the bin: for good
        assert_eq!(recycle_target(&roots, &share.join("#recycle/old.txt")), Bin::Permanent);
        assert_eq!(recycle_target(&roots, &share.join("docs/@eaDir/x")), Bin::Permanent);
        // through the symlink: the share's bin, by the path as given (same file system here)
        assert_eq!(recycle_target(&roots, &share.join("link/b.txt")), Bin::Recycle(root.clone(), PathBuf::from("link/b.txt")));
        // under no share at all
        assert_eq!(recycle_target(&roots, &dir.join("elsewhere/b.txt")), Bin::Missing);
        assert_eq!(recycle_target(&roots, &share), Bin::Missing);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn recycle_asked_but_no_bin_deletes_nothing() {
        let dir = scratch("nobin");
        let share = dir.join("share");
        fs::create_dir_all(&share).unwrap();
        let outside = dir.join("outside");
        fs::create_dir_all(outside.join("sub")).unwrap();
        fs::write(outside.join("sub/f.txt"), "keep me").unwrap();
        let mut e = engine(delete_spec(vec![outside.clone()], vec![RecycleRoot { name: "share".into(), path: share }]));
        assert!(e.delete().is_ok());
        assert_eq!(e.p.errors, 1);
        assert_eq!(fs::read_to_string(outside.join("sub/f.txt")).unwrap(), "keep me");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn deletes_for_good_when_asked() {
        let dir = scratch("perm");
        let victim = dir.join("victim");
        fs::create_dir_all(victim.join("a/b")).unwrap();
        fs::write(victim.join("a/b/f.txt"), "x").unwrap();
        fs::write(victim.join("g.txt"), "y").unwrap();
        let mut e = engine(delete_spec(vec![victim.clone()], Vec::new()));
        assert!(e.delete().is_ok());
        assert_eq!(e.p.errors, 0);
        assert!(fs::symlink_metadata(&victim).is_err());
        // victim, a, a/b, a/b/f.txt, g.txt
        assert_eq!((e.p.files_done, e.p.files_total), (5, 5));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn recycles_with_the_samba_layout() {
        let dir = scratch("samba-bin");
        let share = dir.join("share");
        fs::create_dir_all(share.join("docs/sub")).unwrap();
        fs::write(share.join("docs/sub/a.txt"), "1").unwrap();
        let root = RecycleRoot { name: "share".into(), path: share.clone() };
        let mut e = engine(delete_spec(vec![share.join("docs/sub/a.txt")], vec![root.clone()]));
        assert!(e.delete().is_ok());
        assert_eq!(e.p.errors, 0);
        assert_eq!(fs::read_to_string(share.join("#recycle/docs/sub/a.txt")).unwrap(), "1");
        // the same name again: "Copy #1 of", then "Copy #2 of", as vfs_recycle versions
        for n in ["2", "3"] {
            fs::write(share.join("docs/sub/a.txt"), n).unwrap();
            let mut e = engine(delete_spec(vec![share.join("docs/sub/a.txt")], vec![root.clone()]));
            assert!(e.delete().is_ok());
        }
        assert_eq!(fs::read_to_string(share.join("#recycle/docs/sub/Copy #1 of a.txt")).unwrap(), "2");
        assert_eq!(fs::read_to_string(share.join("#recycle/docs/sub/Copy #2 of a.txt")).unwrap(), "3");
        // a whole folder, kept as a tree
        fs::write(share.join("docs/sub/b.txt"), "b").unwrap();
        let mut e = engine(delete_spec(vec![share.join("docs")], vec![root]));
        assert!(e.delete().is_ok());
        assert!(!share.join("docs").exists());
        let binned = share.join("#recycle/Copy #1 of docs");
        assert_eq!(fs::read_to_string(binned.join("sub/b.txt")).unwrap(), "b");
        // it says when it was deleted, for the cleanup (where the test folder has attributes)
        let mark = |p: &Path| {
            let (p, mut b) = (CString::new(p.as_os_str().as_bytes()).unwrap(), [0u8; 32]);
            // SAFETY: valid C strings and a buffer of the length given
            let n = unsafe { libc::lgetxattr(p.as_ptr(), c"user.rynas.deleted".as_ptr(), b.as_mut_ptr().cast(), b.len()) };
            usize::try_from(n).map(|n| String::from_utf8_lossy(&b[..n]).into_owned()).map_err(|_| io::Error::last_os_error())
        };
        match mark(&binned) {
            Ok(at) => {
                let ctime = fs::metadata(&binned).unwrap().ctime();
                assert!((ctime - 60..=ctime).contains(&at.parse::<i64>().unwrap()), "{at}, ctime {ctime}");
                // a folder made for the items that went there on their own does not
                assert!(mark(&share.join("#recycle/docs")).is_err());
            }
            Err(e) => assert_eq!(e.raw_os_error(), Some(libc::EOPNOTSUPP), "{e}"),
        }
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn walks_whole_trees() {
        let dir = scratch("walk");
        fs::create_dir_all(dir.join("t/a")).unwrap();
        fs::write(dir.join("t/a/f"), "1234").unwrap();
        fs::write(dir.join("t/g"), "12").unwrap();
        std::os::unix::fs::symlink("/", dir.join("t/root")).unwrap();
        assert_eq!(Engine::walk_counts(&dir.join("t")), (3, 6));
        let mut seen = 0;
        let stopped = walk(&[dir.join("t")], |_, _| {
            seen += 1;
            if seen == 2 { Err("stop") } else { Ok(()) }
        });
        assert_eq!((stopped, seen), (Err("stop"), 2));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn knows_leftovers() {
        let dir = scratch("left");
        let kind = |name: &str| {
            let p = dir.join(name);
            fs::write(&p, "").unwrap();
            fs::symlink_metadata(&p).unwrap().file_type()
        };
        let now = std::time::SystemTime::now();
        let later = now + Duration::from_secs(25 * 3600);
        let fresh = || fs::metadata(&dir).ok();
        let file = kind("f");
        assert!(leftover(OsStr::new(".a.txt.rynas-part"), &file, fresh, now));
        assert!(leftover(OsStr::new(".rynas-x-123"), &file, fresh, now));
        assert!(!leftover(OsStr::new("a.rynas-part"), &file, fresh, now));
        assert!(!leftover(OsStr::new(".rynas-part"), &file, fresh, now));
        assert!(!leftover(OsStr::new("notes.txt"), &file, fresh, now));
        // uploads: only once abandoned for a day
        assert!(leftover(OsStr::new(".a.txt.k3j4h5g6.rynas-upload"), &file, fresh, later));
        assert!(!leftover(OsStr::new(".a.txt.k3j4h5g6.rynas-upload"), &file, fresh, now));
        let folder = fs::metadata(&dir).unwrap().file_type();
        assert!(!leftover(OsStr::new(".a.txt.k3j4h5g6.rynas-upload"), &folder, fresh, later));
        // what SynoFile left on a volume that comes from a NAS that ran it
        assert!(leftover(OsStr::new(".a.txt.synofile-part"), &file, fresh, now));
        assert!(leftover(OsStr::new(".synofile-x-9"), &file, fresh, now));
        assert!(leftover(OsStr::new(".a.k3.synofile-upload"), &file, fresh, later));
        assert!(!leftover(OsStr::new(".a.k3.synofile-upload"), &file, fresh, now));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn passwords_stay_off_the_command_line() {
        let args = |c: &std::process::Command| c.get_args().map(|a| a.to_string_lossy().into_owned()).collect::<Vec<_>>();
        let (archive, into, list) = (Path::new("/v/a b.rar"), Path::new("/v/.rynas-x-1"), Path::new("/v/.rynas-x-1.list"));
        let unrar = tool_command(Tool::Unrar, archive, into, Some(list), false);
        assert_eq!(unrar.get_program(), "unrar");
        assert_eq!(args(&unrar), ["x", "-o+", "-y", "-n@/v/.rynas-x-1.list", "--", "/v/a b.rar", "/v/.rynas-x-1/"]);
        // no password: fail at once instead of asking
        assert!(args(&tool_command(Tool::Unrar, archive, into, None, true)).contains(&"-p-".to_string()));
        let seven = tool_command(Tool::SevenZip, Path::new("/v/a.zip"), into, None, false);
        assert!(args(&seven).iter().all(|a| !a.starts_with("-p")));
        assert!(args(&tool_command(Tool::SevenZip, Path::new("/v/a.zip"), into, None, true)).contains(&"-p".to_string()));
        let tar = tool_command(Tool::Tar(Some("-z")), Path::new("/v/a.tgz"), into, None, true);
        assert_eq!(args(&tar), ["-x", "-v", "--no-same-owner", "--no-same-permissions", "-z", "-f", "-", "-C", "/v/.rynas-x-1"]);
        assert_eq!(Tool::of(crate::archive::format("x.RAR")), Tool::Unrar);
        assert_eq!(Tool::of(crate::archive::format("x.tar.xz")), Tool::Tar(Some("-J")));
        assert_eq!(Tool::of(None), Tool::SevenZip);
    }

    #[test]
    fn follows_the_tools_output() {
        let mut out = ToolOutput::default();
        // unrar, as split on \r and backspaces; its questions are not files
        for line in ["Extracting from /v/a.rar", "Extracting  /v/x/a.txt                 6%", "OK", "b.txt - use current password ?", "Extracting  /v/x/b.txt      21%", "All OK"] {
            out.take(line, Tool::Unrar);
        }
        assert_eq!((out.files, out.last.as_str(), out.percent, out.password), (2, "/v/x/b.txt", 21, false));
        out.take("The specified password is incorrect.", Tool::Unrar);
        assert!(out.password);
        let mut out = ToolOutput::default();
        for line in [" 45% 12 - dir/file.txt", "- other.txt"] {
            out.take(line, Tool::SevenZip);
        }
        assert_eq!((out.files, out.last.as_str(), out.percent), (2, "other.txt", 45));
        let mut out = ToolOutput::default();
        for line in ["dir/", "dir/f"] {
            out.take(line, Tool::Tar(None));
        }
        assert_eq!(out.files, 1);
        for n in 0..20 {
            out.take(&format!("line {n}"), Tool::Tar(None));
        }
        assert_eq!(out.tail.len(), 12);
    }

    #[test]
    fn finds_mounts() {
        let mounts = "/dev/a / ext4 rw 0 0\n/dev/b /volume1 btrfs rw 0 0\n/dev/c /volume1/x/#snapshot btrfs ro 0 0\n";
        assert_eq!(mount_of(mounts, Path::new("/volume1/Documenti")).unwrap().0, PathBuf::from("/volume1"));
        assert_eq!(mount_of(mounts, Path::new("/volume10")).unwrap().0, PathBuf::from("/"));
    }

    #[test]
    fn archive_names() {
        assert_eq!(archive_name(Some("Foto"), true), "Foto.tar.zst");
        assert_eq!(archive_name(Some("Foto.TZST"), true), "Foto.TZST");
        assert_eq!(archive_name(Some("Foto.tar.zstd"), true), "Foto.tar.zstd");
        assert_eq!(archive_name(Some("Foto.zip"), true), "Foto.zip.tar.zst");
        assert_eq!(archive_name(Some("Foto"), false), "Foto.zip");
        assert_eq!(archive_name(None, false), "Archive.zip");
        assert_eq!(archive_name(None, true), "Archive.tar.zst");
        for (name, stem) in [("a.tar.zst", "a"), ("a.tar.zstd", "a"), ("a.tzst", "a"), ("a.TZSTD", "a"), ("a.zst", "a")] {
            assert_eq!(archive_stem(name), stem, "{name}");
        }
        assert_eq!((zstd_level("fast"), zstd_level("normal"), zstd_level("best"), zstd_level("store")), (1, 3, 9, 3));
        assert!((1..=4).contains(&zstd_workers()));
    }

    #[test]
    fn exact_length_whatever_the_file_does() {
        let mut seen = 0;
        let mut out = Vec::new();
        let mut short = Exact { inner: &b"abc"[..], left: 5, short: false, progress: |n| { seen += n; Ok(()) } };
        io::copy(&mut short, &mut out).unwrap();
        assert!(short.short);
        assert_eq!(out, b"abc\0\0");
        assert_eq!(seen, 5);
        let mut long = Exact { inner: &b"abcdef"[..], left: 4, short: false, progress: |_| Ok(()) };
        out.clear();
        io::copy(&mut long, &mut out).unwrap();
        assert!(!long.short);
        assert_eq!(out, b"abcd");
    }

    fn compress_spec(sources: Vec<PathBuf>, dest: &Path, name: &str) -> Spec {
        serde_json::from_value(serde_json::json!({ "op": "compress", "sources": sources, "dest": dest, "name": name, "format": "tar.zst", "level": "fast" })).unwrap()
    }

    fn leftovers(dir: &Path) -> Vec<String> {
        fs::read_dir(dir).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).filter(|n| n.contains(PART_TAG)).collect()
    }

    #[test]
    fn tar_zstd_round_trip() {
        use std::os::unix::fs::PermissionsExt;
        if crate::archive::missing(crate::archive::Format::Tar(Some("--zstd"))).is_some() {
            eprintln!("GNU tar or zstd missing: round trip skipped");
            return;
        }
        let dir = scratch("tzst");
        let src = dir.join("Progetto");
        let long_dir = "cartella con un nome davvero molto lungo per superare i cento caratteri di ustar";
        let long_file = format!("{}.txt", "è".repeat(60));
        fs::create_dir_all(src.join("vuota")).unwrap();
        fs::create_dir_all(src.join(long_dir)).unwrap();
        fs::create_dir_all(dir.join("fuori")).unwrap();
        fs::write(dir.join("fuori/segreto.txt"), "not to be archived").unwrap();
        fs::write(src.join("a.txt"), "ciao zstd\n".repeat(1000)).unwrap();
        fs::set_permissions(src.join("a.txt"), fs::Permissions::from_mode(0o640)).unwrap();
        let when = std::time::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        File::options().write(true).open(src.join("a.txt")).unwrap().set_modified(when).unwrap();
        fs::write(src.join(long_dir).join(&long_file), "lungo").unwrap();
        std::os::unix::fs::symlink("../fuori/segreto.txt", src.join("fuori")).unwrap();
        std::os::unix::fs::symlink("a.txt", src.join("collegamento")).unwrap();

        let mut e = engine(compress_spec(vec![src.clone()], &dir, "Progetto"));
        assert!(e.compress().is_ok());
        assert!(e.fatal.is_none(), "{:?}", e.fatal);
        assert_eq!(e.p.errors, 0);
        let archive = dir.join("Progetto.tar.zst");
        assert!(archive.is_file());
        assert!(leftovers(&dir).is_empty());

        // listed as GNU tar reads it
        let members = crate::archive::members(&archive).unwrap();
        let find = |p: &str| members.iter().find(|m| m.path == p).unwrap_or_else(|| panic!("{p} not in {members:?}"));
        assert!(find("Progetto/vuota").dir);
        assert!(find("Progetto/fuori").link);
        assert!(find("Progetto/collegamento").link);
        let a = find("Progetto/a.txt");
        assert_eq!((a.size, a.mode, a.mtime), (10_000, 0o640, 1_700_000_000));
        assert_eq!(find(&format!("Progetto/{long_dir}/{long_file}")).size, 5);
        assert!(!members.iter().any(|m| m.path.contains("segreto")));

        // and extracted by the job
        let out = dir.join("estratti");
        fs::create_dir_all(&out).unwrap();
        let spec: Spec = serde_json::from_value(serde_json::json!({ "op": "extract", "sources": [archive], "dest": out })).unwrap();
        let mut x = engine(spec);
        assert!(x.extract().is_ok());
        assert!(x.fatal.is_none(), "{:?}", x.fatal);
        let back = out.join("Progetto");
        assert_eq!(fs::read_to_string(back.join("a.txt")).unwrap(), "ciao zstd\n".repeat(1000));
        let meta = fs::metadata(back.join("a.txt")).unwrap();
        assert_eq!((meta.mode() & 0o777, meta.mtime()), (0o640, 1_700_000_000));
        assert_eq!(fs::read_to_string(back.join(long_dir).join(&long_file)).unwrap(), "lungo");
        assert!(back.join("vuota").is_dir());
        assert_eq!(fs::read_link(back.join("fuori")).unwrap(), PathBuf::from("../fuori/segreto.txt"));
        assert_eq!(fs::read_link(back.join("collegamento")).unwrap(), PathBuf::from("a.txt"));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn tar_zstd_cancel_leaves_nothing() {
        let dir = scratch("tzst-cancel");
        let src = dir.join("dati");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("grande.bin"), vec![7u8; 4 << 20]).unwrap();
        // left by one that was killed: in nobody's way
        fs::write(dir.join(".dati.tar.zst.rynas-part"), "x").unwrap();
        // slow enough (1 KB/s) to be cancelled while the file is being written
        let mut e = engine(compress_spec(vec![src], &dir, "dati"));
        e.shared.state.lock().unwrap().limit = 1024;
        let shared = Arc::clone(&e.shared);
        let canceller = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(400));
            shared.state.lock().unwrap().cancel = true;
            shared.wake.notify_all();
        });
        assert!(e.compress().is_err());
        canceller.join().unwrap();
        assert!(e.p.bytes_done > 0 && e.p.bytes_done < 4 << 20, "cancelled mid-file: {}", e.p.bytes_done);
        assert!(leftovers(&dir).is_empty(), "{:?}", leftovers(&dir));
        assert!(!dir.join("dati.tar.zst").exists());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_file_that_changes_size_during_the_copy_is_not_copied() {
        let dir = scratch("resized");
        let src = dir.join("log.txt");
        fs::write(&src, vec![b'x'; 100]).unwrap();
        let part = dir.join(".log.txt.rynas-part");
        for verify in [false, true] {
            // the size seen when the copy started: 200 (it shrank since), 50 (it grew since), 100 (as it is)
            for size in [200u64, 50, 100] {
                let spec: Spec = serde_json::from_value(serde_json::json!({ "op": "copy", "sources": [src], "dest": dir, "verify": verify })).unwrap();
                let mut e = engine(spec);
                // stream the bytes even where the test folder can clone them
                e.clone_works = Some(false);
                let input = File::open(&src).unwrap();
                let output = File::create(&part).unwrap();
                let result = e.fill(&input, &output, size, &part);
                if size == 100 {
                    assert!(result.is_ok(), "verify {verify}: {result:?}");
                    assert_eq!(fs::read(&part).unwrap().len(), 100);
                } else {
                    let err = result.unwrap_err();
                    assert_eq!(crate::fsops::io_code(&err), c::CONFLICT, "verify {verify}, size {size}: {err}");
                }
                fs::remove_file(&part).unwrap();
            }
        }
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn holes_stay_holes() {
        use std::os::unix::fs::FileExt;
        const MIB: u64 = 1 << 20;
        let dir = scratch("holes");
        let (src, part) = (dir.join("disk.img"), dir.join(".disk.img.rynas-part"));
        // data between holes, then a hole to the end; and data to the end
        for (tag, at, size) in [("hole last", [9 * MIB, 30 * MIB], 40 * MIB), ("data last", [0, 20 * MIB], 20 * MIB + 3)] {
            let made = File::create(&src).unwrap();
            made.write_all_at(&[7u8; 5000], at[0]).unwrap();
            made.write_all_at(&[8u8; 3], at[1]).unwrap();
            made.set_len(size).unwrap();
            made.sync_all().unwrap();
            if !has_holes(&made.metadata().unwrap()) {
                break; // a test folder without holes
            }
            let whole = fs::read(&src).unwrap();
            for verify in [false, true] {
                let spec: Spec = serde_json::from_value(serde_json::json!({ "op": "copy", "sources": [src], "dest": dir, "verify": verify })).unwrap();
                let mut e = engine(spec);
                e.clone_works = Some(false);
                let output = File::create(&part).unwrap();
                e.fill(&File::open(&src).unwrap(), &output, size, &part).unwrap();
                assert!(fs::read(&part).unwrap() == whole, "{tag}, verify {verify}: other contents");
                assert_eq!(e.p.bytes_done, size, "{tag}, verify {verify}");
                output.sync_all().unwrap();
                assert!(output.metadata().unwrap().blocks() * 512 < 2 * MIB, "{tag}, verify {verify}: written in full");
                fs::remove_file(&part).unwrap();
            }
        }
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn items_of_several_folders_are_archived_and_named_by_their_own_names() {
        let dir = scratch("flat");
        fs::create_dir_all(dir.join("a")).unwrap();
        fs::create_dir_all(dir.join("b/c")).unwrap();
        fs::write(dir.join("a/x.txt"), "x").unwrap();
        fs::write(dir.join("b/c/y.txt"), "y").unwrap();
        // a flat view or search selection: items of two folders
        let sources = vec![dir.join("a/x.txt"), dir.join("b/c")];
        let real = dir.to_string_lossy().into_owned();

        let e = engine(compress_spec(sources.clone(), &dir, "flat"));
        assert_eq!(e.display(&dir.join("b/c/y.txt")), "c/y.txt");
        assert_eq!(e.display(&dir.join("a/x.txt")), "x.txt");

        let spec: Spec = serde_json::from_value(serde_json::json!({ "op": "compress", "sources": sources, "dest": dir, "name": "flat", "format": "zip", "level": "store" })).unwrap();
        let mut e = engine(spec);
        assert!(e.compress().is_ok());
        assert!(e.fatal.is_none(), "{:?}", e.fatal);
        let zip = fs::read(dir.join("flat.zip")).unwrap();
        let has = |name: &str| zip.windows(name.len()).any(|w| w == name.as_bytes());
        assert!(has("x.txt") && has("c/y.txt"));
        assert!(!has(&real), "a real path in the zip");
        assert!(!has("a/x.txt"));

        if crate::archive::missing(crate::archive::Format::Tar(Some("--zstd"))).is_none() {
            let mut e = engine(compress_spec(vec![dir.join("a/x.txt"), dir.join("b/c")], &dir, "flat"));
            assert!(e.compress().is_ok());
            assert!(e.fatal.is_none(), "{:?}", e.fatal);
            let mut names: Vec<String> = crate::archive::members(&dir.join("flat.tar.zst")).unwrap().into_iter().map(|m| m.path).collect();
            names.sort();
            assert_eq!(names, ["c", "c/y.txt", "x.txt"]);
        }
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn human_sizes() {
        assert_eq!(human(512), "512 B");
        assert_eq!(human(1536), "1.50 KiB");
        assert_eq!(human(5 * 1024 * 1024 * 1024), "5.00 GiB");
    }
}
