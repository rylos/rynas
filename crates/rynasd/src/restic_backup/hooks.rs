//! B2 hooks and database dumps in rynasd (package B — docs/backup/b2-work-packages.md):
//! the commands of an app run inside its containers (`docker exec`, argv only), with their
//! time limits and modes, and the dumps written into the app's staging folder (PostgreSQL and
//! MariaDB inside their containers with the commands of [`rynas_backup::dumps`], SQLite with
//! the online backup API on the host). `POST /v1/backup/apps/{stack}/test` tries an app's
//! presets without a backup.
//!
//! Rules (docs/backup/plan.md "B2 API"): `essential` fails the run, `optional` warns,
//! `async` is not waited for; an `after_*` hook runs after a failure only with `always`;
//! hooks get `RYNAS_HOOK`, `RYNAS_JOB`, `RYNAS_STACK` and (after) `RYNAS_RESULT`; their
//! output goes to the task log with the secrets of the job hidden. The `after_backup` hooks
//! a run owes run with a token of their own (a cancelled run still runs its `always` ones,
//! each within its time limit); the `always` ones of a run cut short by a rynasd stop are
//! recorded in the run's state before the first before-hook and run at the next start.

use std::collections::{HashSet, VecDeque};
use std::path::{Path as FsPath, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::Json;
use axum::extract::rejection::JsonRejection;
use axum::extract::{Path, State};
use axum::http::HeaderMap;
use axum::response::Response;
use rynas_api_types::backup::{
    AppBackup, AppFolder, AppHook, DbDump, DbEngine, DumpRecord, HookCondition, HookMode, HookPoint,
};
use rynas_backup::dumps;
use rynas_tasks::{CancellationToken, Cmd, CmdError, CmdOutput, TaskCtx};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use super::apps::PlannedApp;
use super::{RsState, json_body, started, svc};
use crate::ops::{Res, user};
use crate::protection::invalid;

/// Free space a dump always leaves on the staging folder's volume.
const RESERVE: u64 = 512 << 20;
/// Free space is looked at again after this many bytes of a dump.
const FREE_CHECK_EVERY: u64 = 64 << 20;
/// A dump that prints nothing for this long is stopped.
const DUMP_STALL: Duration = Duration::from_secs(3600);
/// Time limit of the short commands of a preset (version, list, size).
const SHORT: Duration = Duration::from_secs(120);
/// How long a SQLite backup waits for a database another process holds locked.
const SQLITE_BUSY: Duration = Duration::from_secs(120);
/// Stops a command in its container: `TERM`, up to 5 s, then `KILL` (`$1`: its pid there).
const KILL_SH: &str = r#"kill -TERM "$1" 2>/dev/null || exit 0
for i in 1 2 3 4 5; do sleep 1; kill -0 "$1" 2>/dev/null || exit 0; done
kill -KILL "$1" 2>/dev/null; exit 0"#;

/// Where log lines go: the task log (a collector in the tests).
pub(super) type LogFn = Arc<dyn Fn(&str) + Send + Sync>;

/// The `docker` CLI as the hooks and dumps use it (the program is a fake in the tests).
#[derive(Clone)]
struct Exec {
    docker: std::ffi::OsString,
    log: LogFn,
    cancel: CancellationToken,
    /// Where the system's files are: `/`, or the dry root of `--dry-system` (a SQLite file
    /// is read below it and named by its system path).
    root: PathBuf,
}

impl Exec {
    fn of(ctx: &TaskCtx) -> Self {
        let c = ctx.clone();
        Exec {
            docker: "docker".into(),
            log: Arc::new(move |l: &str| c.log(l)),
            cancel: ctx.token().clone(),
            root: "/".into(),
        }
    }

    /// The same with a token of its own: the hooks a run owes run even after its task was
    /// cancelled (each one stops at its own time limit, every docker call has one too).
    fn detached(&self) -> Self {
        Exec { cancel: CancellationToken::new(), ..self.clone() }
    }

    /// Outside any task (rynasd's start): the real `docker`, the lines to `log`.
    fn detached_with(log: LogFn) -> Self {
        Exec { docker: "docker".into(), log, cancel: CancellationToken::new(), root: "/".into() }
    }

    /// The same, with the system's files below `root`.
    fn below(mut self, root: &FsPath) -> Self {
        self.root = root.to_path_buf();
        self
    }

    fn log(&self, l: &str) {
        (self.log)(l)
    }

    /// The running container of `service` in `stack` (the first, with replicas).
    async fn container(&self, stack: &str, service: &str) -> Result<String, String> {
        let o = Cmd::new(&self.docker)
            .args(["ps", "-q", "--no-trunc", "--filter"])
            .arg(format!("label=com.docker.compose.project={stack}"))
            .arg("--filter")
            .arg(format!("label=com.docker.compose.service={service}"))
            .timeout(Duration::from_secs(30))
            .run(Some(&self.cancel), None)
            .await
            .map_err(|e| format!("docker ps: {e}"))?;
        if !o.success() {
            return Err(format!("docker ps: {}", last_err(&o)));
        }
        o.stdout
            .split_whitespace()
            .next()
            .map(str::to_string)
            .ok_or_else(|| format!("service {service} of app {stack} is not running"))
    }

    /// The mounts of container `id`: (host source, container destination).
    async fn mounts(&self, id: &str) -> Result<Vec<(String, String)>, String> {
        let o = Cmd::new(&self.docker)
            .args(["inspect", "--format", "{{json .Mounts}}", id])
            .timeout(Duration::from_secs(30))
            .run(Some(&self.cancel), None)
            .await
            .map_err(|e| format!("docker inspect: {e}"))?;
        if !o.success() {
            return Err(format!("docker inspect: {}", last_err(&o)));
        }
        let v: serde_json::Value =
            serde_json::from_str(o.stdout.trim()).map_err(|e| format!("docker inspect: {e}"))?;
        Ok(v.as_array()
            .into_iter()
            .flatten()
            .filter_map(|m| Some((m["Source"].as_str()?.to_string(), m["Destination"].as_str()?.to_string())))
            .collect())
    }

    /// `docker exec [-e env…] id argv…`, its output captured. `show`: each line goes to the
    /// log after this prefix, secrets hidden. A command that prints its pid
    /// ([`dumps::PID_MARK`]) is stopped inside the container at its time limit or on a
    /// cancel. A non-zero exit is an `Ok` output (the caller decides).
    async fn run(
        &self,
        id: &str,
        env: &[String],
        argv: &[String],
        timeout: Duration,
        show: Option<&str>,
    ) -> Result<CmdOutput, String> {
        let pid = Mutex::new(None::<u32>);
        let sink = |l: &str| {
            if let Some(p) = l.strip_prefix("stderr: ").and_then(|l| l.strip_prefix(dumps::PID_MARK)) {
                let mut g = pid.lock().unwrap_or_else(|p| p.into_inner());
                if g.is_none() {
                    *g = p.trim().parse().ok();
                }
                return;
            }
            if let Some(prefix) = show {
                self.log(&format!("{prefix}{}", dumps::redact(l)));
            }
        };
        let mut cmd = Cmd::new(&self.docker).arg("exec");
        for e in env {
            cmd = cmd.arg("-e").arg(e);
        }
        let cmd = cmd.arg(id).args(argv).timeout(timeout);
        match cmd.run(Some(&self.cancel), Some(&sink)).await {
            Ok(o) => Ok(o),
            Err(e) => {
                let p = *pid.lock().unwrap_or_else(|p| p.into_inner());
                if matches!(e, CmdError::Timeout(_) | CmdError::Cancelled | CmdError::Stalled(_))
                    && let Some(p) = p
                {
                    self.kill_inside(id, p).await;
                }
                Err(e.to_string())
            }
        }
    }

    /// A short command of a preset: its standard output, or why it failed.
    async fn capture(&self, id: &str, argv: &[String]) -> Result<String, String> {
        let o = self.run(id, &[], argv, SHORT, None).await?;
        if o.success() { Ok(o.stdout) } else { Err(last_err(&o)) }
    }

    /// Stops process `pid` of container `id` (the `docker exec` client stopping does not).
    async fn kill_inside(&self, id: &str, pid: u32) {
        let r = Cmd::new(&self.docker)
            .args(["exec", id, "sh", "-c", KILL_SH, "rynas"])
            .arg(pid.to_string())
            .timeout(Duration::from_secs(20))
            .run(None, None)
            .await;
        if !matches!(&r, Ok(o) if o.success()) {
            self.log(&format!("warning: process {pid} in container {} may still run", short_id(id)));
        }
    }

    /// `docker exec id argv…` with its standard output copied into `out`; answers the
    /// bytes. `guard`: the staging folder whose volume must keep [`RESERVE`] free. A
    /// non-zero exit, a cancel, no output for [`DUMP_STALL`] or a full volume fail it, and
    /// the command is stopped inside the container.
    async fn stream(
        &self,
        id: &str,
        argv: &[String],
        out: &mut (dyn AsyncWrite + Unpin + Send),
        guard: Option<&FsPath>,
    ) -> Result<u64, String> {
        let mut child = tokio::process::Command::new(&self.docker)
            .arg("exec")
            .arg(id)
            .args(argv)
            .env("LC_ALL", "C")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0)
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| format!("cannot start docker: {e}"))?;
        let mut stdout = child.stdout.take().ok_or("no output")?;
        let stderr = child.stderr.take().ok_or("no error output")?;
        let pid = Arc::new(Mutex::new(None::<u32>));
        let tail = Arc::new(Mutex::new(VecDeque::<String>::new()));
        let errs = {
            let (pid, tail) = (pid.clone(), tail.clone());
            tokio::spawn(async move {
                let mut lines = tokio::io::BufReader::new(stderr).lines();
                while let Ok(Some(l)) = lines.next_line().await {
                    if let Some(p) = l.strip_prefix(dumps::PID_MARK) {
                        let mut g = pid.lock().unwrap_or_else(|p| p.into_inner());
                        if g.is_none() {
                            *g = p.trim().parse().ok();
                            continue;
                        }
                    }
                    let mut t = tail.lock().unwrap_or_else(|p| p.into_inner());
                    if t.len() == 20 {
                        t.pop_front();
                    }
                    t.push_back(l);
                }
            })
        };
        let mut buf = vec![0u8; 1 << 18];
        let (mut total, mut checked) = (0u64, 0u64);
        let res: Result<(), String> = loop {
            let n = tokio::select! {
                r = stdout.read(&mut buf) => match r {
                    Ok(n) => n,
                    Err(e) => break Err(format!("reading the dump: {e}")),
                },
                _ = self.cancel.cancelled() => break Err("cancelled".into()),
                _ = tokio::time::sleep(DUMP_STALL) => {
                    break Err(format!("stopped: no output for {} minutes", DUMP_STALL.as_secs() / 60))
                }
            };
            if n == 0 {
                break Ok(());
            }
            if let Err(e) = out.write_all(&buf[..n]).await {
                break Err(format!("writing the dump: {e}"));
            }
            total += n as u64;
            if let Some(g) = guard
                && total - checked >= FREE_CHECK_EVERY
            {
                checked = total;
                if free_bytes(g).is_some_and(|f| f < RESERVE) {
                    break Err(format!("stopped: the volume of {} is almost full", g.display()));
                }
            }
        };
        let res = match res {
            Ok(()) => out.flush().await.map_err(|e| format!("writing the dump: {e}")),
            Err(e) => Err(e),
        };
        if let Err(e) = res {
            let p = *pid.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(p) = p {
                self.kill_inside(id, p).await;
            }
            let _ = child.kill().await;
            errs.abort();
            return Err(e);
        }
        let status = match tokio::time::timeout(Duration::from_secs(60), child.wait()).await {
            Ok(Ok(s)) => s,
            Ok(Err(e)) => return Err(format!("docker: {e}")),
            Err(_) => {
                let _ = child.kill().await;
                return Err("the dump closed its output but did not end".into());
            }
        };
        let _ = errs.await;
        if status.success() {
            return Ok(total);
        }
        let t = tail.lock().unwrap_or_else(|p| p.into_inner());
        let last = t.iter().rev().find(|l| !l.trim().is_empty()).cloned().unwrap_or_default();
        Err(match status.code() {
            Some(c) => format!("exit code {c}: {}", dumps::redact(&last)),
            None => "killed by a signal".into(),
        })
    }
}

