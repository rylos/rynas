//! "On this day" (M8, `GET memories`): above the timeline, the earlier years with photos taken
//! on today's date (the browser's), each a card that opens that day's photos. Nothing shows on
//! a day without memories. The cards wrap: never a strip that scrolls sideways.

use leptos::prelude::*;
use rynas_api_types::photos::Memories;

use crate::api;
use crate::i18n::{items, t, tn};

/// Most years shown.
const MAX_YEARS: usize = 6;

#[component]
pub fn MemoriesStrip(nav: Callback<String>) -> impl IntoView {
    let now = js_sys::Date::new_0();
    let (year, day) = (now.get_full_year() as i32, format!("{:02}-{:02}", now.get_month() + 1, now.get_date()));
    let d2 = day.clone();
    let data = LocalResource::new(move || {
        let path = format!("/memories?day={d2}&year={year}");
        async move { api::get::<Memories>(&path).await }
    });
    move || {
        let years = data.get().and_then(Result::ok).map(|m| m.years).unwrap_or_default();
        (!years.is_empty()).then(|| {
            let day = day.clone();
            view! {
                <section class="ph-memories" aria-label=move || t("memories.title")>
                    <h2 class="ph-memories-title">{t("memories.title")}</h2>
                    <div class="ph-memory-row">
                        {years.into_iter().take(MAX_YEARS).map(|y| {
                            let ago = (year - y.year).max(1) as usize;
                            let to = format!("/photos/search?q={}", String::from(js_sys::encode_uri_component(&format!("date:{}-{day}", y.year))));
                            let h = to.clone();
                            let src = (!y.cover_v.is_empty()).then(|| api::thumb(y.cover, &y.cover_v));
                            view! {
                                <a class="ph-memory" href=h on:click=move |ev: leptos::ev::MouseEvent| {
                                    if !(ev.ctrl_key() || ev.meta_key() || ev.shift_key()) {
                                        ev.prevent_default();
                                        nav.run(to.clone());
                                    }
                                }>
                                    {src.map(|s| view! { <img src=s alt="" loading="lazy" decoding="async" draggable="false" /> })}
                                    <span class="ph-memory-text">
                                        <strong>{if ago == 1 { t("memories.one_year").to_string() } else { tn("memories.years", ago) }}</strong>
                                        <span>{y.year}" · "{items(y.count as usize)}</span>
                                    </span>
                                </a>
                            }
                        }).collect_view()}
                    </div>
                </section>
            }
        })
    }
}
