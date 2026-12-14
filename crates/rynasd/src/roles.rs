//! Roles of the users rynas-web forwards (`x-rynas-user`).
//!
//! rynas-web only opens sessions for administrators today and guards every mutating route
//! with its own `require_admin`; rynasd checks again, from the system groups (NSS), before
//! operations that amount to root on the box — today user tasks that run as `root` (create,
//! change, delete, enable/disable, run now), and any whole `scheduler` value that adds,
//! changes or removes one: restoring a configuration revision, importing a `.rynasbak`
//! archive, applying a changeset ([`crate::ops::root_task_guard`]). The same rule as rynas-web's
//! [`rynas_auth::backend::RolePolicy`]: members of the admin groups (`--admin-group`,
//! default `rynas-admin` and `sudo`) are administrators; `root` always is. Users of
//! rynas-web's internal realm (`--users-file`, development) are not system users and are
//! never administrators here.
//!
//! The answers of NSS are kept per user (see [`AdminPolicy`]): every request to an
//! administrators' route asks for the role, and a lookup takes milliseconds even from the
//! local files on rynasd's only event-loop thread.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::http::StatusCode;
use rynas_api_types::error_codes;

use crate::ops::{Error, Res};

/// How long the groups NSS gave for a user are trusted. The local account files are checked
/// at every use (a `stat`), so a change made on this box (the Users page, `gpasswd`) counts
/// at once; this only bounds how stale a directory's answer (LDAP, sssd, winbind) can get.
const GROUPS_TTL: Duration = Duration::from_secs(60);
/// How long a user NSS did not find stays "not found": enough for the handler of the request
/// that asked first ([`AdminPolicy::warm`]), and short, because a directory that failed for a
/// moment answers the same and must not keep an administrator out for [`GROUPS_TTL`].
const MISS_TTL: Duration = Duration::from_secs(5);
/// Users remembered at most: past it the cache starts again. Only the names rynas-web
/// forwards land here, so a real NAS never gets near it.
const CACHE_MAX: usize = 1024;
/// The local account files whose change empties the cache.
const ACCOUNT_FILES: [&str; 2] = ["/etc/group", "/etc/passwd"];

#[derive(Debug, Clone)]
pub struct AdminPolicy {
    groups: Vec<String>,
    lookup: fn(&str) -> Option<Vec<String>>,
    /// The answers of `lookup`, shared by every clone (each service holds its own copy of
    /// the policy).
    cache: Arc<Mutex<GroupCache>>,
    ttl: Duration,
}

/// The groups NSS gave per user (`None`: no such user), with when; valid while the account
/// files keep `stamp`.
#[derive(Debug, Default)]
struct GroupCache {
    stamp: Option<FilesStamp>,
    users: HashMap<String, (Instant, Option<Vec<String>>)>,
}

/// Inode, size and modification time of each account file: `gpasswd`, `usermod` and the
/// Users page replace the file, an edit in place changes its time.
type FilesStamp = [(u64, u64, i64, i64); 2];

fn files_stamp() -> FilesStamp {
    use std::os::unix::fs::MetadataExt;
    ACCOUNT_FILES.map(|p| {
        std::fs::metadata(p).map(|m| (m.ino(), m.size(), m.mtime(), m.mtime_nsec())).unwrap_or_default()
    })
}

impl Default for AdminPolicy {
    fn default() -> Self {
        Self::new(
            rynas_auth::backend::RolePolicy::default().admin_groups,
            crate::groups::user_groups,
        )
    }
}

impl AdminPolicy {
    /// `lookup` answers the groups of a user (`None`: no such user).
    pub fn new(groups: Vec<String>, lookup: fn(&str) -> Option<Vec<String>>) -> Self {
        Self { groups, lookup, cache: Arc::default(), ttl: GROUPS_TTL }
    }

    /// The administrators' groups (`--admin-group`).
    pub fn admin_groups(&self) -> &[String] {
        &self.groups
    }

    /// The same policy keeping answers for `ttl` (tests).
    #[cfg(test)]
    fn with_ttl(mut self, ttl: Duration) -> Self {
        self.ttl = ttl;
        self
    }

