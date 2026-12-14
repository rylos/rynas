//! The login flow: rate limit, password, role, TOTP, session.

use std::net::IpAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use rynas_api_types::{LoginRequest, TotpEnrollment, UserInfo};

use crate::backend::{AuthError, Authenticator, FixedTrustPolicy, RolePolicy, TotpBackend, TotpError, TrustPolicy};
use crate::ratelimit::{LoginLimiter, RateLimitConfig};
use crate::session::{SessionConfig, SessionData, SessionId, SessionStore};
use crate::trusted::{TrustClient, TrustGranted, TrustedRecord};
use crate::{Clock, SystemClock, log_safe, random_bytes, valid_username};

/// A password backend and the TOTP store of its users.
#[derive(Clone)]
pub struct Backend {
    pub authenticator: Arc<dyn Authenticator>,
    pub totp: Arc<dyn TotpBackend>,
}

#[derive(Clone)]
pub struct AuthConfig {
    pub session: SessionConfig,
    pub rate: RateLimitConfig,
    pub policy: RolePolicy,
    /// Failed logins are answered no sooner than this after the request arrived (plus up
    /// to 100 ms of jitter), whatever the backend took.
    pub failure_floor: Duration,
    /// Host name in the TOTP account label ("user@host").
    pub host: String,
}

