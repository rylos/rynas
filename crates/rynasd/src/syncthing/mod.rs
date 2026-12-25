//! Syncthing integrated (`/v1/syncthing/...`, public under `/api/v1/syncthing/...`),
//! `docs/phase2/syncthing.md`. Phase S1a: adoption of a Syncthing that already runs (or ran)
//! somewhere into the catalogue app, without pairing the devices again.
//!
//! - `POST /v1/syncthing/adopt/preview`: the instances found (the catalogue app with the older
//!   layout, other containers, host services) and, for the chosen one (or a home folder
//!   given), its files, folders mapped to `/shares/<share>/...`, `.stfolder` markers,
//!   `.stignore` proposals and owners. No side effects.
//! - `POST /v1/syncthing/adopt`: task `syncthing.adopt`, one at a time. Every check that can
//!   fail runs before the old instance is touched; then its restart policy or unit is turned
//!   off for good (two instances with one device id fight), the home copied into the app's
//!   config folder with folder paths rewritten in the copy (folders without a verified marker,
//!   or outside every share, paused there). A later failure puts the app's previous home
//!   back and turns the old instance on again as it was. The old home is never changed. The
//!   older catalogue layout is updated in place: the update itself moves its folders
//!   ([`move_data_folders`], also run by a plain update from 1.x).
//! - S1b-S1d ([`live`], [`model`]): the installed app's state from its events, the page's
//!   API (`GET /v1/syncthing`, folder actions, settings), notifications, and the pause of
//!   the folders of an encrypted share while it is locked.
//! - Secrets: the app's API key lives in its stack's `.env` (0600, root, an app secret like
//!   every other); the old home's API key, GUI password and keys are copied as files, never
//!   read into a response or a log.

pub mod config;
pub mod live;
pub mod model;

use std::collections::BTreeSet;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use axum::extract::State;
use axum::extract::rejection::JsonRejection;
use axum::http::HeaderMap;
use axum::response::Response;
use axum::routing::post;
use axum::{Json, Router};
use rynas_api_types::apps::{AppInstallRequest, AppUpdateRequest, PlannedShareGrant, PortProtocol, ShareGrantAction, ShareSetChoice};
use rynas_api_types::docker::ContainerState;
use rynas_api_types::syncthing::*;
use rynas_apps::render::ShareSetItem;
use rynas_docker::Layout;
use rynas_docker::stacks::ComposeAction;
use rynas_tasks::{Cmd, TaskCtx};

use crate::apps::{AppsState, AppsSvc, blocking, compose_run};
use crate::docker::{DockerSvc, accepted, conflict, mark_busy};
use crate::ops::{Error, Res, user};
use config::{FolderEdit, Mount, StConfig};

/// The catalogue entry adoption installs.
pub const APP_ID: &str = "syncthing";
/// The container folder of the entry's share set.
const TARGET: &str = "/shares";
/// The single share of the older layout inside the container.
const OLD_DATA: &str = "/data";
/// The home inside the official image (`STHOMEDIR`), below the app's config folder.
const HOME_IN_CONFIG: &str = "config";
/// The first entry version with the share set.
const SHARE_SET_VERSION: &str = "2.0.0";
/// Files of a home copied one by one (the database folders apart).
const HOME_FILES: &[&str] = &["cert.pem", "key.pem", "https-cert.pem", "https-key.pem"];
/// Files without which the devices would see a new device id.
const IDENTITY: &[&str] = &["cert.pem", "key.pem"];
const DB_V2: &str = "index-v2";
const DB_V1: &str = "index-v0.14.0.db";
/// How long a task waits for the app's REST interface after a start.
const HEALTH_WAIT: Duration = Duration::from_secs(120);
/// A preview line: what (`code`, translated by the interface with `fields`), whether it
/// `blocks` the adoption, and its English text.
fn problem(code: AdoptProblemCode, blocks: bool, fields: &[(&str, &str)], message: String) -> AdoptProblem {
    AdoptProblem { code, blocking: blocks, fields: fields.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(), message }
}

fn audit(who: &str, action: &str, target: &str) {
    tracing::info!(target: "rynas::audit", "syncthing {action} {target} by {who}");
}

fn svc(st: &AppsState) -> Res<Arc<AppsSvc>> {
    st.clone().ok_or_else(|| {
        Error::new(
            axum::http::StatusCode::SERVICE_UNAVAILABLE,
            rynas_api_types::error_codes::BACKEND_UNAVAILABLE,
            "the app catalog is not enabled in this rynasd".into(),
        )
    })
}

fn admin(a: &AppsSvc, hd: &HeaderMap) -> Res<String> {
    let who = user(hd)?;
    a.docker.ops.admins.require_admin(&who, "Syncthing")?;
    Ok(who)
}

/// A host path below the configuration root (the real `/`, or the dry root in tests).
fn real_in(root: &Path, p: &str) -> PathBuf {
    rynas_docker::under(root, p)
}

fn real(a: &AppsSvc, p: &str) -> PathBuf {
    real_in(&a.docker.root, p)
}

/// The installed stacks on disk, read off the runtime thread: the stacks folder's disks may
/// sleep, and waking them must not stall the daemon.
async fn on_disk(a: &Arc<AppsSvc>) -> Result<Vec<crate::apps::OnDisk>, String> {
    let a = a.clone();
    blocking(move || Ok(a.on_disk())).await
}

fn version_lt(v: &rynas_apps::Version, s: &str) -> bool {
    s.parse::<rynas_apps::Version>().is_ok_and(|x| *v < x)
}

fn major(v: &str) -> Option<u64> {
    v.split('.').next()?.parse().ok()
}

/// `./rel` of a stack's `.env` → absolute host path.
fn stack_path(stack_dir: &str, v: &str) -> String {
    match v.strip_prefix("./") {
        Some(rel) => format!("{}/{rel}", stack_dir.trim_end_matches('/')),
        None => v.to_string(),
    }
}

// ---------------------------------------------------------------------------------------------
// one adoption at a time
// ---------------------------------------------------------------------------------------------

static ADOPTING: AtomicBool = AtomicBool::new(false);

/// The one adoption slot; freed when dropped (task end, panic, or a refusal).
struct AdoptSlot;

impl Drop for AdoptSlot {
    fn drop(&mut self) {
        ADOPTING.store(false, Ordering::Release);
    }
}

fn take_slot() -> Res<AdoptSlot> {
    if ADOPTING.swap(true, Ordering::AcqRel) {
        return Err(Error::new(
            axum::http::StatusCode::CONFLICT,
            rynas_api_types::error_codes::BUSY,
            "a Syncthing adoption is running".into(),
        ));
    }
    Ok(AdoptSlot)
}

// ---------------------------------------------------------------------------------------------
// sources
// ---------------------------------------------------------------------------------------------

/// A source found or named, with what the preview and the task need about it.
#[derive(Debug, Clone, Default)]
struct Resolved {
    candidate: AdoptCandidate,
    /// Home folder on this host.
    home: Option<String>,
    /// container path → host path (empty: the folder paths are host paths).
    table: Vec<AdoptVolume>,
    /// The old user's home, for `~/` folder paths.
    user_home: Option<String>,
    /// Older catalogue layout: the share set item its single share becomes (name, host).
    app_item: Option<(String, String)>,
    /// systemd unit (`syncthing@ann.service`), and whether it is a user unit.
    unit: Option<(String, bool)>,
    /// A container's restart policy (`no`, `always`, `unless-stopped`, `on-failure`).
    restart_policy: Option<String>,
    /// Host ports the old instance holds: free once it is turned off, so not a conflict.
    freed: Vec<(u16, PortProtocol)>,
    /// A container's compose project (another tool may recreate it).
    compose: Option<AdoptCompose>,
}

/// The compose project of one `docker inspect` object, from its labels.
fn compose_of(js: &serde_json::Value) -> Option<AdoptCompose> {
    let obj = js.as_array().and_then(|a| a.first()).unwrap_or(js);
    let labels = obj.pointer("/Config/Labels")?;
    let project = labels.get("com.docker.compose.project")?.as_str().filter(|p| !p.is_empty())?.to_string();
    let working_dir = labels.get("com.docker.compose.project.working_dir").and_then(serde_json::Value::as_str).filter(|d| !d.is_empty()).map(str::to_string);
    Some(AdoptCompose { project, working_dir })
}

/// The older catalogue layout: installed stacks of the entry below 2.0.0.
fn app_sources(a: &AppsSvc) -> Vec<Resolved> {
    let Some(l) = a.docker.layout() else { return Vec::new() };
    a.on_disk()
        .into_iter()
        .filter(|d| d.meta.app == APP_ID && version_lt(&d.meta.version, SHARE_SET_VERSION))
        .map(|d| {
            let env = rynas_apps::render::parse_env(&d.env);
            let dir = l.stack(&d.stack);
            let mut table = Vec::new();
            let config = env.get("CONFIG_FOLDER").map(|v| stack_path(&dir, v));
            if let Some(c) = &config {
                table.push(AdoptVolume { container: "/var/syncthing".into(), host: c.clone() });
            }
            // the item the migration makes of SYNC_SHARE (its folder's name)
            let app_item = env.get("SYNC_SHARE").and_then(|v| {
                let item = rynas_apps::render::decode_share_set(v).ok()?.into_iter().next()?;
                Some((item.name, stack_path(&dir, &item.path)))
            });
            if let Some((_, host)) = &app_item {
                table.push(AdoptVolume { container: OLD_DATA.into(), host: host.clone() });
            }
            let home = config.map(|c| {
                let inner = format!("{c}/{HOME_IN_CONFIG}");
                if real(a, &format!("{inner}/config.xml")).exists() { inner } else { c }
            });
            Resolved {
                candidate: AdoptCandidate {
                    source: AdoptSourceRef { kind: AdoptSourceKind::App, id: Some(d.stack.clone()), path: None },
                    name: d.stack.clone(),
                    home: home.clone(),
                    running: false,
                    detail: format!("{APP_ID} {}", d.meta.version),
                },
                home,
                table,
                app_item,
                ..Default::default()
            }
        })
        .collect()
}

/// Other containers running Syncthing (the catalogue app's own excluded: found by their
/// compose working directory, so that another tool's project with the app's stack name is
/// still a source).
async fn container_sources(a: &Arc<AppsSvc>) -> Vec<Resolved> {
    let Ok(cs) = a.docker.containers().await else { return Vec::new() };
    let ours: BTreeSet<String> = on_disk(a).await.unwrap_or_default().into_iter().filter(|d| d.meta.app == APP_ID).map(|d| d.stack).collect();
    let layout = a.docker.layout();
    let mut out = Vec::new();
    for c in cs {
        if rynas_docker::model::rynas_stack(&c, layout.as_ref()).is_some_and(|s| ours.contains(s)) {
            continue;
        }
        let Ok(js) = a.docker.inspect_json(&c.c.id).await else { continue };
        let (image, cmd) = rynas_docker::model::inspect_image_and_command(&js);
        if !config::is_syncthing(&image, &cmd) && !config::is_syncthing(&c.c.image, "") {
            continue;
        }
        let mounts: Vec<Mount> = rynas_docker::model::inspect_mounts(&js)
            .into_iter()
            .map(|m| Mount { source: m.source, destination: m.destination })
            .collect();
        let home = config::home_from_mounts(&mounts, &|p| real(a, p).exists());
        out.push(Resolved {
            candidate: AdoptCandidate {
                source: AdoptSourceRef { kind: AdoptSourceKind::Container, id: Some(c.c.name.clone()), path: None },
                name: c.c.name.clone(),
                home: home.clone(),
                running: c.c.state == ContainerState::Running,
                detail: c.c.image.clone(),
            },
            home,
            table: config::table_from_mounts(&mounts),
            restart_policy: Some(config::restart_policy(&js)),
            compose: compose_of(&js),
            freed: c.c.ports.iter().filter_map(|p| Some((p.public_port?, protocol_of(&p.protocol)?))).collect(),
            ..Default::default()
        });
    }
    out
}

/// A Syncthing process of the host: pid, uid, and the homes it names (empty: the default).
struct Proc {
    pid: String,
    uid: u32,
    homes: Vec<String>,
}

/// The running Syncthing processes (`/proc/<pid>/comm` = `syncthing`).
fn processes(a: &AppsSvc) -> Vec<Proc> {
    let proc = a.docker.host_root.join("proc");
    let nul = |p: PathBuf| -> Vec<String> {
        std::fs::read(p)
            .map(|b| b.split(|c| *c == 0).filter(|s| !s.is_empty()).map(|s| String::from_utf8_lossy(s).into_owned()).collect())
            .unwrap_or_default()
    };
    let mut out = Vec::new();
    for e in std::fs::read_dir(&proc).into_iter().flatten().flatten() {
        let p = e.path();
        if !std::fs::read_to_string(p.join("comm")).is_ok_and(|c| c.trim() == "syncthing") {
            continue;
        }
        let Ok(m) = std::fs::metadata(&p) else { continue };
        out.push(Proc {
            pid: e.file_name().to_string_lossy().into_owned(),
            uid: m.uid(),
            homes: config::process_homes(&nul(p.join("cmdline")), &nul(p.join("environ"))),
        });
    }
    out
}

