//! A phone (or a camera, a player) on USB, through the broker that holds its MTP session
//! ([`crate::mtp::broker`]): browsed and copied to and from like a server. rynasd lists a
//! connected device as a connection of kind `mtp` to the users who may use removable
//! drives, and hands a worker one socket to the device's broker for each such connection
//! the request names (`RYNAS_MTP`: `id=fd` pairs separated by `;`).
//!
//! The first part of a path names a storage (the phone's memory, a memory card), as the
//! first part names a share on SMB.

use std::collections::HashMap;
use std::io::{self, BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::os::fd::{FromRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::sync::{Arc, Mutex, OnceLock};

use serde::Deserialize;

use super::{Conn, Entry, Fs, Ident};
use crate::mtp::proto::{self, PIECE, Req, Resp};

/// The environment variable that names the brokers' sockets.
pub const ENV: &str = "RYNAS_MTP";

struct Link {
    r: BufReader<UnixStream>,
    w: BufWriter<UnixStream>,
}

/// The socket to one device's broker, shared by everything of this worker that uses it.
pub struct Client {
    link: Mutex<Option<Link>>,
}

fn broken(detail: impl std::fmt::Display) -> io::Error {
    super::lost(io::ErrorKind::ConnectionAborted, detail)
}

/// The error the broker sent, as the file manager words it.
fn device_error(e: io::Error) -> io::Error {
    match proto::errno_of(&e) {
        Some(libc::ENOMEDIUM) => rynas_files::fsops::coded(io::ErrorKind::PermissionDenied, rynas_api_types::error_codes::DEVICE_LOCKED, t!("the device shows no storage: unlock it and allow file transfer")),
        Some(libc::ENODEV) => broken(t!("the device was disconnected")),
        // a file past 4 GiB whose size the device cannot tell, or one its storage refuses
        Some(libc::EFBIG) => rynas_files::fsops::coded(io::ErrorKind::Other, rynas_api_types::error_codes::PAYLOAD_TOO_LARGE, t!("the file is too large for the device")),
        Some(n) => io::Error::from_raw_os_error(n),
        None => e,
    }
}

impl Client {
    pub fn new(stream: UnixStream) -> io::Result<Self> {
        let w = stream.try_clone()?;
        Ok(Self { link: Mutex::new(Some(Link { r: BufReader::new(stream), w: BufWriter::new(w) })) })
    }

    /// One request and its answer; the socket is dropped after it broke, and every later
    /// request fails the same way.
    pub fn call(&self, req: &Req, data: &[u8]) -> io::Result<(serde_json::Value, Vec<u8>)> {
        let mut guard = self.link.lock().unwrap_or_else(|p| p.into_inner());
        let link = guard.as_mut().ok_or_else(|| broken(t!("the device was disconnected")))?;
        let answer = proto::write_frame(&mut link.w, req, data).and_then(|()| proto::read_frame::<Resp>(&mut link.r));
        match answer {
            Ok(Some((resp, bytes))) => resp.into_result().map(|v| (v, bytes)).map_err(device_error),
            Ok(None) => {
                *guard = None;
                Err(broken(t!("the device was disconnected")))
            }
            Err(e) => {
                *guard = None;
                Err(broken(e))
            }
        }
    }

    fn value<T: for<'de> Deserialize<'de>>(&self, req: &Req) -> io::Result<T> {
        let (v, _) = self.call(req, &[])?;
        serde_json::from_value(v).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
    }
}

/// The `id=fd` pairs of a [`ENV`] value, descriptors from 3 on (never the standard ones).
fn parse_links(list: &str) -> Vec<(&str, i32)> {
    list.split(';')
        .filter_map(|pair| {
            let (id, fd) = pair.split_once('=')?;
            let fd = fd.parse::<i32>().ok()?;
            (fd >= 3).then_some((id, fd))
        })
        .collect()
}

/// Marks the brokers' sockets close-on-exec, first thing at the worker's start: rynasd hands
/// them over inheritable (they cross its exec of the worker), and no program the worker runs
/// (ffmpeg and ffprobe for thumbnails, 7z, tar…) may get a line to a phone.
pub fn close_on_exec() {
    let list = std::env::var(ENV).unwrap_or_default();
    for (_, fd) in parse_links(&list) {
        mark_close_on_exec(fd);
    }
}

/// Sets `FD_CLOEXEC` on `fd`; a descriptor that is not open is left alone.
fn mark_close_on_exec(fd: i32) {
    // SAFETY: reading and setting the descriptor flags of a number touches no memory; one
    // that is not open fails with EBADF
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFD);
        if flags >= 0 && flags & libc::FD_CLOEXEC == 0 {
            libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC);
        }
    }
}

