//! Reading files written by this crate (and other plain fMP4 files): the init segment's
//! tracks, a per-fragment index, the samples of one fragment, and where a torn tail starts.

use std::io::{Read, Seek, SeekFrom};

use crate::boxes::{BoxHeader, Fields, find_box, iter_boxes};
use crate::error::{Error, Result, invalid};
/// `sample_is_non_sync_sample` in `sample_flags`.
const SAMPLE_IS_NON_SYNC: u32 = 0x0001_0000;
/// Samples of one track in one fragment at most: a `trun` whose samples all have the default
/// values takes no bytes for them, so a damaged count could ask for billions.
const MAX_SAMPLES: usize = 1 << 20;

/// A track as described by the init segment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrackInfo {
    /// Track ID.
    pub id: u32,
    /// Handler (`vide`, `soun`).
    pub handler: [u8; 4],
    /// Timescale of decode times and durations.
    pub timescale: u32,
    /// Sample entry type (`avc1`, `hvc1`, `mp4a`, `ulaw`, ...).
    pub sample_entry: [u8; 4],
    /// The decoder configuration: `avcC`/`hvcC` payload, the AAC AudioSpecificConfig, or empty.
    pub codec_config: Vec<u8>,
    /// Width and height from the video sample entry.
    pub width: u16,
    /// Height.
    pub height: u16,
    /// Channels from the audio sample entry.
    pub channels: u16,
    /// Sampling rate from the audio sample entry.
    pub sample_rate: u32,
    /// `trex` defaults: duration, size, flags.
    pub trex_defaults: (u32, u32, u32),
}

impl TrackInfo {
    /// A video track.
    pub fn is_video(&self) -> bool {
        &self.handler == b"vide"
    }

    /// The MSE codec string, when the codec is known.
    pub fn codec_string(&self) -> Option<String> {
        match &self.sample_entry {
            b"avc1" | b"avc3" => {
                let c = &self.codec_config;
                (c.len() >= 4).then(|| crate::h264::codec_string(c[1], c[2], c[3]))
            }
            b"hvc1" | b"hev1" => crate::h265::codec_string_from_record(&self.codec_config),
            b"mp4a" => crate::audio::AacConfig::from_asc(&self.codec_config)
                .ok()
                .map(|c| c.codec_string()),
            b"ulaw" | b"alaw" => Some(String::from_utf8_lossy(&self.sample_entry).into_owned()),
            _ => None,
        }
    }
}

/// What the init segment says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InitInfo {
    /// Bytes from the start of the file to the end of `moov` (the init segment to serve).
    pub len: u64,
    /// The tracks, in file order.
    pub tracks: Vec<TrackInfo>,
}

impl InitInfo {
    /// The track with this ID.
    pub fn track(&self, id: u32) -> Option<&TrackInfo> {
        self.tracks.iter().find(|t| t.id == id)
    }

    /// The first video track.
    pub fn video_track(&self) -> Option<&TrackInfo> {
        self.tracks.iter().find(|t| t.is_video())
    }

    /// The MIME type with codecs, as for [`crate::mime_type`].
    pub fn mime_type(&self) -> String {
        let codecs: Vec<String> = self
            .tracks
            .iter()
            .filter_map(TrackInfo::codec_string)
            .collect();
        let major = if self.video_track().is_some() {
            "video"
        } else {
            "audio"
        };
        format!("{major}/mp4; codecs=\"{}\"", codecs.join(", "))
    }
}

fn parse_esds_asc(esds: &[u8]) -> Option<Vec<u8>> {
    // walk descriptors: ES (3) → DecoderConfig (4) → DecoderSpecificInfo (5)
    fn read_desc(d: &[u8]) -> Option<(u8, &[u8], &[u8])> {
        let tag = *d.first()?;
        let mut len = 0usize;
        let mut i = 1;
        loop {
            let b = *d.get(i)?;
            len = (len << 7) | usize::from(b & 0x7f);
            i += 1;
            if b & 0x80 == 0 || i > 4 {
                break;
            }
        }
        let body = d.get(i..i + len)?;
        Some((tag, body, &d[i + len..]))
    }
    let (tag, es, _) = read_desc(esds.get(4..)?)?;
    if tag != 3 {
        return None;
    }
    let flags = *es.get(2)?;
    let mut skip = 3;
    if flags & 0x80 != 0 {
        skip += 2;
    }
    if flags & 0x40 != 0 {
        skip += 1 + usize::from(*es.get(skip)?);
    }
    if flags & 0x20 != 0 {
        skip += 2;
    }
    let (tag, dcd, _) = read_desc(es.get(skip..)?)?;
    if tag != 4 {
        return None;
    }
    let (tag, dsi, _) = read_desc(dcd.get(13..)?)?;
    (tag == 5).then(|| dsi.to_vec())
}

