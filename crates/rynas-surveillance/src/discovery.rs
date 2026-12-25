//! WS-Discovery (ONVIF): a multicast Probe (`239.255.255.250:3702`, `dn:NetworkVideoTransmitter`)
//! on the LAN interfaces and, for a host the user typed, a unicast Probe to its UDP 3702, both
//! from the UDP port rynasd opened replies to (the rynas firewall drops unicast replies to a
//! multicast probe otherwise; `docs/surveillance/research/cameras-and-events.md` §1.4). Replies
//! (`ProbeMatches`) give XAddrs, scopes and the endpoint reference; only path and port of the
//! XAddr are used, the host is the reply's source address (D-SV-CAMHOST).
//!
//! Called only by rynasd (`POST internal/discover`, root), never on a timer.
//!
//! **Where the scan runs: here, in the plugin.** The sandbox of `rynas-surveillanced.service`
//! allows it: sending to a multicast group needs no capability (`AF_INET` is allowed, only
//! `IP_MULTICAST_IF` is set; the group is never joined, the answers are unicast to the probe's
//! port). What the sandbox does block is the usual way to list the cards: `AF_NETLINK` is not in
//! `RestrictAddressFamilies` (no `getifaddrs`) and `ProcSubset=pid` hides `/proc/net`; the cards
//! come from the `SIOCGIFCONF`/`SIOCGIFFLAGS` ioctls on the probe's own `AF_INET` socket instead
//! ([`lan_interfaces`]). rynasd keeps what needs root: the firewall's reply hole for the port it
//! picked (`rynasd::surveillance_plugin::discovery`).
//!
//! - Multicast: an untyped Probe (as go2rtc's; answers without "onvif" dropped) goes out on
//!   every LAN card that is up, not loopback and multicast-capable (bridges of Docker and VMs,
//!   VPNs left out; a card named in the request is used whatever its name), one socket with
//!   `IP_MULTICAST_IF` set per card as python-ws-discovery does, four times (unicast twice)
//!   with its SOAP-over-UDP delays.
//! - Unicast: [`DiscoveryRequest::host`] takes one host, or several and IPv4 networks (`/22` at
//!   most) separated by commas or spaces ([`unicast_targets`]); each gets the Probe on UDP 3702.
//!   Answers from those addresses count as `unicast`.
//! - Answers until the timeout (3 s by default, 10 s at most): several matches per datagram, the
//!   same device (endpoint reference) merged across datagrams, cards and probes; ONVIF port and
//!   path from the XAddr naming the answering address (else the first); name and hardware from
//!   the scopes; configured cameras marked with their id (same address and ONVIF port; a lone
//!   device at the address of a lone camera too) ([`mark`]).
//!
//! Tests: captured answers in `tests/fixtures/discovery/`, fakecam's unicast responder
//! (`--wsd`) and its multicast responder (`--wsd-multicast`, where the machine has a
//! multicast card).
//!
//! [`DiscoveryRequest::host`]: rynas_api_types::surveillance::DiscoveryRequest::host

use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, Ipv4Addr, SocketAddrV4};
use std::os::fd::{AsRawFd, RawFd};
use std::time::Duration;

use nix::libc;
use quick_xml::events::Event;
use rynas_api_types::surveillance::internal::DiscoverRequest;
use rynas_api_types::surveillance::{DiscoveredCamera, DiscoveryResult, DiscoveryVia};
use tokio::net::UdpSocket;

/// The multicast group and port of WS-Discovery.
pub const MULTICAST: (std::net::Ipv4Addr, u16) = (std::net::Ipv4Addr::new(239, 255, 255, 250), 3702);
/// Default and largest listening time.
pub const DEFAULT_TIMEOUT_MS: u32 = 3000;
pub const MAX_TIMEOUT_MS: u32 = 10_000;
/// The UDP port cameras take unicast probes on.
pub const WSD_PORT: u16 = 3702;
/// Most unicast probes in one scan (a `/22`).
pub const MAX_UNICAST: usize = 1024;
/// Most devices kept from one scan (the answers come from anyone on the LAN).
pub const MAX_FOUND: usize = 1024;
/// Most matches read from one datagram and XAddrs from one match.
const MAX_MATCHES: usize = 64;
const MAX_XADDRS: usize = 16;
/// Longest text kept from one element of an answer.
const MAX_TEXT: usize = 8192;
/// Sends of each probe (python-ws-discovery's `MULTICAST_UDP_REPEAT`/`UNICAST_UDP_REPEAT`,
/// wsdiscovery/udp.py, after the SOAP-over-UDP 1.1 example algorithm).
const MULTICAST_REPEAT: usize = 4;
const UNICAST_REPEAT: usize = 2;

/// A card the multicast probe goes out on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Iface {
    pub name: String,
    pub addr: Ipv4Addr,
}

/// A configured camera, as discovery compares it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Known {
    pub id: u64,
    /// As typed: an address or a host name.
    pub host: String,
    /// Its ONVIF port (the HTTP port when it has none of its own).
    pub onvif_port: u16,
}

/// Where the probes go: the real ports and cards by default; tests use their own.
#[derive(Debug, Clone)]
pub struct Options {
    pub multicast: SocketAddrV4,
    pub unicast_port: u16,
    /// `None`: the machine's cards ([`lan_interfaces`]).
    pub interfaces: Option<Vec<Iface>>,
}

impl Default for Options {
    fn default() -> Self {
        Self { multicast: SocketAddrV4::new(MULTICAST.0, MULTICAST.1), unicast_port: WSD_PORT, interfaces: None }
    }
}

/// The listening time for a requested one (0: the default).
pub fn listen_time(ms: u32) -> Duration {
    Duration::from_millis(u64::from(if ms == 0 { DEFAULT_TIMEOUT_MS } else { ms.min(MAX_TIMEOUT_MS) }))
}

/// Runs a discovery from `req.port` (0: any free port). `known`: the configured cameras.
pub async fn discover(req: &DiscoverRequest, known: &[Known]) -> DiscoveryResult {
    discover_with(req, known, &Options::default()).await
}

