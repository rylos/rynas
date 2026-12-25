//! The EXIF block of a HEIF file (HEIC, AVIF) found through its `meta` box, for files the
//! metadata library cannot read whole: phones (a Galaxy S25 among them) write the image data
//! (`mdat`, megabytes) before `meta`, at the end of the file.
//!
//! ISO/IEC 14496-12 and 23008-12: the top-level boxes are walked by seeking (only their
//! headers are read); `meta` (a few KiB) is read whole; `iinf` names the item of type `Exif`,
//! `iloc` gives its extents in the file (construction method 0); the item starts with the
//! 32-bit offset of the TIFF header. The TIFF bytes are returned, for the library to read as a
//! TIFF. Sizes are bounded, nothing is trusted.

use std::io::{Read, Seek, SeekFrom};

/// Larger `meta` boxes are not read (real ones are a few KiB; grids of tiles reach ~100 KiB).
const MAX_META: u64 = 4 << 20;
/// Larger EXIF items are not read.
const MAX_EXIF: u64 = 1 << 20;
/// Top-level boxes looked at before giving up.
const MAX_BOXES: usize = 64;

fn be(b: &[u8]) -> u64 {
    b.iter().fold(0, |n, x| (n << 8) | u64::from(*x))
}

/// The children of a box body: (type, body).
fn children(mut b: &[u8]) -> Vec<([u8; 4], &[u8])> {
    let mut out = Vec::new();
    while b.len() >= 8 {
        let mut size = be(&b[0..4]);
        let typ: [u8; 4] = b[4..8].try_into().unwrap_or_default();
        let mut head = 8;
        if size == 1 {
            if b.len() < 16 {
                break;
            }
            size = be(&b[8..16]);
            head = 16;
        } else if size == 0 {
            size = b.len() as u64;
        }
        if size < head as u64 || size > b.len() as u64 {
            break;
        }
        out.push((typ, &b[head..size as usize]));
        b = &b[size as usize..];
    }
    out
}

/// A cursor over a box body that never reads past its end.
struct Rd<'a>(&'a [u8]);

impl Rd<'_> {
    fn take(&mut self, n: usize) -> Option<u64> {
        if self.0.len() < n {
            return None;
        }
        let v = be(&self.0[..n]);
        self.0 = &self.0[n..];
        Some(v)
    }
}

/// The id of the `Exif` item in an `iinf` body.
fn exif_item(iinf: &[u8]) -> Option<u32> {
    let version = *iinf.first()?;
    let entries = &iinf[if version == 0 { 6 } else { 8 }.min(iinf.len())..];
    children(entries).into_iter().filter(|(t, _)| t == b"infe").find_map(|(_, e)| {
        let v = *e.first()?;
        let (id, at) = match v {
            2 => (be(e.get(4..6)?) as u32, 8),
            3 => (be(e.get(4..8)?) as u32, 10),
            _ => return None,
        };
        (e.get(at..at + 4)? == b"Exif").then_some(id)
    })
}

/// The extents (offset, length) of item `item` in an `iloc` body; only items stored in the
/// file itself (construction method 0).
fn extents(iloc: &[u8], item: u32) -> Option<Vec<(u64, u64)>> {
    let version = *iloc.first()?;
    let mut r = Rd(iloc.get(4..)?);
    let a = r.take(1)? as usize;
    let b = r.take(1)? as usize;
    let (off_size, len_size, base_size) = (a >> 4, a & 15, b >> 4);
    let index_size = if version == 1 || version == 2 { b & 15 } else { 0 };
    let count = if version < 2 { r.take(2)? } else { r.take(4)? };
    for _ in 0..count {
        let id = if version < 2 { r.take(2)? } else { r.take(4)? } as u32;
        let method = if version == 1 || version == 2 { r.take(2)? & 15 } else { 0 };
        r.take(2)?; // data reference index
        let base = r.take(base_size)?;
        let n = r.take(2)?;
        // extents that take no bytes: made up, only to keep this loop busy
        if n > 1 && index_size + off_size + len_size == 0 {
            return None;
        }
        let mut out = Vec::new();
        for _ in 0..n {
            r.take(index_size)?;
            let off = r.take(off_size)?;
            let len = r.take(len_size)?;
            out.push((base.checked_add(off)?, len));
        }
        if id == item {
            return (method == 0).then_some(out);
        }
    }
    None
}

