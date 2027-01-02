//! The transfer jobs, kept by rynasd: it runs their workers (already the user who asked),
//! follows their progress and remembers how each one went, so a transfer goes on when the
//! browser closes and its dialog, opened again, shows the whole history (speed series,
//! current file, conflicts waiting for an answer, pause, live speed limit).
//!
//! Each running job is also a rynas task (UPID, task panel, `task.*` events, cancel)
//! through [`Hooks`]: rynasd implements them over `rynas-tasks`.
//!
//! Synchronous on purpose (threads and a mutex, as SynoFile's daemon): rynasd calls it from
//! blocking threads; the workers' pipes are read by one thread per running job.

use std::collections::VecDeque;
use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{ChildStdin, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rynas_api_types::error_codes;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::filelist::{FileList, MAX_KEPT};
use super::protocol::{Command, ConflictInfo, Event, Landed, Op, Policy, Progress, Spec, Status};
use super::queue::Needs;
use crate::identity::User;
use crate::wire::ApiError;

/// Jobs moving data at once, whatever disks they use ([`super::queue`] keeps those of one
/// disk apart).
const MAX_PARALLEL: usize = 8;
const SAMPLE_EVERY: Duration = Duration::from_millis(250);
/// Speed series cap per job (M1): past it the older samples are thinned ([`thin_samples`]).
const MAX_SAMPLES: usize = 2400;
/// Error list cap per job (M1).
const MAX_ERRORS: usize = 500;
/// Renamed sources kept for the undo.
const MAX_LANDED: usize = 2000;
const KEEP_FINISHED: Duration = Duration::from_secs(24 * 3600);
/// Jobs kept in memory, all users (M1): the oldest finished go first.
const MAX_JOBS: usize = 200;

/// What the interface shows about the job, besides the progress.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Info {
    pub sources: Vec<String>,
    pub dest: Option<String>,
    #[serde(default)]
    pub permanent: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum State {
    Queued,
    Running,
    Paused,
    Conflict,
    Done,
    Failed,
    Cancelled,
}

impl State {
    pub fn finished(self) -> bool {
        matches!(self, State::Done | State::Failed | State::Cancelled)
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct ErrorItem {
    pub path: String,
    pub msg: String,
    /// an `error_codes` constant, for the interface to translate
    pub code: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct JobView {
    pub id: u64,
    pub op: Op,
    pub info: Info,
    pub state: State,
    pub created: u64,
    pub started: Option<u64>,
    pub finished: Option<u64>,
    /// time spent running, pauses and waits for an answer left out
    pub active_ms: u64,
    pub progress: Progress,
    pub conflict: Option<ConflictInfo>,
    pub errors: Vec<ErrorItem>,
    /// English
    pub msg: String,
    /// why it ended, for the interface to translate: "" (done), `cancelled`,
    /// `interrupted`, `password_required`, or an `error_codes` constant
    pub code: String,
    /// the item `code` is about, apart from the English `msg`: the folder copied into itself
    /// (`into_itself`), the destination folder the user may not write to
    /// (`permission_denied`); empty otherwise
    #[serde(skip_serializing_if = "String::is_empty")]
    pub path: String,
    pub verify: bool,
    pub limit: u64,
    pub policy: Policy,
    /// [ms since start, bytes done, files done, bytes verified, bytes done without moving
    /// data] (the interface reads a 4-element sample of an older NAS with 0 for the last)
    pub samples: Vec<[u64; 5]>,
    /// stopped by a restart of rynasd, or its worker ended without a word: it can be run
    /// again
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub interrupted: bool,
    /// its temporary files are being removed: Retry waits for it
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub cleaning: bool,
    /// the rynas task (UPID) while and after it runs
    #[serde(skip_serializing_if = "Option::is_none")]
    pub task_id: Option<String>,
    /// running, and no progress for this many seconds (from [`STALL_AFTER`] on): the
    /// worker waits on a server, a disk, a lock
    #[serde(skip_serializing_if = "is_zero")]
    pub stalled_s: u64,
    /// cancel asked, the worker not stopped yet (it is made to within seconds)
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub cancelling: bool,
    /// queued: its place among the user's queued jobs
    #[serde(skip_serializing_if = "Option::is_none")]
    pub place: Option<usize>,
    /// queued: the user's job it waits for; 0 for someone else's, or for too many at once
    #[serde(skip_serializing_if = "Option::is_none")]
    pub waits_for: Option<u64>,
    /// files in its list (`jobs/files`)
    #[serde(skip_serializing_if = "is_none")]
    pub listed: usize,
    /// ended: the items that failed and can be tried again on their own
    #[serde(skip_serializing_if = "is_none")]
    pub failed: usize,
    /// the sources that got another name
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub landed: Vec<Landed>,
    /// permissions: the items that can be given back what they were
    #[serde(skip_serializing_if = "is_none")]
    pub kept: usize,
}

fn is_none(n: &usize) -> bool {
    *n == 0
}

fn is_zero(n: &u64) -> bool {
    *n == 0
}

/// Running without progress this long shows as stalled ([`JobView::stalled_s`]).
pub const STALL_AFTER: Duration = Duration::from_secs(5);
/// How long a worker may take to honour a cancel before it is sent SIGTERM, and then
/// SIGKILL as long again: a call blocked on a server cannot keep a cancelled job running.
pub const CANCEL_GRACE: Duration = if cfg!(test) { Duration::from_millis(300) } else { Duration::from_secs(5) };

/// The worker process of a running job, as rynasd watches it.
#[derive(Default)]
struct Proc {
    /// pidfd of the worker: signals reach it and never a process that reused its pid
    pidfd: Option<std::os::fd::OwnedFd>,
    /// when the user cancelled it
    cancel_at: Option<Instant>,
    /// when its progress last moved, and what it was
    moved_at: Option<Instant>,
    seen: [u64; 5],
    /// where it reads and writes, as they were when it started
    places: Places,
}

/// The local folders of a job when its worker started, with the device each was on: a
/// worker that ends without a word is explained by them (a USB disk unplugged, a network
/// share gone: the folder is missing, or what stands at its path is another filesystem).
#[derive(Default)]
struct Places {
    dest: Option<(PathBuf, u64)>,
    /// the folders the sources are in
    sources: Vec<(PathBuf, u64)>,
}

impl Places {
    fn of(spec: &Spec) -> Places {
        let local = |p: &Path| !p.to_str().is_some_and(|s| crate::conns::split(s).is_some());
        let dev = |p: &Path| std::fs::metadata(p).ok().map(|m| std::os::unix::fs::MetadataExt::dev(&m));
        let dest = spec.dest.as_deref().filter(|d| local(d)).and_then(|d| Some((d.to_path_buf(), dev(d)?)));
        let mut sources: Vec<(PathBuf, u64)> = Vec::new();
        for s in spec.sources.iter().filter(|s| local(s)) {
            let Some(parent) = s.parent() else { continue };
            if !sources.iter().any(|(p, _)| p == parent)
                && let Some(d) = dev(parent)
            {
                sources.push((parent.to_path_buf(), d));
            }
        }
        Places { dest, sources }
    }

    /// Whether a folder is no longer what it was: missing, or another device at its path.
    fn gone((path, dev): &(PathBuf, u64)) -> bool {
        std::fs::metadata(path).map(|m| std::os::unix::fs::MetadataExt::dev(&m) != *dev).unwrap_or(true)
    }

    fn dest_gone(&self) -> bool {
        self.dest.as_ref().is_some_and(Places::gone)
    }

    fn sources_gone(&self) -> bool {
        !self.sources.is_empty() && self.sources.iter().all(Places::gone)
    }
}

impl Proc {
    /// Notes the progress, and when it last moved.
    fn moved(&mut self, p: &Progress) {
        let now = [p.bytes_done, p.files_done, p.verify_bytes, p.files_total, p.dirs];
        if now != self.seen || self.moved_at.is_none() {
            self.seen = now;
            self.moved_at = Some(Instant::now());
        }
    }

    fn signal(&self, sig: i32) {
        let Some(fd) = &self.pidfd else { return };
        // SAFETY: pidfd_send_signal(2) on a pidfd this struct owns; no siginfo, no flags
        unsafe { libc::syscall(libc::SYS_pidfd_send_signal, std::os::fd::AsRawFd::as_raw_fd(fd), sig, std::ptr::null::<libc::siginfo_t>(), 0) };
    }
}

/// A pidfd for a child not reaped yet (so its pid is still its own).
fn pidfd_of(child: &std::process::Child) -> Option<std::os::fd::OwnedFd> {
    // SAFETY: pidfd_open(2) of our own child; a valid descriptor is ours to own
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, child.id() as libc::pid_t, 0) };
    (fd >= 0).then(|| unsafe { std::os::fd::FromRawFd::from_raw_fd(fd as i32) })
}

/// Job message codes that are not `error_codes`.
pub const CODE_CANCELLED: &str = "cancelled";
pub const CODE_INTERRUPTED: &str = "interrupted";
/// A worker that ended without a word, its destination gone (a disk unplugged, a network
/// share lost): Retry once it is back.
pub const CODE_DEST_GONE: &str = "destination_gone";
/// The same, all its sources' folders gone.
pub const CODE_SOURCE_GONE: &str = "source_gone";
/// A worker that ended without a word, for no reason the places tell.
pub const CODE_STOPPED: &str = "stopped";

/// The rynas task behind a running job.
pub trait JobTask: Send {
    /// The task's id (UPID).
    fn id(&self) -> String;
    fn progress(&self, pct: u8);
    fn log(&self, line: &str);
    /// The job ended: `Ok(())`, cancelled, or failed with a message.
    fn finished(self: Box<Self>, state: State, msg: &str);
}

/// How jobs become rynas tasks; `cancel` of a task comes back as [`Manager::cancel_task`].
pub trait Hooks: Send + Sync {
    /// A job starts running for `owner`: `kind` is `files.copy`, `files.move`… `None` when
    /// no task could be made (the job runs anyway).
    fn job_started(&self, kind: &str, owner: &str) -> Option<Box<dyn JobTask>>;
    /// The PCs' backup folders as they are now, for an administrator's job about to start
    /// (`Spec::pc_roots`): asked at every start, so a retried or journaled job is guarded
    /// with today's folders.
    fn pc_roots(&self) -> Vec<crate::confine::PcRoot> {
        Vec::new()
    }
    /// A job that ran longer than [`super::notice::NOTIFY_AFTER`] ended as done, failed, or
    /// canceled with errors: its notification (`files.job_*`, [`super::notice`]). Called with
    /// the job table locked: hand the event on, never wait.
    fn job_finished(&self, _event: rynas_api_types::notify::NewEvent) {}
}

/// No tasks (tests).
pub struct NoHooks;
impl Hooks for NoHooks {
    fn job_started(&self, _: &str, _: &str) -> Option<Box<dyn JobTask>> {
        None
    }
}

struct Job {
    view: JobView,
    owner: String,
    user: User,
    admin: bool,
    spec: Spec,
    stdin: Option<ChildStdin>,
    run_since: Option<Instant>,
    active: Duration,
    last_sample: Option<Instant>,
    start_instant: Option<Instant>,
    finished_at: Option<Instant>,
    force: bool,
    /// back from the journal, its temporary files still being removed: it
    /// cannot run again yet, and its journal entry stays until done
    cleaning: bool,
    task: Option<Box<dyn JobTask>>,
    last_pct: Option<u8>,
    proc: Proc,
    /// Set when the job starts: its end is told through [`Hooks::job_finished`].
    hooks: Option<Arc<dyn Hooks>>,
    needs: Needs,
    /// queued: the job it waits for and its owner, as [`Manager::schedule`] last found; none
    /// for the limit on jobs at once
    blocked: Option<(u64, String)>,
    files: FileList,
    /// permissions: the items changed, as they were
    was: Vec<crate::perms::Was>,
    /// …too many to remember
    was_over: bool,
}

impl Job {
    fn set_state(&mut self, state: State, journal: &Path) {
        let running = |s: State| s == State::Running;
        // a sample where a pause or a question starts and where it ends: the chart finds the
        // pause as a gap with nothing moved across it
        let halted = |s: State| matches!(s, State::Paused | State::Conflict);
        if (running(self.view.state) && halted(state)) || (halted(self.view.state) && running(state)) {
            self.sample(true);
        }
        if running(self.view.state) && !running(state) {
            if let Some(since) = self.run_since.take() {
                self.active += since.elapsed();
            }
        } else if !running(self.view.state) && running(state) {
            self.run_since = Some(Instant::now());
        }
        self.view.state = state;
        if state.finished() {
            self.view.cancelling = false;
            self.finished_at = Some(Instant::now());
            self.view.finished = Some(now_ms());
            self.stdin = None;
            if !self.cleaning {
                let _ = std::fs::remove_file(journal_path(journal, self.view.id));
            }
            if let Some(task) = self.task.take() {
                task.finished(state, &self.view.msg);
            }
            if let (Some(hooks), Some(start)) = (self.hooks.take(), self.start_instant)
                && let Some(ev) = super::notice::finished_event(&self.view, &self.owner, start.elapsed())
            {
                hooks.job_finished(ev);
            }
        }
    }

    fn active_ms(&self) -> u64 {
        (self.active + self.run_since.map(|s| s.elapsed()).unwrap_or_default()).as_millis() as u64
    }

    /// How long a running job has gone without progress, from [`STALL_AFTER`] on.
    fn stalled(&self) -> Option<Duration> {
        let quiet = self.proc.moved_at?.elapsed();
        (self.view.state == State::Running && quiet >= STALL_AFTER).then_some(quiet)
    }

    fn sample(&mut self, force: bool) {
        let Some(start) = self.start_instant else { return };
        // what the worker moved after a pause or a question was asked (it stops at its next
        // check) belongs to the sample where the pause started: no progress across the pause
        if !force
            && matches!(self.view.state, State::Paused | State::Conflict)
            && let Some(last) = self.view.samples.last_mut()
        {
            let p = &self.view.progress;
            last[1..].copy_from_slice(&[p.bytes_done, p.files_done, p.verify_bytes, p.bytes_free]);
            return;
        }
        if !force && self.last_sample.is_some_and(|t| t.elapsed() < SAMPLE_EVERY) {
            return;
        }
        self.last_sample = Some(Instant::now());
        let p = &self.view.progress;
        self.view.samples.push([start.elapsed().as_millis() as u64, p.bytes_done, p.files_done, p.verify_bytes, p.bytes_free]);
        if self.view.samples.len() > MAX_SAMPLES {
            thin_samples(&mut self.view.samples);
        }
        let pct = percent(&self.view.progress);
        if pct != self.last_pct {
            self.last_pct = pct;
            if let (Some(t), Some(p)) = (&self.task, pct) {
                t.progress(p);
            }
        }
    }

    fn send(&mut self, cmd: &Command) -> bool {
        let Some(stdin) = self.stdin.as_mut() else { return false };
        let mut line = serde_json::to_vec(cmd).unwrap_or_default();
        line.push(b'\n');
        stdin.write_all(&line).and_then(|()| stdin.flush()).is_ok()
    }
}

/// 0..=100 by bytes, else by files; none while counting.
fn percent(p: &Progress) -> Option<u8> {
    if p.scanning {
        return None;
    }
    let by_bytes = (p.bytes_done.min(p.bytes_total) * 100).checked_div(p.bytes_total);
    by_bytes.or_else(|| (p.files_done.min(p.files_total) * 100).checked_div(p.files_total)).map(|v| v as u8)
}


/// Brings a speed series back under [`MAX_SAMPLES`]: the most recent quarter stays sharp, the
/// older samples keep an even spacing (the first one always stays), the smallest power-of-two
/// multiple of [`SAMPLE_EVERY`] that fits them in half the cap. The spacing only grows with
/// the job, so a long job keeps its whole history at one resolution: halving the older half
/// at every overflow thinned the oldest samples again each time, until hours of a copy were a
/// single gap the chart took for a pause.
fn thin_samples(samples: &mut Vec<[u64; 5]>) {
    let recent = MAX_SAMPLES / 4;
    if samples.len() <= recent + 1 {
        return;
    }
    let cut = samples.len() - recent;
    let span = samples[cut - 1][0].saturating_sub(samples[0][0]);
    let mut grain = SAMPLE_EVERY.as_millis() as u64;
    while span / grain > (MAX_SAMPLES / 2) as u64 - 1 {
        grain *= 2;
    }
    // both ends of a pause (a gap wider than the spacing with nothing moved) always stay,
    // so the chart still finds it
    let still = |a: &[u64; 5], b: &[u64; 5]| a[1..] == b[1..] && b[0] > a[0] + grain;
    let old = &samples[..cut];
    let mut kept: Vec<[u64; 5]> = Vec::with_capacity(MAX_SAMPLES / 2 + recent + 1);
    for (i, s) in old.iter().enumerate() {
        let edge = old.get(i + 1).is_some_and(|n| still(s, n)) || (i > 0 && still(&old[i - 1], s));
        if edge || kept.last().is_none_or(|k| s[0] >= k[0] + grain) {
            kept.push(*s);
        }
    }
    kept.extend_from_slice(&samples[cut..]);
    *samples = kept;
}

/// What a manager needs from rynasd.
pub struct Config {
    /// `rynas-files-worker`
    pub worker: PathBuf,
    /// where unfinished jobs are journalled (`<state>/files/journal`)
    pub journal: PathBuf,
    pub hooks: Arc<dyn Hooks>,
}

struct Inner {
    jobs: Mutex<VecDeque<Job>>,
    cfg: Config,
    next_id: Mutex<u64>,
    /// clean-ups whose destination is on a phone that was not there ([`Manager::devices_ready`])
    waiting: Mutex<Vec<Waiting>>,
}

/// The clean-up of a job cut short whose destination is on a phone (an MTP device) that could
/// not be reached: not plugged in, or not ready. Its journal entry stays (as a clean-up only)
/// and it runs again once the device is ready, not dropped with the temporary files left on
/// the phone.
struct Waiting {
    id: u64,
    user: User,
    admin: bool,
    /// the clean-up as the journal gives it (no secrets: a phone has none)
    clean: Spec,
    /// the device's connection id (`mtp-…`)
    device: String,
    /// running now: a job may not start writing into its destination, nor the device be let go
    running: bool,
}

/// The phone a clean-up's destination is on (an MTP connection of the job): its id.
fn phone_of(spec: &Spec) -> Option<String> {
    let (id, _) = crate::conns::split_path(spec.dest.as_deref()?)?;
    spec.remotes.iter().any(|c| c.id == id && c.kind == crate::conns::Kind::Mtp).then_some(id)
}

/// The job table. Cheap to clone.
#[derive(Clone)]
pub struct Manager {
    inner: Arc<Inner>,
}

/// `jobs/control`
#[derive(Debug, Default, Deserialize)]
pub struct Control {
    pub id: u64,
    pub action: String,
    #[serde(default)]
    pub policy: Option<Policy>,
    #[serde(default)]
    pub all: bool,
    #[serde(default)]
    pub bps: Option<u64>,
    #[serde(default)]
    pub conflict: Option<u64>,
    #[serde(default)]
    pub password: Option<String>,
    /// retry: only the items that failed
    #[serde(default)]
    pub failed: bool,
    /// skip: the file's place in the list…
    #[serde(default)]
    pub file: Option<u32>,
    /// …taken out (true) or put back
    #[serde(default)]
    pub out: bool,
    /// move: the queued job it goes before; none for the end of the queue
    #[serde(default)]
    pub before: Option<u64>,
    /// retry: the user as they are now and whether still an administrator (set by rynasd,
    /// never read from the request); the job's own, kept in the journal, when not told
    #[serde(skip)]
    pub who: Option<(User, bool)>,
}

fn kind_of(op: Op) -> &'static str {
    match op {
        Op::Copy => "files.copy",
        Op::Move => "files.move",
        Op::Delete => "files.delete",
        Op::Compress => "files.compress",
        Op::Extract => "files.extract",
        Op::Cleanup => "files.cleanup",
        // a synchronization copies: it is shown among the copies in the task list
        Op::Sync => "files.copy",
        Op::Perms => "files.perms",
    }
}

impl Manager {
    /// The manager, with the jobs a restart cut short shown as interrupted at once and
    /// their temporary files cleaned up in the background.
    pub fn new(cfg: Config) -> Self {
        let _ = std::fs::create_dir_all(&cfg.journal);
        let _ = std::fs::set_permissions(&cfg.journal, std::fs::Permissions::from_mode(0o700));
        let m = Self { inner: Arc::new(Inner { jobs: Mutex::new(VecDeque::new()), cfg, next_id: Mutex::new(now_ms()), waiting: Mutex::new(Vec::new()) }) };
        let cleanups = m.load_journal();
        if !cleanups.is_empty() {
            let m2 = m.clone();
            std::thread::spawn(move || m2.clean_up(cleanups));
        }
        m
    }

    fn journal(&self) -> &Path {
        &self.inner.cfg.journal
    }

    fn new_id(&self) -> u64 {
        let mut n = self.inner.next_id.lock().unwrap();
        *n = (*n + 1).max(now_ms());
        *n
    }

    /// `jobs/new`: queues a job for `user` (the spec already resolved by
    /// [`crate::api::job_spec`]) and starts it when there is room. `{ "id": n }`.
    pub fn submit(&self, user: User, admin: bool, mut spec: Spec, info: Info) -> Result<Value, ApiError> {
        if let Some(undone) = spec.back_of.filter(|_| spec.back.is_empty()) {
            let list = self.inner.jobs.lock().unwrap();
            let job = list.iter().find(|j| j.view.id == undone && j.owner == user.name && j.view.state.finished() && j.spec.sources == spec.sources);
            spec.back = job.map(|j| j.was.clone()).unwrap_or_default();
            if spec.back.is_empty() {
                return Err(ApiError::conflict(t!("how these items were is no longer remembered: the change cannot be undone")));
            }
        }
        // the table's cap holds when none of its jobs is finished too: no more are queued
        {
            let mut list = self.inner.jobs.lock().unwrap();
            prune(&mut list);
            if list.len() >= MAX_JOBS {
                return Err(ApiError::new(409, t!("too many transfers are waiting: let some of them finish first")).code(error_codes::BUSY));
            }
        }
        // the clean-up of a job a restart cut short removes every temporary file in its
        // destination: a new job writing there now would lose its own
        if let Some(dest) = &info.dest {
            let list = self.inner.jobs.lock().unwrap();
            if list.iter().any(|j| j.cleaning && j.view.info.dest.as_deref().is_some_and(|d| overlaps(d, dest))) {
                return Err(ApiError::new(409, t!("the temporary files are still being cleaned up: try again shortly")).code(error_codes::BUSY));
            }
        }
        // …and so does one that waited for its phone and runs now (its job may be gone)
        if let Some(dest) = spec.dest.as_deref().map(|d| d.to_string_lossy().into_owned()) {
            let waiting = self.inner.waiting.lock().unwrap();
            if waiting.iter().any(|w| w.running && w.clean.dest.as_deref().is_some_and(|d| overlaps(&d.to_string_lossy(), &dest))) {
                return Err(ApiError::new(409, t!("the temporary files are still being cleaned up: try again shortly")).code(error_codes::BUSY));
            }
        }
        // An SFTP server with no key known yet gets it pinned now, by rynasd: the worker
        // runs as the user and takes no unknown key. A server out of reach fails in the job.
        let start = Instant::now();
        for c in &mut spec.remotes {
            if start.elapsed() < Duration::from_secs(6) {
                let _ = crate::conns::pin_host_key(&user.name, c);
            }
        }
        let id = self.new_id();
        let view = JobView {
            id,
            op: spec.op,
            info,
            state: State::Queued,
            created: now_ms(),
            started: None,
            finished: None,
            active_ms: 0,
            progress: Progress::default(),
            conflict: None,
            errors: Vec::new(),
            msg: String::new(),
            code: String::new(),
            path: String::new(),
            verify: spec.verify,
            limit: spec.limit,
            policy: spec.conflict,
            samples: Vec::new(),
            interrupted: false,
            cleaning: false,
            task_id: None,
            stalled_s: 0,
            cancelling: false,
            place: None,
            waits_for: None,
            listed: 0,
            failed: 0,
            landed: Vec::new(),
            kept: 0,
        };
        journal(self.journal(), &JournalEntry { id, user: user.clone(), admin, spec: spec.without_secrets(), info: view.info.clone(), created: view.created, cleanup_only: false });
        let needs = Needs::of(&spec);
        let job = Job {
            view,
            owner: user.name.clone(),
            user,
            admin,
            spec,
            stdin: None,
            run_since: None,
            active: Duration::ZERO,
            last_sample: None,
            start_instant: None,
            finished_at: None,
            force: false,
            cleaning: false,
            task: None,
            last_pct: None,
            proc: Proc::default(),
            hooks: None,
            needs,
            blocked: None,
            files: FileList::default(),
            was: Vec::new(),
            was_over: false,
        };
        {
            let mut list = self.inner.jobs.lock().unwrap();
            prune(&mut list);
            list.push_back(job);
        }
        self.schedule();
        Ok(json!({ "id": id }))
    }

    /// `jobs`: the user's jobs, with only the samples taken after `since` (ms).
    pub fn list(&self, user: &str, since: u64) -> Value {
        let list = self.inner.jobs.lock().unwrap();
        let mut queued = 0;
        let views: Vec<JobView> = list
            .iter()
            .filter(|j| j.owner == user)
            .map(|j| {
                let mut v = j.view.clone();
                if v.state == State::Queued {
                    v.place = Some(queued);
                    queued += 1;
                    v.waits_for = Some(j.blocked.as_ref().filter(|(_, owner)| owner == user).map_or(0, |(id, _)| *id));
                }
                v.listed = j.files.len();
                v.failed = if v.state == State::Done { j.files.failed(v.progress.errors).len() } else { 0 };
                v.kept = j.was.len();
                v.active_ms = j.active_ms();
                v.stalled_s = j.stalled().map_or(0, |d| d.as_secs());
                v.cleaning = j.cleaning;
                let started = v.started.unwrap_or(0);
                v.samples.retain(|s| started + s[0] > since);
                v
            })
            .collect();
        json!({ "jobs": views, "now": now_ms() })
    }

    /// `jobs/files`: what changed in the list of a job's files for an interface that has the
    /// first `have` of them as of `rev` ([`FileList::since`]).
    pub fn files(&self, user: &str, id: u64, have: usize, rev: u32) -> Result<Value, ApiError> {
        let list = self.inner.jobs.lock().unwrap();
        let job = list.iter().find(|j| j.view.id == id && j.owner == user).ok_or_else(|| ApiError::not_found(t!("no such transfer")))?;
        Ok(job.files.since(have, rev))
    }

    /// Whether a job that is not finished (queued, running, paused, waiting for an answer),
    /// whoever's, or the clean-up of one a restart cut short, reads or writes in one of
    /// `folders`: rynasd's Eject asks this for the shared folders of a drive.
    pub fn uses_folders(&self, folders: &[PathBuf]) -> bool {
        let inside = |p: &PathBuf| folders.iter().any(|f| p.starts_with(f));
        let jobs = self.inner.jobs.lock().unwrap();
        jobs.iter().any(|j| (j.cleaning || !j.view.state.finished()) && j.spec.sources.iter().chain(&j.spec.dest).any(inside))
    }

    /// Whether a job that is not finished, whoever's, or the clean-up of one a restart cut
    /// short, goes through the connection `id` (a phone's broker serves every user allowed to
    /// use it: rynasd's Disconnect asks this).
    pub fn uses_conn(&self, id: &str) -> bool {
        // one lock at a time: `devices_ready` takes the waiting clean-ups' before the jobs'
        let jobs = self.inner.jobs.lock().unwrap().iter().any(|j| (j.cleaning || !j.view.state.finished()) && j.spec.remotes.iter().any(|c| c.id == id));
        jobs || self.inner.waiting.lock().unwrap().iter().any(|w| w.running && w.device == id)
    }

    /// The rynas task of a job was cancelled (task panel): the job is cancelled too.
    pub fn cancel_task(&self, task_id: &str) {
        let found = {
            let list = self.inner.jobs.lock().unwrap();
            list.iter().find(|j| j.view.task_id.as_deref() == Some(task_id)).map(|j| (j.owner.clone(), j.view.id))
        };
        if let Some((owner, id)) = found {
            let _ = self.control(&owner, Control { id, action: "cancel".into(), ..Default::default() });
        }
    }

    /// After a cancel: a worker still running [`CANCEL_GRACE`] later gets SIGTERM, and
    /// SIGKILL as long after that. Its pipe then closes and [`Manager::follow`] ends the job
    /// as cancelled and cleans up after it.
    fn enforce_cancel(&self, id: u64) {
        for sig in [libc::SIGTERM, libc::SIGKILL] {
            std::thread::sleep(CANCEL_GRACE);
            let list = self.inner.jobs.lock().unwrap();
            let Some(job) = list.iter().find(|j| j.view.id == id) else { return };
            if job.view.state.finished() || job.proc.pidfd.is_none() {
                return;
            }
            tracing::warn!("file job {id} did not stop after a cancel: sending {}", if sig == libc::SIGTERM { "SIGTERM" } else { "SIGKILL" });
            job.proc.signal(sig);
        }
    }

    /// `jobs/control`: pause, resume, cancel (`all`: the user's queued jobs too), answer,
    /// limit, policy, skip, start, move, retry (`failed`: only what failed), dismiss.
    pub fn control(&self, user: &str, c: Control) -> Result<Value, ApiError> {
        let journal = self.journal().to_path_buf();
        let mut list = self.inner.jobs.lock().unwrap();
        let Some(index) = list.iter().position(|j| j.view.id == c.id && j.owner == user) else {
            return Err(ApiError::not_found(t!("no such transfer")));
        };
        // the queue first: none of it starts in the place of the job that ends
        if c.action == "cancel" && c.all {
            for job in list.iter_mut().filter(|j| j.owner == user && j.view.state == State::Queued && j.view.id != c.id) {
                job.view.msg = t!("cancelled");
                job.view.code = CODE_CANCELLED.into();
                job.set_state(State::Cancelled, &journal);
            }
        }
        if c.action == "move" {
            let ok = reorder(&mut list, user, c.id, c.before)?;
            drop(list);
            self.schedule();
            return Ok(json!({ "ok": ok }));
        }
        let job = &mut list[index];
        let ok = match c.action.as_str() {
            "pause" if job.view.state == State::Running => {
                let ok = job.send(&Command::Pause);
                if ok {
                    job.set_state(State::Paused, &journal);
                }
                ok
            }
            "resume" if job.view.state == State::Paused => {
                let ok = job.send(&Command::Resume);
                if ok {
                    let next = if job.view.conflict.is_some() { State::Conflict } else { State::Running };
                    job.set_state(next, &journal);
                }
                ok
            }
            "cancel" if job.view.state == State::Queued => {
                job.view.msg = t!("cancelled");
                job.view.code = CODE_CANCELLED.into();
                job.set_state(State::Cancelled, &journal);
                true
            }
            // the worker stops between two chunks; one blocked (a server that stopped
            // answering) is signalled after a grace period (`enforce_cancel`)
            "cancel" if !job.view.state.finished() => {
                let _ = job.send(&Command::Cancel);
                if job.proc.cancel_at.is_none() {
                    job.proc.cancel_at = Some(Instant::now());
                    job.view.cancelling = true;
                    let (m, id) = (self.clone(), job.view.id);
                    std::thread::spawn(move || m.enforce_cancel(id));
                }
                true
            }
            "answer" if job.view.state == State::Conflict || job.view.state == State::Paused => {
                let Some(waiting) = job.view.conflict.as_ref().map(|c| c.id) else {
                    return Err(ApiError::conflict(t!("no conflict waiting")));
                };
                if c.conflict.is_some_and(|x| x != waiting) {
                    return Err(ApiError::conflict(t!("conflict already settled")));
                }
                let action = c.policy.unwrap_or(Policy::Skip);
                let ok = job.send(&Command::Answer { id: waiting, action, all: c.all });
                if ok {
                    job.view.conflict = None;
                    if c.all {
                        job.view.policy = action;
                    }
                    if job.view.state == State::Conflict {
                        job.set_state(State::Running, &journal);
                    }
                }
                ok
            }
            "limit" => {
                let bps = c.bps.unwrap_or(0);
                job.view.limit = bps;
                job.spec.limit = bps;
                job.view.state == State::Queued || job.send(&Command::Limit { bps })
            }
            // from now on, for the names already there
            "policy" if !job.view.state.finished() => {
                let policy = c.policy.unwrap_or_default();
                let ok = job.view.state == State::Queued || job.send(&Command::Policy { policy });
                if ok {
                    job.view.policy = policy;
                    job.spec.conflict = policy;
                    // it answers the question waiting as well
                    if policy != Policy::Ask && job.view.conflict.take().is_some() && job.view.state == State::Conflict {
                        job.set_state(State::Running, &journal);
                    }
                }
                ok
            }
            // a file whose turn comes meanwhile is done all the same: its state says so
            "skip" if !job.view.state.finished() => {
                c.file.is_some_and(|file| job.files.take_out(file, c.out) && job.send(&Command::Skip { file, out: c.out }))
            }
            "start" if job.view.state == State::Queued => {
                job.force = true;
                true
            }
            "retry" | "dismiss" if job.cleaning => {
                return Err(ApiError::new(409, t!("the temporary files are still being cleaned up: try again shortly")).code(error_codes::BUSY));
            }
            "retry" if job.view.state.finished() => {
                // refused while another job's clean-up works in its destination (as `submit`
                // would), before the job leaves the list: it stays there for another Retry
                let dest = job.view.info.dest.clone();
                if let Some(dest) = &dest
                    && list.iter().any(|j| j.cleaning && j.view.info.dest.as_deref().is_some_and(|d| overlaps(d, dest)))
                {
                    return Err(ApiError::new(409, t!("the temporary files are still being cleaned up: try again shortly")).code(error_codes::BUSY));
                }
                let job = &list[index];
                // the same job again, with the archive's password
                let (mut spec, info) = if c.failed {
                    only_failed(job).ok_or_else(|| ApiError::conflict(t!("nothing that failed can be tried again on its own")))?
                } else {
                    (job.spec.clone(), job.view.info.clone())
                };
                if c.password.is_some() {
                    spec.password = c.password;
                }
                // with the groups and the powers of now: the job may be weeks old
                let (user, admin) = match c.who {
                    Some((user, admin)) => (user, admin && job.admin),
                    None => (job.user.clone(), job.admin),
                };
                let old = list.remove(index);
                drop(list);
                // the connections as saved now: a job back from the journal has no
                // secrets, and a password may have changed
                if !spec.remotes.is_empty() {
                    spec.remotes = crate::conns::with_secrets(&user.name, &spec.remotes);
                }
                let again = self.submit(user, admin, spec, info);
                let mut list = self.inner.jobs.lock().unwrap();
                match (&again, old) {
                    // the permissions changed the first time are undone with those of now
                    (Ok(v), Some(old)) if !old.was.is_empty() || old.was_over => {
                        if let Some(job) = list.iter_mut().find(|j| Some(j.view.id) == v["id"].as_u64()) {
                            job.was_over |= old.was_over || old.was.len() + job.was.len() > crate::perms::KEPT;
                            let later = std::mem::take(&mut job.was);
                            if !job.was_over {
                                job.was = old.was;
                                job.was.extend(later);
                            }
                        }
                    }
                    // refused (too many transfers, a clean-up on its phone): still there for
                    // another Retry
                    (Err(_), Some(old)) => {
                        let at = index.min(list.len());
                        list.insert(at, old);
                    }
                    _ => {}
                }
                return again;
            }
            "dismiss" if job.view.state.finished() => {
                list.remove(index);
                true
            }
            _ => false,
        };
        // a job out of the queue, started by hand, or paused leaves its place to others
        drop(list);
        self.schedule();
        Ok(json!({ "ok": ok }))
    }

    /// Starts the queued jobs that wait for nothing ([`plan`]).
    fn schedule(&self) {
        let journal = self.journal().to_path_buf();
        let mut list = self.inner.jobs.lock().unwrap();
        // again when one could not start: the ones behind it may
        loop {
            let due = plan(&mut list);
            let mut refused = false;
            for id in due {
                let job = list.iter_mut().find(|j| j.view.id == id).expect("listed above");
                match self.spawn(job) {
                    Ok(stdout) => {
                        let m = self.clone();
                        std::thread::spawn(move || m.follow(id, stdout));
                    }
                    Err(e) => {
                        job.view.msg = t!("the copy cannot start: {}", e);
                        job.view.code = error_codes::INTERNAL.into();
                        job.set_state(State::Failed, &journal);
                        refused = true;
                    }
                }
            }
            if !refused {
                return;
            }
        }
    }

    fn spawn(&self, job: &mut Job) -> io::Result<std::process::ChildStdout> {
        // an administrator's worker is guarded with the PCs' folders of now; anyone else's
        // never (the kernel keeps root's folders)
        job.spec.pc_roots = job.admin.then(|| self.inner.cfg.hooks.pc_roots());
        let mut child = start_worker(&self.inner.cfg.worker, &job.user, job.admin, &job.spec)?;
        let stdin = child.stdin.take().ok_or_else(|| io::Error::other("no stdin"))?;
        let stdout = child.stdout.take().ok_or_else(|| io::Error::other("no stdout"))?;
        job.stdin = Some(stdin);
        job.proc = Proc { pidfd: pidfd_of(&child), places: Places::of(&job.spec), ..Proc::default() };
        job.proc.moved(&job.view.progress);
        job.view.started = Some(now_ms());
        job.start_instant = Some(Instant::now());
        job.task = self.inner.cfg.hooks.job_started(kind_of(job.spec.op), &job.owner);
        job.hooks = Some(self.inner.cfg.hooks.clone());
        job.view.task_id = job.task.as_ref().map(|t| t.id());
        if let Some(t) = &job.task {
            t.log(&describe_job(&job.view));
        }
        job.set_state(State::Running, self.journal());
        job.sample(true);
        // reap the child when it ends, whatever happened
        std::thread::spawn(move || {
            let _ = child.wait();
        });
        Ok(stdout)
    }

    fn follow(&self, id: u64, stdout: std::process::ChildStdout) {
        let journal = self.journal().to_path_buf();
        let mut done = false;
        for line in BufReader::new(stdout).lines() {
            let Ok(line) = line else { break };
            let Ok(event) = serde_json::from_str::<Event>(&line) else { continue };
            let mut list = self.inner.jobs.lock().unwrap();
            let Some(job) = list.iter_mut().find(|j| j.view.id == id) else { return };
            match event {
                Event::Progress(p) => {
                    job.proc.moved(&p);
                    job.view.progress = p;
                    job.sample(false);
                }
                // asked while a rule for all of them was on its way: the worker takes the rule
                // and goes on, nobody will ever answer this one
                Event::Conflict(_) if job.view.policy != Policy::Ask => {}
                Event::Conflict(c) => {
                    job.view.conflict = Some(c);
                    if job.view.state == State::Running {
                        job.set_state(State::Conflict, &journal);
                    }
                    // its disks are free until the answer
                    drop(list);
                    self.schedule();
                }
                Event::Files { add, set, more, named } => {
                    let grew = !add.is_empty();
                    job.files.update(add, set, more);
                    job.files.named(named);
                    if grew {
                        trim_lists(&mut list);
                    }
                }
                Event::Failed { item } => job.files.fail(item),
                Event::Landed(item) => {
                    if job.view.landed.len() < MAX_LANDED {
                        job.view.landed.push(item);
                    }
                }
                Event::Was { items, over } => {
                    job.was_over |= over || job.was.len() + items.len() > crate::perms::KEPT;
                    if job.was_over {
                        job.was = Vec::new();
                    } else {
                        job.was.extend(items);
                    }
                }
                Event::Error { path, msg, code } => {
                    if let Some(t) = &job.task {
                        t.log(&format!("{path}: {msg}"));
                    }
                    if job.view.errors.len() < MAX_ERRORS {
                        job.view.errors.push(ErrorItem { path, msg, code });
                    }
                }
                Event::Done { status, msg, code, path } => {
                    job.sample(true);
                    job.view.msg = msg;
                    job.view.path = path;
                    job.view.code = match status {
                        Status::Cancelled => CODE_CANCELLED.into(),
                        _ => code,
                    };
                    job.view.conflict = None;
                    let state = match status {
                        Status::Ok => State::Done,
                        Status::Cancelled => State::Cancelled,
                        Status::Failed => State::Failed,
                    };
                    job.set_state(state, &journal);
                    done = true;
                }
            }
        }
        let mut cleanup = None;
        if !done {
            // looked at with the table free: a stat may wait on a mount that hangs
            let places = self.inner.jobs.lock().unwrap().iter_mut().find(|j| j.view.id == id && j.proc.cancel_at.is_none()).map(|j| std::mem::take(&mut j.proc.places)).unwrap_or_default();
            let (dest_gone, sources_gone) = (places.dest_gone(), places.sources_gone());
            let mut list = self.inner.jobs.lock().unwrap();
            if let Some(job) = list.iter_mut().find(|j| j.view.id == id) {
                job.sample(true);
                if job.proc.cancel_at.is_some() {
                    // signalled after a cancel: its temporary files are removed by a
                    // clean-up run, the job stays for Retry meanwhile
                    job.view.msg = t!("cancelled");
                    job.view.code = CODE_CANCELLED.into();
                    if job.spec.op != Op::Delete && job.spec.dest.is_some() {
                        job.cleaning = true;
                        let mut clean = job.spec.clone();
                        clean.cleanup_of = Some(clean.cleanup_of.unwrap_or(clean.op));
                        clean.op = Op::Cleanup;
                        cleanup = Some((id, job.user.clone(), job.admin, clean));
                    }
                    job.set_state(State::Cancelled, &journal);
                } else {
                    // ended without a word (killed, a disk unplugged under it): why, if the
                    // places tell, and Retry as after a restart
                    (job.view.msg, job.view.code) = if dest_gone {
                        (t!("the destination is no longer available: disk unplugged or network down?"), CODE_DEST_GONE.into())
                    } else if sources_gone {
                        (t!("the source is no longer available: disk unplugged or network down?"), CODE_SOURCE_GONE.into())
                    } else {
                        (t!("the copy process stopped unexpectedly"), CODE_STOPPED.into())
                    };
                    job.view.interrupted = true;
                    // its temporary files go now when the destination is still there (a
                    // destination gone is cleaned by the copy itself on Retry: each file
                    // copied again replaces its own leftover)
                    if job.spec.op != Op::Delete && job.spec.dest.is_some() && !dest_gone {
                        job.cleaning = true;
                        let mut clean = job.spec.clone();
                        clean.cleanup_of = Some(clean.cleanup_of.unwrap_or(clean.op));
                        clean.op = Op::Cleanup;
                        cleanup = Some((id, job.user.clone(), job.admin, clean));
                    }
                    job.set_state(State::Failed, &journal);
                }
            }
        }
        if let Some(job) = self.inner.jobs.lock().unwrap().iter_mut().find(|j| j.view.id == id) {
            job.proc.pidfd = None;
        }
        if let Some(c) = cleanup {
            self.clean_up(vec![c]);
        }
        self.schedule();
    }

    // ---- the journal: jobs not finished yet, on disk ----
    //
    // A restart of rynasd (an update, the NAS rebooting) stops the workers. The jobs are
    // not resumed on their own: after an update that could surprise, and half a copy
    // cannot be trusted. Instead their temporary files are cleaned up and they come back
    // as interrupted, with Retry.

    /// The journalled jobs, shown as interrupted; those with a destination to clean.
    fn load_journal(&self) -> Vec<(u64, User, bool, Spec)> {
        let mut entries: Vec<JournalEntry> = std::fs::read_dir(self.journal())
            .map(|d| {
                d.flatten()
                    .filter(|e| e.path().extension().is_some_and(|x| x == "json"))
                    .filter_map(|e| serde_json::from_slice(&std::fs::read(e.path()).ok()?).ok())
                    .collect()
            })
            .unwrap_or_default();
        entries.sort_by_key(|e| e.id);
        let mut cleanups = Vec::new();
        let journal = self.journal().to_path_buf();
        let mut list = self.inner.jobs.lock().unwrap();
        for e in entries.into_iter().rev() {
            // a clean-up that waited for its phone: tried again (and waits again while the phone
            // is away); its job was shown already, before the restart
            if e.cleanup_only {
                let mut clean = e.spec;
                clean.cleanup_of = Some(clean.cleanup_of.unwrap_or(clean.op));
                clean.op = Op::Cleanup;
                cleanups.push((e.id, e.user, e.admin, clean));
                continue;
            }
            tracing::info!("file job {} of {} was interrupted by a restart", e.id, e.user.name);
            let needs_cleanup = e.spec.op != Op::Delete && e.spec.dest.is_some();
            if needs_cleanup {
                let mut clean = e.spec.clone();
                clean.cleanup_of = Some(clean.cleanup_of.unwrap_or(clean.op));
                clean.op = Op::Cleanup;
                cleanups.push((e.id, e.user.clone(), e.admin, clean));
            } else {
                let _ = std::fs::remove_file(journal_path(&journal, e.id));
            }
            list.push_front(interrupted(e, needs_cleanup, &journal));
        }
        cleanups
    }

    fn clean_up(&self, cleanups: Vec<(u64, User, bool, Spec)>) {
        for (id, user, admin, clean) in cleanups {
            let phone = phone_of(&clean);
            let unreachable = self.run_clean_up(id, &user, admin, clean.clone());
            let mut list = self.inner.jobs.lock().unwrap();
            if let Some(job) = list.iter_mut().find(|j| j.view.id == id) {
                job.cleaning = false;
            }
            drop(list);
            // the queued jobs that waited for it (`plan`)
            self.schedule();
            // its phone not there (unplugged, not ready): kept until the phone is ready, not
            // dropped with its temporary files left on it; Retry and Dismiss stay possible
            if let Some(device) = phone.filter(|_| unreachable) {
                tracing::info!("clean-up of file job {id}: the device {device} cannot be reached: again once it is ready");
                journal_cleanup_only(self.journal(), id);
                let mut waiting = self.inner.waiting.lock().unwrap();
                waiting.retain(|w| w.id != id);
                waiting.push(Waiting { id, user, admin, clean, device, running: false });
                continue;
            }
            self.inner.waiting.lock().unwrap().retain(|w| w.id != id);
            let _ = std::fs::remove_file(journal_path(self.journal(), id));
        }
    }

    /// One clean-up run; true when it could not reach its remote destination (the worker's
    /// end says `remote_unreachable`).
    fn run_clean_up(&self, id: u64, user: &User, admin: bool, mut clean: Spec) -> bool {
        // with the powers of the job it cleans after (an administrator's temporary files
        // lie where only those powers write), guarded with the PCs' folders of now
        clean.pc_roots = admin.then(|| self.inner.cfg.hooks.pc_roots());
        // remote destinations: the connections as saved, secrets included
        if !clean.remotes.is_empty() {
            clean.remotes = crate::conns::with_secrets(&user.name, &clean.remotes);
        }
        match start_worker(&self.inner.cfg.worker, user, admin, &clean) {
            Ok(mut child) => {
                drop(child.stdin.take());
                // only the end is wanted, but the pipe must not fill up: read to the end
                let mut unreachable = false;
                if let Some(out) = child.stdout.take() {
                    for line in BufReader::new(out).split(b'\n') {
                        let Ok(line) = line else { break };
                        if let Ok(Event::Done { status, code, .. }) = serde_json::from_slice::<Event>(&line) {
                            unreachable = status == Status::Failed && code == error_codes::REMOTE_UNREACHABLE;
                        }
                    }
                }
                let _ = child.wait();
                unreachable
            }
            Err(err) => {
                tracing::warn!("clean-up of file job {id} failed: {err}");
                false
            }
        }
    }

    /// The phones (MTP connection ids) ready now, after a change of the devices (rynasd):
    /// the clean-ups that waited for one of them run, one after another, in this thread.
    /// One whose destination a job not finished writes into waits for the next change (that
    /// job's own copies replace their leftovers). Nothing to do, nothing done.
    pub fn devices_ready(&self, ready: &[String]) {
        let due: Vec<(u64, User, bool, Spec)> = {
            let mut waiting = self.inner.waiting.lock().unwrap();
            if waiting.is_empty() {
                return;
            }
            let list = self.inner.jobs.lock().unwrap();
            let busy = |w: &Waiting| {
                let dest = w.clean.dest.as_deref().map(|d| d.to_string_lossy().into_owned()).unwrap_or_default();
                list.iter().any(|j| !j.view.state.finished() && j.spec.dest.as_deref().is_some_and(|d| overlaps(&d.to_string_lossy(), &dest)))
            };
            let mut due = Vec::new();
            for w in waiting.iter_mut().filter(|w| !w.running && ready.contains(&w.device)) {
                if !busy(&*w) {
                    w.running = true;
                    due.push((w.id, w.user.clone(), w.admin, w.clean.clone()));
                }
            }
            due
        };
        if !due.is_empty() {
            self.clean_up(due);
        }
    }
}

/// The queued jobs to start now, in their order; each of the others is told what it waits
/// for (`Job::blocked`): a job before it, running or queued, that [`Needs::waits_for`] names,
/// or one whose clean-up works in its destination (as [`Manager::submit`] refuses a new one).
/// One started by hand waits only for those that touch the same items.
fn plan(list: &mut VecDeque<Job>) -> Vec<u64> {
    let idle = |s: State| matches!(s, State::Paused | State::Conflict);
    let mut moving = list.iter().filter(|j| j.view.state == State::Running).count();
    let mut due = Vec::new();
    // moving no data until the user acts: paused, asking, or queued behind the items of one
    // that is (those behind it for its disks alone go ahead)
    let mut halted: Vec<bool> = list.iter().map(|j| idle(j.view.state)).collect();
    for i in 0..list.len() {
        let job = &list[i];
        if job.view.state != State::Queued || job.cleaning {
            continue;
        }
        let earlier = |k: usize, b: &Job| {
            let s = b.view.state;
            k != i && !s.finished() && (s != State::Queued || k < i)
        };
        let swept = |b: &Job| b.cleaning && matches!((&b.view.info.dest, &job.view.info.dest), (Some(a), Some(d)) if overlaps(a, d));
        let before = |(k, b): &(usize, &Job)| swept(b) || (earlier(*k, b) && job.needs.waits_for(&b.needs, !job.force && !halted[*k]));
        let blocker = list.iter().enumerate().find(before).map(|(_, b)| (b.view.id, b.owner.clone()));
        let stuck = blocker.is_some() && list.iter().enumerate().any(|(k, b)| halted[k] && earlier(k, b) && job.needs.waits_for(&b.needs, false));
        if blocker.is_none() && (job.force || moving < MAX_PARALLEL) {
            moving += 1;
            due.push(job.view.id);
        }
        halted[i] = stuck;
        list[i].blocked = blocker;
    }
    due
}

/// Moves the user's queued job `id` before their queued job `before`, or after all of them.
/// Only the user's own places change hands, and two jobs on the same items keep their order
/// ([`Needs::tied`]): a deletion never goes past the copy of what it deletes.
fn reorder(list: &mut VecDeque<Job>, user: &str, id: u64, before: Option<u64>) -> Result<bool, ApiError> {
    let slots: Vec<usize> = (0..list.len()).filter(|&i| list[i].owner == user && list[i].view.state == State::Queued).collect();
    let mut ids: Vec<u64> = slots.iter().map(|&i| list[i].view.id).collect();
    let Some(from) = ids.iter().position(|x| *x == id) else { return Ok(false) };
    if before == Some(id) {
        return Ok(true);
    }
    ids.remove(from);
    let to = match before {
        Some(b) => match ids.iter().position(|x| *x == b) {
            Some(i) => i,
            None => return Ok(false),
        },
        None => ids.len(),
    };
    let needs = |id: u64| &list.iter().find(|j| j.view.id == id).expect("listed above").needs;
    // the ones it would go past
    if ids[from.min(to)..from.max(to)].iter().any(|&other| needs(id).tied(needs(other))) {
        return Err(ApiError::conflict(t!("these transfers use the same items: their order stays as it is")));
    }
    ids.insert(to, id);
    for (&slot, id) in slots.iter().zip(ids) {
        let at = list.iter().position(|j| j.view.id == id).expect("listed above");
        list.swap(slot, at);
    }
    Ok(true)
}

/// The job that tries again only what failed in `job`: the sources those items are under
/// (the shown ones too), each item with where it was going. `None` when there is nothing to
/// try, or not all of it is known.
fn only_failed(job: &Job) -> Option<(Spec, Info)> {
    let failed = job.files.failed(job.view.progress.errors);
    if job.view.state != State::Done || failed.is_empty() {
        return None;
    }
    let (mut spec, mut info) = (job.spec.clone(), job.view.info.clone());
    let mut tops: Vec<u32> = failed.iter().map(|f| f.top).collect();
    tops.sort_unstable();
    tops.dedup();
    if tops.last().is_some_and(|t| *t as usize >= job.spec.sources.len()) {
        return None;
    }
    spec.sources = tops.iter().map(|&t| job.spec.sources[t as usize].clone()).collect();
    if info.sources.len() == job.spec.sources.len() {
        info.sources = tops.iter().map(|&t| job.view.info.sources[t as usize].clone()).collect();
    }
    spec.retry = Vec::new();
    if !matches!(spec.op, Op::Delete | Op::Perms) {
        for f in failed {
            let mut f = f.clone();
            f.top = tops.binary_search(&f.top).ok()? as u32;
            spec.retry.push(f);
        }
    }
    Some((spec, info))
}

/// Past [`MAX_KEPT`] files over all jobs, the oldest finished ones lose their list.
fn trim_lists(list: &mut VecDeque<Job>) {
    let mut kept: usize = list.iter().map(|j| j.files.len()).sum();
    while kept > MAX_KEPT {
        let Some(job) = list.iter_mut().filter(|j| j.view.state.finished() && !j.files.is_empty()).min_by_key(|j| j.view.finished) else { return };
        kept -= job.files.len();
        job.files.drop_rows();
    }
}

/// The first line of a job's task log.
fn describe_job(v: &JobView) -> String {
    let what = match v.op {
        Op::Copy => "copy",
        Op::Move => "move",
        Op::Delete => "delete",
        Op::Compress => "compress",
        Op::Extract => "extract",
        Op::Cleanup => "clean-up",
        Op::Sync => "sync",
        Op::Perms => "permissions of",
    };
    let first = v.info.sources.first().map(String::as_str).unwrap_or_default();
    let more = v.info.sources.len().saturating_sub(1);
    let others = if more > 0 { format!(" and {more} more") } else { String::new() };
    match &v.info.dest {
        Some(d) => format!("{what} {first}{others} to {d}"),
        None => format!("{what} {first}{others}"),
    }
}

fn prune(list: &mut VecDeque<Job>) {
    list.retain(|j| j.finished_at.is_none_or(|t| t.elapsed() < KEEP_FINISHED));
    while list.len() >= MAX_JOBS {
        match list.iter().position(|j| j.view.state.finished()) {
            Some(i) => {
                list.remove(i);
            }
            None => break,
        }
    }
}

/// A worker for `spec`, running as `user` (as the user this process is in development,
/// when rynasd is not root), with `spec` already sent.
fn start_worker(exe: &Path, user: &User, admin: bool, spec: &Spec) -> io::Result<std::process::Child> {
    // an administrator's job that writes in no share (on a server only, or written to the
    // journal before write_roots) keeps reading only
    let share_roots = (!spec.write_roots.is_empty()).then_some(&spec.write_roots[..]);
    let mut cmd = worker_command(exe, user, admin, &spec.app_roots, share_roots)?;
    if let Some(link) = LINKS.get() {
        link(user, admin, &spec.remotes, &mut cmd)?;
    }
    cmd.arg("job").stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::inherit());
    let mut child = cmd.spawn()?;
    let sent = serde_json::to_vec(spec).map_err(io::Error::other).and_then(|mut line| {
        line.push(b'\n');
        child.stdin.as_mut().ok_or_else(|| io::Error::other("no stdin"))?.write_all(&line)
    });
    if let Err(e) = sent {
        // a worker that never got its job: ended and reaped, not left as a zombie
        let _ = child.kill();
        let _ = child.wait();
        return Err(e);
    }
    Ok(child)
}

