//! Add a camera (`/surveillance/cameras/add`), on one screen: find it (a network search or a
//! typed address) → its user name and password → test (rynasd's `cameras/test`: a probe with
//! the credentials used once, nothing stored) → choose the streams and the event source, with
//! the recommendation → save (`POST cameras`, then the credentials to rynasd's sealed store with
//! `PUT surveillance/cameras/{id}/secret`) → the camera's page, where the walk test checks the
//! events live. The password lives only in this view's signal and leaves it only towards
//! rynasd; it is never shown back.

use leptos::prelude::*;
use rynas_api_types::surveillance::{
    Camera, CameraAddress, CameraCreated, CameraDriver, CameraInput, CameraSecretInput, CameraSecretState, CameraTestRequest, DiscoveredCamera,
    DiscoveryRequest, DiscoveryResult, EventDriver, EventSourceChoice, ProbeResult, ProbedIdentity, StreamInfo, StreamRole, VideoCodec, is_factory_name,
};

use crate::api;
use crate::cameras::{LIST, cam_err_key, camera_href, choice_key, driver_key, err_note, kind_key, link, tech_details};
use crate::i18n::{dur, num, t, tf};

/// A port typed in a field: empty is `None`, anything else must be 1–65535.
pub fn port(s: &str) -> Result<Option<u16>, &'static str> {
    let s = s.trim();
    if s.is_empty() {
        return Ok(None);
    }
    match s.parse::<u16>() {
        Ok(0) | Err(_) => Err("wiz.err.port"),
        Ok(p) => Ok(Some(p)),
    }
}

/// The host as typed, without a scheme, a path or a port the user pasted along.
pub fn clean_host(s: &str) -> String {
    let s = s.trim();
    let s = s.split_once("://").map(|(_, r)| r).unwrap_or(s);
    let s = s.split('/').next().unwrap_or(s);
    // an IPv6 address in brackets keeps its colons
    if let Some(r) = s.strip_prefix('[') {
        return r.split(']').next().unwrap_or(r).to_string();
    }
    if s.matches(':').count() == 1 { s.split(':').next().unwrap_or(s).to_string() } else { s.to_string() }
}

/// Longest camera name (Frigate's wizard has the same limit: `cameraWizard.step1.errors.nameLength`).
pub const NAME_MAX: usize = 64;

/// The name the wizard proposes: the one set on the camera (as discovery found it, else as the
/// probe read it), then its model, then the address. Factory names ("IPCam", "IP CAMERA", the
/// vendor or model itself) are skipped ([`is_factory_name`]); a name too long is cut.
pub fn proposed_name(discovered: &str, id: &ProbedIdentity, host: &str) -> String {
    let named = [discovered, id.name.as_str()].into_iter().map(str::trim).find(|n| !is_factory_name(n, &id.vendor, &id.model));
    let n = named.or_else(|| Some(id.model.trim()).filter(|m| !m.is_empty())).unwrap_or(host.trim());
    n.chars().take(NAME_MAX).collect()
}

/// A camera name: not empty, at most [`NAME_MAX`] characters, not one of `taken` (case ignored).
pub fn check_name(name: &str, taken: &[String]) -> Result<(), &'static str> {
    let n = name.trim();
    if n.is_empty() {
        return Err("wiz.err.name");
    }
    if n.chars().count() > NAME_MAX {
        return Err("wiz.err.name_long");
    }
    if taken.iter().any(|t| t.trim().to_lowercase() == n.to_lowercase()) {
        return Err("wiz.err.name_taken");
    }
    Ok(())
}

/// The text of a stream in a choice ("/videoMain · H.264 · 1280×720 · 25 fps").
pub fn stream_text(s: &StreamInfo) -> String {
    let mut parts = vec![s.url_path.clone()];
    match s.codec {
        VideoCodec::H264 => parts.push("H.264".into()),
        VideoCodec::H265 => parts.push("H.265".into()),
        VideoCodec::Mjpeg => parts.push("MJPEG".into()),
        VideoCodec::Unknown => {}
    }
    if let (Some(w), Some(h)) = (s.width, s.height) {
        parts.push(format!("{w}×{h}"));
    }
    if let Some(f) = s.fps {
        parts.push(tf("fps", &[("n", &num(f as f64))]));
    }
    // the bandwidth too, as Frigate's add wizard shows it per stream
    // (web/public/locales/en/views/settings.json, cameraWizard.step4.estimatedBandwidth)
    if let Some(b) = s.bitrate {
        parts.push(crate::i18n::bitrate(b));
    }
    parts.join(" · ")
}