/// `(name, uid, home)` of the host's accounts.
fn accounts(a: &AppsSvc) -> Vec<(String, u32, String)> {
    std::fs::read_to_string(real(a, "/etc/passwd"))
        .unwrap_or_default()
        .lines()
        .filter_map(|l| {
            let f: Vec<&str> = l.split(':').collect();
            (f.len() >= 7 && !f[5].is_empty() && f[5] != "/").then(|| (f[0].to_string(), f[2].parse().unwrap_or(u32::MAX), f[5].trim_end_matches('/').to_string()))
        })
        .collect()
}

const DEFAULT_HOMES: &[&str] = &[".local/state/syncthing", ".config/syncthing"];

/// The homes a process uses: the ones it names, else the defaults of its user.
fn homes_of(p: &Proc, accounts: &[(String, u32, String)]) -> Vec<String> {
    if !p.homes.is_empty() {
        return p.homes.clone();
    }
    accounts
        .iter()
        .filter(|(_, u, _)| *u == p.uid)
        .flat_map(|(_, _, h)| DEFAULT_HOMES.iter().map(move |d| format!("{h}/{d}")))
        .collect()
}

/// Syncthing homes of the host's users, with their systemd unit when there is one.
fn service_sources(a: &AppsSvc) -> Vec<Resolved> {
    let accs = accounts(a);
    let procs = processes(a);
    let mut out = Vec::new();
    for (name, _uid, home) in &accs {
        let Some(st_home) = DEFAULT_HOMES.iter().map(|rel| format!("{home}/{rel}")).find(|h| real(a, &format!("{h}/config.xml")).exists()) else {
            continue;
        };
        let system = format!("syncthing@{name}.service");
        let unit = if real(a, &format!("/etc/systemd/system/multi-user.target.wants/{system}")).exists() {
            Some((system, false))
        } else if real(a, &format!("{home}/.config/systemd/user/default.target.wants/syncthing.service")).exists() {
            Some(("syncthing.service".to_string(), true))
        } else {
            None
        };
        let running = procs.iter().any(|p| homes_of(p, &accs).contains(&st_home));
        out.push(Resolved {
            candidate: AdoptCandidate {
                source: AdoptSourceRef { kind: AdoptSourceKind::Service, id: Some(name.clone()), path: None },
                name: unit
                    .as_ref()
                    .map(|(u, user)| if *user { format!("{u} ({name})") } else { u.clone() })
                    .unwrap_or_else(|| format!("{name} (no unit)")),
                home: Some(st_home.clone()),
                running,
                detail: st_home.clone(),
            },
            home: Some(st_home),
            user_home: Some(home.clone()),
            unit,
            ..Default::default()
        });
    }
    out
}

/// The chosen source among those found, or a home folder given by path.
fn resolve(found: &[Resolved], s: &AdoptSourceRef) -> Res<Resolved> {
    if s.kind == AdoptSourceKind::Path {
        let p = s.path.clone().filter(|p| p.starts_with('/') && !p.split('/').any(|x| x == ".."));
        let Some(p) = p else { return Err(Error::invalid("source.path", "an absolute path to the folder holding config.xml")) };
        let p = p.trim_end_matches('/').to_string();
        return Ok(Resolved {
            candidate: AdoptCandidate { source: s.clone(), name: p.clone(), home: Some(p.clone()), running: false, detail: String::new() },
            home: Some(p),
            ..Default::default()
        });
    }
    found
        .iter()
        .find(|r| r.candidate.source.kind == s.kind && r.candidate.source.id == s.id)
        .cloned()
        .ok_or_else(|| Error::not_found(format!("no such Syncthing source ({:?} {})", s.kind, s.id.as_deref().unwrap_or("-"))))
}

// ---------------------------------------------------------------------------------------------
// preview
// ---------------------------------------------------------------------------------------------

/// The preview and what the task needs beyond it.
struct Planned {
    preview: SyncthingAdoptPreview,
    resolved: Option<Resolved>,
    config_xml: Option<String>,
}

fn marker_state(root: &Path, host: &str, marker: &str, id: &str) -> MarkerState {
    let dir = real_in(root, &format!("{}/{marker}", host.trim_end_matches('/')));
    if dir.join(config::marker_file_name(id)).is_file() {
        MarkerState::Verified
    } else if dir.is_dir() {
        MarkerState::Unverified
    } else {
        MarkerState::Missing
    }
}

/// How many folders [`foreign_dirs`] looks at, at most.
const FOREIGN_SCAN: usize = 20_000;
/// How long a preview's `.stignore` proposals look for other systems' folders, all its
/// folders together: the preview answers well within the interface's 30 s request timeout,
/// even for large trees on disks that spin up.
const FOREIGN_BUDGET: Duration = Duration::from_secs(5);

/// How a plan's `.stignore` proposals look for other systems' folders ([`foreign_dirs`]).
#[derive(Debug, Clone, Copy)]
enum ForeignScan {
    /// Not at all, no proposal: the adoption request only checks, its task plans again.
    Skip,
    /// For at most this long, all folders together (a preview someone waits for).
    Within(Duration),
    /// Until done ([`FOREIGN_SCAN`] folders each): the adoption task.
    Full,
}

/// The names of other systems' folders ([`config::foreign_names`]) found in the folder
/// `dir` or below it (links not followed). `None` when the walk stopped before the end
/// ([`FOREIGN_SCAN`] folders, or `deadline` passed): a name not found may still be there.
fn foreign_dirs(dir: &Path, deadline: Option<std::time::Instant>) -> Option<BTreeSet<String>> {
    let names = config::foreign_names();
    let mut found = BTreeSet::new();
    let mut queue = std::collections::VecDeque::from([dir.to_path_buf()]);
    let mut seen = 0;
    let mut complete = true;
    while let Some(d) = queue.pop_front() {
        if found.len() == names.len() {
            break;
        }
        seen += 1;
        if seen > FOREIGN_SCAN || deadline.is_some_and(|t| std::time::Instant::now() >= t) {
            complete = false;
            break;
        }
        for e in std::fs::read_dir(&d).into_iter().flatten().flatten() {
            if !e.file_type().is_ok_and(|t| t.is_dir()) {
                continue;
            }
            let n = e.file_name().to_string_lossy().into_owned();
            if names.contains(&n.as_str()) {
                found.insert(n);
            } else if queue.len() < FOREIGN_SCAN {
                queue.push_back(e.path());
            } else {
                complete = false;
            }
        }
    }
    (complete || found.len() == names.len()).then_some(found)
}

/// Owners of the folder roots and their top-level entries (at most 1000 each).
fn owners_of(a: &AppsSvc, roots: &[String]) -> Vec<(u32, u32)> {
    let mut v = Vec::new();
    for r in roots {
        let p = real(a, r);
        if let Ok(m) = std::fs::symlink_metadata(&p) {
            v.push((m.uid(), m.gid()));
        }
        for e in std::fs::read_dir(&p).into_iter().flatten().flatten().take(1000) {
            if let Ok(m) = e.metadata() {
                v.push((m.uid(), m.gid()));
            }
        }
    }
    v
}

async fn plan(a: &Arc<AppsSvc>, req: &SyncthingAdoptPreviewRequest, foreign: ForeignScan) -> Res<Planned> {
    config::check_volumes(&req.volumes).map_err(|e| Error::invalid("volumes", e))?;
    let containers = container_sources(a).await;
    let (a2, req2) = (a.clone(), req.clone());
    tokio::task::spawn_blocking(move || plan_sync(&a2, &req2, containers, foreign)).await.map_err(Error::internal)?
}

/// The file reading part of the preview (blocking).
fn plan_sync(a: &AppsSvc, req: &SyncthingAdoptPreviewRequest, containers: Vec<Resolved>, foreign: ForeignScan) -> Res<Planned> {
    let mut found = app_sources(a);
    found.extend(containers);
    found.extend(service_sources(a));
    let mut p = SyncthingAdoptPreview { candidates: found.iter().map(|r| r.candidate.clone()).collect(), ..Default::default() };
    let disk = a.on_disk();
    let installed = disk.iter().find(|d| d.meta.app == APP_ID);
    p.installed = installed.map(|d| d.stack.clone());
    let Some(src) = &req.source else {
        return Ok(Planned { preview: p, resolved: None, config_xml: None });
    };
    let r = resolve(&found, src)?;
    p.source = Some(r.candidate.clone());
    p.home = r.home.clone();
    let mut problems = Vec::new();
    if src.kind != AdoptSourceKind::App
        && let Some(d) = installed
        && version_lt(&d.meta.version, SHARE_SET_VERSION)
    {
        problems.push(problem(
            AdoptProblemCode::OlderLayoutInstalled,
            true,
            &[("stack", &d.stack)],
            format!("the installed app {} is the older layout: adopt it first, or update it", d.stack),
        ));
    }
    if let (Some(c), Some(d)) = (&r.compose, installed)
        && c.project == d.stack
    {
        problems.push(project_clash(&d.stack));
    }
    let Some(home) = r.home.clone() else {
        problems.push(problem(AdoptProblemCode::NoHome, true, &[], "no Syncthing home folder found for this source".into()));
        p.problems = problems;
        return Ok(Planned { preview: p, resolved: Some(r), config_xml: None });
    };
    if src.kind == AdoptSourceKind::Path {
        problems.push(problem(
            AdoptProblemCode::CopiedHomeSource,
            false,
            &[],
            "rynas cannot stop the instance this home comes from: it must be stopped for good, and never started again, before the adoption".into(),
        ));
        let accs = accounts(a);
        for pr in processes(a) {
            if homes_of(&pr, &accs).iter().any(|h| h.trim_end_matches('/') == home) {
                problems.push(problem(
                    AdoptProblemCode::ProcessUsesHome,
                    true,
                    &[("pid", &pr.pid)],
                    format!("a Syncthing process (pid {}) runs with this home: stop it for good first", pr.pid),
                ));
            }
        }
    }
    let hp = real(a, &home);
    let canon_home = std::fs::canonicalize(&hp).ok();
    let has = |f: &str| canon_home.as_deref().and_then(|c| config::home_file(c, f)).is_some();
    p.files = AdoptHomeFiles {
        cert: has("cert.pem"),
        key: has("key.pem"),
        config: hp.join("config.xml").is_file(),
        https_cert: has("https-cert.pem"),
        database: if hp.join(DB_V2).exists() {
            AdoptDatabase::V2
        } else if hp.join(DB_V1).exists() {
            AdoptDatabase::V1
        } else {
            AdoptDatabase::None
        },
    };
    if ["/tmp", "/var/tmp"].iter().any(|t| home == *t || home.starts_with(&format!("{t}/"))) {
        // rynasd runs with a private /tmp: what other processes keep there is not visible
        problems.push(problem(
            AdoptProblemCode::TemporaryHome,
            true,
            &[("home", &home)],
            format!("the home {home} is in a temporary folder rynas cannot read: move it elsewhere first"),
        ));
    }
    if !p.files.cert || !p.files.key {
        problems.push(problem(
            AdoptProblemCode::IdentityMissing,
            true,
            &[],
            "cert.pem or key.pem is missing, or a link out of the home: the devices would see a new device id".into(),
        ));
    }
    if p.files.database == AdoptDatabase::V1 {
        problems.push(problem(AdoptProblemCode::DatabaseV1, false, &[], "a Syncthing 1 database: it is migrated on the first start, which can take long".into()));
    }
    if p.files.database == AdoptDatabase::None {
        problems.push(problem(AdoptProblemCode::NoDatabase, false, &[], "no database: every folder is scanned again".into()));
    }
    let xml = std::fs::read_to_string(hp.join("config.xml")).ok();
    let cfg: StConfig = match xml.as_deref().map(config::parse_config) {
        Some(Ok(c)) => c,
        Some(Err(e)) => {
            problems.push(problem(AdoptProblemCode::ConfigInvalid, true, &[("error", &e)], e.clone()));
            StConfig::default()
        }
        None => {
            problems.push(problem(AdoptProblemCode::ConfigMissing, true, &[], "config.xml is missing or unreadable".into()));
            StConfig::default()
        }
    };
    let dup = config::duplicate_ids(&cfg);
    if !dup.is_empty() {
        let ids = dup.join(", ");
        problems.push(problem(AdoptProblemCode::DuplicateFolderIds, true, &[("ids", &ids)], format!("config.xml names these folder ids twice: {ids}")));
    }
    p.gui_address = cfg.gui_address.clone();
    // shown from these fields (the interface translates them), not as problem lines
    p.gui_tls_off = cfg.gui_tls;
    p.listen_addresses = config::custom_listen(&cfg.listen);
    p.compose = r.compose.clone();
    p.devices = cfg.devices.iter().map(|d| AdoptDevice { id_short: d.id.chars().take(7).collect(), name: d.name.clone() }).collect();
    p.volumes = config::merge_tables(r.table.clone(), &req.volumes);
    // where folders may land: the older layout's single item, or the applied shares
    let shares: Vec<(String, String)> = match &r.app_item {
        Some(item) => vec![item.clone()],
        None => a.applied_shares().into_iter().filter(|s| !s.path.is_empty()).map(|s| (s.name, s.path)).collect(),
    };
    let mut roots = Vec::new();
    let mut used = BTreeSet::new();
    // one deadline for every folder of a preview
    let deadline = match foreign {
        ForeignScan::Within(d) => Some(std::time::Instant::now() + d),
        ForeignScan::Skip | ForeignScan::Full => None,
    };
    for f in &cfg.folders {
        let mut af = AdoptFolder {
            id: f.id.clone(),
            label: f.label.clone(),
            path: f.path.clone(),
            folder_type: f.folder_type.clone(),
            devices: f.devices.iter().map(|d| d.chars().take(7).collect()).collect(),
            paused: f.paused,
            marker_name: f.marker_name.clone(),
            marker: MarkerState::Unknown,
            ..Default::default()
        };
        match config::host_path(&f.path, &p.volumes, r.user_home.as_deref()) {
            Err(why) => af.unmapped = Some(why),
            Ok(host) => {
                af.marker = marker_state(&a.docker.root, &host, &f.marker_name, &f.id);
                if !matches!(foreign, ForeignScan::Skip) {
                    af.stignore = std::fs::read_to_string(real(a, &format!("{host}/.stignore"))).ok().and_then(|t| {
                        // a walk that stopped early proves no folder absent: every line naming
                        // one stays (dropping a needed line would sync another system's files),
                        // left as it is rather than listed as kept for folders found
                        let found = foreign_dirs(&real(a, &host), deadline);
                        let mut p = config::clean_stignore(&t, &|n| found.as_ref().is_none_or(|f| f.contains(n)))?;
                        if found.is_none() {
                            p.kept.clear();
                        }
                        Some(p)
                    });
                }
                match config::share_path(&host, &shares, TARGET) {
                    Ok((share, new_path)) => {
                        used.insert(share.clone());
                        af.share = Some(share);
                        af.new_path = Some(new_path);
                        roots.push(host.clone());
                    }
                    Err(why) => af.unmapped = Some(why),
                }
                af.host_path = Some(host);
            }
        }
        af.will_pause = !f.paused && (af.unmapped.is_some() || af.marker != MarkerState::Verified);
        p.folders.push(af);
    }
    p.shares = used.into_iter().collect();
    let passwd = std::fs::read_to_string(real(a, "/etc/passwd")).unwrap_or_default();
    p.owners = config::owner_tally(&owners_of(a, &roots)).map(|((uid, gid), others)| AdoptOwners { uid, gid, others, user: user_of_uid(&passwd, uid) });
    let installed_run_as = installed.map(|d| rynas_apps::render::parse_env(&d.env)).and_then(|e| e.get(rynas_apps::manifest::RUN_AS_ENV).filter(|u| !u.is_empty()).cloned());
    let (run_as, run_as_problems) = propose_run_as(src.kind, req.run_as.as_deref(), p.owners.as_ref(), installed.map(|d| (d.stack.as_str(), installed_run_as.as_deref())), &passwd);
    // the share permissions the adoption adds for the app's user (or the apps' group)
    if src.kind != AdoptSourceKind::App {
        let applied = a.applied_shares();
        let subject = crate::apps::GrantSubject::of(app_user(run_as.as_deref()));
        p.grants = p
            .shares
            .iter()
            .filter_map(|name| {
                let path = applied.iter().find(|s| &s.name == name)?.path.clone();
                let (share, action) = crate::apps::share_grant_action(&applied, &path, &subject, true);
                matches!(action, ShareGrantAction::Add | ShareGrantAction::Raise).then(|| PlannedShareGrant {
                    env: format!("SYNC_SHARES/{name}"),
                    path,
                    share,
                    write: true,
                    action,
                    user: app_user(run_as.as_deref()).map(str::to_string),
                })
            })
            .collect();
    }
    p.run_as = run_as;
    problems.extend(run_as_problems);
    if r.candidate.running {
        problems.push(problem(AdoptProblemCode::SourceRuns, false, &[], "the source runs now: the adoption stops it first (stop_source)".into()));
    }
    if r.candidate.running && r.unit.is_none() && src.kind == AdoptSourceKind::Service {
        problems.push(problem(AdoptProblemCode::NoUnit, true, &[], "the source runs without a systemd unit: stop it by hand first".into()));
    }
    p.ok = p.files.config && p.files.cert && p.files.key && !problems.iter().any(|m| m.blocking);
    p.problems = problems;
    Ok(Planned { preview: p, resolved: Some(r), config_xml: xml })
}

