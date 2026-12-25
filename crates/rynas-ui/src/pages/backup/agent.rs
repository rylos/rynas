//! Backup › PCs, file backup (D-PCBACKUP): PCs with `rynas-agent`, one restic repository per
//! backup group.
//!
//! - The tab lists the PCs (state, last good version, versions, uploaded bytes) and the
//!   groups (repository size, maintenance with its memory estimate, recovery kit).
//! - "Add a PC": a one-time pairing code (15 min) with the command for the PC and the NAS
//!   certificate's fingerprint; the PC gets a group of its own, or joins one (the dialog says
//!   that PCs of one group can read each other's data, and warns when the group's maintenance
//!   would grow past the memory budget).
//! - The drawer of a PC: status and progress, Back up now / Cancel, settings (schedule,
//!   freeze, excludes, retention, alerts), versions with Browse (download a file, a zip of a
//!   selection), the restore code for a bare-metal restore, revoke.
//! - Settings of the feature: the folder of the repositories, the default quota, the
//!   maintenance hour and memory share.

use leptos::prelude::*;
use leptos::task::spawn_local;
use rynas_api_types::backup::{NodeEntry, Retention, RetentionHold, SnapshotEntry};
use rynas_api_types::pcagent::*;
use rynas_api_types::{TaskStatus, error_codes};

use crate::api;
use crate::form::{In, SaveBar, area_field, form_error, number_field, save_bar_with, segmented, select_field, spinner, text_field};
use crate::i18n::{self, t, tf, tr};
use crate::icons::{self, Icon};
use crate::ui::{copy_button, copy_button_for};
use crate::tasks;
use crate::toast::toast;
use crate::ui::{self, Confirm, DlgKind, EmptyState, Remote, Tone, when};

const URL: &str = "/api/v1/pcbackup";

/// The agent of the latest release, without its architecture suffix (`-x86_64`, `-aarch64`:
/// what `uname -m` prints on the PC).
const AGENT_DOWNLOAD: &str = "https://github.com/rylos/rynas/releases/latest/download/rynas-agent";

#[derive(Clone, Copy)]
struct Tab {
    data: Remote<PcBackupOverview>,
    open: RwSignal<Option<String>>,
    pair: RwSignal<bool>,
    settings: RwSignal<bool>,
    /// A group action running, and its error (shown above the groups).
    g_busy: RwSignal<bool>,
    g_error: RwSignal<Option<String>>,
    /// The recovery kit just made (shown once).
    kit: RwSignal<Option<RecoveryKit>>,
    /// The group whose kit waits for the password again (no recent sign-in).
    kit_reauth: RwSignal<Option<String>>,
    /// The group whose deletion waits for a confirmation.
    del_group: RwSignal<Option<String>>,
}

pub(super) fn dev_url(d: &str) -> String {
    format!("{URL}/devices/{}", api::encode(d))
}

fn group_url(g: &str) -> String {
    format!("{URL}/groups/{}", api::encode(g))
}



pub(super) fn state_view(s: PcState, revoked: bool) -> AnyView {
    if revoked {
        return ui::status(Tone::Info, t("pca.st.revoked").to_string());
    }
    let (tone, k) = match s {
        PcState::Waiting => (Tone::Info, "bk.st.waiting"),
        PcState::Ok => (Tone::Ok, "upd.uptodate"),
        PcState::Running => (Tone::Info, "pca.st.running"),
        PcState::Late => (Tone::Warn, "pca.st.late"),
        PcState::Critical => (Tone::Err, "pca.st.critical"),
        PcState::Failed => (Tone::Err, "pca.st.failed"),
    };
    ui::status(tone, t(k).to_string())
}

/// The agent asks the NAS for its plan at least every 50 s and the NAS writes the contact once a
/// minute: about three missed contacts and the PC counts as unreachable (off, asleep, away).
const UNREACHABLE_AFTER_MS: u64 = 5 * 60_000;

/// The PC has not called for a while (never while a backup runs or once revoked).
fn unreachable(p: &PcDevice) -> bool {
    !p.revoked && p.state != PcState::Running && p.last_seen_ms.is_some_and(|t| (js_sys::Date::now() as u64).saturating_sub(t) > UNREACHABLE_AFTER_MS)
}

/// A backup command (Run now, Cancel): what the backup views follow. A power command
/// (sleep, enable Wake-on-LAN) may wait days for a PC that is off.
fn backup_command(c: &Option<AgentCommand>) -> bool {
    matches!(c, Some(AgentCommand::BackupNow { .. } | AgentCommand::Cancel { .. }))
}

/// A backup command (Run now, Cancel) the PC has not taken yet: queued after its last contact.
fn command_waiting(p: &PcDevice) -> bool {
    !p.revoked && backup_command(&p.command) && p.command_at_ms.is_some_and(|c| p.last_seen_ms.is_none_or(|t| t < c))
}

/// The one status chip of a PC fed by rynas-agent, the same in the lists and in the drawer:
/// the state of its backups, not of the connection: revoked, a backup running, the last
/// backup failed, late or critical (the NAS says so only when a backup was due while the PC
/// was on and none ran) unless paused, paused, else its state (up to date, waiting). A PC
/// that is off keeps the chip its last backup left; [`off_note`] and [`not_seen_chip`] say
/// the rest. Mounted subvolumes left out do not change it: that is a choice made in Settings.
pub(super) fn device_chip(p: &PcDevice) -> AnyView {
    let paused = p.settings.plan.paused && !p.revoked && p.state != PcState::Running;
    match p.state {
        _ if p.revoked => state_view(p.state, true),
        PcState::Running | PcState::Failed => state_view(p.state, false),
        PcState::Late | PcState::Critical if !paused => state_view(p.state, false),
        _ if paused => ui::status(Tone::Info, t("pca.f.paused").to_string()),
        s => state_view(s, false),
    }
}

/// How long the PC has been off (see [`unreachable`]), `None` while it is on.
fn off_for_ms(p: &PcDevice) -> Option<u64> {
    let now = js_sys::Date::now() as u64;
    unreachable(p).then(|| now.saturating_sub(p.last_seen_ms.unwrap_or(now)))
}

/// The grey line under the chip of a PC that is off: for how long, and what its next start
/// brings: a backup missed while it was off is caught up once, the plan's delay after the PC
/// starts; else when the next one is due. A PC that is on while its agent holds the due
/// backup back for the plan's conditions: why ([`held_note`]). `None` otherwise.
pub(super) fn off_note(p: &PcDevice) -> Option<String> {
    if let Some(n) = held_note(p) {
        return Some(n);
    }
    let off = off_for_ms(p)?;
    let off = tf("pca.off_for", &[("time", &i18n::approx(off / 1000))]);
    let now = js_sys::Date::now() as u64;
    Some(match p.next_due_ms {
        Some(d) if d <= now => format!("{off} · {}", t("pca.catch_up")),
        Some(d) => format!("{off} · {}", tf("pca.next_backup", &[("when", &i18n::datetime(d))])),
        None => off,
    })
}

/// The agent holds the due backup back for the plan's conditions while the PC is on: why,
/// and for how long ("Backup waiting for 2 days: not on the home network").
fn held_note(p: &PcDevice) -> Option<String> {
    let h = p.held.filter(|_| !p.revoked && p.state != PcState::Running && !unreachable(p))?;
    let key = if h.reason == rynas_api_types::scheduler::SkipReason::OnBattery { "pca.held.battery" } else { "pca.held.away" };
    let since = (js_sys::Date::now() as u64).saturating_sub(h.since_ms);
    Some(tf(key, &[("time", &i18n::approx(since / 1000))]))
}

/// Hours off after which a PC also gets a neutral "Not seen for…" chip: its critical hours,
/// else its alert hours (a btrfs PC has only its folder's), else three days.
pub(super) fn not_seen_after_h(critical_hours: u32, alert_hours: u32) -> u64 {
    u64::from([critical_hours, alert_hours].into_iter().find(|h| *h > 0).unwrap_or(72))
}

/// A neutral chip next to the state once a PC has been off for longer than its critical
/// hours ([`not_seen_after_h`]): a fact, not an error (no notification either). With home
/// networks it says "Not seen at home for…", counted while the PC is off or on elsewhere.
pub(super) fn not_seen_chip(p: &PcDevice) -> Option<AnyView> {
    let limit = not_seen_after_h(p.settings.critical_hours, p.settings.alert_hours) * 3_600_000;
    // a PC with home networks: "Not seen at home for…", also while it is on elsewhere and its
    // agent holds the backup back
    let home = !p.settings.plan.home_networks.is_empty();
    if home
        && let Some(h) = p.held.filter(|h| h.reason == rynas_api_types::scheduler::SkipReason::NotHome && !p.revoked && !unreachable(p))
    {
        let away = (js_sys::Date::now() as u64).saturating_sub(h.since_ms);
        return (away >= limit).then(|| ui::status(Tone::Unknown, tf("pca.not_seen_home", &[("time", &i18n::approx(away / 1000))])));
    }
    let off = off_for_ms(p)?;
    (off >= limit).then(|| if home { ui::status(Tone::Unknown, tf("pca.not_seen_home", &[("time", &i18n::approx(off / 1000))])) } else { not_seen_view(off) })
}

/// The neutral "Not seen for…" chip, `off_ms` since the last contact.
pub(super) fn not_seen_view(off_ms: u64) -> AnyView {
    ui::status(Tone::Unknown, tf("pca.not_seen", &[("time", &i18n::approx(off_ms / 1000))]))
}

fn reason_text(r: ReadyReason) -> &'static str {
    match r {
        ReadyReason::NoVersion => "pca.ready.no_version",
        ReadyReason::NoManifest => "pca.ready.no_manifest",
        ReadyReason::ManifestStale => "pca.ready.stale",
        ReadyReason::VolumeSkipped => "pca.ready.skipped",
        ReadyReason::LoaderUnknown => "pca.ready.loader",
        ReadyReason::NoPartitionTable => "pca.ready.no_table",
        ReadyReason::NoRecoveryKit => "pca.ready.no_kit",
        ReadyReason::ManualLayout => "pca.ready.manual",
    }
}

pub(super) fn method_text(m: CaptureMethod) -> &'static str {
    match m {
        CaptureMethod::BtrfsSnapshot => "pca.m.btrfs",
        CaptureMethod::LvmSnapshot => "pca.m.lvm",
        CaptureMethod::Frozen => "pca.m.frozen",
        CaptureMethod::FrozenThawed => "pca.m.thawed",
        CaptureMethod::Hot => "pca.m.hot",
        CaptureMethod::Files => "pca.m.files",
        CaptureMethod::Skipped => "pca.m.skipped",
    }
}

/// The address of this NAS as the browser reaches it.
pub(super) fn origin() -> String {
    window().location().origin().unwrap_or_default()
}

/// A POST that starts a task, followed to its end; toasts `ok`, reloads the tab.
fn run_task(tab: Tab, method: &'static str, url: String, ok: String, busy: RwSignal<bool>, error: RwSignal<Option<String>>, done: Callback<()>) {
    busy.set(true);
    error.set(None);
    spawn_local(async move {
        let started = match method {
            "DELETE" => api::delete::<rynas_api_types::TaskStarted>(&url).await.map(|t| t.task_id),
            _ => api::start_task(&url, None).await,
        };
        let r = match started {
            Ok(id) => tasks::follow(&id).await,
            Err(e) => Err(e),
        };
        let _ = busy.try_set(false);
        match r {
            Ok(task) if task.status == TaskStatus::Ok => {
                toast(Tone::Ok, ok);
                tab.data.reload();
                // the page may have been left while the task ran
                done.try_run(());
            }
            Ok(task) => {
                let _ = error.try_set(Some(tasks::task_error(&task)));
            }
            Err(e) => {
                let _ = error.try_set(Some(e.text()));
            }
        }
    });
}

