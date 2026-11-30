//! PTP/MTP over USB: the containers, the codes rynas uses and the datasets it reads, with
//! nothing of the transport (see [`super::usb`]).
//!
//! Every number is little endian. A container is `length: u32, type: u16, code: u16,
//! transaction: u32` and then its parameters (command, response: up to five `u32`) or its
//! bytes (data). A string is a count of UTF-16 units including the final NUL (0: empty),
//! then the units; an array a `u32` count, then the items.

use std::io;

pub const HEADER: usize = 12;

pub const TYPE_COMMAND: u16 = 1;
pub const TYPE_DATA: u16 = 2;
pub const TYPE_RESPONSE: u16 = 3;
pub const TYPE_EVENT: u16 = 4;

/// The operations rynas sends.
pub mod op {
    pub const GET_DEVICE_INFO: u16 = 0x1001;
    pub const OPEN_SESSION: u16 = 0x1002;
    pub const CLOSE_SESSION: u16 = 0x1003;
    pub const GET_STORAGE_IDS: u16 = 0x1004;
    pub const GET_STORAGE_INFO: u16 = 0x1005;
    pub const GET_OBJECT_HANDLES: u16 = 0x1007;
    pub const GET_OBJECT_INFO: u16 = 0x1008;
    pub const DELETE_OBJECT: u16 = 0x100B;
    pub const SEND_OBJECT_INFO: u16 = 0x100C;
    pub const SEND_OBJECT: u16 = 0x100D;
    pub const GET_DEVICE_PROP_VALUE: u16 = 0x1015;
    pub const MOVE_OBJECT: u16 = 0x1019;
    pub const GET_PARTIAL_OBJECT: u16 = 0x101B;
    pub const GET_OBJECT_PROP_VALUE: u16 = 0x9803;
    pub const SET_OBJECT_PROP_VALUE: u16 = 0x9804;
    pub const GET_OBJECT_PROP_LIST: u16 = 0x9805;
    /// Android's extensions (AOSP `MtpServer`): reading at a 64-bit offset, and editing a
    /// file in place, which is how rynas writes (an upload in pieces resumes where it
    /// stopped, see [`super::super::device`]).
    pub const GET_PARTIAL_OBJECT_64: u16 = 0x95C1;
    pub const SEND_PARTIAL_OBJECT: u16 = 0x95C2;
    pub const TRUNCATE_OBJECT: u16 = 0x95C3;
    pub const BEGIN_EDIT_OBJECT: u16 = 0x95C4;
    pub const END_EDIT_OBJECT: u16 = 0x95C5;
}

/// The responses rynas tells apart.
pub mod rc {
    pub const OK: u16 = 0x2001;
    pub const GENERAL_ERROR: u16 = 0x2002;
    pub const SESSION_NOT_OPEN: u16 = 0x2003;
    pub const OPERATION_NOT_SUPPORTED: u16 = 0x2005;
    pub const INVALID_STORAGE_ID: u16 = 0x2008;
    pub const INVALID_OBJECT_HANDLE: u16 = 0x2009;
    pub const INVALID_OBJECT_FORMAT: u16 = 0x200B;
    pub const STORE_FULL: u16 = 0x200C;
    pub const OBJECT_WRITE_PROTECTED: u16 = 0x200D;
    pub const STORE_READ_ONLY: u16 = 0x200E;
    pub const ACCESS_DENIED: u16 = 0x200F;
    pub const STORE_NOT_AVAILABLE: u16 = 0x2013;
    pub const SPECIFICATION_BY_FORMAT_UNSUPPORTED: u16 = 0x2014;
    pub const DEVICE_BUSY: u16 = 0x2019;
    pub const INVALID_PARENT_OBJECT: u16 = 0x201A;
    pub const INVALID_PARAMETER: u16 = 0x201D;
    pub const SESSION_ALREADY_OPEN: u16 = 0x201E;
    pub const TRANSACTION_CANCELLED: u16 = 0x201F;
    pub const INVALID_OBJECT_PROP_CODE: u16 = 0xA801;
    pub const INVALID_OBJECT_PROP_FORMAT: u16 = 0xA802;
    pub const INVALID_OBJECT_PROP_VALUE: u16 = 0xA803;
    pub const SPECIFICATION_BY_GROUP_UNSUPPORTED: u16 = 0xA807;
    pub const SPECIFICATION_BY_DEPTH_UNSUPPORTED: u16 = 0xA808;
    pub const OBJECT_TOO_LARGE: u16 = 0xA809;
}

