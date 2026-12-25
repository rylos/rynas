//! `view.mp4` (package P step 5), HLS VOD and the stored files' bytes (step 6).
//!
//! - `view.mp4?camera&from&to[&download=1]`: the range rebuilt as one fragmented MP4 (video
//!   only, [`super::plan`]); `Range` → 206/416, `ETag` → 304. `download=1`: an attachment,
//!   right `export`, audit `download`; else audit `view` (thinned).
//! - `cameras/{id}/vod.m3u8?from&to`: HLS VOD over the stored files, no remux: each fragment
//!   a segment (`EXT-X-BYTERANGE`), `EXT-X-MAP` per file, a discontinuity per clip (or a
//!   hole), `EXT-X-PROGRAM-DATE-TIME` per segment.
//! - `cameras/{id}/rec/{rec}.mp4`: a stored file's bytes with `Range` (the VOD segments); only
//!   a recording of that camera; an open file up to its last complete fragment.

use std::fmt::Write as _;
use std::io::{Read, Seek, SeekFrom};
use std::path::PathBuf;
use std::sync::Arc;

use axum::Router;
use axum::extract::{Path as UrlPath, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use rynas_api_types::surveillance::AuditAction;

use super::footage::{self, FileRow, HOLE_90K};
use super::plan::{self, Plan, RangeAsk};
use crate::server::{Ctx, Fail, user_of, with_db};

/// Longest range of one `view.mp4`, export file or VOD playlist.
pub const RANGE_MAX_MS: u64 = 7 * 86_400_000;
/// Rows read for one answer at most.
const ROWS_MAX: usize = 100_000;

pub(crate) fn routes() -> Router<Ctx> {
    Router::new()
        .route(&crate::api::path("view.mp4"), get(view))
        .route(&crate::api::path("cameras/{id}/vod.m3u8"), get(vod))
        .route(&crate::api::path("cameras/{id}/rec/{file}"), get(rec))
}

/// `from` and `to` of a query, checked.
pub(crate) fn range_of(uri: &Uri) -> Result<(u64, u64), Fail> {
    let (Some(from), Some(to)) = (super::query_u64(uri, "from"), super::query_u64(uri, "to")) else { return Err(super::bad_request("from and to are needed")) };
    if to <= from || to - from > RANGE_MAX_MS {
        return Err(super::bad_request("to must be after from, at most 7 days later"));
    }
    Ok((from, to))
}

/// The plan of a camera's range (from the RAM cache when its rows did not change): the
/// ETag and the plan (`None`: no footage).
pub(crate) async fn plan_of(ctx: &Ctx, camera: u64, from: u64, to: u64) -> Result<(String, Option<Arc<Plan>>), Fail> {
    let root = super::root(ctx)?;
    let rows = super::rows_range(ctx, root.clone(), camera, from, to, ROWS_MAX).await?;
    let etag = plan::etag(camera, from, to, &rows);
    let open = rows.iter().any(|r| r.open);
    let p = match ctx.playback.plans.get(&etag) {
        Some(p) => Some(p),
        None => {
            let e = etag.clone();
            let p = tokio::task::spawn_blocking(move || plan::build(&root, &rows, from, to, e))
                .await
                .map_err(|e| e.to_string())
                .and_then(|r| r)
                .map_err(|e| super::internal("the recordings", e))?
                .map(Arc::new);
            if let Some(p) = &p {
                ctx.playback.plans.put(p.clone());
            }
            p
        }
    };
    ctx.playback.plans.set_open((camera, from, to), p.clone().filter(|_| open));
    Ok((etag, p))
}

/// [`plan_of`] for a request: a `Range` request that goes on with a body already begun
/// (a download resumed, a seek) of a range with a file still being written reads the plan
/// the body began with (same bytes, same length), not one built again from the grown file.
pub(crate) async fn plan_for(ctx: &Ctx, h: &HeaderMap, camera: u64, from: u64, to: u64) -> Result<(String, Option<Arc<Plan>>), Fail> {
    if plan::continues(h.get(header::RANGE).and_then(|v| v.to_str().ok()))
        && let Some(p) = ctx.playback.plans.open_plan((camera, from, to))
    {
        return Ok((p.etag.clone(), Some(p)));
    }
    plan_of(ctx, camera, from, to).await
}

/// The size and footage of a camera's range for a listing: the rows are read (for the
/// ETag) but a plan is built only the first time (its summary is kept), and not kept itself
/// (a listing does not push out the plans being played).
pub(crate) async fn summary_of(ctx: &Ctx, camera: u64, from: u64, to: u64) -> Result<Option<plan::Summary>, Fail> {
    let root = super::root(ctx)?;
    let rows = super::rows_range(ctx, root.clone(), camera, from, to, ROWS_MAX).await?;
    let etag = plan::etag(camera, from, to, &rows);
    if let Some(s) = ctx.playback.plans.summary(&etag) {
        return Ok(s);
    }
    let e = etag.clone();
    let s = tokio::task::spawn_blocking(move || plan::build(&root, &rows, from, to, e))
        .await
        .map_err(|e| e.to_string())
        .and_then(|r| r)
        .map_err(|e| super::internal("the recordings", e))?
        .map(|p| plan::Summary::from(&p));
    ctx.playback.plans.put_summary(etag, s);
    Ok(s)
}

fn put(r: &mut Response, k: header::HeaderName, v: &str) {
    if let Ok(v) = HeaderValue::from_str(v) {
        r.headers_mut().insert(k, v);
    }
}

/// The head of a ranged answer of `total` bytes: status and the range to send. A client that
/// goes on with another body than this one (`If-Range`: the footage grew or was partly deleted
/// since) gets it whole: joined, the two would be a broken file.
fn ranged(h: &HeaderMap, etag: &str, total: u64) -> Result<(StatusCode, u64, u64), Box<Response>> {
    let same = h.get(header::IF_RANGE).is_none_or(|v| v.to_str().is_ok_and(|v| v.trim() == etag));
    let ask = plan::parse_range(h.get(header::RANGE).filter(|_| same).and_then(|v| v.to_str().ok()), total);
    match ask {
        RangeAsk::Unsatisfiable => {
            let mut r = StatusCode::RANGE_NOT_SATISFIABLE.into_response();
            put(&mut r, header::CONTENT_RANGE, &format!("bytes */{total}"));
            put(&mut r, header::ETAG, etag);
            Err(Box::new(r))
        }
        RangeAsk::Part(a, b) => Ok((StatusCode::PARTIAL_CONTENT, a, b)),
        RangeAsk::Whole => Ok((StatusCode::OK, 0, total.saturating_sub(1))),
    }
}

fn not_modified(h: &HeaderMap, etag: &str) -> Option<Response> {
    plan::matches(h.get(header::IF_NONE_MATCH).and_then(|v| v.to_str().ok()), etag).then(|| {
        let mut r = StatusCode::NOT_MODIFIED.into_response();
        put(&mut r, header::ETAG, etag);
        r
    })
}

/// Common headers of a body of `total` bytes sent as `[a, b]` with `status`.
#[allow(clippy::too_many_arguments)]
fn head(mut r: Response, status: StatusCode, a: u64, b: u64, total: u64, etag: &str, ctype: &str, attachment: Option<&str>) -> Response {
    *r.status_mut() = status;
    put(&mut r, header::CONTENT_TYPE, ctype);
    put(&mut r, header::ACCEPT_RANGES, "bytes");
    put(&mut r, header::ETAG, etag);
    put(&mut r, header::CACHE_CONTROL, "private, no-cache");
    let len = if total == 0 { 0 } else { b - a + 1 };
    r.headers_mut().insert(header::CONTENT_LENGTH, HeaderValue::from(len));
    if status == StatusCode::PARTIAL_CONTENT {
        put(&mut r, header::CONTENT_RANGE, &format!("bytes {a}-{b}/{total}"));
    }
    if let Some(name) = attachment {
        put(&mut r, header::CONTENT_DISPOSITION, &crate::api::recordings::attachment(name));
    }
    r
}

/// A plan's answer: whole, 206 or 416, streamed.
pub(crate) fn serve_plan(ctx: &Ctx, h: &HeaderMap, plan: Arc<Plan>, attachment: Option<&str>) -> Response {
    let etag = plan.etag.clone();
    let total = plan.total;
    let (status, a, b) = match ranged(h, &etag, total) {
        Ok(v) => v,
        Err(r) => return *r,
    };
    let body = plan::stream(plan, a, b, ctx.activity.clone());
    head(Response::new(body), status, a, b, total, &etag, "video/mp4", attachment)
}

/// `GET view.mp4?camera&from&to[&download=1]`.
async fn view(State(ctx): State<Ctx>, h: HeaderMap, uri: Uri) -> Result<Response, Fail> {
    let user = user_of(&h)?;
    let id = super::query_u64(&uri, "camera").ok_or_else(|| super::bad_request("camera is needed"))?;
    let download = super::query(&uri, "download").as_deref() == Some("1");
    let camera = if download { super::may_export(&ctx, &user, id)? } else { super::may_play(&ctx, &user, id)? };
    let (from, to) = range_of(&uri)?;
    let (etag, plan) = plan_for(&ctx, &h, id, from, to).await?;
    if let Some(r) = not_modified(&h, &etag) {
        return Ok(r);
    }
    let plan = plan.ok_or_else(|| super::not_found("footage in this range"))?;
    let name = download.then(|| crate::api::recordings::download_name(&camera.name, plan.start_ms));
    if download {
        super::audit(&ctx, &user, AuditAction::Download, Some(id), Some(from), Some(to), "view.mp4".into());
    } else {
        super::audit_view(&ctx, &user, id, from, Some(to), "view.mp4");
    }
    Ok(serve_plan(&ctx, &h, plan, name.as_deref()))
}

/// Unix ms as `2026-12-15T09:30:00.000Z`.
pub fn iso_ms(ms: u64) -> String {
    let secs = (ms / 1000) as i64;
    let (days, rem) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}.{:03}Z", rem / 3600, rem % 3600 / 60, rem % 60, ms % 1000)
}

