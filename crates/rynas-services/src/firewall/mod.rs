//! The firewall (D-FIREWALL, `docs/phase2/firewall.md`): one nftables table of rynas,
//! `inet rynas`, written from [`FwSettings`] by [`render`] and replaced as a whole in one
//! transaction (`nft -f`).
//!
//! - What listens: `ss -H -lntup` ([`inventory`]); the containers' published ports come from
//!   rynasd (Docker).
//! - A change that leaves the firewall on is a trial: the new table is loaded, the previous
//!   settings are kept in `<state>/firewall/trial.json`, and `rynas-firewall-rollback.timer`
//!   (`rynasctl firewall rollback`) puts them back unless [`Firewall::confirm`] comes first.
//!   Only confirmed settings reach `<state>/firewall/rules.nft`, which
//!   `rynas-firewall.service` loads at boot: a restart during a trial ends it too.
//! - Turning it off needs no confirmation (nothing can be shut out by it).

pub mod fake;
pub mod render;
#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, BTreeSet};
use std::net::IpAddr;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use rynas_api_types::firewall::*;
use serde::{Deserialize, Serialize};

pub use render::render;

/// The private address ranges the table counts as local network.
pub fn private_networks() -> Vec<String> {
    render::PRIVATE4.iter().chain(render::PRIVATE6.iter()).map(|s| s.to_string()).collect()
}

/// The port of rynas's rsync daemon: the `ListenStream=` of its socket's drop-in below
/// `root` (the default port without one).
pub fn rsync_port(root: &Path) -> u16 {
    let p = rynas_config::files::under_root(root, Path::new(crate::rsync::SOCKET_DROPIN));
    std::fs::read_to_string(p)
        .ok()
        .and_then(|t| t.lines().filter_map(|l| l.strip_prefix("ListenStream=")).filter_map(|v| v.trim().parse::<u16>().ok()).next_back())
        .unwrap_or(rynas_api_types::RSYNC_PORT_DEFAULT)
}

/// NFS's ports: 2049, rpcbind, and the fixed side ports of the NFS settings as applied (the
/// `port` of each section of rynas's nfs.conf below `root`; the defaults without it). lockd
/// listens in the kernel: `ss` names no program for it, only these say that its port is NFS.
pub fn nfs_ports(root: &Path) -> Vec<FwPorts> {
    let d = rynas_api_types::NfsSettings::default();
    let conf = std::fs::read_to_string(rynas_config::files::under_root(root, Path::new(crate::nfs::NFS_CONF))).unwrap_or_default();
    let port = |section: &str, default: u16| {
        conf.lines()
            .map(str::trim)
            .skip_while(|l| *l != section)
            .skip(1)
            .take_while(|l| !l.starts_with('['))
            .filter_map(|l| l.split_once('='))
            .find(|(k, _)| k.trim() == "port")
            .and_then(|(_, v)| v.trim().parse::<u16>().ok())
            .unwrap_or(default)
    };
    let mut v = vec![FwPorts::one(FwProto::Tcp, 2049), FwPorts::one(FwProto::Tcp, 111), FwPorts::one(FwProto::Udp, 111)];
    for p in [port("[mountd]", d.mountd_port), port("[statd]", d.statd_port), port("[lockd]", d.lockd_port)] {
        v.push(FwPorts::one(FwProto::Tcp, p));
        v.push(FwPorts::one(FwProto::Udp, p));
    }
    v
}

pub const TABLE: &str = "rynas";
pub const ROLLBACK_UNIT: &str = "rynas-firewall-rollback";
pub const RYNASCTL: &str = "/usr/libexec/rynas/rynasctl";
pub const NFT: &str = "/usr/sbin/nft";

/// What a command printed.
#[derive(Debug, Clone, Default)]
pub struct Out {
    pub code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
}

impl Out {
    pub fn ok(&self) -> bool {
        self.code == Some(0)
    }
}

/// Runs nft, ss, ip, systemctl and systemd-run.
pub trait FwRunner: Send + Sync {
    fn run(&self, argv: &[&str]) -> std::result::Result<Out, String>;
    /// Whether `nft` is there.
    fn has_nft(&self) -> bool;
    /// `/proc/sys/net/ipv4/ip_local_port_range`.
    fn ephemeral(&self) -> (u16, u16) {
        (32768, 60999)
    }
}

/// The machine.
pub struct HostRunner;

impl FwRunner for HostRunner {
    fn run(&self, argv: &[&str]) -> std::result::Result<Out, String> {
        let (p, rest) = argv.split_first().ok_or("empty command")?;
        let c = rynas_tasks::Cmd::new(p).args(rest.iter().copied()).timeout(Duration::from_secs(30));
        let shown = c.display();
        let o = c.run_blocking().map_err(|e| format!("{shown}: {e}"))?;
        Ok(Out { code: o.code, stdout: o.stdout, stderr: o.stderr })
    }

    fn has_nft(&self) -> bool {
        std::path::Path::new(NFT).exists()
    }

    fn ephemeral(&self) -> (u16, u16) {
        std::fs::read_to_string("/proc/sys/net/ipv4/ip_local_port_range")
            .ok()
            .and_then(|t| {
                let mut w = t.split_whitespace().map(|x| x.parse::<u16>().ok());
                Some((w.next()??, w.next()??))
            })
            .unwrap_or((32768, 60999))
    }
}

#[derive(Debug)]
pub enum FwError {
    /// 400 `invalid_value` about a field.
    Invalid(&'static str, String),
    /// 409 `firewall_lockout`.
    Lockout(String),
    /// 409 `conflict`.
    Conflict(String),
    /// 424 `tool_missing`: no nft.
    NoNft,
    /// 500.
    Failed(String),
}

impl std::fmt::Display for FwError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            FwError::Invalid(field, m) => write!(f, "{field}: {m}"),
            FwError::Lockout(m) | FwError::Conflict(m) | FwError::Failed(m) => f.write_str(m),
            FwError::NoNft => f.write_str("nft is not installed (package nftables)"),
        }
    }
}

pub type Result<T> = std::result::Result<T, FwError>;

