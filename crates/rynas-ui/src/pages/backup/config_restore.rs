//! B2: rynas' settings restored by group (docs/backup/plan.md "B2 API").
//!
//! - [`archive_view`]: what a configuration archive holds, by setting group, with the keys that
//!   differ from the applied ones and each group's caution; the groups to restore are chosen
//!   there. Shared by a version of a job (`…/config/inspect`) and an uploaded settings file
//!   ([`super::settings_file`]).
//! - [`result_view`]: what a restore staged, with the way to the pending changes (nothing is
//!   applied without the user).
//! - [`config_restore_dialog`]: "Restore settings" of a version holding the configuration.

use leptos::prelude::*;
use leptos::task::spawn_local;
use rynas_api_types::backup::settings::SettingGroup;
use rynas_api_types::backup::{ConfigArchiveView, ConfigRestoreResult, ConfigSelection, ConfigSnapshotRequest, ConfigSnapshotRestore, GroupCaution, SettingGroupView};

use crate::api;
use crate::config::key_label;
use crate::form::{SaveBar, save_bar_with, switch};
use crate::i18n::{self, t, tn, tr};
use crate::icons::{self, Icon};
use crate::ui::{self, DlgKind, Tone};

pub fn group_name(g: SettingGroup) -> String {
    t(match g {
        SettingGroup::System => "bk.group.system",
        SettingGroup::Network => "bk.group.network",
        SettingGroup::Users => "bk.group.users",
        SettingGroup::Shares => "bk.group.shares",
        SettingGroup::Storage => "bk.group.storage",
        SettingGroup::Apps => "bk.group.apps",
        SettingGroup::Backup => "bk.group.backup",
        SettingGroup::Scheduler => "sch.title",
        SettingGroup::Hardware => "bk.group.hardware",
        SettingGroup::Other => "bk.group.other",
    })
    .to_string()
}

fn caution_text(c: GroupCaution) -> &'static str {
    match c {
        GroupCaution::OtherDisks => "bk.cfg.caution.other_disks",
        GroupCaution::SealedSecrets => "bk.cfg.caution.sealed_secrets",
        GroupCaution::MayDisconnect => "bk.cfg.caution.may_disconnect",
    }
}

/// What the user chose in an [`archive_view`].
#[derive(Clone, Copy)]
pub struct Selection {
    pub groups: RwSignal<Vec<SettingGroup>>,
    /// Write the archived sign-in codes (TOTP) of users who have none here.
    pub secrets: RwSignal<bool>,
}

impl Selection {
    pub fn none() -> Self {
        Selection { groups: RwSignal::new(Vec::new()), secrets: RwSignal::new(false) }
    }

    /// The request's selection (the passphrase is added by the caller when it has one).
    pub fn value(self) -> ConfigSelection {
        let mut groups = self.groups.get_untracked();
        groups.sort();
        ConfigSelection { groups, keys: Vec::new(), restore_secrets: self.secrets.get_untracked(), passphrase: String::new() }
    }

    pub fn any(self) -> Signal<bool> {
        Signal::derive(move || self.groups.with(|g| !g.is_empty()) || self.secrets.get())
    }
}

fn group_line(g: &SettingGroupView) -> String {
    let (n, d) = (g.keys.len(), g.differs.len());
    if d == 0 { tn("bk.cfg.same", n as u64, &[]) } else { tn("bk.cfg.differs", d as u64, &[("total", &i18n::count(n as u64))]) }
}

