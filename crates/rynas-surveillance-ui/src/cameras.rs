//! The Cameras section (`/surveillance/cameras`): the list with each camera's health colour
//! and event state, the empty state, and the routes to the add wizard (`…/cameras/add`) and a
//! camera's page (`…/cameras/<id>`). Shared pieces of the section's views live here too:
//! the health badge, the error note, polling and the names of drivers and event kinds.

use std::collections::HashMap;
use std::time::Duration;

use leptos::prelude::*;
use rynas_api_types::surveillance::{
    CameraErrorCode, CameraHealth, CameraList, CameraState, EventDriver, EventKind, EventSourceChoice, HealthLevel, HealthList, ManualRecordInput,
    ManualRecording, RecorderState, RecordingNow,
};
// V3: the smart list of manual recording
use rynas_api_types::surveillance::{MANUAL_MAX_S, MANUAL_RECENT_MAX, ManualChoice, ManualState};

use crate::api;
use crate::i18n::{ago, hm, secs_until, t, tf, unit, when};

/// Where the list is.
pub const LIST: &str = "/surveillance/cameras";

/// What the Cameras section shows for a page address.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Route {
    List,
    Add,
    Camera(u64),
}

impl Route {
    pub fn of_path(path: &str) -> Route {
        let path = path.split(['?', '#']).next().unwrap_or(path);
        let rest = path.strip_prefix(LIST).unwrap_or("").trim_matches('/');
        match rest {
            "" => Route::List,
            "add" => Route::Add,
            r => r.split('/').next().and_then(|id| id.parse().ok()).map(Route::Camera).unwrap_or(Route::List),
        }
    }
}

/// The address of camera `id`'s page.
pub fn camera_href(id: u64) -> String {
    format!("{LIST}/{id}")
}

#[component]
pub fn CamerasSection() -> impl IntoView {
    let route = Memo::new(move |_| Route::of_path(&crate::page_path().get()));
    move || match route.get() {
        Route::List => view! { <CameraListView/> }.into_any(),
        Route::Add => view! { <crate::wizard::AddWizard/> }.into_any(),
        Route::Camera(id) => view! { <crate::camera_page::CameraPage id=id/> }.into_any(),
    }
}

// --- shared pieces ------------------------------------------------------------------------------

/// A link inside Surveillance that does not load the page again.
pub fn link(href: String, class: &'static str, text: impl IntoView + 'static) -> impl IntoView {
    let to = href.clone();
    view! {
        <a
            class=class
            href=href
            on:click=move |ev: leptos::ev::MouseEvent| {
                if !(ev.ctrl_key() || ev.meta_key() || ev.shift_key()) {
                    ev.prevent_default();
                    crate::navigate(&to);
                }
            }
        >
            {text}
        </a>
    }
}

/// Calls `tick` every `every` while the tab is visible, until the view goes away.
pub fn poll(every: Duration, tick: impl Fn() + 'static) {
    let visible = || web_sys::window().and_then(|w| w.document()).map(|d| d.visibility_state() == web_sys::VisibilityState::Visible).unwrap_or(true);
    if let Ok(h) = set_interval_with_handle(
        move || {
            if visible() {
                tick()
            }
        },
        every,
    ) {
        on_cleanup(move || h.clear());
    }
}

/// The health colour as a badge: shape, word and colour (never colour alone).
pub fn health_badge(level: HealthLevel) -> impl IntoView {
    let (class, mark, key) = match level {
        HealthLevel::Off => ("sv-health sv-h-off", "○", "health.off"),
        HealthLevel::Ok => ("sv-health sv-h-ok", "●", "health.ok"),
        HealthLevel::Warning => ("sv-health sv-h-warn", "▲", "health.warning"),
        HealthLevel::Error => ("sv-health sv-h-err", "✕", "health.error"),
    };
    view! {
        <span class=class>
            <span class="sv-health-mark" aria-hidden="true">{mark}</span>
            {t(key)}
        </span>
    }
}

/// How long after adding a camera a missing password counts as "not delivered yet": the plugin
/// may try the camera a moment before rynasd hands it the credentials.
pub const SETTLE_MS: f64 = 15_000.0;

/// The camera has no first result yet (or is waiting for the credentials just saved): shown as
/// neutral "Connecting", never as an error.
pub fn settling(h: &CameraHealth, settle_until: f64) -> bool {
    if h.connected || h.state == CameraState::Disabled {
        return false;
    }
    match &h.last_error {
        None => true,
        Some(e) => e.code == CameraErrorCode::NoCredentials && js_sys::Date::now() < settle_until,
    }
}

