//! Cameras: CRUD, status and health, probe, setup checks, snapshot, walk test
//! (`docs/surveillance/01-architecture.md` "V1 API"). Every handler takes the user from
//! `x-rynas-user` and checks the rights with `crate::camera::rights` (administrators all; a
//! camera the user has no right on answers 404, as if it did not exist; a right short of the
//! one needed answers 403).
//!
//! **Owner: work package F.**
//!
//! Index work goes through `crate::server::with_db` (blocking pool), then the registry; the
//! supervisor restarts a camera's source when its address, protocol, enabled state or
//! effective event source change; `Activity::set_enabled` follows every change.
//!
//! **Walk test (long-poll).** `POST cameras/{id}/walk-test` starts listening (the camera's
//! source runs for the test even when the camera is disabled); `GET
//! cameras/{id}/walk-test?after=<ms>&wait=<s>` answers at once without `wait`, else as soon as
//! an event newer than `after` (the newest `received_ms` the client has) arrives, the test
//! ends, or `wait` seconds (at most [`WALK_WAIT_MAX_S`]) pass; the interface loops on it.
//! Chosen over a WebSocket: it goes through rynas-web's plain proxy path, the answer is the
//! same `WalkTest` as without waiting, and an open request already keeps the daemon up.

use std::time::Duration;

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use rynas_api_types::error_codes;
use rynas_api_types::surveillance::{
    AuditAction, Camera, CameraAddress, CameraCreated, CameraDriver, CameraHealth, CameraInput, CameraList, CameraRestart, CameraRights, CameraSummary, HealthList,
    ProbeResult, RemoveCameraQuery, RemoveRecordings, RemovedCamera, SetupChecks, StreamRole, WalkTest, WalkTestStart,
};

use super::path;
use super::settings::{check_folder, check_override, forbidden, invalid};
use crate::camera::supervisor::target_of;
use crate::camera::{Entry, rights, store};
use crate::drivers::{DriverError, now_ms};
use crate::server::{Ctx, Fail, user_of, with_db};

/// A walk test listens this long unless asked otherwise, seconds.
pub const WALK_DEFAULT_S: u32 = 120;
/// Longest walk test, seconds.
pub const WALK_MAX_S: u32 = 600;
/// Longest wait of one walk-test read, seconds.
pub const WALK_WAIT_MAX_S: u64 = 25;

fn no_camera() -> Fail {
    Fail(StatusCode::NOT_FOUND, error_codes::NOT_FOUND, "no such camera".into())
}

/// A camera's answer failed (the message is the driver's, redacted).
fn camera_failed(e: &DriverError) -> Fail {
    Fail(StatusCode::BAD_GATEWAY, error_codes::BAD_GATEWAY, e.to_string())
}

/// The camera and the user's rights on it; 404 when it does not exist or the user has none.
fn visible(ctx: &Ctx, user: &str, id: u64) -> Result<(Entry, CameraRights), Fail> {
    let e = ctx.registry.get(id).ok_or_else(no_camera)?;
    let r = rights::rights(&ctx.access, &ctx.registry.grants(), user, id);
    if r.any() { Ok((e, r)) } else { Err(no_camera()) }
}

/// [`visible`], and `manage` on it (403 without).
fn managed(ctx: &Ctx, user: &str, id: u64, what: &str) -> Result<Entry, Fail> {
    let (e, r) = visible(ctx, user, id)?;
    if r.manage { Ok(e) } else { Err(forbidden(what)) }
}

/// The camera as the API shows it (whether rynasd delivered credentials, never them).
fn shown(ctx: &Ctx, e: &Entry) -> Camera {
    let mut c = e.camera.clone();
    c.credentials_set = ctx.secrets.has(c.id);
    c
}

fn bad_text(s: &str) -> bool {
    s.chars().any(|c| c.is_whitespace() || c.is_control())
}

/// A path (and query) of the camera: no host, no credentials.
fn check_path(p: &str, what: &str) -> Result<(), String> {
    let lower = p.to_ascii_lowercase();
    let creds = ["pwd=", "password=", "passwd="].iter().any(|k| lower.contains(&format!("?{k}")) || lower.contains(&format!("&{k}")));
    if !p.starts_with('/') || p.len() > 1024 || bad_text(p) || p.contains("://") || p.contains('@') || creds {
        return Err(format!("{what} must be a path (and query) without host or credentials"));
    }
    Ok(())
}

/// What a user may set on a camera (D-SV-CAMHOST: host and ports as typed, no scheme, no
/// port in the host, paths only).
pub(crate) fn check_input(i: &CameraInput) -> Result<(), String> {
    let n = i.name.trim();
    if n.is_empty() || n.chars().count() > 64 || n.chars().any(char::is_control) {
        return Err("the name must have 1 to 64 characters".into());
    }
    let a = &i.address;
    let h = a.host.as_str();
    if h.is_empty() || h.len() > 253 || bad_text(h) || h.contains("://") || h.chars().any(|c| "/@?#\\".contains(c)) || h.matches(':').count() == 1 {
        return Err("the host must be a name or an address, without scheme, port or path".into());
    }
    if a.http_port == 0 || [a.https_port, a.onvif_port, a.rtsp_port].contains(&Some(0)) {
        return Err("ports must be between 1 and 65535".into());
    }
    if let Some(p) = &a.onvif_path {
        check_path(p, "the ONVIF path")?;
    }
    for role in [StreamRole::Main, StreamRole::Sub] {
        if i.streams.iter().filter(|s| s.role == role).count() > 1 {
            return Err(format!("one {role:?} stream at most"));
        }
    }
    for s in &i.streams {
        check_path(&s.url_path, "a stream URL")?;
    }
    check_override(&i.overrides)
}

