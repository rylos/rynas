//! B3 cloud-drive sign-in inside the web interface (docs/backup/plan.md "B3 API",
//! docs/backup/b3-work-packages.md package A).
//!
//! No PC with rclone: rynasd runs `rclone authorize <type> [client_id client_secret]
//! --auth-no-open-browser` on the NAS (sandboxed, as the worker), requests rclone's own local
//! link `http://127.0.0.1:53682/auth?state=…` itself and hands the provider's sign-in address
//! (its 302 `Location`) to the browser ([`CloudSignInStep::OpenLink`]). After "allow" the
//! browser ends on `http://127.0.0.1:53682/?code=…` (or `localhost`), which does not load on
//! the user's machine: the user pastes that address (`…/redirect`), rynasd checks it
//! (`rynas_backup::cloud::parse_redirect`) and sends the same query to rclone on the NAS'
//! loopback, which exchanges the code. Then `rclone config create <remote> <type>
//! --non-interactive` with the token, its remaining questions answered by rynas or by the user
//! (`…/answer`, OneDrive: which drive). The finished configuration section stays in memory
//! ([`CLOUD_SIGNIN_TTL_S`]) until a job or an added repository names the sign-in
//! (`DestinationSecrets::cloud_session`), which seals it; rclone's refreshed tokens are
//! re-sealed as before (`WorkerEvent::SecretChanged`).
//!
//! - `GET /v1/backup/cloud/providers` → `CloudProviders`;
//! - `POST /v1/backup/cloud/signin` (`CloudSignInStart`) → `CloudSignIn`; 409
//!   `cloud_signin_busy` while another one waits (one port), `tool_missing` without rclone;
//! - `GET /v1/backup/cloud/signin/{id}` → `CloudSignIn`; 404 `cloud_signin_expired`;
//! - `POST /v1/backup/cloud/signin/{id}/redirect` (`CloudRedirect`) → `CloudSignIn`; 400
//!   `cloud_redirect_invalid` (`field` `url`), `cloud_signin_denied`;
//! - `POST /v1/backup/cloud/signin/{id}/answer` (`CloudAnswer`) → `CloudSignIn`;
//! - `DELETE /v1/backup/cloud/signin/{id}` → 204 (rclone stopped).
//!
//! [`CLOUD_SIGNIN_TTL_S`]: rynas_api_types::backup::CLOUD_SIGNIN_TTL_S

//! rclone runs unprivileged: in a transient unit of its own (`DynamicUser=yes`, private
//! `/tmp`, the system read-only, `BindsTo=rynasd.service`) with the production launch, as a
//! plain child in its own process group with `--dry-system` and in tests. Each run gets a
//! fresh private configuration file: [`WRAP`] reads the environment (base64 values) and the
//! configuration from stdin, so that no secret (client secret, token) is ever on a command
//! line, and prints the configuration back after rclone's own output. The token and the
//! client secret never reach a log or an error (redacted as the worker does).

use std::collections::HashMap;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use axum::Json;
use axum::extract::rejection::JsonRejection;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use base64::Engine;
use rynas_api_types::backup::{
    CLOUD_SIGNIN_TTL_S, CloudAccount, CloudAnswer, CloudProviderId, CloudProviders, CloudQuestion, CloudRedirect,
    CloudSignIn, CloudSignInStart, CloudSignInStep, RCLONE_MIN_VERSION, RCLONE_REDIRECT_PORT, SpaceSample,
    SpaceSource, redact_secrets,
};
use rynas_api_types::error_codes;
use rynas_backup::cloud as pure;
use rynas_backup::{JobSecrets, Launch};
use rynas_tasks::CancellationToken;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

use super::{RsState, audit, json_body, svc};
use crate::ops::{Error, Res, user};

/// rclone's local sign-in link appears within this time.
const LINK_WAIT: Duration = Duration::from_secs(20);
/// One `rclone config update` step (OneDrive lists the account's drives).
const STEP_TIMEOUT: Duration = Duration::from_secs(60);
/// `rclone about` (best effort).
const ABOUT_TIMEOUT: Duration = Duration::from_secs(30);
/// A route waits this long for the sign-in to move on after a pasted address or an answer.
const ROUTE_WAIT: Duration = Duration::from_secs(60);
/// rclone's questions after the sign-in, at most.
const MAX_STEPS: usize = 30;
/// Between rclone's output and the configuration it leaves ([`WRAP`]).
const CONFIG_MARK: &str = "\n-----rynas-rclone-config-----\n";

/// Runs `rclone` (`$0`) with a private configuration: stdin is `NAME=<base64 value>` lines
/// (the environment: options and answers, secrets included), an empty line, then the
/// configuration file; rclone's own output follows, then [`CONFIG_MARK`] and the file as
/// rclone left it. The folder (also `HOME`, for rclone's cache) is removed at the end, also
/// when the run is stopped.
const WRAP: &str = r#"umask 077
d=$(mktemp -d) || exit 70
trap 'rm -rf "$d"' EXIT
trap 'exit 143' TERM INT HUP
while IFS= read -r l; do
  [ -z "$l" ] && break
  k=${l%%=*}
  case "$k" in *[!A-Z0-9_]*|'') exit 70;; esac
  v=$(printf '%s' "${l#*=}" | base64 -d) || exit 70
  export "$k=$v"
