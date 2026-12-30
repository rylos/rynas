//! B2 settings in rynasd (docs/backup/plan.md "B2 API"): the configuration
//! of a version restored by setting group, and the `.rynasbak` export and import of the web
//! interface (until now only `rynasd export` / `rynasd import`).
//!
//! A selective restore never applies anything: it stages the chosen keys
//! ([`rynas_api_types::backup::settings::select`]) as a pending changeset of the session
//! user (`Config::stage_values` with only those keys), so every other key stays as it is,
//! and the user applies it with `/v1/config/apply` (validation, rollback, revision). The
//! root-task guard of `crate::backup::import` applies when the selection has `scheduler`.
//! TOTP secrets only with `restore_secrets` and only where none exists; the notification
//! store is never replaced from the web (rynasd must be stopped: `rynasd import`).
//!
//! - `POST /v1/backup/restic/jobs/{name}/config/inspect` (`ConfigSnapshotRequest`) →
//!   `ConfigArchiveView`: the version's `.rynasbak` (worker `Dump` of
//!   [`CONFIG_ARCHIVE_PATH`] into a private temporary folder, opened with the repository
//!   password), by setting group, with the keys that differ from the applied ones;
//! - `POST …/config/restore` (`ConfigSnapshotRestore`) → `ConfigRestoreResult`; audited;
//! - `POST /v1/backup/config/export` (`ConfigExportRequest`) → the archive as a download
//!   (`rynas-<host>-<YYYYMMDD-HHMM>.rynasbak`); with a passphrase (secrets) only after a
//!   recent sign-in (403 `reauth_required`, told by rynas-web's fresh header); audited;
//! - `POST /v1/backup/config/import` (the file as the body, ≤ [`CONFIG_UPLOAD_MAX`]) →
//!   `ConfigUpload`: kept in `<state>/backup/uploads/<id>.rynasbak` (0600) for
//!   [`CONFIG_UPLOAD_TTL_S`]; 400 `config_archive_invalid`;
//! - `POST /v1/backup/config/import/{id}` (`ConfigSelection`) → `ConfigRestoreResult`; 404
//!   `config_upload_expired`, 400 `config_passphrase_wrong`; the upload is removed after;
//! - `DELETE /v1/backup/config/import/{id}` → 204.
//!
//! `latest` for a job means its newest version holding the configuration (each source is a
//! version of its own). An export with secrets wants a passphrase of at least
//! [`PASSPHRASE_MIN`] characters (400 `invalid_value`, field `passphrase`); at most
//! [`UPLOADS_MAX`] uploads wait at once (409 `conflict`). A selection that fails a domain's
//! check partway leaves the keys staged before it pending (the changeset can be discarded).
//!
//! [`CONFIG_ARCHIVE_PATH`]: rynas_api_types::backup::CONFIG_ARCHIVE_PATH
//! [`CONFIG_UPLOAD_MAX`]: rynas_api_types::backup::CONFIG_UPLOAD_MAX
//! [`CONFIG_UPLOAD_TTL_S`]: rynas_api_types::backup::CONFIG_UPLOAD_TTL_S

use std::path::{Path as FsPath, PathBuf};
use std::sync::Arc;

use axum::Json;
use axum::body::Body;
use axum::extract::rejection::JsonRejection;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::Response;
use rynas_api_types::backup::{
    CONFIG_ARCHIVE_PATH, CONFIG_UPLOAD_MAX, CONFIG_UPLOAD_TTL_S, ConfigArchiveView, ConfigExportRequest,
    ConfigRestoreResult, ConfigSelection, ConfigSnapshotRequest, ConfigSnapshotRestore, ConfigUpload, WorkerEvent,
    WorkerOp,
};
use rynas_api_types::error_codes;
use rynas_config::ConfigError;
use rynas_config::archive::{Archive, read_archive};

