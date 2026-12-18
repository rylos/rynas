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
//!
//! V3 (live, `docs/surveillance/v3-work-packages.md`): a camera's RTSP session per stream is
//! **shared** by the recorder and every live viewer (cheap cameras allow few sessions). A
//! viewer holds a [`Lease`] ([`Ingest::watch`]): the session of a stream nobody records starts
//! with its first viewer and stops [`LIVE_LINGER`] after its last one left (a grid ↔ single
//! switch or a page reload reuses it); no viewer and no recording → no session, no work.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rynas_api_types::surveillance::{Camera, StreamHealth, StreamRole};
use tokio::sync::{broadcast, watch};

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

/// How long the session of a stream nobody records stays up after its last viewer left: a
/// switch between grid and single view, a reload or a phone's HLS player pausing reuse it.
pub const LIVE_LINGER: Duration = Duration::from_secs(10);

type Key = (u64, StreamRole);

/// One camera's live state: bumped at [`Ingest::stop`] so leases from before it are not
/// counted again, and the signal that ends them.
struct CamHold {
    epoch: u64,
    ended: watch::Sender<bool>,
}

/// Who holds which stream: the recorder ([`Ingest::start`]) and viewers ([`Ingest::watch`]).
#[derive(Default)]
struct Holds {
    recorded: HashSet<Key>,
    viewers: HashMap<Key, usize>,
    /// A stream waiting out [`LIVE_LINGER`] and the token its timer checks.
    lingers: HashMap<Key, u64>,
    cams: HashMap<u64, CamHold>,
    next: u64,
}

/// The RTSP sessions of every recorded or watched stream (package I fills `rtsp.rs`).
#[derive(Default)]
pub struct Ingest {
    hubs: Mutex<HashMap<(u64, StreamRole), Arc<StreamHub>>>,
    sessions: rtsp::Sessions,
    holds: Mutex<Holds>,
}

impl std::fmt::Debug for Ingest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Ingest").field("hubs", &self.hubs.lock().map(|h| h.len()).unwrap_or(0)).finish()
    }
}

/// A live viewer's hold on a camera stream ([`Ingest::watch`]): the session runs while one
/// exists (or the stream is recorded). Dropping it lets the session go after [`LIVE_LINGER`].
pub struct Lease {
    ingest: Arc<Ingest>,
    key: Key,
    epoch: u64,
    /// The stream: [`StreamHub::subscribe`] for the prebuffer and the frames after it.
    pub hub: Arc<StreamHub>,
    ended: watch::Receiver<bool>,
}

impl std::fmt::Debug for Lease {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Lease").field("key", &self.key).finish_non_exhaustive()
    }
}

impl Lease {
    /// Resolves once the camera's streams were stopped for good (camera disabled or deleted,
    /// daemon stopping): the viewer must end; its hub gets no more frames.
    pub async fn ended(&mut self) {
        let _ = self.ended.wait_for(|e| *e).await;
    }

    /// Whether [`Lease::ended`] would resolve now.
    pub fn is_ended(&self) -> bool {
        *self.ended.borrow() || self.ended.has_changed().is_err()
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        self.ingest.unwatch(self.key, self.epoch);
    }
}

impl Ingest {
    fn holds(&self) -> std::sync::MutexGuard<'_, Holds> {
        self.holds.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn hub_or_new(&self, key: Key, prebuffer_s: u32) -> Arc<StreamHub> {
        let mut hubs = self.hubs.lock().unwrap_or_else(|e| e.into_inner());
        hubs.entry(key).or_insert_with(|| StreamHub::new(key.0, key.1, prebuffer_s)).clone()
    }

    /// Ends one stream's session and forgets its hub (its subscribers see `Lost`).
    fn stop_key(&self, key: Key) {
        self.sessions.stop_role(key);
        let gone = self.hubs.lock().unwrap_or_else(|e| e.into_inner()).remove(&key);
        if let Some(h) = gone {
            h.push(HubItem::Lost { at_ms: crate::drivers::now_ms() });
        }
    }

    /// Starts (or restarts, after a change of the camera, its credentials or its pre-roll)
    /// the session of `camera`'s `role` stream **for the recorder**; the hub stays the same
    /// across restarts (its subscribers keep their receiver; they see a [`HubItem::Lost`]).
    /// Runs on the current tokio runtime. A camera without that stream (no `url_path`) gets a
    /// hub that stays empty, and the session reports the error through [`Ingest::error`].
    /// Live viewers of the same stream share the session.
    pub fn start(&self, camera: &Camera, creds: Option<Credentials>, role: StreamRole, prebuffer_s: u32) -> Arc<StreamHub> {
        let key = (camera.id, role);
        {
            let mut h = self.holds();
            h.recorded.insert(key);
            h.lingers.remove(&key);
        }
        let hub = self.hub_or_new(key, prebuffer_s);
        hub.set_prebuffer_s(prebuffer_s);
        self.sessions.start(camera, creds, hub.clone());
        hub
    }

