//! Drives: the list (health, power state, temperature, what uses each disk) and a detail drawer
//! with SMART, the recommended settings and the per-disk overrides (standby, APM, scheduler,
//! read-ahead): Save stages and applies them at once (guidelines A19b).
//!
//! A disk in standby is never read automatically: SMART (even with `-n standby`) resets the idle
//! timer of some drives, so the drawer shows the summary and waits for an explicit request.

use leptos::prelude::*;
use leptos::task::spawn_local;
use rynas_api_types::storage::{
    CheckStatus, CheckValue, DiskDetail, DiskKind, DiskSettings, DiskSettingsState, DiskSummary, DiskUse, HealthAckCode, HealthAckRequest, HealthAckResult, HealthReason, IoScheduler,
    SelfTestKind, SelfTestStatus, Severity, SmartInfo, StandbyBlockers, StandbyStats, FREQUENT_WAKE_UPS,
};

use super::{SubNav, asleep, disk_health, kind_key, loading, power, stale_notice, use_refresh};
use crate::api;
use crate::form::{form_error, spinner};
use crate::i18n::{self, t, tf, tr};
use crate::icons::{self, Icon};
use crate::ui::{self, Modal, ErrorBox, PageHeader, Skeleton, Status, Tone, kv_row, temp_tone};

#[component]
pub fn Disks() -> impl IntoView {
    let s = use_refresh();
    let selected = RwSignal::new(None::<String>);
    let rows = Memo::new(move |_| {
        let mut d = s.disks.get().unwrap_or_default();
        // bays, then M.2 slots, then the rest
        let key = |d: &DiskSummary| (d.bay.is_none(), d.bay, d.m2.is_none(), d.m2.map(|m| (m.number.is_none(), m.number)), d.name.clone());
        d.sort_by_key(key);
        d
    });
    view! {
        <div class="page">
            <PageHeader icon=icons::HARD_DRIVE title="sto.title" subtitle="sto.subtitle" />
            <SubNav />
            <Show when=move || s.disks.with(Option::is_some) fallback=move || loading(s, 6)>
                {stale_notice(s)}
                <section class="card widget w-12">
                    <h2 class="section-title"><Icon icon=icons::HARD_DRIVE size=16 />{tr("sto.disks")}</h2>
                    {move || {
                        let d = rows.get();
                        if d.is_empty() {
                            ui::empty_line("sto.no_disks")
                        } else {
                            disk_table(d, selected)
                        }
                    }}
                </section>
            </Show>
            {move || selected.get().map(|name| view! { <DiskDrawer name=name on_close=Callback::new(move |_| selected.set(None)) /> })}
        </div>
    }
}

/// One use of a disk in the interface's language, from the server's structured entry; device
/// names, labels and paths stay as they are. `None` for a kind this interface does not know
/// (the caller shows the server's English entry).
fn disk_use_text(u: &DiskUse) -> Option<String> {
    let fs_name = |fs: &str, label: &Option<String>| match label {
        Some(l) => tf("sto.usage.fs_label", &[("fs", fs), ("label", l)]),
        None => fs.to_string(),
    };
    Some(match u {
        DiskUse::BootFlash => t("sto.usage.boot_flash").into(),
        DiskUse::Swap => t("sto.usage.swap").into(),
        DiskUse::MdArray { array, level } => {
            let level = i18n::try_t(&format!("nev.md_level.{level}")).map_or_else(|| level.clone(), str::to_string);
            tf("sto.usage.md_array", &[("name", array), ("level", &level)])
        }
        DiskUse::MdMember { array: Some(name) } => tf("sto.usage.md_member", &[("name", name)]),
        DiskUse::MdMember { array: None } => t("sto.usage.md_unknown").into(),
        DiskUse::LuksLocked => t("sto.usage.luks_locked").into(),
        DiskUse::LuksUnlocked { name } => tf("sto.usage.luks_unlocked", &[("name", name)]),
        DiskUse::Lvm { name } => tf("sto.usage.lvm", &[("name", name)]),
        DiskUse::Filesystem { fs, label, path: Some(path) } => tf("sto.usage.filesystem", &[("fs", &fs_name(fs, label)), ("path", path)]),
        DiskUse::Filesystem { fs, label, path: None } => fs_name(fs, label),
        DiskUse::Mounted { path } => tf("sto.usage.mount", &[("path", path)]),
        DiskUse::Partitions { count } => i18n::tn("sto.usage.partitions", u64::from(*count), &[]),
        DiskUse::ForeignBtrfs { label, uuid, device } => {
            tf("sto.usage.foreign_btrfs", &[("fs", &fs_name("btrfs", label)), ("uuid", uuid), ("device", device)])
        }
        DiskUse::Other { text } => text.clone(),
        DiskUse::Unknown => return None,
    })
}

/// What uses a disk as one list in the interface's language: `uses` entry by entry, the
/// server's English entry (`english`, same positions) for a kind this interface does not know
/// or when there are no structured entries.
pub(super) fn uses_text(uses: &[DiskUse], english: &[String]) -> String {
    let items: Vec<String> = if uses.is_empty() {
        english.to_vec()
    } else {
        uses.iter()
            .enumerate()
            .filter_map(|(i, u)| disk_use_text(u).or_else(|| english.get(i).cloned()))
            .filter(|s| !s.is_empty())
            .collect()
    };
    rynas_api_types::notify::join_list(&items, &i18n::try_t)
}

/// What uses a disk, or "not in use".
pub(super) fn used_by_text(d: &DiskSummary) -> String {
    if d.usage.is_empty() && d.used_by.is_empty() {
        t("sto.unused").to_string()
    } else {
        uses_text(&d.usage, &d.used_by)
    }
}