/// The tab's actions in the page header.
pub fn header_buttons(pair: RwSignal<Option<bool>>) -> AnyView {
    view! {
        <button class="btn primary" on:click=move |_| pair.set(Some(true))><Icon icon=icons::PLUS size=16 /><span class="btn-label">{tr("bk.add")}</span></button>
        <button class="btn ghost" on:click=move |_| pair.set(Some(false))><Icon icon=icons::SETTINGS size=16 /><span class="btn-label">{tr("pca.settings")}</span></button>
    }
    .into_any()
}

/// The tab, built when it is first shown. `header` is set by the page header's buttons:
/// `Some(true)` add a PC, `Some(false)` the settings. `to_btrfs` opens the tab of the btrfs
/// snapshots. `overview`: `GET /pcbackup`, shared with that tab (read again here). `active`:
/// the tab is the one shown (a hidden tab does not poll).
pub fn panel(header: RwSignal<Option<bool>>, to_btrfs: Callback<()>, overview: Remote<PcBackupOverview>, active: Signal<bool>) -> AnyView {
    overview.reload();
    let tab = Tab {
        data: overview,
        open: RwSignal::new(None),
        pair: RwSignal::new(false),
        settings: RwSignal::new(false),
        g_busy: RwSignal::new(false),
        g_error: RwSignal::new(None),
        kit: RwSignal::new(None),
        kit_reauth: RwSignal::new(None),
        del_group: RwSignal::new(None),
    };
    let delete_group = Callback::new(move |_| {
        let Some(n) = tab.del_group.get_untracked() else { return };
        run_task(tab, "DELETE", group_url(&n), tf("pca.group_deleted", &[("group", &n)]), tab.g_busy, tab.g_error, Callback::new(move |_| tab.del_group.set(None)));
    });
    Effect::new(move |_| match header.get() {
        Some(true) => {
            tab.pair.set(true);
            header.set(None);
        }
        // the dialog starts from the saved settings: it waits for the overview (a dialog on the
        // defaults would save them over the real ones), and opens once it has arrived
        Some(false) if tab.data.ready() => {
            tab.settings.set(true);
            header.set(None);
        }
        Some(false) | None => {}
    });
    // live progress: read again every 5 s while a PC backs up and the page and this tab are shown
    crate::live::poll_while(
        5000,
        move || active.get() && tab.data.data.with(|d| d.as_ref().is_some_and(|d| d.devices.iter().any(|x| x.state == PcState::Running || backup_command(&x.command)))),
        move || tab.data.reload(),
    );
    let content = move || {
        let Some(o) = tab.data.data.get() else { return ().into_any() };
        if o.settings.folder.is_empty() {
            return view! {
                <EmptyState icon=icons::MONITOR title=Signal::derive(move || t("pca.setup").to_string()) text=Signal::derive(move || t("pca.setup_text").to_string())>
                    <div class="sec-actions"><button class="btn" on:click=move |_| tab.settings.set(true)><Icon icon=icons::FOLDER size=16 />{tr("pca.choose_folder")}</button></div>
                </EmptyState>
            }
            .into_any();
        }
        // PCs of the btrfs method are managed in the btrfs tab
        let on_btrfs = o.devices.iter().filter(|d| d.settings.method == PcMethod::Btrfs).count() as u64;
        let files: Vec<&PcDevice> = o.devices.iter().filter(|d| d.settings.method != PcMethod::Btrfs).collect();
        let btrfs_note = (on_btrfs > 0).then(|| {
            view! {
                <p class="small muted bk-note">
                    {tf("pca.on_btrfs", &[("n", &i18n::count(on_btrfs))])}" "
                    <button type="button" class="link-btn" on:click=move |_| to_btrfs.run(())>{tr("pca.on_btrfs_open")}</button>
                </p>
            }
        });
        let pcs = if files.is_empty() {
            view! {
                <EmptyState icon=icons::MONITOR title=Signal::derive(move || t("bkpc.empty").to_string()) text=Signal::derive(move || t("pca.empty_text").to_string())>
                    <div class="sec-actions"><button class="btn primary" on:click=move |_| tab.pair.set(true)><Icon icon=icons::PLUS size=16 />{tr("bk.add")}</button></div>
                </EmptyState>
            }
            .into_any()
        } else {
            let rows = files
                .iter()
                .map(|d| {
                    let dev = d.device.clone();
                    let sub = if d.description.is_empty() { Some(d.hostname.clone()) } else { Some(format!("{} · {}", d.description, d.hostname)) };
                    let label = ui::verb_name("bk.open", &d.device);
                    let progress = d.progress.as_ref().map(|p| {
                        let pct = (p.bytes_done * 100).checked_div(p.bytes_total).unwrap_or(0);
                        format!("{pct}% · {}", i18n::rate(p.speed_bps))
                    });
                    ui::row(vec![
                        ui::cell("pca.col.pc", "wrap", ui::two_lines(view! { <strong>{d.device.clone()}</strong> }.into_any(), sub, "cell-sub small")),
                        // the chips on one line, then one grey line: the progress, how long the PC
                        // has been off, or the last good backup
                        ui::cell("col.status", "wrap", view! {
                            <div class="cell-main">
                                <div class="chips">{device_chip(d)}{not_seen_chip(d)}{hold_chip(d)}</div>
                                <span class="cell-sub small">{progress.or_else(|| off_note(d)).unwrap_or_else(|| when(d.last_ok_ms))}</span>
                            </div>
                        }.into_any()),
                        ui::text_cell("pca.col.group", "mono small", d.group.clone()),
                        ui::text_cell("pcb.backups", "num tnum", i18n::count(u64::from(d.versions))),
                        ui::text_cell("pca.col.uploaded", "num tnum", i18n::bytes(d.uploaded_bytes)),
                        ui::actions(view! { <button class="btn ghost sm" aria-label=label on:click=move |_| tab.open.set(Some(dev.clone()))><Icon icon=icons::EYE size=14 />{tr("bk.open")}</button> }.into_any()),
                    ])
                })
                .collect::<Vec<_>>();
            // the same names as the btrfs tab: backups held, then the data (sent here, as
            // the group's repository holds several PCs; on disk there)
            ui::table("pca-table", &["pca.col.pc", "col.status", "pca.col.group", "#pcb.backups", "#pca.col.uploaded", ""], rows)
        };
        let budget = o.memory_budget_bytes;
        let groups = o
            .groups
            .iter()
            .map(|g| group_row(tab, g.clone(), budget, o.devices.iter().filter(|d| d.group == g.group).all(|d| d.revoked)))
            .collect::<Vec<_>>();
        let pairings = o
            .pairings
            .iter()
            .map(|p| {
                let id = p.id.clone();
                let named = if p.description.is_empty() { p.btrfs_target.clone().or_else(|| p.group.clone()).unwrap_or_else(|| i18n::datetime(p.expires_ms)) } else { p.description.clone() };
                let label = ui::verb_name("pca.pairing_cancel", &named);
                ui::row(vec![
                    ui::text_cell("bk.f.description", "wrap", if p.description.is_empty() { ui::DASH.into() } else { p.description.clone() }),
                    // a group name in the mono face, "its own group" as plain text
                    ui::text_cell(
                        "pca.col.group",
                        if p.group.is_some() { "mono small" } else { "small" },
                        match (&p.group, &p.btrfs_target) {
                            (Some(g), _) => g.clone(),
                            (None, Some(b)) => t("pca.pairing_btrfs").replace("{name}", b),
                            (None, None) => t("pca.own_group").to_string(),
                        },
                    ),
                    ui::text_cell("pca.col.expires", "tnum", i18n::datetime(p.expires_ms)),
                    ui::actions(view! { <button class="icon-btn sm" title=tr("pca.pairing_cancel") aria-label=label on:click=move |_| {
                        let u = format!("{URL}/pairings/{}", api::encode(&id));
                        spawn_local(async move {
                            // a failure says why (the code may be used or gone already); the list
                            // is read again either way
                            if let Err(e) = api::delete_empty(&u).await {
                                toast(Tone::Err, e.text());
                            }
                            tab.data.reload();
                        });
                    }><Icon icon=icons::X size=16 /></button> }.into_any()),
                ])
            })
            .collect::<Vec<_>>();
        view! {
            {pcs}
            {btrfs_note}
            {(!pairings.is_empty()).then(|| view! {
                <h3 class="mini-title bk-sec">{tr("pca.pairings")}</h3>
                {ui::table("pca-pairings", &["bk.f.description", "pca.col.group", "pca.col.expires", ""], pairings)}
            })}
            {(!groups.is_empty()).then(|| view! {
                <h3 class="mini-title bk-sec">{tr("pca.groups")}</h3>
                <p class="small muted">{tf("pca.groups_note", &[("budget", &i18n::bytes(budget))])}</p>
                {move || tab.del_group.with(Option::is_none).then(|| form_error(tab.g_error))}
                {ui::table("pca-groups", &["pca.col.group", "pca.col.pcs", "#pca.col.size", "pca.col.maintenance", ""], groups)}
            })}
        }
        .into_any()
    };
    view! {
        <p class="sec-note"><Icon icon=icons::INFO size=16 />{tr("pca.intro")}</p>
        {move || tab.data.view(4, content)}
        {move || tab.open.get().map(|d| drawer(tab, d))}
        {move || tab.pair.get().then(|| pair_dialog(tab))}
        {move || tab.settings.get().then(|| settings_dialog(tab))}
        {move || tab.kit.get().map(|k| kit_dialog(k, Callback::new(move |_| tab.kit.set(None))))}
        {move || tab.kit_reauth.get().map(|g| super::restic_keys::reauth_dialog(Callback::new(move |_| tab.kit_reauth.set(None)), Callback::new(move |_| make_kit(tab, g.clone()))))}
        {move || tab.del_group.get().map(|g| ui::confirm(Confirm { busy: tab.g_busy, error: tab.g_error, ..Confirm::new(tf("pca.group_delete_title", &[("group", &g)]), t("pca.group_delete_text").to_string(), "pca.group_delete", true, delete_group, Callback::new(move |_| tab.del_group.set(None))) }))}
    }
    .into_any()
}

// ------------------------------------------------------------------ groups

/// Why the last scheduled maintenance did not run, in the page's language; the server's
/// English for a reason this build cannot say (`other`, or a server without the codes).
fn maint_postponed(m: &PcMaintenance) -> Option<String> {
    let key = match m.postponed_code.as_ref() {
        Some(PcMaintPostponed::OverBudget { need_bytes, budget_bytes }) => {
            return Some(tf("pca.maint.postponed.over_budget", &[("need", &i18n::bytes(*need_bytes)), ("budget", &i18n::bytes(*budget_bytes))]));
        }
        Some(PcMaintPostponed::BudgetBusy) => "pca.maint.postponed.budget_busy",
        Some(PcMaintPostponed::PcBusy) => "pca.maint.postponed.pc_busy",
        Some(PcMaintPostponed::MaintenanceRunning) => "pca.maint.postponed.maintenance_running",
        Some(PcMaintPostponed::Uploading) => "pca.maint.postponed.uploading",
        Some(PcMaintPostponed::PcAboutToBackUp) => "pca.maint.postponed.pc_about_to_back_up",
        Some(PcMaintPostponed::Other) | None => return m.postponed.clone(),
    };
    Some(t(key).to_string())
}