/// The choice an event driver belongs to, for the radio list.
fn choices_of(p: &ProbeResult) -> Vec<(EventSourceChoice, String)> {
    let mut v = vec![(EventSourceChoice::Auto, tf("wiz.src.auto", &[("src", t(driver_key(p.recommended)))]))];
    for o in &p.event_sources {
        let c = o.driver.choice();
        if v.iter().any(|(x, _)| *x == c) {
            continue;
        }
        let kinds = o.kinds.iter().map(|k| t(kind_key(*k))).collect::<Vec<_>>().join(", ");
        let text = if kinds.is_empty() { t(choice_key(c)).to_string() } else { tf("wiz.src.kinds", &[("src", t(choice_key(c))), ("kinds", &kinds)]) };
        v.push((c, text));
    }
    v.push((EventSourceChoice::None, t("src.none").to_string()));
    v
}

#[component]
pub fn AddWizard() -> impl IntoView {
    // 1. where
    let host = RwSignal::new(String::new());
    let http_port = RwSignal::new("80".to_string());
    let onvif_port = RwSignal::new(String::new());
    let onvif_path = RwSignal::new(String::new());
    let rtsp_port = RwSignal::new(String::new());
    let https_port = RwSignal::new(String::new());
    let found: RwSignal<Option<Result<DiscoveryResult, api::Err>>> = RwSignal::new(None);
    let scanning = RwSignal::new(false);
    let picked_name = RwSignal::new(String::new());
    // 2. sign in
    let user = RwSignal::new(String::new());
    let pass = RwSignal::new(String::new());
    let probe: RwSignal<Option<Result<ProbeResult, api::Err>>> = RwSignal::new(None);
    let testing = RwSignal::new(false);
    let tried = RwSignal::new(false);
    // 3. choose
    let name = RwSignal::new(String::new());
    let main_ix = RwSignal::new(0usize);
    let sub_ix: RwSignal<Option<usize>> = RwSignal::new(None);
    let events = RwSignal::new(EventSourceChoice::Auto);
    let enabled = RwSignal::new(true);
    let saving = RwSignal::new(false);
    let save_err: RwSignal<Option<api::Err>> = RwSignal::new(None);
    // saved, but the credentials did not reach rynasd: the camera's page sets them
    let half_saved: RwSignal<Option<(u64, api::Err)>> = RwSignal::new(None);
    // the camera once it was added
    let made: RwSignal<Option<u64>> = RwSignal::new(None);
    on_cleanup(move || {
        let _ = pass.try_set(String::new());
    });
    // names already used (a second "Door" would be ambiguous in lists and alerts)
    let taken: RwSignal<Vec<String>> = RwSignal::new(Vec::new());
    leptos::task::spawn_local(async move {
        if let Ok(l) = api::sv_get::<rynas_api_types::surveillance::CameraList>("/cameras").await {
            taken.set(l.cameras.into_iter().map(|c| c.name).collect());
        }
    });

    let address = move || -> Result<CameraAddress, &'static str> {
        let h = clean_host(&host.get_untracked());
        if h.is_empty() {
            return Err("wiz.err.host");
        }
        let hp = port(&http_port.get_untracked()).map_err(|_| "wiz.err.port")?.unwrap_or(80);
        Ok(CameraAddress {
            host: h,
            http_port: hp,
            https_port: port(&https_port.get_untracked()).map_err(|_| "wiz.err.port")?,
            onvif_port: port(&onvif_port.get_untracked()).map_err(|_| "wiz.err.port")?,
            onvif_path: Some(onvif_path.get_untracked().trim().to_string()).filter(|p| !p.is_empty()),
            rtsp_port: port(&rtsp_port.get_untracked()).map_err(|_| "wiz.err.port")?,
        })
    };
    let field_err: RwSignal<Option<&'static str>> = RwSignal::new(None);
    // anything typed after a test makes the test stale, also one still running
    let typed = StoredValue::new(0u32);
    let changed = move || {
        typed.update_value(|n| *n += 1);
        if probe.get_untracked().is_some() {
            probe.set(None);
        }
        half_saved.set(None);
        save_err.set(None);
    };

    let scan = move |_| {
        scanning.set(true);
        found.set(None);
        leptos::task::spawn_local(async move {
            let r = api::send::<_, DiscoveryResult>("POST", &format!("{}/discovery", api::RYNASD), Some(&DiscoveryRequest { timeout_ms: 3000, ..Default::default() })).await;
            found.set(Some(r));
            scanning.set(false);
        });
    };
    let pick = move |d: DiscoveredCamera| {
        host.set(d.host.clone());
        onvif_port.set(d.onvif_port.map(|p| p.to_string()).unwrap_or_default());
        onvif_path.set(d.onvif_path.clone().unwrap_or_default());
        // the name set on the camera; its model only comes after the probe's name (`proposed_name`)
        picked_name.set(d.name.clone());
        changed();
        if let Some(e) = web_sys::window().and_then(|w| w.document()).and_then(|d| d.get_element_by_id("sv-wiz-user")) {
            use wasm_bindgen::JsCast;
            if let Ok(e) = e.dyn_into::<web_sys::HtmlElement>() {
                let _ = e.focus();
            }
        }
    };

    let test = move || {
        let a = match address() {
            Ok(a) => a,
            Err(k) => {
                field_err.set(Some(k));
                return;
            }
        };
        field_err.set(None);
        testing.set(true);
        tried.set(true);
        probe.set(None);
        let u = user.get_untracked();
        let credentials = (!u.trim().is_empty()).then(|| CameraSecretInput { username: u.trim().to_string(), password: pass.get_untracked() });
        let body = CameraTestRequest { address: a, control: None, credentials, camera_id: None };
        let at = typed.get_value();
        leptos::task::spawn_local(async move {
            let r = api::send::<_, ProbeResult>("POST", &format!("{}/cameras/test", api::RYNASD), Some(&body)).await;
            match typed.try_get_value() {
                // the page is gone
                None => return,
                // another address or password was typed meanwhile
                Some(n) if n != at => {
                    testing.set(false);
                    return;
                }
                Some(_) => {}
            }
            if let Ok(p) = &r {
                let main = p.streams.iter().position(|s| s.role == StreamRole::Main).unwrap_or(0);
                main_ix.set(main);
                sub_ix.set(p.streams.iter().position(|s| s.role == StreamRole::Sub).filter(|i| *i != main));
                events.set(EventSourceChoice::Auto);
                if name.get_untracked().trim().is_empty() {
                    name.set(proposed_name(&picked_name.get_untracked(), &p.identity, &clean_host(&host.get_untracked())));
                }
            }
            probe.set(Some(r));
            testing.set(false);
        });
    };

    let save = move || {
        let Some(Ok(p)) = probe.get_untracked() else { return };
        let Ok(a) = address() else { return };
        if let Err(k) = check_name(&name.get_untracked(), &taken.get_untracked()) {
            field_err.set(Some(k));
            return;
        }
        field_err.set(None);
        let mut streams = Vec::new();
        if let Some(s) = p.streams.get(main_ix.get_untracked()) {
            streams.push(StreamInfo { role: StreamRole::Main, ..s.clone() });
        }
        if let Some(s) = sub_ix.get_untracked().and_then(|i| p.streams.get(i)) {
            streams.push(StreamInfo { role: StreamRole::Sub, ..s.clone() });
        }
        let input = CameraInput {
            name: name.get_untracked().trim().to_string(),
            enabled: enabled.get_untracked(),
            address: a,
            control: p.drivers.first().copied().unwrap_or(CameraDriver::None),
            events: events.get_untracked(),
            streams,
            overrides: Default::default(),
            probed: Some(p.identity.clone()),
            // on by default (the plugin's own default)
            auto_restart: None,
        };
        let u = user.get_untracked().trim().to_string();
        let password = pass.get_untracked();
        // added before without its password: the same camera again, never a second one
        let before = made.get_untracked();
        saving.set(true);
        save_err.set(None);
        half_saved.set(None);
        leptos::task::spawn_local(async move {
            let r = match before {
                Some(id) => api::send::<_, Camera>("PUT", &format!("{}/cameras/{id}", api::BASE), Some(&input)).await.map(|c| c.id),
                None => api::send::<_, CameraCreated>("POST", &format!("{}/cameras", api::BASE), Some(&input)).await.map(|c| c.id),
            };
            match r {
                Err(e) => save_err.set(Some(e)),
                Ok(id) => {
                    made.set(Some(id));
                    let mut ok = true;
                    if !u.is_empty() {
                        let body = CameraSecretInput { username: u, password };
                        if let Err(e) = api::send::<_, CameraSecretState>("PUT", &format!("{}/cameras/{id}/secret", api::RYNASD), Some(&body)).await {
                            half_saved.set(Some((id, e)));
                            ok = false;
                        }
                    }
                    // not from another page the user went to meanwhile
                    if ok && pass.try_set(String::new()).is_none() {
                        crate::navigate(&format!("{}?added=1", camera_href(id)));
                    }
                }
            }
            saving.set(false);
        });
    };

    let text_field = move |id: &'static str, label: &'static str, sig: RwSignal<String>, kind: &'static str, auto: &'static str, help: Option<&'static str>| {
        let help_id = format!("{id}-help");
        view! {
            <div class="sv-field">
                <label for=id>{t(label)}</label>
                <input
                    id=id
                    type=kind
                    autocomplete=auto
                    inputmode=if kind == "number" { "numeric" } else { "text" }
                    aria-describedby=help.map(|_| help_id.clone())
                    prop:value=move || sig.get()
                    on:input=move |ev| {
                        sig.set(event_target_value(&ev));
                        // the name is not sent to the camera: it leaves the test standing
                        if id == "sv-wiz-name" { save_err.set(None) } else { changed() }
                    }
                />
                {help.map(|h| view! { <p class="sv-help" id=help_id>{t(h)}</p> })}
            </div>
        }
    };

    view! {
        <div class="sv-page-head">
            {link(LIST.to_string(), "sv-crumb", view! { <span aria-hidden="true">"← "</span>{t("nav.cameras")} })}
            <h1 class="sv-title sv-sub-title">{t("wiz.title")}</h1>
        </div>
        <form class="sv-wizard" on:submit=move |ev: leptos::ev::SubmitEvent| {
            ev.prevent_default();
            if matches!(probe.get_untracked(), Some(Ok(ref p)) if p.reachable && p.auth_ok) { save() } else { test() }
        }>
            <section class="sv-card" aria-labelledby="sv-wiz-1">
                <h3 class="sv-h3" id="sv-wiz-1"><span class="sv-step">"1"</span>{t("wiz.find")}</h3>
                <p class="sv-help">{t("wiz.find.text")}</p>
                <div class="sv-row">
                    <button type="button" class="sv-button" on:click=scan disabled=move || scanning.get()>
                        {move || if scanning.get() { t("wiz.scanning") } else { t("wiz.scan") }}
                    </button>
                </div>
                {move || found.get().map(|r| match r {
                    Err(e) => err_note(&e, None),
                    Ok(d) if d.cameras.is_empty() => view! {
                        <p class="sv-note">{t("wiz.found.none")}</p>
                        {tech_details(d.errors.join("\n"))}
                    }.into_any(),
                    Ok(d) => view! {
                        <ul class="sv-found" aria-label=t("wiz.found")>
                            {d.cameras.into_iter().map(|c| {
                                let title = [c.name.clone(), c.hardware.clone()].into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join(" · ");
                                let title = if title.is_empty() { c.host.clone() } else { title };
                                let addr = match c.onvif_port { Some(p) => format!("{}:{p}", c.host), None => c.host.clone() };
                                let via = if c.via == rynas_api_types::surveillance::DiscoveryVia::Unicast { Some(t("wiz.via.unicast")) } else { None };
                                match c.camera_id {
                                    Some(id) => view! {
                                        <li class="sv-found-item sv-found-added">
                                            <span class="sv-found-title">{title}</span>
                                            <span class="sv-found-addr">{addr}</span>
                                            {link(camera_href(id), "sv-found-link", t("wiz.found.added"))}
                                        </li>
                                    }.into_any(),
                                    None => {
                                        let c2 = c.clone();
                                        let selected = move || host.get().trim() == c2.host;
                                        let aria = tf("wiz.found.use", &[("name", &title)]);
                                        view! {
                                            <li class="sv-found-item" class:sv-picked=selected>
                                                <button type="button" class="sv-found-btn" aria-label=aria on:click=move |_| pick(c.clone())>
                                                    <span class="sv-found-title">{title.clone()}</span>
                                                    <span class="sv-found-addr">{addr}</span>
                                                    {via.map(|v| view! { <span class="sv-chip">{v}</span> })}
                                                </button>
                                            </li>
                                        }.into_any()
                                    }
                                }
                            }).collect_view()}
                        </ul>
                        {tech_details(d.errors.join("\n"))}
                    }.into_any(),
                })}
                <div class="sv-fields">
                    {text_field("sv-wiz-host", "wiz.host", host, "text", "off", Some("wiz.host.help"))}
                    {text_field("sv-wiz-http", "wiz.http_port", http_port, "number", "off", None)}
                </div>
                <details class="sv-fold">
                    <summary>{t("wiz.more_ports")}</summary>
                    <div class="sv-fields">
                        {text_field("sv-wiz-onvif", "wiz.onvif_port", onvif_port, "number", "off", Some("wiz.onvif_port.help"))}
                        {text_field("sv-wiz-onvif-path", "wiz.onvif_path", onvif_path, "text", "off", Some("wiz.onvif_path.help"))}
                        {text_field("sv-wiz-rtsp", "wiz.rtsp_port", rtsp_port, "number", "off", Some("wiz.rtsp_port.help"))}
                        {text_field("sv-wiz-https", "wiz.https_port", https_port, "number", "off", Some("wiz.https_port.help"))}
                    </div>
                </details>
            </section>

            <section class="sv-card" aria-labelledby="sv-wiz-2">
                <h3 class="sv-h3" id="sv-wiz-2"><span class="sv-step">"2"</span>{t("wiz.signin")}</h3>
                <p class="sv-help">{t("wiz.signin.text")}</p>
                <div class="sv-fields">
                    {text_field("sv-wiz-user", "wiz.user", user, "text", "off", Some("wiz.user.help"))}
                    {text_field("sv-wiz-pass", "wiz.pass", pass, "password", "new-password", None)}
                </div>
                {move || field_err.get().map(|k| view! { <p class="sv-form-error" role="alert">{t(k)}</p> })}
                <div class="sv-row">
                    <button type="button" class="sv-button" class:sv-primary=move || !matches!(probe.get(), Some(Ok(ref p)) if p.auth_ok) on:click=move |_| test() disabled=move || testing.get()>
                        {move || if testing.get() { t("wiz.testing") } else { t("wiz.test") }}
                    </button>
                </div>
                <div aria-live="polite">
                    {move || probe.get().map(|r| match r {
                        Err(e) => err_note(&e, None),
                        Ok(p) => probe_view(&p),
                    })}
                </div>
            </section>

            {move || match probe.get() {
                Some(Ok(p)) if p.reachable && p.auth_ok => {
                    let streams = p.streams.clone();
                    let streams2 = p.streams.clone();
                    let choices = choices_of(&p);
                    view! {
                        <section class="sv-card" aria-labelledby="sv-wiz-3">
                            <h3 class="sv-h3" id="sv-wiz-3"><span class="sv-step">"3"</span>{t("wiz.choose")}</h3>
                            <div class="sv-fields">
                                {text_field("sv-wiz-name", "wiz.name", name, "text", "off", None)}
                            </div>
                            {if streams.is_empty() {
                                view! { <p class="sv-note">{t("wiz.no_streams")}</p> }.into_any()
                            } else {
                                view! {
                                    <div class="sv-fields">
                                        <div class="sv-field">
                                            <label for="sv-wiz-main">{t("wiz.main")}</label>
                                            <select id="sv-wiz-main" aria-describedby="sv-wiz-main-help" on:change=move |ev| main_ix.set(event_target_value(&ev).parse().unwrap_or(0))>
                                                {streams.iter().enumerate().map(|(i, s)| view! {
                                                    <option value=i.to_string() selected=move || main_ix.get() == i>{stream_text(s)}</option>
                                                }).collect_view()}
                                            </select>
                                            <p class="sv-help" id="sv-wiz-main-help">{t("wiz.main.help")}</p>
                                            {
                                                let h265 = streams.iter().map(|s| s.codec == VideoCodec::H265).collect::<Vec<_>>();
                                                move || h265.get(main_ix.get()).copied().unwrap_or(false).then(|| view! { <p class="sv-help sv-warn-text">{t("wiz.h265")}</p> })
                                            }
                                        </div>
                                        <div class="sv-field">
                                            <label for="sv-wiz-sub">{t("wiz.sub")}</label>
                                            <select id="sv-wiz-sub" aria-describedby="sv-wiz-sub-help" on:change=move |ev| sub_ix.set(event_target_value(&ev).parse().ok())>
                                                <option value="" selected=move || sub_ix.get().is_none()>{t("wiz.sub.none")}</option>
                                                {streams2.iter().enumerate().map(|(i, s)| view! {
                                                    <option value=i.to_string() selected=move || sub_ix.get() == Some(i)>{stream_text(s)}</option>
                                                }).collect_view()}
                                            </select>
                                            <p class="sv-help" id="sv-wiz-sub-help">{t("wiz.sub.help")}</p>
                                        </div>
                                    </div>
                                }.into_any()
                            }}
                            <fieldset class="sv-radios">
                                <legend>{t("wiz.events")}</legend>
                                {choices.into_iter().map(|(c, text)| view! {
                                    <label class="sv-radio">
                                        <input type="radio" name="sv-wiz-src" prop:checked=move || events.get() == c on:change=move |_| events.set(c)/>
                                        <span>{text}</span>
                                    </label>
                                }).collect_view()}
                                {(p.recommended == EventDriver::None || p.event_sources.is_empty()).then(|| view! { <p class="sv-help sv-warn-text">{t("wiz.no_events")}</p> })}
                            </fieldset>
                            <label class="sv-check">
                                <input type="checkbox" prop:checked=move || enabled.get() on:change=move |ev| enabled.set(event_target_checked(&ev))/>
                                <span>{t("wiz.enable")}</span>
                            </label>
                            <p class="sv-help">{t("wiz.after")}</p>
                            {move || save_err.get().map(|e| err_note(&e, None))}
                            {move || half_saved.get().map(|(id, e)| view! {
                                <div class="sv-error" role="alert">
                                    <p class="sv-error-text">{t("wiz.half_saved")}</p>
                                    <p class="sv-detail">{t(e.key())}</p>
                                    {link(camera_href(id), "sv-button", t("wiz.open_camera"))}
                                </div>
                            })}
                            <div class="sv-foot">
                                {link(LIST.to_string(), "sv-button sv-ghost", t("cancel"))}
                                <button type="submit" class="sv-button sv-primary" disabled=move || saving.get()>
                                    {move || if saving.get() { t("saving") } else { t("wiz.save") }}
                                </button>
                            </div>
                        </section>
                    }.into_any()
                }
                _ => view! {
                    <div class="sv-foot">
                        {link(LIST.to_string(), "sv-button sv-ghost", t("cancel"))}
                    </div>
                }.into_any(),
            }}
        </form>
        {move || (!tried.get()).then(|| view! { <p class="sv-help sv-tip">{t("wiz.tip")}</p> })}
    }
}

