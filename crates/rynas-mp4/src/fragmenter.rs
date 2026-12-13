//! Turns a stream of timestamped frames into fragments: one per GOP for recording files, one
//! per frame for live MSE. Frames are kept by value (`D: AsRef<[u8]>`, e.g. `Bytes` or
//! `Arc<[u8]>` from the RTSP client) and written without copying.

use std::io::Write;

use crate::error::{Error, Result, invalid};
use crate::fragment::{FragmentHeader, Sample, TrackRun, fragment_header, write_all_vectored};
use crate::init::VIDEO_TIMESCALE;

/// How frames are grouped into fragments.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FragmentMode {
    /// One fragment per GOP (recording files): a fragment is closed when the next key frame
    /// arrives, or earlier when it would exceed `max_duration` (90 kHz units; for cameras with
    /// very long GOPs; such a fragment then starts with a non-key frame).
    PerGop {
        /// Longest fragment, if any.
        max_duration: Option<u32>,
    },
    /// One fragment per frame (live MSE/LL-HLS). A frame is emitted when the next one arrives,
    /// so its duration is exact: one frame interval of latency.
    PerFrame,
}

struct Frame<D> {
    data: D,
    time: u64,
    keyframe: bool,
}

struct AudioFrame<D> {
    data: D,
    time: u64,
    duration: u32,
}

/// A finished fragment: the header plus the frames it owns.
pub struct ReadyFragment<D> {
    /// `moof` + `mdat` header.
    pub header: FragmentHeader,
    /// `mfhd` sequence number.
    pub sequence: u32,
    /// Decode time of the first video frame (90 kHz).
    pub start_time: u64,
    /// Sum of the video frame durations (90 kHz).
    pub duration: u64,
    /// The fragment starts with a key frame.
    pub keyframe: bool,
    /// Number of video frames.
    pub video_frames: usize,
    video: Vec<D>,
    audio: Vec<D>,
}

impl<D: AsRef<[u8]>> ReadyFragment<D> {
    /// Total length on disk.
    pub fn len(&self) -> u64 {
        self.header.fragment_len()
    }

    /// Never empty (a fragment holds at least one frame); for clippy's `len_without_is_empty`.
    pub fn is_empty(&self) -> bool {
        false
    }

    /// Writes header and frames with vectored writes (one `write` call for most writers).
    pub fn write_to<W: Write + ?Sized>(&self, w: &mut W) -> Result<()> {
        let mut slices = Vec::with_capacity(1 + self.video.len() + self.audio.len());
        slices.push(std::io::IoSlice::new(&self.header.bytes));
        for d in self.video.iter().chain(&self.audio) {
            if !d.as_ref().is_empty() {
                slices.push(std::io::IoSlice::new(d.as_ref()));
            }
        }
        write_all_vectored(w, &mut slices)?;
        Ok(())
    }

    /// The whole fragment as one buffer (copies; for WebSocket messages).
    pub fn to_vec(&self) -> Vec<u8> {
        let mut v = Vec::with_capacity(self.len() as usize);
        v.extend_from_slice(&self.header.bytes);
        for d in self.video.iter().chain(&self.audio) {
            v.extend_from_slice(d.as_ref());
        }
        v
    }
}

impl<D> std::fmt::Debug for ReadyFragment<D> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ReadyFragment")
            .field("sequence", &self.sequence)
            .field("start_time", &self.start_time)
            .field("duration", &self.duration)
            .field("keyframe", &self.keyframe)
            .field("video_frames", &self.video_frames)
            .field("audio_frames", &self.audio.len())
            .field("len", &self.header.fragment_len())
            .finish()
    }
}