done
cat > "$d/rclone.conf"
export HOME="$d" XDG_CACHE_HOME="$d" RCLONE_CONFIG_DIR="$d"
"$0" --config "$d/rclone.conf" "$@"
rc=$?
printf '\n%s\n' '-----rynas-rclone-config-----'
cat "$d/rclone.conf"
exit $rc
"#;

/// One sign-in, in memory only.
struct Session {
    owner: String,
    provider: CloudProviderId,
    step: CloudSignInStep,
    expires_ms: u64,
    /// The `state` of rclone's authorize link.
    state: String,
    /// `rclone authorize` runs (it holds rclone's fixed port).
    holds_port: bool,
    /// The finished configuration section (a secret).
    config: String,
    cancel: CancellationToken,
    /// The user's answer to a [`CloudSignInStep::Choose`].
    answers: Option<tokio::sync::mpsc::Sender<String>>,
}

impl Session {
    fn view(&self, id: &str) -> CloudSignIn {
        CloudSignIn {
            id: id.to_string(),
            provider: self.provider,
            step: self.step.clone(),
            expires_ms: self.expires_ms,
        }
    }

    /// Still waiting for the browser or rclone's sign-in (the port is busy).
    fn waiting(&self) -> bool {
        self.holds_port || matches!(self.step, CloudSignInStep::Starting | CloudSignInStep::OpenLink { .. })
    }
}

static SESSIONS: LazyLock<Mutex<HashMap<String, Session>>> = LazyLock::new(|| Mutex::new(HashMap::new()));

fn sessions() -> std::sync::MutexGuard<'static, HashMap<String, Session>> {
    SESSIONS.lock().unwrap_or_else(|p| p.into_inner())
}

/// Expired sign-ins: their rclone stopped, their entry gone.
fn sweep(m: &mut HashMap<String, Session>) {
    let now = rynas_tasks::now_ms();
    m.retain(|_, s| {
        let keep = s.expires_ms > now;
        if !keep {
            s.cancel.cancel();
        }
        keep
    });
}

fn expired() -> Error {
    Error::new(
        StatusCode::NOT_FOUND,
        error_codes::CLOUD_SIGNIN_EXPIRED,
        "this sign-in is over (it expired, failed or was cancelled): start it again".into(),
    )
}

/// The view of a sign-in of `owner`. A failed one stays as it is until it expires or is
/// cancelled: every reader (the page polling it, the request that made it fail) sees the
/// real failure, never a 404 in its place.
fn view_of(id: &str, owner: &str) -> Res<CloudSignIn> {
    let mut m = sessions();
    sweep(&mut m);
    let s = m.get(id).filter(|s| s.owner == owner).ok_or_else(expired)?;
    Ok(s.view(id))
}

/// What logs and the audit trail show of a sign-in id (the id itself is a handle to the
/// finished configuration): 8 hex digits of its SHA-256.
fn log_id(id: &str) -> String {
    use sha2::Digest;
    sha2::Sha256::digest(id.as_bytes()).iter().take(4).map(|b| format!("{b:02x}")).collect()
}

fn update(id: &str, f: impl FnOnce(&mut Session)) {
    if let Some(s) = sessions().get_mut(id) {
        f(s);
    }
}

// ---- running rclone ----

/// How rclone is started (see the module documentation).
#[derive(Clone)]
struct Runner {
    rclone: PathBuf,
    unit: bool,
    hooks: Option<pure::TestHooks>,
}

fn runner(launch: &Launch) -> Runner {
    let direct = matches!(launch, Launch::Direct { .. });
    // test hooks only where the worker is a plain child too (tests, --dry-system)
    let hooks = if direct { pure::test_hooks() } else { None };
    let rclone = hooks
        .as_ref()
        .and_then(|h| h.rclone.clone())
        .or_else(|| std::env::var_os("RYNAS_RCLONE").map(PathBuf::from))
        .unwrap_or_else(|| PathBuf::from("rclone"));
    Runner {
        rclone,
        unit: !direct,
        hooks,
    }
}

/// A started rclone.
struct Proc {
    child: tokio::process::Child,
    unit: Option<String>,
}

impl Proc {
    /// Stops it (and what it started): the unit, or the process group of the plain child.
    async fn stop(&mut self) {
        if let Some(u) = &self.unit {
            let _ = tokio::process::Command::new("systemctl")
                .args(["stop", "--no-block", u])
                .env_clear()
                .env("PATH", "/usr/sbin:/usr/bin:/sbin:/bin")
                .status()
                .await;
        } else if let Some(pid) = self.child.id() {
            // SAFETY: a signal to the process group this child leads (made with
            // `process_group(0)`); no memory is touched
            unsafe { libc::killpg(pid as libc::pid_t, libc::SIGTERM) };
        }
        if tokio::time::timeout(Duration::from_secs(10), self.child.wait()).await.is_err() {
            let _ = self.child.kill().await;
        }
    }
}

