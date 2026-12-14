//! Users & Groups (DSM Control Panel › User & Group, TrueNAS Credentials › Local Users): local
//! Linux accounts managed by rynasd. Tables with search, a side drawer to create or edit,
//! password with strength meter, deletion with confirmation, group members editor. Every write
//! stages a pending change (`/config/apply` applies it).

use leptos::prelude::*;
use leptos::task::spawn_local;
use wasm_bindgen::JsCast;
use rynas_api_types::{AdoptRequest, GroupRequest, GroupView, HOME_SYSTEM, IdKind, StagedChanges, HomesState, LocalGroup, LocalUser, PasswordRequest, PendingOp, ShellAccess, UserBadge, UserStatus, UserView};

use crate::api::{self, ApiErr};
use crate::form::{self, In, lens, lens_bool, save_bar, search_box, select_field, switch, switch_lockable, tabs, text_field};
use crate::i18n::{t, tf, tr};
use crate::icons::{self, Icon};
use crate::toast::{saved_applied, saved_pending, toast};
use crate::ui::{self, Confirm, EmptyState, PageHeader, Remote, Tone, confirm, drawer};
use super::user_homes::{MoveAsk, move_dialog, place_of, place_select, places};
use super::user_ids::{IdAsk, id_dialog};

/// `[a-z_][a-z0-9_-]{0,31}` (user and group names).
pub fn valid_account_name(n: &str) -> bool {
    let b = n.as_bytes();
    !b.is_empty()
        && b.len() <= 32
        && (b[0].is_ascii_lowercase() || b[0] == b'_')
        && b.iter().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'_' || *c == b'-')
}

fn valid_email(e: &str) -> bool {
    e.is_empty() || (!e.contains(char::is_whitespace) && e.split_once('@').is_some_and(|(a, b)| !a.is_empty() && b.contains('.') && !b.ends_with('.')))
}

fn valid_date(d: &str) -> bool {
    let b = d.as_bytes();
    d.is_empty() || (b.len() == 10 && b[4] == b'-' && b[7] == b'-' && d.chars().enumerate().all(|(i, c)| i == 4 || i == 7 || c.is_ascii_digit()))
}

/// Days since 1970-01-01 of a `YYYY-MM-DD` date, as the shadow file counts an expiry; None
/// when it is not one.
fn date_days(d: &str) -> Option<i64> {
    if d.len() != 10 || !valid_date(d) {
        return None;
    }
    let (y, m, day) = (d[0..4].parse::<i64>().ok()?, d[5..7].parse::<i64>().ok()?, d[8..10].parse::<i64>().ok()?);
    if !(1..=12).contains(&m) || !(1..=31).contains(&day) {
        return None;
    }
    // days from the civil date (proleptic Gregorian calendar)
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * ((m + 9) % 12) + 2) / 5 + day - 1;
    Some(era * 146_097 + yoe * 365 + yoe / 4 - yoe / 100 + doy - 719_468)
}

/// The expiry `d` would end your own account by now (`now_ms`): the account stops working on
/// its expiry day, so the server refuses today or earlier (`self_lockout`, UTC days as it counts).
fn expires_too_soon(d: &str, now_ms: f64) -> bool {
    date_days(d).is_some_and(|x| x <= (now_ms / 86_400_000.0).floor() as i64)
}

/// `name` is the signed-in user.
fn is_me(name: &str) -> bool {
    crate::auth::auth().session.with_untracked(|s| s.as_ref().is_some_and(|s| s.user.username == name))
}

/// Error text of a field: the client rule when broken (after a save attempt or once the
/// field has text), else the server's error for that field.
fn field_err(
    show: RwSignal<bool>,
    server: RwSignal<Option<(String, String)>>,
    name: &'static str,
    value: Signal<String>,
    rule: fn(&str) -> bool,
    key: &'static str,
) -> Signal<Option<String>> {
    Signal::derive(move || {
        let v = value.get();
        if (show.get() || !v.is_empty()) && !rule(&v) {
            return Some(t(key).to_string());
        }
        server.with(|s| s.as_ref().filter(|(f, _)| f == name).map(|(_, m)| m.clone()))
    })
}

/// Records a failed write: inline when the server names a field, else in the form banner.
fn fail(e: &ApiErr, server: RwSignal<Option<(String, String)>>, error: RwSignal<Option<String>>) {
    match e.field() {
        Some(f) => {
            server.set(Some((f.to_string(), e.text())));
            error.set(Some(t("form.check").to_string()));
        }
        None => error.set(Some(e.text())),
    }
}

#[component]
pub fn Users() -> impl IntoView {
    let tab = crate::ui::tab_signal(3, 0);
    let users = Remote::<Vec<UserView>>::with_config("/api/v1/users");
    let groups = Remote::<Vec<GroupView>>::with_config("/api/v1/groups");
    let homes = Remote::<HomesState>::with_config("/api/v1/services/homes");
    view! {
        <div class="page">
            <PageHeader icon=icons::USERS title="nav.users" subtitle="users.subtitle" />
            <section class="card widget w-12">
                {tabs("ug", &["users.tab_users", "users.tab_groups", "users.tab_homes"], tab, "nav.users")}
                <div role="tabpanel" id="ug-p0" aria-labelledby="ug-t0" hidden=move || tab.get() != 0>{users_panel(users, groups, homes)}</div>
                <div role="tabpanel" id="ug-p1" aria-labelledby="ug-t1" hidden=move || tab.get() != 1>{groups_panel(users, groups)}</div>
                <div role="tabpanel" id="ug-p2" aria-labelledby="ug-t2" hidden=move || tab.get() != 2>{super::user_homes::homes_panel(homes)}</div>
            </section>
        </div>
    }
}

// ------------------------------------------------------------------ users