fn disk_table(disks: Vec<DiskSummary>, selected: RwSignal<Option<String>>) -> AnyView {
    view! {
        {ui::table("", &["sto.drive", "#sto.bay", "#sto.size", "sto.type", "#sto.temp_short", "col.status", "sto.health", "sto.used_by"], disks.into_iter().map(|d| {
                        let (ptone, pkey) = power(d.power_state);
                        let (htone, hkey) = disk_health(&d);
                        let no_smart = d.smart_unsupported.then(|| t("sto.h.no_smart_hint"));
                        let name = d.name.clone();
                        let used = used_by_text(&d);
                        let used_title = used.clone();
                        ui::row(vec![
                            ui::cell("sto.drive", "drive-cell", view! {
                                <button class="cell-btn" type="button" on:click=move |_| selected.set(Some(name.clone()))>
                                    <span class="mono strong">{d.name.clone()}</span>
                                    <span class="muted small">{d.model.clone()}</span>
                                </button>
                            }
                            .into_any()),
                            ui::cell("sto.bay", "num", view! { {super::slot_text(&d).unwrap_or_else(|| ui::DASH.into())} }.into_any()),
                            ui::cell("sto.size", "num", view! { {i18n::bytes_si(d.size)} }.into_any()),
                            ui::cell("sto.type", "", view! {
                                {t(kind_key(d.kind))}
                                {(!d.transport.is_empty() && !d.transport.eq_ignore_ascii_case(t(kind_key(d.kind)))).then(|| format!(" · {}", d.transport.to_uppercase()))}
                                {d.smr.then(|| view! { <span class="chip warn" title=t("sto.smr_hint")>"SMR"</span> })}
                            }
                            .into_any()),
                            ui::cell("sto.temp_short", "num", match d.temperature_c {
                                Some(c) => view! { <span class=format!("tone-text {}", temp_tone(&d.name, c).class())>{i18n::celsius(c)}</span> }.into_any(),
                                // no reading yet: the dash of every other empty cell, not a blank
                                None => view! { {ui::DASH} }.into_any(),
                            }),
                            ui::cell("col.status", "", view! { <Status tone=ptone text=t(pkey).to_string() /> }.into_any()),
                            ui::cell("sto.health", "", view! { <span title=no_smart><Status tone=htone text=t(hkey).to_string() /></span> }.into_any()),
                            ui::cell("sto.used_by", "muted small used-cell", view! { <span title=used_title>{used}</span> }.into_any()),
                        ])
                    }).collect::<Vec<_>>())}
    }
    .into_any()
}

// ------------------------------------------------------------------ drawer

#[derive(Clone, Copy, PartialEq)]
enum Tab {
    Overview,
    Smart,
    Settings,
}

#[component]
pub fn DiskDrawer(name: String, on_close: Callback<()>) -> impl IntoView {
    let s = super::sto();
    let n = StoredValue::new(name.clone());
    let summary = Memo::new(move |_| n.with_value(|n| s.disk(n)));
    let tab = RwSignal::new(Tab::Overview);
    let detail = RwSignal::new(None::<Result<DiskDetail, String>>);
    let reading = RwSignal::new(false);
    let read = move || {
        if reading.get_untracked() {
            return;
        }
        reading.set(true);
        spawn_local(async move {
            let r = api::get::<DiskDetail>(&format!("/api/v1/storage/disks/{}", api::encode(&n.get_value()))).await;
            let _ = reading.try_set(false);
            let _ = detail.try_set(Some(r.map_err(|e| e.code().to_string())));
        });
    };
    // never wake a sleeping disk: read SMART on open only when it is spinning
    if summary.get_untracked().is_some_and(|d| !asleep(d.power_state)) {
        read();
    }
    // a disk that wakes up while the drawer is open (or first shows up awake) is read then:
    // the SMART tab and the partitions would otherwise wait for a read nothing starts
    let awake = Memo::new(move |_| summary.with(|d| d.as_ref().is_some_and(|d| !asleep(d.power_state))));
    Effect::new(move |_| {
        if awake.get() && detail.with_untracked(Option::is_none) {
            read();
        }
    });
    // the Settings tab needs the disk's family only: a refresh of the summary (temperature,
    // power state) must not build its form again and drop what the admin typed
    let kind = Memo::new(move |_| summary.with(|d| d.as_ref().map(|d| d.kind)));
    // settings applied: rynasd has read APM and write cache again, show the new values
    // (same rule as on open: a sleeping disk keeps its last reading)
    let on_applied = Callback::new(move |_| {
        s.refresh(false);
        if summary.get_untracked().is_some_and(|d| !asleep(d.power_state)) {
            read();
        }
    });
    let title = Signal::derive(move || {
        summary.with(|d| d.as_ref().map(|d| format!("{} · {}", d.name, d.model))).unwrap_or_else(|| n.get_value())
    });
    // the shared tab strip (arrow keys, ids for the panel)
    const TABS: &[&str] = &["sto.tab.overview", "sto.smart", "sto.settings"];
    let sel = RwSignal::new(0usize);
    Effect::new(move |_| tab.set([Tab::Overview, Tab::Smart, Tab::Settings][sel.get().min(2)]));
    view! {
        <Modal title=title on_close=on_close drawer=true foot=move || ui::close_foot(on_close)>
            {crate::form::tabs("disk", TABS, sel, "sto.drive")}
            <div role="tabpanel" id=move || format!("disk-p{}", sel.get()) aria-labelledby=move || format!("disk-t{}", sel.get())>
                {move || match tab.get() {
                    Tab::Settings => match kind.get() {
                        None => ui::empty_line("err.not_found"),
                        Some(k) => view! { <SettingsTab name=n.get_value() kind=k detail=detail on_applied=on_applied /> }.into_any(),
                    },
                    other => match summary.get() {
                        None => ui::empty_line("err.not_found"),
                        Some(d) if other == Tab::Overview => overview_tab(d, detail, reading, read).into_any(),
                        Some(d) => smart_tab(d, detail, reading, read).into_any(),
                    },
                }}
            </div>
        </Modal>
    }
}

/// Banner of a disk in standby with the explicit "read now".
fn standby_note(reading: RwSignal<bool>, read: impl Fn() + Copy + Send + Sync + 'static) -> AnyView {
    view! {
        {ui::note_class(Tone::Info, icons::MOON_STAR, "standby-note", view! { <span class="grow">{tr("sto.standby_note")}</span>
            <button class="btn ghost sm" type="button" disabled=move || reading.get() on:click=move |_| read()>
                {spinner(reading)}{tr("sto.read_now")}
            </button> }.into_any())}
    }
    .into_any()
}

