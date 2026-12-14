//! B1 per-run statistics and change lists in rynasd (package C —
//! docs/backup/b1-work-packages.md): the run's numbers into the history
//! ([`rynas_backup::history`]) and the status, the runs list, and the change list between
//! two versions (JSON, or CSV streamed from the worker).
//!
//! The files removed of a run need each source's previous version: the latest version an
//! earlier run wrote of it, which [`history::remember_latest`] keeps (the worker takes the
//! same one as the backup's parent).

use std::sync::{Arc, OnceLock};

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use rynas_api_types::backup::{
    ChangeKind, DIFF_LIMIT_DEFAULT, DIFF_LIMIT_MAX, RunStats, SnapshotEntry, WorkerEvent, WorkerOp,
};
use rynas_api_types::error_codes;
use rynas_backup::repo::repo_spec;
use rynas_backup::{history, status};
use serde::Deserialize;

use super::{
    ResticSvc, RsState, applied_job, check_inner_path, check_name, check_snapshot_id, read_op_cached, scope_of, svc,
};
use crate::ops::{Error, Res};
use crate::protection::{blocking, invalid};

/// Stores a finished run (ok or failed, not cancelled) in the history and the status, and
/// answers it for the alerts. `written`: the versions the run wrote.
pub(super) fn record(
    s: &ResticSvc,
    job: &str,
    started_ms: u64,
    written: &[SnapshotEntry],
    result: &Result<(), String>,
) -> Option<RunStats> {
    let state_dir = &s.prot.state_dir;
    // the previous version of each source (files removed): the latest one an earlier run
    // wrote, remembered by the history (the worker's parent of that source)
    let previous = history::latest_per_source(state_dir, job);
    let mut run = history::stats_of(started_ms, rynas_tasks::now_ms(), written, &previous);
    if let Err(e) = result {
        run.ok = false;
        run.error = Some(e.chars().take(500).collect());
    }
    if let Err(e) = history::push(state_dir, job, run.clone()) {
        tracing::warn!("backup {job}: run history not written: {e}");
    }
    if !written.is_empty()
        && let Err(e) = history::remember_latest(state_dir, job, written)
    {
        tracing::warn!("backup {job}: latest versions not written: {e}");
    }
    let mut st = status::read(state_dir, job);
    st.last_run_stats = Some(run.clone());
    let _ = status::write(state_dir, job, &st);
    Some(run)
}

#[derive(Deserialize)]
pub(super) struct RunsQuery {
    #[serde(default)]
    limit: Option<usize>,
    /// `started_ms` of the last run of the previous page.
    #[serde(default)]
    before: Option<u64>,
}

/// `GET /v1/backup/restic/jobs/{name}/runs?limit=&before=`: newest first (A17: limit 50 by
/// default, at most 500).
pub(super) async fn runs(
    State(st): State<RsState>,
    Path(name): Path<String>,
    Query(q): Query<RunsQuery>,
) -> Res<Json<Vec<RunStats>>> {
    let s = svc(&st)?;
    check_name(&name)?;
    let limit = q.limit.unwrap_or(50);
    if !(1..=500).contains(&limit) {
        return Err(invalid("limit 1 to 500").field("limit"));
    }
    let list = blocking(&s.prot, move |p| Ok(history::read(&p.state_dir, &name))).await?;
    Ok(Json(
        list.into_iter()
            .filter(|r| q.before.is_none_or(|b| r.started_ms < b))
            .take(limit)
            .collect(),
    ))
}

#[derive(Deserialize)]
pub(super) struct DiffQuery {
    to: String,
    #[serde(default)]
    from: Option<String>,
    #[serde(default)]
    limit: Option<u32>,
    /// `csv`: the whole list as a CSV download.
    #[serde(default)]
    format: Option<String>,
    /// The next page: the lines after this path (the last one of the previous page).
    #[serde(default)]
    after: Option<String>,
    /// Only paths containing this text (ignoring case).
    #[serde(default)]
    filter: Option<String>,
    /// Only these kinds, comma separated (`added,removed,changed,metadata,type_changed`).
    #[serde(default)]
    kinds: Option<String>,
}

