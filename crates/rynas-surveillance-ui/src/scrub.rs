//! Scrub thumbnails (V4, work package U): moving the pointer over a lane shows the key frame
//! nearest before that time. The key frames come from `cameras/{id}/keyframes` (one per
//! slot of the visible window); a frame is the tiny fMP4 of `cameras/{id}/keyframe?t=`,
//! decoded here with WebCodecs' `VideoDecoder` (called through `Reflect`: web-sys's bindings
//! need unstable flags) onto a canvas; without WebCodecs, or when a decode fails, the server's
//! `thumb.jpg?t=&w=160` is shown instead. At most 6 frames are fetched at once and 200 kept
//! (in memory only). The shown `<img>` carries `data-thumb-src` (`webcodecs` | `jpeg`) and,
//! once loaded, `data-thumb-ms` (from the hover to the picture).

use std::cell::RefCell;
use std::collections::{HashMap, HashSet, VecDeque};
use std::rc::Rc;

use js_sys::{Reflect, Uint8Array};
use leptos::prelude::*;
use rynas_api_types::surveillance::KeyframeList;
use wasm_bindgen::JsCast;
use wasm_bindgen::prelude::*;
use wasm_bindgen_futures::JsFuture;

use crate::api;

/// Width of a scrub thumbnail.
pub const THUMB_W: u32 = 160;
const MAX_KEPT: usize = 200;
const MAX_FLIGHT: usize = 6;

// --- the key frame fMP4 -------------------------------------------------------------------------

/// What a decoder needs from a key frame's fMP4.
#[derive(Debug, Clone, PartialEq)]
pub struct KeyFrame {
    /// WebCodecs codec string (`avc1.64001f`, `hvc1.1.6.L93.B0`).
    pub codec: String,
    /// `avcC` / `hvcC` body.
    pub description: Vec<u8>,
    /// The key frame's sample (length-prefixed NAL units).
    pub sample: Vec<u8>,
}

/// The boxes of `b`: (type, body).
fn boxes(mut b: &[u8]) -> Vec<([u8; 4], &[u8])> {
    let mut out = Vec::new();
    while b.len() >= 8 {
        let size = u32::from_be_bytes([b[0], b[1], b[2], b[3]]) as usize;
        let kind = [b[4], b[5], b[6], b[7]];
        let (head, size) = match size {
            0 => (8, b.len()),
            1 if b.len() >= 16 => (16, u64::from_be_bytes(b[8..16].try_into().unwrap_or_default()) as usize),
            s => (8, s),
        };
        if size < head || size > b.len() {
            break;
        }
        out.push((kind, &b[head..size]));
        b = &b[size..];
    }
    out
}

fn child<'a>(b: &'a [u8], kind: &[u8; 4]) -> Option<&'a [u8]> {
    boxes(b).into_iter().find(|(k, _)| k == kind).map(|(_, v)| v)
}

fn path<'a>(mut b: &'a [u8], kinds: &[&[u8; 4]]) -> Option<&'a [u8]> {
    for k in kinds {
        b = child(b, k)?;
    }
    Some(b)
}

/// The codec string of an `hvcC` (ISO/IEC 14496-15 annex E).
fn hevc_codec(tag: &str, c: &[u8]) -> Option<String> {
    let b1 = *c.get(1)?;
    let space = ["", "A", "B", "C"][usize::from(b1 >> 6)];
    let tier = if b1 & 0x20 != 0 { 'H' } else { 'L' };
    let profile = b1 & 0x1f;
    let compat = u32::from_be_bytes(c.get(2..6)?.try_into().ok()?).reverse_bits();
    let level = *c.get(12)?;
    let mut cons: Vec<u8> = c.get(6..12)?.to_vec();
    while cons.last() == Some(&0) {
        cons.pop();
    }
    let mut s = format!("{tag}.{space}{profile}.{compat:X}.{tier}{level}");
    for b in cons {
        s.push_str(&format!(".{b:X}"));
    }
    Some(s)
}

