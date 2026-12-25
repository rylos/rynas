//! Search (M3, D-PH-SEARCH): a field with words and `filter:value` terms, chips that add the
//! common filters, the results as a timeline (`GET timeline?q=`) and "Save as smart album".
//! The address keeps the search (`/photos/search?q=…`), so Back and a bookmark find it again.

use leptos::prelude::*;
use rynas_api_types::photos::{Album, Space, View};
use wasm_bindgen::JsValue;

use crate::albums::NewAlbum;
use crate::i18n::t;
use crate::select::{Months, Selection};
use crate::timeline::{Timeline, asset_of_path};

/// The search of the page's address.
fn query_now() -> String {
    let search = web_sys::window().and_then(|w| w.location().search().ok()).unwrap_or_default();
    web_sys::UrlSearchParams::new_with_str(&search).ok().and_then(|p| p.get("q")).unwrap_or_default()
}

fn encode(s: &str) -> String {
    String::from(js_sys::encode_uri_component(s))
}

/// `term` added to `q` unless it is there already.
pub fn with_term(q: &str, term: &str) -> String {
    let q = q.trim();
    if q.split_whitespace().any(|w| w.eq_ignore_ascii_case(term)) {
        return q.to_string();
    }
    if q.is_empty() { term.to_string() } else { format!("{q} {term}") }
}

#[component]
pub fn SearchView(space: RwSignal<Space>, square: RwSignal<bool>, sel: Selection, months: StoredValue<Option<Months>>, nav: Callback<String>) -> impl IntoView {
    let q = RwSignal::new(query_now());
    let text = RwSignal::new(q.get_untracked());
    let bad = RwSignal::new(false);
    let saving = RwSignal::new(false);
    let listener = window_event_listener(leptos::ev::popstate, move |_| {
        let p = crate::pathname();
        if asset_of_path(&p).is_none() && p.starts_with("/photos/search") {
            let now = query_now();
            if q.get_untracked() != now {
                sel.clear();
                bad.set(false);
                text.set(now.clone());
                q.set(now);
            }
        }
    });
    on_cleanup(move || listener.remove());
    let run = move |v: String| {
        let v = v.trim().to_string();
        if v == q.get_untracked() {
            return;
        }
        let href = if v.is_empty() { "/photos/search".to_string() } else { format!("/photos/search?q={}", encode(&v)) };
        if let Some(h) = web_sys::window().and_then(|w| w.history().ok()) {
            let _ = h.push_state_with_url(&JsValue::NULL, "", Some(&href));
        }
        sel.clear();
        bad.set(false);
        text.set(v.clone());
        q.set(v);
    };
    let year = js_sys::Date::new_0().get_full_year();
    let chips: Vec<(&'static str, String)> = vec![
        ("search.photos", "type:photo".into()),
        ("search.videos", "type:video".into()),
        ("search.live", "type:live".into()),
        ("search.favorites", "favorite:yes".into()),
        ("search.this_year", format!("date:{year}")),
        ("search.last_year", format!("date:{}", year - 1)),
        ("search.duplicates", "duplicate:yes".into()),
    ];
    view! {
        <div class="ph-folders">
            <form class="ph-search" role="search" on:submit=move |ev: leptos::ev::SubmitEvent| {
                ev.prevent_default();
                run(text.get_untracked());
            }>
                <input
                    class="ph-input ph-search-input"
                    type="search"
                    maxlength="512"
                    placeholder=move || t("search.placeholder")
                    aria-label=move || t("nav.search")
                    prop:value=move || text.get()
                    on:input=move |ev| text.set(event_target_value(&ev))
                    autofocus=true
                />
                <button type="submit" class="ph-chip active">{t("nav.search")}</button>
            </form>
            <div class="ph-search-chips" role="group" aria-label=move || t("search.filters")>
                {chips.into_iter().map(|(k, term)| {
                    let term2 = term.clone();
                    view! {
                        <button
                            type="button"
                            class="ph-chip"
                            class:active=move || q.with(|v| v.split_whitespace().any(|w| w.eq_ignore_ascii_case(&term2)))
                            on:click=move |_| run(with_term(&q.get_untracked(), &term))
                        >{t(k)}</button>
                    }
                }).collect_view()}
                <span class="ph-sel-gap"></span>
                <Show when=move || !q.with(String::is_empty) && !bad.get()>
                    <button type="button" class="ph-chip" on:click=move |_| saving.set(true)>{t("search.save")}</button>
                </Show>
            </div>
            {move || {
                let v = q.get();
                if v.is_empty() {
                    view! { <p class="ph-hint ph-search-help">{t("search.help")}</p> }.into_any()
                } else if bad.get() {
                    view! { <p class="ph-note">{t("search.bad")}<br /><span class="ph-hint">{t("search.help")}</span></p> }.into_any()
                } else {
                    view! {
                        <Timeline
                            space square view=View::Timeline sel months
                            filter=format!("&q={}", encode(&v))
                            home=format!("/photos/search?q={}", encode(&v))
                            empty="search.none"
                            on_bad=Callback::new(move |_| bad.set(true))
                        />
                    }.into_any()
                }
            }}
            <Show when=move || saving.get()>
                <NewAlbum ids=Vec::new() query=q.get_untracked() on_close=Callback::new(move |_| saving.set(false)) on_done=Callback::new(move |a: Album| nav.run(crate::albums::href(a.id))) />
            </Show>
        </div>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terms_added_once() {
        assert_eq!(with_term("", "type:video"), "type:video");
        assert_eq!(with_term(" mare ", "type:video"), "mare type:video");
        assert_eq!(with_term("mare Type:Video", "type:video"), "mare Type:Video");
    }
}
