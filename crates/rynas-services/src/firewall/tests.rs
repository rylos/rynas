use std::sync::Arc;

use rynas_api_types::firewall::*;

use super::fake::{FakeRunner, SS};
use super::*;

const NFS_PORTS: [FwPorts; 4] = [
    FwPorts { proto: FwProto::Tcp, from: 2049, to: 2049 },
    FwPorts { proto: FwProto::Tcp, from: 32768, to: 32768 },
    FwPorts { proto: FwProto::Udp, from: 111, to: 111 },
    FwPorts { proto: FwProto::Tcp, from: 111, to: 111 },
];

fn ids(s: &[FwService]) -> Vec<&str> {
    s.iter().map(|x| x.id.as_str()).collect()
}

#[test]
fn what_listens_is_grouped_by_service() {
    let s = inventory(SS, (32768, 60999), &NFS_PORTS);
    assert_eq!(
        ids(&s),
        ["mdns", "nfs", "port:udp/1900", "proc:jellyfin", "rynas", "smb", "ssh", "tailscale", "web_access", "wsd"]
    );
    let get = |id: &str| s.iter().find(|x| x.id == id).unwrap();
    // Avahi's random reply port is not a service
    assert_eq!(get("mdns").ports, [FwPorts::one(FwProto::Udp, 5353)]);
    // the lockd port without a program goes with NFS, rpcbind's socket activation too
    assert!(get("nfs").ports.contains(&FwPorts::one(FwProto::Tcp, 32768)));
    assert_eq!(get("nfs").programs, ["rpcbind"]);
    // loopback only (rynas-web's 8080, upsd) is not reachable: left out
    assert_eq!(get("rynas").ports, [FwPorts::one(FwProto::Tcp, 8443)]);
    assert!(!ids(&s).contains(&"ups"));
    assert_eq!(get("web_access").ports.len(), 3);
}

#[test]
fn a_socket_held_by_systemd_on_the_rsync_port_is_rsync() {
    let ss = "tcp   LISTEN 0      4096         0.0.0.0:873        0.0.0.0:*    users:((\"systemd\",pid=1,fd=60))\n\
              tcp   LISTEN 0      4096            [::]:8873          [::]:*    users:((\"systemd\",pid=1,fd=61))\n";
    let s = inventory(ss, (32768, 60999), &NFS_PORTS);
    assert_eq!(ids(&s), ["proc:systemd", "rsync"]);
    assert_eq!(s[1].ports, [FwPorts::one(FwProto::Tcp, 873)]);
    // on a port of its own: that port is rsync's, 873 then is someone else's socket
    let s = inventory_with(ss, (32768, 60999), &NFS_PORTS, 8873);
    assert_eq!(ids(&s), ["proc:systemd", "rsync"]);
    assert_eq!(s[1].ports, [FwPorts::one(FwProto::Tcp, 8873)]);
    // the rsync program itself (Debian's daemon) stays rsync on the default port
    let s = inventory("tcp LISTEN 0 5 0.0.0.0:873 0.0.0.0:* users:((\"rsync\",pid=9,fd=4))\n", (32768, 60999), &NFS_PORTS);
    assert_eq!(s[0].ports, [FwPorts::one(FwProto::Tcp, 873)]);
}

#[test]
fn rsync_port_from_the_socket_dropin() {
    let d = tempfile::tempdir().unwrap();
    assert_eq!(rsync_port(d.path()), 873);
    let p = d.path().join(crate::rsync::SOCKET_DROPIN.trim_start_matches('/'));
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(&p, crate::rsync::socket_dropin(&rynas_api_types::RsyncSettings { port: 8873, ..Default::default() })).unwrap();
    assert_eq!(rsync_port(d.path()), 8873);
}

#[test]
fn nfs_ports_from_the_applied_settings() {
    let d = tempfile::tempdir().unwrap();
    assert!(nfs_ports(d.path()).contains(&FwPorts::one(FwProto::Udp, 32768)), "the defaults without the file");
    let p = d.path().join(crate::nfs::NFS_CONF.trim_start_matches('/'));
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(&p, "[nfsd]\nthreads = 8\n\n[mountd]\nport = 4002\n\n[statd]\nport = 4000\noutgoing-port = 4001\n\n[lockd]\nport = 4045\nudp-port = 4045\n").unwrap();
    let v = nfs_ports(d.path());
    for port in [2049, 111, 4000, 4002, 4045] {
        assert!(v.contains(&FwPorts::one(FwProto::Tcp, port)), "{port}");
    }
    assert!(v.contains(&FwPorts::one(FwProto::Udp, 4045)));
    assert!(!v.contains(&FwPorts::one(FwProto::Tcp, 32768)) && !v.contains(&FwPorts::one(FwProto::Tcp, 4001)));
}

