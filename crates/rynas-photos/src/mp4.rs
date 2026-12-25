//! The few facts of an MP4 / QuickTime file the timeline needs, read from its boxes when the
//! metadata library gives none (it refuses brands it does not list, `iso4`/`iso6` among them:
//! videos saved by messaging apps): duration and creation time (`moov/mvhd`), the shown size
//! of the first video track (`moov/trak/tkhd`, width and height swapped for a 90° or 270°
//! rotation in its matrix).

use std::io::{Read, Seek, SeekFrom};

/// What [`probe`] found.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Info {
    pub duration_ms: Option<u64>,
    /// Size as shown (rotation applied).
    pub width: Option<u32>,
    pub height: Option<u32>,
    /// Creation time, seconds since 1970 (UTC), when the file has a plausible one.
    pub created: Option<i64>,
}

/// Seconds from 1904-01-01 (QuickTime's epoch) to 1970-01-01.
const EPOCH_1904: i64 = 2_082_844_800;
/// Most boxes looked at: a damaged file never loops for long.
const MAX_BOXES: usize = 4096;

/// A box: its type and the offsets of its body.
struct Box4 {
    kind: [u8; 4],
    body: u64,
    end: u64,
}

fn read_box<R: Read + Seek>(r: &mut R, at: u64, limit: u64) -> Option<Box4> {
    if at + 8 > limit {
        return None;
    }
    r.seek(SeekFrom::Start(at)).ok()?;
    let mut h = [0u8; 8];
    r.read_exact(&mut h).ok()?;
    let size32 = u32::from_be_bytes([h[0], h[1], h[2], h[3]]) as u64;
    let kind = [h[4], h[5], h[6], h[7]];
    let (size, header) = match size32 {
        // to the end of the file (or of the parent)
        0 => (limit - at, 8),
        1 => {
            let mut l = [0u8; 8];
            r.read_exact(&mut l).ok()?;
            (u64::from_be_bytes(l), 16)
        }
        n => (n, 8),
    };
    if size < header || at.checked_add(size)? > limit {
        return None;
    }
    Some(Box4 { kind, body: at + header, end: at + size })
}

/// The children of the body `start..end` with type `kind`, in order.
fn children<R: Read + Seek>(r: &mut R, start: u64, end: u64, kind: &[u8; 4], count: &mut usize) -> Vec<(u64, u64)> {
    let mut out = Vec::new();
    let mut at = start;
    while *count < MAX_BOXES {
        *count += 1;
        let Some(b) = read_box(r, at, end) else { break };
        if &b.kind == kind {
            out.push((b.body, b.end));
        }
        at = b.end;
    }
    out
}

/// The first child of type `kind`: the boxes after it are not looked at (a long fragmented file
/// has thousands after its `moov`).
fn child<R: Read + Seek>(r: &mut R, start: u64, end: u64, kind: &[u8; 4], count: &mut usize) -> Option<(u64, u64)> {
    let mut at = start;
    while *count < MAX_BOXES {
        *count += 1;
        let b = read_box(r, at, end)?;
        if &b.kind == kind {
            return Some((b.body, b.end));
        }
        at = b.end;
    }
    None
}

fn bytes<R: Read + Seek>(r: &mut R, at: u64, n: usize) -> Option<Vec<u8>> {
    r.seek(SeekFrom::Start(at)).ok()?;
    let mut v = vec![0u8; n];
    r.read_exact(&mut v).ok()?;
    Some(v)
}

fn be32(b: &[u8], i: usize) -> Option<u32> {
    Some(u32::from_be_bytes(b.get(i..i + 4)?.try_into().ok()?))
}

fn be64(b: &[u8], i: usize) -> Option<u64> {
    Some(u64::from_be_bytes(b.get(i..i + 8)?.try_into().ok()?))
}

/// `moov/mvex/mehd`: the whole length of a fragmented file, in the movie's time scale.
fn fragment_duration<R: Read + Seek>(r: &mut R, mstart: u64, mend: u64, count: &mut usize) -> Option<u64> {
    let (s, e) = child(r, mstart, mend, b"mvex", count)?;
    let (hs, he) = child(r, s, e, b"mehd", count)?;
    let b = bytes(r, hs, (he - hs).min(12) as usize)?;
    if b.first() == Some(&1) { be64(&b, 4) } else { be32(&b, 4).map(u64::from) }
}

