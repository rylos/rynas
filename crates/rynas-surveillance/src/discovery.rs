//! WS-Discovery (ONVIF): a multicast Probe (`239.255.255.250:3702`, `dn:NetworkVideoTransmitter`)
//! on the LAN interfaces and, for a host the user typed, a unicast Probe to its UDP 3702, both
//! from the UDP port rynasd opened replies to (the rynas firewall drops unicast replies to a
//! multicast probe otherwise; `docs/surveillance/research/cameras-and-events.md` §1.4). Replies
//! (`ProbeMatches`) give XAddrs, scopes and the endpoint reference; only path and port of the
//! XAddr are used, the host is the reply's source address (D-SV-CAMHOST).
//!
//! Called only by rynasd (`POST internal/discover`, root), never on a timer.
//!
//! **Owner: work package A** (with `crate::api::discovery` and rynasd's
//! `surveillance_plugin/discovery.rs`).
//!
//! Todo (A): [`discover`], [`probe_message`], [`parse_probe_matches`] (quick-xml, local names,
//! several matches per reply, duplicates by endpoint merged), cameras already configured marked
//! with their id; tests on captured replies and against fakecam's unicast responder.

use rynas_api_types::surveillance::internal::DiscoverRequest;
use rynas_api_types::surveillance::{DiscoveredCamera, DiscoveryResult};

/// The multicast group and port of WS-Discovery.
pub const MULTICAST: (std::net::Ipv4Addr, u16) = (std::net::Ipv4Addr::new(239, 255, 255, 250), 3702);
/// Default and largest listening time.
pub const DEFAULT_TIMEOUT_MS: u32 = 3000;
pub const MAX_TIMEOUT_MS: u32 = 10_000;

/// Runs a discovery. `known`: configured cameras (id, host) to mark. Todo (A).
pub async fn discover(req: &DiscoverRequest, known: &[(u64, String)]) -> DiscoveryResult {
    let _ = (req, known);
    DiscoveryResult { errors: vec!["discovery is not available yet".into()], ..Default::default() }
}

/// The SOAP Probe envelope with `message_id` (`urn:uuid:…`). Todo (A).
pub fn probe_message(message_id: &str) -> String {
    let _ = message_id;
    String::new()
}

/// The devices of one `ProbeMatches` reply received from `from`. Todo (A).
pub fn parse_probe_matches(xml: &[u8], from: std::net::IpAddr) -> Vec<DiscoveredCamera> {
    let _ = (xml, from);
    Vec::new()
}
