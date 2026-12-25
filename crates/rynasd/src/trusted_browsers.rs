//! Remembered browsers of the system accounts ([`rynas_auth::trusted`]): the setting (config
//! key `auth.trust`, [`TrustSettings`]), rynasd's internal routes for rynas-web, and the
//! revocations rynasd alone sees: a password changed through rynas, an account removed or
//! locked, the setting turned off.
//!
//! The store is the TOTP manager's (`<state>/auth/trusted/<user>.json`); TOTP turned off or set
//! up again forgets a user's browsers there.

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, OnceLock, Weak};

use axum::extract::rejection::JsonRejection;
use axum::extract::{Path, Query, State};
use axum::http::HeaderMap;
use axum::routing::{get, post};
use axum::{Json, Router};
use rynas_api_types::{DEFAULT_REMEMBER_DAYS, MAX_REMEMBER_DAYS, TRUST_KEY, TrustRevoked, TrustSettings};
use rynas_auth::ipc::{AccountState, TrustCheck, TrustChecked, TrustRequest, TrustRevoke};
use rynas_auth::totp::TotpManager;
use rynas_auth::trusted::{TrustGranted, TrustedRecord};
use rynas_auth::valid_username;
use rynas_config::{Applier, ApplyCtx, Invalid, ManagedFile};
use serde::Deserialize;
use serde_json::Value;

use crate::devices::Account;
use crate::error::Error;
use crate::ops::{Ops, user};

type Res<T> = Result<T, Error>;

/// The setting applied now (days, 0 = off).
static DAYS: AtomicU32 = AtomicU32::new(DEFAULT_REMEMBER_DAYS);

/// The running store and the account check, for the revocations of other modules.
struct Running {
    totp: Weak<TotpManager>,
    account: Box<dyn Fn(&str) -> Account + Send + Sync>,
}

static RUNNING: OnceLock<Running> = OnceLock::new();

/// Makes `totp` the store the revocations go to, with the account check (PAM) of
/// [`users_changed`] (rynasd's start).
pub fn set_running(totp: &Arc<TotpManager>, account: impl Fn(&str) -> Account + Send + Sync + 'static) {
    let _ = RUNNING.set(Running {
        totp: Arc::downgrade(totp),
        account: Box::new(account),
    });
}

fn running() -> Option<(Arc<TotpManager>, &'static Running)> {
    let r = RUNNING.get()?;
    Some((r.totp.upgrade()?, r))
}

fn audit(msg: std::fmt::Arguments) {
    tracing::info!(target: "rynas::audit", "trusted browsers: {msg}");
}

/// Forgets every browser of `user`, logged with `why`.
fn forget(totp: &TotpManager, user: &str, why: &str) {
    match totp.trusted().revoke(user, None) {
        Ok(0) => {}
        Ok(n) => audit(format_args!("{n} of {user} forgotten ({why})")),
        Err(e) => tracing::error!("trusted browsers of {user} not forgotten ({why}): {e}"),
    }
}

/// The days of the setting now.
pub fn remember_days() -> u32 {
    DAYS.load(Ordering::Relaxed)
}

fn settings_of(v: Option<&Value>) -> Result<TrustSettings, Invalid> {
    let s: TrustSettings = match v {
        Some(v) => serde_json::from_value(v.clone()).map_err(|e| Invalid::from(format!("invalid auth.trust document: {e}")))?,
        None => TrustSettings::default(),
    };
    if s.remember_days > MAX_REMEMBER_DAYS {
        return Err(Invalid::from(format!("remember_days: at most {MAX_REMEMBER_DAYS}")));
    }
    Ok(s)
}

/// The setting applied at start (the domain only hands over later applies).
pub fn init(cfg: &rynas_config::Config) {
    let s = cfg
        .applied(TRUST_KEY)
        .ok()
        .flatten()
        .and_then(|v| settings_of(Some(&v)).ok())
        .unwrap_or_default();
    DAYS.store(s.remember_days, Ordering::Relaxed);
}

/// `auth.trust`: no file; an apply sets the days, and turning it off forgets every browser
/// remembered so far.
pub struct TrustDomain;

impl Applier for TrustDomain {
    fn key(&self) -> &str {
        TRUST_KEY
    }

    fn validate(&self, value: Value) -> Result<Value, Invalid> {
        let s = settings_of(Some(&value))?;
        serde_json::to_value(s).map_err(|e| e.to_string().into())
    }

    fn render(&self, _value: &Value, _ctx: &ApplyCtx) -> Result<Vec<ManagedFile>, String> {
        Ok(Vec::new())
    }

