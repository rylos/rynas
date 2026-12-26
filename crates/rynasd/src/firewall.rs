//! The firewall (D-FIREWALL, `docs/phase2/firewall.md`), administrators only:
//!
//! - `GET /v1/network/firewall`: settings (or the suggestion before the first save), what
//!   listens, the containers' published ports, the cards, the browser's place, the trial
//!   (its token only for the administrator who made it), problems;
//! - `PUT /v1/network/firewall` ([`FwApply`]): applies; on means a trial, undone unless
//!   `POST /v1/network/firewall/confirm` comes in time (`POST …/rollback` undoes it now);
//!   refused (409 `firewall_lockout`) when the browser that sends it would be shut out.
//!
//! rynas-web adds the client's address and the local address of its connection
//! ([`rynas_auth::ipc::CLIENT_ADDR_HEADER`], [`rynas_auth::ipc::LOCAL_ADDR_HEADER`]).
//!
//! The engine is [`rynas_services::firewall::Firewall`]. Besides `rynas-firewall-rollback.timer`,
//! rynasd undoes an expired trial itself (at start and at the deadline), loads the confirmed
//! rules at start when the boot unit did not, and follows the cards' addresses (a netlink
//! socket, no polling) so the home networks of the table stay right. After each of these
//! (and at start) what follows the local networks runs ([`on_networks_changed`]: the rsync
//! daemon's `hosts allow`).

use std::net::{IpAddr, SocketAddr};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::State;
use axum::extract::rejection::JsonRejection;
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{get, post};
use axum::{Json, Router};
use rynas_api_types::docker::ContainerState;
use rynas_api_types::error_codes;
use rynas_api_types::firewall::*;
use rynas_services::firewall::{Client, Firewall, FwError, nfs_ports};

use crate::ops::{Error, Res, user};
use crate::roles::AdminPolicy;

pub struct FwSvc {
    pub fw: Arc<Firewall>,
    pub docker: crate::docker::DkState,
    pub admins: AdminPolicy,
}

pub type FwHandle = Option<Arc<FwSvc>>;

/// What follows the firewall's local networks (the rsync daemon's default `hosts allow`),
/// set once by `main`; it must not block (it hands the work to a blocking task).
static NETWORKS_CHANGED: std::sync::OnceLock<Box<dyn Fn() + Send + Sync>> = std::sync::OnceLock::new();

/// Sets what runs after the firewall's local networks may have changed: a saved or undone
/// firewall change, a burst of address changes of the cards, rynasd's start (the rollback
/// timer may have undone a change while rynasd was down).
pub fn on_networks_changed(f: impl Fn() + Send + Sync + 'static) {
    let _ = NETWORKS_CHANGED.set(Box::new(f));
}

fn networks_changed() {
    if let Some(f) = NETWORKS_CHANGED.get() {
        f();
    }
}

fn svc(st: &FwHandle) -> Res<Arc<FwSvc>> {
    st.clone().ok_or_else(|| {
        Error::new(StatusCode::SERVICE_UNAVAILABLE, error_codes::BACKEND_UNAVAILABLE, "the firewall is not available".into())
    })
}

impl From<FwError> for Error {
    fn from(e: FwError) -> Self {
        match e {
            FwError::Invalid(f, m) => Error::invalid(f, m),
            FwError::Lockout(m) => Error::new(StatusCode::CONFLICT, error_codes::FIREWALL_LOCKOUT, m),
            FwError::Conflict(m) => Error::new(StatusCode::CONFLICT, error_codes::CONFLICT, m),
            FwError::NoNft => Error::new(StatusCode::FAILED_DEPENDENCY, error_codes::TOOL_MISSING, FwError::NoNft.to_string()),
            FwError::Failed(m) => Error::internal(m),
        }
    }
}

async fn blocking<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> Res<T> {
    tokio::task::spawn_blocking(f).await.map_err(Error::internal)
}

fn addr(h: &HeaderMap, name: &str) -> Option<String> {
    h.get(name).and_then(|v| v.to_str().ok()).map(str::to_string)
}

/// The browser that sends the request, from rynas-web's headers.
fn client(h: &HeaderMap) -> Option<Client> {
    let ip = addr(h, rynas_auth::ipc::CLIENT_ADDR_HEADER)?;
    let ip = ip.parse::<SocketAddr>().map(|s| s.ip()).or_else(|_| ip.parse::<IpAddr>()).ok()?;
    let local = addr(h, rynas_auth::ipc::LOCAL_ADDR_HEADER).and_then(|v| v.parse::<SocketAddr>().ok());
    Some(Client { ip: ip.to_canonical(), local })
}

