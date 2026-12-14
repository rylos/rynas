//! Trusted browsers: the browsers that ticked "Remember this browser" at a sign-in with TOTP
//! and now sign in with the password alone. The list (the user's own on Security, a user's in
//! the user editor for administrators) with revoke one / revoke all, and the setting of how
//! long a browser is remembered (administrators, on Security).

use leptos::prelude::*;
use leptos::task::spawn_local;
use rynas_api_types::{TrustRevoked, TrustSettings, TrustedBrowser, TrustedBrowsers};

use crate::api;
use crate::i18n::{self, t, tf, tn, tr};
use crate::icons::{self, Icon};
use crate::toast::toast;
use crate::ui::{self, Confirm, EmptyState, Remote, Tone, confirm};

/// Settings offered (days; 0 = off); the one in force is added when it is not among them.
const DAY_CHOICES: [u32; 7] = [0, 1, 7, 14, 30, 60, 90];

fn browser_name(b: &TrustedBrowser) -> String {
    match (b.browser.is_empty(), b.os.is_empty()) {
        (true, true) => t("trust.unknown").to_string(),
        (false, true) => b.browser.clone(),
        (true, false) => b.os.clone(),
        (false, false) => format!("{} · {}", b.browser, b.os),
    }
}

fn browser_icon(b: &TrustedBrowser) -> &'static str {
    if matches!(b.os.as_str(), "Android" | "iOS") { icons::SMARTPHONE } else { icons::MONITOR }
}

/// The remembered browsers at `base` (`/api/v1/auth/trusted-browsers`, or a user's under
/// `/api/v1/users/{name}/trusted-browsers`): `own` words the texts for the signed-in user.
#[component]
pub fn TrustedBrowsersList(base: String, own: bool) -> impl IntoView {
    let list = Remote::<TrustedBrowsers>::new(base.clone());
    let revoke = RwSignal::new(None::<(Option<String>, String)>);
    let base = StoredValue::new(base);

    let table = move || {
        if let Some(v) = list.gate(2) {
            return v;
        }
        let data = list.data.get().unwrap_or_default();
        let off = (data.remember_days == 0)
            .then(|| ui::note(Tone::Info, icons::INFO, view! { <span>{tr("trust.off")}</span> }.into_any()));
        if data.browsers.is_empty() {
            return view! {
                {off}
                <EmptyState
                    icon=icons::SHIELD_CHECK
                    title=Signal::derive(|| t("trust.none").to_string())
                    text=Signal::derive(move || t(if own { "trust.none_text" } else { "trust.none_user_text" }).to_string())
                />
            }
            .into_any();
        }
        let heads = ["trust.col.browser", "trust.col.last", "dev.col.address", "trust.col.created", "trust.col.until", ""];
        let rows = data
            .browsers
            .iter()
            .map(|b| {
                let name = browser_name(b);
                let (id, n2) = (b.id.clone(), name.clone());
                let label = ui::verb_name("dev.revoke", &name);
                let cells = vec![
                    ui::cell(
                        "trust.col.browser",
                        "",
                        view! {
                            <div class="trust-who">
                                <span class="trust-name"><Icon icon=browser_icon(b) size=16 /><span>{name.clone()}</span></span>
                                {b.current.then(|| view! { <span class="chip">{tr("trust.this_one")}</span> })}
                            </div>
                        }
                        .into_any(),
                    ),
                    ui::text_cell("trust.col.last", "tnum", i18n::short_when(b.last_used_ms)),
                    ui::text_cell("dev.col.address", "tnum", b.last_ip.clone()),
                    ui::text_cell("trust.col.created", "tnum", i18n::date(b.created_ms)),
                    ui::text_cell("trust.col.until", "tnum", i18n::date(b.expires_ms)),
                    ui::actions(
                        view! {
                            <button class="icon-btn sm danger" title=tr("dev.revoke") aria-label=label
                                on:click=move |_| revoke.set(Some((Some(id.clone()), n2.clone())))>
                                <Icon icon=icons::TRASH_2 size=16 />
                            </button>
                        }
                        .into_any(),
                    ),
                ];
                ui::row(cells)
            })
            .collect::<Vec<_>>();
        view! {
            {off}
            {ui::table("trust-table", &heads, rows)}
            <div class="sec-actions">
                <button class="btn ghost danger-text" on:click=move |_| revoke.set(Some((None, String::new())))>
                    <Icon icon=icons::SHIELD_ALERT size=16 />{tr("trust.revoke_all")}
                </button>
            </div>
        }
        .into_any()
    };

    let dialog = move || {
        revoke.get().map(|(id, name)| {
            let busy = RwSignal::new(false);
            let error = RwSignal::new(None::<String>);
            let close = Callback::new(move |_| revoke.set(None));
            let (title, text) = match &id {
                Some(_) => (tf("trust.revoke_title", &[("name", &name)]), t("trust.revoke_text").to_string()),
                None => (
                    t("trust.revoke_all_title").to_string(),
                    t(if own { "trust.revoke_all_text" } else { "trust.revoke_all_user_text" }).to_string(),
                ),
            };
            confirm(Confirm {
                title,
                text,
                action: if id.is_some() { "dev.revoke" } else { "trust.revoke_all" },
                danger: true,
                extra: None,
                typed: Signal::stored(None),
                busy,
                error,
                on_confirm: Callback::new(move |_| {
                    busy.set(true);
                    let id = id.clone();
                    spawn_local(async move {
                        let base = base.get_value();
                        let r = match id {
                            Some(id) => api::delete::<TrustRevoked>(&format!("{base}/{}", api::encode(&id))).await,
                            None => api::post::<(), TrustRevoked>(&format!("{base}/revoke-all"), None).await,
                        };
                        busy.set(false);
                        match r {
                            Ok(_) => {
                                list.reload();
                                close.try_run(());
                            }
                            Err(e) => error.set(Some(e.text())),
                        }
                    });
                }),
                on_cancel: close,
            })
        })
    };

    view! {
        <div class="trust-list">{table}</div>
        {dialog}
    }
}