/// `template` with `{n}`, `{limit}`, `{name}`, `{detail}` filled; `None` when a placeholder has
/// no value (the caller then shows the server's English text).
fn fill_template(template: &str, vals: &[(&str, Option<String>)]) -> Option<String> {
    let mut s = template.to_string();
    for (k, v) in vals {
        let ph = format!("{{{k}}}");
        if s.contains(&ph) {
            s = s.replace(&ph, v.as_deref()?);
        }
    }
    (!s.contains('{')).then_some(s)
}

/// Translated SMART health reason (`sto.reason.<code>` with its arguments), the English
/// message for a code or argument this UI does not know.
pub(super) fn reason_text(r: &HealthReason) -> (String, bool) {
    let pct = |v: f64| i18n::pct(v);
    let n = r.args.n.map(|v| match r.code.as_str() {
        "temperature" => i18n::celsius(v as f32),
        "nvme_spare_low" | "wear" => pct(v),
        "old_disk" => i18n::num(v, 1),
        _ => i18n::num(v, 0),
    });
    let vals = [("n", n), ("limit", r.args.limit.map(pct)), ("name", r.args.name.clone()), ("detail", r.args.detail.clone())];
    match i18n::try_t(&format!("sto.reason.{}", r.code)).and_then(|tpl| fill_template(tpl, &vals)) {
        Some(s) => (s, true),
        None => (r.message.clone(), false),
    }
}

/// The reasons behind a Warning or Failing verdict, for a disk card: the short line (the worst
/// reason, then "+N more") and the full list for its tooltip. Reasons marked as seen and
/// informational ones are left out, as in the verdict; `None` when nothing is left.
pub(super) fn reason_summary(reasons: &[HealthReason]) -> Option<(String, String)> {
    let mut open: Vec<&HealthReason> =
        reasons.iter().filter(|r| r.acknowledged.is_none() && r.severity >= Severity::Warning).collect();
    // worst first; the server's order within a severity
    open.sort_by_key(|r| std::cmp::Reverse(r.severity));
    let texts: Vec<String> = open.iter().map(|r| reason_text(r).0).collect();
    let first = texts.first()?.trim_end_matches('.').to_string();
    let short = match texts.len() - 1 {
        0 => first,
        more => format!("{first} {}", i18n::tn("sto.h.more", more as u64, &[])),
    };
    Some((short, texts.join("\n")))
}

/// Translated value of a disk check (`sto.cv.<code>`); `None` for a code this UI does not know.
fn check_value(v: &CheckValue) -> Option<String> {
    let n = v.n.map(|n| match v.code.as_str() {
        "temp" | "temp_below" => i18n::celsius(n as f32),
        "parking_rate" => i18n::num(n, 1),
        _ => i18n::num(n, 0),
    });
    fill_template(i18n::try_t(&format!("sto.cv.{}", v.code))?, &[("n", n)])
}

/// A check value: translated when it has a code, the literal (or English) text otherwise.
fn value_view(v: Option<CheckValue>, text: Option<String>) -> AnyView {
    match v.as_ref().and_then(check_value) {
        // translated words read as text; only literal values are monospace
        Some(s) => view! { <span>{s}</span> }.into_any(),
        // literal values (scheduler names, KiB) read the same in every language; an unknown
        // code falls back to the server's English text
        None => {
            let lang = v.is_some().then_some("en");
            view! { <span class="mono" lang=lang>{text.unwrap_or_else(|| ui::DASH.into())}</span> }.into_any()
        }
    }
}

/// SMART reasons of a disk. Counters that never go back to zero can be marked as seen: they
/// stay listed, muted with the date, and no longer weigh in the verdict until they grow.
#[component]
fn HealthReasons(name: String, reasons: Vec<HealthReason>) -> impl IntoView {
    let s = super::sto();
    let url = StoredValue::new(format!("/api/v1/storage/disks/{}/health-ack", api::encode(&name)));
    let busy = RwSignal::new(false);
    let error = RwSignal::new(None::<String>);
    let can_ack = reasons.iter().any(|r| r.acknowledgeable && r.acknowledged.is_none());
    let any_seen = reasons.iter().any(|r| r.acknowledged.is_some());
    // the counts on screen: rynasd records the lower of these and a new reading, so errors
    // that arrived since this page was loaded keep warning
    let seen = StoredValue::new(HealthAckRequest {
        codes: reasons
            .iter()
            .filter(|r| r.acknowledgeable)
            .filter_map(|r| Some(HealthAckCode { code: r.code.clone(), n: r.args.n?.round() as u64 }))
            .collect(),
    });
    let call = move |undo: bool| {
        busy.set(true);
        error.set(None);
        spawn_local(async move {
            let r = if undo {
                api::delete_empty(&url.get_value()).await.map(|_| false)
            } else {
                api::post::<_, HealthAckResult>(&url.get_value(), Some(&seen.get_value())).await.map(|r| !r.grew.is_empty())
            };
            match r {
                Ok(grew) => {
                    let (tone, key) = match (undo, grew) {
                        (true, _) => (Tone::Ok, "sto.ack_undone"),
                        (false, false) => (Tone::Ok, "sto.ack_done"),
                        (false, true) => (Tone::Warn, "sto.ack_grew"),
                    };
                    crate::toast::toast(tone, t(key).to_string());
                    s.reload_disks();
                }
                Err(e) => {
                    let _ = error.try_set(Some(e.text()));
                }
            }
            let _ = busy.try_set(false);
        });
    };
    view! {
        <ul class="reasons">
            {reasons.iter().map(|r| {
                let seen = r.acknowledged.as_ref().map(|a| tf("sto.ack_seen", &[("d", &i18n::date(a.at_ms))]));
                let tone = match r.severity {
                    _ if seen.is_some() => Tone::Unknown,
                    Severity::Critical => Tone::Err,
                    Severity::Warning => Tone::Warn,
                    Severity::Info => Tone::Info,
                };
                let (text, translated) = reason_text(r);
                let is_seen = seen.is_some();
                view! {
                    <li class=tone.class() class:seen=is_seen>
                        <Icon icon=if is_seen { icons::CHECK } else { tone.icon() } size=14 />
                        <span>
                            <span lang=(!translated).then_some("en")>{text}</span>
                            {seen.map(|s| view! { " "<span class="reason-seen">{s}</span> })}
                        </span>
                    </li>
                }
            }).collect_view()}
        </ul>
        {(can_ack || any_seen).then(|| view! {
            <div class="reason-acks">
                {can_ack.then(|| view! {
                    <button class="btn ghost sm" type="button" disabled=move || busy.get() on:click=move |_| call(false)>
                        {spinner(busy)}<Icon icon=icons::CHECK size=14 />{tr("sto.ack")}
                    </button>
                })}
                {any_seen.then(|| view! {
                    <button class="btn ghost sm" type="button" disabled=move || busy.get() on:click=move |_| call(true)>
                        <Icon icon=icons::ROTATE_CCW size=14 />{tr("sto.ack_undo")}
                    </button>
                })}
                <span class="muted small">{tr("sto.ack_hint")}</span>
            </div>
            {form_error(error)}
        })}
    }
}