/// What a job's worker needs from rynasd for its connections beyond the spec: the sockets
/// of the MTP devices' brokers (`rynasd::mtp`), set on the command for the user (and whether
/// an administrator).
pub type Links = dyn Fn(&User, bool, &[crate::conns::Conn], &mut std::process::Command) -> io::Result<()> + Send + Sync;

static LINKS: std::sync::OnceLock<Box<Links>> = std::sync::OnceLock::new();

/// Sets [`Links`], once.
pub fn set_links(links: Box<Links>) {
    let _ = LINKS.set(links);
}

/// `cgroup.procs` of the workers' own cgroup (`rynasd::cgroup`), when rynasd could split its
/// delegated cgroup at start.
static WORKER_CGROUP: std::sync::OnceLock<std::os::fd::OwnedFd> = std::sync::OnceLock::new();

/// Every worker started from now on moves itself into the cgroup whose `cgroup.procs` this
/// is (opened for writing), before it drops its privileges. Set once.
pub fn set_worker_cgroup(procs: std::os::fd::OwnedFd) {
    let _ = WORKER_CGROUP.set(procs);
}

/// `rynas-files-worker` as `user`: an empty environment but `PATH`, moved into the workers'
/// cgroup ([`set_worker_cgroup`]) and the user's identity set between fork and exec
/// ([`crate::identity::become_raw`]). An administrator's worker writes over owners under a
/// Landlock ruleset ([`admin_fence`]): with `app_roots` (it writes in the apps' folders)
/// [`crate::caps::Powers::AppData`] and writes below those folders only; otherwise, with
/// `share_roots` (the shares' and removable drives' folders it may write in, maybe none),
/// [`crate::caps::Powers::Admin`] and writes below those only. Without either, or where the
/// kernel cannot fence, it reads only. A process that is not root (development) cannot
/// switch: the worker then runs as that process's own user, never as root.
pub fn worker_command(exe: &Path, user: &User, admin: bool, app_roots: &[PathBuf], share_roots: Option<&[PathBuf]>) -> io::Result<std::process::Command> {
    let mut cmd = std::process::Command::new(exe);
    cmd.env_clear().env("PATH", "/usr/bin:/bin").env("LANG", "C.UTF-8").current_dir("/");
    if let Some(procs) = WORKER_CGROUP.get() {
        let fd = std::os::fd::AsRawFd::as_raw_fd(procs);
        // SAFETY: one write(2) between fork and exec, still privileged (registered before the
        // identity change). "0" moves the writing process; a failure leaves the worker in
        // rynasd's cgroup, as without the split.
        unsafe {
            cmd.pre_exec(move || {
                libc::write(fd, b"0".as_ptr().cast(), 1);
                Ok(())
            });
        }
    }
    // SAFETY: plain getter
    if unsafe { libc::geteuid() } == 0 {
        if user.uid == 0 {
            return Err(io::Error::other("the file manager never runs as root"));
        }
        let (powers, fence) = if admin { admin_fence(app_roots, share_roots) } else { (crate::caps::Powers::None, None) };
        let groups = user.groups.clone();
        let (uid, gid) = (user.uid, user.gid);
        // SAFETY: only system calls between fork and exec (become_raw allocates nothing)
        unsafe {
            cmd.pre_exec(move || crate::identity::become_raw(uid, gid, &groups, powers));
        }
        // after the identity change (no_new_privs is set by then): writes below the fenced
        // folders only, whatever the capabilities say
        if let Some(rules) = fence {
            rules.apply_owned(&mut cmd);
        }
    }
    Ok(cmd)
}

