//! `/proc/self/mountinfo` with the mount and superblock options (btrfs puts `compress=`,
//! `subvolid=` and `subvol=` there).

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Mount {
    /// "major:minor" of the superblock (btrfs: an anonymous device, not the block device).
    pub majmin: String,
    pub root: String,
    pub mountpoint: String,
    pub fstype: String,
    pub source: String,
    /// Per-mount options followed by superblock options.
    pub options: Vec<String>,
}

impl Mount {
    pub fn option(&self, key: &str) -> Option<&str> {
        self.options
            .iter()
            .find_map(|o| o.strip_prefix(key)?.strip_prefix('='))
    }
    /// btrfs subvolume id of this mount, 5 for the top level.
    pub fn subvolid(&self) -> Option<u64> {
        self.option("subvolid").and_then(|v| v.parse().ok())
    }
}

/// Undo the octal escapes of mountinfo (`\040` = space).
pub fn unescape(s: &str) -> String {
    if !s.contains('\\') {
        return s.to_string();
    }
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'\\'
            && i + 3 < b.len()
            && b[i + 1..i + 4].iter().all(|c| (b'0'..=b'7').contains(c))
        {
            out.push((b[i + 1] - b'0') * 64 + (b[i + 2] - b'0') * 8 + (b[i + 3] - b'0'));
            i += 4;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The system's mount table: init's, not this process' own.
pub const HOST_MOUNTINFO: &str = "/proc/1/mountinfo";
/// This process' own mount table (its mount namespace).
pub const OWN_MOUNTINFO: &str = "/proc/self/mountinfo";

/// What the system has mounted, as the host sees it. rynasd runs in a sandboxed mount
/// namespace (`PrivateTmp=`, `ProtectSystem=`, `ReadWritePaths=`) where systemd adds bind
/// mounts of the same filesystems: read from there an ext4 root also looks mounted on
/// `/var/tmp` (from a private subdirectory), `/usr`, `/boot` and the state folders, and a
/// volume list shows a foreign volume named by its UUID (GitHub issue #14). init's table
/// (`/proc/1/mountinfo`, readable by rynasd as root) has none of these. Falls back to our own
/// table when init's cannot be read (tests, containers without the right).
pub fn read_host_mountinfo(read: impl Fn(&str) -> Option<String>) -> String {
    read(HOST_MOUNTINFO)
        .filter(|s| !s.trim().is_empty())
        .or_else(|| read(OWN_MOUNTINFO))
        .unwrap_or_default()
}

/// [`read_host_mountinfo`] from the real `/proc`.
pub fn host_mountinfo() -> String {
    read_host_mountinfo(|p| std::fs::read_to_string(p).ok())
}

/// Parses mountinfo. A mount point listed twice with the same superblock (a mount stacked on
/// the same filesystem, e.g. an ESP mounted twice) is kept once, as the topmost (last) entry.
pub fn parse_mountinfo(s: &str) -> Vec<Mount> {
    let all = parse_all(s);
    let mut out: Vec<Mount> = Vec::with_capacity(all.len());
    for m in all {
        match out.iter_mut().find(|o| o.majmin == m.majmin && o.mountpoint == m.mountpoint) {
            Some(o) => *o = m,
            None => out.push(m),
        }
    }
    out
}

fn parse_all(s: &str) -> Vec<Mount> {
    s.lines()
        .filter_map(|line| {
            let (left, right) = line.split_once(" - ")?;
            let l: Vec<&str> = left.split(' ').collect();
            let r: Vec<&str> = right.split(' ').collect();
            if l.len() < 6 || r.len() < 2 {
                return None;
            }
            let mut options: Vec<String> = l[5].split(',').map(str::to_string).collect();
            if let Some(sup) = r.get(2) {
                for o in sup.split(',') {
                    if !options.iter().any(|x| x == o) {
                        options.push(o.to_string());
                    }
                }
            }
            Some(Mount {
                majmin: l[2].to_string(),
                root: unescape(l[3]),
                mountpoint: unescape(l[4]),
                fstype: r[0].to_string(),
                source: unescape(r[1]),
                options,
            })
        })
        .collect()
}

/// A mounted filesystem, whatever it is mounted at. The anonymous device number alone would
/// not do: the kernel gives it to another filesystem as soon as this one is gone.
#[derive(Debug, Clone, PartialEq)]
pub struct Superblock {
    pub majmin: String,
    pub source: String,
}

impl Superblock {
    /// The filesystem on `device`, mounted at `mountpoint` or only somewhere else. btrfs may
    /// name a mapper device by its kernel name (`/dev/dm-3`): then the mount point tells.
    pub fn find(table: &str, mountpoint: &str, device: &str) -> Option<Self> {
        let all = parse_all(table);
        all.iter()
            .find(|m| m.source == device)
            .or_else(|| all.iter().rev().find(|m| m.mountpoint == mountpoint && m.source.starts_with("/dev/dm-")))
            .map(|m| Self { majmin: m.majmin.clone(), source: m.source.clone() })
    }

    /// Where it is mounted besides `mountpoint`, the last mounted first (bind mounts of its
    /// folders: they keep the device in use after its own mount is gone).
    pub fn other_mounts(&self, table: &str, mountpoint: &str) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for m in parse_all(table).into_iter().rev() {
            if m.majmin == self.majmin && m.source == self.source && m.mountpoint != mountpoint && !out.contains(&m.mountpoint) {
                out.push(m.mountpoint);
            }
        }
        out
    }

    /// Whether another mount namespace (`other`, the mount table of one of its processes)
    /// keeps the filesystem after the host (`host`) unmounted it everywhere. A mount that
    /// follows the host's goes with it (the sandbox of a plain unit); a copy of its own stays:
    /// the volumes of a container, a folder a unit binds for itself.
    pub fn kept_by(&self, host: &str, other: &str) -> bool {
        // an unmount reaches the followers of the mount it happens on: the parent's
        let host = parse_links(host);
        let parents: Vec<u64> = host
            .iter()
            .filter(|l| l.is_of(self))
            .filter_map(|l| host.iter().find(|p| p.id == l.parent)?.shared)
            .collect();
        let other = parse_links(other);
        other.iter().filter(|l| l.is_of(self)).any(|l| {
            let parent = other.iter().find(|p| p.id == l.parent);
            !parent.is_some_and(|p| p.shared.iter().chain(&p.masters).any(|g| parents.contains(g)))
        })
    }
}

/// A line of a mount table with what the propagation of an unmount follows.
struct Link {
    id: u64,
    parent: u64,
    majmin: String,
    source: String,
    /// Its peer group (`shared:N`).
    shared: Option<u64>,
    /// The peer groups it receives from (`master:N`, `propagate_from:N`).
    masters: Vec<u64>,
}

impl Link {
    fn is_of(&self, fs: &Superblock) -> bool {
        self.majmin == fs.majmin && self.source == fs.source
    }
}

fn parse_links(s: &str) -> Vec<Link> {
    s.lines()
        .filter_map(|line| {
            let (left, right) = line.split_once(" - ")?;
            let l: Vec<&str> = left.split(' ').collect();
            let group = |f: &str, key: &str| f.strip_prefix(key).and_then(|n| n.parse::<u64>().ok());
            // the optional fields sit between the mount options and the separator
            let tags = l.get(6..).unwrap_or_default();
            Some(Link {
                id: l.first()?.parse().ok()?,
                parent: l.get(1)?.parse().ok()?,
                majmin: l.get(2)?.to_string(),
                source: unescape(right.split(' ').nth(1)?),
                shared: tags.iter().find_map(|t| group(t, "shared:")),
                masters: tags.iter().filter_map(|t| group(t, "master:").or_else(|| group(t, "propagate_from:"))).collect(),
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn btrfs_options() {
        let m = parse_mountinfo(include_str!("../tests/fixtures/proc-self-mountinfo.txt"));
        let vol = m.iter().find(|m| m.mountpoint == "/vol1").unwrap();
        assert_eq!(vol.fstype, "btrfs");
        assert_eq!(vol.source, "/dev/mapper/rynas-vol1");
        assert_eq!(vol.subvolid(), Some(5));
        assert_eq!(vol.option("compress"), Some("zstd:1"));
        assert!(vol.options.iter().any(|o| o == "noatime"));
        let root = m.iter().find(|m| m.mountpoint == "/").unwrap();
        assert_eq!(root.root, "/@rootfs");
        assert_eq!(root.subvolid(), Some(256));
        let share = m.iter().find(|m| m.mountpoint == "/srv/nas share").unwrap();
        assert_eq!(share.fstype, "cifs");
    }

    const HOST: &str = "\
24 1 0:23 / / rw shared:1 - ext4 /dev/md0 rw
28 24 0:26 / /run rw shared:13 - tmpfs tmpfs rw
52 24 0:46 / /vol1 rw shared:30 - btrfs /dev/mapper/rynas-vol1 rw,subvolid=5,subvol=/
61 24 0:47 / /vol2 rw shared:31 - btrfs /dev/mapper/rynas-vol2 rw,subvolid=5,subvol=/
70 28 0:46 /homes/ann/Photos /run/rynas/photos/roots/ann ro shared:40 - btrfs /dev/mapper/rynas-vol1 rw,subvolid=300,subvol=/homes/ann
71 24 0:46 /homes/ann/Photos /var/lib/rynas/docker/photos/my\\040app/ann ro shared:41 - btrfs /dev/mapper/rynas-vol1 rw,subvolid=300,subvol=/homes/ann
";

    #[test]
    fn a_volume_is_found_wherever_it_is_mounted() {
        let fs = Superblock::find(HOST, "/vol1", "/dev/mapper/rynas-vol1").unwrap();
        assert_eq!(fs.majmin, "0:46");
        // the binds of its folders, the last one first; not the other volume
        assert_eq!(fs.other_mounts(HOST, "/vol1"), ["/var/lib/rynas/docker/photos/my app/ann", "/run/rynas/photos/roots/ann"]);
        let two = Superblock::find(HOST, "/vol2", "/dev/mapper/rynas-vol2").unwrap();
        assert!(two.other_mounts(HOST, "/vol2").is_empty());
        // its own mount gone, the binds left: still found
        let left: String = HOST.lines().filter(|l| !l.contains(" /vol1 ")).map(|l| format!("{l}\n")).collect();
        assert_eq!(Superblock::find(&left, "/vol1", "/dev/mapper/rynas-vol1").as_ref(), Some(&fs));
        // named by its kernel name: the mount point tells; another disk mounted there does not
        let dm = HOST.replace("/dev/mapper/rynas-vol1", "/dev/dm-3");
        assert_eq!(Superblock::find(&dm, "/vol1", "/dev/mapper/rynas-vol1").unwrap().source, "/dev/dm-3");
        let usb = HOST.replace("/dev/mapper/rynas-vol1", "/dev/sdx1");
        assert_eq!(Superblock::find(&usb, "/vol1", "/dev/mapper/rynas-vol1"), None);
        // its number given to another filesystem after it went
        let reused = "80 24 0:46 / /run/credentials rw - ramfs ramfs rw\n";
        assert!(fs.other_mounts(reused, "/vol1").is_empty());
    }

    #[test]
    fn only_copies_of_their_own_keep_a_volume_after_the_unmount() {
        let fs = Superblock::find(HOST, "/vol1", "/dev/mapper/rynas-vol1").unwrap();
        // a unit's sandbox: every mount follows the host's
        let unit = "\
124 101 0:23 / / rw shared:201 master:1 - ext4 /dev/md0 rw
128 124 0:26 / /run rw shared:213 master:13 - tmpfs tmpfs rw
152 124 0:46 / /vol1 rw shared:230 master:30 - btrfs /dev/mapper/rynas-vol1 rw,subvolid=5,subvol=/
170 128 0:46 /homes/ann/Photos /run/rynas/photos/roots/ann ro shared:240 master:40 - btrfs /dev/mapper/rynas-vol1 rw
";
        assert!(!fs.kept_by(HOST, unit));
        // a unit that binds a folder of the volume for itself (`ReadWritePaths=`): it stays
        let binds = format!("{unit}153 152 0:46 /cams /vol1/cams rw shared:231 master:30 - btrfs /dev/mapper/rynas-vol1 rw\n");
        assert!(fs.kept_by(HOST, &binds));
        // a container with a private bind of one of its folders
        let private = "\
300 299 0:80 / / rw - overlay overlay rw
310 300 0:46 /docker/app /data rw - btrfs /dev/mapper/rynas-vol1 rw
";
        assert!(fs.kept_by(HOST, private));
        // a photo app: the staging folder of the system disk follows, so its users' folders go
        let follows = "\
300 299 0:80 / / rw master:90 - overlay overlay rw
310 300 0:23 /var/lib/rynas/docker/photos/app /photos ro master:1 - ext4 /dev/md0 rw
311 310 0:46 /homes/ann/Photos /photos/ann ro master:41 - btrfs /dev/mapper/rynas-vol1 rw
";
        assert!(!fs.kept_by(HOST, follows));
        // the other volume, and nothing at all
        assert!(!fs.kept_by(HOST, "310 300 0:47 /x /data rw - btrfs /dev/mapper/rynas-vol2 rw\n"));
        assert!(!fs.kept_by(HOST, ""));
    }

    /// GitHub issue #14: an ext4 root seen from rynasd's sandboxed namespace is also mounted
    /// on `/var/tmp` (from a private subdirectory) and other places; init's table is used.
    #[test]
    fn host_table_wins_over_the_sandbox_and_duplicates_go() {
        let own = "\
21 1 259:2 / / rw,relatime shared:1 - ext4 /dev/nvme0n1p2 rw
22 21 259:2 /var/tmp/systemd-private-x-rynasd.service-y/tmp /var/tmp rw shared:2 - ext4 /dev/nvme0n1p2 rw
23 21 259:2 /usr /usr ro shared:3 - ext4 /dev/nvme0n1p2 rw
24 21 259:1 / /boot/efi rw shared:4 - vfat /dev/nvme0n1p1 rw
25 24 259:1 / /boot/efi rw shared:5 - vfat /dev/nvme0n1p1 rw
";
        let host = "\
21 1 259:2 / / rw,relatime shared:1 - ext4 /dev/nvme0n1p2 rw
24 21 259:1 / /boot/efi rw shared:4 - vfat /dev/nvme0n1p1 rw
25 24 259:1 / /boot/efi rw shared:5 - vfat /dev/nvme0n1p1 rw
";
        let read = |p: &str| match p {
            HOST_MOUNTINFO => Some(host.to_string()),
            OWN_MOUNTINFO => Some(own.to_string()),
            _ => None,
        };
        let m = parse_mountinfo(&read_host_mountinfo(read));
        let points: Vec<&str> = m.iter().map(|m| m.mountpoint.as_str()).collect();
        // no /var/tmp or /usr bind, the ESP once
        assert_eq!(points, ["/", "/boot/efi"]);
        // init's table unreadable: our own, still deduplicated
        let only_own = |p: &str| (p == OWN_MOUNTINFO).then(|| own.to_string());
        let m = parse_mountinfo(&read_host_mountinfo(only_own));
        assert_eq!(m.iter().filter(|m| m.mountpoint == "/boot/efi").count(), 1);
        assert_eq!(m.len(), 4);
    }
}
