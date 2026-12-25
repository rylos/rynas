//! Settings for other systems (V5, work package U), administrators only: the **MQTT / Home
//! Assistant** card (`GET`/`PUT mqtt`; the broker's password goes to rynasd's
//! `surveillance/mqtt/secret` and is never read back, only "set" or "not set") and the
//! **Webhooks** card (`webhooks`: the list, add → the address with its token shown once with a
//! copy button, delete).

use std::time::Duration;

use leptos::html::Dialog;
use leptos::prelude::*;
use rynas_api_types::surveillance::{CameraList, CameraSummary, EventKind, MqttSecretInput, MqttSecretState, MqttSettings, MqttState, MqttStatus, Webhook, WebhookCreated, WebhookInput, WebhookList};
use wasm_bindgen::{JsCast, JsValue};

use crate::alerts::RULE_KINDS;
use crate::api;
use crate::cameras::{err_note, kind_key, loading, poll};
use crate::i18n::{ago, num, t, tf, when};
use crate::timeline::kind_slug;

// --- MQTT -----------------------------------------------------------------------------------------

/// The MQTT settings as the form edits them (the port as typed).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct MqttForm {
    pub enabled: bool,
    pub host: String,
    pub port: String,
    pub tls: bool,
    pub username: String,
    pub base_topic: String,
    pub discovery: bool,
    pub discovery_prefix: String,
    pub snapshots: bool,
}

impl MqttForm {
    pub fn of(s: &MqttSettings) -> MqttForm {
        MqttForm {
            enabled: s.enabled,
            host: s.host.clone(),
            port: s.port.to_string(),
            tls: s.tls,
            username: s.username.clone(),
            base_topic: s.base_topic.clone(),
            discovery: s.discovery,
            discovery_prefix: s.discovery_prefix.clone(),
            snapshots: s.snapshots,
        }
    }

    /// The settings to send, or the key of what is wrong.
    pub fn settings(&self) -> Result<MqttSettings, &'static str> {
        let host = self.host.trim();
        if self.enabled && host.is_empty() {
            return Err("mq.err.host");
        }
        if host.contains(['/', ' ']) {
            return Err("mq.err.host");
        }
        let port = self.port.trim().parse::<u16>().ok().filter(|p| *p > 0).ok_or("mq.err.port")?;
        let topic = |s: &str| {
            let s = s.trim().trim_end_matches('/');
            (!s.is_empty() && !s.contains(['+', '#'])).then(|| s.to_string())
        };
        let base_topic = topic(&self.base_topic).ok_or("mq.err.topic")?;
        let discovery_prefix = match topic(&self.discovery_prefix) {
            Some(p) => p,
            None if !self.discovery => self.discovery_prefix.trim().to_string(),
            None => return Err("mq.err.topic"),
        };
        Ok(MqttSettings {
            enabled: self.enabled,
            host: host.to_string(),
            port,
            tls: self.tls,
            username: self.username.trim().to_string(),
            base_topic,
            discovery: self.discovery,
            discovery_prefix,
            snapshots: self.snapshots,
        })
    }
}

fn mqtt_state(s: MqttState) -> (&'static str, &'static str) {
    match s {
        MqttState::Off => ("mq.st.off", "sv-h-off"),
        MqttState::Connecting => ("mq.st.connecting", "sv-h-warn"),
        MqttState::Connected => ("mq.st.connected", "sv-h-ok"),
        MqttState::Error => ("mq.st.error", "sv-h-err"),
    }
}

/// What the card shows: changes only with the shape, so a status refresh keeps the form.
#[derive(Debug, Clone, PartialEq)]
enum Phase {
    Loading,
    Failed(api::Err),
    Ready,
}