/// The last meaningful line of a failed command's error output.
fn last_err(o: &CmdOutput) -> String {
    let l = o
        .stderr
        .lines()
        .rev()
        .find(|l| !l.trim().is_empty() && !l.starts_with(dumps::PID_MARK))
        .unwrap_or_default();
    match o.code {
        Some(c) if l.is_empty() => format!("exit code {c}"),
        Some(c) => format!("exit code {c}: {}", dumps::redact(l.trim())),
        None => "killed by a signal".into(),
    }
}

fn short_id(id: &str) -> &str {
    &id[..id.len().min(12)]
}

/// Bytes free for an unprivileged writer on the volume of `p`.
fn free_bytes(p: &FsPath) -> Option<u64> {
    let s = nix::sys::statvfs::statvfs(p).ok()?;
    Some(s.blocks_available() as u64 * s.fragment_size() as u64)
}

fn point_name(p: HookPoint) -> &'static str {
    match p {
        HookPoint::BeforeBackup => "before_backup",
        HookPoint::AfterBackup => "after_backup",
        HookPoint::AfterRestore => "after_restore",
    }
}

fn engine_name(e: DbEngine) -> &'static str {
    match e {
        DbEngine::Postgres => "PostgreSQL",
        DbEngine::Mariadb => "MariaDB",
        DbEngine::Sqlite => "SQLite",
    }
}

/// Runs the hooks of `app` at `point`. `ok`: the result so far for `after_*` points
/// (`None` before; `Some(false)` runs only the hooks with `always`). An `essential` hook
/// that fails is the answer: before, the next hooks do not run; after, they still do and
/// the first failure is answered. An `optional` one becomes a warning, an `async` one is
/// started and not waited for (its end is logged).
pub(super) async fn run_hooks(
    point: HookPoint,
    app: &AppBackup,
    job: &str,
    ok: Option<bool>,
    ctx: &TaskCtx,
    warnings: &mut Vec<String>,
) -> Result<(), String> {
    hooks_with(&Exec::of(ctx), point, app, job, ok, warnings).await
}

/// The `before_backup` hooks of one app of a run. Its `before_ran` is set before the first
/// one starts: once one began (an app's maintenance mode switched on, say), its
/// `after_backup` hooks with `always` are owed even when a later before-hook fails, the way
/// pre/post hooks pair in other backup tools.
pub(super) async fn before_hooks(
    a: &mut PlannedApp,
    job: &str,
    ctx: &TaskCtx,
    warnings: &mut Vec<String>,
) -> Result<(), String> {
    before_with(&Exec::of(ctx), a, job, warnings).await
}

