//! The initialization segment: `ftyp` + `moov` (one `trak` per track, `mvex`/`trex`).

use crate::audio::AudioConfig;
use crate::boxes::BoxBuf;
use crate::error::{Result, invalid};
use crate::h264::AvcConfig;
use crate::h265::HevcConfig;

/// Timescale of every video track written here: RTP's 90 kHz clock.
pub const VIDEO_TIMESCALE: u32 = 90_000;

/// A video track's decoder configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VideoConfig {
    /// H.264 (`avc1` + `avcC`).
    H264(AvcConfig),
    /// H.265 (`hvc1` + `hvcC`; parameter sets only in the sample entry).
    H265(HevcConfig),
}

impl VideoConfig {
    /// Displayed width.
    pub fn width(&self) -> u32 {
        match self {
            VideoConfig::H264(c) => c.info.width,
            VideoConfig::H265(c) => c.info.width,
        }
    }

    /// Displayed height.
    pub fn height(&self) -> u32 {
        match self {
            VideoConfig::H264(c) => c.info.height,
            VideoConfig::H265(c) => c.info.height,
        }
    }

    /// The MSE codec string (`avc1.640028`, `hvc1.1.6.L120.B0`).
    pub fn codec_string(&self) -> String {
        match self {
            VideoConfig::H264(c) => c.codec_string(),
            VideoConfig::H265(c) => c.codec_string(),
        }
    }

    /// The codec, for NAL handling.
    pub fn codec(&self) -> crate::nal::VideoCodec {
        match self {
            VideoConfig::H264(_) => crate::nal::VideoCodec::H264,
            VideoConfig::H265(_) => crate::nal::VideoCodec::H265,
        }
    }
}

/// What a track carries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TrackKind {
    /// Video, timescale [`VIDEO_TIMESCALE`].
    Video(VideoConfig),
    /// Audio, timescale = sampling rate.
    Audio(AudioConfig),
}

/// One track of the init segment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Track {
    /// Track ID (non-zero, unique), repeated in every fragment's `tfhd`.
    pub id: u32,
    /// Content.
    pub kind: TrackKind,
}

impl Track {
    /// A video track.
    pub fn video(id: u32, config: VideoConfig) -> Self {
        Self {
            id,
            kind: TrackKind::Video(config),
        }
    }

    /// An audio track.
    pub fn audio(id: u32, config: AudioConfig) -> Self {
        Self {
            id,
            kind: TrackKind::Audio(config),
        }
    }

    /// Units per second of this track's decode times and durations.
    pub fn timescale(&self) -> u32 {
        match &self.kind {
            TrackKind::Video(_) => VIDEO_TIMESCALE,
            TrackKind::Audio(a) => a.sample_rate(),
        }
    }

    /// The MSE codec string.
    pub fn codec_string(&self) -> String {
        match &self.kind {
            TrackKind::Video(v) => v.codec_string(),
            TrackKind::Audio(a) => a.codec_string(),
        }
    }
}

/// The MIME type for `MediaSource.isTypeSupported`/`addSourceBuffer`, e.g.
/// `video/mp4; codecs="avc1.640028, mp4a.40.2"`.
pub fn mime_type(tracks: &[Track]) -> String {
    let codecs: Vec<String> = tracks.iter().map(Track::codec_string).collect();
    let major = if tracks.iter().any(|t| matches!(t.kind, TrackKind::Video(_))) {
        "video"
    } else {
        "audio"
    };
    format!("{major}/mp4; codecs=\"{}\"", codecs.join(", "))
}

const MATRIX: [u32; 9] = [0x0001_0000, 0, 0, 0, 0x0001_0000, 0, 0, 0, 0x4000_0000];

pub(crate) fn write_ftyp(b: &mut BoxBuf) {
    let p = b.start(b"ftyp");
    b.bytes(b"isom");
    b.u32(0x200);
    for brand in [b"isom", b"iso6", b"iso2", b"mp41"] {
        b.bytes(brand);
    }
    b.end(p);
}

pub(crate) fn write_mvhd(b: &mut BoxBuf, next_track_id: u32) {
    let p = b.start_full(b"mvhd", 0, 0);
    b.u32(0); // creation time
    b.u32(0); // modification time
    b.u32(1000); // timescale
    b.u32(0); // duration: fragmented
    b.u32(0x0001_0000); // rate 1.0
    b.u16(0x0100); // volume 1.0
    b.zeros(10);
    for m in MATRIX {
        b.u32(m);
    }
    b.zeros(24); // pre_defined
    b.u32(next_track_id);
    b.end(p);
}

