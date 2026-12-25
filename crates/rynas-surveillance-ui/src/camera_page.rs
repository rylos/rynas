//! A camera's page (`/surveillance/cameras/<id>`): the health indicator (connected, events
//! arriving, last event, quiet too long, events lost since, the last error, the streams), the
//! setup findings with what they mean, the walk test showing the raw events as they arrive, the
//! camera's own values over the global settings (D-SV-FLEX: each shown as "Default (value)"
//! until set), its credentials (rynasd's sealed store: set or not and the user name, never the
//! password), its permissions and its removal for administrators. Also the Settings section
//! (`/surveillance/settings`): the global defaults, edited with the same fields.

use std::time::Duration;

use leptos::prelude::*;
use rynas_api_types::PrincipalKind;
use rynas_api_types::surveillance::{
    Camera, CameraDriver, CameraHealth, CameraInput, CameraList, CameraRestart, CameraRights, CameraSecretInput, CameraSecretState, CameraState, EventSourceChoice,
    FindingKind, FindingLevel, PermissionEntry, Permissions, RestartOutcome, SetupChecks, SetupFinding, Settings, SettingsOverride, StreamRole, WalkTest,
    WalkTestStart,
};
use serde_json::{Map, Value};

use crate::api;
use crate::cameras::{
    LIST, SETTLE_MS, cam_err_key, choice_key, driver_key, err_note, events_line, health_view, kind_key, link, loading, poll, settling, state_key, tech_details,
};
use crate::i18n::{ago, bitrate, clock, dur, hm, num, secs_until, t, tf, unit, when};

pub fn control_key(d: CameraDriver) -> &'static str {
    match d {
        CameraDriver::Onvif => "ctl.onvif",
        CameraDriver::Isapi => "ctl.isapi",
        CameraDriver::Foscam => "ctl.foscam",
        CameraDriver::None => "ctl.none",
    }
}

fn role_key(r: StreamRole) -> &'static str {
    match r {
        StreamRole::Main => "role.main",
        StreamRole::Sub => "role.sub",
    }
}

// --- setup findings -----------------------------------------------------------------------------

fn finding_keys(k: FindingKind) -> (&'static str, &'static str) {
    match k {
        FindingKind::MotionOff => ("find.motion_off", "find.motion_off.text"),
        FindingKind::EmptySchedule => ("find.empty_schedule", "find.empty_schedule.text"),
        FindingKind::NotifyCenterOff => ("find.notify_center_off", "find.notify_center_off.text"),
        FindingKind::LongGop => ("find.long_gop", "find.long_gop.text"),
        FindingKind::ClockOffset => ("find.clock_offset", "find.clock_offset.text"),
        FindingKind::NoEventSource => ("find.no_event_source", "find.no_event_source.text"),
        FindingKind::NoSubStream => ("find.no_sub_stream", "find.no_sub_stream.text"),
    }
}

/// "30 min ahead" / "30 min behind": the camera clock against the NAS (`ms` = camera − NAS).
fn clock_offset_text(ms: i64) -> String {
    tf(if ms >= 0 { "cam.clock.ahead" } else { "cam.clock.behind" }, &[("v", &dur(ms.unsigned_abs() as f64 / 1000.0))])
}

fn secs_text(ms: Option<i64>) -> String {
    ms.map(|v| dur(v as f64 / 1000.0)).unwrap_or_default()
}

/// The setup findings with their explanations; `empty_line`: say so when there is none.
pub fn findings_view(f: &[SetupFinding], empty_line: bool) -> AnyView {
    if f.is_empty() {
        return if empty_line { view! { <p class="sv-note">{t("find.none")}</p> }.into_any() } else { ().into_any() };
    }
    view! {
        <ul class="sv-findings">
            {f.iter().map(|x| {
                let (title, text) = finding_keys(x.kind);
                let (class, mark, level) = match x.level {
                    FindingLevel::Info => ("sv-finding sv-f-info", "ℹ", "find.level.info"),
                    FindingLevel::Warning => ("sv-finding sv-f-warn", "▲", "find.level.warning"),
                    FindingLevel::Error => ("sv-finding sv-f-err", "✕", "find.level.error"),
                };
                let stream = t(role_key(x.stream.unwrap_or(StreamRole::Main)));
                let body = tf(text, &[("value", &secs_text(x.value_ms)), ("limit", &secs_text(x.limit_ms)), ("stream", stream)]);
                view! {
                    <li class=class>
                        <p class="sv-finding-title"><span aria-hidden="true">{mark}" "</span><span class="sv-sr">{t(level)}": "</span>{t(title)}</p>
                        <p class="sv-finding-text">{body}</p>
                    </li>
                }
            }).collect_view()}
        </ul>
    }
    .into_any()
}

// --- settings fields (global and per camera) ----------------------------------------------------

#[derive(Clone, Copy)]
enum Kind {
    /// JSON string or bool values and their text keys.
    Choice(&'static [(&'static str, &'static str)]),
    /// A whole number in `unit` (an `Intl` unit), at most `max`; `zero`: the text of 0.
    Number { unit: &'static str, max: u32, zero: Option<&'static str> },
    /// Bytes, typed in GB; 0: no quota.
    Gigabytes,
    /// A recordings folder's id; 0: the first folder ([`folder_list`]).
    Folder,
}

const LIMIT_ACTIONS: &[(&str, &str)] = &[("delete", "set.limit.delete"), ("stop", "set.limit.stop")];

thread_local! {
    static FOLDERS: std::cell::OnceCell<RwSignal<Vec<(u64, String)>>> = const { std::cell::OnceCell::new() };
}

/// The recordings folders (id, volume), read from the plugin once per page load.
fn folder_list() -> RwSignal<Vec<(u64, String)>> {
    FOLDERS.with(|c| {
        *c.get_or_init(|| {
            // owned by a root of its own, kept for the page's life: the page that first asked
            // for it may go, the list stays
            let owner = Owner::new_root(None);
            let s = owner.with(|| RwSignal::new(Vec::new()));
            std::mem::forget(owner);
            leptos::task::spawn_local(async move {
                if let Ok(st) = crate::api::sv_get::<rynas_api_types::surveillance::StorageStatus>("/storage").await {
                    s.try_set(st.folders.iter().map(|f| (f.id, f.volume.clone())).collect());
                }
            });
            s
        })
    })
}

/// A folder's name in the forms: its volume (0: the first folder).
fn folder_text(id: u64, list: &[(u64, String)]) -> String {
    if id == 0 {
        return match list.first() {
            Some((_, v)) => tf("set.folder.first_v", &[("volume", v)]),
            None => t("set.folder.first").to_string(),
        };
    }
    list.iter().find(|(x, _)| *x == id).map(|(_, v)| v.clone()).unwrap_or_else(|| tf("set.folder.gone", &[("id", &id.to_string())]))
}

#[derive(Clone, Copy)]
struct Field {
    /// The JSON name in `Settings` / `SettingsOverride`.
    name: &'static str,
    label: &'static str,
    help: Option<&'static str>,
    kind: Kind,
    /// In the fold of rarely changed values.
    advanced: bool,
}

const RECORD_MODES: &[(&str, &str)] = &[("events", "set.mode.events"), ("continuous", "set.mode.continuous"), ("off", "set.mode.off")];
const STREAMS: &[(&str, &str)] = &[("main", "role.main"), ("sub", "role.sub")];
const ON_OFF: &[(&str, &str)] = &[("false", "off"), ("true", "on")];
const SOURCES: &[(&str, &str)] = &[
    ("auto", "src.auto"),
    ("vendor_stream", "src.vendor_stream"),
    ("onvif_pullpoint", "src.onvif_pullpoint"),
    ("polling", "src.polling"),
    ("none", "src.none"),
];

/// Every setting, in the order the forms show them (`event_source` of a camera is its own
/// field, `Camera::events`, so it is left out of the overrides).
const FIELDS: &[Field] = &[
    Field { name: "record_mode", label: "set.record_mode", help: Some("set.record_mode.help"), kind: Kind::Choice(RECORD_MODES), advanced: false },
    Field { name: "record_stream", label: "set.record_stream", help: None, kind: Kind::Choice(STREAMS), advanced: false },
    Field { name: "pre_s", label: "set.pre_s", help: Some("set.pre_s.help"), kind: Kind::Number { unit: "second", max: rynas_api_types::surveillance::MAX_PRE_S, zero: None }, advanced: false },
    Field { name: "post_s", label: "set.post_s", help: Some("set.post_s.help"), kind: Kind::Number { unit: "second", max: 600, zero: None }, advanced: false },
    Field { name: "keep_days", label: "set.keep_days", help: Some("set.keep_days.help"), kind: Kind::Number { unit: "day", max: 3650, zero: Some("set.no_limit") }, advanced: false },
    Field { name: "quota_bytes", label: "set.quota", help: Some("set.quota.help"), kind: Kind::Gigabytes, advanced: false },
    Field { name: "limit_action", label: "set.limit_action", help: Some("set.limit_action.help"), kind: Kind::Choice(LIMIT_ACTIONS), advanced: false },
    Field { name: "folder_id", label: "set.folder", help: Some("set.folder.help"), kind: Kind::Folder, advanced: false },
    Field { name: "audio", label: "set.audio", help: Some("set.audio.help"), kind: Kind::Choice(ON_OFF), advanced: false },
    Field { name: "event_source", label: "set.event_source", help: Some("set.event_source.help"), kind: Kind::Choice(SOURCES), advanced: false },
    Field { name: "quiet_warn_h", label: "set.quiet_warn_h", help: Some("set.quiet_warn_h.help"), kind: Kind::Number { unit: "hour", max: 8760, zero: Some("set.learned") }, advanced: true },
    Field { name: "quiet_timeout_s", label: "set.quiet_timeout_s", help: Some("set.quiet_timeout_s.help"), kind: Kind::Number { unit: "second", max: 3600, zero: None }, advanced: true },
    Field { name: "merge_gap_s", label: "set.merge_gap_s", help: Some("set.merge_gap_s.help"), kind: Kind::Number { unit: "second", max: 3600, zero: None }, advanced: true },
    Field { name: "max_clip_s", label: "set.max_clip_s", help: Some("set.max_clip_s.help"), kind: Kind::Number { unit: "second", max: 86400, zero: None }, advanced: true },
];

const GB: f64 = 1e9;

/// A JSON value of a setting as the form's text (`"events"`, `"5"`, `"true"`, GB for quotas).
fn to_text(f: &Field, v: &Value) -> String {
    match (f.kind, v) {
        (Kind::Gigabytes, Value::Number(n)) => {
            let g = n.as_f64().unwrap_or(0.0) / GB;
            let s = format!("{g:.3}");
            s.trim_end_matches('0').trim_end_matches('.').to_string()
        }
        (_, Value::String(s)) => s.clone(),
        (_, Value::Bool(b)) => b.to_string(),
        (_, Value::Number(n)) => n.to_string(),
        _ => String::new(),
    }
}

/// The form's text back to JSON; `Err` with the error key when it does not fit.
fn from_text(f: &Field, s: &str) -> Result<Value, &'static str> {
    let s = s.trim();
    match f.kind {
        Kind::Choice(opts) => match opts.iter().find(|(v, _)| *v == s) {
            Some(_) if s == "true" || s == "false" => Ok(Value::Bool(s == "true")),
            Some(_) => Ok(Value::String(s.to_string())),
            None => Err("set.err.choice"),
        },
        Kind::Number { max, .. } => match s.parse::<u32>() {
            Ok(n) if n <= max => Ok(Value::from(n)),
            _ => Err("set.err.number"),
        },
        Kind::Gigabytes => match s.replace(',', ".").parse::<f64>() {
            Ok(g) if g >= 0.0 && g.is_finite() => Ok(Value::from((g * GB).round() as u64)),
            _ => Err("set.err.number"),
        },
        Kind::Folder => s.parse::<u64>().map(Value::from).map_err(|_| "set.err.choice"),
    }
}

