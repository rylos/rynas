//! B6 (part 1): a NAS job's recovery kit and its repository's keys (`docs/backup/plan.md`
//! "B6 (part 1) API").
//!
//! - The recovery kit: the job's repository for stock restic ([`kit_location`]: `-r`, the
//!   destination's variables, options and files), rynas' own repository password and the
//!   job's tag. After a recent sign-in only (403 `reauth_required`, told by rynas-web's fresh
//!   header); audited; [`RecoveryState::kit_ms`] in the job's status.
//! - Keys: the list (`current`: rynas' own for this job, `in_use`: another job's or an added
//!   repository's, by their passwords), a key added for an administrator or an offline
//!   copy (generated password shown once, recent sign-in), a key removed (never rynas'
//!   own, another job's, nor the last one), and rynas' own password changed. Every change
//!   holds the repository's lock ([`reserve`]); the list is a read and does not (as restic's
//!   `key list`), so it also answers during a long backup.
//! - Changing rynas' password, crash-safe: the key it opens with now is noted; a new key is
//!   added and opened; the sealed password of every applied job (and added repository) on
//!   that repository that used the old one is switched in one apply; only then the old key
//!   is removed. Stopped in between, the repository keeps an extra key (listed, removable)
//!   and every job opens it.

use std::sync::Arc;

use axum::Json;
use axum::extract::rejection::JsonRejection;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use rynas_api_types::backup::{
    BACKUP_KEY, BackupConfig, BackupJob, JobRecoveryKit, KEY_LABEL_MAX, KeyAddRequest, KeyCreated, RecoveryKitRequest,
    RecoveryState, RepositoryKey, WorkerEvent, WorkerOp,
};
use rynas_api_types::error_codes;
use rynas_backup::recovery::kit_location;
use rynas_backup::repo::generate_password;
use rynas_backup::{JobSecrets, job_tag, repo_key, status};

use super::{
    ResticSvc, RsState, applied_job, audit, check_name, hostname, json_body, read_op_in, repositories, reserve, seal,
    short, svc, unseal,
};
use crate::error::created;
use crate::ops::{Error, Res, user};
use crate::protection::{blocking, conflict, invalid, not_found};
use crate::services::from_value;

/// The user name of rynas' own keys.
const RYNAS_USER: &str = "rynas";

/// A sign-in within the re-authentication window, told by rynas-web (never by a client).
fn fresh(h: &HeaderMap, what: &str) -> Res<()> {
    if h.get(rynas_auth::ipc::AUTH_FRESH_HEADER).is_some_and(|v| v == "1") {
        Ok(())
    } else {
        Err(Error::new(
            StatusCode::FORBIDDEN,
            error_codes::REAUTH_REQUIRED,
            format!("{what} needs a recent sign-in: sign in again"),
        ))
    }
}

async fn job_of(s: &Arc<ResticSvc>, name: &str) -> Res<(BackupJob, JobSecrets)> {
    let (s2, n) = (s.clone(), name.to_string());
    blocking(&s.prot, move |_| applied_job(&s2, &n)).await
}

/// The repository passwords other than `own` that rynas uses on the repository of `job`:
/// the other applied jobs' and the added repositories'.
fn other_passwords(s: &ResticSvc, job: &BackupJob, own: &str) -> Res<Vec<String>> {
    let key = repo_key(&job.destination);
    let b: BackupConfig = from_value(s.prot.ops.config.applied(BACKUP_KEY)?)?;
    let mut out: Vec<String> = b
        .jobs
        .iter()
        .filter(|j| j.name != job.name && repo_key(&j.destination) == key)
        .filter_map(|j| unseal(s, j).ok())
        .map(|sec| sec.repository_password)
        .collect();
    out.extend(repositories::passwords_at(s, &key));
    out.retain(|p| !p.is_empty() && p != own);
    out.sort();
    out.dedup();
    Ok(out)
}

async fn others_of(s: &Arc<ResticSvc>, job: &BackupJob, own: &str) -> Res<Vec<String>> {
    let (s2, j, o) = (s.clone(), job.clone(), own.to_string());
    blocking(&s.prot, move |_| other_passwords(&s2, &j, &o)).await
}

/// The keys of the repository of `job`, opened with `sec`.
async fn list(s: &Arc<ResticSvc>, job: &BackupJob, sec: &JobSecrets, others: Vec<String>) -> Res<Vec<RepositoryKey>> {
    match read_op_in(s, job, sec, WorkerOp::ListKeys { passwords: others }).await? {
        WorkerEvent::Keys { list } => Ok(list),
        _ => Err(Error::internal("unexpected answer of the backup worker")),
    }
}

