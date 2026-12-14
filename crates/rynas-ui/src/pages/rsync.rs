//! The rsync service on the File services page: the settings card (daemon, rsync over SSH,
//! who may connect, limits, how to connect), the rsync accounts (each user's rsync password:
//! set, generated and shown once, removed) and the modules (shares with rsync on and who may
//! use them). Per-share switches are in the share editor (rsync tab), rsync access per user in
//! the user editor.

use leptos::prelude::*;
use leptos::task::spawn_local;
use rynas_api_types::{EffectiveAccess, RsyncPasswordResult, RsyncPasswordSet, RsyncProblem, RsyncProblemCode, RsyncSettings, RsyncState};

use crate::api;
use crate::config::keys;
use crate::form::{Draft, In, lens, lens_bool, switch, text_field};
use crate::i18n::{t, tf, tr};
use crate::icons::{self, Icon};
use crate::toast::{saved_applied, toast};
use crate::ui::{self, DlgKind, Remote, Tone};

/// Status pill: listening (the daemon starts per connection), off, or not listening.
pub fn pill(s: &RsyncState) -> AnyView {
    let main = match (s.settings.enabled, s.listening) {
        (_, true) => ui::status(Tone::Ok, t("rsync.listening").to_string()),
        (true, false) => ui::status(Tone::Warn, t("svc.stopped").to_string()),
        (false, false) if s.settings.ssh => ui::status(Tone::Info, t("rsync.ssh_only").to_string()),
        (false, false) => ui::status(Tone::Unknown, t("svc.off").to_string()),
    };
    view! { {main}{s.pending.then(|| ui::status(Tone::Info, t("pending.change").to_string()))} }.into_any()
}

/// The system's own rsync daemon unit (when the problem names none).
const DEBIAN_UNIT: &str = concat!("rsync", ".service");

fn problem_view(p: &RsyncProblem) -> AnyView {
    let (tone, text) = match p.code {
        RsyncProblemCode::Internet => (Tone::Warn, t("rsync.p.internet").to_string()),
        RsyncProblemCode::PortBusy => (Tone::Err, tf("rsync.p.port_busy", &[("unit", p.subject.as_deref().unwrap_or(DEBIAN_UNIT))])),
        RsyncProblemCode::SshOff => (Tone::Warn, t("rsync.p.ssh_off").to_string()),
        RsyncProblemCode::NoPassword => (Tone::Info, tf("rsync.p.no_password", &[("users", p.subject.as_deref().unwrap_or(""))])),
        RsyncProblemCode::NotInstalled => (Tone::Err, t("rsync.p.not_installed").to_string()),
        RsyncProblemCode::Other => return ().into_any(),
    };
    ui::note(tone, if tone == Tone::Info { icons::INFO } else { icons::TRIANGLE_ALERT }, view! { <span>{text}</span> }.into_any())
}

/// The problems of the applied settings.
pub fn problems(r: Remote<RsyncState>) -> AnyView {
    (move || r.data.with(|s| s.as_ref().map(|s| s.problems.iter().map(problem_view).collect_view()))).into_any()
}

fn valid_net(s: &str) -> bool {
    let (ip, len) = match s.split_once('/') {
        Some((a, l)) => (a, Some(l)),
        None => (s, None),
    };
    let Ok(addr) = ip.parse::<std::net::IpAddr>() else { return false };
    let max = if addr.is_ipv4() { 32 } else { 128 };
    len.is_none_or(|l| l.parse::<u8>().is_ok_and(|l| l <= max))
}

fn nets_text(v: &[String]) -> String {
    v.join(", ")
}

fn parse_nets(s: &str) -> Vec<String> {
    s.split([',', ' ', '\n']).map(str::trim).filter(|x| !x.is_empty()).map(String::from).collect()
}

