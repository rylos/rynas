//! The playback WebSocket (package P step 3, [`PLAY_WS`]): `GET cameras/{id}/play?codecs`,
//! right `playback` (404/403 as plain HTTP before the upgrade, [`PlayMsg::Error`] after it).
//!
//! [`Player`] is the state machine (plain functions on the index and the files, run on a
//! blocking thread): a `Seek` loads the rows around the time, answers `Hello`, the init
//! segment and the first fragment; each `step` sends the next fragment in time order across
//! files and clips (a `Jump` over a hole > 1 s, a new `Hello` when the resolution changes,
//! `End` past the last footage). The socket task sends while the newest fragment sent is
//! less than max(6 s, 3 s × rate) ahead of the client's `Ack`, clears its queue on every
//! seek, polls the index every 2 s only while the client sits at the end, checks the right
//! again and pings every 20 s. Nothing runs once the socket is closed.

use std::collections::VecDeque;
use std::fs::File;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Path, State};
use axum::http::{HeaderMap, Uri};
use axum::response::Response;
use axum::routing::get;
use futures_util::stream::SplitSink;
use futures_util::{SinkExt, StreamExt};
use rusqlite::Connection;
use rynas_api_types::surveillance::{PLAY_WS, PlayClientMsg, PlayErrorCode, PlayHello, PlayMsg, VideoCodec};
use rynas_mp4::reader::InitInfo;
use tokio::sync::Notify;

use super::footage::{self, Entry, FileRow, HOLE_90K, Pos};
use super::remux;
use crate::media::{TICKS_PER_MS, TICKS_PER_S};
use crate::server::{Ctx, Fail, user_of};

/// A ping (and a new check of the right) this often.
const PING_EVERY: Duration = Duration::from_secs(20);
/// While the client is at the end, the index is looked at again this often.
const POLL_EVERY: Duration = Duration::from_secs(2);
/// Longest time one message may take to go out.
const SEND_WAIT: Duration = Duration::from_secs(10);
/// Bytes queued beyond which nothing more is read ahead.
const QUEUE_MAX: usize = 16 << 20;
/// Largest client message read.
const CLIENT_TEXT_MAX: usize = 512;
const CLIENT_MAX: usize = 64 << 10;
/// Rows loaded at a time.
const LOAD: usize = 16;
/// From this rate on, key frames only.
const KEYFRAMES_RATE: f32 = 8.0;
/// Times below this are decode times (s since `origin_ms`, as ms), not Unix ms.
const UNIX_MS_MIN: u64 = 1_000_000_000_000;

/// What the player sends.
#[derive(Debug, Clone, PartialEq)]
pub enum Out {
    Text(PlayMsg),
    Bin(Vec<u8>),
}

/// Why playing stops (the socket closes after the error).
pub type Stop = (PlayErrorCode, String);

fn index_failed(e: String) -> Stop {
    tracing::warn!("playback: {e}");
    (PlayErrorCode::Unavailable, "the recordings index could not be read".into())
}

fn locked(db: &Mutex<Connection>) -> std::sync::MutexGuard<'_, Connection> {
    db.lock().unwrap_or_else(|e| e.into_inner())
}

/// One playback timeline (package P step 3), the socket's state.
pub struct Player {
    camera: u64,
    /// Every recordings folder: the camera's files may be in several.
    root: footage::Roots,
    codecs: Vec<VideoCodec>,
    serial: u32,
    asked_keyframes: bool,
    rate: f32,
    /// The rows loaded, in time order; those before the current one are dropped as it moves.
    rows: Vec<FileRow>,
    /// The next fragment to look at.
    pos: Option<Pos>,
    /// The last fragment passed (sent or skipped).
    last: Option<Pos>,
    /// The newest row known when nothing is loaded (a seek past the end): (start, id).
    tail: Option<(u64, u64)>,
    /// The sample entry of the current `Hello`.
    entry: Option<Arc<Entry>>,
    origin_90k: u64,
    seq: u32,
    /// The end of the last fragment passed.
    prev_end_90k: Option<u64>,
    /// The start of the newest fragment sent.
    sent_90k: u64,
    ack_90k: u64,
    at_end: bool,
    started: bool,
    file: Option<(u64, File, InitInfo)>,
}

impl Player {
    pub fn new(camera: u64, root: impl Into<footage::Roots>, codecs: Vec<VideoCodec>) -> Self {
        Self {
            camera,
            root: root.into(),
            codecs,
            serial: 0,
            asked_keyframes: false,
            rate: 1.0,
            rows: Vec::new(),
            pos: None,
            last: None,
            tail: None,
            entry: None,
            origin_90k: 0,
            seq: 1,
            prev_end_90k: None,
            sent_90k: 0,
            ack_90k: 0,
            at_end: false,
            started: false,
            file: None,
        }
    }

