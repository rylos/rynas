//! Where the Surveillance plugin records (`docs/surveillance/01-architecture.md` §6, §11;
//! D-SV-STORE, D-SV-STOREDEF, D-SV-SHARE; package I of `docs/surveillance/v2-work-packages.md`).
//!
//! - `GET /v1/surveillance/storage` (administrators) → [`StorageChoice`]: the chosen volume,
//!   the data volumes to choose from (the mounted rynas volumes, `/<name>` btrfs top levels as
//!   [`crate::places`] lists them; never the system volume) with the one with the most free
//!   space suggested, and whether the chosen folder already holds recordings.
//! - `PUT /v1/surveillance/storage` [`StorageSet`] → `/<volume>/@surveillance` is made ready:
//!   on btrfs a subvolume (`btrfs subvolume create`, then `chattr +C` before any file, so every
//!   recording is NOCOW: [`rynas_storage::subvol::create_commands`] with `nocow`), elsewhere a
//!   plain folder; owner root, mode 0750, ACL `u:rynas-surveillance:rwx` and the same default
//!   ACL (owned by the plugin's user when the file system has no ACLs); the plugin's unit gets
//!   the folder as `ReadWritePaths=` in the drop-in [`DROPIN`] (`systemctl daemon-reload`); the
//!   choice is kept in `<state>/surveillance/storage.json` ([`STATE_FILE`]) and handed to the
//!   plugin in [`STORAGE_FILE`] (root 0644, replaced atomically, the revision grows); a running
//!   plugin is restarted (`systemctl try-restart`: its sandbox needs the new path), a stopped one
//!   reads the file when its socket starts it. Another volume is refused with 409 while the
//!   chosen folder holds recordings (moving them comes later).
//! - rynasd's start ([`init`]) writes [`STORAGE_FILE`] again from the state (`/run` is empty
//!   after a boot).
//!
//! **Snapshots and backups.** `@surveillance` is a subvolume of its own: a btrfs snapshot of the
//! volume's top level or of any share never contains it (snapshots stop at nested
//! subvolumes), and no rynas snapshot schedule targets a subvolume by itself: schedules and
//! replication name shares, and `@`-names are no share or subvolume a user can pick
//! (`rynas_api_types::validate::subvolume_name` refuses them; `rynas_services::folders` hides
//! them from folder pickers). Backup sources are shares and folders the user picks; only a
//! backup whose source is the whole volume folder (`/volume1`) would walk into it, which is
//! the user's explicit choice. Hidden by default (D-SV-SHARE): no share is made here.
//!
//! **`--dry-system`** (the bench): no btrfs, ACL, ownership, drop-in or systemctl; the volumes
//! are the `volume<N>` folders below the dry root and the folder is a plain one there; the
//! state and the storage file are written below the dry root as on a real system.

use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use axum::Json;
use axum::Router;
use axum::http::{HeaderMap, StatusCode};
use axum::routing::get;
use rynas_api_types::error_codes;
use rynas_api_types::storage::{SubvolumeSettings, VolumePlace, volume_dir};
use rynas_api_types::surveillance::internal::{STORAGE_FILE, StorageFile};
use rynas_api_types::surveillance::{PLUGIN_USER, StorageChoice, StorageSet, StorageVolume};
use rynas_tasks::Cmd;
use serde::{Deserialize, Serialize};

use super::{audit, now_ms, svc};
use crate::ops::{Error, Res};

/// The recordings folder's name on its volume.
pub const SUBVOLUME: &str = "@surveillance";
/// The plugin unit's drop-in that lets it write the recordings folder.
pub const DROPIN: &str = "/etc/systemd/system/rynas-surveillanced.service.d/50-rynas-storage.conf";
/// The choice, below rynasd's state folder for the plugin (`<state>/surveillance/`).
pub const STATE_FILE: &str = "storage.json";
/// The plugin's unit.
const UNIT: &str = "rynas-surveillanced.service";
/// Folders [`has_recordings`] reads at most (a recordings tree is `camera/role/YYYY/MM/DD`).
const WALK_MAX: usize = 200_000;

