//! The JPEG preview a camera embeds in its RAW file (no RAW development here).
//!
//! TIFF-based RAWs (DNG, CR2, NEF, ARW, ORF, RW2, SRW, PEF): IFD0 and its chain, `SubIFDs`
//! (0x014A) and the Exif IFD (0x8769) are walked; a candidate is `JPEGInterchangeFormat` /
//! `JPEGInterchangeFormatLength` (0x0201/0x0202), `JpgFromRaw` (0x002E, RW2), or a single
//! JPEG-compressed strip (`Compression` 6/7, `StripOffsets`/`StripByteCounts`). RAF keeps the
//! offset and length of its JPEG at bytes 84 and 88 of its header. CR3 (ISO BMFF) is not
//! read. A candidate counts only when it starts with a baseline or progressive JPEG frame
//! (lossless JPEG is RAW data); the largest one whose aspect ratio matches the sensor's within
//! 2% and whose short side is at least the thumbnail's is taken. Counts and sizes are bounded,
//! nothing is trusted.

use std::fs::File;
use std::os::unix::fs::FileExt;

/// IFDs looked at.
const MAX_IFDS: usize = 32;
/// Entries read per IFD.
const MAX_ENTRIES: u64 = 1024;
/// Larger previews are not read.
pub const MAX_PREVIEW: u64 = 64 << 20;

/// A JPEG inside the RAW: where, how long, its frame size.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Candidate {
    pub off: u64,
    pub len: u64,
    pub w: u32,
    pub h: u32,
}

/// Reads `n` bytes at `off`, or nothing.
fn read_at(f: &File, off: u64, n: usize) -> Option<Vec<u8>> {
    let mut b = vec![0u8; n];
    f.read_exact_at(&mut b, off).ok()?;
    Some(b)
}

#[derive(Clone, Copy)]
struct Order(bool);

impl Order {
    fn u16(self, b: &[u8]) -> u16 {
        let a = [b[0], b[1]];
        if self.0 { u16::from_le_bytes(a) } else { u16::from_be_bytes(a) }
    }
    fn u32(self, b: &[u8]) -> u32 {
        let a = [b[0], b[1], b[2], b[3]];
        if self.0 { u32::from_le_bytes(a) } else { u32::from_be_bytes(a) }
    }
}

/// The frame size of a JPEG starting at `off` when it is baseline, extended or progressive
/// (SOF0/1/2): markers are walked by their lengths up to the frame header.
pub fn jpeg_frame(f: &File, off: u64, len: u64) -> Option<(u32, u32)> {
    if len < 4 || read_at(f, off, 2)? != [0xFF, 0xD8] {
        return None;
    }
    let end = off.checked_add(len)?;
    let mut at = off + 2;
    for _ in 0..256 {
        if at + 4 > end {
            return None;
        }
        let h = read_at(f, at, 4)?;
        if h[0] != 0xFF {
            return None;
        }
        let marker = h[1];
        if marker == 0xFF {
            at += 1;
            continue;
        }
        let seg = u64::from(u16::from_be_bytes([h[2], h[3]]));
        match marker {
            0xC0..=0xC2 => {
                let s = read_at(f, at + 4, 5)?;
                let hh = u32::from(u16::from_be_bytes([s[1], s[2]]));
                let ww = u32::from(u16::from_be_bytes([s[3], s[4]]));
                return (ww > 0 && hh > 0).then_some((ww, hh));
            }
            // other frames (lossless, hierarchical, arithmetic) or the scan without a frame
            0xC3 | 0xC5..=0xC7 | 0xC9..=0xCB | 0xCD..=0xCF | 0xDA => return None,
            _ => at += 2 + seg,
        }
    }
    None
}

/// What the walk of the IFDs found: candidates (offset, length) and the sensor size.
#[derive(Debug, Default)]
struct Found {
    spans: Vec<(u64, u64)>,
    sensor: Option<(u32, u32)>,
}

