//! Removable drives bound to jobs (issue #114, `docs/backup/plan.md` "USB drive as a
//! source"): the rules that do not touch the system, shared by today's "USB drive as a
//! source" and, later, by B4's rotating USB copies (the reverse direction).
//!
//! - [`check_binding`]: a binding as a job stores it (UUID, serial, folder…).
//! - [`locate`]: where a binding's volume is among the drives of a reading: absent, on a
//!   drive, on a drive with another serial number, or ambiguous (two volumes carry the UUID:
//!   a clone made with `dd`).
//! - [`plug_plan`]: what a drive that was just plugged in starts.
//! - [`Session`]: the runs of one plugged drive, from the first start to the last end: the
//!   drive is ejected only when every run of it ended well (and every binding asks for it),
//!   never after a failure, never while another run still reads it.
//! - [`ignores_ctime`]: filesystems whose change time and inode numbers mean nothing.

use std::collections::BTreeSet;

use rynas_api_types::backup::{EjectPolicy, RemovableBinding};
use rynas_api_types::removable::{RemovableDrive, RemovableVolume};

/// Longest folder on a drive.
const MAX_FOLDER: usize = 1024;

/// A folder on a drive, relative to its root: `/` and empty are the root (`""`); `.`/`..`
/// segments, empty segments inside and control characters are refused.
pub fn valid_folder(folder: &str) -> Result<String, String> {
    let f = folder.trim().trim_matches('/');
    if f.len() > MAX_FOLDER {
        return Err(format!("the folder on the drive is longer than {MAX_FOLDER} bytes"));
    }
    if f.chars().any(char::is_control) {
        return Err("the folder on the drive has control characters".into());
    }
    if !f.is_empty() && f.split('/').any(|s| s.is_empty() || s == "." || s == "..") {
        return Err(format!("{folder:?} is not a folder on the drive"));
    }
    Ok(f.to_string())
}

fn shown(s: &str, max: usize) -> String {
    s.trim().chars().filter(|c| !c.is_control()).take(max).collect()
}

/// Checks and tidies a binding (`BackupSource::Removable`).
pub fn check_binding(b: &mut RemovableBinding) -> Result<(), String> {
    b.fs_uuid = b.fs_uuid.trim().to_string();
    if b.fs_uuid.is_empty()
        || b.fs_uuid.len() > 64
        || !b.fs_uuid.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')
    {
        return Err(format!("invalid filesystem UUID {:?}", b.fs_uuid));
    }
    b.drive_serial = shown(&b.drive_serial, 128);
    b.label = shown(&b.label, 128);
    b.drive_title = shown(&b.drive_title, 128);
    b.fs_type = shown(&b.fs_type, 32);
    b.folder = valid_folder(&b.folder)?;
    Ok(())
}

/// The filesystem UUIDs are compared without case (`1a2b-3c4d` = `1A2B-3C4D`).
pub fn same_uuid(a: &str, b: &str) -> bool {
    !a.is_empty() && a.eq_ignore_ascii_case(b)
}

/// Filesystems without Unix metadata: no real ctime, inode numbers made up at each mount.
pub fn ignores_ctime(fs_type: &str) -> bool {
    matches!(
        fs_type,
        "vfat" | "msdos" | "fat" | "exfat" | "ntfs" | "ntfs3" | "fuseblk" | "hfsplus" | "iso9660" | "udf"
    )
}

/// The folder a run reads: `mount_point` (as seen below `root`, `/` on a real system) and
/// the binding's folder.
pub fn source_dir(root: &std::path::Path, mount_point: &str, folder: &str) -> std::path::PathBuf {
    let mut p = root.join(mount_point.trim_start_matches('/'));
    if !folder.is_empty() {
        p.push(folder);
    }
    p
}

/// Where a binding's volume is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Located {
    Absent,
    /// On `drive` (kernel names): mounted at `mount_point`, filesystem `fs_type`.
    Present {
        drive: String,
        volume: String,
        title: String,
        mount_point: Option<String>,
        fs_type: String,
    },
    /// Volumes with the UUID are plugged, none on a drive with the bound serial number.
    SerialMismatch { drive: String, title: String },
    /// More than one volume carries the UUID (and the serial, when one is bound).
    Ambiguous(usize),
}