fn overview_tab(
    d: DiskSummary,
    detail: RwSignal<Option<Result<DiskDetail, String>>>,
    reading: RwSignal<bool>,
    read: impl Fn() + Copy + Send + Sync + 'static,
) -> impl IntoView {
    let (htone, hkey) = disk_health(&d);
    let (ptone, pkey) = power(d.power_state);
    let sleeping = asleep(d.power_state);
    let opt = |v: Option<String>| Signal::derive(move || v.clone().unwrap_or_else(|| ui::DASH.into()));
    let used = used_by_text(&d);
    view! {
        <div class="drawer-sec">
            {(sleeping && detail.with(Option::is_none)).then(|| standby_note(reading, read))}
            <div class="health-line">
                <Status tone=htone text=t(hkey).to_string() />
                <Status tone=ptone text=t(pkey).to_string() />
                {d.temperature_c.map(|c| view! {
                    <span class=format!("chip tone-text {}", temp_tone(&d.name, c).class())><Icon icon=icons::THERMOMETER size=12 />{i18n::celsius(c)}</span>
                })}
                {d.smr.then(|| view! { <span class="chip warn" title=t("sto.smr_hint")>"SMR"</span> })}
            </div>
            {(!d.health_reasons.is_empty()).then(|| view! { <HealthReasons name=d.name.clone() reasons=d.health_reasons.clone() /> })}
            {d.smr.then(|| view! { <p class="muted small">{tr("sto.smr_hint")}</p> })}
            <dl class="kvs">
                {kv_row("sto.model", Signal::derive({ let v = d.model.clone(); move || v.clone() }), "")}
                {kv_row("sto.serial", Signal::derive({ let v = d.serial.clone(); move || v.clone() }), "mono")}
                {kv_row("sto.wwn", opt(d.wwn.clone()), "mono")}
                {kv_row("sto.firmware", opt(d.firmware.clone()), "mono")}
                {kv_row("sto.size", Signal::derive({ let v = i18n::bytes_si(d.size); move || v.clone() }), "tnum")}
                {kv_row("sto.type", Signal::derive({ let v = format!("{} · {}", t(kind_key(d.kind)), d.transport.to_uppercase()); move || v.clone() }), "")}
                {kv_row("sto.rpm", opt(d.rotation_rpm.map(|r| crate::i18n::tf("fmt.rpm", &[("n", &r.to_string())]))), "tnum")}
                {kv_row("sto.bay", opt(super::slot_text(&d)), "tnum")}
                {kv_row("sto.poh", opt(d.power_on_hours.map(|h| i18n::duration(h * 3600))), "tnum")}
                {kv_row("sto.smart_age", opt(super::smart_age(&d).map(|a| tf("sto.ago", &[("t", &i18n::duration(a))]))), "")}
                {kv_row("sto.used_by", Signal::derive(move || used.clone()), "")}
                {move || detail.get().and_then(Result::ok).and_then(|d| d.standby).map(standby_stats)}
            </dl>
            {move || detail.get().and_then(Result::ok).filter(|d| !d.partitions.is_empty()).map(|dd| view! {
                <h3 class="mini-title">{tr("sto.partitions")}</h3>
                {ui::table("compact", &["sto.name", "#sto.size", "sto.fs", "sto.used_by"], dd.partitions.into_iter().map(|p| ui::row(vec![
                    ui::cell("sto.name", "mono", view! { {p.name} }.into_any()),
                    ui::cell("sto.size", "num", view! { {i18n::bytes_si(p.size)} }.into_any()),
                    ui::cell("sto.fs", "", view! { {p.fstype.unwrap_or_default()} }.into_any()),
                    ui::cell("sto.used_by", "mono small", view! { {p.holders.into_iter().chain(p.mountpoints).collect::<Vec<_>>().join(", ")} }.into_any()),
                ])).collect::<Vec<_>>())}
            })}
        </div>
    }
}

fn smart_tab(
    d: DiskSummary,
    detail: RwSignal<Option<Result<DiskDetail, String>>>,
    reading: RwSignal<bool>,
    read: impl Fn() + Copy + Send + Sync + 'static,
) -> impl IntoView {
    let sleeping = asleep(d.power_state);
    move || match detail.get() {
        None if reading.get() => view! { <Skeleton lines=8 /> }.into_any(),
        None if sleeping => standby_note(reading, read),
        None => view! { <Skeleton lines=8 /> }.into_any(),
        Some(Err(code)) => view! { <ErrorBox code=code on_retry=Callback::new(move |_| read()) /> }.into_any(),
        Some(Ok(dd)) => match dd.smart {
            None => ui::empty_line("sto.no_smart"),
            Some(sm) => smart_view(sm),
        },
    }
}

/// The text of a self-test kind; `None` for `other` (the log's own words are shown).
fn self_test_kind_key(kind: SelfTestKind) -> Option<&'static str> {
    Some(match kind {
        SelfTestKind::Short => "sch.smart.short",
        SelfTestKind::Extended => "sch.smart.long",
        SelfTestKind::ShortOffline => "sto.stlog.short_offline",
        SelfTestKind::ExtendedOffline => "sto.stlog.long_offline",
        SelfTestKind::ConveyanceOffline => "sto.stlog.conveyance",
        SelfTestKind::SelectiveOffline => "sto.stlog.selective",
        SelfTestKind::ShortCaptive => "sto.stlog.short_captive",
        SelfTestKind::ExtendedCaptive => "sto.stlog.long_captive",
        SelfTestKind::ConveyanceCaptive => "sto.stlog.conveyance_captive",
        SelfTestKind::SelectiveCaptive => "sto.stlog.selective_captive",
        SelfTestKind::Other => return None,
    })
}