/// `<state>/firewall/trial.json`: what a change goes back to.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Trial {
    token: String,
    owner: String,
    deadline_ms: u64,
    timeout_s: u32,
    /// The settings under test.
    settings: FwSettings,
    /// The confirmed settings before it (`None`: never saved, the firewall was off).
    previous: Option<FwSettings>,
    /// This boot (`/proc/sys/kernel/random/boot_id`) and the deadline on its
    /// `CLOCK_BOOTTIME`: an NTP step does not move it.
    boot_id: String,
    boot_deadline_ms: u64,
}

impl Trial {
    fn expired(&self, now_ms: u64, boot: Option<&(String, u64)>) -> bool {
        match boot {
            Some((id, ms)) if !self.boot_id.is_empty() => *id != self.boot_id || *ms >= self.boot_deadline_ms,
            _ => now_ms >= self.deadline_ms,
        }
    }
}

fn boot_clock() -> Option<(String, u64)> {
    let id = std::fs::read_to_string("/proc/sys/kernel/random/boot_id").ok()?.trim().to_string();
    // SAFETY: zeroed out-parameter for clock_gettime
    let mut ts: libc::timespec = unsafe { std::mem::zeroed() };
    if unsafe { libc::clock_gettime(libc::CLOCK_BOOTTIME, &mut ts) } != 0 || id.is_empty() {
        return None;
    }
    Some((id, ts.tv_sec as u64 * 1000 + ts.tv_nsec as u64 / 1_000_000))
}

fn token() -> Result<String> {
    let mut b = [0u8; 18];
    getrandom::fill(&mut b).map_err(|e| FwError::Failed(format!("no random token for the confirmation: {e}")))?;
    Ok(b.iter().map(|x| format!("{x:02x}")).collect())
}

fn subtle_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

struct Lock(#[allow(dead_code)] std::fs::File);

/// Who sends a change, for the lockout guard (rynasd fills it from the connection).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Client {
    pub ip: IpAddr,
    /// The NAS address the browser connected to (`None` or loopback: through the web access
    /// proxy).
    pub local: Option<std::net::SocketAddr>,
}

pub struct Firewall {
    state: PathBuf,
    run: Arc<dyn FwRunner>,
    rynasctl: String,
}

// ------------------------------------------------------------------ inventory

/// One listening socket of `ss -H -lntup`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Listener {
    pub proto: FwProto,
    pub port: u16,
    pub programs: Vec<String>,
}

/// The sockets reachable from the network in `ss -H -lntup` text (loopback ones left out).
pub fn listeners(ss: &str) -> Vec<Listener> {
    let mut out = Vec::new();
    for l in ss.lines() {
        let w: Vec<&str> = l.split_whitespace().collect();
        if w.len() < 5 {
            continue;
        }
        let proto = match w[0] {
            "tcp" => FwProto::Tcp,
            "udp" => FwProto::Udp,
            _ => continue,
        };
        let local = w[4];
        let Some((addr, port)) = local.rsplit_once(':') else { continue };
        let Ok(port) = port.parse::<u16>() else { continue };
        let addr = addr.split('%').next().unwrap_or("").trim_start_matches('[').trim_end_matches(']');
        if let Ok(ip) = addr.parse::<IpAddr>()
            && ip.is_loopback()
        {
            continue;
        }
        let mut programs = Vec::new();
        if let Some(i) = l.find("users:(") {
            // users:(("rpcbind",pid=640,fd=5),("systemd",pid=1,fd=197))
            for part in l[i + 7..].split("(\"").skip(1) {
                if let Some(name) = part.split('"').next()
                    && !name.is_empty()
                    && !programs.iter().any(|x| x == name)
                {
                    programs.push(name.to_string());
                }
            }
        }
        // socket activation: systemd holds the socket next to the program
        if programs.len() > 1 {
            programs.retain(|p| p != "systemd");
        }
        out.push(Listener { proto, port, programs });
    }
    out
}

/// A known service by the program that listens.
fn service_of(program: &str) -> Option<&'static str> {
    Some(match program {
        "smbd" | "nmbd" | "samba" | "samba-dcerpcd" => "smb",
        "rpcbind" | "rpc.mountd" | "rpc.statd" | "rpc.rquotad" => "nfs",
        "sshd" => "ssh",
        "rynas-web" => "rynas",
        "rynas-caddy" | "caddy" => "web_access",
        "upsd" => "ups",
        "rsync" => "rsync",
        "avahi-daemon" => "mdns",
        "wsdd" | "wsdd2" => "wsd",
        "tailscaled" => "tailscale",
        "syncthing" => "syncthing",
        "dnsmasq" | "named" | "unbound" | "pihole-FTL" => "dns",
        "vsftpd" | "proftpd" | "pure-ftpd" => "ftp",
        "minidlnad" | "minidlna" => "dlna",
        "cupsd" => "printing",
        "chronyd" | "ntpd" => "ntp",
        _ => return None,
    })
}

/// Fixed ports of a known service (whatever else it listens on, such as Avahi's random reply
/// ports); the rsync daemon's is the configured one.
fn canonical(id: &str, rsync_port: u16) -> Option<Vec<FwPorts>> {
    use FwProto::*;
    let p = FwPorts::one;
    Some(match id {
        "smb" => vec![p(Tcp, 139), p(Tcp, 445), p(Udp, 137), p(Udp, 138)],
        "mdns" => vec![p(Udp, 5353)],
        "ups" => vec![p(Tcp, 3493)],
        "rsync" => vec![p(Tcp, rsync_port)],
        _ => return None,
    })
}

/// What listens, grouped by service. `nfs`: `nfs_ports` (the NFS settings' fixed ports, 2049
/// included) when port 2049 listens. UDP ports in the ephemeral range of programs that are not
/// known are left out (replies of clients, not services). The rsync daemon on the default
/// port ([`inventory_with`]).
pub fn inventory(ss: &str, ephemeral: (u16, u16), nfs_ports: &[FwPorts]) -> Vec<FwService> {
    inventory_with(ss, ephemeral, nfs_ports, rynas_api_types::RSYNC_PORT_DEFAULT)
}