/// The brokers this worker was handed, by connection id.
fn clients() -> &'static HashMap<String, Arc<Client>> {
    static ALL: OnceLock<HashMap<String, Arc<Client>>> = OnceLock::new();
    ALL.get_or_init(|| {
        let mut m = HashMap::new();
        let list = std::env::var(ENV).unwrap_or_default();
        for (id, fd) in parse_links(&list) {
            // SAFETY: rynasd put this descriptor there for this id; it is taken once
            let stream = UnixStream::from(unsafe { OwnedFd::from_raw_fd(fd) });
            if let Ok(c) = Client::new(stream) {
                m.insert(id.to_string(), Arc::new(c));
            }
        }
        m
    })
}

pub struct Mtp {
    c: Arc<Client>,
}

impl Mtp {
    pub fn connect(conn: &Conn) -> io::Result<Self> {
        let c = clients().get(&conn.id).cloned().ok_or_else(|| broken(t!("the device is not connected")))?;
        Ok(Self { c })
    }

    #[cfg(test)]
    pub fn over(c: Arc<Client>) -> Self {
        Self { c }
    }
}

fn entry(e: proto::Entry) -> Entry {
    Entry { name: e.name, kind: if e.dir { 'd' } else { 'f' }, size: e.size, mtime: e.mtime, mode: if e.dir { 0o755 } else { 0o644 }, link: false }
}

impl Fs for Mtp {
    fn list(&self, dir: &[String]) -> io::Result<Vec<Entry>> {
        let list: Vec<proto::Entry> = self.c.value(&Req::List { path: dir.to_vec() })?;
        Ok(list.into_iter().filter(|e| super::plain_name(&e.name)).map(entry).collect())
    }

    fn stat(&self, path: &[String]) -> io::Result<Entry> {
        Ok(entry(self.c.value(&Req::Stat { path: path.to_vec() })?))
    }

    fn reader(&self, path: &[String]) -> io::Result<Box<dyn super::Reader>> {
        #[derive(Deserialize)]
        struct Opened {
            handle: u32,
            entry: proto::Entry,
        }
        let o: Opened = self.c.value(&Req::Open { path: path.to_vec() })?;
        Ok(Box::new(MtpReader { c: self.c.clone(), handle: o.handle, size: o.entry.size, mtime: o.entry.mtime, pos: 0, ahead: Vec::new(), ahead_at: 0 }))
    }

    fn writer(&self, path: &[String], at: Option<u64>) -> io::Result<Box<dyn super::Writer>> {
        let (handle, pos) = match at {
            None => (self.c.value::<u32>(&Req::Create { path: path.to_vec() })?, 0),
            Some(n) => (self.c.value::<u32>(&Req::Reopen { path: path.to_vec(), at: n })?, n),
        };
        Ok(Box::new(MtpWriter { c: self.c.clone(), handle, pos, buf: Vec::with_capacity(PIECE), open: true }))
    }

    fn mkdir(&self, path: &[String]) -> io::Result<()> {
        self.c.call(&Req::Mkdir { path: path.to_vec() }, &[]).map(drop)
    }

    fn rename(&self, from: &[String], to: &[String]) -> io::Result<()> {
        self.c.call(&Req::Rename { from: from.to_vec(), to: to.to_vec() }, &[]).map(drop)
    }

    fn remove(&self, path: &[String], dir: bool) -> io::Result<()> {
        self.c.call(&Req::Remove { path: path.to_vec(), dir }, &[]).map(drop)
    }

    fn space(&self, path: &[String]) -> Option<(u64, u64)> {
        #[derive(Deserialize)]
        struct Space {
            free: u64,
            total: u64,
        }
        let s: Space = self.c.value(&Req::Space { path: path.to_vec() }).ok()?;
        Some((s.free, s.total))
    }

    /// A phone sets the date itself when a file is written (Android's MTP server takes no
    /// other).
    fn set_mtime(&self, _path: &[String], _mtime: i64) {}

    fn is_top(&self, path: &[String]) -> bool {
        path.is_empty()
    }

    /// A device without Android's editing operations (a camera, an iPhone), or a read-only
    /// storage, gets no write actions; when the broker cannot say, writes answer for themselves.
    fn writable(&self, path: &[String]) -> bool {
        self.c.value::<bool>(&Req::Writable { path: path.to_vec() }).unwrap_or(true)
    }
}

struct MtpReader {
    c: Arc<Client>,
    handle: u32,
    size: u64,
    mtime: i64,
    pos: u64,
    /// one piece read ahead, from `ahead_at`: reads smaller than a piece (a zip's 256 KiB,
    /// `read_to_end` growing from a few bytes) are served from it, so each round trip to the
    /// broker and the device moves a whole piece
    ahead: Vec<u8>,
    ahead_at: u64,
}

impl MtpReader {
    /// What [`Self::ahead`] holds from `pos` on (nothing when `pos` is outside it).
    fn buffered(&self) -> &[u8] {
        match self.pos.checked_sub(self.ahead_at) {
            Some(skip) if skip < self.ahead.len() as u64 => &self.ahead[skip as usize..],
            _ => &[],
        }
    }