use super::{
    ResticSvc, RsState, applied_job, audit, check_name, check_snapshot_id, content_disposition, dl_dir, hostname,
    json_body, read_op, scope_of, svc,
};
use crate::backup::{ImportOptions, import_selected, inspect as archive_view};
use crate::ops::{Error, Res, user};
use crate::protection::{blocking, conflict, not_found};

/// Shortest passphrase of a settings file with secrets (its secrets are sealed with it).
pub const PASSPHRASE_MIN: usize = 8;
/// Most uploads waiting for their import at once (each up to [`CONFIG_UPLOAD_MAX`]).
const UPLOADS_MAX: usize = 8;
const UPLOAD_EXT: &str = ".rynasbak";

fn now_ms() -> u64 {
    rynas_tasks::now_ms()
}

/// `<state>/backup/uploads`: settings files waiting for their import (0700, files 0600).
fn uploads_dir(state_dir: &FsPath) -> PathBuf {
    rynas_backup::status::dir(state_dir).join("uploads")
}

/// A fresh private folder below rynasd's state, which the worker's unit sees too (each has
/// its own /tmp); `<state>/backup/dl` is emptied at rynasd's start.
async fn private_dir(state_dir: &FsPath) -> Res<tempfile::TempDir> {
    let base = dl_dir(state_dir);
    tokio::task::spawn_blocking(move || -> std::io::Result<tempfile::TempDir> {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&base)?;
        tempfile::Builder::new().prefix("cfg-").tempdir_in(&base)
    })
    .await
    .map_err(Error::internal)?
    .map_err(Error::internal)
}

/// Reads a settings file: a wrong passphrase is 400 `config_passphrase_wrong` (field
/// `passphrase`), anything else wrong with the file 400 `config_archive_invalid`.
fn open_archive(file: &FsPath, passphrase: Option<&str>, tmp: &FsPath) -> Res<Archive> {
    read_archive(file, passphrase, tmp).map_err(|e| match &e {
        // the only `Invalid` of `read_archive`: the secrets refused the passphrase
        ConfigError::Invalid(i) if i.message.starts_with("secrets:") => Error::new(
            StatusCode::BAD_REQUEST,
            error_codes::CONFIG_PASSPHRASE_WRONG,
            "the passphrase does not open the secrets of this settings file".into(),
        )
        .field("passphrase"),
        _ => Error::new(
            StatusCode::BAD_REQUEST,
            error_codes::CONFIG_ARCHIVE_INVALID,
            format!("this is not a usable rynas settings file: {e}"),
        ),
    })
}

/// The archive read for a selection: with the passphrase only when the secrets are asked
/// for (scrypt takes a while), and then the passphrase is needed if the archive has them.
fn open_for(file: &FsPath, sel: &ConfigSelection, passphrase: Option<&str>, tmp: &FsPath) -> Res<Archive> {
    if !sel.restore_secrets {
        return open_archive(file, None, tmp);
    }
    match passphrase.filter(|p| !p.is_empty()) {
        Some(p) => open_archive(file, Some(p), tmp),
        None => {
            let a = open_archive(file, None, tmp)?;
            if a.manifest.secrets {
                return Err(Error::new(
                    StatusCode::BAD_REQUEST,
                    error_codes::CONFIG_PASSPHRASE_WRONG,
                    "the passphrase of this settings file is needed for its secrets".into(),
                )
                .field("passphrase"));
            }
            Ok(a)
        }
    }
}

/// Stages the selection of the archive `file` as `who`'s pending changeset
/// ([`import_selected`]).
async fn stage_selection(
    s: &Arc<ResticSvc>,
    who: &str,
    file: PathBuf,
    tmp: PathBuf,
    passphrase: Option<String>,
    sel: ConfigSelection,
) -> Res<ConfigRestoreResult> {
    let opts = ImportOptions {
        owner: who.to_string(),
        restore_secrets: sel.restore_secrets,
        // never from the web: rynasd must be stopped (`rynasd import`)
        restore_notifications: false,
        admins: s.prot.ops.admins.clone(),
    };
    blocking(&s.prot, move |p| {
        let a = open_for(&file, &sel, passphrase.as_deref(), &tmp)?;
        import_selected(&p.ops.config, &p.state_dir, &a, &sel, &opts)
    })
    .await
}