/// [`discover`] with other ports or cards.
pub async fn discover_with(req: &DiscoverRequest, known: &[Known], opt: &Options) -> DiscoveryResult {
    let mut out = DiscoveryResult::default();
    let sock = match bind(req.port) {
        Ok(s) => s,
        Err(e) => {
            out.errors.push(format!("cannot open UDP port {}: {e}", req.port));
            return out;
        }
    };
    let msg = probe_message(&format!("urn:uuid:{}", new_uuid()));

    let mut unicast = Vec::new();
    if let Some(spec) = req.request.host.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        let (targets, errors) = unicast_targets(spec).await;
        unicast = targets;
        out.errors.extend(errors);
    }

    let all = match &opt.interfaces {
        Some(v) => v.clone(),
        None => lan_interfaces(sock.as_raw_fd()).unwrap_or_else(|e| {
            out.errors.push(format!("network cards: {e}"));
            Vec::new()
        }),
    };
    let ifaces: Vec<Iface> = match req.request.interface.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(name) => {
            let v: Vec<Iface> = all.into_iter().filter(|i| i.name == name).collect();
            if v.is_empty() {
                let shown: String = name.chars().take(32).collect();
                out.errors.push(format!("no card {shown} that is up with an IPv4 address and multicast"));
            }
            v
        }
        None => all.into_iter().filter(|i| lan_card(&i.name, bridge_ports)).collect(),
    };

    // the listening time counts from the first probe; the answers wait in the socket's buffer
    // while the repeats go out
    let deadline = tokio::time::Instant::now() + listen_time(req.request.timeout_ms);
    let (mut failed, mut first) = (0usize, None);
    let mut delay = 0;
    for round in 0..MULTICAST_REPEAT {
        if round > 0 {
            // SOAP-over-UDP repeats, as python-ws-discovery (Home Assistant's ONVIF discovery)
            // does them, wsdiscovery/udp.py: a first delay of 50-250 ms, doubled each time,
            // at most 500 ms
            delay = if delay == 0 { 50 + u64::from(random_byte()) * 200 / 255 } else { (delay * 2).min(500) };
            tokio::time::sleep(Duration::from_millis(delay)).await;
        }
        for i in &ifaces {
            let sent = match set_multicast_if(sock.as_raw_fd(), i.addr) {
                Ok(()) => sock.send_to(msg.as_bytes(), opt.multicast).await.map(drop),
                Err(e) => Err(e),
            };
            match sent {
                Ok(()) if !out.interfaces.contains(&i.name) => out.interfaces.push(i.name.clone()),
                Err(e) if round == 0 => out.errors.push(format!("multicast probe on {}: {e}", i.name)),
                _ => {}
            }
        }
        if round >= UNICAST_REPEAT {
            continue;
        }
        for (n, ip) in unicast.iter().enumerate() {
            if n > 0 && n % 64 == 0 {
                // a network swept in bursts, not all at once
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            if let Err(e) = sock.send_to(msg.as_bytes(), SocketAddrV4::new(*ip, opt.unicast_port)).await
                && round == 0
            {
                failed += 1;
                first.get_or_insert_with(|| format!("{ip}: {e}"));
            }
        }
    }
    if let Some(first) = first {
        out.errors.push(format!("unicast probe not sent to {failed} address(es), first {first}"));
    }

    let probed: HashSet<IpAddr> = unicast.iter().map(|a| IpAddr::V4(*a)).collect();
    let mut found: Vec<DiscoveredCamera> = Vec::new();
    let mut buf = vec![0u8; 65_535];
    loop {
        match tokio::time::timeout_at(deadline, sock.recv_from(&mut buf)).await {
            Err(_) => break,
            Ok(Err(e)) if matches!(e.kind(), std::io::ErrorKind::ConnectionRefused | std::io::ErrorKind::ConnectionReset | std::io::ErrorKind::Interrupted) => {}
            Ok(Err(e)) => {
                out.errors.push(format!("receiving answers: {e}"));
                break;
            }
            Ok(Ok((n, from))) => {
                let via = if probed.contains(&from.ip()) { DiscoveryVia::Unicast } else { DiscoveryVia::Multicast };
                for mut c in parse_probe_matches(&buf[..n], from.ip()) {
                    c.via = via;
                    merge(&mut found, c);
                }
            }
        }
    }

    let mut addrs = Vec::with_capacity(known.len());
    for k in known {
        addrs.push(match k.host.parse::<IpAddr>() {
            Ok(ip) => vec![ip],
            Err(_) => resolve(&k.host, Duration::from_millis(500)).await,
        });
    }
    mark(&mut found, known, &addrs);
    found.sort_by_key(|c| (c.host.parse::<IpAddr>().ok(), c.host.clone(), c.onvif_port));
    out.cameras = found;
    out
}

/// The probe's socket on `0.0.0.0:port`; multicast stays on the local segment.
fn bind(port: u16) -> std::io::Result<UdpSocket> {
    let s = std::net::UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, port))?;
    s.set_nonblocking(true)?;
    s.set_multicast_ttl_v4(1)?;
    s.set_multicast_loop_v4(true)?;
    UdpSocket::from_std(s)
}

/// The card multicast goes out on, by its address.
fn set_multicast_if(fd: RawFd, addr: Ipv4Addr) -> std::io::Result<()> {
    let a = libc::in_addr { s_addr: u32::from(addr).to_be() };
    // SAFETY: setsockopt reads `size_of::<in_addr>()` bytes of a local that outlives the call
    let r = unsafe {
        libc::setsockopt(fd, libc::IPPROTO_IP, libc::IP_MULTICAST_IF, (&a as *const libc::in_addr).cast(), std::mem::size_of::<libc::in_addr>() as libc::socklen_t)
    };
    if r == 0 { Ok(()) } else { Err(std::io::Error::last_os_error()) }
}

