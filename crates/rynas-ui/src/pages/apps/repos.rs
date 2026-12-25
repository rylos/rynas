//! App repositories (`docs/phase2/docker-apps.md` § 6.14): catalogues published by others,
//! signed with their publisher's key. The Updates tab lists them (add, check, remove); an app
//! of a repository is installed only after the confirmation of [`third_party_confirm`].

use leptos::prelude::*;
use leptos::task::spawn_local;
use rynas_api_types::TaskStatus;
use rynas_api_types::apps::{AppNewAccess, AppRepo, AppRepoState, AppReposState, AppSecurity};

use super::{AppDetail, apps};
use crate::api;
use crate::form::{In, code_field, form_error, spinner, text_field};
use crate::i18n::{self, t, tf, tn, tr};
use crate::icons::{self, Icon};
use crate::toast::toast;
use crate::ui::{self, Remote, Tone};

/// The Repositories card of the Updates tab.
pub fn repos_panel() -> AnyView {
    let a = apps();
    let list = Remote::<AppReposState>::new("/api/v1/apps/repos");
    let adding = RwSignal::new(false);
    let removing = RwSignal::new(None::<AppRepo>);
    let busy = RwSignal::new(None::<String>);
    let reload = Callback::new(move |_| {
        list.reload();
        a.reload();
    });
    let check = Callback::new(move |id: String| {
        if busy.get_untracked().is_some() {
            return;
        }
        busy.set(Some(id.clone()));
        spawn_local(async move {
            let r = crate::tasks::run_task(&format!("/api/v1/apps/repos/{}/check", api::encode(&id)), None).await;
            let _ = busy.try_set(None);
            match r {
                Ok(tk) if tk.status == TaskStatus::Ok => toast(Tone::Ok, t("apps.repo.checked").to_string()),
                Ok(tk) => toast(Tone::Err, crate::tasks::task_error(&tk)),
                Err(e) if e.status() == 401 => {}
                Err(e) => toast(Tone::Err, e.text()),
            }
            reload.run(());
        });
    });
    let content = move || {
        let Some(s) = list.data.get() else { return ().into_any() };
        let full = s.repos.len() as u32 >= s.max;
        view! {
            {(!s.daily && !s.repos.is_empty()).then(|| ui::note(Tone::Info, icons::INFO, ui::text(t("apps.repo.manual").to_string())))}
            {if s.repos.is_empty() {
                ui::empty_line("apps.repo.none")
            } else {
                view! { <div class="repo-list">{s.repos.into_iter().map(|r| row(r, busy, check, removing)).collect_view()}</div> }.into_any()
            }}
            <div class="sec-actions">
                <button type="button" class="btn ghost" disabled=full on:click=move |_| adding.set(true)>
                    <Icon icon=icons::PLUS size=16 />{tr("apps.repo.add")}
                </button>
            </div>
        }
        .into_any()
    };
    view! {
        <section class="card widget w-12">
            <div class="toolbar">
                <h3 class="apps-sec-title">{tr("apps.repo.title")}</h3>
            </div>
            <p class="small muted">{tr("apps.repo.text")}</p>
            {move || list.view(3, content)}
            {move || adding.get().then(|| add_dialog(reload, Callback::new(move |_| adding.set(false))))}
            {move || removing.get().map(|r| remove_dialog(r, reload, Callback::new(move |_| removing.set(None))))}
        </section>
    }
    .into_any()
}

/// One repository: its name and id, the state of its catalogue, Check now and Remove.
fn row(r: AppRepoState, busy: RwSignal<Option<String>>, check: Callback<String>, removing: RwSignal<Option<AppRepo>>) -> AnyView {
    let when = |v: Option<i64>| v.map(|v| i18n::short_when(v.max(0) as u64 * 1000)).unwrap_or_else(|| t("apps.src.never").to_string());
    let catalog = match r.serial {
        Some(n) => tn("apps.repo.serial", u64::from(r.apps), &[("serial", &n.to_string())]),
        None => t("apps.repo.waiting").to_string(),
    };
    let note = if r.expired {
        Some(ui::note(Tone::Warn, icons::TRIANGLE_ALERT, ui::text(t("apps.repo.expired").to_string())))
    } else {
        r.last_error.clone().map(|e| ui::note(Tone::Warn, icons::TRIANGLE_ALERT, view! { {tr("apps.repo.error")}{ui::tech_detail(e)} }.into_any()))
    };
    let id = r.repo.id.clone();
    let (id_c, repo) = (id.clone(), r.repo.clone());
    let running = Signal::derive(move || busy.with(|b| b.is_some()) || r.checking);
    let this = {
        let id = id.clone();
        Signal::derive(move || busy.with(|b| b.as_deref() == Some(id.as_str())))
    };
    view! {
        <article class="repo-row">
            <header class="repo-head">
                <div class="repo-title">
                    <strong>{r.repo.name.clone()}</strong>
                    <span class="cell-sub mono">{id.clone()}</span>
                </div>
                <div class="repo-actions">
                    <button type="button" class="btn ghost sm" aria-label=ui::verb_name("upd.check", &r.repo.name)
                        aria-disabled=move || running.get().then_some("true") on:click=move |_| if !running.get_untracked() { check.run(id_c.clone()) }>
                        {crate::form::spinner_icon(this, icons::REFRESH_CW)}<span class="btn-label">{tr("upd.check")}</span>
                    </button>
                    {ui::icon_btn(icons::TRASH_2, ui::verb_name("apps.repo.remove", &r.repo.name), true, Signal::stored(false), Callback::new(move |_| removing.set(Some(repo.clone()))))}
                </div>
            </header>
            {note}
            <dl class="kvs">
                {ui::kv_row("apps.repo.url", Signal::stored(r.repo.url.clone()), "mono")}
                {ui::kv_row("apps.repo.key_id", Signal::stored(r.key_id.clone()), "mono")}
                {ui::kv_row("apps.src.source", Signal::stored(catalog), "")}
                {ui::kv_row("apps.src.last_check", Signal::stored(when(r.last_check)), "")}
            </dl>
        </article>
    }
    .into_any()
}

