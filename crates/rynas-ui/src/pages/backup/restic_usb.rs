//! Issue #114: a USB drive as the source of a backup job (`docs/backup/plan.md` "USB drive as
//! a source (issue #114)"): the drive chosen among the plugged ones (label, size,
//! filesystem, UUID) and a folder on it, the options of the binding (only this drive by its
//! serial number, read-only during the run, removed safely after a success, beeps), the
//! "when plugged in" trigger shown in the schedule area, and the drive's state on the job
//! list (plugged now, the last plug-in's outcome).

use leptos::prelude::*;
use leptos::task::spawn_local;
use rynas_api_types::backup::{BackupJobView, DriveFolders, DriveOutcome, EjectPolicy, RemovableBinding, RemovableCandidate, RemovableSources};

use crate::api;
use crate::tasks;
use crate::form::{In, switch, text_field};
use crate::i18n::{self, t, tf, tr};
use crate::icons::{self, Icon};
use crate::ui::{self, Remote, Tone};

/// The volumes of the plugged drives.
pub const REMOVABLE: &str = "/api/v1/backup/restic/removable";

/// A binding for the volume `c`, keeping the options already chosen in `old`.
fn bind(c: &RemovableCandidate, old: Option<&RemovableBinding>) -> RemovableBinding {
    let base = old.cloned().unwrap_or(RemovableBinding {
        run_on_plug: true,
        read_only: true,
        signals: true,
        ..Default::default()
    });
    let same = old.is_some_and(|o| c.fs_uuid.as_deref() == Some(o.fs_uuid.as_str()));
    RemovableBinding {
        fs_uuid: c.fs_uuid.clone().unwrap_or_default(),
        // a new drive is bound by its serial number too (a clone is refused); off by hand
        drive_serial: if same { base.drive_serial.clone() } else { c.serial.clone() },
        label: c.label.clone(),
        drive_title: c.drive_title.clone(),
        fs_type: c.fs_type.clone(),
        size_bytes: c.size_bytes,
        folder: if same { base.folder.clone() } else { String::new() },
        ..base
    }
}

/// The line under a drive's name: model, size, filesystem.
fn facts(title: &str, size: u64, fs: &str) -> String {
    [title.to_string(), if size > 0 { i18n::bytes(size) } else { String::new() }, fs.to_string()]
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" · ")
}