/// Groups frames into fragments. Video decode times are 90 kHz ticks (`tfdt` as given: the
/// caller chooses the origin, e.g. 0 at the start of each file); audio times are in the audio
/// track's timescale on the same origin.
pub struct Fragmenter<D> {
    mode: FragmentMode,
    video_track: u32,
    audio: Option<(u32, u32)>,
    sequence: u32,
    frames: Vec<Frame<D>>,
    audio_frames: Vec<AudioFrame<D>>,
    last_delta: u32,
    started: bool,
    dropped: u64,
}

/// Duration used for the very last frame when nothing better is known (1/30 s).
const FALLBACK_DURATION: u32 = VIDEO_TIMESCALE / 30;

impl<D: AsRef<[u8]>> Fragmenter<D> {
    /// A fragmenter for the video track `video_track`; sequence numbers start at 1.
    pub fn new(video_track: u32, mode: FragmentMode) -> Self {
        Self {
            mode,
            video_track,
            audio: None,
            sequence: 1,
            frames: Vec::new(),
            audio_frames: Vec::new(),
            last_delta: 0,
            started: false,
            dropped: 0,
        }
    }

    /// Adds an audio track (`timescale` = its sampling rate); its frames go into the fragment
    /// of the video they start with.
    pub fn with_audio(mut self, track_id: u32, timescale: u32) -> Self {
        self.audio = Some((track_id, timescale.max(1)));
        self
    }

    /// Starts the sequence numbers at `next` (to continue a stream).
    pub fn set_next_sequence(&mut self, next: u32) {
        self.sequence = next;
    }

    /// Video frames dropped because they came before the first key frame.
    pub fn dropped_before_keyframe(&self) -> u64 {
        self.dropped
    }

    /// Adds a video access unit (4-byte length-prefixed NAL units) with its 90 kHz decode time.
    /// Returns the fragment this frame closed, if any. Times must increase.
    pub fn push_video(
        &mut self,
        data: D,
        time: u64,
        keyframe: bool,
    ) -> Result<Option<ReadyFragment<D>>> {
        if !self.started {
            if !keyframe {
                self.dropped += 1;
                return Ok(None);
            }
            self.started = true;
        }
        let mut ready = None;
        if let Some(last) = self.frames.last() {
            if time <= last.time {
                return invalid("video decode times must increase");
            }
            let delta = time - last.time;
            let Ok(delta) = u32::try_from(delta) else {
                return invalid("gap between frames too large for one fragment");
            };
            let first_time = self.frames[0].time;
            let close = match self.mode {
                FragmentMode::PerFrame => true,
                FragmentMode::PerGop { max_duration } => {
                    keyframe || max_duration.is_some_and(|m| time - first_time >= u64::from(m))
                }
            };
            if close {
                // on error the pending frames stay and this frame is not added
                ready = Some(self.emit(time)?);
            }
            self.last_delta = delta;
        }
        self.frames.push(Frame {
            data,
            time,
            keyframe,
        });
        Ok(ready)
    }

    /// Adds an audio frame with its decode time and duration (audio timescale).
    pub fn push_audio(&mut self, data: D, time: u64, duration: u32) -> Result<()> {
        if self.audio.is_none() {
            return invalid("no audio track configured");
        }
        if let Some(last) = self.audio_frames.last()
            && time < last.time
        {
            return invalid("audio decode times must not go back");
        }
        self.audio_frames.push(AudioFrame {
            data,
            time,
            duration,
        });
        Ok(())
    }

    /// Closes the pending frames into a last fragment. `end_time` (90 kHz) is when the last
    /// frame ends (e.g. the next frame's time, which starts the next file); without it the
    /// last frame lasts as long as the previous interval.
    pub fn finish(&mut self, end_time: Option<u64>) -> Result<Option<ReadyFragment<D>>> {
        let Some(last) = self.frames.last() else {
            return Ok(None);
        };
        let fallback = if self.last_delta > 0 {
            self.last_delta
        } else {
            FALLBACK_DURATION
        };
        let end = match end_time {
            Some(e) if e > last.time => e,
            _ => last.time.saturating_add(u64::from(fallback)),
        };
        self.emit(end).map(Some)
    }

