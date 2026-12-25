//! Timeline summaries and clip queries (V4, package T of `docs/surveillance/v4-work-packages.md`):
//! `timeline/day`, `timeline/calendar`, the filtered `events` list helpers, `events/next`,
//! `events/review`, locks, the audit list. Reads the index only (never a recording file);
//! writes (review state, locks, audit) only on a user's request.
//!
//! | Method | Path | Answer | Right |
//! |---|---|---|---|
//! | GET | `timeline/day?day=\|from&to&cameras` | [`TimelineDay`], `ETag`/304 | `playback` |
//! | GET | `timeline/calendar?month=YYYY-MM` + filter | [`CalendarMonth`] | `playback` |
//! | GET | `events/next?t&dir=next\|prev` + filter | [`NextClip`] | `playback` |
//! | POST | `events/review` | [`ReviewInput`] → [`ReviewResult`] | `playback` |
//! | GET | `locks?from&to` | [`LockList`] | `playback` (locks of cameras the user may play) |
//! | POST | `locks` | [`LockInput`] → [`LockInfo`] | `export` on each camera; every camera: administrators |
//! | PUT/DELETE | `locks/{id}` | [`LockInfo`] / 204 | its author or an administrator |
//! | GET | `audit?before&limit&user&camera` | [`AuditList`] | administrators |

pub mod calendar;
pub mod clips;
pub mod day;
pub mod locks;

