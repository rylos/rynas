//! The API on the plugin socket: only rynas-web (or root) may connect, the user comes from
//! `x-rynas-user`, and the daemon leaves after `idle` without requests (systemd keeps the
//! socket and starts it again on the next one; D-PH-PKG).

use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use axum::extract::connect_info::Connected;
use axum::extract::{ConnectInfo, Path, Query, Request, State};
use axum::http::StatusCode;
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::serve::IncomingStream;
use axum::{Json, Router};
use rusqlite::Connection;
use rynas_api_types::photos::internal::{Changed, INTERNAL_CHANGED, INTERNAL_SYNC};
use rynas_api_types::photos::{LibraryList, PLUGIN_ID, PhotosStatus};
use rynas_api_types::{ApiError, error_codes};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::Notify;

/// The header rynas-web puts the session user in.
pub const USER_HEADER: &str = "x-rynas-user";

/// Shared by the handlers.
#[derive(Clone)]
pub struct Ctx {
    pub db: Arc<std::sync::Mutex<Connection>>,
    pub version: &'static str,
    pub activity: Arc<Activity>,
    pub work: crate::work::Handle,
    /// Where the renditions live (`--cache-dir`).
    pub cache: Arc<std::path::PathBuf>,
}

/// When the last request ended and how many are running (the index work counts as one while
/// anything is queued): the idle exit waits for both.
pub struct Activity {
    start: Instant,
    last_ms: AtomicU64,
    running: AtomicUsize,
    changed: Notify,
}

impl Default for Activity {
    fn default() -> Self {
        Self { start: Instant::now(), last_ms: AtomicU64::new(0), running: AtomicUsize::new(0), changed: Notify::new() }
    }
}

impl Activity {
    fn now_ms(&self) -> u64 {
        self.start.elapsed().as_millis() as u64
    }

    /// A request, or the index work, starts: the idle exit waits.
    pub(crate) fn begin(&self) {
        self.running.fetch_add(1, Ordering::SeqCst);
    }

    /// It ended: the idle time counts from now.
    pub(crate) fn end(&self) {
        self.last_ms.store(self.now_ms(), Ordering::SeqCst);
        self.running.fetch_sub(1, Ordering::SeqCst);
        self.changed.notify_one();
    }

    /// Returns once nothing ran for `idle`: one timer for the remaining time, no polling.
    pub async fn idle(&self, idle: Duration) {
        loop {
            let quiet = Duration::from_millis(self.now_ms().saturating_sub(self.last_ms.load(Ordering::SeqCst)));
            if self.running.load(Ordering::SeqCst) == 0 && quiet >= idle {
                return;
            }
            let wait = if self.running.load(Ordering::SeqCst) > 0 { idle } else { idle - quiet };
            // a request ending wakes it early, to measure again from that end
            let _ = tokio::time::timeout(wait, self.changed.notified()).await;
        }
    }
}

/// One running thing of [`Activity`], ended when dropped: also when the client goes away and
/// the handler with it.
struct Busy(Arc<Activity>);

impl Busy {
    fn new(a: &Arc<Activity>) -> Self {
        a.begin();
        Self(a.clone())
    }
}

impl Drop for Busy {
    fn drop(&mut self) {
        self.0.end();
    }
}

/// A streamed body that counts as running until it is sent or dropped.
struct Held {
    inner: axum::body::BodyDataStream,
    _busy: Busy,
}

impl futures_core::Stream for Held {
    type Item = Result<axum::body::Bytes, axum::Error>;

    fn poll_next(mut self: std::pin::Pin<&mut Self>, cx: &mut std::task::Context<'_>) -> std::task::Poll<Option<Self::Item>> {
        std::pin::Pin::new(&mut self.inner).poll_next(cx)
    }
}

/// Counts a request from its start to the end of its answer: a file streamed for longer than
/// the idle time (a video on pause) is not cut by the idle exit.
async fn track(State(ctx): State<Ctx>, req: Request, next: Next) -> Response {
    use axum::body::HttpBody;
    let busy = Busy::new(&ctx.activity);
    let r = next.run(req).await;
    if r.body().size_hint().exact().is_some() {
        return r;
    }
    r.map(|b| axum::body::Body::from_stream(Held { inner: b.into_data_stream(), _busy: busy }))
}

/// An error answer: `{code, message}` with its status.
struct Fail(StatusCode, &'static str, String);

impl IntoResponse for Fail {
    fn into_response(self) -> Response {
        (self.0, Json(ApiError::new(self.1, self.2))).into_response()
    }
}

fn error(status: StatusCode, code: &'static str, message: impl Into<String>) -> Response {
    Fail(status, code, message.into()).into_response()
}

/// The user rynas-web forwards: a Linux user name, never empty.
fn user_of(req: &axum::http::HeaderMap) -> Result<String, Fail> {
    let u = req.get(USER_HEADER).and_then(|v| v.to_str().ok()).unwrap_or("");
    let ok = !u.is_empty() && u.len() <= 64 && !u.starts_with('-') && u.chars().all(|c| c.is_ascii_alphanumeric() || "._-@$".contains(c));
    if ok { Ok(u.to_string()) } else { Err(Fail(StatusCode::UNAUTHORIZED, error_codes::UNAUTHENTICATED, "no user given".into())) }
}

/// Runs `f` on the index off the async threads.
async fn with_db<T: Send + 'static>(ctx: &Ctx, f: impl FnOnce(&Connection) -> Result<T, String> + Send + 'static) -> Result<T, Fail> {
    let db = ctx.db.clone();
    tokio::task::spawn_blocking(move || f(&db.lock().unwrap_or_else(|e| e.into_inner())))
        .await
        .map_err(|e| e.to_string())
        .and_then(|r| r)
        .map_err(|e| {
            tracing::error!("index: {e}");
            Fail(StatusCode::INTERNAL_SERVER_ERROR, error_codes::INTERNAL, "the photo index could not be read".into())
        })
}

async fn status(State(ctx): State<Ctx>, headers: axum::http::HeaderMap) -> Result<Json<PhotosStatus>, Fail> {
    let user = user_of(&headers)?;
    let version = ctx.version;
    let s = with_db(&ctx, move |c| {
        let libs = crate::db::libraries(c, &user)?;
        Ok(PhotosStatus {
            version: version.to_string(),
            schema: crate::db::schema(c)?,
            libraries: libs.len() as u32,
            assets: libs.iter().map(|l| l.assets).sum(),
            queued: crate::db::queued(c, &user)?,
        })
    })
    .await?;
    Ok(Json(s))
}

async fn libraries(State(ctx): State<Ctx>, headers: axum::http::HeaderMap) -> Result<Json<LibraryList>, Fail> {
    let user = user_of(&headers)?;
    let libraries = with_db(&ctx, move |c| crate::db::libraries(c, &user)).await?;
    Ok(Json(LibraryList { libraries }))
}

/// Whether an `If-None-Match` names `etag` (or is `*`); weak tags compare equal.
fn etag_matches(header: Option<&axum::http::HeaderValue>, etag: &str) -> bool {
    let Some(v) = header.and_then(|v| v.to_str().ok()) else { return false };
    v.split(',').map(str::trim).any(|t| t == "*" || t.strip_prefix("W/").unwrap_or(t) == etag)
}

/// A rendition of an asset the user reads: 404 when the asset is not theirs or the file is
/// not made yet; streamed from the cache, immutable (the name holds the hash and the recipe).
async fn rendition(ctx: Ctx, headers: axum::http::HeaderMap, id: i64, which: crate::thumb::Which) -> Result<Response, Fail> {
    let user = user_of(&headers)?;
    // the user's own rights, or those of who put it in an album shared with them
    let reader = with_db(&ctx, move |c| Ok(crate::albums::reader_for(c, &user, id)?.unwrap_or(user))).await?;
    rendition_as(ctx, headers, id, which, reader).await
}

/// [`rendition`] with the rights of `reader`.
async fn rendition_as(ctx: Ctx, headers: axum::http::HeaderMap, id: i64, which: crate::thumb::Which, reader: String) -> Result<Response, Fail> {
    use axum::http::header;
    let found = with_db(&ctx, move |c| {
        use rusqlite::OptionalExtension;
        c.prepare_cached(
            "SELECT a.hash_b3, a.thumb_rev, a.turn FROM asset a
             JOIN library_reader r ON r.library_id = a.library_id AND r.user = ?2
             WHERE a.id = ?1",
        )
        .and_then(|mut st| {
            st.query_row(rusqlite::params![id, reader], |r| Ok((r.get::<_, Option<Vec<u8>>>(0)?, r.get::<_, Option<i64>>(1)?, r.get::<_, i64>(2)?))).optional()
        })
        .map_err(|e| e.to_string())
    })
    .await?;
    let Some((hash, rev, turn)) = found else {
        return Err(Fail(StatusCode::NOT_FOUND, error_codes::NOT_FOUND, "no such item".into()));
    };
    let not_yet = || Fail(StatusCode::NOT_FOUND, error_codes::NOT_FOUND, "not generated yet".into());
    let hash: [u8; 32] = match hash.as_deref().map(<[u8; 32]>::try_from) {
        Some(Ok(h)) if rev == Some(crate::thumb::RECIPE) => h,
        _ => return Err(not_yet()),
    };
    let turn = crate::thumb::quarter(turn);
    let etag = crate::thumb::etag(&hash, which, turn);
    let cache_control = "private, max-age=31536000, immutable";
    if etag_matches(headers.get(header::IF_NONE_MATCH), &etag) {
        return Ok((StatusCode::NOT_MODIFIED, [(header::ETAG, etag), (header::CACHE_CONTROL, cache_control.to_string())]).into_response());
    }
    let path = if turn == 0 {
        crate::thumb::cache_path(&ctx.cache, which, &hash)
    } else {
        // turned on the first request, outside the index lock
        let cache = ctx.cache.clone();
        tokio::task::spawn_blocking(move || crate::thumb::turned(&cache, which, &hash, turn))
            .await
            .map_err(|e| e.to_string())
            .and_then(|r| r)
            .map_err(|e| {
                tracing::warn!("asset {id}: turning its rendition: {e}");
                Fail(StatusCode::INTERNAL_SERVER_ERROR, error_codes::INTERNAL, "the rendition could not be turned".into())
            })?
            .ok_or_else(not_yet)?
    };
    let file = tokio::fs::File::open(&path).await.map_err(|_| not_yet())?;
    let len = file.metadata().await.map_err(|_| not_yet())?.len();
    let body = axum::body::Body::from_stream(tokio_util::io::ReaderStream::new(file));
    Ok((
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "image/jpeg".to_string()),
            (header::CONTENT_LENGTH, len.to_string()),
            (header::ETAG, etag),
            (header::CACHE_CONTROL, cache_control.to_string()),
        ],
        body,
    )
        .into_response())
}

/// `GET asset/{id}/thumb`
async fn thumb(State(ctx): State<Ctx>, Path(id): Path<i64>, headers: axum::http::HeaderMap) -> Result<Response, Fail> {
    rendition(ctx, headers, id, crate::thumb::Which::Thumb).await
}

/// `GET asset/{id}/preview`
async fn preview(State(ctx): State<Ctx>, Path(id): Path<i64>, headers: axum::http::HeaderMap) -> Result<Response, Fail> {
    rendition(ctx, headers, id, crate::thumb::Which::Preview).await
}

/// The `space` and `view` (and the month's `v`, ignored: it only makes the URL change with the
/// contents) of the timeline routes.
#[derive(Debug, Default, serde::Deserialize)]
struct TimelineQuery {
    #[serde(default)]
    space: rynas_api_types::photos::Space,
    #[serde(default)]
    view: rynas_api_types::photos::View,
    /// One of the user's albums instead of the view.
    #[serde(default)]
    album: Option<i64>,
    /// A search instead of the view ([`crate::search`]).
    #[serde(default)]
    q: Option<String>,
    #[serde(default)]
    v: Option<String>,
}

/// What a timeline route shows: an album, a search or a view.
fn scope_of(c: &Connection, user: &str, q: &TimelineQuery) -> Result<Result<crate::timeline::Scope, Fail>, String> {
    use crate::timeline::Scope;
    if let Some(id) = q.album {
        return Ok(match crate::albums::cond(c, user, id)? {
            Some(scope) => Ok(scope),
            None => Err(Fail(StatusCode::NOT_FOUND, error_codes::NOT_FOUND, "no such album".into())),
        });
    }
    if let Some(text) = q.q.as_deref() {
        return Ok(crate::search::parse(text).map(|c| Scope::Rows(c.0)).map_err(|b| Fail(StatusCode::BAD_REQUEST, error_codes::INVALID_VALUE, b.0)));
    }
    Ok(Ok(Scope::View(q.view)))
}

