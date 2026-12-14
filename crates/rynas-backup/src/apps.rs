//! B2 apps, NAS side without Docker calls (package A — docs/backup/b2-work-packages.md):
//! checks of a job's [`AppBackup`] sources when the job is saved, and the pure decisions of an
//! app's backup (which folders of a stack are read, which are left out and why).
//!
//! The dumps and hooks of an app are checked by [`crate::dumps`] (package B).

use rynas_api_types::backup::{
    APP_DUMPS_MAX, APP_HOOKS_MAX, AppBackup, AppFolder, AppFolderRole, AppMount, BackupSource, DbDump, DbEngine,
    SkipReason, SkippedFolder,
};

/// Whether an app may be saved in a job: the stack name, the excludes, the dumps and hooks.
pub fn validate(app: &mut AppBackup) -> Result<(), String> {
    app.stack = app.stack.trim().to_string();
    let ok = !app.stack.is_empty()
        && app.stack.len() <= 64
        && app
            .stack
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_');
    if !ok {
        return Err(format!("invalid stack name {:?}", app.stack));
    }
    if app.dumps.len() > APP_DUMPS_MAX || app.hooks.len() > APP_HOOKS_MAX {
        return Err(format!(
            "app {}: at most {APP_DUMPS_MAX} dumps and {APP_HOOKS_MAX} hooks",
            app.stack
        ));
    }
    app.excludes = app
        .excludes
        .iter()
        .map(|e| e.trim().to_string())
        .filter(|e| !e.is_empty())
        .collect();
    if app.excludes.len() > 64
        || app
            .excludes
            .iter()
            .any(|e| e.len() > 256 || e.chars().any(char::is_control) || e.starts_with('!'))
    {
        return Err(format!(
            "app {}: up to 64 exclude patterns of up to 256 characters",
            app.stack
        ));
    }
    for d in &mut app.dumps {
        crate::dumps::validate_dump(d).map_err(|e| format!("app {}: {e}", app.stack))?;
    }
    for h in &mut app.hooks {
        crate::dumps::validate_hook(h).map_err(|e| format!("app {}: {e}", app.stack))?;
    }
    Ok(())
}

/// Checks across a job's sources: one entry per stack.
pub fn validate_sources(sources: &[BackupSource]) -> Result<(), String> {
    let mut seen: Vec<&str> = Vec::new();
    for s in sources {
        if let BackupSource::App(a) = s {
            if seen.contains(&a.stack.as_str()) {
                return Err(format!("app {} is listed twice", a.stack));
            }
            seen.push(&a.stack);
        }
    }
    Ok(())
}

/// One bind or volume of a stack's services, as rynasd reads it from `docker compose config`
/// and the engine (input of [`classify`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StackMount {
    /// A host folder (`source`) mounted into a service.
    Bind { source: String, mount: AppMount },
    /// A named volume, with its `_data` folder on the host.
    Volume { name: String, data: String, mount: AppMount },
}

