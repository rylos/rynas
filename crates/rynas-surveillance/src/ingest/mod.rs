//! RTSP ingest (`docs/surveillance/01-architecture.md` §5): one session per recorded camera
//! stream, fanned out through a [`StreamHub`] to the recorder and (V3) live viewers, with the
//! GOP-aligned RAM prebuffer (D-SV-PREBUF). Frozen contract of
//! `docs/surveillance/v2-work-packages.md`:
//!
//! - [`StreamHub`] (this file, integrator's): the prebuffer and the fan-out. The session task
//!   [`StreamHub::push`]es every frame and a [`HubItem::Lost`] when the session drops; a
//!   subscriber gets the prebuffer and the live frames after it with nothing lost or doubled
//!   in between ([`StreamHub::subscribe`]).
//! - [`Ingest`] (package I, `ingest/rtsp.rs`): starts, restarts and stops the sessions
//!   (retina, TCP interleaved, Digest), with reconnect back-off; nothing is written to disk.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rynas_api_types::surveillance::{Camera, StreamHealth, StreamRole};
use tokio::sync::broadcast;

use crate::drivers::Credentials;
use crate::media::{Frame, TICKS_PER_S, VideoParams};

pub mod rtsp;

/// Items a subscriber can fall behind by before it gets `Lagged` (≈ 40 s at 25 fps).
pub const HUB_QUEUE: usize = 1024;
/// Seconds a prebuffer keeps beyond the pre-roll: an event's NAS receive time may lie before
/// the newest frame's time (the session's clock anchor is up to the drift limit off, a camera
/// sends a GOP in a burst, events are polled once a second), and the pre-roll counts back from
/// the event, not from the newest frame.
pub const PREBUFFER_SLACK_S: u32 = 3;
/// Most bytes a prebuffer holds whatever the pre-roll (a camera sending far more than it
/// says must not eat the NAS's memory): 48 MiB.
pub const PREBUFFER_MAX_BYTES: usize = 48 << 20;

/// What a hub sends its subscribers.
#[derive(Debug, Clone)]
pub enum HubItem {
    Frame(Arc<Frame>),
    /// The session dropped at this time (Unix ms); frames after it come from a new session
    /// (a gap: the recorder starts a new file). The prebuffer was emptied.
    Lost { at_ms: u64 },
}

/// One GOP of the prebuffer.
#[derive(Debug, Default)]
struct Gop {
    frames: Vec<Arc<Frame>>,
    bytes: usize,
}

#[derive(Debug, Default)]
struct Inner {
    gops: VecDeque<Gop>,
    bytes: usize,
    keep_90k: u64,
    connected: bool,
    params: Option<Arc<VideoParams>>,
    /// The last two key frame times (GOP measure).
    last_key: Option<u64>,
    gop_90k: Option<u64>,
}

/// One camera stream: its prebuffer and its subscribers.
#[derive(Debug)]
pub struct StreamHub {
    pub camera_id: u64,
    pub role: StreamRole,
    inner: Mutex<Inner>,
    tx: broadcast::Sender<HubItem>,
}

