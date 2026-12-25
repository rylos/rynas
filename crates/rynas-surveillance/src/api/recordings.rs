//! The V2 routes (integrator's file, `docs/surveillance/v2-work-packages.md`): clips (the
//! events list) and their download, manual recording (D-SV-MANUAL) and the recordings
//! folder's state.
//!
//! | Method | Path | Answer | Right |
//! |---|---|---|---|
//! | GET | `events?camera&before&limit` (V4: + `ClipFilter` keys, `from`, `to`, `cursor`) | [`ClipList`], newest first | `playback` (cameras without it are left out) |
//! | GET | `events/{id}` | [`Clip`] | `playback` |
//! | DELETE | `events/{id}` | 204; 409 while it records or when locked, 500 when a file could not be removed (V4, audit `delete`) | `manage` |
//! | GET | `events/{id}/clip.mp4` | the clip as one fragmented MP4 (its files joined; V4: audit `download`) | `export` |
//! | GET | `cameras/{id}/record` | [`ManualState`] (with the user's smart list, V3) | any |
//! | POST | `cameras/{id}/record` | [`ManualRecordInput`] → [`ManualRecording`] (its `choice` counted, V3) | `live` |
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

use axum::extract::{Path, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, Uri, header};
use axum::response::Response;
use axum::routing::get;
use axum::{Json, Router};
use rusqlite::Connection;
use rynas_api_types::error_codes;
use rynas_api_types::surveillance::{
    AuditAction, Clip, ClipCause, ClipList, EventKind, MANUAL_MAX_S, MANUAL_RECENT_MAX, ManualChoice, ManualRecordInput, ManualRecording, ManualState, StorageStatus,
    FolderStatus,
};

use super::path;
use crate::audit;
use crate::camera::rights;
use crate::drivers::now_ms;
use crate::record::RecordError;
use crate::record::files;
use crate::storage::Roots;
use crate::timeline::{self, clips};
use crate::server::{Ctx, Fail, user_of, with_db};

/// Clips per page unless asked otherwise, and at most.
pub const LIST_DEFAULT: u32 = 50;
pub const LIST_MAX: u32 = 200;

fn not_found(what: &str) -> Fail {
    Fail(StatusCode::NOT_FOUND, error_codes::NOT_FOUND, format!("no such {what}"))
}

fn forbidden(what: &str) -> Fail {
    Fail(StatusCode::FORBIDDEN, error_codes::FORBIDDEN, format!("{what} needs a right you do not have"))
}

/// Files that nothing protects and still could not be removed: not a conflict that goes away
/// by itself, the log says why.
fn not_removed(msg: String) -> Fail {
    tracing::warn!("{msg}");
    Fail(StatusCode::INTERNAL_SERVER_ERROR, error_codes::INTERNAL, msg)
}

/// The user's rights on camera `id`; 404 when it does not exist or the user has none.
fn rights_on(ctx: &Ctx, user: &str, id: u64) -> Result<rynas_api_types::surveillance::CameraRights, Fail> {
    timeline::rights_on(ctx, user, id)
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

pub(crate) fn kind_of(s: &str) -> EventKind {
    serde_json::from_value(serde_json::Value::String(s.to_string())).unwrap_or(EventKind::Other)
}

fn cause_of(s: &str) -> ClipCause {
    serde_json::from_value(serde_json::Value::String(s.to_string())).unwrap_or(ClipCause::Unknown)
}

/// The columns [`clip_row`] reads, on `event e`.
pub(crate) const CLIP_COLUMNS: &str = "e.id, e.camera_id, e.cause, e.kind, e.kinds, e.triggers, e.by_user, e.start_ms, e.rec_start_ms, e.rec_end_ms, \
    (SELECT ifnull(sum(r.bytes), 0) FROM recording r WHERE r.event_id = e.id), \
    (SELECT count(*) FROM recording r WHERE r.event_id = e.id), \
    (SELECT ifnull(max(r.locked), 0) FROM recording r WHERE r.event_id = e.id)";

/// A [`Clip`] from [`CLIP_COLUMNS`] (`reviewed` and the locks' cover are filled by
/// `timeline::clips::decorate`).
pub(crate) fn clip_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<Clip> {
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
        reviewed: false,
    })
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