/// The text of a self-test outcome; `None` for `other` (the log's own words are shown).
fn self_test_status_key(status: SelfTestStatus) -> Option<&'static str> {
    Some(match status {
        SelfTestStatus::Passed => "sto.stlog.passed",
        SelfTestStatus::AbortedByHost => "sto.stlog.aborted",
        SelfTestStatus::InterruptedByReset => "sto.stlog.interrupted",
        SelfTestStatus::ReadFailure => "sto.stlog.read_failure",
        SelfTestStatus::UnknownFailure => "sto.stlog.unknown_failure",
        SelfTestStatus::SegmentFailed => "sto.stlog.segment_failed",
        SelfTestStatus::AbortedNamespaceRemoved => "sto.stlog.aborted_namespace",
        SelfTestStatus::AbortedFormat => "sto.stlog.aborted_format",
        SelfTestStatus::AbortedSanitize => "sto.stlog.aborted_sanitize",
        SelfTestStatus::AbortedUnknown => "sto.stlog.aborted_unknown",
        SelfTestStatus::ElectricalFailure => "sto.stlog.electrical_failure",
        SelfTestStatus::ServoFailure => "sto.stlog.seek_failure",
        SelfTestStatus::HandlingDamage => "sto.stlog.handling_damage",
        SelfTestStatus::Fatal => "sto.stlog.fatal",
        SelfTestStatus::InProgress => "sto.selftest_running",
        SelfTestStatus::Other => return None,
    })
}

fn smart_view(sm: SmartInfo) -> AnyView {
    let opt = |v: Option<String>| Signal::derive(move || v.clone().unwrap_or_else(|| ui::DASH.into()));
    let verdict = match sm.passed {
        Some(true) => t("sto.smart_passed").to_string(),
        Some(false) => t("sto.smart_failed").to_string(),
        None => ui::DASH.into(),
    };
    let attrs = sm.attributes.clone();
    let nvme = sm.nvme.clone();
    let tests = sm.self_tests.clone();
    view! {
        <div class="drawer-sec">
            <dl class="kvs">
                {kv_row("sto.smart_verdict", Signal::derive(move || verdict.clone()), "")}
                {kv_row("sto.temp", opt(sm.temperature_c.map(i18n::celsius)), "tnum")}
                {kv_row("sto.poh", opt(sm.power_on_hours.map(|h| i18n::duration(h * 3600))), "tnum")}
                {kv_row("sto.power_cycles", opt(sm.power_cycles.map(|c| c.to_string())), "tnum")}
                {kv_row("sto.life", opt(sm.life_remaining_pct.map(|p| i18n::pct(p as f64))), "tnum")}
                {kv_row("sto.written", opt(sm.bytes_written.map(i18n::bytes_si)), "tnum")}
                {kv_row("sto.error_log", opt(sm.error_log_count.map(|c| c.to_string())), "tnum")}
                {kv_row("sto.selftest_running", opt(sm.self_test_running.map(|p| tf("sto.pct_left", &[("p", &p.to_string())]))), "")}
                {kv_row("sto.read_at", Signal::derive(move || i18n::datetime(sm.read_ms)), "")}
            </dl>
            {nvme.map(|nv| view! {
                <h3 class="mini-title">{tr("sto.nvme_health")}</h3>
                <dl class="kvs">
                    {kv_row("sto.nv_spare", Signal::derive(move || format!("{} (≥ {})", i18n::pct(nv.available_spare_pct as f64), i18n::pct(nv.available_spare_threshold_pct as f64))), "tnum")}
                    {kv_row("sto.nv_used", Signal::derive(move || i18n::pct(nv.percentage_used as f64)), "tnum")}
                    {kv_row("sto.written", Signal::derive(move || i18n::bytes_si((nv.tb_written * 1e12) as u64)), "tnum")}
                    {kv_row("sto.nv_media", Signal::derive(move || nv.media_errors.to_string()), "tnum")}
                    {kv_row("sto.nv_unsafe", Signal::derive(move || nv.unsafe_shutdowns.to_string()), "tnum")}
                    {kv_row("sto.nv_warn", Signal::derive(move || format!("{} / {}", nv.warning_temp_minutes, nv.critical_temp_minutes)), "tnum")}
                    {kv_row("sto.nv_crit", Signal::derive(move || format!("0x{:02x}", nv.critical_warning)), "mono")}
                </dl>
            })}
            {(!attrs.is_empty()).then(|| view! {
                <h3 class="mini-title">{tr("sto.attributes")}</h3>
                {ui::table("compact", &["#smart.col_id", "sto.name", "#sto.a_value", "#sto.a_worst", "#sto.a_thresh", "#sto.a_raw", "col.status"], attrs.into_iter().map(|a| {
                                let (tone, key) = if a.when_failed == "now" {
                                    (Tone::Err, "sto.a_failing")
                                } else if a.when_failed == "past" {
                                    (Tone::Warn, "sto.a_failed_past")
                                } else if a.watched && a.raw > 0 {
                                    (Tone::Warn, "sto.a_watch")
                                } else {
                                    (Tone::Ok, "sto.a_ok")
                                };
                                ui::row_class(
                                    vec![
                                        ui::cell("smart.col_id", "num", view! { {a.id} }.into_any()),
                                        ui::cell("sto.name", "", view! { {a.name} }.into_any()),
                                        ui::cell("sto.a_value", "num", view! { {a.value} }.into_any()),
                                        ui::cell("sto.a_worst", "num", view! { {a.worst} }.into_any()),
                                        ui::cell("sto.a_thresh", "num", view! { {a.thresh} }.into_any()),
                                        ui::cell("sto.a_raw", "num mono", view! { {a.raw_string} }.into_any()),
                                        ui::cell("col.status", "", view! { <Status tone=tone text=t(key).to_string() /> }.into_any()),
                                    ],
                                    if a.watched { "watched" } else { "" },
                                )
                            }).collect::<Vec<_>>())}
            })}
            {(!tests.is_empty()).then(|| view! {
                <h3 class="mini-title">{tr("sto.selftests")}</h3>
                {ui::table("compact", &["sto.type", "col.status", "#sto.at_hours"], tests.into_iter().map(|s| {
                                let tone = match s.passed { Some(true) => Tone::Ok, Some(false) => Tone::Err, None => Tone::Unknown };
                                let kind = self_test_kind_key(s.kind_code);
                                let status = self_test_status_key(s.status_code);
                                let kind_lang = kind.is_none().then_some("en");
                                let status_lang = status.is_none().then_some("en");
                                let kind_text = kind.map(t).map_or_else(|| s.kind.clone(), str::to_string);
                                let status_text = status.map(t).map_or_else(|| s.status.clone(), str::to_string);
                                ui::row(vec![
                                    ui::cell("sto.type", "", view! { <span title=s.kind lang=kind_lang>{kind_text}</span> }.into_any()),
                                    ui::cell("col.status", "", view! { <span title=s.status lang=status_lang><Status tone=tone text=status_text /></span> }.into_any()),
                                    ui::cell("sto.at_hours", "num", view! { {s.lifetime_hours.map(|h| h.to_string()).unwrap_or_default()} }.into_any()),
                                ])
                            }).collect::<Vec<_>>())}
            })}
        </div>
    }
    .into_any()
}

