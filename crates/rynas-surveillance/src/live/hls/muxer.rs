//! The LL-HLS segmenter of one stream: frames in; init segments, parts, segments and the media
//! playlist out. No I/O, no clock, no task: [`super::registry`] feeds it from the hub and
//! answers the requests from it.
//!
//! Rules (draft-pantos-hls-rfc8216bis, "HTTP Live Streaming 2nd Edition", and Apple's
//! "Enabling Low-Latency HTTP Live Streaming"; the structure — segments cut at key frames,
//! parts as `moof`+`mdat`, a preload hint for the next part — is the usual one of LL-HLS
//! muxers such as mediamtx's, no code taken):
//!
//! - a part's duration is at most `PART-TARGET` (§4.4.4.9); parts close when the next frame
//!   would pass it, so they stay ≥ 85 % of it except the last of a segment;
//! - segments start at key frames: a segment is cut at the first key frame after
//!   [`SEGMENT_MIN_90K`]; `TARGETDURATION` follows the GOP (the hub's measure when the muxer
//!   starts, else the first segment's length: the playlist waits for it), up to
//!   [`TARGET_MAX_S`];
//! - every `EXTINF`, rounded, is at most `TARGETDURATION` (§4.4.3.1): only a GOP longer than
//!   the target (over [`TARGET_MAX_S`], or a camera that stretches its GOP) is cut at a part
//!   boundary once one more part could pass the target (that next part is then not
//!   `INDEPENDENT`);
//! - `PART-HOLD-BACK` = 3 × `PART-TARGET` (§4.4.3.8: at least 2×, should be 3×);
//! - `EXT-X-PART` tags are listed for the segments ending in the last 3 target durations
//!   (§6.2.2); the parts of every kept segment stay downloadable;
//! - `EXT-X-DISCONTINUITY-SEQUENCE` counts the discontinuities that left the playlist
//!   (§4.4.3.3); a loss or new parameters start a new init segment (`init-{gen}.mp4`).

use std::collections::VecDeque;
use std::sync::Arc;

use bytes::Bytes;

use crate::live;
use crate::media::{Frame, TICKS_PER_S, VideoParams};

/// The shortest part target (0.5 s).
pub const PART_MIN_90K: u64 = TICKS_PER_S / 2;
/// A segment is cut at the first key frame after this much (1 s).
pub const SEGMENT_MIN_90K: u64 = TICKS_PER_S;
/// Complete segments kept (and listed).
pub const KEEP_SEGMENTS: usize = 6;
/// The longest target duration (s): longer GOPs are cut without a key frame.
pub const TARGET_MAX_S: u64 = 12;
/// A frame duration outside 1 tick..=10 s is a gap or a bad time: the last good one is used.
const DUR_MAX_90K: u64 = 10 * TICKS_PER_S;
const DUR_DEFAULT: u32 = 3600;

/// One partial segment: one `moof`+`mdat`.
#[derive(Debug, Clone)]
pub struct Part {
    pub data: Bytes,
    /// 90 kHz.
    pub duration: u32,
    /// Starts with a key frame.
    pub independent: bool,
}

/// One media segment (complete, or the one being built).
#[derive(Debug, Clone)]
pub struct Segment {
    pub msn: u64,
    /// The init segment it decodes with.
    pub generation: u32,
    /// After a loss or new parameters.
    pub discontinuity: bool,
    /// The first frame's time, Unix ms (NAS clock).
    pub start_ms: Option<u64>,
    pub parts: Vec<Part>,
    pub complete: bool,
    /// 90 kHz.
    pub duration: u64,
}

impl Segment {
    fn new(msn: u64) -> Self {
        Self { msn, generation: 0, discontinuity: false, start_ms: None, parts: Vec::new(), complete: false, duration: 0 }
    }
}

/// The durations fixed at the muxer's first frames (they must not change in a playlist).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Timing {
    pub part_target_90k: u64,
    pub target_s: u64,
}