/// The cards with an IPv4 address that are up, not loopback and multicast-capable, through
/// ioctls on `fd` (an `AF_INET` socket): the sandbox has no netlink and no `/proc/net`.
pub fn lan_interfaces(fd: RawFd) -> std::io::Result<Vec<Iface>> {
    const MAX: usize = 128;
    let size = std::mem::size_of::<libc::ifreq>();
    // SAFETY: ifreq and ifconf are plain C data, valid when zeroed
    let mut reqs: Vec<libc::ifreq> = (0..MAX).map(|_| unsafe { std::mem::zeroed() }).collect();
    // SAFETY: as above
    let mut conf: libc::ifconf = unsafe { std::mem::zeroed() };
    conf.ifc_len = (MAX * size) as libc::c_int;
    conf.ifc_ifcu.ifcu_req = reqs.as_mut_ptr();
    // SAFETY: SIOCGIFCONF writes at most `ifc_len` bytes into `reqs`, which outlives the call
    if unsafe { libc::ioctl(fd, libc::SIOCGIFCONF as _, &mut conf) } < 0 {
        return Err(std::io::Error::last_os_error());
    }
    let n = (usize::try_from(conf.ifc_len).unwrap_or(0) / size).min(MAX);
    let mut out: Vec<Iface> = Vec::new();
    for r in &reqs[..n] {
        // SAFETY: SIOCGIFCONF fills `ifru_addr`
        let sa = unsafe { r.ifr_ifru.ifru_addr };
        if libc::c_int::from(sa.sa_family) != libc::AF_INET {
            continue;
        }
        // sockaddr_in: the port in sa_data[0..2], the address in sa_data[2..6]
        let d = sa.sa_data;
        let addr = Ipv4Addr::new(d[2] as u8, d[3] as u8, d[4] as u8, d[5] as u8);
        let name: String = r.ifr_name.iter().take_while(|c| **c != 0).map(|c| *c as u8 as char).collect();
        // SAFETY: as above
        let mut q: libc::ifreq = unsafe { std::mem::zeroed() };
        q.ifr_name = r.ifr_name;
        // SAFETY: SIOCGIFFLAGS reads the name of `q` and writes its flags
        if unsafe { libc::ioctl(fd, libc::SIOCGIFFLAGS as _, &mut q) } < 0 {
            continue;
        }
        // SAFETY: SIOCGIFFLAGS fills `ifru_flags`
        let flags = libc::c_int::from(unsafe { q.ifr_ifru.ifru_flags });
        if flags & libc::IFF_UP == 0 || flags & libc::IFF_LOOPBACK != 0 || flags & libc::IFF_MULTICAST == 0 {
            continue;
        }
        if !out.iter().any(|i| i.name == name && i.addr == addr) {
            out.push(Iface { name, addr });
        }
    }
    Ok(out)
}

/// A card of the LAN: not a bridge of Docker, VMs or containers, not a VPN. A `br-…` with a
/// card of the NAS among its ports (`ports`, by bridge name) is one: people call the bridge of
/// their LAN card that way too.
pub fn lan_card(name: &str, ports: impl Fn(&str) -> Vec<String>) -> bool {
    if name.starts_with("br-") {
        return ports(name).iter().any(|p| !["veth", "dummy", "vnet", "tap"].iter().any(|g| p.starts_with(g)));
    }
    const NOT: [&str; 15] =
        ["docker", "veth", "virbr", "lxcbr", "lxdbr", "cni", "flannel", "cali", "vxlan", "kube", "tailscale", "wg", "tun", "zt", "tap"];
    !NOT.iter().any(|p| name.starts_with(p))
}

/// The ports of a bridge, from sysfs (none for a name that is no bridge).
fn bridge_ports(name: &str) -> Vec<String> {
    let dir = std::path::Path::new("/sys/class/net").join(name).join("brif");
    std::fs::read_dir(dir).map(|d| d.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect()).unwrap_or_default()
}

/// The SOAP Probe envelope with `message_id` (`urn:uuid:…`). Types and Scopes are left empty,
/// as go2rtc does (pkg/onvif/helpers.go, `DiscoveryStreamingDevices`): every device answers,
/// also cameras that do not match a typed probe; what is not ONVIF is dropped from the answers
/// ([`parse_probe_matches`]). Home Assistant asks for `NetworkVideoTransmitter` with the scope
/// `Profile/Streaming` (homeassistant/components/onvif/config_flow.py), which leaves out the
/// home Foscams (no Profile scope, `research/cameras-and-events.md` §1).
pub fn probe_message(message_id: &str) -> String {
    format!(
        concat!(
            r#"<?xml version="1.0" encoding="UTF-8"?>"#,
            r#"<e:Envelope xmlns:e="http://www.w3.org/2003/05/soap-envelope" xmlns:w="http://schemas.xmlsoap.org/ws/2004/08/addressing" "#,
            r#"xmlns:d="http://schemas.xmlsoap.org/ws/2005/04/discovery">"#,
            "<e:Header><w:MessageID>{id}</w:MessageID>",
            r#"<w:To e:mustUnderstand="true">urn:schemas-xmlsoap-org:ws:2005:04:discovery</w:To>"#,
            r#"<w:Action e:mustUnderstand="true">http://schemas.xmlsoap.org/ws/2005/04/discovery/Probe</w:Action></e:Header>"#,
            "<e:Body><d:Probe><d:Types/><d:Scopes/></d:Probe></e:Body></e:Envelope>"
        ),
        id = message_id.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
    )
}

/// A random byte (the repeats' jitter).
fn random_byte() -> u8 {
    let mut b = [0u8; 1];
    let _ = getrandom::fill(&mut b);
    b[0]
}

/// A random UUID (version 4).
fn new_uuid() -> String {
    let mut b = [0u8; 16];
    if getrandom::fill(&mut b).is_err() {
        let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_nanos();
        b = t.to_le_bytes();
    }
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let h: String = b.iter().map(|x| format!("{x:02x}")).collect();
    format!("{}-{}-{}-{}-{}", &h[0..8], &h[8..12], &h[12..16], &h[16..20], &h[20..32])
}

