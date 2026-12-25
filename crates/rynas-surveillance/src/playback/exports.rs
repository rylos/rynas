//! Exports (package P step 7): `export` rows of the index (nothing copied), each camera's
//! file streamed from the recordings when downloaded (a [`Plan`], as `view.mp4`), or all of
//! them in one zip (stored, streamed through a pipe with `rynas_zip`). Right `export` on
//! each camera; an export is seen and deleted by its author or an administrator (others:
//! 404). Audit `export` at creation, `download` at each download. Ids are numbers and file
//! paths come from the index only.

use std::io::{self, Write};
use std::sync::Arc;

use axum::body::Body;
use axum::extract::{Path as UrlPath, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::Response;
use axum::routing::get;
use axum::{Json, Router};
use rusqlite::{Connection, OptionalExtension, params};
use rynas_api_types::surveillance::{AuditAction, ExportFile, ExportInfo, ExportInput, ExportList};

use super::plan::{self, Plan, PlanReader};
use super::view::{RANGE_MAX_MS, plan_for, plan_of, serve_plan, summary_of};
use crate::camera::rights;
use crate::drivers::now_ms;
use crate::server::{Ctx, Fail, user_of, with_db};

/// Cameras of one export at most, note length, exports listed.
const CAMERAS_MAX: usize = 32;
const NOTE_MAX: usize = 500;
const LIST_MAX: u32 = 50;

/// Zips sent at once: each has a thread of its own, and the service's `TasksMax` is also for the
/// recordings' threads. The next ones wait for their turn.
static ZIPS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(8);

pub(crate) fn routes() -> Router<Ctx> {
    Router::new()
        .route(&crate::api::path("exports"), get(list).post(create))
        .route(&crate::api::path("exports/{id}"), get(get_one).delete(delete))
        .route(&crate::api::path("exports/{id}/{file}"), get(download))
}

/// An `export` row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    pub id: u64,
    pub by_user: String,
    pub created_ms: u64,
    pub cameras: Vec<u64>,
    pub from_ms: u64,
    pub to_ms: u64,
    pub merge: bool,
    pub note: String,
}

/// The input checked: cameras deduplicated.
pub fn check(i: &ExportInput) -> Result<Vec<u64>, String> {
    let mut cams = i.cameras.clone();
    cams.sort_unstable();
    cams.dedup();
    if cams.is_empty() || cams.len() > CAMERAS_MAX {
        return Err(format!("give 1 to {CAMERAS_MAX} cameras"));
    }
    if i.to_ms <= i.from_ms || i.to_ms - i.from_ms > RANGE_MAX_MS {
        return Err("to_ms must be after from_ms, at most 7 days later".into());
    }
    if i.note.chars().count() > NOTE_MAX {
        return Err(format!("the note is longer than {NOTE_MAX} characters"));
    }
    Ok(cams)
}

pub fn insert(c: &Connection, user: &str, now: u64, cams: &[u64], i: &ExportInput) -> Result<u64, String> {
    let ids = serde_json::to_string(cams).map_err(|e| e.to_string())?;
    c.execute(
        "INSERT INTO export (by_user, created_ms, camera_ids, from_ms, to_ms, merge, note) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![user, now as i64, ids, i.from_ms as i64, i.to_ms as i64, i.merge, i.note],
    )
    .map_err(|e| e.to_string())?;
    Ok(c.last_insert_rowid() as u64)
}

const COLS: &str = "id, by_user, created_ms, camera_ids, from_ms, to_ms, merge, note";

fn row_of(r: &rusqlite::Row<'_>) -> rusqlite::Result<Row> {
    let ids: String = r.get(3)?;
    Ok(Row {
        id: r.get::<_, i64>(0)? as u64,
        by_user: r.get(1)?,
        created_ms: r.get::<_, i64>(2)? as u64,
        cameras: serde_json::from_str(&ids).unwrap_or_default(),
        from_ms: r.get::<_, i64>(4)? as u64,
        to_ms: r.get::<_, i64>(5)? as u64,
        merge: r.get::<_, i64>(6)? != 0,
        note: r.get(7)?,
    })
}

