//! Incoming webhooks (V5, `docs/surveillance/v5-work-packages.md` package M; design in
//! `docs/surveillance/01-architecture.md` §13): administrators make a hook for a camera and an
//! event kind, an outside system posts to `/api/v1/public/surveillance/hooks/<token>` (rynas-web
//! forwards it without a session to `public/hooks/<token>`), the event goes through the same
//! pipeline as a camera's own (recording, alerts, MQTT).
//!
//! **Owner: work package M.**
//!
//! The token ([`WEBHOOK_TOKEN_LEN`] URL-safe characters, 192 random bits) is answered once, at
//! creation; the index keeps its SHA-256 only, compared in constant time. A hook takes at most
//! [`CALLS_PER_S`] calls a second (429 beyond). An unknown or malformed token answers 404, as a
//! missing route does. A call for a disabled camera is counted and answered 202 but makes no
//! event.

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use axum::body::Bytes;
use axum::extract::rejection::JsonRejection;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use base64::Engine;
use rusqlite::{Connection, params};
use rynas_api_types::error_codes;
use rynas_api_types::surveillance::{EventDriver, EventKind, WEBHOOK_TOKEN_LEN, Webhook, WebhookCall, WebhookCreated, WebhookInput, WebhookList};
use sha2::Digest;
use subtle::ConstantTimeEq;

use crate::api::path;
use crate::api::settings::{forbidden, invalid};
use crate::camera::rights;
use crate::drivers::{NormalizedEvent, now_ms};
use crate::server::{Ctx, Fail, user_of, with_db};

/// Calls a hook takes per second.
pub const CALLS_PER_S: u32 = 10;
/// Largest body of a call.
pub const CALL_BODY_MAX: usize = 4096;
/// Longest hook name, characters.
pub const NAME_MAX: usize = 80;
/// Where outside systems post (rynas-web's public route).
const PUBLIC_PATH: &str = "/api/v1/public/surveillance/hooks/";

/// A hook's current second: its start and the calls in it.
type Window = (Instant, u32);

/// Per hook (by its token's hash): its [`Window`].
static WINDOWS: LazyLock<Mutex<HashMap<[u8; 32], Window>>> = LazyLock::new(Mutex::default);

/// Whether one more call of the hook fits in its second.
fn admit(hash: [u8; 32]) -> bool {
    let now = Instant::now();
    let mut w = WINDOWS.lock().unwrap_or_else(|e| e.into_inner());
    if w.len() > 1024 {
        w.retain(|_, (t, _)| now.duration_since(*t) < Duration::from_secs(1));
    }
    let e = w.entry(hash).or_insert((now, 0));
    if now.duration_since(e.0) >= Duration::from_secs(1) {
        *e = (now, 0);
    }
    if e.1 >= CALLS_PER_S {
        return false;
    }
    e.1 += 1;
    true
}

fn digest(token: &str) -> [u8; 32] {
    sha2::Sha256::digest(token.as_bytes()).into()
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// A new token: 24 random bytes, URL-safe base64 without padding.
fn new_token() -> Result<String, String> {
    let mut b = [0u8; WEBHOOK_TOKEN_LEN / 4 * 3];
    getrandom::fill(&mut b).map_err(|_| "no random source".to_string())?;
    let t = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(b);
    debug_assert_eq!(t.len(), WEBHOOK_TOKEN_LEN);
    Ok(t)
}

/// Whether `t` looks like a token (the length and the URL-safe alphabet).
fn token_shaped(t: &str) -> bool {
    t.len() == WEBHOOK_TOKEN_LEN && t.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn kind_text(k: EventKind) -> String {
    serde_json::to_value(k).ok().and_then(|v| v.as_str().map(str::to_string)).unwrap_or_else(|| "other".into())
}

fn kind_of(s: &str) -> EventKind {
    serde_json::from_value(serde_json::Value::String(s.into())).unwrap_or(EventKind::Other)
}

fn row(r: &rusqlite::Row<'_>) -> rusqlite::Result<Webhook> {
    Ok(Webhook {
        id: r.get::<_, i64>(0)? as u64,
        name: r.get(1)?,
        camera_id: r.get::<_, i64>(2)? as u64,
        kind: kind_of(&r.get::<_, String>(3)?),
        created_ms: r.get::<_, i64>(4)? as u64,
        last_ms: r.get::<_, Option<i64>>(5)?.map(|v| v as u64),
        uses: r.get::<_, i64>(6)? as u64,
    })
}

const COLUMNS: &str = "id, name, camera_id, kind, created_ms, last_ms, uses";

fn list_all(c: &Connection) -> Result<Vec<Webhook>, String> {
    let mut st = c.prepare(&format!("SELECT {COLUMNS} FROM webhook ORDER BY id")).map_err(|e| e.to_string())?;
    st.query_map([], row).map_err(|e| e.to_string())?.collect::<Result<_, _>>().map_err(|e| e.to_string())
}

/// The hook whose token hashes to `hash` (every hook compared, in constant time).
fn find(c: &Connection, hash: &[u8; 32]) -> Result<Option<Webhook>, String> {
    let want = hex(hash);
    let mut st = c.prepare("SELECT id, token_sha256 FROM webhook").map_err(|e| e.to_string())?;
    let rows: Vec<(i64, String)> = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?))).map_err(|e| e.to_string())?.collect::<Result<_, _>>().map_err(|e| e.to_string())?;
    let mut found: Option<i64> = None;
    for (id, h) in rows {
        if bool::from(h.as_bytes().ct_eq(want.as_bytes())) {
            found = Some(id);
        }
    }
    let Some(id) = found else { return Ok(None) };
    let mut st = c.prepare(&format!("SELECT {COLUMNS} FROM webhook WHERE id = ?1")).map_err(|e| e.to_string())?;
    let mut rows = st.query_map(params![id], row).map_err(|e| e.to_string())?;
    rows.next().transpose().map_err(|e| e.to_string())
}

