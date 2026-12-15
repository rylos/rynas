//! Live LL-HLS (package H, `docs/surveillance/v3-work-packages.md` "LL-HLS"):
//! `cameras/{id}/hls/{stream}/…` (right `live`).
//!
//! | File | What |
//! |---|---|
//! | [`muxer`] | the segmenter: frames → init segments, parts, segments, the media playlist |
//! | [`registry`] | one muxer per (camera, role) while somebody fetches, the users' leases |
//! | [`serve`] | the route: rights, file names, blocking requests, status codes |
//!
//! Idle = no work: without a request for [`registry::IDLE`] there is no muxer, no task and no
//! timer; nothing is written to disk.

use axum::Router;

use crate::server::Ctx;

pub mod muxer;
pub mod registry;
pub mod serve;

/// The LL-HLS muxers of the streams being watched and their clients.
#[derive(Default)]
pub struct Hls {
    pub muxers: registry::Muxers,
}

/// The LL-HLS routes.
pub(crate) fn routes() -> Router<Ctx> {
    serve::routes()
}