fn refused(r: crate::albums::Refused) -> Fail {
    use crate::albums::Refused;
    match r {
        Refused::Missing => Fail(StatusCode::NOT_FOUND, error_codes::NOT_FOUND, "no such album".into()),
        Refused::Forbidden => Fail(StatusCode::FORBIDDEN, error_codes::FORBIDDEN, "your role in this album does not allow it".into()),
        Refused::Bad(field, msg) => Fail(StatusCode::BAD_REQUEST, error_codes::INVALID_VALUE, format!("{field}: {msg}")),
        Refused::Db(e) => {
            tracing::error!("index: {e}");
            Fail(StatusCode::INTERNAL_SERVER_ERROR, error_codes::INTERNAL, "the photo index could not be read".into())
        }
    }
}

/// Runs an album operation on the index.
async fn album_op<T: Send + 'static>(ctx: &Ctx, f: impl FnOnce(&Connection) -> Result<T, crate::albums::Refused> + Send + 'static) -> Result<T, Fail> {
    with_db(ctx, move |c| Ok(f(c))).await?.map_err(refused)
}

/// `POST assets/edit`
async fn asset_edit(
    State(ctx): State<Ctx>,
    headers: axum::http::HeaderMap,
    Json(req): Json<rynas_api_types::photos::AssetEdit>,
) -> Result<Json<rynas_api_types::photos::EditResult>, Fail> {
    let user = user_of(&headers)?;
    let reset = req.reset;
    let r = with_db(&ctx, move |c| crate::edits::edit(c, &user, &req))
        .await?
        .map(Json)
        .map_err(|b| Fail(StatusCode::BAD_REQUEST, error_codes::INVALID_VALUE, format!("{}: {}", b.0, b.1)))?;
    if reset {
        // the files' own metadata are read again
        ctx.work.wake();
    }
    Ok(r)
}

/// `PUT albums/{id}/members`
async fn album_members(
    State(ctx): State<Ctx>,
    Path(id): Path<i64>,
    headers: axum::http::HeaderMap,
    Json(req): Json<rynas_api_types::photos::AlbumMembers>,
) -> Result<Json<rynas_api_types::photos::Album>, Fail> {
    let user = user_of(&headers)?;
    Ok(Json(album_op(&ctx, move |c| crate::albums::set_members(c, &user, id, &req)).await?))
}

/// `GET users`
async fn users(State(ctx): State<Ctx>, headers: axum::http::HeaderMap) -> Result<Json<rynas_api_types::photos::UserList>, Fail> {
    let user = user_of(&headers)?;
    Ok(Json(with_db(&ctx, move |c| crate::albums::users(c, &user)).await?))
}

/// The `day` (MM-DD) and `year` of the browser for `GET memories`.
#[derive(Debug, Default, serde::Deserialize)]
struct MemoriesQuery {
    #[serde(default)]
    day: String,
    #[serde(default)]
    year: i32,
}

/// `GET memories?day=MM-DD&year=YYYY`
async fn memories(State(ctx): State<Ctx>, Query(q): Query<MemoriesQuery>, headers: axum::http::HeaderMap) -> Result<Json<rynas_api_types::photos::Memories>, Fail> {
    let user = user_of(&headers)?;
    let m = with_db(&ctx, move |c| crate::timeline::memories(c, &user, &q.day, q.year)).await?;
    m.map(Json).ok_or_else(|| Fail(StatusCode::BAD_REQUEST, error_codes::BAD_REQUEST, "day is MM-DD".into()))
}

/// `GET places`
async fn places(State(ctx): State<Ctx>, headers: axum::http::HeaderMap) -> Result<Json<rynas_api_types::photos::PlaceList>, Fail> {
    let user = user_of(&headers)?;
    Ok(Json(with_db(&ctx, move |c| crate::geo::list(c, &user)).await?))
}

/// Where rynasd puts the map (`--map-dir`; [`rynas_api_types::photos::map::DIR`] by default).
pub static MAP_DIR: std::sync::OnceLock<String> = std::sync::OnceLock::new();

/// `GET map/points`
async fn map_points(State(ctx): State<Ctx>, headers: axum::http::HeaderMap) -> Result<Json<rynas_api_types::photos::MapPoints>, Fail> {
    let user = user_of(&headers)?;
    Ok(Json(with_db(&ctx, move |c| crate::timeline::map_points(c, &user)).await?))
}

/// `GET map/world.pmtiles`: the offline map rynasd downloaded, in ranges (the browser's PMTiles
/// reader asks for the parts it draws). Kept by the browser for a day, its version in the ETag.
async fn map_file(headers: axum::http::HeaderMap) -> Result<Response, Fail> {
    use axum::http::header;
    user_of(&headers)?;
    let dir = MAP_DIR.get().cloned().unwrap_or_else(|| rynas_api_types::photos::map::DIR.to_string());
    let file = rynas_api_types::photos::map::FILE.to_string();
    let meta = std::fs::metadata(std::path::Path::new(&dir).join(&file)).map_err(|_| Fail(StatusCode::NOT_FOUND, error_codes::NOT_FOUND, "no map on this NAS".into()))?;
    let mtime = meta.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0, |d| d.as_secs());
    let etag = format!("\"{:x}-{:x}\"", meta.len(), mtime);
    let mut r = send_file(&headers, dir, file.clone(), Some("application/octet-stream".into()), None, file, false, Vec::new()).await?;
    let h = r.headers_mut();
    h.insert(header::CACHE_CONTROL, axum::http::HeaderValue::from_static("private, max-age=86400"));
    if let Ok(v) = axum::http::HeaderValue::from_str(&etag) {
        h.insert(header::ETAG, v);
    }
    Ok(r)
}

#[derive(Debug, Default, serde::Deserialize)]
struct PeopleQuery {
    #[serde(default)]
    hidden: bool,
}

/// `GET people?hidden=`
async fn people(State(ctx): State<Ctx>, Query(q): Query<PeopleQuery>, headers: axum::http::HeaderMap) -> Result<Json<rynas_api_types::photos::People>, Fail> {
    let user = user_of(&headers)?;
    Ok(Json(with_db(&ctx, move |c| crate::people::list(c, &user, q.hidden)).await?))
}

/// `PATCH person/{id}`
async fn person_patch(
    State(ctx): State<Ctx>,
    Path(id): Path<i64>,
    headers: axum::http::HeaderMap,
    Json(p): Json<rynas_api_types::photos::PersonPatch>,
) -> Result<Json<serde_json::Value>, Fail> {
    let user = user_of(&headers)?;
    match with_db(&ctx, move |c| crate::people::patch(c, &user, id, &p)).await? {
        Ok(true) => Ok(Json(serde_json::json!({}))),
        Ok(false) => Err(Fail(StatusCode::NOT_FOUND, error_codes::NOT_FOUND, "no such person".into())),
        Err(e) => Err(Fail(StatusCode::BAD_REQUEST, error_codes::BAD_REQUEST, e)),
    }
}

/// `POST people/merge`
async fn people_merge(State(ctx): State<Ctx>, headers: axum::http::HeaderMap, Json(m): Json<rynas_api_types::photos::PeopleMerge>) -> Result<Json<serde_json::Value>, Fail> {
    let user = user_of(&headers)?;
    if m.from.len() > 100 {
        return Err(Fail(StatusCode::BAD_REQUEST, error_codes::BAD_REQUEST, "at most 100 people at once".into()));
    }
    if with_db(&ctx, move |c| crate::people::merge(c, &user, m.into, &m.from)).await? {
        Ok(Json(serde_json::json!({})))
    } else {
        Err(Fail(StatusCode::NOT_FOUND, error_codes::NOT_FOUND, "no such person".into()))
    }
}

async fn face_thumb(State(ctx): State<Ctx>, Path(id): Path<i64>, headers: axum::http::HeaderMap) -> Result<Response, Fail> {
    use axum::http::header;
    let user = user_of(&headers)?;
    let face = with_db(&ctx, move |c| crate::people::face_box(c, &user, id)).await?;
    let face = face.ok_or_else(|| Fail(StatusCode::NOT_FOUND, error_codes::NOT_FOUND, "no such face".into()))?;
    // cut outside the index lock: a page asks for many faces at once
    let cache = ctx.cache.clone();
    let jpeg = tokio::task::spawn_blocking(move || crate::people::face_thumb(&cache, &face))
        .await
        .map_err(|e| e.to_string())
        .and_then(|r| r)
        .map_err(|e| {
            tracing::warn!("face {id}: {e}");
            Fail(StatusCode::INTERNAL_SERVER_ERROR, error_codes::INTERNAL, "the face could not be cut".into())
        })?;
    Ok(([(header::CONTENT_TYPE, "image/jpeg"), (header::CACHE_CONTROL, "private, max-age=604800")], jpeg).into_response())
}

/// `GET asset/{id}/faces`
async fn asset_faces(State(ctx): State<Ctx>, Path(id): Path<i64>, headers: axum::http::HeaderMap) -> Result<Json<rynas_api_types::photos::AssetFaces>, Fail> {
    let user = user_of(&headers)?;
    with_db(&ctx, move |c| crate::people::asset_faces(c, &user, id))
        .await?
        .map(Json)
        .ok_or_else(|| Fail(StatusCode::NOT_FOUND, error_codes::NOT_FOUND, "no such photo".into()))
}

/// `PATCH face/{id}`
async fn face_move(
    State(ctx): State<Ctx>,
    Path(id): Path<i64>,
    headers: axum::http::HeaderMap,
    Json(m): Json<rynas_api_types::photos::FaceMove>,
) -> Result<Json<rynas_api_types::photos::FaceMoved>, Fail> {
    let user = user_of(&headers)?;
    with_db(&ctx, move |c| crate::people::move_face(c, &user, id, &m))
        .await?
        .map(|person| Json(rynas_api_types::photos::FaceMoved { person }))
        .ok_or_else(|| Fail(StatusCode::NOT_FOUND, error_codes::NOT_FOUND, "no such face or person".into()))
}

/// `GET trash`
async fn trash_list(State(ctx): State<Ctx>, headers: axum::http::HeaderMap) -> Result<Json<rynas_api_types::photos::TrashList>, Fail> {
    let user = user_of(&headers)?;
    Ok(Json(with_db(&ctx, move |c| crate::trash::list(c, &user)).await?))
}

/// `POST trash`: the photos about to go to the recycle bin.
async fn trash_put(State(ctx): State<Ctx>, headers: axum::http::HeaderMap, Json(req): Json<rynas_api_types::photos::IdList>) -> Result<Json<serde_json::Value>, Fail> {
    let user = user_of(&headers)?;
    too_many(&req.ids)?;
    let n = with_db(&ctx, move |c| crate::trash::put(c, &user, &req.ids)).await?;
    Ok(Json(serde_json::json!({ "recorded": n })))
}

/// `POST trash/restore`: the page moved their files back.
async fn trash_restore(State(ctx): State<Ctx>, headers: axum::http::HeaderMap, Json(req): Json<rynas_api_types::photos::IdList>) -> Result<Json<serde_json::Value>, Fail> {
    let user = user_of(&headers)?;
    too_many(&req.ids)?;
    let n = with_db(&ctx, move |c| crate::trash::restore(c, &user, &req.ids)).await?;
    // rynasd reports the moved files' folders; the queue looks again for what came back
    ctx.work.wake();
    Ok(Json(serde_json::json!({ "restoring": n })))
}

/// `POST trash/forget`: entries whose files are gone for good.
async fn trash_forget(State(ctx): State<Ctx>, headers: axum::http::HeaderMap, Json(req): Json<rynas_api_types::photos::IdList>) -> Result<Json<serde_json::Value>, Fail> {
    let user = user_of(&headers)?;
    too_many(&req.ids)?;
    let n = with_db(&ctx, move |c| crate::trash::forget(c, &user, &req.ids)).await?;
    Ok(Json(serde_json::json!({ "forgotten": n })))
}

/// `GET trash/{id}/thumb`: the thumbnail the cache kept.
async fn trash_thumb(State(ctx): State<Ctx>, Path(id): Path<i64>, headers: axum::http::HeaderMap) -> Result<Response, Fail> {
    use axum::http::header;
    let user = user_of(&headers)?;
    let hash = with_db(&ctx, move |c| crate::trash::hash_of(c, &user, id)).await?;
    let not_found = || Fail(StatusCode::NOT_FOUND, error_codes::NOT_FOUND, "no thumbnail".into());
    let hash = hash.ok_or_else(not_found)?;
    let jpeg = tokio::fs::read(crate::thumb::cache_path(&ctx.cache, crate::thumb::Which::Thumb, &hash)).await.map_err(|_| not_found())?;
    Ok(([(header::CONTENT_TYPE, "image/jpeg"), (header::CACHE_CONTROL, "private, max-age=604800")], jpeg).into_response())
}