#[test]
fn a_card_without_cable_is_not_connected() {
    let c = cards(super::fake::IP, &[], &["docker0".into()]);
    let up = |n: &str| c.iter().find(|x| x.name == n).unwrap().up;
    // switched on without a cable (NO-CARRIER) is down; a tunnel has no carrier flag
    assert!(up("eth0") && up("tailscale0") && !up("eth1"));
}

/// A NAS whose LAN card sits in a bridge made by hand, next to two networks of Docker (one
/// with a name of its own) and a bridge made by hand for virtual machines.
const BRIDGED: &str = r#"[{"ifname":"lo","flags":["LOOPBACK","UP"],"addr_info":[{"local":"127.0.0.1","prefixlen":8}]},
{"ifname":"eth0","flags":["BROADCAST","UP","LOWER_UP"],"master":"br-lan","addr_info":[]},
{"ifname":"br-lan","flags":["BROADCAST","UP","LOWER_UP"],"addr_info":[{"local":"192.168.1.20","prefixlen":24},{"local":"2a02:1:2:3::20","prefixlen":64}]},
{"ifname":"br-vm","flags":["BROADCAST","UP"],"addr_info":[{"local":"10.9.0.1","prefixlen":24}]},
{"ifname":"tailscale0","flags":["UP"],"addr_info":[{"local":"100.101.102.103","prefixlen":32}]},
{"ifname":"docker0","flags":["UP"],"addr_info":[{"local":"172.17.0.1","prefixlen":16}]},
{"ifname":"br-0123456789ab","flags":["UP"],"addr_info":[{"local":"172.18.0.1","prefixlen":16}]},
{"ifname":"cams0","flags":["UP"],"addr_info":[{"local":"172.19.0.1","prefixlen":16}]},
{"ifname":"veth12ab34c","flags":["UP"],"master":"cams0","addr_info":[]}]"#;

#[test]
fn only_dockers_own_bridges_are_container_networks() {
    let docker: Vec<String> = ["br-0123456789ab", "br-fedcba987654", "cams0", "docker0", "bad name"].map(String::from).into();
    // its list: the names it was given too, and the ones it makes again when it starts
    assert_eq!(container_bridges(BRIDGED, Some(&docker)), ["br-0123456789ab", "br-fedcba987654", "cams0", "docker0"]);
    // no answer yet: only the names it makes itself
    assert_eq!(container_bridges(BRIDGED, None), ["br-0123456789ab", "docker0"]);
    assert!(docker_made("br-0123456789ab"));
    for n in ["br-lan", "br-0123456789AB", "br-0123456789a", "br-0123456789abc", "docker0"] {
        assert!(!docker_made(n), "{n}");
    }
    // the LAN card's bridge stays a card even when Docker was told to use it
    assert_eq!(container_bridges(BRIDGED, Some(&["br-lan".into(), "docker0".into()])), ["docker0"]);
    let names: Vec<String> = cards(BRIDGED, &[], &container_bridges(BRIDGED, Some(&docker))).into_iter().map(|c| c.name).collect();
    assert_eq!(names, ["eth0", "br-lan", "br-vm", "tailscale0"]);
}

fn settings(enabled: bool) -> FwSettings {
    let mut s = suggestion(&inventory(SS, (32768, 60999), &NFS_PORTS), &[FwContainer {
        name: "jellyfin".into(),
        running: true,
        ports: vec![FwPorts::one(FwProto::Tcp, 8096)],
    }]);
    s.enabled = enabled;
    s
}

#[test]
fn the_suggestion_keeps_the_nas_reachable_at_home() {
    let s = settings(true);
    let lan: IpAddr = "192.168.1.30".parse().unwrap();
    let far: IpAddr = "198.51.100.4".parse().unwrap();
    assert!(allows(&s, FwZone::Lan, &lan, FwProto::Tcp, 445));
    assert!(allows(&s, FwZone::Lan, &lan, FwProto::Tcp, 8443));
    assert!(!allows(&s, FwZone::Internet, &far, FwProto::Tcp, 8443));
    assert!(allows(&s, FwZone::Internet, &far, FwProto::Tcp, 443));
    assert!(allows(&s, FwZone::Internet, &far, FwProto::Udp, 41641));
    assert!(s.rules.iter().any(|r| r.id == "ctr:jellyfin"));
}