/// Object properties.
pub mod prop {
    pub const OBJECT_FORMAT: u16 = 0xDC02;
    pub const OBJECT_SIZE: u16 = 0xDC04;
    pub const OBJECT_FILE_NAME: u16 = 0xDC07;
    pub const DATE_MODIFIED: u16 = 0xDC09;
    pub const PARENT_OBJECT: u16 = 0xDC0B;
    /// a device property: the name the owner gave the phone
    pub const DEVICE_FRIENDLY_NAME: u16 = 0xD402;
}

pub const FORMAT_UNDEFINED: u16 = 0x3000;
pub const FORMAT_ASSOCIATION: u16 = 0x3001;
pub const ASSOCIATION_GENERIC_FOLDER: u16 = 0x0001;

/// The parent of an object at the top of a storage, as a parameter of `GetObjectHandles`
/// (devices list what is at the top for it; 0 there would mean every object).
pub const ROOT: u32 = 0xFFFF_FFFF;

/// A response that was not OK, with the operation it answered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Refused {
    pub op: u16,
    pub code: u16,
}

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "the device answered 0x{:04X} to operation 0x{:04X}", self.code, self.op)
    }
}

impl std::error::Error for Refused {}

impl Refused {
    /// The error number a file manager understands.
    pub fn errno(&self) -> i32 {
        match self.code {
            rc::INVALID_OBJECT_HANDLE | rc::INVALID_STORAGE_ID | rc::INVALID_PARENT_OBJECT => libc::ENOENT,
            rc::STORE_FULL => libc::ENOSPC,
            rc::STORE_READ_ONLY => libc::EROFS,
            rc::OBJECT_WRITE_PROTECTED | rc::ACCESS_DENIED => libc::EACCES,
            rc::DEVICE_BUSY => libc::EBUSY,
            rc::OPERATION_NOT_SUPPORTED | rc::SPECIFICATION_BY_FORMAT_UNSUPPORTED => libc::ENOTSUP,
            // a memory card taken out: its paths are gone, the device is still there (ENODEV
            // would end the broker as if it were unplugged)
            rc::STORE_NOT_AVAILABLE => libc::ENOENT,
            rc::OBJECT_TOO_LARGE => libc::EFBIG,
            rc::INVALID_PARAMETER | rc::INVALID_OBJECT_PROP_VALUE | rc::INVALID_OBJECT_FORMAT => libc::EINVAL,
            _ => libc::EIO,
        }
    }

    pub fn into_io(self) -> io::Error {
        io::Error::new(io::Error::from_raw_os_error(self.errno()).kind(), self)
    }
}

/// The error a [`Refused`] response carries, when `e` is one.
pub fn refused(e: &io::Error) -> Option<Refused> {
    e.get_ref().and_then(|r| r.downcast_ref::<Refused>()).copied()
}

/// Fails with `EPROTO`: the device sent what the protocol does not allow.
pub fn malformed(what: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, format!("malformed MTP answer: {what}"))
}

/// A container header and what follows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Container {
    pub kind: u16,
    pub code: u16,
    pub transaction: u32,
    pub payload: Vec<u8>,
}

impl Container {
    /// The parameters of a command or a response.
    pub fn params(&self) -> Vec<u32> {
        self.payload.as_chunks::<4>().0.iter().take(5).map(|c| u32::from_le_bytes(*c)).collect()
    }
}

/// A command or a response container, whole.
pub fn encode(kind: u16, code: u16, transaction: u32, params: &[u32]) -> Vec<u8> {
    let mut b = header(kind, code, transaction, (params.len() * 4) as u64);
    for p in params {
        b.extend_from_slice(&p.to_le_bytes());
    }
    b
}