pub(crate) fn write_tkhd(b: &mut BoxBuf, t: &Track) {
    let p = b.start_full(b"tkhd", 0, 0x3); // enabled, in movie
    b.u32(0);
    b.u32(0);
    b.u32(t.id);
    b.u32(0); // reserved
    b.u32(0); // duration
    b.zeros(8);
    b.u16(0); // layer
    b.u16(0); // alternate group
    b.u16(if matches!(t.kind, TrackKind::Audio(_)) {
        0x0100
    } else {
        0
    });
    b.u16(0);
    for m in MATRIX {
        b.u32(m);
    }
    let (w, h) = match &t.kind {
        TrackKind::Video(v) => (v.width(), v.height()),
        TrackKind::Audio(_) => (0, 0),
    };
    b.u32(w << 16);
    b.u32(h << 16);
    b.end(p);
}

pub(crate) fn write_mdhd(b: &mut BoxBuf, timescale: u32) {
    let p = b.start_full(b"mdhd", 0, 0);
    b.u32(0);
    b.u32(0);
    b.u32(timescale);
    b.u32(0);
    b.u16(0x55c4); // language "und"
    b.u16(0);
    b.end(p);
}

pub(crate) fn write_hdlr(b: &mut BoxBuf, handler: &[u8; 4], name: &str) {
    let p = b.start_full(b"hdlr", 0, 0);
    b.u32(0);
    b.bytes(handler);
    b.zeros(12);
    b.bytes(name.as_bytes());
    b.u8(0);
    b.end(p);
}

fn write_dinf(b: &mut BoxBuf) {
    let dinf = b.start(b"dinf");
    let dref = b.start_full(b"dref", 0, 0);
    b.u32(1);
    let url = b.start_full(b"url ", 0, 1); // media in the same file
    b.end(url);
    b.end(dref);
    b.end(dinf);
}

pub(crate) fn write_video_sample_entry(b: &mut BoxBuf, v: &VideoConfig) {
    let (typ, cfg_typ, record) = match v {
        VideoConfig::H264(c) => (b"avc1", b"avcC", c.record()),
        VideoConfig::H265(c) => (b"hvc1", b"hvcC", c.record()),
    };
    let p = b.start(typ);
    b.zeros(6);
    b.u16(1); // data reference index
    b.zeros(16); // pre_defined, reserved
    b.u16(v.width().min(u32::from(u16::MAX)) as u16);
    b.u16(v.height().min(u32::from(u16::MAX)) as u16);
    b.u32(0x0048_0000); // 72 dpi
    b.u32(0x0048_0000);
    b.u32(0);
    b.u16(1); // frame count
    b.zeros(32); // compressor name
    b.u16(0x0018); // depth
    b.u16(0xffff); // pre_defined -1
    let c = b.start(cfg_typ);
    b.bytes(&record);
    b.end(c);
    b.end(p);
}

/// Appends an MPEG-4 descriptor (tag + expandable length).
fn descriptor(out: &mut Vec<u8>, tag: u8, body: &[u8]) {
    out.push(tag);
    let len = body.len();
    let mut groups = vec![(len & 0x7f) as u8];
    let mut rest = len >> 7;
    while rest > 0 {
        groups.push(0x80 | (rest & 0x7f) as u8);
        rest >>= 7;
    }
    out.extend(groups.iter().rev());
    out.extend_from_slice(body);
}

pub(crate) fn esds_body(asc: &[u8]) -> Vec<u8> {
    let mut dsi = Vec::new();
    descriptor(&mut dsi, 0x05, asc);
    let mut dcd_body = vec![0x40, 0x15, 0, 0, 0]; // AAC, audio stream, buffer size 0
    dcd_body.extend_from_slice(&0u32.to_be_bytes()); // max bitrate unknown
    dcd_body.extend_from_slice(&0u32.to_be_bytes()); // avg bitrate unknown
    dcd_body.extend_from_slice(&dsi);
    let mut es_body = vec![0, 0, 0]; // ES_ID 0, no flags
    descriptor(&mut es_body, 0x04, &dcd_body);
    descriptor(&mut es_body, 0x06, &[0x02]);
    let mut out = Vec::new();
    descriptor(&mut out, 0x03, &es_body);
    out
}

pub(crate) fn write_audio_sample_entry(b: &mut BoxBuf, a: &AudioConfig) {
    let typ = match a {
        AudioConfig::Aac(_) => *b"mp4a",
        AudioConfig::G711 { law, .. } => law.fourcc(),
    };
    let p = b.start(&typ);
    b.zeros(6);
    b.u16(1);
    b.zeros(8); // version 0, reserved
    b.u16(u16::from(a.channels()));
    b.u16(16); // sample size (as ISO requires; G.711 decoders use the fourcc)
    b.u16(0);
    b.u16(0);
    b.u32(a.sample_rate().min(0xffff) << 16);
    if let AudioConfig::Aac(c) = a {
        let e = b.start_full(b"esds", 0, 0);
        b.bytes(&esds_body(&c.asc));
        b.end(e);
    }
    b.end(p);
}