    /// The kept answer for `user` while it is valid (`Some(None)`: no such user, kept only for
    /// [`MISS_TTL`]). A change of the account files since the answers were taken drops them
    /// all.
    fn cached(&self, user: &str, stamp: &FilesStamp) -> Option<Option<Vec<String>>> {
        let mut c = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        if c.stamp.as_ref() != Some(stamp) {
            c.users.clear();
            c.stamp = Some(*stamp);
            return None;
        }
        c.users
            .get(user)
            .filter(|(at, g)| at.elapsed() < if g.is_some() { self.ttl } else { MISS_TTL.min(self.ttl) })
            .map(|(_, g)| g.clone())
    }

    /// Asks NSS for the groups of `user` and keeps the answer (a user it did not find only for
    /// [`MISS_TTL`]). `stamp` is taken before asking: an answer that crossed a change of the
    /// files is not kept.
    fn refresh(&self, user: &str, stamp: FilesStamp) -> Option<Vec<String>> {
        let groups = (self.lookup)(user);
        let mut c = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        if c.stamp == Some(stamp) {
            if c.users.len() >= CACHE_MAX && !c.users.contains_key(user) {
                c.users.clear();
            }
            c.users.insert(user.to_string(), (Instant::now(), groups.clone()));
        }
        groups
    }

    /// The groups of `user`: kept, else from NSS.
    fn user_groups(&self, user: &str) -> Option<Vec<String>> {
        let stamp = files_stamp();
        match self.cached(user, &stamp) {
            Some(hit) => hit,
            None => self.refresh(user, stamp),
        }
    }

    pub fn is_admin(&self, user: &str) -> bool {
        user == "root"
            || self
                .user_groups(user)
                .is_some_and(|gs| gs.iter().any(|g| self.groups.iter().any(|a| a == g)))
    }

    /// `user` stays an administrator without membership of `group`: `root`, or a member of
    /// another admin group (taking them out of `group` does not lock them out). Asked of NSS
    /// now, never from the kept answers: a stale "yes" would let the change lock them out.
    pub fn is_admin_besides(&self, user: &str, group: &str) -> bool {
        user == "root"
            || self.refresh(user, files_stamp()).is_some_and(|gs| {
                gs.iter().any(|g| g != group && self.groups.iter().any(|a| a == g))
            })
    }

    /// Makes sure the groups of `user` are kept: a miss asks NSS on the blocking pool, so a
    /// slow directory holds a blocking thread, not the event loop, and the checks that follow
    /// ([`Self::is_admin`], [`Self::require_admin`]) answer from memory.
    pub async fn warm(&self, user: &str) {
        if user != "root" && self.cached(user, &files_stamp()).is_none() {
            let (p, u) = (self.clone(), user.to_string());
            // the answer lands in the shared cache; a failed join only leaves the miss
            let _ = tokio::task::spawn_blocking(move || p.refresh(&u, files_stamp())).await;
        }
    }

    /// [`Self::require_admin`] for async paths ([`admin_only`]), after [`Self::warm`].
    pub async fn require_admin_async(&self, user: &str, what: &str) -> Res<()> {
        self.warm(user).await;
        self.require_admin(user, what)
    }

    /// 403 `forbidden` unless `user` is an administrator.
    pub fn require_admin(&self, user: &str, what: &str) -> Res<()> {
        if self.is_admin(user) {
            Ok(())
        } else {
            tracing::warn!("{} refused for {user}: administrators only", what);
            Err(Error::new(
                StatusCode::FORBIDDEN,
                error_codes::FORBIDDEN,
                format!("{what}: administrators only"),
            ))
        }
    }
}

/// Layer of the whole router: the groups of the forwarded user (`x-rynas-user`) are made sure
/// of before the handler runs ([`AdminPolicy::warm`]), so the handlers' own role checks answer
/// from memory and NSS never runs on rynasd's event loop. A request without a user passes as
/// it is (the handler answers it).
pub async fn warm_groups(
    axum::extract::State(p): axum::extract::State<AdminPolicy>,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    if let Ok(u) = crate::ops::user(req.headers()) {
        p.warm(&u).await;
    }
    next.run(req).await
}

/// What [`admin_only`] guards: the policy and the name used in the refusal.
#[derive(Debug, Clone)]
pub struct AdminGate {
    pub policy: AdminPolicy,
    pub what: &'static str,
}

