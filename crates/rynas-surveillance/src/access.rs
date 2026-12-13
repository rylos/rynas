//! rynasd's access list (`/run/rynas/surveillance/access.json`,
//! [`ACCESS_FILE`]): the NAS users, their groups and who is an administrator, rewritten by
//! rynasd when users or groups change and announced with `POST internal/sync`. The per-camera
//! rights are joined with the plugin's grants in `crate::camera::rights`.
//!
//! **Owner: work package E.**
//!
//! Todo (E): [`AccessList::reload`] (read, skip a revision already applied, keep the old list
//! when the file is unreadable, log once); read at start too.

use std::path::Path;
use std::sync::RwLock;

use rynas_api_types::surveillance::internal::{ACCESS_FILE, AccessFile, AccessUser};

/// The current access list.
#[derive(Debug, Default)]
pub struct AccessList {
    file: RwLock<AccessFile>,
}

impl AccessList {
    /// The default path below a configuration root.
    pub fn default_path() -> &'static Path {
        Path::new(ACCESS_FILE)
    }

    /// Reads `path` again; `Ok(true)` when a new revision was applied. Todo (E).
    pub fn reload(&self, path: &Path) -> Result<bool, String> {
        let _ = path;
        Ok(false)
    }

    /// Replaces the list (tests, and [`AccessList::reload`]).
    pub fn replace(&self, f: AccessFile) {
        *self.file.write().unwrap_or_else(|e| e.into_inner()) = f;
    }

    /// One user.
    pub fn user(&self, name: &str) -> Option<AccessUser> {
        self.file.read().unwrap_or_else(|e| e.into_inner()).users.iter().find(|u| u.name == name).cloned()
    }

    /// The applied revision.
    pub fn revision(&self) -> u64 {
        self.file.read().unwrap_or_else(|e| e.into_inner()).revision
    }
}
