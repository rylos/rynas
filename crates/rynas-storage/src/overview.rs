//! The cheap, unprivileged storage overview of the dashboard (`GET /api/v1/storage`, served by
//! rynas-web without rynasd): disks from `/sys/block` + the udev database, md arrays from
//! `/proc/mdstat` + sysfs, btrfs RAID filesystems from `/sys/fs/btrfs` (and configured ones
//! left unmounted by a missing device, from the udev database and `/etc/fstab`), mounted filesystems
//! from `/proc/self/mountinfo` (flagged when on a removable/USB disk). No command, no
//! SMART, no ioctl: nothing here wakes a disk, and nothing needs root.
//!
//! It reuses the parsers of the full inventory ([`crate::md::parse_mdstat`],
//! [`crate::md::read_sysfs`], [`crate::mounts::parse_mountinfo`]) and its power-state enum;
//! the answer keeps the `Disk`/`RaidArray`/`Filesystem` shapes of `StorageOverview` (string
//! fields) until the coordinated move to the `DiskSummary`/`MdArray` subsets.

use rynas_api_types::storage::{M2Ref, PowerState};
use rynas_api_types::{ArrayStatus, Disk, Filesystem, HardwareStatus, RaidArray};

use crate::host::Host;
use crate::md::{StatArray, parse_mdstat, read_sysfs};
use crate::mounts::{Mount, parse_mountinfo};

/// synohwd data older than this is not trusted for the power state.
pub const HW_FRESH_S: u64 = 120;

/// Physical disks as the kernel names them: `sdX`, `vdX`, `xvdX`, `hdX`, `nvmeXnY`,
/// `mmcblkX` (no partitions, md, dm, loop, zram, optical drives).
pub fn is_physical_disk(name: &str) -> bool {
    fn letters_after<'a>(name: &'a str, prefix: &str) -> Option<&'a str> {
        name.strip_prefix(prefix)
            .filter(|r| !r.is_empty() && r.bytes().all(|b| b.is_ascii_lowercase()))
    }
    fn digits(s: &str) -> bool {
        !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
    }
    if ["sd", "vd", "xvd", "hd"]
        .iter()
        .any(|p| letters_after(name, p).is_some())
    {
        return true;
    }
    if let Some(r) = name.strip_prefix("nvme") {
        return r
            .split_once('n')
            .is_some_and(|(c, n)| digits(c) && digits(n));
    }
    name.strip_prefix("mmcblk").is_some_and(digits)
}

// ---------------------------------------------------------------- disks

/// Transport from the resolved sysfs path of the block device, falling back to udev's ID_BUS.
pub fn transport(sys_path: &str, name: &str, udev_bus: Option<&str>) -> String {
    let t = if sys_path.contains("/usb") {
        "usb"
    } else if name.starts_with("nvme") || sys_path.contains("/nvme/") {
        "nvme"
    } else if sys_path.contains("/end_device-") || sys_path.contains("/sas_") {
        "sas"
    } else if sys_path.contains("/ata") {
        "sata"
    } else if sys_path.contains("/virtio") {
        "virtio"
    } else if name.starts_with("mmcblk") {
        "mmc"
    } else {
        match udev_bus {
            Some("ata") => "sata",
            Some(b) if !b.is_empty() => b,
            _ => "unknown",
        }
    };
    t.to_string()
}

/// `E:KEY=VALUE` of a udev database file (`/run/udev/data/b<maj>:<min>`).
pub fn udev_prop<'a>(db: &'a str, key: &str) -> Option<&'a str> {
    db.lines()
        .filter_map(|l| l.strip_prefix("E:"))
        .find_map(|l| l.strip_prefix(key)?.strip_prefix('='))
}

/// Facts the hardware provider gives about a disk.
#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub struct HwDisk {
    pub bay: Option<u32>,
    /// The M.2 slot of an NVMe disk.
    pub m2: Option<M2Ref>,
    /// Some(true) standby, Some(false) awake, None unknown
    pub asleep: Option<bool>,
}

pub fn hw_disk(hw: Option<&HardwareStatus>, name: &str) -> HwDisk {
    let Some(h) = hw else {
        return HwDisk::default();
    };
    let Some(b) = h.bays.iter().find(|b| b.device.as_deref() == Some(name)) else {
        return HwDisk {
            m2: h
                .m2
                .iter()
                .find(|s| s.present && s.device.as_deref() == Some(name))
                .map(|s| M2Ref { number: s.number }),
            ..HwDisk::default()
        };
    };
    let fresh = h.age_s.is_some_and(|a| a <= HW_FRESH_S);
    HwDisk {
        bay: Some(b.number),
        m2: None,
        asleep: fresh.then_some(b.asleep),
    }
}

/// Power state without touching the disk: recent I/O means awake, else the provider's flag.
pub fn power_state(asleep: Option<bool>, recent_io: bool) -> PowerState {
    match (asleep, recent_io) {
        (_, true) => PowerState::Active,
        (Some(true), false) => PowerState::Standby,
        (Some(false), false) => PowerState::Active,
        (None, false) => PowerState::Unknown,
    }
}

pub fn disks(
    host: &dyn Host,
    hw: Option<&HardwareStatus>,
    recent_io: &dyn Fn(&str) -> bool,
) -> Vec<Disk> {
    let mut names: Vec<String> = host
        .list("/sys/block")
        .into_iter()
        .filter(|n| is_physical_disk(n))
        .collect();
    names.sort_by(|a, b| a.len().cmp(&b.len()).then_with(|| a.cmp(b)));
    let read = |p: String| host.read(&p).map(|s| s.trim().to_string());
    names
        .into_iter()
        .filter_map(|name| {
            let dir = format!("/sys/block/{name}");
            let size = read(format!("{dir}/size"))?.parse::<u64>().ok()? * 512;
            if size == 0 {
                return None; // empty card reader, ejected media
            }
            let udev = read(format!("{dir}/dev"))
                .and_then(|d| host.read(&format!("/run/udev/data/b{d}")))
                .unwrap_or_default();
            let sys_path = host.canonical(&dir).unwrap_or_default();
            let serial = udev_prop(&udev, "ID_SERIAL_SHORT")
                .map(str::to_string)
                .or_else(|| read(format!("{dir}/device/serial")))
                .unwrap_or_default();
            let model = read(format!("{dir}/device/model"))
                .filter(|m| !m.is_empty())
                .or_else(|| udev_prop(&udev, "ID_MODEL").map(|m| m.replace('_', " ")))
                .unwrap_or_default();
            let h = hw_disk(hw, &name);
            Some(Disk {
                transport: transport(&sys_path, &name, udev_prop(&udev, "ID_BUS")),
                rotational: read(format!("{dir}/queue/rotational")).as_deref() == Some("1"),
                power_state: power_state(h.asleep, recent_io(&name)),
                bay: h.bay,
                model,
                serial,
                size,
                name,
            })
        })
        .collect()
}

