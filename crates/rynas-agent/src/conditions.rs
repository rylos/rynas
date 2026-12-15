//! The plan's conditions for a scheduled backup (`PcPlan::home_networks`,
//! `PcPlan::skip_on_battery`): checked by the service right before a due backup would start,
//! never for "Back up now". A start held back is reported to the NAS as a skipped start
//! (`SkipReason::NotHome`, `SkipReason::OnBattery`: not a failure) and looked at again every
//! [`RECHECK_MS`].
//!
//! The network is told by the MAC address of the default gateway (IPv4 from
//! `/proc/net/route` and `/proc/net/arp`, IPv6 from `/proc/net/ipv6_route` and
//! `ip -6 neigh`): the router of the home network has one, the same on every visit, which no
//! address plan of another network repeats. When no gateway MAC can be read (a tunnel as the
//! default route, a gateway not resolved yet), the NAS counts as home when it just answered
//! the agent from an address that is a neighbour of the PC (a MAC on the same link) and the
//! route to it goes straight out of that card (`ip route get`: never through a router or a
//! tunnel). Power from `/sys/class/power_supply`.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, ToSocketAddrs};
use std::path::Path;

use rynas_api_types::pcagent::PcPlan;
use rynas_api_types::scheduler::SkipReason;

use crate::power::Exec;

/// A start held back is looked at again after this.
pub const RECHECK_MS: u64 = 60_000;

/// The PC's routes and neighbours, as far as they matter here.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Net {
    /// Default gateways: address and card.
    pub gateways: Vec<(IpAddr, String)>,
    /// Neighbours with a MAC (lower case): address, card, MAC.
    pub neighbours: Vec<(IpAddr, String, String)>,
}

/// `RTF_UP | RTF_GATEWAY`.
const UP_GATEWAY: u32 = 0x3;

/// IPv4 default gateways from `/proc/net/route` (`Iface Destination Gateway Flags … Mask`,
/// addresses as the kernel's 32-bit words in hex).
pub fn ipv4_gateways(route: &str) -> Vec<(IpAddr, String)> {
    let word = |h: &str| u32::from_str_radix(h, 16).ok();
    route
        .lines()
        .skip(1)
        .filter_map(|l| {
            let f: Vec<&str> = l.split_whitespace().collect();
            let (dev, dest, gw, flags, mask) = (f.first()?, word(f.get(1)?)?, word(f.get(2)?)?, word(f.get(3)?)?, word(f.get(7)?)?);
            (dest == 0 && mask == 0 && gw != 0 && flags & UP_GATEWAY == UP_GATEWAY)
                .then(|| (IpAddr::V4(Ipv4Addr::from(gw.to_ne_bytes())), dev.to_string()))
        })
        .collect()
}

fn hex16(h: &str) -> Option<Ipv6Addr> {
    if h.len() != 32 {
        return None;
    }
    let mut b = [0u8; 16];
    for (i, x) in b.iter_mut().enumerate() {
        *x = u8::from_str_radix(h.get(i * 2..i * 2 + 2)?, 16).ok()?;
    }
    Some(Ipv6Addr::from(b))
}

/// IPv6 default gateways from `/proc/net/ipv6_route` (`dest plen src plen next_hop metric
/// refcnt use flags dev`).
pub fn ipv6_gateways(route: &str) -> Vec<(IpAddr, String)> {
    route
        .lines()
        .filter_map(|l| {
            let f: Vec<&str> = l.split_whitespace().collect();
            let (dest, plen, hop, flags, dev) = (hex16(f.first()?)?, f.get(1)?, hex16(f.get(4)?)?, u32::from_str_radix(f.get(8)?, 16).ok()?, f.get(9)?);
            (dest.is_unspecified() && *plen == "00" && !hop.is_unspecified() && flags & UP_GATEWAY == UP_GATEWAY && *dev != "lo")
                .then(|| (IpAddr::V6(hop), dev.to_string()))
        })
        .collect()
}

