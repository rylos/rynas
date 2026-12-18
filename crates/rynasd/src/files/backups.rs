//! The file manager's "Backups" (`/@versions`, docs/backup/plan.md "Browsing backups (File and
//! SMB)"): the NAS backup jobs, their versions and the files in them, read-only.
//!
//! `/@versions/<job>/[<YYYY-MM>/]<version>/<source>/<path…>`: a job's versions newest first
//! ([`bb::LATEST`] the newest, months when there are more than [`bb::GROUP_OVER`]), a
//! version's sources by name. Read as root by [`crate::restic_backup::browse`]; who sees what
//! is decided here:
//!
//! - administrators see every job and everything in it;
//! - another user sees a job when they can read one of its shared folders now, and an item
//!   when they could read it: the nearest folder on its way that is still on the NAS is
//!   checked as that user (the file manager's own `stat`, run as them), every folder below it
//!   down to the item by the owner, group, mode and access ACL the backup recorded
//!   ([`bb::may`]); items whose recorded permissions are missing are not shown. A folder's
//!   entries are shown when the recorded permissions let them read the entry.
//!
//! Every write is refused; a version's items come back with "Restore to…" (a folder of a
//! shared folder the user may write, task `backup.restore`), the zip of a folder only for
//! administrators.

use std::collections::HashMap;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{Method, StatusCode};
use axum::response::Response;
use rynas_api_types::backup::{BackupJob, FileBackupRestore, NodeEntry, RestoreConflict};
use rynas_api_types::backup_browse::{self as bb, BrowseVersion, Place, SourceRoot};
use rynas_api_types::error_codes;
use rynas_files::shares::Share;
use rynas_files::wire::ApiError;
use serde_json::{Value, json};

use super::{Files, Who, context, json_response, need_post, off_thread, own_body, stat_as};
use crate::ops::{Error, Res};
use crate::restic_backup::browse;

/// `/@versions`.
pub(super) const PREFIX: &str = "/@versions";
/// The first part of a text preview.
const TEXT_MAX: usize = 512 * 1024;

/// `/@versions` or a path below it.
pub(super) fn at_versions(p: &str) -> bool {
    p == PREFIX || p.strip_prefix(PREFIX).is_some_and(|r| r.starts_with('/'))
}

/// A request that names a path of the place (a query value, or the paths of a download).
pub(super) fn touches(query: &HashMap<String, String>) -> bool {
    query.values().any(|v| at_versions(v) || v.contains("\"/@versions"))
}

/// The routes of the place: what may be read, every other one refused.
const READS: &[&str] = &["list", "stat", "view", "download", "text", "thumb", "media", "space"];

pub(super) fn is_route(route: &str) -> bool {
    READS.contains(&route) || route.starts_with("backups/")
}

fn refused() -> Error {
    ApiError::read_only("backups are read-only: use Restore to… to bring items back").into()
}

fn not_found() -> Error {
    Error::new(StatusCode::NOT_FOUND, error_codes::NOT_FOUND, "not in this backup".into())
}

fn bad(m: &str) -> Error {
    Error::new(StatusCode::BAD_REQUEST, error_codes::INVALID_VALUE, m.to_string())
}

fn place_of(vpath: &str) -> Res<Place> {
    if !at_versions(vpath) {
        return Err(bad("invalid path"));
    }
    bb::parse(&vpath[PREFIX.len()..]).ok_or_else(|| bad("invalid path"))
}

// ---- who may read what (pure parts, tested)

/// The groups of a user for [`bb::may`].
fn gids(w: &Who) -> Vec<u32> {
    let mut g = w.user.groups.clone();
    g.push(w.user.gid);
    g
}

/// An entry's recorded permissions let `uid`/`gids` do `want`; nothing recorded: no.
pub(super) fn recorded_may(e: &NodeEntry, uid: u32, gids: &[u32], want: u32) -> bool {
    match (e.mode, e.uid, e.gid) {
        (Some(m), Some(o), Some(g)) => bb::may(m, o, g, e.acl.as_deref(), uid, gids, want),
        _ => false,
    }
}

/// The entries of a folder a user is shown: those the recorded permissions let them read.
pub(super) fn visible(entries: Vec<NodeEntry>, uid: u32, gids: &[u32]) -> Vec<NodeEntry> {
    entries.into_iter().filter(|e| recorded_may(e, uid, gids, bb::MAY_READ)).collect()
}