/// [`inventory`] with the rsync daemon's port: a socket held by systemd alone on it is
/// rynas's socket-activated rsync daemon (`rynas-rsyncd.socket`).
pub fn inventory_with(ss: &str, ephemeral: (u16, u16), nfs_ports: &[FwPorts], rsync_port: u16) -> Vec<FwService> {
    let mut by: BTreeMap<String, (BTreeSet<String>, BTreeSet<FwPorts>)> = BTreeMap::new();
    for l in listeners(ss) {
        if l.programs.iter().any(|p| p == "docker-proxy") {
            continue;
        }
        // DHCP clients (68, 546): always let through by the table itself
        if l.proto == FwProto::Udp && matches!(l.port, 68 | 546) {
            continue;
        }
        let known = l.programs.iter().find_map(|p| service_of(p));
        let id = match (known, l.programs.first()) {
            (Some(k), _) => k.to_string(),
            (None, _) if l.port == 2049 => "nfs".into(),
            (None, Some(p)) if p == "systemd" && l.proto == FwProto::Tcp && l.port == rsync_port => "rsync".into(),
            (None, Some(p)) => format!("proc:{p}"),
            (None, None) => format!("port:{}/{}", if l.proto == FwProto::Tcp { "tcp" } else { "udp" }, l.port),
        };
        if known.is_none() && l.proto == FwProto::Udp && (ephemeral.0..=ephemeral.1).contains(&l.port) {
            continue;
        }
        let e = by.entry(id).or_default();
        e.0.extend(l.programs.iter().cloned());
        e.1.insert(FwPorts::one(l.proto, l.port));
    }
    // NFS's side services listen on kernel ports without a program (lockd)
    if by.contains_key("nfs") {
        let e = by.get_mut("nfs").expect("present");
        e.1.extend(nfs_ports.iter().copied());
        for p in nfs_ports {
            by.remove(&format!("port:{}/{}", if p.proto == FwProto::Tcp { "tcp" } else { "udp" }, p.from));
        }
    }
    by.into_iter()
        .map(|(id, (programs, ports))| {
            let ports = canonical(&id, rsync_port).unwrap_or_else(|| ports.into_iter().collect());
            FwService { id, programs: programs.into_iter().collect(), ports }
        })
        .collect()
}

#[derive(Deserialize)]
struct IpAddrInfo {
    #[serde(default)]
    local: String,
    #[serde(default)]
    prefixlen: u8,
}

#[derive(Deserialize)]
struct IpLink {
    ifname: String,
    #[serde(default)]
    flags: Vec<String>,
    #[serde(default)]
    addr_info: Vec<IpAddrInfo>,
    /// The bridge (or bond) this one is a port of.
    #[serde(default)]
    master: Option<String>,
}

/// Cards of the firewall in `ip -j addr` JSON: no loopback, no container bridges
/// ([`container_bridges`]) or their virtual ends.
pub fn cards(ip_json: &str, chosen: &[FwIface], bridges: &[String]) -> Vec<FwIfaceInfo> {
    let links: Vec<IpLink> = serde_json::from_str(ip_json).unwrap_or_default();
    links
        .into_iter()
        .filter(|l| l.ifname != "lo" && !l.ifname.starts_with("veth") && !bridges.contains(&l.ifname))
        .map(|l| FwIfaceInfo {
            zone: chosen.iter().find(|c| c.name == l.ifname).map(|c| c.zone).unwrap_or_default(),
            auto_vpn: vpn_name(&l.ifname),
            addresses: l.addr_info.iter().filter(|a| !a.local.is_empty()).map(|a| format!("{}/{}", a.local, a.prefixlen)).collect(),
            // switched on with a cable in (a card switched on without a cable says NO-CARRIER;
            // tunnels have no carrier flag at all)
            up: l.flags.iter().any(|f| f == "UP") && !l.flags.iter().any(|f| f == "NO-CARRIER"),
            name: l.ifname,
        })
        .collect()
}

/// The bridges of the container networks, whose traffic to the NAS always passes: `docker0`
/// and those of Docker's own list (`docker`, its last answer: some may be made again only
/// when Docker starts). Until Docker has answered once, the bridges in `ip_json`
/// (`ip -j addr`) with a name as Docker makes them, `br-` and 12 hex digits. Never one only
/// because it is called `br-…`: people name the bridge of their LAN card that way.
///
/// A bridge with a port that is not a container's end carries a card of the NAS or a virtual
/// machine: it is filtered like a card even when Docker uses it too.
pub fn container_bridges(ip_json: &str, docker: Option<&[String]>) -> Vec<String> {
    let links: Vec<IpLink> = serde_json::from_str(ip_json).unwrap_or_default();
    let mut v = vec!["docker0".to_string()];
    match docker {
        Some(d) => v.extend(d.iter().filter(|n| valid_ifname(n)).cloned()),
        None => v.extend(links.iter().map(|l| &l.ifname).filter(|n| docker_made(n)).cloned()),
    }
    v.retain(|b| {
        !links.iter().any(|l| l.master.as_ref() == Some(b) && !["veth", "dummy"].iter().any(|p| l.ifname.starts_with(p)))
    });
    v.sort();
    v.dedup();
    v
}

/// `br-` and 12 hex digits: the name Docker gives a network's bridge.
fn docker_made(name: &str) -> bool {
    name.strip_prefix("br-").is_some_and(|x| x.len() == 12 && x.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)))
}

