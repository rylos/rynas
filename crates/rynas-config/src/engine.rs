//! The configuration store: pending changesets, apply pipeline with rollback, revisions,
//! restore and drift detection.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::Duration;

use rusqlite::{Connection, OptionalExtension, params};
use rynas_api_types::{
    DiffEntry, DriftEntry, DriftReport, DriftStatus, PendingChange, PendingChanges, RevisionDetail,
    RevisionSummary,
};
use rynas_tasks::now_ms;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::diff::diff;
use crate::domain::{Applier, ApplyCtx, Candidate, Invalid};
use crate::files::{
    FileKind, ManagedFile, candidate_path, current_hash, rename_synced, render_final, under_root,
    write_synced,
};
use crate::system::System;

/// `meta` key of the rynas version that last compared the rendered files.
const RENDERED_BY: &str = "rendered_by";

/// File backups of [`Config::drift_overwrite`] (`backup/overwrite-<time>/`) kept, the newest
/// ones within the revisions' age limit: the files an overwrite replaced stay at hand for a
/// while without piling up at every update.
pub(crate) const KEEP_OVERWRITES: usize = 10;

/// What [`Config::refresh_rendered`] did, key by key.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Refreshed {
    /// Keys whose files were written again (this build renders them differently).
    pub written: Vec<String>,
    /// Keys left alone: one of their files was changed or removed by hand.
    pub kept: Vec<String>,
    /// Keys whose rewrite failed (rolled back, the old files stay): (key, error).
    pub failed: Vec<(String, String)>,
}

enum Rendered {
    Same,
    Changed,
    HandEdited,
    Failed(String),
}

/// Where the store lives and how much history it keeps.
#[derive(Debug, Clone)]
pub struct ConfigOptions {
    /// `config.db` and `backup/<rev>/` go here.
    pub state_dir: PathBuf,
    /// Managed files are written below this directory: "/" in production, a scratch
    /// directory for tests and `--dry-system`.
    pub root: PathBuf,
    /// Revisions kept...
    pub keep_revisions: usize,
    /// ...and for at most this long (the latest revision is always kept).
    pub keep_age: Duration,
}

impl ConfigOptions {
    pub fn new(state_dir: impl Into<PathBuf>, root: impl Into<PathBuf>) -> Self {
        Self {
            state_dir: state_dir.into(),
            root: root.into(),
            keep_revisions: 200,
            keep_age: Duration::from_secs(365 * 86400),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigError {
    /// No domain registered for the key.
    UnknownKey(String),
    /// The value failed validation.
    Invalid(Invalid),
    NothingPending,
    /// Keys whose applied value changed after they were staged.
    Conflict(Vec<String>),
    /// A partial apply selects a key of a review group ([`Config::stage_group`] with
    /// `review`: a destructive change such as a folder deletion), which only a full apply
    /// commits. `asked`: the selected key that brings the group in (itself a member, or
    /// joined to it through plain groups); `group`: the pending keys of the group.
    GroupSplit { asked: String, group: Vec<String> },
    NotFound(String),
    /// The apply failed and was rolled back.
    Apply(String),
    Cancelled,
    Storage(String),
}

impl std::fmt::Display for ConfigError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ConfigError::UnknownKey(k) => write!(f, "unknown configuration key {k:?}"),
            ConfigError::Invalid(e) => write!(f, "{e}"),
            ConfigError::NothingPending => write!(f, "there are no pending changes"),
            ConfigError::Conflict(keys) => write!(
                f,
                "{} changed after the change was staged: discard and stage it again",
                keys.join(", ")
            ),
            ConfigError::GroupSplit { asked, group } if group.len() == 1 && group[0] == *asked => write!(
                f,
                "the pending change of {asked} is a destructive step (such as deleting a folder) that is applied only with the whole changeset: review and apply it from the pending changes (apply without keys)"
            ),
            ConfigError::GroupSplit { asked, group } => write!(
                f,
                "the pending change of {asked} was staged together with a destructive step on {} (such as deleting a folder) that is applied only with the whole changeset: review and apply it from the pending changes (apply without keys)",
                group.join(", ")
            ),
            ConfigError::NotFound(what) => write!(f, "{what} not found"),
            ConfigError::Apply(e) => write!(f, "{e}"),
            ConfigError::Cancelled => write!(f, "cancelled"),
            ConfigError::Storage(e) => write!(f, "configuration storage: {e}"),
        }
    }
}

impl std::error::Error for ConfigError {}

impl From<rusqlite::Error> for ConfigError {
    fn from(e: rusqlite::Error) -> Self {
        ConfigError::Storage(e.to_string())
    }
}

impl From<std::io::Error> for ConfigError {
    fn from(e: std::io::Error) -> Self {
        ConfigError::Storage(e.to_string())
    }
}

impl From<serde_json::Error> for ConfigError {
    fn from(e: serde_json::Error) -> Self {
        ConfigError::Storage(e.to_string())
    }
}

pub type Result<T, E = ConfigError> = std::result::Result<T, E>;

/// One key of a changeset being applied.
struct Step {
    key: String,
    applier: Arc<dyn Applier>,
    old: Option<Value>,
    new: Option<Value>,
    /// Not changed by this apply: written again with its applied value because it follows a
    /// key that changes ([`Applier::follows`]). Its value and the owner's staged change of it
    /// stay as they are.
    follow: bool,
}

/// The host name an apply of `steps` puts in force, when it changes the running one
/// (`running`): the first apply of the name the host already has (never applied by rynas
/// before, `old` none) changes nothing.
fn hostname_change(steps: &[Step], running: Option<&str>) -> Option<String> {
    let s = steps
        .iter()
        .find(|s| !s.follow && s.key == crate::domain::HOSTNAME_KEY && s.old != s.new)?;
    let h = s.new.as_ref()?.get("hostname")?.as_str()?;
    (!h.is_empty() && Some(h) != running).then(|| h.to_string())
}

/// Restarts the units the domains asked for at the end ([`ApplyCtx::restart_at_end`]), those
/// still active; failures are logged.
fn restart_at_end(ctx: &ApplyCtx) {
    let units = std::mem::take(&mut *ctx.at_end.lock().unwrap());
    for u in units {
        if !ctx.system.unit_active(&u).unwrap_or(false) {
            continue;
        }
        (ctx.log)(&format!("restarting {u}"));
        if let Err(e) = ctx.restart_unit(&u) {
            (ctx.log)(&format!("{u}: warning: {e}"));
        }
    }
}

/// The keys `steps` really change: a new value, except a host name equal to the running
/// one ([`hostname_change`]).
fn changed_keys(steps: &[Step], running: Option<&str>) -> Vec<String> {
    let renamed = hostname_change(steps, running).is_some();
    steps
        .iter()
        .filter(|s| !s.follow && s.old != s.new)
        .filter(|s| s.key != crate::domain::HOSTNAME_KEY || renamed)
        .map(|s| s.key.clone())
        .collect()
}

/// A file written (or found already identical) by an apply.
struct Written {
    path: PathBuf,
    key: String,
    kind: FileKind,
    hash: String,
}

/// How to undo the replacement of one file.
struct Restore {
    target: PathBuf,
    /// Copy of the previous file; `None`: there was none, delete the target.
    backup: Option<PathBuf>,
    /// `(mode, uid, gid)` of the previous file: put back with it (a file of group `nut`
    /// read by a daemon that dropped privileges must not come back as `root:root`).
    owner: Option<(u32, u32, u32)>,
}

#[derive(Serialize, Deserialize)]
struct StoredChange {
    key: String,
    old: Option<Value>,
    new: Option<Value>,
}

fn to_json(v: &Option<Value>) -> Option<String> {
    v.as_ref().map(Value::to_string)
}

fn from_json(s: Option<String>) -> Result<Option<Value>> {
    Ok(match s {
        Some(s) => Some(serde_json::from_str(&s)?),
        None => None,
    })
}