fn summary(r: &ConfigRestoreResult) -> String {
    let mut s = if r.staged.is_empty() { "nothing".to_string() } else { r.staged.join(", ") };
    if r.totp_restored > 0 {
        s.push_str(&format!(", {} TOTP secrets", r.totp_restored));
    }
    s
}

// ---- a job's version ----

/// The version holding the job's configuration: `snapshot` itself, or for `latest` the
/// newest of the job's versions with [`CONFIG_ARCHIVE_PATH`] (one version per source: the
/// newest version of the job may be another folder's).
async fn config_version(s: &Arc<ResticSvc>, name: &str, snapshot: &str) -> Res<String> {
    check_snapshot_id(snapshot)?;
    if snapshot != "latest" {
        return Ok(snapshot.to_string());
    }
    let root = CONFIG_ARCHIVE_PATH.rsplit_once('/').map_or(CONFIG_ARCHIVE_PATH, |(d, _)| d);
    match read_op(s, name, WorkerOp::Snapshots { scope: Some(scope_of(s, name).await) }).await? {
        WorkerEvent::Snapshots { list } => list
            .into_iter()
            .filter(|e| e.paths.iter().any(|p| p == root))
            .max_by_key(|e| e.time_ms)
            .map(|e| e.id)
            .ok_or_else(|| not_found("a version of this job with the configuration")),
        _ => Err(Error::internal("unexpected answer")),
    }
}

/// The job's configuration archive in `snapshot`, written by the worker (`Dump`) into a
/// private folder: (folder, file, repository password that seals its secrets, version id).
async fn job_archive(s: &Arc<ResticSvc>, name: &str, snapshot: &str) -> Res<(tempfile::TempDir, PathBuf, String, String)> {
    let id = config_version(s, name, snapshot).await?;
    let password = {
        let (s2, n) = (s.clone(), name.to_string());
        blocking(&s.prot, move |_| applied_job(&s2, &n)).await?.1.repository_password
    };
    let dir = private_dir(&s.prot.state_dir).await?;
    let out = dir.path().join("rynas.rynasbak");
    let op = WorkerOp::Dump {
        snapshot: id.clone(),
        path: CONFIG_ARCHIVE_PATH.into(),
        out: out.display().to_string(),
        max_bytes: CONFIG_UPLOAD_MAX,
        scope: Some(scope_of(s, name).await),
    };
    match read_op(s, name, op).await? {
        WorkerEvent::Dumped { .. } => Ok((dir, out, password, id)),
        _ => Err(Error::internal("unexpected answer")),
    }
}

/// `POST /v1/backup/restic/jobs/{name}/config/inspect`.
pub(super) async fn inspect(
    State(st): State<RsState>,
    h: HeaderMap,
    Path(name): Path<String>,
    body: Result<Json<ConfigSnapshotRequest>, JsonRejection>,
) -> Res<Json<ConfigArchiveView>> {
    let (s, _who) = (svc(&st)?, user(&h)?);
    check_name(&name)?;
    let req = json_body(body)?;
    let (dir, file, _, _) = job_archive(&s, &name, &req.snapshot).await?;
    let tmp = dir.path().to_path_buf();
    let view = blocking(&s.prot, move |p| {
        let a = open_archive(&file, None, &tmp)?;
        Ok(archive_view(&p.ops.config, &a)?)
    })
    .await;
    drop(dir);
    Ok(Json(view?))
}

