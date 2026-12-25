//! The destination's free space (B3, docs/backup/plan.md "Destination free space"):
//!
//! - the job list's space column: free of total, how many days until full at the current
//!   pace, and a status when the next run would be refused (below what it needs) or the
//!   destination is low;
//! - the job drawer's space card: the latest measurement, the trend chart of free and
//!   repository bytes, what the next run needs, "Measure now" (`GET`/`POST …/jobs/{name}/space`);
//! - the space settings in the defaults drawer, the job's overrides in the editor, and the
//!   values the job uses in its drawer.
//!
//! Below what a run needs, the run is refused (Marco's decision 2026-12-14), unless the job
//! turns the check off: both are said plainly where the space is shown.

use leptos::prelude::*;
use leptos::task::spawn_local;
use rynas_api_types::backup::{BackupJobView, DestinationSpace, JobOverrides, SpaceSample, SpaceSettings, SpaceSource};

use super::restic::job_url;
use crate::api;
use crate::chart::StillChart;
use crate::form::{number_field, switch};
use crate::i18n::{self, t, tf, tn, tr};
use crate::icons;
use crate::toast::toast;
use crate::ui::{self, Remote, Tone};

const GB: u64 = 1_000_000_000;

/// How a destination stands against the job's rules.
#[derive(Clone, Copy, PartialEq, Debug)]
pub(super) enum Verdict {
    /// Not measured, or the destination does not report free space.
    Unknown,
    Ok,
    /// Enough for the next run, below the warning share of the total.
    Low,
    /// Below what the next run needs: refused (check on) or run anyway (check off).
    Full { refused: bool },
}

/// The verdict of `s` for a run that needs `need` bytes, with `settings`.
pub(super) fn verdict(s: Option<&SpaceSample>, need: u64, settings: &SpaceSettings) -> Verdict {
    let Some(free) = s.and_then(|s| s.free_bytes) else { return Verdict::Unknown };
    if free < need {
        return Verdict::Full { refused: settings.check_before_run };
    }
    let low = s.and_then(|s| s.total_bytes).filter(|t| *t > 0).is_some_and(|t| settings.low_free_pct > 0 && free.saturating_mul(100) < t.saturating_mul(u64::from(settings.low_free_pct)));
    if low { Verdict::Low } else { Verdict::Ok }
}

fn verdict_status(v: Verdict) -> Option<AnyView> {
    match v {
        Verdict::Full { refused: true } => Some(ui::status(Tone::Err, t("bk.sp.st.refused").to_string())),
        Verdict::Full { refused: false } => Some(ui::status(Tone::Warn, t("bk.sp.st.full").to_string())),
        Verdict::Low => Some(ui::status(Tone::Warn, t("bk.sp.st.low").to_string())),
        Verdict::Ok | Verdict::Unknown => None,
    }
}

/// "1.20 TiB free of 3.60 TiB", or the free space alone when the total is not known.
fn free_text(s: &SpaceSample) -> Option<String> {
    match (s.free_bytes, s.total_bytes) {
        (Some(free), Some(total)) => Some(tf("bk.sp.free_of", &[("free", &i18n::bytes(free)), ("total", &i18n::bytes(total))])),
        (Some(free), None) => Some(tf("bk.sp.free_only", &[("free", &i18n::bytes(free))])),
        _ => None,
    }
}

fn source_key(s: SpaceSource) -> &'static str {
    match s {
        SpaceSource::Filesystem => "bk.sp.src.filesystem",
        SpaceSource::Sftp => "bk.sp.src.sftp",
        SpaceSource::Cloud => "bk.sp.src.cloud",
        SpaceSource::Unknown => "bk.sp.src.unknown",
    }
}

/// "Full in about 40 days", "Not filling up", or nothing without a trend.
fn trend_text(d: &DestinationSpace) -> Option<String> {
    if d.trend.samples < 3 {
        return None;
    }
    match d.trend.days_to_full {
        Some(0) => Some(t("bk.sp.full_today").to_string()),
        Some(n) => Some(tn("bk.sp.full_in", u64::from(n), &[])),
        // a pace of the free space (samples spanning at least a day) that is not falling
        None if d.trend.free_per_day.is_some() => Some(t("bk.sp.not_filling").to_string()),
        None => None,
    }
}

/// "+1.20 GiB a day", "−300 MiB a day".
fn per_day(v: i64) -> String {
    let b = i18n::bytes(v.unsigned_abs());
    tf(if v < 0 { "bk.sp.per_day_down" } else { "bk.sp.per_day_up" }, &[("size", &b)])
}

