//! The rsync service endpoints (`/v1/services/rsync`, administrators only; see
//! [`rynas_services::rsync`] and `docs/phase2/rsync.md`):
//!
//! - `GET` / `PUT /v1/services/rsync`: the settings (`PUT` stages a change of the `shares`
//!   key, like SMB and NFS), whether the socket listens, the modules with each rsync user's
//!   effective access, the rsync accounts (password set or not, never the password) and the
//!   problems (reachable from the internet, Debian's daemon on the port, SSH off, users
//!   without a password);
//! - `POST /v1/services/rsync/password/{user}`: sets (or generates, shown once) the user's
//!   rsync password; `POST …/remove` removes it. Immediate, not staged: the password never
//!   enters the configuration store, revisions or exports; it lives only in
//!   `/etc/rynas/rsyncd.secrets` (root, 0600), because rsync's daemon authentication needs
//!   it in clear. Audited.

use axum::Json;
use axum::extract::rejection::JsonRejection;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use rynas_api_types::{
    EffectiveAccess, RsyncAccount, RsyncModuleUser, RsyncModuleView, RsyncPasswordResult, RsyncPasswordSet,
    RsyncProblem, RsyncProblemCode, RsyncSettings, RsyncState, SharesConfig, UsersConfig, error_codes,
};
use rynas_services::perm::{Principal, effective};
use rynas_services::rsync;
use rynas_services::{SHARES_KEY, USERS_KEY};

use super::{Services, SvcState, blocking, conflict, docs, internal, json_body, not_found, stage_shares, svc, unit_running};
use crate::ops::{Error, Res, user};

/// The groups of each user of the system (primary and supplementary), read once.
fn groups_of(s: &Services) -> Res<impl Fn(&str) -> Vec<String>> {
    let acc = s.users.accounts();
    let users = acc.users().map_err(internal)?;
    let groups = acc.groups().map_err(internal)?;
    Ok(move |u: &str| {
        let primary = users.iter().find(|x| x.name == u).map(|x| x.gid);
        groups
            .iter()
            .filter(|g| Some(g.gid) == primary || g.members.iter().any(|m| m == u))
            .map(|g| g.name.clone())
            .collect()
    })
}

pub(super) fn rsync_state(s: &Services, owner: &str) -> Res<RsyncState> {
    let c = &s.ops.config;
    let (eff, cur, _): (SharesConfig, SharesConfig, _) = docs(c, owner, SHARES_KEY)?;
    let (_, users, _): (UsersConfig, UsersConfig, _) = docs(c, owner, USERS_KEY)?;
    let root = c.options().root.clone();
    let secrets = rsync::read_secrets(&root);
    let rsync_users: Vec<&rynas_api_types::LocalUser> = users.users.iter().filter(|u| u.rsync).collect();
    let groups = groups_of(s)?;
    let modules = s
        .shares
        .rsync_modules(&cur, &|_, _| {})
        .into_iter()
        .map(|sh| RsyncModuleView {
            share: sh.name.clone(),
            path: sh.path.clone(),
            rsync: sh.rsync.clone(),
            users: rsync_users
                .iter()
                .filter_map(|u| {
                    let mut access = effective(&sh.name, &sh.permissions, Principal::User(&u.name), &groups(&u.name)).access;
                    if access == EffectiveAccess::Rw && sh.rsync.read_only {
                        access = EffectiveAccess::Ro;
                    }
                    (access != EffectiveAccess::None).then(|| RsyncModuleUser { user: u.name.clone(), access })
                })
                .collect(),
        })
        .collect();
    let accounts: Vec<RsyncAccount> = rsync_users
        .iter()
        .map(|u| RsyncAccount { user: u.name.clone(), password_set: secrets.contains_key(&u.name), disabled: u.disabled })
        .collect();
    let listening = unit_running(s, rsync::SOCKET);
    let installed = std::path::Path::new(rsync::RSYNC_BIN).exists();
    let a = &cur.rsync;
    let mut problems = Vec::new();
    if (a.enabled || a.ssh) && !installed {
        problems.push(RsyncProblem { code: RsyncProblemCode::NotInstalled, subject: None });
    }
    if a.enabled && s.shares.rsync_open_to_internet() {
        problems.push(RsyncProblem { code: RsyncProblemCode::Internet, subject: None });
    }
    if a.enabled && !listening && unit_running(s, rsync::DEBIAN_UNIT) {
        problems.push(RsyncProblem { code: RsyncProblemCode::PortBusy, subject: Some(rsync::DEBIAN_UNIT.into()) });
    }
    if a.ssh && !unit_running(s, rynas_services::ssh::SERVICE) {
        problems.push(RsyncProblem { code: RsyncProblemCode::SshOff, subject: None });
    }
    let missing: Vec<&str> = accounts.iter().filter(|x| !x.password_set && !x.disabled).map(|x| x.user.as_str()).collect();
    if a.enabled && !missing.is_empty() {
        problems.push(RsyncProblem { code: RsyncProblemCode::NoPassword, subject: Some(missing.join(", ")) });
    }
    Ok(RsyncState {
        pending: eff.rsync != cur.rsync,
        settings: eff.rsync,
        listening,
        installed,
        modules,
        accounts,
        problems,
        local_networks: s.shares.local_networks(),
    })
}

