//! Verification of a backup job (B1): the rotating data verification and its coverage
//! ("100 % of the data read in the last 12 months"), the last verification, and the
//! restore-only state a check with errors puts the job in, with Acknowledge.

use leptos::prelude::*;
use leptos::task::spawn_local;
use rynas_api_types::backup::{
    BackupJobView, CheckReadEstimate, RESTORE_TEST_FILES_MAX, RESTORE_TEST_MIB_MAX, RestoreOnly, RestoreOnlyCause, RestoreTestResult, VERIFY_SLICES,
};

use crate::api;
use crate::form::{number_field, switch};
use crate::i18n::{self, t, tf, tn, tr};
use crate::icons::{self, Icon};
use crate::toast::toast;
use crate::ui::{self, Confirm, Tone, confirm};

/// The editor's verification fields: the months of a full pass (0: random share, as before)
/// and the time limit of one check in minutes (0: none).
/// `estimate`: what the scheduled checks would read back, shown only for a destination that
/// may charge for it (recomputed while editing).
pub fn settings_fields(months: RwSignal<String>, limit_min: RwSignal<String>, estimate: Signal<Option<String>>) -> AnyView {
    view! {
        <div class="form-row">
            {number_field("bk.vf.months", Some("bk.vf.months_help"), months.into(), Callback::new(move |v| months.set(v)), 0, 120)}
            {number_field("bk.vf.limit", Some("bk.vf.limit_help"), limit_min.into(), Callback::new(move |v| limit_min.set(v)), 0, 10_080)}
        </div>
        {move || estimate.get().map(|e| ui::note(Tone::Info, icons::INFO, ui::text(e)))}
    }
    .into_any()
}

/// The data the scheduled checks read back, in words (`None`: no scheduled check reads any).
pub fn estimate_text(e: CheckReadEstimate) -> Option<String> {
    if e.per_check_bytes == 0 && e.per_month_bytes == 0 {
        return None;
    }
    let key = if e.upper_bound { "bk.vf.traffic_most" } else { "bk.vf.traffic" };
    Some(tf(key, &[("check", &i18n::bytes(e.per_check_bytes)), ("month", &i18n::bytes(e.per_month_bytes))]))
}

/// The restore-only banner of a job: what happened, the errors (English, as the check wrote
/// them) and Acknowledge (a confirmation, then `POST …/acknowledge`). `done` after success.
pub fn restore_only_banner(name: String, ro: RestoreOnly, done: Callback<()>) -> AnyView {
    let ask = RwSignal::new(false);
    let cause = t(match ro.cause {
        RestoreOnlyCause::Check => "bk.ro.cause.check",
        RestoreOnlyCause::Verify => "bk.ro.cause.verify",
    });
    let text = tf("bk.ro.text", &[("when", &i18n::datetime(ro.since_ms)), ("cause", cause)]);
    let errors = (!ro.errors.is_empty()).then(|| ui::tech_detail(ro.errors.join("\n")));
    let n = name.clone();
    let dialog = move || {
        ask.get().then(|| {
            let busy = RwSignal::new(false);
            let error = RwSignal::new(None::<String>);
            let close = Callback::new(move |_| ask.set(false));
            let n2 = n.clone();
            confirm(Confirm {
                title: tf("bk.ro.ask", &[("name", &n)]),
                text: t("bk.ro.ask_text").to_string(),
                action: "bk.ro.ack",
                danger: false,
                extra: None,
                typed: Signal::stored(None),
                busy,
                error,
                on_confirm: Callback::new(move |_| {
                    busy.set(true);
                    let n3 = n2.clone();
                    spawn_local(async move {
                        let url = format!("/api/v1/backup/restic/jobs/{}/acknowledge", api::encode(&n3));
                        let r = api::post_empty::<()>(&url, None).await;
                        let _ = busy.try_set(false);
                        match r {
                            Ok(()) => {
                                toast(Tone::Ok, tf("bk.ro.acked", &[("name", &n3)]));
                                close.try_run(());
                                done.try_run(());
                            }
                            Err(e) => {
                                let _ = error.try_set(Some(e.text()));
                            }
                        }
                    });
                }),
                on_cancel: close,
            })
        })
    };
    view! {
        <div class="notice err bkr-ro" role="alert">
            <Icon icon=icons::SHIELD_ALERT size=16 />
            <div class="notice-text cell-main">
                <span class="strong">{tr("bk.ro.title")}</span>
                <span>{text}</span>
                {errors}
                <div class="btn-row">
                    <button type="button" class="btn ghost sm" on:click=move |_| ask.set(true)>{tr("bk.ro.ack")}</button>
                </div>
            </div>
        </div>
        {dialog}
    }
    .into_any()
}