/// `GET /v1/backup/restic/jobs/{name}/diff?to=&from=&limit=&after=&filter=&kinds=&format=csv`:
/// one page of the change list (JSON, read through the worker within the read timeout,
/// kept per repository), or every line as a CSV download.
pub(super) async fn diff(
    State(st): State<RsState>,
    Path(name): Path<String>,
    Query(q): Query<DiffQuery>,
) -> Res<Response> {
    let s = svc(&st)?;
    check_name(&name)?;
    check_snapshot_id(&q.to)?;
    if let Some(f) = &q.from {
        check_snapshot_id(f)?;
    }
    let csv = match q.format.as_deref() {
        None | Some("") | Some("json") => false,
        Some("csv") => true,
        Some(_) => return Err(invalid("format: json or csv").field("format")),
    };
    let limit = q.limit.unwrap_or(DIFF_LIMIT_DEFAULT);
    if !(1..=DIFF_LIMIT_MAX).contains(&limit) {
        return Err(invalid(format!("limit 1 to {DIFF_LIMIT_MAX}")).field("limit"));
    }
    let after = q.after.filter(|a| !a.is_empty());
    if let Some(a) = &after {
        check_inner_path(a).map_err(|e| e.field("after"))?;
    }
    let filter = q.filter.unwrap_or_default();
    if filter.chars().count() > 256 || filter.chars().any(char::is_control) {
        return Err(invalid("filter: at most 256 characters").field("filter"));
    }
    let kinds = parse_kinds(q.kinds.as_deref().unwrap_or(""))?;
    let op = WorkerOp::Diff {
        to: q.to.clone(),
        from: q.from,
        limit,
        csv,
        scope: Some(scope_of(&s, &name).await),
        after: if csv { None } else { after },
        filter,
        kinds,
    };
    if csv {
        return csv_download(&s, &name, &q.to, op).await;
    }
    // the versions never change: a page is kept per repository like a folder listing
    let key = format!("diff:{}", serde_json::to_string(&op).unwrap_or_default());
    match read_op_cached(&s, &name, op, &key).await? {
        WorkerEvent::Diffed { diff } => Ok(Json(diff).into_response()),
        _ => Err(Error::internal("unexpected answer")),
    }
}

/// `added,removed` → the kinds (empty: every kind).
fn parse_kinds(text: &str) -> Res<Vec<ChangeKind>> {
    let mut kinds = Vec::new();
    for k in text.split(',').map(str::trim).filter(|k| !k.is_empty()) {
        let kind: ChangeKind = serde_json::from_value(serde_json::Value::String(k.to_string()))
            .map_err(|_| invalid(format!("unknown kind {k:?}")).field("kinds"))?;
        if !kinds.contains(&kind) {
            kinds.push(kind);
        }
    }
    Ok(kinds)
}

/// CSV downloads running at once (each one a worker walking two whole trees).
const CSV_AT_ONCE: usize = 2;

/// The whole change list as CSV, streamed from the worker's standard output (never whole in
/// rynasd's memory; its events come on its standard error). An error before the first line
/// (an unknown version, an unreachable repository) is answered as an error, not a download.
async fn csv_download(s: &Arc<ResticSvc>, name: &str, to: &str, op: WorkerOp) -> Res<Response> {
    static SLOTS: OnceLock<Arc<tokio::sync::Semaphore>> = OnceLock::new();
    let permit = SLOTS
        .get_or_init(|| Arc::new(tokio::sync::Semaphore::new(CSV_AT_ONCE)))
        .clone()
        .try_acquire_owned()
        .map_err(|_| {
            Error::new(
                StatusCode::TOO_MANY_REQUESTS,
                error_codes::RATE_LIMITED,
                "two change lists are downloading: wait for one to finish".into(),
            )
        })?;
    let (job, sec) = {
        let (s2, n) = (s.clone(), name.to_string());
        blocking(&s.prot, move |_| applied_job(&s2, &n)).await?
    };
    let req = s.request(name, repo_spec(&job.destination, &sec, job.bandwidth_kib), op);
    let (argv, _) = rynas_backup::runner::command(&s.launch, name, &req, None).map_err(Error::internal)?;
    let child = tokio::process::Command::new(&argv[0])
        .args(&argv[1..])
        .env_clear()
        .env("PATH", "/usr/sbin:/usr/bin:/sbin:/bin")
        .env("LANG", "C.UTF-8")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| Error::internal(format!("cannot start the worker: {e}")))?;
    let body = serde_json::to_vec(&req).map_err(Error::internal)?;
    let (stream, _) = crate::pc_agent::maint::from_worker(child, &body, false, permit).await?;
    let mut r = Response::new(axum::body::Body::from_stream(stream));
    let hd = r.headers_mut();
    hd.insert(header::CONTENT_TYPE, HeaderValue::from_static("text/csv; charset=utf-8"));
    if let Ok(v) = HeaderValue::from_str(&csv_disposition(name, to)) {
        hd.insert(header::CONTENT_DISPOSITION, v);
    }
    Ok(r)
}

/// `attachment; filename="<job>-<first 8 of the version>.csv"` (job names and ids are ASCII).
fn csv_disposition(job: &str, to: &str) -> String {
    let to8: String = to.chars().take(8).collect();
    format!("attachment; filename=\"{job}-{to8}.csv\"")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kinds_and_file_name() {
        assert!(parse_kinds("").unwrap().is_empty());
        assert_eq!(
            parse_kinds("added, type_changed,added").unwrap(),
            vec![ChangeKind::Added, ChangeKind::TypeChanged]
        );
        assert!(parse_kinds("added,renamed").is_err());
        assert_eq!(csv_disposition("docs", "0123456789abcdef"), "attachment; filename=\"docs-01234567.csv\"");
    }
}
