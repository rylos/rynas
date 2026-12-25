//! The RTSP sessions (retina, D-SV-RTSP): one task per camera stream feeding its
//! [`StreamHub`] (`docs/surveillance/01-architecture.md` §5, package I of
//! `docs/surveillance/v2-work-packages.md`).
//!
//! A session: `DESCRIBE` (the camera's credentials through retina's `Credentials`, never in the
//! URL) → `SETUP` of the first H.264/H.265 video stream, RTP over TCP interleaved,
//! [`FrameFormat::MP4`] (4-byte length-prefixed NAL units, parameter sets out of band) →
//! `PLAY` → demuxed frames → [`Frame`]s pushed to the hub. Times follow the camera's RTP clock,
//! anchored to the NAS clock on the least-delayed frame ([`Clock`], D-SV-CLOCK). A lost session pushes [`HubItem::Lost`] and
//! reconnects with a back-off of 1 s doubling to 30 s (reset after a session that ran a
//! minute); the reason stays for [`Sessions::error`]. Stopping drops the session: retina then
//! sends `TEARDOWN` on the open connection (`TeardownPolicy::Auto` over TCP), which
//! [`Sessions::shutdown`] waits for.
//!
//! How mature clients do it, followed here: Moonfire NVR's `server/src/stream.rs` (MIT/Apache)
//! opens retina sessions with a [`SessionGroup`], waits for stale sessions of the group before
//! reconnecting (old live555 servers keep a dropped TCP session alive) and plays with
//! `enforce_timestamps_with_max_jump_secs(10)`, so a camera's RTP clock jump ends the session
//! instead of producing frames with wild times.
//!
//! Idle (D-SV-IDLE): RAM only, nothing written; logs only when a stream connects, is lost or
//! fails with a reason different from the last one logged.

use std::collections::HashMap;
use std::num::NonZeroU32;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bytes::Bytes;
use futures_util::StreamExt;
use retina::client::{PlayOptions, Session, SessionGroup, SessionOptions, SetupOptions, Transport};
use retina::codec::{CodecItem, FrameFormat, ParametersRef};
use rynas_api_types::surveillance::{Camera, CameraAddress, CameraError, CameraErrorCode, StreamRole, VideoCodec};
use tokio::sync::watch;
use tokio::task::JoinHandle;

use super::{HubItem, StreamHub};
use crate::drivers::{Credentials, http::redact, now_ms};
use crate::media::{Frame, TICKS_PER_S, VideoParams, now_90k};

/// First reconnect delay.
const BACKOFF_MIN: Duration = Duration::from_secs(1);
/// Longest reconnect delay.
const BACKOFF_MAX: Duration = Duration::from_secs(30);
/// A session that ran this long resets the back-off.
const BACKOFF_RESET: Duration = Duration::from_secs(60);
/// Each of `DESCRIBE`, `SETUP` and `PLAY` must answer within this.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);
/// No video frame for this long: the session is lost (a stalled camera).
const STALL_TIMEOUT: Duration = Duration::from_secs(20);
/// A restart waits this long for the previous session of the stream to close.
const STOP_WAIT: Duration = Duration::from_secs(5);
/// How long a stale session of an old live555 server is waited for before reconnecting (its
/// expiry, 65 s in retina).
const STALE_WAIT: Duration = Duration::from_secs(70);
/// The most an RTP timestamp may jump forward between frames (Moonfire NVR's value).
const MAX_JUMP_S: u32 = 10;

/// The camera's credentials as retina takes them (the password is copied for the session's
/// life only).
fn retina_creds(c: &Credentials) -> retina::client::Credentials {
    retina::client::Credentials { username: c.username.clone(), password: c.password.to_string() }
}

/// `rtsp://host:<rtsp_port or 554><path>` from the address the user typed (D-SV-CAMHOST): IPv6
/// literals bracketed, a path without its leading slash given one. Never carries credentials.
pub(crate) fn stream_url(a: &CameraAddress, path: &str) -> Result<url::Url, String> {
    let host = a.host.trim();
    if host.is_empty() || host.contains(['/', '@', '?', '#', ' ']) {
        return Err(format!("not a camera host: {host:?}"));
    }
    let host = if host.contains(':') && !host.starts_with('[') { format!("[{host}]") } else { host.to_string() };
    let path = path.trim();
    let path = if path.starts_with('/') { path.to_string() } else { format!("/{path}") };
    let u = url::Url::parse(&format!("rtsp://{host}:{}{path}", a.rtsp_port.unwrap_or(554))).map_err(|e| format!("not a stream address: {e}"))?;
    if !u.username().is_empty() || u.password().is_some() {
        return Err("the stream address must not hold a login".into());
    }
    Ok(u)
}

/// Frame times on the NAS clock (D-SV-CLOCK, `media` header): the frame's RTP time elapsed
/// since the session's start plus an offset, the **smallest** (NAS receive time − RTP elapsed)
/// seen in the session, i.e. the frame that came with the least delay. Anchoring once at the
/// first frame put every time up to a GOP ahead when a camera (or a relay) sends a buffered GOP
/// on connect: that burst arrives at once, so the offset falls frame by frame while it lasts
/// (each burst frame takes its receive time) and stays at the real-time frames' value after
/// it. A time is thus never after its receive time. Strictly increasing: a time not after the
/// previous one (B-frames in decode order, a camera's bad timestamps) becomes the previous + 1
/// tick and is counted in [`Clock::bumped`]. Within a session the times follow the camera's RTP
/// clock, not small NAS clock steps; at a key frame more than [`DRIFT_MAX_90K`] away from the
/// NAS clock (the camera's clock is slow, or the NAS clock was set) the session is anchored
/// again ([`Clock::drift`]); a fast camera clock lowers the offset by itself.
#[derive(Debug, Default)]
pub(crate) struct Clock {
    /// NAS 90 kHz − RTP elapsed in 90 kHz, the smallest seen since the last anchor.
    offset: Option<i64>,
    last: Option<u64>,
    /// Frames whose time was bumped.
    pub(crate) bumped: u64,
}

