//! Data the Photos plugin downloads when an administrator asks (rynasd's `/api/v1/photos/<set>`:
//! the map, the face models). Until it is there the page says what it is and, to an
//! administrator, offers the download (a task, followed until it ends); once there, `ready`
//! draws the page with the state (an administrator also sees an update when one is published).

use leptos::prelude::*;
use rynas_api_types::TaskStarted;
use rynas_api_types::photos::DataState;

use crate::api;
use crate::i18n::t;

fn mb(bytes: u64) -> String {
    format!("{}", bytes.div_ceil(1 << 20))
}

/// The texts of a set: `<prefix>.absent`, `.download_hint` (`{mb}`), `.download`, `.downloading`,
/// `.failed`, `.ask_admin`, `.update` (`{v}`, `{mb}`).
fn tx(prefix: &str, k: &str) -> &'static str {
    t(&format!("{prefix}.{k}"))
}

#[component]
pub fn DataGate(
    /// `/api/v1/photos/map`, `/api/v1/photos/faces`.
    path: &'static str,
    /// The texts' prefix (`map`, `faces`).
    prefix: &'static str,
    /// The size shown before the published one is known.
    default_mb: &'static str,
    /// The page once the data is there.
    ready: Callback<(DataState, AnyView), AnyView>,
) -> impl IntoView {
    let state = LocalResource::new(move || api::get_api::<DataState>(path));
    let busy = RwSignal::new(false);
    let failed = RwSignal::new(false);
    let download = move |_| {
        busy.set(true);
        failed.set(false);
        leptos::task::spawn_local(async move {
            if api::post_api::<_, TaskStarted>(path, &serde_json::json!({})).await.is_err() {
                busy.set(false);
                failed.set(true);
                return;
            }
            loop {
                api::sleep_ms(2000).await;
                match api::get_api::<DataState>(path).await {
                    Ok(s) if s.task.is_none() => {
                        failed.set(s.installed.is_none());
                        break;
                    }
                    Ok(_) => {}
                    Err(_) => {
                        failed.set(true);
                        break;
                    }
                }
            }
            busy.set(false);
            state.refetch();
        });
    };
    move || match state.get() {
        None => view! { <div class="ph-loading" aria-busy="true"></div> }.into_any(),
        Some(Err(_)) => view! {
            <p class="ph-note">{t("error")}" "<button type="button" class="ph-chip" on:click=move |_| state.refetch()>{t("retry")}</button></p>
        }
        .into_any(),
        Some(Ok(s)) if s.installed.is_none() => {
            let working = s.task.is_some();
            if working && !busy.get_untracked() {
                // a download someone started: follow it
                leptos::task::spawn_local(async move {
                    api::sleep_ms(3000).await;
                    state.refetch();
                });
            }
            let size = s.available.as_ref().map(|a| mb(a.size)).unwrap_or_else(|| default_mb.into());
            view! {
                <div class="ph-data-setup">
                    <p>{tx(prefix, "absent")}</p>
                    {if s.manage {
                        view! {
                            <p class="ph-hint">{tx(prefix, "download_hint").replace("{mb}", &size)}</p>
                            <p>
                                <button type="button" class="ph-btn primary" disabled=move || busy.get() || working on:click=download>
                                    {move || if busy.get() || working { tx(prefix, "downloading") } else { tx(prefix, "download") }}
                                </button>
                            </p>
                            {move || failed.get().then(|| view! { <p class="ph-note ph-error">{tx(prefix, "failed")}</p> })}
                        }
                        .into_any()
                    } else {
                        view! { <p class="ph-hint">{tx(prefix, "ask_admin")}</p> }.into_any()
                    }}
                </div>
            }
            .into_any()
        }
        Some(Ok(s)) => {
            let update = s
                .available
                .clone()
                .filter(|a| s.manage && s.installed.as_ref().is_some_and(|i| a.version > i.version))
                .map(|a| {
                    let label = tx(prefix, "update").replace("{v}", &a.version).replace("{mb}", &mb(a.size));
                    view! {
                        <button type="button" class="ph-chip" disabled=move || busy.get() on:click=download>
                            {move || if busy.get() { tx(prefix, "downloading").to_string() } else { label.clone() }}
                        </button>
                    }
                    .into_any()
                })
                .unwrap_or_else(|| ().into_any());
            ready.run((s, update))
        }
    }
}
