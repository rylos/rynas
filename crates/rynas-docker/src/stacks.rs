//! Stack folders on disk, the source of truth (rule 1 of `docs/phase2/docker-apps.md`):
//! `/<vol>/docker/stacks/<name>/compose.yaml` + `.env` (+ any file the stack needs), one
//! btrfs subvolume per stack, owned by `docker-apps`. Every folder-based manager (Dockhand,
//! Dockge, Arcane, Komodo) works on the same files.
//!
//! [`StackFs::create_stack`] is the one entry point that makes a stack from given files; the
//! app catalogue renders an app into files and calls it.
//!
//! Compose runs as `docker compose -p <stack> --project-directory <dir> -f <dir>/<file>`
//! ([`compose_cmd`]); `down` never removes volumes.

use std::collections::{BTreeMap, BTreeSet};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use rynas_api_types::docker::{
    BindCheck, StackFile, StackFiles, StackRisk, StackRiskKind, StackValidation, valid_stack_name,
};
use rynas_tasks::Cmd;
use serde_json::Value;

use crate::{Layout, Runner, safefs, under};

/// Compose file names, in compose's own order of preference.
pub const COMPOSE_FILES: &[&str] = &[
    "compose.yaml",
    "compose.yml",
    "docker-compose.yaml",
    "docker-compose.yml",
];
/// The file a new stack gets.
pub const COMPOSE_FILE: &str = "compose.yaml";
pub const ENV_FILE: &str = ".env";
/// Largest compose or `.env` file accepted (the API body limit is 1 MiB anyway).
pub const MAX_FILE: usize = 512 << 10;
/// Most extra files of a new stack.
pub const MAX_EXTRA_FILES: usize = 64;

const BTRFS_SUPER_MAGIC: i64 = 0x9123_683E;

/// Why a stack operation was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StackError {
    /// A request value is wrong: the field and an English message.
    Invalid(&'static str, String),
    AlreadyExists(String),
    NotFound(String),
    Failed(String),
}

impl std::fmt::Display for StackError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            StackError::Invalid(field, m) => write!(f, "{field}: {m}"),
            StackError::AlreadyExists(m) | StackError::NotFound(m) | StackError::Failed(m) => {
                f.write_str(m)
            }
        }
    }
}

/// Checks a stack name.
pub fn check_name(name: &str) -> Result<(), StackError> {
    if valid_stack_name(name) {
        Ok(())
    } else {
        Err(StackError::Invalid(
            "name",
            "1 to 63 characters among a-z, 0-9, - and _, starting with a letter or a digit".into(),
        ))
    }
}

/// Checks the path of an extra file: relative, no `..`, no empty or hidden-control parts, not
/// one of the files with their own field.
pub fn check_rel_path(p: &str) -> Result<(), String> {
    if p.is_empty() || p.len() > 255 || p.starts_with('/') || p.contains('\0') || p.contains('\\') {
        return Err(format!("invalid path {p:?}"));
    }
    for part in p.split('/') {
        if part.is_empty() || part == "." || part == ".." || part.chars().any(char::is_control) {
            return Err(format!("invalid path {p:?}"));
        }
    }
    if COMPOSE_FILES.contains(&p) || p == ENV_FILE {
        return Err(format!("{p} has its own field"));
    }
    Ok(())
}

/// The compose file of a stack folder (a regular file: a symlink does not count).
pub fn find_compose(dir: &Path) -> Option<&'static str> {
    COMPOSE_FILES
        .iter()
        .copied()
        .find(|f| std::fs::symlink_metadata(dir.join(f)).is_ok_and(|m| m.is_file()))
}

/// The compose files of a stack folder, in `-f` order: the compose file and, when it is a
/// regular file next to it, its override (`compose.override.yaml` for `compose.yaml`, as
/// plain `docker compose up` reads it: a container manager on the same folder sees both).
/// Changes kept in the override survive an app update, which rewrites only the compose file.
pub fn stack_files(dir: &Path) -> Vec<String> {
    let Some(main) = find_compose(dir) else {
        return Vec::new();
    };
    let stem = main.rsplit_once('.').map_or(main, |(s, _)| s);
    let over = ["yaml", "yml"]
        .iter()
        .map(|ext| format!("{stem}.override.{ext}"))
        .find(|f| std::fs::symlink_metadata(dir.join(f)).is_ok_and(|m| m.is_file()));
    let abs = |f: &str| dir.join(f).to_string_lossy().into_owned();
    std::iter::once(abs(main)).chain(over.as_deref().map(abs)).collect()
}

/// The compose command of a stack in its own folder: [`stack_files`] as `-f`, compose reads
/// `<dir>/.env` itself. `None` when the folder has no compose file.
pub fn native_cmd(project: &str, dir: &Path, action: ComposeAction) -> Option<Cmd> {
    let files = stack_files(dir);
    if files.is_empty() {
        return None;
    }
    let d = dir.to_string_lossy();
    Some(compose_cmd_files(project, &d, &files, &[], &[], action))
}

/// Is `path` on btrfs?
pub fn is_btrfs(path: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    let Ok(c) = std::ffi::CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    // SAFETY: plain old data filled by the kernel
    let mut s: libc::statfs = unsafe { std::mem::zeroed() };
    // SAFETY: valid C string and buffer
    unsafe { libc::statfs(c.as_ptr(), &mut s) == 0 && s.f_type as i64 == BTRFS_SUPER_MAGIC }
}

/// Is `path` the root of a btrfs subvolume?
pub fn is_subvolume(path: &Path) -> bool {
    rynas_btrfs::ioctl::open_dir(path)
        .map(|f| rynas_btrfs::ioctl::is_subvolume(&f))
        .unwrap_or(false)
}

// ------------------------------------------------------------------ compose commands

/// The compose actions rynas runs (nothing else is ever passed to compose).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ComposeAction {
    Up,
    Pull,
    Down,
    Restart,
    Stop,
    Start,
    /// `up --no-start`: the containers of the current files and images, stopped (an update of
    /// a stack its owner stopped). Not an action of the API.
    Create,
    /// `config --format json`: validation and the interpolated model.
    Config,
}

impl ComposeAction {
    pub fn as_str(self) -> &'static str {
        match self {
            ComposeAction::Up => "up",
            ComposeAction::Pull => "pull",
            ComposeAction::Down => "down",
            ComposeAction::Restart => "restart",
            ComposeAction::Stop => "stop",
            ComposeAction::Start => "start",
            ComposeAction::Create => "create",
            ComposeAction::Config => "config",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "up" => Self::Up,
            "pull" => Self::Pull,
            "down" => Self::Down,
            "restart" => Self::Restart,
            "stop" => Self::Stop,
            "start" => Self::Start,
            _ => return None,
        })
    }

    /// Timeout of the command: image downloads can take long on a NAS line.
    pub fn timeout(self) -> Duration {
        match self {
            ComposeAction::Up | ComposeAction::Pull | ComposeAction::Create => Duration::from_secs(30 * 60),
            ComposeAction::Down
            | ComposeAction::Restart
            | ComposeAction::Stop
            | ComposeAction::Start => Duration::from_secs(10 * 60),
            ComposeAction::Config => Duration::from_secs(30),
        }
    }

    fn args(self) -> &'static [&'static str] {
        match self {
            // images it downloads first: no line per layer and progress step in the task log
            ComposeAction::Up => &["up", "--detach", "--wait=false", "--quiet-pull"],
            // progress events, read by [`PullProgress`] into a few task log lines (a big
            // image on a slow NAS takes minutes and must show that it goes on)
            ComposeAction::Pull => &["--progress", "json", "pull"],
            // never --volumes: named volumes hold data
            ComposeAction::Down => &["down"],
            ComposeAction::Restart => &["restart"],
            ComposeAction::Stop => &["stop"],
            ComposeAction::Start => &["start"],
            ComposeAction::Create => &["up", "--no-start", "--quiet-pull"],
            ComposeAction::Config => &["config", "--format", "json"],
        }
    }
}