/// `GET cameras`: the cameras the user has any right on, with those rights and the health
/// colour.
async fn list(State(ctx): State<Ctx>, h: HeaderMap) -> Result<Json<CameraList>, Fail> {
    let user = user_of(&h)?;
    let grants = ctx.registry.grants();
    let now = now_ms();
    let cameras = ctx
        .registry
        .list()
        .into_iter()
        .filter_map(|e| {
            let r = rights::rights(&ctx.access, &grants, &user, e.camera.id);
            r.any().then_some((e, r))
        })
        .map(|(e, rights)| {
            let h = ctx.registry.health(e.camera.id, now).unwrap_or_default();
            let c = e.camera;
            CameraSummary { id: c.id, name: c.name, enabled: c.enabled, vendor: c.vendor, model: c.model, state: h.state, events: c.event_driver, level: h.level, rights }
        })
        .collect();
    // removed cameras kept for their recordings: for whoever may play them back
    let gone: Vec<(u64, String, u64, CameraRights)> = ctx
        .registry
        .removed_list()
        .into_iter()
        .filter_map(|(id, name, at)| {
            let r = rights::rights(&ctx.access, &grants, &user, id);
            let r = CameraRights { live: false, ptz: false, alerts: false, ..r };
            r.playback.then_some((id, name, at, r))
        })
        .collect();
    let removed = if gone.is_empty() {
        Vec::new()
    } else {
        let bytes: std::collections::HashMap<u64, u64> = with_db(&ctx, store::removed).await?.into_iter().map(|(id, _, _, b)| (id, b)).collect();
        gone.into_iter().map(|(id, name, removed_ms, rights)| RemovedCamera { id, name, removed_ms, bytes: bytes.get(&id).copied().unwrap_or(0), rights }).collect()
    };
    Ok(Json(CameraList { cameras, removed }))
}

/// `POST cameras` (administrators).
async fn create(State(ctx): State<Ctx>, h: HeaderMap, Json(mut input): Json<CameraInput>) -> Result<Json<CameraCreated>, Fail> {
    let user = user_of(&h)?;
    if !rights::is_admin(&ctx.access, &user) {
        return Err(forbidden("adding cameras"));
    }
    input.name = input.name.trim().to_string();
    check_input(&input).map_err(invalid)?;
    check_folder(&ctx, input.overrides.folder_id.unwrap_or(0))?;
    // the wizard's test has just probed this address: kept as the first probe (offers, clock,
    // pin, findings), so the first source starts without probing the camera again
    let probed = ctx.recent_probes.take(&input.address, now_ms());
    let kept = probed.clone();
    let cam = with_db(&ctx, move |c| {
        let id = store::insert(c, &input)?;
        // V5: the first camera brings the default alert rule (works with zero setup)
        crate::alerts::ensure_default_rule(c)?;
        if let Some(r) = &kept {
            store::set_probed(c, id, r)?;
        }
        store::one(c, id)?.ok_or_else(|| format!("camera {id} not found after its insert"))
    })
    .await?;
    let id = cam.id;
    ctx.registry.upsert(cam, Some(probed.as_ref().map(|r| r.event_sources.clone()).unwrap_or_default()));
    if let Some(r) = probed {
        let at = now_ms();
        ctx.registry.update(id, |x| x.tracker.set_findings(r.findings, at));
    }
    ctx.activity.set_enabled(ctx.registry.enabled());
    ctx.supervisor.start(id);
    ctx.mqtt.cameras_changed();
    tracing::info!("camera {id} added by {user}");
    Ok(Json(CameraCreated { id }))
}

/// `GET cameras/{id}` (any right).
async fn get_one(State(ctx): State<Ctx>, h: HeaderMap, Path(id): Path<u64>) -> Result<Json<Camera>, Fail> {
    let user = user_of(&h)?;
    let (e, _) = visible(&ctx, &user, id)?;
    Ok(Json(shown(&ctx, &e)))
}

/// `PUT cameras/{id}` (`manage`; an administrator to change where the credentials go, which
/// drops them: [`credentials_move`]).
async fn update(State(ctx): State<Ctx>, h: HeaderMap, Path(id): Path<u64>, Json(mut input): Json<CameraInput>) -> Result<Json<Camera>, Fail> {
    let user = user_of(&h)?;
    let old = managed(&ctx, &user, id, "editing this camera")?;
    input.name = input.name.trim().to_string();
    check_input(&input).map_err(invalid)?;
    check_folder(&ctx, input.overrides.folder_id.unwrap_or(0))?;
    let moved = credentials_move(&old.camera.address, &input.address);
    if moved && !rights::is_admin(&ctx.access, &user) {
        return Err(forbidden("changing where this camera's credentials are sent"));
    }
    let saved = with_db(&ctx, move |c| {
        if !store::update(c, id, &input)? {
            return Ok(None);
        }
        if moved {
            store::set_creds_revoked(c, id, now_ms())?;
        }
        let Some(cam) = store::one(c, id)? else { return Ok(None) };
        Ok(Some((cam, store::offers_of(c, id)?)))
    })
    .await?;
    let Some((cam, offers)) = saved else { return Err(no_camera()) };
    if moved && ctx.secrets.forget(id) {
        tracing::info!("camera {id}: address changed by {user}: its credentials dropped until they are set again");
    }
    let o = &old.camera;
    let restart = o.address != cam.address
        || o.enabled != cam.enabled
        || o.control != cam.control
        || o.effective.event_source != cam.effective.event_source
        || old.offers != offers;
    ctx.registry.upsert(cam, Some(offers));
    ctx.activity.set_enabled(ctx.registry.enabled());
    if restart {
        ctx.supervisor.start(id);
    }
    // V5: Home Assistant sees the new name and record mode at once
    ctx.mqtt.cameras_changed();
    let o = &old.camera.effective;
    if ctx.registry.get(id).is_some_and(|n| {
        let n = &n.camera.effective;
        (n.keep_days, n.quota_bytes, n.limit_action, n.folder_id) != (o.keep_days, o.quota_bytes, o.limit_action, o.folder_id)
    }) {
        let rec = ctx.pipeline.recorder.clone();
        tokio::task::spawn_blocking(move || rec.recheck(id));
    }
    let e = ctx.registry.get(id).ok_or_else(no_camera)?;
    Ok(Json(shown(&ctx, &e)))
}

