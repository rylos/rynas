//! The cloud drive sign-in dialog (B3, docs/backup/plan.md "The cloud sign-in"): rclone signs
//! in on the NAS, the user allows access in a new tab, and pastes back the address that tab
//! ends on (it shows an error page: nothing listens there on the user's own computer or phone).
//!
//! Steps as the server reports them (`GET …/cloud/signin/{id}`, polled while the dialog is
//! open): starting, open the sign-in page, working, a question rclone asks (a choice list),
//! done (the account) or failed. Cancel stops rclone (`DELETE`).

use leptos::prelude::*;
use leptos::task::spawn_local;
use rynas_api_types::backup::{CloudAccount, CloudAnswer, CloudProviderId, CloudQuestion, CloudRedirect, CloudSignIn, CloudSignInStart, CloudSignInStep, OwnClient};
use rynas_api_types::error_codes;

use crate::api;
use crate::form::{In, spinner, text_field};
use crate::i18n::{self, t, tf, tr};
use crate::icons::{self, Icon};
use crate::ui::{self, DlgKind, Tone, dialog};

pub(super) const CLOUD: &str = "/api/v1/backup/cloud";
/// How often the dialog reads the sign-in while it is open.
const POLL_MS: u32 = 2000;

fn signin_url(id: &str, rest: &str) -> String {
    format!("{CLOUD}/signin/{}{rest}", api::encode(id))
}

/// A finished sign-in: its id (the job's `secrets.cloud_session`) and the account.
#[derive(Clone, Debug, PartialEq)]
pub struct SignedIn {
    pub id: String,
    pub account: CloudAccount,
}

/// What the dialog shows.
#[derive(Clone, Debug, PartialEq)]
enum State {
    /// Asking the NAS to start (or start again).
    Starting,
    /// The sign-in as the server last reported it.
    At(CloudSignIn),
    /// It could not start (busy, rclone missing…), or it is gone (expired, cancelled).
    Stopped(String),
}

/// The paste button reads the clipboard only where the browser offers it (a secure page).
fn can_paste() -> bool {
    let w = window();
    let nav = w.navigator();
    w.is_secure_context() && js_sys::Reflect::get(&nav, &wasm_bindgen::JsValue::from_str("clipboard")).is_ok_and(|v| !v.is_undefined())
}

