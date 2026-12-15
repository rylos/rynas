//! Recorded footage by time (V4, package P of `docs/surveillance/v4-work-packages.md`): key
//! frames, thumbnails, the playback WebSocket, `view.mp4`, HLS VOD, exports. Reads the
//! recordings; writes only index rows (audit, export records), never a recording file.
//!
//! | File | What |
//! |---|---|
//! | [`footage`] | the rows of a range and their fragments at absolute times |
//! | [`remux`] | stored fragments rebuilt: video only, own decode times and sequence |
//! | [`plan`] | `view.mp4` plans, `Range`, ETag |
//! | [`ws`] | `cameras/{id}/play` (MSE over WebSocket) |
//! | [`thumbs`] | `cameras/{id}/keyframes`, `keyframe`, `thumb.jpg` |
//! | [`view`] | `view.mp4`, `cameras/{id}/vod.m3u8`, `cameras/{id}/rec/{rec}.mp4` |
//! | [`exports`] | `exports…` |
//!
//! Rights (D-SV-PERM): `playback` for everything that shows footage, `export` for downloads
//! and exports; a camera without any right answers 404, with a right but not this one 403.
//! Nothing runs while nobody watches: no timer, no task; thumbnails and plans are kept in
//! RAM only.


use axum::Router;
use axum::http::{StatusCode, Uri};
use rynas_api_types::error_codes;
use rynas_api_types::surveillance::{AuditAction, Camera, CameraRights};

use crate::camera::rights;
use crate::drivers::now_ms;
use crate::server::{Ctx, Fail, with_db};

pub mod exports;
pub mod footage;
pub mod plan;
pub mod remux;
pub mod thumbs;
pub mod view;
pub mod ws;

#[cfg(test)]
pub(crate) mod fixture;

/// Playback's state (in `Ctx::playback`): RAM caches only.
pub struct Playback {
    /// `view.mp4` and export plans, by ETag.
    pub plans: plan::Plans,
    /// Thumbnails (JPEG), at most [`thumbs::CACHE_BYTES`].
    pub thumbs: thumbs::Cache,
    /// ffmpeg runs at once.
    pub thumb_slots: tokio::sync::Semaphore,
}

impl Default for Playback {
    fn default() -> Self {
        Self { plans: plan::Plans::default(), thumbs: thumbs::Cache::default(), thumb_slots: tokio::sync::Semaphore::new(thumbs::FFMPEG_MAX) }
    }
}

impl std::fmt::Debug for Playback {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Playback").finish_non_exhaustive()
    }
}

/// The routes of this module (merged by `api::routes`).
pub(crate) fn routes() -> Router<Ctx> {
    Router::new().merge(ws::routes()).merge(thumbs::routes()).merge(view::routes()).merge(exports::routes())
}

// --- shared helpers -----------------------------------------------------------------------------

/// A query value (raw, not percent-decoded: the keys here take numbers and short words).
pub(crate) fn query(uri: &Uri, key: &str) -> Option<String> {
    uri.query()?.split('&').filter_map(|kv| kv.split_once('=')).find(|(k, _)| *k == key).map(|(_, v)| v.to_string())
}

pub(crate) fn query_u64(uri: &Uri, key: &str) -> Option<u64> {
    query(uri, key)?.parse().ok()
}

pub(crate) fn not_found(what: &str) -> Fail {
    Fail(StatusCode::NOT_FOUND, error_codes::NOT_FOUND, format!("no such {what}"))
}

pub(crate) fn bad_request(m: &str) -> Fail {
    Fail(StatusCode::BAD_REQUEST, error_codes::BAD_REQUEST, m.into())
}

pub(crate) fn internal(what: &str, e: String) -> Fail {
    tracing::warn!("playback: {what}: {e}");
    Fail(StatusCode::INTERNAL_SERVER_ERROR, error_codes::INTERNAL, format!("{what} could not be read"))
}