#[test]
fn settings_are_checked_and_normalized() {
    let mut s = settings(true);
    s.rules.push(FwRule {
        id: "custom:1".into(),
        kind: FwRuleKind::Custom,
        label: "  Game server ".into(),
        ports: vec![FwPorts { proto: FwProto::Udp, from: 27015, to: 27030 }, FwPorts::one(FwProto::Udp, 27015)],
        allow: FwAllow { zones: vec![FwZone::Vpn, FwZone::Lan, FwZone::Vpn], addresses: vec!["198.51.100.77/24".into(), "2001:db8::1".into()] },
    });
    s.interfaces = vec![FwIface { name: "eth1".into(), zone: FwIfaceZone::Internet }, FwIface { name: "eth0".into(), zone: FwIfaceZone::Auto }];
    validate(&mut s).unwrap();
    let c = s.rules.last().unwrap();
    assert_eq!(c.label, "Game server");
    assert_eq!(c.allow.zones, [FwZone::Lan, FwZone::Vpn]);
    assert_eq!(c.allow.addresses, ["198.51.100.0/24", "2001:db8::1"]);
    assert_eq!(s.interfaces.len(), 1, "auto cards are not stored");

    let bad = |f: &dyn Fn(&mut FwSettings)| {
        let mut s = settings(true);
        f(&mut s);
        validate(&mut s).is_err()
    };
    assert!(bad(&|s| s.rules.retain(|r| r.kind != FwRuleKind::Other)));
    assert!(bad(&|s| s.rules[0].ports.clear()));
    assert!(bad(&|s| s.rules[0].ports[0].from = 0));
    assert!(bad(&|s| s.rules[0].allow.addresses.push("300.1.1.1".into())));
    assert!(bad(&|s| s.rules[0].allow.addresses.push("10.0.0.0/33".into())));
    assert!(bad(&|s| s.interfaces.push(FwIface { name: "eth0; drop".into(), zone: FwIfaceZone::Lan })));
    assert!(bad(&|s| {
        let r = s.rules[0].clone();
        s.rules.push(r)
    }));
    assert!(bad(&|s| s.rules[0].id = "ctr:x".into()));
}

#[test]
fn the_table_follows_the_rows() {
    let mut s = settings(true);
    // SSH only over the VPN and from one address; ping nowhere; a card that is the internet
    let ssh = s.rules.iter_mut().find(|r| r.id == "svc:ssh").unwrap();
    ssh.allow = FwAllow { zones: vec![FwZone::Vpn], addresses: vec!["203.0.113.9".into()] };
    s.rules.iter_mut().find(|r| r.id == "ping").unwrap().allow.zones.clear();
    s.interfaces.push(FwIface { name: "eth1".into(), zone: FwIfaceZone::Internet });
    validate(&mut s).unwrap();
    let t = render(&s, &render::Local::default());
    assert!(t.starts_with("# rynas firewall"));
    assert!(t.contains("table inet rynas\ndelete table inet rynas\ntable inet rynas {\n"));
    assert!(t.contains("type filter hook input priority filter - 5; policy accept;"));
    assert!(t.contains("\t\tip saddr { 203.0.113.9 } tcp dport { 22 } accept\n"));
    assert!(t.contains("\t\tiifname \"eth1\" goto in_internet\n"));
    // the card chosen first, then VPN names, then private addresses
    let (a, b, c) = (t.find("\"eth1\" goto in_").unwrap(), t.find("\"tailscale*\" goto in_vpn").unwrap(), t.find("goto in_lan").unwrap());
    assert!(a < b && b < c);
    let lan = &t[t.find("chain in_lan {").unwrap()..];
    let lan = &lan[..lan.find("\t}\n").unwrap()];
    assert!(lan.contains("tcp dport { 22 } drop"), "{lan}");
    assert!(lan.contains("tcp dport { 139, 445 } accept"), "{lan}");
    assert!(lan.contains("icmp type echo-request drop"), "{lan}");
    assert!(lan.trim_end().ends_with("accept"), "everything else from home");
    let net = &t[t.find("chain in_internet {").unwrap()..];
    let net = &net[..net.find("\t}\n").unwrap()];
    assert!(net.contains("tcp dport { 80, 443 } accept") && net.trim_end().ends_with("counter drop"), "{net}");
    assert!(!net.contains("dport { 22 }"), "the closing drop covers SSH: {net}");
    // containers: their published port, after Docker's address translation
    assert!(t.contains("ct status dnat oifname \"docker0\" jump containers"));
    assert!(t.contains("ct status dnat oifname @bridges jump containers"));
    // no bridge passes by its name alone
    assert!(t.contains("\t\tiifname @bridges accept\n") && !t.contains("iifname \"br-"), "{t}");
    assert!(t.contains("\tset bridges {\n\t\ttype ifname\n\t}\n"), "no empty list of elements: {t}");
    assert!(t.contains("meta l4proto tcp ct original proto-dst { 8096 } accept"));
    // ranges that overlap are joined
    let mut s = settings(true);
    s.rules[0].ports = vec![FwPorts { proto: FwProto::Tcp, from: 8000, to: 8010 }, FwPorts::one(FwProto::Tcp, 8005), FwPorts::one(FwProto::Tcp, 8011)];
    validate(&mut s).unwrap();
    assert!(render(&s, &render::Local::default()).contains("tcp dport { 8000-8011 }"));
}