/// `POST /v1/backup/restic/jobs/{name}/config/restore`.
pub(super) async fn restore(
    State(st): State<RsState>,
    h: HeaderMap,
    Path(name): Path<String>,
    body: Result<Json<ConfigSnapshotRestore>, JsonRejection>,
) -> Res<Json<ConfigRestoreResult>> {
    let (s, who) = (svc(&st)?, user(&h)?);
    check_name(&name)?;
    let req = json_body(body)?;
    let (dir, file, password, id) = job_archive(&s, &name, &req.snapshot).await?;
    let tmp = dir.path().to_path_buf();
    // a job's archive is sealed with the repository password, not a passphrase of the user
    let r = stage_selection(&s, &who, file, tmp, Some(password), req.selection).await;
    drop(dir);
    let r = r?;
    audit(&who, &format!("settings restored from job {name} version {id}: {} staged", summary(&r)));
    Ok(Json(r))
}

// ---- the settings file ----

/// `POST /v1/backup/config/export`.
pub(super) async fn export(
    State(st): State<RsState>,
    h: HeaderMap,
    body: Result<Json<ConfigExportRequest>, JsonRejection>,
) -> Res<Response> {
    let (s, who) = (svc(&st)?, user(&h)?);
    let req = json_body(body)?;
    let passphrase = (!req.passphrase.is_empty()).then_some(req.passphrase);
    if let Some(p) = &passphrase {
        // a sign-in within the re-authentication window, told by rynas-web (never a client)
        if !h.get(rynas_auth::ipc::AUTH_FRESH_HEADER).is_some_and(|v| v == "1") {
            return Err(Error::new(
                StatusCode::FORBIDDEN,
                error_codes::REAUTH_REQUIRED,
                "a settings file with secrets needs a recent sign-in: sign in again".into(),
            ));
        }
        if p.chars().count() < PASSPHRASE_MIN {
            return Err(Error::invalid("passphrase", format!("at least {PASSPHRASE_MIN} characters")));
        }
    }
    let host = hostname();
    let dir = private_dir(&s.prot.state_dir).await?;
    let out = dir.path().join("export.rynasbak");
    let secrets = {
        let (o, hn, pw) = (out.clone(), host.clone(), passphrase.clone());
        blocking(&s.prot, move |p| {
            crate::backup::export(&p.ops.config, &p.state_dir, &o, &hn, pw.as_deref()).map_err(Error::internal)
        })
        .await?
        .manifest
        .secrets
    };
    let (f, len) = tokio::task::spawn_blocking(move || -> std::io::Result<(std::fs::File, u64)> {
        let f = std::fs::File::open(&out)?;
        let len = f.metadata()?.len();
        Ok((f, len))
    })
    .await
    .map_err(Error::internal)?
    .map_err(Error::internal)?;
    // the open file stays readable once its folder is gone
    drop(dir);
    audit(&who, if secrets { "settings file exported with secrets" } else { "settings file exported" });
    let stamp = jiff::Zoned::now().strftime("%Y%m%d-%H%M").to_string();
    let body = {
        use tokio::io::AsyncReadExt;
        tokio_util::io::ReaderStream::with_capacity(tokio::fs::File::from_std(f).take(len), 256 << 10)
    };
    let mut r = Response::new(Body::from_stream(body));
    let hd = r.headers_mut();
    hd.insert(header::CONTENT_TYPE, HeaderValue::from_static("application/octet-stream"));
    hd.insert(header::CONTENT_LENGTH, HeaderValue::from(len));
    if let Ok(v) = HeaderValue::from_str(&content_disposition(&format!("rynas-{host}-{stamp}{UPLOAD_EXT}"))) {
        hd.insert(header::CONTENT_DISPOSITION, v);
    }
    Ok(r)
}

/// A new upload id: 32 hex digits.
fn new_id() -> Res<String> {
    let mut b = [0u8; 16];
    getrandom::fill(&mut b).map_err(Error::internal)?;
    Ok(b.iter().map(|x| format!("{x:02x}")).collect())
}

/// The file of upload `id`; an id of another shape is an upload that no longer exists.
fn upload_path(state_dir: &FsPath, id: &str) -> Res<PathBuf> {
    if id.len() != 32 || !id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        return Err(expired());
    }
    Ok(uploads_dir(state_dir).join(format!("{id}{UPLOAD_EXT}")))
}

