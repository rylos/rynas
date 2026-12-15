//! Where recordings go: the folder rynasd gives in its storage file
//! ([`rynas_api_types::surveillance::internal::STORAGE_FILE`]; `@surveillance` on the chosen
//! volume), read at the daemon's start and on `internal/sync`. Frozen contract of
//! `docs/surveillance/v2-work-packages.md`.
//!
//! No storage file (nothing chosen yet), or a folder the plugin cannot write: no recording,
//! the cameras show `no_storage`; the prebuffer and the events still run.

use std::path::{Path, PathBuf};
use std::sync::RwLock;

use rynas_api_types::surveillance::internal::StorageFile;

/// The recordings folder as rynasd gave it.
#[derive(Debug, Default)]
pub struct Storage {
    file: RwLock<Option<PathBuf>>,
    cur: RwLock<Option<StorageFile>>,
}

/// Total and free bytes of the file system holding `path` (free = available to the plugin's
/// user).
pub fn space(path: &Path) -> Option<(u64, u64)> {
    let s = nix::sys::statvfs::statvfs(path).ok()?;
    let frag = s.fragment_size() as u64;
    Some((s.blocks() as u64 * frag, s.blocks_available() as u64 * frag))
}

impl Storage {
    /// The storage file to read ([`Storage::reload`]).
    pub fn set_path(&self, p: PathBuf) {
        *self.file.write().unwrap_or_else(|e| e.into_inner()) = Some(p);
    }

    /// A storage pointing at `root` directly (tests, the bench).
    pub fn fixed(root: &Path, volume: &str) -> Self {
        let s = Self::default();
        *s.cur.write().unwrap_or_else(|e| e.into_inner()) = Some(StorageFile { revision: 1, path: root.display().to_string(), volume: volume.into() });
        s
    }

    /// Reads the storage file again; `Ok(true)` when the folder changed. A missing file means
    /// "not chosen" (no recording).
    pub fn reload(&self) -> Result<bool, String> {
        let Some(p) = self.file.read().unwrap_or_else(|e| e.into_inner()).clone() else { return Ok(false) };
        let next = match std::fs::read(&p) {
            Ok(b) => {
                let f: StorageFile = serde_json::from_slice(&b).map_err(|e| format!("{}: {e}", p.display()))?;
                if !f.path.starts_with('/') || f.path.split('/').any(|c| c == "..") {
                    return Err(format!("{}: not an absolute folder: {:?}", p.display(), f.path));
                }
                Some(f)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(format!("{}: {e}", p.display())),
        };
        let mut cur = self.cur.write().unwrap_or_else(|e| e.into_inner());
        let changed = cur.as_ref().map(|c| &c.path) != next.as_ref().map(|n| &n.path);
        *cur = next;
        Ok(changed)
    }

    /// The recordings folder, when one is set.
    pub fn root(&self) -> Option<PathBuf> {
        self.cur.read().unwrap_or_else(|e| e.into_inner()).as_ref().map(|c| PathBuf::from(&c.path))
    }

    /// The volume's name, empty when none is set.
    pub fn volume(&self) -> String {
        self.cur.read().unwrap_or_else(|e| e.into_inner()).as_ref().map(|c| c.volume.clone()).unwrap_or_default()
    }

    /// Total and free bytes of the recordings' file system.
    pub fn space(&self) -> Option<(u64, u64)> {
        space(&self.root()?)
    }

    /// Why recordings cannot be written now, `Ok` when they can (the folder exists, is a
    /// folder and the plugin may write it). Reads only metadata: no disk write.
    pub fn check(&self) -> Result<PathBuf, String> {
        let root = self.root().ok_or_else(|| "no recordings folder chosen yet".to_string())?;
        let m = std::fs::metadata(&root).map_err(|e| format!("{}: {e}", root.display()))?;
        if !m.is_dir() {
            return Err(format!("{}: not a folder", root.display()));
        }
        nix::unistd::access(&root, nix::unistd::AccessFlags::W_OK | nix::unistd::AccessFlags::X_OK).map_err(|e| format!("{}: {e}", root.display()))?;
        Ok(root)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_file_and_checks_the_folder() {
        let d = tempfile::tempdir().unwrap();
        let s = Storage::default();
        s.set_path(d.path().join("storage.json"));
        assert!(!s.reload().unwrap() && s.root().is_none() && s.check().is_err());
        let rec = d.path().join("rec");
        std::fs::create_dir(&rec).unwrap();
        let f = StorageFile { revision: 1, path: rec.display().to_string(), volume: "volume1".into() };
        std::fs::write(d.path().join("storage.json"), serde_json::to_vec(&f).unwrap()).unwrap();
        assert!(s.reload().unwrap());
        assert!(!s.reload().unwrap(), "same folder");
        assert_eq!((s.root(), s.volume()), (Some(rec.clone()), "volume1".to_string()));
        assert_eq!(s.check().unwrap(), rec);
        assert!(s.space().is_some_and(|(t, f)| t > 0 && f <= t));
        std::fs::write(d.path().join("storage.json"), br#"{"revision":2,"path":"rel/x"}"#).unwrap();
        assert!(s.reload().is_err());
    }
}
