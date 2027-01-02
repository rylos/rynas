//! Which transfers run and which wait. A job waits for those before it that use the same
//! disk or server, so two copies do not slow each other down; jobs with nothing in common
//! run together. What ends at once (a deletion, a move inside one filesystem, a copy the
//! filesystem clones) uses no disk. Whatever the disks, a job never touches what an earlier
//! one is changing (a copy not whole yet, items being moved away), nor changes what an
//! earlier one uses.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

use super::protocol::{Op, Spec};

/// How long finding out what a job uses may take (a network mount that does not answer):
/// past it the job counts as using nothing, its own worker does the waiting.
const LOOK: Duration = Duration::from_secs(2);

/// What a job uses.
#[derive(Debug, Default)]
pub struct Needs {
    /// `disk:sda`, `net:server`
    keys: Vec<String>,
    /// what it only reads
    reads: HashSet<PathBuf>,
    /// what it makes, fills or takes away
    changes: HashSet<PathBuf>,
    /// of `changes`, what is there already: taken away, or maybe replaced
    replaces: HashSet<PathBuf>,
}

impl Needs {
    /// Found out in a thread of its own, for [`LOOK`] at most.
    pub fn of(spec: &Spec) -> Needs {
        let (tx, rx) = std::sync::mpsc::channel();
        let (op, verify, sources, dest) = (spec.op, spec.verify, spec.sources.clone(), spec.dest.clone());
        let (into, conns) = (spec.into.clone(), spec.remotes.clone());
        let hosts: Vec<(String, String)> = spec.remotes.iter().map(|c| (c.id.clone(), if c.host.is_empty() { c.id.clone() } else { c.host.clone() })).collect();
        std::thread::spawn(move || {
            // one name for each place, whatever link leads there
            let sources: Vec<PathBuf> = sources.iter().map(|s| real(s, false)).collect();
            let dest = dest.map(|d| real(&d, true));
            let mounts = std::fs::read_to_string("/proc/self/mountinfo").unwrap_or_default();
            let hosts: Vec<(String, String)> = hosts.into_iter().map(|(id, h)| (id, address(h))).collect();
            let keys = keys(op, verify, &sources, dest.as_deref(), &hosts, &mounts);
            let mut needs = Needs::paths(op, &sources, dest.as_deref());
            // the names it gets there, when not its own (two that clash get a number only in
            // the worker)
            if let (Some(d), Op::Copy | Op::Move) = (&dest, op) {
                needs.changes.extend(into.iter().map(|n| d.join(n)));
                if crate::destname::refuses(d, &conns) {
                    needs.changes.extend(sources.iter().filter_map(|s| Some(d.join(&*crate::destname::fit(s.file_name()?.to_str()?)))));
                }
            }
            // on a server it is not looked up
            needs.replaces.extend(needs.changes.iter().filter(|p| remote(p).is_none() && std::fs::symlink_metadata(p).is_ok()).cloned());
            let _ = tx.send(Needs { keys, ..needs });
        });
        rx.recv_timeout(LOOK).unwrap_or_else(|_| Needs::paths(spec.op, &spec.sources, spec.dest.as_deref()))
    }

    /// The items, without the disks they are on.
    fn paths(op: Op, sources: &[PathBuf], dest: Option<&Path>) -> Needs {
        let mut changes: HashSet<PathBuf> = match (dest, op) {
            (Some(d), Op::Copy | Op::Move) => sources.iter().filter_map(|s| Some(d.join(s.file_name()?))).collect(),
            (Some(d), Op::Sync | Op::Compress | Op::Extract) => HashSet::from([d.to_path_buf()]),
            _ => HashSet::new(),
        };
        let mut reads: HashSet<PathBuf> = sources.iter().cloned().collect();
        let mut replaces = HashSet::new();
        if matches!(op, Op::Move | Op::Delete | Op::Perms) {
            replaces = std::mem::take(&mut reads);
            changes.extend(replaces.iter().cloned());
        }
        Needs { keys: Vec::new(), reads, changes, replaces }
    }