/// The editor's "What" for a USB drive.
pub fn usb_section(b: RwSignal<Option<RemovableBinding>>) -> AnyView {
    let list = Remote::<RemovableSources>::new(REMOVABLE);
    let chosen_uuid = move || b.with(|x| x.as_ref().map(|x| x.fs_uuid.clone()));
    // the plugged volume of the binding (its serial number, where to browse)
    let plugged = Memo::new(move |_| {
        let uuid = chosen_uuid()?;
        list.data.with(|d| {
            d.as_ref()?.volumes.iter().find(|c| c.fs_uuid.as_deref().is_some_and(|u| u.eq_ignore_ascii_case(&uuid))).cloned()
        })
    });
    let drives = move || {
        if let Some(v) = list.gate(2) {
            return v;
        }
        let vols = list.data.with(|d| d.as_ref().map(|d| d.volumes.clone()).unwrap_or_default());
        if vols.is_empty() {
            return ui::note(Tone::Info, icons::USB, ui::text(t("bk.usb.none").to_string()));
        }
        view! {
            <div class="pick-list" role="radiogroup" aria-label=tr("bk.usb.drive")>
                {vols.into_iter().map(|c| {
                    // a locked volume: its filesystem (and UUID) shows once it is unlocked
                    let usable = c.fs_uuid.is_some() && !c.luks;
                    let uuid = c.fs_uuid.clone().unwrap_or_default();
                    let u2 = uuid.clone();
                    let checked = move || chosen_uuid().is_some_and(|x| usable && x.eq_ignore_ascii_case(&u2));
                    let name = if c.label.is_empty() { c.drive_title.clone() } else { c.label.clone() };
                    let sub = facts(&c.drive_title, c.size_bytes, &c.fs_type);
                    let bound = (!c.jobs.is_empty()).then(|| tf("bk.usb.bound_to", &[("jobs", &c.jobs.join(", "))]));
                    let c2 = c.clone();
                    view! {
                        <label class="pick">
                            <input type="radio" name="bk-usb-drive" disabled=!usable prop:checked=checked
                                on:change=move |_| b.update(|x| *x = Some(bind(&c2, x.as_ref()))) />
                            <span class="pick-main">
                                <span class="bk-wrap"><strong>{name}</strong></span>
                                <span class="muted small bk-wrap">{sub}</span>
                                {(!c.luks).then(|| view! {
                                    <span class="muted small mono bk-wrap">{if usable { tf("bk.usb.uuid", &[("uuid", &uuid)]) } else { t("bk.usb.no_uuid").to_string() }}</span>
                                })}
                                {c.luks.then(|| view! { <span class="muted small bk-wrap">{tr("bk.usb.locked")}</span> })}
                                {bound.map(|s| view! { <span class="muted small bk-wrap">{s}</span> })}
                            </span>
                        </label>
                    }
                }).collect_view()}
            </div>
        }
        .into_any()
    };
    // the bound drive while it is not plugged in (editing a job)
    let away = move || {
        let x = b.get()?;
        if plugged.get().is_some() {
            return None;
        }
        Some(view! {
            <div class="pick-main bk-usb-bound">
                <span class="bk-wrap"><strong>{x.display_name().to_string()}</strong></span>
                <span class="muted small bk-wrap">{facts(&x.drive_title, x.size_bytes, &x.fs_type)}</span>
                <span class="muted small mono bk-wrap">{tf("bk.usb.uuid", &[("uuid", &x.fs_uuid)])}</span>
                <span class="muted small">{tr("bk.usb.not_plugged")}</span>
            </div>
        })
    };
    let folder = Signal::derive(move || b.with(|x| x.as_ref().map(|x| x.folder.clone()).unwrap_or_default()));
    let set_folder = Callback::new(move |v: String| b.update(|x| if let Some(x) = x { x.folder = v }));
    let flag = move |get: fn(&RemovableBinding) -> bool| Signal::derive(move || b.with(|x| x.as_ref().is_some_and(get)));
    let set = move |put: fn(&mut RemovableBinding, bool)| Callback::new(move |v: bool| b.update(|x| if let Some(x) = x { put(x, v) }));
    let serial_known = move || plugged.with(|p| p.as_ref().is_some_and(|p| !p.serial.is_empty())) || b.with(|x| x.as_ref().is_some_and(|x| !x.drive_serial.is_empty()));
    let set_serial = Callback::new(move |on: bool| {
        let serial = plugged.with_untracked(|p| p.as_ref().map(|p| p.serial.clone()));
        b.update(|x| {
            if let Some(x) = x {
                if !on {
                    x.drive_serial.clear();
                } else if let Some(s) = serial {
                    x.drive_serial = s;
                }
            }
        })
    });
    let signals_available = move || list.data.with(|d| d.as_ref().is_none_or(|d| d.signals_available));
    view! {
        <div class="field">
            <span class="field-label">{tr("bk.usb.drive")}</span>
            <span class="field-help">{tr("bk.usb.drive_help")}</span>
            {away}
            {drives}
            <div class="btn-row">
                <button type="button" class="btn ghost sm" on:click=move |_| list.reload()>
                    <Icon icon=icons::REFRESH_CW size=14 />{tr("bk.usb.refresh")}
                </button>
            </div>
        </div>
        <Show when=move || b.with(Option::is_some)>
            {text_field(
                "bk.usb.folder",
                folder,
                set_folder,
                Signal::derive(|| None::<String>),
                In { mono: true, placeholder: "DCIM", help: Some("bk.usb.folder_help"), maxlength: 1024, ..In::default() },
            )}
            {move || plugged.get().filter(|p| p.mount_point.is_some()).map(|p| folder_picker(p.volume, folder, set_folder))}
            {move || switch_lockable_serial(serial_known(), flag(|x| !x.drive_serial.is_empty()), set_serial)}
            {switch("bk.usb.read_only", Some("bk.usb.read_only_help"), flag(|x| x.read_only), set(|x, v| x.read_only = v))}
            {switch("bk.usb.eject", Some("bk.usb.eject_help"), flag(|x| x.eject == EjectPolicy::OnSuccess), set(|x, v| x.eject = if v { EjectPolicy::OnSuccess } else { EjectPolicy::Never }))}
            {switch("bk.usb.signals", Some("bk.usb.signals_help"), flag(|x| x.signals), set(|x, v| x.signals = v))}
            {move || (!signals_available()).then(|| view! { <p class="field-help">{tr("bk.usb.signals_none")}</p> })}
        </Show>
    }
    .into_any()
}