/// What a test found: reachable, signed in, what the camera is and offers, the findings.
pub fn probe_view(p: &ProbeResult) -> AnyView {
    if !p.reachable || !p.auth_ok {
        let key = match &p.error {
            Some(e) => cam_err_key(e.code),
            None if !p.reachable => "camerr.unreachable",
            None => "camerr.bad_credentials",
        };
        let detail = p.error.as_ref().map(|e| e.message.clone()).unwrap_or_default();
        return view! {
            <div class="sv-error" role="alert">
                <p class="sv-error-text">{t(key)}</p>
                {tech_details(detail)}
            </div>
        }
        .into_any();
    }
    let who = [p.identity.vendor.as_str(), p.identity.model.as_str()].into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join(" ");
    let fw = (!p.identity.firmware.is_empty()).then(|| tf("wiz.firmware", &[("v", &p.identity.firmware)]));
    let drivers = p.drivers.iter().filter(|d| **d != CameraDriver::None).map(|d| t(crate::camera_page::control_key(*d))).collect::<Vec<_>>().join(", ");
    let offset = p.clock_offset_ms.map(|ms| tf("wiz.clock", &[("v", &dur(ms as f64 / 1000.0))]));
    view! {
        <div class="sv-ok-box" role="status">
            <p class="sv-ok-title"><span aria-hidden="true">"✓ "</span>{t("wiz.test_ok")}</p>
            <dl class="sv-kv">
                {(!who.is_empty()).then(|| view! { <dt>{t("cam.model")}</dt><dd>{who}{fw.map(|f| view! { " " <span class="sv-detail">{f}</span> })}</dd> })}
                {(!drivers.is_empty()).then(|| view! { <dt>{t("wiz.protocols")}</dt><dd>{drivers}</dd> })}
                <dt>{t("wiz.streams_found")}</dt><dd>{num(p.streams.len() as f64)}</dd>
                <dt>{t("wiz.snapshot")}</dt><dd>{if p.snapshot { t("yes") } else { t("no") }}</dd>
                {offset.map(|o| view! { <dt>{t("cam.clock")}</dt><dd>{o}</dd> })}
            </dl>
            {crate::camera_page::findings_view(&p.findings, false)}
        </div>
    }
    .into_any()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ports_and_hosts() {
        assert_eq!(port(""), Ok(None));
        assert_eq!(port(" 888 "), Ok(Some(888)));
        assert!(port("0").is_err() && port("70000").is_err() && port("x").is_err());
        assert_eq!(clean_host(" http://192.0.2.10:8080/onvif "), "192.0.2.10");
        assert_eq!(clean_host("cam-1.lan"), "cam-1.lan");
        assert_eq!(clean_host("[fe80::1]:80"), "fe80::1");
        assert_eq!(clean_host("fe80::1"), "fe80::1");
        let taken = vec!["Door".to_string()];
        assert_eq!(check_name(" ", &taken), Err("wiz.err.name"));
        assert_eq!(check_name("door ", &taken), Err("wiz.err.name_taken"));
        assert_eq!(check_name(&"x".repeat(65), &taken), Err("wiz.err.name_long"));
        assert_eq!(check_name("Garden", &taken), Ok(()));
    }

    #[test]
    fn the_proposed_name_is_the_cameras_own() {
        let id = |name: &str, model: &str| ProbedIdentity { vendor: "Foscam".into(), model: model.into(), firmware: String::new(), name: name.into() };
        assert_eq!(proposed_name("", &id("Front door", "FI9831W"), "192.0.2.10"), "Front door");
        assert_eq!(proposed_name(" Gate ", &id("Front door", "FI9831W"), "192.0.2.10"), "Gate", "discovery's name first");
        // factory names (discovery's are not filtered by the plugin) fall through to the model
        assert_eq!(proposed_name("IPCAM", &id("", "FI9831W"), "192.0.2.10"), "FI9831W");
        assert_eq!(proposed_name("IP CAMERA", &id("", "TVIP11561"), "192.0.2.10"), "TVIP11561");
        assert_eq!(proposed_name("FI9831W", &id("", "FI9831W"), "h"), "FI9831W");
        assert_eq!(proposed_name("", &id("", ""), " cam.lan "), "cam.lan");
        assert_eq!(proposed_name(&"x".repeat(80), &id("", ""), "h").chars().count(), NAME_MAX);
    }
}