fn no_log(_: &str) {}

/// The configuration store. `rynasd` is its only writer.
pub struct Config {
    db: Mutex<Connection>,
    appliers: BTreeMap<String, Arc<dyn Applier>>,
    templates: minijinja::Environment<'static>,
    system: Arc<dyn System>,
    opts: ConfigOptions,
    /// One apply at a time.
    apply_lock: Mutex<()>,
    /// The values an apply in progress is putting in place, from its first written file to its
    /// commit (or rollback): see [`Config::applying`].
    applying: Mutex<BTreeMap<String, Option<Value>>>,
    /// Bumped whenever a changeset may look different: a stage, a discard, an apply (which
    /// also changes the `conflict` flags of the other users' changesets).
    pending_gen: AtomicU64,
    /// Called with the new generation after each bump ([`Config::on_pending_change`]).
    pending_listener: OnceLock<PendingListener>,
    /// What a value taken from history becomes before it is staged
    /// ([`Config::on_history_value`]).
    history_filter: OnceLock<HistoryFilter>,
}

/// See [`Config::on_history_value`]: key and stored value in, the value to stage out.
pub type HistoryFilter = Box<dyn Fn(&str, Value) -> Value + Send + Sync>;

/// The values of an apply in progress ([`Config::applying`]) while it lives: cleared when it
/// goes, however the apply ends (an error, a panic in a domain).
struct Applying<'a>(&'a Mutex<BTreeMap<String, Option<Value>>>);

impl<'a> Applying<'a> {
    fn set(m: &'a Mutex<BTreeMap<String, Option<Value>>>, values: BTreeMap<String, Option<Value>>) -> Self {
        *m.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = values;
        Applying(m)
    }
}

impl Drop for Applying<'_> {
    fn drop(&mut self) {
        self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clear();
    }
}

/// See [`Config::on_pending_change`].
pub type PendingListener = Box<dyn Fn(u64) + Send + Sync>;

impl Config {
    /// Opens (creates, migrates) `<state_dir>/config.db` with the given domains.
    pub fn open(
        opts: ConfigOptions,
        system: Arc<dyn System>,
        appliers: Vec<Arc<dyn Applier>>,
    ) -> Result<Self> {
        std::fs::create_dir_all(&opts.state_dir)?;
        let db = crate::db::open(&opts.state_dir.join("config.db"))?;
        let mut templates = minijinja::Environment::new();
        templates.set_undefined_behavior(minijinja::UndefinedBehavior::Strict);
        let mut map = BTreeMap::new();
        for a in appliers {
            for (name, src) in a.templates() {
                templates
                    .add_template_owned(name.clone(), src)
                    .map_err(|e| ConfigError::Invalid(format!("template {name}: {e}").into()))?;
            }
            map.insert(a.key().to_string(), a);
        }
        Ok(Self {
            db: Mutex::new(db),
            appliers: map,
            templates,
            system,
            opts,
            apply_lock: Mutex::new(()),
            applying: Mutex::new(BTreeMap::new()),
            pending_gen: AtomicU64::new(0),
            pending_listener: OnceLock::new(),
            history_filter: OnceLock::new(),
        })
    }

    /// Registers the one function every value taken from history goes through before it is
    /// staged (a revision restored, an imported archive); later calls are ignored. For
    /// one-time requests kept in a stored document (delete this folder with its share): they
    /// ran when that document was applied and must never run again because it comes back.
    pub fn on_history_value(&self, f: HistoryFilter) {
        let _ = self.history_filter.set(f);
    }

    fn history_value(&self, key: &str, v: Value) -> Value {
        match self.history_filter.get() {
            Some(f) => f(key, v),
            None => v,
        }
    }

    /// Generation of the pending changesets: it changes whenever some changeset may have
    /// changed (stage, discard, apply). Not persisted: starts at 0 with the process.
    pub fn pending_generation(&self) -> u64 {
        self.pending_gen.load(Ordering::Relaxed)
    }

    /// Registers the one function called (on the calling thread, keep it quick) with the
    /// new [`Config::pending_generation`] after every change; later calls are ignored.
    pub fn on_pending_change(&self, f: PendingListener) {
        let _ = self.pending_listener.set(f);
    }

    fn pending_changed(&self) {
        let g = self.pending_gen.fetch_add(1, Ordering::Relaxed) + 1;
        if let Some(f) = self.pending_listener.get() {
            f(g);
        }
    }

    pub fn options(&self) -> &ConfigOptions {
        &self.opts
    }

    pub fn system(&self) -> &dyn System {
        self.system.as_ref()
    }

    /// Registered configuration keys.
    pub fn keys(&self) -> Vec<String> {
        self.appliers.keys().cloned().collect()
    }

