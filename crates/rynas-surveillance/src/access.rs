//! rynasd's access list (`/run/rynas/surveillance/access.json`,
//! [`ACCESS_FILE`]): the NAS users, their groups and who is an administrator, rewritten by
//! rynasd when users or groups change and announced with `POST internal/sync`. The per-camera
//! rights are joined with the plugin's grants in `crate::camera::rights`.
//!
//! **Owner: work package E.**
//!
//! [`AccessList::reload`] reads the file (at the daemon's start and on every `internal/sync`),
//! skips a revision already applied and keeps the old list when the file cannot be read
//! (logged once until it can again).

use std::path::{Path, PathBuf};
use std::sync::RwLock;
use std::sync::atomic::{AtomicBool, Ordering};

use rynas_api_types::surveillance::internal::{ACCESS_FILE, AccessFile, AccessUser};

/// The current access list.
#[derive(Debug, Default)]
pub struct AccessList {
    file: RwLock<AccessFile>,
    /// Another file than [`ACCESS_FILE`] (tests, a manual run).
    path: RwLock<Option<PathBuf>>,
    /// A failed read was logged: the next ones are quiet until one succeeds.
    warned: AtomicBool,
}

impl AccessList {
    /// The default path below a configuration root.
    pub fn default_path() -> &'static Path {
        Path::new(ACCESS_FILE)
    }

    /// Reads another file than [`ACCESS_FILE`] from now on.
    pub fn set_path(&self, path: PathBuf) {
        *self.path.write().unwrap_or_else(|e| e.into_inner()) = Some(path);
    }

    /// The file [`AccessList::reload_default`] reads.
    pub fn path(&self) -> PathBuf {
        self.path.read().unwrap_or_else(|e| e.into_inner()).clone().unwrap_or_else(|| Self::default_path().to_path_buf())
    }

    /// [`AccessList::reload`] of [`AccessList::path`].
    pub fn reload_default(&self) -> Result<bool, String> {
        self.reload(&self.path())
    }

    /// Reads `path` again; `Ok(true)` when a new revision was applied. On an error the list
    /// stays as it was.
    pub fn reload(&self, path: &Path) -> Result<bool, String> {
        let read = std::fs::read(path).map_err(|e| e.to_string()).and_then(|b| serde_json::from_slice::<AccessFile>(&b).map_err(|e| e.to_string()));
        let f = match read {
            Ok(f) => f,
            Err(e) => {
                let e = format!("{}: {e}", path.display());
                if !self.warned.swap(true, Ordering::SeqCst) {
                    tracing::warn!("access list: {e}: the previous one stays");
                }
                return Err(e);
            }
        };
        self.warned.store(false, Ordering::SeqCst);
        let mut cur = self.file.write().unwrap_or_else(|e| e.into_inner());
        if cur.revision != 0 && cur.revision == f.revision {
            return Ok(false);
        }
        tracing::info!("access list: revision {} ({} users)", f.revision, f.users.len());
        *cur = f;
        Ok(true)
    }

    /// Replaces the list (tests, and [`AccessList::reload`]).
    pub fn replace(&self, f: AccessFile) {
        *self.file.write().unwrap_or_else(|e| e.into_inner()) = f;
    }

    /// One user.
    pub fn user(&self, name: &str) -> Option<AccessUser> {
        self.file.read().unwrap_or_else(|e| e.into_inner()).users.iter().find(|u| u.name == name).cloned()
    }

    /// Every user of the list.
    pub fn users(&self) -> Vec<AccessUser> {
        self.file.read().unwrap_or_else(|e| e.into_inner()).users.clone()
    }

    /// The applied revision.
    pub fn revision(&self) -> u64 {
        self.file.read().unwrap_or_else(|e| e.into_inner()).revision
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(p: &Path, revision: u64, names: &[&str]) {
        let f = AccessFile { revision, users: names.iter().map(|n| AccessUser { name: (*n).into(), groups: vec!["family".into()], admin: *n == "admin" }).collect() };
        std::fs::write(p, serde_json::to_vec(&f).unwrap()).unwrap();
    }

    #[test]
    fn reloads_new_revisions_and_keeps_the_old_list_on_errors() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("access.json");
        let a = AccessList::default();
        assert_eq!(a.path(), AccessList::default_path());
        a.set_path(p.clone());
        assert!(a.reload_default().is_err(), "missing");
        write(&p, 1, &["admin", "bob"]);
        assert_eq!(a.reload_default(), Ok(true));
        assert!(a.user("admin").unwrap().admin && !a.user("bob").unwrap().admin);
        assert_eq!(a.reload_default(), Ok(false), "same revision");
        std::fs::write(&p, b"{not json").unwrap();
        assert!(a.reload_default().is_err());
        assert_eq!((a.revision(), a.user("bob").is_some()), (1, true), "the old list stays");
        // a new revision replaces the whole list
        write(&p, 2, &["carol"]);
        assert_eq!(a.reload_default(), Ok(true));
        assert!(a.user("bob").is_none() && a.user("carol").is_some());
    }
}