async fn before_with(ex: &Exec, a: &mut PlannedApp, job: &str, warnings: &mut Vec<String>) -> Result<(), String> {
    a.before_ran = true;
    hooks_with(ex, HookPoint::BeforeBackup, &a.app, job, None, warnings).await
}

/// The `after_backup` hooks of the apps whose before-hooks began ([`before_hooks`]), by
/// their condition, with the run's `result` so far: after a failure (a before-hook that
/// failed included) only the hooks with `always` run, never `success_only` (it would act
/// on a backup that was not made); an essential one that fails turns a success into a
/// failure. They run even when the run's task was cancelled (a token of their own, each
/// hook within its time limit). Answers the run's result.
pub(super) async fn after_hooks(
    apps: &[PlannedApp],
    job: &str,
    result: Result<(), String>,
    ctx: &TaskCtx,
    warnings: &mut Vec<String>,
) -> Result<(), String> {
    after_with(&Exec::of(ctx), apps, job, result, warnings).await
}

async fn after_with(
    ex: &Exec,
    apps: &[PlannedApp],
    job: &str,
    mut result: Result<(), String>,
    warnings: &mut Vec<String>,
) -> Result<(), String> {
    // owed even after a cancel of the run: their own token, each hook bounded by its time limit
    let ex = &ex.detached();
    for a in apps.iter().filter(|a| a.before_ran) {
        let r = hooks_with(ex, HookPoint::AfterBackup, &a.app, job, Some(result.is_ok()), warnings).await;
        if let Err(e) = r
            && result.is_ok()
        {
            result = Err(e);
        }
    }
    result
}

/// What of `app` a run owes once its before-hooks began, even when rynasd stops before
/// its end: the app with only its `after_backup` hooks with `always` (`None`: it has none).
pub(super) fn owed_after_hooks(app: &AppBackup) -> Option<AppBackup> {
    let hooks: Vec<AppHook> = app
        .hooks
        .iter()
        .filter(|h| h.point == HookPoint::AfterBackup && h.condition == HookCondition::Always)
        .cloned()
        .collect();
    (!hooks.is_empty()).then(|| AppBackup { hooks, dumps: Vec::new(), ..app.clone() })
}

/// At rynasd's start, the hooks a run of `job` cut short by a stop owed
/// ([`owed_after_hooks`], recorded in the run's state): run as after a failed run
/// (`RYNAS_RESULT=failed`), their output in the log through `log`. Answers the failures
/// (the administrator is told by the caller).
pub(super) async fn run_owed(job: &str, apps: &[AppBackup], log: LogFn) -> Vec<String> {
    owed_with(&Exec::detached_with(log), job, apps).await
}

async fn owed_with(ex: &Exec, job: &str, apps: &[AppBackup]) -> Vec<String> {
    let mut failures = Vec::new();
    for a in apps {
        let mut warnings = Vec::new();
        if let Err(e) = hooks_with(ex, HookPoint::AfterBackup, a, job, Some(false), &mut warnings).await {
            failures.push(e);
        }
        failures.extend(warnings);
    }
    failures
}

async fn hooks_with(
    ex: &Exec,
    point: HookPoint,
    app: &AppBackup,
    job: &str,
    ok: Option<bool>,
    warnings: &mut Vec<String>,
) -> Result<(), String> {
    let after = point != HookPoint::BeforeBackup;
    let failed_run = after && ok == Some(false);
    let mut first_err = None;
    for h in app.hooks.iter().filter(|h| h.point == point) {
        let what = format!("app {}: {} hook {:?} in {}", app.stack, point_name(point), h.command[0], h.service);
        if failed_run && h.condition == HookCondition::SuccessOnly {
            ex.log(&format!("{what}: not run, the run failed (it runs only after a success)"));
            continue;
        }
        let mut env = vec![
            format!("RYNAS_HOOK={}", point_name(point)),
            format!("RYNAS_JOB={job}"),
            format!("RYNAS_STACK={}", app.stack),
        ];
        if after {
            env.push(format!("RYNAS_RESULT={}", if failed_run { "failed" } else { "ok" }));
        }
        if h.mode == HookMode::Async {
            ex.log(&format!("{what}: started, not waited for"));
            let (ex, h, stack) = (ex.clone(), h.clone(), app.stack.clone());
            tokio::spawn(async move {
                match one_hook(&ex, &stack, &h, &env, &what).await {
                    Ok(()) => ex.log(&format!("{what}: done")),
                    Err(e) => ex.log(&format!("warning: {what}: {e}")),
                }
            });
            continue;
        }
        match one_hook(ex, &app.stack, h, &env, &what).await {
            Ok(()) => ex.log(&format!("{what}: done")),
            Err(e) if h.mode == HookMode::Optional => {
                let m = format!("{what}: {e}");
                ex.log(&format!("warning: {m}"));
                warnings.push(m);
            }
            Err(e) => {
                let m = format!("{what}: {e}");
                ex.log(&format!("error: {m}"));
                if !after {
                    return Err(m);
                }
                first_err.get_or_insert(m);
            }
        }
    }
    first_err.map_or(Ok(()), Err)
}

/// One hook in its service's running container, within its time limit.
async fn one_hook(ex: &Exec, stack: &str, h: &AppHook, env: &[String], what: &str) -> Result<(), String> {
    let id = ex.container(stack, &h.service).await?;
    ex.log(&format!("{what}: running"));
    let timeout = Duration::from_secs(h.timeout_s.into());
    let prefix = format!("  {}: ", h.service);
    let mut argv: Vec<String> = vec!["sh".into(), "-c".into(), dumps::HOOK_SH.into(), "rynas-hook".into()];
    argv.extend(h.command.iter().cloned());
    let mut o = ex.run(&id, env, &argv, timeout, Some(&prefix)).await?;
    // an image without sh: run the command alone (it cannot be stopped inside then)
    if matches!(o.code, Some(126 | 127)) && o.stderr.contains("exec: \"sh\"") {
        ex.log(&format!("{what}: the image has no sh, run without it"));
        o = ex.run(&id, env, &h.command, timeout, Some(&prefix)).await?;
    }
    match o.code {
        Some(0) => Ok(()),
        Some(c) => Err(format!("exit code {c}")),
        None => Err("killed by a signal".into()),
    }
}

/// Writes the dumps of `app` into `staging/dumps/` and answers what was written (sizes,
/// tool versions). `folders`: the app's folders (a SQLite file must be in one of them).
/// The first dump that fails fails the call (its partial file removed). `root`: where the
/// system's files are (`/`, or the dry root of `--dry-system`).
pub(super) async fn run_dumps(
    app: &AppBackup,
    folders: &[AppFolder],
    staging: &FsPath,
    root: &FsPath,
    ctx: &TaskCtx,
) -> Result<Vec<DumpRecord>, String> {
    let ex = Exec::of(ctx).below(root);
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for d in &app.dumps {
        out.extend(one_dump(&ex, &app.stack, d, folders, Some(staging), &mut seen).await?);
    }
    Ok(out)
}

/// The files of preset `d`: written below `staging`, or (`None`, a test) read and thrown
/// away.
async fn one_dump(
    ex: &Exec,
    stack: &str,
    d: &DbDump,
    folders: &[AppFolder],
    staging: Option<&FsPath>,
    seen: &mut HashSet<String>,
) -> Result<Vec<DumpRecord>, String> {
    let what = format!("app {stack}: {} dump of {}", engine_name(d.engine), d.service);
    let r = dump_inner(ex, stack, d, folders, staging, seen, &what).await;
    r.map_err(|e| format!("{what}: {e}"))
}