/// The NAS user with `uid`, when there is one ([`crate::apps::nas_users`]).
fn user_of_uid(passwd: &str, uid: u32) -> Option<String> {
    crate::apps::nas_users(passwd).into_iter().find(|u| u.1 == uid).map(|u| u.0)
}

/// The NAS user of a `run_as` value: `None` for the apps' account ([`RUN_AS_APPS`]).
fn app_user(run_as: Option<&str>) -> Option<&str> {
    run_as.filter(|u| !u.is_empty() && *u != RUN_AS_APPS)
}

/// Who the adopted app runs as ([`RUN_AS_APPS`]: the apps' account), and the preview lines
/// about it: the request's choice, else the installed app's user (changing it is not
/// supported), else the NAS user owning most synchronized files. The older catalogue layout
/// keeps the apps' account.
fn propose_run_as(
    kind: AdoptSourceKind,
    asked: Option<&str>,
    owners: Option<&AdoptOwners>,
    installed: Option<(&str, Option<&str>)>,
    passwd: &str,
) -> (Option<String>, Vec<AdoptProblem>) {
    let mut problems = Vec::new();
    let asked = asked.filter(|u| !u.is_empty());
    if kind == AdoptSourceKind::App {
        if app_user(asked).is_some() {
            problems.push(problem(
                AdoptProblemCode::RunAsOlderLayout,
                true,
                &[],
                "the older layout is updated in place and keeps the apps' account: run_as is not supported there".into(),
            ));
        } else {
            problems.push(problem(
                AdoptProblemCode::OlderLayoutAppsAccount,
                false,
                &[],
                "the older layout keeps running as the apps' account; to run it as a NAS user, uninstall it and install again".into(),
            ));
        }
        return (Some(RUN_AS_APPS.into()), problems);
    }
    let run_as = match (asked, installed, owners) {
        (Some(u), _, _) if u == RUN_AS_APPS => Some(RUN_AS_APPS.to_string()),
        (Some(u), _, _) => {
            if let Err(e) = crate::apps::nas_user_ids(passwd, u) {
                problems.push(problem(AdoptProblemCode::RunAsInvalid, true, &[("user", u), ("error", &e)], format!("run_as: {e}")));
            }
            Some(u.to_string())
        }
        // the installed app keeps its user
        (None, Some((_, current)), _) => Some(current.unwrap_or(RUN_AS_APPS).to_string()),
        (None, None, Some(o)) => match &o.user {
            Some(u) => Some(u.clone()),
            None => {
                problems.push(problem(
                    AdoptProblemCode::UidNotNasUser,
                    true,
                    &[("uid", &o.uid.to_string())],
                    format!(
                        "the synchronized files belong to uid {}, which is no NAS user: give a NAS user that uid (Users & Groups, ownership remap) or choose run_as",
                        o.uid
                    ),
                ));
                None
            }
        },
        (None, None, None) => {
            problems.push(problem(
                AdoptProblemCode::NoFoldersYet,
                false,
                &[],
                "no synchronized folder on this NAS yet: the app runs as the apps' account unless run_as names a NAS user".into(),
            ));
            Some(RUN_AS_APPS.into())
        }
    };
    if let Some((stack, current)) = installed
        && current != app_user(run_as.as_deref())
    {
        let mut fields = vec![("stack", stack)];
        fields.extend(current.map(|u| ("user", u)));
        problems.push(problem(
            AdoptProblemCode::InstalledUserDiffers,
            true,
            &fields,
            format!(
                "the installed app {stack} runs as {}: changing the user is not supported, uninstall it and install again",
                current.unwrap_or("the apps' account")
            ),
        ));
    }
    if let (Some(o), Some(u)) = (owners, app_user(run_as.as_deref()))
        && o.user.as_deref() != Some(u)
    {
        let uid = o.uid.to_string();
        let owner = match &o.user {
            Some(name) => ("owner", name.as_str()),
            None => ("uid", uid.as_str()),
        };
        problems.push(problem(
            AdoptProblemCode::OwnerDiffers,
            false,
            &[owner, ("user", u)],
            format!("most synchronized files belong to {}, not to {u}", o.user.clone().unwrap_or_else(|| format!("uid {}", o.uid))),
        ));
    }
    (run_as, problems)
}

async fn preview_post(State(st): State<AppsState>, hd: HeaderMap, body: axum::body::Bytes) -> Res<Json<SyncthingAdoptPreview>> {
    let a = svc(&st)?;
    admin(&a, &hd)?;
    let req: SyncthingAdoptPreviewRequest = crate::docker::optional_body(&body)?;
    Ok(Json(plan(&a, &req, ForeignScan::Within(FOREIGN_BUDGET)).await?.preview))
}

// ---------------------------------------------------------------------------------------------
// adoption
// ---------------------------------------------------------------------------------------------

/// The source of a plan, when it may be adopted with this request.
fn check_ready(p: &Planned, req: &SyncthingAdoptRequest) -> Result<Resolved, String> {
    if !p.preview.ok {
        return Err(p.preview.problems.iter().find(|m| m.blocking).map(|m| m.message.clone()).unwrap_or_else(|| "the source cannot be adopted".into()));
    }
    let r = p.resolved.clone().ok_or("no source")?;
    if r.candidate.running && !req.stop_source {
        return Err("the source runs: stop it first, or ask the adoption to (stop_source)".into());
    }
    if !p.preview.listen_addresses.is_empty() && !req.reset_listen {
        return Err(format!(
            "the source listens on {} for sync connections and the app publishes port {}: set them back to default (reset_listen) or change them first",
            p.preview.listen_addresses.join(", "),
            config::SYNC_PORT
        ));
    }
    Ok(r)
}

/// The preview line of a stack named like the source's compose project.
fn project_clash(stack: &str) -> AdoptProblem {
    problem(
        AdoptProblemCode::StackIsSourceProject,
        true,
        &[("stack", stack)],
        format!(
            "the app's stack {stack} has the name of the source's compose project: compose would take that project's containers for the app's own; adopt into a stack with another name"
        ),
    )
}

/// The stack an adoption lands in: the older layout's own, the installed 2.x app, or a new
/// one. A new stack never takes the name of the source's compose project (compose would
/// take a container that project's tool recreates for the app's own): the default
/// `syncthing` becomes `syncthing-2`, `syncthing-3`…, a name asked for is refused.
fn target_stack(req: &SyncthingAdoptRequest, p: &SyncthingAdoptPreview) -> Result<String, AdoptProblem> {
    let project = p.compose.as_ref().map(|c| c.project.as_str());
    match (&req.source.kind, &p.installed, &req.stack) {
        (AdoptSourceKind::App, _, _) => Ok(req.source.id.clone().unwrap_or_default()),
        (_, Some(s), _) | (_, None, Some(s)) if project == Some(s.as_str()) => Err(project_clash(s)),
        (_, Some(s), _) | (_, None, Some(s)) => Ok(s.clone()),
        (_, None, None) => Ok((1..)
            .map(|n| if n == 1 { APP_ID.to_string() } else { format!("{APP_ID}-{n}") })
            .find(|s| project != Some(s.as_str()))
            .unwrap_or_else(|| APP_ID.to_string())),
    }
}

/// Installed stacks of the entry other than `stack` (an adoption refuses them: one device id
/// must run in one place).
async fn other_stacks(a: &Arc<AppsSvc>, stack: &str) -> Result<Vec<String>, String> {
    Ok(on_disk(a).await?.into_iter().filter(|d| d.meta.app == APP_ID && d.stack != stack).map(|d| d.stack).collect())
}

fn preview_request(req: &SyncthingAdoptRequest) -> SyncthingAdoptPreviewRequest {
    SyncthingAdoptPreviewRequest { source: Some(req.source.clone()), volumes: req.volumes.clone(), run_as: req.run_as.clone() }
}

async fn adopt_post(State(st): State<AppsState>, hd: HeaderMap, body: Result<Json<SyncthingAdoptRequest>, JsonRejection>) -> Res<Response> {
    let a = svc(&st)?;
    let who = admin(&a, &hd)?;
    let Json(req) = body?;
    let slot = take_slot()?;
    // only the checks: the task plans again, `.stignore` proposals included (a walk of large
    // trees here would outlast the interface's request timeout)
    let planned = plan(&a, &preview_request(&req), ForeignScan::Skip).await?;
    let r = check_ready(&planned, &req).map_err(|e| {
        if e.contains("stop_source") {
            conflict(e).field("stop_source")
        } else if e.contains("reset_listen") {
            conflict(e).field("reset_listen")
        } else {
            conflict(e)
        }
    })?;
    let stack = target_stack(&req, &planned.preview).map_err(|e| if req.stack.is_some() { Error::invalid("stack", e.message) } else { conflict(e.message) })?;
    if !rynas_apps::render::valid_stack_name(&stack) {
        return Err(Error::invalid("stack", format!("`{stack}` is not a valid stack name")));
    }
    let others = other_stacks(&a, &stack).await.map_err(Error::internal)?;
    if !others.is_empty() {
        return Err(conflict(format!("other Syncthing stacks are installed ({}): one device id must run in one place", others.join(", "))));
    }
    let guard = mark_busy(&a.docker, &stack)?;
    audit(&who, "adopt", &format!("{} into {stack}", r.candidate.name));
    let a2 = a.clone();
    let id = a.docker.ops.tasks.spawn("syncthing.adopt", &who.clone(), move |ctx| async move {
        let _slot = slot;
        let _guard = guard;
        adopt_task(&a2, &ctx, &who, &stack, req).await
    })?;
    Ok(accepted(id))
}