/// Add a repository: name, id, URL and the publisher's public key, with what adding one
/// means. The server checks every field; its first check starts at once.
fn add_dialog(done: Callback<()>, close: Callback<()>) -> AnyView {
    let (name, id, url, key) = (RwSignal::new(String::new()), RwSignal::new(String::new()), RwSignal::new(String::new()), RwSignal::new(String::new()));
    let err = RwSignal::new(None::<String>);
    let field_err = RwSignal::new(None::<(String, String)>);
    let busy = RwSignal::new(false);
    let err_of = move |f: &'static str| Signal::derive(move || field_err.with(|e| e.as_ref().filter(|(k, _)| k == f).map(|(_, m)| m.clone())));
    // the id follows the name until it is typed itself
    let id_typed = RwSignal::new(false);
    let set_name = Callback::new(move |v: String| {
        if !id_typed.get_untracked() {
            let s: String = v.to_lowercase().chars().filter(|c| c.is_ascii_lowercase() || c.is_ascii_digit()).take(16).collect();
            id.set(s);
        }
        name.set(v);
    });
    let go = move |_| {
        busy.set(true);
        err.set(None);
        field_err.set(None);
        let body = AppRepo { id: id.get_untracked(), name: name.get_untracked(), url: url.get_untracked(), key: key.get_untracked() };
        spawn_local(async move {
            let r = api::start_task("/api/v1/apps/repos", serde_json::to_string(&body).ok()).await;
            let _ = busy.try_set(false);
            match r {
                Ok(task) => {
                    toast(Tone::Ok, t("apps.repo.added").to_string());
                    crate::tasks::tasks().reload();
                    done.run(());
                    close.run(());
                    // the first check runs: its result shows when it ends
                    match crate::tasks::follow(&task).await {
                        Ok(tk) if tk.status == TaskStatus::Ok => toast(Tone::Ok, t("apps.repo.checked").to_string()),
                        Ok(tk) => toast(Tone::Err, crate::tasks::task_error(&tk)),
                        Err(_) => {}
                    }
                    done.run(());
                }
                Err(e) => match e.field() {
                    Some(f) => {
                        let _ = field_err.try_set(Some((f.to_string(), e.text())));
                    }
                    None => {
                        let _ = err.try_set(Some(e.text()));
                    }
                },
            }
        });
    };
    let filled = move || [name, id, url, key].iter().all(|s| s.with(|v| !v.trim().is_empty()));
    let body = view! {
        {ui::note(Tone::Warn, icons::TRIANGLE_ALERT, ui::text(t("apps.repo.warning").to_string()))}
        {text_field("apps.repo.name", name.into(), set_name, err_of("name"), In { maxlength: 60, ..Default::default() })}
        {text_field("apps.repo.id", id.into(), Callback::new(move |v| { id_typed.set(true); id.set(v); }), err_of("id"), In { mono: true, maxlength: 16, help: Some("apps.repo.id_help"), ..Default::default() })}
        {text_field("apps.repo.url", url.into(), Callback::new(move |v| url.set(v)), err_of("url"), In { mono: true, maxlength: 512, placeholder: "https://", help: Some("apps.repo.url_help"), ..Default::default() })}
        {code_field("apps.repo.key", key.into(), Callback::new(move |v| key.set(v)), err_of("key"), 3, None)}
        <p class="small muted">{tr("apps.repo.key_help")}</p>
        {form_error(err)}
    }
    .into_any();
    let foot = view! {
        <button type="button" class="btn ghost" disabled=move || busy.get() on:click=move |_| close.run(())>{tr("cancel")}</button>
        <button type="button" class="btn primary" disabled=move || busy.get() || !filled() on:click=go>{spinner(busy)}{tr("apps.repo.add")}</button>
    }
    .into_any();
    ui::dialog(ui::DlgKind::Normal, Signal::stored(t("apps.repo.add").to_string()), close, body, Some(foot))
}