#[component]
pub fn MqttCard() -> impl IntoView {
    let status: RwSignal<Option<Result<MqttStatus, api::Err>>> = RwSignal::new(None);
    let form = RwSignal::new(MqttForm::default());
    let load = move |fill: bool| {
        if fill {
            status.set(None);
        }
        leptos::task::spawn_local(async move {
            let r = api::sv_get::<MqttStatus>("/mqtt").await;
            if let Ok(s) = &r
                && fill
            {
                form.try_set(MqttForm::of(&s.settings));
            }
            // a refresh that fails keeps what is shown
            if fill || r.is_ok() {
                status.try_set(Some(r));
            }
        });
    };
    load(true);
    // the connection's state is in the plugin's RAM: followed while the card is shown
    poll(Duration::from_secs(10), move || {
        if status.with_untracked(|s| matches!(s, Some(Ok(_)))) {
            load(false)
        }
    });
    let phase = Memo::new(move |_| match status.get() {
        None => Phase::Loading,
        Some(Err(e)) => Phase::Failed(e),
        Some(Ok(_)) => Phase::Ready,
    });
    // the password: set or not, never its value
    let secret: RwSignal<Option<bool>> = RwSignal::new(None);
    leptos::task::spawn_local(async move {
        if let Ok(s) = api::send::<(), MqttSecretState>("GET", &format!("{}/mqtt/secret", api::RYNASD), None).await {
            secret.try_set(Some(s.set));
        }
    });
    let pw_set = Memo::new(move |_| secret.get().unwrap_or_else(|| status.with(|s| matches!(s, Some(Ok(s)) if s.password_set))));
    let pw = RwSignal::new(String::new());
    let pw_busy = RwSignal::new(false);
    let pw_err: RwSignal<Option<api::Err>> = RwSignal::new(None);
    let pw_done: RwSignal<Option<&'static str>> = RwSignal::new(None);
    let busy = RwSignal::new(false);
    let bad: RwSignal<Option<&'static str>> = RwSignal::new(None);
    let err: RwSignal<Option<api::Err>> = RwSignal::new(None);
    let saved = RwSignal::new(false);
    let save = move || {
        let s = match form.with_untracked(MqttForm::settings) {
            Ok(s) => s,
            Err(k) => {
                bad.set(Some(k));
                return;
            }
        };
        bad.set(None);
        err.set(None);
        saved.set(false);
        busy.set(true);
        leptos::task::spawn_local(async move {
            match api::send::<_, MqttStatus>("PUT", &format!("{}/mqtt", api::BASE), Some(&s)).await {
                Ok(st) => {
                    form.try_set(MqttForm::of(&st.settings));
                    status.try_set(Some(Ok(st)));
                    saved.try_set(true);
                }
                Err(e) => {
                    err.try_set(Some(e));
                }
            }
            busy.try_set(false);
        });
    };
    let set_pw = move || {
        let p = pw.get_untracked();
        if p.is_empty() {
            return;
        }
        pw_busy.set(true);
        pw_err.set(None);
        pw_done.set(None);
        leptos::task::spawn_local(async move {
            let input = MqttSecretInput { password: p };
            match api::send::<_, MqttSecretState>("PUT", &format!("{}/mqtt/secret", api::RYNASD), Some(&input)).await {
                Ok(s) => {
                    pw.try_set(String::new());
                    secret.try_set(Some(s.set));
                    pw_done.try_set(Some("mq.pw.saved"));
                }
                Err(e) => {
                    pw_err.try_set(Some(e));
                }
            }
            pw_busy.try_set(false);
        });
    };
    let remove_pw = move || {
        pw_busy.set(true);
        pw_err.set(None);
        pw_done.set(None);
        leptos::task::spawn_local(async move {
            match api::send_empty("DELETE", &format!("{}/mqtt/secret", api::RYNASD)).await {
                Ok(()) => {
                    secret.try_set(Some(false));
                    pw_done.try_set(Some("mq.pw.removed"));
                }
                Err(e) => {
                    pw_err.try_set(Some(e));
                }
            }
            pw_busy.try_set(false);
        });
    };
    let check = move |get: fn(&MqttForm) -> bool, set: fn(&mut MqttForm, bool), key: &'static str| {
        view! {
            <label class="sv-check">
                <input type="checkbox" prop:checked=move || form.with(get) on:change=move |e| form.update(|f| set(f, event_target_checked(&e)))/>
                <span>{t(key)}</span>
            </label>
        }
    };
    let text = move |id: &'static str, key: &'static str, get: fn(&MqttForm) -> String, set: fn(&mut MqttForm, String), disabled: Option<fn(&MqttForm) -> bool>| {
        view! {
            <div class="sv-field">
                <label for=id>{t(key)}</label>
                <input
                    id=id
                    type="text"
                    autocomplete="off"
                    spellcheck="false"
                    disabled=move || disabled.is_some_and(|d| form.with(d))
                    prop:value=move || form.with(get)
                    on:input=move |e| form.update(|f| set(f, event_target_value(&e)))
                />
            </div>
        }
    };
    view! {
        <section class="sv-card" aria-labelledby="sv-mq-h">
            <h2 class="sv-h3" id="sv-mq-h">{t("mq.title")}</h2>
            <p class="sv-help">{t("mq.lead")}</p>
            {move || match phase.get() {
                Phase::Loading => loading(),
                Phase::Failed(e) => err_note(&e, Some(Callback::new(move |_| load(true)))),
                Phase::Ready => view! {
                    <dl class="sv-kv sv-mq-status">
                        <dt>{t("mq.state")}</dt>
                        <dd>
                            {move || status.with(|s| match s {
                                Some(Ok(s)) => {
                                    let (k, c) = mqtt_state(s.state);
                                    Some(view! { <span class=format!("sv-health {c}")>{t(k)}</span> })
                                }
                                _ => None,
                            })}
                        </dd>
                        {move || status.with(|s| match s {
                            Some(Ok(s)) => s.since_ms.map(|m| view! { <dt>{t("mq.since")}</dt><dd>{format!("{} ({})", when(m), ago(m))}</dd> }),
                            _ => None,
                        })}
                        {move || status.with(|s| match s {
                            Some(Ok(s)) => s.error.clone().filter(|e| !e.is_empty()).map(|e| view! { <dt>{t("mq.error")}</dt><dd class="sv-detail">{e}</dd> }),
                            _ => None,
                        })}
                        <dt>{t("mq.published")}</dt>
                        <dd>{move || status.with(|s| match s { Some(Ok(s)) => num(s.published as f64), _ => String::new() })}</dd>
                    </dl>
                    <form
                        class="sv-mq-form"
                        on:submit=move |ev: leptos::ev::SubmitEvent| {
                            ev.prevent_default();
                            save();
                        }
                    >
                        {check(|f| f.enabled, |f, v| f.enabled = v, "mq.enabled")}
                        <div class="sv-fields">
                            {text("sv-mq-host", "mq.host", |f| f.host.clone(), |f, v| f.host = v, None)}
                            <div class="sv-field">
                                <label for="sv-mq-port">{t("mq.port")}</label>
                                <input
                                    id="sv-mq-port"
                                    type="number"
                                    min="1"
                                    max="65535"
                                    inputmode="numeric"
                                    prop:value=move || form.with(|f| f.port.clone())
                                    on:input=move |e| form.update(|f| f.port = event_target_value(&e))
                                />
                            </div>
                            {text("sv-mq-user", "mq.user", |f| f.username.clone(), |f, v| f.username = v, None)}
                            {text("sv-mq-base", "mq.base", |f| f.base_topic.clone(), |f, v| f.base_topic = v, None)}
                        </div>
                        {check(|f| f.tls, |f, v| f.tls = v, "mq.tls")}
                        {check(|f| f.discovery, |f, v| f.discovery = v, "mq.discovery")}
                        <div class="sv-fields">
                            {text("sv-mq-prefix", "mq.prefix", |f| f.discovery_prefix.clone(), |f, v| f.discovery_prefix = v, Some(|f: &MqttForm| !f.discovery))}
                        </div>
                        {check(|f| f.snapshots, |f, v| f.snapshots = v, "mq.snapshots")}
                        {move || bad.get().map(|k| view! { <p class="sv-form-error" role="alert">{t(k)}</p> })}
                        {move || err.get().map(|e| err_note(&e, None))}
                        {move || saved.get().then(|| view! { <p class="sv-ok-line" role="status">{t("saved")}</p> })}
                        <div class="sv-foot">
                            <button type="submit" class="sv-button sv-primary" disabled=move || busy.get()>
                                {move || if busy.get() { t("saving") } else { t("save") }}
                            </button>
                        </div>
                    </form>
                    <form
                        class="sv-mq-pw"
                        on:submit=move |ev: leptos::ev::SubmitEvent| {
                            ev.prevent_default();
                            set_pw();
                        }
                    >
                        <h3 class="sv-h3">{t("mq.pw")}</h3>
                        <p class="sv-mq-pw-state">
                            {move || if pw_set.get() { view! { <span class="sv-chip sv-chip-ok">{t("mq.pw.set")}</span> }.into_any() } else { view! { <span class="sv-chip">{t("mq.pw.unset")}</span> }.into_any() }}
                        </p>
                        <p class="sv-help">{t("mq.pw.help")}</p>
                        <div class="sv-mq-pw-row">
                            <label class="sv-sr" for="sv-mq-pw">{t("mq.pw.new")}</label>
                            <input
                                id="sv-mq-pw"
                                type="password"
                                autocomplete="new-password"
                                placeholder=move || if pw_set.get() { t("mq.pw.replace") } else { t("mq.pw.new") }
                                prop:value=move || pw.get()
                                on:input=move |e| pw.set(event_target_value(&e))
                            />
                            <button type="submit" class="sv-button sv-small sv-primary" disabled=move || pw_busy.get() || pw.with(String::is_empty)>
                                {t("mq.pw.save")}
                            </button>
                            <Show when=move || pw_set.get()>
                                <button type="button" class="sv-button sv-small sv-ghost sv-danger-text" disabled=move || pw_busy.get() on:click=move |_| remove_pw()>
                                    {t("remove")}
                                </button>
                            </Show>
                        </div>
                        {move || pw_done.get().map(|k| view! { <p class="sv-ok-line" role="status">{t(k)}</p> })}
                        {move || pw_err.get().map(|e| err_note(&e, None))}
                    </form>
                }
                .into_any(),
            }}
        </section>
    }
}