// ---------------------------------------------------------------- md arrays

/// The overview's one-word state of an array: "degraded" while a member is missing or
/// faulty (only a running rebuild, "recovering", stands in for it), else the running action
/// if any ("resyncing", "checking"...; "resync-delayed" while waiting), else "inactive" or
/// the sysfs `array_state` ("clean", "active", "read-auto"...).
fn overview_state(a: &StatArray, array_state: Option<&str>) -> String {
    let degraded = a.active
        && (a.members.iter().any(|m| m.faulty) || a.map.as_deref().is_some_and(|m| m.contains('_')));
    // a check or resync on a degraded array (a scheduled scrub, the monthly check) runs for
    // hours: the missing disk must stay in sight
    let rebuilding = a.sync.as_ref().is_some_and(|s| s.action == "recovery" && s.pct.is_some());
    if degraded && !rebuilding {
        return "degraded".into();
    }
    if let Some(s) = &a.sync {
        match (s.pct, &s.waiting) {
            (Some(_), _) => {
                return match s.action.as_str() {
                    "resync" => "resyncing",
                    "recovery" => "recovering",
                    "check" => "checking",
                    "repair" => "repairing",
                    "reshape" => "reshaping",
                    other => other,
                }
                .to_string();
            }
            (None, Some(w)) => return format!("{}-{w}", s.action),
            (None, None) => {}
        }
    }
    if !a.active {
        return "inactive".into();
    }
    match array_state {
        Some(s) if !s.is_empty() => s.to_string(),
        _ => "active".into(),
    }
}

/// The overview arrays from the text of `/proc/mdstat` and sysfs `array_state`.
pub fn arrays_from(mdstat: &str, array_state: &dyn Fn(&str) -> Option<String>) -> Vec<RaidArray> {
    arrays_of(&parse_mdstat(mdstat), array_state)
}

fn arrays_of(stats: &[StatArray], array_state: &dyn Fn(&str) -> Option<String>) -> Vec<RaidArray> {
    stats
        .iter()
        .map(|a| {
            let st = if a.active && a.sync.is_none() {
                array_state(&a.name)
            } else {
                None
            };
            let state = overview_state(a, st.as_deref());
            RaidArray {
                name: a.name.clone(),
                level: a.level.clone(),
                size: a.blocks * 1024,
                members: a.members.iter().map(|m| m.device.clone()).collect(),
                status: status_of(&state),
                state,
                sync_pct: a.sync.as_ref().and_then(|s| s.pct),
                tiers: Vec::new(),
            }
        })
        .collect()
}

/// md arrays (the tiers of a flexible RAID as one entry), then the btrfs filesystems with a
/// RAID profile of their own.
pub fn arrays(host: &dyn Host) -> Vec<RaidArray> {
    let mut stats = parse_mdstat(&host.read("/proc/mdstat").unwrap_or_default());
    for a in stats.iter_mut().filter(|a| a.sync.is_some()) {
        let action = host.read(&format!("/sys/block/{}/md/sync_action", a.name));
        a.sync = crate::md::named_sync(a.sync.as_ref(), action.as_deref());
    }
    let v = arrays_of(&stats, &|md| read_sysfs(host, md).array_state);
    let links = md_links(host);
    let mut v = group_flexible(&stats, v, &|md| lvm_holder(host, md), &|md| {
        links.get(md).cloned()
    });
    v.extend(btrfs_arrays(host));
    v.extend(btrfs_waiting(host));
    v
}

// ---------------------------------------------------------------- flexible RAID

/// The LVM logical volume holding an md array: (its dm kernel name, its device-mapper
/// name), from `/sys/block/<md>/holders` and the dm `uuid`/`name` files (world-readable).
fn lvm_holder(host: &dyn Host, md: &str) -> Option<(String, String)> {
    host.list(&format!("/sys/block/{md}/holders"))
        .into_iter()
        .filter(|h| h.starts_with("dm-"))
        .find_map(|h| {
            let uuid = host.read(&format!("/sys/block/{h}/dm/uuid"))?;
            if !uuid.trim().starts_with("LVM-") {
                return None;
            }
            let name = host.read(&format!("/sys/block/{h}/dm/name"))?;
            Some((h, name.trim().to_string()))
        })
}

/// Kernel name → md name of the `/dev/md/<name>` links ("md126" → "vol2_t1").
fn md_links(host: &dyn Host) -> std::collections::HashMap<String, String> {
    host.list("/dev/md")
        .into_iter()
        .filter_map(|n| {
            let target = host.canonical(&format!("/dev/md/{n}"))?;
            Some((target.trim_start_matches("/dev/").to_string(), n))
        })
        .collect()
}

/// The disk of a partition name: "sdb2" → "sdb", "nvme0n1p2" → "nvme0n1".
fn part_disk(name: &str) -> String {
    let base = name.trim_end_matches(|c: char| c.is_ascii_digit());
    match base.strip_suffix('p') {
        Some(d) if d.ends_with(|c: char| c.is_ascii_digit()) => d.to_string(),
        _ if base.is_empty() => name.to_string(),
        _ => base.to_string(),
    }
}

/// The tier number of an md name `<label>_t<N>`.
fn tier_number(name: &str) -> Option<(&str, u32)> {
    let (label, n) = name.rsplit_once("_t")?;
    Some((label, n.parse().ok()?))
}

/// How bad an overview state is, to pick the worst tier.
/// The health of an overview state ([`overview_state`], the btrfs and flexible entries):
/// what the interface shows, so that it never reads the words.
pub fn status_of(state: &str) -> ArrayStatus {
    let has = |w: &str| state.contains(w);
    if has("degraded") {
        ArrayStatus::Degraded
    } else if has("fail") || has("inactive") || has("broken") {
        // "broken": a RAID0 or linear array that lost a member (no `_` in its map, no
        // faulty flag: the kernel's array_state is the only sign)
        ArrayStatus::Failed
    } else if ["resync", "recover", "check", "repair", "reshap"].iter().any(|w| has(w)) {
        ArrayStatus::Syncing
    } else if has("clean") || has("active") || matches!(state, "read-auto" | "write-pending" | "readonly" | "read-only") {
        // read-only (mdadm --readonly): every member there, writes refused
        ArrayStatus::Healthy
    } else {
        ArrayStatus::Unknown
    }
}

fn state_rank(s: &str) -> u8 {
    match s {
        "inactive" | "broken" => 5,
        s if s.contains("degraded") => 4,
        "resyncing" | "recovering" | "reshaping" | "repairing" | "checking" => 2,
        s if s.ends_with("-delayed") || s.ends_with("-pending") => 1,
        _ => 0,
    }
}