/// How long a sign-in may remember a browser (administrators): applied at once.
#[component]
pub fn TrustSettingsForm() -> impl IntoView {
    const URL: &str = "/api/v1/auth/trust-settings";
    let settings = Remote::<TrustSettings>::new(URL);
    let choice = RwSignal::new(None::<u32>);
    let busy = RwSignal::new(false);
    let current = move || settings.data.with(|s| s.map(|s| s.remember_days));
    let value = move || choice.get().or_else(current).unwrap_or(0);
    let label = |d: u32| if d == 0 { t("sec.off").to_string() } else { tn("trust.days", u64::from(d), &[]) };

    let save = move |_| {
        let days = value();
        busy.set(true);
        spawn_local(async move {
            let r = api::put::<_, TrustSettings>(URL, &TrustSettings { remember_days: days }).await;
            busy.set(false);
            match r {
                Ok(s) => {
                    settings.data.set(Some(s));
                    choice.set(None);
                    toast(Tone::Ok, t("trust.saved").to_string());
                }
                Err(e) => toast(Tone::Err, e.text()),
            }
        });
    };

    view! {
        <div class="trust-setting">
            <label class="field">
                <span class="field-label">{tr("trust.setting")}</span>
                <select class="input" prop:value=move || value().to_string() disabled=move || current().is_none()
                    on:change=move |ev| choice.set(event_target_value(&ev).parse().ok())>
                    {move || {
                        let mut opts = DAY_CHOICES.to_vec();
                        if let Some(c) = current().filter(|c| !opts.contains(c)) {
                            opts.push(c);
                            opts.sort_unstable();
                        }
                        opts.into_iter()
                            .map(|d| view! { <option value=d.to_string() selected=move || value() == d>{label(d)}</option> })
                            .collect_view()
                    }}
                </select>
                <span class="field-help">{tr("trust.setting_help")}</span>
            </label>
            <div class="sec-actions">
                <button class="btn primary" disabled=move || busy.get() || choice.get().is_none_or(|c| Some(c) == current()) on:click=save>
                    {crate::form::spinner(busy)}{tr("save")}
                </button>
            </div>
        </div>
    }
}
