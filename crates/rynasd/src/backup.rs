//! `rynasd export` / `rynasd import`: the `.rynasbak` archive of rynas' state
//! ([`rynas_config::archive`]).
//!
//! What goes in:
//! - `config.db`: every configuration domain, including the Task Scheduler's task
//!   definitions (key `scheduler`, scripts included) and the snapshot jobs (`snapshots`);
//! - `notify.db`: notification targets, rules, silences and the event history (SQLite
//!   backup API, consistent while rynasd runs);
//! - with a passphrase, the encrypted secrets: TOTP secrets (`auth/totp/<user>.json`) and
//!   the notification key (`notify/secret.key`) that seals the targets' passwords and tokens
//!   inside `notify.db`.
//!
//! What stays out: `scheduler.db` (run history with up to 256 KiB of output per run, 5000
//! runs: bulky, machine-specific and rebuilt by the next runs), task logs, generated files
//! (rendered again from the configuration on apply), snapshots themselves.
//!
//! Import stages the configuration as a pending changeset (never applied by itself). TOTP
//! secrets are written only with `restore_secrets` and only where none exists. The
//! notification store is replaced only with `restore_notifications` (rynasd must be
//! stopped: the engine keeps its key in memory), together with its key when the archive
//! has it, and only both or neither (an archived store refused by its check leaves the key
//! too); the replaced files are kept next to the new ones (`*.before-import-<ms>`).
//!
//! The web interface (B2, `crate::restic_backup::config_restore`) uses [`inspect`] (an
//! archive by setting group, against the applied values) and [`import_selected`] (stages
//! only the chosen groups and keys; never the notification store).

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use rynas_api_types::backup::settings::{self, SettingGroup};
use rynas_api_types::backup::{ConfigArchiveView, ConfigRestoreResult, ConfigSelection, SettingGroupView};
use rynas_config::archive::{Archive, Manifest, Secrets, read_archive, restore_database};
use rynas_config::{Config, ConfigError};
use rynas_scheduler::SCHEDULER_KEY;

use crate::ops::root_task_guard;
use crate::roles::AdminPolicy;

/// Member name of the notification database.
pub const NOTIFY_DB: &str = "notify.db";
/// Secret name of the notification key.
pub const NOTIFY_KEY_SECRET: &str = "notify/secret.key";
const TOTP_PREFIX: &str = "auth/totp/";

fn notify_dir(state_dir: &Path) -> PathBuf {
    state_dir.join("notify")
}

fn totp_dir(state_dir: &Path) -> PathBuf {
    state_dir.join("auth").join("totp")
}

fn io(e: impl std::fmt::Display) -> std::io::Error {
    std::io::Error::other(e.to_string())
}

/// What [`export`] wrote.
#[derive(Debug)]
pub struct ExportReport {
    pub manifest: Manifest,
    /// Secrets encrypted in the archive (0 without a passphrase).
    pub secrets: usize,
}

/// The secrets of `state_dir`: TOTP files and the notification key.
pub fn collect_secrets(state_dir: &Path) -> std::io::Result<Secrets> {
    let mut secrets = Secrets::new();
    if let Ok(dir) = std::fs::read_dir(totp_dir(state_dir)) {
        for e in dir.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            if name.ends_with(".json") {
                secrets.insert(format!("{TOTP_PREFIX}{name}"), std::fs::read(e.path())?);
            }
        }
    }
    let key = notify_dir(state_dir).join(rynas_notify::engine::secrets::KEY_FILE);
    if key.exists() {
        secrets.insert(NOTIFY_KEY_SECRET.into(), std::fs::read(key)?);
    }
    Ok(secrets)
}