fn remove_dialog(r: AppRepo, done: Callback<()>, close: Callback<()>) -> AnyView {
    let c = ui::Confirm::new(tf("apps.repo.remove_title", &[("name", &r.name)]), t("apps.repo.remove_text").to_string(), "apps.repo.remove", true, Callback::new(|_| ()), close);
    let (busy, error) = (c.busy, c.error);
    let id = r.id.clone();
    let c = ui::Confirm {
        on_confirm: Callback::new(move |_| {
            busy.set(true);
            error.set(None);
            let id = id.clone();
            spawn_local(async move {
                let res = api::delete::<AppReposState>(&format!("/api/v1/apps/repos/{}", api::encode(&id))).await;
                let _ = busy.try_set(false);
                match res {
                    Ok(_) => {
                        toast(Tone::Ok, t("apps.repo.removed").to_string());
                        done.run(());
                        close.run(());
                    }
                    Err(e) => {
                        let _ = error.try_set(Some(e.text()));
                    }
                }
            });
        }),
        ..c
    };
    ui::confirm(c)
}

/// What an entry asks for that gives it power over the NAS (its declared `[security]`, the
/// host network, a Docker manager's socket), as lines.
fn powers(d: &AppDetail) -> Vec<String> {
    let mut v = access_lines(&d.card.name, &d.security, d.host_network);
    if d.card.manager && d.security.docker_socket.is_empty() {
        v.push(tf("dk.risk.docker_socket", &[("service", &d.card.name), ("detail", "/var/run/docker.sock")]));
    }
    v
}

/// The lines of a `[security]` block; `app` names what is not of one service.
fn access_lines(app: &str, s: &AppSecurity, host_network: bool) -> Vec<String> {
    let line = |key: &'static str, service: &str, detail: &str| tf(key, &[("service", service), ("detail", detail)]);
    let mut v: Vec<String> = s.privileged.iter().map(|x| line("dk.risk.privileged", x, "")).collect();
    v.extend(s.docker_socket.iter().map(|x| line("dk.risk.docker_socket", x, "/var/run/docker.sock")));
    if host_network {
        v.push(line("dk.risk.host_network", app, ""));
    }
    if !s.cap_add.is_empty() {
        v.push(line("dk.risk.capabilities", app, &s.cap_add.join(", ")));
    }
    v.extend(s.devices.iter().map(|x| line("apps.repo.devices", x, "")));
    v
}

fn power_list(p: Vec<String>) -> AnyView {
    view! { <ul class="small">{p.into_iter().map(|l| view! { <li>{l}</li> }).collect_view()}</ul> }.into_any()
}

/// What an update adds to the access of the app of `stack`, as a list.
pub fn new_access_list(stack: &str, n: &AppNewAccess) -> AnyView {
    power_list(access_lines(stack, &n.security, n.host_network))
}

/// The confirmation before an update that gives an app of a repository more access to the
/// NAS; `repo`: the repository's name. `ok` runs the update.
pub fn new_access_confirm(stack: &str, repo: &str, n: &AppNewAccess, ok: Callback<()>, close: Callback<()>) -> AnyView {
    let mut c = ui::Confirm::new(
        t("apps.upd.access_title").to_string(),
        tf("apps.upd.access_text", &[("app", stack), ("name", repo)]),
        "apps.upd.access_ok",
        true,
        Callback::new(move |_| {
            ok.run(());
            close.run(());
        }),
        close,
    );
    let list = new_access_list(stack, n);
    c.extra = Some(view! { <p class="small"><strong>{tr("apps.repo.confirm_power")}</strong></p>{list} }.into_any());
    ui::confirm(c)
}

/// The confirmation before installing an app of a repository: who publishes it, that rynas
/// does not check it, what it asks for. `ok` runs the install.
pub fn third_party_confirm(d: &AppDetail, ok: Callback<()>, close: Callback<()>) -> AnyView {
    let name = d.card.repo_name.clone().or_else(|| d.card.repo.clone()).unwrap_or_default();
    let p = powers(d);
    let extra = if p.is_empty() {
        view! { <p class="small">{tr("apps.repo.confirm_none")}</p> }.into_any()
    } else {
        view! {
            <p class="small"><strong>{tr("apps.repo.confirm_power")}</strong></p>
            {power_list(p)}
        }
        .into_any()
    };
    let mut c = ui::Confirm::new(
        t("apps.repo.confirm_title").to_string(),
        tf("apps.repo.confirm_text", &[("app", &d.card.name), ("name", &name)]),
        "apps.repo.confirm_ok",
        true,
        Callback::new(move |_| {
            ok.run(());
            close.run(());
        }),
        close,
    );
    c.extra = Some(extra);
    ui::confirm(c)
}

/// The source chip of an app of a repository.
pub fn source_chip(name: &str) -> AnyView {
    ui::chip(Tone::Warn, view! { <Icon icon=icons::BOX size=12 />{tf("apps.repo.chip", &[("name", name)])} }.into_any())
}