    pub(crate) fn db(&self) -> MutexGuard<'_, Connection> {
        self.db.lock().unwrap()
    }

    fn ctx(&self) -> ApplyCtx<'_> {
        self.ctx_logging(&no_log)
    }

    fn ctx_logging<'a>(&'a self, log: &'a dyn Fn(&str)) -> ApplyCtx<'a> {
        ApplyCtx {
            root: &self.opts.root,
            system: self.system.as_ref(),
            templates: &self.templates,
            log,
            replaced: Mutex::new(Vec::new()),
            restarted: Mutex::new(Vec::new()),
            rolling_back: false,
            new_hostname: None,
            hostname_reverted: false,
            at_end: Mutex::new(Vec::new()),
        }
    }

    fn applier(&self, key: &str) -> Result<&Arc<dyn Applier>> {
        self.appliers
            .get(key)
            .ok_or_else(|| ConfigError::UnknownKey(key.into()))
    }

    /// The applied value of a key (`None` if rynas never applied it).
    pub fn applied(&self, key: &str) -> Result<Option<Value>> {
        let s: Option<String> = self
            .db()
            .query_row("SELECT value FROM config WHERE key = ?1", [key], |r| {
                r.get(0)
            })
            .optional()?;
        from_json(s)
    }

    /// The value an apply in progress is putting in place for `key` (`Some(None)`: removing
    /// it), from before its files are written and its services reloaded until its revision is
    /// saved; `None` when no apply of `key` runs. For what those reloads start right away and
    /// asks rynas about (a timer that fires at once and asks for its task): the new value is
    /// the one it belongs to. An apply that fails rolls its files back.
    pub fn applying(&self, key: &str) -> Option<Option<Value>> {
        self.applying.lock().unwrap_or_else(std::sync::PoisonError::into_inner).get(key).cloned()
    }

    /// The applied value, or what the system has when the key was never applied.
    pub fn current(&self, key: &str) -> Result<Option<Value>> {
        let a = self.applier(key)?;
        if let Some(v) = self.applied(key)? {
            return Ok(Some(v));
        }
        a.import(&self.ctx())
            .map_err(|e| ConfigError::Invalid(e.into()))
    }

    /// The value `owner` has staged for `key`: `None` if nothing is staged, `Some(None)` if
    /// the key is staged for removal.
    pub fn pending_value(&self, owner: &str, key: &str) -> Result<Option<Option<Value>>> {
        let row: Option<Option<String>> = self
            .db()
            .query_row(
                "SELECT value FROM pending WHERE owner = ?1 AND key = ?2",
                params![owner, key],
                |r| r.get(0),
            )
            .optional()?;
        match row {
            Some(v) => Ok(Some(from_json(v)?)),
            None => Ok(None),
        }
    }

    /// Stages a new value (`None`: remove the key) in `owner`'s changeset. Staging the value
    /// the key already has drops the pending change.
    pub fn stage(&self, owner: &str, key: &str, value: Option<Value>) -> Result<bool> {
        self.stage_inner(owner, key, value, None)
    }

    fn stage_inner(
        &self,
        owner: &str,
        key: &str,
        value: Option<Value>,
        restored_from: Option<u64>,
    ) -> Result<bool> {
        let r = self.stage_row(owner, key, value, restored_from);
        if r.is_ok() {
            self.pending_changed();
        }
        r
    }

    fn stage_row(
        &self,
        owner: &str,
        key: &str,
        value: Option<Value>,
        restored_from: Option<u64>,
    ) -> Result<bool> {
        let a = self.applier(key)?;
        let value = match value {
            Some(v) => Some(a.validate(v).map_err(ConfigError::Invalid)?),
            None => None,
        };
        let current = self.current(key)?;
        if let Some(v) = &value {
            a.validate_change(current.as_ref(), v).map_err(ConfigError::Invalid)?;
        }
        let db = self.db();
        let base: Option<Option<String>> = db
            .query_row(
                "SELECT base FROM pending WHERE owner = ?1 AND key = ?2",
                params![owner, key],
                |r| r.get(0),
            )
            .optional()?;
        // the base stays the value seen when the key was first staged
        let base = match base {
            Some(b) => from_json(b)?,
            None => current,
        };
        if value == base {
            db.execute(
                "DELETE FROM pending WHERE owner = ?1 AND key = ?2",
                params![owner, key],
            )?;
            db.execute(
                "DELETE FROM pending_groups WHERE owner = ?1 AND key = ?2",
                params![owner, key],
            )?;
            return Ok(false);
        }
        db.execute(
            "INSERT INTO pending (owner, key, base, value, staged_ms, restored_from)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT (owner, key) DO UPDATE SET
               value = excluded.value, staged_ms = excluded.staged_ms,
               restored_from = excluded.restored_from",
            params![
                owner,
                key,
                to_json(&base),
                to_json(&value),
                now_ms() as i64,
                restored_from.map(|r| r as i64)
            ],
        )?;
        Ok(true)
    }

    /// `owner`'s changeset with the diff of each key against the current configuration.
    pub fn pending(&self, owner: &str) -> Result<PendingChanges> {
        let rows = {
            let db = self.db();
            let mut st = db.prepare(
                "SELECT key, base, value, staged_ms FROM pending WHERE owner = ?1 ORDER BY key",
            )?;
            st.query_map([owner], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, Option<String>>(1)?,
                    r.get::<_, Option<String>>(2)?,
                    r.get::<_, i64>(3)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?
        };
        let mut changes = Vec::new();
        for (key, base, value, staged) in rows {
            let (base, value) = (from_json(base)?, from_json(value)?);
            let current = match self.current(&key) {
                Ok(c) => c,
                Err(ConfigError::UnknownKey(_)) => base.clone(),
                Err(e) => return Err(e),
            };
            let diff = diff(&key, current.as_ref(), value.as_ref());
            changes.push(PendingChange {
                diff_count: diff.len() as u32,
                diff,
                conflict: current != base,
                key,
                base,
                value,
                staged_ms: staged as u64,
            });
        }
        Ok(PendingChanges {
            owner: owner.into(),
            changes,
            // rynasd knows the administrators
            no_admins: false,
        })
    }

    /// Drops `owner`'s changeset; returns how many keys it had.
    pub fn discard(&self, owner: &str) -> Result<u32> {
        let db = self.db();
        let n = db.execute("DELETE FROM pending WHERE owner = ?1", [owner])? as u32;
        db.execute("DELETE FROM pending_groups WHERE owner = ?1", [owner])?;
        drop(db);
        if n > 0 {
            self.pending_changed();
        }
        Ok(n)
    }

    /// Records that `keys` of `owner`'s changeset were staged together by one operation and
    /// must be applied together: a partial apply ([`Config::apply_keys`] with keys) that
    /// selects some of the group's pending keys applies all of them ([`Config::group_keys`]).
    /// With `review` (a destructive change, e.g. a folder deletion), only a full apply
    /// commits the group: any partial apply that selects one of its keys is refused with
    /// [`ConfigError::GroupSplit`], so a dialog's Save never commits it on the side. Keys that are not pending now are left out (staging their
    /// base value dropped the change); the group is forgotten as its keys are applied,
    /// unstaged or discarded.
    pub fn stage_group(&self, owner: &str, keys: &[&str], review: bool) -> Result<()> {
        let mut pending = Vec::new();
        for k in keys {
            if self.pending_value(owner, k)?.is_some() {
                pending.push(*k);
            }
        }
        let keys = pending;
        if keys.is_empty() {
            return Ok(());
        }
        let db = self.db();
        let grp: i64 = db.query_row(
            "SELECT COALESCE(MAX(grp), 0) + 1 FROM pending_groups WHERE owner = ?1",
            [owner],
            |r| r.get(0),
        )?;
        for k in keys {
            db.execute(
                "INSERT OR IGNORE INTO pending_groups (owner, grp, key, review)
                 VALUES (?1, ?2, ?3, ?4)",
                params![owner, grp, k, review as i64],
            )?;
        }
        Ok(())
    }

    /// The keys a partial apply of `keys` really applies: every pending key of a plain group
    /// of [`Config::stage_group`] that `keys` selects a key of is added (keys staged together
    /// by one operation go together), until nothing more joins. A review group (a
    /// destructive change) is never applied by a partial apply: selecting any of its keys is
    /// [`ConfigError::GroupSplit`]. Empty `keys` (the full changeset, always allowed) stays
    /// empty.
    pub fn group_keys(&self, owner: &str, keys: &[String]) -> Result<Vec<String>> {
        if keys.is_empty() {
            return Ok(Vec::new());
        }
        let db = self.db();
        let mut st = db.prepare(
            "SELECT g.grp, g.key, g.review FROM pending_groups g
             JOIN pending p ON p.owner = g.owner AND p.key = g.key
             WHERE g.owner = ?1 ORDER BY g.grp, g.key",
        )?;
        let rows = st
            .query_map([owner], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)? != 0))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut groups: BTreeMap<i64, (Vec<String>, bool)> = BTreeMap::new();
        for (g, k, review) in rows {
            let e = groups.entry(g).or_default();
            e.0.push(k);
            e.1 |= review;
        }
        let mut out: Vec<String> = keys.to_vec();
        // the selected key each key of `out` joined through, for the refusal's message
        let mut origin: BTreeMap<String, String> =
            keys.iter().map(|k| (k.clone(), k.clone())).collect();
        loop {
            let before = out.len();
            for (members, review) in groups.values() {
                let Some(via) = members
                    .iter()
                    .find(|k| keys.contains(k))
                    .or_else(|| members.iter().find(|k| out.contains(k)))
                else {
                    continue;
                };
                let asked = origin.get(via).cloned().unwrap_or_else(|| via.clone());
                if *review {
                    return Err(ConfigError::GroupSplit {
                        asked,
                        group: members.clone(),
                    });
                }
                for k in members {
                    if !out.contains(k) {
                        out.push(k.clone());
                        origin.insert(k.clone(), asked.clone());
                    }
                }
            }
            if out.len() == before {
                return Ok(out);
            }
        }
    }

    /// Applies `owner`'s changeset: render → candidates → validate → backup + atomic
    /// rename → reload → health check → commit, rolling back the files and the reloads on
    /// any failure. Returns the new revision.
    ///
    /// Blocking (files, commands, D-Bus): call it from a blocking thread. `cancelled` is
    /// checked until the files are replaced; after that the apply runs to the end.
    pub fn apply(
        &self,
        owner: &str,
        author: &str,
        comment: &str,
        log: &dyn Fn(&str),
        cancelled: &dyn Fn() -> bool,
    ) -> Result<u64> {
        self.apply_keys(owner, author, comment, &[], log, cancelled)
    }

    /// [`Config::apply`] limited to `keys` of `owner`'s changeset (empty: all of it): the
    /// other staged keys stay pending, untouched. Keys that are not staged are ignored;
    /// [`ConfigError::NothingPending`] when none of them is. The keys staged together with a
    /// selected one join it, a destructive change is refused ([`Config::group_keys`]).
    /// Conflicts count only among the selected keys. Same pipeline, rollback and revision as
    /// a full apply.
    pub fn apply_keys(
        &self,
        owner: &str,
        author: &str,
        comment: &str,
        keys: &[String],
        log: &dyn Fn(&str),
        cancelled: &dyn Fn() -> bool,
    ) -> Result<u64> {
        let _apply = self.apply_lock.lock().unwrap();
        let keys = self.group_keys(owner, keys)?;
        self.apply_selected(owner, author, comment, &keys, log, cancelled)
    }

    /// [`Config::apply_keys`] of keys a caller already expanded with [`Config::group_keys`]
    /// and checked (e.g. the guards of the HTTP apply): exactly them are applied. When the
    /// groups expand them further now (keys staged together since) or a review group joined,
    /// nothing is applied, so the checked set is the applied set.
    pub fn apply_expanded(
        &self,
        owner: &str,
        author: &str,
        comment: &str,
        keys: &[String],
        log: &dyn Fn(&str),
        cancelled: &dyn Fn() -> bool,
    ) -> Result<u64> {
        let _apply = self.apply_lock.lock().unwrap();
        let extra: Vec<String> = self
            .group_keys(owner, keys)?
            .into_iter()
            .filter(|k| !keys.contains(k))
            .collect();
        if !extra.is_empty() {
            return Err(ConfigError::Apply(format!(
                "{} joined the selected changes after the apply was requested: nothing was applied, apply again",
                extra.join(", ")
            )));
        }
        self.apply_selected(owner, author, comment, keys, log, cancelled)
    }

    /// The apply of `keys` (expanded, empty: all), with the apply lock held.
    fn apply_selected(
        &self,
        owner: &str,
        author: &str,
        comment: &str,
        keys: &[String],
        log: &dyn Fn(&str),
        cancelled: &dyn Fn() -> bool,
    ) -> Result<u64> {
        let mut pending = self.pending(owner)?;
        let selected = |k: &str| keys.is_empty() || keys.iter().any(|x| x == k);
        pending.changes.retain(|c| selected(&c.key));
        if pending.changes.is_empty() {
            return Err(ConfigError::NothingPending);
        }
        let conflicts: Vec<String> = pending
            .changes
            .iter()
            .filter(|c| c.conflict)
            .map(|c| c.key.clone())
            .collect();
        if !conflicts.is_empty() {
            return Err(ConfigError::Conflict(conflicts));
        }
        let restored_from: Option<u64> = {
            let db = self.db();
            let mut st =
                db.prepare("SELECT key, restored_from FROM pending WHERE owner = ?1")?;
            let rows = st
                .query_map([owner], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, Option<i64>>(1)?))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            rows.into_iter()
                .filter(|(k, _)| selected(k))
                .filter_map(|(_, r)| r)
                .max()
                .map(|v| v as u64)
        };
        let mut steps = Vec::new();
        for c in pending.changes {
            let applier = self.applier(&c.key)?.clone();
            steps.push(Step {
                key: c.key,
                applier,
                old: c.base,
                new: c.value,
                follow: false,
            });
        }
        self.apply_steps(steps, owner, author, comment, restored_from, log, cancelled)
    }

    /// Runs `f` while no apply runs (the apply lock): for code outside the engine that
    /// rewrites a file an apply may also write (read-modify-write of a shared file, e.g. the
    /// battery tests' block of `upsd.users`). `f` must not apply. Blocking.
    pub fn exclusive<T>(&self, f: impl FnOnce() -> T) -> T {
        let _apply = self.apply_lock.lock().unwrap();
        f()
    }

    /// Applies one value of `key` at once, without a changeset: for state that an operation
    /// of rynas itself has just created on the system (a new storage volume, its fstab and
    /// crypttab entries). Same pipeline, rollback and revision as [`Config::apply`]; staged
    /// changes of users on `key` become conflicts (their base changed). Blocking.
    pub fn apply_value(
        &self,
        author: &str,
        key: &str,
        value: Option<Value>,
        comment: &str,
        log: &dyn Fn(&str),
    ) -> Result<u64> {
        let _apply = self.apply_lock.lock().unwrap();
        self.apply_value_locked(author, key, value, comment, log)
    }

    /// [`Config::apply_value`] of a value computed from the applied one inside the apply
    /// lock: `update` gets the applied value of `key` (`None` if never applied) and returns
    /// the new value, or `None` to leave it as it is (then nothing is applied and the result
    /// is `None`). No apply can run between the read and the apply, so changes of others
    /// are never reverted by a stale copy (read-modify-write of a document). Blocking.
    pub fn apply_update(
        &self,
        author: &str,
        key: &str,
        comment: &str,
        log: &dyn Fn(&str),
        update: impl FnOnce(Option<Value>) -> std::result::Result<Option<Value>, String>,
    ) -> Result<Option<u64>> {
        let _apply = self.apply_lock.lock().unwrap();
        let applied = self.applied(key)?;
        let Some(v) = update(applied).map_err(|e| ConfigError::Invalid(e.into()))? else {
            return Ok(None);
        };
        self.apply_value_locked(author, key, Some(v), comment, log)
            .map(Some)
    }

    fn apply_value_locked(
        &self,
        author: &str,
        key: &str,
        value: Option<Value>,
        comment: &str,
        log: &dyn Fn(&str),
    ) -> Result<u64> {
        let applier = self.applier(key)?.clone();
        let new = match value {
            Some(v) => Some(applier.validate(v).map_err(ConfigError::Invalid)?),
            None => None,
        };
        let old = self.current(key)?;
        if let Some(v) = &new {
            applier.validate_change(old.as_ref(), v).map_err(ConfigError::Invalid)?;
        }
        let steps = vec![Step {
            key: key.to_string(),
            applier,
            old,
            new,
            follow: false,
        }];
        // the owner of no changeset: `@` is not allowed in user names
        self.apply_steps(steps, "@rynas", author, comment, None, log, &|| false)
    }

    #[allow(clippy::too_many_arguments)]
    fn apply_steps(
        &self,
        mut steps: Vec<Step>,
        owner: &str,
        author: &str,
        comment: &str,
        restored_from: Option<u64>,
        log: &dyn Fn(&str),
        cancelled: &dyn Fn() -> bool,
    ) -> Result<u64> {
        // domains whose files carry a value that changes are written again with their own
        // applied value (the NetBIOS name follows the host name)
        let running = self.system.hostname().ok();
        let changed = changed_keys(&steps, running.as_deref());
        let mut followers = Vec::new();
        for (key, applier) in &self.appliers {
            if steps.iter().any(|s| &s.key == key) || !changed.iter().any(|k| applier.follows(k)) {
                continue;
            }
            // a key rynas never applied has no files of its own to correct
            let Some(v) = self.applied(key)? else { continue };
            log(&format!("{key}: written again, it follows {}", changed.join(", ")));
            followers.push(Step {
                key: key.clone(),
                applier: applier.clone(),
                old: Some(v.clone()),
                new: Some(v),
                follow: true,
            });
        }
        steps.extend(followers);
        // domains run in their declared order (users before the shares that name them)
        steps.sort_by(|a, b| (a.applier.order(), &a.key).cmp(&(b.applier.order(), &b.key)));
        let rev = self.next_rev()?;
        let backup_dir = self.opts.state_dir.join("backup").join(rev.to_string());
        log(&format!(
            "applying revision {rev} ({}) by {author}",
            steps
                .iter()
                .map(|s| s.key.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        ));
        // what the reloads start (a timer that fires at once) may ask for the new value before
        // the revision is saved: it is visible as the value being applied until then
        // (cleared on every way out, a panic included; a rollback clears it first)
        let applying = Applying::set(
            &self.applying,
            steps.iter().filter(|s| !s.follow).map(|s| (s.key.clone(), s.new.clone())).collect(),
        );
        let piped = self.run_pipeline(&steps, &backup_dir, log, cancelled);
        let (written, restore) = match piped {
            Ok(r) => r,
            Err(e) => {
                drop(applying);
                let _ = std::fs::remove_dir_all(&backup_dir);
                return Err(e);
            }
        };
        let committed = self.commit(rev, owner, author, comment, restored_from, &steps, &written);
        drop(applying);
        if let Err(e) = committed {
            log(&format!("saving the revision failed: {e}; rolling back"));
            self.rollback(&steps, &restore, steps.len(), log);
            let _ = std::fs::remove_dir_all(&backup_dir);
            return Err(e);
        }
        log(&format!("revision {rev} applied"));
        for s in steps.iter().filter(|s| !s.follow) {
            s.applier.committed(s.old.as_ref(), s.new.as_ref());
        }
        if let Err(e) = self.prune() {
            tracing::warn!("revision retention: {e}");
        }
        Ok(rev)
    }

    fn next_rev(&self) -> Result<u64> {
        let v: Option<String> = self
            .db()
            .query_row("SELECT v FROM meta WHERE k = 'next_rev'", [], |r| r.get(0))
            .optional()?;
        Ok(v.and_then(|v| v.parse().ok()).unwrap_or(1))
    }

    fn run_pipeline(
        &self,
        steps: &[Step],
        backup_dir: &Path,
        log: &dyn Fn(&str),
        cancelled: &dyn Fn() -> bool,
    ) -> Result<(Vec<Written>, Vec<Restore>)> {
        let mut ctx = self.ctx_logging(log);
        ctx.new_hostname = hostname_change(steps, self.system.hostname().ok().as_deref());
        // follow steps whose files could not be rendered or checked: left as they are, with a
        // warning (a follower never fails the apply of the key it follows)
        let mut skipped = vec![false; steps.len()];
        let fail = |key: &str, what: &str, e: String| {
            let m = format!("{key}: {what}: {e}");
            log(&m);
            ConfigError::Apply(m)
        };

        // 1. render
        struct Planned {
            step: usize,
            file: ManagedFile,
            real: PathBuf,
            text: String,
            hash: String,
            unchanged: bool,
        }
        let mut planned: Vec<Planned> = Vec::new();
        for (i, s) in steps.iter().enumerate() {
            let files = match &s.new {
                Some(v) => s.applier.render(v, &ctx),
                None => s.applier.render_removed(s.old.as_ref(), &ctx).inspect(|f| {
                    log(&if f.is_empty() {
                        format!("{}: removed, its files are no longer managed", s.key)
                    } else {
                        format!("{}: removed, putting back what it leaves behind", s.key)
                    })
                }),
            };
            let files = match files {
                Ok(f) => f,
                Err(e) if s.follow => {
                    log(&format!("{}: warning: not written again (render: {e})", s.key));
                    skipped[i] = true;
                    continue;
                }
                Err(e) => return Err(fail(&s.key, "render", e)),
            };
            for f in files {
                if !f.path.is_absolute() {
                    return Err(fail(
                        &s.key,
                        "render",
                        format!("{} is not absolute", f.path.display()),
                    ));
                }
                if planned.iter().any(|p| p.file.path == f.path) {
                    return Err(fail(
                        &s.key,
                        "render",
                        format!("{} rendered twice", f.path.display()),
                    ));
                }
                let real = ctx.path(&f.path);
                let (text, hash, unchanged) = if f.kind == FileKind::Absent {
                    (String::new(), String::new(), !real.exists())
                } else {
                    let existing = std::fs::read_to_string(&real).ok();
                    let (text, hash) = render_final(&f.kind, &f.content, existing.as_deref());
                    let unchanged = existing.as_deref() == Some(text.as_str());
                    (text, hash, unchanged)
                };
                planned.push(Planned {
                    step: i,
                    file: f,
                    real,
                    text,
                    hash,
                    unchanged,
                });
            }
        }
        if cancelled() {
            return Err(ConfigError::Cancelled);
        }

        // 2. candidates next to their targets
        let cleanup = |planned: &[Planned]| {
            for p in planned {
                let _ = std::fs::remove_file(candidate_path(&p.real));
            }
        };
        let absent = |p: &Planned| p.file.kind == FileKind::Absent;
        for p in planned.iter().filter(|p| !p.unchanged && !absent(p)) {
            log(&format!("writing {}", p.file.path.display()));
            if let Err(e) = write_synced(&candidate_path(&p.real), p.text.as_bytes(), p.file.mode) {
                cleanup(&planned);
                return Err(fail(&steps[p.step].key, "write", e.to_string()));
            }
            if let Some(g) = &p.file.group
                && let Err(e) = set_group(ctx.root, &candidate_path(&p.real), g)
            {
                cleanup(&planned);
                return Err(fail(&steps[p.step].key, "write", e));
            }
        }

        // 3. validate
        for (i, s) in steps.iter().enumerate() {
            let cands: Vec<Candidate> = planned
                .iter()
                .filter(|p| p.step == i && !absent(p))
                .map(|p| Candidate {
                    file: &p.file,
                    staged: if p.unchanged {
                        p.real.clone()
                    } else {
                        candidate_path(&p.real)
                    },
                })
                .collect();
            if let Err(e) = s.applier.check_files(&cands, &ctx) {
                if s.follow {
                    log(&format!("{}: warning: not written again (validation failed: {e})", s.key));
                    skipped[i] = true;
                    continue;
                }
                cleanup(&planned);
                return Err(fail(&s.key, "validation failed", e));
            }
        }
        let (dropped, planned): (Vec<Planned>, Vec<Planned>) = planned.into_iter().partition(|p| skipped[p.step]);
        cleanup(&dropped);
        if cancelled() {
            cleanup(&planned);
            return Err(ConfigError::Cancelled);
        }

        // 4. backup and atomic replace: the point of no return
        let mut restore: Vec<Restore> = Vec::new();
        for (n, p) in planned.iter().enumerate().filter(|(_, p)| !p.unchanged) {
            let r = (|| -> std::io::Result<Restore> {
                let owner = std::fs::metadata(&p.real).ok().map(|m| {
                    use std::os::unix::fs::MetadataExt;
                    (m.mode() & 0o7777, m.uid(), m.gid())
                });
                let backup = if p.real.exists() {
                    let b = under_root(&backup_dir.join("files"), &p.file.path);
                    if let Some(d) = b.parent() {
                        std::fs::create_dir_all(d)?;
                    }
                    std::fs::copy(&p.real, &b)?;
                    Some(b)
                } else {
                    None
                };
                if absent(p) {
                    log(&format!("removing {}", p.file.path.display()));
                    std::fs::remove_file(&p.real)?;
                } else {
                    rename_synced(&candidate_path(&p.real), &p.real)?;
                }
                ctx.replaced.lock().unwrap().push(p.real.clone());
                Ok(Restore {
                    target: p.real.clone(),
                    backup,
                    owner,
                })
            })();
            match r {
                Ok(r) => restore.push(r),
                Err(e) => {
                    let err = fail(&steps[p.step].key, "replace", e.to_string());
                    cleanup(&planned[n..]);
                    self.rollback(steps, &restore, 0, log);
                    return Err(err);
                }
            }
        }

        // 5. reload
        for (n, s) in steps.iter().enumerate() {
            if s.follow {
                // only what reads the followed value; a failure is a warning
                if let (false, Some(v)) = (skipped[n], &s.new) {
                    log(&format!("{}: reloading (follows)", s.key));
                    if let Err(e) = s.applier.follow_reload(v, &ctx) {
                        log(&format!("{}: warning: {e}", s.key));
                    }
                }
                continue;
            }
            log(&format!("{}: reloading", s.key));
            if let Err(e) = s.applier.reconcile(s.old.as_ref(), s.new.as_ref(), &ctx) {
                let err = fail(&s.key, "reload", e);
                self.rollback(steps, &restore, n + 1, log);
                return Err(err);
            }
        }
        restart_at_end(&ctx);

        // 6. health check (of the keys this apply changes: a follower's state is its own)
        for s in steps.iter().filter(|s| !s.follow) {
            if let Err(e) = s.applier.health(s.new.as_ref(), &ctx) {
                let err = fail(&s.key, "health check", e);
                self.rollback(steps, &restore, steps.len(), log);
                return Err(err);
            }
        }
        log("health checks passed");

        let written = planned
            .into_iter()
            // a file that must not exist, or left behind by a removed key, is not tracked by
            // the drift check
            .filter(|p| p.file.kind != FileKind::Absent && steps[p.step].new.is_some() && !skipped[p.step])
            .map(|p| Written {
                path: p.file.path,
                key: steps[p.step].key.clone(),
                kind: p.file.kind,
                hash: p.hash,
            })
            .collect();
        Ok((written, restore))
    }

    /// Puts the previous files back and reloads the first `reloaded` steps with their old
    /// values. Best effort: failures are logged.
    fn rollback(&self, steps: &[Step], restore: &[Restore], reloaded: usize, log: &dyn Fn(&str)) {
        log("rolling back");
        // what the rollback's reloads start belongs to the applied value again
        self.applying.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clear();
        let mut ctx = self.ctx_logging(log);
        ctx.rolling_back = true;
        // the apply renamed the host (its files, its services) and the previous name goes
        // back: what announces it restarts at the end, after the name is back
        let name = |v: &Option<Value>| v.as_ref().and_then(|v| v.get("hostname")?.as_str().map(str::to_string));
        ctx.hostname_reverted = steps[..reloaded].iter().any(|s| {
            !s.follow && s.key == crate::domain::HOSTNAME_KEY && name(&s.old).is_some_and(|o| Some(o) != name(&s.new))
        });
        for r in restore.iter().rev() {
            ctx.replaced.lock().unwrap().push(r.target.clone());
            let res = match &r.backup {
                Some(b) => {
                    let cand = candidate_path(&r.target);
                    std::fs::copy(b, &cand)
                        .and_then(|_| match r.owner {
                            Some(o) => restore_owner(&cand, o),
                            None => Ok(()),
                        })
                        .and_then(|_| rename_synced(&cand, &r.target))
                        .inspect_err(|_| {
                            let _ = std::fs::remove_file(&cand);
                        })
                }
                None => match std::fs::remove_file(&r.target) {
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
                    r => r,
                },
            };
            match res {
                Ok(()) => log(&format!("restored {}", r.target.display())),
                Err(e) => log(&format!("cannot restore {}: {e}", r.target.display())),
            }
        }
        for s in steps[..reloaded].iter().rev() {
            let r = match (s.follow, &s.old) {
                (true, Some(v)) => s.applier.follow_reload(v, &ctx),
                (true, None) => Ok(()),
                (false, _) => s.applier.reconcile(s.new.as_ref(), s.old.as_ref(), &ctx),
            };
            if let Err(e) = r {
                log(&format!(
                    "{}: reload of the previous configuration failed: {e}",
                    s.key
                ));
            }
        }
        // after the host name is back (it rolls back after the domains that follow it)
        restart_at_end(&ctx);
    }

    #[allow(clippy::too_many_arguments)]
    fn commit(
        &self,
        rev: u64,
        owner: &str,
        author: &str,
        comment: &str,
        restored_from: Option<u64>,
        steps: &[Step],
        written: &[Written],
    ) -> Result<()> {
        let mut db = self.db();
        let tx = db.transaction()?;
        for s in steps {
            if s.follow {
                // only its files changed: they are recorded below (a follower left as it was
                // keeps its records)
                if written.iter().any(|w| w.key == s.key) {
                    tx.execute("DELETE FROM managed_files WHERE key = ?1", [&s.key])?;
                }
                continue;
            }
            match &s.new {
                Some(v) => tx.execute(
                    "INSERT INTO config (key, value, rev) VALUES (?1, ?2, ?3)
                     ON CONFLICT (key) DO UPDATE SET value = excluded.value, rev = excluded.rev",
                    params![s.key, v.to_string(), rev as i64],
                )?,
                None => tx.execute("DELETE FROM config WHERE key = ?1", [&s.key])?,
            };
            tx.execute("DELETE FROM managed_files WHERE key = ?1", [&s.key])?;
            tx.execute(
                "DELETE FROM pending WHERE owner = ?1 AND key = ?2",
                params![owner, s.key],
            )?;
            tx.execute(
                "DELETE FROM pending_groups WHERE owner = ?1 AND key = ?2",
                params![owner, s.key],
            )?;
        }
        for w in written {
            tx.execute(
                "INSERT OR REPLACE INTO managed_files (path, key, kind, sha256, rev)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![
                    w.path.to_string_lossy(),
                    w.key,
                    serde_json::to_string(&w.kind)?,
                    w.hash,
                    rev as i64
                ],
            )?;
        }
        let snapshot: BTreeMap<String, Value> = {
            let mut st = tx.prepare("SELECT key, value FROM config")?;
            st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
                .map(|r| {
                    let (k, v) = r?;
                    Ok((k, serde_json::from_str(&v).unwrap_or(Value::Null)))
                })
                .collect::<rusqlite::Result<_>>()?
        };
        let changes: Vec<StoredChange> = steps
            .iter()
            .filter(|s| !s.follow)
            .map(|s| StoredChange {
                key: s.key.clone(),
                old: s.old.clone(),
                new: s.new.clone(),
            })
            .collect();
        let files: Vec<String> = written
            .iter()
            .map(|w| w.path.to_string_lossy().into_owned())
            .collect();
        tx.execute(
            "INSERT INTO revisions (id, author, ts_ms, comment, restored_from, changes, snapshot, files)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                rev as i64,
                author,
                now_ms() as i64,
                comment,
                restored_from.map(|r| r as i64),
                serde_json::to_string(&changes)?,
                serde_json::to_string(&snapshot)?,
                serde_json::to_string(&files)?
            ],
        )?;
        tx.execute(
            "INSERT INTO meta (k, v) VALUES ('next_rev', ?1)
             ON CONFLICT (k) DO UPDATE SET v = excluded.v",
            [(rev + 1).to_string()],
        )?;
        tx.commit()?;
        drop(db);
        self.pending_changed();
        Ok(())
    }

    /// Drops revisions beyond the retention (count and age), with their file backups.
    fn prune(&self) -> Result<()> {
        let cutoff = now_ms().saturating_sub(self.opts.keep_age.as_millis() as u64) as i64;
        let doomed: Vec<i64> = {
            let db = self.db();
            let mut st = db.prepare("SELECT id, ts_ms FROM revisions ORDER BY id DESC")?;
            let rows = st
                .query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            rows.into_iter()
                .enumerate()
                .filter(|(i, (_, ts))| *i > 0 && (*i >= self.opts.keep_revisions || *ts <= cutoff))
                .map(|(_, (id, _))| id)
                .collect()
        };
        for id in doomed {
            self.db()
                .execute("DELETE FROM revisions WHERE id = ?1", [id])?;
            let _ =
                std::fs::remove_dir_all(self.opts.state_dir.join("backup").join(id.to_string()));
        }
        self.prune_overwrites();
        Ok(())
    }

    fn summary(row: &rusqlite::Row) -> rusqlite::Result<(RevisionSummary, String, String)> {
        let changes: String = row.get(5)?;
        let keys = serde_json::from_str::<Vec<StoredChange>>(&changes)
            .map(|c| c.into_iter().map(|c| c.key).collect())
            .unwrap_or_default();
        Ok((
            RevisionSummary {
                id: row.get::<_, i64>(0)? as u64,
                author: row.get(1)?,
                ts_ms: row.get::<_, i64>(2)? as u64,
                comment: row.get(3)?,
                restored_from: row.get::<_, Option<i64>>(4)?.map(|v| v as u64),
                keys,
            },
            changes,
            row.get(6)?,
        ))
    }

    /// Revisions, newest first.
    pub fn revisions(&self, limit: usize) -> Result<Vec<RevisionSummary>> {
        let db = self.db();
        let mut st = db.prepare(
            "SELECT id, author, ts_ms, comment, restored_from, changes, files
             FROM revisions ORDER BY id DESC LIMIT ?1",
        )?;
        let r = st
            .query_map([limit as i64], |r| Self::summary(r).map(|s| s.0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(r)
    }

    /// A revision with its semantic diff.
    pub fn revision(&self, id: u64) -> Result<RevisionDetail> {
        let (revision, changes, files) = self
            .db()
            .query_row(
                "SELECT id, author, ts_ms, comment, restored_from, changes, files
                 FROM revisions WHERE id = ?1",
                [id as i64],
                Self::summary,
            )
            .optional()?
            .ok_or_else(|| ConfigError::NotFound(format!("revision {id}")))?;
        let changes: Vec<StoredChange> = serde_json::from_str(&changes)?;
        let diff: Vec<DiffEntry> = changes
            .iter()
            .flat_map(|c| diff(&c.key, c.old.as_ref(), c.new.as_ref()))
            .collect();
        Ok(RevisionDetail {
            revision,
            diff,
            files: serde_json::from_str(&files)?,
        })
    }

    /// The whole configuration right after revision `id` (key → applied value).
    pub fn revision_snapshot(&self, id: u64) -> Result<BTreeMap<String, Value>> {
        let snapshot: Option<String> = self
            .db()
            .query_row(
                "SELECT snapshot FROM revisions WHERE id = ?1",
                [id as i64],
                |r| r.get(0),
            )
            .optional()?;
        Ok(serde_json::from_str(&snapshot.ok_or_else(|| {
            ConfigError::NotFound(format!("revision {id}"))
        })?)?)
    }

    /// "Restore revision N": stages, in `owner`'s changeset, every key whose applied value
    /// differs from the configuration right after revision N. History is never rewritten:
    /// applying the changeset creates a new revision. Returns the number of keys staged.
    pub fn restore(&self, owner: &str, id: u64) -> Result<u32> {
        let snapshot = self.revision_snapshot(id)?;
        let mut staged = 0;
        for key in self.appliers.keys() {
            let applied = self.applied(key)?;
            let target = snapshot
                .get(key)
                .cloned()
                .map(|v| self.history_value(key, v))
                .map(|v| self.appliers[key].restored(v, applied.as_ref()));
            // (an applied value that differs only by a request that already ran is the same)
            if target == applied || target == applied.map(|v| self.history_value(key, v)) {
                continue;
            }
            if self.stage_inner(owner, key, target, Some(id))? {
                staged += 1;
            }
        }
        Ok(staged)
    }

    /// `v` brought back from the past for `key` as it would be staged
    /// ([`Applier::restored`] against the applied value); unknown keys as they are.
    pub fn restored_value(&self, key: &str, v: Value) -> Result<Value> {
        let Some(a) = self.appliers.get(key) else { return Ok(v) };
        Ok(a.restored(self.history_value(key, v), self.applied(key)?.as_ref()))
    }

    /// Stages a whole set of values (e.g. from an imported archive), each through
    /// [`Applier::restored`]. Keys without a registered domain are skipped.
    pub fn stage_values(&self, owner: &str, values: &BTreeMap<String, Value>) -> Result<u32> {
        let mut staged = 0;
        for (key, v) in values {
            if !self.appliers.contains_key(key) {
                tracing::warn!("import: no domain for {key}, skipped");
                continue;
            }
            let applied = self.applied(key)?;
            let v = self.appliers[key].restored(self.history_value(key, v.clone()), applied.as_ref());
            if applied.as_ref() == Some(&v) || applied.map(|a| self.history_value(key, a)).as_ref() == Some(&v) {
                continue;
            }
            if self.stage(owner, key, Some(v))? {
                staged += 1;
            }
        }
        Ok(staged)
    }

    /// Managed files that no longer match what rynas wrote.
    pub fn drift(&self) -> Result<DriftReport> {
        let rows = {
            let db = self.db();
            let mut st =
                db.prepare("SELECT path, key, kind, sha256 FROM managed_files ORDER BY path")?;
            st.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?
        };
        let mut report = DriftReport {
            checked: rows.len() as u32,
            entries: Vec::new(),
            state: Vec::new(),
        };
        let ctx = self.ctx();
        for (key, a) in &self.appliers {
            let applied = self.applied(key)?;
            match a.state_drift(applied.as_ref(), &ctx) {
                Ok(mut s) => report.state.append(&mut s),
                Err(e) => tracing::warn!("{key}: state drift check: {e}"),
            }
        }
        for (path, key, kind, expected) in rows {
            let kind: FileKind = serde_json::from_str(&kind)?;
            let real = under_root(&self.opts.root, Path::new(&path));
            let (status, actual) = match std::fs::read(&real) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => (DriftStatus::Missing, None),
                Err(e) => return Err(e.into()),
                Ok(data) => {
                    let actual = current_hash(&kind, &String::from_utf8_lossy(&data));
                    if actual.as_deref() == Some(expected.as_str()) {
                        continue;
                    }
                    (DriftStatus::Modified, actual)
                }
            };
            report.entries.push(DriftEntry {
                path,
                key,
                status,
                expected_sha256: expected,
                actual_sha256: actual,
            });
        }
        Ok(report)
    }

    /// Resolves drift by taking the system's current state: stages the domain's import as
    /// a pending change of `owner`.
    pub fn drift_import(&self, owner: &str, key: &str) -> Result<u32> {
        let a = self.applier(key)?;
        let v = a
            .import(&self.ctx())
            .map_err(|e| ConfigError::Invalid(e.into()))?
            .ok_or_else(|| {
                ConfigError::Invalid(format!("{key} cannot import from the system").into())
            })?;
        Ok(self.stage(owner, key, Some(v))? as u32)
    }

    /// Resolves drift by writing the applied configuration of `key` again (no new revision;
    /// the replaced files are kept under `backup/overwrite-<time>/`, the newest ten of them).
    pub fn drift_overwrite(&self, key: &str, log: &dyn Fn(&str)) -> Result<()> {
        let _apply = self.apply_lock.lock().unwrap();
        self.drift_overwrite_locked(key, log)
    }

    /// Writes the applied configuration of `key` again when it renders differently now from
    /// the files recorded for it: for a domain whose files also carry something outside the
    /// configuration store that just changed (the firewall's local networks in the rsync
    /// daemon's `hosts allow`). Same rewrite as [`Config::drift_overwrite`] (checks, reload,
    /// health, rollback on failure, no new revision). `false`: never applied, nothing
    /// different, or one of its files was changed by hand (left alone: the drift report shows
    /// it and the user decides). Blocking: waits for a running apply.
    pub fn rerender(&self, key: &str, log: &dyn Fn(&str)) -> Result<bool> {
        let _apply = self.apply_lock.lock().unwrap();
        let applier = self.applier(key)?.clone();
        let Some(value) = self.applied(key)? else {
            return Ok(false);
        };
        match self.renders_differently(key, applier.as_ref(), &value)? {
            Rendered::Same => Ok(false),
            Rendered::HandEdited => {
                log(&format!("{key}: changed by hand, not written again (see the drift report)"));
                Ok(false)
            }
            Rendered::Failed(e) => Err(ConfigError::Invalid(e.into())),
            Rendered::Changed => self.drift_overwrite_locked(key, log).map(|()| true),
        }
    }

    /// [`Config::drift_overwrite`] with `apply_lock` already held by the caller.
    fn drift_overwrite_locked(&self, key: &str, log: &dyn Fn(&str)) -> Result<()> {
        let applier = self.applier(key)?.clone();
        let value = self
            .applied(key)?
            .ok_or_else(|| ConfigError::NotFound(format!("applied configuration of {key}")))?;
        let steps = [Step {
            key: key.into(),
            applier,
            old: Some(value.clone()),
            new: Some(value),
            follow: false,
        }];
        let backup_dir = self
            .opts
            .state_dir
            .join("backup")
            .join(format!("overwrite-{}", now_ms()));
        log(&format!("{key}: writing the applied configuration again"));
        let (written, _) = self.run_pipeline(&steps, &backup_dir, log, &|| false)?;
        let rev = self.applied_rev(key)?;
        let mut db = self.db();
        let tx = db.transaction()?;
        let paths: HashSet<String> = written
            .iter()
            .map(|w| w.path.to_string_lossy().into_owned())
            .collect();
        tx.execute("DELETE FROM managed_files WHERE key = ?1", [key])?;
        for w in &written {
            tx.execute(
                "INSERT OR REPLACE INTO managed_files (path, key, kind, sha256, rev)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![
                    w.path.to_string_lossy(),
                    w.key,
                    serde_json::to_string(&w.kind)?,
                    w.hash,
                    rev
                ],
            )?;
        }
        tx.commit()?;
        drop(db);
        log(&format!("{key}: {} files written", paths.len()));
        self.prune_overwrites();
        Ok(())
    }

    /// Drops the oldest file backups of [`Config::drift_overwrite`]: [`Config::prune`] only
    /// knows revision folders, and every update that changes a template leaves another set.
    fn prune_overwrites(&self) {
        let cutoff = now_ms().saturating_sub(self.opts.keep_age.as_millis() as u64);
        let Ok(rd) = std::fs::read_dir(self.opts.state_dir.join("backup")) else {
            return;
        };
        let mut found: Vec<(u64, PathBuf)> = rd
            .flatten()
            .filter_map(|e| {
                let ms = e.file_name().to_str()?.strip_prefix("overwrite-")?.parse::<u64>().ok()?;
                Some((ms, e.path()))
            })
            .collect();
        found.sort_by_key(|a| std::cmp::Reverse(a.0));
        for (i, (ms, path)) in found.into_iter().enumerate() {
            // the newest one always stays, as the latest revision does
            if i > 0 && (i >= KEEP_OVERWRITES || ms <= cutoff) {
                let _ = std::fs::remove_dir_all(path);
            }
        }
    }

    /// After rynas itself was updated: writes again the applied configuration of each key
    /// whose files this build renders differently from what an older build wrote (a new
    /// template line, a fixed default), the way a package's postinst redeploys its managed
    /// configuration. Runs once per `version` (the one that last checked is kept in `meta`;
    /// none recorded counts as an update). A key one of whose files was changed or removed
    /// by hand is left alone: the drift report shows it and the user decides. Each rewrite is
    /// [`Config::drift_overwrite`] (checks, reload, health, rollback on failure, no new
    /// revision). `None` when this version already checked. Holds the apply lock throughout:
    /// a render stores state some domains' checks read (the scheduler's tasks), and the files
    /// it compares must not be halfway through an apply.
    pub fn refresh_rendered(&self, version: &str, log: &dyn Fn(&str)) -> Result<Option<Refreshed>> {
        let _apply = self.apply_lock.lock().unwrap();
        let stored: Option<String> = self
            .db()
            .query_row("SELECT v FROM meta WHERE k = ?1", [RENDERED_BY], |r| r.get(0))
            .optional()?;
        if stored.as_deref() == Some(version) {
            return Ok(None);
        }
        let mut out = Refreshed::default();
        let mut keys: Vec<(&String, &Arc<dyn Applier>)> = self.appliers.iter().collect();
        keys.sort_by_key(|(k, a)| (a.order(), (*k).clone()));
        for (key, applier) in keys {
            let Some(value) = self.applied(key)? else { continue };
            match self.renders_differently(key, applier.as_ref(), &value)? {
                Rendered::Same => {}
                Rendered::HandEdited => {
                    log(&format!("{key}: changed by hand, kept as it is (see the drift report)"));
                    out.kept.push(key.clone());
                }
                Rendered::Failed(e) => {
                    log(&format!("{key}: render: {e}"));
                    out.failed.push((key.clone(), e));
                }
                Rendered::Changed => match self.drift_overwrite_locked(key, log) {
                    Ok(()) => out.written.push(key.clone()),
                    Err(e) => out.failed.push((key.clone(), e.to_string())),
                },
            }
        }
        self.db().execute(
            "INSERT OR REPLACE INTO meta (k, v) VALUES (?1, ?2)",
            params![RENDERED_BY, version],
        )?;
        Ok(Some(out))
    }

    /// Compares what `applier` renders now for `value` with the files recorded for `key`.
    fn renders_differently(&self, key: &str, applier: &dyn Applier, value: &Value) -> Result<Rendered> {
        let recorded: Vec<(String, String, String)> = {
            let db = self.db();
            let mut st = db.prepare("SELECT path, kind, sha256 FROM managed_files WHERE key = ?1")?;
            st.query_map([key], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
                .collect::<rusqlite::Result<Vec<_>>>()?
        };
        let ctx = self.ctx();
        for (path, kind, sha) in &recorded {
            let kind: FileKind = serde_json::from_str(kind)?;
            let on_disk = ctx.read(Path::new(path)).and_then(|t| current_hash(&kind, &t));
            if on_disk.as_deref() != Some(sha.as_str()) {
                return Ok(Rendered::HandEdited);
            }
        }
        let files = match applier.render(value, &ctx) {
            Ok(f) => f,
            Err(e) => return Ok(Rendered::Failed(e)),
        };
        let mut now: BTreeMap<String, String> = BTreeMap::new();
        for f in &files {
            if f.kind == FileKind::Absent {
                if ctx.path(&f.path).exists() {
                    return Ok(Rendered::Changed);
                }
                continue;
            }
            let existing = ctx.read(&f.path);
            now.insert(f.path.to_string_lossy().into_owned(), render_final(&f.kind, &f.content, existing.as_deref()).1);
        }
        let before: BTreeMap<String, String> = recorded.into_iter().map(|(p, _, s)| (p, s)).collect();
        Ok(if now == before { Rendered::Same } else { Rendered::Changed })
    }

    fn applied_rev(&self, key: &str) -> Result<Option<i64>> {
        Ok(self
            .db()
            .query_row("SELECT rev FROM config WHERE key = ?1", [key], |r| r.get(0))
            .optional()?)
    }
}