/// Adds a key with `password`; its id.
async fn add(s: &Arc<ResticSvc>, job: &BackupJob, sec: &JobSecrets, password: &str, label: &str, who: &str) -> Res<String> {
    let op = WorkerOp::AddLabelledKey {
        password: password.to_string(),
        hostname: label.to_string(),
        username: who.to_string(),
    };
    match read_op_in(s, job, sec, op).await? {
        WorkerEvent::KeyAdded { id } => Ok(id),
        _ => Err(Error::internal("unexpected answer of the backup worker")),
    }
}

async fn remove(s: &Arc<ResticSvc>, job: &BackupJob, sec: &JobSecrets, id: &str) -> Res<()> {
    match read_op_in(s, job, sec, WorkerOp::RemoveKey { id: id.to_string() }).await? {
        WorkerEvent::KeyRemoved => Ok(()),
        _ => Err(Error::internal("unexpected answer of the backup worker")),
    }
}

/// Changes the recovery record in the status of `job` (written at once).
fn note_recovery(s: &ResticSvc, job: &str, f: impl FnOnce(&mut RecoveryState)) {
    let mut st = status::read(&s.prot.state_dir, job);
    let mut r = st.recovery.take().unwrap_or_default();
    f(&mut r);
    st.recovery = Some(r);
    if let Err(e) = status::write(&s.prot.state_dir, job, &st) {
        tracing::warn!("backup {job}: recovery state not written: {e}");
    }
}

/// The kit of `job` with its secrets `sec`.
pub(super) fn kit_of(job: &BackupJob, sec: &JobSecrets, include_secrets: bool, now_ms: u64) -> JobRecoveryKit {
    let loc = kit_location(&job.destination, sec, &job.name, include_secrets);
    JobRecoveryKit {
        job: job.name.clone(),
        description: job.description.clone(),
        nas: hostname(),
        destination_kind: job.destination.kind().to_string(),
        destination: job.destination.summary(),
        repository: loc.repository,
        env: loc.env,
        options: loc.options,
        files: loc.files,
        notes: loc.notes,
        password: sec.repository_password.clone(),
        tag: job_tag(&job.name),
        created_ms: now_ms,
    }
}

/// A JSON body that may be left out (then the defaults).
fn optional_body<T: Default + serde::de::DeserializeOwned>(b: &[u8]) -> Res<T> {
    if b.iter().all(u8::is_ascii_whitespace) {
        return Ok(T::default());
    }
    serde_json::from_slice(b)
        .map_err(|e| Error::new(StatusCode::BAD_REQUEST, error_codes::INVALID_JSON, format!("the body is not valid JSON: {e}")))
}

/// `POST /v1/backup/restic/jobs/{name}/recovery-kit`.
pub(super) async fn recovery_kit(
    State(st): State<RsState>,
    h: HeaderMap,
    Path(name): Path<String>,
    body: axum::body::Bytes,
) -> Res<Json<JobRecoveryKit>> {
    let (s, who) = (svc(&st)?, user(&h)?);
    check_name(&name)?;
    let req: RecoveryKitRequest = optional_body(&body)?;
    fresh(&h, "the recovery kit")?;
    let (job, sec) = job_of(&s, &name).await?;
    if sec.repository_password.is_empty() {
        return Err(not_found(format!("the repository password of job {name}")));
    }
    let now = rynas_tasks::now_ms();
    let kit = kit_of(&job, &sec, req.include_destination_secrets, now);
    let (s2, n) = (s.clone(), name.clone());
    blocking(&s.prot, move |_| {
        note_recovery(&s2, &n, |r| r.kit_ms = Some(now));
        Ok(())
    })
    .await?;
    let with = if req.include_destination_secrets { " with the destination's secrets" } else { "" };
    audit(&who, &format!("recovery kit of job {name} shown{with}"));
    Ok(Json(kit))
}

/// `GET /v1/backup/restic/jobs/{name}/keys`.
pub(super) async fn keys(State(st): State<RsState>, Path(name): Path<String>) -> Res<Json<Vec<RepositoryKey>>> {
    let s = svc(&st)?;
    check_name(&name)?;
    let (job, sec) = job_of(&s, &name).await?;
    let others = others_of(&s, &job, &sec.repository_password).await?;
    list(&s, &job, &sec, others).await.map(Json)
}