/// Largest distance between a key frame's time and the NAS clock before the session is
/// anchored again (a camera's RTP clock drifts from the NAS clock: 100 ppm is 8.6 s a day, more
/// than the pre-roll).
pub(crate) const DRIFT_MAX_90K: u64 = 2 * TICKS_PER_S;

/// What to do about the drift of a key frame's time `t` from the NAS clock `now_90k`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Drift {
    Fine,
    /// The camera's clock is slow: anchor again (the times jump forward, still increasing).
    Behind,
    /// The camera's clock is fast: the times would have to go back; a new session for the
    /// hub (`HubItem::Lost`, then a fresh anchor).
    Ahead,
}

impl Clock {
    /// How far `t` (a key frame's time) is from the NAS clock.
    pub(crate) fn drift(t: u64, now_90k: u64) -> Drift {
        if t + DRIFT_MAX_90K < now_90k {
            Drift::Behind
        } else if t > now_90k + DRIFT_MAX_90K {
            Drift::Ahead
        } else {
            Drift::Fine
        }
    }

    /// Anchors the clock again: the next frame takes the NAS time; with `keep_last` the times
    /// still never go back.
    pub(crate) fn reanchor(&mut self, keep_last: bool) {
        self.offset = None;
        if !keep_last {
            self.last = None;
        }
    }
}

impl Clock {
    /// The time of a frame `elapsed` RTP ticks (at `rate` Hz) after the stream's start,
    /// received at `now_90k` (NAS clock).
    pub(crate) fn time(&mut self, elapsed: i64, rate: u32, now_90k: u64) -> u64 {
        let e = (i128::from(elapsed) * i128::from(TICKS_PER_S) / i128::from(rate.max(1))) as i64;
        let c = (now_90k as i64).saturating_sub(e);
        let off = match self.offset {
            Some(o) if o <= c => o,
            _ => c,
        };
        self.offset = Some(off);
        let t = off.saturating_add(e).max(0) as u64;
        let t = match self.last {
            Some(l) if t <= l => {
                self.bumped += 1;
                l + 1
            }
            _ => t,
        };
        self.last = Some(t);
        t
    }
}

/// What a session task needs.
#[derive(Debug, Clone)]
struct Target {
    camera_id: u64,
    role: StreamRole,
    url: url::Url,
    creds: Option<Credentials>,
}

impl Target {
    /// The stream of `camera`'s `role`, or why there is none.
    fn of(camera: &Camera, role: StreamRole, creds: Option<Credentials>) -> Result<Self, CameraError> {
        let name = role_name(role);
        let path = camera.streams.iter().find(|s| s.role == role).map(|s| s.url_path.trim()).filter(|p| !p.is_empty());
        let Some(path) = path else { return Err(error(CameraErrorCode::Unsupported, format!("the camera has no {name} stream"))) };
        let url = stream_url(&camera.address, path).map_err(|e| error(CameraErrorCode::StreamFailed, e))?;
        Ok(Self { camera_id: camera.id, role, url, creds })
    }

    /// Same address and login (nothing to restart).
    fn same(&self, other: &Target) -> bool {
        self.url == other.url
            && match (&self.creds, &other.creds) {
                (None, None) => true,
                (Some(a), Some(b)) => a.username == b.username && *a.password == *b.password,
                _ => false,
            }
    }
}

fn role_name(role: StreamRole) -> &'static str {
    match role {
        StreamRole::Main => "main",
        StreamRole::Sub => "sub",
    }
}

fn error(code: CameraErrorCode, message: impl Into<String>) -> CameraError {
    CameraError { code, message: message.into(), at_ms: now_ms() }
}

/// A retina error as the camera's error: the first line only (the rest is connection
/// context), with the password redacted should a server echo it.
fn session_error(e: &retina::Error, t: &Target) -> CameraError {
    match e.status_code() {
        Some(401) if t.creds.is_some() => error(CameraErrorCode::BadCredentials, "the camera refused the user name or password for the video stream"),
        Some(401) => error(CameraErrorCode::NoCredentials, "the video stream needs the camera's user name and password"),
        Some(404) => error(CameraErrorCode::StreamFailed, format!("the camera has no video stream at {}", t.url.path())),
        Some(s) => error(CameraErrorCode::StreamFailed, format!("the camera answered {s} to the video stream request")),
        None => {
            let text = e.to_string();
            let first = text.lines().next().unwrap_or_default().trim();
            error(CameraErrorCode::StreamFailed, redact(&format!("video stream: {first}"), t.creds.as_ref()))
        }
    }
}

/// The codec rynas records for a stream's encoding name (retina's, lower case).
fn recorded_codec(encoding: &str) -> Option<VideoCodec> {
    match encoding {
        "h264" => Some(VideoCodec::H264),
        "h265" => Some(VideoCodec::H265),
        _ => None,
    }
}