/// One export, when `user` may see it (its author; `None` for `user`: anyone's).
pub fn get_row(c: &Connection, id: u64, user: Option<&str>) -> Result<Option<Row>, String> {
    c.query_row(&format!("SELECT {COLS} FROM export WHERE id = ?1 AND (?2 IS NULL OR by_user = ?2)"), params![id as i64, user], row_of)
        .optional()
        .map_err(|e| e.to_string())
}

/// The newest exports (of `user`, or all).
pub fn list_rows(c: &Connection, user: Option<&str>, limit: u32) -> Result<Vec<Row>, String> {
    let mut st = c.prepare(&format!("SELECT {COLS} FROM export WHERE ?1 IS NULL OR by_user = ?1 ORDER BY id DESC LIMIT ?2")).map_err(|e| e.to_string())?;
    let rows = st.query_map(params![user, i64::from(limit)], row_of).map_err(|e| e.to_string())?;
    rows.collect::<Result<Vec<_>, _>>().map_err(|e| e.to_string())
}

fn admin(ctx: &Ctx, user: &str) -> bool {
    rights::is_admin(&ctx.access, user)
}

/// The export `id` as `user` sees it (404 otherwise).
async fn visible(ctx: &Ctx, user: &str, id: u64) -> Result<Row, Fail> {
    let who = (!admin(ctx, user)).then(|| user.to_string());
    with_db(ctx, move |c| get_row(c, id, who.as_deref())).await?.ok_or_else(|| super::not_found("export"))
}

/// A camera's name (a deleted camera: `camera <id>`).
fn camera_name(ctx: &Ctx, id: u64) -> String {
    ctx.registry.get(id).map(|e| e.camera.name).or_else(|| ctx.registry.removed(id)).unwrap_or_else(|| format!("camera {id}"))
}

/// The files of an export (bytes from the plans' summaries: [`summary_of`]) as `user` sees
/// it: only cameras the user may still export (an administrator: every camera), so an export
/// never names a camera the user may not see (rights taken away after it was made).
async fn info(ctx: &Ctx, user: &str, r: &Row) -> Result<ExportInfo, Fail> {
    let all = admin(ctx, user);
    let mut files = Vec::new();
    for &cam in &r.cameras {
        if !all && super::may_export(ctx, user, cam).is_err() {
            continue;
        }
        let name = camera_name(ctx, cam);
        let plan = if ctx.registry.playable(cam) {
            // one camera's unreadable file must not hide every other export of the list
            // (logged where it failed)
            summary_of(ctx, cam, r.from_ms, r.to_ms).await.unwrap_or_default()
        } else {
            None
        };
        files.push(ExportFile {
            camera_id: cam,
            name: crate::api::recordings::download_name(&name, plan.as_ref().map_or(r.from_ms, |p| p.start_ms)),
            camera: name,
            path: format!("exports/{}/{cam}.mp4", r.id),
            bytes: plan.as_ref().map_or(0, |p| p.total),
            start_ms: plan.as_ref().map_or(0, |p| p.start_ms),
            end_ms: plan.as_ref().map_or(0, |p| p.end_ms),
        });
    }
    Ok(ExportInfo {
        id: r.id,
        by_user: r.by_user.clone(),
        created_ms: r.created_ms,
        from_ms: r.from_ms,
        to_ms: r.to_ms,
        merge: r.merge,
        note: r.note.clone(),
        files,
        zip: r.merge.then(|| format!("exports/{}/export.zip", r.id)),
    })
}

