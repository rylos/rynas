//! Read-only facts of a stack for its backup (B2, `docs/backup/plan.md` "B2 API"): the
//! mounts of every service (binds and named volumes) from `docker compose config`, the image
//! each service runs, and the order compose starts the services in. Nothing here changes the
//! stack or calls the engine: rynasd runs the command and hands the output in.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::Value;

/// One mount of a service in the interpolated compose model.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServiceMount {
    /// A host folder (or file), absolute as compose resolved it.
    Bind {
        service: String,
        source: String,
        target: String,
        read_only: bool,
    },
    /// A named volume: its key in the compose file and the engine's name for it
    /// (`<project>_<key>`, or the `name:` / external name given); `external`: declared
    /// `external: true` (made and shared outside the stack).
    Volume {
        service: String,
        key: String,
        name: String,
        target: String,
        read_only: bool,
        external: bool,
    },
}

/// The parts of `docker compose config --format json` a backup reads.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct StackModel {
    /// Service names, sorted.
    pub services: Vec<String>,
    pub mounts: Vec<ServiceMount>,
    /// The image reference of each service as the compose file gives it.
    pub images: BTreeMap<String, String>,
    /// Services in the order compose starts them: every service after the ones it depends
    /// on, ties by name.
    pub start_order: Vec<String>,
    /// The environment variable *names* of each service and the values of the few that are
    /// not secrets and name a database user (`POSTGRES_USER`, `MARIADB_USER`, …).
    pub env: BTreeMap<String, ServiceEnv>,
}

/// The variables of a service that a dump preset may name.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ServiceEnv {
    /// Every variable name the service sets (values are never kept: they may be secrets).
    pub names: BTreeSet<String>,
    /// The values of [`USER_VARS`] the service sets.
    pub users: BTreeMap<String, String>,
}

/// Variables whose value is a database user name (kept to propose dump presets).
pub const USER_VARS: &[&str] = &["POSTGRES_USER", "MARIADB_USER", "MYSQL_USER"];

/// Parses `docker compose config --format json`.
pub fn parse_model(json: &str) -> Result<StackModel, String> {
    let v: Value = serde_json::from_str(json).map_err(|e| format!("compose config: {e}"))?;
    let services = v
        .get("services")
        .and_then(Value::as_object)
        .ok_or("compose config: no services")?;
    let volumes = v.get("volumes").and_then(Value::as_object);
    let project = v.get("name").and_then(Value::as_str).unwrap_or_default();
    let mut m = StackModel::default();
    let mut deps: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for (name, s) in services {
        m.services.push(name.clone());
        if let Some(img) = s.get("image").and_then(Value::as_str) {
            m.images.insert(name.clone(), img.to_string());
        }
        let d = deps.entry(name.clone()).or_default();
        match s.get("depends_on") {
            Some(Value::Object(o)) => d.extend(o.keys().cloned()),
            Some(Value::Array(a)) => d.extend(a.iter().filter_map(Value::as_str).map(str::to_string)),
            _ => {}
        }
        let mut env = ServiceEnv::default();
        match s.get("environment") {
            Some(Value::Object(o)) => {
                for (k, val) in o {
                    env.names.insert(k.clone());
                    if USER_VARS.contains(&k.as_str())
                        && let Some(u) = val.as_str()
                    {
                        env.users.insert(k.clone(), u.to_string());
                    }
                }
            }
            Some(Value::Array(a)) => {
                for item in a.iter().filter_map(Value::as_str) {
                    let (k, val) = item.split_once('=').unwrap_or((item, ""));
                    env.names.insert(k.to_string());
                    if USER_VARS.contains(&k) {
                        env.users.insert(k.to_string(), val.to_string());
                    }
                }
            }
            _ => {}
        }
        m.env.insert(name.clone(), env);
        for mnt in s.get("volumes").and_then(Value::as_array).into_iter().flatten() {
            let target = mnt.get("target").and_then(Value::as_str).unwrap_or_default().to_string();
            let source = mnt.get("source").and_then(Value::as_str).unwrap_or_default();
            let read_only = mnt.get("read_only").and_then(Value::as_bool).unwrap_or(false);
            if target.is_empty() || source.is_empty() {
                // an anonymous volume or a tmpfs: nothing a restore could give back
                continue;
            }
            match mnt.get("type").and_then(Value::as_str) {
                Some("bind") => m.mounts.push(ServiceMount::Bind {
                    service: name.clone(),
                    source: source.to_string(),
                    target,
                    read_only,
                }),
                Some("volume") => {
                    let decl = volumes.and_then(|vs| vs.get(source));
                    let real = decl
                        .and_then(|d| d.get("name"))
                        .and_then(Value::as_str)
                        .map(str::to_string)
                        .unwrap_or_else(|| {
                            if project.is_empty() { source.to_string() } else { format!("{project}_{source}") }
                        });
                    let external = decl.and_then(|d| d.get("external")).and_then(Value::as_bool).unwrap_or(false);
                    m.mounts.push(ServiceMount::Volume {
                        service: name.clone(),
                        key: source.to_string(),
                        name: real,
                        target,
                        read_only,
                        external,
                    });
                }
                _ => {}
            }
        }
    }
    m.services.sort();
    m.start_order = start_order(&deps);
    Ok(m)
}