/// The devices of one `ProbeMatches` reply received from `from` (local names only, any
/// prefixes; the endpoint address, scopes and XAddrs).
pub fn parse_probe_matches(xml: &[u8], from: std::net::IpAddr) -> Vec<DiscoveredCamera> {
    #[derive(Default)]
    struct Match {
        endpoint: String,
        types: String,
        scopes: String,
        xaddrs: String,
    }
    #[derive(Clone, Copy, PartialEq)]
    enum Field {
        Endpoint,
        Types,
        Scopes,
        XAddrs,
    }
    fn push(text: &mut String, s: &str) {
        if text.len() + s.len() <= MAX_TEXT {
            text.push_str(s);
        }
    }
    let mut reader = quick_xml::Reader::from_reader(xml);
    let mut out = Vec::new();
    let (mut cur, mut field, mut in_epr, mut text) = (None::<Match>, None::<Field>, false, String::new());
    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) => {
                let f = match e.local_name().as_ref() {
                    "ProbeMatch" => {
                        cur = Some(Match::default());
                        None
                    }
                    "EndpointReference" => {
                        in_epr = true;
                        None
                    }
                    "Address" if in_epr => Some(Field::Endpoint),
                    "Types" => Some(Field::Types),
                    "Scopes" => Some(Field::Scopes),
                    "XAddrs" => Some(Field::XAddrs),
                    _ => None,
                };
                if f.is_some() && cur.is_some() {
                    field = f;
                    text.clear();
                }
            }
            Ok(Event::End(e)) => match e.local_name().as_ref() {
                "ProbeMatch" => {
                    // printers and PCs answer the untyped probe too: like go2rtc (pkg/onvif/
                    // helpers.go, "ignore printers"), only what mentions ONVIF is kept
                    if let Some(m) = cur.take()
                        && out.len() < MAX_MATCHES
                        && [&m.types, &m.scopes, &m.xaddrs].iter().any(|t| t.to_ascii_lowercase().contains("onvif"))
                        && let Some(c) = camera(&m.endpoint, &m.scopes, &m.xaddrs, from)
                    {
                        out.push(c);
                    }
                }
                "EndpointReference" => in_epr = false,
                "Address" | "Types" | "Scopes" | "XAddrs" => {
                    if let (Some(m), Some(f)) = (cur.as_mut(), field.take()) {
                        let t = std::mem::take(&mut text);
                        match f {
                            Field::Endpoint => m.endpoint = t,
                            Field::Types => m.types = t,
                            Field::Scopes => m.scopes = t,
                            Field::XAddrs => m.xaddrs = t,
                        }
                    }
                }
                _ => {}
            },
            Ok(Event::Text(t)) if field.is_some() => push(&mut text, &t.xml10_content()),
            Ok(Event::CData(t)) if field.is_some() => push(&mut text, &t.into_inner()),
            Ok(Event::GeneralRef(r)) if field.is_some() => {
                let ch = match r.resolve_char_ref() {
                    Ok(Some(c)) => Some(c),
                    _ => match r.as_ref() {
                        "amp" => Some('&'),
                        "lt" => Some('<'),
                        "gt" => Some('>'),
                        "quot" => Some('"'),
                        "apos" => Some('\''),
                        _ => None,
                    },
                };
                if let Some(c) = ch {
                    push(&mut text, c.encode_utf8(&mut [0u8; 4]));
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
    }
    out
}

/// One match as a device; `None` without XAddrs and endpoint.
fn camera(endpoint: &str, scopes: &str, xaddrs: &str, from: IpAddr) -> Option<DiscoveredCamera> {
    let xaddrs: Vec<String> = xaddrs.split_whitespace().take(MAX_XADDRS).map(String::from).collect();
    let endpoint = endpoint.trim().to_string();
    if xaddrs.is_empty() && endpoint.is_empty() {
        return None;
    }
    let parsed: Vec<(String, u16, String)> = xaddrs.iter().filter_map(|x| split_xaddr(x)).collect();
    // the XAddr naming the answering address, else the first: cameras name another host behind
    // NAT, or `0.0.0.0` (a firmware bug go2rtc works around, pkg/onvif/helpers.go); the host
    // is always the answer's source
    let pick = parsed.iter().find(|(h, ..)| h.parse::<IpAddr>().ok() == Some(from)).or(parsed.first());
    let (mut name, mut hardware) = (String::new(), String::new());
    const PREFIX: &str = "onvif://www.onvif.org/";
    for s in scopes.split_whitespace() {
        let Some(rest) = s.get(..PREFIX.len()).filter(|p| p.eq_ignore_ascii_case(PREFIX)).map(|_| &s[PREFIX.len()..]) else { continue };
        if let Some(v) = rest.strip_prefix("name/").filter(|_| name.is_empty()) {
            name = percent_decode(v);
        } else if let Some(v) = rest.strip_prefix("hardware/").filter(|_| hardware.is_empty()) {
            hardware = percent_decode(v);
        }
    }
    Some(DiscoveredCamera {
        host: from.to_string(),
        onvif_port: pick.map(|p| p.1),
        onvif_path: pick.map(|p| p.2.clone()),
        xaddrs,
        name,
        hardware,
        endpoint,
        via: DiscoveryVia::Multicast,
        camera_id: None,
    })
}