async fn dump_inner(
    ex: &Exec,
    stack: &str,
    d: &DbDump,
    folders: &[AppFolder],
    staging: Option<&FsPath>,
    seen: &mut HashSet<String>,
    what: &str,
) -> Result<Vec<DumpRecord>, String> {
    let id = ex.container(stack, &d.service).await?;
    if d.engine == DbEngine::Sqlite {
        return Ok(vec![sqlite_dump(ex, &id, d, folders, staging, seen, what).await?]);
    }
    let version = match dumps::version_argv(d) {
        Some(a) => dumps::parse_version(&ex.capture(&id, &a).await.map_err(|e| format!("the dump tool: {e}"))?),
        None => String::new(),
    };
    let listed = match dumps::list_argv(d) {
        Some(a) if d.databases.is_empty() => {
            dumps::parse_databases(&ex.capture(&id, &a).await.map_err(|e| format!("listing the databases: {e}"))?)?
        }
        _ => Vec::new(),
    };
    if let (Some(st), Some(a)) = (staging, dumps::size_argv(d)) {
        match ex.capture(&id, &a).await.ok().as_deref().and_then(dumps::parse_size) {
            Some(size) => {
                // a PostgreSQL custom dump is compressed: about half the data at most
                let need = if d.engine == DbEngine::Postgres { size / 2 } else { size } + RESERVE;
                if let Some(free) = free_bytes(st)
                    && free < need
                {
                    return Err(format!(
                        "not enough free space for the dump: {} MiB free, about {} MiB needed",
                        free >> 20,
                        need >> 20
                    ));
                }
            }
            None => ex.log(&format!("{what}: database size unknown, free space checked while it runs")),
        }
    }
    let mut out = Vec::new();
    for f in dumps::dump_files(d, &listed) {
        if !seen.insert(f.file.clone()) {
            return Err(format!("two dumps of the app write {}", f.file));
        }
        let argv = dumps::dump_argv(d, if f.globals { None } else { f.database.as_deref() });
        let started = Instant::now();
        let bytes = match staging {
            Some(st) => {
                let path = st.join(&f.file);
                let mut file = create_dump_file(&path).await?;
                let r = ex.stream(&id, &argv, &mut file, Some(st)).await;
                if r.is_err() {
                    drop(file);
                    let _ = tokio::fs::remove_file(&path).await;
                }
                r?
            }
            None => ex.stream(&id, &argv, &mut tokio::io::sink(), None).await?,
        };
        ex.log(&format!(
            "{what}: {} {} in {:.1} s",
            f.file,
            super::bytes(bytes),
            started.elapsed().as_secs_f32()
        ));
        out.push(DumpRecord {
            engine: d.engine,
            service: d.service.clone(),
            database: f.database,
            file: f.file,
            bytes,
            tool_version: version.clone(),
            globals: f.globals,
        });
    }
    Ok(out)
}

/// A new dump file (0600, its folders 0700).
async fn create_dump_file(path: &FsPath) -> Result<tokio::fs::File, String> {
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
    let p = path.to_path_buf();
    let f = tokio::task::spawn_blocking(move || {
        if let Some(dir) = p.parent() {
            std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
        }
        std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&p)
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(tokio::fs::File::from_std(f))
}

/// The SQLite online backup of the preset's file, found on the host through the
/// container's mounts; it must be in one of the app's `folders` (not checked by a test,
/// which only reads it).
async fn sqlite_dump(
    ex: &Exec,
    id: &str,
    d: &DbDump,
    folders: &[AppFolder],
    staging: Option<&FsPath>,
    seen: &mut HashSet<String>,
    what: &str,
) -> Result<DumpRecord, String> {
    let mounts = ex.mounts(id).await?;
    let host = dumps::host_path(&d.path, &mounts)
        .ok_or_else(|| format!("{} is not in a folder or volume of the container", d.path))?;
    // below a dry root Docker may name the file either way: read below the root, named by
    // its system path (the app's folders are system paths too)
    let sys = super::apps::to_host(&ex.root, &host);
    let read = super::apps::real_of(&ex.root, &sys);
    let real = std::fs::canonicalize(&read).map_err(|e| format!("{sys}: {e}"))?;
    if staging.is_some()
        && !folders
            .iter()
            .any(|f| std::fs::canonicalize(super::apps::real_of(&ex.root, &f.path)).is_ok_and(|p| real.starts_with(p)))
    {
        return Err(format!("{sys} is not in a folder the app's backup reads"));
    }
    let f = dumps::dump_files(d, &[]).remove(0);
    if !seen.insert(f.file.clone()) {
        return Err(format!("two dumps of the app write {}", f.file));
    }
    let dst = staging.map(|st| st.join(&f.file));
    if let Some(st) = staging {
        let size = |p: PathBuf| std::fs::metadata(p).map(|m| m.len()).unwrap_or(0);
        let need = size(real.clone()) + size(PathBuf::from(format!("{}-wal", real.display()))) + RESERVE;
        if let Some(free) = free_bytes(st)
            && free < need
        {
            return Err(format!("not enough free space for the dump: {} MiB free, {} MiB needed", free >> 20, need >> 20));
        }
    }
    let started = Instant::now();
    let cancel = ex.cancel.clone();
    let src = real.clone();
    let bytes = tokio::task::spawn_blocking(move || sqlite_backup(&src, dst.as_deref(), &cancel))
        .await
        .map_err(|e| e.to_string())?;
    let bytes = match bytes {
        Ok(b) => b,
        Err(e) => {
            if let Some(st) = staging {
                let _ = std::fs::remove_file(st.join(&f.file));
            }
            return Err(e);
        }
    };
    ex.log(&format!(
        "{what}: {} ({sys}) {} in {:.1} s",
        f.file,
        super::bytes(bytes),
        started.elapsed().as_secs_f32()
    ));
    Ok(DumpRecord {
        engine: DbEngine::Sqlite,
        service: d.service.clone(),
        database: None,
        file: f.file,
        bytes,
        tool_version: format!("SQLite {}", rusqlite::version()),
        globals: false,
    })
}

/// Copies the live database `src` into `dst` with SQLite's online backup in one step (a
/// consistent copy: a writer of a WAL database is not blocked, a rollback-journal one
/// waits for it). `None`: only reads it (a test) and answers its size. The `-wal` and
/// `-shm` files SQLite may create are given the database file's owner, so the app can
/// still open them.
fn sqlite_backup(src: &FsPath, dst: Option<&FsPath>, cancel: &CancellationToken) -> Result<u64, String> {
    use std::os::unix::fs::MetadataExt;
    let side = |ext: &str| PathBuf::from(format!("{}-{ext}", src.display()));
    let before: Vec<bool> = ["wal", "shm"].iter().map(|e| side(e).exists()).collect();
    let owner = std::fs::metadata(src).map_err(|e| e.to_string())?;
    let result = sqlite_copy(src, dst, cancel);
    for (ext, existed) in ["wal", "shm"].iter().zip(before) {
        let p = side(ext);
        if !existed
            && let Ok(m) = std::fs::metadata(&p)
            && (m.uid() != owner.uid() || m.gid() != owner.gid())
        {
            let _ = std::os::unix::fs::chown(&p, Some(owner.uid()), Some(owner.gid()));
        }
    }
    result
}

/// The copy of [`sqlite_backup`] (or, without `dst`, the size of the database).
fn sqlite_copy(src: &FsPath, dst: Option<&FsPath>, cancel: &CancellationToken) -> Result<u64, String> {
    use rusqlite::backup::{Backup, StepResult};
    use rusqlite::{Connection, OpenFlags};
    let s = Connection::open_with_flags(src, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX)
        .map_err(|e| e.to_string())?;
    s.busy_timeout(Duration::from_secs(10)).map_err(|e| e.to_string())?;
    let Some(dst) = dst else {
        let n: i64 = s
            .query_row("SELECT page_count * page_size FROM pragma_page_count(), pragma_page_size()", [], |r| r.get(0))
            .map_err(|e| e.to_string())?;
        return Ok(n.max(0) as u64);
    };
    if let Some(dir) = dst.parent() {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir).map_err(|e| e.to_string())?;
    }
    let _ = std::fs::remove_file(dst);
    {
        use std::os::unix::fs::OpenOptionsExt;
        std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(dst).map_err(|e| e.to_string())?;
    }
    let mut t = Connection::open(dst).map_err(|e| e.to_string())?;
    {
        let b = Backup::new(&s, &mut t).map_err(|e| e.to_string())?;
        let start = Instant::now();
        loop {
            if cancel.is_cancelled() {
                return Err("cancelled".to_string());
            }
            match b.step(-1).map_err(|e| e.to_string())? {
                StepResult::Done => break,
                StepResult::More => {}
                StepResult::Busy | StepResult::Locked if start.elapsed() < SQLITE_BUSY => {
                    std::thread::sleep(Duration::from_millis(200))
                }
                _ => return Err(format!("the database stayed locked for {} s", SQLITE_BUSY.as_secs())),
            }
        }
    }
    // a copy that is a database on its own: no journal beside it
    t.pragma_update(None, "journal_mode", "DELETE").map_err(|e| e.to_string())?;
    t.close().map_err(|(_, e)| e.to_string())?;
    std::fs::metadata(dst).map(|m| m.len()).map_err(|e| e.to_string())
}

