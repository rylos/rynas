//! Low-level box writing ([`BoxBuf`]) and box walking over byte slices ([`iter_boxes`]).

use crate::error::{Error, Result, invalid};

/// A growing buffer with nested boxes whose sizes are patched when they are closed.
#[derive(Debug, Default)]
pub(crate) struct BoxBuf {
    pub(crate) buf: Vec<u8>,
}

impl BoxBuf {
    pub(crate) fn new() -> Self {
        Self {
            buf: Vec::with_capacity(1024),
        }
    }

    /// Opens a box; returns its start for [`BoxBuf::end`].
    pub(crate) fn start(&mut self, typ: &[u8; 4]) -> usize {
        let pos = self.buf.len();
        self.buf.extend_from_slice(&[0, 0, 0, 0]);
        self.buf.extend_from_slice(typ);
        pos
    }

    /// Opens a full box (version + 24-bit flags).
    pub(crate) fn start_full(&mut self, typ: &[u8; 4], version: u8, flags: u32) -> usize {
        let pos = self.start(typ);
        self.u32((u32::from(version) << 24) | (flags & 0x00ff_ffff));
        pos
    }

    /// Closes the box opened at `pos`.
    pub(crate) fn end(&mut self, pos: usize) {
        let size = u32::try_from(self.buf.len() - pos).expect("box larger than 4 GiB");
        self.buf[pos..pos + 4].copy_from_slice(&size.to_be_bytes());
    }

    pub(crate) fn u8(&mut self, v: u8) {
        self.buf.push(v);
    }
    pub(crate) fn u16(&mut self, v: u16) {
        self.buf.extend_from_slice(&v.to_be_bytes());
    }
    pub(crate) fn u32(&mut self, v: u32) {
        self.buf.extend_from_slice(&v.to_be_bytes());
    }
    pub(crate) fn u64(&mut self, v: u64) {
        self.buf.extend_from_slice(&v.to_be_bytes());
    }
    pub(crate) fn i32(&mut self, v: i32) {
        self.buf.extend_from_slice(&v.to_be_bytes());
    }
    pub(crate) fn bytes(&mut self, v: &[u8]) {
        self.buf.extend_from_slice(v);
    }
    pub(crate) fn zeros(&mut self, n: usize) {
        self.buf.resize(self.buf.len() + n, 0);
    }
    pub(crate) fn len(&self) -> usize {
        self.buf.len()
    }
    /// Overwrites a u32 already written at `pos`.
    pub(crate) fn patch_u32(&mut self, pos: usize, v: u32) {
        self.buf[pos..pos + 4].copy_from_slice(&v.to_be_bytes());
    }
}

/// A box header as found in a file: type, total size and header size.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BoxHeader {
    /// Four-character type.
    pub typ: [u8; 4],
    /// Size of the whole box, header included; `None` for "extends to the end of the file".
    pub size: Option<u64>,
    /// 8, or 16 with a 64-bit size.
    pub header_len: u8,
}

impl BoxHeader {
    /// Parses a header from at least 8 (16 for a 64-bit size) bytes; `Ok(None)` when more
    /// bytes are needed.
    pub fn parse(data: &[u8]) -> Result<Option<BoxHeader>> {
        if data.len() < 8 {
            return Ok(None);
        }
        let size32 = u32::from_be_bytes([data[0], data[1], data[2], data[3]]);
        let typ = [data[4], data[5], data[6], data[7]];
        match size32 {
            0 => Ok(Some(BoxHeader {
                typ,
                size: None,
                header_len: 8,
            })),
            1 => {
                if data.len() < 16 {
                    return Ok(None);
                }
                let size = u64::from_be_bytes(data[8..16].try_into().expect("8 bytes"));
                if size < 16 {
                    return invalid("box size smaller than its header");
                }
                Ok(Some(BoxHeader {
                    typ,
                    size: Some(size),
                    header_len: 16,
                }))
            }
            s if s < 8 => invalid("box size smaller than its header"),
            s => Ok(Some(BoxHeader {
                typ,
                size: Some(u64::from(s)),
                header_len: 8,
            })),
        }
    }
}

/// Iterator over the boxes inside a byte slice: `(type, body)`.
#[derive(Debug, Clone)]
pub struct BoxIter<'a> {
    data: &'a [u8],
}

