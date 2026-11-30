//! Phones, cameras and players on USB (MTP) in the file manager.
//!
//! A USB device with an MTP interface (class 6/1/1, or an interface named "MTP" as Android
//! names its vendor-class one) gets a broker: `rynas-files-worker mtp-broker`, run as
//! `nobody` with the device's `/dev/bus/usb` node opened here and handed over, which holds
//! the device's one session for every worker and has no access to files (see the worker's
//! `mtp::broker`). The device is then a connection of kind `mtp` (id `mtp-<hash of vendor,
//! product and serial>`, the same each time the phone is plugged in) for the users who may
//! use removable drives (administrators, the removable access group): listed with their
//! saved connections, and the workers of their requests and jobs that name it get a socket
//! to the broker (`RYNAS_MTP`), made here and passed to the broker on its control socket.
//! Nobody else's worker can reach a device: the sockets exist only where rynasd made them.
//!
//! Nothing runs while nothing is plugged in or out: the devices are looked at again on the
//! USB events of the system watcher ([`crate::sysevents::SysEvent::Usb`]) and when a broker
//! ends. Unplugging (or Disconnect) closes the control socket; the broker ends. A broker that
//! could not open its device, or that ended by itself while the device stays plugged in (a
//! phone that resets its USB function), is started again after [`RESTART_PAUSE`], at most
//! [`MAX_RESTARTS`] times per plug; Connect again (`mtp/connect`) gives it new tries.

use std::collections::HashMap;
use std::io::{self, BufRead};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::Duration;

use rynas_api_types::error_codes;
use rynas_files::conns::{Conn, Kind};
use serde::Serialize;
use tokio::sync::broadcast;

/// How long a burst of USB events must be quiet before the devices are read (a phone that
/// switches to file transfer goes away and comes back with its new interfaces).
const SETTLE: Duration = Duration::from_millis(800);
/// How long a broker may take to open the session before its device counts as failed.
const READY_WAIT: Duration = Duration::from_secs(30);
/// How many times a device whose broker failed or ended by itself is started again while it
/// stays plugged in; then it waits for a new plug or Connect again.
const MAX_RESTARTS: u8 = 2;
/// The pause before such a start: a phone that resets its USB function is back within it (one
/// that re-enumerates comes back as a new plug anyway).
const RESTART_PAUSE: Duration = Duration::from_secs(3);
/// How long a job's worker waits, at rynasd's start, for the devices found then to open
/// ([`MtpSvc::link_job`]): the clean-up of a job a restart cut short on a phone needs it.
const SETTLE_WAIT: Duration = Duration::from_secs(40);
/// First descriptor of the brokers' sockets in a worker.
const WORKER_FD: RawFd = 10;

/// A device as sysfs shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Found {
    /// connection id, from vendor, product and serial
    pub id: String,
    /// the id when another device plugged in tells the same vendor, product and serial (a
    /// placeholder serial many low-cost devices share): from them and the place it is in
    pub alt: String,
    /// sysfs name (`1-9`): the place it is plugged in
    pub sysname: String,
    pub busnum: u32,
    pub devnum: u32,
    /// the MTP interface's number
    pub interface: u8,
    /// maker and product from the USB descriptors, until the broker knows better
    pub label: String,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum DevState {
    /// its broker is opening the session
    Starting,
    Ready,
    /// its broker could not open it, or ended by itself (`error` says why)
    Failed,
    /// let go by a user (Disconnect): back when plugged in again, or with Connect again
    Disconnected,
}

struct Dev {
    found: Found,
    name: String,
    writable: bool,
    state: DevState,
    /// rynasd's end of the broker's control socket: dropped, the broker ends
    control: Option<Arc<OwnedFd>>,
    /// tells this start apart from a later one of the same device
    generation: u64,
    /// why it failed, an error code (`timeout`: no answer in [`READY_WAIT`];
    /// `permission_denied`: its node could not be opened; `remote_unreachable`: the broker
    /// could not open the session, or the session ended)
    error: Option<&'static str>,
    /// starts after a failure since it was plugged in ([`MAX_RESTARTS`])
    restarts: u8,
}