/// The VOD playlist of `[from_ms, to_ms)`: segment URIs relative to the playlist
/// (`rec/{id}.mp4`).
pub fn playlist(rows: &[FileRow], from_ms: u64, to_ms: u64) -> String {
    let mut segs = String::new();
    let mut target = 1u64;
    let mut pos = footage::locate(rows, from_ms);
    let mut cur: Option<usize> = None;
    let mut prev: Option<(Option<u64>, u64)> = None;
    while let Some(p) = pos {
        let row = &rows[p.0];
        let f = row.frags[p.1];
        if f.t_ms() >= to_ms {
            break;
        }
        if cur != Some(p.0) {
            if let Some((ev, end)) = prev
                && (ev != row.event_id || row.gap_before || f.start_90k > end + HOLE_90K)
            {
                segs.push_str("#EXT-X-DISCONTINUITY\n");
            }
            let _ = writeln!(segs, "#EXT-X-MAP:URI=\"rec/{}.mp4\",BYTERANGE=\"{}@0\"", row.id, row.init_len);
            cur = Some(p.0);
        } else if let Some((_, end)) = prev
            && f.start_90k > end + HOLE_90K
        {
            segs.push_str("#EXT-X-DISCONTINUITY\n");
        }
        let secs = f.duration as f64 / 90_000.0;
        target = target.max(secs.ceil() as u64);
        let _ = writeln!(segs, "#EXT-X-PROGRAM-DATE-TIME:{}", iso_ms(f.t_ms()));
        let _ = writeln!(segs, "#EXTINF:{secs:.3},");
        let _ = writeln!(segs, "#EXT-X-BYTERANGE:{}@{}", f.len, f.offset);
        let _ = writeln!(segs, "rec/{}.mp4", row.id);
        prev = Some((row.event_id, f.end_90k()));
        pos = footage::next(rows, p);
    }
    format!("#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-PLAYLIST-TYPE:VOD\n#EXT-X-TARGETDURATION:{target}\n#EXT-X-MEDIA-SEQUENCE:0\n{segs}#EXT-X-ENDLIST\n")
}