/// "Only this drive": off and locked when the drive gives no serial number.
fn switch_lockable_serial(known: bool, value: Signal<bool>, set: Callback<bool>) -> AnyView {
    crate::form::switch_lockable("bk.usb.serial", Some("bk.usb.serial_help"), value, set, !known)
}

/// The folders on the plugged volume, one level at a time; a click chooses the folder.
fn folder_picker(volume: String, folder: Signal<String>, set: Callback<String>) -> AnyView {
    let at = RwSignal::new(folder.get_untracked());
    let list = RwSignal::new(None::<Result<DriveFolders, String>>);
    let vol = StoredValue::new(volume);
    Effect::new(move |_| {
        let p = at.get();
        list.set(None);
        let url = format!("{REMOVABLE}/{}/folders?path={}", api::encode(&vol.get_value()), api::encode(&p));
        spawn_local(async move {
            let r = api::get::<DriveFolders>(&url).await.map_err(|e| e.text());
            if at.try_with_untracked(|c| *c == p) == Some(true) {
                list.set(Some(r));
            }
        });
    });
    let up = move |_| {
        let p = at.get_untracked();
        let parent = p.rsplit_once('/').map(|(a, _)| a.to_string()).unwrap_or_default();
        set.run(parent.clone());
        at.set(parent);
    };
    let rows = move || match list.get() {
        None => view! { <crate::ui::Skeleton lines=2 /> }.into_any(),
        // a folder typed by hand that is not there: the root
        Some(Err(_)) if !at.with_untracked(String::is_empty) => {
            at.set(String::new());
            view! { <crate::ui::Skeleton lines=2 /> }.into_any()
        }
        Some(Err(e)) => ui::error_box_text(e, Callback::new(move |_| at.update(|_| {}))),
        Some(Ok(r)) if r.folders.is_empty() => ui::empty_line("bk.rf.none"),
        Some(Ok(r)) => view! {
            <ul class="bk-list bk-picker-list">
                {r.folders.into_iter().map(|f| {
                    let name = f.rsplit('/').next().unwrap_or(&f).to_string();
                    let f2 = f.clone();
                    view! {
                        <li>
                            <button type="button" class="bk-item" aria-label=ui::verb_name("bk.rf.open", &name) on:click=move |_| { set.run(f2.clone()); at.set(f2.clone()); }>
                                <Icon icon=icons::FOLDER size=16 />
                                <span class="cell-main bk-wrap">{name.clone()}</span>
                                <Icon icon=icons::CHEVRON_RIGHT size=16 />
                            </button>
                        </li>
                    }
                }).collect_view()}
            </ul>
            {r.truncated.then(|| ui::note(Tone::Info, icons::INFO, ui::text(t("bk.rf.truncated").to_string())))}
        }
        .into_any(),
    };
    view! {
        <div class="bk-picker">
            <div class="toolbar browse-bar">
                <button type="button" class="icon-btn sm" title=tr("bk.up") aria-label=tr("bk.up") disabled=move || at.with(String::is_empty) on:click=up><Icon icon=icons::ARROW_UP size=16 /></button>
                <span class="mono small bk-where bk-wrap">{move || format!("/{}", at.get())}</span>
            </div>
            {rows}
        </div>
    }
    .into_any()
}