fn expired() -> Error {
    Error::new(
        StatusCode::NOT_FOUND,
        error_codes::CONFIG_UPLOAD_EXPIRED,
        "this settings file is no longer here (kept one hour after the upload): upload it again".into(),
    )
}

/// When the upload in `path` expires (its time plus [`CONFIG_UPLOAD_TTL_S`]).
fn expires_ms(path: &FsPath) -> Option<u64> {
    let t = std::fs::metadata(path).ok()?.modified().ok()?;
    let ms = t.duration_since(std::time::UNIX_EPOCH).ok()?.as_millis() as u64;
    Some(ms + CONFIG_UPLOAD_TTL_S * 1000)
}

/// Removes the uploads of `dir` past their time (and left-over temporary files); how many
/// are still waiting.
fn sweep(dir: &FsPath, now: u64) -> usize {
    let mut waiting = 0;
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let p = e.path();
        if expires_ms(&p).is_none_or(|x| x <= now) {
            let _ = std::fs::remove_file(&p);
        } else if p.to_string_lossy().ends_with(UPLOAD_EXT) {
            waiting += 1;
        }
    }
    waiting
}

/// `POST /v1/backup/config/import` (the file streamed as the body).
pub(super) async fn import_upload(State(st): State<RsState>, h: HeaderMap, body: Body) -> Res<Json<ConfigUpload>> {
    use futures_util::StreamExt;
    use tokio::io::AsyncWriteExt;
    let (s, _who) = (svc(&st)?, user(&h)?);
    let dir = uploads_dir(&s.prot.state_dir);
    let waiting = {
        let d = dir.clone();
        tokio::task::spawn_blocking(move || -> std::io::Result<usize> {
            use std::os::unix::fs::DirBuilderExt;
            std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&d)?;
            Ok(sweep(&d, now_ms()))
        })
        .await
        .map_err(Error::internal)?
        .map_err(Error::internal)?
    };
    if waiting >= UPLOADS_MAX {
        return Err(conflict(
            error_codes::CONFLICT,
            format!("{waiting} settings files are waiting for their import: import or cancel one first"),
        ));
    }
    let id = new_id()?;
    let path = dir.join(format!("{id}{UPLOAD_EXT}"));
    let mut f = tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)
        .await
        .map_err(Error::internal)?;
    let mut stream = body.into_data_stream();
    let mut total: u64 = 0;
    let written: Res<()> = async {
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|e| Error::bad_request(format!("the upload did not finish: {e}")))?;
            total += chunk.len() as u64;
            if total > CONFIG_UPLOAD_MAX {
                return Err(Error::new(
                    StatusCode::PAYLOAD_TOO_LARGE,
                    error_codes::PAYLOAD_TOO_LARGE,
                    format!("a settings file is at most {CONFIG_UPLOAD_MAX} bytes"),
                ));
            }
            f.write_all(&chunk).await.map_err(Error::internal)?;
        }
        f.sync_all().await.map_err(Error::internal)
    }
    .await;
    drop(f);
    let view = match written {
        Ok(()) => {
            let (p, d) = (path.clone(), dir.clone());
            blocking(&s.prot, move |pr| {
                let a = open_archive(&p, None, &d)?;
                Ok(archive_view(&pr.ops.config, &a)?)
            })
            .await
        }
        Err(e) => Err(e),
    };
    let view = match view {
        Ok(v) => v,
        Err(e) => {
            let _ = tokio::fs::remove_file(&path).await;
            return Err(e);
        }
    };
    let expires = expires_ms(&path).unwrap_or_else(|| now_ms() + CONFIG_UPLOAD_TTL_S * 1000);
    // removed at its time even when nobody comes back for it (one wake-up per upload)
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_secs(CONFIG_UPLOAD_TTL_S + 1)).await;
        let _ = tokio::task::spawn_blocking(move || sweep(&dir, now_ms())).await;
    });
    Ok(Json(ConfigUpload {
        id,
        expires_ms: expires,
        archive: view,
    }))
}

