//! Key frames (package P step 4): `cameras/{id}/keyframes` (index only), `keyframe` (a tiny
//! fMP4: init + the key frame's sample) and `thumb.jpg` (that key frame through a one-shot
//! `nice -n 19 ffmpeg`, at most [`FFMPEG_MAX`] at once, kept in a RAM LRU of
//! [`CACHE_BYTES`], never on a disk). `t` is snapped to the key frame at or before it, so the
//! answers are immutable, but for a `t` of the last minute ([`SETTLED_MS`]).

use std::collections::VecDeque;
use std::io::{Read, Write};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::Json;
use axum::Router;
use axum::extract::{Path as UrlPath, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use rynas_api_types::error_codes;
use rynas_api_types::surveillance::{KeyframeList, KeyframeRef};

use super::footage::{self, FileRow};
use super::remux;
use crate::media::TICKS_PER_MS;
use crate::server::{Ctx, Fail, user_of, with_db};

/// Thumbnail bytes kept in RAM.
pub const CACHE_BYTES: usize = 32 << 20;
/// ffmpeg runs at once.
pub const FFMPEG_MAX: usize = 2;
/// Longest an ffmpeg run may take.
const FFMPEG_WAIT: Duration = Duration::from_secs(10);
/// `keyframes`: default and smallest slot, most frames answered.
const STEP_DEFAULT: u64 = 60_000;
const STEP_MIN: u64 = 1000;
const FRAMES_MAX: usize = 2000;
/// Rows read for one `keyframes` answer at most.
const ROWS_MAX: usize = 20_000;
const IMMUTABLE: &str = "private, max-age=31536000, immutable";
/// A later key frame before a time this old is in the index for sure (it lags 10 s).
const SETTLED_MS: u64 = 60_000;

/// A thumbnail's key: camera, key frame ms, width.
pub type ThumbKey = (u64, u64, u32);

/// The thumbnails, most recently used first, and their bytes.
type Entries = (VecDeque<(ThumbKey, Arc<Vec<u8>>)>, usize);

/// The thumbnails: (camera, key frame ms, width) → JPEG, least recently used out first.
#[derive(Debug, Default)]
pub struct Cache(Mutex<Entries>);

impl Cache {
    pub fn get(&self, k: (u64, u64, u32)) -> Option<Arc<Vec<u8>>> {
        let mut g = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let i = g.0.iter().position(|e| e.0 == k)?;
        let e = g.0.remove(i)?;
        let v = e.1.clone();
        g.0.push_front(e);
        Some(v)
    }

    pub fn put(&self, k: (u64, u64, u32), v: Arc<Vec<u8>>) {
        let mut g = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(i) = g.0.iter().position(|e| e.0 == k) {
            let old = g.0.remove(i).map(|e| e.1.len()).unwrap_or(0);
            g.1 -= old;
        }
        g.1 += v.len();
        g.0.push_front((k, v));
        while g.1 > CACHE_BYTES {
            let Some(e) = g.0.pop_back() else { break };
            g.1 -= e.1.len();
        }
    }

    pub fn bytes(&self) -> usize {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).1
    }
}

/// One key frame per `step_ms` slot (the first in each) of `[from_ms, to_ms)`.
pub fn keyframes(rows: &[FileRow], from_ms: u64, to_ms: u64, step_ms: u64) -> Vec<KeyframeRef> {
    let mut out: Vec<KeyframeRef> = Vec::new();
    let mut last_slot = None;
    for f in rows.iter().flat_map(|r| &r.frags) {
        let t = f.t_ms();
        if !f.key || t < from_ms || t >= to_ms {
            continue;
        }
        let slot = (t - from_ms) / step_ms;
        if last_slot.is_some_and(|s| s >= slot) {
            continue;
        }
        last_slot = Some(slot);
        out.push(KeyframeRef { t_ms: t, bytes: f.len });
        if out.len() >= FRAMES_MAX {
            break;
        }
    }
    out
}

