//! The retention editor of a backup job (B1, docs/backup/plan.md "B1 API"): how a job's
//! versions are thinned, with the answer drawn while the rules are edited.
//!
//! - Three modes: the calendar rules ("keep the latest of each day for 30 days"), the thinning
//!   preset (the latest of each hour for 24 hours, of each day for 28 days, of each week after
//!   that) and keep all; then the cap (the most versions kept) and the floor (always keep at
//!   least N). The newest version and protected versions are never removed.
//! - The timeline: the job's real versions (the worker's dry run of the next retention) or a
//!   simulated history (one version every interval for N days), coloured kept / removed, with
//!   the rule that keeps each version, the rule warnings and the oldest restore point. It is
//!   asked again from `POST …/plan/retention` a moment after each change: the preview is what
//!   the next retention removes (one engine on the NAS).

use leptos::prelude::*;
use leptos::task::spawn_local;
use rynas_api_types::backup::{
    KeepReason, RemoveReason, Retention, RetentionMode, RetentionPlanRequest, RetentionRule, RetentionSimulation, RetentionTimeline, RuleWarning, RuleWarningKind,
    SIMULATION_MAX_DAYS, VersionDecision,
};
use rynas_api_types::scheduler::Recurrence;

use crate::api;
use crate::form::{number_field, segmented, select_field};
use crate::i18n::{self, t, tf, tn, tr};
use crate::icons::{self, Icon};
use crate::ui::{self, Tone};

const PLAN: &str = "/api/v1/backup/restic/plan/retention";
const MODES: &[(&str, &str)] = &[("rules", "bk.ret.mode.rules"), ("thinning", "bk.ret.mode.thinning"), ("all", "bk.ret.mode.all")];
const SOURCES: &[(&str, &str)] = &[("real", "bk.ret.real"), ("sim", "bk.ret.sim")];
const STEPS: &[(&str, &str)] = &[("3600", "bk.ret.step.hour"), ("21600", "bk.ret.step.6h"), ("86400", "bk.ret.step.day"), ("604800", "bk.ret.step.week")];
/// The cap proposed when thinning is chosen.
const DEFAULT_CAP: u32 = 30;
/// Versions listed at once below the timeline (more on request).
const PAGE: usize = 100;
/// Columns of the timeline drawing: versions closer than one column share it.
const COLUMNS: usize = 250;

fn mode_str(m: RetentionMode) -> &'static str {
    match m {
        RetentionMode::Rules => "rules",
        RetentionMode::Thinning => "thinning",
        RetentionMode::All => "all",
    }
}

/// The retention fields of the job editor, one signal each. Fields the editor does not show
/// (a newer client's) are kept from the job's own value (`base`).
#[derive(Clone, Copy)]
pub struct RetentionDraft {
    pub mode: RwSignal<String>,
    /// last, hourly, daily, weekly, monthly, yearly.
    pub keep: [RwSignal<String>; 6],
    pub max: RwSignal<String>,
    pub min: RwSignal<String>,
    base: Retention,
}

impl RetentionDraft {
    pub fn new(r: &Retention) -> Self {
        let s = |n: u32| RwSignal::new(n.to_string());
        RetentionDraft {
            mode: RwSignal::new(mode_str(r.mode).to_string()),
            keep: [r.last, r.hourly, r.daily, r.weekly, r.monthly, r.yearly].map(s),
            max: s(r.max_versions),
            min: s(r.min_versions),
            base: *r,
        }
    }

    /// The retention being edited (tracked: an effect reading it runs again on each change).
    /// Fields the editor does not show are kept from the job (`..self.base`).
    #[allow(clippy::needless_update)]
    pub fn retention(&self) -> Retention {
        let n = |s: RwSignal<String>| s.with(|v| v.trim().parse::<u32>().unwrap_or(0));
        let k = self.keep;
        Retention {
            last: n(k[0]),
            hourly: n(k[1]),
            daily: n(k[2]),
            weekly: n(k[3]),
            monthly: n(k[4]),
            yearly: n(k[5]),
            mode: match self.mode.get().as_str() {
                "thinning" => RetentionMode::Thinning,
                "all" => RetentionMode::All,
                _ => RetentionMode::Rules,
            },
            max_versions: n(self.max),
            min_versions: n(self.min),
            ..self.base
        }
    }

    /// [`RetentionDraft::retention`] for a save.
    pub fn value(&self) -> Retention {
        untrack(|| self.retention())
    }

