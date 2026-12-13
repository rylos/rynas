//! H.264: sequence parameter set parsing, the `avcC` record and the MSE codec string.

use crate::bits::{BitReader, rbsp};
use crate::error::{Result, invalid};

/// What the sample entry and the UI need from an H.264 SPS.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SpsInfo {
    /// `profile_idc` (66 Baseline, 77 Main, 100 High, ...).
    pub profile_idc: u8,
    /// The `constraint_set*` flags byte (`profile_compatibility` in `avcC`).
    pub constraint_flags: u8,
    /// `level_idc` (31 = level 3.1).
    pub level_idc: u8,
    /// 0 monochrome, 1 4:2:0, 2 4:2:2, 3 4:4:4.
    pub chroma_format_idc: u8,
    /// Luma bit depth (8 for nearly every camera).
    pub bit_depth_luma: u8,
    /// Chroma bit depth.
    pub bit_depth_chroma: u8,
    /// Displayed width in pixels (cropping applied).
    pub width: u32,
    /// Displayed height in pixels (cropping applied).
    pub height: u32,
}

/// Profiles whose SPS carries `chroma_format_idc` and bit depths.
fn has_chroma_info(profile_idc: u8) -> bool {
    matches!(
        profile_idc,
        100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135
    )
}

fn skip_scaling_list(r: &mut BitReader<'_>, size: usize) -> Result<()> {
    let (mut last, mut next) = (8i32, 8i32);
    for _ in 0..size {
        if next != 0 {
            let delta = r.read_se()?;
            next = (last + delta + 256) % 256;
        }
        last = if next == 0 { last } else { next };
    }
    Ok(())
}

/// Parses an SPS NAL unit (with its one-byte header).
pub fn parse_sps(nal: &[u8]) -> Result<SpsInfo> {
    if nal.first().map(|b| b & 0x1f) != Some(7) {
        return invalid("not an H.264 SPS");
    }
    let data = rbsp(&nal[1..]);
    let mut r = BitReader::new(&data);
    let profile_idc = r.read_bits(8)? as u8;
    let constraint_flags = r.read_bits(8)? as u8;
    let level_idc = r.read_bits(8)? as u8;
    let _sps_id = r.read_ue()?;
    let (mut chroma_format_idc, mut separate_planes, mut depth_l, mut depth_c) =
        (1u32, false, 8, 8);
    if has_chroma_info(profile_idc) {
        chroma_format_idc = r.read_ue()?;
        if chroma_format_idc > 3 {
            return invalid("bad chroma_format_idc");
        }
        if chroma_format_idc == 3 {
            separate_planes = r.read_bit()?;
        }
        depth_l = 8 + r.read_ue()?.min(8);
        depth_c = 8 + r.read_ue()?.min(8);
        let _qpprime_y_zero_transform_bypass = r.read_bit()?;
        if r.read_bit()? {
            let lists = if chroma_format_idc == 3 { 12 } else { 8 };
            for i in 0..lists {
                if r.read_bit()? {
                    skip_scaling_list(&mut r, if i < 6 { 16 } else { 64 })?;
                }
            }
        }
    }
    let _log2_max_frame_num = r.read_ue()?;
    match r.read_ue()? {
        0 => {
            let _log2_max_poc_lsb = r.read_ue()?;
        }
        1 => {
            let _delta_pic_order_always_zero = r.read_bit()?;
            let _offset_for_non_ref_pic = r.read_se()?;
            let _offset_for_top_to_bottom_field = r.read_se()?;
            let cycle = r.read_ue()?;
            if cycle > 255 {
                return invalid("bad num_ref_frames_in_pic_order_cnt_cycle");
            }
            for _ in 0..cycle {
                r.read_se()?;
            }
        }
        2 => {}
        _ => return invalid("bad pic_order_cnt_type"),
    }
    let _max_num_ref_frames = r.read_ue()?;
    let _gaps = r.read_bit()?;
    let width_mbs = u64::from(r.read_ue()?) + 1;
    let height_map_units = u64::from(r.read_ue()?) + 1;
    let frame_mbs_only = r.read_bit()?;
    if !frame_mbs_only {
        let _mb_adaptive_frame_field = r.read_bit()?;
    }
    let _direct_8x8_inference = r.read_bit()?;
    let (mut crop_l, mut crop_r, mut crop_t, mut crop_b) = (0u64, 0u64, 0u64, 0u64);
    if r.read_bit()? {
        crop_l = r.read_ue()?.into();
        crop_r = r.read_ue()?.into();
        crop_t = r.read_ue()?.into();
        crop_b = r.read_ue()?.into();
    }
    let field_factor = if frame_mbs_only { 1 } else { 2 };
    let chroma_array_type = if separate_planes {
        0
    } else {
        chroma_format_idc
    };
    let (crop_x, crop_y) = match chroma_array_type {
        0 => (1, field_factor),
        1 => (2, 2 * field_factor),
        2 => (2, field_factor),
        _ => (1, field_factor),
    };
    let width = (width_mbs * 16).checked_sub(crop_x * (crop_l + crop_r));
    let height = (height_map_units * 16 * field_factor).checked_sub(crop_y * (crop_t + crop_b));
    let (Some(width), Some(height)) = (width, height) else {
        return invalid("SPS cropping larger than the picture");
    };
    Ok(SpsInfo {
        profile_idc,
        constraint_flags,
        level_idc,
        chroma_format_idc: chroma_format_idc as u8,
        bit_depth_luma: depth_l as u8,
        bit_depth_chroma: depth_c as u8,
        width: u32::try_from(width).or_else(|_| invalid("picture too wide"))?,
        height: u32::try_from(height).or_else(|_| invalid("picture too tall"))?,
    })
}