/// `user`'s rights on camera `id` and the camera: 404 when it does not exist or the user has
/// no right on it.
pub(crate) fn rights_on(ctx: &Ctx, user: &str, id: u64) -> Result<(Camera, CameraRights), Fail> {
    let r = rights::rights(&ctx.access, &ctx.registry.grants(), user, id);
    let camera = match ctx.registry.get(id) {
        Some(e) => e.camera,
        // a removed camera kept for its recordings: playback and export only
        None => {
            let name = ctx.registry.removed(id).ok_or_else(|| not_found("camera"))?;
            let r = CameraRights { live: false, ptz: false, alerts: false, ..r };
            return if r.any() { Ok((Camera { id, name, ..Default::default() }, r)) } else { Err(not_found("camera")) };
        }
    };
    if r.any() { Ok((camera, r)) } else { Err(not_found("camera")) }
}

/// The camera when `user` may play its recordings back (404 / 403).
pub(crate) fn may_play(ctx: &Ctx, user: &str, id: u64) -> Result<Camera, Fail> {
    let (c, r) = rights_on(ctx, user, id)?;
    if r.playback { Ok(c) } else { Err(Fail(StatusCode::FORBIDDEN, error_codes::FORBIDDEN, "playing recordings back needs the playback right".into())) }
}

/// The camera when `user` may download its recordings (404 / 403).
pub(crate) fn may_export(ctx: &Ctx, user: &str, id: u64) -> Result<Camera, Fail> {
    let (c, r) = rights_on(ctx, user, id)?;
    if r.export { Ok(c) } else { Err(Fail(StatusCode::FORBIDDEN, error_codes::FORBIDDEN, "downloading recordings needs the export right".into())) }
}

/// Whether `user` may still play camera `id` back (checked again while a socket is open).
pub(crate) fn still_playing(ctx: &Ctx, user: &str, id: u64) -> bool {
    ctx.registry.playable(id) && rights::rights(&ctx.access, &ctx.registry.grants(), user, id).playback
}

/// Every recordings folder's root (409 when none is set): a camera's recordings may be in
/// several (it was moved to another folder).
pub(crate) fn root(ctx: &Ctx) -> Result<footage::Roots, Fail> {
    let r = ctx.pipeline.storage.roots();
    if r.is_empty() { Err(Fail(StatusCode::CONFLICT, error_codes::CONFLICT, "no recordings folder".into())) } else { Ok(r) }
}

/// One audit entry, written off the request's path (errors only logged).
pub(crate) fn audit(ctx: &Ctx, user: &str, action: AuditAction, camera: Option<u64>, from_ms: Option<u64>, to_ms: Option<u64>, detail: String) {
    let (ctx, user) = (ctx.clone(), user.to_string());
    tokio::spawn(async move {
        let r = with_db(&ctx, move |c| crate::audit::record(c, now_ms(), &user, action, camera, from_ms, to_ms, &detail)).await;
        if let Err(e) = r {
            tracing::debug!("audit not written: {}", e.2);
        }
    });
}

/// A `view` entry, thinned by `Ctx::views`.
pub(crate) fn audit_view(ctx: &Ctx, user: &str, camera: u64, from_ms: u64, to_ms: Option<u64>, detail: &str) {
    if ctx.views.due(user, camera, now_ms()) {
        audit(ctx, user, AuditAction::View, Some(camera), Some(from_ms), to_ms, detail.to_string());
    }
}

/// The rows of `camera` covering `[from_ms, to_ms)` (open rows rescanned), read on a
/// blocking thread.
pub(crate) async fn rows_range(ctx: &Ctx, root: footage::Roots, camera: u64, from_ms: u64, to_ms: u64, limit: usize) -> Result<Vec<footage::FileRow>, Fail> {
    let mut rows = with_db(ctx, move |c| footage::rows_from(c, camera, from_ms.saturating_mul(90), to_ms.saturating_mul(90), limit)).await?;
    if rows.iter().any(|r| r.open) {
        rows = tokio::task::spawn_blocking(move || {
            footage::refresh_open(&root, &mut rows);
            rows
        })
        .await
        .map_err(|e| internal("the recordings", e.to_string()))?;
    }
    Ok(rows)
}