/// The first H.264/H.265 video stream, or why none can be recorded.
fn pick_video(streams: &[retina::client::Stream]) -> Result<(usize, VideoCodec), CameraError> {
    let found = streams.iter().enumerate().find_map(|(i, s)| if s.media() == "video" { recorded_codec(s.encoding_name()).map(|c| (i, c)) } else { None });
    if let Some(v) = found {
        return Ok(v);
    }
    let msg = match streams.iter().find(|s| s.media() == "video") {
        Some(s) if s.encoding_name() == "jpeg" => "the camera sends MJPEG video, which is not recorded: choose H.264 or H.265 on the camera".to_string(),
        Some(s) => format!("the camera sends {} video, which is not recorded: choose H.264 or H.265 on the camera", s.encoding_name()),
        None => "the stream has no video".to_string(),
    };
    Err(error(CameraErrorCode::Unsupported, msg))
}

/// The stream's parameters as [`VideoParams`], the previous `Arc` kept when they are equal.
fn video_params(stream: &retina::client::Stream, codec: VideoCodec, prev: Option<&Arc<VideoParams>>) -> Option<Arc<VideoParams>> {
    let Some(ParametersRef::Video(v)) = stream.parameters() else { return None };
    let (width, height) = v.pixel_dimensions();
    let p = VideoParams { codec, record: Bytes::copy_from_slice(v.extra_data()), width, height, rfc6381: v.rfc6381_codec().to_string() };
    match prev {
        Some(old) if **old == p => Some(old.clone()),
        _ => Some(Arc::new(p)),
    }
}

/// Last session errors by stream.
type Errors = Arc<Mutex<HashMap<(u64, StreamRole), CameraError>>>;

/// One running session task.
struct Running {
    target: Target,
    stop: watch::Sender<bool>,
    task: JoinHandle<()>,
}

/// The running sessions.
#[derive(Default)]
pub struct Sessions {
    running: Mutex<HashMap<(u64, StreamRole), Running>>,
    errors: Errors,
    /// Every session of the daemon: stale sessions waited for, `TEARDOWN`s awaited at the stop.
    group: Arc<SessionGroup>,
    /// Told the camera id when a session could not connect ([`Sessions::on_connect_failure`]).
    connect_failed: Arc<std::sync::OnceLock<ConnectFailed>>,
}

/// Called with the camera id when a stream's connection fails (refused, unreachable): the
/// pipeline then asks the camera for its RTSP port (`crate::rtsp_port`, rate-limited there).
pub type ConnectFailed = Arc<dyn Fn(u64) + Send + Sync>;