/// The health badge, or a neutral "Connecting…" while [`settling`].
pub fn health_view(h: &CameraHealth, settle_until: f64) -> AnyView {
    if settling(h, settle_until) { connecting_badge() } else { health_badge(h.level).into_any() }
}

/// The neutral "Connecting…" badge of a camera with no first result yet.
pub fn connecting_badge() -> AnyView {
    view! {
        <span class="sv-health sv-h-off">
            <span class="sv-health-mark" aria-hidden="true">"◌"</span>
            {t("health.connecting")}
        </span>
    }
    .into_any()
}

/// The server's own English detail, folded away under "Technical details": the translated
/// text above it is what people read.
pub fn tech_details(detail: String) -> Option<AnyView> {
    (!detail.trim().is_empty()).then(|| {
        view! {
            <details class="sv-tech">
                <summary>{t("tech.details")}</summary>
                <p class="sv-detail" lang="en">{detail}</p>
            </details>
        }
        .into_any()
    })
}

/// A failed request: the translated text, the server's English detail folded away, and Try again.
pub fn err_note(e: &api::Err, retry: Option<Callback<()>>) -> AnyView {
    view! {
        <div class="sv-error" role="alert">
            <p class="sv-error-text">{t(e.key())}</p>
            {tech_details(e.message.clone())}
            {retry.map(|r| view! { <button type="button" class="sv-button" on:click=move |_| r.run(())>{t("retry")}</button> })}
        </div>
    }
    .into_any()
}

/// A loading line inside the card it stands for.
pub fn loading() -> AnyView {
    view! { <p class="sv-note sv-loading" role="status">{t("loading")}</p> }.into_any()
}

pub fn state_key(s: CameraState) -> &'static str {
    match s {
        CameraState::Disabled => "state.disabled",
        CameraState::Connecting => "state.connecting",
        CameraState::Online => "state.online",
        CameraState::Offline => "state.offline",
    }
}

pub fn driver_key(d: EventDriver) -> &'static str {
    match d {
        EventDriver::Auto => "drv.auto",
        EventDriver::Isapi => "drv.isapi",
        EventDriver::OnvifPull => "drv.onvif_pull",
        EventDriver::OnvifPush => "drv.onvif_push",
        EventDriver::HttpPush => "drv.http_push",
        EventDriver::FoscamPoll => "drv.foscam_poll",
        EventDriver::NasMotion => "drv.nas_motion",
        EventDriver::None => "drv.none",
    }
}

pub fn choice_key(c: EventSourceChoice) -> &'static str {
    match c {
        EventSourceChoice::Auto => "src.auto",
        EventSourceChoice::VendorStream => "src.vendor_stream",
        EventSourceChoice::OnvifPullpoint => "src.onvif_pullpoint",
        EventSourceChoice::Push => "src.push",
        EventSourceChoice::Polling => "src.polling",
        EventSourceChoice::NasMotion => "src.nas_motion",
        EventSourceChoice::None => "src.none",
    }
}

pub fn kind_key(k: EventKind) -> &'static str {
    match k {
        EventKind::Motion => "kind.motion",
        EventKind::Pir => "kind.pir",
        EventKind::Line => "kind.line",
        EventKind::Field => "kind.field",
        EventKind::Tamper => "kind.tamper",
        EventKind::Io => "kind.io",
        EventKind::VideoLoss => "kind.video_loss",
        EventKind::Manual => "kind.manual",
        EventKind::Other => "kind.other",
    }
}

pub fn cam_err_key(c: CameraErrorCode) -> &'static str {
    match c {
        CameraErrorCode::Unreachable => "camerr.unreachable",
        CameraErrorCode::Timeout => "camerr.timeout",
        CameraErrorCode::BadCredentials => "camerr.bad_credentials",
        CameraErrorCode::LockedOut => "camerr.locked_out",
        CameraErrorCode::CertificateChanged => "camerr.certificate_changed",
        CameraErrorCode::NoCredentials => "camerr.no_credentials",
        CameraErrorCode::Unsupported => "camerr.unsupported",
        CameraErrorCode::Protocol => "camerr.protocol",
        CameraErrorCode::NoStorage => "camerr.no_storage",
        CameraErrorCode::StreamFailed => "camerr.stream_failed",
        CameraErrorCode::DiskFull => "camerr.disk_full",
        CameraErrorCode::LimitReached => "camerr.limit_reached",
    }
}

