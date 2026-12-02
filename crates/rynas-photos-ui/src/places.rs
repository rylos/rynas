//! Places (M3, `GET places`): the towns of the user's photos, found offline from their
//! coordinates, as cards under their country (its name in the page's language); a card opens
//! the search of that place. The map comes later.

use leptos::prelude::*;
use rynas_api_types::photos::{PlaceEntry, PlaceList, PlaceName};

use crate::api::{self, Fail};
use crate::i18n::{country_name, t};

/// The search that shows a place's photos.
pub fn search_href(p: &PlaceName) -> String {
    let words = match &p.admin {
        Some(a) => format!("{} {a}", p.city),
        None => p.city.clone(),
    };
    format!("/photos/search?q={}", String::from(js_sys::encode_uri_component(&format!("place:\"{words}\""))))
}

/// "Rome, Lazio, Italy" in the page's language.
pub fn label(p: &PlaceName) -> String {
    let country = country_name(&p.cc, &p.country);
    match &p.admin {
        Some(a) if a != &p.city => format!("{}, {a}, {country}", p.city),
        _ => format!("{}, {country}", p.city),
    }
}

#[component]
pub fn PlacesView(nav: Callback<String>) -> impl IntoView {
    let data = LocalResource::new(|| api::get::<PlaceList>("/places"));
    view! {
        <div class="ph-folders">
            <div class="ph-page-head"><h2 class="ph-page-title">{t("nav.places")}</h2></div>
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
                                    <h3 class="ph-place-country">{country}<span class="ph-folder-count">" · "{n}" "{t("items")}</span></h3>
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
    let sub = e.place.admin.clone().filter(|a| a != &e.place.city).unwrap_or_default();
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
            <span class="ph-folder-name">{e.place.city.clone()}</span>
            <span class="ph-folder-count">{(!sub.is_empty()).then(|| format!("{sub} · "))}{e.items}" "{t("items")}</span>
        </a>
    }
}
