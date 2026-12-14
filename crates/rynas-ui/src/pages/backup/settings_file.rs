//! B2: the settings file (`.rynasbak`, docs/backup/plan.md "B2 API"), from the Backup page
//! header and from System › Configuration.
//!
//! - Export: the configuration as a file; with a passphrase the secrets (sign-in codes) go in
//!   too, and the NAS asks for a recent sign-in first (`reauth_required`: the password, and the
//!   code when two-step sign-in is on, then the download again).
//! - Import: the file is uploaded (`POST /api/v1/backup/config/import`, kept one hour), then
//!   shown by setting group ([`super::config_restore::archive_view`]); the chosen groups become
//!   pending changes (`POST …/import/{id}`), applied by the user. An upload left without an
//!   import is removed when the dialog closes.

use leptos::prelude::*;
use leptos::task::spawn_local;
use rynas_api_types::backup::{CONFIG_UPLOAD_MAX, ConfigExportRequest, ConfigRestoreResult, ConfigUpload};
use rynas_api_types::{CSRF_HEADER, ReauthRequest, error_codes};
use serde::Deserialize;
use wasm_bindgen::{JsCast, JsValue};
use wasm_bindgen_futures::JsFuture;

use super::config_restore::{Selection, archive_view, result_view};
use crate::api::{self, ApiErr};
use crate::form::{In, SaveBar, save_bar_with, segmented, switch, text_field};
use crate::i18n::{self, t, tf, tr};
use crate::icons::{self, Icon};
use crate::toast::toast;
use crate::ui::{self, DlgKind, Tone};

const EXPORT: &str = "/api/v1/backup/config/export";
const IMPORT: &str = "/api/v1/backup/config/import";
const MODES: &[(&str, &str)] = &[("export", "bk.sf.export"), ("import", "bk.sf.import")];

/// The header button that opens the dialog.
pub fn button(open: RwSignal<bool>) -> AnyView {
    view! {
        <button class="btn ghost" on:click=move |_| open.set(true)>
            <Icon icon=icons::FILE_TEXT size=16 /><span class="btn-label">{tr("bk.sf.title")}</span>
        </button>
    }
    .into_any()
}

#[derive(Deserialize, Default)]
struct WireError {
    #[serde(default)]
    code: String,
    #[serde(default)]
    message: String,
    #[serde(default)]
    field: Option<String>,
}

/// A request whose body is not JSON, or whose answer is a file: the CSRF token, and an error
/// answer read the way [`api`] reads it. Uploads and downloads may take their time: no limit.
async fn raw(url: &str, body: &JsValue, content_type: &str) -> Result<web_sys::Response, ApiErr> {
    let init = web_sys::RequestInit::new();
    init.set_method("POST");
    let headers = web_sys::Headers::new().map_err(|_| ApiErr::Network)?;
    let _ = headers.set("Content-Type", content_type);
    if let Some(token) = crate::auth::csrf_token() {
        let _ = headers.set(CSRF_HEADER, &token);
    }
    init.set_headers(&headers);
    init.set_body(body);
    let resp: web_sys::Response = JsFuture::from(window().fetch_with_str_and_init(url, &init)).await.map_err(|_| ApiErr::Network)?.unchecked_into();
    if resp.ok() {
        return Ok(resp);
    }
    let status = resp.status();
    let text = match resp.text() {
        Ok(p) => JsFuture::from(p).await.ok().and_then(|v| v.as_string()).unwrap_or_default(),
        Err(_) => String::new(),
    };
    let e: WireError = api::decode(&text).unwrap_or_default();
    if status == 401 {
        crate::auth::session_lost();
    }
    Err(ApiErr::Http { status, code: e.code, retry_after: None, message: e.message, field: e.field, remember_days: None })
}

/// The file name the NAS gives the download (`Content-Disposition`), else a default.
fn file_name(resp: &web_sys::Response) -> String {
    let cd = resp.headers().get("Content-Disposition").ok().flatten().unwrap_or_default();
    cd.split(';')
        .filter_map(|p| p.trim().strip_prefix("filename="))
        .map(|f| f.trim_matches('"').to_string())
        .find(|f| !f.is_empty() && !f.contains('/'))
        .unwrap_or_else(|| "rynas-settings.rynasbak".to_string())
}