fn admin(ctx: &Ctx, h: &HeaderMap) -> Result<String, Fail> {
    let user = user_of(h)?;
    if rights::is_admin(&ctx.access, &user) { Ok(user) } else { Err(forbidden("webhooks")) }
}

fn not_found() -> Fail {
    Fail(StatusCode::NOT_FOUND, error_codes::NOT_FOUND, "no such webhook".into())
}

/// `GET webhooks` (administrators).
async fn list(State(ctx): State<Ctx>, h: HeaderMap) -> Result<Json<WebhookList>, Fail> {
    admin(&ctx, &h)?;
    Ok(Json(WebhookList { hooks: with_db(&ctx, list_all).await? }))
}

/// `POST webhooks` (administrators): the token in the answer, this once.
async fn create(State(ctx): State<Ctx>, h: HeaderMap, body: Result<Json<WebhookInput>, JsonRejection>) -> Result<Json<WebhookCreated>, Fail> {
    let user = admin(&ctx, &h)?;
    let Ok(Json(mut input)) = body else { return Err(Fail(StatusCode::BAD_REQUEST, error_codes::BAD_REQUEST, "the webhook could not be read".into())) };
    input.name = input.name.trim().to_string();
    let n = input.name.chars().count();
    if n == 0 || n > NAME_MAX || input.name.chars().any(char::is_control) {
        return Err(invalid(format!("name must be 1 to {NAME_MAX} characters")));
    }
    if matches!(input.kind, EventKind::VideoLoss) {
        return Err(invalid("a webhook cannot report video loss"));
    }
    if !ctx.registry.contains(input.camera_id) {
        return Err(invalid("no such camera"));
    }
    let token = new_token().map_err(|e| {
        tracing::error!("webhook: {e}");
        Fail(StatusCode::INTERNAL_SERVER_ERROR, error_codes::INTERNAL, "no token could be made".into())
    })?;
    let hash = hex(&digest(&token));
    let created = now_ms();
    let hook = with_db(&ctx, move |c| {
        c.execute(
            "INSERT INTO webhook (name, camera_id, kind, token_sha256, created_ms) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![input.name, input.camera_id as i64, kind_text(input.kind), hash, created as i64],
        )
        .map_err(|e| e.to_string())?;
        Ok(Webhook { id: c.last_insert_rowid() as u64, name: input.name, camera_id: input.camera_id, kind: input.kind, created_ms: created, last_ms: None, uses: 0 })
    })
    .await?;
    tracing::info!("webhook {} for camera {} made by {user}", hook.id, hook.camera_id);
    let path = format!("{PUBLIC_PATH}{token}");
    Ok(Json(WebhookCreated { hook, token, path }))
}

/// `DELETE webhooks/{id}` (administrators).
async fn remove(State(ctx): State<Ctx>, h: HeaderMap, Path(id): Path<u64>) -> Result<Response, Fail> {
    let user = admin(&ctx, &h)?;
    let gone = with_db(&ctx, move |c| c.execute("DELETE FROM webhook WHERE id = ?1", params![id as i64]).map_err(|e| e.to_string())).await?;
    if gone == 0 {
        return Err(not_found());
    }
    tracing::info!("webhook {id} deleted by {user}");
    Ok(StatusCode::NO_CONTENT.into_response())
}