/// The recovery kit of `group`; without a recent sign-in the password is asked again first
/// (`Tab::kit_reauth`), then this runs again.
fn make_kit(tab: Tab, group: String) {
    tab.g_busy.set(true);
    tab.g_error.set(None);
    spawn_local(async move {
        let r = api::post::<(), RecoveryKit>(&format!("{}/recovery-kit", group_url(&group)), None).await;
        let _ = tab.g_busy.try_set(false);
        match r {
            Ok(k) => {
                let _ = tab.kit.try_set(Some(k));
                tab.data.reload();
            }
            Err(e) if e.code() == error_codes::REAUTH_REQUIRED => {
                let _ = tab.kit_reauth.try_set(Some(group));
            }
            Err(e) => {
                let _ = tab.g_error.try_set(Some(e.text()));
            }
        }
    });
}

fn group_row(tab: Tab, g: PcGroup, budget: u64, all_revoked: bool) -> AnyView {
    // the row is rebuilt by every reload of the tab: what must survive lives in `tab`
    let name = StoredValue::new(g.group.clone());
    let (busy, error, ask_delete) = (tab.g_busy, tab.g_error, tab.del_group);
    let size = if g.settings.quota_gib > 0 { i18n::bytes_of(g.used_bytes, u64::from(g.settings.quota_gib) << 30) } else { i18n::bytes(g.used_bytes) };
    let m = &g.maintenance;
    let over = m.estimate_bytes > budget && budget > 0;
    let maint = view! {
        <div class="cell-main">
            <span>{match m.last_ms { Some(ms) => tf(if m.ok { "pca.maint.ok" } else { "pca.maint.failed" }, &[("when", &i18n::datetime(ms))]), None => t("pca.maint.never").to_string() }}</span>
            <span class=if over { "cell-sub small warn-text" } else { "cell-sub small" }>{tf("pca.maint.estimate", &[("mem", &i18n::bytes(m.estimate_bytes))])}</span>
            {(g.chunk_mib > 0).then(|| view! { <span class="cell-sub small">{tf("pca.chunk_line", &[("mib", &g.chunk_mib.to_string())])}</span> })}
            {maint_postponed(m).map(|p| view! { <span class="cell-sub small warn-text">{p}</span> })}
            {m.error.clone().map(|p| view! { <span class="cell-sub small err-text">{p}</span> })}
        </div>
    }
    .into_any();
    let maintain = move |_| {
        let n = name.get_value();
        run_task(tab, "POST", format!("{}/maintenance", group_url(&n)), tf("pca.maint.done", &[("group", &n)]), busy, error, Callback::new(|_| ()));
    };
    let label_m = ui::verb_name("pca.maint.run", &g.group);
    let label_k = ui::verb_name("pca.kit", &g.group);
    let label_d = ui::verb_name("pca.group_delete", &g.group);
    ui::row(vec![
        ui::cell("pca.col.group", "wrap", ui::two_lines(view! { <strong class="mono">{g.group.clone()}</strong> }.into_any(), (!g.settings.description.is_empty()).then(|| g.settings.description.clone()), "cell-sub small")),
        ui::text_cell("pca.col.pcs", "wrap", g.devices.join(", ")),
        ui::text_cell("pca.col.size", "num tnum", size),
        ui::cell("pca.col.maintenance", "wrap", maint),
        ui::actions(view! {
            <button class="icon-btn sm" title=tr("pca.maint.run") aria-label=label_m disabled=move || busy.get() on:click=maintain><Icon icon=icons::REFRESH_CW size=16 /></button>
            <button class="icon-btn sm" title=tr("pca.kit") aria-label=label_k disabled=move || busy.get() on:click=move |_| make_kit(tab, name.get_value())><Icon icon=icons::KEY size=16 /></button>
            {all_revoked.then(|| view! { <button class="icon-btn sm danger" title=tr("pca.group_delete") aria-label=label_d on:click=move |_| { error.set(None); ask_delete.set(Some(name.get_value())); }><Icon icon=icons::TRASH_2 size=16 /></button> })}
        }
        .into_any()),
    ])
}

/// The recovery kit: shown once, printable.
fn kit_dialog(k: RecoveryKit, close: Callback<()>) -> AnyView {
    // the text kept or printed in the interface's language, as the dialog shows it (the
    // commands stay as restic reads them)
    let line = |key: &'static str, value: &str| format!("{}: {value}", t(key));
    let folder = t("pca.kitdoc.folder");
    let text = [
        format!("rynas · {}", t("pca.kit")),
        String::new(),
        line("pca.col.group", &k.group),
        line("pca.col.pcs", &k.devices.join(", ")),
        line("pca.kit.repo", &k.repository),
        line("pca.kit.password", &k.password),
        line("pca.kitdoc.made", &i18n::datetime(k.created_ms)),
        String::new(),
        t("pca.kitdoc.restic").to_string(),
        format!("  restic -r <{folder}> snapshots"),
        format!("  restic -r <{folder}> restore <id> --target /restore"),
        String::new(),
    ]
    .join("\n");
    let body = view! {
        {ui::note(Tone::Warn, icons::TRIANGLE_ALERT, ui::text(t("pca.kit_once").to_string()))}
        <dl class="kvs">
            {ui::kv("pca.col.group", ui::text(k.group.clone()))}
            {ui::kv("pca.col.pcs", ui::text(k.devices.join(", ")))}
            {ui::kv("pca.kit.repo", ui::breakable(&k.repository, "mono"))}
            {ui::kv("pca.kit.password", ui::breakable(&k.password, "mono"))}
        </dl>
        <p class="small muted">{tr("pca.kit_text")}</p>
        <div class="sec-actions">
            {copy_button("dns.copy", text)}
            <button class="btn ghost sm" type="button" on:click=move |_| { let _ = window().print(); }><Icon icon=icons::FILE_TEXT size=14 />{tr("pca.kit.print")}</button>
        </div>
    }
    .into_any();
    let foot = ui::close_foot(close);
    ui::dialog(DlgKind::Normal, Signal::stored(t("pca.kit").to_string()), close, body, Some(foot))
}

// ------------------------------------------------------------------ pairing

/// What to run on the PC once a pairing code exists: the code, the NAS certificate's
/// fingerprint, the install and pair commands (also the btrfs tab's pairing).
pub(super) fn pairing_steps(c: &PairingCreated) -> AnyView {
    let cmd = c.command.replace("{url}", &origin());
    // the release names each build after `uname -m` (x86_64, aarch64): the PC picks its own
    let install = format!("A=$(uname -m) && curl -fLO {AGENT_DOWNLOAD}-$A && chmod +x rynas-agent-$A && sudo install rynas-agent-$A /usr/local/bin/rynas-agent");
    view! {
        {ui::note(Tone::Ok, icons::CIRCLE_CHECK, ui::text(tf("pca.code_valid", &[("until", &i18n::datetime(c.expires_ms))])))}
        <dl class="kvs">
            {ui::kv("pca.code", ui::breakable(&c.code, "mono"))}
            {c.fingerprint.clone().map(|f| ui::kv("pca.fingerprint", ui::breakable(f.as_str(), "mono small")))}
        </dl>
        <h4 class="small"><strong>{tr("pca.step.install")}</strong></h4>
        <pre class="app-code">{install.clone()}</pre>
        <div class="sec-actions">{copy_button_for("dns.copy", t("pca.copy_install").to_string(), install)}</div>
        <h4 class="small"><strong>{tr("pca.step.pair")}</strong></h4>
        <pre class="app-code">{cmd.clone()}</pre>
        <div class="sec-actions">{copy_button_for("dns.copy", t("pca.copy_pair").to_string(), cmd)}</div>
        <p class="small muted">{tr("pca.step.note")}</p>
    }
    .into_any()
}

/// The address the restore command gives the agent: the NAS' own HTTPS port (`:8443`, whose
/// certificate is the fingerprint shown) at the host this page was opened with, and whether
/// that host is this browser's own machine (the PC cannot reach it).
fn restore_nas_url() -> (String, bool) {
    let loc = window().location();
    let host = loc.hostname().unwrap_or_default();
    let url = if loc.protocol().unwrap_or_default() == "https:" && loc.port().unwrap_or_default() == "8443" {
        origin()
    } else {
        format!("https://{host}:8443")
    };
    let local = host == "localhost" || host.ends_with(".localhost") || host.starts_with("127.") || host == "[::1]";
    (url, local)
}

/// The certificate a TUI sees at the address this page was opened with: the one of
/// `served_certificates` that covers this host (rynas-caddy's for a proxied name), else the
/// interface's own.
pub(super) fn pinned_fingerprint(o: &PcBackupOverview) -> Option<String> {
    let host = window().location().hostname().unwrap_or_default();
    o.served_certificates
        .iter()
        .find(|c| c.covers(&host))
        .map(|c| c.fingerprint.clone())
        .or_else(|| o.fingerprint.clone())
}

/// After "Restore code" (both restore panels): the code, the NAS certificate and address, a
/// warning when that address only works on this machine, then the two commands to run on
/// the PC, each with its own Copy. `fingerprint`: [`pinned_fingerprint`].
pub(super) fn restore_code_view(c: &RestoreCodeCreated, fingerprint: Option<String>) -> AnyView {
    let (nas, local) = restore_nas_url();
    let fingerprint = fingerprint.filter(|f| !f.is_empty() && f.bytes().all(|b| b.is_ascii_hexdigit() || b == b':'));
    // the build for the PC's own architecture (`uname -m`), in each command: they may be
    // pasted into different shells
    let download = format!("curl -fLO {AGENT_DOWNLOAD}-$(uname -m) && chmod +x rynas-agent-$(uname -m)");
    let restore = match &fingerprint {
        Some(f) => format!("sudo ./rynas-agent-$(uname -m) restore --nas {nas} --fingerprint {f}"),
        None => format!("sudo ./rynas-agent-$(uname -m) restore --nas {nas}"),
    };
    let host = window().location().hostname().unwrap_or_default();
    view! {
        {ui::note(Tone::Ok, icons::LIFE_BUOY, ui::text(tf("pca.restore_code_valid", &[("until", &i18n::datetime(c.expires_ms))])))}
        <dl class="kvs">
            {ui::kv("pca.restore_code", ui::breakable(&c.code, "mono"))}
            {fingerprint.clone().map(|f| ui::kv("pca.fingerprint", ui::breakable(&f, "mono small")))}
            {ui::kv("pca.restore_nas", ui::breakable(&nas, "mono small"))}
        </dl>
        {local.then(|| ui::note(Tone::Warn, icons::TRIANGLE_ALERT, ui::text(tf("pca.restore_nas_local", &[("host", &host)]))))}
        <p class="small muted">{tr("pca.restore_steps")}</p>
        <h4 class="small"><strong>{tr("pca.rstep.download")}</strong></h4>
        <pre class="app-code">{download.clone()}</pre>
        <div class="sec-actions">{copy_button_for("dns.copy", t("pca.copy_download").to_string(), download)}</div>
        <h4 class="small"><strong>{tr("pca.rstep.run")}</strong></h4>
        <pre class="app-code">{restore.clone()}</pre>
        <div class="sec-actions">{copy_button_for("dns.copy", t("pca.copy_restore").to_string(), restore)}</div>
        <p class="small muted">{tr(if fingerprint.is_some() { "pca.restore_nas_note" } else { "pca.restore_nas_note_nofp" })}</p>
    }
    .into_any()
}

