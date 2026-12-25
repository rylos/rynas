//! The nftables text of [`FwSettings`]: the whole `inet rynas` table, first removed in the
//! same transaction (`table` + `delete table` + the new table), so `nft -f` replaces it at once
//! or not at all.
//!
//! - `input` (priority filter - 5, before the tables of Docker, Tailscale or ufw): loopback,
//!   replies, ICMP other than ping, IGMP, DHCP replies and the containers' own networks (the
//!   set `bridges`, [`super::container_bridges`]) always pass; then the addresses of the rows, then each connection goes to the chain of its place
//!   (`in_lan`, `in_vpn`, `in_internet`), where the rows decide in their order (the containers'
//!   too: IPv6 to an IPv4-only container is answered by Docker's proxy on the NAS itself) and
//!   "everything else" closes.
//! - `forward`: only connections to a container's published port (`ct status dnat` towards a
//!   Docker network), judged the same way on the published port (`ct original proto-dst`).
//!
//! The place: a card chosen as local, VPN or internet first, then the VPN cards by name, then
//! the sets `local4` / `local6` (private addresses and the networks of the home cards, see
//! [`Local`]): local network; everything else is internet.

use rynas_api_types::firewall::*;
use serde::{Deserialize, Serialize};

use super::TABLE;

pub(crate) const PRIVATE4: [&str; 4] = ["10.0.0.0/8", "172.16.0.0/12", "192.168.0.0/16", "169.254.0.0/16"];
pub(crate) const PRIVATE6: [&str; 2] = ["fc00::/7", "fe80::/10"];
const VPN_PREFIXES: [&str; 5] = ["tailscale", "wg", "tun", "zt", "tap"];
/// Towards these a published port is judged at once, before a new network of Docker is in the
/// set `bridges`. A name is enough to judge a connection, never to let it through.
const DOCKER_CARDS: [&str; 2] = ["docker0", "br-*"];

/// Networks of the NAS's own home cards that are not private (an IPv6 prefix from the
/// provider, a public IPv4 subnet): their addresses are local network too. They change with
/// the provider's prefix: rynasd puts them again in the sets `local4` / `local6` when the
/// addresses change ([`set_update`]), with the bridges of the container networks.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Local {
    pub v4: Vec<String>,
    pub v6: Vec<String>,
    /// [`super::container_bridges`].
    pub bridges: Vec<String>,
}

/// The networks of [`Local`] from the cards: those in `Auto` (not VPN by name) or chosen as local network.
/// An IPv6 address alone (`/128`, DHCPv6) stands for its `/64`.
pub fn local_nets(s: &FwSettings, cards: &[FwIfaceInfo]) -> Local {
    let mut l = Local::default();
    for c in cards {
        let zone = s.interfaces.iter().find(|i| i.name == c.name).map(|i| i.zone).unwrap_or_default();
        let home = match zone {
            FwIfaceZone::Lan => true,
            FwIfaceZone::Auto => !c.auto_vpn,
            _ => false,
        };
        if !home {
            continue;
        }
        for a in &c.addresses {
            let Some((ip, len)) = a.split_once('/') else { continue };
            let (Ok(ip), Ok(len)) = (ip.parse::<std::net::IpAddr>(), len.parse::<u8>()) else { continue };
            if is_private(&ip) || ip.is_loopback() || ip.is_multicast() {
                continue;
            }
            let (len, list) = match ip {
                std::net::IpAddr::V4(_) if !(8..32).contains(&len) => continue,
                std::net::IpAddr::V4(_) => (len, &mut l.v4),
                std::net::IpAddr::V6(_) if len >= 128 => (64, &mut l.v6),
                std::net::IpAddr::V6(_) if len < 16 => continue,
                std::net::IpAddr::V6(_) => (len, &mut l.v6),
            };
            if let Some(n) = super::normal_net(&format!("{ip}/{len}"))
                && !list.contains(&n)
            {
                list.push(n);
            }
        }
    }
    // the home's other networks, chosen by hand
    for n in &s.local_networks {
        let Some(n) = super::normal_net(n) else { continue };
        let list = if n.contains(':') { &mut l.v6 } else { &mut l.v4 };
        if !list.contains(&n) {
            list.push(n);
        }
    }
    l.v4.sort();
    l.v6.sort();
    l
}