/// `GET exports`.
async fn list(State(ctx): State<Ctx>, h: HeaderMap) -> Result<Json<ExportList>, Fail> {
    let user = user_of(&h)?;
    let who = (!admin(&ctx, &user)).then(|| user.clone());
    let rows = with_db(&ctx, move |c| list_rows(c, who.as_deref(), LIST_MAX)).await?;
    let mut exports = Vec::with_capacity(rows.len());
    for r in &rows {
        exports.push(info(&ctx, &user, r).await?);
    }
    Ok(Json(ExportList { exports }))
}

/// `POST exports`.
async fn create(State(ctx): State<Ctx>, h: HeaderMap, Json(body): Json<ExportInput>) -> Result<Json<ExportInfo>, Fail> {
    let user = user_of(&h)?;
    let cams = check(&body).map_err(|m| super::bad_request(&m))?;
    for &c in &cams {
        super::may_export(&ctx, &user, c)?;
    }
    let (who, cs, input) = (user.clone(), cams.clone(), body.clone());
    let id = with_db(&ctx, move |c| insert(c, &who, now_ms(), &cs, &input)).await?;
    for &c in &cams {
        super::audit(&ctx, &user, AuditAction::Export, Some(c), Some(body.from_ms), Some(body.to_ms), format!("export {id}"));
    }
    let row = visible(&ctx, &user, id).await?;
    Ok(Json(info(&ctx, &user, &row).await?))
}

/// `GET exports/{id}`.
async fn get_one(State(ctx): State<Ctx>, h: HeaderMap, UrlPath(id): UrlPath<u64>) -> Result<Json<ExportInfo>, Fail> {
    let user = user_of(&h)?;
    let row = visible(&ctx, &user, id).await?;
    Ok(Json(info(&ctx, &user, &row).await?))
}