/// The settings form (staged change of the `shares` key, applied at once).
pub fn form(init: RsyncSettings, server: Signal<Option<RsyncSettings>>, r: Remote<RsyncState>) -> AnyView {
    let draft = Draft::new(init, move || server.get());
    let d = draft.d;
    let busy = RwSignal::new(false);
    let error = RwSignal::new(None::<String>);
    let (enabled, set_enabled) = lens_bool(d, |s| s.enabled, |s, v| s.enabled = v);
    let (ssh, set_ssh) = lens_bool(d, |s| s.ssh, |s, v| s.ssh = v);
    let (list, set_list) = lens_bool(d, |s| s.list_modules, |s, v| s.list_modules = v);
    let (logf, set_logf) = lens_bool(d, |s| s.log_files, |s, v| s.log_files = v);
    let num = |get: fn(&RsyncSettings) -> u32, set: fn(&mut RsyncSettings, u32)| {
        (Signal::derive(move || d.with(|s| get(s).to_string())), Callback::new(move |v: String| d.update(|s| set(s, v.trim().parse().unwrap_or(0)))))
    };
    let (port, set_port) = lens(d, |s| s.port.to_string(), |s, v| s.port = v.trim().parse().unwrap_or(0));
    let (limit, set_limit) = num(|s| s.send_limit_kib, |s, v| s.send_limit_kib = v);
    let (maxc, set_maxc) = num(|s| s.max_connections, |s, v| s.max_connections = v);
    let (per, set_per) = num(|s| s.max_per_source, |s, v| s.max_per_source = v);
    let (timeout, set_timeout) = num(|s| s.timeout_s, |s, v| s.timeout_s = v);
    // the text as typed (a half-typed address is not lost), parsed into the draft
    let nets = RwSignal::new(d.with_untracked(|s| nets_text(&s.allow_from)));
    Effect::new(move |_| {
        let v = d.with(|s| s.allow_from.clone());
        if nets.with_untracked(|t| parse_nets(t) != v) {
            nets.set(nets_text(&v));
        }
    });
    let set_nets = Callback::new(move |v: String| {
        d.update(|s| s.allow_from = parse_nets(&v));
        nets.set(v);
    });
    let port_err = Signal::derive(move || d.with(|s| s.port == 0).then(|| t("v.port").to_string()));
    let nets_err = Signal::derive(move || {
        nets.with(|v| parse_nets(v).iter().find(|n| !valid_net(n)).map(|n| tf("v.rsync_net", &[("value", n)])))
    });
    let maxc_err = Signal::derive(move || d.with(|s| !(1..=1000).contains(&s.max_connections)).then(|| t("v.rsync_connections").to_string()));
    let per_err = Signal::derive(move || d.with(|s| !(1..=s.max_connections.max(1)).contains(&s.max_per_source)).then(|| t("v.rsync_per_source").to_string()));
    let timeout_err = Signal::derive(move || d.with(|s| !(30..=86_400).contains(&s.timeout_s)).then(|| t("v.rsync_timeout").to_string()));
    let ok = move || [port_err, nets_err, maxc_err, per_err, timeout_err].iter().all(|e| e.get_untracked().is_none());
    let local = Signal::derive(move || r.data.with(|s| s.as_ref().map(|s| s.local_networks.join(", ")).unwrap_or_default()));
    let dirty = draft.dirty();
    let reset = Callback::new(move |_| {
        draft.reset();
        error.set(None);
    });
    let save = move || {
        if !ok() {
            error.set(Some(t("form.check").to_string()));
            return;
        }
        busy.set(true);
        error.set(None);
        let body = d.get_untracked();
        spawn_local(async move {
            match api::put::<_, RsyncState>("/api/v1/services/rsync", &body).await {
                Ok(_) => {
                    if crate::config::apply_now(&[keys::SHARES], error).await {
                        saved_applied();
                    }
                }
                Err(e) => error.set(Some(e.text())),
            }
            let _ = busy.try_set(false);
        });
    };
    let numf = In { kind: "number", mono: true, maxlength: 6, ..In::default() };
    view! {
        <form class="form" on:submit=move |ev| { ev.prevent_default(); save(); }>
            {switch("rsync.enabled", Some("rsync.enabled_help"), enabled, set_enabled)}
            <div class="form" hidden=move || !enabled.get()>
                {text_field("rsync.port", port, set_port, port_err, In { help: Some("rsync.port_help"), maxlength: 5, ..numf })}
                {text_field("rsync.allow_from", Signal::derive(move || nets.get()), set_nets, nets_err, In { help: Some("rsync.allow_from_help"), placeholder: "192.0.2.0/24", mono: true, ..In::default() })}
                <p class="field-help rsync-local" hidden=move || !nets.with(|n| n.trim().is_empty())>{tr("rsync.local_now")}" "<span class="mono">{move || local.get()}</span></p>
                {switch("rsync.list", Some("rsync.list_help"), list, set_list)}
            </div>
            {switch("rsync.ssh", Some("rsync.ssh_help"), ssh, set_ssh)}
            {ui::fold(None, "advanced", false, None, view! {
                <div class="form">
                    {text_field("rsync.send_limit", limit, set_limit, Signal::derive(|| None), In { help: Some("rsync.send_limit_help"), ..numf })}
                    <div class="form-row">
                        {text_field("rsync.max_connections", maxc, set_maxc, maxc_err, numf)}
                        {text_field("rsync.max_per_source", per, set_per, per_err, numf)}
                    </div>
                    {text_field("rsync.timeout", timeout, set_timeout, timeout_err, In { help: Some("rsync.timeout_help"), ..numf })}
                    {switch("rsync.log_files", Some("rsync.log_files_help"), logf, set_logf)}
                </div>
            }.into_any())}
            {crate::pages::services::save_row(busy, dirty, draft.stale, error, reset)}
        </form>
        {how_to(r)}
    }
    .into_any()
}