    /// Whether a job that needs this waits for `before`: for its disks, and whatever the
    /// disks when one of the two changes what the other uses. `disks`: not when it was
    /// started by hand, nor when `before` moves no data (paused, or waiting for an answer).
    pub fn waits_for(&self, before: &Needs, disks: bool) -> bool {
        (disks && self.keys.iter().any(|k| before.keys.contains(k)))
            || nested(&self.changes, &before.changes)
            // a new item in a folder being copied harms nobody (a download during a backup)
            || nested(&self.replaces, &before.reads)
            || nested(&self.reads, &before.changes)
    }

    /// Whether the order of the two matters whatever the disks: they never change places.
    pub fn tied(&self, other: &Needs) -> bool {
        self.waits_for(other, false) || other.waits_for(self, false)
    }
}

/// `p` with the links on its way followed (`last`: itself too); as it is when it is on a
/// server or cannot be read.
fn real(p: &Path, last: bool) -> PathBuf {
    let found = if last { std::fs::canonicalize(p).ok() } else { p.parent().and_then(|d| Some(std::fs::canonicalize(d).ok()?.join(p.file_name()?))) };
    found.unwrap_or_else(|| p.to_path_buf())
}

/// A server's address, so that its name and its number are one place.
fn address(host: String) -> String {
    use std::net::ToSocketAddrs;
    (host.as_str(), 0).to_socket_addrs().ok().and_then(|found| found.map(|a| a.ip().to_string()).min()).unwrap_or(host)
}

/// Whether a path of one set is a path of the other, or lies in one.
fn nested(a: &HashSet<PathBuf>, b: &HashSet<PathBuf>) -> bool {
    let under = |x: &HashSet<PathBuf>, y: &HashSet<PathBuf>| !y.is_empty() && x.iter().any(|p| p.ancestors().any(|q| y.contains(q)));
    under(a, b) || under(b, a)
}

/// A mount that holds a path: its source, filesystem and place.
#[derive(Debug, PartialEq)]
struct Mount {
    source: String,
    kind: String,
}

/// The disks and servers of a job. A disk counts where it is written to; where it is read
/// from only when two readers get in each other's way (a spinning disk, a USB drive).
fn keys(op: Op, verify: bool, sources: &[PathBuf], dest: Option<&Path>, hosts: &[(String, String)], mounts: &str) -> Vec<String> {
    if matches!(op, Op::Delete | Op::Cleanup | Op::Perms) {
        return Vec::new();
    }
    let mut dirs: Vec<&Path> = if op == Op::Sync { sources.iter().map(PathBuf::as_path).collect() } else { sources.iter().filter_map(|s| s.parent()).collect() };
    dirs.sort();
    dirs.dedup();
    if let Some(d) = dest
        && matches!(op, Op::Copy | Op::Move)
        && dirs.iter().all(|s| at_once(op, verify, s, d, mounts))
    {
        return Vec::new();
    }
    let mut out = Vec::new();
    for (p, written) in dirs.into_iter().map(|d| (d, false)).chain(dest.map(|d| (d, true))) {
        for k in place(p, written, hosts, mounts) {
            if !out.contains(&k) {
                out.push(k);
            }
        }
    }
    out
}

/// Whether items go from the folder `from` to `to` without moving data: a rename inside
/// one server or filesystem, a clone inside one btrfs (its subvolumes, the shared folders,
/// included), which a verified copy does not use.
fn at_once(op: Op, verify: bool, from: &Path, to: &Path, mounts: &str) -> bool {
    match (remote(from), remote(to)) {
        (Some(a), Some(b)) => op == Op::Move && a == b,
        (None, None) => match (mount_of(from, mounts), mount_of(to, mounts)) {
            (Some(a), Some(b)) if a == b => (a.kind == "btrfs" && !verify) || (op == Op::Move && dev(from).is_some() && dev(from) == dev(to)),
            _ => false,
        },
        _ => false,
    }
}

fn dev(p: &Path) -> Option<u64> {
    std::fs::metadata(p).ok().map(|m| std::os::unix::fs::MetadataExt::dev(&m))
}

fn remote(p: &Path) -> Option<String> {
    crate::conns::split_path(p).map(|(id, _)| id)
}