/// The place of a connection from `ip` that reached the NAS address `local`, under the cards'
/// choices (`cards` with their addresses and zones). The same order as the table: a chosen
/// card, a VPN card, then private addresses and the home cards' own networks
/// ([`render::local_nets`]) are local network.
pub fn zone_of(ip: &IpAddr, local: Option<&IpAddr>, cards: &[FwIfaceInfo], local_networks: &[String]) -> FwZone {
    let card = local.filter(|l| !l.is_loopback()).and_then(|l| {
        cards.iter().find(|c| c.addresses.iter().any(|a| a.split('/').next().and_then(|x| x.parse::<IpAddr>().ok()) == Some(*l)))
    });
    // a tailnet address comes in on Tailscale's card whatever address of the NAS it asked for
    // (the NAS can announce its own network to the tailnet)
    let card = cards.iter().find(|c| is_tailnet(ip) && c.name.starts_with("tailscale")).or(card);
    let chosen: Vec<FwIface> = cards.iter().map(|c| FwIface { name: c.name.clone(), zone: c.zone }).collect();
    let home = render::local_nets(
        &FwSettings { interfaces: chosen, local_networks: local_networks.to_vec(), ..FwSettings::default() },
        cards,
    );
    let in_home = home.v4.iter().chain(&home.v6).any(|n| net_contains(n, ip));
    match card.map(|c| (c.zone, c.auto_vpn)) {
        Some((FwIfaceZone::Lan, _)) => FwZone::Lan,
        Some((FwIfaceZone::Vpn, _)) | Some((FwIfaceZone::Auto, true)) => FwZone::Vpn,
        Some((FwIfaceZone::Internet, _)) => FwZone::Internet,
        _ if is_tailnet(ip) && card.is_none() => FwZone::Vpn,
        _ if is_private(ip) || ip.is_loopback() || in_home => FwZone::Lan,
        _ => FwZone::Internet,
    }
}

// ------------------------------------------------------------------ suggestion and checks

/// Where a service is reachable from in the suggestion.
fn suggested_zones(id: &str) -> Vec<FwZone> {
    match id {
        // their own access rules decide (web access routes, Tailscale's peers)
        "web_access" | "tailscale" => FwZone::ALL.to_vec(),
        _ => vec![FwZone::Lan, FwZone::Vpn],
    }
}

/// The settings a first save starts from: every service and container listening now,
/// reachable from the local network and VPNs (the web access proxy and Tailscale from
/// everywhere), ping likewise, everything else too.
pub fn suggestion(services: &[FwService], containers: &[FwContainer]) -> FwSettings {
    let local = || FwAllow { zones: vec![FwZone::Lan, FwZone::Vpn], addresses: vec![] };
    let mut rules: Vec<FwRule> = services
        .iter()
        .map(|s| FwRule {
            id: format!("svc:{}", s.id),
            kind: FwRuleKind::Service,
            label: String::new(),
            ports: s.ports.clone(),
            allow: FwAllow { zones: suggested_zones(&s.id), addresses: vec![] },
        })
        .collect();
    rules.extend(containers.iter().filter(|c| !c.ports.is_empty()).map(|c| FwRule {
        id: format!("ctr:{}", c.name),
        kind: FwRuleKind::Container,
        label: String::new(),
        ports: c.ports.clone(),
        allow: local(),
    }));
    rules.push(FwRule { id: "ping".into(), kind: FwRuleKind::Ping, label: String::new(), ports: vec![], allow: local() });
    rules.push(FwRule { id: "other".into(), kind: FwRuleKind::Other, label: String::new(), ports: vec![], allow: local() });
    FwSettings { enabled: false, interfaces: vec![], rules, local_networks: vec![] }
}

fn valid_ifname(n: &str) -> bool {
    !n.is_empty() && n.len() <= 15 && n.bytes().all(|b| b.is_ascii_alphanumeric() || b"._@-".contains(&b))
}

/// An address or network as nft takes it, normalized (`192.0.2.0/24`); `None` when invalid.
pub fn normal_net(s: &str) -> Option<String> {
    let s = s.trim();
    let (base, len) = match s.split_once('/') {
        Some((b, l)) => (b, Some(l.parse::<u8>().ok()?)),
        None => (s, None),
    };
    let ip: IpAddr = base.parse().ok()?;
    let max = if ip.is_ipv4() { 32 } else { 128 };
    match len {
        None => Some(ip.to_string()),
        Some(l) if l > max => None,
        Some(l) if l == max => Some(ip.to_string()),
        Some(l) => {
            // nft refuses host bits in a prefix: keep the network
            let net = match ip {
                IpAddr::V4(a) => IpAddr::V4((u32::from(a) & if l == 0 { 0 } else { u32::MAX << (32 - l) }).into()),
                IpAddr::V6(a) => IpAddr::V6((u128::from(a) & if l == 0 { 0 } else { u128::MAX << (128 - l) }).into()),
            };
            Some(format!("{net}/{l}"))
        }
    }
}

