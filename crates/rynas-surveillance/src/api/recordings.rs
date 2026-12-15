//! The V2 routes (integrator's file, `docs/surveillance/v2-work-packages.md`): clips (the
//! events list) and their download, manual recording (D-SV-MANUAL) and the recordings
//! folder's state.
//!
//! | Method | Path | Answer | Right |
//! |---|---|---|---|
//! | GET | `events?camera&before&limit` | [`ClipList`], newest first | `playback` (cameras without it are left out) |
//! | GET | `events/{id}` | [`Clip`] | `playback` |
//! | GET | `events/{id}/clip.mp4` | the clip as one fragmented MP4 (its files joined) | `export` |
//! | GET | `cameras/{id}/record` | [`ManualState`] | any |
//! | POST | `cameras/{id}/record` | [`ManualRecordInput`] → [`ManualRecording`] | `live` |
//! | PUT | `cameras/{id}/record` | [`ManualRecordInput`] → [`ManualRecording`] (new end) | `live` |
//! | DELETE | `cameras/{id}/record` | 204 | `live` |
//! | GET | `storage` | [`StorageStatus`] (the folder only for administrators) | any user |
//!
//! Manual recording takes `live`: whoever may watch a camera may also keep what it sees
//! (the app's two-tap record button); there is no separate right for it.
//!
//! The download joins the clip's files: the first file whole (init segment + fragments), the
//! next ones without their init segment (one clip's files share the init and continue the
//! decode times and fragment numbers, package R). A file whose init segment differs (the
//! camera changed resolution mid-clip) ends the download there. The tail of a file still
//! being written is left out (only complete fragments, `rynas_mp4::reader::scan`).

use std::io::{Read, Seek, SeekFrom};
use std::path::PathBuf;

use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, Uri, header};
use axum::response::Response;
use axum::routing::get;
use axum::{Json, Router};
use rusqlite::Connection;
use rynas_api_types::error_codes;
use rynas_api_types::surveillance::{Clip, ClipCause, ClipList, EventKind, MANUAL_MAX_S, ManualRecordInput, ManualRecording, ManualState, StorageStatus};

use super::path;
use crate::camera::rights;
use crate::drivers::now_ms;
use crate::record::RecordError;
use crate::server::{Ctx, Fail, user_of, with_db};

/// Clips per page unless asked otherwise, and at most.
pub const LIST_DEFAULT: u32 = 50;
pub const LIST_MAX: u32 = 200;
/// Bytes per chunk of a download.
const CHUNK: usize = 256 << 10;

fn not_found(what: &str) -> Fail {
    Fail(StatusCode::NOT_FOUND, error_codes::NOT_FOUND, format!("no such {what}"))
}

fn forbidden(what: &str) -> Fail {
    Fail(StatusCode::FORBIDDEN, error_codes::FORBIDDEN, format!("{what} needs a right you do not have"))
}

/// The user's rights on camera `id`; 404 when it does not exist or the user has none.
fn rights_on(ctx: &Ctx, user: &str, id: u64) -> Result<rynas_api_types::surveillance::CameraRights, Fail> {
    if !ctx.registry.contains(id) {
        return Err(not_found("camera"));
    }
    let r = rights::rights(&ctx.access, &ctx.registry.grants(), user, id);
    if r.any() { Ok(r) } else { Err(not_found("camera")) }
}

fn record_failed(e: RecordError) -> Fail {
    let msg = e.to_string();
    match e {
        RecordError::NotRunning | RecordError::NoStorage(_) => Fail(StatusCode::CONFLICT, error_codes::CONFLICT, msg),
        RecordError::NoManual => Fail(StatusCode::NOT_FOUND, error_codes::NOT_FOUND, msg),
        RecordError::Invalid(_) => Fail(StatusCode::BAD_REQUEST, error_codes::BAD_REQUEST, msg),
    }
}

