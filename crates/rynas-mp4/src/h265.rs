//! H.265: sequence parameter set parsing, the `hvcC` record and the MSE codec string.

use crate::bits::{BitReader, rbsp};
use crate::error::{Error, Result, invalid};

/// The general `profile_tier_level` of an SPS (also stored in `hvcC`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProfileTierLevel {
    /// `general_profile_space` (0 for every real stream).
    pub profile_space: u8,
    /// High tier.
    pub tier_flag: bool,
    /// `general_profile_idc` (1 Main, 2 Main 10, ...).
    pub profile_idc: u8,
    /// `general_profile_compatibility_flags` (bit 31 = flag 0).
    pub compatibility_flags: u32,
    /// The 48 bits of constraint flags (progressive, interlaced, ...), right-aligned.
    pub constraint_flags: u64,
    /// `general_level_idc` (level × 30: 120 = level 4).
    pub level_idc: u8,
}

/// What the sample entry and the UI need from an H.265 SPS.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SpsInfo {
    /// Profile, tier and level.
    pub ptl: ProfileTierLevel,
    /// `sps_max_sub_layers_minus1 + 1`.
    pub max_sub_layers: u8,
    /// `sps_temporal_id_nesting_flag`.
    pub temporal_id_nesting: bool,
    /// 0 monochrome, 1 4:2:0, 2 4:2:2, 3 4:4:4.
    pub chroma_format_idc: u8,
    /// Luma bit depth.
    pub bit_depth_luma: u8,
    /// Chroma bit depth.
    pub bit_depth_chroma: u8,
    /// Displayed width (conformance window applied).
    pub width: u32,
    /// Displayed height (conformance window applied).
    pub height: u32,
}

fn parse_ptl(r: &mut BitReader<'_>, max_sub_layers_minus1: u8) -> Result<ProfileTierLevel> {
    let profile_space = r.read_bits(2)? as u8;
    let tier_flag = r.read_bit()?;
    let profile_idc = r.read_bits(5)? as u8;
    let compatibility_flags = r.read_bits(32)? as u32;
    let constraint_flags = r.read_bits(48)?;
    let level_idc = r.read_bits(8)? as u8;
    let mut present = [(false, false); 8];
    for p in present.iter_mut().take(usize::from(max_sub_layers_minus1)) {
        *p = (r.read_bit()?, r.read_bit()?);
    }
    if max_sub_layers_minus1 > 0 {
        r.skip_bits(2 * (8 - usize::from(max_sub_layers_minus1)))?;
    }
    for &(profile, level) in present.iter().take(usize::from(max_sub_layers_minus1)) {
        if profile {
            r.skip_bits(88)?;
        }
        if level {
            r.skip_bits(8)?;
        }
    }
    Ok(ProfileTierLevel {
        profile_space,
        tier_flag,
        profile_idc,
        compatibility_flags,
        constraint_flags,
        level_idc,
    })
}

/// Parses an SPS NAL unit (with its two-byte header).
pub fn parse_sps(nal: &[u8]) -> Result<SpsInfo> {
    if nal.len() < 3 || (nal[0] >> 1) & 0x3f != 33 {
        return invalid("not an H.265 SPS");
    }
    let data = rbsp(&nal[2..]);
    let mut r = BitReader::new(&data);
    let _vps_id = r.read_bits(4)?;
    let max_sub_layers_minus1 = r.read_bits(3)? as u8;
    if max_sub_layers_minus1 > 6 {
        return invalid("bad sps_max_sub_layers_minus1");
    }
    let temporal_id_nesting = r.read_bit()?;
    let ptl = parse_ptl(&mut r, max_sub_layers_minus1)?;
    let _sps_id = r.read_ue()?;
    let chroma_format_idc = r.read_ue()?;
    if chroma_format_idc > 3 {
        return invalid("bad chroma_format_idc");
    }
    let separate_planes = chroma_format_idc == 3 && r.read_bit()?;
    let mut width = u64::from(r.read_ue()?);
    let mut height = u64::from(r.read_ue()?);
    if r.read_bit()? {
        let (l, rt, t, b) = (r.read_ue()?, r.read_ue()?, r.read_ue()?, r.read_ue()?);
        let chroma = if separate_planes {
            0
        } else {
            chroma_format_idc
        };
        let sub_w = if chroma == 1 || chroma == 2 { 2 } else { 1 };
        let sub_h = if chroma == 1 { 2 } else { 1 };
        let (Some(w), Some(h)) = (
            width.checked_sub(sub_w * (u64::from(l) + u64::from(rt))),
            height.checked_sub(sub_h * (u64::from(t) + u64::from(b))),
        ) else {
            return invalid("conformance window larger than the picture");
        };
        (width, height) = (w, h);
    }
    let depth_l = 8 + r.read_ue()?.min(8);
    let depth_c = 8 + r.read_ue()?.min(8);
    Ok(SpsInfo {
        ptl,
        max_sub_layers: max_sub_layers_minus1 + 1,
        temporal_id_nesting,
        chroma_format_idc: chroma_format_idc as u8,
        bit_depth_luma: depth_l as u8,
        bit_depth_chroma: depth_c as u8,
        width: u32::try_from(width).or_else(|_| invalid("picture too wide"))?,
        height: u32::try_from(height).or_else(|_| invalid("picture too tall"))?,
    })
}

