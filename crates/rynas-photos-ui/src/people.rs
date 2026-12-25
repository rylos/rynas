//! People (M5, `GET people`): the people found in the user's photos, most photos first, the
//! named ones before the others. A card opens their photos (the search `person:<id>`); its
//! name is the user's own (typed on the card); a person can be hidden, and several chosen ones
//! merged into one ("Same person"). The face models are downloaded by an administrator first
//! (crate::data); while the NAS is still looking at the photos the page says how far it is.

use std::collections::BTreeSet;

use leptos::prelude::*;
use rynas_api_types::photos::{DataState, People, PeopleMerge, PersonEntry, PersonPatch};

use crate::api::{self, Fail};
use crate::data::DataGate;
use crate::i18n::{items, t};

const STATE: &str = "/api/v1/photos/faces";

#[component]
pub fn PeopleView(nav: Callback<String>) -> impl IntoView {
    view! {
        <div class="ph-folders ph-people-page">
            <div class="ph-page-head"><h2 class="ph-page-title">{t("nav.people")}</h2></div>
            <DataGate path=STATE prefix="faces" default_mb="39" ready=Callback::new(move |(_, update): (DataState, AnyView)| {
                view! { <PeopleList nav=nav /><p class="ph-hint ph-credit">{t("faces.credit")}" "{update}</p> }.into_any()
            }) />
        </div>
    }
}

#[component]
fn PeopleList(nav: Callback<String>) -> impl IntoView {
    let show_hidden = RwSignal::new(false);
    let data = LocalResource::new(move || {
        let h = show_hidden.get();
        async move { api::get::<People>(if h { "/people?hidden=true" } else { "/people" }).await }
    });
    let chosen = RwSignal::new(BTreeSet::<i64>::new());
    let merging = RwSignal::new(false);
    // while pictures are still being looked at, the list is asked again now and then
    Effect::new(move || {
        if let Some(Ok(p)) = data.get()
            && p.scanned < p.total
        {
            leptos::task::spawn_local(async move {
                api::sleep_ms(15_000).await;
                // not under a name being typed: the new list would take it away
                while naming() {
                    api::sleep_ms(2000).await;
                }
                data.refetch();
            });
        }
    });
    let merge = move |people: Vec<PersonEntry>| {
        let ids = chosen.get_untracked();
        // into the one with the most photos (the list's order), keeping a name if any has one
        let into = people.iter().filter(|p| ids.contains(&p.id)).max_by_key(|p| (!p.name.is_empty(), p.items)).map(|p| p.id);
        let Some(into) = into else { return };
        let from: Vec<i64> = ids.iter().copied().filter(|i| *i != into).collect();
        leptos::task::spawn_local(async move {
            // refreshed whatever the answer: a person gone meanwhile leaves the list too
            let _ = api::post::<_, serde_json::Value>("/people/merge", &PeopleMerge { into, from }).await;
            chosen.set(BTreeSet::new());
            merging.set(false);
            data.refetch();
        });
    };
    move || match data.get() {
        None => view! { <div class="ph-loading" aria-busy="true"></div> }.into_any(),
        Some(Err(Fail::Missing)) => view! { <p class="ph-note">{t("missing")}</p> }.into_any(),
        Some(Err(_)) => view! {
            <p class="ph-note">{t("error")}" "<button type="button" class="ph-chip" on:click=move |_| data.refetch()>{t("retry")}</button></p>
        }
        .into_any(),
        Some(Ok(p)) => {
            let progress = (p.scanned < p.total).then(|| {
                let pct = (u64::from(p.scanned) * 100 / u64::from(p.total.max(1))) as u32;
                view! { <p class="ph-hint">{t("faces.scanning").replace("{done}", &p.scanned.to_string()).replace("{total}", &p.total.to_string()).replace("{pct}", &pct.to_string())}</p> }
            });
            let people = p.people.clone();
            let empty = people.is_empty();
            let for_merge = people.clone();
            view! {
                {progress}
                <div class="ph-spaces ph-people-tools" role="group">
                    <button type="button" class="ph-chip" class:active=move || merging.get() aria-pressed=move || merging.get().to_string()
                        on:click=move |_| { merging.update(|m| *m = !*m); chosen.set(BTreeSet::new()); }>{t("faces.choose")}</button>
                    {move || merging.get().then(|| {
                        let people = for_merge.clone();
                        view! {
                            <button type="button" class="ph-chip primary" disabled=move || chosen.with(|c| c.len() < 2) on:click=move |_| merge(people.clone())>
                                {t("faces.same")}
                            </button>
                        }
                    })}
                    <button type="button" class="ph-chip" class:active=move || show_hidden.get() aria-pressed=move || show_hidden.get().to_string()
                        on:click=move |_| show_hidden.update(|h| *h = !*h)>{t("faces.show_hidden")}</button>
                </div>
                {empty.then(|| view! { <p class="ph-note">{if p.scanned < p.total { t("faces.none_yet") } else { t("faces.none") }}</p> })}
                <div class="ph-people">
                    {people.into_iter().map(|person| card(person, nav, merging, chosen, data)).collect_view()}
                </div>
            }
            .into_any()
        }
    }
}