/// An event within this counts as "events arriving".
const RECENT_MS: f64 = 3_600_000.0;

/// The one-line event state of a camera ("Events arriving · last event 5 minutes ago").
pub fn events_line(enabled: bool, h: Option<&CameraHealth>, settle_until: f64) -> String {
    if !enabled {
        return t("cams.events.disabled").to_string();
    }
    let Some(h) = h else { return String::new() };
    if settling(h, settle_until) {
        return t("cams.events.connecting").to_string();
    }
    // "arriving" only once events did arrive lately; a live source without them is listening
    let recent = h.last_event_ms.is_some_and(|ms| js_sys::Date::now() - (ms as f64) < RECENT_MS);
    let first = match (h.events_arriving, recent) {
        (true, true) => t("cams.events.arriving"),
        (true, false) => t("cams.events.listening"),
        (false, _) => t("cams.events.not_arriving"),
    };
    let last = match h.last_event_ms {
        Some(ms) => tf("cams.events.last", &[("time", &ago(ms))]),
        None => t("cams.events.none_yet").to_string(),
    };
    tf("cams.events.join", &[("a", first), ("b", &last)])
}

// --- the list -----------------------------------------------------------------------------------

/// One row as shown: drawn again only when something in it changed.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Row {
    id: u64,
    name: String,
    what: String,
    level: HealthLevel,
    /// No first result yet: a neutral badge instead of the level.
    connecting: bool,
    state: &'static str,
    events: String,
    last_title: Option<String>,
    /// V2: the user may watch it (and so record by hand).
    live: bool,
    /// V2: recording now (`true`: by hand).
    rec: Option<bool>,
    /// V2: why it cannot record.
    rec_err: Option<CameraErrorCode>,
}

#[component]
fn CameraListView() -> impl IntoView {
    let admin = RwSignal::new(false);
    leptos::task::spawn_local(async move {
        if let Ok((_, a)) = api::session(false).await {
            // the list may be gone already (left for another section)
            admin.try_set(a);
        }
    });
    let list: RwSignal<Option<Result<CameraList, api::Err>>> = RwSignal::new(None);
    let health: RwSignal<HashMap<u64, CameraHealth>> = RwSignal::new(HashMap::new());
    let load = move |quiet: bool| {
        if !quiet {
            list.set(None);
        }
        leptos::task::spawn_local(async move {
            let r = api::sv_get::<CameraList>("/cameras").await;
            // a poll that fails keeps what is shown, unless nothing is
            // try_: the list may be gone already (left for another section)
            if list.try_with_untracked(|l| (r.is_ok() || !quiet || !matches!(l, Some(Ok(_)))) && l.as_ref() != Some(&r)) == Some(true) {
                list.try_set(Some(r));
            }
            if let Ok(h) = api::sv_get::<HealthList>("/status/cameras").await {
                let m: HashMap<u64, CameraHealth> = h.cameras.into_iter().map(|c| (c.camera_id, c)).collect();
                if health.try_with_untracked(|old| *old != m) == Some(true) {
                    health.try_set(m);
                }
            }
        });
    };
    load(false);
    poll(Duration::from_secs(10), move || load(true));
    // whose manual-recording durations are open
    let rec_open: RwSignal<Option<u64>> = RwSignal::new(None);
    let rows = Memo::new(move |_| {
        let Some(Ok(l)) = list.get() else { return Vec::new() };
        let hs = health.get();
        l.cameras
            .iter()
            .map(|c| {
                let h = hs.get(&c.id);
                let what = [c.vendor.as_str(), c.model.as_str()].into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join(" ");
                Row {
                    id: c.id,
                    name: c.name.clone(),
                    what,
                    level: h.map(|h| h.level).unwrap_or(c.level),
                    connecting: h.is_some_and(|h| settling(h, 0.0)),
                    state: state_key(h.map(|h| h.state).unwrap_or(c.state)),
                    events: events_line(c.enabled, h, 0.0),
                    last_title: h.and_then(|h| h.last_event_ms).map(when),
                    live: c.rights.live && c.enabled,
                    rec: h.and_then(|h| recording_now(&h.recording)),
                    rec_err: h.and_then(|h| h.recording.error.as_ref()).map(|e| e.code),
                }
            })
            .collect::<Vec<_>>()
    });
    let ids = Memo::new(move |_| rows.with(|r| r.iter().map(|r| r.id).collect::<Vec<_>>()));
    let reload = Callback::new(move |_| load(true));
    view! {
        <div class="sv-head">
            <p class="sv-lead">{t("cams.lead")}</p>
            <Show when=move || admin.get()>
                <button type="button" class="sv-button sv-primary" on:click=move |_| crate::navigate(&format!("{LIST}/add"))>
                    {t("cams.add")}
                </button>
            </Show>
        </div>
        <crate::storage::StorageNotice show=Signal::derive(move || admin.get() && matches!(list.get(), Some(Ok(l)) if !l.cameras.is_empty()))/>
        {move || match list.get() {
            None => loading(),
            Some(Err(e)) => err_note(&e, Some(Callback::new(move |_| load(false)))),
            Some(Ok(l)) if l.cameras.is_empty() => view! {
                <div class="sv-empty">
                    <p class="sv-empty-title">{t("empty.title")}</p>
                    <p class="sv-empty-text">{move || if admin.get() { t("cams.empty.admin") } else { t("cams.empty.user") }}</p>
                </div>
            }
            .into_any(),
            Some(Ok(_)) => view! {
                <ul class="sv-cams">
                    <For each=move || ids.get() key=|id| *id let:id>
                        <CameraRow id=id rows=rows health=health rec_open=rec_open on_done=reload/>
                    </For>
                </ul>
            }
            .into_any(),
        }}
    }
}