    /// Key frames only (asked, or the rate).
    pub fn keyframes_only(&self) -> bool {
        self.asked_keyframes || self.rate >= KEYFRAMES_RATE
    }

    /// The window sent ahead of the acknowledged playhead.
    fn window_90k(&self) -> u64 {
        let s = (3.0 * f64::from(self.rate)).max(6.0);
        (s * TICKS_PER_S as f64) as u64
    }

    /// More can be sent now.
    pub fn wants_more(&self) -> bool {
        self.started && !self.at_end && self.sent_90k < self.ack_90k.saturating_add(self.window_90k())
    }

    pub fn at_end(&self) -> bool {
        self.started && self.at_end
    }

    /// The client's playhead (`at_ms`: Unix ms, or decode time ms for small values).
    pub fn ack(&mut self, serial: u32, at_ms: u64) {
        if serial != self.serial {
            return;
        }
        let at = if at_ms < UNIX_MS_MIN { self.origin_90k / TICKS_PER_MS + at_ms } else { at_ms };
        self.ack_90k = at.saturating_mul(TICKS_PER_MS);
    }

    pub fn rate(&mut self, x: f32) {
        if x.is_finite() {
            self.rate = x.clamp(0.1, 16.0);
        }
    }

    /// Play from `t_ms`: `Hello`, init, the first fragment (or `End` when there is nothing
    /// at or after it yet).
    pub fn seek(&mut self, db: &Mutex<Connection>, t_ms: u64, serial: u32, keyframes_only: bool) -> Result<Vec<Out>, Stop> {
        self.serial = serial;
        self.asked_keyframes = keyframes_only;
        self.entry = None;
        self.seq = 1;
        self.prev_end_90k = None;
        self.sent_90k = 0;
        self.ack_90k = t_ms.saturating_mul(TICKS_PER_MS);
        self.at_end = false;
        self.started = true;
        self.last = None;
        self.tail = None;
        let t_90k = t_ms.saturating_mul(TICKS_PER_MS);
        let mut rows = footage::rows_from(&locked(db), self.camera, t_90k, u64::MAX, LOAD).map_err(index_failed)?;
        footage::refresh_open(&self.root, &mut rows);
        self.rows = rows;
        self.pos = footage::locate(&self.rows, t_ms);
        if self.pos.is_none() {
            if let Some(r) = self.rows.last() {
                // past the end of what is recorded so far: resume after the last fragment
                if let Some(n) = r.frags.len().checked_sub(1) {
                    self.last = Some((self.rows.len() - 1, n));
                }
                self.tail = Some((r.start_90k, r.id));
            } else {
                let before = footage::rows_before(&locked(db), self.camera, t_ms).map_err(index_failed)?;
                let Some(r) = before.last() else { return Err((PlayErrorCode::NoFootage, "no recording at or after this time".into())) };
                self.tail = Some((r.start_90k, r.id));
            }
            self.at_end = true;
            return Ok(vec![Out::Text(PlayMsg::End { serial, at_ms: t_ms })]);
        }
        self.step(db)
    }

    /// Loads what follows the loaded rows (new rows, an open file's new fragments).
    fn more(&mut self, db: &Mutex<Connection>) -> Result<bool, Stop> {
        if let Some((r, f)) = self.last
            && r > 0
        {
            self.rows.drain(..r);
            self.last = Some((0, f));
        }
        let mut grew = false;
        if let Some(r) = self.rows.last_mut()
            && r.open
        {
            let n = r.frags.len();
            if let Err(e) = r.rescan(&self.root) {
                tracing::debug!("recording {}: {e}", r.id);
            }
            grew = r.frags.len() > n;
        }
        let after = self.rows.last().map(|r| (r.start_90k, r.id)).or(self.tail);
        if let Some((s, id)) = after {
            let mut new = footage::rows_after(&locked(db), self.camera, s, id, LOAD).map_err(index_failed)?;
            footage::refresh_open(&self.root, &mut new);
            if !new.is_empty() {
                self.tail = None;
                self.rows.extend(new);
                grew = true;
            }
        }
        if grew {
            self.pos = match self.last {
                Some(p) => footage::next(&self.rows, p),
                None => self.rows.iter().position(|r| !r.frags.is_empty()).map(|i| (i, 0)),
            };
        }
        Ok(self.pos.is_some())
    }