/// The job list's space column: the latest sample from the list, the trend read for the job
/// when it has a measurement (one request per such job).
pub(super) fn space_cell(v: &BackupJobView) -> AnyView {
    let latest = v.status.space;
    let settings = v.effective.space;
    let Some(sample) = latest else {
        return view! { <span class="muted">{ui::DASH}</span> }.into_any();
    };
    let space = Remote::<DestinationSpace>::new(job_url(&v.job.name, "/space"));
    let need = move || space.data.with(|d| d.as_ref().map(|d| d.next_run_needs_bytes)).unwrap_or(0).max(settings.min_free_bytes);
    let main = free_text(&sample).unwrap_or_else(|| t("bk.sp.not_reported").to_string());
    view! {
        <div class="cell-main">
            <span class="tnum">{main}</span>
            {move || verdict_status(verdict(Some(&sample), need(), &settings)).map(|s| view! { <div class="chips">{s}</div> })}
            {move || space.data.with(|d| d.as_ref().and_then(trend_text)).map(|s| view! { <span class="cell-sub">{s}</span> })}
        </div>
    }
    .into_any()
}

/// The job drawer's space card: the latest sample, the trend chart, the need of the next run
/// and "Measure now". `held`: a file the retention is on hold for, part of why it fills.
pub(super) fn space_card(name: String, held: Option<String>) -> AnyView {
    let space = Remote::<DestinationSpace>::new(job_url(&name, "/space"));
    let measuring = RwSignal::new(false);
    let measure = move |_| {
        let url = job_url(&name, "/space");
        measuring.set(true);
        spawn_local(async move {
            let r = api::post_long::<(), SpaceSample>(&url, None).await;
            let _ = measuring.try_set(false);
            match r {
                Ok(_) => space.reload(),
                Err(e) => toast(Tone::Err, e.text()),
            }
        });
    };
    let content = move || {
        let Some(d) = space.data.get() else { return ().into_any() };
        let need = d.next_run_needs_bytes.max(d.settings.min_free_bytes);
        let Some(s) = d.latest else {
            return view! { <p class="small muted">{tr("bk.sp.never")}</p> }.into_any();
        };
        let v = verdict(Some(&s), need, &d.settings);
        let what = match v {
            Verdict::Full { refused: true } => Some((Tone::Err, tf("bk.sp.refused_text", &[("need", &i18n::bytes(need))]))),
            Verdict::Full { refused: false } => Some((Tone::Warn, tf("bk.sp.full_text", &[("need", &i18n::bytes(need))]))),
            Verdict::Low => Some((Tone::Warn, tf("bk.sp.low_text", &[("pct", &i18n::pct(f64::from(d.settings.low_free_pct)))]))),
            Verdict::Ok | Verdict::Unknown => None,
        };
        let rule = if s.free_bytes.is_none() {
            t("bk.sp.rule_unknown").to_string()
        } else if d.settings.check_before_run {
            t("bk.sp.rule_on").to_string()
        } else {
            t("bk.sp.rule_off").to_string()
        };
        let trend = trend_text(&d);
        let rates = [d.trend.free_per_day.map(|v| tf("bk.sp.free_rate", &[("rate", &per_day(v))])), d.trend.repository_per_day.map(|v| tf("bk.sp.repo_rate", &[("rate", &per_day(v))]))]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>();
        // oldest first, as the chart draws them; the free space only where it is reported
        let mut hist: Vec<SpaceSample> = d.history.iter().copied().filter(|h| h.free_bytes.is_some() || h.repository_bytes.is_some()).collect();
        hist.sort_by_key(|h| h.at_ms);
        let has_free = hist.iter().any(|h| h.free_bytes.is_some());
        let points = hist.len();
        let data = {
            // evenly spaced: the chart's scale follows sample gaps of seconds, these are days
            let ts: Vec<f64> = (0..hist.len()).map(|i| i as f64 * 1000.0).collect();
            let repo: Vec<f32> = hist.iter().map(|h| h.repository_bytes.unwrap_or(0) as f32).collect();
            let free: Vec<f32> = hist.iter().map(|h| h.free_bytes.unwrap_or(0) as f32).collect();
            Signal::stored((ts, if has_free { vec![free, repo] } else { vec![repo] }))
        };
        let colors: &'static [&'static str] = if has_free { &["--c1", "--c2"] } else { &["--c2"] };
        let aria = {
            let a = free_text(&s).unwrap_or_default();
            Signal::derive(move || tf("bk.sp.chart_aria", &[("value", &a)]))
        };
        view! {
            {what.map(|(tone, text)| {
                let text = match &held {
                    Some(first) => format!("{text} {}", tf("bk.sp.held_text", &[("first", first)])),
                    None => text,
                };
                ui::note(tone, tone.icon(), ui::text(text))
            })}
            <dl class="kvs">
                {ui::kv("bk.sp.free", ui::text(free_text(&s).unwrap_or_else(|| t("bk.sp.not_reported").to_string())))}
                {s.repository_bytes.map(|b| ui::kv("bk.col.size", ui::text(i18n::bytes(b))))}
                {ui::kv("bk.sp.measured", ui::text(format!("{} · {}", i18n::short_when(s.at_ms), t(source_key(s.source)))))}
                {ui::kv("bk.sp.need", ui::text(i18n::bytes(need)))}
                {trend.map(|tx| ui::kv("bk.sp.trend", view! { <div class="cell-main"><span>{tx}</span>{rates.into_iter().map(|r| view! { <span class="cell-sub">{r}</span> }).collect_view()}</div> }.into_any()))}
            </dl>
            <p class="small muted">{rule}</p>
            {if points >= 2 {
                view! {
                    // in a block: a flex column (the drawer's body) would shrink the chart to nothing
                    <div>
                        <div class="chart-wrap">
                            <StillChart colors=colors data=data points=points binary=true label=bytes_label aria=aria />
                        </div>
                        <ul class="cv-legend">
                            {has_free.then(|| view! { <li><span class="dot c1"></span>{tr("bk.sp.free")}</li> })}
                            <li><span class="dot c2"></span>{tr("bk.col.size")}</li>
                        </ul>
                    </div>
                }
                .into_any()
            } else {
                view! { <p class="small muted">{tr("bk.sp.trend_later")}</p> }.into_any()
            }}
        }
        .into_any()
    };
    view! {
        <div class="sec-head">
            <h3 class="mini-title">{tr("bk.sp.title")}</h3>
            <div class="sec-head-actions">
                <button type="button" class="btn ghost sm" disabled=move || measuring.get() on:click=measure>
                    {crate::form::spinner_icon(measuring.into(), icons::REFRESH_CW)}{tr("bk.sp.measure")}
                </button>
            </div>
        </div>
        {space.view(4, content)}
    }
    .into_any()
}