/// The sign-in dialog for `provider`; `done` gets the account once the user takes it.
pub fn signin_dialog(provider: CloudProviderId, own_client: Option<OwnClient>, limited_access: bool, done: Callback<SignedIn>, close: Callback<()>) -> AnyView {
    let state = RwSignal::new(State::Starting);
    // each start gets a number: the polling of an older one stops
    let round = RwSignal::new(0u32);
    let pasted = RwSignal::new(String::new());
    let url_err = RwSignal::new(None::<String>);
    let answer = RwSignal::new(String::new());
    let busy = RwSignal::new(false);
    let error = RwSignal::new(None::<String>);

    let poll = move |id: String, mine: u32| {
        spawn_local(async move {
            loop {
                api::sleep(POLL_MS).await;
                // closed, or started again
                if round.try_get_untracked() != Some(mine) {
                    return;
                }
                match api::get::<CloudSignIn>(&signin_url(&id, "")).await {
                    Ok(s) => {
                        let end = matches!(s.step, CloudSignInStep::Done { .. } | CloudSignInStep::Failed { .. });
                        if round.try_get_untracked() != Some(mine) {
                            return;
                        }
                        if state.with_untracked(|st| *st != State::At(s.clone())) {
                            state.set(State::At(s));
                        }
                        if end {
                            return;
                        }
                    }
                    Err(e) if e.code() == error_codes::CLOUD_SIGNIN_EXPIRED || e.status() == 404 => {
                        let _ = state.try_set(State::Stopped(e.text()));
                        return;
                    }
                    // a short outage of the NAS: read again
                    Err(_) => {}
                }
            }
        });
    };

    let own_client = StoredValue::new(own_client);
    let start = move || {
        let mine = round.get_untracked().wrapping_add(1);
        round.set(mine);
        state.set(State::Starting);
        pasted.set(String::new());
        url_err.set(None);
        error.set(None);
        let req = CloudSignInStart { provider, own_client: own_client.get_value(), limited_access };
        spawn_local(async move {
            let r = api::post::<_, CloudSignIn>(&format!("{CLOUD}/signin"), Some(&req)).await;
            if round.try_get_untracked() != Some(mine) {
                return;
            }
            match r {
                Ok(s) => {
                    let id = s.id.clone();
                    state.set(State::At(s));
                    poll(id, mine);
                }
                Err(e) => state.set(State::Stopped(e.text())),
            }
        });
    };
    start();

    let current_id = move || state.with_untracked(|s| if let State::At(s) = s { Some(s.id.clone()) } else { None });

    let send_redirect = move || {
        let Some(id) = current_id() else { return };
        let url = pasted.get_untracked().trim().to_string();
        if url.is_empty() {
            url_err.set(Some(t("bk.cs.paste_empty").to_string()));
            return;
        }
        busy.set(true);
        url_err.set(None);
        error.set(None);
        spawn_local(async move {
            let r = api::post::<_, CloudSignIn>(&signin_url(&id, "/redirect"), Some(&CloudRedirect { url })).await;
            let _ = busy.try_set(false);
            match r {
                Ok(s) => {
                    let _ = state.try_set(State::At(s));
                }
                Err(e) if e.code() == error_codes::CLOUD_REDIRECT_INVALID => {
                    let _ = url_err.try_set(Some(e.text()));
                }
                Err(e) if e.code() == error_codes::CLOUD_SIGNIN_EXPIRED => {
                    let _ = state.try_set(State::Stopped(e.text()));
                }
                Err(e) => {
                    let _ = error.try_set(Some(e.text()));
                }
            }
        });
    };

    let send_answer = move |name: String| {
        let Some(id) = current_id() else { return };
        let value = answer.get_untracked().trim().to_string();
        if value.is_empty() {
            error.set(Some(t("bk.cs.choose_one").to_string()));
            return;
        }
        busy.set(true);
        error.set(None);
        spawn_local(async move {
            let r = api::post::<_, CloudSignIn>(&signin_url(&id, "/answer"), Some(&CloudAnswer { name, value })).await;
            let _ = busy.try_set(false);
            match r {
                Ok(s) => {
                    let _ = answer.try_set(String::new());
                    let _ = state.try_set(State::At(s));
                }
                Err(e) => {
                    let _ = error.try_set(Some(e.text()));
                }
            }
        });
    };

    // Cancel and Esc: rclone is stopped on the NAS unless the sign-in is finished
    let unfinished = move || {
        state
            .try_with_untracked(|s| match s {
                State::At(s) if !matches!(s.step, CloudSignInStep::Done { .. } | CloudSignInStep::Failed { .. }) => Some(s.id.clone()),
                _ => None,
            })
            .flatten()
    };
    let stop_on_nas = |id: String| {
        spawn_local(async move {
            let _ = api::delete_empty(&signin_url(&id, "")).await;
        });
    };
    // the dialog gone another way (the page left, the editor closed under it): rclone is
    // stopped too, rather than kept waiting on the NAS for its 15 minutes
    let released = StoredValue::new(false);
    on_cleanup(move || {
        if released.try_get_value() == Some(false)
            && let Some(id) = unfinished()
        {
            stop_on_nas(id);
        }
    });
    let cancel = Callback::new(move |_| {
        let open = unfinished();
        released.set_value(true);
        round.update(|r| *r = r.wrapping_add(1));
        if let Some(id) = open {
            stop_on_nas(id);
        }
        close.run(());
    });

    let name = provider.display_name();
    let step = Memo::new(move |_| state.get());
    let body = move || match step.get() {
        State::Starting => working_view("bk.cs.starting"),
        State::Stopped(why) => stopped_view(why),
        State::At(s) => match s.step {
            CloudSignInStep::Starting => working_view("bk.cs.starting"),
            CloudSignInStep::Working => working_view("bk.cs.working"),
            CloudSignInStep::OpenLink { url } => open_link_view(name, url, s.expires_ms, pasted, url_err, Callback::new(move |_| send_redirect())),
            CloudSignInStep::Choose { question } => choose_view(question, answer),
            CloudSignInStep::Done { account } => done_view(name, &account),
            CloudSignInStep::Failed { code, message } => failed_view(&code, message),
        },
    };

    let action = move || {
        let (label, icon): (&'static str, &'static str) = match step.get() {
            State::Starting => return None,
            State::Stopped(_) => ("dev.again", icons::REFRESH_CW),
            State::At(s) => match s.step {
                CloudSignInStep::OpenLink { .. } => ("bk.cs.continue", icons::CHECK),
                CloudSignInStep::Choose { .. } => ("bk.cs.continue", icons::CHECK),
                CloudSignInStep::Done { .. } => ("bk.cs.use", icons::CHECK),
                CloudSignInStep::Failed { .. } => ("dev.again", icons::REFRESH_CW),
                CloudSignInStep::Starting | CloudSignInStep::Working => return None,
            },
        };
        Some(view! {
            <button type="button" class="btn primary" disabled=move || busy.get() on:click=move |_| {
                match step.get_untracked() {
                    State::At(CloudSignIn { step: CloudSignInStep::OpenLink { .. }, .. }) => send_redirect(),
                    State::At(CloudSignIn { step: CloudSignInStep::Choose { question }, .. }) => send_answer(question.name),
                    State::At(CloudSignIn { id, step: CloudSignInStep::Done { account }, .. }) => {
                        round.update(|r| *r = r.wrapping_add(1));
                        done.run(SignedIn { id, account });
                        close.run(());
                    }
                    _ => start(),
                }
            }>
                {spinner(busy)}<Icon icon=icon size=16 />{tr(label)}
            </button>
        })
    };
    let foot = view! {
        {crate::form::form_error(error)}
        <button type="button" class="btn ghost" on:click=move |_| cancel.run(())>{tr("cancel")}</button>
        {action}
    }
    .into_any();
    dialog(DlgKind::Normal, Signal::derive(move || tf("bk.cs.title", &[("name", name)])), cancel, body.into_any(), Some(foot))
}