/// Writes the archive `out` of `cfg` and the state in `state_dir`; secrets only with a
/// passphrase.
pub fn export(
    cfg: &Config,
    state_dir: &Path,
    out: &Path,
    hostname: &str,
    passphrase: Option<&str>,
) -> std::io::Result<ExportReport> {
    let secrets = match passphrase {
        Some(_) => collect_secrets(state_dir)?,
        None => Secrets::new(),
    };
    let notify_db = notify_dir(state_dir).join(NOTIFY_DB);
    let manifest = cfg
        .export_with(
            out,
            hostname,
            &[(NOTIFY_DB, notify_db.as_path())],
            passphrase.map(|p| (p, &secrets)),
        )
        .map_err(io)?;
    Ok(ExportReport {
        secrets: if manifest.secrets { secrets.len() } else { 0 },
        manifest,
    })
}

#[derive(Debug, Clone, Default)]
pub struct ImportOptions {
    /// Owner of the pending changeset.
    pub owner: String,
    /// Write archived TOTP secrets that do not exist here yet.
    pub restore_secrets: bool,
    /// Replace the notification store (and its key, when the archive has it).
    pub restore_notifications: bool,
    /// The owner must be an administrator when the archive adds, changes or removes root
    /// user tasks (the system groups by default).
    pub admins: AdminPolicy,
}

/// What happened to the notification store on import.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NotifyRestore {
    /// The archive has no notification store.
    NotInArchive,
    /// In the archive, not restored (no `restore_notifications`).
    Skipped,
    /// Restored; `key` says whether the key came with it (otherwise the targets' secrets
    /// cannot be opened and must be entered again). `kept`: the replaced files.
    Restored { key: bool, kept: Vec<PathBuf> },
}

/// What [`import`] did.
#[derive(Debug)]
pub struct ImportReport {
    pub manifest: Manifest,
    pub staged: u32,
    /// TOTP secrets in the archive (readable with the passphrase).
    pub totp_in_archive: usize,
    pub totp_restored: usize,
    pub notifications: NotifyRestore,
}

/// Reads `file` and stages its configuration for `opts.owner`; restores secrets and the
/// notification store as asked.
pub fn import(
    cfg: &Config,
    state_dir: &Path,
    file: &Path,
    passphrase: Option<&str>,
    opts: &ImportOptions,
) -> std::io::Result<ImportReport> {
    let a = read_archive(file, passphrase, state_dir).map_err(io)?;
    // checked before anything is staged or written
    if cfg.keys().iter().any(|k| k == SCHEDULER_KEY)
        && let Some(target) = a.values.get(SCHEDULER_KEY)
    {
        let applied = cfg.applied(SCHEDULER_KEY).map_err(io)?;
        root_task_guard(&opts.admins, &opts.owner, applied.as_ref(), Some(target))
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::PermissionDenied, e.2))?;
    }
    let staged = cfg.stage_values(&opts.owner, &a.values).map_err(io)?;
    let totp = totp_of(&a);
    let totp_in_archive = totp.len();
    let totp_restored = if opts.restore_secrets && !totp.is_empty() {
        restore_totp(state_dir, &totp)?
    } else {
        0
    };
    let notifications = match a.databases.get(NOTIFY_DB) {
        None => NotifyRestore::NotInArchive,
        Some(_) if !opts.restore_notifications => NotifyRestore::Skipped,
        Some(db) => {
            let key = a.secrets.as_ref().and_then(|s| s.get(NOTIFY_KEY_SECRET)).map(Vec::as_slice);
            restore_notify(&notify_dir(state_dir), db, key, state_dir)?
        }
    };
    Ok(ImportReport {
        manifest: a.manifest,
        staged,
        totp_in_archive,
        totp_restored,
        notifications,
    })
}

/// The TOTP secrets of an archive read with its passphrase.
fn totp_of(a: &Archive) -> Vec<(&String, &Vec<u8>)> {
    a.secrets
        .iter()
        .flatten()
        .filter(|(n, _)| n.starts_with(TOTP_PREFIX))
        .collect()
}