fn bytes_label(v: f32) -> String {
    i18n::bytes(v.max(0.0) as u64)
}

// ------------------------------------------------------------------ settings

/// The space fields of a form, as typed (the floor in GB).
#[derive(Clone, Copy)]
pub(super) struct SpaceFields {
    check: RwSignal<bool>,
    min_gb: RwSignal<String>,
    low_pct: RwSignal<String>,
}

impl SpaceFields {
    pub(super) fn new(s: &SpaceSettings) -> Self {
        SpaceFields { check: RwSignal::new(s.check_before_run), min_gb: RwSignal::new((s.min_free_bytes / GB).to_string()), low_pct: RwSignal::new(s.low_free_pct.to_string()) }
    }

    fn min_bytes(&self) -> u64 {
        self.min_gb.with_untracked(|v| v.trim().parse::<u64>().unwrap_or(0)).saturating_mul(GB)
    }

    fn pct(&self) -> u32 {
        self.low_pct.with_untracked(|v| v.trim().parse::<u32>().unwrap_or(0)).min(100)
    }

    pub(super) fn value(&self) -> SpaceSettings {
        SpaceSettings { check_before_run: self.check.get_untracked(), min_free_bytes: self.min_bytes(), low_free_pct: self.pct() }
    }
}

fn check_field(f: SpaceFields) -> AnyView {
    view! {
        {switch("bk.sp.check", Some("bk.sp.check_help"), f.check.into(), Callback::new(move |v| f.check.set(v)))}
        <Show when=move || !f.check.get()>
            {ui::note(Tone::Warn, icons::TRIANGLE_ALERT, ui::text(t("bk.sp.check_off_warn").to_string()))}
        </Show>
    }
    .into_any()
}
fn min_field(f: SpaceFields) -> AnyView {
    number_field("bk.sp.min", Some("bk.sp.min_help"), f.min_gb.into(), Callback::new(move |v| f.min_gb.set(v)), 0, 1_000_000)
}
fn low_field(f: SpaceFields) -> AnyView {
    number_field("bk.sp.low", Some("bk.sp.low_help"), f.low_pct.into(), Callback::new(move |v| f.low_pct.set(v)), 0, 100)
}

/// The defaults drawer's section.
pub(super) fn defaults_section(f: SpaceFields) -> AnyView {
    view! {
        <h3 class="form-section">{tr("bk.sp.title")}</h3>
        <p class="field-help">{tr("bk.sp.help")}</p>
        {check_field(f)}
        <div class="form-row">
            {min_field(f)}
            {low_field(f)}
        </div>
    }
    .into_any()
}

fn check_text(on: bool) -> String {
    t(if on { "bk.sp.check_on_short" } else { "bk.sp.check_off_short" }).to_string()
}
fn min_text(b: u64) -> String {
    i18n::bytes_si(b)
}
fn low_text(p: u32) -> String {
    if p == 0 { t("bk.al.off").to_string() } else { i18n::pct(f64::from(p)) }
}