    /// Emits every pending video frame, the last one ending at `end`. On error nothing is
    /// consumed: the pending video and audio frames and the sequence number stay as they were.
    fn emit(&mut self, end: u64) -> Result<ReadyFragment<D>> {
        let start_time = self.frames[0].time;
        let keyframe = self.frames[0].keyframe;
        let mut durations = Vec::with_capacity(self.frames.len());
        for (i, f) in self.frames.iter().enumerate() {
            let next = self.frames.get(i + 1).map_or(end, |n| n.time);
            let d = next
                .checked_sub(f.time)
                .and_then(|d| u32::try_from(d).ok())
                .ok_or_else(|| Error::Invalid("frame duration too large".into()))?;
            durations.push(d);
        }
        let mut runs = vec![TrackRun {
            track_id: self.video_track,
            base_decode_time: start_time,
            samples: self
                .frames
                .iter()
                .zip(&durations)
                .map(|(f, &duration)| Sample {
                    data: f.data.as_ref(),
                    duration,
                    keyframe: f.keyframe,
                    composition_offset: 0,
                })
                .collect(),
        }];
        // audio frames that start before the end of this fragment
        let mut audio_n = 0;
        if let Some((track_id, timescale)) = self.audio {
            let end_audio =
                (u128::from(end) * u128::from(timescale) / u128::from(VIDEO_TIMESCALE)) as u64;
            audio_n = self
                .audio_frames
                .iter()
                .take_while(|a| a.time < end_audio)
                .count();
            let audio = &self.audio_frames[..audio_n];
            if let Some(first) = audio.first() {
                runs.push(TrackRun {
                    track_id,
                    base_decode_time: first.time,
                    samples: audio
                        .iter()
                        .map(|a| Sample {
                            data: a.data.as_ref(),
                            duration: a.duration,
                            keyframe: true,
                            composition_offset: 0,
                        })
                        .collect(),
                });
            }
        }
        let header = fragment_header(self.sequence, &runs)?;
        drop(runs);
        // everything fallible is done: consume the frames
        let frames = std::mem::take(&mut self.frames);
        let audio: Vec<D> = self.audio_frames.drain(..audio_n).map(|a| a.data).collect();
        let sequence = self.sequence;
        self.sequence = self.sequence.wrapping_add(1).max(1);
        Ok(ReadyFragment {
            header,
            sequence,
            start_time,
            duration: end - start_time,
            keyframe,
            video_frames: frames.len(),
            video: frames.into_iter().map(|f| f.data).collect(),
            audio,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(n: u8) -> Vec<u8> {
        vec![0, 0, 0, 1, n]
    }

    #[test]
    fn per_gop_closes_on_keyframes() {
        let mut f = Fragmenter::new(1, FragmentMode::PerGop { max_duration: None });
        assert!(
            f.push_video(frame(0), 0, false).unwrap().is_none(),
            "dropped before key"
        );
        assert_eq!(f.dropped_before_keyframe(), 1);
        let mut out = Vec::new();
        for i in 0..7u64 {
            if let Some(r) = f
                .push_video(frame(i as u8), 1000 + i * 3000, i % 3 == 0)
                .unwrap()
            {
                out.push(r);
            }
        }
        out.push(f.finish(Some(1000 + 7 * 3000)).unwrap().unwrap());
        assert!(f.finish(None).unwrap().is_none());
        let shape: Vec<_> = out
            .iter()
            .map(|r| {
                (
                    r.sequence,
                    r.start_time,
                    r.duration,
                    r.video_frames,
                    r.keyframe,
                )
            })
            .collect();
        assert_eq!(
            shape,
            vec![
                (1, 1000, 9000, 3, true),
                (2, 10000, 9000, 3, true),
                (3, 19000, 3000, 1, true)
            ]
        );
        let mut buf = Vec::new();
        out[0].write_to(&mut buf).unwrap();
        assert_eq!(buf.len() as u64, out[0].len());
        assert_eq!(buf, out[0].to_vec());
        assert_eq!(
            &buf[buf.len() - 15..],
            &[frame(0), frame(1), frame(2)].concat()[..]
        );
    }

    #[test]
    fn per_gop_cuts_long_gops() {
        let mut f = Fragmenter::new(
            1,
            FragmentMode::PerGop {
                max_duration: Some(9000),
            },
        );
        let mut out = Vec::new();
        for i in 0..5u64 {
            out.extend(f.push_video(frame(0), i * 3000, i == 0).unwrap());
        }
        out.extend(f.finish(None).unwrap());
        let shape: Vec<_> = out
            .iter()
            .map(|r| (r.start_time, r.video_frames, r.keyframe))
            .collect();
        assert_eq!(shape, vec![(0, 3, true), (9000, 2, false)]);
        assert_eq!(
            out[1].duration, 6000,
            "last frame lasts the previous interval"
        );
    }

    #[test]
    fn per_frame_emits_previous_frame() {
        let mut f = Fragmenter::new(1, FragmentMode::PerFrame);
        assert!(f.push_video(frame(1), 0, true).unwrap().is_none());
        let r = f.push_video(frame(2), 3600, false).unwrap().unwrap();
        assert_eq!(
            (r.start_time, r.duration, r.video_frames, r.keyframe),
            (0, 3600, 1, true)
        );
        let r = f.push_video(frame(3), 7200, false).unwrap().unwrap();
        assert!(!r.keyframe);
        assert!(f.push_video(frame(4), 7200, false).is_err());
    }

    #[test]
    fn audio_rides_with_its_video() {
        let mut f =
            Fragmenter::new(1, FragmentMode::PerGop { max_duration: None }).with_audio(2, 8000);
        f.push_video(frame(0), 0, true).unwrap();
        // 1024-sample AAC frames at 8 kHz: 0, 1024, 2048 (= 23040 at 90 kHz) ...
        for i in 0..4u64 {
            f.push_audio(vec![0xaa; 3], i * 1024, 1024).unwrap();
        }
        f.push_video(frame(1), 9000, false).unwrap();
        // GOP ends at 18000 (90 kHz) = 1600 (8 kHz): audio frames 0 and 1024 go with it
        let r = f.push_video(frame(2), 18000, true).unwrap().unwrap();
        assert_eq!(r.audio.len(), 2);
        let r = f.finish(None).unwrap().unwrap();
        assert_eq!(r.audio.len(), 1, "2048 starts before 27000/90k = 2400");
        assert!(f.push_audio(vec![], 0, 1024).is_err(), "time went back");
        let mut no_audio = Fragmenter::<Vec<u8>>::new(1, FragmentMode::PerFrame);
        assert!(no_audio.push_audio(vec![], 0, 1).is_err());
    }

    #[test]
    fn failed_emit_keeps_pending_frames() {
        let mut f =
            Fragmenter::new(1, FragmentMode::PerGop { max_duration: None }).with_audio(2, 8000);
        f.push_video(frame(0), 0, true).unwrap();
        f.push_video(frame(1), 3000, false).unwrap();
        f.push_audio(frame(9), 0, 160).unwrap();
        // the last frame would last more than u32::MAX ticks
        let too_far = 3000 + (1u64 << 32) + 1;
        assert!(f.finish(Some(too_far)).is_err());
        // nothing was lost: a valid finish emits both frames, the audio and sequence 1
        let r = f.finish(Some(6000)).unwrap().unwrap();
        assert_eq!(r.sequence, 1);
        assert_eq!(r.video_frames, 2);
        assert_eq!(r.duration, 6000);
        assert_eq!(r.audio.len(), 1);
        assert!(f.finish(None).unwrap().is_none());
    }
}
