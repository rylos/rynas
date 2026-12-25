//! The engine configuration on a rynas volume.
//!
//! ```text
//! /<vol>/docker/              subvolume
//!   engine/                   subvolume: data-root (a separate subvolume: snapshots of
//!                             /<vol>/docker do not include it, images can be pulled again)
//!   containerd/               subvolume: containerd root (images of the containerd store)
//!   stacks/<stack>/           one subvolume per stack (compose.yaml, .env, ./data...)
//!   .snapshots/<stack>/<id>   read-only snapshots of a stack (and <id>.json)
//! ```
//!
//! - `/etc/docker/daemon.json` is **merged**: `data-root` is rynas's; `log-driver: local`,
//!   `live-restore: true` and `default-address-pools` are added only when the file has no
//!   value of its own; every other key stays as it is. A file that is not a JSON object is
//!   never replaced (the apply fails and says so).
//! - `/etc/containerd/config.toml`: the top-level `root = "…"` line is set (replaced or
//!   inserted before the first table), the rest of the file is kept with its comments.
//! - Drop-ins `RequiresMountsFor=` for `docker.service` and `containerd.service`: the engine
//!   never starts on an empty folder of the system disk before the volume is mounted.

use std::path::Path;

use rynas_api_types::docker::{AddressPool, DockerSettings};
use serde_json::{Map, Value};

pub const DAEMON_JSON: &str = "/etc/docker/daemon.json";
pub const CONTAINERD_TOML: &str = "/etc/containerd/config.toml";
pub const DOCKER_DROPIN: &str = "/etc/systemd/system/docker.service.d/rynas-mounts.conf";
pub const CONTAINERD_DROPIN: &str = "/etc/systemd/system/containerd.service.d/rynas-mounts.conf";
/// Defaults of an engine nobody configured.
pub const DEFAULT_DATA_ROOT: &str = "/var/lib/docker";
pub const DEFAULT_CONTAINERD_ROOT: &str = "/var/lib/containerd";

/// The folders of Docker on a volume.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Layout {
    /// Mount point of the volume (`/vol1`).
    pub volume: String,
}

impl Layout {
    pub fn new(volume_path: impl Into<String>) -> Self {
        let mut volume: String = volume_path.into();
        while volume.len() > 1 && volume.ends_with('/') {
            volume.pop();
        }
        Self { volume }
    }

    /// The layout of a volume label (`vol1` → `/vol1`, the rynas convention; the system
    /// volume → its folder, D-ROOTVOL).
    pub fn of_label(label: &str) -> Self {
        Self::new(rynas_api_types::storage::volume_dir(label))
    }

    pub fn docker(&self) -> String {
        format!("{}/docker", self.volume)
    }
    pub fn engine(&self) -> String {
        format!("{}/docker/engine", self.volume)
    }
    pub fn containerd(&self) -> String {
        format!("{}/docker/containerd", self.volume)
    }
    pub fn stacks(&self) -> String {
        format!("{}/docker/stacks", self.volume)
    }
    pub fn snapshots(&self) -> String {
        format!("{}/docker/.snapshots", self.volume)
    }
    pub fn stack(&self, name: &str) -> String {
        format!("{}/{name}", self.stacks())
    }
    pub fn stack_snapshots(&self, name: &str) -> String {
        format!("{}/{name}", self.snapshots())
    }

    /// Subvolumes, in creation order.
    pub fn subvolumes(&self) -> [String; 4] {
        [
            self.docker(),
            self.engine(),
            self.containerd(),
            self.stacks(),
        ]
    }
}

