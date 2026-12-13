//! Media fragments: `moof` (`mfhd`, one `traf` per track with `tfhd`/`tfdt`/`trun`) + `mdat`.
//!
//! Only the header (`moof` and the `mdat` box header) is built in memory; the sample bytes are
//! written straight from the caller's buffers ([`write_fragment`], or [`FragmentHeader`] +
//! [`payload_slices`] for a `writev`/socket of one's own).

use std::io::{self, IoSlice, Write};

use crate::boxes::BoxBuf;
use crate::error::{Result, invalid};

/// `sample_flags` of a sync sample (depends on no other sample).
pub const SAMPLE_FLAGS_SYNC: u32 = 0x0200_0000;
/// `sample_flags` of a non-sync sample (depends on others, `sample_is_non_sync_sample`).
pub const SAMPLE_FLAGS_NON_SYNC: u32 = 0x0101_0000;

const TFHD_DEFAULT_DURATION: u32 = 0x08;
const TFHD_DEFAULT_SIZE: u32 = 0x10;
const TFHD_DEFAULT_FLAGS: u32 = 0x20;
const TFHD_DEFAULT_BASE_IS_MOOF: u32 = 0x02_0000;
const TRUN_DATA_OFFSET: u32 = 0x001;
const TRUN_FIRST_FLAGS: u32 = 0x004;
const TRUN_DURATION: u32 = 0x100;
const TRUN_SIZE: u32 = 0x200;
const TRUN_FLAGS: u32 = 0x400;
const TRUN_CTS: u32 = 0x800;

/// The `sample_flags` for a sample.
pub fn sample_flags(keyframe: bool) -> u32 {
    if keyframe {
        SAMPLE_FLAGS_SYNC
    } else {
        SAMPLE_FLAGS_NON_SYNC
    }
}

/// One sample (a video access unit or an audio frame) of a fragment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Sample<'a> {
    /// Sample bytes: 4-byte length-prefixed NAL units for video, a raw frame for audio.
    pub data: &'a [u8],
    /// Duration in the track's timescale.
    pub duration: u32,
    /// Sync sample (IDR/IRAP; every audio frame).
    pub keyframe: bool,
    /// Presentation minus decode time (0 without B-frames, the camera case).
    pub composition_offset: i32,
}

/// The samples of one track in a fragment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrackRun<'a> {
    /// Track ID from the init segment.
    pub track_id: u32,
    /// Decode time of the first sample (`tfdt`), in the track's timescale.
    pub base_decode_time: u64,
    /// The samples, in decode order.
    pub samples: Vec<Sample<'a>>,
}

impl TrackRun<'_> {
    /// Sum of the sample sizes.
    pub fn data_len(&self) -> u64 {
        self.samples.iter().map(|s| s.data.len() as u64).sum()
    }

    /// Sum of the sample durations.
    pub fn duration(&self) -> u64 {
        self.samples.iter().map(|s| u64::from(s.duration)).sum()
    }
}

/// The in-memory part of a fragment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FragmentHeader {
    /// `moof` box followed by the `mdat` box header.
    pub bytes: Vec<u8>,
    /// Length of the `moof` box.
    pub moof_len: u32,
    /// Bytes of sample data after `bytes` (the `mdat` payload).
    pub payload_len: u64,
}

impl FragmentHeader {
    /// Whole fragment length on disk.
    pub fn fragment_len(&self) -> u64 {
        self.bytes.len() as u64 + self.payload_len
    }
}

struct RunLayout {
    tfhd_flags: u32,
    default_duration: u32,
    default_size: u32,
    default_flags: u32,
    trun_flags: u32,
    first_flags: u32,
}