/// The verification section of the job drawer: coverage, the last verification, the next
/// slice, the last check. `check` opens the check dialog (on the title row).
pub fn section(v: &BackupJobView, check: Callback<()>, running: Signal<bool>) -> AnyView {
    let st = &v.status;
    let m = v.job.maintenance;
    let coverage = match v.coverage {
        Some(c) if c.total_slices > 0 => {
            let pct = f64::from(c.slices_read) * 100.0 / f64::from(c.total_slices);
            let tone = if c.slices_read >= c.total_slices { Tone::Ok } else { Tone::Warn };
            let text = tn("bk.vf.coverage", u64::from(c.window_months), &[("pct", &i18n::pct(pct))]);
            view! {
                <div class="bkr-cov">
                    <span>{text}</span>
                    <ui::Meter pct=Signal::stored(pct) tone=Signal::stored(tone) />
                </div>
                <dl class="kvs">
                    {ui::kv_text("bk.vf.oldest", ui::when(c.oldest_read_ms), "tnum")}
                </dl>
            }
            .into_any()
        }
        _ if m.check_every_days == 0 => view! { <p class="small muted">{tr("bk.vf.off")}</p> }.into_any(),
        _ => view! { <p class="small muted">{tf("bk.vf.random", &[("pct", &i18n::pct(f64::from(m.check_read_percent)))])}</p> }.into_any(),
    };
    let vs = &st.verify;
    let last = (vs.last_slices > 0).then(|| {
        let text = last_text(vs);
        ui::kv("bk.vf.last", view! {
            <span class="cell-main">
                <span>{text}</span>
                {vs.last_stopped_at_limit.then(|| view! { <span class="cell-sub">{tr("bk.vf.stopped")}</span> })}
            </span>
        }
        .into_any())
    });
    let rotating = m.verify_months > 0;
    let next = rotating.then(|| ui::kv_text("bk.vf.next", tf("bk.vf.slice", &[("n", &i18n::count(u64::from(vs.next_slice) + 1)), ("total", &i18n::count(u64::from(VERIFY_SLICES)))]), "tnum"));
    let full = (rotating || vs.last_full_pass_ms.is_some()).then(|| ui::kv_text("bk.vf.full", ui::when(vs.last_full_pass_ms), "tnum"));
    let last_check = match (st.last_check_ms, st.last_check_ok) {
        (Some(ms), Some(true)) => view! { <span class="cell-main">{ui::status(Tone::Ok, t("bk.vf.no_errors").to_string())}<span class="cell-sub tnum">{i18n::datetime(ms)}</span></span> }.into_any(),
        (Some(ms), _) => view! { <span class="cell-main">{ui::status(Tone::Err, t("bk.vf.errors").to_string())}<span class="cell-sub tnum">{i18n::datetime(ms)}</span></span> }.into_any(),
        (None, _) => view! { <span class="muted">{tr("bk.never")}</span> }.into_any(),
    };
    let limit = (m.check_time_limit_s > 0).then(|| ui::kv_text("bk.vf.limit_short", i18n::duration(u64::from(m.check_time_limit_s)), "tnum"));
    let traffic = v
        .coverage
        .and_then(|c| c.read_estimate)
        .filter(|_| v.job.destination.paid_egress())
        .and_then(estimate_text)
        .map(|text| ui::kv_text("bk.vf.traffic_label", text, ""));
    let name = v.job.name.clone();
    view! {
        <div class="sec-head">
            <h3 class="mini-title">{tr("bk.vf.title")}</h3>
            <div class="sec-head-actions">
                <button type="button" class="btn ghost sm" disabled=move || running.get() on:click=move |_| check.run(()) aria-label=ui::verb_name("bk.check", &name)>
                    <Icon icon=icons::SHIELD_CHECK size=14 />{tr("bk.check")}
                </button>
            </div>
        </div>
        {coverage}
        <dl class="kvs">
            {ui::kv("bk.vf.last_check", last_check)}
            {traffic}
            {last}
            {next}
            {full}
            {limit}
        </dl>
    }
    .into_any()
}

