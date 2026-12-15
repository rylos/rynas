//! The live player (V3, work package U): one camera stream through the plugin's live WebSocket
//! (`cameras/{id}/live`, [`rynas_api_types::surveillance::LIVE_WS`]) into Media Source
//! Extensions. The server sends a `hello`, the init segment, then one fragment per frame; the
//! player appends them one at a time, stays near the live edge (jump when more than 1.5 s
//! behind, 1.1× when more than 0.6 s), keeps about 10 s behind the playhead and shows the
//! states (connecting, reconnecting with the last picture kept, errors with a back-off retry).
//!
//! A change of stream (tile → single view) opens the new socket into a second `<video>` under
//! the shown one and swaps them at its first frame. A hidden tab closes the sockets; visible
//! again, they open anew. Bench hooks on each `<video>`: `data-first-frame-ms` (from
//! `new WebSocket` to the first `requestVideoFrameCallback`) and `data-frames`.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, VecDeque};
use std::rc::{Rc, Weak};
use std::time::Duration;

use js_sys::{ArrayBuffer, Reflect, Uint8Array};
use leptos::html::Div;
use leptos::prelude::*;
use rynas_api_types::surveillance::{LiveClientMsg, LiveErrorCode, LiveHello, LiveMsg, StreamRole};
use wasm_bindgen::JsCast;
use wasm_bindgen::prelude::*;
use web_sys::{EventTarget, HtmlVideoElement, MediaSource, MessageEvent, SourceBuffer, WebSocket};

use crate::api;
use crate::i18n::t;

/// What `MediaSource.isTypeSupported` is asked for H.264 and H.265.
const H264_TYPE: &str = "video/mp4; codecs=\"avc1.42E01E\"";
const H265_TYPE: &str = "video/mp4; codecs=\"hvc1.1.6.L93.B0\"";
/// Further behind the newest frame than this: jump to it.
const JUMP_S: f64 = 1.5;
/// Further behind than this: play a little faster.
const CATCH_UP_S: f64 = 0.6;
const CATCH_UP_RATE: f64 = 1.1;
/// Playing faster stops this close to the newest frame.
const CAUGHT_UP_S: f64 = 0.3;
/// Where a jump lands, before the newest frame.
const EDGE_S: f64 = 0.2;
/// Video kept behind the playhead.
const KEEP_BEHIND_S: f64 = 10.0;
/// How often old video is removed, ms.
const TRIM_EVERY_MS: f64 = 4000.0;
/// Bytes waiting for the source buffer before the connection counts as broken.
const MAX_QUEUED: usize = 16 << 20;
/// Longest wait between two tries, seconds.
const BACKOFF_MAX_S: u64 = 30;
/// How often the newest fragment received is acknowledged, ms.
const ACK_EVERY_MS: f64 = 250.0;

/// The base media decode time (`moof` > `traf` > `tfdt`, 90 kHz) of a fragment's first bytes.
pub fn tfdt(buf: &[u8]) -> Option<u64> {
    fn find<'a>(mut b: &'a [u8], kind: &[u8; 4]) -> Option<&'a [u8]> {
        while b.len() >= 8 {
            let size = u32::from_be_bytes(b[..4].try_into().ok()?) as usize;
            let end = if size == 0 { b.len() } else { size };
            // a box cut off by the head we read still yields its start (tfdt sits early)
            let body = b.get(8..end.min(b.len()))?;
            if &b[4..8] == kind {
                return Some(body);
            }
            if size < 8 || size > b.len() {
                return None;
            }
            b = &b[size..];
        }
        None
    }
    let t = find(find(find(buf, b"moof")?, b"traf")?, b"tfdt")?;
    match *t.first()? {
        1 => Some(u64::from_be_bytes(t.get(4..12)?.try_into().ok()?)),
        _ => Some(u64::from(u32::from_be_bytes(t.get(4..8)?.try_into().ok()?))),
    }
}

/// What a player shows over its video.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PState {
    /// No picture yet.
    Connecting,
    Playing,
    /// The stream dropped: the last picture stays, a note says it comes back.
    Reconnecting,
    /// No video now; tried again with a back-off.
    Unavailable,
    /// No video and no retry (disabled, forbidden, no codec the browser plays).
    Failed(LiveErrorCode),
    /// This browser has no Media Source Extensions.
    NoSupport,
}

fn now() -> f64 {
    web_sys::window().and_then(|w| w.performance()).map(|p| p.now()).unwrap_or_else(js_sys::Date::now)
}