/// The segmenter's state.
#[derive(Debug)]
pub struct Segmenter {
    /// The stream's GOP (the hub's measure when the muxer started, else the first segment
    /// cut at a key frame), for the target duration.
    gop_90k: Option<u64>,
    /// Fixed at the first frame (from its duration).
    part_target_90k: Option<u64>,
    /// Both durations, once the GOP is known (the playlist waits for it).
    pub timing: Option<Timing>,
    /// Init segments by generation (those the kept segments use, and the current one).
    inits: Vec<(u32, Bytes)>,
    generation: u32,
    params: Option<Arc<VideoParams>>,
    /// Complete segments, then the one being built (always last).
    segments: VecDeque<Segment>,
    disc_seq: u64,
    /// Frames of the part being built, with their durations.
    pending: Vec<(Arc<Frame>, u32)>,
    pending_dur: u64,
    /// The newest frame: its duration is known when the next one arrives.
    held: Option<Arc<Frame>>,
    last_dur: u32,
    /// Decode times count from here; `end_decode` = the end of the last frame added.
    origin: Option<u64>,
    end_decode: u64,
    /// `mfhd` sequence of the next part.
    seq: u32,
    /// Nothing is kept before a key frame (start, after a loss).
    waiting_key: bool,
    /// The next segment follows a loss or new parameters.
    next_disc: bool,
}

impl Segmenter {
    /// A segmenter for a stream whose GOP is `gop_90k` (when known).
    pub fn new(gop_90k: Option<u64>) -> Self {
        let mut segments = VecDeque::new();
        segments.push_back(Segment::new(0));
        Self {
            // under a second: a fresh session's first GOP (sent in a burst, its frames' times
            // squeezed) or segments of several GOPs; measured on the stream instead
            gop_90k: gop_90k.filter(|g| *g >= SEGMENT_MIN_90K),
            part_target_90k: None,
            timing: None,
            inits: Vec::new(),
            generation: 0,
            params: None,
            segments,
            disc_seq: 0,
            pending: Vec::new(),
            pending_dur: 0,
            held: None,
            last_dur: DUR_DEFAULT,
            origin: None,
            end_decode: 0,
            seq: 1,
            waiting_key: true,
            next_disc: false,
        }
    }

    fn current(&mut self) -> &mut Segment {
        self.segments.back_mut().expect("the segment being built is always there")
    }

    fn cur(&self) -> &Segment {
        self.segments.back().expect("the segment being built is always there")
    }

    /// The next frame of the stream.
    pub fn push(&mut self, f: &Arc<Frame>) {
        if self.waiting_key && !f.key {
            return;
        }
        if let Some(h) = self.held.take() {
            let gap = f.time_90k.saturating_sub(h.time_90k);
            let dur = if (1..=DUR_MAX_90K).contains(&gap) { gap as u32 } else { self.last_dur };
            self.last_dur = dur;
            self.add(h, dur);
        }
        if self.waiting_key {
            if !self.begin(f) {
                return;
            }
        } else if f.key {
            let new_params = self.params.as_ref().is_some_and(|p| !Arc::ptr_eq(p, &f.params) && **p != *f.params);
            if new_params {
                self.end_segment();
                self.next_disc = true;
                if !self.begin(f) {
                    self.waiting_key = true;
                    return;
                }
            } else if self.cur().duration + self.pending_dur >= SEGMENT_MIN_90K {
                // the first segment from key frame to key frame gives the GOP when the hub
                // did not know it
                if self.gop_90k.is_none() && self.starts_at_key() {
                    self.gop_90k = Some(self.cur().duration + self.pending_dur);
                }
                self.end_segment();
                self.fix_timing();
            }
        }
        self.held = Some(f.clone());
    }

    /// The session dropped (or the hub's receiver lagged): what was received closes, the next
    /// segment starts at the next key frame after a discontinuity and with a new init segment.
    pub fn lost(&mut self) {
        if let Some(h) = self.held.take() {
            let d = self.last_dur;
            self.add(h, d);
        }
        self.end_segment();
        if !self.waiting_key {
            self.next_disc = true;
        }
        self.waiting_key = true;
    }

    /// A new init segment for `f` (a key frame): `false` when its parameters cannot be
    /// streamed (the frames are skipped until a key frame with other parameters).
    fn begin(&mut self, f: &Arc<Frame>) -> bool {
        if !self.inits.is_empty() {
            self.generation += 1;
        }
        match live::init_segment(&f.params) {
            Ok((init, _)) => self.inits.push((self.generation, Bytes::from(init))),
            Err(e) => {
                tracing::debug!("live HLS: {e}");
                self.params = Some(f.params.clone());
                return false;
            }
        }
        self.params = Some(f.params.clone());
        // decode times never go back (a new session's times may lie before the old end)
        match self.origin {
            None => self.origin = Some(f.time_90k),
            Some(o) if f.time_90k.saturating_sub(o) < self.end_decode => self.origin = Some(f.time_90k - self.end_decode),
            Some(_) => {}
        }
        self.waiting_key = false;
        true
    }