fn layout(run: &TrackRun<'_>) -> Result<RunLayout> {
    let s = &run.samples;
    let Some(first) = s.first() else {
        return invalid("track run without samples");
    };
    if s.iter().any(|x| u32::try_from(x.data.len()).is_err()) {
        return invalid("sample larger than 4 GiB");
    }
    let mut l = RunLayout {
        tfhd_flags: TFHD_DEFAULT_BASE_IS_MOOF,
        default_duration: 0,
        default_size: 0,
        default_flags: 0,
        trun_flags: TRUN_DATA_OFFSET,
        first_flags: 0,
    };
    if s.iter().all(|x| x.duration == first.duration) {
        l.tfhd_flags |= TFHD_DEFAULT_DURATION;
        l.default_duration = first.duration;
    } else {
        l.trun_flags |= TRUN_DURATION;
    }
    if s.iter().all(|x| x.data.len() == first.data.len()) {
        l.tfhd_flags |= TFHD_DEFAULT_SIZE;
        l.default_size = first.data.len() as u32;
    } else {
        l.trun_flags |= TRUN_SIZE;
    }
    let rest_flags = s
        .get(1)
        .map_or(sample_flags(first.keyframe), |x| sample_flags(x.keyframe));
    if s.iter()
        .skip(1)
        .all(|x| sample_flags(x.keyframe) == rest_flags)
    {
        l.tfhd_flags |= TFHD_DEFAULT_FLAGS;
        l.default_flags = rest_flags;
        if sample_flags(first.keyframe) != rest_flags {
            l.trun_flags |= TRUN_FIRST_FLAGS;
            l.first_flags = sample_flags(first.keyframe);
        }
    } else {
        l.trun_flags |= TRUN_FLAGS;
    }
    if s.iter().any(|x| x.composition_offset != 0) {
        l.trun_flags |= TRUN_CTS;
    }
    Ok(l)
}

pub(crate) fn write_mfhd(b: &mut BoxBuf, sequence: u32) {
    let p = b.start_full(b"mfhd", 0, 0);
    b.u32(sequence);
    b.end(p);
}

fn write_tfhd(b: &mut BoxBuf, track_id: u32, l: &RunLayout) {
    let p = b.start_full(b"tfhd", 0, l.tfhd_flags);
    b.u32(track_id);
    if l.tfhd_flags & TFHD_DEFAULT_DURATION != 0 {
        b.u32(l.default_duration);
    }
    if l.tfhd_flags & TFHD_DEFAULT_SIZE != 0 {
        b.u32(l.default_size);
    }
    if l.tfhd_flags & TFHD_DEFAULT_FLAGS != 0 {
        b.u32(l.default_flags);
    }
    b.end(p);
}

pub(crate) fn write_tfdt(b: &mut BoxBuf, base_decode_time: u64) {
    let p = b.start_full(b"tfdt", 1, 0);
    b.u64(base_decode_time);
    b.end(p);
}

/// Writes a `trun`; returns the position of its `data_offset` field for patching.
fn write_trun(b: &mut BoxBuf, run: &TrackRun<'_>, l: &RunLayout) -> usize {
    let version = u8::from(l.trun_flags & TRUN_CTS != 0);
    let p = b.start_full(b"trun", version, l.trun_flags);
    b.u32(run.samples.len() as u32);
    let offset_pos = b.len();
    b.i32(0);
    if l.trun_flags & TRUN_FIRST_FLAGS != 0 {
        b.u32(l.first_flags);
    }
    for s in &run.samples {
        if l.trun_flags & TRUN_DURATION != 0 {
            b.u32(s.duration);
        }
        if l.trun_flags & TRUN_SIZE != 0 {
            b.u32(s.data.len() as u32);
        }
        if l.trun_flags & TRUN_FLAGS != 0 {
            b.u32(sample_flags(s.keyframe));
        }
        if l.trun_flags & TRUN_CTS != 0 {
            b.i32(s.composition_offset);
        }
    }
    b.end(p);
    offset_pos
}

/// Builds the `moof` and `mdat` header of a fragment. The sample data must follow in the
/// order of `runs` and of their samples (see [`payload_slices`]).
pub fn fragment_header(sequence: u32, runs: &[TrackRun<'_>]) -> Result<FragmentHeader> {
    if runs.is_empty() {
        return invalid("fragment without track runs");
    }
    let layouts = runs.iter().map(layout).collect::<Result<Vec<_>>>()?;
    let mut b = BoxBuf::new();
    let moof = b.start(b"moof");
    write_mfhd(&mut b, sequence);
    let mut offset_fields = Vec::with_capacity(runs.len());
    for (run, l) in runs.iter().zip(&layouts) {
        let traf = b.start(b"traf");
        write_tfhd(&mut b, run.track_id, l);
        write_tfdt(&mut b, run.base_decode_time);
        offset_fields.push(write_trun(&mut b, run, l));
        b.end(traf);
    }
    b.end(moof);
    let moof_len = b.len();
    let payload_len: u64 = runs.iter().map(TrackRun::data_len).sum();
    let mdat_header_len = if payload_len + 8 <= u64::from(u32::MAX) {
        8
    } else {
        16
    };
    let mut offset = (moof_len + mdat_header_len) as u64;
    for (pos, run) in offset_fields.into_iter().zip(runs) {
        let Ok(off) = i32::try_from(offset) else {
            return invalid("fragment larger than 2 GiB");
        };
        b.patch_u32(pos, off as u32);
        offset += run.data_len();
    }
    if mdat_header_len == 8 {
        b.u32((payload_len + 8) as u32);
        b.bytes(b"mdat");
    } else {
        b.u32(1);
        b.bytes(b"mdat");
        b.u64(payload_len + 16);
    }
    Ok(FragmentHeader {
        bytes: b.buf,
        moof_len: moof_len as u32,
        payload_len,
    })
}

/// The header followed by every sample's bytes, ready for vectored writing.
pub fn payload_slices<'a>(header: &'a [u8], runs: &'a [TrackRun<'a>]) -> Vec<IoSlice<'a>> {
    let mut v = Vec::with_capacity(1 + runs.iter().map(|r| r.samples.len()).sum::<usize>());
    v.push(IoSlice::new(header));
    for r in runs {
        v.extend(
            r.samples
                .iter()
                .filter(|s| !s.data.is_empty())
                .map(|s| IoSlice::new(s.data)),
        );
    }
    v
}

