//! NAL units: Annex B (start codes) and length-prefixed (AVCC/HVCC) framing, and the split of
//! an Annex B stream into access units.
//!
//! MP4 samples carry NAL units each preceded by a 4-byte big-endian length (the writer always
//! declares `lengthSizeMinusOne = 3`). RTSP clients such as retina already hand out frames in
//! that form, so they go into the file without a copy; Annex B input (ffmpeg, raw dumps) is
//! converted once with [`annexb_to_sample`].

use crate::error::{Result, invalid};

/// The video codecs this crate writes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum VideoCodec {
    /// H.264 / AVC, sample entry `avc1`.
    H264,
    /// H.265 / HEVC, sample entry `hvc1`.
    H265,
}

impl VideoCodec {
    /// The NAL unit type of `nal` (header included).
    pub fn nal_type(self, nal: &[u8]) -> Option<u8> {
        let first = *nal.first()?;
        Some(match self {
            VideoCodec::H264 => first & 0x1f,
            VideoCodec::H265 => (first >> 1) & 0x3f,
        })
    }

    /// Video coding layer (slice data).
    pub fn is_vcl(self, nal: &[u8]) -> bool {
        match (self, self.nal_type(nal)) {
            (VideoCodec::H264, Some(t)) => (1..=5).contains(&t),
            (VideoCodec::H265, Some(t)) => t <= 31,
            _ => false,
        }
    }

    /// VPS, SPS or PPS: carried in `avcC`/`hvcC`, not in the samples.
    pub fn is_parameter_set(self, nal: &[u8]) -> bool {
        match (self, self.nal_type(nal)) {
            (VideoCodec::H264, Some(t)) => t == 7 || t == 8,
            (VideoCodec::H265, Some(t)) => (32..=34).contains(&t),
            _ => false,
        }
    }

    /// Access unit delimiter: useless inside MP4 samples.
    pub fn is_aud(self, nal: &[u8]) -> bool {
        match (self, self.nal_type(nal)) {
            (VideoCodec::H264, Some(t)) => t == 9,
            (VideoCodec::H265, Some(t)) => t == 35,
            _ => false,
        }
    }

    /// A slice of an IDR (H.264) or IRAP (H.265, types 16..=23) picture: a random access point.
    pub fn is_keyframe_nal(self, nal: &[u8]) -> bool {
        match (self, self.nal_type(nal)) {
            (VideoCodec::H264, Some(t)) => t == 5,
            (VideoCodec::H265, Some(t)) => (16..=23).contains(&t),
            _ => false,
        }
    }

    /// The first slice of a picture (`first_mb_in_slice == 0` /
    /// `first_slice_segment_in_pic_flag`).
    fn is_first_slice(self, nal: &[u8]) -> bool {
        let header = match self {
            VideoCodec::H264 => 1,
            VideoCodec::H265 => 2,
        };
        // both are the first bit after the header: ue(v) == 0 is the single bit `1`
        nal.get(header).is_some_and(|b| b & 0x80 != 0)
    }

    /// A non-VCL NAL unit that, after a picture, opens the next access unit.
    fn starts_access_unit(self, nal: &[u8]) -> bool {
        match (self, self.nal_type(nal)) {
            (VideoCodec::H264, Some(t)) => (6..=9).contains(&t) || (14..=18).contains(&t),
            (VideoCodec::H265, Some(t)) => {
                (32..=35).contains(&t)
                    || t == 39
                    || (41..=44).contains(&t)
                    || (48..=55).contains(&t)
            }
            _ => false,
        }
    }
}

/// Iterator over the NAL units of an Annex B buffer (see [`annexb_nalus`]).
#[derive(Debug, Clone)]
pub struct AnnexBNalus<'a> {
    data: &'a [u8],
    pos: usize,
}

fn find_start_code(data: &[u8], from: usize) -> Option<usize> {
    let mut i = from;
    while i + 3 <= data.len() {
        if data[i + 2] > 1 {
            i += 3;
        } else if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            return Some(i);
        } else {
            i += 1;
        }
    }
    None
}

fn trim_trailing_zeros(mut s: &[u8]) -> &[u8] {
    while let [rest @ .., 0] = s {
        s = rest;
    }
    s
}

impl<'a> Iterator for AnnexBNalus<'a> {
    type Item = &'a [u8];

    fn next(&mut self) -> Option<&'a [u8]> {
        while self.pos < self.data.len() {
            let (nal, next) = match find_start_code(self.data, self.pos) {
                Some(s) => (&self.data[self.pos..s], s + 3),
                None => (&self.data[self.pos..], self.data.len()),
            };
            self.pos = next;
            let nal = trim_trailing_zeros(nal);
            if !nal.is_empty() {
                return Some(nal);
            }
        }
        None
    }
}