fn walk_tiff(f: &File, size: u64) -> Option<Found> {
    let h = read_at(f, 0, 8)?;
    let le = match &h[0..2] {
        b"II" => true,
        b"MM" => false,
        _ => return None,
    };
    let o = Order(le);
    // 42 for TIFF/DNG/CR2/NEF/ARW/SRW/PEF, "RO"/"RS" for ORF, 0x55 for RW2
    if !matches!(o.u16(&h[2..4]), 42 | 0x4F52 | 0x5352 | 0x55) {
        return None;
    }
    let mut found = Found::default();
    let mut queue = vec![u64::from(o.u32(&h[4..8]))];
    let mut seen = Vec::new();
    while let Some(ifd) = queue.pop() {
        if ifd == 0 || ifd + 2 > size || seen.contains(&ifd) || seen.len() >= MAX_IFDS {
            continue;
        }
        seen.push(ifd);
        let n = u64::from(o.u16(&read_at(f, ifd, 2)?)).min(MAX_ENTRIES);
        let Some(raw) = read_at(f, ifd + 2, (n * 12 + 4) as usize) else { continue };
        let (mut jif, mut jif_len, mut strip, mut strip_len, mut compression, mut w, mut hgt, mut new_sub) =
            (None, None, None, None, None, None, None, None);
        let value = |e: &[u8], typ: u16| -> u64 {
            match typ {
                3 => u64::from(o.u16(&e[8..10])),
                _ => u64::from(o.u32(&e[8..12])),
            }
        };
        for i in 0..n as usize {
            let e = &raw[i * 12..i * 12 + 12];
            let tag = o.u16(&e[0..2]);
            let typ = o.u16(&e[2..4]);
            let count = o.u32(&e[4..8]);
            match tag {
                0x00FE => new_sub = Some(value(e, typ)),
                0x0100 | 0xA002 => w = Some(value(e, typ) as u32),
                0x0101 | 0xA003 => hgt = Some(value(e, typ) as u32),
                0x0103 => compression = Some(value(e, typ)),
                0x0111 if count == 1 => strip = Some(value(e, typ)),
                0x0117 if count == 1 => strip_len = Some(value(e, typ)),
                0x0201 => jif = Some(value(e, typ)),
                0x0202 => jif_len = Some(value(e, typ)),
                // JpgFromRaw (RW2): an undefined blob, the offset in the value field
                0x002E if count > 4 => found.spans.push((u64::from(o.u32(&e[8..12])), u64::from(count))),
                0x8769 => queue.push(u64::from(o.u32(&e[8..12]))),
                0x014A => {
                    if count == 1 {
                        queue.push(u64::from(o.u32(&e[8..12])));
                    } else if count <= 8 {
                        // the offsets are stored apart
                        if let Some(list) = read_at(f, u64::from(o.u32(&e[8..12])), count as usize * 4) {
                            queue.extend(list.as_chunks::<4>().0.iter().map(|c| u64::from(o.u32(c))));
                        }
                    }
                }
                _ => {}
            }
        }
        if let (Some(a), Some(l)) = (jif, jif_len) {
            found.spans.push((a, l));
        }
        if let (Some(a), Some(l), Some(6 | 7)) = (strip, strip_len, compression) {
            found.spans.push((a, l));
        }
        // the full-size image: NewSubFileType 0 (or none) and not a JPEG preview
        if let (Some(ww), Some(hh)) = (w, hgt)
            && new_sub.unwrap_or(0) == 0
            && ww > 0
            && hh > 0
            && found.sensor.is_none_or(|(sw, sh)| u64::from(ww) * u64::from(hh) > u64::from(sw) * u64::from(sh))
        {
            found.sensor = Some((ww, hh));
        }
        // the next IFD of the chain
        queue.push(u64::from(o.u32(&raw[n as usize * 12..n as usize * 12 + 4])));
    }
    Some(found)
}

fn walk_raf(f: &File) -> Option<Found> {
    let h = read_at(f, 0, 92)?;
    if !h.starts_with(b"FUJIFILMCCD-RAW") {
        return None;
    }
    let off = u64::from(u32::from_be_bytes([h[84], h[85], h[86], h[87]]));
    let len = u64::from(u32::from_be_bytes([h[88], h[89], h[90], h[91]]));
    Some(Found { spans: vec![(off, len)], sensor: None })
}

/// Whether two sizes have the same aspect ratio within 2% (either way round).
pub fn same_aspect(a: (u32, u32), b: (u32, u32)) -> bool {
    let r = |(w, h): (u32, u32)| {
        let (s, l) = (w.min(h).max(1) as f64, w.max(h) as f64);
        l / s
    };
    let (x, y) = (r(a), r(b));
    (x - y).abs() / y <= 0.02
}

/// Picks the preview: frames known, aspect ratio of `sensor` (when known) within 2%, short
/// side at least `min_short`, the largest area.
pub fn choose(cands: &[Candidate], sensor: Option<(u32, u32)>, min_short: u32) -> Option<Candidate> {
    cands
        .iter()
        .filter(|c| c.w.min(c.h) >= min_short)
        .filter(|c| sensor.is_none_or(|s| same_aspect((c.w, c.h), s)))
        .max_by_key(|c| u64::from(c.w) * u64::from(c.h))
        .copied()
}