/// `DELETE exports/{id}`.
async fn delete(State(ctx): State<Ctx>, h: HeaderMap, UrlPath(id): UrlPath<u64>) -> Result<StatusCode, Fail> {
    let user = user_of(&h)?;
    visible(&ctx, &user, id).await?;
    with_db(&ctx, move |c| c.execute("DELETE FROM export WHERE id = ?1", [id as i64]).map(|_| ()).map_err(|e| e.to_string())).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Unique entry names (a camera id before a name met twice).
fn entry_names(files: &[(u64, String)]) -> Vec<String> {
    files
        .iter()
        .map(|(id, n)| if files.iter().filter(|(_, m)| m == n).count() > 1 { format!("{id}_{n}") } else { n.clone() })
        .collect()
}

/// Writes the zip of `entries` (stored) to `out`.
pub fn write_zip<W: Write>(entries: Vec<(String, Arc<Plan>)>, mtime_s: i64, out: W) -> io::Result<W> {
    let mut z = rynas_zip::ZipWriter::new(out);
    for (name, p) in entries {
        let total = p.total;
        let mut r = PlanReader::new(p, 0, total.saturating_sub(1));
        z.add_file(&name, mtime_s, 0o644, &mut r, rynas_zip::Level::Store, &mut |_| Ok(()))?;
    }
    z.finish()
}

/// A `Write` that hands chunks to the response's stream.
struct Pipe {
    tx: tokio::sync::mpsc::Sender<Result<Vec<u8>, io::Error>>,
    buf: Vec<u8>,
}

impl Write for Pipe {
    fn write(&mut self, b: &[u8]) -> io::Result<usize> {
        self.buf.extend_from_slice(b);
        if self.buf.len() >= plan::CHUNK {
            self.flush()?;
        }
        Ok(b.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        if self.buf.is_empty() {
            return Ok(());
        }
        let chunk = std::mem::replace(&mut self.buf, Vec::with_capacity(plan::CHUNK));
        self.tx.blocking_send(Ok(chunk)).map_err(|_| io::Error::from(io::ErrorKind::BrokenPipe))
    }
}

/// `GET exports/{id}/{camera}.mp4` and `exports/{id}/export.zip`.
async fn download(State(ctx): State<Ctx>, h: HeaderMap, UrlPath((id, file)): UrlPath<(u64, String)>) -> Result<Response, Fail> {
    let user = user_of(&h)?;
    let row = visible(&ctx, &user, id).await?;
    if file == "export.zip" {
        let mut entries = Vec::new();
        let mut names = Vec::new();
        for &cam in &row.cameras {
            let c = super::may_export(&ctx, &user, cam)?;
            if let (_, Some(p)) = plan_of(&ctx, cam, row.from_ms, row.to_ms).await? {
                names.push((cam, crate::api::recordings::download_name(&c.name, p.start_ms)));
                entries.push(p);
            }
        }
        if entries.is_empty() {
            return Err(super::not_found("footage in this export"));
        }
        for &cam in &row.cameras {
            super::audit(&ctx, &user, AuditAction::Download, Some(cam), Some(row.from_ms), Some(row.to_ms), format!("export {id} zip"));
        }
        let entries: Vec<(String, Arc<Plan>)> = entry_names(&names).into_iter().zip(entries).collect();
        let slot = ZIPS.acquire().await.map_err(|e| super::internal("the zip", e.to_string()))?;
        let (tx, rx) = tokio::sync::mpsc::channel::<Result<Vec<u8>, io::Error>>(4);
        let busy = plan::Busy::new(ctx.activity.clone());
        let mtime = (row.created_ms / 1000) as i64;
        // a thread of its own: it waits for its client, and the few blocking threads are for
        // the index queries of everybody
        let zip = move || {
            let (_busy, _slot) = (busy, slot);
            let pipe = Pipe { tx: tx.clone(), buf: Vec::with_capacity(plan::CHUNK) };
            match write_zip(entries, mtime, pipe) {
                Ok(mut p) => {
                    let _ = p.flush();
                }
                Err(e) if e.kind() == io::ErrorKind::BrokenPipe => {}
                Err(e) => {
                    let _ = tx.blocking_send(Err(e));
                }
            }
        };
        std::thread::Builder::new().name("surv-zip".into()).spawn(zip).map_err(|e| super::internal("the zip", e.to_string()))?;
        let mut r = Response::new(Body::from_stream(futures_util::stream::unfold(rx, |mut rx| async move { rx.recv().await.map(|i| (i, rx)) })));
        let hd = r.headers_mut();
        hd.insert(header::CONTENT_TYPE, HeaderValue::from_static("application/zip"));
        hd.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
        if let Ok(v) = HeaderValue::from_str(&crate::api::recordings::attachment(&format!("export_{id}.zip"))) {
            hd.insert(header::CONTENT_DISPOSITION, v);
        }
        return Ok(r);
    }
    let cam: u64 = file.strip_suffix(".mp4").and_then(|n| n.parse().ok()).ok_or_else(|| super::not_found("export file"))?;
    if !row.cameras.contains(&cam) {
        return Err(super::not_found("export file"));
    }
    let c = super::may_export(&ctx, &user, cam)?;
    let plan = plan_for(&ctx, &h, cam, row.from_ms, row.to_ms).await?.1.ok_or_else(|| super::not_found("footage in this export"))?;
    // a range request after the first is the same download going on
    if h.get(header::RANGE).is_none() {
        super::audit(&ctx, &user, AuditAction::Download, Some(cam), Some(row.from_ms), Some(row.to_ms), format!("export {id}"));
    }
    let name = crate::api::recordings::download_name(&c.name, plan.start_ms);
    Ok(serve_plan(&ctx, &h, plan, Some(&name)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::playback::fixture::{Fx, T0};
    use crate::playback::footage;
    use std::io::Read;

    fn u16le(b: &[u8], at: usize) -> usize {
        u16::from_le_bytes([b[at], b[at + 1]]) as usize
    }

    fn u32le(b: &[u8], at: usize) -> u64 {
        u64::from(u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]]))
    }

    #[test]
    fn exports_are_checked_kept_and_zipped() {
        let fx = Fx::new();
        let ok = ExportInput { cameras: vec![2, 1, 2], from_ms: T0, to_ms: T0 + 60_000, merge: true, note: "n".into() };
        assert_eq!(check(&ok).unwrap(), [1, 2]);
        assert!(check(&ExportInput { cameras: vec![], ..ok.clone() }).is_err());
        assert!(check(&ExportInput { to_ms: T0, ..ok.clone() }).is_err());
        assert!(check(&ExportInput { to_ms: T0 + RANGE_MAX_MS + 1, ..ok.clone() }).is_err());
        assert!(check(&ExportInput { note: "x".repeat(501), ..ok.clone() }).is_err());
        {
            let c = fx.db.lock().unwrap();
            let id = insert(&c, "ann", 5, &[1, 2], &ok).unwrap();
            insert(&c, "bob", 6, &[1], &ok).unwrap();
            let r = get_row(&c, id, Some("ann")).unwrap().unwrap();
            assert_eq!((r.cameras.clone(), r.merge, r.note.as_str(), r.by_user.as_str()), (vec![1, 2], true, "n", "ann"));
            assert!(get_row(&c, id, Some("bob")).unwrap().is_none(), "another user's export");
            assert!(get_row(&c, id, None).unwrap().is_some(), "an administrator sees it");
            assert_eq!(list_rows(&c, None, 10).unwrap().len(), 2);
            assert_eq!(list_rows(&c, Some("bob"), 10).unwrap().len(), 1);
        }
        assert_eq!(entry_names(&[(1, "A.mp4".into()), (2, "A.mp4".into()), (3, "B.mp4".into())]), ["1_A.mp4", "2_A.mp4", "B.mp4"]);

        // a zip of two plans: the central directory lists them, the data are the plans' bytes
        let plan = |from: u64, to: u64| {
            let rows = footage::rows_from(&fx.db.lock().unwrap(), 1, from * 90, to * 90, 100).unwrap();
            Arc::new(plan::build(&fx.root.clone().into(), &rows, from, to, String::new()).unwrap().unwrap())
        };
        let (p1, p2) = (plan(T0, T0 + 8000), plan(T0 + 20_000, T0 + 26_000));
        let zip = write_zip(vec![("a.mp4".into(), p1.clone()), ("b.mp4".into(), p2.clone())], 1_765_791_000, Vec::new()).unwrap();
        let eocd = zip.windows(4).rposition(|w| w == [0x50, 0x4b, 0x05, 0x06]).unwrap();
        let count = u16le(&zip, eocd + 10);
        let mut at = u32le(&zip, eocd + 16) as usize;
        assert_eq!(count, 2);
        for (name, p) in [("a.mp4", &p1), ("b.mp4", &p2)] {
            assert_eq!(&zip[at..at + 4], [0x50, 0x4b, 0x01, 0x02]);
            assert_eq!(u16le(&zip, at + 10), 0, "stored");
            let size = u32le(&zip, at + 20);
            let (n, extra, comment) = (u16le(&zip, at + 28), u16le(&zip, at + 30), u16le(&zip, at + 32));
            let local = u32le(&zip, at + 42) as usize;
            assert_eq!(&zip[at + 46..at + 46 + n], name.as_bytes());
            assert_eq!(size, p.total);
            let data = local + 30 + u16le(&zip, local + 26) + u16le(&zip, local + 28);
            let mut want = Vec::new();
            PlanReader::new(p.clone(), 0, p.total - 1).read_to_end(&mut want).unwrap();
            assert_eq!(&zip[data..data + size as usize], &want[..]);
            let idx = rynas_mp4::reader::scan(&mut std::io::Cursor::new(&want)).unwrap();
            assert_eq!(idx.valid_len, p.total);
            at += 46 + n + extra + comment;
        }
    }
}