/// What the interface shows of a device.
#[derive(Debug, Clone, Serialize)]
pub struct DeviceView {
    pub id: String,
    pub name: String,
    pub writable: bool,
    pub state: DevState,
    /// while `failed`: why, an error code (`timeout`, `permission_denied`,
    /// `remote_unreachable`)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<&'static str>,
}

pub struct MtpSvc {
    worker: PathBuf,
    /// root below which `/sys` is read (`--hw-root`)
    root: PathBuf,
    devices: Mutex<HashMap<String, Dev>>,
    generation: std::sync::atomic::AtomicU64,
    /// the first reading of the devices is done
    scanned: AtomicBool,
    /// …and none of the devices found then is still starting: the jobs' workers stop waiting
    /// for them ([`MtpSvc::link_job`]); never set back
    settled: Mutex<bool>,
    settle: Condvar,
}

static CHANGES: OnceLock<broadcast::Sender<()>> = OnceLock::new();

/// A tick for every change of the devices (plugged in, ready, gone): the task stream sends
/// `mtp_devices` (with `?removable=1`), the file manager reads its connections again.
pub fn changes() -> broadcast::Receiver<()> {
    CHANGES.get_or_init(|| broadcast::channel(8).0).subscribe()
}

fn changed() {
    let _ = CHANGES.get_or_init(|| broadcast::channel(8).0).send(());
}

/// Event of the task stream: the MTP devices changed.
pub const EV_DEVICES: &str = "mtp_devices";

/// FNV-1a: an id that stays the same across rynas versions (std's hasher may not).
fn fnv(s: &str) -> u64 {
    s.bytes().fold(0xcbf2_9ce4_8422_2325u64, |h, b| (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3))
}

fn read(dir: &Path, attr: &str) -> String {
    std::fs::read_to_string(dir.join(attr)).map(|s| s.trim().to_string()).unwrap_or_default()
}

/// The MTP devices plugged in, from `<root>/sys/bus/usb/devices`.
pub fn scan(root: &Path) -> Vec<Found> {
    let base = root.join("sys/bus/usb/devices");
    let Ok(rd) = std::fs::read_dir(&base) else { return Vec::new() };
    let mut names: Vec<String> = rd.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
    names.sort();
    let mut out = Vec::new();
    for name in names.iter().filter(|n| !n.contains(':') && !n.starts_with("usb")) {
        let dir = base.join(name);
        let (Ok(busnum), Ok(devnum)) = (read(&dir, "busnum").parse::<u32>(), read(&dir, "devnum").parse::<u32>()) else { continue };
        let prefix = format!("{name}:");
        let interface = names.iter().filter(|n| n.starts_with(&prefix)).find_map(|n| {
            let i = base.join(n);
            let class = (read(&i, "bInterfaceClass"), read(&i, "bInterfaceSubClass"), read(&i, "bInterfaceProtocol"));
            let mtp = class == ("06".into(), "01".into(), "01".into()) || read(&i, "interface") == "MTP";
            mtp.then(|| u8::from_str_radix(&read(&i, "bInterfaceNumber"), 16).ok()).flatten()
        });
        let Some(interface) = interface else { continue };
        let (vendor, product, serial) = (read(&dir, "idVendor"), read(&dir, "idProduct"), read(&dir, "serial"));
        // without a serial the place it is plugged in tells it apart
        let key = format!("{vendor}:{product}:{}", if serial.is_empty() { name.as_str() } else { serial.as_str() });
        let (maker, model) = (read(&dir, "manufacturer"), read(&dir, "product"));
        let label = if model.is_empty() {
            if maker.is_empty() { "MTP".to_string() } else { maker }
        } else if maker.is_empty() || model.to_lowercase().contains(&maker.to_lowercase()) {
            model
        } else {
            format!("{maker} {model}")
        };
        let id = |key: &str| format!("mtp-{:012x}", fnv(key) & 0xFFFF_FFFF_FFFF);
        out.push(Found { id: id(&key), alt: id(&format!("{key}:{name}")), sysname: name.clone(), busnum, devnum, interface, label: label.replace('_', " ") });
    }
    out
}