/// Host, port and path (with the query) of an `http`/`https` XAddr.
pub fn split_xaddr(x: &str) -> Option<(String, u16, String)> {
    let (scheme, rest) = x.split_once("://")?;
    let default = match scheme.to_ascii_lowercase().as_str() {
        "http" => 80,
        "https" => 443,
        _ => return None,
    };
    let (auth, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    let auth = auth.rsplit('@').next()?;
    let (host, port) = match auth.strip_prefix('[') {
        Some(r) => {
            let (h, after) = r.split_once(']')?;
            (h, after.strip_prefix(':'))
        }
        None => match auth.rsplit_once(':') {
            Some((h, p)) => (h, Some(p)),
            None => (auth, None),
        },
    };
    if host.is_empty() {
        return None;
    }
    let port = match port {
        Some(p) if !p.is_empty() => p.parse().ok()?,
        _ => default,
    };
    let path = path.split('#').next().unwrap_or("/");
    Some((host.to_string(), port, path.to_string()))
}

/// The camera's own name from ONVIF scopes (`onvif://www.onvif.org/name/…`, decoded): the
/// first one that is not a factory name ([`rynas_api_types::surveillance::is_factory_name`],
/// against the camera's `vendor` and `model`); empty when none.
pub(crate) fn name_scope<'a>(scopes: impl Iterator<Item = &'a str>, vendor: &str, model: &str) -> String {
    const PREFIX: &str = "onvif://www.onvif.org/name/";
    scopes
        .map(str::trim)
        .filter_map(|s| s.get(..PREFIX.len()).filter(|p| p.eq_ignore_ascii_case(PREFIX)).map(|_| percent_decode(&s[PREFIX.len()..])))
        .map(|n| n.trim().to_string())
        .find(|n| !rynas_api_types::surveillance::is_factory_name(n, vendor, model))
        .unwrap_or_default()
}

/// `%XX` and `+` decoded as go2rtc reads scope values (pkg/onvif/helpers.go `findScope`,
/// Go's `url.QueryUnescape`): `name/IPC%20Camera`, `name/IPC+Camera`.
fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let hex = |i: usize| b.get(i).and_then(|c| (*c as char).to_digit(16));
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%'
            && let (Some(h), Some(l)) = (hex(i + 1), hex(i + 2))
        {
            out.push((h * 16 + l) as u8);
            i += 3;
        } else if b[i] == b'+' {
            out.push(b' ');
            i += 1;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Adds a device, or merges it into the one with the same endpoint reference (without one:
/// the same address, port and path).
pub fn merge(found: &mut Vec<DiscoveredCamera>, c: DiscoveredCamera) {
    let same = |a: &DiscoveredCamera| {
        if !c.endpoint.is_empty() || !a.endpoint.is_empty() {
            a.endpoint == c.endpoint
        } else {
            a.host == c.host && a.onvif_port == c.onvif_port && a.onvif_path == c.onvif_path
        }
    };
    let room = found.len() < MAX_FOUND;
    match found.iter_mut().find(|a| same(a)) {
        Some(a) => {
            for x in c.xaddrs {
                if !a.xaddrs.contains(&x) && a.xaddrs.len() < MAX_XADDRS {
                    a.xaddrs.push(x);
                }
            }
            if a.name.is_empty() {
                a.name = c.name;
            }
            if a.hardware.is_empty() {
                a.hardware = c.hardware;
            }
            if a.onvif_port.is_none() {
                a.onvif_port = c.onvif_port;
                a.onvif_path = c.onvif_path;
            }
        }
        None if room => found.push(c),
        None => {}
    }
}

/// Marks configured cameras: `addrs[i]` are the addresses of `known[i]` (its host, or what its
/// name resolves to). Same address and ONVIF port; else a lone device at the address of a lone
/// camera (a camera whose ONVIF port was typed differently).
pub fn mark(found: &mut [DiscoveredCamera], known: &[Known], addrs: &[Vec<IpAddr>]) {
    let mut devices: HashMap<IpAddr, usize> = HashMap::new();
    for c in found.iter() {
        if let Ok(ip) = c.host.parse::<IpAddr>() {
            *devices.entry(ip).or_default() += 1;
        }
    }
    for c in found.iter_mut() {
        let Ok(ip) = c.host.parse::<IpAddr>() else { continue };
        let port = c.onvif_port.unwrap_or(80);
        let here: Vec<&Known> = known.iter().zip(addrs).filter(|(_, a)| a.contains(&ip)).map(|(k, _)| k).collect();
        c.camera_id = here
            .iter()
            .find(|k| k.onvif_port == port)
            .map(|k| k.id)
            .or_else(|| (here.len() == 1 && devices.get(&ip) == Some(&1)).then(|| here[0].id));
    }
}

/// The IPv4 addresses to probe by unicast: hosts, `host:port` (the port is dropped: probes go
/// to 3702), IPv4 networks of `/22` or smaller (their hosts) and host names, separated by
/// commas, semicolons or spaces; at most [`MAX_UNICAST`]. Also what was refused, one message
/// each.
pub async fn unicast_targets(spec: &str) -> (Vec<Ipv4Addr>, Vec<String>) {
    let (mut out, mut errors, mut seen) = (Vec::new(), Vec::new(), HashSet::new());
    'items: for item in spec.split(|c: char| c == ',' || c == ';' || c.is_whitespace()).filter(|s| !s.is_empty()).take(MAX_UNICAST) {
        let shown: String = item.chars().take(64).collect();
        let bare = match item.rsplit_once(':') {
            Some((h, p)) if !h.contains(':') && !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()) => h,
            _ => item,
        };
        let got: Result<Vec<Ipv4Addr>, String> = if let Some((net, prefix)) = bare.split_once('/') {
            network_hosts(net, prefix)
        } else if let Ok(ip) = bare.parse::<IpAddr>() {
            match ip {
                IpAddr::V4(a) => Ok(vec![a]),
                IpAddr::V6(_) => Err("IPv6 addresses are not probed".into()),
            }
        } else if host_name(bare) {
            let v: Vec<Ipv4Addr> = resolve(bare, Duration::from_secs(2))
                .await
                .into_iter()
                .filter_map(|a| match a {
                    IpAddr::V4(a) => Some(a),
                    IpAddr::V6(_) => None,
                })
                .collect();
            if v.is_empty() { Err("does not resolve to an IPv4 address".into()) } else { Ok(v) }
        } else {
            Err("not an address, a network or a host name".into())
        };
        match got {
            Ok(v) => {
                for a in v {
                    if out.len() >= MAX_UNICAST {
                        errors.push(format!("more than {MAX_UNICAST} addresses: the rest is not probed"));
                        break 'items;
                    }
                    if seen.insert(a) {
                        out.push(a);
                    }
                }
            }
            Err(e) => errors.push(format!("{shown}: {e}")),
        }
    }
    (out, errors)
}

