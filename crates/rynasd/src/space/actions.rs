//! The safe one-click actions and the review list of Space: what each would remove (dry
//! run, pure where it can be), and how it is done.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

use rynas_tasks::Cmd;

/// `journalctl --vacuum-size` frees what is above the cap.
pub fn journal_excess(usage: u64, cap: Option<u64>) -> u64 {
    cap.map_or(0, |c| usage.saturating_sub(c))
}

/// Catalogue serial folders that are neither the current nor the previous one (the
/// targets of the `current` and `previous` links); never a link itself.
pub fn stale_serials(dir: &Path) -> Vec<PathBuf> {
    let target = |l: &str| std::fs::read_link(dir.join(l)).ok().map(|t| if t.is_absolute() { t } else { dir.join(t) });
    let keep: BTreeSet<PathBuf> = ["current", "previous"].iter().filter_map(|l| target(l)).collect();
    let Ok(rd) = std::fs::read_dir(dir) else { return Vec::new() };
    let mut v: Vec<PathBuf> = rd
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .filter(|e| e.file_name().to_str().is_some_and(|n| !n.is_empty() && n.chars().all(|c| c.is_ascii_digit())))
        .map(|e| e.path())
        .filter(|p| !keep.contains(p))
        .collect();
    v.sort();
    v
}

/// One installed kernel image package.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Kernel {
    pub package: String,
    /// `uname -r` of the image (the package name without `linux-image-`).
    pub release: String,
    pub bytes: u64,
}

/// Installed versioned kernel images from `dpkg-query -W -f '${Package}\t${db:Status-Abbrev}\t${Installed-Size}\n' 'linux-image-*'`
/// (metapackages without a version left out).
pub fn parse_kernels(out: &str) -> Vec<Kernel> {
    out.lines()
        .filter_map(|l| {
            let mut f = l.split('\t');
            let (pkg, status, size) = (f.next()?, f.next()?, f.next().unwrap_or("0"));
            let release = pkg.strip_prefix("linux-image-")?;
            if !status.starts_with("ii") || !release.starts_with(|c: char| c.is_ascii_digit()) || release.ends_with("-dbg") {
                return None;
            }
            Some(Kernel { package: pkg.into(), release: release.into(), bytes: size.trim().parse::<u64>().unwrap_or(0) * 1024 })
        })
        .collect()
}

/// The series of a release: its `major.minor` and its flavour (`6.12.48+deb13-amd64` →
/// `6.12/amd64`), so each line of kernels keeps its newest.
pub fn series(release: &str) -> String {
    let flavour = release.rsplit('-').next().filter(|f| f.chars().any(|c| c.is_ascii_alphabetic())).unwrap_or("");
    let mm: Vec<&str> = release.split(['.', '-', '+']).take(2).collect();
    format!("{}/{flavour}", mm.join("."))
}

/// Compares versions by their numeric and text runs (`6.12.9` < `6.12.48`).
pub fn cmp_version(a: &str, b: &str) -> std::cmp::Ordering {
    fn runs(s: &str) -> Vec<(bool, String)> {
        let mut v: Vec<(bool, String)> = Vec::new();
        for c in s.chars() {
            let d = c.is_ascii_digit();
            match v.last_mut() {
                Some((kd, t)) if *kd == d => t.push(c),
                _ => v.push((d, c.to_string())),
            }
        }
        v
    }
    let (ra, rb) = (runs(a), runs(b));
    for (x, y) in ra.iter().zip(rb.iter()) {
        let o = match (x.0, y.0) {
            (true, true) => x.1.trim_start_matches('0').len().cmp(&y.1.trim_start_matches('0').len()).then_with(|| x.1.trim_start_matches('0').cmp(y.1.trim_start_matches('0'))),
            _ => x.1.cmp(&y.1),
        };
        if o != std::cmp::Ordering::Equal {
            return o;
        }
    }
    ra.len().cmp(&rb.len())
}

