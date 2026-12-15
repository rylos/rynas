//! Live view (V3, `docs/surveillance/01-architecture.md` §9, `docs/surveillance/v3-work-packages.md`).
//!
//! A viewer takes a [`Lease`](crate::ingest::Lease) on the camera stream through [`watch`]:
//! the RTSP session is the one the recorder uses when that stream is recorded, else it starts
//! for the viewers and stops [`LIVE_LINGER`](crate::ingest::LIVE_LINGER) after the last one.
//! Nothing of the live view touches a disk.
//!
//! | File | Owner | What |
//! |---|---|---|
//! | this file | integrator | rights, leases, the fMP4 helpers both paths share |
//! | [`ws`] | package W | `GET cameras/{id}/live` (MSE over WebSocket) |
//! | [`hls`] | package H | `cameras/{id}/hls/{stream}/…` (LL-HLS) |

use std::sync::Arc;

use axum::http::StatusCode;
use rynas_api_types::error_codes;
use rynas_api_types::surveillance::{Camera, CameraRights, StreamRole, VideoCodec};
use rynas_mp4::fragment::{Sample, TrackRun, fragment_header};
use rynas_mp4::{Track, VideoConfig};

use crate::camera::rights;
use crate::ingest::Lease;
use crate::media::{Frame, VideoParams};
use crate::server::{Ctx, Fail};

pub mod hls;
pub mod ws;

/// The live view's own state (in [`Ctx::live`]).
#[derive(Default)]
pub struct Live {
    /// The LL-HLS muxers and their clients (package H).
    pub hls: hls::Hls,
}

impl std::fmt::Debug for Live {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Live").finish_non_exhaustive()
    }
}

/// The decoder configuration of a stream's parameters (H.264 / H.265 only).
pub fn video_config(p: &VideoParams) -> Result<VideoConfig, String> {
    match p.codec {
        VideoCodec::H264 => rynas_mp4::h264::AvcConfig::from_record(&p.record).map(VideoConfig::H264).map_err(|e| e.to_string()),
        VideoCodec::H265 => rynas_mp4::h265::HevcConfig::from_record(&p.record).map(VideoConfig::H265).map_err(|e| e.to_string()),
        other => Err(format!("{other:?} cannot be streamed")),
    }
}

/// The init segment (`ftyp`+`moov`, one video track with id 1, 90 kHz) of a stream's
/// parameters and its MIME type for MSE (`video/mp4; codecs="avc1.640028"`).
pub fn init_segment(p: &VideoParams) -> Result<(Vec<u8>, String), String> {
    let track = Track::video(1, video_config(p)?);
    let mime = rynas_mp4::mime_type(std::slice::from_ref(&track));
    let init = rynas_mp4::init_segment(&[track]).map_err(|e| e.to_string())?;
    Ok((init, mime))
}

/// One fragment (`moof`+`mdat`, track 1, sequence `seq`) of `frames`, each with its duration
/// in 90 kHz ticks; the first frame's decode time is `frames[0].time_90k − origin_90k`.
/// The sample bytes are copied once into the returned buffer (one WebSocket message or HLS
/// part).
pub fn fragment(seq: u32, origin_90k: u64, frames: &[(&Frame, u32)]) -> Result<Vec<u8>, String> {
    let Some((first, _)) = frames.first() else { return Err("no frames".into()) };
    let run = TrackRun {
        track_id: 1,
        base_decode_time: first.time_90k.saturating_sub(origin_90k),
        samples: frames.iter().map(|(f, d)| Sample { data: &f.data, duration: *d, keyframe: f.key, composition_offset: 0 }).collect(),
    };
    let h = fragment_header(seq, std::slice::from_ref(&run)).map_err(|e| e.to_string())?;
    let mut out = Vec::with_capacity(h.fragment_len() as usize);
    out.extend_from_slice(&h.bytes);
    for (f, _) in frames {
        out.extend_from_slice(&f.data);
    }
    Ok(out)
}