    /// The next piece from `pos`, at most [`PIECE`] bytes.
    fn piece(&self) -> io::Result<Vec<u8>> {
        let want = (PIECE as u64).min(self.size - self.pos) as u32;
        let (_, bytes) = self.c.call(&Req::Read { handle: self.handle, offset: self.pos, len: want }, &[])?;
        if bytes.is_empty() {
            // the file got shorter on the phone meanwhile
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, t!("the file changed on the device during the copy")));
        }
        Ok(bytes)
    }
}

impl Read for MtpReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.pos >= self.size || buf.is_empty() {
            return Ok(0);
        }
        if self.buffered().is_empty() {
            self.ahead = self.piece()?;
            self.ahead_at = self.pos;
        }
        let have = self.buffered();
        let n = have.len().min(buf.len());
        buf[..n].copy_from_slice(&have[..n]);
        self.pos += n as u64;
        Ok(n)
    }
}

impl Seek for MtpReader {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        let pos = match to {
            SeekFrom::Start(n) => Some(n),
            SeekFrom::End(d) => self.size.checked_add_signed(d),
            SeekFrom::Current(d) => self.pos.checked_add_signed(d),
        };
        self.pos = pos.ok_or_else(|| io::Error::from_raw_os_error(libc::EINVAL))?;
        Ok(self.pos)
    }
}

impl super::Reader for MtpReader {
    fn len(&self) -> u64 {
        self.size
    }
    fn ident(&self) -> Ident {
        Ident { size: self.size, mtime: self.mtime, change: 0 }
    }
    fn next_block(&mut self, buf: &mut Vec<u8>) -> io::Result<usize> {
        if self.pos >= self.size {
            buf.clear();
            return Ok(0);
        }
        // what a read left ahead goes first, without another round trip
        let skip = self.pos.checked_sub(self.ahead_at).filter(|s| *s < self.ahead.len() as u64);
        let bytes = match skip {
            Some(skip) => {
                let mut rest = std::mem::take(&mut self.ahead);
                rest.drain(..skip as usize);
                rest
            }
            None => self.piece()?,
        };
        self.pos += bytes.len() as u64;
        *buf = bytes;
        Ok(buf.len())
    }
}

struct MtpWriter {
    c: Arc<Client>,
    handle: u32,
    /// where the bytes in `buf` go
    pos: u64,
    buf: Vec<u8>,
    open: bool,
}

impl MtpWriter {
    fn send(&mut self) -> io::Result<()> {
        if self.buf.is_empty() {
            return Ok(());
        }
        self.c.call(&Req::Write { handle: self.handle, offset: self.pos }, &self.buf)?;
        self.pos += self.buf.len() as u64;
        self.buf.clear();
        Ok(())
    }
}

impl Write for MtpWriter {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        let room = PIECE - self.buf.len();
        let n = data.len().min(room);
        self.buf.extend_from_slice(&data[..n]);
        if self.buf.len() >= PIECE {
            self.send()?;
        }
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.send()
    }
}

impl super::Writer for MtpWriter {
    fn finish(mut self: Box<Self>) -> io::Result<()> {
        self.send()?;
        self.open = false;
        self.c.call(&Req::Close { handle: self.handle }, &[]).map(drop)
    }
}

impl Drop for MtpWriter {
    /// A writer dropped without `finish` (an error, a cancel) still ends the edit, so the
    /// phone does not keep the file half open; what was written stays, as on a server.
    fn drop(&mut self) {
        if self.open {
            let _ = self.c.call(&Req::Close { handle: self.handle }, &[]);
        }
    }
}

#[cfg(test)]
mod link_tests {
    use super::*;
    use std::os::fd::AsRawFd;

    #[test]
    fn links_name_descriptors_past_the_standard_ones() {
        assert_eq!(parse_links("mtp-1=10;mtp-2=11"), vec![("mtp-1", 10), ("mtp-2", 11)]);
        assert_eq!(parse_links(";mtp-1=2;mtp-2=x;bare;mtp-3=12;"), vec![("mtp-3", 12)]);
        assert!(parse_links("").is_empty());
    }

    /// A broker's socket handed over inheritable is made close-on-exec, so no program the
    /// worker runs gets it.
    #[test]
    fn broker_sockets_are_not_inherited() {
        let (a, _b) = UnixStream::pair().unwrap();
        let fd = a.as_raw_fd();
        // SAFETY: the flags of a descriptor this test holds open
        let flags = || unsafe { libc::fcntl(fd, libc::F_GETFD) };
        // as rynasd hands it over: inheritable
        // SAFETY: as above
        unsafe { libc::fcntl(fd, libc::F_SETFD, flags() & !libc::FD_CLOEXEC) };
        assert_eq!(flags() & libc::FD_CLOEXEC, 0);
        mark_close_on_exec(fd);
        assert_ne!(flags() & libc::FD_CLOEXEC, 0);
        // a number that is not open: nothing happens
        mark_close_on_exec(1 << 20);
    }
}