    fn pass(&mut self, p: Pos) {
        self.prev_end_90k = Some(self.rows[p.0].frags[p.1].end_90k());
        self.last = Some(p);
        self.pos = footage::next(&self.rows, p);
    }

    /// The next fragment (with a `Jump` or `Hello` before it when needed), or `End`.
    pub fn step(&mut self, db: &Mutex<Connection>) -> Result<Vec<Out>, Stop> {
        let mut out = Vec::new();
        loop {
            let Some(p) = self.pos else {
                if self.more(db)? {
                    continue;
                }
                if !self.at_end {
                    self.at_end = true;
                    let at_ms = self.prev_end_90k.unwrap_or(self.ack_90k) / TICKS_PER_MS;
                    out.push(Out::Text(PlayMsg::End { serial: self.serial, at_ms }));
                }
                return Ok(out);
            };
            self.at_end = false;
            let frag = self.rows[p.0].frags[p.1];
            let kf = self.keyframes_only();
            let Some(entry) = self.rows[p.0].entry.clone() else {
                self.pass(p);
                continue;
            };
            if !frag.key && (kf || self.entry.as_ref().is_none_or(|e| **e != *entry)) {
                self.pass(p);
                continue;
            }
            // what is announced here is taken back when the fragment cannot be read
            let (mark, before) = (out.len(), (self.entry.clone(), self.origin_90k));
            if self.entry.is_some()
                && let Some(e) = self.prev_end_90k
                && frag.start_90k > e + HOLE_90K
            {
                out.push(Out::Text(PlayMsg::Jump { serial: self.serial, from_ms: e / TICKS_PER_MS, to_ms: frag.t_ms() }));
            }
            if self.entry.as_ref().is_none_or(|e| **e != *entry) {
                if !self.codecs.contains(&entry.codec) {
                    return Err((PlayErrorCode::UnsupportedCodec, format!("the recording is {:?}, which this client cannot play", entry.codec)));
                }
                let (init, mime) = entry.init().map_err(|e| (PlayErrorCode::Unavailable, format!("the recording cannot be played: {e}")))?;
                if self.entry.is_none() {
                    self.origin_90k = frag.start_90k;
                }
                out.push(Out::Text(PlayMsg::Hello(PlayHello {
                    serial: self.serial,
                    camera_id: self.camera,
                    codec: entry.codec,
                    mime,
                    width: entry.width,
                    height: entry.height,
                    origin_ms: self.origin_90k / TICKS_PER_MS,
                    start_ms: frag.t_ms(),
                    keyframes_only: kf,
                })));
                out.push(Out::Bin(init));
                self.entry = Some(entry);
            }
            match self.fragment(p, kf) {
                Ok(data) => {
                    self.seq = self.seq.wrapping_add(1);
                    self.sent_90k = frag.start_90k;
                    out.push(Out::Bin(data));
                    self.pass(p);
                    return Ok(out);
                }
                Err(e) => {
                    // a file deleted by retention meanwhile, or unreadable: go on after it. The
                    // hole it leaves is announced with the next one sent (`prev_end_90k` stays)
                    tracing::debug!("camera {} playback: {e}", self.camera);
                    out.truncate(mark);
                    (self.entry, self.origin_90k) = before;
                    let row = &self.rows[p.0];
                    // a file that does not even open has nothing more to give
                    let opened = self.file.as_ref().is_some_and(|f| f.0 == row.id);
                    let at = if opened { p } else { (p.0, row.frags.len() - 1) };
                    self.last = Some(at);
                    self.pos = footage::next(&self.rows, at);
                }
            }
        }
    }

    fn fragment(&mut self, p: Pos, kf: bool) -> Result<Vec<u8>, String> {
        let row = &self.rows[p.0];
        if self.file.as_ref().is_none_or(|f| f.0 != row.id) {
            let path = footage::path_of(&self.root, row).ok_or("outside the recordings folder")?;
            let (f, i) = remux::open(&path, row.init_len)?;
            self.file = Some((row.id, f, i));
        }
        let frag = row.frags[p.1];
        let (_, f, init) = self.file.as_mut().expect("opened");
        remux::rebuild(f, init, &frag, self.seq, self.origin_90k, kf)
    }

    /// At the end: whether new footage appeared, and the next fragment if so.
    pub fn poll(&mut self, db: &Mutex<Connection>) -> Result<Vec<Out>, Stop> {
        if !self.at_end() || !self.more(db)? {
            return Ok(Vec::new());
        }
        self.at_end = false;
        self.step(db)
    }
}