/// IPv4 neighbours with a MAC from `/proc/net/arp` (`IP HW-type Flags HW-address Mask
/// Device`; complete entries, flag 0x2).
pub fn arp(text: &str) -> Vec<(IpAddr, String, String)> {
    text.lines()
        .skip(1)
        .filter_map(|l| {
            let f: Vec<&str> = l.split_whitespace().collect();
            let ip: Ipv4Addr = f.first()?.parse().ok()?;
            let flags = u32::from_str_radix(f.get(2)?.trim_start_matches("0x"), 16).ok()?;
            let mac = rynas_api_types::wol::normalize_mac(f.get(3)?)?;
            let dev = f.get(5)?.to_string();
            (flags & 0x2 != 0).then_some((IpAddr::V4(ip), dev, mac))
        })
        .collect()
}

/// Neighbours with a MAC from `ip neigh show` (`fe80::1 dev wlan0 lladdr aa:… router STALE`;
/// entries without `lladdr` are not resolved).
pub fn ip_neigh(text: &str) -> Vec<(IpAddr, String, String)> {
    text.lines()
        .filter_map(|l| {
            let f: Vec<&str> = l.split_whitespace().collect();
            let ip: IpAddr = f.first()?.parse().ok()?;
            let after = |k: &str| f.iter().position(|w| *w == k).and_then(|i| f.get(i + 1));
            let mac = rynas_api_types::wol::normalize_mac(after("lladdr")?)?;
            Some((ip, after("dev")?.to_string(), mac))
        })
        .collect()
}

/// The PC's default gateways and neighbours under `<proc>` (`/proc`); IPv6 neighbours from
/// `ip -6 neigh` only when there is an IPv6 gateway or `v6_wanted`.
pub fn read_net(proc: &Path, exec: &dyn Exec, v6_wanted: bool) -> Net {
    let read = |p: &str| std::fs::read_to_string(proc.join(p)).unwrap_or_default();
    let mut gateways = ipv4_gateways(&read("net/route"));
    let v6 = ipv6_gateways(&read("net/ipv6_route"));
    let mut neighbours = arp(&read("net/arp"));
    if (!v6.is_empty() || v6_wanted)
        && let Some((true, out)) = exec.read("ip", &["-6", "neigh", "show"])
    {
        neighbours.extend(ip_neigh(&out).into_iter().filter(|(ip, _, _)| ip.is_ipv6()));
    }
    gateways.extend(v6);
    Net { gateways, neighbours }
}

/// The MAC addresses of the default gateways (sorted, once each); empty when none is known.
pub fn gateway_macs(net: &Net) -> Vec<String> {
    let mut out: Vec<String> = net
        .gateways
        .iter()
        .filter_map(|(ip, dev)| net.neighbours.iter().find(|(n, d, _)| n == ip && d == dev).map(|(_, _, m)| m.clone()))
        .collect();
    out.sort();
    out.dedup();
    out
}

/// The PC is on one of `home` (gateway MACs): a default gateway's MAC is one of them; when no
/// gateway MAC can be read, the NAS answered (`nas_answered`) from one of `nas_ips`, that
/// address is a neighbour of the PC and the route to it goes straight out of the neighbour's
/// card (`direct`: [`route_dev`]).
pub fn at_home(net: &Net, home: &[String], nas_ips: &[IpAddr], nas_answered: bool, direct: &dyn Fn(&IpAddr) -> Option<String>) -> bool {
    let macs = gateway_macs(net);
    if !macs.is_empty() {
        return macs.iter().any(|m| home.contains(m));
    }
    // a neighbour entry alone is not enough (a stale one, or an address the network the PC
    // is on repeats): the route to the NAS must go straight out of that card, not through a
    // router or a tunnel
    nas_answered && nas_ips.iter().any(|ip| net.neighbours.iter().any(|(n, d, _)| n == ip && direct(ip).as_deref() == Some(d.as_str())))
}