/// `POST upload/check`
async fn upload_check(State(ctx): State<Ctx>, headers: axum::http::HeaderMap, Json(q): Json<rynas_api_types::photos::UploadCheck>) -> Result<Json<rynas_api_types::photos::UploadKnown>, Fail> {
    let user = user_of(&headers)?;
    if q.hashes.len() > rynas_api_types::photos::UPLOAD_CHECK_MAX {
        return Err(Fail(StatusCode::BAD_REQUEST, error_codes::BAD_REQUEST, format!("at most {} hashes", rynas_api_types::photos::UPLOAD_CHECK_MAX)));
    }
    let known = with_db(&ctx, move |c| crate::people::known(c, &user, &q.hashes)).await?;
    Ok(Json(rynas_api_types::photos::UploadKnown { known }))
}

/// `GET albums`
async fn albums(State(ctx): State<Ctx>, headers: axum::http::HeaderMap) -> Result<Json<rynas_api_types::photos::AlbumList>, Fail> {
    let user = user_of(&headers)?;
    Ok(Json(with_db(&ctx, move |c| crate::albums::list(c, &user)).await?))
}

/// `POST albums`
async fn album_create(
    State(ctx): State<Ctx>,
    headers: axum::http::HeaderMap,
    Json(req): Json<rynas_api_types::photos::AlbumCreate>,
) -> Result<Json<rynas_api_types::photos::Album>, Fail> {
    let user = user_of(&headers)?;
    if req.ids.len() > rynas_api_types::photos::MAX_IDS {
        too_many(&req.ids)?;
    }
    Ok(Json(album_op(&ctx, move |c| crate::albums::create(c, &user, &req)).await?))
}

/// `GET albums/{id}`
async fn album_get(State(ctx): State<Ctx>, Path(id): Path<i64>, headers: axum::http::HeaderMap) -> Result<Json<rynas_api_types::photos::Album>, Fail> {
    let user = user_of(&headers)?;
    let found = with_db(&ctx, move |c| crate::albums::get(c, &user, id)).await?;
    found.map(Json).ok_or_else(|| refused(crate::albums::Refused::Missing))
}

/// `PATCH albums/{id}`
async fn album_update(
    State(ctx): State<Ctx>,
    Path(id): Path<i64>,
    headers: axum::http::HeaderMap,
    Json(req): Json<rynas_api_types::photos::AlbumPatch>,
) -> Result<Json<rynas_api_types::photos::Album>, Fail> {
    let user = user_of(&headers)?;
    Ok(Json(album_op(&ctx, move |c| crate::albums::update(c, &user, id, &req)).await?))
}

