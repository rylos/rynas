//! Audio track configurations: AAC (`mp4a` + `esds`) and G.711 (`ulaw`/`alaw`).

use crate::error::{Result, invalid};

const SAMPLE_RATES: [u32; 13] = [
    96000, 88200, 64000, 48000, 44100, 32000, 24000, 22050, 16000, 12000, 11025, 8000, 7350,
];

/// The decoder configuration of an AAC track.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AacConfig {
    /// The AudioSpecificConfig (as given by RTSP `config=` or built from an ADTS header).
    pub asc: Vec<u8>,
    /// Audio object type (2 = AAC LC).
    pub object_type: u8,
    /// Sampling rate in Hz; also the track's timescale.
    pub sample_rate: u32,
    /// Channel count (from the channel configuration; 0 when given in a PCE).
    pub channels: u8,
}

impl AacConfig {
    /// Parses an AudioSpecificConfig.
    pub fn from_asc(asc: &[u8]) -> Result<Self> {
        let mut r = crate::bits::BitReader::new(asc);
        let mut object_type = r.read_bits(5)? as u8;
        if object_type == 31 {
            object_type = 32 + r.read_bits(6)? as u8;
        }
        let index = r.read_bits(4)? as usize;
        let sample_rate = match index {
            15 => r.read_bits(24)? as u32,
            i if i < SAMPLE_RATES.len() => SAMPLE_RATES[i],
            _ => return invalid("reserved AAC sampling frequency index"),
        };
        if sample_rate == 0 {
            return invalid("AAC sampling rate 0");
        }
        let channels = match r.read_bits(4)? as u8 {
            7 => 8,
            c if c <= 6 => c,
            _ => 2,
        };
        Ok(Self {
            asc: asc.to_vec(),
            object_type,
            sample_rate,
            channels,
        })
    }

    /// The MSE codec string, e.g. `mp4a.40.2`.
    pub fn codec_string(&self) -> String {
        format!("mp4a.40.{}", self.object_type)
    }
}

/// An ADTS frame header.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdtsHeader {
    /// The equivalent decoder configuration.
    pub config: AacConfig,
    /// Header length: 7, or 9 with CRC.
    pub header_len: usize,
    /// Whole frame length, header included.
    pub frame_len: usize,
}

/// Parses the ADTS header at the start of `data` (raw AAC frames are `data[header_len..frame_len]`).
pub fn parse_adts(data: &[u8]) -> Result<AdtsHeader> {
    if data.len() < 7 || data[0] != 0xff || data[1] & 0xf0 != 0xf0 {
        return invalid("no ADTS sync word");
    }
    let header_len = if data[1] & 1 == 1 { 7 } else { 9 };
    let profile = data[2] >> 6;
    let index = (data[2] >> 2) & 0xf;
    let channels = ((data[2] & 1) << 2) | (data[3] >> 6);
    let frame_len =
        (usize::from(data[3] & 3) << 11) | (usize::from(data[4]) << 3) | usize::from(data[5] >> 5);
    if frame_len < header_len {
        return invalid("ADTS frame shorter than its header");
    }
    let object_type = profile + 1;
    let asc = vec![
        (object_type << 3) | (index >> 1),
        ((index & 1) << 7) | (channels << 3),
    ];
    Ok(AdtsHeader {
        config: AacConfig::from_asc(&asc)?,
        header_len,
        frame_len,
    })
}

/// G.711 companding law.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum G711Law {
    /// µ-law (PCMU), sample entry `ulaw`.
    MuLaw,
    /// A-law (PCMA), sample entry `alaw`.
    ALaw,
}

impl G711Law {
    /// The sample entry four-character code.
    pub fn fourcc(self) -> [u8; 4] {
        match self {
            G711Law::MuLaw => *b"ulaw",
            G711Law::ALaw => *b"alaw",
        }
    }
}

/// An audio track.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AudioConfig {
    /// AAC, sample entry `mp4a` with `esds`; one sample per AAC frame (1024 samples for LC).
    Aac(AacConfig),
    /// G.711, sample entry `ulaw`/`alaw` (QuickTime style, no extra boxes); one MP4 sample
    /// per RTP packet, each byte one audio sample, so a sample's duration is its length.
    /// ffmpeg/ffprobe read it; browsers' MSE do not (see the crate docs).
    G711 {
        /// µ-law or A-law.
        law: G711Law,
        /// Sampling rate (8000 for every camera).
        sample_rate: u32,
        /// Channels (1).
        channels: u8,
    },
}

impl AudioConfig {
    /// Sampling rate, which is also the track's timescale.
    pub fn sample_rate(&self) -> u32 {
        match self {
            AudioConfig::Aac(c) => c.sample_rate,
            AudioConfig::G711 { sample_rate, .. } => *sample_rate,
        }
    }

    /// Channel count written in the sample entry (at least 1).
    pub fn channels(&self) -> u8 {
        match self {
            AudioConfig::Aac(c) => c.channels.max(1),
            AudioConfig::G711 { channels, .. } => (*channels).max(1),
        }
    }

    /// The MSE codec string (`mp4a.40.2`, `ulaw`, `alaw`).
    pub fn codec_string(&self) -> String {
        match self {
            AudioConfig::Aac(c) => c.codec_string(),
            AudioConfig::G711 { law, .. } => String::from_utf8_lossy(&law.fourcc()).into_owned(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_audio_specific_config() {
        // AAC LC, 8000 Hz (index 11), mono
        let c = AacConfig::from_asc(&[0x15, 0x88]).unwrap();
        assert_eq!((c.object_type, c.sample_rate, c.channels), (2, 8000, 1));
        assert_eq!(c.codec_string(), "mp4a.40.2");
        // AAC LC 48 kHz stereo
        let c = AacConfig::from_asc(&[0x11, 0x90]).unwrap();
        assert_eq!((c.sample_rate, c.channels), (48000, 2));
        assert!(AacConfig::from_asc(&[0x17]).is_err());
        assert!(
            AacConfig::from_asc(&[0x17, 0x08]).is_err(),
            "reserved index 14"
        );
    }

    #[test]
    fn parses_adts_header() {
        // LC, 8000 Hz, mono, frame length 0x20, no CRC
        let h = [0xff, 0xf1, 0x6c, 0x40, 0x04, 0x1f, 0xfc];
        let a = parse_adts(&h).unwrap();
        assert_eq!(a.header_len, 7);
        assert_eq!(a.frame_len, 0x20);
        assert_eq!(a.config.asc, vec![0x15, 0x88]);
        assert!(parse_adts(&[0, 1, 2, 3, 4, 5, 6]).is_err());
    }

    #[test]
    fn g711_codec_strings() {
        let c = AudioConfig::G711 {
            law: G711Law::ALaw,
            sample_rate: 8000,
            channels: 1,
        };
        assert_eq!(c.codec_string(), "alaw");
        assert_eq!(c.sample_rate(), 8000);
        assert_eq!(G711Law::MuLaw.fourcc(), *b"ulaw");
    }
}