/// The published ports of the containers (host side), one entry per container name.
async fn containers(docker: &crate::docker::DkState) -> Vec<FwContainer> {
    let Some(d) = docker else { return vec![] };
    let Ok(list) = d.containers().await else { return vec![] };
    let mut out: Vec<FwContainer> = Vec::new();
    for s in list {
        let mut ports: Vec<FwPorts> = s
            .c
            .ports
            .iter()
            .filter_map(|p| {
                let proto = match p.protocol.as_str() {
                    "tcp" => FwProto::Tcp,
                    "udp" => FwProto::Udp,
                    _ => return None,
                };
                Some(FwPorts::one(proto, p.public_port?))
            })
            .collect();
        ports.sort_unstable();
        ports.dedup();
        if ports.is_empty() {
            continue;
        }
        out.push(FwContainer { name: s.c.name.clone(), running: s.c.state == ContainerState::Running, ports });
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

/// Asks Docker which bridges are its networks' ([`Firewall::learn_docker`]). Without an answer
/// (no Docker, or it is only starting) the engine keeps to the last one.
async fn learn_docker(s: &FwSvc) {
    let Some(d) = &s.docker else { return };
    let Ok(Ok(bridges)) = tokio::time::timeout(Duration::from_secs(5), d.bridges()).await else { return };
    let fw = s.fw.clone();
    if let Ok(Err(e)) = tokio::task::spawn_blocking(move || fw.learn_docker(&bridges)).await {
        tracing::warn!("firewall: Docker's networks: {e}");
    }
}

pub fn router(st: FwHandle) -> Router {
    let admins = st.as_ref().map(|s| s.admins.clone()).unwrap_or_default();
    Router::new()
        .route("/v1/network/firewall", get(state_get).put(apply_put))
        .route("/v1/network/firewall/confirm", post(confirm_post))
        .route("/v1/network/firewall/rollback", post(rollback_post))
        .with_state(st)
        .route_layer(axum::middleware::from_fn_with_state(
            crate::roles::AdminGate { policy: admins, what: "the firewall" },
            crate::roles::admin_only,
        ))
}

async fn state_get(State(st): State<FwHandle>, hd: HeaderMap) -> Res<Json<FwState>> {
    let (s, who) = (svc(&st)?, user(&hd)?);
    let ctrs = containers(&s.docker).await;
    learn_docker(&s).await;
    let c = client(&hd);
    let fw = s.fw.clone();
    let mut state = blocking(move || fw.state(c.as_ref(), ctrs, &nfs_ports(Path::new("/")))).await?;
    if let Some(t) = state.trial.as_mut()
        && t.owner != who
    {
        t.token.clear();
    }
    Ok(Json(state))
}

async fn apply_put(State(st): State<FwHandle>, hd: HeaderMap, body: Result<Json<FwApply>, JsonRejection>) -> Res<Json<FwApplied>> {
    let (s, who) = (svc(&st)?, user(&hd)?);
    let Json(req) = body?;
    let c = client(&hd);
    tracing::info!(
        target: "rynas::audit",
        "firewall apply enabled={} rows={} cards={} from {:?} by {who}",
        req.settings.enabled,
        req.settings.rules.len(),
        req.settings.interfaces.len(),
        c.as_ref().map(|c| c.ip)
    );
    learn_docker(&s).await;
    let fw = s.fw.clone();
    let owner = who.clone();
    let trial = blocking(move || fw.apply(req.settings, req.timeout_s, &owner, c.as_ref())).await??;
    if let Some(t) = &trial {
        watch_deadline(s.fw.clone(), t.timeout_s);
    }
    networks_changed();
    Ok(Json(FwApplied { trial }))
}

async fn confirm_post(State(st): State<FwHandle>, hd: HeaderMap, body: Result<Json<FwConfirm>, JsonRejection>) -> Res<StatusCode> {
    let (s, who) = (svc(&st)?, user(&hd)?);
    let Json(req) = body?;
    let fw = s.fw.clone();
    blocking(move || fw.confirm(&req.token)).await??;
    tracing::info!(target: "rynas::audit", "firewall change confirmed by {who}");
    Ok(StatusCode::NO_CONTENT)
}

async fn rollback_post(State(st): State<FwHandle>, hd: HeaderMap) -> Res<StatusCode> {
    let (s, who) = (svc(&st)?, user(&hd)?);
    let fw = s.fw.clone();
    let undone = blocking(move || fw.rollback("manual")).await??;
    if !undone {
        return Err(Error::new(StatusCode::CONFLICT, error_codes::CONFLICT, "no firewall change waits for a confirmation".into()));
    }
    tracing::info!(target: "rynas::audit", "firewall change undone by {who}");
    networks_changed();
    Ok(StatusCode::NO_CONTENT)
}

/// Undoes the trial at its deadline if it is still there (the rollback timer does the same;
/// whichever comes first).
fn watch_deadline(fw: Arc<Firewall>, timeout_s: u32) {
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(u64::from(timeout_s) + 2)).await;
        expire(fw).await;
    });
}