/// What an administrator's worker keeps, and the Landlock ruleset it runs under
/// ([`admin_level`]); [`crate::caps::Powers::Read`] and no ruleset when the kernel's
/// Landlock cannot fence every write (no Landlock, or an ABI without truncate control:
/// [`crate::landlock::APP_POWERS_ABI`]) or the ruleset cannot be made: the powers to write
/// over owners are never handed out unfenced.
fn admin_fence(app_roots: &[PathBuf], share_roots: Option<&[PathBuf]>) -> (crate::caps::Powers, Option<crate::landlock::Ruleset>) {
    use crate::caps::Powers;
    static TOLD: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    let (powers, dirs) = admin_level(app_roots, share_roots);
    if powers == Powers::Read {
        return (powers, None);
    }
    if let Err(why) = crate::landlock::app_powers_ready() {
        if powers == Powers::AppData {
            eprintln!("rynasd: {why}");
        } else if !TOLD.swap(true, std::sync::atomic::Ordering::Relaxed) {
            // said once: every request of an administrator comes here
            eprintln!(
                "rynasd: administrators write as themselves in the file manager: writing over permissions needs Landlock ABI {} or later (Linux 6.2)",
                crate::landlock::APP_POWERS_ABI
            );
        }
        return (Powers::Read, None);
    }
    match crate::landlock::writes_below_all(&dirs) {
        Some(rules) => (powers, Some(rules)),
        None => {
            eprintln!("rynasd: no Landlock ruleset for the folders an administrator's worker writes in: it reads only");
            (Powers::Read, None)
        }
    }
}