/// The hosts of an IPv4 network (its network and broadcast addresses left out up to `/30`).
fn network_hosts(net: &str, prefix: &str) -> Result<Vec<Ipv4Addr>, String> {
    let ip: Ipv4Addr = net.parse().map_err(|_| "not an IPv4 network".to_string())?;
    let p: u32 = prefix.parse().map_err(|_| "not an IPv4 network".to_string())?;
    if p > 32 {
        return Err("not an IPv4 network".into());
    }
    if p < 22 {
        return Err(format!("networks larger than /22 ({MAX_UNICAST} addresses) are not swept"));
    }
    let base = u32::from(ip) & (u32::MAX << (32 - p));
    let size = 1u32 << (32 - p);
    let range = if p <= 30 { 1..size - 1 } else { 0..size };
    Ok(range.map(|i| Ipv4Addr::from(base + i)).collect())
}

/// A plausible DNS name (letters, digits, dots, dashes, underscores).
fn host_name(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 253
        && !s.starts_with(['-', '.'])
        && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-' || b == b'_')
}

/// What a host name resolves to, within `t` (nothing on failure).
async fn resolve(host: &str, t: Duration) -> Vec<IpAddr> {
    if !host_name(host) {
        return Vec::new();
    }
    match tokio::time::timeout(t, tokio::net::lookup_host((host, 0))).await {
        Ok(Ok(it)) => it.map(|a| a.ip()).collect(),
        _ => Vec::new(),
    }
}


#[cfg(test)]
mod tests {
    use std::io::{BufRead, BufReader};
    use std::process::{Child, Command, Stdio};

    use rynas_api_types::surveillance::DiscoveryRequest;

    use super::*;

    const FOSCAM: &[u8] = include_bytes!("../tests/fixtures/discovery/foscam.xml");
    const ABUS: &[u8] = include_bytes!("../tests/fixtures/discovery/abus.xml");
    const TWO: &[u8] = include_bytes!("../tests/fixtures/discovery/two-matches.xml");
    const NOT_WSD: &[u8] = include_bytes!("../tests/fixtures/discovery/not-wsd.txt");
    const PRINTER: &[u8] = include_bytes!("../tests/fixtures/discovery/printer.xml");

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    #[test]
    fn probe_is_well_formed() {
        let m = probe_message("urn:uuid:1234");
        assert!(m.contains("<w:MessageID>urn:uuid:1234</w:MessageID>"));
        assert!(m.contains("<d:Probe><d:Types/><d:Scopes/></d:Probe>") && m.contains("discovery/Probe"));
        let mut r = quick_xml::Reader::from_reader(m.as_bytes());
        loop {
            match r.read_event() {
                Ok(Event::Eof) => break,
                Ok(_) => {}
                Err(e) => panic!("{e}"),
            }
        }
        let u = new_uuid();
        assert_eq!(u.len(), 36);
        assert_eq!(&u[14..15], "4");
        assert_ne!(u, new_uuid());
    }

    #[test]
    fn foscam_answer() {
        let v = parse_probe_matches(FOSCAM, ip("192.0.2.21"));
        assert_eq!(v.len(), 1);
        let c = &v[0];
        assert_eq!(c.host, "192.0.2.21");
        assert_eq!((c.onvif_port, c.onvif_path.as_deref()), (Some(888), Some("/onvif/device_service")));
        assert_eq!((c.name.as_str(), c.hardware.as_str()), ("IPC Camera", "IPC-model"));
        assert_eq!(c.endpoint, "urn:uuid:00000000-0000-4000-8000-00000000f05c");
        assert_eq!(c.xaddrs, ["http://192.0.2.21:888/onvif/device_service"]);
        assert_eq!(c.camera_id, None);
    }

    #[test]
    fn abus_answer_picks_the_xaddr_of_the_answering_address() {
        let v = parse_probe_matches(ABUS, ip("192.0.2.23"));
        assert_eq!(v.len(), 1);
        assert_eq!(v[0].onvif_port, Some(8890));
        assert_eq!(v[0].xaddrs.len(), 2, "every XAddr kept as sent");
        assert_eq!((v[0].name.as_str(), v[0].hardware.as_str()), ("ABUS Cube", "TVIP11561"));
        // from another address (NAT): the first XAddr's port and path, the host stays the source
        let n = parse_probe_matches(ABUS, ip("198.51.100.4"));
        assert_eq!((n[0].host.as_str(), n[0].onvif_port), ("198.51.100.4", Some(8890)));
    }

    #[test]
    fn several_matches_entities_cdata_and_junk() {
        let v = parse_probe_matches(TWO, ip("192.0.2.30"));
        assert_eq!(v.len(), 2, "the match without XAddrs and endpoint is dropped");
        assert_eq!(v[0].name, "Gate&Garden");
        assert_eq!((v[0].onvif_port, v[0].onvif_path.as_deref()), (Some(8080), Some("/onvif/device_service?ch=1")));
        assert_eq!((v[1].onvif_port, v[1].onvif_path.as_deref()), (Some(443), Some("/onvif/device_service")));
        assert!(v.iter().all(|c| c.host == "192.0.2.30"));
        assert!(parse_probe_matches(NOT_WSD, ip("192.0.2.1")).is_empty());
        assert!(parse_probe_matches(PRINTER, ip("192.0.2.50")).is_empty(), "not ONVIF");
        let zero = br#"<s:Envelope xmlns:s="x" xmlns:d="y"><s:Body><d:ProbeMatches><d:ProbeMatch><d:Types>dn:NetworkVideoTransmitter</d:Types><d:XAddrs>http://0.0.0.0:8080/onvif/device_service</d:XAddrs></d:ProbeMatch></d:ProbeMatches></s:Body></s:Envelope>"#;
        let z = parse_probe_matches(zero, ip("192.0.2.40"));
        assert_eq!((z[0].host.as_str(), z[0].onvif_port), ("192.0.2.40", Some(8080)));
        assert!(parse_probe_matches(b"<a><ProbeMatch><XAddrs>http://x/", ip("192.0.2.1")).is_empty());
        assert!(parse_probe_matches(&[0xff, 0xfe, 0x00], ip("192.0.2.1")).is_empty());
    }

