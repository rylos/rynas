//! Cameras: CRUD, status and health, probe, setup checks, snapshot, walk test
//! (`docs/surveillance/01-architecture.md` "V1 API"). Every handler takes the user from
//! `x-rynas-user` and checks the rights with `crate::camera::rights` (administrators all; a
//! camera the user has no right on answers 404, as if it did not exist).
//!
//! **Owner: work package F.**
//!
//! Todo (F): the handlers; index work through `crate::server::with_db` (blocking pool);
//! registry and supervisor kept in step; `Activity::set_enabled` after enable/disable/delete.

use axum::extract::{Path, State};
use axum::http::HeaderMap;
use axum::response::Response;
use axum::routing::{get, post};
use axum::{Json, Router};
use rynas_api_types::surveillance::{Camera, CameraCreated, CameraHealth, CameraInput, CameraList, HealthList, ProbeResult, SetupChecks, WalkTest, WalkTestStart};

use super::{not_yet, path};
use crate::server::{Ctx, Fail, user_of};

/// `GET cameras`: the cameras the user has any right on, with those rights and the health
/// colour.
async fn list(State(_ctx): State<Ctx>, h: HeaderMap) -> Result<Json<CameraList>, Fail> {
    user_of(&h)?;
    Err(not_yet("the camera list"))
}

/// `POST cameras` (administrators).
async fn create(State(_ctx): State<Ctx>, h: HeaderMap, Json(_input): Json<CameraInput>) -> Result<Json<CameraCreated>, Fail> {
    user_of(&h)?;
    Err(not_yet("adding cameras"))
}

/// `GET cameras/{id}` (any right).
async fn get_one(State(_ctx): State<Ctx>, h: HeaderMap, Path(_id): Path<u64>) -> Result<Json<Camera>, Fail> {
    user_of(&h)?;
    Err(not_yet("cameras"))
}

/// `PUT cameras/{id}` (`manage`).
async fn update(State(_ctx): State<Ctx>, h: HeaderMap, Path(_id): Path<u64>, Json(_input): Json<CameraInput>) -> Result<Json<Camera>, Fail> {
    user_of(&h)?;
    Err(not_yet("editing cameras"))
}

/// `DELETE cameras/{id}` (administrators): the camera, its settings, events and index rows;
/// recordings follow retention (V2). rynasd drops its credentials at the next delivery
/// (`SecretsAck::unknown`).
async fn delete(State(_ctx): State<Ctx>, h: HeaderMap, Path(_id): Path<u64>) -> Result<Response, Fail> {
    user_of(&h)?;
    Err(not_yet("deleting cameras"))
}

/// `GET cameras/{id}/status` (any right).
async fn status(State(_ctx): State<Ctx>, h: HeaderMap, Path(_id): Path<u64>) -> Result<Json<CameraHealth>, Fail> {
    user_of(&h)?;
    Err(not_yet("camera status"))
}

/// `GET status/cameras`: the health of every camera the user may see.
async fn status_all(State(_ctx): State<Ctx>, h: HeaderMap) -> Result<Json<HealthList>, Fail> {
    user_of(&h)?;
    Err(not_yet("camera status"))
}

/// `POST cameras/{id}/probe` (`manage`): reads the camera again with its stored credentials.
async fn probe(State(_ctx): State<Ctx>, h: HeaderMap, Path(_id): Path<u64>) -> Result<Json<ProbeResult>, Fail> {
    user_of(&h)?;
    Err(not_yet("camera probes"))
}

/// `GET cameras/{id}/checks` (`manage`): the read-only setup checks.
async fn checks(State(_ctx): State<Ctx>, h: HeaderMap, Path(_id): Path<u64>) -> Result<Json<SetupChecks>, Fail> {
    user_of(&h)?;
    Err(not_yet("setup checks"))
}

/// `GET cameras/{id}/snapshot.jpg` (`live`): the camera's snapshot, `image/jpeg`, not cached.
async fn snapshot(State(_ctx): State<Ctx>, h: HeaderMap, Path(_id): Path<u64>) -> Result<Response, Fail> {
    user_of(&h)?;
    Err(not_yet("snapshots"))
}

/// `POST cameras/{id}/walk-test` (`manage`): starts listening; answers the empty test.
async fn walk_start(State(_ctx): State<Ctx>, h: HeaderMap, Path(_id): Path<u64>, Json(_body): Json<WalkTestStart>) -> Result<Json<WalkTest>, Fail> {
    user_of(&h)?;
    Err(not_yet("the walk test"))
}

/// `GET cameras/{id}/walk-test` (`manage`): the events seen so far.
async fn walk_get(State(_ctx): State<Ctx>, h: HeaderMap, Path(_id): Path<u64>) -> Result<Json<WalkTest>, Fail> {
    user_of(&h)?;
    Err(not_yet("the walk test"))
}

/// `DELETE cameras/{id}/walk-test` (`manage`): stops it (the events stay readable).
async fn walk_stop(State(_ctx): State<Ctx>, h: HeaderMap, Path(_id): Path<u64>) -> Result<Json<WalkTest>, Fail> {
    user_of(&h)?;
    Err(not_yet("the walk test"))
}

pub(crate) fn routes() -> Router<Ctx> {
    Router::new()
        .route(&path("cameras"), get(list).post(create))
        .route(&path("cameras/{id}"), get(get_one).put(update).delete(delete))
        .route(&path("cameras/{id}/status"), get(status))
        .route(&path("status/cameras"), get(status_all))
        .route(&path("cameras/{id}/probe"), post(probe))
        .route(&path("cameras/{id}/checks"), get(checks))
        .route(&path("cameras/{id}/snapshot.jpg"), get(snapshot))
        .route(&path("cameras/{id}/walk-test"), get(walk_get).post(walk_start).delete(walk_stop))
}