/// Whether an edit changes where the camera's credentials are sent: the host (as typed, case
/// aside), any port, HTTPS on or off (`https_port`). Such an edit needs an administrator and
/// drops the stored credentials (a `manage` right must not be able to send the camera's
/// password to a host of its choosing; Home Assistant asks for the password again when a
/// camera's host changes in its onvif and hikvision reconfigure flows,
/// homeassistant/components/onvif/config_flow.py `async_step_reconfigure`). `CameraInput`
/// carries no credentials: new ones go through rynasd (`PUT /v1/surveillance/cameras/{id}/secret`,
/// administrators), whose partial delivery clears the mark (`api::internal`). The RTSP port the
/// plugin reads from the camera itself (`crate::rtsp_port`: same host, the credentials it was
/// given) is not a user's edit and never comes here; an edit that keeps that port is no move.
fn credentials_move(old: &CameraAddress, new: &CameraAddress) -> bool {
    !old.host.trim().eq_ignore_ascii_case(new.host.trim())
        || old.http_port != new.http_port
        || old.https_port != new.https_port
        || old.onvif_port != new.onvif_port
        || old.rtsp_port != new.rtsp_port
}

/// `DELETE cameras/{id}?recordings=delete|keep` (administrators). `delete` (the default, what
/// the route always did): the camera, its settings, clips and index rows, and its recordings
/// (its folder below every recordings folder, removed by the recorder's writers: without their
/// rows nothing could list or expire them). `keep`: the camera stops being one, its recordings
/// stay browsable as a removed camera under its last name, expire by the global `keep_days`
/// and count in their folders' limits (the cleanup deletes the camera once its last recording
/// went). Either way the alert rules that name it lose it, and one left without cameras is
/// switched off. Its credentials leave the plugin's RAM at once; rynasd drops its sealed entry
/// at the next delivery (`SecretsAck::unknown`): the id is never given again (index migration
/// 3), so it stays unknown and no new camera inherits them.
async fn delete(State(ctx): State<Ctx>, h: HeaderMap, Path(id): Path<u64>, uri: Uri) -> Result<Response, Fail> {
    let user = user_of(&h)?;
    if !rights::is_admin(&ctx.access, &user) {
        visible(&ctx, &user, id)?;
        return Err(forbidden("deleting cameras"));
    }
    let keep = match remove_query(uri.query().unwrap_or("")) {
        Some(q) => q.recordings == RemoveRecordings::Keep,
        None => return Err(invalid("recordings is delete or keep")),
    };
    if !ctx.registry.contains(id) {
        return Err(no_camera());
    }
    ctx.supervisor.stop(id);
    let now = now_ms();
    let gone = with_db(&ctx, move |c| {
        let gone = if keep { store::remove_keep(c, id, now) } else { store::delete(c, id) }?;
        // the camera is gone already: a failure here is made good at the next deletion or start
        if let Err(e) = crate::alerts::cameras_gone(c) {
            tracing::error!("camera {id}: taking it out of the alert rules: {e}");
        }
        Ok(gone)
    })
    .await;
    if let Err(e) = gone {
        // nothing was removed (a full system disk): the camera goes on
        ctx.supervisor.start(id);
        return Err(e);
    }
    if keep {
        ctx.pipeline.forget_kept(id);
    } else {
        ctx.pipeline.forget(id);
    }
    ctx.secrets.forget(id);
    ctx.registry.remove(id);
    crate::camera::refresh_removed(&ctx).await;
    ctx.activity.set_enabled(ctx.registry.enabled());
    ctx.mqtt.cameras_changed();
    tracing::info!("camera {id} deleted by {user}{}", if keep { ", its recordings kept" } else { "" });
    Ok(StatusCode::NO_CONTENT.into_response())
}

/// The query of `DELETE cameras/{id}` (`recordings=delete|keep`, default delete); `None`
/// when it names something else.
pub(crate) fn remove_query(q: &str) -> Option<RemoveCameraQuery> {
    let mut out = RemoveCameraQuery::default();
    for (k, v) in q.split('&').filter_map(|p| p.split_once('=')) {
        if k == "recordings" {
            out.recordings = match v {
                "delete" => RemoveRecordings::Delete,
                "keep" => RemoveRecordings::Keep,
                _ => return None,
            };
        }
    }
    Some(out)
}

