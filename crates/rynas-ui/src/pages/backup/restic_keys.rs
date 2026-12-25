//! B6 part 1 (docs/backup/plan.md "B6 (part 1) API"): the job drawer's Recovery section.
//!
//! - The recovery kit (`POST …/jobs/{name}/recovery-kit`): what stock restic needs on any
//!   computer — the repository (`-r`), the destination's variables, the password with its QR
//!   code, the commands — shown in a dialog, copied as text or downloaded as a printable page.
//!   Optionally with the destination's own secrets.
//! - The repository's keys (`GET …/keys`, read when the section is opened): add one for an
//!   administrator or an offline copy (its password shown once), remove one (never rynas'
//!   own nor one another job uses), and a new password for rynas (`…/keys/rotate`: the
//!   answer is the new kit).
//! - What shows a password needs a recent sign-in: on `reauth_required` the password (and
//!   TOTP code) is asked again, then the action runs again.
//!
//! The state lives in [`Rk`], made by the drawer outside its body (rebuilt on every refresh
//! of the job list), and the dialogs are drawn by [`dialogs`] next to the body.

use leptos::prelude::*;
use leptos::task::spawn_local;
use rynas_api_types::backup::{
    BackupJobView, JobRecoveryKit, KEY_LABEL_MAX, KeyAddRequest, KeyCreated, KitNote, RecoveryKitRequest, RepositoryKey,
};
use rynas_api_types::{ReauthRequest, error_codes};

use super::restic::job_url;
use crate::api;
use crate::form::{In, SaveBar, form_error, save_bar_with, switch, text_field};
use crate::i18n::{self, t, tf, tr};
use crate::icons::{self, Icon};
use crate::qr::{QrSvg, svg_markup};
use crate::toast::toast;
use crate::ui::{self, Confirm, DlgKind, Modal, Remote, Tone, copy_button};

/// An action that shows a password: run again after the password is asked again.
#[derive(Clone, PartialEq)]
enum Want {
    Kit,
    AddKey(String),
    Rotate,
}

/// The section's state, kept across rebuilds of the drawer's body.
#[derive(Clone, Copy)]
pub(super) struct Rk {
    job: StoredValue<String>,
    keys: Remote<Vec<RepositoryKey>>,
    /// The section was opened (the keys are read then, once).
    open: RwSignal<bool>,
    busy: RwSignal<bool>,
    error: RwSignal<Option<String>>,
    with_secrets: RwSignal<bool>,
    kit: RwSignal<Option<JobRecoveryKit>>,
    created: RwSignal<Option<KeyCreated>>,
    reauth: RwSignal<Option<Want>>,
    adding: RwSignal<bool>,
    rotating: RwSignal<bool>,
    removing: RwSignal<Option<RepositoryKey>>,
    /// The job list again (the kit's date in the job's status).
    changed: Callback<()>,
}

impl Rk {
    pub(super) fn new(job: String, changed: Callback<()>) -> Self {
        Rk {
            keys: Remote::idle(job_url(&job, "/keys")),
            job: StoredValue::new(job),
            open: RwSignal::new(false),
            busy: RwSignal::new(false),
            error: RwSignal::new(None),
            with_secrets: RwSignal::new(false),
            kit: RwSignal::new(None),
            created: RwSignal::new(None),
            reauth: RwSignal::new(None),
            adding: RwSignal::new(false),
            rotating: RwSignal::new(false),
            removing: RwSignal::new(None),
            changed,
        }
    }

    fn url(self, rest: &str) -> String {
        job_url(&self.job.get_value(), rest)
    }