/// `DELETE albums/{id}`
async fn album_delete(State(ctx): State<Ctx>, Path(id): Path<i64>, headers: axum::http::HeaderMap) -> Result<StatusCode, Fail> {
    let user = user_of(&headers)?;
    album_op(&ctx, move |c| crate::albums::delete(c, &user, id)).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// `POST albums/{id}/add`
async fn album_add(
    State(ctx): State<Ctx>,
    Path(id): Path<i64>,
    headers: axum::http::HeaderMap,
    Json(req): Json<rynas_api_types::photos::IdList>,
) -> Result<Json<rynas_api_types::photos::AlbumChange>, Fail> {
    let user = user_of(&headers)?;
    too_many(&req.ids)?;
    Ok(Json(album_op(&ctx, move |c| crate::albums::add(c, &user, id, &req.ids)).await?))
}

/// `POST albums/{id}/remove`
async fn album_remove(
    State(ctx): State<Ctx>,
    Path(id): Path<i64>,
    headers: axum::http::HeaderMap,
    Json(req): Json<rynas_api_types::photos::IdList>,
) -> Result<Json<rynas_api_types::photos::AlbumChange>, Fail> {
    let user = user_of(&headers)?;
    too_many(&req.ids)?;
    Ok(Json(album_op(&ctx, move |c| crate::albums::remove(c, &user, id, &req.ids)).await?))
}

/// A JSON answer with its cache policy; `etag` answers 304 to a matching `If-None-Match`.
fn json_answer(headers: &axum::http::HeaderMap, body: Vec<u8>, cache_control: &'static str, etag: Option<String>) -> Response {
    use axum::http::header;
    if let Some(e) = &etag
        && etag_matches(headers.get(header::IF_NONE_MATCH), e)
    {
        return (StatusCode::NOT_MODIFIED, [(header::ETAG, e.clone()), (header::CACHE_CONTROL, cache_control.to_string())]).into_response();
    }
    let mut r = (StatusCode::OK, [(header::CONTENT_TYPE, "application/json".to_string()), (header::CACHE_CONTROL, cache_control.to_string())], body).into_response();
    if let Some(e) = etag
        && let Ok(v) = axum::http::HeaderValue::from_str(&e)
    {
        r.headers_mut().insert(header::ETAG, v);
    }
    r
}

/// `GET timeline?space=&view=`: the months; revalidated each time, 304 while nothing changed.
async fn timeline(State(ctx): State<Ctx>, Query(q): Query<TimelineQuery>, headers: axum::http::HeaderMap) -> Result<Response, Fail> {
    let user = user_of(&headers)?;
    let t = with_db(&ctx, move |c| {
        Ok(match scope_of(c, &user, &q)? {
            Ok(scope) => Ok(crate::timeline::timeline(c, &user, q.space, scope)?),
            Err(f) => Err(f),
        })
    })
    .await??;
    let body = serde_json::to_vec(&t).map_err(|e| Fail(StatusCode::INTERNAL_SERVER_ERROR, error_codes::INTERNAL, e.to_string()))?;
    let etag = format!("\"{}\"", crate::thumb::hex(&blake3::hash(&body).as_bytes()[..12]));
    Ok(json_answer(&headers, body, "private, no-cache", Some(etag)))
}

/// `GET timeline/{YYYY-MM}?space=&view=&v=`: one month; with `v` (the month's version from
/// [`timeline`]) the URL changes with the contents, so the answer is immutable; not under the
/// version of a list read before a change: once the change is undone it is the month's again.
async fn timeline_month(State(ctx): State<Ctx>, Path(m): Path<String>, Query(q): Query<TimelineQuery>, headers: axum::http::HeaderMap) -> Result<Response, Fail> {
    let user = user_of(&headers)?;
    let asked = q.v.clone();
    let mo = with_db(&ctx, move |c| {
        Ok(match scope_of(c, &user, &q)? {
            Ok(scope) => Ok(crate::timeline::month(c, &user, q.space, scope, &m)?),
            Err(f) => Err(f),
        })
    })
    .await??;
    let Some((mo, now)) = mo else {
        return Err(Fail(StatusCode::BAD_REQUEST, error_codes::BAD_REQUEST, "the month is YYYY-MM".into()));
    };
    let body = serde_json::to_vec(&mo).map_err(|e| Fail(StatusCode::INTERNAL_SERVER_ERROR, error_codes::INTERNAL, e.to_string()))?;
    let cache = if asked.as_ref() == Some(&now) { "private, max-age=31536000, immutable" } else { "private, no-cache" };
    Ok(json_answer(&headers, body, cache, None))
}

/// `GET asset/{id}`: the info panel.
async fn asset_info(State(ctx): State<Ctx>, Path(id): Path<i64>, headers: axum::http::HeaderMap) -> Result<Response, Fail> {
    let user = user_of(&headers)?;
    let a = with_db(&ctx, move |c| {
        let Some(reader) = crate::albums::reader_for(c, &user, id)? else { return Ok(None) };
        let mut a = crate::timeline::asset(c, &reader, id)?;
        // seen through someone else's shared album: their marks and rights are not this user's
        if reader != user
            && let Some(a) = a.as_mut()
        {
            a.favorite = false;
            a.archived = false;
            a.editable = false;
        }
        Ok(a)
    })
    .await?;
    let Some(a) = a else {
        return Err(Fail(StatusCode::NOT_FOUND, error_codes::NOT_FOUND, "no such item".into()));
    };
    let body = serde_json::to_vec(&a).map_err(|e| Fail(StatusCode::INTERNAL_SERVER_ERROR, error_codes::INTERNAL, e.to_string()))?;
    Ok(json_answer(&headers, body, "private, no-cache", None))
}

/// `?download=1` of an original: as an attachment with its name.
#[derive(Debug, Default, serde::Deserialize)]
struct OriginalQuery {
    #[serde(default)]
    download: Option<String>,
}

/// `GET asset/{id}/original`: the file itself, read beneath its library's root (never through
/// a link), with single byte ranges for video players; sandboxed so that a file is never run
/// as a page of the NAS.
async fn original(State(ctx): State<Ctx>, Path(id): Path<i64>, Query(q): Query<OriginalQuery>, headers: axum::http::HeaderMap) -> Result<Response, Fail> {
    let user = user_of(&headers)?;
    let found = with_db(&ctx, move |c| {
        let reader = crate::albums::reader_for(c, &user, id)?.unwrap_or(user);
        crate::timeline::original(c, &reader, id)
    })
    .await?;
    let Some((root, rel, mime)) = found else { return Err(Fail(StatusCode::NOT_FOUND, error_codes::NOT_FOUND, "no such item".into())) };
    let name = rel.rsplit('/').next().unwrap_or("photo").to_string();
    send_file(&headers, root, rel, mime, None, name, q.download.is_some(), Vec::new()).await
}

/// `GET asset/{id}/motion`: the clip of a live or motion photo (a byte range of the picture
/// file, or the video of its stack), with byte ranges like an original.
async fn motion(State(ctx): State<Ctx>, Path(id): Path<i64>, headers: axum::http::HeaderMap) -> Result<Response, Fail> {
    let user = user_of(&headers)?;
    let found = with_db(&ctx, move |c| {
        let reader = crate::albums::reader_for(c, &user, id)?.unwrap_or(user);
        crate::timeline::motion(c, &reader, id)
    })
    .await?;
    let Some((root, rel, mime, window)) = found else { return Err(Fail(StatusCode::NOT_FOUND, error_codes::NOT_FOUND, "no clip".into())) };
    // a clip inside a picture is named as a video of its own (`IMG_1.mp4`)
    let file = rel.rsplit('/').next().unwrap_or("clip");
    let name = if window.is_some() { format!("{}.mp4", file.rsplit_once('.').map_or(file, |(s, _)| s)) } else { file.to_string() };
    send_file(&headers, root, rel, mime, window, name, false, Vec::new()).await
}

/// A file's chunks with some byte ranges (absolute offsets, end excluded) turned to zeros.
struct Masked<S> {
    inner: S,
    pos: u64,
    mask: Vec<(u64, u64)>,
}

impl<S: futures_core::Stream<Item = std::io::Result<axum::body::Bytes>> + Unpin> futures_core::Stream for Masked<S> {
    type Item = std::io::Result<axum::body::Bytes>;

    fn poll_next(mut self: std::pin::Pin<&mut Self>, cx: &mut std::task::Context<'_>) -> std::task::Poll<Option<Self::Item>> {
        use std::task::Poll;
        match std::pin::Pin::new(&mut self.inner).poll_next(cx) {
            Poll::Ready(Some(Ok(chunk))) => {
                let (from, to) = (self.pos, self.pos + chunk.len() as u64);
                self.pos = to;
                Poll::Ready(Some(Ok(mask_chunk(chunk, from, &self.mask))))
            }
            other => other,
        }
    }
}

/// `chunk` (at offset `from`) with the parts inside `mask` as zeros.
fn mask_chunk(chunk: axum::body::Bytes, from: u64, mask: &[(u64, u64)]) -> axum::body::Bytes {
    let to = from + chunk.len() as u64;
    if !mask.iter().any(|&(s, e)| s < to && e > from) {
        return chunk;
    }
    let mut v = chunk.to_vec();
    for &(s, e) in mask {
        let (a, b) = (s.max(from), e.min(to));
        if a < b {
            v[(a - from) as usize..(b - from) as usize].fill(0);
        }
    }
    axum::body::Bytes::from(v)
}

/// Sends `rel` beneath `root` (or the `window` (offset, length) of it) with single byte
/// ranges, sandboxed, under the file name `name`; `download` as an attachment.
#[allow(clippy::too_many_arguments, reason = "the parts of one answer, each from its caller")]
async fn send_file(
    headers: &axum::http::HeaderMap,
    root: String,
    rel: String,
    mime: Option<String>,
    window: Option<(u64, u64)>,
    name: String,
    download: bool,
    // byte ranges of the file sent as zeros (a public link's hidden location: crate::share)
    mask: Vec<(u64, u64)>,
) -> Result<Response, Fail> {
    use axum::http::header;
    use std::io::{Seek, SeekFrom};
    let gone = || Fail(StatusCode::NOT_FOUND, error_codes::NOT_FOUND, "no such item".into());
    let rel2 = rel.clone();
    let (mut file, len_on_disk) = tokio::task::spawn_blocking(move || -> std::io::Result<(std::fs::File, u64)> {
        use std::os::fd::AsFd;
        let r = crate::fsafe::open_root(std::path::Path::new(&root))?;
        let f = crate::fsafe::open_beneath(r.as_fd(), &rel2)?;
        let len = f.metadata()?.len();
        Ok((f, len))
    })
    .await
    .map_err(|_| gone())?
    .map_err(|_| gone())?;
    // the part sent: the whole file, or a window that must lie inside it
    let (base, size) = match window {
        None => (0, len_on_disk),
        Some((o, l)) if o.checked_add(l).is_some_and(|e| e <= len_on_disk) => (o, l),
        Some(_) => return Err(gone()),
    };
    let range = headers.get(header::RANGE).and_then(|v| v.to_str().ok()).map(|v| crate::timeline::parse_range(v, size));
    let (status, start, end) = match range {
        None => (StatusCode::OK, 0, size.saturating_sub(1)),
        Some(Some((s, e))) => (StatusCode::PARTIAL_CONTENT, s, e),
        Some(None) => {
            return Ok((StatusCode::RANGE_NOT_SATISFIABLE, [(header::CONTENT_RANGE, format!("bytes */{size}"))]).into_response());
        }
    };
    let len = if size == 0 { 0 } else { end - start + 1 };
    if base + start > 0 {
        file.seek(SeekFrom::Start(base + start)).map_err(|_| gone())?;
    }
    let reader = tokio::io::AsyncReadExt::take(tokio::fs::File::from_std(file), len);
    let stream = tokio_util::io::ReaderStream::new(reader);
    let body = if mask.is_empty() {
        axum::body::Body::from_stream(stream)
    } else {
        axum::body::Body::from_stream(Masked { inner: stream, pos: base + start, mask })
    };
    let disposition = if download { "attachment" } else { "inline" };
    let ascii: String = name.chars().map(|c| if c.is_ascii_graphic() && c != '"' && c != '\\' { c } else { '_' }).collect();
    let encoded: String = name.bytes().map(|b| if b.is_ascii_alphanumeric() || b"-._~".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") }).collect();
    let mut r = (
        status,
        [
            (header::CONTENT_TYPE, mime.unwrap_or_else(|| "application/octet-stream".into())),
            (header::CONTENT_LENGTH, len.to_string()),
            (header::ACCEPT_RANGES, "bytes".to_string()),
            (header::CACHE_CONTROL, "private, no-cache".to_string()),
            (header::CONTENT_SECURITY_POLICY, "sandbox".to_string()),
            (header::CONTENT_DISPOSITION, format!("{disposition}; filename=\"{ascii}\"; filename*=UTF-8''{encoded}")),
        ],
        body,
    )
        .into_response();
    if status == StatusCode::PARTIAL_CONTENT
        && let Ok(v) = axum::http::HeaderValue::from_str(&format!("bytes {start}-{end}/{size}"))
    {
        r.headers_mut().insert(header::CONTENT_RANGE, v);
    }
    Ok(r)
}

/// The `library` and `path` of `GET folders`.
#[derive(Debug, Default, serde::Deserialize)]
struct FolderQuery {
    #[serde(default)]
    library: Option<u64>,
    #[serde(default)]
    path: String,
}

/// `GET folders?library=&path=`: one folder of a library, or the libraries at the top;
/// revalidated each time, 304 while nothing changed.
async fn folders(State(ctx): State<Ctx>, Query(q): Query<FolderQuery>, headers: axum::http::HeaderMap) -> Result<Response, Fail> {
    let user = user_of(&headers)?;
    let found = with_db(&ctx, move |c| crate::folders::folder(c, &user, q.library, &q.path)).await?;
    let Some(list) = found else {
        return Err(Fail(StatusCode::NOT_FOUND, error_codes::NOT_FOUND, "no such folder".into()));
    };
    let body = serde_json::to_vec(&list).map_err(|e| Fail(StatusCode::INTERNAL_SERVER_ERROR, error_codes::INTERNAL, e.to_string()))?;
    let etag = format!("\"{}\"", crate::thumb::hex(&blake3::hash(&body).as_bytes()[..12]));
    Ok(json_answer(&headers, body, "private, no-cache", Some(etag)))
}

fn too_many(ids: &[i64]) -> Result<(), Fail> {
    use rynas_api_types::photos::MAX_IDS;
    if ids.is_empty() || ids.len() > MAX_IDS {
        return Err(Fail(StatusCode::BAD_REQUEST, error_codes::BAD_REQUEST, format!("from 1 to {MAX_IDS} items at once")));
    }
    Ok(())
}

/// `POST assets/mark`: the user's favorites and archive.
async fn mark(
    State(ctx): State<Ctx>,
    headers: axum::http::HeaderMap,
    Json(req): Json<rynas_api_types::photos::MarkRequest>,
) -> Result<Json<rynas_api_types::photos::MarkResult>, Fail> {
    let user = user_of(&headers)?;
    too_many(&req.ids)?;
    Ok(Json(with_db(&ctx, move |c| crate::marks::mark(c, &user, &req)).await?))
}

/// `POST assets/files`: the files of a selection as the file manager names them.
async fn asset_files(
    State(ctx): State<Ctx>,
    headers: axum::http::HeaderMap,
    Json(req): Json<rynas_api_types::photos::IdList>,
) -> Result<Json<rynas_api_types::photos::AssetFiles>, Fail> {
    let user = user_of(&headers)?;
    too_many(&req.ids)?;
    Ok(Json(with_db(&ctx, move |c| crate::marks::files(c, &user, &req.ids)).await?))
}

/// The ids of `GET assets/download?ids=1,2,3`.
#[derive(Debug, Default, serde::Deserialize)]
struct DownloadQuery {
    #[serde(default)]
    ids: String,
}

/// An archive's stream: when its writer failed, it ends with an error instead of a clean
/// end, so the connection is cut and the browser shows a failed download.
struct Checked {
    inner: tokio_util::io::ReaderStream<tokio::io::DuplexStream>,
    failed: Arc<std::sync::atomic::AtomicBool>,
    done: bool,
}

impl futures_core::Stream for Checked {
    type Item = std::io::Result<axum::body::Bytes>;

    fn poll_next(mut self: std::pin::Pin<&mut Self>, cx: &mut std::task::Context<'_>) -> std::task::Poll<Option<Self::Item>> {
        use std::task::Poll;
        if self.done {
            return Poll::Ready(None);
        }
        match std::pin::Pin::new(&mut self.inner).poll_next(cx) {
            Poll::Ready(None) => {
                self.done = true;
                if self.failed.load(Ordering::SeqCst) {
                    Poll::Ready(Some(Err(std::io::Error::other("the archive could not be finished"))))
                } else {
                    Poll::Ready(None)
                }
            }
            other => other,
        }
    }
}

/// `GET assets/download?ids=`: the originals of a selection (stacks whole) as one zip,
/// streamed as it is written (stored, not compressed: photos and videos are compressed
/// already), each file read beneath its library's root; files that vanished are left out.
async fn download(State(ctx): State<Ctx>, Query(q): Query<DownloadQuery>, headers: axum::http::HeaderMap) -> Result<Response, Fail> {
    use axum::http::header;
    let user = user_of(&headers)?;
    let ids: Vec<i64> = q.ids.split(',').filter(|s| !s.is_empty()).map(str::parse).collect::<Result<_, _>>().map_err(|_| {
        Fail(StatusCode::BAD_REQUEST, error_codes::BAD_REQUEST, "ids are numbers separated by commas".into())
    })?;
    too_many(&ids)?;
    let files = with_db(&ctx, move |c| crate::marks::originals(c, &user, &ids)).await?;
    if files.is_empty() {
        return Err(Fail(StatusCode::NOT_FOUND, error_codes::NOT_FOUND, "no such item".into()));
    }
    let (rd, wr) = tokio::io::duplex(256 * 1024);
    let rt = tokio::runtime::Handle::current();
    // the idle exit waits for the whole archive, not only its head
    let busy = Busy::new(&ctx.activity);
    let failed = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let failed2 = failed.clone();
    let spawned = std::thread::Builder::new()
        .name("photos-zip".into())
        .spawn(move || {
            let _busy = busy;
            use std::os::fd::AsFd;
            use std::os::unix::fs::MetadataExt;
            let out = tokio_util::io::SyncIoBridge::new_with_handle(wr, rt);
            let mut zip = rynas_zip::ZipWriter::new(std::io::BufWriter::with_capacity(256 * 1024, out));
            let mut none = |_n: u64| Ok(());
            for f in files {
                let opened = crate::fsafe::open_root(std::path::Path::new(&f.root)).and_then(|r| crate::fsafe::open_beneath(r.as_fd(), &f.rel));
                let Ok(mut file) = opened else { continue };
                let mtime = file.metadata().map(|m| m.mtime()).unwrap_or(0);
                if zip.add_file(&f.name, mtime, 0o644, &mut file, rynas_zip::Level::Store, &mut none).is_err() {
                    // the client went away, or a disk error mid-file: the archive ends here,
                    // as a failed download (never one that looks complete)
                    failed2.store(true, Ordering::SeqCst);
                    return;
                }
            }
            let finished = zip.finish().and_then(|mut w| std::io::Write::flush(&mut w));
            if finished.is_err() {
                failed2.store(true, Ordering::SeqCst);
            }
        });
    if let Err(e) = spawned {
        return Err(Fail(StatusCode::INTERNAL_SERVER_ERROR, error_codes::INTERNAL, e.to_string()));
    }
    let body = axum::body::Body::from_stream(Checked { inner: tokio_util::io::ReaderStream::with_capacity(rd, 256 * 1024), failed, done: false });
    Ok((
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "application/zip"),
            (header::CACHE_CONTROL, "private, no-store"),
            (header::CONTENT_DISPOSITION, "attachment; filename=\"photos.zip\""),
        ],
        body,
    )
        .into_response())
}

async fn not_found() -> Response {
    error(StatusCode::NOT_FOUND, error_codes::NOT_FOUND, "no such route")
}

/// `POST internal/sync` (rynasd, root): read the libraries file again. The work goes on in
/// the background.
async fn sync(State(ctx): State<Ctx>) -> StatusCode {
    ctx.work.sync();
    StatusCode::ACCEPTED
}

/// `POST internal/changed` (rynasd, root): folders of libraries changed. They are recorded
/// and walked in the background.
async fn changed(State(ctx): State<Ctx>, Json(body): Json<Changed>) -> StatusCode {
    ctx.work.changed(body);
    StatusCode::ACCEPTED
}

/// Whether the connection's peer may use the internal routes: root only.
fn root_peer(peer: Option<&ConnectInfo<Peer>>) -> bool {
    peer.is_some_and(|p| p.0.uid == 0)
}

/// Refuses the internal routes to anyone but root (rynas-web forwards users' requests with
/// its own uid, so a user can never reach them through it).
async fn root_only(req: Request, next: Next) -> Response {
    if root_peer(req.extensions().get::<ConnectInfo<Peer>>()) {
        next.run(req).await
    } else {
        error(StatusCode::FORBIDDEN, error_codes::FORBIDDEN, "internal route")
    }
}

/// The token of an unlocked link (rynas-web puts the link's cookie in this header).
fn share_token(headers: &axum::http::HeaderMap) -> Option<String> {
    headers.get(rynas_api_types::photos::SHARE_TOKEN_HEADER).and_then(|v| v.to_str().ok()).map(str::to_string)
}

fn closed(c: crate::share::Closed) -> Fail {
    use crate::share::Closed;
    match c {
        Closed::Gone => Fail(StatusCode::NOT_FOUND, error_codes::NOT_FOUND, "this link does not work any more".into()),
        Closed::Locked => Fail(StatusCode::UNAUTHORIZED, error_codes::UNAUTHENTICATED, "this link needs its password".into()),
        Closed::Wait => Fail(StatusCode::TOO_MANY_REQUESTS, error_codes::RATE_LIMITED, "too many wrong passwords: try again in a minute".into()),
    }
}