/// Writes the archived TOTP secrets of users who have none in `state_dir`; how many.
fn restore_totp(state_dir: &Path, totp: &[(&String, &Vec<u8>)]) -> std::io::Result<usize> {
    let dir = totp_dir(state_dir);
    std::fs::create_dir_all(&dir)?;
    let mut restored = 0;
    for (name, data) in totp {
        let file = &name[TOTP_PREFIX.len()..];
        // names come from the archive: no path components
        if file.is_empty() || file.contains('/') || file.starts_with('.') {
            continue;
        }
        if write_new(&dir.join(file), data)? {
            restored += 1;
        }
    }
    Ok(restored)
}

/// What an archive holds by setting group ([`settings::group_of`]), against the applied
/// configuration: the keys whose archived value differs from the applied one, and those no
/// domain of this NAS knows (B2, `…/config/inspect` and an upload).
pub fn inspect(cfg: &Config, a: &Archive) -> Result<ConfigArchiveView, ConfigError> {
    let known: BTreeSet<String> = cfg.keys().into_iter().collect();
    let mut groups: BTreeMap<SettingGroup, SettingGroupView> = BTreeMap::new();
    for (key, value) in &a.values {
        let group = settings::group_of(key);
        let g = groups.entry(group).or_insert_with(|| SettingGroupView {
            group,
            keys: Vec::new(),
            differs: Vec::new(),
            unknown: Vec::new(),
            caution: group.caution(),
        });
        g.keys.push(key.clone());
        if !known.contains(key) {
            g.unknown.push(key.clone());
        } else if cfg.applied(key)? != Some(cfg.restored_value(key, value.clone())?) {
            g.differs.push(key.clone());
        }
    }
    Ok(ConfigArchiveView {
        hostname: a.manifest.hostname.clone(),
        created_ms: a.manifest.created_ms,
        rynas_version: a.manifest.rynas_version.clone(),
        has_secrets: a.manifest.secrets,
        databases: a.manifest.databases.clone(),
        // in the interface's order (`SettingGroup::ALL`, which is the enum's)
        groups: groups.into_values().collect(),
    })
}

/// Stages **only** the keys of `sel` (its groups and single keys, [`settings::select`]) from
/// the archive as `opts.owner`'s pending changeset: every other key, staged or applied,
/// stays as it is, and nothing is applied. A selected key whose archived value is the
/// applied one takes back a change the owner had staged for it. The root-task guard of
/// [`import`] holds when `scheduler` is selected; TOTP secrets are written only with
/// `sel.restore_secrets` (the archive read with its passphrase) and only for users who have
/// none; the notification store is never touched (`rynasd import --restore-notifications`).
pub fn import_selected(
    cfg: &Config,
    state_dir: &Path,
    a: &Archive,
    sel: &ConfigSelection,
    opts: &ImportOptions,
) -> crate::ops::Res<ConfigRestoreResult> {
    let known: BTreeSet<String> = cfg.keys().into_iter().collect();
    let chosen = settings::select(a.values.keys().map(String::as_str), &sel.groups, &sel.keys);
    let mut out = ConfigRestoreResult::default();
    // checked before anything is staged or written
    if chosen.iter().any(|k| k == SCHEDULER_KEY) && known.contains(SCHEDULER_KEY) {
        let applied = cfg.applied(SCHEDULER_KEY)?;
        root_task_guard(&opts.admins, &opts.owner, applied.as_ref(), a.values.get(SCHEDULER_KEY))?;
    }
    for key in chosen {
        if !known.contains(&key) {
            out.skipped.push(key);
            continue;
        }
        let one = BTreeMap::from([(key.clone(), a.values[&key].clone())]);
        if cfg.stage_values(&opts.owner, &one)? > 0 {
            out.staged.push(key);
            continue;
        }
        // the archived value is the applied one: a change staged meanwhile goes back
        if cfg.pending_value(&opts.owner, &key)?.is_some()
            && let Some(applied) = cfg.applied(&key)?
        {
            cfg.stage(&opts.owner, &key, Some(applied))?;
        }
        out.unchanged.push(key);
    }
    let totp = totp_of(a);
    if sel.restore_secrets && !totp.is_empty() {
        out.totp_restored = restore_totp(state_dir, &totp).map_err(crate::ops::Error::internal)? as u32;
    }
    Ok(out)
}

