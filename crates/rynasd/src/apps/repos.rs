//! App repositories an administrator added (`docs/phase2/docker-apps.md` § 6.14): catalogues
//! in the official format, each signed with its publisher's own minisign key, downloaded with
//! the same rules as the official online catalogue ([`super::online::Online`], one folder per
//! repository below `<state>/catalog-repos/`). The list lives in
//! `<state>/catalog-repos/repos.json`; none by default.

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use axum::Json;
use axum::extract::rejection::JsonRejection;
use axum::extract::{Path as UrlPath, State};
use axum::http::HeaderMap;
use axum::response::Response;
use rynas_api_types::apps::{AppRepo, AppRepoState, AppReposState};
use rynas_api_types::notify::{NotifyCategory, NotifySeverity};
use rynas_apps::Version;
use rynas_apps::catalog::{MAX_REPOS, is_repo_id};
use rynas_apps::online::OnlineError;
use rynas_notify::event::{code, field, firing, oneshot, resolved};

use super::online::{Active, Online, Outcome, check_base_url, normalize};
use super::{AppsState, AppsSvc, admin, asvc, audit};
use crate::docker::accepted;
use crate::ops::{Error, Res};

const LIST: &str = "repos.json";

/// The repositories and their downloads.
pub struct Repos {
    /// `<state>/catalog-repos`.
    pub dir: PathBuf,
    /// Plain `http://` URLs (tests with a local server only).
    allow_http: bool,
    list: Mutex<Vec<AppRepo>>,
    online: Mutex<BTreeMap<String, Arc<Online>>>,
}

