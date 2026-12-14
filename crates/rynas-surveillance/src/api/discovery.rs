//! `POST internal/discover` (rynasd, root only): WS-Discovery from the UDP port rynasd opened in
//! the firewall for the replies.
//!
//! **Owner: work package A.**
//!
//! The scan runs here (the plugin's sandbox allows multicast sends; see `crate::discovery`) from
//! the port in the request; the listening time is clamped to `MAX_TIMEOUT_MS`. Configured
//! cameras (the registry's address and ONVIF port) come back with their id.

use axum::extract::State;
use axum::routing::post;
use axum::{Json, Router};
use rynas_api_types::surveillance::DiscoveryResult;
use rynas_api_types::surveillance::internal::{DiscoverRequest, INTERNAL_DISCOVER};

use crate::camera::Registry;
use crate::discovery::Known;
use crate::server::Ctx;

/// The configured cameras as discovery compares them.
pub(crate) fn known(registry: &Registry) -> Vec<Known> {
    registry
        .list()
        .into_iter()
        .map(|e| {
            let a = e.camera.address;
            Known { id: e.camera.id, onvif_port: a.onvif_port.unwrap_or(a.http_port), host: a.host }
        })
        .collect()
}

async fn discover(State(ctx): State<Ctx>, Json(r): Json<DiscoverRequest>) -> Json<DiscoveryResult> {
    let known = known(&ctx.registry);
    Json(crate::discovery::discover(&r, &known).await)
}

pub(crate) fn routes() -> Router<Ctx> {
    Router::new().route(INTERNAL_DISCOVER, post(discover))
}

#[cfg(test)]
mod tests {
    use rynas_api_types::surveillance::{Camera, CameraAddress};

    use super::*;
    use crate::camera::Entry;

    #[test]
    fn registry_to_known() {
        let r = Registry::default();
        let cam = |id, host: &str, http_port, onvif_port| Entry {
            camera: Camera { id, address: CameraAddress { host: host.into(), http_port, onvif_port, ..Default::default() }, ..Default::default() },
            ..Default::default()
        };
        r.put(cam(1, "192.0.2.21", 8887, Some(888)));
        r.put(cam(2, "abus.lan", 8890, None));
        assert_eq!(
            known(&r),
            [Known { id: 1, host: "192.0.2.21".into(), onvif_port: 888 }, Known { id: 2, host: "abus.lan".into(), onvif_port: 8890 }]
        );
    }
}