#[derive(Clone)]
struct UserEdit {
    user: LocalUser,
    status: Option<UserStatus>,
    /// Open on the password section.
    password: bool,
}

fn user_status(s: &UserStatus) -> (Tone, &'static str) {
    let has = |b: UserBadge| s.badges.contains(&b);
    if has(UserBadge::Missing) {
        (Tone::Err, "users.st_missing")
    } else if has(UserBadge::Disabled) {
        (Tone::Unknown, "users.st_disabled")
    } else if has(UserBadge::Expired) {
        (Tone::Warn, "users.st_expired")
    } else if s.needs_password || has(UserBadge::SmbPasswordReset) {
        (Tone::Warn, "users.st_password")
    } else if !s.managed && s.pending.is_none() {
        (Tone::Unknown, "users.st_unmanaged")
    } else {
        (Tone::Ok, "users.st_active")
    }
}

fn shell_key(s: ShellAccess) -> &'static str {
    match s {
        ShellAccess::None => "users.shell_none",
        ShellAccess::Sftp => "users.shell_sftp",
        ShellAccess::Shell => "users.shell_shell",
    }
}

fn users_panel(users: Remote<Vec<UserView>>, groups: Remote<Vec<GroupView>>, homes: Remote<HomesState>) -> AnyView {
    let q = RwSignal::new(String::new());
    let edit = RwSignal::new(None::<UserEdit>);
    let del = RwSignal::new(None::<String>);
    // a home move asked from the editor (it runs after the editor closes)
    let mv = RwSignal::new(None::<MoveAsk>);
    // a UID change or file takeover asked from the editor (it opens after the editor closes)
    let ids = RwSignal::new(None::<IdAsk>);
    let create = move || edit.set(Some(UserEdit { user: LocalUser::default(), status: None, password: false }));

    let table = move || {
        if let Some(v) = users.gate(5) {
            return v;
        }
        let needle = q.get().to_lowercase();
        let rows: Vec<UserView> = users.data.with(|d| {
            d.iter()
                .flatten()
                .filter(|u| {
                    needle.is_empty()
                        || u.user.name.contains(&needle)
                        || u.user.full_name.to_lowercase().contains(&needle)
                        || u.user.email.to_lowercase().contains(&needle)
                })
                .cloned()
                .collect()
        });
        if rows.is_empty() {
            return if needle.is_empty() {
                view! {
                    <EmptyState icon=icons::USERS title=Signal::derive(|| t("users.empty").to_string()) text=Signal::derive(|| t("users.empty_text").to_string())>
                        <button class="btn primary" on:click=move |_| create()><Icon icon=icons::USER_PLUS size=16 />{tr("users.create")}</button>
                    </EmptyState>
                }
                .into_any()
            } else {
                view! { <p class="muted table-none">{tr("table.no_match")}</p> }.into_any()
            };
        }
        view! {
            {ui::table("", &["users.name", "users.email", "users.groups", "users.access", "col.status", ""], rows.into_iter().map(|v| user_row(v, edit, del)).collect::<Vec<_>>())}
        }
        .into_any()
    };

    let editor = move || {
        edit.get().map(|e| {
            let names: Vec<String> = groups.data.with_untracked(|g| g.iter().flatten().map(|g| g.group.name.clone()).collect());
            let hs = homes.data.get_untracked();
            user_editor(e, names, hs, Callback::new(move |a| mv.set(Some(a))), Callback::new(move |a| ids.set(Some(a))), Callback::new(move |_| edit.set(None)))
        })
    };
    let mover = move || {
        mv.get().map(|a| {
            let done = Callback::new(move |_| {
                homes.reload();
                users.reload();
            });
            move_dialog(a, homes, Callback::new(move |_| mv.set(None)), done)
        })
    };

    let deleter = move || del.get().map(|name| user_delete_dialog(name, Callback::new(move |_| del.set(None))));
    let id_changer = move || ids.get().map(|a| id_dialog(a, Callback::new(move |_| ids.set(None)), Callback::new(move |_| users.reload()), Callback::new(move |a| ids.set(Some(a)))));

    view! {
        <div class="toolbar">
            {search_box("users.search", q)}
            <button class="btn primary" on:click=move |_| create()>
                <Icon icon=icons::USER_PLUS size=16 /><span class="btn-label">{tr("users.create")}</span>
            </button>
        </div>
        {move || adopt_banner(
            users.data.with(|d| d.iter().flatten().filter(|u| !u.status.managed && u.status.pending.is_none() && u.status.on_system).count()),
            "/api/v1/users/adopt",
            "users.adopt_banner",
            "users.adopted",
        )}
        {table}
        {editor}
        {deleter}
        {mover}
        {id_changer}
    }
    .into_any()
}

