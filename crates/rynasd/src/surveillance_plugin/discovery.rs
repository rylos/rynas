//! WS-Discovery for the Surveillance plugin, rynasd's side (`../surveillance_plugin.rs`
//! "Discovery"): `POST /v1/surveillance/discovery` (administrators).
//!
//! The rynas firewall drops the unicast replies to a multicast probe (no conntrack match), so
//! while a scan runs rynasd accepts UDP to the probe's source port: it picks a free port, adds a
//! temporary accept rule for it (only when the rynas firewall is on; nothing persists, the rule
//! goes when the scan ends or rynasd restarts), calls the plugin's `internal/discover`
//! ([`DiscoverRequest`] with the port), removes the rule and answers the plugin's
//! [`DiscoveryResult`]. One scan at a time (409 `busy`).
//!
//! **Owner: work package A** (also the plugin's `discovery.rs` and `api/discovery.rs`; the
//! temporary rule is added through `crate::firewall`, appending a small function there).
//!
//! **Who scans: the plugin.** Its sandbox allows multicast sends (no capability needed; it lists
//! the cards with ioctls since it has no netlink), so rynasd only does what needs root: the
//! port, the firewall hole, the call. The port is picked by binding `0.0.0.0:0` and letting it
//! go just before the call (the plugin binds it a moment later; another program taking it in
//! between makes the scan report "cannot open UDP port").
//!
//! The route needs the administrators' policy, the configuration root and the firewall's
//! runner: [`init`] at rynasd's start (the integrator wires it next to the firewall in
//! `main.rs`); before that the route answers 503 `backend_unavailable`.
//!
//! [`DiscoverRequest`]: rynas_api_types::surveillance::internal::DiscoverRequest
//! [`DiscoveryResult`]: rynas_api_types::surveillance::DiscoveryResult

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use axum::http::{HeaderMap, StatusCode};
use axum::routing::post;
use axum::{Json, Router};
use rynas_api_types::error_codes;
use rynas_api_types::surveillance::internal::{DiscoverRequest, INTERNAL_DISCOVER};
use rynas_api_types::surveillance::{DiscoveryRequest, DiscoveryResult};
use rynas_services::firewall::FwRunner;

use crate::ops::{Error, Res};
use crate::roles::AdminPolicy;

/// Default and largest listening time of the plugin (its `discovery::{DEFAULT,MAX}_TIMEOUT_MS`).
const DEFAULT_MS: u32 = 3000;
const MAX_MS: u32 = 10_000;
/// What the call to the plugin may take beyond the listening time (host names to resolve).
const CALL_SLACK: Duration = Duration::from_secs(15);
/// Largest answer read from the plugin.
const ANSWER_MAX: usize = 4 << 20;

/// What the route needs, given once at rynasd's start.
pub struct Discovery {
    pub admins: AdminPolicy,
    /// The configuration root (`/`, or the dry root): the plugin's manifest and socket below it.
    pub root: PathBuf,
    /// nft, or the `--dry-system` stand-in (the firewall's own runner). `None`: no hole.
    pub firewall: Option<Arc<dyn FwRunner>>,
}

static SVC: OnceLock<Arc<Discovery>> = OnceLock::new();
/// One scan at a time.
static BUSY: AtomicBool = AtomicBool::new(false);

/// Gives the route what it needs (once; later calls are ignored), and removes the reply holes
/// a scan cut short by rynasd's end left in the loaded table ([`clear_stale`], on a thread of
/// its own: nft must not hold rynasd's start).
pub fn init(d: Discovery) {
    if let Some(run) = d.firewall.clone() {
        std::thread::spawn(move || clear_stale(&*run));
    }
    let _ = SVC.set(Arc::new(d));
}

/// Removes every reply hole left in the loaded table.
fn clear_stale(run: &dyn FwRunner) {
    if let Err(e) = crate::firewall::clear_reply_holes(run) {
        tracing::warn!("surveillance discovery: the reply holes of interrupted scans: {e}");
    }
}

/// Holds [`BUSY`] while a scan runs.
struct Turn;

impl Turn {
    fn take() -> Res<Self> {
        if BUSY.swap(true, Ordering::SeqCst) {
            return Err(Error::new(StatusCode::CONFLICT, error_codes::BUSY, "a camera discovery is already running".into()));
        }
        Ok(Turn)
    }
}

impl Drop for Turn {
    fn drop(&mut self) {
        BUSY.store(false, Ordering::SeqCst);
    }
}