/// The gid of `group` in `<root>/etc/group`.
pub fn group_id(root: &Path, group: &str) -> Option<u32> {
    let text = std::fs::read_to_string(under_root(root, Path::new("/etc/group"))).ok()?;
    text.lines().find_map(|l| {
        let mut f = l.split(':');
        (f.next() == Some(group))
            .then(|| f.nth(1).and_then(|g| g.parse().ok()))
            .flatten()
    })
}

/// Gives `path` to `root:<group>` ([`crate::ManagedFile::group`]). A group missing below the
/// configuration root is skipped (test roots); so is a refused chown when not running as root.
fn set_group(root: &Path, path: &Path, group: &str) -> std::result::Result<(), String> {
    let Some(gid) = group_id(root, group) else {
        return Ok(());
    };
    match std::os::unix::fs::chown(path, Some(0), Some(gid)) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied && !is_root() => Ok(()),
        Err(e) => Err(format!("{}: chown to root:{group}: {e}", path.display())),
    }
}

/// Puts back the mode and owner of a restored file. A refused chown is skipped when not
/// running as root (tests).
fn restore_owner(path: &Path, (mode, uid, gid): (u32, u32, u32)) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    match std::os::unix::fs::chown(path, Some(uid), Some(gid)) {
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied && !is_root() => {}
        r => r?,
    }
    // after the chown, which may clear set-id bits
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
}

fn is_root() -> bool {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata("/proc/self").is_ok_and(|m| m.uid() == 0)
}
