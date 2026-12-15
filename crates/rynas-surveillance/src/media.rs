//! What flows from the RTSP ingest to the recorder (and, from V3, the live view): video
//! frames with their parameters and NAS-clock times (`docs/surveillance/v2-work-packages.md`,
//! frozen contract).
//!
//! Times are **Unix epoch in 90 kHz units on the NAS clock** (D-SV-CLOCK, §7 `start_90k`):
//! the ingest anchors the stream's RTP clock to the NAS clock once per session and adds the
//! elapsed RTP time, so frame times are monotonic within a session and never follow a jump of
//! the NAS clock.

use std::sync::Arc;

use bytes::Bytes;
use rynas_api_types::surveillance::VideoCodec;

/// 90 kHz ticks per millisecond.
pub const TICKS_PER_MS: u64 = 90;
/// 90 kHz ticks per second.
pub const TICKS_PER_S: u64 = 90_000;

/// Unix ms → Unix 90 kHz.
pub fn ms_to_90k(ms: u64) -> u64 {
    ms * TICKS_PER_MS
}

/// Unix 90 kHz → Unix ms (rounded down).
pub fn ticks_to_ms(t: u64) -> u64 {
    t / TICKS_PER_MS
}

/// The NAS clock now, Unix 90 kHz.
pub fn now_90k() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_micros() as u64 * 9 / 100)
}

/// How a stream's frames decode: one value per parameter set; frames share it through an
/// [`Arc`] until the camera sends new parameters (then a new file starts).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VideoParams {
    /// H.264 or H.265 (the only codecs recorded).
    pub codec: VideoCodec,
    /// The decoder configuration record: `avcC` (H.264) or `hvcC` (H.265) contents, as
    /// `rynas_mp4::h264::AvcConfig::from_record` / `rynas_mp4::h265::HevcConfig::from_record`
    /// read them.
    pub record: Bytes,
    pub width: u32,
    pub height: u32,
    /// RFC 6381 codec string (`avc1.640028`).
    pub rfc6381: String,
}

/// One video access unit.
#[derive(Debug, Clone)]
pub struct Frame {
    /// Decode time, Unix 90 kHz, NAS clock ([`crate::media`] header). Strictly increasing
    /// within one session of a hub.
    pub time_90k: u64,
    /// A random access point (IDR / IRAP): a GOP starts here.
    pub key: bool,
    /// 4-byte length-prefixed NAL units, no parameter sets in band (they are in
    /// [`Frame::params`]).
    pub data: Bytes,
    /// The parameters this frame decodes with (the same `Arc` while they do not change).
    pub params: Arc<VideoParams>,
}

impl Frame {
    /// Bytes of the frame's data.
    pub fn len(&self) -> usize {
        self.data.len()
    }

    /// The frame carries no data.
    pub fn is_empty(&self) -> bool {
        self.data.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times_convert() {
        assert_eq!(ms_to_90k(1000), TICKS_PER_S);
        assert_eq!(ticks_to_ms(ms_to_90k(1_765_000_000_123)), 1_765_000_000_123);
        let now = now_90k();
        let ms = crate::drivers::now_ms();
        assert!(ticks_to_ms(now).abs_diff(ms) < 1000);
    }
}
