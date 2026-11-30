//! The broker of one MTP device: the only process that talks to it, so the file manager's
//! workers (one per request, several at once) share one session and one cache of handles.
//!
//! rynasd starts it per device, as `nobody`, with
//! - fd 3: the device (`/dev/bus/usb/BBB/DDD`, opened by rynasd);
//! - fd 4: a socket on which rynasd hands it, one message each, the sockets of the workers it
//!   lets use the device (it decides who may: [`super`]);
//! - argument: the number of the MTP interface.
//!
//! It loads the time zone, then gives up every access to files (Landlock with no rule: it
//! needs none, and what a device sends is parsed here, not in a process that can reach the
//! users' files), opens the session and writes one line on standard output: `{"ready":
//! {"name": …, "writable": …}}` or `{"error": …}`. It ends when rynasd closes fd 4 (the
//! device went away, or Disconnect) or the device stops answering for good.

use std::io::{self, BufReader, BufWriter, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;
use std::process::ExitCode;
use std::sync::mpsc;

use super::device::{self, Device};
use super::proto::{self, Req, Resp};
use super::session::Session;
use super::usb::{Transport, Usb};

const DEVICE_FD: RawFd = 3;
const CONTROL_FD: RawFd = 4;
/// How long the broker, let go by rynasd, waits for the requests before it and the closing
/// of the session before it ends anyway.
const CLOSE_WAIT: std::time::Duration = std::time::Duration::from_secs(5);

/// One request of a worker, and where its answer goes.
pub(crate) struct Job {
    req: Req,
    data: Vec<u8>,
    reply: mpsc::Sender<(Resp, Vec<u8>)>,
    /// rynasd let go of the device: the session is closed and the device's thread ends
    /// (never a worker's request: a worker cannot end the session of the others)
    stop: bool,
}

/// Every access to files refused from now on (Landlock with no rule); TCP too where the
/// kernel can (ABI 4). A kernel without Landlock leaves the broker as `nobody` with no
/// capability, which is still no user's.
fn give_up_files() {
    const ALL_FS_ABI1: u64 = (1 << 13) - 1;
    let Some(abi) = rynas_files::landlock::abi() else { return };
    let mut fs = ALL_FS_ABI1;
    if abi >= 2 {
        fs |= 1 << 13; // refer
    }
    if abi >= 3 {
        fs |= 1 << 14; // truncate
    }
    if abi >= 5 {
        fs |= 1 << 15; // ioctl on devices
    }
    #[repr(C)]
    struct Attr {
        fs: u64,
        net: u64,
        scoped: u64,
    }
    let net = if abi >= 4 { 0b11 } else { 0 };
    // signals and abstract sockets of other domains (ABI 6)
    let scoped = if abi >= 6 { 0b11 } else { 0 };
    let attr = Attr { fs, net, scoped };
    let size = match abi {
        1..=3 => 8,
        4 | 5 => 16,
        _ => 24,
    };
    // SAFETY: an attribute of the size the ABI knows; the descriptor is closed below
    unsafe {
        if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0 {
            return;
        }
        let fd = libc::syscall(libc::SYS_landlock_create_ruleset, &attr as *const Attr, size as usize, 0u32);
        if fd < 0 {
            eprintln!("rynas-files-worker mtp-broker: no Landlock ruleset: {}", io::Error::last_os_error());
            return;
        }
        if libc::syscall(libc::SYS_landlock_restrict_self, fd as i32, 0u32) != 0 {
            eprintln!("rynas-files-worker mtp-broker: Landlock: {}", io::Error::last_os_error());
        }
        libc::close(fd as i32);
    }
}

fn say(v: serde_json::Value) {
    let mut out = io::stdout().lock();
    let _ = serde_json::to_writer(&mut out, &v);
    let _ = out.write_all(b"\n");
    let _ = out.flush();
}

/// Whether an error means the device is gone (unplugged, or no longer answering at all).
fn gone(e: &io::Error) -> bool {
    e.raw_os_error() == Some(libc::ENODEV) || matches!(e.kind(), io::ErrorKind::ConnectionAborted | io::ErrorKind::NotConnected)
}

pub fn run() -> ExitCode {
    let Some(number) = std::env::args().nth(2).and_then(|n| n.parse::<u8>().ok()) else {
        eprintln!("usage: rynas-files-worker mtp-broker <interface> (started by rynasd)");
        return ExitCode::from(2);
    };
    // the zone is read now, while files can still be read (libc has no binding for tzset)
    unsafe extern "C" {
        fn tzset();
    }
    // SAFETY: tzset has no preconditions
    unsafe { tzset() };
    // SAFETY: rynasd hands these two over; nothing else in this process owns them
    let (dev_fd, control) = unsafe { (OwnedFd::from_raw_fd(DEVICE_FD), OwnedFd::from_raw_fd(CONTROL_FD)) };
    give_up_files();
    let session = match Usb::open(dev_fd, number).and_then(Session::open) {
        Ok(s) => s,
        Err(e) => {
            say(serde_json::json!({ "error": e.to_string() }));
            return ExitCode::FAILURE;
        }
    };
    let mut dev = Device::new(session, device::mktime);
    say(serde_json::json!({ "ready": { "name": dev.display_name(), "writable": dev.writable() } }));
    let (tx, rx) = mpsc::channel::<Job>();
    std::thread::spawn(move || accept(control, tx));
    serve(&mut dev, rx)
}

/// The device's thread: one request after another, until every worker and rynasd are gone.
pub(crate) fn serve<T: Transport>(dev: &mut Device<T>, rx: mpsc::Receiver<Job>) -> ExitCode {
    while let Ok(job) = rx.recv() {
        if job.stop {
            // files still in edit (an upload cut short) are ended, then the session
            dev.close_session();
            let _ = job.reply.send((Resp::ok(serde_json::Value::Null), Vec::new()));
            return ExitCode::SUCCESS;
        }
        let (resp, data) = answer(dev, job.req, &job.data);
        let lost = resp.errno == Some(libc::ENODEV);
        let _ = job.reply.send((resp, data));
        if lost {
            return ExitCode::FAILURE;
        }
    }
    dev.close_session();
    ExitCode::SUCCESS
}

/// One request against the device.
pub fn answer<T: Transport>(dev: &mut Device<T>, req: Req, data: &[u8]) -> (Resp, Vec<u8>) {
    let r: io::Result<(serde_json::Value, Vec<u8>)> = (|| {
        let v = |x: serde_json::Value| Ok((x, Vec::new()));
        match req {
            Req::Hello => v(serde_json::json!({ "name": dev.display_name(), "writable": dev.writable() })),
            Req::List { path } => v(serde_json::to_value(dev.list(&path)?).map_err(io::Error::other)?),
            Req::Stat { path } => v(serde_json::to_value(dev.stat(&path)?).map_err(io::Error::other)?),
            Req::Open { path } => {
                let (handle, entry) = dev.open(&path)?;
                v(serde_json::json!({ "handle": handle, "entry": entry }))
            }
            Req::Read { handle, offset, len } => {
                let bytes = dev.read(handle, offset, len.min(proto::MAX_DATA as u32))?;
                Ok((serde_json::Value::Null, bytes))
            }
            Req::Create { path } => v(serde_json::json!(dev.create(&path)?)),
            Req::Reopen { path, at } => v(serde_json::json!(dev.reopen(&path, at)?)),
            Req::Write { handle, offset } => {
                dev.write(handle, offset, data)?;
                v(serde_json::Value::Null)
            }
            Req::Close { handle } => {
                dev.close(handle)?;
                v(serde_json::Value::Null)
            }
            Req::Mkdir { path } => {
                dev.mkdir(&path)?;
                v(serde_json::Value::Null)
            }
            Req::Rename { from, to } => {
                dev.rename(&from, &to)?;
                v(serde_json::Value::Null)
            }
            Req::Remove { path, dir } => {
                dev.remove(&path, dir)?;
                v(serde_json::Value::Null)
            }
            Req::Space { path } => {
                let (free, total) = dev.space(&path)?;
                v(serde_json::json!({ "free": free, "total": total }))
            }
            Req::Writable { path } => v(serde_json::json!(dev.writable_at(&path)?)),
        }
    })();
    match r {
        Ok((v, bytes)) => (Resp::ok(v), bytes),
        Err(e) if gone(&e) => (Resp::err(&io::Error::from_raw_os_error(libc::ENODEV)), Vec::new()),
        Err(e) => (Resp::err(&e), Vec::new()),
    }
}

/// Takes the workers' sockets rynasd sends, one thread each, until rynasd closes its end;
/// then the session is closed (after the requests already queued, [`CLOSE_WAIT`] at most)
/// and the process ends.
fn accept(control: OwnedFd, tx: mpsc::Sender<Job>) {
    loop {
        match recv_fd(&control) {
            Ok(Some(fd)) => {
                let tx = tx.clone();
                std::thread::spawn(move || client(UnixStream::from(fd), tx));
            }
            Ok(None) => break,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    // rynasd let go of the device (Disconnect, unplugged): the session is closed, so a file an
    // upload left in edit is ended and the phone shows it is free, then the process ends,
    // whatever the workers still do (their next request fails, the device being closed)
    stop(&tx, CLOSE_WAIT);
    std::process::exit(0);
}

/// Asks the device's thread to close the session and waits for it, `wait` at most.
pub(crate) fn stop(tx: &mpsc::Sender<Job>, wait: std::time::Duration) {
    let (reply, done) = mpsc::channel();
    if tx.send(Job { req: Req::Hello, data: Vec::new(), reply, stop: true }).is_ok() {
        let _ = done.recv_timeout(wait);
    }
}

/// One worker's requests in turn; files it left open for writing are closed when it goes.
pub(crate) fn client(stream: UnixStream, tx: mpsc::Sender<Job>) {
    let Ok(w) = stream.try_clone() else { return };
    let (mut r, mut w) = (BufReader::new(stream), BufWriter::new(w));
    let mut open: Vec<u32> = Vec::new();
    let call = |req: Req, data: Vec<u8>| -> Option<(Resp, Vec<u8>)> {
        let (reply, rx) = mpsc::channel();
        tx.send(Job { req, data, reply, stop: false }).ok()?;
        rx.recv().ok()
    };
    while let Ok(Some((req, data))) = proto::read_frame::<Req>(&mut r) {
        let opens = matches!(req, Req::Create { .. } | Req::Reopen { .. });
        let closes = if let Req::Close { handle } = req { Some(handle) } else { None };
        let Some((resp, bytes)) = call(req, data) else { break };
        if opens && let Some(h) = resp.ok.as_ref().and_then(serde_json::Value::as_u64) {
            open.push(h as u32);
        }
        if let Some(h) = closes {
            open.retain(|x| *x != h);
        }
        if proto::write_frame(&mut w, &resp, &bytes).is_err() {
            break;
        }
    }
    for handle in open {
        let _ = call(Req::Close { handle }, Vec::new());
    }
}

/// One descriptor sent with SCM_RIGHTS; `None` when the other side closed.
pub fn recv_fd(sock: &OwnedFd) -> io::Result<Option<OwnedFd>> {
    let mut byte = [0u8; 1];
    let mut iov = libc::iovec { iov_base: byte.as_mut_ptr().cast(), iov_len: 1 };
    // room for one descriptor
    let mut cmsg = [0u64; 4];
    // SAFETY: a zeroed msghdr is valid
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = cmsg.as_mut_ptr().cast();
    msg.msg_controllen = std::mem::size_of_val(&cmsg) as _;
    // SAFETY: valid buffers for one byte and one control message
    let n = unsafe { libc::recvmsg(sock.as_raw_fd(), &mut msg, libc::MSG_CMSG_CLOEXEC) };
    if n < 0 {
        return Err(io::Error::last_os_error());
    }
    if n == 0 {
        return Ok(None);
    }
    // SAFETY: walking the control messages recvmsg filled in
    unsafe {
        let mut c = libc::CMSG_FIRSTHDR(&msg);
        while !c.is_null() {
            if (*c).cmsg_level == libc::SOL_SOCKET && (*c).cmsg_type == libc::SCM_RIGHTS {
                let fd = std::ptr::read_unaligned(libc::CMSG_DATA(c).cast::<RawFd>());
                return Ok(Some(OwnedFd::from_raw_fd(fd)));
            }
            c = libc::CMSG_NXTHDR(&msg, c);
        }
    }
    Err(io::Error::new(io::ErrorKind::InvalidData, "a message without a descriptor"))
}