/// `daemon.json` with rynas's values merged in. `existing` is the current file (`None`: no
/// file). Errors when the file is not a JSON object: it is never overwritten then.
///
/// `default-address-pools` is rynas's when it is absent, or when it is exactly the single
/// pool rynas wrote before (`previous`, the last applied setting, or the default): then a
/// changed `pool` replaces it. Any other value is the administrator's and stays. The legacy
/// `graph` key (the data-root before Docker 17.05, refused next to `data-root`) is dropped.
pub fn merge_daemon_json(
    existing: Option<&str>,
    layout: &Layout,
    pool: &AddressPool,
    previous: Option<&AddressPool>,
) -> Result<String, String> {
    let mut map: Map<String, Value> = match existing.map(str::trim) {
        None | Some("") => Map::new(),
        Some(t) => match serde_json::from_str::<Value>(t) {
            Ok(Value::Object(m)) => m,
            Ok(_) => {
                return Err(format!(
                    "{DAEMON_JSON} is not a JSON object: fix it by hand"
                ));
            }
            Err(e) => {
                return Err(format!(
                    "{DAEMON_JSON} is not valid JSON ({e}): fix it by hand"
                ));
            }
        },
    };
    map.insert("data-root".into(), Value::String(layout.engine()));
    map.remove("graph");
    // options written for Docker's default driver (`json-file`) keep it, unless `local` takes
    // them too: dockerd does not start with an option its driver does not know
    let opts_fit = map
        .get("log-opts")
        .and_then(Value::as_object)
        .is_none_or(|o| o.keys().all(|k| LOCAL_OPTS.contains(&k.as_str())));
    if opts_fit {
        map.entry("log-driver")
            .or_insert_with(|| Value::String("local".into()));
    }
    map.entry("live-restore").or_insert(Value::Bool(true));
    let pool_json = |p: &AddressPool| serde_json::json!([{ "base": p.base, "size": p.size }]);
    let ours = |v: &Value| {
        *v == pool_json(&AddressPool::default()) || previous.is_some_and(|p| *v == pool_json(p))
    };
    let keep = map
        .get("default-address-pools")
        .is_some_and(|v| v.as_array().is_some_and(|a| !a.is_empty()) && !ours(v));
    if !keep {
        map.insert(
            "default-address-pools".into(),
            serde_json::json!([{ "base": pool.base, "size": pool.size }]),
        );
    }
    let mut out = serde_json::to_string_pretty(&Value::Object(map)).map_err(|e| e.to_string())?;
    out.push('\n');
    Ok(out)
}

/// `log-opts` the `local` driver accepts in every engine (`labels`, `env` and `tag` only from
/// 29.5; `mode` and `max-buffer-size` belong to no driver).
const LOCAL_OPTS: &[&str] = &["max-size", "max-file", "compress", "mode", "max-buffer-size"];

/// `log-opts` the journald driver accepts: dockerd refuses to start with any other one (a
/// `max-size` of the `local` or `json-file` driver).
const JOURNALD_OPTS: &[&str] = &["tag", "labels", "labels-regex", "env", "env-regex", "mode", "max-buffer-size"];

/// A merged `daemon.json` with the container logs in the system journal (`journal`), so the
/// data root is not written for every log line; back to `local` only when rynas had set the
/// journal (`was_journal`) and the file still says so, else the file's own choice stays.
pub fn log_driver(daemon_json: &str, journal: bool, was_journal: bool) -> String {
    let Ok(Value::Object(mut map)) = serde_json::from_str::<Value>(daemon_json) else {
        return daemon_json.to_string();
    };
    let is_journal = map.get("log-driver").and_then(Value::as_str) == Some("journald");
    if journal {
        map.insert("log-driver".into(), Value::String("journald".into()));
        if let Some(Value::Object(o)) = map.get_mut("log-opts") {
            o.retain(|k, _| JOURNALD_OPTS.contains(&k.as_str()));
        }
    } else if was_journal && is_journal {
        map.insert("log-driver".into(), Value::String("local".into()));
        if let Some(Value::Object(o)) = map.get_mut("log-opts") {
            o.retain(|k, _| LOCAL_OPTS.contains(&k.as_str()));
        }
    } else {
        return daemon_json.to_string();
    }
    let mut out = serde_json::to_string_pretty(&Value::Object(map)).unwrap_or_else(|_| daemon_json.to_string());
    out.push('\n');
    out
}