/// How a value reads ("Events only", "5 s", "No limit").
fn value_text(f: &Field, v: &Value) -> String {
    match f.kind {
        Kind::Choice(opts) => {
            let s = to_text(f, v);
            opts.iter().find(|(x, _)| *x == s).map(|(_, k)| t(k).to_string()).unwrap_or(s)
        }
        Kind::Number { unit: u, zero, .. } => {
            let n = v.as_f64().unwrap_or(0.0);
            match zero {
                Some(z) if n == 0.0 => t(z).to_string(),
                _ => unit(n, u),
            }
        }
        Kind::Gigabytes => {
            let n = v.as_f64().unwrap_or(0.0);
            if n == 0.0 { t("set.no_quota").to_string() } else { unit(n / GB, "gigabyte") }
        }
        Kind::Folder => folder_list().with(|l| folder_text(v.as_u64().unwrap_or(0), l)),
    }
}

fn obj<T: serde::Serialize>(v: &T) -> Map<String, Value> {
    match serde_json::to_value(v) {
        Ok(Value::Object(m)) => m,
        _ => Map::new(),
    }
}

/// One field of a form: `own` is the text typed ("" = the default, per camera); `default`:
/// the global value it falls back to (`None` in the Settings section itself).
fn field_view(f: Field, own: RwSignal<String>, default: Signal<Option<Value>>, disabled: Signal<bool>) -> AnyView {
    let id = format!("sv-set-{}", f.name);
    let help_id = format!("{id}-help");
    let per_camera = move || default.get().is_some();
    let default_text = move || default.get().map(|v| tf("set.default", &[("value", &value_text(&f, &v))])).unwrap_or_default();
    let control = match f.kind {
        Kind::Choice(opts) => view! {
            <select id=id.clone() aria-describedby=help_id.clone() disabled=move || disabled.get() on:change=move |ev| own.set(event_target_value(&ev))>
                <Show when=per_camera>
                    <option value="" selected=move || own.get().is_empty()>{default_text}</option>
                </Show>
                {opts.iter().map(|(v, k)| {
                    let v = *v;
                    view! { <option value=v selected=move || own.get() == v>{t(k)}</option> }
                }).collect_view()}
            </select>
        }
        .into_any(),
        Kind::Folder => {
            let list = folder_list();
            view! {
                <select id=id.clone() aria-describedby=help_id.clone() disabled=move || disabled.get() on:change=move |ev| own.set(event_target_value(&ev))>
                    <Show when=per_camera>
                        <option value="" selected=move || own.get().is_empty()>{default_text}</option>
                    </Show>
                    // the first folder, then every folder by its volume (one set to a folder
                    // removed since shows as such)
                    {move || {
                        let l = list.get();
                        let mut ids: Vec<u64> = std::iter::once(0).chain(l.iter().map(|(i, _)| *i)).collect();
                        if let Ok(cur) = own.get_untracked().parse::<u64>()
                            && !ids.contains(&cur)
                        {
                            ids.push(cur);
                        }
                        ids.into_iter()
                            .map(|i| {
                                let v = i.to_string();
                                let v2 = v.clone();
                                view! { <option value=v selected=move || own.get() == v2>{folder_text(i, &l)}</option> }
                            })
                            .collect_view()
                    }}
                </select>
            }
            .into_any()
        }
        Kind::Number { .. } | Kind::Gigabytes => {
            let u = match f.kind {
                Kind::Number { unit: u, .. } => u,
                _ => "gigabyte",
            };
            let unit_word = unit(0.0, u).replace('0', "").trim().to_string();
            view! {
                <div class="sv-num">
                    <input
                        id=id.clone()
                        type="text"
                        inputmode="decimal"
                        aria-describedby=help_id.clone()
                        disabled=move || disabled.get()
                        placeholder=default_text
                        prop:value=move || own.get()
                        on:input=move |ev| own.set(event_target_value(&ev))
                    />
                    <span class="sv-unit" aria-hidden="true">{unit_word}</span>
                    <Show when=move || per_camera() && !own.get().is_empty() && !disabled.get()>
                        <button type="button" class="sv-button sv-ghost sv-small" on:click=move |_| own.set(String::new())>{t("set.use_default")}</button>
                    </Show>
                </div>
            }
            .into_any()
        }
    };
    let bad = move || {
        let s = own.get();
        (!s.trim().is_empty()).then(|| from_text(&f, &s).err()).flatten()
    };
    view! {
        <div class="sv-field">
            <label for=id>{t(f.label)}</label>
            {control}
            <p class="sv-help" id=help_id>
                <Show when=move || per_camera() && own.get().is_empty()>
                    <span class="sv-default">{default_text}" "</span>
                </Show>
                {f.help.map(t)}
            </p>
            {move || bad().map(|k| view! { <p class="sv-field-error" aria-live="polite">{t(k)}</p> })}
        </div>
    }
    .into_any()
}

/// The fields of a form, the common ones and the advanced ones in a fold.
fn fields_view(fields: Vec<(Field, RwSignal<String>, Signal<Option<Value>>)>, disabled: Signal<bool>, continuous: Signal<bool>) -> AnyView {
    let (adv, main): (Vec<_>, Vec<_>) = fields.into_iter().partition(|(f, _, _)| f.advanced);
    view! {
        <div class="sv-fields">
            {main.into_iter().map(|(f, s, d)| field_view(f, s, d, disabled)).collect_view()}
        </div>
        <Show when=move || continuous.get()>
            <p class="sv-help sv-warn-text" role="note">{t("set.continuous.warn")}</p>
        </Show>
        <details class="sv-fold">
            <summary>{t("set.advanced")}</summary>
            <div class="sv-fields">
                {adv.into_iter().map(|(f, s, d)| field_view(f, s, d, disabled)).collect_view()}
            </div>
        </details>
    }
    .into_any()
}

/// Reads every text of a form into a JSON object (`skip_empty`: per camera, "" = default).
fn collect(fields: &[(Field, RwSignal<String>)], skip_empty: bool) -> Result<Map<String, Value>, &'static str> {
    let mut m = Map::new();
    for (f, s) in fields {
        let v = s.get_untracked();
        if skip_empty && v.trim().is_empty() {
            continue;
        }
        m.insert(f.name.to_string(), from_text(f, &v)?);
    }
    Ok(m)
}

// --- the Settings section -----------------------------------------------------------------------

#[component]
pub fn SettingsSection() -> impl IntoView {
    let admin = RwSignal::new(false);
    leptos::task::spawn_local(async move {
        if let Ok((_, a)) = api::session(false).await {
            admin.set(a);
        }
    });
    let loaded: RwSignal<Option<Result<Settings, api::Err>>> = RwSignal::new(None);
    let texts: Vec<(Field, RwSignal<String>)> = FIELDS.iter().map(|f| (*f, RwSignal::new(String::new()))).collect();
    let texts = StoredValue::new(texts);
    let fill = move |s: &Settings| {
        let m = obj(s);
        texts.with_value(|v| {
            for (f, sig) in v {
                sig.set(m.get(f.name).map(|x| to_text(f, x)).unwrap_or_default());
            }
        })
    };
    let load = move || {
        loaded.set(None);
        leptos::task::spawn_local(async move {
            let r = api::sv_get::<Settings>("/settings").await;
            // the page may be gone
            if loaded.try_get_untracked().is_none() {
                return;
            }
            if let Ok(s) = &r {
                fill(s);
            }
            loaded.set(Some(r));
        });
    };
    load();
    let busy = RwSignal::new(false);
    let err: RwSignal<Option<api::Err>> = RwSignal::new(None);
    let bad: RwSignal<Option<&'static str>> = RwSignal::new(None);
    let saved = RwSignal::new(false);
    let save = move || {
        let m = match texts.with_value(|v| collect(v, false)) {
            Ok(m) => m,
            Err(k) => {
                bad.set(Some(k));
                return;
            }
        };
        bad.set(None);
        let Ok(s) = serde_json::from_value::<Settings>(Value::Object(m)) else {
            bad.set(Some("set.err.number"));
            return;
        };
        busy.set(true);
        err.set(None);
        saved.set(false);
        leptos::task::spawn_local(async move {
            match api::send::<_, Settings>("PUT", &format!("{}/settings", api::BASE), Some(&s)).await {
                // the page is gone
                Ok(_) if busy.try_get_untracked().is_none() => return,
                Ok(s) => {
                    fill(&s);
                    loaded.set(Some(Ok(s)));
                    saved.set(true);
                }
                Err(e) => err.set(Some(e)),
            }
            busy.set(false);
        });
    };
    let disabled = Signal::derive(move || !admin.get() || busy.get());
    let continuous = Signal::derive(move || texts.with_value(|v| v.iter().any(|(f, s)| f.name == "record_mode" && s.get() == "continuous")));
    view! {
        <p class="sv-lead">{t("set.lead")}</p>
        // V2: where recordings go (administrators)
        <Show when=move || admin.get()>
            <crate::storage::StoragePanel/>
        </Show>
        {move || match loaded.get() {
            None => loading(),
            Some(Err(e)) => err_note(&e, Some(Callback::new(move |_| load()))),
            Some(Ok(_)) => {
                let fields = texts.with_value(|v| v.iter().map(|(f, s)| (*f, *s, Signal::derive(|| None))).collect::<Vec<_>>());
                view! {
                    <form class="sv-card" on:submit=move |ev: leptos::ev::SubmitEvent| { ev.prevent_default(); save(); }>
                        {fields_view(fields, disabled, continuous)}
                        <Show when=move || !admin.get()>
                            <p class="sv-note">{t("set.admin_only")}</p>
                        </Show>
                        {move || bad.get().map(|k| view! { <p class="sv-form-error" role="alert">{t(k)}</p> })}
                        {move || err.get().map(|e| err_note(&e, None))}
                        {move || saved.get().then(|| view! { <p class="sv-ok-line" role="status">{t("saved")}</p> })}
                        <Show when=move || admin.get()>
                            <div class="sv-foot">
                                <button type="button" class="sv-button sv-ghost" disabled=move || busy.get() on:click=move |_| {
                                    if let Some(Ok(s)) = loaded.get_untracked() { fill(&s); }
                                    bad.set(None);
                                    saved.set(false);
                                }>{t("reset")}</button>
                                <button type="submit" class="sv-button sv-primary" disabled=move || busy.get()>
                                    {move || if busy.get() { t("saving") } else { t("save") }}
                                </button>
                            </div>
                        </Show>
                    </form>
                }
                .into_any()
            }
        }}
        // V5: MQTT / Home Assistant and webhooks (administrators)
        <Show when=move || admin.get()>
            <crate::integrations::MqttCard/>
            <crate::integrations::WebhooksCard/>
        </Show>
    }
}