fn visible() -> bool {
    web_sys::window().and_then(|w| w.document()).map(|d| d.visibility_state() == web_sys::VisibilityState::Visible).unwrap_or(true)
}

/// `MediaSource`, or `ManagedMediaSource` where only that one exists (`true`).
pub(crate) fn media_source() -> Option<(js_sys::Function, bool)> {
    let w = web_sys::window()?;
    for (name, managed) in [("MediaSource", false), ("ManagedMediaSource", true)] {
        if let Ok(v) = Reflect::get(&w, &JsValue::from_str(name))
            && v.is_function()
        {
            return Some((v.unchecked_into(), managed));
        }
    }
    None
}

fn plays(ctor: &js_sys::Function, mime: &str) -> bool {
    Reflect::get(ctor, &JsValue::from_str("isTypeSupported"))
        .ok()
        .and_then(|f| f.dyn_into::<js_sys::Function>().ok())
        .and_then(|f| f.call1(ctor, &JsValue::from_str(mime)).ok())
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
}

/// The codecs this browser plays, for the `codecs` parameter; `None`: no Media Source at all.
pub fn codecs() -> Option<String> {
    let (ctor, _) = media_source()?;
    let v: Vec<&str> = [("h264", H264_TYPE), ("h265", H265_TYPE)].into_iter().filter(|(_, m)| plays(&ctor, m)).map(|(c, _)| c).collect();
    (!v.is_empty()).then(|| v.join(","))
}

fn stream_name(s: StreamRole) -> &'static str {
    match s {
        StreamRole::Main => "main",
        StreamRole::Sub => "sub",
    }
}

/// The socket's address: this page's host, `ws:` or `wss:` as the page.
fn socket_url(id: u64, stream: StreamRole, codecs: &str) -> Option<String> {
    let loc = web_sys::window()?.location();
    let scheme = if loc.protocol().ok()? == "https:" { "wss" } else { "ws" };
    Some(format!("{scheme}://{}{}/cameras/{id}/live?stream={}&codecs={codecs}", loc.host().ok()?, api::BASE, stream_name(stream)))
}

// --- one connection: a socket and its <video> -------------------------------------------------

/// A muted, inline, autoplaying `<video>` for one timeline.
pub(crate) fn new_video(label: &str, managed: bool) -> Option<HtmlVideoElement> {
    let video: HtmlVideoElement = web_sys::window()?.document()?.create_element("video").ok()?.dyn_into().ok()?;
    video.set_muted(true);
    video.set_autoplay(true);
    let _ = video.set_attribute("muted", "");
    let _ = video.set_attribute("playsinline", "");
    let _ = video.set_attribute("class", "sv-video");
    let _ = video.set_attribute("aria-label", label);
    if managed {
        let _ = Reflect::set(&video, &JsValue::from_str("disableRemotePlayback"), &JsValue::TRUE);
    }
    Some(video)
}

/// What a connection tells its player (always after the event handler returned).
#[derive(Debug, Clone)]
enum Ev {
    Hello(LiveHello),
    /// The first frame of a timeline is on screen.
    FirstFrame,
    Lost,
    Error(LiveErrorCode),
    /// The socket closed without an error message.
    Closed,
    /// The media pipeline failed (quota, decode): open again.
    Broken,
}

type Handler = Rc<dyn Fn(u32, Ev)>;
type Cb = Closure<dyn FnMut(JsValue)>;

struct Inner {
    serial: u32,
    stream: StreamRole,
    me: Weak<RefCell<Inner>>,
    on_ev: Handler,
    ws: Option<WebSocket>,
    ws_cbs: Vec<Cb>,
    video: HtmlVideoElement,
    /// The previous timeline's `<video>` (above [`Inner::video`]), keeping its last picture
    /// until the new timeline shows its first frame (a stream back after a loss, new
    /// parameters): no black frame in between.
    old_video: Option<HtmlVideoElement>,
    ctor: js_sys::Function,
    managed: bool,
    ms: Option<MediaSource>,
    url: Option<String>,
    sb: Option<SourceBuffer>,
    /// Listeners on the media source, its buffer and the video, removed with them.
    media_cbs: Vec<(EventTarget, &'static str, Cb)>,
    hello: Option<LiveHello>,
    queue: VecDeque<Uint8Array>,
    queued: usize,
    opened_at: f64,
    /// A frame was shown since the socket opened (the bench hook is set).
    first: bool,
    /// A frame was shown in this timeline.
    timeline_first: bool,
    frames: u32,
    frame_cb: Option<Closure<dyn FnMut(JsValue, JsValue)>>,
    frame_handle: Option<JsValue>,
    quota_retry: bool,
    jump_newest: bool,
    /// Playing at [`CATCH_UP_RATE`].
    catching: bool,
    last_trim: f64,
    /// When the last acknowledgement went out (`performance.now`), and the newest decode time
    /// received (ms from the hello's `start_ms`) since.
    last_ack: f64,
    newest_ms: Option<u64>,
    played: bool,
    errored: bool,
    /// No more events (an error, the socket gone, or stopped).
    closed: bool,
    torn: bool,
}

impl Inner {
    fn emit(&self, ev: Ev) {
        let (serial, h) = (self.serial, self.on_ev.clone());
        wasm_bindgen_futures::spawn_local(async move { h(serial, ev) });
    }