    /// Adds a frame whose duration is known to the part being built.
    fn add(&mut self, f: Arc<Frame>, dur: u32) {
        let pt = *self.part_target_90k.get_or_insert_with(|| part_target_for(dur));
        self.fix_timing();
        if !self.pending.is_empty() && self.pending_dur + u64::from(dur) > pt {
            self.close_part(pt);
        }
        let (generation, disc) = (self.generation, self.next_disc);
        let seg = self.current();
        let fresh = seg.start_ms.is_none() && seg.parts.is_empty();
        if fresh {
            seg.start_ms = Some(crate::media::ticks_to_ms(f.time_90k));
            seg.generation = generation;
            seg.discontinuity = disc;
            self.next_disc = false;
        }
        let decode = f.time_90k.saturating_sub(self.origin.unwrap_or(f.time_90k));
        self.end_decode = self.end_decode.max(decode + u64::from(dur));
        self.pending.push((f, dur));
        self.pending_dur += u64::from(dur);
        // the next frame (as long as this one) would pass the target: close now
        if self.pending_dur + u64::from(dur) > pt {
            self.close_part(pt);
        }
    }

    /// Both durations once the part target and the GOP are known.
    fn fix_timing(&mut self) {
        if self.timing.is_none()
            && let (Some(pt), Some(gop)) = (self.part_target_90k, self.gop_90k)
        {
            self.timing = Some(timing_for(gop, pt));
        }
    }

    /// The segment being built starts with a key frame.
    fn starts_at_key(&self) -> bool {
        match self.cur().parts.first() {
            Some(p) => p.independent,
            None => self.pending.first().is_some_and(|(f, _)| f.key),
        }
    }

    /// Closes the part being built (parts up to `part_target` long); cuts the segment when one
    /// more part could pass the target.
    fn close_part(&mut self, part_target: u64) {
        if self.pending.is_empty() {
            return;
        }
        let frames: Vec<(&Frame, u32)> = self.pending.iter().map(|(f, d)| (f.as_ref(), *d)).collect();
        let origin = self.origin.unwrap_or(0);
        match live::fragment(self.seq, origin, &frames) {
            Ok(data) => {
                let part = Part { data: Bytes::from(data), duration: self.pending_dur as u32, independent: self.pending[0].0.key };
                self.seq = self.seq.wrapping_add(1);
                let dur = self.pending_dur;
                let seg = self.current();
                seg.parts.push(part);
                seg.duration += dur;
            }
            Err(e) => tracing::debug!("live HLS: {e}"),
        }
        self.pending.clear();
        self.pending_dur = 0;
        // EXTINF rounded must stay ≤ TARGETDURATION: rounding up starts at target + 0.5 s
        let target_s = self.timing.map_or(TARGET_MAX_S, |t| t.target_s);
        let limit = target_s * TICKS_PER_S + TICKS_PER_S / 2;
        if self.cur().duration + part_target >= limit {
            self.end_segment();
        }
    }

    /// Completes the segment being built (when it has parts) and opens the next one.
    fn end_segment(&mut self) {
        if let Some(pt) = self.part_target_90k {
            self.close_part(pt);
        }
        if self.cur().parts.is_empty() {
            return;
        }
        let msn = self.cur().msn;
        self.current().complete = true;
        self.segments.push_back(Segment::new(msn + 1));
        while self.segments.len() > KEEP_SEGMENTS + 1 {
            if let Some(s) = self.segments.pop_front()
                && s.discontinuity
            {
                self.disc_seq += 1;
            }
        }
        let first_gen = self.segments.front().map_or(self.generation, |s| s.generation);
        let generation = self.generation;
        self.inits.retain(|(g, _)| *g >= first_gen || *g == generation);
    }

    /// The init segment of generation `generation`.
    pub fn init(&self, generation: u32) -> Option<Bytes> {
        self.inits.iter().find(|(g, _)| *g == generation).map(|(_, b)| b.clone())
    }