/// The embedded preview of a RAW file: its bytes, or why there is none. `sensor_hint` is the
/// size from the metadata, used when the file names none.
pub fn preview(f: &File, sensor_hint: Option<(u32, u32)>, min_short: u32) -> Result<Vec<u8>, String> {
    let size = f.metadata().map_err(|e| e.to_string())?.len();
    let found = walk_tiff(f, size).or_else(|| walk_raf(f)).ok_or("RAW format without a readable embedded preview")?;
    let cands: Vec<Candidate> = found
        .spans
        .iter()
        .filter(|(off, len)| *len >= 4 && *len <= MAX_PREVIEW && off.checked_add(*len).is_some_and(|e| e <= size))
        .filter_map(|&(off, len)| jpeg_frame(f, off, len).map(|(w, h)| Candidate { off, len, w, h }))
        .collect();
    let c = choose(&cands, found.sensor.or(sensor_hint), min_short).ok_or("no embedded preview large enough")?;
    read_at(f, c.off, c.len as usize).ok_or_else(|| "embedded preview not readable".into())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A JPEG header with only a frame of `w`x`h` (enough for [`jpeg_frame`]).
    fn sof(w: u16, h: u16, marker: u8) -> Vec<u8> {
        let mut v = vec![0xFF, 0xD8, 0xFF, 0xE0, 0, 4, 0, 0, 0xFF, marker, 0, 11, 8];
        v.extend(h.to_be_bytes());
        v.extend(w.to_be_bytes());
        v.extend([1, 1, 0x11, 0]);
        v.extend([0xFF, 0xD9]);
        v
    }

    /// A little-endian TIFF: IFD0 (the sensor, 6000x4000, with a 160x120 JPEG thumbnail),
    /// a SubIFD with a 1620x1080 preview strip, and a lossless-JPEG raw strip.
    pub(crate) fn synthetic_raw() -> Vec<u8> {
        let small = sof(160, 120, 0xC0);
        let big = sof(1620, 1080, 0xC0);
        let lossless = sof(6000, 4000, 0xC3);
        let mut t = b"II\x2a\x00\x08\x00\x00\x00".to_vec();
        // IFD0 at 8: 5 entries
        let ifd0_len = 2 + 5 * 12 + 4;
        let sub_at = 8 + ifd0_len;
        let sub_len = 2 + 3 * 12 + 4;
        let data_at = sub_at + sub_len;
        let small_at = data_at;
        let big_at = small_at + small.len();
        let lossless_at = big_at + big.len();
        let entry = |t: &mut Vec<u8>, tag: u16, typ: u16, count: u32, v: u32| {
            t.extend(tag.to_le_bytes());
            t.extend(typ.to_le_bytes());
            t.extend(count.to_le_bytes());
            t.extend(v.to_le_bytes());
        };
        t.extend(5u16.to_le_bytes());
        entry(&mut t, 0x0100, 4, 1, 6000);
        entry(&mut t, 0x0101, 4, 1, 4000);
        entry(&mut t, 0x014A, 4, 1, sub_at as u32);
        entry(&mut t, 0x0201, 4, 1, small_at as u32);
        entry(&mut t, 0x0202, 4, 1, small.len() as u32);
        t.extend(0u32.to_le_bytes());
        // the SubIFD: a JPEG strip
        t.extend(3u16.to_le_bytes());
        entry(&mut t, 0x0103, 3, 1, 7);
        entry(&mut t, 0x0111, 4, 1, big_at as u32);
        entry(&mut t, 0x0117, 4, 1, big.len() as u32);
        t.extend(0u32.to_le_bytes());
        assert_eq!(t.len(), data_at);
        t.extend(&small);
        t.extend(&big);
        t.extend(&lossless);
        let _ = lossless_at;
        t
    }

    #[test]
    fn picks_the_largest_matching_preview() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("a.dng");
        let raw = synthetic_raw();
        std::fs::write(&p, &raw).unwrap();
        let f = File::open(&p).unwrap();
        let found = walk_tiff(&f, raw.len() as u64).unwrap();
        assert_eq!(found.sensor, Some((6000, 4000)));
        let got = preview(&f, None, 360).unwrap();
        assert_eq!(jpeg_frame(&File::open(&p).unwrap(), 0, 0), None);
        // the 1620x1080 strip, not the thumbnail
        std::fs::write(d.path().join("p.jpg"), &got).unwrap();
        let g = File::open(d.path().join("p.jpg")).unwrap();
        assert_eq!(jpeg_frame(&g, 0, got.len() as u64), Some((1620, 1080)));
        // a short side too small: none
        assert!(preview(&f, None, 1200).is_err());
    }

    #[test]
    fn choice_rules() {
        let c = |w, h| Candidate { off: 0, len: 1, w, h };
        let cands = [c(160, 120), c(1616, 1080), c(1920, 1080)];
        // 3:2 sensor: the 16:9 one is refused, the 4:3 one is too small
        assert_eq!(choose(&cands, Some((6000, 4000)), 360), Some(c(1616, 1080)));
        assert_eq!(choose(&cands, None, 360), Some(c(1920, 1080)));
        assert_eq!(choose(&cands, Some((4000, 6000)), 360), Some(c(1616, 1080)), "either way round");
        assert_eq!(choose(&cands[..1], None, 360), None);
        assert!(same_aspect((6024, 4024), (1620, 1080)));
        assert!(!same_aspect((4000, 3000), (1620, 1080)));
    }
}