/// The upload `id` while it waits, else 404 `config_upload_expired` (an expired one goes).
fn waiting_upload(state_dir: &FsPath, id: &str) -> Res<PathBuf> {
    let path = upload_path(state_dir, id)?;
    match expires_ms(&path) {
        Some(x) if x > now_ms() => Ok(path),
        Some(_) => {
            let _ = std::fs::remove_file(&path);
            Err(expired())
        }
        None => Err(expired()),
    }
}

/// `POST /v1/backup/config/import/{id}`.
pub(super) async fn import_apply(
    State(st): State<RsState>,
    h: HeaderMap,
    Path(id): Path<String>,
    body: Result<Json<ConfigSelection>, JsonRejection>,
) -> Res<Json<ConfigRestoreResult>> {
    let (s, who) = (svc(&st)?, user(&h)?);
    let mut sel = json_body(body)?;
    let path = waiting_upload(&s.prot.state_dir, &id)?;
    let passphrase = std::mem::take(&mut sel.passphrase);
    let tmp = uploads_dir(&s.prot.state_dir);
    // a refused import (a wrong passphrase) keeps the upload for another try
    let r = stage_selection(&s, &who, path.clone(), tmp, Some(passphrase), sel).await?;
    let _ = tokio::fs::remove_file(&path).await;
    audit(&who, &format!("settings file imported: {} staged", summary(&r)));
    Ok(Json(r))
}