/// Kernels that may go: not the running one, not the newest of its series, not held.
pub fn old_kernels(installed: &[Kernel], running: &str, held: &BTreeSet<String>) -> Vec<Kernel> {
    let mut newest: std::collections::BTreeMap<String, &Kernel> = Default::default();
    for k in installed {
        let s = series(&k.release);
        match newest.get(&s) {
            Some(n) if cmp_version(&n.release, &k.release) != std::cmp::Ordering::Less => {}
            _ => {
                newest.insert(s, k);
            }
        }
    }
    let keep: BTreeSet<&str> = newest.values().map(|k| k.package.as_str()).collect();
    installed
        .iter()
        .filter(|k| k.release != running && !keep.contains(k.package.as_str()) && !held.contains(&k.package))
        .cloned()
        .collect()
}

/// What a removal finds of the review item "old kernel" `package` now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KernelNow {
    /// Still installed and still old: it may go.
    Old,
    /// No longer installed (apt removed it meanwhile): nothing to do.
    Gone,
    /// Installed but no longer old: the running one, the newest of its series, or held.
    Kept,
}

/// [`KernelNow`] of `package` among the `installed` kernels ([`parse_kernels`]).
pub fn kernel_now(package: &str, installed: &[Kernel], running: &str, held: &BTreeSet<String>) -> KernelNow {
    if !installed.iter().any(|k| k.package == package) {
        KernelNow::Gone
    } else if old_kernels(installed, running, held).iter().any(|k| k.package == package) {
        KernelNow::Old
    } else {
        KernelNow::Kept
    }
}

/// Files of the thumbnail cache, least recently used first: `(path, bytes, used at s)`.
pub fn cache_files(root: &Path) -> Vec<(PathBuf, u64, i64)> {
    use std::os::unix::fs::MetadataExt;
    let mut v = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else { continue };
        for e in rd.flatten() {
            let Ok(m) = e.metadata() else { continue };
            if m.is_dir() {
                stack.push(e.path());
            } else if m.is_file() {
                // the later of read and change: a thumbnail served is "used"
                v.push((e.path(), m.blocks() * 512, m.atime().max(m.mtime())));
            }
        }
    }
    v.sort_by_key(|x| x.2);
    v
}

/// What to evict from the cache to bring it under `cap` bytes: the oldest-used first.
pub fn evictions(files: &[(PathBuf, u64, i64)], cap: u64) -> Vec<PathBuf> {
    let mut total: u64 = files.iter().map(|f| f.1).sum();
    let mut out = Vec::new();
    for (p, b, _) in files {
        if total <= cap {
            break;
        }
        out.push(p.clone());
        total = total.saturating_sub(*b);
    }
    out
}

/// Downloaded package files and apt's package caches (what `apt-get clean` removes).
pub fn apt_cache_bytes(root: &Path) -> (u64, u32) {
    use std::os::unix::fs::MetadataExt;
    let mut bytes = 0;
    let mut n = 0;
    for d in ["var/cache/apt/archives", "var/cache/apt/archives/partial"] {
        let Ok(rd) = std::fs::read_dir(root.join(d)) else { continue };
        for e in rd.flatten() {
            if e.file_name().to_str().is_some_and(|x| x.ends_with(".deb")) {
                bytes += e.metadata().map(|m| m.blocks() * 512).unwrap_or(0);
                n += 1;
            }
        }
    }
    for f in ["var/cache/apt/pkgcache.bin", "var/cache/apt/srcpkgcache.bin"] {
        if let Ok(m) = std::fs::metadata(root.join(f)) {
            bytes += m.blocks() * 512;
        }
    }
    (bytes, n)
}

/// The home folders of regular accounts (uid 1000–59999) from a passwd text.
pub fn homes_of(passwd: &str) -> Vec<String> {
    passwd
        .lines()
        .filter_map(|l| {
            let f: Vec<&str> = l.split(':').collect();
            let uid: u32 = f.get(2)?.parse().ok()?;
            let home = f.get(5)?;
            ((1000..60000).contains(&uid) && home.starts_with('/') && *home != "/").then(|| home.to_string())
        })
        .collect()
}