/// Checks and normalizes the settings (sorted unique zones, normalized addresses).
pub fn validate(s: &mut FwSettings) -> Result<()> {
    let mut seen = BTreeSet::new();
    for i in &s.interfaces {
        if !valid_ifname(&i.name) {
            return Err(FwError::Invalid("interfaces", format!("{:?} is not a network card name", i.name)));
        }
        if !seen.insert(i.name.clone()) {
            return Err(FwError::Invalid("interfaces", format!("{} is listed twice", i.name)));
        }
    }
    s.interfaces.retain(|i| i.zone != FwIfaceZone::Auto);
    if s.local_networks.len() > FW_MAX_ADDRESSES {
        return Err(FwError::Invalid("local_networks", format!("at most {FW_MAX_ADDRESSES} networks")));
    }
    let mut nets = Vec::new();
    for n in &s.local_networks {
        let v = normal_net(n).ok_or_else(|| FwError::Invalid("local_networks", format!("{n:?} is not an address or network")))?;
        if !nets.contains(&v) {
            nets.push(v);
        }
    }
    s.local_networks = nets;
    if s.rules.len() > FW_MAX_RULES {
        return Err(FwError::Invalid("rules", format!("at most {FW_MAX_RULES} rows")));
    }
    let mut ids = BTreeSet::new();
    for r in &mut s.rules {
        if r.id.is_empty() || r.id.len() > 128 || r.id.chars().any(char::is_control) || !ids.insert(r.id.clone()) {
            return Err(FwError::Invalid("rules", format!("row id {:?} is empty, too long or repeated", r.id)));
        }
        let fixed = match r.kind {
            FwRuleKind::Ping => Some("ping"),
            FwRuleKind::Other => Some("other"),
            _ => None,
        };
        if fixed.is_some_and(|f| f != r.id) {
            return Err(FwError::Invalid("rules", format!("row {} has the wrong kind", r.id)));
        }
        let prefix = match r.kind {
            FwRuleKind::Service => Some("svc:"),
            FwRuleKind::Container => Some("ctr:"),
            FwRuleKind::Custom => Some("custom:"),
            _ => None,
        };
        if prefix.is_some_and(|p| !r.id.starts_with(p) || r.id.len() == p.len()) {
            return Err(FwError::Invalid("rules", format!("row {} has the wrong kind", r.id)));
        }
        if fixed.is_some() {
            r.ports.clear();
        } else if r.ports.is_empty() || r.ports.len() > FW_MAX_PORTS {
            return Err(FwError::Invalid("rules", format!("row {}: 1-{FW_MAX_PORTS} ports", r.id)));
        }
        for p in &r.ports {
            if p.from == 0 || p.from > p.to {
                return Err(FwError::Invalid("rules", format!("row {}: port {}-{} is not valid", r.id, p.from, p.to)));
            }
        }
        r.ports.sort_unstable();
        r.ports.dedup();
        if r.kind == FwRuleKind::Custom {
            r.label = r.label.trim().to_string();
            if r.label.is_empty() || r.label.chars().count() > 64 || r.label.chars().any(char::is_control) {
                return Err(FwError::Invalid("rules", format!("row {}: a name of 1-64 characters", r.id)));
            }
        } else {
            r.label.clear();
        }
        r.allow.zones.sort_unstable();
        r.allow.zones.dedup();
        if r.allow.addresses.len() > FW_MAX_ADDRESSES {
            return Err(FwError::Invalid("rules", format!("row {}: at most {FW_MAX_ADDRESSES} addresses", r.id)));
        }
        let mut addrs = Vec::new();
        for a in &r.allow.addresses {
            let n = normal_net(a).ok_or_else(|| FwError::Invalid("rules", format!("row {}: {a:?} is not an address or network", r.id)))?;
            if !addrs.contains(&n) {
                addrs.push(n);
            }
        }
        r.allow.addresses = addrs;
    }
    for (kind, id) in [(FwRuleKind::Ping, "ping"), (FwRuleKind::Other, "other")] {
        if !s.rules.iter().any(|r| r.kind == kind) {
            return Err(FwError::Invalid("rules", format!("the row {id} is missing")));
        }
    }
    Ok(())
}

/// Rows whose service or container listens on other ports now.
pub fn ports_changed(s: &FwSettings, services: &[FwService], containers: &[FwContainer]) -> Vec<String> {
    s.rules
        .iter()
        .filter(|r| {
            let now = match r.kind {
                FwRuleKind::Service => services.iter().find(|x| r.id.strip_prefix("svc:") == Some(x.id.as_str())).map(|x| &x.ports),
                FwRuleKind::Container => containers
                    .iter()
                    .find(|x| r.id.strip_prefix("ctr:") == Some(x.name.as_str()) && !x.ports.is_empty())
                    .map(|x| &x.ports),
                _ => None,
            };
            now.is_some_and(|p| {
                let mut a = p.clone();
                a.sort_unstable();
                a != r.ports
            })
        })
        .map(|r| r.id.clone())
        .collect()
}

// ------------------------------------------------------------------ engine

impl Firewall {
    /// `state`: rynasd's state directory (the engine uses `<state>/firewall`).
    pub fn new(state: impl Into<PathBuf>, run: Arc<dyn FwRunner>) -> Self {
        Firewall { state: state.into().join("firewall"), run, rynasctl: RYNASCTL.into() }
    }

    pub fn with_rynasctl(mut self, path: &str) -> Self {
        self.rynasctl = path.into();
        self
    }

    fn run(&self, argv: &[&str]) -> Out {
        self.run.run(argv).unwrap_or_else(|e| Out { code: None, stdout: String::new(), stderr: e })
    }

