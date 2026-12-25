//! The full-screen viewer (`docs/photos/03-ui.md`, research: preview ±1 preloaded, zoom loads
//! the original, video played directly with byte ranges, keys ←/→ Esc i z d):
//!
//! - opened from a photo of the timeline at `/photos/asset/<id>` (the address can be shared or
//!   reloaded: alone, without neighbours, until the timeline around it is loaded);
//! - the thumbnail first (already in the browser's cache), the preview over it when it arrives;
//!   the next and the previous previews are fetched ahead;
//! - zoom up to 10×: the wheel and a trackpad's pinch around the pointer, two fingers around
//!   their middle, a double click at its point (2×, again back), `z` or the bar's button, `+`
//!   `−` `0`; the photo is moved by dragging, without leaving an empty band; the original is
//!   fetched on the first zoom when the browser can draw it (JPEG, PNG, WebP, GIF, AVIF) and
//!   shown once loaded, else the preview stays;
//! - swipe or arrows for the neighbours, `Esc` or the close button to go back to the grid;
//! - who may change the photo turns it (↻ `r`, ↺ `Shift+R`): saved on the NAS for everyone,
//!   the file untouched; the renditions come turned, the original (zoom) and a live photo's
//!   clip are turned here;
//! - the info panel (`i`): date with its zone, file, size, camera and exposure, place, stack.

use leptos::prelude::*;
use rynas_api_types::photos::{AssetEdit, AssetInfo, EditResult, PlaceEdit, TakenEdit};
use wasm_bindgen::JsCast;

use crate::api;
use crate::i18n::{lang, t, tn};

/// One photo the viewer can show: what the timeline knows of it.
#[derive(Debug, Clone, PartialEq)]
pub struct Entry {
    pub id: i64,
    /// Rendition version ("" until made).
    pub v: String,
    pub video: bool,
    /// A favorite of the user.
    pub favorite: bool,
}

/// The browser draws these originals itself.
fn drawable(mime: Option<&str>) -> bool {
    matches!(mime, Some("image/jpeg" | "image/png" | "image/webp" | "image/gif" | "image/avif"))
}

/// Starts fetching a preview (kept by the browser's cache for when it is shown).
fn preload(e: &Entry) {
    if e.video || e.v.is_empty() {
        return;
    }
    if let Ok(img) = web_sys::HtmlImageElement::new() {
        img.set_src(&api::preview(e.id, &e.v));
    }
}

/// Forgets the original shown, freeing a turned copy's memory.
fn drop_hi_res(hi_res: RwSignal<Option<(i64, String)>>) {
    if let Some(Some((_, url))) = hi_res.try_get_untracked()
        && url.starts_with("blob:")
    {
        let _ = web_sys::Url::revoke_object_url(&url);
    }
    hi_res.try_set(None);
}

/// Largest canvas drawn for a turned original: what every browser draws (Safari's limit).
const MAX_CANVAS_PIXELS: f64 = 16_000_000.0;

/// A copy of the loaded original `img` turned by `turn` quarter turns clockwise, as a JPEG
/// in memory: `done` gets its address (`blob:`), not called when it cannot be made.
fn turned_copy(img: &web_sys::HtmlImageElement, turn: u8, done: impl FnOnce(String) + 'static) {
    let (w, h) = (f64::from(img.natural_width()), f64::from(img.natural_height()));
    if w < 1.0 || h < 1.0 {
        return;
    }
    let k = (MAX_CANVAS_PIXELS / (w * h)).sqrt().min(1.0);
    let (w, h) = ((w * k).floor().max(1.0), (h * k).floor().max(1.0));
    let (cw, ch) = if turn % 2 == 1 { (h, w) } else { (w, h) };
    let Some(doc) = web_sys::window().and_then(|w| w.document()) else { return };
    let Some(canvas) = doc.create_element("canvas").ok().and_then(|c| c.dyn_into::<web_sys::HtmlCanvasElement>().ok()) else { return };
    canvas.set_width(cw as u32);
    canvas.set_height(ch as u32);
    let Some(ctx) = canvas.get_context("2d").ok().flatten().and_then(|c| c.dyn_into::<web_sys::CanvasRenderingContext2d>().ok()) else { return };
    let _ = ctx.translate(cw / 2.0, ch / 2.0);
    let _ = ctx.rotate(f64::from(turn % 4) * std::f64::consts::FRAC_PI_2);
    if ctx.draw_image_with_html_image_element_and_dw_and_dh(img, -w / 2.0, -h / 2.0, w, h).is_err() {
        return;
    }
    let cb = wasm_bindgen::closure::Closure::once_into_js(move |blob: Option<web_sys::Blob>| {
        if let Some(url) = blob.and_then(|b| web_sys::Url::create_object_url_with_blob(&b).ok()) {
            done(url);
        }
    });
    let _ = canvas.to_blob_with_type_and_encoder_options(cb.unchecked_ref(), "image/jpeg", &wasm_bindgen::JsValue::from_f64(0.95));
}

/// The style of a live photo's clip over a photo turned by `turn` quarter turns: turned the
/// same way (a quarter: its box swapped, the stage's height wide and its width high).
fn motion_style(turn: u8) -> String {
    match turn % 4 {
        1 | 3 => format!(
            "inset:auto;top:50%;left:50%;width:100cqh;height:100cqw;transform:translate(-50%,-50%) rotate({}deg)",
            if turn % 4 == 1 { 90 } else { 270 }
        ),
        2 => "transform:rotate(180deg)".to_string(),
        _ => String::new(),
    }
}

/// A size or a point, in px.
type Pair = (f64, f64);

/// How far a photo is zoomed and moved: `s` times its fitted size, its centre moved by
/// (`x`, `y`) px from the stage's centre.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Zoom {
    pub s: f64,
    pub x: f64,
    pub y: f64,
}

impl Zoom {
    /// The whole photo fitted in the stage.
    pub const FIT: Zoom = Zoom { s: 1.0, x: 0.0, y: 0.0 };
    /// The zoom of a double click, a key or the bar's button.
    pub const STEP: f64 = 2.0;

    pub fn zoomed(self) -> bool {
        self.s > 1.001
    }

    /// Kept inside the stage: no empty band on a side the photo overflows, centred on an axis
    /// it does not fill. `fit` is the photo's fitted size, `stage` the stage's.
    pub fn clamp(self, fit: (f64, f64), stage: (f64, f64)) -> Zoom {
        let half = |f: f64, st: f64| ((f * self.s - st) / 2.0).max(0.0);
        let (hx, hy) = (half(fit.0, stage.0), half(fit.1, stage.1));
        Zoom { s: self.s, x: self.x.clamp(-hx, hx), y: self.y.clamp(-hy, hy) }
    }

