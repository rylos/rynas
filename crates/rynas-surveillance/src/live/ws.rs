//! MSE over WebSocket (package W, `docs/surveillance/v3-work-packages.md` "Live WebSocket"):
//! `GET cameras/{id}/live?stream&codecs` (right `live`).
//!
//! Per viewer: one task reads the hub (frames, losses), the client (close) and a ping timer and
//! turns frames into fMP4 fragments ([`Timeline`]); a writer task sends them through a queue
//! bounded by bytes ([`Queue`]). The reader measures how far the writer is behind (newest frame
//! received − last frame written): a client that cannot keep up gets [`LiveMsg::Drop`] and
//! resumes at the next key frame (`Feed::check`). Nothing touches a disk.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Path, State};
use axum::http::{HeaderMap, Uri};
use axum::response::Response;
use axum::routing::get;
use futures_util::stream::{SplitSink, SplitStream};
use futures_util::{SinkExt, StreamExt};
use rynas_api_types::surveillance::{Camera, LIVE_WS, LiveErrorCode, LiveFallback, LiveClientMsg, LiveHello, LiveMsg, StreamRole, VideoCodec};
use tokio::sync::{Notify, broadcast};

use crate::ingest::HubItem;
use crate::media::{Frame, TICKS_PER_MS, TICKS_PER_S, VideoParams, ticks_to_ms};
use crate::server::{Ctx, Fail, user_of};

/// A WebSocket ping (and a new check of the viewer's right) this often.
const PING_EVERY: Duration = Duration::from_secs(20);
/// Longest wait for the first key frame when the prebuffer is empty.
const FIRST_WAIT: Duration = Duration::from_secs(10);
/// Longest time one message may take to go out: a client that cannot take it is closed.
const SEND_WAIT: Duration = Duration::from_secs(10);
/// Lag (newest frame received − last frame written) beyond which frames are dropped: 1.5 s.
const LAG_MAX_90K: u64 = 3 * TICKS_PER_S / 2;
/// After a drop, an acknowledging client gets frames again (at a key frame) once less than
/// this (written − acknowledged) is in flight: 1 s.
const RESUME_LAG_90K: u64 = TICKS_PER_S;
/// After a drop, a client whose acknowledgements stopped moving is resumed anyway once key
/// frames were held back this long (it acknowledges only what it receives: a client that
/// sends its last acknowledgement before the last fragment of a burst would otherwise wait
/// forever; found on the bench).
const RESUME_HOLD_MAX_90K: u64 = 3 * TICKS_PER_S;
/// Largest client text message read (an acknowledgement is a few bytes).
const CLIENT_TEXT_MAX: usize = 256;
/// Bytes queued beyond which frames are dropped.
const QUEUE_MAX: usize = 8 << 20;
/// Longest frame duration taken as is (a longer or zero gap uses the last good one).
const DURATION_MAX_90K: u64 = 10 * TICKS_PER_S;
/// Frame duration before one is measured (25 fps).
const DURATION_DEFAULT: u32 = 3600;
/// Largest message taken from the client (it sends nothing but control frames).
const CLIENT_MAX: usize = 64 << 10;

/// The live WebSocket route.
pub(crate) fn routes() -> Router<Ctx> {
    Router::new().route(&crate::api::path(LIVE_WS), get(live))
}

// --- the request ------------------------------------------------------------------------------

/// What the client asked: the stream (default `sub`) and the codecs it plays (default `h264`).
#[derive(Debug, Clone, PartialEq, Eq)]
struct Ask {
    stream: StreamRole,
    codecs: Vec<VideoCodec>,
}

impl Ask {
    /// From the query string (unknown keys and values are ignored).
    fn of(uri: &Uri) -> Self {
        let mut a = Self { stream: StreamRole::Sub, codecs: vec![VideoCodec::H264] };
        for (k, v) in uri.query().unwrap_or("").split('&').filter_map(|kv| kv.split_once('=')) {
            match k {
                "stream" => match v {
                    "main" => a.stream = StreamRole::Main,
                    "sub" => a.stream = StreamRole::Sub,
                    _ => {}
                },
                "codecs" => {
                    a.codecs = v
                        .replace("%2C", ",")
                        .replace("%2c", ",")
                        .split(',')
                        .filter_map(|c| match c.trim().to_ascii_lowercase().as_str() {
                            "h264" => Some(VideoCodec::H264),
                            "h265" => Some(VideoCodec::H265),
                            _ => None,
                        })
                        .collect();
                }
                _ => {}
            }
        }
        a
    }
}

fn other(r: StreamRole) -> StreamRole {
    match r {
        StreamRole::Main => StreamRole::Sub,
        StreamRole::Sub => StreamRole::Main,
    }
}

fn role_name(r: StreamRole) -> &'static str {
    match r {
        StreamRole::Main => "main",
        StreamRole::Sub => "sub",
    }
}

/// What is known of one stream of the camera.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Known {
    /// The camera has it (`live::has_stream`).
    has: bool,
    /// The running hub's codec, else the configured one (`Unknown`: tried).
    codec: VideoCodec,
}

/// Which stream a viewer gets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Choice {
    Serve(StreamRole, Option<LiveFallback>),
    /// No stream has a codec the client plays.
    Unsupported,
    /// The camera has no stream at all.
    NoStream,
}

/// The stream choice (spec point 2): the asked one when it exists and its codec plays (an
/// unknown codec is tried), else the other one (`missing` / `codec`), else none.
fn choose(asked: StreamRole, codecs: &[VideoCodec], known: impl Fn(StreamRole) -> Known) -> Choice {
    let plays = |k: Known| k.has && (k.codec == VideoCodec::Unknown || codecs.contains(&k.codec));
    let (a, o) = (known(asked), known(other(asked)));
    if !a.has && !o.has {
        return Choice::NoStream;
    }
    if plays(a) {
        return Choice::Serve(asked, None);
    }
    if plays(o) {
        return Choice::Serve(other(asked), Some(if a.has { LiveFallback::Codec } else { LiveFallback::Missing }));
    }
    Choice::Unsupported
}

/// What is known of `camera`'s `role` stream now.
fn known(ctx: &Ctx, camera: &Camera, role: StreamRole) -> Known {
    let running = ctx.pipeline.ingest.hub(camera.id, role).and_then(|h| h.params()).map(|p| p.codec);
    Known { has: super::has_stream(camera, role), codec: running.unwrap_or_else(|| super::configured_codec(camera, role)) }
}

// --- the timeline -----------------------------------------------------------------------------

/// What the viewer sends, in order.
#[derive(Debug)]
enum Out {
    Msg(LiveMsg),
    Init(Vec<u8>),
    /// One frame's fragment and the frame's time.
    Fragment { data: Vec<u8>, time_90k: u64 },
}