fn place(p: &Path, written: bool, hosts: &[(String, String)], mounts: &str) -> Vec<String> {
    if let Some(id) = remote(p) {
        let host = hosts.iter().find(|(i, _)| *i == id).map_or(id.as_str(), |(_, h)| h.as_str());
        return vec![format!("net:{}", host.to_lowercase())];
    }
    let Some(mount) = mount_of(p, mounts) else { return Vec::new() };
    if matches!(mount.kind.as_str(), "cifs" | "smb3" | "nfs" | "nfs4" | "fuse.sshfs" | "fuse.rclone" | "davfs" | "9p") {
        return vec![format!("net:{}", host_of(&mount.source).to_lowercase())];
    }
    let Ok(meta) = std::fs::metadata(&mount.source) else { return Vec::new() };
    let rdev = std::os::unix::fs::MetadataExt::rdev(&meta);
    let sys = PathBuf::from(format!("/sys/dev/block/{}:{}", libc::major(rdev), libc::minor(rdev)));
    mount_disks(&sys, &mount.kind).into_iter().filter(|d| written || d.slow).map(|d| format!("disk:{}", d.name)).collect()
}

/// The disks under a mounted block device `sys`, all those of a btrfs over several.
fn mount_disks(sys: &Path, kind: &str) -> Vec<Disk> {
    let mut disks = Vec::new();
    disks_of(sys, &mut disks, 0);
    if kind == "btrfs" {
        // a btrfs over several devices is mounted by one of them
        for other in btrfs_devices(sys) {
            disks_of(&other, &mut disks, 0);
        }
    }
    disks
}

/// The file system `p` is on.
pub fn fs_kind(p: &Path) -> Option<String> {
    mount_of(&real(p, true), &std::fs::read_to_string("/proc/self/mountinfo").ok()?).map(|m| m.kind)
}

/// Whether `p` is on a drive that can be pulled out (USB, a memory card), through encryption
/// and volumes too.
pub fn removable(p: &Path) -> bool {
    let mounts = std::fs::read_to_string("/proc/self/mountinfo").unwrap_or_default();
    let Some(mount) = mount_of(p, &mounts) else { return false };
    let Ok(meta) = std::fs::metadata(&mount.source) else { return false };
    let rdev = std::os::unix::fs::MetadataExt::rdev(&meta);
    let sys = PathBuf::from(format!("/sys/dev/block/{}:{}", libc::major(rdev), libc::minor(rdev)));
    mount_disks(&sys, &mount.kind).iter().any(|d| d.removable)
}

/// The mount holding `p` (links followed). The last one of the table wins: it hides the
/// others at the same place.
fn mount_of(p: &Path, mounts: &str) -> Option<Mount> {
    let real = p.ancestors().find_map(|a| std::fs::canonicalize(a).ok())?;
    let mut best: Option<(usize, Mount)> = None;
    for line in mounts.lines() {
        let Some((a, b)) = line.split_once(" - ") else { continue };
        let (Some(at), mut b) = (a.split(' ').nth(4), b.split(' ')) else { continue };
        let (Some(kind), Some(source)) = (b.next(), b.next()) else { continue };
        let at = PathBuf::from(unescape(at));
        let depth = at.components().count();
        if real.starts_with(&at) && best.as_ref().is_none_or(|(d, _)| depth >= *d) {
            best = Some((depth, Mount { source: unescape(source), kind: kind.to_string() }));
        }
    }
    best.map(|(_, m)| m)
}