/// Reads the init segment's sample entry and the fragment's first sample.
pub fn parse_keyframe(buf: &[u8]) -> Option<KeyFrame> {
    let top = boxes(buf);
    let moov = top.iter().find(|(k, _)| k == b"moov")?.1;
    let stsd = path(moov, &[b"trak", b"mdia", b"minf", b"stbl", b"stsd"])?;
    // version/flags, entry count, then the first sample entry
    let entry = boxes(stsd.get(8..)?).into_iter().next()?;
    let tag = std::str::from_utf8(&entry.0).ok()?.to_string();
    // a visual sample entry's fixed fields take 78 bytes before its child boxes
    let kids = entry.1.get(78..)?;
    let (codec, description) = match tag.as_str() {
        "avc1" | "avc3" => {
            let c = child(kids, b"avcC")?;
            (format!("{tag}.{:02x}{:02x}{:02x}", c.get(1)?, c.get(2)?, c.get(3)?), c.to_vec())
        }
        "hvc1" | "hev1" => {
            let c = child(kids, b"hvcC")?;
            (hevc_codec(&tag, c)?, c.to_vec())
        }
        _ => return None,
    };
    let mdat = top.iter().find(|(k, _)| k == b"mdat")?.1;
    let size = top
        .iter()
        .find(|(k, _)| k == b"moof")
        .and_then(|(_, m)| path(m, &[b"traf", b"trun"]))
        .and_then(|t| {
            let flags = u32::from_be_bytes([0, *t.get(1)?, *t.get(2)?, *t.get(3)?]);
            if flags & 0x200 == 0 {
                return None;
            }
            let mut o = 8 + if flags & 1 != 0 { 4 } else { 0 } + if flags & 4 != 0 { 4 } else { 0 };
            if flags & 0x100 != 0 {
                o += 4;
            }
            Some(u32::from_be_bytes(t.get(o..o + 4)?.try_into().ok()?) as usize)
        })
        .unwrap_or(mdat.len())
        .min(mdat.len());
    Some(KeyFrame { codec, description, sample: mdat[..size].to_vec() })
}

// --- decoding -----------------------------------------------------------------------------------

fn has_webcodecs() -> bool {
    web_sys::window().and_then(|w| Reflect::get(&w, &JsValue::from_str("VideoDecoder")).ok()).is_some_and(|v| v.is_function())
}

fn obj(pairs: &[(&str, JsValue)]) -> js_sys::Object {
    let o = js_sys::Object::new();
    for (k, v) in pairs {
        let _ = Reflect::set(&o, &JsValue::from_str(k), v);
    }
    o
}

fn method(target: &JsValue, name: &str) -> Option<js_sys::Function> {
    Reflect::get(target, &JsValue::from_str(name)).ok()?.dyn_into().ok()
}

/// Decodes one key frame into a JPEG data URL `THUMB_W` wide.
async fn decode(kf: KeyFrame) -> Option<String> {
    let w = web_sys::window()?;
    let ctor: js_sys::Function = Reflect::get(&w, &JsValue::from_str("VideoDecoder")).ok()?.dyn_into().ok()?;
    let chunk_ctor: js_sys::Function = Reflect::get(&w, &JsValue::from_str("EncodedVideoChunk")).ok()?.dyn_into().ok()?;
    let canvas: web_sys::HtmlCanvasElement = w.document()?.create_element("canvas").ok()?.dyn_into().ok()?;
    let out: Rc<RefCell<Option<String>>> = Rc::new(RefCell::new(None));
    let (o2, c2) = (out.clone(), canvas.clone());
    let on_frame = Closure::<dyn FnMut(JsValue)>::new(move |frame: JsValue| {
        let num = |k: &str| Reflect::get(&frame, &JsValue::from_str(k)).ok().and_then(|v| v.as_f64()).unwrap_or(0.0);
        let (dw, dh) = (num("displayWidth"), num("displayHeight"));
        if dw > 0.0 && dh > 0.0 {
            let tw = f64::from(THUMB_W);
            let th = (tw * dh / dw).round().max(1.0);
            c2.set_width(THUMB_W);
            c2.set_height(th as u32);
            if let Ok(Some(ctx)) = c2.get_context("2d")
                && let Some(draw) = method(&ctx, "drawImage")
            {
                let args = js_sys::Array::of5(&frame, &0.into(), &0.into(), &tw.into(), &th.into());
                if draw.apply(&ctx, &args).is_ok() {
                    *o2.borrow_mut() = c2.to_data_url_with_type("image/jpeg").ok();
                }
            }
        }
        if let Some(close) = method(&frame, "close") {
            let _ = close.call0(&frame);
        }
    });
    let on_error = Closure::<dyn FnMut(JsValue)>::new(|_: JsValue| {});
    let init = obj(&[("output", on_frame.as_ref().clone()), ("error", on_error.as_ref().clone())]);
    let dec = Reflect::construct(&ctor, &js_sys::Array::of1(&init)).ok()?;
    let config = obj(&[
        ("codec", JsValue::from_str(&kf.codec)),
        ("description", Uint8Array::from(kf.description.as_slice()).into()),
        ("optimizeForLatency", JsValue::TRUE),
    ]);
    let result = async {
        method(&dec, "configure")?.call1(&dec, &config).ok()?;
        let chunk = Reflect::construct(
            &chunk_ctor,
            &js_sys::Array::of1(&obj(&[("type", JsValue::from_str("key")), ("timestamp", JsValue::from_f64(0.0)), ("data", Uint8Array::from(kf.sample.as_slice()).into())])),
        )
        .ok()?;
        method(&dec, "decode")?.call1(&dec, &chunk).ok()?;
        let p: js_sys::Promise = method(&dec, "flush")?.call0(&dec).ok()?.dyn_into().ok()?;
        JsFuture::from(p).await.ok()?;
        out.borrow_mut().take()
    }
    .await;
    if let Some(close) = method(&dec, "close") {
        let _ = close.call0(&dec);
    }
    drop((on_frame, on_error));
    result
}