/// Route layer for whole routers whose reads are as sensitive as their changes (Docker,
/// the HTTPS certificate): the forwarded user (`x-rynas-user`) must be an administrator,
/// reads included; 400 without a user, 403 `forbidden` otherwise. Handlers that change
/// something still check the role themselves and write their audit line.
pub async fn admin_only(
    axum::extract::State(g): axum::extract::State<AdminGate>,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    let checked = match crate::ops::user(req.headers()) {
        Ok(u) => g.policy.require_admin_async(&u, g.what).await,
        Err(e) => Err(e),
    };
    match checked {
        Ok(()) => next.run(req).await,
        Err(e) => e.into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn admins_from_groups() {
        let p = AdminPolicy::new(vec!["rynas-admin".into()], |u| match u {
            "alice" => Some(vec!["users".into(), "rynas-admin".into()]),
            "bob" => Some(vec!["users".into()]),
            _ => None,
        });
        assert!(p.is_admin("alice") && p.is_admin("root"));
        assert!(!p.is_admin("bob") && !p.is_admin("ghost"));
        let e = p.require_admin("bob", "root task").unwrap_err();
        assert_eq!((e.0, e.1), (StatusCode::FORBIDDEN, error_codes::FORBIDDEN));
    }

    #[test]
    fn admins_besides_one_group() {
        let p = AdminPolicy::new(vec!["rynas-admin".into(), "sudo".into()], |u| match u {
            "alice" => Some(vec!["users".into(), "rynas-admin".into()]),
            "carol" => Some(vec!["rynas-admin".into(), "sudo".into()]),
            _ => None,
        });
        assert!(!p.is_admin_besides("alice", "rynas-admin"), "only through rynas-admin");
        assert!(p.is_admin_besides("carol", "rynas-admin"), "sudo too");
        assert!(p.is_admin_besides("root", "rynas-admin"));
        assert!(!p.is_admin_besides("ghost", "rynas-admin"));
    }

    static KEPT_CALLS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

    fn kept_lookup(u: &str) -> Option<Vec<String>> {
        KEPT_CALLS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        (u == "alice").then(|| vec!["rynas-admin".into()])
    }

    #[test]
    fn groups_are_kept_between_requests() {
        let calls = || KEPT_CALLS.load(std::sync::atomic::Ordering::SeqCst);
        let p = AdminPolicy::new(vec!["rynas-admin".into()], kept_lookup);
        let before = calls();
        assert!(p.is_admin("alice") && p.clone().is_admin("alice") && p.require_admin("alice", "x").is_ok());
        assert!(!p.is_admin("ghost") && !p.clone().is_admin("ghost"));
        assert!(p.is_admin("root"));
        assert_eq!(calls() - before, 2, "one lookup per user, shared by the clones; none for root");
        // a change that could lock the user out asks NSS again
        assert!(!p.is_admin_besides("alice", "rynas-admin"));
        assert_eq!(calls() - before, 3);
        // an answer past its time is asked again
        let q = AdminPolicy::new(vec!["rynas-admin".into()], kept_lookup).with_ttl(Duration::ZERO);
        let before = calls();
        assert!(q.is_admin("alice") && q.is_admin("alice"));
        assert_eq!(calls() - before, 2);
    }

    #[test]
    fn a_change_of_the_account_files_drops_the_answers() {
        let p = AdminPolicy::new(vec!["rynas-admin".into()], |u| (u == "alice").then(|| vec!["rynas-admin".into()]));
        let stamp = files_stamp();
        assert!(p.is_admin("alice"));
        assert_eq!(p.cached("alice", &stamp), Some(Some(vec!["rynas-admin".to_string()])));
        let mut other = stamp;
        other[0].2 += 1;
        assert_eq!(p.cached("alice", &other), None, "another stamp empties the cache");
        assert_eq!(p.cached("alice", &other), None, "and keeps it empty until asked again");
        // an answer taken under the old stamp is not kept under the new one
        p.refresh("alice", stamp);
        assert_eq!(p.cached("alice", &other), None);
        p.refresh("alice", other);
        assert_eq!(p.cached("alice", &other), Some(Some(vec!["rynas-admin".to_string()])));
    }

    #[tokio::test]
    async fn the_async_check_asks_on_the_blocking_pool_and_keeps_the_answer() {
        let p = AdminPolicy::new(vec!["rynas-admin".into()], |u| (u == "alice").then(|| vec!["rynas-admin".into()]));
        assert!(p.require_admin_async("alice", "docker").await.is_ok());
        assert!(p.cached("alice", &files_stamp()).is_some(), "the answer is kept for the handler");
        let e = p.require_admin_async("bob", "docker").await.unwrap_err();
        assert_eq!((e.0, e.1), (StatusCode::FORBIDDEN, error_codes::FORBIDDEN));
        assert!(p.require_admin_async("root", "docker").await.is_ok());
    }
}
