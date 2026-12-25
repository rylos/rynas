//! Fragment re-timing (package P step 2): a stored fragment rebuilt with one video track
//! (id 1), decode time `abs − origin` and its own sequence number; the `moof` from the
//! parsed `trun` samples ([`rynas_mp4::fragment::fragment_header`]), the `mdat` bytes copied
//! from the file. Key frames only: the fragment's first sample with its whole duration.
//! Audio is not played or exported in V4.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use rynas_mp4::fragment::{Sample, TrackRun, fragment_header};
use rynas_mp4::reader::{InitInfo, SampleRef, TrackFragment};

use super::footage::AbsFrag;

/// File ranges (offset, length).
pub type Ranges = Vec<(u64, u64)>;

/// The first bytes read of a fragment (its `moof` is a few KB; read again when larger).
const HEAD_READ: u64 = 16 << 10;

pub fn read_init(f: &mut File, init_len: u64) -> Result<InitInfo, String> {
    if init_len == 0 || init_len > 16 << 20 {
        return Err("no init segment".into());
    }
    let mut b = vec![0u8; init_len as usize];
    f.seek(SeekFrom::Start(0)).and_then(|_| f.read_exact(&mut b)).map_err(|e| e.to_string())?;
    let mut info = rynas_mp4::reader::parse_init(&b).map_err(|e| e.to_string())?;
    info.len = init_len;
    check_clock(&info)?;
    Ok(info)
}

/// The rebuilt fragments and init segments say 90 kHz and the index keeps 90 kHz times: a
/// recording whose video track has another clock is refused, never played or exported wrong
/// (other clocks are deferred; the recorder writes 90 kHz).
pub fn check_clock(info: &InitInfo) -> Result<(), String> {
    match info.video_track().map(|t| t.timescale) {
        Some(90_000) => Ok(()),
        Some(ts) => Err(format!("the recording's video clock is {ts} Hz; only 90 kHz recordings are played back")),
        None => Err("no video track".into()),
    }
}

/// Opens `path` and reads its init segment.
pub fn open(path: &Path, init_len: u64) -> Result<(File, InitInfo), String> {
    let mut f = File::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let init = read_init(&mut f, init_len).map_err(|e| format!("{}: {e}", path.display()))?;
    Ok((f, init))
}

/// The video `traf` of the fragment at `frag` and the `moof`'s length (only the `moof` is read).
pub fn read_moof(f: &mut File, frag: &AbsFrag, init: &InitInfo) -> Result<(TrackFragment, u32), String> {
    let want = frag.len.min(HEAD_READ) as usize;
    let mut b = vec![0u8; want];
    f.seek(SeekFrom::Start(frag.offset)).and_then(|_| f.read_exact(&mut b)).map_err(|e| e.to_string())?;
    if b.len() < 8 || &b[4..8] != b"moof" {
        return Err("no moof at the indexed offset".into());
    }
    let size = u32::from_be_bytes([b[0], b[1], b[2], b[3]]);
    if u64::from(size) > frag.len || size < 8 {
        return Err("moof larger than its fragment".into());
    }
    if size as usize > b.len() {
        b.resize(size as usize, 0);
        f.seek(SeekFrom::Start(frag.offset + want as u64)).and_then(|_| f.read_exact(&mut b[want..])).map_err(|e| e.to_string())?;
    }
    let moof = rynas_mp4::reader::parse_moof(&b[..size as usize], frag.offset, init).map_err(|e| e.to_string())?;
    let vid = init.video_track().map(|t| t.id).ok_or("no video track")?;
    let traf = moof.trafs.into_iter().find(|t| t.track_id == vid && !t.samples.is_empty()).ok_or("no video samples")?;
    // the sizes are read from the file: a damaged one must not be allocated and read past its
    // fragment
    let end = frag.offset.saturating_add(frag.len);
    if traf.samples.iter().any(|s| s.offset < frag.offset || s.offset.saturating_add(u64::from(s.size)) > end) {
        return Err("samples outside their fragment".into());
    }
    Ok((traf, size))
}

/// The samples sent of a `traf`: all, or the first one with the whole duration.
pub fn chosen(traf: &TrackFragment, keyframes_only: bool) -> Vec<SampleRef> {
    if keyframes_only {
        let total: u64 = traf.samples.iter().map(|s| u64::from(s.duration)).sum();
        let mut s = traf.samples[0];
        s.duration = total.min(u64::from(u32::MAX)) as u32;
        s.composition_offset = 0;
        vec![s]
    } else {
        traf.samples.clone()
    }
}

