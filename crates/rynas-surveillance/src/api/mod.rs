//! The V1 API on the plugin socket (`docs/surveillance/01-architecture.md` "V1 API"), one file
//! per work package so they never edit the same file:
//!
//! | File | Owner | Routes |
//! |---|---|---|
//! | [`cameras`] | F | cameras CRUD, status, probe, checks, snapshot, walk test |
//! | [`settings`] | F | global settings, permissions |
//! | [`internal`] | E | `internal/sync`, `internal/secrets`, `internal/probe` (root only) |
//! | [`discovery`] | A | `internal/discover` (root only) |
//!
//! This file (shared helpers, the merge) is the integrator's: packages do not edit it.

use axum::Router;
use axum::extract::connect_info::ConnectInfo;
use axum::extract::Request;
use axum::http::StatusCode;
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use rynas_api_types::error_codes;
use rynas_api_types::surveillance::PLUGIN_ID;

use crate::server::{Ctx, Fail, Peer};

pub mod cameras;
pub mod discovery;
pub mod internal;
pub mod recordings;
pub mod settings;

/// `/v1/plugins/surveillance/<rest>`.
pub(crate) fn path(rest: &str) -> String {
    format!("/v1/plugins/{PLUGIN_ID}/{rest}")
}


/// Refuses a route to anyone but root (rynas-web forwards users with its own uid, so a user can
/// never reach the internal routes through it).
async fn root_only(req: Request, next: Next) -> Response {
    if req.extensions().get::<ConnectInfo<Peer>>().is_some_and(|p| internal::trusted(p.0.uid)) {
        next.run(req).await
    } else {
        Fail(StatusCode::FORBIDDEN, error_codes::FORBIDDEN, "internal route".into()).into_response()
    }
}

/// Every V1 route.
pub(crate) fn routes() -> Router<Ctx> {
    let internal = Router::new()
        .merge(internal::routes())
        .merge(discovery::routes())
        // V5: the alerts feed, the MQTT password
        .merge(crate::alerts::internal_routes())
        .merge(crate::mqtt::internal_routes())
        .route_layer(middleware::from_fn(root_only));
    Router::new()
        .merge(cameras::routes())
        .merge(settings::routes())
        .merge(recordings::routes())
        // V3: live view
        .merge(crate::live::ws::routes())
        .merge(crate::live::hls::routes())
        // V4: timeline and playback
        .merge(crate::timeline::routes())
        .merge(crate::playback::routes())
        // V5: alerts, MQTT, webhooks
        .merge(crate::alerts::routes())
        .merge(crate::mqtt::routes())
        .merge(crate::hooks::routes())
        .merge(internal)
}
