//! rynasd's routes on the plugin socket (root only, the layer in `super::routes`): access list
//! sync, credentials delivery, probe with credentials (test before save).
//!
//! **Owner: work package E.**
//!
//! Todo (E): `internal/sync` → `crate::access::AccessList::reload`, 202; `internal/secrets` →
//! `crate::secrets::SecretStore::apply` with the registry as `known`, then restart the changed
//! cameras' sources (`crate::camera::supervisor`), answer `SecretsAck`; `internal/probe` →
//! `crate::probe::probe` with the body's credentials (dropped after the call, never logged).

use axum::extract::State;
use axum::http::StatusCode;
use axum::routing::post;
use axum::{Json, Router};
use rynas_api_types::surveillance::ProbeResult;
use rynas_api_types::surveillance::internal::{INTERNAL_PROBE, INTERNAL_SECRETS, INTERNAL_SYNC, ProbeRequest, SecretsAck, SecretsDelivery};

use super::not_yet;
use crate::server::{Ctx, Fail};

async fn sync(State(_ctx): State<Ctx>) -> Result<StatusCode, Fail> {
    Err(not_yet("the access list"))
}

async fn secrets(State(_ctx): State<Ctx>, Json(_d): Json<SecretsDelivery>) -> Result<Json<SecretsAck>, Fail> {
    Err(not_yet("credentials delivery"))
}

async fn probe(State(_ctx): State<Ctx>, Json(_r): Json<ProbeRequest>) -> Result<Json<ProbeResult>, Fail> {
    Err(not_yet("camera probes"))
}

pub(crate) fn routes() -> Router<Ctx> {
    Router::new().route(INTERNAL_SYNC, post(sync)).route(INTERNAL_SECRETS, post(secrets)).route(INTERNAL_PROBE, post(probe))
}