// --- the camera's page --------------------------------------------------------------------------

#[component]
pub fn CameraPage(id: u64) -> impl IntoView {
    let admin = RwSignal::new(false);
    let rights = RwSignal::new(CameraRights::default());
    let cam: RwSignal<Option<Result<Camera, api::Err>>> = RwSignal::new(None);
    let health: RwSignal<Option<Result<CameraHealth, api::Err>>> = RwSignal::new(None);
    let globals: RwSignal<Option<Result<Settings, api::Err>>> = RwSignal::new(None);
    let added = web_sys::window().and_then(|w| w.location().search().ok()).is_some_and(|s| s.contains("added=1"));
    // just added: a missing password is the credentials still on their way, not an error
    let settle_until = if added { js_sys::Date::now() + SETTLE_MS } else { 0.0 };
    let load_health = move || {
        leptos::task::spawn_local(async move {
            let r = api::sv_get::<CameraHealth>(&format!("/cameras/{id}/status")).await;
            // the page may be gone
            let Some(old) = health.try_get_untracked() else { return };
            if (r.is_ok() || !matches!(old, Some(Ok(_)))) && old.as_ref() != Some(&r) {
                health.set(Some(r));
            }
        });
    };
    let load = move || {
        cam.set(None);
        leptos::task::spawn_local(async move {
            let (a, list) = (api::session(false).await.map(|s| s.1).unwrap_or(false), api::sv_get::<CameraList>("/cameras").await);
            admin.set(a);
            let r = list.ok().and_then(|l| l.cameras.into_iter().find(|c| c.id == id)).map(|c| c.rights).unwrap_or_default();
            rights.set(if a { CameraRights::ALL } else { r });
            cam.set(Some(api::sv_get::<Camera>(&format!("/cameras/{id}")).await));
            globals.set(Some(api::sv_get::<Settings>("/settings").await));
        });
        load_health();
    };
    load();
    poll(Duration::from_secs(5), load_health);
    let manage = Signal::derive(move || rights.get().manage);
    let snap_failed = RwSignal::new(false);
    view! {
        <div class="sv-page-head">
            {link(LIST.to_string(), "sv-crumb", view! { <span aria-hidden="true">"← "</span>{t("nav.cameras")} })}
        </div>
        {move || match cam.get() {
            None => loading(),
            Some(Err(e)) => err_note(&e, Some(Callback::new(move |_| load()))),
            Some(Ok(c)) => {
                let name = c.name.clone();
                let (for_settings, for_address, for_details, for_restart) = (c.clone(), c.clone(), c.clone(), c.clone());
                let snap_alt = tf("cam.snapshot", &[("name", &name)]);
                let remove_name = name.clone();
                let watchable = c.enabled;
                view! {
                    <div class="sv-cam-head">
                        <h1 class="sv-title sv-sub-title">{name.clone()}</h1>
                        {move || health.get().and_then(Result::ok).map(|h| health_view(&h, settle_until))}
                        // V3: the camera's live video, large
                        <Show when=move || watchable && rights.get().live>
                            {link(crate::live::single_href(id), "sv-button sv-small sv-watch", view! { <span aria-hidden="true">"▶ "</span>{t("cam.watch_live")} })}
                        </Show>
                    </div>
                    {added.then(|| view! { <p class="sv-ok-line" role="status">{t("cam.added")}</p> })}
                    // V5: silence this camera's alerts for a while
                    <Show when=move || rights.get().alerts>
                        <div class="sv-cam-snooze">
                            <crate::alerts::SnoozeControl camera=Some(id) admin=Signal::derive(move || admin.get())/>
                        </div>
                    </Show>
                    // a still from the camera, as Home Assistant's generic camera flow shows a preview
                    // before confirming (generic/strings.json, user_confirm); hidden when it fails
                    <Show when=move || rights.get().live && !snap_failed.get()>
                        <img
                            class="sv-snap"
                            alt=snap_alt.clone()
                            src=format!("{}/cameras/{id}/snapshot.jpg?t={}", api::BASE, js_sys::Date::now() as u64)
                            on:error=move |_| snap_failed.set(true)
                        />
                    </Show>
                    <HealthCard health=health enabled=c.enabled settle_until=settle_until/>
                    <RecordingCard id=id effective=c.effective.clone() health=health rights=rights enabled=c.enabled refresh=Callback::new(move |_| load_health())/>
                    <Show when=move || manage.get()>
                        <RestartCard cam=for_restart.clone()/>
                        <FindingsCard id=id health=health/>
                        <WalkTestCard id=id/>
                    </Show>
                    <Show when=move || manage.get()>
                        <CameraSettingsCard cam=for_settings.clone() health=health globals=globals on_saved=Callback::new(move |c: Camera| cam.set(Some(Ok(c))))/>
                    </Show>
                    // the address carries the credentials with it: administrators only
                    <Show when=move || admin.get()>
                        <AddressCard cam=for_address.clone() on_saved=Callback::new(move |c: Camera| cam.set(Some(Ok(c))))/>
                        <CredentialsCard id=id/>
                        <PermissionsCard id=id/>
                    </Show>
                    <DetailsCard cam=for_details/>
                    <Show when=move || admin.get()>
                        <RemoveCamera id=id name=remove_name.clone()/>
                    </Show>
                }
                .into_any()
            }
        }}
    }
}

#[component]
fn HealthCard(health: RwSignal<Option<Result<CameraHealth, api::Err>>>, enabled: bool, settle_until: f64) -> impl IntoView {
    view! {
        <section class="sv-card" aria-labelledby="sv-health-h">
            <h3 class="sv-h3" id="sv-health-h">{t("cam.health")}</h3>
            {move || match health.get() {
                None => loading(),
                Some(Err(e)) => err_note(&e, None),
                Some(Ok(h)) if enabled && settling(&h, settle_until) => view! {
                    <p class="sv-events-line" role="status">{t("cams.events.connecting")}</p>
                    <p class="sv-help">{t("cam.connecting.text")}</p>
                }
                .into_any(),
                Some(Ok(h)) => {
                    let line = events_line(enabled, Some(&h), settle_until);
                    let last = h.last_event_ms.map(|ms| (ago(ms), when(ms)));
                    let rec = h.last_recording_ms.map(when);
                    let quiet = h.quiet_too_long.then(|| match h.usual_gap_s {
                        Some(g) => tf("cam.quiet.usual", &[("gap", &dur(g as f64))]),
                        None => t("cam.quiet").to_string(),
                    });
                    let lost = h.events_lost_since_ms.map(|ms| tf("cam.lost", &[("time", &when(ms))]));
                    let error = h.last_error.clone();
                    view! {
                        <p class="sv-events-line">{line}</p>
                        <dl class="sv-kv">
                            <dt>{t("cam.state")}</dt><dd>{t(state_key(h.state))}</dd>
                            <dt>{t("cam.connection")}</dt><dd>{if h.connected { t("cam.connected") } else { t("cam.not_connected") }}</dd>
                            <dt>{t("cam.event_source")}</dt><dd>{t(driver_key(h.event_driver))}</dd>
                            <dt>{t("cam.last_event")}</dt>
                            <dd>{match last { Some((a, w)) => view! { <span title=w>{a}</span> }.into_any(), None => t("cam.none_yet").into_any() }}</dd>
                            {rec.map(|r| view! { <dt>{t("cam.last_recording")}</dt><dd>{r}</dd> })}
                            {(h.clock_offset_ms.abs() >= 1000).then(|| view! { <dt>{t("cam.clock")}</dt><dd>{clock_offset_text(h.clock_offset_ms)}</dd> })}
                        </dl>
                        {quiet.map(|q| view! { <p class="sv-warn-text" role="note"><span aria-hidden="true">"▲ "</span>{q}</p> })}
                        {lost.map(|l| view! { <p class="sv-warn-text" role="note"><span aria-hidden="true">"▲ "</span>{l}</p> })}
                        {error.map(|e| view! {
                            <div class="sv-error">
                                <p class="sv-error-text">{t(cam_err_key(e.code))}" · "<span class="sv-detail">{when(e.at_ms)}</span></p>
                                {tech_details(e.message.clone())}
                            </div>
                        })}
                        {(!h.streams.is_empty()).then(|| view! {
                            <ul class="sv-streams">
                                {h.streams.iter().map(|s| {
                                    let mut parts = vec![if s.connected { t("cam.connected").to_string() } else { t("cam.not_connected").to_string() }];
                                    if let Some(b) = s.bitrate { parts.push(bitrate(b)); }
                                    if let Some(f) = s.fps { parts.push(tf("fps", &[("n", &num(f as f64))])); }
                                    if let Some(g) = s.gop_ms { parts.push(tf("cam.gop", &[("v", &unit(g as f64 / 1000.0, "second"))])); }
                                    view! { <li><span class="sv-stream-role">{t(role_key(s.role))}</span>" "{parts.join(" · ")}</li> }
                                }).collect_view()}
                            </ul>
                        })}
                    }
                    .into_any()
                }
            }}
        </section>
    }
}

/// "07:42" today, the date and time on another day.
fn restart_time(ms: u64) -> String {
    let d = js_sys::Date::new(&wasm_bindgen::JsValue::from_f64(ms as f64));
    if d.to_date_string() == js_sys::Date::new_0().to_date_string() { hm(ms) } else { when(ms) }
}

/// The key of a restart's outcome.
fn outcome_key(o: RestartOutcome) -> &'static str {
    match o {
        RestartOutcome::Waiting => "rs.o.waiting",
        RestartOutcome::VideoBack => "rs.o.video_back",
        RestartOutcome::NoVideo => "rs.o.no_video",
        RestartOutcome::Failed => "rs.o.failed",
        RestartOutcome::Other => "al.st.other",
    }
}

/// Why the camera cannot be restarted now (the button's reason), `None` when it can.
fn restart_blocked(c: &Camera) -> Option<&'static str> {
    if !c.control.can_restart() {
        Some("rs.no.protocol")
    } else if !c.enabled {
        Some("rs.no.disabled")
    } else if !c.credentials_set {
        Some("rs.no.creds")
    } else {
        None
    }
}