/// The level of an administrator's worker and the folders it may write in:
/// - with `app_roots`, [`crate::caps::Powers::AppData`], below those;
/// - otherwise with `share_roots` (even none: a request that only reads still asks the
///   kernel with the powers what it may do), [`crate::caps::Powers::Admin`], below those of
///   them that are real folders (a share whose volume is missing, or a link, is left out:
///   the worker's jail never follows links anyway, and one missing folder must not cost the
///   others);
/// - otherwise (a job of the journal written before `Spec::write_roots`, a job that writes
///   on a server only) [`crate::caps::Powers::Read`].
fn admin_level<'a>(app_roots: &'a [PathBuf], share_roots: Option<&'a [PathBuf]>) -> (crate::caps::Powers, Vec<&'a Path>) {
    use crate::caps::Powers;
    if !app_roots.is_empty() {
        return (Powers::AppData, app_roots.iter().map(PathBuf::as_path).collect());
    }
    match share_roots {
        Some(roots) => {
            let real = |p: &&PathBuf| std::fs::symlink_metadata(p).is_ok_and(|m| m.is_dir());
            (Powers::Admin, roots.iter().filter(real).map(PathBuf::as_path).collect())
        }
        None => (Powers::Read, Vec::new()),
    }
}

#[derive(Serialize, Deserialize)]
struct JournalEntry {
    id: u64,
    user: User,
    #[serde(default)]
    admin: bool,
    spec: Spec,
    info: Info,
    created: u64,
    /// only its clean-up is left, waiting for the phone its destination is on
    /// ([`Waiting`]): after a restart the job is not shown again, the clean-up runs
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    cleanup_only: bool,
}