/// The kept choice (`<state>/surveillance/storage.json`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct Chosen {
    pub volume: String,
    /// `/<volume>/@surveillance`.
    pub path: String,
}

/// What the routes and the start need: the configuration root (`/`, or the dry root), rynasd's
/// state folder and whether this is a dry system.
#[derive(Debug)]
pub struct Ctx {
    pub root: PathBuf,
    pub state: PathBuf,
    pub dry: bool,
    /// One change at a time.
    lock: tokio::sync::Mutex<()>,
}

impl Ctx {
    pub fn new(root: &Path, state: &Path, dry: bool) -> Self {
        Self { root: root.to_path_buf(), state: state.to_path_buf(), dry, lock: tokio::sync::Mutex::new(()) }
    }

    fn state_file(&self) -> PathBuf {
        super::state_dir(&self.state).join(STATE_FILE)
    }

    fn run_file(&self) -> PathBuf {
        rynas_docker::under(&self.root, STORAGE_FILE)
    }

    /// A path of the system as seen from here (below the dry root on a dry system).
    fn local(&self, abs: &str) -> PathBuf {
        rynas_docker::under(&self.root, abs)
    }
}

static CTX: OnceLock<Arc<Ctx>> = OnceLock::new();

fn ctx() -> Res<Arc<Ctx>> {
    CTX.get().cloned().ok_or_else(|| Error::new(StatusCode::SERVICE_UNAVAILABLE, error_codes::BACKEND_UNAVAILABLE, "the recordings storage is not managed by this rynasd".into()))
}

/// rynasd's start: remembers where things are and writes [`STORAGE_FILE`] again from the
/// state (removes a stale one when nothing is chosen); on a real system the unit's drop-in is
/// put back when it is missing or differs (a purged and reinstalled plugin). Blocking, small.
pub fn init(root: &Path, state: &Path, dry: bool) {
    let c = CTX.get_or_init(|| Arc::new(Ctx::new(root, state, dry))).clone();
    if let Err(e) = rewrite_run_file(&c) {
        tracing::warn!("surveillance: recordings storage file: {e}");
    }
    if !c.dry
        && let Some(ch) = read_chosen(&c.state_file())
        && let Err(e) = write_dropin(&c, &ch.path, &|l| tracing::info!("surveillance storage: {l}"))
    {
        tracing::warn!("surveillance: recordings folder drop-in: {e}");
    }
}

/// Writes the unit's drop-in for `path` and reloads systemd, unless it already says that.
fn write_dropin(c: &Ctx, path: &str, log: &dyn Fn(&str)) -> Result<(), String> {
    let dropin = c.local(DROPIN);
    let text = dropin_text(path);
    if std::fs::read_to_string(&dropin).is_ok_and(|t| t == text) {
        return Ok(());
    }
    if let Some(dir) = dropin.parent() {
        std::fs::DirBuilder::new().recursive(true).mode(0o755).create(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    write_file(&dropin, text.as_bytes(), 0o644)?;
    log(&format!("{DROPIN} written"));
    run(&["systemctl".into(), "daemon-reload".into()], log)
}

/// The run file from the state ([`init`]).
pub fn rewrite_run_file(c: &Ctx) -> Result<(), String> {
    match read_chosen(&c.state_file()) {
        Some(ch) => write_run_file(&c.run_file(), &ch).map(|_| ()),
        None => match std::fs::remove_file(c.run_file()) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(format!("{}: {e}", c.run_file().display())),
            _ => Ok(()),
        },
    }
}

/// The kept choice, `None` when nothing was chosen (or the file is unreadable).
pub fn read_chosen(path: &Path) -> Option<Chosen> {
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}

fn write_file(path: &Path, data: &[u8], mode: u32) -> Result<(), String> {
    let tmp = path.with_extension("tmp");
    rynas_config::files::write_synced(&tmp, data, mode).map_err(|e| format!("{}: {e}", tmp.display()))?;
    std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(mode)).map_err(|e| format!("{}: {e}", tmp.display()))?;
    rynas_config::files::rename_synced(&tmp, path).map_err(|e| format!("{}: {e}", path.display()))
}