fn pair_dialog(tab: Tab) -> AnyView {
    let close = Callback::new(move |_| tab.pair.set(false));
    let description = RwSignal::new(String::new());
    let mode = RwSignal::new("own".to_string());
    let group = RwSignal::new(String::new());
    let quota = RwSignal::new(String::new());
    let busy = RwSignal::new(false);
    let error = RwSignal::new(None::<String>);
    let created = RwSignal::new(None::<PairingCreated>);
    let groups = move || tab.data.data.with(|d| d.as_ref().map(|d| d.groups.clone()).unwrap_or_default());
    let budget = move || tab.data.data.with(|d| d.as_ref().map(|d| d.memory_budget_bytes).unwrap_or(0));
    let create = move |_| {
        let join = mode.get_untracked() == "join";
        let body = PairingRequest {
            description: description.get_untracked().trim().to_string(),
            group: join.then(|| group.get_untracked()).filter(|g| !g.is_empty()),
            quota_gib: quota.get_untracked().trim().parse().ok(),
            btrfs_target: None,
        };
        busy.set(true);
        error.set(None);
        spawn_local(async move {
            let r = api::post::<_, PairingCreated>(&format!("{URL}/pairings"), Some(&body)).await;
            let _ = busy.try_set(false);
            match r {
                Ok(c) => {
                    created.set(Some(c));
                    tab.data.reload();
                }
                Err(e) => error.set(Some(e.text())),
            }
        });
    };
    const MODES: &[(&str, &str)] = &[("own", "pca.own_group"), ("join", "pca.join_group")];
    let join_view = move || {
        (mode.get() == "join").then(|| {
            let gs = groups();
            if gs.is_empty() {
                return ui::empty_line("pca.no_groups");
            }
            if group.get_untracked().is_empty()
                && let Some(g) = gs.first()
            {
                group.set(g.group.clone());
            }
            let chosen = gs.iter().find(|g| g.group == group.get()).cloned();
            let warn = chosen.as_ref().map(|g| {
                let n = g.devices.len().max(1) as u64;
                let after = g.maintenance.estimate_bytes / n * (n + 1);
                (after > budget() && budget() > 0).then(|| ui::note(Tone::Warn, icons::MEMORY_STICK, ui::text(tf("pca.join_memory", &[("mem", &i18n::bytes(after)), ("budget", &i18n::bytes(budget()))]))))
            });
            view! {
                <div class="field">
                    <label class="field-label" for="pca-group">{tr("pca.col.group")}</label>
                    <select id="pca-group" class="input" on:change=move |ev| group.set(event_target_value(&ev))>
                        {gs.iter().map(|g| {
                            let v = g.group.clone();
                            let sel = v == group.get_untracked();
                            view! { <option value=v.clone() selected=sel>{format!("{} ({})", v, g.devices.join(", "))}</option> }
                        }).collect_view()}
                    </select>
                </div>
                {ui::note(Tone::Warn, icons::SHIELD_ALERT, ui::text(t("pca.join_warning").to_string()))}
                {warn.flatten()}
            }
            .into_any()
        })
    };
    let form = move || {
        view! {
            {text_field("bk.f.description", description.into(), Callback::new(move |v| description.set(v)), Signal::stored(None), In { maxlength: 120, placeholder: t("pca.description_example"), ..In::default() })}
            {segmented("pca.col.group", MODES, mode.into(), Callback::new(move |v| mode.set(v)))}
            <p class="field-help">{move || if mode.get() == "join" { t("pca.join_help") } else { t("pca.own_help") }}</p>
            {join_view}
            <Show when=move || mode.get() == "own">
                {number_field("pca.f.quota", Some("pca.f.quota_help"), quota.into(), Callback::new(move |v| quota.set(v)), 0, 100_000)}
            </Show>
            {form_error(error)}
        }
        .into_any()
    };
    let done = move || created.get().map(|c| pairing_steps(&c));
    let body = view! { {move || if created.with(Option::is_some) { done().unwrap_or_else(|| ().into_any()) } else { form() }} }.into_any();
    let foot = view! {
        <button type="button" class="btn ghost" on:click=move |_| close.run(())>{move || if created.with(Option::is_some) { t("close") } else { t("cancel") }}</button>
        <Show when=move || created.with(Option::is_none)>
            <button type="button" class="btn primary" disabled=move || busy.get() on:click=create>{spinner(busy)}<Icon icon=icons::KEY size=16 />{tr("pca.make_code")}</button>
        </Show>
    }
    .into_any();
    ui::dialog(DlgKind::Normal, Signal::derive(move || t("bk.add").to_string()), close, body, Some(foot))
}

// ------------------------------------------------------------------ settings of the feature

fn settings_dialog(tab: Tab) -> AnyView {
    let close = Callback::new(move |_| tab.settings.set(false));
    let cur = tab.data.data.with_untracked(|d| d.as_ref().map(|d| d.settings.clone())).unwrap_or_default();
    let folder = RwSignal::new(cur.folder.clone());
    let quota = RwSignal::new(cur.default_quota_gib.to_string());
    let hour = RwSignal::new(cur.maintenance_hour.min(23));
    // the nightly maintenance is a scheduler task: its next runs as the NAS computes them
    let next = crate::schedule::window::NextRuns::new(move || Some(crate::schedule::window::daily(hour.get(), 0)));
    let pct = RwSignal::new(if cur.maintenance_memory_pct == 0 { "40".to_string() } else { cur.maintenance_memory_pct.to_string() });
    const CHUNKING: &[(&str, &str)] = &[("auto", "pca.chunk.auto"), ("small", "pca.chunk.small"), ("large", "pca.chunk.large")];
    let chunking = RwSignal::new(
        match cur.chunking {
            PcChunking::Auto => "auto",
            PcChunking::Small => "small",
            PcChunking::Large => "large",
        }
        .to_string(),
    );
    // restore requests approved from a phone: where they may come from, plain HTTP
    let sources = RwSignal::new(cur.restore_request_sources.join("\n"));
    let over_http = RwSignal::new(cur.restore_requests_over_http);
    let folder_err = RwSignal::new(None::<String>);
    let error = RwSignal::new(None::<String>);
    let busy = RwSignal::new(false);
    let save = move |_| {
        let n = |s: RwSignal<String>| s.get_untracked().trim().parse::<u32>().unwrap_or(0);
        let body = PcAgentSettings {
            folder: folder.get_untracked().trim().to_string(),
            default_quota_gib: n(quota),
            maintenance_hour: hour.get_untracked().min(23),
            maintenance_memory_pct: n(pct).clamp(10, 80) as u8,
            chunking: match chunking.get_untracked().as_str() {
                "small" => PcChunking::Small,
                "large" => PcChunking::Large,
                _ => PcChunking::Auto,
            },
            restore_request_sources: sources.get_untracked().split(['\n', ',']).map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect(),
            restore_requests_over_http: over_http.get_untracked(),
        };
        busy.set(true);
        error.set(None);
        spawn_local(async move {
            let r = api::put::<_, serde_json::Value>(&format!("{URL}/settings"), &body).await;
            let _ = busy.try_set(false);
            match r {
                Ok(_) => {
                    toast(Tone::Ok, t("bk.saved").to_string());
                    tab.data.reload();
                    tab.settings.set(false);
                }
                Err(e) if e.field() == Some("folder") => folder_err.set(Some(e.text())),
                Err(e) => error.set(Some(e.text())),
            }
        });
    };
    let body = view! {
        {text_field("pca.f.folder", folder.into(), Callback::new(move |v| { folder_err.set(None); folder.set(v); }), folder_err.into(), In { mono: true, maxlength: 512, help: Some("pca.f.folder_help"), placeholder: "/volume1/pc-backup", ..In::default() })}
        {number_field("pca.f.default_quota", Some("pca.f.quota_help"), quota.into(), Callback::new(move |v| quota.set(v)), 0, 100_000)}
        <div class="form-row">
            {crate::schedule::window::hour_select("pca.f.hour", Some("pca.f.hour_help"), hour.into(), Callback::new(move |v| hour.set(v)))}
            {number_field("pca.f.memory", Some("pca.f.memory_help"), pct.into(), Callback::new(move |v| pct.set(v)), 10, 80)}
        </div>
        {next.view(|| 0)}
        {select_field("pca.f.chunking", Some("pca.f.chunking_help"), CHUNKING, chunking.into(), Callback::new(move |v| chunking.set(v)))}
        {area_field("pca.f.restore_sources", sources.into(), Callback::new(move |v| sources.set(v)), Some("pca.f.restore_sources_help"), "192.168.1.0/24")}
        {crate::form::switch("pca.f.restore_http", Some("pca.f.restore_http_help"), over_http.into(), Callback::new(move |v| over_http.set(v)))}
        {form_error(error)}
    }
    .into_any();
    let foot = save_bar_with(SaveBar::new(busy, "save", close, Callback::new(save)));
    ui::dialog(DlgKind::Normal, Signal::stored(t("pca.settings").to_string()), close, body, Some(foot))
}

// ------------------------------------------------------------------ the drawer of a PC