/// The link of a public request, open.
async fn link_of(ctx: &Ctx, key: String, headers: &axum::http::HeaderMap) -> Result<crate::share::Link, Fail> {
    let token = share_token(headers);
    with_db(ctx, move |c| crate::share::open(c, &key, token.as_deref())).await?.map_err(closed)
}

/// A public request for one asset: its link, open and holding it, and the user whose rights
/// read it: the album's owner, or who added it from a library the owner does not read.
async fn link_asset(ctx: &Ctx, key: String, id: i64, headers: &axum::http::HeaderMap) -> Result<(crate::share::Link, String), Fail> {
    let l = link_of(ctx, key, headers).await?;
    let l2 = l.clone();
    let reader = with_db(ctx, move |c| {
        if !crate::share::holds(c, &l2, id)? {
            return Ok(None);
        }
        Ok(Some(crate::albums::reader_for(c, &l2.owner, id)?.unwrap_or(l2.owner)))
    })
    .await?;
    let reader = reader.ok_or_else(|| Fail(StatusCode::NOT_FOUND, error_codes::NOT_FOUND, "no such item".into()))?;
    Ok((l, reader))
}

/// `GET public/{key}/info`: also for a locked link (the page then asks the password).
async fn public_info(State(ctx): State<Ctx>, Path(key): Path<String>, headers: axum::http::HeaderMap) -> Result<Json<rynas_api_types::photos::PublicInfo>, Fail> {
    let token = share_token(&headers);
    let r = with_db(&ctx, move |c| {
        Ok(match crate::share::open(c, &key, token.as_deref())? {
            Ok(l) => Ok(crate::share::info(c, &l, false)?),
            Err(crate::share::Closed::Locked) => {
                // the name only: nothing of the photos
                let l = crate::share::open(c, &key, None)?;
                match l {
                    Err(crate::share::Closed::Locked) => {
                        let name: String = c.query_row("SELECT b.name FROM share_link s JOIN album b ON b.id = s.album_id WHERE s.key = ?1", [&key], |r| r.get(0)).map_err(|e| e.to_string())?;
                        Ok(rynas_api_types::photos::PublicInfo { name, locked: true, ..Default::default() })
                    }
                    _ => Err(crate::share::Closed::Gone),
                }
            }
            Err(e) => Err(e),
        })
    })
    .await?;
    r.map(Json).map_err(closed)
}

/// `POST public/{key}/unlock`: the cookie that opens the link for a week.
async fn public_unlock(State(ctx): State<Ctx>, Path(key): Path<String>, Json(req): Json<rynas_api_types::photos::Unlock>) -> Result<Response, Fail> {
    let k = key.clone();
    let (token, age) = with_db(&ctx, move |c| crate::share::unlock(c, &k, &req.password)).await?.map_err(closed)?;
    let cookie = format!(
        "{}={token}; Path=/api/v1/public/photos/{key}; Max-Age={age}; HttpOnly; SameSite=Lax",
        rynas_api_types::photos::SHARE_COOKIE
    );
    let mut r = StatusCode::NO_CONTENT.into_response();
    if let Ok(v) = axum::http::HeaderValue::from_str(&cookie) {
        r.headers_mut().insert(axum::http::header::SET_COOKIE, v);
    }
    Ok(r)
}

/// The timeline query of a public request (the space and the view do not apply).
#[derive(Debug, Default, serde::Deserialize)]
struct PublicQuery {
    #[serde(default)]
    v: Option<String>,
}

/// `GET public/{key}/timeline`
async fn public_timeline(State(ctx): State<Ctx>, Path(key): Path<String>, headers: axum::http::HeaderMap) -> Result<Response, Fail> {
    let l = link_of(&ctx, key, &headers).await?;
    let t = with_db(&ctx, move |c| match crate::share::scope(c, &l)? {
        Some(s) => crate::timeline::timeline(c, &l.owner, rynas_api_types::photos::Space::All, s),
        None => Ok(rynas_api_types::photos::Timeline::default()),
    })
    .await?;
    let body = serde_json::to_vec(&t).map_err(|e| Fail(StatusCode::INTERNAL_SERVER_ERROR, error_codes::INTERNAL, e.to_string()))?;
    let etag = format!("\"{}\"", crate::thumb::hex(&blake3::hash(&body).as_bytes()[..12]));
    Ok(json_answer(&headers, body, "private, no-cache", Some(etag)))
}

/// `GET public/{key}/timeline/{m}`: without the owner's favorites.
async fn public_month(State(ctx): State<Ctx>, Path((key, m)): Path<(String, String)>, Query(q): Query<PublicQuery>, headers: axum::http::HeaderMap) -> Result<Response, Fail> {
    let l = link_of(&ctx, key, &headers).await?;
    let mo = with_db(&ctx, move |c| match crate::share::scope(c, &l)? {
        Some(s) => crate::timeline::month(c, &l.owner, rynas_api_types::photos::Space::All, s, &m),
        None => Ok(None),
    })
    .await?;
    let Some((mut mo, now)) = mo else { return Err(Fail(StatusCode::BAD_REQUEST, error_codes::BAD_REQUEST, "the month is YYYY-MM".into())) };
    for f in &mut mo.f {
        *f &= !rynas_api_types::photos::flag::FAVORITE;
    }
    let body = serde_json::to_vec(&mo).map_err(|e| Fail(StatusCode::INTERNAL_SERVER_ERROR, error_codes::INTERNAL, e.to_string()))?;
    let cache = if q.v.as_ref() == Some(&now) { "private, max-age=86400" } else { "private, no-cache" };
    Ok(json_answer(&headers, body, cache, None))
}

/// `GET public/{key}/asset/{id}`
async fn public_asset(State(ctx): State<Ctx>, Path((key, id)): Path<(String, i64)>, headers: axum::http::HeaderMap) -> Result<Response, Fail> {
    let (l, reader) = link_asset(&ctx, key, id, &headers).await?;
    let a = with_db(&ctx, move |c| Ok(crate::timeline::asset(c, &reader, id)?.map(|a| crate::share::public_asset(a, &l)))).await?;
    let a = a.ok_or_else(|| Fail(StatusCode::NOT_FOUND, error_codes::NOT_FOUND, "no such item".into()))?;
    let body = serde_json::to_vec(&a).map_err(|e| Fail(StatusCode::INTERNAL_SERVER_ERROR, error_codes::INTERNAL, e.to_string()))?;
    Ok(json_answer(&headers, body, "private, no-cache", None))
}

/// `GET public/{key}/asset/{id}/thumb`
async fn public_thumb(State(ctx): State<Ctx>, Path((key, id)): Path<(String, i64)>, headers: axum::http::HeaderMap) -> Result<Response, Fail> {
    let (_, reader) = link_asset(&ctx, key, id, &headers).await?;
    rendition_as(ctx, headers, id, crate::thumb::Which::Thumb, reader).await
}

/// `GET public/{key}/asset/{id}/preview`
async fn public_preview(State(ctx): State<Ctx>, Path((key, id)): Path<(String, i64)>, headers: axum::http::HeaderMap) -> Result<Response, Fail> {
    let (_, reader) = link_asset(&ctx, key, id, &headers).await?;
    rendition_as(ctx, headers, id, crate::thumb::Which::Preview, reader).await
}

/// `GET public/{key}/asset/{id}/original`: shown inline; downloaded only when the link allows
/// it. With the location hidden, what says where a JPEG (its clip too) or a video was taken goes
/// as zeros; a picture where it cannot be blanked (HEIC, RAW…) is its preview, a video its
/// converted copy ([`public_copy`]).
async fn public_original(
    State(ctx): State<Ctx>,
    Path((key, id)): Path<(String, i64)>,
    Query(q): Query<OriginalQuery>,
    headers: axum::http::HeaderMap,
) -> Result<Response, Fail> {
    let (l, reader) = link_asset(&ctx, key, id, &headers).await?;
    let download = q.download.is_some();
    if download && !l.allow_download {
        return Err(Fail(StatusCode::FORBIDDEN, error_codes::FORBIDDEN, "this link does not allow downloads".into()));
    }
    let user = reader.clone();
    let found = with_db(&ctx, move |c| {
        let clip = crate::timeline::motion(c, &user, id)?.and_then(|(_, _, _, window)| window);
        Ok(crate::timeline::original(c, &user, id)?.map(|o| (o, clip)))
    })
    .await?;
    let Some(((root, rel, mime), clip)) = found else { return Err(Fail(StatusCode::NOT_FOUND, error_codes::NOT_FOUND, "no such item".into())) };
    let name = rel.rsplit('/').next().unwrap_or("photo").to_string();
    if l.show_location {
        return send_file(&headers, root, rel, mime, None, name, download, Vec::new()).await;
    }
    let m = mime.clone().unwrap_or_default();
    let video = m.starts_with("video/");
    let (root2, rel2) = (root.clone(), rel.clone());
    let looked = tokio::task::spawn_blocking(move || -> std::io::Result<Option<Vec<(u64, u64)>>> {
        use std::os::fd::AsFd;
        let r = crate::fsafe::open_root(std::path::Path::new(&root2))?;
        let f = crate::fsafe::open_beneath(r.as_fd(), &rel2)?;
        let len = f.metadata()?.len();
        if video {
            return Ok(crate::share::video_location(&f, 0, len));
        }
        if m != "image/jpeg" {
            return Ok(None);
        }
        Ok(crate::share::picture_location(&f, len).map(|mut mask| {
            if let Some((o, l)) = clip {
                let end = o.saturating_add(l).min(len);
                // a clip that may say it elsewhere goes as zeros whole: the picture stays
                mask.extend(crate::share::video_location(&f, o, end).unwrap_or_else(|| vec![(o, end)]));
            }
            mask
        }))
    })
    .await;
    let mask = match looked {
        Ok(Ok(m)) => m,
        // the file is not there now: a picture still has its preview
        _ if video => return Err(Fail(StatusCode::NOT_FOUND, error_codes::NOT_FOUND, "no such item".into())),
        _ => None,
    };
    match mask {
        Some(mask) => send_file(&headers, root, rel, mime, None, name, download, mask).await,
        None if video => public_copy(&ctx, &headers, id, reader, download).await,
        // its preview instead, named as a JPEG
        None => {
            let mut r = rendition_as(ctx, headers, id, crate::thumb::Which::Preview, reader).await?;
            if download {
                let stem = name.rsplit_once('.').map_or(name.as_str(), |(s, _)| s);
                let ascii: String = stem.chars().map(|c| if c.is_ascii_alphanumeric() || "-_ ".contains(c) { c } else { '_' }).collect();
                if let Ok(v) = axum::http::HeaderValue::from_str(&format!("attachment; filename=\"{ascii}.jpg\"")) {
                    r.headers_mut().insert(axum::http::header::CONTENT_DISPOSITION, v);
                }
            }
            Ok(r)
        }
    }
}

/// A video of a link that hides the location, when its own data may say it where it cannot be
/// blanked ([`crate::share::video_location`]): the copy made for browsers, which has no metadata
/// ([`crate::video`]). Never the original: refused while the copy is being made (asked for here;
/// the page plays it once ready) and when it cannot be made.
async fn public_copy(ctx: &Ctx, headers: &axum::http::HeaderMap, id: i64, reader: String, download: bool) -> Result<Response, Fail> {
    use rynas_api_types::photos::PlayState;
    let user = reader.clone();
    // (no job while the video is still being indexed)
    let state = with_db(ctx, move |c| crate::video::job_of(c, &user, id))
        .await?
        .map_or(PlayState::Waiting, |job| crate::video::ask(ctx.cache.clone(), ctx.activity.clone(), job).state);
    match state {
        PlayState::Ready => play_as(ctx, headers, id, reader, download).await,
        PlayState::Waiting | PlayState::Working => Err(Fail(
            StatusCode::SERVICE_UNAVAILABLE,
            error_codes::BUSY,
            "this video may say where it was taken: a copy without the place is being made, try again in a few minutes".into(),
        )),
        PlayState::Failed => Err(Fail(
            StatusCode::FORBIDDEN,
            error_codes::FORBIDDEN,
            "this video may say where it was taken, and a copy without the place could not be made".into(),
        )),
    }
}