/// The MSE/RFC 6381 (ISO/IEC 14496-15 annex E) codec string, e.g. `hvc1.1.6.L120.B0`.
pub fn codec_string(ptl: &ProfileTierLevel) -> String {
    let space = ["", "A", "B", "C"][usize::from(ptl.profile_space & 3)];
    let mut s = format!(
        "hvc1.{space}{}.{:X}.{}{}",
        ptl.profile_idc,
        ptl.compatibility_flags.reverse_bits(),
        if ptl.tier_flag { 'H' } else { 'L' },
        ptl.level_idc
    );
    let bytes = ptl.constraint_flags.to_be_bytes();
    let bytes = &bytes[2..];
    let used = bytes.iter().rposition(|&b| b != 0).map_or(0, |i| i + 1);
    for b in &bytes[..used] {
        s.push_str(&format!(".{b:X}"));
    }
    s
}

/// The decoder configuration of an H.265 track (the `hvcC` box content).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HevcConfig {
    /// Video parameter sets (NAL units with header, no start code).
    pub vps: Vec<Vec<u8>>,
    /// Sequence parameter sets.
    pub sps: Vec<Vec<u8>>,
    /// Picture parameter sets.
    pub pps: Vec<Vec<u8>>,
    /// The first SPS, parsed.
    pub info: SpsInfo,
}

impl HevcConfig {
    /// Builds the configuration from parameter sets; the first SPS sets profile, level and size.
    pub fn new(vps: Vec<Vec<u8>>, sps: Vec<Vec<u8>>, pps: Vec<Vec<u8>>) -> Result<Self> {
        if vps.is_empty() || pps.is_empty() {
            return invalid("H.265 track without VPS or PPS");
        }
        let Some(first) = sps.first() else {
            return invalid("H.265 track without SPS");
        };
        if vps
            .iter()
            .chain(&sps)
            .chain(&pps)
            .any(|p| p.len() > usize::from(u16::MAX))
        {
            return invalid("parameter set too long");
        }
        if [vps.len(), sps.len(), pps.len()]
            .iter()
            .any(|&n| n > usize::from(u16::MAX))
        {
            return invalid("too many parameter sets");
        }
        let info = parse_sps(first)?;
        Ok(Self {
            vps,
            sps,
            pps,
            info,
        })
    }

    /// The `hvcC` payload (HEVCDecoderConfigurationRecord), 4-byte NAL lengths, complete arrays.
    pub fn record(&self) -> Vec<u8> {
        let p = &self.info.ptl;
        let mut out = vec![
            1,
            (p.profile_space << 6) | (u8::from(p.tier_flag) << 5) | (p.profile_idc & 0x1f),
        ];
        out.extend_from_slice(&p.compatibility_flags.to_be_bytes());
        out.extend_from_slice(&p.constraint_flags.to_be_bytes()[2..]);
        out.push(p.level_idc);
        out.extend_from_slice(&0xf000u16.to_be_bytes()); // min_spatial_segmentation_idc 0
        out.push(0xfc); // parallelismType unknown
        out.push(0xfc | self.info.chroma_format_idc);
        out.push(0xf8 | (self.info.bit_depth_luma - 8));
        out.push(0xf8 | (self.info.bit_depth_chroma - 8));
        out.extend_from_slice(&0u16.to_be_bytes()); // avgFrameRate unknown
        out.push(
            ((self.info.max_sub_layers & 7) << 3)
                | (u8::from(self.info.temporal_id_nesting) << 2)
                | 3,
        );
        out.push(3);
        for (ty, list) in [(32u8, &self.vps), (33, &self.sps), (34, &self.pps)] {
            out.push(0x80 | ty);
            out.extend_from_slice(&(list.len() as u16).to_be_bytes());
            for nal in list {
                out.extend_from_slice(&(nal.len() as u16).to_be_bytes());
                out.extend_from_slice(nal);
            }
        }
        out
    }

    /// Reads an `hvcC` payload back.
    pub fn from_record(rec: &[u8]) -> Result<Self> {
        let short = || Error::Invalid("short hvcC".into());
        if rec.len() < 23 || rec[0] != 1 {
            return invalid("bad hvcC");
        }
        let (mut vps, mut sps, mut pps) = (Vec::new(), Vec::new(), Vec::new());
        let mut pos = 23usize;
        for _ in 0..rec[22] {
            let head = rec.get(pos..pos + 3).ok_or_else(short)?;
            let ty = head[0] & 0x3f;
            let n = u16::from_be_bytes([head[1], head[2]]);
            pos += 3;
            for _ in 0..n {
                let len = rec.get(pos..pos + 2).ok_or_else(short)?;
                let len = usize::from(u16::from_be_bytes([len[0], len[1]]));
                let nal = rec.get(pos + 2..pos + 2 + len).ok_or_else(short)?.to_vec();
                pos += 2 + len;
                match ty {
                    32 => vps.push(nal),
                    33 => sps.push(nal),
                    34 => pps.push(nal),
                    _ => {}
                }
            }
        }
        Self::new(vps, sps, pps)
    }