    #[test]
    fn xaddrs() {
        assert_eq!(split_xaddr("http://192.0.2.1/onvif/device_service"), Some(("192.0.2.1".into(), 80, "/onvif/device_service".into())));
        assert_eq!(split_xaddr("HTTPS://cam.lan"), Some(("cam.lan".into(), 443, "/".into())));
        assert_eq!(split_xaddr("http://[fe80::1%25eth0]:8000/a#b"), Some(("fe80::1%25eth0".into(), 8000, "/a".into())));
        assert_eq!(split_xaddr("http://u:p@192.0.2.1:81/x"), Some(("192.0.2.1".into(), 81, "/x".into())));
        assert_eq!(split_xaddr("soap.udp://192.0.2.1:3702"), None);
        assert_eq!(split_xaddr("http://:80/"), None);
        assert_eq!(split_xaddr("http://192.0.2.1:99999/"), None);
        assert_eq!(percent_decode("A%20B+C%2"), "A B C%2");
    }

    #[test]
    fn the_name_scope_without_factory_names() {
        let scopes = |s: &'static str| s.split_whitespace();
        let named = "onvif://www.onvif.org/type/video_encoder onvif://www.onvif.org/name/Front%20door onvif://www.onvif.org/hardware/FI9831W";
        assert_eq!(name_scope(scopes(named), "Foscam", "FI9831W"), "Front door");
        assert_eq!(name_scope(scopes("ONVIF://www.onvif.org/name/Back+yard"), "", ""), "Back yard");
        // factory names, the vendor and the model are no name; a later real one still counts
        for factory in ["name/IPCAM", "name/IPC-model", "name/HIKVISION", "name/TVIP11561", "name/Embedded%20Net%20DVR", "name/"] {
            let s = format!("onvif://www.onvif.org/{factory}");
            assert_eq!(name_scope(std::iter::once(s.as_str()), "HIKVISION", "TVIP11561"), "", "{factory}");
        }
        assert_eq!(name_scope(scopes("onvif://www.onvif.org/name/IPCam onvif://www.onvif.org/name/Porch"), "", ""), "Porch");
        assert_eq!(name_scope(scopes("onvif://www.onvif.org/hardware/X"), "", ""), "");
    }

    fn cam(host: &str, port: u16, endpoint: &str) -> DiscoveredCamera {
        DiscoveredCamera {
            host: host.into(),
            onvif_port: Some(port),
            onvif_path: Some("/onvif/device_service".into()),
            xaddrs: vec![format!("http://{host}:{port}/onvif/device_service")],
            endpoint: endpoint.into(),
            ..Default::default()
        }
    }

    #[test]
    fn duplicates_merge_by_endpoint() {
        let mut f = Vec::new();
        merge(&mut f, cam("192.0.2.1", 80, "urn:uuid:a"));
        let mut again = cam("192.0.2.1", 80, "urn:uuid:a");
        again.xaddrs = vec!["http://198.51.100.1/onvif/device_service".into()];
        again.name = "Door".into();
        merge(&mut f, again);
        merge(&mut f, cam("192.0.2.1", 8080, "urn:uuid:b"));
        merge(&mut f, cam("192.0.2.2", 80, ""));
        merge(&mut f, cam("192.0.2.2", 80, ""));
        assert_eq!(f.len(), 3);
        assert_eq!((f[0].xaddrs.len(), f[0].name.as_str()), (2, "Door"));
    }

    #[test]
    fn configured_cameras_are_marked() {
        let mut f = vec![cam("192.0.2.1", 888, "urn:uuid:a"), cam("192.0.2.1", 8890, "urn:uuid:b"), cam("192.0.2.5", 80, "urn:uuid:c"), cam("192.0.2.9", 80, "urn:uuid:d")];
        let known = [
            Known { id: 1, host: "192.0.2.1".into(), onvif_port: 888 },
            Known { id: 2, host: "cam-b.lan".into(), onvif_port: 8890 },
            // typed with its HTTP port: the lone device at that address is still it
            Known { id: 3, host: "192.0.2.5".into(), onvif_port: 8000 },
        ];
        let addrs = [vec![ip("192.0.2.1")], vec![ip("192.0.2.1")], vec![ip("192.0.2.5")]];
        mark(&mut f, &known, &addrs);
        let ids: Vec<_> = f.iter().map(|c| c.camera_id).collect();
        assert_eq!(ids, [Some(1), Some(2), Some(3), None]);
    }

    #[tokio::test]
    async fn unicast_target_lists() {
        let (v, e) = unicast_targets("192.0.2.0/30, 192.0.2.1:8000;192.0.2.7").await;
        assert_eq!(v, [Ipv4Addr::new(192, 0, 2, 1), Ipv4Addr::new(192, 0, 2, 2), Ipv4Addr::new(192, 0, 2, 7)]);
        assert!(e.is_empty(), "{e:?}");
        let (v, _) = unicast_targets("192.0.2.4/32 192.0.2.8/31").await;
        assert_eq!(v.len(), 3);
        let (v, _) = unicast_targets("10.0.0.0/22").await;
        assert_eq!(v.len(), 1022);
        let (v, e) = unicast_targets("10.0.0.0/16 ::1 bad!host 192.0.2.0/33").await;
        assert!(v.is_empty());
        assert_eq!(e.len(), 4, "{e:?}");
        assert!(e[0].contains("/22"));
        let (v, e) = unicast_targets("10.0.0.0/22 10.0.4.0/22").await;
        assert_eq!(v.len(), MAX_UNICAST);
        assert_eq!(e.len(), 1);
        let (v, _) = unicast_targets("localhost").await;
        assert!(v.contains(&Ipv4Addr::LOCALHOST));
    }