/// `POST public/hooks/{token}` (no user: the token is the right): 202, the event through the
/// pipeline.
async fn call(State(ctx): State<Ctx>, Path(token): Path<String>, body: Bytes) -> Result<Response, Fail> {
    if !token_shaped(&token) {
        return Err(not_found());
    }
    let hash = digest(&token);
    drop(token);
    let hook = with_db(&ctx, move |c| find(c, &hash)).await?.ok_or_else(not_found)?;
    if !admit(hash) {
        return Err(Fail(StatusCode::TOO_MANY_REQUESTS, error_codes::RATE_LIMITED, format!("at most {CALLS_PER_S} calls a second")));
    }
    if body.len() > CALL_BODY_MAX {
        return Err(Fail(StatusCode::PAYLOAD_TOO_LARGE, error_codes::BAD_REQUEST, format!("the body must be at most {CALL_BODY_MAX} bytes")));
    }
    let call: WebhookCall = if body.iter().all(u8::is_ascii_whitespace) {
        WebhookCall::default()
    } else {
        serde_json::from_slice(&body).map_err(|_| Fail(StatusCode::BAD_REQUEST, error_codes::BAD_REQUEST, "the body must be {\"active\": true|false} or empty".into()))?
    };
    let at = now_ms();
    let id = hook.id;
    with_db(&ctx, move |c| c.execute("UPDATE webhook SET last_ms = ?2, uses = uses + 1 WHERE id = ?1", params![id as i64, at as i64]).map_err(|e| e.to_string())).await?;
    if ctx.registry.get(hook.camera_id).is_some_and(|e| e.camera.enabled) {
        let ev = NormalizedEvent { camera: hook.camera_id, kind: hook.kind, active: call.active.unwrap_or(true), topic: "webhook".into(), raw: String::new(), received_at_ms: at, camera_time: None, pulse: false };
        ctx.pipeline.event(hook.camera_id, EventDriver::HttpPush, &ev);
    }
    tracing::debug!("webhook {id} called");
    Ok(StatusCode::ACCEPTED.into_response())
}

