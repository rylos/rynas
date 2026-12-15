//! Subvolumes of a volume for shares and homes: names, the commands that create, change and
//! delete them, and the list view. The commands run as tasks (rynasd) or inside a
//! configuration apply (shares that ask for their subvolume).

use std::time::Duration;

use rynas_api_types::storage::{BtrfsFilesystem, SubvolumeInfo, SubvolumeSettings};

use crate::host::Host;

/// Created by rynas (with every volume; `@surveillance`: the Surveillance plugin's recordings,
/// made by rynasd when a volume is chosen for them) and never changed through the subvolume
/// API.
pub const SYSTEM_SUBVOLUMES: [&str; 3] = [".snapshots", "@rynas-cache", "@surveillance"];

/// [`rynas_api_types::validate::subvolume_name`].
pub use rynas_api_types::validate::subvolume_name as valid_name;

fn argv(v: &[&str]) -> Vec<String> {
    v.iter().map(|s| s.to_string()).collect()
}

/// Commands that create `<mountpoint>/<name>` with its settings. With `nocow` the new,
/// empty subvolume gets `chattr +C` (files created in it inherit it); compression does not
/// apply to such files, so its property is left alone (the kernel refuses compression on a
/// NOCOW inode).
pub fn create_commands(path: &str, s: &SubvolumeSettings) -> Vec<Vec<String>> {
    let mut v = vec![argv(&["btrfs", "subvolume", "create", path])];
    if s.nocow {
        v.push(argv(&["chattr", "+C", path]));
    } else if !s.compression {
        v.push(argv(&[
            "btrfs",
            "property",
            "set",
            path,
            "compression",
            "none",
        ]));
    }
    if s.readonly {
        v.push(argv(&[
            "btrfs", "property", "set", "-ts", path, "ro", "true",
        ]));
    }
    v
}

/// Commands that give an existing subvolume these settings. The read-only flag is cleared
/// first: properties of a read-only subvolume cannot change.
pub fn settings_commands(path: &str, s: &SubvolumeSettings) -> Vec<Vec<String>> {
    let mut v = vec![argv(&[
        "btrfs", "property", "set", "-ts", path, "ro", "false",
    ])];
    // "" resets the property: the subvolume follows the mount option again
    let c = if s.compression { "" } else { "none" };
    v.push(argv(&["btrfs", "property", "set", path, "compression", c]));
    if s.readonly {
        v.push(argv(&[
            "btrfs", "property", "set", "-ts", path, "ro", "true",
        ]));
    }
    v
}

pub fn delete_commands(path: &str) -> Vec<Vec<String>> {
    vec![argv(&["btrfs", "subvolume", "delete", path])]
}

/// The `compression` property from `btrfs property get <path> compression`.
pub fn parse_compression(out: &str) -> Option<String> {
    out.lines()
        .find_map(|l| l.trim().strip_prefix("compression="))
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_string)
}