/// The shared folder of `real` among `shares` (the longest path) and its path in the file
/// manager.
pub(super) fn share_of<'a>(shares: &'a [Share], real: &str) -> Option<(&'a Share, String)> {
    let sh = shares
        .iter()
        .filter(|s| !s.path.as_os_str().is_empty() && bb::within(real, &s.path.to_string_lossy()))
        .max_by_key(|s| s.path.as_os_str().len())?;
    let base = sh.path.to_string_lossy();
    let rest = real[base.trim_end_matches('/').len()..].trim_start_matches('/');
    let v = if rest.is_empty() { format!("/{}", sh.name) } else { format!("/{}/{rest}", sh.name) };
    Some((sh, v))
}

/// The deepest path from the shared folder `base` down to `real` that is on the NAS now and
/// reached without a symbolic link (`live`: what is there: `Some(true)` a real file or folder,
/// `Some(false)` a link, `None` nothing).
pub(super) fn anchor(base: &str, real: &str, live: impl Fn(&str) -> Option<bool>) -> Option<String> {
    let base = base.trim_end_matches('/');
    if live(base) != Some(true) {
        return None;
    }
    let mut cur = base.to_string();
    for c in real[base.len()..].split('/').filter(|c| !c.is_empty()) {
        let next = format!("{cur}/{c}");
        if live(&next) != Some(true) {
            break;
        }
        cur = next;
    }
    Some(cur)
}

/// What the recorded folders from the shared folder down to the item allow: every folder on
/// the way searched, the item read (and searched when it is a folder). `chain`: the recorded
/// entries in order, the item last, each with whether the user's live access already covers
/// it (on the way to the nearest folder still on the NAS). An entry with nothing recorded
/// (a folder above a source, or a version made before permissions were recorded) passes only
/// when covered; a missing entry never does.
pub(super) fn chain_may(chain: &[(Option<NodeEntry>, bool)], item_dir: bool, uid: u32, gids: &[u32]) -> bool {
    let n = chain.len();
    chain.iter().enumerate().all(|(i, (e, covered))| {
        let want = if i + 1 < n {
            bb::MAY_EXEC
        } else if item_dir {
            bb::MAY_READ | bb::MAY_EXEC
        } else {
            bb::MAY_READ
        };
        match e {
            None => false,
            Some(e) if e.mode.is_none() || e.uid.is_none() || e.gid.is_none() => *covered,
            Some(e) => recorded_may(e, uid, gids, want),
        }
    })
}

// ---- the live and recorded checks

/// The request's user, their shares and what was read once.
struct Look<'a> {
    files: &'a Arc<Files>,
    w: &'a Who,
    shares: Vec<Share>,
    /// path → may (this request).
    known: std::sync::Mutex<HashMap<String, bool>>,
}

impl<'a> Look<'a> {
    async fn new(files: &'a Arc<Files>, w: &'a Who) -> Res<Look<'a>> {
        let (f, who) = (files.clone(), Who { user: w.user.clone(), admin: w.admin });
        let ctx = off_thread(move || context(&f, &who, false)).await??;
        Ok(Look { files, w, shares: ctx.shares, known: Default::default() })
    }

    fn who(&self) -> (u32, Vec<u32>) {
        (self.w.user.uid, gids(self.w))
    }

    /// The live file manager path of `real` (a shared folder of this user), if any.
    fn live(&self, real: &str) -> Option<String> {
        share_of(&self.shares, real).map(|(_, v)| v)
    }

    /// The user may read `real` (a folder: and open it) in snapshot `snap` of `job`.
    async fn may(&self, job: &str, snap: &str, real: &str, dir: bool) -> Res<bool> {
        if self.w.admin {
            return Ok(true);
        }
        if let Some(k) = self.known.lock().unwrap_or_else(|p| p.into_inner()).get(real) {
            return Ok(*k);
        }
        let ok = self.check(job, snap, real, dir).await?;
        self.known.lock().unwrap_or_else(|p| p.into_inner()).insert(real.to_string(), ok);
        Ok(ok)
    }

    async fn check(&self, job: &str, snap: &str, real: &str, dir: bool) -> Res<bool> {
        let Some((sh, _)) = share_of(&self.shares, real) else { return Ok(false) };
        let base = sh.path.to_string_lossy().to_string();
        let (b2, r2) = (base.clone(), real.to_string());
        let anchor = off_thread(move || {
            anchor(&b2, &r2, |p| std::fs::symlink_metadata(p).ok().map(|m| !m.file_type().is_symlink()))
        })
        .await?;
        let Some(anchor) = anchor else { return Ok(false) };
        let Some(vpath) = self.live(&anchor) else { return Ok(false) };
        let st = match stat_as(self.files, self.w, &vpath).await {
            Ok(st) => st,
            Err(_) => return Ok(false),
        };
        if st["readable"].as_bool() != Some(true) {
            return Ok(false);
        }
        let real = real.trim_end_matches('/');
        if anchor != real && st["kind"].as_str() != Some("d") {
            return Ok(false);
        }
        // and what the backup recorded, from the shared folder down: a file private when it
        // was saved stays private, even if it is open on the NAS now
        let mut steps = vec![base.trim_end_matches('/').to_string()];
        for c in real[steps[0].len()..].split('/').filter(|c| !c.is_empty()) {
            let next = format!("{}/{c}", steps[steps.len() - 1]);
            steps.push(next);
        }
        let mut chain = Vec::new();
        for p in steps {
            let e = browse::entry(job, snap, &p).await?;
            chain.push((e, bb::within(&anchor, &p)));
        }
        let (uid, gids) = self.who();
        Ok(chain_may(&chain, dir, uid, &gids))
    }
}

