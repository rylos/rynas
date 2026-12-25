//! The Alerts section (`/surveillance/alerts`, V5, work package U): the alert history (snapshot
//! thumbnail, camera, kind, time in the NAS's zone, rule, state, the events folded into it,
//! "Open" at the moment in the timeline, "Send again", Snooze), the user's snoozes in force and,
//! for administrators, the alert rules (list with an enable switch, add/edit dialog, delete with
//! a confirmation). Also the Snooze control shown on each Live tile, the camera page and the
//! history items: 20 min, 1/2/4/8 h, the rest of the day; "for everyone" for administrators.

use std::time::Duration;

use leptos::html::Dialog;
use leptos::prelude::*;
use rynas_api_types::surveillance::{
    ALERT_COOLDOWN_MAX_S, ALERT_COUNT_MAX, ALERT_OFFLINE_MAX_MIN, ALERT_WINDOW_MAX_S, AlertAudience, AlertHistory, AlertProblem, AlertRecord, AlertRule, AlertRuleInput, AlertRuleList, AlertSchedule, AlertState,
    CameraList, CameraSummary, EventCounts, EventKind, Snooze, SnoozeInput, SnoozeList, SnoozePreset,
};

use crate::api;
use crate::cameras::{err_note, kind_key, loading, parse_hm, poll};
use crate::i18n::{t, tf};
use crate::lanes::kind_class;
use crate::zone::{self, DAY_MS, Zone};

/// The section's address.
pub const ALERTS: &str = "/surveillance/alerts";
/// Alerts per history request.
pub const PAGE: u32 = 30;
/// The kinds a rule can name (video loss and manual recordings never fire an alert).
pub const RULE_KINDS: [EventKind; 7] = [EventKind::Motion, EventKind::Pir, EventKind::Line, EventKind::Field, EventKind::Tamper, EventKind::Io, EventKind::Other];

fn now() -> u64 {
    js_sys::Date::now() as u64
}

// --- shared state: the snoozes in force, the NAS's zone -----------------------------------------

thread_local! {
    // reference-counted, not owned by whichever view asked first
    static SNOOZES: ArcRwSignal<Option<Result<Vec<Snooze>, api::Err>>> = ArcRwSignal::new(None);
    static ZONE: ArcRwSignal<Option<Zone>> = ArcRwSignal::new(None);
}

/// The asking user's snoozes and those for everyone (`GET alerts/snoozes`), shared by every
/// Snooze control of the page.
pub fn snoozes() -> ArcRwSignal<Option<Result<Vec<Snooze>, api::Err>>> {
    SNOOZES.with(|s| s.clone())
}

/// Asks the snoozes again (`again`), or once when nothing was asked yet.
pub fn load_snoozes(again: bool) {
    if !again && snoozes().with_untracked(Option::is_some) {
        return;
    }
    leptos::task::spawn_local(async move {
        let r = api::sv_get::<SnoozeList>("/alerts/snoozes").await.map(|l| l.snoozes);
        let s = snoozes();
        // a failed refresh keeps what is shown
        if r.is_ok() || !s.with_untracked(|v| matches!(v, Some(Ok(_)))) {
            s.set(Some(r));
        }
    });
}

/// The NAS's zone, once known (from the day buckets of `events/counts`; the browser's own
/// zone when they cannot be read).
pub fn nas_zone() -> ArcRwSignal<Option<Zone>> {
    ZONE.with(|z| z.clone())
}

/// Learns the NAS's zone once.
pub fn load_zone() {
    if nas_zone().with_untracked(Option::is_some) {
        return;
    }
    leptos::task::spawn_local(async move {
        let to = now();
        let from = to.saturating_sub(2 * DAY_MS);
        let z = match api::sv_get::<EventCounts>(&format!("/events/counts?from={from}&to={to}&bucket=day")).await {
            Ok(c) if !c.rows.is_empty() => Zone::from_rows(&c.rows),
            _ => Zone::browser(),
        };
        nas_zone().set(Some(z));
    });
}

/// The zone to show times in now.
fn zone_now() -> Zone {
    nas_zone().get().unwrap_or_else(Zone::browser)
}

/// The snooze that silences `camera` now (`None`: the one for every camera), the longest first.
pub fn active_for(list: &[Snooze], camera: Option<u64>, at: u64) -> Option<Snooze> {
    list.iter()
        .filter(|s| s.until_ms > at && (s.camera_id.is_none() || (camera.is_some() && s.camera_id == camera)))
        .max_by_key(|s| s.until_ms)
        .cloned()
}

/// The key of a preset's label.
pub fn preset_key(p: SnoozePreset) -> &'static str {
    match p {
        SnoozePreset::M20 => "snz.m20",
        SnoozePreset::H1 => "snz.h1",
        SnoozePreset::H2 => "snz.h2",
        SnoozePreset::H4 => "snz.h4",
        SnoozePreset::H8 => "snz.h8",
        SnoozePreset::RestOfDay => "snz.rest",
    }
}

/// "14:20" when it is today (NAS zone), else day and time ("Wed 16 Dec, 00:00": the end of a
/// "rest of the day" snooze is tomorrow's midnight, never a bare "12:00 AM").
fn until_text(until: u64) -> String {
    let z = zone_now();
    if same_day(&z, until, now()) { zone::time_m(&z, until) } else { zone::day_time(&z, until) }
}

/// Whether `a` and `b` fall on the same day in zone `z`.
pub fn same_day(z: &Zone, a: u64, b: u64) -> bool {
    z.ymd(a) == z.ymd(b)
}

/// What a snooze in force says.
fn snoozed_text(s: &Snooze, camera: Option<u64>) -> String {
    let time = until_text(s.until_ms);
    let key = match (s.camera_id.is_none() && camera.is_some(), s.everyone) {
        (true, true) => "snz.all_everyone_until",
        (true, false) => "snz.all_until",
        (false, true) => "snz.everyone_until",
        (false, false) => "snz.until",
    };
    tf(key, &[("time", &time)])
}

async fn cancel_snooze(id: u64) -> Result<(), api::Err> {
    let r = api::send_empty("DELETE", &format!("{}/alerts/snoozes/{id}", api::BASE)).await;
    load_snoozes(true);
    r
}