    fn listen(&mut self, target: EventTarget, kind: &'static str, mut f: impl FnMut(&mut Inner) + 'static) {
        let weak = self.me.clone();
        let cb: Cb = Closure::new(move |_: JsValue| {
            if let Some(c) = weak.upgrade() {
                f(&mut c.borrow_mut());
            }
        });
        let _ = target.add_event_listener_with_callback(kind, cb.as_ref().unchecked_ref());
        self.media_cbs.push((target, kind, cb));
    }

    fn message(&mut self, e: MessageEvent) {
        if self.closed {
            return;
        }
        let data = e.data();
        if let Some(text) = data.as_string() {
            match serde_json::from_str::<LiveMsg>(&text) {
                Ok(LiveMsg::Hello(h)) => {
                    self.timeline(&h);
                    self.hello = Some(h.clone());
                    self.emit(Ev::Hello(h));
                }
                Ok(LiveMsg::Drop { .. }) => self.jump_newest = true,
                Ok(LiveMsg::Lost) => self.emit(Ev::Lost),
                Ok(LiveMsg::Error { code, .. }) => {
                    self.errored = true;
                    self.closed = true;
                    self.emit(Ev::Error(code));
                }
                Err(_) => {}
            }
        } else if let Ok(buf) = data.dyn_into::<ArrayBuffer>() {
            if self.hello.is_none() {
                return;
            }
            let chunk = Uint8Array::new(&buf);
            self.ack(&chunk);
            self.queued += chunk.length() as usize;
            self.queue.push_back(chunk);
            if self.queued > MAX_QUEUED {
                self.broken();
                return;
            }
            self.pump();
        }
    }

    /// Notes the newest fragment received and acknowledges it about every [`ACK_EVERY_MS`]
    /// (`LiveClientMsg::Ack`: the server measures slow clients from it).
    fn ack(&mut self, chunk: &Uint8Array) {
        let head = chunk.subarray(0, chunk.length().min(512)).to_vec();
        if let Some(t) = tfdt(&head) {
            self.newest_ms = Some(self.newest_ms.map_or(t / 90, |n| n.max(t / 90)));
        }
        self.send_ack();
    }

    /// Sends the newest decode time received unless one went out less than
    /// [`ACK_EVERY_MS`] ago. Also called for every frame shown, so the last fragment of a
    /// burst is acknowledged too (the server waits for it after a `drop`).
    fn send_ack(&mut self) {
        let t = now();
        if t - self.last_ack < ACK_EVERY_MS {
            return;
        }
        if let (Some(t_ms), Some(ws)) = (self.newest_ms.take(), &self.ws)
            && let Ok(s) = serde_json::to_string(&LiveClientMsg::Ack { t_ms })
        {
            let _ = ws.send_with_str(&s);
            self.last_ack = t;
        }
    }

    fn broken(&mut self) {
        if !self.closed {
            self.closed = true;
            self.emit(Ev::Broken);
        }
    }

    fn timeline(&mut self, h: &LiveHello) {
        // the last timeline showed a picture: it stays on its own <video> until this one's
        // first frame (a new media source on the same element would blank it at once)
        if self.timeline_first && self.old_video.is_none() {
            self.retire_video();
        } else {
            self.release_media();
        }
        self.queue.clear();
        self.queued = 0;
        self.jump_newest = false;
        self.quota_retry = false;
        self.timeline_first = false;
        let Ok(ms) = Reflect::construct(&self.ctor, &js_sys::Array::new()) else {
            self.closed = true;
            self.emit(Ev::Error(LiveErrorCode::UnsupportedCodec));
            return;
        };
        let ms: MediaSource = ms.unchecked_into();
        let mime = h.mime.clone();
        self.listen(ms.clone().into(), "sourceopen", move |i| i.source_open(&mime));
        if self.managed {
            let _ = Reflect::set(&self.video, &JsValue::from_str("srcObject"), &ms);
        } else if let Ok(url) = web_sys::Url::create_object_url_with_source(&ms) {
            self.video.set_src(&url);
            self.url = Some(url);
        }
        self.ms = Some(ms);
        self.watch_frames();
    }