/// The files of a clip (its folder, the path relative to it), in time order.
pub fn clip_files(c: &Connection, id: u64) -> Result<Vec<(u64, String)>, String> {
    let mut st = c.prepare("SELECT folder_id, file FROM recording WHERE event_id = ?1 ORDER BY start_90k, id").map_err(|e| e.to_string())?;
    let rows = st.query_map([id as i64], |r| Ok((r.get::<_, i64>(0)? as u64, r.get::<_, String>(1)?))).map_err(|e| e.to_string())?;
    rows.collect::<Result<Vec<_>, _>>().map_err(|e| e.to_string())
}

/// `GET events`: V4's filter keys, `from`/`to`, `cursor` (V2's `camera` and `before` too).
async fn list(State(ctx): State<Ctx>, h: HeaderMap, uri: Uri) -> Result<Json<ClipList>, Fail> {
    let user = user_of(&h)?;
    let p = timeline::query_pairs(&uri);
    let filter = timeline::filter_of(&p);
    let cams = timeline::playable(&ctx, &user, &filter.cameras)?;
    let limit = timeline::q::<u32>(&p, "limit").unwrap_or(LIST_DEFAULT).clamp(1, LIST_MAX);
    let cursor = timeline::q::<String>(&p, "cursor").and_then(|s| clips::parse_cursor(&s));
    let before: Option<u64> = timeline::q(&p, "before");
    let to = match (timeline::q::<u64>(&p, "to"), before) {
        (Some(t), Some(b)) => Some(t.min(b)),
        (t, b) => t.or(b),
    };
    let page = clips::Page { from_ms: timeline::q(&p, "from"), to_ms: to, cursor };
    let ids: Vec<u64> = cams.iter().map(|c| c.0).collect();
    let now = now_ms();
    let mut list = with_db(&ctx, move |c| clips::list(c, &clips::Sel { cameras: &ids, filter: &filter, user: &user, now_ms: now }, page, limit)).await?;
    for c in &mut list {
        c.camera = cams.iter().find(|x| x.0 == c.camera_id).map(|x| x.1.clone()).unwrap_or_default();
    }
    let full = list.len() == limit as usize;
    let next_before = full.then(|| list.last().map(|c| c.start_ms)).flatten();
    let next_cursor = full.then(|| list.last().map(clips::cursor_of)).flatten();
    Ok(Json(ClipList { clips: list, next_before, next_cursor }))
}

/// A clip the user may see with `right` (404 otherwise, as a camera without any right).
async fn clip_for(ctx: &Ctx, user: &str, id: u64, export: bool) -> Result<Clip, Fail> {
    let who = user.to_string();
    let mut c = with_db(ctx, move |c| {
        let mut k = clip(c, id)?;
        clips::decorate(c, &who, now_ms(), k.as_mut_slice())?;
        Ok(k)
    })
    .await?
    .ok_or_else(|| not_found("clip"))?;
    let r = rights_on(ctx, user, c.camera_id).map_err(|_| not_found("clip"))?;
    if !r.playback && !(export && r.export) {
        return Err(not_found("clip"));
    }
    if export && !r.export {
        return Err(forbidden("downloading recordings"));
    }
    c.camera = ctx.registry.get(c.camera_id).map(|e| e.camera.name).or_else(|| ctx.registry.removed(c.camera_id)).unwrap_or_default();
    Ok(c)
}

/// `GET events/{id}`.
async fn get_one(State(ctx): State<Ctx>, h: HeaderMap, Path(id): Path<u64>) -> Result<Json<Clip>, Fail> {
    let user = user_of(&h)?;
    Ok(Json(clip_for(&ctx, &user, id, false).await?))
}

/// Why a clip is not deleted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kept {
    /// It still records.
    Open,
    /// A file is flagged locked or the clip lies in a lock (also one taken meanwhile).
    Locked,
    /// Nothing protects it, but a file could not be removed or its folder cannot be written.
    Failed,
}