/// `write_all` for vectored writes (stable Rust has no `write_all_vectored`).
pub fn write_all_vectored<W: Write + ?Sized>(
    w: &mut W,
    mut slices: &mut [IoSlice<'_>],
) -> io::Result<()> {
    IoSlice::advance_slices(&mut slices, 0);
    while !slices.is_empty() {
        match w.write_vectored(slices) {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "failed to write whole fragment",
                ));
            }
            Ok(n) => IoSlice::advance_slices(&mut slices, n),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Writes one fragment (header + sample data, no copy of the samples); returns its length.
pub fn write_fragment<W: Write + ?Sized>(
    w: &mut W,
    sequence: u32,
    runs: &[TrackRun<'_>],
) -> Result<u64> {
    let header = fragment_header(sequence, runs)?;
    let mut slices = payload_slices(&header.bytes, runs);
    write_all_vectored(w, &mut slices)?;
    Ok(header.fragment_len())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::boxes::{Fields, find_box, iter_boxes};

    fn video_run<'a>(data: &'a [Vec<u8>], base: u64) -> TrackRun<'a> {
        TrackRun {
            track_id: 1,
            base_decode_time: base,
            samples: data
                .iter()
                .enumerate()
                .map(|(i, d)| Sample {
                    data: d,
                    duration: 3000,
                    keyframe: i == 0,
                    composition_offset: 0,
                })
                .collect(),
        }
    }

    #[test]
    fn mfhd_tfdt_boxes() {
        let mut b = BoxBuf::new();
        write_mfhd(&mut b, 9);
        assert_eq!(
            b.buf,
            vec![0, 0, 0, 16, b'm', b'f', b'h', b'd', 0, 0, 0, 0, 0, 0, 0, 9]
        );
        let mut b = BoxBuf::new();
        write_tfdt(&mut b, 1 << 33);
        assert_eq!(b.len(), 20);
        assert_eq!(b.buf[8], 1, "version 1, 64-bit time");
        assert_eq!(&b.buf[12..20], &(1u64 << 33).to_be_bytes());
    }

    #[test]
    fn gop_fragment_uses_defaults() {
        let data = vec![vec![1u8; 10], vec![2; 5], vec![3; 7]];
        let runs = [video_run(&data, 90_000)];
        let h = fragment_header(4, &runs).unwrap();
        assert_eq!(h.payload_len, 22);
        let moof = &h.bytes[..h.moof_len as usize];
        let mdat = &h.bytes[h.moof_len as usize..];
        assert_eq!(mdat, &[0, 0, 0, 30, b'm', b'd', b'a', b't']);
        let (_, moof_body) = iter_boxes(moof).next().unwrap().unwrap();
        let traf = find_box(moof_body, b"traf").unwrap().unwrap();
        let tfhd = find_box(traf, b"tfhd").unwrap().unwrap();
        let mut f = Fields::new(tfhd);
        let (_, flags) = f.full().unwrap();
        assert_eq!(
            flags,
            TFHD_DEFAULT_BASE_IS_MOOF | TFHD_DEFAULT_DURATION | TFHD_DEFAULT_FLAGS
        );
        assert_eq!(f.u32().unwrap(), 1);
        assert_eq!(f.u32().unwrap(), 3000);
        assert_eq!(f.u32().unwrap(), SAMPLE_FLAGS_NON_SYNC);
        let trun = find_box(traf, b"trun").unwrap().unwrap();
        let mut f = Fields::new(trun);
        let (v, flags) = f.full().unwrap();
        assert_eq!(
            (v, flags),
            (0, TRUN_DATA_OFFSET | TRUN_FIRST_FLAGS | TRUN_SIZE)
        );
        assert_eq!(f.u32().unwrap(), 3);
        assert_eq!(
            f.u32().unwrap(),
            h.moof_len + 8,
            "data offset from moof start"
        );
        assert_eq!(f.u32().unwrap(), SAMPLE_FLAGS_SYNC);
        assert_eq!(
            [f.u32().unwrap(), f.u32().unwrap(), f.u32().unwrap()],
            [10, 5, 7]
        );
    }

    #[test]
    fn irregular_run_uses_per_sample_fields() {
        let d = [vec![0u8; 4], vec![0; 4], vec![0; 4]];
        let run = TrackRun {
            track_id: 2,
            base_decode_time: 0,
            samples: vec![
                Sample {
                    data: &d[0],
                    duration: 1,
                    keyframe: false,
                    composition_offset: 0,
                },
                Sample {
                    data: &d[1],
                    duration: 2,
                    keyframe: true,
                    composition_offset: -3,
                },
                Sample {
                    data: &d[2],
                    duration: 3,
                    keyframe: false,
                    composition_offset: 0,
                },
            ],
        };
        let l = layout(&run).unwrap();
        assert_eq!(l.tfhd_flags, TFHD_DEFAULT_BASE_IS_MOOF | TFHD_DEFAULT_SIZE);
        assert_eq!(
            l.trun_flags,
            TRUN_DATA_OFFSET | TRUN_DURATION | TRUN_FLAGS | TRUN_CTS
        );
        let mut b = BoxBuf::new();
        write_trun(&mut b, &run, &l);
        assert_eq!(b.buf[8], 1, "signed composition offsets need version 1");
        assert_eq!(b.len(), 12 + 8 + 3 * 12);
    }

    #[test]
    fn two_tracks_share_one_mdat() {
        let v = vec![vec![9u8; 100], vec![8; 50]];
        let a = [vec![7u8; 20], vec![6u8; 20]];
        let runs = [
            video_run(&v, 0),
            TrackRun {
                track_id: 2,
                base_decode_time: 0,
                samples: a
                    .iter()
                    .map(|d| Sample {
                        data: d,
                        duration: 1024,
                        keyframe: true,
                        composition_offset: 0,
                    })
                    .collect(),
            },
        ];
        let mut out = Vec::new();
        let len = write_fragment(&mut out, 1, &runs).unwrap();
        assert_eq!(len as usize, out.len());
        let h = fragment_header(1, &runs).unwrap();
        assert_eq!(&out[..h.bytes.len()], &h.bytes[..]);
        assert_eq!(&out[h.bytes.len()..h.bytes.len() + 100], &[9u8; 100][..]);
        assert_eq!(&out[out.len() - 40..], &[[7u8; 20], [6u8; 20]].concat()[..]);
        // the audio trun points after the video data
        let (_, moof) = iter_boxes(&out).next().unwrap().unwrap();
        let trafs: Vec<_> = iter_boxes(moof)
            .map(|b| b.unwrap())
            .filter(|(t, _)| t == b"traf")
            .collect();
        let trun = find_box(trafs[1].1, b"trun").unwrap().unwrap();
        let off = u32::from_be_bytes(trun[8..12].try_into().unwrap());
        assert_eq!(off, h.moof_len + 8 + 150);
        assert!(fragment_header(1, &[]).is_err());
        assert!(
            fragment_header(
                1,
                &[TrackRun {
                    track_id: 1,
                    base_decode_time: 0,
                    samples: vec![]
                }]
            )
            .is_err()
        );
    }

    #[test]
    fn vectored_write_handles_short_writes() {
        struct Dribble(Vec<u8>);
        impl Write for Dribble {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                let n = buf.len().min(3);
                self.0.extend_from_slice(&buf[..n]);
                Ok(n)
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let parts = [b"hello".as_slice(), b"", b" world"];
        let mut slices: Vec<IoSlice<'_>> = parts.iter().map(|p| IoSlice::new(p)).collect();
        let mut w = Dribble(Vec::new());
        write_all_vectored(&mut w, &mut slices).unwrap();
        assert_eq!(w.0, b"hello world");
    }
}
