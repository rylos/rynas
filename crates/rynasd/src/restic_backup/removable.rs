//! Issue #114: a removable drive as the source of a backup job (`docs/backup/plan.md` "USB
//! drive as a source (issue #114)"). The rules without side effects are in
//! [`rynas_backup::removable`]; this is the part that acts.
//!
//! - **Trigger**: the removable drives watcher tells [`UsbJobs`] about every reading
//!   ([`DriveListener`]). A drive plugged in while rynasd runs arms the enabled jobs bound to
//!   one of its volumes; each starts (as the system user, like a Run now) once its volume is
//!   mounted (auto-mount, or an unlock by hand). A drive found at rynasd's start never
//!   starts anything. A job already running is not started again (outcome `ignored`).
//! - **Session**: the runs of one plugged drive ([`Session`]): the drive is held (unmount,
//!   lock and safe removal refused), its volume made read-only for the runs, the start
//!   signalled once; when the last run ended, the drive is removed safely only if every run
//!   ended well, else it stays mounted (made writable again) with the failure signal. Run
//!   now and scheduled runs of such a job join the drive's session the same way.
//! - **Queue**: one plugged drive is read at a time (several bound drives plugged together
//!   wait in order), besides the backup service's own limit of worker operations.
//! - **Unplugged during a run**: the run is cancelled and ends as interrupted; nothing is
//!   retried until the next plug-in; the packs it uploaded are reused or pruned later.
//! - **Signals**: notifications always (`backup.usb_*`), the hardware module's buzzer where
//!   there is one and the binding wants it ([`DeviceSignal`]).

use std::collections::{BTreeSet, HashMap};
use std::future::Future;
use std::path::{Path as FsPath, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex, OnceLock};

use axum::Json;
use axum::extract::{Path, Query, State};
use rynas_api_types::backup::{
    BACKUP_KEY, BackupConfig, BackupJob, BackupSource, DriveFolders, DriveOutcome, DriveRunState, DriveView,
    RemovableBinding, RemovableCandidate, RemovableSources,
};
use rynas_api_types::removable::{RemovableDrive, RemoveMethod};
use rynas_api_types::scheduler::SchedulerConfig;
use rynas_backup::removable::{self as rb, Finish, JobEnd, Located, PlugStep, Session};
use rynas_module::{DeviceFeedback, DeviceSignal};
use rynas_notify::event::{code, field, oneshot};
use rynas_notify::{NewEvent, NotifyCategory, NotifySeverity};
use rynas_scheduler::SCHEDULER_KEY;
use rynas_tasks::TaskCtx;
use serde::Deserialize;

use super::{ResticSvc, RsState, svc};
use crate::ops::{Error, Res};
use crate::protection::{blocking, invalid};
use crate::removable::{DriveListener, RemovableSvc, SYSTEM_USER};

pub type BoxFut<T> = Pin<Box<dyn Future<Output = T> + Send>>;

/// What holds a drive during its runs ([`RemovableSvc::hold_drive`]).
const HOLDER: &str = "a backup job";
/// Most sub-folders listed by the folder picker.
const FOLDERS_MAX: usize = 500;

/// Why a plug-in did not start a run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refused {
    /// The job (or another on its repository) is running.
    Running(String),
    Other(String),
}

/// What [`UsbJobs`] does to the system: the real one ([`SystemIo`]) and the tests' fake.
pub trait PlugIo: Send + Sync + 'static {
    /// The enabled, applied jobs that run when their drive is plugged in.
    fn plug_bindings(&self) -> Vec<(String, RemovableBinding)>;
    /// The drives of the last reading.
    fn drives(&self) -> Vec<RemovableDrive>;
    /// Where the mount points are (`/`; a fake tree under `--dry-system`).
    fn root(&self) -> PathBuf;
    fn state_dir(&self) -> PathBuf;
    /// Starts a run of `job` (its task id).
    fn start(&self, job: &str) -> Result<String, Refused>;
    fn cancel(&self, task: &str);
    fn hold(&self, drive: &str) -> bool;
    fn release(&self, drive: &str);
    fn remount(&self, ctx: TaskCtx, volume: String, read_only: bool) -> BoxFut<Result<bool, String>>;
    /// Whether the volume mounted at `mount_point` is read-only now (its filesystem, for
    /// every process), read from the kernel's mount table, never the last reading of the
    /// drives.
    fn mounted_read_only(&self, mount_point: &str) -> Result<bool, String>;
    fn eject(&self, ctx: TaskCtx, drive: String) -> BoxFut<Result<RemoveMethod, String>>;
    /// Runs `f` as a task of its own (the end of a session no run of which can carry it).
    fn spawn(&self, f: Box<dyn FnOnce(TaskCtx) -> BoxFut<Result<(), String>> + Send>);
    fn signal(&self, s: DeviceSignal);
    fn notify(&self, ev: NewEvent);
}