fn user_row(v: UserView, edit: RwSignal<Option<UserEdit>>, del: RwSignal<Option<String>>) -> AnyView {
    let u = &v.user;
    let (tone, key) = user_status(&v.status);
    let name = u.name.clone();
    let deleting = v.status.pending == Some(PendingOp::Delete);
    // the server refuses deleting your own account
    let own = is_me(&u.name);
    let no_delete = deleting || own;
    let del_title = if own { t("users.own_account_help") } else { t("delete") };
    let can_password = v.status.on_system && !deleting;
    let more = u.groups.len().saturating_sub(3);
    let groups: Vec<String> = u.groups.iter().take(3).cloned().collect();
    let open = {
        let v = v.clone();
        move |password: bool| edit.set(Some(UserEdit { user: v.user.clone(), status: Some(v.status.clone()), password }))
    };
    let open2 = open.clone();
    let open3 = open.clone();
    let name_label = format!("{} {}", t("edit"), u.name);
    let pw_label = format!("{} {}", t("users.set_password"), u.name);
    let del_label = format!("{} {}", t("delete"), u.name);
    ui::row(vec![
        ui::cell("users.name", "", view! {
            <div class="cell-main">
                <button class="link-strong mono" aria-label=name_label disabled=deleting on:click=move |_| open(false)>{u.name.clone()}</button>
                <span class="cell-sub">{u.full_name.clone()}</span>
            </div>
        }
        .into_any()),
        ui::cell("users.email", "muted", view! { {u.email.clone()} }.into_any()),
        ui::cell("users.groups", "", view! {
            <div class="chips">
                {groups.into_iter().map(|g| view! { <span class="chip">{g}</span> }).collect_view()}
                {(more > 0).then(|| view! { <span class="chip">{format!("+{more}")}</span> })}
            </div>
        }
        .into_any()),
        ui::cell("users.access", "", view! {
            <div class="chips">
                {u.admin.then(|| view! { <span class="chip accent">{tr("users.admin_chip")}</span> })}
                {u.smb.then(|| view! { <span class="chip">"SMB"</span> })}
                {u.rsync.then(|| view! { <span class="chip">"rsync"</span> })}
                {(u.shell != ShellAccess::None).then(|| view! { <span class="chip">{tr(shell_key(u.shell))}</span> })}
            </div>
        }
        .into_any()),
        ui::cell("col.status", "", view! { <div class="chips">{(v.status.pending != Some(PendingOp::Add)).then(|| ui::status(tone, t(key).to_string()))}{ui::pending_status(v.status.pending)}</div> }.into_any()),
        ui::actions(view! {
            <button class="icon-btn sm" title=tr("edit") aria-label=format!("{} {}", t("edit"), u.name) disabled=deleting on:click=move |_| open2(false)>
                <Icon icon=icons::PENCIL size=16 />
            </button>
            <button class="icon-btn sm" title=tr("users.set_password") aria-label=pw_label disabled=!can_password on:click=move |_| open3(true)>
                <Icon icon=icons::KEY size=16 />
            </button>
            <button class="icon-btn sm danger" title=del_title aria-label=del_label disabled=no_delete on:click=move |_| del.set(Some(name.clone()))>
                <Icon icon=icons::TRASH_2 size=16 />
            </button>
        }
        .into_any()),
    ])
}

const SHELL_OPTS: &[(&str, &str)] = &[("none", "users.shell_none"), ("sftp", "users.shell_sftp"), ("shell", "users.shell_shell")];

/// Users or groups that rynas does not yet manage. One click adopts them as they are.
fn adopt_banner(n: usize, url: &'static str, banner_key: &'static str, adopted_key: &'static str) -> Option<AnyView> {
    (n > 0).then(|| {
        let busy = RwSignal::new(false);
        let error = RwSignal::new(None::<String>);
        let go = move |_| {
            busy.set(true);
            spawn_local(async move {
                match api::post::<_, StagedChanges>(url, Some(&AdoptRequest::default())).await {
                    // nothing staged: applied at once (rynas had never applied users)
                    Ok(st) if st.staged == 0 => {
                        crate::config::changed();
                        toast(Tone::Ok, t(adopted_key).to_string());
                    }
                    Ok(_) => {
                        if crate::config::apply_now(&[crate::config::keys::USERS], error).await {
                            toast(Tone::Ok, t(adopted_key).to_string());
                        }
                    }
                    Err(e) => {
                        let _ = error.try_set(Some(e.text()));
                    }
                }
                let _ = busy.try_set(false);
            });
        };
        ui::note(Tone::Info, icons::INFO, view! {
            <span>{crate::i18n::tn(banner_key, n as u64, &[])}</span>
            <div class="sec-actions">
                <button type="button" class="btn ghost" disabled=move || busy.get() on:click=go>{crate::form::spinner(busy)}{tr("users.adopt_all")}</button>
            </div>
            {crate::form::form_error(error)}
        }
        .into_any())
    })
}

/// Current id with the buttons of the id dialog (a managed account on the system).
fn id_row(label: &'static str, ask: IdAsk, change_key: &'static str, on_ids: Callback<IdAsk>, close: Callback<()>) -> AnyView {
    let a2 = IdAsk { change: false, ..ask.clone() };
    view! {
        <dl class="kvs">{ui::kv_row(label, Signal::stored(ask.current.to_string()), "mono tnum")}</dl>
        <div class="sec-actions">
            <button type="button" class="btn ghost" on:click=move |_| { close.run(()); on_ids.run(ask.clone()); }>{tr(change_key)}</button>
            <button type="button" class="btn ghost" on:click=move |_| { close.run(()); on_ids.run(a2.clone()); }>{tr("ids.reown")}</button>
        </div>
    }
    .into_any()
}

fn id_ok(n: u32) -> bool {
    n == 0 || (rynas_api_types::LOCAL_ID_MIN..=rynas_api_types::LOCAL_ID_MAX).contains(&n)
}

/// Optional id of a new account: empty = the next free one.
fn id_field(label: &'static str, help: &'static str, value: Signal<String>, set: Callback<String>) -> AnyView {
    let err = Signal::derive(move || {
        let v = value.get();
        let ok = v.is_empty() || v.parse::<u32>().is_ok_and(|n| n != 0 && id_ok(n));
        (!ok).then(|| t("users.uid_range").to_string())
    });
    text_field(label, value, set, err, In { kind: "number", help: Some(help), mono: true, maxlength: 5, ..In::default() })
}

fn id_text(id: u32) -> String {
    if id == 0 { String::new() } else { id.to_string() }
}