impl StreamHub {
    /// A hub keeping `prebuffer_s` seconds (plus up to one GOP) of complete GOPs.
    pub fn new(camera_id: u64, role: StreamRole, prebuffer_s: u32) -> Arc<Self> {
        let (tx, _) = broadcast::channel(HUB_QUEUE);
        let inner = Inner { keep_90k: u64::from(prebuffer_s + PREBUFFER_SLACK_S) * TICKS_PER_S, ..Default::default() };
        Arc::new(Self { camera_id, role, inner: Mutex::new(inner), tx })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Changes the pre-roll kept (a camera's settings changed).
    pub fn set_prebuffer_s(&self, s: u32) {
        let mut i = self.lock();
        i.keep_90k = u64::from(s + PREBUFFER_SLACK_S) * TICKS_PER_S;
        trim(&mut i);
    }

    /// The session task's input: a frame (into the prebuffer, then to every subscriber) or a
    /// loss (the prebuffer is emptied). Frames before the first key frame are only sent, not
    /// kept.
    pub fn push(&self, item: HubItem) {
        let mut i = self.lock();
        match &item {
            HubItem::Frame(f) => {
                i.connected = true;
                if i.params.as_ref().is_none_or(|p| !Arc::ptr_eq(p, &f.params)) {
                    i.params = Some(f.params.clone());
                }
                if f.key {
                    if let Some(k) = i.last_key
                        && f.time_90k > k
                    {
                        i.gop_90k = Some(f.time_90k - k);
                    }
                    i.last_key = Some(f.time_90k);
                    i.gops.push_back(Gop::default());
                }
                if let Some(g) = i.gops.back_mut() {
                    g.bytes += f.len();
                    g.frames.push(f.clone());
                    i.bytes += f.len();
                }
                trim(&mut i);
            }
            HubItem::Lost { .. } => {
                i.connected = false;
                i.gops.clear();
                i.bytes = 0;
                i.last_key = None;
                i.gop_90k = None;
            }
        }
        // under the lock: a subscriber joining now gets either this item in its prebuffer
        // copy or on its receiver, never both, never neither
        let _ = self.tx.send(item);
    }

    /// The prebuffer (oldest first, starting at a key frame; empty when none) and a receiver
    /// of every item pushed after it.
    pub fn subscribe(&self) -> (Vec<Arc<Frame>>, broadcast::Receiver<HubItem>) {
        let i = self.lock();
        let frames = i.gops.iter().flat_map(|g| g.frames.iter().cloned()).collect();
        (frames, self.tx.subscribe())
    }

    /// The current video parameters (after the first frame).
    pub fn params(&self) -> Option<Arc<VideoParams>> {
        self.lock().params.clone()
    }

    /// Bytes held and seconds covered (newest frame minus the oldest key frame).
    pub fn prebuffer_stats(&self) -> (u64, f32) {
        let i = self.lock();
        let span = match (i.gops.front().and_then(|g| g.frames.first()), i.gops.back().and_then(|g| g.frames.last())) {
            (Some(a), Some(b)) => (b.time_90k - a.time_90k) as f32 / TICKS_PER_S as f32,
            _ => 0.0,
        };
        (i.bytes as u64, span)
    }

    /// Live values measured on the prebuffer: connected, bit rate, frame rate, GOP.
    pub fn health(&self) -> StreamHealth {
        let i = self.lock();
        let first = i.gops.front().and_then(|g| g.frames.first());
        let last = i.gops.back().and_then(|g| g.frames.last());
        let n: usize = i.gops.iter().map(|g| g.frames.len()).sum();
        let (mut bitrate, mut fps) = (None, None);
        if let (Some(a), Some(b)) = (first, last)
            && b.time_90k > a.time_90k
            && n > 1
        {
            let span = (b.time_90k - a.time_90k) as f64 / TICKS_PER_S as f64;
            // n frames span n-1 intervals
            fps = Some(((n - 1) as f64 / span) as f32);
            bitrate = Some((i.bytes as f64 * 8.0 / (span * n as f64 / (n - 1) as f64)) as u32);
        }
        StreamHealth { role: self.role, connected: i.connected, bitrate, fps, gop_ms: i.gop_90k.map(|g| (g / 90) as u32) }
    }

    /// Subscribers now (the recorder, live viewers).
    pub fn subscribers(&self) -> usize {
        self.tx.receiver_count()
    }
}

/// Drops whole GOPs from the front while the next GOP alone still covers the pre-roll (its
/// key frame at or before newest − pre-roll), and while over [`PREBUFFER_MAX_BYTES`] (keeping
/// the newest GOP unless it alone is over the limit).
fn trim(i: &mut Inner) {
    let Some(newest) = i.gops.back().and_then(|g| g.frames.last()).map(|f| f.time_90k) else { return };
    while i.gops.len() >= 2 {
        let next_key = i.gops[1].frames[0].time_90k;
        let covered = newest.saturating_sub(next_key) >= i.keep_90k;
        if !covered && i.bytes <= PREBUFFER_MAX_BYTES {
            break;
        }
        if let Some(g) = i.gops.pop_front() {
            i.bytes -= g.bytes;
        }
    }
    // one GOP alone over the limit (a camera that stopped sending key frames): dropped whole,
    // frames are kept again from the next key frame
    if i.bytes > PREBUFFER_MAX_BYTES {
        i.gops.clear();
        i.bytes = 0;
    }
}

/// The RTSP sessions of every recorded stream (package I fills `rtsp.rs`).
#[derive(Default)]
pub struct Ingest {
    hubs: Mutex<HashMap<(u64, StreamRole), Arc<StreamHub>>>,
    sessions: rtsp::Sessions,
}

impl std::fmt::Debug for Ingest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Ingest").field("hubs", &self.hubs.lock().map(|h| h.len()).unwrap_or(0)).finish()
    }
}