/// The NAL units of an Annex B buffer (3- or 4-byte start codes), without start codes and
/// trailing zero bytes. Bytes before the first start code are ignored.
pub fn annexb_nalus(data: &[u8]) -> AnnexBNalus<'_> {
    let pos = find_start_code(data, 0).map_or(data.len(), |s| s + 3);
    AnnexBNalus { data, pos }
}

/// Iterator over the NAL units of a length-prefixed buffer (see [`length_prefixed_nalus`]).
#[derive(Debug, Clone)]
pub struct LengthPrefixedNalus<'a> {
    data: &'a [u8],
    length_size: usize,
}

impl<'a> Iterator for LengthPrefixedNalus<'a> {
    type Item = Result<&'a [u8]>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.data.is_empty() {
            return None;
        }
        if self.data.len() < self.length_size {
            self.data = &[];
            return Some(invalid("truncated NAL length"));
        }
        let (len, rest) = self.data.split_at(self.length_size);
        let len = len.iter().fold(0usize, |a, &b| (a << 8) | usize::from(b));
        if rest.len() < len {
            self.data = &[];
            return Some(invalid("NAL unit longer than its sample"));
        }
        let (nal, rest) = rest.split_at(len);
        self.data = rest;
        Some(Ok(nal))
    }
}

/// The NAL units of a sample whose units are preceded by a big-endian length of
/// `length_size` bytes (1, 2 or 4; MP4 files written here use 4).
pub fn length_prefixed_nalus(data: &[u8], length_size: usize) -> LengthPrefixedNalus<'_> {
    LengthPrefixedNalus {
        data,
        length_size: length_size.clamp(1, 4),
    }
}

/// Converts an Annex B access unit to an MP4 sample (4-byte lengths), keeping only the NAL
/// units for which `keep` is true.
pub fn annexb_to_length_prefixed(data: &[u8], mut keep: impl FnMut(&[u8]) -> bool) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len() + 16);
    for nal in annexb_nalus(data).filter(|n| keep(n)) {
        out.extend_from_slice(&(nal.len() as u32).to_be_bytes());
        out.extend_from_slice(nal);
    }
    out
}

/// Converts an Annex B access unit to an MP4 sample for `avc1`/`hvc1`: parameter sets and
/// access unit delimiters are left out (they live in the sample entry).
pub fn annexb_to_sample(codec: VideoCodec, data: &[u8]) -> Vec<u8> {
    annexb_to_length_prefixed(data, |n| !codec.is_parameter_set(n) && !codec.is_aud(n))
}

/// The parameter sets found in a group of NAL units, in order of appearance, duplicates removed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ParameterSets {
    /// H.265 video parameter sets (empty for H.264).
    pub vps: Vec<Vec<u8>>,
    /// Sequence parameter sets.
    pub sps: Vec<Vec<u8>>,
    /// Picture parameter sets.
    pub pps: Vec<Vec<u8>>,
}

impl ParameterSets {
    /// Collects the parameter sets of `nalus`.
    pub fn collect<'a>(codec: VideoCodec, nalus: impl IntoIterator<Item = &'a [u8]>) -> Self {
        let mut ps = ParameterSets::default();
        for nal in nalus {
            let list = match (codec, codec.nal_type(nal)) {
                (VideoCodec::H264, Some(7)) | (VideoCodec::H265, Some(33)) => &mut ps.sps,
                (VideoCodec::H264, Some(8)) | (VideoCodec::H265, Some(34)) => &mut ps.pps,
                (VideoCodec::H265, Some(32)) => &mut ps.vps,
                _ => continue,
            };
            if !list.iter().any(|x| x == nal) {
                list.push(nal.to_vec());
            }
        }
        ps
    }
}

/// One access unit (picture) of an Annex B stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccessUnit<'a> {
    /// The NAL units of the access unit, without start codes.
    pub nalus: Vec<&'a [u8]>,
    /// The access unit holds an IDR/IRAP slice.
    pub keyframe: bool,
}

/// Splits an Annex B elementary stream into access units: a new unit begins at the first
/// non-VCL NAL unit (AUD, parameter set, SEI) after a picture, or at a slice that starts a new
/// picture. Units without any slice (a trailing SEI) are dropped.
pub fn annexb_access_units(codec: VideoCodec, data: &[u8]) -> Vec<AccessUnit<'_>> {
    let mut out = Vec::new();
    let mut cur: Vec<&[u8]> = Vec::new();
    let mut has_vcl = false;
    for nal in annexb_nalus(data) {
        let vcl = codec.is_vcl(nal);
        let boundary = has_vcl
            && ((vcl && codec.is_first_slice(nal)) || (!vcl && codec.starts_access_unit(nal)));
        if boundary {
            let keyframe = cur.iter().any(|n| codec.is_keyframe_nal(n));
            out.push(AccessUnit {
                nalus: std::mem::take(&mut cur),
                keyframe,
            });
            has_vcl = false;
        }
        has_vcl |= vcl;
        cur.push(nal);
    }
    if has_vcl {
        let keyframe = cur.iter().any(|n| codec.is_keyframe_nal(n));
        out.push(AccessUnit {
            nalus: cur,
            keyframe,
        });
    }
    out
}