/// The camera's last restart (by a user or automatic, with what came of it) and the restart
/// button with its confirmation (maintainer's decision 2026-12-15).
#[component]
fn RestartCard(cam: Camera) -> impl IntoView {
    let id = cam.id;
    let last = RwSignal::new(cam.restart.clone());
    let blocked = restart_blocked(&cam);
    // the outcome changes while the page is open (the video comes back, an automatic restart)
    poll(Duration::from_secs(10), move || {
        leptos::task::spawn_local(async move {
            if let Ok(c) = api::sv_get::<Camera>(&format!("/cameras/{id}")).await
                && last.try_get_untracked().is_some_and(|l| l != c.restart)
            {
                last.set(c.restart);
            }
        });
    });
    let dlg: NodeRef<leptos::html::Dialog> = NodeRef::new();
    let busy = RwSignal::new(false);
    let sent = RwSignal::new(false);
    let err: RwSignal<Option<api::Err>> = RwSignal::new(None);
    let open = move |_| {
        err.set(None);
        if let Some(d) = dlg.get() {
            let _ = d.show_modal();
        }
    };
    let close = move || {
        if let Some(d) = dlg.get() {
            d.close();
        }
    };
    let confirm = move |_| {
        busy.set(true);
        err.set(None);
        sent.set(false);
        leptos::task::spawn_local(async move {
            match api::send::<(), CameraRestart>("POST", &format!("{}/cameras/{id}/restart", api::BASE), None).await {
                Ok(r) => {
                    last.set(Some(r));
                    sent.set(true);
                    close();
                }
                Err(e) => err.set(Some(e)),
            }
            busy.set(false);
        });
    };
    let title = tf("rs.confirm.title", &[("name", &cam.name)]);
    view! {
        <section class="sv-card" aria-labelledby="sv-restart-h">
            <h3 class="sv-h3" id="sv-restart-h">{t("rs.title")}</h3>
            <p class="sv-help">{t("rs.lead")}</p>
            {move || match last.get() {
                None => view! { <p class="sv-help">{t("rs.none")}</p> }.into_any(),
                Some(r) => {
                    let at = restart_time(r.at_ms);
                    let line = if r.automatic { tf("rs.at.auto", &[("time", &at)]) } else { tf("rs.at.user", &[("time", &at), ("user", &r.user)]) };
                    let bad = matches!(r.outcome, RestartOutcome::NoVideo | RestartOutcome::Failed);
                    view! {
                        <p class="sv-events-line" title=when(r.at_ms)>{line}</p>
                        <p class=if bad { "sv-warn-text" } else { "sv-help" } role="status">{t(outcome_key(r.outcome))}</p>
                        {tech_details(r.message.clone())}
                        {r.auto_paused.then(|| view! { <p class="sv-warn-text" role="note"><span aria-hidden="true">"▲ "</span>{t("rs.paused")}</p> })}
                    }
                    .into_any()
                }
            }}
            {move || sent.get().then(|| view! { <p class="sv-ok-line" role="status">{t("rs.sent")}</p> })}
            <div class="sv-restart-foot">
                <button
                    type="button"
                    class="sv-button"
                    aria-describedby=blocked.map(|_| "sv-restart-why")
                    disabled=move || blocked.is_some() || busy.get()
                    on:click=open
                >
                    {move || if busy.get() { t("rs.sending") } else { t("rs.button") }}
                </button>
                {blocked.map(|k| view! { <p class="sv-help" id="sv-restart-why">{t(k)}</p> })}
            </div>
            <dialog node_ref=dlg class="sv-dialog" aria-labelledby="sv-restart-dlg-h">
                <h3 class="sv-h3" id="sv-restart-dlg-h">{title}</h3>
                <p>{t("rs.confirm.text")}</p>
                {move || err.get().map(|e| err_note(&e, None))}
                <div class="sv-foot">
                    <button type="button" class="sv-button sv-ghost" autofocus on:click=move |_| close()>{t("cancel")}</button>
                    <button type="button" class="sv-button sv-primary" disabled=move || busy.get() on:click=confirm>
                        {move || if busy.get() { t("rs.sending") } else { t("rs.do") }}
                    </button>
                </div>
            </dialog>
        </section>
    }
}

#[component]
fn FindingsCard(id: u64, health: RwSignal<Option<Result<CameraHealth, api::Err>>>) -> impl IntoView {
    let checked: RwSignal<Option<Result<SetupChecks, api::Err>>> = RwSignal::new(None);
    let busy = RwSignal::new(false);
    let run = move || {
        busy.set(true);
        leptos::task::spawn_local(async move {
            checked.set(Some(api::sv_get::<SetupChecks>(&format!("/cameras/{id}/checks")).await));
            busy.set(false);
        });
    };
    // never read since the plugin started (its findings say nothing yet): the read-only check
    // runs once by itself as soon as the camera is connected, after the page has shown
    let auto_tried = StoredValue::new(false);
    Effect::new(move |_| {
        let due = health.with(|h| {
            matches!(h, Some(Ok(h)) if h.findings_checked_ms.is_none() && h.connected && h.state != CameraState::Disabled)
        });
        if due && !auto_tried.get_value() && !busy.get_untracked() {
            auto_tried.set_value(true);
            run();
        }
    });
    let read_once = move || checked.with(|c| c.is_some()) || health.with(|h| matches!(h, Some(Ok(h)) if h.findings_checked_ms.is_some()));
    view! {
        <section class="sv-card" aria-labelledby="sv-find-h">
            <div class="sv-sec-head">
                <h3 class="sv-h3" id="sv-find-h">{t("cam.findings")}</h3>
                <button type="button" class="sv-button sv-ghost" on:click=move |_| run() disabled=move || busy.get()>
                    {move || if busy.get() { t("cam.checking") } else if read_once() { t("cam.check") } else { t("cam.check.first") }}
                </button>
            </div>
            <p class="sv-help">{t("cam.findings.text")}</p>
            {move || match (checked.get(), health.get()) {
                (Some(Ok(c)), _) => view! {
                    {findings_view(&c.findings, true)}
                    <p class="sv-detail">{tf("cam.checked", &[("time", &when(c.checked_ms))])}</p>
                }.into_any(),
                (Some(Err(e)), _) => err_note(&e, None),
                // read by the probe or by a check since the plugin started
                (None, Some(Ok(h))) if h.findings_checked_ms.is_some() => view! {
                    {findings_view(&h.findings, true)}
                    <p class="sv-detail">{tf("cam.checked", &[("time", &when(h.findings_checked_ms.unwrap_or_default()))])}</p>
                }.into_any(),
                (None, Some(Ok(_))) if busy.get() => view! { <p class="sv-detail" role="status">{t("cam.checking")}</p> }.into_any(),
                // not read yet: "no problems" would claim too much
                (None, Some(Ok(h))) if !h.connected => view! { <p class="sv-detail">{t("cam.findings.unread")}</p> }.into_any(),
                (None, Some(Ok(_))) => view! { <p class="sv-detail">{t("cam.findings.never")}</p> }.into_any(),
                (None, _) => ().into_any(),
            }}
        </section>
    }
}

#[component]
fn WalkTestCard(id: u64) -> impl IntoView {
    let wt: RwSignal<Option<Result<WalkTest, api::Err>>> = RwSignal::new(None);
    let busy = RwSignal::new(false);
    let action_err: RwSignal<Option<api::Err>> = RwSignal::new(None);
    let url = format!("{}/cameras/{id}/walk-test", api::BASE);
    let url = StoredValue::new(url);
    // live: the plugin holds `GET walk-test?wait=` until an event newer than `after` arrives
    // (or the test ends), so each event shows as soon as the NAS receives it
    let alive = StoredValue::new(true);
    on_cleanup(move || {
        let _ = alive.try_set_value(false);
    });
    let following = RwSignal::new(false);
    let follow = move || {
        if following.get_untracked() {
            return;
        }
        following.set(true);
        leptos::task::spawn_local(async move {
            loop {
                if !alive.try_get_value().unwrap_or(false) {
                    return;
                }
                let after = match wt.get_untracked() {
                    Some(Ok(w)) if w.running => w.events.first().map(|e| e.received_ms).unwrap_or(0),
                    _ => break,
                };
                let r = api::sv_get::<WalkTest>(&format!("/cameras/{id}/walk-test?wait=25&after={after}")).await;
                if !alive.try_get_value().unwrap_or(false) {
                    return;
                }
                let failed = r.is_err();
                if wt.get_untracked().as_ref() != Some(&r) {
                    wt.set(Some(r));
                }
                if failed {
                    break;
                }
            }
            let _ = following.try_set(false);
        });
    };
    let refresh = move || {
        leptos::task::spawn_local(async move {
            let r = api::sv_get::<WalkTest>(&format!("/cameras/{id}/walk-test")).await;
            let running = matches!(r, Ok(ref w) if w.running);
            // the page may be gone
            let Some(old) = wt.try_get_untracked() else { return };
            if old.as_ref() != Some(&r) {
                wt.set(Some(r));
            }
            if running {
                follow();
            }
        });
    };
    refresh();
    let running = move || matches!(wt.get(), Some(Ok(ref w)) if w.running);
    // the countdown, every second while it listens
    let tick = RwSignal::new(0u32);
    poll(Duration::from_secs(1), move || {
        if matches!(wt.get_untracked(), Some(Ok(ref w)) if w.running) {
            tick.update(|n| *n += 1);
            // the end of the test without a last answer (the long poll returns at the end too)
            if !following.get_untracked() {
                refresh();
            }
        }
    });
    let act = move |start: bool| {
        busy.set(true);
        action_err.set(None);
        leptos::task::spawn_local(async move {
            let u = url.get_value();
            let r = if start {
                api::send::<_, WalkTest>("POST", &u, Some(&WalkTestStart { seconds: 120 })).await
            } else {
                api::send::<(), WalkTest>("DELETE", &u, None).await
            };
            match r {
                Ok(w) => {
                    let running = w.running;
                    wt.set(Some(Ok(w)));
                    if running {
                        follow();
                    }
                }
                Err(e) => action_err.set(Some(e)),
            }
            busy.set(false);
        });
    };
    view! {
        <section class="sv-card" aria-labelledby="sv-walk-h">
            <div class="sv-sec-head">
                <h3 class="sv-h3" id="sv-walk-h">{t("walk.title")}</h3>
                {move || if running() {
                    view! { <button type="button" class="sv-button" disabled=move || busy.get() on:click=move |_| act(false)>{t("walk.stop")}</button> }.into_any()
                } else {
                    view! { <button type="button" class="sv-button sv-primary" disabled=move || busy.get() on:click=move |_| act(true)>{t("walk.start")}</button> }.into_any()
                }}
            </div>
            <p class="sv-help">{t("walk.text")}</p>
            {move || action_err.get().map(|e| err_note(&e, None))}
            {move || match wt.get() {
                None => ().into_any(),
                // never run yet on this camera: nothing to show but the button
                Some(Err(e)) if e.status == 404 && e.code == rynas_api_types::error_codes::NOT_FOUND => ().into_any(),
                Some(Err(e)) => err_note(&e, Some(Callback::new(move |_| refresh()))),
                Some(Ok(w)) => {
                    let _ = tick.get();
                    let left = secs_until(w.until_ms);
                    let status = if w.running {
                        tf("walk.listening", &[("time", &format!("{}:{:02}", left / 60, left % 60))])
                    } else if w.started_ms > 0 {
                        tf("walk.ended", &[("time", &when(w.started_ms))])
                    } else {
                        String::new()
                    };
                    view! {
                        <p class="sv-walk-status" role="status" class:sv-live=w.running>{status}</p>
                        {(!w.kinds_seen.is_empty()).then(|| view! {
                            <p class="sv-kinds">
                                <span class="sv-kinds-label">{t("walk.seen")}</span>
                                {w.kinds_seen.iter().map(|k| view! { <span class="sv-chip sv-chip-ok"><span aria-hidden="true">"✓ "</span>{t(kind_key(*k))}</span> }).collect_view()}
                            </p>
                        })}
                        {if w.events.is_empty() {
                            (w.running || w.started_ms > 0).then(|| view! { <p class="sv-note">{if w.running { t("walk.waiting") } else { t("walk.none") }}</p> }).into_any()
                        } else {
                            view! {
                                <ol class="sv-walk-events" aria-label=t("walk.events")>
                                    {w.events.iter().map(|e| {
                                        let what = tf(if e.active { "walk.ev.start" } else { "walk.ev.end" }, &[("kind", t(kind_key(e.kind)))]);
                                        let raw = e.raw.clone();
                                        view! {
                                            <li class="sv-walk-ev" class:sv-ev-on=e.active>
                                                <div class="sv-walk-line">
                                                    <time class="sv-walk-time">{clock(e.received_ms)}</time>
                                                    <span class="sv-walk-what">{what}</span>
                                                    <span class="sv-detail">{t(driver_key(e.source))}</span>
                                                    {(!e.topic.is_empty()).then(|| view! { <code class="sv-topic">{e.topic.clone()}</code> })}
                                                </div>
                                                {(!raw.is_empty()).then(|| view! {
                                                    <details class="sv-fold">
                                                        <summary>{t("walk.raw")}</summary>
                                                        <pre class="sv-raw">{raw}</pre>
                                                    </details>
                                                })}
                                            </li>
                                        }
                                    }).collect_view()}
                                </ol>
                            }.into_any()
                        }}
                    }
                    .into_any()
                }
            }}
        </section>
    }
}