    /// The MSE codec string of this track.
    pub fn codec_string(&self) -> String {
        codec_string(&self.info.ptl)
    }
}

/// The codec string of an `hvcC` payload, read from its fixed header only.
pub fn codec_string_from_record(rec: &[u8]) -> Option<String> {
    if rec.len() < 13 {
        return None;
    }
    let mut constraint = [0u8; 8];
    constraint[2..].copy_from_slice(&rec[6..12]);
    Some(codec_string(&ProfileTierLevel {
        profile_space: rec[1] >> 6,
        tier_flag: rec[1] & 0x20 != 0,
        profile_idc: rec[1] & 0x1f,
        compatibility_flags: u32::from_be_bytes([rec[2], rec[3], rec[4], rec[5]]),
        constraint_flags: u64::from_be_bytes(constraint),
        level_idc: rec[12],
    }))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    // x265 Main profile, level 3, 166x94 (tests/fixtures/h265-166x94.h265).
    pub(crate) const VPS: &[u8] = &[
        0x40, 0x01, 0x0c, 0x01, 0xff, 0xff, 0x01, 0x60, 0x00, 0x00, 0x03, 0x00, 0x90, 0x00, 0x00,
        0x03, 0x00, 0x00, 0x03, 0x00, 0x1e, 0xba, 0x02, 0x40,
    ];
    pub(crate) const SPS: &[u8] = &[
        0x42, 0x01, 0x01, 0x01, 0x60, 0x00, 0x00, 0x03, 0x00, 0x90, 0x00, 0x00, 0x03, 0x00, 0x00,
        0x03, 0x00, 0x1e, 0xa0, 0x16, 0x20, 0x61, 0xcd, 0x59, 0x6e, 0x92, 0x93, 0x0b, 0xc0, 0x5a,
        0x02, 0x00, 0x00, 0x03, 0x00, 0x02, 0x00, 0x00, 0x03, 0x00, 0x14, 0x10,
    ];
    pub(crate) const PPS: &[u8] = &[0x44, 0x01, 0xc0, 0x73, 0xc1, 0x89];

    #[test]
    fn parses_sps() {
        let i = parse_sps(SPS).unwrap();
        assert_eq!((i.width, i.height), (166, 94));
        assert_eq!(i.ptl.profile_idc, 1);
        assert_eq!(i.ptl.level_idc, 30);
        assert_eq!(i.ptl.compatibility_flags, 0x6000_0000);
        assert_eq!(i.ptl.constraint_flags, 0x9000_0000_0000);
        assert_eq!(
            (i.chroma_format_idc, i.bit_depth_luma, i.max_sub_layers),
            (1, 8, 1)
        );
        assert!(i.temporal_id_nesting);
        assert!(parse_sps(PPS).is_err());
        assert!(parse_sps(&SPS[..10]).is_err());
    }

    #[test]
    fn codec_strings() {
        let i = parse_sps(SPS).unwrap();
        assert_eq!(codec_string(&i.ptl), "hvc1.1.6.L30.90");
        let main_l4 = ProfileTierLevel {
            profile_space: 0,
            tier_flag: false,
            profile_idc: 1,
            compatibility_flags: 0x6000_0000,
            constraint_flags: 0xb000_0000_0000,
            level_idc: 120,
        };
        assert_eq!(codec_string(&main_l4), "hvc1.1.6.L120.B0");
        let main10_high = ProfileTierLevel {
            profile_idc: 2,
            compatibility_flags: 0x2000_0000,
            tier_flag: true,
            level_idc: 153,
            constraint_flags: 0,
            ..main_l4
        };
        assert_eq!(codec_string(&main10_high), "hvc1.2.4.H153");
    }

    #[test]
    fn hvcc_round_trip() {
        let c =
            HevcConfig::new(vec![VPS.to_vec()], vec![SPS.to_vec()], vec![PPS.to_vec()]).unwrap();
        let rec = c.record();
        assert_eq!(rec[0], 1);
        assert_eq!(rec[1], 0x01);
        assert_eq!(rec[12], 30);
        assert_eq!(rec[21] & 3, 3, "4-byte NAL lengths");
        assert_eq!(rec[22], 3, "three arrays");
        assert_eq!(rec.len(), 23 + 3 * 5 + VPS.len() + SPS.len() + PPS.len());
        assert_eq!(HevcConfig::from_record(&rec).unwrap(), c);
        assert_eq!(codec_string_from_record(&rec).unwrap(), "hvc1.1.6.L30.90");
        assert!(HevcConfig::from_record(&rec[..30]).is_err());
        assert!(HevcConfig::new(vec![], vec![SPS.to_vec()], vec![PPS.to_vec()]).is_err());
    }
}
