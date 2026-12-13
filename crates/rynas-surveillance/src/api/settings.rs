//! Global settings (D-SV-FLEX defaults; per-camera overrides travel with the camera) and the
//! permission table (D-SV-PERM).
//!
//! **Owner: work package F.**
//!
//! Todo (F): `GET settings` for administrators and users with `manage` on any camera, `PUT`
//! administrators only (values checked: `pre_s` ≤ `MAX_PRE_S`, `max_clip_s` ≥ 10, …);
//! `GET`/`PUT permissions` administrators only, names checked against the access list (unknown
//! users and groups refused), the whole table replaced in one transaction.

use axum::extract::State;
use axum::http::HeaderMap;
use axum::routing::get;
use axum::{Json, Router};
use rynas_api_types::surveillance::{Permissions, Settings};

use super::{not_yet, path};
use crate::server::{Ctx, Fail, user_of};

async fn settings_get(State(_ctx): State<Ctx>, h: HeaderMap) -> Result<Json<Settings>, Fail> {
    user_of(&h)?;
    Err(not_yet("settings"))
}

async fn settings_put(State(_ctx): State<Ctx>, h: HeaderMap, Json(_s): Json<Settings>) -> Result<Json<Settings>, Fail> {
    user_of(&h)?;
    Err(not_yet("settings"))
}

async fn permissions_get(State(_ctx): State<Ctx>, h: HeaderMap) -> Result<Json<Permissions>, Fail> {
    user_of(&h)?;
    Err(not_yet("permissions"))
}

async fn permissions_put(State(_ctx): State<Ctx>, h: HeaderMap, Json(_p): Json<Permissions>) -> Result<Json<Permissions>, Fail> {
    user_of(&h)?;
    Err(not_yet("permissions"))
}

pub(crate) fn routes() -> Router<Ctx> {
    Router::new().route(&path("settings"), get(settings_get).put(settings_put)).route(&path("permissions"), get(permissions_get).put(permissions_put))
}