    /// Moves the shown `<video>` (with its last picture) to [`Inner::old_video`] and puts a
    /// fresh one under it for the next timeline.
    fn retire_video(&mut self) {
        for (target, kind, cb) in self.media_cbs.drain(..) {
            let _ = target.remove_event_listener_with_callback(kind, cb.as_ref().unchecked_ref());
        }
        self.sb = None;
        self.ms = None;
        // the element keeps its attached source: the URL is no longer needed
        if let Some(u) = self.url.take() {
            let _ = web_sys::Url::revoke_object_url(&u);
        }
        self.cancel_frame();
        let label = self.video.get_attribute("aria-label").unwrap_or_default();
        let Some(new) = new_video(&label, self.managed) else {
            self.release_media();
            return;
        };
        if let Some(ms) = self.video.get_attribute("data-first-frame-ms") {
            let _ = new.set_attribute("data-first-frame-ms", &ms);
        }
        if let Some(parent) = self.video.parent_node() {
            let _ = parent.insert_before(&new, Some(&self.video));
        }
        self.old_video = Some(std::mem::replace(&mut self.video, new));
        self.played = false;
        self.catching = false;
        // the frame watch follows the new element (rVFC is per element; the `playing`
        // listener went with the media listeners)
        if self.frame_cb.is_some() {
            self.request_frame();
        }
    }

    /// Cancels the pending `requestVideoFrameCallback` of the shown `<video>`.
    fn cancel_frame(&mut self) {
        if let Some(h) = self.frame_handle.take()
            && let Ok(f) = Reflect::get(&self.video, &JsValue::from_str("cancelVideoFrameCallback"))
            && let Ok(f) = f.dyn_into::<js_sys::Function>()
        {
            let _ = f.call1(&self.video, &h);
        }
    }

    /// Removes the previous timeline's `<video>`.
    fn drop_old_video(&mut self) {
        if let Some(v) = self.old_video.take() {
            let _ = v.remove_attribute("src");
            if self.managed {
                let _ = Reflect::set(&v, &JsValue::from_str("srcObject"), &JsValue::NULL);
            }
            v.load();
            v.remove();
        }
    }

    fn source_open(&mut self, mime: &str) {
        if self.closed || self.sb.is_some() {
            return;
        }
        let Some(ms) = self.ms.clone() else { return };
        match ms.add_source_buffer(mime) {
            Ok(sb) => {
                sb.set_mode(web_sys::SourceBufferAppendMode::Segments);
                self.listen(sb.clone().into(), "updateend", Inner::pump);
                self.listen(sb.clone().into(), "error", Inner::broken);
                self.sb = Some(sb);
                self.pump();
            }
            Err(_) => {
                self.closed = true;
                self.emit(Ev::Error(LiveErrorCode::UnsupportedCodec));
            }
        }
    }

    /// One `appendBuffer` at a time; between two, old video goes and the playhead follows.
    fn pump(&mut self) {
        if self.closed {
            return;
        }
        let Some(sb) = self.sb.clone() else { return };
        if sb.updating() || self.trim(&sb) {
            return;
        }
        self.follow_edge();
        let Some(chunk) = self.queue.front().cloned() else { return };
        match sb.append_buffer_with_array_buffer_view(&chunk) {
            Ok(()) => {
                self.queue.pop_front();
                self.queued = self.queued.saturating_sub(chunk.length() as usize);
                self.quota_retry = false;
                if !self.played {
                    self.played = true;
                    self.play();
                }
            }
            Err(e) => {
                let quota = Reflect::get(&e, &JsValue::from_str("name")).ok().and_then(|n| n.as_string()).is_some_and(|n| n == "QuotaExceededError");
                let ct = self.video.current_time();
                // remove what lies behind and try once more (the next updateend), then give up
                if quota && !self.quota_retry && ct > 1.0 && sb.remove(0.0, ct - 1.0).is_ok() {
                    self.quota_retry = true;
                } else {
                    self.broken();
                }
            }
        }
    }

    fn play(&self) {
        if let Ok(p) = self.video.play() {
            // a refused autoplay is not an error worth a console line
            wasm_bindgen_futures::spawn_local(async move {
                let _ = wasm_bindgen_futures::JsFuture::from(p).await;
            });
        }
    }

