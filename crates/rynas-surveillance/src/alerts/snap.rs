//! Snapshots of a camera now: the camera's own picture through its control driver (at most
//! [`CAMERA_WAIT`]), else the newest key frame of the recorded stream's prebuffer through
//! ffmpeg (at most [`PREBUFFER_WAIT`]). One taking at a time per camera, its result shared
//! for [`CACHE_FOR`].

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rynas_api_types::surveillance::{CameraDriver, StreamRole};

use crate::camera::supervisor::target_of;
use crate::server::Ctx;

pub const CAMERA_WAIT: Duration = Duration::from_millis(1500);
pub const PREBUFFER_WAIT: Duration = Duration::from_millis(1000);
pub const CACHE_FOR: Duration = Duration::from_secs(5);
/// Width of a prebuffer snapshot.
const WIDTH: u32 = 1280;

type Taken = Option<(Instant, Option<Arc<Vec<u8>>>)>;

/// Per camera: the last snapshot taken and when (the async lock makes callers wait for one
/// taking instead of starting their own).
#[derive(Debug, Default)]
pub struct Snaps(Mutex<HashMap<u64, Arc<tokio::sync::Mutex<Taken>>>>);

impl Snaps {
    pub async fn get(&self, ctx: &Ctx, camera: u64) -> Option<Arc<Vec<u8>>> {
        let cell = self.0.lock().unwrap_or_else(|e| e.into_inner()).entry(camera).or_default().clone();
        let mut g = cell.lock().await;
        if let Some((at, v)) = &*g
            && at.elapsed() < CACHE_FOR
        {
            return v.clone();
        }
        let v = take(ctx, camera).await.map(Arc::new);
        *g = Some((Instant::now(), v.clone()));
        v
    }
}

async fn take(ctx: &Ctx, camera: u64) -> Option<Vec<u8>> {
    let e = ctx.registry.get(camera)?;
    if e.camera.control != CameraDriver::None
        && let Some(p) = ctx.supervisor.probes().into_iter().find(|p| p.driver() == e.camera.control)
    {
        let target = target_of(&e.camera, ctx.secrets.get(camera));
        match tokio::time::timeout(CAMERA_WAIT, p.snapshot(&ctx.http, &target)).await {
            Ok(Ok(jpeg)) if jpeg.starts_with(&[0xff, 0xd8]) => return Some(jpeg),
            Ok(Ok(_)) => tracing::debug!("camera {camera}: the snapshot is not a JPEG"),
            Ok(Err(err)) => tracing::debug!("camera {camera}: snapshot: {err}"),
            Err(_) => tracing::debug!("camera {camera}: snapshot: no answer within {} ms", CAMERA_WAIT.as_millis()),
        }
    }
    let roles = [e.camera.effective.record_stream, StreamRole::Main, StreamRole::Sub];
    let mp4 = roles.iter().find_map(|r| ctx.pipeline.ingest.hub(camera, *r).and_then(|h| prebuffer_mp4(&h)))?;
    let job = tokio::task::spawn_blocking(move || crate::playback::thumbs::jpeg(mp4, WIDTH));
    match tokio::time::timeout(PREBUFFER_WAIT, job).await {
        Ok(Ok(Ok(Some(j)))) => Some(j),
        Ok(Ok(Err(err))) => {
            tracing::debug!("camera {camera}: prebuffer snapshot: {err}");
            None
        }
        _ => None,
    }
}

/// The newest key frame of a hub's prebuffer as a one-sample fMP4.
fn prebuffer_mp4(hub: &crate::ingest::StreamHub) -> Option<Vec<u8>> {
    let (frames, _) = hub.subscribe();
    let key = frames.iter().rev().find(|f| f.key)?;
    let (mut out, _) = crate::live::init_segment(&key.params).ok()?;
    out.extend(crate::live::fragment(1, key.time_90k, &[(key, 3000)]).ok()?);
    Some(out)
}