/// The key frame at or before `t_ms` as init + one fragment (decode time 0): its time and the
/// bytes. `None`: no key frame there.
pub fn keyframe(root: &footage::Roots, rows: &[FileRow], t_ms: u64) -> Result<Option<(u64, Vec<u8>)>, String> {
    let Some((ri, fi)) = footage::key_at_or_before(rows, t_ms) else { return Ok(None) };
    let row = &rows[ri];
    let Some(entry) = &row.entry else { return Ok(None) };
    let frag = row.frags[fi];
    let path = footage::path_of(root, row).ok_or("outside the recordings folder")?;
    let (mut f, init) = remux::open(&path, row.init_len)?;
    let (traf, _) = remux::read_moof(&mut f, &frag, &init)?;
    let mut s = traf.samples[0];
    s.composition_offset = 0;
    let (mut out, _) = entry.init()?;
    let (h, ranges) = remux::header(1, 0, &[s])?;
    out.extend(h);
    remux::read_ranges(&mut f, &ranges, &mut out)?;
    Ok(Some((frag.t_ms(), out)))
}

/// The rows around `t_ms` for a key frame lookup (the last two starting at or before it).
async fn rows_at(ctx: &Ctx, root: footage::Roots, camera: u64, t_ms: u64) -> Result<Vec<FileRow>, Fail> {
    let mut rows = with_db(ctx, move |c| footage::rows_before(c, camera, t_ms)).await?;
    if rows.iter().any(|r| r.open) {
        rows = tokio::task::spawn_blocking(move || {
            footage::refresh_open(&root, &mut rows);
            rows
        })
        .await
        .map_err(|e| super::internal("the recordings", e.to_string()))?;
    }
    Ok(rows)
}

/// An ffmpeg run: killed (by PID: the child only) and reaped however its use ends.
struct Running(Child);