async fn run(a: &AppsSvc, ctx: &TaskCtx, cmd: Cmd) -> Result<(), String> {
    let out = a.docker.run(ctx, &cmd).await?;
    if !out.success() {
        return Err(format!("{} failed: {}", cmd.display(), out.stderr.trim()));
    }
    Ok(())
}

fn protocol_of(p: &str) -> Option<PortProtocol> {
    match p {
        "tcp" => Some(PortProtocol::Tcp),
        "udp" => Some(PortProtocol::Udp),
        _ => None,
    }
}

/// Ports listened on by `syncthing` processes, from `ss -Hlnptu` output (a host service).
fn syncthing_listening(ss: &str) -> Vec<(u16, PortProtocol)> {
    let mut out = Vec::new();
    for l in ss.lines().filter(|l| l.contains("((\"syncthing\"")) {
        let f: Vec<&str> = l.split_whitespace().collect();
        let (Some(proto), Some(local)) = (f.first().and_then(|p| protocol_of(p)), f.get(4)) else { continue };
        if let Some(port) = local.rsplit(':').next().and_then(|p| p.parse::<u16>().ok())
            && !out.contains(&(port, proto))
        {
            out.push((port, proto));
        }
    }
    out
}

/// What turning the old instance off changed, to turn it on again after a failure.
#[derive(Debug, Default)]
struct Undo {
    /// Container name, the restart policy it had (other than `no`), and whether it ran.
    container: Option<(String, Option<String>, bool)>,
    /// Unit, its user (user units), and whether it was active.
    unit: Option<(String, Option<String>, bool)>,
}

fn systemctl(user: Option<&str>) -> Cmd {
    match user {
        Some(u) => Cmd::new("systemctl").args(["--user".to_string(), format!("--machine={u}@.host")]),
        None => Cmd::new("systemctl"),
    }
}

/// Turns the old instance off for good, running or not: a restart policy goes to `no`, a
/// unit is disabled (and stopped when active). `undo` records each step done.
async fn neutralize(a: &AppsSvc, ctx: &TaskCtx, r: &Resolved, undo: &mut Undo) -> Result<(), String> {
    match r.candidate.source.kind {
        AdoptSourceKind::Container => {
            let name = r.candidate.source.id.clone().unwrap_or_default();
            let policy = r.restart_policy.clone().filter(|p| p != "no");
            // each step is noted before it runs: one that fails or is stopped half way may
            // have been done all the same, and undoing it twice changes nothing
            if let Some(pol) = &policy {
                ctx.log(&format!("container {name}: restart policy {pol} → no"));
                undo.container = Some((name.clone(), policy.clone(), false));
                run(a, ctx, Cmd::new("docker").args(["update", "--restart=no", &name])).await?;
            }
            if r.candidate.running {
                ctx.log(&format!("stopping container {name}"));
                undo.container = Some((name.clone(), policy, true));
                run(a, ctx, Cmd::new("docker").args(["stop", &name])).await?;
            }
            Ok(())
        }
        AdoptSourceKind::Service => match &r.unit {
            Some((unit, is_user)) => {
                let user = is_user.then(|| r.candidate.source.id.clone().unwrap_or_default());
                let active = r.candidate.running;
                ctx.log(&format!("disabling {unit}{}", if active { " and stopping it" } else { "" }));
                let mut args = vec!["disable"];
                if active {
                    args.push("--now");
                }
                args.push(unit);
                undo.unit = Some((unit.clone(), user.clone(), active));
                run(a, ctx, systemctl(user.as_deref()).args(args)).await?;
                Ok(())
            }
            None if r.candidate.running => Err("the source runs without a systemd unit: stop it by hand".into()),
            None => Ok(()),
        },
        _ => Ok(()),
    }
}

/// Turns the old instance on again as it was, also when the task was stopped.
async fn restore_source(a: &AppsSvc, ctx: &TaskCtx, undo: &Undo) {
    let ctx = &ctx.recovery();
    if let Some((name, policy, ran)) = &undo.container {
        if let Some(pol) = policy {
            match run(a, ctx, Cmd::new("docker").args(["update", &format!("--restart={pol}"), name])).await {
                Ok(()) => ctx.log(&format!("restored: container {name} has restart policy {pol} again")),
                Err(e) => ctx.log(&format!("warning: restart policy of {name} not restored: {e}")),
            }
        }
        if *ran {
            match run(a, ctx, Cmd::new("docker").args(["start", name])).await {
                Ok(()) => ctx.log(&format!("restored: container {name} started again")),
                Err(e) => ctx.log(&format!("warning: container {name} not started again: {e}")),
            }
        }
    }
    if let Some((unit, user, active)) = &undo.unit {
        let mut args = vec!["enable"];
        if *active {
            args.push("--now");
        }
        args.push(unit);
        match run(a, ctx, systemctl(user.as_deref()).args(args)).await {
            Ok(()) => ctx.log(&format!("restored: {unit} enabled{} again", if *active { " and started" } else { "" })),
            Err(e) => ctx.log(&format!("warning: {unit} not enabled again: {e}")),
        }
    }
}

/// The REST interface of an installed app: its base URL and key, from the stack's `.env`.
fn api_of_env(env_text: &str) -> Result<(String, String), String> {
    let env = rynas_apps::render::parse_env(env_text);
    let port = env.get("WEB_PORT").cloned().ok_or("WEB_PORT missing in .env")?;
    let key = env.get("ST_API_KEY").cloned().filter(|k| !k.is_empty()).ok_or("ST_API_KEY missing in .env")?;
    Ok((format!("http://127.0.0.1:{port}"), key))
}

async fn api_of(a: &Arc<AppsSvc>, stack: &str) -> Result<(String, String), String> {
    let d = on_disk(a).await?.into_iter().find(|d| d.stack == stack).ok_or_else(|| format!("no stack {stack}"))?;
    api_of_env(&d.env)
}

