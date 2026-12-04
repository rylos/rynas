//! The firewall (`/api/v1/network/firewall`), administrators only (D-FIREWALL,
//! `docs/phase2/firewall.md`).
//!
//! rynas keeps one nftables table of its own, `inet rynas`, replaced as a whole at each change
//! and loaded again at boot. It filters what comes in to the NAS and to the containers'
//! published ports; it never filters what goes out, and it never touches the tables of Docker
//! or of other programs.
//!
//! Every connection comes from one of three places ([`FwZone`]): the local network (a private
//! address on a network card that is not marked otherwise), a VPN (Tailscale, WireGuard…) or
//! the internet (everything else, a public address arriving on a home network card too, as
//! when the router forwards a port). Each row of the page ([`FwRule`]) says from where its
//! ports may be reached; the row "everything else" ([`FwRuleKind::Other`]) covers whatever no
//! row names. Turning it on or changing it is a trial: undone by itself unless confirmed in
//! time, from the page that made it.

use serde::{Deserialize, Serialize};

/// Confirmation window of a trial, in seconds.
pub const FW_TIMEOUT_DEFAULT_S: u32 = 90;
pub const FW_TIMEOUT_MIN_S: u32 = 30;
pub const FW_TIMEOUT_MAX_S: u32 = 600;
/// At most this many rows, ports per row and addresses per row.
pub const FW_MAX_RULES: usize = 200;
pub const FW_MAX_PORTS: usize = 32;
pub const FW_MAX_ADDRESSES: usize = 64;

/// Where a connection comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FwZone {
    /// A private address (10/8, 172.16/12, 192.168/16, 169.254/16, fc00::/7, fe80::/10) on a
    /// network card in [`FwIfaceZone::Auto`], or anything on a card marked local.
    Lan,
    /// A VPN card (Tailscale, WireGuard, OpenVPN, ZeroTier) or one marked VPN.
    Vpn,
    /// Everything else.
    Internet,
}

impl FwZone {
    pub const ALL: [FwZone; 3] = [FwZone::Lan, FwZone::Vpn, FwZone::Internet];
}

/// What a network card counts as.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum FwIfaceZone {
    /// VPN by its name (`tailscale*`, `wg*`, `tun*`, `zt*`), otherwise local for private
    /// addresses and internet for the others.
    #[default]
    Auto,
    /// Everything that arrives on it is local network.
    Lan,
    /// Everything that arrives on it is VPN.
    Vpn,
    /// Everything that arrives on it is internet, private addresses too.
    Internet,
}

/// A network card's choice; cards not listed are [`FwIfaceZone::Auto`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FwIface {
    pub name: String,
    pub zone: FwIfaceZone,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FwProto {
    Tcp,
    Udp,
}

/// A port or a range of ports (`from == to` for one).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct FwPorts {
    pub proto: FwProto,
    pub from: u16,
    pub to: u16,
}

impl FwPorts {
    pub fn one(proto: FwProto, port: u16) -> Self {
        FwPorts { proto, from: port, to: port }
    }

    pub fn contains(&self, proto: FwProto, port: u16) -> bool {
        self.proto == proto && (self.from..=self.to).contains(&port)
    }
}

/// From where a row's ports may be reached.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct FwAllow {
    #[serde(default)]
    pub zones: Vec<FwZone>,
    /// Addresses or networks (`192.0.2.7`, `198.51.100.0/24`, `2001:db8::/32`) allowed
    /// whatever their zone.
    #[serde(default)]
    pub addresses: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FwRuleKind {
    /// A service of the NAS ([`FwService`]), by its id.
    Service,
    /// A container's published ports ([`FwContainer`]), by its name.
    Container,
    /// Ports chosen by hand, with a name.
    Custom,
    /// Answers to ping (ICMP/ICMPv6 echo).
    Ping,
    /// Everything no other row names: the services and containers that come later too.
    Other,
}

/// One row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FwRule {
    /// `svc:<service id>`, `ctr:<container name>`, `custom:<n>`, `ping`, `other`.
    pub id: String,
    pub kind: FwRuleKind,
    /// A custom row's name (the others are named by their service or container).
    #[serde(default)]
    pub label: String,
    /// The ports the row covers, as they were when it was saved (services and containers:
    /// copied from [`FwService::ports`] / [`FwContainer::ports`]; empty for ping and other).
    #[serde(default)]
    pub ports: Vec<FwPorts>,
    pub allow: FwAllow,
}

