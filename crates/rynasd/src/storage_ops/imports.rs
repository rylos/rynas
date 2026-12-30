//! Imported disks (issue #148, `rynas_api_types::imports`): file systems made elsewhere,
//! mounted at `/mnt/<name>` as they are. No step here formats, repairs or changes the
//! ownership of anything; the record is the configuration key `storage.imports`, mounted at
//! every boot from fstab.
//!
//! A mount that fails takes its record back, so nothing half done stays. The folder below a
//! mount belongs to root and is closed to everybody (mode 0): while the disk is missing
//! nobody writes on the system disk in its place, and shares treat it as missing
//! (`rynas_services::host::waiting_import`).

use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::sync::Arc;
use std::time::Duration;

use axum::extract::rejection::JsonRejection;
use axum::extract::{Path as UrlPath, State};
use axum::http::HeaderMap;
use axum::response::Response;
use axum::routing::{get, post, put};
use axum::{Json, Router};
use rynas_api_types::imports::{
    ImportAccessRequest, ImportRecord, ImportRequest, ImportView, ImportsState, StorageImports, import_dir, valid_import_name,
};
use rynas_api_types::{SharesConfig, error_codes};
use rynas_storage::Inventory;
use rynas_storage::exec::{self, Machine, RunOpts};
use rynas_storage::imports::{self as im, IMPORTS_KEY};
use rynas_storage::plan::mount_unit;

use super::{StoState, StorageOps, TaskMachine, bad, conflict, json_body, spawn, started, sto};
use crate::ops::{Error, Res, user};
use rynas_services::SHARES_KEY;

pub fn router() -> Router<StoState> {
    Router::new()
        .route("/v1/storage/imports", get(list).post(create))
        .route("/v1/storage/imports/{name}", put(access).delete(remove))
        .route("/v1/storage/imports/{name}/mount", post(mount_again))
        .route("/v1/storage/imports/{name}/folders", get(folders))
        .route("/v1/storage/imports/arrays/{uuid}/open", post(open_array))
}

fn doc(s: &StorageOps) -> Result<StorageImports, String> {
    im::parse_imports(s.config().current(IMPORTS_KEY).map_err(|e| e.to_string())?.as_ref())
}

fn fstab() -> String {
    std::fs::read_to_string("/etc/fstab").unwrap_or_default()
}

fn share_paths(s: &StorageOps, user: &str) -> Vec<(String, String)> {
    let c = s.config();
    let read = |v| serde_json::from_value::<SharesConfig>(v).ok().map(|c| c.shares).unwrap_or_default();
    let mut all = c.current(SHARES_KEY).ok().flatten().map(read).unwrap_or_default();
    // the ones this user has prepared and not applied yet
    all.extend(c.pending_value(user, SHARES_KEY).ok().flatten().flatten().map(read).unwrap_or_default());
    let mut out: Vec<_> = all.into_iter().map(|x| (x.name, x.path)).collect();
    out.sort();
    out.dedup();
    out
}

fn inside(dir: &str, path: &str) -> bool {
    path.strip_prefix(dir).is_some_and(|r| r.is_empty() || r.starts_with('/'))
}

fn view(r: &ImportRecord, inv: &Inventory, shares: &[(String, String)]) -> ImportView {
    let path = import_dir(&r.name);
    let devs = im::devices(inv, &r.fs_uuid);
    let mounted = inv.mounts.iter().any(|m| m.mountpoint == path);
    let st = mounted.then(|| rynas_storage::overview::statvfs(&path)).flatten();
    let mut disks: Vec<String> = devs.iter().flat_map(|d| im::disks_below(inv, &d.kname)).collect();
    disks.sort();
    disks.dedup();
    ImportView {
        name: r.name.clone(),
        fs_type: r.fs_type.clone(),
        read_only: r.read_only,
        can_write: r.md_uuids.is_empty(),
        mounted,
        present: !devs.is_empty(),
        size_bytes: st.as_ref().map(|s| s.size),
        avail_bytes: st.as_ref().map(|s| s.avail),
        disks,
        shares: shares.iter().filter(|(_, p)| inside(&path, p)).map(|(n, _)| n.clone()).collect(),
        path,
    }
}

/// `GET /v1/storage/imports`: the imports, what can be imported, the arrays not open.
async fn list(State(st): State<StoState>, h: HeaderMap) -> Res<Json<ImportsState>> {
    let (s, user) = (sto(&st)?, user(&h)?);
    s.ops.admins.require_admin(&user, "importing disks")?;
    let inv = s.inventory(false).await?;
    tokio::task::spawn_blocking(move || {
        let doc = doc(&s).map_err(Error::internal)?;
        let shares = share_paths(&s, &user);
        Ok(Json(ImportsState {
            candidates: im::candidates(&inv, &doc, &fstab()),
            arrays: im::closed_arrays(&inv),
            imports: doc.imports.iter().map(|r| view(r, &inv, &shares)).collect(),
        }))
    })
    .await
    .map_err(Error::internal)?
}