/// The log driver a `daemon.json` text sets (`None`: Docker's default, `json-file`).
pub fn log_driver_of(daemon_json: Option<&str>) -> Option<String> {
    let v: Value = serde_json::from_str(daemon_json?.trim()).ok()?;
    v.get("log-driver")?.as_str().map(str::to_string)
}

/// The data-root a `daemon.json` text sets (`None`: the default).
pub fn data_root_of(daemon_json: Option<&str>) -> Option<String> {
    let v: Value = serde_json::from_str(daemon_json?.trim()).ok()?;
    v.get("data-root")?.as_str().map(str::to_string)
}

/// The top-level `root` of a containerd `config.toml` text.
pub fn containerd_root_of(toml: Option<&str>) -> Option<String> {
    for l in toml?.lines() {
        let t = l.trim();
        if t.starts_with('[') {
            return None;
        }
        if let Some(v) = top_key(t, "root") {
            let v = v.trim();
            // up to the closing quote: a comment may follow
            let quoted = v.strip_prefix(['"', '\'']).and_then(|x| x.split(['"', '\'']).next());
            return Some(quoted.unwrap_or(v).to_string());
        }
    }
    None
}

/// `Some(value text)` when the line is `key = value` (spaces allowed).
fn top_key<'a>(line: &'a str, key: &str) -> Option<&'a str> {
    let rest = line.strip_prefix(key)?;
    let rest = rest.trim_start();
    rest.strip_prefix('=')
}

/// containerd's `config.toml` with the top-level `root` set to `root`; the rest kept.
pub fn merge_containerd_toml(existing: Option<&str>, root: &str) -> String {
    let line = format!("root = \"{root}\"");
    let Some(text) = existing.filter(|t| !t.trim().is_empty()) else {
        // what containerd.io ships, plus the root
        return format!(
            "# containerd of Docker (rynas sets the root on the volume; the rest is containerd.io's default)\ndisabled_plugins = [\"cri\"]\n{line}\n"
        );
    };
    let mut out: Vec<String> = Vec::new();
    let mut done = false;
    let mut in_top = true;
    for l in text.lines() {
        let t = l.trim();
        if in_top && t.starts_with('[') {
            in_top = false;
            if !done {
                // keep a blank line between the top keys and the first table
                while out.last().is_some_and(|x| x.trim().is_empty()) {
                    out.pop();
                }
                out.push(line.clone());
                out.push(String::new());
                done = true;
            }
        }
        if in_top && top_key(t, "root").is_some() {
            if !done {
                out.push(line.clone());
                done = true;
            }
            continue;
        }
        out.push(l.to_string());
    }
    if !done {
        while out.last().is_some_and(|x| x.trim().is_empty()) {
            out.pop();
        }
        out.push(line);
    }
    let mut s = out.join("\n");
    s.push('\n');
    s
}

/// The `RequiresMountsFor=` drop-in of a unit (content without the rynas header).
pub fn dropin(paths: &[String]) -> String {
    format!(
        "# the engine starts only once its folders on the volume are mounted\n[Unit]\nRequiresMountsFor={}\n",
        paths.join(" ")
    )
}

/// The files of the engine configuration for `settings` (`(path, content)`); empty when no
/// volume is chosen. `read` gives the current content of a system file.
pub fn engine_files(
    settings: &DockerSettings,
    previous: Option<&DockerSettings>,
    read: &dyn Fn(&str) -> Option<String>,
) -> Result<Vec<(&'static str, String)>, String> {
    let Some(label) = settings.volume.as_deref() else {
        return Ok(Vec::new());
    };
    let l = Layout::of_label(label);
    let daemon = merge_daemon_json(
        read(DAEMON_JSON).as_deref(),
        &l,
        &settings.address_pool,
        previous.map(|p| &p.address_pool),
    )?;
    let was_journal = previous.is_some_and(|p| p.logs_to_journal);
    Ok(vec![
        (DAEMON_JSON, log_driver(&daemon, settings.logs_to_journal, was_journal)),
        (
            CONTAINERD_TOML,
            merge_containerd_toml(read(CONTAINERD_TOML).as_deref(), &l.containerd()),
        ),
        (DOCKER_DROPIN, dropin(&[l.engine(), l.containerd()])),
        (CONTAINERD_DROPIN, dropin(&[l.containerd()])),
    ])
}