    /// Zoomed to `s` (within 1..=`max`) keeping the point at (`px`, `py`) from the stage's
    /// centre where it is: the spot under the pointer stays under it.
    pub fn at(self, s: f64, px: f64, py: f64, max: f64, fit: (f64, f64), stage: (f64, f64)) -> Zoom {
        let s = s.clamp(1.0, max.max(1.0));
        let k = s / self.s;
        Zoom { s, x: px - (px - self.x) * k, y: py - (py - self.y) * k }.clamp(fit, stage)
    }
}

/// The largest zoom (10× the fitted photo, as the best viewers allow).
pub const MAX_ZOOM: f64 = 10.0;

/// The zoom factor of a wheel turn: `delta` px (lines already turned into px); a trackpad's
/// pinch (the wheel with Ctrl) moves in smaller steps, so it counts more.
pub fn wheel_factor(delta: f64, pinch: bool) -> f64 {
    let d = delta.clamp(-200.0, 200.0);
    (-d * if pinch { 0.01 } else { 0.002 }).exp()
}

/// What the pointers down on the stage are doing.
#[derive(Debug, Clone, Copy)]
enum Gesture {
    /// One pointer: a swipe when not zoomed, a move of the photo when zoomed.
    Drag { x0: f64, y0: f64, start: Zoom },
    /// Two fingers: zoom by their distance around their middle, moved with it.
    Pinch { d0: f64, mid0: (f64, f64), start: Zoom },
    /// A pinch ended with a finger still down: nothing until all are up.
    Done,
}

/// The distance of two pointers and their middle.
fn spread(p: &[(i32, f64, f64)]) -> (f64, (f64, f64)) {
    let (a, b) = (p[0], p[1]);
    (((a.1 - b.1).powi(2) + (a.2 - b.2).powi(2)).sqrt().max(1.0), ((a.1 + b.1) / 2.0, (a.2 + b.2) / 2.0))
}

/// How long the bar and the arrows stay without the pointer or a key moving.
const IDLE_MS: u64 = 2500;

/// A video: the original, and when this browser cannot play it a copy the NAS makes once
/// (`asset/{id}/play`), with how far it has got meanwhile.
#[component]
fn VideoPlayer(id: i64, poster: Signal<String>) -> impl IntoView {
    use rynas_api_types::photos::{PlayState, PlayStatus};
    // None: the original; Some: the copy's state
    let copy = RwSignal::new(None::<PlayStatus>);
    let alive = StoredValue::new(true);
    on_cleanup(move || alive.set_value(false));
    let poll = move || {
        leptos::task::spawn_local(async move {
            loop {
                if !alive.try_get_value().unwrap_or(false) {
                    return;
                }
                let s = api::get::<PlayStatus>(&format!("/asset/{id}/play/status")).await;
                let done = match s {
                    Ok(s) => {
                        let end = matches!(s.state, PlayState::Ready | PlayState::Failed);
                        copy.try_set(Some(s));
                        end
                    }
                    Err(_) => {
                        copy.try_set(Some(PlayStatus { state: PlayState::Failed, percent: 0, error: None }));
                        true
                    }
                };
                if done {
                    return;
                }
                api::sleep_ms(2000).await;
            }
        });
    };
    let failed_original = move |_| {
        if copy.get_untracked().is_none() {
            copy.set(Some(PlayStatus::default()));
            poll();
        }
    };
    move || match copy.get() {
        None => view! { <video class="ph-media" src=api::original(id, false) controls autoplay playsinline poster=poster on:error=failed_original></video> }.into_any(),
        Some(s) if s.state == PlayState::Ready => view! { <video class="ph-media" src=api::play(id) controls autoplay playsinline poster=poster></video> }.into_any(),
        Some(s) if s.state == PlayState::Failed => view! { <p class="ph-video-note">{t("video.failed")}</p> }.into_any(),
        Some(s) => view! {
            <div class="ph-video-note" role="status">
                <span>{t("video.preparing")}</span>
                <span class="ph-video-pct">{format!("{}%", s.percent)}</span>
            </div>
        }.into_any(),
    }
}