/// The folders shown to choose from at most.
const MAX_FOLDERS: usize = 500;

/// `GET /v1/storage/imports/{name}/folders`: the folders at the top of the disk, to choose
/// which to share. Links and hidden folders are left out.
async fn folders(State(st): State<StoState>, h: HeaderMap, UrlPath(name): UrlPath<String>) -> Res<Json<Vec<String>>> {
    let (s, user) = (sto(&st)?, user(&h)?);
    s.ops.admins.require_admin(&user, "importing disks")?;
    recorded(&s, &name)?;
    if !is_mounted(&name) {
        return Err(conflict(format!("{} is not mounted", import_dir(&name))));
    }
    tokio::task::spawn_blocking(move || {
        let mut v: Vec<String> = std::fs::read_dir(import_dir(&name))
            .map_err(Error::internal)?
            .flatten()
            .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
            .filter_map(|e| e.file_name().into_string().ok())
            .filter(|n| !n.starts_with(['.', '@', '#']) && n != "lost+found")
            .take(MAX_FOLDERS)
            .collect();
        v.sort_by_key(|n| n.to_lowercase());
        Ok(Json(v))
    })
    .await
    .map_err(Error::internal)?
}

/// Writes the record `new` in the place of `name` (`None`: takes it away).
async fn commit(m: &TaskMachine, name: &str, new: Option<ImportRecord>, what: &str) -> Result<(), String> {
    let (ops, ctx, user) = (m.ops.clone(), m.ctx.clone(), m.user.clone());
    let (name, comment) = (name.to_string(), format!("disk {name} {what}"));
    tokio::task::spawn_blocking(move || {
        let mut d = doc(&ops)?;
        d.imports.retain(|r| r.name != name);
        d.imports.extend(new);
        let v = serde_json::to_value(d).map_err(|e| e.to_string())?;
        ops.config()
            .apply_value(&user, IMPORTS_KEY, Some(v), &comment, &|l| ctx.log(l))
            .map(|rev| ctx.log(&format!("configuration revision {rev}")))
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

/// The folder an import is mounted on: made by rynas, root's, closed. One that is there
/// already must be an empty folder.
fn make_dir(dir: &str) -> Result<(), String> {
    let md = match std::fs::symlink_metadata(dir) {
        Ok(md) => md,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return std::fs::DirBuilder::new().mode(0o000).create(dir).map_err(|e| format!("mkdir {dir}: {e}"));
        }
        Err(e) => return Err(format!("{dir}: {e}")),
    };
    if !md.is_dir() || std::fs::read_dir(dir).map_err(|e| format!("{dir}: {e}"))?.next().is_some() {
        return Err(format!("{dir} exists and is not an empty folder: choose another name"));
    }
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o000)).map_err(|e| format!("{dir}: {e}"))
}

fn argv(a: &[&str]) -> Vec<String> {
    a.iter().map(|s| s.to_string()).collect()
}

async fn run(m: &TaskMachine, a: &[&str]) -> Result<exec::Output, String> {
    m.run(argv(a), RunOpts::new(Duration::from_secs(300))).await
}

async fn mount(m: &TaskMachine, name: &str) -> Result<(), String> {
    let dir = import_dir(name);
    if !m.ops.dry {
        make_dir(&dir)?;
    }
    if !m.systemd() {
        return run(m, &["mount", &dir]).await.map(|_| ());
    }
    let unit = mount_unit(&dir);
    if let Err(e) = run(m, &["systemctl", "start", &unit]).await {
        // systemctl only says that it failed: the reason is what mount printed
        let why = run(m, &["journalctl", "-u", &unit, "-n", "6", "-o", "cat", "--no-pager"]).await.map(|o| o.stdout).unwrap_or_default();
        let why = why.lines().rev().find(|l| l.starts_with("mount: ")).map(str::to_string);
        let _ = run(m, &["systemctl", "reset-failed", &unit]).await;
        return Err(why.unwrap_or(e));
    }
    exec::reload_shares(m).await;
    Ok(())
}