#[test]
fn everything_else_by_address_leaves_the_rows_alone() {
    let mut s = settings(true);
    s.rules.iter_mut().find(|r| r.id == "other").unwrap().allow.addresses = vec!["198.51.100.0/24".into()];
    validate(&mut s).unwrap();
    let t = render(&s, &render::Local::default());
    assert!(t.contains("ip saddr { 198.51.100.0/24 } jump other_by_address"));
    let oba = &t[t.find("chain other_by_address {").unwrap()..];
    let oba = &oba[..oba.find("\t}\n").unwrap()];
    assert!(oba.contains("tcp dport { 22 } return") && oba.trim_end().ends_with("accept"), "{oba}");
}

fn engine() -> (tempfile::TempDir, Arc<FakeRunner>, Firewall) {
    let d = tempfile::tempdir().unwrap();
    let run = Arc::new(FakeRunner::new(d.path().join("fake")));
    let fw = Firewall::new(d.path(), run.clone());
    (d, run, fw)
}

fn home() -> Client {
    Client { ip: "192.168.1.30".parse().unwrap(), local: Some("192.168.1.20:8443".parse().unwrap()) }
}

#[test]
fn a_change_is_kept_only_when_confirmed() {
    let (_d, run, fw) = engine();
    let st = fw.state(Some(&home()), vec![], &NFS_PORTS);
    assert!(!st.configured && !st.active && !st.settings.enabled);
    assert_eq!(st.client.as_ref().map(|c| (c.zone, c.port)), Some((FwZone::Lan, 8443)));

    let mut s = st.settings.clone();
    s.enabled = true;
    let trial = fw.apply(s.clone(), None, "marco", Some(&home())).unwrap().expect("a trial");
    assert_eq!(trial.timeout_s, FW_TIMEOUT_DEFAULT_S);
    assert!(run.loaded().is_some(), "loaded at once");
    assert!(!fw.boot_rules().exists(), "not for the boot before the confirmation");
    assert!(run.log.lock().unwrap().iter().any(|c| c.starts_with("systemd-run --unit=rynas-firewall-rollback")));
    let st = fw.state(None, vec![], &NFS_PORTS);
    assert!(st.configured && st.active && st.trial.is_some());
    // a second change waits for the first
    assert!(matches!(fw.apply(s.clone(), None, "marco", None), Err(FwError::Conflict(_))));
    assert!(matches!(fw.confirm("nope"), Err(FwError::Invalid(..))));
    fw.confirm(&trial.token).unwrap();
    assert!(fw.boot_rules().exists() && fw.saved().is_some_and(|x| x.enabled));
    assert!(fw.state(None, vec![], &NFS_PORTS).trial.is_none());

    // an unconfirmed change goes back to the confirmed one
    let mut t = s.clone();
    t.rules.iter_mut().find(|r| r.id == "ping").unwrap().allow.zones.clear();
    fw.apply(t, None, "marco", Some(&home())).unwrap().expect("a trial");
    assert!(run.loaded().unwrap().contains("icmp type echo-request drop"));
    assert!(fw.rollback("manual").unwrap());
    assert!(!run.loaded().unwrap().contains("icmp type echo-request drop"));
    assert!(!fw.rollback("manual").unwrap());

    // off: at once, for good
    let mut off = s;
    off.enabled = false;
    assert!(fw.apply(off, None, "marco", None).unwrap().is_none());
    assert!(run.loaded().is_none() && !fw.boot_rules().exists());
}