static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// `rclone <args>` through [`WRAP`], stdin still open.
fn spawn(run: &Runner, tag: &str, args: &[String], max: Duration) -> Result<Proc, String> {
    let rclone = run.rclone.display().to_string();
    let mut argv: Vec<String> = Vec::new();
    let mut unit = None;
    if run.unit {
        let name = format!(
            "rynas-cloud-{tag}-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        );
        argv.extend(
            [
                "systemd-run",
                "--wait",
                "--pipe",
                "--collect",
                "--quiet",
                "--service-type=exec",
                "--description=rynas: cloud drive sign-in (rclone)",
            ]
            .map(String::from),
        );
        argv.push(format!("--unit={name}"));
        let props = [
            "DynamicUser=yes".to_string(),
            "PrivateTmp=yes".into(),
            "ProtectSystem=strict".into(),
            "ProtectHome=yes".into(),
            "NoNewPrivileges=yes".into(),
            "PrivateDevices=yes".into(),
            "ProtectKernelTunables=yes".into(),
            "ProtectKernelModules=yes".into(),
            "ProtectKernelLogs=yes".into(),
            "ProtectControlGroups=yes".into(),
            "ProtectClock=yes".into(),
            "ProtectHostname=yes".into(),
            "RestrictNamespaces=yes".into(),
            "RestrictSUIDSGID=yes".into(),
            "LockPersonality=yes".into(),
            "RestrictRealtime=yes".into(),
            "SystemCallArchitectures=native".into(),
            "SystemCallFilter=@system-service".into(),
            "SystemCallErrorNumber=EPERM".into(),
            // rclone's local listener on the loopback and the provider: the network stays
            "RestrictAddressFamilies=AF_UNIX AF_INET AF_INET6".into(),
            "CapabilityBoundingSet=".into(),
            "MemoryMax=512M".into(),
            "KillMode=control-group".into(),
            format!("RuntimeMaxSec={}", max.as_secs().max(1)),
            // stopped with rynasd
            "BindsTo=rynasd.service".into(),
            "After=rynasd.service".into(),
        ];
        argv.extend(props.into_iter().map(|p| format!("--property={p}")));
        argv.extend(["--setenv=LANG=C.UTF-8".into(), "--".into()]);
        unit = Some(format!("{name}.service"));
    }
    argv.extend(["/bin/sh".into(), "-c".into(), WRAP.into(), rclone]);
    argv.extend(args.iter().cloned());
    let mut cmd = tokio::process::Command::new(&argv[0]);
    cmd.args(&argv[1..])
        .env_clear()
        .env("PATH", "/usr/sbin:/usr/bin:/sbin:/bin")
        .env("LANG", "C.UTF-8")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    if unit.is_none() {
        cmd.process_group(0);
    }
    let child = cmd.spawn().map_err(|e| format!("cannot start rclone: {e}"))?;
    Ok(Proc { child, unit })
}

/// The stdin of [`WRAP`]: the environment, then the configuration.
fn wrap_input(env: &[(String, String)], config: &str) -> Vec<u8> {
    let b64 = base64::engine::general_purpose::STANDARD;
    let mut s = String::new();
    for (k, v) in env {
        s.push_str(&format!("{k}={}\n", b64.encode(v)));
    }
    s.push('\n');
    s.push_str(config);
    s.into_bytes()
}

/// rclone's environment name of a backend option (`RCLONE_DRIVE_CLIENT_ID`).
fn option_env(provider: CloudProviderId, key: &str) -> String {
    format!("RCLONE_{}_{}", provider.rclone_type().to_ascii_uppercase(), key.to_ascii_uppercase())
}

/// Output of a short rclone run.
struct Ran {
    stdout: String,
    config: String,
    stderr: String,
    ok: bool,
}

/// A short `rclone <args>` with the configuration `config` and the environment `env`.
async fn run_rclone(
    run: &Runner,
    tag: &str,
    args: &[String],
    env: &[(String, String)],
    config: &str,
    limit: Duration,
    cancel: &CancellationToken,
) -> Result<Ran, String> {
    let mut p = spawn(run, tag, args, limit + Duration::from_secs(10))?;
    let input = wrap_input(env, config);
    let mut stdin = p.child.stdin.take().ok_or("no stdin")?;
    let mut out = p.child.stdout.take().ok_or("no stdout")?;
    let mut err = p.child.stderr.take().ok_or("no stderr")?;
    let io = async {
        let _ = stdin.write_all(&input).await;
        drop(stdin);
        let (mut o, mut e) = (Vec::new(), Vec::new());
        let (mut ro, mut re) = ((&mut out).take(4 << 20), (&mut err).take(256 << 10));
        let _ = tokio::join!(ro.read_to_end(&mut o), re.read_to_end(&mut e));
        (o, e)
    };
    let (o, e) = tokio::select! {
        r = io => r,
        _ = cancel.cancelled() => { p.stop().await; return Err("cancelled".into()) }
        _ = tokio::time::sleep(limit) => { p.stop().await; return Err("rclone did not answer in time".into()) }
    };
    let status = p.child.wait().await.map_err(|e| e.to_string())?;
    let o = String::from_utf8_lossy(&o).into_owned();
    let (stdout, config) = match o.rsplit_once(CONFIG_MARK) {
        Some((a, b)) => (a.to_string(), b.to_string()),
        None => (o, String::new()),
    };
    Ok(Ran {
        stdout,
        config,
        stderr: String::from_utf8_lossy(&e).into_owned(),
        ok: status.success(),
    })
}

/// The last lines of rclone's log for an error, secrets hidden.
fn tail(text: &str, hide: &[String]) -> String {
    let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    let t = lines[lines.len().saturating_sub(3)..].join("; ");
    redact_secrets(&t, hide).chars().take(400).collect()
}

/// A minimal `GET` on rclone's loopback listener: (status, `Location`). No redirect is
/// followed; the path goes on the request line byte for byte.
async fn loopback_get(path_and_query: &str) -> Result<(u16, Option<String>), String> {
    let go = async {
        let mut s = tokio::net::TcpStream::connect(("127.0.0.1", RCLONE_REDIRECT_PORT))
            .await
            .map_err(|e| format!("rclone's sign-in is not listening: {e}"))?;
        let req = format!(
            "GET {path_and_query} HTTP/1.1\r\nHost: 127.0.0.1:{RCLONE_REDIRECT_PORT}\r\nUser-Agent: rynas\r\nConnection: close\r\n\r\n"
        );
        s.write_all(req.as_bytes()).await.map_err(|e| e.to_string())?;
        let mut buf = Vec::new();
        let _ = (&mut s).take(64 << 10).read_to_end(&mut buf).await;
        let text = String::from_utf8_lossy(&buf);
        let head = text.split("\r\n\r\n").next().unwrap_or("");
        let mut lines = head.lines();
        let status = lines
            .next()
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|c| c.parse::<u16>().ok())
            .ok_or("no answer from rclone's sign-in")?;
        let location = lines.find_map(|l| {
            let (k, v) = l.split_once(':')?;
            k.trim().eq_ignore_ascii_case("location").then(|| v.trim().to_string())
        });
        Ok((status, location))
    };
    tokio::time::timeout(Duration::from_secs(30), go)
        .await
        .map_err(|_| "rclone's sign-in did not answer".to_string())?
}