/// Marks the journal entry `id` as a clean-up only ([`JournalEntry::cleanup_only`]).
fn journal_cleanup_only(dir: &Path, id: u64) {
    let path = journal_path(dir, id);
    let Some(mut entry) = std::fs::read(&path).ok().and_then(|b| serde_json::from_slice::<JournalEntry>(&b).ok()) else { return };
    if !entry.cleanup_only {
        entry.cleanup_only = true;
        journal(dir, &entry);
    }
}

fn journal_path(dir: &Path, id: u64) -> PathBuf {
    dir.join(format!("{id}.json"))
}

fn journal(dir: &Path, entry: &JournalEntry) {
    // no secrets in it (`Spec::without_secrets`), still root's only: it names the user's
    // files
    if let Ok(bytes) = serde_json::to_vec(entry) {
        let _ = crate::store::write_private(&journal_path(dir, entry.id), &bytes);
    }
}

/// Whether one folder is the other or holds it.
fn overlaps(a: &str, b: &str) -> bool {
    let inside = |x: &str, y: &str| x == y || x.strip_prefix(y).is_some_and(|rest| rest.starts_with('/') || y.ends_with('/'));
    inside(a, b) || inside(b, a)
}

/// A job of the journal, as the interface shows it after a restart.
fn interrupted(e: JournalEntry, cleaning: bool, journal: &Path) -> Job {
    let view = JobView {
        id: e.id,
        op: e.spec.op,
        info: e.info,
        state: State::Queued,
        created: e.created,
        started: None,
        finished: None,
        active_ms: 0,
        progress: Progress::default(),
        conflict: None,
        errors: Vec::new(),
        msg: t!("interrupted by a restart"),
        code: CODE_INTERRUPTED.into(),
        path: String::new(),
        verify: e.spec.verify,
        limit: e.spec.limit,
        policy: e.spec.conflict,
        samples: Vec::new(),
        interrupted: true,
        cleaning,
        task_id: None,
        stalled_s: 0,
        cancelling: false,
        place: None,
        waits_for: None,
        listed: 0,
        failed: 0,
        landed: Vec::new(),
        kept: 0,
    };
    let mut job = Job {
        view,
        owner: e.user.name.clone(),
        user: e.user,
        admin: e.admin,
        spec: e.spec,
        stdin: None,
        run_since: None,
        active: Duration::ZERO,
        last_sample: None,
        start_instant: None,
        finished_at: None,
        force: false,
        cleaning,
        task: None,
        last_pct: None,
        proc: Proc::default(),
        hooks: None,
        needs: Needs::default(),
        blocked: None,
        files: FileList::default(),
        was: Vec::new(),
        was_over: false,
    };
    job.set_state(State::Failed, journal);
    job
}

