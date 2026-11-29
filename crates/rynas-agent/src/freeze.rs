//! Filesystem freezes (FIFREEZE/FITHAW) that are always undone: on drop, by the watchdog at
//! the plan's limit, by the SIGINT/SIGTERM handler, and by the next start (a record per
//! frozen filesystem in `/run`, never on a frozen filesystem). From abb-agent's
//! `volume.rs` (same author, relicensed AGPL-3.0-or-later for rynas).

use std::os::fd::AsRawFd;
use std::os::unix::fs::MetadataExt;
use std::sync::atomic::{AtomicI32, Ordering};

const FIFREEZE: libc::c_ulong = 0xC004_5877;
const FITHAW: libc::c_ulong = 0xC004_5878;
const FROZEN_DIR: &str = "/run/rynas-agent/frozen";

/// Descriptors of the frozen filesystems, for the signal handler (-1: free slot).
const SLOTS: usize = 32;
static FROZEN: [AtomicI32; SLOTS] = [const { AtomicI32::new(-1) }; SLOTS];

pub struct Freeze {
    dir: std::fs::File,
    pub mount: String,
    marker: std::path::PathBuf,
    slot: Option<usize>,
}

fn thaw_fd(fd: i32) -> std::io::Result<bool> {
    let mut arg: libc::c_int = 0;
    // SAFETY: FITHAW on a directory descriptor we own
    if unsafe { libc::ioctl(fd, FITHAW as _, &mut arg) } != 0 {
        let e = std::io::Error::last_os_error();
        return if e.raw_os_error() == Some(libc::EINVAL) { Ok(false) } else { Err(e) };
    }
    Ok(true)
}

impl Freeze {
    /// Freezes the filesystem mounted at `mount`.
    pub fn new(mount: &str) -> std::io::Result<Freeze> {
        let dir = std::fs::File::open(mount)?;
        let marker = std::path::Path::new(FROZEN_DIR).join(dir.metadata()?.dev().to_string());
        std::fs::create_dir_all(FROZEN_DIR)?;
        std::fs::write(&marker, marker_text(mount, owner_of(std::process::id()).as_deref()))?;
        let mut arg: libc::c_int = 0;
        // SAFETY: FIFREEZE on a directory descriptor we own
        if unsafe { libc::ioctl(dir.as_raw_fd(), FIFREEZE as _, &mut arg) } != 0 {
            let e = std::io::Error::last_os_error();
            let _ = std::fs::remove_file(&marker);
            return Err(e);
        }
        let slot = FROZEN
            .iter()
            .position(|s| s.compare_exchange(-1, dir.as_raw_fd(), Ordering::SeqCst, Ordering::SeqCst).is_ok());
        Ok(Freeze {
            dir,
            mount: mount.to_string(),
            marker,
            slot,
        })
    }

    /// Thaws now (the watchdog); `Ok(false)` when it was not frozen any more.
    pub fn thaw(&self) -> std::io::Result<bool> {
        thaw_fd(self.dir.as_raw_fd())
    }
}

impl Drop for Freeze {
    fn drop(&mut self) {
        match self.thaw() {
            Ok(_) => {
                let _ = std::fs::remove_file(&self.marker);
            }
            Err(e) => eprintln!("thaw {}: {e}", self.mount),
        }
        if let Some(s) = self.slot {
            FROZEN[s].store(-1, Ordering::SeqCst);
        }
    }
}

/// From a signal handler: thaws everything still frozen (async-signal-safe: ioctl only).
pub fn thaw_all_from_signal() {
    for s in &FROZEN {
        let fd = s.load(Ordering::SeqCst);
        if fd >= 0 {
            let mut arg: libc::c_int = 0;
            // SAFETY: ioctl is async-signal-safe; the descriptor stays open while recorded
            unsafe { libc::ioctl(fd, FITHAW as _, &mut arg) };
        }
    }
}

/// What a marker holds: the mount point, then the run that froze it ([`owner_of`]), so that
/// another run never thaws a freeze still in progress.
fn marker_text(mount: &str, owner: Option<&str>) -> String {
    format!("{mount}\n{}\n", owner.unwrap_or_default())
}