    /// Thinning without a cap would never remove anything: the NAS refuses it.
    pub fn needs_cap(&self) -> bool {
        self.mode.with(|m| m == "thinning") && self.max.with(|v| v.trim().parse::<u32>().unwrap_or(0)) == 0
    }

    fn smart(&self) {
        let r = Retention::SMART;
        for (s, v) in self.keep.iter().zip([r.last, r.hourly, r.daily, r.weekly, r.monthly, r.yearly]) {
            s.set(v.to_string());
        }
    }
}

/// What a retention keeps, one sentence each ("Keep the latest of each day for 30 days").
pub fn sentences(r: &Retention) -> Vec<String> {
    let mut v = Vec::new();
    match r.mode {
        RetentionMode::Rules => {
            for (n, key) in [
                (r.last, "bk.ret.say.last"),
                (r.hourly, "bk.ret.say.hourly"),
                (r.daily, "bk.ret.say.daily"),
                (r.weekly, "bk.ret.say.weekly"),
                (r.monthly, "bk.ret.say.monthly"),
                (r.yearly, "bk.ret.say.yearly"),
            ] {
                if n > 0 {
                    v.push(tn(key, u64::from(n), &[]));
                }
            }
        }
        RetentionMode::Thinning => v.push(t("bk.ret.say.thinning").to_string()),
        RetentionMode::All => v.push(t("bk.ret.say.all").to_string()),
    }
    if r.max_versions > 0 {
        v.push(tn("bk.ret.say.max", u64::from(r.max_versions), &[]));
    }
    if r.min_versions > 0 {
        v.push(tn("bk.ret.say.min", u64::from(r.min_versions), &[]));
    }
    v
}

/// One line for the job list: "7 d · 4 w · 12 m", "Thinning · at most 30".
pub fn short_text(r: &Retention) -> String {
    let mut parts: Vec<String> = match r.mode {
        RetentionMode::Rules => [(r.last, "bk.u.last"), (r.hourly, "bk.u.h"), (r.daily, "bk.u.d"), (r.weekly, "bk.u.w"), (r.monthly, "bk.u.m"), (r.yearly, "bk.u.y")]
            .into_iter()
            .filter(|(n, _)| *n > 0)
            .map(|(n, k)| format!("{}\u{a0}{}", i18n::count(u64::from(n)), t(k)))
            .collect(),
        RetentionMode::Thinning => vec![t("bk.ret.mode.thinning").to_string()],
        RetentionMode::All => vec![t("bk.ret.mode.all").to_string()],
    };
    if r.max_versions > 0 {
        parts.push(tn("bk.ret.cap_short", u64::from(r.max_versions), &[]));
    }
    parts.join(" · ")
}

/// The time between two runs of a calendar expression, about (`None`: not a regular one).
pub fn calendar_interval_s(expr: &str) -> Option<u64> {
    if let Some(r) = Recurrence::from_calendar(expr) {
        return Some(match r {
            Recurrence::Daily { days, times } => {
                let n_days = if days.every_day() { 7 } else { days.days().len().max(1) as u64 };
                7 * 86_400 / (n_days * times.len().max(1) as u64)
            }
            Recurrence::Minutes { every, .. } => u64::from(every.max(1)) * 60,
            Recurrence::Hours { every, .. } => u64::from(every.max(1)) * 3600,
            Recurrence::Monthly { .. } | Recurrence::MonthlyNth { .. } => 30 * 86_400,
            Recurrence::Yearly { .. } => 365 * 86_400,
        });
    }
    match expr.trim() {
        "minutely" => Some(60),
        "hourly" => Some(3600),
        "daily" => Some(86_400),
        "weekly" => Some(7 * 86_400),
        "monthly" => Some(30 * 86_400),
        "yearly" | "annually" => Some(365 * 86_400),
        _ => None,
    }
}

fn rule_name(r: RetentionRule) -> &'static str {
    match r {
        RetentionRule::Last => "bk.ret.r.last",
        RetentionRule::Hourly => "bk.ret.r.hourly",
        RetentionRule::Daily => "bk.ret.r.daily",
        RetentionRule::Weekly => "bk.ret.r.weekly",
        RetentionRule::Monthly => "bk.ret.r.monthly",
        RetentionRule::Yearly => "bk.ret.r.yearly",
        RetentionRule::ThinHourly => "bk.ret.r.thin_hourly",
        RetentionRule::ThinDaily => "bk.ret.r.thin_daily",
        RetentionRule::ThinWeekly => "bk.ret.r.thin_weekly",
        RetentionRule::MaxVersions => "bk.ret.r.max",
        RetentionRule::MinVersions => "bk.ret.r.min",
    }
}