/// Why a viewer cannot go on with its stream.
#[derive(Debug, PartialEq)]
enum Stop {
    /// The stream's frames have a codec the client does not play.
    Codec(VideoCodec),
    /// The parameters or a frame cannot be put in fMP4.
    Broken(String),
}

/// Same parameters (the same `Arc`, or equal contents).
fn same(a: &Arc<VideoParams>, b: &Arc<VideoParams>) -> bool {
    Arc::ptr_eq(a, b) || **a == **b
}

/// Frames → `Hello`, init segment, one fragment per frame (spec points 4–7). A frame goes out
/// when the next one arrives (its duration is the time to it).
struct Timeline {
    camera_id: u64,
    stream: StreamRole,
    fallback: Option<LiveFallback>,
    codecs: Vec<VideoCodec>,
    /// The parameters of the current timeline; `None` until a key frame starts one.
    params: Option<Arc<VideoParams>>,
    /// Decode time 0 of the timeline (Unix 90 kHz).
    origin: u64,
    /// The newest frame, waiting for its duration.
    pending: Option<Arc<Frame>>,
    seq: u32,
    last_dur: u32,
    /// After a drop: frames are skipped until the next key frame.
    skipping: bool,
    /// `Hello`s sent.
    hellos: u32,
}

impl Timeline {
    fn new(camera_id: u64, stream: StreamRole, fallback: Option<LiveFallback>, codecs: Vec<VideoCodec>) -> Self {
        Self { camera_id, stream, fallback, codecs, params: None, origin: 0, pending: None, seq: 1, last_dur: DURATION_DEFAULT, skipping: false, hellos: 0 }
    }

    /// Frames are flowing to the client (a timeline runs, nothing skipped).
    fn running(&self) -> bool {
        self.params.is_some() && !self.skipping
    }

    /// The prebuffer: the frames from its newest key frame on.
    fn start(&mut self, pre: &[Arc<Frame>], out: &mut Vec<Out>) -> Result<(), Stop> {
        let Some(k) = pre.iter().rposition(|f| f.key) else { return Ok(()) };
        for f in &pre[k..] {
            self.frame(f, out)?;
        }
        Ok(())
    }

    fn frame(&mut self, f: &Arc<Frame>, out: &mut Vec<Out>) -> Result<(), Stop> {
        if self.skipping {
            if !f.key {
                return Ok(());
            }
            self.skipping = false;
            if self.params.as_ref().is_some_and(|p| same(p, &f.params)) {
                // same origin and sequence: the client sees a gap
                self.pending = Some(f.clone());
                return Ok(());
            }
        }
        let new = match &self.params {
            None if !f.key => return Ok(()),
            None => true,
            Some(p) => f.key && !same(p, &f.params),
        };
        if new {
            self.flush(out)?;
            return self.hello(f, out);
        }
        if let Some(p) = self.pending.take() {
            let d = self.duration(p.time_90k, f.time_90k);
            self.emit(&p, d, out)?;
        }
        self.pending = Some(f.clone());
        Ok(())
    }

    /// The time from `from` to `to`, or the last good duration for a 0 or huge gap.
    fn duration(&mut self, from: u64, to: u64) -> u32 {
        let d = to.saturating_sub(from);
        if (1..=DURATION_MAX_90K).contains(&d) {
            self.last_dur = d as u32;
        }
        self.last_dur
    }

    /// Sends the pending frame with the last good duration.
    fn flush(&mut self, out: &mut Vec<Out>) -> Result<(), Stop> {
        if let Some(p) = self.pending.take() {
            let d = self.last_dur;
            self.emit(&p, d, out)?;
        }
        Ok(())
    }

    fn hello(&mut self, f: &Arc<Frame>, out: &mut Vec<Out>) -> Result<(), Stop> {
        let p = &f.params;
        if !self.codecs.contains(&p.codec) {
            return Err(Stop::Codec(p.codec));
        }
        let (init, mime) = super::init_segment(p).map_err(Stop::Broken)?;
        out.push(Out::Msg(LiveMsg::Hello(LiveHello {
            camera_id: self.camera_id,
            stream: self.stream,
            fallback: self.fallback,
            codec: p.codec,
            mime,
            width: p.width,
            height: p.height,
            start_ms: ticks_to_ms(f.time_90k),
        })));
        out.push(Out::Init(init));
        self.params = Some(p.clone());
        self.origin = f.time_90k;
        self.seq = 1;
        self.last_dur = DURATION_DEFAULT;
        self.hellos += 1;
        self.pending = Some(f.clone());
        Ok(())
    }

    fn emit(&mut self, f: &Frame, dur: u32, out: &mut Vec<Out>) -> Result<(), Stop> {
        let data = super::fragment(self.seq, self.origin, &[(f, dur)]).map_err(Stop::Broken)?;
        self.seq = self.seq.wrapping_add(1);
        out.push(Out::Fragment { data, time_90k: f.time_90k });
        Ok(())
    }

    /// The camera's stream dropped: `Lost`, then a new timeline at the next key frame.
    fn lost(&mut self, out: &mut Vec<Out>) -> Result<(), Stop> {
        self.flush(out)?;
        self.params = None;
        self.skipping = false;
        out.push(Out::Msg(LiveMsg::Lost));
        Ok(())
    }

    /// The client fell behind: `Drop`, frames skipped until the next key frame.
    fn drop_frames(&mut self, skipped_ms: u64, out: &mut Vec<Out>) {
        self.pending = None;
        self.skipping = true;
        out.push(Out::Msg(LiveMsg::Drop { skipped_ms }));
    }
}

// --- the queue to the writer ------------------------------------------------------------------

/// One message for the client; `time_90k` for a frame's fragment.
struct Item {
    msg: Message,
    len: usize,
    time_90k: Option<u64>,
}

impl Item {
    fn of(o: Out) -> Self {
        match o {
            Out::Msg(m) => {
                let s = serde_json::to_string(&m).unwrap_or_default();
                Self { len: s.len(), msg: Message::Text(s.into()), time_90k: None }
            }
            Out::Init(b) => Self { len: b.len(), msg: Message::Binary(b.into()), time_90k: None },
            Out::Fragment { data, time_90k } => Self { len: data.len(), msg: Message::Binary(data.into()), time_90k: Some(time_90k) },
        }
    }
}

#[derive(Default)]
struct QueueState {
    items: VecDeque<Item>,
    bytes: usize,
    /// No more items: the writer sends what is left, then the close.
    closed: bool,
    /// The writer ended (client gone or too slow).
    gone: bool,
}

/// The messages waiting for the writer, bounded by the drop rule ([`QUEUE_MAX`]).
#[derive(Default)]
struct Queue {
    state: Mutex<QueueState>,
    ready: Notify,
    gone: Notify,
}