async fn blocking<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> Res<T> {
    tokio::task::spawn_blocking(f).await.map_err(Error::internal)
}

/// A UDP port free now.
fn free_udp_port() -> std::io::Result<u16> {
    Ok(std::net::UdpSocket::bind((std::net::Ipv4Addr::UNSPECIFIED, 0))?.local_addr()?.port())
}

/// `POST path` with a JSON body on the plugin's socket: status and body of the answer.
fn call_plugin(socket: &Path, path: &str, body: &[u8], timeout: Duration) -> Result<(u16, Vec<u8>), String> {
    let mut s = std::os::unix::net::UnixStream::connect(socket).map_err(|e| format!("{}: {e}", socket.display()))?;
    s.set_read_timeout(Some(timeout)).map_err(|e| e.to_string())?;
    s.set_write_timeout(Some(Duration::from_secs(10))).map_err(|e| e.to_string())?;
    let head = format!("POST {path} HTTP/1.1\r\nHost: rynasd\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n", body.len());
    s.write_all(head.as_bytes()).and_then(|()| s.write_all(body)).map_err(|e| e.to_string())?;
    let mut raw = Vec::new();
    s.take(ANSWER_MAX as u64 + 8192).read_to_end(&mut raw).map_err(|e| format!("reading the answer: {e}"))?;
    parse_answer(&raw)
}

/// Status and body of an HTTP/1.1 answer (`Content-Length`, chunked, or up to the end).
fn parse_answer(raw: &[u8]) -> Result<(u16, Vec<u8>), String> {
    let end = raw.windows(4).position(|w| w == b"\r\n\r\n").ok_or("no HTTP answer")?;
    let head = String::from_utf8_lossy(&raw[..end]);
    let status = head.lines().next().and_then(|l| l.split_whitespace().nth(1)).and_then(|c| c.parse().ok()).ok_or("no HTTP answer")?;
    let rest = &raw[end + 4..];
    let header = |name: &str| {
        head.lines().skip(1).find_map(|l| l.split_once(':').filter(|(k, _)| k.trim().eq_ignore_ascii_case(name)).map(|(_, v)| v.trim().to_string()))
    };
    if header("transfer-encoding").is_some_and(|v| v.eq_ignore_ascii_case("chunked")) {
        let (mut body, mut at) = (Vec::new(), 0);
        loop {
            // past the end when the answer was cut right after a chunk
            let line_end = rest.get(at..).and_then(|r| r.windows(2).position(|w| w == b"\r\n")).ok_or("cut chunked answer")? + at;
            let size_text = String::from_utf8_lossy(&rest[at..line_end]);
            let size = usize::from_str_radix(size_text.split(';').next().unwrap_or("").trim(), 16).map_err(|_| "bad chunk size")?;
            at = line_end + 2;
            if size == 0 {
                break;
            }
            let chunk = rest.get(at..at.saturating_add(size)).ok_or("cut chunked answer")?;
            body.extend_from_slice(chunk);
            at += size + 2;
        }
        return Ok((status, body));
    }
    match header("content-length").and_then(|v| v.parse::<usize>().ok()) {
        Some(n) => Ok((status, rest.get(..n).ok_or("cut answer")?.to_vec())),
        None => Ok((status, rest.to_vec())),
    }
}

/// One scan ([`scan_inner`]) in a task of its own: the request's future being dropped (the
/// client gone, a timeout) does not stop it, so the hole it opened is always closed. `held`
/// lives as long as the scan (the one-at-a-time [`Turn`]).
pub async fn scan<H: Send + 'static>(socket: PathBuf, firewall: Option<Arc<dyn FwRunner>>, req: DiscoveryRequest, held: H) -> Res<DiscoveryResult> {
    tokio::spawn(async move {
        let r = scan_inner(socket, firewall, req).await;
        drop(held);
        r
    })
    .await
    .map_err(Error::internal)?
}