// ---- the place

/// A job's applied settings and the version a path names.
async fn version_of(job: &str, version: &str) -> Res<(BackupJob, BrowseVersion)> {
    let (cfg, list) = browse::versions(job).await?;
    let v = bb::find(&list, version).cloned().ok_or_else(not_found)?;
    Ok((cfg, v))
}

/// The sources at the top of a version, by the names people know them by.
fn roots_of(cfg: &BackupJob, v: &BrowseVersion) -> Vec<SourceRoot> {
    let names = browse::names_of(cfg);
    bb::roots(v, |p| browse::source_name(&names, p))
}

/// User → (when, the jobs they are shown).
type ShownJobs = HashMap<String, (std::time::Instant, Vec<String>)>;

/// The jobs the user is shown.
async fn jobs_for(look: &Look<'_>) -> Res<Vec<browse::JobLook>> {
    let all = off_thread(browse::jobs).await??;
    if look.w.admin {
        return Ok(all);
    }
    // the answer is kept a little while per user: every click below asks it again
    static SHOWN: std::sync::OnceLock<std::sync::Mutex<ShownJobs>> = std::sync::OnceLock::new();
    let cache = SHOWN.get_or_init(Default::default);
    if let Some((at, names)) = cache.lock().unwrap_or_else(|p| p.into_inner()).get(&look.w.user.name)
        && at.elapsed() < std::time::Duration::from_secs(30)
    {
        return Ok(all.into_iter().filter(|j| names.contains(&j.name)).collect());
    }
    let mut out = Vec::new();
    for j in all {
        let mut shown = false;
        for f in &j.folders {
            let Some((sh, v)) = share_of(&look.shares, f) else { continue };
            let top = format!("/{}", sh.name);
            // the folder itself, else its shared folder (a folder source may be gone)
            for p in [v, top] {
                if let Ok(st) = stat_as(look.files, look.w, &p).await
                    && st["readable"].as_bool() == Some(true)
                {
                    shown = true;
                    break;
                }
            }
            if shown {
                break;
            }
        }
        if shown {
            out.push(j);
        }
    }
    let mut c = cache.lock().unwrap_or_else(|p| p.into_inner());
    if c.len() > 1000 {
        c.clear();
    }
    c.insert(look.w.user.name.clone(), (std::time::Instant::now(), out.iter().map(|j| j.name.clone()).collect()));
    Ok(out)
}

fn dir_entry(name: &str, mtime_s: i64) -> Value {
    json!({ "name": name, "kind": "d", "size": 0, "mtime": mtime_s, "mode": 0o555, "readonly": true })
}

fn node_entry(e: &NodeEntry) -> Value {
    let kind = if e.dir {
        "d"
    } else if e.special {
        "o"
    } else {
        "f"
    };
    let mode = e.mode.unwrap_or(if e.dir { 0o755 } else { 0o644 });
    json!({ "name": e.name, "kind": kind, "size": e.size, "mtime": e.mtime_ms.unwrap_or(0) / 1000, "mode": mode, "readonly": true })
}

fn listing(entries: Vec<Value>, meta: Value) -> Response {
    json_response(&json!({ "entries": entries, "writable": false, "read_only": true, "space": null, "recycle": false, "nas_backups": meta }))
}

