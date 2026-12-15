//! The plug-in flow on a fake system: the drives are given by the test, a "run" is a task
//! that prepares its drive, waits for the test's verdict (or its cancel) and ends, as
//! `spawn_run` + `run_job` do.

use std::collections::{BTreeSet, HashMap};
use std::sync::{Mutex, Weak};
use std::time::Duration;

use rynas_api_types::backup::EjectPolicy;
use rynas_api_types::removable::RemovableVolume;
use rynas_tasks::{TaskConfig, TaskManager};

use super::*;

#[derive(Default)]
struct Calls {
    started: Vec<String>,
    cancelled: Vec<String>,
    held: BTreeSet<String>,
    remounts: Vec<(String, bool)>,
    ejects: Vec<String>,
    signals: Vec<DeviceSignal>,
    events: Vec<String>,
}

struct Fake {
    root: tempfile::TempDir,
    tasks: TaskManager,
    drives: Mutex<Vec<RemovableDrive>>,
    bindings: Mutex<Vec<(String, RemovableBinding)>>,
    busy: Mutex<BTreeSet<String>>,
    eject_fails: Mutex<Option<String>>,
    calls: Mutex<Calls>,
    /// job → the verdict its run waits for
    gates: Mutex<HashMap<String, tokio::sync::oneshot::Sender<JobEnd>>>,
    usb: OnceLock<Weak<UsbJobs>>,
    me: OnceLock<Weak<Fake>>,
}

impl Fake {
    fn new() -> Arc<Self> {
        let root = tempfile::tempdir().unwrap();
        let tasks = TaskManager::new(root.path().join("tasks"), "nas", TaskConfig::default()).unwrap();
        Arc::new(Self {
            root,
            tasks,
            drives: Mutex::default(),
            bindings: Mutex::default(),
            busy: Mutex::default(),
            eject_fails: Mutex::default(),
            calls: Mutex::default(),
            gates: Mutex::default(),
            usb: OnceLock::new(),
            me: OnceLock::new(),
        })
    }

    fn calls<T>(&self, f: impl FnOnce(&Calls) -> T) -> T {
        f(&self.calls.lock().unwrap())
    }

    fn usb(&self) -> Arc<UsbJobs> {
        self.usb.get().unwrap().upgrade().unwrap()
    }

    /// The run of `job` ends with `how`.
    fn finish(&self, job: &str, how: JobEnd) {
        let tx = self.gates.lock().unwrap().remove(job).expect("a run waiting");
        let _ = tx.send(how);
    }

    /// A run of `job` as a task: prepare, wait for the verdict or the cancel, end.
    fn run(self: &Arc<Self>, job: &str) -> String {
        let b = self.bindings.lock().unwrap().iter().find(|(j, _)| j == job).unwrap().1.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.gates.lock().unwrap().insert(job.to_string(), tx);
        let (usb, job) = (self.usb(), job.to_string());
        self.tasks
            .spawn("backup.run", "rynas", move |ctx| async move {
                let mut w = Vec::new();
                let res = match usb.prepare(&job, &b, &ctx, &mut w).await {
                    Err(e) => Err(e),
                    Ok(p) => {
                        let how = tokio::select! {
                            h = rx => h.unwrap_or(JobEnd::Interrupted),
                            _ = ctx.token().cancelled() => JobEnd::Interrupted,
                        };
                        usb.end(&job, how.clone(), &ctx).await;
                        drop(p);
                        match how {
                            JobEnd::Ok => Ok(()),
                            JobEnd::Failed(e) => Err(e),
                            JobEnd::Interrupted => Err("cancelled".into()),
                        }
                    }
                };
                // as spawn_run: a run that failed early gives its drive back
                usb.end(&job, job_end(&res, &ctx), &ctx).await;
                res
            })
            .unwrap()
    }
}