/// One scan: a free port, the reply hole while the plugin probes from it (only when the rynas
/// firewall is on), the plugin's answer. The hole is closed whatever the outcome.
async fn scan_inner(socket: PathBuf, firewall: Option<Arc<dyn FwRunner>>, req: DiscoveryRequest) -> Res<DiscoveryResult> {
    let port = free_udp_port().map_err(|e| Error::internal(format!("no free UDP port: {e}")))?;
    let mut warning = None;
    let opened = match firewall.clone() {
        Some(run) => match blocking(move || crate::firewall::udp_reply_hole(&*run, port, true)).await? {
            Ok(o) => o,
            Err(e) => {
                tracing::warn!("surveillance discovery: {e}");
                warning = Some(format!("the firewall could not be opened for the answers ({e}): answers to the multicast probe may be lost"));
                false
            }
        },
        None => false,
    };
    let listen = Duration::from_millis(u64::from(if req.timeout_ms == 0 { DEFAULT_MS } else { req.timeout_ms.min(MAX_MS) }));
    let body = serde_json::to_vec(&DiscoverRequest { request: req, port }).map_err(Error::internal)?;
    let answer = blocking(move || call_plugin(&socket, INTERNAL_DISCOVER, &body, listen + CALL_SLACK)).await;
    if opened && let Some(run) = firewall {
        match blocking(move || crate::firewall::udp_reply_hole(&*run, port, false)).await {
            Ok(Ok(_)) => {}
            Ok(Err(e)) => tracing::warn!("surveillance discovery: {e}"),
            Err(e) => tracing::warn!("surveillance discovery: closing the reply hole: {}", e.2),
        }
    }
    let (status, body) = answer?.map_err(|e| Error::new(StatusCode::SERVICE_UNAVAILABLE, error_codes::BACKEND_UNAVAILABLE, format!("the Surveillance plugin did not answer: {e}")))?;
    if status != 200 {
        let msg = serde_json::from_slice::<rynas_api_types::ApiError>(&body).map(|e| e.message).unwrap_or_else(|_| format!("the Surveillance plugin answered {status}"));
        let code = if status == 501 { error_codes::NOT_AVAILABLE } else { error_codes::BACKEND_UNAVAILABLE };
        let st = StatusCode::from_u16(status).ok().filter(|s| s.is_client_error() || s.is_server_error()).unwrap_or(StatusCode::BAD_GATEWAY);
        return Err(Error::new(st, code, msg));
    }
    let mut result: DiscoveryResult = serde_json::from_slice(&body).map_err(|e| Error::internal(format!("the Surveillance plugin's answer: {e}")))?;
    result.errors.extend(warning);
    Ok(result)
}

/// `POST /v1/surveillance/discovery` (administrators).
async fn discovery_post(hd: HeaderMap, Json(body): Json<DiscoveryRequest>) -> Res<Json<DiscoveryResult>> {
    let user = crate::ops::user(&hd)?;
    let svc = SVC.get().cloned().ok_or_else(|| Error::new(StatusCode::SERVICE_UNAVAILABLE, error_codes::BACKEND_UNAVAILABLE, "camera discovery is not set up in this rynasd".into()))?;
    svc.admins.require_admin_async(&user, "camera discovery").await?;
    super::require_installed(svc.root.clone()).await?;
    let turn = Turn::take()?;
    let socket = super::Paths::new(&svc.root).socket;
    Ok(Json(scan(socket, svc.firewall.clone(), body, turn).await?))
}