/// One camera of the list. Its Record control stays while the texts follow the polls: a length
/// being typed is not lost when "5 minutes ago" becomes "6 minutes ago".
#[component]
fn CameraRow(id: u64, rows: Memo<Vec<Row>>, health: RwSignal<HashMap<u64, CameraHealth>>, rec_open: RwSignal<Option<u64>>, on_done: Callback<()>) -> impl IntoView {
    let row = Memo::new(move |_| rows.with(|rs| rs.iter().find(|r| r.id == id).cloned()));
    let name = Memo::new(move |_| row.with(|r| r.as_ref().map(|r| r.name.clone()).unwrap_or_default()));
    let live = Memo::new(move |_| row.with(|r| r.as_ref().is_some_and(|r| r.live)));
    let manual = Signal::derive(move || health.with(|m| m.get(&id).and_then(|h| h.recording.manual.clone())));
    view! {
        <li class="sv-cam">
            <div class="sv-cam-top">
                {move || link(camera_href(id), "sv-cam-name", name.get())}
                {move || row.get().map(|r| view! {
                    <span class="sv-cam-badges">
                        {r.rec.map(recording_badge)}
                        {if r.connecting { connecting_badge() } else { health_badge(r.level).into_any() }}
                    </span>
                })}
            </div>
            {move || row.get().map(|r| view! {
                <p class="sv-cam-meta">
                    {(!r.what.is_empty()).then(|| view! { <span>{r.what.clone()}</span> })}
                    <span>{t(r.state)}</span>
                </p>
                <p class="sv-cam-events" title=r.last_title.clone()>{r.events.clone()}</p>
                {r.rec_err.map(|c| view! { <p class="sv-warn-text sv-cam-rec-err" role="note"><span aria-hidden="true">"▲ "</span>{t(cam_err_key(c))}</p> })}
            })}
            <Show when=move || live.get()>
                <RecordControl id=id manual=manual open=rec_open on_done=on_done/>
            </Show>
        </li>
    }
}

// --- V2: recording state and manual recording (work package U) ----------------------------------

/// The recorder records now (`Some`; `true`: a manual recording runs).
pub fn recording_now(r: &RecordingNow) -> Option<bool> {
    if r.manual.is_some() {
        return Some(true);
    }
    matches!(r.state, RecorderState::Recording | RecorderState::PostRoll).then_some(false)
}

/// The red "Recording" badge (word and dot, never colour alone).
pub fn recording_badge(manual: bool) -> AnyView {
    view! {
        <span class="sv-rec-badge">
            <span class="sv-rec-dot" aria-hidden="true">"●"</span>
            {if manual { t("rec.badge.manual") } else { t("rec.badge") }}
        </span>
    }
    .into_any()
}