#[test]
fn the_first_trial_undone_leaves_the_firewall_off() {
    let (_d, run, fw) = engine();
    let mut s = fw.state(None, vec![], &NFS_PORTS).settings;
    s.enabled = true;
    fw.apply(s, Some(30), "marco", None).unwrap().expect("a trial");
    // the deadline passed (no boot data in the trial: the wall clock decides)
    let mut t: Trial = fw.read_trial().unwrap();
    t.boot_id.clear();
    t.deadline_ms = 1;
    fw.write_trial(Some(&t)).unwrap();
    assert!(fw.expire(rynas_tasks::now_ms()).unwrap());
    assert!(run.loaded().is_none() && fw.saved().is_none());
}

#[test]
fn the_browser_that_saves_is_never_shut_out() {
    let (_d, _run, fw) = engine();
    let mut s = fw.state(None, vec![], &NFS_PORTS).settings;
    s.enabled = true;
    // the interface from the internet: refused
    let far = Client { ip: "198.51.100.4".parse().unwrap(), local: Some("192.168.1.20:8443".parse().unwrap()) };
    assert!(matches!(fw.apply(s.clone(), None, "marco", Some(&far)), Err(FwError::Lockout(_))));
    // through the web access proxy (443 from everywhere): fine
    let proxied = Client { ip: "198.51.100.4".parse().unwrap(), local: Some("127.0.0.1:8080".parse().unwrap()) };
    assert!(fw.apply(s.clone(), None, "marco", Some(&proxied)).unwrap().is_some());
    fw.rollback("test").unwrap();
    // a home card marked internet: the local browser would be cut off
    s.interfaces.push(FwIface { name: "eth0".into(), zone: FwIfaceZone::Internet });
    assert!(matches!(fw.apply(s, None, "marco", Some(&home())), Err(FwError::Lockout(_))));
}

#[test]
fn without_nft_it_only_says_so() {
    let d = tempfile::tempdir().unwrap();
    let fw = Firewall::new(d.path(), Arc::new(FakeRunner::new(d.path()).without_nft()));
    let st = fw.state(None, vec![], &NFS_PORTS);
    assert!(st.problems.iter().any(|p| p.code == FwProblemCode::NftMissing));
    let mut s = st.settings;
    s.enabled = true;
    assert!(matches!(fw.apply(s, None, "marco", None), Err(FwError::NoNft)));
}

#[test]
fn a_failed_load_changes_nothing() {
    let (_d, run, fw) = engine();
    let mut s = fw.state(None, vec![], &NFS_PORTS).settings;
    s.enabled = true;
    *run.refuse.lock().unwrap() = true;
    assert!(matches!(fw.apply(s, None, "marco", None), Err(FwError::Failed(_))));
    assert!(fw.read_trial().is_none() && fw.saved().is_none());
}

#[test]
fn rows_notice_new_ports() {
    let s = settings(true);
    let mut services = inventory(SS, (32768, 60999), &NFS_PORTS);
    services.iter_mut().find(|x| x.id == "ssh").unwrap().ports = vec![FwPorts::one(FwProto::Tcp, 2222)];
    assert_eq!(ports_changed(&s, &services, &[]), ["svc:ssh"]);
}

#[test]
fn the_rsync_row_follows_the_daemons_port() {
    let (_d, run, fw) = engine();
    let mut s = fw.state(None, vec![], &NFS_PORTS).settings;
    s.rules.insert(0, FwRule {
        id: "svc:rsync".into(),
        kind: FwRuleKind::Service,
        label: String::new(),
        ports: vec![FwPorts::one(FwProto::Tcp, 873)],
        allow: FwAllow { zones: vec![FwZone::Lan], addresses: vec![] },
    });
    s.enabled = true;
    let t = fw.apply(s, None, "marco", None).unwrap().unwrap();
    fw.confirm(&t.token).unwrap();
    assert!(run.loaded().unwrap().contains("tcp dport { 873 }"));
    let new = [FwPorts::one(FwProto::Tcp, 8873)];
    assert!(fw.follow_service_ports("rsync", &new).unwrap());
    let row = |s: &FwSettings| s.rules.iter().find(|r| r.id == "svc:rsync").unwrap().ports.clone();
    assert_eq!(row(&fw.saved().unwrap()), new);
    // the loaded table and the boot rules let in the new port, not the old one
    let loaded = run.loaded().unwrap();
    assert!(loaded.contains("tcp dport { 8873 }") && !loaded.contains("tcp dport { 873 }"), "{loaded}");
    assert!(std::fs::read_to_string(fw.boot_rules()).unwrap().contains("tcp dport { 8873 }"));
    // nothing more to do, nor for a service without a row
    assert!(!fw.follow_service_ports("rsync", &new).unwrap());
    assert!(!fw.follow_service_ports("nosuch", &new).unwrap());
    // a change under test follows on both sides
    let mut s = fw.saved().unwrap();
    s.rules.retain(|r| r.id != "svc:ssh");
    fw.apply(s, None, "marco", None).unwrap().unwrap();
    let back = [FwPorts::one(FwProto::Tcp, 9873)];
    assert!(fw.follow_service_ports("rsync", &back).unwrap());
    let t = fw.read_trial().unwrap();
    assert_eq!(row(&t.settings), back);
    assert_eq!(row(t.previous.as_ref().unwrap()), back);
    assert!(run.loaded().unwrap().contains("tcp dport { 9873 }"));
}

