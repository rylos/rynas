//! The alerts' routes (`docs/surveillance/v5-work-packages.md` "Routes", package A).
//!
//! | Method | Path | Who |
//! |---|---|---|
//! | GET/POST | `alerts/rules` | administrators |
//! | PUT/DELETE | `alerts/rules/{id}` | administrators |
//! | GET/POST | `alerts/snoozes` | `alerts` right on the camera (`everyone`: administrators) |
//! | DELETE | `alerts/snoozes/{id}` | its user; administrators for one for everyone |
//! | GET | `alerts/history?before&limit&camera` | `alerts` right per camera |
//! | POST | `alerts/history/{id}/resend` | administrators (its audience), `alerts` right (self only) |
//! | GET | `alerts/{id}/snapshot.jpg` | `alerts`, `live` or `playback` on the camera |
//! | GET | `events/counts?from&to&bucket` + `ClipFilter` | `playback` per camera |
//! | GET | `internal/feed` | root |

use axum::extract::{Path, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use axum::{Json, Router};
use rynas_api_types::error_codes;
use rynas_api_types::surveillance::{
    ALERT_COOLDOWN_MAX_S, ALERT_COUNT_MAX, ALERT_OFFLINE_MAX_MIN, ALERT_WINDOW_MAX_S, AlertHistory, AlertProblem, AlertRule, AlertRuleInput, AlertRuleList, CountBucket, EventCounts, EventKind, SNOOZE_MAX_MS,
    Snooze, SnoozeInput, SnoozeList, SnoozePreset,
};

use super::store;
use crate::api::path;
use crate::camera::rights;
use crate::drivers::now_ms;
use crate::server::{Ctx, Fail, user_of, with_db};
use crate::timeline::{bad, filter_of, forbidden, nas_zone, not_found, playable, q, query_pairs};

/// Most rules.
pub const RULES_MAX: usize = 100;
/// Longest rule name, characters.
pub const NAME_MAX: usize = 80;
/// History page: default and most.
pub const PAGE_DEFAULT: u32 = 50;
pub const PAGE_MAX: u32 = 200;
/// Most names in an audience list.
const AUDIENCE_MAX: usize = 100;

fn admin(ctx: &Ctx, user: &str, what: &str) -> Result<(), Fail> {
    if rights::is_admin(&ctx.access, user) { Ok(()) } else { Err(forbidden(what)) }
}

/// The cameras `user` gets alerts of (`None`: every one, an administrator).
fn alert_cameras(ctx: &Ctx, user: &str) -> Option<Vec<u64>> {
    if rights::is_admin(&ctx.access, user) {
        return None;
    }
    let grants = ctx.registry.grants();
    Some(ctx.registry.list().into_iter().map(|e| e.camera.id).filter(|&id| rights::rights(&ctx.access, &grants, user, id).alerts).collect())
}

fn may_alerts(ctx: &Ctx, user: &str, camera: u64) -> bool {
    ctx.registry.contains(camera) && rights::rights(&ctx.access, &ctx.registry.grants(), user, camera).alerts
}

/// Checks and tidies a rule. `stored`: the rule it replaces; a camera or a user it already
/// names passes though deleted since, or the rule could not even be switched off.
fn check(ctx: &Ctx, r: &mut AlertRuleInput, stored: Option<&AlertRuleInput>) -> Result<(), Fail> {
    r.name = r.name.trim().to_string();
    let n = r.name.chars().count();
    if n == 0 || n > NAME_MAX || r.name.chars().any(char::is_control) {
        return Err(bad(format!("the name must have 1 to {NAME_MAX} characters")));
    }
    if r.count == 0 || r.count > ALERT_COUNT_MAX {
        return Err(bad(format!("count must be 1 to {ALERT_COUNT_MAX}")));
    }
    if r.window_s > ALERT_WINDOW_MAX_S || (r.count > 1 && r.window_s == 0) {
        return Err(bad(format!("window_s must be 1 to {ALERT_WINDOW_MAX_S} with a count above 1")));
    }
    if r.cooldown_s > ALERT_COOLDOWN_MAX_S {
        return Err(bad(format!("cooldown_s must be at most {ALERT_COOLDOWN_MAX_S}")));
    }
    if r.kinds.iter().any(|k| matches!(k, EventKind::VideoLoss | EventKind::Manual)) {
        return Err(bad("video loss and manual recordings do not fire alerts"));
    }
    r.kinds.sort_by_key(|k| store::kind_str(*k));
    r.kinds.dedup();
    r.cameras.sort_unstable();
    r.cameras.dedup();
    if let Some(c) = r.cameras.iter().find(|c| !ctx.registry.contains(**c) && !stored.is_some_and(|s| s.cameras.contains(c))) {
        return Err(bad(format!("no camera {c}")));
    }
    if let Some(s) = &mut r.schedule {
        s.days &= 0x7f;
        if s.days == 0 || s.from_min >= 1440 || s.to_min >= 1440 {
            return Err(bad("the schedule needs a day and minutes 0 to 1439"));
        }
    }
    let a = &mut r.audience;
    a.users.sort();
    a.users.dedup();
    a.groups.sort();
    a.groups.dedup();
    if a.users.len() > AUDIENCE_MAX || a.groups.len() > AUDIENCE_MAX {
        return Err(bad(format!("at most {AUDIENCE_MAX} users and groups")));
    }
    if let Some(u) = a.users.iter().find(|u| ctx.access.user(u).is_none() && !stored.is_some_and(|s| s.audience.users.contains(u))) {
        return Err(bad(format!("no user {u}")));
    }
    if a.groups.iter().any(|g| g.is_empty() || g.len() > 64 || g.chars().any(char::is_control)) {
        return Err(bad("a group name is not valid"));
    }
    if !r.push && !r.notify {
        return Err(bad("a rule needs push or notify"));
    }
    if r.problems.iter().any(|p| !AlertProblem::RULE.contains(p)) {
        return Err(bad("problems may name offline, disk_full, rotation, limit_reached and camera_restarted"));
    }
    r.problems.sort_by_key(|p| p.as_str());
    r.problems.dedup();
    if r.offline_min == 0 || r.offline_min > ALERT_OFFLINE_MAX_MIN {
        return Err(bad(format!("offline_min must be 1 to {ALERT_OFFLINE_MAX_MIN}")));
    }
    if !r.events && r.problems.is_empty() {
        return Err(bad("a rule needs camera events or a camera problem"));
    }
    Ok(())
}

/// The rules changed (`id`: this one): the evaluator follows.
async fn reload(ctx: &Ctx, id: Option<u64>) -> Result<(), Fail> {
    let generation = super::next_generation();
    let rules = with_db(ctx, store::rules).await?;
    ctx.alerts.set_rules(generation, rules, id);
    Ok(())
}

async fn rules_list(State(ctx): State<Ctx>, h: HeaderMap) -> Result<Json<AlertRuleList>, Fail> {
    let user = user_of(&h)?;
    admin(&ctx, &user, "the alert rules")?;
    Ok(Json(AlertRuleList { rules: with_db(&ctx, store::rules).await? }))
}

async fn rule_create(State(ctx): State<Ctx>, h: HeaderMap, Json(mut body): Json<AlertRuleInput>) -> Result<Json<AlertRule>, Fail> {
    let user = user_of(&h)?;
    admin(&ctx, &user, "the alert rules")?;
    check(&ctx, &mut body, None)?;
    let now = now_ms();
    let r = with_db(&ctx, move |c| {
        let n: i64 = c.query_row("SELECT COUNT(*) FROM alert_rule", [], |r| r.get(0)).map_err(|e| e.to_string())?;
        if n as usize >= RULES_MAX { Ok(None) } else { store::insert_rule(c, &body, now, false).map(Some) }
    })
    .await?
    .ok_or_else(|| bad(format!("at most {RULES_MAX} rules")))?;
    reload(&ctx, Some(r.id)).await?;
    tracing::info!("alert rule {} made by {user}", r.id);
    Ok(Json(r))
}

async fn rule_update(State(ctx): State<Ctx>, h: HeaderMap, Path(id): Path<u64>, Json(mut body): Json<AlertRuleInput>) -> Result<Json<AlertRule>, Fail> {
    let user = user_of(&h)?;
    admin(&ctx, &user, "the alert rules")?;
    let stored = with_db(&ctx, move |c| store::rule(c, id)).await?.ok_or_else(|| not_found("alert rule"))?;
    check(&ctx, &mut body, Some(&stored.rule))?;
    let r = with_db(&ctx, move |c| store::update_rule(c, id, &body)).await?.ok_or_else(|| not_found("alert rule"))?;
    reload(&ctx, Some(id)).await?;
    tracing::info!("alert rule {id} changed by {user}");
    Ok(Json(r))
}

async fn rule_delete(State(ctx): State<Ctx>, h: HeaderMap, Path(id): Path<u64>) -> Result<StatusCode, Fail> {
    let user = user_of(&h)?;
    admin(&ctx, &user, "the alert rules")?;
    if !with_db(&ctx, move |c| store::delete_rule(c, id)).await? {
        return Err(not_found("alert rule"));
    }
    reload(&ctx, Some(id)).await?;
    tracing::info!("alert rule {id} deleted by {user}");
    Ok(StatusCode::NO_CONTENT)
}

/// The snoozes `user` sees: their own and those for everyone on cameras they get alerts of.
fn visible_snooze(ctx: &Ctx, user: &str, s: &Snooze, cams: &Option<Vec<u64>>) -> bool {
    if !s.everyone {
        return s.user == user;
    }
    match (cams, s.camera_id) {
        (None, _) => true,
        (Some(c), Some(id)) => c.contains(&id),
        (Some(c), None) => !c.is_empty() || ctx.access.user(user).is_some(),
    }
}

async fn snoozes_list(State(ctx): State<Ctx>, h: HeaderMap) -> Result<Json<SnoozeList>, Fail> {
    let user = user_of(&h)?;
    let now = now_ms();
    let all = with_db(&ctx, move |c| store::snoozes(c, now)).await?;
    let cams = alert_cameras(&ctx, &user);
    Ok(Json(SnoozeList { snoozes: all.into_iter().filter(|s| visible_snooze(&ctx, &user, s, &cams)).collect() }))
}

/// The end of a snooze asked at `now`.
pub fn snooze_until(body: &SnoozeInput, tz: &jiff::tz::TimeZone, now: u64) -> Result<u64, Fail> {
    let until = match (body.preset, body.until_ms) {
        (Some(SnoozePreset::RestOfDay), None) => {
            let today = super::counts::date_of(tz, now);
            let next = today.tomorrow().ok().and_then(|d| d.to_zoned(tz.clone()).ok()).ok_or_else(|| bad("the end of the day could not be computed"))?;
            next.timestamp().as_millisecond().max(0) as u64
        }
        (Some(p), None) => now + p.seconds().unwrap_or(0) * 1000,
        (None, Some(u)) => u,
        _ => return Err(bad("give a preset or until_ms")),
    };
    if until <= now || until > now + SNOOZE_MAX_MS {
        return Err(bad("a snooze ends within 7 days"));
    }
    Ok(until)
}

async fn snooze_create(State(ctx): State<Ctx>, h: HeaderMap, Json(body): Json<SnoozeInput>) -> Result<Json<Snooze>, Fail> {
    let user = user_of(&h)?;
    if ctx.access.user(&user).is_none() {
        return Err(forbidden("snoozing alerts"));
    }
    if body.everyone {
        admin(&ctx, &user, "a snooze for everyone")?;
    }
    if let Some(cam) = body.camera_id {
        let r = crate::timeline::rights_on(&ctx, &user, cam)?;
        if !r.alerts {
            return Err(forbidden("the alerts of this camera"));
        }
    }
    let now = now_ms();
    let until = snooze_until(&body, &nas_zone(), now)?;
    let who = user.clone();
    let s = with_db(&ctx, move |c| store::put_snooze(c, &who, body.camera_id, body.everyone, until, now)).await?;
    tracing::info!("alerts snoozed by {user} until {until}");
    Ok(Json(s))
}

async fn snooze_delete(State(ctx): State<Ctx>, h: HeaderMap, Path(id): Path<u64>) -> Result<StatusCode, Fail> {
    let user = user_of(&h)?;
    let s = with_db(&ctx, move |c| store::snooze(c, id)).await?.ok_or_else(|| not_found("snooze"))?;
    let allowed = if s.everyone { rights::is_admin(&ctx.access, &user) } else { s.user == user };
    if !allowed {
        // another user's snooze is not there for this one
        return Err(not_found("snooze"));
    }
    with_db(&ctx, move |c| store::delete_snooze(c, id)).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn history(State(ctx): State<Ctx>, h: HeaderMap, uri: Uri) -> Result<Json<AlertHistory>, Fail> {
    let user = user_of(&h)?;
    let p = query_pairs(&uri);
    let before: Option<u64> = q(&p, "before");
    let limit = q::<u32>(&p, "limit").unwrap_or(PAGE_DEFAULT).clamp(1, PAGE_MAX);
    let mut cams = alert_cameras(&ctx, &user);
    if let Some(cam) = q::<u64>(&p, "camera") {
        if !ctx.registry.contains(cam) || !may_alerts(&ctx, &user, cam) {
            return Err(not_found("camera"));
        }
        cams = Some(vec![cam]);
    }
    let rows = with_db(&ctx, move |c| store::history(c, cams.as_deref(), before, limit)).await?;
    let next_before = (rows.len() == limit as usize).then(|| rows.last().map(|r| r.rec.id)).flatten();
    let alerts = rows
        .into_iter()
        .map(|mut r| {
            r.rec.suppressed = r.rec.suppressed.max(ctx.alerts.suppressed_of(r.rec.id));
            r.rec
        })
        .collect();
    Ok(Json(AlertHistory { alerts, next_before }))
}

async fn resend(State(ctx): State<Ctx>, h: HeaderMap, Path(id): Path<u64>) -> Result<Json<rynas_api_types::surveillance::AlertRecord>, Fail> {
    let user = user_of(&h)?;
    let row = with_db(&ctx, move |c| store::alert(c, id)).await?.ok_or_else(|| not_found("alert"))?;
    let cam = row.rec.camera_id;
    if !may_alerts(&ctx, &user, cam) {
        return Err(not_found("alert"));
    }
    let mut n = super::feed::notice(&row, ctx.alerts.suppressed_of(id));
    n.resend = true;
    if rights::is_admin(&ctx.access, &user) {
        // its audience as stored, still holding the right
        n.recipients.retain(|u| may_alerts(&ctx, u, cam));
        if !n.push || n.recipients.is_empty() {
            n.recipients.clear();
            n.push = false;
        }
    } else {
        n.recipients = vec![user.clone()];
        n.push = true;
        n.notify = false;
    }
    if !n.push && !n.notify {
        return Err(bad("this alert has nobody to go to"));
    }
    if !ctx.alerts.feed_connected() {
        return Err(Fail(StatusCode::SERVICE_UNAVAILABLE, error_codes::BACKEND_UNAVAILABLE, "the notifications are not connected".into()));
    }
    with_db(&ctx, move |c| store::add_resent(c, id)).await?;
    if !ctx.alerts.feed_push(n) {
        return Err(Fail(StatusCode::SERVICE_UNAVAILABLE, error_codes::BACKEND_UNAVAILABLE, "the notifications are not connected".into()));
    }
    tracing::info!("alert {id} sent again by {user}");
    let mut row = with_db(&ctx, move |c| store::alert(c, id)).await?.ok_or_else(|| not_found("alert"))?;
    row.rec.suppressed = row.rec.suppressed.max(ctx.alerts.suppressed_of(id));
    Ok(Json(row.rec))
}

async fn snapshot(State(ctx): State<Ctx>, h: HeaderMap, Path(id): Path<u64>) -> Result<Response, Fail> {
    let user = user_of(&h)?;
    let row = with_db(&ctx, move |c| store::alert(c, id)).await?.ok_or_else(|| not_found("alert"))?;
    let cam = row.rec.camera_id;
    // a camera removed with its recordings kept still has its alerts' pictures
    let r = if ctx.registry.playable(cam) { rights::rights(&ctx.access, &ctx.registry.grants(), &user, cam) } else { Default::default() };
    if !(r.alerts || r.live || r.playback) || !row.rec.snapshot {
        return Err(not_found("alert"));
    }
    let Some(p) = ctx.alerts.snapshot_path(id) else { return Err(not_found("alert")) };
    let bytes = tokio::fs::read(p).await.map_err(|_| not_found("alert"))?;
    let mut resp = bytes.into_response();
    resp.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static("image/jpeg"));
    resp.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("private, max-age=86400, immutable"));
    Ok(resp)
}