    /// Part `idx` of segment `msn`.
    pub fn part(&self, msn: u64, idx: usize) -> Option<Bytes> {
        self.segment_ref(msn)?.parts.get(idx).map(|p| p.data.clone())
    }

    fn segment_ref(&self, msn: u64) -> Option<&Segment> {
        let first = self.segments.front()?.msn;
        self.segments.get(msn.checked_sub(first)? as usize).filter(|s| s.msn == msn)
    }

    /// A complete segment: its parts joined.
    pub fn segment(&self, msn: u64) -> Option<Bytes> {
        let s = self.segment_ref(msn).filter(|s| s.complete)?;
        let mut out = Vec::with_capacity(s.parts.iter().map(|p| p.data.len()).sum());
        for p in &s.parts {
            out.extend_from_slice(&p.data);
        }
        Some(Bytes::from(out))
    }

    /// The newest part `(msn, idx)`.
    pub fn last_part(&self) -> Option<(u64, usize)> {
        self.segments.iter().rev().find(|s| !s.parts.is_empty()).map(|s| (s.msn, s.parts.len() - 1))
    }

    /// The newest complete segment.
    pub fn last_complete(&self) -> Option<u64> {
        self.segments.iter().rev().find(|s| s.complete).map(|s| s.msn)
    }

    /// The part the preload hint names (the next one).
    pub fn hint(&self) -> (u64, usize) {
        (self.cur().msn, self.cur().parts.len())
    }

    /// Whether a blocking playlist request for `msn` (and `part`) can be answered
    /// (§6.2.5.2: the playlist holds that segment, or that part, or a later one).
    pub fn satisfies(&self, msn: u64, part: Option<usize>) -> bool {
        match part {
            None => self.last_complete().is_some_and(|m| m >= msn),
            Some(p) => self.last_part().is_some_and(|l| l >= (msn, p)),
        }
    }

    /// A blocking request too far ahead (§6.2.5.2: `_HLS_msn` more than two past the last
    /// segment, or a part index past what a segment can hold, the "Advance Part Limit").
    pub fn too_far(&self, msn: u64, part: Option<usize>) -> bool {
        let building = self.cur().msn;
        if msn > building + 1 {
            return true;
        }
        let max_parts = self.timing.map_or(64, |t| (t.target_s * TICKS_PER_S).div_ceil(t.part_target_90k) as usize + 1);
        part.is_some_and(|p| p > max_parts)
    }

    /// The media playlist (`None` before the first part).
    pub fn playlist(&self) -> Option<String> {
        use std::fmt::Write;
        let t = self.timing?;
        self.last_part()?;
        let secs = |d: u64| d as f64 / TICKS_PER_S as f64;
        // PART-TARGET rounded up to the ms: no part is longer than the printed value
        let pt = t.part_target_90k.div_ceil(90) as f64 / 1000.0;
        let mut o = String::with_capacity(4096);
        let _ = writeln!(o, "#EXTM3U\n#EXT-X-VERSION:9\n#EXT-X-TARGETDURATION:{}", t.target_s);
        let _ = writeln!(o, "#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=YES,PART-HOLD-BACK={:.3}", pt * 3.0);
        let _ = writeln!(o, "#EXT-X-PART-INF:PART-TARGET={pt:.3}");
        let first = self.segments.front().map_or(0, |s| s.msn);
        let _ = writeln!(o, "#EXT-X-MEDIA-SEQUENCE:{first}");
        let _ = writeln!(o, "#EXT-X-DISCONTINUITY-SEQUENCE:{}", self.disc_seq);
        // parts are listed for the segments ending in the last three target durations
        let total: u64 = self.segments.iter().map(|s| s.duration).sum();
        let window = 3 * t.target_s * TICKS_PER_S;
        let mut end = 0u64;
        let mut map: Option<u32> = None;
        for s in &self.segments {
            end += s.duration;
            if s.parts.is_empty() {
                continue;
            }
            if s.discontinuity {
                o.push_str("#EXT-X-DISCONTINUITY\n");
            }
            if map != Some(s.generation) {
                let _ = writeln!(o, "#EXT-X-MAP:URI=\"init-{}.mp4\"", s.generation);
                map = Some(s.generation);
            }
            if let Some(ms) = s.start_ms {
                let _ = writeln!(o, "#EXT-X-PROGRAM-DATE-TIME:{}", rfc3339_ms(ms));
            }
            if end + window > total {
                for (i, p) in s.parts.iter().enumerate() {
                    let ind = if p.independent { ",INDEPENDENT=YES" } else { "" };
                    let _ = writeln!(o, "#EXT-X-PART:DURATION={:.5},URI=\"p{}.{i}.m4s\"{ind}", secs(u64::from(p.duration)), s.msn);
                }
            }
            if s.complete {
                let _ = writeln!(o, "#EXTINF:{:.5},\ns{}.m4s", secs(s.duration), s.msn);
            }
        }
        let (m, p) = self.hint();
        let _ = writeln!(o, "#EXT-X-PRELOAD-HINT:TYPE=PART,URI=\"p{m}.{p}.m4s\"");
        Some(o)
    }
}

