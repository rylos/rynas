//! Where recordings go: the folders rynasd gives in its storage file
//! ([`rynas_api_types::surveillance::internal::STORAGE_FILE`]; `@surveillance` on one or more
//! volumes, each with its free-space margin and optional size cap), read at the daemon's start
//! and on `internal/sync`. A file written before several folders existed names one folder: it
//! is folder 1 with the default margin and no cap.
//!
//! Each camera records into its own folder (`Settings::folder_id`; 0 or a folder that no
//! longer exists: the first one). Recordings are read from whichever folder holds them
//! (`recording.folder_id`): [`Roots`].
//!
//! No storage file (nothing chosen yet), or a folder the plugin cannot write: no recording
//! there, the cameras show `no_storage`; the prebuffer and the events still run.

use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};
use std::sync::RwLock;

use rynas_api_types::surveillance::StorageMargin;
use rynas_api_types::surveillance::internal::StorageFile;

/// One recordings folder as rynasd gave it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Folder {
    pub id: u64,
    pub path: PathBuf,
    pub volume: String,
    pub margin: StorageMargin,
    /// 0: no cap.
    pub cap_bytes: u64,
}

impl Folder {
    /// A folder with the default limits (tests, the bench).
    pub fn plain(id: u64, path: &Path, volume: &str) -> Self {
        Self { id, path: path.to_path_buf(), volume: volume.into(), margin: StorageMargin::default(), cap_bytes: 0 }
    }

    /// Why recordings cannot be written there now, `Ok` when they can (the folder exists, is
    /// a folder and the plugin may write it). Reads only metadata: no disk write.
    pub fn check(&self) -> Result<PathBuf, String> {
        let root = &self.path;
        let m = std::fs::metadata(root).map_err(|e| format!("{}: {e}", root.display()))?;
        if !m.is_dir() {
            return Err(format!("{}: not a folder", root.display()));
        }
        nix::unistd::access(root, nix::unistd::AccessFlags::W_OK | nix::unistd::AccessFlags::X_OK).map_err(|e| format!("{}: {e}", root.display()))?;
        Ok(root.clone())
    }
}

/// The recordings folders as rynasd gave them, in its order (the first is the default).
#[derive(Debug, Default)]
pub struct Storage {
    file: RwLock<Option<PathBuf>>,
    cur: RwLock<Vec<Folder>>,
}

/// Total and free bytes of the file system holding `path` (free = available to the plugin's
/// user).
pub fn space(path: &Path) -> Option<(u64, u64)> {
    let s = nix::sys::statvfs::statvfs(path).ok()?;
    let frag = s.fragment_size() as u64;
    Some((s.blocks() as u64 * frag, s.blocks_available() as u64 * frag))
}

/// Whether the file system of `path` shows deleted files' space as free only later (btrfs: at
/// its next commit).
pub fn frees_late(path: &Path) -> bool {
    nix::sys::statfs::statfs(path).is_ok_and(|s| s.filesystem_type() == nix::sys::statfs::BTRFS_SUPER_MAGIC)
}

/// Where each folder's files are: `recording.file` is relative to the folder of its
/// `recording.folder_id`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Roots {
    map: BTreeMap<u64, PathBuf>,
    /// Every folder id resolves here (one folder given as a bare path: tests).
    any: Option<PathBuf>,
}

impl Roots {
    /// The folder `id`'s root, when known.
    pub fn get(&self, id: u64) -> Option<&Path> {
        self.map.get(&id).or(self.any.as_ref()).map(PathBuf::as_path)
    }

    /// `rel` below folder `id`, only when it stays below it (no absolute path, no `..`).
    pub fn path_of(&self, id: u64, rel: &str) -> Option<PathBuf> {
        let root = self.get(id)?;
        let r = Path::new(rel);
        if rel.is_empty() || !r.components().all(|c| matches!(c, Component::Normal(_))) {
            return None;
        }
        let p = root.join(r);
        p.starts_with(root).then_some(p)
    }

    /// The folder ids known.
    pub fn ids(&self) -> Vec<u64> {
        self.map.keys().copied().collect()
    }

    pub fn is_empty(&self) -> bool {
        self.map.is_empty() && self.any.is_none()
    }

    /// These folders.
    pub fn of(folders: impl IntoIterator<Item = (u64, PathBuf)>) -> Self {
        Self { map: folders.into_iter().collect(), any: None }
    }
}