fn working_view(key: &'static str) -> AnyView {
    view! {
        <div class="btn-row" aria-live="polite"><span class="btn-spinner" aria-hidden="true"></span><span>{tr(key)}</span></div>
    }
    .into_any()
}

fn stopped_view(why: String) -> AnyView {
    view! {
        <div aria-live="polite">{ui::note(Tone::Err, icons::CIRCLE_X, ui::text(why))}</div>
    }
    .into_any()
}

/// Open the provider's page in a new tab, then paste the address that tab ends on.
fn open_link_view(name: &'static str, url: String, expires_ms: u64, pasted: RwSignal<String>, url_err: RwSignal<Option<String>>, submit: Callback<()>) -> AnyView {
    let paste = move |_| {
        let Ok(p) = js_sys::Reflect::get(&window().navigator(), &wasm_bindgen::JsValue::from_str("clipboard")) else { return };
        let clip: web_sys::Clipboard = wasm_bindgen::JsCast::unchecked_into(p);
        let promise = clip.read_text();
        spawn_local(async move {
            if let Ok(v) = wasm_bindgen_futures::JsFuture::from(promise).await
                && let Some(s) = v.as_string()
            {
                let _ = pasted.try_set(s.trim().to_string());
                let _ = url_err.try_set(None);
            }
        });
    };
    let port = rynas_api_types::backup::RCLONE_REDIRECT_PORT.to_string();
    let example = format!("http://127.0.0.1:{port}/?code=…");
    view! {
        <form class="form" on:submit=move |ev| { ev.prevent_default(); submit.run(()); }>
            <ol class="steps-list">
                <li>
                    <span>{tf("bk.cs.step_open", &[("name", name)])}</span>
                    <div class="btn-row">
                        <a class="btn primary sm" href=url target="_blank" rel="noopener noreferrer">
                            <Icon icon=icons::EXTERNAL_LINK size=14 />{tr("bk.cs.open")}
                        </a>
                    </div>
                </li>
                <li>{tf("bk.cs.step_allow", &[("name", name)])}</li>
                <li>
                    <span>{tr("bk.cs.step_error")}</span>
                    <br />
                    <code class="mono small bk-wrap">{example}</code>
                </li>
                <li>{tr("bk.cs.step_copy")}</li>
            </ol>
            {text_field("bk.cs.paste_label", pasted.into(), Callback::new(move |v| { pasted.set(v); url_err.set(None); }), url_err.into(), In { mono: true, placeholder: "http://127.0.0.1:53682/?code=…", help: Some("bk.cs.paste_help"), maxlength: 4096, ..In::default() })}
            {can_paste().then(|| view! {
                <div class="btn-row">
                    <button type="button" class="btn ghost sm" on:click=paste><Icon icon=icons::FILE_INPUT size=14 />{tr("bk.cs.paste")}</button>
                </div>
            })}
            <p class="small muted">{tf("bk.cs.expires", &[("time", &i18n::time_hm(expires_ms as f64))])}</p>
            <button type="submit" hidden=true></button>
        </form>
    }
    .into_any()
}