/// The tier arrays of a flexible RAID as one entry: md arrays (RAID1/5/6) held by one LVM
/// logical volume, when there are several or they carry tier names (`<label>_tN`). The entry
/// is named after the volume (`rynas_<label>` → `<label>`), its level is `flex1`/`flex2`,
/// its members are the disks, its state the worst tier's, its progress the running tier's,
/// and `tiers` keeps the arrays. Any other array stays as it is.
pub fn group_flexible(
    stats: &[StatArray],
    arrays: Vec<RaidArray>,
    holder_of: &dyn Fn(&str) -> Option<(String, String)>,
    link_of: &dyn Fn(&str) -> Option<String>,
) -> Vec<RaidArray> {
    let stat = |name: &str| stats.iter().find(|s| s.name == name);
    // holder → (dm name, indices of its arrays)
    let mut groups: Vec<(String, String, Vec<usize>)> = Vec::new();
    for (i, a) in arrays.iter().enumerate() {
        if !matches!(a.level.as_str(), "raid1" | "raid5" | "raid6") {
            continue;
        }
        let Some((holder, dm)) = holder_of(&a.name) else {
            continue;
        };
        match groups.iter_mut().find(|g| g.0 == holder) {
            Some(g) => g.2.push(i),
            None => groups.push((holder, dm, vec![i])),
        }
    }
    let mut grouped: Vec<(usize, RaidArray, Vec<usize>)> = Vec::new();
    for (_, dm, mut idx) in groups {
        let named = idx
            .iter()
            .any(|&i| link_of(&arrays[i].name).is_some_and(|n| tier_number(&n).is_some()));
        if idx.len() < 2 && !named {
            continue;
        }
        let tolerance = idx
            .iter()
            .map(|&i| {
                let a = &arrays[i];
                let raid_disks = stat(&a.name)
                    .and_then(|s| s.raid_disks)
                    .unwrap_or(a.members.len() as u32);
                crate::md::tolerance(&a.level, raid_disks)
            })
            .min()
            .unwrap_or(0);
        if tolerance == 0 {
            continue;
        }
        idx.sort_by_key(|&i| {
            let n = link_of(&arrays[i].name).and_then(|n| tier_number(&n).map(|(_, t)| t));
            (n.unwrap_or(u32::MAX), arrays[i].name.clone())
        });
        let label = crate::lvm::split_dm_name(&dm)
            .map(|(vg, _)| vg.strip_prefix("rynas_").map(str::to_string).unwrap_or(vg))
            .or_else(|| {
                idx.iter().find_map(|&i| {
                    link_of(&arrays[i].name)
                        .and_then(|n| tier_number(&n).map(|(l, _)| l.to_string()))
                })
            })
            .unwrap_or(dm);
        let mut members: Vec<String> = Vec::new();
        for &i in &idx {
            for m in &arrays[i].members {
                let d = part_disk(m);
                if !members.contains(&d) {
                    members.push(d);
                }
            }
        }
        members.sort_by(|a, b| a.len().cmp(&b.len()).then_with(|| a.cmp(b)));
        let tiers: Vec<RaidArray> = idx.iter().map(|&i| arrays[i].clone()).collect();
        let worst = tiers
            .iter()
            .max_by_key(|t| state_rank(&t.state))
            .map(|t| t.state.clone())
            .unwrap_or_default();
        let entry = RaidArray {
            name: label,
            level: if tolerance >= 2 { "flex2" } else { "flex1" }.into(),
            size: tiers.iter().map(|t| t.size).sum(),
            members,
            status: status_of(&worst),
            state: worst,
            sync_pct: tiers.iter().find_map(|t| t.sync_pct),
            tiers,
        };
        grouped.push((*idx.iter().min().unwrap_or(&0), entry, idx));
    }
    let taken: std::collections::HashSet<usize> =
        grouped.iter().flat_map(|(_, _, idx)| idx.iter().copied()).collect();
    let mut out = Vec::new();
    for (i, a) in arrays.into_iter().enumerate() {
        if let Some((_, entry, _)) = grouped.iter().find(|(first, _, _)| *first == i) {
            out.push(entry.clone());
        }
        if !taken.contains(&i) {
            out.push(a);
        }
    }
    out
}

// ---------------------------------------------------------------- btrfs RAID

/// btrfs RAID profiles, strongest first: (name, copies of each block, fewest devices).
/// raid5/raid6 have parity instead of copies (0).
const BTRFS_RAID: &[(&str, u64, usize)] = &[
    ("raid1c4", 4, 4),
    ("raid1c3", 3, 3),
    ("raid6", 0, 3),
    ("raid10", 2, 2),
    ("raid5", 0, 2),
    ("raid1", 2, 2),
];

/// Usable bytes of a btrfs profile over devices of `sizes` bytes: an estimate like the md
/// array size (what the data could fill if all of it had this profile).
fn btrfs_usable(profile: &str, sizes: &[u64]) -> u64 {
    let total: u64 = sizes.iter().sum();
    let n = sizes.len() as u64;
    match profile {
        "raid5" if n > 1 => total / n * (n - 1),
        "raid6" if n > 2 => total / n * (n - 2),
        "raid5" | "raid6" => 0,
        _ => {
            let copies = BTRFS_RAID
                .iter()
                .find(|(p, _, _)| *p == profile)
                .map_or(1, |(_, c, _)| *c)
                .max(1);
            total / copies
        }
    }
}

/// Mounted btrfs filesystems with a RAID data profile, from sysfs only (no `btrfs` command,
/// nothing that touches a disk): `/sys/fs/btrfs/<uuid>/{label, devices/, devinfo/<id>/missing,
/// allocation/data/<profile>}`. `single`/`dup` filesystems are not arrays. "degraded" when a
/// device is missing (`devinfo/<id>/missing`, kernel ≥ 5.9, or fewer devices present than
/// known) or there are fewer devices than the profile needs, else "clean".
pub fn btrfs_arrays(host: &dyn Host) -> Vec<RaidArray> {
    let root = "/sys/fs/btrfs";
    let mut uuids: Vec<String> = host
        .list(root)
        .into_iter()
        .filter(|u| u != "features")
        .collect();
    uuids.sort();
    uuids
        .into_iter()
        .filter_map(|uuid| {
            let dir = format!("{root}/{uuid}");
            let profiles = host.list(&format!("{dir}/allocation/data"));
            let &(profile, _, needs) = BTRFS_RAID
                .iter()
                .find(|(p, _, _)| profiles.iter().any(|x| x == p))?;
            let mut members = host.list(&format!("{dir}/devices"));
            members.sort();
            let devinfo = host.list(&format!("{dir}/devinfo"));
            let missing = devinfo.iter().any(|id| {
                host.read(&format!("{dir}/devinfo/{id}/missing"))
                    .is_some_and(|m| m.trim() == "1")
            });
            let degraded = missing || members.len() < devinfo.len() || members.len() < needs;
            let sizes: Vec<u64> = members
                .iter()
                .filter_map(|m| {
                    host.read(&format!("/sys/class/block/{m}/size"))?
                        .trim()
                        .parse::<u64>()
                        .ok()
                })
                .map(|s| s * 512)
                .collect();
            let label = host
                .read(&format!("{dir}/label"))
                .map(|l| l.trim().to_string())
                .filter(|l| !l.is_empty());
            Some(RaidArray {
                name: label.unwrap_or_else(|| uuid.chars().take(8).collect()),
                level: format!("btrfs {profile}"),
                size: btrfs_usable(profile, &sizes),
                members,
                state: if degraded { "degraded" } else { "clean" }.into(),
                status: if degraded { ArrayStatus::Degraded } else { ArrayStatus::Healthy },
                sync_pct: None,
                tiers: Vec::new(),
            })
        })
        .collect()
}

