//! What a worker and a device's broker say to each other over their socket: frames of a JSON
//! head and some bytes (`u32` length, head, `u32` length, bytes; little endian).

use std::io::{self, Read, Write};

use serde::{Deserialize, Serialize};

/// The most a frame's head may hold.
const MAX_HEAD: usize = 1 << 20;
/// The most bytes a frame carries: one piece of a file.
pub const MAX_DATA: usize = 8 << 20;
/// The piece a reader asks for and a writer sends.
pub const PIECE: usize = 2 << 20;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Entry {
    pub name: String,
    pub dir: bool,
    pub size: u64,
    pub mtime: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Req {
    /// the device's name and whether it can be written to
    Hello,
    List { path: Vec<String> },
    Stat { path: Vec<String> },
    /// a file to read: its handle and entry
    Open { path: Vec<String> },
    Read { handle: u32, offset: u64, len: u32 },
    /// a new empty file open for writing, replacing any: its handle
    Create { path: Vec<String> },
    /// an existing file open for writing from `at`: its handle
    Reopen { path: Vec<String>, at: u64 },
    /// the bytes of the frame, at `offset`
    Write { handle: u32, offset: u64 },
    Close { handle: u32 },
    Mkdir { path: Vec<String> },
    Rename { from: Vec<String>, to: Vec<String> },
    Remove { path: Vec<String>, dir: bool },
    Space { path: Vec<String> },
    /// whether the device and the storage `path` is on can be written to
    Writable { path: Vec<String> },
}

/// An answer: `ok` with the value, or the error number and a message.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Resp {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ok: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub errno: Option<i32>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub msg: String,
}

impl Resp {
    pub fn ok(v: impl Serialize) -> Self {
        Self { ok: Some(serde_json::to_value(v).unwrap_or_default()), ..Default::default() }
    }

    /// The error number of `e`: its own, or the one of the device's refusal it carries (a
    /// full phone, a file gone, access denied), so the worker can word it; else EIO.
    pub fn err(e: &io::Error) -> Self {
        let errno = e.raw_os_error().or_else(|| super::ptp::refused(e).map(|r| r.errno())).unwrap_or(libc::EIO);
        Self { ok: None, errno: Some(errno), msg: e.to_string() }
    }

    /// The value, or the error the broker sent as an `io::Error` of the same number.
    pub fn into_result(self) -> io::Result<serde_json::Value> {
        match self.errno {
            // `"ok": null` reads back as no value: an answer without an error is a success
            None => Ok(self.ok.unwrap_or(serde_json::Value::Null)),
            Some(n) => Err(io::Error::new(io::Error::from_raw_os_error(n).kind(), Errno(n, self.msg))),
        }
    }
}

/// An error number that crossed the socket, with the broker's words.
#[derive(Debug)]
pub struct Errno(pub i32, pub String);

impl std::fmt::Display for Errno {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.1.is_empty() { write!(f, "{}", io::Error::from_raw_os_error(self.0)) } else { f.write_str(&self.1) }
    }
}

impl std::error::Error for Errno {}

/// The error number of `e`: its own, or the one that came over the socket.
pub fn errno_of(e: &io::Error) -> Option<i32> {
    e.raw_os_error().or_else(|| e.get_ref().and_then(|r| r.downcast_ref::<Errno>()).map(|x| x.0))
}

pub fn write_frame(w: &mut impl Write, head: &impl Serialize, data: &[u8]) -> io::Result<()> {
    let head = serde_json::to_vec(head).map_err(io::Error::other)?;
    let mut buf = Vec::with_capacity(8 + head.len() + data.len());
    buf.extend_from_slice(&(head.len() as u32).to_le_bytes());
    buf.extend_from_slice(&head);
    buf.extend_from_slice(&(data.len() as u32).to_le_bytes());
    buf.extend_from_slice(data);
    w.write_all(&buf)?;
    w.flush()
}

/// The next frame; `None` when the other side closed between frames.
pub fn read_frame<H: for<'de> Deserialize<'de>>(r: &mut impl Read) -> io::Result<Option<(H, Vec<u8>)>> {
    let mut n = [0u8; 4];
    match r.read_exact(&mut n) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    let len = u32::from_le_bytes(n) as usize;
    if len > MAX_HEAD {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "frame head too large"));
    }
    let mut head = vec![0u8; len];
    r.read_exact(&mut head)?;
    r.read_exact(&mut n)?;
    let dlen = u32::from_le_bytes(n) as usize;
    if dlen > MAX_DATA {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "frame data too large"));
    }
    let mut data = vec![0u8; dlen];
    r.read_exact(&mut data)?;
    let head = serde_json::from_slice(&head).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    Ok(Some((head, data)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_round_trip() {
        let mut buf = Vec::new();
        write_frame(&mut buf, &Req::Write { handle: 7, offset: 1 << 33 }, b"abc").unwrap();
        write_frame(&mut buf, &Resp::err(&io::Error::from_raw_os_error(libc::ENOSPC)), &[]).unwrap();
        let mut r = &buf[..];
        let (req, data) = read_frame::<Req>(&mut r).unwrap().unwrap();
        assert!(matches!(req, Req::Write { handle: 7, offset } if offset == 1 << 33));
        assert_eq!(data, b"abc");
        let (resp, _) = read_frame::<Resp>(&mut r).unwrap().unwrap();
        let e = resp.into_result().unwrap_err();
        assert_eq!(errno_of(&e), Some(libc::ENOSPC));
        assert!(read_frame::<Resp>(&mut r).unwrap().is_none(), "closed between frames");
        // a length that lies is refused before anything is allocated
        let mut bad: &[u8] = &[0xFF, 0xFF, 0xFF, 0xFF];
        assert!(read_frame::<Req>(&mut bad).is_err());
    }

    #[test]
    fn device_refusals_cross_with_their_error_numbers() {
        use super::super::ptp::{Refused, op, rc};
        let refusal = |code| Resp::err(&Refused { op: op::SEND_PARTIAL_OBJECT, code }.into_io()).errno;
        assert_eq!(refusal(rc::STORE_FULL), Some(libc::ENOSPC));
        assert_eq!(refusal(rc::INVALID_OBJECT_HANDLE), Some(libc::ENOENT));
        assert_eq!(refusal(rc::ACCESS_DENIED), Some(libc::EACCES));
        // a memory card taken out is not the device unplugged (which ends the broker)
        assert_eq!(refusal(rc::STORE_NOT_AVAILABLE), Some(libc::ENOENT));
        assert_eq!(Resp::err(&io::Error::other("odd")).errno, Some(libc::EIO));
    }
}