/// The Snooze control of one camera (`None`: every camera): the snooze in force with Cancel, and
/// the Snooze button with its presets. Hidden while the snoozes are unknown (or the plugin
/// does not offer them). `state`: also the line of the snooze in force.
#[component]
pub fn SnoozeControl(camera: Option<u64>, #[prop(into)] admin: Signal<bool>, #[prop(default = true)] state: bool) -> impl IntoView {
    load_snoozes(false);
    let open = RwSignal::new(false);
    let everyone = RwSignal::new(false);
    let busy = RwSignal::new(false);
    let err: RwSignal<Option<api::Err>> = RwSignal::new(None);
    // a snooze ends by itself: looked at again each half minute (no request)
    let tick = RwSignal::new(0u32);
    poll(Duration::from_secs(30), move || tick.update(|t| *t += 1));
    let ready = Memo::new(move |_| snoozes().with(|s| matches!(s, Some(Ok(_)))));
    let active = Memo::new(move |_| {
        tick.track();
        snoozes().with(|s| match s {
            Some(Ok(v)) => active_for(v, camera, now()),
            _ => None,
        })
    });
    let snooze = move |preset: SnoozePreset| {
        if busy.get_untracked() {
            return;
        }
        busy.set(true);
        err.set(None);
        let input = SnoozeInput { camera_id: camera, preset: Some(preset), until_ms: None, everyone: admin.get_untracked() && everyone.get_untracked() };
        leptos::task::spawn_local(async move {
            match api::send::<_, Snooze>("POST", &format!("{}/alerts/snoozes", api::BASE), Some(&input)).await {
                Ok(_) => {
                    open.try_set(false);
                    everyone.try_set(false);
                    load_snoozes(true);
                }
                Err(e) => {
                    err.try_set(Some(e));
                }
            }
            busy.try_set(false);
        });
    };
    let cancel = move |id: u64| {
        busy.set(true);
        err.set(None);
        leptos::task::spawn_local(async move {
            if let Err(e) = cancel_snooze(id).await {
                err.try_set(Some(e));
            }
            busy.try_set(false);
        });
    };
    let label = if camera.is_some() { "snz.snooze" } else { "snz.snooze_all" };
    view! {
        <Show when=move || ready.get()>
            <div class="sv-snz" class:sv-snz-open=move || open.get()>
                {move || {
                    active.get().filter(|_| state).map(|s| {
                        let id = s.id;
                        let may_cancel = !s.everyone || admin.get();
                        view! {
                            <p class="sv-snz-on">
                                <span aria-hidden="true">"🔕 "</span>
                                {snoozed_text(&s, camera)}
                            </p>
                            {may_cancel.then(|| view! {
                                <button type="button" class="sv-button sv-small" disabled=move || busy.get() on:click=move |_| cancel(id)>
                                    {t("snz.cancel")}
                                </button>
                            })}
                        }
                    })
                }}
                <button
                    type="button"
                    class="sv-button sv-small sv-snz-btn"
                    aria-expanded=move || open.get().to_string()
                    on:click=move |_| {
                        err.set(None);
                        open.update(|o| *o = !*o);
                    }
                >
                    {move || if active.with(Option::is_some) && state { t("snz.change") } else { t(label) }}
                </button>
                <Show when=move || open.get()>
                    <div class="sv-snz-menu" role="group" aria-label=t("snz.for_how_long")>
                        <span class="sv-rec-ask">{t("snz.for_how_long")}</span>
                        {SnoozePreset::ALL
                            .into_iter()
                            .map(|p| view! {
                                <button type="button" class="sv-button sv-small sv-snz-choice" disabled=move || busy.get() on:click=move |_| snooze(p)>
                                    {t(preset_key(p))}
                                </button>
                            })
                            .collect_view()}
                        <Show when=move || admin.get()>
                            <label class="sv-check sv-check-inline sv-snz-all">
                                <input type="checkbox" prop:checked=move || everyone.get() on:change=move |e| everyone.set(event_target_checked(&e))/>
                                <span>{t("snz.everyone")}</span>
                            </label>
                        </Show>
                    </div>
                </Show>
                {move || err.get().map(|e| err_note(&e, None))}
            </div>
        </Show>
    }
}

// --- the section ----------------------------------------------------------------------------------

/// A camera's name from the list (its number when it is not there).
fn cam_name(cams: &[CameraSummary], id: u64) -> String {
    cams.iter().find(|c| c.id == id).map(|c| c.name.clone()).unwrap_or_else(|| format!("#{id}"))
}

#[component]
pub fn AlertsSection() -> impl IntoView {
    let admin = RwSignal::new(false);
    let cams: RwSignal<Vec<CameraSummary>> = RwSignal::new(Vec::new());
    leptos::task::spawn_local(async move {
        if let Ok((_, a)) = api::session(false).await {
            admin.try_set(a);
        }
        if let Ok(l) = api::sv_get::<CameraList>("/cameras").await {
            cams.try_set(l.cameras);
        }
    });
    load_snoozes(true);
    load_zone();
    let admin_s = Signal::derive(move || admin.get());
    view! {
        <div class="sv-al">
            <p class="sv-lead sv-al-lead">{t("al.lead")}</p>
            <SnoozesCard cams=cams admin=admin_s/>
            <HistoryCard cams=cams admin=admin_s/>
            <Show when=move || admin.get()>
                <RulesCard cams=cams/>
            </Show>
        </div>
    }
}

/// The snoozes in force: the user's own and those for everyone, each with Cancel; "Snooze all
/// cameras".
#[component]
fn SnoozesCard(cams: RwSignal<Vec<CameraSummary>>, admin: Signal<bool>) -> impl IntoView {
    let tick = RwSignal::new(0u32);
    poll(Duration::from_secs(30), move || tick.update(|t| *t += 1));
    let list = Memo::new(move |_| {
        tick.track();
        let at = now();
        snoozes().with(|s| s.clone().map(|r| r.map(|v| v.into_iter().filter(|s| s.until_ms > at).collect::<Vec<_>>())))
    });
    let busy = RwSignal::new(false);
    let err: RwSignal<Option<api::Err>> = RwSignal::new(None);
    let cancel = move |id: u64| {
        busy.set(true);
        err.set(None);
        leptos::task::spawn_local(async move {
            if let Err(e) = cancel_snooze(id).await {
                err.try_set(Some(e));
            }
            busy.try_set(false);
        });
    };
    let any_alerts = Memo::new(move |_| admin.get() || cams.with(|c| c.iter().any(|c| c.rights.alerts)));
    view! {
        <section class="sv-card" aria-labelledby="sv-snz-h">
            <h2 class="sv-h3" id="sv-snz-h">{t("al.snoozes")}</h2>
            {move || match list.get() {
                None => loading(),
                Some(Err(e)) => err_note(&e, Some(Callback::new(move |_| load_snoozes(true)))),
                Some(Ok(v)) if v.is_empty() => view! { <p class="sv-help">{t("al.snoozes.none")}</p> }.into_any(),
                Some(Ok(v)) => view! {
                    <ul class="sv-snz-list">
                        {v
                            .into_iter()
                            .map(|s| {
                                let id = s.id;
                                let who = match s.camera_id {
                                    Some(c) => cams.with(|l| cam_name(l, c)),
                                    None => t("al.all_cameras").to_string(),
                                };
                                let may_cancel = !s.everyone || admin.get_untracked();
                                let label = tf("snz.cancel_for", &[("camera", &who)]);
                                view! {
                                    <li class="sv-snz-item">
                                        <span class="sv-snz-what">
                                            <span class="sv-snz-cam">{who}</span>
                                            <span>{tf("snz.until", &[("time", &until_text(s.until_ms))])}</span>
                                            {s.everyone.then(|| view! { <span class="sv-chip">{tf("snz.everyone_by", &[("user", &s.user)])}</span> })}
                                        </span>
                                        {may_cancel.then(|| view! {
                                            <button type="button" class="sv-button sv-small" aria-label=label disabled=move || busy.get() on:click=move |_| cancel(id)>
                                                {t("snz.cancel")}
                                            </button>
                                        })}
                                    </li>
                                }
                            })
                            .collect_view()}
                    </ul>
                }
                .into_any(),
            }}
            {move || err.get().map(|e| err_note(&e, None))}
            <Show when=move || any_alerts.get()>
                <SnoozeControl camera=None admin=admin state=false/>
            </Show>
        </section>
    }
}

// --- history --------------------------------------------------------------------------------------

/// The history request (below the plugin's base).
pub fn history_path(before: Option<u64>, camera: Option<u64>) -> String {
    let mut q = vec![format!("limit={PAGE}")];
    if let Some(b) = before {
        q.push(format!("before={b}"));
    }
    if let Some(c) = camera {
        q.push(format!("camera={c}"));
    }
    format!("/alerts/history?{}", q.join("&"))
}

/// Puts a fresh first page over what is shown: changed alerts replaced in place, new ones on top.
pub fn merge_top(shown: &mut Vec<AlertRecord>, page: Vec<AlertRecord>) {
    let mut fresh = Vec::new();
    for a in page {
        match shown.iter_mut().find(|s| s.id == a.id) {
            Some(s) => *s = a,
            None => fresh.push(a),
        }
    }
    if !fresh.is_empty() {
        fresh.append(shown);
        *shown = fresh;
    }
}