fn set_elements(base: &[&str], extra: &[String]) -> String {
    base.iter().map(|s| s.to_string()).chain(extra.iter().cloned()).collect::<Vec<_>>().join(", ")
}

fn bridge_elements(local: &Local) -> String {
    local.bridges.iter().map(|b| format!("\"{b}\"")).collect::<Vec<_>>().join(", ")
}

/// Puts `local` in the sets of the loaded table, in one transaction.
pub fn set_update(local: &Local) -> String {
    let mut t = format!(
        "flush set inet {TABLE} local4\nadd element inet {TABLE} local4 {{ {} }}\nflush set inet {TABLE} local6\nadd element inet {TABLE} local6 {{ {} }}\nflush set inet {TABLE} bridges\n",
        set_elements(&PRIVATE4, &local.v4),
        set_elements(&PRIVATE6, &local.v6)
    );
    if !local.bridges.is_empty() {
        t.push_str(&format!("add element inet {TABLE} bridges {{ {} }}\n", bridge_elements(local)));
    }
    t
}

/// Removes the table (nothing when it is not loaded).
pub fn removal() -> String {
    format!("table inet {TABLE}\ndelete table inet {TABLE}\n")
}

fn zone_name(z: FwZone) -> &'static str {
    match z {
        FwZone::Lan => "lan",
        FwZone::Vpn => "vpn",
        FwZone::Internet => "internet",
    }
}

/// Sorted ports with overlapping or touching ranges joined (nft refuses overlapping
/// intervals in one set).
fn merged(ports: &[FwPorts], proto: FwProto) -> Vec<(u16, u16)> {
    let mut v: Vec<(u16, u16)> = ports.iter().filter(|p| p.proto == proto).map(|p| (p.from, p.to)).collect();
    v.sort_unstable();
    let mut out: Vec<(u16, u16)> = Vec::new();
    for (a, b) in v {
        match out.last_mut() {
            Some(last) if u32::from(a) <= u32::from(last.1) + 1 => last.1 = last.1.max(b),
            _ => out.push((a, b)),
        }
    }
    out
}

fn port_set(r: &[(u16, u16)]) -> String {
    let items: Vec<String> = r.iter().map(|&(a, b)| if a == b { a.to_string() } else { format!("{a}-{b}") }).collect();
    format!("{{ {} }}", items.join(", "))
}

/// `tcp dport { … }` / `udp dport { … }` matches of a row's ports (input), or the same on the
/// published port (containers).
fn port_matches(ports: &[FwPorts], published: bool) -> Vec<String> {
    let mut out = Vec::new();
    for (proto, word) in [(FwProto::Tcp, "tcp"), (FwProto::Udp, "udp")] {
        let m = merged(ports, proto);
        if m.is_empty() {
            continue;
        }
        out.push(if published {
            format!("meta l4proto {word} ct original proto-dst {}", port_set(&m))
        } else {
            format!("{word} dport {}", port_set(&m))
        });
    }
    out
}

fn split_addresses(a: &[String]) -> (Vec<&str>, Vec<&str>) {
    a.iter().map(String::as_str).partition(|x| !x.contains(':'))
}

fn addr_set(a: &[&str]) -> String {
    format!("{{ {} }}", a.join(", "))
}

/// The lines that send a connection to the chain of its place (`<prefix>_<zone>`).
fn dispatch(s: &FwSettings, prefix: &str, out: &mut Vec<String>) {
    for i in &s.interfaces {
        let z = match i.zone {
            FwIfaceZone::Lan => FwZone::Lan,
            FwIfaceZone::Vpn => FwZone::Vpn,
            FwIfaceZone::Internet => FwZone::Internet,
            FwIfaceZone::Auto => continue,
        };
        out.push(format!("iifname \"{}\" goto {prefix}_{}", i.name, zone_name(z)));
    }
    for p in VPN_PREFIXES {
        out.push(format!("iifname \"{p}*\" goto {prefix}_vpn"));
    }
    // a device without an address yet (a DHCP request to a server on the NAS): never routed,
    // so it is on this link
    out.push(format!("ip saddr 0.0.0.0 goto {prefix}_lan"));
    out.push(format!("ip saddr @local4 goto {prefix}_lan"));
    out.push(format!("ip6 saddr @local6 goto {prefix}_lan"));
    out.push(format!("goto {prefix}_internet"));
}