/// What the administrator chooses.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct FwSettings {
    pub enabled: bool,
    #[serde(default)]
    pub interfaces: Vec<FwIface>,
    #[serde(default)]
    pub rules: Vec<FwRule>,
    /// More networks that count as local network (`192.0.2.0/24`, `2001:db8:5::/48`): the
    /// home's other subnets behind its router, which the NAS cannot see on its own cards. The
    /// private ranges and the networks of the home cards (the provider's prefix too, whatever
    /// it is and whenever it changes) are local already.
    #[serde(default)]
    pub local_networks: Vec<String>,
}

/// A service of the NAS that listens on the network now.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FwService {
    /// `smb`, `nfs`, `ssh`, `rynas`, `web_access`, `ups`, `rsync`, `mdns`, `wsd`, `tailscale`,
    /// `syncthing`, `dns`, `ftp`… known to the page; `proc:<name>` for another program,
    /// `port:<tcp|udp>/<n>` for a port without a program (kernel).
    pub id: String,
    /// The programs that listen (`smbd`, `nmbd`).
    pub programs: Vec<String>,
    pub ports: Vec<FwPorts>,
}

/// A container with published ports (the host side).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FwContainer {
    pub name: String,
    pub running: bool,
    pub ports: Vec<FwPorts>,
}

/// A network card as the firewall sees it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FwIfaceInfo {
    pub name: String,
    /// The administrator's choice ([`FwIfaceZone::Auto`] when none).
    pub zone: FwIfaceZone,
    /// What `Auto` means for it now: VPN by name, otherwise `None` (it depends on the
    /// address of each connection: local for private ones, internet for the others).
    pub auto_vpn: bool,
    /// Its addresses (`192.168.1.10/24`).
    pub addresses: Vec<String>,
    pub up: bool,
}

/// The browser that asks, as the firewall sees it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FwClient {
    pub address: String,
    pub zone: FwZone,
    /// The port its connection reached (the web access proxy's 443 when it came through it).
    pub port: u16,
}

/// A change waiting for its confirmation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FwTrial {
    pub owner: String,
    /// Only for the administrator who made the change (empty for the others).
    pub token: String,
    /// NAS clock, ms.
    pub deadline_ms: u64,
    pub timeout_s: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FwProblemCode {
    /// No `nft` (package nftables): the firewall cannot run.
    NftMissing,
    /// Another firewall runs too (`subject`: ufw, firewalld): both filter, whichever blocks
    /// wins.
    OtherFirewall,
    /// The rules are on but the table is not loaded (removed by hand or by another program).
    NotLoaded,
    /// Rows whose service or container listens on other ports now (`subject`: the row ids,
    /// comma-separated): saving again takes the new ports.
    PortsChanged,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FwProblem {
    pub code: FwProblemCode,
    #[serde(default)]
    pub subject: Option<String>,
}

/// `GET /network/firewall`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct FwState {
    /// The confirmed settings, or (during a trial) the ones under test.
    pub settings: FwSettings,
    /// Settings were saved at least once (otherwise `settings` is a suggestion: every service
    /// and container listening now, reachable from the local network and VPNs).
    pub configured: bool,
    /// `inet rynas` is loaded now.
    pub active: bool,
    pub services: Vec<FwService>,
    pub containers: Vec<FwContainer>,
    pub interfaces: Vec<FwIfaceInfo>,
    #[serde(default)]
    pub client: Option<FwClient>,
    #[serde(default)]
    pub trial: Option<FwTrial>,
    #[serde(default)]
    pub problems: Vec<FwProblem>,
}

/// `PUT /network/firewall`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FwApply {
    pub settings: FwSettings,
    #[serde(default)]
    pub timeout_s: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FwApplied {
    /// `None`: applied for good (turned off).
    pub trial: Option<FwTrial>,
}

/// `POST /network/firewall/confirm`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FwConfirm {
    pub token: String,
}

/// Whether `ip` (text) is a private address in the firewall's sense ([`FwZone::Lan`] on an
/// `Auto` card).
pub fn is_private(ip: &std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(a) => a.is_private() || a.is_link_local(),
        std::net::IpAddr::V6(a) => {
            let s = a.segments()[0];
            (s & 0xfe00) == 0xfc00 || (s & 0xffc0) == 0xfe80
        }
    }
}

/// Tailscale's addresses (100.64.0.0/10, fd7a:115c:a1e0::/48).
pub fn is_tailnet(ip: &std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(a) => a.octets()[0] == 100 && (a.octets()[1] & 0xc0) == 64,
        std::net::IpAddr::V6(a) => a.segments()[..3] == [0xfd7a, 0x115c, 0xa1e0],
    }
}