    /// Runs `want`; a `reauth_required` asks for the password, then runs it again.
    fn run(self, want: Want) {
        self.busy.set(true);
        self.error.set(None);
        spawn_local(async move {
            let r: Result<(), api::ApiErr> = match &want {
                Want::Kit => {
                    let req = RecoveryKitRequest { include_destination_secrets: self.with_secrets.get_untracked() };
                    api::post::<_, JobRecoveryKit>(&self.url("/recovery-kit"), Some(&req)).await.map(|k| {
                        let _ = self.kit.try_set(Some(k));
                        self.changed.run(());
                    })
                }
                Want::AddKey(label) => {
                    let req = KeyAddRequest { label: label.clone() };
                    api::post::<_, KeyCreated>(&self.url("/keys"), Some(&req)).await.map(|k| {
                        let _ = self.adding.try_set(false);
                        let _ = self.created.try_set(Some(k));
                        self.keys.reload();
                    })
                }
                Want::Rotate => api::post::<(), JobRecoveryKit>(&self.url("/keys/rotate"), None).await.map(|k| {
                    let _ = self.rotating.try_set(false);
                    toast(Tone::Ok, t("bk.rk.rotated").to_string());
                    let _ = self.kit.try_set(Some(k));
                    self.keys.reload();
                    self.changed.run(());
                }),
            };
            let _ = self.busy.try_set(false);
            match r {
                Ok(()) => {}
                Err(e) if e.code() == error_codes::REAUTH_REQUIRED => {
                    let _ = self.reauth.try_set(Some(want));
                }
                Err(e) => {
                    let _ = self.error.try_set(Some(e.text()));
                }
            }
        });
    }
}

/// The drawer's Recovery section of job `v`.
pub(super) fn section(v: &BackupJobView, rk: Rk) -> AnyView {
    let applied = v.pending != Some(rynas_api_types::PendingOp::Add);
    let rec = v.status.recovery.clone().unwrap_or_default();
    let local = v.job.destination.kind() == "local";
    let kit_line = match rec.kit_ms {
        Some(ms) => view! { <p class="small muted">{tf("bk.rk.kit_last", &[("when", &i18n::short_when(ms))])}</p> }.into_any(),
        None => ui::note(Tone::Warn, icons::KEY, ui::text(t("bk.rk.kit_never").to_string())),
    };
    let changed = rec.password_changed_ms.map(|ms| view! { <p class="small muted">{tf("bk.rk.pw_changed", &[("when", &i18n::short_when(ms))])}</p> });
    let toggle = move |ev: leptos::ev::Event| {
        let open = ev.target().and_then(|t| wasm_bindgen::JsCast::dyn_into::<web_sys::HtmlDetailsElement>(t).ok()).is_some_and(|d| d.open());
        if open && !rk.open.get_untracked() && applied {
            rk.keys.reload();
        }
        rk.open.set(open);
    };
    let body = if !applied {
        ui::empty_line("bk.rk.not_applied")
    } else {
        view! {
            <p class="small muted bk-wrap">{tr("bk.rk.intro")}</p>
            {kit_line}
            {changed}
            {(!local).then(|| switch("bk.rk.with_secrets", Some("bk.rk.with_secrets_help"), rk.with_secrets.into(), Callback::new(move |v| rk.with_secrets.set(v))))}
            <div class="btn-row">
                <button type="button" class="btn ghost sm" disabled=move || rk.busy.get() on:click=move |_| rk.run(Want::Kit)>
                    {crate::form::spinner_icon(Signal::derive(move || rk.busy.get() && rk.kit.with(Option::is_none) && !rk.adding.get() && !rk.rotating.get()), icons::KEY)}{tr("bk.rk.kit_open")}
                </button>
                <button type="button" class="btn ghost sm" disabled=move || rk.busy.get() on:click=move |_| { rk.error.set(None); rk.rotating.set(true); }>
                    <Icon icon=icons::REFRESH_CW size=14 />{tr("bk.rk.rotate")}
                </button>
            </div>
            {move || (!rk.adding.get() && !rk.rotating.get() && rk.removing.with(Option::is_none)).then(|| form_error(rk.error))}
            <div class="sec-head">
                <h4 class="mini-title">{tr("bk.rk.keys")}</h4>
                <div class="sec-head-actions">
                    <button type="button" class="btn ghost sm" disabled=move || rk.busy.get() on:click=move |_| { rk.error.set(None); rk.adding.set(true); }>
                        <Icon icon=icons::PLUS size=14 />{tr("bk.rk.key_add")}
                    </button>
                </div>
            </div>
            <p class="small muted bk-wrap">{tr("bk.rk.keys_text")}</p>
            {rk.keys.view(3, move || keys_table(rk))}
        }
        .into_any()
    };
    view! {
        <details class="fold" open=move || rk.open.get() on:toggle=toggle>
            <summary><Icon icon=icons::CHEVRON_RIGHT size=14 /><span class="fold-title">{tr("bk.rk.title")}</span></summary>
            <div class="fold-body">{body}</div>
        </details>
    }
    .into_any()
}