/// `docker compose -p <project> --project-directory <dir> -f <dir>/<file> <action…>`.
/// `env_file`: an `.env` in another place than the project directory (validation of files
/// not written yet); `None`: compose reads `<dir>/.env` itself.
pub fn compose_cmd(
    project: &str,
    dir: &str,
    compose_file: &str,
    env_file: Option<&str>,
    action: ComposeAction,
) -> Cmd {
    let file = if compose_file.starts_with('/') {
        compose_file.to_string()
    } else {
        format!("{dir}/{compose_file}")
    };
    let env: Vec<String> = env_file.map(str::to_string).into_iter().collect();
    compose_cmd_files(project, dir, &[file], &env, &[], action)
}

/// The same with several `-f` files (absolute), `--env-file` files and `--profile` names
/// (adopted stacks, §5.7).
pub fn compose_cmd_files(
    project: &str,
    dir: &str,
    files: &[String],
    env_files: &[String],
    profiles: &[String],
    action: ComposeAction,
) -> Cmd {
    let mut c = Cmd::new("docker").args(["compose", "-p", project, "--project-directory", dir]);
    for f in files {
        c = c.args(["-f", f]);
    }
    for e in env_files {
        c = c.args(["--env-file", e]);
    }
    for p in profiles {
        c = c.args(["--profile", p]);
    }
    c.args(action.args())
        .env_clear()
        // no colours, no progress bars in the task log
        .env("COMPOSE_ANSI", "never")
        .env("COMPOSE_PROGRESS", "plain")
        .env("COMPOSE_STATUS_STDOUT", "1")
        .timeout(action.timeout())
}

// ------------------------------------------------------------------ the compose model

/// A published port of a service.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Published {
    pub protocol: String,
    pub port: u16,
}

impl std::fmt::Display for Published {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}/{}", self.protocol, self.port)
    }
}

/// A bind mount of a service in the interpolated model.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Bind {
    pub service: String,
    pub source: String,
    pub target: String,
    /// compose creates the folder when missing (short syntax, or `create_host_path`).
    pub create: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Service {
    pub name: String,
    pub image: Option<String>,
    pub ports: Vec<Published>,
    pub binds: Vec<Bind>,
    /// Risky settings ([`risks_of`]).
    pub risks: Vec<(StackRiskKind, Option<String>)>,
}

/// Host folders a bind of which gives a container the system (besides the Docker socket).
const SYSTEM_FOLDERS: &[&str] = &[
    "/", "/etc", "/root", "/boot", "/usr", "/bin", "/sbin", "/lib", "/var", "/var/lib",
    "/var/lib/docker", "/proc", "/sys", "/dev", "/run", "/var/run",
];

/// The host paths a service reaches through the options of its named volumes (`volumes`: the
/// file's top-level key): the `local` driver mounts any folder (`o: bind`) or block device,
/// and the service itself shows only a volume name. `true`: a folder.
fn volume_paths(s: &Value, volumes: Option<&Value>) -> Vec<(String, bool)> {
    s.get("volumes")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|m| m.get("type").and_then(Value::as_str) == Some("volume"))
        .filter_map(|m| volumes?.get(m.get("source")?.as_str()?)?.get("driver_opts"))
        .filter_map(|o| {
            let device = o.get("device")?.as_str()?;
            let bind = o
                .get("o")
                .and_then(Value::as_str)
                .is_some_and(|x| x.split(',').any(|x| matches!(x.trim(), "bind" | "rbind")));
            // anything else is a network share (`//server/share`, `:/export`) or `tmpfs`
            (bind || device.starts_with("/dev/")).then(|| (device.to_string(), bind))
        })
        .collect()
}

/// The risky settings of one service of `docker compose config --format json` (`volumes`: its
/// top-level key).
pub fn risks_of(s: &Value, binds: &[Bind], volumes: Option<&Value>) -> Vec<(StackRiskKind, Option<String>)> {
    let mut out = Vec::new();
    let (folders, disks): (Vec<_>, Vec<_>) = volume_paths(s, volumes).into_iter().partition(|(_, bind)| *bind);
    let str_of = |k: &str| s.get(k).and_then(Value::as_str);
    let list_of = |k: &str| -> Vec<String> {
        s.get(k)
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|v| v.as_str().map(str::to_string).or_else(|| v.get("source").and_then(Value::as_str).map(str::to_string)))
            .collect()
    };
    if s.get("privileged").and_then(Value::as_bool) == Some(true) {
        out.push((StackRiskKind::Privileged, None));
    }
    for source in binds.iter().map(|b| &b.source).chain(folders.iter().map(|(p, _)| p)) {
        let src = source.trim_end_matches('/');
        if src.ends_with("/docker.sock") {
            out.push((StackRiskKind::DockerSocket, Some(source.clone())));
        } else if SYSTEM_FOLDERS.contains(&if src.is_empty() { "/" } else { src }) {
            out.push((StackRiskKind::SystemFolder, Some(source.clone())));
        }
    }
    // compose mounts the socket itself for this key: no bind to see
    if s.get("use_api_socket").and_then(Value::as_bool) == Some(true) {
        out.push((StackRiskKind::DockerSocket, Some("use_api_socket".into())));
    }
    if str_of("network_mode") == Some("host") {
        out.push((StackRiskKind::HostNetwork, None));
    }
    if str_of("pid") == Some("host") {
        out.push((StackRiskKind::HostPid, None));
    }
    let caps = list_of("cap_add");
    if !caps.is_empty() {
        out.push((StackRiskKind::Capabilities, Some(caps.join(", "))));
    }
    // `devices` in the long form are objects: {source, target, permissions}
    let mut devices = list_of("devices");
    devices.extend(disks.into_iter().map(|(p, _)| p));
    if !devices.is_empty() {
        out.push((StackRiskKind::Devices, Some(devices.join(", "))));
    }
    let mut unconfined: Vec<String> = list_of("security_opt").into_iter().filter(|o| o.contains("unconfined")).collect();
    // the NAS's shared memory, and out of the user remapping when the engine has one
    for key in ["ipc", "userns_mode"] {
        if str_of(key) == Some("host") {
            unconfined.push(format!("{key}: host"));
        }
    }
    if !unconfined.is_empty() {
        out.push((StackRiskKind::Unconfined, Some(unconfined.join(", "))));
    }
    if let Some(img) = str_of("image")
        && floating(img)
    {
        out.push((StackRiskKind::FloatingTag, Some(img.to_string())));
    }
    out
}

/// No tag, or `latest`, and no digest pinning it.
fn floating(image: &str) -> bool {
    if image.contains('@') {
        return false;
    }
    let last = image.rsplit('/').next().unwrap_or(image);
    match last.split_once(':') {
        None => true,
        Some((_, tag)) => tag == "latest",
    }
}

/// The parts of `docker compose config --format json` rynas reads.
pub fn parse_config(json: &str) -> Result<Vec<Service>, String> {
    let v: Value = serde_json::from_str(json).map_err(|e| format!("compose config: {e}"))?;
    let services = v
        .get("services")
        .and_then(Value::as_object)
        .ok_or("compose config: no services")?;
    let mut out = Vec::new();
    for (name, s) in services {
        let mut svc = Service {
            name: name.clone(),
            image: s.get("image").and_then(Value::as_str).map(str::to_string),
            ..Default::default()
        };
        for p in s
            .get("ports")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let port = match p.get("published") {
                Some(Value::String(s)) => s.split('-').next().and_then(|x| x.parse().ok()),
                Some(Value::Number(n)) => n.as_u64().and_then(|n| u16::try_from(n).ok()),
                _ => None,
            };
            if let Some(port) = port {
                svc.ports.push(Published {
                    protocol: p
                        .get("protocol")
                        .and_then(Value::as_str)
                        .unwrap_or("tcp")
                        .to_string(),
                    port,
                });
            }
        }
        for m in s
            .get("volumes")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            if m.get("type").and_then(Value::as_str) != Some("bind") {
                continue;
            }
            let (Some(src), Some(dst)) = (
                m.get("source").and_then(Value::as_str),
                m.get("target").and_then(Value::as_str),
            ) else {
                continue;
            };
            let create = m
                .get("bind")
                .and_then(|b| b.get("create_host_path"))
                .and_then(Value::as_bool)
                .unwrap_or(true);
            svc.binds.push(Bind {
                service: name.clone(),
                source: src.to_string(),
                target: dst.to_string(),
                create,
            });
        }
        svc.risks = risks_of(s, &svc.binds, v.get("volumes"));
        out.push(svc);
    }
    Ok(out)
}