/// A refused repository: the field and why.
pub type Refused = (&'static str, String);

impl Repos {
    pub fn new(dir: PathBuf) -> Arc<Self> {
        Arc::new(Self::open(dir, false))
    }

    /// Accepts `http://` URLs and does not wait before retrying a signature: tests against a
    /// local server only.
    #[doc(hidden)]
    pub fn new_for_tests(dir: PathBuf) -> Arc<Self> {
        Arc::new(Self::open(dir, true))
    }

    fn open(dir: PathBuf, allow_http: bool) -> Self {
        let list: Vec<AppRepo> = fs::read(dir.join(LIST))
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        // a hand-edited list: only what would be accepted now
        let list = list
            .into_iter()
            .filter(|r| is_repo_id(&r.id) && rynas_apps::online::parse_public_key(&r.key).is_ok())
            .take(MAX_REPOS)
            .collect();
        Self {
            dir,
            allow_http,
            list: Mutex::new(list),
            online: Mutex::new(BTreeMap::new()),
        }
    }

    pub fn list(&self) -> Vec<AppRepo> {
        self.list.lock().unwrap().clone()
    }

    pub fn get(&self, id: &str) -> Option<AppRepo> {
        self.list.lock().unwrap().iter().find(|r| r.id == id).cloned()
    }

    /// The downloads of a repository (made on first use, with its pinned key).
    pub fn online(&self, id: &str) -> Option<Arc<Online>> {
        let repo = self.get(id)?;
        let mut g = self.online.lock().unwrap();
        Some(
            g.entry(id.to_owned())
                .or_insert_with(|| {
                    let dir = self.dir.join(id);
                    let keys = [repo.key.as_str()];
                    if self.allow_http {
                        Online::new_for_tests(dir, &keys)
                    } else {
                        Online::new(dir, &keys)
                    }
                })
                .clone(),
        )
    }

    /// The downloaded catalogue in use of every repository that has one.
    pub fn actives(&self) -> Vec<(String, Active)> {
        self.list()
            .into_iter()
            .filter_map(|r| Some((r.id.clone(), self.online(&r.id)?.active()?)))
            .collect()
    }

    /// Checks and normalizes a new repository (the key reduced to its base64 line, the URL
    /// ending in `/`).
    pub fn check(&self, r: &AppRepo) -> Result<AppRepo, Refused> {
        let id = r.id.trim();
        if !is_repo_id(id) {
            return Err(("id", "1-16 lowercase letters and digits, not `rynas`".into()));
        }
        let name = r.name.trim();
        if name.is_empty() || name.chars().count() > 60 || name.chars().any(char::is_control) {
            return Err(("name", "1-60 characters".into()));
        }
        let url = r.url.trim();
        let http_test = self.allow_http && url.starts_with("http://");
        if !http_test {
            check_base_url(url).map_err(|m| ("url", m))?;
        }
        let (key, _) = rynas_apps::online::parse_public_key(&r.key).map_err(|m| ("key", m))?;
        Ok(AppRepo {
            id: id.to_owned(),
            name: name.to_owned(),
            url: normalize(url),
            key,
        })
    }

    /// Adds a repository ([`Repos::check`]); refused when the id or the URL is taken or the
    /// list is full.
    pub fn add(&self, r: &AppRepo) -> Result<AppRepo, Refused> {
        let r = self.check(r)?;
        let mut g = self.list.lock().unwrap();
        if g.iter().any(|x| x.id == r.id) {
            return Err(("id", format!("a repository `{}` exists", r.id)));
        }
        if g.iter().any(|x| x.url == r.url) {
            return Err(("url", "this repository is already added".into()));
        }
        if g.len() >= MAX_REPOS {
            return Err(("id", format!("{MAX_REPOS} repositories at most")));
        }
        // a folder left by an older repository of the same id holds another key's serial
        let _ = fs::remove_dir_all(self.dir.join(&r.id));
        self.online.lock().unwrap().remove(&r.id);
        // saved first: a list that cannot be written stays as it was in memory too
        let mut list = g.clone();
        list.push(r.clone());
        self.save(&list).map_err(|e| ("id", e))?;
        *g = list;
        Ok(r)
    }

    /// Removes a repository and its downloads; its installed apps stay (without updates).
    pub fn remove(&self, id: &str) -> Result<bool, String> {
        let mut g = self.list.lock().unwrap();
        let list: Vec<AppRepo> = g.iter().filter(|r| r.id != id).cloned().collect();
        if list.len() == g.len() {
            return Ok(false);
        }
        self.save(&list)?;
        *g = list;
        self.online.lock().unwrap().remove(id);
        if is_repo_id(id) {
            let _ = fs::remove_dir_all(self.dir.join(id));
        }
        Ok(true)
    }

    fn save(&self, list: &[AppRepo]) -> Result<(), String> {
        let write = || -> std::io::Result<()> {
            fs::create_dir_all(&self.dir)?;
            let tmp = self.dir.join(".repos.json.new");
            fs::write(&tmp, serde_json::to_vec_pretty(list).unwrap_or_default())?;
            fs::rename(&tmp, self.dir.join(LIST))
        };
        write().map_err(|e| format!("cannot save the repositories: {e}"))
    }

    /// The state of one repository for the API (`apps`: its entries in the catalogue).
    pub fn state(&self, r: &AppRepo, apps: u32) -> AppRepoState {
        let s = self.online(&r.id).map(|o| o.status()).unwrap_or_default();
        AppRepoState {
            repo: r.clone(),
            key_id: rynas_apps::online::parse_public_key(&r.key)
                .map(|(_, id)| id)
                .unwrap_or_default(),
            serial: s.online_serial,
            apps,
            published: s.published,
            expires: s.expires,
            expired: s.expired,
            last_check: s.last_check,
            last_success: s.last_success,
            last_error: s.last_error,
            last_error_code: s.last_error_code,
            checking: s.checking,
        }
    }
}

impl AppsSvc {
    /// `GET /v1/apps/repos`.
    pub async fn repos_state(&self) -> AppReposState {
        let (cat, _) = self.catalog().await;
        let repos = self
            .repos
            .get()
            .map(|r| {
                r.list()
                    .iter()
                    .map(|x| {
                        let apps = cat.apps.values().filter(|a| a.source == x.id).count() as u32;
                        r.state(x, apps)
                    })
                    .collect()
            })
            .unwrap_or_default();
        AppReposState {
            repos,
            max: MAX_REPOS as u32,
            daily: self.docker.settings().apps_online_catalog,
        }
    }

    /// One check of a repository (automatic or "Check now"): like the official catalogue's
    /// ([`AppsSvc::check_catalog`]), with the repository's own notifications.
    pub async fn check_repo(
        &self,
        id: &str,
        log: &(dyn Fn(&str) + Send + Sync),
    ) -> Result<Outcome, OnlineError> {
        let repos = self.repos.get().ok_or(OnlineError::NoKey)?;
        let (Some(repo), Some(o)) = (repos.get(id), repos.online(id)) else {
            return Err(OnlineError::NoKey);
        };
        let running = env!("CARGO_PKG_VERSION")
            .parse::<Version>()
            .unwrap_or(Version::new(0, 0, 0));
        let r = o.check(&repo.url, running, log).await;
        let key = format!("apps:repo:{id}:refused");
        match &r {
            Ok(outcome) => {
                self.docker.notifier.emit(field(
                    code(
                        field(
                            resolved(
                                NotifyCategory::Update,
                                "apps",
                                &key,
                                format!("App repository {} verified again", repo.name),
                            ),
                            "repo",
                            id,
                        ),
                        "apps.repo_ok",
                    ),
                    "name",
                    &repo.name,
                ));
                if let Outcome::Updated { serial, .. } = outcome {
                    self.forget_catalog();
                    let (cat, _) = self.catalog().await;
                    let pending: BTreeMap<String, String> = self
                        .on_disk_off()
                        .await
                        .iter()
                        .filter(|d| d.meta.catalog == id)
                        .filter_map(|d| {
                            let a = cat.entry(&d.meta.app, &d.meta.catalog)?;
                            let p = rynas_apps::plan::update_plan(a, &d.compose, &d.env).ok()?;
                            (!p.up_to_date && !p.downgrade)
                                .then(|| (d.stack.clone(), format!("{} {}", p.to_version, p.to_app_version)))
                        })
                        .collect();
                    let names: Vec<String> = pending.keys().cloned().collect();
                    if o.note_updates(pending) {
                        log(&format!("updates for installed apps: {}", names.join(", ")));
                        let mut ev = oneshot(
                            NotifyCategory::Update,
                            NotifySeverity::Info,
                            "apps",
                            format!("apps:repo:{id}:{serial}"),
                            format!("App updates available from {}: {}", repo.name, names.join(", ")),
                        );
                        ev.body = "The app repository was updated. Its apps are never updated by themselves: review and update them on the Apps and plugins page (a snapshot is taken first).".into();
                        let ev = field(field(code(ev, "apps.repo_updates"), "apps", names.join(", ")), "serial", serial);
                        self.docker.notifier.emit(field(field(ev, "repo", id), "name", &repo.name));
                    }
                }
            }
            Err(e) if e.is_refusal() => {
                tracing::warn!("apps: app repository {id} refused: {e}");
                let mut ev = firing(
                    NotifyCategory::Security,
                    NotifySeverity::Warning,
                    "apps",
                    &key,
                    format!("App repository {} refused", repo.name),
                );
                ev.body = format!("rynas keeps the catalog it has from this repository. The downloaded catalog failed verification: {e}");
                let ev = field(field(code(ev, "apps.repo_refused"), "reason", e), "code", e.code());
                self.docker.notifier.emit(field(field(ev, "repo", id), "name", &repo.name));
            }
            Err(e) => tracing::info!("apps: app repository {id} check failed: {e}"),
        }
        r
    }
}

/// Starts the task `apps.repo-check` of a repository.
fn spawn_check(a: &Arc<AppsSvc>, who: &str, id: &str) -> Res<String> {
    let (a2, id2) = (a.clone(), id.to_owned());
    Ok(a.docker.ops.tasks.spawn("apps.repo-check", who, move |ctx| async move {
        let log = |l: &str| ctx.log(l);
        match a2.check_repo(&id2, &log).await {
            Ok(Outcome::Updated { serial, .. }) => {
                ctx.log(&format!("the repository's catalog is now serial {serial}"));
                Ok(())
            }
            Ok(Outcome::Unchanged(s)) => {
                ctx.log(&format!("no newer catalog (serial {s})"));
                Ok(())
            }
            Ok(Outcome::NotModified) => Ok(()),
            Err(e) => Err(e.to_string()),
        }
    })?)
}

pub(super) async fn repos_get(State(st): State<AppsState>, hd: HeaderMap) -> Res<Json<AppReposState>> {
    let a = asvc(&st)?;
    admin(&a, &hd)?;
    Ok(Json(a.repos_state().await))
}

/// Adds a repository and starts its first check (202 + task).
pub(super) async fn repos_post(
    State(st): State<AppsState>,
    hd: HeaderMap,
    body: Result<Json<AppRepo>, JsonRejection>,
) -> Res<Response> {
    let a = asvc(&st)?;
    let who = admin(&a, &hd)?;
    let Json(req) = body?;
    let repos = a
        .repos
        .get()
        .ok_or_else(|| Error::invalid("id", "app repositories are not enabled in this rynasd"))?
        .clone();
    let r = tokio::task::spawn_blocking(move || repos.add(&req))
        .await
        .map_err(Error::internal)?
        .map_err(|(f, m)| Error::invalid(f, m))?;
    audit(&who, "repo-add", &format!("{} {} key {}", r.id, r.url, r.key));
    Ok(accepted(spawn_check(&a, &who, &r.id)?))
}

/// Removes a repository and its downloads; its installed apps stay, without updates.
pub(super) async fn repo_delete(
    State(st): State<AppsState>,
    hd: HeaderMap,
    UrlPath(id): UrlPath<String>,
) -> Res<Json<AppReposState>> {
    let a = asvc(&st)?;
    let who = admin(&a, &hd)?;
    let Some(repos) = a.repos.get().cloned() else {
        return Err(Error::not_found(format!("no repository {id}")));
    };
    let name = repos.get(&id).map(|r| r.name).unwrap_or_else(|| id.clone());
    let id2 = id.clone();
    let removed = tokio::task::spawn_blocking(move || repos.remove(&id2))
        .await
        .map_err(Error::internal)?
        .map_err(Error::internal)?;
    if !removed {
        return Err(Error::not_found(format!("no repository {id}")));
    }
    audit(&who, "repo-remove", &id);
    // no check will ever close the alert of a refused catalog again
    let ev = resolved(
        NotifyCategory::Update,
        "apps",
        format!("apps:repo:{id}:refused"),
        format!("App repository {name} removed"),
    );
    a.docker
        .notifier
        .emit(field(field(code(ev, "apps.repo_removed"), "repo", &id), "name", &name));
    a.forget_catalog();
    Ok(Json(a.repos_state().await))
}

/// "Check now" of one repository (202 + task `apps.repo-check`).
pub(super) async fn repo_check_post(
    State(st): State<AppsState>,
    hd: HeaderMap,
    UrlPath(id): UrlPath<String>,
) -> Res<Response> {
    let a = asvc(&st)?;
    let who = admin(&a, &hd)?;
    if a.repos.get().and_then(|r| r.get(&id)).is_none() {
        return Err(Error::not_found(format!("no repository {id}")));
    }
    audit(&who, "repo-check", &id);
    Ok(accepted(spawn_check(&a, &who, &id)?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rynas_apps::online::test_signer::TestKey;

    fn repo(id: &str, url: &str, key: &str) -> AppRepo {
        AppRepo {
            id: id.into(),
            name: "Demo apps".into(),
            url: url.into(),
            key: key.into(),
        }
    }

    #[test]
    fn repositories_are_checked_kept_and_removed() {
        let t = tempfile::tempdir().unwrap();
        let k = TestKey::new(7);
        let r = Repos::new(t.path().to_path_buf());
        let file = format!("untrusted comment: minisign public key\n{}\n", k.public());
        let added = r.add(&repo("demo", "https://example.org/apps", &file)).unwrap();
        assert_eq!(added.url, "https://example.org/apps/");
        assert_eq!(added.key, k.public());
        for (bad, field) in [
            (repo("rynas", "https://a.org/", &file), "id"),
            (repo("De-mo", "https://a.org/", &file), "id"),
            (repo("demo", "https://b.org/", &file), "id"),
            (repo("other", "http://a.org/", &file), "url"),
            (repo("other", "https://example.org/apps/", &file), "url"),
            (repo("other", "https://a.org/", "RWQnotakey"), "key"),
        ] {
            assert_eq!(r.add(&bad).unwrap_err().0, field, "{bad:?}");
        }
        assert_eq!(r.state(&added, 0).key_id.len(), 16);
        // kept across a restart
        let r = Repos::new(t.path().to_path_buf());
        assert_eq!(r.list(), vec![added.clone()]);
        std::fs::create_dir_all(t.path().join("demo/current")).unwrap();
        assert!(r.remove("demo").unwrap());
        assert!(!t.path().join("demo").exists());
        assert!(!r.remove("demo").unwrap());
        assert!(Repos::new(t.path().to_path_buf()).list().is_empty());
    }

    #[test]
    fn a_list_that_cannot_be_saved_stays_as_it_was() {
        let t = tempfile::tempdir().unwrap();
        let k = TestKey::new(7);
        let r = Repos::new(t.path().to_path_buf());
        let added = r.add(&repo("demo", "https://example.org/apps/", &k.public())).unwrap();
        // a folder in the place of the new file: the write fails, also for root
        let new = t.path().join(".repos.json.new");
        std::fs::create_dir(&new).unwrap();
        assert!(r.add(&repo("other", "https://a.org/", &k.public())).is_err());
        assert!(r.remove("demo").is_err());
        assert_eq!(r.list(), vec![added]);
        std::fs::remove_dir(&new).unwrap();
        assert!(r.remove("demo").unwrap());
    }
}