#[component]
fn CameraSettingsCard(cam: Camera, health: RwSignal<Option<Result<CameraHealth, api::Err>>>, globals: RwSignal<Option<Result<Settings, api::Err>>>, on_saved: Callback<Camera>) -> impl IntoView {
    let cam = StoredValue::new(cam);
    let name = RwSignal::new(cam.with_value(|c| c.name.clone()));
    let enabled = RwSignal::new(cam.with_value(|c| c.enabled));
    let events = RwSignal::new(cam.with_value(|c| c.events));
    let auto_restart = RwSignal::new(cam.with_value(|c| c.auto_restart));
    let can_restart = cam.with_value(|c| c.control.can_restart());
    // every override but the event source (the camera's own `events`)
    let fields: Vec<(Field, RwSignal<String>)> = FIELDS.iter().filter(|f| f.name != "event_source").map(|f| (*f, RwSignal::new(String::new()))).collect();
    let fields = StoredValue::new(fields);
    let fill = move |c: &Camera| {
        name.set(c.name.clone());
        enabled.set(c.enabled);
        events.set(c.events);
        auto_restart.set(c.auto_restart);
        let m = obj(&c.overrides);
        fields.with_value(|v| {
            for (f, s) in v {
                s.set(m.get(f.name).map(|x| to_text(f, x)).unwrap_or_default());
            }
        });
    };
    cam.with_value(|c| fill(c));
    let defaults = Memo::new(move |_| match globals.get() {
        Some(Ok(s)) => obj(&s),
        _ => obj(&Settings::default()),
    });
    let busy = RwSignal::new(false);
    let err: RwSignal<Option<api::Err>> = RwSignal::new(None);
    let bad: RwSignal<Option<&'static str>> = RwSignal::new(None);
    let saved = RwSignal::new(false);
    let save = move || {
        if let Err(k) = crate::wizard::check_name(&name.get_untracked(), &[]) {
            bad.set(Some(k));
            return;
        }
        let m = match fields.with_value(|v| collect(v, true)) {
            Ok(m) => m,
            Err(k) => {
                bad.set(Some(k));
                return;
            }
        };
        let Ok(overrides) = serde_json::from_value::<SettingsOverride>(Value::Object(m)) else {
            bad.set(Some("set.err.number"));
            return;
        };
        bad.set(None);
        let c = cam.get_value();
        let input = CameraInput {
            name: name.get_untracked().trim().to_string(),
            enabled: enabled.get_untracked(),
            address: c.address.clone(),
            control: c.control,
            events: events.get_untracked(),
            streams: c.streams.clone(),
            overrides,
            probed: None,
            auto_restart: can_restart.then(|| auto_restart.get_untracked()),
        };
        busy.set(true);
        err.set(None);
        saved.set(false);
        leptos::task::spawn_local(async move {
            match api::send::<_, Camera>("PUT", &format!("{}/cameras/{}", api::BASE, c.id), Some(&input)).await {
                // the page is gone
                Ok(_) if busy.try_get_untracked().is_none() => return,
                Ok(c) => {
                    fill(&c);
                    cam.set_value(c.clone());
                    saved.set(true);
                    on_saved.try_run(c);
                }
                Err(e) => err.set(Some(e)),
            }
            busy.set(false);
        });
    };
    let disabled = Signal::derive(move || busy.get());
    let list = fields.with_value(|v| {
        v.iter()
            .map(|(f, s)| {
                let n = f.name;
                (*f, *s, Signal::derive(move || defaults.with(|d| d.get(n).cloned())))
            })
            .collect::<Vec<_>>()
    });
    let continuous = Signal::derive(move || {
        fields.with_value(|v| {
            v.iter().any(|(f, s)| f.name == "record_mode" && (s.get() == "continuous" || (s.get().is_empty() && defaults.with(|d| d.get("record_mode") == Some(&Value::from("continuous"))))))
        })
    });
    // the source in use, live (the health card's): the camera as loaded has none yet right
    // after it is added, before the supervisor picks one
    let saved_driver = cam.with_value(|c| c.event_driver);
    let driver_now = move || health.with(|h| h.as_ref().and_then(|h| h.as_ref().ok()).map(|h| h.event_driver)).unwrap_or(saved_driver);
    view! {
        <section class="sv-card" aria-labelledby="sv-camset-h">
            <h3 class="sv-h3" id="sv-camset-h">{t("cam.settings")}</h3>
            <p class="sv-help">{t("cam.settings.text")}</p>
            {move || matches!(globals.get(), Some(Err(_))).then(|| view! { <p class="sv-warn-text" role="note">{t("cam.globals_failed")}</p> })}
            <form on:submit=move |ev: leptos::ev::SubmitEvent| { ev.prevent_default(); save(); }>
                <div class="sv-fields">
                    <div class="sv-field">
                        <label for="sv-cam-name">{t("wiz.name")}</label>
                        <input id="sv-cam-name" type="text" prop:value=move || name.get() on:input=move |ev| name.set(event_target_value(&ev))/>
                    </div>
                    <div class="sv-field">
                        <label for="sv-cam-src">{t("set.event_source")}</label>
                        <select id="sv-cam-src" aria-describedby="sv-cam-src-help" on:change=move |ev| {
                            let v = event_target_value(&ev);
                            if let Ok(c) = serde_json::from_value::<EventSourceChoice>(Value::String(v)) { events.set(c); }
                        }>
                            {SOURCES.iter().map(|(v, k)| {
                                let c: EventSourceChoice = serde_json::from_value(Value::String((*v).into())).unwrap_or_default();
                                view! { <option value=*v selected=move || events.get() == c>{t(k)}</option> }
                            }).collect_view()}
                        </select>
                        <p class="sv-help" id="sv-cam-src-help">{move || tf("cam.src.now", &[("src", t(driver_key(driver_now())))])}</p>
                    </div>
                </div>
                <label class="sv-check">
                    <input type="checkbox" prop:checked=move || enabled.get() on:change=move |ev| enabled.set(event_target_checked(&ev))/>
                    <span>{t("cam.enabled")}</span>
                </label>
                <label class="sv-check">
                    <input
                        type="checkbox"
                        aria-describedby="sv-cam-autors-help"
                        disabled=!can_restart
                        prop:checked=move || can_restart && auto_restart.get()
                        on:change=move |ev| auto_restart.set(event_target_checked(&ev))
                    />
                    <span>{t("rs.auto")}</span>
                </label>
                <p class="sv-help sv-check-help" id="sv-cam-autors-help">{if can_restart { t("rs.auto.help") } else { t("rs.auto.none") }}</p>
                {fields_view(list, disabled, continuous)}
                {move || bad.get().map(|k| view! { <p class="sv-form-error" role="alert">{t(k)}</p> })}
                {move || err.get().map(|e| err_note(&e, None))}
                {move || saved.get().then(|| view! { <p class="sv-ok-line" role="status">{t("saved")}</p> })}
                <div class="sv-foot">
                    <button type="button" class="sv-button sv-ghost" disabled=move || busy.get() on:click=move |_| {
                        cam.with_value(|c| fill(c));
                        bad.set(None);
                        saved.set(false);
                    }>{t("reset")}</button>
                    <button type="submit" class="sv-button sv-primary" disabled=move || busy.get()>
                        {move || if busy.get() { t("saving") } else { t("save") }}
                    </button>
                </div>
            </form>
        </section>
    }
}