async fn unmount(m: &TaskMachine, name: &str) -> Result<(), String> {
    let dir = import_dir(name);
    if m.systemd() {
        exec::reload_shares(m).await;
        run(m, &["systemctl", "stop", &mount_unit(&dir)]).await
    } else {
        run(m, &["umount", &dir]).await
    }
    .map(|_| ())
    .map_err(|e| format!("unmounting {dir} failed (files still open?): {e}"))
}

fn is_mounted(name: &str) -> bool {
    let dir = import_dir(name);
    rynas_storage::mounts::parse_mountinfo(&rynas_storage::mounts::host_mountinfo()).iter().any(|m| m.mountpoint == dir)
}

fn recorded(s: &StorageOps, name: &str) -> Res<ImportRecord> {
    doc(s)
        .map_err(Error::internal)?
        .imports
        .into_iter()
        .find(|r| r.name == name)
        .ok_or_else(|| Error::not_found(format!("imported disk {name}")))
}

/// `POST /v1/storage/imports`: records a file system and mounts it.
async fn create(State(st): State<StoState>, h: HeaderMap, body: Result<Json<ImportRequest>, JsonRejection>) -> Res<Response> {
    let (s, user) = (sto(&st)?, user(&h)?);
    s.ops.admins.require_admin(&user, "importing disks")?;
    let req = json_body(body)?;
    if !valid_import_name(&req.name) {
        return Err(bad(error_codes::INVALID_VALUE, "the name takes 1-16 lowercase letters, digits or '-', starting with a letter"));
    }
    let inv = s.inventory(true).await?;
    let d = doc(&s).map_err(Error::internal)?;
    if d.imports.iter().any(|r| r.name == req.name) || inv.mounts.iter().any(|m| m.mountpoint == import_dir(&req.name)) {
        return Err(conflict(format!("{} is already in use", import_dir(&req.name))));
    }
    let c = im::candidates(&inv, &d, &fstab())
        .into_iter()
        .find(|c| c.fs_uuid == req.fs_uuid)
        .ok_or_else(|| Error::not_found(format!("file system {} to import", req.fs_uuid)))?;
    if c.duplicate {
        return Err(conflict("two connected disks carry this file system (a clone): disconnect one of them"));
    }
    if c.read_only && !req.read_only {
        return Err(bad(error_codes::INVALID_VALUE, "a file system on an array of another system is imported read-only"));
    }
    let md_uuids = im::arrays_below(&inv, &c.device);
    let rec = ImportRecord { name: req.name, fs_uuid: c.fs_uuid, fs_type: c.fs_type, read_only: req.read_only, md_uuids };
    let mut keys: Vec<String> = c.disks.iter().map(|d| format!("disk:{d}")).collect();
    keys.push(format!("import:{}", rec.name));
    let held = s.reserve(keys)?;
    let id = spawn(&s, "storage.import", &user, held, move |m| async move {
        let (name, read_only) = (rec.name.clone(), rec.read_only);
        commit(&m, &name, Some(rec), "imported").await?;
        if let Err(e) = mount(&m, &name).await {
            if let Err(u) = commit(&m, &name, None, "not imported (mount failed)").await {
                m.log(&format!("taking the record back: {u}"));
            }
            drop_dir(&m, &name);
            return Err(e);
        }
        m.log(&format!("mounted at {}{}", import_dir(&name), if read_only { ", read-only" } else { "" }));
        Ok(())
    })?;
    Ok(started(id))
}

/// Removes the empty folder of an import that is gone (never one with something in it).
fn drop_dir(m: &TaskMachine, name: &str) {
    if !m.ops.dry && !is_mounted(name) {
        let _ = std::fs::remove_dir(import_dir(name));
    }
}

/// `PUT /v1/storage/imports/{name}`: read-only or writable; unmounted and mounted again (the
/// options that keep the journal untouched cannot change on a mounted file system).
async fn access(
    State(st): State<StoState>,
    h: HeaderMap,
    UrlPath(name): UrlPath<String>,
    body: Result<Json<ImportAccessRequest>, JsonRejection>,
) -> Res<Response> {
    let (s, user) = (sto(&st)?, user(&h)?);
    s.ops.admins.require_admin(&user, "importing disks")?;
    let req = json_body(body)?;
    let old = recorded(&s, &name)?;
    if !req.read_only && !old.md_uuids.is_empty() {
        return Err(bad(error_codes::INVALID_VALUE, "a file system on an array of another system stays read-only"));
    }
    let held = s.reserve(vec![format!("import:{name}")])?;
    let id = spawn(&s, "storage.import-access", &user, held, move |m| async move {
        let new = ImportRecord { read_only: req.read_only, ..old.clone() };
        if is_mounted(&name) {
            unmount(&m, &name).await?;
        }
        let r = match commit(&m, &name, Some(new), if req.read_only { "read-only" } else { "writable" }).await {
            Ok(()) => mount(&m, &name).await,
            Err(e) => Err(e),
        };
        let Err(e) = r else { return Ok(()) };
        m.log(&format!("{e}: back to how it was"));
        commit(&m, &name, Some(old), "as before").await?;
        mount(&m, &name).await.map_err(|again| format!("{e}; mounting it as before failed too: {again}"))?;
        Err(e)
    })?;
    Ok(started(id))
}