/// The TIFF bytes of the EXIF block of a HEIF file, if it has one.
pub fn exif_tiff<R: Read + Seek>(f: &mut R) -> Option<Vec<u8>> {
    let end = f.seek(SeekFrom::End(0)).ok()?;
    let mut at = 0u64;
    let mut meta = None;
    for _ in 0..MAX_BOXES {
        if at.checked_add(8)? > end {
            break;
        }
        f.seek(SeekFrom::Start(at)).ok()?;
        let mut h = [0u8; 16];
        f.read_exact(&mut h[..8]).ok()?;
        let (mut size, mut head) = (be(&h[0..4]), 8u64);
        if size == 1 {
            f.read_exact(&mut h[8..16]).ok()?;
            size = be(&h[8..16]);
            head = 16;
        } else if size == 0 {
            size = end - at;
        }
        if size < head || at.checked_add(size)? > end {
            break;
        }
        if &h[4..8] == b"meta" {
            if size - head > MAX_META || size - head < 4 {
                return None;
            }
            let mut body = vec![0u8; (size - head) as usize];
            f.read_exact(&mut body).ok()?;
            meta = Some(body);
            break;
        }
        at += size;
    }
    let meta = meta?;
    // `meta` is a full box: version and flags first
    let boxes = children(&meta[4..]);
    let iinf = boxes.iter().find(|(t, _)| t == b"iinf")?.1;
    let iloc = boxes.iter().find(|(t, _)| t == b"iloc")?.1;
    let item = exif_item(iinf)?;
    let mut data = Vec::new();
    for (off, len) in extents(iloc, item)? {
        if len == 0 || (data.len() as u64).saturating_add(len) > MAX_EXIF || off.checked_add(len)? > end {
            return None;
        }
        f.seek(SeekFrom::Start(off)).ok()?;
        let mut part = vec![0u8; len as usize];
        f.read_exact(&mut part).ok()?;
        data.extend(part);
    }
    // the item: the offset of the TIFF header, then (often "Exif\0\0" and) the TIFF bytes
    let skip = 4usize.checked_add(be(data.get(..4)?) as usize)?;
    let tiff = data.get(skip..)?;
    (tiff.starts_with(b"II*\0") || tiff.starts_with(b"MM\0*")).then(|| tiff.to_vec())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    fn bx(typ: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut v = ((body.len() + 8) as u32).to_be_bytes().to_vec();
        v.extend(typ);
        v.extend(body);
        v
    }

    /// A HEIC laid out like a phone's: `ftyp`, then `mdat` holding the image and the EXIF item,
    /// then `meta` pointing into it.
    pub(crate) fn heic_with_tiff(tiff: &[u8]) -> Vec<u8> {
        let ftyp = bx(b"ftyp", b"heic\0\0\0\0mif1heic");
        let mut item = vec![0, 0, 0, 6];
        item.extend(b"Exif\0\0");
        item.extend(tiff);
        let image = vec![0x55u8; 1000];
        let mut mdat_body = image.clone();
        mdat_body.extend(&item);
        let mdat = bx(b"mdat", &mdat_body);
        let item_at = (ftyp.len() + 8 + image.len()) as u32;
        let mut infe = vec![2, 0, 0, 0, 0, 1, 0, 0];
        infe.extend(b"Exif\0");
        let mut iinf = vec![0, 0, 0, 0, 0, 1];
        iinf.extend(bx(b"infe", &infe));
        let mut iloc = vec![0, 0, 0, 0, 0x44, 0x00, 0, 1, 0, 1, 0, 0, 0, 1];
        iloc.extend(item_at.to_be_bytes());
        iloc.extend((item.len() as u32).to_be_bytes());
        let mut meta = vec![0, 0, 0, 0];
        meta.extend(bx(b"hdlr", &[0u8; 25]));
        meta.extend(bx(b"iinf", &iinf));
        meta.extend(bx(b"iloc", &iloc));
        [ftyp, mdat, bx(b"meta", &meta)].concat()
    }

    #[test]
    fn finds_exif_after_mdat() {
        let tiff = b"II*\0\x08\0\0\0\0\0\0\0\0\0";
        let f = heic_with_tiff(tiff);
        assert_eq!(exif_tiff(&mut std::io::Cursor::new(&f)).as_deref(), Some(&tiff[..]));
        // a truncated file, a file without meta, garbage: nothing, no panic
        assert_eq!(exif_tiff(&mut std::io::Cursor::new(&f[..f.len() - 10])), None);
        assert_eq!(exif_tiff(&mut std::io::Cursor::new(&f[..100])), None);
        assert_eq!(exif_tiff(&mut std::io::Cursor::new(vec![0xffu8; 64])), None);
        assert_eq!(exif_tiff(&mut std::io::Cursor::new(Vec::<u8>::new())), None);
        // items with 65535 extents of no size each
        let mut iloc = vec![0, 0, 0, 0, 0, 0, 0xFF, 0xFF];
        for _ in 0..0xFFFF {
            iloc.extend([0, 1, 0, 0, 0xFF, 0xFF]);
        }
        assert_eq!(extents(&iloc, 2), None);
    }
}