fn write_empty_tables(b: &mut BoxBuf) {
    for typ in [b"stts", b"stsc", b"stco"] {
        let p = b.start_full(typ, 0, 0);
        b.u32(0);
        b.end(p);
    }
    let p = b.start_full(b"stsz", 0, 0);
    b.u32(0);
    b.u32(0);
    b.end(p);
}

pub(crate) fn write_trak(b: &mut BoxBuf, t: &Track) {
    let trak = b.start(b"trak");
    write_tkhd(b, t);
    let mdia = b.start(b"mdia");
    write_mdhd(b, t.timescale());
    match &t.kind {
        TrackKind::Video(_) => write_hdlr(b, b"vide", "rynas video"),
        TrackKind::Audio(_) => write_hdlr(b, b"soun", "rynas audio"),
    }
    let minf = b.start(b"minf");
    match &t.kind {
        TrackKind::Video(_) => {
            let p = b.start_full(b"vmhd", 0, 1);
            b.zeros(8);
            b.end(p);
        }
        TrackKind::Audio(_) => {
            let p = b.start_full(b"smhd", 0, 0);
            b.zeros(4);
            b.end(p);
        }
    }
    write_dinf(b);
    let stbl = b.start(b"stbl");
    let stsd = b.start_full(b"stsd", 0, 0);
    b.u32(1);
    match &t.kind {
        TrackKind::Video(v) => write_video_sample_entry(b, v),
        TrackKind::Audio(a) => write_audio_sample_entry(b, a),
    }
    b.end(stsd);
    write_empty_tables(b);
    b.end(stbl);
    b.end(minf);
    b.end(mdia);
    b.end(trak);
}

pub(crate) fn write_trex(b: &mut BoxBuf, track_id: u32) {
    let p = b.start_full(b"trex", 0, 0);
    b.u32(track_id);
    b.u32(1); // sample description index
    b.u32(0); // default duration
    b.u32(0); // default size
    b.u32(0); // default flags
    b.end(p);
}