/// The durations offered for a manual recording, seconds; 0: until stopped (D-SV-MANUAL).
pub const REC_CHOICES: [u32; 6] = [1800, 3600, 7200, 14_400, 28_800, 0];
/// Extend adds this much, seconds.
pub const REC_EXTEND_S: u64 = 1800;
/// The choices, the last one used first.
pub fn rec_choices(last: Option<u32>) -> Vec<u32> {
    let mut v = REC_CHOICES.to_vec();
    if let Some(i) = last.and_then(|l| v.iter().position(|c| *c == l)) {
        let c = v.remove(i);
        v.insert(0, c);
    }
    v
}

// --- V3: the smart list of manual recording (work package U) ------------------------------------

/// One entry of the Record list: a choice taken at once, or a small form.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecItem {
    Pick(ManualChoice),
    /// "Until…": a time of day (today, or tomorrow when already past).
    UntilForm,
    /// "Custom…": a number of minutes or hours.
    CustomForm,
}

/// The Record list (D-SV-MANUAL smart list): the user's most used choices on this camera first
/// ([`ManualState::recent`]), then 30 min, 1 h, 2 h, 4 h, 8 h, "Until…", "Custom…" and "Until I
/// stop", nothing twice.
pub fn rec_list(recent: &[ManualChoice]) -> Vec<RecItem> {
    let fixed = REC_CHOICES.iter().filter(|s| **s > 0).map(|s| ManualChoice::For { duration_s: *s });
    let recent = recent.iter().copied().filter(|c| *c != ManualChoice::For { duration_s: 0 }).take(MANUAL_RECENT_MAX);
    let mut picks: Vec<ManualChoice> = Vec::new();
    for c in recent.chain(fixed) {
        if !picks.contains(&c) {
            picks.push(c);
        }
    }
    let open_shown = picks.contains(&ManualChoice::Open);
    let mut v: Vec<RecItem> = picks.into_iter().map(RecItem::Pick).collect();
    v.push(RecItem::UntilForm);
    v.push(RecItem::CustomForm);
    if !open_shown {
        v.push(RecItem::Pick(ManualChoice::Open));
    }
    v
}

/// The next time `minute` (after midnight, local time) comes: Unix ms, and whether it is
/// tomorrow.
pub fn next_until(minute: u16) -> (u64, bool) {
    let d = js_sys::Date::new_0();
    let now = d.get_time();
    d.set_hours(u32::from(minute / 60));
    d.set_minutes(u32::from(minute % 60));
    d.set_seconds(0);
    d.set_milliseconds(0);
    let tomorrow = d.get_time() <= now;
    if tomorrow {
        d.set_date(d.get_date() + 1);
    }
    (d.get_time() as u64, tomorrow)
}

/// A length as the list shows it ("30 min", "2 hr", "90 min").
fn length_text(s: u32) -> String {
    if s >= 3600 && s.is_multiple_of(3600) { unit(f64::from(s / 3600), "hour") } else { unit((f64::from(s) / 60.0).round(), "minute") }
}

/// The words of a choice ("1 hr", "Until 07:00 tomorrow", "Until I stop").
pub fn choice_text(c: ManualChoice) -> String {
    match c {
        ManualChoice::For { duration_s } => length_text(duration_s),
        ManualChoice::Until { minute } => {
            let (ms, tomorrow) = next_until(minute);
            tf(if tomorrow { "rec.until_tomorrow" } else { "rec.until_at" }, &[("time", &hm(ms))])
        }
        ManualChoice::Open => t("rec.until_stop").to_string(),
    }
}

/// What a choice asks the server for (the time itself; `choice` is set by the caller).
pub fn rec_input(c: ManualChoice) -> ManualRecordInput {
    match c {
        ManualChoice::For { duration_s } => ManualRecordInput { duration_s: Some(duration_s), until_ms: None, choice: None },
        ManualChoice::Until { minute } => ManualRecordInput { duration_s: None, until_ms: Some(next_until(minute).0), choice: None },
        ManualChoice::Open => ManualRecordInput::default(),
    }
}

/// "07:30" (a time field's value) → minutes after midnight.
pub fn parse_hm(s: &str) -> Option<u16> {
    let (h, m) = s.trim().split_once(':')?;
    let (h, m): (u16, u16) = (h.parse().ok()?, m.get(..2).unwrap_or(m).parse().ok()?);
    (h < 24 && m < 60).then_some(h * 60 + m)
}