// --- the socket -------------------------------------------------------------------------------

#[derive(Default)]
struct QueueState {
    items: VecDeque<Message>,
    bytes: usize,
    closed: bool,
    gone: bool,
}

/// The messages waiting for the writer; cleared on every seek.
#[derive(Default)]
struct Queue {
    state: Mutex<QueueState>,
    ready: Notify,
    gone: Notify,
}

fn msg_len(m: &Message) -> usize {
    match m {
        Message::Text(t) => t.len(),
        Message::Binary(b) => b.len(),
        _ => 0,
    }
}

impl Queue {
    fn lock(&self) -> std::sync::MutexGuard<'_, QueueState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn push(&self, m: Message) {
        {
            let mut s = self.lock();
            if s.closed || s.gone {
                return;
            }
            s.bytes += msg_len(&m);
            s.items.push_back(m);
        }
        self.ready.notify_one();
    }

    fn push_out(&self, out: Vec<Out>) {
        for o in out {
            self.push(match o {
                Out::Text(m) => Message::Text(serde_json::to_string(&m).unwrap_or_default().into()),
                Out::Bin(b) => Message::Binary(b.into()),
            });
        }
    }

    fn bytes(&self) -> usize {
        self.lock().bytes
    }

    /// A seek: nothing queued goes out any more.
    fn clear(&self) {
        let mut s = self.lock();
        s.items.clear();
        s.bytes = 0;
    }

    async fn pop(&self) -> Option<Message> {
        loop {
            {
                let mut s = self.lock();
                if let Some(m) = s.items.pop_front() {
                    s.bytes -= msg_len(&m);
                    return Some(m);
                }
                if s.closed {
                    return None;
                }
            }
            self.ready.notified().await;
        }
    }

    fn close(&self) {
        self.lock().closed = true;
        self.ready.notify_one();
    }

    fn set_gone(&self) {
        {
            let mut s = self.lock();
            s.gone = true;
            s.items.clear();
            s.bytes = 0;
        }
        self.gone.notify_one();
    }

    async fn gone(&self) {
        loop {
            if self.lock().gone {
                return;
            }
            self.gone.notified().await;
        }
    }
}

async fn write(mut sink: SplitSink<WebSocket, Message>, queue: Arc<Queue>) {
    while let Some(m) = queue.pop().await {
        if !matches!(tokio::time::timeout(SEND_WAIT, sink.send(m)).await, Ok(Ok(()))) {
            queue.set_gone();
            return;
        }
    }
    let _ = tokio::time::timeout(SEND_WAIT, sink.send(Message::Close(None))).await;
    queue.set_gone();
}

/// The codecs the client plays (`codecs=h264,h265`; default `h264`).
fn codecs_of(uri: &Uri) -> Vec<VideoCodec> {
    let v = super::query(uri, "codecs").unwrap_or_default();
    let c: Vec<VideoCodec> = v
        .replace("%2C", ",")
        .replace("%2c", ",")
        .split(',')
        .filter_map(|c| match c.trim().to_ascii_lowercase().as_str() {
            "h264" => Some(VideoCodec::H264),
            "h265" => Some(VideoCodec::H265),
            _ => None,
        })
        .collect();
    if c.is_empty() { vec![VideoCodec::H264] } else { c }
}

pub(crate) fn routes() -> Router<Ctx> {
    Router::new().route(&crate::api::path(PLAY_WS), get(play))
}

/// `GET cameras/{id}/play`.
async fn play(State(ctx): State<Ctx>, headers: HeaderMap, Path(id): Path<u64>, uri: Uri, ws: WebSocketUpgrade) -> Result<Response, Fail> {
    let user = user_of(&headers)?;
    super::may_play(&ctx, &user, id)?;
    let codecs = codecs_of(&uri);
    let activity = ctx.activity.clone();
    Ok(ws.max_message_size(CLIENT_MAX).on_upgrade(move |socket| async move {
        activity.begin();
        serve(ctx, user, id, codecs, socket).await;
        activity.end();
    }))
}

/// Runs `f` on the player on a blocking thread.
async fn blocking<T: Send + 'static>(player: &Arc<Mutex<Player>>, db: &Arc<Mutex<Connection>>, f: impl FnOnce(&mut Player, &Mutex<Connection>) -> Result<T, Stop> + Send + 'static) -> Result<T, Stop> {
    let (p, db) = (player.clone(), db.clone());
    tokio::task::spawn_blocking(move || f(&mut p.lock().unwrap_or_else(|e| e.into_inner()), &db))
        .await
        .unwrap_or_else(|e| Err((PlayErrorCode::Unavailable, e.to_string())))
}

