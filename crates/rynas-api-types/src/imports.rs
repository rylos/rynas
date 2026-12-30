//! Imported disks (issue #148): file systems made elsewhere (ext2/3/4, XFS, btrfs), mounted
//! below [`IMPORT_DIR`] as they are. Nothing is ever formatted. They are no rynas volumes:
//! no snapshots, scrub or subvolumes are offered on them, only shared folders.
//!
//! | Method | Path | Body | Answer |
//! |---|---|---|---|
//! | GET | `/api/v1/storage/imports` | — | [`ImportsState`] |
//! | POST | `/api/v1/storage/imports` | [`ImportRequest`] | 202 |
//! | PUT | `/api/v1/storage/imports/{name}` | [`ImportAccessRequest`] | 202 |
//! | DELETE | `/api/v1/storage/imports/{name}` | — | 202 (the data stays) |
//! | POST | `/api/v1/storage/imports/{name}/mount` | — | 202 |
//! | GET | `/api/v1/storage/imports/{name}/folders` | — | `Vec<String>` (top folders) |
//! | POST | `/api/v1/storage/imports/arrays/{uuid}/open` | — | 202 |

use serde::{Deserialize, Serialize};

/// Where the imported file systems are mounted: `/mnt/<name>`.
pub const IMPORT_DIR: &str = "/mnt";

/// The mount point of import `name`.
pub fn import_dir(name: &str) -> String {
    format!("{IMPORT_DIR}/{name}")
}

/// The name of an import: a volume label's rules (it becomes a folder and a mount unit).
pub fn valid_import_name(name: &str) -> bool {
    crate::validate::volume_label(name)
}

/// A name for a new import from the file system's label, else `disk`; `taken` ones get a
/// number.
pub fn suggest_name(label: Option<&str>, taken: &dyn Fn(&str) -> bool) -> String {
    let mut base = String::new();
    for c in label.unwrap_or("").chars() {
        let c = c.to_ascii_lowercase();
        if c.is_ascii_lowercase() || (c.is_ascii_digit() && !base.is_empty()) {
            base.push(c);
        } else if !base.is_empty() && !base.ends_with('-') {
            base.push('-');
        }
    }
    base.truncate(13);
    let base = base.trim_end_matches('-');
    let base = if valid_import_name(base) { base } else { "disk" };
    (1u32..)
        .map(|n| if n == 1 { base.to_string() } else { format!("{base}{n}") })
        .find(|n| valid_import_name(n) && !taken(n))
        .unwrap_or_default()
}

/// One imported file system, as the configuration keeps it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ImportRecord {
    pub name: String,
    /// UUID as blkid prints it.
    pub fs_uuid: String,
    /// `ext2`, `ext3`, `ext4`, `xfs` or `btrfs`.
    pub fs_type: String,
    /// Nothing is written to the disk, not even its journal.
    #[serde(default = "yes")]
    pub read_only: bool,
    /// The md arrays below it (`mdadm` form): assembled at every boot. An import on an array
    /// is always read-only.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub md_uuids: Vec<String>,
}

fn yes() -> bool {
    true
}

/// Configuration key `storage.imports`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct StorageImports {
    #[serde(default)]
    pub imports: Vec<ImportRecord>,
}

/// An import now.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ImportView {
    pub name: String,
    pub path: String,
    pub fs_type: String,
    pub read_only: bool,
    /// It can be made writable (not on an array).
    pub can_write: bool,
    pub mounted: bool,
    /// Its file system is on a connected disk.
    pub present: bool,
    pub size_bytes: Option<u64>,
    pub avail_bytes: Option<u64>,
    /// Kernel names of its disks.
    pub disks: Vec<String>,
    /// The shares inside it.
    pub shares: Vec<String>,
}

/// A file system that can be imported.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ImportCandidate {
    pub fs_uuid: String,
    pub fs_type: String,
    #[serde(default)]
    pub label: Option<String>,
    /// Kernel name of the (first) device that carries it.
    pub device: String,
    pub size_bytes: u64,
    pub disks: Vec<String>,
    /// On an array: read-only, no choice.
    pub read_only: bool,
    pub suggested_name: String,
    /// Two disks carry the same UUID (a cloned disk): which one is meant is unknown.
    #[serde(default)]
    pub duplicate: bool,
}

/// An array of another system that is not assembled: what is in it shows once it is open.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ImportArray {
    /// `mdadm` form.
    pub uuid: String,
    #[serde(default)]
    pub name: Option<String>,
    pub size_bytes: u64,
    /// Its partitions or disks now connected.
    pub members: Vec<String>,
    pub disks: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ImportsState {
    pub imports: Vec<ImportView>,
    pub candidates: Vec<ImportCandidate>,
    pub arrays: Vec<ImportArray>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportRequest {
    pub fs_uuid: String,
    pub name: String,
    #[serde(default = "yes")]
    pub read_only: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportAccessRequest {
    pub read_only: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_come_from_the_label() {
        let free = |_: &str| false;
        assert_eq!(suggest_name(Some("My Data"), &free), "my-data");
        assert_eq!(suggest_name(Some("2024_Foto"), &free), "foto");
        assert_eq!(suggest_name(Some("1.42.6-5644"), &free), "disk");
        assert_eq!(suggest_name(None, &free), "disk");
        assert_eq!(suggest_name(None, &|n| n == "disk"), "disk2");
        let long = suggest_name(Some("a-very-long-label-indeed"), &free);
        assert!(valid_import_name(&long), "{long}");
    }

    #[test]
    fn read_only_unless_said() {
        let r: ImportRequest = serde_json::from_str(r#"{"fs_uuid":"u","name":"old"}"#).unwrap();
        assert!(r.read_only);
    }
}