/// The last verification's figures; slices that held no data (a small repository cut in
/// 256 slices) say so instead of a bare "0 B".
fn last_text(vs: &rynas_api_types::backup::VerifyState) -> String {
    let slices = i18n::count(u64::from(vs.last_slices));
    let time = i18n::duration(vs.last_duration_s);
    if vs.last_read_bytes == 0 {
        return tf("bk.vf.last_text_empty", &[("slices", &slices), ("time", &time)]);
    }
    tf("bk.vf.last_text", &[("slices", &slices), ("size", &i18n::bytes(vs.last_read_bytes)), ("time", &time)])
}

// ---- B6 (part 3): the monthly restore test ----

/// The editor's restore test fields: on (default), files sampled, MiB at most.
pub fn restore_test_fields(on: RwSignal<bool>, files: RwSignal<String>, mib: RwSignal<String>) -> AnyView {
    view! {
        {switch("bk.rtest.enabled", Some("bk.rtest.enabled_help"), on.into(), Callback::new(move |v| on.set(v)))}
        <Show when=move || on.get()>
            <div class="form-row">
                {number_field("bk.rtest.files", None, files.into(), Callback::new(move |v| files.set(v)), 1, i64::from(RESTORE_TEST_FILES_MAX))}
                {number_field("bk.rtest.mib", None, mib.into(), Callback::new(move |v| mib.set(v)), 1, i64::from(RESTORE_TEST_MIB_MAX))}
            </div>
        </Show>
    }
    .into_any()
}

/// The last restore test in a few words, and its tone (`None`: never run).
pub fn restore_test_line(r: Option<&RestoreTestResult>) -> Option<(Tone, String)> {
    let r = r?;
    let when = i18n::short_when(r.ms);
    Some(if r.error.is_some() {
        (Tone::Warn, tf("bk.rtest.line_error", &[("when", &when)]))
    } else if r.mismatched > 0 {
        (Tone::Err, tn("bk.rtest.line_bad", u64::from(r.mismatched), &[("when", &when)]))
    } else {
        (Tone::Ok, tn("bk.rtest.line_ok", u64::from(r.checked), &[("when", &when)]))
    })
}