/// A question rclone asks after the sign-in (OneDrive: which drive), as a choice list.
fn choose_view(q: CloudQuestion, answer: RwSignal<String>) -> AnyView {
    if answer.with_untracked(String::is_empty)
        && let Some(c) = q.choices.first()
    {
        answer.set(c.value.clone());
    }
    let free = q.free_text || q.choices.is_empty();
    view! {
        <p class="dialog-text">{tr("bk.cs.question")}</p>
        {(!q.help.is_empty()).then(|| view! { <p class="small muted bk-wrap" lang="en">{q.help.clone()}</p> })}
        {(!q.choices.is_empty()).then(|| view! {
            <fieldset class="fieldset">
                <legend class="sr-only">{tr("bk.cs.question")}</legend>
                {q.choices.iter().map(|c| {
                    let v = c.value.clone();
                    let v2 = v.clone();
                    let label = if c.label.is_empty() { c.value.clone() } else { c.label.clone() };
                    view! {
                        <label class="check">
                            <input type="radio" name="cs-choice" prop:checked=move || answer.with(|a| *a == v) on:change=move |_| answer.set(v2.clone()) />
                            <span class="bk-wrap">{label}</span>
                        </label>
                    }
                }).collect_view()}
            </fieldset>
        })}
        {free.then(|| text_field("bk.cs.answer", answer.into(), Callback::new(move |v| answer.set(v)), Signal::stored(None), In { mono: true, ..In::default() }))}
    }
    .into_any()
}

fn done_view(name: &'static str, a: &CloudAccount) -> AnyView {
    let space = a.space.and_then(|s| s.free_bytes.zip(s.total_bytes)).map(|(free, total)| tf("bk.sp.free_of", &[("free", &i18n::bytes(free)), ("total", &i18n::bytes(total))]));
    view! {
        <div aria-live="polite">{ui::note(Tone::Ok, icons::CIRCLE_CHECK, ui::text(tf("bk.cs.done", &[("name", name)])))}</div>
        <dl class="kvs">
            {ui::kv("bk.cs.account", view! { <span class="mono bk-wrap">{a.remote_name.clone()}</span> }.into_any())}
            {space.map(|s| ui::kv("bk.sp.free", ui::text(s)))}
        </dl>
        <p class="small muted">{tr("bk.cs.done_help")}</p>
    }
    .into_any()
}

fn failed_view(code: &str, message: String) -> AnyView {
    let text = i18n::try_t(&format!("err.{code}")).unwrap_or_else(|| t("bk.cs.failed")).to_string();
    view! {
        <div aria-live="polite">{ui::note(Tone::Err, icons::CIRCLE_X, ui::text(text))}</div>
        {(!message.is_empty()).then(|| ui::tech_detail(message))}
    }
    .into_any()
}