impl Queue {
    fn lock(&self) -> std::sync::MutexGuard<'_, QueueState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn push(&self, it: Item) {
        {
            let mut s = self.lock();
            if s.closed || s.gone {
                return;
            }
            s.bytes += it.len;
            s.items.push_back(it);
        }
        self.ready.notify_one();
    }

    fn bytes(&self) -> usize {
        self.lock().bytes
    }

    /// Empties the queue of frames (a `Hello` and its init stay).
    fn clear_fragments(&self) {
        let mut s = self.lock();
        s.items.retain(|i| i.time_90k.is_none());
        s.bytes = s.items.iter().map(|i| i.len).sum();
    }

    fn try_pop(&self) -> Option<Item> {
        let mut s = self.lock();
        let it = s.items.pop_front()?;
        s.bytes -= it.len;
        Some(it)
    }

    /// The next item; `None` once closed and empty.
    async fn pop(&self) -> Option<Item> {
        loop {
            if let Some(it) = self.try_pop() {
                return Some(it);
            }
            if self.lock().closed {
                return None;
            }
            self.ready.notified().await;
        }
    }

    fn close(&self) {
        self.lock().closed = true;
        self.ready.notify_one();
    }

    /// The writer ended: nothing more is kept.
    fn set_gone(&self) {
        {
            let mut s = self.lock();
            s.gone = true;
            s.items.clear();
            s.bytes = 0;
        }
        self.gone.notify_one();
    }

    /// Resolves once the writer ended.
    async fn gone(&self) {
        loop {
            if self.lock().gone {
                return;
            }
            self.gone.notified().await;
        }
    }
}

/// The writer task: sends the queue's items; records the newest frame time written.
async fn write(mut sink: SplitSink<WebSocket, Message>, queue: Arc<Queue>, written: Arc<AtomicU64>) {
    while let Some(it) = queue.pop().await {
        match tokio::time::timeout(SEND_WAIT, sink.send(it.msg)).await {
            Ok(Ok(())) => {
                if let Some(t) = it.time_90k {
                    written.fetch_max(t, Ordering::SeqCst);
                }
            }
            // the client went away, or could not take one message in SEND_WAIT
            _ => {
                queue.set_gone();
                return;
            }
        }
    }
    let _ = tokio::time::timeout(SEND_WAIT, sink.send(Message::Close(None))).await;
    queue.set_gone();
}

// --- the reader's side ------------------------------------------------------------------------

struct Feed {
    tl: Timeline,
    queue: Arc<Queue>,
    /// The newest frame time the writer handed to the socket.
    written: Arc<AtomicU64>,
    /// The newest frame time received from the hub.
    newest: u64,
    /// The newest frame time the client acknowledged (`LiveClientMsg::Ack`), once it did.
    acked: Option<u64>,
    /// After a drop, the first key frame held back while the client still had more than
    /// [`RESUME_LAG_90K`] in flight.
    held_from: Option<u64>,
    /// Milliseconds held back that way, counted into the next drop.
    held_ms: u64,
    /// Acknowledgements below this count as this (the newest frame at the last `Hello` or
    /// resume).
    ack_floor: u64,
}

impl Feed {
    fn new(tl: Timeline, queue: Arc<Queue>, written: Arc<AtomicU64>) -> Self {
        Self { tl, queue, written, newest: 0, acked: None, held_from: None, held_ms: 0, ack_floor: 0 }
    }

    fn send(&self, out: Vec<Out>) {
        for o in out {
            self.queue.push(Item::of(o));
        }
    }

    /// Runs `f` on the timeline; a new `Hello` or the resume after a drop counts as written
    /// (and acknowledged) up to the newest frame (the prebuffer's burst is no lag).
    fn run(&mut self, f: impl FnOnce(&mut Timeline, &mut Vec<Out>) -> Result<(), Stop>) -> Result<(), Stop> {
        let (hellos, skipping) = (self.tl.hellos, self.tl.skipping);
        let mut out = Vec::new();
        let r = f(&mut self.tl, &mut out);
        self.send(out);
        r?;
        if self.tl.hellos != hellos || (skipping && !self.tl.skipping) {
            self.written.store(self.newest, Ordering::SeqCst);
            if self.acked.is_some() {
                self.acked = Some(self.newest);
            }
            // acknowledgements of the burst (or of what was in flight) count from here: the
            // first ack of a new socket names the burst's key frame, up to a GOP before its
            // newest frame, which is no lag
            self.ack_floor = self.newest;
        }
        self.check(None);
        Ok(())
    }

    fn start(&mut self, pre: &[Arc<Frame>]) -> Result<(), Stop> {
        self.newest = pre.iter().map(|f| f.time_90k).max().unwrap_or(0);
        self.run(|tl, out| tl.start(pre, out))
    }

    fn frame(&mut self, f: &Arc<Frame>) -> Result<(), Stop> {
        self.newest = self.newest.max(f.time_90k);
        if self.tl.skipping && f.key {
            // a client that acknowledges resumes only once what was sent before the drop
            // has reached it; until then whole GOPs are skipped
            let in_flight = self.acked.map(|a| self.written.load(Ordering::SeqCst).saturating_sub(a));
            let held_long = self.held_from.is_some_and(|h| f.time_90k.saturating_sub(h) >= RESUME_HOLD_MAX_90K);
            if in_flight.is_some_and(|l| l >= RESUME_LAG_90K) && !held_long {
                self.held_from.get_or_insert(f.time_90k);
                return Ok(());
            }
            if let Some(h) = self.held_from.take() {
                self.held_ms += f.time_90k.saturating_sub(h) / TICKS_PER_MS;
            }
        }
        self.run(|tl, out| tl.frame(f, out))
    }

    fn lost(&mut self) -> Result<(), Stop> {
        let mut out = Vec::new();
        let r = self.tl.lost(&mut out);
        self.send(out);
        self.held_from = None;
        // the times may go back from here (the NAS clock was set back): no lag would show
        // until they passed the old ones
        self.newest = 0;
        r
    }

    /// The client received the current timeline up to decode time `t_ms`.
    fn ack(&mut self, t_ms: u64) {
        if self.tl.params.is_none() {
            return;
        }
        let t = self.tl.origin.saturating_add(t_ms.saturating_mul(TICKS_PER_MS)).max(self.ack_floor).min(self.newest);
        self.acked = Some(self.acked.map_or(t, |a| a.max(t)));
    }