fn keys_table(rk: Rk) -> AnyView {
    let list = rk.keys.data.get().unwrap_or_default();
    let rows = list
        .into_iter()
        .map(|k| {
            let label = if k.hostname.is_empty() { ui::DASH.to_string() } else { k.hostname.clone() };
            let chip = if k.current {
                Some(ui::status(Tone::Ok, t("bk.rk.key_own").to_string()))
            } else if k.in_use {
                Some(ui::status(Tone::Info, t("bk.rk.key_other").to_string()))
            } else {
                None
            };
            let locked = k.current || k.in_use;
            let aria = ui::verb_name("bk.rk.key_remove", &label);
            let k2 = k.clone();
            ui::row(vec![
                ui::cell("bk.rk.col.key", "wrap", view! {
                    <div class="cell-main">
                        <span class="bk-wrap">{label}</span>
                        <span class="cell-sub small mono">{k.id.get(..8).unwrap_or(&k.id).to_string()}</span>
                        {chip.map(|c| view! { <div class="chips">{c}</div> })}
                    </div>
                }.into_any()),
                ui::text_cell("bk.rk.col.user", "wrap", if k.username.is_empty() { ui::DASH.to_string() } else { k.username.clone() }),
                ui::text_cell("bk.rk.col.created", "tnum", ui::when(k.created_ms)),
                ui::actions(view! {
                    <button type="button" class="icon-btn sm danger" title=tr("bk.rk.key_remove") aria-label=aria disabled=move || locked || rk.busy.get()
                        on:click=move |_| { rk.error.set(None); rk.removing.set(Some(k2.clone())); }>
                        <Icon icon=icons::TRASH_2 size=16 />
                    </button>
                }.into_any()),
            ])
        })
        .collect::<Vec<_>>();
    ui::table("", &["bk.rk.col.key", "bk.rk.col.user", "bk.rk.col.created", ""], rows)
}

/// The section's dialogs (drawn next to the drawer's body: they stay while it refreshes).
pub(super) fn dialogs(rk: Rk) -> AnyView {
    view! {
        {move || rk.kit.get().map(|k| kit_dialog(k, Callback::new(move |_| rk.kit.set(None))))}
        {move || rk.created.get().map(|k| created_dialog(k, Callback::new(move |_| rk.created.set(None))))}
        {move || rk.adding.get().then(|| add_dialog(rk))}
        {move || rk.rotating.get().then(|| rotate_dialog(rk))}
        {move || rk.removing.get().map(|k| remove_dialog(rk, k))}
        {move || rk.reauth.get().map(|w| view! {
            <ReauthDialog on_close=Callback::new(move |_| rk.reauth.set(None)) on_done=Callback::new(move |_| rk.run(w.clone())) />
        })}
    }
    .into_any()
}

// ------------------------------------------------------------------ the kit

/// `s` quoted for a POSIX shell.
fn sh(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

fn note_key(n: KitNote) -> &'static str {
    match n {
        KitNote::LocalFolder => "bk.rk.note.local",
        KitNote::SftpKey => "bk.rk.note.sftp",
        KitNote::RcloneRemote => "bk.rk.note.rclone",
        KitNote::SecretsIncluded => "bk.rk.note.secrets",
    }
}