/// The header of a container of `len` bytes after it (`0xFFFFFFFF` in the length field when
/// the whole is larger than 4 GiB: the receiver reads until the short packet).
pub fn header(kind: u16, code: u16, transaction: u32, len: u64) -> Vec<u8> {
    let total = len + HEADER as u64;
    let field = u32::try_from(total).unwrap_or(u32::MAX);
    let mut b = Vec::with_capacity(HEADER + 20);
    b.extend_from_slice(&field.to_le_bytes());
    b.extend_from_slice(&kind.to_le_bytes());
    b.extend_from_slice(&code.to_le_bytes());
    b.extend_from_slice(&transaction.to_le_bytes());
    b
}

/// The fields of a header: total length (as sent), type, code, transaction.
pub fn parse_header(b: &[u8]) -> io::Result<(u32, u16, u16, u32)> {
    if b.len() < HEADER {
        return Err(malformed("short header"));
    }
    let len = u32::from_le_bytes([b[0], b[1], b[2], b[3]]);
    let kind = u16::from_le_bytes([b[4], b[5]]);
    let code = u16::from_le_bytes([b[6], b[7]]);
    let tid = u32::from_le_bytes([b[8], b[9], b[10], b[11]]);
    if (len as usize) < HEADER {
        return Err(malformed("length below the header"));
    }
    Ok((len, kind, code, tid))
}

/// Reads a dataset front to back; every read past the end is an error, never a panic.
pub struct Cursor<'a> {
    b: &'a [u8],
    at: usize,
}

impl<'a> Cursor<'a> {
    pub fn new(b: &'a [u8]) -> Self {
        Self { b, at: 0 }
    }

    pub fn left(&self) -> usize {
        self.b.len() - self.at
    }

