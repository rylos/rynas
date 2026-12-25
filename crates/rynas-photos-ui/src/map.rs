//! The map (M4) in Places: the user's photos with a location as clusters on an offline world
//! map, and below it the photos in view, newest first (a click opens the viewer). The map file
//! is rynasd's (`/api/v1/photos/map`): an administrator downloads it once; until then the page
//! says how. The renderer is MapLibre, loaded only here (`map/map.js`, served by the NAS).

use std::collections::HashMap;

use leptos::prelude::*;
use rynas_api_types::photos::{DataState, MapPoints};
use wasm_bindgen::JsCast;
use wasm_bindgen::prelude::*;

use crate::api;
use crate::data::DataGate;
use crate::i18n::{items, lang, t};
use crate::viewer::{Entry, Viewer};

/// rynasd's map API.
const STATE: &str = "/api/v1/photos/map";
/// Photos shown under the map.
const STRIP: usize = 60;

#[wasm_bindgen]
extern "C" {
    /// `import()` of a module next to the interface's entry (rynas-photos.js).
    #[wasm_bindgen(js_namespace = globalThis, js_name = rynasPhotosImport)]
    fn import_module(path: &str) -> js_sys::Promise;
}

fn call(obj: &JsValue, name: &str, args: &[JsValue]) -> Result<JsValue, JsValue> {
    let f: js_sys::Function = js_sys::Reflect::get(obj, &JsValue::from_str(name))?.dyn_into()?;
    f.apply(obj, &args.iter().collect::<js_sys::Array>())
}

#[component]
pub fn MapView() -> impl IntoView {
    view! {
        <DataGate path=STATE prefix="map" default_mb="45" ready=Callback::new(|(_, update): (DataState, AnyView)| {
            view! { <MapCanvas /><p class="ph-hint ph-credit">{t("map.credit")}" "{update}</p> }.into_any()
        }) />
    }
}