#[test]
fn the_providers_prefix_is_home_too() {
    let card = |name: &str, zone: FwIfaceZone, addrs: &[&str]| FwIfaceInfo {
        name: name.into(),
        zone,
        auto_vpn: vpn_name(name),
        addresses: addrs.iter().map(|a| a.to_string()).collect(),
        up: true,
    };
    let cards = vec![
        card("eth0", FwIfaceZone::Auto, &["192.168.1.20/24", "2a02:1:2:3::20/64", "2a02:1:2:3:aa::9/128", "fe80::2/64"]),
        card("eth1", FwIfaceZone::Internet, &["2a03:9::1/64"]),
        card("tailscale0", FwIfaceZone::Auto, &["100.101.102.103/32", "fd7a:115c:a1e0::1/128"]),
    ];
    let s = FwSettings { enabled: true, interfaces: vec![FwIface { name: "eth1".into(), zone: FwIfaceZone::Internet }], rules: vec![], local_networks: vec![] };
    let l = render::local_nets(&s, &cards);
    assert_eq!(l.v6, ["2a02:1:2:3::/64"]);
    assert!(l.v4.is_empty());
    let set = render::set_update(&l);
    assert!(set.contains("add element inet rynas local6 { fc00::/7, fe80::/10, 2a02:1:2:3::/64 }"), "{set}");
    // a laptop at home on the provider's prefix is local network, one elsewhere is not
    let nas: IpAddr = "2a02:1:2:3::20".parse().unwrap();
    assert_eq!(zone_of(&"2a02:1:2:3::77".parse().unwrap(), Some(&nas), &cards, &[]), FwZone::Lan);
    assert_eq!(zone_of(&"2a01:5::1".parse().unwrap(), Some(&nas), &cards, &[]), FwZone::Internet);
    assert_eq!(zone_of(&"100.64.1.1".parse().unwrap(), Some(&"100.101.102.103".parse().unwrap()), &cards, &[]), FwZone::Vpn);
    // over the VPN to the NAS's address at home (it announces its network to the tailnet)
    assert_eq!(zone_of(&"100.64.1.1".parse().unwrap(), Some(&"192.168.1.20".parse().unwrap()), &cards, &[]), FwZone::Vpn);
    // another subnet of the home behind its router, named by hand
    let other_subnet: IpAddr = "2a02:1:2:9::5".parse().unwrap();
    assert_eq!(zone_of(&other_subnet, Some(&nas), &cards, &["2a02:1:2::/48".into()]), FwZone::Lan);
    let s = FwSettings { local_networks: vec!["2a02:1:2::/48".into(), "203.0.113.0/24".into()], ..s };
    let l = render::local_nets(&s, &cards);
    assert_eq!(l.v4, ["203.0.113.0/24"]);
    assert!(l.v6.contains(&"2a02:1:2::/48".to_string()));
}

#[test]
fn new_addresses_reach_the_loaded_sets() {
    let (_d, run, fw) = engine();
    assert!(!fw.refresh_local().unwrap(), "off: nothing");
    let mut s = fw.state(None, vec![], &NFS_PORTS).settings;
    s.enabled = true;
    let t = fw.apply(s, None, "marco", Some(&home())).unwrap().unwrap();
    fw.confirm(&t.token).unwrap();
    assert!(run.loaded().unwrap().contains("set local6 {"));
    // the stand-in's cards have not changed since the load
    assert!(!fw.refresh_local().unwrap());
    std::fs::remove_file(fw.state.join("local.json")).unwrap();
    assert!(fw.refresh_local().unwrap());
}

#[test]
fn a_restart_does_not_trust_the_networks_seen_before() {
    let (_d, run, fw) = engine();
    let mut s = fw.state(None, vec![], &NFS_PORTS).settings;
    s.enabled = true;
    let t = fw.apply(s, None, "marco", Some(&home())).unwrap().unwrap();
    fw.confirm(&t.token).unwrap();
    // the boot unit loaded the rules with the networks of the confirmation: whatever
    // local.json says, the sets are written again once after a start
    assert!(!fw.ensure_loaded().unwrap(), "loaded already");
    run.log.lock().unwrap().clear();
    assert!(fw.refresh_local().unwrap());
    assert!(!fw.refresh_local().unwrap());
}