    /// The recorder no longer records `role` of camera `camera_id` (mode off, another stream
    /// recorded): the session stops now unless viewers hold it (then it lives on for them,
    /// with a live-only prebuffer).
    pub fn unrecord(&self, camera_id: u64, role: StreamRole) {
        let key = (camera_id, role);
        let mut h = self.holds();
        h.recorded.remove(&key);
        if !h.viewers.contains_key(&key) {
            // under the holds: a viewer arriving now waits and then starts a fresh session,
            // it never gets the hub being stopped
            h.lingers.remove(&key);
            self.stop_key(key);
        } else if let Some(hub) = self.hub(camera_id, role) {
            hub.set_prebuffer_s(0);
        }
    }

    /// A live viewer for `camera`'s `role` stream: starts its session unless it runs (shared
    /// with the recorder and other viewers). The camera must be enabled (the caller checks).
    pub fn watch(self: &Arc<Self>, camera: &Camera, creds: Option<Credentials>, role: StreamRole) -> Lease {
        let key = (camera.id, role);
        let (epoch, ended) = {
            let mut h = self.holds();
            h.lingers.remove(&key);
            *h.viewers.entry(key).or_default() += 1;
            let c = h.cams.entry(camera.id).or_insert_with(|| CamHold { epoch: 0, ended: watch::channel(false).0 });
            (c.epoch, c.ended.subscribe())
        };
        // a stream nobody records keeps only what a viewer starts from (the newest GOP)
        let hub = self.hub_or_new(key, 0);
        self.sessions.start(camera, creds, hub.clone());
        Lease { ingest: self.clone(), key, epoch, hub, ended }
    }

    fn unwatch(self: &Arc<Self>, key: Key, epoch: u64) {
        let token = {
            let mut h = self.holds();
            if h.cams.get(&key.0).is_none_or(|c| c.epoch != epoch) {
                return;
            }
            let Some(n) = h.viewers.get_mut(&key) else { return };
            *n -= 1;
            if *n > 0 {
                return;
            }
            h.viewers.remove(&key);
            if h.recorded.contains(&key) {
                return;
            }
            h.next += 1;
            let t = h.next;
            h.lingers.insert(key, t);
            t
        };
        let Ok(rt) = tokio::runtime::Handle::try_current() else {
            self.linger_end(key, token);
            return;
        };
        let me = self.clone();
        rt.spawn(async move {
            tokio::time::sleep(LIVE_LINGER).await;
            me.linger_end(key, token);
        });
    }

    fn linger_end(&self, key: Key, token: u64) {
        let mut h = self.holds();
        if h.lingers.get(&key) != Some(&token) || h.viewers.contains_key(&key) || h.recorded.contains(&key) {
            return;
        }
        h.lingers.remove(&key);
        // stopped under the holds: a viewer or the recorder arriving meanwhile waits for it
        // and then gets a fresh hub and session, never the one going away
        self.stop_key(key);
    }

    /// After a change of the camera or its credentials: the sessions viewers hold (and nobody
    /// records) restart with the new address or login; the recorded one is restarted by
    /// [`Ingest::start`].
    pub fn refresh(&self, camera: &Camera, creds: Option<Credentials>) {
        let keys: Vec<Key> = {
            let h = self.holds();
            [StreamRole::Main, StreamRole::Sub]
                .into_iter()
                .map(|r| (camera.id, r))
                .filter(|k| !h.recorded.contains(k) && (h.viewers.contains_key(k) || h.lingers.contains_key(k)))
                .collect()
        };
        for k in keys {
            if let Some(hub) = self.hub(k.0, k.1) {
                self.sessions.start(camera, creds.clone(), hub);
            }
        }
    }

    /// Live viewers of the camera now (both streams).
    pub fn viewers(&self, camera_id: u64) -> u32 {
        self.holds().viewers.iter().filter(|(k, _)| k.0 == camera_id).map(|(_, n)| *n as u32).sum()
    }

    /// Stops every session of the camera and forgets its hubs (subscribers see `Lost`, then
    /// the end of the channel); live viewers' leases end ([`Lease::ended`]).
    pub fn stop(&self, camera_id: u64) {
        // the holds stay locked until the hubs are gone: a viewer arriving meanwhile gets a
        // fresh hub, never one being stopped
        let mut h = self.holds();
        h.recorded.retain(|k| k.0 != camera_id);
        h.viewers.retain(|k, _| k.0 != camera_id);
        h.lingers.retain(|k, _| k.0 != camera_id);
        if let Some(c) = h.cams.get_mut(&camera_id) {
            c.epoch += 1;
            let _ = c.ended.send(true);
            // later viewers get a fresh signal
            c.ended = watch::channel(false).0;
        }
        self.sessions.stop(camera_id);
        let gone: Vec<Arc<StreamHub>> = {
            let mut hubs = self.hubs.lock().unwrap_or_else(|e| e.into_inner());
            let keys: Vec<_> = hubs.keys().filter(|(c, _)| *c == camera_id).copied().collect();
            keys.into_iter().filter_map(|k| hubs.remove(&k)).collect()
        };
        for hub in gone {
            hub.push(HubItem::Lost { at_ms: crate::drivers::now_ms() });
        }
        drop(h);
    }