fn chain(name: &str, head: Option<&str>, lines: &[String], out: &mut String) {
    out.push_str(&format!("\tchain {name} {{\n"));
    if let Some(h) = head {
        out.push_str(&format!("\t\t{h}\n"));
    }
    for l in lines {
        out.push_str(&format!("\t\t{l}\n"));
    }
    out.push_str("\t}\n");
}

/// The table of `s` (on), with the home networks and the container bridges of `local`.
pub fn render(s: &FwSettings, local: &Local) -> String {
    let other = s.rules.iter().find(|r| r.kind == FwRuleKind::Other);
    let other_allows = |z: FwZone| other.is_some_and(|o| o.allow.zones.contains(&z));
    let other_addrs = other.map(|o| o.allow.addresses.clone()).unwrap_or_default();
    // the containers' rows too: a connection that Docker's proxy answers (IPv6 to a container
    // without an IPv6 address of its own) comes in as input, not forward. In the order of
    // `rule_for`, which the lockout guard follows.
    let host_rows: Vec<&FwRule> =
        s.rules.iter().filter(|r| matches!(r.kind, FwRuleKind::Service | FwRuleKind::Container | FwRuleKind::Custom)).collect();
    let ctr_rows: Vec<&FwRule> = s.rules.iter().filter(|r| r.kind == FwRuleKind::Container).collect();
    let ping = s.rules.iter().find(|r| r.kind == FwRuleKind::Ping);

    let mut t = String::new();
    t.push_str("# rynas firewall: written by rynasd, replaced as a whole at each change (docs/phase2/firewall.md)\n");
    t.push_str(&removal());
    t.push_str(&format!("table inet {TABLE} {{\n"));
    t.push_str(&format!(
        "\tset local4 {{\n\t\ttype ipv4_addr\n\t\tflags interval\n\t\tauto-merge\n\t\telements = {{ {} }}\n\t}}\n",
        set_elements(&PRIVATE4, &local.v4)
    ));
    t.push_str(&format!(
        "\tset local6 {{\n\t\ttype ipv6_addr\n\t\tflags interval\n\t\tauto-merge\n\t\telements = {{ {} }}\n\t}}\n",
        set_elements(&PRIVATE6, &local.v6)
    ));
    // (nft refuses an empty list of elements)
    let bridges = if local.bridges.is_empty() { String::new() } else { format!("\t\telements = {{ {} }}\n", bridge_elements(local)) };
    t.push_str(&format!("\tset bridges {{\n\t\ttype ifname\n{bridges}\t}}\n"));

    // ---- input
    let mut input = vec![
        "iif \"lo\" accept".to_string(),
        "ct state established,related accept".into(),
        "ct state invalid drop".into(),
        "icmp type != echo-request accept".into(),
        "icmpv6 type != echo-request accept".into(),
        // a switch's membership queries: without an answer it stops sending the NAS the
        // multicast it listens to (WS-Discovery, DLNA)
        "ip protocol igmp accept".into(),
        "udp dport { 68, 546 } accept".into(),
        "iifname @bridges accept".into(),
    ];
    for r in &host_rows {
        let (v4, v6) = split_addresses(&r.allow.addresses);
        for (fam, a) in [("ip", &v4), ("ip6", &v6)] {
            if a.is_empty() {
                continue;
            }
            for m in port_matches(&r.ports, false) {
                input.push(format!("{fam} saddr {} {m} accept", addr_set(a)));
            }
        }
    }
    if let Some(p) = ping {
        let (v4, v6) = split_addresses(&p.allow.addresses);
        if !v4.is_empty() {
            input.push(format!("ip saddr {} icmp type echo-request accept", addr_set(&v4)));
        }
        if !v6.is_empty() {
            input.push(format!("ip6 saddr {} icmpv6 type echo-request accept", addr_set(&v6)));
        }
    }
    let (o4, o6) = split_addresses(&other_addrs);
    if !o4.is_empty() {
        input.push(format!("ip saddr {} jump other_by_address", addr_set(&o4)));
    }
    if !o6.is_empty() {
        input.push(format!("ip6 saddr {} jump other_by_address", addr_set(&o6)));
    }
    dispatch(s, "in", &mut input);
    chain("input", Some("type filter hook input priority filter - 5; policy accept;"), &input, &mut t);

    // "everything else" by address: whatever a row names stays with that row
    let mut oba: Vec<String> = host_rows.iter().flat_map(|r| port_matches(&r.ports, false)).map(|m| format!("{m} return")).collect();
    if ping.is_some() {
        oba.push("icmp type echo-request return".into());
        oba.push("icmpv6 type echo-request return".into());
    }
    oba.push("accept".into());
    chain("other_by_address", None, &oba, &mut t);

    for z in FwZone::ALL {
        let mut lines = Vec::new();
        for r in &host_rows {
            let ok = r.allow.zones.contains(&z);
            if !ok && !other_allows(z) {
                continue; // the closing drop does it
            }
            for m in port_matches(&r.ports, false) {
                lines.push(format!("{m} {}", if ok { "accept" } else { "drop" }));
            }
        }
        if let Some(p) = ping {
            let ok = p.allow.zones.contains(&z);
            if ok || other_allows(z) {
                let v = if ok { "accept" } else { "drop" };
                lines.push(format!("icmp type echo-request {v}"));
                lines.push(format!("icmpv6 type echo-request {v}"));
            }
        }
        lines.push(if other_allows(z) { "accept".into() } else { "counter drop".into() });
        chain(&format!("in_{}", zone_name(z)), None, &lines, &mut t);
    }

    // ---- containers (published ports)
    let mut fwd = Vec::new();
    for c in DOCKER_CARDS {
        fwd.push(format!("ct status dnat oifname \"{c}\" jump containers"));
    }
    // (networks whose bridge was given another name)
    fwd.push("ct status dnat oifname @bridges jump containers".into());
    chain("forward", Some("type filter hook forward priority filter - 5; policy accept;"), &fwd, &mut t);

    let mut ctr = vec!["ct state established,related return".to_string(), "iifname @bridges return".into()];
    for r in &ctr_rows {
        let (v4, v6) = split_addresses(&r.allow.addresses);
        for (fam, a) in [("ip", &v4), ("ip6", &v6)] {
            if a.is_empty() {
                continue;
            }
            for m in port_matches(&r.ports, true) {
                ctr.push(format!("{fam} saddr {} {m} accept", addr_set(a)));
            }
        }
    }
    if !o4.is_empty() {
        ctr.push(format!("ip saddr {} jump other_ctr_by_address", addr_set(&o4)));
    }
    if !o6.is_empty() {
        ctr.push(format!("ip6 saddr {} jump other_ctr_by_address", addr_set(&o6)));
    }
    dispatch(s, "ctr", &mut ctr);
    chain("containers", None, &ctr, &mut t);

    let mut ocba: Vec<String> = ctr_rows.iter().flat_map(|r| port_matches(&r.ports, true)).map(|m| format!("{m} return")).collect();
    ocba.push("accept".into());
    chain("other_ctr_by_address", None, &ocba, &mut t);

    for z in FwZone::ALL {
        let mut lines = Vec::new();
        for r in &ctr_rows {
            let ok = r.allow.zones.contains(&z);
            if !ok && !other_allows(z) {
                continue;
            }
            for m in port_matches(&r.ports, true) {
                lines.push(format!("{m} {}", if ok { "accept" } else { "drop" }));
            }
        }
        lines.push(if other_allows(z) { "accept".into() } else { "counter drop".into() });
        chain(&format!("ctr_{}", zone_name(z)), None, &lines, &mut t);
    }
    t.push_str("}\n");
    t
}