/// The data-root and containerd root the engine uses with the files below `root`.
pub fn effective_roots(root: &Path) -> (String, String) {
    let read = |p: &str| std::fs::read_to_string(crate::under(root, p)).ok();
    (
        data_root_of(read(DAEMON_JSON).as_deref()).unwrap_or_else(|| DEFAULT_DATA_ROOT.into()),
        containerd_root_of(read(CONTAINERD_TOML).as_deref())
            .unwrap_or_else(|| DEFAULT_CONTAINERD_ROOT.into()),
    )
}

/// Checks an `AddressPool`: an IPv4 network in CIDR form and a longer prefix for the
/// networks cut from it.
pub fn check_pool(p: &AddressPool) -> Result<(), String> {
    let (ip, len) = p
        .base
        .split_once('/')
        .ok_or("the base must be in CIDR form, e.g. 10.200.0.0/16")?;
    let addr: std::net::Ipv4Addr = ip.parse().map_err(|_| "not an IPv4 address")?;
    let len: u8 = len.parse().map_err(|_| "invalid prefix length")?;
    if !(8..=28).contains(&len) {
        return Err("the base prefix must be /8 to /28".into());
    }
    let bits = u32::from(addr);
    let mask = if len == 0 { 0 } else { u32::MAX << (32 - len) };
    if bits & !mask != 0 {
        return Err("the base has host bits set".into());
    }
    if p.size <= len || p.size > 30 {
        return Err(format!(
            "the size must be longer than /{len} and at most /30"
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pool() -> AddressPool {
        AddressPool::default()
    }

    #[test]
    fn layout() {
        let l = Layout::of_label("vol1");
        assert_eq!(l.engine(), "/vol1/docker/engine");
        assert_eq!(l.stack("immich"), "/vol1/docker/stacks/immich");
        assert_eq!(
            l.stack_snapshots("immich"),
            "/vol1/docker/.snapshots/immich"
        );
        assert_eq!(
            Layout::new("/srv/data/").stacks(),
            "/srv/data/docker/stacks"
        );
    }

    #[test]
    fn daemon_json_from_nothing() {
        let out = merge_daemon_json(None, &Layout::of_label("vol1"), &pool(), None).unwrap();
        let v: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["data-root"], "/vol1/docker/engine");
        assert_eq!(v["log-driver"], "local");
        assert_eq!(v["live-restore"], true);
        assert_eq!(v["default-address-pools"][0]["base"], "10.200.0.0/16");
        assert_eq!(v["default-address-pools"][0]["size"], 24);
        assert!(out.ends_with("}\n"));
    }

    #[test]
    fn daemon_json_keeps_admin_choices() {
        let old = r#"{"log-driver":"json-file","log-opts":{"max-size":"10m"},"live-restore":false,
            "default-address-pools":[{"base":"172.80.0.0/16","size":24}],"registry-mirrors":["https://m.example"],
            "data-root":"/var/lib/docker"}"#;
        let out = merge_daemon_json(Some(old), &Layout::of_label("vol2"), &pool(), None).unwrap();
        let v: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["data-root"], "/vol2/docker/engine");
        assert_eq!(v["log-driver"], "json-file");
        assert_eq!(v["log-opts"]["max-size"], "10m");
        assert_eq!(v["live-restore"], false);
        assert_eq!(v["default-address-pools"][0]["base"], "172.80.0.0/16");
        assert_eq!(v["registry-mirrors"][0], "https://m.example");
        // options of the default driver that `local` does not know keep the default driver
        let l = Layout::of_label("v");
        let driver = |old: &str| {
            let v: Value = serde_json::from_str(&merge_daemon_json(Some(old), &l, &pool(), None).unwrap()).unwrap();
            v["log-driver"].as_str().map(str::to_string)
        };
        assert_eq!(driver(r#"{"log-opts":{"max-size":"10m","tag":"x"}}"#), None);
        assert_eq!(driver(r#"{"log-opts":{"max-size":"10m"}}"#).as_deref(), Some("local"));
        // an empty pool list counts as none
        let out = merge_daemon_json(
            Some(r#"{"default-address-pools":[]}"#),
            &Layout::of_label("v"),
            &pool(),
            None,
        )
        .unwrap();
        assert!(out.contains("10.200.0.0/16"));
    }

    #[test]
    fn daemon_json_follows_rynas_own_pool_and_drops_graph() {
        let l = Layout::of_label("v");
        let mine = AddressPool {
            base: "10.210.0.0/16".into(),
            size: 24,
        };
        let new = AddressPool {
            base: "10.220.0.0/16".into(),
            size: 26,
        };
        // the default rynas wrote: replaced by the new setting
        let first = merge_daemon_json(None, &l, &pool(), None).unwrap();
        let v: Value =
            serde_json::from_str(&merge_daemon_json(Some(&first), &l, &new, None).unwrap()).unwrap();
        assert_eq!(v["default-address-pools"][0]["base"], "10.220.0.0/16");
        assert_eq!(v["default-address-pools"][0]["size"], 26);
        // the previous setting rynas wrote: replaced too
        let second = merge_daemon_json(None, &l, &mine, None).unwrap();
        let out = merge_daemon_json(Some(&second), &l, &new, Some(&mine)).unwrap();
        assert!(out.contains("10.220.0.0/16") && !out.contains("10.210.0.0/16"));
        // the administrator's own pool stays
        let admin = r#"{"default-address-pools":[{"base":"172.80.0.0/16","size":24}]}"#;
        let out = merge_daemon_json(Some(admin), &l, &new, Some(&mine)).unwrap();
        assert!(out.contains("172.80.0.0/16") && !out.contains("10.220.0.0/16"));
        // `graph` next to `data-root` stops dockerd: dropped
        let out = merge_daemon_json(Some(r#"{"graph":"/var/lib/docker"}"#), &l, &pool(), None).unwrap();
        assert!(!out.contains("graph"));
    }

    #[test]
    fn daemon_json_never_replaces_garbage() {
        assert!(merge_daemon_json(Some("{oops"), &Layout::of_label("v"), &pool(), None).is_err());
        assert!(merge_daemon_json(Some("[1]"), &Layout::of_label("v"), &pool(), None).is_err());
        assert!(merge_daemon_json(Some("  \n"), &Layout::of_label("v"), &pool(), None).is_ok());
        assert_eq!(
            data_root_of(Some(r#"{"data-root":"/x"}"#)).as_deref(),
            Some("/x")
        );
        assert_eq!(data_root_of(Some("{}")), None);
    }

    #[test]
    fn containerd_root_merge() {
        let shipped = "#   Copyright 2018-2022 Docker Inc.\n\ndisabled_plugins = [\"cri\"]\n\n#root = \"/var/lib/containerd\"\n#state = \"/run/containerd\"\n";
        let out = merge_containerd_toml(Some(shipped), "/vol1/docker/containerd");
        assert!(out.contains("#   Copyright") && out.contains("disabled_plugins = [\"cri\"]"));
        assert!(
            out.ends_with("root = \"/vol1/docker/containerd\"\n"),
            "{out}"
        );
        assert_eq!(
            containerd_root_of(Some(&out)).as_deref(),
            Some("/vol1/docker/containerd")
        );

        let v3 = "version = 3\nroot = \"/var/lib/containerd\"\nstate = \"/run/containerd\"\n\n[grpc]\n  address = \"/run/containerd/containerd.sock\"\n  root = \"no\"\n";
        let out = merge_containerd_toml(Some(v3), "/v/docker/containerd");
        assert_eq!(
            out,
            "version = 3\nroot = \"/v/docker/containerd\"\nstate = \"/run/containerd\"\n\n[grpc]\n  address = \"/run/containerd/containerd.sock\"\n  root = \"no\"\n"
        );
        assert_eq!(containerd_root_of(Some("root = \"/data/ctd\" # the big disk\n")).as_deref(), Some("/data/ctd"));
        assert_eq!(containerd_root_of(Some("root='/data/ctd'\n")).as_deref(), Some("/data/ctd"));
        let tables = "[plugins]\n  x = 1\n";
        let out = merge_containerd_toml(Some(tables), "/v/c");
        assert_eq!(out, "root = \"/v/c\"\n\n[plugins]\n  x = 1\n");
        // idempotent
        assert_eq!(merge_containerd_toml(Some(&out), "/v/c"), out);
        let fresh = merge_containerd_toml(None, "/v/c");
        assert!(fresh.contains("disabled_plugins = [\"cri\"]\nroot = \"/v/c\"\n"));
    }

    #[test]
    fn files_for_settings() {
        let mut s = DockerSettings::default();
        assert!(engine_files(&s, None, &|_| None).unwrap().is_empty());
        s.volume = Some("vol1".into());
        let f = engine_files(&s, None, &|_| None).unwrap();
        assert_eq!(f.len(), 4);
        assert_eq!(f[2].0, DOCKER_DROPIN);
        assert!(
            f[2].1
                .contains("RequiresMountsFor=/vol1/docker/engine /vol1/docker/containerd\n")
        );
        assert!(
            f[3].1
                .contains("RequiresMountsFor=/vol1/docker/containerd\n")
        );
        assert!(engine_files(&s, None, &|p| (p == DAEMON_JSON).then(|| "nope".to_string())).is_err());
    }

    #[test]
    fn container_logs_go_to_the_journal_and_back() {
        let mut s = DockerSettings { volume: Some("vol1".into()), ..Default::default() };
        let admin = r#"{"log-driver":"local","log-opts":{"max-size":"10m","tag":"{{.Name}}"}}"#;
        let read = |p: &str| (p == DAEMON_JSON).then(|| admin.to_string());
        // off: the file's own driver stays
        let v: Value = serde_json::from_str(&engine_files(&s, None, &read).unwrap()[0].1).unwrap();
        assert_eq!(v["log-driver"], "local");
        s.logs_to_journal = true;
        let on = engine_files(&s, None, &read).unwrap()[0].1.clone();
        let v: Value = serde_json::from_str(&on).unwrap();
        assert_eq!(v["log-driver"], "journald");
        // options of other drivers stop dockerd: dropped, journald's own kept
        assert_eq!(v["log-opts"], serde_json::json!({"tag": "{{.Name}}"}));
        // turned off again: back to `local`, only because rynas had set the journal
        let prev = s.clone();
        s.logs_to_journal = false;
        let back = engine_files(&s, Some(&prev), &|p| (p == DAEMON_JSON).then(|| on.clone())).unwrap();
        let v: Value = serde_json::from_str(&back[0].1).unwrap();
        assert_eq!(v["log-driver"], "local");
        // an engine before 29.5 does not start with `tag` for `local`
        assert_eq!(v["log-opts"], serde_json::json!({}));
        // an administrator's own journald stays
        let v: Value = serde_json::from_str(&engine_files(&s, None, &|p| (p == DAEMON_JSON).then(|| on.clone())).unwrap()[0].1).unwrap();
        assert_eq!(v["log-driver"], "journald");
        assert_eq!(log_driver_of(Some(&on)).as_deref(), Some("journald"));
        assert_eq!(log_driver_of(Some("{}")), None);
    }

    #[test]
    fn pools() {
        assert!(check_pool(&pool()).is_ok());
        for (b, s) in [
            ("10.200.0.1/16", 24),
            ("10.200.0.0", 24),
            ("10.200.0.0/16", 16),
            ("10.0.0.0/16", 31),
            ("x/16", 24),
        ] {
            assert!(
                check_pool(&AddressPool {
                    base: b.into(),
                    size: s
                })
                .is_err(),
                "{b} {s}"
            );
        }
    }
}
