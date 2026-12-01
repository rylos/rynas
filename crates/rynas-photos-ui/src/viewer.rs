//! The full-screen viewer (`docs/photos/03-ui.md`, research: preview ±1 preloaded, zoom loads
//! the original, video played directly with byte ranges, keys ←/→ Esc i z d):
//!
//! - opened from a photo of the timeline at `/photos/asset/<id>` (the address can be shared or
//!   reloaded: alone, without neighbours, until the timeline around it is loaded);
//! - the thumbnail first (already in the browser's cache), the preview over it when it arrives;
//!   the next and the previous previews are fetched ahead;
//! - zoom (double click, `z`) shows the original when the browser can draw it (JPEG, PNG, WebP,
//!   GIF, AVIF), else the preview, and is moved by dragging;
//! - swipe or arrows for the neighbours, `Esc` or the close button to go back to the grid;
//! - the info panel (`i`): date with its zone, file, size, camera and exposure, place, stack.

use leptos::prelude::*;
use rynas_api_types::photos::AssetInfo;
use wasm_bindgen::JsCast;

use crate::api;
use crate::i18n::{lang, t};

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
) -> impl IntoView {
    let info_open = RwSignal::new(false);
    let zoom = RwSignal::new(false);
    let pan = RwSignal::new((0.0f64, 0.0f64));
    let preview_ready = RwSignal::new(false);
    let drag: StoredValue<Option<(f64, f64, f64, f64)>> = StoredValue::new(None);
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
    // a new photo: fresh view, neighbours fetched ahead
    Effect::new(move || {
        current.track();
        zoom.set(false);
        pan.set((0.0, 0.0));
        preview_ready.set(false);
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
                let _ = h.replace_state_with_url(&wasm_bindgen::JsValue::NULL, "", Some(&format!("/photos/asset/{}", e.id)));
            }
        }
    };
    let download = move || {
        if let Some(id) = current.get_untracked()
            && let Some(doc) = web_sys::window().and_then(|w| w.document())
            && let Ok(a) = doc.create_element("a")
        {
            let _ = a.set_attribute("href", &api::original(id, true));
            if let Some(a) = a.dyn_ref::<web_sys::HtmlElement>() {
                a.click();
            }
        }
    };
    let video = move || entry.get().is_some_and(|e| e.video) || details.get().is_some_and(|d| d.video);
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
    let listener = window_event_listener(leptos::ev::keydown, move |ev| {
        if current.get_untracked().is_none() || ev.ctrl_key() || ev.meta_key() || ev.alt_key() {
            return;
        }
        match ev.key().as_str() {
            "ArrowRight" => step(true),
            "ArrowLeft" => step(false),
            "Escape" => on_close.run(()),
            "i" => info_open.update(|o| *o = !*o),
            "z" => zoom.update(|z| *z = !*z),
            "d" => download(),
            "f" => toggle_favorite(),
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
        let v = if e.v.is_empty() { d.as_ref().map(|d| d.v.clone()).unwrap_or_default() } else { e.v.clone() };
        if zoom.get() && d.as_ref().is_some_and(|d| drawable(d.mime.as_deref())) {
            return Some(api::original(e.id, false));
        }
        (!v.is_empty()).then(|| api::preview(e.id, &v))
    };
    let thumb = move || {
        let e = entry.get()?;
        (!e.v.is_empty()).then(|| format!("url(\"{}\")", api::thumb(e.id, &e.v)))
    };

    view! {
        <Show when=move || current.get().is_some()>
            <div class="ph-viewer" class:info=move || info_open.get() role="dialog" aria-modal="true">
                <div
                    class="ph-stage"
                    class:zoomed=move || zoom.get()
                    on:dblclick=move |_| {
                        zoom.update(|z| *z = !*z);
                        pan.set((0.0, 0.0));
                    }
                    on:pointerdown=move |ev: leptos::ev::PointerEvent| {
                        let (px, py) = pan.get_untracked();
                        drag.set_value(Some((f64::from(ev.client_x()), f64::from(ev.client_y()), px, py)));
                    }
                    on:pointermove=move |ev: leptos::ev::PointerEvent| {
                        if let (true, Some((x0, y0, px, py))) = (zoom.get_untracked(), drag.get_value()) {
                            pan.set((px + f64::from(ev.client_x()) - x0, py + f64::from(ev.client_y()) - y0));
                        }
                    }
                    on:pointerup=move |ev: leptos::ev::PointerEvent| {
                        // a swipe: a mostly horizontal move of more than 60 px, when not zoomed
                        if let Some((x0, y0, _, _)) = drag.get_value()
                            && !zoom.get_untracked()
                        {
                            let (dx, dy) = (f64::from(ev.client_x()) - x0, f64::from(ev.client_y()) - y0);
                            if dx.abs() > 60.0 && dx.abs() > 2.0 * dy.abs() {
                                step(dx < 0.0);
                            }
                        }
                        drag.set_value(None);
                    }
                >
                    {move || if video() {
                        let id = current.get().unwrap_or_default();
                        view! { <video class="ph-media" src=api::original(id, false) controls autoplay playsinline poster=move || src().unwrap_or_default()></video> }.into_any()
                    } else {
                        view! {
                            <img
                                class="ph-media"
                                class:ready=move || preview_ready.get()
                                style:background-image=thumb
                                style:transform=move || if zoom.get() { let (x, y) = pan.get(); format!("translate({x}px,{y}px) scale(2.5)") } else { String::new() }
                                src=move || src().unwrap_or_default()
                                alt=""
                                draggable="false"
                                on:load=move |_| preview_ready.set(true)
                            />
                            <Show when=move || playing.get() && !zoom.get()>
                                <video
                                    class="ph-motion"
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
                    <button type="button" class="ph-icon-btn" on:click=move |_| download() title=move || t("download") aria-label=move || t("download")>"⤓"</button>
                    <button type="button" class="ph-icon-btn" class:active=move || info_open.get() on:click=move |_| info_open.update(|o| *o = !*o) title=move || t("info") aria-label=move || t("info")>"ⓘ"</button>
                </div>
                <Show when=move || neighbours.get().is_some_and(|(p, _)| p.is_some())>
                    <button type="button" class="ph-nav ph-prev" on:click=move |_| step(false) aria-label=move || t("prev")>"‹"</button>
                </Show>
                <Show when=move || neighbours.get().is_some_and(|(_, n)| n.is_some())>
                    <button type="button" class="ph-nav ph-next" on:click=move |_| step(true) aria-label=move || t("next")>"›"</button>
                </Show>
                <Show when=move || info_open.get()>
                    <aside class="ph-info">{move || details.get().map(info_view)}</aside>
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

fn info_view(i: AssetInfo) -> impl IntoView {
    let row = |k: &'static str, v: String| (!v.is_empty()).then(|| view! { <dt>{t(k)}</dt><dd>{v}</dd> });
    let camera = [i.camera_make.clone(), i.camera_model.clone()].into_iter().flatten().collect::<Vec<_>>().join(" ");
    let dims = match (i.width, i.height) {
        (Some(w), Some(h)) => format!("{w} × {h} ({:.1} MP)", f64::from(w) * f64::from(h) / 1e6),
        _ => String::new(),
    };
    let place = match (i.lat, i.lon) {
        (Some(a), Some(b)) => format!("{a:.5}, {b:.5}"),
        _ => String::new(),
    };
    let file = format!("{} / {}", i.library, i.path);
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
}