/// [`STORAGE_FILE`] (root 0644, its folder root 0755, replaced atomically) with a revision
/// above the previous one and above now's milliseconds (it grows across boots); returns it.
pub fn write_run_file(path: &Path, ch: &Chosen) -> Result<u64, String> {
    let prev: Option<StorageFile> = std::fs::read(path).ok().and_then(|b| serde_json::from_slice(&b).ok());
    let revision = (prev.map_or(0, |p| p.revision) + 1).max(now_ms());
    if let Some(dir) = path.parent() {
        crate::photos_plugin::root_dir(dir)?;
    }
    let f = StorageFile { revision, path: ch.path.clone(), volume: ch.volume.clone() };
    write_file(path, &serde_json::to_vec_pretty(&f).map_err(|e| e.to_string())?, 0o644)?;
    Ok(revision)
}

/// The recordings folder of a volume.
pub fn folder_of(volume: &str) -> String {
    format!("{}/{SUBVOLUME}", volume_dir(volume))
}

/// The data volumes recordings may go to: every place but the system volume and the ones
/// unavailable now; the one with the most free space (then the larger, then the first name)
/// suggested (D-SV-STOREDEF).
pub fn volumes(places: Vec<VolumePlace>) -> Vec<StorageVolume> {
    let mut v: Vec<StorageVolume> = places
        .into_iter()
        .filter(|p| !p.system && p.unavailable.is_none())
        .map(|p| StorageVolume {
            label: p.label.clone(),
            name: p.label,
            fs: p.fs_type,
            size_bytes: p.size_bytes.unwrap_or(0),
            free_bytes: p.avail_bytes.unwrap_or(0),
            suggested: false,
        })
        .collect();
    v.sort_by(|a, b| a.name.cmp(&b.name));
    if let Some(best) = v.iter_mut().min_by(|a, b| b.free_bytes.cmp(&a.free_bytes).then(b.size_bytes.cmp(&a.size_bytes)).then(a.name.cmp(&b.name))) {
        best.suggested = true;
    }
    v
}

/// The places of this system: the mounted volumes on a real one; on a dry one the
/// `volume<N>` folders below its root (sizes of the file system holding them, btrfs as on the
/// machine it stands for).
fn places(c: &Ctx) -> Vec<VolumePlace> {
    if c.root == Path::new("/") {
        return crate::places::host_described();
    }
    let mut v = Vec::new();
    for e in std::fs::read_dir(&c.root).into_iter().flatten().flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        let numbered = name.strip_prefix("volume").is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()));
        if !numbered || !e.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        let st = rynas_storage::overview::statvfs(&e.path().to_string_lossy());
        v.push(VolumePlace {
            path: volume_dir(&name),
            label: name,
            avail_bytes: st.as_ref().map(|s| s.avail),
            fs_type: "btrfs".into(),
            size_bytes: st.as_ref().map(|s| s.size),
            ..Default::default()
        });
    }
    v
}

/// Whether the folder holds a recording (an `.mp4` anywhere below it; stops at the first).
pub fn has_recordings(dir: &Path) -> bool {
    let mut stack = vec![dir.to_path_buf()];
    let mut seen = 0usize;
    while let Some(d) = stack.pop() {
        seen += 1;
        if seen > WALK_MAX {
            // a tree this big is no empty folder
            return true;
        }
        let Ok(rd) = std::fs::read_dir(&d) else { continue };
        for e in rd.flatten() {
            let Ok(t) = e.file_type() else { continue };
            if t.is_dir() {
                stack.push(e.path());
            } else if t.is_file() && e.file_name().to_string_lossy().ends_with(".mp4") {
                return true;
            }
        }
    }
    false
}

/// Commands that create the recordings folder `path`: a NOCOW subvolume on btrfs, a plain
/// folder elsewhere.
pub fn create_commands(path: &str, btrfs: bool) -> Vec<Vec<String>> {
    if btrfs {
        rynas_storage::subvol::create_commands(path, &SubvolumeSettings { compression: false, readonly: false, nocow: true })
    } else {
        vec![vec!["mkdir".into(), "-m".into(), "0750".into(), path.into()]]
    }
}