impl AccessUnit<'_> {
    /// The MP4 sample of this access unit: 4-byte lengths, without parameter sets and AUDs.
    pub fn to_sample(&self, codec: VideoCodec) -> Vec<u8> {
        let mut out = Vec::new();
        for nal in self
            .nalus
            .iter()
            .filter(|n| !codec.is_parameter_set(n) && !codec.is_aud(n))
        {
            out.extend_from_slice(&(nal.len() as u32).to_be_bytes());
            out.extend_from_slice(nal);
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_annexb_with_both_start_codes() {
        let data = [
            0, 0, 0, 1, 0x67, 1, 2, 0, 0, 1, 0x68, 3, 0, 0, 0, 0, 1, 0x65, 4, 0, 0,
        ];
        let nalus: Vec<_> = annexb_nalus(&data).collect();
        assert_eq!(
            nalus,
            vec![&[0x67, 1, 2][..], &[0x68, 3][..], &[0x65, 4][..]]
        );
        assert_eq!(annexb_nalus(&[1, 2, 3]).count(), 0);
        assert_eq!(annexb_nalus(&[0, 0, 1]).count(), 0);
    }

    #[test]
    fn converts_to_length_prefixed_and_back() {
        let data = [
            0, 0, 0, 1, 0x09, 0xf0, 0, 0, 1, 0x67, 1, 0, 0, 1, 0x65, 4, 5,
        ];
        let sample = annexb_to_sample(VideoCodec::H264, &data);
        assert_eq!(sample, vec![0, 0, 0, 3, 0x65, 4, 5]);
        let all = annexb_to_length_prefixed(&data, |_| true);
        let back: Vec<_> = length_prefixed_nalus(&all, 4).map(|r| r.unwrap()).collect();
        assert_eq!(
            back,
            vec![&[0x09, 0xf0][..], &[0x67, 1][..], &[0x65, 4, 5][..]]
        );
        assert!(
            length_prefixed_nalus(&[0, 0, 0, 9, 1], 4)
                .next()
                .unwrap()
                .is_err()
        );
        assert!(length_prefixed_nalus(&[0, 0], 4).next().unwrap().is_err());
    }

    #[test]
    fn classifies_nal_types() {
        let h264 = VideoCodec::H264;
        assert!(h264.is_parameter_set(&[0x67]) && h264.is_parameter_set(&[0x68]));
        assert!(h264.is_keyframe_nal(&[0x65]) && !h264.is_keyframe_nal(&[0x41]));
        assert!(h264.is_vcl(&[0x41]) && !h264.is_vcl(&[0x06]));
        let h265 = VideoCodec::H265;
        // VPS 32, SPS 33, PPS 34, IDR_W_RADL 19, TRAIL_R 1, AUD 35
        assert!(h265.is_parameter_set(&[0x40, 1]) && h265.is_parameter_set(&[0x42, 1]));
        assert!(h265.is_parameter_set(&[0x44, 1]));
        assert!(h265.is_keyframe_nal(&[0x26, 1]) && !h265.is_keyframe_nal(&[0x02, 1]));
        assert!(h265.is_aud(&[0x46, 1]));
    }

    #[test]
    fn groups_access_units() {
        // SPS PPS IDR(first) IDR(second slice) | P(first) | SEI P(first)
        let mut data = Vec::new();
        for nal in [
            &[0x67, 1][..],
            &[0x68, 2],
            &[0x65, 0x88],
            &[0x65, 0x40],
            &[0x41, 0x9a],
            &[0x06, 5],
            &[0x41, 0x9b],
        ] {
            data.extend_from_slice(&[0, 0, 0, 1]);
            data.extend_from_slice(nal);
        }
        let aus = annexb_access_units(VideoCodec::H264, &data);
        assert_eq!(aus.len(), 3);
        assert_eq!(aus[0].nalus.len(), 4);
        assert!(aus[0].keyframe && !aus[1].keyframe && !aus[2].keyframe);
        assert_eq!(aus[2].nalus.len(), 2);
        assert_eq!(
            aus[0].to_sample(VideoCodec::H264),
            vec![0, 0, 0, 2, 0x65, 0x88, 0, 0, 0, 2, 0x65, 0x40]
        );
        let ps = ParameterSets::collect(VideoCodec::H264, aus[0].nalus.iter().copied());
        assert_eq!(ps.sps, vec![vec![0x67, 1]]);
        assert_eq!(ps.pps, vec![vec![0x68, 2]]);
        assert!(ps.vps.is_empty());
    }
}