/// A folder inside a version: its entries, nested sources added where the folder holds one.
async fn inside(look: &Look<'_>, job: &str, v: &BrowseVersion, real: &str) -> Res<(String, Vec<NodeEntry>)> {
    let part = bb::resolve(v, real).ok_or_else(not_found)?;
    let mut list = browse::list(job, &part.id, real).await?;
    // a source below this folder (a nested subvolume): shown even when its parent's snapshot
    // has no entry for it
    for p in &v.parts {
        if let Some(rest) = p.path.strip_prefix(real.trim_end_matches('/')).and_then(|r| r.strip_prefix('/'))
            && !rest.is_empty()
        {
            let name = rest.split('/').next().unwrap_or_default();
            if !list.iter().any(|e| e.name == name) {
                list.push(NodeEntry {
                    name: name.to_string(),
                    path: format!("{}/{name}", real.trim_end_matches('/')),
                    dir: true,
                    size: 0,
                    mtime_ms: Some(v.time_ms),
                    special: false,
                    uid: None,
                    gid: None,
                    mode: None,
                    acl: None,
                });
            }
        }
    }
    if !look.w.admin {
        let (uid, gids) = look.who();
        list = visible(list, uid, &gids);
    }
    list.sort_by(|a, b| b.dir.cmp(&a.dir).then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase())));
    Ok((part.id.clone(), list))
}

/// A path inside a version: the job, the version, the recorded path and its snapshot.
struct Item {
    job: String,
    version: BrowseVersion,
    real: String,
    snap: String,
}

/// The item a path names, in a job the user is shown (else not found: nobody learns which
/// jobs or files exist from the answer).
async fn item_of(look: &Look<'_>, vpath: &str) -> Res<Item> {
    let Place::Inside { job, version, source, rel } = place_of(vpath)? else {
        return Err(bad("choose a file or folder inside a version"));
    };
    shown_job(look, &job).await?;
    let (cfg, v) = version_of(&job, &version).await?;
    let roots = roots_of(&cfg, &v);
    let root = roots.iter().find(|r| r.name == source).ok_or_else(not_found)?;
    let real = bb::real_path(root, &rel);
    let snap = bb::resolve(&v, &real).ok_or_else(not_found)?.id.clone();
    Ok(Item { job, version: v, real, snap })
}

/// The recorded entry of an item (`None` for a source's own folder not listed above it).
async fn entry_of(it: &Item) -> Res<Option<NodeEntry>> {
    browse::entry(&it.job, &it.snap, &it.real).await
}

async fn list(look: &Look<'_>, vpath: &str) -> Res<Response> {
    let place = place_of(vpath)?;
    match place {
        Place::Root => {
            let jobs = jobs_for(look).await?;
            let entries = jobs.iter().map(|j| {
                let mut e = dir_entry(&j.name, 0);
                if let Some(d) = &j.drive {
                    e["label"] = json!(d);
                }
                e
            });
            Ok(listing(entries.collect(), json!({ "level": "root" })))
        }
        Place::Job { job } => {
            shown_job(look, &job).await?;
            let (_, list) = browse::versions(&job).await?;
            let mut entries = Vec::new();
            if let Some(first) = list.first() {
                entries.push(dir_entry(bb::LATEST, (first.time_ms / 1000) as i64));
            }
            if list.len() > bb::GROUP_OVER {
                for m in bb::months(&list) {
                    let t = list.iter().find(|v| bb::month_of(&v.name) == Some(m.as_str())).map_or(0, |v| v.time_ms / 1000);
                    entries.push(dir_entry(&m, t as i64));
                }
            } else {
                entries.extend(list.iter().map(|v| dir_entry(&v.name, (v.time_ms / 1000) as i64)));
            }
            Ok(listing(entries, json!({ "level": "job", "job": job, "versions": list.len() })))
        }
        Place::Month { job, month } => {
            shown_job(look, &job).await?;
            let (_, list) = browse::versions(&job).await?;
            let entries: Vec<Value> = list
                .iter()
                .filter(|v| bb::month_of(&v.name) == Some(month.as_str()))
                .map(|v| dir_entry(&v.name, (v.time_ms / 1000) as i64))
                .collect();
            if entries.is_empty() {
                return Err(not_found());
            }
            Ok(listing(entries, json!({ "level": "month", "job": job })))
        }
        Place::Version { job, version } => {
            shown_job(look, &job).await?;
            let (cfg, v) = version_of(&job, &version).await?;
            let mut entries = Vec::new();
            for r in roots_of(&cfg, &v) {
                let part = bb::resolve(&v, &r.path).ok_or_else(not_found)?;
                if look.may(&job, &part.id, &r.path, true).await? {
                    let mut e = dir_entry(&r.name, (v.time_ms / 1000) as i64);
                    e["live"] = json!(look.live(&r.path));
                    entries.push(e);
                }
            }
            Ok(listing(entries, json!({ "level": "version", "job": job, "version": v.name, "time_ms": v.time_ms })))
        }
        Place::Inside { .. } => {
            let it = item_of(look, vpath).await?;
            if !look.may(&it.job, &it.snap, &it.real, true).await? {
                return Err(not_found());
            }
            let (snap, entries) = inside(look, &it.job, &it.version, &it.real).await?;
            let rows = entries.iter().map(node_entry).collect();
            Ok(listing(
                rows,
                json!({ "level": "inside", "job": it.job, "version": it.version.name, "time_ms": it.version.time_ms, "snapshot": snap, "live": look.live(&it.real) }),
            ))
        }
    }
}

