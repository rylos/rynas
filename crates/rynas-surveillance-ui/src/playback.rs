//! The playback player (V4, work package U): recorded footage of one camera through the
//! playback WebSocket (`cameras/{id}/play`, [`PLAY_WS`]) into Media Source Extensions, with
//! the helpers of the live player ([`crate::player`]).
//!
//! Every seek is a new `serial`: binaries arriving before the `Hello` of the newest serial are
//! dropped; after the `Hello` the source buffer is emptied (or a new media source made when
//! the type changed), the init segment and the fragments appended, and `currentTime` set to
//! the exact time asked once the first fragment is in. Decode time 0 is
//! [`PlayHello::origin_ms`]. The screen calls [`Tile::tick`] every 250 ms: it acknowledges
//! the playhead (`Ack`), jumps announced holes (`Jump`), skips unannounced ones and reports
//! the end of the footage (`End`). Bench hooks on the `<video>`: `data-seek-ms` (from the
//! seek to the first `requestVideoFrameCallback` of its footage) and `data-frames`.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::{Rc, Weak};

use js_sys::{ArrayBuffer, Reflect, Uint8Array};
use rynas_api_types::surveillance::{PLAY_WS, PlayClientMsg, PlayErrorCode, PlayHello, PlayMsg};
use wasm_bindgen::JsCast;
use wasm_bindgen::prelude::*;
use web_sys::{EventTarget, HtmlVideoElement, MediaSource, MessageEvent, SourceBuffer, WebSocket};

use crate::api;
use crate::player::{media_source, new_video};

/// Video kept behind the playhead.
const KEEP_BEHIND_S: f64 = 30.0;
const TRIM_EVERY_MS: f64 = 4000.0;
/// One frame back or forward (25 fps; the stored rate is not sent).
const FRAME_S: f64 = 0.04;

/// What a tile tells the screen (always after the event handler returned).
#[derive(Debug, Clone, PartialEq)]
pub enum PEv {
    /// The first frame after a seek is on screen.
    First,
    /// A hole in the footage is jumped (play through).
    Jump { from_ms: u64, to_ms: u64 },
    /// No footage after `at_ms` and the playhead got there.
    End { at_ms: u64 },
    Error(PlayErrorCode),
    /// The socket closed (the next seek opens another).
    Closed,
}

pub type Handler = Rc<dyn Fn(u64, PEv)>;
type Cb = Closure<dyn FnMut(JsValue)>;

fn now() -> f64 {
    web_sys::window().and_then(|w| w.performance()).map(|p| p.now()).unwrap_or_else(js_sys::Date::now)
}

/// The socket's address: this page's host, `ws:` or `wss:` as the page.
fn socket_url(id: u64, codecs: &str) -> Option<String> {
    let loc = web_sys::window()?.location();
    let scheme = if loc.protocol().ok()? == "https:" { "wss" } else { "ws" };
    let path = PLAY_WS.replace("{id}", &id.to_string());
    Some(format!("{scheme}://{}{}/{path}?codecs={codecs}", loc.host().ok()?, api::BASE))
}

fn retry_s(lost: u32) -> u64 {
    (1u64 << lost.clamp(1, 5)).min(30)
}

enum Op {
    /// Remove everything buffered (a new timeline on the same source buffer).
    Reset,
    /// Append a segment; `true`: a media fragment (not the init segment).
    Append(Uint8Array, bool),
}