fn enc(s: &str) -> String {
    s.bytes().map(|b| if b.is_ascii_alphanumeric() || b"-._~".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") }).collect()
}

/// A small client of the app's REST interface (`X-API-Key`).
struct Rest {
    http: reqwest::Client,
    base: String,
    key: String,
}

impl Rest {
    fn new((base, key): (String, String)) -> Result<Self, String> {
        let http = reqwest::Client::builder().timeout(Duration::from_secs(15)).no_proxy().build().map_err(|e| e.to_string())?;
        Ok(Self { http, base, key })
    }

    async fn healthy(&self) -> bool {
        match self.http.get(format!("{}/rest/noauth/health", self.base)).send().await {
            Ok(r) => r.status().is_success(),
            Err(_) => false,
        }
    }

    async fn wait(&self, ctx: &TaskCtx) -> Result<(), String> {
        let start = std::time::Instant::now();
        while start.elapsed() < HEALTH_WAIT {
            if ctx.is_cancelled() {
                return Err("cancelled".into());
            }
            if self.healthy().await {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
        Err(format!("Syncthing did not answer within {} s", HEALTH_WAIT.as_secs()))
    }

    async fn send(&self, rb: reqwest::RequestBuilder) -> Result<String, String> {
        let r = rb.header("X-API-Key", &self.key).send().await.map_err(|e| e.to_string())?;
        if !r.status().is_success() {
            return Err(format!("Syncthing answered {}", r.status()));
        }
        r.text().await.map_err(|e| e.to_string())
    }

    async fn folders(&self) -> Result<Vec<serde_json::Value>, String> {
        let t = self.send(self.http.get(format!("{}/rest/config/folders", self.base))).await?;
        serde_json::from_str(&t).map_err(|e| e.to_string())
    }

    async fn patch_folder(&self, id: &str, body: &serde_json::Value) -> Result<(), String> {
        let rb = self
            .http
            .patch(format!("{}/rest/config/folders/{}", self.base, enc(id)))
            .header("Content-Type", "application/json")
            .body(body.to_string());
        self.send(rb).await.map(|_| ())
    }

    async fn scan(&self, id: &str) -> Result<(), String> {
        self.send(self.http.post(format!("{}/rest/db/scan?folder={}", self.base, enc(id)))).await.map(|_| ())
    }
}

/// Rescans every mapped folder the adoption leaves running.
async fn rescan(a: &Arc<AppsSvc>, ctx: &TaskCtx, stack: &str, folders: &[AdoptFolder]) {
    if a.docker.dry {
        ctx.log("rescanning the folders (dry system: not done)");
        return;
    }
    let rest = match api_of(a, stack).await.and_then(Rest::new) {
        Ok(r) => r,
        Err(e) => return ctx.log(&format!("warning: no rescan: {e}")),
    };
    if let Err(e) = rest.wait(ctx).await {
        return ctx.log(&format!("warning: no rescan: {e} (Syncthing scans its folders at start anyway)"));
    }
    for f in folders.iter().filter(|f| f.new_path.is_some() && !f.paused && !f.will_pause) {
        match rest.scan(&f.id).await {
            Ok(()) => ctx.log(&format!("rescan of {} ({}) asked", f.label, f.id)),
            Err(e) => ctx.log(&format!("warning: rescan of {}: {e}", f.id)),
        }
    }
}

/// Writes `.stignore` of the folder `host` in place of the existing file: never through a
/// symlink (on the way or the file itself), a temporary file in the same folder renamed
/// over it, with the old file's owner and mode.
fn write_stignore(root: &Path, host: &str, text: &str) -> std::io::Result<()> {
    use rynas_docker::safefs;
    let d = safefs::open_dir(root, host)?;
    let (mode, uid, gid) = safefs::stat_of(&safefs::open_file_at(&d, ".stignore")?)?;
    safefs::write_at(&d, ".stignore", text.as_bytes(), mode, Some((uid, gid)))
}

/// Writes the `.stignore` proposals of mapped folders whose marker is verified. Returns the
/// files written with their previous text, for [`restore_stignore`]. Blocking.
fn apply_stignore(root: &Path, dry: bool, log: &dyn Fn(&str), folders: &[AdoptFolder]) -> Vec<(String, String)> {
    let mut written = Vec::new();
    for f in folders.iter().filter(|f| f.new_path.is_some() && f.marker == MarkerState::Verified) {
        let (Some(host), Some(s)) = (&f.host_path, &f.stignore) else { continue };
        let kept = if s.kept.is_empty() { String::new() } else { format!(", kept because the folder holds such folders: {}", s.kept.join(" ")) };
        if dry {
            log(&format!("{host}/.stignore: {} line(s) out, {} in{kept} (dry system: not written)", s.removed.len(), s.added.len()));
            continue;
        }
        match write_stignore(root, host, &s.after) {
            Ok(()) => {
                log(&format!("{host}/.stignore: {} line(s) out, {} in{kept}", s.removed.len(), s.added.len()));
                written.push((host.clone(), s.before.clone()));
            }
            Err(e) => log(&format!("warning: {host}/.stignore not written: {e}")),
        }
    }
    written
}

/// [`apply_stignore`] off the runtime thread.
async fn apply_stignore_async(a: &AppsSvc, ctx: &TaskCtx, folders: &[AdoptFolder]) -> Vec<(String, String)> {
    let (root, dry, log, folders) = (a.docker.root.clone(), a.docker.dry, ctx.clone(), folders.to_vec());
    blocking(move || Ok(apply_stignore(&root, dry, &|m| log.log(m), &folders))).await.unwrap_or_default()
}

/// Puts the `.stignore` files an adoption wrote back as they were (the adoption failed).
fn restore_stignore(root: &Path, log: &dyn Fn(&str), written: &[(String, String)]) {
    for (host, before) in written {
        match write_stignore(root, host, before) {
            Ok(()) => log(&format!("restored: {host}/.stignore as it was")),
            Err(e) => log(&format!("warning: {host}/.stignore not put back: {e}")),
        }
    }
}

/// Copies the open regular file `from` to the new file `to` (its mode, then `owner`).
fn copy_file(mut from: std::fs::File, to: &Path, owner: (u32, u32)) -> Result<(), String> {
    use std::os::unix::fs::OpenOptionsExt;
    let mode = from.metadata().map_err(|e| format!("{}: {e}", to.display()))?.mode() & 0o777;
    let mut out = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode)
        .custom_flags(libc::O_NOFOLLOW)
        .open(to)
        .map_err(|e| format!("{}: {e}", to.display()))?;
    std::io::copy(&mut from, &mut out).map_err(|e| format!("→ {}: {e}", to.display()))?;
    std::os::unix::fs::fchown(&out, Some(owner.0), Some(owner.1)).map_err(|e| format!("chown {}: {e}", to.display()))
}

/// Copies the entry `name` of the open folder `parent` (in a home another user may own) to
/// `dst`, never following a link: every folder and file is opened through its parent's
/// descriptor with `O_NOFOLLOW` and checked on the open descriptor, so an entry swapped for
/// a link while the copy runs is never read through it. Links and special files stay
/// behind. Returns the files copied.
fn copy_tree(parent: &std::fs::File, name: &str, dst: &Path, owner: (u32, u32)) -> Result<u64, String> {
    use rynas_docker::safefs;
    let link = |e: &std::io::Error| e.raw_os_error() == Some(libc::ELOOP);
    match safefs::open_dir_at(parent, name) {
        Ok(dir) => {
            std::fs::create_dir(dst).map_err(|e| format!("{}: {e}", dst.display()))?;
            let mut n = 0;
            for entry in safefs::list_at(&dir).map_err(|e| format!("{}: {e}", dst.display()))? {
                n += copy_tree(&dir, &entry, &dst.join(&entry), owner)?;
            }
            std::os::unix::fs::chown(dst, Some(owner.0), Some(owner.1)).map_err(|e| format!("chown {}: {e}", dst.display()))?;
            Ok(n)
        }
        Err(e) if link(&e) => Ok(0),
        Err(e) if e.raw_os_error() == Some(libc::ENOTDIR) => match safefs::open_file_at(parent, name) {
            Ok(f) => copy_file(f, dst, owner).map(|()| 1),
            // a link, or not a regular file
            Err(e) if link(&e) || e.kind() == std::io::ErrorKind::InvalidInput => Ok(0),
            Err(e) => Err(format!("{}: {e}", dst.display())),
        },
        Err(e) => Err(format!("{}: {e}", dst.display())),
    }
}

/// Opens the home `src` (canonical) once, every component from `/` with `O_NOFOLLOW`: a
/// folder on the way swapped for a link (by the home's owner, between the check and the
/// copy) is refused, never followed to another home. Every file is then read through this
/// one descriptor.
fn open_home(src: &Path) -> std::io::Result<std::fs::File> {
    rynas_docker::safefs::open_dir(Path::new("/"), &src.to_string_lossy())
}

/// Opens the file `name` of the open home `home` for reading without following a link out
/// of it: the file itself, or the file a link inside the home points to (as
/// [`config::home_file`] accepts; `src`: the home's canonical path, for a link written as an
/// absolute path), opened along its target from `home` one component at a time with
/// `O_NOFOLLOW` (a link along the target is refused).
fn open_home_file(home: &std::fs::File, src: &Path, name: &str) -> std::io::Result<std::fs::File> {
    use rynas_docker::safefs;
    match safefs::open_file_at(home, name) {
        Err(e) if e.raw_os_error() == Some(libc::ELOOP) => {
            let target = safefs::read_link_at(home, name)?;
            let rel = link_in_home(src, &target).ok_or_else(|| std::io::Error::other("a link out of the home"))?;
            let (folders, file) = rel.split_at(rel.len() - 1);
            let mut dir: Option<std::fs::File> = None;
            for f in folders {
                dir = Some(safefs::open_dir_at(dir.as_ref().unwrap_or(home), f)?);
            }
            safefs::open_file_at(dir.as_ref().unwrap_or(home), &file[0])
        }
        r => r,
    }
}

/// The path inside the home `src` (its components, never empty) that a link found directly
/// in it names: relative to the home, or absolute below it. `None`: out of the home, or the
/// home itself.
fn link_in_home(src: &Path, target: &Path) -> Option<Vec<String>> {
    use std::path::Component;
    let rel = if target.is_absolute() { target.strip_prefix(src).ok()? } else { target };
    let mut parts: Vec<String> = Vec::new();
    for c in rel.components() {
        match c {
            Component::Normal(p) => parts.push(p.to_str()?.to_string()),
            Component::CurDir => {}
            Component::ParentDir => {
                parts.pop()?;
            }
            Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    (!parts.is_empty()).then_some(parts)
}

/// The real path of `p` (canonical when it exists, else as given).
fn canon(root: &Path, p: &str) -> String {
    let r = real_in(root, p);
    std::fs::canonicalize(&r).unwrap_or(r).to_string_lossy().into_owned()
}

/// Why the home `home` cannot be copied to `dest`: the same folder, or inside it (the copy
/// would move the source aside).
fn copy_conflict(root: &Path, home: &str, dest: &str) -> Option<String> {
    let (h, d) = (canon(root, home), canon(root, dest));
    config::is_within(&h, &d).then(|| format!("the home {home} is the app's home {dest} or inside it"))
}

/// Copies the old home into `dest` (`<config folder>/config` of the app; a home already
/// there is kept aside as `<dest>.before-adopt-<ms>`, returned), with `config_xml` written
/// instead of the original. cert.pem and key.pem must be regular files (or links to files
/// inside the home); owned by the app's account, keys and config 0600.
fn copy_home(root: &Path, dry: bool, log: &dyn Fn(&str), home: &str, dest: &str, config_xml: &str, owner: (u32, u32)) -> Result<Option<String>, String> {
    if let Some(e) = copy_conflict(root, home, dest) {
        return Err(e);
    }
    let src = std::fs::canonicalize(real_in(root, home)).map_err(|e| format!("{home}: {e}"))?;
    let files: Vec<(&str, PathBuf)> = HOME_FILES.iter().filter_map(|f| config::home_file(&src, f).map(|p| (*f, p))).collect();
    for f in IDENTITY {
        if !files.iter().any(|(n, _)| n == f) {
            return Err(format!("{home}/{f} is not a regular file of the home: the devices would see a new device id"));
        }
    }
    if dry {
        log(&format!("copying {home} to {dest}, owner {}:{} (dry system: not done)", owner.0, owner.1));
        return Ok(None);
    }
    let dst = real_in(root, dest);
    let mut aside = None;
    if std::fs::symlink_metadata(&dst).is_ok() {
        let ms = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0);
        let name = format!("{dest}.before-adopt-{ms}");
        std::fs::rename(&dst, real_in(root, &name)).map_err(|e| format!("{dest}: {e}"))?;
        log(&format!("the app's previous home is kept as {name}"));
        aside = Some(name);
    }
    let r = (|| {
        std::fs::create_dir_all(&dst).map_err(|e| format!("{dest}: {e}"))?;
        std::fs::set_permissions(&dst, std::fs::Permissions::from_mode(0o700)).map_err(|e| format!("{dest}: {e}"))?;
        let mut n = 0;
        // read through descriptors, never following a link: the home may belong to a user
        // who could swap a file or a folder for a link while root copies it. The home is
        // opened once, and every file and folder is read through that one descriptor
        let home_dir = open_home(&src).map_err(|e| format!("{home}: {e}"))?;
        for (name, _) in &files {
            let to = dst.join(name);
            let from = open_home_file(&home_dir, &src, name).map_err(|e| format!("{home}/{name}: {e}"))?;
            copy_file(from, &to, owner).map_err(|e| format!("{home}/{name}: {e}"))?;
            if name.ends_with("key.pem") {
                std::fs::set_permissions(&to, std::fs::Permissions::from_mode(0o600)).map_err(|e| format!("{name}: {e}"))?;
            }
            n += 1;
        }
        for db in [DB_V2, DB_V1] {
            if rynas_docker::safefs::mode_at(&home_dir, db).is_some() {
                n += copy_tree(&home_dir, db, &dst.join(db), owner)?;
            }
        }
        let cfg = dst.join("config.xml");
        std::fs::write(&cfg, config_xml).map_err(|e| format!("{}: {e}", cfg.display()))?;
        std::fs::set_permissions(&cfg, std::fs::Permissions::from_mode(0o600)).map_err(|e| format!("{}: {e}", cfg.display()))?;
        std::os::unix::fs::chown(&cfg, Some(owner.0), Some(owner.1)).map_err(|e| format!("chown config.xml: {e}"))?;
        std::os::unix::fs::chown(&dst, Some(owner.0), Some(owner.1)).map_err(|e| format!("chown {dest}: {e}"))?;
        Ok::<u64, String>(n + 1)
    })();
    match r {
        Ok(n) => {
            log(&format!("copied {home} to {dest} ({n} files, owner {}:{}); the old home is left as it was", owner.0, owner.1));
            Ok(aside)
        }
        Err(e) => {
            put_back(root, log, dest, aside.as_deref());
            Err(e)
        }
    }
}

/// Removes a copied home and puts the one kept aside back.
fn put_back(root: &Path, log: &dyn Fn(&str), dest: &str, aside: Option<&str>) {
    let dst = real_in(root, dest);
    if let Err(e) = std::fs::remove_dir_all(&dst)
        && e.kind() != std::io::ErrorKind::NotFound
    {
        log(&format!("warning: {dest} not removed: {e}"));
        return;
    }
    if let Some(a) = aside {
        match std::fs::rename(real_in(root, a), &dst) {
            Ok(()) => log(&format!("restored: the app's previous home {a} is back at {dest}")),
            Err(e) => log(&format!("warning: {a} not put back at {dest}: {e}")),
        }
    }
}

/// Does the app's home `dest` hold the certificate of the old instance's `home`? Also when
/// the old one cannot be read (two instances with one device id must never run).
fn holds_identity(root: &Path, home: &str, dest: &str) -> bool {
    let cert = |p: &str| {
        let dir = std::fs::canonicalize(real_in(root, p)).ok()?;
        std::fs::read(config::home_file(&dir, "cert.pem")?).ok()
    };
    cert(dest).is_some_and(|d| cert(home).is_none_or(|h| h == d))
}

/// The edits of the copied `config.xml`: new paths for mapped folders, `paused` for the
/// folders that must not run yet.
fn edits_of(folders: &[AdoptFolder]) -> Vec<FolderEdit> {
    folders
        .iter()
        .filter(|f| f.new_path.is_some() || f.will_pause)
        .map(|f| FolderEdit { id: f.id.clone(), path: f.new_path.clone(), pause: f.will_pause })
        .collect()
}

/// The installed app's items kept as they are (names, paths, `./` folders of the stack) plus
/// the new ones that name another folder and path.
fn merge_share_items(existing: Vec<ShareSetItem>, new: Vec<ShareSetItem>) -> Vec<ShareSetItem> {
    let mut out = existing;
    for n in new {
        let same = |i: &ShareSetItem| i.name == n.name || i.path.trim_end_matches('/') == n.path.trim_end_matches('/');
        if !out.iter().any(same) {
            out.push(n);
        }
    }
    out
}

/// `(PUID, PGID)` and the app's home from an installed stack's `.env`.
fn owner_and_home(layout: &Layout, stack: &str, env_text: &str) -> ((u32, u32), String) {
    let env = rynas_apps::render::parse_env(env_text);
    let id = |k: &str| env.get(k).and_then(|v| v.parse().ok()).unwrap_or(65534);
    let config = stack_path(&layout.stack(stack), env.get("CONFIG_FOLDER").map(String::as_str).unwrap_or("./state"));
    ((id("PUID"), id("PGID")), format!("{config}/{HOME_IN_CONFIG}"))
}

/// Where the adopted home goes, prepared before the old instance is touched.
enum Target {
    /// The 2.x app installed: its share set job, owner and home.
    Existing { job: Box<crate::apps::ShareSetJob>, owner: (u32, u32), dest: String },
    /// A new install (not started), its home in the default config folder.
    New { job: Box<crate::apps::InstallJob>, dest: String },
}

async fn adopt_task(a: &Arc<AppsSvc>, ctx: &TaskCtx, who: &str, stack: &str, req: SyncthingAdoptRequest) -> Result<(), String> {
    // checked again in the task: the world may have changed since the request
    let planned = plan(a, &preview_request(&req), ForeignScan::Full).await.map_err(|e| e.2)?;
    let r = check_ready(&planned, &req)?;
    let others = other_stacks(a, stack).await?;
    if !others.is_empty() {
        return Err(format!("other Syncthing stacks are installed: {}", others.join(", ")));
    }
    if let Some(c) = &r.compose
        && c.project == stack
    {
        return Err(project_clash(stack).message);
    }
    let p = planned.preview;
    ctx.log(&format!(
        "adopting {} ({} folders, {} paused after adoption, shares: {})",
        r.candidate.name,
        p.folders.len(),
        p.folders.iter().filter(|f| f.will_pause).count(),
        if p.shares.is_empty() { "none".into() } else { p.shares.join(", ") }
    ));
    if req.source.kind == AdoptSourceKind::App {
        return adopt_app_layout(a, ctx, stack, &p, req.apply_stignore).await;
    }

    // every check that can fail, before the old instance is touched
    let xml = planned.config_xml.ok_or("config.xml is unreadable")?;
    let new_xml = config::rewrite_config(&xml, &edits_of(&p.folders))?;
    let new_xml = config::rewrite_options(&new_xml, p.gui_tls_off, req.reset_listen)?;
    if p.gui_tls_off {
        ctx.log("the copied configuration serves the interface without its own HTTPS (rynas' proxy serves HTTPS)");
    }
    if req.reset_listen && !p.listen_addresses.is_empty() {
        ctx.log(&format!("the sync listen addresses {} become default", p.listen_addresses.join(", ")));
    }
    let home = r.home.clone().ok_or("no home")?;
    let layout = a.docker.layout().ok_or("Docker has no volume")?;
    let choices: Vec<ShareSetChoice> = p.shares.iter().map(|s| ShareSetChoice { share: s.clone(), ..Default::default() }).collect();
    let target = match on_disk(a).await?.into_iter().find(|d| d.stack == stack) {
        Some(d) => {
            let (owner, dest) = owner_and_home(&layout, stack, &d.env);
            let env = rynas_apps::render::parse_env(&d.env);
            let existing = match env.get("SYNC_SHARES").map(String::as_str).unwrap_or("") {
                "" => Vec::new(),
                v => rynas_apps::render::decode_share_set(v).map_err(|e| format!("the installed share set: {e}"))?,
            };
            let fresh: Vec<ShareSetChoice> = choices.into_iter().filter(|c| !existing.iter().any(|i| i.name == c.share)).collect();
            let new = crate::apps::resolve_share_set(&a.applied_shares(), &[], &fresh)?;
            let job = a.prepare_share_set(stack, merge_share_items(existing, new)).await.map_err(|e| e.2)?;
            Target::Existing { job: Box::new(job), owner, dest }
        }
        None => {
            let ireq = AppInstallRequest { stack: Some(stack.to_string()), share_set: choices, start: false, run_as: app_user(p.run_as.as_deref()).map(str::to_string), ..Default::default() };
            let mut freed = r.freed.clone();
            if r.unit.is_some() && r.candidate.running {
                let out = a.docker.run(ctx, &Cmd::new("ss").args(["-Hlnptu"])).await?;
                freed.extend(syncthing_listening(&out.stdout));
            }
            let (job, _) = crate::apps::install_job_freeing(a, APP_ID, &ireq, who, &freed).await.map_err(|e| e.2)?;
            Target::New { job: Box::new(job), dest: format!("{}/state/{HOME_IN_CONFIG}", layout.stack(stack)) }
        }
    };
    let dest = match &target {
        Target::Existing { dest, .. } | Target::New { dest, .. } => dest.clone(),
    };
    let (root, h2, d2, sdir) = (a.docker.root.clone(), home.clone(), dest.clone(), layout.stack(stack));
    // a new stack's folder must not exist yet: only a folder this adoption made is ever
    // removed by its rollback
    let fresh_dir = blocking(move || match copy_conflict(&root, &h2, &d2) {
        Some(e) => Err(e),
        None => Ok(std::fs::symlink_metadata(real_in(&root, &sdir)).is_err()),
    })
    .await?;
    let new_stack = matches!(target, Target::New { .. });
    // a new stack in a folder made for it is removed again when the adoption fails (below):
    // its install error must not say it stays for inspection
    let mut target = target;
    if let Target::New { job, .. } = &mut target {
        job.removed_on_failure = fresh_dir;
    }
    ctx.progress(10);

    // the installed app is stopped for the copy: a failed adoption starts it again
    let app_ran = !new_stack && stack_running(a, stack).await.unwrap_or(false);

    // the old instance off for good, then the files
    let mut undo = Undo::default();
    if let Err(e) = neutralize(a, ctx, &r, &mut undo).await {
        ctx.log(&format!("{e}: turning the source on again"));
        restore_source(a, ctx, &undo).await;
        return Err(e);
    }
    let written = if req.apply_stignore { apply_stignore_async(a, ctx, &p.folders).await } else { Vec::new() };
    let mut copied: Option<Option<String>> = None;
    if let Err(mut e) = place(a, ctx, who, stack, &layout, target, &home, &new_xml, &mut copied).await {
        ctx.log(&format!("adoption failed ({e}): rolling back"));
        // a stopped task still puts everything back
        let ctx = &ctx.recovery();
        if new_stack && fresh_dir {
            // the stack this adoption installed goes again (its folder, the copied home in
            // it, the share permission entries it added), once it surely does not run: a
            // leftover would start later with a new device id next to the old instance
            if let Err(why) = discard_new_stack(a, ctx, who, stack, &layout, copied.is_some()).await {
                ctx.log(&format!(
                    "rollback stopped: {why}. The old instance stays off; remove the stack {stack} in Apps, then turn the old instance on again if needed"
                ));
                return Err(format!("{e}; the new stack {stack} could not be removed ({why}): the old instance stays off"));
            }
            copied = None;
        } else if new_stack {
            e = format!("{e}; the stack {stack} stays: remove it in Apps");
        }
        if let Some(aside) = copied {
            // the adopted home may only go, and the old instance come back, once the app is
            // surely stopped: two instances with one device id must never run
            let stop = compose_run(&a.docker, ctx, stack, &layout, ComposeAction::Stop).await;
            let running = stack_running(a, stack).await;
            if let Err(why) = rollback_allowed(&stop, &running) {
                ctx.log(&format!(
                    "rollback stopped: {why}. The adopted home stays in {dest} and the old instance stays off; stop {stack} by hand, then turn the old instance on again if needed"
                ));
                return Err(format!("{e}; {stack} could not be stopped for the rollback ({why}): the old instance stays off"));
            }
            if !a.docker.dry {
                let (root, log, d2) = (a.docker.root.clone(), ctx.clone(), dest.clone());
                let _ = blocking(move || {
                    put_back(&root, &|m| log.log(m), &d2, aside.as_deref());
                    Ok(())
                })
                .await;
            }
        }
        if !written.is_empty() {
            let (root, log, w) = (a.docker.root.clone(), ctx.clone(), written.clone());
            let _ = blocking(move || {
                restore_stignore(&root, &|m| log.log(m), &w);
                Ok(())
            })
            .await;
        }
        if app_ran {
            // never with the adopted home still in place: the old instance comes back below
            let (root, h, d2) = (a.docker.root.clone(), home.clone(), dest.clone());
            if blocking(move || Ok(holds_identity(&root, &h, &d2))).await.unwrap_or(true) {
                ctx.log(&format!("{stack} stays stopped: {dest} still holds the identity of the old instance"));
            } else {
                match compose_run(&a.docker, ctx, stack, &layout, ComposeAction::Up).await {
                    Ok(()) => ctx.log(&format!("restored: {stack} started again")),
                    Err(e2) => ctx.log(&format!("warning: {stack} not started again: {e2}")),
                }
            }
        }
        restore_source(a, ctx, &undo).await;
        return Err(e);
    }
    ctx.progress(80);
    rescan(a, ctx, stack, &p.folders).await;
    after_adoption(a, ctx, stack, &r, &home).await;
    ctx.progress(100);
    ctx.log(&format!("{} adopted as {stack}", r.candidate.name));
    Ok(())
}

/// Whether a failed adoption may put the app's previous home back and turn the old
/// instance on again: only when the app was stopped and none of its containers runs.
fn rollback_allowed(stop: &Result<(), String>, running: &Result<bool, String>) -> Result<(), String> {
    match (stop, running) {
        (Err(e), _) => Err(format!("the stop failed: {e}")),
        (_, Err(e)) => Err(format!("whether it still runs is unknown: {e}")),
        (_, Ok(true)) => Err("a container of it still runs".into()),
        (Ok(()), Ok(false)) => Ok(()),
    }
}

/// The rollback of an adoption into a new stack: the stack it installed goes (its folder
/// with the copied home, the folders and share permission entries it added, its route).
/// When the app may have started (`started`: the home was copied, `up` may have run), only
/// once it is surely stopped.
async fn discard_new_stack(a: &Arc<AppsSvc>, ctx: &TaskCtx, who: &str, stack: &str, layout: &Layout, started: bool) -> Result<(), String> {
    let (root, dir) = (a.docker.root.clone(), layout.stack(stack));
    if !blocking(move || Ok(std::fs::symlink_metadata(real_in(&root, &dir)).is_ok())).await? {
        // the install stopped before it made the stack's folder
        return Ok(());
    }
    if started {
        let stop = compose_run(&a.docker, ctx, stack, layout, ComposeAction::Stop).await;
        let running = stack_running(a, stack).await;
        rollback_allowed(&stop, &running)?;
    }
    ctx.log(&format!("removing the stack {stack} the adoption installed"));
    crate::apps::discard_install(a, ctx, who, stack, layout).await
}

/// A container of the stack runs.
async fn stack_running(a: &AppsSvc, stack: &str) -> Result<bool, String> {
    if a.docker.dry {
        return Ok(false);
    }
    let cs = a.docker.containers().await.map_err(|e| e.2)?;
    let layout = a.docker.layout();
    Ok(cs.iter().any(|c| rynas_docker::model::rynas_stack(c, layout.as_ref()) == Some(stack) && c.c.state == ContainerState::Running))
}

/// After a successful adoption: the old container goes (never its volumes), a compose
/// project of another tool is reported (log and notification), and the old home is
/// remembered so that the live loop stops any other instance with it or its device id.
async fn after_adoption(a: &AppsSvc, ctx: &TaskCtx, stack: &str, r: &Resolved, home: &str) {
    if r.candidate.source.kind == AdoptSourceKind::Container {
        let name = r.candidate.source.id.clone().unwrap_or_default();
        ctx.log(&format!("removing the old container {name} (its volumes and folders stay)"));
        if let Err(e) = run(a, ctx, Cmd::new("docker").args(["rm", &name])).await {
            ctx.log(&format!("warning: {name} not removed: {e}; it stays stopped with restart policy no"));
        }
        if let Some(c) = &r.compose {
            let dir = c.working_dir.clone().unwrap_or_else(|| "-".into());
            ctx.log(&format!(
                "warning: {name} came from the compose project {} ({dir}) of another tool: remove that project there, or a compose up starts a second instance with the same device id",
                c.project
            ));
            if let Some(l) = live::get() {
                l.compose_leftover(stack, &c.project, &dir);
            }
        }
    }
    let (root, h) = (a.docker.root.clone(), home.to_string());
    let identity = blocking(move || {
        let canon = std::fs::canonicalize(real_in(&root, &h)).map_err(|e| e.to_string())?;
        let pem = config::home_file(&canon, "cert.pem").and_then(|p| std::fs::read_to_string(p).ok()).unwrap_or_default();
        Ok(config::cert_identity(&pem))
    })
    .await
    .ok()
    .flatten();
    if let Some(l) = live::get() {
        l.guard_adopted(stack, live::AdoptedGuard {
            home: home.to_string(),
            device_short: identity.as_ref().map(|i| i.0.clone()).unwrap_or_default(),
            cert_sha256: identity.map(|i| i.1).unwrap_or_default(),
        });
    }
}

/// Installs or stops the app, copies the home in, starts it. `copied` is set once the home
/// is in place (with the previous home kept aside, if any).
#[allow(clippy::too_many_arguments)]
async fn place(
    a: &Arc<AppsSvc>,
    ctx: &TaskCtx,
    who: &str,
    stack: &str,
    layout: &Layout,
    target: Target,
    home: &str,
    xml: &str,
    copied: &mut Option<Option<String>>,
) -> Result<(), String> {
    let copy = |owner: (u32, u32), dest: String| {
        let (root, dry, log, h, x) = (a.docker.root.clone(), a.docker.dry, ctx.clone(), home.to_string(), xml.to_string());
        blocking(move || copy_home(&root, dry, &|m| log.log(m), &h, &dest, &x, owner))
    };
    match target {
        Target::Existing { job, owner, dest } => {
            ctx.log(&format!("{stack} is installed: stopping it to put the adopted home in"));
            compose_run(&a.docker, ctx, stack, layout, ComposeAction::Stop).await?;
            *copied = Some(copy(owner, dest).await?);
            crate::apps::share_set_task(a, ctx, who, *job).await
        }
        Target::New { job, dest } => {
            crate::apps::install_task(a, ctx, *job).await?;
            let d = on_disk(a).await?.into_iter().find(|d| d.stack == stack).ok_or("the installed stack is missing")?;
            let (owner, _) = owner_and_home(layout, stack, &d.env);
            *copied = Some(copy(owner, dest).await?);
            ctx.log("starting the app");
            compose_run(&a.docker, ctx, stack, layout, ComposeAction::Up).await?;
            a.docker.changed();
            Ok(())
        }
    }
}

/// The older catalogue layout: update to the share set in place; the update moves each
/// folder from `/data/...` to `/shares/<share>/...` ([`move_data_folders`]).
async fn adopt_app_layout(a: &Arc<AppsSvc>, ctx: &TaskCtx, stack: &str, p: &SyncthingAdoptPreview, stignore: bool) -> Result<(), String> {
    let (job, plan) = a.prepare_update_job(stack, &AppUpdateRequest::default()).await.map_err(|e| e.2)?;
    let written = if stignore { apply_stignore_async(a, ctx, &p.folders).await } else { Vec::new() };
    ctx.log(&format!("updating {stack} from {} to {} (the share moves to /shares)", plan.from_version, plan.to_version));
    if let Err(e) = crate::apps::update_task(&a.docker, ctx, job).await {
        let (root, log) = (a.docker.root.clone(), ctx.clone());
        let _ = blocking(move || {
            restore_stignore(&root, &|m| log.log(m), &written);
            Ok(())
        })
        .await;
        return Err(e);
    }
    ctx.progress(100);
    ctx.log(&format!("{stack} uses /shares now"));
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// the update from the older layout
// ---------------------------------------------------------------------------------------------

/// An update of the entry from 1.x to 2.x or later: its folders move from `/data`.
pub(crate) fn needs_folder_move(app: &str, from: &str, to: &str) -> bool {
    app == APP_ID && major(from) == Some(1) && major(to).is_some_and(|m| m >= 2)
}

/// A folder path of the older layout → its path below the share set item `name`, and the
/// part below `/data`.
fn data_move(path: &str, name: &str) -> Option<(String, String)> {
    let rel = config::under(path.trim_end_matches('/'), OLD_DATA)?;
    Some((config::join(&format!("{TARGET}/{name}"), &rel), rel))
}

/// After an update from 1.x: every folder below `/data` gets its path below
/// `/shares/<name>`, paused when its marker is not verified on the host, then the others are
/// rescanned. Failures are warnings: the update stays done, the folders stay paused or in
/// error (Syncthing deletes nothing for a folder whose path or marker is missing).
pub(crate) async fn move_data_folders(s: &Arc<DockerSvc>, ctx: &TaskCtx, stack: &str, layout: &Layout, env_text: &str) {
    let env = rynas_apps::render::parse_env(env_text);
    let item = env
        .get("SYNC_SHARES")
        .and_then(|v| rynas_apps::render::decode_share_set(v).ok())
        .and_then(|v| v.into_iter().next());
    let Some(item) = item else {
        ctx.log("no shared folder in the new share set: the folders below /data stay as they are");
        return;
    };
    let host = stack_path(&layout.stack(stack), &item.path);
    if s.dry {
        ctx.log(&format!("moving the Syncthing folders from {OLD_DATA} to {TARGET}/{} (dry system: not done)", item.name));
        return;
    }
    let warn = |e: String| {
        ctx.log(&format!(
            "warning: the folders below {OLD_DATA} were not moved ({e}): they stay paused or in error until their path is changed in Syncthing"
        ))
    };
    let rest = match api_of_env(env_text).and_then(Rest::new) {
        Ok(r) => r,
        Err(e) => return warn(e),
    };
    if let Err(e) = rest.wait(ctx).await {
        return warn(e);
    }
    let folders = match rest.folders().await {
        Ok(f) => f,
        Err(e) => return warn(e),
    };
    let mut moved = Vec::new();
    for f in &folders {
        let get = |k: &str| f.get(k).and_then(serde_json::Value::as_str).unwrap_or("").to_string();
        let (id, path) = (get("id"), get("path"));
        let Some((new_path, rel)) = data_move(&path, &item.name) else { continue };
        let marker = Some(get("markerName")).filter(|m| !m.is_empty()).unwrap_or_else(|| config::DEFAULT_MARKER.into());
        let verified = marker_state(&s.root, &config::join(&host, &rel), &marker, &id) == MarkerState::Verified;
        let mut body = serde_json::json!({ "path": new_path });
        if !verified {
            body["paused"] = true.into();
        }
        match rest.patch_folder(&id, &body).await {
            Ok(()) => {
                ctx.log(&format!("folder {id}: {path} → {new_path}{}", if verified { "" } else { " (paused: marker not verified)" }));
                let was_paused = f.get("paused").and_then(serde_json::Value::as_bool).unwrap_or(false);
                if verified && !was_paused {
                    moved.push(id);
                }
            }
            Err(e) => warn(format!("folder {id}: {e}")),
        }
    }
    for id in moved {
        match rest.scan(&id).await {
            Ok(()) => ctx.log(&format!("rescan of {id} asked")),
            Err(e) => ctx.log(&format!("warning: rescan of {id}: {e}")),
        }
    }
}

pub fn router(st: AppsState) -> Router {
    Router::new()
        .route("/v1/syncthing/adopt/preview", post(preview_post))
        .route("/v1/syncthing/adopt", post(adopt_post))
        .route("/v1/syncthing", axum::routing::get(live::state_get))
        .route("/v1/syncthing/folders/{id}/{action}", post(live::folder_post))
        .route("/v1/syncthing/settings", axum::routing::get(live::settings_get).put(live::settings_put))
        .with_state(st)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn small_helpers() {
        assert_eq!(enc("a b/c"), "a%20b%2Fc");
        assert_eq!(stack_path("/v/docker/stacks/st/", "./state"), "/v/docker/stacks/st/state");
        assert_eq!(stack_path("/x", "/abs"), "/abs");
        let f = AdoptFolder { id: "a".into(), new_path: Some("/shares/x".into()), ..Default::default() };
        let g = AdoptFolder { id: "b".into(), will_pause: true, ..Default::default() };
        let h = AdoptFolder { id: "c".into(), ..Default::default() };
        let e = edits_of(&[f, g, h]);
        assert_eq!(e.len(), 2);
        assert!(e[1].pause && e[1].path.is_none());
    }

    #[test]
    fn ports_of_a_host_service() {
        let ss = "tcp   LISTEN 0      4096               *:22000            *:*    users:((\"syncthing\",pid=812,fd=14))\n\
udp   UNCONN 0      0                  *:22000            *:*    users:((\"syncthing\",pid=812,fd=15))\n\
tcp   LISTEN 0      4096       127.0.0.1:8384       0.0.0.0:*    users:((\"syncthing\",pid=812,fd=20))\n\
tcp   LISTEN 0      128          0.0.0.0:22         0.0.0.0:*    users:((\"sshd\",pid=500,fd=3))\n\
udp   UNCONN 0      0               [::]:21027         [::]:*    users:((\"syncthing\",pid=812,fd=16))\n";
        assert_eq!(
            syncthing_listening(ss),
            vec![(22000, PortProtocol::Tcp), (22000, PortProtocol::Udp), (8384, PortProtocol::Tcp), (21027, PortProtocol::Udp)]
        );
        assert_eq!(protocol_of("sctp"), None);
    }

    #[test]
    fn preview_json_never_carries_secrets() {
        let xml = r#"<configuration><device id="AAAAAAA-BBBBBBB" name="laptop"/><gui><address>0.0.0.0:8384</address><apikey>TOPSECRETKEY</apikey><password>hash</password></gui><folder id="f" path="/x"/></configuration>"#;
        let c = config::parse_config(xml).unwrap();
        let p = SyncthingAdoptPreview {
            devices: c.devices.iter().map(|d| AdoptDevice { id_short: d.id.chars().take(7).collect(), name: d.name.clone() }).collect(),
            gui_address: c.gui_address.clone(),
            ..Default::default()
        };
        let j = serde_json::to_string(&p).unwrap();
        assert!(!j.contains("TOPSECRETKEY") && !j.contains("hash") && !j.contains("BBBBBBB"), "{j}");
        assert!(j.contains("AAAAAAA"));
    }

    #[test]
    fn run_as_is_the_owner_of_the_files() {
        let passwd = "root:x:0:0::/root:/bin/sh\nann:x:1026:100::/home/ann:/bin/sh\nbob:x:1027:100::/home/bob:/bin/sh\n";
        let own = |uid| AdoptOwners { uid, gid: 100, others: 0, user: user_of_uid(passwd, uid) };
        let blocking = |v: &[AdoptProblem]| v.iter().filter(|m| m.blocking).count();
        assert_eq!(own(1026).user.as_deref(), Some("ann"));
        assert_eq!(own(0).user, None, "root is no NAS user");
        // the owner of most files, or the request's choice
        let (r, pr) = propose_run_as(AdoptSourceKind::Container, None, Some(&own(1026)), None, passwd);
        assert_eq!((r.as_deref(), blocking(&pr)), (Some("ann"), 0));
        let (r, pr) = propose_run_as(AdoptSourceKind::Path, Some("bob"), Some(&own(1026)), None, passwd);
        assert_eq!((r.as_deref(), blocking(&pr)), (Some("bob"), 0));
        // a uid without a NAS user: a problem with the remap hint
        let (r, pr) = propose_run_as(AdoptSourceKind::Service, None, Some(&own(2001)), None, passwd);
        assert_eq!(r, None);
        assert!(
            pr.iter().any(|m| m.code == AdoptProblemCode::UidNotNasUser && m.blocking && m.fields["uid"] == "2001" && m.message.contains("ownership remap")),
            "{pr:?}"
        );
        // a bad choice
        let (_, pr) = propose_run_as(AdoptSourceKind::Path, Some("root"), None, None, passwd);
        assert_eq!(blocking(&pr), 1);
        // the installed app's user is the proposal, the apps' account included
        let (r, pr) = propose_run_as(AdoptSourceKind::Container, None, Some(&own(1026)), Some(("syncthing", None)), passwd);
        assert_eq!((r.as_deref(), blocking(&pr)), (Some(RUN_AS_APPS), 0), "{pr:?}");
        let (r, pr) = propose_run_as(AdoptSourceKind::Container, None, Some(&own(1027)), Some(("syncthing", Some("ann"))), passwd);
        assert_eq!((r.as_deref(), blocking(&pr)), (Some("ann"), 0));
        // another choice than the installed user is refused
        let (_, pr) = propose_run_as(AdoptSourceKind::Container, Some("bob"), None, Some(("syncthing", Some("ann"))), passwd);
        assert!(
            pr.iter().any(|m| m.code == AdoptProblemCode::InstalledUserDiffers && m.fields["stack"] == "syncthing" && m.fields["user"] == "ann"),
            "{pr:?}"
        );
        // the apps' account is no field: the interface names it
        let (_, pr) = propose_run_as(AdoptSourceKind::Container, Some("bob"), None, Some(("syncthing", None)), passwd);
        assert!(pr.iter().any(|m| m.code == AdoptProblemCode::InstalledUserDiffers && !m.fields.contains_key("user")), "{pr:?}");
        // a file owner other than the app's user: something to know, with the owner
        let (_, pr) = propose_run_as(AdoptSourceKind::Path, Some("bob"), Some(&own(1026)), None, passwd);
        let o = pr.iter().find(|m| m.code == AdoptProblemCode::OwnerDiffers).expect("owner line");
        assert!(!o.blocking);
        assert_eq!((o.fields["owner"].as_str(), o.fields["user"].as_str()), ("ann", "bob"));
        let (_, pr) = propose_run_as(AdoptSourceKind::Container, Some(RUN_AS_APPS), None, Some(("syncthing", Some("ann"))), passwd);
        assert_eq!(blocking(&pr), 1);
        // the apps' account chosen explicitly stays chosen
        let (r, pr) = propose_run_as(AdoptSourceKind::Path, Some(RUN_AS_APPS), Some(&own(1026)), None, passwd);
        assert_eq!((r.as_deref(), blocking(&pr)), (Some(RUN_AS_APPS), 0));
        assert_eq!(app_user(r.as_deref()), None);
        assert_eq!(app_user(Some("ann")), Some("ann"));
        // nothing to go by: the apps' account
        let (r, _) = propose_run_as(AdoptSourceKind::Path, None, None, None, passwd);
        assert_eq!(r.as_deref(), Some(RUN_AS_APPS));
        // the older layout keeps the apps' account
        let (r, pr) = propose_run_as(AdoptSourceKind::App, None, Some(&own(1026)), Some(("syncthing", None)), passwd);
        assert_eq!((r.as_deref(), blocking(&pr)), (Some(RUN_AS_APPS), 0));
    }

    #[test]
    fn a_rollback_never_runs_two_instances() {
        assert_eq!(rollback_allowed(&Ok(()), &Ok(false)), Ok(()));
        // the app could not be stopped, still runs, or nobody knows: no put back, no restart
        assert!(rollback_allowed(&Err("compose stop failed".into()), &Ok(false)).unwrap_err().contains("stop failed"));
        assert!(rollback_allowed(&Ok(()), &Ok(true)).unwrap_err().contains("still runs"));
        assert!(rollback_allowed(&Ok(()), &Err("engine down".into())).unwrap_err().contains("unknown"));
    }

    #[test]
    fn the_stack_never_takes_the_name_of_the_source_compose_project() {
        let req = |stack: Option<&str>| SyncthingAdoptRequest {
            source: AdoptSourceRef { kind: AdoptSourceKind::Container, id: Some("old".into()), path: None },
            stack: stack.map(str::to_string),
            ..Default::default()
        };
        let preview = |project: Option<&str>, installed: Option<&str>| SyncthingAdoptPreview {
            compose: project.map(|p| AdoptCompose { project: p.into(), working_dir: Some("/data/compose/3".into()) }),
            installed: installed.map(str::to_string),
            ..Default::default()
        };
        // the default name, or the next free one when another tool's project has it
        assert_eq!(target_stack(&req(None), &preview(None, None)), Ok("syncthing".into()));
        assert_eq!(target_stack(&req(None), &preview(Some("old-st"), None)), Ok("syncthing".into()));
        assert_eq!(target_stack(&req(None), &preview(Some("syncthing"), None)), Ok("syncthing-2".into()));
        // a name asked for, or the installed app, with that name: refused
        assert_eq!(target_stack(&req(Some("sync")), &preview(Some("syncthing"), None)), Ok("sync".into()));
        let e = target_stack(&req(Some("sync")), &preview(Some("sync"), None)).unwrap_err();
        assert_eq!((e.code, e.blocking, e.fields["stack"].as_str()), (AdoptProblemCode::StackIsSourceProject, true, "sync"));
        assert!(target_stack(&req(None), &preview(Some("syncthing"), Some("syncthing"))).is_err());
        assert_eq!(target_stack(&req(None), &preview(Some("old"), Some("syncthing"))), Ok("syncthing".into()));
        // the older layout lands in its own stack
        let app = SyncthingAdoptRequest { source: AdoptSourceRef { kind: AdoptSourceKind::App, id: Some("st".into()), path: None }, ..Default::default() };
        assert_eq!(target_stack(&app, &preview(None, Some("st"))), Ok("st".into()));
    }

    #[test]
    fn preview_lines_are_codes_with_fields() {
        let p = problem(AdoptProblemCode::ProcessUsesHome, true, &[("pid", "812")], "a Syncthing process (pid 812) runs".into());
        let js = serde_json::to_value(&p).unwrap();
        assert_eq!(js["code"], "process_uses_home");
        assert_eq!(js["fields"]["pid"], "812");
        // a code from a newer server: known as unknown, its English kept
        let newer: AdoptProblem = serde_json::from_value(serde_json::json!({"code": "something_new", "message": "x"})).unwrap();
        assert_eq!((newer.code, newer.blocking, newer.message.as_str()), (AdoptProblemCode::Unknown, false, "x"));
    }

    #[test]
    fn home_copy_never_follows_a_link_swapped_in() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let owner = me(root);
        let home = root.join("old");
        std::fs::create_dir_all(home.join("index-v2/sub")).unwrap();
        std::fs::write(home.join("cert.pem"), "c").unwrap();
        std::fs::write(home.join("key.pem"), "k").unwrap();
        std::fs::write(home.join("index-v2/main.db"), "db").unwrap();
        std::fs::write(home.join("index-v2/sub/wal"), "w").unwrap();
        // a user's links to files and folders out of the home (/etc/shadow and the like)
        std::fs::write(root.join("secret"), "s").unwrap();
        std::fs::create_dir_all(root.join("private")).unwrap();
        std::fs::write(root.join("private/x"), "x").unwrap();
        std::os::unix::fs::symlink(root.join("secret"), home.join("index-v2/shadow")).unwrap();
        std::os::unix::fs::symlink(root.join("private"), home.join("index-v2/dir")).unwrap();
        copy_home(root, false, &|_| {}, "/old", "/app/config", "<configuration/>", owner).unwrap();
        let dst = root.join("app/config/index-v2");
        assert_eq!(std::fs::read_to_string(dst.join("main.db")).unwrap(), "db");
        assert_eq!(std::fs::read_to_string(dst.join("sub/wal")).unwrap(), "w");
        assert!(std::fs::symlink_metadata(dst.join("shadow")).is_err(), "a link to a file stays behind");
        assert!(std::fs::symlink_metadata(dst.join("dir")).is_err(), "a link to a folder stays behind");
        // the database folder itself a link: not copied
        let tmp2 = tempfile::tempdir().unwrap();
        let root2 = tmp2.path();
        std::fs::create_dir_all(root2.join("old")).unwrap();
        std::fs::write(root2.join("old/cert.pem"), "c").unwrap();
        std::fs::write(root2.join("old/key.pem"), "k").unwrap();
        std::os::unix::fs::symlink(root2.join("private"), root2.join("old/index-v2")).unwrap();
        std::fs::create_dir_all(root2.join("private")).unwrap();
        copy_home(root2, false, &|_| {}, "/old", "/app/config", "<configuration/>", owner).unwrap();
        assert!(std::fs::symlink_metadata(root2.join("app/config/index-v2")).is_err());
        // a key file a link inside the home is read along its target, from the home's
        // descriptor; a link out of it is refused
        let src = std::fs::canonicalize(&home).unwrap();
        std::fs::create_dir_all(home.join("keys")).unwrap();
        std::fs::write(home.join("keys/https-key.pem"), "hk").unwrap();
        std::os::unix::fs::symlink("keys/https-key.pem", home.join("https-key.pem")).unwrap();
        std::os::unix::fs::symlink(src.join("keys/https-key.pem"), home.join("abs.pem")).unwrap();
        std::os::unix::fs::symlink(root.join("secret"), home.join("out.pem")).unwrap();
        std::os::unix::fs::symlink("../secret", home.join("up.pem")).unwrap();
        let dir = open_home(&src).unwrap();
        let read = |name: &str| open_home_file(&dir, &src, name).map(|f| std::io::read_to_string(f).unwrap());
        assert_eq!(read("cert.pem").unwrap(), "c");
        assert_eq!(read("https-key.pem").unwrap(), "hk");
        assert_eq!(read("abs.pem").unwrap(), "hk");
        assert!(read("out.pem").is_err());
        assert!(read("up.pem").is_err());
        // a folder above the home swapped for a link after the home was looked up: refused,
        // never followed to another home
        let other = root.join("other-home");
        std::fs::create_dir_all(&other).unwrap();
        std::fs::rename(&home, root.join("moved")).unwrap();
        std::os::unix::fs::symlink(&other, &home).unwrap();
        // (a link opened with O_NOFOLLOW and O_DIRECTORY: ENOTDIR, or ELOOP)
        let e = open_home(&src).unwrap_err().raw_os_error();
        assert!(matches!(e, Some(libc::ENOTDIR | libc::ELOOP)), "{e:?}");
    }

    #[test]
    fn a_link_in_the_home_names_a_path_inside_it() {
        let home = Path::new("/h/ann/.local/state/syncthing");
        let v = |t: &str| link_in_home(home, Path::new(t)).map(|p| p.join("/"));
        assert_eq!(v("cert.pem").as_deref(), Some("cert.pem"));
        assert_eq!(v("./keys/../keys/key.pem").as_deref(), Some("keys/key.pem"));
        assert_eq!(v("/h/ann/.local/state/syncthing/keys/key.pem").as_deref(), Some("keys/key.pem"));
        assert_eq!(v("../syncthing/cert.pem"), None);
        assert_eq!(v("/h/bob/cert.pem"), None);
        assert_eq!(v("/h/ann/.local/state/syncthing"), None);
        assert_eq!(v("keys/.."), None);
    }

    #[test]
    fn compose_project_of_a_container() {
        let js: serde_json::Value = serde_json::from_str(
            r#"[{"Config":{"Labels":{"com.docker.compose.project":"old","com.docker.compose.project.working_dir":"/opt/old"}}}]"#,
        )
        .unwrap();
        assert_eq!(compose_of(&js), Some(AdoptCompose { project: "old".into(), working_dir: Some("/opt/old".into()) }));
        assert_eq!(compose_of(&serde_json::json!({"Config": {"Labels": {}}})), None);
        assert_eq!(compose_of(&serde_json::json!({"Config": {"Labels": null}})), None);
    }

    #[test]
    fn foreign_folders_are_found_below_the_folder() {
        let tmp = tempfile::tempdir().unwrap();
        let d = tmp.path();
        std::fs::create_dir_all(d.join("2024/trip/@eaDir/x")).unwrap();
        std::fs::create_dir_all(d.join("#snapshot")).unwrap();
        std::fs::write(d.join(".streams"), "a file, not a folder").unwrap();
        assert_eq!(foreign_dirs(d, None), Some(BTreeSet::from(["#snapshot".to_string(), "@eaDir".to_string()])));
        assert_eq!(foreign_dirs(&d.join("2024/trip/@eaDir"), None), Some(BTreeSet::new()));
        // out of time: nothing proven absent, so the proposal keeps every such line
        let past = std::time::Instant::now();
        assert_eq!(foreign_dirs(d, Some(past)), None);
        let found = foreign_dirs(d, Some(past));
        let p = config::clean_stignore("@eaDir\n#snapshot\n", &|n| found.as_ref().is_none_or(|f| f.contains(n))).unwrap();
        assert!(p.removed.is_empty() && p.after.starts_with("@eaDir\n#snapshot\n"), "{p:?}");
    }

    #[test]
    fn stignore_changes_go_back_after_a_failure() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::create_dir_all(root.join("vol1/photos")).unwrap();
        std::fs::write(root.join("vol1/photos/.stignore"), "(?d)#recycle\n").unwrap();
        let log = |_: &str| {};
        restore_stignore(root, &log, &[("/vol1/photos".into(), "@eaDir\n".into()), ("/vol1/gone".into(), "x".into())]);
        assert_eq!(std::fs::read_to_string(root.join("vol1/photos/.stignore")).unwrap(), "@eaDir\n");
    }

    #[test]
    fn one_adoption_at_a_time() {
        let s = take_slot().unwrap();
        assert!(take_slot().is_err());
        drop(s);
        drop(take_slot().unwrap());
    }

    #[test]
    fn installed_items_are_kept() {
        let it = |n: &str, p: &str| ShareSetItem { name: n.into(), path: p.into(), follow: false };
        let existing = vec![it("sync", "./sync"), it("photos", "/vol1/photos")];
        let new = vec![it("photos", "/vol1/photos"), it("pics", "/vol1/photos/"), it("docs", "/vol1/docs")];
        assert_eq!(merge_share_items(existing, new), [it("sync", "./sync"), it("photos", "/vol1/photos"), it("docs", "/vol1/docs")]);
    }

    #[test]
    fn the_folder_move_of_the_older_layout() {
        assert!(needs_folder_move("syncthing", "1.0.0", "2.0.0"));
        assert!(needs_folder_move("syncthing", "1.4.2", "3.0.0"));
        assert!(!needs_folder_move("syncthing", "2.0.0", "2.1.0"));
        assert!(!needs_folder_move("immich", "1.0.0", "2.0.0"));
        assert_eq!(data_move("/data/photos/2024", "sync"), Some(("/shares/sync/photos/2024".into(), "photos/2024".into())));
        assert_eq!(data_move("/data", "sync"), Some(("/shares/sync".into(), String::new())));
        assert_eq!(data_move("/database", "sync"), None);
        assert_eq!(data_move("/var/syncthing/Sync", "sync"), None);
    }

    fn me(p: &Path) -> (u32, u32) {
        let m = std::fs::metadata(p).unwrap();
        (m.uid(), m.gid())
    }

    #[test]
    fn stignore_is_written_in_place_and_never_through_a_link() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::create_dir_all(root.join("vol1/photos")).unwrap();
        let f = root.join("vol1/photos/.stignore");
        std::fs::write(&f, "@eaDir\n").unwrap();
        std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o640)).unwrap();
        write_stignore(root, "/vol1/photos", "(?d)#recycle\n").unwrap();
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "(?d)#recycle\n");
        assert_eq!(std::fs::metadata(&f).unwrap().permissions().mode() & 0o777, 0o640);
        // a link as the file, and a link on the way
        std::fs::create_dir_all(root.join("vol1/other")).unwrap();
        std::fs::write(root.join("secret"), "keep").unwrap();
        std::os::unix::fs::symlink(root.join("secret"), root.join("vol1/other/.stignore")).unwrap();
        assert!(write_stignore(root, "/vol1/other", "x").is_err());
        std::os::unix::fs::symlink(root.join("vol1/photos"), root.join("vol1/via")).unwrap();
        assert!(write_stignore(root, "/vol1/via", "x").is_err());
        assert_eq!(std::fs::read_to_string(root.join("secret")).unwrap(), "keep");
    }

    #[test]
    fn home_copy_checks_identity_files_and_places() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let owner = me(root);
        let home = root.join("old");
        std::fs::create_dir_all(home.join("index-v2")).unwrap();
        std::fs::write(home.join("cert.pem"), "c").unwrap();
        std::fs::write(home.join("index-v2/main.db"), "db").unwrap();
        std::fs::write(root.join("elsewhere.pem"), "k").unwrap();
        std::os::unix::fs::symlink(root.join("elsewhere.pem"), home.join("key.pem")).unwrap();
        let log = |_: &str| {};
        // key.pem is a link out of the home: refused before anything moves
        std::fs::create_dir_all(root.join("app/config")).unwrap();
        std::fs::write(root.join("app/config/config.xml"), "previous").unwrap();
        let e = copy_home(root, false, &log, "/old", "/app/config", "<configuration/>", owner).unwrap_err();
        assert!(e.contains("key.pem"), "{e}");
        assert_eq!(std::fs::read_to_string(root.join("app/config/config.xml")).unwrap(), "previous");
        // a link inside the home is fine; the previous home goes aside
        std::fs::remove_file(home.join("key.pem")).unwrap();
        std::fs::create_dir_all(home.join("keys")).unwrap();
        std::fs::write(home.join("keys/key.pem"), "k").unwrap();
        std::os::unix::fs::symlink("keys/key.pem", home.join("key.pem")).unwrap();
        let aside = copy_home(root, false, &log, "/old", "/app/config", "<configuration/>", owner).unwrap().expect("aside");
        let dst = root.join("app/config");
        assert!(std::fs::symlink_metadata(dst.join("key.pem")).unwrap().is_file());
        assert_eq!(std::fs::metadata(dst.join("key.pem")).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(std::fs::read_to_string(dst.join("index-v2/main.db")).unwrap(), "db");
        assert_eq!(std::fs::read_to_string(dst.join("config.xml")).unwrap(), "<configuration/>");
        assert_eq!(std::fs::read_to_string(real_in(root, &aside).join("config.xml")).unwrap(), "previous");
        // the old home is untouched
        assert!(std::fs::symlink_metadata(home.join("key.pem")).unwrap().file_type().is_symlink());
        assert!(holds_identity(root, "/old", "/app/config"));
        // put back after a failure: the app may start again
        put_back(root, &log, "/app/config", Some(&aside));
        assert!(!holds_identity(root, "/old", "/app/config"));
        assert_eq!(std::fs::read_to_string(dst.join("config.xml")).unwrap(), "previous");
        // the source is the destination, or inside it
        assert!(copy_home(root, false, &log, "/app/config", "/app/config", "x", owner).unwrap_err().contains("inside it"));
        std::fs::create_dir_all(root.join("app/config/sub")).unwrap();
        assert!(copy_home(root, false, &log, "/app/config/sub", "/app/config", "x", owner).unwrap_err().contains("inside it"));
        assert!(copy_conflict(root, "/old", "/app/config").is_none());
    }
}