async fn counts(State(ctx): State<Ctx>, h: HeaderMap, uri: Uri) -> Result<Json<EventCounts>, Fail> {
    let user = user_of(&h)?;
    let p = query_pairs(&uri);
    let filter = filter_of(&p);
    let cams: Vec<u64> = playable(&ctx, &user, &filter.cameras)?.into_iter().map(|c| c.0).collect();
    let bucket = match q::<String>(&p, "bucket").as_deref() {
        None | Some("day") => CountBucket::Day,
        Some("week") => CountBucket::Week,
        Some(_) => return Err(bad("bucket must be day or week")),
    };
    let tz = nas_zone();
    let now = now_ms();
    let (df, dt) = super::counts::default_range(&tz, bucket, now);
    let bound = |key: &str, d| -> Result<jiff::civil::Date, Fail> {
        match q::<String>(&p, key) {
            None => Ok(d),
            Some(s) => super::counts::parse_bound(&tz, &s).ok_or_else(|| bad(format!("{key} must be YYYY-MM-DD or Unix ms"))),
        }
    };
    let (from, to) = (bound("from", df)?, bound("to", dt)?);
    if to < from || from.until(to).map_or(true, |s| i64::from(s.get_days()) >= super::counts::RANGE_MAX_DAYS) {
        return Err(bad(format!("from and to must make a range of at most {} days", super::counts::RANGE_MAX_DAYS)));
    }
    let out = with_db(&ctx, move |c| {
        super::counts::counts(c, &crate::timeline::clips::Sel { cameras: &cams, filter: &filter, user: &user, now_ms: now }, &tz, bucket, from, to)
    })
    .await?;
    Ok(Json(out))
}

async fn feed(State(ctx): State<Ctx>) -> Response {
    let alerts = ctx.alerts.clone();
    alerts.feed_connect(ctx)
}

pub fn routes() -> Router<Ctx> {
    Router::new()
        .route(&path("alerts/rules"), get(rules_list).post(rule_create))
        .route(&path("alerts/rules/{id}"), put(rule_update).delete(rule_delete))
        .route(&path("alerts/snoozes"), get(snoozes_list).post(snooze_create))
        .route(&path("alerts/snoozes/{id}"), axum::routing::delete(snooze_delete))
        .route(&path("alerts/history"), get(history))
        .route(&path("alerts/history/{id}/resend"), post(resend))
        .route(&path("alerts/{id}/snapshot.jpg"), get(snapshot))
        .route(&path("events/counts"), get(counts))
}

pub fn internal_routes() -> Router<Ctx> {
    Router::new().route(&path("internal/feed"), get(feed))
}