    /// `missed` items lost on the hub's receiver (`Lagged`), or `None`: drops when the client
    /// is more than [`LAG_MAX_90K`] behind (by its acknowledgements once it sent one, else by
    /// the writes), the queue over [`QUEUE_MAX`], or items were missed.
    fn check(&mut self, missed: Option<u64>) {
        if !self.tl.running() {
            // waiting for a key frame anyway
            return;
        }
        let seen = self.acked.unwrap_or_else(|| self.written.load(Ordering::SeqCst));
        let lag = self.newest.saturating_sub(seen);
        let bytes = self.queue.bytes();
        if missed.is_none() && lag <= LAG_MAX_90K && bytes <= QUEUE_MAX {
            return;
        }
        let skipped_ms = (lag / TICKS_PER_MS).max(missed.unwrap_or(0) * u64::from(self.tl.last_dur) / TICKS_PER_MS) + std::mem::take(&mut self.held_ms);
        tracing::debug!("camera {} live: client behind ({skipped_ms} ms, {bytes} bytes queued): dropping to the next key frame", self.tl.camera_id);
        self.queue.clear_fragments();
        let mut out = Vec::new();
        self.tl.drop_frames(skipped_ms, &mut out);
        self.send(out);
    }
}

/// How one stream's viewing ended.
enum Viewed {
    /// With this error for the client (`None`: the client left).
    End(Option<(LiveErrorCode, String)>),
    /// The frames have a codec the client does not play.
    Codec(VideoCodec),
}

fn stopped(s: Stop) -> Viewed {
    match s {
        Stop::Codec(c) => Viewed::Codec(c),
        Stop::Broken(e) => Viewed::End(Some((LiveErrorCode::Unavailable, format!("the camera's video cannot be streamed: {e}")))),
    }
}

/// Everything the viewer's reader uses.
struct Viewer<'a> {
    ctx: &'a Ctx,
    user: &'a str,
    camera: &'a Camera,
    ask: &'a Ask,
    queue: &'a Arc<Queue>,
    written: &'a Arc<AtomicU64>,
    client: &'a mut SplitStream<WebSocket>,
}

impl Viewer<'_> {
    /// Picks the stream (once more with the real codec when the first frames show one the
    /// client does not play) and serves it; the error for the client, if any.
    async fn run(&mut self) -> Option<(LiveErrorCode, String)> {
        if !self.camera.enabled {
            return Some((LiveErrorCode::Disabled, "the camera is disabled".into()));
        }
        let mut real: Option<(StreamRole, VideoCodec)> = None;
        loop {
            let choice = choose(self.ask.stream, &self.ask.codecs, |r| {
                let mut k = known(self.ctx, self.camera, r);
                if let Some((rr, c)) = real
                    && rr == r
                {
                    k.codec = c;
                }
                k
            });
            let (role, fallback) = match choice {
                Choice::Serve(r, f) => (r, f),
                Choice::Unsupported => return Some((LiveErrorCode::UnsupportedCodec, "no stream of the camera has a codec this client plays".into())),
                Choice::NoStream => return Some((LiveErrorCode::Unavailable, "the camera has no video stream".into())),
            };
            match self.view(role, fallback).await {
                Viewed::End(e) => return e,
                Viewed::Codec(c) if real.is_none() => real = Some((role, c)),
                Viewed::Codec(c) => {
                    return Some((LiveErrorCode::UnsupportedCodec, format!("the camera's {} stream is {c:?}, which this client cannot play", role_name(role))));
                }
            }
        }
    }

    /// Serves one stream until it ends.
    async fn view(&mut self, role: StreamRole, fallback: Option<LiveFallback>) -> Viewed {
        let (ctx, camera) = (self.ctx, self.camera);
        let mut lease = super::watch(ctx, camera, role);
        if lease.is_ended() {
            return Viewed::End(Some((LiveErrorCode::Disabled, "the camera is disabled".into())));
        }
        let (pre, mut rx) = lease.hub.subscribe();
        tracing::debug!("camera {} live: {} watches the {} stream", camera.id, self.user, role_name(role));
        let mut feed = Feed::new(Timeline::new(camera.id, role, fallback, self.ask.codecs.clone()), self.queue.clone(), self.written.clone());
        if let Err(s) = feed.start(&pre) {
            return stopped(s);
        }
        drop(pre);
        let first_by = tokio::time::Instant::now() + FIRST_WAIT;
        let mut ping = tokio::time::interval_at(tokio::time::Instant::now() + PING_EVERY, PING_EVERY);
        loop {
            let waiting = feed.tl.hellos == 0;
            tokio::select! {
                item = rx.recv() => {
                    let r = match item {
                        Ok(HubItem::Frame(f)) => feed.frame(&f),
                        Ok(HubItem::Lost { .. }) => feed.lost(),
                        Err(broadcast::error::RecvError::Lagged(n)) => {
                            feed.check(Some(n));
                            Ok(())
                        }
                        Err(broadcast::error::RecvError::Closed) => {
                            return Viewed::End(Some((LiveErrorCode::Unavailable, "the camera's stream ended".into())));
                        }
                    };
                    if let Err(s) = r {
                        return stopped(s);
                    }
                }
                _ = lease.ended() => return Viewed::End(Some((LiveErrorCode::Disabled, "the camera was disabled or removed".into()))),
                _ = tokio::time::sleep_until(first_by), if waiting => {
                    let message = ctx
                        .pipeline
                        .ingest
                        .stream_error(camera.id, role)
                        .map(|e| e.message)
                        .unwrap_or_else(|| format!("no picture from the camera within {} s", FIRST_WAIT.as_secs()));
                    return Viewed::End(Some((LiveErrorCode::Unavailable, message)));
                }
                _ = ping.tick() => {
                    if !super::still_allowed(ctx, self.user, camera.id) {
                        return Viewed::End(Some((LiveErrorCode::Forbidden, "watching this camera needs the live right".into())));
                    }
                    self.queue.push(Item { msg: Message::Ping(Default::default()), len: 0, time_90k: None });
                }
                m = self.client.next() => match m {
                    Some(Ok(Message::Close(_)) | Err(_)) | None => return Viewed::End(None),
                    // acknowledgements; unknown or garbled messages are ignored
                    Some(Ok(Message::Text(t))) if t.len() <= CLIENT_TEXT_MAX => {
                        if let Ok(LiveClientMsg::Ack { t_ms }) = serde_json::from_str(t.as_str()) {
                            feed.ack(t_ms);
                        }
                    }
                    // pings are answered by the library
                    Some(Ok(_)) => {}
                },
                _ = self.queue.gone() => return Viewed::End(None),
            }
        }
    }
}

/// `GET cameras/{id}/live`: rights checked before the upgrade (401/404/403), then the viewer.
async fn live(State(ctx): State<Ctx>, headers: HeaderMap, Path(id): Path<u64>, uri: Uri, ws: WebSocketUpgrade) -> Result<Response, Fail> {
    let user = user_of(&headers)?;
    let camera = super::may_watch(&ctx, &user, id)?;
    let ask = Ask::of(&uri);
    let activity = ctx.activity.clone();
    Ok(ws.max_message_size(CLIENT_MAX).on_upgrade(move |socket| async move {
        // an open viewer keeps the daemon up, as a request does
        activity.begin();
        serve(&ctx, &user, &camera, &ask, socket).await;
        activity.end();
    }))
}