/// A job the user is not shown is not found.
async fn shown_job(look: &Look<'_>, job: &str) -> Res<()> {
    if jobs_for(look).await?.iter().any(|j| j.name == job) { Ok(()) } else { Err(not_found()) }
}

/// The item of a read (a file of a version), checked for the user.
async fn readable_item(look: &Look<'_>, vpath: &str) -> Res<(Item, NodeEntry)> {
    let it = item_of(look, vpath).await?;
    let e = entry_of(&it).await?.ok_or_else(not_found)?;
    if !look.may(&it.job, &it.snap, &it.real, e.dir).await? {
        return Err(not_found());
    }
    Ok((it, e))
}

fn owner_name(uid: Option<u32>) -> String {
    uid.map(|u| nix::unistd::User::from_uid(u.into()).ok().flatten().map_or_else(|| u.to_string(), |p| p.name)).unwrap_or_default()
}

fn group_name(gid: Option<u32>) -> String {
    gid.map(|g| nix::unistd::Group::from_gid(g.into()).ok().flatten().map_or_else(|| g.to_string(), |p| p.name)).unwrap_or_default()
}

async fn stat(look: &Look<'_>, vpath: &str) -> Res<Response> {
    let place = place_of(vpath)?;
    let name = vpath.rsplit('/').next().unwrap_or_default().to_string();
    let virtual_dir = |name: &str| {
        json!({ "name": name, "kind": "d", "size": 0, "mtime": 0, "atime": 0, "ctime": 0, "mode": 0o555, "owner": "root", "group": "root",
                "inode": 0, "links": 1, "target": null, "readable": true, "writable": false, "device": 0 })
    };
    match place {
        Place::Root => Ok(json_response(&virtual_dir("@versions"))),
        Place::Job { job } | Place::Month { job, .. } | Place::Version { job, .. } => {
            shown_job(look, &job).await?;
            Ok(json_response(&virtual_dir(&name)))
        }
        Place::Inside { .. } => {
            let it = item_of(look, vpath).await?;
            let e = entry_of(&it).await?;
            let dir = e.as_ref().is_none_or(|e| e.dir);
            if !look.may(&it.job, &it.snap, &it.real, dir).await? {
                return Err(not_found());
            }
            let Some(e) = e else { return Ok(json_response(&virtual_dir(&name))) };
            let m = e.mtime_ms.unwrap_or(0) / 1000;
            let kind = node_entry(&e)["kind"].clone();
            Ok(json_response(&json!({
                "name": e.name, "kind": kind, "size": e.size, "mtime": m, "atime": m, "ctime": m,
                "mode": e.mode.unwrap_or(0o644), "owner": owner_name(e.uid), "group": group_name(e.gid),
                "inode": 0, "links": 1, "target": null, "readable": true, "writable": false, "device": 0,
                "live": look.live(&it.real),
            })))
        }
    }
}

/// `download?paths=[…]`: one file as itself, else a zip (a folder in it: administrators only).
async fn download(look: &Look<'_>, query: &HashMap<String, String>) -> Res<Response> {
    let paths: Vec<String> = match (query.get("paths"), query.get("path")) {
        (Some(p), _) => serde_json::from_str(p).map_err(|_| bad("paths: a JSON list"))?,
        (None, Some(p)) => vec![p.clone()],
        _ => return Err(bad("paths: a JSON list")),
    };
    if paths.is_empty() || paths.len() > 1000 {
        return Err(bad("choose what to download"));
    }
    let mut items = Vec::new();
    for p in &paths {
        items.push(readable_item(look, p).await?);
    }
    let (first, e0) = &items[0];
    if items.len() == 1 && !e0.dir {
        if e0.special {
            return Err(bad("only files and folders can be downloaded"));
        }
        return browse::file(&first.job, &first.snap, &first.real, false).await;
    }
    if !look.w.admin && items.iter().any(|(_, e)| e.dir) {
        return Err(Error::new(StatusCode::FORBIDDEN, error_codes::FORBIDDEN, "folders are downloaded as a zip by administrators only: restore it instead".into()));
    }
    if items.iter().any(|(i, _)| i.job != first.job || i.snap != first.snap) {
        return Err(bad("download from one folder of one version at a time"));
    }
    let name = if items.len() == 1 { format!("{}.zip", e0.name) } else { format!("{}.zip", first.version.name.replace(' ', "_")) };
    browse::zip(&first.job, &first.snap, items.iter().map(|(i, _)| i.real.clone()).collect(), &name).await
}