impl Ingest {
    /// Starts (or restarts, after a change of the camera, its credentials or its pre-roll)
    /// the session of `camera`'s `role` stream; the hub stays the same across restarts (its
    /// subscribers keep their receiver; they see a [`HubItem::Lost`]). Runs on the current
    /// tokio runtime. A camera without that stream (no `url_path`) gets a hub that stays
    /// empty, and the session reports the error through [`Ingest::error`].
    pub fn start(&self, camera: &Camera, creds: Option<Credentials>, role: StreamRole, prebuffer_s: u32) -> Arc<StreamHub> {
        let hub = {
            let mut hubs = self.hubs.lock().unwrap_or_else(|e| e.into_inner());
            hubs.entry((camera.id, role)).or_insert_with(|| StreamHub::new(camera.id, role, prebuffer_s)).clone()
        };
        hub.set_prebuffer_s(prebuffer_s);
        self.sessions.start(camera, creds, hub.clone());
        hub
    }

    /// Stops every session of the camera and forgets its hubs (subscribers see `Lost`, then
    /// the end of the channel).
    pub fn stop(&self, camera_id: u64) {
        self.sessions.stop(camera_id);
        let gone: Vec<Arc<StreamHub>> = {
            let mut hubs = self.hubs.lock().unwrap_or_else(|e| e.into_inner());
            let keys: Vec<_> = hubs.keys().filter(|(c, _)| *c == camera_id).copied().collect();
            keys.into_iter().filter_map(|k| hubs.remove(&k)).collect()
        };
        for h in gone {
            h.push(HubItem::Lost { at_ms: crate::drivers::now_ms() });
        }
    }

    /// The hub of a running stream.
    pub fn hub(&self, camera_id: u64, role: StreamRole) -> Option<Arc<StreamHub>> {
        self.hubs.lock().unwrap_or_else(|e| e.into_inner()).get(&(camera_id, role)).cloned()
    }

    /// The last error of the camera's session (stream unreachable, refused, unsupported
    /// codec), `None` while it streams.
    pub fn error(&self, camera_id: u64) -> Option<rynas_api_types::surveillance::CameraError> {
        self.sessions.error(camera_id)
    }