/// Whether a fresh first page meets what is shown. A tab hidden for a night asks nothing: more
/// than a page of alerts later there is a hole between the two.
pub fn joins(shown: &[AlertRecord], page: &[AlertRecord]) -> bool {
    page.iter().any(|a| shown.iter().any(|s| s.id == a.id))
}

/// Appends an older page, skipping alerts already shown.
pub fn append(shown: &mut Vec<AlertRecord>, page: Vec<AlertRecord>) {
    for a in page {
        if !shown.iter().any(|s| s.id == a.id) {
            shown.push(a);
        }
    }
}

/// The key of a state's label and its badge class.
pub fn state_of(s: AlertState) -> (&'static str, &'static str) {
    match s {
        AlertState::Pending => ("al.st.pending", "sv-al-st-pending"),
        AlertState::Sent => ("al.st.sent", "sv-al-st-sent"),
        AlertState::Snoozed => ("al.st.snoozed", "sv-al-st-quiet"),
        AlertState::NoRecipients => ("al.st.no_recipients", "sv-al-st-warn"),
        AlertState::Expired => ("al.st.expired", "sv-al-st-warn"),
        AlertState::Other => ("al.st.other", "sv-al-st-quiet"),
    }
}

#[component]
fn HistoryCard(cams: RwSignal<Vec<CameraSummary>>, admin: Signal<bool>) -> impl IntoView {
    let camera: RwSignal<Option<u64>> = RwSignal::new(None);
    let items: RwSignal<Option<Result<Vec<AlertRecord>, api::Err>>> = RwSignal::new(None);
    let next: RwSignal<Option<u64>> = RwSignal::new(None);
    let busy = RwSignal::new(false);
    let more_err: RwSignal<Option<api::Err>> = RwSignal::new(None);
    let gen_ = StoredValue::new(0u32);
    let load = move |quiet: bool| {
        let g = gen_.get_value() + if quiet { 0 } else { 1 };
        gen_.set_value(g);
        if !quiet {
            items.set(None);
            more_err.set(None);
        }
        let path = history_path(None, camera.get_untracked());
        leptos::task::spawn_local(async move {
            let r = api::sv_get::<AlertHistory>(&path).await;
            if gen_.try_get_value() != Some(g) {
                return;
            }
            match r {
                Ok(h) if quiet && items.with_untracked(|v| matches!(v, Some(Ok(v)) if joins(v, &h.alerts))) => {
                    items.try_update(|v| {
                        if let Some(Ok(v)) = v {
                            merge_top(v, h.alerts);
                        }
                    });
                }
                // nothing changed: both are empty
                Ok(h) if quiet && h.alerts.is_empty() && items.with_untracked(|v| matches!(v, Some(Ok(v)) if v.is_empty())) => {}
                Ok(h) => {
                    // an older page still on its way belongs to the list replaced here
                    gen_.set_value(g + 1);
                    next.try_set(h.next_before);
                    items.try_set(Some(Ok(h.alerts)));
                }
                // a refresh that fails keeps what is shown
                Err(_) if quiet && items.with_untracked(|v| matches!(v, Some(Ok(_)))) => {}
                Err(e) => {
                    items.try_set(Some(Err(e)));
                }
            }
        });
    };
    let more = move || {
        let Some(b) = next.get_untracked() else { return };
        if busy.get_untracked() {
            return;
        }
        busy.set(true);
        more_err.set(None);
        let g = gen_.get_value();
        let path = history_path(Some(b), camera.get_untracked());
        leptos::task::spawn_local(async move {
            let r = api::sv_get::<AlertHistory>(&path).await;
            if gen_.try_get_value() == Some(g) {
                match r {
                    Ok(h) => {
                        items.try_update(|v| {
                            if let Some(Ok(v)) = v {
                                append(v, h.alerts);
                            }
                        });
                        next.try_set(h.next_before);
                    }
                    Err(e) => {
                        more_err.try_set(Some(e));
                    }
                }
            }
            busy.try_set(false);
        });
    };
    Effect::new(move |_| {
        camera.track();
        load(false);
    });
    // new alerts show up while the page is open (a read only)
    poll(Duration::from_secs(30), move || load(true));
    let update = Callback::new(move |a: AlertRecord| {
        items.update(|v| {
            if let Some(Ok(v)) = v
                && let Some(s) = v.iter_mut().find(|s| s.id == a.id)
            {
                *s = a;
            }
        })
    });
    let shown = Memo::new(move |_| match items.get() {
        Some(Ok(v)) => v,
        _ => Vec::new(),
    });
    let alert_cams = Memo::new(move |_| cams.with(|c| c.iter().filter(|c| admin.get() || c.rights.alerts).map(|c| (c.id, c.name.clone())).collect::<Vec<_>>()));
    view! {
        <section class="sv-card" aria-labelledby="sv-alh-h">
            <div class="sv-sec-head">
                <h2 class="sv-h3" id="sv-alh-h">{t("al.history")}</h2>
                <label class="sv-ev-filter">
                    <span>{t("al.camera")}</span>
                    <select on:change=move |e| camera.set(event_target_value(&e).parse().ok())>
                        <option value="" selected=move || camera.get().is_none()>{t("al.all_cameras")}</option>
                        {move || {
                            alert_cams
                                .get()
                                .into_iter()
                                .map(|(id, name)| view! { <option value=id.to_string() selected=move || camera.get() == Some(id)>{name}</option> })
                                .collect_view()
                        }}
                    </select>
                </label>
            </div>
            {move || match items.get() {
                None => Some(loading()),
                Some(Err(e)) => Some(err_note(&e, Some(Callback::new(move |_| load(false))))),
                Some(Ok(v)) if v.is_empty() => Some(view! { <p class="sv-help">{t("al.history.none")}</p> }.into_any()),
                Some(Ok(_)) => None,
            }}
            <ul class="sv-al-list">
                <For each=move || shown.get() key=|a| (a.id, a.state, a.resent, a.suppressed, a.recipients, a.snapshot) let:a>
                    <AlertItem rec=a admin=admin on_update=update/>
                </For>
            </ul>
            {move || more_err.get().map(|e| err_note(&e, Some(Callback::new(move |_| more()))))}
            <Show when=move || next.get().is_some()>
                <div class="sv-row sv-ev-more">
                    <button type="button" class="sv-button sv-small" disabled=move || busy.get() on:click=move |_| more()>
                        {move || if busy.get() { t("loading") } else { t("ev.more") }}
                    </button>
                </div>
            </Show>
        </section>
    }
}

/// A rule's name as shown: the two made with the plugin are stored in English until renamed.
fn rule_name(name: &str) -> String {
    match name {
        "Motion on any camera" => t("al.rule_motion").to_string(),
        "Camera problems" => t("al.rule_problems").to_string(),
        other => other.to_string(),
    }
}