/// Every service after the ones it depends on (a cycle, which compose refuses, is broken by
/// name order); ties by name.
pub fn start_order(deps: &BTreeMap<String, BTreeSet<String>>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut done: BTreeSet<&str> = BTreeSet::new();
    while out.len() < deps.len() {
        let ready: Vec<&String> = deps
            .iter()
            .filter(|(s, d)| {
                !done.contains(s.as_str())
                    && d.iter().all(|x| done.contains(x.as_str()) || !deps.contains_key(x))
            })
            .map(|(s, _)| s)
            .collect();
        let next: Vec<&String> = if ready.is_empty() {
            // a cycle: take the first remaining service by name
            deps.keys().filter(|s| !done.contains(s.as_str())).take(1).collect()
        } else {
            ready
        };
        for s in next {
            done.insert(s);
            out.push(s.clone());
        }
    }
    out
}

/// The image of a service pinned to what ran: `postgres:16` and the registry digest
/// `postgres@sha256:…` give `postgres:16@sha256:…`; a reference already pinned stays.
pub fn pinned_image(image: &str, digest: Option<&str>) -> String {
    if image.contains('@') {
        return image.to_string();
    }
    match digest.and_then(|d| d.split_once('@')).map(|(_, h)| h) {
        Some(h) if h.starts_with("sha256:") => format!("{image}@{h}"),
        _ => image.to_string(),
    }
}

/// The data folder of a named volume in the engine's data root (when the engine does not
/// answer with its mount point).
pub fn volume_data_dir(data_root: &str, name: &str) -> String {
    format!("{}/volumes/{name}/_data", data_root.trim_end_matches('/'))
}

#[cfg(test)]
mod tests {
    use super::*;

    const CONFIG: &str = r#"{
      "name": "immich",
      "services": {
        "server": {
          "image": "ghcr.io/immich-app/immich-server:v2.4.1",
          "depends_on": {"database": {"condition": "service_healthy"}, "redis": {"condition": "service_started"}},
          "environment": {"DB_PASSWORD": "secret", "DB_USERNAME": "postgres"},
          "volumes": [
            {"type": "bind", "source": "/vol1/photos", "target": "/data/library", "read_only": true},
            {"type": "bind", "source": "/etc/localtime", "target": "/etc/localtime", "read_only": true},
            {"type": "volume", "source": "model-cache", "target": "/cache", "volume": {}},
            {"type": "volume", "target": "/anonymous"}
          ]
        },
        "database": {
          "image": "ghcr.io/immich-app/postgres:14",
          "environment": {"POSTGRES_PASSWORD": "secret", "POSTGRES_USER": "postgres", "POSTGRES_DB": "immich"},
          "volumes": [{"type": "bind", "source": "/vol1/docker/stacks/immich/postgres", "target": "/var/lib/postgresql/data"}]
        },
        "redis": {"image": "valkey/valkey:9", "environment": ["A=1", "MYSQL_USER=x"],
                  "volumes": [{"type": "volume", "source": "ext", "target": "/data"}]}
      },
      "volumes": {"model-cache": {"name": "immich_model-cache"}, "ext": {"name": "shared-ext", "external": true}}
    }"#;

    #[test]
    fn the_model_of_a_stack() {
        let m = parse_model(CONFIG).unwrap();
        assert_eq!(m.services, ["database", "redis", "server"]);
        assert_eq!(m.start_order, ["database", "redis", "server"]);
        assert_eq!(m.images["database"], "ghcr.io/immich-app/postgres:14");
        assert_eq!(m.mounts.len(), 5, "{:?}", m.mounts);
        assert!(m.mounts.contains(&ServiceMount::Volume {
            service: "server".into(),
            key: "model-cache".into(),
            name: "immich_model-cache".into(),
            target: "/cache".into(),
            read_only: false,
            external: false,
        }));
        assert!(
            m.mounts
                .iter()
                .any(|x| matches!(x, ServiceMount::Volume { name, external: true, .. } if name == "shared-ext")),
            "an external volume is marked: {:?}",
            m.mounts
        );
        assert!(m.mounts.contains(&ServiceMount::Bind {
            service: "server".into(),
            source: "/vol1/photos".into(),
            target: "/data/library".into(),
            read_only: true,
        }));
        let db = &m.env["database"];
        assert!(db.names.contains("POSTGRES_PASSWORD"));
        assert_eq!(db.users["POSTGRES_USER"], "postgres");
        assert!(!format!("{m:?}").contains("secret"), "no value of a variable is kept but users");
        assert_eq!(m.env["redis"].users["MYSQL_USER"], "x");
        assert!(parse_model("{}").is_err());
    }

    #[test]
    fn start_order_follows_dependencies_and_survives_a_cycle() {
        let mut d: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        d.insert("a".into(), ["c".to_string()].into());
        d.insert("b".into(), BTreeSet::new());
        d.insert("c".into(), ["b".to_string(), "missing".to_string()].into());
        assert_eq!(start_order(&d), ["b", "c", "a"]);
        d.insert("b".into(), ["a".to_string()].into());
        assert_eq!(start_order(&d).len(), 3);
    }

    #[test]
    fn pinned_images_and_volume_folders() {
        assert_eq!(pinned_image("postgres:16", Some("postgres@sha256:ab")), "postgres:16@sha256:ab");
        assert_eq!(pinned_image("postgres:16@sha256:cd", Some("postgres@sha256:ab")), "postgres:16@sha256:cd");
        assert_eq!(pinned_image("postgres:16", None), "postgres:16");
        assert_eq!(volume_data_dir("/vol1/docker/engine/", "x_y"), "/vol1/docker/engine/volumes/x_y/_data");
    }
}