/// The shell lines of the kit: the destination's variables, then list, browse and restore.
fn commands(k: &JobRecoveryKit) -> String {
    let mut out = Vec::new();
    for v in &k.env {
        let value = if v.secret && v.value.is_empty() { format!("<{}>", t("bk.rk.secret_ph")) } else { v.value.clone() };
        out.push(format!("export {}={}", v.name, sh(&value)));
    }
    let mut base = format!("restic -r {}", sh(&k.repository));
    for o in &k.options {
        base.push(' ');
        base.push_str(o);
    }
    out.push(format!("{base} snapshots --tag {}", k.tag));
    out.push(format!("{base} ls <id>"));
    out.push(format!("{base} restore <id> --target ./restore"));
    out.join("\n")
}

/// The kit as text (copied, and the content of the page saved).
fn kit_lines(k: &JobRecoveryKit) -> Vec<(String, String)> {
    let mut v = vec![(t("bk.rk.job").to_string(), if k.description.is_empty() { k.job.clone() } else { format!("{} — {}", k.job, k.description) })];
    if !k.nas.is_empty() {
        v.push((t("bk.rk.nas").to_string(), k.nas.clone()));
    }
    v.push((t("bk.rk.destination").to_string(), k.destination.clone()));
    v.push((t("bk.rk.repository").to_string(), k.repository.clone()));
    v.push((t("bk.rk.password").to_string(), k.password.clone()));
    v.push((t("bk.rk.made").to_string(), i18n::datetime(k.created_ms)));
    v
}

fn kit_text(k: &JobRecoveryKit) -> String {
    let mut s = format!("rynas · {}\n\n", t("pca.kit"));
    for (a, b) in kit_lines(k) {
        s.push_str(&format!("{a}: {b}\n"));
    }
    for n in &k.notes {
        s.push_str(&format!("\n{}\n", t(note_key(*n))));
    }
    s.push_str(&format!("\n{}\n{}\n", t("bk.rk.cmds"), commands(k)));
    for f in &k.files {
        s.push_str(&format!("\n{}\n{}", tf("bk.rk.file_save", &[("name", &f.name)]), f.content));
    }
    s
}