/// Deletes clip `id`'s files and row below `root` at `now_ms` (`Ok(Err(_))`: refused, nothing
/// or only unprotected files deleted).
pub(crate) fn delete_clip_now(db: &std::sync::Mutex<Connection>, root: &Roots, id: u64, now_ms: u64) -> Result<Result<(), Kept>, String> {
    let rows = {
        let c = db.lock().unwrap_or_else(|e| e.into_inner());
        let mut k = clip(&c, id)?;
        clips::decorate(&c, "", now_ms, k.as_mut_slice())?;
        match k {
            None => return Ok(Ok(())),
            Some(k) if k.open => return Ok(Err(Kept::Open)),
            Some(k) if k.locked => return Ok(Err(Kept::Locked)),
            Some(_) => files::clip_rows(&c, id)?,
        }
    };
    files::delete_files(db, root, &rows, now_ms)?;
    let c = db.lock().unwrap_or_else(|e| e.into_inner());
    match files::left_of(&c, &rows, now_ms)? {
        (0, 0) => {}
        (0, _) => return Ok(Err(Kept::Failed)),
        // locked meanwhile
        _ => return Ok(Err(Kept::Locked)),
    }
    c.execute("DELETE FROM event WHERE id = ?1 AND NOT EXISTS (SELECT 1 FROM recording WHERE event_id = ?1)", [id as i64]).map_err(|e| e.to_string())?;
    Ok(Ok(()))
}

/// `DELETE events/{id}`.
async fn delete_clip(State(ctx): State<Ctx>, h: HeaderMap, Path(id): Path<u64>) -> Result<StatusCode, Fail> {
    let user = user_of(&h)?;
    let k = with_db(&ctx, move |c| clip(c, id)).await?.ok_or_else(|| not_found("clip"))?;
    if !rights_on(&ctx, &user, k.camera_id).map_err(|_| not_found("clip"))?.manage {
        return Err(forbidden("deleting recordings"));
    }
    let root = ctx.pipeline.storage.ready_roots();
    if root.is_empty() {
        return Err(Fail(StatusCode::CONFLICT, error_codes::CONFLICT, "no recordings folder".into()));
    }
    let db = ctx.db.clone();
    let now = now_ms();
    let r = tokio::task::spawn_blocking(move || delete_clip_now(&db, &root, id, now)).await.map_err(|e| e.to_string()).and_then(|r| r).map_err(|e| {
        tracing::warn!("clip {id}: {e}");
        Fail(StatusCode::INTERNAL_SERVER_ERROR, error_codes::INTERNAL, "the clip could not be deleted".into())
    })?;
    match r {
        Err(Kept::Open) => return Err(Fail(StatusCode::CONFLICT, error_codes::CONFLICT, "the clip is still recording".into())),
        Err(Kept::Locked) => return Err(Fail(StatusCode::CONFLICT, error_codes::CONFLICT, "the clip is locked".into())),
        Err(Kept::Failed) => return Err(not_removed(format!("clip {id}: its files could not be deleted"))),
        Ok(()) => {}
    }
    let who = user.clone();
    with_db(&ctx, move |c| audit::record(c, now, &who, AuditAction::Delete, Some(k.camera_id), Some(k.start_ms), k.end_ms, &format!("clip {id}"))).await?;
    tracing::info!("clip {id} deleted by {user}");
    // a camera stopped at its own limit may record again
    let rec = ctx.pipeline.recorder.clone();
    tokio::task::spawn_blocking(move || rec.recheck(k.camera_id));
    Ok(StatusCode::NO_CONTENT)
}