/// A card counts as VPN by its name.
pub fn vpn_name(name: &str) -> bool {
    ["tailscale", "wg", "tun", "zt", "tap"].iter().any(|p| name.starts_with(p))
}

/// Which row covers `port` for a connection (`None`: [`FwRuleKind::Other`]).
pub fn rule_for(settings: &FwSettings, proto: FwProto, port: u16) -> Option<&FwRule> {
    settings.rules.iter().find(|r| {
        matches!(r.kind, FwRuleKind::Service | FwRuleKind::Container | FwRuleKind::Custom)
            && r.ports.iter().any(|p| p.contains(proto, port))
    })
}

/// Whether a connection from `addr` in `zone` to `port` passes under `settings` (on).
pub fn allows(settings: &FwSettings, zone: FwZone, addr: &std::net::IpAddr, proto: FwProto, port: u16) -> bool {
    let other = settings.rules.iter().find(|r| r.kind == FwRuleKind::Other);
    let Some(rule) = rule_for(settings, proto, port).or(other) else { return false };
    rule.allow.zones.contains(&zone) || rule.allow.addresses.iter().any(|a| net_contains(a, addr))
}

/// Whether the address or network `net` (`a.b.c.d`, `a.b.c.d/n`, IPv6 likewise) holds `ip`.
pub fn net_contains(net: &str, ip: &std::net::IpAddr) -> bool {
    let (base, len) = match net.split_once('/') {
        Some((b, l)) => (b, l.parse::<u32>().ok()),
        None => (net, None),
    };
    let Ok(base) = base.trim().parse::<std::net::IpAddr>() else { return false };
    match (base, ip) {
        (std::net::IpAddr::V4(b), std::net::IpAddr::V4(i)) => {
            let len = len.unwrap_or(32).min(32);
            let mask = if len == 0 { 0 } else { u32::MAX << (32 - len) };
            (u32::from(b) & mask) == (u32::from(*i) & mask)
        }
        (std::net::IpAddr::V6(b), std::net::IpAddr::V6(i)) => {
            let len = len.unwrap_or(128).min(128);
            let mask = if len == 0 { 0 } else { u128::MAX << (128 - len) };
            (u128::from(b) & mask) == (u128::from(*i) & mask)
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn places_of_addresses() {
        let ip = |s: &str| s.parse::<std::net::IpAddr>().unwrap();
        assert!(is_private(&ip("192.168.1.4")) && is_private(&ip("fe80::1")) && is_private(&ip("fd00::2")));
        assert!(!is_private(&ip("100.101.2.3")) && !is_private(&ip("8.8.8.8")) && !is_private(&ip("2001:db8::1")));
        assert!(is_tailnet(&ip("100.101.2.3")) && is_tailnet(&ip("fd7a:115c:a1e0::5")) && !is_tailnet(&ip("100.128.0.1")));
        assert!(net_contains("198.51.100.0/24", &ip("198.51.100.77")) && !net_contains("198.51.100.0/24", &ip("198.51.101.1")));
        assert!(net_contains("2001:db8::/32", &ip("2001:db8:5::1")) && net_contains("192.0.2.7", &ip("192.0.2.7")));
        assert!(!net_contains("192.0.2.7", &ip("::1")) && !net_contains("junk", &ip("192.0.2.7")));
    }

    #[test]
    fn a_row_or_everything_else_decides() {
        let ssh = FwRule {
            id: "svc:ssh".into(),
            kind: FwRuleKind::Service,
            label: String::new(),
            ports: vec![FwPorts::one(FwProto::Tcp, 22)],
            allow: FwAllow { zones: vec![FwZone::Vpn], addresses: vec!["203.0.113.9".into()] },
        };
        let other = FwRule {
            id: "other".into(),
            kind: FwRuleKind::Other,
            label: String::new(),
            ports: vec![],
            allow: FwAllow { zones: vec![FwZone::Lan, FwZone::Vpn], addresses: vec![] },
        };
        let s = FwSettings { enabled: true, interfaces: vec![], rules: vec![ssh, other], local_networks: vec![] };
        let lan: std::net::IpAddr = "192.168.1.9".parse().unwrap();
        let far: std::net::IpAddr = "203.0.113.9".parse().unwrap();
        assert!(!allows(&s, FwZone::Lan, &lan, FwProto::Tcp, 22));
        assert!(allows(&s, FwZone::Internet, &far, FwProto::Tcp, 22));
        assert!(allows(&s, FwZone::Lan, &lan, FwProto::Tcp, 8443));
        assert!(!allows(&s, FwZone::Internet, &far, FwProto::Tcp, 8443));
    }
}