pub fn router() -> Router {
    Router::new().route("/v1/surveillance/discovery", post(discovery_post))
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use rynas_services::firewall::Out;

    use super::*;

    /// nft with a loaded table whose input chain is `chain`; every command logged.
    struct Nft {
        chain: Mutex<String>,
        loaded: bool,
        log: Mutex<Vec<String>>,
    }

    impl Nft {
        fn new(loaded: bool, chain: &str) -> Arc<Self> {
            Arc::new(Self { chain: Mutex::new(chain.into()), loaded, log: Mutex::default() })
        }
        fn log(&self) -> Vec<String> {
            self.log.lock().unwrap().clone()
        }
    }

    impl FwRunner for Nft {
        fn run(&self, argv: &[&str]) -> Result<Out, String> {
            // the question whether the table is loaded changes nothing: left out of the log
            if argv[1..].starts_with(&["list", "table"]) {
                return Ok(Out { code: Some(i32::from(!self.loaded)), stdout: String::new(), stderr: String::new() });
            }
            self.log.lock().unwrap().push(argv[1..].join(" "));
            let ok = |s: String| Out { code: Some(0), stdout: s, stderr: String::new() };
            Ok(match argv[1..] {
                ["-a", "list", ..] if self.loaded => ok(self.chain.lock().unwrap().clone()),
                ["-a", "list", ..] => Out { code: Some(1), stdout: String::new(), stderr: "No such file or directory".into() },
                ["insert", .., port, "accept", "comment", _] => {
                    let mut c = self.chain.lock().unwrap();
                    *c = format!("\t\tip saddr @local4 udp dport {port} accept comment \"rynas-reply-hole {port}\" # handle 99\n{c}");
                    ok(String::new())
                }
                _ => ok(String::new()),
            })
        }
        fn has_nft(&self) -> bool {
            true
        }
    }

    const CHAIN: &str = "table inet rynas {\n\tchain input {\n\t\tiif \"lo\" accept # handle 4\n\t\tip saddr @local4 udp dport 41000 accept comment \"rynas-reply-hole 41000\" # handle 17\n\t\tct state established,related accept # handle 5\n\t}\n}\n";

    #[test]
    fn reply_hole_opens_and_closes() {
        let nft = Nft::new(true, CHAIN);
        assert_eq!(crate::firewall::udp_reply_hole(&*nft, 40000, true), Ok(true));
        assert_eq!(nft.log()[1..], ["delete rule inet rynas input handle 17", "insert rule inet rynas input ip saddr @local4 udp dport 40000 accept comment \"rynas-reply-hole 40000\""]);
        nft.log.lock().unwrap().clear();
        assert_eq!(crate::firewall::udp_reply_hole(&*nft, 40000, false), Ok(true));
        let log = nft.log();
        // the stale 41000 is still listed by the stand-in: closing touches 40000 only
        assert_eq!(log[1..], ["delete rule inet rynas input handle 99"]);
        // off: nothing at all
        let off = Nft::new(false, "");
        assert_eq!(crate::firewall::udp_reply_hole(&*off, 40000, true), Ok(false));
        assert!(off.log().is_empty());
    }

    #[test]
    fn answers() {
        assert_eq!(parse_answer(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\n{}junk"), Ok((200, b"{}".to_vec())));
        assert_eq!(parse_answer(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\n{\"a\r\n2\r\n\"}\r\n0\r\n\r\n"), Ok((200, b"{\"a\"}".to_vec())));
        assert_eq!(parse_answer(b"HTTP/1.1 501 Not Implemented\r\n\r\nx"), Ok((501, b"x".to_vec())));
        assert!(parse_answer(b"garbage").is_err());
        // cut right after a chunk, and a chunk size near the largest number
        assert!(parse_answer(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc").is_err());
        assert!(parse_answer(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\nffffffffffffffff\r\nab\r\n").is_err());
    }

    /// A plugin on a socket that answers one request with `answer`; returns what it got.
    fn fake_plugin(dir: &Path, answer: &'static str) -> (PathBuf, std::thread::JoinHandle<String>) {
        let sock = dir.join("surveillance.sock");
        let l = std::os::unix::net::UnixListener::bind(&sock).unwrap();
        let h = std::thread::spawn(move || {
            let (mut s, _) = l.accept().unwrap();
            let mut got = Vec::new();
            let mut buf = [0u8; 4096];
            loop {
                let n = s.read(&mut buf).unwrap();
                got.extend_from_slice(&buf[..n]);
                let text = String::from_utf8_lossy(&got);
                if let Some((head, body)) = text.split_once("\r\n\r\n") {
                    let len: usize = head.lines().find_map(|l| l.strip_prefix("Content-Length: ")).unwrap().parse().unwrap();
                    if body.len() >= len || n == 0 {
                        break;
                    }
                }
            }
            s.write_all(answer.as_bytes()).unwrap();
            String::from_utf8_lossy(&got).into_owned()
        });
        (sock, h)
    }

    #[tokio::test]
    async fn scan_opens_the_hole_only_while_the_plugin_probes() {
        let d = tempfile::tempdir().unwrap();
        let body = r#"{"cameras":[{"host":"192.0.2.23","onvif_port":8890,"via":"multicast"}],"interfaces":["eth0"]}"#;
        let answer: &'static str = Box::leak(format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}", body.len()).into_boxed_str());
        let (sock, plugin) = fake_plugin(d.path(), answer);
        let nft = Nft::new(true, "");
        let req = DiscoveryRequest { host: Some("192.0.2.23".into()), timeout_ms: 500, ..Default::default() };
        let r = scan(sock, Some(nft.clone() as Arc<dyn FwRunner>), req, ()).await.unwrap();
        assert_eq!(r.cameras.len(), 1);
        assert!(r.errors.is_empty());
        let sent = plugin.join().unwrap();
        assert!(sent.starts_with(&format!("POST {INTERNAL_DISCOVER} HTTP/1.1")));
        let json: serde_json::Value = serde_json::from_str(sent.split("\r\n\r\n").nth(1).unwrap()).unwrap();
        let port = json["port"].as_u64().unwrap();
        assert!(port > 0 && json["host"] == "192.0.2.23");
        let log = nft.log();
        assert!(log.iter().any(|l| l.starts_with("insert") && l.contains(&format!("dport {port} accept"))), "{log:?}");
        assert_eq!(log.last().unwrap(), "delete rule inet rynas input handle 99", "closed after the call: {log:?}");
    }

    #[tokio::test]
    async fn plugin_errors_pass_through_and_the_hole_still_closes() {
        let d = tempfile::tempdir().unwrap();
        let (sock, plugin) = fake_plugin(d.path(), "HTTP/1.1 501 Not Implemented\r\nContent-Length: 55\r\n\r\n{\"code\":\"not_available\",\"message\":\"not available yet!\"}");
        let nft = Nft::new(true, "");
        let e = scan(sock, Some(nft.clone() as Arc<dyn FwRunner>), DiscoveryRequest::default(), ()).await.unwrap_err();
        assert_eq!((e.0, e.1), (StatusCode::NOT_IMPLEMENTED, error_codes::NOT_AVAILABLE));
        plugin.join().unwrap();
        assert!(nft.log().last().unwrap().starts_with("delete rule"));
        // no plugin socket at all: 503, and nothing left open
        let nft = Nft::new(true, "");
        let e = scan(d.path().join("none.sock"), Some(nft.clone() as Arc<dyn FwRunner>), DiscoveryRequest::default(), ()).await.unwrap_err();
        assert_eq!(e.0, StatusCode::SERVICE_UNAVAILABLE);
        assert!(nft.log().last().unwrap().starts_with("delete rule"));
    }

    async fn until(what: &str, f: impl Fn() -> bool) {
        for _ in 0..250 {
            if f() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("timed out waiting for {what}");
    }

    /// The request's future dropped while the plugin still probes (the client went away):
    /// the scan goes on in its task and closes the hole, and the turn is held until then.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_dropped_request_still_closes_the_hole() {
        let d = tempfile::tempdir().unwrap();
        let sock = d.path().join("slow.sock");
        let l = std::os::unix::net::UnixListener::bind(&sock).unwrap();
        // a plugin that takes the request and answers nothing for a while
        let plugin = std::thread::spawn(move || {
            let (s, _) = l.accept().unwrap();
            std::thread::sleep(Duration::from_millis(800));
            drop(s);
        });
        let nft = Nft::new(true, "");
        let held = Arc::new(());
        let fut = scan(sock, Some(nft.clone() as Arc<dyn FwRunner>), DiscoveryRequest { timeout_ms: 500, ..Default::default() }, held.clone());
        assert!(tokio::time::timeout(Duration::from_millis(300), fut).await.is_err(), "the request was cut");
        assert!(nft.log().iter().any(|l| l.starts_with("insert")), "{:?}", nft.log());
        assert!(!nft.log().last().unwrap().starts_with("delete"), "still probing: {:?}", nft.log());
        assert_eq!(Arc::strong_count(&held), 2, "the turn is held while the scan runs");
        until("the hole closed", || nft.log().last().is_some_and(|l| l == "delete rule inet rynas input handle 99")).await;
        until("the turn given back", || Arc::strong_count(&held) == 1).await;
        plugin.join().unwrap();
    }

    /// rynasd killed while a scan ran: the hole is in the loaded table; the next start removes
    /// every one (the rest of the chain untouched).
    #[test]
    fn stale_holes_are_removed_at_start() {
        let nft = Nft::new(true, CHAIN);
        clear_stale(&*nft);
        assert_eq!(nft.log()[1..], ["delete rule inet rynas input handle 17"]);
        let off = Nft::new(false, "");
        assert_eq!(crate::firewall::clear_reply_holes(&*off), Ok(false));
        // init does it, off its caller's thread
        let nft = Nft::new(true, CHAIN);
        init(Discovery { admins: AdminPolicy::default(), root: PathBuf::from("/nonexistent"), firewall: Some(nft.clone() as Arc<dyn FwRunner>) });
        for _ in 0..250 {
            if nft.log().iter().any(|l| l == "delete rule inet rynas input handle 17") {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        panic!("init left the stale hole: {:?}", nft.log());
    }

    #[test]
    fn one_scan_at_a_time() {
        let t = Turn::take().unwrap();
        assert_eq!(Turn::take().err().map(|e| e.1), Some(error_codes::BUSY));
        drop(t);
        drop(Turn::take().unwrap());
    }
}