async fn serve(ctx: Ctx, user: String, camera: u64, codecs: Vec<VideoCodec>, socket: WebSocket) {
    let (sink, mut client) = socket.split();
    let queue = Arc::new(Queue::default());
    let writer = tokio::spawn(write(sink, queue.clone()));
    let roots = ctx.pipeline.storage.roots();
    let end = match (!roots.is_empty()).then_some(roots) {
        None => Some((PlayErrorCode::Unavailable, "no recordings folder".to_string())),
        Some(root) => {
            let player = Arc::new(Mutex::new(Player::new(camera, root, codecs)));
            run(&ctx, &user, camera, &player, &queue, &mut client).await
        }
    };
    if let Some((code, message)) = end {
        tracing::debug!("camera {camera} playback: {user}: {code:?}: {message}");
        queue.push_out(vec![Out::Text(PlayMsg::Error { code, message })]);
    }
    queue.close();
    let _ = writer.await;
}

async fn run(ctx: &Ctx, user: &str, camera: u64, player: &Arc<Mutex<Player>>, queue: &Arc<Queue>, client: &mut futures_util::stream::SplitStream<WebSocket>) -> Option<Stop> {
    let lock = |p: &Arc<Mutex<Player>>| {
        let p = p.lock().unwrap_or_else(|e| e.into_inner());
        (p.wants_more(), p.at_end())
    };
    let mut ping = tokio::time::interval_at(tokio::time::Instant::now() + PING_EVERY, PING_EVERY);
    let mut next_poll = tokio::time::Instant::now() + POLL_EVERY;
    loop {
        let (want, at_end) = lock(player);
        let want = want && queue.bytes() < QUEUE_MAX;
        tokio::select! {
            biased;
            m = client.next() => match m {
                Some(Ok(Message::Close(_)) | Err(_)) | None => return None,
                Some(Ok(Message::Text(t))) if t.len() <= CLIENT_TEXT_MAX => match serde_json::from_str::<PlayClientMsg>(t.as_str()) {
                    Ok(PlayClientMsg::Seek { t_ms, serial, keyframes_only }) => {
                        queue.clear();
                        match blocking(player, &ctx.db, move |p, db| p.seek(db, t_ms, serial, keyframes_only)).await {
                            Ok(out) => queue.push_out(out),
                            Err(e) => return Some(e),
                        }
                        next_poll = tokio::time::Instant::now() + POLL_EVERY;
                        super::audit_view(ctx, user, camera, t_ms, None, "playback");
                    }
                    Ok(PlayClientMsg::Rate { x }) => player.lock().unwrap_or_else(|e| e.into_inner()).rate(x),
                    Ok(PlayClientMsg::Ack { serial, at_ms }) => player.lock().unwrap_or_else(|e| e.into_inner()).ack(serial, at_ms),
                    Err(_) => {}
                },
                // pings are answered by the library; anything else is ignored
                Some(Ok(_)) => {}
            },
            _ = queue.gone() => return None,
            _ = ping.tick() => {
                if !super::still_playing(ctx, user, camera) {
                    return Some((PlayErrorCode::Forbidden, "playing this camera back needs the playback right".into()));
                }
                queue.push(Message::Ping(Default::default()));
            }
            _ = tokio::time::sleep_until(next_poll), if at_end => {
                next_poll = tokio::time::Instant::now() + POLL_EVERY;
                match blocking(player, &ctx.db, |p, db| p.poll(db)).await {
                    Ok(out) => queue.push_out(out),
                    Err(e) => return Some(e),
                }
            }
            _ = std::future::ready(()), if want => {
                match blocking(player, &ctx.db, |p, db| p.step(db)).await {
                    Ok(out) => queue.push_out(out),
                    Err(e) => return Some(e),
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::playback::fixture::{Fx, T0};

    fn texts(out: &[Out]) -> Vec<PlayMsg> {
        out.iter().filter_map(|o| if let Out::Text(m) = o { Some(m.clone()) } else { None }).collect()
    }

    fn bins(out: &[Out]) -> Vec<Vec<u8>> {
        out.iter().filter_map(|o| if let Out::Bin(b) = o { Some(b.clone()) } else { None }).collect()
    }

    /// The (tfdt, samples) of a rebuilt fragment.
    fn frag_info(init: &[u8], frag: &[u8]) -> (u64, u32) {
        let mut all = init.to_vec();
        all.extend_from_slice(frag);
        let idx = rynas_mp4::reader::scan(&mut std::io::Cursor::new(&all)).unwrap();
        assert_eq!(idx.valid_len, all.len() as u64);
        let t = idx.fragments[0].tracks[0];
        (t.start, t.samples)
    }

    #[test]
    fn seek_plays_across_files_jumps_holes_and_ends() {
        let fx = Fx::new();
        let mut p = Player::new(1, fx.root.clone(), vec![VideoCodec::H264]);
        // 3 s into clip A (GOPs of 2 s): from the key frame at 2 s
        let started = std::time::Instant::now();
        let out = p.seek(&fx.db, T0 + 3_000, 1, false).unwrap();
        eprintln!("seek to the first fragment: {:?}", started.elapsed());
        let t = texts(&out);
        let PlayMsg::Hello(h) = &t[0] else { panic!("hello first: {t:?}") };
        assert_eq!((h.serial, h.camera_id, h.origin_ms, h.start_ms, h.width, h.keyframes_only), (1, 1, T0 + 2_000, T0 + 2_000, 64, false));
        let b = bins(&out);
        assert_eq!(b.len(), 2, "init and the first fragment");
        let init = b[0].clone();
        assert_eq!(frag_info(&init, &b[1]), (0, 50));
        // the rest of clip A: file a2 (two GOPs), decode times go on
        let mut starts = vec![];
        for _ in 0..2 {
            let out = p.step(&fx.db).unwrap();
            assert!(texts(&out).is_empty());
            starts.push(frag_info(&init, &bins(&out)[0]).0);
        }
        assert_eq!(starts, [180_000, 360_000]);
        // the hole before clip B (8 s .. 20 s): a jump, then its first fragment
        let out = p.step(&fx.db).unwrap();
        assert_eq!(texts(&out), [PlayMsg::Jump { serial: 1, from_ms: T0 + 8_000, to_ms: T0 + 20_000 }]);
        assert_eq!(frag_info(&init, &bins(&out)[0]).0, 18 * 90_000);
        for _ in 0..2 {
            p.step(&fx.db).unwrap();
        }
        let out = p.step(&fx.db).unwrap();
        assert_eq!(texts(&out), [PlayMsg::End { serial: 1, at_ms: T0 + 26_000 }]);
        assert!(p.at_end() && !p.wants_more());
        assert!(p.poll(&fx.db).unwrap().is_empty(), "nothing new");
        // new footage: playing resumes
        fx.add_file(4, 12, "1/main/c1.mp4", T0 + 30_000, 0, 1, false);
        let out = p.poll(&fx.db).unwrap();
        assert_eq!(texts(&out), [PlayMsg::Jump { serial: 1, from_ms: T0 + 26_000, to_ms: T0 + 30_000 }]);
        assert_eq!(bins(&out).len(), 1);
    }

    /// A file retention deleted while its rows were loaded: the client is told of the hole, and
    /// a timeline never starts on footage that is not there.
    #[test]
    fn a_file_gone_meanwhile_is_a_hole() {
        let fx = Fx::new();
        let mut p = Player::new(1, fx.root.clone(), vec![VideoCodec::H264]);
        p.seek(&fx.db, T0, 1, false).unwrap();
        p.step(&fx.db).unwrap();
        std::fs::remove_file(fx.root.join("1/main/a2.mp4")).unwrap();
        let out = p.step(&fx.db).unwrap();
        assert_eq!(texts(&out), [PlayMsg::Jump { serial: 1, from_ms: T0 + 4_000, to_ms: T0 + 20_000 }]);
        assert_eq!(frag_info(&fx.init(), &bins(&out)[0]).0, 20 * 90_000);
        let out = p.seek(&fx.db, T0 + 5_000, 2, false).unwrap();
        let t = texts(&out);
        let [PlayMsg::Hello(h)] = &t[..] else { panic!("one hello: {t:?}") };
        assert_eq!((h.start_ms, h.origin_ms), (T0 + 20_000, T0 + 20_000));
        assert_eq!(bins(&out).len(), 2, "one init and the first fragment");
    }

    #[test]
    fn absurd_times_from_a_client_do_not_overflow() {
        let fx = Fx::new();
        let mut p = Player::new(1, fx.root.clone(), vec![VideoCodec::H264]);
        let out = p.seek(&fx.db, u64::MAX, 1, false).unwrap();
        assert!(matches!(texts(&out)[..], [PlayMsg::End { serial: 1, .. }]), "{out:?}");
        p.ack(1, u64::MAX);
        p.rate(f32::INFINITY);
        assert!(!p.wants_more());
        p.seek(&fx.db, T0, 2, false).unwrap();
        p.ack(2, u64::MAX);
        assert!(p.wants_more(), "a playhead past the end asks for all that follows");
        let rows = footage::rows_from(&fx.db.lock().unwrap(), 1, u64::MAX, u64::MAX, 10).unwrap();
        assert!(rows.is_empty());
        assert_eq!(footage::locate(&rows, u64::MAX), None);
    }

    #[test]
    fn the_window_follows_acks_and_rate_and_seeks_restart() {
        let fx = Fx::new();
        let mut p = Player::new(1, fx.root.clone(), vec![VideoCodec::H264]);
        p.seek(&fx.db, T0, 1, false).unwrap();
        // 6 s ahead of the seek: fragments at 0, 2, 4, 6 s, then wait
        let mut n = 1;
        while p.wants_more() {
            p.step(&fx.db).unwrap();
            n += 1;
        }
        assert_eq!(n, 4);
        p.ack(1, T0 + 2_000);
        assert!(p.wants_more());
        p.ack(0, T0 + 20_000);
        p.step(&fx.db).unwrap();
        assert!(!p.wants_more(), "an old serial's ack is ignored");
        p.ack(1, 16_000);
        assert!(p.wants_more(), "a decode-time ack counts from the origin");
        // rate 8: key frames only from the next fragment (one sample each)
        p.rate(8.0);
        assert!(p.keyframes_only());
        let out = p.step(&fx.db).unwrap();
        let init = fx.init();
        assert_eq!(frag_info(&init, &bins(&out)[0]).1, 1);
        // a new seek starts a new timeline with its serial
        let out = p.seek(&fx.db, T0 + 21_000, 2, true).unwrap();
        let PlayMsg::Hello(h) = &texts(&out)[0] else { panic!() };
        assert_eq!((h.serial, h.start_ms, h.keyframes_only), (2, T0 + 20_000, true));
        // nothing there at all, or only before: no footage / end
        assert_eq!(p.seek(&fx.db, T0 + 99_000, 3, false).unwrap(), [Out::Text(PlayMsg::End { serial: 3, at_ms: T0 + 99_000 })]);
        let mut q = Player::new(2, fx.root.clone(), vec![VideoCodec::H264]);
        assert_eq!(q.seek(&fx.db, T0, 1, false).unwrap_err().0, PlayErrorCode::NoFootage);
        let mut h265 = Player::new(1, fx.root.clone(), vec![VideoCodec::H265]);
        assert_eq!(h265.seek(&fx.db, T0, 1, false).unwrap_err().0, PlayErrorCode::UnsupportedCodec);
    }

    #[test]
    fn an_open_files_tail_is_played_past_the_index() {
        let fx = Fx::new();
        // file d1: 3 GOPs on disk, the index knows only the first
        fx.add_file(5, 13, "1/main/d1.mp4", T0 + 40_000, 0, 3, true);
        let mut p = Player::new(1, fx.root.clone(), vec![VideoCodec::H264]);
        let out = p.seek(&fx.db, T0 + 43_000, 1, false).unwrap();
        let PlayMsg::Hello(h) = &texts(&out)[0] else { panic!() };
        assert_eq!(h.start_ms, T0 + 42_000);
        p.step(&fx.db).unwrap();
        assert_eq!(texts(&p.step(&fx.db).unwrap()), [PlayMsg::End { serial: 1, at_ms: T0 + 46_000 }]);
    }

    #[test]
    fn query_codecs() {
        assert_eq!(codecs_of(&"/x/play?codecs=h264%2Ch265".parse().unwrap()), [VideoCodec::H264, VideoCodec::H265]);
        assert_eq!(codecs_of(&"/x/play".parse().unwrap()), [VideoCodec::H264]);
    }

    /// End to end over the plugin socket: rights before the upgrade, seek, window, ack, end.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_socket_plays_a_seek_to_the_end() {
        use crate::server::{PeerChecked, USER_HEADER, allowed_uids};
        use rynas_api_types::PrincipalKind;
        use rynas_api_types::surveillance::internal::{AccessFile, AccessUser, StorageFile};
        use rynas_api_types::surveillance::{Camera, CameraRights, PermissionEntry};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::{UnixListener, UnixStream};

        fn client_frame(opcode: u8, payload: &[u8]) -> Vec<u8> {
            assert!(payload.len() < 126);
            let mask = [0x12u8, 0x34, 0x56, 0x78];
            let mut f = vec![0x80 | opcode, 0x80 | payload.len() as u8];
            f.extend_from_slice(&mask);
            f.extend(payload.iter().enumerate().map(|(i, b)| b ^ mask[i % 4]));
            f
        }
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
        async fn read_msg(s: &mut UnixStream) -> PlayMsg {
            let (op, p) = read_frame(s).await;
            assert_eq!(op, 0x1, "a text frame: {} bytes", p.len());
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
            let read = async {
                while !head.ends_with(b"\r\n\r\n") {
                    s.read_exact(&mut b).await.unwrap();
                    head.push(b[0]);
                }
            };
            tokio::time::timeout(Duration::from_secs(5), read).await.expect("an answer in time");
            (s, String::from_utf8(head).unwrap())
        }

        let fx = Fx::new();
        let dir = fx._dir.path();
        let ctx = Ctx::new(crate::db::open(&dir.join(crate::db::FILE)).unwrap(), "9.9.9").unwrap();
        let sf = dir.join("storage.json");
        std::fs::write(&sf, serde_json::to_vec(&StorageFile { revision: 1, path: fx.root.display().to_string(), volume: "v".into(), folders: Vec::new() }).unwrap()).unwrap();
        ctx.pipeline.storage.set_path(sf);
        ctx.pipeline.storage.reload().unwrap();
        let user = |n: &str, admin| AccessUser { name: n.into(), groups: vec![], admin };
        ctx.access.replace(AccessFile { revision: 1, users: vec![user("ann", true), user("bob", false), user("cid", false)] });
        ctx.registry.put(crate::camera::Entry { camera: Camera { id: 1, name: "Camera 1".into(), ..Default::default() }, ..Default::default() });
        ctx.registry.set_grants(vec![PermissionEntry { camera_id: Some(1), kind: PrincipalKind::User, name: "cid".into(), rights: CameraRights { live: true, ..Default::default() } }]);
        let sock = dir.join("s.sock");
        let listener = PeerChecked { listener: UnixListener::bind(&sock).unwrap(), allowed: allowed_uids() };
        let server = tokio::spawn(crate::server::serve(listener, ctx, Duration::from_secs(30)));

        for (u, path, want) in [(None, "cameras/1/play", "401"), (Some("bob"), "cameras/1/play", "404"), (Some("cid"), "cameras/1/play", "403"), (Some("ann"), "cameras/9/play", "404")] {
            let (_, head) = upgrade(&sock, path, u).await;
            assert!(head.starts_with(&format!("HTTP/1.1 {want}")), "{u:?} {path}: {head}");
        }
        let (mut s, head) = upgrade(&sock, "cameras/1/play?codecs=h264", Some("ann")).await;
        assert!(head.starts_with("HTTP/1.1 101"), "{head}");
        let seek = format!(r#"{{"type":"seek","t_ms":{T0},"serial":1}}"#);
        let started = std::time::Instant::now();
        s.write_all(&client_frame(0x1, seek.as_bytes())).await.unwrap();
        let PlayMsg::Hello(h) = read_msg(&mut s).await else { panic!("hello") };
        assert_eq!((h.serial, h.start_ms), (1, T0));
        assert_eq!(read_frame(&mut s).await.0, 0x2, "init");
        assert_eq!(read_frame(&mut s).await.0, 0x2, "first fragment");
        eprintln!("seek to the first fragment over the socket: {:?}", started.elapsed());
        // the window (6 s): 0, 2, 4, 6 s, then nothing until an ack
        for _ in 0..3 {
            assert_eq!(read_frame(&mut s).await.0, 0x2);
        }
        let mut b = [0u8; 1];
        assert!(tokio::time::timeout(Duration::from_millis(300), s.read_exact(&mut b)).await.is_err(), "held by the window");
        let ack = format!(r#"{{"type":"ack","serial":1,"at_ms":{}}}"#, T0 + 30_000);
        s.write_all(&client_frame(0x1, ack.as_bytes())).await.unwrap();
        assert_eq!(read_msg(&mut s).await, PlayMsg::Jump { serial: 1, from_ms: T0 + 8000, to_ms: T0 + 20_000 });
        for _ in 0..3 {
            assert_eq!(read_frame(&mut s).await.0, 0x2);
        }
        assert_eq!(read_msg(&mut s).await, PlayMsg::End { serial: 1, at_ms: T0 + 26_000 });
        s.write_all(&client_frame(0x8, &[0x03, 0xe8])).await.unwrap();
        server.abort();
    }
}