#[component]
pub fn Viewer(
    /// The photo shown, `None` when closed.
    current: RwSignal<Option<i64>>,
    /// The photos in timeline order (those loaded), for the neighbours.
    order: Signal<Vec<Entry>>,
    /// Closes the viewer (back to the grid).
    on_close: Callback<()>,
    /// The photo became a favorite (`true`) or stopped being one.
    on_favorite: Callback<(i64, bool)>,
    /// The photo's renditions changed (turned, or the turn undone): its new version and its
    /// width / height × 1000 as shown, for the grid.
    #[prop(optional)]
    on_version: Option<Callback<(i64, String, Option<u32>)>>,
) -> impl IntoView {
    let info_open = RwSignal::new(false);
    let zoom = RwSignal::new(Zoom::FIT);
    // a finger or the mouse moving the photo: no easing, it follows
    let moving = RwSignal::new(false);
    let preview_ready = RwSignal::new(false);
    // the pointers down on the stage (id, x, y) and the gesture they started
    let pointers: StoredValue<Vec<(i32, f64, f64)>> = StoredValue::new(Vec::new());
    let gesture: StoredValue<Option<Gesture>> = StoredValue::new(None);
    // the photo whose original is loaded (shown from then on), and the one being fetched
    // (its id, its address: the original, or a copy turned as the photo shows)
    let hi_res: RwSignal<Option<(i64, String)>> = RwSignal::new(None);
    let fetching: StoredValue<Option<i64>> = StoredValue::new(None);
    let stage_ref = NodeRef::<leptos::html::Div>::new();
    let img_ref = NodeRef::<leptos::html::Img>::new();
    let wheel_cb = StoredValue::new_local(None::<wasm_bindgen::closure::Closure<dyn FnMut(web_sys::WheelEvent)>>);
    let entry = Memo::new(move |_| {
        let id = current.get()?;
        Some(order.with(|o| o.iter().find(|e| e.id == id).cloned()).unwrap_or(Entry { id, v: String::new(), video: false, favorite: false }))
    });
    let neighbours = Memo::new(move |_| {
        let id = current.get()?;
        order.with(|o| {
            let i = o.iter().position(|e| e.id == id)?;
            Some((i.checked_sub(1).map(|p| o[p].clone()), o.get(i + 1).cloned()))
        })
    });
    // the details: always (the viewer needs the type and the version of a photo opened from
    // its address), shown in the panel
    let info = LocalResource::new(move || {
        let id = current.get();
        async move {
            match id {
                Some(id) => api::get::<AssetInfo>(&format!("/asset/{id}")).await.ok(),
                None => None,
            }
        }
    });
    let details = Memo::new(move |_| info.get().flatten().filter(|i| Some(i.id) == current.get()));
    // the faces, while the panel is open (not on a public link's page: no people there)
    let with_faces = use_context::<crate::share::ShareMode>().is_none();
    let faces = crate::faces::load(current, Signal::derive(move || with_faces && info_open.get()));
    let lit_face: RwSignal<Option<i64>> = RwSignal::new(None);
    // why a download does not start (a public link's video), as a key of the texts
    let note = RwSignal::new(None::<&'static str>);
    // a new photo: fresh view (only then: the months loaded behind change the neighbours too,
    // and must not take the zoom away from the photo being looked at)
    Effect::new(move || {
        current.track();
        zoom.set(Zoom::FIT);
        drop_hi_res(hi_res);
        fetching.set_value(None);
        preview_ready.set(false);
        note.set(None);
    });
    // the neighbours fetched ahead
    Effect::new(move || {
        if let Some((p, n)) = neighbours.get() {
            n.iter().chain(p.iter()).for_each(preload);
        }
    });
    let step = move |forward: bool| {
        if let Some((p, n)) = neighbours.get_untracked()
            && let Some(e) = if forward { n } else { p }
        {
            current.set(Some(e.id));
            if let Some(h) = web_sys::window().and_then(|w| w.history().ok()) {
                let _ = h.replace_state_with_url(&wasm_bindgen::JsValue::NULL, "", Some(&api::asset_href(e.id)));
            }
        }
    };
    // a public link's page: no marks; the original only when the link allows it
    let share = use_context::<crate::share::ShareMode>();
    let can_mark = share.is_none();
    let can_download = share.is_none_or(|s| s.allow_download);
    let video = move || entry.get().is_some_and(|e| e.video) || details.get().is_some_and(|d| d.video);
    let download = move || {
        let Some(id) = current.get_untracked().filter(|_| can_download) else { return };
        let url = api::original(id, true);
        if share.is_none() || !untrack(video) {
            api::save(&url);
            return;
        }
        // a link that hides the location may have to wait for a copy of the video without it
        note.set(None);
        leptos::task::spawn_local(async move {
            let why = match api::head(&url).await {
                Some(503) => "link.video_wait",
                Some(403) => "link.video_refused",
                _ => {
                    api::save(&url);
                    return;
                }
            };
            if current.try_get_untracked().flatten() == Some(id) {
                note.try_set(Some(why));
            }
        });
    };
    // what the stage holds, built again for another photo only: a favorite toggled (which
    // changes the timeline's entry) must not start a video from the beginning
    let media = Memo::new(move |_| (current.get(), video()));
    // the sizes zoom works with: the photo fitted, the stage, and where the stage is
    let measure = move || -> Option<(Pair, Pair, Pair)> {
        let img = img_ref.get_untracked()?;
        let r = stage_ref.get_untracked()?.get_bounding_client_rect();
        let fit = (f64::from(img.offset_width()), f64::from(img.offset_height()));
        (fit.0 > 0.0 && fit.1 > 0.0).then_some((fit, (r.width(), r.height()), (r.left(), r.top())))
    };
    // a point of the window from the stage's centre
    let from_centre = move |cx: f64, cy: f64| match measure() {
        Some((_, st, (l, t))) => (cx - l - st.0 / 2.0, cy - t - st.1 / 2.0),
        None => (0.0, 0.0),
    };
    // the original, when the browser draws it: fetched on the first zoom, shown once loaded
    let load_original = move || {
        let Some(id) = current.get_untracked() else { return };
        if hi_res.with_untracked(|h| h.as_ref().is_some_and(|h| h.0 == id))
            || fetching.get_value() == Some(id)
            || !details.get_untracked().is_some_and(|d| d.id == id && drawable(d.mime.as_deref()))
        {
            return;
        }
        let turn = details.get_untracked().map_or(0, |d| d.turn % 4);
        fetching.set_value(Some(id));
        if let Ok(img) = web_sys::HtmlImageElement::new() {
            let loaded = img.clone();
            // still this photo, turned as it was asked (not turned again meanwhile)
            let still = move || current.try_get_untracked().flatten() == Some(id) && details.try_get_untracked().flatten().is_some_and(|d| d.id == id && d.turn % 4 == turn);
            let done = wasm_bindgen::closure::Closure::once_into_js(move || {
                if !still() {
                    fetching.try_set_value(None);
                    return;
                }
                if turn == 0 {
                    hi_res.try_set(Some((id, api::original(id, false))));
                } else {
                    // the browser turns the original as its file says; the turn made in
                    // Photos is drawn here (the NAS turns only the renditions)
                    turned_copy(&loaded, turn, move |url| {
                        if still() {
                            drop_hi_res(hi_res);
                            hi_res.try_set(Some((id, url)));
                        } else {
                            let _ = web_sys::Url::revoke_object_url(&url);
                        }
                    });
                }
            });
            img.set_onload(Some(done.unchecked_ref()));
            img.set_src(&api::original(id, false));
        }
    };
    // zoomed to `s` around a point from the stage's centre
    let zoom_to = move |s: f64, px: f64, py: f64| {
        if video() {
            return;
        }
        let Some((fit, st, _)) = measure() else { return };
        let z = zoom.get_untracked().at(s, px, py, MAX_ZOOM, fit, st);
        zoom.set(z);
        if z.zoomed() {
            load_original();
        }
    };
    // the double click, `z` and the bar's button: in to 2× at the point, or back out
    let toggle_zoom = move |px: f64, py: f64| {
        if zoom.get_untracked().zoomed() {
            zoom.set(Zoom::FIT);
        } else {
            zoom_to(Zoom::STEP, px, py);
        }
    };
    // the wheel zooms around the pointer; listened on the stage itself and not passive, so
    // the page (or the browser, with Ctrl) does not zoom instead
    Effect::new(move || {
        let Some(el) = stage_ref.get() else { return };
        let cb = wasm_bindgen::closure::Closure::<dyn FnMut(web_sys::WheelEvent)>::new(move |ev: web_sys::WheelEvent| {
            ev.prevent_default();
            let Some(z) = zoom.try_get_untracked() else { return };
            let d = ev.delta_y()
                * match ev.delta_mode() {
                    1 => 16.0,
                    2 => 400.0,
                    _ => 1.0,
                };
            let (px, py) = from_centre(f64::from(ev.client_x()), f64::from(ev.client_y()));
            zoom_to(z.s * wheel_factor(d, ev.ctrl_key()), px, py);
        });
        let opts = web_sys::AddEventListenerOptions::new();
        opts.set_passive(false);
        let _ = el.add_event_listener_with_callback_and_add_event_listener_options("wheel", cb.as_ref().unchecked_ref(), &opts);
        // kept as long as the stage: a new stage replaces it
        wheel_cb.set_value(Some(cb));
    });
    // a live or motion photo: its clip plays once over the picture when it opens, again with
    // the LIVE button or `L`
    // keyed on the photo and its details only: a favorite toggled (which changes the
    // timeline's entry) must not start the clip again
    let clip = Memo::new(move |_| details.get().map(|d| (d.id, d.motion && !d.video)));
    let motion = move || clip.get().is_some_and(|c| c.1);
    let playing = RwSignal::new(false);
    Effect::new(move || {
        playing.set(motion());
    });
    // the mark: what was set here, else the grid's, else the details'
    let fav_set: RwSignal<Option<(i64, bool)>> = RwSignal::new(None);
    // another photo: the details (fetched again) say its mark
    Effect::new(move || {
        current.track();
        fav_set.set(None);
    });
    let favorite = move || {
        let id = current.get()?;
        if let Some((i, f)) = fav_set.get()
            && i == id
        {
            return Some(f);
        }
        details.get().map(|d| d.favorite).or_else(|| entry.get().map(|e| e.favorite))
    };
    let toggle_favorite = move || {
        if !can_mark {
            return;
        }
        let Some(id) = current.get_untracked() else { return };
        let on = !favorite().unwrap_or(false);
        fav_set.set(Some((id, on)));
        leptos::task::spawn_local(async move {
            let req = rynas_api_types::photos::MarkRequest { ids: vec![id], favorite: Some(on), archived: None };
            match api::post::<_, rynas_api_types::photos::MarkResult>("/assets/mark", &req).await {
                Ok(_) => on_favorite.run((id, on)),
                // not saved: the star shows the truth again
                Err(_) => fav_set.set(Some((id, !on))),
            }
        });
    };
    // turning (who may change the photo; not a video): saved on the NAS for everyone, the
    // file never touched; the details come again with the new version
    let can_turn = move || can_mark && details.get().is_some_and(|d| d.editable && !d.video && Some(d.id) == current.get());
    let turning = StoredValue::new(false);
    let turn_photo = move |quarters: i8| {
        if !can_turn() || turning.get_value() {
            return;
        }
        let Some(id) = current.get_untracked() else { return };
        turning.set_value(true);
        leptos::task::spawn_local(async move {
            let req = AssetEdit { ids: vec![id], turn: Some(quarters), ..Default::default() };
            let r = api::post::<_, EditResult>("/assets/edit", &req).await;
            turning.try_set_value(false);
            if matches!(r, Ok(ref r) if r.edited > 0) && current.try_get_untracked().flatten() == Some(id) {
                zoom.try_set(Zoom::FIT);
                // the original is turned again on the next zoom
                drop_hi_res(hi_res);
                fetching.try_set_value(None);
                info.refetch();
            }
        });
    };
    // details whose version differs from the grid's (turned here, or the turn undone in the
    // panel): the grid takes it
    Effect::new(move || {
        let Some(d) = details.get() else { return };
        let Some(e) = entry.get_untracked() else { return };
        if d.id != e.id || d.v.is_empty() || d.v == e.v {
            return;
        }
        let r = match (d.preview_w, d.preview_h) {
            (Some(w), Some(h)) if w > 0 && h > 0 => Some(((u64::from(w) * 1000 / u64::from(h)) as u32).clamp(50, 20_000)),
            _ => None,
        };
        if let Some(cb) = on_version {
            cb.run((d.id, d.v.clone(), r));
        }
    });
    // the bar and the arrows go after a moment without the pointer or a key moving, and come
    // back with them (the bar stays while the pointer is over it: CSS)
    let idle = RwSignal::new(false);
    let activity = StoredValue::new(0u64);
    let wake = move || {
        let n = activity.get_value().wrapping_add(1);
        activity.set_value(n);
        if idle.get_untracked() {
            idle.set(false);
        }
        set_timeout(
            move || {
                if activity.try_get_value() == Some(n) {
                    idle.try_set(true);
                }
            },
            std::time::Duration::from_millis(IDLE_MS),
        );
    };
    Effect::new(move || {
        if current.get().is_some() {
            wake();
        }
    });
    let listener = window_event_listener(leptos::ev::keydown, move |ev| {
        if current.get_untracked().is_none() || ev.ctrl_key() || ev.meta_key() || ev.alt_key() {
            return;
        }
        wake();
        // a description, a date or a name being typed is no shortcut; Esc leaves the field
        // (which saves it), a second one closes the viewer
        if crate::typing(&ev) {
            if ev.key() == "Escape"
                && let Some(field) = ev.target().and_then(|t| t.dyn_into::<web_sys::HtmlElement>().ok())
            {
                let _ = field.blur();
            }
            return;
        }
        match ev.key().as_str() {
            "ArrowRight" => step(true),
            "ArrowLeft" => step(false),
            "Escape" => on_close.run(()),
            "i" => info_open.update(|o| *o = !*o),
            "z" => toggle_zoom(0.0, 0.0),
            "+" | "=" => zoom_to(zoom.get_untracked().s * 1.5, 0.0, 0.0),
            "-" => zoom_to(zoom.get_untracked().s / 1.5, 0.0, 0.0),
            "0" => zoom.set(Zoom::FIT),
            "d" => download(),
            "f" => toggle_favorite(),
            "r" => turn_photo(1),
            "R" => turn_photo(-1),
            "l" => {
                if motion() {
                    playing.update(|p| *p = !*p);
                }
            }
            _ => return,
        }
        ev.prevent_default();
    });
    // a window listener stays after its view unless removed
    on_cleanup(move || listener.remove());

    let src = move || {
        let e = entry.get()?;
        let d = details.get();
        // the details' version once they are this photo's (turned here: newer than the grid's)
        let v = match d.as_ref().filter(|d| d.id == e.id && !d.v.is_empty()) {
            Some(d) => d.v.clone(),
            None => e.v.clone(),
        };
        if let Some((i, url)) = hi_res.get()
            && i == e.id
        {
            return Some(url);
        }
        (!v.is_empty()).then(|| api::preview(e.id, &v))
    };
    let thumb = move || {
        let e = entry.get()?;
        (!e.v.is_empty()).then(|| format!("url(\"{}\")", api::thumb(e.id, &e.v)))
    };

    view! {
        <Show when=move || current.get().is_some()>
            <div
                class="ph-viewer"
                class:info=move || info_open.get()
                class:idle=move || idle.get()
                role="dialog"
                aria-modal="true"
                on:pointermove=move |_| wake()
                on:pointerdown=move |_| wake()
                on:wheel=move |_| wake()
                on:focusin=move |_| wake()
            >
                <div
                    class="ph-stage"
                    node_ref=stage_ref
                    class:zoomed=move || zoom.get().zoomed()
                    class:moving=move || moving.get()
                    on:dblclick=move |ev: leptos::ev::MouseEvent| {
                        let (px, py) = from_centre(f64::from(ev.client_x()), f64::from(ev.client_y()));
                        toggle_zoom(px, py);
                    }
                    on:pointerdown=move |ev: leptos::ev::PointerEvent| {
                        if ev.button() > 0 {
                            return;
                        }
                        if let Some(el) = stage_ref.get_untracked() {
                            let _ = el.set_pointer_capture(ev.pointer_id());
                        }
                        let (x, y) = (f64::from(ev.client_x()), f64::from(ev.client_y()));
                        pointers.update_value(|p| {
                            p.retain(|q| q.0 != ev.pointer_id());
                            p.push((ev.pointer_id(), x, y));
                        });
                        let z = zoom.get_untracked();
                        let p = pointers.get_value();
                        gesture.set_value(match p.len() {
                            1 => Some(Gesture::Drag { x0: x, y0: y, start: z }),
                            2 => {
                                let (d0, (mx, my)) = spread(&p);
                                Some(Gesture::Pinch { d0, mid0: from_centre(mx, my), start: z })
                            }
                            _ => Some(Gesture::Done),
                        });
                    }
                    on:pointermove=move |ev: leptos::ev::PointerEvent| {
                        let (x, y) = (f64::from(ev.client_x()), f64::from(ev.client_y()));
                        let mut known = false;
                        pointers.update_value(|p| {
                            if let Some(q) = p.iter_mut().find(|q| q.0 == ev.pointer_id()) {
                                (q.1, q.2) = (x, y);
                                known = true;
                            }
                        });
                        if !known {
                            return;
                        }
                        let Some((fit, st, _)) = measure() else { return };
                        match gesture.get_value() {
                            Some(Gesture::Drag { x0, y0, start }) if start.zoomed() => {
                                moving.set(true);
                                zoom.set(Zoom { x: start.x + x - x0, y: start.y + y - y0, ..start }.clamp(fit, st));
                            }
                            Some(Gesture::Pinch { d0, mid0, start }) => {
                                let p = pointers.get_value();
                                if p.len() < 2 {
                                    return;
                                }
                                moving.set(true);
                                let (d, (mx, my)) = spread(&p);
                                let mid = from_centre(mx, my);
                                // the spot under the fingers' first middle follows their middle
                                let s = (start.s * d / d0).clamp(1.0, MAX_ZOOM);
                                let k = s / start.s;
                                let z = Zoom { s, x: mid.0 - (mid0.0 - start.x) * k, y: mid.1 - (mid0.1 - start.y) * k }.clamp(fit, st);
                                zoom.set(z);
                                if z.zoomed() {
                                    load_original();
                                }
                            }
                            _ => {}
                        }
                    }
                    on:pointerup=move |ev: leptos::ev::PointerEvent| {
                        // a swipe: one pointer, a mostly horizontal move of more than 60 px,
                        // when not zoomed
                        if let Some(Gesture::Drag { x0, y0, start }) = gesture.get_value()
                            && !start.zoomed()
                            && !zoom.get_untracked().zoomed()
                        {
                            let (dx, dy) = (f64::from(ev.client_x()) - x0, f64::from(ev.client_y()) - y0);
                            if dx.abs() > 60.0 && dx.abs() > 2.0 * dy.abs() {
                                step(dx < 0.0);
                            }
                        }
                        pointers.update_value(|p| p.retain(|q| q.0 != ev.pointer_id()));
                        let left = pointers.with_value(Vec::len);
                        gesture.set_value(if left == 0 { None } else { Some(Gesture::Done) });
                        if left == 0 {
                            moving.set(false);
                        }
                    }
                    on:pointercancel=move |ev: leptos::ev::PointerEvent| {
                        pointers.update_value(|p| p.retain(|q| q.0 != ev.pointer_id()));
                        if pointers.with_value(Vec::is_empty) {
                            gesture.set_value(None);
                            moving.set(false);
                        }
                    }
                >
                    {move || if let (Some(id), true) = media.get() {
                        view! { <VideoPlayer id poster=Signal::derive(move || src().unwrap_or_default()) /> }.into_any()
                    } else {
                        view! {
                            <img
                                class="ph-media"
                                class:ready=move || preview_ready.get()
                                style:background-image=thumb
                                node_ref=img_ref
                                style:transform=move || {
                                    let z = zoom.get();
                                    if z.zoomed() { format!("translate({}px,{}px) scale({})", z.x, z.y, z.s) } else { String::new() }
                                }
                                src=move || src().unwrap_or_default()
                                alt=""
                                draggable="false"
                                on:load=move |_| preview_ready.set(true)
                            />
                            <crate::faces::FaceBoxes faces img=img_ref stage=stage_ref lit=lit_face
                                show=Signal::derive(move || info_open.get() && preview_ready.get() && !zoom.get().zoomed()) />
                            <Show when=move || playing.get() && !zoom.get().zoomed()>
                                <video
                                    class="ph-motion"
                                    style=move || motion_style(details.get().map_or(0, |d| d.turn))
                                    src=move || current.get().map(api::motion).unwrap_or_default()
                                    autoplay
                                    muted
                                    playsinline
                                    on:ended=move |_| playing.set(false)
                                    on:error=move |_| playing.set(false)
                                ></video>
                            </Show>
                        }.into_any()
                    }}
                </div>
                <div class="ph-view-bar">
                    <button type="button" class="ph-icon-btn" on:click=move |_| on_close.run(()) title=move || t("close") aria-label=move || t("close")>"✕"</button>
                    <span class="ph-view-title">{move || details.get().map(|d| d.taken.map(|t| when(t, d.tz, d.taken_src.as_deref())).unwrap_or_default())}</span>
                    <button
                        type="button"
                        class="ph-icon-btn"
                        class:ph-hidden=!can_mark
                        class:active=move || favorite() == Some(true)
                        aria-pressed=move || (favorite() == Some(true)).to_string()
                        on:click=move |_| toggle_favorite()
                        title=move || format!("{} (F)", t("act.favorite"))
                        aria-label=move || t("act.favorite")
                    >
                        {move || if favorite() == Some(true) { "★" } else { "☆" }}
                    </button>
                    <Show when=motion>
                        <button
                            type="button"
                            class="ph-icon-btn ph-live-btn"
                            class:active=move || playing.get()
                            aria-pressed=move || playing.get().to_string()
                            on:click=move |_| playing.update(|p| *p = !*p)
                            title=move || format!("{} (L)", t("live"))
                            aria-label=move || t("live")
                        >"LIVE"</button>
                    </Show>
                    <Show when=can_turn>
                        <button
                            type="button"
                            class="ph-icon-btn ph-turn-left"
                            on:click=move |_| turn_photo(-1)
                            title=move || format!("{} (Shift+R)", t("turn_left"))
                            aria-label=move || t("turn_left")
                        >"↺"</button>
                        <button
                            type="button"
                            class="ph-icon-btn ph-turn-right"
                            on:click=move |_| turn_photo(1)
                            title=move || format!("{} (R)", t("turn_right"))
                            aria-label=move || t("turn_right")
                        >"↻"</button>
                    </Show>
                    <Show when=move || !video()>
                        <button
                            type="button"
                            class="ph-icon-btn ph-zoom-btn"
                            class:active=move || zoom.get().zoomed()
                            aria-pressed=move || zoom.get().zoomed().to_string()
                            on:click=move |_| toggle_zoom(0.0, 0.0)
                            title=move || format!("{} (Z, +, −, 0)", t("zoom"))
                            aria-label=move || t("zoom")
                        >
                            {move || if zoom.get().zoomed() { "⊖" } else { "⊕" }}
                        </button>
                    </Show>
                    <button type="button" class="ph-icon-btn" class:ph-hidden=!can_download on:click=move |_| download() title=move || t("download") aria-label=move || t("download")>"⤓"</button>
                    <button type="button" class="ph-icon-btn" class:active=move || info_open.get() on:click=move |_| info_open.update(|o| *o = !*o) title=move || t("info") aria-label=move || t("info")>"ⓘ"</button>
                </div>
                {move || note.get().map(|k| view! { <div class="ph-toast" role="status" on:click=move |_| note.set(None)>{t(k)}</div> })}
                <Show when=move || neighbours.get().is_some_and(|(p, _)| p.is_some())>
                    <button type="button" class="ph-nav ph-prev" on:click=move |_| step(false) aria-label=move || t("prev")>"‹"</button>
                </Show>
                <Show when=move || neighbours.get().is_some_and(|(_, n)| n.is_some())>
                    <button type="button" class="ph-nav ph-next" on:click=move |_| step(true) aria-label=move || t("next")>"›"</button>
                </Show>
                <Show when=move || info_open.get()>
                    <aside class="ph-info">
                        {move || details.get().map(|i| {
                            let editable = i.editable;
                            let i2 = i.clone();
                            view! {
                                {editable.then(|| view! { <EditPanel i=i2 saved=Callback::new(move |_| info.refetch()) /> })}
                                {info_view(i)}
                            }
                        })}
                        {with_faces.then(|| view! { <crate::faces::FacesPanel faces lit=lit_face /> })}
                    </aside>
                </Show>
            </div>
        </Show>
    }
}

/// The date and time a photo was taken, with its zone when known; the day alone when the
/// date comes from a file name without a time (messaging apps).
fn when(t: i64, tz: Option<i32>, src: Option<&str>) -> String {
    let d = js_sys::Date::new(&wasm_bindgen::JsValue::from_f64((t * 1000) as f64));
    let opts = js_sys::Object::new();
    let day_only = src == Some("name") && t.rem_euclid(86_400) == 0;
    let fields: &[(&str, &str)] = if day_only {
        &[("weekday", "short"), ("day", "numeric"), ("month", "long"), ("year", "numeric"), ("timeZone", "UTC")]
    } else {
        &[("weekday", "short"), ("day", "numeric"), ("month", "long"), ("year", "numeric"), ("hour", "2-digit"), ("minute", "2-digit"), ("timeZone", "UTC")]
    };
    for (k, v) in fields {
        let _ = js_sys::Reflect::set(&opts, &(*k).into(), &(*v).into());
    }
    let s = d.to_locale_string(&lang(), &opts).as_string().unwrap_or_default();
    match tz {
        Some(z) => format!("{s} (UTC{}{:02}:{:02})", if z < 0 { '−' } else { '+' }, z.abs() / 60, z.abs() % 60),
        None => s,
    }
}

/// Bytes as the browser's language writes numbers: "4.2 MB".
pub fn size(b: u64) -> String {
    let units = ["B", "KB", "MB", "GB"];
    let mut v = b as f64;
    let mut u = 0;
    while v >= 1000.0 && u + 1 < units.len() {
        v /= 1000.0;
        u += 1;
    }
    if u == 0 { format!("{b} B") } else { format!("{v:.1} {}", units[u]) }
}

/// "1/125 s · f/1.8 · 24 mm · ISO 100" from what is known.
pub fn exposure(i: &AssetInfo) -> String {
    let mut parts = Vec::new();
    if let Some(e) = i.exposure.filter(|e| *e > 0.0) {
        parts.push(if e < 1.0 { format!("1/{} s", (1.0 / e).round()) } else { format!("{e} s") });
    }
    if let Some(f) = i.fnum {
        parts.push(format!("f/{f:.1}"));
    }
    if let Some(f) = i.focal {
        parts.push(format!("{} mm", f.round()));
    }
    if let Some(iso) = i.iso {
        parts.push(format!("ISO {iso}"));
    }
    parts.join(" · ")
}

/// Local seconds (read as UTC) as a `datetime-local` value.
fn local_input(t: i64) -> String {
    let d = js_sys::Date::new(&wasm_bindgen::JsValue::from_f64(t as f64 * 1000.0));
    format!("{:04}-{:02}-{:02}T{:02}:{:02}", d.get_utc_full_year(), d.get_utc_month() + 1, d.get_utc_date(), d.get_utc_hours(), d.get_utc_minutes())
}

/// A `datetime-local` value as local seconds (read as UTC).
fn parse_local(v: &str) -> Option<i64> {
    let ms = js_sys::Date::parse(&format!("{v}:00Z"));
    (!ms.is_nan()).then(|| (ms / 1000.0) as i64)
}

/// "UTC+02:00" for an offset in minutes.
fn offset_label(z: i32) -> String {
    format!("UTC{}{:02}:{:02}", if z < 0 { '−' } else { '+' }, z.abs() / 60, z.abs() % 60)
}

/// Whether edits are also written next to the photo, in a sidecar (`XMP`), for photo editors
/// and other photo apps: this browser's choice, on unless turned off.
const XMP_KEY: &str = "rynas.photos.xmp";

fn store() -> Option<web_sys::Storage> {
    web_sys::window().and_then(|w| w.local_storage().ok().flatten())
}

fn xmp_on() -> bool {
    store().and_then(|s| s.get_item(XMP_KEY).ok().flatten()).as_deref() != Some("0")
}

fn enc(s: &str) -> String {
    String::from(js_sys::encode_uri_component(s))
}

/// Writes photo `id`'s sidecar through the file manager (as the user: their rights decide), over
/// the one there was.
async fn write_sidecar(id: i64) -> Result<(), api::Fail> {
    let s = api::get::<rynas_api_types::photos::XmpSidecar>(&format!("/asset/{id}/xmp")).await?;
    const DIGITS: &[u8] = b"abcdefghijklmnopqrstuvwxyz0123456789";
    let upload: String = (0..16).map(|_| DIGITS[(js_sys::Math::random() * DIGITS.len() as f64) as usize % DIGITS.len()] as char).collect();
    let url = format!("/api/v1/files/upload?dir={}&name={}&id={upload}&total={}&overwrite=1", enc(&s.dir), enc(&s.name), s.text.len());
    api::post_api_text::<serde_json::Value>(&url, s.text).await.map(|_| ())
}

/// Before a Reset of the edits: the sidecar Photos wrote goes to the recycle bin (the file is read
/// again without it); an editor's stays.
async fn drop_sidecar(id: i64) {
    if let Ok(s) = api::get::<rynas_api_types::photos::XmpSidecar>(&format!("/asset/{id}/xmp")).await
        && s.exists
        && s.ours
    {
        let job = serde_json::json!({ "op": "delete", "sources": [format!("{}/{}", s.dir, s.name)] });
        let _ = api::post_api::<_, serde_json::Value>("/api/v1/files/jobs/new", &job).await;
    }
}

/// What a user who may write the library changes: stars, description, date, place, Reset.
#[component]
fn EditPanel(i: AssetInfo, saved: Callback<()>) -> impl IntoView {
    let id = i.id;
    let rating = RwSignal::new(i.rating);
    let desc = RwSignal::new(i.description.clone().unwrap_or_default());
    let desc_saved = StoredValue::new(i.description.clone().unwrap_or_default());
    let failed = RwSignal::new(false);
    let editing_date = RwSignal::new(false);
    let editing_place = RwSignal::new(false);
    let date_v = RwSignal::new(i.taken.map(local_input).unwrap_or_default());
    let tz_v = RwSignal::new(i.tz.map(|z| z.to_string()).unwrap_or_default());
    let lat_v = RwSignal::new(i.lat.map(|v| format!("{v:.6}")).unwrap_or_default());
    let lon_v = RwSignal::new(i.lon.map(|v| format!("{v:.6}")).unwrap_or_default());
    let xmp = RwSignal::new(xmp_on());
    let send = move |e: AssetEdit, reload: bool| {
        failed.set(false);
        let (reset, sidecar) = (e.reset, xmp.get_untracked());
        leptos::task::spawn_local(async move {
            if reset && sidecar {
                drop_sidecar(id).await;
            }
            match api::post::<_, EditResult>("/assets/edit", &AssetEdit { ids: vec![id], ..e }).await {
                Ok(r) if r.edited > 0 => {
                    // the new values next to the photo too
                    if sidecar && !reset && write_sidecar(id).await.is_err() {
                        failed.set(true);
                    }
                    if reload {
                        saved.run(());
                    }
                }
                _ => failed.set(true),
            }
        });
    };
    let rate = move |n: u8| {
        let n = if rating.get_untracked() == n { 0 } else { n };
        rating.set(n);
        send(AssetEdit { rating: Some(n), ..Default::default() }, false);
    };
    let save_desc = move || {
        let d = desc.get_untracked();
        if d != desc_saved.get_value() {
            desc_saved.set_value(d.clone());
            send(AssetEdit { description: Some(d), ..Default::default() }, false);
        }
    };
    let save_date = move || {
        let Some(local) = parse_local(&date_v.get_untracked()) else {
            failed.set(true);
            return;
        };
        let tz = tz_v.get_untracked().parse::<i32>().ok();
        editing_date.set(false);
        send(AssetEdit { taken: Some(TakenEdit { local, tz }), ..Default::default() }, true);
    };
    let save_place = move |clear: bool| {
        let p = if clear {
            PlaceEdit::default()
        } else {
            match (lat_v.get_untracked().trim().replace(',', ".").parse::<f64>(), lon_v.get_untracked().trim().replace(',', ".").parse::<f64>()) {
                (Ok(a), Ok(b)) => PlaceEdit { lat: Some(a), lon: Some(b) },
                _ => {
                    failed.set(true);
                    return;
                }
            }
        };
        editing_place.set(false);
        send(AssetEdit { place: Some(p), ..Default::default() }, true);
    };
    // the stars from the keyboard too (1 to 5; the same number again takes them away)
    let listener = window_event_listener(leptos::ev::keydown, move |ev| {
        if crate::typing(&ev) || ev.ctrl_key() || ev.meta_key() || ev.alt_key() {
            return;
        }
        if let Ok(n) = ev.key().parse::<u8>()
            && (1..=5).contains(&n)
        {
            ev.prevent_default();
            rate(n);
        }
    });
    on_cleanup(move || listener.remove());
    let offsets: Vec<i32> = (-48..=56).map(|q| q * 15).collect();
    let edited = i.edited;
    view! {
        <div class="ph-edit">
            <div class="ph-stars" role="group" aria-label=move || t("edit.rating")>
                {(1..=5u8).map(|n| view! {
                    <button
                        type="button"
                        class="ph-star"
                        class:lit={move || rating.get() >= n}
                        aria-pressed={move || (rating.get() >= n).to_string()}
                        title=move || format!("{} ({n})", tn("edit.stars", n as usize))
                        aria-label=move || tn("edit.stars", n as usize)
                        on:click=move |_| rate(n)
                    >{move || if rating.get() >= n { "★" } else { "☆" }}</button>
                }).collect_view()}
            </div>
            <textarea
                class="ph-input ph-desc"
                rows="2"
                maxlength="2000"
                placeholder=move || t("edit.description")
                aria-label=move || t("edit.description")
                prop:value=move || desc.get()
                on:input=move |ev| desc.set(event_target_value(&ev))
                on:blur=move |_| save_desc()
            ></textarea>
            <div class="ph-edit-row">
                <button type="button" class="ph-chip" on:click=move |_| editing_date.update(|v| *v = !*v)>{t("edit.date")}</button>
                <button type="button" class="ph-chip" on:click=move |_| editing_place.update(|v| *v = !*v)>{t("edit.place")}</button>
                {edited.then(|| view! {
                    <button type="button" class="ph-chip" title=move || t("edit.reset_hint") on:click=move |_| send(AssetEdit { reset: true, ..Default::default() }, true)>{t("edit.reset")}</button>
                })}
            </div>
            <Show when=move || editing_date.get()>
                <form class="ph-edit-form" on:submit=move |ev: leptos::ev::SubmitEvent| { ev.prevent_default(); save_date(); }>
                    <input class="ph-input" type="datetime-local" aria-label=move || t("info.date") prop:value=move || date_v.get() on:input=move |ev| date_v.set(event_target_value(&ev)) />
                    <select class="ph-input" aria-label=move || t("edit.zone") prop:value=move || tz_v.get() on:change=move |ev| tz_v.set(event_target_value(&ev))>
                        <option value="">{t("edit.no_zone")}</option>
                        {offsets.clone().into_iter().map(|z| view! { <option value=z.to_string()>{offset_label(z)}</option> }).collect_view()}
                    </select>
                    <button type="submit" class="ph-chip active">{t("edit.save")}</button>
                </form>
            </Show>
            <Show when=move || editing_place.get()>
                <form class="ph-edit-form" on:submit=move |ev: leptos::ev::SubmitEvent| { ev.prevent_default(); save_place(false); }>
                    <input class="ph-input" inputmode="decimal" placeholder=move || t("edit.lat") aria-label=move || t("edit.lat") prop:value=move || lat_v.get() on:input=move |ev| lat_v.set(event_target_value(&ev)) />
                    <input class="ph-input" inputmode="decimal" placeholder=move || t("edit.lon") aria-label=move || t("edit.lon") prop:value=move || lon_v.get() on:input=move |ev| lon_v.set(event_target_value(&ev)) />
                    <button type="submit" class="ph-chip active">{t("edit.save")}</button>
                    <button type="button" class="ph-chip" on:click=move |_| save_place(true)>{t("edit.no_place")}</button>
                </form>
            </Show>
            <label class="ph-check-row" title=move || t("edit.xmp_hint")>
                <input type="checkbox" prop:checked=move || xmp.get()
                    on:change=move |ev| {
                        let on = event_target_checked(&ev);
                        xmp.set(on);
                        if let Some(s) = store() {
                            let _ = s.set_item(XMP_KEY, if on { "1" } else { "0" });
                        }
                    } />
                <span>{t("edit.xmp")}</span>
            </label>
            {move || failed.get().then(|| view! { <p class="ph-error">{t("act.failed")}</p> })}
        </div>
    }
}

fn info_view(i: AssetInfo) -> impl IntoView {
    let row = |k: &'static str, v: String| (!v.is_empty()).then(|| view! { <dt>{t(k)}</dt><dd>{v}</dd> });
    let camera = [i.camera_make.clone(), i.camera_model.clone()].into_iter().flatten().collect::<Vec<_>>().join(" ");
    let dims = match (i.width, i.height) {
        (Some(w), Some(h)) => format!("{w} × {h} ({:.1} MP)", f64::from(w) * f64::from(h) / 1e6),
        _ => String::new(),
    };
    let coords = match (i.lat, i.lon) {
        (Some(a), Some(b)) => format!("{a:.5}, {b:.5}"),
        _ => String::new(),
    };
    let place = match &i.place {
        Some(p) => format!("{} ({coords})", crate::places::label(p)),
        None => coords,
    };
    // a public link names the file only
    let file = if i.library.is_empty() { i.path.clone() } else { format!("{} / {}", i.library, i.path) };
    let stack = i.stack.iter().map(|s| s.path.rsplit('/').next().unwrap_or(&s.path).to_string()).collect::<Vec<_>>().join(", ");
    view! {
        <dl class="ph-info-list">
            {row("info.date", i.taken.map(|t| when(t, i.tz, i.taken_src.as_deref())).unwrap_or_default())}
            {row("info.file", file)}
            {row("info.size", size(i.size))}
            {row("info.dimensions", dims)}
            {row("info.camera", camera)}
            {row("info.lens", i.lens.clone().unwrap_or_default())}
            {row("info.exposure", exposure(&i))}
            {row("info.place", place)}
            {row("info.stack", stack)}
        </dl>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_and_exposures() {
        assert_eq!(size(512), "512 B");
        assert_eq!(size(1_661_540), "1.7 MB");
        let i = AssetInfo { exposure: Some(0.008), fnum: Some(1.8), focal: Some(24.4), iso: Some(100), ..Default::default() };
        assert_eq!(exposure(&i), "1/125 s · f/1.8 · 24 mm · ISO 100");
        assert_eq!(exposure(&AssetInfo::default()), "");
        assert!(drawable(Some("image/jpeg")));
        assert!(!drawable(Some("image/heic")));
    }

    #[test]
    fn zoom_keeps_the_pointed_spot_and_the_edges() {
        let (fit, stage) = ((800.0, 600.0), (1000.0, 600.0));
        // 2× at the centre: nothing moves
        let z = Zoom::FIT.at(2.0, 0.0, 0.0, MAX_ZOOM, fit, stage);
        assert_eq!(z, Zoom { s: 2.0, x: 0.0, y: 0.0 });
        // 2× at 100 px right of the centre: the spot stays under the pointer
        let z = Zoom::FIT.at(2.0, 100.0, 50.0, MAX_ZOOM, fit, stage);
        assert_eq!(z, Zoom { s: 2.0, x: -100.0, y: -50.0 });
        // at the photo's right edge: no empty band (1600 wide in 1000: 300 px each side)
        let z = Zoom::FIT.at(2.0, 400.0, 0.0, MAX_ZOOM, fit, stage);
        assert_eq!(z.x, -300.0);
        // within 1..=max
        assert_eq!(Zoom::FIT.at(50.0, 0.0, 0.0, MAX_ZOOM, fit, stage).s, MAX_ZOOM);
        assert_eq!(z.at(0.2, 0.0, 0.0, MAX_ZOOM, fit, stage), Zoom::FIT);
        // an axis the photo does not fill stays centred
        let z = Zoom { s: 1.2, x: 50.0, y: 40.0 }.clamp(fit, stage);
        assert_eq!((z.x, z.y), (0.0, 40.0));
        // the wheel: down zooms out, up zooms in, a pinch counts more
        assert!(wheel_factor(100.0, false) < 1.0 && wheel_factor(-100.0, false) > 1.0);
        assert!(wheel_factor(-10.0, true) > wheel_factor(-10.0, false));
    }
}