/// Where the camera is and which streams it records: changed here without adding it again
/// (Home Assistant's onvif flow has a `reconfigure` step for host, port and credentials; having to remove and add a camera again to change its streams is
/// what the research lists as the thing to avoid).
#[component]
fn AddressCard(cam: Camera, on_saved: Callback<Camera>) -> impl IntoView {
    use crate::wizard::{clean_host, port, stream_text};
    let cam = StoredValue::new(cam);
    let a = cam.with_value(|c| c.address.clone());
    let opt = |p: Option<u16>| p.map(|p| p.to_string()).unwrap_or_default();
    let host = RwSignal::new(a.host.clone());
    let http_port = RwSignal::new(a.http_port.to_string());
    let onvif_port = RwSignal::new(opt(a.onvif_port));
    let onvif_path = RwSignal::new(a.onvif_path.clone().unwrap_or_default());
    let rtsp_port = RwSignal::new(opt(a.rtsp_port));
    let https_port = RwSignal::new(opt(a.https_port));
    let probe: RwSignal<Option<Result<rynas_api_types::surveillance::ProbeResult, api::Err>>> = RwSignal::new(None);
    let probing = RwSignal::new(false);
    let main_ix = RwSignal::new(0usize);
    let sub_ix: RwSignal<Option<usize>> = RwSignal::new(None);
    let busy = RwSignal::new(false);
    let err: RwSignal<Option<api::Err>> = RwSignal::new(None);
    let bad: RwSignal<Option<&'static str>> = RwSignal::new(None);
    let saved = RwSignal::new(false);
    let id = cam.with_value(|c| c.id);
    // the plugin forgets a camera's credentials when its address changes (they belonged to
    // the old one): a new address is saved together with the user name and password
    let (user, pass) = (RwSignal::new(String::new()), RwSignal::new(String::new()));
    let moved = Memo::new(move |_| {
        let o = cam.with_value(|c| c.address.clone());
        let opt = |p: Option<u16>| p.map(|p| p.to_string()).unwrap_or_default();
        clean_host(&host.get()) != o.host
            || http_port.get().trim() != o.http_port.to_string()
            || onvif_port.get().trim() != opt(o.onvif_port)
            || onvif_path.get().trim() != o.onvif_path.clone().unwrap_or_default()
            || rtsp_port.get().trim() != opt(o.rtsp_port)
            || https_port.get().trim() != opt(o.https_port)
    });
    on_cleanup(move || pass.set(String::new()));
    let reprobe = move |_| {
        probing.set(true);
        probe.set(None);
        leptos::task::spawn_local(async move {
            let r = api::send::<(), rynas_api_types::surveillance::ProbeResult>("POST", &format!("{}/cameras/{id}/probe", api::BASE), None).await;
            if let Ok(p) = &r {
                let main = p.streams.iter().position(|s| s.role == StreamRole::Main).unwrap_or(0);
                main_ix.set(main);
                sub_ix.set(p.streams.iter().position(|s| s.role == StreamRole::Sub).filter(|i| *i != main));
            }
            probe.set(Some(r));
            probing.set(false);
        });
    };
    let save = move || {
        let h = clean_host(&host.get_untracked());
        if h.is_empty() {
            bad.set(Some("wiz.err.host"));
            return;
        }
        let ports = (port(&http_port.get_untracked()), port(&https_port.get_untracked()), port(&onvif_port.get_untracked()), port(&rtsp_port.get_untracked()));
        let (Ok(hp), Ok(sp), Ok(op), Ok(rp)) = ports else {
            bad.set(Some("wiz.err.port"));
            return;
        };
        let secret = moved.get_untracked().then(|| CameraSecretInput { username: user.get_untracked().trim().to_string(), password: pass.get_untracked() });
        if secret.as_ref().is_some_and(|s| s.username.is_empty() || s.password.is_empty()) {
            bad.set(Some("cam.where.need_pass"));
            return;
        }
        bad.set(None);
        let c = cam.get_value();
        let address = rynas_api_types::surveillance::CameraAddress {
            host: h,
            http_port: hp.unwrap_or(80),
            https_port: sp,
            onvif_port: op,
            onvif_path: Some(onvif_path.get_untracked().trim().to_string()).filter(|p| !p.is_empty()),
            rtsp_port: rp,
        };
        // new streams only when the camera was read again and answered
        let streams = match probe.get_untracked() {
            Some(Ok(p)) if !p.streams.is_empty() => {
                let mut v = Vec::new();
                if let Some(s) = p.streams.get(main_ix.get_untracked()) {
                    v.push(rynas_api_types::surveillance::StreamInfo { role: StreamRole::Main, ..s.clone() });
                }
                if let Some(s) = sub_ix.get_untracked().and_then(|i| p.streams.get(i)) {
                    v.push(rynas_api_types::surveillance::StreamInfo { role: StreamRole::Sub, ..s.clone() });
                }
                v
            }
            _ => c.streams.clone(),
        };
        let input = CameraInput { name: c.name.clone(), enabled: c.enabled, address, control: c.control, events: c.events, streams, overrides: c.overrides.clone(), probed: None, auto_restart: None };
        busy.set(true);
        err.set(None);
        saved.set(false);
        leptos::task::spawn_local(async move {
            match api::send::<_, Camera>("PUT", &format!("{}/cameras/{id}", api::BASE), Some(&input)).await {
                Ok(c) => {
                    // the address first (it drops the old credentials), then the new ones
                    let mut half = None;
                    if let Some(s) = secret
                        && let Err(e) = api::send::<_, CameraSecretState>("PUT", &format!("{}/cameras/{id}/secret", api::RYNASD), Some(&s)).await
                    {
                        half = Some(e);
                    }
                    pass.set(String::new());
                    match half {
                        None => {
                            saved.set(true);
                            on_saved.try_run(c);
                        }
                        // the page stays as it is so the note stays; saving again sends both
                        Some(e) => {
                            bad.set(Some("cam.where.pass_failed"));
                            err.set(Some(e));
                        }
                    }
                }
                Err(e) => err.set(Some(e)),
            }
            busy.set(false);
        });
    };
    let field = move |fid: &'static str, label: &'static str, sig: RwSignal<String>, help: Option<&'static str>| {
        view! {
            <div class="sv-field">
                <label for=fid>{t(label)}</label>
                <input id=fid type="text" autocomplete="off" prop:value=move || sig.get() on:input=move |ev| sig.set(event_target_value(&ev))/>
                {help.map(|h| view! { <p class="sv-help">{t(h)}</p> })}
            </div>
        }
    };
    let current = cam.with_value(|c| c.streams.iter().map(|s| (s.role, stream_text(s))).collect::<Vec<_>>());
    let rtsp_now = cam.with_value(rtsp_state);
    view! {
        <section class="sv-card" aria-labelledby="sv-addr-h">
            <h3 class="sv-h3" id="sv-addr-h">{t("cam.where")}</h3>
            <p class="sv-help">{t("cam.where.text")}</p>
            <form on:submit=move |ev: leptos::ev::SubmitEvent| { ev.prevent_default(); save(); }>
                <div class="sv-fields">
                    {field("sv-addr-host", "wiz.host", host, Some("wiz.host.help"))}
                    {field("sv-addr-http", "wiz.http_port", http_port, None)}
                </div>
                <details class="sv-fold">
                    <summary>{t("wiz.more_ports")}</summary>
                    <div class="sv-fields">
                        {field("sv-addr-onvif", "wiz.onvif_port", onvif_port, Some("wiz.onvif_port.help"))}
                        {field("sv-addr-onvif-path", "wiz.onvif_path", onvif_path, Some("wiz.onvif_path.help"))}
                        {field("sv-addr-rtsp", "wiz.rtsp_port", rtsp_port, Some("wiz.rtsp_port.help"))}
                        {field("sv-addr-https", "wiz.https_port", https_port, Some("wiz.https_port.help"))}
                    </div>
                </details>
                <ul class="sv-streams">
                    {current.into_iter().map(|(r, s)| view! { <li><span class="sv-stream-role">{t(role_key(r))}</span>" "<span class="sv-wrap">{s}</span></li> }).collect_view()}
                </ul>
                <p class="sv-help sv-wrap" id="sv-addr-rtsp-state">{t("cam.rtsp")}" "<strong>{rtsp_now}</strong></p>
                <div class="sv-row">
                    <button type="button" class="sv-button" disabled=move || probing.get() on:click=reprobe>
                        {move || if probing.get() { t("wiz.testing") } else { t("cam.reprobe") }}
                    </button>
                </div>
                {move || probe.get().map(|r| match r {
                    Err(e) => err_note(&e, None),
                    Ok(p) => {
                        let streams = p.streams.clone();
                        let streams2 = p.streams.clone();
                        view! {
                            {crate::wizard::probe_view(&p)}
                            {(!streams.is_empty()).then(|| view! {
                                <div class="sv-fields">
                                    <div class="sv-field">
                                        <label for="sv-addr-main">{t("wiz.main")}</label>
                                        <select id="sv-addr-main" on:change=move |ev| main_ix.set(event_target_value(&ev).parse().unwrap_or(0))>
                                            {streams.iter().enumerate().map(|(i, s)| view! { <option value=i.to_string() selected=move || main_ix.get() == i>{stream_text(s)}</option> }).collect_view()}
                                        </select>
                                    </div>
                                    <div class="sv-field">
                                        <label for="sv-addr-sub">{t("wiz.sub")}</label>
                                        <select id="sv-addr-sub" on:change=move |ev| sub_ix.set(event_target_value(&ev).parse().ok())>
                                            <option value="" selected=move || sub_ix.get().is_none()>{t("wiz.sub.none")}</option>
                                            {streams2.iter().enumerate().map(|(i, s)| view! { <option value=i.to_string() selected=move || sub_ix.get() == Some(i)>{stream_text(s)}</option> }).collect_view()}
                                        </select>
                                    </div>
                                </div>
                            })}
                        }
                        .into_any()
                    }
                })}
                <Show when=move || moved.get()>
                    <p class="sv-warn-text" role="note"><span aria-hidden="true">"▲ "</span>{t("cam.where.repass")}</p>
                    <div class="sv-fields">
                        <div class="sv-field">
                            <label for="sv-addr-user">{t("wiz.user")}</label>
                            <input id="sv-addr-user" type="text" autocomplete="off" required prop:value=move || user.get() on:input=move |ev| user.set(event_target_value(&ev))/>
                        </div>
                        <div class="sv-field">
                            <label for="sv-addr-pass">{t("wiz.pass")}</label>
                            <input id="sv-addr-pass" type="password" autocomplete="new-password" required prop:value=move || pass.get() on:input=move |ev| pass.set(event_target_value(&ev))/>
                        </div>
                    </div>
                </Show>
                {move || bad.get().map(|k| view! { <p class="sv-form-error" role="alert">{t(k)}</p> })}
                {move || err.get().map(|e| err_note(&e, None))}
                {move || saved.get().then(|| view! { <p class="sv-ok-line" role="status">{t("saved")}</p> })}
                <div class="sv-foot">
                    <button type="submit" class="sv-button sv-primary" disabled=move || busy.get()>
                        {move || if busy.get() { t("saving") } else { t("save") }}
                    </button>
                </div>
            </form>
        </section>
    }
}