#[test]
fn rules_of_an_older_version_are_written_again_at_the_start() {
    let (_d, run, fw) = engine();
    let mut s = fw.state(None, vec![], &NFS_PORTS).settings;
    s.enabled = true;
    let t = fw.apply(s, None, "marco", Some(&home())).unwrap().unwrap();
    fw.confirm(&t.token).unwrap();
    let now = std::fs::read_to_string(fw.boot_rules()).unwrap();
    std::fs::write(fw.boot_rules(), now.replace("ip protocol igmp accept", "")).unwrap();
    assert!(!fw.ensure_loaded().unwrap(), "a table was loaded already");
    assert_eq!(std::fs::read_to_string(fw.boot_rules()).unwrap(), now);
    assert!(run.loaded().unwrap().contains("ip protocol igmp accept"));
    // other home networks alone (no address yet after a boot) are not another version
    let fewer = now.replace("192.168.0.0/16, ", "");
    assert_ne!(fewer, now);
    std::fs::write(fw.boot_rules(), &fewer).unwrap();
    fw.ensure_loaded().unwrap();
    assert_eq!(std::fs::read_to_string(fw.boot_rules()).unwrap(), fewer);
}

/// The upgrade of a NAS whose LAN card sits in `br-lan`: the old rules let everything in
/// there, the new ones follow the rows, and whoever could save them still gets in.
#[test]
fn a_bridge_made_by_hand_becomes_a_card_without_shutting_anyone_out() {
    let (_d, run, fw) = engine();
    *run.ip.lock().unwrap() = BRIDGED.into();
    let mut s = fw.state(None, vec![], &NFS_PORTS).settings;
    s.enabled = true;
    let t = fw.apply(s.clone(), None, "marco", None).unwrap().unwrap();
    fw.confirm(&t.token).unwrap();
    // the rules as the older version wrote them
    let old = std::fs::read_to_string(fw.boot_rules()).unwrap();
    let old = old.replace("iifname @bridges accept", "iifname \"docker0\" accept\n\t\tiifname \"br-*\" accept");
    std::fs::write(fw.boot_rules(), &old).unwrap();
    fw.learn_docker(&["br-0123456789ab".into(), "cams0".into(), "docker0".into()]).unwrap();
    assert!(!fw.ensure_loaded().unwrap(), "a table was loaded already");
    let now = run.loaded().unwrap();
    assert_eq!(std::fs::read_to_string(fw.boot_rules()).unwrap(), now, "at boot too");
    assert!(now.contains("elements = { \"br-0123456789ab\", \"cams0\", \"docker0\" }"), "{now}");
    assert!(!now.contains("iifname \"br-"), "{now}");
    // the provider's prefix on the bridge is home, as on any card
    assert!(now.contains("2a02:1:2:3::/64"), "{now}");

    // the place of a browser on that bridge is the one the lockout guard gave it while the
    // bridge was hidden, or the local network instead of the internet
    let hidden: Vec<FwIfaceInfo> = fw.cards(&[]).into_iter().filter(|c| !c.name.starts_with("br-")).collect();
    let shown = fw.cards(&[]);
    assert!(shown.iter().any(|c| c.name == "br-lan"));
    let nas: IpAddr = "192.168.1.20".parse().unwrap();
    for (ip, before, after) in [
        ("192.168.1.30", FwZone::Lan, FwZone::Lan),
        ("fe80::9", FwZone::Lan, FwZone::Lan),
        ("100.64.1.1", FwZone::Vpn, FwZone::Vpn),
        ("198.51.100.4", FwZone::Internet, FwZone::Internet),
        ("2a02:1:2:3::77", FwZone::Internet, FwZone::Lan),
    ] {
        let ip: IpAddr = ip.parse().unwrap();
        assert_eq!((zone_of(&ip, Some(&nas), &hidden, &[]), zone_of(&ip, Some(&nas), &shown, &[])), (before, after), "{ip}");
    }
    // rows that shut the LAN out are refused from there
    s.rules.iter_mut().for_each(|r| r.allow.zones.retain(|z| *z == FwZone::Vpn));
    assert!(matches!(fw.apply(s.clone(), None, "marco", Some(&home())), Err(FwError::Lockout(_))));
    // and the bridge can be given a place like any card
    s.interfaces = vec![FwIface { name: "br-lan".into(), zone: FwIfaceZone::Vpn }];
    let t = fw.apply(s, None, "marco", Some(&home())).unwrap().unwrap();
    assert!(run.loaded().unwrap().contains("iifname \"br-lan\" goto in_vpn"));
    fw.confirm(&t.token).unwrap();
}

