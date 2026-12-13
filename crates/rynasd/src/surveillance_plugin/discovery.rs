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
//! Todo (A): everything above.
//!
//! [`DiscoverRequest`]: rynas_api_types::surveillance::internal::DiscoverRequest
//! [`DiscoveryResult`]: rynas_api_types::surveillance::DiscoveryResult

use axum::http::HeaderMap;
use axum::routing::post;
use axum::{Json, Router};
use rynas_api_types::surveillance::{DiscoveryRequest, DiscoveryResult};

use crate::ops::Res;

/// `POST /v1/surveillance/discovery` (administrators).
async fn discovery_post(hd: HeaderMap, Json(_body): Json<DiscoveryRequest>) -> Res<Json<DiscoveryResult>> {
    crate::ops::user(&hd)?;
    Err(super::not_yet("camera discovery"))
}

pub fn router() -> Router {
    Router::new().route("/v1/surveillance/discovery", post(discovery_post))
}