fn drawer(tab: Tab, device: String) -> AnyView {
    let close = Callback::new(move |_| tab.open.set(None));
    let dev = StoredValue::new(device.clone());
    let detail = Remote::<PcDeviceDetail>::new(dev_url(&device));
    let versions = Remote::<Vec<SnapshotEntry>>::new(format!("{}/versions", dev_url(&device)));
    // live like the list behind it: read again every 5 s while the PC backs up (as the drawer
    // or the list sees it: a scheduled run that began after the drawer opened) or a command
    // waits for it; when a run ends, its versions are read again too
    let busy_now = move || {
        let name = dev.get_value();
        detail.data.with(|d| d.as_ref().is_some_and(|d| d.device.state == PcState::Running || command_waiting(&d.device)))
            || tab.data.data.with(|o| o.as_ref().is_some_and(|o| o.devices.iter().any(|x| x.device == name && x.state == PcState::Running)))
    };
    crate::live::poll_while(5000, busy_now, move || detail.reload());
    let was_running = StoredValue::new(false);
    Effect::new(move |_| {
        let running = detail.data.with(|d| d.as_ref().is_some_and(|d| d.device.state == PcState::Running));
        if was_running.get_value() && !running {
            versions.reload();
            tab.data.reload();
        }
        was_running.set_value(running);
    });
    // Wake (and Sleep) when a Wake-on-LAN device is linked to this PC
    let wake = crate::pages::wake::pc::PcWake::new(device.clone());
    wake.start();
    let browse = RwSignal::new(None::<String>);
    let edit = RwSignal::new(false);
    let ask_revoke = RwSignal::new(false);
    let code = RwSignal::new(None::<RestoreCodeCreated>);
    let busy = RwSignal::new(false);
    let error = RwSignal::new(None::<String>);
    let command = move |what: &'static str| {
        let u = format!("{}/{what}", dev_url(&dev.get_value()));
        busy.set(true);
        error.set(None);
        spawn_local(async move {
            let r = api::post_empty::<()>(&u, None).await;
            let _ = busy.try_set(false);
            match r {
                Ok(()) => {
                    toast(Tone::Ok, t(if what == "cancel" { "pca.cancel_sent" } else { "pca.backup_sent" }).to_string());
                    detail.reload();
                    tab.data.reload();
                }
                Err(e) => error.set(Some(e.text())),
            }
        });
    };
    let make_code = move |_| {
        let u = format!("{}/restore-code", dev_url(&dev.get_value()));
        error.set(None);
        spawn_local(async move {
            match api::post::<(), RestoreCodeCreated>(&u, None).await {
                Ok(c) => code.set(Some(c)),
                Err(e) => error.set(Some(e.text())),
            }
        });
    };
    let revoke = Callback::new(move |_| {
        let d = dev.get_value();
        run_task(tab, "DELETE", dev_url(&d), tf("pca.revoked", &[("device", &d)]), busy, error, Callback::new(move |_| {
            ask_revoke.set(false);
            detail.reload();
        }));
    });
    // which folds are open, kept while the progress polls build the body again
    let folds = ui::Folds::new();
    let content = move || {
        let Some(d) = detail.data.get() else { return ().into_any() };
        let p = d.device.clone();
        let run = p.last_run.clone();
        let progress = p.progress.as_ref().map(progress_view);
        // the error of the last run while it is the news: failed, nothing running
        let last_error = (p.state == PcState::Failed && p.progress.is_none()).then(|| run.as_ref().and_then(run_error)).flatten();
        let ready = if p.bare_metal.ready {
            ui::status(Tone::Ok, t("pca.ready.yes").to_string())
        } else {
            // a manual layout says which group or volume and why (the NAS's lines, shown below
            // the list at full width), when known
            let has_details = !p.bare_metal.details.is_empty();
            view! {
                <div class="cell-main">
                    {ui::status(Tone::Warn, t("bkpc.bm.not_ready").to_string())}
                    {p.bare_metal.reasons.iter().filter(|r| !(has_details && **r == ReadyReason::ManualLayout)).map(|r| view! { <span class="cell-sub small">{tr(reason_text(*r))}</span> }).collect_view()}
                </div>
            }
            .into_any()
        };
        let captures = run.as_ref().map(|r| {
            r.captures
                .iter()
                .map(|c| view! { <li><span class="mono">{c.path.clone()}</span>" · "{c.fstype.clone()}" · "{tr(method_text(c.method))}{c.note_code.as_ref().and_then(capture_note_text).or_else(|| agent_note(c.btrfs.as_ref(), |s| s.snapshot.as_str(), c.note.as_deref())).map(|n| format!(" ({n})"))}</li> })
                .collect_view()
        });
        let history = d
            .history
            .iter()
            .take(10)
            .map(|h| {
                let what = if h.restore { t("pca.h.restore").to_string() } else { t("pca.h.backup").to_string() };
                ui::row(vec![
                    ui::text_cell("pca.col.when", "tnum", i18n::datetime(h.started_ms)),
                    ui::text_cell("pca.col.what", "", what),
                    ui::cell("col.status", "wrap", if h.ok { ui::status(Tone::Ok, t("pca.h.ok").to_string()) } else { view! { <div class="cell-main">{ui::status(Tone::Err, t("pca.st.failed").to_string())}<span class="cell-sub small">{run_error(h).unwrap_or_default()}</span></div> }.into_any() }),
                    ui::text_cell("pca.col.added", "num tnum", if h.restore { ui::DASH.into() } else { i18n::bytes(h.bytes_added) }),
                    ui::text_cell("tasks.col_duration", "num tnum", super::pcs::run_secs(h).map(i18n::elapsed).unwrap_or_else(|| ui::DASH.into())),
                ])
            })
            .collect::<Vec<_>>();
        let running = p.state == PcState::Running;
        // a backup running, or "Back up now" already waiting for the PC: not again
        let waiting = command_waiting(&p);
        let revoked = p.revoked;
        let bm_ready = p.bare_metal.ready;
        view! {
            {p.revoked.then(|| ui::note(Tone::Info, icons::LOCK, ui::text(t("pca.revoked_note").to_string())))}
            {p.retention_hold.as_ref().map(hold_note)}
            <dl class="kvs">
                {ui::kv("col.status", view! {
                    <div class="cell-main">
                        <div class="chips">{device_chip(&p)}{not_seen_chip(&p)}{hold_chip(&p)}</div>
                        {off_note(&p).map(|n| view! { <span class="cell-sub small">{n}</span> })}
                    </div>
                }.into_any())}
                {ui::kv("pca.last_ok", ui::text(when(p.last_ok_ms)))}
                {ui::kv("pca.col.group", ui::text(p.group.clone()))}
                {ui::kv("pcb.backups", ui::text(i18n::count(u64::from(p.versions))))}
                {ui::kv("pca.col.uploaded", ui::text(i18n::bytes(p.uploaded_bytes)))}
                {ui::kv("pca.os", ui::text(format!("{} {} · rynas-agent {}", p.os, p.arch, p.agent_version)))}
                {ui::kv("pca.last_seen", ui::text(when(p.last_seen_ms)))}
                {ui::kv("bkpc.bm.title", ready)}
                {last_error.map(|e| ui::kv("pca.last_error", ui::breakable(e.as_str(), "small")))}
                {run.as_ref().filter(|r| r.changed_count > 0).map(|r| ui::kv("pca.changed", ui::text(i18n::tn("bk.al.n_files", r.changed_count, &[]))))}
                {run.as_ref().filter(|r| r.unread_count > 0).map(|r| ui::kv("pca.unread", ui::status(Tone::Warn, i18n::tn("bk.al.n_files", r.unread_count, &[]))))}
            </dl>
            {(!p.bare_metal.details.is_empty()).then(|| view! {
                <div class="small">
                    <p>{tr("pca.ready.manual_these")}</p>
                    <ul class="mono bk-wrap">{p.bare_metal.details.iter().map(|l| view! { <li>{l.clone()}</li> }).collect_view()}</ul>
                </div>
            })}
            {progress}
            {captures.map(|c| view! { {ui::fold(Some(folds), "pca.how_read", false, None, view! { <ul class="small">{c}</ul> }.into_any())} })}
            {run.as_ref().filter(|r| !r.unread.is_empty()).map(|r| view! {
                {ui::fold(Some(folds), "pca.unread", false, None, view! {
                    <p class="small muted">{tr("pca.unread_note")}</p>
                    <ul class="small mono bk-wrap">{r.unread.iter().map(|f| view! { <li>{f.clone()}</li> }).collect_view()}</ul>
                    {(r.unread_count > r.unread.len() as u64).then(|| view! { <p class="small muted">{tf("pca.changed_more", &[("n", &i18n::count(r.unread.len() as u64)), ("total", &i18n::count(r.unread_count))])}</p> })}
                }.into_any())}
            })}
            {run.as_ref().filter(|r| !r.changed_during.is_empty()).map(|r| view! {
                {ui::fold(Some(folds), "pca.changed", false, None, view! { 
                    <p class="small muted">{tr("pca.changed_note")}</p>
                    {changed_view(&r.changed_during, r.changed_count)}
                 }.into_any())}
            })}
            {form_error(error)}
            <div class="sec-actions">
                {(!revoked).then(|| view! {
                    <button class="btn primary sm" disabled=move || busy.get() || running || waiting
                        title=move || if running { t("pca.st.running") } else if waiting { t("pca.waiting_pc") } else { "" }
                        on:click=move |_| command("backup-now")><Icon icon=icons::PLAY size=14 />{tr("run_now")}</button>
                    // also takes back a "Back up now" still waiting for the PC
                    <button class="btn ghost sm" disabled=move || busy.get() || !(running || waiting) on:click=move |_| command("cancel")><Icon icon=icons::SQUARE size=14 />{tr("pca.cancel")}</button>
                })}
                <button class="btn ghost sm" on:click=make_code><Icon icon=icons::LIFE_BUOY size=14 />{tr("pca.restore_code")}</button>
            </div>
            {move || code.get().map(|c| {
                // a shared group is one repository: its restore key reads every PC in it
                let (shared, fingerprint) = tab.data.data.with(|d| {
                    (
                        d.as_ref().is_some_and(|d| d.groups.iter().any(|g| g.devices.len() > 1 && g.devices.contains(&c.device))),
                        d.as_ref().and_then(pinned_fingerprint),
                    )
                });
                view! {
                    // the panel above says what is missing; with the code in hand, say what it means
                    {(!bm_ready).then(|| ui::note(Tone::Warn, icons::TRIANGLE_ALERT, ui::text(t("pca.restore_not_ready").to_string())))}
                    {shared.then(|| ui::note(Tone::Warn, icons::TRIANGLE_ALERT, ui::text(t("pca.restore_code_shared").to_string())))}
                    {restore_code_view(&c, fingerprint)}
                }
            })}
            <h3 class="mini-title">{tr("pca.versions")}</h3>
            {move || versions.view(3, move || {
                let list = versions.data.get().unwrap_or_default();
                if list.is_empty() {
                    return ui::empty_line("pca.no_versions");
                }
                let rows = list.iter().map(|v| {
                    let id = v.id.clone();
                    let label = ui::verb_name("bk.browse", &v.id);
                    ui::row(vec![
                        ui::text_cell("pca.col.when", "tnum", i18n::datetime(v.time_ms)),
                        ui::text_cell("pca.col.files", "num tnum", v.files.map(i18n::count).unwrap_or_default()),
                        ui::text_cell("pca.col.on_pc", "num tnum", v.bytes.map(i18n::bytes).unwrap_or_default()),
                        ui::actions(view! { <button class="icon-btn sm" title=tr("bk.browse") aria-label=label on:click=move |_| browse.set(Some(id.clone()))><Icon icon=icons::FOLDER_OPEN size=16 /></button> }.into_any()),
                    ])
                }).collect::<Vec<_>>();
                view! {
                    {ui::table("pca-versions", &["pca.col.when", "#pca.col.files", "#pca.col.on_pc", ""], rows)}
                    // what each size means: read from the PC, new before compression, sent
                    <p class="field-help">{tr("pca.sizes_help")}</p>
                }
                .into_any()
            })}
            {(!history.is_empty()).then(|| view! {
                <h3 class="mini-title">{tr("pca.history")}</h3>
                {ui::table("pca-history", &["pca.col.when", "pca.col.what", "col.status", "#pca.col.added", "#tasks.col_duration"], history)}
            })}
        }
        .into_any()
    };
    // Wake and Power outside what the polls rebuild: an open menu stays open
    let body = view! { {wake.row()}{move || detail.view(8, content)} }.into_any();
    // a revoked PC (or one not read yet) has nothing to revoke or set
    let gone = Signal::derive(move || detail.data.with(|d| d.as_ref().is_none_or(|d| d.device.revoked)));
    let settings = view! {
        <button type="button" class="btn ghost" disabled=move || gone.get() on:click=move |_| edit.set(true)><Icon icon=icons::SETTINGS size=16 />{tr("bk.settings")}</button>
    }
    .into_any();
    let revoke_btn = ui::Danger {
        disabled: gone,
        ..ui::Danger::new("pca.revoke", Callback::new(move |_| {
            error.set(None);
            ask_revoke.set(true);
        }))
    };
    view! {
        {ui::detail_drawer(Signal::stored(device.clone()), close, true, body, Some(revoke_btn), Some(settings))}
        {move || ask_revoke.get().then(|| ui::confirm(Confirm { busy, error, ..Confirm::new(tf("pca.revoke_title", &[("device", &dev.get_value())]), t("pca.revoke_text").to_string(), "pca.revoke", true, revoke, Callback::new(move |_| ask_revoke.set(false))) }))}
        {move || browse.get().map(|v| browse_drawer(dev.get_value(), v, Callback::new(move |_| browse.set(None))))}
        // outside what the progress polls rebuild: the dialog is made once from the PC as read
        // when it opens, so a reload while a backup runs does not throw the edits away
        {move || edit.get().then(|| detail.data.with_untracked(|d| d.as_ref().map(|d| d.device.clone()))).flatten().map(|p| device_settings(p, Callback::new(move |_| { detail.reload(); tab.data.reload(); }), Callback::new(move |_| edit.set(false))))}
    }
    .into_any()
}

/// The rynas-agent part of a btrfs-method PC's drawer (Backup › PCs: btrfs snapshots), in
/// pieces the drawer places: status and live progress (or, with no agent paired under this
/// name yet, the code waiting for it or Make a code), Back up now / Cancel for the drawer's
/// single button row, the last runs, the revoke confirmation. The schedule and Revoke live
/// in the folder's Settings.
pub(super) struct AgentCtl {
    /// The agent paired under the folder's name (fetched once the folder says so).
    pub detail: Remote<PcDeviceDetail>,
    dev: StoredValue<String>,
    busy: RwSignal<bool>,
    error: RwSignal<Option<String>>,
    created: RwSignal<Option<PairingCreated>>,
    /// The codes waiting (read only while no agent is paired).
    overview: Remote<PcBackupOverview>,
    /// The revoke confirmation (asked from the folder's Settings).
    pub ask_revoke: RwSignal<bool>,
    changed: Callback<()>,
    /// The last run's subvolumes are unfolded (kept across the progress polls).
    captures_open: RwSignal<bool>,
    /// Wake (and Sleep) when a Wake-on-LAN device is linked to this PC.
    wake: crate::pages::wake::pc::PcWake,
}