    fn lock(&self) -> Result<Lock> {
        let io = |e: std::io::Error| FwError::Failed(format!("{}: {e}", self.state.display()));
        std::fs::create_dir_all(&self.state).map_err(io)?;
        let f = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(self.state.join("lock")).map_err(io)?;
        // SAFETY: flock on a descriptor we own
        if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX) } < 0 {
            return Err(io(std::io::Error::last_os_error()));
        }
        Ok(Lock(f))
    }

    fn read_json<T: serde::de::DeserializeOwned>(&self, name: &str) -> Option<T> {
        serde_json::from_slice(&std::fs::read(self.state.join(name)).ok()?).ok()
    }

    fn write_file(&self, name: &str, data: Option<&[u8]>) -> Result<()> {
        let p = self.state.join(name);
        let io = |e: std::io::Error| FwError::Failed(format!("{}: {e}", p.display()));
        match data {
            Some(d) => {
                std::fs::create_dir_all(&self.state).map_err(io)?;
                let tmp = self.state.join(format!("{name}.new"));
                std::fs::write(&tmp, d).map_err(io)?;
                // on disk before the rename: after a power cut an empty settings.json would
                // read as "never saved", i.e. the firewall silently off
                std::fs::File::open(&tmp).and_then(|f| f.sync_all()).map_err(io)?;
                std::fs::rename(&tmp, &p).map_err(io)
            }
            None => match std::fs::remove_file(&p) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(io(e)),
                _ => Ok(()),
            },
        }
    }

    /// The confirmed settings (`None`: never saved).
    pub fn saved(&self) -> Option<FwSettings> {
        self.read_json("settings.json")
    }

    fn read_trial(&self) -> Option<Trial> {
        self.read_json("trial.json")
    }

    fn write_trial(&self, t: Option<&Trial>) -> Result<()> {
        self.write_file("trial.json", t.map(|t| serde_json::to_vec_pretty(t).expect("serializable")).as_deref())
    }

    /// Path of the confirmed rules loaded at boot.
    pub fn boot_rules(&self) -> PathBuf {
        self.state.join("rules.nft")
    }

    /// `inet rynas` is loaded.
    pub fn active(&self) -> bool {
        self.run.has_nft() && self.run(&[NFT, "list", "table", "inet", TABLE]).ok()
    }

    pub fn services(&self, nfs_ports: &[FwPorts]) -> Vec<FwService> {
        let o = self.run(&["ss", "-H", "-lntup"]);
        inventory_with(&o.stdout, self.run.ephemeral(), nfs_ports, rsync_port(Path::new("/")))
    }

    /// The local networks of the table (private ranges, the home cards' own networks, the
    /// networks added by hand), whether the firewall is on or not: the rsync daemon's
    /// default `hosts allow`.
    pub fn local_networks(&self) -> Vec<String> {
        let s = match (self.read_trial(), self.saved()) {
            (Some(t), _) => t.settings,
            (None, Some(s)) => s,
            (None, None) => FwSettings::default(),
        };
        let local = self.local(&s);
        let mut v = private_networks();
        for n in local.v4.into_iter().chain(local.v6) {
            if !v.contains(&n) {
                v.push(n);
            }
        }
        v
    }

    /// Whether the internet may reach the service `id` (`svc:<id>`): the table is not
    /// loaded, or the service's row (or "everything else" without one) allows the internet
    /// place.
    pub fn open_to_internet(&self, id: &str) -> bool {
        let Some(s) = self.read_trial().map(|t| t.settings).or_else(|| self.saved()) else {
            return true;
        };
        if !s.enabled || !self.active() {
            return true;
        }
        let rule = s.rules.iter().find(|r| r.id == format!("svc:{id}")).or_else(|| s.rules.iter().find(|r| r.kind == FwRuleKind::Other));
        rule.is_some_and(|r| r.allow.zones.contains(&FwZone::Internet))
    }

    /// `ip -j addr` and the container bridges of now.
    fn links(&self) -> (String, Vec<String>) {
        let ip = self.run(&["ip", "-j", "addr"]).stdout;
        let docker: Option<Vec<String>> = self.read_json("bridges.json");
        let bridges = container_bridges(&ip, docker.as_deref());
        (ip, bridges)
    }

    pub fn cards(&self, chosen: &[FwIface]) -> Vec<FwIfaceInfo> {
        let (ip, bridges) = self.links();
        cards(&ip, chosen, &bridges)
    }

    /// What the table of `s` takes from the cards of now.
    fn local(&self, s: &FwSettings) -> render::Local {
        let (ip, bridges) = self.links();
        let nets = render::local_nets(s, &cards(&ip, &s.interfaces, &bridges));
        render::Local { bridges, ..nets }
    }

    /// Docker's list of its bridges ([`container_bridges`]), kept for the rules written while
    /// it does not answer (it starts after rynasd; `rynasctl firewall rollback`).
    pub fn learn_docker(&self, bridges: &[String]) -> Result<()> {
        let _lock = self.lock()?;
        if self.read_json::<Vec<String>>("bridges.json").as_deref() == Some(bridges) {
            return Ok(());
        }
        self.write_file("bridges.json", Some(&serde_json::to_vec(bridges).expect("serializable")))?;
        // the boot rules follow, so a new network is known from the next boot on (those of
        // another version are left to `ensure_loaded`, which loads them too)
        let Some(s) = self.saved().filter(|s| s.enabled) else { return Ok(()) };
        let text = self.text(&s);
        let boot = std::fs::read_to_string(self.boot_rules()).unwrap_or_default();
        if boot != text && without_networks(&boot) == without_networks(&text) {
            self.write_file("rules.nft", Some(text.as_bytes()))?;
        }
        Ok(())
    }

    fn other_firewalls(&self) -> Vec<String> {
        ["ufw", "firewalld"]
            .into_iter()
            .filter(|u| self.run(&["systemctl", "is-active", &format!("{u}.service")]).stdout.trim() == "active")
            .map(String::from)
            .collect()
    }

    /// `GET /network/firewall`: `containers` from Docker, `nfs_ports` from the NFS settings.
    pub fn state(&self, client: Option<&Client>, containers: Vec<FwContainer>, nfs_ports: &[FwPorts]) -> FwState {
        let services = self.services(nfs_ports);
        let trial = self.read_trial();
        let saved = self.saved();
        let configured = saved.is_some() || trial.is_some();
        let settings = match (&trial, saved) {
            (Some(t), _) => t.settings.clone(),
            (None, Some(s)) => s,
            (None, None) => suggestion(&services, &containers),
        };
        let interfaces = self.cards(&settings.interfaces);
        let active = self.active();
        let mut problems = Vec::new();
        if !self.run.has_nft() {
            problems.push(FwProblem { code: FwProblemCode::NftMissing, subject: None });
        }
        for f in self.other_firewalls() {
            problems.push(FwProblem { code: FwProblemCode::OtherFirewall, subject: Some(f) });
        }
        if settings.enabled && !active && self.run.has_nft() {
            problems.push(FwProblem { code: FwProblemCode::NotLoaded, subject: None });
        }
        let changed = if configured { ports_changed(&settings, &services, &containers) } else { vec![] };
        if !changed.is_empty() {
            problems.push(FwProblem { code: FwProblemCode::PortsChanged, subject: Some(changed.join(",")) });
        }
        let client = client.map(|c| FwClient {
            address: c.ip.to_string(),
            zone: zone_of(&c.ip, c.local.as_ref().map(|l| l.ip()).as_ref(), &interfaces, &settings.local_networks),
            port: client_port(c),
        });
        FwState {
            settings,
            configured,
            active,
            services,
            containers,
            interfaces,
            client,
            trial: trial.map(|t| FwTrial { owner: t.owner, token: t.token, deadline_ms: t.deadline_ms, timeout_s: t.timeout_s }),
            problems,
        }
    }

    /// Checks `text` with `nft -c`, then loads it.
    fn load(&self, text: &str) -> Result<()> {
        if !self.run.has_nft() {
            return Err(FwError::NoNft);
        }
        self.write_file("candidate.nft", Some(text.as_bytes()))?;
        let path = self.state.join("candidate.nft");
        let p = path.to_string_lossy();
        let c = self.run(&[NFT, "-c", "-f", &p]);
        if !c.ok() {
            return Err(FwError::Failed(format!("the rules were refused: {}", c.stderr.trim())));
        }
        let o = self.run(&[NFT, "-f", &p]);
        if !o.ok() {
            return Err(FwError::Failed(format!("the rules could not be loaded: {}", o.stderr.trim())));
        }
        Ok(())
    }

    /// Removes `inet rynas` (nothing when it is not there).
    fn unload(&self) -> Result<()> {
        if !self.run.has_nft() {
            return Ok(());
        }
        self.load(&render::removal())
    }

    /// Loads `s` (on) or removes the table (off).
    fn put(&self, s: &FwSettings) -> Result<()> {
        if !s.enabled {
            self.unload()?;
            return self.write_file("local.json", None);
        }
        let local = self.local(s);
        self.load(&render(s, &local))?;
        self.write_file("local.json", Some(&serde_json::to_vec(&local).expect("serializable")))
    }

    /// The table of `s` with the home networks and container bridges of now.
    fn text(&self, s: &FwSettings) -> String {
        render(s, &self.local(s))
    }

    /// Saves `s` as confirmed: settings.json and the boot rules.
    fn keep(&self, s: &FwSettings) -> Result<()> {
        self.write_file("settings.json", Some(&serde_json::to_vec_pretty(s).expect("serializable")))?;
        let rules = s.enabled.then(|| self.text(s));
        self.write_file("rules.nft", rules.as_deref().map(str::as_bytes))
    }

    /// The addresses of the cards changed (a new network of Docker shows that way too): the
    /// home networks and the container bridges of the loaded table follow (`true` when the
    /// sets changed). Nothing when the firewall is off or not loaded.
    pub fn refresh_local(&self) -> Result<bool> {
        let _lock = self.lock()?;
        let s = match (self.read_trial(), self.saved()) {
            (Some(t), _) => t.settings,
            (None, Some(s)) => s,
            (None, None) => return Ok(false),
        };
        if !s.enabled || !self.active() {
            return Ok(false);
        }
        let local = self.local(&s);
        if self.read_json::<render::Local>("local.json").as_ref() == Some(&local) {
            return Ok(false);
        }
        if let Err(e) = self.load(&render::set_update(&local)) {
            // a table loaded by another version (a change under test during the upgrade) may
            // not have every set: the whole table then
            tracing::info!("firewall: the sets of the loaded table were refused ({e}), loading it again");
            self.load(&render(&s, &local))?;
        }
        self.write_file("local.json", Some(&serde_json::to_vec(&local).expect("serializable")))?;
        Ok(true)
    }

    /// A service whose port is set in its own settings (the rsync daemon) moved: its row
    /// (`svc:<id>`) takes `ports` in the confirmed settings and in a change under test (both
    /// what it tests and what it would go back to), and a loaded table is brought up to date,
    /// so the firewall keeps letting in what the row allowed. `false`: no such row, or it is
    /// on `ports` already (nothing written, nothing loaded).
    pub fn follow_service_ports(&self, id: &str, ports: &[FwPorts]) -> Result<bool> {
        let _lock = self.lock()?;
        let rid = format!("svc:{id}");
        let mut want = ports.to_vec();
        want.sort_unstable();
        let fix = |s: &mut FwSettings| {
            let mut changed = false;
            for r in s.rules.iter_mut().filter(|r| r.kind == FwRuleKind::Service && r.id == rid) {
                if r.ports != want {
                    r.ports = want.clone();
                    changed = true;
                }
            }
            changed
        };
        let mut trial = self.read_trial();
        let mut saved = self.saved();
        let trial_changed = trial.as_mut().is_some_and(|t| {
            let a = fix(&mut t.settings);
            let b = t.previous.as_mut().is_some_and(fix);
            a || b
        });
        let saved_changed = saved.as_mut().is_some_and(fix);
        if !trial_changed && !saved_changed {
            return Ok(false);
        }
        if let Some(s) = saved.as_ref().filter(|_| saved_changed) {
            self.keep(s)?;
        }
        if trial_changed {
            self.write_trial(trial.as_ref())?;
        }
        if let Some(s) = trial.map(|t| t.settings).or(saved)
            && s.enabled
            && self.active()
        {
            self.put(&s)?;
        }
        Ok(true)
    }

    fn arm_timer(&self, seconds: u32) -> std::result::Result<(), String> {
        let timer = format!("{ROLLBACK_UNIT}.timer");
        let service = format!("{ROLLBACK_UNIT}.service");
        let _ = self.run.run(&["systemctl", "stop", &timer]);
        let _ = self.run.run(&["systemctl", "reset-failed", &timer, &service]);
        let unit = format!("--unit={ROLLBACK_UNIT}");
        let on = format!("--on-active={seconds}s");
        let o = self.run(&[
            "systemd-run", &unit, "--description=rynas: undo an unconfirmed firewall change", &on,
            "--timer-property=AccuracySec=1s", "--collect", &self.rynasctl, "firewall", "rollback",
        ]);
        if o.ok() { Ok(()) } else { Err(format!("cannot arm the rollback timer: {}", o.stderr.trim())) }
    }

    fn disarm_timer(&self) {
        let _ = self.run.run(&["systemctl", "stop", &format!("{ROLLBACK_UNIT}.timer")]);
    }

    /// `PUT /network/firewall`: the trial when the change waits for a confirmation.
    pub fn apply(&self, mut new: FwSettings, timeout_s: Option<u32>, owner: &str, client: Option<&Client>) -> Result<Option<FwTrial>> {
        let timeout_s = timeout_s.unwrap_or(FW_TIMEOUT_DEFAULT_S);
        if !(FW_TIMEOUT_MIN_S..=FW_TIMEOUT_MAX_S).contains(&timeout_s) {
            return Err(FwError::Invalid("timeout_s", format!("the confirmation time must be {FW_TIMEOUT_MIN_S}-{FW_TIMEOUT_MAX_S} s")));
        }
        validate(&mut new)?;
        if new.enabled && !self.run.has_nft() {
            return Err(FwError::NoNft);
        }
        if new.enabled
            && let Some(c) = client
            && !c.ip.is_loopback()
        {
            let zone = zone_of(&c.ip, c.local.as_ref().map(|l| l.ip()).as_ref(), &self.cards(&new.interfaces), &new.local_networks);
            let port = client_port(c);
            if !allows(&new, zone, &c.ip, FwProto::Tcp, port) {
                return Err(FwError::Lockout(format!(
                    "with these rules this browser ({}, {}) could not reach port {port} any more",
                    c.ip,
                    zone_word(zone)
                )));
            }
        }
        let _lock = self.lock()?;
        if self.read_trial().is_some() {
            return Err(FwError::Conflict("a firewall change waits for its confirmation: keep it or undo it first".into()));
        }
        let previous = self.saved();
        if !new.enabled {
            self.put(&new)?;
            self.keep(&new)?;
            return Ok(None);
        }
        let token = token()?;
        let deadline_ms = rynas_tasks::now_ms() + u64::from(timeout_s) * 1000;
        let boot = boot_clock();
        let trial = Trial {
            token: token.clone(),
            owner: owner.to_string(),
            deadline_ms,
            timeout_s,
            settings: new.clone(),
            previous,
            boot_id: boot.as_ref().map(|b| b.0.clone()).unwrap_or_default(),
            boot_deadline_ms: boot.as_ref().map(|b| b.1 + u64::from(timeout_s) * 1000).unwrap_or(0),
        };
        // the trial first: a crash after the load still has its way back
        self.write_trial(Some(&trial))?;
        if let Err(e) = self.arm_timer(timeout_s) {
            self.write_trial(None)?;
            return Err(FwError::Failed(e));
        }
        if let Err(e) = self.put(&new) {
            self.disarm_timer();
            let back = trial.previous.clone().unwrap_or_default();
            let _ = self.put(&back);
            self.write_trial(None)?;
            return Err(e);
        }
        Ok(Some(FwTrial { owner: trial.owner, token, deadline_ms, timeout_s }))
    }

    /// `POST /network/firewall/confirm`.
    pub fn confirm(&self, token: &str) -> Result<()> {
        let _lock = self.lock()?;
        let Some(t) = self.read_trial() else {
            return Err(FwError::Conflict("no firewall change waits for a confirmation (undone already?)".into()));
        };
        if t.token.is_empty() || !subtle_eq(t.token.as_bytes(), token.as_bytes()) {
            return Err(FwError::Invalid("token", "this is not the token of the change under test".into()));
        }
        self.disarm_timer();
        self.keep(&t.settings)?;
        self.write_trial(None)
    }

    /// Puts back what the change under test replaced; `false` when there was none.
    pub fn rollback(&self, reason: &str) -> Result<bool> {
        let _lock = self.lock()?;
        let Some(t) = self.read_trial() else { return Ok(false) };
        self.rollback_locked(t, reason)
    }

    fn rollback_locked(&self, t: Trial, reason: &str) -> Result<bool> {
        tracing::warn!("firewall: undoing the unconfirmed change ({reason})");
        let back = t.previous.unwrap_or_default();
        let r = self.put(&back);
        if let Err(e) = &r {
            // the change under test must not stay loaded: it may be the one that shut the
            // administrator out, and nothing tries again once the trial is gone
            tracing::error!("firewall: the confirmed rules did not load ({e}); removing the table");
            if let Err(e) = self.unload() {
                tracing::error!("firewall: removing the table: {e}");
            }
        }
        self.disarm_timer();
        self.write_trial(None)?;
        r.map(|()| true)
    }

    /// Rolls back a trial whose time is over (rynasd, after a restart or at the deadline).
    pub fn expire(&self, now: u64) -> Result<bool> {
        let _lock = self.lock()?;
        match self.read_trial() {
            Some(t) if t.expired(now, boot_clock().as_ref()) => self.rollback_locked(t, "timeout"),
            _ => Ok(false),
        }
    }

    /// The deadline (NAS clock, ms) of the trial, if any.
    pub fn trial_deadline(&self) -> Option<u64> {
        self.read_trial().map(|t| t.deadline_ms)
    }

    /// At rynasd's start: the confirmed rules loaded when they should be and are not (the boot
    /// unit missing or failed). `true` when it loaded them.
    pub fn ensure_loaded(&self) -> Result<bool> {
        let _lock = self.lock()?;
        // the boot unit loaded the home networks of when the rules were confirmed, while
        // local.json holds the last ones seen: the next `refresh_local` must not take the
        // loaded sets for current
        self.write_file("local.json", None)?;
        if self.read_trial().is_some() {
            return Ok(false);
        }
        let Some(s) = self.saved().filter(|s| s.enabled && self.run.has_nft()) else {
            return Ok(false);
        };
        let active = self.active();
        // an upgrade of rynas can write the same settings in other rules (a fix): they reach
        // the boot rules and the loaded table now, not at the next save
        let text = self.text(&s);
        let boot = std::fs::read_to_string(self.boot_rules()).unwrap_or_default();
        let stale = without_networks(&boot) != without_networks(&text);
        if active && !stale {
            return Ok(false);
        }
        self.put(&s)?;
        if stale {
            tracing::info!("firewall: the boot rules were written by another version, written again");
            // up to 0.9.108 every `br-*` passed whole, a LAN card's bridge too
            if boot.contains("iifname \"br-*\" accept") {
                for c in self.cards(&s.interfaces).iter().filter(|c| c.name.starts_with("br-")) {
                    tracing::warn!("firewall: {} is not a container network: the rows decide its connections from now on", c.name);
                }
            }
            self.write_file("rules.nft", Some(text.as_bytes()))?;
        }
        Ok(!active)
    }
}

/// `rules` without the elements of the sets (home networks, container bridges): they follow
/// the cards, which may not be there yet right after a boot.
fn without_networks(rules: &str) -> String {
    rules.lines().filter(|l| !l.trim_start().starts_with("elements = ")).collect::<Vec<_>>().join("\n")
}

/// The port the browser's connection reached: the web access proxy's 443 when it came
/// through it (loopback or no local address).
pub fn client_port(c: &Client) -> u16 {
    match c.local {
        Some(l) if !l.ip().is_loopback() => l.port(),
        _ => 443,
    }
}

fn zone_word(z: FwZone) -> &'static str {
    match z {
        FwZone::Lan => "local network",
        FwZone::Vpn => "VPN",
        FwZone::Internet => "internet",
    }
}