/// The byte ranges of `files` that make one MP4: `(path, from, to)`.
fn plan_download(roots: &Roots, files: &[(u64, String)]) -> Result<Vec<(PathBuf, u64, u64)>, String> {
    let mut out = Vec::new();
    let mut first_init: Option<Vec<u8>> = None;
    for (folder, f) in files {
        // a folder not known any more (removed while it held this clip): its files are gone
        let Some(p) = roots.path_of(*folder, f) else { continue };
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

/// The ranges of [`plan_download`] read one after the other.
struct Ranges {
    left: std::vec::IntoIter<(PathBuf, u64, u64)>,
    cur: Option<std::io::Take<std::fs::File>>,
}

impl Ranges {
    fn new(plan: Vec<(PathBuf, u64, u64)>) -> Self {
        Self { left: plan.into_iter(), cur: None }
    }
}

impl Read for Ranges {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        loop {
            if let Some(f) = &mut self.cur {
                let n = f.read(buf)?;
                if n > 0 || buf.is_empty() {
                    return Ok(n);
                }
                if f.limit() > 0 {
                    // the length is announced: a file cut meanwhile breaks the download off
                    return Err(std::io::ErrorKind::UnexpectedEof.into());
                }
            }
            let Some((p, from, to)) = self.left.next() else { return Ok(0) };
            let mut f = std::fs::File::open(&p)?;
            f.seek(SeekFrom::Start(from))?;
            self.cur = Some(f.take(to - from));
        }
    }
}

/// The `Content-Disposition` of a download named `name` (RFC 6266): `filename` with every
/// character outside printable ASCII (and `"`, `\\`) as `_`, for old clients, and the exact
/// name in `filename*=UTF-8''…` (a header value must be ASCII: a camera named `Ingresso è`
/// would otherwise lose its file name).
pub fn attachment(name: &str) -> String {
    let ascii: String = name.chars().map(|c| if (c.is_ascii_graphic() && c != '"' && c != '\\') || c == ' ' { c } else { '_' }).collect();
    let encoded: String = name
        .bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => (b as char).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect();
    format!("attachment; filename=\"{ascii}\"; filename*=UTF-8''{encoded}")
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
    let root = crate::playback::root(&ctx)?;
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
    let (who, cam, from, to) = (user.clone(), c.camera_id, c.start_ms, c.end_ms);
    with_db(&ctx, move |db| audit::record(db, now_ms(), &who, AuditAction::Download, Some(cam), Some(from), to, &format!("clip {id}"))).await?;
    let total: u64 = plan.iter().map(|(_, a, b)| b - a).sum();
    let name = download_name(&c.camera, c.start_ms);
    let mut r = Response::new(crate::playback::plan::body(Ranges::new(plan), ctx.activity.clone()));
    let hd = r.headers_mut();
    hd.insert(header::CONTENT_TYPE, HeaderValue::from_static("video/mp4"));
    hd.insert(header::CONTENT_LENGTH, HeaderValue::from(total));
    hd.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    if let Ok(v) = HeaderValue::from_str(&attachment(&name)) {
        hd.insert(header::CONTENT_DISPOSITION, v);
    }
    Ok(r)
}

/// `GET cameras/{id}/record`.
async fn manual_get(State(ctx): State<Ctx>, h: HeaderMap, Path(id): Path<u64>) -> Result<Json<ManualState>, Fail> {
    let user = user_of(&h)?;
    rights_on(&ctx, &user, id)?;
    let who = user.clone();
    let recent = with_db(&ctx, move |c| recent_choices(c, &who, id)).await?;
    Ok(Json(ManualState { camera_id: id, manual: ctx.pipeline.recorder.now(id).manual, recent }))
}

/// A choice worth remembering: the values the list can offer again.
fn valid_choice(c: &ManualChoice) -> bool {
    match *c {
        ManualChoice::For { duration_s } => (1..=MANUAL_MAX_S).contains(&duration_s),
        ManualChoice::Until { minute } => minute < 24 * 60,
        ManualChoice::Open => true,
    }
}

/// Counts one use of `choice` by `user` on camera `id` (V3 smart list).
pub fn remember_choice(c: &Connection, user: &str, id: u64, choice: &ManualChoice, now: u64) -> Result<(), String> {
    let json = serde_json::to_string(choice).map_err(|e| e.to_string())?;
    c.execute(
        "INSERT INTO manual_use (user, camera_id, choice, uses, last_ms) VALUES (?1, ?2, ?3, 1, ?4)
         ON CONFLICT (user, camera_id, choice) DO UPDATE SET uses = uses + 1, last_ms = excluded.last_ms",
        rusqlite::params![user, id as i64, json, now as i64],
    )
    .map(|_| ())
    .map_err(|e| e.to_string())
}

/// `user`'s most used choices on camera `id`, most used first (ties: the latest first).
pub fn recent_choices(c: &Connection, user: &str, id: u64) -> Result<Vec<ManualChoice>, String> {
    let mut st = c
        .prepare_cached("SELECT choice FROM manual_use WHERE user = ?1 AND camera_id = ?2 ORDER BY uses DESC, last_ms DESC LIMIT ?3")
        .map_err(|e| e.to_string())?;
    let rows = st
        .query_map(rusqlite::params![user, id as i64, MANUAL_RECENT_MAX as i64], |r| r.get::<_, String>(0))
        .map_err(|e| e.to_string())?;
    let mut out = Vec::new();
    for r in rows {
        if let Ok(ch) = serde_json::from_str::<ManualChoice>(&r.map_err(|e| e.to_string())?) {
            out.push(ch);
        }
    }
    Ok(out)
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
    // the smart list (V3): the disk is awake anyway, a recording starts
    if let Some(ch) = body.choice.filter(valid_choice) {
        let who = user.clone();
        if let Err(e) = with_db(&ctx, move |c| remember_choice(c, &who, id, &ch, now_ms())).await {
            tracing::debug!("camera {id}: choice not remembered: {}", e.2);
        }
    }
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

/// `GET storage`: every recordings folder with its space, limits and cameras.
async fn storage(State(ctx): State<Ctx>, h: HeaderMap) -> Result<Json<StorageStatus>, Fail> {
    let user = user_of(&h)?;
    let admin = rights::is_admin(&ctx.access, &user);
    let s = &ctx.pipeline.storage;
    // per folder: recorded and locked bytes (one grouped query), which cameras record there
    let sums: Vec<(u64, u64, u64)> = with_db(&ctx, |c| {
        let mut st = c
            .prepare("SELECT folder_id, ifnull(sum(bytes), 0), ifnull(sum(CASE WHEN locked != 0 THEN bytes ELSE 0 END), 0) FROM recording GROUP BY folder_id")
            .map_err(|e| e.to_string())?;
        let rows = st.query_map([], |r| Ok((r.get::<_, i64>(0)? as u64, r.get::<_, i64>(1)? as u64, r.get::<_, i64>(2)? as u64))).map_err(|e| e.to_string())?;
        rows.collect::<Result<Vec<_>, _>>().map_err(|e| e.to_string())
    })
    .await?;
    let cams: Vec<(u64, u64)> = ctx.registry.list().into_iter().map(|e| (e.camera.id, e.camera.effective.folder_id)).collect();
    let folders: Vec<FolderStatus> = s
        .folders()
        .into_iter()
        .map(|f| {
            let check = f.check();
            let (total_bytes, free_bytes) = crate::storage::space(&f.path).unwrap_or((0, 0));
            let (recorded_bytes, locked_bytes) = sums.iter().find(|x| x.0 == f.id).map_or((0, 0), |x| (x.1, x.2));
            let cameras = cams.iter().filter(|(_, fid)| s.resolve(*fid).is_some_and(|r| r.id == f.id)).map(|(id, _)| *id).collect();
            FolderStatus {
                id: f.id,
                volume: f.volume.clone(),
                path: if admin { f.path.display().to_string() } else { String::new() },
                ready: check.is_ok(),
                error: check.err().map(|e| if admin { e } else { "recordings cannot be written".into() }),
                total_bytes,
                free_bytes,
                recorded_bytes,
                locked_bytes,
                margin: f.margin,
                need_free_bytes: ctx.pipeline.recorder.folder_need(f.id, total_bytes),
                cap_bytes: f.cap_bytes,
                cameras,
                rotated_ms: ctx.pipeline.recorder.folder_rotated_ms(f.id),
            }
        })
        .collect();
    let check = s.check();
    let (total_bytes, free_bytes) = folders.first().map_or((0, 0), |f| (f.total_bytes, f.free_bytes));
    Ok(Json(StorageStatus {
        ready: check.is_ok(),
        path: if admin { s.root().map(|p| p.display().to_string()).unwrap_or_default() } else { String::new() },
        volume: s.volume(),
        total_bytes,
        free_bytes,
        recorded_bytes: sums.iter().map(|x| x.1).sum(),
        guard_since_ms: ctx.pipeline.recorder.guard_since_ms(),
        error: check.err().map(|e| if admin { e } else { "recordings cannot be written".into() }),
        folders,
        cleanup_ms: ctx.pipeline.recorder.cleanup_ms(),
    }))
}

/// `DELETE storage/folders/{id}/recordings` (administrators): every unlocked, closed
/// recording of the folder goes (before rynasd removes the folder). 409 when locked or open
/// ones are left, 500 when files could not be removed (their count is in the message).
async fn delete_folder_recordings(State(ctx): State<Ctx>, h: HeaderMap, Path(id): Path<u64>) -> Result<StatusCode, Fail> {
    let user = user_of(&h)?;
    if !rights::is_admin(&ctx.access, &user) {
        return Err(forbidden("deleting a recordings folder's recordings"));
    }
    if ctx.pipeline.storage.folder(id).is_none() {
        return Err(not_found("recordings folder"));
    }
    let rec = ctx.pipeline.recorder.clone();
    let (n, held, failed) = tokio::task::spawn_blocking(move || rec.delete_folder_recordings(id))
        .await
        .map_err(|e| e.to_string())
        .and_then(|r| r)
        .map_err(|e| Fail(StatusCode::CONFLICT, error_codes::CONFLICT, e))?;
    let who = user.clone();
    with_db(&ctx, move |db| audit::record(db, now_ms(), &who, AuditAction::Delete, None, None, None, &format!("recordings folder {id}: {n} files"))).await?;
    tracing::info!("recordings folder {id}: {n} files deleted by {user}");
    // removed cameras left without recordings go
    let rec = ctx.pipeline.recorder.clone();
    let _ = tokio::task::spawn_blocking(move || rec.cleanup()).await;
    crate::camera::refresh_removed(&ctx).await;
    if failed > 0 {
        return Err(not_removed(format!("recordings folder {id}: {failed} files could not be deleted ({held} more are locked or still being written)")));
    }
    if held > 0 {
        return Err(Fail(StatusCode::CONFLICT, error_codes::CONFLICT, format!("{held} recordings are locked or still being written: unlock them or wait, then try again")));
    }
    Ok(StatusCode::NO_CONTENT)
}

pub(crate) fn routes() -> Router<Ctx> {
    Router::new()
        .route(&path("events"), get(list))
        .route(&path("events/{id}"), get(get_one).delete(delete_clip))
        .route(&path("events/{id}/clip.mp4"), get(download))
        .route(&path("cameras/{id}/record"), get(manual_get).post(manual_start).put(manual_set).delete(manual_stop))
        .route(&path("storage"), get(storage))
        .route(&path("storage/folders/{id}/recordings"), axum::routing::delete(delete_folder_recordings))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manual_durations_are_checked() {
        let now = 1_000_000;
        assert_eq!(manual_until(&ManualRecordInput::default(), now), Ok(None));
        assert_eq!(manual_until(&ManualRecordInput { duration_s: Some(60), until_ms: None, choice: None }, now), Ok(Some(now + 60_000)));
        assert!(manual_until(&ManualRecordInput { duration_s: Some(0), until_ms: None, choice: None }, now).is_err());
        assert!(manual_until(&ManualRecordInput { duration_s: Some(MANUAL_MAX_S + 1), until_ms: None, choice: None }, now).is_err());
        assert!(manual_until(&ManualRecordInput { duration_s: Some(1), until_ms: Some(now + 5), choice: None }, now).is_err());
        assert!(manual_until(&ManualRecordInput { duration_s: None, until_ms: Some(now), choice: None }, now).is_err());
        assert_eq!(manual_until(&ManualRecordInput { duration_s: None, until_ms: Some(now + 5), choice: None }, now), Ok(Some(now + 5)));
    }

    #[test]
    fn the_smart_list_puts_the_most_used_choices_first() {
        let d = tempfile::tempdir().unwrap();
        let c = crate::db::open(&d.path().join(crate::db::FILE)).unwrap();
        c.execute_batch("INSERT INTO camera (id, name, host) VALUES (1, 'A', 'h'), (2, 'B', 'h');").unwrap();
        let hour = ManualChoice::For { duration_s: 3600 };
        let seven = ManualChoice::Until { minute: 7 * 60 };
        for (ch, t) in [(hour, 1), (seven, 2), (hour, 3), (ManualChoice::Open, 4), (ManualChoice::For { duration_s: 60 }, 5)] {
            remember_choice(&c, "ann", 1, &ch, t).unwrap();
        }
        remember_choice(&c, "bob", 1, &seven, 9).unwrap();
        remember_choice(&c, "ann", 2, &seven, 9).unwrap();
        // hour twice; then the latest of the single uses
        assert_eq!(recent_choices(&c, "ann", 1).unwrap(), [hour, ManualChoice::For { duration_s: 60 }, ManualChoice::Open]);
        assert_eq!(recent_choices(&c, "bob", 1).unwrap(), [seven]);
        assert!(recent_choices(&c, "eve", 1).unwrap().is_empty());
        c.execute("DELETE FROM camera WHERE id = 1", []).unwrap();
        assert!(recent_choices(&c, "ann", 1).unwrap().is_empty(), "gone with the camera");
        assert!(valid_choice(&seven) && !valid_choice(&ManualChoice::Until { minute: 1440 }) && !valid_choice(&ManualChoice::For { duration_s: 0 }));
        assert_eq!(serde_json::to_string(&seven).unwrap(), r#"{"kind":"until","minute":420}"#);
    }

    #[test]
    fn download_names_are_safe() {
        assert_eq!(download_name("Front door", 0), "Front_door_1970-01-01_00-00-00Z.mp4");
        assert_eq!(download_name("../x", 1_765_791_045_000), "___x_2025-12-15_09-30-45Z.mp4");
        assert_eq!(download_name("", 951_782_400_000), "camera_2000-02-29_00-00-00Z.mp4");
        // a non-ASCII camera name: an ASCII fallback and the exact name, a valid header value
        let name = download_name("Ingresso è", 0);
        assert_eq!(name, "Ingresso_è_1970-01-01_00-00-00Z.mp4");
        let cd = attachment(&name);
        assert_eq!(cd, "attachment; filename=\"Ingresso___1970-01-01_00-00-00Z.mp4\"; filename*=UTF-8''Ingresso_%C3%A8_1970-01-01_00-00-00Z.mp4");
        assert!(HeaderValue::from_str(&cd).is_ok());
        assert_eq!(attachment("a \"b\".zip"), "attachment; filename=\"a _b_.zip\"; filename*=UTF-8''a%20%22b%22.zip");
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
        let none = rynas_api_types::surveillance::ClipFilter::default();
        let sel = clips::Sel { cameras: &[1, 2], filter: &none, user: "ann", now_ms: 10_000 };
        let all = clips::list(&c, &sel, clips::Page::default(), 10).unwrap();
        assert_eq!(all.iter().map(|c| c.id).collect::<Vec<_>>(), [12, 11, 10]);
        let a = &all[2];
        assert_eq!((a.cause, a.kind, a.kinds.clone(), a.events, a.bytes, a.files, a.open), (ClipCause::Event, EventKind::Motion, vec![EventKind::Motion, EventKind::Pir], 3, 150, 2, false));
        assert!(all[1].open && all[1].cause == ClipCause::Manual);
        // V2's `before` is a bound on the start
        let one = clips::Sel { cameras: &[1], ..sel.clone() };
        assert_eq!(clips::list(&c, &one, clips::Page { to_ms: Some(2000), ..clips::Page::default() }, 10).unwrap().iter().map(|c| c.id).collect::<Vec<_>>(), [10]);
        assert!(clips::list(&c, &clips::Sel { cameras: &[], ..sel.clone() }, clips::Page::default(), 10).unwrap().is_empty());
        assert_eq!(clip_files(&c, 10).unwrap(), [(1, "a/1.mp4".to_string()), (1, "a/2.mp4".to_string())]);
        assert_eq!(clip(&c, 12).unwrap().unwrap().start_ms, 2000);
        assert!(clip(&c, 99).unwrap().is_none());
    }

    #[test]
    fn a_clip_is_deleted_unless_open_or_locked() {
        let d = tempfile::tempdir().unwrap();
        let db = std::sync::Mutex::new(crate::db::open(&d.path().join(crate::db::FILE)).unwrap());
        let root = d.path().join("rec");
        {
            let c = db.lock().unwrap();
            c.execute_batch(
                "INSERT INTO camera (id, name, host) VALUES (1, 'A', 'h');
                 INSERT INTO event (id, camera_id, kind, source, start_ms, cause, rec_start_ms, rec_end_ms) VALUES
                   (10, 1, 'motion', 'x', 1000, 'event', 1000, 3000), (11, 1, 'motion', 'x', 5000, 'event', 5000, NULL),
                   (12, 1, 'motion', 'x', 7000, 'event', 7000, 8000);
                 INSERT INTO recording (camera_id, file, start_90k, end_90k, bytes, event_id, open) VALUES
                   (1, '1/a.mp4', 90000, 180000, 1, 10, 0), (1, '1/b.mp4', 180000, 270000, 1, 10, 0),
                   (1, '1/c.mp4', 450000, 450000, 1, 11, 1), (1, '1/d.mp4', 630000, 720000, 1, 12, 0);
                 INSERT INTO lock (camera_ids, from_ms, to_ms, by_user) VALUES ('[1]', 7500, 7600, 'a');",
            )
            .unwrap();
            std::fs::create_dir_all(root.join("1")).unwrap();
            for f in ["a", "b", "c", "d"] {
                std::fs::write(root.join(format!("1/{f}.mp4")), b"x").unwrap();
            }
        }
        assert_eq!(delete_clip_now(&db, &Roots::from(&root), 11, 10_000).unwrap(), Err(Kept::Open));
        assert_eq!(delete_clip_now(&db, &Roots::from(&root), 12, 10_000).unwrap(), Err(Kept::Locked));
        assert_eq!(delete_clip_now(&db, &Roots::from(&root), 10, 10_000).unwrap(), Ok(()));
        assert!(!root.join("1/a.mp4").exists() && !root.join("1/b.mp4").exists());
        assert!(root.join("1/c.mp4").exists() && root.join("1/d.mp4").exists());
        {
            let c = db.lock().unwrap();
            assert!(clip(&c, 10).unwrap().is_none() && clip(&c, 12).unwrap().is_some());
            c.execute("DELETE FROM lock", []).unwrap();
        }
        // a file that cannot be removed (a folder in its place) is not a locked one
        std::fs::remove_file(root.join("1/d.mp4")).unwrap();
        std::fs::create_dir(root.join("1/d.mp4")).unwrap();
        assert_eq!(delete_clip_now(&db, &Roots::from(&root), 12, 10_000).unwrap(), Err(Kept::Failed));
        // neither is one whose folder cannot be written now
        assert_eq!(delete_clip_now(&db, &Roots::default(), 12, 10_000).unwrap(), Err(Kept::Failed));
        assert!(clip(&db.lock().unwrap(), 12).unwrap().is_some());
    }

    #[test]
    fn a_download_reads_its_ranges_in_order() {
        let d = tempfile::tempdir().unwrap();
        let (a, b) = (d.path().join("a"), d.path().join("b"));
        std::fs::write(&a, b"0123456789").unwrap();
        std::fs::write(&b, b"abcdef").unwrap();
        let read = |plan: Vec<(PathBuf, u64, u64)>| {
            let mut out = Vec::new();
            Ranges::new(plan).read_to_end(&mut out).map(|_| out)
        };
        assert_eq!(read(vec![(a.clone(), 0, 10), (b.clone(), 2, 5)]).unwrap(), b"0123456789cde");
        assert!(read(vec![(b, 0, 9), (a, 0, 1)]).is_err(), "cut after it was planned");
        assert!(read(vec![(d.path().join("gone"), 0, 1)]).is_err());
    }
}