impl<'a> Iterator for BoxIter<'a> {
    type Item = Result<([u8; 4], &'a [u8])>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.data.is_empty() {
            return None;
        }
        let res = (|| {
            let h = BoxHeader::parse(self.data)?
                .ok_or_else(|| Error::Invalid("truncated box header".into()))?;
            let size = match h.size {
                None => self.data.len(),
                Some(s) => {
                    usize::try_from(s).map_err(|_| Error::Invalid("box too large".into()))?
                }
            };
            if size > self.data.len() {
                return invalid(format!(
                    "box {} runs past its parent",
                    String::from_utf8_lossy(&h.typ)
                ));
            }
            let body = &self.data[usize::from(h.header_len)..size];
            self.data = &self.data[size..];
            Ok((h.typ, body))
        })();
        if res.is_err() {
            self.data = &[];
        }
        Some(res)
    }
}

/// The boxes contained in `data` (a file region or a container box's body).
pub fn iter_boxes(data: &[u8]) -> BoxIter<'_> {
    BoxIter { data }
}

/// The body of the first child box of type `typ`.
pub(crate) fn find_box<'a>(data: &'a [u8], typ: &[u8; 4]) -> Result<Option<&'a [u8]>> {
    for b in iter_boxes(data) {
        let (t, body) = b?;
        if &t == typ {
            return Ok(Some(body));
        }
    }
    Ok(None)
}

/// A cursor over a box body for reading big-endian fields.
#[derive(Debug, Clone)]
pub(crate) struct Fields<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Fields<'a> {
    pub(crate) fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }
    pub(crate) fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        let s = self
            .data
            .get(self.pos..self.pos + n)
            .ok_or_else(|| Error::Invalid("box shorter than its fields".into()))?;
        self.pos += n;
        Ok(s)
    }
    pub(crate) fn skip(&mut self, n: usize) -> Result<()> {
        self.take(n).map(|_| ())
    }
    pub(crate) fn u16(&mut self) -> Result<u16> {
        Ok(u16::from_be_bytes(
            self.take(2)?.try_into().expect("2 bytes"),
        ))
    }
    pub(crate) fn u32(&mut self) -> Result<u32> {
        Ok(u32::from_be_bytes(
            self.take(4)?.try_into().expect("4 bytes"),
        ))
    }
    pub(crate) fn u64(&mut self) -> Result<u64> {
        Ok(u64::from_be_bytes(
            self.take(8)?.try_into().expect("8 bytes"),
        ))
    }
    /// Version and flags of a full box.
    pub(crate) fn full(&mut self) -> Result<(u8, u32)> {
        let v = self.u32()?;
        Ok(((v >> 24) as u8, v & 0x00ff_ffff))
    }
    pub(crate) fn rest(&self) -> &'a [u8] {
        &self.data[self.pos.min(self.data.len())..]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nested_boxes_get_their_sizes() {
        let mut b = BoxBuf::new();
        let outer = b.start(b"moov");
        let inner = b.start_full(b"mvhd", 1, 0x000102);
        b.u32(7);
        b.end(inner);
        b.end(outer);
        assert_eq!(b.buf.len(), 8 + 16);
        assert_eq!(&b.buf[..8], &[0, 0, 0, 24, b'm', b'o', b'o', b'v']);
        assert_eq!(
            &b.buf[8..20],
            &[0, 0, 0, 16, b'm', b'v', b'h', b'd', 1, 0, 1, 2]
        );
        let (t, body) = iter_boxes(&b.buf).next().unwrap().unwrap();
        assert_eq!(&t, b"moov");
        let mvhd = find_box(body, b"mvhd").unwrap().unwrap();
        let mut f = Fields::new(mvhd);
        assert_eq!(f.full().unwrap(), (1, 0x102));
        assert_eq!(f.u32().unwrap(), 7);
        assert!(f.u32().is_err());
    }

    #[test]
    fn parses_headers() {
        assert_eq!(BoxHeader::parse(&[0, 0, 0, 8]).unwrap(), None);
        let h = BoxHeader::parse(&[0, 0, 0, 0, b'm', b'd', b'a', b't'])
            .unwrap()
            .unwrap();
        assert_eq!(h.size, None);
        let large = [0, 0, 0, 1, b'm', b'd', b'a', b't', 0, 0, 0, 1, 0, 0, 0, 0];
        let h = BoxHeader::parse(&large).unwrap().unwrap();
        assert_eq!((h.size, h.header_len), (Some(1 << 32), 16));
        assert_eq!(BoxHeader::parse(&large[..12]).unwrap(), None);
        assert!(BoxHeader::parse(&[0, 0, 0, 4, b'f', b'r', b'e', b'e']).is_err());
    }

    #[test]
    fn iteration_stops_on_overrun() {
        let data = [0, 0, 0, 9, b'f', b'r', b'e', b'e'];
        let mut it = iter_boxes(&data);
        assert!(it.next().unwrap().is_err());
        assert!(it.next().is_none());
    }
}