/// A `btrfs receive` writes into `dir` now: a process `btrfs … receive …` (or btrbk's
/// `btrfs receive` behind its filter) with an argument or its working folder inside `dir`.
/// `proc` is `/proc` (a canned tree in tests).
pub fn receive_running(dir: &Path, proc: &Path) -> bool {
    let Ok(rd) = std::fs::read_dir(proc) else { return true };
    for e in rd.flatten() {
        let pid = e.path();
        if !e.file_name().to_str().is_some_and(|n| n.chars().all(|c| c.is_ascii_digit())) {
            continue;
        }
        let Ok(cmd) = std::fs::read(pid.join("cmdline")) else { continue };
        let args: Vec<String> = cmd.split(|b| *b == 0).filter(|a| !a.is_empty()).map(|a| String::from_utf8_lossy(a).into_owned()).collect();
        let is_btrfs = args.first().and_then(|a| Path::new(a).file_name()).is_some_and(|n| n == "btrfs");
        if !is_btrfs || !args.iter().any(|a| a == "receive") {
            continue;
        }
        let inside = |p: &Path| p.starts_with(dir);
        let cwd = std::fs::read_link(pid.join("cwd")).ok();
        if args.iter().any(|a| inside(Path::new(a))) || cwd.as_deref().is_some_and(inside) {
            return true;
        }
    }
    false
}

/// Checks that `root` is a plain tree on one device: no subvolume (inode 256 on btrfs, or
/// another device number) and no mount point anywhere below it. `boundary` decides for each
/// directory (the default: [`is_boundary`]). The walk goes through directory descriptors and
/// never follows a symlink ([`walk_plain`]).
pub fn plain_tree(root: &Path, boundary: &dyn Fn(&std::fs::Metadata, &std::fs::Metadata) -> bool) -> Result<(), String> {
    let (parent, name) = open_parent(root)?;
    match open_dir_nofollow(&parent, &name) {
        Ok(top) => {
            let tm = top.metadata().map_err(|e| format!("{}: {e}", root.display()))?;
            walk_plain(&top, root, &tm, boundary, false, 0)
        }
        Err(e) if not_a_dir(e) => Ok(()),
        Err(e) => Err(format!("{}: {e}", root.display())),
    }
}

/// Deepest folder level [`walk_plain`] goes down to.
const PLAIN_DEPTH: usize = 256;

/// The folder holding `path` (opened by its path: the caller's trusted part) and the last
/// component of `path`.
fn open_parent(path: &Path) -> Result<(std::fs::File, std::ffi::CString), String> {
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::OpenOptionsExt;
    let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
        return Err(format!("{}: not a removable path", path.display()));
    };
    let parent = if parent.as_os_str().is_empty() { Path::new(".") } else { parent };
    let dir = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_CLOEXEC)
        .open(parent)
        .map_err(|e| format!("{}: {e}", parent.display()))?;
    let name = std::ffi::CString::new(name.as_bytes()).map_err(|_| format!("{}: NUL in the name", path.display()))?;
    Ok((dir, name))
}

/// Opens the entry `name` of `dir` as a folder, refusing a symlink (`ELOOP`) and anything
/// that is not a folder (`ENOTDIR`).
fn open_dir_nofollow(dir: &std::fs::File, name: &std::ffi::CStr) -> nix::Result<std::fs::File> {
    use nix::fcntl::OFlag;
    nix::fcntl::openat(dir, name, OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC, nix::sys::stat::Mode::empty()).map(std::fs::File::from)
}

/// The entry was not opened as a folder because it is a file, a symlink or a device.
fn not_a_dir(e: nix::Error) -> bool {
    matches!(e, nix::Error::ENOTDIR | nix::Error::ELOOP)
}