#[component]
fn CredentialsCard(id: u64) -> impl IntoView {
    let state: RwSignal<Option<Result<CameraSecretState, api::Err>>> = RwSignal::new(None);
    let user = RwSignal::new(String::new());
    let pass = RwSignal::new(String::new());
    let busy = RwSignal::new(false);
    let err: RwSignal<Option<api::Err>> = RwSignal::new(None);
    let saved = RwSignal::new(false);
    let url = format!("{}/cameras/{id}/secret", api::RYNASD);
    let url = StoredValue::new(url);
    let load = move || {
        leptos::task::spawn_local(async move {
            let r = api::api_get::<CameraSecretState>(&url.get_value()).await;
            if let Ok(s) = &r {
                user.set(s.username.clone().unwrap_or_default());
            }
            state.set(Some(r));
        });
    };
    load();
    on_cleanup(move || {
        let _ = pass.try_set(String::new());
    });
    let save = move || {
        let body = CameraSecretInput { username: user.get_untracked().trim().to_string(), password: pass.get_untracked() };
        busy.set(true);
        err.set(None);
        saved.set(false);
        leptos::task::spawn_local(async move {
            match api::send::<_, CameraSecretState>("PUT", &url.get_value(), Some(&body)).await {
                Ok(s) => {
                    pass.set(String::new());
                    state.set(Some(Ok(s)));
                    saved.set(true);
                }
                Err(e) => err.set(Some(e)),
            }
            busy.set(false);
        });
    };
    let remove = move |_| {
        busy.set(true);
        err.set(None);
        saved.set(false);
        leptos::task::spawn_local(async move {
            match api::send::<(), CameraSecretState>("DELETE", &url.get_value(), None).await {
                Ok(s) => state.set(Some(Ok(s))),
                Err(e) => err.set(Some(e)),
            }
            busy.set(false);
        });
    };
    view! {
        <section class="sv-card" aria-labelledby="sv-cred-h">
            <h3 class="sv-h3" id="sv-cred-h">{t("cred.title")}</h3>
            <p class="sv-help">{t("cred.text")}</p>
            {move || match state.get() {
                None => loading(),
                Some(Err(e)) => err_note(&e, Some(Callback::new(move |_| load()))),
                Some(Ok(s)) => view! {
                    <p class="sv-cred-state">
                        {if s.set {
                            tf("cred.set", &[("user", &s.username.clone().unwrap_or_default())])
                        } else {
                            t("cred.not_set").to_string()
                        }}
                    </p>
                    <form on:submit=move |ev: leptos::ev::SubmitEvent| { ev.prevent_default(); save(); }>
                        <div class="sv-fields">
                            <div class="sv-field">
                                <label for="sv-cred-user">{t("wiz.user")}</label>
                                <input id="sv-cred-user" type="text" autocomplete="off" prop:value=move || user.get() on:input=move |ev| user.set(event_target_value(&ev))/>
                            </div>
                            <div class="sv-field">
                                <label for="sv-cred-pass">{t("wiz.pass")}</label>
                                <input id="sv-cred-pass" type="password" autocomplete="new-password" prop:value=move || pass.get() on:input=move |ev| pass.set(event_target_value(&ev))/>
                            </div>
                        </div>
                        <div class="sv-foot">
                            {s.set.then(|| view! {
                                <button type="button" class="sv-button sv-danger sv-foot-start" disabled=move || busy.get() on:click=remove>{t("cred.remove")}</button>
                            })}
                            <button type="submit" class="sv-button sv-primary" disabled=move || busy.get() || user.get().trim().is_empty()>
                                {move || if busy.get() { t("saving") } else { t("cred.save") }}
                            </button>
                        </div>
                    </form>
                }.into_any(),
            }}
            {move || err.get().map(|e| err_note(&e, None))}
            {move || saved.get().then(|| view! { <p class="sv-ok-line" role="status">{t("cred.saved")}</p> })}
        </section>
    }
}

const RIGHTS: &[(&str, &str)] = &[
    ("live", "perm.live"),
    ("playback", "perm.playback"),
    ("export", "perm.export"),
    ("ptz", "perm.ptz"),
    ("alerts", "perm.alerts"),
    ("manage", "perm.manage"),
];

fn right(r: &CameraRights, k: &str) -> bool {
    match k {
        "live" => r.live,
        "playback" => r.playback,
        "export" => r.export,
        "ptz" => r.ptz,
        "alerts" => r.alerts,
        _ => r.manage,
    }
}

fn set_right(r: &mut CameraRights, k: &str, on: bool) {
    match k {
        "live" => r.live = on,
        "playback" => r.playback = on,
        "export" => r.export = on,
        "ptz" => r.ptz = on,
        "alerts" => r.alerts = on,
        _ => r.manage = on,
    }
}

fn rights_text(r: &CameraRights) -> String {
    RIGHTS.iter().filter(|(k, _)| right(r, k)).map(|(_, l)| t(l)).collect::<Vec<_>>().join(", ")
}

fn kind_text(k: PrincipalKind) -> &'static str {
    match k {
        PrincipalKind::User => "perm.user",
        PrincipalKind::Group => "perm.group",
    }
}

#[component]
fn PermissionsCard(id: u64) -> impl IntoView {
    let table: RwSignal<Option<Result<Permissions, api::Err>>> = RwSignal::new(None);
    // this camera's grants, edited
    let mine: RwSignal<Vec<PermissionEntry>> = RwSignal::new(Vec::new());
    let users: RwSignal<Vec<String>> = RwSignal::new(Vec::new());
    let groups: RwSignal<Vec<String>> = RwSignal::new(Vec::new());
    let add_kind = RwSignal::new(PrincipalKind::User);
    let add_name = RwSignal::new(String::new());
    let busy = RwSignal::new(false);
    let err: RwSignal<Option<api::Err>> = RwSignal::new(None);
    let saved = RwSignal::new(false);
    let load = move || {
        table.set(None);
        leptos::task::spawn_local(async move {
            let r = api::sv_get::<Permissions>("/permissions").await;
            if let Ok(p) = &r {
                mine.set(p.entries.iter().filter(|e| e.camera_id == Some(id)).cloned().collect());
            }
            table.set(Some(r));
            let names = |v: Value, k: &str| -> Vec<String> {
                v.as_array().map(|a| a.iter().filter_map(|x| x.get(k)?.get("name")?.as_str().map(String::from)).collect()).unwrap_or_default()
            };
            if let Ok(v) = api::api_get::<Value>("/api/v1/users").await {
                users.set(names(v, "user"));
            }
            if let Ok(v) = api::api_get::<Value>("/api/v1/groups").await {
                groups.set(names(v, "group"));
            }
        });
    };
    load();
    let options = move || {
        let taken: Vec<(PrincipalKind, String)> = mine.with(|m| m.iter().map(|e| (e.kind, e.name.clone())).collect());
        let k = add_kind.get();
        let all = if k == PrincipalKind::User { users.get() } else { groups.get() };
        all.into_iter().filter(|n| !taken.contains(&(k, n.clone()))).collect::<Vec<_>>()
    };
    let add = move |_| {
        let n = add_name.get_untracked();
        let n = if n.is_empty() { options().into_iter().next().unwrap_or_default() } else { n };
        if n.is_empty() {
            return;
        }
        mine.update(|m| m.push(PermissionEntry { camera_id: Some(id), kind: add_kind.get_untracked(), name: n, rights: CameraRights { live: true, playback: true, ..Default::default() } }));
        add_name.set(String::new());
        saved.set(false);
    };
    let save = move |_| {
        let Some(Ok(p)) = table.get_untracked() else { return };
        let mut entries: Vec<PermissionEntry> = p.entries.into_iter().filter(|e| e.camera_id != Some(id)).collect();
        entries.extend(mine.get_untracked().into_iter().filter(|e| e.rights.any()));
        busy.set(true);
        err.set(None);
        saved.set(false);
        leptos::task::spawn_local(async move {
            match api::send::<_, Permissions>("PUT", &format!("{}/permissions", api::BASE), Some(&Permissions { entries })).await {
                Ok(p) => {
                    mine.set(p.entries.iter().filter(|e| e.camera_id == Some(id)).cloned().collect());
                    table.set(Some(Ok(p)));
                    saved.set(true);
                }
                Err(e) => err.set(Some(e)),
            }
            busy.set(false);
        });
    };
    view! {
        <section class="sv-card" aria-labelledby="sv-perm-h">
            <h3 class="sv-h3" id="sv-perm-h">{t("perm.title")}</h3>
            <p class="sv-help">{t("perm.text")}</p>
            {move || match table.get() {
                None => loading(),
                Some(Err(e)) => err_note(&e, Some(Callback::new(move |_| load()))),
                Some(Ok(p)) => {
                    let everywhere: Vec<PermissionEntry> = p.entries.iter().filter(|e| e.camera_id.is_none()).cloned().collect();
                    view! {
                        {(!everywhere.is_empty()).then(|| view! {
                            <div class="sv-perm-all">
                                <p class="sv-kinds-label">{t("perm.everywhere")}</p>
                                <ul class="sv-plain">
                                    {everywhere.iter().map(|e| view! { <li>{format!("{} · {}", t(kind_text(e.kind)), e.name)}" — "{rights_text(&e.rights)}</li> }).collect_view()}
                                </ul>
                            </div>
                        })}
                        {move || mine.with(|m| m.is_empty()).then(|| view! { <p class="sv-note">{t("perm.none")}</p> })}
                        <ul class="sv-perms">
                            {move || mine.get().into_iter().enumerate().map(|(i, e)| {
                                let who = format!("{} · {}", t(kind_text(e.kind)), e.name);
                                let remove_label = tf("perm.remove", &[("name", &e.name)]);
                                view! {
                                    <li class="sv-perm">
                                        <div class="sv-perm-top">
                                            <span class="sv-perm-who">{who}</span>
                                            <button type="button" class="sv-button sv-ghost sv-small sv-danger-text" aria-label=remove_label.clone() title=remove_label on:click=move |_| {
                                                mine.update(|m| { if i < m.len() { m.remove(i); } });
                                                saved.set(false);
                                            }>{t("remove")}</button>
                                        </div>
                                        <div class="sv-perm-rights">
                                            {RIGHTS.iter().map(|(k, l)| {
                                                let k = *k;
                                                let on = right(&e.rights, k);
                                                view! {
                                                    <label class="sv-check sv-check-inline">
                                                        <input type="checkbox" prop:checked=on on:change=move |ev| {
                                                            let v = event_target_checked(&ev);
                                                            mine.update(|m| if let Some(x) = m.get_mut(i) { set_right(&mut x.rights, k, v) });
                                                            saved.set(false);
                                                        }/>
                                                        <span>{t(l)}</span>
                                                    </label>
                                                }
                                            }).collect_view()}
                                        </div>
                                    </li>
                                }
                            }).collect_view()}
                        </ul>
                        <div class="sv-perm-add">
                            <div class="sv-field">
                                <label for="sv-perm-kind">{t("perm.kind")}</label>
                                <select id="sv-perm-kind" on:change=move |ev| {
                                    add_kind.set(if event_target_value(&ev) == "group" { PrincipalKind::Group } else { PrincipalKind::User });
                                    add_name.set(String::new());
                                }>
                                    <option value="user" selected=move || add_kind.get() == PrincipalKind::User>{t("perm.user")}</option>
                                    <option value="group" selected=move || add_kind.get() == PrincipalKind::Group>{t("perm.group")}</option>
                                </select>
                            </div>
                            <div class="sv-field">
                                <label for="sv-perm-name">{t("perm.name")}</label>
                                <select id="sv-perm-name" on:change=move |ev| add_name.set(event_target_value(&ev))>
                                    {move || options().into_iter().map(|n| {
                                        let (n2, label) = (n.clone(), n.clone());
                                        view! { <option value=n selected=move || add_name.get() == n2>{label}</option> }
                                    }).collect_view()}
                                </select>
                            </div>
                            <button type="button" class="sv-button" disabled=move || options().is_empty() on:click=add>{t("perm.add")}</button>
                        </div>
                        {move || err.get().map(|e| err_note(&e, None))}
                        {move || saved.get().then(|| view! { <p class="sv-ok-line" role="status">{t("saved")}</p> })}
                        <div class="sv-foot">
                            <button type="button" class="sv-button sv-ghost" disabled=move || busy.get() on:click=move |_| load()>{t("reset")}</button>
                            <button type="button" class="sv-button sv-primary" disabled=move || busy.get() on:click=save>
                                {move || if busy.get() { t("saving") } else { t("save") }}
                            </button>
                        </div>
                    }
                    .into_any()
                }
            }}
        </section>
    }
}