/// Is `path` below the folder `dir` (or the folder itself)? Plain path comparison after
/// removing `.` parts; `..` counts as outside.
pub fn is_below(path: &str, dir: &str) -> bool {
    if path.split('/').any(|p| p == "..") {
        return false;
    }
    let dir = dir.trim_end_matches('/');
    path == dir || path.starts_with(&format!("{dir}/"))
}

/// What the UI shows about a compose model: services, images, ports (and the ones other
/// containers use: `used_ports`), binds (existence through `exists`, outside `volume`).
pub fn validation(
    services: &[Service],
    volume: &str,
    used_ports: &BTreeSet<String>,
    exists: &dyn Fn(&str) -> bool,
) -> StackValidation {
    let mut ports: BTreeSet<String> = BTreeSet::new();
    let mut images: BTreeSet<String> = BTreeSet::new();
    let mut binds = Vec::new();
    for s in services {
        if let Some(i) = &s.image {
            images.insert(i.clone());
        }
        for p in &s.ports {
            ports.insert(p.to_string());
        }
        for b in &s.binds {
            binds.push(BindCheck {
                service: b.service.clone(),
                source: b.source.clone(),
                target: b.target.clone(),
                exists: exists(&b.source),
                outside_volume: !is_below(&b.source, volume),
            });
        }
    }
    let port_conflicts = ports
        .iter()
        .filter(|p| used_ports.contains(*p))
        .cloned()
        .collect();
    StackValidation {
        ok: true,
        error: None,
        services: services.iter().map(|s| s.name.clone()).collect(),
        images: images.into_iter().collect(),
        ports: ports.into_iter().collect(),
        port_conflicts,
        binds,
        risks: services
            .iter()
            .flat_map(|s| {
                s.risks.iter().map(|(kind, detail)| StackRisk {
                    service: s.name.clone(),
                    kind: *kind,
                    detail: detail.clone(),
                })
            })
            .collect(),
    }
}

/// The last meaningful line of compose's error output.
pub fn compose_error(stderr: &str) -> String {
    let last = stderr
        .lines()
        .rev()
        .map(|l| l.trim().strip_prefix("stderr: ").unwrap_or(l.trim()))
        .find(|l| !l.is_empty())
        .unwrap_or("docker compose config failed");
    // `--progress json` ends with `{"error":true,"message":"…"}`
    match serde_json::from_str::<ProgressEvent>(last) {
        Ok(e) if e.error && !e.message.trim().is_empty() => {
            e.message.lines().next().unwrap_or_default().trim().to_string()
        }
        _ => last.to_string(),
    }
}

/// Whether a command line is a compose pull with JSON progress ([`ComposeAction::Pull`]).
pub fn is_json_pull(argv: &[String]) -> bool {
    argv.windows(3).any(|w| w == ["--progress", "json", "pull"])
}

/// One line of `docker compose --progress json` (other fields are ignored).
#[derive(serde::Deserialize)]
struct ProgressEvent {
    #[serde(default)]
    id: String,
    #[serde(default)]
    parent_id: String,
    #[serde(default)]
    status: String,
    #[serde(default)]
    text: String,
    #[serde(default)]
    details: String,
    current: Option<u64>,
    total: Option<u64>,
    #[serde(default)]
    error: bool,
    #[serde(default)]
    message: String,
}

#[derive(Default)]
struct PullLayer {
    /// Announced with "Pulling fs layer" or "Already exists": a layer of the image (compose
    /// also reports blobs that are not, such as the config, which never get extracted).
    layer: bool,
    total: u64,
    current: u64,
    /// The last quarter of a big layer's download that got a line.
    quarter: u8,
    downloaded: bool,
    extracting: bool,
    extracted: bool,
}

/// Layers from this size on get lines of their own: their download and their extraction
/// can each take minutes on a NAS.
const BIG_LAYER: u64 = 100 * 1000 * 1000;

/// The progress events of a compose pull, turned into a few task log lines: every tenth of
/// the way (each layer counts once downloaded and once extracted; registries tell a layer's
/// size only when its download starts), each quarter of a big layer's download, the start of
/// a big layer's extraction, each image pulled or failed. Compose repeats states at each
/// refresh, so most lines say nothing new and give no log line.
#[derive(Default)]
pub struct PullProgress {
    layers: BTreeMap<String, PullLayer>,
    step: u8,
}

impl PullProgress {
    /// The task log line for one output line of the pull (`stderr: ` prefix allowed), if
    /// any. A line that is not a progress event is given back as it is.
    pub fn feed(&mut self, line: &str) -> Option<String> {
        let raw = line.strip_prefix("stderr: ").unwrap_or(line).trim();
        if raw.is_empty() {
            return None;
        }
        let Ok(e) = serde_json::from_str::<ProgressEvent>(raw) else {
            return Some(line.to_string());
        };
        if e.error {
            return Some(format!("error: {}", e.message.lines().next().unwrap_or_default()));
        }
        if e.parent_id.is_empty() {
            // an image or a service: Pulling, Pulled, Skipped, Error
            let name = e.id.strip_prefix("Image ").unwrap_or(&e.id);
            return match e.status.as_str() {
                "Done" => Some(format!("{name}: {}", e.text.to_lowercase())),
                "Error" => Some(format!("{name}: {}", if e.details.is_empty() { &e.text } else { &e.details })),
                _ => None,
            };
        }
        let l = self.layers.entry(e.id).or_default();
        let mut own = None;
        match e.text.as_str() {
            "Pulling fs layer" | "Waiting" => l.layer = true,
            "Downloading" => {
                if let Some(t) = e.total {
                    l.total = t;
                }
                if let Some(c) = e.current {
                    l.current = c;
                }
                if l.layer && !l.downloaded && l.total >= BIG_LAYER {
                    let q = (u128::from(l.current.min(l.total)) * 4 / u128::from(l.total)) as u8;
                    if q > l.quarter && q < 4 {
                        l.quarter = q;
                        own = Some(format!("downloading a layer of {}: {}%", human_bytes(l.total), q * 25));
                    }
                }
            }
            "Verifying Checksum" | "Download complete" => l.downloaded = true,
            "Extracting" => {
                l.downloaded = true;
                if !l.extracting && l.layer && l.total >= BIG_LAYER {
                    own = Some(format!("extracting a layer of {}", human_bytes(l.total)));
                }
                l.extracting = true;
            }
            "Already exists" => {
                l.layer = true;
                l.downloaded = true;
                l.extracted = true;
            }
            "Pull complete" => {
                l.downloaded = true;
                l.extracted = true;
            }
            _ => {}
        }
        own.or_else(|| self.summary())
    }

    fn summary(&mut self) -> Option<String> {
        let layers = || self.layers.values().filter(|l| l.layer);
        let n = layers().count();
        if n == 0 {
            return None;
        }
        let downloaded = layers().filter(|l| l.downloaded).count();
        let extracted = layers().filter(|l| l.extracted).count();
        let bytes: u64 = layers().map(|l| if l.downloaded { l.total } else { l.current.min(l.total) }).sum();
        let step = ((downloaded + extracted) * 100 / (2 * n) / 10 * 10) as u8;
        // nothing at 0 %: the layers are still being announced
        if step <= self.step {
            return None;
        }
        self.step = step;
        Some(format!(
            "{step}%: {downloaded} of {n} layers downloaded ({}), {extracted} extracted",
            human_bytes(bytes)
        ))
    }
}