/// The MSE/RFC 6381 codec string, e.g. `avc1.640028`.
pub fn codec_string(profile_idc: u8, constraint_flags: u8, level_idc: u8) -> String {
    format!("avc1.{profile_idc:02x}{constraint_flags:02x}{level_idc:02x}")
}

/// The decoder configuration of an H.264 track (the `avcC` box content).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AvcConfig {
    /// Sequence parameter sets (NAL units with header, no start code).
    pub sps: Vec<Vec<u8>>,
    /// Picture parameter sets.
    pub pps: Vec<Vec<u8>>,
    /// The first SPS, parsed.
    pub info: SpsInfo,
}

impl AvcConfig {
    /// Builds the configuration from parameter sets; the first SPS sets profile, level and size.
    pub fn new(sps: Vec<Vec<u8>>, pps: Vec<Vec<u8>>) -> Result<Self> {
        let Some(first) = sps.first() else {
            return invalid("H.264 track without SPS");
        };
        if pps.is_empty() {
            return invalid("H.264 track without PPS");
        }
        if sps.len() > 31 || pps.len() > 255 {
            return invalid("too many parameter sets");
        }
        if sps
            .iter()
            .chain(&pps)
            .any(|p| p.len() > usize::from(u16::MAX))
        {
            return invalid("parameter set too long");
        }
        let info = parse_sps(first)?;
        Ok(Self { sps, pps, info })
    }

    /// The `avcC` payload (AVCDecoderConfigurationRecord), 4-byte NAL lengths.
    pub fn record(&self) -> Vec<u8> {
        let mut out = vec![
            1,
            self.info.profile_idc,
            self.info.constraint_flags,
            self.info.level_idc,
        ];
        out.push(0xfc | 3);
        out.push(0xe0 | self.sps.len() as u8);
        for s in &self.sps {
            out.extend_from_slice(&(s.len() as u16).to_be_bytes());
            out.extend_from_slice(s);
        }
        out.push(self.pps.len() as u8);
        for p in &self.pps {
            out.extend_from_slice(&(p.len() as u16).to_be_bytes());
            out.extend_from_slice(p);
        }
        if has_chroma_info(self.info.profile_idc) {
            out.push(0xfc | self.info.chroma_format_idc);
            out.push(0xf8 | (self.info.bit_depth_luma - 8));
            out.push(0xf8 | (self.info.bit_depth_chroma - 8));
            out.push(0); // no SPS extensions
        }
        out
    }