/// `POST /v1/backup/apps/{stack}/test` (`AppBackup`): 202 `TaskStarted` (task
/// `backup.app_test`): each dump preset run into a discarding sink (size, tool version) and
/// each hook's service checked to be running; nothing is written. The task fails when one
/// of them does.
pub(super) async fn test_app(
    State(st): State<RsState>,
    h: HeaderMap,
    Path(stack): Path<String>,
    body: Result<Json<AppBackup>, JsonRejection>,
) -> Res<Response> {
    let (s, who) = (svc(&st)?, user(&h)?);
    let mut app = json_body(body)?;
    if app.stack != stack {
        return Err(invalid(format!("the body is about app {:?}, not {stack:?}", app.stack)));
    }
    rynas_backup::apps::validate(&mut app).map_err(invalid)?;
    let dry = s.dry;
    let id = s.prot.ops.tasks.spawn("backup.app_test", &who, move |ctx| async move {
        if dry {
            ctx.log("dry system: Docker is not used, nothing was tried");
            return Ok(());
        }
        test_with(&Exec::of(&ctx), &app).await
    })?;
    Ok(started(id))
}

async fn test_with(ex: &Exec, app: &AppBackup) -> Result<(), String> {
    let mut failed = Vec::new();
    let mut seen = HashSet::new();
    for d in &app.dumps {
        match one_dump(ex, &app.stack, d, &[], None, &mut seen).await {
            Ok(recs) => {
                for r in recs {
                    ex.log(&format!("{}: {} {}", r.file, super::bytes(r.bytes), r.tool_version));
                }
            }
            Err(e) => {
                ex.log(&format!("error: {e}"));
                failed.push(e);
            }
        }
    }
    for h in &app.hooks {
        match ex.container(&app.stack, &h.service).await {
            Ok(id) => ex.log(&format!(
                "app {}: {} hook {:?}: service {} runs (container {})",
                app.stack,
                point_name(h.point),
                h.command[0],
                h.service,
                short_id(&id)
            )),
            Err(e) => {
                let m = format!("app {}: {} hook {:?}: {e}", app.stack, point_name(h.point), h.command[0]);
                ex.log(&format!("error: {m}"));
                failed.push(m);
            }
        }
    }
    match failed.len() {
        0 => Ok(()),
        1 => Err(failed.remove(0)),
        n => Err(format!("{n} problems, the first: {}", failed[0])),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rynas_api_types::backup::AppFolderRole;
    use std::os::unix::fs::PermissionsExt;

    /// A fake `docker`: `ps` answers `cid-<service>` (none for service `down`), `inspect`
    /// the mounts in `mounts.json`, `exec` runs the command here with the `-e` variables,
    /// the container's own variables (the database passwords) and fake database tools
    /// first in `PATH`. Every call is appended to `calls`.
    struct Fake {
        dir: tempfile::TempDir,
        lines: Arc<Mutex<Vec<String>>>,
    }

    const FAKE: &str = r#"#!/bin/sh
D="$(dirname "$0")"
printf '%s\n' "$*" >> "$D/calls"
case "$1" in
  ps) for a in "$@"; do case "$a" in label=com.docker.compose.service=*) s="${a#label=com.docker.compose.service=}";; esac; done
      [ "$s" = down ] || echo "cid-$s"; exit 0 ;;
  inspect) cat "$D/mounts.json"; exit 0 ;;
  exec) shift; while [ "$1" = -e ]; do export "$2"; shift 2; done; shift
        export POSTGRES_PASSWORD=pg-secret MARIADB_ROOT_PASSWORD=my-secret PATH="$D/bin:$PATH"
        exec "$@" ;;