async fn serve(ctx: &Ctx, user: &str, camera: &Camera, ask: &Ask, socket: WebSocket) {
    let (sink, mut client) = socket.split();
    let queue = Arc::new(Queue::default());
    let written = Arc::new(AtomicU64::new(0));
    let writer = tokio::spawn(write(sink, queue.clone(), written.clone()));
    let end = Viewer { ctx, user, camera, ask, queue: &queue, written: &written, client: &mut client }.run().await;
    if let Some((code, message)) = end {
        tracing::debug!("camera {} live: {user}: {code:?}: {message}", camera.id);
        queue.push(Item::of(Out::Msg(LiveMsg::Error { code, message })));
    }
    queue.close();
    // the writer sends what is left and the close, each message within SEND_WAIT
    let abort = writer.abort_handle();
    if tokio::time::timeout(SEND_WAIT * 2, writer).await.is_err() {
        abort.abort();
    }
    // reading on sends the library's answer to the client's close (or waits briefly for it)
    let _ = tokio::time::timeout(Duration::from_secs(1), client.next()).await;
    tracing::debug!("camera {} live: {user} left", camera.id);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ingest::StreamHub;
    use crate::ingest::tests::frame;
    use bytes::Bytes;

    fn h264_params() -> Arc<VideoParams> {
        // a 64x64 H.264 baseline SPS and its PPS (as in live::tests)
        let sps = vec![0x67, 0x42, 0xc0, 0x0a, 0xd9, 0x04, 0x26, 0xc0, 0x44, 0x00, 0x00, 0x03, 0x00, 0x04, 0x00, 0x00, 0x03, 0x00, 0xc8, 0x3c, 0x48, 0x99, 0x20];
        let pps = vec![0x68, 0xcb, 0x83, 0xcb, 0x20];
        let cfg = rynas_mp4::h264::AvcConfig::new(vec![sps], vec![pps]).unwrap();
        let rfc6381 = cfg.codec_string();
        Arc::new(VideoParams { codec: VideoCodec::H264, record: Bytes::from(cfg.record()), width: 640, height: 360, rfc6381 })
    }

    #[test]
    fn stream_choice_follows_the_table() {
        use StreamRole::{Main, Sub};
        use VideoCodec::{H264, H265, Unknown};
        let k = |has, codec| Known { has, codec };
        let pick = |asked, codecs: &[VideoCodec], main: Known, sub: Known| choose(asked, codecs, |r| if r == Main { main } else { sub });
        // both H.264: what was asked
        assert_eq!(pick(Sub, &[H264], k(true, H264), k(true, H264)), Choice::Serve(Sub, None));
        assert_eq!(pick(Main, &[H264], k(true, H264), k(true, H264)), Choice::Serve(Main, None));
        // main H.265 on a browser without it: the sub stream, `codec`
        assert_eq!(pick(Main, &[H264], k(true, H265), k(true, H264)), Choice::Serve(Sub, Some(LiveFallback::Codec)));
        assert_eq!(pick(Main, &[H264, H265], k(true, H265), k(true, H264)), Choice::Serve(Main, None));
        // no such stream: the other one, `missing`
        assert_eq!(pick(Sub, &[H264], k(true, H264), k(false, Unknown)), Choice::Serve(Main, Some(LiveFallback::Missing)));
        assert_eq!(pick(Main, &[H264], k(false, Unknown), k(true, H264)), Choice::Serve(Sub, Some(LiveFallback::Missing)));
        // unknown codecs are tried
        assert_eq!(pick(Main, &[H264], k(true, Unknown), k(true, H264)), Choice::Serve(Main, None));
        assert_eq!(pick(Main, &[H264], k(true, H265), k(true, Unknown)), Choice::Serve(Sub, Some(LiveFallback::Codec)));
        // nothing playable, nothing at all
        assert_eq!(pick(Main, &[H264], k(true, H265), k(true, H265)), Choice::Unsupported);
        assert_eq!(pick(Sub, &[H264], k(false, Unknown), k(true, H265)), Choice::Unsupported);
        assert_eq!(pick(Sub, &[], k(true, H264), k(true, H264)), Choice::Unsupported);
        assert_eq!(pick(Sub, &[H264], k(false, Unknown), k(false, Unknown)), Choice::NoStream);
        // the query
        let ask = |q: &str| Ask::of(&format!("/x?{q}").parse::<Uri>().unwrap());
        assert_eq!(ask(""), Ask { stream: Sub, codecs: vec![H264] });
        assert_eq!(ask("stream=main&codecs=h264%2Ch265"), Ask { stream: Main, codecs: vec![H264, H265] });
        assert_eq!(ask("stream=x&codecs=h265,vp9"), Ask { stream: Sub, codecs: vec![H265] });
    }

    fn feed(codecs: Vec<VideoCodec>) -> Feed {
        Feed::new(Timeline::new(1, StreamRole::Sub, None, codecs), Arc::default(), Arc::default())
    }

    /// The queue as (text, binary) messages.
    fn drain(q: &Queue) -> Vec<Result<LiveMsg, Bytes>> {
        std::iter::from_fn(|| q.try_pop())
            .map(|it| match it.msg {
                Message::Text(t) => Ok(serde_json::from_str(t.as_str()).unwrap()),
                Message::Binary(b) => Err(b),
                other => panic!("{other:?}"),
            })
            .collect()
    }

    const BASE: u64 = 1_765_000_000 * TICKS_PER_S;

    #[test]
    fn hello_init_and_fragments_start_at_the_newest_key_frame() {
        let p = h264_params();
        let hub = StreamHub::new(1, StreamRole::Sub, 0);
        // 25 fps, GOP 2 s: key frames at 0, 50, 100
        let frames: Vec<_> = (0..120).map(|n| frame(&p, BASE, n, 50)).collect();
        for f in &frames {
            hub.push(HubItem::Frame(f.clone()));
        }
        let (pre, _rx) = hub.subscribe();
        assert!(pre.len() > 70, "the prebuffer holds more than the newest GOP");
        let mut fd = feed(vec![VideoCodec::H264]);
        fd.start(&pre).unwrap();
        let msgs = drain(&fd.queue);
        let origin = frames[100].time_90k;
        match &msgs[0] {
            Ok(LiveMsg::Hello(h)) => {
                assert_eq!((h.camera_id, h.stream, h.fallback, h.codec, h.width, h.height), (1, StreamRole::Sub, None, VideoCodec::H264, 640, 360));
                assert_eq!(h.start_ms, ticks_to_ms(origin));
                assert!(h.mime.starts_with("video/mp4; codecs=\"avc1.42c00a"), "{}", h.mime);
            }
            other => panic!("{other:?}"),
        }
        let init = msgs[1].as_ref().unwrap_err();
        assert_eq!(&init[4..8], b"ftyp");
        // frames 100..=118 out, 119 waits for its duration
        assert_eq!(msgs.len(), 2 + 19);
        let first = msgs[2].as_ref().unwrap_err();
        assert_eq!(first.as_ref(), super::super::fragment(1, origin, &[(&frames[100], 3600)]).unwrap(), "seq 1, decode time 0");
        assert_eq!(msgs[20].as_ref().unwrap_err().as_ref(), super::super::fragment(19, origin, &[(&frames[118], 3600)]).unwrap());
        // the burst is no lag
        assert_eq!(fd.written.load(Ordering::SeqCst), frames[119].time_90k);

        // durations: the gap to the next frame; a 0 or huge gap keeps the last good one
        let at = |t: u64, key| Arc::new(Frame { time_90k: t, key, data: Bytes::from(vec![1u8; 500]), params: p.clone() });
        let t119 = frames[119].time_90k;
        let (a, b, c) = (at(t119 + 7200, false), at(t119 + 7200 + 60 * TICKS_PER_S, false), at(t119 + 7200 + 60 * TICKS_PER_S + 3000, false));
        fd.frame(&a).unwrap();
        // (as if written: the 60 s gap is no lag)
        fd.written.store(b.time_90k, Ordering::SeqCst);
        fd.frame(&b).unwrap();
        fd.frame(&c).unwrap();
        let msgs = drain(&fd.queue);
        let want = [super::super::fragment(20, origin, &[(&frames[119], 7200)]).unwrap(), super::super::fragment(21, origin, &[(&a, 7200)]).unwrap(), super::super::fragment(22, origin, &[(&b, 3000)]).unwrap()];
        assert_eq!(msgs.len(), 3);
        for (m, w) in msgs.iter().zip(&want) {
            assert_eq!(m.as_ref().unwrap_err().as_ref(), w.as_slice());
        }

        // new parameters at a key frame: a new timeline from it
        let p2 = Arc::new(VideoParams { width: 1280, height: 720, ..(*p).clone() });
        let k = Arc::new(Frame { time_90k: c.time_90k + 3600, key: true, data: Bytes::from(vec![2u8; 500]), params: p2 });
        fd.frame(&k).unwrap();
        let msgs = drain(&fd.queue);
        assert_eq!(msgs[0].as_ref().unwrap_err().as_ref(), super::super::fragment(23, origin, &[(&c, 3000)]).unwrap(), "the pending frame first");
        assert!(matches!(&msgs[1], Ok(LiveMsg::Hello(h)) if h.width == 1280 && h.start_ms == ticks_to_ms(k.time_90k)), "{:?}", msgs[1]);
        assert_eq!(msgs.len(), 3);

        // a loss: Lost, then a new Hello at the next key frame only
        fd.lost().unwrap();
        fd.frame(&at(k.time_90k + 10 * TICKS_PER_S, false)).unwrap();
        let back = at(k.time_90k + 11 * TICKS_PER_S, true);
        fd.frame(&back).unwrap();
        let msgs = drain(&fd.queue);
        assert!(msgs[0].is_err(), "the pending key frame flushed");
        assert_eq!(msgs[1], Ok(LiveMsg::Lost));
        assert!(matches!(&msgs[2], Ok(LiveMsg::Hello(h)) if h.start_ms == ticks_to_ms(back.time_90k)));
        assert_eq!(msgs.len(), 4);

        // a codec the client does not play stops the timeline before its Hello
        let mut h265 = feed(vec![VideoCodec::H265]);
        assert_eq!(h265.start(&pre).unwrap_err(), Stop::Codec(VideoCodec::H264));
        assert!(drain(&h265.queue).is_empty());
    }

    #[test]
    fn a_lagging_client_gets_drop_and_resumes_at_a_key_frame() {
        let p = h264_params();
        let frames: Vec<_> = (0..300).map(|n| frame(&p, BASE, n, 50)).collect();
        let mut fd = feed(vec![VideoCodec::H264]);
        fd.start(&frames[..1]).unwrap();
        let origin = frames[0].time_90k;
        // a client keeping up: no drop
        for f in &frames[1..80] {
            fd.frame(f).unwrap();
            while let Some(it) = fd.queue.try_pop() {
                if let Some(t) = it.time_90k {
                    fd.written.fetch_max(t, Ordering::SeqCst);
                }
            }
        }
        assert!(fd.tl.running());
        // a client that stops reading: dropped once the lag passes 1.5 s
        let mut dropped = None;
        for (n, f) in frames.iter().enumerate().take(130).skip(80) {
            fd.frame(f).unwrap();
            if !fd.tl.running() {
                dropped = Some(n);
                break;
            }
        }
        let n = dropped.expect("dropped");
        // frame 78 was the last written: 1.5 s later is frame 115.5
        assert_eq!(n, 116, "after 1.5 s");
        let msgs = drain(&fd.queue);
        assert_eq!(msgs.len(), 1, "the queue was emptied");
        assert!(matches!(msgs[0], Ok(LiveMsg::Drop { skipped_ms }) if (1500..1600).contains(&skipped_ms)), "{:?}", msgs[0]);
        let seq = fd.tl.seq;
        // skipped until the key frame at 150, then the same origin and sequence
        for f in &frames[n + 1..150] {
            fd.frame(f).unwrap();
        }
        assert!(fd.queue.try_pop().is_none());
        fd.frame(&frames[150]).unwrap();
        fd.frame(&frames[151]).unwrap();
        let msgs = drain(&fd.queue);
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].as_ref().unwrap_err().as_ref(), super::super::fragment(seq, origin, &[(&frames[150], 3600)]).unwrap());
        assert!(fd.tl.running(), "the lag counts again from the key frame");

        // more than 8 MiB queued drops too (a Hello and its init stay)
        let mut fd = feed(vec![VideoCodec::H264]);
        let big = |n: u64| Arc::new(Frame { time_90k: BASE + n * 3600, key: n == 0, data: Bytes::from(vec![0u8; 3 << 20]), params: p.clone() });
        fd.start(&[big(0)]).unwrap();
        for n in 1..5 {
            fd.frame(&big(n)).unwrap();
        }
        assert!(fd.queue.bytes() <= QUEUE_MAX + (4 << 20));
        let msgs = drain(&fd.queue);
        assert!(matches!(msgs[0], Ok(LiveMsg::Hello(_))) && msgs[1].is_err() && matches!(msgs[2], Ok(LiveMsg::Drop { .. })), "{msgs:?}");
    }

    #[test]
    fn a_client_acking_slowly_gets_drop_then_resumes_once_caught_up() {
        let p = h264_params();
        let frames: Vec<_> = (0..300).map(|n| frame(&p, BASE, n, 50)).collect();
        let mut fd = feed(vec![VideoCodec::H264]);
        fd.start(&frames[..1]).unwrap();
        let origin = frames[0].time_90k;
        // the socket and the proxy take everything (the writes keep up), the client reads at
        // half speed: only its acknowledgements show the lag
        let write_all = |fd: &mut Feed| {
            while let Some(it) = fd.queue.try_pop() {
                if let Some(t) = it.time_90k {
                    fd.written.fetch_max(t, Ordering::SeqCst);
                }
            }
        };
        let mut dropped = None;
        for n in 1..150u64 {
            fd.frame(&frames[n as usize]).unwrap();
            if !fd.tl.running() {
                dropped = Some(n);
                break;
            }
            write_all(&mut fd);
            fd.ack(n * 20);
        }
        let n = dropped.expect("dropped by the acknowledgements") as usize;
        assert!((70..80).contains(&n), "after 1.5 s of acknowledged lag: {n}");
        assert!(matches!(drain(&fd.queue)[..], [Ok(LiveMsg::Drop { skipped_ms })] if skipped_ms > 1500));
        let seq = fd.tl.seq;
        // still more than 1 s in flight at the key frame of 100: held back, a whole GOP
        for f in &frames[n + 1..=125] {
            fd.frame(f).unwrap();
            fd.ack(1000);
        }
        assert!(fd.queue.try_pop().is_none() && !fd.tl.running());
        // the client caught up with what was written: back at the key frame of 150
        let w = fd.written.load(Ordering::SeqCst);
        for f in &frames[126..150] {
            fd.frame(f).unwrap();
            fd.ack((w - origin) / TICKS_PER_MS);
        }
        assert!(fd.queue.try_pop().is_none());
        fd.frame(&frames[150]).unwrap();
        fd.frame(&frames[151]).unwrap();
        let msgs = drain(&fd.queue);
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].as_ref().unwrap_err().as_ref(), super::super::fragment(seq, origin, &[(&frames[150], 3600)]).unwrap());
        assert!(fd.tl.running());
        // the held GOP counts into the next drop
        let mut again = None;
        for f in &frames[152..250] {
            fd.frame(f).unwrap();
            while let Some(it) = fd.queue.try_pop() {
                match (it.time_90k, &it.msg) {
                    (Some(t), _) => {
                        fd.written.fetch_max(t, Ordering::SeqCst);
                    }
                    (None, Message::Text(m)) => {
                        if let Ok(LiveMsg::Drop { skipped_ms }) = serde_json::from_str(m.as_str()) {
                            again = Some(skipped_ms);
                        }
                    }
                    _ => {}
                }
            }
            if again.is_some() {
                break;
            }
        }
        let skipped = again.expect("a second drop without acknowledgements");
        assert!((3500..3700).contains(&skipped), "1.5 s of lag + the 2 s held: {skipped}");
    }

    /// Found on the bench: a new socket's first acknowledgement names the burst's key frame,
    /// almost a GOP before the burst's newest frame (no drop for that), and a client whose
    /// acknowledgements stop after a drop is resumed after [`RESUME_HOLD_MAX_90K`].
    #[test]
    fn the_burst_is_no_lag_and_a_silent_client_is_resumed() {
        let p = h264_params();
        let frames: Vec<_> = (0..400).map(|n| frame(&p, BASE, n, 50)).collect();
        let mut fd = feed(vec![VideoCodec::H264]);
        // a burst of 1.9 s from the key frame
        fd.start(&frames[..48]).unwrap();
        let origin = frames[0].time_90k;
        while let Some(it) = fd.queue.try_pop() {
            if let Some(t) = it.time_90k {
                fd.written.fetch_max(t, Ordering::SeqCst);
            }
        }
        fd.ack(0);
        fd.frame(&frames[48]).unwrap();
        assert!(fd.tl.running(), "the first acknowledgement of the burst is no lag");
        // the client goes silent: dropped after 1.5 s of acknowledged lag ...
        let mut n = 49;
        while fd.tl.running() {
            fd.frame(&frames[n]).unwrap();
            while let Some(it) = fd.queue.try_pop() {
                if let Some(t) = it.time_90k {
                    fd.written.fetch_max(t, Ordering::SeqCst);
                }
            }
            n += 1;
        }
        assert!(n < 100, "dropped: {n}");
        // ... then held while it says nothing, and resumed once key frames were held 3 s
        let mut resumed = None;
        for (i, f) in frames.iter().enumerate().skip(n) {
            fd.frame(f).unwrap();
            if fd.tl.running() {
                resumed = Some(i);
                break;
            }
        }
        let r = resumed.expect("resumed without acknowledgements");
        assert_eq!(r % 50, 0, "at a key frame: {r}");
        assert!(frames[r].time_90k - origin <= frames[n].time_90k - origin + RESUME_HOLD_MAX_90K + 2 * TICKS_PER_S, "{r}");
    }

    // --- end to end over the plugin socket -------------------------------------------------

    mod socket {
        use super::*;
        use crate::server::{PeerChecked, USER_HEADER, allowed_uids};
        use rynas_api_types::PrincipalKind;
        use rynas_api_types::surveillance::internal::{AccessFile, AccessUser};
        use rynas_api_types::surveillance::{CameraAddress, CameraRights, PermissionEntry, StreamInfo};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::{UnixListener, UnixStream};

        /// One client frame (masked).
        fn client_frame(opcode: u8, payload: &[u8]) -> Vec<u8> {
            assert!(payload.len() < 126);
            let mask = [0x12u8, 0x34, 0x56, 0x78];
            let mut f = vec![0x80 | opcode, 0x80 | payload.len() as u8];
            f.extend_from_slice(&mask);
            f.extend(payload.iter().enumerate().map(|(i, b)| b ^ mask[i % 4]));
            f
        }

        /// One server frame (any length): opcode and payload.
        async fn read_frame(s: &mut UnixStream) -> (u8, Vec<u8>) {
            let read = async {
                let mut head = [0u8; 2];
                s.read_exact(&mut head).await.unwrap();
                let len = match head[1] & 0x7f {
                    126 => u64::from(s.read_u16().await.unwrap()),
                    127 => s.read_u64().await.unwrap(),
                    n => u64::from(n),
                };
                let mut p = vec![0u8; len as usize];
                s.read_exact(&mut p).await.unwrap();
                (head[0] & 0x0f, p)
            };
            tokio::time::timeout(Duration::from_secs(5), read).await.expect("a frame in time")
        }

        /// The next text frame as a message (pings skipped).
        async fn read_msg(s: &mut UnixStream) -> LiveMsg {
            let (op, p) = read_frame(s).await;
            assert_eq!(op, 0x1, "a text frame: {}", String::from_utf8_lossy(&p));
            serde_json::from_slice(&p).unwrap()
        }

        async fn upgrade(sock: &std::path::Path, path: &str, user: Option<&str>) -> (UnixStream, String) {
            let mut s = UnixStream::connect(sock).await.unwrap();
            let user = user.map(|u| format!("{USER_HEADER}: {u}\r\n")).unwrap_or_default();
            let req = format!(
                "GET /v1/plugins/surveillance/{path} HTTP/1.1\r\nHost: surveillance\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n\
                 Sec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n{user}\r\n"
            );
            s.write_all(req.as_bytes()).await.unwrap();
            let mut head = Vec::new();
            let mut b = [0u8; 1];
            while !head.ends_with(b"\r\n\r\n") {
                s.read_exact(&mut b).await.unwrap();
                head.push(b[0]);
            }
            (s, String::from_utf8(head).unwrap())
        }

        fn camera(id: u64, enabled: bool) -> Camera {
            Camera {
                id,
                name: format!("Test {id}"),
                enabled,
                // no host: the RTSP session never starts, the test feeds the hub
                address: CameraAddress::default(),
                streams: vec![StreamInfo { role: StreamRole::Sub, url_path: "/sub".into(), codec: VideoCodec::H264, ..Default::default() }],
                ..Default::default()
            }
        }

        #[tokio::test]
        async fn a_viewer_gets_hello_init_and_fragments_over_the_plugin_socket() {
            let d = tempfile::tempdir().unwrap();
            let sock = d.path().join("surveillance.sock");
            let ctx = Ctx::new(crate::db::open(&d.path().join(crate::db::FILE)).unwrap(), "9.9.9").unwrap();
            ctx.access.replace(AccessFile {
                revision: 1,
                users: vec![
                    AccessUser { name: "ann".into(), groups: vec![], admin: true },
                    AccessUser { name: "bob".into(), groups: vec![], admin: false },
                    AccessUser { name: "cid".into(), groups: vec![], admin: false },
                ],
            });
            let cam = camera(7, true);
            for c in [cam.clone(), camera(8, false)] {
                ctx.registry.put(crate::camera::Entry { camera: c, ..Default::default() });
            }
            // bob may play recordings back, not watch live; cid has nothing
            ctx.registry.set_grants(vec![PermissionEntry { camera_id: Some(7), kind: PrincipalKind::User, name: "bob".into(), rights: CameraRights { playback: true, ..Default::default() } }]);
            // the hub of the sub stream, fed by the test
            let hub = ctx.pipeline.ingest.start(&cam, None, StreamRole::Sub, 0);
            let p = h264_params();
            let frames: Vec<_> = (0..80).map(|n| frame(&p, BASE, n, 50)).collect();
            for f in &frames[..60] {
                hub.push(HubItem::Frame(f.clone()));
            }
            let ingest = ctx.pipeline.ingest.clone();
            let listener = PeerChecked { listener: UnixListener::bind(&sock).unwrap(), allowed: allowed_uids() };
            let server = tokio::spawn(crate::server::serve(listener, ctx, Duration::from_secs(30)));

            // refused before the upgrade
            let live = "cameras/7/live?stream=main&codecs=h264";
            for (user, path, want) in [(None, live, "401"), (Some("bob"), live, "403"), (Some("cid"), live, "404"), (Some("ann"), "cameras/99/live", "404")] {
                let (_, head) = upgrade(&sock, path, user).await;
                assert!(head.starts_with(&format!("HTTP/1.1 {want}")), "{user:?} {path}: {head}");
            }

            // no main stream: the sub one, from the newest key frame (50)
            let (mut s, head) = upgrade(&sock, live, Some("ann")).await;
            assert!(head.starts_with("HTTP/1.1 101"), "{head}");
            let LiveMsg::Hello(h) = read_msg(&mut s).await else { panic!("hello first") };
            assert_eq!((h.camera_id, h.stream, h.fallback, h.codec), (7, StreamRole::Sub, Some(LiveFallback::Missing), VideoCodec::H264));
            assert_eq!(h.start_ms, ticks_to_ms(frames[50].time_90k));
            let (op, init) = read_frame(&mut s).await;
            assert_eq!((op, &init[4..8]), (0x2, &b"ftyp"[..]));
            let origin = frames[50].time_90k;
            for (i, f) in frames[50..59].iter().enumerate() {
                let (op, frag) = read_frame(&mut s).await;
                assert_eq!((op, frag), (0x2, super::super::super::fragment(i as u32 + 1, origin, &[(f, 3600)]).unwrap()), "frame {}", 50 + i);
            }
            assert_eq!(ingest.viewers(7), 1);
            // live frames follow, one frame behind
            hub.push(HubItem::Frame(frames[60].clone()));
            let (_, frag) = read_frame(&mut s).await;
            assert_eq!(frag, super::super::super::fragment(10, origin, &[(&frames[59], 3600)]).unwrap());
            // a loss: `lost` after the pending frame
            hub.push(HubItem::Lost { at_ms: 1 });
            assert_eq!(read_frame(&mut s).await.0, 0x2);
            assert_eq!(read_msg(&mut s).await, LiveMsg::Lost);
            // acknowledgements are read; garbled or unknown messages do not end the viewer
            for m in [&br#"{"type":"ack","t_ms":360}"#[..], b"{nope", br#"{"type":"other"}"#] {
                s.write_all(&client_frame(0x1, m)).await.unwrap();
            }
            let (k, next) = (frame(&p, BASE, 100, 50), frame(&p, BASE, 101, 50));
            hub.push(HubItem::Frame(k.clone()));
            hub.push(HubItem::Frame(next));
            assert!(matches!(read_msg(&mut s).await, LiveMsg::Hello(h) if h.start_ms == ticks_to_ms(k.time_90k)), "a new timeline after the loss");
            assert_eq!(read_frame(&mut s).await.0, 0x2, "init");
            assert_eq!(read_frame(&mut s).await.0, 0x2, "the key frame's fragment");
            // the client closes: answered, the lease goes
            s.write_all(&client_frame(0x8, &[0x03, 0xe8])).await.unwrap();
            let mut closed = false;
            for _ in 0..5 {
                if read_frame(&mut s).await.0 == 0x8 {
                    closed = true;
                    break;
                }
            }
            assert!(closed);
            for _ in 0..100 {
                if ingest.viewers(7) == 0 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            assert_eq!(ingest.viewers(7), 0);

            // a disabled camera: an error after the upgrade, then the close
            let (mut s, head) = upgrade(&sock, "cameras/8/live", Some("ann")).await;
            assert!(head.starts_with("HTTP/1.1 101"), "{head}");
            assert!(matches!(read_msg(&mut s).await, LiveMsg::Error { code: LiveErrorCode::Disabled, .. }));
            assert_eq!(read_frame(&mut s).await.0, 0x8);
            server.abort();
        }
    }
}