async fn text(look: &Look<'_>, vpath: &str) -> Res<Response> {
    let (it, e) = readable_item(look, vpath).await?;
    if e.dir || e.special {
        return Err(bad("not a file"));
    }
    let buf = browse::head(&it.job, &it.snap, &it.real, e.size, TEXT_MAX).await?;
    let binary = buf.iter().take(8192).any(|&b| b == 0);
    Ok(json_response(&json!({
        "text": if binary { String::new() } else { String::from_utf8_lossy(&buf).into_owned() },
        "binary": binary, "size": e.size, "truncated": e.size > buf.len() as u64,
    })))
}

/// `backups/restore`: items of one folder of a version into a folder the user may write.
async fn restore(look: &Look<'_>, body: Body) -> Res<Response> {
    let b = own_body(body).await?;
    let req: FileBackupRestore =
        serde_json::from_slice(&b).map_err(|e| ApiError::new(400, format!("invalid request: {e}")).code(error_codes::INVALID_JSON))?;
    if req.paths.is_empty() || req.paths.len() > 1000 {
        return Err(bad("choose what to restore"));
    }
    if at_versions(&req.dest) || rynas_files::conns::split(&req.dest).is_some() || req.dest.trim_start_matches('/').starts_with('@') {
        return Err(bad("restore into a folder of a shared folder"));
    }
    let mut items = Vec::new();
    for p in &req.paths {
        items.push(readable_item(look, p).await?);
    }
    let (first, _) = &items[0];
    if items.iter().any(|(i, _)| i.job != first.job || i.snap != first.snap) {
        return Err(bad("restore from one folder of one version at a time"));
    }
    // the destination: a folder the user may write now, reached without a link
    let st = stat_as(look.files, look.w, &req.dest).await?;
    if st["kind"].as_str() != Some("d") || st["writable"].as_bool() != Some(true) {
        return Err(Error::new(StatusCode::FORBIDDEN, error_codes::FORBIDDEN, "you cannot write in this folder".into()));
    }
    // a user (not an administrator) restores files, each checked where it lands: a folder
    // would be merged as root into folders of others, with what the backup recorded as theirs
    if !look.w.admin {
        let overwrite = matches!(req.conflict, RestoreConflict::Overwrite);
        for (_, e) in &items {
            let there = if overwrite {
                match stat_as(look.files, look.w, &format!("{}/{}", req.dest.trim_end_matches('/'), e.name)).await {
                    Ok(st) => Some((st["kind"].as_str().unwrap_or("").to_string(), st["writable"].as_bool() == Some(true))),
                    Err(err) if err.0 == StatusCode::NOT_FOUND => None,
                    Err(err) => return Err(err),
                }
            } else {
                None
            };
            user_may_restore(e.dir || e.special, overwrite, there.as_ref().map(|(k, w)| (k.as_str(), *w)))?;
        }
    }
    let (f, who, dest) = (look.files.clone(), Who { user: look.w.user.clone(), admin: look.w.admin }, req.dest.clone());
    let (real, share_root) = off_thread(move || -> Res<(String, String)> {
        let ctx = context(&f, &who, false)?;
        let r = rynas_files::shares::resolve(&ctx.shares, &dest)?;
        super::no_link_on_the_way(&r.share.path, &r.rel)?;
        Ok((r.real.display().to_string(), r.share.path.display().to_string()))
    })
    .await??;
    let reals = items.iter().map(|(i, _)| i.real.clone()).collect();
    let id = browse::restore(&look.w.user.name, &first.job, &first.snap, reals, &real, &share_root, req.conflict, first.version.time_ms).await?;
    tracing::info!(target: "rynas::audit", "{} restored {} item(s) of {} {} into {} ({:?})", look.w.user.name, items.len(), first.job, first.version.name, req.dest, req.conflict);
    let mut r = json_response(&rynas_api_types::TaskStarted { task_id: id });
    *r.status_mut() = StatusCode::ACCEPTED;
    Ok(r)
}