async fn fetch_bytes(path: &str) -> Option<Vec<u8>> {
    let w = web_sys::window()?;
    let init = web_sys::RequestInit::new();
    init.set_method("GET");
    init.set_credentials(web_sys::RequestCredentials::SameOrigin);
    let r: web_sys::Response = JsFuture::from(w.fetch_with_str_and_init(&format!("{}{path}", api::BASE), &init)).await.ok()?.dyn_into().ok()?;
    if !r.ok() {
        return None;
    }
    let buf = JsFuture::from(r.array_buffer().ok()?).await.ok()?;
    Some(Uint8Array::new(&buf).to_vec())
}

// --- the cache ----------------------------------------------------------------------------------

/// A thumbnail on screen.
#[derive(Debug, Clone, PartialEq)]
pub struct Shown {
    pub cam: u64,
    /// The key frame's time.
    pub t_ms: u64,
    pub url: String,
    /// `webcodecs` or `jpeg`.
    pub src: &'static str,
    /// `performance.now()` of the hover that asked for it.
    pub asked: f64,
}

#[derive(Default)]
struct Cache {
    /// (camera, window from, to, step) → key frame times (`None`: being asked).
    frames: HashMap<(u64, u64, u64, u64), Option<Vec<u64>>>,
    thumbs: HashMap<(u64, u64), (String, &'static str)>,
    order: VecDeque<(u64, u64)>,
    flight: HashSet<(u64, u64)>,
    /// The newest hover: (camera, time, window from, to, step, asked).
    want: Option<(u64, u64, u64, u64, u64, f64)>,
    /// A decode failed once: JPEG from now on.
    no_webcodecs: bool,
}

thread_local! {
    static CACHE: RefCell<Cache> = RefCell::new(Cache::default());
}

fn now() -> f64 {
    web_sys::window().and_then(|w| w.performance()).map(|p| p.now()).unwrap_or_else(js_sys::Date::now)
}

/// The key frame at or before `t` (else the first after it).
pub fn snap(frames: &[u64], t: u64) -> Option<u64> {
    let i = frames.partition_point(|f| *f <= t);
    if i > 0 { frames.get(i - 1).copied() } else { frames.first().copied() }
}

/// [`snap`], but only a key frame at most two slots (`step`) away from `t`: over a quiet time
/// the thumbnail goes away instead of showing footage from long before.
pub fn near(frames: &[u64], t: u64, step: u64) -> Option<u64> {
    snap(frames, t).filter(|k| k.abs_diff(t) <= step.saturating_mul(2).max(10_000))
}

/// The pointer is over camera `cam` at `t` (window `from`–`to`, one key frame per `step`).
pub fn hover(cam: u64, t: u64, from: u64, to: u64, step: u64, shown: RwSignal<Option<Shown>>) {
    let asked = now();
    let key = (cam, from, to, step);
    let frames = CACHE.with(|c| {
        let mut c = c.borrow_mut();
        // a new key frame keeps the time of the hover that first asked it
        let asked = match c.want {
            Some(w) if w.0 == cam && w.2 == from && w.3 == to && w.1.abs_diff(t) < step => w.5,
            _ => asked,
        };
        c.want = Some((cam, t, from, to, step, asked));
        if c.frames.len() > 64 {
            c.frames.retain(|_, v| v.is_none());
        }
        match c.frames.get(&key) {
            Some(f) => Some(f.clone()),
            None => {
                c.frames.insert(key, None);
                None
            }
        }
    });
    match frames {
        Some(Some(f)) => show(cam, near(&f, t, step), shown),
        Some(None) => {}
        None => leptos::task::spawn_local(async move {
            let v = api::sv_get::<KeyframeList>(&format!("/cameras/{cam}/keyframes?from={from}&to={to}&step_ms={step}"))
                .await
                .map(|l| {
                    let mut v: Vec<u64> = l.frames.iter().map(|f| f.t_ms).collect();
                    v.sort_unstable();
                    v
                })
                .unwrap_or_default();
            let want = CACHE.with(|c| {
                let mut c = c.borrow_mut();
                c.frames.insert(key, Some(v.clone()));
                c.want
            });
            if let Some(w) = want
                && (w.0, w.2, w.3, w.4) == key
            {
                show(cam, near(&v, w.1, w.4), shown);
            }
        }),
    }
}

/// The pointer left the lanes.
pub fn leave(shown: RwSignal<Option<Shown>>) {
    CACHE.with(|c| c.borrow_mut().want = None);
    shown.set(None);
}

fn wanted_frame(cam: u64, kt: u64) -> bool {
    CACHE.with(|c| {
        let c = c.borrow();
        c.want.is_some_and(|w| w.0 == cam && c.frames.get(&(w.0, w.2, w.3, w.4)).and_then(|f| f.as_ref()).and_then(|f| near(f, w.1, w.4)) == Some(kt))
    })
}

fn show(cam: u64, kt: Option<u64>, shown: RwSignal<Option<Shown>>) {
    let Some(kt) = kt else {
        shown.set(None);
        return;
    };
    if shown.with_untracked(|s| s.as_ref().is_some_and(|s| s.cam == cam && s.t_ms == kt)) {
        return;
    }
    let (hit, start, asked) = CACHE.with(|c| {
        let mut c = c.borrow_mut();
        let asked = c.want.map(|w| w.5).unwrap_or_else(now);
        let hit = c.thumbs.get(&(cam, kt)).cloned();
        if hit.is_some() {
            c.order.retain(|k| *k != (cam, kt));
            c.order.push_back((cam, kt));
        }
        let start = hit.is_none() && c.flight.len() < MAX_FLIGHT && c.flight.insert((cam, kt));
        (hit, start, asked)
    });
    if let Some((url, src)) = hit {
        shown.set(Some(Shown { cam, t_ms: kt, url, src, asked }));
        return;
    }
    if !start {
        return;
    }
    leptos::task::spawn_local(async move {
        let wc = CACHE.with(|c| !c.borrow().no_webcodecs) && has_webcodecs();
        let mut got = None;
        if wc {
            if let Some(kf) = fetch_bytes(&format!("/cameras/{cam}/keyframe?t={kt}")).await.as_deref().and_then(parse_keyframe) {
                got = decode(kf).await.map(|u| (u, "webcodecs"));
            }
            if got.is_none() {
                CACHE.with(|c| c.borrow_mut().no_webcodecs = true);
            }
        }
        if got.is_none() {
            got = api::sv_blob_url(&format!("/cameras/{cam}/thumb.jpg?t={kt}&w={THUMB_W}")).await.ok().map(|u| (u, "jpeg"));
        }
        let again = CACHE.with(|c| {
            let mut c = c.borrow_mut();
            c.flight.remove(&(cam, kt));
            if let Some((url, src)) = &got {
                c.thumbs.insert((cam, kt), (url.clone(), src));
                c.order.push_back((cam, kt));
                while c.order.len() > MAX_KEPT {
                    if let Some(old) = c.order.pop_front()
                        && let Some((u, _)) = c.thumbs.remove(&old)
                        && u.starts_with("blob:")
                    {
                        let _ = web_sys::Url::revoke_object_url(&u);
                    }
                }
            }
            c.want
        });
        if wanted_frame(cam, kt) {
            if let Some((url, src)) = got {
                shown.try_set(Some(Shown { cam, t_ms: kt, url, src, asked }));
            }
        } else if let Some(w) = again
            && let Some(Some(f)) = CACHE.with(|c| c.borrow().frames.get(&(w.0, w.2, w.3, w.4)).cloned())
        {
            // the pointer moved on while this one loaded: show what it is over now
            show(w.0, near(&f, w.1, w.4), shown);
        }
    });
}

/// Records how long the shown picture took (the `<img>`'s `load`).
pub fn loaded(img: &web_sys::HtmlElement, s: &Shown) {
    let _ = img.set_attribute("data-thumb-ms", &(now() - s.asked).round().to_string());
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

    fn keyframe_mp4(entry: &[u8; 4], config: Vec<u8>, sample: &[u8], with_size: bool) -> Vec<u8> {
        let cfg_kind: &[u8; 4] = if entry == b"avc1" { b"avcC" } else { b"hvcC" };
        let mut se = vec![0u8; 78];
        se.extend(bx(cfg_kind, &config));
        let stsd = bx(b"stsd", &[vec![0, 0, 0, 0, 0, 0, 0, 1], bx(entry, &se)].concat());
        let moov = bx(b"moov", &bx(b"trak", &bx(b"mdia", &bx(b"minf", &bx(b"stbl", &stsd)))));
        let trun = if with_size {
            let mut t = vec![0, 0, 0x03, 0x01, 0, 0, 0, 1, 0, 0, 0, 0];
            t.extend_from_slice(&3000u32.to_be_bytes());
            t.extend_from_slice(&(sample.len() as u32).to_be_bytes());
            t
        } else {
            vec![0, 0, 0, 0, 0, 0, 0, 1]
        };
        let moof = bx(b"moof", &bx(b"traf", &bx(b"trun", &trun)));
        let mut mdat = sample.to_vec();
        mdat.extend_from_slice(&[9, 9]);
        [bx(b"ftyp", b"iso6"), moov, moof, bx(b"mdat", &mdat)].concat()
    }

    #[test]
    fn reads_an_h264_key_frame() {
        let k = parse_keyframe(&keyframe_mp4(b"avc1", vec![1, 0x64, 0x00, 0x1f, 0xff], &[0, 0, 0, 2, 0x65, 0x88], true)).unwrap();
        assert_eq!(k.codec, "avc1.64001f");
        assert_eq!(k.description, vec![1, 0x64, 0x00, 0x1f, 0xff]);
        assert_eq!(k.sample, vec![0, 0, 0, 2, 0x65, 0x88]);
        // without a sample size: the whole mdat
        let k = parse_keyframe(&keyframe_mp4(b"avc1", vec![1, 0x42, 0xc0, 0x1e], &[1, 2, 3], false)).unwrap();
        assert_eq!(k.sample, vec![1, 2, 3, 9, 9]);
        assert_eq!(parse_keyframe(b"nonsense"), None);
    }

    #[test]
    fn reads_an_h265_key_frame() {
        // Main profile, main tier, level 93, compatibility flags 0x60000000, progressive+frame-only
        let mut c = vec![1, 0x01, 0x60, 0, 0, 0, 0x90, 0, 0, 0, 0, 0, 93];
        c.extend_from_slice(&[0xf0, 0, 0xfc]);
        let k = parse_keyframe(&keyframe_mp4(b"hvc1", c, &[7], true)).unwrap();
        assert_eq!(k.codec, "hvc1.1.6.L93.90");
    }

    #[test]
    fn snaps_to_the_key_frame_before() {
        let f = [1000, 3000, 5000];
        assert_eq!(snap(&f, 3500), Some(3000));
        assert_eq!(snap(&f, 3000), Some(3000));
        assert_eq!(snap(&f, 10), Some(1000));
        assert_eq!(snap(&f, 9000), Some(5000));
        assert_eq!(snap(&[], 9000), None);
        assert_eq!(near(&f, 3500, 1000), Some(3000));
        assert_eq!(near(&[1000, 600_000], 300_000, 60_000), None, "a quiet time shows nothing");
    }
}