/// The settings file dialog: export or import.
pub fn settings_file_dialog(close: Callback<()>) -> AnyView {
    let mode = RwSignal::new("export".to_string());
    let busy = RwSignal::new(false);
    let error = RwSignal::new(None::<String>);
    // export
    let with_secrets = RwSignal::new(false);
    let pass = RwSignal::new(String::new());
    let pass2 = RwSignal::new(String::new());
    let reauth = RwSignal::new(false);
    let password = RwSignal::new(String::new());
    let totp = RwSignal::new(String::new());
    // import
    let upload = RwSignal::new(None::<ConfigUpload>);
    let file_label = RwSignal::new(None::<String>);
    let sel = Selection::none();
    let import_pass = RwSignal::new(String::new());
    let pass_err = RwSignal::new(None::<String>);
    let result = RwSignal::new(None::<ConfigRestoreResult>);
    on_cleanup(move || {
        let _ = pass.try_set(String::new());
        let _ = pass2.try_set(String::new());
        let _ = password.try_set(String::new());
        let _ = import_pass.try_set(String::new());
    });
    // an upload not imported is removed (it would wait its hour on the NAS)
    let forget = move || {
        if let Some(u) = upload.try_get_untracked().flatten()
            && result.try_with_untracked(Option::is_none) == Some(true)
        {
            let url = format!("{IMPORT}/{}", api::encode(&u.id));
            spawn_local(async move {
                let _ = api::delete_empty(&url).await;
            });
        }
    };
    let close = Callback::new(move |_| {
        forget();
        close.run(());
    });

    let pass_problem = Signal::derive(move || {
        if !with_secrets.get() {
            return None;
        }
        let (a, b) = (pass.get(), pass2.get());
        if a.chars().count() < 8 {
            Some("bk.sf.v.short")
        } else if a != b {
            Some("bk.sf.v.differ")
        } else {
            None
        }
    });
    let export = Callback::new(move |_| {
        if let Some(k) = pass_problem.get_untracked() {
            error.set(Some(t(k).to_string()));
            return;
        }
        let req = ConfigExportRequest { passphrase: if with_secrets.get_untracked() { pass.get_untracked() } else { String::new() } };
        busy.set(true);
        error.set(None);
        spawn_local(async move {
            let body = JsValue::from_str(&serde_json::to_string(&req).unwrap_or_default());
            let r = raw(EXPORT, &body, "application/json").await;
            let r = match r {
                Ok(resp) => {
                    let name = file_name(&resp);
                    match resp.blob() {
                        Ok(p) => JsFuture::from(p).await.map(|b| (name, b.unchecked_into::<web_sys::Blob>())).map_err(|_| ApiErr::Decode),
                        Err(_) => Err(ApiErr::Decode),
                    }
                }
                Err(e) => Err(e),
            };
            let _ = busy.try_set(false);
            match r {
                Ok((name, blob)) => {
                    api::save_blob(&name, &blob);
                    toast(Tone::Ok, t("bk.sf.exported").to_string());
                }
                Err(e) if e.code() == error_codes::REAUTH_REQUIRED => {
                    let _ = reauth.try_set(true);
                }
                Err(e) => {
                    let _ = error.try_set(Some(e.text()));
                }
            }
        });
    });
    // the password again, then the download again
    let confirm_reauth = Callback::new(move |_| {
        if password.with_untracked(String::is_empty) {
            return;
        }
        let body = ReauthRequest { password: password.get_untracked(), totp: Some(totp.get_untracked()).filter(|c| !c.trim().is_empty()) };
        busy.set(true);
        error.set(None);
        spawn_local(async move {
            let r = api::post_empty("/api/v1/auth/reauth", Some(&body)).await;
            let _ = busy.try_set(false);
            match r {
                Ok(()) => {
                    let _ = password.try_set(String::new());
                    let _ = totp.try_set(String::new());
                    let _ = reauth.try_set(false);
                    export.run(());
                }
                Err(e) => {
                    let _ = error.try_set(Some(e.text()));
                }
            }
        });
    });

    let choose = move |ev: leptos::ev::Event| {
        let Some(input) = ev.target().and_then(|t| t.dyn_into::<web_sys::HtmlInputElement>().ok()) else { return };
        let Some(file) = input.files().and_then(|f| f.get(0)) else { return };
        if file.size() > CONFIG_UPLOAD_MAX as f64 {
            input.set_value("");
            error.set(Some(t("bk.sf.v.too_big").to_string()));
            return;
        }
        forget();
        upload.set(None);
        sel.groups.set(Vec::new());
        sel.secrets.set(false);
        file_label.set(Some(file.name()));
        busy.set(true);
        error.set(None);
        spawn_local(async move {
            let r = match raw(IMPORT, &file.into(), "application/octet-stream").await {
                Ok(resp) => match resp.text() {
                    Ok(p) => JsFuture::from(p).await.ok().and_then(|v| v.as_string()).and_then(|s| api::decode::<ConfigUpload>(&s).ok()).ok_or(ApiErr::Decode),
                    Err(_) => Err(ApiErr::Decode),
                },
                Err(e) => Err(e),
            };
            // emptied only now (that drops the file the request reads): the same file
            // chosen again still fires `change`
            input.set_value("");
            let _ = busy.try_set(false);
            match r {
                Ok(u) => {
                    let _ = upload.try_set(Some(u));
                }
                Err(e) => {
                    let _ = file_label.try_set(None);
                    let _ = error.try_set(Some(e.text()));
                }
            }
        });
    };
    let import = Callback::new(move |_| {
        let Some(u) = upload.get_untracked() else { return };
        let mut req = sel.value();
        req.passphrase = import_pass.get_untracked();
        if !u.archive.has_secrets || req.passphrase.is_empty() {
            req.restore_secrets = false;
        }
        let url = format!("{IMPORT}/{}", api::encode(&u.id));
        busy.set(true);
        error.set(None);
        pass_err.set(None);
        spawn_local(async move {
            let r = api::post::<_, ConfigRestoreResult>(&url, Some(&req)).await;
            let _ = busy.try_set(false);
            match r {
                Ok(r) => {
                    crate::config::changed();
                    let _ = result.try_set(Some(r));
                }
                Err(e) if e.code() == error_codes::CONFIG_PASSPHRASE_WRONG => {
                    let _ = pass_err.try_set(Some(e.text()));
                }
                Err(e) if e.code() == error_codes::CONFIG_UPLOAD_EXPIRED => {
                    let _ = upload.try_set(None);
                    let _ = file_label.try_set(None);
                    let _ = error.try_set(Some(e.text()));
                }
                Err(e) => {
                    let _ = error.try_set(Some(e.text()));
                }
            }
        });
    });

    let export_view = move || {
        if reauth.get() {
            let totp_on = crate::auth::auth().session.with_untracked(|s| s.as_ref().is_some_and(|s| s.totp_enabled));
            return view! {
                <form class="form" on:submit=move |ev| { ev.prevent_default(); confirm_reauth.run(()); }>
                    <p class="small">{tr("bk.sf.reauth")}</p>
                    {text_field("login.password", password.into(), Callback::new(move |v| password.set(v)), Signal::derive(|| None), In { kind: "password", autocomplete: "current-password", ..In::default() })}
                    {totp_on.then(|| text_field("login.totp_code", totp.into(), Callback::new(move |v| totp.set(v)), Signal::derive(|| None), In { autocomplete: "one-time-code", maxlength: 32, ..In::default() }))}
                    <button type="submit" hidden=true></button>
                </form>
            }
            .into_any();
        }
        view! {
            <form class="form" on:submit=move |ev| { ev.prevent_default(); export.run(()); }>
                <p class="small">{tr("bk.sf.export_text")}</p>
                {switch("bk.sf.secrets", Some("bk.sf.secrets_help"), with_secrets.into(), Callback::new(move |v| with_secrets.set(v)))}
                <Show when=move || with_secrets.get()>
                    <div class="form-row">
                        {text_field("bk.sf.passphrase", pass.into(), Callback::new(move |v| pass.set(v)), Signal::derive(|| None), In { kind: "password", autocomplete: "new-password", help: Some("bk.sf.passphrase_help"), ..In::default() })}
                        {text_field("bk.sf.passphrase2", pass2.into(), Callback::new(move |v| pass2.set(v)), Signal::derive(move || (pass_problem.get() == Some("bk.sf.v.differ") && !pass2.with(String::is_empty)).then(|| t("bk.sf.v.differ").to_string())), In { kind: "password", autocomplete: "new-password", ..In::default() })}
                    </div>
                    {ui::note(Tone::Warn, icons::TRIANGLE_ALERT, ui::text(t("bk.sf.passphrase_warn").to_string()))}
                </Show>
                <button type="submit" hidden=true></button>
            </form>
        }
        .into_any()
    };
    let import_view = move || {
        if let Some(r) = result.get() {
            return result_view(&r);
        }
        let fid = crate::form::fid();
        let picker = view! {
            <div class="field">
                <span class="field-label">{tr("bk.sf.file")}</span>
                <div class="btn-row">
                    <label class="btn ghost sm" for=fid.clone()><Icon icon=icons::FILE_INPUT size=14 />{tr("bk.sf.choose")}</label>
                    <input id=fid class="sr-only" type="file" accept=".rynasbak" disabled=move || busy.get() on:change=choose />
                    {crate::form::spinner_when(Signal::derive(move || busy.get() && upload.with(Option::is_none)))}
                    {move || file_label.get().map(|n| view! { <span class="small mono bk-wrap">{n}</span> })}
                </div>
                <span class="field-help">{tr("bk.sf.file_help")}</span>
            </div>
        };
        let archive = move || {
            upload.get().map(|u| {
                let has_secrets = u.archive.has_secrets;
                let typed = Signal::derive(move || !import_pass.with(String::is_empty));
                view! {
                    <p class="small muted">{tf("bk.sf.kept_until", &[("when", &i18n::time_hm(u.expires_ms as f64))])}</p>
                    {has_secrets.then(|| text_field("bk.sf.passphrase", import_pass.into(), Callback::new(move |v| { import_pass.set(v); pass_err.set(None); }), pass_err.into(), In { kind: "password", autocomplete: "off", help: Some("bk.sf.import_pass_help"), ..In::default() }))}
                    {archive_view(&u.archive, sel, typed)}
                }
            })
        };
        view! { {picker}{archive} }.into_any()
    };
    let body = view! {
        {move || result.with(Option::is_none).then(|| segmented("bk.sf.mode", MODES, mode.into(), Callback::new(move |v| { mode.set(v); error.set(None); })))}
        {move || if mode.get() == "export" { export_view() } else { import_view() }}
        {crate::form::form_error(error)}
    }
    .into_any();
    let foot = move || {
        if result.with(Option::is_some) {
            return ui::close_foot(close);
        }
        if mode.get() == "export" {
            if reauth.get() {
                return save_bar_with(SaveBar {
                    can_save: Signal::derive(move || !password.with(String::is_empty)),
                    icon: Some(icons::KEY),
                    ..SaveBar::new(busy, "bk.sf.reauth_go", Callback::new(move |_| reauth.set(false)), confirm_reauth)
                });
            }
            return save_bar_with(SaveBar {
                can_save: Signal::derive(move || pass_problem.with(Option::is_none)),
                icon: Some(icons::DOWNLOAD),
                ..SaveBar::new(busy, "bk.sf.download", close, export)
            });
        }
        save_bar_with(SaveBar {
            can_save: Signal::derive(move || upload.with(Option::is_some) && sel.any().get()),
            icon: Some(icons::IMPORT),
            ..SaveBar::new(busy, "bk.sf.import_go", close, import)
        })
    };
    ui::dialog(DlgKind::Wide, Signal::derive(|| t("bk.sf.title").to_string()), close, body, Some(foot.into_any()))
}