/// A run of a job on a plugged drive.
struct RunOn {
    drive: String,
    /// Its task (to cancel it when the drive goes away).
    task: Option<String>,
}

#[derive(Default)]
struct Plugs {
    /// Drives plugged in → jobs waiting for their volume to be mounted.
    armed: HashMap<String, BTreeSet<String>>,
    /// Drive → the session of its runs.
    sessions: HashMap<String, Session>,
    /// Job → the drive it reads.
    runs: HashMap<String, RunOn>,
    /// Jobs whose drive went away during their run, until their task records it.
    unplugged: BTreeSet<String>,
}

/// How a run ended, for its drive's session: a cancel (by hand, or for an unplug) is an
/// interruption.
pub fn job_end(res: &Result<(), String>, ctx: &TaskCtx) -> JobEnd {
    match res {
        Ok(()) => JobEnd::Ok,
        Err(_) if ctx.is_cancelled() => JobEnd::Interrupted,
        Err(e) => JobEnd::Failed(e.clone()),
    }
}

/// The jobs bound to removable drives.
pub struct UsbJobs {
    io: Arc<dyn PlugIo>,
    st: Mutex<Plugs>,
    /// One plugged drive read at a time.
    queue: Arc<tokio::sync::Semaphore>,
}

/// What a run reads, ready ([`UsbJobs::prepare`]); holds the drive queue's place.
pub struct Prepared {
    pub read: String,
    pub ignore_ctime: bool,
    _permit: tokio::sync::OwnedSemaphorePermit,
}

/// The job's bound drive, when its source is one.
pub fn binding_of(job: &BackupJob) -> Option<&RemovableBinding> {
    job.sources.iter().find_map(|s| match s {
        BackupSource::Removable(b) => Some(b),
        _ => None,
    })
}

fn drive_file(state_dir: &FsPath, job: &str) -> PathBuf {
    state_dir.join("backup").join(format!("{job}.drive.json"))
}