/// A custom length in seconds, or the i18n key of what is wrong with it.
pub fn custom_secs(n: &str, hours: bool) -> Result<u32, &'static str> {
    let n: f64 = n.trim().replace(',', ".").parse().map_err(|_| "rec.err.number")?;
    let s = (n * if hours { 3600.0 } else { 60.0 }).round();
    if !(60.0..=f64::from(u32::MAX)).contains(&s) {
        return Err("rec.err.number");
    }
    if s > f64::from(MANUAL_MAX_S) {
        return Err("rec.err.too_long");
    }
    Ok(s as u32)
}

/// Time left as a clock that moves each second ("1:05:09", "4:59").
pub fn countdown(secs: u64) -> String {
    let (h, m, s) = (secs / 3600, secs / 60 % 60, secs % 60);
    if h > 0 { format!("{h}:{m:02}:{s:02}") } else { format!("{m}:{s:02}") }
}

/// The time field's first value: the next full hour.
fn default_until() -> String {
    format!("{:02}:00", (js_sys::Date::new_0().get_hours() + 1) % 24)
}

/// What a failed record request says (409: the camera cannot record now).
fn rec_err_text(e: &api::Err) -> &'static str {
    if e.status == 409 { t("rec.err.cannot") } else { t(e.key()) }
}