/// The subvolumes directly below the top level of a mounted volume, with their compression
/// property: read as an extended attribute ([`Host::btrfs_compression`]), so a volume with
/// many shares does not start one `btrfs property get` after the other; the command only
/// when the attribute cannot be read.
pub fn list(host: &dyn Host, fs: &BtrfsFilesystem) -> Vec<SubvolumeInfo> {
    let Some(mnt) = fs.mountpoint.as_deref() else {
        return Vec::new();
    };
    let mut v: Vec<SubvolumeInfo> = fs
        .subvolumes
        .iter()
        .filter(|s| s.parent_id == 5 && !s.path.contains('/'))
        .map(|s| {
            let path = format!("{}/{}", mnt.trim_end_matches('/'), s.path);
            let compression = host.btrfs_compression(&path).unwrap_or_else(|| {
                host.run(
                    "btrfs",
                    &["property", "get", &path, "compression"],
                    Duration::from_secs(10),
                )
                .ok()
                .filter(|o| o.success())
                .and_then(|o| parse_compression(&o.stdout))
            });
            SubvolumeInfo {
                name: s.path.clone(),
                path,
                id: s.id,
                readonly: s.readonly,
                compression,
                system: SYSTEM_SUBVOLUMES.contains(&s.path.as_str()),
            }
        })
        .collect();
    v.sort_by(|a, b| a.name.cmp(&b.name));
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines(v: Vec<Vec<String>>) -> Vec<String> {
        v.into_iter().map(|a| a.join(" ")).collect()
    }

    #[test]
    fn names_and_commands() {
        assert!(valid_name("photos"));
        assert!(valid_name("Video_2026.raw"));
        assert!(!valid_name(".snapshots"));
        assert!(!valid_name("@rynas-cache"));
        assert!(!valid_name("a/b"));
        assert!(!valid_name("../x"));
        assert!(!valid_name(""));
        assert_eq!(
            lines(create_commands(
                "/vol1/video",
                &SubvolumeSettings {
                    compression: false,
                    readonly: true,
                    nocow: false,
                }
            )),
            [
                "btrfs subvolume create /vol1/video",
                "btrfs property set /vol1/video compression none",
                "btrfs property set -ts /vol1/video ro true",
            ]
        );
        // no copy-on-write: chattr on the empty subvolume, compression property untouched
        assert_eq!(
            lines(create_commands(
                "/vol1/cams",
                &SubvolumeSettings {
                    compression: false,
                    readonly: false,
                    nocow: true,
                }
            )),
            ["btrfs subvolume create /vol1/cams", "chattr +C /vol1/cams"]
        );
        assert_eq!(
            lines(create_commands("/vol1/docs", &SubvolumeSettings::default())),
            ["btrfs subvolume create /vol1/docs"]
        );
        assert_eq!(
            lines(settings_commands(
                "/vol1/docs",
                &SubvolumeSettings::default()
            )),
            [
                "btrfs property set -ts /vol1/docs ro false",
                "btrfs property set /vol1/docs compression ",
            ]
        );
        assert_eq!(
            parse_compression("compression=zstd:1\n").as_deref(),
            Some("zstd:1")
        );
        assert_eq!(
            parse_compression("compression=none\n").as_deref(),
            Some("none")
        );
        assert_eq!(parse_compression(""), None);
    }

    /// A host that reads the compression attribute of two subvolumes, not of the third.
    struct Attr(crate::host::FakeHost);

    impl Host for Attr {
        fn run(&self, p: &str, a: &[&str], t: Duration) -> Result<crate::host::CmdOutput, crate::host::CmdError> {
            self.0.run(p, a, t)
        }
        fn read(&self, p: &str) -> Option<String> {
            self.0.read(p)
        }
        fn list(&self, p: &str) -> Vec<String> {
            self.0.list(p)
        }
        fn canonical(&self, p: &str) -> Option<String> {
            self.0.canonical(p)
        }
        fn ata_power(&self, d: &str) -> Option<rynas_api_types::storage::PowerState> {
            self.0.ata_power(d)
        }
        fn now_ms(&self) -> u64 {
            self.0.now_ms()
        }
        fn btrfs_compression(&self, path: &str) -> Option<Option<String>> {
            match path {
                "/vol1/docs" => Some(Some("zstd".into())),
                "/vol1/media" => Some(None),
                _ => None,
            }
        }
    }

    /// The compression comes from the attribute; the command only where it cannot be read.
    #[test]
    fn list_reads_the_compression_attribute() {
        let mut h = crate::host::FakeHost::default();
        h.cmd("btrfs property get /vol1/old compression", 0, "compression=none\n");
        let h = Attr(h);
        let sub = |id: u64, path: &str| rynas_api_types::storage::Subvolume {
            id,
            path: path.into(),
            parent_id: 5,
            ..Default::default()
        };
        let fs = BtrfsFilesystem {
            mountpoint: Some("/vol1".into()),
            subvolumes: vec![sub(256, "media"), sub(257, "docs"), sub(258, "old"), sub(259, ".snapshots")],
            ..Default::default()
        };
        let v = list(&h, &fs);
        let got: Vec<(&str, Option<&str>)> = v.iter().map(|s| (s.name.as_str(), s.compression.as_deref())).collect();
        assert_eq!(
            got,
            [(".snapshots", None), ("docs", Some("zstd")), ("media", None), ("old", Some("none"))]
        );
        assert_eq!(h.0.ran(), ["btrfs property get /vol1/old compression", "btrfs property get /vol1/.snapshots compression"]);
        assert!(v[0].system);
    }
}