struct Inner {
    cam: u64,
    me: Weak<RefCell<Inner>>,
    on_ev: Handler,
    codecs: String,
    ws: Option<WebSocket>,
    ws_open: bool,
    ws_cbs: Vec<Cb>,
    /// Messages waiting for the socket to open (the newest seek, the rate).
    outbox: Vec<String>,
    video: HtmlVideoElement,
    ctor: js_sys::Function,
    managed: bool,
    ms: Option<MediaSource>,
    url: Option<String>,
    sb: Option<SourceBuffer>,
    mime: Option<String>,
    media_cbs: Vec<(EventTarget, &'static str, Cb)>,
    serial: u32,
    /// The `Hello` of the newest serial came: binaries are this timeline's.
    accept: bool,
    got_init: bool,
    hello: Option<PlayHello>,
    ops: VecDeque<Op>,
    /// The append running is a media fragment.
    appending_media: bool,
    /// Fragments appended in this timeline.
    media_in: u32,
    /// The exact time to show once the first fragment is in.
    target: Option<u64>,
    /// The newest seek asked for key frames only.
    keyframes_only: bool,
    /// The seek (its serial) already asked again on a connection of its own.
    again: Option<u32>,
    /// Sockets lost since the last `Hello`.
    lost: u32,
    seek_at: f64,
    measuring: bool,
    frames: u32,
    frame_cb: Option<Closure<dyn FnMut(JsValue, JsValue)>>,
    frame_handle: Option<JsValue>,
    want_play: bool,
    rate: f64,
    jumps: Vec<(u64, u64)>,
    end_at: Option<u64>,
    ended: bool,
    last_trim: f64,
    quota_retry: bool,
    torn: bool,
}

impl Inner {
    fn emit(&self, ev: PEv) {
        let (cam, h) = (self.cam, self.on_ev.clone());
        wasm_bindgen_futures::spawn_local(async move { h(cam, ev) });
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

    fn send(&mut self, m: &PlayClientMsg) {
        let Ok(s) = serde_json::to_string(m) else { return };
        if self.ws_open
            && let Some(ws) = &self.ws
            && ws.send_with_str(&s).is_ok()
        {
            return;
        }
        // only what matters once the socket opens: the newest seek and the rate
        if matches!(m, PlayClientMsg::Seek { .. }) {
            self.outbox.retain(|o| !o.contains("\"seek\""));
            self.outbox.push(s);
        } else if matches!(m, PlayClientMsg::Rate { .. }) {
            self.outbox.retain(|o| !o.contains("\"rate\""));
            self.outbox.insert(0, s);
        }
    }

    fn connect(&mut self) {
        if self.ws.is_some() || self.torn {
            return;
        }
        let Some(url) = socket_url(self.cam, &self.codecs) else { return };
        let Ok(ws) = WebSocket::new(&url) else {
            self.emit(PEv::Closed);
            return;
        };
        ws.set_binary_type(web_sys::BinaryType::Arraybuffer);
        let w = self.me.clone();
        let on_open: Cb = Closure::new(move |_: JsValue| {
            if let Some(c) = w.upgrade() {
                let mut i = c.borrow_mut();
                i.ws_open = true;
                let out = std::mem::take(&mut i.outbox);
                if let Some(ws) = &i.ws {
                    for m in out {
                        let _ = ws.send_with_str(&m);
                    }
                }
            }
        });
        let w = self.me.clone();
        let on_msg: Cb = Closure::new(move |e: JsValue| {
            if let Some(c) = w.upgrade() {
                c.borrow_mut().message(e.unchecked_into());
            }
        });
        let w = self.me.clone();
        let on_close: Cb = Closure::new(move |_: JsValue| {
            if let Some(c) = w.upgrade() {
                c.borrow_mut().socket_closed();
            }
        });
        ws.set_onopen(Some(on_open.as_ref().unchecked_ref()));
        ws.set_onmessage(Some(on_msg.as_ref().unchecked_ref()));
        ws.set_onclose(Some(on_close.as_ref().unchecked_ref()));
        self.ws = Some(ws);
        self.ws_open = false;
        self.ws_cbs = vec![on_open, on_msg, on_close];
        // a new connection knows nothing of the speed
        if (self.rate - 1.0).abs() > 1e-3 {
            self.send(&PlayClientMsg::Rate { x: self.rate as f32 });
        }
    }

    fn socket_closed(&mut self) {
        self.drop_socket();
        self.lost += 1;
        if !self.torn {
            self.emit(PEv::Closed);
        }
    }

    fn drop_socket(&mut self) {
        if let Some(ws) = self.ws.take() {
            ws.set_onopen(None);
            ws.set_onmessage(None);
            ws.set_onclose(None);
            let _ = ws.close();
        }
        self.ws_open = false;
        self.ws_cbs.clear();
    }

    fn message(&mut self, e: MessageEvent) {
        let data = e.data();
        if let Some(text) = data.as_string() {
            match serde_json::from_str::<PlayMsg>(&text) {
                Ok(PlayMsg::Hello(h)) if h.serial == self.serial => self.timeline(h),
                Ok(PlayMsg::Jump { serial, from_ms, to_ms }) if serial == self.serial => {
                    self.jumps.push((from_ms, to_ms));
                    self.emit(PEv::Jump { from_ms, to_ms });
                }
                Ok(PlayMsg::End { serial, at_ms }) if serial == self.serial => self.end_at = Some(at_ms),
                // the server ends the connection after it: left to its close, the same time
                // would be asked again every two seconds for ever. A seek without an answer may
                // have come behind the refused one (dragged past the last recording and back):
                // asked once more, alone
                Ok(PlayMsg::Error { code, .. }) => {
                    self.drop_socket();
                    match self.target {
                        Some(t_ms) if !self.accept && self.again != Some(self.serial) => {
                            self.again = Some(self.serial);
                            self.connect();
                            let (serial, keyframes_only) = (self.serial, self.keyframes_only);
                            self.send(&PlayClientMsg::Seek { t_ms, serial, keyframes_only });
                        }
                        _ => self.emit(PEv::Error(code)),
                    }
                }
                _ => {}
            }
        } else if let Ok(buf) = data.dyn_into::<ArrayBuffer>() {
            if !self.accept {
                return;
            }
            let media = self.got_init;
            self.got_init = true;
            self.ops.push_back(Op::Append(Uint8Array::new(&buf), media));
            self.pump();
        }
    }

    /// A `Hello` of the newest serial: a new timeline on the same `<video>`.
    fn timeline(&mut self, h: PlayHello) {
        self.accept = true;
        self.lost = 0;
        self.got_init = false;
        self.media_in = 0;
        self.ops.clear();
        let reuse = self.sb.is_some() && self.mime.as_deref() == Some(h.mime.as_str()) && self.ms.as_ref().is_some_and(|m| m.ready_state() == web_sys::MediaSourceReadyState::Open);
        if self.target.is_none() {
            // new parameters inside a timeline: keep the time shown
            self.target = self.time_ms();
        }
        if reuse {
            self.ops.push_back(Op::Reset);
        } else {
            self.new_source(&h.mime);
        }
        self.mime = Some(h.mime.clone());
        self.hello = Some(h);
        self.pump();
    }

    fn new_source(&mut self, mime: &str) {
        self.release_media();
        let Ok(ms) = Reflect::construct(&self.ctor, &js_sys::Array::new()) else {
            self.emit(PEv::Error(PlayErrorCode::UnsupportedCodec));
            return;
        };
        let ms: MediaSource = ms.unchecked_into();
        let mime = mime.to_string();
        self.listen(ms.clone().into(), "sourceopen", move |i| i.source_open(&mime));
        if self.managed {
            let _ = Reflect::set(&self.video, &JsValue::from_str("srcObject"), &ms);
        } else if let Ok(url) = web_sys::Url::create_object_url_with_source(&ms) {
            self.video.set_src(&url);
            self.url = Some(url);
        }
        self.video.set_default_playback_rate(self.rate);
        self.video.set_playback_rate(self.rate);
        self.ms = Some(ms);
    }

    fn source_open(&mut self, mime: &str) {
        if self.sb.is_some() {
            return;
        }
        let Some(ms) = self.ms.clone() else { return };
        match ms.add_source_buffer(mime) {
            Ok(sb) => {
                sb.set_mode(web_sys::SourceBufferAppendMode::Segments);
                self.listen(sb.clone().into(), "updateend", Inner::updated);
                self.listen(sb.clone().into(), "error", |i| i.emit(PEv::Closed));
                self.sb = Some(sb);
                self.pump();
            }
            Err(_) => self.emit(PEv::Error(PlayErrorCode::UnsupportedCodec)),
        }
    }

    fn updated(&mut self) {
        if std::mem::take(&mut self.appending_media) {
            self.media_in += 1;
            if self.media_in == 1
                && let (Some(t), Some(h)) = (self.target.take(), &self.hello)
            {
                self.video.set_current_time(t.saturating_sub(h.origin_ms) as f64 / 1000.0);
                if self.want_play {
                    self.play_now();
                }
            }
        }
        self.pump();
    }

    fn pump(&mut self) {
        let Some(sb) = self.sb.clone() else { return };
        if sb.updating() || self.trim(&sb) {
            return;
        }
        while let Some(op) = self.ops.pop_front() {
            match op {
                Op::Reset => {
                    if sb.buffered().is_ok_and(|b| b.length() > 0) && sb.remove(0.0, f64::INFINITY).is_ok() {
                        return;
                    }
                }
                Op::Append(chunk, media) => match sb.append_buffer_with_array_buffer_view(&chunk) {
                    Ok(()) => {
                        self.appending_media = media;
                        self.quota_retry = false;
                        return;
                    }
                    Err(e) => {
                        let quota = Reflect::get(&e, &JsValue::from_str("name")).ok().and_then(|n| n.as_string()).is_some_and(|n| n == "QuotaExceededError");
                        let ct = self.video.current_time();
                        if quota && !self.quota_retry && ct > 1.0 && sb.remove(0.0, ct - 1.0).is_ok() {
                            self.quota_retry = true;
                            self.ops.push_front(Op::Append(chunk, media));
                        } else {
                            self.emit(PEv::Closed);
                        }
                        return;
                    }
                },
            }
        }
    }

    fn trim(&mut self, sb: &SourceBuffer) -> bool {
        let t = now();
        if t - self.last_trim < TRIM_EVERY_MS || !self.ops.is_empty() {
            return false;
        }
        self.last_trim = t;
        let end = self.video.current_time() - KEEP_BEHIND_S;
        let Ok(b) = sb.buffered() else { return false };
        b.length() > 0 && end > 0.0 && b.start(0).is_ok_and(|s| s < end - 0.5) && sb.remove(0.0, end).is_ok()
    }

    fn play_now(&self) {
        if let Ok(p) = self.video.play() {
            wasm_bindgen_futures::spawn_local(async move {
                let _ = wasm_bindgen_futures::JsFuture::from(p).await;
            });
        }
    }

    fn time_ms(&self) -> Option<u64> {
        let h = self.hello.as_ref()?;
        (self.accept && self.media_in > 0).then(|| h.origin_ms + (self.video.current_time().max(0.0) * 1000.0) as u64)
    }

    fn watch_frames(&mut self) {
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
            let weak = self.me.clone();
            let cb: Cb = Closure::new(move |_: JsValue| {
                if let Some(c) = weak.upgrade() {
                    c.borrow_mut().frame();
                }
            });
            for kind in ["playing", "seeked"] {
                let _ = self.video.add_event_listener_with_callback(kind, cb.as_ref().unchecked_ref());
            }
            // kept for the element's life (removed with it)
            cb.forget();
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
        if self.measuring && self.media_in > 0 && self.target.is_none() {
            self.measuring = false;
            let ms = (now() - self.seek_at).round();
            let _ = self.video.set_attribute("data-seek-ms", &ms.to_string());
            self.emit(PEv::First);
        }
    }

    fn release_media(&mut self) {
        for (target, kind, cb) in self.media_cbs.drain(..) {
            let _ = target.remove_event_listener_with_callback(kind, cb.as_ref().unchecked_ref());
        }
        self.sb = None;
        self.ms = None;
        self.mime = None;
        if let Some(u) = self.url.take() {
            let _ = web_sys::Url::revoke_object_url(&u);
        }
        if self.managed {
            let _ = Reflect::set(&self.video, &JsValue::from_str("srcObject"), &JsValue::NULL);
        }
    }

    fn teardown(&mut self) {
        if self.torn {
            return;
        }
        self.torn = true;
        self.drop_socket();
        if let Some(h) = self.frame_handle.take()
            && let Ok(f) = Reflect::get(&self.video, &JsValue::from_str("cancelVideoFrameCallback"))
            && let Ok(f) = f.dyn_into::<js_sys::Function>()
        {
            let _ = f.call1(&self.video, &h);
        }
        self.frame_cb = None;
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

/// One camera's recorded video: a socket and its `<video>`.
#[derive(Clone)]
pub struct Tile(Rc<RefCell<Inner>>);

impl Tile {
    /// A `<video>` in `host`; the socket opens with the first seek.
    pub fn open(cam: u64, codecs: &str, host: &web_sys::Element, label: &str, on_ev: Handler) -> Option<Tile> {
        let (ctor, managed) = media_source()?;
        let video = new_video(label, managed)?;
        video.set_autoplay(false);
        let _ = video.set_attribute("class", "sv-video sv-pb-video");
        let _ = video.set_attribute("data-camera", &cam.to_string());
        let _ = host.append_child(&video);
        let inner = Rc::new_cyclic(|me| {
            RefCell::new(Inner {
                cam,
                me: me.clone(),
                on_ev,
                codecs: codecs.to_string(),
                ws: None,
                ws_open: false,
                ws_cbs: Vec::new(),
                outbox: Vec::new(),
                video,
                ctor,
                managed,
                ms: None,
                url: None,
                sb: None,
                mime: None,
                media_cbs: Vec::new(),
                serial: 0,
                accept: false,
                got_init: false,
                hello: None,
                ops: VecDeque::new(),
                appending_media: false,
                media_in: 0,
                target: None,
                keyframes_only: false,
                again: None,
                lost: 0,
                seek_at: 0.0,
                measuring: false,
                frames: 0,
                frame_cb: None,
                frame_handle: None,
                want_play: true,
                rate: 1.0,
                jumps: Vec::new(),
                end_at: None,
                ended: false,
                last_trim: now(),
                quota_retry: false,
                torn: false,
            })
        });
        inner.borrow_mut().watch_frames();
        Some(Tile(inner))
    }

    pub fn cam(&self) -> u64 {
        self.0.borrow().cam
    }

    /// Plays from `t_ms` (key frames only while scrubbing).
    pub fn seek(&self, t_ms: u64, keyframes_only: bool) {
        let mut i = self.0.borrow_mut();
        i.serial = i.serial.wrapping_add(1);
        i.accept = false;
        i.ops.clear();
        i.jumps.clear();
        i.end_at = None;
        i.ended = false;
        i.target = Some(t_ms);
        i.keyframes_only = keyframes_only;
        i.media_in = 0;
        i.seek_at = now();
        i.measuring = true;
        i.connect();
        let serial = i.serial;
        i.send(&PlayClientMsg::Seek { t_ms, serial, keyframes_only });
    }

    pub fn set_playing(&self, on: bool) {
        let mut i = self.0.borrow_mut();
        i.want_play = on;
        if on {
            if i.ended {
                return;
            }
            i.play_now();
        } else {
            let _ = i.video.pause();
        }
    }

    pub fn set_rate(&self, x: f64) {
        let mut i = self.0.borrow_mut();
        if (i.rate - x).abs() < 1e-3 {
            return;
        }
        i.rate = x;
        i.video.set_default_playback_rate(x);
        i.video.set_playback_rate(x);
        i.send(&PlayClientMsg::Rate { x: x as f32 });
    }

    /// Adjusts the rate a little to follow another tile (sync view), without telling the
    /// server.
    pub fn trim_rate(&self, x: f64) {
        let i = self.0.borrow();
        if (i.video.playback_rate() - x).abs() > 1e-3 {
            i.video.set_playback_rate(x);
        }
    }

    pub fn rate(&self) -> f64 {
        self.0.borrow().rate
    }

    /// Seconds before a lost connection is opened again (2, doubling up to 30 while nothing
    /// answers).
    pub fn retry_s(&self) -> u64 {
        retry_s(self.0.borrow().lost)
    }

    /// The NAS time shown, once a timeline plays.
    pub fn time_ms(&self) -> Option<u64> {
        self.0.borrow().time_ms()
    }

    /// One frame back (`-1`) or forward (`1`), paused.
    pub fn step(&self, dir: i32) {
        let (back_out, t) = {
            let i = self.0.borrow();
            let _ = i.video.pause();
            let ct = i.video.current_time() + f64::from(dir) * FRAME_S;
            let b = i.video.buffered();
            let inside = (0..b.length()).any(|k| b.start(k).is_ok_and(|s| s <= ct) && b.end(k).is_ok_and(|e| ct <= e));
            if inside {
                i.video.set_current_time(ct.max(0.0));
            }
            (!inside, i.time_ms())
        };
        self.0.borrow_mut().want_play = false;
        if back_out && let Some(t) = t {
            self.seek(if dir < 0 { t.saturating_sub(40) } else { t + 40 }, false);
        }
    }

    /// Shows `t_ms` (sync view): inside what is buffered by moving the playhead, else a seek.
    pub fn nudge(&self, t_ms: u64) {
        let inside = {
            let i = self.0.borrow();
            match &i.hello {
                Some(h) if i.media_in > 0 && t_ms >= h.origin_ms => {
                    let ct = (t_ms - h.origin_ms) as f64 / 1000.0;
                    let b = i.video.buffered();
                    let ok = (0..b.length()).any(|k| b.start(k).is_ok_and(|s| s <= ct) && b.end(k).is_ok_and(|e| ct <= e));
                    if ok {
                        i.video.set_current_time(ct);
                    }
                    ok
                }
                _ => false,
            }
        };
        if !inside {
            self.seek(t_ms, false);
        }
    }

    /// Every 250 ms: acknowledges the playhead, jumps holes, notes the end. The time shown.
    pub fn tick(&self) -> Option<u64> {
        let mut i = self.0.borrow_mut();
        let at = i.time_ms()?;
        let serial = i.serial;
        i.send(&PlayClientMsg::Ack { serial, at_ms: at });
        let origin = i.hello.as_ref().map(|h| h.origin_ms).unwrap_or(0);
        if let Some(&(from, to)) = i.jumps.first()
            && at + 150 >= from
        {
            if at < to {
                i.video.set_current_time(to.saturating_sub(origin) as f64 / 1000.0);
            }
            i.jumps.remove(0);
        }
        let v = &i.video;
        let ct = v.current_time();
        let b = v.buffered();
        let ahead = (0..b.length()).any(|k| b.end(k).is_ok_and(|e| e > ct + 0.1));
        if !v.paused() && v.ready_state() < 3 {
            // a hole nobody announced: the next buffered range close ahead
            if let Some(s) = (0..b.length()).filter_map(|k| b.start(k).ok()).find(|s| *s > ct + 0.02 && *s - ct < 5.0) {
                v.set_current_time(s + 0.01);
            }
        }
        if let Some(e) = i.end_at
            && !i.ended
            && (at + 300 >= e || (!ahead && i.ops.is_empty() && v.ready_state() < 3))
        {
            i.ended = true;
            i.emit(PEv::End { at_ms: e });
        }
        Some(at)
    }

    pub fn ended(&self) -> bool {
        self.0.borrow().ended
    }

    pub fn video(&self) -> HtmlVideoElement {
        self.0.borrow().video.clone()
    }

    pub fn close(&self) {
        self.0.borrow_mut().teardown();
    }
}

/// The page is in full screen.
pub fn fullscreen() -> bool {
    web_sys::window()
        .and_then(|w| w.document())
        .and_then(|d| Reflect::get(&d, &JsValue::from_str("fullscreenElement")).ok())
        .is_some_and(|e| !e.is_null() && !e.is_undefined())
}

/// Enters or leaves full screen with `el`.
pub fn toggle_fullscreen(el: &web_sys::Element) {
    let call = |target: &JsValue, name: &str| {
        if let Ok(f) = Reflect::get(target, &JsValue::from_str(name)).and_then(|f| f.dyn_into::<js_sys::Function>())
            && let Ok(p) = f.call0(target)
            && let Ok(p) = p.dyn_into::<js_sys::Promise>()
        {
            wasm_bindgen_futures::spawn_local(async move {
                let _ = wasm_bindgen_futures::JsFuture::from(p).await;
            });
        }
    };
    if fullscreen() {
        if let Some(d) = web_sys::window().and_then(|w| w.document()) {
            call(&d, "exitFullscreen");
        }
    } else {
        call(el, "requestFullscreen");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_lost_connection_is_asked_again_ever_later() {
        assert_eq!((0..8).map(retry_s).collect::<Vec<_>>(), [2, 2, 4, 8, 16, 30, 30, 30]);
    }
}
