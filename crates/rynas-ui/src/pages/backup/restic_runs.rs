//! Run statistics and change lists of a backup job (B1).
//!
//! - The run history (`GET …/runs?limit=&before=`, newest first, paged): when, result and
//!   attempt, files new / changed / removed, data added, the alerts the run raised, and the
//!   change list of the versions it wrote.
//! - The change list of a version against the previous version of the same source
//!   (`GET …/diff?to=`): a summary, a filter by kind and path, paging, and the whole list as a
//!   CSV download (`&format=csv`).

use leptos::prelude::*;
use leptos::task::spawn_local;
use rynas_api_types::backup::{AlertKind, BackupAlert, ChangeKind, DiffEntry, RunStats, SnapshotDiff};

use crate::api;
use crate::form::{In, segmented, text_field};
use crate::i18n::{self, t, tf, tn, tr};
use crate::icons;
use crate::toast::toast;
use crate::ui::{self, DlgKind, Tone};

const RUNS_PAGE: usize = 20;
const DIFF_PAGE: usize = 100;
const KINDS: &[(&str, &str)] = &[("all", "bk.diff.all"), ("added", "bk.diff.k.added"), ("removed", "bk.diff.k.removed"), ("changed", "bk.diff.k.changed"), ("metadata", "bk.diff.k.metadata")];

fn job_url(name: &str, rest: &str) -> String {
    format!("/api/v1/backup/restic/jobs/{}{rest}", api::encode(name))
}

fn short(id: &str) -> &str {
    id.get(..8).unwrap_or(id)
}

/// One alert in words: "Data added: 1.20 GB, above 500 MB" (files counted when `files`).
pub fn alert_text(a: &BackupAlert) -> String {
    // `files`: the value and the threshold count files, not bytes
    let fmt = |n: u64| if a.files { tn("bk.al.n_files", n, &[]) } else { i18n::bytes_si(n) };
    let key = match a.kind {
        AlertKind::Growth => "bk.al.growth_hit",
        AlertKind::FileChanges => "bk.al.files_hit",
        AlertKind::ChangeSpike => "bk.al.spike_hit",
    };
    tf(key, &[("value", &fmt(a.value)), ("limit", &fmt(a.threshold))])
}

/// The alerts of a run as warning notes.
pub fn alerts_view(alerts: &[BackupAlert]) -> AnyView {
    alerts.iter().map(|a| ui::note(Tone::Warn, icons::BELL_RING, ui::text(alert_text(a)))).collect_view().into_any()
}

/// "12 new · 3 changed · 1 removed".
pub fn files_text(r: &RunStats) -> String {
    tf("bk.run.files", &[("new", &i18n::count(r.files_new)), ("changed", &i18n::count(r.files_changed)), ("removed", &i18n::count(r.files_removed))])
}

/// The statistics of one run as key/value rows (the last run in the job drawer).
pub fn stats_kvs(r: &RunStats) -> AnyView {
    let took = r.ended_ms.checked_sub(r.started_ms).map(|ms| i18n::elapsed(ms / 1000));
    view! {
        <dl class="kvs">
            {ui::kv("bk.run.col.when", view! { <span class="cell-main"><span class="tnum">{i18n::datetime(r.started_ms)}</span>{took.map(|d| view! { <span class="cell-sub tnum">{d}</span> })}</span> }.into_any())}
            {ui::kv_text("bk.run.col.files", files_text(r), "")}
            {ui::kv_text("bk.run.total", tf("bk.run.total_text", &[("files", &i18n::count(r.files_total)), ("size", &i18n::bytes(r.bytes_total))]), "tnum")}
            {ui::kv_text("bk.run.col.added", tf("bk.run.added_text", &[("size", &i18n::bytes(r.bytes_added)), ("stored", &i18n::bytes(r.bytes_added_packed))]), "tnum")}
        </dl>
    }
    .into_any()
}