esac
exit 1
"#;

    const TOOLS: [(&str, &str); 5] = [
        ("pg_dump", r#"[ "$1" = --version ] && { echo "pg_dump (PostgreSQL) 16.4"; exit 0; }
for a; do last="$a"; done
[ "$last" = broken ] && { echo "pg_dump: error: password=hunter2 rejected" >&2; exit 1; }
echo "PGDMP db=$last user=$PGUSER pw=$PGPASSWORD args=$*""#),
        ("pg_dumpall", r#"echo "CREATE ROLE $PGUSER; -- $*""#),
        ("psql", r#"case "$*" in *pg_database_size*) echo 1000 ;; *datname*) printf 'app\npostgres\n' ;; *) exit 2 ;; esac"#),
        ("mysqldump", r#"case "$*" in *--version*) echo "mysqldump  Ver 8.0.40" ;; *) echo "-- dump pw=$MYSQL_PWD args=$*" ;; esac"#),
        ("mysql", r#"echo 2000"#),
    ];

    impl Fake {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let put = |p: PathBuf, body: &str| {
                std::fs::write(&p, body).unwrap();
                std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
            };
            put(dir.path().join("docker"), FAKE);
            std::fs::create_dir(dir.path().join("bin")).unwrap();
            for (name, body) in TOOLS {
                put(dir.path().join("bin").join(name), &format!("#!/bin/sh\n{body}\n"));
            }
            std::fs::write(dir.path().join("mounts.json"), "[]").unwrap();
            Fake { dir, lines: Arc::default() }
        }

        fn exec(&self) -> Exec {
            let lines = self.lines.clone();
            Exec {
                docker: self.dir.path().join("docker").into(),
                log: Arc::new(move |l: &str| lines.lock().unwrap().push(l.to_string())),
                cancel: CancellationToken::new(),
                root: "/".into(),
            }
        }

        fn path(&self, p: &str) -> PathBuf {
            self.dir.path().join(p)
        }

        fn log(&self) -> String {
            self.lines.lock().unwrap().join("\n")
        }

        fn calls(&self) -> String {
            std::fs::read_to_string(self.path("calls")).unwrap_or_default()
        }

        fn marks(&self) -> String {
            std::fs::read_to_string(self.path("marks")).unwrap_or_default()
        }

        /// A hook that appends `name $RYNAS_HOOK $RYNAS_RESULT` to `marks`, then exits `code`.
        fn hook(&self, point: HookPoint, name: &str, mode: HookMode, condition: HookCondition, code: i32) -> AppHook {
            let script = format!(
                "echo \"{name} $RYNAS_HOOK $RYNAS_JOB $RYNAS_STACK ${{RYNAS_RESULT:-}}\" >> {}; exit {code}",
                self.path("marks").display()
            );
            AppHook {
                point,
                service: "app".into(),
                command: vec!["sh".into(), "-c".into(), script],
                mode,
                condition,
                timeout_s: 30,
            }
        }
    }

    fn app(hooks: Vec<AppHook>, dumps: Vec<DbDump>) -> AppBackup {
        AppBackup { hooks, dumps, ..AppBackup::new("web") }
    }

    use HookCondition::{Always, SuccessOnly};
    use HookMode::{Async, Essential, Optional};
    use HookPoint::{AfterBackup, BeforeBackup};

    #[tokio::test]
    async fn a_failing_essential_hook_stops_the_before_hooks_and_fails() {
        let f = Fake::new();
        let a = app(
            vec![
                f.hook(BeforeBackup, "first", Essential, SuccessOnly, 0),
                f.hook(BeforeBackup, "bad", Essential, SuccessOnly, 3),
                f.hook(BeforeBackup, "never", Essential, SuccessOnly, 0),
                f.hook(AfterBackup, "after", Essential, Always, 0),
            ],
            vec![],
        );
        let mut w = Vec::new();
        let e = hooks_with(&f.exec(), BeforeBackup, &a, "docs", None, &mut w).await.unwrap_err();
        assert!(e.contains("exit code 3"), "{e}");
        assert_eq!(f.marks(), "first before_backup docs web \nbad before_backup docs web \n");
        assert!(w.is_empty());
    }

    #[tokio::test]
    async fn an_optional_hook_only_warns() {
        let f = Fake::new();
        let a = app(
            vec![
                f.hook(BeforeBackup, "opt", Optional, SuccessOnly, 1),
                f.hook(BeforeBackup, "next", Essential, SuccessOnly, 0),
            ],
            vec![],
        );
        let mut w = Vec::new();
        hooks_with(&f.exec(), BeforeBackup, &a, "docs", None, &mut w).await.unwrap();
        assert_eq!(w.len(), 1, "{w:?}");
        assert!(f.marks().contains("next"));
    }

    #[tokio::test]
    async fn after_a_failed_run_only_always_hooks_run() {
        let f = Fake::new();
        let a = app(
            vec![
                f.hook(AfterBackup, "success-only", Essential, SuccessOnly, 0),
                f.hook(AfterBackup, "always", Essential, Always, 0),
                f.hook(BeforeBackup, "before", Essential, Always, 0),
            ],
            vec![],
        );
        let mut w = Vec::new();
        hooks_with(&f.exec(), AfterBackup, &a, "docs", Some(false), &mut w).await.unwrap();
        assert_eq!(f.marks(), "always after_backup docs web failed\n");
        assert!(f.log().contains("not run, the run failed"));
        std::fs::remove_file(f.path("marks")).unwrap();
        hooks_with(&f.exec(), AfterBackup, &a, "docs", Some(true), &mut w).await.unwrap();
        assert_eq!(f.marks(), "success-only after_backup docs web ok\nalways after_backup docs web ok\n");
    }

    #[tokio::test]
    async fn every_after_hook_runs_and_the_first_essential_failure_is_answered() {
        let f = Fake::new();
        let a = app(
            vec![
                f.hook(AfterBackup, "bad", Essential, Always, 4),
                f.hook(AfterBackup, "cleanup", Essential, Always, 0),
            ],
            vec![],
        );
        let mut w = Vec::new();
        let e = hooks_with(&f.exec(), AfterBackup, &a, "docs", Some(true), &mut w).await.unwrap_err();
        assert!(e.contains("\"sh\" in app") && e.contains("exit code 4"), "{e}");
        assert!(f.marks().contains("cleanup"));
    }

    #[tokio::test]
    async fn a_before_hook_that_began_owes_the_always_after_hooks() {
        let f = Fake::new();
        let hooks = vec![
            f.hook(BeforeBackup, "maintenance-on", Essential, SuccessOnly, 0),
            f.hook(BeforeBackup, "bad", Essential, SuccessOnly, 3),
            f.hook(AfterBackup, "report", Essential, SuccessOnly, 0),
            f.hook(AfterBackup, "maintenance-off", Essential, Always, 0),
        ];
        let mut apps = vec![PlannedApp::bare(app(hooks, vec![]))];
        // a second app the run never reached: none of its hooks run
        let mut other = PlannedApp::bare(AppBackup {
            hooks: vec![f.hook(AfterBackup, "other", Essential, Always, 0)],
            ..AppBackup::new("other")
        });
        other.before_ran = false;
        apps.push(other);
        let mut w = Vec::new();
        let e = before_with(&f.exec(), &mut apps[0], "docs", &mut w).await.unwrap_err();
        assert!(apps[0].before_ran, "a before-hook began");
        let r = after_with(&f.exec(), &apps, "docs", Err(e), &mut w).await;
        assert!(r.unwrap_err().contains("exit code 3"));
        assert_eq!(
            f.marks(),
            "maintenance-on before_backup docs web \nbad before_backup docs web \nmaintenance-off after_backup docs web failed\n"
        );
    }

    /// A cancelled run still runs the `always` after-hooks it owes: they have a token of
    /// their own (the task's is cancelled), each bounded by its time limit.
    #[tokio::test]
    async fn a_cancelled_run_still_runs_its_always_after_hooks() {
        let f = Fake::new();
        let hooks = vec![
            f.hook(BeforeBackup, "maintenance-on", Essential, SuccessOnly, 0),
            f.hook(AfterBackup, "report", Essential, SuccessOnly, 0),
            f.hook(AfterBackup, "maintenance-off", Essential, Always, 0),
        ];
        let mut apps = vec![PlannedApp::bare(app(hooks, vec![]))];
        let ex = f.exec();
        let mut w = Vec::new();
        before_with(&ex, &mut apps[0], "docs", &mut w).await.unwrap();
        ex.cancel.cancel();
        let r = after_with(&ex, &apps, "docs", Err("cancelled".into()), &mut w).await;
        assert_eq!(r.unwrap_err(), "cancelled");
        assert_eq!(
            f.marks(),
            "maintenance-on before_backup docs web \nmaintenance-off after_backup docs web failed\n",
            "{}",
            f.log()
        );
    }

    /// What a run owes once its before-hooks began: only the `always` after-hooks, run at
    /// the next start as after a failed run.
    #[tokio::test]
    async fn the_owed_hooks_are_the_always_after_hooks_run_as_after_a_failure() {
        let f = Fake::new();
        let a = app(
            vec![
                f.hook(BeforeBackup, "maintenance-on", Essential, Always, 0),
                f.hook(AfterBackup, "report", Essential, SuccessOnly, 0),
                f.hook(AfterBackup, "maintenance-off", Essential, Always, 0),
                f.hook(AfterBackup, "broken", Optional, Always, 2),
            ],
            vec![pg(&["app"])],
        );
        let owed = owed_after_hooks(&a).unwrap();
        assert_eq!(owed.hooks.len(), 2);
        assert!(owed.hooks.iter().all(|h| h.point == AfterBackup && h.condition == Always));
        assert!(owed.dumps.is_empty() && owed.stack == "web");
        assert!(owed_after_hooks(&app(vec![f.hook(AfterBackup, "x", Essential, SuccessOnly, 0)], vec![])).is_none());
        let failures = owed_with(&f.exec(), "docs", &[owed]).await;
        assert_eq!(f.marks(), "maintenance-off after_backup docs web failed\nbroken after_backup docs web failed\n");
        assert_eq!(failures.len(), 1, "the optional one's failure is reported too: {failures:?}");
        assert!(failures[0].contains("exit code 2"));
    }

    #[tokio::test]
    async fn a_stopped_service_fails_an_essential_hook() {
        let f = Fake::new();
        let mut h = f.hook(BeforeBackup, "x", Essential, SuccessOnly, 0);
        h.service = "down".into();
        let e = hooks_with(&f.exec(), BeforeBackup, &app(vec![h], vec![]), "docs", None, &mut Vec::new())
            .await
            .unwrap_err();
        assert!(e.contains("service down of app web is not running"), "{e}");
    }

    #[tokio::test]
    async fn an_async_hook_does_not_delay_the_run() {
        let f = Fake::new();
        let mut h = f.hook(BeforeBackup, "slow", Async, SuccessOnly, 0);
        h.command[2] = format!("sleep 2; {}", h.command[2]);
        let t = Instant::now();
        hooks_with(&f.exec(), BeforeBackup, &app(vec![h], vec![]), "docs", None, &mut Vec::new())
            .await
            .unwrap();
        assert!(t.elapsed() < Duration::from_millis(1500), "{:?}", t.elapsed());
        assert_eq!(f.marks(), "");
        for _ in 0..100 {
            if f.marks().contains("slow") && f.log().contains("slow\" in app: done") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert!(f.marks().contains("slow before_backup"), "{}", f.log());
    }

    #[tokio::test]
    async fn a_hook_over_its_time_limit_is_stopped() {
        let f = Fake::new();
        let mut h = f.hook(BeforeBackup, "stuck", Essential, SuccessOnly, 0);
        h.command = vec!["sleep".into(), "30".into()];
        h.timeout_s = 1;
        let t = Instant::now();
        let e = hooks_with(&f.exec(), BeforeBackup, &app(vec![h], vec![]), "docs", None, &mut Vec::new())
            .await
            .unwrap_err();
        assert!(e.contains("timed out"), "{e}");
        assert!(t.elapsed() < Duration::from_secs(15));
        assert!(f.calls().contains("exec cid-app sh -c kill -TERM"), "{}", f.calls());
    }

    #[tokio::test]
    async fn hook_output_reaches_the_log_with_secrets_hidden() {
        let f = Fake::new();
        let mut h = f.hook(BeforeBackup, "talk", Essential, SuccessOnly, 0);
        h.command = vec!["echo".into(), "login".into(), "password=hunter2".into()];
        hooks_with(&f.exec(), BeforeBackup, &app(vec![h], vec![]), "docs", None, &mut Vec::new())
            .await
            .unwrap();
        let log = f.log();
        assert!(log.contains("  app: login password=***"), "{log}");
        assert!(!log.contains("hunter2") && !log.contains("rynas-pid"), "{log}");
        assert!(f.calls().contains("-e RYNAS_HOOK=before_backup -e RYNAS_JOB=docs -e RYNAS_STACK=web cid-app sh -c"));
    }

    fn pg(databases: &[&str]) -> DbDump {
        DbDump {
            engine: DbEngine::Postgres,
            service: "db".into(),
            databases: databases.iter().map(|s| s.to_string()).collect(),
            user: String::new(),
            password_env: "POSTGRES_PASSWORD".into(),
            path: String::new(),
        }
    }

    async fn dumps_of(f: &Fake, a: &AppBackup, folders: &[AppFolder], staging: &FsPath) -> Result<Vec<DumpRecord>, String> {
        let ex = f.exec();
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for d in &a.dumps {
            out.extend(one_dump(&ex, &a.stack, d, folders, Some(staging), &mut seen).await?);
        }
        Ok(out)
    }

    #[tokio::test]
    async fn postgres_dumps_every_database_and_the_roles() {
        let f = Fake::new();
        let st = f.path("staging");
        let recs = dumps_of(&f, &app(vec![], vec![pg(&[])]), &[], &st).await.unwrap();
        let files: Vec<&str> = recs.iter().map(|r| r.file.as_str()).collect();
        assert_eq!(files, ["dumps/db/globals.sql", "dumps/db/app.pgdump", "dumps/db/postgres.pgdump"]);
        assert!(recs[0].globals && recs.iter().all(|r| r.tool_version == "pg_dump (PostgreSQL) 16.4"));
        let app_dump = std::fs::read_to_string(st.join("dumps/db/app.pgdump")).unwrap();
        // the password came from the container's variable, the user from the image default
        assert_eq!(app_dump.trim(), "PGDMP db=app user=postgres pw=pg-secret args=-Fc -w -- app");
        assert_eq!(recs[1].bytes, app_dump.len() as u64);
        assert!(std::fs::read_to_string(st.join("dumps/db/globals.sql")).unwrap().contains("--globals-only"));
        use std::os::unix::fs::MetadataExt;
        assert_eq!(std::fs::metadata(st.join("dumps/db/app.pgdump")).unwrap().mode() & 0o777, 0o600);
        assert!(!f.calls().contains("pg-secret"), "no password on a command line");
    }

    #[tokio::test]
    async fn a_failing_dump_fails_and_leaves_no_file() {
        let f = Fake::new();
        let st = f.path("staging");
        let e = dumps_of(&f, &app(vec![], vec![pg(&["ok", "broken"])]), &[], &st).await.unwrap_err();
        assert!(e.contains("PostgreSQL dump of db: exit code 1: pg_dump: error: password=*** rejected"), "{e}");
        assert!(st.join("dumps/db/ok.pgdump").exists());
        assert!(!st.join("dumps/db/broken.pgdump").exists());
    }

    #[tokio::test]
    async fn mariadb_falls_back_to_mysqldump() {
        let f = Fake::new();
        let st = f.path("staging");
        let d = DbDump { engine: DbEngine::Mariadb, password_env: "MARIADB_ROOT_PASSWORD".into(), ..pg(&[]) };
        let recs = dumps_of(&f, &app(vec![], vec![d]), &[], &st).await.unwrap();
        assert_eq!(recs.len(), 1);
        assert_eq!(recs[0].file, "dumps/db/all.sql");
        assert_eq!(recs[0].tool_version, "mysqldump  Ver 8.0.40");
        let out = std::fs::read_to_string(st.join("dumps/db/all.sql")).unwrap();
        assert_eq!(
            out.trim(),
            "-- dump pw=my-secret args=--user=root --single-transaction --routines --events --all-databases"
        );
    }

    #[tokio::test]
    async fn two_presets_writing_one_file_are_refused() {
        let f = Fake::new();
        let e = dumps_of(&f, &app(vec![], vec![pg(&["a"]), pg(&["a"])]), &[], &f.path("staging"))
            .await
            .unwrap_err();
        assert!(e.contains("two dumps of the app write dumps/db/globals.sql"), "{e}");
    }

    #[tokio::test]
    async fn sqlite_is_copied_live_from_the_apps_folder() {
        let f = Fake::new();
        let data = f.path("data");
        std::fs::create_dir(&data).unwrap();
        let live = rusqlite::Connection::open(data.join("app.db")).unwrap();
        live.pragma_update(None, "journal_mode", "WAL").unwrap();
        live.execute_batch("CREATE TABLE t(x); INSERT INTO t VALUES ('kept');").unwrap();
        std::fs::write(
            f.path("mounts.json"),
            format!(r#"[{{"Type":"bind","Source":"{}","Destination":"/config"}}]"#, data.display()),
        )
        .unwrap();
        let d = DbDump { engine: DbEngine::Sqlite, service: "app".into(), path: "/config/app.db".into(), ..pg(&[]) };
        let folders = [AppFolder { path: data.display().to_string(), role: AppFolderRole::Stack }];
        let st = f.path("staging");
        // the app keeps its connection open (and its WAL) while the copy is made
        let recs = dumps_of(&f, &app(vec![], vec![d.clone()]), &folders, &st).await.unwrap();
        assert_eq!(recs[0].file, "dumps/app/app.db");
        assert!(recs[0].tool_version.starts_with("SQLite 3."));
        let copy = rusqlite::Connection::open(st.join("dumps/app/app.db")).unwrap();
        let x: String = copy.query_row("SELECT x FROM t", [], |r| r.get(0)).unwrap();
        assert_eq!(x, "kept");
        drop(live);
        // a file outside the app's folders is refused
        let e = dumps_of(&f, &app(vec![], vec![d]), &[], &f.path("staging2")).await.unwrap_err();
        assert!(e.contains("is not in a folder the app's backup reads"), "{e}");
        // and a path no mount holds
        let lost = DbDump { engine: DbEngine::Sqlite, service: "app".into(), path: "/data/x.db".into(), ..pg(&[]) };
        let e = dumps_of(&f, &app(vec![], vec![lost]), &folders, &st).await.unwrap_err();
        assert!(e.contains("not in a folder or volume of the container"), "{e}");
    }

    #[tokio::test]
    async fn below_a_dry_root_sqlite_is_read_there_and_named_by_its_system_path() {
        let f = Fake::new();
        let root = f.path("dry-root");
        let data = root.join("volume1/docker/stacks/media/config");
        std::fs::create_dir_all(&data).unwrap();
        let db = rusqlite::Connection::open(data.join("app.db")).unwrap();
        db.execute_batch("CREATE TABLE t(x); INSERT INTO t VALUES ('dry');").unwrap();
        drop(db);
        let d = DbDump { engine: DbEngine::Sqlite, service: "app".into(), path: "/config/app.db".into(), ..pg(&[]) };
        let a = app(vec![], vec![d]);
        let folders = [AppFolder { path: "/volume1/docker/stacks/media".into(), role: AppFolderRole::Stack }];
        // Docker names the bind by its system path, or by the folder below the root
        for source in ["/volume1/docker/stacks/media/config".to_string(), data.display().to_string()] {
            std::fs::write(
                f.path("mounts.json"),
                format!(r#"[{{"Type":"bind","Source":"{source}","Destination":"/config"}}]"#),
            )
            .unwrap();
            let st = f.path(&format!("staging-{}", source.len()));
            let ex = f.exec().below(&root);
            let mut seen = HashSet::new();
            let recs = one_dump(&ex, &a.stack, &a.dumps[0], &folders, Some(&st), &mut seen).await.unwrap();
            assert_eq!(recs[0].file, "dumps/app/app.db");
            let copy = rusqlite::Connection::open(st.join("dumps/app/app.db")).unwrap();
            let x: String = copy.query_row("SELECT x FROM t", [], |r| r.get(0)).unwrap();
            assert_eq!(x, "dry");
        }
        assert!(f.log().contains("(/volume1/docker/stacks/media/config/app.db)"), "{}", f.log());
        assert!(!f.log().contains("dry-root/volume1"), "{}", f.log());
    }

    /// On a machine with Docker: the three engines dumped from real containers of stack
    /// `rynasb` (labels `com.docker.compose.project=rynasb`, services `pg` (PostgreSQL,
    /// `POSTGRES_PASSWORD`), `my` (MariaDB, `MARIADB_ROOT_PASSWORD`) and `app` with
    /// `$RYNAS_B_SQLITE_DIR` mounted at `/config` holding `app.db`), and a hook in one.
    #[tokio::test]
    #[ignore = "needs Docker and the rynasb containers"]
    async fn real_containers_dump() {
        let lines: Arc<Mutex<Vec<String>>> = Arc::default();
        let l2 = lines.clone();
        let ex = Exec {
            docker: "docker".into(),
            log: Arc::new(move |l: &str| l2.lock().unwrap().push(l.to_string())),
            cancel: CancellationToken::new(),
            root: "/".into(),
        };
        let lite_dir = std::env::var("RYNAS_B_SQLITE_DIR").unwrap();
        let st = tempfile::tempdir().unwrap();
        let pg = DbDump { service: "pg".into(), ..pg(&[]) };
        let my = DbDump { engine: DbEngine::Mariadb, service: "my".into(), password_env: "MARIADB_ROOT_PASSWORD".into(), ..pg.clone() };
        let lite = DbDump { engine: DbEngine::Sqlite, service: "app".into(), path: "/config/app.db".into(), ..pg.clone() };
        let a = AppBackup { hooks: vec![], dumps: vec![pg, my, lite], ..AppBackup::new("rynasb") };
        let folders = [AppFolder { path: lite_dir, role: AppFolderRole::Stack }];
        let mut seen = HashSet::new();
        let mut recs = Vec::new();
        for d in &a.dumps {
            recs.extend(one_dump(&ex, &a.stack, d, &folders, Some(st.path()), &mut seen).await.unwrap());
        }
        for r in &recs {
            println!("{} {} bytes, {}", r.file, r.bytes, r.tool_version);
            assert!(r.bytes > 0);
        }
        let h = AppHook {
            point: BeforeBackup,
            service: "pg".into(),
            command: vec!["sh".into(), "-c".into(), "echo hook $RYNAS_STACK token=abc; exit 0".into()],
            mode: Essential,
            condition: SuccessOnly,
            timeout_s: 30,
        };
        hooks_with(&ex, BeforeBackup, &AppBackup { hooks: vec![h], ..a.clone() }, "job", None, &mut Vec::new())
            .await
            .unwrap();
        let slow = AppHook {
            point: BeforeBackup,
            service: "pg".into(),
            command: vec!["sleep".into(), "60".into()],
            mode: Essential,
            condition: SuccessOnly,
            timeout_s: 2,
        };
        let e = hooks_with(&ex, BeforeBackup, &AppBackup { hooks: vec![slow], ..a.clone() }, "job", None, &mut Vec::new())
            .await
            .unwrap_err();
        assert!(e.contains("timed out"), "{e}");
        println!("{}", lines.lock().unwrap().join("\n"));
        let keep = std::env::var("RYNAS_B_KEEP").ok();
        if let Some(k) = keep {
            let _ = std::process::Command::new("cp").arg("-r").arg(st.path()).arg(k).status();
        }
    }

    #[tokio::test]
    async fn a_test_writes_nothing_and_names_what_is_missing() {
        let f = Fake::new();
        let mut h = f.hook(BeforeBackup, "x", Essential, SuccessOnly, 0);
        h.service = "down".into();
        let e = test_with(&f.exec(), &app(vec![h], vec![pg(&[])])).await.unwrap_err();
        assert!(e.contains("service down of app web is not running"), "{e}");
        assert!(f.log().contains("dumps/db/app.pgdump"), "{}", f.log());
        assert!(!f.path("staging").exists() && f.marks().is_empty());
    }
}