/// Client commands for this NAS: the daemon, the daemon over SSH, and the values a backup app
/// of another NAS asks for.
fn how_to(r: Remote<RsyncState>) -> AnyView {
    let host = window().location().hostname().unwrap_or_else(|_| "nas".into());
    let cmds = move || {
        r.data.with(|s| {
            let s = s.as_ref()?;
            let module = s.modules.first().map(|m| m.share.clone()).unwrap_or_else(|| "share".into());
            let port = if s.settings.port == rynas_api_types::RSYNC_PORT_DEFAULT { String::new() } else { format!(":{}", s.settings.port) };
            let mut v = Vec::new();
            if s.settings.enabled {
                v.push(("rsync.how_daemon", format!("rsync -av --password-file=rsync.pass folder/ rsync://user@{host}{port}/{module}/")));
            }
            if s.settings.ssh {
                v.push(("rsync.how_ssh", format!("rsync -av -e ssh folder/ user@{host}::{module}/")));
            }
            Some(v)
        })
    };
    view! {
        {ui::fold(None, "rsync.how", false, None, view! {
            <div class="form">
                {move || match cmds() {
                    Some(v) if !v.is_empty() => v.into_iter().map(|(k, c)| view! {
                        <div class="rsync-cmd">
                            <span class="field-label">{tr(k)}</span>
                            <code class="secret mono">{c.clone()}</code>
                            {ui::copy_button("rsync.copy", c)}
                        </div>
                    }).collect_view().into_any(),
                    _ => view! { <p class="field-help">{tr("rsync.how_off")}</p> }.into_any(),
                }}
                <p class="field-help">{tr("rsync.how_other_nas")}</p>
                <p class="field-help">{tr("rsync.how_versions")}</p>
            </div>
        }.into_any())}
    }
    .into_any()
}

/// The open password dialogs of a view, kept outside its table and its reloads (a dialog
/// rendered inside a table cell inherits the cell's alignment and wrapping).
#[derive(Clone, Copy)]
pub struct PwDialogs {
    set_for: RwSignal<Option<String>>,
    shown: RwSignal<Option<(String, String)>>,
    remove_for: RwSignal<Option<String>>,
    generating: RwSignal<Option<String>>,
    done: Callback<()>,
}

impl PwDialogs {
    /// `done` runs after a change (it reloads the accounts).
    pub fn new(done: Callback<()>) -> Self {
        PwDialogs { set_for: RwSignal::new(None), shown: RwSignal::new(None), remove_for: RwSignal::new(None), generating: RwSignal::new(None), done }
    }