    /// Reads an `avcC` payload back.
    pub fn from_record(rec: &[u8]) -> Result<Self> {
        let mut pos = 5usize;
        let take = |pos: &mut usize| -> Result<Vec<u8>> {
            let len = rec
                .get(*pos..*pos + 2)
                .ok_or_else(|| crate::Error::Invalid("short avcC".into()))?;
            let len = usize::from(u16::from_be_bytes([len[0], len[1]]));
            let nal = rec
                .get(*pos + 2..*pos + 2 + len)
                .ok_or_else(|| crate::Error::Invalid("short avcC".into()))?;
            *pos += 2 + len;
            Ok(nal.to_vec())
        };
        if rec.len() < 6 || rec[0] != 1 {
            return invalid("bad avcC");
        }
        let n_sps = rec[pos] & 0x1f;
        pos += 1;
        let sps = (0..n_sps)
            .map(|_| take(&mut pos))
            .collect::<Result<Vec<_>>>()?;
        let n_pps = *rec
            .get(pos)
            .ok_or_else(|| crate::Error::Invalid("short avcC".into()))?;
        pos += 1;
        let pps = (0..n_pps)
            .map(|_| take(&mut pos))
            .collect::<Result<Vec<_>>>()?;
        Self::new(sps, pps)
    }

    /// The MSE codec string of this track.
    pub fn codec_string(&self) -> String {
        codec_string(
            self.info.profile_idc,
            self.info.constraint_flags,
            self.info.level_idc,
        )
    }
}

#[cfg(test)]
pub(crate) mod tests_support {
    /// x264 High profile SPS for 166x94 (cropped from 176x96), level 1.0 (tests/fixtures).
    pub(crate) const SPS: &[u8] = &[
        0x67, 0x64, 0x00, 0x0a, 0xac, 0xb4, 0x16, 0x6f, 0x35, 0x60, 0x22, 0x00, 0x00, 0x03, 0x00,
        0x02, 0x00, 0x00, 0x03, 0x00, 0x28, 0x1e, 0x24, 0x4d, 0x40,
    ];
    /// Its PPS.
    pub(crate) const PPS: &[u8] = &[0x68, 0xef, 0x0f, 0xcb];
}

#[cfg(test)]
mod tests {
    use super::tests_support::{PPS, SPS as SPS_166X94};
    use super::*;

    // Baseline 1280x720 (80x45 macroblocks, no cropping), level 3.1, hand-made.
    const SPS_720P_BASELINE: &[u8] = &[0x67, 0x42, 0xc0, 0x1f, 0xda, 0x01, 0x40, 0x16, 0xe4];

    #[test]
    fn parses_high_profile_sps_with_cropping() {
        let i = parse_sps(SPS_166X94).unwrap();
        assert_eq!(
            (i.profile_idc, i.constraint_flags, i.level_idc),
            (100, 0, 10)
        );
        assert_eq!((i.width, i.height), (166, 94));
        assert_eq!(
            (i.chroma_format_idc, i.bit_depth_luma, i.bit_depth_chroma),
            (1, 8, 8)
        );
    }

    #[test]
    fn parses_baseline_sps() {
        let i = parse_sps(SPS_720P_BASELINE).unwrap();
        assert_eq!((i.profile_idc, i.level_idc), (66, 31));
        assert_eq!((i.width, i.height), (1280, 720));
        assert_eq!(
            codec_string(i.profile_idc, i.constraint_flags, i.level_idc),
            "avc1.42c01f"
        );
    }

    #[test]
    fn rejects_non_sps_and_truncated() {
        assert!(parse_sps(PPS).is_err());
        assert!(parse_sps(&SPS_166X94[..6]).is_err());
    }

    #[test]
    fn avcc_round_trip() {
        let c = AvcConfig::new(vec![SPS_166X94.to_vec()], vec![PPS.to_vec()]).unwrap();
        let rec = c.record();
        assert_eq!(&rec[..6], &[1, 0x64, 0x00, 0x0a, 0xff, 0xe1]);
        // High profile: chroma/bit-depth trailer
        assert_eq!(&rec[rec.len() - 4..], &[0xfd, 0xf8, 0xf8, 0]);
        assert_eq!(AvcConfig::from_record(&rec).unwrap(), c);
        assert_eq!(c.codec_string(), "avc1.64000a");
        assert!(AvcConfig::new(vec![], vec![PPS.to_vec()]).is_err());
        assert!(AvcConfig::new(vec![SPS_166X94.to_vec()], vec![]).is_err());
        assert!(AvcConfig::from_record(&rec[..10]).is_err());
    }
}