/// `GET public/{key}/asset/{id}/motion`: a live photo's clip, its location blanked unless shown.
async fn public_motion(State(ctx): State<Ctx>, Path((key, id)): Path<(String, i64)>, headers: axum::http::HeaderMap) -> Result<Response, Fail> {
    let (l, reader) = link_asset(&ctx, key, id, &headers).await?;
    let found = with_db(&ctx, move |c| crate::timeline::motion(c, &reader, id)).await?;
    let Some((root, rel, mime, window)) = found else { return Err(Fail(StatusCode::NOT_FOUND, error_codes::NOT_FOUND, "no clip".into())) };
    let file = rel.rsplit('/').next().unwrap_or("clip");
    let name = if window.is_some() { format!("{}.mp4", file.rsplit_once('.').map_or(file, |(s, _)| s)) } else { file.to_string() };
    let mask = if l.show_location {
        Vec::new()
    } else {
        let (root2, rel2) = (root.clone(), rel.clone());
        tokio::task::spawn_blocking(move || -> std::io::Result<Option<Vec<(u64, u64)>>> {
            use std::os::fd::AsFd;
            let r = crate::fsafe::open_root(std::path::Path::new(&root2))?;
            let f = crate::fsafe::open_beneath(r.as_fd(), &rel2)?;
            let (from, to) = match window {
                Some((o, len)) => (o, o.saturating_add(len)),
                None => (0, f.metadata()?.len()),
            };
            Ok(crate::share::video_location(&f, from, to))
        })
        .await
        .ok()
        .and_then(Result::ok)
        .flatten()
        // never sent without knowing what to hide
        .ok_or_else(|| Fail(StatusCode::NOT_FOUND, error_codes::NOT_FOUND, "this clip may say where it was taken: not shown".into()))?
    };
    send_file(&headers, root, rel, mime, window, name, false, mask).await
}

/// `POST import/synology-photos`: the export of tools/import/synology-photos-export.sh.
async fn import_synology(
    State(ctx): State<Ctx>,
    headers: axum::http::HeaderMap,
    body: axum::body::Bytes,
) -> Result<Json<rynas_api_types::photos::ImportResult>, Fail> {
    let user = user_of(&headers)?;
    let x: crate::import::Export =
        serde_json::from_slice(&body).map_err(|e| Fail(StatusCode::BAD_REQUEST, error_codes::INVALID_VALUE, format!("not an export of Synology Photos: {e}")))?;
    with_db(&ctx, move |c| crate::import::import(c, &user, &x))
        .await?
        .map(Json)
        .map_err(|e| Fail(StatusCode::BAD_REQUEST, error_codes::INVALID_VALUE, e))
}

/// The video copy's state for `reader`, asked for when needed.
async fn play_status_as(ctx: &Ctx, id: i64, reader: String) -> Result<Json<rynas_api_types::photos::PlayStatus>, Fail> {
    let job = with_db(ctx, move |c| crate::video::job_of(c, &reader, id)).await?;
    let Some(job) = job else { return Err(Fail(StatusCode::NOT_FOUND, error_codes::NOT_FOUND, "no such video".into())) };
    Ok(Json(crate::video::ask(ctx.cache.clone(), ctx.activity.clone(), job)))
}

/// The video copy for `reader`, once made (`download`: as an attachment).
async fn play_as(ctx: &Ctx, headers: &axum::http::HeaderMap, id: i64, reader: String, download: bool) -> Result<Response, Fail> {
    let job = with_db(ctx, move |c| crate::video::job_of(c, &reader, id)).await?;
    let Some(job) = job else { return Err(Fail(StatusCode::NOT_FOUND, error_codes::NOT_FOUND, "no such video".into())) };
    let p = crate::video::path(&ctx.cache, &job.hash);
    let Ok(rel) = p.strip_prefix(ctx.cache.as_path()).map(|r| r.to_string_lossy().into_owned()) else {
        return Err(Fail(StatusCode::NOT_FOUND, error_codes::NOT_FOUND, "not made yet".into()));
    };
    if !p.is_file() {
        return Err(Fail(StatusCode::NOT_FOUND, error_codes::NOT_FOUND, "not made yet".into()));
    }
    let name = format!("{}.mp4", job.rel.rsplit('/').next().unwrap_or("video").rsplit_once('.').map_or("video", |(s, _)| s));
    send_file(headers, ctx.cache.to_string_lossy().into_owned(), rel, Some("video/mp4".into()), None, name, download, Vec::new()).await
}

/// `GET asset/{id}/play/status`
async fn play_status(State(ctx): State<Ctx>, Path(id): Path<i64>, headers: axum::http::HeaderMap) -> Result<Json<rynas_api_types::photos::PlayStatus>, Fail> {
    let user = user_of(&headers)?;
    let reader = with_db(&ctx, move |c| Ok(crate::albums::reader_for(c, &user, id)?.unwrap_or(user))).await?;
    play_status_as(&ctx, id, reader).await
}

/// `GET asset/{id}/play`
async fn play(State(ctx): State<Ctx>, Path(id): Path<i64>, headers: axum::http::HeaderMap) -> Result<Response, Fail> {
    let user = user_of(&headers)?;
    let reader = with_db(&ctx, move |c| Ok(crate::albums::reader_for(c, &user, id)?.unwrap_or(user))).await?;
    play_as(&ctx, &headers, id, reader, false).await
}

/// `GET asset/{id}/hover`: the video's hover preview, made on the first request (a few
/// seconds; the grid asks only while the pointer stays on the tile).
async fn hover(State(ctx): State<Ctx>, Path(id): Path<i64>, headers: axum::http::HeaderMap) -> Result<Response, Fail> {
    let user = user_of(&headers)?;
    let reader = with_db(&ctx, move |c| Ok(crate::albums::reader_for(c, &user, id)?.unwrap_or(user))).await?;
    let job = with_db(&ctx, move |c| crate::video::job_of(c, &reader, id)).await?;
    let none = || Fail(StatusCode::NOT_FOUND, error_codes::NOT_FOUND, "no preview".into());
    let job = job.ok_or_else(none)?;
    let cache = ctx.cache.clone();
    // the work counts as activity: the daemon does not leave meanwhile
    let busy = Busy::new(&ctx.activity);
    let made = tokio::task::spawn_blocking(move || {
        let _busy = busy;
        crate::video::preview(&cache, &job)
    })
    .await;
    let p = match made {
        Ok(crate::video::Preview::Ready(p)) => p,
        // the grid asks again while the pointer stays
        Ok(crate::video::Preview::Busy) => return Err(Fail(StatusCode::SERVICE_UNAVAILABLE, error_codes::BUSY, "another preview is being made".into())),
        _ => return Err(none()),
    };
    let rel = p.strip_prefix(ctx.cache.as_path()).map(|r| r.to_string_lossy().into_owned()).map_err(|_| none())?;
    send_file(&headers, ctx.cache.to_string_lossy().into_owned(), rel, Some("video/mp4".into()), None, "preview.mp4".into(), false, Vec::new()).await
}

/// `GET asset/{id}/xmp`: the sidecar the page writes after an edit.
async fn asset_xmp(State(ctx): State<Ctx>, Path(id): Path<i64>, headers: axum::http::HeaderMap) -> Result<Json<rynas_api_types::photos::XmpSidecar>, Fail> {
    let user = user_of(&headers)?;
    with_db(&ctx, move |c| crate::edits::sidecar(c, &user, id))
        .await?
        .map(Json)
        .ok_or_else(|| Fail(StatusCode::NOT_FOUND, error_codes::NOT_FOUND, "no sidecar to write".into()))
}

/// `GET public/{key}/asset/{id}/play/status`
async fn public_play_status(State(ctx): State<Ctx>, Path((key, id)): Path<(String, i64)>, headers: axum::http::HeaderMap) -> Result<Json<rynas_api_types::photos::PlayStatus>, Fail> {
    let (_, reader) = link_asset(&ctx, key, id, &headers).await?;
    play_status_as(&ctx, id, reader).await
}

/// `GET public/{key}/asset/{id}/play`: the copy has no metadata, so no location either.
async fn public_play(State(ctx): State<Ctx>, Path((key, id)): Path<(String, i64)>, headers: axum::http::HeaderMap) -> Result<Response, Fail> {
    let (_, reader) = link_asset(&ctx, key, id, &headers).await?;
    play_as(&ctx, &headers, id, reader, false).await
}

/// `GET albums/{id}/links`
async fn album_links(State(ctx): State<Ctx>, Path(id): Path<i64>, headers: axum::http::HeaderMap) -> Result<Json<rynas_api_types::photos::ShareLinks>, Fail> {
    let user = user_of(&headers)?;
    Ok(Json(album_op(&ctx, move |c| crate::share::list(c, &user, id)).await?))
}

/// `POST albums/{id}/links`
async fn album_link_create(
    State(ctx): State<Ctx>,
    Path(id): Path<i64>,
    headers: axum::http::HeaderMap,
    Json(req): Json<rynas_api_types::photos::ShareLinkCreate>,
) -> Result<Json<rynas_api_types::photos::ShareLink>, Fail> {
    let user = user_of(&headers)?;
    Ok(Json(album_op(&ctx, move |c| crate::share::create(c, &user, id, &req)).await?))
}

/// `DELETE links/{key}`
async fn link_delete(State(ctx): State<Ctx>, Path(key): Path<String>, headers: axum::http::HeaderMap) -> Result<StatusCode, Fail> {
    let user = user_of(&headers)?;
    album_op(&ctx, move |c| crate::share::delete(c, &user, &key)).await?;
    Ok(StatusCode::NO_CONTENT)
}

pub fn router(ctx: Ctx) -> Router {
    let base = format!("/v1/plugins/{PLUGIN_ID}");
    let internal = Router::new()
        .route(INTERNAL_SYNC, post(sync))
        .route(INTERNAL_CHANGED, post(changed))
        .route_layer(middleware::from_fn(root_only));
    Router::new()
        .route(&format!("{base}/status"), get(status))
        .route(&format!("{base}/libraries"), get(libraries))
        .route(&format!("{base}/timeline"), get(timeline))
        .route(&format!("{base}/timeline/{{month}}"), get(timeline_month))
        .route(&format!("{base}/asset/{{id}}"), get(asset_info))
        .route(&format!("{base}/asset/{{id}}/original"), get(original))
        .route(&format!("{base}/asset/{{id}}/motion"), get(motion))
        .route(&format!("{base}/asset/{{id}}/thumb"), get(thumb))
        .route(&format!("{base}/asset/{{id}}/preview"), get(preview))
        .route(&format!("{base}/folders"), get(folders))
        .route(&format!("{base}/places"), get(places))
        .route(&format!("{base}/map/points"), get(map_points))
        .route(&format!("{base}/map/world.pmtiles"), get(map_file))
        .route(&format!("{base}/people"), get(people))
        .route(&format!("{base}/people/merge"), post(people_merge))
        .route(&format!("{base}/person/{{id}}"), axum::routing::patch(person_patch))
        .route(&format!("{base}/face/{{id}}/thumb"), get(face_thumb))
        .route(&format!("{base}/face/{{id}}"), axum::routing::patch(face_move))
        .route(&format!("{base}/asset/{{id}}/faces"), get(asset_faces))
        .route(&format!("{base}/trash"), get(trash_list).post(trash_put))
        .route(&format!("{base}/trash/restore"), post(trash_restore))
        .route(&format!("{base}/trash/forget"), post(trash_forget))
        .route(&format!("{base}/trash/{{id}}/thumb"), get(trash_thumb))
        .route(&format!("{base}/upload/check"), post(upload_check))
        .route(&format!("{base}/memories"), get(memories))
        .route(&format!("{base}/albums"), get(albums).post(album_create))
        .route(&format!("{base}/albums/{{id}}"), get(album_get).patch(album_update).delete(album_delete))
        .route(&format!("{base}/albums/{{id}}/add"), post(album_add))
        .route(&format!("{base}/albums/{{id}}/remove"), post(album_remove))
        .route(&format!("{base}/albums/{{id}}/members"), axum::routing::put(album_members))
        .route(&format!("{base}/users"), get(users))
        .route(&format!("{base}/albums/{{id}}/links"), get(album_links).post(album_link_create))
        .route(&format!("{base}/links/{{key}}"), axum::routing::delete(link_delete))
        .route(
            &format!("{base}/import/synology-photos"),
            post(import_synology).layer(axum::extract::DefaultBodyLimit::max(rynas_api_types::photos::IMPORT_MAX_BYTES)),
        )
        // public links: no user (rynas-web forwards them without one)
        .route(&format!("{base}/public/{{key}}/info"), get(public_info))
        .route(&format!("{base}/public/{{key}}/unlock"), post(public_unlock))
        .route(&format!("{base}/public/{{key}}/timeline"), get(public_timeline))
        .route(&format!("{base}/public/{{key}}/timeline/{{m}}"), get(public_month))
        .route(&format!("{base}/public/{{key}}/asset/{{id}}"), get(public_asset))
        .route(&format!("{base}/public/{{key}}/asset/{{id}}/thumb"), get(public_thumb))
        .route(&format!("{base}/public/{{key}}/asset/{{id}}/preview"), get(public_preview))
        .route(&format!("{base}/public/{{key}}/asset/{{id}}/original"), get(public_original))
        .route(&format!("{base}/public/{{key}}/asset/{{id}}/motion"), get(public_motion))
        .route(&format!("{base}/public/{{key}}/asset/{{id}}/play"), get(public_play))
        .route(&format!("{base}/public/{{key}}/asset/{{id}}/play/status"), get(public_play_status))
        .route(&format!("{base}/asset/{{id}}/play"), get(play))
        .route(&format!("{base}/asset/{{id}}/play/status"), get(play_status))
        .route(&format!("{base}/asset/{{id}}/hover"), get(hover))
        .route(&format!("{base}/asset/{{id}}/xmp"), get(asset_xmp))
        .route(&format!("{base}/assets/mark"), post(mark))
        .route(&format!("{base}/assets/edit"), post(asset_edit))
        .route(&format!("{base}/assets/files"), post(asset_files))
        .route(&format!("{base}/assets/download"), get(download))
        .merge(internal)
        .fallback(not_found)
        .layer(middleware::from_fn_with_state(ctx.clone(), track))
        .with_state(ctx)
}