    /// Removes video older than [`KEEP_BEHIND_S`] every few seconds (`true`: a removal runs).
    fn trim(&mut self, sb: &SourceBuffer) -> bool {
        let t = now();
        if t - self.last_trim < TRIM_EVERY_MS {
            return false;
        }
        self.last_trim = t;
        let end = self.video.current_time() - KEEP_BEHIND_S;
        let Ok(b) = sb.buffered() else { return false };
        if b.length() == 0 || end <= 0.0 {
            return false;
        }
        b.start(0).is_ok_and(|s| s < end - 0.5) && sb.remove(0.0, end).is_ok()
    }

    /// Stays near the newest frame; after a `drop` (or outside every buffered range) jumps to
    /// the newest range.
    fn follow_edge(&mut self) {
        let v = &self.video;
        let b = v.buffered();
        let n = b.length();
        if n == 0 {
            return;
        }
        let ct = v.current_time();
        let (start, end) = (b.start(n - 1).unwrap_or(0.0), b.end(n - 1).unwrap_or(0.0));
        let inside = (0..n).any(|i| b.start(i).is_ok_and(|s| s <= ct) && b.end(i).is_ok_and(|e| ct <= e));
        if self.jump_newest || !inside {
            self.jump_newest = false;
            v.set_current_time(start);
            return;
        }
        let lag = end - ct;
        let rate = if lag > JUMP_S {
            v.set_current_time((end - EDGE_S).max(start));
            1.0
        } else if lag > CATCH_UP_S || (self.catching && lag > CAUGHT_UP_S) {
            // faster until well inside the threshold, not just under it (else it sits at 0.6 s)
            self.catching = true;
            CATCH_UP_RATE
        } else {
            self.catching = false;
            1.0
        };
        if (v.playback_rate() - rate).abs() > 0.01 {
            v.set_playback_rate(rate);
        }
        if v.paused() && self.played {
            self.play();
        }
    }

    /// Counts the frames shown (`requestVideoFrameCallback`, else the `playing` event once).
    fn watch_frames(&mut self) {
        if self.frame_cb.is_some() {
            return;
        }
        let has = Reflect::get(&self.video, &JsValue::from_str("requestVideoFrameCallback")).is_ok_and(|f| f.is_function());
        if has {
            let weak = self.me.clone();
            self.frame_cb = Some(Closure::new(move |_: JsValue, _: JsValue| {
                if let Some(c) = weak.upgrade() {
                    let mut i = c.borrow_mut();
                    i.frame_handle = None;
                    i.frame();
                    i.request_frame();
                }
            }));
            self.request_frame();
        } else {
            self.listen(self.video.clone().into(), "playing", Inner::frame);
        }
    }

    fn request_frame(&mut self) {
        if self.torn {
            return;
        }
        let Some(cb) = &self.frame_cb else { return };
        if let Ok(f) = Reflect::get(&self.video, &JsValue::from_str("requestVideoFrameCallback")).and_then(|f| f.dyn_into::<js_sys::Function>()) {
            self.frame_handle = f.call1(&self.video, cb.as_ref()).ok();
        }
    }

    fn frame(&mut self) {
        if self.torn {
            return;
        }
        self.frames += 1;
        let _ = self.video.set_attribute("data-frames", &self.frames.to_string());
        self.send_ack();
        if !self.first {
            self.first = true;
            let ms = (now() - self.opened_at).round();
            let _ = self.video.set_attribute("data-first-frame-ms", &ms.to_string());
        }
        if !self.timeline_first {
            self.timeline_first = true;
            // the new timeline is on screen: the previous picture can go
            self.drop_old_video();
            if !self.closed {
                self.emit(Ev::FirstFrame);
            }
        }
    }

    fn socket_closed(&mut self) {
        if self.closed {
            return;
        }
        self.closed = true;
        if !self.errored {
            self.emit(Ev::Closed);
        }
    }

    /// Takes the media source off the video (listeners removed, its URL revoked).
    fn release_media(&mut self) {
        for (target, kind, cb) in self.media_cbs.drain(..) {
            let _ = target.remove_event_listener_with_callback(kind, cb.as_ref().unchecked_ref());
        }
        self.sb = None;
        self.ms = None;
        if let Some(u) = self.url.take() {
            let _ = web_sys::Url::revoke_object_url(&u);
        }
        if self.managed {
            let _ = Reflect::set(&self.video, &JsValue::from_str("srcObject"), &JsValue::NULL);
        }
    }