/// The card the route to `ip` goes straight out of (`ip route get`: no `via`), `None` when
/// it goes through a router or cannot be read.
pub fn direct_dev(route_get: &str) -> Option<String> {
    let f: Vec<&str> = route_get.split_whitespace().collect();
    if f.contains(&"via") {
        return None;
    }
    f.iter().position(|w| *w == "dev").and_then(|i| f.get(i + 1)).map(|d| d.to_string())
}

/// [`direct_dev`] for `ip` on this PC.
pub fn route_dev(exec: &dyn Exec, ip: &IpAddr) -> Option<String> {
    let ip = ip.to_string();
    match exec.read("ip", &["route", "get", &ip]) {
        Some((true, out)) => direct_dev(&out),
        _ => None,
    }
}

/// The PC's power: on battery (no adapter online, a battery of the system discharging) and the
/// charge of its batteries (their mean, %).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Power {
    pub on_battery: bool,
    pub charge_pct: Option<u8>,
}

/// [`Power`] from `<sys>/class/power_supply`: adapters (`Mains`, `USB…`) with `online`,
/// batteries with `status` and `capacity`; a supply with `scope` `Device` (a mouse, a
/// headset) is not the PC's.
pub fn read_power(sys: &Path) -> Power {
    let base = sys.join("class/power_supply");
    let Ok(dir) = std::fs::read_dir(&base) else { return Power::default() };
    let get = |p: &Path, f: &str| std::fs::read_to_string(p.join(f)).ok().map(|s| s.trim().to_string());
    let (mut adapter_on, mut discharging, mut charges) = (false, false, Vec::new());
    for e in dir.flatten() {
        let p = e.path();
        if get(&p, "scope").is_some_and(|s| s.eq_ignore_ascii_case("device")) {
            continue;
        }
        match get(&p, "type").as_deref() {
            Some("Battery") => {
                if get(&p, "present").as_deref() == Some("0") {
                    continue;
                }
                discharging |= get(&p, "status").as_deref() == Some("Discharging");
                if let Some(c) = get(&p, "capacity").and_then(|c| c.parse::<u32>().ok()) {
                    charges.push(c.min(100));
                }
            }
            Some(t) if t == "Mains" || t.starts_with("USB") => adapter_on |= get(&p, "online").as_deref() == Some("1"),
            _ => {}
        }
    }
    let charge_pct = (!charges.is_empty()).then(|| (charges.iter().sum::<u32>() / charges.len() as u32) as u8);
    Power { on_battery: discharging && !adapter_on, charge_pct }
}

/// Why `plan` holds a due backup back now (`None`: it may start). `home` and `power` are read
/// only when the plan asks for them.
pub fn held(plan: &PcPlan, home: impl FnOnce() -> bool, power: impl FnOnce() -> Power) -> Option<SkipReason> {
    if !plan.home_networks.is_empty() && !home() {
        return Some(SkipReason::NotHome);
    }
    if plan.skip_on_battery {
        let p = power();
        let enough = plan.battery_min_pct > 0 && p.charge_pct.is_some_and(|c| c >= plan.battery_min_pct);
        if p.on_battery && !enough {
            return Some(SkipReason::OnBattery);
        }
    }
    None
}

/// The NAS's addresses behind `url` (an address, or a name resolved now).
pub fn nas_ips(url: &str) -> Vec<IpAddr> {
    let Ok(ep) = crate::http::Endpoint::parse(url) else { return Vec::new() };
    if let Ok(ip) = ep.host.parse::<IpAddr>() {
        return vec![ip];
    }
    (ep.host.as_str(), ep.port).to_socket_addrs().map(|a| a.map(|s| s.ip()).collect()).unwrap_or_default()
}

/// [`held`] on this PC (`/proc`, `/sys`), the NAS last answering at `url` when `nas_answered`.
pub fn held_now(plan: &PcPlan, exec: &dyn Exec, url: &str, nas_answered: bool) -> Option<SkipReason> {
    held(plan, || home_now(Path::new("/proc"), exec, &plan.home_networks, nas_answered, || nas_ips(url)), || read_power(Path::new("/sys")))
}