/// The end time asked by a [`ManualRecordInput`] at `now` (ms); `None`: until stopped.
pub fn manual_until(i: &ManualRecordInput, now: u64) -> Result<Option<u64>, String> {
    let max = now + u64::from(MANUAL_MAX_S) * 1000;
    match (i.duration_s, i.until_ms) {
        (Some(_), Some(_)) => Err("give either a duration or an end time, not both".into()),
        (Some(d), None) if d == 0 || d > MANUAL_MAX_S => Err(format!("duration_s must be between 1 and {MANUAL_MAX_S}")),
        (Some(d), None) => Ok(Some(now + u64::from(d) * 1000)),
        (None, Some(u)) if u <= now || u > max => Err("until_ms must be in the future, at most 7 days ahead".into()),
        (None, Some(u)) => Ok(Some(u)),
        (None, None) => Ok(None),
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
struct ListQuery {
    camera: Option<u64>,
    before: Option<u64>,
    limit: Option<u32>,
}

impl ListQuery {
    /// From the query string (unknown keys and unreadable numbers are ignored).
    fn of(uri: &Uri) -> Self {
        let mut q = Self::default();
        for (k, v) in uri.query().unwrap_or("").split('&').filter_map(|kv| kv.split_once('=')) {
            match k {
                "camera" => q.camera = v.parse().ok(),
                "before" => q.before = v.parse().ok(),
                "limit" => q.limit = v.parse().ok(),
                _ => {}
            }
        }
        q
    }
}

fn kind_of(s: &str) -> EventKind {
    serde_json::from_value(serde_json::Value::String(s.to_string())).unwrap_or(EventKind::Other)
}

fn cause_of(s: &str) -> ClipCause {
    serde_json::from_value(serde_json::Value::String(s.to_string())).unwrap_or(ClipCause::Unknown)
}

const CLIP_COLUMNS: &str = "e.id, e.camera_id, e.cause, e.kind, e.kinds, e.triggers, e.by_user, e.start_ms, e.rec_start_ms, e.rec_end_ms, \
    (SELECT ifnull(sum(r.bytes), 0) FROM recording r WHERE r.event_id = e.id), \
    (SELECT count(*) FROM recording r WHERE r.event_id = e.id), \
    (SELECT ifnull(max(r.locked), 0) FROM recording r WHERE r.event_id = e.id)";

fn clip_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<Clip> {
    let kinds: String = r.get(4)?;
    let start: i64 = r.get(7)?;
    let rec_start: Option<i64> = r.get(8)?;
    let rec_end: Option<i64> = r.get(9)?;
    Ok(Clip {
        id: r.get::<_, i64>(0)? as u64,
        camera_id: r.get::<_, i64>(1)? as u64,
        camera: String::new(),
        cause: cause_of(&r.get::<_, String>(2)?),
        kind: kind_of(&r.get::<_, String>(3)?),
        kinds: serde_json::from_str(&kinds).unwrap_or_default(),
        events: r.get::<_, i64>(5)? as u32,
        by_user: r.get(6)?,
        trigger_ms: start as u64,
        start_ms: rec_start.unwrap_or(start) as u64,
        end_ms: rec_end.map(|e| e as u64),
        bytes: r.get::<_, i64>(10)? as u64,
        files: r.get::<_, i64>(11)? as u32,
        open: rec_end.is_none(),
        locked: r.get::<_, i64>(12)? != 0,
    })
}

/// Clips of `cameras`, newest first, triggered before `before` (ms).
pub fn list_clips(c: &Connection, cameras: &[u64], before: Option<u64>, limit: u32) -> Result<Vec<Clip>, String> {
    if cameras.is_empty() {
        return Ok(Vec::new());
    }
    let ids = cameras.iter().map(|i| i.to_string()).collect::<Vec<_>>().join(",");
    let sql = format!("SELECT {CLIP_COLUMNS} FROM event e WHERE e.camera_id IN ({ids}) AND e.start_ms < ?1 ORDER BY e.start_ms DESC, e.id DESC LIMIT ?2");
    let mut st = c.prepare(&sql).map_err(|e| e.to_string())?;
    let rows = st.query_map((before.unwrap_or(i64::MAX as u64) as i64, i64::from(limit)), clip_row).map_err(|e| e.to_string())?;
    rows.collect::<Result<Vec<_>, _>>().map_err(|e| e.to_string())
}

/// One clip.
pub fn clip(c: &Connection, id: u64) -> Result<Option<Clip>, String> {
    let sql = format!("SELECT {CLIP_COLUMNS} FROM event e WHERE e.id = ?1");
    match c.query_row(&sql, [id as i64], clip_row) {
        Ok(c) => Ok(Some(c)),
        Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
        Err(e) => Err(e.to_string()),
    }
}

/// The files of a clip (relative to the recordings folder), in time order.
pub fn clip_files(c: &Connection, id: u64) -> Result<Vec<String>, String> {
    let mut st = c.prepare("SELECT file FROM recording WHERE event_id = ?1 ORDER BY start_90k, id").map_err(|e| e.to_string())?;
    let rows = st.query_map([id as i64], |r| r.get::<_, String>(0)).map_err(|e| e.to_string())?;
    rows.collect::<Result<Vec<_>, _>>().map_err(|e| e.to_string())
}

/// `GET events`.
async fn list(State(ctx): State<Ctx>, h: HeaderMap, uri: Uri) -> Result<Json<ClipList>, Fail> {
    let user = user_of(&h)?;
    let q = ListQuery::of(&uri);
    let grants = ctx.registry.grants();
    let mut names = std::collections::HashMap::new();
    let cameras: Vec<u64> = ctx
        .registry
        .list()
        .into_iter()
        .filter(|e| q.camera.is_none_or(|c| c == e.camera.id))
        .filter(|e| rights::rights(&ctx.access, &grants, &user, e.camera.id).playback)
        .map(|e| {
            names.insert(e.camera.id, e.camera.name);
            e.camera.id
        })
        .collect();
    if let Some(c) = q.camera
        && cameras.is_empty()
    {
        rights_on(&ctx, &user, c)?;
        return Err(forbidden(&format!("the recordings of camera {c}")));
    }
    let limit = q.limit.unwrap_or(LIST_DEFAULT).clamp(1, LIST_MAX);
    let before = q.before;
    let mut clips = with_db(&ctx, move |c| list_clips(c, &cameras, before, limit)).await?;
    for c in &mut clips {
        c.camera = names.get(&c.camera_id).cloned().unwrap_or_default();
    }
    let next_before = (clips.len() == limit as usize).then(|| clips.last().map(|c| c.trigger_ms)).flatten();
    Ok(Json(ClipList { clips, next_before }))
}

/// A clip the user may see with `right` (404 otherwise, as a camera without any right).
async fn clip_for(ctx: &Ctx, user: &str, id: u64, export: bool) -> Result<Clip, Fail> {
    let mut c = with_db(ctx, move |c| clip(c, id)).await?.ok_or_else(|| not_found("clip"))?;
    let r = rights_on(ctx, user, c.camera_id).map_err(|_| not_found("clip"))?;
    if !r.playback && !(export && r.export) {
        return Err(not_found("clip"));
    }
    if export && !r.export {
        return Err(forbidden("downloading recordings"));
    }
    c.camera = ctx.registry.get(c.camera_id).map(|e| e.camera.name).unwrap_or_default();
    Ok(c)
}

/// `GET events/{id}`.
async fn get_one(State(ctx): State<Ctx>, h: HeaderMap, Path(id): Path<u64>) -> Result<Json<Clip>, Fail> {
    let user = user_of(&h)?;
    Ok(Json(clip_for(&ctx, &user, id, false).await?))
}

/// The byte ranges of `files` that make one MP4: `(path, from, to)`.
fn plan_download(root: &std::path::Path, files: &[String]) -> Result<Vec<(PathBuf, u64, u64)>, String> {
    let mut out = Vec::new();
    let mut first_init: Option<Vec<u8>> = None;
    for f in files {
        let p = root.join(f);
        let mut file = match std::fs::File::open(&p) {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(format!("{}: {e}", p.display())),
        };
        let idx = rynas_mp4::reader::scan(&mut file).map_err(|e| format!("{}: {e}", p.display()))?;
        if idx.fragments.is_empty() {
            continue;
        }
        let init = rynas_mp4::reader::read_init_bytes(&mut file, &idx.init).map_err(|e| format!("{}: {e}", p.display()))?;
        match &first_init {
            None => {
                out.push((p, 0, idx.valid_len));
                first_init = Some(init);
            }
            Some(i) if *i == init => out.push((p, idx.init.len, idx.valid_len)),
            Some(_) => break,
        }
    }
    Ok(out)
}

/// A file name for the download: the camera's name and the clip's start (UTC).
pub fn download_name(camera: &str, start_ms: u64) -> String {
    let name: String = camera.chars().map(|c| if c.is_alphanumeric() || c == '-' || c == '_' { c } else { '_' }).collect();
    let name = if name.trim_matches('_').is_empty() { "camera".to_string() } else { name };
    let secs = (start_ms / 1000) as i64;
    let (days, rem) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    // civil from days (H. Hinnant)
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{name}_{y:04}-{m:02}-{d:02}_{:02}-{:02}-{:02}Z.mp4", rem / 3600, rem % 3600 / 60, rem % 60)
}

/// `GET events/{id}/clip.mp4`.
async fn download(State(ctx): State<Ctx>, h: HeaderMap, Path(id): Path<u64>) -> Result<Response, Fail> {
    let user = user_of(&h)?;
    let c = clip_for(&ctx, &user, id, true).await?;
    let root = ctx.pipeline.storage.root().ok_or_else(|| Fail(StatusCode::CONFLICT, error_codes::CONFLICT, "no recordings folder".into()))?;
    let files = with_db(&ctx, move |c| clip_files(c, id)).await?;
    let plan = tokio::task::spawn_blocking(move || plan_download(&root, &files))
        .await
        .map_err(|e| e.to_string())
        .and_then(|r| r)
        .map_err(|e| {
            tracing::warn!("clip {id}: {e}");
            Fail(StatusCode::INTERNAL_SERVER_ERROR, error_codes::INTERNAL, "the clip's files could not be read".into())
        })?;
    if plan.is_empty() {
        return Err(not_found("recording of this clip"));
    }
    let total: u64 = plan.iter().map(|(_, a, b)| b - a).sum();
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<Vec<u8>, std::io::Error>>(4);
    // read on a blocking thread, a chunk at a time (a long clip never sits in RAM)
    let activity = ctx.activity.clone();
    activity.begin();
    tokio::task::spawn_blocking(move || {
        let send = |r| tx.blocking_send(r).is_ok();
        'files: for (p, from, to) in plan {
            let mut f = match std::fs::File::open(&p).and_then(|mut f| f.seek(SeekFrom::Start(from)).map(|_| f)) {
                Ok(f) => f.take(to - from),
                Err(e) => {
                    send(Err(e));
                    break;
                }
            };
            loop {
                let mut buf = vec![0u8; CHUNK];
                match f.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        buf.truncate(n);
                        if !send(Ok(buf)) {
                            break 'files;
                        }
                    }
                    Err(e) => {
                        send(Err(e));
                        break 'files;
                    }
                }
            }
        }
        activity.end();
    });
    let stream = futures_util::stream::unfold(rx, |mut rx| async move { rx.recv().await.map(|item| (item, rx)) });
    let name = download_name(&c.camera, c.start_ms);
    let mut r = Response::new(Body::from_stream(stream));
    let hd = r.headers_mut();
    hd.insert(header::CONTENT_TYPE, HeaderValue::from_static("video/mp4"));
    hd.insert(header::CONTENT_LENGTH, HeaderValue::from(total));
    hd.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    if let Ok(v) = HeaderValue::from_str(&format!("attachment; filename=\"{name}\"")) {
        hd.insert(header::CONTENT_DISPOSITION, v);
    }
    Ok(r)
}

