//! `POST internal/discover` (rynasd, root only): WS-Discovery from the UDP port rynasd opened in
//! the firewall for the replies.
//!
//! **Owner: work package A.**
//!
//! Todo (A): call `crate::discovery::discover` with the registry's (id, host) pairs; timeout
//! clamped to `MAX_TIMEOUT_MS`.

use axum::extract::State;
use axum::routing::post;
use axum::{Json, Router};
use rynas_api_types::surveillance::DiscoveryResult;
use rynas_api_types::surveillance::internal::{DiscoverRequest, INTERNAL_DISCOVER};

use super::not_yet;
use crate::server::{Ctx, Fail};

async fn discover(State(_ctx): State<Ctx>, Json(_r): Json<DiscoverRequest>) -> Result<Json<DiscoveryResult>, Fail> {
    Err(not_yet("discovery"))
}

pub(crate) fn routes() -> Router<Ctx> {
    Router::new().route(INTERNAL_DISCOVER, post(discover))
}
