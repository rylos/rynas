//! Motion photos with their video inside the picture file (M2): where the clip is, so that
//! the viewer plays it with one byte range of the file (`GET asset/{id}/motion`). Three
//! public layouts:
//!
//! - Google's older XMP: `GCamera:MicroVideoOffset` = the clip's length, at the file's end;
//! - the Motion Photo format's XMP: a `Container:Directory` whose `MotionPhoto` item gives the
//!   clip's `Length`, the last item of the file;
//! - Samsung's trailer (`SEFH` … `SEFT` at the end of the file): its `MotionPhoto_Data`
//!   entry holds the clip.
//!
//! Every candidate must start with an ISO-BMFF `ftyp` box of a video brand, or it is ignored.
//! Only the first 256 KiB (where the XMP is) and the trailer are read: nothing is scanned.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};

/// Bytes read at the start for the XMP packet.
const HEAD: u64 = 256 * 1024;
/// Largest Samsung trailer read.
const MAX_SEF: u64 = 1 << 20;

/// Where a clip is inside its file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Clip {
    pub offset: u64,
    pub length: u64,
}

/// The clip inside the picture `f`, if there is one.
pub fn find(mut f: File) -> Option<Clip> {
    let size = f.metadata().ok()?.len();
    let mut head = Vec::new();
    f.seek(SeekFrom::Start(0)).ok()?;
    (&mut f).take(HEAD.min(size)).read_to_end(&mut head).ok()?;
    let at_end = |len: u64| (len > 0 && len < size).then(|| Clip { offset: size - len, length: len });
    let candidates = [xmp_number(&head, b"MicroVideoOffset").and_then(at_end), container_length(&head).and_then(at_end)];
    for c in candidates.into_iter().flatten() {
        if is_video(&mut f, c.offset) {
            return Some(c);
        }
    }
    let c = samsung(&mut f, size)?;
    is_video(&mut f, c.offset).then_some(c)
}

/// The number of an XMP property written as an attribute (`Name="123"`) or an element
/// (`<x:Name>123<`).
fn xmp_number(xmp: &[u8], name: &[u8]) -> Option<u64> {
    let mut from = 0;
    while let Some(i) = find_bytes(&xmp[from..], name) {
        let rest = &xmp[from + i + name.len()..];
        let rest = rest.strip_prefix(b"=\"").or_else(|| rest.strip_prefix(b">"));
        if let Some(r) = rest {
            let digits: Vec<u8> = r.iter().copied().take_while(u8::is_ascii_digit).collect();
            if let Some(n) = std::str::from_utf8(&digits).ok().and_then(|d| d.parse().ok()) {
                return Some(n);
            }
        }
        from += i + name.len();
    }
    None
}

/// The `Length` of the `MotionPhoto` item of a `Container:Directory`.
fn container_length(xmp: &[u8]) -> Option<u64> {
    let i = find_bytes(xmp, b"Semantic=\"MotionPhoto\"")?;
    // the item's attributes: from its start (the last `<` before) to its end (the next `>`)
    let start = xmp[..i].iter().rposition(|b| *b == b'<').unwrap_or(0);
    let end = xmp[i..].iter().position(|b| *b == b'>').map(|e| i + e).unwrap_or(xmp.len());
    xmp_number(&xmp[start..end], b"Length")
}

/// The `MotionPhoto_Data` entry of a Samsung trailer.
fn samsung(f: &mut File, size: u64) -> Option<Clip> {
    if size < 8 {
        return None;
    }
    let mut tail = [0u8; 8];
    f.seek(SeekFrom::Start(size - 8)).ok()?;
    f.read_exact(&mut tail).ok()?;
    if &tail[4..] != b"SEFT" {
        return None;
    }
    let len = u64::from(u32::from_le_bytes(tail[..4].try_into().ok()?));
    if !(12..=MAX_SEF).contains(&len) || len + 8 > size {
        return None;
    }
    let sef_start = size - 8 - len;
    let mut sef = vec![0u8; len as usize];
    f.seek(SeekFrom::Start(sef_start)).ok()?;
    f.read_exact(&mut sef).ok()?;
    if &sef[..4] != b"SEFH" {
        return None;
    }
    let count = u32::from_le_bytes(sef[8..12].try_into().ok()?) as usize;
    for k in 0..count.min(256) {
        let e = sef.get(12 + k * 12..24 + k * 12)?;
        // each entry: padding (2), type (2), offset back from the header (4), length (4)
        let back = u64::from(u32::from_le_bytes(e[4..8].try_into().ok()?));
        let blen = u64::from(u32::from_le_bytes(e[8..12].try_into().ok()?));
        let Some(start) = sef_start.checked_sub(back) else { continue };
        if blen < 8 || start + blen > sef_start {
            continue;
        }
        // the block: a marker (4), the name's length (4), the name, the data
        let mut h = [0u8; 8];
        f.seek(SeekFrom::Start(start)).ok()?;
        f.read_exact(&mut h).ok()?;
        let nlen = u64::from(u32::from_le_bytes(h[4..8].try_into().ok()?));
        if nlen > 64 || 8 + nlen >= blen {
            continue;
        }
        let mut name = vec![0u8; nlen as usize];
        f.read_exact(&mut name).ok()?;
        if name == b"MotionPhoto_Data" {
            return Some(Clip { offset: start + 8 + nlen, length: blen - 8 - nlen });
        }
    }
    None
}