fn need<'a>(b: Option<&'a [u8]>, what: &str) -> Result<&'a [u8]> {
    b.ok_or_else(|| Error::Invalid(format!("trak without {what}")))
}

fn parse_trak(trak: &[u8]) -> Result<TrackInfo> {
    let mut f = Fields::new(need(find_box(trak, b"tkhd")?, "tkhd")?);
    let (v, _) = f.full()?;
    f.skip(if v == 1 { 16 } else { 8 })?;
    let id = f.u32()?;
    let mdia = need(find_box(trak, b"mdia")?, "mdia")?;
    let mut f = Fields::new(need(find_box(mdia, b"mdhd")?, "mdhd")?);
    let (v, _) = f.full()?;
    f.skip(if v == 1 { 16 } else { 8 })?;
    let timescale = f.u32()?;
    let mut f = Fields::new(need(find_box(mdia, b"hdlr")?, "hdlr")?);
    f.full()?;
    f.skip(4)?;
    let handler: [u8; 4] = f.take(4)?.try_into().expect("4 bytes");
    let minf = need(find_box(mdia, b"minf")?, "minf")?;
    let stbl = need(find_box(minf, b"stbl")?, "stbl")?;
    let mut f = Fields::new(need(find_box(stbl, b"stsd")?, "stsd")?);
    f.full()?;
    if f.u32()? == 0 {
        return invalid("stsd without entries");
    }
    let (sample_entry, entry) = iter_boxes(f.rest())
        .next()
        .ok_or_else(|| Error::Invalid("stsd without entries".into()))??;
    let mut t = TrackInfo {
        id,
        handler,
        timescale,
        sample_entry,
        codec_config: Vec::new(),
        width: 0,
        height: 0,
        channels: 0,
        sample_rate: 0,
        trex_defaults: (0, 0, 0),
    };
    let mut e = Fields::new(entry);
    if &handler == b"vide" {
        e.skip(24)?;
        t.width = e.u16()?;
        t.height = e.u16()?;
        let children = entry.get(78..).unwrap_or_default();
        let cfg = match &sample_entry {
            b"avc1" | b"avc3" => find_box(children, b"avcC")?,
            b"hvc1" | b"hev1" => find_box(children, b"hvcC")?,
            _ => None,
        };
        t.codec_config = cfg.unwrap_or_default().to_vec();
    } else if &handler == b"soun" {
        e.skip(8)?;
        let version = e.u16()?;
        e.skip(6)?;
        t.channels = e.u16()?;
        e.skip(6)?;
        t.sample_rate = e.u32()? >> 16;
        let children_at = match version {
            1 => 28 + 16,
            2 => 28 + 36,
            _ => 28,
        };
        if &sample_entry == b"mp4a"
            && let Some(esds) = find_box(entry.get(children_at..).unwrap_or_default(), b"esds")?
        {
            t.codec_config = parse_esds_asc(esds).unwrap_or_default();
        }
    }
    Ok(t)
}

/// Parses `ftyp` + `moov` from the start of `data` (other leading boxes are skipped).
pub fn parse_init(data: &[u8]) -> Result<InitInfo> {
    let mut pos = 0usize;
    for b in iter_boxes(data) {
        let (typ, body) = b?;
        let header = BoxHeader::parse(&data[pos..])?.expect("iter_boxes parsed it");
        pos += usize::from(header.header_len) + body.len();
        if &typ != b"moov" {
            continue;
        }
        let mut tracks = Vec::new();
        let mut trex = Vec::new();
        for c in iter_boxes(body) {
            let (t, b) = c?;
            match &t {
                b"trak" => tracks.push(parse_trak(b)?),
                b"mvex" => {
                    for x in iter_boxes(b) {
                        let (xt, xb) = x?;
                        if &xt == b"trex" {
                            let mut f = Fields::new(xb);
                            f.full()?;
                            let id = f.u32()?;
                            f.skip(4)?;
                            trex.push((id, (f.u32()?, f.u32()?, f.u32()?)));
                        }
                    }
                }
                _ => {}
            }
        }
        for t in &mut tracks {
            if let Some((_, d)) = trex.iter().find(|(id, _)| *id == t.id) {
                t.trex_defaults = *d;
            }
        }
        if tracks.is_empty() {
            return invalid("moov without tracks");
        }
        return Ok(InitInfo {
            len: pos as u64,
            tracks,
        });
    }
    invalid("no moov box")
}