/// An archive by setting group, with a check per group. `secrets_ok`: the archive's secrets can
/// be read (a job's archive, or an upload with its passphrase typed): the TOTP switch shows.
pub fn archive_view(v: &ConfigArchiveView, sel: Selection, secrets_ok: Signal<bool>) -> AnyView {
    let groups: Vec<SettingGroupView> = SettingGroup::ALL.iter().filter_map(|g| v.groups.iter().find(|x| x.group == *g).cloned()).collect();
    let has_secrets = v.has_secrets;
    let notify = v.databases.iter().any(|d| d.starts_with("notify"));
    let meta = view! {
        <dl class="kvs">
            {ui::kv_text("bk.cfg.from", v.hostname.clone(), "mono")}
            {ui::kv_text("bk.cfg.made", i18n::datetime(v.created_ms), "tnum")}
            {ui::kv_text("bk.cfg.version", v.rynas_version.clone(), "mono")}
        </dl>
    };
    let rows = groups
        .iter()
        .map(|g| {
            let id = g.group;
            let checked = move || sel.groups.with(|l| l.contains(&id));
            let line = group_line(g);
            let caution = g.caution.or(id.caution());
            let unknown = (!g.unknown.is_empty()).then(|| tn("bk.cfg.unknown", g.unknown.len() as u64, &[]));
            view! {
                <label class="check">
                    <input type="checkbox" prop:checked=checked on:change=move |ev| {
                        let on = event_target_checked(&ev);
                        sel.groups.update(|l| { l.retain(|x| *x != id); if on { l.push(id); } });
                    } />
                    <span class="cell-main">
                        <span>{group_name(id)}</span>
                        <span class="cell-sub bk-wrap">{line}</span>
                        {unknown.map(|u| view! { <span class="cell-sub warn-text bk-wrap">{u}</span> })}
                    </span>
                </label>
                {caution.map(|c| view! { <Show when=checked>{ui::note(Tone::Warn, icons::TRIANGLE_ALERT, ui::text(t(caution_text(c)).to_string()))}</Show> })}
            }
        })
        .collect_view();
    // every key of the archive, by group: the differing ones marked
    let keys = groups
        .iter()
        .filter(|g| !g.keys.is_empty())
        .map(|g| {
            let mut ks = g.keys.clone();
            ks.sort();
            view! {
                <h4 class="mini-title">{group_name(g.group)}</h4>
                <ul class="bk-list">
                    {ks.into_iter().map(|k| {
                        let differs = g.differs.contains(&k);
                        let unknown = g.unknown.contains(&k);
                        view! {
                            <li class="bk-entry">
                                <span class="cell-main">
                                    <span class="bk-wrap">{key_label(&k)}</span>
                                    <span class="cell-sub mono bk-wrap">{k.clone()}</span>
                                </span>
                                {differs.then(|| ui::chip(Tone::Info, ui::text(t("bk.cfg.chip_differs").to_string())))}
                                {unknown.then(|| ui::chip(Tone::Warn, ui::text(t("bk.cfg.chip_unknown").to_string())))}
                            </li>
                        }
                    }).collect_view()}
                </ul>
            }
        })
        .collect_view();
    view! {
        {meta}
        <p class="small">{tr("bk.cfg.intro")}</p>
        <fieldset class="bk-checks">
            <legend class="field-label">{tr("bk.cfg.groups")}</legend>
            {rows}
        </fieldset>
        {move || (has_secrets && secrets_ok.get()).then(|| switch("bk.cfg.secrets", Some("bk.cfg.secrets_help"), sel.secrets.into(), Callback::new(move |v| sel.secrets.set(v))))}
        {notify.then(|| ui::note(Tone::Info, icons::INFO, ui::text(t("bk.cfg.notify_cli").to_string())))}
        {ui::fold(None, "bk.cfg.keys", false, None, keys.into_any())}
    }
    .into_any()
}

