//! Backup presets of a catalogue entry (B2, `docs/backup/plan.md` "B2 API"): the optional
//! `[[backup.dump]]` tables of `app.toml`, one per database the app keeps, which the backup
//! job editor proposes when the app is added to a job (`GET /api/v1/backup/apps`).
//!
//! ```toml
//! [[backup.dump]]
//! engine = "postgres"            # postgres | mariadb | sqlite
//! service = "database"           # the compose service running the database
//! user = "postgres"              # optional: the image's own user when empty
//! password_env = "POSTGRES_PASSWORD"  # the *name* of the container's variable, never a value
//! databases = []                 # optional: empty dumps every database (and the roles)
//!
//! [[backup.dump]]
//! engine = "sqlite"
//! service = "server"
//! path = "/data/db.sqlite3"      # the file as the container sees it, in one of its binds
//! ```
//!
//! Presets change nothing installed: adding or changing them does not bump the entry's
//! `version`. Checked with the entry ([`check`]): the service exists, the variable is set in
//! it, a SQLite file lies in one of the service's folders.

use rynas_api_types::backup::{APP_DUMPS_MAX, DbDump, DbEngine};
use serde::{Deserialize, Serialize};
use yaml_serde::Value;

use crate::manifest::AppManifest;

/// `[backup]` of `app.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct BackupSpec {
    #[serde(default)]
    pub dump: Vec<DumpPreset>,
}

/// One `[[backup.dump]]`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DumpPreset {
    pub engine: DbEngine,
    pub service: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub databases: Vec<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub user: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub password_env: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub path: String,
}

impl DumpPreset {
    pub fn to_dump(&self) -> DbDump {
        DbDump {
            engine: self.engine,
            service: self.service.clone(),
            databases: self.databases.clone(),
            user: self.user.clone(),
            password_env: self.password_env.clone(),
            path: self.path.clone(),
        }
    }
}

/// The dump presets of an entry (none without `[backup]`).
pub fn presets(m: &AppManifest) -> Vec<DbDump> {
    m.backup.iter().flat_map(|b| b.dump.iter().map(DumpPreset::to_dump)).collect()
}