/// `GET cameras/{id}/record`.
async fn manual_get(State(ctx): State<Ctx>, h: HeaderMap, Path(id): Path<u64>) -> Result<Json<ManualState>, Fail> {
    let user = user_of(&h)?;
    rights_on(&ctx, &user, id)?;
    Ok(Json(ManualState { camera_id: id, manual: ctx.pipeline.recorder.now(id).manual }))
}

fn may_record(ctx: &Ctx, user: &str, id: u64) -> Result<(), Fail> {
    if rights_on(ctx, user, id)?.live { Ok(()) } else { Err(forbidden("recording this camera")) }
}

/// `POST cameras/{id}/record`.
async fn manual_start(State(ctx): State<Ctx>, h: HeaderMap, Path(id): Path<u64>, Json(body): Json<ManualRecordInput>) -> Result<Json<ManualRecording>, Fail> {
    let user = user_of(&h)?;
    may_record(&ctx, &user, id)?;
    let until = manual_until(&body, now_ms()).map_err(|m| Fail(StatusCode::BAD_REQUEST, error_codes::BAD_REQUEST, m))?;
    let m = ctx.pipeline.recorder.manual_start(id, &user, until).await.map_err(record_failed)?;
    tracing::info!("camera {id}: manual recording started by {user}");
    Ok(Json(m))
}