// --- webhooks -------------------------------------------------------------------------------------

/// The full address of a hook's path on this NAS (as the browser reaches it).
fn full_url(path: &str) -> String {
    let origin = web_sys::window().and_then(|w| w.location().origin().ok()).unwrap_or_default();
    format!("{origin}{path}")
}

/// Copies `text` to the clipboard; `false` when the browser refused.
pub async fn copy_text(text: &str) -> bool {
    let Some(w) = web_sys::window() else { return false };
    let Ok(clip) = js_sys::Reflect::get(&w.navigator(), &JsValue::from_str("clipboard")) else { return false };
    if clip.is_undefined() {
        return false;
    }
    let Some(f) = js_sys::Reflect::get(&clip, &JsValue::from_str("writeText")).ok().and_then(|f| f.dyn_into::<js_sys::Function>().ok()) else { return false };
    let Some(p) = f.call1(&clip, &JsValue::from_str(text)).ok().and_then(|p| p.dyn_into::<js_sys::Promise>().ok()) else { return false };
    wasm_bindgen_futures::JsFuture::from(p).await.is_ok()
}

/// The kind of a `<select>` value.
fn kind_of(slug: &str) -> EventKind {
    RULE_KINDS.into_iter().find(|k| kind_slug(*k) == slug).unwrap_or_default()
}