/// Whether an ISO-BMFF `ftyp` box of a video brand starts at `offset`.
fn is_video(f: &mut File, offset: u64) -> bool {
    let mut b = [0u8; 12];
    if f.seek(SeekFrom::Start(offset)).is_err() || f.read_exact(&mut b).is_err() {
        return false;
    }
    let size = u32::from_be_bytes([b[0], b[1], b[2], b[3]]);
    &b[4..8] == b"ftyp" && (16..=256).contains(&size) && !matches!(&b[8..12], b"heic" | b"heix" | b"mif1" | b"msf1" | b"avif" | b"avis")
}

fn find_bytes(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    /// A tiny MP4: an `ftyp` box of brand `isom` and some data.
    fn mp4(n: usize) -> Vec<u8> {
        let mut v = vec![0, 0, 0, 20];
        v.extend_from_slice(b"ftypisom\0\0\x02\0mp41");
        v.resize(n, 7);
        v
    }

    fn file(bytes: &[u8]) -> File {
        let mut f = tempfile::tempfile().unwrap();
        f.write_all(bytes).unwrap();
        f
    }

    fn jpeg_with_xmp(xmp: &str) -> Vec<u8> {
        let mut v = vec![0xFF, 0xD8, 0xFF, 0xE1];
        let body = format!("http://ns.adobe.com/xap/1.0/\0{xmp}");
        v.extend_from_slice(&((body.len() + 2) as u16).to_be_bytes());
        v.extend_from_slice(body.as_bytes());
        v.extend_from_slice(&[0xFF, 0xD9]);
        v.resize(v.len() + 500, 0x11);
        v
    }

    #[test]
    fn google_micro_video() {
        let clip = mp4(300);
        let mut f = jpeg_with_xmp(r#"<rdf:Description GCamera:MicroVideo="1" GCamera:MicroVideoVersion="1" GCamera:MicroVideoOffset="300"/>"#);
        let at = f.len() as u64;
        f.extend_from_slice(&clip);
        assert_eq!(find(file(&f)), Some(Clip { offset: at, length: 300 }));
    }

    #[test]
    fn motion_photo_container() {
        let clip = mp4(1000);
        let xmp = r#"<Container:Directory><rdf:Seq>
            <rdf:li rdf:parseType="Resource"><Container:Item Item:Mime="image/jpeg" Item:Semantic="Primary" Item:Length="0" Item:Padding="0"/></rdf:li>
            <rdf:li rdf:parseType="Resource"><Container:Item Item:Mime="video/mp4" Item:Semantic="MotionPhoto" Item:Length="1000" Item:Padding="0"/></rdf:li>
        </rdf:Seq></Container:Directory>"#;
        let mut f = jpeg_with_xmp(xmp);
        let at = f.len() as u64;
        f.extend_from_slice(&clip);
        assert_eq!(find(file(&f)), Some(Clip { offset: at, length: 1000 }));
    }

    #[test]
    fn samsung_trailer() {
        // picture, the MotionPhoto_Data block, another block, then SEFH … SEFT
        let mut f = vec![0xFF, 0xD8, 0xFF, 0xD9];
        f.resize(400, 0x22);
        let name = b"MotionPhoto_Data";
        let clip = mp4(700);
        let mp_start = f.len() as u64;
        f.extend_from_slice(&[0, 0, 0x30, 0x0A]);
        f.extend_from_slice(&(name.len() as u32).to_le_bytes());
        f.extend_from_slice(name);
        f.extend_from_slice(&clip);
        let mp_len = f.len() as u64 - mp_start;
        let other = b"Image_UTC_Data";
        let o_start = f.len() as u64;
        f.extend_from_slice(&[0, 0, 0x01, 0x0A]);
        f.extend_from_slice(&(other.len() as u32).to_le_bytes());
        f.extend_from_slice(other);
        f.extend_from_slice(b"1700000000000");
        let o_len = f.len() as u64 - o_start;
        let sef_start = f.len() as u64;
        let mut sef = b"SEFH".to_vec();
        sef.extend_from_slice(&106u32.to_le_bytes());
        sef.extend_from_slice(&2u32.to_le_bytes());
        for (start, len, typ) in [(o_start, o_len, 0x0a01u16), (mp_start, mp_len, 0x0a30)] {
            sef.extend_from_slice(&0u16.to_le_bytes());
            sef.extend_from_slice(&typ.to_le_bytes());
            sef.extend_from_slice(&((sef_start - start) as u32).to_le_bytes());
            sef.extend_from_slice(&(len as u32).to_le_bytes());
        }
        let sef_len = sef.len() as u32;
        f.extend_from_slice(&sef);
        f.extend_from_slice(&sef_len.to_le_bytes());
        f.extend_from_slice(b"SEFT");
        assert_eq!(find(file(&f)), Some(Clip { offset: mp_start + 8 + name.len() as u64, length: 700 }));
    }

    #[test]
    fn nothing_without_a_video_there() {
        // a trailer without the entry (a Samsung photo that is not a motion photo)
        let mut f = vec![0xFF, 0xD8];
        f.resize(100, 1);
        f.extend_from_slice(b"SEFH");
        f.extend_from_slice(&[0; 8]);
        f.extend_from_slice(&12u32.to_le_bytes());
        f.extend_from_slice(b"SEFT");
        assert_eq!(find(file(&f)), None);
        // an offset that does not land on an ftyp box
        let mut g = jpeg_with_xmp(r#"GCamera:MicroVideoOffset="50""#);
        g.extend_from_slice(&[9; 50]);
        assert_eq!(find(file(&g)), None);
        // the picture's own HEIF ftyp is not a clip
        let mut h = vec![0, 0, 0, 24];
        h.extend_from_slice(b"ftypheic\0\0\0\0mif1heic");
        h.resize(200, 0);
        assert_eq!(find(file(&h)), None);
        assert_eq!(find(file(b"")), None);
    }
}