/// Why a version stays, in words.
pub fn keep_text(r: &KeepReason) -> &'static str {
    match r {
        KeepReason::Rule(RetentionRule::Last) => "bk.ret.why.last",
        KeepReason::Rule(RetentionRule::Hourly) => "bk.ret.why.hourly",
        KeepReason::Rule(RetentionRule::Daily) => "bk.ret.why.daily",
        KeepReason::Rule(RetentionRule::Weekly) => "bk.ret.why.weekly",
        KeepReason::Rule(RetentionRule::Monthly) => "bk.ret.why.monthly",
        KeepReason::Rule(RetentionRule::Yearly) => "bk.ret.why.yearly",
        KeepReason::Rule(RetentionRule::ThinHourly) => "bk.ret.why.thin_hourly",
        KeepReason::Rule(RetentionRule::ThinDaily) => "bk.ret.why.thin_daily",
        KeepReason::Rule(RetentionRule::ThinWeekly) => "bk.ret.why.thin_weekly",
        KeepReason::Rule(RetentionRule::MaxVersions) | KeepReason::UnderCap => "bk.ret.why.under_cap",
        KeepReason::Rule(RetentionRule::MinVersions) | KeepReason::MinVersions => "bk.ret.why.min",
        KeepReason::Protected => "bk.ret.why.protected",
        KeepReason::Newest => "bk.ret.why.newest",
        KeepReason::Future => "bk.ret.why.future",
    }
}

fn decision_text(d: &VersionDecision) -> String {
    if d.keep {
        let v: Vec<&str> = d.reasons.iter().map(|r| t(keep_text(r))).collect();
        if v.is_empty() { t("bk.ret.kept").to_string() } else { v.join(" · ") }
    } else {
        t(match d.removed_by {
            Some(RemoveReason::OverCap) => "bk.ret.why.over_cap",
            _ => "bk.ret.why.no_rule",
        })
        .to_string()
    }
}

fn warning_text(w: &RuleWarning) -> String {
    match w.kind {
        RuleWarningKind::ShorterThanSchedule => tf("bk.ret.w.shorter", &[("rule", t(rule_name(w.rule)))]),
        RuleWarningKind::NoEffect => tf("bk.ret.w.no_effect", &[("rule", t(rule_name(w.rule)))]),
        RuleWarningKind::CapBelowFloor => t("bk.ret.w.cap_below_floor").to_string(),
    }
}

/// An answer of the planner, or why there is none (`unavailable`: the NAS has no planner).
#[derive(Clone)]
enum Answer {
    Plan(RetentionTimeline),
    Unavailable,
    Failed(String),
}