// ------------------------------------------------------------------ settings

const SCHEDULERS: [IoScheduler; 4] = [IoScheduler::MqDeadline, IoScheduler::Bfq, IoScheduler::Kyber, IoScheduler::None];
/// The recommendation first (docs/research/disk-tuning.md: 254 or off), then the levels that
/// let the drive park its heads and spin down by itself.
const APM: [(u8, &str); 5] =
    [(254, "sto.apm_254"), (255, "sto.apm_255"), (128, "sto.apm_128"), (127, "sto.apm_127"), (1, "sto.apm_1")];
/// Spin-down is opt-in and pays only after long idle periods: 30 min at least.
const STANDBY: [u32; 6] = [0, 1800, 3600, 7200, 10800, 18000];

/// Translated label of a recommended-settings check (`SettingCheck.key`); `None` for a key this
/// UI does not know yet (the server's English label is shown then).
fn check_label(key: &str) -> Option<&'static str> {
    Some(t(match key {
        "scheduler" => "sto.scheduler",
        "read_ahead_kb" => "sto.read_ahead",
        "apm" => "sto.apm",
        "temperature" => "sto.temp",
        "write_cache" => "sto.chk.write_cache",
        "trim" => "sto.chk.trim",
        "alpm" => "sto.chk.alpm",
        "apst" => "sto.chk.apst",
        "head_parking" => "sto.chk.head_parking",
        _ => return None,
    }))
}

/// The spin-down choices of a select; an older, shorter delay already set stays selectable.
pub(super) fn standby_options(cur: RwSignal<String>) -> AnyView {
    let custom = cur.get_untracked().parse::<u32>().ok().filter(|s| !STANDBY.contains(s));
    STANDBY
        .iter()
        .copied()
        .chain(custom)
        .map(|s| {
            view! {
                <option value=s.to_string() selected=cur.with_untracked(|v| *v == s.to_string())>{if s == 0 { t("sto.never").to_string() } else { i18n::duration(s as u64) }}</option>
            }
        })
        .collect_view()
        .into_any()
}

/// What keeps the disks of a volume awake (where a spin-down is set): apps writing all the
/// time get a warning with the one action that helps; apps reading media a neutral line.
pub(super) fn awake_notes(b: StandbyBlockers) -> AnyView {
    let action = match (&b.ssd_volume, b.logs_here) {
        (Some(v), _) => Some((format!("/docker?migrate={}", api::encode(v)), tf("sto.move_docker", &[("vol", &crate::places::name(v))]))),
        (None, true) => Some(("/docker".to_string(), t("sto.logs_journal").to_string())),
        _ => None,
    };
    view! {
        {b.writes().then(|| ui::note(Tone::Warn, icons::TRIANGLE_ALERT, view! {
            <span class="grow">
                {tr("sto.awake_writes")}
                {(!b.apps.is_empty()).then(|| view! { " "{tf("sto.awake_apps", &[("apps", &b.apps.join(", "))])} })}
            </span>
            {action.map(|(href, text)| view! { <a class="btn ghost sm" href=href>{text}</a> })}
        }.into_any()))}
        {(!b.media_apps.is_empty()).then(|| view! { <p class="muted small">{tf("sto.awake_media", &[("apps", &b.media_apps.join(", "))])}</p> })}
    }
    .into_any()
}

/// Spin-downs and wake-ups of the last 24 hours, with a hint when the disk wakes up often.
fn standby_stats(s: StandbyStats) -> AnyView {
    let mut line = tf("sto.wakes", &[("d", &s.spin_downs.to_string()), ("w", &s.wake_ups.to_string())]);
    if let Some(ms) = s.last_wake_ms {
        line.push_str(" · ");
        line.push_str(&tf("sto.last_wake", &[("t", &i18n::time_hm(ms as f64))]));
        if !s.last_wake_tasks.is_empty() {
            let kinds: Vec<String> = s.last_wake_tasks.iter().map(|k| i18n::try_t(&format!("task.{k}")).map_or_else(|| k.clone(), str::to_string)).collect();
            line.push_str(&format!(" ({})", kinds.join(", ")));
        }
    }
    let below = view! {
        <span class="tnum">{line}</span>
        {(s.wake_ups > FREQUENT_WAKE_UPS).then(|| view! { <br /><span class="muted small">{tr("sto.wakes_often")}</span> })}
    };
    ui::kv_act("sto.standby_24h", None, None, Some(below.into_any()))
}

fn sched_of(s: &str) -> Option<IoScheduler> {
    SCHEDULERS.into_iter().find(|x| x.as_str() == s)
}

fn opt_str<T: ToString>(v: Option<T>) -> String {
    v.map(|v| v.to_string()).unwrap_or_default()
}