/// A process as `<pid> <start time>` (field 22 of `/proc/<pid>/stat`, clock ticks since boot):
/// a PID used again by another process does not match. `None`: no such process.
fn owner_of(pid: u32) -> Option<String> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    owner_from_stat(pid, &stat)
}

/// [`owner_of`] from the text of `/proc/<pid>/stat` (the command name, in parentheses, may
/// hold spaces and parentheses itself: the fields are counted after the last `)`). A dead
/// process its parent has not reaped yet (state `Z`, or `X`) is none: killed, it can no
/// longer thaw what it froze.
fn owner_from_stat(pid: u32, stat: &str) -> Option<String> {
    let mut fields = stat.rsplit_once(')')?.1.split_whitespace();
    if matches!(fields.next()?, "Z" | "X") {
        return None;
    }
    let start = fields.nth(18)?;
    Some(format!("{pid} {start}"))
}

/// Whether the run that wrote a marker still lives (it thaws its own filesystems: on drop,
/// by its watchdog or its signal handler). A marker without an owner (written by an older
/// agent) has none to wait for.
fn owner_alive(text: &str) -> bool {
    let Some(owner) = text.lines().nth(1).map(str::trim).filter(|o| !o.is_empty()) else { return false };
    let Some(pid) = owner.split_whitespace().next().and_then(|p| p.parse::<u32>().ok()) else { return false };
    owner_of(pid).as_deref() == Some(owner)
}

/// Thaws what an earlier run froze and could not thaw (killed while frozen): only the
/// recorded filesystems, only when the same one is still mounted there, and never one whose
/// run still lives (a backup started in a terminal, frozen while the service starts its own):
/// that run thaws it, and its snapshot stays frozen to the end. Runs before any lock, which a
/// frozen root would block.
pub fn thaw_leftovers() {
    let Ok(entries) = std::fs::read_dir(FROZEN_DIR) else { return };
    for e in entries.flatten() {
        let marker = e.path();
        let dev = e.file_name().to_string_lossy().parse::<u64>().ok();
        let text = std::fs::read_to_string(&marker);
        if text.as_deref().is_ok_and(owner_alive) {
            continue;
        }
        let mount = text.ok().and_then(|t| t.lines().next().map(str::to_string));
        if let (Some(dev), Some(mount)) = (dev, mount)
            && let Ok(dir) = std::fs::File::open(&mount)
            && dir.metadata().is_ok_and(|m| m.dev() == dev)
        {
            match thaw_fd(dir.as_raw_fd()) {
                Ok(true) => eprintln!("{mount}: thawed (left frozen by an interrupted backup)"),
                Ok(false) => {}
                Err(e) => {
                    eprintln!("thaw {mount}: {e}");
                    continue;
                }
            }
        }
        let _ = std::fs::remove_file(&marker);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_owner_is_the_pid_and_its_start_time() {
        let stat = "4242 (rynas (agent) x) S 1 4242 4242 0 -1 4194560 100 0 0 0 1 2 0 0 20 0 1 0 987654 1000 10";
        assert_eq!(owner_from_stat(4242, stat).as_deref(), Some("4242 987654"));
        assert_eq!(owner_from_stat(1, "1 (init) S 1"), None);
        // killed and not reaped yet: no longer a live run
        for state in ["Z", "X"] {
            assert_eq!(owner_from_stat(4242, &stat.replacen(") S ", &format!(") {state} "), 1)), None, "{state}");
        }
    }

    #[test]
    fn a_marker_of_a_live_run_is_left_alone() {
        let me = owner_of(std::process::id()).unwrap();
        assert!(owner_alive(&marker_text("/", Some(&me))));
        // the same PID started at another time: another process
        let other = format!("{} 1", std::process::id());
        assert!(!owner_alive(&marker_text("/", Some(&other))));
        // an older agent's marker (the mount alone) and one without an owner: thawed
        assert!(!owner_alive("/home"));
        assert!(!owner_alive(&marker_text("/home", None)));
        assert_eq!(marker_text("/home", Some(&me)).lines().next(), Some("/home"));
    }
}
