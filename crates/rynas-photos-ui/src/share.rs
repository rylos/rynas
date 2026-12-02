//! A public link's page (M4, D-PH-LINK, `/s/<key>`): the album's name, its password when it
//! has one, then its photos as a timeline and the viewer, without signing in. No rail, no
//! selection, no marks or edits; the original's download only when the link allows it. The
//! API is the link's (`/api/v1/public/photos/<key>`, [`crate::api::set_base`]).

use leptos::prelude::*;
use rynas_api_types::photos::{PublicInfo, Space, Unlock, View};

use crate::api::{self, Fail};
use crate::i18n::{t, tn};
use crate::select::{Months, Selection};
use crate::timeline::Timeline;

/// What the link allows, for the viewer.
#[derive(Clone, Copy)]
pub struct ShareMode {
    pub allow_download: bool,
}

/// A link's key as the plugin makes them.
pub fn valid_key(key: &str) -> bool {
    key.len() == 22 && key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

#[component]
pub fn ShareRoot() -> impl IntoView {
    let info = LocalResource::new(|| api::get::<PublicInfo>("/info"));
    let space = RwSignal::new(Space::All);
    let square = RwSignal::new(false);
    let sel = Selection::new();
    let months: StoredValue<Option<Months>> = StoredValue::new(None);
    view! {
        <div class="ph-app ph-share">
            <div class="ph-main">
                {move || match info.get() {
                    None => view! { <div class="ph-loading" aria-busy="true"></div> }.into_any(),
                    Some(Err(Fail::Missing)) => view! { <p class="ph-note ph-share-note">{t("share.gone")}</p> }.into_any(),
                    Some(Err(_)) => view! {
                        <p class="ph-note ph-share-note">{t("error")}" "<button type="button" class="ph-chip" on:click=move |_| info.refetch()>{t("retry")}</button></p>
                    }.into_any(),
                    Some(Ok(i)) if i.locked => view! { <Password name=i.name.clone() on_open=Callback::new(move |_| info.refetch()) /> }.into_any(),
                    Some(Ok(i)) => {
                        provide_context(ShareMode { allow_download: i.allow_download });
                        let count = tn("album.items", i.items as usize);
                        view! {
                            <header class="ph-share-head">
                                <h1 class="ph-page-title">{i.name.clone()}</h1>
                                <span class="ph-page-meta">{count}</span>
                                <span class="ph-sel-gap"></span>
                                <div class="ph-spaces" role="group">
                                    <button type="button" class="ph-chip" class:active=move || square.get() aria-pressed=move || square.get().to_string() on:click=move |_| square.set(true)>{t("layout.square")}</button>
                                    <button type="button" class="ph-chip" class:active=move || !square.get() aria-pressed=move || (!square.get()).to_string() on:click=move |_| square.set(false)>{t("layout.shape")}</button>
                                </div>
                            </header>
                            <Timeline space square view=View::Timeline sel months home=crate::pathname() empty="album.empty" />
                        }.into_any()
                    }
                }}
            </div>
        </div>
    }
}

#[component]
fn Password(name: String, on_open: Callback<()>) -> impl IntoView {
    let pw = RwSignal::new(String::new());
    let state = RwSignal::new(None::<&'static str>);
    let busy = RwSignal::new(false);
    let submit = move |ev: leptos::ev::SubmitEvent| {
        ev.prevent_default();
        if busy.get_untracked() {
            return;
        }
        busy.set(true);
        let password = pw.get_untracked();
        leptos::task::spawn_local(async move {
            match api::post_anon("/unlock", &Unlock { password }).await {
                Ok(()) => on_open.run(()),
                Err(Fail::Status(429)) => state.set(Some("share.wait")),
                Err(Fail::Missing) => state.set(Some("share.gone")),
                Err(_) => state.set(Some("share.wrong")),
            }
            busy.set(false);
        });
    };
    view! {
        <form class="ph-share-lock" on:submit=submit>
            <h1 class="ph-page-title">{name}</h1>
            <p class="ph-hint">{t("share.locked")}</p>
            <input class="ph-input" type="password" autocomplete="current-password" aria-label=move || t("share.password") placeholder=move || t("share.password") prop:value=move || pw.get() on:input=move |ev| pw.set(event_target_value(&ev)) autofocus=true />
            {move || state.get().map(|k| view! { <p class="ph-error">{t(k)}</p> })}
            <button type="submit" class="ph-chip active" disabled=move || busy.get() || pw.with(String::is_empty)>{t("share.open")}</button>
        </form>
    }
}