/// Configured btrfs volumes that are not mounted because a device is missing, without a
/// command or a disk read: udev's `btrfs ready` marks each member of a multi-device btrfs
/// whose devices are not all there (`ID_BTRFS_READY=0` in `/run/udev/data`), the filesystem
/// is not mounted (no `/sys/fs/btrfs/<uuid>`), and `/etc/fstab` mounts it at `/<label>` (by
/// `UUID=` or `LABEL=`). Each is an array in state "inactive" (a failure) with the members
/// present; the full inventory of rynasd says how many are missing.
pub fn btrfs_waiting(host: &dyn Host) -> Vec<RaidArray> {
    use crate::btrfs_repair::parse_fstab;
    let fstab = parse_fstab(&host.read("/etc/fstab").unwrap_or_default());
    let volumes: Vec<&crate::btrfs_repair::FstabEntry> = fstab
        .iter()
        .filter(|e| e.fstype == "btrfs" && e.mountpoint.strip_prefix('/').is_some_and(crate::plan::valid_label))
        .collect();
    if volumes.is_empty() {
        return Vec::new();
    }
    // uuid → (label, members)
    let mut found: std::collections::BTreeMap<String, (Option<String>, Vec<String>)> = Default::default();
    let mut names = host.list("/sys/class/block");
    names.sort();
    for name in names {
        let Some(dev) = host.read(&format!("/sys/class/block/{name}/dev")) else { continue };
        let Some(db) = host.read(&format!("/run/udev/data/b{}", dev.trim())) else { continue };
        if udev_prop(&db, "ID_FS_TYPE") != Some("btrfs") || udev_prop(&db, "ID_BTRFS_READY") != Some("0") {
            continue;
        }
        let Some(uuid) = udev_prop(&db, "ID_FS_UUID") else { continue };
        let e = found.entry(uuid.to_ascii_lowercase()).or_default();
        e.0 = udev_prop(&db, "ID_FS_LABEL").map(str::to_string).filter(|l| !l.is_empty());
        e.1.push(name);
    }
    found
        .into_iter()
        .filter(|(uuid, _)| host.list(&format!("/sys/fs/btrfs/{uuid}")).is_empty())
        .filter(|(uuid, (label, _))| {
            volumes.iter().any(|e| {
                e.spec.strip_prefix("UUID=").is_some_and(|u| u.trim_matches('"').eq_ignore_ascii_case(uuid))
                    || e.spec.strip_prefix("LABEL=").is_some_and(|l| label.as_deref() == Some(l.trim_matches('"')))
            })
        })
        .map(|(uuid, (label, members))| RaidArray {
            name: label.unwrap_or_else(|| uuid.chars().take(8).collect()),
            level: "btrfs".into(),
            size: 0,
            members,
            state: "inactive".into(),
            status: ArrayStatus::Failed,
            sync_pct: None,
            tiers: Vec::new(),
        })
        .collect()
}

// ---------------------------------------------------------------- filesystems

const PSEUDO_FS: &[&str] = &[
    "proc",
    "sysfs",
    "tmpfs",
    "devtmpfs",
    "devpts",
    "cgroup",
    "cgroup2",
    "overlay",
    "squashfs",
    "autofs",
    "mqueue",
    "hugetlbfs",
    "debugfs",
    "tracefs",
    "securityfs",
    "pstore",
    "bpf",
    "configfs",
    "fusectl",
    "binfmt_misc",
    "efivarfs",
    "ramfs",
    "rpc_pipefs",
    "nsfs",
    "selinuxfs",
    "nfsd",
    "fuse",
    "iso9660",
    "udf",
    "ecryptfs",
    "zram",
];
const USEFUL_FUSE: &[&str] = &[
    "fuse.mergerfs",
    "fuse.sshfs",
    "fuse.rclone",
    "fuse.glusterfs",
    "fuse.s3fs",
    "fuse.ceph",
];
/// Filesystems whose `statvfs` may hang on a dead server.
pub const NETWORK_FS: &[&str] = &[
    "nfs",
    "nfs4",
    "cifs",
    "smb3",
    "ceph",
    "glusterfs",
    "fuse.sshfs",
    "fuse.rclone",
    "fuse.glusterfs",
    "fuse.s3fs",
    "fuse.ceph",
];

fn shown(m: &Mount) -> bool {
    if PSEUDO_FS.contains(&m.fstype.as_str()) {
        return false;
    }
    if m.fstype.starts_with("fuse.") && !USEFUL_FUSE.contains(&m.fstype.as_str()) {
        return false;
    }
    let under = |p: &str| m.mountpoint == p || m.mountpoint.starts_with(&format!("{p}/"));
    if [
        "/proc",
        "/sys",
        "/dev",
        "/snap",
        "/var/lib/docker",
        "/var/lib/containers",
    ]
    .iter()
    .any(|p| under(p))
    {
        return false;
    }
    !(under("/run") && !under("/run/media"))
}

/// Real filesystems only, one entry per filesystem: bind mounts and btrfs subvolumes of the
/// same superblock (same `major:minor`) collapse into the main mountpoint (root "/" first,
/// else the shortest path).
pub fn select_filesystems(mounts: Vec<Mount>) -> Vec<Mount> {
    let mut chosen: Vec<Mount> = Vec::new();
    for m in mounts.into_iter().filter(shown) {
        match chosen.iter_mut().find(|c| c.majmin == m.majmin) {
            Some(c) => {
                let better = (m.root == "/" && c.root != "/")
                    || ((m.root == "/") == (c.root == "/")
                        && m.mountpoint.len() < c.mountpoint.len());
                if better {
                    *c = m;
                }
            }
            None => chosen.push(m),
        }
    }
    chosen.sort_by(|a, b| a.mountpoint.cmp(&b.mountpoint));
    chosen
}

pub fn mounts(host: &dyn Host) -> Vec<Mount> {
    select_filesystems(parse_mountinfo(&crate::mounts::read_host_mountinfo(|p| host.read(p))))
}

/// Sizes of a mounted filesystem in bytes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FsSizes {
    pub size: u64,
    pub used: u64,
    pub avail: u64,
}