    /// Closes the socket; the video keeps its last picture.
    fn stop(&mut self) {
        self.closed = true;
        if let Some(ws) = self.ws.take() {
            ws.set_onmessage(None);
            ws.set_onclose(None);
            let _ = ws.close();
        }
        self.ws_cbs.clear();
    }

    /// Everything goes: socket, media, the `<video>` itself.
    fn teardown(&mut self) {
        if self.torn {
            return;
        }
        self.torn = true;
        self.stop();
        self.cancel_frame();
        self.frame_cb = None;
        self.drop_old_video();
        self.release_media();
        let _ = self.video.remove_attribute("src");
        self.video.load();
        self.video.remove();
    }
}

impl Drop for Inner {
    fn drop(&mut self) {
        self.teardown();
    }
}

/// One socket and its `<video>`.
struct Conn(Rc<RefCell<Inner>>);

impl Conn {
    /// Opens the socket; the new `<video>` goes under the ones already in `host`.
    fn open(serial: u32, id: u64, stream: StreamRole, codecs: &str, host: &web_sys::Element, label: &str, on_ev: Handler) -> Option<Conn> {
        let (ctor, managed) = media_source()?;
        let url = socket_url(id, stream, codecs)?;
        let video = new_video(label, managed)?;
        let opened_at = now();
        let ws = WebSocket::new(&url).ok()?;
        ws.set_binary_type(web_sys::BinaryType::Arraybuffer);
        let _ = host.insert_before(&video, host.first_child().as_ref());
        let inner = Rc::new_cyclic(|me| {
            RefCell::new(Inner {
                serial,
                stream,
                me: me.clone(),
                on_ev,
                ws: None,
                ws_cbs: Vec::new(),
                video,
                old_video: None,
                ctor,
                managed,
                ms: None,
                url: None,
                sb: None,
                media_cbs: Vec::new(),
                hello: None,
                queue: VecDeque::new(),
                queued: 0,
                opened_at,
                first: false,
                timeline_first: false,
                frames: 0,
                frame_cb: None,
                frame_handle: None,
                quota_retry: false,
                jump_newest: false,
                catching: false,
                last_trim: now(),
                last_ack: 0.0,
                newest_ms: None,
                played: false,
                errored: false,
                closed: false,
                torn: false,
            })
        });
        let weak = Rc::downgrade(&inner);
        let on_msg: Cb = Closure::new(move |e: JsValue| {
            if let Some(c) = weak.upgrade() {
                c.borrow_mut().message(e.unchecked_into());
            }
        });
        let weak = Rc::downgrade(&inner);
        let on_close: Cb = Closure::new(move |_: JsValue| {
            if let Some(c) = weak.upgrade() {
                c.borrow_mut().socket_closed();
            }
        });
        ws.set_onmessage(Some(on_msg.as_ref().unchecked_ref()));
        ws.set_onclose(Some(on_close.as_ref().unchecked_ref()));
        {
            let mut i = inner.borrow_mut();
            i.ws = Some(ws);
            i.ws_cbs = vec![on_msg, on_close];
        }
        Some(Conn(inner))
    }

    fn serial(&self) -> u32 {
        self.0.borrow().serial
    }

    fn stream(&self) -> StreamRole {
        self.0.borrow().stream
    }

    fn alive(&self) -> bool {
        !self.0.borrow().closed
    }

    fn hello(&self) -> Option<LiveHello> {
        self.0.borrow().hello.clone()
    }

    fn stop(&self) {
        self.0.borrow_mut().stop();
    }

    fn close(self) {
        self.0.borrow_mut().teardown();
    }
}

// --- the player: up to two connections, retries, visibility ------------------------------------

struct Ctl {
    key: u64,
    id: u64,
    label: String,
    codecs: Option<String>,
    host: Option<web_sys::Element>,
    want: StreamRole,
    active: bool,
    /// The connection on screen (possibly stopped, keeping its last picture).
    shown: Option<Conn>,
    /// A connection opening under it (a stream switch or a retry), swapped in at its first frame.
    pending: Option<Conn>,
    serial: u32,
    /// The shown video has a picture.
    picture: bool,
    backoff: u64,
    retry: Option<TimeoutHandle>,
    state: RwSignal<PState>,
    hello: RwSignal<Option<LiveHello>>,
    me: Weak<RefCell<Ctl>>,
}

thread_local! {
    static PLAYERS: RefCell<HashMap<u64, Rc<RefCell<Ctl>>>> = RefCell::new(HashMap::new());
    static NEXT: Cell<u64> = const { Cell::new(1) };
}

fn with_ctl(key: u64, f: impl FnOnce(&mut Ctl)) {
    if let Some(c) = PLAYERS.with(|m| m.borrow().get(&key).cloned()) {
        f(&mut c.borrow_mut());
    }
}

impl Ctl {
    fn set_state(&self, s: PState) {
        if self.state.try_get_untracked().is_some_and(|o| o != s) {
            self.state.try_set(s);
        }
    }