/// The retention section of the job editor. `job`: a saved job (its real versions can be
/// planned); `interval`: the schedule's time between two runs (rule warnings, simulator).
pub fn editor(d: RetentionDraft, job: Option<String>, interval: Signal<Option<u64>>) -> AnyView {
    let source = RwSignal::new(if job.is_some() { "real" } else { "sim" }.to_string());
    let first_step = untrack(|| interval.get()).map(|s| STEPS.iter().map(|(v, _)| v.parse::<u64>().unwrap_or(0)).min_by_key(|v| v.abs_diff(s)).unwrap_or(86_400)).unwrap_or(86_400);
    let step = RwSignal::new(first_step.to_string());
    let days = RwSignal::new("90".to_string());
    let answer = RwSignal::new(None::<Answer>);
    let busy = RwSignal::new(false);
    let seq = StoredValue::new(0u64);
    let again = RwSignal::new(0u32);
    let has_job = job.is_some();
    Effect::new(move |_| {
        again.track();
        let retention = d.retention();
        // refused by the NAS: the inline error says why, the last answer stays
        if d.needs_cap() {
            seq.update_value(|s| *s += 1);
            busy.set(false);
            return;
        }
        let real = source.with(|s| s == "real") && job.is_some();
        let sim = RetentionSimulation { interval_s: step.with(|v| v.parse().unwrap_or(86_400)), days: days.with(|v| v.trim().parse::<u32>().unwrap_or(90)).clamp(1, SIMULATION_MAX_DAYS) };
        let req = RetentionPlanRequest {
            retention,
            job: if real { job.clone() } else { None },
            simulate: (!real).then_some(sim),
            schedule_interval_s: interval.get(),
        };
        seq.update_value(|s| *s += 1);
        let mine = seq.get_value();
        busy.set(true);
        spawn_local(async move {
            // the real versions are read from the repository: wait for the typing to stop
            api::sleep(if real { 700 } else { 300 }).await;
            if seq.try_get_value() != Some(mine) {
                return;
            }
            let r = api::post::<_, RetentionTimeline>(PLAN, Some(&req)).await;
            if seq.try_get_value() != Some(mine) {
                return;
            }
            let a = match r {
                Ok(p) => Answer::Plan(p),
                Err(e) if e.status() == 501 || e.status() == 404 || e.code() == "not_available" => Answer::Unavailable,
                Err(e) => Answer::Failed(e.text()),
            };
            let _ = answer.try_set(Some(a));
            let _ = busy.try_set(false);
        });
    });

    let num = |label: &'static str, help: Option<&'static str>, sig: RwSignal<String>, max: i64| number_field(label, help, sig.into(), Callback::new(move |v| sig.set(v)), 0, max);
    let k = d.keep;
    let rules = move || {
        d.mode.with(|m| m == "rules").then(|| {
            view! {
                <div class="form-row three">
                    {num("bk.f.keep_last", None, k[0], 10000)}
                    {num("bk.f.keep_hourly", None, k[1], 10000)}
                    {num("bk.f.keep_daily", None, k[2], 10000)}
                    {num("bk.f.keep_weekly", None, k[3], 10000)}
                    {num("bk.f.keep_monthly", None, k[4], 10000)}
                    {num("bk.f.keep_yearly", None, k[5], 10000)}
                </div>
                <div><button type="button" class="btn ghost sm" on:click=move |_| d.smart()>{tr("bk.f.smart")}</button></div>
            }
        })
    };
    let help = move || {
        t(match d.mode.get().as_str() {
            "thinning" => "bk.ret.help.thinning",
            "all" => "bk.ret.help.all",
            _ => "bk.f.keep_help",
        })
    };
    let said = move || {
        let mut v = sentences(&d.retention());
        v.push(t("bk.ret.say.floor").to_string());
        view! { <ul class="bkr-say">{v.into_iter().map(|s| view! { <li>{s}</li> }).collect_view()}</ul> }
    };
    let sim_fields = move || {
        source.with(|s| s == "sim").then(|| {
            view! {
                <div class="form-row">
                    {select_field("bk.ret.step", None, STEPS, step.into(), Callback::new(move |v| step.set(v)))}
                    {num("bk.ret.days", Some("bk.ret.days_help"), days, i64::from(SIMULATION_MAX_DAYS))}
                </div>
            }
        })
    };
    view! {
        {segmented("bk.ret.mode", MODES, d.mode.into(), Callback::new(move |v: String| {
            // thinning removes nothing without a cap: propose one (the maintainer uses 26–33)
            if v == "thinning" && d.max.with_untracked(|m| m.trim().parse::<u32>().unwrap_or(0)) == 0 {
                d.max.set(DEFAULT_CAP.to_string());
            }
            d.mode.set(v);
        }))}
        <p class="field-help">{help}</p>
        {rules}
        <div class="form-row">
            <div class="field">
                {num("bk.ret.max", Some("bk.ret.max_help"), d.max, 100_000)}
                <span class="field-error" aria-live="polite">
                    {move || d.needs_cap().then(|| view! { <Icon icon=icons::CIRCLE_X size=12 />{tr("bk.v.thin_cap")} })}
                </span>
            </div>
            {num("bk.ret.min", Some("bk.ret.min_help"), d.min, 100_000)}
        </div>
        {said}
        <div class="sec-head">
            <h4 class="mini-title">{tr("bk.ret.preview")}</h4>
            {move || busy.get().then(|| view! { <span class="small muted" role="status">{tr("bk.ret.updating")}</span> })}
        </div>
        {has_job.then(|| segmented("bk.ret.source", SOURCES, source.into(), Callback::new(move |v| source.set(v))))}
        {sim_fields}
        {move || match answer.get() {
            None => view! { <crate::ui::Skeleton lines=3 /> }.into_any(),
            Some(Answer::Unavailable) => ui::empty_line("bk.ret.no_preview"),
            Some(Answer::Failed(e)) => ui::error_box_text(e, Callback::new(move |_| again.update(|n| *n += 1))),
            Some(Answer::Plan(p)) => timeline(p),
        }}
    }
    .into_any()
}