use axum::extract::{Path, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use axum::{Json, Router};
use jiff::tz::TimeZone;
use rynas_api_types::error_codes;
use rynas_api_types::surveillance::{AuditAction, AuditList, CalendarMonth, CameraRights, ClipFilter, LockInfo, LockInput, LockList, NextClip, ReviewInput, ReviewResult};

use crate::api::path;
use crate::audit;
use crate::camera::rights;
use crate::drivers::now_ms;
use crate::server::{Ctx, Fail, user_of, with_db};

/// Longest range of `timeline/day`.
pub const DAY_RANGE_MAX_MS: u64 = 7 * 86_400_000;
/// The first time past the year 9999 (Unix ms): later ones are no dates, and the time zone's
/// calculations fail or wrap around on them.
pub const TIME_END_MS: u64 = 253_402_300_800_000;
/// Audit entries per page unless asked otherwise, and at most.
pub const AUDIT_DEFAULT: u32 = 100;
pub const AUDIT_MAX: u32 = 500;
/// Most ids one `events/review` takes.
pub const REVIEW_IDS_MAX: usize = 5000;

/// The NAS's time zone (`UTC` when unknown).
pub fn nas_zone() -> TimeZone {
    TimeZone::try_system().unwrap_or(TimeZone::UTC)
}

pub(crate) fn not_found(what: &str) -> Fail {
    Fail(StatusCode::NOT_FOUND, error_codes::NOT_FOUND, format!("no such {what}"))
}

pub(crate) fn forbidden(what: &str) -> Fail {
    Fail(StatusCode::FORBIDDEN, error_codes::FORBIDDEN, format!("{what} needs a right you do not have"))
}

pub(crate) fn bad(msg: impl Into<String>) -> Fail {
    Fail(StatusCode::BAD_REQUEST, error_codes::BAD_REQUEST, msg.into())
}

/// The query string's pairs, decoded.
pub fn query_pairs(uri: &Uri) -> Vec<(String, String)> {
    url::form_urlencoded::parse(uri.query().unwrap_or("").as_bytes()).map(|(k, v)| (k.into_owned(), v.into_owned())).collect()
}

/// The value of `key` (the last one), parsed; unreadable values are ignored.
pub fn q<T: std::str::FromStr>(pairs: &[(String, String)], key: &str) -> Option<T> {
    pairs.iter().rev().find(|(k, _)| k == key).and_then(|(_, v)| v.parse().ok())
}

fn flag(pairs: &[(String, String)], key: &str) -> bool {
    pairs.iter().rev().find(|(k, _)| k == key).is_some_and(|(_, v)| v == "1" || v == "true")
}

/// The [`ClipFilter`] keys of a query (`cameras`, V2's `camera`, `kinds`, `unreviewed`,
/// `locked`).
pub fn filter_of(pairs: &[(String, String)]) -> ClipFilter {
    let list = |key: &str| -> Vec<String> {
        pairs.iter().filter(|(k, _)| k == key).flat_map(|(_, v)| v.split(',').map(str::trim).filter(|s| !s.is_empty()).map(String::from).collect::<Vec<_>>()).collect()
    };
    let mut cameras: Vec<u64> = list("cameras").iter().filter_map(|s| s.parse().ok()).collect();
    cameras.extend(list("camera").iter().filter_map(|s| s.parse::<u64>().ok()));
    cameras.sort_unstable();
    cameras.dedup();
    ClipFilter { cameras, kinds: list("kinds"), unreviewed: flag(pairs, "unreviewed"), locked: flag(pairs, "locked") }
}

/// The user's rights on camera `id`; 404 when it does not exist or the user has none.
pub(crate) fn rights_on(ctx: &Ctx, user: &str, id: u64) -> Result<CameraRights, Fail> {
    if !ctx.registry.playable(id) {
        return Err(not_found("camera"));
    }
    let r = rights::rights(&ctx.access, &ctx.registry.grants(), user, id);
    // a removed camera: only its recordings are left
    let r = if ctx.registry.contains(id) { r } else { CameraRights { live: false, ptz: false, alerts: false, ..r } };
    if r.any() { Ok(r) } else { Err(not_found("camera")) }
}

/// The cameras `user` may play (id, name), by name as on the Live page; only `asked` when
/// not empty: one without any right is 404, with a right but not `playback` 403.
pub(crate) fn playable(ctx: &Ctx, user: &str, asked: &[u64]) -> Result<Vec<(u64, String)>, Fail> {
    for &id in asked {
        if !rights_on(ctx, user, id)?.playback {
            return Err(forbidden(&format!("the recordings of camera {id}")));
        }
    }
    let grants = ctx.registry.grants();
    let mut out: Vec<(u64, String)> = ctx
        .registry
        .list()
        .into_iter()
        .filter(|e| asked.is_empty() || asked.contains(&e.camera.id))
        .filter(|e| rights::rights(&ctx.access, &grants, user, e.camera.id).playback)
        .map(|e| (e.camera.id, e.camera.name))
        .collect();
    // removed cameras kept for their recordings, under their last name
    out.extend(
        ctx.registry
            .removed_list()
            .into_iter()
            .filter(|(id, _, _)| asked.is_empty() || asked.contains(id))
            .filter(|(id, _, _)| rights::rights(&ctx.access, &grants, user, *id).playback)
            .map(|(id, name, _)| (id, name)),
    );
    out.sort_by(|a, b| a.1.to_lowercase().cmp(&b.1.to_lowercase()).then(a.0.cmp(&b.0)));
    Ok(out)
}

fn ids(cams: &[(u64, String)]) -> Vec<u64> {
    cams.iter().map(|c| c.0).collect()
}

/// `GET timeline/day`.
async fn day_route(State(ctx): State<Ctx>, h: HeaderMap, uri: Uri) -> Result<Response, Fail> {
    let user = user_of(&h)?;
    let p = query_pairs(&uri);
    let cams = playable(&ctx, &user, &filter_of(&p).cameras)?;
    let tz = nas_zone();
    let now = now_ms();
    let asked_day: Option<String> = q(&p, "day");
    let (from, to) = match (&asked_day, q::<u64>(&p, "from"), q::<u64>(&p, "to")) {
        (Some(d), _, _) => day::day_bounds(&tz, d).ok_or_else(|| bad("day must be YYYY-MM-DD"))?,
        (None, Some(f), Some(t)) if t > f && t - f <= DAY_RANGE_MAX_MS && t < TIME_END_MS => (f, t),
        (None, None, None) => (now.saturating_sub(86_400_000), now),
        _ => return Err(bad("from and to (Unix ms) must make a range of at most 7 days")),
    };
    let mut d = with_db(&ctx, move |c| day::day(c, &cams, from, to, asked_day, &user, now, &tz)).await?;
    for l in &mut d.lanes {
        l.removed = !ctx.registry.contains(l.camera_id);
    }
    let tag = day::etag(&d);
    let hit = h.get(header::IF_NONE_MATCH).and_then(|v| v.to_str().ok()).is_some_and(|v| v.split(',').any(|t| t.trim() == tag || t.trim() == "*"));
    let mut r = if hit { StatusCode::NOT_MODIFIED.into_response() } else { Json(d).into_response() };
    if let Ok(v) = HeaderValue::from_str(&tag) {
        r.headers_mut().insert(header::ETAG, v);
    }
    r.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("private, no-cache"));
    Ok(r)
}

/// `GET timeline/calendar`.
async fn calendar_route(State(ctx): State<Ctx>, h: HeaderMap, uri: Uri) -> Result<Json<CalendarMonth>, Fail> {
    let user = user_of(&h)?;
    let p = query_pairs(&uri);
    let filter = filter_of(&p);
    let cams = ids(&playable(&ctx, &user, &filter.cameras)?);
    let tz = nas_zone();
    let now = now_ms();
    let (y, m) = match q::<String>(&p, "month") {
        Some(s) => calendar::parse_month(&s).ok_or_else(|| bad("month must be YYYY-MM"))?,
        None => calendar::month_of(&tz, now),
    };
    Ok(Json(with_db(&ctx, move |c| calendar::month(c, &clips::Sel { cameras: &cams, filter: &filter, user: &user, now_ms: now }, y, m, &tz)).await?))
}