impl Drop for Running {
    fn drop(&mut self) {
        // nothing happens to one already reaped
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// The JPEG of a key frame fMP4, `w` pixels wide: `Ok(None)` when ffmpeg is missing. One
/// thread per ffmpeg stage: by itself it starts one per core for each, more than the service's
/// `TasksMax` on a big CPU, and the daemon's own threads (the recording) would not start.
pub fn jpeg(mp4: Vec<u8>, w: u32) -> Result<Option<Vec<u8>>, String> {
    let scale = format!("scale={w}:-2");
    let child = Command::new("nice")
        .args(["-n", "19", "ffmpeg", "-hide_banner", "-loglevel", "error", "-filter_threads", "1", "-threads", "1", "-f", "mp4", "-i", "pipe:0"])
        .args(["-frames:v", "1", "-vf", &scale, "-threads", "1", "-f", "image2", "-c:v", "mjpeg", "pipe:1"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn();
    let mut child = match child {
        Ok(c) => Running(c),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.to_string()),
    };
    let thread = || std::thread::Builder::new().name("surv-thumb".into());
    let mut stdin = child.0.stdin.take().ok_or("no stdin")?;
    let writer = thread()
        .spawn(move || {
            let _ = stdin.write_all(&mp4);
        })
        .map_err(|e| e.to_string())?;
    let mut stdout = child.0.stdout.take().ok_or("no stdout")?;
    let started = Instant::now();
    let reader = thread()
        .spawn(move || {
            let mut out = Vec::new();
            let _ = stdout.read_to_end(&mut out);
            out
        })
        .map_err(|e| e.to_string())?;
    let status = loop {
        if let Some(s) = child.0.try_wait().map_err(|e| e.to_string())? {
            break s;
        }
        if started.elapsed() > FFMPEG_WAIT {
            return Err("ffmpeg took too long".into());
        }
        std::thread::sleep(Duration::from_millis(5));
    };
    let _ = writer.join();
    let out = reader.join().map_err(|_| "reader failed")?;
    match status.code() {
        // nice could not run ffmpeg
        Some(127) => Ok(None),
        Some(0) if out.starts_with(&[0xff, 0xd8]) => Ok(Some(out)),
        _ => Err(format!("ffmpeg failed ({status})")),
    }
}

pub(crate) fn routes() -> Router<Ctx> {
    Router::new()
        .route(&crate::api::path("cameras/{id}/keyframes"), get(list))
        .route(&crate::api::path("cameras/{id}/keyframe"), get(one))
        .route(&crate::api::path("cameras/{id}/thumb.jpg"), get(thumb))
}

/// `GET cameras/{id}/keyframes?from&to&step_ms`.
async fn list(State(ctx): State<Ctx>, h: HeaderMap, UrlPath(id): UrlPath<u64>, uri: Uri) -> Result<Json<KeyframeList>, Fail> {
    let user = user_of(&h)?;
    super::may_play(&ctx, &user, id)?;
    let (Some(from), Some(to)) = (super::query_u64(&uri, "from"), super::query_u64(&uri, "to")) else { return Err(super::bad_request("from and to are needed")) };
    if to <= from {
        return Err(super::bad_request("to must be after from"));
    }
    let step = super::query_u64(&uri, "step_ms").unwrap_or(STEP_DEFAULT).max(STEP_MIN);
    let rows = with_db(&ctx, move |c| footage::rows_from(c, id, from.saturating_mul(TICKS_PER_MS), to.saturating_mul(TICKS_PER_MS), ROWS_MAX)).await?;
    Ok(Json(KeyframeList { camera_id: id, frames: keyframes(&rows, from, to, step) }))
}

/// The `Cache-Control` of the picture asked at `t_ms`: kept for good once nothing nearer can
/// come.
fn caching(t_ms: u64, now_ms: u64) -> &'static str {
    if t_ms.saturating_add(SETTLED_MS) <= now_ms { IMMUTABLE } else { "private, no-cache" }
}

fn picture(mut r: Response, ctype: &'static str, uri: &Uri) -> Response {
    let t = super::query_u64(uri, "t").unwrap_or(u64::MAX);
    let h = r.headers_mut();
    h.insert(header::CONTENT_TYPE, HeaderValue::from_static(ctype));
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static(caching(t, crate::drivers::now_ms())));
    r
}

async fn keyframe_of(ctx: &Ctx, user: &str, id: u64, uri: &Uri) -> Result<(u64, Vec<u8>), Fail> {
    super::may_play(ctx, user, id)?;
    let root = super::root(ctx)?;
    let t = super::query_u64(uri, "t").ok_or_else(|| super::bad_request("t is needed"))?;
    let rows = rows_at(ctx, root.clone(), id, t).await?;
    tokio::task::spawn_blocking(move || keyframe(&root, &rows, t))
        .await
        .map_err(|e| e.to_string())
        .and_then(|r| r)
        .map_err(|e| super::internal("the recording", e))?
        .ok_or_else(|| super::not_found("key frame at or before this time"))
}

/// `GET cameras/{id}/keyframe?t`.
async fn one(State(ctx): State<Ctx>, h: HeaderMap, UrlPath(id): UrlPath<u64>, uri: Uri) -> Result<Response, Fail> {
    let user = user_of(&h)?;
    let (_, bytes) = keyframe_of(&ctx, &user, id, &uri).await?;
    Ok(picture(bytes.into_response(), "video/mp4", &uri))
}

/// The widths offered (others are snapped to the nearest).
fn width(uri: &Uri) -> u32 {
    let w = super::query_u64(uri, "w").unwrap_or(320);
    [160u32, 320, 640].into_iter().min_by_key(|c| (i64::from(*c) - w.min(10_000) as i64).abs()).unwrap_or(320)
}

/// `GET cameras/{id}/thumb.jpg?t&w`.
async fn thumb(State(ctx): State<Ctx>, h: HeaderMap, UrlPath(id): UrlPath<u64>, uri: Uri) -> Result<Response, Fail> {
    let user = user_of(&h)?;
    super::may_play(&ctx, &user, id)?;
    let w = width(&uri);
    let t = super::query_u64(&uri, "t").ok_or_else(|| super::bad_request("t is needed"))?;
    // the key frame's time: from the index alone when it has it
    let root = super::root(&ctx)?;
    let rows = rows_at(&ctx, root, id, t).await?;
    let key_t = footage::key_at_or_before(&rows, t).map(|(r, f)| rows[r].frags[f].t_ms()).ok_or_else(|| super::not_found("key frame at or before this time"))?;
    if let Some(j) = ctx.playback.thumbs.get((id, key_t, w)) {
        return Ok(picture(j.to_vec().into_response(), "image/jpeg", &uri));
    }
    let (key_t, mp4) = keyframe_of(&ctx, &user, id, &uri).await?;
    let _slot = ctx.playback.thumb_slots.acquire().await.map_err(|e| super::internal("the thumbnail", e.to_string()))?;
    let jpg = tokio::task::spawn_blocking(move || jpeg(mp4, w))
        .await
        .map_err(|e| e.to_string())
        .and_then(|r| r)
        .map_err(|e| super::internal("the thumbnail", e))?
        .ok_or_else(|| Fail(StatusCode::NOT_IMPLEMENTED, error_codes::NOT_AVAILABLE, "thumbnails need ffmpeg".into()))?;
    let jpg = Arc::new(jpg);
    ctx.playback.thumbs.put((id, key_t, w), jpg.clone());
    Ok(picture(jpg.to_vec().into_response(), "image/jpeg", &uri))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::playback::fixture::{Fx, T0};

    fn rows(fx: &Fx, from: u64, to: u64) -> Vec<FileRow> {
        footage::rows_from(&fx.db.lock().unwrap(), 1, from * 90, to * 90, 100).unwrap()
    }

    #[test]
    fn keyframes_one_per_slot() {
        let fx = Fx::new();
        let all = keyframes(&rows(&fx, T0, T0 + 60_000), T0, T0 + 60_000, 1000);
        assert_eq!(all.iter().map(|k| k.t_ms - T0).collect::<Vec<_>>(), [0, 2000, 4000, 6000, 20_000, 22_000, 24_000]);
        let coarse = keyframes(&rows(&fx, T0, T0 + 60_000), T0, T0 + 60_000, 5000);
        assert_eq!(coarse.iter().map(|k| k.t_ms - T0).collect::<Vec<_>>(), [0, 6000, 20_000]);
        assert!(all[0].bytes > 50 * 40);
    }

    #[test]
    fn a_keyframe_is_init_and_one_sample() {
        let fx = Fx::new();
        let r = footage::rows_before(&fx.db.lock().unwrap(), 1, T0 + 15_000).unwrap();
        let (t, mp4) = keyframe(&fx.root.clone().into(), &r, T0 + 15_000).unwrap().unwrap();
        assert_eq!(t, T0 + 6000, "in a hole: the last key frame before it");
        let idx = rynas_mp4::reader::scan(&mut std::io::Cursor::new(&mp4)).unwrap();
        assert_eq!(idx.valid_len, mp4.len() as u64);
        assert_eq!((idx.fragments.len(), idx.fragments[0].tracks[0].samples, idx.fragments[0].tracks[0].start), (1, 1, 0));
        let r = footage::rows_before(&fx.db.lock().unwrap(), 1, T0 - 1).unwrap();
        assert!(keyframe(&fx.root.clone().into(), &r, T0 - 1).unwrap().is_none());
    }

    /// A clip starts at its first frame's time rounded down to the millisecond: its picture is
    /// its own first frame, not the last one of the recording before.
    #[test]
    fn a_clip_starting_between_two_milliseconds_shows_its_own_frame() {
        let fx = Fx::new();
        let c = fx.db.lock().unwrap();
        c.execute("UPDATE recording SET start_90k = start_90k + 79, end_90k = end_90k + 79 WHERE id = 3", []).unwrap();
        let r = footage::rows_before(&c, 1, T0 + 20_000).unwrap();
        let (row, frag) = footage::key_at_or_before(&r, T0 + 20_000).unwrap();
        assert_eq!((r[row].id, frag, r[row].frags[frag].t_ms()), (3, 0, T0 + 20_000));
        assert_eq!(footage::rows_before(&c, 1, T0 + 19_999).unwrap().last().map(|r| r.id), Some(2));
    }

    #[test]
    fn the_cache_keeps_the_newest_within_its_bytes() {
        let c = Cache::default();
        let big = Arc::new(vec![0u8; CACHE_BYTES / 3]);
        for t in 0..4 {
            c.put((1, t, 160), big.clone());
        }
        assert!(c.bytes() <= CACHE_BYTES);
        assert!(c.get((1, 0, 160)).is_none() && c.get((1, 3, 160)).is_some());
        assert_eq!(width(&"/x?w=300".parse().unwrap()), 320);
        assert_eq!(width(&"/x?w=9999".parse().unwrap()), 640);
        assert_eq!(width(&"/x".parse().unwrap()), 320);
        // near now a later key frame may still come: not for good
        assert_eq!(caching(T0, T0 + SETTLED_MS), IMMUTABLE);
        assert_eq!(caching(T0, T0 + SETTLED_MS - 1), "private, no-cache");
        assert_eq!(caching(u64::MAX, T0), "private, no-cache");
    }
}