fn check_label(l: &str) -> Res<String> {
    let l = l.trim();
    if l.is_empty() || l.chars().count() > KEY_LABEL_MAX || l.chars().any(char::is_control) {
        return Err(Error::invalid("label", format!("1 to {KEY_LABEL_MAX} characters, no control characters")));
    }
    Ok(l.to_string())
}

/// `POST /v1/backup/restic/jobs/{name}/keys`.
pub(super) async fn key_add(
    State(st): State<RsState>,
    h: HeaderMap,
    Path(name): Path<String>,
    body: Result<Json<KeyAddRequest>, JsonRejection>,
) -> Res<Response> {
    let (s, who) = (svc(&st)?, user(&h)?);
    check_name(&name)?;
    let label = check_label(&json_body(body)?.label)?;
    fresh(&h, "a new key")?;
    let (job, sec) = job_of(&s, &name).await?;
    let _busy = reserve(&s, &job)?;
    let password = generate_password().map_err(Error::internal)?;
    let id = add(&s, &job, &sec, &password, &label, &who).await?;
    audit(&who, &format!("key {} ({label}) added to the repository of job {name}", short(&id)));
    let key = RepositoryKey {
        id: id.clone(),
        hostname: label,
        username: who,
        created_ms: Some(rynas_tasks::now_ms()),
        current: false,
        in_use: false,
    };
    Ok(created(&format!("/api/v1/backup/restic/jobs/{name}/keys"), &id, KeyCreated { key, password }))
}

fn check_key_id(id: &str) -> Res<()> {
    if id.len() == 64 && id.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)) {
        Ok(())
    } else {
        Err(invalid(format!("invalid key id {id:?}")))
    }
}

/// `DELETE /v1/backup/restic/jobs/{name}/keys/{id}`.
pub(super) async fn key_remove(
    State(st): State<RsState>,
    h: HeaderMap,
    Path((name, id)): Path<(String, String)>,
) -> Res<StatusCode> {
    let (s, who) = (svc(&st)?, user(&h)?);
    check_name(&name)?;
    check_key_id(&id)?;
    let (job, sec) = job_of(&s, &name).await?;
    let _busy = reserve(&s, &job)?;
    let others = others_of(&s, &job, &sec.repository_password).await?;
    let keys = list(&s, &job, &sec, others).await?;
    let k = keys.iter().find(|k| k.id == id).ok_or_else(|| not_found(format!("key {}", short(&id))))?;
    if k.current || k.in_use {
        return Err(conflict(
            error_codes::BACKUP_KEY_IN_USE,
            format!("rynas opens the repository with key {}: it cannot be removed", short(&id)),
        ));
    }
    if keys.len() < 2 {
        return Err(conflict(error_codes::BACKUP_KEY_IN_USE, "the last key of a repository cannot be removed"));
    }
    remove(&s, &job, &sec, &id).await?;
    audit(&who, &format!("key {} ({}) removed from the repository of job {name}", short(&id), k.hostname));
    Ok(StatusCode::NO_CONTENT)
}

/// Seals `new` as the repository password of every applied job on repository `key` whose
/// password is `old` (one apply); the names of the jobs changed.
fn switch_password(s: &ResticSvc, who: &str, job: &str, key: &str, old: &str, new: &str) -> Res<Vec<String>> {
    let mut names = Vec::new();
    let comment = format!("backup job {job}: new repository password");
    s.prot.ops.config.apply_update(who, BACKUP_KEY, &comment, &|l| tracing::info!("backup: {l}"), |cur| {
        let mut b: BackupConfig = serde_json::from_value(cur.ok_or("no backup job is applied")?).map_err(|e| e.to_string())?;
        for j in b.jobs.iter_mut().filter(|j| repo_key(&j.destination) == key) {
            // the job's own secrets (never the overlay of refreshed tokens: it stays as it is)
            let Ok(mut own) = unseal(s, j) else { continue };
            if own.repository_password != old {
                continue;
            }
            own.repository_password = new.to_string();
            j.sealed = Some(seal(s, &own).map_err(|e| e.2)?);
            names.push(j.name.clone());
        }
        if !names.iter().any(|n| n == job) {
            return Err(format!("backup job {job} changed meanwhile"));
        }
        serde_json::to_value(&b).map(Some).map_err(|e| e.to_string())
    })?;
    Ok(names)
}