/// One sample of a fragment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SampleRef {
    /// Absolute byte offset in the file.
    pub offset: u64,
    /// Size in bytes.
    pub size: u32,
    /// Decode time (track timescale).
    pub decode_time: u64,
    /// Duration (track timescale).
    pub duration: u32,
    /// Sync sample.
    pub keyframe: bool,
    /// Presentation minus decode time.
    pub composition_offset: i32,
}

/// One `traf` of a fragment, fully parsed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrackFragment {
    /// Track ID.
    pub track_id: u32,
    /// `tfdt`.
    pub base_decode_time: u64,
    /// The samples, in decode order.
    pub samples: Vec<SampleRef>,
}

/// A parsed `moof`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Moof {
    /// `mfhd` sequence number.
    pub sequence: u32,
    /// The track fragments.
    pub trafs: Vec<TrackFragment>,
}

/// Parses a whole `moof` box (`data` starts at its header) found at file offset `moof_offset`.
pub fn parse_moof(data: &[u8], moof_offset: u64, init: &InitInfo) -> Result<Moof> {
    let (typ, body) = iter_boxes(data)
        .next()
        .ok_or_else(|| Error::Invalid("empty moof".into()))??;
    if &typ != b"moof" {
        return invalid("not a moof box");
    }
    let mut moof = Moof {
        sequence: 0,
        trafs: Vec::new(),
    };
    let mut implicit_base = moof_offset;
    for b in iter_boxes(body) {
        let (t, b) = b?;
        match &t {
            b"mfhd" => {
                let mut f = Fields::new(b);
                f.full()?;
                moof.sequence = f.u32()?;
            }
            b"traf" => {
                // without base-data-offset-present or default-base-is-moof, the first
                // traf's base is the moof start and each later one starts where the
                // previous traf's data ended (ISO/IEC 14496-12, 8.8.7.1)
                let (traf, data_end) = parse_traf(b, moof_offset, implicit_base, init)?;
                implicit_base = data_end;
                moof.trafs.push(traf);
            }
            _ => {}
        }
    }
    Ok(moof)
}

/// Parses one `traf`; `implicit_base` is the base data offset used when tfhd sets neither
/// base-data-offset-present nor default-base-is-moof. Returns the fragment and the end of
/// its data (the implicit base of the next traf).
fn parse_traf(
    traf: &[u8],
    moof_offset: u64,
    implicit_base: u64,
    init: &InitInfo,
) -> Result<(TrackFragment, u64)> {
    let tfhd =
        find_box(traf, b"tfhd")?.ok_or_else(|| Error::Invalid("traf without tfhd".into()))?;
    let mut f = Fields::new(tfhd);
    let (_, flags) = f.full()?;
    let track_id = f.u32()?;
    let track = init
        .track(track_id)
        .ok_or_else(|| Error::Invalid(format!("fragment for unknown track {track_id}")))?;
    let (mut def_dur, mut def_size, mut def_flags) = track.trex_defaults;
    let mut base_offset = if flags & 0x02_0000 != 0 {
        moof_offset // default-base-is-moof
    } else {
        implicit_base
    };
    if flags & 0x01 != 0 {
        base_offset = f.u64()?;
    }
    if flags & 0x02 != 0 {
        f.skip(4)?; // sample description index
    }
    if flags & 0x08 != 0 {
        def_dur = f.u32()?;
    }
    if flags & 0x10 != 0 {
        def_size = f.u32()?;
    }
    if flags & 0x20 != 0 {
        def_flags = f.u32()?;
    }
    let mut decode_time = match find_box(traf, b"tfdt")? {
        Some(b) => {
            let mut f = Fields::new(b);
            let (v, _) = f.full()?;
            if v == 1 {
                f.u64()?
            } else {
                u64::from(f.u32()?)
            }
        }
        None => 0,
    };
    let base_decode_time = decode_time;
    let mut samples = Vec::new();
    let mut next_offset = base_offset;
    for b in iter_boxes(traf) {
        let (t, b) = b?;
        if &t != b"trun" {
            continue;
        }
        let mut f = Fields::new(b);
        let (version, tf) = f.full()?;
        let count = f.u32()?;
        let mut offset = if tf & 0x001 != 0 {
            let rel = f.u32()? as i32;
            base_offset
                .checked_add_signed(i64::from(rel))
                .ok_or_else(|| Error::Invalid("bad data offset".into()))?
        } else {
            next_offset
        };
        let first_flags = if tf & 0x004 != 0 {
            Some(f.u32()?)
        } else {
            None
        };
        let per_sample = [0x100u32, 0x200, 0x400, 0x800]
            .iter()
            .filter(|&&m| tf & m != 0)
            .count();
        if (count as usize).saturating_mul(per_sample * 4) > f.rest().len() {
            return invalid("trun shorter than its sample count");
        }
        if samples.len().saturating_add(count as usize) > MAX_SAMPLES {
            return invalid("too many samples in a fragment");
        }
        for i in 0..count {
            let duration = if tf & 0x100 != 0 { f.u32()? } else { def_dur };
            let size = if tf & 0x200 != 0 { f.u32()? } else { def_size };
            let sflags = if tf & 0x400 != 0 {
                f.u32()?
            } else if i == 0 && first_flags.is_some() {
                first_flags.unwrap_or_default()
            } else {
                def_flags
            };
            let cts = if tf & 0x800 != 0 {
                let raw = f.u32()?;
                if version == 0 {
                    raw.min(i32::MAX as u32) as i32
                } else {
                    raw as i32
                }
            } else {
                0
            };
            samples.push(SampleRef {
                offset,
                size,
                decode_time,
                duration,
                keyframe: sflags & SAMPLE_IS_NON_SYNC == 0,
                composition_offset: cts,
            });
            offset = offset
                .checked_add(u64::from(size))
                .ok_or_else(|| Error::Invalid("sample offset overflows".into()))?;
            decode_time = decode_time.saturating_add(u64::from(duration));
        }
        next_offset = offset;
    }
    Ok((
        TrackFragment {
            track_id,
            base_decode_time,
            samples,
        },
        next_offset,
    ))
}