    pub fn bytes(&mut self, n: usize) -> io::Result<&'a [u8]> {
        let end = self.at.checked_add(n).filter(|e| *e <= self.b.len()).ok_or_else(|| malformed("dataset too short"))?;
        let s = &self.b[self.at..end];
        self.at = end;
        Ok(s)
    }

    pub fn u8(&mut self) -> io::Result<u8> {
        Ok(self.bytes(1)?[0])
    }
    pub fn u16(&mut self) -> io::Result<u16> {
        let s = self.bytes(2)?;
        Ok(u16::from_le_bytes([s[0], s[1]]))
    }
    pub fn u32(&mut self) -> io::Result<u32> {
        let s = self.bytes(4)?;
        Ok(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
    }
    pub fn u64(&mut self) -> io::Result<u64> {
        let s = self.bytes(8)?;
        let mut a = [0u8; 8];
        a.copy_from_slice(s);
        Ok(u64::from_le_bytes(a))
    }

    /// A PTP string, its final NUL dropped; units that are no valid UTF-16 become U+FFFD.
    pub fn string(&mut self) -> io::Result<String> {
        let n = self.u8()? as usize;
        let raw = self.bytes(n * 2)?;
        let mut units: Vec<u16> = raw.as_chunks::<2>().0.iter().map(|c| u16::from_le_bytes(*c)).collect();
        while units.last() == Some(&0) {
            units.pop();
        }
        Ok(String::from_utf16_lossy(&units))
    }

    pub fn u16_array(&mut self) -> io::Result<Vec<u16>> {
        let n = self.u32()? as usize;
        // a count larger than what is left is a lie, not a reason to allocate
        if n.saturating_mul(2) > self.left() {
            return Err(malformed("array longer than the dataset"));
        }
        (0..n).map(|_| self.u16()).collect()
    }

    pub fn u32_array(&mut self) -> io::Result<Vec<u32>> {
        let n = self.u32()? as usize;
        if n.saturating_mul(4) > self.left() {
            return Err(malformed("array longer than the dataset"));
        }
        (0..n).map(|_| self.u32()).collect()
    }

    /// Skips a value of the PTP data type `ty` (see [`Cursor::value`]).
    pub fn skip(&mut self, ty: u16) -> io::Result<()> {
        self.value(ty).map(drop)
    }

    /// A value of the PTP data type `ty`: integers as `u64` (128-bit ones keep their low
    /// half), strings as text, arrays skipped (`Value::Other`).
    pub fn value(&mut self, ty: u16) -> io::Result<Value> {
        let width = |t: u16| -> Option<usize> {
            Some(match t {
                0x0001 | 0x0002 => 1,
                0x0003 | 0x0004 => 2,
                0x0005 | 0x0006 => 4,
                0x0007 | 0x0008 => 8,
                0x0009 | 0x000A => 16,
                _ => return None,
            })
        };
        if ty == 0xFFFF {
            return Ok(Value::Text(self.string()?));
        }
        if ty & 0x4000 != 0 {
            let w = width(ty & !0x4000).ok_or_else(|| malformed("unknown array type"))?;
            let n = self.u32()? as usize;
            self.bytes(n.checked_mul(w).ok_or_else(|| malformed("array too long"))?)?;
            return Ok(Value::Other);
        }
        let w = width(ty).ok_or_else(|| malformed("unknown data type"))?;
        let s = self.bytes(w)?;
        let mut a = [0u8; 8];
        let n = w.min(8);
        a[..n].copy_from_slice(&s[..n]);
        Ok(Value::Int(u64::from_le_bytes(a)))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Value {
    Int(u64),
    Text(String),
    Other,
}

/// The most UTF-16 units a PTP string holds (a count byte of 255 with the final zero).
pub const MAX_STRING: usize = 254;

/// A PTP string, written; one longer than [`MAX_STRING`] is cut (names are checked before).
pub fn put_string(b: &mut Vec<u8>, s: &str) {
    if s.is_empty() {
        b.push(0);
        return;
    }
    let mut units: Vec<u16> = s.encode_utf16().take(MAX_STRING).collect();
    units.push(0);
    b.push(units.len() as u8);
    for u in units {
        b.extend_from_slice(&u.to_le_bytes());
    }
}

/// What the device says about itself (the parts rynas uses).
#[derive(Debug, Clone, Default)]
pub struct DeviceInfo {
    pub extensions: String,
    pub operations: Vec<u16>,
    pub device_props: Vec<u16>,
    pub manufacturer: String,
    pub model: String,
    pub serial: String,
}

impl DeviceInfo {
    pub fn parse(b: &[u8]) -> io::Result<Self> {
        let mut c = Cursor::new(b);
        c.u16()?; // standard version
        c.u32()?; // vendor extension id
        c.u16()?; // vendor extension version
        let extensions = c.string()?;
        c.u16()?; // functional mode
        let operations = c.u16_array()?;
        c.u16_array()?; // events
        let device_props = c.u16_array()?;
        c.u16_array()?; // capture formats
        c.u16_array()?; // playback formats
        let manufacturer = c.string()?;
        let model = c.string()?;
        c.string()?; // device version
        let serial = c.string().unwrap_or_default();
        Ok(Self { extensions, operations, device_props, manufacturer, model, serial })
    }

    pub fn supports(&self, op: u16) -> bool {
        self.operations.contains(&op)
    }

    /// Whether it edits files in place (Android's MTP server, Samsung's included, which
    /// names only its own extensions in the description): what writing needs here.
    pub fn edits_in_place(&self) -> bool {
        [op::SEND_PARTIAL_OBJECT, op::TRUNCATE_OBJECT, op::BEGIN_EDIT_OBJECT, op::END_EDIT_OBJECT].iter().all(|o| self.supports(*o))
    }
}

#[derive(Debug, Clone, Default)]
pub struct StorageInfo {
    pub storage_type: u16,
    pub access: u16,
    pub capacity: u64,
    pub free: u64,
    pub description: String,
    pub label: String,
}

impl StorageInfo {
    pub fn parse(b: &[u8]) -> io::Result<Self> {
        let mut c = Cursor::new(b);
        let storage_type = c.u16()?;
        c.u16()?; // filesystem type
        let access = c.u16()?;
        let capacity = c.u64()?;
        let free = c.u64()?;
        c.u32()?; // free space in objects
        let description = c.string()?;
        let label = c.string().unwrap_or_default();
        Ok(Self { storage_type, access, capacity, free, description, label })
    }

    /// 0: read-write; 1, 2: read-only
    pub fn writable(&self) -> bool {
        self.access == 0
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ObjectInfo {
    pub storage: u32,
    pub format: u16,
    /// 0xFFFFFFFF: larger than 4 GiB, the size is in the `ObjectSize` property
    pub size32: u32,
    pub parent: u32,
    pub name: String,
    pub modified: String,
}

impl ObjectInfo {
    pub fn parse(b: &[u8]) -> io::Result<Self> {
        let mut c = Cursor::new(b);
        let storage = c.u32()?;
        let format = c.u16()?;
        c.u16()?; // protection
        let size32 = c.u32()?;
        c.u16()?; // thumb format
        for _ in 0..6 {
            c.u32()?; // thumb size, thumb w/h, image w/h, bit depth
        }
        let parent = c.u32()?;
        c.u16()?; // association type
        c.u32()?; // association desc
        c.u32()?; // sequence number
        let name = c.string()?;
        c.string()?; // capture date
        let modified = c.string().unwrap_or_default();
        Ok(Self { storage, format, size32, parent, name, modified })
    }

    pub fn is_folder(&self) -> bool {
        self.format == FORMAT_ASSOCIATION
    }

    /// The dataset of `SendObjectInfo` for a new file or folder.
    pub fn encode_new(name: &str, folder: bool, size: u64) -> Vec<u8> {
        let mut b = Vec::with_capacity(64 + name.len() * 2);
        b.extend_from_slice(&0u32.to_le_bytes()); // storage: the device's choice
        b.extend_from_slice(&(if folder { FORMAT_ASSOCIATION } else { FORMAT_UNDEFINED }).to_le_bytes());
        b.extend_from_slice(&0u16.to_le_bytes()); // protection
        b.extend_from_slice(&u32::try_from(size).unwrap_or(u32::MAX).to_le_bytes());
        b.extend_from_slice(&0u16.to_le_bytes()); // thumb format
        for _ in 0..6 {
            b.extend_from_slice(&0u32.to_le_bytes());
        }
        b.extend_from_slice(&0u32.to_le_bytes()); // parent: from the operation's parameters
        b.extend_from_slice(&(if folder { ASSOCIATION_GENERIC_FOLDER } else { 0 }).to_le_bytes());
        b.extend_from_slice(&0u32.to_le_bytes()); // association desc
        b.extend_from_slice(&0u32.to_le_bytes()); // sequence
        put_string(&mut b, name);
        put_string(&mut b, ""); // capture date
        put_string(&mut b, ""); // modification date
        put_string(&mut b, ""); // keywords
        b
    }
}

/// A PTP date ("YYYYMMDDThhmmss", maybe with tenths and a zone) as Unix seconds: with a zone
/// as written, without one as the local time of this machine (`local` turns the fields
/// into seconds the way `mktime` does). `None` for anything else.
pub fn parse_date(s: &str, local: impl Fn([i32; 6]) -> Option<i64>) -> Option<i64> {
    let b = s.as_bytes();
    if b.len() < 15 || b[8] != b'T' {
        return None;
    }
    let num = |r: std::ops::Range<usize>| -> Option<i32> { std::str::from_utf8(&b[r]).ok()?.parse().ok() };
    let f = [num(0..4)?, num(4..6)?, num(6..8)?, num(9..11)?, num(11..13)?, num(13..15)?];
    if !(1..=12).contains(&f[1]) || !(1..=31).contains(&f[2]) || f[3] > 23 || f[4] > 59 || f[5] > 60 {
        return None;
    }
    let mut rest = &s[15..];
    if let Some(r) = rest.strip_prefix('.') {
        rest = r.trim_start_matches(|c: char| c.is_ascii_digit());
    }
    let utc = || days_from_civil(f[0], f[1] as u32, f[2] as u32) * 86_400 + i64::from(f[3]) * 3600 + i64::from(f[4]) * 60 + i64::from(f[5]);
    match rest.as_bytes() {
        [] => local(f),
        [b'Z'] => Some(utc()),
        [sign @ (b'+' | b'-'), h1, h2, m1, m2] => {
            let digits = [*h1, *h2, *m1, *m2];
            if !digits.iter().all(u8::is_ascii_digit) {
                return None;
            }
            let off = i64::from((h1 - b'0') * 10 + (h2 - b'0')) * 3600 + i64::from((m1 - b'0') * 10 + (m2 - b'0')) * 60;
            Some(if *sign == b'+' { utc() - off } else { utc() + off })
        }
        _ => None,
    }
}

/// Days since 1970-01-01 of a date of the proleptic Gregorian calendar.
fn days_from_civil(y: i32, m: u32, d: u32) -> i64 {
    let y = i64::from(y) - i64::from(m <= 2);
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = i64::from((m + 9) % 12);
    let doy = (153 * mp + 2) / 5 + i64::from(d) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn containers_round_trip() {
        let c = encode(TYPE_COMMAND, op::GET_OBJECT_HANDLES, 7, &[0x10001, 0, ROOT]);
        assert_eq!(c.len(), HEADER + 12);
        let (len, kind, code, tid) = parse_header(&c).unwrap();
        assert_eq!((len as usize, kind, code, tid), (c.len(), TYPE_COMMAND, op::GET_OBJECT_HANDLES, 7));
        let whole = Container { kind, code, transaction: tid, payload: c[HEADER..].to_vec() };
        assert_eq!(whole.params(), vec![0x10001, 0, ROOT]);
        // a data phase over 4 GiB says so in the length field
        assert_eq!(&header(TYPE_DATA, 0, 1, 5 << 30)[..4], &u32::MAX.to_le_bytes());
    }

    #[test]
    fn strings_and_arrays() {
        let mut b = Vec::new();
        put_string(&mut b, "Foto è");
        put_string(&mut b, "");
        b.extend_from_slice(&2u32.to_le_bytes());
        b.extend_from_slice(&5u32.to_le_bytes());
        b.extend_from_slice(&9u32.to_le_bytes());
        let mut c = Cursor::new(&b);
        assert_eq!(c.string().unwrap(), "Foto è");
        assert_eq!(c.string().unwrap(), "");
        assert_eq!(c.u32_array().unwrap(), vec![5, 9]);
        assert!(c.u8().is_err(), "past the end is an error");
        // a count that lies is refused, not allocated
        let mut c = Cursor::new(&[0xFF, 0xFF, 0xFF, 0x7F, 1, 2]);
        assert!(c.u32_array().is_err());
    }

    #[test]
    fn object_info_round_trip() {
        let b = ObjectInfo::encode_new("DCIM", true, 0);
        let o = ObjectInfo::parse(&b).unwrap();
        assert!(o.is_folder());
        assert_eq!(o.name, "DCIM");
        let o = ObjectInfo::parse(&ObjectInfo::encode_new("a.bin", false, 6 << 30)).unwrap();
        assert_eq!((o.is_folder(), o.size32), (false, u32::MAX));
    }

    #[test]
    fn dates() {
        let never = |_| None;
        assert_eq!(parse_date("20261129T221500Z", never), Some(1_795_990_500));
        assert_eq!(parse_date("20261129T231500.5+0100", never), Some(1_795_990_500));
        assert_eq!(parse_date("20261129T221500", |f| Some(i64::from(f[0]))), Some(2026));
        for bad in ["", "2026", "20261329T221500Z", "20261129 221500Z", "20261129T221500+01"] {
            assert_eq!(parse_date(bad, never), None, "{bad:?}");
        }
    }

    #[test]
    fn values_of_each_type() {
        let mut b = vec![0x34, 0x12];
        b.extend_from_slice(&[1, 0, 0, 0, 0, 0, 0, 0, 2, 0, 0, 0, 0, 0, 0, 0]);
        b.extend_from_slice(&2u32.to_le_bytes());
        b.extend_from_slice(&[1, 0, 2, 0]);
        let mut c = Cursor::new(&b);
        assert_eq!(c.value(0x0004).unwrap(), Value::Int(0x1234));
        assert_eq!(c.value(0x000A).unwrap(), Value::Int(1), "a 128-bit value keeps its low half");
        assert_eq!(c.value(0x4004).unwrap(), Value::Other);
        assert_eq!(c.left(), 0);
        assert!(Cursor::new(&[0]).value(0x0042).is_err());
    }
}