/// One alert of the history.
#[component]
fn AlertItem(rec: AlertRecord, admin: Signal<bool>, on_update: Callback<AlertRecord>) -> impl IntoView {
    let id = rec.id;
    let cam = rec.camera_id;
    let thumb_failed = RwSignal::new(false);
    let busy = RwSignal::new(false);
    let resent = RwSignal::new(false);
    let err: RwSignal<Option<api::Err>> = RwSignal::new(None);
    let at = rec.at_ms;
    let time = move || zone::day_time(&zone_now(), at);
    let (state_key, state_class) = state_of(rec.state);
    let state_text = if rec.state == AlertState::Sent && rec.recipients > 0 {
        tf("al.st.sent_to", &[("n", &rec.recipients.to_string())])
    } else {
        t(state_key).to_string()
    };
    let kind = match rec.problem {
        Some(p) => t(problem_key(p)),
        None => t(kind_key(rec.kind)),
    };
    let rule = if rec.rule.is_empty() { t("al.rule_gone").to_string() } else { rule_name(&rec.rule) };
    let open = crate::timeline::timeline_href(Some(cam), rec.start_ms, None);
    let thumb = rec.snapshot.then(|| format!("{}/alerts/{id}/snapshot.jpg", api::BASE));
    let camera = rec.camera.clone();
    let open_label = tf("al.open_at", &[("camera", &camera)]);
    let resend = move |_| {
        busy.set(true);
        err.set(None);
        resent.set(false);
        leptos::task::spawn_local(async move {
            match api::send::<(), AlertRecord>("POST", &format!("{}/alerts/history/{id}/resend", api::BASE), None).await {
                Ok(a) => {
                    resent.try_set(true);
                    // the page may be gone
                    on_update.try_run(a);
                }
                Err(e) => {
                    err.try_set(Some(e));
                }
            }
            busy.try_set(false);
        });
    };
    view! {
        <li class="sv-al-item" data-alert=id.to_string()>
            <div class="sv-al-main">
                {move || match &thumb {
                    Some(src) if !thumb_failed.get() => view! {
                        <img class="sv-al-thumb" loading="lazy" decoding="async" src=src.clone() alt="" width="160" height="90" on:error=move |_| thumb_failed.set(true)/>
                    }
                    .into_any(),
                    _ => view! { <span class="sv-al-thumb sv-al-nothumb" aria-hidden="true">"📷"</span> }.into_any(),
                }}
                <div class="sv-al-info">
                    <p class="sv-al-line">
                        <span class=format!("sv-kdot {}", if rec.problem.is_some() { "sv-al-pb" } else { kind_class(rec.kind) }) aria-hidden="true"></span>
                        <span class="sv-al-cam">{camera.clone()}</span>
                        <span class="sv-al-kind">{kind}</span>
                        <span class=format!("sv-chip sv-al-st {state_class}")>{state_text}</span>
                    </p>
                    <p class="sv-al-line sv-al-meta">
                        <span class="sv-al-time">{time}</span>
                        <span class="sv-al-rule">{rule}</span>
                        {(rec.suppressed > 0).then(|| view! { <span class="sv-chip sv-al-more">{if rec.suppressed == 1 { t("al.more_1").to_string() } else { tf("al.more", &[("n", &rec.suppressed.to_string())]) }}</span> })}
                        {(rec.resent > 0).then(|| view! { <span class="sv-al-resent">{tf("al.resent_n", &[("n", &rec.resent.to_string())])}</span> })}
                    </p>
                </div>
            </div>
            <div class="sv-al-actions">
                <a
                    class="sv-button sv-small"
                    href=open.clone()
                    aria-label=open_label
                    on:click=move |ev: leptos::ev::MouseEvent| {
                        if !(ev.ctrl_key() || ev.meta_key() || ev.shift_key()) {
                            ev.prevent_default();
                            crate::navigate(&open);
                        }
                    }
                >
                    {t("al.open")}
                </a>
                <button type="button" class="sv-button sv-small" disabled=move || busy.get() on:click=resend>
                    {move || if busy.get() { t("al.sending") } else { t("al.resend") }}
                </button>
                <SnoozeControl camera=Some(cam) admin=admin/>
            </div>
            {move || resent.get().then(|| view! { <p class="sv-ok-line" role="status">{t("al.resent")}</p> })}
            {move || err.get().map(|e| err_note(&e, None))}
        </li>
    }
}

// --- rules ----------------------------------------------------------------------------------------

/// A rule as the dialog edits it (numbers and times as typed).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct RuleForm {
    pub name: String,
    pub enabled: bool,
    pub kinds: Vec<EventKind>,
    pub cameras: Vec<u64>,
    pub scheduled: bool,
    pub days: u8,
    pub from: String,
    pub to: String,
    pub count: String,
    pub window: String,
    pub cooldown: String,
    pub admins: bool,
    pub everyone: bool,
    pub users: String,
    pub groups: String,
    pub push: bool,
    pub notify: bool,
    pub events: bool,
    pub offline: bool,
    pub offline_min: String,
    pub disk_full: bool,
    /// A folder's margin or cap deleted the camera's oldest recordings.
    pub rotation: bool,
    /// The camera stopped recording at its own limit.
    pub limit_reached: bool,
    /// rynas restarted the camera (its video was missing), and when that did not help.
    pub restarted: bool,
}

/// "HH:MM" of minutes after midnight.
pub fn min_text(m: u16) -> String {
    format!("{:02}:{:02}", m / 60 % 24, m % 60)
}

/// Names typed as a list (commas, semicolons or lines), trimmed, once each.
pub fn split_list(s: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for n in s.split([',', ';', '\n']).map(str::trim).filter(|n| !n.is_empty()) {
        if !out.iter().any(|o| o == n) {
            out.push(n.to_string());
        }
    }
    out
}

impl RuleForm {
    pub fn of(r: &AlertRuleInput) -> RuleForm {
        let s = r.schedule.unwrap_or_default();
        RuleForm {
            name: rule_name(&r.name),
            enabled: r.enabled,
            kinds: r.kinds.clone(),
            cameras: r.cameras.clone(),
            scheduled: r.schedule.is_some(),
            days: s.days,
            from: min_text(s.from_min),
            to: min_text(s.to_min),
            count: r.count.to_string(),
            window: r.window_s.to_string(),
            cooldown: r.cooldown_s.to_string(),
            admins: r.audience.admins,
            everyone: r.audience.everyone_with_right,
            users: r.audience.users.join(", "),
            groups: r.audience.groups.join(", "),
            push: r.push,
            notify: r.notify,
            events: r.events,
            offline: r.problems.contains(&AlertProblem::Offline),
            offline_min: r.offline_min.to_string(),
            disk_full: r.problems.contains(&AlertProblem::DiskFull),
            rotation: r.problems.contains(&AlertProblem::Rotation),
            limit_reached: r.problems.contains(&AlertProblem::LimitReached),
            restarted: r.problems.contains(&AlertProblem::CameraRestarted),
        }
    }

    /// A new rule: any event, every camera, always, to the administrators' phones.
    pub fn fresh() -> RuleForm {
        let mut i = AlertRuleInput::default();
        i.audience.admins = true;
        let mut f = RuleForm::of(&i);
        f.window = "30".into();
        f
    }

    /// The rule to send, or the key of what is wrong.
    pub fn input(&self) -> Result<AlertRuleInput, &'static str> {
        let name = self.name.trim();
        if name.is_empty() || name.chars().count() > 80 {
            return Err("al.err.name");
        }
        let num = |s: &str| s.trim().parse::<u32>().ok();
        let count = num(&self.count).filter(|n| (1..=ALERT_COUNT_MAX).contains(n)).ok_or("al.err.count")?;
        let window_s = if count > 1 {
            num(&self.window).filter(|n| (1..=ALERT_WINDOW_MAX_S).contains(n)).ok_or("al.err.window")?
        } else {
            num(&self.window).unwrap_or(0).min(ALERT_WINDOW_MAX_S)
        };
        let cooldown_s = num(&self.cooldown).filter(|n| *n <= ALERT_COOLDOWN_MAX_S).ok_or("al.err.cooldown")?;
        let schedule = if self.scheduled {
            if self.days & 0x7f == 0 {
                return Err("al.err.days");
            }
            let from_min = parse_hm(&self.from).ok_or("al.err.time")?;
            let to_min = parse_hm(&self.to).ok_or("al.err.time")?;
            Some(AlertSchedule { days: self.days & 0x7f, from_min, to_min })
        } else {
            None
        };
        let users = split_list(&self.users);
        let groups = split_list(&self.groups);
        if !self.push && !self.notify {
            return Err("al.err.how");
        }
        if self.push && !self.admins && !self.everyone && users.is_empty() && groups.is_empty() {
            return Err("al.err.audience");
        }
        if !self.events && !self.offline && !self.disk_full && !self.rotation && !self.limit_reached && !self.restarted {
            return Err("al.err.what");
        }
        let offline_min = num(&self.offline_min).filter(|n| (1..=ALERT_OFFLINE_MAX_MIN).contains(n)).ok_or("al.err.offline_min")?;
        let problems: Vec<AlertProblem> = [
            (self.offline, AlertProblem::Offline),
            (self.disk_full, AlertProblem::DiskFull),
            (self.rotation, AlertProblem::Rotation),
            (self.limit_reached, AlertProblem::LimitReached),
            (self.restarted, AlertProblem::CameraRestarted),
        ]
        .into_iter()
        .filter(|(on, _)| *on)
        .map(|(_, p)| p)
        .collect();
        let mut kinds: Vec<EventKind> = RULE_KINDS.into_iter().filter(|k| self.kinds.contains(k)).collect();
        kinds.dedup();
        let mut cameras = self.cameras.clone();
        cameras.sort_unstable();
        cameras.dedup();
        Ok(AlertRuleInput {
            name: name.to_string(),
            enabled: self.enabled,
            kinds,
            cameras,
            schedule,
            count,
            window_s,
            cooldown_s,
            audience: AlertAudience { admins: self.admins, everyone_with_right: self.everyone, users, groups },
            push: self.push,
            notify: self.notify,
            events: self.events,
            problems,
            offline_min,
        })
    }
}