impl PlugIo for Fake {
    fn plug_bindings(&self) -> Vec<(String, RemovableBinding)> {
        self.bindings.lock().unwrap().clone()
    }
    fn drives(&self) -> Vec<RemovableDrive> {
        self.drives.lock().unwrap().clone()
    }
    fn root(&self) -> PathBuf {
        self.root.path().to_path_buf()
    }
    fn state_dir(&self) -> PathBuf {
        self.root.path().join("state")
    }
    fn start(&self, job: &str) -> Result<String, Refused> {
        if self.busy.lock().unwrap().contains(job) {
            return Err(Refused::Running(format!("backup job {job} is running")));
        }
        self.calls.lock().unwrap().started.push(job.to_string());
        Ok(self.me.get().and_then(Weak::upgrade).expect("held by the test").run(job))
    }
    fn cancel(&self, task: &str) {
        self.calls.lock().unwrap().cancelled.push(task.to_string());
        let _ = self.tasks.cancel(task);
    }
    fn hold(&self, drive: &str) -> bool {
        self.calls.lock().unwrap().held.insert(drive.to_string());
        true
    }
    fn release(&self, drive: &str) {
        self.calls.lock().unwrap().held.remove(drive);
    }
    fn remount(&self, _ctx: TaskCtx, volume: String, read_only: bool) -> BoxFut<Result<bool, String>> {
        self.calls.lock().unwrap().remounts.push((volume, read_only));
        Box::pin(async { Ok(true) })
    }
    fn eject(&self, _ctx: TaskCtx, drive: String) -> BoxFut<Result<RemoveMethod, String>> {
        self.calls.lock().unwrap().ejects.push(drive);
        let r = match self.eject_fails.lock().unwrap().clone() {
            Some(e) => Err(e),
            None => Ok(RemoveMethod::PowerOff),
        };
        Box::pin(async move { r })
    }
    fn spawn(&self, f: Box<dyn FnOnce(TaskCtx) -> BoxFut<Result<(), String>> + Send>) {
        self.tasks.spawn("backup.usb-finish", "rynas", f).unwrap();
    }
    fn signal(&self, s: DeviceSignal) {
        self.calls.lock().unwrap().signals.push(s);
    }
    fn notify(&self, ev: NewEvent) {
        self.calls.lock().unwrap().events.push(ev.code);
    }
}

fn setup(bindings: Vec<(&str, RemovableBinding)>) -> (Arc<Fake>, Arc<UsbJobs>) {
    let fake = Fake::new();
    *fake.bindings.lock().unwrap() = bindings.into_iter().map(|(j, b)| (j.to_string(), b)).collect();
    fake.me.set(Arc::downgrade(&fake)).ok();
    let usb = UsbJobs::new(fake.clone());
    fake.usb.set(Arc::downgrade(&usb)).ok();
    (fake, usb)
}

fn binding(uuid: &str) -> RemovableBinding {
    RemovableBinding {
        fs_uuid: uuid.into(),
        label: "SANDISK".into(),
        run_on_plug: true,
        read_only: true,
        signals: true,
        ..Default::default()
    }
}

/// `sdc` with one FAT volume of `uuid`, mounted at `/media/SANDISK` (made below the root).
fn stick(fake: &Fake, name: &str, uuid: &str, mounted: bool) -> RemovableDrive {
    let mp = format!("/media/{name}");
    std::fs::create_dir_all(fake.root.path().join(mp.trim_start_matches('/'))).unwrap();
    RemovableDrive {
        name: name.into(),
        title: format!("Stick {name}"),
        serial: format!("SER-{name}"),
        volumes: vec![RemovableVolume {
            name: format!("{name}1"),
            uuid: Some(uuid.into()),
            fs_type: "vfat".into(),
            mount_point: mounted.then_some(mp),
            ..Default::default()
        }],
        ..Default::default()
    }
}

fn plug(fake: &Fake, usb: &Arc<UsbJobs>, drives: Vec<RemovableDrive>, arrived: &[&str], gone: &[&str]) {
    *fake.drives.lock().unwrap() = drives.clone();
    let a: Vec<String> = arrived.iter().map(|s| s.to_string()).collect();
    let g: Vec<String> = gone.iter().map(|s| s.to_string()).collect();
    usb.on_reading(&drives, &a, &g);
}