#[component]
fn MapCanvas() -> impl IntoView {
    let el = NodeRef::<leptos::html::Div>::new();
    let handle = StoredValue::new_local(None::<JsValue>);
    let callbacks = StoredValue::new_local(None::<(Closure<dyn FnMut(js_sys::Array, u32)>, Closure<dyn FnMut(f64)>)>);
    let versions = StoredValue::new(HashMap::<i64, String>::new());
    let in_view = RwSignal::new((Vec::<i64>::new(), 0u32));
    let none = RwSignal::new(false);
    let broken = RwSignal::new(false);
    let current = RwSignal::new(None::<i64>);
    let order = Signal::derive(move || {
        let (ids, _) = in_view.get();
        versions.with_value(|v| ids.iter().take(STRIP).map(|id| Entry { id: *id, v: v.get(id).cloned().unwrap_or_default(), video: false, favorite: false }).collect::<Vec<_>>())
    });
    Effect::new(move || {
        let Some(div) = el.get() else { return };
        if handle.with_value(Option::is_some) {
            return;
        }
        leptos::task::spawn_local(async move {
            let points = match api::get::<MapPoints>("/map/points").await {
                Ok(p) => p,
                Err(_) => {
                    broken.try_set(true);
                    return;
                }
            };
            none.try_set(points.ids.is_empty());
            versions.try_set_value(points.ids.iter().copied().zip(points.v.iter().cloned()).collect());
            let module = match wasm_bindgen_futures::JsFuture::from(import_module("./map/map.js")).await {
                Ok(m) => m,
                Err(e) => {
                    web_sys::console::error_2(&"rynas Photos: the map could not load".into(), &e);
                    broken.set(true);
                    return;
                }
            };
            let origin = web_sys::window().and_then(|w| w.location().origin().ok()).unwrap_or_default();
            let opts = js_sys::Object::new();
            let set = |k: &str, v: &str| {
                let _ = js_sys::Reflect::set(&opts, &k.into(), &v.into());
            };
            set("url", &format!("{origin}{}/map/world.pmtiles", api::BASE));
            set("lang", lang().split('-').next().unwrap_or("en"));
            set("attribution", "<a href=\"https://www.openstreetmap.org/copyright\" target=\"_blank\" rel=\"noopener\">© OpenStreetMap</a> · <a href=\"https://protomaps.com\" target=\"_blank\" rel=\"noopener\">Protomaps</a>");
            let on_move = Closure::<dyn FnMut(js_sys::Array, u32)>::new(move |ids: js_sys::Array, total: u32| {
                let ids: Vec<i64> = ids.iter().filter_map(|v| v.as_f64()).map(|v| v as i64).collect();
                in_view.set((ids, total));
            });
            let on_pick = Closure::<dyn FnMut(f64)>::new(move |id: f64| {
                let id = id as i64;
                // the photo first in the strip, so the viewer's neighbours are the others in view
                in_view.update(|(ids, _)| {
                    ids.retain(|x| *x != id);
                    ids.insert(0, id);
                });
                current.set(Some(id));
            });
            let created = call(&module, "create", &[div.clone().into(), opts.into(), on_move.as_ref().clone(), on_pick.as_ref().clone()]);
            let Ok(h) = created else {
                broken.set(true);
                return;
            };
            let ids = js_sys::Float64Array::from(points.ids.iter().map(|i| *i as f64).collect::<Vec<f64>>().as_slice());
            let lat = js_sys::Float64Array::from(points.lat.as_slice());
            let lon = js_sys::Float64Array::from(points.lon.as_slice());
            // the page was left while the map loaded: nothing would ever take it down
            if div.is_connected() && handle.try_with_value(|_| ()).is_some() {
                let _ = call(&h, "setPoints", &[ids.into(), lat.into(), lon.into()]);
                handle.set_value(Some(h));
                callbacks.set_value(Some((on_move, on_pick)));
            } else {
                let _ = call(&h, "destroy", &[]);
            }
        });
    });
    on_cleanup(move || {
        if let Some(h) = handle.try_update_value(Option::take).flatten() {
            let _ = call(&h, "destroy", &[]);
        }
        callbacks.try_update_value(Option::take);
    });
    let close = Callback::new(move |_: ()| {
        if let Some(h) = web_sys::window().and_then(|w| w.history().ok()) {
            let _ = h.replace_state_with_url(&JsValue::NULL, "", Some("/photos/places"));
        }
        current.set(None);
    });
    view! {
        <div class="ph-map-wrap">
            <div class="ph-map" node_ref=el role="region" aria-label=move || t("map.title")></div>
            {move || broken.get().then(|| view! { <p class="ph-note ph-error">{t("map.broken")}</p> })}
            {move || none.get().then(|| view! { <p class="ph-hint">{t("map.no_points")}</p> })}
        </div>
        {move || {
            let (ids, total) = in_view.get();
            (total > 0).then(|| {
                let strip: Vec<(i64, String)> = versions.with_value(|v| ids.iter().take(STRIP).map(|id| (*id, v.get(id).cloned().unwrap_or_default())).collect());
                view! {
                    <section class="ph-map-strip" aria-label=move || t("map.in_view")>
                        <h3 class="ph-place-country">{t("map.in_view")}<span class="ph-folder-count">" · "{items(total as usize)}</span></h3>
                        <div class="ph-map-thumbs">
                            {strip.into_iter().map(|(id, v)| {
                                let src = (!v.is_empty()).then(|| api::thumb(id, &v));
                                view! {
                                    <a class="ph-map-thumb" href=api::asset_href(id) on:click=move |ev: leptos::ev::MouseEvent| {
                                        if !(ev.ctrl_key() || ev.meta_key() || ev.shift_key()) {
                                            ev.prevent_default();
                                            current.set(Some(id));
                                        }
                                    }>
                                        {src.map(|s| view! { <img src=s alt="" loading="lazy" decoding="async" draggable="false" /> })}
                                    </a>
                                }
                            }).collect_view()}
                        </div>
                    </section>
                }
            })
        }}
        <Viewer current=current order=order on_close=close on_favorite=Callback::new(|_| ()) />
    }
}