/// The days of a schedule ("Every day", "Mon–Fri", "Sat, Sun", "Mon, Wed").
fn days_text(days: u8, names: &[String]) -> String {
    match days & 0x7f {
        0x7f => t("al.every_day").to_string(),
        0x1f if names.len() == 7 => format!("{}–{}", names[0], names[4]),
        d => (0..7).filter(|i| d & (1 << i) != 0).filter_map(|i| names.get(i)).cloned().collect::<Vec<_>>().join(", "),
    }
}

/// "Always", or the days and hours of a schedule.
fn schedule_text(s: Option<&AlertSchedule>, names: &[String]) -> String {
    match s {
        None => t("al.always").to_string(),
        Some(s) if s.from_min == s.to_min => format!("{} · {}", days_text(s.days, names), t("al.all_day")),
        Some(s) => format!("{} · {}–{}", days_text(s.days, names), min_text(s.from_min), min_text(s.to_min)),
    }
}

/// The lines that tell what a rule does.
fn rule_lines(r: &AlertRuleInput, cams: &[CameraSummary], names: &[String]) -> Vec<String> {
    let mut what = Vec::new();
    if r.events {
        what.push(if r.kinds.is_empty() { t("al.any_event").to_string() } else { r.kinds.iter().map(|k| t(kind_key(*k))).collect::<Vec<_>>().join(", ") });
    }
    for p in &r.problems {
        what.push(match p {
            AlertProblem::Offline => tf("al.pb.offline_for", &[("time", &crate::i18n::dur(f64::from(r.offline_min) * 60.0))]),
            other => t(problem_key(*other)).to_string(),
        });
    }
    let kinds = what.join(", ");
    let where_ = if r.cameras.is_empty() { t("al.all_cameras").to_string() } else { r.cameras.iter().map(|c| cam_name(cams, *c)).collect::<Vec<_>>().join(", ") };
    let when = schedule_text(r.schedule.as_ref(), names);
    let fire = if r.count > 1 {
        tf("al.n_in_t", &[("n", &r.count.to_string()), ("time", &crate::i18n::dur(f64::from(r.window_s)))])
    } else {
        t("al.each_event").to_string()
    };
    let pause = if r.cooldown_s > 0 { tf("al.pause", &[("time", &crate::i18n::dur(f64::from(r.cooldown_s)))]) } else { t("al.no_pause").to_string() };
    let mut who = Vec::new();
    if r.audience.admins {
        who.push(t("al.aud.admins").to_string());
    }
    if r.audience.everyone_with_right {
        who.push(t("al.aud.everyone").to_string());
    }
    who.extend(r.audience.users.iter().cloned());
    who.extend(r.audience.groups.iter().map(|g| format!("@{g}")));
    let mut how = Vec::new();
    if r.push {
        how.push(t("al.push").to_string());
    }
    if r.notify {
        how.push(t("al.notify").to_string());
    }
    let to = if how.is_empty() {
        t("al.history_only").to_string()
    } else {
        tf("al.to", &[("how", &how.join(", ")), ("who", &if who.is_empty() { "–".to_string() } else { who.join(", ") })])
    };
    if r.events { vec![format!("{kinds} · {where_}"), format!("{when} · {fire} · {pause}"), to] } else { vec![format!("{kinds} · {where_}"), to] }
}

/// The key of a camera problem's label.
pub fn problem_key(p: AlertProblem) -> &'static str {
    match p {
        AlertProblem::Offline => "al.pb.offline",
        AlertProblem::Online => "al.pb.online",
        AlertProblem::DiskFull => "al.pb.disk_full",
        AlertProblem::Rotation => "al.pb.rotation",
        AlertProblem::LimitReached => "al.pb.limit_reached",
        AlertProblem::CameraRestarted => "al.pb.camera_restarted",
        AlertProblem::RestartFailed => "al.pb.restart_failed",
        AlertProblem::Other => "al.st.other",
    }
}