/// `PART-TARGET` = max(0.5 s, 2 frame intervals).
fn part_target_for(frame_90k: u32) -> u64 {
    PART_MIN_90K.max(2 * u64::from(frame_90k))
}

/// The target duration from the GOP (a GOP under 1 s makes segments under 2 s), at least the
/// part target, at most [`TARGET_MAX_S`].
fn timing_for(gop_90k: u64, part_target_90k: u64) -> Timing {
    let target = gop_90k.div_ceil(TICKS_PER_S).clamp(2, TARGET_MAX_S);
    Timing { part_target_90k, target_s: target.max(part_target_90k.div_ceil(TICKS_PER_S)) }
}

/// Unix ms as `2026-12-15T10:00:00.000Z`.
pub fn rfc3339_ms(ms: u64) -> String {
    let secs = ms / 1000;
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    // civil from days (H. Hinnant's algorithm)
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}.{:03}Z", rem / 3600, rem % 3600 / 60, rem % 60, ms % 1000)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use rynas_api_types::surveillance::VideoCodec;

    /// A 64x64 H.264 stream's parameters (as in `live::tests`).
    pub(crate) fn h264_params() -> Arc<VideoParams> {
        let sps = vec![0x67, 0x42, 0xc0, 0x0a, 0xd9, 0x04, 0x26, 0xc0, 0x44, 0x00, 0x00, 0x03, 0x00, 0x04, 0x00, 0x00, 0x03, 0x00, 0xc8, 0x3c, 0x48, 0x99, 0x20];
        let pps = vec![0x68, 0xcb, 0x83, 0xcb, 0x20];
        let cfg = rynas_mp4::h264::AvcConfig::new(vec![sps], vec![pps]).unwrap();
        let rfc6381 = cfg.codec_string();
        Arc::new(VideoParams { codec: VideoCodec::H264, record: Bytes::from(cfg.record()), width: 64, height: 64, rfc6381 })
    }

    /// 2026-12-15T00:00:00Z in 90 kHz.
    pub(crate) const BASE: u64 = 1_765_756_800 * TICKS_PER_S;

    /// 25 fps, GOP 2 s.
    pub(crate) fn feed(s: &mut Segmenter, p: &Arc<VideoParams>, from: u64, to: u64) {
        for n in from..to {
            s.push(&crate::ingest::tests::frame(p, BASE, n, 50));
        }
    }

    #[test]
    fn dates_are_rfc3339() {
        assert_eq!(rfc3339_ms(0), "1970-01-01T00:00:00.000Z");
        assert_eq!(rfc3339_ms(1_765_756_800_000 + 3_723_045), "2025-12-15T01:02:03.045Z");
        assert_eq!(rfc3339_ms(951_782_400_000), "2000-02-29T00:00:00.000Z");
    }

    #[test]
    fn timing_follows_the_frame_rate_and_the_gop() {
        assert_eq!(part_target_for(3600), 45_000);
        assert_eq!(timing_for(180_000, 45_000), Timing { part_target_90k: 45_000, target_s: 2 });
        assert_eq!(timing_for(45_000, 45_000).target_s, 2);
        assert_eq!(timing_for(5 * TICKS_PER_S + 1, 45_000).target_s, 6);
        assert_eq!(timing_for(20 * TICKS_PER_S, 45_000).target_s, TARGET_MAX_S);
        // 1 fps: parts of two frames
        assert_eq!(part_target_for(90_000), 180_000);
        assert_eq!(timing_for(180_000, 180_000), Timing { part_target_90k: 180_000, target_s: 2 });
    }

    #[test]
    fn a_fed_segmenter_lists_parts_segments_and_the_hint() {
        let p = h264_params();
        let mut s = Segmenter::new(Some(180_000));
        assert!(s.playlist().is_none());
        // starts at a key frame: the frames before are skipped
        feed(&mut s, &p, 45, 50);
        assert!(s.last_part().is_none());
        // 4 s 1 frame (two GOPs and a key frame)
        feed(&mut s, &p, 50, 151);
        let pl = s.playlist().unwrap();
        for tag in [
            "#EXTM3U\n#EXT-X-VERSION:9\n#EXT-X-TARGETDURATION:2\n",
            "#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=YES,PART-HOLD-BACK=1.500\n",
            "#EXT-X-PART-INF:PART-TARGET=0.500\n",
            "#EXT-X-MEDIA-SEQUENCE:0\n",
            "#EXT-X-MAP:URI=\"init-0.mp4\"\n",
            "#EXT-X-PROGRAM-DATE-TIME:2025-12-15T00:00:02.000Z\n",
            // 12 frames of 40 ms per part
            "#EXT-X-PART:DURATION=0.48000,URI=\"p0.0.m4s\",INDEPENDENT=YES\n",
            "#EXT-X-PART:DURATION=0.48000,URI=\"p0.1.m4s\"\n",
            // 4 × 0.48 + 0.08
            "#EXT-X-PART:DURATION=0.08000,URI=\"p0.4.m4s\"\n#EXTINF:2.00000,\ns0.m4s\n",
            "#EXT-X-PROGRAM-DATE-TIME:2025-12-15T00:00:04.000Z\n#EXT-X-PART:DURATION=0.48000,URI=\"p1.0.m4s\",INDEPENDENT=YES\n",
            "#EXTINF:2.00000,\ns1.m4s\n#EXT-X-PRELOAD-HINT:TYPE=PART,URI=\"p2.0.m4s\"\n",
        ] {
            assert!(pl.contains(tag), "{tag:?} missing in\n{pl}");
        }
        assert!(!pl.contains("DISCONTINUITY\n"), "{pl}");
        assert_eq!((s.last_complete(), s.last_part(), s.hint()), (Some(1), Some((1, 4)), (2, 0)));
        // a segment is its parts joined; init and parts read back as one fMP4 file
        let seg = s.segment(0).unwrap();
        let parts: Vec<Bytes> = (0..5).map(|i| s.part(0, i).unwrap()).collect();
        assert_eq!(seg, parts.concat());
        let mut file = s.init(0).unwrap().to_vec();
        file.extend_from_slice(&seg);
        file.extend_from_slice(&s.segment(1).unwrap());
        let idx = rynas_mp4::reader::scan(&mut std::io::Cursor::new(&file)).unwrap();
        assert_eq!(idx.valid_len, file.len() as u64);
        assert!(s.part(0, 5).is_none() && s.segment(2).is_none() && s.init(1).is_none());
        // blocking conditions
        assert!(s.satisfies(1, None) && !s.satisfies(2, None));
        assert!(s.satisfies(1, Some(4)) && !s.satisfies(1, Some(9)) && !s.satisfies(2, Some(0)));
        assert!(!s.too_far(3, None) && s.too_far(4, None) && s.too_far(2, Some(100)));
    }

    #[test]
    fn a_loss_and_new_parameters_make_discontinuities() {
        let p = h264_params();
        let mut s = Segmenter::new(Some(180_000));
        feed(&mut s, &p, 0, 60);
        s.lost();
        // waits for a key frame after the loss
        feed(&mut s, &p, 140, 150);
        assert_eq!(s.hint(), (2, 0), "segment 0 (2 s) and 1 (the 0.4 s before the loss) are complete");
        feed(&mut s, &p, 150, 210);
        let pl = s.playlist().unwrap();
        assert!(pl.contains("#EXTINF:0.40000,\ns1.m4s\n#EXT-X-DISCONTINUITY\n#EXT-X-MAP:URI=\"init-1.mp4\"\n#EXT-X-PROGRAM-DATE-TIME:2025-12-15T00:00:06.000Z\n"), "{pl}");
        // new parameters at a key frame (another size): new init, discontinuity
        feed(&mut s, &p, 210, 250);
        let mut q = (*p).clone();
        q.width = 32;
        let q = Arc::new(q);
        feed(&mut s, &q, 250, 270);
        let pl = s.playlist().unwrap();
        assert!(pl.contains("s3.m4s\n#EXT-X-DISCONTINUITY\n#EXT-X-MAP:URI=\"init-2.mp4\"\n"), "{pl}");
        assert!(pl.contains("#EXT-X-DISCONTINUITY-SEQUENCE:0\n"), "{pl}");
        // the decode times never go back: the whole kept stream reads as one file per init
        let mut file = s.init(1).unwrap().to_vec();
        file.extend_from_slice(&s.segment(2).unwrap());
        let idx = rynas_mp4::reader::scan(&mut std::io::Cursor::new(&file)).unwrap();
        assert_eq!(idx.valid_len, file.len() as u64);
    }

    #[test]
    fn old_segments_leave_and_count_their_discontinuities() {
        let p = h264_params();
        let mut s = Segmenter::new(Some(180_000));
        feed(&mut s, &p, 0, 60);
        s.lost();
        feed(&mut s, &p, 100, 100 + 50 * 10 + 1);
        let pl = s.playlist().unwrap();
        assert_eq!(s.last_complete(), Some(11));
        assert!(pl.contains("#EXT-X-MEDIA-SEQUENCE:6\n#EXT-X-DISCONTINUITY-SEQUENCE:1\n"), "{pl}");
        assert!(!pl.contains("p6.0.m4s") && pl.contains("p9.0.m4s"), "parts only for the last three target durations:\n{pl}");
        assert!(s.part(6, 0).is_some() && s.part(5, 0).is_none() && s.init(0).is_none() && s.init(1).is_some());
    }

    #[test]
    fn a_long_gop_makes_long_segments_on_key_frames() {
        let p = h264_params();
        let extinf = |pl: &str| -> Vec<f64> { pl.lines().filter_map(|l| l.strip_prefix("#EXTINF:")).map(|d| d.trim_end_matches(',').parse().unwrap()).collect() };
        // GOP 10 s known from the hub: target 10, a segment per GOP
        let mut s = Segmenter::new(Some(900_000));
        feed2(&mut s, &p, 0, 1001, 250);
        let pl = s.playlist().unwrap();
        assert!(pl.contains("#EXT-X-TARGETDURATION:10\n"), "{pl}");
        assert_eq!(extinf(&pl), vec![10.0; 4], "{pl}");
        assert!(s.segments.iter().all(|g| g.parts.first().is_none_or(|p| p.independent)), "every segment starts at a key frame");

        // GOP 5 s, unknown when the muxer started (a fresh session): no playlist until the
        // first segment ends, then target 5 and segments on key frames only
        let mut s = Segmenter::new(None);
        feed2(&mut s, &p, 0, 125, 125);
        assert!(s.playlist().is_none() && s.last_part().is_some(), "parts are built, the playlist waits for the GOP");
        feed2(&mut s, &p, 125, 626, 125);
        let pl = s.playlist().unwrap();
        assert!(pl.contains("#EXT-X-TARGETDURATION:5\n"), "{pl}");
        assert_eq!(extinf(&pl), vec![5.0; 5], "{pl}");
        assert!(s.segments.iter().all(|g| g.parts.first().is_none_or(|p| p.independent)));

        // a hub's GOP under a second (a fresh session's squeezed first GOP) is not trusted
        let mut s = Segmenter::new(Some(900));
        feed2(&mut s, &p, 0, 300, 75);
        assert!(s.playlist().unwrap().contains("#EXT-X-TARGETDURATION:3\n"));

        // GOP 20 s, over the longest target: cut at the target, EXTINF ≤ target
        let mut s = Segmenter::new(Some(20 * TICKS_PER_S));
        feed2(&mut s, &p, 0, 1500, 500);
        let pl = s.playlist().unwrap();
        assert!(pl.contains(&format!("#EXT-X-TARGETDURATION:{TARGET_MAX_S}\n")), "{pl}");
        assert!(extinf(&pl).iter().all(|d| d.round() <= TARGET_MAX_S as f64), "{pl}");
    }

    fn feed2(s: &mut Segmenter, p: &Arc<VideoParams>, from: u64, to: u64, gop: u64) {
        for n in from..to {
            s.push(&crate::ingest::tests::frame(p, BASE, n, gop));
        }
    }
}