/// Where `b`'s volume is among `drives`.
pub fn locate(b: &RemovableBinding, drives: &[RemovableDrive]) -> Located {
    let with_uuid: Vec<(&RemovableDrive, &RemovableVolume)> = drives
        .iter()
        .flat_map(|d| d.volumes.iter().map(move |v| (d, v)))
        .filter(|(_, v)| v.uuid.as_deref().is_some_and(|u| same_uuid(u, &b.fs_uuid)))
        .collect();
    let Some(first) = with_uuid.first() else {
        return Located::Absent;
    };
    let matching: Vec<_> = with_uuid
        .iter()
        .filter(|(d, _)| b.drive_serial.is_empty() || d.serial == b.drive_serial)
        .collect();
    match matching.as_slice() {
        [] => Located::SerialMismatch {
            drive: first.0.name.clone(),
            title: first.0.title.clone(),
        },
        [(d, v)] => Located::Present {
            drive: d.name.clone(),
            volume: v.name.clone(),
            title: d.title.clone(),
            mount_point: v.mount_point.clone(),
            fs_type: v.mounted_fs().to_string(),
        },
        many => Located::Ambiguous(many.len()),
    }
}

/// What a drive plugged in does for one bound job.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlugStep {
    /// Mounted: run the job, reading `mount_point`.
    Start { job: String, volume: String, mount_point: String },
    /// Not mounted yet (auto-mount working, a LUKS volume to unlock): wait for it.
    Wait { job: String },
    /// Not run: why (English).
    Skip { job: String, reason: String },
}

/// For the drive `drive` that was just plugged in (or is still waited on): what each enabled
/// job bound to one of its volumes does. `bindings`: `(job, binding)` of the enabled jobs
/// that run on plug-in.
pub fn plug_plan(drive: &str, bindings: &[(String, RemovableBinding)], drives: &[RemovableDrive]) -> Vec<PlugStep> {
    let Some(d) = drives.iter().find(|d| d.name == drive) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for (job, b) in bindings {
        let here = d
            .volumes
            .iter()
            .any(|v| v.uuid.as_deref().is_some_and(|u| same_uuid(u, &b.fs_uuid)));
        if !here {
            continue;
        }
        let job = job.clone();
        out.push(match locate(b, drives) {
            Located::Present { drive: on, volume, mount_point, .. } if on == drive => match mount_point {
                Some(mount_point) => PlugStep::Start { job, volume, mount_point },
                None => PlugStep::Wait { job },
            },
            // the volume with the bound serial is on another drive: this one is a clone
            Located::Present { .. } | Located::SerialMismatch { .. } => PlugStep::Skip {
                job,
                reason: format!(
                    "{} carries the filesystem {} but is not the drive bound to the job (serial number {})",
                    d.title, b.fs_uuid, b.drive_serial
                ),
            },
            Located::Ambiguous(n) => PlugStep::Skip {
                job,
                reason: format!(
                    "{n} plugged volumes carry the filesystem {}: copies of one drive; unplug all but one",
                    b.fs_uuid
                ),
            },
            Located::Absent => PlugStep::Wait { job },
        });
    }
    out
}

/// How one run of a drive's session ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JobEnd {
    Ok,
    Failed(String),
    /// Cancelled, or the drive went away.
    Interrupted,
}

/// What the end of a session does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Finish {
    /// Every run ended well and every binding asks for it: remove the drive safely, then the
    /// success signal (the failure one if the removal fails).
    Eject,
    /// Leave the drive mounted (put back as it was before the runs): `ok` every run ended
    /// well (an eject policy kept it), else the failure signal.
    Leave { ok: bool },
    /// The drive was unplugged during a run: the failure signal, nothing to put back.
    Gone,
}

/// The runs of one plugged drive.
#[derive(Debug, Clone, Default)]
pub struct Session {
    /// The drive's title (vendor and model) for the notifications.
    pub title: String,
    /// Jobs whose run is announced or running.
    pending: BTreeSet<String>,
    ends: Vec<(String, JobEnd)>,
    /// Every binding joined so far asks for the eject.
    eject: bool,
    /// Some binding wants the buzzer and LED.
    pub signals: bool,
    /// The drive went away during the session.
    pub unplugged: bool,
    /// Volumes this session made read-only (put back read-write when it leaves the drive
    /// mounted).
    pub remounted: BTreeSet<String>,
    started: bool,
}