pub(super) async fn rsync_get(State(st): State<SvcState>, h: HeaderMap) -> Res<Json<RsyncState>> {
    let (s, owner) = (svc(&st)?, user(&h)?);
    Ok(Json(blocking(&s, move |s| rsync_state(s, &owner)).await?))
}

pub(super) async fn rsync_put(
    State(st): State<SvcState>,
    h: HeaderMap,
    body: Result<Json<RsyncSettings>, JsonRejection>,
) -> Res<Json<RsyncState>> {
    let (s, owner) = (svc(&st)?, user(&h)?);
    let v = json_body(body)?;
    tracing::info!(
        target: "rynas::audit",
        "rsync settings staged daemon={} ssh={} port={} allow_from={} by {owner}",
        v.enabled,
        v.ssh,
        v.port,
        v.allow_from.join(",")
    );
    Ok(Json(
        blocking(&s, move |s| {
            stage_shares(s, &owner, |d| {
                d.rsync = v;
                Ok(())
            })?;
            rsync_state(s, &owner)
        })
        .await?,
    ))
}

/// The user must have rsync access in the applied users (the secrets file keeps only those).
fn rsync_user(s: &Services, owner: &str, name: &str) -> Res<()> {
    let (eff, cur, _): (UsersConfig, UsersConfig, _) = docs(&s.ops.config, owner, USERS_KEY)?;
    match cur.users.iter().find(|u| u.name == name) {
        Some(u) if u.rsync => Ok(()),
        Some(_) if eff.users.iter().any(|u| u.name == name && u.rsync) => Err(conflict(
            error_codes::NOT_APPLIED,
            format!("rsync access of {name} is not applied yet: apply the pending changes first"),
        )),
        Some(_) => Err(conflict(error_codes::CONFLICT, format!("{name} has no rsync access"))),
        None => Err(not_found(format!("user {name}"))),
    }
}

pub(super) async fn rsync_password_set(
    State(st): State<SvcState>,
    h: HeaderMap,
    Path(name): Path<String>,
    body: Result<Json<RsyncPasswordSet>, JsonRejection>,
) -> Res<Json<RsyncPasswordResult>> {
    let (s, who) = (svc(&st)?, user(&h)?);
    let req = json_body(body)?;
    let (password, generated) = match req.password {
        Some(p) => {
            rsync::check_password(&p).map_err(|e| Error::invalid("password", e))?;
            (p, false)
        }
        None => (rsync::generate_password().map_err(internal)?, true),
    };
    let n = name.clone();
    let p = password.clone();
    let owner = who.clone();
    blocking(&s, move |s| {
        // no users apply between the check and the write (its cleanup would miss the new
        // line of a user losing rsync access), and the file under its lock
        s.ops.config.exclusive(|| {
            rsync_user(s, &owner, &n)?;
            let root = s.ops.config.options().root.clone();
            rsync::update_secrets(&root, |m| {
                m.insert(n.clone(), p);
            })
            .map_err(internal)
        })
    })
    .await?;
    tracing::info!(target: "rynas::audit", "rsync password {} {name} by {who}", if generated { "generated" } else { "set" });
    Ok(Json(RsyncPasswordResult { password: generated.then_some(password) }))
}

pub(super) async fn rsync_password_remove(
    State(st): State<SvcState>,
    h: HeaderMap,
    Path(name): Path<String>,
) -> Res<StatusCode> {
    let (s, who) = (svc(&st)?, user(&h)?);
    let n = name.clone();
    let removed = blocking(&s, move |s| {
        let root = s.ops.config.options().root.clone();
        rsync::update_secrets(&root, |m| m.remove(&n).is_some()).map_err(internal)
    })
    .await?;
    if !removed {
        return Err(not_found(format!("rsync password of {name}")));
    }
    tracing::info!(target: "rynas::audit", "rsync password removed {name} by {who}");
    Ok(StatusCode::NO_CONTENT)
}