    fn cancel_retry(&mut self) {
        if let Some(h) = self.retry.take() {
            h.clear();
        }
    }

    fn open(&mut self) {
        self.cancel_retry();
        if !self.active {
            return;
        }
        let Some(host) = self.host.clone() else { return };
        let Some(codecs) = self.codecs.clone() else {
            self.set_state(PState::NoSupport);
            return;
        };
        if let Some(p) = self.pending.take() {
            p.close();
        }
        // a video without a picture has nothing worth keeping on screen
        if !self.picture
            && let Some(s) = self.shown.take()
        {
            s.close();
        }
        self.serial += 1;
        let weak = self.me.clone();
        let h: Handler = Rc::new(move |serial, ev| {
            if let Some(c) = weak.upgrade() {
                c.borrow_mut().on_ev(serial, ev);
            }
        });
        match Conn::open(self.serial, self.id, self.want, &codecs, &host, &self.label, h) {
            Some(c) if self.shown.is_none() => {
                self.shown = Some(c);
                self.set_state(PState::Connecting);
            }
            Some(c) => self.pending = Some(c),
            None => self.retry_later(),
        }
    }

    fn shown_alive(&self) -> bool {
        self.shown.as_ref().is_some_and(Conn::alive)
    }

    fn retry_later(&mut self) {
        self.cancel_retry();
        self.backoff = if self.backoff == 0 { 2 } else { (self.backoff * 2).min(BACKOFF_MAX_S) };
        if !self.shown_alive() {
            self.set_state(if self.picture { PState::Reconnecting } else { PState::Unavailable });
        }
        let key = self.key;
        self.retry = set_timeout_with_handle(
            move || {
                with_ctl(key, |c| {
                    c.retry = None;
                    c.open();
                })
            },
            Duration::from_secs(self.backoff),
        )
        .ok();
    }

    /// Ends connection `serial` after a failure: a pending one goes, the shown one keeps its
    /// picture (stopped) until a new one replaces it.
    fn end(&mut self, serial: u32) {
        if self.pending.as_ref().is_some_and(|c| c.serial() == serial) {
            if let Some(p) = self.pending.take() {
                p.close();
            }
        } else if self.picture {
            if let Some(s) = &self.shown {
                s.stop();
            }
        } else if let Some(s) = self.shown.take() {
            s.close();
        }
    }

    fn on_ev(&mut self, serial: u32, ev: Ev) {
        let is_shown = self.shown.as_ref().is_some_and(|c| c.serial() == serial);
        let is_pending = self.pending.as_ref().is_some_and(|c| c.serial() == serial);
        if !is_shown && !is_pending {
            return;
        }
        match ev {
            Ev::Hello(h) => {
                if is_shown {
                    self.hello.try_set(Some(h));
                }
            }
            Ev::FirstFrame => {
                if is_pending {
                    if let Some(old) = self.shown.take() {
                        old.close();
                    }
                    self.shown = self.pending.take();
                    self.hello.try_set(self.shown.as_ref().and_then(Conn::hello));
                }
                self.picture = true;
                self.backoff = 0;
                self.set_state(PState::Playing);
            }
            Ev::Lost => {
                if is_shown {
                    self.set_state(PState::Reconnecting);
                }
            }
            Ev::Error(LiveErrorCode::Unavailable) | Ev::Closed | Ev::Broken => {
                self.end(serial);
                self.retry_later();
            }
            Ev::Error(code) => {
                self.close_all();
                self.set_state(PState::Failed(code));
            }
        }
    }

    fn set_stream(&mut self, s: StreamRole) {
        self.want = s;
        let current = self.pending.as_ref().or(self.shown.as_ref()).filter(|c| c.alive()).map(Conn::stream);
        if current != Some(s) {
            self.open();
        }
    }

    fn visibility(&mut self, shown: bool) {
        if shown == self.active {
            return;
        }
        self.active = shown;
        if shown {
            self.backoff = 0;
            self.open();
        } else {
            self.close_all();
        }
    }