/// Commands that give the folder its owner, mode and the plugin's ACL (with the default ACL
/// its new folders and files inherit).
pub fn grant_commands(path: &str) -> Vec<Vec<String>> {
    let acl = format!("u:{PLUGIN_USER}:rwx,d:u:{PLUGIN_USER}:rwx");
    vec![
        vec!["chown".into(), "root:root".into(), path.into()],
        vec!["chmod".into(), "0750".into(), path.into()],
        vec!["setfacl".into(), "-m".into(), acl, path.into()],
    ]
}

/// Without ACLs: the plugin's user owns the folder.
pub fn fallback_commands(path: &str) -> Vec<Vec<String>> {
    vec![vec!["chown".into(), format!("{PLUGIN_USER}:root"), path.into()]]
}

/// The drop-in that lets the plugin's sandbox write the folder.
pub fn dropin_text(path: &str) -> String {
    format!("# Written by rynasd: the Surveillance plugin's recordings folder (Settings > Recordings location).\n[Service]\nReadWritePaths={path}\n")
}

fn run(argv: &[String], log: &dyn Fn(&str)) -> Result<(), String> {
    let cmd = Cmd::new(&argv[0]).args(&argv[1..]).env_clear().timeout(Duration::from_secs(60));
    log(&format!("$ {}", cmd.display()));
    cmd.run_blocking().map(|_| ()).map_err(|e| format!("{}: {e}", argv[0]))
}

/// The answer of `GET`: the choice, the volumes, whether the folder holds recordings.
pub fn choice(c: &Ctx) -> StorageChoice {
    let chosen = read_chosen(&c.state_file());
    let has = chosen.as_ref().is_some_and(|ch| has_recordings(&c.local(&ch.path)));
    StorageChoice { volume: chosen.as_ref().map(|ch| ch.volume.clone()), path: chosen.map(|ch| ch.path), volumes: volumes(places(c)), has_recordings: has }
}

/// 409 when the chosen folder holds recordings and another volume is asked for.
pub fn check_move(current: Option<&Chosen>, volume: &str, has_recordings: bool) -> Res<()> {
    match current {
        Some(cur) if cur.volume != volume && has_recordings => Err(Error::new(
            StatusCode::CONFLICT,
            error_codes::CONFLICT,
            format!("the recordings folder on {} holds recordings: another volume cannot be chosen now", cur.volume),
        )),
        _ => Ok(()),
    }
}

/// `PUT`: makes the folder ready on `volume` and hands it to the plugin (blocking).
pub fn apply(c: &Ctx, volume: &str, log: &dyn Fn(&str)) -> Res<StorageChoice> {
    let vols = volumes(places(c));
    let Some(vol) = vols.iter().find(|v| v.name == volume) else {
        return Err(Error::invalid("volume", format!("{volume:?} is not a data volume recordings can go to")));
    };
    let current = read_chosen(&c.state_file());
    let has = current.as_ref().is_some_and(|ch| has_recordings(&c.local(&ch.path)));
    check_move(current.as_ref(), volume, has)?;
    let path = folder_of(volume);
    let local = c.local(&path);
    match std::fs::symlink_metadata(&local) {
        Ok(m) if m.is_dir() => {}
        Ok(_) => return Err(Error::invalid("volume", format!("{path} exists and is not a folder"))),
        Err(_) if c.dry => {
            for argv in create_commands(&path, vol.fs == "btrfs") {
                log(&format!("$ {} (dry system: not run)", argv.join(" ")));
            }
            std::fs::DirBuilder::new().mode(0o750).create(&local).map_err(|e| Error::internal(format!("{}: {e}", local.display())))?;
        }
        Err(_) => {
            for argv in create_commands(&path, vol.fs == "btrfs") {
                run(&argv, log).map_err(Error::internal)?;
            }
        }
    }
    if c.dry {
        for argv in grant_commands(&path) {
            log(&format!("$ {} (dry system: not run)", argv.join(" ")));
        }
        log(&format!("{DROPIN}: {} (dry system: not written)", dropin_text(&path).trim_end().replace('\n', " | ")));
    } else {
        let cmds = grant_commands(&path);
        let (owner, acl) = cmds.split_at(2);
        for argv in owner {
            run(argv, log).map_err(Error::internal)?;
        }
        for argv in acl {
            if let Err(e) = run(argv, log) {
                log(&format!("no ACL ({e}): the plugin's user owns the folder"));
                for argv in fallback_commands(&path) {
                    run(&argv, log).map_err(Error::internal)?;
                }
            }
        }
        write_dropin(c, &path, log).map_err(Error::internal)?;
    }
    let chosen = Chosen { volume: volume.to_string(), path: path.clone() };
    let sf = c.state_file();
    if let Some(dir) = sf.parent() {
        std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir).map_err(|e| Error::internal(format!("{}: {e}", dir.display())))?;
    }
    write_file(&sf, &serde_json::to_vec_pretty(&chosen).map_err(Error::internal)?, 0o600).map_err(Error::internal)?;
    let rev = write_run_file(&c.run_file(), &chosen).map_err(Error::internal)?;
    log(&format!("{STORAGE_FILE}: {path} (revision {rev})"));
    if c.dry {
        log(&format!("systemctl try-restart {UNIT} (dry system: not run)"));
    } else {
        run(&["systemctl".into(), "try-restart".into(), UNIT.into()], log).map_err(Error::internal)?;
    }
    Ok(choice(c))
}

