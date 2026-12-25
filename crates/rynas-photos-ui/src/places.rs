//! Places (M3, `GET places`): the towns of the user's photos, found offline from their
//! coordinates, as cards under their country (its name in the page's language); a card opens
//! the search of that place; or the map of the photos (crate::map), the page's first view.

use leptos::prelude::*;
use rynas_api_types::photos::{PlaceEntry, PlaceList, PlaceName};

use crate::api::{self, Fail};
use crate::i18n::{country_name, items, lang, t};

/// The town and region in the page's language: its own names where GeoNames has them
/// ("Roma", "Lombardia" in Italian), else the international ones.
pub fn names(p: &PlaceName) -> (String, Option<String>) {
    let lang = lang();
    let base = lang.split('-').next().unwrap_or(&lang);
    match p.local.iter().find(|l| l.lang == base) {
        Some(l) => (l.city.clone(), l.admin.clone()),
        None => (p.city.clone(), p.admin.clone()),
    }
}

/// The search that shows a place's photos (the translated names are searched too).
pub fn search_href(p: &PlaceName) -> String {
    let (city, admin) = names(p);
    let words = match admin {
        Some(a) if a != city => format!("{city} {a}"),
        _ => city,
    };
    format!("/photos/search?q={}", String::from(js_sys::encode_uri_component(&format!("place:\"{words}\""))))
}

/// "Roma, Lazio, Italia" in the page's language.
pub fn label(p: &PlaceName) -> String {
    let country = country_name(&p.cc, &p.country);
    let (city, admin) = names(p);
    match admin {
        Some(a) if a != city => format!("{city}, {a}, {country}"),
        _ => format!("{city}, {country}"),
    }
}

/// localStorage key of the map or list choice.
const MODE_KEY: &str = "rynas.photos.places";

#[component]
pub fn PlacesView(nav: Callback<String>) -> impl IntoView {
    let data = LocalResource::new(|| api::get::<PlaceList>("/places"));
    // the map or the list, remembered in this browser
    let store = || web_sys::window().and_then(|w| w.local_storage().ok().flatten());
    let as_map = RwSignal::new(store().and_then(|s| s.get_item(MODE_KEY).ok().flatten()).as_deref() != Some("list"));
    let set_mode = move |m: bool| {
        as_map.set(m);
        if let Some(s) = store() {
            let _ = s.set_item(MODE_KEY, if m { "map" } else { "list" });
        }
    };
    view! {
        <div class="ph-folders" class:ph-places-map=move || as_map.get()>
            <div class="ph-page-head">
                <h2 class="ph-page-title">{t("nav.places")}</h2>
                <div class="ph-spaces" role="group">
                    <button type="button" class="ph-chip" class:active=move || as_map.get() aria-pressed=move || as_map.get().to_string() on:click=move |_| set_mode(true)>{t("map.title")}</button>
                    <button type="button" class="ph-chip" class:active=move || !as_map.get() aria-pressed=move || (!as_map.get()).to_string() on:click=move |_| set_mode(false)>{t("places.list")}</button>
                </div>
            </div>
            {move || as_map.get().then(|| view! { <crate::map::MapView /> })}
            {move || (!as_map.get()).then(|| view! { <PlaceCards data=data nav=nav /> })}
        </div>
    }
}

/// The towns as cards under their countries.
#[component]
fn PlaceCards(data: LocalResource<Result<PlaceList, Fail>>, nav: Callback<String>) -> impl IntoView {
    view! {
        <div>
            {move || match data.get() {
                None => view! { <div class="ph-loading" aria-busy="true"></div> }.into_any(),
                Some(Err(Fail::Missing)) => view! { <p class="ph-note">{t("missing")}</p> }.into_any(),
                Some(Err(_)) => view! {
                    <p class="ph-note">{t("error")}" "<button type="button" class="ph-chip" on:click=move |_| data.refetch()>{t("retry")}</button></p>
                }.into_any(),
                Some(Ok(l)) if l.places.is_empty() => view! { <p class="ph-note">{t("places.none")}</p> }.into_any(),
                Some(Ok(l)) => {
                    // countries with the most photos first, their towns in the same order
                    let mut groups: Vec<(String, String, u32, Vec<PlaceEntry>)> = Vec::new();
                    for e in l.places {
                        match groups.iter_mut().find(|g| g.0 == e.place.cc) {
                            Some(g) => {
                                g.2 += e.items;
                                g.3.push(e);
                            }
                            None => groups.push((e.place.cc.clone(), country_name(&e.place.cc, &e.place.country), e.items, vec![e])),
                        }
                    }
                    groups.sort_by_key(|g| std::cmp::Reverse(g.2));
                    view! {
                        <div class="ph-places">
                            {groups.into_iter().map(|(_, country, n, entries)| view! {
                                <section class="ph-place-group">
                                    <h3 class="ph-place-country">{country}<span class="ph-folder-count">" · "{items(n as usize)}</span></h3>
                                    <div class="ph-cards">{entries.into_iter().map(|e| card(e, nav)).collect_view()}</div>
                                </section>
                            }).collect_view()}
                        </div>
                    }.into_any()
                }
            }}
            <p class="ph-hint ph-credit">{t("places.credit")}</p>
        </div>
    }
}

fn card(e: PlaceEntry, nav: Callback<String>) -> impl IntoView {
    let cover = e.cover.filter(|_| !e.cover_v.is_empty()).map(|id| api::thumb(id, &e.cover_v));
    let to = search_href(&e.place);
    let h = to.clone();
    let title = label(&e.place);
    let (city, admin) = names(&e.place);
    let sub = admin.filter(|a| a != &city).unwrap_or_default();
    view! {
        <a class="ph-folder" href=h title=title on:click=move |ev: leptos::ev::MouseEvent| {
            if !(ev.ctrl_key() || ev.meta_key() || ev.shift_key()) {
                ev.prevent_default();
                nav.run(to.clone());
            }
        }>
            <span class="ph-folder-cover">
                {match cover {
                    Some(src) => view! { <img src=src alt="" loading="lazy" decoding="async" draggable="false" /> }.into_any(),
                    None => view! { <span class="ph-folder-icon" aria-hidden="true"></span> }.into_any(),
                }}
            </span>
            <span class="ph-folder-name">{city}</span>
            <span class="ph-folder-count">{(!sub.is_empty()).then(|| format!("{sub} · "))}{items(e.items as usize)}</span>
        </a>
    }
}