/// `GET cameras/{id}/vod.m3u8?from&to`.
async fn vod(State(ctx): State<Ctx>, h: HeaderMap, UrlPath(id): UrlPath<u64>, uri: Uri) -> Result<Response, Fail> {
    let user = user_of(&h)?;
    super::may_play(&ctx, &user, id)?;
    let (from, to) = range_of(&uri)?;
    let root = super::root(&ctx)?;
    let rows = super::rows_range(&ctx, root, id, from, to, ROWS_MAX).await?;
    super::audit_view(&ctx, &user, id, from, Some(to), "vod");
    let mut r = playlist(&rows, from, to).into_response();
    put(&mut r, header::CONTENT_TYPE, "application/vnd.apple.mpegurl");
    put(&mut r, header::CACHE_CONTROL, "private, no-cache");
    Ok(r)
}

/// `GET cameras/{id}/rec/{rec}.mp4`.
async fn rec(State(ctx): State<Ctx>, h: HeaderMap, UrlPath((id, file)): UrlPath<(u64, String)>) -> Result<Response, Fail> {
    let user = user_of(&h)?;
    super::may_play(&ctx, &user, id)?;
    let rec: u64 = file.strip_suffix(".mp4").and_then(|n| n.parse().ok()).ok_or_else(|| super::not_found("recording"))?;
    let root = super::root(&ctx)?;
    let row = with_db(&ctx, move |c| footage::row(c, id, rec)).await?.ok_or_else(|| super::not_found("recording"))?;
    let path = footage::path_of(&root, &row).ok_or_else(|| super::not_found("recording"))?;
    let (path, len) = tokio::task::spawn_blocking(move || -> Result<(PathBuf, u64), String> {
        if row.open {
            let mut row = row;
            row.rescan(&root)?;
            Ok((path, row.valid_len.unwrap_or(0)))
        } else {
            Ok((path.clone(), std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0)))
        }
    })
    .await
    .map_err(|e| e.to_string())
    .and_then(|r| r)
    .map_err(|e| super::internal("the recording", e))?;
    if len == 0 {
        return Err(super::not_found("recording"));
    }
    let etag = format!("\"r{rec}-{len}\"");
    if let Some(r) = not_modified(&h, &etag) {
        return Ok(r);
    }
    let (status, a, b) = match ranged(&h, &etag, len) {
        Ok(v) => v,
        Err(r) => return Ok(*r),
    };
    let f = tokio::task::spawn_blocking(move || -> std::io::Result<std::io::Take<std::fs::File>> {
        let mut f = std::fs::File::open(&path)?;
        f.seek(SeekFrom::Start(a))?;
        Ok(f.take(b + 1 - a))
    })
    .await
    .map_err(|e| e.to_string())
    .and_then(|r| r.map_err(|e| e.to_string()))
    .map_err(|e| super::internal("the recording", e))?;
    let body = plan::body(f, ctx.activity.clone());
    Ok(head(Response::new(body), status, a, b, len, &etag, "video/mp4", None))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::playback::fixture::{Fx, T0};
    use axum::body::Body;

    fn plan_at(fx: &Fx, from: u64, to: u64) -> Arc<Plan> {
        let rows = footage::rows_from(&fx.db.lock().unwrap(), 1, from * 90, to * 90, 100).unwrap();
        let e = plan::etag(1, from, to, &rows);
        Arc::new(plan::build(&fx.root.clone().into(), &rows, from, to, e).unwrap().unwrap())
    }

    fn read(plan: &Arc<Plan>, a: u64, b: u64) -> Vec<u8> {
        let mut out = Vec::new();
        plan::PlanReader::new(plan.clone(), a, b).read_to_end(&mut out).unwrap();
        out
    }

    #[test]
    fn a_view_plan_is_one_playable_mp4_and_ranges_read_its_bytes() {
        let fx = Fx::new();
        // 3 s .. 21 s: from the key frame at 2 s to clip B's first fragment
        let plan = plan_at(&fx, T0 + 3000, T0 + 21_000);
        assert_eq!((plan.start_ms, plan.end_ms, plan.frags.len()), (T0 + 2000, T0 + 22_000, 4));
        let whole = read(&plan, 0, plan.total - 1);
        assert_eq!(whole.len() as u64, plan.total);
        let idx = rynas_mp4::reader::scan(&mut std::io::Cursor::new(&whole)).unwrap();
        assert_eq!(idx.valid_len, plan.total);
        let starts: Vec<u64> = idx.fragments.iter().map(|f| f.tracks[0].start).collect();
        assert_eq!(starts, [0, 180_000, 360_000, 1_620_000]);
        assert_eq!(idx.fragments.iter().map(|f| f.sequence).collect::<Vec<_>>(), [1, 2, 3, 4]);
        // any range is the same bytes
        for (a, b) in [(0, 10), (plan.init.len() as u64 - 3, plan.init.len() as u64 + 2000), (500, plan.total - 1), (plan.total - 7, plan.total - 1)] {
            assert_eq!(read(&plan, a, b), whole[a as usize..=b as usize], "{a}-{b}");
        }
        // the ranged heads
        let total = plan.total;
        let hm = |v: &str| {
            let mut h = HeaderMap::new();
            h.insert(header::RANGE, HeaderValue::from_str(v).unwrap());
            h
        };
        assert_eq!(ranged(&HeaderMap::new(), "\"e\"", total).unwrap(), (StatusCode::OK, 0, total - 1));
        assert_eq!(ranged(&hm("bytes=10-19"), "\"e\"", total).unwrap(), (StatusCode::PARTIAL_CONTENT, 10, 19));
        assert_eq!(ranged(&hm("bytes=10-"), "\"e\"", total).unwrap(), (StatusCode::PARTIAL_CONTENT, 10, total - 1));
        assert_eq!(ranged(&hm("bytes=-100"), "\"e\"", total).unwrap(), (StatusCode::PARTIAL_CONTENT, total - 100, total - 1));
        let resumed = |e: &str| {
            let mut h = hm("bytes=10-");
            h.insert(header::IF_RANGE, HeaderValue::from_str(e).unwrap());
            ranged(&h, "\"e\"", total).unwrap()
        };
        assert_eq!(resumed("\"e\""), (StatusCode::PARTIAL_CONTENT, 10, total - 1));
        assert_eq!(resumed("\"old\""), (StatusCode::OK, 0, total - 1), "another body: whole");
        let r = ranged(&hm(&format!("bytes={total}-")), "\"e\"", total).unwrap_err();
        assert_eq!(r.status(), StatusCode::RANGE_NOT_SATISFIABLE);
        assert_eq!(r.headers()[header::CONTENT_RANGE], format!("bytes */{total}").as_str());
        let r = head(Response::new(Body::empty()), StatusCode::PARTIAL_CONTENT, 10, 19, total, "\"e\"", "video/mp4", Some("a.mp4"));
        assert_eq!((r.headers()[header::CONTENT_LENGTH].to_str().unwrap(), r.headers()[header::ACCEPT_RANGES].to_str().unwrap()), ("10", "bytes"));
        assert_eq!(r.headers()[header::CONTENT_RANGE], format!("bytes 10-19/{total}").as_str());
        // the ETag: 304 when it matches; it changes with the rows
        let mut inm = HeaderMap::new();
        inm.insert(header::IF_NONE_MATCH, HeaderValue::from_str(&plan.etag).unwrap());
        assert_eq!(not_modified(&inm, &plan.etag).unwrap().status(), StatusCode::NOT_MODIFIED);
        assert!(not_modified(&HeaderMap::new(), &plan.etag).is_none());
        fx.add_file(4, 11, "1/main/b2.mp4", T0 + 20_500, 0, 1, false);
        assert_ne!(plan_at(&fx, T0 + 3000, T0 + 21_000).etag, plan.etag);
        // no footage in a range
        let rows = footage::rows_from(&fx.db.lock().unwrap(), 1, (T0 + 90_000) * 90, (T0 + 99_000) * 90, 100).unwrap();
        assert!(plan::build(&fx.root.clone().into(), &rows, T0 + 90_000, T0 + 99_000, String::new()).unwrap().is_none());
    }

    /// A camera moved to another recordings folder: its older files stay where they were, one
    /// plan reads across both folders; a folder no longer known leaves its files out.
    #[test]
    fn a_plan_reads_files_from_several_folders() {
        let fx = Fx::new();
        let two = fx._dir.path().join("rec2");
        std::fs::create_dir_all(two.join("1/main")).unwrap();
        std::fs::rename(fx.root.join("1/main/b1.mp4"), two.join("1/main/b1.mp4")).unwrap();
        fx.db.lock().unwrap().execute("UPDATE recording SET folder_id = 2 WHERE id = 3", []).unwrap();
        let rows = footage::rows_from(&fx.db.lock().unwrap(), 1, (T0 + 3000) * 90, (T0 + 21_000) * 90, 100).unwrap();
        let both = footage::Roots::of([(1, fx.root.clone()), (2, two.clone())]);
        let plan = Arc::new(plan::build(&both, &rows, T0 + 3000, T0 + 21_000, String::new()).unwrap().unwrap());
        assert_eq!((plan.start_ms, plan.end_ms, plan.frags.len()), (T0 + 2000, T0 + 22_000, 4));
        let whole = read(&plan, 0, plan.total - 1);
        let idx = rynas_mp4::reader::scan(&mut std::io::Cursor::new(&whole)).unwrap();
        assert_eq!(idx.fragments.len(), 4, "the fragment from folder 2 is in");
        // folder 2 removed: its file is not read (nothing from it in the plan)
        let one = footage::Roots::of([(1, fx.root.clone())]);
        let plan = plan::build(&one, &rows, T0 + 3000, T0 + 21_000, String::new()).unwrap().unwrap();
        assert_eq!(plan.frags.len(), 3);
    }

    /// A camera changed from the main to the sub stream (or back) keeps its whole footage.
    #[test]
    fn footage_of_both_streams_is_found() {
        let fx = Fx::new();
        let c = fx.db.lock().unwrap();
        let rows = || footage::rows_from(&c, 1, T0 * 90, (T0 + 60_000) * 90, 100).unwrap().iter().map(|r| r.id).collect::<Vec<_>>();
        let all = rows();
        assert!(all.contains(&3) && all.len() > 1, "{all:?}");
        c.execute("UPDATE recording SET role = 'sub' WHERE id = 3", []).unwrap();
        assert_eq!(rows(), all);
        let last = footage::rows_before(&c, 1, T0 + 60_000).unwrap();
        assert_eq!(last.last().map(|r| r.id), all.last().copied());
    }

    #[test]
    fn the_vod_playlist_lists_the_stored_fragments() {
        let fx = Fx::new();
        let rows = footage::rows_from(&fx.db.lock().unwrap(), 1, (T0 + 1000) * 90, (T0 + 23_000) * 90, 100).unwrap();
        let init = rows[0].init_len;
        let f0 = rows[0].frags[0];
        let text = playlist(&rows, T0 + 1000, T0 + 23_000);
        assert!(text.starts_with("#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-PLAYLIST-TYPE:VOD\n#EXT-X-TARGETDURATION:2\n"), "{text}");
        assert!(text.ends_with("#EXT-X-ENDLIST\n"));
        let first = format!(
            "#EXT-X-MAP:URI=\"rec/1.mp4\",BYTERANGE=\"{init}@0\"\n#EXT-X-PROGRAM-DATE-TIME:{}\n#EXTINF:2.000,\n#EXT-X-BYTERANGE:{}@{}\nrec/1.mp4\n",
            iso_ms(T0),
            f0.len,
            f0.offset
        );
        assert!(text.contains(&first), "{text}");
        assert_eq!(text.matches("#EXTINF").count(), 6, "a1 ×2, a2 ×2, b1 ×2 (20, 22 s)");
        assert_eq!(text.matches("#EXT-X-MAP").count(), 3);
        assert_eq!(text.matches("#EXT-X-DISCONTINUITY").count(), 1, "clip B only (a2 continues a1)");
        assert_eq!(iso_ms(T0 + 1), "2025-12-15T09:30:00.001Z");
    }
}