/// A user's restore of one item (not an administrator's): files only; over an existing item
/// only a file they may write (`there`: what is at the destination now, its kind and whether
/// they may write it).
pub(super) fn user_may_restore(not_a_file: bool, overwrite: bool, there: Option<(&str, bool)>) -> Res<()> {
    if not_a_file {
        return Err(Error::new(
            StatusCode::FORBIDDEN,
            error_codes::FORBIDDEN,
            "folders are restored by administrators only: open it and restore its files".into(),
        ));
    }
    match (overwrite, there) {
        (false, _) | (true, None) | (true, Some(("f", true))) => Ok(()),
        _ => Err(Error::new(StatusCode::FORBIDDEN, error_codes::FORBIDDEN, "you cannot replace what is there: keep both instead".into())),
    }
}

/// The routes of `/@versions` and `backups/…`.
pub(super) async fn route(files: &Arc<Files>, w: Who, route: &str, query: &HashMap<String, String>, method: &Method, body: Body) -> Res<Response> {
    let look = Look::new(files, &w).await?;
    let path = query.get("path").cloned().unwrap_or_default();
    match route {
        // the sidebar's entry: shown when there is a job to show
        "backups/info" => {
            let jobs = jobs_for(&look).await.unwrap_or_default();
            Ok(json_response(&json!({ "jobs": jobs.len(), "path": PREFIX, "admin": look.w.admin })))
        }
        "backups/restore" => {
            need_post(method)?;
            restore(&look, body).await
        }
        "list" => list(&look, &path).await,
        "stat" => stat(&look, &path).await,
        "view" => {
            let (it, e) = readable_item(&look, &path).await?;
            if e.dir || e.special {
                return Err(bad("not a file"));
            }
            browse::file(&it.job, &it.snap, &it.real, true).await
        }
        "download" => download(&look, query).await,
        "text" => text(&look, &path).await,
        "media" => Ok(json_response(&json!({}))),
        "space" => Ok(json_response(&Value::Null)),
        "thumb" => Err(not_found()),
        _ => Err(refused()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rynas_api_types::backup_browse::{ACL_GROUP, ACL_GROUP_OBJ, ACL_MASK, ACL_OTHER, ACL_USER_OBJ, AclEntry};

    fn e(name: &str, dir: bool, mode: u32, uid: u32, gid: u32) -> NodeEntry {
        NodeEntry {
            name: name.into(),
            path: format!("/v/{name}"),
            dir,
            size: 1,
            mtime_ms: None,
            special: false,
            uid: Some(uid),
            gid: Some(gid),
            mode: Some(mode),
            acl: None,
        }
    }

    #[test]
    fn only_what_the_user_could_read_is_shown() {
        // anna (1000, groups 100 and 1000) in a folder of three entries
        let list = vec![e("mine", false, 0o600, 1000, 1000), e("bobs", false, 0o600, 1001, 1001), e("team", true, 0o750, 1001, 100)];
        let names: Vec<String> = visible(list.clone(), 1000, &[1000, 100]).into_iter().map(|e| e.name).collect();
        assert_eq!(names, ["mine", "team"]);
        // nothing recorded: not shown
        let mut old = e("old", false, 0o644, 0, 0);
        old.mode = None;
        assert!(visible(vec![old], 1000, &[1000]).is_empty());
        // a named group in the ACL opens what the mode keeps closed
        let mut acl = e("acl", false, 0o640, 1001, 1001);
        acl.acl = Some(vec![
            AclEntry { tag: ACL_USER_OBJ, perm: 6, id: 0 },
            AclEntry { tag: ACL_GROUP_OBJ, perm: 4, id: 0 },
            AclEntry { tag: ACL_GROUP, perm: 4, id: 100 },
            AclEntry { tag: ACL_MASK, perm: 4, id: 0 },
            AclEntry { tag: ACL_OTHER, perm: 0, id: 0 },
        ]);
        assert_eq!(visible(vec![acl.clone()], 1000, &[1000, 100]).len(), 1);
        assert!(visible(vec![acl], 1000, &[1000]).is_empty());
    }

    #[test]
    fn the_way_down_needs_search_on_every_folder() {
        let r = |e: &NodeEntry| (Some(e.clone()), false);
        let open = e("a", true, 0o755, 0, 0);
        let closed = e("b", true, 0o700, 1001, 1001);
        let file = e("f", false, 0o644, 1001, 1001);
        assert!(chain_may(&[r(&open), r(&file)], false, 1000, &[1000]));
        // a private folder on the way hides a readable file below it
        assert!(!chain_may(&[r(&closed), r(&file)], false, 1000, &[1000]));
        // a folder that is the item needs read and search
        assert!(!chain_may(&[r(&e("x", true, 0o744, 1001, 1001))], true, 1000, &[1000]));
        // a missing entry on the way: no, even where the NAS lets the user in now
        assert!(!chain_may(&[(None, true), r(&file)], false, 1000, &[1000]));
        assert!(chain_may(&[r(&closed)], true, 1001, &[1001]));
    }

    #[test]
    fn what_was_private_when_saved_stays_private() {
        // a file 0600 when it was saved, open on the NAS now (the live check passes): no
        let open = e("docs", true, 0o755, 0, 0);
        let secret = e("secret.txt", false, 0o600, 1001, 1001);
        assert!(!chain_may(&[(Some(open.clone()), true), (Some(secret.clone()), true)], false, 1000, &[1000]));
        // the owner still may
        assert!(chain_may(&[(Some(open.clone()), true), (Some(secret), true)], false, 1001, &[1001]));
        // a private folder recorded on the way, gone or open now: no
        let private = e("private", true, 0o700, 1001, 1001);
        let file = e("f", false, 0o644, 1001, 1001);
        assert!(!chain_may(&[(Some(open.clone()), true), (Some(private), true), (Some(file.clone()), false)], false, 1000, &[1000]));
        // a folder above a source (nothing recorded): passes only where the live check covered it
        let mut above = e("volume1", true, 0o755, 0, 0);
        above.uid = None;
        above.gid = None;
        assert!(chain_may(&[(Some(above.clone()), true), (Some(file.clone()), false)], false, 1000, &[1000]));
        assert!(!chain_may(&[(Some(above), false), (Some(file), false)], false, 1000, &[1000]));
    }

    #[test]
    fn a_user_restores_files_and_replaces_only_what_they_may_write() {
        // a folder never: merged as root it would write into the folders of others and
        // bring back what the backup recorded as private to them
        assert!(user_may_restore(true, false, None).is_err());
        assert!(user_may_restore(true, true, None).is_err());
        // a file next to what is there, or where nothing is
        assert!(user_may_restore(false, false, Some(("f", false))).is_ok());
        assert!(user_may_restore(false, true, None).is_ok());
        // over a file: only one they may write; never over a folder or a link
        assert!(user_may_restore(false, true, Some(("f", true))).is_ok());
        assert!(user_may_restore(false, true, Some(("f", false))).is_err());
        assert!(user_may_restore(false, true, Some(("d", true))).is_err());
        assert!(user_may_restore(false, true, Some(("l", true))).is_err());
    }

    #[test]
    fn the_nearest_folder_still_on_the_nas() {
        let live = |p: &str| match p {
            "/volume1/docs" | "/volume1/docs/a" => Some(true),
            "/volume1/docs/a/link" => Some(false),
            _ => None,
        };
        assert_eq!(anchor("/volume1/docs", "/volume1/docs/a/b/c.txt", live).as_deref(), Some("/volume1/docs/a"));
        assert_eq!(anchor("/volume1/docs", "/volume1/docs/a", live).as_deref(), Some("/volume1/docs/a"));
        // a link on the way is never followed: the checks start above it
        assert_eq!(anchor("/volume1/docs", "/volume1/docs/a/link/x", live).as_deref(), Some("/volume1/docs/a"));
        // the shared folder itself gone: nothing to check against
        assert_eq!(anchor("/volume1/gone", "/volume1/gone/x", live), None);
    }

    #[test]
    fn recorded_paths_map_to_the_users_shares() {
        let sh = |n: &str, p: &str| Share { name: n.into(), path: p.into(), ..serde_json::from_value(json!({"name": n, "path": p})).unwrap() };
        let shares = vec![sh("docs", "/volume1/docs"), sh("deep", "/volume1/docs/deep")];
        assert_eq!(share_of(&shares, "/volume1/docs/a").map(|x| x.1).as_deref(), Some("/docs/a"));
        assert_eq!(share_of(&shares, "/volume1/docs").map(|x| x.1).as_deref(), Some("/docs"));
        assert_eq!(share_of(&shares, "/volume1/docs/deep/x").map(|x| x.1).as_deref(), Some("/deep/x"));
        assert!(share_of(&shares, "/volume1/docsx/a").is_none());
        assert!(share_of(&shares, "/volume1/other").is_none());
        assert!(at_versions("/@versions") && at_versions("/@versions/j") && !at_versions("/@versionsx"));
        let q: HashMap<String, String> = [("paths".to_string(), "[\"/@versions/j/latest/docs/a\"]".to_string())].into();
        assert!(touches(&q));
    }
}