impl Default for AuthConfig {
    fn default() -> Self {
        Self {
            session: SessionConfig::default(),
            rate: RateLimitConfig::default(),
            policy: RolePolicy::default(),
            failure_floor: Duration::from_millis(500),
            host: "rynas".into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoginError {
    InvalidCredentials,
    TotpRequired,
    InvalidTotp,
    /// A login that needs TOTP (the restore TUI's) by an account that has not turned it on.
    TotpNotEnabled,
    RateLimited(Duration),
    Unavailable(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TotpOpError {
    Totp(TotpError),
    RateLimited(Duration),
    /// The session's realm has no backend any more (configuration changed).
    NoBackend,
}

impl From<TotpError> for TotpOpError {
    fn from(e: TotpError) -> Self {
        Self::Totp(e)
    }
}

/// The browser of a web sign-in, for its remembered-browser cookie ([`crate::trusted`]).
#[derive(Debug, Clone, Default)]
pub struct BrowserTrust {
    /// The value of its [`rynas_api_types::TRUST_COOKIE`], if it sent one.
    pub token: Option<String>,
    pub user_agent: String,
}

/// A web sign-in that succeeded.
#[derive(Debug, Clone)]
pub struct LoginOk {
    /// The session cookie's value.
    pub token: String,
    pub session: SessionData,
    /// The browser was remembered just now: its cookie.
    pub granted: Option<TrustGranted>,
    /// The remembered browser that skipped the TOTP step.
    pub trusted: Option<String>,
}

/// What [`AuthService::verify`] found.
struct Verified {
    info: UserInfo,
    totp: bool,
    granted: Option<TrustGranted>,
    trusted: Option<String>,
}

pub struct AuthService {
    backends: Vec<Backend>,
    /// How long a sign-in may remember a browser (off unless set with
    /// [`Self::with_trust_policy`]).
    trust_policy: Arc<dyn TrustPolicy>,
    sessions: SessionStore,
    pairings: crate::device::Pairings,
    limiter: LoginLimiter,
    /// The mobile devices' public routes: their own tables and log line.
    device_limiter: LoginLimiter,
    policy: RolePolicy,
    failure_floor: Duration,
    host: String,
}

impl AuthService {
    /// Backends are tried in order: a backend answering "unknown user" passes to the next.
    pub fn new(backends: Vec<Backend>, cfg: AuthConfig) -> Self {
        Self::with_clock(backends, cfg, Arc::new(SystemClock))
    }

    pub fn with_clock(backends: Vec<Backend>, cfg: AuthConfig, clock: Arc<dyn Clock>) -> Self {
        Self {
            backends,
            trust_policy: Arc::new(FixedTrustPolicy(0)),
            sessions: SessionStore::new(cfg.session, clock.clone()),
            pairings: crate::device::Pairings::new(clock.clone()),
            device_limiter: LoginLimiter::with_log(
                cfg.rate.clone(),
                clock.clone(),
                crate::ratelimit::FailureLog::Device,
            ),
            limiter: LoginLimiter::new(cfg.rate, clock),
            policy: cfg.policy,
            failure_floor: cfg.failure_floor,
            host: cfg.host,
        }
    }

    /// Where the setting of remembered browsers comes from (rynasd's configuration).
    pub fn with_trust_policy(mut self, policy: Arc<dyn TrustPolicy>) -> Self {
        self.trust_policy = policy;
        self
    }

    pub fn sessions(&self) -> &SessionStore {
        &self.sessions
    }

    /// Days a sign-in may remember a browser now (0: off).
    pub async fn remember_days(&self) -> u32 {
        self.trust_policy.remember_days().await
    }

    /// The remembered browsers of `user` in `realm` (the realm's backend), with the current
    /// setting.
    pub async fn trusted_browsers(&self, realm: &str, user: &str) -> Result<(u32, Vec<TrustedRecord>), TotpOpError> {
        let b = self.backend(realm).ok_or(TotpOpError::NoBackend)?;
        let days = self.remember_days().await;
        Ok((days, b.totp.trusted_browsers(user, days).await?))
    }

    /// Forgets one remembered browser of `user` in `realm` (`Some(id)`) or all of them.
    pub async fn revoke_trusted(&self, realm: &str, user: &str, id: Option<&str>) -> Result<usize, TotpOpError> {
        let b = self.backend(realm).ok_or(TotpOpError::NoBackend)?;
        Ok(b.totp.revoke_trusted(user, id).await?)
    }

    /// The realms of the backends, in order.
    pub fn realms(&self) -> Vec<String> {
        self.backends.iter().map(|b| b.authenticator.realm().to_string()).collect()
    }

    /// The role of a user from their groups (a mobile device's refresh), `None` when the
    /// account may not sign in.
    pub fn role_of(&self, identity: &crate::Identity) -> Option<rynas_api_types::Role> {
        self.policy.role(identity)
    }

    /// The groups whose members are administrators (sent with a device's refresh: rynasd
    /// rotates the token only for a user rynas-web will accept).
    pub fn admin_groups(&self) -> &[String] {
        &self.policy.admin_groups
    }

    /// Mobile device pairings waiting for a phone or an approval.
    pub fn pairings(&self) -> &crate::device::Pairings {
        &self.pairings
    }

    /// The failed-login limiter (sign-ins, re-authentication, the restore TUI's login).
    pub fn limiter(&self) -> &LoginLimiter {
        &self.limiter
    }

    /// The limiter of the mobile devices' public routes (claim, poll, refresh): its own
    /// per-address tables, the same delays as the sign-in, and its own fail2ban line
    /// (`device authentication failure from IP`): a phone guessing codes neither locks out
    /// the web sign-in from its address nor is banned by the sign-in filter.
    pub fn device_limiter(&self) -> &LoginLimiter {
        &self.device_limiter
    }

    /// The password (and TOTP code) of the session's own user again: the session counts as
    /// freshly authenticated ([`SessionData::auth_ms`]). The same rate limit, delay and
    /// errors as a login.
    pub async fn reauth(
        &self,
        ip: IpAddr,
        s: &SessionData,
        password: &str,
        totp: Option<&str>,
    ) -> Result<(), LoginError> {
        let req = LoginRequest {
            username: s.user.username.clone(),
            password: password.to_string(),
            totp: totp.map(str::to_string),
            remember: false,
        };
        // never a remembered browser: the code itself, whatever this browser is
        let info = self.verify(ip, &req, false, None).await?.info;
        if info.realm != s.user.realm {
            return Err(LoginError::InvalidCredentials);
        }
        self.sessions.mark_auth(&s.id);
        Ok(())
    }

    /// Whether failed logins locked the account `user` itself (a login refused by the rate
    /// limit may also come from a locked client address alone).
    pub fn user_locked(&self, user: &str) -> bool {
        self.limiter.user_locked(user)
    }

    /// Whether failed logins locked the client address `ip`.
    pub fn ip_locked(&self, ip: IpAddr) -> bool {
        self.limiter.ip_locked(ip)
    }

    fn backend(&self, realm: &str) -> Option<&Backend> {
        self.backends
            .iter()
            .find(|b| b.authenticator.realm() == realm)
    }

    async fn fail(&self, started: Instant, ip: IpAddr, user: &str, e: LoginError) -> LoginError {
        self.limiter.record_failure(ip, user);
        if !self.failure_floor.is_zero() {
            let jitter = Duration::from_millis(u64::from(random_bytes::<1>()[0]) * 100 / 255);
            tokio::time::sleep_until((started + self.failure_floor + jitter).into()).await;
        }
        e
    }

    /// Returns the cookie token and the new session (no remembered browser).
    pub async fn login(
        &self,
        ip: IpAddr,
        req: &LoginRequest,
    ) -> Result<(String, SessionData), LoginError> {
        let v = self.verify(ip, req, false, None).await?;
        Ok(self.sessions.create(v.info, v.totp))
    }

    /// A web sign-in: a remembered `browser` of the user skips the TOTP step, and a sign-in
    /// with a code and `req.remember` remembers it.
    pub async fn login_browser(
        &self,
        ip: IpAddr,
        req: &LoginRequest,
        browser: &BrowserTrust,
    ) -> Result<LoginOk, LoginError> {
        let v = self.verify(ip, req, false, Some(browser)).await?;
        let (token, session) = self.sessions.create(v.info, v.totp);
        Ok(LoginOk {
            token,
            session,
            granted: v.granted,
            trusted: v.trusted,
        })
    }

    /// Checks an administrator's password and TOTP code without opening a session: the PC
    /// restore TUI's second login (D-PCBACKUP). An account without TOTP is refused even with
    /// the right password, so a password alone never opens a PC's backups from a live system.
    pub async fn verify_admin_totp(&self, ip: IpAddr, req: &LoginRequest) -> Result<UserInfo, LoginError> {
        self.verify(ip, req, true, None).await.map(|v| v.info)
    }

    /// The checks of a login: user, password, group, then TOTP (required by the account, or by
    /// `need_totp`), which a remembered `browser` of the user skips. Returns the user, whether
    /// TOTP was checked (or skipped by a remembered browser), and the browser remembered now.
    async fn verify(
        &self,
        ip: IpAddr,
        req: &LoginRequest,
        need_totp: bool,
        browser: Option<&BrowserTrust>,
    ) -> Result<Verified, LoginError> {
        let started = Instant::now();
        let user = req.username.as_str();
        // counted in until this returns: logins sent at the same time cannot all pass the
        // check before the first of them has failed
        let _attempt = self
            .limiter
            .begin(ip, user)
            .map_err(LoginError::RateLimited)?;
        if !valid_username(user) || req.password.is_empty() || req.password.len() > 4096 {
            return Err(self
                .fail(started, ip, user, LoginError::InvalidCredentials)
                .await);
        }

        let mut found = None;
        let mut unavailable = Vec::new();
        let mut answered = false;
        for b in &self.backends {
            match b.authenticator.authenticate(user, &req.password).await {
                Ok(id) => {
                    found = Some((b, id));
                    break;
                }
                Err(AuthError::UnknownUser) => answered = true,
                Err(AuthError::InvalidCredentials) => {
                    answered = true;
                    break;
                }
                Err(AuthError::Unavailable(e)) => {
                    tracing::error!(
                        "authentication backend {} unavailable: {e}",
                        b.authenticator.realm()
                    );
                    unavailable.push(e);
                }
            }
        }
        let Some((backend, identity)) = found else {
            if !answered && !unavailable.is_empty() || self.backends.is_empty() {
                return Err(LoginError::Unavailable(unavailable.join("; ")));
            }
            return Err(self
                .fail(started, ip, user, LoginError::InvalidCredentials)
                .await);
        };
        let realm = backend.authenticator.realm().to_owned();

        let Some(role) = self.policy.role(&identity) else {
            tracing::warn!(
                target: "rynas_auth",
                "user {} is not in any of the groups {:?}",
                log_safe(&identity.username),
                self.policy.admin_groups
            );
            return Err(self
                .fail(started, ip, user, LoginError::InvalidCredentials)
                .await);
        };

        let status = backend
            .totp
            .status(&identity.username)
            .await
            .map_err(|e| LoginError::Unavailable(e.to_string()))?;
        if need_totp && !status.enabled {
            return Err(self.fail(started, ip, user, LoginError::TotpNotEnabled).await);
        }
        let (mut granted, mut trusted) = (None, None);
        if status.enabled {
            let client = |b: &BrowserTrust| TrustClient {
                ip: ip.to_string(),
                user_agent: b.user_agent.clone(),
            };
            match req.totp.as_deref().filter(|c| !c.trim().is_empty()) {
                None => {
                    if let Some(b) = browser
                        && let Some(token) = b.token.as_deref()
                    {
                        trusted = self.check_browser(backend, &identity.username, token, &client(b)).await;
                    }
                    if trusted.is_none() {
                        return Err(LoginError::TotpRequired);
                    }
                }
                Some(code) => match backend.totp.verify(&identity.username, code).await {
                    Ok(()) => {
                        if let Some(b) = browser.filter(|_| req.remember) {
                            granted = self.remember(backend, &identity.username, b, &client(b)).await;
                        }
                    }
                    Err(TotpError::InvalidCode | TotpError::NotEnrolled) => {
                        return Err(self.fail(started, ip, user, LoginError::InvalidTotp).await);
                    }
                    Err(e) => return Err(LoginError::Unavailable(e.to_string())),
                },
            }
        }

        self.limiter.record_success(ip, user);
        match &trusted {
            Some(id) => tracing::info!(
                target: "rynas_auth",
                "login of {} ({realm}) from {ip} with trusted browser {id}",
                log_safe(&identity.username)
            ),
            None => tracing::info!(
                target: "rynas_auth",
                "login of {} ({realm}) from {ip}",
                log_safe(&identity.username)
            ),
        }
        if let Some(g) = &granted {
            tracing::info!(
                target: "rynas::audit",
                "trusted browser {} remembered for {} ({realm}) from {ip}",
                g.id,
                log_safe(&identity.username)
            );
        }
        let info = UserInfo {
            username: identity.username,
            realm,
            role,
        };
        Ok(Verified {
            info,
            totp: status.enabled,
            granted,
            trusted,
        })
    }

    /// The remembered browser `token` of `user`, if it is one and the setting is on. A failing
    /// store asks for the code (logged).
    async fn check_browser(&self, backend: &Backend, user: &str, token: &str, client: &TrustClient) -> Option<String> {
        let days = self.remember_days().await;
        if days == 0 {
            return None;
        }
        match backend.totp.check_trusted(user, token, client, days).await {
            Ok(id) => id,
            Err(e) => {
                tracing::error!("trusted browsers of {}: {e}: the code is asked", log_safe(user));
                None
            }
        }
    }

    /// Remembers the browser after a sign-in with a code, if the setting is on. A failing store
    /// does not fail the sign-in (logged).
    async fn remember(&self, backend: &Backend, user: &str, b: &BrowserTrust, client: &TrustClient) -> Option<TrustGranted> {
        let days = self.remember_days().await;
        if days == 0 {
            return None;
        }
        match backend.totp.trust(user, client, days, b.token.as_deref()).await {
            Ok(g) => g,
            Err(e) => {
                tracing::error!("trusted browsers of {}: {e}: this browser is not remembered", log_safe(user));
                None
            }
        }
    }

    pub fn logout(&self, id: &SessionId) {
        if let Some(s) = self.sessions.get_by_id(id, false) {
            tracing::info!(target: "rynas_auth", "logout of {}", log_safe(&s.user.username));
        }
        self.sessions.remove(id);
    }

    fn totp_backend(&self, s: &SessionData) -> Result<&Arc<dyn TotpBackend>, TotpOpError> {
        self.backend(&s.user.realm)
            .map(|b| &b.totp)
            .ok_or(TotpOpError::NoBackend)
    }

    pub async fn totp_enroll(&self, s: &SessionData) -> Result<TotpEnrollment, TotpOpError> {
        let account = format!("{}@{}", s.user.username, self.host);
        Ok(self
            .totp_backend(s)?
            .enroll(&s.user.username, &account)
            .await?)
    }

    /// Enables TOTP; the user's other sessions (opened without the second factor) end.
    pub async fn totp_confirm(
        &self,
        ip: IpAddr,
        s: &SessionData,
        code: &str,
    ) -> Result<Vec<String>, TotpOpError> {
        let user = &s.user.username;
        // counted in until the backend answers, as in `verify`: codes sent at the same time
        // cannot all pass the check before the first of them has failed
        let _attempt = self
            .limiter
            .begin(ip, user)
            .map_err(TotpOpError::RateLimited)?;
        match self.totp_backend(s)?.confirm(user, code).await {
            Ok(codes) => {
                self.sessions.set_totp_enabled(user, &s.user.realm, true);
                self.sessions
                    .remove_user_except(user, &s.user.realm, Some(&s.id));
                tracing::info!(target: "rynas_auth", "TOTP enabled for {}", log_safe(user));
                Ok(codes)
            }
            Err(TotpError::InvalidCode) => {
                self.limiter.record_failure(ip, user);
                Err(TotpError::InvalidCode.into())
            }
            Err(e) => Err(e.into()),
        }
    }

    pub async fn totp_disable(
        &self,
        ip: IpAddr,
        s: &SessionData,
        code: &str,
    ) -> Result<(), TotpOpError> {
        let user = &s.user.username;
        // one guess per attempt slot: a stolen session cannot brute-force the second factor
        // off with many codes at once
        let _attempt = self
            .limiter
            .begin(ip, user)
            .map_err(TotpOpError::RateLimited)?;
        match self.totp_backend(s)?.disable(user, code).await {
            Ok(()) => {
                self.sessions.set_totp_enabled(user, &s.user.realm, false);
                tracing::info!(target: "rynas_auth", "TOTP disabled for {}", log_safe(user));
                Ok(())
            }
            Err(TotpError::InvalidCode) => {
                self.limiter.record_failure(ip, user);
                Err(TotpError::InvalidCode.into())
            }
            Err(e) => Err(e.into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ManualClock;
    use crate::backend::{BoxFuture, Identity, TotpStatus};
    use rynas_api_types::Role;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct NoPasswords;

    impl Authenticator for NoPasswords {
        fn realm(&self) -> &str {
            "pam"
        }
        fn authenticate<'a>(&'a self, _: &'a str, _: &'a str) -> BoxFuture<'a, Result<Identity, AuthError>> {
            Box::pin(async { Err(AuthError::InvalidCredentials) })
        }
    }

    /// Every code is wrong and answered after a moment, so attempts overlap; counts the codes
    /// that reached it.
    #[derive(Default)]
    struct SlowWrongCodes(AtomicUsize);

    impl SlowWrongCodes {
        fn wrong<T: Send + 'static>(&self) -> BoxFuture<'_, Result<T, TotpError>> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Box::pin(async {
                tokio::time::sleep(Duration::from_millis(50)).await;
                Err(TotpError::InvalidCode)
            })
        }
    }

    impl TotpBackend for SlowWrongCodes {
        fn status<'a>(&'a self, _: &'a str) -> BoxFuture<'a, Result<TotpStatus, TotpError>> {
            Box::pin(async {
                Ok(TotpStatus {
                    enabled: true,
                    pending: false,
                })
            })
        }
        fn enroll<'a>(&'a self, _: &'a str, _: &'a str) -> BoxFuture<'a, Result<TotpEnrollment, TotpError>> {
            Box::pin(async { Err(TotpError::AlreadyEnabled) })
        }
        fn confirm<'a>(&'a self, _: &'a str, _: &'a str) -> BoxFuture<'a, Result<Vec<String>, TotpError>> {
            self.wrong()
        }
        fn disable<'a>(&'a self, _: &'a str, _: &'a str) -> BoxFuture<'a, Result<(), TotpError>> {
            self.wrong()
        }
        fn verify<'a>(&'a self, _: &'a str, _: &'a str) -> BoxFuture<'a, Result<(), TotpError>> {
            self.wrong()
        }
    }

    /// Users `bob` and `alice`, password `pw`, administrators.
    struct TwoUsers;

    impl Authenticator for TwoUsers {
        fn realm(&self) -> &str {
            "pam"
        }
        fn authenticate<'a>(&'a self, user: &'a str, pw: &'a str) -> BoxFuture<'a, Result<Identity, AuthError>> {
            Box::pin(async move {
                if matches!(user, "bob" | "alice") && pw == "pw" {
                    Ok(Identity {
                        username: user.into(),
                        groups: vec!["rynas-admin".into()],
                    })
                } else {
                    Err(AuthError::InvalidCredentials)
                }
            })
        }
    }

    /// A policy the test can change.
    struct Days(std::sync::atomic::AtomicU32);

    impl TrustPolicy for Days {
        fn remember_days(&self) -> BoxFuture<'_, u32> {
            let d = self.0.load(Ordering::SeqCst);
            Box::pin(async move { d })
        }
    }

    const T0: u64 = 1_800_000_000_000;

    struct Bench {
        svc: AuthService,
        totp: Arc<crate::totp::TotpManager>,
        clock: Arc<ManualClock>,
        days: Arc<Days>,
        secret: String,
    }

    /// bob with TOTP on, alice too; remembering 30 days.
    fn bench() -> Bench {
        let clock = Arc::new(ManualClock::new(T0));
        let totp = Arc::new(crate::totp::TotpManager::new(
            crate::totp::MemoryStorage::default(),
            clock.clone(),
            "rynas",
        ));
        let mut secret = String::new();
        for u in ["bob", "alice"] {
            let e = totp.enroll_sync(u, u).unwrap();
            let code = crate::totp::code_at(&e.secret, T0 / 1000).unwrap();
            totp.confirm_sync(u, &code).unwrap();
            if u == "bob" {
                secret = e.secret;
            }
        }
        let days = Arc::new(Days(std::sync::atomic::AtomicU32::new(30)));
        let svc = AuthService::with_clock(
            vec![Backend {
                authenticator: Arc::new(TwoUsers),
                totp: totp.clone(),
            }],
            AuthConfig {
                rate: RateLimitConfig {
                    log_failures: false,
                    ..Default::default()
                },
                failure_floor: Duration::ZERO,
                ..Default::default()
            },
            clock.clone(),
        )
        .with_trust_policy(days.clone());
        Bench { svc, totp, clock, days, secret }
    }

    impl Bench {
        /// bob's code now (the clock moves a step first: a code is accepted once).
        fn code(&self) -> String {
            self.clock.advance_ms(30_000);
            crate::totp::code_at(&self.secret, self.clock.now_ms() / 1000).unwrap()
        }

        async fn login(&self, user: &str, pw: &str, code: Option<String>, remember: bool, cookie: Option<&str>) -> Result<LoginOk, LoginError> {
            let req = LoginRequest {
                username: user.into(),
                password: pw.into(),
                totp: code,
                remember,
            };
            let b = BrowserTrust {
                token: cookie.map(str::to_string),
                user_agent: "Firefox/146.0".into(),
            };
            self.svc.login_browser("192.0.2.7".parse().unwrap(), &req, &b).await
        }
    }

    #[tokio::test]
    async fn a_remembered_browser_skips_only_the_code_of_its_own_user() {
        let b = bench();
        assert_eq!(b.login("bob", "pw", None, true, None).await.unwrap_err(), LoginError::TotpRequired);
        // a code without "remember": nothing remembered
        let ok = b.login("bob", "pw", Some(b.code()), false, None).await.unwrap();
        assert!(ok.granted.is_none() && ok.session.totp_enabled);
        let ok = b.login("bob", "pw", Some(b.code()), true, None).await.unwrap();
        let g = ok.granted.unwrap();
        assert_eq!(g.expires_ms, b.clock.now_ms() + 30 * crate::trusted::DAY_MS);

        // the next sign-in from that browser: the password alone
        let ok = b.login("bob", "pw", None, false, Some(&g.token)).await.unwrap();
        assert_eq!(ok.trusted.as_deref(), Some(g.id.as_str()));
        assert!(ok.session.totp_enabled && ok.granted.is_none());
        // never without the password
        assert_eq!(b.login("bob", "nope", None, false, Some(&g.token)).await.unwrap_err(), LoginError::InvalidCredentials);
        // another user of the same browser is asked for their code
        assert_eq!(b.login("alice", "pw", None, false, Some(&g.token)).await.unwrap_err(), LoginError::TotpRequired);
        // re-authentication and the restore login always want the code
        let (_, s) = b.svc.sessions().create(ok.session.user.clone(), true);
        assert_eq!(b.svc.reauth("192.0.2.7".parse().unwrap(), &s, "pw", None).await, Err(LoginError::TotpRequired));

        let (days, list) = b.svc.trusted_browsers("pam", "bob").await.unwrap();
        assert_eq!((days, list.len()), (30, 1));
        assert_eq!(list[0].last_ip, "192.0.2.7");
    }

    #[tokio::test]
    async fn the_setting_revocation_and_totp_off_end_a_remembered_browser() {
        let b = bench();
        let g = b.login("bob", "pw", Some(b.code()), true, None).await.unwrap().granted.unwrap();

        // turned off: refused, and nothing new is remembered
        b.days.0.store(0, Ordering::SeqCst);
        assert_eq!(b.login("bob", "pw", None, false, Some(&g.token)).await.unwrap_err(), LoginError::TotpRequired);
        assert!(b.login("bob", "pw", Some(b.code()), true, None).await.unwrap().granted.is_none());
        b.days.0.store(30, Ordering::SeqCst);
        assert!(b.login("bob", "pw", None, false, Some(&g.token)).await.is_ok());

        // the lifetime counts from the sign-in, use does not extend it
        b.clock.advance_ms(29 * crate::trusted::DAY_MS);
        assert!(b.login("bob", "pw", None, false, Some(&g.token)).await.is_ok());
        b.clock.advance_ms(crate::trusted::DAY_MS);
        assert_eq!(b.login("bob", "pw", None, false, Some(&g.token)).await.unwrap_err(), LoginError::TotpRequired);

        // revoked one by one, or all at once
        let g1 = b.login("bob", "pw", Some(b.code()), true, None).await.unwrap().granted.unwrap();
        let g2 = b.login("bob", "pw", Some(b.code()), true, None).await.unwrap().granted.unwrap();
        assert_eq!(b.svc.revoke_trusted("pam", "bob", Some(&g1.id)).await.unwrap(), 1);
        assert_eq!(b.login("bob", "pw", None, false, Some(&g1.token)).await.unwrap_err(), LoginError::TotpRequired);
        assert!(b.login("bob", "pw", None, false, Some(&g2.token)).await.is_ok());
        assert_eq!(b.svc.revoke_trusted("pam", "bob", None).await.unwrap(), 1);
        assert_eq!(b.login("bob", "pw", None, false, Some(&g2.token)).await.unwrap_err(), LoginError::TotpRequired);

        // TOTP turned off and on again: what was remembered before is gone
        let g3 = b.login("bob", "pw", Some(b.code()), true, None).await.unwrap().granted.unwrap();
        b.totp.disable_sync("bob", &b.code()).unwrap();
        assert!(b.totp.trusted().list("bob", 30).unwrap().is_empty());
        let e = b.totp.enroll_sync("bob", "bob").unwrap();
        b.clock.advance_ms(30_000);
        b.totp
            .confirm_sync("bob", &crate::totp::code_at(&e.secret, b.clock.now_ms() / 1000).unwrap())
            .unwrap();
        assert_eq!(b.login("bob", "pw", None, false, Some(&g3.token)).await.unwrap_err(), LoginError::TotpRequired);
    }

    #[tokio::test]
    async fn a_locked_account_stays_locked_with_a_remembered_browser() {
        let b = bench();
        let g = b.login("bob", "pw", Some(b.code()), true, None).await.unwrap().granted.unwrap();
        for _ in 0..6 {
            let _ = b.login("bob", "wrong", None, false, Some(&g.token)).await;
        }
        assert!(matches!(
            b.login("bob", "pw", None, false, Some(&g.token)).await,
            Err(LoginError::RateLimited(_))
        ));
    }

    #[tokio::test]
    async fn totp_codes_sent_at_once_cannot_pass_the_limiter() {
        let backend = Arc::new(SlowWrongCodes::default());
        let svc = Arc::new(AuthService::with_clock(
            vec![Backend {
                authenticator: Arc::new(NoPasswords),
                totp: backend.clone(),
            }],
            AuthConfig {
                rate: RateLimitConfig {
                    log_failures: false,
                    ..Default::default()
                },
                failure_floor: Duration::ZERO,
                ..Default::default()
            },
            Arc::new(ManualClock::new(1_000_000)),
        ));
        let (_, s) = svc.sessions().create(
            UserInfo {
                username: "bob".into(),
                realm: "pam".into(),
                role: Role::Admin,
            },
            true,
        );
        let ip: IpAddr = "192.0.2.1".parse().unwrap();
        // a stolen cookie sends many codes at once, to disable and to confirm
        let mut set = tokio::task::JoinSet::new();
        for i in 0..40 {
            let (svc, s) = (svc.clone(), s.clone());
            set.spawn(async move {
                let code = format!("{i:06}");
                if i % 2 == 0 {
                    svc.totp_disable(ip, &s, &code).await
                } else {
                    svc.totp_confirm(ip, &s, &code).await.map(|_| ())
                }
            });
        }
        let mut limited = 0;
        while let Some(r) = set.join_next().await {
            match r.unwrap() {
                Err(TotpOpError::RateLimited(_)) => limited += 1,
                Err(TotpOpError::Totp(TotpError::InvalidCode)) => {}
                other => panic!("{other:?}"),
            }
        }
        // only as many as could fail one after the other before the lock (5 free + 1)
        let checked = backend.0.load(Ordering::SeqCst);
        assert!(checked <= 6, "{checked} codes reached the backend");
        assert_eq!(limited, 40 - checked);
    }
}