/// `DELETE /v1/storage/imports/{name}`: unmounts and forgets it; the data stays on the disk.
async fn remove(State(st): State<StoState>, h: HeaderMap, UrlPath(name): UrlPath<String>) -> Res<Response> {
    let (s, user) = (sto(&st)?, user(&h)?);
    s.ops.admins.require_admin(&user, "importing disks")?;
    let old = recorded(&s, &name)?;
    no_shares(&s, &user, &name)?;
    let held = s.reserve(vec![format!("import:{name}")])?;
    let (ops, who): (Arc<StorageOps>, _) = (s.clone(), user.clone());
    let id = spawn(&s, "storage.import-remove", &user, held, move |m| async move {
        no_shares(&ops, &who, &old.name).map_err(|e| e.2)?;
        if is_mounted(&old.name) {
            unmount(&m, &old.name).await?;
        }
        commit(&m, &old.name, None, "no longer imported").await?;
        drop_dir(&m, &old.name);
        Ok(())
    })?;
    Ok(started(id))
}

fn no_shares(s: &StorageOps, user: &str, name: &str) -> Res<()> {
    let dir = import_dir(name);
    let used: Vec<String> = share_paths(s, user).into_iter().filter(|(_, p)| inside(&dir, p)).map(|(n, _)| n).collect();
    if used.is_empty() {
        return Ok(());
    }
    Err(Error::new(
        axum::http::StatusCode::CONFLICT,
        error_codes::BUSY,
        format!("shared folders use this disk: {}; remove them first", used.join(", ")),
    ))
}

/// `POST /v1/storage/imports/{name}/mount`: mounts it now (its disk came back).
async fn mount_again(State(st): State<StoState>, h: HeaderMap, UrlPath(name): UrlPath<String>) -> Res<Response> {
    let (s, user) = (sto(&st)?, user(&h)?);
    s.ops.admins.require_admin(&user, "importing disks")?;
    recorded(&s, &name)?;
    if is_mounted(&name) {
        return Err(conflict(format!("{} is already mounted", import_dir(&name))));
    }
    let held = s.reserve(vec![format!("import:{name}")])?;
    let id = spawn(&s, "storage.import-mount", &user, held, move |m| async move { mount(&m, &name).await })?;
    Ok(started(id))
}

/// `POST /v1/storage/imports/arrays/{uuid}/open`: assembles an array of another system
/// read-only (md writes nothing, not even its own superblocks) and activates the LVM on it, so
/// that what it holds can be imported. Not kept after a restart unless something is imported.
async fn open_array(State(st): State<StoState>, h: HeaderMap, UrlPath(uuid): UrlPath<String>) -> Res<Response> {
    let (s, user) = (sto(&st)?, user(&h)?);
    s.ops.admins.require_admin(&user, "importing disks")?;
    let inv = s.inventory(true).await?;
    let a = im::closed_arrays(&inv)
        .into_iter()
        .find(|a| a.uuid == uuid)
        .ok_or_else(|| Error::not_found(format!("array {uuid}")))?;
    let members: Vec<String> = a.members.iter().filter_map(|k| Some(inv.graph.get(k)?.path.clone())).collect();
    let held = s.reserve(a.disks.iter().map(|d| format!("disk:{d}")).collect())?;
    let id = spawn(&s, "storage.import-open", &user, held, move |m| async move {
        let dev = format!("/dev/md/import-{}", &a.uuid[..8]);
        let by = format!("--uuid={}", a.uuid);
        let mut cmd = vec!["mdadm", "--assemble", "--readonly", "--run", &by, &dev];
        cmd.extend(members.iter().map(String::as_str));
        run(&m, &cmd).await?;
        if m.systemd() {
            let _ = run(&m, &["udevadm", "settle", "--timeout=15"]).await;
        }
        // no volume group on it: nothing to activate
        if let Ok(o) = run(&m, &["pvs", "--noheadings", "-o", "vg_name", &dev]).await
            && let Some(vg) = o.stdout.split_whitespace().next()
        {
            run(&m, &["vgchange", "-ay", "--", vg]).await?;
        }
        Ok(())
    })?;
    Ok(started(id))
}