/// The entry names of the open folder `dir`, read through a fresh descriptor of that same
/// folder, never through a path.
fn names_of(dir: &std::fs::File) -> nix::Result<Vec<std::ffi::CString>> {
    use nix::fcntl::OFlag;
    let mut d = nix::dir::Dir::openat(dir, c".", OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC, nix::sys::stat::Mode::empty())?;
    let mut out = Vec::new();
    for e in d.iter() {
        let n = e?.file_name().to_owned();
        if n.as_bytes() != b"." && n.as_bytes() != b".." {
            out.push(n);
        }
    }
    Ok(out)
}

/// Walks the open folder `dir` (`shown` is its path, for messages only): each folder below
/// is opened from its parent's descriptor without following a symlink and `boundary` is
/// asked about that open descriptor, never a path, so a folder swapped for a symlink midway
/// cannot lead the walk elsewhere. With `remove`, files and links are unlinked and emptied
/// folders removed, each relative to its parent's descriptor.
fn walk_plain(dir: &std::fs::File, shown: &Path, top: &std::fs::Metadata, boundary: &dyn Fn(&std::fs::Metadata, &std::fs::Metadata) -> bool, remove: bool, depth: usize) -> Result<(), String> {
    use nix::unistd::{UnlinkatFlags, unlinkat};
    use std::os::unix::ffi::OsStrExt;
    if depth > PLAIN_DEPTH {
        return Err(format!("{}: folders nested deeper than {PLAIN_DEPTH} levels", shown.display()));
    }
    for name in names_of(dir).map_err(|e| format!("{}: {e}", shown.display()))? {
        let p = shown.join(std::ffi::OsStr::from_bytes(name.as_bytes()));
        match open_dir_nofollow(dir, &name) {
            Ok(sub) => {
                let m = sub.metadata().map_err(|e| format!("{}: {e}", p.display()))?;
                if boundary(top, &m) {
                    return Err(format!("{} is a subvolume or a mount point", p.display()));
                }
                walk_plain(&sub, &p, top, boundary, remove, depth + 1)?;
                drop(sub);
                if remove {
                    unlinkat(dir, name.as_c_str(), UnlinkatFlags::RemoveDir).map_err(|e| format!("{}: {e}", p.display()))?;
                }
            }
            // a file, a symlink, a device: unlinked, never followed
            Err(e) if not_a_dir(e) => {
                if remove {
                    unlinkat(dir, name.as_c_str(), UnlinkatFlags::NoRemoveDir).map_err(|e| format!("{}: {e}", p.display()))?;
                }
            }
            // gone meanwhile
            Err(nix::Error::ENOENT) => {}
            Err(e) => return Err(format!("{}: {e}", p.display())),
        }
    }
    Ok(())
}

/// Another device, or the top of a btrfs subvolume (inode 256), below `top`.
pub fn is_boundary(top: &std::fs::Metadata, m: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    m.dev() != top.dev() || m.ino() == rynas_btrfs::ioctl::SUBVOL_TOP_INO
}

/// Removes a plain file or folder tree. It runs as root on folders share users can write
/// into, so everything below `path` goes through directory descriptors ([`walk_plain`]): the
/// whole tree is checked first (no subvolume, no mount point), then removed bottom up, every
/// folder opened from its parent's descriptor with `O_NOFOLLOW` and checked again on that
/// descriptor, every entry unlinked relative to it. A folder swapped for a symlink midway
/// makes the removal fail; nothing outside the tree is touched.
pub fn remove_plain_tree(path: &Path) -> Result<(), String> {
    remove_plain_tree_with(path, &is_boundary)
}