#[component]
fn RulesCard(cams: RwSignal<Vec<CameraSummary>>) -> impl IntoView {
    let rules: RwSignal<Option<Result<Vec<AlertRule>, api::Err>>> = RwSignal::new(None);
    let load = move || {
        rules.set(None);
        leptos::task::spawn_local(async move {
            let r = api::sv_get::<AlertRuleList>("/alerts/rules").await.map(|l| l.rules);
            rules.try_set(Some(r));
        });
    };
    load();
    let names = StoredValue::new(crate::calendar::weekday_names());
    // the dialog: the rule edited (`None` id: a new one) and its form
    let dlg: NodeRef<Dialog> = NodeRef::new();
    let editing: RwSignal<Option<u64>> = RwSignal::new(None);
    let form = RwSignal::new(RuleForm::fresh());
    let form_err: RwSignal<Option<&'static str>> = RwSignal::new(None);
    let save_err: RwSignal<Option<api::Err>> = RwSignal::new(None);
    let busy = RwSignal::new(false);
    let row_err: RwSignal<Option<(u64, api::Err)>> = RwSignal::new(None);
    let confirm: RwSignal<Option<u64>> = RwSignal::new(None);
    let open_dialog = move |rule: Option<AlertRule>| {
        editing.set(rule.as_ref().map(|r| r.id));
        form.set(rule.map(|r| RuleForm::of(&r.rule)).unwrap_or_else(RuleForm::fresh));
        form_err.set(None);
        save_err.set(None);
        if let Some(d) = dlg.get() {
            let _ = d.show_modal();
        }
    };
    // cameras the edited rule names that are gone
    let missing = Memo::new(move |_| cams.with(|l| form.with(|f| f.cameras.iter().copied().filter(|id| !l.iter().any(|c| c.id == *id)).collect::<Vec<_>>())));
    let close = move || {
        // called after an answer too: the section may be gone
        if let Some(Some(d)) = dlg.try_get_untracked() {
            d.close();
        }
    };
    let replace = move |r: AlertRule| {
        rules.update(|v| {
            if let Some(Ok(v)) = v {
                match v.iter_mut().find(|x| x.id == r.id) {
                    Some(x) => *x = r,
                    None => v.push(r),
                }
            }
        })
    };
    let save = move || {
        let input = match form.with_untracked(RuleForm::input) {
            Ok(i) => i,
            Err(k) => {
                form_err.set(Some(k));
                return;
            }
        };
        form_err.set(None);
        save_err.set(None);
        busy.set(true);
        let id = editing.get_untracked();
        leptos::task::spawn_local(async move {
            let r = match id {
                Some(id) => api::send::<_, AlertRule>("PUT", &format!("{}/alerts/rules/{id}", api::BASE), Some(&input)).await,
                None => api::send::<_, AlertRule>("POST", &format!("{}/alerts/rules", api::BASE), Some(&input)).await,
            };
            match r {
                Ok(r) => {
                    replace(r);
                    close();
                }
                Err(e) => {
                    save_err.try_set(Some(e));
                }
            }
            busy.try_set(false);
        });
    };
    let toggle = move |r: AlertRule, switch: web_sys::HtmlInputElement| {
        let on = switch.checked();
        row_err.set(None);
        let mut input = r.rule.clone();
        input.enabled = on;
        let id = r.id;
        leptos::task::spawn_local(async move {
            match api::send::<_, AlertRule>("PUT", &format!("{}/alerts/rules/{id}", api::BASE), Some(&input)).await {
                Ok(r) => replace(r),
                Err(e) => {
                    // the switch goes back (the rule did not change: its row is not drawn again)
                    switch.set_checked(!on);
                    row_err.try_set(Some((id, e)));
                }
            }
        });
    };
    let remove = move |id: u64| {
        row_err.set(None);
        busy.set(true);
        leptos::task::spawn_local(async move {
            match api::send_empty("DELETE", &format!("{}/alerts/rules/{id}", api::BASE)).await {
                Ok(()) => {
                    rules.try_update(|v| {
                        if let Some(Ok(v)) = v {
                            v.retain(|r| r.id != id);
                        }
                    });
                    confirm.try_set(None);
                }
                Err(e) => {
                    row_err.try_set(Some((id, e)));
                }
            }
            busy.try_set(false);
        });
    };
    let shown = Memo::new(move |_| match rules.get() {
        Some(Ok(v)) => v,
        _ => Vec::new(),
    });
    view! {
        <section class="sv-card" aria-labelledby="sv-alr-h">
            <div class="sv-sec-head">
                <h2 class="sv-h3" id="sv-alr-h">{t("al.rules")}</h2>
                <button type="button" class="sv-button sv-small sv-primary" on:click=move |_| open_dialog(None)>{t("al.rule.add")}</button>
            </div>
            <p class="sv-help">{t("al.rules.lead")}</p>
            {move || match rules.get() {
                None => Some(loading()),
                Some(Err(e)) => Some(err_note(&e, Some(Callback::new(move |_| load())))),
                Some(Ok(v)) if v.is_empty() => Some(view! { <p class="sv-help">{t("al.rules.none")}</p> }.into_any()),
                Some(Ok(_)) => None,
            }}
            <ul class="sv-alr-list">
                <For each=move || shown.get() key=|r| serde_json::to_string(r).unwrap_or_default() let:r>
                    {
                        let id = r.id;
                        let enabled = r.rule.enabled;
                        let lines = cams.with_untracked(|c| names.with_value(|n| rule_lines(&r.rule, c, n)));
                        let (for_toggle, for_edit) = (r.clone(), r.clone());
                        let switch_label = tf("al.rule.enabled_for", &[("name", &rule_name(&r.rule.name))]);
                        view! {
                            <li class="sv-alr" class:sv-alr-off=!enabled>
                                <div class="sv-alr-top">
                                    <span class="sv-alr-name">{rule_name(&r.rule.name)}</span>
                                    {r.default.then(|| view! { <span class="sv-chip">{t("al.rule.default")}</span> })}
                                    <label class="sv-switch">
                                        <input
                                            type="checkbox"
                                            role="switch"
                                            aria-label=switch_label
                                            prop:checked=enabled
                                            on:change=move |e| toggle(for_toggle.clone(), event_target(&e))
                                        />
                                        <span>{if enabled { t("on") } else { t("off") }}</span>
                                    </label>
                                </div>
                                {lines.into_iter().map(|l| view! { <p class="sv-alr-line">{l}</p> }).collect_view()}
                                <div class="sv-alr-actions">
                                    <button type="button" class="sv-button sv-small" on:click=move |_| open_dialog(Some(for_edit.clone()))>{t("al.rule.edit")}</button>
                                    <Show
                                        when=move || confirm.get() == Some(id)
                                        fallback=move || view! {
                                            <button type="button" class="sv-button sv-small sv-ghost sv-danger-text" on:click=move |_| confirm.set(Some(id))>{t("al.rule.delete")}</button>
                                        }
                                    >
                                        <span class="sv-alr-confirm" role="group">
                                            <span>{t("al.rule.delete_q")}</span>
                                            <button type="button" class="sv-button sv-small sv-danger" disabled=move || busy.get() on:click=move |_| remove(id)>{t("al.rule.delete")}</button>
                                            <button type="button" class="sv-button sv-small sv-ghost" on:click=move |_| confirm.set(None)>{t("cancel")}</button>
                                        </span>
                                    </Show>
                                </div>
                                {move || row_err.get().filter(|(i, _)| *i == id).map(|(_, e)| err_note(&e, None))}
                            </li>
                        }
                    }
                </For>
            </ul>
        </section>
        <dialog node_ref=dlg class="sv-dialog sv-al-dialog" aria-labelledby="sv-alr-dlg-h">
            <form
                class="sv-al-form"
                on:submit=move |ev: leptos::ev::SubmitEvent| {
                    ev.prevent_default();
                    save();
                }
            >
                <h3 class="sv-h3" id="sv-alr-dlg-h">{move || if editing.get().is_some() { t("al.rule.edit_title") } else { t("al.rule.add_title") }}</h3>
                <div class="sv-field">
                    <label for="sv-alr-name">{t("al.f.name")}</label>
                    <input
                        id="sv-alr-name"
                        type="text"
                        maxlength="80"
                        autocomplete="off"
                        prop:value=move || form.with(|f| f.name.clone())
                        on:input=move |e| form.update(|f| f.name = event_target_value(&e))
                    />
                </div>
                <label class="sv-check">
                    <input type="checkbox" prop:checked=move || form.with(|f| f.enabled) on:change=move |e| form.update(|f| f.enabled = event_target_checked(&e))/>
                    <span>{t("al.f.enabled")}</span>
                </label>
                <fieldset class="sv-radios sv-al-set">
                    <legend>{t("al.f.what")}</legend>
                    <label class="sv-check">
                        <input type="checkbox" prop:checked=move || form.with(|f| f.events) on:change=move |e| form.update(|f| f.events = event_target_checked(&e))/>
                        <span>{t("al.f.camera_events")}</span>
                    </label>
                    <div class="sv-al-offline">
                        <label class="sv-check sv-check-inline">
                            <input
                                type="checkbox"
                                aria-describedby="sv-alr-pb-help"
                                prop:checked=move || form.with(|f| f.offline)
                                on:change=move |e| form.update(|f| f.offline = event_target_checked(&e))
                            />
                            <span>{t("al.f.offline")}</span>
                        </label>
                        <span class="sv-num">
                            <input
                                id="sv-alr-offline"
                                type="number"
                                min="1"
                                max=ALERT_OFFLINE_MAX_MIN.to_string()
                                inputmode="numeric"
                                aria-label=t("al.f.offline")
                                disabled=move || form.with(|f| !f.offline)
                                prop:value=move || form.with(|f| f.offline_min.clone())
                                on:input=move |e| form.update(|f| f.offline_min = event_target_value(&e))
                            />
                            <span class="sv-unit">{t("al.f.minutes")}</span>
                        </span>
                    </div>
                    <label class="sv-check">
                        <input type="checkbox" prop:checked=move || form.with(|f| f.disk_full) on:change=move |e| form.update(|f| f.disk_full = event_target_checked(&e))/>
                        <span>{t("al.f.disk_full")}</span>
                    </label>
                    <label class="sv-check">
                        <input type="checkbox" prop:checked=move || form.with(|f| f.rotation) on:change=move |e| form.update(|f| f.rotation = event_target_checked(&e))/>
                        <span>{t("al.f.rotation")}</span>
                    </label>
                    <label class="sv-check">
                        <input type="checkbox" prop:checked=move || form.with(|f| f.limit_reached) on:change=move |e| form.update(|f| f.limit_reached = event_target_checked(&e))/>
                        <span>{t("al.f.limit_reached")}</span>
                    </label>
                    <label class="sv-check">
                        <input type="checkbox" prop:checked=move || form.with(|f| f.restarted) on:change=move |e| form.update(|f| f.restarted = event_target_checked(&e))/>
                        <span>{t("al.f.restarted")}</span>
                    </label>
                    <p class="sv-help" id="sv-alr-pb-help">{t("al.f.problems.help")}</p>
                </fieldset>
                <Show when=move || form.with(|f| f.events)>
                <fieldset class="sv-radios sv-al-set">
                    <legend>{t("al.f.kinds")}</legend>
                    <div class="sv-al-checks">
                        {RULE_KINDS
                            .into_iter()
                            .map(|k| view! {
                                <label class="sv-check sv-check-inline">
                                    <input
                                        type="checkbox"
                                        prop:checked=move || form.with(|f| f.kinds.contains(&k))
                                        on:change=move |e| {
                                            let on = event_target_checked(&e);
                                            form.update(|f| {
                                                f.kinds.retain(|x| *x != k);
                                                if on {
                                                    f.kinds.push(k);
                                                }
                                            })
                                        }
                                    />
                                    <span>{t(kind_key(k))}</span>
                                </label>
                            })
                            .collect_view()}
                    </div>
                    <p class="sv-help">{t("al.f.kinds.help")}</p>
                </fieldset>
                </Show>
                <fieldset class="sv-radios sv-al-set">
                    <legend>{t("al.f.cameras")}</legend>
                    <div class="sv-al-checks">
                        {move || {
                            // a camera deleted since stays in the rule until it is unticked
                            // (a rule left without cameras would mean all of them)
                            let there = cams.get();
                            let gone = missing.get().into_iter().map(|id| (id, format!("#{id}")));
                            there
                                .into_iter()
                                .map(|c| (c.id, c.name))
                                .chain(gone)
                                .map(|(cid, name)| {
                                    view! {
                                        <label class="sv-check sv-check-inline">
                                            <input
                                                type="checkbox"
                                                prop:checked=move || form.with(|f| f.cameras.contains(&cid))
                                                on:change=move |e| {
                                                    let on = event_target_checked(&e);
                                                    form.update(|f| {
                                                        f.cameras.retain(|x| *x != cid);
                                                        if on {
                                                            f.cameras.push(cid);
                                                        }
                                                    })
                                                }
                                            />
                                            <span class="sv-wrap">{name}</span>
                                        </label>
                                    }
                                })
                                .collect_view()
                        }}
                    </div>
                    <p class="sv-help">{t("al.f.cameras.help")}</p>
                </fieldset>
                <Show when=move || form.with(|f| f.events)>
                <fieldset class="sv-radios sv-al-set">
                    <legend>{t("al.f.when")}</legend>
                    <label class="sv-radio">
                        <input type="radio" name="sv-alr-when" prop:checked=move || form.with(|f| !f.scheduled) on:change=move |_| form.update(|f| f.scheduled = false)/>
                        <span>{t("al.always")}</span>
                    </label>
                    <label class="sv-radio">
                        <input type="radio" name="sv-alr-when" prop:checked=move || form.with(|f| f.scheduled) on:change=move |_| form.update(|f| f.scheduled = true)/>
                        <span>{t("al.f.scheduled")}</span>
                    </label>
                    <Show when=move || form.with(|f| f.scheduled)>
                        <div class="sv-al-checks sv-al-days">
                            {names
                                .get_value()
                                .into_iter()
                                .enumerate()
                                .map(|(i, n)| {
                                    let bit = 1u8 << i;
                                    view! {
                                        <label class="sv-check sv-check-inline">
                                            <input
                                                type="checkbox"
                                                prop:checked=move || form.with(|f| f.days & bit != 0)
                                                on:change=move |e| {
                                                    let on = event_target_checked(&e);
                                                    form.update(|f| if on { f.days |= bit } else { f.days &= !bit })
                                                }
                                            />
                                            <span>{n}</span>
                                        </label>
                                    }
                                })
                                .collect_view()}
                        </div>
                        <div class="sv-al-hours">
                            <label class="sv-rec-field">
                                <span>{t("al.f.from")}</span>
                                <input type="time" prop:value=move || form.with(|f| f.from.clone()) on:input=move |e| form.update(|f| f.from = event_target_value(&e))/>
                            </label>
                            <label class="sv-rec-field">
                                <span>{t("al.f.to")}</span>
                                <input type="time" prop:value=move || form.with(|f| f.to.clone()) on:input=move |e| form.update(|f| f.to = event_target_value(&e))/>
                            </label>
                        </div>
                        <p class="sv-help">{t("al.f.hours.help")}</p>
                    </Show>
                </fieldset>
                <div class="sv-fields sv-al-nums">
                    <div class="sv-field">
                        <label for="sv-alr-count">{t("al.f.count")}</label>
                        <div class="sv-num">
                            <input
                                id="sv-alr-count"
                                type="number"
                                min="1"
                                max=ALERT_COUNT_MAX.to_string()
                                inputmode="numeric"
                                prop:value=move || form.with(|f| f.count.clone())
                                on:input=move |e| form.update(|f| f.count = event_target_value(&e))
                            />
                            <span class="sv-unit">{t("al.f.events")}</span>
                        </div>
                    </div>
                    <div class="sv-field">
                        <label for="sv-alr-window">{t("al.f.window")}</label>
                        <div class="sv-num">
                            <input
                                id="sv-alr-window"
                                type="number"
                                min="1"
                                max=ALERT_WINDOW_MAX_S.to_string()
                                inputmode="numeric"
                                disabled=move || form.with(|f| f.count.trim() == "1")
                                prop:value=move || form.with(|f| f.window.clone())
                                on:input=move |e| form.update(|f| f.window = event_target_value(&e))
                            />
                            <span class="sv-unit">{t("al.f.seconds")}</span>
                        </div>
                    </div>
                    <div class="sv-field">
                        <label for="sv-alr-cool">{t("al.f.cooldown")}</label>
                        <div class="sv-num">
                            <input
                                id="sv-alr-cool"
                                type="number"
                                min="0"
                                max=ALERT_COOLDOWN_MAX_S.to_string()
                                inputmode="numeric"
                                prop:value=move || form.with(|f| f.cooldown.clone())
                                on:input=move |e| form.update(|f| f.cooldown = event_target_value(&e))
                            />
                            <span class="sv-unit">{t("al.f.seconds")}</span>
                        </div>
                    </div>
                </div>
                <p class="sv-help">{t("al.f.flood.help")}</p>
                </Show>
                <fieldset class="sv-radios sv-al-set">
                    <legend>{t("al.f.audience")}</legend>
                    <label class="sv-check">
                        <input type="checkbox" prop:checked=move || form.with(|f| f.admins) on:change=move |e| form.update(|f| f.admins = event_target_checked(&e))/>
                        <span>{t("al.aud.admins")}</span>
                    </label>
                    <label class="sv-check">
                        <input type="checkbox" prop:checked=move || form.with(|f| f.everyone) on:change=move |e| form.update(|f| f.everyone = event_target_checked(&e))/>
                        <span>{t("al.aud.everyone")}</span>
                    </label>
                    <div class="sv-field">
                        <label for="sv-alr-users">{t("al.f.users")}</label>
                        <input
                            id="sv-alr-users"
                            type="text"
                            autocomplete="off"
                            prop:value=move || form.with(|f| f.users.clone())
                            on:input=move |e| form.update(|f| f.users = event_target_value(&e))
                        />
                    </div>
                    <div class="sv-field">
                        <label for="sv-alr-groups">{t("al.f.groups")}</label>
                        <input
                            id="sv-alr-groups"
                            type="text"
                            autocomplete="off"
                            prop:value=move || form.with(|f| f.groups.clone())
                            on:input=move |e| form.update(|f| f.groups = event_target_value(&e))
                        />
                    </div>
                    <p class="sv-help">{t("al.f.audience.help")}</p>
                </fieldset>
                <fieldset class="sv-radios sv-al-set">
                    <legend>{t("al.f.how")}</legend>
                    <label class="sv-check">
                        <input type="checkbox" prop:checked=move || form.with(|f| f.push) on:change=move |e| form.update(|f| f.push = event_target_checked(&e))/>
                        <span>{t("al.push")}</span>
                    </label>
                    <label class="sv-check">
                        <input type="checkbox" prop:checked=move || form.with(|f| f.notify) on:change=move |e| form.update(|f| f.notify = event_target_checked(&e))/>
                        <span>{t("al.notify")}</span>
                    </label>
                    <p class="sv-help">{t("al.f.notify.help")}</p>
                </fieldset>
                {move || form_err.get().map(|k| view! { <p class="sv-form-error" role="alert">{t(k)}</p> })}
                {move || save_err.get().map(|e| err_note(&e, None))}
                <div class="sv-foot">
                    <button type="button" class="sv-button sv-ghost" on:click=move |_| close()>{t("cancel")}</button>
                    <button type="submit" class="sv-button sv-primary" disabled=move || busy.get()>
                        {move || if busy.get() { t("saving") } else { t("save") }}
                    </button>
                </div>
            </form>
        </dialog>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snooze(id: u64, camera: Option<u64>, until: u64) -> Snooze {
        Snooze { id, user: "u".into(), camera_id: camera, until_ms: until, everyone: false, created_ms: 0 }
    }

    fn rec(id: u64) -> AlertRecord {
        AlertRecord { id, camera_id: 1, camera: "c".into(), at_ms: id, start_ms: id, link: String::new(), ..Default::default() }
    }

    #[test]
    fn snooze_in_force() {
        let v = vec![snooze(1, Some(2), 500), snooze(2, None, 300), snooze(3, Some(3), 900), snooze(4, Some(2), 50)];
        assert_eq!(active_for(&v, Some(2), 100).map(|s| s.id), Some(1));
        assert_eq!(active_for(&v, Some(2), 400).map(|s| s.id), Some(1));
        assert_eq!(active_for(&v, Some(5), 100).map(|s| s.id), Some(2));
        assert_eq!(active_for(&v, Some(5), 300), None);
        // the control of every camera only knows the snooze of every camera
        assert_eq!(active_for(&v, None, 100).map(|s| s.id), Some(2));
        assert_eq!(active_for(&v, None, 400), None);
    }

    #[test]
    fn history_pages() {
        assert_eq!(history_path(None, None), "/alerts/history?limit=30");
        assert_eq!(history_path(Some(77), Some(2)), "/alerts/history?limit=30&before=77&camera=2");
        let mut v = vec![rec(5), rec(4)];
        let mut changed = rec(5);
        changed.state = AlertState::Sent;
        merge_top(&mut v, vec![rec(7), rec(6), changed]);
        assert_eq!(v.iter().map(|a| a.id).collect::<Vec<_>>(), vec![7, 6, 5, 4]);
        assert_eq!(v[2].state, AlertState::Sent);
        append(&mut v, vec![rec(4), rec(3)]);
        assert_eq!(v.iter().map(|a| a.id).collect::<Vec<_>>(), vec![7, 6, 5, 4, 3]);
        assert!(joins(&v, &[rec(8), rec(7)]) && !joins(&v, &[rec(40), rec(39)]) && !joins(&[], &[rec(1)]) && !joins(&v, &[]));
    }

    #[test]
    fn rule_form_round_trip_and_checks() {
        let mut f = RuleForm::fresh();
        assert_eq!(f.input(), Err("al.err.name"));
        f.name = "  Night  ".into();
        let i = f.input().unwrap();
        assert_eq!(i.name, "Night");
        assert!(i.audience.admins && i.push && !i.notify && i.schedule.is_none());
        assert_eq!((i.count, i.cooldown_s), (1, 60));
        f.scheduled = true;
        f.days = 0;
        assert_eq!(f.input(), Err("al.err.days"));
        f.days = 0b001_1111;
        f.from = "22:00".into();
        f.to = "06:30".into();
        assert_eq!(f.input().unwrap().schedule, Some(AlertSchedule { days: 0x1f, from_min: 1320, to_min: 390 }));
        f.from = "x".into();
        assert_eq!(f.input(), Err("al.err.time"));
        f.from = "22:00".into();
        f.count = "3".into();
        f.window = "0".into();
        assert_eq!(f.input(), Err("al.err.window"));
        f.window = "20".into();
        f.count = "101".into();
        assert_eq!(f.input(), Err("al.err.count"));
        f.count = "3".into();
        f.cooldown = "90000".into();
        assert_eq!(f.input(), Err("al.err.cooldown"));
        f.cooldown = "120".into();
        f.admins = false;
        assert_eq!(f.input(), Err("al.err.audience"));
        f.users = "anna, bob;anna\n".into();
        f.kinds = vec![EventKind::Io, EventKind::Motion];
        f.cameras = vec![3, 1, 3];
        let i = f.input().unwrap();
        assert_eq!(i.audience.users, vec!["anna", "bob"]);
        assert_eq!(i.kinds, vec![EventKind::Motion, EventKind::Io]);
        assert_eq!(i.cameras, vec![1, 3]);
        assert_eq!((i.count, i.window_s, i.cooldown_s), (3, 20, 120));
        // back to the form and out again: the same rule
        assert_eq!(RuleForm::of(&i).input().unwrap(), i);
        // neither push nor other targets: refused (the server wants one of them)
        f.users.clear();
        f.push = false;
        assert_eq!(f.input(), Err("al.err.how"));
        f.notify = true;
        assert!(f.input().is_ok(), "the other targets only");
        // camera problems only
        f.events = false;
        assert_eq!(f.input(), Err("al.err.what"));
        f.offline = true;
        f.offline_min = "0".into();
        assert_eq!(f.input(), Err("al.err.offline_min"));
        f.offline_min = "15".into();
        f.disk_full = true;
        let i = f.input().unwrap();
        assert_eq!((i.events, i.problems.clone(), i.offline_min), (false, vec![AlertProblem::Offline, AlertProblem::DiskFull], 15));
        assert_eq!(RuleForm::of(&i).input().unwrap(), i);
        // the space problems alone are enough
        let mut g = RuleForm { offline: false, disk_full: false, rotation: true, limit_reached: true, ..f.clone() };
        assert_eq!(g.input().unwrap().problems, vec![AlertProblem::Rotation, AlertProblem::LimitReached]);
        g.limit_reached = false;
        let back = RuleForm::of(&g.input().unwrap());
        assert_eq!((back.offline, back.disk_full, back.rotation, back.limit_reached), (false, false, true, false));
        // the restart alone is enough, and reads back
        let r = RuleForm { rotation: false, restarted: true, ..g.clone() };
        assert_eq!(r.input().unwrap().problems, vec![AlertProblem::CameraRestarted]);
        assert!(RuleForm::of(&r.input().unwrap()).restarted);
    }

    #[test]
    fn small_texts() {
        assert_eq!(min_text(0), "00:00");
        assert_eq!(min_text(1439), "23:59");
        assert_eq!(split_list(" , ;"), Vec::<String>::new());
        assert_eq!(state_of(AlertState::Sent).1, "sv-al-st-sent");
    }
}