async fn until(what: &str, f: impl Fn() -> bool) {
    for _ in 0..250 {
        if f() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("never: {what}");
}

fn outcome(fake: &Fake, job: &str) -> Option<DriveOutcome> {
    read_state(&fake.state_dir(), job).last_outcome
}

#[tokio::test]
async fn plug_in_runs_once_read_only_then_ejects_and_signals() {
    let (fake, usb) = setup(vec![("photos", binding("1A2B-3C4D"))]);
    let d = stick(&fake, "sdc", "1A2B-3C4D", true);
    plug(&fake, &usb, vec![d.clone()], &["sdc"], &[]);
    until("the run prepared", || fake.gates.lock().unwrap().contains_key("photos") && fake.calls(|c| !c.signals.is_empty())).await;
    // further readings of the same drive start nothing
    plug(&fake, &usb, vec![d.clone()], &[], &[]);
    assert_eq!(fake.calls(|c| c.started.clone()), ["photos"]);
    fake.calls(|c| {
        assert_eq!(c.remounts, [("sdc1".to_string(), true)], "read-only during the run");
        assert!(c.held.contains("sdc"), "held: no eject by hand meanwhile");
        assert_eq!(c.signals, [DeviceSignal::Started]);
        assert_eq!(c.events, ["backup.usb_started"]);
    });
    fake.finish("photos", JobEnd::Ok);
    until("ejected", || fake.calls(|c| c.signals.len() == 2)).await;
    fake.calls(|c| {
        assert_eq!(c.ejects, ["sdc"]);
        assert_eq!(c.signals, [DeviceSignal::Started, DeviceSignal::Done], "success only after the eject");
        assert_eq!(c.events.last().map(String::as_str), Some("backup.usb_done"));
        assert_eq!(c.remounts.len(), 1, "an ejected drive is not made writable again");
        assert!(c.held.is_empty());
    });
    assert_eq!(outcome(&fake, "photos"), Some(DriveOutcome::Ejected));
}

#[tokio::test]
async fn failure_leaves_the_drive_mounted_and_signals_the_error() {
    let (fake, usb) = setup(vec![("photos", binding("1A2B-3C4D"))]);
    plug(&fake, &usb, vec![stick(&fake, "sdc", "1A2B-3C4D", true)], &["sdc"], &[]);
    until("the run prepared", || fake.gates.lock().unwrap().contains_key("photos")).await;
    fake.finish("photos", JobEnd::Failed("repository unreachable".into()));
    until("finished", || fake.calls(|c| c.signals.len() == 2)).await;
    fake.calls(|c| {
        assert!(c.ejects.is_empty(), "never ejected after a failure");
        assert_eq!(c.remounts, [("sdc1".to_string(), true), ("sdc1".to_string(), false)], "put back as it was");
        assert_eq!(c.signals, [DeviceSignal::Started, DeviceSignal::Failed]);
        assert_eq!(c.events.last().map(String::as_str), Some("backup.usb_failed"));
        assert!(!c.events.iter().any(|e| e == "backup.usb_done"));
    });
    let st = read_state(&fake.state_dir(), "photos");
    assert_eq!((st.last_outcome, st.note.as_str()), (Some(DriveOutcome::Failed), "repository unreachable"));
}

#[tokio::test]
async fn unplugged_during_the_run_is_interrupted() {
    let (fake, usb) = setup(vec![("photos", binding("1A2B-3C4D"))]);
    plug(&fake, &usb, vec![stick(&fake, "sdc", "1A2B-3C4D", true)], &["sdc"], &[]);
    until("the run prepared", || fake.gates.lock().unwrap().contains_key("photos") && fake.calls(|c| !c.signals.is_empty())).await;
    plug(&fake, &usb, vec![], &[], &["sdc"]);
    assert_eq!(fake.calls(|c| c.cancelled.len()), 1, "the run is cancelled");
    until("ended", || outcome(&fake, "photos").is_some()).await;
    assert_eq!(outcome(&fake, "photos"), Some(DriveOutcome::Interrupted));
    fake.calls(|c| {
        assert!(c.ejects.is_empty());
        assert_eq!(c.signals, [DeviceSignal::Started, DeviceSignal::Failed]);
        assert_eq!(c.events.last().map(String::as_str), Some("backup.usb_interrupted"));
    });
    assert!(usb.take_unplugged("photos"), "the job's status says interrupted");
    // nothing is retried until the next plug-in
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(fake.calls(|c| c.started.len()), 1);
}

#[tokio::test]
async fn a_plug_in_while_the_job_runs_is_ignored() {
    let (fake, usb) = setup(vec![("photos", binding("1A2B-3C4D"))]);
    let d = stick(&fake, "sdc", "1A2B-3C4D", true);
    *fake.drives.lock().unwrap() = vec![d.clone()];
    // a Run now joins the drive's session by itself
    fake.run("photos");
    until("the run prepared", || fake.calls(|c| !c.signals.is_empty())).await;
    plug(&fake, &usb, vec![d.clone()], &["sdc"], &[]);
    assert!(fake.calls(|c| c.started.is_empty()), "not started twice");
    assert_eq!(outcome(&fake, "photos"), Some(DriveOutcome::Ignored));
    assert!(fake.calls(|c| c.events.iter().any(|e| e == "backup.usb_ignored")));
    // the run that was going ends normally
    fake.finish("photos", JobEnd::Ok);
    until("ejected", || fake.calls(|c| c.ejects.len() == 1)).await;
    // refused by the service (already running): ignored too
    fake.busy.lock().unwrap().insert("photos".into());
    plug(&fake, &usb, vec![d], &["sdc"], &[]);
    assert_eq!(outcome(&fake, "photos"), Some(DriveOutcome::Ignored));
}

#[tokio::test]
async fn waits_for_the_mount_and_skips_clones_and_missing_folders() {
    let mut b = binding("1A2B-3C4D");
    b.drive_serial = "SER-sdc".into();
    let mut folder = binding("9999-0000");
    folder.folder = "DCIM".into();
    let (fake, usb) = setup(vec![("photos", b), ("cards", folder)]);
    // plugged, not mounted yet: nothing starts
    plug(&fake, &usb, vec![stick(&fake, "sdc", "1A2B-3C4D", false)], &["sdc"], &[]);
    assert!(fake.calls(|c| c.started.is_empty()));
    // mounted by auto-mount: the next reading starts it
    plug(&fake, &usb, vec![stick(&fake, "sdc", "1A2B-3C4D", true)], &[], &[]);
    assert_eq!(fake.calls(|c| c.started.clone()), ["photos"]);
    fake.finish("photos", JobEnd::Ok);
    until("ejected", || fake.calls(|c| c.ejects.len() == 1)).await;
    // a clone (same UUID, another serial number) is not the bound drive
    plug(&fake, &usb, vec![stick(&fake, "sdd", "1A2B-3C4D", true)], &["sdd"], &[]);
    assert_eq!(fake.calls(|c| c.started.len()), 1);
    assert_eq!(outcome(&fake, "photos"), Some(DriveOutcome::Skipped));
    // the bound folder is not on the card: no run
    plug(&fake, &usb, vec![stick(&fake, "sde", "9999-0000", true)], &["sde"], &[]);
    assert_eq!(fake.calls(|c| c.started.len()), 1);
    let st = read_state(&fake.state_dir(), "cards");
    assert_eq!(st.last_outcome, Some(DriveOutcome::Skipped));
    assert!(st.note.contains("/DCIM"), "{}", st.note);
    assert!(fake.calls(|c| c.events.iter().filter(|e| *e == "backup.usb_skipped").count() == 2));
}

#[tokio::test]
async fn a_drive_bound_twice_is_ejected_after_its_last_run() {
    let mut keep = binding("1A2B-3C4D");
    keep.signals = false;
    let (fake, usb) = setup(vec![("a", binding("1A2B-3C4D")), ("b", keep)]);
    plug(&fake, &usb, vec![stick(&fake, "sdc", "1A2B-3C4D", true)], &["sdc"], &[]);
    until("a prepared", || fake.gates.lock().unwrap().contains_key("a")).await;
    // one drive at a time: b waits for a's turn
    assert_eq!(fake.calls(|c| c.started.len()), 2);
    fake.finish("a", JobEnd::Ok);
    until("b prepared", || fake.calls(|c| c.remounts.len() == 2)).await;
    assert!(fake.calls(|c| c.ejects.is_empty()), "b still reads it");
    fake.finish("b", JobEnd::Ok);
    until("ejected", || fake.calls(|c| c.ejects.len() == 1)).await;
    assert_eq!(fake.calls(|c| c.signals.clone()), [DeviceSignal::Started, DeviceSignal::Done]);

    // an eject that fails (in use): not safe to remove, the failure signal
    let (fake, usb) = setup(vec![("a", binding("1A2B-3C4D"))]);
    *fake.eject_fails.lock().unwrap() = Some("in use by smbd".into());
    plug(&fake, &usb, vec![stick(&fake, "sdc", "1A2B-3C4D", true)], &["sdc"], &[]);
    until("a prepared", || fake.gates.lock().unwrap().contains_key("a")).await;
    fake.finish("a", JobEnd::Ok);
    until("finished", || outcome(&fake, "a").is_some()).await;
    assert_eq!(outcome(&fake, "a"), Some(DriveOutcome::NotEjected));
    fake.calls(|c| {
        assert_eq!(c.signals.last(), Some(&DeviceSignal::Failed));
        assert_eq!(c.events.last().map(String::as_str), Some("backup.usb_not_ejected"));
        assert_eq!(c.remounts.last(), Some(&("sdc1".to_string(), false)));
    });

    // eject off: done, left mounted (writable again)
    let mut never = binding("1A2B-3C4D");
    never.eject = EjectPolicy::Never;
    let (fake, usb) = setup(vec![("a", never)]);
    plug(&fake, &usb, vec![stick(&fake, "sdc", "1A2B-3C4D", true)], &["sdc"], &[]);
    until("a prepared", || fake.gates.lock().unwrap().contains_key("a")).await;
    fake.finish("a", JobEnd::Ok);
    until("finished", || outcome(&fake, "a").is_some()).await;
    assert_eq!(outcome(&fake, "a"), Some(DriveOutcome::Done));
    assert!(fake.calls(|c| c.ejects.is_empty()));
}

#[tokio::test]
async fn a_run_without_the_drive_fails_before_reading() {
    let (fake, _usb) = setup(vec![("photos", binding("1A2B-3C4D"))]);
    let id = fake.run("photos");
    let info = fake.tasks.wait(&id).await.unwrap();
    assert!(info.status.is_finished());
    assert!(fake.calls(|c| c.remounts.is_empty() && c.signals.is_empty()));
    // a drive found at rynasd's start (no arrival) starts nothing
    let (fake, usb) = setup(vec![("photos", binding("1A2B-3C4D"))]);
    plug(&fake, &usb, vec![stick(&fake, "sdc", "1A2B-3C4D", true)], &[], &[]);
    assert!(fake.calls(|c| c.started.is_empty()));
}