impl Clone for AgentCtl {
    fn clone(&self) -> Self {
        *self
    }
}
impl Copy for AgentCtl {}

impl AgentCtl {
    /// Nothing is fetched until [`AgentCtl::start`]. `changed`: the folder may have changed
    /// (a revoke).
    pub fn new(device: String, ask_revoke: RwSignal<bool>, changed: Callback<()>) -> Self {
        let detail = Remote::<PcDeviceDetail>::idle(dev_url(&device));
        let ctl = AgentCtl {
            detail,
            wake: crate::pages::wake::pc::PcWake::new(device.clone()),
            dev: StoredValue::new(device),
            busy: RwSignal::new(false),
            error: RwSignal::new(None),
            created: RwSignal::new(None),
            overview: Remote::idle(URL),
            ask_revoke,
            changed,
            captures_open: RwSignal::new(false),
        };
        // live progress: read again every 5 s while the PC backs up and the page is visible
        crate::live::poll_while(
            5000,
            move || ctl.detail.data.with(|d| d.as_ref().is_some_and(|d| d.device.state == PcState::Running || command_waiting(&d.device))),
            move || ctl.detail.reload(),
        );
        // no agent yet: the codes already made for this folder
        Effect::new(move |_| {
            if ctl.unpaired() {
                ctl.overview.reload();
            }
        });
        ctl
    }

    pub fn start(self) {
        self.detail.reload();
        self.wake.start();
    }

    /// No agent is paired under this name (tracked).
    fn unpaired(self) -> bool {
        self.detail.err.with(|e| e.as_deref() == Some("not_found")) && self.detail.data.with(Option::is_none)
    }

    fn command(self, what: &'static str) {
        let u = format!("{}/{what}", dev_url(&self.dev.get_value()));
        self.busy.set(true);
        self.error.set(None);
        spawn_local(async move {
            let r = api::post_empty::<()>(&u, None).await;
            let _ = self.busy.try_set(false);
            match r {
                Ok(()) => {
                    toast(Tone::Ok, t(if what == "cancel" { "pca.cancel_sent" } else { "pca.backup_sent" }).to_string());
                    self.detail.reload();
                }
                Err(e) => {
                    let _ = self.error.try_set(Some(e.text()));
                }
            }
        });
    }

    /// No agent yet: the code waiting for this PC (with Cancel), or Make a code.
    /// A pairing code for this PC: the first one, or again for a PC already paired (system or
    /// agent reinstalled: the NAS keeps its folder, history and settings, the old token stops).
    pub fn pair_again(self) {
        let body = PairingRequest { btrfs_target: Some(self.dev.get_value()), ..Default::default() };
        self.busy.set(true);
        self.error.set(None);
        spawn_local(async move {
            let r = api::post::<_, PairingCreated>(&format!("{URL}/pairings"), Some(&body)).await;
            let _ = self.busy.try_set(false);
            match r {
                Ok(c) => {
                    self.created.set(Some(c));
                    self.overview.reload();
                    // the code and its command show in the status card: bring it into view
                    if let Ok(Some(card)) = document().query_selector("dialog[open] .status-card") {
                        card.scroll_into_view();
                    }
                }
                Err(e) => self.error.set(Some(e.text())),
            }
        });
    }

    /// Whether the paired PC does not call any more (see [`unreachable`]), `None` without a
    /// paired PC; tracked.
    pub fn away(self) -> Option<bool> {
        self.detail.data.with(|d| d.as_ref().filter(|d| !d.device.revoked).map(|d| unreachable(&d.device)))
    }

    /// The code made by Pair again for a paired PC, with its command and Cancel.
    fn repair_view(self) -> AnyView {
        view! {
            {move || self.created.get().map(|c| {
                let id = c.id.clone();
                let u = format!("{URL}/pairings/{}", api::encode(&id));
                view! {
                    {ui::note(Tone::Info, icons::KEY, ui::text(t("pca.pair_again_text").to_string()))}
                    {pairing_steps(&c)}
                    <div class="sec-actions">
                        <button class="btn ghost sm" on:click=move |_| {
                            let u = u.clone();
                            self.error.set(None);
                            spawn_local(async move {
                                match api::delete_empty(&u).await {
                                    Ok(_) => self.created.set(None),
                                    Err(e) => self.error.set(Some(e.text())),
                                }
                            });
                        }><Icon icon=icons::X size=14 />{tr("pca.pairing_cancel")}</button>
                    </div>
                }
            })}
        }
        .into_any()
    }

    fn unpaired_view(self) -> AnyView {
        let dev = self.dev;
        let pair = move |_| self.pair_again();
        let cancel = move |id: String| {
            let u = format!("{URL}/pairings/{}", api::encode(&id));
            self.error.set(None);
            spawn_local(async move {
                match api::delete_empty(&u).await {
                    Ok(_) => {
                        if self.created.try_with_untracked(|c| c.as_ref().is_some_and(|c| c.id == id)) == Some(true) {
                            self.created.set(None);
                        }
                        self.overview.reload();
                    }
                    Err(e) => self.error.set(Some(e.text())),
                }
            });
        };
        let waiting = move || {
            self.overview
                .data
                .with(|o| o.as_ref().map(|o| o.pairings.iter().filter(|p| p.btrfs_target.as_deref() == Some(dev.get_value().as_str())).cloned().collect::<Vec<_>>()).unwrap_or_default())
        };
        view! {
            {ui::note(Tone::Info, icons::KEY, ui::text(t("pcb.agent.unpaired").to_string()))}
            {move || match self.created.get() {
                Some(c) => {
                    let id = c.id.clone();
                    view! {
                        {pairing_steps(&c)}
                        <div class="sec-actions">
                            <button class="btn ghost sm" on:click=move |_| cancel(id.clone())><Icon icon=icons::X size=14 />{tr("pca.pairing_cancel")}</button>
                        </div>
                    }
                    .into_any()
                }
                None => {
                    let list = waiting();
                    if list.is_empty() {
                        view! {
                            <div class="sec-actions">
                                <button class="btn primary sm" disabled=move || self.busy.get() on:click=pair>{spinner(self.busy)}<Icon icon=icons::KEY size=14 />{tr("pca.make_code")}</button>
                            </div>
                        }
                        .into_any()
                    } else {
                        list.into_iter()
                            .map(|p| {
                                let id = p.id.clone();
                                let label = format!("{}: {}", t("pca.pairing_cancel"), dev.get_value());
                                view! {
                                    <p class="small">{tf("pcb.agent.code_waiting", &[("until", &i18n::datetime(p.expires_ms))])}</p>
                                    <div class="sec-actions">
                                        <button class="btn ghost sm" aria-label=label on:click=move |_| cancel(id.clone())><Icon icon=icons::X size=14 />{tr("pca.pairing_cancel")}</button>
                                    </div>
                                }
                            })
                            .collect_view()
                            .into_any()
                    }
                }
            }}
            {form_error(self.error)}
        }
        .into_any()
    }

    /// The PC's one status card: the status with the live progress under it, the last good
    /// run, the schedule and the agent on one line, the last run's error, its subvolumes
    /// (folded), Back up now / Cancel. With no agent paired under this name: `folder` (the
    /// folder's own status line) and the code waiting for it, or Make a code.
    pub fn status(self, folder: ViewFn, settings: Callback<()>) -> AnyView {
        let content = move || {
            let Some(d) = self.detail.data.get() else { return ().into_any() };
            let p = d.device.clone();
            let run = p.last_run.clone();
            let progress = p.progress.as_ref().map(progress_view);
            let captures = run.as_ref().filter(|r| !r.captures.is_empty()).map(|r| {
                r.captures
                    .iter()
                    .map(|c| view! { <li><span class="mono">{c.path.clone()}</span>" · "{tr(method_text(c.method))}{c.note_code.as_ref().and_then(capture_note_text).or_else(|| agent_note(c.btrfs.as_ref(), |s| s.snapshot.as_str(), c.note.as_deref())).map(|n| format!(" ({n})"))}</li> })
                    .collect_view()
            });
            // the error of the last run while it is the news: failed, nothing running
            let last_error = (p.state == PcState::Failed && p.progress.is_none()).then(|| run.as_ref().and_then(run_error)).flatten();
            let last_ok = match p.last_ok_ms {
                Some(ms) => tf("pcb.last_ok_on", &[("when", &i18n::datetime(ms))]),
                None => t("pcb.never").to_string(),
            };
            // mounted subvolumes the runs leave out (a choice in Settings): a plain line, the chip
            // stays as it is
            let unsent = d.manifest.as_ref().map(|m| m.unsent_mounts()).unwrap_or_default();
            let unsent_note = (!unsent.is_empty() && !p.revoked).then(|| {
                let list = unsent.iter().map(|(m, s)| format!("{m} ({s})")).collect::<Vec<_>>().join(", ");
                ui::note(Tone::Info, icons::INFO, ui::text(tf("pcb.not_included", &[("list", &list)])))
            });
            let paused = p.settings.plan.paused && !p.revoked && p.state != PcState::Running;
            let chip = device_chip(&p);
            let resume = paused.then(|| view! { <button type="button" class="link-btn" on:click=move |_| settings.run(())>{tr("pcb.resume")}</button> });
            // paused under a stronger chip (failed): said on the meta line
            let paused_chip = paused && p.state != PcState::Failed;
            let every = match (p.settings.plan.calendar.is_some(), p.settings.plan.window.is_some()) {
                (true, true) => "pcb.agent.calendar_window",
                (true, false) => "pca.f.mode.calendar",
                (false, true) => "pcb.agent.every_h_window",
                (false, false) => "pcb.agent.every_h",
            };
            let plan = if paused { (!paused_chip).then(|| t("pca.f.paused").to_string()) } else { Some(tf(every, &[("n", &p.settings.plan.interval_hours.to_string())])) };
            let agent = tf("pcb.agent_os", &[("os", &p.os), ("arch", &p.arch), ("v", &p.agent_version)]);
            // the last contact matters when the PC is late; a PC that is off says so under the chip
            let off = off_note(&p);
            let seen = (off.is_none() && matches!(p.state, PcState::Late | PcState::Critical)).then(|| tf("pcb.last_seen_on", &[("when", &when(p.last_seen_ms))]));
            let not_seen = not_seen_chip(&p);
            view! {
                {p.revoked.then(|| ui::note(Tone::Info, icons::LOCK, ui::text(t("pcb.agent.revoked").to_string())))}
                <div class="status-card-head">{chip}{not_seen}{resume}</div>
                {off.map(|n| view! { <p class="cell-sub small">{n}</p> })}
                {progress}
                {unsent_note}
                {last_error.map(|e| ui::note(Tone::Err, icons::TRIANGLE_ALERT, ui::breakable(e.as_str(), "small")))}
                <p class="status-meta small"><span>{last_ok}</span>{plan.map(|s| view! { <span>{s}</span> })}<span>{agent}</span>{seen.map(|s| view! { <span>{s}</span> })}</p>
                {captures.map(|c| view! { <details class="fold sub" open=move || self.captures_open.get() on:toggle=move |ev| {
                let open = event_target::<web_sys::Element>(&ev).has_attribute("open");
                if self.captures_open.get_untracked() != open {
                    self.captures_open.set(open);
                }
            }><summary><Icon icon=icons::CHEVRON_RIGHT size=14 />{tr("pcb.agent.last_run")}</summary><ul class="small bkpc-gaps">{c}</ul></details> })}
            }
            .into_any()
        };
        // a memo: the progress polls must not rebuild the whole block twice
        let unpaired = Memo::new(move |_| self.unpaired());
        view! {
            <section class="status-card">
                {move || if unpaired.get() {
                    view! { <div class="status-card-head">{folder.run()}</div>{self.unpaired_view()} }.into_any()
                } else {
                    view! { {self.detail.view(3, content)}{self.buttons()}{self.repair_view()}{form_error(self.error)} }.into_any()
                }}
            </section>
        }
        .into_any()
    }

