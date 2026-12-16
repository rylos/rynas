//! Backup: one tab per kind of backup. [`restic`] is the backup of this NAS to another NAS,
//! a disk or the cloud (D-BACKUP); PCs have two methods, equal choices (D-PCBACKUP): [`pcs`]
//! receives the btrfs snapshots PCs push here, [`agent`] holds the file backups that
//! `rynas-agent` sends (restic repositories per backup group, bare-metal restore).
//!
//! A tab is built the first time it is shown and then kept (its drafts and folds stay): the
//! page opens with only the requests of the tab in view (the PCs tab reads every PC folder on
//! the volumes, which may wake sleeping disks), and a hidden tab does not poll.

mod agent;
mod app_restore;
mod cloud_signin;
mod config_restore;
mod pc_conditions;
pub mod pcs;
mod repositories;
pub mod restore_requests;
mod restic;
mod restic_apps;
mod restic_defaults;
/// The read-only SMB share of the backup versions (a section of the defaults drawer).
mod versions_share;
mod restic_keys;
mod restic_restore;
mod restic_retention;
mod restic_runs;
mod restic_space;
mod restic_usb;
mod restic_verify;
pub mod settings_file;

use leptos::prelude::*;

use crate::form::tabs;
use crate::i18n::tr;
use crate::icons::{self, Icon};
use crate::ui::{PageHeader, Remote};

const TABS: &[&str] = &["bk.tab.restic", "bk.tab.pcs", "bk.tab.agent"];

#[component]
pub fn BackupPage() -> impl IntoView {
    let tab = crate::ui::tab_signal(TABS.len(), 0);
    let edit = RwSignal::new(None::<Option<rynas_api_types::backup::BackupJobView>>);
    // the backup defaults drawer (alerts, retry), opened from the first tab's header
    let defaults = RwSignal::new(false);
    // B3: "Add existing repository", opened from the first tab's header
    let add_repo = RwSignal::new(false);
    // the settings file dialog (B2: export and import of the configuration)
    let settings_file = RwSignal::new(false);
    let add_pc = RwSignal::new(None::<bool>);
    let agent_header = RwSignal::new(None::<bool>);
    // `GET /pcbackup`: both PC tabs show the agents, one value for the two (each reads it again
    // when it is built)
    let overview = Remote::<rynas_api_types::pcagent::PcBackupOverview>::idle("/api/v1/pcbackup");
    // shown now, and shown once (stays true): memos, so the first visit of one tab does not
    // build another one again
    let active = move |i: usize| -> Signal<bool> { Memo::new(move |_| tab.get() == i).into() };
    let seen = move |i: usize| Memo::new(move |was: Option<&bool>| was.copied().unwrap_or(false) || tab.get() == i);
    let (active0, active1, active2) = (active(0), active(1), active(2));
    let (seen0, seen1, seen2) = (seen(0), seen(1), seen(2));
    view! {
        <div class="page">
            // each tab's actions live in the page header (one pattern for every tab)
            <PageHeader icon=icons::ARCHIVE_RESTORE title="bk.title" subtitle="bk.subtitle">
                {move || match tab.get() {
                    0 => restic::create_button(edit, defaults),
                    1 => pcs::header_buttons(add_pc),
                    _ => agent::header_buttons(agent_header),
                }}
                {crate::shell::is_admin().then(|| settings_file::button(settings_file))}
                {crate::shell::is_admin().then(|| view! { <a class="btn ghost" href="/storage/space"><Icon icon=icons::LAYERS size=16 /><span class="btn-label">{tr("sp.open")}</span></a> })}
            </PageHeader>
            // restores waiting for an approval, whichever tab is open
            {crate::shell::is_admin().then(|| restore_requests::restore_requests(None, "card widget w-12"))}
            <section class="card widget w-12">
                {tabs("bkp", TABS, tab, "bk.title")}
                <div role="tabpanel" id="bkp-p0" aria-labelledby="bkp-t0" hidden=move || !active0.get()>{move || seen0.get().then(|| restic::panel(edit, defaults, add_repo))}</div>
                <div role="tabpanel" id="bkp-p1" aria-labelledby="bkp-t1" hidden=move || !active1.get()>{move || seen1.get().then(|| pcs::panel(add_pc, overview, active1))}</div>
                <div role="tabpanel" id="bkp-p2" aria-labelledby="bkp-t2" hidden=move || !active2.get()>{move || seen2.get().then(|| agent::panel(agent_header, Callback::new(move |_| tab.set(1)), overview, active2))}</div>
            </section>
            {move || settings_file.get().then(|| settings_file::settings_file_dialog(Callback::new(move |_| settings_file.set(false))))}
        </div>
    }
}