/// Summary of one track inside a fragment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TrackRunInfo {
    /// Track ID.
    pub track_id: u32,
    /// `tfdt` (track timescale).
    pub start: u64,
    /// Sum of the sample durations.
    pub duration: u64,
    /// Number of samples.
    pub samples: u32,
    /// The first sample is a sync sample.
    pub keyframe: bool,
}

/// One fragment (`moof` + `mdat`) of a file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FragmentInfo {
    /// Offset of the `moof` box.
    pub offset: u64,
    /// Length of `moof` + `mdat`: the byte range `offset..offset + len` is the HLS segment.
    pub len: u64,
    /// Length of the `moof` box.
    pub moof_len: u32,
    /// `mfhd` sequence number.
    pub sequence: u32,
    /// Per track.
    pub tracks: Vec<TrackRunInfo>,
}

impl FragmentInfo {
    /// The summary for one track.
    pub fn track(&self, id: u32) -> Option<&TrackRunInfo> {
        self.tracks.iter().find(|t| t.track_id == id)
    }
}

/// The index of a file: init segment, complete fragments, and where valid data ends.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileIndex {
    /// The init segment.
    pub init: InitInfo,
    /// Complete fragments in file order.
    pub fragments: Vec<FragmentInfo>,
    /// End of the last complete fragment (or of the init segment): truncate the file here.
    pub valid_len: u64,
    /// The file's length when scanned.
    pub file_len: u64,
}

impl FileIndex {
    /// Bytes after the last complete fragment (a fragment torn by a crash).
    pub fn is_truncated(&self) -> bool {
        self.valid_len < self.file_len
    }

    /// Start, end (exclusive) of the first video track, in its timescale.
    pub fn video_span(&self) -> Option<(u64, u64)> {
        let id = self.init.video_track()?.id;
        let mut runs = self.fragments.iter().filter_map(|f| f.track(id));
        let first = runs.next()?;
        let last = self.fragments.iter().rev().find_map(|f| f.track(id))?;
        Some((first.start, last.start.saturating_add(last.duration)))
    }
}

fn read_exact_at<R: Read + Seek>(r: &mut R, offset: u64, len: usize) -> Result<Vec<u8>> {
    r.seek(SeekFrom::Start(offset))?;
    let mut buf = vec![0u8; len];
    r.read_exact(&mut buf)?;
    Ok(buf)
}

/// The header of the box at `pos`, or `None` when the file ends inside it.
fn header_at<R: Read + Seek>(r: &mut R, pos: u64, file_len: u64) -> Result<Option<BoxHeader>> {
    let avail = (file_len - pos).min(16) as usize;
    if avail < 8 {
        return Ok(None);
    }
    let buf = read_exact_at(r, pos, avail)?;
    BoxHeader::parse(&buf)
}

/// Largest `moov`/`moof` read into memory (a camera fragment's `moof` is a few KB).
const MAX_HEADER_BOX: u64 = 16 << 20;

