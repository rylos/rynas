//! Global backup defaults and per-job overrides (B1): the alert thresholds (growth, file
//! changes, change spike, its baseline) and the automatic retry of a failed run.
//!
//! - The defaults drawer (`GET`/`PUT …/defaults`, applied with key `backup`), opened from the
//!   tab's header; with the destination's space rules (B3, [`super::restic_space`]).
//! - The job editor's overrides: each value either inherited from the defaults (shown with
//!   its value) or the job's own; "Inherited" / "Overridden" next to each.
//! - The job drawer's read-only list of the values the job uses, with the same marks.

use leptos::prelude::*;
use leptos::task::spawn_local;
use rynas_api_types::backup::{AlertSettings, BackupDefaults, BackupJobView, JobOverrides};
use rynas_api_types::scheduler::Retry;

use super::restic_space::SpaceFields;
use crate::api;
use crate::form::{number_field, save_bar, switch};
use crate::i18n::{self, t, tf, tn, tr};
use crate::icons::{self, Icon};
use crate::toast::saved_applied;
use crate::ui::{self, Remote, Tone};

pub const DEFAULTS: &str = "/api/v1/backup/restic/defaults";
const MB: u64 = 1_000_000;

fn n64(s: RwSignal<String>) -> u64 {
    s.with_untracked(|v| v.trim().parse().unwrap_or(0))
}

fn n32(s: RwSignal<String>) -> u32 {
    s.with_untracked(|v| v.trim().parse().unwrap_or(0))
}

fn sig(v: impl ToString) -> RwSignal<String> {
    RwSignal::new(v.to_string())
}

/// The alert and retry fields of a form, as typed (sizes in MB, waits in minutes).
#[derive(Clone, Copy)]
struct Fields {
    growth_mb: RwSignal<String>,
    change_pct: RwSignal<String>,
    spike: RwSignal<String>,
    baseline: RwSignal<String>,
    attempts: RwSignal<String>,
    delay_min: RwSignal<String>,
    backoff: RwSignal<bool>,
    max_delay_min: RwSignal<String>,
}

impl Fields {
    fn new(d: &BackupDefaults) -> Self {
        Fields {
            growth_mb: sig(d.alerts.growth_bytes / MB),
            change_pct: sig(d.alerts.change_pct),
            spike: sig(d.alerts.spike_factor),
            baseline: sig(d.alerts.baseline_runs),
            attempts: sig(d.retry.attempts),
            delay_min: sig(d.retry.delay_s / 60),
            backoff: RwSignal::new(d.retry.backoff),
            max_delay_min: sig(d.retry.max_delay_s / 60),
        }
    }

    fn alerts(&self) -> AlertSettings {
        AlertSettings { growth_bytes: n64(self.growth_mb).saturating_mul(MB), change_pct: n32(self.change_pct), spike_factor: n32(self.spike), baseline_runs: n32(self.baseline) }
    }

    fn retry(&self) -> Retry {
        Retry {
            attempts: n32(self.attempts).min(u32::from(u8::MAX)) as u8,
            delay_s: n32(self.delay_min).saturating_mul(60),
            backoff: self.backoff.get_untracked(),
            max_delay_s: n32(self.max_delay_min).saturating_mul(60),
        }
    }
}

fn num(label: &'static str, help: Option<&'static str>, s: RwSignal<String>, max: i64) -> AnyView {
    number_field(label, help, s.into(), Callback::new(move |v| s.set(v)), 0, max)
}

fn growth_field(f: Fields) -> AnyView {
    num("bk.al.growth", Some("bk.al.growth_help"), f.growth_mb, 100_000_000)
}
fn change_field(f: Fields) -> AnyView {
    num("bk.al.change", Some("bk.al.change_help"), f.change_pct, 100)
}
fn spike_field(f: Fields) -> AnyView {
    num("bk.al.spike", Some("bk.al.spike_help"), f.spike, 1000)
}
fn baseline_field(f: Fields) -> AnyView {
    num("bk.al.baseline", Some("bk.al.baseline_help"), f.baseline, 200)
}
fn retry_fields(f: Fields) -> AnyView {
    view! {
        <div class="form-row">
            {num("bk.rt.attempts", Some("bk.rt.attempts_help"), f.attempts, 10)}
            {num("bk.rt.delay", None, f.delay_min, 1440)}
        </div>
        {switch("bk.rt.backoff", Some("bk.rt.backoff_help"), f.backoff.into(), Callback::new(move |v| f.backoff.set(v)))}
        {num("bk.rt.max_delay", None, f.max_delay_min, 1440)}
    }
    .into_any()
}