/// `GET cameras/{id}/status` (any right).
async fn status(State(ctx): State<Ctx>, h: HeaderMap, Path(id): Path<u64>) -> Result<Json<CameraHealth>, Fail> {
    let user = user_of(&h)?;
    visible(&ctx, &user, id)?;
    ctx.registry.health(id, now_ms()).map(Json).ok_or_else(no_camera)
}

/// `GET status/cameras`: the health of every camera the user may see.
async fn status_all(State(ctx): State<Ctx>, h: HeaderMap) -> Result<Json<HealthList>, Fail> {
    let user = user_of(&h)?;
    let grants = ctx.registry.grants();
    let now = now_ms();
    let cameras = ctx
        .registry
        .list()
        .into_iter()
        .filter(|e| rights::rights(&ctx.access, &grants, &user, e.camera.id).any())
        .filter_map(|e| ctx.registry.health(e.camera.id, now))
        .collect();
    Ok(Json(HealthList { cameras }))
}

/// `POST cameras/{id}/probe` (`manage`): reads the camera again with its stored credentials,
/// keeps what it read and restarts the source when the offer changed.
async fn probe(State(ctx): State<Ctx>, h: HeaderMap, Path(id): Path<u64>) -> Result<Json<ProbeResult>, Fail> {
    let user = user_of(&h)?;
    let e = managed(&ctx, &user, id, "probing this camera")?;
    let target = target_of(&e.camera, ctx.secrets.get(id));
    let probes = ctx.supervisor.probes();
    let r = crate::probe::probe_with(&probes, &ctx.http, &target, None, &e.camera.effective, e.camera.control).await;
    if !r.drivers.is_empty() {
        let kept = r.clone();
        let at = target.address.clone();
        let saved = with_db(&ctx, move |c| store::keep_probed(c, id, &at, &kept)).await?;
        if let Some(cam) = saved {
            let changed = e.offers != r.event_sources;
            // a missing RTSP port filled from the probe
            let moved = e.camera.address != cam.address;
            ctx.registry.upsert(cam, Some(r.event_sources.clone()));
            ctx.registry.update(id, |x| x.tracker.set_findings(r.findings.clone(), now_ms()));
            if changed {
                ctx.supervisor.start(id);
            } else if moved {
                ctx.pipeline.sync(id);
            }
        }
    }
    Ok(Json(r))
}

/// `GET cameras/{id}/checks` (`manage`): the read-only setup checks of the camera's control
/// protocol plus rynas' own (GOP against the pre-roll, clock, sub stream).
async fn checks(State(ctx): State<Ctx>, h: HeaderMap, Path(id): Path<u64>) -> Result<Json<SetupChecks>, Fail> {
    let user = user_of(&h)?;
    let e = managed(&ctx, &user, id, "checking this camera")?;
    let settings = e.camera.effective.clone();
    let mut findings = Vec::new();
    if e.camera.control != CameraDriver::None
        && let Some(p) = ctx.supervisor.probes().into_iter().find(|p| p.driver() == e.camera.control)
    {
        let target = target_of(&e.camera, ctx.secrets.get(id));
        findings = p.checks(&ctx.http, &target, &settings).await.map_err(|err| camera_failed(&err))?;
        // the clock is the camera's stored one (ONVIF's when it has ONVIF): the control
        // protocol's own clock check may read a `Date` header in local time labelled GMT
        findings.retain(|f| f.kind != rynas_api_types::surveillance::FindingKind::ClockOffset);
    }
    let offers = (!e.offers.is_empty()).then_some(&e.offers[..]);
    let findings = crate::probe::merge_findings(findings, crate::probe::generic_findings(&e.camera.streams, offers, Some(e.camera.clock_offset_ms), &settings));
    let checked_ms = now_ms();
    ctx.registry.update(id, |x| x.tracker.set_findings(findings.clone(), checked_ms));
    Ok(Json(SetupChecks { camera_id: id, checked_ms, findings }))
}

/// `POST cameras/{id}/restart` (`manage`): restarts the camera with its control protocol and
/// the stored credentials (`crate::restart`); answers the restart (outcome `waiting`). 409 when
/// the camera cannot be restarted (no protocol with a restart, disabled, no credentials, one
/// being sent), 502 when the camera refused or did not answer. Audited either way.
async fn restart(State(ctx): State<Ctx>, h: HeaderMap, Path(id): Path<u64>) -> Result<Json<CameraRestart>, Fail> {
    use crate::restart::RestartError;
    let user = user_of(&h)?;
    managed(&ctx, &user, id, "restarting this camera")?;
    let r = crate::restart::run(&ctx, id, Some(&user)).await;
    let conflict = |m: &str| Fail(StatusCode::CONFLICT, error_codes::CONFLICT, m.to_string());
    let detail = match &r {
        Ok(_) => "sent".to_string(),
        Err(RestartError::Camera(e)) => format!("failed: {e}"),
        Err(_) => String::new(),
    };
    if !detail.is_empty() {
        let who = user.clone();
        with_db(&ctx, move |c| crate::audit::record(c, now_ms(), &who, AuditAction::Restart, Some(id), None, None, &detail)).await?;
    }
    match r {
        Ok(rec) => {
            tracing::info!("camera {id}: restart sent by {user}");
            Ok(Json(rec))
        }
        Err(RestartError::NoCamera) => Err(no_camera()),
        Err(RestartError::NotPossible(m)) => Err(conflict(m)),
        Err(RestartError::Busy) => Err(conflict("a restart of this camera is being sent")),
        Err(RestartError::Camera(e)) => Err(camera_failed(&e)),
        Err(RestartError::Index(m)) => Err(Fail(StatusCode::INTERNAL_SERVER_ERROR, error_codes::INTERNAL, m)),
    }
}