/// Builds the init segment (`ftyp` + `moov`) for `tracks`. It is the head of every recording
/// file and the first message of an MSE/HLS stream.
pub fn init_segment(tracks: &[Track]) -> Result<Vec<u8>> {
    if tracks.is_empty() {
        return invalid("no tracks");
    }
    for (i, t) in tracks.iter().enumerate() {
        if t.id == 0 || tracks[..i].iter().any(|o| o.id == t.id) {
            return invalid("track IDs must be non-zero and unique");
        }
        if t.timescale() == 0 {
            return invalid("track timescale 0");
        }
    }
    let mut b = BoxBuf::new();
    write_ftyp(&mut b);
    let moov = b.start(b"moov");
    let next_id = tracks
        .iter()
        .map(|t| t.id)
        .max()
        .unwrap_or(0)
        .saturating_add(1);
    write_mvhd(&mut b, next_id);
    for t in tracks {
        write_trak(&mut b, t);
    }
    let mvex = b.start(b"mvex");
    for t in tracks {
        write_trex(&mut b, t.id);
    }
    b.end(mvex);
    b.end(moov);
    Ok(b.buf)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::{AacConfig, G711Law};
    use crate::boxes::{Fields, find_box, iter_boxes};

    fn avc() -> VideoConfig {
        VideoConfig::H264(
            AvcConfig::new(
                vec![crate::h264::tests_support::SPS.to_vec()],
                vec![crate::h264::tests_support::PPS.to_vec()],
            )
            .unwrap(),
        )
    }

    fn body<'a>(data: &'a [u8], path: &[&[u8; 4]]) -> &'a [u8] {
        let mut cur = data;
        for t in path {
            cur = find_box(cur, t)
                .unwrap()
                .unwrap_or_else(|| panic!("no {}", String::from_utf8_lossy(*t)));
        }
        cur
    }

    #[test]
    fn ftyp_box() {
        let mut b = BoxBuf::new();
        write_ftyp(&mut b);
        assert_eq!(b.len(), 8 + 8 + 16);
        assert_eq!(&b.buf[4..12], b"ftypisom");
    }

    #[test]
    fn mvhd_tkhd_mdhd_hdlr_boxes() {
        let mut b = BoxBuf::new();
        write_mvhd(&mut b, 3);
        assert_eq!(b.len(), 108);
        assert_eq!(&b.buf[b.len() - 4..], &[0, 0, 0, 3]);
        let mut b = BoxBuf::new();
        write_tkhd(&mut b, &Track::video(7, avc()));
        assert_eq!(b.len(), 92);
        assert_eq!(&b.buf[20..24], &[0, 0, 0, 7]);
        assert_eq!(&b.buf[84..92], &[0, 166, 0, 0, 0, 94, 0, 0]);
        let mut b = BoxBuf::new();
        write_mdhd(&mut b, 8000);
        assert_eq!(b.len(), 32);
        assert_eq!(&b.buf[20..24], &8000u32.to_be_bytes());
        let mut b = BoxBuf::new();
        write_hdlr(&mut b, b"soun", "x");
        assert_eq!(b.len(), 8 + 4 + 20 + 2);
        assert_eq!(&b.buf[16..20], b"soun");
    }

    #[test]
    fn avc1_sample_entry() {
        let mut b = BoxBuf::new();
        write_video_sample_entry(&mut b, &avc());
        assert_eq!(&b.buf[4..8], b"avc1");
        assert_eq!(&b.buf[32..36], &[0, 166, 0, 94]);
        let (_, entry) = iter_boxes(&b.buf).next().unwrap().unwrap();
        let avcc = find_box(&entry[78..], b"avcC").unwrap().unwrap();
        assert_eq!(&avcc[..4], &[1, 0x64, 0, 0x0a]);
    }

    #[test]
    fn esds_descriptors() {
        let body = esds_body(&[0x15, 0x88]);
        assert_eq!(body[0], 0x03);
        assert_eq!(usize::from(body[1]), body.len() - 2);
        let dsi = body.windows(4).position(|w| w == [0x05, 2, 0x15, 0x88]);
        assert!(dsi.is_some());
        assert_eq!(&body[body.len() - 3..], &[0x06, 1, 2]);
        let mut long = Vec::new();
        descriptor(&mut long, 5, &[0u8; 200]);
        assert_eq!(&long[..3], &[5, 0x81, 0x48]);
    }

    #[test]
    fn audio_sample_entries() {
        let mut b = BoxBuf::new();
        let aac = AudioConfig::Aac(AacConfig::from_asc(&[0x15, 0x88]).unwrap());
        write_audio_sample_entry(&mut b, &aac);
        assert_eq!(&b.buf[4..8], b"mp4a");
        assert_eq!(&b.buf[24..26], &[0, 1]);
        assert_eq!(&b.buf[32..36], &[0x1f, 0x40, 0, 0]);
        assert_eq!(&b.buf[40..44], b"esds");
        let mut b = BoxBuf::new();
        write_audio_sample_entry(
            &mut b,
            &AudioConfig::G711 {
                law: G711Law::MuLaw,
                sample_rate: 8000,
                channels: 1,
            },
        );
        assert_eq!(b.len(), 36);
        assert_eq!(&b.buf[4..8], b"ulaw");
    }

    #[test]
    fn trex_box() {
        let mut b = BoxBuf::new();
        write_trex(&mut b, 2);
        assert_eq!(b.len(), 32);
        assert_eq!(&b.buf[12..20], &[0, 0, 0, 2, 0, 0, 0, 1]);
    }

    #[test]
    fn init_segment_structure() {
        let aac = AudioConfig::Aac(AacConfig::from_asc(&[0x15, 0x88]).unwrap());
        let tracks = [Track::video(1, avc()), Track::audio(2, aac)];
        let init = init_segment(&tracks).unwrap();
        let types: Vec<[u8; 4]> = iter_boxes(&init).map(|b| b.unwrap().0).collect();
        assert_eq!(types, vec![*b"ftyp", *b"moov"]);
        let moov = body(&init, &[b"moov"]);
        let traks = iter_boxes(moov)
            .filter(|b| &b.as_ref().unwrap().0 == b"trak")
            .count();
        assert_eq!(traks, 2);
        let mvex = body(moov, &[b"mvex"]);
        assert_eq!(iter_boxes(mvex).count(), 2);
        let stsd = body(moov, &[b"trak", b"mdia", b"minf", b"stbl", b"stsd"]);
        let mut f = Fields::new(stsd);
        f.full().unwrap();
        assert_eq!(f.u32().unwrap(), 1);
        assert_eq!(&f.rest()[4..8], b"avc1");
        assert_eq!(
            mime_type(&tracks),
            "video/mp4; codecs=\"avc1.64000a, mp4a.40.2\""
        );
        assert!(init_segment(&[]).is_err());
        assert!(init_segment(&[Track::video(1, avc()), Track::video(1, avc())]).is_err());
    }
}