impl From<PathBuf> for Roots {
    /// One folder for every id (a single-folder test or tool).
    fn from(p: PathBuf) -> Self {
        Self { map: BTreeMap::from([(1, p.clone())]), any: Some(p) }
    }
}

impl From<&Path> for Roots {
    fn from(p: &Path) -> Self {
        Self::from(p.to_path_buf())
    }
}

impl From<&PathBuf> for Roots {
    fn from(p: &PathBuf) -> Self {
        Self::from(p.clone())
    }
}

fn folders_of(f: &StorageFile) -> Result<Vec<Folder>, String> {
    let mut out: Vec<Folder> = Vec::new();
    for x in f.all() {
        if !x.path.starts_with('/') || x.path.split('/').any(|c| c == "..") {
            return Err(format!("not an absolute folder: {:?}", x.path));
        }
        if x.id == 0 || out.iter().any(|o| o.id == x.id) {
            return Err(format!("folder {}: a duplicate or zero id", x.id));
        }
        out.push(Folder { id: x.id, path: PathBuf::from(&x.path), volume: x.volume, margin: x.margin, cap_bytes: x.cap_bytes });
    }
    Ok(out)
}

impl Storage {
    /// The storage file to read ([`Storage::reload`]).
    pub fn set_path(&self, p: PathBuf) {
        *self.file.write().unwrap_or_else(|e| e.into_inner()) = Some(p);
    }

    /// A storage pointing at `root` directly, as folder 1 (tests, the bench).
    pub fn fixed(root: &Path, volume: &str) -> Self {
        Self::fixed_many(vec![Folder::plain(1, root, volume)])
    }

    /// A storage of these folders (tests).
    pub fn fixed_many(folders: Vec<Folder>) -> Self {
        let s = Self::default();
        *s.cur.write().unwrap_or_else(|e| e.into_inner()) = folders;
        s
    }