/// `1.5 GB`, `620 MB`, `12 kB` (SI, as compose and the registries count).
fn human_bytes(b: u64) -> String {
    const UNITS: [&str; 4] = ["kB", "MB", "GB", "TB"];
    if b < 1000 {
        return format!("{b} B");
    }
    let mut v = b as f64 / 1000.0;
    let mut u = 0;
    while v >= 1000.0 && u < UNITS.len() - 1 {
        v /= 1000.0;
        u += 1;
    }
    if v < 10.0 { format!("{v:.1} {}", UNITS[u]) } else { format!("{v:.0} {}", UNITS[u]) }
}

// ------------------------------------------------------------------ the folders

/// Mode and owner of the stack folder and its two files. Root owns them and the apps' group
/// may write them (2026-12-04): a container manager from the catalogue runs as `docker-apps`
/// and creates or edits stacks in the same folder (review 2026-11-07, H1, had them root
/// only, which locked such a manager out). A planted symlink is still harmless: every root
/// write and read here is descriptor-based without following links, and a compose file that
/// is a link does not count ([`find_compose`]). Write access to the stacks folder is worth
/// root (a compose file can mount `/`): only containers given the Docker socket, which is
/// root already, get it mounted.
/// - the folder: `0770 root:docker-apps`;
/// - `compose.yaml`: `0660 root:docker-apps`;
/// - `.env` (generated secrets; managers edit it too): `0660 root:docker-apps`.
///
/// Every write sets these modes again, whatever the file had (a manager writes 0644).
///
/// Extra files of a new stack and bind folders belong to `docker-apps` (the apps' data).
pub const STACK_DIR_MODE: u32 = 0o770;
pub const COMPOSE_MODE: u32 = 0o660;
pub const ENV_MODE: u32 = 0o660;
/// The stacks folder itself: `0775 root:docker-apps`.
pub const STACKS_MODE: u32 = 0o775;

/// Stack folders below `root` (`/` in production, the dry root under `--dry-system`).
pub struct StackFs<'a> {
    pub root: &'a Path,
    pub runner: &'a dyn Runner,
    /// Make btrfs subvolumes where the filesystem is btrfs (off under `--dry-system`).
    pub subvolumes: bool,
    /// `docker-apps` (uid, gid): owner of bind folders and extra files, group of the stack
    /// folder and its compose file; `None`: leave every owner as made (tests, dry system).
    pub owner: Option<(u32, u32)>,
}

impl StackFs<'_> {
    /// The real location of a system path.
    pub fn real(&self, abs: &str) -> PathBuf {
        under(self.root, abs)
    }

    /// `root:docker-apps` (folder, compose file, `.env`).
    fn root_group(&self) -> safefs::Owner {
        self.owner.map(|(_, g)| (0, g))
    }

    /// Opens a stack folder as a descriptor (no symlink anywhere below the root) and gives
    /// it the root owner and mode (stacks made before 2026-11-07 belonged to docker-apps,
    /// those made before 2026-12-04 had no group write).
    fn open_stack(&self, layout: &Layout, name: &str) -> Result<std::fs::File, String> {
        let abs = layout.stack(name);
        let d = safefs::open_dir(self.root, &abs).map_err(|e| format!("{abs}: {e}"))?;
        if self.owner.is_some() {
            safefs::set_owner_mode(&d, STACK_DIR_MODE, self.root_group())
                .map_err(|e| format!("{abs}: {e}"))?;
        }
        Ok(d)
    }

    /// Creates `abs` as a subvolume (on btrfs, when allowed) or a folder, unless it exists.
    /// `Ok(true)` when it was created.
    pub fn make_subvolume(&self, abs: &str, log: &dyn Fn(&str)) -> Result<bool, String> {
        let p = self.real(abs);
        if p.exists() {
            return Ok(false);
        }
        let parent = p.parent().ok_or("invalid path")?;
        if !parent.is_dir() {
            return Err(format!("{} does not exist", parent.display()));
        }
        if self.subvolumes && is_btrfs(parent) {
            let c = Cmd::new("btrfs")
                .args(["subvolume", "create"])
                .arg(&p)
                .env_clear()
                .timeout(Duration::from_secs(60));
            log(&format!("$ {}", c.display()));
            let o = self.runner.run(&c)?;
            if !o.success() {
                return Err(format!(
                    "btrfs subvolume create {abs}: {}",
                    compose_error(&o.stderr)
                ));
            }
        } else {
            log(&format!("mkdir {abs}"));
            std::fs::create_dir(&p).map_err(|e| format!("mkdir {abs}: {e}"))?;
        }
        Ok(true)
    }

    /// `/<vol>/docker`, `/<vol>/docker/stacks` and the snapshots folder.
    pub fn ensure_stacks_dir(&self, layout: &Layout, log: &dyn Fn(&str)) -> Result<(), String> {
        if !self.real(&layout.volume).is_dir() {
            return Err(format!("volume {} is not mounted", layout.volume));
        }
        self.make_subvolume(&layout.docker(), log)?;
        self.make_subvolume(&layout.stacks(), log)?;
        // `0775 root:docker-apps` also on a folder made before 2026-12-04 (`0755 root`), so a
        // container manager running as docker-apps can add stacks next to rynas's
        let stacks = layout.stacks();
        let d = safefs::open_dir(self.root, &stacks).map_err(|e| format!("{stacks}: {e}"))?;
        let mode = if self.owner.is_some() { STACKS_MODE } else { 0o755 };
        safefs::set_owner_mode(&d, mode, self.root_group()).map_err(|e| format!("{stacks}: {e}"))?;
        let snaps = self.real(&layout.snapshots());
        if !snaps.exists() {
            std::fs::create_dir(&snaps).map_err(|e| format!("mkdir {}: {e}", snaps.display()))?;
            let _ = std::fs::set_permissions(&snaps, std::fs::Permissions::from_mode(0o700));
        }
        Ok(())
    }

    /// Writes `content` to `rel` below the open stack folder: descriptor-based, no symlink
    /// followed, owner and mode set before the rename ([`safefs::write_rel`]). New folders
    /// on the way belong to `docker-apps` (`0755`).
    fn write_file(
        &self,
        dir: &std::fs::File,
        rel: &str,
        content: &str,
        mode: u32,
        owner: safefs::Owner,
    ) -> Result<(), String> {
        safefs::write_rel(dir, rel, content.as_bytes(), mode, 0o755, owner)
            .map_err(|e| format!("{rel}: {e}"))
    }

    /// Creates a new stack from files: the subvolume (or folder) `/<vol>/docker/stacks/<name>`
    /// with `compose.yaml`, `.env` and `files` (modes and owners: [`STACK_DIR_MODE`]).
    /// Refused when the folder exists (`AlreadyExists`). Nothing is started.
    pub fn create_stack(
        &self,
        layout: &Layout,
        name: &str,
        compose: &str,
        env: &str,
        files: &[StackFile],
        log: &dyn Fn(&str),
    ) -> Result<String, StackError> {
        check_name(name)?;
        check_sizes(compose, env)?;
        check_project_name(name, compose)?;
        if files.len() > MAX_EXTRA_FILES {
            return Err(StackError::Invalid(
                "files",
                format!("at most {MAX_EXTRA_FILES} files"),
            ));
        }
        for f in files {
            check_rel_path(&f.path).map_err(|m| StackError::Invalid("files", m))?;
            if f.content.len() > MAX_FILE {
                return Err(StackError::Invalid(
                    "files",
                    format!("{} is too large", f.path),
                ));
            }
            if f.mode.is_some_and(|m| m > 0o777) {
                return Err(StackError::Invalid(
                    "files",
                    format!("{}: invalid mode", f.path),
                ));
            }
        }
        let abs = layout.stack(name);
        if self.real(&abs).exists() {
            return Err(StackError::AlreadyExists(format!(
                "stack folder {abs} exists"
            )));
        }
        self.ensure_stacks_dir(layout, log)
            .map_err(StackError::Failed)?;
        self.make_subvolume(&abs, log).map_err(StackError::Failed)?;
        let write = || -> Result<(), String> {
            let dir = safefs::open_dir(self.root, &abs).map_err(|e| format!("{abs}: {e}"))?;
            safefs::set_owner_mode(&dir, STACK_DIR_MODE, self.root_group())
                .map_err(|e| format!("{abs}: {e}"))?;
            self.write_file(&dir, COMPOSE_FILE, compose, COMPOSE_MODE, self.root_group())?;
            self.write_file(&dir, ENV_FILE, env, ENV_MODE, self.root_group())?;
            for f in files {
                self.write_file(&dir, &f.path, &f.content, f.mode.unwrap_or(0o644), self.owner)?;
            }
            Ok(())
        };
        if let Err(e) = write() {
            log(&format!("writing the stack failed, removing {abs}: {e}"));
            let _ = self.remove_stack_dir(layout, name, log);
            return Err(StackError::Failed(e));
        }
        log(&format!("stack {name} created in {abs}"));
        Ok(abs)
    }

    /// Replaces the compose file and `.env` of an existing stack (same file name).
    pub fn write_files(
        &self,
        layout: &Layout,
        name: &str,
        compose: &str,
        env: &str,
    ) -> Result<(), StackError> {
        check_sizes(compose, env)?;
        check_project_name(name, compose)?;
        let file = find_compose(&self.real(&layout.stack(name)))
            .ok_or_else(|| StackError::NotFound(format!("stack {name} has no compose file")))?;
        let dir = self.open_stack(layout, name).map_err(StackError::Failed)?;
        // always the shared modes: a file a manager made (0644) or one rynas made before
        // 2026-12-04 would otherwise lock the manager out after this write
        self.write_file(&dir, file, compose, COMPOSE_MODE, self.root_group())
            .and_then(|_| self.write_file(&dir, ENV_FILE, env, ENV_MODE, self.root_group()))
            .map_err(StackError::Failed)
    }

    /// The compose file and `.env` of a stack.
    pub fn read_files(&self, layout: &Layout, name: &str) -> Result<StackFiles, StackError> {
        let path = self.real(&layout.stack(name));
        let file = find_compose(&path)
            .ok_or_else(|| StackError::NotFound(format!("stack {name} has no compose file")))?;
        // no symlink followed: a planted `.env -> /etc/shadow` is never read as root
        let dir = safefs::open_dir(self.root, &layout.stack(name))
            .map_err(|e| StackError::Failed(format!("{}: {e}", layout.stack(name))))?;
        let read = |f: &str| safefs::read_at(&dir, f, MAX_FILE as u64);
        Ok(StackFiles {
            compose: read(file).map_err(|e| StackError::Failed(format!("{file}: {e}")))?,
            env: read(ENV_FILE).unwrap_or_default(),
            compose_file: file.to_string(),
            ..Default::default()
        })
    }

    /// Deletes a stack folder (a subvolume through the ioctl, else recursively) and its
    /// snapshots.
    pub fn remove_stack_dir(
        &self,
        layout: &Layout,
        name: &str,
        log: &dyn Fn(&str),
    ) -> Result<(), String> {
        check_name(name).map_err(|e| e.to_string())?;
        let snaps = self.real(&layout.stack_snapshots(name));
        if snaps.is_dir() {
            for e in std::fs::read_dir(&snaps)
                .map_err(|e| e.to_string())?
                .flatten()
            {
                let p = e.path();
                if p.is_dir() {
                    remove_tree(&p, log)?;
                } else {
                    let _ = std::fs::remove_file(&p);
                }
            }
            let _ = std::fs::remove_dir(&snaps);
        }
        let dir = self.real(&layout.stack(name));
        if dir.exists() {
            remove_tree(&dir, log)?;
        }
        Ok(())
    }

    /// Creates the missing bind folders below `volume` (owned by `docker-apps`), so that
    /// Docker does not make them as root. Folders outside the volume are never created, and
    /// a symlink on the way refuses the folder ([`create_below`]). Returns the folders
    /// created.
    pub fn create_bind_dirs(
        &self,
        binds: &[Bind],
        volume: &str,
        log: &dyn Fn(&str),
    ) -> Result<Vec<String>, String> {
        let mut made = Vec::new();
        let mut seen = BTreeSet::new();
        for b in binds {
            if !b.create || !is_below(&b.source, volume) || !seen.insert(b.source.clone()) {
                continue;
            }
            if create_below(self.root, volume, &b.source, 0o755, self.owner)?.is_empty() {
                continue;
            }
            log(&format!(
                "created bind folder {} (owner {})",
                b.source,
                crate::APPS_USER
            ));
            made.push(b.source.clone());
        }
        Ok(made)
    }
}