/// Scans a file: parses the init segment and every complete fragment, and finds where valid
/// data ends. A fragment whose `moof` or `mdat` is cut short, or whose samples point outside
/// its `mdat`, ends the scan there (`valid_len`); the caller may truncate the file to it
/// (`File::set_len`). Boxes other than `moof`/`mdat` between fragments are skipped. A box
/// header that cannot be valid (size below the header, a 64-bit size past the end of the
/// file) after the init segment is treated like a torn tail too.
pub fn scan<R: Read + Seek>(r: &mut R) -> Result<FileIndex> {
    let file_len = r.seek(SeekFrom::End(0))?;
    // init: every box up to and including moov
    let mut pos = 0u64;
    let init = loop {
        let Some(h) = header_at(r, pos, file_len)? else {
            return invalid("file ends before the init segment");
        };
        // size 0: to the end of the file; header_at guarantees at least 8 bytes there, and
        // any explicit size is at least the header, so pos always moves forward
        let size = h.size.unwrap_or(file_len - pos);
        let Some(end) = pos.checked_add(size).filter(|&e| e <= file_len) else {
            return invalid("file ends inside the init segment");
        };
        if &h.typ == b"moov" {
            if size > MAX_HEADER_BOX {
                return invalid("moov too large");
            }
            // moov alone: its len is then counted from the file start
            let moov = read_exact_at(r, pos, size as usize)?;
            let mut info = parse_init(&moov)?;
            info.len = end;
            break info;
        }
        if &h.typ == b"moof" {
            return invalid("moof before moov");
        }
        pos = end;
    };
    pos = init.len;
    let mut fragments = Vec::new();
    let mut valid_len = pos;
    // a header that is missing, cut short or impossible ends the scan; I/O errors do not
    let header = |r: &mut R, pos: u64| match header_at(r, pos, file_len) {
        Ok(h) => Ok(h),
        Err(Error::Invalid(_)) => Ok(None),
        Err(e) => Err(e),
    };
    while pos < file_len {
        let Some(h) = header(r, pos)? else {
            break;
        };
        let Some(size) = h.size else { break }; // size 0: still being written
        // size >= 8 (BoxHeader rejects less), so `end` is always past `pos`
        let Some(end) = pos.checked_add(size).filter(|&e| e <= file_len && e > pos) else {
            break;
        };
        if &h.typ != b"moof" {
            pos = end;
            if &h.typ != b"mdat" {
                valid_len = pos; // free/skip/sidx/... between fragments
            }
            continue;
        }
        if size > MAX_HEADER_BOX {
            break;
        }
        let moof_bytes = read_exact_at(r, pos, size as usize)?;
        let Ok(moof) = parse_moof(&moof_bytes, pos, &init) else {
            break;
        };
        let mdat_pos = end;
        let Some(mh) = header(r, mdat_pos)? else {
            break;
        };
        if &mh.typ != b"mdat" {
            break;
        }
        let Some(mdat_size) = mh.size else { break };
        let Some(mdat_end) = mdat_pos.checked_add(mdat_size).filter(|&e| e <= file_len) else {
            break;
        };
        let data_start = mdat_pos + u64::from(mh.header_len);
        let inside = moof.trafs.iter().flat_map(|t| &t.samples).all(|s| {
            s.offset >= data_start
                && s.offset
                    .checked_add(u64::from(s.size))
                    .is_some_and(|e| e <= mdat_end)
        });
        if !inside {
            break;
        }
        fragments.push(FragmentInfo {
            offset: pos,
            len: mdat_end - pos,
            moof_len: size as u32,
            sequence: moof.sequence,
            tracks: moof
                .trafs
                .iter()
                .map(|t| TrackRunInfo {
                    track_id: t.track_id,
                    start: t.base_decode_time,
                    duration: t.samples.iter().map(|s| u64::from(s.duration)).sum(),
                    samples: t.samples.len() as u32,
                    keyframe: t.samples.first().is_some_and(|s| s.keyframe),
                })
                .collect(),
        });
        pos = mdat_end;
        valid_len = pos;
    }
    Ok(FileIndex {
        init,
        fragments,
        valid_len,
        file_len,
    })
}

/// Reads and parses the `moof` of an indexed fragment, giving every sample's position and time.
pub fn read_fragment<R: Read + Seek>(
    r: &mut R,
    fragment: &FragmentInfo,
    init: &InitInfo,
) -> Result<Moof> {
    let moof = read_exact_at(r, fragment.offset, fragment.moof_len as usize)?;
    parse_moof(&moof, fragment.offset, init)
}