/// x of a version of age `age_s` on a 0..1000 axis, now on the right; logarithmic, so the
/// hourly versions of today and the weekly ones of last year are both readable.
fn x_of(age_s: u64, max_s: u64) -> f64 {
    let h = |s: u64| (1.0 + s as f64 / 3600.0).ln();
    let m = h(max_s).max(f64::EPSILON);
    1000.0 * (1.0 - (h(age_s) / m).clamp(0.0, 1.0))
}

#[derive(Default, Clone, Copy)]
struct Column {
    kept: u32,
    removed: u32,
    protected: bool,
    newest_ms: u64,
    oldest_ms: u64,
}

/// The drawing, the counts, the warnings and the version list of a plan.
pub fn timeline(p: RetentionTimeline) -> AnyView {
    if p.versions.is_empty() {
        let warns = p.warnings.iter().map(|w| ui::note(Tone::Warn, icons::TRIANGLE_ALERT, ui::text(warning_text(w)))).collect_view();
        return view! { {warns}{ui::empty_line("bk.ret.no_versions")} }.into_any();
    }
    let now = p.now_ms.max(p.versions.iter().map(|v| v.snapshot.time_ms).max().unwrap_or(0));
    let oldest = p.versions.iter().map(|v| v.snapshot.time_ms).min().unwrap_or(now);
    let max_s = (now.saturating_sub(oldest) / 1000).max(3600);
    let mut cols = vec![Column::default(); COLUMNS];
    for v in &p.versions {
        let x = x_of(now.saturating_sub(v.snapshot.time_ms) / 1000, max_s);
        let i = ((x / 1000.0 * COLUMNS as f64) as usize).min(COLUMNS - 1);
        let c = &mut cols[i];
        if v.keep {
            c.kept += 1;
        } else {
            c.removed += 1;
        }
        c.protected |= v.snapshot.is_held();
        let ms = v.snapshot.time_ms;
        c.newest_ms = c.newest_ms.max(ms);
        c.oldest_ms = if c.oldest_ms == 0 { ms } else { c.oldest_ms.min(ms) };
    }
    let w = 1000.0 / COLUMNS as f64;
    let mut kept_d = String::new();
    let mut removed_d = String::new();
    let mut pin_d = String::new();
    let rect = |d: &mut String, x: f64, y: u32, h: u32| d.push_str(&format!("M{x:.1} {y}h{:.1}v{h}h-{:.1}z", w * 0.8, w * 0.8));
    // one hover title per used column: its versions, kept and removed
    let marks: Vec<AnyView> = cols
        .iter()
        .enumerate()
        .filter(|(_, c)| c.kept + c.removed > 0)
        .map(|(i, c)| {
            let x = i as f64 * w;
            if c.kept > 0 {
                rect(&mut kept_d, x, 8, 26);
            }
            if c.removed > 0 {
                rect(&mut removed_d, x, 40, 16);
            }
            if c.protected {
                rect(&mut pin_d, x, 0, 5);
            }
            let when = if c.kept + c.removed == 1 { i18n::datetime(c.newest_ms) } else { format!("{} – {}", i18n::datetime(c.oldest_ms), i18n::datetime(c.newest_ms)) };
            let title = format!("{when}\n{}", tf("bk.ret.counts", &[("kept", &i18n::count(u64::from(c.kept))), ("removed", &i18n::count(u64::from(c.removed)))]));
            view! { <rect x=format!("{x:.1}") y="0" width=format!("{w:.1}") height="60" class="bkr-hit"><title>{title}</title></rect> }.into_any()
        })
        .collect();
    // ticks: now, a day, a week, a month, a year, five years (those inside the history)
    let ticks = [(0u64, true), (86_400, false), (7 * 86_400, false), (30 * 86_400, false), (365 * 86_400, false), (5 * 365 * 86_400, false)]
        .into_iter()
        .filter(|(s, _)| *s <= max_s)
        .map(|(s, is_now)| {
            let x = x_of(s, max_s) / 10.0;
            let label = if is_now { t("bk.ret.now").to_string() } else { i18n::approx(s) };
            let class = if x > 92.0 { "bkr-tick end" } else if x < 8.0 { "bkr-tick start" } else { "bkr-tick" };
            view! { <span class=class style:left=format!("{x:.1}%")>{label}</span> }
        })
        .collect_view();
    let counts = tf("bk.ret.counts", &[("kept", &i18n::count(u64::from(p.kept))), ("removed", &i18n::count(u64::from(p.removed)))]);
    let aria = format!("{counts}. {}", p.oldest_kept_ms.map(|ms| tf("bk.ret.oldest", &[("when", &i18n::datetime(ms))])).unwrap_or_default());
    let warns = p.warnings.iter().map(|w| ui::note(Tone::Warn, icons::TRIANGLE_ALERT, ui::text(warning_text(w)))).collect_view();
    let total = p.versions.len();
    let shown = RwSignal::new(PAGE.min(total));
    let list = StoredValue::new(p.versions);
    let simulated = p.simulated;
    let rows = move || {
        list.with_value(|l| {
            l.iter()
                .take(shown.get())
                .map(|v| {
                    let (tone, state) = if v.keep { (Tone::Ok, "bk.ret.kept") } else { (Tone::Err, "bk.ret.removed") };
                    let label = v.snapshot.label().map(str::to_string);
                    let pinned = v.snapshot.is_held();
                    let id = (!v.snapshot.id.is_empty()).then(|| v.snapshot.id.get(..8).unwrap_or(&v.snapshot.id).to_string());
                    view! {
                        <li class="bkr-ver">
                            <span class="tnum bkr-when">{i18n::datetime(v.snapshot.time_ms)}{id.map(|i| view! { <span class="muted mono small">{format!(" · {i}")}</span> })}</span>
                            {ui::status(tone, t(state).to_string())}
                            {pinned.then(|| ui::chip(Tone::Info, view! { <Icon icon=icons::PIN size=12 />{tr("bk.ver.protected")} }.into_any()))}
                            {label.map(|l| ui::chip(Tone::Info, ui::text(l)))}
                            <span class="small muted bk-wrap bkr-why">{decision_text(v)}</span>
                        </li>
                    }
                })
                .collect_view()
        })
    };
    view! {
        <div class="bkr-timeline">
            <p class="small"><span class="strong">{counts}</span>{p.oldest_kept_ms.map(|ms| view! { <span class="muted">{format!(" · {}", tf("bk.ret.oldest", &[("when", &i18n::datetime(ms))]))}</span> })}</p>
            <svg class="bkr-svg" viewBox="0 0 1000 60" preserveAspectRatio="none" role="img" aria-label=aria shape-rendering="crispEdges">
                <path d=kept_d class="bkr-kept" />
                <path d=removed_d class="bkr-removed" />
                <path d=pin_d class="bkr-pin" />
                {marks}
            </svg>
            <div class="bkr-axis" aria-hidden="true">{ticks}</div>
            <div class="bkr-legend small">
                <span><span class="bkr-key kept"></span>{tr("bk.ret.kept")}</span>
                <span><span class="bkr-key removed"></span>{tr("bk.ret.removed")}</span>
                <span><span class="bkr-key pin"></span>{tr("bk.ver.protected")}</span>
                {simulated.then(|| view! { <span class="muted">{tr("bk.ret.simulated")}</span> })}
            </div>
            {warns}
            {ui::fold_with(ui::text(tn("bk.ret.every", total as u64, &[])), false, view! {
                <ul class="bk-list">{rows}</ul>
                {move || (shown.get() < total).then(|| view! {
                    <div class="btn-row">
                        <button type="button" class="btn ghost sm" on:click=move |_| shown.update(|n| *n = (*n + PAGE).min(total))>{tr("bk.more")}</button>
                        <span class="small muted">{tf("bk.shown_of", &[("shown", &i18n::count(shown.get() as u64)), ("total", &i18n::count(total as u64))])}</span>
                    </div>
                })}
            }.into_any())}
        </div>
    }
    .into_any()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schedule_intervals() {
        assert_eq!(calendar_interval_s("*-*-* 02:00:00"), Some(86_400));
        assert_eq!(calendar_interval_s("hourly"), Some(3600));
        assert_eq!(calendar_interval_s("not a calendar"), None);
    }

    #[test]
    fn timeline_axis_is_now_on_the_right() {
        assert!((x_of(0, 86_400) - 1000.0).abs() < 1e-9);
        assert!(x_of(86_400, 86_400).abs() < 1e-9);
        assert!(x_of(3600, 86_400) > x_of(7200, 86_400));
    }
}