/// Which folders a backup of `app` reads, and which it leaves out and why: the stack folder
/// (binds inside it are read with it), the binds outside it unless they are system paths
/// (or hold the stack folder), shared folders (or hold one) or catalogue cache folders, and
/// the named volumes; `outside_folders` / `named_volumes` off leave those out as
/// `turned_off`. A folder inside another outside folder is read with it.
/// `stack_dir` empty: a stack without a folder rynas knows (no stack folder in the answer).
/// `share_paths`: the paths of the NAS' shared folders; `cache_paths`: the host folders of
/// the catalogue entry's cache folders and the data folders of its (disposable) named volumes.
pub fn classify(
    app: &AppBackup,
    stack_dir: &str,
    mounts: &[StackMount],
    share_paths: &[String],
    cache_paths: &[String],
) -> (Vec<AppFolder>, Vec<SkippedFolder>) {
    let stack_dir = (!stack_dir.is_empty()).then(|| norm(stack_dir));
    let shares: Vec<String> = share_paths.iter().map(|p| norm(p)).filter(|p| p != "/").collect();
    let caches: Vec<String> = cache_paths.iter().map(|p| norm(p)).collect();
    let mut outside: Vec<(String, Vec<AppMount>)> = Vec::new();
    let mut volumes: Vec<(String, String)> = Vec::new();
    let mut skipped: Vec<SkippedFolder> = Vec::new();
    let mut skip = |path: String, reason: SkipReason, mount: AppMount| {
        if let Some(s) = skipped.iter_mut().find(|s| s.path == path && s.reason == reason) {
            if !s.mounts.contains(&mount) {
                s.mounts.push(mount);
            }
        } else {
            skipped.push(SkippedFolder { path, reason, mounts: vec![mount] });
        }
    };
    for m in mounts {
        match m {
            StackMount::Bind { source, mount } => {
                let src = norm(source);
                if stack_dir.as_deref().is_some_and(|d| below(&src, d)) {
                    // the stack folder holds it
                    continue;
                }
                let reason = if is_system(&src) || stack_dir.as_deref().is_some_and(|d| below(d, &src)) {
                    Some(SkipReason::System)
                } else if shares.iter().any(|s| below(&src, s) || below(s, &src)) {
                    Some(SkipReason::Share)
                } else if caches.iter().any(|c| below(&src, c)) {
                    Some(SkipReason::Cache)
                } else if !app.outside_folders {
                    Some(SkipReason::TurnedOff)
                } else {
                    None
                };
                match reason {
                    Some(r) => skip(src, r, mount.clone()),
                    None => match outside.iter_mut().find(|(p, _)| *p == src) {
                        Some((_, ms)) if !ms.contains(mount) => ms.push(mount.clone()),
                        Some(_) => {}
                        None => outside.push((src, vec![mount.clone()])),
                    },
                }
            }
            StackMount::Volume { name, data, mount } => {
                let data = norm(data);
                if caches.contains(&data) {
                    skip(data, SkipReason::Cache, mount.clone());
                } else if !app.named_volumes {
                    skip(data, SkipReason::TurnedOff, mount.clone());
                } else if !volumes.iter().any(|(n, _)| n == name) {
                    volumes.push((name.clone(), data));
                }
            }
        }
    }
    // a folder inside another outside folder is read with it
    outside.sort_by(|a, b| a.0.cmp(&b.0));
    let mut kept: Vec<(String, Vec<AppMount>)> = Vec::new();
    for (p, ms) in outside {
        match kept.iter_mut().find(|(k, _)| below(&p, k)) {
            Some((_, kms)) => kms.extend(ms.into_iter().filter(|m| !kms.contains(m)).collect::<Vec<_>>()),
            None => kept.push((p, ms)),
        }
    }
    volumes.sort();
    let mut folders: Vec<AppFolder> =
        stack_dir.into_iter().map(|path| AppFolder { path, role: AppFolderRole::Stack }).collect();
    folders.extend(kept.into_iter().map(|(path, mounts)| AppFolder { path, role: AppFolderRole::Outside { mounts } }));
    folders.extend(volumes.into_iter().map(|(name, path)| AppFolder { path, role: AppFolderRole::Volume { name } }));
    skipped.sort_by(|a, b| a.path.cmp(&b.path));
    (folders, skipped)
}

/// `p` without a trailing slash (`/` stays).
fn norm(p: &str) -> String {
    let t = p.trim_end_matches('/');
    if t.is_empty() { "/".into() } else { t.to_string() }
}

/// `p` is `root` or inside it (both normalized).
fn below(p: &str, root: &str) -> bool {
    root == "/" || p == root || p.strip_prefix(root).is_some_and(|r| r.starts_with('/'))
}

/// Host folders that belong to the system, never to an app: binds of them (`/etc/localtime`,
/// the Docker socket, devices, the engine's own folders) are not backed up with the app.
const SYSTEM_PATHS: &[&str] = &[
    "/etc", "/dev", "/proc", "/sys", "/run", "/var/run", "/usr", "/boot", "/lib", "/lib32", "/lib64", "/bin",
    "/sbin", "/tmp", "/root", "/var/lib/docker", "/var/lib/containerd", "/var/log", "/var/cache",
];

fn is_system(p: &str) -> bool {
    p == "/" || p == "/var" || p == "/var/lib" || SYSTEM_PATHS.iter().any(|s| below(p, s))
        || p.ends_with("/docker.sock")
}

/// Database server images by the last path component of their repository (no registry,
/// owner or tag): exact names only, so exporters, REST layers, admin tools and other
/// images that merely carry the name (`postgres-exporter`, `postgrest`, `pgadmin4`) are
/// not taken for a database.
const POSTGRES_IMAGES: &[&str] = &[
    "postgres",
    "postgresql",
    "postgresql-repmgr",
    "postgis",
    "timescaledb",
    "timescaledb-ha",
    "pgvecto-rs",
    "pgvector",
    "vchord-postgres",
];
const MARIADB_IMAGES: &[&str] = &["mariadb", "mariadb-galera", "mysql", "mysql-server"];