/// The restore test section of the job drawer: the last test (files compared, differing,
/// skipped, the paths) and Test now (task `backup.restore-test`; `done` reloads the jobs).
pub fn restore_test_section(v: &BackupJobView, running: Signal<bool>, done: Callback<()>) -> AnyView {
    let settings = v.job.restore_test;
    let last = v.status.restore_test.clone();
    let testing = RwSignal::new(false);
    let name = v.job.name.clone();
    let n1 = name.clone();
    let test_now = move |_| {
        testing.set(true);
        let n = n1.clone();
        spawn_local(async move {
            let url = format!("/api/v1/backup/restic/jobs/{}/restore-test", api::encode(&n));
            match api::start_task(&url, None).await {
                Ok(task) => match crate::tasks::follow(&task).await {
                    Ok(t2) if t2.status == rynas_api_types::TaskStatus::Ok => toast(Tone::Ok, t("bk.rtest.passed").to_string()),
                    Ok(t2) => toast(Tone::Err, crate::tasks::task_error(&t2)),
                    Err(_) => {}
                },
                Err(e) => toast(Tone::Err, e.text()),
            }
            let _ = testing.try_set(false);
            done.try_run(());
        });
    };
    let schedule = if settings.enabled {
        tf("bk.rtest.schedule", &[("files", &i18n::count(u64::from(settings.files))), ("size", &i18n::bytes(u64::from(settings.max_mib) << 20))])
    } else {
        t("bk.rtest.off").to_string()
    };
    let result = match &last {
        None => view! { <span class="muted">{tr("bk.never")}</span> }.into_any(),
        Some(r) => {
            let (tone, text) = restore_test_line(Some(r)).unwrap_or((Tone::Ok, String::new()));
            view! { <span class="cell-main">{ui::status(tone, text)}{r.manual.then(|| view! { <span class="cell-sub">{tr("bk.rtest.manual")}</span> })}</span> }.into_any()
        }
    };
    let details = last.as_ref().filter(|r| r.error.is_none()).map(|r| {
        let against = t(if r.against_snapshot { "bk.rtest.against_snapshot" } else { "bk.rtest.against_live" });
        let figures = tf("bk.rtest.figures", &[
            ("checked", &i18n::count(u64::from(r.checked))),
            ("bad", &i18n::count(u64::from(r.mismatched))),
            ("skipped", &i18n::count(u64::from(r.skipped))),
            ("size", &i18n::bytes(r.bytes)),
        ]);
        view! {
            {ui::kv_text("bk.rtest.compared", figures, "tnum")}
            {ui::kv_text("bk.rtest.against", against.to_string(), "")}
        }
    });
    let error = last.as_ref().and_then(|r| r.error.clone()).map(|e| ui::kv("bk.rtest.problem", ui::tech_detail(e)));
    let bad = last.as_ref().filter(|r| !r.mismatches.is_empty()).map(|r| {
        ui::note(Tone::Err, icons::TRIANGLE_ALERT, view! {
            <div class="cell-main">
                <span class="strong">{tr("bk.rtest.bad_title")}</span>
                <span class="bk-wrap">{tr("bk.rtest.bad_text")}</span>
                {ui::tech_detail(r.mismatches.join("\n"))}
            </div>
        }.into_any())
    });
    let skipped = last.as_ref().filter(|r| !r.skipped_paths.is_empty()).map(|r| {
        view! { <p class="small muted bk-wrap">{tr("bk.rtest.skipped_help")}</p>{ui::tech_detail(r.skipped_paths.join("\n"))} }
    });
    view! {
        <div class="sec-head">
            <h3 class="mini-title">{tr("bk.rtest.title")}</h3>
            <div class="sec-head-actions">
                <button type="button" class="btn ghost sm" disabled=move || running.get() || testing.get() on:click=test_now aria-label=ui::verb_name("bk.rtest.test_now", &name)>
                    {crate::form::spinner_icon(testing.into(), icons::SHIELD_CHECK)}{tr("bk.rtest.test_now")}
                </button>
            </div>
        </div>
        <p class="small muted">{schedule}</p>
        {bad}
        <dl class="kvs">
            {ui::kv("bk.rtest.last", result)}
            {details}
            {error}
        </dl>
        {skipped}
    }
    .into_any()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slices_without_data_say_so() {
        let vs = rynas_api_types::backup::VerifyState { last_slices: 3, last_read_bytes: 0, last_duration_s: 40, ..Default::default() };
        let empty = last_text(&vs);
        assert!(empty.contains("no data"), "{empty}");
        assert!(!empty.contains("0 B"), "{empty}");
        let read = last_text(&rynas_api_types::backup::VerifyState { last_read_bytes: 2048, ..vs });
        assert!(!read.contains("no data") && read.contains("KiB"), "{read}");
    }
}