    /// Run now, at the bottom of the status card, and Cancel while a backup runs (nothing
    /// without a live agent).
    fn buttons(self) -> AnyView {
        // (running, Run now still waiting for the PC, the PC unreachable)
        let live = move || {
            self.detail.data.with(|d| {
                d.as_ref().filter(|d| !d.device.revoked).map(|d| {
                    let p = &d.device;
                    let waiting = command_waiting(p) && matches!(p.command, Some(AgentCommand::BackupNow { .. }));
                    (p.state == PcState::Running, waiting, unreachable(p))
                })
            })
        };
        view! {
            {move || live().map(|(running, waiting, away)| view! {
                <div class="sec-actions">
                    {if waiting {
                        // asked already: the PC takes it at its next contact
                        view! { <button class="btn primary sm" disabled=true><Icon icon=icons::CLOCK size=14 />{tr("pca.waiting_pc")}</button> }.into_any()
                    } else {
                        view! { <button class="btn primary sm" disabled=move || self.busy.get() || running on:click=move |_| self.command("backup-now")><Icon icon=icons::PLAY size=14 />{tr("run_now")}</button> }.into_any()
                    }}
                    {running.then(|| view! { <button class="btn ghost sm" disabled=move || self.busy.get() on:click=move |_| self.command("cancel")><Icon icon=icons::CIRCLE_STOP size=14 />{tr("pca.cancel")}</button> })}
                    // gone for long: maybe reinstalled, pair it again (elsewhere in Folder and rules)
                    {move || (away && self.created.with(Option::is_none)).then(|| view! { <button class="btn ghost sm" disabled=move || self.busy.get() on:click=move |_| self.pair_again()><Icon icon=icons::KEY size=14 />{tr("pca.pair_again")}</button> })}
                    {(waiting || away).then(|| view! { <span class="small muted">{tr("pca.starts_on_contact")}</span> })}
                </div>
            })}
            // Wake and Power outside what the polls rebuild: an open menu stays open
            {self.wake.row()}
        }
        .into_any()
    }

    /// The revoke confirmation.
    pub fn confirm(self) -> AnyView {
        let revoke = Callback::new(move |_| {
            let d = self.dev.get_value();
            self.busy.set(true);
            self.error.set(None);
            spawn_local(async move {
                let r = match api::delete::<rynas_api_types::TaskStarted>(&dev_url(&d)).await {
                    Ok(t) => tasks::follow(&t.task_id).await,
                    Err(e) => Err(e),
                };
                let _ = self.busy.try_set(false);
                match r {
                    Ok(task) if task.status == TaskStatus::Ok => {
                        toast(Tone::Ok, tf("pca.revoked", &[("device", &d)]));
                        self.ask_revoke.set(false);
                        self.detail.reload();
                        self.changed.try_run(());
                    }
                    Ok(task) => self.error.set(Some(tasks::task_error(&task))),
                    Err(e) => self.error.set(Some(e.text())),
                }
            });
        });
        view! {
            {move || self.ask_revoke.get().then(|| ui::confirm(Confirm { busy: self.busy, error: self.error, ..Confirm::new(tf("pca.revoke_title", &[("device", &self.dev.get_value())]), t("pcb.agent.revoke_text").to_string(), "pca.revoke", true, revoke, Callback::new(move |_| self.ask_revoke.set(false))) }))}
        }
        .into_any()
    }
}

/// A run's progress: a bar when the total is known, then the phase, the bytes, the speed and
/// what the agent is doing, on one line that wraps. While it sends, the status next to it
/// already says "Backing up": no phase word then (one verb for one running backup).
pub(super) fn progress_view(pr: &PcProgress) -> AnyView {
    let pct = if pr.bytes_total > 0 { (pr.bytes_done as f64 / pr.bytes_total as f64 * 100.0).min(100.0) } else { 0.0 };
    let mut parts = Vec::new();
    if pr.phase != AgentPhase::Uploading {
        parts.push(t(phase_text(pr.phase)).to_string());
    }
    if pr.bytes_total > 0 {
        parts.push(i18n::bytes_of(pr.bytes_done, pr.bytes_total));
    } else if pr.bytes_done > 0 {
        parts.push(i18n::bytes(pr.bytes_done));
    }
    if pr.speed_bps > 0 {
        parts.push(i18n::rate(pr.speed_bps));
    }
    if let Some(m) = agent_note(pr.btrfs.as_ref(), |s| s.subvolume.as_str(), pr.message.as_deref()) {
        parts.push(m);
    }
    view! {
        <div class="pca-progress">
            {(pr.bytes_total > 0).then(|| view! { <ui::Meter pct=pct /> })}
            <div class="pca-progress-line small tnum">{parts.into_iter().map(|p| view! { <span>{p}</span> }).collect_view()}</div>
        </div>
    }
    .into_any()
}

fn phase_text(p: AgentPhase) -> &'static str {
    match p {
        AgentPhase::Preparing => "pca.phase.preparing",
        AgentPhase::Snapshot => "pca.phase.snapshot",
        // not shown: the status says it (see `progress_view`)
        AgentPhase::Uploading => "pca.st.running",
        AgentPhase::Finishing => "pca.phase.finishing",
    }
}

/// The files changed while read, by folder (sorted), each with its file names in the order
/// the agent listed them.
fn changed_by_folder(paths: &[String]) -> Vec<(String, Vec<String>)> {
    let mut by: std::collections::BTreeMap<String, Vec<String>> = std::collections::BTreeMap::new();
    for p in paths {
        let (dir, name) = match p.rsplit_once('/') {
            Some(("", name)) => ("/".to_string(), name),
            Some((dir, name)) => (dir.to_string(), name),
            None => (String::new(), p.as_str()),
        };
        by.entry(dir).or_default().push(name.to_string());
    }
    by.into_iter().collect()
}

/// The list of files changed while read: one foldable row per folder with its count (open when
/// there is only one), and how many of the total the agent listed.
fn changed_view(paths: &[String], total: u64) -> AnyView {
    let groups = changed_by_folder(paths);
    let open = groups.len() == 1;
    let listed = paths.len() as u64;
    view! {
        <ul class="small pca-changed">
            {groups.into_iter().map(|(dir, names)| {
                let n = i18n::count(names.len() as u64);
                view! {
                    <li><details class="fold" open=open>
                        <summary><Icon icon=icons::CHEVRON_RIGHT size=14 /><span class="mono bk-wrap">{dir}</span><span class="muted pca-changed-n">{n}</span></summary>
                        <ul class="mono bk-wrap">{names.into_iter().map(|f| view! { <li>{f}</li> }).collect_view()}</ul>
                    </details></li>
                }
            }).collect_view()}
        </ul>
        {(total > listed).then(|| view! { <p class="small muted">{tf("pca.changed_more", &[("n", &i18n::count(listed)), ("total", &i18n::count(total))])}</p> })}
    }
    .into_any()
}


/// Why a filesystem was read the way it was, in the interface's language (agents from 0.8.21;
/// older ones: their English text through [`agent_note`]).
pub(super) fn capture_note_text(n: &CaptureNote) -> Option<String> {
    Some(match n {
        CaptureNote::LvmNoSpace { vg, lv } => tf("pca.note.lvm_no_space", &[("vg", vg), ("lv", lv)]),
        CaptureNote::LvmFailed { error } => tf("pca.note.lvm_failed", &[("error", error)]),
        CaptureNote::BtrfsFailed { error } => tf("pca.note.btrfs_failed", &[("error", error)]),
        CaptureNote::MountPointMissing => t("pca.note.mount_missing").to_string(),
        CaptureNote::FreezeRefused { error } => tf("pca.note.freeze_refused", &[("error", error)]),
        // a code from a newer agent: its English text
        CaptureNote::Other => return None,
    })
}

/// "Retention on hold" beside the state of a PC whose newest version misses files.
fn hold_chip(p: &PcDevice) -> Option<AnyView> {
    p.retention_hold.is_some().then(|| ui::status(Tone::Warn, t("bk.hold.title").to_string()))
}

/// Why no old version of the PC is removed, since when, and how that ends (the texts of the
/// NAS's own jobs).
fn hold_note(h: &RetentionHold) -> AnyView {
    let since = i18n::short_when(h.since_ms);
    let text = i18n::tn("bk.hold.text", h.count, &[("when", &since), ("first", &h.first)]);
    let waiting = (h.waiting > 0).then(|| i18n::tn("bk.hold.waiting", u64::from(h.waiting), &[]));
    ui::note(Tone::Warn, icons::TRIANGLE_ALERT, view! {
        <div class="cell-main">
            <span class="bk-wrap">{text}</span>
            <span class="cell-sub bk-wrap">{waiting.map(|w| format!("{w} "))}{tr("pca.hold.help")}</span>
        </div>
    }.into_any())
}

/// The error of a run: the NAS's refusal of a PC whose clock is behind in the interface's
/// language, any other as it came.
fn run_error(r: &PcRun) -> Option<String> {
    if !r.ok && r.clock_refused() {
        return Some(i18n::err_text(error_codes::SNAPSHOT_BACKDATED).to_string());
    }
    r.error.clone()
}

/// The agent's note on a subvolume (btrfs method) in the interface's language, from the
/// structured step (`name_of` picks the snapshot or the subvolume name); an older agent's
/// free text, or a files-method note, as it came.
pub(super) fn agent_note(step: Option<&BtrfsStep>, name_of: fn(&BtrfsStep) -> &str, raw: Option<&str>) -> Option<String> {
    let Some(s) = step else {
        // an older agent: its English text as it came
        return raw.filter(|r| !r.is_empty()).map(str::to_string);
    };
    // snapshot names as the snapshot list shows them ("@home · 12 Nov 2026, 03:00"); the
    // parent of an incremental send by its time only (its subvolume is the one named)
    let name = super::pcs::snapshot_label(name_of(s));
    Some(match (&s.error_code, &s.error, &s.parent) {
        (Some(c), _, _) if c == error_codes::SNAPSHOT_BACKDATED => tf("pcb.note.error", &[("error", i18n::err_text(c))]),
        (_, Some(e), _) => tf("pcb.note.error", &[("error", e)]),
        (Some(c), None, _) => tf("pcb.note.error", &[("error", c)]),
        (None, None, Some(p)) => tf("pcb.note.incr", &[("name", &name), ("parent", &super::pcs::stamp_text(p).unwrap_or_else(|| p.clone()))]),
        (None, None, None) => tf("pcb.note.full", &[("name", &name)]),
    })
}