/// The octal escapes of the mount table (`\040` is a space).
fn unescape(s: &str) -> String {
    let mut out = Vec::with_capacity(s.len());
    let mut b = s.as_bytes();
    while let Some((&c, rest)) = b.split_first() {
        let code = (c == b'\\').then(|| rest.get(..3)).flatten().and_then(|d| u8::from_str_radix(std::str::from_utf8(d).ok()?, 8).ok());
        out.push(code.unwrap_or(c));
        b = if code.is_some() { &rest[3..] } else { rest };
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The server in a mount's source: `//nas/share`, `nas:/path`, `me@nas:/path`.
fn host_of(source: &str) -> &str {
    let s = source.strip_prefix("//").unwrap_or(source);
    let s = s.split(['/', ':']).next().unwrap_or(s);
    s.rsplit('@').next().unwrap_or(s)
}

struct Disk {
    name: String,
    /// two readers slow it down
    slow: bool,
    /// it can be pulled out
    removable: bool,
}

/// Whether the disk at `dir` in sysfs is a USB one or a card. `hint`: its `removable`, which some
/// controllers set on internal SATA bays too; `card`: its `device/type` (an eMMC says `MMC`).
fn pulled_out(dir: &Path, hint: bool, card: Option<&str>) -> bool {
    let has = |bus: &str| {
        dir.components().any(|c| c.as_os_str().to_str().and_then(|c| c.strip_prefix(bus)).is_some_and(|n| n.starts_with(|c: char| c.is_ascii_digit())))
    };
    has("usb") || (hint && !has("ata")) || (has("mmcblk") && card.is_some_and(|t| t.trim() == "SD"))
}

/// The physical disks under a block device (a partition, a RAID, an encrypted or logical
/// volume).
fn disks_of(sys: &Path, out: &mut Vec<Disk>, depth: u32) {
    let Ok(mut dir) = std::fs::canonicalize(sys) else { return };
    if dir.join("partition").exists() {
        dir.pop();
    }
    let under: Vec<PathBuf> = std::fs::read_dir(dir.join("slaves")).into_iter().flatten().flatten().map(|e| e.path()).collect();
    if !under.is_empty() && depth < 8 {
        under.iter().for_each(|u| disks_of(u, out, depth + 1));
        return;
    }
    let is = |f: &str| std::fs::read_to_string(dir.join(f)).is_ok_and(|t| t.trim() == "1");
    let hint = is("removable");
    let removable = pulled_out(&dir, hint, std::fs::read_to_string(dir.join("device/type")).ok().as_deref());
    let name = dir.file_name().unwrap_or_default().to_string_lossy().into_owned();
    if !out.iter().any(|d| d.name == name) {
        out.push(Disk { name, slow: hint || removable || is("queue/rotational"), removable });
    }
}

/// Every device of the btrfs that the block device `sys` is part of.
fn btrfs_devices(sys: &Path) -> Vec<PathBuf> {
    let Some(name) = std::fs::canonicalize(sys).ok().and_then(|d| Some(d.file_name()?.to_os_string())) else { return Vec::new() };
    for fs in std::fs::read_dir("/sys/fs/btrfs").into_iter().flatten().flatten() {
        let devices = fs.path().join("devices");
        if devices.join(&name).exists() {
            return std::fs::read_dir(devices).into_iter().flatten().flatten().map(|e| e.path()).collect();
        }
    }
    Vec::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_can_be_pulled_out() {
        let at = |p: &str, hint, card| pulled_out(Path::new(p), hint, card);
        assert!(at("/sys/devices/pci0000:00/0000:00:15.0/usb2/2-3/2-3:1.0/host4/target4:0:0/4:0:0:0/block/sdc", false, None));
        assert!(at("/sys/devices/pci0000:00/0000:00:1c.0/host9/block/sdd", true, None));
        assert!(!at("/sys/devices/pci0000:00/0000:00:12.0/ata1/host0/target0:0:0/0:0:0:0/block/sda", true, None));
        assert!(at("/sys/devices/platform/mmc0/mmc0:aaaa/block/mmcblk0", false, Some("SD\n")));
        assert!(!at("/sys/devices/platform/mmc1/mmc1:0001/block/mmcblk1", false, Some("MMC\n")));
        assert!(!at("/sys/devices/pci0000:00/0000:01:00.0/nvme/nvme0/nvme0n1", false, None));
    }

    fn needs(op: &str, sources: &[&str], dest: Option<&str>, keys: &[&str]) -> Needs {
        let spec: Spec = serde_json::from_value(serde_json::json!({ "op": op, "sources": sources, "dest": dest })).unwrap();
        Needs { keys: keys.iter().map(|k| k.to_string()).collect(), ..Needs::paths(spec.op, &spec.sources, spec.dest.as_deref()) }
    }

    #[test]
    fn jobs_on_the_same_disk_wait_and_the_others_do_not() {
        let a = needs("copy", &["/v1/a"], Some("/v2"), &["disk:sda", "disk:sdb"]);
        let b = needs("copy", &["/v1/b"], Some("/v3"), &["disk:sda", "disk:sdc"]);
        let c = needs("copy", &["/v4/c"], Some("/v5"), &["disk:sdd"]);
        assert!(b.waits_for(&a, true));
        assert!(!c.waits_for(&a, true));
        assert!(!b.waits_for(&a, false));
    }

    #[test]
    fn items_in_use_are_not_taken_away_nor_read_half_done() {
        let copy = needs("copy", &["/v1/a/film"], Some("/v2/in"), &[]);
        for disks in [false, true] {
            // the original, a folder that holds it
            assert!(needs("delete", &["/v1/a/film"], None, &[]).waits_for(&copy, disks));
            assert!(needs("move", &["/v1/a"], Some("/v3"), &[]).waits_for(&copy, disks));
            // the copy still being written
            assert!(needs("copy", &["/v2/in/film/x"], Some("/v3"), &[]).waits_for(&copy, disks));
            assert!(needs("delete", &["/v2/in"], None, &[]).waits_for(&copy, disks));
            // what an earlier job is taking away
            assert!(copy.waits_for(&needs("delete", &["/v1/a"], None, &[]), disks));
            assert!(copy.waits_for(&needs("move", &["/v2"], Some("/v3"), &[]), disks));
        }
        // something new put in a folder being copied
        assert!(!needs("copy", &["/v5/n"], Some("/v1/a/film"), &[]).waits_for(&copy, true));
        // the same original copied elsewhere, a neighbour with a longer name
        assert!(!needs("copy", &["/v1/a/film"], Some("/v3"), &[]).waits_for(&copy, true));
        assert!(!needs("delete", &["/v1/a/film 2"], None, &[]).waits_for(&copy, true));
    }

    #[test]
    fn finds_the_mount_and_the_server() {
        let mounts = "1 0 8:1 / / rw - ext4 /dev/root rw\n2 1 0:5 / /proc/self rw shared:1 - cifs //me\\040@NAS/share rw\n";
        assert_eq!(mount_of(Path::new("/usr/no such"), mounts), Some(Mount { source: "/dev/root".into(), kind: "ext4".into() }));
        assert_eq!(unescape("a\\040b\\"), "a b\\");
        assert_eq!((host_of("//nas/share"), host_of("nas:/x"), host_of("me@nas:/x")), ("nas", "nas", "nas"));
    }

    #[test]
    fn servers_by_their_host_and_instant_jobs_use_nothing() {
        let hosts = vec![("ab".to_string(), "Server".to_string()), ("cd".to_string(), "server".to_string())];
        let k = |op, from: &str, to: &str| keys(op, false, &[PathBuf::from(from)], Some(Path::new(to)), &hosts, "");
        assert_eq!((address("localhost".into()), address("no such host".into())), (address("localhost".into()), "no such host".to_string()));
        // two connections to one server are one place
        assert_eq!(k(Op::Copy, "/:ab/x/f", "/:cd/y"), ["net:server"]);
        assert!(k(Op::Move, "/:ab/x/f", "/:ab/y").is_empty());
        assert!(k(Op::Delete, "/:ab/x/f", "/:ab/y").is_empty());
        // subvolumes of one btrfs: clones, unless each copy is read back
        let dir = tempfile::tempdir().unwrap();
        let (a, b) = (dir.path().join("a"), dir.path().join("b"));
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&b).unwrap();
        let on = |kind: &str| format!("1 0 8:1 / / rw - {kind} /dev/x rw\n");
        assert!(at_once(Op::Copy, false, &a, &b, &on("btrfs")));
        assert!(!at_once(Op::Copy, true, &a, &b, &on("btrfs")));
        assert!(!at_once(Op::Copy, false, &a, &b, &on("ext4")));
        assert!(at_once(Op::Move, true, &a, &b, &on("ext4")));
    }
}