    fn close_all(&mut self) {
        self.cancel_retry();
        for c in [self.pending.take(), self.shown.take()].into_iter().flatten() {
            c.close();
        }
        self.picture = false;
        self.set_state(PState::Connecting);
    }
}

/// The live video of camera `id`, on `stream` (a change switches without a black frame).
/// `hello` receives the shown timeline's `hello` (size, fallback).
#[component]
pub fn Player(id: u64, #[prop(into)] stream: Signal<StreamRole>, label: String, hello: RwSignal<Option<LiveHello>>) -> impl IntoView {
    let host = NodeRef::<Div>::new();
    let state = RwSignal::new(PState::Connecting);
    let key = NEXT.with(|n| {
        let k = n.get();
        n.set(k + 1);
        k
    });
    let ctl = Rc::new_cyclic(|me| {
        RefCell::new(Ctl {
            key,
            id,
            label,
            codecs: codecs(),
            host: None,
            want: stream.get_untracked(),
            active: visible(),
            shown: None,
            pending: None,
            serial: 0,
            picture: false,
            backoff: 0,
            retry: None,
            state,
            hello,
            me: me.clone(),
        })
    });
    PLAYERS.with(|m| m.borrow_mut().insert(key, ctl));
    Effect::new(move |_| {
        let s = stream.get();
        let Some(el) = host.get() else { return };
        with_ctl(key, |c| {
            if c.host.is_none() {
                c.host = Some(el.into());
                c.want = s;
                c.open();
            } else {
                c.set_stream(s);
            }
        });
    });
    let vis = window_event_listener(leptos::ev::visibilitychange, move |_| with_ctl(key, |c| c.visibility(visible())));
    on_cleanup(move || {
        vis.remove();
        if let Some(c) = PLAYERS.with(|m| m.borrow_mut().remove(&key)) {
            c.borrow_mut().close_all();
        }
    });
    view! {
        <div class="sv-player">
            <div class="sv-player-videos" node_ref=host></div>
            {move || overlay(state.get())}
        </div>
    }
}

/// The i18n key of a live error.
pub fn error_key(code: LiveErrorCode) -> &'static str {
    match code {
        LiveErrorCode::Disabled => "live.err.disabled",
        LiveErrorCode::UnsupportedCodec => "live.err.unsupported_codec",
        LiveErrorCode::Unavailable => "live.err.unavailable",
        LiveErrorCode::Forbidden => "live.err.forbidden",
    }
}

fn overlay(s: PState) -> Option<AnyView> {
    let (class, text, more) = match s {
        PState::Playing => return None,
        PState::Connecting => ("sv-ov sv-ov-quiet", t("live.connecting"), None),
        PState::Reconnecting => ("sv-ov sv-ov-corner", t("live.reconnecting"), None),
        PState::Unavailable => ("sv-ov", t("live.err.unavailable"), Some(t("live.err.retrying"))),
        PState::Failed(code) => ("sv-ov", t(error_key(code)), None),
        PState::NoSupport => ("sv-ov", t("live.err.no_mse"), None),
    };
    Some(
        view! {
            <div class=class role="status">
                <span class="sv-ov-text">{text}{more.map(|m| view! { <span class="sv-ov-more">{m}</span> })}</span>
            </div>
        }
        .into_any(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bx(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut v = ((body.len() + 8) as u32).to_be_bytes().to_vec();
        v.extend_from_slice(kind);
        v.extend_from_slice(body);
        v
    }

    #[test]
    fn reads_the_decode_time_of_a_fragment() {
        let mfhd = bx(b"mfhd", &[0, 0, 0, 0, 0, 0, 0, 7]);
        let tfhd = bx(b"tfhd", &[0, 2, 0, 0, 0, 0, 0, 1]);
        let mut v1 = vec![1, 0, 0, 0];
        v1.extend_from_slice(&180_000u64.to_be_bytes());
        let traf = bx(b"traf", &[tfhd.clone(), bx(b"tfdt", &v1), bx(b"trun", &[0; 12])].concat());
        let frag = [bx(b"moof", &[mfhd.clone(), traf].concat()), bx(b"mdat", &[0; 64])].concat();
        assert_eq!(tfdt(&frag), Some(180_000));
        assert_eq!(tfdt(&frag[..80]), Some(180_000));
        let mut v0 = vec![0, 0, 0, 0];
        v0.extend_from_slice(&900u32.to_be_bytes());
        let traf = bx(b"traf", &[tfhd, bx(b"tfdt", &v0)].concat());
        assert_eq!(tfdt(&bx(b"moof", &[mfhd, traf].concat())), Some(900));
        assert_eq!(tfdt(&bx(b"ftyp", b"isom")), None);
        assert_eq!(tfdt(&[]), None);
    }
}
