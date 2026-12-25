//! Global settings (D-SV-FLEX defaults; per-camera overrides travel with the camera) and the
//! permission table (D-SV-PERM).
//!
//! **Owner: work package F.**
//!
//! - `GET settings`: administrators and users with `manage` on any camera; `PUT`:
//!   administrators, values checked ([`check_settings`]); cameras whose effective event source
//!   changes restart their source.
//! - `GET`/`PUT permissions`: administrators; user names checked against rynasd's access list
//!   (an unknown user is refused; groups are checked for their form only: the access list
//!   carries users and their groups, not every group), cameras must exist, a principal appears
//!   once per camera (or "all"), grants without any right are dropped, the whole table is
//!   replaced in one transaction.

use std::collections::HashSet;

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::routing::get;
use axum::{Json, Router};
use rynas_api_types::surveillance::{MAX_PRE_S, Permissions, Settings, SettingsOverride};
use rynas_api_types::{PrincipalKind, error_codes};

use super::path;
use crate::camera::{rights, store};
use crate::server::{Ctx, Fail, user_of, with_db};

/// 403 for what `what` needs.
pub(crate) fn forbidden(what: &str) -> Fail {
    Fail(StatusCode::FORBIDDEN, error_codes::FORBIDDEN, format!("{what}: not allowed for this user"))
}

/// 400 for a value out of range.
pub(crate) fn invalid(msg: impl Into<String>) -> Fail {
    Fail(StatusCode::BAD_REQUEST, error_codes::INVALID_VALUE, msg.into())
}

/// The bounds of every setting.
pub(crate) fn check_settings(s: &Settings) -> Result<(), String> {
    let within = |v: u32, lo: u32, hi: u32, what: &str| if (lo..=hi).contains(&v) { Ok(()) } else { Err(format!("{what} must be between {lo} and {hi}")) };
    within(s.pre_s, 0, MAX_PRE_S, "pre_s")?;
    within(s.post_s, 0, 3600, "post_s")?;
    within(s.quiet_timeout_s, 1, 3600, "quiet_timeout_s")?;
    within(s.merge_gap_s, 0, 3600, "merge_gap_s")?;
    within(s.max_clip_s, 10, 86_400, "max_clip_s")?;
    within(s.keep_days, 0, 36_500, "keep_days")?;
    within(s.quiet_warn_h, 0, 8760, "quiet_warn_h")?;
    Ok(())
}

/// The bounds of a camera's overrides (the defaults are always within them, so a failure is
/// the override's).
pub(crate) fn check_override(o: &SettingsOverride) -> Result<(), String> {
    check_settings(&Settings::default().with(o))
}

/// A user or group name as rynas writes them (Linux and directory names).
fn check_principal(name: &str) -> Result<(), String> {
    let ok = !name.is_empty() && name.len() <= 128 && !name.starts_with('-') && name.chars().all(|c| c.is_alphanumeric() || "._-@$ \\".contains(c));
    if ok { Ok(()) } else { Err(format!("{name:?} is not a user or group name")) }
}

async fn settings_get(State(ctx): State<Ctx>, h: HeaderMap) -> Result<Json<Settings>, Fail> {
    let user = user_of(&h)?;
    if !rights::is_admin(&ctx.access, &user) {
        let grants = ctx.registry.grants();
        if !ctx.registry.list().iter().any(|e| rights::rights(&ctx.access, &grants, &user, e.camera.id).manage) {
            return Err(forbidden("reading the surveillance settings"));
        }
    }
    Ok(Json(ctx.registry.defaults()))
}

async fn settings_put(State(ctx): State<Ctx>, h: HeaderMap, Json(s): Json<Settings>) -> Result<Json<Settings>, Fail> {
    let user = user_of(&h)?;
    if !rights::is_admin(&ctx.access, &user) {
        return Err(forbidden("changing the surveillance settings"));
    }
    check_settings(&s).map_err(invalid)?;
    check_folder(&ctx, s.folder_id)?;
    let saved = s.clone();
    with_db(&ctx, move |c| store::set_defaults(c, &saved)).await?;
    let before: Vec<_> = ctx.registry.list().into_iter().map(|e| (e.camera.id, e.camera.effective.event_source)).collect();
    ctx.registry.set_defaults(s);
    for (id, old) in before {
        if ctx.registry.get(id).is_some_and(|e| e.camera.effective.event_source != old) {
            ctx.supervisor.start(id);
        }
    }
    ctx.mqtt.cameras_changed();
    after_limits(&ctx);
    tracing::info!("surveillance settings changed by {user}");
    Ok(Json(ctx.registry.defaults()))
}