/// The Record button with its smart list (V3: the user's most used choices first, then the
/// fixed lengths, "Until…", "Custom…", "Until I stop"), or the running manual recording with
/// who started it, its time left ticking each second, Extend (+30 min or a new end from the
/// same list) and Stop (`cameras/{id}/record`). `manual` is the state from the camera's status
/// (a recording started in the app shows the same way); `open` says whose list is open (one at
/// a time on a page).
#[component]
pub fn RecordControl(id: u64, #[prop(into)] manual: Signal<Option<ManualRecording>>, open: RwSignal<Option<u64>>, #[prop(into)] on_done: Callback<()>) -> impl IntoView {
    // the answer of the last action, until the status shows a change
    let local: RwSignal<Option<Option<ManualRecording>>> = RwSignal::new(None);
    Effect::new(move |prev: Option<Option<ManualRecording>>| {
        let m = manual.get();
        if prev.is_some_and(|p| p != m) {
            local.set(None);
        }
        m
    });
    let cur = Memo::new(move |_| local.get().unwrap_or_else(|| manual.get()));
    let running = Memo::new(move |_| cur.with(Option::is_some));
    let busy = RwSignal::new(false);
    let err: RwSignal<Option<api::Err>> = RwSignal::new(None);
    // the user's remembered choices on this camera (V3)
    let recent: RwSignal<Vec<ManualChoice>> = RwSignal::new(Vec::new());
    let load_recent = move || {
        leptos::task::spawn_local(async move {
            if let Ok(s) = api::sv_get::<ManualState>(&format!("/cameras/{id}/record")).await {
                recent.try_set(s.recent);
            }
        })
    };
    load_recent();
    // the open form of the list ("Until…", "Custom…") and its values
    let form: RwSignal<Option<RecItem>> = RwSignal::new(None);
    let form_err: RwSignal<Option<&'static str>> = RwSignal::new(None);
    let until_val = RwSignal::new(default_until());
    let custom_n = RwSignal::new("45".to_string());
    let custom_hours = RwSignal::new(false);
    // the time left moves on each second while a timed recording runs (no request)
    let tick = RwSignal::new(0u32);
    poll(Duration::from_secs(1), move || {
        if cur.with_untracked(|m| m.as_ref().is_some_and(|m| m.until_ms.is_some())) {
            tick.update(|t| *t += 1);
        }
    });
    let is_open = Memo::new(move |_| open.get() == Some(id));
    let toggle = move || {
        form.set(None);
        form_err.set(None);
        open.update(|o| *o = if *o == Some(id) { None } else { Some(id) });
    };
    let run = move |method: &'static str, input: Option<ManualRecordInput>| {
        if busy.get_untracked() {
            return;
        }
        busy.set(true);
        err.set(None);
        form_err.set(None);
        leptos::task::spawn_local(async move {
            let url = format!("{}/cameras/{id}/record", api::BASE);
            let r = match input {
                None if method == "DELETE" => api::send_empty("DELETE", &url).await.map(|_| None),
                i => api::send::<_, ManualRecording>(method, &url, i.as_ref()).await.map(Some),
            };
            match r {
                Ok(m) => {
                    local.try_set(Some(m));
                    form.try_set(None);
                    open.try_update(|o| {
                        if *o == Some(id) {
                            *o = None;
                        }
                    });
                    if method == "POST" {
                        load_recent();
                    }
                    // the page may be gone
                    on_done.try_run(());
                }
                Err(e) => {
                    err.try_set(Some(e));
                }
            }
            busy.try_set(false);
        });
    };
    // a start remembers the choice; an extension (a new end) does not
    let pick = move |c: ManualChoice, extend: bool| {
        let mut i = rec_input(c);
        if !extend {
            i.choice = Some(c);
        }
        run(if extend { "PUT" } else { "POST" }, Some(i));
    };
    let go_key = move |extend: bool| if extend { t("rec.apply") } else { t("rec.go") };
    let menu = move |extend: bool| {
        let ask = if extend { t("rec.new_end") } else { t("rec.for_how_long") };
        view! {
            <div class="sv-rec-menu" role="group" aria-label=ask>
                <span class="sv-rec-ask">{ask}</span>
                {move || {
                    rec_list(&recent.get())
                        .into_iter()
                        .map(|item| match item {
                            RecItem::Pick(c) => view! {
                                <button type="button" class="sv-button sv-small sv-rec-choice" disabled=move || busy.get() on:click=move |_| pick(c, extend)>
                                    {choice_text(c)}
                                </button>
                            }
                            .into_any(),
                            f => view! {
                                <button
                                    type="button"
                                    class="sv-button sv-small sv-rec-choice"
                                    aria-expanded=move || (form.get() == Some(f)).to_string()
                                    on:click=move |_| {
                                        form_err.set(None);
                                        form.update(|o| *o = if *o == Some(f) { None } else { Some(f) });
                                    }
                                >
                                    {if f == RecItem::UntilForm { t("rec.until_pick") } else { t("rec.custom") }}
                                </button>
                            }
                            .into_any(),
                        })
                        .collect_view()
                }}
                {move || match form.get() {
                    Some(RecItem::UntilForm) => Some(view! {
                        <div class="sv-rec-form">
                            <label class="sv-rec-field">
                                <span>{t("rec.time")}</span>
                                <input type="time" prop:value=move || until_val.get() on:input=move |e| until_val.set(event_target_value(&e))/>
                            </label>
                            <button type="button" class="sv-button sv-small sv-primary" disabled=move || busy.get() on:click=move |_| {
                                match parse_hm(&until_val.get_untracked()) {
                                    Some(minute) => pick(ManualChoice::Until { minute }, extend),
                                    None => form_err.set(Some("rec.err.time")),
                                }
                            }>{go_key(extend)}</button>
                        </div>
                    }
                    .into_any()),
                    Some(RecItem::CustomForm) => Some(view! {
                        <div class="sv-rec-form">
                            <label class="sv-rec-field">
                                <span>{t("rec.amount")}</span>
                                <input type="number" min="1" step="1" inputmode="decimal" prop:value=move || custom_n.get() on:input=move |e| custom_n.set(event_target_value(&e))/>
                            </label>
                            <select class="sv-rec-unit" aria-label=t("rec.unit") on:change=move |e| custom_hours.set(event_target_value(&e) == "h")>
                                <option value="m" selected=move || !custom_hours.get()>{t("rec.minutes")}</option>
                                <option value="h" selected=move || custom_hours.get()>{t("rec.hours")}</option>
                            </select>
                            <button type="button" class="sv-button sv-small sv-primary" disabled=move || busy.get() on:click=move |_| {
                                match custom_secs(&custom_n.get_untracked(), custom_hours.get_untracked()) {
                                    Ok(duration_s) => pick(ManualChoice::For { duration_s }, extend),
                                    Err(k) => form_err.set(Some(k)),
                                }
                            }>{go_key(extend)}</button>
                        </div>
                    }
                    .into_any()),
                    _ => None,
                }}
                {move || form_err.get().map(|k| view! { <p class="sv-form-error" role="alert">{t(k)}</p> })}
            </div>
        }
    };
    view! {
        <div class="sv-rec">
            {move || {
                if running.get() {
                    view! {
                        <div class="sv-rec-run">
                            <p class="sv-rec-line">
                                <span class="sv-rec-dot" aria-hidden="true">"●"</span>
                                {move || cur.with(|m| m.as_ref().map(|m| tf("rec.manual_running", &[("user", &m.by_user)])))}
                                " · "
                                <span class="sv-rec-left">
                                    {move || {
                                        tick.track();
                                        cur.with(|m| match m.as_ref().and_then(|m| m.until_ms) {
                                            Some(u) => tf("rec.left", &[("time", &countdown(secs_until(u)))]),
                                            None => t("rec.until_stopped").to_string(),
                                        })
                                    }}
                                </span>
                            </p>
                            <div class="sv-rec-actions">
                                {move || cur.with(|m| m.as_ref().and_then(|m| m.until_ms)).map(|u| view! {
                                    <button type="button" class="sv-button sv-small" disabled=move || busy.get() on:click=move |_| {
                                        let base = u.max(js_sys::Date::now() as u64);
                                        run("PUT", Some(ManualRecordInput { duration_s: None, until_ms: Some(base + REC_EXTEND_S * 1000), choice: None }));
                                    }>{t("rec.extend")}</button>
                                })}
                                <button type="button" class="sv-button sv-small" aria-expanded=move || is_open.get().to_string() on:click=move |_| toggle()>
                                    {t("rec.change_end")}
                                </button>
                                <button type="button" class="sv-button sv-small sv-danger" disabled=move || busy.get() on:click=move |_| run("DELETE", None)>
                                    {t("rec.stop")}
                                </button>
                            </div>
                            <Show when=move || is_open.get()>{menu(true)}</Show>
                        </div>
                    }
                    .into_any()
                } else {
                    view! {
                        <div class="sv-rec-idle">
                            <button type="button" class="sv-button sv-small sv-rec-btn" aria-expanded=move || is_open.get().to_string() on:click=move |_| toggle()>
                                <span class="sv-rec-dot" aria-hidden="true">"●"</span>
                                {t("rec.record")}
                            </button>
                            <Show when=move || is_open.get()>{menu(false)}</Show>
                        </div>
                    }
                    .into_any()
                }
            }}
            {move || err.get().map(|e| view! { <p class="sv-form-error" role="alert">{rec_err_text(&e)}</p> })}
        </div>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn routes_of_paths() {
        assert_eq!(Route::of_path("/surveillance/cameras"), Route::List);
        assert_eq!(Route::of_path("/surveillance/cameras/"), Route::List);
        assert_eq!(Route::of_path("/surveillance/cameras/add"), Route::Add);
        assert_eq!(Route::of_path("/surveillance/cameras/12?x=1"), Route::Camera(12));
        assert_eq!(Route::of_path("/surveillance/cameras/nope"), Route::List);
        assert_eq!(Route::of_path(&camera_href(3)), Route::Camera(3));
    }

    /// V3: recent choices first, then the fixed ones, nothing twice, "Until I stop" once.
    #[test]
    fn smart_list_has_no_duplicates() {
        use ManualChoice::*;
        let fixed: Vec<RecItem> = rec_list(&[]);
        assert_eq!(fixed.len(), 8);
        assert_eq!(fixed[0], RecItem::Pick(For { duration_s: 1800 }));
        assert_eq!(fixed[5], RecItem::UntilForm);
        assert_eq!(fixed[7], RecItem::Pick(Open));
        let l = rec_list(&[For { duration_s: 3600 }, Until { minute: 420 }, Open]);
        assert_eq!(l[..3], [RecItem::Pick(For { duration_s: 3600 }), RecItem::Pick(Until { minute: 420 }), RecItem::Pick(Open)]);
        assert_eq!(l.len(), 9);
        assert_eq!(l.iter().filter(|i| **i == RecItem::Pick(For { duration_s: 3600 })).count(), 1);
        assert_eq!(l.iter().filter(|i| **i == RecItem::Pick(Open)).count(), 1);
        let l = rec_list(&[For { duration_s: 2700 }]);
        assert_eq!(l[0], RecItem::Pick(For { duration_s: 2700 }));
        assert_eq!(l.len(), 9);
    }

    #[test]
    fn record_fields() {
        assert_eq!(parse_hm("07:30"), Some(450));
        assert_eq!(parse_hm("23:59:00"), Some(1439));
        assert_eq!(parse_hm("24:00"), None);
        assert_eq!(parse_hm(""), None);
        assert_eq!(custom_secs("45", false), Ok(2700));
        assert_eq!(custom_secs("1,5", true), Ok(5400));
        assert_eq!(custom_secs("0", false), Err("rec.err.number"));
        assert_eq!(custom_secs("x", false), Err("rec.err.number"));
        assert_eq!(custom_secs("200", true), Err("rec.err.too_long"));
        assert_eq!(countdown(3909), "1:05:09");
        assert_eq!(countdown(299), "4:59");
    }
}