/// `GET events/next`.
async fn next_route(State(ctx): State<Ctx>, h: HeaderMap, uri: Uri) -> Result<Json<NextClip>, Fail> {
    let user = user_of(&h)?;
    let p = query_pairs(&uri);
    let filter = filter_of(&p);
    let cams = playable(&ctx, &user, &filter.cameras)?;
    let t: u64 = q(&p, "t").ok_or_else(|| bad("t (Unix ms) is needed"))?;
    let fwd = match q::<String>(&p, "dir").as_deref() {
        None | Some("next") => true,
        Some("prev") => false,
        Some(_) => return Err(bad("dir must be next or prev")),
    };
    let names = cams.clone();
    let now = now_ms();
    let mut clip = with_db(&ctx, move |c| clips::next(c, &clips::Sel { cameras: &ids(&cams), filter: &filter, user: &user, now_ms: now }, t, fwd)).await?;
    if let Some(k) = &mut clip {
        k.camera = names.iter().find(|c| c.0 == k.camera_id).map(|c| c.1.clone()).unwrap_or_default();
    }
    Ok(Json(NextClip { clip }))
}

/// `POST events/review`.
async fn review_route(State(ctx): State<Ctx>, h: HeaderMap, Json(body): Json<ReviewInput>) -> Result<Json<ReviewResult>, Fail> {
    let user = user_of(&h)?;
    if body.ids.len() > REVIEW_IDS_MAX {
        return Err(bad(format!("at most {REVIEW_IDS_MAX} ids")));
    }
    let asked = body.range.as_ref().map(|r| r.filter.cameras.clone()).unwrap_or_default();
    let cams = ids(&playable(&ctx, &user, &asked)?);
    if let Some(r) = &body.range
        && r.to_ms <= r.from_ms
    {
        return Err(bad("the range's to_ms must be after from_ms"));
    }
    let now = now_ms();
    let changed = with_db(&ctx, move |c| {
        let mut ids = body.ids.clone();
        if let Some(r) = &body.range {
            ids.extend(clips::ids_in(c, &clips::Sel { cameras: &cams, filter: &r.filter, user: &user, now_ms: now }, r.from_ms, r.to_ms)?);
        }
        clips::review_ids(c, &cams, &user, &ids, body.reviewed, now)
    })
    .await?;
    Ok(Json(ReviewResult { changed }))
}

/// `GET locks`.
async fn locks_list(State(ctx): State<Ctx>, h: HeaderMap, uri: Uri) -> Result<Json<LockList>, Fail> {
    let user = user_of(&h)?;
    let p = query_pairs(&uri);
    let cams = ids(&playable(&ctx, &user, &[])?);
    let admin = rights::is_admin(&ctx.access, &user);
    let (from, to) = (q(&p, "from"), q(&p, "to"));
    let now = now_ms();
    let all = with_db(&ctx, move |c| locks::list(c, from, to, now)).await?;
    Ok(Json(LockList { locks: all.into_iter().filter_map(|l| if admin { Some(l) } else { locks::seen_by(l, &cams) }).collect() }))
}

/// `POST locks`.
async fn lock_create(State(ctx): State<Ctx>, h: HeaderMap, Json(body): Json<LockInput>) -> Result<Json<LockInfo>, Fail> {
    let user = user_of(&h)?;
    let now = now_ms();
    locks::check(&body, now, true).map_err(bad)?;
    if body.cameras.is_empty() {
        if !rights::is_admin(&ctx.access, &user) {
            return Err(forbidden("locking every camera"));
        }
    } else {
        for &id in &body.cameras {
            if !rights_on(&ctx, &user, id)?.export {
                return Err(forbidden(&format!("locking camera {id}")));
            }
        }
    }
    let l = with_db(&ctx, move |c| {
        let l = locks::insert(c, &body, &user, now)?;
        let detail = format!("lock {}", l.id);
        if l.cameras.is_empty() {
            audit::record(c, now, &user, AuditAction::Lock, None, Some(l.from_ms), Some(l.to_ms), &detail)?;
        }
        for &cam in &l.cameras {
            audit::record(c, now, &user, AuditAction::Lock, Some(cam), Some(l.from_ms), Some(l.to_ms), &detail)?;
        }
        Ok(l)
    })
    .await?;
    tracing::info!("lock {} taken by {}", l.id, l.by_user);
    Ok(Json(l))
}