/// The job editor's space overrides: per value "own" on or off; off shows the global default.
#[derive(Clone, Copy)]
pub(super) struct SpaceOverrides {
    own: [RwSignal<bool>; 3],
    f: SpaceFields,
}

impl SpaceOverrides {
    /// `o`: the job's overrides; `eff`: the values it uses.
    pub(super) fn new(o: &JobOverrides, eff: &SpaceSettings) -> Self {
        SpaceOverrides { own: [o.check_space.is_some(), o.min_free_bytes.is_some(), o.low_free_pct.is_some()].map(RwSignal::new), f: SpaceFields::new(eff) }
    }

    /// Writes the space overrides into `o` (the other overrides stay as they are).
    pub(super) fn apply(&self, o: &mut JobOverrides) {
        let own = |i: usize| self.own[i].get_untracked();
        let v = self.f.value();
        o.check_space = own(0).then_some(v.check_before_run);
        o.min_free_bytes = own(1).then_some(v.min_free_bytes);
        o.low_free_pct = own(2).then_some(v.low_free_pct);
    }
}

/// The job editor's fold: the rule said plainly, then each value inherited or the job's own.
pub(super) fn overrides_editor(d: SpaceOverrides) -> AnyView {
    let remote = Remote::<rynas_api_types::backup::BackupDefaults>::new(super::restic_defaults::DEFAULTS);
    let def = move |f: fn(&SpaceSettings) -> String| Signal::derive(move || remote.data.with(|d| d.as_ref().map(|d| f(&d.space))).unwrap_or_else(|| ui::DASH.to_string()));
    let f = d.f;
    let rows = [
        ("bk.sp.check", def(|s| check_text(s.check_before_run)), check_field(f)),
        ("bk.sp.min", def(|s| min_text(s.min_free_bytes)), min_field(f)),
        ("bk.sp.low", def(|s| low_text(s.low_free_pct)), low_field(f)),
    ];
    view! {
        <p class="field-help">{tr("bk.sp.help")}</p>
        {rows.into_iter().zip(d.own).map(|((label, text, field), own)| view! {
            <div class="bkr-ovr">
                <div class="bkr-ovr-head">
                    <span class="field-label" hidden=move || own.get()>{tr(label)}</span>
                    {move || super::restic_defaults::mark(own.get())}
                    <button type="button" class="btn ghost sm" on:click=move |_| own.update(|o| *o = !*o)>
                        {move || if own.get() { t("bk.ovr.use_default") } else { t("bk.ovr.override") }}
                    </button>
                </div>
                <div class="bkr-ovr-field" hidden=move || !own.get()>{field}</div>
                <p class="small muted" hidden=move || own.get()>{move || tf("bk.ovr.default_is", &[("value", &text.get())])}</p>
            </div>
        }).collect_view()}
    }
    .into_any()
}

/// The job drawer's list of the space values the job uses, each marked inherited or own.
pub(super) fn effective_section(v: &BackupJobView) -> AnyView {
    let e = &v.effective.space;
    let o = &v.job.overrides;
    let row = |label: &'static str, text: String, own: bool| ui::kv(label, view! { <span class="chips"><span>{text}</span>{super::restic_defaults::mark(own)}</span> }.into_any());
    view! {
        <dl class="kvs">
            {row("bk.sp.check", check_text(e.check_before_run), o.check_space.is_some())}
            {row("bk.sp.min", min_text(e.min_free_bytes), o.min_free_bytes.is_some())}
            {row("bk.sp.low", low_text(e.low_free_pct), o.low_free_pct.is_some())}
        </dl>
    }
    .into_any()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(free: Option<u64>, total: Option<u64>) -> SpaceSample {
        SpaceSample { at_ms: 1, source: SpaceSource::Filesystem, total_bytes: total, free_bytes: free, repository_bytes: None }
    }

    #[test]
    fn a_run_below_its_need_is_refused_unless_the_check_is_off() {
        let on = SpaceSettings::default();
        let off = SpaceSettings { check_before_run: false, ..on };
        let s = sample(Some(500 * 1_000_000), Some(4 * GB));
        assert_eq!(verdict(Some(&s), GB, &on), Verdict::Full { refused: true });
        assert_eq!(verdict(Some(&s), GB, &off), Verdict::Full { refused: false });
        // enough for the run, under 10 % of the total
        let s = sample(Some(2 * GB), Some(100 * GB));
        assert_eq!(verdict(Some(&s), GB, &on), Verdict::Low);
        assert_eq!(verdict(Some(&s), GB, &SpaceSettings { low_free_pct: 0, ..on }), Verdict::Ok);
        // a destination that does not say is never refused
        assert_eq!(verdict(Some(&sample(None, None)), GB, &on), Verdict::Unknown);
        assert_eq!(verdict(None, GB, &on), Verdict::Unknown);
    }
}