/// `statvfs(2)`. May block forever on a dead network mount: callers run it on a thread they
/// can abandon (rynas-web's mount prober), never on a shared pool.
pub fn statvfs(path: &str) -> Option<FsSizes> {
    let c = std::ffi::CString::new(path).ok()?;
    // SAFETY: an all-zero statvfs is a valid value of this plain C struct.
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: valid NUL-terminated path and a properly sized out struct.
    if unsafe { libc::statvfs(c.as_ptr(), &mut st) } != 0 {
        return None;
    }
    let f = st.f_frsize as u64;
    let blocks = st.f_blocks as u64;
    Some(FsSizes {
        size: blocks * f,
        used: blocks.saturating_sub(st.f_bfree as u64) * f,
        avail: st.f_bavail as u64 * f,
    })
}

pub fn filesystem(m: &Mount, sizes: Option<FsSizes>, removable: bool) -> Filesystem {
    let s = sizes.unwrap_or_default();
    Filesystem {
        mountpoint: m.mountpoint.clone(),
        source: m.source.clone(),
        fstype: m.fstype.clone(),
        size: s.size,
        used: s.used,
        avail: s.avail,
        removable,
        // rynas-web's mount prober knows (crates/rynas-web/src/storage.rs)
        unresponsive: false,
    }
}

/// The whole disk under a device node: "/dev/sdd1" → "sdd", "/dev/nvme0n1p2" → "nvme0n1",
/// "/dev/sdd" → "sdd". None for md, dm, network sources...
pub fn disk_of(host: &dyn Host, source: &str) -> Option<String> {
    let name = source.strip_prefix("/dev/")?;
    if is_physical_disk(name) {
        return Some(name.to_string());
    }
    if name.is_empty() || name.contains('/') {
        return None;
    }
    // /sys/class/block/sdd1 → /sys/devices/.../block/sdd/sdd1
    let path = host.canonical(&format!("/sys/class/block/{name}"))?;
    let mut up = path.rsplit('/');
    up.next();
    up.next()
        .filter(|p| is_physical_disk(p))
        .map(str::to_string)
}

/// A disk the NAS does not own: on USB, or flagged removable by the kernel.
pub fn removable_disk(host: &dyn Host, d: &Disk) -> bool {
    d.transport == "usb"
        || host
            .read(&format!("/sys/block/{}/removable", d.name))
            .is_some_and(|r| r.trim() == "1")
}