fn remove_plain_tree_with(path: &Path, boundary: &dyn Fn(&std::fs::Metadata, &std::fs::Metadata) -> bool) -> Result<(), String> {
    use nix::unistd::{UnlinkatFlags, unlinkat};
    let (parent, name) = open_parent(path)?;
    let top = match open_dir_nofollow(&parent, &name) {
        Ok(top) => top,
        // a file or a link: unlinked, never followed
        Err(e) if not_a_dir(e) => return unlinkat(&parent, name.as_c_str(), UnlinkatFlags::NoRemoveDir).map_err(|e| format!("{}: {e}", path.display())),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    let tm = top.metadata().map_err(|e| format!("{}: {e}", path.display()))?;
    walk_plain(&top, path, &tm, boundary, false, 0)?;
    walk_plain(&top, path, &tm, boundary, true, 0)?;
    drop(top);
    unlinkat(&parent, name.as_c_str(), UnlinkatFlags::RemoveDir).map_err(|e| format!("{}: {e}", path.display()))
}

/// A command run to completion (logged error text on failure).
pub fn run(c: Cmd) -> Result<String, String> {
    let out = c.output_blocking().map_err(|e| e.to_string())?;
    if out.success() { Ok(out.stdout) } else { Err(format!("{} {}", out.stderr.trim(), out.stdout.trim()).trim().to_string()) }
}

/// `btrfs subvolume sync <mount>`: waits until the filesystem has freed what deleted
/// subvolumes held (the cleaner works in the background).
pub fn subvolume_sync(mount: &Path) -> Result<(), String> {
    run(Cmd::new("btrfs").args(["subvolume", "sync"]).arg(mount).timeout(Duration::from_secs(3600))).map(|_| ())
}

/// Top-level subvolumes (parent 5) of a filesystem from `btrfs subvolume list <mount>`:
/// `(id, path)`.
pub fn top_level_subvolumes(list: &str) -> Vec<(u64, String)> {
    list.lines()
        .filter_map(|l| {
            let w: Vec<&str> = l.split_whitespace().collect();
            let id = w.get(1)?.parse().ok()?;
            let at = w.iter().position(|x| *x == "level")?;
            let level: u64 = w.get(at + 1)?.parse().ok()?;
            let p = w.iter().position(|x| *x == "path")?;
            let path = w[p + 1..].join(" ");
            (level == 5 && !path.contains('/')).then_some((id, path))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kernels_keep_running_newest_and_held() {
        let out = "linux-image-amd64\tii \t1\n\
                   linux-image-6.12.9+deb13-amd64\tii \t400000\n\
                   linux-image-6.12.48+deb13-amd64\tii \t410000\n\
                   linux-image-6.12.30+deb13-amd64\tii \t405000\n\
                   linux-image-6.1.0-30-amd64\tii \t300000\n\
                   linux-image-6.1.0-28-amd64\trc \t0\n\
                   linux-image-6.17.1-rt-amd64\tii \t1000\n";
        let k = parse_kernels(out);
        assert_eq!(k.len(), 5, "metapackage and removed package left out");
        assert_eq!(series("6.12.48+deb13-amd64"), "6.12/amd64");
        assert_eq!(series("6.1.0-30-amd64"), "6.1/amd64");
        let held: BTreeSet<String> = ["linux-image-6.12.9+deb13-amd64".to_string()].into();
        let old = old_kernels(&k, "6.12.30+deb13-amd64", &held);
        // 6.12.48 newest of 6.12, 6.12.30 running, 6.12.9 held, 6.1 and 6.17 alone in their series
        assert!(old.is_empty(), "{old:?}");
        let old = old_kernels(&k, "6.12.48+deb13-amd64", &BTreeSet::new());
        let names: Vec<&str> = old.iter().map(|k| k.release.as_str()).collect();
        assert_eq!(names, ["6.12.9+deb13-amd64", "6.12.30+deb13-amd64"]);
        assert_eq!(old[0].bytes, 400000 * 1024);
    }

    #[test]
    fn a_kernel_apt_removed_meanwhile_is_gone_not_refused() {
        let out = "linux-image-7.3.8-22-synodeb\tii \t60000\n\
                   linux-image-7.3.8-23-synodeb\tii \t60000\n\
                   linux-image-7.3.8-24-synodeb\tii \t60000\n\
                   linux-image-7.3.5-13-synodeb\trc \t0\n";
        let k = parse_kernels(out);
        let none = BTreeSet::new();
        let run = "7.3.8-24-synodeb";
        // listed by an older scan, purged by apt since: already gone, not a failure
        assert_eq!(kernel_now("linux-image-7.3.5-13-synodeb", &k, run, &none), KernelNow::Gone);
        assert_eq!(kernel_now("linux-image-7.3.8-22-synodeb", &k, run, &none), KernelNow::Old);
        // the running one and the newest of the series stay
        assert_eq!(kernel_now("linux-image-7.3.8-24-synodeb", &k, run, &none), KernelNow::Kept);
        let held: BTreeSet<String> = ["linux-image-7.3.8-22-synodeb".to_string()].into();
        assert_eq!(kernel_now("linux-image-7.3.8-22-synodeb", &k, run, &held), KernelNow::Kept);
    }

    #[test]
    fn versions_compare_by_numbers() {
        use std::cmp::Ordering::*;
        assert_eq!(cmp_version("6.12.9", "6.12.48"), Less);
        assert_eq!(cmp_version("6.12.48", "6.12.48"), Equal);
        assert_eq!(cmp_version("6.10", "6.9"), Greater);
    }

    #[test]
    fn evictions_take_the_least_recently_used_until_under_the_cap() {
        let f = vec![(PathBuf::from("a"), 10, 1), (PathBuf::from("b"), 10, 2), (PathBuf::from("c"), 10, 3)];
        assert_eq!(evictions(&f, 15), [PathBuf::from("a"), PathBuf::from("b")]);
        assert!(evictions(&f, 30).is_empty());
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(d.path().join("1000")).unwrap();
        std::fs::write(d.path().join("1000/x.jpg"), vec![0u8; 5000]).unwrap();
        assert_eq!(cache_files(d.path()).len(), 1);
    }

    #[test]
    fn serials_keep_current_and_previous() {
        let d = tempfile::tempdir().unwrap();
        for s in ["100", "101", "102", "103"] {
            std::fs::create_dir(d.path().join(s)).unwrap();
        }
        std::fs::create_dir(d.path().join("tmp")).unwrap();
        std::os::unix::fs::symlink("103", d.path().join("current")).unwrap();
        std::os::unix::fs::symlink(d.path().join("102"), d.path().join("previous")).unwrap();
        let v = stale_serials(d.path());
        assert_eq!(v, [d.path().join("100"), d.path().join("101")]);
    }

    #[test]
    fn plain_trees_only() {
        let d = tempfile::tempdir().unwrap();
        let t = d.path().join("copy.rynas-rollback-20261101T101010");
        std::fs::create_dir_all(t.join("a/sub")).unwrap();
        std::fs::write(t.join("a/sub/f"), b"x").unwrap();
        // a directory named "sub" stands for a subvolume or a mount point
        let fake = |_: &std::fs::Metadata, m: &std::fs::Metadata| {
            use std::os::unix::fs::MetadataExt;
            m.ino() == std::fs::metadata(t.join("a/sub")).unwrap().ino()
        };
        assert!(plain_tree(&t, &fake).unwrap_err().contains("subvolume or a mount point"));
        assert!(plain_tree(&t, &is_boundary).is_ok());
        remove_plain_tree(&t).unwrap();
        assert!(!t.exists());
        // a link is removed, never followed
        let keep = d.path().join("keep");
        std::fs::create_dir(&keep).unwrap();
        std::fs::write(keep.join("precious"), b"x").unwrap();
        std::fs::create_dir(&t).unwrap();
        std::os::unix::fs::symlink(&keep, t.join("link")).unwrap();
        remove_plain_tree(&t).unwrap();
        assert!(keep.join("precious").exists());
    }

    #[test]
    fn a_folder_swapped_for_a_link_midway_does_not_lead_the_removal_out() {
        let d = tempfile::tempdir().unwrap();
        let t = d.path().join("docs.rynas-before-restore-20261101T101010");
        std::fs::create_dir_all(t.join("sub")).unwrap();
        std::fs::write(t.join("sub/mine"), b"x").unwrap();
        let outside = d.path().join("outside");
        std::fs::create_dir(&outside).unwrap();
        std::fs::write(outside.join("precious"), b"x").unwrap();
        // once the removing walk has opened "sub" (after the check), a share user puts a
        // link to another folder in its place (the real folder moved aside)
        let seen = std::sync::atomic::AtomicUsize::new(0);
        let sub_ino = {
            use std::os::unix::fs::MetadataExt;
            std::fs::metadata(t.join("sub")).unwrap().ino()
        };
        let swap = |top: &std::fs::Metadata, m: &std::fs::Metadata| {
            use std::os::unix::fs::MetadataExt;
            if m.ino() == sub_ino && seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 1 {
                std::fs::rename(t.join("sub"), d.path().join("moved")).unwrap();
                std::os::unix::fs::symlink(&outside, t.join("sub")).unwrap();
            }
            is_boundary(top, m)
        };
        let r = remove_plain_tree_with(&t, &swap);
        assert_eq!(seen.load(std::sync::atomic::Ordering::SeqCst), 2);
        assert!(r.is_err(), "the link in place of the folder is not removed as a folder: {r:?}");
        // what the walk deleted is in the folder it opened, nothing behind the link
        assert!(outside.join("precious").exists());
        assert!(!d.path().join("moved/mine").exists());
    }

    #[test]
    fn receives_into_a_folder_are_seen() {
        let d = tempfile::tempdir().unwrap();
        let proc = d.path().join("proc");
        let p = |pid: &str, cmd: &[&str], cwd: &str| {
            std::fs::create_dir_all(proc.join(pid)).unwrap();
            std::fs::write(proc.join(pid).join("cmdline"), cmd.join("\0") + "\0").unwrap();
            std::os::unix::fs::symlink(cwd, proc.join(pid).join("cwd")).unwrap();
        };
        p("10", &["/usr/bin/btrfs", "receive", "/vol1/pcs/a/.incoming/x"], "/");
        p("11", &["btrfs", "-q", "receive", "-e"], "/vol1/.replicas/docs");
        p("12", &["btrfs", "subvolume", "list", "/vol1/other"], "/vol1/other");
        p("13", &["sh", "-c", "btrfs receive /vol1/other"], "/");
        assert!(receive_running(Path::new("/vol1/pcs/a"), &proc));
        assert!(receive_running(Path::new("/vol1/.replicas/docs"), &proc));
        assert!(!receive_running(Path::new("/vol1/other"), &proc));
        // an unreadable /proc: assume one runs
        assert!(receive_running(Path::new("/vol1/other"), &d.path().join("none")));
    }

    #[test]
    fn small_parsers() {
        assert_eq!(journal_excess(3 << 30, Some(2 << 30)), 1 << 30);
        assert_eq!(journal_excess(1 << 30, Some(2 << 30)), 0);
        assert_eq!(journal_excess(1 << 30, None), 0);
        let pw = "root:x:0:0:root:/root:/bin/bash\nann:x:1000:1000::/home/ann:/bin/bash\nnobody:x:65534:65534::/nonexistent:/usr/sbin/nologin\nsvc:x:1001:1001::/:/bin/false\n";
        assert_eq!(homes_of(pw), ["/home/ann"]);
        let list = "ID 256 gen 900 top level 5 path @rootfs\nID 257 gen 10 top level 5 path @rootfs.rynas-rollback-20261101T101010\nID 300 gen 5 top level 256 path .snapshots/rootfs/rootfs.20261101T0100\n";
        assert_eq!(top_level_subvolumes(list), [(256, "@rootfs".to_string()), (257, "@rootfs.rynas-rollback-20261101T101010".to_string())]);
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(d.path().join("var/cache/apt/archives/partial")).unwrap();
        std::fs::write(d.path().join("var/cache/apt/archives/a.deb"), vec![1u8; 9000]).unwrap();
        std::fs::write(d.path().join("var/cache/apt/archives/lock"), b"").unwrap();
        assert_eq!(apt_cache_bytes(d.path()).1, 1);
    }
}