pub fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Hours of samples every 250 ms, thinned as the job goes: the series stays under the
    /// cap, the oldest stretch keeps even samples (no gap of an hour after the first one),
    /// and the recent quarter stays at full resolution.
    #[test]
    fn a_long_job_keeps_its_whole_history() {
        let mut s: Vec<[u64; 5]> = Vec::new();
        for i in 0..(3 * 3600 * 4u64) {
            s.push([i * 250, i * 16_000_000, i / 400, 0, 0]);
            if s.len() > MAX_SAMPLES {
                thin_samples(&mut s);
            }
            assert!(s.len() <= MAX_SAMPLES);
        }
        assert_eq!(s[0][0], 0);
        let widest = s.windows(2).map(|w| w[1][0] - w[0][0]).max().unwrap();
        assert!(widest <= 16_000, "widest gap {widest} ms");
        assert!(s.len() > MAX_SAMPLES / 2, "{} samples", s.len());
        let tail = &s[s.len() - MAX_SAMPLES / 4..];
        assert!(tail.windows(2).all(|w| w[1][0] - w[0][0] == 250));
    }

    /// A ten-minute pause early in a long job: after hours of thinning both of its ends are
    /// still there, with nothing moved between them.
    #[test]
    fn thinning_keeps_both_ends_of_a_pause() {
        let mut s: Vec<[u64; 5]> = Vec::new();
        let (mut t, mut bytes) = (0u64, 0u64);
        for i in 0..(3 * 3600 * 4u64) {
            if i == 2000 {
                s.push([t, bytes, 0, 0, 0]);
                t += 600_000;
                s.push([t, bytes, 0, 0, 0]);
            }
            t += 250;
            bytes += 16_000_000;
            s.push([t, bytes, 0, 0, 0]);
            if s.len() > MAX_SAMPLES {
                thin_samples(&mut s);
            }
        }
        let pause = s.windows(2).find(|w| w[1][0] - w[0][0] >= 600_000).expect("the pause is still a gap");
        assert_eq!(pause[0][1], pause[1][1], "nothing moved across it");
    }

    /// A worker that ignores cancel and SIGTERM (blocked in a call that never returns):
    /// rynasd ends it with SIGKILL and the job is cancelled, not left running.
    #[test]
    fn a_worker_that_ignores_cancel_is_killed() {
        let dir = tempfile::tempdir().unwrap();
        let worker = dir.path().join("worker");
        std::fs::write(
            &worker,
            "#!/bin/sh\nread spec\ncase \"$spec\" in *'\"op\":\"cleanup\"'*) exit 0;; esac\ntrap '' TERM\nwhile read x; do :; done\n",
        )
        .unwrap();
        std::fs::set_permissions(&worker, std::fs::Permissions::from_mode(0o755)).unwrap();
        let m = Manager::new(Config { worker, journal: dir.path().join("journal"), hooks: Arc::new(NoHooks) });
        let user = crate::identity::current().expect("the test user has a passwd entry");
        let spec: Spec = serde_json::from_value(json!({ "op": "copy", "sources": [dir.path().join("a")], "dest": dir.path().join("d") })).unwrap();
        let info = Info { sources: vec!["/s/a".into()], dest: Some("/d".into()), permanent: false };
        let id = m.submit(user.clone(), false, spec, info).unwrap()["id"].as_u64().unwrap();
        assert_eq!(m.list(&user.name, 0)["jobs"][0]["state"], "running");
        let control = |action: &str| Control { id, action: action.into(), ..Default::default() };
        // pausing a worker that does not listen answers at once all the same
        assert_eq!(m.control(&user.name, control("pause")).unwrap()["ok"], true);
        let asked = Instant::now();
        assert_eq!(m.control(&user.name, control("cancel")).unwrap()["ok"], true);
        let job = loop {
            let job = m.list(&user.name, 0)["jobs"][0].clone();
            if job["state"] == "cancelled" || asked.elapsed() > Duration::from_secs(10) {
                break job;
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        assert_eq!(job["state"], "cancelled", "{job}");
        assert_eq!(job["code"], CODE_CANCELLED);
        // SIGTERM was ignored: SIGKILL after the second grace period
        assert!(asked.elapsed() >= CANCEL_GRACE * 2, "{:?}", asked.elapsed());
        // the clean-up run ends; Retry is possible again
        let deadline = Instant::now() + Duration::from_secs(10);
        while m.inner.jobs.lock().unwrap()[0].cleaning && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(!m.inner.jobs.lock().unwrap()[0].cleaning);
    }

    /// A worker killed under a job (SIGKILL, a disk unplugged): the job says why when its
    /// destination is gone, offers Retry, and its temporary files are cleaned only while the
    /// destination is there; the journal goes once that is done.
    #[test]
    fn a_worker_killed_under_a_job_is_explained_and_retryable() {
        let dir = tempfile::tempdir().unwrap();
        let (seen, here, gone) = (dir.path().join("seen"), dir.path().join("here"), dir.path().join("gone"));
        std::fs::create_dir_all(&here).unwrap();
        std::fs::create_dir_all(&gone).unwrap();
        let worker = dir.path().join("worker");
        std::fs::write(
            &worker,
            format!(
                "#!/bin/sh\nread spec\ncase \"$spec\" in *'\"op\":\"cleanup\"'*) echo cleanup >> {seen}; exit 0;; esac\ncase \"$spec\" in *'/gone\"'*) mv {gone} {gone}.away;; esac\nkill -9 $$\n",
                seen = seen.display(),
                gone = gone.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&worker, std::fs::Permissions::from_mode(0o755)).unwrap();
        let journal = dir.path().join("journal");
        let m = Manager::new(Config { worker, journal: journal.clone(), hooks: Arc::new(NoHooks) });
        let user = crate::identity::current().expect("the test user has a passwd entry");
        let run = |dest: &Path| {
            let spec: Spec = serde_json::from_value(json!({ "op": "copy", "sources": [dir.path().join("a")], "dest": dest })).unwrap();
            let info = Info { sources: vec!["/s/a".into()], dest: Some("/d".into()), permanent: false };
            let id = m.submit(user.clone(), false, spec, info).unwrap()["id"].as_u64().unwrap();
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                let jobs = m.list(&user.name, 0)["jobs"].as_array().unwrap().clone();
                let job = jobs.into_iter().find(|j| j["id"] == id).unwrap();
                if (job["state"] == "failed" && job["cleaning"].is_null()) || Instant::now() > deadline {
                    break (id, job);
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        };
        // the destination still there: "stopped", Retry, cleaned, the journal gone
        let (id, job) = run(&here);
        assert_eq!(job["code"], CODE_STOPPED, "{job}");
        assert_eq!(job["interrupted"], true);
        assert_eq!(std::fs::read_to_string(&seen).unwrap_or_default().lines().count(), 1, "one clean-up run");
        assert!(!journal_path(&journal, id).exists());
        // the destination gone (unplugged): said so, Retry, nothing cleaned now
        let (id, job) = run(&gone);
        assert_eq!(job["code"], CODE_DEST_GONE, "{job}");
        assert_eq!(job["interrupted"], true);
        assert_eq!(std::fs::read_to_string(&seen).unwrap_or_default().lines().count(), 1, "no clean-up while it is gone");
        assert!(!journal_path(&journal, id).exists());
    }

    /// The clean-up of a job on a phone that is not plugged in is kept, not dropped with the
    /// temporary files left on the phone: its journal entry becomes a clean-up only (after a
    /// restart the job is not shown again), Retry and Dismiss stay possible, and it runs once
    /// that phone is ready.
    #[test]
    fn a_clean_up_on_a_phone_away_waits_for_it() {
        let dir = tempfile::tempdir().unwrap();
        let (seen, ready) = (dir.path().join("seen"), dir.path().join("ready"));
        // the worker's end when it cannot reach the phone
        let away = serde_json::to_string(&Event::Done { status: Status::Failed, msg: "cannot connect".into(), code: error_codes::REMOTE_UNREACHABLE.into(), path: String::new() }).unwrap();
        let worker = dir.path().join("worker");
        std::fs::write(&worker, format!("#!/bin/sh\nread spec\nif [ -e {ready} ]; then echo cleanup >> {seen}; else echo '{away}'; fi\n", ready = ready.display(), seen = seen.display())).unwrap();
        std::fs::set_permissions(&worker, std::fs::Permissions::from_mode(0o755)).unwrap();
        let journal_dir = dir.path().join("journal");
        std::fs::create_dir_all(&journal_dir).unwrap();
        let user = crate::identity::current().expect("the test user has a passwd entry");
        let spec: Spec = serde_json::from_value(json!({ "op": "copy", "sources": [dir.path().join("a")], "dest": "/:mtp-1/Internal/DCIM", "remotes": [{ "id": "mtp-1", "name": "Phone", "kind": "mtp", "host": "usb" }] })).unwrap();
        assert_eq!(phone_of(&spec).as_deref(), Some("mtp-1"));
        let info = Info { sources: vec!["/s/a".into()], dest: Some("Phone/Internal/DCIM".into()), permanent: false };
        journal(&journal_dir, &JournalEntry { id: 7, user: user.clone(), admin: false, spec, info, created: 1, cleanup_only: false });
        let start = || {
            let m = Manager::new(Config { worker: worker.clone(), journal: journal_dir.clone(), hooks: Arc::new(NoHooks) });
            let deadline = Instant::now() + Duration::from_secs(10);
            while m.inner.waiting.lock().unwrap().is_empty() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(20));
            }
            assert_eq!(m.inner.waiting.lock().unwrap().len(), 1, "waits for the phone");
            m
        };
        let m = start();
        assert!(!m.inner.jobs.lock().unwrap()[0].cleaning, "Retry and Dismiss stay possible");
        let entry: JournalEntry = serde_json::from_slice(&std::fs::read(journal_path(&journal_dir, 7)).unwrap()).unwrap();
        assert!(entry.cleanup_only);
        // another phone ready: nothing runs
        m.devices_ready(&["mtp-2".into()]);
        assert!(!seen.exists() && m.inner.waiting.lock().unwrap().len() == 1);
        // a restart meanwhile: the job is not shown again, its clean-up waits again
        let m = start();
        assert!(m.list(&user.name, 0)["jobs"].as_array().is_none_or(|a| a.is_empty()));
        // the phone ready: cleaned once, the entry gone
        std::fs::write(&ready, "").unwrap();
        m.devices_ready(&["mtp-1".into()]);
        assert_eq!(std::fs::read_to_string(&seen).unwrap_or_default().lines().count(), 1);
        assert!(m.inner.waiting.lock().unwrap().is_empty());
        assert!(!journal_path(&journal_dir, 7).exists());
    }

    /// The same with the real worker (`RYNAS_TEST_WORKER=…/rynas-files-worker cargo test --
    /// --ignored killed_real`): a copy killed with SIGKILL leaves no temporary file when its
    /// destination is still there; killed while its destination is away (a disk unplugged),
    /// Retry once it is back copies the file again, whole.
    #[test]
    #[ignore = "needs the worker binary in RYNAS_TEST_WORKER"]
    fn killed_real_worker_cleans_up_and_retries() {
        let worker = PathBuf::from(std::env::var("RYNAS_TEST_WORKER").expect("RYNAS_TEST_WORKER"));
        let dir = tempfile::tempdir().unwrap();
        let (src, dest) = (dir.path().join("src"), dir.path().join("dest"));
        std::fs::create_dir_all(&src).unwrap();
        std::fs::create_dir_all(&dest).unwrap();
        let data: Vec<u8> = (0..6_000_000u32).map(|i| (i % 251) as u8).collect();
        std::fs::write(src.join("big"), &data).unwrap();
        let m = Manager::new(Config { worker, journal: dir.path().join("journal"), hooks: Arc::new(NoHooks) });
        let user = crate::identity::current().unwrap();
        let roots = [dir.path().to_path_buf()];
        let spec: Spec = serde_json::from_value(json!({ "op": "copy", "sources": [src.join("big")], "dest": &dest, "limit": 1_000_000, "roots": roots, "write_roots": roots })).unwrap();
        let info = Info { sources: vec!["/s/big".into()], dest: Some("/d".into()), permanent: false };
        let part = dest.join(".big.rynas-part");
        let wait = |what: &dyn Fn() -> bool| {
            let deadline = Instant::now() + Duration::from_secs(30);
            while !what() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(50));
            }
            assert!(what(), "timed out");
        };
        let job = |id: u64| m.list(&user.name, 0)["jobs"].as_array().unwrap().iter().find(|j| j["id"] == id).cloned().unwrap();
        let kill = |id: u64| m.inner.jobs.lock().unwrap().iter().find(|j| j.view.id == id).unwrap().proc.signal(libc::SIGKILL);
        // 1. killed with its destination there: the temporary file goes
        let id = m.submit(user.clone(), false, spec.clone(), info.clone()).unwrap()["id"].as_u64().unwrap();
        wait(&|| part.exists());
        kill(id);
        wait(&|| job(id)["state"] == "failed" && job(id)["cleaning"].is_null());
        assert_eq!(job(id)["code"], CODE_STOPPED);
        assert_eq!(job(id)["interrupted"], true);
        assert!(!part.exists(), "cleaned");
        assert!(!dest.join("big").exists());
        // 2. killed with its destination away, Retry once it is back
        let id = m.submit(user.clone(), false, spec, info).unwrap()["id"].as_u64().unwrap();
        wait(&|| part.exists());
        let away = dir.path().join("dest.away");
        std::fs::rename(&dest, &away).unwrap();
        kill(id);
        wait(&|| job(id)["state"] == "failed");
        assert_eq!(job(id)["code"], CODE_DEST_GONE, "{}", job(id));
        assert!(job(id)["cleaning"].is_null());
        std::fs::rename(&away, &dest).unwrap();
        let control = Control { id, action: "retry".into(), ..Default::default() };
        let next = m.control(&user.name, control).unwrap()["id"].as_u64().unwrap();
        wait(&|| job(next)["state"] == "done");
        assert_eq!(std::fs::read(dest.join("big")).unwrap(), data, "copied again, whole");
        assert!(!part.exists());
    }

    /// Five files of 60 MB skipped and one copied at 8 MiB/s with the real worker
    /// (`RYNAS_TEST_WORKER`): the job's view goes to `RYNAS_TEST_OUT` for the interface's speed
    /// figures (the skipped bytes are `bytes_free`, the 5th number of every sample).
    #[test]
    #[ignore = "needs the worker binary in RYNAS_TEST_WORKER"]
    fn skipped_files_are_not_speed() {
        let worker = PathBuf::from(std::env::var("RYNAS_TEST_WORKER").expect("RYNAS_TEST_WORKER"));
        // on disk: 420 MB do not belong in a RAM /tmp
        let base = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target");
        let dir = tempfile::tempdir_in(&base).unwrap();
        // the destination on another filesystem: no reflink clone, the data really moves
        let other = tempfile::tempdir().unwrap();
        let (src, dest) = (dir.path().join("src"), other.path().join("dest"));
        std::fs::create_dir_all(&src).unwrap();
        std::fs::create_dir_all(&dest).unwrap();
        let data: Vec<u8> = (0..60_000_000u32).map(|i| (i % 251) as u8).collect();
        let mut sources = Vec::new();
        for n in 0..6 {
            let name = format!("f{n}");
            std::fs::write(src.join(&name), &data).unwrap();
            if n < 5 {
                std::fs::write(dest.join(&name), &data).unwrap();
            }
            sources.push(src.join(name));
        }
        let m = Manager::new(Config { worker, journal: dir.path().join("journal"), hooks: Arc::new(NoHooks) });
        let user = crate::identity::current().unwrap();
        let roots = [dir.path().to_path_buf(), other.path().to_path_buf()];
        let spec: Spec = serde_json::from_value(json!({ "op": "copy", "sources": sources, "dest": &dest, "conflict": "skip", "limit": 8 << 20, "roots": roots, "write_roots": roots })).unwrap();
        let info = Info { sources: vec!["/s/f0".into()], dest: Some("/d".into()), permanent: false };
        let id = m.submit(user.clone(), false, spec, info).unwrap()["id"].as_u64().unwrap();
        let deadline = Instant::now() + Duration::from_secs(60);
        let job = loop {
            let job = m.list(&user.name, 0)["jobs"].as_array().unwrap().iter().find(|j| j["id"] == id).cloned().unwrap();
            if job["state"] == "done" || Instant::now() > deadline {
                break job;
            }
            std::thread::sleep(Duration::from_millis(100));
        };
        assert_eq!(job["state"], "done", "{job}");
        assert_eq!(job["progress"]["bytes_free"], 300_000_000u64);
        assert!(job["samples"].as_array().unwrap().iter().all(|s| s.as_array().unwrap().len() == 5));
        if let Ok(out) = std::env::var("RYNAS_TEST_OUT") {
            std::fs::write(out, job.to_string()).unwrap();
        }
    }

    /// The queue: what each job waits for, its order changed by hand, started at once, taken
    /// out; other users' jobs count but are not named.
    #[test]
    fn jobs_wait_their_turn_and_change_places() {
        let dir = tempfile::tempdir().unwrap();
        let worker = dir.path().join("worker");
        std::fs::write(&worker, "#!/bin/sh\nwhile read x; do case \"$x\" in *cancel*) exit 0;; esac; done\n").unwrap();
        std::fs::set_permissions(&worker, std::fs::Permissions::from_mode(0o755)).unwrap();
        let m = Manager::new(Config { worker, journal: dir.path().join("journal"), hooks: Arc::new(NoHooks) });
        let user = crate::identity::current().expect("the test user has a passwd entry");
        std::fs::create_dir_all(dir.path().join("out")).unwrap();
        let add = |who: &User, op: &str, n: u32| {
            // all from one server
            let spec: Spec = serde_json::from_value(json!({
                "op": op, "sources": [format!("/:ab/in/{n}")], "dest": dir.path().join("out"),
                "remotes": [{ "id": "ab", "name": "ab", "kind": "sftp", "host": "127.0.0.1" }],
            }))
            .unwrap();
            let info = Info { sources: vec![format!("/s/{n}")], dest: Some("/d".into()), permanent: false };
            m.submit(who.clone(), false, spec, info).unwrap()["id"].as_u64().unwrap()
        };
        let view = |id: u64| m.list(&user.name, 0)["jobs"].as_array().unwrap().iter().find(|j| j["id"] == id).cloned().unwrap();
        // 0 runs; 1, 2 and 3 wait
        let ids: Vec<u64> = (0..4).map(|n| add(&user, "copy", n)).collect();
        let act = |id: u64, action: &str, before: Option<u64>| m.control(&user.name, Control { id, action: action.into(), before, ..Default::default() }).unwrap()["ok"] == true;
        assert_eq!(view(ids[0])["state"], "running");
        assert_eq!((&view(ids[1])["state"], &view(ids[1])["waits_for"], &view(ids[3])["place"]), (&json!("queued"), &json!(ids[0]), &json!(2)));
        assert!(act(ids[3], "move", Some(ids[1])));
        assert_eq!((&view(ids[3])["place"], &view(ids[1])["place"], &view(ids[2])["place"]), (&json!(0), &json!(1), &json!(2)));
        assert!(act(ids[3], "move", None) && !act(ids[3], "move", Some(ids[0])));
        assert_eq!(view(ids[3])["place"], 2);
        // a move of what 1 copies: never before it, not even started by hand
        let taking = add(&user, "move", 1);
        assert!(m.control(&user.name, Control { id: taking, action: "move".into(), before: Some(ids[1]), ..Default::default() }).is_err());
        assert!(act(taking, "start", None));
        assert_eq!((&view(taking)["state"], &view(taking)["waits_for"]), (&json!("queued"), &json!(ids[1])));
        assert!(act(ids[2], "start", None));
        assert_eq!(view(ids[2])["state"], "running");
        // somebody else's: it counts, unnamed
        let mut other = user.clone();
        other.name = "someone-else".into();
        let theirs = add(&other, "copy", 9);
        assert_eq!(m.list(&other.name, 0)["jobs"][0]["waits_for"], 0);
        // the job and the user's whole queue
        assert!(m.control(&user.name, Control { id: ids[0], action: "cancel".into(), all: true, ..Default::default() }).is_ok());
        assert_eq!((&view(ids[1])["state"], &view(ids[3])["state"]), (&json!("cancelled"), &json!("cancelled")));
        // the other user's goes on once the way is free
        assert!(act(ids[2], "cancel", None));
        let deadline = Instant::now() + Duration::from_secs(10);
        while m.list(&other.name, 0)["jobs"][0]["state"] != "running" {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = m.control(&other.name, Control { id: theirs, action: "cancel".into(), ..Default::default() });
    }

    /// A job that waits for the items of a paused one moves no data either: those behind it
    /// for their disks alone go ahead, as they go past the paused one.
    #[test]
    fn jobs_go_past_one_that_waits_for_a_paused_one() {
        let dir = tempfile::tempdir().unwrap();
        let worker = dir.path().join("worker");
        std::fs::write(&worker, "#!/bin/sh\nwhile read x; do case \"$x\" in *cancel*) exit 0;; esac; done\n").unwrap();
        std::fs::set_permissions(&worker, std::fs::Permissions::from_mode(0o755)).unwrap();
        let m = Manager::new(Config { worker, journal: dir.path().join("journal"), hooks: Arc::new(NoHooks) });
        let user = crate::identity::current().expect("the test user has a passwd entry");
        std::fs::create_dir_all(dir.path().join("out")).unwrap();
        let add = |op: &str, n: u32| {
            let spec: Spec = serde_json::from_value(json!({
                "op": op, "sources": [format!("/:ab/in/{n}")], "dest": dir.path().join("out"),
                "remotes": [{ "id": "ab", "name": "ab", "kind": "sftp", "host": "127.0.0.1" }],
            }))
            .unwrap();
            let info = Info { sources: vec![format!("/s/{n}")], dest: Some("/d".into()), permanent: false };
            m.submit(user.clone(), false, spec, info).unwrap()["id"].as_u64().unwrap()
        };
        let view = |id: u64| m.list(&user.name, 0)["jobs"].as_array().unwrap().iter().find(|j| j["id"] == id).cloned().unwrap();
        let (paused, behind, free) = (add("copy", 0), add("move", 0), add("copy", 1));
        assert_eq!((&view(behind)["state"], &view(free)["state"]), (&json!("queued"), &json!("queued")));
        let act = |id: u64, action: &str| m.control(&user.name, Control { id, action: action.into(), ..Default::default() }).unwrap()["ok"] == true;
        assert!(act(paused, "pause"));
        assert_eq!((&view(behind)["state"], &view(behind)["waits_for"]), (&json!("queued"), &json!(paused)));
        assert_eq!(view(free)["state"], "running");
        // nothing starts in the destination of a job whose temporary files are being removed
        assert!(act(free, "cancel") && act(behind, "cancel"));
        let deadline = Instant::now() + Duration::from_secs(10);
        while view(free)["state"] != "cancelled" || !view(free)["cleaning"].is_null() {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(20));
        }
        m.inner.jobs.lock().unwrap().iter_mut().find(|j| j.view.id == behind).unwrap().cleaning = true;
        let mut list = m.inner.jobs.lock().unwrap();
        let last = list.iter_mut().find(|j| j.view.id == free).unwrap();
        last.view.state = State::Queued;
        assert!(plan(&mut list).is_empty());
        assert_eq!(list.iter().find(|j| j.view.id == free).unwrap().blocked.as_ref().map(|b| b.0), Some(behind));
        drop(list);
        assert!(act(paused, "cancel"));
    }

    /// A question asked while the user's rule for all of them was on its way is answered by
    /// it: the job shows as running. And a Retry refused leaves the job in the list.
    #[test]
    fn a_question_the_rule_answers_and_a_retry_refused() {
        let dir = tempfile::tempdir().unwrap();
        let worker = dir.path().join("worker");
        let asks = r#"{"t":"conflict","id":1,"name":"a","path":"a","source":{"size":1,"mtime":1,"dir":false},"target":{"size":1,"mtime":1,"dir":false},"rename_to":"a (1)"}"#;
        let moves = serde_json::to_string(&Event::Progress(Progress { files_done: 7, ..Default::default() })).unwrap();
        std::fs::write(&worker, format!("#!/bin/sh\nread spec\nread policy\necho '{asks}'\necho '{moves}'\nread cancel\n")).unwrap();
        std::fs::set_permissions(&worker, std::fs::Permissions::from_mode(0o755)).unwrap();
        let m = Manager::new(Config { worker, journal: dir.path().join("journal"), hooks: Arc::new(NoHooks) });
        let user = crate::identity::current().expect("the test user has a passwd entry");
        let spec: Spec = serde_json::from_value(json!({ "op": "copy", "sources": [dir.path().join("a")], "dest": dir.path().join("d") })).unwrap();
        let info = Info { sources: vec!["/s/a".into()], dest: Some("/d".into()), permanent: false };
        let id = m.submit(user.clone(), false, spec.clone(), info).unwrap()["id"].as_u64().unwrap();
        let view = || m.list(&user.name, 0)["jobs"][0].clone();
        let until = |what: &dyn Fn(&Value) -> bool| {
            let deadline = Instant::now() + Duration::from_secs(10);
            while !what(&view()) {
                assert!(Instant::now() < deadline, "{}", view());
                std::thread::sleep(Duration::from_millis(20));
            }
        };
        assert_eq!(m.control(&user.name, Control { id, action: "policy".into(), policy: Some(Policy::Skip), ..Default::default() }).unwrap()["ok"], true);
        until(&|j| j["progress"]["files_done"] == 7);
        assert_eq!((&view()["state"], view()["conflict"].is_null()), (&json!("running"), true));
        m.control(&user.name, Control { id, action: "cancel".into(), ..Default::default() }).unwrap();
        until(&|j| j["state"] == "cancelled" && j["cleaning"].is_null());
        // a clean-up that runs in its destination: refused, and still there
        m.inner.waiting.lock().unwrap().push(Waiting { id: 1, user: user.clone(), admin: false, clean: Spec { dest: Some("/d".into()), ..spec }, device: "mtp-x".into(), running: true });
        m.inner.jobs.lock().unwrap()[0].spec.dest = Some("/d".into());
        assert!(m.control(&user.name, Control { id, action: "retry".into(), ..Default::default() }).is_err());
        assert_eq!((&view()["id"], &view()["state"]), (&json!(id), &json!("cancelled")));
    }

    /// The PCs' folders as they are when a job starts: an administrator's job always gets
    /// them fresh (a stale list from the journal or a retry is replaced), anyone else's none.
    #[test]
    fn administrators_jobs_start_with_todays_pc_folders() {
        struct Pc(PathBuf);
        impl Hooks for Pc {
            fn job_started(&self, _: &str, _: &str) -> Option<Box<dyn JobTask>> {
                None
            }
            fn pc_roots(&self) -> Vec<crate::confine::PcRoot> {
                vec![crate::confine::PcRoot { path: self.0.clone(), dev: 1, ino: 2 }]
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let worker = dir.path().join("worker");
        let seen = dir.path().join("seen");
        std::fs::write(&worker, format!("#!/bin/sh\nread spec\necho \"$spec\" >> {}\n", seen.display())).unwrap();
        std::fs::set_permissions(&worker, std::fs::Permissions::from_mode(0o755)).unwrap();
        let m = Manager::new(Config { worker, journal: dir.path().join("journal"), hooks: Arc::new(Pc(PathBuf::from("/srv/vol1/pcs/today"))) });
        let user = crate::identity::current().expect("the test user has a passwd entry");
        let info = || Info { sources: vec!["/s/a".into()], dest: Some("/d".into()), permanent: false };
        // a stale list, as a journaled job or a retry would carry it
        let mut spec: Spec = serde_json::from_value(json!({ "op": "copy", "sources": [dir.path().join("a")], "dest": dir.path().join("d") })).unwrap();
        spec.pc_roots = Some(vec![crate::confine::PcRoot { path: "/old".into(), dev: 9, ino: 9 }]);
        m.submit(user.clone(), true, spec.clone(), info()).unwrap();
        m.submit(user.clone(), false, spec, info()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        let lines = loop {
            let text = std::fs::read_to_string(&seen).unwrap_or_default();
            if text.lines().filter(|l| !l.contains("\"op\":\"cleanup\"")).count() >= 2 || Instant::now() > deadline {
                break text;
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        // the jobs themselves (each worker ends without a word: its clean-up runs after)
        let specs: Vec<Spec> = lines.lines().map(|l| serde_json::from_str::<Spec>(l).unwrap()).filter(|s| s.op != Op::Cleanup).collect();
        assert_eq!(specs.len(), 2, "{lines}");
        let admin = specs.iter().find(|s| s.pc_roots.is_some()).expect("the administrator's job is guarded");
        assert_eq!(admin.pc_roots.as_ref().unwrap()[0].path, PathBuf::from("/srv/vol1/pcs/today"));
        assert_eq!(specs.iter().filter(|s| s.pc_roots.is_none()).count(), 1, "the user's job carries none");
    }

    #[test]
    fn stalls_show_once_progress_stops() {
        let mut p = Proc::default();
        let mut progress = Progress::default();
        p.moved(&progress);
        let first = p.moved_at.unwrap();
        std::thread::sleep(Duration::from_millis(5));
        p.moved(&progress);
        assert_eq!(p.moved_at, Some(first), "nothing moved");
        progress.bytes_done = 1;
        p.moved(&progress);
        assert!(p.moved_at.unwrap() > first);
    }

    #[test]
    fn folders_overlap() {
        assert!(overlaps("/Film", "/Film"));
        assert!(overlaps("/Film", "/Film/2024"));
        assert!(overlaps("/Film/2024", "/Film"));
        assert!(!overlaps("/Film", "/Filmati"));
        assert!(!overlaps("/Film/a", "/Film/b"));
    }

    #[test]
    fn administrators_write_over_owners_only_where_fenced() {
        use crate::caps::Powers;
        let t = tempfile::tempdir().unwrap();
        let (share, drive, app) = (t.path().join("Photos"), t.path().join("usb"), t.path().join("immich"));
        for d in [&share, &drive, &app] {
            std::fs::create_dir_all(d).unwrap();
        }
        std::os::unix::fs::symlink(&share, t.path().join("link")).unwrap();
        let missing = t.path().join("gone");
        // the apps' folders take the apps' powers, whatever the shares
        let (apps, shares) = ([app.clone()], [share.clone()]);
        let (p, dirs) = admin_level(&apps, Some(&shares));
        assert_eq!((p, dirs), (Powers::AppData, vec![app.as_path()]));
        // shares and drives: real folders only, a missing one or a link left out
        let roots = [share.clone(), missing, t.path().join("link"), drive.clone()];
        let (p, dirs) = admin_level(&[], Some(&roots));
        assert_eq!((p, dirs), (Powers::Admin, vec![share.as_path(), drive.as_path()]));
        // a request that only reads: the powers, nothing to write in
        assert_eq!(admin_level(&[], Some(&[])), (Powers::Admin, vec![]));
        // a job that writes in no share (or an old journal's): reading only
        assert_eq!(admin_level(&[], None), (Powers::Read, vec![]));
    }

    #[test]
    fn an_administrators_fence_keeps_writes_in_the_shares() {
        let Some(abi) = crate::landlock::abi() else {
            eprintln!("no Landlock in this kernel: skipped");
            return;
        };
        let t = tempfile::tempdir().unwrap();
        let (share, system) = (t.path().join("Photos"), t.path().join("etc"));
        std::fs::create_dir_all(&share).unwrap();
        std::fs::create_dir_all(&system).unwrap();
        let roots = [share.clone()];
        let (powers, fence) = admin_fence(&[], Some(&roots));
        if abi < crate::landlock::APP_POWERS_ABI {
            assert_eq!(powers, crate::caps::Powers::Read);
            assert!(fence.is_none());
            return;
        }
        assert_eq!(powers, crate::caps::Powers::Admin);
        let mut cmd = std::process::Command::new("/bin/sh");
        cmd.arg("-c").arg("echo a > Photos/a; echo b > etc/b; mv Photos/a etc/a").current_dir(t.path());
        fence.unwrap().apply_owned(&mut cmd);
        let _ = cmd.output().unwrap();
        assert!(!system.join("b").exists() && !system.join("a").exists());
        // written in the share, never moved out of it
        assert!(share.join("a").exists());
    }

    #[test]
    fn percent_by_bytes_then_files() {
        let mut p = Progress { bytes_total: 200, bytes_done: 50, ..Default::default() };
        assert_eq!(percent(&p), Some(25));
        p.scanning = true;
        assert_eq!(percent(&p), None);
        let p = Progress { files_total: 4, files_done: 3, ..Default::default() };
        assert_eq!(percent(&p), Some(75));
        assert_eq!(percent(&Progress::default()), None);
    }
}