async fn expire(fw: Arc<Firewall>) {
    match tokio::task::spawn_blocking(move || fw.expire(rynas_tasks::now_ms())).await {
        Ok(Ok(true)) => {
            tracing::warn!("firewall: an unconfirmed change was undone");
            networks_changed();
        }
        Ok(Err(e)) => tracing::error!("firewall: undoing an unconfirmed change: {e}"),
        _ => {}
    }
}

/// At rynasd's start: an expired trial undone, a trial still running watched until its
/// deadline, the confirmed rules loaded if the boot unit did not, and the cards' addresses
/// followed.
pub fn spawn(s: Arc<FwSvc>) {
    let s2 = s.clone();
    tokio::spawn(async move {
        let fw = s2.fw.clone();
        expire(fw.clone()).await;
        if let Some(d) = fw.trial_deadline() {
            let left = d.saturating_sub(rynas_tasks::now_ms()) / 1000;
            watch_deadline(fw.clone(), left.min(u64::from(FW_TIMEOUT_MAX_S)) as u32);
        }
        learn_docker(&s2).await;
        let f = fw.clone();
        match tokio::task::spawn_blocking(move || f.ensure_loaded()).await {
            Ok(Ok(true)) => tracing::warn!("firewall: the saved rules were not loaded; loaded now"),
            Ok(Err(e)) => tracing::error!("firewall: loading the saved rules: {e}"),
            _ => {}
        }
        refresh(&s2).await;
    });
    let handle = tokio::runtime::Handle::current();
    let _ = std::thread::Builder::new().name("fw-addrs".into()).spawn(move || watch_addresses(s, handle));
}

async fn refresh(s: &FwSvc) {
    learn_docker(s).await;
    let fw = s.fw.clone();
    match tokio::task::spawn_blocking(move || fw.refresh_local()).await {
        Ok(Ok(true)) => tracing::info!("firewall: the home networks or Docker's changed with the cards' addresses"),
        Ok(Err(e)) => tracing::warn!("firewall: home networks: {e}"),
        _ => {}
    }
    // the local networks follow the cards' addresses even with the firewall off
    networks_changed();
}

/// Sleeps on a netlink socket of address changes (IPv4 and IPv6); after each burst (2 s of
/// quiet) the table's home networks and container bridges are brought up to date (Docker gives
/// the bridge of a new network its address). Never wakes otherwise.
fn watch_addresses(s: Arc<FwSvc>, rt: tokio::runtime::Handle) {
    const RTMGRP_IPV4_IFADDR: u32 = 0x10;
    const RTMGRP_IPV6_IFADDR: u32 = 0x100;
    // SAFETY: plain socket calls on a descriptor owned here
    let fd = unsafe { libc::socket(libc::AF_NETLINK, libc::SOCK_RAW | libc::SOCK_CLOEXEC, libc::NETLINK_ROUTE) };
    if fd < 0 {
        tracing::warn!("firewall: no netlink socket for address changes: {}", std::io::Error::last_os_error());
        return;
    }
    let mut sa: libc::sockaddr_nl = unsafe { std::mem::zeroed() };
    sa.nl_family = libc::AF_NETLINK as u16;
    sa.nl_groups = RTMGRP_IPV4_IFADDR | RTMGRP_IPV6_IFADDR;
    let bound = unsafe { libc::bind(fd, &sa as *const _ as *const libc::sockaddr, std::mem::size_of::<libc::sockaddr_nl>() as u32) };
    if bound < 0 {
        tracing::warn!("firewall: netlink bind: {}", std::io::Error::last_os_error());
        unsafe { libc::close(fd) };
        return;
    }
    let mut buf = vec![0u8; 16384];
    loop {
        let n = unsafe { libc::recv(fd, buf.as_mut_ptr().cast(), buf.len(), 0) };
        if n < 0 {
            let e = std::io::Error::last_os_error();
            match e.raw_os_error() {
                Some(libc::EINTR) | Some(libc::ENOBUFS) => {}
                _ => {
                    tracing::warn!("firewall: netlink: {e}");
                    break;
                }
            }
        }
        // the rest of the burst: whatever comes within 2 s
        let mut pfd = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
        while unsafe { libc::poll(&mut pfd, 1, 2000) } > 0 {
            if unsafe { libc::recv(fd, buf.as_mut_ptr().cast(), buf.len(), libc::MSG_DONTWAIT) } < 0 {
                let e = std::io::Error::last_os_error();
                if e.raw_os_error() != Some(libc::ENOBUFS) {
                    break;
                }
            }
        }
        rt.block_on(refresh(&s));
    }
    unsafe { libc::close(fd) };
}