/// "500 MB", "Off".
fn growth_text(b: u64) -> String {
    if b == 0 { t("bk.al.off").to_string() } else { i18n::bytes_si(b) }
}
fn pct_text(p: u32) -> String {
    if p == 0 { t("bk.al.off").to_string() } else { i18n::pct(f64::from(p)) }
}
fn factor_text(f: u32) -> String {
    if f == 0 { t("bk.al.off").to_string() } else { tf("bk.al.times", &[("n", &i18n::count(u64::from(f)))]) }
}
fn baseline_text(n: u32) -> String {
    tn("bk.al.runs", u64::from(n), &[])
}
/// "3 attempts, 10 min apart, doubling up to 1 h", "No retry".
pub fn retry_text(r: &Retry) -> String {
    if r.attempts == 0 {
        return t("bk.rt.none").to_string();
    }
    let base = tn("bk.rt.text", u64::from(r.attempts), &[("delay", &i18n::duration(u64::from(r.delay_s)))]);
    if r.backoff && r.max_delay_s > r.delay_s { format!("{base}, {}", tf("bk.rt.doubling", &[("max", &i18n::duration(u64::from(r.max_delay_s)))])) } else { base }
}

/// "Inherited" or "Overridden".
pub(super) fn mark(own: bool) -> AnyView {
    if own { ui::chip(Tone::Info, ui::text(t("bk.ovr.own").to_string())) } else { ui::chip(Tone::Ok, ui::text(t("bk.ovr.inherited").to_string())) }
}

/// The global defaults: a drawer with the alert thresholds and the retry, applied on Save.
pub fn defaults_drawer(close: Callback<()>) -> AnyView {
    let remote = Remote::<BackupDefaults>::new(DEFAULTS);
    let fields = RwSignal::new(None::<(Fields, SpaceFields)>);
    // the SMB share of the versions: saved first, applied with the defaults (key `backup`)
    let share = super::versions_share::VersionsShareForm::new();
    Effect::new(move |_| {
        if let Some(d) = remote.data.get()
            && fields.get_untracked().is_none()
        {
            fields.set(Some((Fields::new(&d), SpaceFields::new(&d.space))));
        }
    });
    let busy = RwSignal::new(false);
    let error = RwSignal::new(None::<String>);
    let save = Callback::new(move |_| {
        let Some((f, sf)) = fields.get_untracked() else { return };
        if busy.get_untracked() {
            return;
        }
        // what this form does not show (a newer client's defaults) is kept
        #[allow(clippy::needless_update)]
        let d = BackupDefaults { alerts: f.alerts(), retry: f.retry(), space: sf.value(), ..remote.data.get_untracked().unwrap_or_default() };
        busy.set(true);
        error.set(None);
        spawn_local(async move {
            if let Err(e) = share.save().await {
                let _ = error.try_set(Some(e));
                let _ = busy.try_set(false);
                return;
            }
            match api::put::<_, BackupDefaults>(DEFAULTS, &d).await {
                Ok(_) => {
                    if crate::config::apply_now(&[crate::config::keys::BACKUP], error).await {
                        saved_applied();
                        close.try_run(());
                    }
                }
                Err(e) => {
                    let _ = error.try_set(Some(e.text()));
                }
            }
            let _ = busy.try_set(false);
        });
    });
    let body = remote.view(6, move || {
        let Some((f, sf)) = fields.get() else { return view! { <crate::ui::Skeleton lines=6 /> }.into_any() };
        view! {
            <form class="form" on:submit=move |ev| { ev.prevent_default(); save.run(()); }>
                <p class="field-help">{tr("bk.def.help")}</p>
                <h3 class="form-section">{tr("bk.al.title")}</h3>
                {growth_field(f)}
                {change_field(f)}
                <div class="form-row">
                    {spike_field(f)}
                    {baseline_field(f)}
                </div>
                <h3 class="form-section">{tr("bk.rt.title")}</h3>
                {retry_fields(f)}
                {super::restic_space::defaults_section(sf)}
                {share.view()}
                <button type="submit" hidden=true></button>
            </form>
        }
        .into_any()
    });
    let foot = save_bar(busy, Signal::derive(move || fields.with(Option::is_some)), "save", close, save, error);
    ui::drawer(Signal::derive(|| t("bk.def.title").to_string()), close, body, foot)
}

/// The header button of the tab that opens the defaults (one settings icon, G1b).
pub fn defaults_button(open: RwSignal<bool>) -> AnyView {
    view! {
        <button class="btn ghost" on:click=move |_| open.set(true)>
            <Icon icon=icons::SETTINGS size=16 /><span class="btn-label">{tr("bk.def.title")}</span>
        </button>
    }
    .into_any()
}