/// A mounted filesystem that is not a NAS volume: it lives on a removable/USB disk, or is
/// mounted where desktops mount removable media (`/media`, `/run/media`). The system's own
/// mounts (`/`, `/boot`, `/usr`) never are, even from a USB stick.
pub fn removable_mount(host: &dyn Host, disks: &[Disk], m: &Mount) -> bool {
    let under = |p: &str| m.mountpoint == p || m.mountpoint.starts_with(&format!("{p}/"));
    if m.mountpoint == "/" || under("/boot") || under("/usr") {
        return false;
    }
    if under("/media") || under("/run/media") {
        return true;
    }
    disk_of(host, &m.source)
        .and_then(|n| disks.iter().find(|d| d.name == n))
        .is_some_and(|d| removable_disk(host, d))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::FakeHost;
    use rynas_api_types::Bay;

    #[test]
    fn mdstat() {
        let v = arrays_from(
            include_str!("../tests/fixtures/overview-mdstat.txt"),
            &|_| None,
        );
        let names: Vec<_> = v.iter().map(|a| a.name.as_str()).collect();
        assert_eq!(names, ["md2", "md1", "md0", "md3", "md4"]);
        let md2 = &v[0];
        assert_eq!(md2.level, "raid5");
        // in descriptor order (mdstat lists the newest member first)
        assert_eq!(md2.members, ["sda3", "sdb3", "sdc3", "sdd3"]);
        assert_eq!(md2.size, 11_706_562_560 * 1024);
        assert_eq!(md2.state, "resyncing");
        assert_eq!(md2.sync_pct, Some(8.5));
        assert_eq!(v[1].state, "recovering"); // degraded and rebuilding
        assert_eq!(v[1].sync_pct, Some(41.3));
        assert_eq!(v[2].state, "active");
        assert_eq!(v[2].level, "raid1");
        assert_eq!(v[3].state, "inactive");
        assert_eq!(v[3].members, ["sde1"]);
        assert_eq!(v[4].state, "degraded");
        assert_eq!(v[4].members, ["sdf1", "sdg1"]);
        // sysfs refines a quiet array
        let v = arrays_from(
            include_str!("../tests/fixtures/overview-mdstat.txt"),
            &|md| (md == "md0").then(|| "clean".to_string()),
        );
        assert_eq!(v[2].state, "clean");
    }

    #[test]
    fn mdstat_delayed() {
        let s = "md5 : active raid1 sdb2[1] sda2[0]\n      1048512 blocks [2/2] [UU]\n        resync=DELAYED\n";
        assert_eq!(arrays_from(s, &|_| None)[0].state, "resync-delayed");
    }

    /// The operation shown is the one that runs: a repair is "resync" in mdstat, `sync_action`
    /// says which of the two it is.
    #[test]
    fn the_running_operation_has_its_name() {
        for (word, sysfs, state, action) in [
            ("resync", "resync", "resyncing", "resync"),
            ("resync", "repair", "repairing", "repair"),
            ("check", "check", "checking", "check"),
            ("recovery", "recover", "recovering", "recovery"),
            ("reshape", "reshape", "reshaping", "reshape"),
        ] {
            let mut h = FakeHost::default();
            h.file(
                "/proc/mdstat",
                &format!("md2 : active raid6 sdd1[3] sdc1[2] sdb1[1] sda1[0]\n      7813772288 blocks super 1.2 level 6, 512k chunk, algorithm 2 [4/4] [UUUU]\n      [>....................]  {word} =  2.1% (82051200/3906886144) finish=388.5min speed=164082K/sec\n"),
            );
            h.file("/sys/block/md2/md/sync_action", &format!("{sysfs}\n"));
            let v = arrays(&h);
            assert_eq!((v[0].state.as_str(), v[0].sync_action(), v[0].sync_pct), (state, Some(action), Some(2.1)));
        }
        let waiting = "md5 : active raid1 sdb2[1] sda2[0]\n      1048512 blocks [2/2] [UU]\n        recovery=DELAYED\n";
        assert_eq!(arrays_from(waiting, &|_| None)[0].sync_action(), Some("recovery"));
        let quiet = "md5 : active raid1 sdb2[1] sda2[0]\n      1048512 blocks [2/2] [UU]\n";
        assert_eq!(arrays_from(quiet, &|_| None)[0].sync_action(), None);
    }

    /// A check or a resync on a degraded array (a scheduled scrub, the monthly check) keeps it
    /// "degraded"; only a running rebuild stands in for it.
    #[test]
    fn a_check_does_not_hide_a_missing_disk() {
        let s = "md6 : active raid6 sdm1[3] sdl1[2] sdk1[1]\n      7813772288 blocks super 1.2 level 6, 512k chunk, algorithm 2 [4/3] [_UUU]\n      [>....................]  check =  2.1% (82051200/3906886144) finish=388.5min speed=164082K/sec\n";
        let v = arrays_from(s, &|_| None);
        assert_eq!((v[0].state.as_str(), v[0].status), ("degraded", ArrayStatus::Degraded));
        let delayed = "md1 : active raid1 sdb2[1] sda2[2]\n      2097088 blocks [2/1] [U_]\n        resync=DELAYED\n";
        assert_eq!(arrays_from(delayed, &|_| None)[0].state, "degraded");
    }

    /// The 4+8+8 flexible RAID fixture as the unprivileged overview sees it.
    fn flex_host(mdstat: &str) -> FakeHost {
        let mut h = FakeHost::default();
        h.file("/proc/mdstat", mdstat);
        for md in ["md126", "md127"] {
            h.file(&format!("/sys/block/{md}/holders/dm-0"), "");
        }
        h.file("/sys/block/dm-0/dm/uuid", "LVM-vG2aAabB2bcC3cdD4deE5efF6fgG7g00lV2aAabB2bcC3cdD4deE5efF6fgG7g00\n");
        h.file("/sys/block/dm-0/dm/name", "rynas_vol2-data\n");
        h.links.insert("/dev/md/vol2_t1".into(), "/dev/md126".into());
        h.links.insert("/dev/md/vol2_t2".into(), "/dev/md127".into());
        h
    }

    #[test]
    fn the_health_comes_with_the_state() {
        for (state, status) in [
            ("clean", ArrayStatus::Healthy),
            ("active", ArrayStatus::Healthy),
            ("read-auto", ArrayStatus::Healthy),
            ("degraded", ArrayStatus::Degraded),
            ("inactive", ArrayStatus::Failed),
            ("broken", ArrayStatus::Failed),
            ("readonly", ArrayStatus::Healthy),
            ("read-only", ArrayStatus::Healthy),
            ("resyncing", ArrayStatus::Syncing),
            ("recovery-delayed", ArrayStatus::Syncing),
            ("checking", ArrayStatus::Syncing),
            ("frozen", ArrayStatus::Unknown),
        ] {
            assert_eq!(status_of(state), status, "{state}");
        }
        // a RAID0 that lost a member: no map, no faulty flag, only the kernel's word
        let raid0 = "Personalities : [raid0]\nmd0 : active raid0 sdb1[1] sda1[0]\n      1953260544 blocks super 1.2 512k chunks\n\nunused devices: <none>\n";
        let v = arrays_from(raid0, &|_| Some("broken".into()));
        assert_eq!((v[0].state.as_str(), v[0].status), ("broken", ArrayStatus::Failed));
        // what an older interface gets from a newer server: unknown, never an error
        let a: RaidArray = serde_json::from_str(r#"{"name":"md2","level":"raid1","size":0,"members":[],"state":"x","sync_pct":null,"status":"some_new_status"}"#).unwrap();
        assert_eq!(a.status, ArrayStatus::Unknown);
    }

    #[test]
    fn flexible_raid_is_one_entry() {
        let v = arrays(&flex_host(include_str!("../tests/fixtures/proc-mdstat-flex.txt")));
        assert_eq!(v.len(), 1, "{v:?}");
        let a = &v[0];
        assert_eq!((a.name.as_str(), a.level.as_str()), ("vol2", "flex1"));
        assert!(a.is_flexible() && !a.is_btrfs());
        assert_eq!(a.members, ["sda", "sdb", "sdc"]);
        assert_eq!(a.state, "active");
        assert_eq!(a.size, (7_813_509_120 + 3_906_877_440) * 1024);
        assert_eq!(a.tiers.iter().map(|t| t.name.as_str()).collect::<Vec<_>>(), ["md126", "md127"]);
        assert_eq!(a.tiers[1].members, ["sdb2", "sdc2"]);

        // a lost disk: one entry, degraded (one alert in the interface, not one per tier)
        let v = arrays(&flex_host(include_str!("../tests/fixtures/proc-mdstat-flex-degraded.txt")));
        assert_eq!(v.len(), 1);
        assert_eq!(v[0].state, "degraded");
        assert_eq!(v[0].members, ["sda", "sdc"]);

        // a tier rebuilding while another waits: the worst state, the running progress
        let stats = parse_mdstat(include_str!("../tests/fixtures/proc-mdstat-flex.txt"));
        let mut tiers = arrays_of(&stats, &|_| None);
        tiers[0].state = "recovering".into();
        tiers[0].sync_pct = Some(12.5);
        tiers[1].state = "recovery-delayed".into();
        let holder = |_: &str| Some(("dm-0".to_string(), "rynas_vol2-data".to_string()));
        let v = group_flexible(&stats, tiers, &holder, &|_| None);
        assert_eq!((v[0].state.as_str(), v[0].sync_pct), ("recovering", Some(12.5)));
        // ordered by offset is not known here: without tier names, by kernel name
        assert_eq!(v[0].tiers[0].name, "md126");
    }

    #[test]
    fn other_arrays_are_not_grouped() {
        let s = include_str!("../tests/fixtures/overview-mdstat.txt");
        let stats = parse_mdstat(s);
        let plain = arrays_of(&stats, &|_| None);
        // no holder at all
        assert_eq!(group_flexible(&stats, plain.clone(), &|_| None, &|_| None), plain);
        // one array under a classic LVM volume, without tier names: unchanged
        let holder = |md: &str| (md == "md0").then(|| ("dm-3".to_string(), "vg0-root".to_string()));
        assert_eq!(group_flexible(&stats, plain.clone(), &holder, &|_| None), plain);
        assert_eq!(part_disk("nvme0n1p2"), "nvme0n1");
        assert_eq!(part_disk("sdab12"), "sdab");
        assert_eq!(part_disk("mmcblk0p1"), "mmcblk0");
        assert_eq!(tier_number("vol2_t3"), Some(("vol2", 3)));
        assert_eq!(tier_number("vol2"), None);
    }

    #[test]
    fn mountinfo() {
        let all = parse_mountinfo(include_str!("../tests/fixtures/overview-mountinfo.txt"));
        assert_eq!(all[0].mountpoint, "/");
        let fs = select_filesystems(all);
        let mps: Vec<_> = fs.iter().map(|m| m.mountpoint.as_str()).collect();
        assert_eq!(
            mps,
            [
                "/",
                "/boot/efi",
                "/mnt/backup",
                "/mnt/nas share",
                "/volume1"
            ]
        );
        let vol = fs.iter().find(|m| m.mountpoint == "/volume1").unwrap();
        assert_eq!(vol.source, "/dev/md2");
        assert_eq!(vol.fstype, "btrfs");
        assert_eq!(fs[0].root, "/@");
    }

    #[test]
    fn transports() {
        let ata = "/sys/devices/pci0000:00/0000:00:12.0/ata1/host0/target0:0:0/0:0:0:0/block/sda";
        let usb = "/sys/devices/pci0000:00/0000:00:15.0/usb2/2-1/2-1:1.0/host6/target6:0:0/6:0:0:0/block/sdf";
        let nvme = "/sys/devices/pci0000:00/0000:00:01.3/0000:01:00.0/nvme/nvme0/nvme0n1";
        let virt = "/sys/devices/pci0000:00/0000:00:05.0/virtio2/block/vda";
        assert_eq!(transport(ata, "sda", None), "sata");
        assert_eq!(transport(usb, "sdf", Some("usb")), "usb");
        assert_eq!(transport(nvme, "nvme0n1", None), "nvme");
        assert_eq!(transport(virt, "vda", None), "virtio");
        assert_eq!(
            transport("/sys/devices/x/block/sdz", "sdz", Some("scsi")),
            "scsi"
        );
        assert_eq!(
            transport("/sys/devices/x/block/sdz", "sdz", None),
            "unknown"
        );
    }

    #[test]
    fn udev() {
        let db = "S:disk/by-id/ata-WDC\nE:ID_BUS=ata\nE:ID_SERIAL=WDC_WD40EFRX_WD-ABC123\nE:ID_SERIAL_SHORT=WD-ABC123\n";
        assert_eq!(udev_prop(db, "ID_SERIAL_SHORT"), Some("WD-ABC123"));
        assert_eq!(udev_prop(db, "ID_SERIAL"), Some("WDC_WD40EFRX_WD-ABC123"));
        assert_eq!(udev_prop(db, "ID_BUS"), Some("ata"));
        assert_eq!(udev_prop(db, "ID_MODEL"), None);
    }

    #[test]
    fn power() {
        let mut h = HardwareStatus {
            bays: vec![
                Bay {
                    number: 4,
                    device: Some("sdc".into()),
                    asleep: true,
                    ..Default::default()
                },
                Bay {
                    number: 1,
                    device: Some("sda".into()),
                    asleep: false,
                    ..Default::default()
                },
            ],
            age_s: Some(5),
            ..Default::default()
        };
        let sdc = hw_disk(Some(&h), "sdc");
        assert_eq!(sdc.bay, Some(4));
        assert_eq!(power_state(sdc.asleep, false), PowerState::Standby);
        assert_eq!(
            power_state(hw_disk(Some(&h), "sda").asleep, false),
            PowerState::Active
        );
        assert_eq!(
            power_state(hw_disk(Some(&h), "nvme0n1").asleep, false),
            PowerState::Unknown
        );
        assert_eq!(power_state(None, true), PowerState::Active);
        assert_eq!(hw_disk(Some(&h), "nvme0n1").m2, None);
        h.m2 = vec![
            rynas_api_types::M2Slot {
                number: Some(2),
                present: true,
                device: Some("nvme0n1".into()),
                celsius: None,
            },
            rynas_api_types::M2Slot {
                number: None,
                present: true,
                device: Some("nvme1n1".into()),
                celsius: None,
            },
        ];
        assert_eq!(hw_disk(Some(&h), "nvme0n1").m2, Some(M2Ref { number: Some(2) }));
        assert_eq!(hw_disk(Some(&h), "nvme1n1").m2, Some(M2Ref { number: None }));
        assert_eq!(hw_disk(Some(&h), "sdc").m2, None);
        h.age_s = Some(3600); // stale daemon: do not trust it
        assert_eq!(
            power_state(hw_disk(Some(&h), "sdc").asleep, false),
            PowerState::Unknown
        );
        // the wire words stay those of the former string field
        assert_eq!(
            serde_json::to_value(PowerState::Standby).unwrap(),
            "standby"
        );
    }

    #[test]
    fn disks_from_sysfs() {
        let mut h = FakeHost::default();
        h.file("/sys/block/sda/size", "7814037168\n")
            .file("/sys/block/sda/dev", "8:0\n")
            .file("/sys/block/sda/queue/rotational", "1\n")
            .file("/sys/block/sda/device/model", "WDC WD40EFPX\n")
            .file(
                "/run/udev/data/b8:0",
                "E:ID_BUS=ata\nE:ID_SERIAL_SHORT=WD-1\n",
            )
            .file("/sys/block/sdb/size", "0\n")
            .file("/sys/block/loop0/size", "100\n")
            .file("/sys/block/md0/size", "100\n");
        h.links.insert(
            "/sys/block/sda".into(),
            "/sys/devices/pci0000:00/ata1/host0/block/sda".into(),
        );
        let v = disks(&h, None, &|d| d == "sda");
        assert_eq!(v.len(), 1, "{v:?}");
        let d = &v[0];
        assert_eq!(
            (
                d.name.as_str(),
                d.size,
                d.transport.as_str(),
                d.serial.as_str()
            ),
            ("sda", 7814037168 * 512, "sata", "WD-1")
        );
        assert!(d.rotational);
        assert_eq!(d.power_state, PowerState::Active);
        assert_eq!(d.model, "WDC WD40EFPX");
    }

    /// A mounted btrfs in fake sysfs: `profiles` under allocation/data, `devs` present,
    /// `devinfo` (devid, missing) known to the kernel.
    fn btrfs_fs(
        h: &mut FakeHost,
        uuid: &str,
        label: &str,
        profiles: &[&str],
        devs: &[&str],
        devinfo: &[(u32, &str)],
    ) {
        let dir = format!("/sys/fs/btrfs/{uuid}");
        h.file(&format!("{dir}/label"), &format!("{label}\n"));
        for p in profiles {
            h.file(&format!("{dir}/allocation/data/{p}/total_bytes"), "1\n");
        }
        for d in devs {
            h.links.insert(
                format!("{dir}/devices/{d}"),
                format!("/sys/devices/pci0000:00/ata1/block/x/{d}"),
            );
            h.file(&format!("/sys/class/block/{d}/size"), "1953525168\n");
        }
        for (id, missing) in devinfo {
            h.file(&format!("{dir}/devinfo/{id}/missing"), missing);
        }
    }

    #[test]
    fn btrfs_raid_from_sysfs() {
        let mut h = FakeHost::default();
        h.file("/sys/fs/btrfs/features/raid1c34", "0\n");
        btrfs_fs(
            &mut h,
            "11111111-aaaa",
            "root",
            &["raid1"],
            &["sdb2", "sda2"],
            &[(1, "0\n"), (2, "0\n")],
        );
        // a single-device filesystem is not an array
        btrfs_fs(&mut h, "22222222-bbbb", "usb", &["single"], &["sdd1"], &[(1, "0\n")]);
        // a degraded raid1c3 without label: one device missing
        btrfs_fs(
            &mut h,
            "33333333-cccc",
            "",
            &["single", "raid1c3"],
            &["sde", "sdf"],
            &[(1, "0\n"), (2, "0\n"), (3, "1\n")],
        );
        // older kernel, no `missing` file: fewer devices present than known
        btrfs_fs(&mut h, "44444444-dddd", "old", &["raid10"], &["sdg", "sdh", "sdi"], &[]);
        for id in 1..=4 {
            h.file(&format!("/sys/fs/btrfs/44444444-dddd/devinfo/{id}/fsid"), "x\n");
        }
        let v = btrfs_arrays(&h);
        let got: Vec<_> = v
            .iter()
            .map(|a| (a.name.as_str(), a.level.as_str(), a.state.as_str()))
            .collect();
        assert_eq!(
            got,
            [
                ("root", "btrfs raid1", "clean"),
                ("33333333", "btrfs raid1c3", "degraded"),
                ("old", "btrfs raid10", "degraded"),
            ]
        );
        let root = &v[0];
        assert_eq!(root.members, ["sda2", "sdb2"]);
        // two copies of every block: the size of one device
        assert_eq!(root.size, 1953525168 * 512);
        assert_eq!(root.sync_pct, None);
        assert!(root.is_btrfs());
        // md arrays first, then btrfs
        h.file(
            "/proc/mdstat",
            "md0 : active raid1 sdb1[1] sda1[0]\n      1048512 blocks [2/2] [UU]\n",
        );
        let all = arrays(&h);
        assert_eq!(all[0].name, "md0");
        assert!(!all[0].is_btrfs());
        assert_eq!(all.len(), 4);
        assert_eq!(btrfs_usable("raid5", &[4, 4, 4]), 8);
        assert_eq!(btrfs_usable("raid6", &[4, 4, 4, 4]), 8);
        assert_eq!(btrfs_usable("raid1c3", &[3, 3, 3]), 3);
    }

    /// A configured volume whose members udev holds back (`ID_BTRFS_READY=0`) and that is not
    /// mounted is a failed array; a mounted one, one fstab does not mount at `/<label>`, or a
    /// complete one is not.
    #[test]
    fn btrfs_volume_waiting_for_a_device() {
        let mut h = FakeHost::default();
        let member = |h: &mut FakeHost, name: &str, majmin: &str, uuid: &str, label: &str, ready: &str| {
            h.file(&format!("/sys/class/block/{name}/dev"), &format!("{majmin}\n"));
            h.file(
                &format!("/run/udev/data/b{majmin}"),
                &format!("E:ID_FS_TYPE=btrfs\nE:ID_FS_UUID={uuid}\nE:ID_FS_LABEL={label}\nE:ID_BTRFS_READY={ready}\n"),
            );
        };
        h.file(
            "/etc/fstab",
            "UUID=AAAA1111-0000-0000-0000-000000000000 /photos btrfs noatime,nofail 0 0\nLABEL=media /media2 btrfs nofail 0 0\nUUID=cccc3333-0000-0000-0000-000000000000 /mnt/x btrfs nofail 0 0\n",
        );
        member(&mut h, "sdb1", "8:17", "aaaa1111-0000-0000-0000-000000000000", "photos", "0");
        member(&mut h, "sdc1", "8:33", "aaaa1111-0000-0000-0000-000000000000", "photos", "0");
        // by label; mounted meanwhile
        member(&mut h, "sdd1", "8:49", "bbbb2222-0000-0000-0000-000000000000", "media", "0");
        h.file("/sys/fs/btrfs/bbbb2222-0000-0000-0000-000000000000/label", "media\n");
        // not a volume mount point
        member(&mut h, "sde1", "8:65", "cccc3333-0000-0000-0000-000000000000", "x", "0");
        // complete
        member(&mut h, "sdf1", "8:81", "dddd4444-0000-0000-0000-000000000000", "ok", "1");
        let v = btrfs_waiting(&h);
        assert_eq!(v.len(), 1, "{v:?}");
        assert_eq!(v[0].name, "photos");
        assert_eq!(v[0].level, "btrfs");
        assert_eq!(v[0].state, "inactive");
        assert_eq!(v[0].members, ["sdb1", "sdc1"]);
        // the dashboard's array list carries it
        assert!(arrays(&h).iter().any(|a| a.name == "photos" && a.state == "inactive"));
        // no fstab: nothing
        h.files.remove("/etc/fstab");
        assert!(btrfs_waiting(&h).is_empty());
    }

    #[test]
    fn removable_filesystems() {
        let mut h = FakeHost::default();
        h.links.insert(
            "/sys/class/block/sdd1".into(),
            "/sys/devices/pci0000:00/usb2/2-1/host6/block/sdd/sdd1".into(),
        );
        h.links.insert(
            "/sys/class/block/sda2".into(),
            "/sys/devices/pci0000:00/ata1/host0/block/sda/sda2".into(),
        );
        h.links.insert(
            "/sys/class/block/sdc1".into(),
            "/sys/devices/pci0000:00/ata3/host2/block/sdc/sdc1".into(),
        );
        h.file("/sys/block/sdc/removable", "1\n");
        let disk = |name: &str, transport: &str| Disk {
            name: name.into(),
            transport: transport.into(),
            ..Default::default()
        };
        let disks = [
            disk("sda", "sata"),
            disk("sdc", "sata"),
            disk("sdd", "usb"),
        ];
        let mount = |mp: &str, src: &str| Mount {
            mountpoint: mp.into(),
            source: src.into(),
            ..Default::default()
        };
        assert_eq!(disk_of(&h, "/dev/sdd1").as_deref(), Some("sdd"));
        assert_eq!(disk_of(&h, "/dev/sdd").as_deref(), Some("sdd"));
        assert_eq!(disk_of(&h, "/dev/mapper/x"), None);
        assert_eq!(disk_of(&h, "server:/export"), None);
        let r = |mp: &str, src: &str| removable_mount(&h, &disks, &mount(mp, src));
        // NTFS on a USB disk, wherever it is mounted
        assert!(r("/media/Elements", "/dev/sdd1"));
        assert!(r("/mnt/usb", "/dev/sdd1"));
        // a disk the kernel calls removable
        assert!(r("/mnt/card", "/dev/sdc1"));
        // under /media even from an unknown source
        assert!(r("/run/media/alice/stick", "/dev/sdz1"));
        assert!(!r("/srv/data", "/dev/sda2"));
        // the system is never removable, even from a USB stick
        assert!(!r("/", "/dev/sdd1"));
        assert!(!r("/boot/efi", "/dev/sdd1"));
        assert!(!r("/volume1", "/dev/md2"));
    }

    #[test]
    fn physical_disk_names() {
        for n in [
            "sda", "sdab", "vda", "xvdb", "nvme0n1", "nvme10n2", "mmcblk0",
        ] {
            assert!(is_physical_disk(n), "{n}");
        }
        for n in [
            "sda1",
            "nvme0n1p1",
            "md0",
            "dm-0",
            "loop0",
            "zram0",
            "sr0",
            "mmcblk0p1",
        ] {
            assert!(!is_physical_disk(n), "{n}");
        }
    }
}