/// Creates the folder `abs` (and its missing parents) below the existing folder `base`, both
/// absolute paths below `root`: every component is opened with `O_NOFOLLOW` (a symlink on
/// the way is an error, never followed), each new folder gets `mode` and `owner` on its
/// descriptor. A folder that already exists (even through a symlink the administrator made)
/// is left alone. Returns the folders made, outermost first.
pub fn create_below(
    root: &Path,
    base: &str,
    abs: &str,
    mode: u32,
    owner: safefs::Owner,
) -> Result<Vec<String>, String> {
    if !is_below(abs, base) {
        return Err(format!("{abs} is not below {base}"));
    }
    if under(root, abs).is_dir() {
        return Ok(Vec::new());
    }
    let rest = abs[base.trim_end_matches('/').len()..].trim_start_matches('/');
    let mut cur = safefs::open_dir(root, base).map_err(|e| format!("{base}: {e}"))?;
    let mut path = base.trim_end_matches('/').to_string();
    let mut made = Vec::new();
    for c in safefs::components(rest).map_err(|e| e.to_string())? {
        path = format!("{path}/{c}");
        let (d, new) = safefs::ensure_dir_at(&cur, c, mode, owner)
            .map_err(|e| format!("mkdir {path}: {e}"))?;
        if new {
            made.push(path.clone());
        }
        cur = d;
    }
    Ok(made)
}

/// Deletes a subvolume with the ioctl, or a plain folder tree.
pub fn remove_tree(p: &Path, log: &dyn Fn(&str)) -> Result<(), String> {
    if is_subvolume(p) {
        let (Some(parent), Some(name)) = (p.parent(), p.file_name()) else {
            return Err("invalid path".into());
        };
        log(&format!("deleting subvolume {}", p.display()));
        let dir = rynas_btrfs::ioctl::open_dir(parent).map_err(|e| e.to_string())?;
        // read-only snapshots too: root may delete them
        match rynas_btrfs::ioctl::destroy_subvolume(&dir, &name.to_string_lossy()) {
            Ok(()) => return Ok(()),
            Err(e) => log(&format!(
                "subvolume delete failed ({e}), removing the files"
            )),
        }
    }
    log(&format!("removing {}", p.display()));
    std::fs::remove_dir_all(p).map_err(|e| format!("rm {}: {e}", p.display()))
}

fn check_sizes(compose: &str, env: &str) -> Result<(), StackError> {
    if compose.trim().is_empty() {
        return Err(StackError::Invalid(
            "compose",
            "the compose file is empty".into(),
        ));
    }
    if compose.len() > MAX_FILE {
        return Err(StackError::Invalid(
            "compose",
            "the compose file is too large".into(),
        ));
    }
    if env.len() > MAX_FILE {
        return Err(StackError::Invalid(
            "env",
            "the .env file is too large".into(),
        ));
    }
    if compose.contains('\0') || env.contains('\0') {
        return Err(StackError::Invalid("compose", "binary content".into()));
    }
    Ok(())
}

/// A top-level `name:` must be the folder's name: rynas runs the stack with `-p <folder>`,
/// but a container manager working on the same folder runs plain `docker compose up`, which
/// takes `name:`, and the same services would start a second time as another project.
fn check_project_name(name: &str, compose: &str) -> Result<(), StackError> {
    match crate::adopt::scan_texts(&[compose.to_string()]).name {
        Some(n) if n != name && !n.contains('$') => Err(StackError::Invalid(
            "compose",
            format!(
                "the compose file names the project \"{n}\": write name: {name} (the folder's \
                 name) or remove the line"
            ),
        )),
        _ => Ok(()),
    }
}