fn user_editor(e: UserEdit, all_groups: Vec<String>, homes: Option<HomesState>, on_move: Callback<MoveAsk>, on_ids: Callback<IdAsk>, close: Callback<()>) -> AnyView {
    let is_new = e.status.is_none();
    let on_system = e.status.as_ref().is_some_and(|s| s.on_system);
    let unmanaged = e.status.as_ref().is_some_and(|s| !s.managed && s.pending.is_none());
    let managed = e.status.as_ref().is_some_and(|s| s.managed);
    let d = RwSignal::new(e.user.clone());
    let show = RwSignal::new(false);
    let server = RwSignal::new(None::<(String, String)>);
    let busy = RwSignal::new(false);
    let error = RwSignal::new(None::<String>);

    let (name, set_name) = lens(d, |u| u.name.clone(), |u, v| u.name = v.trim().to_ascii_lowercase());
    let (full, set_full) = lens(d, |u| u.full_name.clone(), |u, v| u.full_name = v);
    let (email, set_email) = lens(d, |u| u.email.clone(), |u, v| u.email = v.trim().to_string());
    let (descr, set_descr) = lens(d, |u| u.description.clone(), |u, v| u.description = v);
    let (expires, set_expires) = lens(d, |u| u.expires.clone().unwrap_or_default(), |u, v| u.expires = (!v.is_empty()).then_some(v));
    let (shell, set_shell) = lens(
        d,
        |u| match u.shell {
            ShellAccess::None => "none".into(),
            ShellAccess::Sftp => "sftp".into(),
            ShellAccess::Shell => "shell".into(),
        },
        |u, v| {
            u.shell = match v.as_str() {
                "sftp" => ShellAccess::Sftp,
                "shell" => ShellAccess::Shell,
                _ => ShellAccess::None,
            }
        },
    );
    let (admin, set_admin) = lens_bool(d, |u| u.admin, |u, v| u.admin = v);
    let (smb, set_smb) = lens_bool(d, |u| u.smb, |u, v| u.smb = v);
    let (rsync_on, set_rsync) = lens_bool(d, |u| u.rsync, |u, v| u.rsync = v);
    let (disabled, set_disabled) = lens_bool(d, |u| u.disabled, |u, v| u.disabled = v);
    // a typed value that is not a number keeps the field invalid (u32::MAX is out of range)
    let (uid, set_uid) = lens(d, |u| id_text(u.uid), |u, v| u.uid = if v.trim().is_empty() { 0 } else { v.trim().parse().unwrap_or(u32::MAX) });

    let name_err = field_err(show, server, "name", name, valid_account_name, "v.account_name");
    let full_err = field_err(show, server, "full_name", full, |s| !s.contains([':', ',']), "v.full_name");
    let email_err = field_err(show, server, "email", email, valid_email, "v.email");
    let exp_err = field_err(show, server, "expires", expires, valid_date, "v.date");
    // your own account: nothing that would lock you out of rynas (the server refuses it with
    // `self_lockout`): not disabled, no expiry today or earlier, admin not taken away here
    let own = !is_new && is_me(&e.user.name);
    let exp_err = if own {
        Signal::derive(move || exp_err.get().or_else(|| expires.with(|d| expires_too_soon(d, js_sys::Date::now())).then(|| t("err.self_lockout").to_string())))
    } else {
        exp_err
    };
    let lock_admin = own && e.user.admin;
    let none = Signal::derive(|| None::<String>);

    // where the home is or goes: a volume or the system disk
    let hs = homes.unwrap_or_default();
    let mine = hs.homes.iter().find(|h| h.user == e.user.name).cloned();
    let (here, place_opts) = if is_new {
        let mut o: Vec<(String, String)> = if hs.settings.enabled {
            hs.volumes
                .iter()
                .map(|v| (v.path.clone(), tf("homes.volume_opt", &[("path", &v.path), ("fs", &v.fs_type), ("free", &crate::i18n::bytes(v.avail_bytes))])))
                .collect()
        } else {
            Vec::new()
        };
        o.push((HOME_SYSTEM.to_string(), t("homes.dest_system").to_string()));
        let want = if hs.settings.enabled && !hs.settings.volume.is_empty() { hs.settings.volume.clone() } else { HOME_SYSTEM.to_string() };
        // the default volume not offered (not mounted): the first place, sent as chosen
        let here = if o.iter().any(|(v, _)| *v == want) {
            want
        } else {
            let first = o[0].0.clone();
            d.update_untracked(|u| u.home_volume = first.clone());
            first
        };
        (here, o)
    } else {
        match mine.as_ref().filter(|m| m.moved.is_none() && on_system) {
            Some(m) => {
                let here = place_of(m);
                let mut o = places(&hs);
                // where it is now, also when that place is not offered as a destination
                if !o.iter().any(|(v, _)| *v == here) {
                    o.insert(0, (here.clone(), tf("homes.dest_here", &[("path", &m.home)])));
                }
                (here, o)
            }
            None => (String::new(), Vec::new()),
        }
    };
    let place = RwSignal::new(here.clone());
    let place_field = (place_opts.len() > 1).then(|| {
        let set = Callback::new(move |v: String| {
            if is_new {
                let hv = v.clone();
                d.update(|u| u.home_volume = hv);
            }
            place.set(v);
        });
        place_select("users.home_place", Some(if is_new { "users.home_place_help" } else { "users.home_move_help" }), place_opts, place.into(), set)
    });
    let user_name = e.user.name.clone();
    let move_ask = move || (!is_new && place.get_untracked() != here).then(|| MoveAsk { users: vec![user_name.clone()], to: place.get_untracked() });
    let original = e.user.clone();

    let valid = move || d.with(|u| (!is_new || valid_account_name(&u.name)) && !u.full_name.contains([':', ',']) && valid_email(&u.email) && (!is_new || id_ok(u.uid)));
    let save = Callback::new(move |_| {
        // Enter in a field submits the form also while the Save button is disabled
        if busy.get_untracked() {
            return;
        }
        show.set(true);
        server.set(None);
        if !valid() || !exp_err.with_untracked(Option::is_none) {
            error.set(Some(t("form.check").to_string()));
            return;
        }
        let ask = move_ask();
        let body = d.get_untracked();
        // only the place changed: straight to the move
        if let Some(a) = ask.clone()
            && body == original
        {
            close.run(());
            on_move.run(a);
            return;
        }
        busy.set(true);
        error.set(None);
        spawn_local(async move {
            let r = if is_new {
                api::post::<_, UserView>("/api/v1/users", Some(&body)).await
            } else {
                api::put::<_, UserView>(&format!("/api/v1/users/{}", api::encode(&body.name)), &body).await
            };
            match r {
                Ok(_) => {
                    if crate::config::apply_now(&[crate::config::keys::USERS], error).await {
                        saved_applied();
                        close.try_run(());
                        if let Some(a) = ask {
                            on_move.try_run(a);
                        }
                    }
                }
                Err(e) => fail(&e, server, error),
            }
            let _ = busy.try_set(false);
        });
    });

    let title = {
        let n = e.user.name.clone();
        Signal::derive(move || if is_new { t("users.create").to_string() } else { tf("users.edit_title", &[("name", &n)]) })
    };

    let group_list = view! {
        <fieldset class="fieldset">
            <legend class="field-label">{tr("users.groups")}</legend>
            {if all_groups.is_empty() {
                view! { <p class="field-help">{tr("users.no_groups")}</p> }.into_any()
            } else {
                view! {
                    <div class="check-grid">
                        {all_groups.into_iter().map(|g| {
                            let g2 = g.clone();
                            let g3 = g.clone();
                            view! {
                                <label class="check">
                                    <input
                                        type="checkbox"
                                        prop:checked=move || d.with(|u| u.groups.contains(&g2))
                                        on:change=move |ev| {
                                            let on = event_target_checked(&ev);
                                            let g = g3.clone();
                                            d.update(|u| {
                                                u.groups.retain(|x| *x != g);
                                                if on {
                                                    u.groups.push(g);
                                                }
                                            });
                                        }
                                    />
                                    <span class="mono">{g}</span>
                                </label>
                            }
                        }).collect_view()}
                    </div>
                }.into_any()
            }}
        </fieldset>
    };

    let password = if is_new {
        view! { <p class="sec-note"><Icon icon=icons::INFO size=16 />{tr("pw.after_apply")}</p> }.into_any()
    } else if on_system {
        password_section(e.user.name.clone(), e.password)
    } else {
        view! { <p class="sec-note"><Icon icon=icons::INFO size=16 />{tr("pw.not_applied")}</p> }.into_any()
    };

    let trust_base = format!("/api/v1/users/{}/trusted-browsers", api::encode(&e.user.name));
    let body = view! {
        <form class="form" on:submit=move |ev| { ev.prevent_default(); save.run(()); }>
            <h3 class="form-section">{tr("users.sec_info")}</h3>
            {unmanaged.then(|| ui::note(Tone::Info, icons::INFO, view! { <span>{tr("users.unmanaged_note")}</span> }.into_any()))}
            {is_new.then(|| text_field("users.name", name, set_name, name_err, In { help: Some("users.name_help"), mono: true, maxlength: 32, ..In::default() }))}
            {is_new.then(|| id_field("users.uid", "users.uid_help", uid, set_uid))}
            {(managed && on_system).then(|| id_row("users.uid", IdAsk { kind: IdKind::User, name: e.user.name.clone(), current: e.user.uid, change: true, preset: None }, "ids.change_uid", on_ids, close))}
            {text_field("users.full_name", full, set_full, full_err, In { autocomplete: "name", ..In::default() })}
            {text_field("users.email", email, set_email, email_err, In { kind: "email", help: Some("users.email_help"), autocomplete: "email", ..In::default() })}
            {text_field("users.description", descr, set_descr, none, In::default())}
            {group_list}
            // where the home is; another place starts a home move after saving
            {(!is_new && !e.user.home.is_empty()).then(|| view! {
                <dl class="kvs">{ui::kv_row("users.home", Signal::stored(e.user.home.clone()), "mono")}</dl>
            })}
            {place_field}
            <h3 class="form-section">{tr("users.sec_access")}</h3>
            {switch_lockable("users.admin", Some(if lock_admin { "users.own_account_help" } else { "users.admin_help" }), admin, set_admin, lock_admin)}
            {switch("users.smb", Some("users.smb_help"), smb, set_smb)}
            {select_field("users.shell", Some("users.shell_help"), SHELL_OPTS, shell, set_shell)}
            {switch("users.rsync", Some("users.rsync_help"), rsync_on, set_rsync)}
            {switch_lockable("users.disabled", Some(if own { "users.own_account_help" } else { "users.disabled_help" }), disabled, set_disabled, own)}
            {text_field("users.expires", expires, set_expires, exp_err, In { kind: "date", help: Some("users.expires_help"), ..In::default() })}
            <button type="submit" hidden=true></button>
        </form>
        <h3 class="form-section">{tr("users.sec_password")}</h3>
        {password}
        // the rsync daemon's own password of this user (never shown back)
        {(!is_new && on_system && e.user.rsync).then(|| view! {
            <h3 class="form-section">{tr("rsync.password")}</h3>
            {crate::pages::rsync::user_password(e.user.name.clone())}
        })}
        // the browsers this user remembered at a sign-in with the code
        {(!is_new && on_system).then(|| view! {
            <h3 class="form-section">{tr("trust.title")}</h3>
            <crate::pages::trusted::TrustedBrowsersList base=trust_base.clone() own=false />
        })}
    }
    .into_any();
    let foot = save_bar(busy, Signal::derive(|| true), if is_new { "create" } else if unmanaged { "users.adopt" } else { "save" }, close, save, error);
    drawer(title, close, body, foot)
}