impl Session {
    pub fn new(title: impl Into<String>) -> Self {
        Self {
            title: title.into(),
            eject: true,
            ..Default::default()
        }
    }

    /// `job` (bound by `b`) will run on the drive: the drive stays until it ends.
    pub fn announce(&mut self, job: &str, b: &RemovableBinding) {
        self.pending.insert(job.to_string());
        self.eject &= b.eject == EjectPolicy::OnSuccess;
        self.signals |= b.signals;
    }

    /// `job` was announced but did not start (refused, already running).
    pub fn withdraw(&mut self, job: &str) -> Option<Finish> {
        self.pending.remove(job);
        self.finish_if_done()
    }

    /// A run begins reading: `true` the first time (the start signal).
    pub fn begin(&mut self) -> bool {
        !std::mem::replace(&mut self.started, true)
    }

    pub fn is_pending(&self, job: &str) -> bool {
        self.pending.contains(job)
    }

    pub fn pending(&self) -> impl Iterator<Item = &String> {
        self.pending.iter()
    }

    /// `job`'s run ended: what to do when it was the last.
    pub fn end(&mut self, job: &str, how: JobEnd) -> Option<Finish> {
        if !self.pending.remove(job) {
            return None;
        }
        self.ends.push((job.to_string(), how));
        self.finish_if_done()
    }

    /// The runs that ended, in order.
    pub fn ends(&self) -> &[(String, JobEnd)] {
        &self.ends
    }