/// `POST /v1/backup/restic/jobs/{name}/keys/rotate`: a new password for rynas' own key; the
/// answer is the new recovery kit (without the destination's secrets).
pub(super) async fn rotate(State(st): State<RsState>, h: HeaderMap, Path(name): Path<String>) -> Res<Json<JobRecoveryKit>> {
    let (s, who) = (svc(&st)?, user(&h)?);
    check_name(&name)?;
    fresh(&h, "a new repository password")?;
    // run to the end even when the caller goes away (a proxy's deadline, a closed page): the
    // steps after the apply (the old key removed, the status, the audit) are never skipped
    tokio::spawn(rotate_run(s, who, name))
        .await
        .map_err(|e| Error::internal(format!("the password change stopped: {e}")))?
}

/// The steps of [`rotate`] (see the module's documentation).
async fn rotate_run(s: Arc<ResticSvc>, who: String, name: String) -> Res<Json<JobRecoveryKit>> {
    let (job, sec) = job_of(&s, &name).await?;
    let _busy = reserve(&s, &job)?;
    let old = sec.repository_password.clone();
    // 1. the key rynas opens the repository with now
    let before = list(&s, &job, &sec, Vec::new()).await?;
    let old_id = before
        .iter()
        .find(|k| k.current)
        .map(|k| k.id.clone())
        .ok_or_else(|| Error::internal("the repository did not say which key opened it"))?;
    // 2. a new key, 3. that opens the repository
    let new = generate_password().map_err(Error::internal)?;
    let new_id = add(&s, &job, &sec, &new, &hostname(), RYNAS_USER).await?;
    let new_sec = JobSecrets {
        repository_password: new.clone(),
        ..sec.clone()
    };
    let undo = |e: Error| {
        let (s, job, sec, id) = (s.clone(), job.clone(), sec.clone(), new_id.clone());
        async move {
            if let Err(u) = remove(&s, &job, &sec, &id).await {
                tracing::warn!("backup {}: the new key {} stays in the repository: {}", job.name, short(&id), u.2);
            }
            e
        }
    };
    match list(&s, &job, &new_sec, Vec::new()).await {
        Ok(l) if l.iter().any(|k| k.current && k.id == new_id) => {}
        Ok(_) => return Err(undo(Error::internal("the new key does not open the repository")).await),
        Err(e) => return Err(undo(e).await),
    }
    // 4. every job (and added repository) on this repository that used the old password
    let switched = {
        let (s2, w, n, k, o, p) = (s.clone(), who.clone(), name.clone(), repo_key(&job.destination), old.clone(), new.clone());
        blocking(&s.prot, move |_| {
            let names = switch_password(&s2, &w, &n, &k, &o, &p)?;
            if let Err(e) = repositories::reseal_password(&s2, &k, &o, &p) {
                tracing::warn!("backup: added repositories at the repository of {n} keep the old password: {}", e.2);
            }
            Ok(names)
        })
        .await
    };
    let switched = match switched {
        Ok(n) => n,
        Err(e) => {
            // the new key goes only when the applied job surely still holds the old password
            // (never when the apply may have gone through: then the new key is the one it opens with)
            return match job_of(&s, &name).await {
                Ok((_, now)) if now.repository_password == old => Err(undo(e).await),
                _ => {
                    tracing::warn!("backup {name}: the password change ended unclearly: both keys stay in the repository");
                    Err(e)
                }
            };
        }
    };
    // 5. the old key goes, unless something of this NAS still opens with it (or that is unknown)
    let old_kept = |why: &str| tracing::warn!("backup {name}: the old key {} stays in the repository: {why}", short(&old_id));
    match others_of(&s, &job, &new).await {
        Err(e) => old_kept(&e.2),
        Ok(others) => match list(&s, &job, &new_sec, others).await {
            Ok(l) if l.iter().any(|k| k.id == old_id && !k.current && !k.in_use) => {
                if let Err(e) = remove(&s, &job, &new_sec, &old_id).await {
                    old_kept(&e.2);
                }
            }
            Ok(_) => old_kept("still in use"),
            Err(e) => old_kept(&e.2),
        },
    }
    let now = rynas_tasks::now_ms();
    {
        let (s2, n, all) = (s.clone(), name.clone(), switched.clone());
        blocking(&s.prot, move |_| {
            for j in &all {
                note_recovery(&s2, j, |r| {
                    r.password_changed_ms = Some(now);
                    // the kit this answer carries is shown now; the others' kits are stale
                    r.kit_ms = (*j == n).then_some(now);
                });
            }
            Ok(())
        })
        .await?;
    }
    let also = switched.iter().filter(|j| **j != name).cloned().collect::<Vec<_>>();
    let also = if also.is_empty() { String::new() } else { format!(" (also jobs {})", also.join(", ")) };
    audit(&who, &format!("repository password of job {name} changed{also}"));
    Ok(Json(kit_of(&job, &new_sec, false, now)))
}