// ---- the sign-in ----

type Fail = (&'static str, String);

fn internal(msg: impl Into<String>) -> Fail {
    (error_codes::INTERNAL, msg.into())
}

/// Everything a sign-in does, from `rclone authorize` to the finished configuration.
async fn drive(
    id: String,
    run: Runner,
    provider: CloudProviderId,
    options: Vec<(String, String)>,
    hide: Vec<String>,
    cancel: CancellationToken,
) -> Result<(), Fail> {
    let typ = provider.rclone_type();
    let tag = &log_id(&id);
    let env: Vec<(String, String)> = options
        .iter()
        .map(|(k, v)| (option_env(provider, k), v.clone()))
        .collect();
    // 1. rclone authorize, its link on stderr, its token on stdout
    let args: Vec<String> = ["authorize", typ, "--auth-no-open-browser"].map(String::from).to_vec();
    let mut p = spawn(&run, tag, &args, Duration::from_secs(CLOUD_SIGNIN_TTL_S + 60)).map_err(internal)?;
    let mut stdin = p.child.stdin.take().ok_or_else(|| internal("no stdin"))?;
    let mut out = p.child.stdout.take().ok_or_else(|| internal("no stdout"))?;
    let err = p.child.stderr.take().ok_or_else(|| internal("no stderr"))?;
    let _ = stdin.write_all(&wrap_input(&env, "")).await;
    drop(stdin);
    let (link_tx, link_rx) = tokio::sync::oneshot::channel::<String>();
    let log = std::sync::Arc::new(Mutex::new(Vec::<String>::new()));
    let log2 = log.clone();
    let err_task = tokio::spawn(async move {
        let mut tx = Some(link_tx);
        let mut lines = BufReader::new(err).lines();
        while let Ok(Some(l)) = lines.next_line().await {
            if let Some(st) = pure::auth_link_state(&l)
                && let Some(t) = tx.take()
            {
                let _ = t.send(st);
            }
            let mut v = log2.lock().unwrap_or_else(|p| p.into_inner());
            v.push(l);
            if v.len() > 40 {
                v.remove(0);
            }
        }
    });
    let out_task = tokio::spawn(async move {
        let mut o = Vec::new();
        let _ = (&mut out).take(1 << 20).read_to_end(&mut o).await;
        String::from_utf8_lossy(&o).into_owned()
    });
    let log_tail = |log: &Mutex<Vec<String>>| tail(&log.lock().unwrap_or_else(|p| p.into_inner()).join("\n"), &hide);
    let state = tokio::select! {
        r = tokio::time::timeout(LINK_WAIT, link_rx) => match r {
            Ok(Ok(s)) => s,
            _ => {
                p.stop().await;
                return Err(internal(format!("rclone did not start the sign-in: {}", log_tail(&log))));
            }
        },
        _ = cancel.cancelled() => { p.stop().await; return Err(internal("cancelled")) }
    };
    // 2. the provider's address behind rclone's own link
    let url = match loopback_get(&format!("/auth?state={state}")).await {
        Ok((s, Some(loc))) if (300..400).contains(&s) && (loc.starts_with("https://") || loc.starts_with("http://")) => loc,
        Ok((s, _)) => {
            p.stop().await;
            return Err(internal(format!("rclone's sign-in link answered {s} without the provider's address")));
        }
        Err(e) => {
            p.stop().await;
            return Err(internal(e));
        }
    };
    update(&id, |s| {
        s.state = state.clone();
        s.holds_port = true;
        s.step = CloudSignInStep::OpenLink { url };
    });
    // 3. the pasted address reaches rclone (route `redirect`): it exchanges the code and ends
    let mut out_task = out_task;
    let stdout = tokio::select! {
        r = &mut out_task => r.unwrap_or_default(),
        _ = cancel.cancelled() => { p.stop().await; return Err(internal("cancelled")) }
    };
    if tokio::time::timeout(Duration::from_secs(10), p.child.wait()).await.is_err() {
        p.stop().await;
    }
    let _ = err_task.await;
    update(&id, |s| {
        s.holds_port = false;
        s.step = CloudSignInStep::Working;
    });
    let Some(token) = pure::authorize_result(&stdout) else {
        return Err((
            error_codes::CLOUD_SIGNIN_DENIED,
            format!("the provider did not give access: {}", log_tail(&log)),
        ));
    };
    let mut hide = hide;
    hide.push(token.clone());
    // 4. the configuration section, rclone's remaining questions
    // named after the id's hash: the job's destination shows it, the id stays a secret
    let remote = pure::remote_name(provider, tag);
    let mut config = pure::config_section(&remote, typ, &options).map_err(internal)?;
    let mut args: Vec<String> = ["config", "update", &remote, "--non-interactive"].map(String::from).to_vec();
    let mut env: Vec<(String, String)> = Vec::new();
    let (answer_tx, mut answer_rx) = tokio::sync::mpsc::channel::<String>(1);
    let mut done = false;
    for _ in 0..MAX_STEPS {
        let r = run_rclone(&run, tag, &args, &env, &config, STEP_TIMEOUT, &cancel)
            .await
            .map_err(|e| internal(redact_secrets(&e, &hide)))?;
        if !r.config.trim().is_empty() {
            config = r.config;
        }
        let step = match pure::parse_step(&r.stdout) {
            Ok(Some(s)) => s,
            Ok(None) if r.ok => {
                done = true;
                break;
            }
            Ok(None) => return Err(internal(format!("rclone: {}", tail(&r.stderr, &hide)))),
            Err(e) => {
                let why = if r.stderr.trim().is_empty() { e } else { tail(&r.stderr, &hide) };
                return Err(internal(format!("rclone: {}", redact_secrets(&why, &hide))));
            }
        };
        if !step.error.is_empty() && step.question.name == "config_token" {
            return Err((
                error_codes::CLOUD_SIGNIN_DENIED,
                format!("rclone refused the sign-in: {}", redact_secrets(&step.error, &hide)),
            ));
        }
        let answer = match pure::auto_answer(provider, &step.question, &token) {
            Some(a) => a,
            None => {
                let mut q: CloudQuestion = step.question.clone();
                q.help = redact_secrets(&q.help, &hide);
                if !step.error.is_empty() {
                    q.help = format!("{}\n{}", redact_secrets(&step.error, &hide), q.help);
                }
                let tx = answer_tx.clone();
                update(&id, |s| {
                    s.step = CloudSignInStep::Choose { question: q };
                    s.answers = Some(tx);
                });
                tokio::select! {
                    a = answer_rx.recv() => a.ok_or_else(|| internal("cancelled"))?,
                    _ = cancel.cancelled() => return Err(internal("cancelled")),
                }
            }
        };
        update(&id, |s| {
            s.answers = None;
            s.step = CloudSignInStep::Working;
        });
        args = ["config", "update", &remote, "--continue", "--state", &step.state, "--non-interactive"]
            .map(String::from)
            .to_vec();
        env = vec![("RCLONE_RESULT".into(), answer)];
    }
    if !done {
        return Err(internal("rclone kept asking questions"));
    }
    if let Some(h) = &run.hooks
        && !h.extra_config.is_empty()
    {
        config = format!("{}\n{}", config.trim_end(), h.extra_config);
    }
    // 5. the account's space (best effort; never with test hooks: no real provider)
    let mut space = None;
    if run.hooks.is_none() {
        let a = [
            "about".to_string(),
            format!("{remote}:"),
            "--json".into(),
        ];
        if let Ok(r) = run_rclone(&run, tag, &a, &[], &config, ABOUT_TIMEOUT, &cancel).await
            && r.ok
            && let Some((total, free)) = pure::parse_about(&r.stdout)
        {
            space = Some(SpaceSample {
                at_ms: rynas_tasks::now_ms(),
                source: SpaceSource::Cloud,
                total_bytes: total,
                free_bytes: free,
                repository_bytes: None,
            });
        }
    }
    update(&id, |s| {
        s.config = config;
        s.step = CloudSignInStep::Done {
            account: CloudAccount {
                remote_name: remote,
                provider,
                space,
            },
        };
    });
    Ok(())
}

/// Polls a sign-in until it leaves `busy` steps (or `limit`).
async fn wait_while(id: &str, limit: Duration, busy: impl Fn(&CloudSignInStep) -> bool) {
    let end = Instant::now() + limit;
    while Instant::now() < end {
        match sessions().get(id) {
            Some(s) if busy(&s.step) => {}
            _ => return,
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

// ---- rclone's version ----

static VERSION: Mutex<Option<(Instant, Option<String>)>> = Mutex::new(None);

/// The installed rclone's version (cached a minute: an install shows up soon).
async fn rclone_version(run: &Runner) -> Option<String> {
    if let Some((at, v)) = VERSION.lock().unwrap_or_else(|p| p.into_inner()).clone()
        && at.elapsed() < Duration::from_secs(60)
    {
        return v;
    }
    let out = tokio::time::timeout(
        Duration::from_secs(20),
        tokio::process::Command::new(&run.rclone)
            .args(["version", "--config", "/dev/null"])
            .env_clear()
            .env("PATH", "/usr/sbin:/usr/bin:/sbin:/bin")
            .env("HOME", "/nonexistent")
            .stdin(Stdio::null())
            .kill_on_drop(true)
            .output(),
    )
    .await;
    let v = match out {
        Ok(Ok(o)) if o.status.success() => pure::parse_version(&String::from_utf8_lossy(&o.stdout)),
        _ => None,
    };
    *VERSION.lock().unwrap_or_else(|p| p.into_inner()) = Some((Instant::now(), v.clone()));
    v
}

// ---- routes ----

pub(super) async fn providers(State(st): State<RsState>, h: HeaderMap) -> Res<Json<CloudProviders>> {
    let (s, _) = (svc(&st)?, user(&h)?);
    let v = rclone_version(&runner(&s.launch)).await;
    Ok(Json(CloudProviders {
        supported: v.as_deref().is_some_and(|v| pure::version_at_least(v, RCLONE_MIN_VERSION)),
        rclone_version: v,
        providers: CloudProviderId::ALL.to_vec(),
    }))
}

pub(super) async fn start(
    State(st): State<RsState>,
    h: HeaderMap,
    body: Result<Json<CloudSignInStart>, JsonRejection>,
) -> Res<Json<CloudSignIn>> {
    let (s, owner) = (svc(&st)?, user(&h)?);
    let req = json_body(body)?;
    let run = runner(&s.launch);
    match rclone_version(&run).await {
        Some(v) if pure::version_at_least(&v, RCLONE_MIN_VERSION) => {}
        found => {
            return Err(Error::new(
                StatusCode::SERVICE_UNAVAILABLE,
                error_codes::TOOL_MISSING,
                match found {
                    Some(v) => format!("rclone {v} is too old for the cloud sign-in: {RCLONE_MIN_VERSION} or newer is needed"),
                    None => "rclone is not installed: install the package rclone".into(),
                },
            ));
        }
    }
    let mut options = pure::start_options(req.provider, req.limited_access, req.own_client.as_ref());
    if let Some(h) = &run.hooks {
        options.extend(h.options.iter().cloned());
    }
    let hide: Vec<String> = req
        .own_client
        .iter()
        .map(|c| c.client_secret.trim().to_string())
        .filter(|v| !v.is_empty())
        .collect();
    let mut raw = [0u8; 16];
    getrandom::fill(&mut raw).map_err(|e| Error::internal(e.to_string()))?;
    let id: String = raw.iter().map(|b| format!("{b:02x}")).collect();
    let cancel = CancellationToken::new();
    let ttl = run.hooks.as_ref().and_then(|h| h.ttl_s).unwrap_or(CLOUD_SIGNIN_TTL_S);
    {
        let mut m = sessions();
        sweep(&mut m);
        if m.values().any(|o| o.owner != owner && o.waiting()) {
            return Err(Error::new(
                StatusCode::CONFLICT,
                error_codes::CLOUD_SIGNIN_BUSY,
                "another cloud sign-in is waiting on this NAS: finish or cancel it, or wait until it expires".into(),
            ));
        }
        // the same user starting again replaces their own
        m.retain(|_, o| {
            let mine = o.owner == owner && o.waiting();
            if mine {
                o.cancel.cancel();
            }
            !mine
        });
        m.insert(
            id.clone(),
            Session {
                owner: owner.clone(),
                provider: req.provider,
                step: CloudSignInStep::Starting,
                expires_ms: rynas_tasks::now_ms() + ttl * 1000,
                state: String::new(),
                holds_port: true,
                config: String::new(),
                cancel: cancel.clone(),
                answers: None,
            },
        );
    }
    // a replaced sign-in lets go of rclone's port first
    for _ in 0..50 {
        if tokio::net::TcpListener::bind(("127.0.0.1", RCLONE_REDIRECT_PORT)).await.is_ok() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let (i2, c2) = (id.clone(), cancel.clone());
    let provider = req.provider;
    tokio::spawn(async move {
        if let Err((code, message)) = drive(i2.clone(), run, provider, options, hide, c2.clone()).await {
            c2.cancel();
            if message != "cancelled" {
                tracing::warn!("cloud sign-in {} ({}) failed: {message}", log_id(&i2), provider.rclone_type());
            }
            update(&i2, |s| {
                s.holds_port = false;
                s.answers = None;
                s.config.clear();
                // a failure recorded first (the provider's refusal) stays the one shown
                if !matches!(s.step, CloudSignInStep::Failed { .. }) {
                    s.step = CloudSignInStep::Failed {
                        code: code.to_string(),
                        message,
                    };
                }
            });
        }
    });
    // the end of its time: rclone stopped, the entry gone (also once done)
    let i3 = id.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(ttl)).await;
        if let Some(s) = sessions().remove(&i3) {
            s.cancel.cancel();
        }
    });
    audit(&owner, &format!("cloud sign-in {} to {} started", log_id(&id), provider.rclone_type()));
    wait_while(&id, LINK_WAIT + Duration::from_secs(5), |st| matches!(st, CloudSignInStep::Starting)).await;
    view_of(&id, &owner).map(Json)
}

pub(super) async fn get_one(State(st): State<RsState>, h: HeaderMap, Path(id): Path<String>) -> Res<Json<CloudSignIn>> {
    let (_s, owner) = (svc(&st)?, user(&h)?);
    view_of(&id, &owner).map(Json)
}

/// A failed sign-in answered as its error (it stays failed for the other readers).
fn failed_as_error(id: &str, owner: &str) -> Res<Json<CloudSignIn>> {
    let v = view_of(id, owner)?;
    if let CloudSignInStep::Failed { code, message } = &v.step {
        let code = if code == error_codes::CLOUD_SIGNIN_DENIED {
            error_codes::CLOUD_SIGNIN_DENIED
        } else {
            error_codes::INTERNAL
        };
        let status = if code == error_codes::INTERNAL {
            StatusCode::INTERNAL_SERVER_ERROR
        } else {
            StatusCode::BAD_REQUEST
        };
        return Err(Error::new(status, code, message.clone()));
    }
    Ok(Json(v))
}

pub(super) async fn redirect(
    State(st): State<RsState>,
    h: HeaderMap,
    Path(id): Path<String>,
    body: Result<Json<CloudRedirect>, JsonRejection>,
) -> Res<Json<CloudSignIn>> {
    let (_s, owner) = (svc(&st)?, user(&h)?);
    let req = json_body(body)?;
    let (state, provider) = {
        let mut m = sessions();
        sweep(&mut m);
        let s = m.get(&id).filter(|s| s.owner == owner).ok_or_else(expired)?;
        if !matches!(s.step, CloudSignInStep::OpenLink { .. }) {
            return Err(Error::new(
                StatusCode::CONFLICT,
                error_codes::INVALID_VALUE,
                "this sign-in is not waiting for the address".into(),
            ));
        }
        (s.state.clone(), s.provider)
    };
    let invalid = |msg: &str| {
        Error::new(StatusCode::BAD_REQUEST, error_codes::CLOUD_REDIRECT_INVALID, msg.into()).field("url")
    };
    let r = match pure::parse_redirect(&req.url, &state, provider == CloudProviderId::Pcloud) {
        Ok(r) => r,
        Err(pure::RedirectError::NotTheRedirect) => {
            return Err(invalid(&format!(
                "this is not the address the browser ended on: it starts with http://127.0.0.1:{RCLONE_REDIRECT_PORT}/ or http://localhost:{RCLONE_REDIRECT_PORT}/"
            )));
        }
        Err(pure::RedirectError::NoCode) => return Err(invalid("the address has no code: copy it again after allowing access")),
        Err(pure::RedirectError::StateMismatch) => {
            return Err(invalid("the address belongs to another sign-in: open this sign-in's page again"));
        }
        Err(pure::RedirectError::Denied(why)) => {
            let message = format!("the provider did not give access: {why}");
            // rclone stopped; the failure stays for the page polling it until it expires
            update(&id, |s| {
                s.cancel.cancel();
                s.holds_port = false;
                s.answers = None;
                s.config.clear();
                s.step = CloudSignInStep::Failed {
                    code: error_codes::CLOUD_SIGNIN_DENIED.to_string(),
                    message: message.clone(),
                };
            });
            audit(&owner, &format!("cloud sign-in {} denied by the provider", log_id(&id)));
            return Err(Error::new(StatusCode::BAD_REQUEST, error_codes::CLOUD_SIGNIN_DENIED, message));
        }
    };
    update(&id, |s| s.step = CloudSignInStep::Working);
    // to rclone on the NAS' loopback, the query unchanged; rclone checks it again, exchanges
    // the code and ends
    if let Err(e) = loopback_get(&format!("/?{}", r.query)).await {
        tracing::warn!("cloud sign-in {}: {e}", log_id(&id));
    }
    wait_while(&id, ROUTE_WAIT, |st| matches!(st, CloudSignInStep::Working | CloudSignInStep::OpenLink { .. })).await;
    failed_as_error(&id, &owner)
}

pub(super) async fn answer(
    State(st): State<RsState>,
    h: HeaderMap,
    Path(id): Path<String>,
    body: Result<Json<CloudAnswer>, JsonRejection>,
) -> Res<Json<CloudSignIn>> {
    let (_s, owner) = (svc(&st)?, user(&h)?);
    let req = json_body(body)?;
    let tx = {
        let mut m = sessions();
        sweep(&mut m);
        let s = m.get_mut(&id).filter(|s| s.owner == owner).ok_or_else(expired)?;
        let CloudSignInStep::Choose { question } = &s.step else {
            return Err(Error::new(
                StatusCode::CONFLICT,
                error_codes::INVALID_VALUE,
                "this sign-in is not waiting for an answer".into(),
            ));
        };
        if question.name != req.name {
            return Err(Error::invalid("name", format!("the question is {}", question.name)));
        }
        let listed = question.choices.iter().any(|c| c.value == req.value);
        if (!question.free_text && !listed) || req.value.len() > 1024 || req.value.contains(['\n', '\r']) {
            return Err(Error::invalid("value", "choose one of the answers listed"));
        }
        let tx = s.answers.take().ok_or_else(expired)?;
        s.step = CloudSignInStep::Working;
        tx
    };
    tx.send(req.value).await.map_err(|_| expired())?;
    wait_while(&id, ROUTE_WAIT, |st| matches!(st, CloudSignInStep::Working)).await;
    failed_as_error(&id, &owner)
}

pub(super) async fn cancel(State(st): State<RsState>, h: HeaderMap, Path(id): Path<String>) -> Res<StatusCode> {
    let (_s, owner) = (svc(&st)?, user(&h)?);
    let mut m = sessions();
    sweep(&mut m);
    if !m.get(&id).is_some_and(|s| s.owner == owner) {
        return Err(expired());
    }
    if let Some(s) = m.remove(&id) {
        s.cancel.cancel();
    }
    drop(m);
    audit(&owner, &format!("cloud sign-in {} cancelled", log_id(&id)));
    Ok(StatusCode::NO_CONTENT)
}

/// The rclone configuration of a finished sign-in named in a request
/// (`DestinationSecrets::cloud_session`). It stays until it expires or is cancelled, so a save
/// refused for another reason can be sent again. Empty id: `None`. Unknown, expired or
/// unfinished, or another user's: 404 `cloud_signin_expired` (as the sign-in routes answer).
pub(super) fn session_config(id: &str, owner: &str) -> Res<Option<String>> {
    if id.is_empty() {
        return Ok(None);
    }
    let mut m = sessions();
    sweep(&mut m);
    match m.get(id).filter(|s| s.owner == owner) {
        Some(s) if matches!(s.step, CloudSignInStep::Done { .. }) && !s.config.is_empty() => Ok(Some(s.config.clone())),
        _ => Err(expired()),
    }
}

/// The cloud drive of a job's sealed rclone configuration (for its view).
pub(super) fn provider_of(sec: &JobSecrets) -> Option<CloudProviderId> {
    pure::provider_of_config(&sec.rclone_config)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_wrapper_input_carries_no_raw_secret() {
        let input = wrap_input(&[("RCLONE_RESULT".into(), "tok\nen".into())], "[x]\ntype = drive\n");
        let s = String::from_utf8(input).unwrap();
        assert!(!s.contains("tok"));
        assert!(s.starts_with("RCLONE_RESULT=dG9rCmVu\n\n[x]"));
        assert_eq!(option_env(CloudProviderId::Drive, "client_secret"), "RCLONE_DRIVE_CLIENT_SECRET");
    }

    fn session(owner: &str, step: CloudSignInStep, config: &str) -> Session {
        Session {
            owner: owner.into(),
            provider: CloudProviderId::Drive,
            step,
            expires_ms: rynas_tasks::now_ms() + 60_000,
            state: String::new(),
            holds_port: false,
            config: config.into(),
            cancel: CancellationToken::new(),
            answers: None,
        }
    }

    /// Review: a failed sign-in is not deleted by its first reader, so the page polling it
    /// and the request that made it fail both see the real failure.
    #[test]
    fn a_failed_sign_in_stays_for_every_reader() {
        let id = "f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0";
        let failed = CloudSignInStep::Failed {
            code: error_codes::CLOUD_SIGNIN_DENIED.into(),
            message: "the provider did not give access: access_denied".into(),
        };
        sessions().insert(id.into(), session("admin", failed.clone(), ""));
        for _ in 0..3 {
            assert_eq!(view_of(id, "admin").unwrap().step, failed);
        }
        assert_eq!(view_of(id, "admin2").unwrap_err().1, error_codes::CLOUD_SIGNIN_EXPIRED);
        sessions().remove(id);
    }

    /// Review: a finished sign-in's configuration goes only to the user who signed in.
    #[test]
    fn a_session_configuration_is_its_owners_only() {
        let id = "d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0";
        let done = CloudSignInStep::Done {
            account: CloudAccount {
                remote_name: "rynas-drive-12345678".into(),
                provider: CloudProviderId::Drive,
                space: None,
            },
        };
        sessions().insert(id.into(), session("admin", done, "[rynas-drive-12345678]\ntype = drive\n"));
        assert!(session_config(id, "admin").unwrap().unwrap().contains("type = drive"));
        assert_eq!(session_config(id, "admin2").unwrap_err().1, error_codes::CLOUD_SIGNIN_EXPIRED);
        assert_eq!(session_config("", "admin2").unwrap(), None);
        sessions().remove(id);
        // what logs show of an id: a short hash, never the id
        let shown = log_id(id);
        assert_eq!(shown.len(), 8);
        assert!(!id.contains(&shown) && shown.bytes().all(|b| b.is_ascii_hexdigit()));
    }

    #[test]
    fn a_tail_hides_secrets() {
        assert_eq!(tail("a\n\nb secret\nc\nd", &["secret".into()]), "b ***; c; d");
    }

    #[tokio::test]
    async fn the_wrapper_runs_a_command_with_its_environment_and_file() {
        // `/bin/echo` as "rclone": it prints its arguments; the file comes back
        let run = Runner {
            rclone: PathBuf::from("/bin/echo"),
            unit: false,
            hooks: None,
        };
        let r = run_rclone(
            &run,
            "t",
            &["hello".into()],
            &[("RCLONE_X".into(), "v".into())],
            "[a]\ntype = local\n",
            Duration::from_secs(10),
            &CancellationToken::new(),
        )
        .await
        .unwrap();
        assert!(r.ok);
        assert!(r.stdout.contains("--config") && r.stdout.trim_end().ends_with("hello"), "{}", r.stdout);
        assert_eq!(r.config, "[a]\ntype = local\n");
    }
}