    fn generate(self, user: String) {
        self.generating.set(Some(user.clone()));
        spawn_local(async move {
            let url = format!("/api/v1/services/rsync/password/{}", api::encode(&user));
            match api::post::<_, RsyncPasswordResult>(&url, Some(&RsyncPasswordSet { password: None })).await {
                // the accounts are read again when the dialog closes (a reload now would
                // rebuild the row under it)
                Ok(r) => match r.password {
                    Some(p) => {
                        let _ = self.shown.try_set(Some((user, p)));
                    }
                    None => self.done.run(()),
                },
                Err(e) if e.status() == 401 => {}
                Err(e) => toast(Tone::Err, e.text()),
            }
            let _ = self.generating.try_set(None);
        });
    }

    /// The dialogs themselves: render once, outside any table.
    pub fn view(self) -> AnyView {
        let PwDialogs { set_for, shown, remove_for, done, .. } = self;
        view! {
            {move || set_for.get().map(|u| set_dialog(u, Callback::new(move |_| set_for.set(None)), done))}
            {move || shown.get().map(|(u, p)| shown_dialog(u, p, Callback::new(move |_| {
                shown.set(None);
                done.run(());
            })))}
            {move || remove_for.get().map(|u| {
                let busy = RwSignal::new(false);
                let user = u.clone();
                let mut c = ui::Confirm::new(
                    tf("rsync.pw_remove_q", &[("user", &u)]),
                    tf("rsync.pw_remove_text", &[("user", &u)]),
                    "rsync.pw_remove",
                    true,
                    Callback::new(move |_| {
                        let u = user.clone();
                        busy.set(true);
                        spawn_local(async move {
                            let url = format!("/api/v1/services/rsync/password/{}/remove", api::encode(&u));
                            match api::post_empty::<()>(&url, None).await {
                                Ok(()) => {
                                    toast(Tone::Ok, t("rsync.pw_removed").to_string());
                                    done.run(());
                                }
                                Err(e) if e.status() == 401 => {}
                                Err(e) => toast(Tone::Err, e.text()),
                            }
                            let _ = remove_for.try_set(None);
                        });
                    }),
                    Callback::new(move |_| remove_for.set(None)),
                );
                c.busy = busy;
                ui::confirm(c)
            })}
        }
        .into_any()
    }
}

/// Set, generate or remove a user's rsync password (the buttons; the dialogs are
/// [`PwDialogs::view`]).
pub fn password_actions(user: String, set: bool, dl: PwDialogs) -> AnyView {
    let (u1, u2, u3, u4) = (user.clone(), user.clone(), user.clone(), user);
    let busy = Signal::derive(move || dl.generating.with(|g| g.as_deref() == Some(u4.as_str())));
    view! {
        <div class="btn-row">
            <button type="button" class="btn ghost sm" on:click=move |_| dl.set_for.set(Some(u1.clone()))>
                <Icon icon=icons::KEY size=14 />{tr(if set { "rsync.pw_change" } else { "users.set_password" })}
            </button>
            <button type="button" class="btn ghost sm" disabled=move || busy.get() on:click=move |_| dl.generate(u2.clone())>
                <Icon icon=icons::REFRESH_CW size=14 />{tr("rsync.pw_generate")}
            </button>
            {set.then(|| view! {
                <button type="button" class="btn ghost sm" on:click=move |_| dl.remove_for.set(Some(u3.clone()))>
                    <Icon icon=icons::TRASH_2 size=14 />{tr("rsync.pw_remove")}
                </button>
            })}
        </div>
    }
    .into_any()
}