/// `GET`/`POST webhooks`, `DELETE webhooks/{id}` (administrators) and the public
/// `public/hooks/{token}`.
pub fn routes() -> Router<Ctx> {
    Router::new()
        .route(&path("webhooks"), get(list).post(create))
        .route(&path("webhooks/{id}"), delete(remove))
        .route(&path("public/hooks/{token}"), post(call))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rynas_api_types::surveillance::internal::{AccessFile, AccessUser};
    use rynas_api_types::surveillance::{CameraAddress, CameraInput};

    fn as_user(user: &str) -> HeaderMap {
        let mut h = HeaderMap::new();
        h.insert(crate::server::USER_HEADER, user.parse().unwrap());
        h
    }

    fn bench() -> (tempfile::TempDir, Ctx, u64) {
        let d = tempfile::tempdir().unwrap();
        let ctx = Ctx::new(crate::db::open(&d.path().join(crate::db::FILE)).unwrap(), "9.9.9").unwrap();
        let user = |name: &str, admin| AccessUser { name: name.into(), groups: Vec::new(), admin };
        ctx.access.replace(AccessFile { revision: 1, users: vec![user("admin", true), user("bob", false)] });
        let id = {
            let c = ctx.db.lock().unwrap();
            let input = CameraInput { name: "Camera one".into(), enabled: true, address: CameraAddress { host: "198.51.100.7".into(), http_port: 80, ..Default::default() }, ..Default::default() };
            let id = crate::camera::store::insert(&c, &input).unwrap();
            ctx.registry.fill(&c).unwrap();
            id
        };
        (d, ctx, id)
    }

    async fn hit(ctx: &Ctx, token: &str, body: &[u8]) -> StatusCode {
        match call(State(ctx.clone()), Path(token.to_string()), Bytes::copy_from_slice(body)).await {
            Ok(r) => r.status(),
            Err(f) => f.0,
        }
    }

    #[test]
    fn tokens_are_long_random_and_url_safe() {
        let (a, b) = (new_token().unwrap(), new_token().unwrap());
        assert_ne!(a, b);
        assert!(token_shaped(&a) && token_shaped(&b));
        assert!(!token_shaped("short") && !token_shaped(&format!("{}+", &a[1..])));
        assert_eq!(kind_of(&kind_text(EventKind::Line)), EventKind::Line);
    }

    #[tokio::test]
    async fn hooks_are_made_by_administrators_and_called_with_their_token() {
        let (_d, ctx, cam) = bench();
        let input = |name: &str, camera_id| Ok(Json(WebhookInput { name: name.into(), camera_id, kind: EventKind::Io }));
        assert_eq!(create(State(ctx.clone()), as_user("bob"), input("Door", cam)).await.err().map(|f| f.0), Some(StatusCode::FORBIDDEN));
        assert_eq!(create(State(ctx.clone()), as_user("admin"), input(" ", cam)).await.err().map(|f| f.0), Some(StatusCode::BAD_REQUEST));
        assert_eq!(create(State(ctx.clone()), as_user("admin"), input("Door", 999)).await.err().map(|f| f.0), Some(StatusCode::BAD_REQUEST));
        let made = create(State(ctx.clone()), as_user("admin"), input("Door", cam)).await.ok().unwrap().0;
        assert_eq!(made.token.len(), WEBHOOK_TOKEN_LEN);
        assert_eq!(made.path, format!("/api/v1/public/surveillance/hooks/{}", made.token));
        assert_eq!((made.hook.kind, made.hook.uses), (EventKind::Io, 0));

        // only the hash is kept
        let stored: Vec<String> = {
            let c = ctx.db.lock().unwrap();
            let mut st = c.prepare("SELECT name || camera_id || kind || token_sha256 FROM webhook").unwrap();
            st.query_map([], |r| r.get(0)).unwrap().map(Result::unwrap).collect()
        };
        assert!(stored.iter().all(|s| !s.contains(&made.token)));
        assert!(stored[0].ends_with(&hex(&digest(&made.token))));
        // the list never shows a token
        let listed = list(State(ctx.clone()), as_user("admin")).await.ok().unwrap().0;
        assert!(!serde_json::to_string(&listed).unwrap().contains(&made.token));
        assert!(list(State(ctx.clone()), as_user("bob")).await.is_err());

        // a wrong, a malformed and a near token: 404
        let mut near = made.token.clone().into_bytes();
        near[0] = if near[0] == b'A' { b'B' } else { b'A' };
        assert_eq!(hit(&ctx, std::str::from_utf8(&near).unwrap(), b"").await, StatusCode::NOT_FOUND);
        assert_eq!(hit(&ctx, "../../x", b"").await, StatusCode::NOT_FOUND);
        // the right one: 202, counted; bodies checked
        assert_eq!(hit(&ctx, &made.token, b"").await, StatusCode::ACCEPTED);
        assert_eq!(hit(&ctx, &made.token, br#"{"active":false}"#).await, StatusCode::ACCEPTED);
        assert_eq!(hit(&ctx, &made.token, b"nope").await, StatusCode::BAD_REQUEST);
        assert_eq!(hit(&ctx, &made.token, &[b' '; CALL_BODY_MAX + 1]).await, StatusCode::PAYLOAD_TOO_LARGE);
        let listed = list(State(ctx.clone()), as_user("admin")).await.ok().unwrap().0;
        assert_eq!(listed.hooks[0].uses, 2);
        assert!(listed.hooks[0].last_ms.is_some());

        // 10 calls a second, then 429; the next second takes calls again
        let mut codes = Vec::new();
        for _ in 0..12 {
            codes.push(hit(&ctx, &made.token, b"").await);
        }
        assert!(codes.contains(&StatusCode::TOO_MANY_REQUESTS), "{codes:?}");
        assert!(codes.iter().filter(|c| **c != StatusCode::TOO_MANY_REQUESTS).count() <= CALLS_PER_S as usize);
        tokio::time::sleep(Duration::from_millis(1100)).await;
        assert_eq!(hit(&ctx, &made.token, b"").await, StatusCode::ACCEPTED);

        // deleted: 404 for the token and the id
        assert_eq!(remove(State(ctx.clone()), as_user("bob"), Path(made.hook.id)).await.err().map(|f| f.0), Some(StatusCode::FORBIDDEN));
        assert_eq!(remove(State(ctx.clone()), as_user("admin"), Path(made.hook.id)).await.ok().map(|r| r.status()), Some(StatusCode::NO_CONTENT));
        assert_eq!(remove(State(ctx.clone()), as_user("admin"), Path(made.hook.id)).await.err().map(|f| f.0), Some(StatusCode::NOT_FOUND));
        assert_eq!(hit(&ctx, &made.token, b"").await, StatusCode::NOT_FOUND);
    }
}