/// Replaces the notification store in `dir` with the archived `db` and, when the archive has
/// it, its `key`, so that the store and its key always match: a key from the archive beside
/// the old store (or the reverse) leaves every sealed password and token of the targets
/// unreadable. The key is written aside first, then the database is restored (checked before
/// the current one is touched), and only then the key is renamed into place; whatever fails
/// on the way takes the key written aside back, so a refused archive changes nothing.
fn restore_notify(dir: &Path, db: &[u8], key: Option<&[u8]>, tmp_dir: &Path) -> std::io::Result<NotifyRestore> {
    std::fs::create_dir_all(dir)?;
    std::fs::set_permissions(dir, std::os::unix::fs::PermissionsExt::from_mode(0o700))?;
    let path = dir.join(rynas_notify::engine::secrets::KEY_FILE);
    let staged = match key {
        Some(k) => {
            let mut name = path.as_os_str().to_owned();
            name.push(format!(".import-{}", rynas_tasks::now_ms()));
            let tmp = PathBuf::from(name);
            match write_new(&tmp, k) {
                Ok(true) => Some(tmp),
                // not ours: left alone
                Ok(false) => return Err(std::io::Error::new(std::io::ErrorKind::AlreadyExists, format!("{} exists", tmp.display()))),
                Err(e) => {
                    let _ = std::fs::remove_file(&tmp);
                    return Err(e);
                }
            }
        }
        None => None,
    };
    let mut kept = Vec::new();
    match restore_database(db, &dir.join(NOTIFY_DB), tmp_dir) {
        Ok(old) => kept.extend(old),
        Err(e) => {
            if let Some(t) = &staged {
                let _ = std::fs::remove_file(t);
            }
            return Err(io(e));
        }
    }
    if let Some(t) = staged {
        let old = path.exists().then(|| before_import(&path));
        if let Some(o) = &old
            && let Err(e) = std::fs::rename(&path, o)
        {
            let _ = std::fs::remove_file(&t);
            return Err(e);
        }
        if let Err(e) = std::fs::rename(&t, &path) {
            if let Some(o) = &old {
                let _ = std::fs::rename(o, &path);
            }
            let _ = std::fs::remove_file(&t);
            return Err(e);
        }
        kept.extend(old);
    }
    Ok(NotifyRestore::Restored { key: key.is_some(), kept })
}

fn before_import(p: &Path) -> PathBuf {
    let mut name = p.as_os_str().to_owned();
    name.push(format!(".before-import-{}", rynas_tasks::now_ms()));
    PathBuf::from(name)
}