/// `user`'s rights on camera `id` and the camera, for a live request: 404 when it does not
/// exist or the user has no right on it, 403 without `live`. A disabled camera is returned
/// (the caller answers with [`LiveErrorCode::Disabled`](rynas_api_types::surveillance::LiveErrorCode)).
pub(crate) fn may_watch(ctx: &Ctx, user: &str, id: u64) -> Result<Camera, Fail> {
    let not_found = || Fail(StatusCode::NOT_FOUND, error_codes::NOT_FOUND, "no such camera".into());
    let entry = ctx.registry.get(id).ok_or_else(not_found)?;
    let r: CameraRights = rights::rights(&ctx.access, &ctx.registry.grants(), user, id);
    if !r.any() {
        return Err(not_found());
    }
    if !r.live {
        return Err(Fail(StatusCode::FORBIDDEN, error_codes::FORBIDDEN, "watching this camera needs the live right".into()));
    }
    Ok(entry.camera)
}

/// Whether `user` may still watch camera `id` (checked again while a viewer runs: rights
/// taken away, camera deleted).
pub fn still_allowed(ctx: &Ctx, user: &str, id: u64) -> bool {
    ctx.registry.contains(id) && rights::rights(&ctx.access, &ctx.registry.grants(), user, id).live
}

/// A viewer's hold on `camera`'s `role` stream (shared with the recorder and other viewers).
pub fn watch(ctx: &Ctx, camera: &Camera, role: StreamRole) -> Lease {
    ctx.pipeline.ingest.watch(camera, ctx.secrets.get(camera.id), role)
}

/// The camera's stream of that role as configured (`url_path` set), if any.
pub fn has_stream(camera: &Camera, role: StreamRole) -> bool {
    camera.streams.iter().any(|s| s.role == role && !s.url_path.is_empty())
}

/// The codec the camera said a stream has (probe), `Unknown` when not known yet.
pub fn configured_codec(camera: &Camera, role: StreamRole) -> VideoCodec {
    camera.streams.iter().find(|s| s.role == role).map(|s| s.codec).unwrap_or_default()
}

/// The pipeline's shared state, for the paths' tests.
pub fn ingest(ctx: &Ctx) -> &Arc<crate::ingest::Ingest> {
    &ctx.pipeline.ingest
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ingest::tests::frame;
    use bytes::Bytes;

    fn h264_params() -> Arc<VideoParams> {
        // a 64x64 H.264 baseline SPS and its PPS (x264 output, as in ingest::rtsp's tests)
        let sps = vec![0x67, 0x42, 0xc0, 0x0a, 0xd9, 0x04, 0x26, 0xc0, 0x44, 0x00, 0x00, 0x03, 0x00, 0x04, 0x00, 0x00, 0x03, 0x00, 0xc8, 0x3c, 0x48, 0x99, 0x20];
        let pps = vec![0x68, 0xcb, 0x83, 0xcb, 0x20];
        let cfg = rynas_mp4::h264::AvcConfig::new(vec![sps], vec![pps]).unwrap();
        let rfc6381 = cfg.codec_string();
        Arc::new(VideoParams { codec: VideoCodec::H264, record: Bytes::from(cfg.record()), width: 1280, height: 720, rfc6381 })
    }

    #[test]
    fn init_and_fragments_read_back() {
        let p = h264_params();
        let (init, mime) = init_segment(&p).unwrap();
        assert!(mime.starts_with("video/mp4; codecs=\"avc1.42c00a"), "{mime}");
        assert_eq!(&init[4..8], b"ftyp");
        let f0 = frame(&p, 90_000, 0, 50);
        let f1 = frame(&p, 90_000, 1, 50);
        let one = fragment(1, 90_000, &[(&f0, 3600)]).unwrap();
        assert_eq!(&one[4..8], b"moof");
        assert!(one.len() > 1000 && one.ends_with(&f0.data));
        let two = fragment(2, 90_000, &[(&f0, 3600), (&f1, 3600)]).unwrap();
        assert!(two.len() > one.len() + f1.data.len() && two.ends_with(&f1.data));
        let mut file = init.clone();
        file.extend_from_slice(&one);
        let idx = rynas_mp4::reader::scan(&mut std::io::Cursor::new(&file)).unwrap();
        assert_eq!(idx.valid_len, file.len() as u64);
    }
}