/// `GET /v1/surveillance/storage` (administrators).
async fn storage_get(hd: HeaderMap) -> Res<Json<StorageChoice>> {
    let s = svc()?;
    s.admin(&hd, "the recordings location").await?;
    s.require().await?;
    let c = ctx()?;
    tokio::task::spawn_blocking(move || choice(&c)).await.map(Json).map_err(Error::internal)
}

/// `PUT /v1/surveillance/storage` (administrators).
async fn storage_put(hd: HeaderMap, Json(body): Json<StorageSet>) -> Res<Json<StorageChoice>> {
    let s = svc()?;
    let who = s.admin(&hd, "the recordings location").await?;
    s.require().await?;
    let c = ctx()?;
    let _g = c.lock.lock().await;
    let (c2, volume) = (c.clone(), body.volume.clone());
    let answer = tokio::task::spawn_blocking(move || apply(&c2, &volume, &|l| tracing::info!("surveillance storage: {l}"))).await.map_err(Error::internal)??;
    audit(&who, "storage-set", &body.volume);
    Ok(Json(answer))
}

/// The storage routes.
pub fn router() -> Router {
    Router::new().route("/v1/surveillance/storage", get(storage_get).put(storage_put))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn place(label: &str, size: u64, avail: u64) -> VolumePlace {
        VolumePlace { label: label.into(), path: format!("/{label}"), avail_bytes: Some(avail), size_bytes: Some(size), fs_type: "btrfs".into(), ..Default::default() }
    }

    #[test]
    fn the_volume_with_most_free_space_is_suggested_never_the_system_one() {
        let mut sys = place("system", 100, 99);
        sys.system = true;
        let mut gone = place("volume9", 100, 100);
        gone.unavailable = Some("x".into());
        let v = volumes(vec![place("volume2", 8_000, 500), sys, place("volume1", 4_000, 3_000), gone]);
        assert_eq!(v.iter().map(|v| v.name.as_str()).collect::<Vec<_>>(), ["volume1", "volume2"]);
        assert!(v[0].suggested && !v[1].suggested, "{v:?}");
        assert_eq!((v[0].size_bytes, v[0].free_bytes, v[0].fs.as_str()), (4_000, 3_000, "btrfs"));
        // a tie on free space: the larger volume
        let v = volumes(vec![place("volume1", 10, 5), place("volume2", 20, 5)]);
        assert!(v[1].suggested && !v[0].suggested);
        assert!(volumes(vec![]).is_empty());
    }

    #[test]
    fn command_lists() {
        let lines = |v: Vec<Vec<String>>| v.into_iter().map(|a| a.join(" ")).collect::<Vec<_>>();
        assert_eq!(folder_of("volume1"), "/volume1/@surveillance");
        assert_eq!(lines(create_commands("/volume1/@surveillance", true)), ["btrfs subvolume create /volume1/@surveillance", "chattr +C /volume1/@surveillance"]);
        assert_eq!(lines(create_commands("/volume2/@surveillance", false)), ["mkdir -m 0750 /volume2/@surveillance"]);
        assert_eq!(
            lines(grant_commands("/volume1/@surveillance")),
            [
                "chown root:root /volume1/@surveillance",
                "chmod 0750 /volume1/@surveillance",
                "setfacl -m u:rynas-surveillance:rwx,d:u:rynas-surveillance:rwx /volume1/@surveillance"
            ]
        );
        assert_eq!(lines(fallback_commands("/v/@surveillance")), ["chown rynas-surveillance:root /v/@surveillance"]);
    }

    #[test]
    fn the_dropin_lets_the_unit_write_the_folder() {
        let t = dropin_text("/volume1/@surveillance");
        assert!(t.starts_with('#'));
        assert_eq!(t.lines().filter(|l| !l.starts_with('#')).collect::<Vec<_>>(), ["[Service]", "ReadWritePaths=/volume1/@surveillance"]);
    }

    #[test]
    fn a_folder_with_recordings_refuses_another_volume() {
        let d = tempfile::tempdir().unwrap();
        let (root, state) = (d.path().join("root"), d.path().join("state"));
        for v in ["volume1", "volume2", "usr", "volumex"] {
            std::fs::create_dir_all(root.join(v)).unwrap();
        }
        let c = Ctx::new(&root, &state, true);
        let log = |_: &str| {};
        let first = choice(&c);
        assert_eq!(first.volume, None);
        assert_eq!(first.volumes.iter().map(|v| v.name.as_str()).collect::<Vec<_>>(), ["volume1", "volume2"]);
        assert_eq!(first.volumes.iter().filter(|v| v.suggested).count(), 1);
        assert!(apply(&c, "usr", &log).is_err_and(|e| e.code() == error_codes::INVALID_VALUE));
        let got = apply(&c, "volume1", &log).unwrap();
        assert_eq!((got.volume.as_deref(), got.path.as_deref(), got.has_recordings), (Some("volume1"), Some("/volume1/@surveillance"), false));
        let folder = root.join("volume1/@surveillance");
        assert!(folder.is_dir());
        let run: StorageFile = serde_json::from_slice(&std::fs::read(c.run_file()).unwrap()).unwrap();
        assert_eq!((run.path.as_str(), run.volume.as_str()), ("/volume1/@surveillance", "volume1"));
        assert!(!root.join(DROPIN.trim_start_matches('/')).exists(), "no drop-in on a dry system");
        // empty: another volume is fine; back again
        apply(&c, "volume2", &log).unwrap();
        apply(&c, "volume1", &log).unwrap();
        // with a recording: only the same volume
        let day = folder.join("1/main/2026/12/15");
        std::fs::create_dir_all(&day).unwrap();
        std::fs::write(day.join("101500-1765793700000.mp4"), b"x").unwrap();
        assert!(choice(&c).has_recordings);
        let e = apply(&c, "volume2", &log).unwrap_err();
        assert_eq!(e.code(), error_codes::CONFLICT);
        assert_eq!(e.0, StatusCode::CONFLICT);
        let again = apply(&c, "volume1", &log).unwrap();
        assert!(again.has_recordings);
        let next: StorageFile = serde_json::from_slice(&std::fs::read(c.run_file()).unwrap()).unwrap();
        assert!(next.revision > run.revision, "the revision grows");
        // rynasd's start: the run file comes back from the state. Three applies within one
        // millisecond put the revision ahead of the clock (each is the previous + 1); a boot
        // is never that quick: wait for the clock to pass it, else the check below is flaky
        while now_ms() <= next.revision {
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        std::fs::remove_file(c.run_file()).unwrap();
        rewrite_run_file(&c).unwrap();
        let back: StorageFile = serde_json::from_slice(&std::fs::read(c.run_file()).unwrap()).unwrap();
        assert_eq!(back.path, "/volume1/@surveillance");
        // a lost run file restarts from now's milliseconds, which may equal the last revision
        assert!(back.revision >= next.revision);
        // nothing chosen: a stale run file goes
        std::fs::remove_file(c.state_file()).unwrap();
        rewrite_run_file(&c).unwrap();
        assert!(!c.run_file().exists());
    }
}