/// The lock `id` if `user` may change it (its author or an administrator).
async fn own_lock(ctx: &Ctx, user: &str, id: u64) -> Result<LockInfo, Fail> {
    let l = with_db(ctx, move |c| locks::get(c, id)).await?.ok_or_else(|| not_found("lock"))?;
    if l.by_user == user || rights::is_admin(&ctx.access, user) {
        return Ok(l);
    }
    let cams = ids(&playable(ctx, user, &[])?);
    if locks::visible(&l, &cams) { Err(forbidden("changing another user's lock")) } else { Err(not_found("lock")) }
}

/// `PUT locks/{id}`: note and expiry.
async fn lock_update(State(ctx): State<Ctx>, h: HeaderMap, Path(id): Path<u64>, Json(body): Json<LockInput>) -> Result<Json<LockInfo>, Fail> {
    let user = user_of(&h)?;
    locks::check(&body, now_ms(), false).map_err(bad)?;
    own_lock(&ctx, &user, id).await?;
    let l = with_db(&ctx, move |c| locks::update(c, id, &body.note, body.expires_ms)).await?.ok_or_else(|| not_found("lock"))?;
    Ok(Json(l))
}

/// `DELETE locks/{id}`.
async fn lock_delete(State(ctx): State<Ctx>, h: HeaderMap, Path(id): Path<u64>) -> Result<StatusCode, Fail> {
    let user = user_of(&h)?;
    let l = own_lock(&ctx, &user, id).await?;
    let now = now_ms();
    let who = user.clone();
    with_db(&ctx, move |c| {
        if locks::delete(c, id)? {
            let detail = format!("lock {id}");
            if l.cameras.is_empty() {
                audit::record(c, now, &who, AuditAction::Unlock, None, Some(l.from_ms), Some(l.to_ms), &detail)?;
            }
            for &cam in &l.cameras {
                audit::record(c, now, &who, AuditAction::Unlock, Some(cam), Some(l.from_ms), Some(l.to_ms), &detail)?;
            }
        }
        Ok(())
    })
    .await?;
    tracing::info!("lock {id} removed by {user}");
    // the cameras stopped at their own limit are looked at again
    let rec = ctx.pipeline.recorder.clone();
    tokio::task::spawn_blocking(move || rec.recheck_stopped());
    Ok(StatusCode::NO_CONTENT)
}

/// `GET audit` (administrators).
async fn audit_route(State(ctx): State<Ctx>, h: HeaderMap, uri: Uri) -> Result<Json<AuditList>, Fail> {
    let user = user_of(&h)?;
    if !rights::is_admin(&ctx.access, &user) {
        return Err(forbidden("the audit"));
    }
    let p = query_pairs(&uri);
    let before: Option<u64> = q(&p, "before");
    let limit = q::<u32>(&p, "limit").unwrap_or(AUDIT_DEFAULT).clamp(1, AUDIT_MAX);
    let who: Option<String> = q(&p, "user");
    let camera: Option<u64> = q(&p, "camera");
    let entries = with_db(&ctx, move |c| audit::list(c, before, limit, who.as_deref(), camera)).await?;
    let next_before = (entries.len() == limit as usize).then(|| entries.last().map(|e| e.id)).flatten();
    Ok(Json(AuditList { entries, next_before }))
}

/// The routes of this module (merged by `api::routes`).
pub(crate) fn routes() -> Router<Ctx> {
    Router::new()
        .route(&path("timeline/day"), get(day_route))
        .route(&path("timeline/calendar"), get(calendar_route))
        .route(&path("events/next"), get(next_route))
        .route(&path("events/review"), post(review_route))
        .route(&path("locks"), get(locks_list).post(lock_create))
        .route(&path("locks/{id}"), put(lock_update).delete(lock_delete))
        .route(&path("audit"), get(audit_route))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_filter_keys_are_read() {
        let u: Uri = "/x/events?cameras=3%2C1&camera=2&kinds=motion,manual&unreviewed=1&locked=true&x=1".parse().unwrap();
        let p = query_pairs(&u);
        assert_eq!(filter_of(&p), ClipFilter { cameras: vec![1, 2, 3], kinds: vec!["motion".into(), "manual".into()], unreviewed: true, locked: true });
        assert_eq!(filter_of(&query_pairs(&"/x/events".parse().unwrap())), ClipFilter::default());
        assert_eq!(q::<u64>(&p, "camera"), Some(2));
        assert_eq!(q::<u64>(&p, "kinds"), None);
        assert!(!flag(&query_pairs(&"/x?unreviewed=0".parse().unwrap()), "unreviewed"));
    }
}