/// Writes a new 0600 file; `false` when it already exists.
fn write_new(path: &Path, data: &[u8]) -> std::io::Result<bool> {
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
    {
        Ok(mut f) => {
            f.write_all(data)?;
            f.sync_all()?;
            Ok(true)
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(false),
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rynas_api_types::backup::BACKUP_KEY;

    fn store(path: &Path, row: &str) {
        let c = rusqlite::Connection::open(path).unwrap();
        c.execute_batch(&format!("CREATE TABLE t(x TEXT); INSERT INTO t VALUES ('{row}');")).unwrap();
    }

    fn names(dir: &Path) -> Vec<String> {
        let mut v: Vec<String> = std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
        v.sort();
        v
    }

    #[test]
    fn a_refused_store_leaves_the_key_and_the_store_as_they_were() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("notify");
        std::fs::create_dir_all(&dir).unwrap();
        let key = dir.join(rynas_notify::engine::secrets::KEY_FILE);
        std::fs::write(&key, b"current key").unwrap();
        store(&dir.join(NOTIFY_DB), "current");
        // a damaged copy that comes with a key: refused, the current key stays with the
        // current store and nothing is left beside them
        assert!(restore_notify(&dir, b"this is not a database file", Some(&b"archived key"[..]), tmp.path()).is_err());
        assert_eq!(std::fs::read(&key).unwrap(), b"current key");
        assert_eq!(names(&dir), [NOTIFY_DB, rynas_notify::engine::secrets::KEY_FILE]);
        // a good copy: the store and its key replaced together, the previous ones kept
        let good = tmp.path().join("good.db");
        store(&good, "archived");
        match restore_notify(&dir, &std::fs::read(&good).unwrap(), Some(&b"archived key"[..]), tmp.path()).unwrap() {
            NotifyRestore::Restored { key: true, kept } => assert_eq!(kept.len(), 2, "{kept:?}"),
            other => panic!("{other:?}"),
        }
        assert_eq!(std::fs::read(&key).unwrap(), b"archived key");
        let row: String = rusqlite::Connection::open(dir.join(NOTIFY_DB)).unwrap().query_row("SELECT x FROM t", [], |r| r.get(0)).unwrap();
        assert_eq!(row, "archived");
    }

    /// A domain that keeps its value as it is (no files).
    struct Plain(&'static str);

    impl rynas_config::Applier for Plain {
        fn key(&self) -> &str {
            self.0
        }
        fn validate(&self, v: serde_json::Value) -> Result<serde_json::Value, rynas_config::Invalid> {
            Ok(v)
        }
        fn render(&self, _: &serde_json::Value, _: &rynas_config::ApplyCtx) -> Result<Vec<rynas_config::ManagedFile>, String> {
            Ok(Vec::new())
        }
    }

    fn engine(dir: &Path, keys: &[&'static str]) -> Config {
        Config::open(
            rynas_config::ConfigOptions::new(dir.join("state"), dir.join("root")),
            std::sync::Arc::new(rynas_config::MemorySystem::new("nas")),
            keys.iter().map(|k| std::sync::Arc::new(Plain(k)) as std::sync::Arc<dyn rynas_config::Applier>).collect(),
        )
        .unwrap()
    }

    fn apply_now(cfg: &Config, key: &str, v: serde_json::Value) {
        cfg.stage("admin", key, Some(v)).unwrap();
        cfg.apply("admin", "admin", "", &|_| {}, &|| false).unwrap();
    }

    /// B2's done-when: shares and network change after a backup; restoring the `shares`
    /// group from it brings the shares back and leaves the network as it is now.
    #[test]
    fn a_single_setting_group_restores_without_touching_the_rest() {
        use serde_json::json;
        let tmp = tempfile::tempdir().unwrap();
        let cfg = engine(tmp.path(), &["shares", "homes", "network.rescue", "users"]);
        let state = tmp.path().join("state");
        apply_now(&cfg, "shares", json!({ "shares": ["photos", "music"] }));
        apply_now(&cfg, "homes", json!({ "enabled": true }));
        apply_now(&cfg, "network.rescue", json!({ "address": "10.0.0.2" }));
        apply_now(&cfg, "users", json!({ "users": ["anna"] }));
        let file = tmp.path().join("backup.rynasbak");
        export(&cfg, &state, &file, "nas", None).unwrap();
        // after the backup: shares and network change, users too
        apply_now(&cfg, "shares", json!({ "shares": ["photos"] }));
        apply_now(&cfg, "network.rescue", json!({ "address": "10.0.0.9" }));
        apply_now(&cfg, "users", json!({ "users": ["anna", "bruno"] }));
        // and the user has a change of their own waiting on another key
        cfg.stage("admin", "users", Some(json!({ "users": ["carla"] }))).unwrap();

        let a = read_archive(&file, None, &state).unwrap();
        let view = inspect(&cfg, &a).unwrap();
        let shares = view.groups.iter().find(|g| g.group == SettingGroup::Shares).unwrap();
        assert_eq!(shares.keys, ["homes", "shares"]);
        assert_eq!(shares.differs, ["shares"]);
        let net = view.groups.iter().find(|g| g.group == SettingGroup::Network).unwrap();
        assert_eq!(net.differs, ["network.rescue"]);
        assert_eq!(net.caution, Some(rynas_api_types::backup::GroupCaution::MayDisconnect));

        let sel = ConfigSelection { groups: vec![SettingGroup::Shares], ..Default::default() };
        let opts = ImportOptions { owner: "admin".into(), ..Default::default() };
        let r = import_selected(&cfg, &state, &a, &sel, &opts).unwrap();
        assert_eq!(r.staged, ["shares"]);
        assert_eq!(r.unchanged, ["homes"]);
        assert!(r.skipped.is_empty());
        // only the shares are pending besides the user's own change
        let mut pending: Vec<String> = cfg.pending("admin").unwrap().changes.into_iter().map(|c| c.key).collect();
        pending.sort();
        assert_eq!(pending, ["shares", "users"]);
        // the user drops their own change (staging the applied value takes it back)
        cfg.stage("admin", "users", cfg.applied("users").unwrap()).unwrap();
        cfg.apply("admin", "admin", "", &|_| {}, &|| false).unwrap();
        assert_eq!(cfg.applied("shares").unwrap(), Some(json!({ "shares": ["photos", "music"] })));
        assert_eq!(cfg.applied("network.rescue").unwrap(), Some(json!({ "address": "10.0.0.9" })));
        assert_eq!(cfg.applied("users").unwrap(), Some(json!({ "users": ["anna", "bruno"] })));
        assert_eq!(cfg.applied("homes").unwrap(), Some(json!({ "enabled": true })));
    }

    /// A selected key whose archived value is the applied one takes back what the user had
    /// staged for it; keys no domain knows are skipped; single keys join the groups.
    #[test]
    fn a_selection_takes_back_staged_changes_and_skips_unknown_keys() {
        use serde_json::json;
        let tmp = tempfile::tempdir().unwrap();
        let state = tmp.path().join("state");
        let file = tmp.path().join("backup.rynasbak");
        {
            let other = engine(&tmp.path().join("other"), &["shares", "qnap.hw"]);
            apply_now(&other, "shares", json!({ "shares": ["a"] }));
            apply_now(&other, "qnap.hw", json!({ "fan": "quiet" }));
            export(&other, &tmp.path().join("other").join("state"), &file, "other", None).unwrap();
        }
        let cfg = engine(tmp.path(), &["shares", "scheduler.maintenance"]);
        apply_now(&cfg, "shares", json!({ "shares": ["a"] }));
        cfg.stage("admin", "shares", Some(json!({ "shares": ["b"] }))).unwrap();
        let a = read_archive(&file, None, &state).unwrap();
        let view = inspect(&cfg, &a).unwrap();
        let hw = view.groups.iter().find(|g| g.group == SettingGroup::Hardware).unwrap();
        assert_eq!(hw.unknown, ["qnap.hw"]);
        let sel = ConfigSelection { groups: vec![SettingGroup::Shares], keys: vec!["qnap.hw".into()], ..Default::default() };
        let opts = ImportOptions { owner: "admin".into(), ..Default::default() };
        let r = import_selected(&cfg, &state, &a, &sel, &opts).unwrap();
        assert!(r.staged.is_empty());
        assert_eq!(r.unchanged, ["shares"]);
        assert_eq!(r.skipped, ["qnap.hw"]);
        assert!(cfg.pending("admin").unwrap().changes.is_empty());
    }

    /// The `backup` key alone, with its real domain.
    fn backup_engine(dir: &Path) -> Config {
        Config::open(
            rynas_config::ConfigOptions::new(dir.join("state"), dir.join("root")),
            std::sync::Arc::new(rynas_config::MemorySystem::new("nas")),
            vec![std::sync::Arc::new(rynas_backup::BackupDomain)],
        )
        .unwrap()
    }

    fn backup_job(name: &str, path: &str, sealed: &str) -> serde_json::Value {
        serde_json::json!({
            "name": name,
            "sources": [{ "kind": "folder", "path": "/srv/docs" }],
            "destination": { "kind": "local", "path": path },
            "sealed": sealed,
        })
    }

    fn sealed_of(cfg: &Config) -> Vec<(String, String)> {
        let b = cfg.applied(BACKUP_KEY).unwrap().unwrap();
        b["jobs"].as_array().unwrap().iter().map(|j| (j["name"].as_str().unwrap().into(), j["sealed"].as_str().unwrap().into())).collect()
    }

    /// A configuration saved before a repository password change keeps the current sealed
    /// secrets of a job that is still there (same name, same repository); a job whose
    /// repository moved, or that is gone, takes the archived ones.
    #[test]
    fn a_restored_job_keeps_the_current_secrets_of_its_repository() {
        use serde_json::json;
        let tmp = tempfile::tempdir().unwrap();
        let cfg = backup_engine(tmp.path());
        let state = tmp.path().join("state");
        apply_now(&cfg, BACKUP_KEY, json!({ "jobs": [
            backup_job("docs", "/mnt/usb/docs", "old-docs"),
            backup_job("moved", "/mnt/usb/a", "old-moved"),
            backup_job("gone", "/mnt/usb/gone", "old-gone"),
        ] }));
        let file = tmp.path().join("backup.rynasbak");
        export(&cfg, &state, &file, "nas", None).unwrap();
        let before = cfg.revisions(1).unwrap()[0].id;
        // after the backup: docs' password changed, moved to another repository, gone deleted
        let after = json!({ "jobs": [
            backup_job("docs", "/mnt/usb/docs", "new-docs"),
            backup_job("moved", "/mnt/usb/b", "new-moved"),
        ] });
        apply_now(&cfg, BACKUP_KEY, after.clone());
        let want = [("docs", "new-docs"), ("moved", "old-moved"), ("gone", "old-gone")].map(|(a, b)| (a.to_string(), b.to_string()));

        // the selective restore of the archive
        let a = read_archive(&file, None, &state).unwrap();
        let sel = ConfigSelection { keys: vec![BACKUP_KEY.into()], ..Default::default() };
        let opts = ImportOptions { owner: "admin".into(), ..Default::default() };
        let r = import_selected(&cfg, &state, &a, &sel, &opts).unwrap();
        assert_eq!(r.staged, [BACKUP_KEY]);
        cfg.apply("admin", "admin", "", &|_| {}, &|| false).unwrap();
        assert_eq!(sealed_of(&cfg), want);

        // the restore of the revision from before the change
        apply_now(&cfg, BACKUP_KEY, after);
        assert_eq!(cfg.restore("admin", before).unwrap(), 1);
        cfg.apply("admin", "admin", "", &|_| {}, &|| false).unwrap();
        assert_eq!(sealed_of(&cfg), want);
    }

    /// Only a sealed difference is no difference: the archive shows as the applied state, and
    /// restoring it stages nothing.
    #[test]
    fn a_password_change_alone_is_not_a_difference() {
        use serde_json::json;
        let tmp = tempfile::tempdir().unwrap();
        let cfg = backup_engine(tmp.path());
        let state = tmp.path().join("state");
        apply_now(&cfg, BACKUP_KEY, json!({ "jobs": [backup_job("docs", "/mnt/usb/docs", "old")] }));
        let file = tmp.path().join("backup.rynasbak");
        export(&cfg, &state, &file, "nas", None).unwrap();
        apply_now(&cfg, BACKUP_KEY, json!({ "jobs": [backup_job("docs", "/mnt/usb/docs", "new")] }));
        let a = read_archive(&file, None, &state).unwrap();
        assert!(inspect(&cfg, &a).unwrap().groups.iter().all(|g| g.differs.is_empty()));
        let sel = ConfigSelection { keys: vec![BACKUP_KEY.into()], ..Default::default() };
        let opts = ImportOptions { owner: "admin".into(), ..Default::default() };
        assert_eq!(import_selected(&cfg, &state, &a, &sel, &opts).unwrap().unchanged, [BACKUP_KEY]);
        assert!(cfg.pending("admin").unwrap().changes.is_empty());
    }
}