/// The dump a database image suggests (PostgreSQL or MariaDB/MySQL by the last path
/// component of the image's repository, [`POSTGRES_IMAGES`] / [`MARIADB_IMAGES`]), from the
/// variable *names* the service sets and its database user. `None`: not a database image
/// this knows.
pub fn detect_dump(
    service: &str,
    image: &str,
    env_names: &std::collections::BTreeSet<String>,
    users: &std::collections::BTreeMap<String, String>,
) -> Option<DbDump> {
    let repo = image.split('@').next().unwrap_or(image);
    let last = repo.rsplit('/').next().unwrap_or(repo);
    let name = last.split(':').next().unwrap_or(last).to_ascii_lowercase();
    let has = |v: &str| env_names.contains(v);
    let dump = |engine, user: String, password_env: &str| DbDump {
        engine,
        service: service.to_string(),
        databases: Vec::new(),
        user,
        password_env: password_env.to_string(),
        path: String::new(),
    };
    if POSTGRES_IMAGES.contains(&name.as_str()) {
        let user = users.get("POSTGRES_USER").cloned().unwrap_or_default();
        let pw = if has("POSTGRES_PASSWORD") { "POSTGRES_PASSWORD" } else { "" };
        return Some(dump(DbEngine::Postgres, user, pw));
    }
    if MARIADB_IMAGES.contains(&name.as_str()) {
        for root in ["MARIADB_ROOT_PASSWORD", "MYSQL_ROOT_PASSWORD"] {
            if has(root) {
                return Some(dump(DbEngine::Mariadb, "root".into(), root));
            }
        }
        for (u, p) in [("MARIADB_USER", "MARIADB_PASSWORD"), ("MYSQL_USER", "MYSQL_PASSWORD")] {
            if let Some(user) = users.get(u)
                && has(p)
            {
                return Some(dump(DbEngine::Mariadb, user.clone(), p));
            }
        }
        return Some(dump(DbEngine::Mariadb, "root".into(), ""));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stack_names_are_checked() {
        assert!(validate(&mut AppBackup::new("immich")).is_ok());
        assert!(validate(&mut AppBackup::new("Immich")).is_err());
        assert!(validate(&mut AppBackup::new("../x")).is_err());
        let twice = [BackupSource::App(AppBackup::new("a")), BackupSource::App(AppBackup::new("a"))];
        assert!(validate_sources(&twice).is_err());
    }

    fn bind(src: &str, service: &str, target: &str) -> StackMount {
        StackMount::Bind {
            source: src.into(),
            mount: AppMount { service: service.into(), target: target.into(), read_only: false },
        }
    }

    #[test]
    fn folders_of_a_stack_are_classified() {
        let mounts = vec![
            bind("/vol1/docker/stacks/immich/postgres", "database", "/var/lib/postgresql/data"),
            bind("/ssd/immich/thumbs/", "server", "/data/thumbs"),
            bind("/ssd/immich/thumbs/small", "ml", "/small"),
            bind("/ssd/immich/thumbs", "ml", "/thumbs"),
            bind("/vol1/photos/2024", "server", "/data/library"),
            bind("/vol1", "server", "/everything"),
            bind("/vol1/docker/stacks", "server", "/stacks"),
            bind("/etc/localtime", "server", "/etc/localtime"),
            bind("/var/run/docker.sock", "server", "/var/run/docker.sock"),
            bind("/ssd/immich/cache", "ml", "/cache"),
            StackMount::Volume {
                name: "immich_pg".into(),
                data: "/vol1/docker/engine/volumes/immich_pg/_data".into(),
                mount: AppMount { service: "database".into(), target: "/pg".into(), read_only: false },
            },
            StackMount::Volume {
                name: "immich_model-cache".into(),
                data: "/vol1/docker/engine/volumes/immich_model-cache/_data".into(),
                mount: AppMount { service: "ml".into(), target: "/m".into(), read_only: false },
            },
        ];
        let shares = vec!["/vol1/photos".to_string()];
        let caches =
            vec!["/ssd/immich/cache".to_string(), "/vol1/docker/engine/volumes/immich_model-cache/_data".to_string()];
        let app = AppBackup::new("immich");
        let (folders, skipped) = classify(&app, "/vol1/docker/stacks/immich/", &mounts, &shares, &caches);
        assert_eq!(folders.len(), 3, "{folders:?}");
        assert_eq!(folders[0], AppFolder { path: "/vol1/docker/stacks/immich".into(), role: AppFolderRole::Stack });
        assert_eq!(folders[1].path, "/ssd/immich/thumbs");
        let AppFolderRole::Outside { mounts: ms } = &folders[1].role else { panic!() };
        assert_eq!(ms.len(), 3, "the inner folder and the same folder twice merge: {ms:?}");
        assert_eq!(folders[2].role, AppFolderRole::Volume { name: "immich_pg".into() });
        let reason = |p: &str| skipped.iter().find(|s| s.path == p).map(|s| s.reason);
        assert_eq!(reason("/vol1/photos/2024"), Some(SkipReason::Share));
        assert_eq!(reason("/vol1"), Some(SkipReason::System), "holds the stack folder");
        assert_eq!(reason("/vol1/docker/stacks"), Some(SkipReason::System));
        assert_eq!(reason("/etc/localtime"), Some(SkipReason::System));
        assert_eq!(reason("/var/run/docker.sock"), Some(SkipReason::System));
        assert_eq!(reason("/ssd/immich/cache"), Some(SkipReason::Cache));
        assert_eq!(reason("/vol1/docker/engine/volumes/immich_model-cache/_data"), Some(SkipReason::Cache));
        assert!(reason("/vol1/docker/stacks/immich/postgres").is_none(), "inside the stack folder");
        // a project without a folder rynas knows: its binds as folders, no stack folder
        let (folders, _) = classify(&app, "", &mounts[..2], &shares, &caches);
        let paths: Vec<&str> = folders.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(paths, ["/ssd/immich/thumbs", "/vol1/docker/stacks/immich/postgres"]);

        let mut off = app.clone();
        off.outside_folders = false;
        off.named_volumes = false;
        let (folders, skipped) = classify(&off, "/vol1/docker/stacks/immich", &mounts, &shares, &caches);
        assert_eq!(folders.len(), 1);
        let turned_off: Vec<&str> =
            skipped.iter().filter(|s| s.reason == SkipReason::TurnedOff).map(|s| s.path.as_str()).collect();
        assert_eq!(
            turned_off,
            ["/ssd/immich/thumbs", "/ssd/immich/thumbs/small", "/vol1/docker/engine/volumes/immich_pg/_data"]
        );
    }

    #[test]
    fn database_images_suggest_dumps() {
        let names = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<std::collections::BTreeSet<_>>();
        let users = |v: &[(&str, &str)]| {
            v.iter().map(|(a, b)| (a.to_string(), b.to_string())).collect::<std::collections::BTreeMap<_, _>>()
        };
        let pg = detect_dump(
            "database",
            "ghcr.io/immich-app/postgres:14-vectorchord@sha256:ab",
            &names(&["POSTGRES_PASSWORD"]),
            &users(&[("POSTGRES_USER", "immich")]),
        )
        .unwrap();
        assert_eq!((pg.engine, pg.user.as_str(), pg.password_env.as_str()), (DbEngine::Postgres, "immich", "POSTGRES_PASSWORD"));
        let mut checked = pg.clone();
        assert!(crate::dumps::validate_dump(&mut checked).is_ok());
        let m = detect_dump("db", "mariadb:11", &names(&["MYSQL_ROOT_PASSWORD"]), &users(&[])).unwrap();
        assert_eq!((m.user.as_str(), m.password_env.as_str()), ("root", "MYSQL_ROOT_PASSWORD"));
        let m = detect_dump("db", "lscr.io/linuxserver/mariadb", &names(&["MYSQL_PASSWORD"]), &users(&[("MYSQL_USER", "app")]))
            .unwrap();
        assert_eq!((m.user.as_str(), m.password_env.as_str()), ("app", "MYSQL_PASSWORD"));
        assert!(detect_dump("redis", "valkey/valkey:9", &names(&[]), &users(&[])).is_none());
        assert!(detect_dump("app", "ghcr.io/immich-app/immich-server:v2", &names(&[]), &users(&[])).is_none());
    }

    /// Only the database servers' own repositories suggest a dump: exporters, REST layers
    /// and admin tools that carry the name do not.
    #[test]
    fn exporters_and_tools_are_not_databases() {
        let none = std::collections::BTreeSet::new();
        let users = std::collections::BTreeMap::new();
        let engine = |img: &str| detect_dump("s", img, &none, &users).map(|d| d.engine);
        for img in [
            "postgres:16",
            "docker.io/library/postgres:16-alpine",
            "localhost:5000/postgres",
            "postgis/postgis:16-3.4",
            "timescale/timescaledb:latest-pg16",
            "timescale/timescaledb-ha:pg16",
            "tensorchord/pgvecto-rs:pg14-v0.2.0",
            "pgvector/pgvector:pg16",
            "bitnami/postgresql:16",
            "bitnami/postgresql-repmgr:16",
        ] {
            assert_eq!(engine(img), Some(DbEngine::Postgres), "{img}");
        }
        for img in ["mysql:8", "mysql/mysql-server:8.0", "bitnami/mariadb:11", "bitnami/mariadb-galera:11", "bitnami/mysql"] {
            assert_eq!(engine(img), Some(DbEngine::Mariadb), "{img}");
        }
        for img in [
            "prometheuscommunity/postgres-exporter:v0.15",
            "quay.io/prometheuscommunity/postgres-exporter",
            "postgrest/postgrest:v12",
            "dpage/pgadmin4",
            "prom/mysqld-exporter",
            "bitnami/postgres-exporter",
            "bitnami/mariadb-exporter",
            "adminer",
            "my-postgres-backup:1",
        ] {
            assert_eq!(engine(img), None, "{img}");
        }
    }
}