fn esc(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

/// The kit as a page of its own, printable (saved by the browser, nothing sent anywhere).
fn kit_html(k: &JobRecoveryKit) -> String {
    let title = format!("rynas · {} · {}", t("pca.kit"), k.job);
    let rows: String = kit_lines(k)
        .into_iter()
        .map(|(a, b)| format!("<tr><th>{}</th><td>{}</td></tr>", esc(&a), esc(&b)))
        .collect();
    let notes: String = k.notes.iter().map(|n| format!("<p class=\"note\">{}</p>", esc(t(note_key(*n))))).collect();
    let files: String = k
        .files
        .iter()
        .map(|f| format!("<h2>{}</h2><pre>{}</pre>", esc(&tf("bk.rk.file_save", &[("name", &f.name)])), esc(&f.content)))
        .collect();
    let qr = svg_markup(&k.password, 180).unwrap_or_default();
    format!(
        "<!DOCTYPE html>\n<html lang=\"{lang}\"><head><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width\"><title>{title}</title>\
<style>body{{font:14px/1.45 system-ui,sans-serif;color:#111;background:#fff;max-width:760px;margin:24px auto;padding:0 16px}}\
h1{{font-size:20px;margin:0 0 4px}}h2{{font-size:15px;margin:20px 0 6px}}table{{border-collapse:collapse;width:100%}}\
th,td{{text-align:left;vertical-align:top;padding:4px 8px 4px 0;border-bottom:1px solid #ddd}}th{{white-space:nowrap;font-weight:600}}\
td{{font-family:ui-monospace,monospace;overflow-wrap:anywhere}}pre{{white-space:pre-wrap;overflow-wrap:anywhere;background:#f4f4f4;padding:8px;border-radius:4px}}\
.qr{{display:flex;gap:16px;align-items:center;margin:16px 0}}.note{{border-left:3px solid #c80;padding-left:8px}}.muted{{color:#555}}\
@media print{{body{{margin:0}}}}</style></head><body>\
<h1>{title}</h1><p class=\"muted\">{once}</p><table>{rows}</table>\
<div class=\"qr\">{qr}<p class=\"muted\">{qr_text}</p></div>{notes}\
<h2>{cmds}</h2><pre>{commands}</pre>{files}</body></html>\n",
        lang = esc(&i18n::locale()),
        title = esc(&title),
        once = esc(t("bk.rk.kit_keep")),
        qr_text = esc(t("bk.rk.qr")),
        cmds = esc(t("bk.rk.cmds")),
        commands = esc(&commands(k)),
    )
}

fn kit_dialog(k: JobRecoveryKit, close: Callback<()>) -> AnyView {
    let text = kit_text(&k);
    let html = kit_html(&k);
    let file = format!("rynas-recovery-kit-{}.html", k.job);
    let cmds = commands(&k);
    let pw = k.password.clone();
    let body = view! {
        {ui::note(Tone::Warn, icons::TRIANGLE_ALERT, ui::text(t("bk.rk.kit_keep").to_string()))}
        <dl class="kvs">
            {ui::kv("bk.rk.job", ui::text(k.job.clone()))}
            {(!k.nas.is_empty()).then(|| ui::kv("bk.rk.nas", ui::text(k.nas.clone())))}
            {ui::kv("bk.rk.destination", ui::breakable(&k.destination, "mono"))}
            {ui::kv("bk.rk.repository", ui::breakable(&k.repository, "mono"))}
        </dl>
        <h4 class="small"><strong>{tr("bk.rk.password")}</strong></h4>
        <div class="rk-pw">
            <QrSvg text=pw.clone() label="bk.rk.qr" />
            <code class="secret rk" aria-label=tr("bk.rk.password")>{pw}</code>
        </div>
        {k.notes.iter().map(|n| ui::note(Tone::Info, icons::INFO, ui::text(t(note_key(*n)).to_string()))).collect_view()}
        <h4 class="small"><strong>{tr("bk.rk.cmds")}</strong></h4>
        <pre class="app-code">{cmds}</pre>
        {k.files.iter().map(|f| view! {
            <h4 class="small"><strong>{tf("bk.rk.file_save", &[("name", &f.name)])}</strong></h4>
            <pre class="app-code">{f.content.clone()}</pre>
        }).collect_view()}
        <div class="sec-actions">
            {copy_button("dns.copy", text)}
            <button class="btn ghost sm" type="button" on:click=move |_| {
                let parts = js_sys::Array::of1(&wasm_bindgen::JsValue::from_str(&html));
                let opts = web_sys::BlobPropertyBag::new();
                opts.set_type("text/html;charset=utf-8");
                if let Ok(blob) = web_sys::Blob::new_with_str_sequence_and_options(&parts, &opts) {
                    api::save_blob(&file, &blob);
                }
            }><Icon icon=icons::DOWNLOAD size=14 />{tr("bk.rk.download")}</button>
        </div>
    }
    .into_any();
    ui::dialog(DlgKind::Normal, Signal::stored(t("pca.kit").to_string()), close, body, Some(ui::close_foot(close)))
}

// ------------------------------------------------------------------ keys

fn created_dialog(k: KeyCreated, close: Callback<()>) -> AnyView {
    let saved = RwSignal::new(false);
    let pw = k.password.clone();
    let p2 = pw.clone();
    let body = view! {
        {ui::note(Tone::Err, icons::TRIANGLE_ALERT, ui::text(t("bk.rk.key_once").to_string()))}
        <dl class="kvs">{ui::kv("bk.rk.col.key", ui::text(k.key.hostname.clone()))}</dl>
        <div class="rk-pw">
            <QrSvg text=pw.clone() label="bk.rk.qr" />
            <code class="secret rk" aria-label=tr("bk.rk.password")>{pw}</code>
        </div>
        <div class="btn-row">
            <button type="button" class="btn ghost sm" on:click=move |_| if ui::copy_text(&p2) { toast(Tone::Ok, t("bk.copied").to_string()); }>
                <Icon icon=icons::COPY size=14 />{tr("bk.copy")}
            </button>
        </div>
        <label class="check">
            <input type="checkbox" prop:checked=move || saved.get() on:change=move |ev| saved.set(event_target_checked(&ev)) />
            <span>{tr("bk.pw.saved")}</span>
        </label>
    }
    .into_any();
    let foot = view! {
        <button type="button" class="btn primary" disabled=move || !saved.get() on:click=move |_| close.run(())>{tr("bk.pw.done")}</button>
    }
    .into_any();
    // closing without the confirmation is refused, as the password of a new job
    ui::dialog(DlgKind::Alert, Signal::stored(t("bk.rk.key_created").to_string()), Callback::new(move |_| if saved.get_untracked() { close.run(()) }), body, Some(foot))
}

fn add_dialog(rk: Rk) -> AnyView {
    let label = RwSignal::new(String::new());
    let close = Callback::new(move |_| rk.adding.set(false));
    const FORM: &str = "bk-key-add";
    let err = Signal::derive(move || (label.with(|l| l.chars().count()) > KEY_LABEL_MAX).then(|| t("bk.rk.label_long").to_string()));
    let submit = move |ev: leptos::ev::SubmitEvent| {
        ev.prevent_default();
        let l = label.get_untracked().trim().to_string();
        if l.is_empty() || rk.busy.get_untracked() || l.chars().count() > KEY_LABEL_MAX {
            return;
        }
        rk.run(Want::AddKey(l));
    };
    let can = Signal::derive(move || label.with(|l| !l.trim().is_empty() && l.chars().count() <= KEY_LABEL_MAX));
    let foot = move || save_bar_with(SaveBar { can_save: can, form: Some(FORM), icon: Some(icons::PLUS), ..SaveBar::new(rk.busy, "bk.rk.key_add", close, Callback::new(|_| {})) });
    view! {
        <Modal title=t("bk.rk.key_add").to_string() on_close=close foot=foot>
            <form id=FORM class="form" on:submit=submit>
                <p class="muted small">{tr("bk.rk.key_add_text")}</p>
                {text_field("bk.rk.key_label", label.into(), Callback::new(move |v| label.set(v)), err, In { placeholder: t("bk.rk.key_label_ph"), maxlength: (KEY_LABEL_MAX * 2) as u32, ..In::default() })}
                {form_error(rk.error)}
            </form>
        </Modal>
    }
    .into_any()
}

fn rotate_dialog(rk: Rk) -> AnyView {
    ui::confirm(Confirm {
        title: t("bk.rk.rotate").to_string(),
        text: t("bk.rk.rotate_q").to_string(),
        action: "bk.rk.rotate",
        danger: false,
        extra: None,
        typed: Signal::stored(None),
        busy: rk.busy,
        error: rk.error,
        on_confirm: Callback::new(move |_| rk.run(Want::Rotate)),
        on_cancel: Callback::new(move |_| rk.rotating.set(false)),
    })
}

fn remove_dialog(rk: Rk, k: RepositoryKey) -> AnyView {
    let id = k.id.clone();
    let label = if k.hostname.is_empty() { k.id.get(..8).unwrap_or(&k.id).to_string() } else { k.hostname.clone() };
    ui::confirm(Confirm {
        title: t("bk.rk.key_remove").to_string(),
        text: tf("bk.rk.key_remove_q", &[("label", &label)]),
        action: "bk.rk.key_remove",
        danger: true,
        extra: None,
        typed: Signal::stored(None),
        busy: rk.busy,
        error: rk.error,
        on_confirm: Callback::new(move |_| {
            rk.busy.set(true);
            rk.error.set(None);
            let url = rk.url(&format!("/keys/{}", api::encode(&id)));
            spawn_local(async move {
                let r = api::delete_empty(&url).await;
                let _ = rk.busy.try_set(false);
                match r {
                    Ok(()) => {
                        toast(Tone::Ok, t("bk.rk.key_removed").to_string());
                        let _ = rk.removing.try_set(None);
                        rk.keys.reload();
                    }
                    Err(e) => {
                        let _ = rk.error.try_set(Some(e.text()));
                    }
                }
            });
        }),
        on_cancel: Callback::new(move |_| rk.removing.set(None)),
    })
}

/// [`ReauthDialog`] for the other backup pages that show a password (a PC group's kit).
pub(super) fn reauth_dialog(on_close: Callback<()>, on_done: Callback<()>) -> AnyView {
    view! { <ReauthDialog on_close=on_close on_done=on_done /> }.into_any()
}

/// The password (and TOTP code when enabled) again (`POST /api/v1/auth/reauth`), then `on_done`.
#[component]
fn ReauthDialog(on_close: Callback<()>, on_done: Callback<()>) -> impl IntoView {
    let password = RwSignal::new(String::new());
    let totp = RwSignal::new(String::new());
    let busy = RwSignal::new(false);
    let error = RwSignal::new(None::<String>);
    let totp_on = crate::auth::auth().session.with_untracked(|s| s.as_ref().is_some_and(|s| s.totp_enabled));
    on_cleanup(move || {
        let _ = password.try_set(String::new());
    });
    const FORM: &str = "bk-reauth";
    let submit = move |ev: leptos::ev::SubmitEvent| {
        ev.prevent_default();
        if busy.get_untracked() || password.with_untracked(String::is_empty) {
            return;
        }
        busy.set(true);
        error.set(None);
        let body = ReauthRequest {
            password: password.get_untracked(),
            totp: Some(totp.get_untracked()).filter(|c| !c.trim().is_empty()),
        };
        spawn_local(async move {
            let r = api::post_empty("/api/v1/auth/reauth", Some(&body)).await;
            let _ = busy.try_set(false);
            match r {
                Ok(()) => {
                    let _ = password.try_set(String::new());
                    let _ = on_close.try_run(());
                    let _ = on_done.try_run(());
                }
                Err(e) => {
                    let _ = error.try_set(Some(e.text()));
                }
            }
        });
    };
    let foot = move || save_bar_with(SaveBar { can_save: Signal::derive(move || !password.with(String::is_empty)), form: Some(FORM), ..SaveBar::new(busy, "bk.rk.reauth_go", on_close, Callback::new(|_| {})) });
    view! {
        <Modal title=t("bk.rk.reauth_title").to_string() on_close=on_close foot=foot>
            <form id=FORM class="form" on:submit=submit>
                <p class="muted small">{tr("bk.rk.reauth_text")}</p>
                {text_field("login.password", password.into(), Callback::new(move |v| password.set(v)), Signal::derive(|| None), In { kind: "password", autocomplete: "current-password", maxlength: 1024, ..In::default() })}
                {totp_on.then(|| text_field("login.totp_code", totp.into(), Callback::new(move |v| totp.set(v)), Signal::derive(|| None), In { autocomplete: "one-time-code", maxlength: 32, ..In::default() }))}
                {form_error(error)}
            </form>
        </Modal>
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rynas_api_types::backup::KitVar;

    #[test]
    fn commands_quote_and_name_secrets() {
        let k = JobRecoveryKit {
            job: "docs".into(),
            repository: "/volume1/it's here".into(),
            env: vec![
                KitVar { name: "B2_ACCOUNT_ID".into(), value: "kid".into(), secret: false },
                KitVar { name: "B2_ACCOUNT_KEY".into(), value: String::new(), secret: true },
            ],
            options: vec!["-o sftp.args=\"-i docs-sftp.key\"".into()],
            password: "pw".into(),
            tag: "rynas-job:docs".into(),
            ..Default::default()
        };
        let c = commands(&k);
        let lines: Vec<&str> = c.lines().collect();
        assert_eq!(lines[0], "export B2_ACCOUNT_ID='kid'");
        assert!(lines[1].starts_with("export B2_ACCOUNT_KEY='<"));
        assert_eq!(lines[2], "restic -r '/volume1/it'\\''s here' -o sftp.args=\"-i docs-sftp.key\" snapshots --tag rynas-job:docs");
        assert!(!c.contains("pw"), "restic asks for the password");
        assert_eq!(esc("<b a=\"1\">&"), "&lt;b a=&quot;1&quot;&gt;&amp;");
        assert!(svg_markup("pw", 180).is_some_and(|s| s.starts_with("<svg") && !s.contains("<script")));
    }
}