#[test]
fn a_new_network_of_docker_reaches_the_loaded_set() {
    let (_d, _run, fw) = engine();
    let mut s = fw.state(None, vec![], &NFS_PORTS).settings;
    s.enabled = true;
    let t = fw.apply(s, None, "marco", Some(&home())).unwrap().unwrap();
    fw.confirm(&t.token).unwrap();
    assert!(!fw.refresh_local().unwrap());
    fw.learn_docker(&["cams0".into(), "docker0".into()]).unwrap();
    assert!(std::fs::read_to_string(fw.boot_rules()).unwrap().contains("{ \"cams0\", \"docker0\" }"), "at boot too");
    assert!(fw.refresh_local().unwrap());
    let sent = std::fs::read_to_string(fw.state.join("candidate.nft")).unwrap();
    assert!(sent.contains("flush set inet rynas bridges\nadd element inet rynas bridges { \"cams0\", \"docker0\" }\n"), "{sent}");
    assert!(!fw.refresh_local().unwrap());
    // Docker does not answer: its last list stays, in the rules written meanwhile too
    assert!(fw.text(&fw.saved().unwrap()).contains("{ \"cams0\", \"docker0\" }"));
}

#[test]
fn a_closed_container_is_closed_over_dockers_proxy_too() {
    let mut s = settings(true);
    s.rules.iter_mut().find(|r| r.id == "ctr:jellyfin").unwrap().allow =
        FwAllow { zones: vec![FwZone::Internet], addresses: vec![] };
    validate(&mut s).unwrap();
    let t = render(&s, &render::Local::default());
    let chain = |name: &str| {
        let c = &t[t.find(&format!("chain {name} {{")).unwrap()..];
        c[..c.find("\t}\n").unwrap()].to_string()
    };
    // IPv6 to an IPv4-only container reaches docker-proxy, i.e. the input hook
    assert!(chain("in_lan").contains("tcp dport { 8096 } drop"), "{t}");
    assert!(chain("in_internet").contains("tcp dport { 8096 } accept"), "{t}");
    assert!(chain("other_by_address").contains("tcp dport { 8096 } return"), "{t}");
    // a DHCP request (no address yet) comes from this link, IGMP queries always pass
    let input = chain("input");
    assert!(input.contains("ip saddr 0.0.0.0 goto in_lan") && input.contains("ip protocol igmp accept"), "{input}");
}

/// `RYNAS_FW_DUMP=<file> cargo test -p rynas-services dump_a_table -- --ignored`: a table with
/// every kind of row, for `nft -c -f <file>` on a real system.
#[test]
#[ignore]
fn dump_a_table() {
    let mut s = settings(true);
    s.rules.iter_mut().find(|r| r.id == "svc:ssh").unwrap().allow =
        FwAllow { zones: vec![FwZone::Vpn], addresses: vec!["203.0.113.9".into(), "2001:db8::/32".into()] };
    s.rules.iter_mut().find(|r| r.id == "ping").unwrap().allow = FwAllow { zones: vec![FwZone::Lan], addresses: vec!["2001:db8::7".into()] };
    s.rules.iter_mut().find(|r| r.id == "other").unwrap().allow.addresses = vec!["198.51.100.0/24".into(), "2001:db8:1::/48".into()];
    s.rules.iter_mut().find(|r| r.id == "ctr:jellyfin").unwrap().allow.addresses = vec!["192.0.2.1".into()];
    s.rules.push(FwRule {
        id: "custom:1".into(),
        kind: FwRuleKind::Custom,
        label: "Games".into(),
        ports: vec![FwPorts { proto: FwProto::Udp, from: 27015, to: 27030 }],
        allow: FwAllow { zones: vec![FwZone::Internet], addresses: vec![] },
    });
    s.interfaces.push(FwIface { name: "eth1".into(), zone: FwIfaceZone::Internet });
    s.interfaces.push(FwIface { name: "lan2".into(), zone: FwIfaceZone::Lan });
    validate(&mut s).unwrap();
    let local = render::Local { bridges: vec!["br-0123456789ab".into(), "docker0".into()], ..Default::default() };
    std::fs::write(std::env::var("RYNAS_FW_DUMP").unwrap(), render(&s, &local)).unwrap();
}