/// The job editor's overrides: per value "own" on or off; off shows the global default.
#[derive(Clone, Copy)]
pub struct OverrideDraft {
    own: [RwSignal<bool>; 5],
    f: Fields,
    base: JobOverrides,
}

impl OverrideDraft {
    /// `o`: the job's overrides; `eff`: the values it uses (the defaults where not own).
    pub fn new(o: &JobOverrides, eff: &BackupDefaults) -> Self {
        OverrideDraft {
            own: [o.growth_bytes.is_some(), o.change_pct.is_some(), o.spike_factor.is_some(), o.baseline_runs.is_some(), o.retry.is_some()].map(RwSignal::new),
            f: Fields::new(eff),
            base: *o,
        }
    }

    /// The overrides to save; fields this editor does not show are kept from the job.
    #[allow(clippy::needless_update)]
    pub fn value(&self) -> JobOverrides {
        let own = |i: usize| self.own[i].get_untracked();
        let a = self.f.alerts();
        JobOverrides {
            growth_bytes: own(0).then_some(a.growth_bytes),
            change_pct: own(1).then_some(a.change_pct),
            spike_factor: own(2).then_some(a.spike_factor),
            baseline_runs: own(3).then_some(a.baseline_runs),
            retry: own(4).then(|| self.f.retry()),
            ..self.base
        }
    }
}

/// The overrides section of the job editor; the inherited values are read from the global
/// defaults.
pub fn overrides_editor(d: OverrideDraft) -> AnyView {
    let remote = Remote::<BackupDefaults>::new(DEFAULTS);
    let def = move |f: fn(&BackupDefaults) -> String| Signal::derive(move || remote.data.with(|d| d.as_ref().map(f)).unwrap_or_else(|| ui::DASH.to_string()));
    let f = d.f;
    let rows = [
        ("bk.al.growth", def(|d| growth_text(d.alerts.growth_bytes)), growth_field(f)),
        ("bk.al.change", def(|d| pct_text(d.alerts.change_pct)), change_field(f)),
        ("bk.al.spike", def(|d| factor_text(d.alerts.spike_factor)), spike_field(f)),
        ("bk.al.baseline", def(|d| baseline_text(d.alerts.baseline_runs)), baseline_field(f)),
        ("bk.rt.title", def(|d| retry_text(&d.retry)), retry_fields(f)),
    ];
    rows.into_iter()
        .zip(d.own)
        .map(|((label, text, field), own)| {
            // a single field shows its own label once overridden; the retry group keeps its title
            let group = label == "bk.rt.title";
            view! {
                <div class="bkr-ovr">
                    <div class="bkr-ovr-head">
                        <span class="field-label" hidden=move || !group && own.get()>{tr(label)}</span>
                        {move || mark(own.get())}
                        <button type="button" class="btn ghost sm" on:click=move |_| own.update(|o| *o = !*o)>
                            {move || if own.get() { t("bk.ovr.use_default") } else { t("bk.ovr.override") }}
                        </button>
                    </div>
                    <div class="bkr-ovr-field" hidden=move || !own.get()>{field}</div>
                    <p class="small muted" hidden=move || own.get()>{move || tf("bk.ovr.default_is", &[("value", &text.get())])}</p>
                </div>
            }
        })
        .collect_view()
        .into_any()
}

/// The job drawer's list of the values the job uses, each marked inherited or overridden.
pub fn effective_section(v: &BackupJobView) -> AnyView {
    let e = &v.effective;
    let o = &v.job.overrides;
    let row = |label: &'static str, text: String, own: bool| {
        ui::kv(label, view! { <span class="chips"><span>{text}</span>{mark(own)}</span> }.into_any())
    };
    view! {
        <div class="sec-head"><h3 class="mini-title">{tr("bk.al.title")}</h3></div>
        <dl class="kvs">
            {row("bk.al.growth", growth_text(e.alerts.growth_bytes), o.growth_bytes.is_some())}
            {row("bk.al.change", pct_text(e.alerts.change_pct), o.change_pct.is_some())}
            {row("bk.al.spike", factor_text(e.alerts.spike_factor), o.spike_factor.is_some())}
            {row("bk.al.baseline", baseline_text(e.alerts.baseline_runs), o.baseline_runs.is_some())}
            {row("bk.rt.title", retry_text(&e.retry), o.retry.is_some())}
        </dl>
    }
    .into_any()
}