/// A temporary hole for UDP answers to `port` (`surveillance_plugin::discovery`: cameras answer
/// a WS-Discovery multicast probe with unicast datagrams, which conntrack does not tie to the
/// probe, so `inet rynas` would drop them). `open` inserts an accept at the top of the input
/// chain, from the home networks (`@local4`) only, after removing any hole a scan cut short
/// left; closing removes the hole of `port`. Never persisted: not in the settings nor in
/// `rules.nft`, gone with the next load of the table or a reboot. `Ok(false)`: the rynas
/// firewall is off (no nft, or the table is not loaded), nothing done.
pub fn udp_reply_hole(run: &dyn rynas_services::firewall::FwRunner, port: u16, open: bool) -> Result<bool, String> {
    reply_holes(run, if open { None } else { Some(port) }, open.then_some(port))
}

/// Removes every reply hole ([`udp_reply_hole`]) a scan cut short left (rynasd killed while a
/// scan ran): at rynasd's start. `Ok(false)`: the rynas firewall is off.
pub fn clear_reply_holes(run: &dyn rynas_services::firewall::FwRunner) -> Result<bool, String> {
    reply_holes(run, None, None)
}

/// Removes the reply hole of `remove` (`None`: every one), then opens one for `open`.
fn reply_holes(run: &dyn rynas_services::firewall::FwRunner, remove: Option<u16>, open: Option<u16>) -> Result<bool, String> {
    use rynas_services::firewall::{NFT, TABLE};
    const TAG: &str = "rynas-reply-hole";
    if !run.has_nft() {
        return Ok(false);
    }
    // no table while the firewall is off (nft fails then): nothing to say
    if !run.run(&[NFT, "list", "table", "inet", TABLE]).is_ok_and(|o| o.ok()) {
        return Ok(false);
    }
    let listed = run.run(&[NFT, "-a", "list", "chain", "inet", TABLE, "input"])?;
    if !listed.ok() {
        return Ok(false);
    }
    // `… comment "rynas-reply-hole 40000" # handle 23`
    for line in listed.stdout.lines() {
        let Some(rest) = line.split(&format!("comment \"{TAG} ")).nth(1) else { continue };
        let hole: Option<u16> = rest.split('"').next().and_then(|p| p.parse().ok());
        let Some(handle) = line.rsplit("# handle ").next().filter(|h| h.trim().bytes().all(|b| b.is_ascii_digit()) && !h.trim().is_empty()) else { continue };
        if remove.is_none() || hole == remove {
            let o = run.run(&[NFT, "delete", "rule", "inet", TABLE, "input", "handle", handle.trim()])?;
            if !o.ok() {
                return Err(format!("removing the reply hole: {}", o.stderr.trim()));
            }
        }
    }
    if let Some(port) = open {
        let (p, comment) = (port.to_string(), format!("\"{TAG} {port}\""));
        let o = run.run(&[NFT, "insert", "rule", "inet", TABLE, "input", "ip", "saddr", "@local4", "udp", "dport", &p, "accept", "comment", &comment])?;
        if !o.ok() {
            return Err(format!("opening the reply hole: {}", o.stderr.trim()));
        }
    }
    Ok(true)
}