/// The id each device of `found` takes ([`MtpSvc::sync`]): the one `known` already gives it
/// (an entry of the same id on the same bus and device number), else its own when no other
/// device plugged in holds it, else [`Found::alt`]. So a device keeps its id while it stays
/// plugged in, and two that tell the same serial both show.
fn assign_ids(found: &[Found], known: impl Fn(&str, &Found) -> bool) -> Vec<String> {
    let mut ids: Vec<Option<String>> = found.iter().map(|f| [&f.id, &f.alt].into_iter().find(|id| known(id, f)).cloned()).collect();
    for (i, f) in found.iter().enumerate() {
        if ids[i].is_none() {
            let taken = ids.iter().flatten().any(|x| *x == f.id);
            ids[i] = Some(if taken { f.alt.clone() } else { f.id.clone() });
        }
    }
    ids.into_iter().flatten().collect()
}

/// Puts `fds` at descriptors `first`, `first + 1`… of the program `cmd` starts (between fork
/// and exec, after the identity change): copied above 100 first, so no target overwrites a
/// source still to be copied. The descriptors live as long as `cmd`.
pub fn hand_over(cmd: &mut std::process::Command, fds: Vec<OwnedFd>, first: RawFd) {
    const MAX: usize = 16;
    let fds: Vec<OwnedFd> = fds.into_iter().take(MAX).collect();
    let raw: Vec<RawFd> = fds.iter().map(AsRawFd::as_raw_fd).collect();
    // SAFETY: only fcntl and dup2 between fork and exec, into a buffer on the stack
    unsafe {
        cmd.pre_exec(move || {
            let _keep = &fds;
            let mut tmp = [0 as RawFd; MAX];
            for (i, fd) in raw.iter().enumerate() {
                let t = libc::fcntl(*fd, libc::F_DUPFD_CLOEXEC, 100);
                if t < 0 {
                    return Err(io::Error::last_os_error());
                }
                tmp[i] = t;
            }
            for (i, t) in tmp.iter().take(raw.len()).enumerate() {
                // dup2 leaves the copy without close-on-exec
                if libc::dup2(*t, first + i as RawFd) < 0 {
                    return Err(io::Error::last_os_error());
                }
            }
            Ok(())
        });
    }
}