impl Sessions {
    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<(u64, StreamRole), Running>> {
        self.running.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Sets what is told about connections that fail (once; later calls change nothing).
    pub fn on_connect_failure(&self, f: ConnectFailed) {
        let _ = self.connect_failed.set(f);
    }

    fn set_error(&self, key: (u64, StreamRole), e: Option<CameraError>) {
        let mut errors = self.errors.lock().unwrap_or_else(|e| e.into_inner());
        match e {
            Some(e) => errors.insert(key, e),
            None => errors.remove(&key),
        };
    }

    /// Starts or restarts the session feeding `hub` (`hub.camera_id`, `hub.role`). A session
    /// already running with the same address and login is kept (a pre-roll change needs no
    /// new session); otherwise the previous one is stopped and the new one starts once it has
    /// closed.
    pub fn start(&self, camera: &Camera, creds: Option<Credentials>, hub: Arc<StreamHub>) {
        let key = (hub.camera_id, hub.role);
        let mut running = self.lock();
        let target = match Target::of(camera, hub.role, creds) {
            Ok(t) => t,
            Err(e) => {
                if let Some(r) = running.remove(&key) {
                    let _ = r.stop.send(true);
                }
                drop(running);
                self.set_error(key, Some(e));
                return;
            }
        };
        if running.get(&key).is_some_and(|r| !r.task.is_finished() && r.target.same(&target)) {
            return;
        }
        let Ok(rt) = tokio::runtime::Handle::try_current() else {
            drop(running);
            self.set_error(key, Some(error(CameraErrorCode::StreamFailed, "the video stream could not be started")));
            return;
        };
        let prev = running.remove(&key).map(|r| {
            let _ = r.stop.send(true);
            r.task
        });
        self.set_error(key, None);
        let (tx, rx) = watch::channel(false);
        let task = rt.spawn(run(target.clone(), hub, self.errors.clone(), self.group.clone(), self.connect_failed.clone(), rx, prev));
        running.insert(key, Running { target, stop: tx, task });
    }

    /// Stops every session of the camera (TEARDOWN) and forgets its errors.
    pub fn stop(&self, camera_id: u64) {
        let mut running = self.lock();
        let keys: Vec<_> = running.keys().filter(|(c, _)| *c == camera_id).copied().collect();
        for k in keys {
            if let Some(r) = running.remove(&k) {
                let _ = r.stop.send(true);
            }
        }
        drop(running);
        self.errors.lock().unwrap_or_else(|e| e.into_inner()).retain(|(c, _), _| *c != camera_id);
    }

    /// Stops one stream's session (TEARDOWN) and forgets its error (V3: a live-only stream
    /// whose last viewer left).
    pub fn stop_role(&self, key: (u64, StreamRole)) {
        if let Some(r) = self.lock().remove(&key) {
            let _ = r.stop.send(true);
        }
        self.errors.lock().unwrap_or_else(|e| e.into_inner()).remove(&key);
    }

    /// One stream's last session error, `None` while it streams.
    pub fn role_error(&self, key: (u64, StreamRole)) -> Option<CameraError> {
        self.errors.lock().unwrap_or_else(|e| e.into_inner()).get(&key).cloned()
    }

    /// The camera's last session error (the main stream's first), `None` while it streams.
    pub fn error(&self, camera_id: u64) -> Option<CameraError> {
        let errors = self.errors.lock().unwrap_or_else(|e| e.into_inner());
        [StreamRole::Main, StreamRole::Sub].into_iter().find_map(|r| errors.get(&(camera_id, r)).cloned())
    }

    /// Stops every session, waiting at most `wait` for them to close and their `TEARDOWN`s.
    pub async fn shutdown(&self, wait: Duration) {
        let all: Vec<Running> = self.lock().drain().map(|(_, r)| r).collect();
        let deadline = tokio::time::Instant::now() + wait;
        for r in &all {
            let _ = r.stop.send(true);
        }
        for r in all {
            let _ = tokio::time::timeout_at(deadline, r.task).await;
        }
        let _ = tokio::time::timeout_at(deadline, self.group.await_teardown()).await;
    }
}

/// Resolves when the stop flag is set (or its sender is gone).
async fn stopped(stop: &mut watch::Receiver<bool>) {
    let _ = stop.wait_for(|s| *s).await;
}

/// What was logged last for a stream (logs only on a change).
#[derive(Debug, Default)]
struct LogState {
    connected: bool,
    last_error: Option<String>,
}

/// The session task of one stream: connect, stream, reconnect until stopped.
async fn run(
    t: Target,
    hub: Arc<StreamHub>,
    errors: Errors,
    group: Arc<SessionGroup>,
    connect_failed: Arc<std::sync::OnceLock<ConnectFailed>>,
    mut stop: watch::Receiver<bool>,
    prev: Option<JoinHandle<()>>,
) {
    if let Some(p) = prev {
        let _ = tokio::time::timeout(STOP_WAIT, p).await;
    }
    let key = (t.camera_id, t.role);
    let name = format!("camera {} {} stream", t.camera_id, role_name(t.role));
    let mut log = LogState::default();
    let mut backoff = BACKOFF_MIN;
    loop {
        if *stop.borrow() {
            break;
        }
        // an old live555 server may still stream a session this process dropped: wait for it
        // to expire or be torn down first (Moonfire NVR does the same)
        let stale = group.stale_sessions();
        if stale.num_sessions > 0 {
            tokio::select! {
                _ = tokio::time::timeout(STALE_WAIT, group.await_stale_sessions(&stale)) => {}
                _ = stopped(&mut stop) => break,
            }
        }
        let began = Instant::now();
        let failed = tokio::select! {
            e = session(&t, &hub, &errors, &group, &mut log, &name) => e,
            _ = stopped(&mut stop) => break,
        };
        if hub.health().connected {
            hub.push(HubItem::Lost { at_ms: now_ms() });
        }
        if log.connected {
            tracing::warn!("{name}: lost: {}", failed.message);
        } else if log.last_error.as_deref() != Some(failed.message.as_str()) {
            tracing::warn!("{name}: {}", failed.message);
        }
        log.connected = false;
        log.last_error = Some(failed.message.clone());
        if crate::rtsp_port::is_connect_failure(&failed.message)
            && let Some(f) = connect_failed.get()
        {
            f(t.camera_id);
        }
        errors.lock().unwrap_or_else(|e| e.into_inner()).insert(key, failed);
        if began.elapsed() >= BACKOFF_RESET {
            backoff = BACKOFF_MIN;
        }
        tokio::select! {
            _ = tokio::time::sleep(backoff) => {}
            _ = stopped(&mut stop) => break,
        }
        backoff = (backoff * 2).min(BACKOFF_MAX);
    }
    // stopped (or restarted): the session was dropped above, retina sends its TEARDOWN
    if hub.health().connected {
        hub.push(HubItem::Lost { at_ms: now_ms() });
    }
}

/// One session from `DESCRIBE` to its end; returns why it ended (it never ends otherwise).
async fn session(t: &Target, hub: &StreamHub, errors: &Errors, group: &Arc<SessionGroup>, log: &mut LogState, name: &str) -> CameraError {
    let timed_out = |what: &str| error(CameraErrorCode::StreamFailed, format!("video stream: no answer to {what} within {} s", REQUEST_TIMEOUT.as_secs()));
    let opts = SessionOptions::default()
        .creds(t.creds.as_ref().map(retina_creds))
        .session_group(group.clone())
        .user_agent(concat!("rynas-surveillance/", env!("CARGO_PKG_VERSION")).to_string());
    let mut s = match tokio::time::timeout(REQUEST_TIMEOUT, Session::describe(t.url.clone(), opts)).await {
        Err(_) => return timed_out("DESCRIBE"),
        Ok(Err(e)) => return session_error(&e, t),
        Ok(Ok(s)) => s,
    };
    let (i, codec) = match pick_video(s.streams()) {
        Ok(v) => v,
        Err(e) => return e,
    };
    let setup = SetupOptions::default().transport(Transport::Tcp(Default::default())).frame_format(FrameFormat::MP4);
    match tokio::time::timeout(REQUEST_TIMEOUT, s.setup(i, setup)).await {
        Err(_) => return timed_out("SETUP"),
        Ok(Err(e)) => return session_error(&e, t),
        Ok(Ok(())) => {}
    }
    let play = PlayOptions::default().enforce_timestamps_with_max_jump_secs(NonZeroU32::new(MAX_JUMP_S).unwrap_or(NonZeroU32::MIN));
    let playing = match tokio::time::timeout(REQUEST_TIMEOUT, s.play(play)).await {
        Err(_) => return timed_out("PLAY"),
        Ok(Err(e)) => return session_error(&e, t),
        Ok(Ok(p)) => p,
    };
    let mut d = match playing.demuxed() {
        Ok(d) => d,
        Err(e) => return session_error(&e, t),
    };
    let mut clock = Clock::default();
    let mut params: Option<Arc<VideoParams>> = None;
    let mut first = true;
    // counted from the last frame handed on: a camera whose video stopped may go on sending
    // RTCP reports, and frames without parameters are nothing to record
    let mut last_frame = tokio::time::Instant::now();
    loop {
        let item = match tokio::time::timeout_at(last_frame + STALL_TIMEOUT, d.next()).await {
            Err(_) => return error(CameraErrorCode::StreamFailed, format!("video stream: no frame for {} s", STALL_TIMEOUT.as_secs())),
            Ok(None) => return error(CameraErrorCode::StreamFailed, "video stream: the camera ended it"),
            Ok(Some(Err(e))) => return session_error(&e, t),
            Ok(Some(Ok(item))) => item,
        };
        let CodecItem::VideoFrame(f) = item else { continue };
        if f.stream_id() != i {
            continue;
        }
        if params.is_none() || f.has_new_parameters() {
            params = d.streams().get(i).and_then(|st| video_params(st, codec, params.as_ref()));
        }
        // no parameters yet: nothing decodable can be recorded
        let Some(p) = params.clone() else { continue };
        if first {
            first = false;
            errors.lock().unwrap_or_else(|e| e.into_inner()).remove(&(t.camera_id, t.role));
            if !log.connected {
                tracing::info!("{name}: connected ({}, {}x{})", p.rfc6381, p.width, p.height);
            }
            log.connected = true;
            log.last_error = None;
        }
        let ts = f.timestamp();
        let key = f.is_random_access_point();
        let now = now_90k();
        let mut time_90k = clock.time(ts.elapsed(), ts.clock_rate().get(), now);
        // the camera's RTP clock drifts from the NAS clock: checked at key frames (a new
        // anchor there starts a clean GOP)
        if key {
            match Clock::drift(time_90k, now) {
                Drift::Fine => {}
                Drift::Behind => {
                    if now - time_90k > u64::from(MAX_JUMP_S) * TICKS_PER_S {
                        // the NAS clock was set forward: a hole, not one frame that long
                        hub.push(HubItem::Lost { at_ms: time_90k / 90 });
                    }
                    clock.reanchor(true);
                    time_90k = clock.time(ts.elapsed(), ts.clock_rate().get(), now);
                }
                Drift::Ahead => {
                    tracing::info!("{name}: the camera's clock ran ahead of the NAS by more than {} s: anchored again", DRIFT_MAX_90K / TICKS_PER_S);
                    hub.push(HubItem::Lost { at_ms: now / 90 });
                    clock.reanchor(false);
                    time_90k = clock.time(ts.elapsed(), ts.clock_rate().get(), now);
                }
            }
        }
        hub.push(HubItem::Frame(Arc::new(Frame { time_90k, key, data: Bytes::from(f.into_data()), params: p })));
        last_frame = tokio::time::Instant::now();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine as _;
    use rynas_api_types::surveillance::StreamInfo;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};

    #[test]
    fn stream_urls_come_from_the_typed_address() {
        let mut a = CameraAddress { host: "cam.example".into(), ..Default::default() };
        assert_eq!(stream_url(&a, "/videoMain").unwrap().as_str(), "rtsp://cam.example:554/videoMain");
        a.rtsp_port = Some(8554);
        assert_eq!(stream_url(&a, "Streaming/Channels/101?transportmode=unicast").unwrap().as_str(), "rtsp://cam.example:8554/Streaming/Channels/101?transportmode=unicast");
        a.host = "fd00::10".into();
        assert_eq!(stream_url(&a, "/main").unwrap().as_str(), "rtsp://[fd00::10]:8554/main");
        for bad in ["", "user:pw@cam", "cam/x"] {
            a.host = bad.into();
            assert!(stream_url(&a, "/main").is_err(), "{bad}");
        }
    }

    #[test]
    fn times_follow_the_rtp_clock_and_strictly_increase() {
        let mut c = Clock::default();
        let nas = 1_765_000_000 * TICKS_PER_S;
        // the RTP clock starts anywhere: only the elapsed time counts
        assert_eq!(c.time(1000, 90_000, nas), nas);
        assert_eq!(c.time(1000 + 3600, 90_000, nas + 3600 + 500), nas + 3600, "a later arrival does not move the times");
        // a timestamp going back (decode order) is bumped by one tick and counted
        assert_eq!(c.time(1000 + 1800, 90_000, nas + 4500), nas + 3601);
        assert_eq!(c.time(1000 + 3600, 90_000, nas + 5000), nas + 3602);
        assert_eq!(c.bumped, 2);
        assert_eq!(c.time(1000 + 7200, 90_000, nas + 7300), nas + 7200);
        // another clock rate converts to 90 kHz
        let mut c = Clock::default();
        c.time(0, 1000, nas);
        assert_eq!(c.time(40, 1000, nas + 3700), nas + 3600);
    }

    /// A camera (or relay) that sends its buffered GOP at once on connect, then real time:
    /// the times end up at the capture time + the network delay, not a GOP ahead.
    #[test]
    fn a_buffered_gop_on_connect_does_not_put_the_times_ahead() {
        let mut c = Clock::default();
        let t0 = 1_765_000_000 * TICKS_PER_S;
        let base = 123_456_i64;
        let delay = 900; // 10 ms
        let capture = |k: u64| t0 + k * 3600;
        let mut last = 0;
        for k in 0..300u64 {
            // frames 0..50 (2 s at 25 fps) were buffered: they arrive at once, 20 µs apart, just
            // before frame 50; then real time with up to 6 ms of jitter
            let now = if k <= 50 { capture(50) + delay - (50 - k) * 2 } else { capture(k) + delay + (k % 7) * 90 };
            let t = c.time(base + (k * 3600) as i64, 90_000, now);
            assert!(t > last, "strictly increasing at {k}");
            assert!(t <= now, "never after its receive time at {k}");
            if k >= 50 {
                assert_eq!(t, capture(k) + delay, "real-time frame {k} on the capture clock");
            }
            last = t;
        }
        assert_eq!(c.bumped, 0);
    }

    #[test]
    fn a_drifting_camera_clock_is_anchored_again() {
        let nas = 1_765_000_000 * TICKS_PER_S;
        assert_eq!(Clock::drift(nas, nas + DRIFT_MAX_90K), Drift::Fine);
        assert_eq!(Clock::drift(nas, nas + DRIFT_MAX_90K + 1), Drift::Behind);
        assert_eq!(Clock::drift(nas + DRIFT_MAX_90K + 1, nas), Drift::Ahead);
        let mut c = Clock::default();
        assert_eq!(c.time(0, 90_000, nas), nas);
        // slow camera: one second of RTP time while the NAS saw four
        let t = c.time(90_000, 90_000, nas + 4 * TICKS_PER_S);
        assert_eq!(Clock::drift(t, nas + 4 * TICKS_PER_S), Drift::Behind);
        c.reanchor(true);
        assert_eq!(c.time(90_000, 90_000, nas + 4 * TICKS_PER_S), nas + 4 * TICKS_PER_S);
        // fast camera: times would go back; a fresh anchor forgets the last time
        c.reanchor(false);
        assert_eq!(c.time(10 * 90_000, 90_000, nas + 5 * TICKS_PER_S), nas + 5 * TICKS_PER_S);
    }

    #[test]
    fn targets_come_from_the_camera_streams() {
        let cam = camera(554, "/main");
        let t = Target::of(&cam, StreamRole::Main, bench()).unwrap();
        assert_eq!(t.url.as_str(), "rtsp://127.0.0.1:554/main");
        assert!(t.same(&Target::of(&cam, StreamRole::Main, bench()).unwrap()));
        assert!(!t.same(&Target::of(&cam, StreamRole::Main, None).unwrap()), "another login restarts");
        let e = Target::of(&cam, StreamRole::Sub, None).unwrap_err();
        assert_eq!(e.code, CameraErrorCode::Unsupported);
        assert!(e.message.contains("sub"), "{e:?}");
    }

    // ------------------------------------------------------------ an in-process RTSP server

    /// A 64x64 H.264 baseline SPS and its PPS (x264 output).
    const SPS: &[u8] = &[0x67, 0x42, 0xc0, 0x0a, 0xd9, 0x04, 0x26, 0xc0, 0x44, 0x00, 0x00, 0x03, 0x00, 0x04, 0x00, 0x00, 0x03, 0x00, 0xc8, 0x3c, 0x48, 0x99, 0x20];
    const PPS: &[u8] = &[0x68, 0xcb, 0x83, 0xcb, 0x20];

    fn camera(port: u16, path: &str) -> Camera {
        Camera {
            id: 7,
            enabled: true,
            address: CameraAddress { host: "127.0.0.1".into(), rtsp_port: Some(port), ..Default::default() },
            streams: vec![StreamInfo { role: StreamRole::Main, url_path: path.into(), ..Default::default() }],
            ..Default::default()
        }
    }

    #[derive(Clone, Default)]
    struct Counters {
        conns: Arc<AtomicUsize>,
        teardowns: Arc<AtomicUsize>,
    }

    /// Serves `/main` (Basic `bench`/`bench-pass`): 25 fps H.264, a key frame every 25 frames,
    /// sent every 5 ms; `frames` per connection, then the connection closes (`None`: forever).
    async fn server(frames: Option<usize>) -> (u16, Counters) {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = l.local_addr().unwrap().port();
        let c = Counters::default();
        let cc = c.clone();
        tokio::spawn(async move {
            while let Ok((s, _)) = l.accept().await {
                cc.conns.fetch_add(1, Ordering::SeqCst);
                tokio::spawn(serve(s, frames, cc.clone()));
            }
        });
        (port, c)
    }

    /// The next whole request in `buf` (interleaved data from the client skipped).
    fn take_request(buf: &mut Vec<u8>) -> Option<String> {
        while buf.first() == Some(&b'$') {
            if buf.len() < 4 {
                return None;
            }
            let n = 4 + usize::from(u16::from_be_bytes([buf[2], buf[3]]));
            if buf.len() < n {
                return None;
            }
            buf.drain(..n);
        }
        let end = buf.windows(4).position(|w| w == b"\r\n\r\n")? + 4;
        let req = String::from_utf8_lossy(&buf[..end]).into_owned();
        buf.drain(..end);
        Some(req)
    }

    fn header<'a>(req: &'a str, name: &str) -> Option<&'a str> {
        req.lines().find_map(|l| l.split_once(':').filter(|(k, _)| k.trim().eq_ignore_ascii_case(name)).map(|(_, v)| v.trim()))
    }

    fn rtp(n: usize) -> Vec<u8> {
        let nal: &[u8] = if n.is_multiple_of(25) { &[0x65, 0x88, 0x84, 0x00, 0x33, 0xff] } else { &[0x41, 0x9a, 0x02, 0x04, 0x11] };
        let mut p = vec![0x80, 0x80 | 96];
        p.extend_from_slice(&(n as u16).to_be_bytes());
        p.extend_from_slice(&(12345u32.wrapping_add(n as u32 * 3600)).to_be_bytes());
        p.extend_from_slice(&0x1234_5678u32.to_be_bytes());
        p.extend_from_slice(nal);
        let mut f = vec![b'$', 0];
        f.extend_from_slice(&(p.len() as u16).to_be_bytes());
        f.extend_from_slice(&p);
        f
    }

    async fn serve(mut s: TcpStream, frames: Option<usize>, c: Counters) {
        let b64 = base64::engine::general_purpose::STANDARD;
        let auth = format!("Basic {}", b64.encode("bench:bench-pass"));
        let sdp = format!(
            "v=0\r\no=- 0 0 IN IP4 127.0.0.1\r\ns=test\r\nt=0 0\r\nm=video 0 RTP/AVP 96\r\na=rtpmap:96 H264/90000\r\n\
             a=fmtp:96 packetization-mode=1;sprop-parameter-sets={},{}\r\na=control:trackID=0\r\n",
            b64.encode(SPS),
            b64.encode(PPS)
        );
        let mut buf = Vec::new();
        let mut tmp = [0u8; 4096];
        let mut playing = false;
        let mut sent = 0usize;
        // real time (25 fps): the clock follows the least-delayed frame, so a faster sender
        // would squeeze the times
        let mut tick = tokio::time::interval(Duration::from_millis(40));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            while let Some(req) = take_request(&mut buf) {
                let mut words = req.split_whitespace();
                let (method, url) = (words.next().unwrap_or_default().to_string(), words.next().unwrap_or_default().to_string());
                let cseq = header(&req, "cseq").unwrap_or("0").to_string();
                let (status, extra, body) = if method == "OPTIONS" {
                    ("200 OK", "Public: OPTIONS, DESCRIBE, SETUP, PLAY, TEARDOWN, GET_PARAMETER\r\n".to_string(), String::new())
                } else if header(&req, "authorization") != Some(auth.as_str()) {
                    ("401 Unauthorized", "WWW-Authenticate: Basic realm=\"test\"\r\n".to_string(), String::new())
                } else if method == "DESCRIBE" {
                    ("200 OK", format!("Content-Base: {url}/\r\nContent-Type: application/sdp\r\n"), sdp.clone())
                } else if method == "SETUP" {
                    ("200 OK", "Transport: RTP/AVP/TCP;unicast;interleaved=0-1\r\nSession: abc123;timeout=60\r\n".to_string(), String::new())
                } else if method == "PLAY" {
                    playing = true;
                    ("200 OK", "Session: abc123\r\n".to_string(), String::new())
                } else if method == "TEARDOWN" {
                    c.teardowns.fetch_add(1, Ordering::SeqCst);
                    ("200 OK", String::new(), String::new())
                } else {
                    ("200 OK", "Session: abc123\r\n".to_string(), String::new())
                };
                let len = if body.is_empty() { String::new() } else { format!("Content-Length: {}\r\n", body.len()) };
                let msg = format!("RTSP/1.0 {status}\r\nCSeq: {cseq}\r\n{extra}{len}\r\n{body}");
                if s.write_all(msg.as_bytes()).await.is_err() || method == "TEARDOWN" {
                    return;
                }
            }
            tokio::select! {
                n = s.read(&mut tmp) => match n {
                    Ok(0) | Err(_) => return,
                    Ok(n) => buf.extend_from_slice(&tmp[..n]),
                },
                _ = tick.tick(), if playing => {
                    if frames.is_some_and(|f| sent >= f) {
                        return;
                    }
                    if s.write_all(&rtp(sent)).await.is_err() {
                        return;
                    }
                    sent += 1;
                }
            }
        }
    }

    fn bench() -> Option<Credentials> {
        Some(Credentials { username: "bench".into(), password: "bench-pass".to_string().into() })
    }

    /// Waits for the next item on `rx`: a frame, or `None` for a loss.
    async fn next(rx: &mut tokio::sync::broadcast::Receiver<HubItem>) -> Option<Arc<Frame>> {
        match tokio::time::timeout(Duration::from_secs(5), rx.recv()).await.expect("an item in time").expect("open") {
            HubItem::Frame(f) => Some(f),
            HubItem::Lost { .. } => None,
        }
    }

    #[tokio::test]
    async fn a_session_fills_the_hub_and_tears_down() {
        let (port, c) = server(None).await;
        let s = Sessions::default();
        let hub = StreamHub::new(7, StreamRole::Main, 1);
        let (_, mut rx) = hub.subscribe();
        let before = now_90k();
        s.start(&camera(port, "/main"), bench(), hub.clone());
        let f = next(&mut rx).await.expect("a frame");
        assert!(f.key, "the first frame is the key frame");
        assert_eq!((f.params.codec, f.params.width, f.params.height), (VideoCodec::H264, 64, 64));
        assert!(f.params.rfc6381.starts_with("avc1."), "{:?}", f.params);
        assert!(f.time_90k.abs_diff(before) < 2 * TICKS_PER_S, "anchored to the NAS clock");
        assert_eq!(&f.data[..4], &6u32.to_be_bytes(), "4-byte length prefix");
        let mut last = f.time_90k;
        for _ in 0..40 {
            let g = next(&mut rx).await.expect("a frame");
            // RTP time, 25 fps: a frame arriving late moves nothing; one arriving with less
            // delay than every frame before (the first frames wait for the session's setup)
            // takes its receive time, so a gap is at most one frame
            let d = g.time_90k - last;
            assert!((1..=3600).contains(&d), "RTP time, 25 fps: {d}");
            assert!(Arc::ptr_eq(&g.params, &f.params), "the parameters are shared");
            last = g.time_90k;
        }
        assert!(last - f.time_90k >= 40 * 3600 - TICKS_PER_S / 2, "the RTP clock, not the arrivals: {}", last - f.time_90k);
        assert!(hub.health().connected && s.error(7).is_none());
        // a start with the same address and login keeps the session
        s.start(&camera(port, "/main"), bench(), hub.clone());
        assert_eq!(c.conns.load(Ordering::SeqCst), 1);
        s.shutdown(Duration::from_secs(3)).await;
        assert_eq!(c.teardowns.load(Ordering::SeqCst), 1, "TEARDOWN sent");
        while next(&mut rx).await.is_some() {}
        assert!(!hub.health().connected);
    }

    /// A camera saved without an RTSP port (an older build) on a camera that does not serve
    /// 554: the stream's start asks the camera (ISAPI `adminAccesses`), the port is kept as
    /// read from the camera, the credentials stay, and the stream runs on it.
    #[tokio::test]
    async fn a_camera_saved_without_its_rtsp_port_finds_it() {
        use rynas_api_types::surveillance::internal::{CameraSecret, SecretsDelivery};
        use rynas_api_types::surveillance::{CameraDriver, CameraInput, EventSourceChoice};
        let (rtsp, _) = server(None).await;
        let Some(fake) = crate::drivers::http::testbench::FakeCam::start("abus", &["--rtsp-port", &rtsp.to_string()]) else { return };
        let d = tempfile::tempdir().unwrap();
        let ctx = crate::server::Ctx::new(crate::db::open(&d.path().join(crate::db::FILE)).unwrap(), "9.9.9").unwrap();
        let input = CameraInput {
            name: "Garden".into(),
            enabled: true,
            address: CameraAddress { host: "127.0.0.1".into(), http_port: fake.port, ..Default::default() },
            control: CameraDriver::Isapi,
            events: EventSourceChoice::None,
            streams: vec![StreamInfo { role: StreamRole::Main, url_path: "/main".into(), ..Default::default() }],
            ..Default::default()
        };
        let cam = {
            let c = ctx.db.lock().unwrap();
            let id = crate::camera::store::insert(&c, &input).unwrap();
            crate::camera::store::one(&c, id).unwrap().unwrap()
        };
        let id = cam.id;
        assert_eq!(cam.address.rtsp_port, None);
        ctx.registry.upsert(cam, None);
        let secret = CameraSecret { camera_id: id, username: "bench".into(), password: "bench-pass".into(), updated_ms: 1 };
        ctx.secrets.apply(SecretsDelivery { full: true, secrets: vec![secret], removed: vec![] }, &|_| true);
        ctx.supervisor.attach(&ctx);
        ctx.pipeline.sync(id);
        let t0 = Instant::now();
        let hub = ctx.pipeline.ingest.hub(id, StreamRole::Main).expect("the recorded stream's hub");
        let (_, mut rx) = hub.subscribe();
        let frame = loop {
            assert!(t0.elapsed() < crate::rtsp_port::START_DELAY + Duration::from_secs(20), "no frame from the port read from the camera");
            match tokio::time::timeout(Duration::from_secs(2), rx.recv()).await {
                Ok(Ok(HubItem::Frame(f))) => break f,
                _ => continue,
            }
        };
        assert!(frame.key);
        let e = ctx.registry.get(id).unwrap();
        assert_eq!((e.camera.address.rtsp_port, e.camera.rtsp_port_detected), (Some(rtsp), true));
        {
            let c = ctx.db.lock().unwrap();
            let stored = crate::camera::store::one(&c, id).unwrap().unwrap();
            assert_eq!((stored.address.rtsp_port, stored.rtsp_port_detected), (Some(rtsp), true));
            assert!(crate::camera::store::creds_revoked(&c).unwrap().is_empty(), "not a user's address change");
        }
        assert!(ctx.secrets.has(id), "the credentials stay");
        ctx.pipeline.shutdown(Duration::from_secs(2)).await;
    }

    #[tokio::test]
    async fn a_lost_session_reconnects() {
        let (port, c) = server(Some(30)).await;
        let s = Sessions::default();
        let hub = StreamHub::new(7, StreamRole::Main, 1);
        let (_, mut rx) = hub.subscribe();
        s.start(&camera(port, "/main"), bench(), hub.clone());
        let (mut frames, mut lost) = (0, 0);
        while lost < 1 || frames < 40 {
            match next(&mut rx).await {
                Some(_) => frames += 1,
                None => lost += 1,
            }
        }
        assert!(c.conns.load(Ordering::SeqCst) >= 2, "reconnected");
        assert!(s.error(7).is_none(), "streaming again");
        s.stop(7);
    }

    #[tokio::test]
    async fn a_refused_login_is_reported() {
        let (port, _c) = server(None).await;
        let s = Sessions::default();
        let hub = StreamHub::new(7, StreamRole::Main, 1);
        let wrong = Some(Credentials { username: "bench".into(), password: "nope-pw".to_string().into() });
        s.start(&camera(port, "/main"), wrong, hub.clone());
        let mut e = None;
        for _ in 0..100 {
            e = s.error(7);
            if e.is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let e = e.expect("an error");
        assert_eq!(e.code, CameraErrorCode::BadCredentials, "{e:?}");
        assert!(!e.message.contains("nope-pw"));
        // new credentials restart the session at once and clear the error
        let (_, mut rx) = hub.subscribe();
        s.start(&camera(port, "/main"), bench(), hub.clone());
        assert!(s.error(7).is_none());
        assert!(next(&mut rx).await.is_some());
        s.stop(7);
        assert!(s.error(7).is_none());
    }
}