/// `GET cameras/{id}/snapshot.jpg` (`live`): the camera's snapshot, `image/jpeg`, not cached.
async fn snapshot(State(ctx): State<Ctx>, h: HeaderMap, Path(id): Path<u64>) -> Result<Response, Fail> {
    let user = user_of(&h)?;
    let (e, r) = visible(&ctx, &user, id)?;
    if !r.live {
        return Err(forbidden("the live view of this camera"));
    }
    let Some(p) = ctx.supervisor.probes().into_iter().find(|p| p.driver() == e.camera.control) else {
        return Err(Fail(StatusCode::CONFLICT, error_codes::CONFLICT, "no protocol set to read the camera with: probe it first".into()));
    };
    let target = target_of(&e.camera, ctx.secrets.get(id));
    let jpeg = p.snapshot(&ctx.http, &target).await.map_err(|err| camera_failed(&err))?;
    Ok(([(header::CONTENT_TYPE, "image/jpeg"), (header::CACHE_CONTROL, "no-store")], jpeg).into_response())
}

/// `POST cameras/{id}/walk-test` (`manage`): starts listening; answers the empty test.
async fn walk_start(State(ctx): State<Ctx>, h: HeaderMap, Path(id): Path<u64>, Json(body): Json<WalkTestStart>) -> Result<Json<WalkTest>, Fail> {
    let user = user_of(&h)?;
    managed(&ctx, &user, id, "the walk test of this camera")?;
    let secs = if body.seconds == 0 { WALK_DEFAULT_S } else { body.seconds.min(WALK_MAX_S) };
    let now = now_ms();
    let w = WalkTest { camera_id: id, running: true, started_ms: now, until_ms: now + u64::from(secs) * 1000, events: Vec::new(), kinds_seen: Vec::new() };
    ctx.registry.update(id, |e| e.walk = Some(w.clone()));
    ctx.registry.walk_changed().notify_waiters();
    // a running source keeps its subscription; a disabled camera's starts for the test
    ctx.supervisor.ensure(id);
    Ok(Json(w))
}

/// A number from the query string.
fn query_u64(uri: &Uri, key: &str) -> Option<u64> {
    uri.query()?.split('&').find_map(|kv| kv.split_once('=').filter(|(k, _)| *k == key).and_then(|(_, v)| v.parse().ok()))
}

/// `GET cameras/{id}/walk-test[?after=<ms>&wait=<s>]` (`manage`): the events seen so far; with
/// `wait`, a long-poll (see the module doc).
async fn walk_get(State(ctx): State<Ctx>, h: HeaderMap, Path(id): Path<u64>, uri: Uri) -> Result<Json<WalkTest>, Fail> {
    let user = user_of(&h)?;
    managed(&ctx, &user, id, "the walk test of this camera")?;
    let wait = query_u64(&uri, "wait").unwrap_or(0).min(WALK_WAIT_MAX_S);
    let after = query_u64(&uri, "after").unwrap_or(0);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(wait);
    loop {
        let notified = ctx.registry.walk_changed().notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        let w = ctx.registry.walk(id, now_ms()).ok_or_else(no_camera)?;
        let fresh = w.events.first().is_some_and(|e| e.received_ms > after);
        let now = tokio::time::Instant::now();
        if wait == 0 || fresh || !w.running || now >= deadline {
            return Ok(Json(w));
        }
        // wake at the deadline or when the test's time is up, whichever comes first
        let end = deadline.min(now + Duration::from_millis(w.until_ms.saturating_sub(now_ms())));
        let _ = tokio::time::timeout_at(end, notified).await;
    }
}

/// `DELETE cameras/{id}/walk-test` (`manage`): stops it (the events stay readable); a
/// disabled camera's source stops with it.
async fn walk_stop(State(ctx): State<Ctx>, h: HeaderMap, Path(id): Path<u64>) -> Result<Json<WalkTest>, Fail> {
    let user = user_of(&h)?;
    let e = managed(&ctx, &user, id, "the walk test of this camera")?;
    let w = ctx
        .registry
        .update(id, |e| match e.walk.as_mut() {
            Some(w) => {
                w.running = false;
                w.clone()
            }
            None => WalkTest { camera_id: id, ..Default::default() },
        })
        .ok_or_else(no_camera)?;
    ctx.registry.walk_changed().notify_waiters();
    if !e.camera.enabled {
        ctx.supervisor.stop(id);
    }
    Ok(Json(w))
}