/// `DELETE /v1/backup/config/import/{id}`.
pub(super) async fn import_delete(State(st): State<RsState>, h: HeaderMap, Path(id): Path<String>) -> Res<StatusCode> {
    let (s, _who) = (svc(&st)?, user(&h)?);
    let path = upload_path(&s.prot.state_dir, &id)?;
    match tokio::fs::remove_file(&path).await {
        Ok(()) => Ok(StatusCode::NO_CONTENT),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Err(expired()),
        Err(e) => Err(Error::internal(e)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rynas_api_types::backup::settings::{SettingGroup, group_of};

    /// Every key a full rynasd registers (`main.rs`, the hardware modules included) has its
    /// setting group: none falls in `Other`.
    #[test]
    fn every_registered_key_has_a_group() {
        let keys = [
            rynas_config::HOSTNAME_KEY,
            rynas_config::MODEL_NAME_KEY,
            rynas_api_types::HOMES_KEY,
            rynas_services::users::USERS_KEY,
            rynas_services::SHARES_KEY,
            rynas_storage::domain::VOLUMES_KEY,
            rynas_storage::imports::IMPORTS_KEY,
            rynas_storage::domain::TUNING_KEY,
            rynas_btrfs::domain::SNAPSHOTS_KEY,
            rynas_api_types::backup::BACKUP_KEY,
            rynas_api_types::dedup::DEDUP_KEY,
            rynas_scheduler::SCHEDULER_KEY,
            rynas_api_types::scheduler::MAINTENANCE_KEY,
            rynas_power::POWER_KEY,
            rynas_net::rescue::RESCUE_KEY,
            rynas_updates::AUTO_KEY,
            rynas_updates::KERNEL_KEY,
            rynas_api_types::space::SPACE_KEY,
            rynas_api_types::TRUST_KEY,
            rynas_hw_synology::domain::SYNOLOGY_KEY,
            rynas_hw_qnap::domain::QNAP_KEY,
            crate::ups::UPS_KEY,
            crate::ups_setup::DEVICE_KEY,
            crate::ups_netserver::NETSERVER_KEY,
            crate::removable::REMOVABLE_KEY,
            crate::docker::DOCKER_KEY,
            rynas_api_types::wol::WOL_KEY,
            crate::web_access::WEB_ACCESS_KEY,
        ];
        let other: Vec<&str> = keys.into_iter().filter(|k| group_of(k) == SettingGroup::Other).collect();
        assert!(other.is_empty(), "keys without a setting group: {other:?}");
        assert_eq!(group_of(rynas_services::SHARES_KEY), SettingGroup::Shares);
        assert_eq!(group_of(rynas_net::rescue::RESCUE_KEY), SettingGroup::Network);
        assert_eq!(group_of(crate::web_access::WEB_ACCESS_KEY), SettingGroup::Network);
        assert_eq!(group_of(rynas_storage::domain::TUNING_KEY), SettingGroup::Hardware);
    }

    fn archive_with_secrets(dir: &FsPath, pass: Option<&str>) -> PathBuf {
        let cfg = rynas_config::Config::open(
            rynas_config::ConfigOptions::new(dir.join("s"), dir.join("r")),
            Arc::new(rynas_config::MemorySystem::new("nas")),
            Vec::new(),
        )
        .unwrap();
        let out = dir.join("a.rynasbak");
        let secrets = rynas_config::archive::Secrets::from([("auth/totp/alice.json".to_string(), b"{}".to_vec())]);
        cfg.export(&out, "nas", pass.map(|p| (p, &secrets))).unwrap();
        out
    }

    #[test]
    fn a_damaged_file_and_a_wrong_passphrase_have_their_codes() {
        let dir = tempfile::tempdir().unwrap();
        let bad = dir.path().join("bad.rynasbak");
        std::fs::write(&bad, b"not an archive at all").unwrap();
        let e = open_archive(&bad, None, dir.path()).unwrap_err();
        assert_eq!(e.code(), error_codes::CONFIG_ARCHIVE_INVALID);
        // cut short: the tail is missing
        let good = archive_with_secrets(dir.path(), Some("correct horse"));
        let bytes = std::fs::read(&good).unwrap();
        let cut = dir.path().join("cut.rynasbak");
        std::fs::write(&cut, &bytes[..bytes.len() / 2]).unwrap();
        assert_eq!(open_archive(&cut, None, dir.path()).unwrap_err().code(), error_codes::CONFIG_ARCHIVE_INVALID);
        // the right file, the wrong passphrase
        let e = open_archive(&good, Some("wrong one"), dir.path()).unwrap_err();
        assert_eq!(e.code(), error_codes::CONFIG_PASSPHRASE_WRONG);
        assert_eq!(e.3.as_deref(), Some("passphrase"));
        assert!(open_archive(&good, Some("correct horse"), dir.path()).unwrap().secrets.is_some());
        // secrets asked for without the passphrase
        let sel = ConfigSelection { restore_secrets: true, ..Default::default() };
        assert_eq!(open_for(&good, &sel, Some(""), dir.path()).unwrap_err().code(), error_codes::CONFIG_PASSPHRASE_WRONG);
        // not asked for: the passphrase is not needed
        assert!(open_for(&good, &ConfigSelection::default(), None, dir.path()).is_ok());
    }

    #[test]
    fn uploads_go_at_their_time_and_ids_are_checked() {
        let dir = tempfile::tempdir().unwrap();
        let up = uploads_dir(dir.path());
        std::fs::create_dir_all(&up).unwrap();
        let id = new_id().unwrap();
        let path = upload_path(dir.path(), &id).unwrap();
        std::fs::write(&path, b"x").unwrap();
        assert_eq!(waiting_upload(dir.path(), &id).unwrap(), path);
        for bad in ["", "../x", &"A".repeat(32), &"0".repeat(31)] {
            assert_eq!(upload_path(dir.path(), bad).unwrap_err().code(), error_codes::CONFIG_UPLOAD_EXPIRED);
        }
        // still waiting now, gone one hour later
        assert_eq!(sweep(&up, now_ms()), 1);
        assert!(path.exists());
        assert_eq!(sweep(&up, now_ms() + CONFIG_UPLOAD_TTL_S * 1000 + 1), 0);
        assert!(!path.exists());
        assert_eq!(waiting_upload(dir.path(), &id).unwrap_err().code(), error_codes::CONFIG_UPLOAD_EXPIRED);
    }
}