/// The uids allowed to connect: root, this process (tests, a manual run) and the user rynas-web
/// runs as (`rynas`, when it exists).
pub fn allowed_uids() -> HashSet<u32> {
    let mut s = HashSet::from([0, nix::unistd::getuid().as_raw()]);
    if let Ok(Some(u)) = nix::unistd::User::from_name("rynas") {
        s.insert(u.uid.as_raw());
    }
    s
}

/// The plugin socket, accepting only peers in `allowed`.
pub struct PeerChecked {
    pub listener: UnixListener,
    pub allowed: HashSet<u32>,
}

/// Who is at the other end of a connection (`SO_PEERCRED`), for the handlers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Peer {
    pub uid: u32,
}

impl Connected<IncomingStream<'_, PeerChecked>> for Peer {
    fn connect_info(stream: IncomingStream<'_, PeerChecked>) -> Self {
        *stream.remote_addr()
    }
}

impl axum::serve::Listener for PeerChecked {
    type Io = UnixStream;
    type Addr = Peer;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        loop {
            match self.listener.accept().await {
                Ok((s, _)) => match s.peer_cred() {
                    Ok(p) if self.allowed.contains(&p.uid()) => return (s, Peer { uid: p.uid() }),
                    Ok(p) => tracing::warn!("refused a connection from uid {}", p.uid()),
                    Err(e) => tracing::warn!("refused a connection: {e}"),
                },
                // out of descriptors and the like: wait a little rather than spin
                Err(e) => {
                    tracing::warn!("accept: {e}");
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            }
        }
    }

    /// This process, as the listening end.
    fn local_addr(&self) -> std::io::Result<Self::Addr> {
        self.listener.local_addr().map(|_| Peer { uid: nix::unistd::getuid().as_raw() })
    }
}