/// Reads the init segment bytes (`0..init.len`).
pub fn read_init_bytes<R: Read + Seek>(r: &mut R, init: &InitInfo) -> Result<Vec<u8>> {
    let len = usize::try_from(init.len).map_err(|_| Error::Invalid("init too large".into()))?;
    read_exact_at(r, 0, len)
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::*;
    use crate::audio::{AacConfig, AudioConfig, G711Law};
    use crate::fragment::{Sample, TrackRun, write_fragment};
    use crate::h264::AvcConfig;
    use crate::h264::tests_support::{PPS, SPS};
    use crate::init::{Track, VideoConfig, init_segment};

    fn tracks() -> Vec<Track> {
        vec![
            Track::video(
                1,
                VideoConfig::H264(AvcConfig::new(vec![SPS.to_vec()], vec![PPS.to_vec()]).unwrap()),
            ),
            Track::audio(
                2,
                AudioConfig::Aac(AacConfig::from_asc(&[0x15, 0x88]).unwrap()),
            ),
        ]
    }

    fn file(fragments: u64) -> Vec<u8> {
        let mut out = init_segment(&tracks()).unwrap();
        let frames: Vec<Vec<u8>> = (0..5u8).map(|i| vec![0, 0, 0, 2, 0x41, i]).collect();
        let audio = vec![0x21u8; 9];
        for n in 0..fragments {
            let runs = [
                TrackRun {
                    track_id: 1,
                    base_decode_time: n * 15000,
                    samples: frames
                        .iter()
                        .enumerate()
                        .map(|(i, d)| Sample {
                            data: d,
                            duration: 3000,
                            keyframe: i == 0,
                            composition_offset: 0,
                        })
                        .collect(),
                },
                TrackRun {
                    track_id: 2,
                    base_decode_time: n * 1024,
                    samples: vec![Sample {
                        data: &audio,
                        duration: 1024,
                        keyframe: true,
                        composition_offset: 0,
                    }],
                },
            ];
            write_fragment(&mut out, n as u32 + 1, &runs).unwrap();
        }
        out
    }

    #[test]
    fn parses_init_tracks() {
        let init = init_segment(&tracks()).unwrap();
        let info = parse_init(&init).unwrap();
        assert_eq!(info.len as usize, init.len());
        assert_eq!(info.tracks.len(), 2);
        let v = &info.tracks[0];
        assert!(v.is_video());
        assert_eq!(
            (v.id, v.timescale, &v.sample_entry, v.width, v.height),
            (1, 90000, b"avc1", 166, 94)
        );
        assert_eq!(v.codec_string().unwrap(), "avc1.64000a");
        let a = &info.tracks[1];
        assert_eq!(
            (a.timescale, &a.sample_entry, a.channels, a.sample_rate),
            (8000, b"mp4a", 1, 8000)
        );
        assert_eq!(a.codec_config, vec![0x15, 0x88]);
        assert_eq!(
            info.mime_type(),
            "video/mp4; codecs=\"avc1.64000a, mp4a.40.2\""
        );
        let g = init_segment(&[Track::audio(
            5,
            AudioConfig::G711 {
                law: G711Law::ALaw,
                sample_rate: 8000,
                channels: 1,
            },
        )])
        .unwrap();
        let g = parse_init(&g).unwrap();
        assert_eq!(g.tracks[0].codec_string().unwrap(), "alaw");
        assert_eq!(g.mime_type(), "audio/mp4; codecs=\"alaw\"");
        assert!(parse_init(&init[..40]).is_err());
    }

    #[test]
    fn scan_rebuilds_the_index() {
        let data = file(3);
        let idx = scan(&mut Cursor::new(&data)).unwrap();
        assert!(!idx.is_truncated());
        assert_eq!(idx.valid_len as usize, data.len());
        assert_eq!(idx.fragments.len(), 3);
        for (n, f) in idx.fragments.iter().enumerate() {
            assert_eq!(f.sequence as usize, n + 1);
            let v = f.track(1).unwrap();
            assert_eq!(
                (v.start, v.duration, v.samples, v.keyframe),
                (n as u64 * 15000, 15000, 5, true)
            );
            let a = f.track(2).unwrap();
            assert_eq!((a.start, a.duration, a.samples), (n as u64 * 1024, 1024, 1));
        }
        assert_eq!(
            idx.fragments[1].offset,
            idx.fragments[0].offset + idx.fragments[0].len
        );
        assert_eq!(idx.video_span(), Some((0, 45000)));

        let moof = read_fragment(&mut Cursor::new(&data), &idx.fragments[1], &idx.init).unwrap();
        let v = &moof.trafs[0].samples;
        assert_eq!(v.len(), 5);
        assert!(v[0].keyframe && !v[1].keyframe);
        assert_eq!(v[2].decode_time, 15000 + 6000);
        let s = v[3];
        assert_eq!(
            &data[s.offset as usize..(s.offset + u64::from(s.size)) as usize],
            &[0, 0, 0, 2, 0x41, 3]
        );
        let a = moof.trafs[1].samples[0];
        assert_eq!(
            &data[a.offset as usize..(a.offset + u64::from(a.size)) as usize],
            &[0x21; 9]
        );
        assert_eq!(
            read_init_bytes(&mut Cursor::new(&data), &idx.init)
                .unwrap()
                .len() as u64,
            idx.init.len
        );
    }

    #[test]
    fn scan_finds_torn_tails() {
        let data = file(2);
        let full = scan(&mut Cursor::new(&data)).unwrap();
        let second = full.fragments[1].clone();
        let end_first = second.offset;
        // cut inside the second mdat, inside its moof, inside its moof header
        for cut in [
            data.len() - 1,
            (second.offset + 20) as usize,
            (second.offset + 4) as usize,
        ] {
            let idx = scan(&mut Cursor::new(&data[..cut])).unwrap();
            assert!(idx.is_truncated(), "cut at {cut}");
            assert_eq!(idx.valid_len, end_first);
            assert_eq!(idx.fragments.len(), 1);
        }
        // moof complete, mdat header missing
        let cut = (second.offset + u64::from(second.moof_len)) as usize;
        assert_eq!(
            scan(&mut Cursor::new(&data[..cut])).unwrap().valid_len,
            end_first
        );
        // only the init segment
        let idx = scan(&mut Cursor::new(&data[..full.init.len as usize + 3])).unwrap();
        assert_eq!((idx.valid_len, idx.fragments.len()), (full.init.len, 0));
        // no init segment at all
        assert!(scan(&mut Cursor::new(&data[..50])).is_err());
        // a free box between fragments is skipped
        let mut with_free = data[..end_first as usize].to_vec();
        with_free.extend_from_slice(&[0, 0, 0, 8, b'f', b'r', b'e', b'e']);
        with_free.extend_from_slice(&data[end_first as usize..]);
        assert_eq!(
            scan(&mut Cursor::new(&with_free)).unwrap().fragments.len(),
            2
        );
    }

    #[test]
    fn scan_stops_at_samples_outside_mdat() {
        let mut data = file(1);
        let idx = scan(&mut Cursor::new(&data)).unwrap();
        let f = &idx.fragments[0];
        // shrink the mdat size by one byte and drop the last byte: the audio sample runs past it
        let mdat = (f.offset + u64::from(f.moof_len)) as usize;
        let size = u32::from_be_bytes(data[mdat..mdat + 4].try_into().unwrap()) - 1;
        data[mdat..mdat + 4].copy_from_slice(&size.to_be_bytes());
        data.pop();
        let idx = scan(&mut Cursor::new(&data)).unwrap();
        assert_eq!(idx.fragments.len(), 0);
        assert_eq!(idx.valid_len, idx.init.len);
    }

    #[test]
    fn trex_defaults_fill_missing_fields() {
        let mut info = parse_init(&init_segment(&tracks()).unwrap()).unwrap();
        info.tracks[0].trex_defaults = (3000, 6, 0x0101_0000);
        // hand-made traf: tfhd (no defaults), tfdt v0, trun with only data offset, 2 samples
        let mut b = crate::boxes::BoxBuf::new();
        let moof = b.start(b"moof");
        let traf = b.start(b"traf");
        let p = b.start_full(b"tfhd", 0, 0);
        b.u32(1);
        b.end(p);
        let p = b.start_full(b"tfdt", 0, 0);
        b.u32(77);
        b.end(p);
        let p = b.start_full(b"trun", 0, 0x001);
        b.u32(2);
        b.i32(100);
        b.end(p);
        b.end(traf);
        b.end(moof);
        let m = parse_moof(&b.buf, 1000, &info).unwrap();
        let s = &m.trafs[0].samples;
        assert_eq!(
            s[0],
            SampleRef {
                offset: 1100,
                size: 6,
                decode_time: 77,
                duration: 3000,
                keyframe: false,
                composition_offset: 0
            }
        );
        assert_eq!((s[1].offset, s[1].decode_time), (1106, 3077));
    }

    #[test]
    fn a_huge_sample_count_is_refused() {
        let info = parse_init(&init_segment(&tracks()).unwrap()).unwrap();
        let mut b = crate::boxes::BoxBuf::new();
        let moof = b.start(b"moof");
        let traf = b.start(b"traf");
        let p = b.start_full(b"tfhd", 0, 0);
        b.u32(1);
        b.end(p);
        // no per-sample fields: the count alone would fill the memory
        let p = b.start_full(b"trun", 0, 0x001);
        b.u32(u32::MAX);
        b.i32(100);
        b.end(p);
        b.end(traf);
        b.end(moof);
        assert!(parse_moof(&b.buf, 1000, &info).is_err());
    }

    #[test]
    fn scan_terminates_on_huge_largesize() {
        let mut data = file(1);
        let good = data.len() as u64;
        // a box whose 64-bit size wraps pos + size around: must end the scan, not loop
        data.extend_from_slice(&1u32.to_be_bytes());
        data.extend_from_slice(b"free");
        data.extend_from_slice(&0xFFFF_FFFF_FFFF_FFF0u64.to_be_bytes());
        data.extend_from_slice(&[0; 32]);
        let idx = scan(&mut Cursor::new(&data)).unwrap();
        assert_eq!(idx.fragments.len(), 1);
        assert_eq!(idx.valid_len, good);
        // the same as a moof (the mdat end check)
        let mut data = file(1);
        data.extend_from_slice(&1u32.to_be_bytes());
        data.extend_from_slice(b"moof");
        data.extend_from_slice(&0xFFFF_FFFF_FFFF_FFF0u64.to_be_bytes());
        let idx = scan(&mut Cursor::new(&data)).unwrap();
        assert_eq!(idx.valid_len, good);
    }

    #[test]
    fn scan_terminates_on_zero_and_short_sizes() {
        for header in [[0u8, 0, 0, 0], [0, 0, 0, 4], [0, 0, 0, 7]] {
            for typ in [b"moof", b"free"] {
                let mut data = file(2);
                let good = data.len() as u64;
                data.extend_from_slice(&header);
                data.extend_from_slice(typ);
                data.extend_from_slice(&[0; 24]);
                let idx = scan(&mut Cursor::new(&data)).unwrap();
                assert_eq!(idx.fragments.len(), 2, "{header:?} {typ:?}");
                assert_eq!(idx.valid_len, good, "{header:?} {typ:?}");
            }
        }
    }

    #[test]
    fn later_trafs_start_after_the_previous_traf_data() {
        let info = parse_init(&init_segment(&tracks()).unwrap()).unwrap();
        // two trafs, tfhd without base-data-offset-present or default-base-is-moof
        let mut b = crate::boxes::BoxBuf::new();
        let moof = b.start(b"moof");
        // video: data offset 100 from the moof start, samples of 6 and 7 bytes
        let traf = b.start(b"traf");
        let p = b.start_full(b"tfhd", 0, 0);
        b.u32(1);
        b.end(p);
        let p = b.start_full(b"trun", 0, 0x001 | 0x200);
        b.u32(2);
        b.i32(100);
        b.u32(6);
        b.u32(7);
        b.end(p);
        b.end(traf);
        // audio: data offset 4 from the end of the video data, one 9-byte sample
        let traf = b.start(b"traf");
        let p = b.start_full(b"tfhd", 0, 0);
        b.u32(2);
        b.end(p);
        let p = b.start_full(b"trun", 0, 0x001 | 0x200);
        b.u32(1);
        b.i32(4);
        b.u32(9);
        b.end(p);
        // a second trun without data offset continues after the first
        let p = b.start_full(b"trun", 0, 0x200);
        b.u32(1);
        b.u32(5);
        b.end(p);
        b.end(traf);
        b.end(moof);
        let m = parse_moof(&b.buf, 1000, &info).unwrap();
        let offsets: Vec<Vec<u64>> = m
            .trafs
            .iter()
            .map(|t| t.samples.iter().map(|s| s.offset).collect())
            .collect();
        assert_eq!(offsets, vec![vec![1100, 1106], vec![1117, 1126]]);
        // with default-base-is-moof the audio offset counts from the moof again
        let mut b2 = b.buf.clone();
        let tfhd2 = b2
            .windows(4)
            .enumerate()
            .filter(|(_, w)| w == b"tfhd")
            .nth(1)
            .unwrap()
            .0;
        b2[tfhd2 + 5] = 0x02; // flags 0x020000
        let m = parse_moof(&b2, 1000, &info).unwrap();
        assert_eq!(m.trafs[1].samples[0].offset, 1004);
    }

    #[test]
    fn esds_parsing() {
        let mut esds = vec![0, 0, 0, 0];
        esds.extend_from_slice(&crate::init::esds_body(&[0x12, 0x10]));
        assert_eq!(parse_esds_asc(&esds), Some(vec![0x12, 0x10]));
        assert_eq!(parse_esds_asc(&[0, 0, 0, 0, 4, 0]), None);
    }
}