/// `PUT cameras/{id}/record`.
async fn manual_set(State(ctx): State<Ctx>, h: HeaderMap, Path(id): Path<u64>, Json(body): Json<ManualRecordInput>) -> Result<Json<ManualRecording>, Fail> {
    let user = user_of(&h)?;
    may_record(&ctx, &user, id)?;
    let until = manual_until(&body, now_ms()).map_err(|m| Fail(StatusCode::BAD_REQUEST, error_codes::BAD_REQUEST, m))?;
    Ok(Json(ctx.pipeline.recorder.manual_set_until(id, until).map_err(record_failed)?))
}

/// `DELETE cameras/{id}/record`.
async fn manual_stop(State(ctx): State<Ctx>, h: HeaderMap, Path(id): Path<u64>) -> Result<StatusCode, Fail> {
    let user = user_of(&h)?;
    may_record(&ctx, &user, id)?;
    ctx.pipeline.recorder.manual_stop(id).map_err(record_failed)?;
    tracing::info!("camera {id}: manual recording stopped by {user}");
    Ok(StatusCode::NO_CONTENT)
}

/// `GET storage`.
async fn storage(State(ctx): State<Ctx>, h: HeaderMap) -> Result<Json<StorageStatus>, Fail> {
    let user = user_of(&h)?;
    let admin = rights::is_admin(&ctx.access, &user);
    let s = &ctx.pipeline.storage;
    let check = s.check();
    let (total_bytes, free_bytes) = s.space().unwrap_or((0, 0));
    let recorded_bytes = with_db(&ctx, |c| c.query_row("SELECT ifnull(sum(bytes), 0) FROM recording", [], |r| r.get::<_, i64>(0)).map_err(|e| e.to_string())).await? as u64;
    Ok(Json(StorageStatus {
        ready: check.is_ok(),
        path: if admin { s.root().map(|p| p.display().to_string()).unwrap_or_default() } else { String::new() },
        volume: s.volume(),
        total_bytes,
        free_bytes,
        recorded_bytes,
        guard_since_ms: ctx.pipeline.recorder.guard_since_ms(),
        error: check.err().map(|e| if admin { e } else { "recordings cannot be written".into() }),
    }))
}