/// Set a user's password (task `user.password`): strength meter, confirmation field, the
/// server's rules checked before sending.
fn password_section(user: String, focus: bool) -> AnyView {
    let pw = RwSignal::new(String::new());
    let pw2 = RwSignal::new(String::new());
    let busy = RwSignal::new(false);
    let error = RwSignal::new(None::<String>);
    let u2 = user.clone();
    let score = Signal::derive(move || {
        let p = pw.get();
        (!p.is_empty()).then(|| form::strength(&p, &u2))
    });
    let u3 = user.clone();
    let rule = Signal::derive(move || {
        let p = pw.get();
        (!p.is_empty()).then(|| form::password_problem(&p, &u3)).flatten().map(|k| t(k).to_string())
    });
    let mismatch = Signal::derive(move || (!pw2.get().is_empty() && pw.get() != pw2.get()).then(|| t("pw.mismatch").to_string()));
    let ok = move || !pw.get().is_empty() && rule.with(Option::is_none) && pw.get() == pw2.get();
    let submit = move || {
        if !ok() || busy.get_untracked() {
            return;
        }
        busy.set(true);
        error.set(None);
        let body = serde_json::to_string(&PasswordRequest { password: pw.get_untracked() }).ok();
        let user = user.clone();
        spawn_local(async move {
            // the change runs as a task (chpasswd, smbpasswd): follow it to its outcome
            let r = crate::tasks::run_task(&format!("/api/v1/users/{}/password", api::encode(&user)), body).await;
            let _ = busy.try_set(false);
            match r {
                Ok(task) if task.status == rynas_api_types::TaskStatus::Ok => {
                    let _ = pw.try_set(String::new());
                    let _ = pw2.try_set(String::new());
                    toast(Tone::Ok, tf("pw.done", &[("name", &user)]));
                }
                Ok(task) => toast(Tone::Err, crate::tasks::task_error(&task)),
                Err(e) if e.code() == rynas_api_types::error_codes::NOT_APPLIED => {
                    let _ = error.try_set(Some(t("pw.not_applied").to_string()));
                }
                Err(e) if e.status() == 401 => {}
                Err(e) => {
                    let _ = error.try_set(Some(e.text()));
                }
            }
        });
    };
    let submit2 = submit.clone();
    let p1 = text_field(
        "pw.new",
        Signal::derive(move || pw.get()),
        Callback::new(move |v| pw.set(v)),
        rule,
        In { kind: "password", autocomplete: "new-password", ..In::default() },
    );
    let p2 = text_field(
        "pw.confirm",
        Signal::derive(move || pw2.get()),
        Callback::new(move |v| pw2.set(v)),
        mismatch,
        In { kind: "password", autocomplete: "new-password", ..In::default() },
    );
    let form_ref = NodeRef::<leptos::html::Form>::new();
    if focus {
        // after the drawer has focused its first field
        request_animation_frame(move || {
            request_animation_frame(move || {
                if let Some(f) = form_ref.get_untracked()
                    && let Ok(Some(i)) = f.query_selector("input")
                {
                    let _ = i.unchecked_into::<web_sys::HtmlElement>().focus();
                }
            })
        });
    }
    view! {
        <form class="form pw-form" node_ref=form_ref on:submit=move |ev| { ev.prevent_default(); submit2(); }>
            {p1}
            {form::strength_meter(score)}
            {p2}
            <p class="field-help">{tr("pw.rules")}</p>
            {crate::form::form_error(error)}
            <div class="sec-actions">
                <button type="submit" class="btn ghost" disabled=move || busy.get() || !ok()>
                    {crate::form::spinner(busy)}<Icon icon=icons::KEY size=16 />{tr("users.set_password")}
                </button>
            </div>
        </form>
    }
    .into_any()
}