/// The schedule area of a USB job: it runs when the drive is plugged in.
pub fn when_plugged() -> AnyView {
    view! {
        {ui::note(Tone::Info, icons::USB, ui::text(t("bk.usb.when").to_string()))}
        <p class="field-help">{tr("bk.usb.when_help")}</p>
    }
    .into_any()
}

/// The key of an outcome's text.
pub fn outcome_key(o: DriveOutcome) -> &'static str {
    match o {
        DriveOutcome::Ejected => "bk.usb.o.ejected",
        DriveOutcome::Done => "bk.usb.o.done",
        DriveOutcome::NotEjected => "bk.usb.o.not_ejected",
        DriveOutcome::Failed => "bk.usb.o.failed",
        DriveOutcome::Interrupted => "bk.usb.o.interrupted",
        DriveOutcome::Ignored => "bk.usb.o.ignored",
        DriveOutcome::Skipped => "bk.usb.o.skipped",
    }
}

fn outcome_tone(o: DriveOutcome) -> Tone {
    match o {
        DriveOutcome::Ejected | DriveOutcome::Done => Tone::Ok,
        DriveOutcome::Ignored => Tone::Info,
        DriveOutcome::NotEjected | DriveOutcome::Interrupted | DriveOutcome::Skipped => Tone::Warn,
        DriveOutcome::Failed => Tone::Err,
    }
}

/// The schedule cell of a USB job on the list: "When plugged in", plugged now or not, the
/// last plug-in's outcome.
pub fn drive_cell(v: &BackupJobView) -> Option<AnyView> {
    let d = v.drive.clone()?;
    let trigger = if v.enabled { t("bk.usb.trigger").to_string() } else { t("bk.paused").to_string() };
    let plugged = if d.plugged {
        ui::status(Tone::Ok, t("bk.usb.plugged").to_string())
    } else {
        ui::status(Tone::Unknown, t("bk.usb.not_plugged_short").to_string())
    };
    let last = d.state.last_outcome.map(|o| {
        let when = d.state.last_outcome_ms.map(i18n::short_when).unwrap_or_default();
        let note = d.state.note.clone();
        view! {
            <span class="cell-sub bk-wrap" title=note>{ui::status(outcome_tone(o), t(outcome_key(o)).to_string())}" "<span class="tnum">{when}</span></span>
        }
    });
    Some(view! {
        <div class="cell-main">
            <span>{trigger}</span>
            <div class="chips">{plugged}</div>
            {last}
        </div>
    }
    .into_any())
}

/// The job list follows its drives: a drive plugged in or unplugged, and a run the system
/// started (a plug-in) that ended, read the list again (no polling).
pub fn follow_drives(jobs: Remote<Vec<BackupJobView>>) {
    let has_drive = move || jobs.data.with_untracked(|j| j.iter().flatten().any(|v| v.drive.is_some()));
    tasks::watch_task_by("backup.run", |t| t.user == "rynas").on_end(move |_| {
        if has_drive() {
            jobs.reload();
        }
    });
    let live = crate::live::use_live();
    Effect::new(move |prev: Option<Vec<(String, bool)>>| {
        let now: Vec<(String, bool)> = live.removable.with(|r| {
            r.iter()
                .flat_map(|r| r.drives.iter().map(|d| (d.name.clone(), d.volumes.iter().any(|v| v.mount_point.is_some()))))
                .collect()
        });
        if prev.is_some_and(|p| p != now) && has_drive() {
            jobs.reload();
        }
        now
    });
}