/// Published host ports in use by other projects (`tcp/8080`), from containers' ports.
pub fn used_ports<'a>(
    ports: impl IntoIterator<Item = (&'a Option<String>, &'a rynas_api_types::docker::PortMapping)>,
    except_stack: Option<&str>,
) -> BTreeSet<String> {
    ports
        .into_iter()
        .filter(|(stack, _)| except_stack.is_none() || stack.as_deref() != except_stack)
        .filter_map(|(_, p)| Some(format!("{}/{}", p.protocol, p.public_port?)))
        .collect()
}

/// Groups bind sources by service (for logs).
pub fn binds_by_service(services: &[Service]) -> BTreeMap<String, Vec<String>> {
    services
        .iter()
        .map(|s| {
            (
                s.name.clone(),
                s.binds.iter().map(|b| b.source.clone()).collect(),
            )
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::detect::tests::Fake;
    use std::sync::Mutex;

    #[test]
    fn rel_paths() {
        for ok in ["config/app.ini", "a", "secrets/db.key"] {
            assert!(check_rel_path(ok).is_ok(), "{ok}");
        }
        for bad in [
            "",
            "/etc/passwd",
            "../x",
            "a/../../b",
            "a//b",
            "./a",
            "compose.yaml",
            ".env",
            "a\\b",
        ] {
            assert!(check_rel_path(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn compose_lines() {
        let c = compose_cmd(
            "immich",
            "/vol1/docker/stacks/immich",
            "compose.yaml",
            None,
            ComposeAction::Up,
        );
        assert_eq!(
            c.display(),
            "docker compose -p immich --project-directory /vol1/docker/stacks/immich -f /vol1/docker/stacks/immich/compose.yaml up --detach --wait=false --quiet-pull"
        );
        let c = compose_cmd("x", "/d", "docker-compose.yml", None, ComposeAction::Down);
        assert!(
            c.display().ends_with("-f /d/docker-compose.yml down"),
            "{}",
            c.display()
        );
        assert!(!c.display().contains("-v") && !c.display().contains("--volumes"));
        let c = compose_cmd(
            "x",
            "/d",
            "/tmp/v/compose.yaml",
            Some("/tmp/v/.env"),
            ComposeAction::Config,
        );
        assert!(
            c.display()
                .contains("-f /tmp/v/compose.yaml --env-file /tmp/v/.env config --format json")
        );
        assert_eq!(ComposeAction::parse("pull"), Some(ComposeAction::Pull));
        assert_eq!(ComposeAction::parse("exec"), None);
        assert_eq!(ComposeAction::parse("create"), None);
        let c = compose_cmd("x", "/d", "compose.yaml", None, ComposeAction::Create);
        assert!(c.display().ends_with(" up --no-start --quiet-pull"), "{}", c.display());
    }

    /// The override next to the compose file joins the `-f` list; a link does not count.
    #[test]
    fn override_files_join_the_command() {
        let d = tempfile::tempdir().unwrap();
        assert!(native_cmd("x", d.path(), ComposeAction::Up).is_none());
        std::fs::write(d.path().join("compose.yaml"), "services: {}\n").unwrap();
        assert_eq!(stack_files(d.path()).len(), 1);
        std::os::unix::fs::symlink("/etc/passwd", d.path().join("compose.override.yaml")).unwrap();
        assert_eq!(stack_files(d.path()).len(), 1);
        std::fs::remove_file(d.path().join("compose.override.yaml")).unwrap();
        std::fs::write(d.path().join("compose.override.yml"), "services: {}\n").unwrap();
        let files = stack_files(d.path());
        assert!(files[1].ends_with("/compose.override.yml"), "{files:?}");
        let c = native_cmd("x", d.path(), ComposeAction::Up).unwrap().display();
        assert!(c.contains("compose.yaml -f ") && c.contains("compose.override.yml"), "{c}");
    }

    /// A top-level `name:` other than the folder's is refused (another manager would start
    /// the services again as that project).
    #[test]
    fn project_name_must_be_the_folder() {
        assert!(check_project_name("web", "name: web\nservices: {}\n").is_ok());
        assert!(check_project_name("web", "services: {}\n").is_ok());
        assert!(check_project_name("web", "name: ${P}\nservices: {}\n").is_ok());
        assert!(matches!(
            check_project_name("web", "name: \"other\"\nservices: {}\n"),
            Err(StackError::Invalid("compose", _))
        ));
    }

    /// What gives a service power over the NAS is listed, a plain service has nothing.
    #[test]
    fn risky_settings_are_listed() {
        let json = r#"{"services":{
            "a":{"image":"ghcr.io/x/a","privileged":true,"network_mode":"host","pid":"host",
                 "cap_add":["NET_ADMIN","SYS_ADMIN"],"security_opt":["apparmor:unconfined"],
                 "devices":[{"source":"/dev/dri","target":"/dev/dri","permissions":"rwm"}],
                 "volumes":[{"type":"bind","source":"/var/run/docker.sock","target":"/var/run/docker.sock"},
                            {"type":"bind","source":"/etc","target":"/host/etc"},
                            {"type":"bind","source":"/volume1/docker/stacks/a/data","target":"/data"}]},
            "b":{"image":"nginx:1.27","volumes":[{"type":"bind","source":"/volume1/web","target":"/usr/share/nginx/html"}]},
            "c":{"image":"nginx:latest"},
            "d":{"image":"nginx@sha256:00"}}}"#;
        let s = parse_config(json).unwrap();
        let kinds = |n: &str| -> Vec<StackRiskKind> { s.iter().find(|x| x.name == n).unwrap().risks.iter().map(|r| r.0).collect() };
        use StackRiskKind::*;
        assert_eq!(
            kinds("a"),
            vec![Privileged, DockerSocket, SystemFolder, HostNetwork, HostPid, Capabilities, Devices, Unconfined, FloatingTag]
        );
        assert!(kinds("b").is_empty());
        assert_eq!(kinds("c"), vec![FloatingTag]);
        assert!(kinds("d").is_empty());
        let a = &s.iter().find(|x| x.name == "a").unwrap().risks;
        assert_eq!(a[5].1.as_deref(), Some("NET_ADMIN, SYS_ADMIN"));
        assert_eq!(a[6].1.as_deref(), Some("/dev/dri"));
        let v = validation(&s, "/volume1", &BTreeSet::new(), &|_| true);
        assert_eq!(v.risks.len(), 10);
        assert_eq!(v.risks[0].service, "a");
    }

    /// A named volume whose options mount a folder or a disk of the host, and the host's own
    /// namespaces.
    #[test]
    fn volume_options_and_host_namespaces_are_listed() {
        let json = r#"{"services":{
            "a":{"image":"x:1","ipc":"host","userns_mode":"host",
                 "volumes":[{"type":"volume","source":"sys","target":"/host"},{"type":"volume","source":"raw","target":"/raw"}]},
            "b":{"image":"x:1","ipc":"shareable",
                 "volumes":[{"type":"volume","source":"data","target":"/d"},{"type":"volume","source":"media","target":"/m"},
                            {"type":"volume","source":"nfs","target":"/n"},{"type":"volume","source":"cifs","target":"/c"},
                            {"type":"volume","target":"/anonymous"}]}},
          "volumes":{
            "sys":{"name":"s_sys","driver":"local","driver_opts":{"type":"none","o":"rw,bind","device":"/etc"}},
            "raw":{"name":"s_raw","driver_opts":{"type":"ext4","device":"/dev/sda1"}},
            "data":{"name":"s_data"},
            "media":{"name":"s_media","driver_opts":{"type":"none","o":"bind","device":"/volume1/media"}},
            "nfs":{"name":"s_nfs","driver_opts":{"type":"nfs","o":"addr=192.0.2.5","device":":/export"}},
            "cifs":{"name":"s_cifs","driver_opts":{"type":"cifs","device":"//192.0.2.5/share"}}}}"#;
        let s = parse_config(json).unwrap();
        let risks = |n: &str| s.iter().find(|x| x.name == n).unwrap().risks.clone();
        assert_eq!(
            risks("a"),
            vec![
                (StackRiskKind::SystemFolder, Some("/etc".into())),
                (StackRiskKind::Devices, Some("/dev/sda1".into())),
                (StackRiskKind::Unconfined, Some("ipc: host, userns_mode: host".into())),
            ]
        );
        assert!(risks("b").is_empty(), "{:?}", risks("b"));
    }

    /// The socket reached without a bind of it: its folder, and compose's own key.
    #[test]
    fn the_engine_socket_is_listed_however_it_comes() {
        let json = r#"{"services":{
            "a":{"image":"x:1","volumes":[{"type":"bind","source":"/var/run","target":"/host/run"}]},
            "b":{"image":"x:1","use_api_socket":true}}}"#;
        let s = parse_config(json).unwrap();
        let risks = |n: &str| s.iter().find(|x| x.name == n).unwrap().risks.clone();
        assert_eq!(risks("a"), vec![(StackRiskKind::SystemFolder, Some("/var/run".into()))]);
        assert_eq!(risks("b"), vec![(StackRiskKind::DockerSocket, Some("use_api_socket".into()))]);
    }

    #[test]
    fn a_pull_reports_its_progress_in_a_few_lines() {
        let c = compose_cmd("web", "/s/web", "compose.yaml", None, ComposeAction::Pull);
        assert!(is_json_pull(&c.argv_lossy()));
        assert!(!is_json_pull(&compose_cmd("web", "/s/web", "compose.yaml", None, ComposeAction::Up).argv_lossy()));
        let img = r#""parent_id":"Image ghcr.io/x/ha:1","status":"Working""#;
        let ev = |id: &str, rest: &str| format!(r#"{{"id":"{id}",{img},{rest}}}"#);
        let mut p = PullProgress::default();
        assert_eq!(p.feed(r#"stderr: {"id":"Image ghcr.io/x/ha:1","status":"Working","text":"Pulling"}"#), None);
        for id in ["a", "b", "c", "d"] {
            assert_eq!(p.feed(&ev(id, r#""text":"Pulling fs layer","details":"0B""#)), None);
        }
        // a blob that is not a layer (the config) never counts
        assert_eq!(p.feed(&ev("cfg", r#""text":"Download complete""#)), None);
        assert_eq!(p.feed(&ev("b", r#""text":"Download complete""#)), Some("10%: 1 of 4 layers downloaded (0 B), 0 extracted".into()));
        assert_eq!(p.feed(&ev("a", r#""text":"Downloading","current":0,"total":1200000000"#)), None);
        assert_eq!(p.feed(&ev("a", r#""text":"Downloading","current":200000000,"total":1200000000"#)), None);
        assert_eq!(
            p.feed(&ev("a", r#""text":"Downloading","current":300000000,"total":1200000000"#)).as_deref(),
            Some("downloading a layer of 1.2 GB: 25%")
        );
        // the same state again: nothing new
        assert_eq!(p.feed(&ev("a", r#""text":"Downloading","current":300000000,"total":1200000000"#)), None);
        assert_eq!(
            p.feed(&ev("a", r#""text":"Downloading","current":1000000000,"total":1200000000"#)).as_deref(),
            Some("downloading a layer of 1.2 GB: 75%")
        );
        assert_eq!(
            p.feed(&ev("c", r#""text":"Already exists""#)).as_deref(),
            Some("30%: 2 of 4 layers downloaded (1.0 GB), 1 extracted")
        );
        assert_eq!(p.feed(&ev("a", r#""text":"Download complete""#)).as_deref(), Some("50%: 3 of 4 layers downloaded (1.2 GB), 1 extracted"));
        assert_eq!(p.feed(&ev("a", r#""text":"Extracting","details":"1s","current":1"#)).as_deref(), Some("extracting a layer of 1.2 GB"));
        assert_eq!(p.feed(&ev("a", r#""text":"Extracting","details":"2s","current":2"#)), None);
        assert_eq!(p.feed(&ev("a", r#""text":"Pull complete""#)).as_deref(), Some("60%: 3 of 4 layers downloaded (1.2 GB), 2 extracted"));
        p.feed(&ev("d", r#""text":"Download complete""#));
        p.feed(&ev("d", r#""text":"Pull complete""#));
        assert_eq!(p.feed(&ev("b", r#""text":"Pull complete""#)).as_deref(), Some("100%: 4 of 4 layers downloaded (1.2 GB), 4 extracted"));
        assert_eq!(
            p.feed(r#"{"id":"Image ghcr.io/x/ha:1","status":"Done","text":"Pulled"}"#).as_deref(),
            Some("ghcr.io/x/ha:1: pulled")
        );
        assert_eq!(p.feed("stderr: some plain line").as_deref(), Some("stderr: some plain line"));
        let err = "stderr: {\"error\":true,\"message\":\"Error response from daemon: pull access denied\\nagain\"}";
        assert_eq!(p.feed(err).as_deref(), Some("error: Error response from daemon: pull access denied"));
        assert_eq!(compose_error(&format!("x\n{}\n", &err[8..])), "Error response from daemon: pull access denied");
        assert_eq!(compose_error("a\nservice \"x\" has neither an image nor a build\n"), "service \"x\" has neither an image nor a build");
        assert_eq!(human_bytes(999), "999 B");
        assert_eq!(human_bytes(3_490_000_000), "3.5 GB");
    }

    const CONFIG: &str = r#"{
      "name": "immich",
      "services": {
        "server": {
          "image": "ghcr.io/immich-app/immich-server:v2.1.0",
          "ports": [{"mode": "ingress", "target": 2283, "published": "2283", "protocol": "tcp"}],
          "volumes": [
            {"type": "bind", "source": "/vol1/docker/stacks/immich/library", "target": "/data", "bind": {"create_host_path": true}},
            {"type": "bind", "source": "/etc/localtime", "target": "/etc/localtime", "read_only": true, "bind": {}},
            {"type": "volume", "source": "model-cache", "target": "/cache"}
          ]
        },
        "db": {"image": "postgres:16", "volumes": [{"type": "bind", "source": "/vol1/photos", "target": "/x", "bind": {"create_host_path": false}}]},
        "udp": {"image": "x", "ports": [{"target": 53, "published": 5353, "protocol": "udp"}]}
      }
    }"#;

    #[test]
    fn model_and_validation() {
        let s = parse_config(CONFIG).unwrap();
        assert_eq!(s.len(), 3);
        let server = s.iter().find(|x| x.name == "server").unwrap();
        assert_eq!(server.binds.len(), 2);
        assert_eq!(
            server.ports,
            vec![Published {
                protocol: "tcp".into(),
                port: 2283
            }]
        );
        let used: BTreeSet<String> = ["udp/5353".to_string()].into();
        let v = validation(&s, "/vol1", &used, &|p| p == "/etc/localtime");
        assert_eq!(v.services, ["db", "server", "udp"]);
        assert_eq!(v.ports, ["tcp/2283", "udp/5353"]);
        assert_eq!(v.port_conflicts, ["udp/5353"]);
        let lt = v
            .binds
            .iter()
            .find(|b| b.source == "/etc/localtime")
            .unwrap();
        assert!(lt.exists && lt.outside_volume);
        let lib = v.binds.iter().find(|b| b.target == "/data").unwrap();
        assert!(!lib.exists && !lib.outside_volume);
        assert!(parse_config("{}").is_err());
        assert!(
            is_below("/vol1/a", "/vol1")
                && !is_below("/vol10/a", "/vol1")
                && !is_below("/vol1/../etc", "/vol1")
        );
    }

    fn fs<'a>(root: &'a Path, fake: &'a Fake) -> StackFs<'a> {
        StackFs {
            root,
            runner: fake,
            subvolumes: false,
            owner: None,
        }
    }

    #[test]
    fn create_read_write_remove() {
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir(d.path().join("vol1")).unwrap();
        let fake = Fake {
            rules: vec![],
            calls: Mutex::new(vec![]),
        };
        let s = fs(d.path(), &fake);
        let l = Layout::of_label("vol1");
        let files = vec![StackFile {
            path: "config/app.ini".into(),
            content: "a=1\n".into(),
            mode: Some(0o600),
        }];
        let p = s
            .create_stack(
                &l,
                "app",
                "services:\n  a:\n    image: x\n",
                "PUID=1000\n",
                &files,
                &|_| {},
            )
            .unwrap();
        assert_eq!(p, "/vol1/docker/stacks/app");
        let dir = d.path().join("vol1/docker/stacks/app");
        let mode = |f: &str| std::fs::metadata(dir.join(f)).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(".env"), ENV_MODE);
        assert_eq!(mode("compose.yaml"), COMPOSE_MODE);
        assert_eq!(mode("config/app.ini"), 0o600);
        assert!(d.path().join("vol1/docker/.snapshots").is_dir());
        assert_eq!(
            s.create_stack(&l, "app", "x: 1\n", "", &[], &|_| {}),
            Err(StackError::AlreadyExists(
                "stack folder /vol1/docker/stacks/app exists".into()
            ))
        );
        let f = s.read_files(&l, "app").unwrap();
        assert_eq!(
            (f.compose_file.as_str(), f.env.as_str()),
            ("compose.yaml", "PUID=1000\n")
        );
        // a stack made before 2026-12-04 (`.env` 0600, compose 0640) or by a manager (0644)
        // gets the group modes on the next write
        let chmod = |f: &str, m: u32| {
            std::fs::set_permissions(dir.join(f), std::fs::Permissions::from_mode(m)).unwrap()
        };
        chmod(".env", 0o600);
        chmod("compose.yaml", 0o640);
        s.write_files(&l, "app", "services: {}\n", "A=2\n").unwrap();
        assert_eq!(s.read_files(&l, "app").unwrap().env, "A=2\n");
        assert_eq!((mode(".env"), mode("compose.yaml")), (ENV_MODE, COMPOSE_MODE));
        chmod("compose.yaml", 0o644);
        s.write_files(&l, "app", "services: {}\n", "A=3\n").unwrap();
        assert_eq!(mode("compose.yaml"), COMPOSE_MODE);
        let stacks = d.path().join("vol1/docker/stacks");
        assert_eq!(std::fs::metadata(stacks).unwrap().permissions().mode() & 0o777, 0o755);
        assert!(matches!(
            s.create_stack(&l, "Bad", "x", "", &[], &|_| {}),
            Err(StackError::Invalid("name", _))
        ));
        assert!(matches!(
            s.create_stack(&l, "b", " ", "", &[], &|_| {}),
            Err(StackError::Invalid("compose", _))
        ));
        assert!(matches!(
            s.create_stack(
                &l,
                "c",
                "x",
                "",
                &[StackFile {
                    path: "../x".into(),
                    ..Default::default()
                }],
                &|_| {}
            ),
            Err(StackError::Invalid("files", _))
        ));
        s.remove_stack_dir(&l, "app", &|_| {}).unwrap();
        assert!(!dir.exists());
        // an unmounted volume
        let l2 = Layout::of_label("vol9");
        assert!(matches!(
            s.create_stack(&l2, "x", "a: 1", "", &[], &|_| {}),
            Err(StackError::Failed(_))
        ));
    }

    #[test]
    fn bind_folders_inside_the_volume_only() {
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir(d.path().join("vol1")).unwrap();
        let fake = Fake {
            rules: vec![],
            calls: Mutex::new(vec![]),
        };
        let s = fs(d.path(), &fake);
        let b = |src: &str, create: bool| Bind {
            service: "a".into(),
            source: src.into(),
            target: "/t".into(),
            create,
        };
        let made = s
            .create_bind_dirs(
                &[
                    b("/vol1/docker/stacks/a/data/db", true),
                    b("/etc/x", true),
                    b("/vol1/nocreate", false),
                    b("/vol1/docker/stacks/a/data/db", true),
                ],
                "/vol1",
                &|_| {},
            )
            .unwrap();
        assert_eq!(made, ["/vol1/docker/stacks/a/data/db"]);
        assert!(d.path().join("vol1/docker/stacks/a/data/db").is_dir());
        assert!(!d.path().join("etc/x").exists() && !d.path().join("vol1/nocreate").exists());
    }

    /// Review 2026-11-07, H1: a container uid plants symlinks in a stack folder; rynasd's
    /// root writes and bind folders must refuse them and never touch the targets.
    #[test]
    fn planted_symlinks_are_never_followed() {
        use std::os::unix::fs::symlink;
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir(d.path().join("vol1")).unwrap();
        let victim = d.path().join("shadow");
        std::fs::write(&victim, "root:secret\n").unwrap();
        let elsewhere = d.path().join("etc");
        std::fs::create_dir(&elsewhere).unwrap();
        let fake = Fake {
            rules: vec![],
            calls: Mutex::new(vec![]),
        };
        let s = fs(d.path(), &fake);
        let l = Layout::of_label("vol1");
        s.create_stack(&l, "app", "services: {}\n", "A=1\n", &[], &|_| {})
            .unwrap();
        let dir = d.path().join("vol1/docker/stacks/app");
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&dir), STACK_DIR_MODE);
        assert_eq!(mode(&dir.join("compose.yaml")), COMPOSE_MODE);
        assert_eq!(mode(&dir.join(".env")), ENV_MODE);
        // the temporary names point at the victim
        symlink(&victim, dir.join("..env.rynas-tmp")).unwrap();
        symlink(&victim, dir.join(".compose.yaml.rynas-tmp")).unwrap();
        s.write_files(&l, "app", "services: {x: {}}\n", "A=2\n").unwrap();
        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "root:secret\n");
        assert_eq!(std::fs::read_to_string(dir.join(".env")).unwrap(), "A=2\n");
        // `.env` itself replaced by a link: never read as root, replaced on the next write
        std::fs::remove_file(dir.join(".env")).unwrap();
        symlink(&victim, dir.join(".env")).unwrap();
        assert_eq!(s.read_files(&l, "app").unwrap().env, "");
        s.write_files(&l, "app", "services: {}\n", "A=3\n").unwrap();
        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "root:secret\n");
        assert!(!std::fs::symlink_metadata(dir.join(".env")).unwrap().is_symlink());
        // a bind subfolder that is a link: refused, nothing made at the target
        symlink(&elsewhere, dir.join("config")).unwrap();
        let b = Bind {
            service: "a".into(),
            source: "/vol1/docker/stacks/app/config/sub".into(),
            target: "/config".into(),
            create: true,
        };
        assert!(s.create_bind_dirs(&[b], "/vol1", &|_| {}).is_err());
        assert!(!elsewhere.join("sub").exists());
        // a whole stack folder replaced by a link: writes refused
        std::fs::create_dir(d.path().join("vol1/docker/stacks/evil-target")).unwrap();
        symlink(&elsewhere, d.path().join("vol1/docker/stacks/evil")).unwrap();
        std::fs::write(elsewhere.join("compose.yaml"), "services: {}\n").unwrap();
        assert!(s.write_files(&l, "evil", "services: {}\n", "X=1\n").is_err());
        assert!(!elsewhere.join(".env").exists());
    }

    #[test]
    fn subvolume_command_when_btrfs() {
        // only the command line: the test folder may not be btrfs
        let d = tempfile::tempdir().unwrap();
        let fake = Fake {
            rules: vec![("btrfs subvolume create", 0, "")],
            calls: Mutex::new(vec![]),
        };
        let s = StackFs {
            root: d.path(),
            runner: &fake,
            subvolumes: true,
            owner: None,
        };
        let r = s.make_subvolume("/x", &|_| {});
        if is_btrfs(d.path()) {
            // the fake did not create it: reported as created anyway
            assert_eq!(r, Ok(true));
            assert!(fake.calls.lock().unwrap()[0].starts_with("btrfs subvolume create "));
        } else {
            assert_eq!(r, Ok(true));
            assert!(d.path().join("x").is_dir());
        }
    }
}