fn user_delete_dialog(name: String, close: Callback<()>) -> AnyView {
    let remove_home = RwSignal::new(false);
    let busy = RwSignal::new(false);
    let error = RwSignal::new(None::<String>);
    let n2 = name.clone();
    let typed = Signal::derive(move || remove_home.get().then(|| n2.clone()));
    let n3 = name.clone();
    let on_confirm = Callback::new(move |_| {
        busy.set(true);
        error.set(None);
        let rh = remove_home.get_untracked();
        let n = n3.clone();
        spawn_local(async move {
            let mut url = format!("/api/v1/users/{}?remove_home={rh}", api::encode(&n));
            if rh {
                url.push_str(&format!("&confirm={}", api::encode(&n)));
            }
            let r = api::delete_empty(&url).await;
            busy.set(false);
            match r {
                Ok(()) => {
                    saved_pending();
                    crate::config::changed();
                    close.try_run(());
                }
                Err(e) => error.set(Some(e.text())),
            }
        });
    });
    confirm(Confirm {
        title: tf("users.delete_title", &[("name", &name)]),
        text: t("users.delete_text").to_string(),
        action: "delete",
        danger: true,
        extra: Some(switch("users.remove_home", Some("users.remove_home_help"), remove_home.into(), Callback::new(move |v| remove_home.set(v)))),
        typed,
        busy,
        error,
        on_confirm,
        on_cancel: close,
    })
}

// ------------------------------------------------------------------ groups