/// Typing a password (twice).
fn set_dialog(user: String, close: Callback<()>, done: Callback<()>) -> AnyView {
    let pw = RwSignal::new(String::new());
    let pw2 = RwSignal::new(String::new());
    let busy = RwSignal::new(false);
    let error = RwSignal::new(None::<String>);
    let show = RwSignal::new(false);
    let rule = move |p: &str| -> Option<String> {
        if !(8..=128).contains(&p.len()) {
            Some(t("rsync.pw_rule").to_string())
        } else if !p.bytes().all(|b| (0x20..0x7f).contains(&b)) || p.trim() != p {
            Some(t("rsync.pw_chars").to_string())
        } else {
            None
        }
    };
    let err1 = Signal::derive(move || show.get().then(|| pw.with(|p| rule(p))).flatten());
    let err2 = Signal::derive(move || (show.get() && pw.get() != pw2.get()).then(|| t("pw.mismatch").to_string()));
    let u = user.clone();
    let save = move || {
        show.set(true);
        if err1.get_untracked().is_some() || err2.get_untracked().is_some() {
            return;
        }
        busy.set(true);
        error.set(None);
        let body = RsyncPasswordSet { password: Some(pw.get_untracked()) };
        let u = u.clone();
        spawn_local(async move {
            let url = format!("/api/v1/services/rsync/password/{}", api::encode(&u));
            match api::post::<_, RsyncPasswordResult>(&url, Some(&body)).await {
                Ok(_) => {
                    toast(Tone::Ok, t("rsync.pw_saved").to_string());
                    close.run(());
                    done.run(());
                }
                Err(e) => {
                    let _ = error.try_set(Some(e.text()));
                }
            }
            let _ = busy.try_set(false);
        });
    };
    let save2 = save.clone();
    let body = view! {
        <form class="form" on:submit=move |ev| { ev.prevent_default(); save2(); }>
            <p class="dialog-text">{tr("rsync.pw_help")}</p>
            {text_field("rsync.pw_new", Signal::derive(move || pw.get()), Callback::new(move |v| pw.set(v)), err1, In { kind: "password", autocomplete: "new-password", maxlength: 128, ..In::default() })}
            {text_field("rsync.pw_again", Signal::derive(move || pw2.get()), Callback::new(move |v| pw2.set(v)), err2, In { kind: "password", autocomplete: "new-password", maxlength: 128, ..In::default() })}
            {crate::form::form_error(error)}
            <button type="submit" hidden=true></button>
        </form>
    }
    .into_any();
    let foot = view! {
        <button type="button" class="btn ghost" disabled=move || busy.get() on:click=move |_| close.run(())>{tr("cancel")}</button>
        <button type="button" class="btn primary" disabled=move || busy.get() on:click=move |_| save()>{crate::form::spinner(busy)}{tr("save")}</button>
    }
    .into_any();
    ui::dialog(DlgKind::Normal, Signal::stored(tf("rsync.pw_title", &[("user", &user)])), close, body, Some(foot))
}

/// A generated password, shown once.
fn shown_dialog(user: String, password: String, close: Callback<()>) -> AnyView {
    let body = view! {
        <p class="dialog-text">{tr("rsync.pw_once")}</p>
        <div class="rsync-cmd">
            <code class="secret mono">{password.clone()}</code>
            {ui::copy_button("rsync.copy", password)}
        </div>
    }
    .into_any();
    let foot = ui::close_foot(close);
    ui::dialog(DlgKind::Normal, Signal::stored(tf("rsync.pw_title", &[("user", &user)])), close, body, Some(foot))
}

/// Users with rsync access and their rsync password.
pub fn accounts(r: Remote<RsyncState>) -> AnyView {
    let dl = PwDialogs::new(Callback::new(move |_| r.reload()));
    let table = move || {
        let rows = r.data.with(|s| s.as_ref().map(|s| s.accounts.clone()).unwrap_or_default());
        if rows.is_empty() {
            return view! {
                <p class="muted table-none">{tr("rsync.no_accounts")}</p>
                <p class="field-help">{tr("rsync.accounts_help")}" "<a class="link-strong" href="/users">{tr("nav.users")}</a></p>
            }
            .into_any();
        }
        view! {
            {ui::table("rsync-accounts", &["users.name", "rsync.password", ""], rows.into_iter().map(|a| {
                let status = if a.password_set {
                    ui::status(Tone::Ok, t("rsync.pw_is_set").to_string())
                } else {
                    ui::status(Tone::Warn, t("rsync.pw_not_set").to_string())
                };
                ui::row(vec![
                    ui::cell("users.name", "", view! { <span class="link-strong">{a.user.clone()}</span>{a.disabled.then(|| view! { " "<span class="chip">{tr("users.st_disabled")}</span> })} }.into_any()),
                    ui::cell("rsync.password", "", status),
                    ui::actions(password_actions(a.user.clone(), a.password_set, dl)),
                ])
            }).collect::<Vec<_>>())}
            <p class="field-help">{tr("rsync.accounts_help")}</p>
        }
        .into_any()
    };
    view! { {table}{dl.view()} }.into_any()
}