fn run_row(r: &RunStats, diff: Callback<Vec<String>>) -> AnyView {
    let took = r.ended_ms.checked_sub(r.started_ms).map(|ms| i18n::elapsed(ms / 1000));
    let (tone, state) = if r.ok { (Tone::Ok, "sch.run.ok") } else { (Tone::Err, "bk.failed") };
    let attempt = (r.attempt > 1).then(|| tf("bk.run.attempt", &[("n", &i18n::count(u64::from(r.attempt)))]));
    let alerts = r.alerts.iter().map(|a| view! { <span class="cell-sub warn-text bk-wrap">{alert_text(a)}</span> }).collect_view();
    let error = r.error.clone().map(ui::tech_detail);
    let versions = r.snapshots.clone();
    let has = !versions.is_empty();
    let when = i18n::datetime(r.started_ms);
    let label = ui::verb_name("bk.diff.open", &when);
    ui::row(vec![
        ui::cell("bk.run.col.when", "", view! { <div class="cell-main"><span class="tnum">{when.clone()}</span>{took.map(|d| view! { <span class="cell-sub tnum">{d}</span> })}</div> }.into_any()),
        ui::cell("bk.run.col.result", "", view! {
            <div class="cell-main">
                <div class="chips">{ui::status(tone, t(state).to_string())}</div>
                {attempt.map(|a| view! { <span class="cell-sub">{a}</span> })}
                {alerts}
                {error}
            </div>
        }
        .into_any()),
        ui::cell("bk.run.col.files", "", view! { <div class="cell-main"><span>{files_text(r)}</span><span class="cell-sub tnum">{tn("bk.run.of_files", r.files_total, &[])}</span></div> }.into_any()),
        ui::cell("bk.run.col.added", "num", view! { <span class="tnum">{i18n::bytes(r.bytes_added)}</span> }.into_any()),
        ui::actions(ui::icon_btn(icons::FILE_DIFF, label, false, Signal::stored(!has), Callback::new(move |_| diff.run(versions.clone())))),
    ])
}

/// The run history of a job, newest first, `RUNS_PAGE` at a time. `diff` opens the change
/// list of a run's versions.
pub fn runs_section(name: String, diff: Callback<Vec<String>>) -> AnyView {
    let rows = RwSignal::new(Vec::<RunStats>::new());
    let state = RwSignal::new(None::<Result<(), String>>);
    let more = RwSignal::new(false);
    let loading_more = RwSignal::new(false);
    let fetch = StoredValue::new({
        let name = name.clone();
        move |before: Option<u64>| {
            let url = format!("{}?limit={RUNS_PAGE}{}", job_url(&name, "/runs"), before.map(|b| format!("&before={b}")).unwrap_or_default());
            loading_more.set(true);
            spawn_local(async move {
                let r = api::get::<Vec<RunStats>>(&url).await;
                let _ = loading_more.try_set(false);
                match r {
                    Ok(list) => {
                        let _ = more.try_set(list.len() == RUNS_PAGE);
                        let _ = rows.try_update(|v| {
                            if before.is_none() {
                                v.clear();
                            }
                            v.extend(list);
                        });
                        let _ = state.try_set(Some(Ok(())));
                    }
                    Err(e) => {
                        let _ = state.try_set(Some(Err(e.text())));
                    }
                }
            });
        }
    });
    fetch.with_value(|f| f(None));
    let body = move || match state.get() {
        None => view! { <crate::ui::Skeleton lines=3 /> }.into_any(),
        Some(Err(e)) if rows.with(Vec::is_empty) => ui::error_box_text(e, Callback::new(move |_| fetch.with_value(|f| f(None)))),
        _ if rows.with(Vec::is_empty) => ui::empty_line("bk.run.none"),
        _ => {
            let list = rows.get();
            view! {
                {ui::table("", &["bk.run.col.when", "bk.run.col.result", "bk.run.col.files", "#bk.run.col.added", ""], list.iter().map(|r| run_row(r, diff)).collect())}
                {move || more.get().then(|| view! {
                    <div class="btn-row">
                        <button type="button" class="btn ghost sm" disabled=move || loading_more.get()
                            on:click=move |_| { let b = rows.with_untracked(|v| v.last().map(|r| r.started_ms)); fetch.with_value(|f| f(b)); }>
                            {crate::form::spinner(loading_more)}{tr("bk.run.older")}
                        </button>
                    </div>
                })}
            }
            .into_any()
        }
    };
    view! {
        <div class="sec-head"><h3 class="mini-title">{tr("bk.run.title")}</h3></div>
        {body}
    }
    .into_any()
}

fn kind_key(k: ChangeKind) -> &'static str {
    match k {
        ChangeKind::Added => "bk.diff.k.added",
        ChangeKind::Removed => "bk.diff.k.removed",
        ChangeKind::Changed => "bk.diff.k.changed",
        ChangeKind::Metadata => "bk.diff.k.metadata",
        ChangeKind::TypeChanged => "bk.diff.k.type",
    }
}

fn kind_tone(k: ChangeKind) -> Tone {
    match k {
        ChangeKind::Added => Tone::Ok,
        ChangeKind::Removed => Tone::Err,
        ChangeKind::Changed | ChangeKind::TypeChanged => Tone::Warn,
        ChangeKind::Metadata => Tone::Info,
    }
}

fn kinds_param(filter: &str) -> &'static str {
    match filter {
        "added" => "added",
        "removed" => "removed",
        "changed" => "changed,type_changed",
        "metadata" => "metadata",
        _ => "",
    }
}