/// The settings of one PC of the file method (a btrfs-method PC's schedule is in its
/// folder's Settings, Backup › PCs: btrfs snapshots); the method is kept.
fn device_settings(p: PcDevice, saved: Callback<()>, close: Callback<()>) -> AnyView {
    let s = p.settings.clone();
    let method = s.method;
    let description = RwSignal::new(s.description.clone());
    let schedule = crate::schedule::interval::IntervalEditor::new(&s.plan, p.last_ok_ms, p.interval_from_ms, &p.agent_version);
    let freeze = RwSignal::new(if s.plan.freeze == FreezeMode::Freeze { "freeze" } else { "hot" }.to_string());
    let freeze_max = RwSignal::new(s.plan.freeze_max_secs.to_string());
    let excludes = RwSignal::new(s.plan.excludes.join("\n"));
    let r = s.retention;
    let (last, daily, weekly, monthly, yearly) = (RwSignal::new(r.last.to_string()), RwSignal::new(r.daily.to_string()), RwSignal::new(r.weekly.to_string()), RwSignal::new(r.monthly.to_string()), RwSignal::new(r.yearly.to_string()));
    let min_age = RwSignal::new(s.min_age_days.to_string());
    let alert = RwSignal::new(s.alert_hours.to_string());
    let critical = RwSignal::new(s.critical_hours.to_string());
    let wake = crate::pages::wake::pc::WakeSettings::new(&s.plan, &p.device);
    let conditions = super::pc_conditions::ConditionsEditor::new(&s.plan, &p.gateways, &p.agent_version);
    let busy = RwSignal::new(false);
    let error = RwSignal::new(None::<String>);
    let dev = StoredValue::new(p.device.clone());
    let save = move |_| {
        let n = |s: RwSignal<String>| s.get_untracked().trim().parse::<u32>().unwrap_or(0);
        if let Some(k) = schedule.problem().or_else(|| conditions.problem()) {
            error.set(Some(t(k).to_string()));
            return;
        }
        // a cleared field is not "off" (0 says that): asked again instead of saved as 0
        let (Some(alert_h), Some(critical_h)) = (super::pcs::alert_hours_of(&alert.get_untracked()), super::pcs::alert_hours_of(&critical.get_untracked())) else {
            error.set(Some(t("pca.f.alert_invalid").to_string()));
            return;
        };
        let mut plan = PcPlan {
            excludes: excludes.get_untracked().lines().map(|l| l.trim().to_string()).filter(|l| !l.is_empty()).collect(),
            freeze: if freeze.get_untracked() == "freeze" { FreezeMode::Freeze } else { FreezeMode::Hot },
            freeze_max_secs: n(freeze_max),
            ..PcPlan::default()
        };
        schedule.apply(&mut plan);
        conditions.apply(&mut plan);
        wake.apply(&mut plan);
        let body = PcDeviceSettings {
            description: description.get_untracked().trim().to_string(),
            plan,
            // hourly has no field here: kept as it is set
            retention: Retention { last: n(last), hourly: r.hourly, daily: n(daily), weekly: n(weekly), monthly: n(monthly), yearly: n(yearly), ..r },
            min_age_days: n(min_age),
            alert_hours: alert_h,
            critical_hours: critical_h,
            method,
        };
        busy.set(true);
        error.set(None);
        spawn_local(async move {
            let r = api::put::<_, PcDevice>(&dev_url(&dev.get_value()), &body).await;
            let _ = busy.try_set(false);
            match r {
                Ok(_) => {
                    toast(Tone::Ok, t("bk.saved").to_string());
                    saved.try_run(());
                    close.try_run(());
                }
                Err(e) => error.set(Some(e.text())),
            }
        });
    };
    const FREEZE: &[(&str, &str)] = &[("hot", "pca.f.hot"), ("freeze", "pca.f.freeze")];
    let files_only = {
        view! {
            <h3 class="mini-title">{tr("pca.f.consistency")}</h3>
            {segmented("pca.f.read", FREEZE, freeze.into(), Callback::new(move |v| freeze.set(v)))}
            <p class="field-help">{move || if freeze.get() == "freeze" { t("pca.f.freeze_help") } else { t("pca.f.hot_help") }}</p>
            <Show when=move || freeze.get() == "freeze">
                {number_field("pca.f.freeze_max", Some("pca.f.freeze_max_help"), freeze_max.into(), Callback::new(move |v| freeze_max.set(v)), 5, 3600)}
            </Show>
            {area_field("pca.f.excludes", excludes.into(), Callback::new(move |v| excludes.set(v)), Some("pca.f.excludes_help"), "/home/*/Downloads\n*.iso")}
            <h3 class="mini-title">{tr("pca.f.retention")}</h3>
            <div class="form-row">
                {number_field("pca.f.last", None, last.into(), Callback::new(move |v| last.set(v)), 0, 1000)}
                {number_field("pca.f.daily", None, daily.into(), Callback::new(move |v| daily.set(v)), 0, 1000)}
                {number_field("pca.f.weekly", None, weekly.into(), Callback::new(move |v| weekly.set(v)), 0, 1000)}
            </div>
            <div class="form-row">
                {number_field("pca.f.monthly", None, monthly.into(), Callback::new(move |v| monthly.set(v)), 0, 1000)}
                {number_field("pca.f.yearly", None, yearly.into(), Callback::new(move |v| yearly.set(v)), 0, 100)}
                {number_field("pca.f.min_age", Some("pca.f.min_age_help"), min_age.into(), Callback::new(move |v| min_age.set(v)), 0, 3650)}
            </div>
            <h3 class="mini-title">{tr("pca.f.alerts")}</h3>
            <div class="form-row">
                {number_field("pca.f.alert", Some("pca.f.alert_help"), alert.into(), Callback::new(move |v| alert.set(v)), 0, 8760)}
                {number_field("pca.f.critical", Some("pca.f.critical_help"), critical.into(), Callback::new(move |v| critical.set(v)), 0, 8760)}
            </div>
        }
    };
    let body = view! {
        {text_field("bk.f.description", description.into(), Callback::new(move |v| description.set(v)), Signal::stored(None), In { maxlength: 120, ..In::default() })}
        <h3 class="mini-title">{tr("pca.f.schedule")}</h3>
        {schedule.view()}
        {conditions.view()}
        {wake.view()}
        {files_only}
        {form_error(error)}
    }
    .into_any();
    let foot = save_bar_with(SaveBar::new(busy, "save", close, Callback::new(save)));
    ui::dialog(DlgKind::Normal, Signal::stored(tf("bk.settings_title", &[("device", &p.device)])), close, body, Some(foot))
}

// ------------------------------------------------------------------ browse a version

/// Longest download address of a zip selection (proxies and browsers start refusing near 8 KiB).
const MAX_ZIP_LINK: usize = 7000;

fn browse_drawer(device: String, version: String, close: Callback<()>) -> AnyView {
    let base = StoredValue::new((dev_url(&device), version.clone()));
    let path = RwSignal::new("/".to_string());
    let listing = Remote::<Vec<NodeEntry>>::new(format!("{}/browse?version={}&path=/", base.with_value(|b| b.0.clone()), api::encode(&version)));
    let selected = RwSignal::new(Vec::<String>::new());
    let go = move |p: String| {
        selected.set(Vec::new());
        path.set(p.clone());
        let (u, v) = base.get_value();
        // the same listing, pointed at the new folder (an effect made in a click handler has
        // no owner and never ran: the browser stayed on its skeleton)
        listing.err.set(None);
        listing.load(format!("{u}/browse?version={}&path={}", api::encode(&v), api::encode(&p)));
    };
    let up = move |_| {
        let p = path.get_untracked();
        let parent = p.trim_end_matches('/').rsplit_once('/').map(|(a, _)| if a.is_empty() { "/".to_string() } else { a.to_string() }).unwrap_or_else(|| "/".into());
        listing.data.set(None);
        go(parent);
    };
    let link = move |what: &str, paths: &[String]| {
        let (u, v) = base.get_value();
        let mut q = format!("{u}/{what}?version={}", api::encode(&v));
        for p in paths {
            q.push_str(&format!("&path={}", api::encode(p)));
        }
        q
    };
    let entries = move || {
        let list = listing.data.get().unwrap_or_default();
        if list.is_empty() {
            return view! { <p class="muted table-none">{tr("snap.empty_dir")}</p> }.into_any();
        }
        let rows = list
            .into_iter()
            .map(|e| {
                let p = e.path.clone();
                let p2 = p.clone();
                let p3 = p.clone();
                let is_dir = e.dir;
                let checked = move || selected.with(|s| s.contains(&p3));
                let toggle = move |_| selected.update(|s| if let Some(i) = s.iter().position(|x| *x == p2) { s.remove(i); } else { s.push(p2.clone()); });
                let name = e.name.clone();
                let dl = (!is_dir).then(|| link("download", std::slice::from_ref(&p)));
                let label = ui::verb_name("pca.download", &e.name);
                ui::row(vec![
                    ui::cell("snap.col.name", "", view! {
                        <span class="entry-name">
                            <input type="checkbox" aria-label=e.name.clone() prop:checked=checked on:change=toggle />
                            <Icon icon=if is_dir { icons::FOLDER } else { icons::FILE } size=16 />
                            {if is_dir {
                                let p4 = p.clone();
                                view! { <button class="link-strong" on:click=move |_| { listing.data.set(None); go(p4.clone()); }>{name}</button> }.into_any()
                            } else {
                                view! { <span>{name}</span> }.into_any()
                            }}
                        </span>
                    }.into_any()),
                    ui::cell("snap.col.size", "num tnum", view! { {(!is_dir).then(|| i18n::bytes(e.size))} }.into_any()),
                    ui::cell("snap.col.modified", "tnum", view! { {e.mtime_ms.map(i18n::datetime)} }.into_any()),
                    ui::actions(view! { {dl.map(|href| view! { <a class="icon-btn sm" href=href title=tr("pca.download") aria-label=label download=""><Icon icon=icons::DOWNLOAD size=16 /></a> })} }.into_any()),
                ])
            })
            .collect::<Vec<_>>();
        ui::table("pca-browse", &["snap.col.name", "#snap.col.size", "snap.col.modified", ""], rows)
    };
    let zip_href = move || {
        let sel = selected.get();
        let paths = if sel.is_empty() { vec![path.get()] } else { sel };
        link("zip", &paths)
    };
    // the selection travels in the address: past this, servers and browsers refuse it
    let zip_too_long = move || zip_href().len() > MAX_ZIP_LINK;
    let body = view! {
        <div class="toolbar browse-bar">
            <button class="icon-btn sm" title=tr("snap.up") aria-label=tr("snap.up") disabled=move || path.with(|p| p == "/") on:click=up><Icon icon=icons::ARROW_UP size=16 /></button>
            <span class="mono small bk-where">{move || path.get()}</span>
            {move || {
                let label = if selected.with(Vec::is_empty) { t("pca.zip_folder").to_string() } else { tf("pca.zip_selected", &[("n", &selected.with(|s| s.len()).to_string())]) };
                if zip_too_long() {
                    view! { <button class="btn ghost sm" disabled=true><Icon icon=icons::DOWNLOAD size=14 />{label}</button> }.into_any()
                } else {
                    view! { <a class="btn ghost sm" href=zip_href download=""><Icon icon=icons::DOWNLOAD size=14 />{label}</a> }.into_any()
                }
            }}
        </div>
        <Show when=zip_too_long>{ui::note(Tone::Warn, icons::TRIANGLE_ALERT, ui::text(t("pca.zip_too_long").to_string()))}</Show>
        <p class="small muted">{tr("pca.browse_note")}</p>
        {move || listing.view(6, entries)}
    }
    .into_any();
    let foot = ui::close_foot(close);
    let title = Signal::stored(tf("pca.browse_title", &[("device", &device), ("id", &version[..version.len().min(8)])]));
    view! { {ui::drawer_wide(title, close, body, foot)} }.into_any()
}

#[cfg(test)]
mod tests {
    use super::changed_by_folder;

    #[test]
    fn files_changed_while_read_group_by_folder() {
        let p = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let g = changed_by_folder(&p(&["/var/log/b.log", "/etc/x", "/var/log/a.log", "/top", "rel"]));
        assert_eq!(
            g,
            vec![
                (String::new(), p(&["rel"])),
                ("/".to_string(), p(&["top"])),
                ("/etc".to_string(), p(&["x"])),
                ("/var/log".to_string(), p(&["b.log", "a.log"])),
            ]
        );
    }
}