    fn reload(&self, value: Option<&Value>, ctx: &ApplyCtx) -> Result<(), String> {
        let s = settings_of(value).map_err(|e| e.message)?;
        let before = DAYS.swap(s.remember_days, Ordering::Relaxed);
        (ctx.log)(&format!("remembered browsers: {} days", s.remember_days));
        if s.remember_days == 0
            && before != 0
            && let Some((totp, _)) = running()
        {
            for u in totp.trusted().users().unwrap_or_default() {
                forget(&totp, &u, "remembering browsers turned off");
            }
        }
        Ok(())
    }
}

/// A user's password was changed through rynas: their browsers are forgotten (blocking).
pub fn password_changed(user: &str) {
    if let Some((totp, _)) = running() {
        forget(&totp, user, "password changed");
    }
}

/// rynas deleted the account `user`: its TOTP record and remembered browsers go, else a new
/// account with the same name would be asked for the old one's codes (blocking).
pub fn account_removed(user: &str) {
    let Some((totp, _)) = running() else { return };
    match totp.forget_account(user) {
        Ok(true) => tracing::info!(target: "rynas::audit", "TOTP of {user} removed (account removed)"),
        Ok(false) => {}
        Err(e) => tracing::error!("TOTP of {user} not removed with the account: {e}"),
    }
}

/// The users' configuration was applied: the browsers of accounts that are gone or locked
/// are forgotten (blocking: PAM, NSS; the apply task's blocking thread). An account whose
/// check fails keeps them: its sign-in fails at the password anyway.
pub fn users_changed() {
    let Some((totp, r)) = running() else { return };
    for u in totp.trusted().users().unwrap_or_default() {
        match (r.account)(&u) {
            Account::Gone => forget(&totp, &u, "account removed"),
            Account::Disabled => forget(&totp, &u, "account disabled"),
            Account::Ok | Account::Unknown => {}
        }
    }
}

// ---------------------------------------------------------------------------------------------
// routes
// ---------------------------------------------------------------------------------------------

/// `GET|PUT /v1/auth/trust-settings` (the setting; also read by rynas-web at each sign-in that
/// needs it, without a user).
pub fn settings_router(ops: Option<Arc<Ops>>) -> Router {
    Router::new()
        .route("/v1/auth/trust-settings", get(settings_get).put(settings_put))
        .with_state(ops)
}

async fn settings_get() -> Json<TrustSettings> {
    Json(TrustSettings {
        remember_days: remember_days(),
    })
}

async fn settings_put(
    State(ops): State<Option<Arc<Ops>>>,
    h: HeaderMap,
    body: Result<Json<TrustSettings>, JsonRejection>,
) -> Res<Json<TrustSettings>> {
    let who = user(&h)?;
    let Json(s) = body?;
    if s.remember_days > MAX_REMEMBER_DAYS {
        return Err(Error::invalid("remember_days", format!("at most {MAX_REMEMBER_DAYS}")));
    }
    let ops = ops.ok_or_else(|| Error::internal("configuration not enabled in this rynasd"))?;
    let comment = format!("Remembered browsers: {} days", s.remember_days);
    let w = who.clone();
    tokio::task::spawn_blocking(move || {
        ops.config.apply_update(&w, TRUST_KEY, &comment, &|l| tracing::info!("auth.trust: {l}"), |_| {
            serde_json::to_value(s).map(Some).map_err(|e| e.to_string())
        })
    })
    .await
    .map_err(Error::internal)??;
    audit(format_args!("{who} set remembering browsers to {} days", s.remember_days));
    Ok(Json(TrustSettings {
        remember_days: remember_days(),
    }))
}

/// rynasd's internal routes of the remembered browsers (`/v1/totp/{user}/trust…`) and of the
/// accounts behind the web sessions (`/v1/accounts/{user}/state`).
pub fn internal_router(totp: Arc<TotpManager>) -> Router {
    Router::new()
        .route("/v1/accounts/{user}/state", get(account_state))
        .route("/v1/totp/{user}/trust", post(trust))
        .route("/v1/totp/{user}/trusted", get(list))
        .route("/v1/totp/{user}/trusted/check", post(check))
        .route("/v1/totp/{user}/trusted/revoke", post(revoke))
        .with_state(totp)
}

fn checked(user: &str) -> Res<()> {
    if valid_username(user) { Ok(()) } else { Err(Error::bad_request("invalid user name")) }
}