/// A name is being typed in the list.
fn naming() -> bool {
    web_sys::window().and_then(|w| w.document()).and_then(|d| d.active_element()).is_some_and(|e| e.class_list().contains("ph-person-name"))
}

fn card(p: PersonEntry, nav: Callback<String>, merging: RwSignal<bool>, chosen: RwSignal<BTreeSet<i64>>, data: LocalResource<Result<People, Fail>>) -> impl IntoView {
    let id = p.id;
    let to = format!("/photos/search?q={}", String::from(js_sys::encode_uri_component(&format!("person:{id}"))));
    let href = to.clone();
    let name = RwSignal::new(p.name.clone());
    let hidden = p.hidden;
    let save = move || {
        let n = name.get_untracked();
        leptos::task::spawn_local(async move {
            // not saved: the list again, with the name it really has
            if api::patch::<_, serde_json::Value>(&format!("/person/{id}"), &PersonPatch { name: Some(n), hidden: None }).await.is_err() {
                data.refetch();
            }
        });
    };
    let toggle_hidden = move |_| {
        leptos::task::spawn_local(async move {
            let _ = api::patch::<_, serde_json::Value>(&format!("/person/{id}"), &PersonPatch { name: None, hidden: Some(!hidden) }).await;
            data.refetch();
        });
    };
    let src = format!("{}/face/{}/thumb", api::base(), p.cover);
    view! {
        <div class="ph-person" class:ph-person-hidden=hidden class:chosen=move || chosen.with(|c| c.contains(&id))>
            <a class="ph-person-face" href=href aria-label=move || if name.get().is_empty() { t("faces.unnamed").to_string() } else { name.get() }
                on:click=move |ev: leptos::ev::MouseEvent| {
                    if merging.get_untracked() {
                        ev.prevent_default();
                        chosen.update(|c| if !c.remove(&id) { c.insert(id); });
                    } else if !(ev.ctrl_key() || ev.meta_key() || ev.shift_key()) {
                        ev.prevent_default();
                        nav.run(to.clone());
                    }
                }>
                <img src=src alt="" loading="lazy" decoding="async" draggable="false" />
            </a>
            <input class="ph-person-name" type="text" maxlength="100" placeholder=move || t("faces.add_name") aria-label=move || t("faces.name")
                prop:value=move || name.get()
                on:input=move |ev| name.set(event_target_value(&ev))
                on:change=move |_| save()
                on:keydown=move |ev: leptos::ev::KeyboardEvent| if ev.key() == "Enter" { save(); } />
            <span class="ph-person-count">{items(p.items as usize)}</span>
            <button type="button" class="ph-link" on:click=toggle_hidden>{if hidden { t("faces.unhide") } else { t("faces.hide") }}</button>
        </div>
    }
}