/// One user's rsync password in the user editor (the account must have rsync access applied).
pub fn user_password(user: String) -> AnyView {
    let r = Remote::<RsyncState>::new("/api/v1/services/rsync");
    let dl = PwDialogs::new(Callback::new(move |_| r.reload()));
    view! {
        <p class="field-help">{tr("rsync.pw_user_help")}</p>
        {move || r.gate(2).unwrap_or_else(|| {
            let acc = r.data.with(|s| s.as_ref().and_then(|s| s.accounts.iter().find(|a| a.user == user).cloned()));
            match acc {
                None => view! { <p class="field-help">{tr("rsync.pw_apply_first")}</p> }.into_any(),
                Some(a) => view! {
                    <div class="chips">{if a.password_set {
                        ui::status(Tone::Ok, t("rsync.pw_is_set").to_string())
                    } else {
                        ui::status(Tone::Warn, t("rsync.pw_not_set").to_string())
                    }}</div>
                    {password_actions(a.user.clone(), a.password_set, dl)}
                }
                .into_any(),
            }
        })}
        {dl.view()}
    }
    .into_any()
}

fn access_key(a: EffectiveAccess) -> &'static str {
    match a {
        EffectiveAccess::Rw => "rw",
        EffectiveAccess::Ro => "ro",
        EffectiveAccess::Deny => "deny",
        EffectiveAccess::None => "-",
    }
}

/// The modules: share, folder, who may use it, its caps.
pub fn modules(r: Remote<RsyncState>) -> AnyView {
    let rows = r.data.with(|s| s.as_ref().map(|s| s.modules.clone()).unwrap_or_default());
    if rows.is_empty() {
        return view! {
            <p class="muted table-none">{tr("rsync.no_modules")}</p>
            <p class="field-help">{tr("rsync.modules_help")}</p>
        }
        .into_any();
    }
    view! {
        {ui::table("rsync-modules", &["shares.name", "shares.path", "rsync.users", "rsync.caps"], rows.into_iter().map(|m| {
            let caps: Vec<&'static str> = [
                (m.rsync.read_only, "perm.ro"),
                (m.rsync.keep_owners, "rsync.cap_owners"),
                (!m.rsync.allow_delete, "rsync.cap_no_delete"),
            ]
            .into_iter()
            .filter_map(|(on, k)| on.then_some(k))
            .collect();
            let maxc = m.rsync.max_connections;
            let href = format!("/shares?edit={}&tab=4", api::encode(&m.share));
            ui::row(vec![
                ui::cell("shares.name", "", view! { <a class="link-strong" href=href>{m.share.clone()}</a> }.into_any()),
                ui::cell("shares.path", "mono", view! { {m.path.clone()} }.into_any()),
                ui::cell("rsync.users", "", view! {
                    <div class="chips">
                        {if m.users.is_empty() {
                            view! { <span class="muted small">{tr("rsync.nobody")}</span> }.into_any()
                        } else {
                            m.users.iter().map(|u| {
                                let cls = if u.access == EffectiveAccess::Deny { "chip err" } else { "chip" };
                                view! { <span class=cls>{format!("{} {}", u.user, access_key(u.access))}</span> }
                            }).collect_view().into_any()
                        }}
                    </div>
                }.into_any()),
                ui::cell("rsync.caps", "", view! {
                    <div class="chips">
                        {caps.into_iter().map(|k| view! { <span class="chip">{tr(k)}</span> }).collect_view()}
                        {(maxc > 0).then(|| view! { <span class="chip">{tf("rsync.cap_max", &[("n", &maxc.to_string())])}</span> })}
                    </div>
                }.into_any()),
            ])
        }).collect::<Vec<_>>())}
        <p class="field-help">{tr("rsync.modules_help")}</p>
    }
    .into_any()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn networks() {
        assert!(valid_net("192.0.2.7"));
        assert!(valid_net("192.0.2.0/24"));
        assert!(valid_net("2001:db8::/32"));
        assert!(!valid_net("192.0.2.0/33"));
        assert!(!valid_net("nas-host"));
        assert_eq!(parse_nets("192.0.2.1, 10.0.0.0/8\n fd00::/8"), ["192.0.2.1", "10.0.0.0/8", "fd00::/8"]);
    }
}