    /// Reads the storage file again; `Ok(true)` when the folders or their limits changed. A
    /// missing file means "not chosen" (no recording).
    pub fn reload(&self) -> Result<bool, String> {
        let Some(p) = self.file.read().unwrap_or_else(|e| e.into_inner()).clone() else { return Ok(false) };
        let next = match std::fs::read(&p) {
            Ok(b) => {
                let f: StorageFile = serde_json::from_slice(&b).map_err(|e| format!("{}: {e}", p.display()))?;
                folders_of(&f).map_err(|e| format!("{}: {e}", p.display()))?
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(e) => return Err(format!("{}: {e}", p.display())),
        };
        let mut cur = self.cur.write().unwrap_or_else(|e| e.into_inner());
        let changed = *cur != next;
        *cur = next;
        Ok(changed)
    }

    /// Every folder, the default first.
    pub fn folders(&self) -> Vec<Folder> {
        self.cur.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Folder `id` (exactly).
    pub fn folder(&self, id: u64) -> Option<Folder> {
        self.cur.read().unwrap_or_else(|e| e.into_inner()).iter().find(|f| f.id == id).cloned()
    }

    /// The folder a camera set to `id` records into: that one, else (0, or a folder removed
    /// since) the first.
    pub fn resolve(&self, id: u64) -> Option<Folder> {
        let cur = self.cur.read().unwrap_or_else(|e| e.into_inner());
        cur.iter().find(|f| f.id == id && id != 0).or_else(|| cur.first()).cloned()
    }

    /// Every folder's root (reading: playback, downloads, exports).
    pub fn roots(&self) -> Roots {
        Roots::of(self.cur.read().unwrap_or_else(|e| e.into_inner()).iter().map(|f| (f.id, f.path.clone())))
    }

    /// The roots of the folders that can be written now (deleting: a folder whose volume is
    /// gone is left out, so its rows are kept until it comes back).
    pub fn ready_roots(&self) -> Roots {
        Roots::of(self.folders().into_iter().filter_map(|f| f.check().ok().map(|p| (f.id, p))))
    }

    /// The first recordings folder, when one is set.
    pub fn root(&self) -> Option<PathBuf> {
        self.cur.read().unwrap_or_else(|e| e.into_inner()).first().map(|f| f.path.clone())
    }

    /// The first folder's volume, empty when none is set.
    pub fn volume(&self) -> String {
        self.cur.read().unwrap_or_else(|e| e.into_inner()).first().map(|f| f.volume.clone()).unwrap_or_default()
    }

    /// Total and free bytes of the first folder's file system.
    pub fn space(&self) -> Option<(u64, u64)> {
        space(&self.root()?)
    }

    /// Why recordings cannot be written into the first folder now, `Ok` when they can.
    pub fn check(&self) -> Result<PathBuf, String> {
        self.resolve(0).ok_or_else(|| "no recordings folder chosen yet".to_string())?.check()
    }

    /// The folder a camera set to `id` records into ([`Storage::resolve`]) when it can be
    /// written now.
    pub fn check_folder(&self, id: u64) -> Result<Folder, String> {
        let f = self.resolve(id).ok_or_else(|| "no recordings folder chosen yet".to_string())?;
        f.check()?;
        Ok(f)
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
        let f = StorageFile { revision: 1, path: rec.display().to_string(), volume: "volume1".into(), folders: Vec::new() };
        std::fs::write(d.path().join("storage.json"), serde_json::to_vec(&f).unwrap()).unwrap();
        assert!(s.reload().unwrap());
        assert!(!s.reload().unwrap(), "same folder");
        assert_eq!((s.root(), s.volume()), (Some(rec.clone()), "volume1".to_string()));
        assert_eq!(s.check().unwrap(), rec);
        assert!(s.space().is_some_and(|(t, f)| t > 0 && f <= t));
        std::fs::write(d.path().join("storage.json"), br#"{"revision":2,"path":"rel/x"}"#).unwrap();
        assert!(s.reload().is_err());
    }

    #[test]
    fn a_single_folder_file_is_folder_one_and_several_folders_are_read() {
        use rynas_api_types::surveillance::{MarginUnit, StorageFolder};
        let d = tempfile::tempdir().unwrap();
        let s = Storage::default();
        s.set_path(d.path().join("storage.json"));
        let (a, b) = (d.path().join("a"), d.path().join("b"));
        std::fs::create_dir(&a).unwrap();
        std::fs::create_dir(&b).unwrap();
        // the file of an installation made before several folders existed
        std::fs::write(d.path().join("storage.json"), format!(r#"{{"revision":7,"path":"{}","volume":"volume1"}}"#, a.display())).unwrap();
        assert!(s.reload().unwrap());
        let f = s.folders();
        assert_eq!(f.len(), 1);
        assert_eq!((f[0].id, f[0].volume.as_str(), f[0].margin, f[0].cap_bytes), (1, "volume1", StorageMargin::default(), 0));
        assert_eq!(f[0].margin.bytes_of(1000), 100, "10 % by default");
        // two folders, the second with a fixed margin and a cap
        let file = StorageFile {
            revision: 8,
            path: a.display().to_string(),
            volume: "volume1".into(),
            folders: vec![
                StorageFolder { id: 1, volume: "volume1".into(), path: a.display().to_string(), ..Default::default() },
                StorageFolder { id: 3, volume: "volume2".into(), path: b.display().to_string(), margin: StorageMargin { unit: MarginUnit::Bytes, value: 5_000 }, cap_bytes: 9_000 },
            ],
        };
        std::fs::write(d.path().join("storage.json"), serde_json::to_vec(&file).unwrap()).unwrap();
        assert!(s.reload().unwrap(), "a folder more");
        assert_eq!(s.resolve(3).unwrap().path, b);
        assert_eq!(s.resolve(0).unwrap().id, 1, "0: the first");
        assert_eq!(s.resolve(9).unwrap().id, 1, "a folder removed since: the first");
        assert_eq!(s.check_folder(3).unwrap().cap_bytes, 9_000);
        let roots = s.roots();
        assert_eq!(roots.path_of(3, "1/main/x.mp4"), Some(b.join("1/main/x.mp4")));
        assert_eq!(roots.path_of(3, "../x.mp4"), None);
        assert_eq!(roots.get(2), None);
        // a limit changed: changed
        let mut f2 = file.clone();
        f2.folders[1].cap_bytes = 0;
        std::fs::write(d.path().join("storage.json"), serde_json::to_vec(&f2).unwrap()).unwrap();
        assert!(s.reload().unwrap());
        assert!(!s.reload().unwrap());
        // a folder whose volume is gone is not ready (its rows are never deleted for it)
        std::fs::remove_dir(&b).unwrap();
        assert_eq!(s.ready_roots().ids(), vec![1]);
        assert_eq!(s.roots().ids(), vec![1, 3]);
        // duplicate ids are refused
        let mut bad = file;
        bad.folders[1].id = 1;
        std::fs::write(d.path().join("storage.json"), serde_json::to_vec(&bad).unwrap()).unwrap();
        assert!(s.reload().is_err());
    }
}