/// [`at_home`] from `<proc>`: the NAS's addresses (`ips`, a name lookup) and its IPv6
/// neighbours are read only when no gateway MAC is known.
pub fn home_now(proc: &Path, exec: &dyn Exec, home: &[String], nas_answered: bool, ips: impl FnOnce() -> Vec<IpAddr>) -> bool {
    let net = read_net(proc, exec, false);
    let direct = |ip: &IpAddr| route_dev(exec, ip);
    if !gateway_macs(&net).is_empty() || !nas_answered {
        return at_home(&net, home, &[], false, &direct);
    }
    let ips = ips();
    let net = if ips.iter().any(IpAddr::is_ipv6) { read_net(proc, exec, true) } else { net };
    at_home(&net, home, &ips, nas_answered, &direct)
}

/// What a held-back start is called in the log.
pub fn why(r: SkipReason) -> &'static str {
    match r {
        SkipReason::NotHome => "this PC is not on its home network",
        SkipReason::OnBattery => "this PC runs on battery",
        _ => "a condition of the plan",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::power::tests::Fake;

    const ROUTE: &str = "Iface\tDestination\tGateway \tFlags\tRefCnt\tUse\tMetric\tMask\t\tMTU\tWindow\tIRTT\n\
        wlp2s0\t00000000\t011E140A\t0003\t0\t0\t600\t00000000\t0\t0\t0\n\
        wlp2s0\t001E140A\t00000000\t0001\t0\t0\t600\t00FFFFFF\t0\t0\t0\n\
        wg0\t00000000\t00000000\t0001\t0\t0\t50\t00000000\t0\t0\t0\n";

    const ARP: &str = "IP address       HW type     Flags       HW address            Mask     Device\n\
        10.20.30.1      0x1         0x2         A8:BB:CC:00:00:01     *        wlp2s0\n\
        10.20.30.10     0x1         0x2         a8:bb:cc:00:00:10     *        wlp2s0\n\
        10.20.30.99     0x1         0x0         00:00:00:00:00:00     *        wlp2s0\n";

    // fe80::1 via wlp2s0, and a host route that is no default
    const ROUTE6: &str = "00000000000000000000000000000000 00 00000000000000000000000000000000 00 fe800000000000000000000000000001 00000400 00000001 00000000 00000003 wlp2s0\n\
        20010db8000000000000000000000000 40 00000000000000000000000000000000 00 00000000000000000000000000000000 00000100 00000001 00000000 00000001 wlp2s0\n\
        00000000000000000000000000000000 00 00000000000000000000000000000000 00 00000000000000000000000000000000 ffffffff 00000001 00000000 00200200 lo\n";

    fn proc_tree(route: &str, arp_text: &str, route6: &str) -> tempfile::TempDir {
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(d.path().join("net")).unwrap();
        std::fs::write(d.path().join("net/route"), route).unwrap();
        std::fs::write(d.path().join("net/arp"), arp_text).unwrap();
        std::fs::write(d.path().join("net/ipv6_route"), route6).unwrap();
        d
    }

    fn neigh6() -> Fake {
        let mut f = Fake::default();
        f.outputs.insert(
            "ip -6 neigh show".into(),
            (true, "fe80::1 dev wlp2s0 lladdr a8:bb:cc:00:00:01 router STALE\nfe80::9 dev wlp2s0 FAILED\n2001:db8::10 dev wlp2s0 lladdr a8:bb:cc:00:00:10 REACHABLE\n".into()),
        );
        f
    }

    #[test]
    fn routes_and_neighbours() {
        assert_eq!(ipv4_gateways(ROUTE), vec![("10.20.30.1".parse().unwrap(), "wlp2s0".to_string())]);
        assert_eq!(ipv6_gateways(ROUTE6), vec![("fe80::1".parse().unwrap(), "wlp2s0".to_string())]);
        let a = arp(ARP);
        assert_eq!(a.len(), 2);
        assert_eq!(a[0].2, "a8:bb:cc:00:00:01");
        let n = ip_neigh("fe80::1 dev wlp2s0 lladdr A8:BB:CC:00:00:01 router STALE\nfe80::9 dev wlp2s0 FAILED\n");
        assert_eq!(n, vec![("fe80::1".parse().unwrap(), "wlp2s0".to_string(), "a8:bb:cc:00:00:01".to_string())]);
    }

    /// No route read (only the gateway MAC decides).
    fn no_route(_: &IpAddr) -> Option<String> {
        None
    }

    #[test]
    fn home_by_the_gateway_mac() {
        let p = proc_tree(ROUTE, ARP, ROUTE6);
        let net = read_net(p.path(), &neigh6(), false);
        // the same router over IPv4 and IPv6: once
        assert_eq!(gateway_macs(&net), vec!["a8:bb:cc:00:00:01".to_string()]);
        let home = vec!["a8:bb:cc:00:00:01".to_string()];
        assert!(at_home(&net, &home, &[], false, &no_route));
        // another router: away, even when the NAS answers as a direct neighbour (the list rules)
        let lan = |_: &IpAddr| Some("wlp2s0".to_string());
        assert!(!at_home(&net, &["a8:bb:cc:00:00:02".to_string()], &["10.20.30.10".parse().unwrap()], true, &lan));
        // IPv6 only: the gateway's MAC from `ip -6 neigh`
        let p6 = proc_tree("Iface\tDestination\tGateway\n", "IP address HW type Flags HW address Mask Device\n", ROUTE6);
        let net6 = read_net(p6.path(), &neigh6(), false);
        assert!(at_home(&net6, &home, &[], false, &no_route));
        // without `ip`: no IPv6 neighbour known
        let none = read_net(p6.path(), &Fake::default(), false);
        assert!(gateway_macs(&none).is_empty());
        // the gateway MAC known: the NAS's address is never looked up
        let f = neigh6();
        assert!(home_now(p.path(), &f, &home, true, || panic!("looked up")));
    }

    #[test]
    fn no_gateway_mac_falls_back_to_the_nas_next_door() {
        // a tunnel as the only default route (no gateway address), the NAS on the LAN
        let route = "Iface\tDestination\tGateway \tFlags\tRefCnt\tUse\tMetric\tMask\t\tMTU\tWindow\tIRTT\n\
            wg0\t00000000\t00000000\t0001\t0\t0\t50\t00000000\t0\t0\t0\n";
        let p = proc_tree(route, ARP, "");
        let net = read_net(p.path(), &Fake::default(), false);
        let home = vec!["a8:bb:cc:00:00:01".to_string()];
        let nas: Vec<IpAddr> = vec!["10.20.30.10".parse().unwrap()];
        let lan = |_: &IpAddr| Some("wlp2s0".to_string());
        assert!(at_home(&net, &home, &nas, true, &lan));
        // the NAS did not answer, or answers through the tunnel (no neighbour): away
        assert!(!at_home(&net, &home, &nas, false, &lan));
        assert!(!at_home(&net, &home, &["10.8.0.1".parse().unwrap()], true, &lan));
        // a neighbour entry with that address, but the route to the NAS goes through the
        // tunnel (a stale entry, or the same address on the network the PC is on): away
        assert!(!at_home(&net, &home, &nas, true, &|_| Some("wg0".to_string())));
        assert!(!at_home(&net, &home, &nas, true, &no_route));
        // `ip route get`: straight out of a card, or through a router
        assert_eq!(direct_dev("10.20.30.10 dev wlp2s0 src 10.20.30.50 uid 1000 \n    cache \n").as_deref(), Some("wlp2s0"));
        assert_eq!(direct_dev("10.20.30.10 via 10.8.0.1 dev wg0 src 10.8.0.2 uid 1000\n"), None);
        assert_eq!(direct_dev("10.20.30.10 dev wg0 table 51820 src 10.8.0.2 uid 1000\n").as_deref(), Some("wg0"));
        // the same through `home_now`, with `ip route get` from the PC
        let mut f = Fake::default();
        f.outputs.insert("ip route get 10.20.30.10".into(), (true, "10.20.30.10 dev wlp2s0 src 10.20.30.50 uid 1000\n".into()));
        assert!(home_now(p.path(), &f, &home, true, || nas.clone()));
        assert!(!home_now(p.path(), &f, &home, false, || panic!("looked up without an answer")));
        f.outputs.insert("ip route get 10.20.30.10".into(), (true, "10.20.30.10 dev wg0 table 51820 src 10.8.0.2\n".into()));
        assert!(!home_now(p.path(), &f, &home, true, || nas.clone()));
        // over IPv6: its neighbour entry from `ip -6 neigh`, asked for because the NAS has one
        let mut f6 = neigh6();
        f6.outputs.insert("ip route get 2001:db8::10".into(), (true, "2001:db8::10 from :: dev wlp2s0 proto kernel src 2001:db8::50 metric 600 pref medium\n".into()));
        assert!(home_now(p.path(), &f6, &home, true, || vec!["2001:db8::10".parse().unwrap()]));
    }

    fn supply(sys: &Path, name: &str, files: &[(&str, &str)]) {
        let p = sys.join("class/power_supply").join(name);
        std::fs::create_dir_all(&p).unwrap();
        for (f, v) in files {
            std::fs::write(p.join(f), format!("{v}\n")).unwrap();
        }
    }

    #[test]
    fn battery_and_mains() {
        let d = tempfile::tempdir().unwrap();
        let s = d.path();
        // a desktop: nothing
        assert_eq!(read_power(s), Power::default());
        supply(s, "AC", &[("type", "Mains"), ("online", "0")]);
        supply(s, "BAT0", &[("type", "Battery"), ("status", "Discharging"), ("capacity", "80")]);
        supply(s, "BAT1", &[("type", "Battery"), ("status", "Discharging"), ("capacity", "40")]);
        // a wireless mouse's battery is not the PC's
        supply(s, "hidpp_battery_0", &[("type", "Battery"), ("scope", "Device"), ("status", "Discharging"), ("capacity", "5")]);
        assert_eq!(read_power(s), Power { on_battery: true, charge_pct: Some(60) });
        // plugged in (a USB-C charger)
        supply(s, "ucsi-source-psy-USBC000:001", &[("type", "USB"), ("online", "1")]);
        assert!(!read_power(s).on_battery);
    }

    #[test]
    fn what_holds_a_start_back() {
        let mut plan = PcPlan::default();
        let on_bat = |pct| move || Power { on_battery: true, charge_pct: Some(pct) };
        // no conditions: nothing is read
        assert_eq!(held(&plan, || panic!("network read"), || panic!("power read")), None);
        plan.home_networks = vec!["a8:bb:cc:00:00:01".into()];
        assert_eq!(held(&plan, || false, || panic!("power read")), Some(SkipReason::NotHome));
        assert_eq!(held(&plan, || true, || panic!("power read")), None);
        plan.skip_on_battery = true;
        assert_eq!(held(&plan, || true, on_bat(90)), Some(SkipReason::OnBattery));
        assert_eq!(held(&plan, || true, Power::default), None);
        // "unless the charge is at least 50 %"
        plan.battery_min_pct = 50;
        assert_eq!(held(&plan, || true, on_bat(90)), None);
        assert_eq!(held(&plan, || true, on_bat(49)), Some(SkipReason::OnBattery));
        assert_eq!(held(&plan, || true, || Power { on_battery: true, charge_pct: None }), Some(SkipReason::OnBattery));
        // away comes first
        assert_eq!(held(&plan, || false, on_bat(10)), Some(SkipReason::NotHome));
    }
}