    /// The hub of a running stream.
    pub fn hub(&self, camera_id: u64, role: StreamRole) -> Option<Arc<StreamHub>> {
        self.hubs.lock().unwrap_or_else(|e| e.into_inner()).get(&(camera_id, role)).cloned()
    }

    /// Whether camera `camera_id`'s video arrives: `None` when no stream of it runs (nothing
    /// records or watches it), else whether one of its streams is connected (the automatic
    /// restart's "video missing", `crate::restart`).
    pub fn video(&self, camera_id: u64) -> Option<bool> {
        let hubs = self.hubs.lock().unwrap_or_else(|e| e.into_inner());
        let mut it = hubs.iter().filter(|(k, _)| k.0 == camera_id).peekable();
        it.peek()?;
        Some(it.any(|(_, h)| h.health().connected))
    }

    /// What is told the camera id when a stream's connection fails (refused, unreachable);
    /// set once by the pipeline.
    pub fn on_connect_failure(&self, f: rtsp::ConnectFailed) {
        self.sessions.on_connect_failure(f);
    }

    /// The last error of the camera's session (stream unreachable, refused, unsupported
    /// codec), `None` while it streams.
    pub fn error(&self, camera_id: u64) -> Option<rynas_api_types::surveillance::CameraError> {
        self.sessions.error(camera_id)
    }

    /// The last error of one stream's session.
    pub fn stream_error(&self, camera_id: u64, role: StreamRole) -> Option<rynas_api_types::surveillance::CameraError> {
        self.sessions.role_error((camera_id, role))
    }

    /// The daemon's stop: every session sends TEARDOWN and closes, waiting at most `wait`;
    /// live viewers' leases end.
    pub async fn shutdown(&self, wait: Duration) {
        {
            let mut h = self.holds();
            for c in h.cams.values_mut() {
                c.epoch += 1;
                let _ = c.ended.send(true);
            }
        }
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

    // V3: leases. A camera without stream paths: the sessions fail at once (no network), the
    // hubs and holds behave as with a real camera.
    #[tokio::test(start_paused = true)]
    async fn viewers_share_a_stream_that_goes_after_the_last_one() {
        let ing = Arc::new(Ingest::default());
        let cam = Camera { id: 3, enabled: true, ..Default::default() };
        let a = ing.watch(&cam, None, StreamRole::Sub);
        let b = ing.watch(&cam, None, StreamRole::Sub);
        assert!(Arc::ptr_eq(&a.hub, &b.hub));
        assert_eq!(ing.viewers(3), 2);
        let first = a.hub.clone();
        drop((a, b));
        assert_eq!(ing.viewers(3), 0);
        assert!(ing.hub(3, StreamRole::Sub).is_some(), "kept for the linger");
        // back within the linger: the same stream
        tokio::time::sleep(LIVE_LINGER / 2).await;
        let c = ing.watch(&cam, None, StreamRole::Sub);
        assert!(Arc::ptr_eq(&c.hub, &first));
        drop(c);
        tokio::time::sleep(LIVE_LINGER + Duration::from_secs(1)).await;
        assert!(ing.hub(3, StreamRole::Sub).is_none(), "gone after the linger");

        // a recorded stream stays when its viewers leave, and is shared with them
        let rec = ing.start(&cam, None, StreamRole::Main, 5);
        let v = ing.watch(&cam, None, StreamRole::Main);
        assert!(Arc::ptr_eq(&v.hub, &rec));
        drop(v);
        tokio::time::sleep(LIVE_LINGER * 2).await;
        assert!(ing.hub(3, StreamRole::Main).is_some());
        // no longer recorded while watched: stays for the viewer, then goes
        let v = ing.watch(&cam, None, StreamRole::Main);
        ing.unrecord(3, StreamRole::Main);
        assert!(ing.hub(3, StreamRole::Main).is_some());
        drop(v);
        tokio::time::sleep(LIVE_LINGER + Duration::from_secs(1)).await;
        assert!(ing.hub(3, StreamRole::Main).is_none());
        // not recorded and not watched: goes at once
        ing.start(&cam, None, StreamRole::Main, 5);
        ing.unrecord(3, StreamRole::Main);
        assert!(ing.hub(3, StreamRole::Main).is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn stopping_a_camera_ends_its_viewers() {
        let ing = Arc::new(Ingest::default());
        let cam = Camera { id: 4, enabled: true, ..Default::default() };
        let mut w = ing.watch(&cam, None, StreamRole::Sub);
        assert!(!w.is_ended());
        ing.stop(4);
        assert!(w.is_ended());
        w.ended().await;
        assert_eq!(ing.viewers(4), 0);
        // a new viewer after the stop counts once, and the old lease's drop does not touch it
        let n = ing.watch(&cam, None, StreamRole::Sub);
        drop(w);
        assert_eq!(ing.viewers(4), 1);
        assert!(!n.is_ended());
    }
}