#[component]
pub fn WebhooksCard() -> impl IntoView {
    let hooks: RwSignal<Option<Result<Vec<Webhook>, api::Err>>> = RwSignal::new(None);
    let cams: RwSignal<Vec<CameraSummary>> = RwSignal::new(Vec::new());
    let load = move || {
        hooks.set(None);
        leptos::task::spawn_local(async move {
            if let Ok(l) = api::sv_get::<CameraList>("/cameras").await {
                cams.try_set(l.cameras);
            }
            let r = api::sv_get::<WebhookList>("/webhooks").await.map(|l| l.hooks);
            hooks.try_set(Some(r));
        });
    };
    load();
    let name = RwSignal::new(String::new());
    let camera = RwSignal::new(String::new());
    let kind = RwSignal::new(EventKind::Motion);
    let busy = RwSignal::new(false);
    let bad: RwSignal<Option<&'static str>> = RwSignal::new(None);
    let err: RwSignal<Option<api::Err>> = RwSignal::new(None);
    // the address with its token: in this signal only while its dialog is open
    let created: RwSignal<Option<String>> = RwSignal::new(None);
    let copied: RwSignal<Option<bool>> = RwSignal::new(None);
    let dlg: NodeRef<Dialog> = NodeRef::new();
    let confirm: RwSignal<Option<u64>> = RwSignal::new(None);
    let row_err: RwSignal<Option<(u64, api::Err)>> = RwSignal::new(None);
    let add = move || {
        let n = name.get_untracked().trim().to_string();
        if n.is_empty() || n.chars().count() > 80 {
            bad.set(Some("wh.err.name"));
            return;
        }
        let Ok(camera_id) = camera.get_untracked().parse::<u64>() else {
            bad.set(Some("wh.err.camera"));
            return;
        };
        bad.set(None);
        err.set(None);
        busy.set(true);
        let input = WebhookInput { name: n, camera_id, kind: kind.get_untracked() };
        leptos::task::spawn_local(async move {
            match api::send::<_, WebhookCreated>("POST", &format!("{}/webhooks", api::BASE), Some(&input)).await {
                Ok(c) => {
                    hooks.try_update(|v| {
                        if let Some(Ok(v)) = v {
                            v.push(c.hook.clone());
                        }
                    });
                    name.try_set(String::new());
                    copied.try_set(None);
                    created.try_set(Some(full_url(&c.path)));
                    if let Some(Some(d)) = dlg.try_get_untracked() {
                        let _ = d.show_modal();
                    }
                }
                Err(e) => {
                    err.try_set(Some(e));
                }
            }
            busy.try_set(false);
        });
    };
    let close = move || {
        created.set(None);
        if let Some(d) = dlg.get() {
            d.close();
        }
    };
    let copy = move || {
        let Some(url) = created.get_untracked() else { return };
        leptos::task::spawn_local(async move {
            let ok = copy_text(&url).await;
            copied.try_set(Some(ok));
        });
    };
    let remove = move |id: u64| {
        row_err.set(None);
        busy.set(true);
        leptos::task::spawn_local(async move {
            match api::send_empty("DELETE", &format!("{}/webhooks/{id}", api::BASE)).await {
                Ok(()) => {
                    hooks.try_update(|v| {
                        if let Some(Ok(v)) = v {
                            v.retain(|h| h.id != id);
                        }
                    });
                    confirm.try_set(None);
                }
                Err(e) => {
                    row_err.try_set(Some((id, e)));
                }
            }
            busy.try_set(false);
        });
    };
    let cam_name = move |id: u64| cams.with(|c| c.iter().find(|c| c.id == id).map(|c| c.name.clone()).unwrap_or_else(|| format!("#{id}")));
    view! {
        <section class="sv-card" aria-labelledby="sv-wh-h">
            <h2 class="sv-h3" id="sv-wh-h">{t("wh.title")}</h2>
            <p class="sv-help">{t("wh.lead")}</p>
            {move || match hooks.get() {
                None => loading(),
                Some(Err(e)) => err_note(&e, Some(Callback::new(move |_| load()))),
                Some(Ok(v)) if v.is_empty() => view! { <p class="sv-help">{t("wh.none")}</p> }.into_any(),
                Some(Ok(v)) => view! {
                    <ul class="sv-wh-list">
                        {v
                            .into_iter()
                            .map(|h| {
                                let id = h.id;
                                let used = match h.last_ms {
                                    Some(m) => tf("wh.used", &[("n", &h.uses.to_string()), ("when", &ago(m))]),
                                    None => t("wh.unused").to_string(),
                                };
                                view! {
                                    <li class="sv-wh">
                                        <div class="sv-wh-text">
                                            <span class="sv-wh-name">{h.name.clone()}</span>
                                            <span class="sv-wh-meta">{format!("{} · {}", cam_name(h.camera_id), t(kind_key(h.kind)))}</span>
                                            <span class="sv-wh-meta">{format!("{} · {}", tf("wh.created", &[("when", &when(h.created_ms))]), used)}</span>
                                        </div>
                                        <Show
                                            when=move || confirm.get() == Some(id)
                                            fallback=move || view! {
                                                <button type="button" class="sv-button sv-small sv-ghost sv-danger-text" on:click=move |_| confirm.set(Some(id))>{t("wh.delete")}</button>
                                            }
                                        >
                                            <span class="sv-alr-confirm" role="group">
                                                <span>{t("wh.delete_q")}</span>
                                                <button type="button" class="sv-button sv-small sv-danger" disabled=move || busy.get() on:click=move |_| remove(id)>{t("wh.delete")}</button>
                                                <button type="button" class="sv-button sv-small sv-ghost" on:click=move |_| confirm.set(None)>{t("cancel")}</button>
                                            </span>
                                        </Show>
                                        {move || row_err.get().filter(|(i, _)| *i == id).map(|(_, e)| err_note(&e, None))}
                                    </li>
                                }
                            })
                            .collect_view()}
                    </ul>
                }
                .into_any(),
            }}
            <form
                class="sv-wh-add"
                on:submit=move |ev: leptos::ev::SubmitEvent| {
                    ev.prevent_default();
                    add();
                }
            >
                <h3 class="sv-h3">{t("wh.add")}</h3>
                <div class="sv-fields">
                    <div class="sv-field">
                        <label for="sv-wh-name">{t("wh.name")}</label>
                        <input id="sv-wh-name" type="text" maxlength="80" autocomplete="off" prop:value=move || name.get() on:input=move |e| name.set(event_target_value(&e))/>
                    </div>
                    <div class="sv-field">
                        <label for="sv-wh-cam">{t("wh.camera")}</label>
                        <select id="sv-wh-cam" on:change=move |e| camera.set(event_target_value(&e))>
                            <option value="" selected=move || camera.with(String::is_empty)>{t("wh.pick_camera")}</option>
                            {move || {
                                cams.get()
                                    .into_iter()
                                    .map(|c| {
                                        let v = c.id.to_string();
                                        let v2 = v.clone();
                                        view! { <option value=v selected=move || camera.with(|x| *x == v2)>{c.name}</option> }
                                    })
                                    .collect_view()
                            }}
                        </select>
                    </div>
                    <div class="sv-field">
                        <label for="sv-wh-kind">{t("wh.kind")}</label>
                        <select id="sv-wh-kind" on:change=move |e| kind.set(kind_of(&event_target_value(&e)))>
                            {RULE_KINDS
                                .into_iter()
                                .map(|k| view! { <option value=kind_slug(k) selected=move || kind.get() == k>{t(kind_key(k))}</option> })
                                .collect_view()}
                        </select>
                    </div>
                </div>
                {move || bad.get().map(|k| view! { <p class="sv-form-error" role="alert">{t(k)}</p> })}
                {move || err.get().map(|e| err_note(&e, None))}
                <div class="sv-foot">
                    <button type="submit" class="sv-button sv-primary" disabled=move || busy.get()>{t("wh.add_do")}</button>
                </div>
            </form>
        </section>
        <dialog node_ref=dlg class="sv-dialog sv-wh-dialog" aria-labelledby="sv-wh-dlg-h" on:close=move |_| created.set(None)>
            <h3 class="sv-h3" id="sv-wh-dlg-h">{t("wh.created_title")}</h3>
            <p class="sv-warn-text" role="note">{t("wh.once")}</p>
            <label class="sv-sr" for="sv-wh-url">{t("wh.url")}</label>
            <textarea id="sv-wh-url" class="sv-wh-url sv-mono" readonly rows="3" prop:value=move || created.get().unwrap_or_default()></textarea>
            <p class="sv-help">{t("wh.howto")}</p>
            {move || copied.get().map(|ok| if ok {
                view! { <p class="sv-ok-line" role="status">{t("wh.copied")}</p> }.into_any()
            } else {
                view! { <p class="sv-form-error" role="alert">{t("wh.copy_failed")}</p> }.into_any()
            })}
            <div class="sv-foot">
                <button type="button" class="sv-button" on:click=move |_| copy()>{t("wh.copy")}</button>
                <button type="button" class="sv-button sv-primary" on:click=move |_| close()>{t("wh.done")}</button>
            </div>
        </dialog>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mqtt_form_checks() {
        let mut f = MqttForm::of(&MqttSettings::default());
        assert_eq!(f.settings().unwrap(), MqttSettings::default());
        f.enabled = true;
        assert_eq!(f.settings(), Err("mq.err.host"));
        f.host = " mqtt-box ".into();
        f.port = "0".into();
        assert_eq!(f.settings(), Err("mq.err.port"));
        f.port = "8883".into();
        f.base_topic = "a/#".into();
        assert_eq!(f.settings(), Err("mq.err.topic"));
        f.base_topic = "rynas/cams/".into();
        let s = f.settings().unwrap();
        assert_eq!((s.host.as_str(), s.port, s.base_topic.as_str()), ("mqtt-box", 8883, "rynas/cams"));
        f.discovery = false;
        f.discovery_prefix.clear();
        assert!(f.settings().is_ok());
        f.discovery = true;
        assert_eq!(f.settings(), Err("mq.err.topic"));
    }

    #[test]
    fn kinds_of_select_values() {
        for k in RULE_KINDS {
            assert_eq!(kind_of(kind_slug(k)), k);
        }
        assert_eq!(kind_of("nope"), EventKind::Motion);
    }
}