fn size_text(e: &DiffEntry) -> String {
    if e.dir {
        return ui::DASH.to_string();
    }
    match (e.size_before, e.size_after) {
        (Some(a), Some(b)) if a != b => tf("bk.diff.size_change", &[("before", &i18n::bytes(a)), ("after", &i18n::bytes(b))]),
        (_, Some(b)) => i18n::bytes(b),
        (Some(a), None) => i18n::bytes(a),
        (None, None) => ui::DASH.to_string(),
    }
}

#[derive(Clone)]
enum DiffAnswer {
    List(SnapshotDiff),
    Unavailable,
    Failed(String),
}

/// The change list of one of `versions` (a run writes one per source) against the previous
/// version of its source: filtered by kind and path on the NAS, a page at a time ("Show
/// more" continues `after` the last path), the CSV with the same filter.
pub fn diff_dialog(name: String, versions: Vec<String>, close: Callback<()>) -> AnyView {
    let to = RwSignal::new(versions.first().cloned().unwrap_or_default());
    let answer = RwSignal::new(None::<DiffAnswer>);
    let kind = RwSignal::new("all".to_string());
    let filter = RwSignal::new(String::new());
    let again = RwSignal::new(0u32);
    let more_busy = RwSignal::new(false);
    let seq = StoredValue::new(0u64);
    let n = name.clone();
    // the query of the list shown: version, kinds and path filter (the server filters, and
    // its summary counts the whole filtered list)
    let query = move |extra: &str| {
        let mut q = format!("?to={}", api::encode(&to.get_untracked()));
        let k = kinds_param(&kind.get_untracked());
        if !k.is_empty() {
            q.push_str(&format!("&kinds={}", api::encode(k)));
        }
        let f = filter.with_untracked(|f| f.trim().to_string());
        if !f.is_empty() {
            q.push_str(&format!("&filter={}", api::encode(&f)));
        }
        q.push_str(extra);
        q
    };
    Effect::new(move |_| {
        again.track();
        to.track();
        kind.track();
        let typed = filter.with(|f| !f.is_empty());
        seq.update_value(|s| *s += 1);
        let mine = seq.get_value();
        let url = format!("{}{}", job_url(&n, "/diff"), query(&format!("&limit={DIFF_PAGE}")));
        spawn_local(async move {
            // typing in the filter: wait for a pause
            if typed {
                api::sleep(350).await;
            }
            if seq.try_get_value() != Some(mine) {
                return;
            }
            let r = api::get::<SnapshotDiff>(&url).await;
            if seq.try_get_value() != Some(mine) {
                return;
            }
            let a = match r {
                Ok(d) => DiffAnswer::List(d),
                Err(e) if e.status() == 501 || e.code() == "not_available" => DiffAnswer::Unavailable,
                Err(e) => DiffAnswer::Failed(e.text()),
            };
            let _ = answer.try_set(Some(a));
        });
    });
    let n_more = name.clone();
    let load_more = Callback::new(move |_: ()| {
        let Some(after) = answer.with_untracked(|a| match a {
            Some(DiffAnswer::List(d)) => d.entries.last().map(|e| e.path.clone()),
            _ => None,
        }) else {
            return;
        };
        let mine = seq.get_value();
        let url = format!("{}{}", job_url(&n_more, "/diff"), query(&format!("&limit={DIFF_PAGE}&after={}", api::encode(&after))));
        more_busy.set(true);
        spawn_local(async move {
            let r = api::get::<SnapshotDiff>(&url).await;
            let _ = more_busy.try_set(false);
            if seq.try_get_value() != Some(mine) {
                return;
            }
            match r {
                Ok(next) => {
                    let _ = answer.try_update(|a| {
                        if let Some(DiffAnswer::List(d)) = a {
                            d.entries.extend(next.entries);
                            d.truncated = next.truncated;
                        }
                    });
                }
                Err(e) => toast(Tone::Err, e.text()),
            }
        });
    });
    let picker = (versions.len() > 1).then(|| {
        let buttons = versions
            .iter()
            .map(|v| {
                let (v1, v2) = (v.clone(), v.clone());
                view! {
                    <button type="button" class="btn ghost sm mono" aria-pressed=move || (to.with(|c| *c == v1)).to_string() on:click=move |_| to.set(v2.clone())>{short(v).to_string()}</button>
                }
            })
            .collect_view();
        view! { <div class="btn-row" role="group" aria-label=tr("bk.diff.version")>{buttons}</div> }
    });
    let controls = view! {
        {segmented("bk.diff.kind", KINDS, kind.into(), Callback::new(move |v| kind.set(v)))}
        {text_field("bk.diff.filter", filter.into(), Callback::new(move |v| filter.set(v)), Signal::derive(|| None::<String>), In { placeholder: "/volume1/docs", mono: true, maxlength: 256, ..In::default() })}
    };
    let content = move || match answer.get() {
        None => view! { <crate::ui::Skeleton lines=6 /> }.into_any(),
        Some(DiffAnswer::Unavailable) => ui::empty_line("bk.diff.unavailable"),
        Some(DiffAnswer::Failed(e)) => ui::error_box_text(e, Callback::new(move |_| again.update(|n| *n += 1))),
        Some(DiffAnswer::List(d)) => {
            let s = d.summary;
            let total = s.added + s.removed + s.changed + s.metadata;
            let from = if d.from.is_empty() { t("bk.diff.first").to_string() } else { tf("bk.diff.from", &[("from", short(&d.from)), ("to", short(&d.to))]) };
            let summary = view! {
                <p class="small muted mono">{from}</p>
                <div class="chips">
                    {ui::chip(Tone::Ok, ui::text(tn("bk.diff.n_added", s.added, &[])))}
                    {ui::chip(Tone::Err, ui::text(tn("bk.diff.n_removed", s.removed, &[])))}
                    {ui::chip(Tone::Warn, ui::text(tn("bk.diff.n_changed", s.changed, &[])))}
                    {ui::chip(Tone::Info, ui::text(tn("bk.diff.n_metadata", s.metadata, &[])))}
                </div>
                <p class="small muted tnum">{tf("bk.diff.bytes", &[("added", &i18n::bytes(s.bytes_added)), ("removed", &i18n::bytes(s.bytes_removed))])}</p>
            };
            if d.entries.is_empty() {
                let filtered = kind.with_untracked(|k| k != "all") || filter.with_untracked(|f| !f.trim().is_empty());
                return view! { {summary}{ui::empty_line(if filtered { "bk.diff.no_match" } else { "bk.diff.none" })} }.into_any();
            }
            let shown = d.entries.len() as u64;
            let rows = d
                .entries
                .iter()
                .map(|e| {
                    ui::row(vec![
                        ui::cell("bk.diff.col.path", "", view! { <span class="mono small bk-wrap">{e.path.clone()}{e.dir.then_some("/")}</span> }.into_any()),
                        ui::cell("bk.diff.col.change", "", ui::chip(kind_tone(e.kind), ui::text(t(kind_key(e.kind)).to_string()))),
                        ui::cell("bk.diff.col.size", "num", view! { <span class="tnum">{size_text(e)}</span> }.into_any()),
                    ])
                })
                .collect::<Vec<_>>();
            view! {
                {summary}
                {ui::table("", &["bk.diff.col.path", "bk.diff.col.change", "#bk.diff.col.size"], rows)}
                <div class="btn-row">
                    {d.truncated.then(|| view! {
                        <button type="button" class="btn ghost sm" disabled=move || more_busy.get() on:click=move |_| load_more.run(())>{crate::form::spinner(more_busy)}{tr("bk.more")}</button>
                    })}
                    <span class="small muted">{tf("bk.shown_of", &[("shown", &i18n::count(shown)), ("total", &i18n::count(total.max(shown)))])}</span>
                </div>
            }
            .into_any()
        }
    };
    let n2 = name.clone();
    let csv_busy = RwSignal::new(false);
    let csv = move |_| {
        let id = to.get_untracked();
        let url = format!("{}{}", job_url(&n2, "/diff"), query("&format=csv"));
        let file = format!("{}-{}.csv", n2, short(&id));
        csv_busy.set(true);
        spawn_local(async move {
            if let Err(e) = api::download(&url, &file).await {
                // two downloads at once at most: a friendly word instead of the code
                toast(Tone::Err, if e.status() == 429 { t("bk.diff.busy").to_string() } else { e.text() });
            }
            let _ = csv_busy.try_set(false);
        });
    };
    let can_csv = move || answer.with(|a| matches!(a, Some(DiffAnswer::List(d)) if !d.entries.is_empty()));
    let body = view! {
        {picker}
        {controls}
        {content}
    }
    .into_any();
    let foot = view! {
        <button type="button" class="btn ghost" disabled=move || csv_busy.get() || !can_csv() on:click=csv>
            {crate::form::spinner_icon(csv_busy.into(), icons::DOWNLOAD)}{tr("bk.diff.csv")}
        </button>
        {ui::close_foot(close)}
    }
    .into_any();
    ui::dialog(DlgKind::WideDrawer, Signal::derive(move || tf("bk.diff.title", &[("name", &name)])), close, body, Some(foot))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn e(kind: ChangeKind) -> DiffEntry {
        DiffEntry { path: "/a".into(), kind, dir: false, size_before: Some(1), size_after: Some(2), mtime_ms: None }
    }

    #[test]
    fn kind_filter() {
        assert_eq!(kinds_param("changed"), "changed,type_changed");
        assert_eq!(kinds_param("all"), "");
        assert!(!size_text(&e(ChangeKind::Changed)).is_empty());
    }
}