/// Reads [`Info`] from an MP4 / QuickTime file; `None` when it has no `moov` box.
pub fn probe<R: Read + Seek>(r: &mut R) -> Option<Info> {
    let len = r.seek(SeekFrom::End(0)).ok()?;
    let mut count = 0;
    let (mstart, mend) = child(r, 0, len, b"moov", &mut count)?;
    let mut info = Info::default();
    if let Some((s, e)) = child(r, mstart, mend, b"mvhd", &mut count) {
        let b = bytes(r, s, (e - s).min(32) as usize)?;
        let (created, scale, duration) = if b.first() == Some(&1) {
            (be64(&b, 4)? as i64, be32(&b, 20)?, be64(&b, 24)?)
        } else {
            (i64::from(be32(&b, 4)?), be32(&b, 12)?, u64::from(be32(&b, 16)?))
        };
        // a fragmented file (streamed recordings, messaging apps) says 0 here and gives its
        // length in `mvex/mehd`, in the same time scale
        let duration = if duration == 0 { fragment_duration(r, mstart, mend, &mut count).unwrap_or(0) } else { duration };
        if scale > 0 && duration > 0 && duration != u64::from(u32::MAX) && duration != u64::MAX {
            info.duration_ms = Some(duration.saturating_mul(1000) / u64::from(scale));
        }
        // 1904 itself (0) is what writers put when they know no date; refuse the absurd too
        let unix = created.saturating_sub(EPOCH_1904);
        if created > 0 && (946_684_800..4_102_444_800).contains(&unix) {
            info.created = Some(unix);
        }
    }
    for (ts, te) in children(r, mstart, mend, b"trak", &mut count) {
        let Some((s, e)) = child(r, ts, te, b"tkhd", &mut count) else { continue };
        let b = bytes(r, s, (e - s).min(96) as usize)?;
        // after version/flags: times and id, then reserved, layer, group, volume, the 3x3
        // matrix (36 bytes) and width/height as 16.16 fixed point
        let m = if b.first() == Some(&1) { 4 + 32 + 8 + 8 } else { 4 + 20 + 8 + 8 };
        let (Some(a), Some(bb), Some(w), Some(h)) = (be32(&b, m), be32(&b, m + 4), be32(&b, m + 36), be32(&b, m + 40)) else { continue };
        let (w, h) = (w >> 16, h >> 16);
        if w == 0 || h == 0 {
            continue;
        }
        // a = cos, b = sin (16.16): 90° or 270° when cos is 0
        let quarter = a == 0 && (bb as i32).unsigned_abs() == 0x1_0000;
        let (w, h) = if quarter { (h, w) } else { (w, h) };
        info.width = Some(w);
        info.height = Some(h);
        break;
    }
    Some(info)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bx(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut v = ((body.len() + 8) as u32).to_be_bytes().to_vec();
        v.extend_from_slice(kind);
        v.extend_from_slice(body);
        v
    }

    fn mvhd(created: u32, scale: u32, duration: u32) -> Vec<u8> {
        let mut b = vec![0u8; 4];
        b.extend_from_slice(&created.to_be_bytes());
        b.extend_from_slice(&created.to_be_bytes());
        b.extend_from_slice(&scale.to_be_bytes());
        b.extend_from_slice(&duration.to_be_bytes());
        b.extend_from_slice(&[0u8; 80]);
        bx(b"mvhd", &b)
    }

    fn tkhd(w: u32, h: u32, rotate: bool) -> Vec<u8> {
        let mut b = vec![0u8; 4 + 20 + 8 + 8];
        let one = 0x1_0000u32;
        let (a, s) = if rotate { (0u32, one) } else { (one, 0) };
        for v in [a, s, 0, (-(s as i32)) as u32, a, 0, 0, 0, 0x4000_0000] {
            b.extend_from_slice(&v.to_be_bytes());
        }
        b.extend_from_slice(&(w << 16).to_be_bytes());
        b.extend_from_slice(&(h << 16).to_be_bytes());
        bx(b"tkhd", &b)
    }

    fn file(rotate: bool) -> Vec<u8> {
        let created = (1_700_000_000 + EPOCH_1904) as u32;
        let audio = bx(b"trak", &tkhd(0, 0, false));
        let video = bx(b"trak", &tkhd(1920, 1080, rotate));
        let mut moov = mvhd(created, 600, 30_600);
        moov.extend(audio);
        moov.extend(video);
        let mut f = bx(b"ftyp", b"iso6\0\0\0\0iso6mp41");
        // the media data before moov, as most writers do
        f.extend(bx(b"mdat", &[0u8; 64]));
        f.extend(bx(b"moov", &moov));
        f
    }

    #[test]
    fn reads_duration_size_rotation_and_date() {
        let i = probe(&mut std::io::Cursor::new(file(false))).unwrap();
        assert_eq!(i, Info { duration_ms: Some(51_000), width: Some(1920), height: Some(1080), created: Some(1_700_000_000) });
        let r = probe(&mut std::io::Cursor::new(file(true))).unwrap();
        assert_eq!((r.width, r.height), (Some(1080), Some(1920)));
    }

    #[test]
    fn fragmented_files_give_their_length_in_mehd() {
        // mvhd says 0 at 480000 per second; mehd says 64_491_520 (134.36 s)
        let mut mehd = vec![0u8; 4];
        mehd.extend_from_slice(&64_491_520u32.to_be_bytes());
        let mut moov = mvhd(0, 480_000, 0);
        moov.extend(bx(b"mvex", &bx(b"mehd", &mehd)));
        let f = bx(b"moov", &moov);
        assert_eq!(probe(&mut std::io::Cursor::new(&f)).unwrap().duration_ms, Some(134_357));
        // an hour of fragments after it
        let mut long = f;
        for _ in 0..MAX_BOXES {
            long.extend(bx(b"moof", &[]));
        }
        assert_eq!(probe(&mut std::io::Cursor::new(long)).unwrap().duration_ms, Some(134_357));
    }

    #[test]
    fn damaged_files_are_refused() {
        assert_eq!(probe(&mut std::io::Cursor::new(Vec::<u8>::new())), None);
        assert_eq!(probe(&mut std::io::Cursor::new(bx(b"ftyp", b"isom"))), None);
        // a box larger than the file
        let mut f = file(false);
        f[0..4].copy_from_slice(&u32::MAX.to_be_bytes());
        assert_eq!(probe(&mut std::io::Cursor::new(f)), None);
    }
}