#[component]
fn SettingsTab(
    name: String,
    kind: DiskKind,
    detail: RwSignal<Option<Result<DiskDetail, String>>>,
    /// The settings were applied: read the disk again.
    on_applied: Callback<()>,
) -> impl IntoView {
    let url = StoredValue::new(format!("/api/v1/storage/disks/{}/settings", api::encode(&name)));
    let state = RwSignal::new(None::<Result<DiskSettingsState, String>>);
    let sched = RwSignal::new(String::new());
    let ra = RwSignal::new(String::new());
    let apm = RwSignal::new(String::new());
    let standby = RwSignal::new(String::new());
    let busy = RwSignal::new(false);
    let error = RwSignal::new(None::<String>);
    let fill = move |st: &DiskSettingsState| {
        let o = st.pending.clone().or_else(|| st.applied.clone()).unwrap_or_default();
        sched.set(o.scheduler.map(|s| s.as_str().to_string()).unwrap_or_default());
        ra.set(opt_str(o.read_ahead_kb));
        apm.set(opt_str(o.apm));
        standby.set(opt_str(o.standby_s));
    };
    let load = move || {
        // also called after a save: the drawer may be closed by then
        let Some(u) = url.try_get_value() else { return };
        spawn_local(async move {
            let r = api::get::<DiskSettingsState>(&u).await;
            if let Ok(st) = &r {
                fill(st);
            }
            let _ = state.try_set(Some(r.map_err(|e| e.code().to_string())));
        });
    };
    load();
    let hdd = kind == DiskKind::Hdd;
    let submit = move |body: DiskSettings| {
        busy.set(true);
        error.set(None);
        spawn_local(async move {
            let r = api::put::<_, DiskSettingsState>(&url.get_value(), &body).await;
            match r {
                // Save applies at once, only this key (guidelines A19b); then the drawer
                // re-reads the disk, whose values rynasd has just read again
                Ok(_) => {
                    if crate::config::apply_now(&[crate::config::keys::DISKS], error).await {
                        crate::toast::saved_applied();
                        load();
                        on_applied.try_run(());
                    } else {
                        load();
                    }
                }
                Err(e) => error.set(Some(e.text())),
            }
            let _ = busy.try_set(false);
        });
    };
    let save = move |ev: leptos::ev::SubmitEvent| {
        ev.prevent_default();
        // Enter in a field while the request is out
        if busy.get_untracked() {
            return;
        }
        let ra_v = ra.get_untracked();
        let read_ahead_kb = if ra_v.trim().is_empty() {
            None
        } else {
            match ra_v.trim().parse::<u32>() {
                Ok(v) if v <= 65536 => Some(v),
                _ => {
                    error.set(Some(t("sto.ra_invalid").to_string()));
                    return;
                }
            }
        };
        submit(DiskSettings {
            scheduler: sched_of(&sched.get_untracked()),
            read_ahead_kb,
            apm: if hdd { apm.get_untracked().parse().ok() } else { None },
            standby_s: if hdd { standby.get_untracked().parse().ok() } else { None },
        });
    };
    view! {
        <div class="drawer-sec">
            {move || detail.get().and_then(Result::ok).filter(|d| !d.settings.is_empty()).map(|dd| view! {
                <h3 class="mini-title">{tr("sto.recommended")}</h3>
                <ul class="checks">
                    {dd.settings.into_iter().map(|c| {
                        let (tone, key) = match c.status {
                            CheckStatus::Ok => (Tone::Ok, "sto.chk_ok"),
                            CheckStatus::Differs => (Tone::Warn, "sto.chk_differs"),
                            CheckStatus::NotApplicable => (Tone::Unknown, "sto.chk_na"),
                            CheckStatus::Unknown => (Tone::Unknown, "health.unknown"),
                            CheckStatus::Critical => (Tone::Err, "sto.chk_crit"),
                        };
                        // the note by its code; the English text only for a code this UI does not know
                        let note = match c.note_code.as_deref().and_then(|k| i18n::try_t(&format!("sto.cn.{k}"))) {
                            Some(s) => Some((s.to_string(), None)),
                            None => (!c.note.is_empty()).then(|| (c.note.clone(), Some("en"))),
                        };
                        view! {
                            <li>
                                <div class="check-top">
                                    <strong>{check_label(&c.key).map(str::to_string).unwrap_or(c.label)}</strong>
                                    <span class="row-end"><Status tone=tone text=t(key).to_string() /></span>
                                </div>
                                <div class="muted small">
                                    {tr("sto.current")}": "{value_view(c.current_value, c.current)}
                                    " · "{tr("sto.recommended_v")}": "{value_view(c.recommended_value, Some(c.recommended))}
                                </div>
                                {note.map(|(text, lang)| view! { <div class="muted small" lang=lang>{text}</div> })}
                            </li>
                        }
                    }).collect_view()}
                </ul>
            })}
            <h3 class="mini-title">{tr("sto.overrides")}</h3>
            {move || match state.get() {
                None => view! { <Skeleton lines=4 /> }.into_any(),
                Some(Err(code)) => view! { <ErrorBox code=code on_retry=Callback::new(move |_| load()) /> }.into_any(),
                Some(Ok(st)) => {
                    let def = st.defaults.clone();
                    let def_sched = def.scheduler.map(|s| s.as_str().to_string()).unwrap_or_else(|| ui::DASH.into());
                    // no read-ahead default: the kernel's own value
                    let def_ra = def.read_ahead_kb.map(|v| v.to_string()).unwrap_or_else(|| t("sto.kernel_default").to_string());
                    view! {
                        <form class="form" on:submit=save>
                            {st.pending.is_some().then(|| view! {
                                {ui::note(Tone::Info, icons::HISTORY, view! { {tr("sto.pending_note")} }.into_any())}
                            })}
                            <p class="muted small">
                                {tf("sto.kernel_now", &[
                                    ("s", &st.current_scheduler.clone().unwrap_or_else(|| ui::DASH.into())),
                                    ("r", &opt_str(st.current_read_ahead_kb)),
                                ])}
                            </p>
                            <label class="field">
                                <span class="field-label">{tr("sto.scheduler")}</span>
                                <select class="input" prop:value=move || sched.get() on:change=move |ev| sched.set(event_target_value(&ev))>
                                    <option value="">{tf("sto.default_v", &[("v", &def_sched)])}</option>
                                    // `selected` too: the select's value is set before its options exist
                                    {SCHEDULERS.iter().map(|s| view! { <option value=s.as_str() selected=sched.with_untracked(|v| v == s.as_str())>{s.as_str()}</option> }).collect_view()}
                                </select>
                            </label>
                            <label class="field">
                                <span class="field-label">{tr("sto.read_ahead")}</span>
                                <input class="input" type="number" min="0" max="65536" step="128" inputmode="numeric"
                                    placeholder=tf("sto.default_v", &[("v", &def_ra)])
                                    prop:value=move || ra.get() on:input=move |ev| ra.set(event_target_value(&ev)) />
                            </label>
                            <label class="field">
                                <span class="field-label">{tr("sto.standby")}</span>
                                <select class="input" disabled=!hdd prop:value=move || standby.get() on:change=move |ev| standby.set(event_target_value(&ev))>
                                    <option value="">{tr("sto.not_set")}</option>
                                    {standby_options(standby)}
                                </select>
                                <span class="muted small">{if hdd { t("sto.standby_hint") } else { t("sto.hdd_only") }}</span>
                            </label>
                            {st.blockers.clone().map(|b| move || standby.with(|v| !v.is_empty() && v != "0").then(|| awake_notes(b.clone())))}
                            // a disk of the system's volume: the system writes there all the time
                            {st.system.then_some(move || standby.with(|v| !v.is_empty() && v != "0").then(|| ui::note(Tone::Warn, icons::TRIANGLE_ALERT, view! { <span class="grow">{tr("sto.vol_standby_system")}</span> }.into_any())))}
                            <label class="field">
                                <span class="field-label">{tr("sto.apm")}</span>
                                <select class="input" disabled=!hdd prop:value=move || apm.get() on:change=move |ev| apm.set(event_target_value(&ev))>
                                    <option value="">{tr("sto.not_set")}</option>
                                    {APM.iter().map(|(v, k)| view! { <option value=v.to_string() selected=apm.with_untracked(|x| *x == v.to_string())>{tr(k)}</option> }).collect_view()}
                                </select>
                            </label>
                            {form_error(error)}
                            <div class="form-actions">
                                <button class="btn ghost" type="button" disabled=move || busy.get() on:click=move |_| submit(DiskSettings::default())>
                                    <Icon icon=icons::ROTATE_CCW size=14 />{tr("sto.reset_defaults")}
                                </button>
                                <button class="btn primary" type="submit" disabled=move || busy.get()>{spinner(busy)}{tr("save")}</button>
                            </div>
                        </form>
                    }
                    .into_any()
                }
            }}
        </div>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The uses of a disk read from the structured entries, names and paths as they are.
    #[test]
    fn disk_uses_from_their_fields() {
        let fs = |label: Option<&str>, path: Option<&str>| DiskUse::Filesystem {
            fs: "btrfs".into(),
            label: label.map(Into::into),
            path: path.map(Into::into),
        };
        let text = |u: &DiskUse| disk_use_text(u).unwrap();
        assert_eq!(used_by_text(&DiskSummary::default()), "Not in use");
        assert_eq!(
            uses_text(&[DiskUse::MdArray { array: "md2".into(), level: "raid5".into() }, DiskUse::LuksUnlocked { name: "vol1".into() }], &[]),
            "md2 (RAID 5), LUKS vol1 (unlocked)"
        );
        // a label holding " on /" is just a label
        assert_eq!(text(&fs(Some("a on /b"), Some("/vol1"))), "btrfs “a on /b” mounted at /vol1");
        assert_eq!(text(&fs(None, None)), "btrfs");
        assert_eq!(text(&DiskUse::MdMember { array: None }), "Member of an unassembled RAID array");
        // levels by their code, an unknown one as sent
        assert_eq!(text(&DiskUse::MdArray { array: "md9".into(), level: "linear".into() }), "md9 (linear)");
        assert_eq!(text(&DiskUse::MdArray { array: "md9".into(), level: "raid4".into() }), "md9 (RAID 4)");
        assert_eq!(text(&DiskUse::MdArray { array: "md9".into(), level: "multipath".into() }), "md9 (multipath)");
        assert_eq!(text(&DiskUse::Partitions { count: 1 }), "1 partition");
        assert_eq!(text(&DiskUse::Partitions { count: 3 }), "3 partitions");
        assert_eq!(text(&DiskUse::Other { text: "zfs member".into() }), "zfs member");
        assert_eq!(
            text(&DiskUse::ForeignBtrfs { label: Some("data2".into()), uuid: "u2".into(), device: "sdd1".into() }),
            "btrfs “data2” u2 on sdd1, maybe part of another volume"
        );
        // a kind of a newer server: the English entry at its position; no structured entries:
        // the English ones, so a disk in use never reads as unused
        let d = DiskSummary {
            used_by: vec!["swap".into(), "zfs pool tank".into()],
            usage: vec![DiskUse::Swap, DiskUse::Unknown],
            ..Default::default()
        };
        assert_eq!(used_by_text(&d), "Swap space, zfs pool tank");
        let old = DiskSummary { used_by: vec!["md2 (raid5)".into()], ..Default::default() };
        assert_eq!(used_by_text(&old), "md2 (raid5)");
        // DiskUse of a kind this build does not know
        let u: DiskUse = serde_json::from_str(r#"{"kind":"zfs_pool","name":"tank"}"#).unwrap();
        assert_eq!(u, DiskUse::Unknown);
    }

    /// Self-test kinds and outcomes by code; `other` keeps the log's words.
    #[test]
    fn self_test_texts_by_code() {
        assert_eq!(self_test_kind_key(SelfTestKind::ExtendedOffline), Some("sto.stlog.long_offline"));
        assert_eq!(self_test_kind_key(SelfTestKind::Other), None);
        assert_eq!(self_test_status_key(SelfTestStatus::ReadFailure), Some("sto.stlog.read_failure"));
        assert_eq!(self_test_status_key(SelfTestStatus::Other), None);
        assert_eq!(self_test_kind_key(SelfTestKind::ShortCaptive), Some("sto.stlog.short_captive"));
        assert_eq!(self_test_status_key(SelfTestStatus::SegmentFailed), Some("sto.stlog.segment_failed"));
    }
}