/// Serves until `idle` passes without requests, or SIGTERM/SIGINT; running requests end first.
pub async fn serve(listener: PeerChecked, ctx: Ctx, idle: Duration) -> std::io::Result<()> {
    let activity = ctx.activity.clone();
    let stop = async move {
        let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).ok();
        tokio::select! {
            _ = activity.idle(idle) => tracing::info!("idle for {} s: leaving", idle.as_secs()),
            _ = async { match term.as_mut() { Some(t) => { t.recv().await; } None => std::future::pending().await } } => tracing::info!("stopping"),
            _ = tokio::signal::ctrl_c() => tracing::info!("stopping"),
        }
    };
    axum::serve(listener, router(ctx).into_make_service_with_connect_info::<Peer>()).with_graceful_shutdown(stop).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use http_body_util::BodyExt;

    async fn get(sock: &std::path::Path, path: &str, user: Option<&str>) -> (StatusCode, serde_json::Value) {
        call(sock, "GET", path, user).await
    }

    async fn call(sock: &std::path::Path, method: &str, path: &str, user: Option<&str>) -> (StatusCode, serde_json::Value) {
        let s = UnixStream::connect(sock).await.unwrap();
        let (mut tx, conn) = hyper::client::conn::http1::handshake(hyper_util::rt::TokioIo::new(s)).await.unwrap();
        tokio::spawn(conn);
        let mut req = axum::http::Request::builder().method(method).uri(path).header("host", "photos");
        if let Some(u) = user {
            req = req.header(USER_HEADER, u);
        }
        let r = tx.send_request(req.body(http_body_util::Empty::<axum::body::Bytes>::new()).unwrap()).await.unwrap();
        let status = r.status();
        let body = r.into_body().collect().await.unwrap().to_bytes();
        (status, serde_json::from_slice(&body).unwrap_or(serde_json::Value::Null))
    }

    #[tokio::test]
    async fn answers_then_leaves_when_idle() {
        let d = tempfile::tempdir().unwrap();
        let db = d.path().join("index.db");
        let c = crate::db::open(&db).unwrap();
        crate::db::add_personal(&c, "alice", "/home/alice/Photos").unwrap();
        // the library counts as walked: no work at start (and no libraries file)
        c.execute("UPDATE library SET scanned_root = root", []).unwrap();
        let activity: Arc<Activity> = Arc::default();
        let work = crate::work::start(db, d.path().join("libraries.json"), d.path().join("cache"), activity.clone()).unwrap();
        let ctx = Ctx { db: Arc::new(std::sync::Mutex::new(c)), version: "9.9.9", activity, work, cache: Arc::new(d.path().join("cache")) };
        let sock = d.path().join("photos.sock");
        let listener = PeerChecked { listener: UnixListener::bind(&sock).unwrap(), allowed: allowed_uids() };
        let started = Instant::now();
        let server = tokio::spawn(serve(listener, ctx, Duration::from_millis(600)));

        let (s, v) = get(&sock, "/v1/plugins/photos/status", Some("alice")).await;
        assert_eq!(s, StatusCode::OK, "{v}");
        assert_eq!((v["version"].as_str(), v["schema"].as_u64(), v["libraries"].as_u64()), (Some("9.9.9"), Some(crate::db::SCHEMA as u64), Some(1)));
        let (s, v) = get(&sock, "/v1/plugins/photos/libraries", Some("bob")).await;
        assert_eq!((s, v["libraries"].as_array().map(Vec::len)), (StatusCode::OK, Some(0)));
        let (s, v) = get(&sock, "/v1/plugins/photos/status", None).await;
        assert_eq!((s, v["code"].as_str()), (StatusCode::UNAUTHORIZED, Some(error_codes::UNAUTHENTICATED)));
        let (s, v) = get(&sock, "/v1/plugins/photos/nope", Some("alice")).await;
        assert_eq!((s, v["code"].as_str()), (StatusCode::NOT_FOUND, Some(error_codes::NOT_FOUND)));
        let (s, _) = get(&sock, "/v1/plugins/photos/status", Some("../x")).await;
        assert_eq!(s, StatusCode::UNAUTHORIZED);
        // the internal routes answer root only (the tests may run as root)
        let (s, v) = call(&sock, "POST", INTERNAL_SYNC, None).await;
        if nix::unistd::getuid().is_root() {
            assert_eq!(s, StatusCode::ACCEPTED);
        } else {
            assert_eq!((s, v["code"].as_str()), (StatusCode::FORBIDDEN, Some(error_codes::FORBIDDEN)));
        }
        // refused before its body is even read
        let (s, v) = call(&sock, "POST", INTERNAL_CHANGED, None).await;
        if nix::unistd::getuid().is_root() {
            assert_ne!(s, StatusCode::FORBIDDEN);
        } else {
            assert_eq!((s, v["code"].as_str()), (StatusCode::FORBIDDEN, Some(error_codes::FORBIDDEN)));
        }

        // requests keep it alive; then it leaves on its own
        tokio::time::timeout(Duration::from_secs(5), server).await.expect("left when idle").unwrap().unwrap();
        assert!(started.elapsed() >= Duration::from_millis(600));
    }

    /// A raw request: status, the headers asked for, the body's length.
    async fn fetch(sock: &std::path::Path, path: &str, user: &str, inm: Option<&str>) -> (StatusCode, axum::http::HeaderMap, usize) {
        let s = UnixStream::connect(sock).await.unwrap();
        let (mut tx, conn) = hyper::client::conn::http1::handshake(hyper_util::rt::TokioIo::new(s)).await.unwrap();
        tokio::spawn(conn);
        let mut req = axum::http::Request::builder().method("GET").uri(path).header("host", "photos").header(USER_HEADER, user);
        if let Some(t) = inm {
            req = req.header("if-none-match", t);
        }
        let r = tx.send_request(req.body(http_body_util::Empty::<axum::body::Bytes>::new()).unwrap()).await.unwrap();
        let (status, headers) = (r.status(), r.headers().clone());
        let body = r.into_body().collect().await.unwrap().to_bytes();
        (status, headers, body.len())
    }

    #[tokio::test]
    async fn serves_renditions_to_readers_only() {
        use crate::thumb::{RECIPE, Which, cache_path, etag};
        let d = tempfile::tempdir().unwrap();
        let db = d.path().join("index.db");
        let cache = d.path().join("cache");
        let c = crate::db::open(&db).unwrap();
        let lib = crate::db::add_personal(&c, "alice", "/home/alice/Photos").unwrap();
        c.execute("UPDATE library SET scanned_root = root", []).unwrap();
        let hash = [5u8; 32];
        c.execute(
            "INSERT INTO asset (id, library_id, rel_path, dev, ino, size, mtime, kind, hash_b3, thumb_rev)
             VALUES (1, ?1, 'a.jpg', 1, 1, 1, 1, 'photo', ?2, ?3), (2, ?1, 'b.jpg', 1, 2, 1, 1, 'photo', ?2, NULL)",
            rusqlite::params![lib as i64, &hash[..], RECIPE],
        )
        .unwrap();
        let t = cache_path(&cache, Which::Thumb, &hash);
        std::fs::create_dir_all(t.parent().unwrap()).unwrap();
        std::fs::write(&t, vec![0xAB; 1234]).unwrap();
        let activity: Arc<Activity> = Arc::default();
        let work = crate::work::start(db, d.path().join("libraries.json"), cache.clone(), activity.clone()).unwrap();
        let ctx = Ctx { db: Arc::new(std::sync::Mutex::new(c)), version: "9.9.9", activity, work, cache: Arc::new(cache) };
        let sock = d.path().join("photos.sock");
        let listener = PeerChecked { listener: UnixListener::bind(&sock).unwrap(), allowed: allowed_uids() };
        let server = tokio::spawn(serve(listener, ctx, Duration::from_secs(30)));

        let base = "/v1/plugins/photos/asset";
        let (s, h, n) = fetch(&sock, &format!("{base}/1/thumb"), "alice", None).await;
        assert_eq!((s, n), (StatusCode::OK, 1234));
        let tag = etag(&hash, Which::Thumb, 0);
        assert_eq!(h.get("etag").and_then(|v| v.to_str().ok()), Some(tag.as_str()));
        assert_eq!(h.get("content-type").and_then(|v| v.to_str().ok()), Some("image/jpeg"));
        assert_eq!(h.get("cache-control").and_then(|v| v.to_str().ok()), Some("private, max-age=31536000, immutable"));
        // the browser's copy is current
        let (s, h, n) = fetch(&sock, &format!("{base}/1/thumb"), "alice", Some(&format!("W/\"x\", {tag}"))).await;
        assert_eq!((s, n), (StatusCode::NOT_MODIFIED, 0));
        assert!(h.get("etag").is_some());
        // not a reader: as if it did not exist
        let (s, ..) = fetch(&sock, &format!("{base}/1/thumb"), "bob", None).await;
        assert_eq!(s, StatusCode::NOT_FOUND);
        // not made yet: the preview file is missing, asset 2 has no recipe
        let (s, ..) = fetch(&sock, &format!("{base}/1/preview"), "alice", None).await;
        assert_eq!(s, StatusCode::NOT_FOUND);
        let (s, ..) = fetch(&sock, &format!("{base}/2/thumb"), "alice", None).await;
        assert_eq!(s, StatusCode::NOT_FOUND);
        let (s, v) = get(&sock, &format!("{base}/2/thumb"), Some("alice")).await;
        assert_eq!((s, v["message"].as_str()), (StatusCode::NOT_FOUND, Some("not generated yet")));
        let (s, ..) = fetch(&sock, &format!("{base}/99/thumb"), "alice", None).await;
        assert_eq!(s, StatusCode::NOT_FOUND);
        server.abort();
    }

    #[tokio::test]
    async fn downloads_a_selection_as_one_zip() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().join("Photos");
        for (dir, data) in [("x", b"first".as_slice()), ("y", b"second".as_slice())] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
            std::fs::write(root.join(dir).join("a.jpg"), data).unwrap();
        }
        let db = d.path().join("index.db");
        let c = crate::db::open(&db).unwrap();
        let lib = crate::db::add_personal(&c, "alice", root.to_str().unwrap()).unwrap();
        c.execute(
            "INSERT INTO asset (id, library_id, rel_path, dev, ino, size, mtime, kind) VALUES (1, ?1, 'x/a.jpg', 1, 1, 5, 1, 'photo'), (2, ?1, 'y/a.jpg', 1, 2, 6, 1, 'photo')",
            [lib as i64],
        )
        .unwrap();
        let activity: Arc<Activity> = Arc::default();
        let cache = d.path().join("cache");
        let work = crate::work::start(db, d.path().join("libraries.json"), cache.clone(), activity.clone()).unwrap();
        let ctx = Ctx { db: Arc::new(std::sync::Mutex::new(c)), version: "9.9.9", activity, work, cache: Arc::new(cache) };
        let sock = d.path().join("photos.sock");
        let listener = PeerChecked { listener: UnixListener::bind(&sock).unwrap(), allowed: allowed_uids() };
        let server = tokio::spawn(serve(listener, ctx, Duration::from_secs(30)));

        let s = UnixStream::connect(&sock).await.unwrap();
        let (mut tx, conn) = hyper::client::conn::http1::handshake(hyper_util::rt::TokioIo::new(s)).await.unwrap();
        tokio::spawn(conn);
        let req = axum::http::Request::builder()
            .uri("/v1/plugins/photos/assets/download?ids=1,2")
            .header("host", "photos")
            .header(USER_HEADER, "alice")
            .body(http_body_util::Empty::<axum::body::Bytes>::new())
            .unwrap();
        let r = tx.send_request(req).await.unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        assert_eq!(r.headers().get("content-type").and_then(|v| v.to_str().ok()), Some("application/zip"));
        let body = r.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(&body[..4], b"PK\x03\x04");
        let has = |needle: &[u8]| body.windows(needle.len()).any(|w| w == needle);
        assert!(has(b"first") && has(b"second"), "both files, stored");
        assert!(has(b"a (2).jpg"), "the second name made unique");
        // not a reader, or nothing asked: nothing to send
        let (s, ..) = fetch(&sock, "/v1/plugins/photos/assets/download?ids=1,2", "bob", None).await;
        assert_eq!(s, StatusCode::NOT_FOUND);
        let (s, ..) = fetch(&sock, "/v1/plugins/photos/assets/download?ids=", "alice", None).await;
        assert_eq!(s, StatusCode::BAD_REQUEST);
        server.abort();
    }

    /// A link that hides the location: the original of a video only when nothing in it can say it.
    #[tokio::test]
    async fn a_link_never_sends_a_video_that_may_say_the_place() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().join("Photos");
        std::fs::create_dir_all(&root).unwrap();
        let plain = crate::share::tests::video(&[], &[]);
        std::fs::write(root.join("plain.mp4"), &plain).unwrap();
        for f in ["ready.mkv", "bad.mkv"] {
            std::fs::write(root.join(f), b"\x1A\x45\xDF\xA3 LOCATION +45.4642+009.1900/").unwrap();
        }
        let db = d.path().join("index.db");
        let c = crate::db::open(&db).unwrap();
        let lib = crate::db::add_personal(&c, "alice", root.to_str().unwrap()).unwrap();
        // the library counts as walked: no work at start
        c.execute("UPDATE library SET scanned_root = root", []).unwrap();
        for (id, name, mime, hash) in [(1i64, "plain.mp4", "video/mp4", [0xD1u8; 32]), (2, "ready.mkv", "video/x-matroska", [0xD2; 32]), (3, "bad.mkv", "video/x-matroska", [0xD3; 32])] {
            c.execute(
                "INSERT INTO asset (id, library_id, rel_path, dev, ino, size, mtime, kind, mime, taken_at_utc, hash_b3) VALUES (?1, ?2, ?3, 1, ?1, 1, 1, 'video', ?4, 1700000000, ?5)",
                rusqlite::params![id, lib as i64, name, mime, &hash[..]],
            )
            .unwrap();
        }
        let cache = d.path().join("cache");
        let copy = crate::video::path(&cache, &[0xD2; 32]);
        std::fs::create_dir_all(copy.parent().unwrap()).unwrap();
        std::fs::write(&copy, b"the copy without the place").unwrap();
        let album = crate::albums::create(&c, "alice", &rynas_api_types::photos::AlbumCreate { name: "Mare".into(), ids: vec![1, 2, 3], ..Default::default() }).unwrap();
        let link = |show_location| crate::share::create(&c, "alice", album.id, &rynas_api_types::photos::ShareLinkCreate { allow_download: true, show_location, ..Default::default() }).unwrap().key;
        let (hides, shows) = (link(false), link(true));
        let activity: Arc<Activity> = Arc::default();
        let work = crate::work::start(db, d.path().join("libraries.json"), cache.clone(), activity.clone()).unwrap();
        let ctx = Ctx { db: Arc::new(std::sync::Mutex::new(c)), version: "9.9.9", activity, work, cache: Arc::new(cache) };
        let sock = d.path().join("photos.sock");
        let listener = PeerChecked { listener: UnixListener::bind(&sock).unwrap(), allowed: allowed_uids() };
        let server = tokio::spawn(serve(listener, ctx, Duration::from_secs(30)));
        let url = |key: &str, id: i64| format!("/v1/plugins/photos/public/{key}/asset/{id}/original?download=1");
        let head = |h: &axum::http::HeaderMap, name: &str| h.get(name).and_then(|v| v.to_str().ok()).unwrap_or("").to_string();

        let (s, h, n) = fetch(&sock, &url(&hides, 1), "x", None).await;
        assert_eq!((s, n, head(&h, "content-type").as_str()), (StatusCode::OK, plain.len(), "video/mp4"));
        // the copy, under the video's name
        let (s, h, n) = fetch(&sock, &url(&hides, 2), "x", None).await;
        assert_eq!((s, n, head(&h, "content-type").as_str()), (StatusCode::OK, 26, "video/mp4"));
        let name = head(&h, "content-disposition");
        assert!(name.starts_with("attachment") && name.contains("ready.mp4"), "{name}");
        // a copy that cannot be made (this is no video): refused, never the original
        let mut refused = false;
        for _ in 0..200 {
            let (s, v) = get(&sock, &url(&hides, 3), None).await;
            match s {
                StatusCode::SERVICE_UNAVAILABLE => assert_eq!(v["code"].as_str(), Some(error_codes::BUSY)),
                StatusCode::FORBIDDEN => {
                    refused = v["message"].as_str().is_some_and(|m| m.contains("could not be made"));
                    break;
                }
                s => panic!("{s}: {v}"),
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert!(refused);
        // a link that shows the location sends it as it is
        let (s, h, _) = fetch(&sock, &url(&shows, 3), "x", None).await;
        assert_eq!((s, head(&h, "content-type").as_str()), (StatusCode::OK, "video/x-matroska"));
        // the file is not there: said so, and no copy is asked for
        std::fs::remove_file(root.join("bad.mkv")).unwrap();
        let (s, _) = get(&sock, &url(&hides, 3), None).await;
        assert_eq!(s, StatusCode::NOT_FOUND);
        server.abort();
    }

    #[tokio::test]
    async fn plays_the_clip_inside_a_motion_photo() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().join("Photos");
        std::fs::create_dir_all(&root).unwrap();
        // 10 bytes of picture, then the clip "CLIPDATA42"
        std::fs::write(root.join("m.jpg"), b"PICTURE...CLIPDATA42").unwrap();
        let db = d.path().join("index.db");
        let c = crate::db::open(&db).unwrap();
        let lib = crate::db::add_personal(&c, "alice", root.to_str().unwrap()).unwrap();
        c.execute(
            "INSERT INTO asset (id, library_id, rel_path, dev, ino, size, mtime, kind, motion_offset, motion_length) VALUES
                (1, ?1, 'm.jpg', 1, 1, 20, 1, 'photo', 10, 10), (2, ?1, 'm.jpg.x', 1, 2, 20, 1, 'photo', 15, 10)",
            [lib as i64],
        )
        .unwrap();
        let activity: Arc<Activity> = Arc::default();
        let cache = d.path().join("cache");
        let work = crate::work::start(db, d.path().join("libraries.json"), cache.clone(), activity.clone()).unwrap();
        let ctx = Ctx { db: Arc::new(std::sync::Mutex::new(c)), version: "9.9.9", activity, work, cache: Arc::new(cache) };
        let sock = d.path().join("photos.sock");
        let listener = PeerChecked { listener: UnixListener::bind(&sock).unwrap(), allowed: allowed_uids() };
        let server = tokio::spawn(serve(listener, ctx, Duration::from_secs(30)));
        let get = |range: Option<&'static str>| {
            let sock = sock.clone();
            async move {
                let s = UnixStream::connect(&sock).await.unwrap();
                let (mut tx, conn) = hyper::client::conn::http1::handshake(hyper_util::rt::TokioIo::new(s)).await.unwrap();
                tokio::spawn(conn);
                let mut req = axum::http::Request::builder().uri("/v1/plugins/photos/asset/1/motion").header("host", "photos").header(USER_HEADER, "alice");
                if let Some(r) = range {
                    req = req.header("range", r);
                }
                let r = tx.send_request(req.body(http_body_util::Empty::<axum::body::Bytes>::new()).unwrap()).await.unwrap();
                let (status, ct) = (r.status(), r.headers().get("content-type").and_then(|v| v.to_str().ok()).unwrap_or("").to_string());
                (status, ct, r.into_body().collect().await.unwrap().to_bytes())
            }
        };
        let (s, ct, body) = get(None).await;
        assert_eq!((s, ct.as_str(), &body[..]), (StatusCode::OK, "video/mp4", &b"CLIPDATA42"[..]));
        let (s, _, body) = get(Some("bytes=4-")).await;
        assert_eq!((s, &body[..]), (StatusCode::PARTIAL_CONTENT, &b"DATA42"[..]));
        // a window past the file's end, and a photo without a clip: nothing
        let (s, ..) = fetch(&sock, "/v1/plugins/photos/asset/2/motion", "alice", None).await;
        assert_eq!(s, StatusCode::NOT_FOUND);
        let (s, ..) = fetch(&sock, "/v1/plugins/photos/asset/1/motion", "bob", None).await;
        assert_eq!(s, StatusCode::NOT_FOUND);
        server.abort();
    }

    #[test]
    fn etags_compare() {
        let v = axum::http::HeaderValue::from_static("\"a\", W/\"b\"");
        assert!(etag_matches(Some(&v), "\"a\""));
        assert!(etag_matches(Some(&v), "\"b\""));
        assert!(!etag_matches(Some(&v), "\"c\""));
        assert!(etag_matches(Some(&axum::http::HeaderValue::from_static("*")), "\"c\""));
        assert!(!etag_matches(None, "\"a\""));
    }

    #[test]
    fn internal_routes_need_root() {
        assert!(root_peer(Some(&ConnectInfo(Peer { uid: 0 }))));
        assert!(!root_peer(Some(&ConnectInfo(Peer { uid: 1000 }))));
        assert!(!root_peer(None));
    }

    #[tokio::test]
    async fn work_keeps_it_alive() {
        let a = Arc::new(Activity::default());
        a.begin();
        let a2 = a.clone();
        let t = tokio::spawn(async move { a2.idle(Duration::from_millis(100)).await });
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(!t.is_finished(), "busy: not idle");
        a.end();
        tokio::time::timeout(Duration::from_secs(2), t).await.expect("idle after the work").unwrap();
    }

    #[tokio::test]
    async fn a_client_that_goes_away_leaves_nothing_running() {
        let a = Arc::new(Activity::default());
        // a handler dropped halfway
        let b = a.clone();
        let mut handler = Box::pin(async move {
            let _busy = Busy::new(&b);
            std::future::pending::<()>().await;
        });
        assert!(tokio::time::timeout(Duration::from_millis(20), &mut handler).await.is_err());
        assert_eq!(a.running.load(Ordering::SeqCst), 1);
        drop(handler);
        assert_eq!(a.running.load(Ordering::SeqCst), 0);
        // a body counts until it is dropped
        let held = Held { inner: axum::body::Body::from("x").into_data_stream(), _busy: Busy::new(&a) };
        assert_eq!(a.running.load(Ordering::SeqCst), 1);
        drop(axum::body::Body::from_stream(held));
        assert_eq!(a.running.load(Ordering::SeqCst), 0);
    }
}