fn ident_ok(s: &str) -> bool {
    !s.is_empty() && s.len() <= 64 && s.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

fn env_ok(s: &str) -> bool {
    let mut b = s.bytes();
    s.len() <= 128 && b.next().is_some_and(|c| c.is_ascii_alphabetic() || c == b'_') && b.all(|c| c.is_ascii_alphanumeric() || c == b'_')
}

/// The variable names a service sets (`environment:` as a map or a list).
fn env_names(svc: &Value) -> Vec<String> {
    match svc.get("environment") {
        Some(Value::Mapping(m)) => m.keys().filter_map(|k| k.as_str().map(str::to_string)).collect(),
        Some(Value::Sequence(s)) => s
            .iter()
            .filter_map(Value::as_str)
            .map(|i| i.split_once('=').map_or(i, |(k, _)| k).to_string())
            .collect(),
        _ => Vec::new(),
    }
}

/// The container folders a service mounts (short `src:target[:mode]` or long syntax).
fn targets(svc: &Value) -> Vec<String> {
    svc.get("volumes")
        .and_then(Value::as_sequence)
        .into_iter()
        .flatten()
        .filter_map(|v| match v {
            Value::String(s) => s.split(':').nth(1).map(str::to_string),
            Value::Mapping(m) => m.get("target").and_then(Value::as_str).map(str::to_string),
            _ => None,
        })
        .collect()
}

/// What is wrong with an entry's presets against its compose file (empty: nothing).
pub fn check(m: &AppManifest, compose: &Value) -> Vec<String> {
    let Some(spec) = &m.backup else {
        return Vec::new();
    };
    let mut issues = Vec::new();
    if spec.dump.len() > APP_DUMPS_MAX {
        issues.push(format!("backup: at most {APP_DUMPS_MAX} dumps"));
    }
    let services = crate::compose::services(compose);
    for (i, d) in spec.dump.iter().enumerate() {
        let at = format!("backup.dump[{i}]");
        let Some((_, svc)) = services.iter().find(|(n, _)| *n == d.service) else {
            issues.push(format!("{at}: service `{}` is not in compose.yaml", d.service));
            continue;
        };
        if !d.user.is_empty() && !ident_ok(&d.user) {
            issues.push(format!("{at}: invalid user `{}`", d.user));
        }
        if d.databases.iter().any(|n| !ident_ok(n)) {
            issues.push(format!("{at}: database names are letters, digits, - _ ."));
        }
        if !d.password_env.is_empty() {
            if !env_ok(&d.password_env) {
                issues.push(format!("{at}: invalid variable name `{}`", d.password_env));
            } else if !env_names(svc).contains(&d.password_env) {
                issues.push(format!("{at}: service `{}` does not set `{}`", d.service, d.password_env));
            }
        }
        match d.engine {
            DbEngine::Sqlite => {
                let ok = d.path.starts_with('/') && !d.path.split('/').any(|c| c == "..");
                let inside = targets(svc).iter().any(|t| {
                    let t = t.trim_end_matches('/');
                    d.path.strip_prefix(t).is_some_and(|rest| rest.starts_with('/'))
                });
                if !ok || !inside {
                    issues.push(format!(
                        "{at}: the SQLite file `{}` must be an absolute path inside a folder `{}` mounts",
                        d.path, d.service
                    ));
                }
                if !d.databases.is_empty() || !d.user.is_empty() || !d.password_env.is_empty() {
                    issues.push(format!("{at}: SQLite takes only `service` and `path`"));
                }
            }
            DbEngine::Postgres | DbEngine::Mariadb => {
                if !d.path.is_empty() {
                    issues.push(format!("{at}: `path` is for SQLite only"));
                }
            }
        }
    }
    issues
}

#[cfg(test)]
mod tests {
    use super::*;

    fn compose() -> Value {
        crate::compose::parse(
            "services:\n  db:\n    image: postgres:16\n    environment:\n      POSTGRES_PASSWORD: x\n  app:\n    image: a:1\n    environment: [\"A=1\"]\n    volumes:\n      - ${DATA}:/data\n      - type: bind\n        source: ./c\n        target: /config\n",
        )
        .unwrap()
    }

    fn spec(toml_text: &str) -> BackupSpec {
        toml::from_str(toml_text).unwrap()
    }

    #[test]
    fn presets_are_checked_against_the_compose_file() {
        let good = spec(
            "[[dump]]\nengine = \"postgres\"\nservice = \"db\"\nuser = \"postgres\"\npassword_env = \"POSTGRES_PASSWORD\"\n\n[[dump]]\nengine = \"sqlite\"\nservice = \"app\"\npath = \"/config/app.db\"\n",
        );
        let issues = |b: &BackupSpec| {
            let mut m: AppManifest = toml::from_str(include_str!("../../../apps/vaultwarden/app.toml")).unwrap();
            m.backup = Some(b.clone());
            check(&m, &compose())
        };
        assert!(issues(&good).is_empty(), "{:?}", issues(&good));
        let mut bad = good.clone();
        bad.dump[0].password_env = "MISSING".into();
        bad.dump[1].path = "/elsewhere/app.db".into();
        assert_eq!(issues(&bad).len(), 2, "{:?}", issues(&bad));
        bad.dump[0].service = "nope".into();
        assert!(issues(&bad)[0].contains("not in compose.yaml"));
        assert!(toml::from_str::<BackupSpec>("[[dump]]\nengine = \"oracle\"\nservice = \"db\"\n").is_err());
        assert!(toml::from_str::<BackupSpec>("[[dump]]\nengine = \"sqlite\"\nservice = \"db\"\npassword = \"x\"\n").is_err());
    }

    #[test]
    fn the_catalogue_presets_load_and_map_to_dumps() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../apps");
        let mut with = Vec::new();
        for id in ["immich", "nextcloud", "paperless-ngx", "vaultwarden", "mealie"] {
            let m: AppManifest = toml::from_str(&std::fs::read_to_string(dir.join(id).join("app.toml")).unwrap()).unwrap();
            let p = presets(&m);
            assert!(!p.is_empty(), "{id} has dump presets");
            with.push((id, p));
        }
        assert_eq!(with[0].1[0].engine, DbEngine::Postgres);
        assert_eq!(with[1].1[0].engine, DbEngine::Mariadb);
        assert_eq!(with[3].1[0].path, "/data/db.sqlite3");
    }
}