fn groups_panel(users: Remote<Vec<UserView>>, groups: Remote<Vec<GroupView>>) -> AnyView {
    let q = RwSignal::new(String::new());
    let edit = RwSignal::new(None::<GroupView>);
    let del = RwSignal::new(None::<String>);
    let ids = RwSignal::new(None::<IdAsk>);
    let create = move || edit.set(Some(GroupView::default()));

    let table = move || {
        if let Some(v) = groups.gate(4) {
            return v;
        }
        let needle = q.get().to_lowercase();
        let rows: Vec<GroupView> = groups.data.with(|d| {
            d.iter()
                .flatten()
                .filter(|g| needle.is_empty() || g.group.name.contains(&needle) || g.group.description.to_lowercase().contains(&needle))
                .cloned()
                .collect()
        });
        if rows.is_empty() {
            return if needle.is_empty() {
                view! {
                    <EmptyState icon=icons::USERS_ROUND title=Signal::derive(|| t("groups.empty").to_string()) text=Signal::derive(|| t("groups.empty_text").to_string())>
                        <button class="btn primary" on:click=move |_| create()><Icon icon=icons::PLUS size=16 />{tr("groups.create")}</button>
                    </EmptyState>
                }
                .into_any()
            } else {
                view! { <p class="muted table-none">{tr("table.no_match")}</p> }.into_any()
            };
        }
        view! {
            {ui::table("", &["groups.name", "#groups.gid", "users.description", "groups.members", "col.status", ""], rows.into_iter().map(|g| {
                            let deleting = g.pending == Some(PendingOp::Delete);
                            let name = g.group.name.clone();
                            let g2 = g.clone();
                            let g3 = g.clone();
                            let more = g.members.len().saturating_sub(4);
                            let status = match (g.pending, g.managed) {
                                (Some(PendingOp::Add), _) => None,
                                (_, true) => Some(ui::status(Tone::Ok, t("users.st_active").to_string())),
                                _ => Some(ui::status(Tone::Unknown, t("users.st_unmanaged").to_string())),
                            };
                            ui::row(vec![
                                ui::cell("groups.name", "", view! { <button class="link-strong mono" disabled=deleting on:click=move |_| edit.set(Some(g2.clone()))>{g.group.name.clone()}</button> }.into_any()),
                                ui::cell("groups.gid", "num", view! { {(g.group.gid != 0).then(|| g.group.gid.to_string())} }.into_any()),
                                ui::cell("users.description", "muted", view! { {g.group.description.clone()} }.into_any()),
                                ui::cell("groups.members", "", view! {
                                    <div class="chips">
                                        {g.members.iter().take(4).map(|m| view! { <span class="chip mono">{m.clone()}</span> }).collect_view()}
                                        {(more > 0).then(|| view! { <span class="chip">{format!("+{more}")}</span> })}
                                        {g.members.is_empty().then(|| view! { <span class="muted small">{tr("groups.no_members")}</span> })}
                                    </div>
                                }
                                .into_any()),
                                ui::cell("col.status", "", view! { <div class="chips">{status}{ui::pending_status(g.pending)}</div> }.into_any()),
                                ui::actions(view! {
                                    <button class="icon-btn sm" title=tr("edit") aria-label=format!("{} {}", t("edit"), g.group.name) disabled=deleting on:click=move |_| edit.set(Some(g3.clone()))>
                                        <Icon icon=icons::PENCIL size=16 />
                                    </button>
                                    <button class="icon-btn sm danger" title=tr("delete") aria-label=format!("{} {}", t("delete"), g.group.name) disabled=deleting on:click=move |_| del.set(Some(name.clone()))>
                                        <Icon icon=icons::TRASH_2 size=16 />
                                    </button>
                                }
                                .into_any()),
                            ])
                        }).collect::<Vec<_>>())}
        }
        .into_any()
    };

    let editor = move || {
        edit.get().map(|g| {
            let names: Vec<String> = users.data.with_untracked(|u| u.iter().flatten().map(|u| u.user.name.clone()).collect());
            group_editor(g, names, Callback::new(move |a| ids.set(Some(a))), Callback::new(move |_| edit.set(None)))
        })
    };
    let deleter = move || {
        del.get().map(|name| {
            let busy = RwSignal::new(false);
            let error = RwSignal::new(None::<String>);
            let close = Callback::new(move |_| del.set(None));
            let n = name.clone();
            confirm(Confirm {
                title: tf("groups.delete_title", &[("name", &name)]),
                text: t("groups.delete_text").to_string(),
                action: "delete",
                danger: true,
                extra: None,
                typed: Signal::stored(None),
                busy,
                error,
                on_confirm: Callback::new(move |_| {
                    busy.set(true);
                    let n = n.clone();
                    spawn_local(async move {
                        let r = api::delete_empty(&format!("/api/v1/groups/{}", api::encode(&n))).await;
                        busy.set(false);
                        match r {
                            Ok(()) => {
                                saved_pending();
                                crate::config::changed();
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
        <div class="toolbar">
            {search_box("groups.search", q)}
            <button class="btn primary" on:click=move |_| create()>
                <Icon icon=icons::PLUS size=16 /><span class="btn-label">{tr("groups.create")}</span>
            </button>
        </div>
        {move || adopt_banner(
            groups.data.with(|d| d.iter().flatten().filter(|g| !g.managed && g.pending.is_none() && g.on_system).count()),
            "/api/v1/groups/adopt",
            "groups.adopt_banner",
            "groups.adopted",
        )}
        {table}
        {editor}
        {deleter}
        {move || ids.get().map(|a| id_dialog(a, Callback::new(move |_| ids.set(None)), Callback::new(move |_| { groups.reload(); users.reload(); }), Callback::new(move |a| ids.set(Some(a)))))}
    }
    .into_any()
}

fn group_editor(g: GroupView, all_users: Vec<String>, on_ids: Callback<IdAsk>, close: Callback<()>) -> AnyView {
    let is_new = g.group.name.is_empty();
    let unmanaged = !is_new && !g.managed && g.pending.is_none();
    let managed = g.managed && g.on_system;
    let d = RwSignal::new(g.group.clone());
    let members = RwSignal::new(g.members.clone());
    let show = RwSignal::new(false);
    let server = RwSignal::new(None::<(String, String)>);
    let busy = RwSignal::new(false);
    let error = RwSignal::new(None::<String>);
    let q = RwSignal::new(String::new());
    let (name, set_name) = lens(d, |g: &LocalGroup| g.name.clone(), |g, v| g.name = v.trim().to_ascii_lowercase());
    let (descr, set_descr) = lens(d, |g: &LocalGroup| g.description.clone(), |g, v| g.description = v);
    let (gid, set_gid) = lens(d, |g: &LocalGroup| id_text(g.gid), |g, v| g.gid = if v.trim().is_empty() { 0 } else { v.trim().parse().unwrap_or(u32::MAX) });
    let name_err = field_err(show, server, "name", name, valid_account_name, "v.account_name");
    let none = Signal::derive(|| None::<String>);

    let save = Callback::new(move |_| {
        // Enter in a field submits the form also while the Save button is disabled
        if busy.get_untracked() {
            return;
        }
        show.set(true);
        server.set(None);
        if is_new && !d.with_untracked(|g| valid_account_name(&g.name) && id_ok(g.gid)) {
            error.set(Some(t("form.check").to_string()));
            return;
        }
        busy.set(true);
        error.set(None);
        let body = GroupRequest { group: d.get_untracked(), members: Some(members.get_untracked()) };
        spawn_local(async move {
            let r = if is_new {
                api::post::<_, GroupView>("/api/v1/groups", Some(&body)).await
            } else {
                api::put::<_, GroupView>(&format!("/api/v1/groups/{}", api::encode(&body.group.name)), &body).await
            };
            match r {
                Ok(_) => {
                    if crate::config::apply_now(&[crate::config::keys::USERS], error).await {
                        saved_applied();
                        close.try_run(());
                    }
                }
                Err(e) => fail(&e, server, error),
            }
            let _ = busy.try_set(false);
        });
    });

    let n = g.group.name.clone();
    let title = Signal::derive(move || if is_new { t("groups.create").to_string() } else { tf("groups.edit_title", &[("name", &n)]) });
    let count = move || members.with(Vec::len);
    let total = all_users.len();
    let list = all_users
        .into_iter()
        .map(|u| {
            let (u2, u3, u4) = (u.clone(), u.clone(), u.clone());
            view! {
                <label class="check" hidden=move || { let n = q.get().to_lowercase(); !n.is_empty() && !u4.contains(&n) }>
                    <input
                        type="checkbox"
                        prop:checked=move || members.with(|m| m.contains(&u2))
                        on:change=move |ev| {
                            let on = event_target_checked(&ev);
                            let u = u3.clone();
                            members.update(|m| {
                                m.retain(|x| *x != u);
                                if on {
                                    m.push(u);
                                }
                            });
                        }
                    />
                    <span class="mono">{u}</span>
                </label>
            }
        })
        .collect_view();

    let body = view! {
        <form class="form" on:submit=move |ev| { ev.prevent_default(); save.run(()); }>
            {unmanaged.then(|| ui::note(Tone::Info, icons::INFO, view! { <span>{tr("users.unmanaged_note")}</span> }.into_any()))}
            {is_new.then(|| text_field("groups.name", name, set_name, name_err, In { help: Some("groups.name_help"), mono: true, maxlength: 32, ..In::default() }))}
            {is_new.then(|| id_field("groups.gid", "users.uid_help", gid, set_gid))}
            {managed.then(|| id_row("groups.gid", IdAsk { kind: IdKind::Group, name: g.group.name.clone(), current: g.group.gid, change: true, preset: None }, "ids.change_gid", on_ids, close))}
            {text_field("users.description", descr, set_descr, none, In::default())}
            <fieldset class="fieldset">
                <legend class="field-label">
                    {tr("groups.members")}" "<span class="muted tnum">{move || format!("{} / {total}", count())}</span>
                </legend>
                {if total == 0 {
                    view! { <p class="field-help">{tr("groups.no_users")}</p> }.into_any()
                } else {
                    view! {
                        {search_box("users.search", q)}
                        <div class="check-grid">{list}</div>
                    }.into_any()
                }}
            </fieldset>
            <button type="submit" hidden=true></button>
        </form>
    }
    .into_any();
    let foot = save_bar(busy, Signal::derive(|| true), if is_new { "create" } else if unmanaged { "users.adopt" } else { "save" }, close, save, error);
    drawer(title, close, body, foot)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn account_names() {
        assert!(valid_account_name("alice"));
        assert!(valid_account_name("_svc-backup1"));
        assert!(!valid_account_name("Alice"));
        assert!(!valid_account_name("1bob"));
        assert!(!valid_account_name(""));
        assert!(!valid_account_name(&"a".repeat(33)));
        assert!(valid_email("alice@example.com"));
        assert!(valid_email(""));
        assert!(!valid_email("alice@"));
        assert!(!valid_email("a b@example.com"));
        assert!(valid_date("2027-01-31"));
        assert!(!valid_date("31/01/2027"));
    }

    #[test]
    fn own_expiry_today_or_earlier_is_refused() {
        assert_eq!(date_days("1970-01-01"), Some(0));
        assert_eq!(date_days("2000-03-01"), Some(11_017));
        assert_eq!(date_days("2026-11-30"), Some(20_787));
        assert_eq!(date_days(""), None);
        assert_eq!(date_days("2026-13-01"), None);
        // 2026-11-30 at noon UTC
        let now = 20_787.5 * 86_400_000.0;
        assert!(expires_too_soon("2026-11-30", now));
        assert!(expires_too_soon("2025-01-01", now));
        assert!(!expires_too_soon("2026-12-01", now));
        assert!(!expires_too_soon("", now), "no expiry");
    }
}