pub(crate) fn routes() -> Router<Ctx> {
    Router::new()
        .route(&path("events"), get(list))
        .route(&path("events/{id}"), get(get_one))
        .route(&path("events/{id}/clip.mp4"), get(download))
        .route(&path("cameras/{id}/record"), get(manual_get).post(manual_start).put(manual_set).delete(manual_stop))
        .route(&path("storage"), get(storage))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manual_durations_are_checked() {
        let now = 1_000_000;
        assert_eq!(manual_until(&ManualRecordInput::default(), now), Ok(None));
        assert_eq!(manual_until(&ManualRecordInput { duration_s: Some(60), until_ms: None }, now), Ok(Some(now + 60_000)));
        assert!(manual_until(&ManualRecordInput { duration_s: Some(0), until_ms: None }, now).is_err());
        assert!(manual_until(&ManualRecordInput { duration_s: Some(MANUAL_MAX_S + 1), until_ms: None }, now).is_err());
        assert!(manual_until(&ManualRecordInput { duration_s: Some(1), until_ms: Some(now + 5) }, now).is_err());
        assert!(manual_until(&ManualRecordInput { duration_s: None, until_ms: Some(now) }, now).is_err());
        assert_eq!(manual_until(&ManualRecordInput { duration_s: None, until_ms: Some(now + 5) }, now), Ok(Some(now + 5)));
    }

    #[test]
    fn the_list_query_is_read() {
        let u: Uri = "/x/events?camera=3&before=1700&limit=x&other=1".parse().unwrap();
        assert_eq!(ListQuery::of(&u), ListQuery { camera: Some(3), before: Some(1700), limit: None });
        assert_eq!(ListQuery::of(&"/x/events".parse().unwrap()), ListQuery::default());
    }

    #[test]
    fn download_names_are_safe() {
        assert_eq!(download_name("Front door", 0), "Front_door_1970-01-01_00-00-00Z.mp4");
        assert_eq!(download_name("../x", 1_765_791_045_000), "___x_2025-12-15_09-30-45Z.mp4");
        assert_eq!(download_name("", 951_782_400_000), "camera_2000-02-29_00-00-00Z.mp4");
    }

    #[test]
    fn clips_are_listed_newest_first() {
        let d = tempfile::tempdir().unwrap();
        let c = crate::db::open(&d.path().join(crate::db::FILE)).unwrap();
        c.execute_batch(
            "INSERT INTO camera (id, name, host) VALUES (1, 'A', 'h'), (2, 'B', 'h');
             INSERT INTO event (id, camera_id, kind, source, start_ms, cause, kinds, triggers, rec_start_ms, rec_end_ms) VALUES
               (10, 1, 'motion', 'isapi', 1000, 'event', '[\"motion\",\"pir\"]', 3, 0, 9000),
               (11, 2, 'other', 'manual', 2000, 'manual', '[]', 0, 1000, NULL),
               (12, 1, 'pir', 'isapi', 3000, 'event', '[\"pir\"]', 1, 2000, 4000);
             INSERT INTO recording (camera_id, file, start_90k, end_90k, bytes, event_id) VALUES
               (1, 'a/1.mp4', 0, 1, 100, 10), (1, 'a/2.mp4', 2, 3, 50, 10);",
        )
        .unwrap();
        let all = list_clips(&c, &[1, 2], None, 10).unwrap();
        assert_eq!(all.iter().map(|c| c.id).collect::<Vec<_>>(), [12, 11, 10]);
        let a = &all[2];
        assert_eq!((a.cause, a.kind, a.kinds.clone(), a.events, a.bytes, a.files, a.open), (ClipCause::Event, EventKind::Motion, vec![EventKind::Motion, EventKind::Pir], 3, 150, 2, false));
        assert!(all[1].open && all[1].cause == ClipCause::Manual);
        assert_eq!(list_clips(&c, &[1], Some(3000), 10).unwrap().iter().map(|c| c.id).collect::<Vec<_>>(), [10]);
        assert!(list_clips(&c, &[], None, 10).unwrap().is_empty());
        assert_eq!(clip_files(&c, 10).unwrap(), ["a/1.mp4", "a/2.mp4"]);
        assert_eq!(clip(&c, 12).unwrap().unwrap().start_ms, 2000);
        assert!(clip(&c, 99).unwrap().is_none());
    }
}