/// The rebuilt `moof` + `mdat` header for `samples` and the file ranges of the payload
/// (contiguous samples merged), in order.
pub fn header(seq: u32, base_decode_time: u64, samples: &[SampleRef]) -> Result<(Vec<u8>, Ranges), String> {
    // fragment_header only looks at the samples' lengths: one zeroed buffer stands in
    let max = samples.iter().map(|s| s.size as usize).max().unwrap_or(0);
    let zeros = vec![0u8; max];
    let run = TrackRun {
        track_id: 1,
        base_decode_time,
        samples: samples
            .iter()
            .map(|s| Sample { data: &zeros[..s.size as usize], duration: s.duration, keyframe: s.keyframe, composition_offset: s.composition_offset })
            .collect(),
    };
    let h = fragment_header(seq, std::slice::from_ref(&run)).map_err(|e| e.to_string())?;
    let mut ranges: Vec<(u64, u64)> = Vec::with_capacity(1);
    for s in samples {
        match ranges.last_mut() {
            Some((o, l)) if *o + *l == s.offset => *l += u64::from(s.size),
            _ => ranges.push((s.offset, u64::from(s.size))),
        }
    }
    Ok((h.bytes, ranges))
}

/// Reads `ranges` of the file into `out`.
pub fn read_ranges(f: &mut File, ranges: &[(u64, u64)], out: &mut Vec<u8>) -> Result<(), String> {
    for &(o, l) in ranges {
        let at = out.len();
        out.resize(at + l as usize, 0);
        f.seek(SeekFrom::Start(o)).and_then(|_| f.read_exact(&mut out[at..])).map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// One rebuilt fragment in memory (the WebSocket, `keyframe`).
pub fn rebuild(f: &mut File, init: &InitInfo, frag: &AbsFrag, seq: u32, origin_90k: u64, keyframes_only: bool) -> Result<Vec<u8>, String> {
    let (traf, _) = read_moof(f, frag, init)?;
    let samples = chosen(&traf, keyframes_only);
    let (mut out, ranges) = header(seq, frag.start_90k.saturating_sub(origin_90k), &samples)?;
    read_ranges(f, &ranges, &mut out)?;
    Ok(out)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use rynas_mp4::audio::{AacConfig, AudioConfig};
    use rynas_mp4::h264::AvcConfig;
    use rynas_mp4::{Track, VideoConfig};

    /// A 64x64 H.264 baseline SPS and its PPS (as in `live`'s tests).
    pub(crate) fn avc() -> AvcConfig {
        let sps = vec![0x67, 0x42, 0xc0, 0x0a, 0xd9, 0x04, 0x26, 0xc0, 0x44, 0x00, 0x00, 0x03, 0x00, 0x04, 0x00, 0x00, 0x03, 0x00, 0xc8, 0x3c, 0x48, 0x99, 0x20];
        let pps = vec![0x68, 0xcb, 0x83, 0xcb, 0x20];
        AvcConfig::new(vec![sps], vec![pps]).unwrap()
    }

    /// A frame's sample: a 4-byte length prefix and a slice NAL tagged with its number.
    fn sample(n: u64, key: bool) -> Vec<u8> {
        let mut nal = vec![if key { 0x65 } else { 0x41 }, 0x88];
        nal.extend_from_slice(&n.to_be_bytes());
        nal.extend(std::iter::repeat_n(0xab, 40));
        let mut s = (nal.len() as u32).to_be_bytes().to_vec();
        s.extend(nal);
        s
    }

    /// Writes a recording: `gops` GOPs of `frames` frames at 25 fps from decode time `tfdt0`
    /// (one fragment per GOP, the first frame key); with `audio`, a second track (AAC) in
    /// every fragment, before the video. Returns the file's bytes.
    pub(crate) fn write_file(path: &Path, tfdt0: u64, gops: usize, frames: usize, audio: bool) -> Vec<u8> {
        let mut tracks = vec![];
        if audio {
            tracks.push(Track::audio(2, AudioConfig::Aac(AacConfig::from_asc(&[0x12, 0x10]).unwrap())));
        }
        tracks.push(Track::video(1, VideoConfig::H264(avc())));
        let mut out = rynas_mp4::init_segment(&tracks).unwrap();
        let aud = vec![0x21u8; 30];
        for g in 0..gops {
            let datas: Vec<Vec<u8>> = (0..frames).map(|i| sample((g * frames + i) as u64, i == 0)).collect();
            let mut runs = vec![];
            if audio {
                runs.push(TrackRun { track_id: 2, base_decode_time: 0, samples: vec![Sample { data: &aud, duration: 1024, keyframe: true, composition_offset: 0 }] });
            }
            runs.push(TrackRun {
                track_id: 1,
                base_decode_time: tfdt0 + (g * frames) as u64 * 3600,
                samples: datas.iter().enumerate().map(|(i, d)| Sample { data: d, duration: 3600, keyframe: i == 0, composition_offset: 0 }).collect(),
            });
            rynas_mp4::fragment::write_fragment(&mut out, g as u32 + 1, &runs).unwrap();
        }
        if let Some(d) = path.parent() {
            std::fs::create_dir_all(d).unwrap();
        }
        std::fs::write(path, &out).unwrap();
        out
    }

    #[test]
    fn another_video_clock_is_refused_not_played_wrong() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("a.mp4");
        let mut bytes = write_file(&p, 0, 1, 5, false);
        let idx = rynas_mp4::reader::scan(&mut std::io::Cursor::new(&bytes)).unwrap();
        assert!(open(&p, idx.init.len).is_ok());
        // the video track's `mdhd` (version 0) timescale set to 25 Hz
        let at = bytes.windows(4).position(|w| w == b"mdhd").unwrap();
        assert_eq!(bytes[at + 4], 0, "version 0");
        bytes[at + 16..at + 20].copy_from_slice(&25u32.to_be_bytes());
        std::fs::write(&p, &bytes).unwrap();
        let e = open(&p, idx.init.len).unwrap_err();
        assert!(e.contains("25 Hz"), "{e}");
    }

    #[test]
    fn fragments_are_rebuilt_with_video_only_and_read_back() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("a.mp4");
        let bytes = write_file(&p, 9_000_000, 3, 10, true);
        let idx = rynas_mp4::reader::scan(&mut std::io::Cursor::new(&bytes)).unwrap();
        let (mut f, init) = open(&p, idx.init.len).unwrap();
        let entry = super::super::footage::Entry { id: 1, codec: rynas_api_types::surveillance::VideoCodec::H264, record: avc().record(), width: 64, height: 64 };
        let (mut out, _) = entry.init().unwrap();
        let origin = 1_000_000_000;
        for (i, fr) in idx.fragments.iter().enumerate() {
            let a = AbsFrag { offset: fr.offset, len: fr.len, start_90k: origin + i as u64 * 36_000, duration: 36_000, key: true };
            out.extend(rebuild(&mut f, &init, &a, i as u32 + 1, origin, i == 2).unwrap());
        }
        // samples past the end of their fragment (a damaged file) are not read
        let fr = &idx.fragments[0];
        let cut = AbsFrag { offset: fr.offset, len: fr.len - 1, start_90k: origin, duration: 36_000, key: true };
        assert!(rebuild(&mut f, &init, &cut, 1, origin, false).unwrap_err().contains("outside"));
        let back = rynas_mp4::reader::scan(&mut std::io::Cursor::new(&out)).unwrap();
        assert_eq!(back.valid_len, out.len() as u64);
        assert_eq!(back.init.tracks.len(), 1);
        assert_eq!(back.fragments.len(), 3);
        for (i, fr) in back.fragments.iter().enumerate() {
            assert_eq!(fr.sequence, i as u32 + 1);
            assert_eq!(fr.tracks.len(), 1, "video only");
            let t = fr.tracks[0];
            assert_eq!((t.track_id, t.start, t.duration, t.keyframe), (1, i as u64 * 36_000, 36_000, true));
            assert_eq!(t.samples, if i == 2 { 1 } else { 10 }, "key frames only in the last");
        }
        // the samples' bytes are the stored ones
        let m = rynas_mp4::reader::read_fragment(&mut std::io::Cursor::new(&out), &back.fragments[1], &back.init).unwrap();
        let s = m.trafs[0].samples[3];
        let got = &out[s.offset as usize..][..s.size as usize];
        assert_eq!(got, &sample(13, false)[..]);
    }
}