    /// The daemon's stop: every session sends TEARDOWN and closes, waiting at most `wait`.
    pub async fn shutdown(&self, wait: Duration) {
        self.sessions.shutdown(wait).await;
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use bytes::Bytes;
    use rynas_api_types::surveillance::VideoCodec;

    pub(crate) fn params() -> Arc<VideoParams> {
        Arc::new(VideoParams { codec: VideoCodec::H264, record: Bytes::new(), width: 1280, height: 720, rfc6381: "avc1.64001f".into() })
    }

    /// A frame at second `s` (+ `n` 25 fps frames), key every `gop` frames.
    pub(crate) fn frame(p: &Arc<VideoParams>, base: u64, n: u64, gop: u64) -> Arc<Frame> {
        Arc::new(Frame { time_90k: base + n * 3600, key: n.is_multiple_of(gop), data: Bytes::from(vec![0u8; 1000]), params: p.clone() })
    }

    #[test]
    fn the_prebuffer_keeps_whole_gops_covering_the_pre_roll() {
        let p = params();
        let hub = StreamHub::new(1, StreamRole::Main, 5);
        // 25 fps, GOP 2 s (50 frames), 20 s of video
        for n in 0..500 {
            hub.push(HubItem::Frame(frame(&p, 1_000_000, n, 50)));
        }
        let (frames, _rx) = hub.subscribe();
        assert!(frames[0].key, "starts at a key frame");
        let newest = frames.last().unwrap().time_90k;
        let span = newest - frames[0].time_90k;
        assert!(span >= 5 * TICKS_PER_S, "covers the pre-roll: {span}");
        let keep = u64::from(5 + PREBUFFER_SLACK_S) * TICKS_PER_S;
        assert!(span >= keep && span < keep + 2 * TICKS_PER_S + 3600, "pre-roll + slack + at most one GOP: {span}");
        let h = hub.health();
        assert_eq!(h.gop_ms, Some(2000));
        assert!(h.fps.is_some_and(|f| (f - 25.0).abs() < 0.1), "{h:?}");
        assert!(h.bitrate.is_some_and(|b| (b as i64 - 200_000).abs() < 2000), "{h:?}");
    }

    #[test]
    fn a_subscriber_misses_nothing_and_a_loss_empties_the_prebuffer() {
        let p = params();
        let hub = StreamHub::new(1, StreamRole::Main, 2);
        // before the first key frame: sent, not kept
        hub.push(HubItem::Frame(frame(&p, 0, 1, 50)));
        assert!(hub.subscribe().0.is_empty());
        for n in 50..120 {
            hub.push(HubItem::Frame(frame(&p, 0, n, 50)));
        }
        let (frames, mut rx) = hub.subscribe();
        let last = frames.last().unwrap().time_90k;
        hub.push(HubItem::Frame(frame(&p, 0, 120, 50)));
        match rx.try_recv().unwrap() {
            HubItem::Frame(f) => assert_eq!(f.time_90k, last + 3600),
            other => panic!("{other:?}"),
        }
        hub.push(HubItem::Lost { at_ms: 1 });
        assert!(matches!(rx.try_recv().unwrap(), HubItem::Lost { .. }));
        assert!(hub.subscribe().0.is_empty() && !hub.health().connected);
        hub.set_prebuffer_s(0);
        for n in 200..300 {
            hub.push(HubItem::Frame(frame(&p, 0, n, 50)));
        }
        let (frames, _) = hub.subscribe();
        let most = (PREBUFFER_SLACK_S as usize * 25).div_ceil(50) * 50 + 50;
        assert!(frames.len() <= most && frames[0].key, "pre-roll 0 keeps the slack and the current GOP: {}", frames.len());
    }

    #[test]
    fn a_stream_without_key_frames_never_grows_the_prebuffer_past_its_limit() {
        let p = params();
        let hub = StreamHub::new(1, StreamRole::Main, 5);
        let big = |n: u64, key: bool| Arc::new(Frame { time_90k: n * 3600, key, data: Bytes::from(vec![0u8; 1 << 20]), params: p.clone() });
        hub.push(HubItem::Frame(big(0, true)));
        for n in 1..100 {
            hub.push(HubItem::Frame(big(n, false)));
            assert!(hub.prebuffer_stats().0 <= PREBUFFER_MAX_BYTES as u64, "frame {n}");
        }
        // kept again from the next key frame
        hub.push(HubItem::Frame(big(100, true)));
        let (frames, _) = hub.subscribe();
        assert!(frames.len() == 1 && frames[0].key);
    }
}