/// What a restore staged, and the way to the pending changes.
pub fn result_view(r: &ConfigRestoreResult) -> AnyView {
    let staged = r.staged.len();
    let (tone, text) = if staged == 0 && r.totp_restored == 0 { (Tone::Info, t("bk.cfg.nothing").to_string()) } else { (Tone::Ok, tn("bk.cfg.staged", staged as u64, &[])) };
    let names = |l: &[String]| l.iter().map(|k| key_label(k)).collect::<Vec<_>>().join(", ");
    view! {
        {ui::note(tone, tone.icon(), ui::text(text))}
        <dl class="kvs">
            {(!r.staged.is_empty()).then(|| ui::kv_text("bk.cfg.r.staged", names(&r.staged), "bk-wrap"))}
            {(!r.unchanged.is_empty()).then(|| ui::kv_text("bk.cfg.r.unchanged", names(&r.unchanged), "bk-wrap"))}
            {(!r.skipped.is_empty()).then(|| ui::kv_text("bk.cfg.r.skipped", r.skipped.join(", "), "mono bk-wrap"))}
            {(r.totp_restored > 0).then(|| ui::kv_text("bk.cfg.r.totp", r.totp_restored.to_string(), "tnum"))}
        </dl>
        {(staged > 0).then(|| view! {
            <div class="btn-row">
                <button type="button" class="btn ghost sm" on:click=move |_| crate::config::config().review_open.set(true)>
                    <Icon icon=icons::FILE_DIFF size=14 />{tr("bk.cfg.review")}
                </button>
            </div>
        })}
    }
    .into_any()
}

/// "Restore settings" of a version of job `job` holding the configuration (`snapshot`).
pub fn config_restore_dialog(job: String, snapshot: String, close: Callback<()>) -> AnyView {
    let base = format!("{}/{}/config", super::restic::JOBS, api::encode(&job));
    let archive = RwSignal::new(None::<Result<ConfigArchiveView, String>>);
    let result = RwSignal::new(None::<ConfigRestoreResult>);
    let sel = Selection::none();
    let busy = RwSignal::new(false);
    let error = RwSignal::new(None::<String>);
    let load = {
        let (url, snapshot) = (format!("{base}/inspect"), snapshot.clone());
        Callback::new(move |_| {
            archive.set(None);
            let (url, req) = (url.clone(), ConfigSnapshotRequest { snapshot: snapshot.clone() });
            spawn_local(async move {
                let r = api::post::<_, ConfigArchiveView>(&url, Some(&req)).await.map_err(|e| e.text());
                let _ = archive.try_set(Some(r));
            });
        })
    };
    load.run(());
    let go = {
        let (url, snapshot) = (format!("{base}/restore"), snapshot.clone());
        Callback::new(move |_| {
            let req = ConfigSnapshotRestore { snapshot: snapshot.clone(), selection: sel.value() };
            let url = url.clone();
            busy.set(true);
            error.set(None);
            spawn_local(async move {
                let r = api::post::<_, ConfigRestoreResult>(&url, Some(&req)).await;
                let _ = busy.try_set(false);
                match r {
                    Ok(r) => {
                        crate::config::changed();
                        let _ = result.try_set(Some(r));
                    }
                    Err(e) => {
                        let _ = error.try_set(Some(e.text()));
                    }
                }
            });
        })
    };
    let body = move || {
        if let Some(r) = result.get() {
            return result_view(&r);
        }
        match archive.get() {
            None => view! { <crate::ui::Skeleton lines=6 /> }.into_any(),
            Some(Err(e)) => ui::error_box_text(e, load),
            Some(Ok(v)) => view! { {archive_view(&v, sel, Signal::stored(true))}{crate::form::form_error(error)} }.into_any(),
        }
    };
    let foot = move || {
        if result.with(Option::is_some) {
            return ui::close_foot(close);
        }
        save_bar_with(SaveBar {
            can_save: Signal::derive(move || archive.with(|a| matches!(a, Some(Ok(_)))) && sel.any().get()),
            icon: Some(icons::ARCHIVE_RESTORE),
            ..SaveBar::new(busy, "bk.restore", close, go)
        })
    };
    ui::dialog(DlgKind::Wide, Signal::derive(|| t("bk.cfg.title").to_string()), close, body.into_any(), Some(foot.into_any()))
}