fn socketpair(kind: i32) -> io::Result<(OwnedFd, OwnedFd)> {
    let mut sv = [0 as RawFd; 2];
    // SAFETY: socketpair(2) into a two-element array
    if unsafe { libc::socketpair(libc::AF_UNIX, kind | libc::SOCK_CLOEXEC, 0, sv.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: two fresh descriptors nobody else owns
    Ok(unsafe { (OwnedFd::from_raw_fd(sv[0]), OwnedFd::from_raw_fd(sv[1])) })
}

/// Sends `fd` over `sock` (SCM_RIGHTS, with one byte).
fn send_fd(sock: &OwnedFd, fd: &OwnedFd) -> io::Result<()> {
    let mut byte = [0u8; 1];
    let mut iov = libc::iovec { iov_base: byte.as_mut_ptr().cast(), iov_len: 1 };
    let mut cmsg = [0u64; 4];
    // SAFETY: a zeroed msghdr is valid; the control buffer holds one descriptor's message
    unsafe {
        let mut msg: libc::msghdr = std::mem::zeroed();
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = cmsg.as_mut_ptr().cast();
        msg.msg_controllen = libc::CMSG_SPACE(std::mem::size_of::<RawFd>() as u32) as _;
        let c = libc::CMSG_FIRSTHDR(&msg);
        (*c).cmsg_level = libc::SOL_SOCKET;
        (*c).cmsg_type = libc::SCM_RIGHTS;
        (*c).cmsg_len = libc::CMSG_LEN(std::mem::size_of::<RawFd>() as u32) as _;
        std::ptr::write_unaligned(libc::CMSG_DATA(c).cast::<RawFd>(), fd.as_raw_fd());
        if libc::sendmsg(sock.as_raw_fd(), &msg, libc::MSG_NOSIGNAL) < 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

impl MtpSvc {
    pub fn new(worker: PathBuf, root: PathBuf) -> Arc<Self> {
        Arc::new(Self { worker, root, devices: Mutex::new(HashMap::new()), generation: Default::default(), scanned: AtomicBool::new(false), settled: Mutex::new(false), settle: Condvar::new() })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, Dev>> {
        self.devices.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// The devices, ready or not.
    pub fn list(&self) -> Vec<DeviceView> {
        let mut v: Vec<DeviceView> = self.lock().values().map(|d| DeviceView { id: d.found.id.clone(), name: d.name.clone(), writable: d.writable, state: d.state.clone(), error: d.error }).collect();
        v.sort_by(|a, b| a.name.cmp(&b.name).then(a.id.cmp(&b.id)));
        v
    }

    /// The ready devices as connections (no secrets: there are none).
    pub fn conns(&self) -> Vec<Conn> {
        self.list()
            .into_iter()
            .filter(|d| d.state == DevState::Ready)
            .map(|d| Conn { id: d.id, name: d.name, kind: Kind::Mtp, host: "usb".into(), auth: if d.writable { String::new() } else { "read-only".into() }, ..Default::default() })
            .collect()
    }

    fn is_ready(&self, id: &str) -> bool {
        self.lock().get(id).is_some_and(|d| d.state == DevState::Ready)
    }

    /// Reads the devices again: brokers for the new ones (and for the failed ones still
    /// plugged in, [`MAX_RESTARTS`] times), the gone ones let go.
    pub fn sync(self: &Arc<Self>) {
        let found = scan(&self.root);
        let mut start = Vec::new();
        let mut any = false;
        {
            let mut map = self.lock();
            let before = map.len();
            let same = |d: &Dev, f: &Found| d.found.busnum == f.busnum && d.found.devnum == f.devnum;
            let ids = assign_ids(&found, |id, f| map.get(id).is_some_and(|d| same(d, f)));
            // gone, or plugged in again elsewhere (another bus or device number)
            map.retain(|id, d| {
                let keep = found.iter().zip(&ids).any(|(f, fid)| fid == id && same(d, f));
                if !keep {
                    tracing::info!("USB device {} ({}) disconnected", d.name, d.found.sysname);
                }
                keep
            });
            any |= map.len() != before;
            for (f, id) in found.into_iter().zip(ids) {
                let f = Found { id, ..f };
                match map.get_mut(&f.id) {
                    // its broker failed or ended by itself: once more, while tries are left
                    Some(d) if d.state == DevState::Failed && d.restarts < MAX_RESTARTS => {
                        let generation = self.generation.fetch_add(1, Ordering::Relaxed);
                        d.restarts += 1;
                        d.generation = generation;
                        d.state = DevState::Starting;
                        d.error = None;
                        d.control = None;
                        tracing::info!("USB device {} ({}): starting it again", d.name, f.sysname);
                        start.push((d.found.clone(), generation));
                        any = true;
                    }
                    Some(_) => {}
                    None => {
                        let generation = self.generation.fetch_add(1, Ordering::Relaxed);
                        map.insert(f.id.clone(), Dev { found: f.clone(), name: f.label.clone(), writable: false, state: DevState::Starting, control: None, generation, error: None, restarts: 0 });
                        start.push((f, generation));
                        any = true;
                    }
                }
            }
        }
        for (f, generation) in start {
            let me = self.clone();
            if let Err(e) = self.start(&f, generation) {
                tracing::warn!("USB device {} ({}): no access to it: {e}", f.label, f.sysname);
                let code = if e.kind() == io::ErrorKind::PermissionDenied { error_codes::PERMISSION_DENIED } else { error_codes::REMOTE_UNREACHABLE };
                me.set_state(&f.id, generation, |d| {
                    d.state = DevState::Failed;
                    d.error = Some(code);
                    d.control = None;
                });
            }
        }
        self.scanned.store(true, Ordering::Release);
        self.check_settled();
        if any {
            changed();
        }
    }

    /// Notes when the devices found at start have all opened or failed ([`MtpSvc::settled`]).
    fn check_settled(&self) {
        if !self.scanned.load(Ordering::Acquire) || self.lock().values().any(|d| d.state == DevState::Starting) {
            return;
        }
        let mut s = self.settled.lock().unwrap_or_else(|p| p.into_inner());
        if !*s {
            *s = true;
            self.settle.notify_all();
        }
    }

    fn set_state(&self, id: &str, generation: u64, f: impl FnOnce(&mut Dev)) {
        let mut map = self.lock();
        if let Some(d) = map.get_mut(id)
            && d.generation == generation
        {
            f(d);
        }
    }

    /// Starts the broker of a device; a thread waits for its first line and its end.
    fn start(self: &Arc<Self>, f: &Found, generation: u64) -> io::Result<()> {
        let node = self.root.join(format!("dev/bus/usb/{:03}/{:03}", f.busnum, f.devnum));
        let usb = std::fs::OpenOptions::new().read(true).write(true).open(&node)?;
        let (ours, theirs) = socketpair(libc::SOCK_SEQPACKET)?;
        let nobody = rynas_files::identity::lookup("nobody")?;
        let mut cmd = rynas_files::jobs::manager::worker_command(&self.worker, &nobody, false, &[], None)?;
        cmd.arg("mtp-broker").arg(f.interface.to_string()).stdin(std::process::Stdio::null()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::inherit());
        hand_over(&mut cmd, vec![OwnedFd::from(usb), theirs], 3);
        let mut child = cmd.spawn()?;
        drop(cmd);
        let control = Arc::new(ours);
        self.set_state(&f.id, generation, |d| d.control = Some(control.clone()));
        let stdout = child.stdout.take().ok_or_else(|| io::Error::other("no stdout"))?;
        let me = self.clone();
        let (id, label) = (f.id.clone(), f.label.clone());
        std::thread::Builder::new().name("rynasd-mtp".into()).spawn(move || {
            let (tx, rx) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let mut line = String::new();
                let _ = io::BufReader::new(stdout).read_line(&mut line);
                let _ = tx.send(line);
            });
            let (line, timed_out) = match rx.recv_timeout(READY_WAIT) {
                Ok(line) => (line, false),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => (String::new(), true),
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => (String::new(), false),
            };
            let v: serde_json::Value = serde_json::from_str(&line).unwrap_or_default();
            if let Some(r) = v.get("ready") {
                let name = r["name"].as_str().filter(|s| !s.trim().is_empty()).unwrap_or(&label).to_string();
                let writable = r["writable"].as_bool().unwrap_or(false);
                tracing::info!("USB device {name} connected for the file manager{}", if writable { "" } else { " (read-only)" });
                me.set_state(&id, generation, |d| {
                    d.name = name;
                    d.writable = writable;
                    d.state = DevState::Ready;
                    d.error = None;
                });
            } else {
                let why = v["error"].as_str().map(String::from).unwrap_or_else(|| if timed_out { "it did not answer".into() } else { "it ended without an answer".into() });
                tracing::warn!("USB device {label}: the file manager cannot open it: {why}");
                me.set_state(&id, generation, |d| {
                    d.state = DevState::Failed;
                    d.error = Some(if timed_out { error_codes::TIMEOUT } else { error_codes::REMOTE_UNREACHABLE });
                    d.control = None;
                });
                let _ = child.kill();
            }
            changed();
            me.check_settled();
            let _ = child.wait();
            // ended by itself (the device stopped answering), or it never opened: started
            // again after a pause while it stays plugged in and tries are left (never after
            // a Disconnect, nor once a newer start or an unplug replaced this one)
            let mut ended = false;
            let mut again = false;
            me.set_state(&id, generation, |d| {
                if d.state == DevState::Ready {
                    d.state = DevState::Failed;
                    d.error = Some(error_codes::REMOTE_UNREACHABLE);
                    d.control = None;
                    ended = true;
                }
                again = d.state == DevState::Failed && d.restarts < MAX_RESTARTS;
            });
            if ended {
                tracing::info!("USB device {label}: its session ended");
                changed();
            }
            if again {
                std::thread::sleep(RESTART_PAUSE);
                me.sync();
            }
        })?;
        Ok(())
    }

    /// Lets go of a device (Disconnect): its broker ends; it comes back when plugged in
    /// again, or with [`MtpSvc::connect`].
    pub fn disconnect(&self, id: &str) -> bool {
        let mut map = self.lock();
        let Some(d) = map.get_mut(id) else { return false };
        d.control = None;
        d.state = DevState::Disconnected;
        d.error = None;
        drop(map);
        changed();
        true
    }

    /// Connect again: a device that failed or was let go, still plugged in, gets a new broker
    /// (and its tries back). False when no such device is plugged in.
    pub fn connect(self: &Arc<Self>, id: &str) -> bool {
        {
            let mut map = self.lock();
            let Some(d) = map.get_mut(id) else { return false };
            if !matches!(d.state, DevState::Failed | DevState::Disconnected) {
                return true;
            }
            d.state = DevState::Failed;
            d.restarts = 0;
        }
        self.sync();
        true
    }

    /// [`MtpSvc::link`] for a job's worker: while the devices found at rynasd's start are
    /// still opening, one the job names that is not ready yet is waited for ([`SETTLE_WAIT`]
    /// at most), so that the clean-up of a job a restart cut short on a phone reaches it.
    /// Once they have opened (or failed), it never waits.
    pub fn link_job(&self, conns: &[Conn], may: bool, cmd: &mut std::process::Command) -> io::Result<()> {
        if may && conns.iter().any(|c| c.kind == Kind::Mtp && !self.is_ready(&c.id)) {
            let s = self.settled.lock().unwrap_or_else(|p| p.into_inner());
            let _ = self.settle.wait_timeout_while(s, SETTLE_WAIT, |settled| !*settled);
        }
        self.link(conns, may, cmd)
    }

    /// Sockets to the brokers of the devices among `conns`, for a worker of `user` (who must
    /// be allowed: `may`), set on `cmd` (descriptors from [`WORKER_FD`], `RYNAS_MTP`).
    pub fn link(&self, conns: &[Conn], may: bool, cmd: &mut std::process::Command) -> io::Result<()> {
        let wanted: Vec<&str> = conns.iter().filter(|c| c.kind == Kind::Mtp).map(|c| c.id.as_str()).collect();
        if wanted.is_empty() || !may {
            return Ok(());
        }
        let controls: Vec<(String, Arc<OwnedFd>)> = {
            let map = self.lock();
            wanted.iter().filter_map(|id| map.get(*id).and_then(|d| d.control.clone().map(|c| (id.to_string(), c)))).collect()
        };
        let mut fds = Vec::new();
        let mut names = Vec::new();
        for (id, control) in controls {
            let (ours, theirs) = socketpair(libc::SOCK_STREAM)?;
            if let Err(e) = send_fd(&control, &theirs) {
                tracing::debug!("USB device {id}: {e}");
                continue;
            }
            names.push(format!("{id}={}", WORKER_FD + fds.len() as RawFd));
            fds.push(ours);
        }
        if !fds.is_empty() {
            cmd.env("RYNAS_MTP", names.join(";"));
            hand_over(cmd, fds, WORKER_FD);
        }
        Ok(())
    }
}

/// Reads the devices at start and again after every settled burst of USB events.
pub fn spawn_watch(svc: Arc<MtpSvc>) {
    tokio::spawn(async move {
        use crate::sysevents::{self, SysEvent};
        let mut events = sysevents::subscribe();
        let s = svc.clone();
        let _ = tokio::task::spawn_blocking(move || s.sync()).await;
        loop {
            let open = sysevents::next_burst(&mut events, SETTLE, |e| matches!(e, SysEvent::Usb | SysEvent::Restarted)).await;
            if !open {
                return;
            }
            let s = svc.clone();
            let _ = tokio::task::spawn_blocking(move || s.sync()).await;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn put(root: &Path, rel: &str, text: &str) {
        let p = root.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, text).unwrap();
    }

    fn device(root: &Path, name: &str, serial: &str, iface: (&str, &str, &str, &str)) {
        let d = format!("sys/bus/usb/devices/{name}");
        put(root, &format!("{d}/busnum"), "1\n");
        put(root, &format!("{d}/devnum"), "12\n");
        put(root, &format!("{d}/idVendor"), "04e8\n");
        put(root, &format!("{d}/idProduct"), "6860\n");
        put(root, &format!("{d}/serial"), serial);
        put(root, &format!("{d}/manufacturer"), "SAMSUNG\n");
        put(root, &format!("{d}/product"), "SAMSUNG_Android\n");
        let i = format!("sys/bus/usb/devices/{name}:1.0");
        put(root, &format!("{i}/bInterfaceClass"), iface.0);
        put(root, &format!("{i}/bInterfaceSubClass"), iface.1);
        put(root, &format!("{i}/bInterfaceProtocol"), iface.2);
        put(root, &format!("{i}/interface"), iface.3);
        put(root, &format!("{i}/bInterfaceNumber"), "00\n");
    }

    #[test]
    fn mtp_interfaces_are_found_by_class_or_name() {
        let t = tempfile::tempdir().unwrap();
        device(t.path(), "1-9", "TESTSERIAL01\n", ("06\n", "01\n", "01\n", "MTP\n"));
        device(t.path(), "1-3", "", ("ff\n", "ff\n", "00\n", "MTP\n"));
        device(t.path(), "1-4", "X", ("08\n", "06\n", "50\n", "Mass Storage\n"));
        let found = scan(t.path());
        assert_eq!(found.len(), 2, "a disk is no MTP device: {found:?}");
        let s25 = found.iter().find(|f| f.sysname == "1-9").unwrap();
        assert_eq!((s25.busnum, s25.devnum, s25.interface, s25.label.as_str()), (1, 12, 0, "SAMSUNG Android"));
        assert!(s25.id.starts_with("mtp-") && s25.id.len() == 16);
        // the same phone, the same id; another one (no serial: its place), another id
        assert_eq!(scan(t.path()).iter().find(|f| f.sysname == "1-9").unwrap().id, s25.id);
        assert_ne!(found.iter().find(|f| f.sysname == "1-3").unwrap().id, s25.id);
        assert!(scan(&t.path().join("nothing")).is_empty());
    }

    #[test]
    fn descriptors_land_where_asked() {
        let (a, b) = socketpair(libc::SOCK_STREAM).unwrap();
        // bash: dash redirects descriptors 0-9 only, and the workers' start at 10
        let mut cmd = std::process::Command::new("bash");
        cmd.arg("-c").arg("echo hi >&11");
        hand_over(&mut cmd, vec![a], 11);
        assert!(cmd.status().unwrap().success());
        let mut s = std::os::unix::net::UnixStream::from(b);
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut got = String::new();
        io::BufReader::new(&mut s).read_line(&mut got).unwrap();
        assert_eq!(got, "hi\n");
    }

    #[test]
    fn only_allowed_users_get_sockets() {
        let svc = MtpSvc::new(PathBuf::from("/nonexistent"), PathBuf::from("/nonexistent"));
        let (ours, _theirs) = socketpair(libc::SOCK_SEQPACKET).unwrap();
        let found = Found { id: "mtp-1".into(), alt: "mtp-2".into(), sysname: "1-1".into(), busnum: 1, devnum: 2, interface: 0, label: "Phone".into() };
        svc.lock().insert("mtp-1".into(), Dev { found, name: "Phone".into(), writable: true, state: DevState::Ready, control: Some(Arc::new(ours)), generation: 0, error: None, restarts: 0 });
        let conn = svc.conns();
        assert_eq!(conn.len(), 1);
        assert_eq!(conn[0].kind, Kind::Mtp);
        let mut cmd = std::process::Command::new("true");
        svc.link(&conn, false, &mut cmd).unwrap();
        assert!(cmd.get_envs().all(|(k, _)| k != "RYNAS_MTP"), "not allowed: nothing handed over");
        svc.link(&conn, true, &mut cmd).unwrap();
        assert!(cmd.get_envs().any(|(k, v)| k == "RYNAS_MTP" && v == Some(std::ffi::OsStr::new("mtp-1=10"))));
        // a job's worker waits at start only for a device that is not ready yet
        let begun = std::time::Instant::now();
        let mut job = std::process::Command::new("true");
        svc.link_job(&conn, true, &mut job).unwrap();
        assert!(begun.elapsed() < Duration::from_secs(5) && job.get_envs().any(|(k, _)| k == "RYNAS_MTP"));
        // a connection of the same id the user made up is no device of theirs to reach
        assert!(svc.disconnect("mtp-1"));
        assert!(svc.conns().is_empty());
        assert!(!svc.disconnect("mtp-2"));
    }

    #[test]
    fn identical_devices_both_show_and_failed_ones_get_a_few_tries() {
        let t = tempfile::tempdir().unwrap();
        let mtp = ("06\n", "01\n", "01\n", "MTP\n");
        // the placeholder serial of many low-cost devices
        device(t.path(), "1-9", "0123456789ABCDEF\n", mtp);
        device(t.path(), "1-10", "0123456789ABCDEF\n", mtp);
        put(t.path(), "sys/bus/usb/devices/1-10/devnum", "13\n");
        let found = scan(t.path());
        assert_eq!(found.len(), 2);
        assert_eq!(found[0].id, found[1].id, "the same vendor, product and serial");
        assert_ne!(found[0].alt, found[1].alt, "their places tell them apart");
        // no /dev node below this root: every start fails
        let svc = MtpSvc::new(PathBuf::from("/nonexistent"), t.path().to_path_buf());
        svc.sync();
        let list = svc.list();
        assert_eq!(list.len(), 2, "both show: {list:?}");
        assert_ne!(list[0].id, list[1].id);
        assert!(list.iter().all(|d| d.state == DevState::Failed && d.error == Some(error_codes::REMOTE_UNREACHABLE)), "{list:?}");
        assert!(*svc.settled.lock().unwrap(), "nothing is starting any more");
        // started again on the next readings, a few times only
        for _ in 0..5 {
            svc.sync();
        }
        assert!(svc.lock().values().all(|d| d.restarts == MAX_RESTARTS));
        // the one still plugged in keeps its id when the other goes
        let kept = svc.lock().values().find(|d| d.found.sysname == "1-9").unwrap().found.id.clone();
        for gone in ["1-10", "1-10:1.0"] {
            std::fs::remove_dir_all(t.path().join("sys/bus/usb/devices").join(gone)).unwrap();
        }
        svc.sync();
        assert_eq!(svc.list().into_iter().map(|d| d.id).collect::<Vec<_>>(), vec![kept.clone()]);
        // a Disconnect stays until Connect again, which gives new tries
        assert!(svc.disconnect(&kept));
        svc.sync();
        assert_eq!(svc.list()[0].state, DevState::Disconnected);
        assert!(svc.connect(&kept));
        assert_eq!(svc.lock()[&kept].restarts, 1);
        assert!(!svc.connect("mtp-000000000000"));
    }
}