pub(crate) fn routes() -> Router<Ctx> {
    Router::new()
        .route(&path("cameras"), get(list).post(create))
        .route(&path("cameras/{id}"), get(get_one).put(update).delete(delete))
        .route(&path("cameras/{id}/status"), get(status))
        .route(&path("status/cameras"), get(status_all))
        .route(&path("cameras/{id}/probe"), post(probe))
        .route(&path("cameras/{id}/checks"), get(checks))
        .route(&path("cameras/{id}/restart"), post(restart))
        .route(&path("cameras/{id}/snapshot.jpg"), get(snapshot))
        .route(&path("cameras/{id}/walk-test"), get(walk_get).post(walk_start).delete(walk_stop))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rynas_api_types::surveillance::{CameraAddress, SettingsOverride, StreamInfo};

    fn input(host: &str) -> CameraInput {
        CameraInput { name: " Door ".into(), address: CameraAddress { host: host.into(), http_port: 80, ..Default::default() }, ..Default::default() }
    }

    #[test]
    fn inputs_are_checked() {
        for ok in ["192.0.2.10", "cam.example.lan", "fe80::1", "[fe80::1]"] {
            assert!(check_input(&input(ok)).is_ok(), "{ok}");
        }
        for bad in ["", "http://cam", "cam:80", "cam/x", "admin@cam", "ca m"] {
            assert!(check_input(&input(bad)).is_err(), "{bad:?}");
        }
        let mut i = input("cam");
        i.address.https_port = Some(0);
        assert!(check_input(&i).is_err());
        let mut i = input("cam");
        i.streams = vec![StreamInfo { role: StreamRole::Main, url_path: "/videostream.cgi?user=admin&pwd=x".into(), ..Default::default() }];
        assert!(check_input(&i).is_err(), "credentials in a stream path");
        i.streams = vec![StreamInfo { role: StreamRole::Main, url_path: "/a".into(), ..Default::default() }, StreamInfo { role: StreamRole::Main, url_path: "/b".into(), ..Default::default() }];
        assert!(check_input(&i).is_err(), "two main streams");
        let mut i = input("cam");
        i.overrides = SettingsOverride { pre_s: Some(31), ..Default::default() };
        assert!(check_input(&i).is_err());
        let mut i = input("cam");
        i.name = "   ".into();
        assert!(check_input(&i).is_err());
    }

    #[test]
    fn query_numbers() {
        let u: Uri = "/x?after=17&wait=5".parse().unwrap();
        assert_eq!((query_u64(&u, "after"), query_u64(&u, "wait"), query_u64(&u, "nope")), (Some(17), Some(5), None));
    }

    use rynas_api_types::PrincipalKind;
    use rynas_api_types::surveillance::internal::{AccessFile, AccessUser, CameraSecret, SecretsAck, SecretsDelivery};
    use rynas_api_types::surveillance::{PermissionEntry, Permissions};

    fn ok<T>(r: Result<T, Fail>) -> T {
        match r {
            Ok(v) => v,
            Err(Fail(s, _, m)) => panic!("{s}: {m}"),
        }
    }

    fn as_user(user: &str) -> HeaderMap {
        let mut h = HeaderMap::new();
        h.insert(crate::server::USER_HEADER, user.parse().unwrap());
        h
    }

    /// A context with an administrator `admin` and a plain user `bob`.
    fn bench() -> (tempfile::TempDir, Ctx) {
        let d = tempfile::tempdir().unwrap();
        let ctx = Ctx::new(crate::db::open(&d.path().join(crate::db::FILE)).unwrap(), "9.9.9").unwrap();
        let user = |name: &str, admin| AccessUser { name: name.into(), groups: Vec::new(), admin };
        ctx.access.replace(AccessFile { revision: 1, users: vec![user("admin", true), user("bob", false)] });
        (d, ctx)
    }

    /// rynasd's delivery of one camera's credentials through the plugin's handler.
    async fn deliver(ctx: &Ctx, full: bool, id: u64, password: &str) -> SecretsAck {
        deliver_at(ctx, full, id, password, 0).await
    }

    /// [`deliver`] of credentials rynasd sealed at `updated_ms`.
    async fn deliver_at(ctx: &Ctx, full: bool, id: u64, password: &str, updated_ms: u64) -> SecretsAck {
        let d = SecretsDelivery { full, secrets: vec![CameraSecret { camera_id: id, username: "admin".into(), password: password.into(), updated_ms }], removed: Vec::new() };
        ok(super::super::internal::secrets(State(ctx.clone()), Ok(Json(d))).await).0
    }

    async fn add(ctx: &Ctx, host: &str) -> u64 {
        ok(create(State(ctx.clone()), as_user("admin"), Json(input(host))).await).0.id
    }

    /// Deleting a camera forgets its credentials, its id is never given again, and rynasd's
    /// sealed entry for it is answered unknown (so rynasd prunes it).
    #[tokio::test]
    async fn a_deleted_camera_takes_its_credentials_and_its_id_along() {
        let (_d, ctx) = bench();
        let id = add(&ctx, "192.0.2.10").await;
        deliver(&ctx, false, id, "first-pass").await;
        assert!(ctx.secrets.has(id));
        assert_eq!(ok(delete(State(ctx.clone()), as_user("admin"), Path(id), Uri::from_static("/x")).await).status(), StatusCode::NO_CONTENT);
        assert!(!ctx.secrets.has(id), "the credentials stay in RAM after the delete");
        let next = add(&ctx, "192.0.2.11").await;
        assert!(next > id, "camera {next} reuses the deleted camera's id");
        assert!(!ok(get_one(State(ctx.clone()), as_user("admin"), Path(next)).await).credentials_set);
        // rynasd's next full delivery still has the deleted camera's entry
        let ack = deliver(&ctx, true, id, "first-pass").await;
        assert_eq!(ack.unknown, vec![id]);
        assert!(!ctx.secrets.has(id) && !ctx.secrets.has(next));
    }

    /// `DELETE cameras/{id}?recordings=keep`: the camera goes, its recordings stay listed under
    /// its last name for whoever may play them; without recordings nothing is kept. A wrong
    /// value is refused, the default deletes.
    #[tokio::test]
    async fn a_camera_removed_with_its_recordings_kept_stays_browsable() {
        let (_d, ctx) = bench();
        let id = add(&ctx, "192.0.2.10").await;
        let bare = add(&ctx, "192.0.2.11").await;
        let grant = |c| PermissionEntry { camera_id: Some(c), kind: PrincipalKind::User, name: "bob".into(), rights: CameraRights { live: true, playback: true, ..Default::default() } };
        let table = Permissions { entries: vec![grant(id), grant(bare)] };
        let put = table.clone();
        let _ = with_db(&ctx, move |c| store::set_permissions(c, &put)).await;
        ctx.registry.set_grants(table.entries);
        let _ = with_db(&ctx, move |c| {
            c.execute("INSERT INTO recording (camera_id, file, start_90k, end_90k, bytes) VALUES (?1, 'x/1.mp4', 0, 90000, 700)", [id as i64]).map_err(|e| e.to_string())
        })
        .await;
        let bad = delete(State(ctx.clone()), as_user("admin"), Path(id), Uri::from_static("/x?recordings=maybe")).await.err().unwrap();
        assert_eq!(bad.0, StatusCode::BAD_REQUEST);
        for c in [id, bare] {
            assert_eq!(ok(delete(State(ctx.clone()), as_user("admin"), Path(c), Uri::from_static("/x?recordings=keep")).await).status(), StatusCode::NO_CONTENT);
        }
        assert!(!ctx.registry.contains(id) && ctx.registry.playable(id));
        assert!(!ctx.registry.playable(bare), "nothing to keep: deleted outright");
        let l = ok(list(State(ctx.clone()), as_user("admin")).await).0;
        assert!(l.cameras.iter().all(|c| c.id != id));
        assert_eq!(l.removed.iter().map(|r| (r.id, r.bytes, r.rights.playback, r.rights.live)).collect::<Vec<_>>(), [(id, 700, true, false)]);
        assert!(crate::timeline::rights_on(&ctx, "admin", id).is_ok_and(|r| r.playback && !r.live));
        // who could play it still can, the grants of the one deleted outright are gone
        assert!(crate::timeline::rights_on(&ctx, "bob", id).is_ok_and(|r| r.playback && !r.live));
        assert_eq!(ctx.registry.grants(), [grant(id)]);
        // removed again (the delete route on a removed camera): 404
        assert!(delete(State(ctx.clone()), as_user("admin"), Path(id), Uri::from_static("/x")).await.is_err());
        assert_eq!(remove_query("").unwrap().recordings, RemoveRecordings::Delete);
    }

    /// A deleted camera leaves the alert rules that name it, its recordings kept or not; a rule
    /// left without cameras is switched off, never on with an empty list (every camera).
    #[tokio::test]
    async fn a_deleted_camera_leaves_the_alert_rules() {
        use rynas_api_types::surveillance::AlertRuleInput;
        let (_d, ctx) = bench();
        let (door, yard, shed) = (add(&ctx, "192.0.2.10").await, add(&ctx, "192.0.2.11").await, add(&ctx, "192.0.2.12").await);
        let ids = with_db(&ctx, move |c| {
            c.execute("INSERT INTO recording (camera_id, file, start_90k, end_90k, bytes) VALUES (?1, 'x/1.mp4', 0, 90000, 700)", [yard as i64]).map_err(|e| e.to_string())?;
            let rule = |cameras: Vec<u64>| crate::alerts::store::insert_rule(c, &AlertRuleInput { name: "R".into(), cameras, ..Default::default() }, 1, false).map(|r| r.id);
            Ok([rule(vec![door, yard, shed])?, rule(vec![yard])?, rule(vec![])?])
        })
        .await;
        let ids = ok(ids);
        let rules = async || {
            let all = ok(with_db(&ctx, crate::alerts::store::rules).await);
            ids.map(|id| all.iter().find(|r| r.id == id).map(|r| (r.rule.cameras.clone(), r.rule.enabled)).unwrap())
        };
        ok(delete(State(ctx.clone()), as_user("admin"), Path(yard), Uri::from_static("/x?recordings=keep")).await);
        assert_eq!(rules().await, [(vec![door, shed], true), (vec![], false), (vec![], true)]);
        ok(delete(State(ctx.clone()), as_user("admin"), Path(door), Uri::from_static("/x")).await);
        assert_eq!(rules().await, [(vec![shed], true), (vec![], false), (vec![], true)]);
        ok(delete(State(ctx.clone()), as_user("admin"), Path(shed), Uri::from_static("/x")).await);
        assert_eq!(rules().await, [(vec![], false), (vec![], false), (vec![], true)]);
    }

    /// Changing where the credentials go (host, any port, HTTPS) needs an administrator and
    /// drops them until new ones are delivered; other edits keep them.
    #[tokio::test]
    async fn moving_a_camera_needs_an_administrator_and_drops_its_credentials() {
        let (_d, ctx) = bench();
        let id = add(&ctx, "192.0.2.10").await;
        ctx.registry.set_grants(vec![PermissionEntry {
            camera_id: Some(id),
            kind: PrincipalKind::User,
            name: "bob".into(),
            rights: CameraRights { manage: true, ..Default::default() },
        }]);
        deliver(&ctx, false, id, "first-pass").await;
        let put = |user: &str, i: CameraInput| update(State(ctx.clone()), as_user(user), Path(id), Json(i));
        // a manager renames it: the credentials stay
        let mut i = input("192.0.2.10");
        i.name = "Gate".into();
        assert!(ok(put("bob", i).await).credentials_set);
        // but cannot send them elsewhere
        let moves: [fn(&mut CameraInput); 6] = [
            |i| i.address.host = "198.51.100.7".into(),
            |i| i.address.http_port = 8080,
            |i| i.address.https_port = Some(443),
            |i| i.address.onvif_port = Some(888),
            |i| i.address.rtsp_port = Some(10554),
            |i| i.address.host = "cam.example.lan".into(),
        ];
        for m in moves {
            let mut i = input("192.0.2.10");
            m(&mut i);
            match put("bob", i).await {
                Err(Fail(s, ..)) => assert_eq!(s, StatusCode::FORBIDDEN),
                Ok(_) => panic!("a manager moved the camera"),
            }
        }
        assert!(ctx.secrets.has(id));
        assert_eq!(ctx.registry.get(id).unwrap().camera.address.host, "192.0.2.10");
        // an administrator can, and the credentials are dropped
        let c = ok(put("admin", input("198.51.100.7")).await).0;
        assert!(!c.credentials_set && !ctx.secrets.has(id));
        // rynasd's next full delivery re-sends the old ones (sealed before the move): not kept
        // (nor reported unknown)
        let moved_ms = now_ms();
        assert!(deliver_at(&ctx, true, id, "first-pass", moved_ms - 60_000).await.unknown.is_empty());
        assert!(deliver(&ctx, true, id, "first-pass").await.unknown.is_empty());
        assert!(!ctx.secrets.has(id));
        // credentials set again while the plugin slept arrive in a full delivery, sealed after
        // the move: kept, and the mark is cleared
        deliver_at(&ctx, true, id, "asleep-pass", moved_ms + 1_000).await;
        assert_eq!(&*ctx.secrets.get(id).unwrap().password, "asleep-pass");
        assert!(with_db(&ctx, store::creds_revoked).await.ok().unwrap().is_empty());
        // moved again: dropped again
        assert!(!ok(put("admin", input("198.51.100.8")).await).credentials_set);
        assert!(!ctx.secrets.has(id));
        // new credentials (a partial delivery) are kept, and so are later full deliveries
        deliver(&ctx, false, id, "second-pass").await;
        assert_eq!(&*ctx.secrets.get(id).unwrap().password, "second-pass");
        deliver(&ctx, true, id, "second-pass").await;
        assert!(ctx.secrets.has(id));
        // the same address again (a manager's edit) keeps them
        assert!(ok(put("bob", input("198.51.100.8")).await).credentials_set);
    }

    async fn until(what: &str, mut ok: impl FnMut() -> bool) {
        for _ in 0..150 {
            if ok() {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        panic!("timed out waiting for {what}");
    }

    /// The add wizard's test probe (rynasd's `internal/probe`) is kept for the camera saved at
    /// that address: offers, clock and pin go in with it, and once the credentials arrive its
    /// source starts at once, without a probe of the supervisor's own. Another address gets
    /// nothing. On the daemon's stop every source stops and nothing starts again.
    #[tokio::test]
    async fn a_new_camera_starts_from_the_wizards_probe_and_stops_with_the_daemon() {
        use rynas_api_types::surveillance::{CameraDriver, EventDriver, EventKind, EventSourceOffer, ProbeResult};
        use std::sync::atomic::Ordering::SeqCst;
        let (_d, ctx) = bench();
        let (sources, probes, stats) = crate::camera::supervisor::fake::drivers(vec![EventDriver::OnvifPull]);
        ctx.supervisor.attach_with(&ctx, sources, probes);
        let mut i = input("192.0.2.10");
        i.enabled = true;
        i.control = CameraDriver::Isapi;
        let tested = ProbeResult {
            reachable: true,
            auth_ok: true,
            drivers: vec![CameraDriver::Isapi],
            event_sources: vec![EventSourceOffer { driver: EventDriver::Isapi, kinds: vec![EventKind::Motion] }],
            clock_offset_ms: Some(1_740_000),
            tls_pin: Some("ab".into()),
            ..Default::default()
        };
        ctx.recent_probes.keep(&i.address, &tested, now_ms());
        ctx.recent_probes.keep(&input("192.0.2.99").address, &tested, now_ms());
        let id = ok(create(State(ctx.clone()), as_user("admin"), Json(i)).await).0.id;
        let cam = ctx.registry.get(id).unwrap().camera;
        assert_eq!((cam.clock_offset_ms, cam.tls_pin.as_deref()), (1_740_000, Some("ab")));
        assert!(ctx.registry.health(id, now_ms()).unwrap().findings_checked_ms.is_some(), "the test's findings count as read");
        assert!(ctx.recent_probes.take(&input("192.0.2.10").address, now_ms()).is_none(), "used once");
        deliver(&ctx, false, id, "pass").await;
        until("the source runs", || stats.runs.load(SeqCst) == 1).await;
        assert_eq!(stats.probes.load(SeqCst), 0, "probed again although the wizard's test was there");
        assert_eq!(ctx.registry.get(id).unwrap().camera.event_driver, EventDriver::Isapi);
        // a camera at an address never tested is probed by the supervisor as before
        let mut other = input("192.0.2.11");
        other.name = "Yard".into();
        other.enabled = true;
        let id2 = ok(create(State(ctx.clone()), as_user("admin"), Json(other)).await).0.id;
        deliver(&ctx, false, id2, "pass").await;
        until("the second source runs", || stats.runs.load(SeqCst) == 2).await;
        assert_eq!(stats.probes.load(SeqCst), 1);

        ctx.supervisor.shutdown(std::time::Duration::from_secs(2)).await;
        assert_eq!(stats.stops.load(SeqCst), 2, "the sources stopped before the daemon left");
        ctx.supervisor.start(id);
        assert!(!ctx.supervisor.is_running(id));
    }
}