/// The kept state of a job's drive.
pub fn read_state(state_dir: &FsPath, job: &str) -> DriveRunState {
    std::fs::read(drive_file(state_dir, job))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

fn write_state(state_dir: &FsPath, job: &str, f: impl FnOnce(&mut DriveRunState)) {
    let mut s = read_state(state_dir, job);
    f(&mut s);
    let path = drive_file(state_dir, job);
    let tmp = path.with_extension("json.tmp");
    let r = std::fs::create_dir_all(state_dir.join("backup"))
        .and_then(|_| std::fs::write(&tmp, serde_json::to_vec(&s).unwrap_or_default()))
        .and_then(|_| std::fs::rename(&tmp, &path));
    if let Err(e) = r {
        tracing::warn!("backup {job}: drive state not written: {e}");
    }
}

fn now_ms() -> u64 {
    rynas_tasks::now_ms()
}

fn event(code_: &str, sev: NotifySeverity, key: String, title: String, body: String, f: &[(&str, &str)]) -> NewEvent {
    let mut ev = oneshot(NotifyCategory::Backup, sev, "backup", key, title);
    ev.body = body;
    let mut ev = code(ev, code_);
    for (k, v) in f {
        ev = field(ev, k, v);
    }
    ev
}

impl UsbJobs {
    pub fn new(io: Arc<dyn PlugIo>) -> Arc<Self> {
        Arc::new(Self {
            io,
            st: Mutex::new(Plugs::default()),
            queue: Arc::new(tokio::sync::Semaphore::new(1)),
        })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Plugs> {
        self.st.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn record(&self, job: &str, outcome: DriveOutcome, note: &str) {
        let now = now_ms();
        write_state(&self.io.state_dir(), job, |s| {
            s.last_seen_ms = Some(now);
            s.last_outcome = Some(outcome);
            s.last_outcome_ms = Some(now);
            s.note = note.chars().take(500).collect();
        });
    }

    /// A plug-in that ran nothing: kept for the job card and notified.
    fn skipped(&self, job: &str, b: &RemovableBinding, outcome: DriveOutcome, reason: &str) {
        tracing::info!("backup {job}: drive {} plugged in, not run: {reason}", b.display_name());
        self.record(job, outcome, reason);
        let (sev, c) = match outcome {
            DriveOutcome::Ignored => (NotifySeverity::Info, "backup.usb_ignored"),
            _ => (NotifySeverity::Warning, "backup.usb_skipped"),
        };
        self.io.notify(event(
            c,
            sev,
            format!("backup:usb:{job}"),
            format!("{} not backed up by {job}", b.display_name()),
            reason.to_string(),
            &[("name", job), ("drive", b.display_name()), ("reason", reason)],
        ));
    }

    /// A reading of the drives (see the module documentation).
    pub fn on_reading(self: &Arc<Self>, drives: &[RemovableDrive], arrived: &[String], gone: &[String]) {
        let bindings = self.io.plug_bindings();
        let mut cancel = Vec::new();
        let mut starts = Vec::new();
        let mut skips = Vec::new();
        {
            let mut st = self.lock();
            let Plugs { armed, sessions, runs, .. } = &mut *st;
            for g in gone {
                armed.remove(g);
                if let Some(s) = sessions.get_mut(g) {
                    s.unplugged = true;
                    cancel.extend(s.pending().filter_map(|j| runs.get(j).and_then(|r| r.task.clone())));
                }
            }
            for d in arrived {
                let jobs: BTreeSet<String> = rb::plug_plan(d, &bindings, drives)
                    .into_iter()
                    .map(|s| match s {
                        PlugStep::Start { job, .. } | PlugStep::Wait { job } | PlugStep::Skip { job, .. } => job,
                    })
                    .collect();
                if !jobs.is_empty() {
                    armed.entry(d.clone()).or_default().extend(jobs);
                }
            }
            let names: Vec<String> = armed.keys().cloned().collect();
            for drive in names {
                let Some(d) = drives.iter().find(|x| x.name == drive) else {
                    armed.remove(&drive);
                    continue;
                };
                let waiting = armed.get_mut(&drive).expect("listed");
                // a job edited or paused since the plug-in is no longer waited for
                let bs: Vec<(String, RemovableBinding)> =
                    bindings.iter().filter(|(j, _)| waiting.contains(j)).cloned().collect();
                waiting.retain(|j| bs.iter().any(|(x, _)| x == j));
                for step in rb::plug_plan(&drive, &bs, drives) {
                    match step {
                        PlugStep::Start { job, volume, mount_point } => {
                            waiting.remove(&job);
                            let b = bs.iter().find(|(j, _)| *j == job).map(|(_, b)| b.clone()).expect("bound");
                            starts.push((drive.clone(), d.title.clone(), job, b, volume, mount_point));
                        }
                        PlugStep::Wait { .. } => {}
                        PlugStep::Skip { job, reason } => {
                            waiting.remove(&job);
                            let b = bs.iter().find(|(j, _)| *j == job).map(|(_, b)| b.clone()).expect("bound");
                            skips.push((job, b, reason));
                        }
                    }
                }
                if waiting.is_empty() {
                    armed.remove(&drive);
                }
            }
        }
        for t in cancel {
            self.io.cancel(&t);
        }
        for (job, b, reason) in skips {
            self.skipped(&job, &b, DriveOutcome::Skipped, &reason);
        }
        // every run of a drive is announced before the first starts: none can end (and
        // eject the drive) while another is still to start
        let root = self.io.root();
        let mut go = Vec::new();
        {
            let mut st = self.lock();
            let Plugs { sessions, runs, .. } = &mut *st;
            for (drive, title, job, b, _volume, mp) in starts {
                if !rb::source_dir(&root, &mp, &b.folder).is_dir() {
                    let reason = format!(
                        "the folder /{} is not on {}: a reformatted drive must be bound to the job again",
                        b.folder,
                        b.display_name()
                    );
                    skips_later(&mut go, job, b, DriveOutcome::Skipped, reason);
                    continue;
                }
                if runs.contains_key(&job) {
                    let reason = "plugged in while the job was already running: nothing started".to_string();
                    skips_later(&mut go, job, b, DriveOutcome::Ignored, reason);
                    continue;
                }
                sessions.entry(drive.clone()).or_insert_with(|| Session::new(title)).announce(&job, &b);
                runs.insert(job.clone(), RunOn { drive: drive.clone(), task: None });
                go.push(Go::Start { drive, job, b });
            }
        }
        for g in go {
            match g {
                Go::Skip { job, b, outcome, reason } => self.skipped(&job, &b, outcome, &reason),
                Go::Start { drive, job, b } => {
                    write_state(&self.io.state_dir(), &job, |s| s.last_seen_ms = Some(now_ms()));
                    match self.io.start(&job) {
                        Ok(task) => {
                            let mut st = self.lock();
                            if let Some(r) = st.runs.get_mut(&job)
                                && r.drive == drive
                                && r.task.is_none()
                            {
                                r.task = Some(task);
                            }
                        }
                        Err(e) => {
                            let fin = {
                                let mut st = self.lock();
                                if st.runs.get(&job).is_some_and(|r| r.drive == drive) {
                                    st.runs.remove(&job);
                                }
                                let fin = st.sessions.get_mut(&drive).and_then(|s| s.withdraw(&job));
                                let session = if fin.is_some() || st.sessions.get(&drive).is_some_and(|s| s.pending().next().is_none() && s.ends().is_empty()) {
                                    st.sessions.remove(&drive)
                                } else {
                                    None
                                };
                                fin.zip(session)
                            };
                            let (outcome, reason) = match e {
                                Refused::Running(m) => (DriveOutcome::Ignored, format!("plugged in while the job was already running: {m}")),
                                Refused::Other(m) => (DriveOutcome::Skipped, m),
                            };
                            self.skipped(&job, &b, outcome, &reason);
                            if let Some((fin, session)) = fin {
                                let me = self.clone();
                                self.io.spawn(Box::new(move |ctx| {
                                    Box::pin(async move {
                                        me.finish(drive, session, fin, &ctx).await;
                                        Ok(())
                                    })
                                }));
                            }
                        }
                    }
                }
            }
        }
    }

    /// Before a run of `job` reads its drive (inside the run's task): joins the drive's
    /// session (a Run now, a scheduled run), waits for its turn, makes the volume read-only,
    /// signals the start. An error fails the run before anything is read (also a volume that
    /// the binding wants read-only and that is not).
    pub async fn prepare(self: &Arc<Self>, job: &str, b: &RemovableBinding, ctx: &TaskCtx) -> Result<Prepared, String> {
        let name = b.display_name().to_string();
        let drive = {
            let mut st = self.lock();
            let Plugs { sessions, runs, .. } = &mut *st;
            match runs.get_mut(job) {
                Some(r) => {
                    r.task.get_or_insert_with(|| ctx.id().to_string());
                    r.drive.clone()
                }
                None => match rb::locate(b, &self.io.drives()) {
                    Located::Present { drive, title, mount_point: Some(_), .. } => {
                        sessions.entry(drive.clone()).or_insert_with(|| Session::new(title)).announce(job, b);
                        runs.insert(job.to_string(), RunOn { drive: drive.clone(), task: Some(ctx.id().to_string()) });
                        drive
                    }
                    Located::Present { mount_point: None, .. } => {
                        return Err(format!("{name} is plugged in but not mounted: mount (or unlock) it first"));
                    }
                    Located::Absent => return Err(format!("the drive {name} is not plugged in")),
                    Located::SerialMismatch { title, .. } => {
                        return Err(format!(
                            "{title} carries the filesystem {} but is not the drive bound to the job",
                            b.fs_uuid
                        ));
                    }
                    Located::Ambiguous(n) => {
                        return Err(format!("{n} plugged volumes carry the filesystem {}: unplug all but one", b.fs_uuid));
                    }
                },
            }
        };
        let permit = match self.queue.clone().try_acquire_owned() {
            Ok(p) => p,
            Err(_) => {
                ctx.log("waiting for the backup of another removable drive to finish");
                tokio::select! {
                    p = self.queue.clone().acquire_owned() => p.map_err(|e| e.to_string())?,
                    _ = ctx.token().cancelled() => return Err("cancelled".into()),
                }
            }
        };
        let (volume, mp, fs) = match rb::locate(b, &self.io.drives()) {
            Located::Present { drive: d, volume, mount_point: Some(mp), fs_type, .. } if d == drive => (volume, mp, fs_type),
            _ => return Err(format!("{name} was unplugged or unmounted before its backup began")),
        };
        if self.lock().sessions.get(&drive).is_none_or(|s| s.unplugged) {
            return Err(format!("{name} was unplugged before its backup began"));
        }
        let read = rb::source_dir(&self.io.root(), &mp, &b.folder);
        if !read.is_dir() {
            return Err(format!(
                "the folder /{} is not on {name}: a reformatted drive must be bound to the job again",
                b.folder
            ));
        }
        self.io.hold(&drive);
        if b.read_only {
            let asked = self.io.remount(ctx.clone(), volume.clone(), true).await;
            if let Ok(true) = asked
                && let Some(s) = self.lock().sessions.get_mut(&drive)
            {
                s.remounted.insert(volume.clone());
            }
            // a job that asks for a read-only source never reads a writable one: the mount
            // itself is checked (the kernel's answer, not the last reading of the drives,
            // which can be stale, nor the remount's word); otherwise the run fails here,
            // before anything is read, and its end puts the drive back as it was
            let fail = |why: &str| format!("{name} could not be made read-only: {why}; backup not started");
            match (asked, self.io.mounted_read_only(&mp)) {
                (_, Ok(true)) => ctx.log(&format!("{name} is read-only during the backup ({mp} checked)")),
                (Err(e), _) => return Err(fail(&e)),
                (Ok(_), Err(e)) => return Err(fail(&format!("its mount could not be checked ({e})"))),
                (Ok(_), Ok(false)) => return Err(fail("it is still mounted read-write")),
            }
        }
        let first = self.lock().sessions.get_mut(&drive).map(|s| (s.begin(), s.signals, s.title.clone()));
        if let Some((true, signals, title)) = first {
            if signals {
                self.io.signal(DeviceSignal::Started);
            }
            self.io.notify(event(
                "backup.usb_started",
                NotifySeverity::Info,
                format!("backup:usb:{drive}"),
                format!("Backing up {name}"),
                format!("{title}: do not unplug it until the backup is done."),
                &[("name", job), ("drive", &name)],
            ));
        }
        ctx.log(&format!("reading {} ({fs}{})", read.display(), if b.read_only { ", read-only" } else { "" }));
        Ok(Prepared {
            read: read.display().to_string(),
            ignore_ctime: rb::ignores_ctime(&fs),
            _permit: permit,
        })
    }

    /// `job`'s run no longer needs its drive (its backup step ended, or the run failed
    /// before): when it was the drive's last run, the session ends (eject or not, signal,
    /// notification). `Some(true)`: the drive was unplugged during the run. `None`: the job
    /// was not reading a drive (an end already told).
    pub async fn end(self: &Arc<Self>, job: &str, how: JobEnd, ctx: &TaskCtx) -> Option<bool> {
        let (drive, fin, unplugged) = {
            let mut st = self.lock();
            let r = st.runs.remove(job)?;
            let s = st.sessions.get_mut(&r.drive)?;
            let unplugged = s.unplugged;
            let how = if unplugged && how != JobEnd::Ok { JobEnd::Interrupted } else { how };
            let fin = s.end(job, how.clone());
            if unplugged && how != JobEnd::Ok {
                st.unplugged.insert(job.to_string());
            }
            (r.drive, fin, unplugged)
        };
        if let Some(fin) = fin {
            let session = self.lock().sessions.remove(&drive);
            if let Some(session) = session {
                self.finish(drive, session, fin, ctx).await;
            }
        }
        Some(unplugged)
    }

    /// The drive of `job` went away during its run (told once).
    pub fn take_unplugged(&self, job: &str) -> bool {
        self.lock().unplugged.remove(job)
    }

    async fn restore_mounts(&self, session: &Session, ctx: &TaskCtx) {
        for v in &session.remounted {
            if let Err(e) = self.io.remount(ctx.clone(), v.clone(), false).await {
                ctx.log(&format!("{v} stays read-only: {e}"));
            }
        }
    }

    async fn finish(&self, drive: String, session: Session, fin: Finish, ctx: &TaskCtx) {
        self.io.release(&drive);
        let jobs: Vec<String> = session.ends().iter().map(|(j, _)| j.clone()).collect();
        let jobs_text = jobs.join(", ");
        let title = session.title.clone();
        let signal = |s| {
            if session.signals {
                self.io.signal(s);
            }
        };
        let note_of = |e: &JobEnd| match e {
            JobEnd::Failed(m) => m.clone(),
            _ => String::new(),
        };
        let ev = |c: &str, sev, title_: String, body: String, error: &str| {
            event(
                c,
                sev,
                format!("backup:usb:{drive}"),
                title_,
                body,
                &[("drive", &title), ("jobs", &jobs_text), ("error", error)],
            )
        };
        match fin {
            Finish::Eject => match self.io.eject(ctx.clone(), drive.clone()).await {
                Ok(_) => {
                    for j in &jobs {
                        self.record(j, DriveOutcome::Ejected, "");
                    }
                    ctx.log(&format!("{title} backed up and removed safely: it can be unplugged"));
                    signal(DeviceSignal::Done);
                    self.io.notify(ev(
                        "backup.usb_done",
                        NotifySeverity::Info,
                        format!("{title} backed up: it can be unplugged"),
                        format!("Backed up by {jobs_text} and removed safely."),
                        "",
                    ));
                }
                Err(e) => {
                    self.restore_mounts(&session, ctx).await;
                    for j in &jobs {
                        self.record(j, DriveOutcome::NotEjected, &e);
                    }
                    ctx.log(&format!("{title} backed up, but not removed safely: {e}"));
                    signal(DeviceSignal::Failed);
                    self.io.notify(ev(
                        "backup.usb_not_ejected",
                        NotifySeverity::Warning,
                        format!("{title} backed up but not removed safely"),
                        format!("Do not unplug it yet: {e}. Remove it safely from Removable drives."),
                        &e,
                    ));
                }
            },
            Finish::Leave { ok } => {
                self.restore_mounts(&session, ctx).await;
                for (j, e) in session.ends() {
                    let outcome = if *e == JobEnd::Ok { DriveOutcome::Done } else { DriveOutcome::Failed };
                    self.record(j, outcome, &note_of(e));
                }
                if ok {
                    signal(DeviceSignal::Done);
                    self.io.notify(ev(
                        "backup.usb_done_mounted",
                        NotifySeverity::Info,
                        format!("{title} backed up"),
                        format!("Backed up by {jobs_text}. It stays mounted: remove it safely before unplugging it."),
                        "",
                    ));
                } else {
                    let errors: Vec<String> = session.ends().iter().map(|(_, e)| note_of(e)).filter(|n| !n.is_empty()).collect();
                    let errors: String = errors.join("; ").chars().take(400).collect();
                    signal(DeviceSignal::Failed);
                    self.io.notify(ev(
                        "backup.usb_failed",
                        NotifySeverity::Error,
                        format!("Backup of {title} failed"),
                        format!("The drive stays mounted; it is not safe to unplug it yet. {errors}"),
                        &errors,
                    ));
                }
            }
            Finish::Gone => {
                for (j, e) in session.ends() {
                    if *e == JobEnd::Ok {
                        self.record(j, DriveOutcome::Done, "unplugged before it was removed safely");
                    } else {
                        self.record(j, DriveOutcome::Interrupted, "the drive was unplugged during the backup");
                    }
                }
                signal(DeviceSignal::Failed);
                self.io.notify(ev(
                    "backup.usb_interrupted",
                    NotifySeverity::Warning,
                    format!("{title} was unplugged during its backup"),
                    "The backup did not finish; it runs again the next time the drive is plugged in.".into(),
                    "",
                ));
            }
        }
    }

    /// The job card's drive: plugged now, where, and the kept state.
    pub fn view(&self, job: &str, b: &RemovableBinding) -> DriveView {
        let state = read_state(&self.io.state_dir(), job);
        match rb::locate(b, &self.io.drives()) {
            Located::Present { drive, mount_point, .. } => DriveView {
                plugged: true,
                mount_point,
                device: Some(drive),
                state,
            },
            _ => DriveView { state, ..Default::default() },
        }
    }

    /// The folder a job's run reads now (the scheduler's claims): its mount point and folder.
    pub fn current_path(&self, b: &RemovableBinding) -> Result<String, String> {
        match rb::locate(b, &self.io.drives()) {
            Located::Present { mount_point: Some(mp), .. } => {
                Ok(rb::source_dir(&self.io.root(), &mp, &b.folder).display().to_string())
            }
            _ => Err(format!("the drive {} is not plugged in", b.display_name())),
        }
    }
}

/// A step decided under the lock, done after it.
enum Go {
    Start { drive: String, job: String, b: RemovableBinding },
    Skip { job: String, b: RemovableBinding, outcome: DriveOutcome, reason: String },
}

fn skips_later(go: &mut Vec<Go>, job: String, b: RemovableBinding, outcome: DriveOutcome, reason: String) {
    go.push(Go::Skip { job, b, outcome, reason });
}

/// The listener registered with the drives watcher (it needs the `Arc`).
struct Listener(Arc<UsbJobs>);

impl DriveListener for Listener {
    fn reading(&self, drives: &[RemovableDrive], arrived: &[String], gone: &[String]) {
        self.0.on_reading(drives, arrived, gone);
    }
}

// ---------------------------------------------------------------------------------------------
// the system
// ---------------------------------------------------------------------------------------------

static USB: OnceLock<Arc<UsbJobs>> = OnceLock::new();
static FEEDBACK: OnceLock<Option<Arc<dyn DeviceFeedback>>> = OnceLock::new();

/// The controller, once [`init`] ran (rynasd with removable drives and backups).
pub fn usb() -> Option<Arc<UsbJobs>> {
    USB.get().cloned()
}

/// The machine's signals (the hardware module's), given by rynasd's start.
pub fn set_feedback(f: Option<Arc<dyn DeviceFeedback>>) {
    let _ = FEEDBACK.set(f);
}

fn feedback() -> Option<Arc<dyn DeviceFeedback>> {
    FEEDBACK.get().cloned().flatten()
}

/// Whether the filesystem mounted at `mount_point` is read-only, from a mount table
/// (`/proc/self/mountinfo`): its superblock options, which every mount namespace shares, not
/// the per-mount flag (rynasd's namespace has a copy of its own of every mount; a remount in
/// the host's namespace does not change it). The last mount at that point is the visible
/// one. `None`: nothing is mounted there.
fn superblock_read_only(mountinfo: &str, mount_point: &str) -> Option<bool> {
    mountinfo.lines().rev().find_map(|line| {
        let (left, right) = line.split_once(" - ")?;
        let path = left.split(' ').nth(4)?;
        let opts = right.split(' ').nth(2)?;
        (rynas_removable::scan::decode_mount(path) == mount_point).then(|| opts.split(',').any(|o| o == "ro"))
    })
}

/// The real [`PlugIo`]: the backup and removable drives services.
pub struct SystemIo {
    removable: Arc<RemovableSvc>,
    restic: Arc<ResticSvc>,
}

impl PlugIo for SystemIo {
    fn plug_bindings(&self) -> Vec<(String, RemovableBinding)> {
        let cfg = &self.restic.prot.ops.config;
        let jobs: BackupConfig = cfg
            .applied(BACKUP_KEY)
            .ok()
            .flatten()
            .and_then(|v| serde_json::from_value(v).ok())
            .unwrap_or_default();
        let sched: SchedulerConfig = cfg
            .applied(SCHEDULER_KEY)
            .ok()
            .flatten()
            .and_then(|v| serde_json::from_value(v).ok())
            .unwrap_or_default();
        jobs.jobs
            .iter()
            .filter_map(|j| {
                let b = binding_of(j)?;
                let tid = rynas_backup::task_id_of(&j.name);
                let enabled = sched.tasks.iter().any(|t| t.id == tid && t.enabled);
                (enabled && b.run_on_plug).then(|| (j.name.clone(), b.clone()))
            })
            .collect()
    }

    fn drives(&self) -> Vec<RemovableDrive> {
        self.removable.drives()
    }

    fn root(&self) -> PathBuf {
        self.removable.svc.tree().root().to_path_buf()
    }

    fn state_dir(&self) -> PathBuf {
        self.restic.prot.state_dir.clone()
    }

    fn start(&self, job: &str) -> Result<String, Refused> {
        super::spawn_run(SYSTEM_USER, job).map_err(|e| {
            if e.1 == rynas_api_types::error_codes::BUSY {
                Refused::Running(e.2)
            } else {
                Refused::Other(e.2)
            }
        })
    }

    fn cancel(&self, task: &str) {
        if let Err(e) = self.restic.prot.ops.tasks.cancel(task) {
            tracing::debug!("cancel {task}: {e}");
        }
    }

    fn hold(&self, drive: &str) -> bool {
        self.removable.hold_drive(drive, HOLDER)
    }

    fn release(&self, drive: &str) {
        self.removable.release_drive(drive, HOLDER);
    }

    fn remount(&self, ctx: TaskCtx, volume: String, read_only: bool) -> BoxFut<Result<bool, String>> {
        let r = self.removable.clone();
        Box::pin(async move { crate::removable::remount_for(&r, ctx, &volume, read_only).await })
    }

    fn mounted_read_only(&self, mount_point: &str) -> Result<bool, String> {
        // --dry-system only logs the remount: the fake tree's mounts stay as they were
        if self.restic.dry {
            return Ok(true);
        }
        let table = std::fs::read_to_string(self.root().join("proc/self/mountinfo")).map_err(|e| format!("the mount table: {e}"))?;
        superblock_read_only(&table, mount_point).ok_or_else(|| format!("{mount_point} is not mounted"))
    }

    fn eject(&self, ctx: TaskCtx, drive: String) -> BoxFut<Result<RemoveMethod, String>> {
        let r = self.removable.clone();
        Box::pin(async move { crate::removable::eject_for(&r, ctx, &drive, false).await })
    }

    fn spawn(&self, f: Box<dyn FnOnce(TaskCtx) -> BoxFut<Result<(), String>> + Send>) {
        if let Err(e) = self.restic.prot.ops.tasks.spawn("backup.usb-finish", SYSTEM_USER, f) {
            tracing::warn!("backup: the end of a drive's runs: {e}");
        }
    }

    fn signal(&self, s: DeviceSignal) {
        if let Some(f) = feedback() {
            f.device_signal(s);
        }
    }

    fn notify(&self, ev: NewEvent) {
        self.restic.prot.notifier.emit(ev);
    }
}

/// Starts the controller and registers it with the drives watcher (once).
pub fn init(removable: Arc<RemovableSvc>, restic: Arc<ResticSvc>) {
    let io = Arc::new(SystemIo { removable: removable.clone(), restic });
    let usb = UsbJobs::new(io);
    if USB.set(usb.clone()).is_ok() {
        removable.listen(Arc::new(Listener(usb)));
    }
}

// ---------------------------------------------------------------------------------------------
// the routes (administrators: rynas-web's admin reads cover /backup/)
// ---------------------------------------------------------------------------------------------

fn removable_svc(s: &ResticSvc) -> Res<Arc<RemovableSvc>> {
    s.prot.ops.removable.get().cloned().ok_or_else(|| {
        Error::new(
            axum::http::StatusCode::SERVICE_UNAVAILABLE,
            rynas_api_types::error_codes::BACKEND_UNAVAILABLE,
            "removable drives are not enabled in this rynasd".into(),
        )
    })
}

/// `GET /v1/backup/restic/removable`: the volumes of the plugged drives a job can bind.
pub(super) async fn candidates(State(st): State<RsState>) -> Res<Json<RemovableSources>> {
    let s = svc(&st)?;
    let r = removable_svc(&s)?;
    let drives = r.refresh(true).await?;
    let jobs: BackupConfig = s
        .prot
        .ops
        .config
        .applied(BACKUP_KEY)
        .ok()
        .flatten()
        .and_then(|v| serde_json::from_value(v).ok())
        .unwrap_or_default();
    let mut volumes = Vec::new();
    for d in &drives {
        for v in &d.volumes {
            let bound: Vec<String> = jobs
                .jobs
                .iter()
                .filter(|j| binding_of(j).is_some_and(|b| v.uuid.as_deref().is_some_and(|u| rb::same_uuid(u, &b.fs_uuid))))
                .map(|j| j.name.clone())
                .collect();
            volumes.push(RemovableCandidate {
                drive: d.name.clone(),
                volume: v.name.clone(),
                drive_title: d.title.clone(),
                serial: d.serial.clone(),
                label: v.display_label().unwrap_or("").to_string(),
                fs_type: v.mounted_fs().to_string(),
                size_bytes: v.size_bytes,
                fs_uuid: v.uuid.clone(),
                mount_point: v.mount_point.clone(),
                luks: v.luks && !v.unlocked,
                jobs: bound,
            });
        }
    }
    Ok(Json(RemovableSources {
        volumes,
        signals_available: feedback().is_some(),
    }))
}

#[derive(Deserialize)]
pub(super) struct FoldersQuery {
    #[serde(default)]
    path: String,
}

/// `GET /v1/backup/restic/removable/{volume}/folders?path=`: sub-folders on a mounted
/// volume, relative to its root (never through a symlink, never outside the volume).
pub(super) async fn folders(
    State(st): State<RsState>,
    Path(volume): Path<String>,
    Query(q): Query<FoldersQuery>,
) -> Res<Json<DriveFolders>> {
    let s = svc(&st)?;
    let r = removable_svc(&s)?;
    let drives = r.refresh(true).await?;
    let rel = rb::valid_folder(&q.path).map_err(invalid)?;
    let mp = drives
        .iter()
        .flat_map(|d| d.volumes.iter())
        .find(|v| v.name == volume)
        .and_then(|v| v.mount_point.clone())
        .ok_or_else(|| invalid(format!("{volume} is not a mounted removable volume")))?;
    let root = r.svc.tree().root().to_path_buf();
    blocking(&s.prot, move |_| {
        let base = rb::source_dir(&root, &mp, "");
        let mut dir = base.clone();
        // each step checked: a symlink on the drive never leads elsewhere
        for seg in rel.split('/').filter(|x| !x.is_empty()) {
            dir.push(seg);
            if !std::fs::symlink_metadata(&dir).is_ok_and(|m| m.is_dir()) {
                return Err(invalid(format!("/{rel} is not a folder on the drive")));
            }
        }
        let mut folders = Vec::new();
        let mut truncated = false;
        for e in std::fs::read_dir(&dir).map_err(|e| invalid(format!("/{rel}: {e}")))?.flatten() {
            if !e.file_type().is_ok_and(|t| t.is_dir()) {
                continue;
            }
            let Some(n) = e.file_name().to_str().map(str::to_string) else { continue };
            if n.starts_with('.') || n == "System Volume Information" || n == "$RECYCLE.BIN" {
                continue;
            }
            if folders.len() >= FOLDERS_MAX {
                truncated = true;
                break;
            }
            folders.push(if rel.is_empty() { n } else { format!("{rel}/{n}") });
        }
        folders.sort_by_key(|f| f.to_lowercase());
        Ok(DriveFolders { path: rel, folders, truncated })
    })
    .await
    .map(Json)
}

#[cfg(test)]
mod tests;