    fn finish_if_done(&self) -> Option<Finish> {
        if !self.pending.is_empty() || self.ends.is_empty() {
            return None;
        }
        if self.unplugged {
            return Some(Finish::Gone);
        }
        let ok = self.ends.iter().all(|(_, e)| *e == JobEnd::Ok);
        Some(if ok && self.eject { Finish::Eject } else { Finish::Leave { ok } })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rynas_api_types::removable::RemovableVolume;

    fn vol(name: &str, uuid: &str, mp: Option<&str>) -> RemovableVolume {
        RemovableVolume {
            name: name.into(),
            uuid: Some(uuid.into()),
            fs_type: "vfat".into(),
            mount_point: mp.map(Into::into),
            ..Default::default()
        }
    }

    fn drive(name: &str, serial: &str, vols: Vec<RemovableVolume>) -> RemovableDrive {
        RemovableDrive {
            name: name.into(),
            title: format!("Stick {name}"),
            serial: serial.into(),
            volumes: vols,
            ..Default::default()
        }
    }

    fn binding(uuid: &str, serial: &str) -> RemovableBinding {
        RemovableBinding {
            fs_uuid: uuid.into(),
            drive_serial: serial.into(),
            run_on_plug: true,
            read_only: true,
            signals: true,
            ..Default::default()
        }
    }

    #[test]
    fn folders_on_the_drive() {
        assert_eq!(valid_folder(" /DCIM/100CANON/ ").unwrap(), "DCIM/100CANON");
        assert_eq!(valid_folder("/").unwrap(), "");
        assert_eq!(valid_folder("").unwrap(), "");
        for bad in ["a/../b", "./a", "a//b", "a/\u{7}"] {
            assert!(valid_folder(bad).is_err(), "{bad}");
        }
        let mut b = binding(" 1A2B-3C4D ", "");
        b.folder = "/Photos/".into();
        check_binding(&mut b).unwrap();
        assert_eq!((b.fs_uuid.as_str(), b.folder.as_str()), ("1A2B-3C4D", "Photos"));
        assert_eq!(b.as_path(), "/removable/1A2B-3C4D/Photos");
        b.fs_uuid = "../etc".into();
        assert!(check_binding(&mut b).is_err());
    }

    #[test]
    fn located_by_uuid_and_serial() {
        let drives = vec![
            drive("sdc", "S1", vec![vol("sdc1", "1A2B-3C4D", Some("/media/A"))]),
            drive("sdd", "S2", vec![vol("sdd1", "9999-0000", None)]),
        ];
        assert!(matches!(locate(&binding("1a2b-3c4d", ""), &drives), Located::Present { ref volume, .. } if volume == "sdc1"));
        assert!(matches!(locate(&binding("1A2B-3C4D", "S1"), &drives), Located::Present { .. }));
        assert!(matches!(locate(&binding("1A2B-3C4D", "OTHER"), &drives), Located::SerialMismatch { .. }));
        assert_eq!(locate(&binding("FFFF-FFFF", ""), &drives), Located::Absent);
        // a clone with the same UUID: ambiguous without a serial, told apart with one
        let mut cloned = drives.clone();
        cloned.push(drive("sde", "S3", vec![vol("sde1", "1A2B-3C4D", Some("/media/A-2"))]));
        assert_eq!(locate(&binding("1A2B-3C4D", ""), &cloned), Located::Ambiguous(2));
        assert!(matches!(locate(&binding("1A2B-3C4D", "S3"), &cloned), Located::Present { ref drive, .. } if drive == "sde"));
    }

    #[test]
    fn plug_plan_starts_waits_and_skips() {
        let b = vec![
            ("photos".to_string(), binding("1A2B-3C4D", "")),
            ("docs".to_string(), binding("9999-0000", "")),
            ("other".to_string(), binding("FFFF-FFFF", "")),
        ];
        let drives = vec![drive(
            "sdc",
            "S1",
            vec![vol("sdc1", "1A2B-3C4D", Some("/media/A")), vol("sdc2", "9999-0000", None)],
        )];
        assert_eq!(
            plug_plan("sdc", &b, &drives),
            vec![
                PlugStep::Start { job: "photos".into(), volume: "sdc1".into(), mount_point: "/media/A".into() },
                PlugStep::Wait { job: "docs".into() },
            ]
        );
        // the bound serial is another drive's: a clone is skipped
        let strict = vec![("photos".to_string(), binding("1A2B-3C4D", "NOT-THIS"))];
        assert!(matches!(plug_plan("sdc", &strict, &drives)[0], PlugStep::Skip { .. }));
        assert!(plug_plan("sdz", &b, &drives).is_empty());
    }

    #[test]
    fn session_ejects_only_after_every_run_ended_well() {
        let b = binding("1A2B-3C4D", "");
        let mut s = Session::new("Stick");
        s.announce("a", &b);
        s.announce("b", &b);
        assert!(s.begin());
        assert!(!s.begin());
        assert_eq!(s.end("a", JobEnd::Ok), None, "b still reads the drive");
        assert_eq!(s.end("b", JobEnd::Ok), Some(Finish::Eject));
        assert_eq!(s.end("b", JobEnd::Ok), None, "an end of a job not running is ignored");

        let mut s = Session::new("Stick");
        s.announce("a", &b);
        s.announce("b", &b);
        s.end("a", JobEnd::Failed("boom".into()));
        assert_eq!(s.end("b", JobEnd::Ok), Some(Finish::Leave { ok: false }), "never ejected after a failure");

        let mut keep = b.clone();
        keep.eject = EjectPolicy::Never;
        let mut s = Session::new("Stick");
        s.announce("a", &keep);
        assert_eq!(s.end("a", JobEnd::Ok), Some(Finish::Leave { ok: true }));

        let mut s = Session::new("Stick");
        s.announce("a", &b);
        s.unplugged = true;
        assert_eq!(s.end("a", JobEnd::Interrupted), Some(Finish::Gone));

        // a job that did not start does not keep the drive
        let mut s = Session::new("Stick");
        s.announce("a", &b);
        s.announce("b", &b);
        assert_eq!(s.withdraw("b"), None);
        assert_eq!(s.end("a", JobEnd::Ok), Some(Finish::Eject));
        let mut s = Session::new("Stick");
        s.announce("a", &b);
        assert_eq!(s.withdraw("a"), None, "nothing ran: nothing to finish");
    }

    #[test]
    fn filesystems_without_unix_times() {
        assert!(ignores_ctime("vfat") && ignores_ctime("exfat") && ignores_ctime("ntfs3"));
        assert!(!ignores_ctime("ext4") && !ignores_ctime("btrfs") && !ignores_ctime("xfs"));
    }
}