/// The RTSP port the camera's streams use and where it comes from (read from the camera, set
/// by hand, or 554 until the plugin has read it).
fn rtsp_state(c: &Camera) -> String {
    match c.address.rtsp_port {
        Some(p) if c.rtsp_port_detected => format!("{p} · {}", t("cam.rtsp.detected")),
        Some(p) => format!("{p} · {}", t("cam.rtsp.manual")),
        None => format!("554 · {}", t("cam.rtsp.default")),
    }
}

#[component]
fn DetailsCard(cam: Camera) -> impl IntoView {
    let who = [cam.vendor.as_str(), cam.model.as_str()].into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join(" ");
    let a = &cam.address;
    let mut addr = format!("{} · HTTP {}", a.host, a.http_port);
    if let Some(p) = a.https_port {
        addr.push_str(&format!(" · HTTPS {p}"));
    }
    if let Some(p) = a.onvif_port {
        addr.push_str(&format!(" · ONVIF {p}"));
    }
    let rtsp = rtsp_state(&cam);
    view! {
        <details class="sv-card sv-fold-card">
            <summary class="sv-h3">{t("cam.details")}</summary>
            <dl class="sv-kv">
                {(!who.is_empty()).then(|| view! { <dt>{t("cam.model")}</dt><dd>{who}</dd> })}
                {(!cam.firmware.is_empty()).then(|| view! { <dt>{t("cam.firmware")}</dt><dd>{cam.firmware.clone()}</dd> })}
                <dt>{t("cam.address")}</dt><dd class="sv-wrap">{addr}</dd>
                <dt>{t("cam.rtsp")}</dt><dd class="sv-wrap">{rtsp}</dd>
                {cam.address.onvif_path.clone().map(|p| view! { <dt>{t("wiz.onvif_path")}</dt><dd class="sv-wrap">{p}</dd> })}
                <dt>{t("cam.control")}</dt><dd>{t(control_key(cam.control))}</dd>
                <dt>{t("cam.events_chosen")}</dt><dd>{t(choice_key(cam.events))}</dd>
                <dt>{t("cam.credentials")}</dt><dd>{if cam.credentials_set { t("yes") } else { t("no") }}</dd>
                {cam.tls_pin.clone().map(|p| view! { <dt>{t("cam.tls_pin")}</dt><dd class="sv-wrap sv-mono">{p}</dd> })}
            </dl>
            {(!cam.streams.is_empty()).then(|| view! {
                <ul class="sv-streams">
                    {cam.streams.iter().map(|s| view! { <li><span class="sv-stream-role">{t(role_key(s.role))}</span>" "<span class="sv-wrap">{crate::wizard::stream_text(s)}</span></li> }).collect_view()}
                </ul>
            })}
        </details>
    }
}

#[component]
fn RemoveCamera(id: u64, name: String) -> impl IntoView {
    let dlg: NodeRef<leptos::html::Dialog> = NodeRef::new();
    let busy = RwSignal::new(false);
    let err: RwSignal<Option<api::Err>> = RwSignal::new(None);
    let open = move |_| {
        err.set(None);
        if let Some(d) = dlg.get() {
            let _ = d.show_modal();
        }
    };
    let close = move || {
        if let Some(d) = dlg.get() {
            d.close();
        }
    };
    // what happens to its recordings: kept (browsable as a removed camera until they expire)
    // or deleted with it; nothing is preselected
    let keep: RwSignal<Option<bool>> = RwSignal::new(None);
    let confirm = move |_| {
        let Some(k) = keep.get_untracked() else { return };
        busy.set(true);
        err.set(None);
        leptos::task::spawn_local(async move {
            let what = if k { "keep" } else { "delete" };
            match api::send_empty("DELETE", &format!("{}/cameras/{id}?recordings={what}", api::BASE)).await {
                Ok(()) => {
                    // the page left meanwhile: nobody to take to the list
                    if let Some(Some(d)) = dlg.try_get_untracked() {
                        d.close();
                        crate::navigate(LIST);
                    }
                }
                Err(e) => err.set(Some(e)),
            }
            busy.set(false);
        });
    };
    let title = tf("cam.remove.title", &[("name", &name)]);
    view! {
        <div class="sv-danger-zone">
            <button type="button" class="sv-button sv-danger" on:click=open>{t("cam.remove")}</button>
        </div>
        <dialog node_ref=dlg class="sv-dialog" aria-labelledby="sv-remove-h">
            <h3 class="sv-h3" id="sv-remove-h">{title}</h3>
            <p>{t("cam.remove.text2")}</p>
            <fieldset class="sv-radios">
                <legend>{t("cam.remove.rec")}</legend>
                <label class="sv-radio">
                    <input type="radio" name="sv-remove-rec" value="keep" prop:checked=move || keep.get() == Some(true) on:change=move |_| keep.set(Some(true))/>
                    <span>
                        <span>{t("cam.remove.keep")}</span>
                        <span class="sv-help sv-block">{t("cam.remove.keep.help")}</span>
                    </span>
                </label>
                <label class="sv-radio">
                    <input type="radio" name="sv-remove-rec" value="delete" prop:checked=move || keep.get() == Some(false) on:change=move |_| keep.set(Some(false))/>
                    <span>
                        <span>{t("cam.remove.delete")}</span>
                        <span class="sv-help sv-block">{t("cam.remove.delete.help")}</span>
                    </span>
                </label>
            </fieldset>
            {move || err.get().map(|e| err_note(&e, None))}
            <div class="sv-foot">
                <button type="button" class="sv-button sv-ghost" autofocus on:click=move |_| close()>{t("cancel")}</button>
                <button type="button" class="sv-button sv-danger" disabled=move || busy.get() || keep.get().is_none() on:click=confirm>{t("cam.remove.do")}</button>
            </div>
        </dialog>
    }
}

// --- V2: the recording card (work package U) ----------------------------------------------------

/// One line from a camera's effective settings ("Recording: on events, 5 sec before, 5 sec
/// after, kept 30 days").
pub fn record_summary(s: &Settings) -> String {
    use rynas_api_types::surveillance::RecordMode;
    let keep = if s.keep_days == 0 { t("rec.keep.none").to_string() } else { tf("rec.keep.days", &[("days", &unit(f64::from(s.keep_days), "day"))]) };
    match s.record_mode {
        RecordMode::Events => tf(
            "rec.sum.events",
            &[("pre", &unit(f64::from(s.pre_s), "second")), ("post", &unit(f64::from(s.post_s), "second")), ("keep", &keep)],
        ),
        RecordMode::Continuous => tf("rec.sum.continuous", &[("keep", &keep)]),
        RecordMode::Off => t("rec.sum.off").to_string(),
    }
}

/// The camera's recording: the summary of its settings, what the recorder does now, why it
/// cannot record, the manual Record button (`live`) and its clips in Events (`playback`).
#[component]
fn RecordingCard(
    id: u64,
    effective: Settings,
    health: RwSignal<Option<Result<CameraHealth, api::Err>>>,
    rights: RwSignal<CameraRights>,
    enabled: bool,
    refresh: Callback<()>,
) -> impl IntoView {
    let rec = Memo::new(move |_| health.with(|h| h.as_ref().and_then(|h| h.as_ref().ok()).map(|h| h.recording.clone())));
    let manual = Signal::derive(move || rec.with(|r| r.as_ref().and_then(|r| r.manual.clone())));
    let open: RwSignal<Option<u64>> = RwSignal::new(None);
    let summary = record_summary(&effective);
    view! {
        <section class="sv-card" aria-labelledby="sv-rec-h">
            <h3 class="sv-h3" id="sv-rec-h">
                {t("rec.title")}
                {move || rec.with(|r| r.as_ref().and_then(crate::cameras::recording_now)).map(crate::cameras::recording_badge)}
            </h3>
            <p class="sv-rec-summary">{summary}</p>
            {move || rec.get().map(|r| {
                use rynas_api_types::surveillance::RecorderState;
                let line = match r.state {
                    // a manual recording says so below, with its time
                    _ if r.manual.is_some() => None,
                    RecorderState::Recording => Some(match r.since_ms { Some(ms) => tf("rec.now.since", &[("time", &clock(ms))]), None => t("rec.badge").to_string() }),
                    RecorderState::PostRoll => Some(t("rec.now.post").to_string()),
                    RecorderState::Idle => Some(match r.last_end_ms { Some(ms) => tf("rec.now.last", &[("time", &ago(ms))]), None => t("rec.now.idle").to_string() }),
                };
                view! {
                    {line.map(|l| view! { <p class="sv-help">{l}</p> })}
                    {r.error.map(|e| view! {
                        <div class="sv-error">
                            <p class="sv-error-text">{t(cam_err_key(e.code))}" · "<span class="sv-detail">{when(e.at_ms)}</span></p>
                            {tech_details(e.message.clone())}
                        </div>
                    })}
                }
            })}
            <Show when=move || enabled && rights.get().live>
                <crate::cameras::RecordControl id=id manual=manual open=open on_done=refresh/>
            </Show>
            <Show when=move || rights.get().playback>
                <p class="sv-rec-link">{link(crate::events::events_href(Some(id)), "sv-crumb", t("rec.see_events"))}</p>
            </Show>
        </section>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_setting_has_a_field_and_back() {
        let s = obj(&Settings::default());
        for f in FIELDS {
            let v = s.get(f.name).unwrap_or_else(|| panic!("{}", f.name));
            let text = to_text(f, v);
            if !matches!(f.kind, Kind::Gigabytes) {
                assert_eq!(&from_text(f, &text).unwrap(), v, "{}", f.name);
            }
        }
        assert_eq!(s.len(), FIELDS.len(), "a setting without a field");
        let gb = FIELDS.iter().find(|f| f.name == "quota_bytes").unwrap();
        assert_eq!(from_text(gb, "1.5"), Ok(Value::from(1_500_000_000u64)));
        assert_eq!(from_text(gb, "2,5"), Ok(Value::from(2_500_000_000u64)));
        let pre = FIELDS.iter().find(|f| f.name == "pre_s").unwrap();
        assert!(from_text(pre, "31").is_err() && from_text(pre, "-1").is_err());
    }

    #[test]
    fn overrides_read_back() {
        let m: Map<String, Value> = [("pre_s".to_string(), Value::from(10)), ("record_mode".to_string(), Value::from("continuous"))].into_iter().collect();
        let o: SettingsOverride = serde_json::from_value(Value::Object(m)).unwrap();
        assert_eq!(o.pre_s, Some(10));
        assert_eq!(o.record_mode, Some(rynas_api_types::surveillance::RecordMode::Continuous));
        let audio = FIELDS.iter().find(|f| f.name == "audio").unwrap();
        assert_eq!(from_text(audio, "true"), Ok(Value::Bool(true)));
    }
}