/// A recordings folder a setting names: 0 (the first) or one rynasd set up.
pub(crate) fn check_folder(ctx: &Ctx, id: u64) -> Result<(), Fail> {
    if id == 0 || ctx.pipeline.storage.folder(id).is_some() { Ok(()) } else { Err(invalid(format!("unknown recordings folder {id}"))) }
}

/// After a change of keep days, quotas, limit behaviour or folder: the cleanup runs at once
/// (in the background) and the cameras stopped at their limit are looked at again.
pub(crate) fn after_limits(ctx: &Ctx) {
    let rec = ctx.pipeline.recorder.clone();
    let reg = ctx.clone();
    tokio::spawn(async move {
        let _ = tokio::task::spawn_blocking(move || rec.cleanup()).await;
        crate::camera::refresh_removed(&reg).await;
    });
}

async fn permissions_get(State(ctx): State<Ctx>, h: HeaderMap) -> Result<Json<Permissions>, Fail> {
    let user = user_of(&h)?;
    if !rights::is_admin(&ctx.access, &user) {
        return Err(forbidden("reading the camera permissions"));
    }
    Ok(Json(Permissions { entries: ctx.registry.grants() }))
}

async fn permissions_put(State(ctx): State<Ctx>, h: HeaderMap, Json(p): Json<Permissions>) -> Result<Json<Permissions>, Fail> {
    let user = user_of(&h)?;
    if !rights::is_admin(&ctx.access, &user) {
        return Err(forbidden("changing the camera permissions"));
    }
    let mut seen = HashSet::new();
    let mut entries = Vec::new();
    // the page sends the whole table back: a grant of a user deleted since passes as it is
    // (it gives nothing), or it would refuse every later change
    let table = ctx.registry.grants();
    for e in p.entries {
        check_principal(&e.name).map_err(invalid)?;
        if e.kind == PrincipalKind::User && ctx.access.user(&e.name).is_none() && !table.contains(&e) {
            return Err(invalid(format!("unknown user {:?}", e.name)));
        }
        // a removed camera keeps its grants with its recordings
        if let Some(c) = e.camera_id
            && !ctx.registry.playable(c)
        {
            return Err(invalid(format!("unknown camera {c}")));
        }
        if !seen.insert((e.camera_id, e.kind, e.name.clone())) {
            return Err(invalid(format!("{:?} is listed twice for the same camera", e.name)));
        }
        if e.rights.any() {
            entries.push(e);
        }
    }
    entries.sort_by(|a, b| (a.camera_id.unwrap_or(0), a.kind, &a.name).cmp(&(b.camera_id.unwrap_or(0), b.kind, &b.name)));
    let p = Permissions { entries };
    let saved = p.clone();
    with_db(&ctx, move |c| store::set_permissions(c, &saved)).await?;
    ctx.registry.set_grants(p.entries.clone());
    tracing::info!("camera permissions changed by {user} ({} grants)", p.entries.len());
    Ok(Json(p))
}

pub(crate) fn routes() -> Router<Ctx> {
    Router::new().route(&path("settings"), get(settings_get).put(settings_put)).route(&path("permissions"), get(permissions_get).put(permissions_put))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounds() {
        assert!(check_settings(&Settings::default()).is_ok());
        assert!(check_settings(&Settings { pre_s: MAX_PRE_S + 1, ..Default::default() }).is_err());
        assert!(check_settings(&Settings { max_clip_s: 9, ..Default::default() }).is_err());
        assert!(check_override(&SettingsOverride { pre_s: Some(30), keep_days: Some(0), ..Default::default() }).is_ok());
        assert!(check_override(&SettingsOverride { quiet_timeout_s: Some(0), ..Default::default() }).is_err());
        assert!(check_principal("domain users").is_ok() && check_principal("-x").is_err() && check_principal("a/b").is_err());
    }
}