    #[test]
    fn cards() {
        let s = std::net::UdpSocket::bind("0.0.0.0:0").unwrap();
        let v = lan_interfaces(s.as_raw_fd()).unwrap();
        assert!(v.iter().all(|i| !i.addr.is_loopback()), "{v:?}");
        let ports = |b: &str| match b {
            "br-lan" => vec!["vnet0".to_string(), "enp3s0".into()],
            "br-1a2b" => vec!["veth12".to_string()],
            _ => Vec::new(),
        };
        let lan = |name| lan_card(name, ports);
        assert!(lan("eth0") && lan("br0") && lan("enp3s0") && lan("bond0") && lan("br-lan"));
        assert!(!lan("docker0") && !lan("br-1a2b") && !lan("br-empty") && !lan("tailscale0") && !lan("veth12"));
        assert_eq!(listen_time(0), Duration::from_millis(3000));
        assert_eq!(listen_time(60_000), Duration::from_millis(10_000));
    }

    // ---- against fakecam (tools/ui-audit/fakecam.py): skipped without python3

    struct Fakecam {
        child: Child,
        ports: Vec<(String, u16)>,
    }

    impl Fakecam {
        fn port(&self, name: &str) -> u16 {
            self.ports.iter().find(|p| p.0 == name).map(|p| p.1).unwrap()
        }
    }

    impl Drop for Fakecam {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    fn fakecam(args: &[&str]) -> Option<Fakecam> {
        let script = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tools/ui-audit/fakecam.py");
        let child = Command::new("python3")
            .arg("-I")
            .arg(script)
            .args(["--port", "0", "--bind", "127.0.0.1", "--cameras", "foscam,abus,onvif"])
            .args(args)
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;
        let mut fc = Fakecam { child, ports: Vec::new() };
        let out = fc.child.stdout.take()?;
        for line in BufReader::new(out).lines() {
            let line = line.ok()?;
            if let Some(rest) = line.strip_prefix("fakecam ") {
                let name = rest.split_whitespace().next()?.to_string();
                let port = rest.split("http://127.0.0.1:").nth(1)?.split('/').next()?.parse().ok()?;
                fc.ports.push((name, port));
            }
            if line.starts_with("credentials") {
                return Some(fc);
            }
        }
        None
    }

    fn free_udp_port() -> u16 {
        std::net::UdpSocket::bind("0.0.0.0:0").unwrap().local_addr().unwrap().port()
    }

    /// The fake camera (`tools/ui-audit/fakecam.py`) that announces this hardware scope.
    fn fake_kind(hardware: &str) -> &'static str {
        match hardware {
            "IPC-model" => "foscam",
            "TVIP11561" => "abus",
            _ => "onvif",
        }
    }

    #[tokio::test]
    async fn unicast_against_fakecam() {
        let wsd = free_udp_port();
        let Some(fc) = fakecam(&["--wsd", &wsd.to_string()]) else {
            eprintln!("skipped: fakecam did not start (python3?)");
            return;
        };
        let port = free_udp_port();
        let req = DiscoverRequest { request: DiscoveryRequest { host: Some("127.0.0.1".into()), timeout_ms: 800, ..Default::default() }, port };
        let opt = Options { unicast_port: wsd, interfaces: Some(Vec::new()), ..Default::default() };
        let known = [Known { id: 7, host: "localhost".into(), onvif_port: fc.port("abus") }];
        let r = discover_with(&req, &known, &opt).await;
        assert!(r.errors.is_empty(), "{:?}", r.errors);
        assert!(r.interfaces.is_empty());
        // the device names set on the fake cameras (name scope, percent-decoded); the Foscam,
        // like the real ones, announces none
        let mut names: Vec<&str> = r.cameras.iter().map(|c| c.name.as_str()).collect();
        names.sort_unstable();
        assert_eq!(names, ["", "Driveway", "Garden"], "{r:?}");
        for c in &r.cameras {
            assert_eq!((c.host.as_str(), c.via), ("127.0.0.1", DiscoveryVia::Unicast));
            assert_eq!(c.onvif_path.as_deref(), Some("/onvif/device_service"));
            assert_eq!(c.onvif_port, Some(fc.port(fake_kind(&c.hardware))));
            assert!(c.endpoint.starts_with("urn:uuid:") && !c.hardware.is_empty());
            assert_eq!(c.camera_id, (c.name == "Garden").then_some(7));
        }
        // the port is free again once the scan is over
        std::net::UdpSocket::bind(("0.0.0.0", port)).unwrap();
    }

    #[tokio::test]
    async fn multicast_against_fakecam() {
        let s = std::net::UdpSocket::bind("0.0.0.0:0").unwrap();
        if !lan_interfaces(s.as_raw_fd()).unwrap().iter().any(|i| lan_card(&i.name, bridge_ports)) {
            eprintln!("skipped: no multicast card");
            return;
        }
        let group = free_udp_port();
        let Some(fc) = fakecam(&["--wsd-multicast", &group.to_string()]) else {
            eprintln!("skipped: fakecam did not start (python3, or no multicast route)");
            return;
        };
        let req = DiscoverRequest { request: DiscoveryRequest { timeout_ms: 1000, ..Default::default() }, port: 0 };
        let opt = Options { multicast: SocketAddrV4::new(MULTICAST.0, group), ..Default::default() };
        let r = discover_with(&req, &[], &opt).await;
        assert!(!r.interfaces.is_empty(), "{r:?}");
        assert_eq!(r.cameras.len(), 3, "four sends, one device each: {r:?}");
        for c in &r.cameras {
            assert_eq!(c.via, DiscoveryVia::Multicast);
            assert_eq!(c.onvif_port, Some(fc.port(fake_kind(&c.hardware))));
        }
    }
}