/// The store works on files: on the blocking pool.
async fn blocking<T: Send + 'static>(f: impl FnOnce() -> Res<T> + Send + 'static) -> Res<T> {
    tokio::task::spawn_blocking(f).await.map_err(Error::internal)?
}

/// `account` (PAM) and the groups of a signed-in user as rynas-web needs them: a failed check
/// says nothing, so an NSS or PAM hiccup signs nobody out.
fn state_of(account: Account, groups: impl FnOnce() -> Result<Option<Vec<String>>, String>) -> AccountState {
    match account {
        Account::Gone | Account::Disabled => AccountState { closed: true, groups: None },
        Account::Ok => match groups() {
            Ok(Some(g)) => AccountState { closed: false, groups: Some(g) },
            Ok(None) => AccountState { closed: true, groups: None },
            Err(_) => AccountState::default(),
        },
        Account::Unknown => AccountState::default(),
    }
}

async fn account_state(Path(u): Path<String>) -> Res<Json<AccountState>> {
    checked(&u)?;
    // PAM and NSS block
    blocking(move || {
        let Some((_, r)) = running() else { return Ok(Json(AccountState::default())) };
        Ok(Json(state_of((r.account)(&u), || crate::groups::user_groups_checked(&u))))
    })
    .await
}

async fn trust(
    State(totp): State<Arc<TotpManager>>,
    Path(u): Path<String>,
    body: Result<Json<TrustRequest>, JsonRejection>,
) -> Res<Json<Option<TrustGranted>>> {
    checked(&u)?;
    let Json(req) = body?;
    blocking(move || {
        let g = totp
            .trusted()
            .trust(&u, &req.client, req.days.min(MAX_REMEMBER_DAYS), req.replace.as_deref())?;
        if let Some(g) = &g {
            audit(format_args!("browser {} of {u} remembered from {}", g.id, rynas_auth::log_safe(&req.client.ip)));
        }
        Ok(Json(g))
    })
    .await
}

async fn check(
    State(totp): State<Arc<TotpManager>>,
    Path(u): Path<String>,
    body: Result<Json<TrustCheck>, JsonRejection>,
) -> Res<Json<TrustChecked>> {
    checked(&u)?;
    let Json(req) = body?;
    blocking(move || {
        let id = totp.trusted().check(&u, &req.token, &req.client, req.days.min(MAX_REMEMBER_DAYS))?;
        Ok(Json(TrustChecked { id }))
    })
    .await
}

#[derive(Deserialize)]
struct ListQuery {
    #[serde(default)]
    days: u32,
}

async fn list(
    State(totp): State<Arc<TotpManager>>,
    Path(u): Path<String>,
    Query(q): Query<ListQuery>,
) -> Res<Json<Vec<TrustedRecord>>> {
    checked(&u)?;
    blocking(move || Ok(Json(totp.trusted().list(&u, q.days.min(MAX_REMEMBER_DAYS))?))).await
}

async fn revoke(
    State(totp): State<Arc<TotpManager>>,
    Path(u): Path<String>,
    body: Result<Json<TrustRevoke>, JsonRejection>,
) -> Res<Json<TrustRevoked>> {
    checked(&u)?;
    let Json(req) = body?;
    blocking(move || {
        let n = totp.trusted().revoke(&u, req.id.as_deref())?;
        Ok(Json(TrustRevoked { revoked: n as u32 }))
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_definite_answers_close_an_account() {
        let admin = || Ok(Some(vec!["rynas-admin".to_string()]));
        assert!(state_of(Account::Gone, admin).closed);
        assert!(state_of(Account::Disabled, admin).closed);
        assert_eq!(state_of(Account::Unknown, admin), AccountState::default());
        assert_eq!(state_of(Account::Ok, || Err("directory down".into())), AccountState::default());
        let s = state_of(Account::Ok, admin);
        assert_eq!((s.closed, s.groups), (false, Some(vec!["rynas-admin".to_string()])));
    }

    #[test]
    fn the_setting_is_checked() {
        assert_eq!(settings_of(None).unwrap().remember_days, DEFAULT_REMEMBER_DAYS);
        assert_eq!(settings_of(Some(&serde_json::json!({"remember_days": 0}))).unwrap().remember_days, 0);
        assert!(settings_of(Some(&serde_json::json!({"remember_days": 366}))).is_err());
        assert!(settings_of(Some(&serde_json::json!({"days": 3}))).is_err());
        assert_eq!(
            TrustDomain.validate(serde_json::json!({"remember_days": 7})).unwrap(),
            serde_json::json!({"remember_days": 7})
        );
    }
}
