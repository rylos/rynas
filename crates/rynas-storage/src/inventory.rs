//! Pure assembly of the API views from parsed pieces: disk summaries, btrfs filesystems and
//! the per-volume tree.

use std::collections::{HashMap, HashSet};

use rynas_api_types::storage::{
    ArrayHealth, BtrfsDevice, BtrfsDeviceErrors, BtrfsFilesystem, DiskContent, DiskKind, DiskSummary, DiskUse,
    FlexPending, HealthVerdict, NodeKind, Partition, PowerState, QuotaMode, ScrubStatus, StorageTree, Subvolume,
    TreeNode, VolumeTree,
};

use crate::Inventory;
use crate::btrfs::{ShowFs, Usage, compression, total_errors};
use crate::lsblk::{BlockDev, BlockGraph};
use crate::mounts::Mount;
use crate::health_ack::{DiskAcks, DriveId, apply as apply_acks};
use crate::smart::{SmartData, known_smr, verdict, verdict_of};

pub fn disk_kind(d: &BlockDev) -> DiskKind {
    if d.kname.starts_with("nvme") || d.transport.as_deref() == Some("nvme") {
        DiskKind::Nvme
    } else if d.rotational {
        DiskKind::Hdd
    } else {
        DiskKind::Ssd
    }
}

/// What a disk is used for.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct DiskUsage {
    /// The English entries of `uses`, one each.
    pub used_by: Vec<String>,
    pub uses: Vec<DiskUse>,
    /// Something on it is live: mounted, an assembled array, an open LUKS mapping, swap.
    pub in_use: bool,
    /// The root filesystem lives on it.
    pub system: bool,
}

/// Where a device is mounted. lsblk lists the mountpoints of a multi-device btrfs only on the
/// member the kernel names in mountinfo: the other members (same filesystem UUID) are just as
/// mounted.
fn mountpoints_of(g: &BlockGraph, x: &BlockDev) -> Vec<String> {
    if !x.mountpoints.is_empty() || x.fstype.as_deref() != Some("btrfs") {
        return x.mountpoints.clone();
    }
    let Some(uuid) = x.uuid.as_deref() else {
        return Vec::new();
    };
    let mut v: Vec<String> = g
        .with_fs_uuid(uuid)
        .into_iter()
        .filter(|o| o.fstype.as_deref() == Some("btrfs"))
        .flat_map(|o| o.mountpoints.iter().cloned())
        .collect();
    v.sort();
    v.dedup();
    v
}

pub fn disk_usage(g: &BlockGraph, disk: &str) -> DiskUsage {
    let mut u = DiskUsage::default();
    let Some(d) = g.get(disk) else { return u };
    let mut uses: Vec<DiskUse> = Vec::new();
    let mut push = |x: DiskUse| {
        if !uses.contains(&x) {
            uses.push(x);
        }
    };
    let mut devs: Vec<&BlockDev> = vec![d];
    devs.extend(g.above(disk));
    let mut live = false;
    let mut system = false;
    for x in &devs {
        if x.is_md() && !x.is_disk() {
            push(DiskUse::MdArray { array: x.kname.clone(), level: x.kind.clone() });
            live = true;
        } else if x.kind == "crypt" {
            push(DiskUse::LuksUnlocked { name: x.name.clone() });
            live = true;
        } else if x.fstype.as_deref() == Some("crypto_LUKS")
            && !x
                .children
                .iter()
                .any(|c| g.get(c).is_some_and(|c| c.kind == "crypt"))
        {
            push(DiskUse::LuksLocked);
        } else if x.kind == "lvm" {
            push(DiskUse::Lvm { name: x.name.clone() });
            live = true;
        }
        let mps = mountpoints_of(g, x);
        let mut fs_mps: Vec<&str> = Vec::new();
        for mp in &mps {
            live = true;
            if mp == "[SWAP]" {
                push(DiskUse::Swap);
                continue;
            }
            if mp == "/" || mp == "/usr" || mp == "/boot" || mp == "/boot/efi" {
                system = true;
            }
            fs_mps.push(mp);
        }
        let named = |fs: &str, path: Option<&str>| DiskUse::Filesystem {
            fs: fs.to_string(),
            label: x.label.clone(),
            path: path.map(str::to_string),
        };
        // one entry per filesystem with its main mountpoint ("/" first, else the shortest),
        // not one per btrfs subvolume or bind mount
        if let Some(main) = fs_mps.iter().min_by_key(|m| (**m != "/", m.len(), **m)) {
            push(match x.fstype.as_deref() {
                Some(fs) if fs != "swap" => named(fs, Some(main)),
                _ => DiskUse::Mounted { path: main.to_string() },
            });
        } else if let Some(fs) = &x.fstype
            && mps.is_empty()
            && !matches!(fs.as_str(), "crypto_LUKS" | "linux_raid_member")
        {
            push(named(fs, None));
        }
        if x.fstype.as_deref() == Some("linux_raid_member") && x.children.is_empty() {
            push(DiskUse::MdMember { array: x.label.clone() });
        }
    }
    if uses.is_empty() && !d.children.is_empty() {
        uses.push(DiskUse::Partitions { count: d.children.len() as u32 });
    }
    u.used_by = uses.iter().map(DiskUse::text).collect();
    u.uses = uses;
    u.in_use = live;
    u.system = system;
    u
}

/// The signatures on a disk and its partitions, from lsblk alone (nothing is mounted or
/// read): what a new volume on it erases. Partitions without a signature are listed only
/// when none has one, so a disk with just a partition table still shows something.
pub fn contents(g: &BlockGraph, disk: &str) -> Vec<DiskContent> {
    let Some(d) = g.get(disk) else {
        return Vec::new();
    };
    let parts: Vec<&BlockDev> = d
        .children
        .iter()
        .filter_map(|c| g.get(c))
        .filter(|c| c.kind == "part")
        .collect();
    let of = |x: &BlockDev| DiskContent {
        device: x.kname.clone(),
        fstype: x.fstype.clone().unwrap_or_default(),
        label: x.label.clone().filter(|l| !l.is_empty()),
    };
    let mut v: Vec<DiskContent> = std::iter::once(d)
        .chain(parts.iter().copied())
        .filter(|x| x.fstype.as_deref().is_some_and(|f| !f.is_empty()))
        .map(of)
        .collect();
    if v.is_empty() {
        v = parts.into_iter().map(of).collect();
    }
    v
}

/// What `used_by` says first about a boot flash ([`DiskUse::BootFlash`]).
pub const BOOT_FLASH: &str = "boot flash";

/// Marks a disk as the machine's own boot flash: a system disk, never a candidate for a
/// volume, whatever lsblk says about its mounts or its removable flag.
pub fn mark_boot_flash(s: &mut DiskSummary) {
    s.system = true;
    if !s.usage.contains(&DiskUse::BootFlash) {
        s.usage.insert(0, DiskUse::BootFlash);
    }
    if !s.used_by.iter().any(|u| u == BOOT_FLASH) {
        s.used_by.insert(0, BOOT_FLASH.to_string());
    }
}

/// `(vendor, product)` is one of `ids` (sysfs and udev write them in lower case; compared
/// without case anyway).
pub fn usb_id_matches(ids: &[(String, String)], vendor: &str, product: &str) -> bool {
    ids.iter().any(|(v, p)| {
        v.eq_ignore_ascii_case(vendor.trim()) && p.eq_ignore_ascii_case(product.trim())
    })
}

pub fn partitions(g: &BlockGraph, disk: &str) -> Vec<Partition> {
    let Some(d) = g.get(disk) else {
        return Vec::new();
    };
    d.children
        .iter()
        .filter_map(|c| g.get(c))
        .filter(|c| c.kind == "part")
        .map(|c| Partition {
            name: c.kname.clone(),
            size: c.size,
            fstype: c.fstype.clone(),
            label: c.label.clone().or_else(|| c.partlabel.clone()),
            uuid: c.uuid.clone(),
            mountpoints: c.mountpoints.clone(),
            holders: c
                .children
                .iter()
                .filter_map(|h| g.get(h))
                .map(|h| h.name.clone())
                .collect(),
        })
        .collect()
}

/// SMART as cached by the service, with its time.
#[derive(Debug, Clone, PartialEq)]
pub struct SmartEntry {
    pub data: SmartData,
    pub serial: String,
}

/// The summary of a disk. `acks` are the SMART reasons this drive has marked as seen
/// ([`crate::health_ack`]): applied here and only here, so every view (disks, tree, plans,
/// notifications) gets the same effective verdict.
pub fn summary(
    d: &BlockDev,
    g: &BlockGraph,
    smart: Option<&SmartEntry>,
    acks: Option<&DiskAcks>,
    power: PowerState,
    now_ms: u64,
    zoned: bool,
) -> DiskSummary {
    let kind = disk_kind(d);
    let model = d.model.clone().unwrap_or_default();
    let usage = disk_usage(g, &d.kname);
    let mut s = DiskSummary {
        name: d.kname.clone(),
        path: d.path.clone(),
        serial: d.serial.clone().unwrap_or_default(),
        wwn: d.wwn.clone(),
        firmware: d.firmware.clone(),
        size: d.size,
        kind,
        rotational: d.rotational,
        transport: d.transport.clone().unwrap_or_else(|| "unknown".into()),
        bay: None,
        power_state: power,
        smr: zoned || known_smr(&model),
        removable: d.removable || d.hotplug,
        used_by: usage.used_by,
        usage: usage.uses,
        in_use: usage.in_use,
        system: usage.system,
        contents: contents(g, &d.kname),
        model,
        ..Default::default()
    };
    if let Some(e) = smart {
        let i = &e.data.info;
        let (_, mut reasons) = verdict(i, kind);
        let id = DriveId {
            serial: &s.serial,
            model: &s.model,
            wwn: s.wwn.as_deref(),
        };
        apply_acks(&mut reasons, acks.filter(|a| a.matches(id)));
        s.health = verdict_of(&reasons);
        s.health_reasons = reasons;
        s.temperature_c = i.temperature_c;
        s.power_on_hours = i.power_on_hours;
        s.rotation_rpm = e.data.rotation_rpm;
        s.smart_age_s = Some(now_ms.saturating_sub(i.read_ms) / 1000);
        if s.firmware.is_none() {
            s.firmware = e.data.firmware.clone();
        }
    }
    s
}

/// Pieces gathered for one btrfs filesystem.
#[derive(Debug, Clone, Default)]
pub struct FsParts<'a> {
    pub show: Option<&'a ShowFs>,
    pub usage: Option<&'a Usage>,
    pub stats: Option<&'a HashMap<String, BtrfsDeviceErrors>>,
    pub subvolumes: Vec<Subvolume>,
    pub readonly: HashSet<u64>,
    pub scrub: Option<ScrubStatus>,
    pub quota: QuotaMode,
}

/// Mounts of one filesystem, the main one first: the top level (subvolid 5), else the
/// shortest path.
pub fn fs_mounts<'a>(mounts: &'a [Mount], sources: &[String]) -> Vec<&'a Mount> {
    let mut v: Vec<&Mount> = mounts
        .iter()
        .filter(|m| m.fstype == "btrfs" && sources.iter().any(|s| s == &m.source))
        .collect();
    v.sort_by_key(|m| (m.subvolid() != Some(5), m.mountpoint.len()));
    v
}

pub fn build_filesystem(
    uuid: &str,
    label: Option<String>,
    sources: &[String],
    mounts: &[Mount],
    parts: FsParts<'_>,
    now_ms: u64,
) -> BtrfsFilesystem {
    let ms = fs_mounts(mounts, sources);
    let main = ms.first().copied();
    let options = main.map(|m| m.options.clone()).unwrap_or_default();
    let mut f = BtrfsFilesystem {
        uuid: uuid.to_string(),
        label: label.or_else(|| parts.show.and_then(|s| s.label.clone())),
        mountpoint: main.map(|m| m.mountpoint.clone()),
        mountpoints: ms.iter().map(|m| m.mountpoint.clone()).collect(),
        compression: compression(&options),
        mount_options: options,
        quota: parts.quota,
        scrub: parts.scrub,
        read_ms: now_ms,
        ..Default::default()
    };
    if let Some(sh) = parts.show {
        for d in &sh.devices {
            f.devices.push(BtrfsDevice {
                devid: d.devid,
                path: d.path.clone(),
                size: d.size,
                used: d.used,
                missing: d.missing,
                errors: parts
                    .stats
                    .and_then(|s| s.get(&d.path))
                    .cloned()
                    .unwrap_or_default(),
            });
        }
        f.used = sh.used;
        f.device_size = sh.devices.iter().map(|d| d.size).sum();
    }
    if let Some(u) = parts.usage {
        f.device_size = u.device_size;
        f.used = u.used;
        f.free_estimated = u.free_estimated;
        f.free_min = u.free_min;
        f.data_ratio = u.data_ratio;
        f.metadata_ratio = u.metadata_ratio;
        f.profiles = u.profiles.clone();
    }
    // subvolume → mountpoint (subvolid=N mounts)
    let by_id: HashMap<u64, &str> = ms
        .iter()
        .filter_map(|m| Some((m.subvolid()?, m.mountpoint.as_str())))
        .collect();
    f.subvolumes = parts
        .subvolumes
        .into_iter()
        .map(|mut s| {
            s.readonly = parts.readonly.contains(&s.id);
            s.mountpoint = by_id.get(&s.id).map(|m| m.to_string());
            s
        })
        .collect();
    f
}

fn node_kind(d: &BlockDev) -> NodeKind {
    match d.kind.as_str() {
        "disk" => NodeKind::Disk,
        "part" => NodeKind::Partition,
        "crypt" => NodeKind::Crypt,
        "lvm" => NodeKind::Lvm,
        _ if d.is_md() => NodeKind::Md,
        _ => NodeKind::Other,
    }
}

fn array_verdict(h: ArrayHealth) -> HealthVerdict {
    match h {
        ArrayHealth::Healthy => HealthVerdict::Healthy,
        ArrayHealth::Degraded => HealthVerdict::Warning,
        ArrayHealth::Failed | ArrayHealth::Inactive => HealthVerdict::Failing,
        ArrayHealth::Unknown => HealthVerdict::Unknown,
    }
}

fn worst(a: HealthVerdict, b: HealthVerdict) -> HealthVerdict {
    a.max(b)
}

/// A flexible RAID's volume is as healthy as its worst tier, also a tier the layers below the
/// filesystem do not reach (a degraded tier array the device graph lost track of).
fn flex_health(v: &mut VolumeTree) {
    if let Some(f) = &v.flexible {
        v.health = worst(v.health, array_verdict(f.health()));
    }
}

/// The node for a block device and everything below it.
fn layer(inv: &Inventory, kname: &str, depth: usize) -> Option<TreeNode> {
    let d = inv.graph.get(kname)?;
    let mut n = TreeNode {
        kind: node_kind(d),
        name: d.name.clone(),
        size: d.size,
        ..Default::default()
    };
    match n.kind {
        NodeKind::Disk => {
            if let Some(s) = inv.disks.iter().find(|s| s.name == d.kname) {
                n.health = s.health;
                n.state = Some(format!("{:?}", s.power_state).to_lowercase());
                n.detail = Some(s.model.clone());
            }
        }
        NodeKind::Md => {
            if let Some(a) = inv.arrays.iter().find(|a| a.name == d.kname) {
                n.health = array_verdict(a.health);
                n.state = Some(a.state.clone());
                let active = a.members.len();
                n.detail = Some(format!(
                    "{}, {} disk{}{}",
                    a.level,
                    active,
                    if active == 1 { "" } else { "s" },
                    a.sync
                        .as_ref()
                        .and_then(|s| s.pct.map(|p| format!(", {} {p:.1}%", s.action)))
                        .unwrap_or_default()
                ));
            }
        }
        NodeKind::Lvm => {
            n.state = Some("active".into());
            n.detail = Some(match inv.flex.iter().find(|l| l.lv_device == d.kname) {
                Some(l) => format!(
                    "{}, {} tier{}",
                    l.level().map(crate::plan::level_name).unwrap_or("lvm"),
                    l.tiers.len(),
                    if l.tiers.len() == 1 { "" } else { "s" }
                ),
                None => "LVM".into(),
            });
        }
        NodeKind::Crypt => {
            n.state = Some("unlocked".into());
            n.detail = Some("LUKS".into());
            n.health = HealthVerdict::Healthy;
        }
        NodeKind::Partition => {
            n.detail = d.partlabel.clone().or_else(|| d.fstype.clone());
            n.health = HealthVerdict::Healthy;
        }
        _ => {}
    }
    if depth < 8 {
        for p in &d.parents {
            if let Some(c) = layer(inv, p, depth + 1) {
                n.health = worst(n.health, c.health);
                n.children.push(c);
            }
        }
    }
    Some(n)
}

/// What one device makes of its btrfs volume: missing, or with error counters above zero, a
/// warning. btrfs keeps the counters on disk for ever (`btrfs device stats`); they only go
/// back to zero when an administrator resets them (`btrfs device stats -z`), so zero means
/// "nothing new since the last reset". A later clean scrub does not clear the warning by
/// itself: it proves the data good again, not the device (a cable or a disk that failed a
/// write fails again), and the counters are the only trace of it. The reset is the
/// acknowledgement, as "Mark as seen" is for SMART, which cannot reset its counters.
pub fn device_verdict(dev: &BtrfsDevice) -> HealthVerdict {
    if dev.missing || total_errors(&dev.errors) > 0 {
        HealthVerdict::Warning
    } else {
        HealthVerdict::Healthy
    }
}

/// The flexible RAID under a filesystem device: its logical volume is the device itself or
/// lies below it (through LUKS).
fn flex_under<'a>(
    inv: &'a Inventory,
    kname: &str,
) -> Option<&'a rynas_api_types::storage::FlexLayout> {
    let mut stack = vec![(kname.to_string(), 0)];
    while let Some((k, depth)) = stack.pop() {
        if let Some(l) = inv.flex.iter().find(|l| l.lv_device == k) {
            return Some(l);
        }
        if depth < 3
            && let Some(d) = inv.graph.get(&k)
        {
            stack.extend(d.parents.iter().map(|p| (p.clone(), depth + 1)));
        }
    }
    None
}

/// What the last growth of a volume left to do: in the layout of a flexible RAID, else what a
/// classic volume shows ([`crate::plan::classic_pending`]).
fn pending(inv: &Inventory, v: &VolumeTree) -> Vec<FlexPending> {
    match (&v.flexible, &v.label) {
        (Some(f), _) => f.pending.clone(),
        (None, Some(label)) => crate::plan::classic_pending(inv, label),
        (None, None) => Vec::new(),
    }
}

pub fn tree(inv: &Inventory) -> StorageTree {
    let mut t = StorageTree::default();
    let mut covered: HashSet<String> = HashSet::new();
    for f in &inv.filesystems {
        let mut v = VolumeTree {
            id: f.uuid.clone(),
            label: f.label.clone(),
            fstype: "btrfs".into(),
            mountpoint: f.mountpoint.clone(),
            size: f.usable_size(),
            used: f.logical_used(),
            health: HealthVerdict::Healthy,
            ..Default::default()
        };
        // devices missing: degraded while mounted, failed while it cannot be mounted
        match &f.repair {
            Some(r) if !r.mounted => v.health = HealthVerdict::Failing,
            Some(r) if r.degraded() || r.scrub_needed => v.health = HealthVerdict::Warning,
            _ => {}
        }
        for dev in &f.devices {
            v.health = worst(v.health, device_verdict(dev));
            if let Some(b) = inv.graph.find(&dev.path) {
                covered.insert(b.kname.clone());
                if v.flexible.is_none() {
                    v.flexible = flex_under(inv, &b.kname).cloned();
                }
                if let Some(n) = layer(inv, &b.kname, 0) {
                    v.health = worst(v.health, n.health);
                    v.layers.push(n);
                }
            }
        }
        v.encrypted = v.layers.iter().any(|l| l.kind == NodeKind::Crypt);
        flex_health(&mut v);
        v.pending = pending(inv, &v);
        v.subvolumes = f
            .subvolumes
            .iter()
            .map(|s| TreeNode {
                kind: NodeKind::Subvolume,
                name: s.path.clone(),
                state: s.readonly.then(|| "read-only".to_string()),
                detail: s.mountpoint.clone(),
                health: HealthVerdict::Healthy,
                ..Default::default()
            })
            .collect();
        t.volumes.push(v);
    }
    // other filesystems (ext4/xfs volumes, a btrfs not mounted on an array or LUKS)
    for d in inv.graph.devs.values() {
        let Some(fs) = d.fstype.as_deref() else {
            continue;
        };
        if covered.contains(&d.kname) || !matches!(fs, "btrfs" | "ext4" | "xfs") {
            continue;
        }
        if inv
            .filesystems
            .iter()
            .any(|f| d.uuid.as_deref() == Some(f.uuid.as_str()))
        {
            continue;
        }
        // not mounted, right on a disk or a partition (no array, LVM or LUKS assembled under
        // it): not a volume but what a free drive still holds. The drive lists it ("Holds btrfs
        // “data”") and Create volume offers the drive; its usage is unknown, so it is never
        // shown as a volume with 0 bytes used. A filesystem rynas recorded stays a volume.
        let recorded = inv.records.as_ref().is_some_and(|r| {
            r.iter().any(|r| d.uuid.as_deref().is_some_and(|u| u.eq_ignore_ascii_case(&r.fs_uuid)))
        });
        if mountpoints_of(&inv.graph, d).is_empty()
            && matches!(node_kind(d), NodeKind::Disk | NodeKind::Partition)
            && !recorded
        {
            continue;
        }
        let mut v = VolumeTree {
            id: d.uuid.clone().unwrap_or_else(|| d.kname.clone()),
            label: d.label.clone(),
            fstype: fs.to_string(),
            mountpoint: d.mountpoints.first().cloned(),
            size: d.size,
            health: HealthVerdict::Healthy,
            flexible: flex_under(inv, &d.kname).cloned(),
            ..Default::default()
        };
        if let Some(n) = layer(inv, &d.kname, 0) {
            v.health = worst(v.health, n.health);
            v.layers.push(n);
        }
        v.encrypted = v.layers.iter().any(|l| l.kind == NodeKind::Crypt);
        flex_health(&mut v);
        v.pending = pending(inv, &v);
        t.volumes.push(v);
    }
    for c in crate::luks::containers(&inv.graph) {
        if c.mapping.is_none()
            && let Some(mut n) = layer(inv, &c.device, 0)
        {
            n.state = Some("locked".into());
            n.detail = Some(format!("LUKS{}", c.version.unwrap_or_default()));
            t.locked.push(TreeNode {
                kind: NodeKind::Crypt,
                name: c.uuid.unwrap_or(c.device),
                size: n.size,
                state: Some("locked".into()),
                detail: n.detail.clone(),
                health: n.health,
                children: vec![n],
            });
        }
    }
    t.unused_disks = inv
        .disks
        .iter()
        .filter(|d| d.used_by.is_empty())
        .map(|d| d.name.clone())
        .collect();
    t
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests_support::nas_inventory;

    #[test]
    fn usage_of_disks() {
        let inv = nas_inventory();
        let g = &inv.graph;
        let sda = disk_usage(g, "sda");
        assert!(sda.in_use && !sda.system);
        assert!(
            sda.used_by.contains(&"md2 (raid5)".to_string()),
            "{:?}",
            sda.used_by
        );
        assert!(
            sda.used_by
                .contains(&"LUKS rynas-vol1 (unlocked)".to_string())
        );
        assert!(
            sda.used_by
                .contains(&"btrfs “vol1” on /vol1".to_string()),
            "{:?}",
            sda.used_by
        );
        let nvme = disk_usage(g, "nvme0n1");
        assert!(nvme.system);
        let sdd = disk_usage(g, "sdd");
        assert_eq!(sdd, DiskUsage::default());
        let sde = disk_usage(g, "sde");
        assert!(!sde.in_use);
        assert_eq!(sde.used_by, ["LUKS (locked)"]);
        assert_eq!(sde.uses, [DiskUse::LuksLocked]);
        // the structured entries, one per English entry, in the same order
        assert!(sda.uses.contains(&DiskUse::MdArray { array: "md2".into(), level: "raid5".into() }));
        assert!(sda.uses.contains(&DiskUse::LuksUnlocked { name: "rynas-vol1".into() }));
        assert!(sda.uses.contains(&DiskUse::Filesystem {
            fs: "btrfs".into(),
            label: Some("vol1".into()),
            path: Some("/vol1".into()),
        }));
        assert_eq!(sda.used_by, sda.uses.iter().map(DiskUse::text).collect::<Vec<_>>());
    }

    /// Every kind of use reads in English as `used_by` always said it.
    #[test]
    fn disk_use_texts() {
        let cases = [
            (DiskUse::BootFlash, "boot flash"),
            (DiskUse::Swap, "swap"),
            (DiskUse::MdArray { array: "md2".into(), level: "raid5".into() }, "md2 (raid5)"),
            (DiskUse::MdMember { array: Some("nas:2".into()) }, "md member of nas:2 (not assembled)"),
            (DiskUse::MdMember { array: None }, "md member of an array (not assembled)"),
            (DiskUse::LuksLocked, "LUKS (locked)"),
            (DiskUse::LuksUnlocked { name: "rynas-vol1".into() }, "LUKS rynas-vol1 (unlocked)"),
            (DiskUse::Lvm { name: "vg-data".into() }, "LVM vg-data"),
            (DiskUse::Filesystem { fs: "vfat".into(), label: Some("EFI".into()), path: Some("/boot/efi".into()) }, "vfat “EFI” on /boot/efi"),
            (DiskUse::Filesystem { fs: "ext4".into(), label: None, path: None }, "ext4"),
            (DiskUse::Mounted { path: "/mnt/x".into() }, "mounted /mnt/x"),
            (DiskUse::Partitions { count: 2 }, "2 partition(s)"),
        ];
        for (u, text) in cases {
            assert_eq!(u.text(), text);
            let json = serde_json::to_value(&u).unwrap();
            assert!(json["kind"].is_string(), "{json}");
            assert_eq!(serde_json::from_value::<DiskUse>(json).unwrap(), u);
        }
        assert_eq!(
            serde_json::to_value(DiskUse::Partitions { count: 3 }).unwrap(),
            serde_json::json!({"kind": "partitions", "count": 3})
        );
    }

    /// What an unused drive still carries, for the "will be erased" acknowledgement: the
    /// signatures, else the bare partitions; nothing on a blank disk.
    #[test]
    fn contents_of_disks() {
        let inv = nas_inventory();
        let g = &inv.graph;
        assert!(contents(g, "sdd").is_empty());
        let sde = inv.disks.iter().find(|d| d.name == "sde").unwrap();
        assert_eq!(
            sde.contents,
            [DiskContent { device: "sde1".into(), fstype: "crypto_LUKS".into(), label: None }]
        );
        let dev = |name: &str, kind: &str, fstype: &str, label: &str, children: &str| {
            format!(
                r#"{{"name":"{name}","kname":"{name}","path":"/dev/{name}","type":"{kind}","fstype":{fstype},"fsver":null,"label":{label},"uuid":null,"partlabel":null,"size":1000,"rota":false,"tran":"sata","model":null,"serial":null,"wwn":null,"rev":null,"mountpoints":[null],"rm":false,"hotplug":false,"maj:min":"8:0"{children}}}"#
            )
        };
        // btrfs on the whole disk (as `mkfs.btrfs /dev/sdd` leaves it), a disk with two empty
        // partitions, a disk with an ext4 partition next to an empty one
        let json = format!(
            r#"{{"blockdevices":[{},{},{}]}}"#,
            dev("sdd", "disk", "\"btrfs\"", "\"data\"", ""),
            dev("sdf", "disk", "null", "null", &format!(r#","children":[{},{}]"#, dev("sdf1", "part", "null", "null", ""), dev("sdf2", "part", "null", "null", ""))),
            dev("sdg", "disk", "null", "null", &format!(r#","children":[{},{}]"#, dev("sdg1", "part", "null", "null", ""), dev("sdg2", "part", "\"ext4\"", "\"\"", ""))),
        );
        let g = BlockGraph::parse(&json).unwrap();
        assert_eq!(
            contents(&g, "sdd"),
            [DiskContent { device: "sdd".into(), fstype: "btrfs".into(), label: Some("data".into()) }]
        );
        let sdf: Vec<_> = contents(&g, "sdf").into_iter().map(|c| (c.device, c.fstype)).collect();
        assert_eq!(sdf, [("sdf1".to_string(), String::new()), ("sdf2".to_string(), String::new())]);
        assert_eq!(
            contents(&g, "sdg"),
            [DiskContent { device: "sdg2".into(), fstype: "ext4".into(), label: None }]
        );
    }

    #[test]
    fn boot_flash_is_a_system_disk() {
        let vfat = DiskUse::Filesystem { fs: "vfat".into(), label: Some("boot".into()), path: None };
        let mut s = DiskSummary { used_by: vec![vfat.text()], usage: vec![vfat.clone()], ..Default::default() };
        mark_boot_flash(&mut s);
        mark_boot_flash(&mut s);
        assert!(s.system);
        assert_eq!(s.used_by, [BOOT_FLASH, "vfat “boot”"]);
        assert_eq!(s.usage, [DiskUse::BootFlash, vfat]);
        // the two lists stay aligned, entry by entry
        assert_eq!(s.used_by, s.usage.iter().map(DiskUse::text).collect::<Vec<_>>());
        let ids = vec![("f400".to_string(), "f400".to_string())];
        assert!(usb_id_matches(&ids, "F400", "f400\n"));
        assert!(!usb_id_matches(&ids, "f400", "f401"));
    }

    /// A btrfs RAID1 root on sda2 + sdb2: lsblk lists every mountpoint on sda2 only.
    #[test]
    fn btrfs_raid1_members_read_alike() {
        let dev = |name: &str, kind: &str, fstype: &str, label: &str, uuid: &str, mps: &str, children: &str| {
            format!(
                r#"{{"name":"{name}","kname":"{name}","path":"/dev/{name}","type":"{kind}","fstype":{fstype},"fsver":null,"label":{label},"uuid":{uuid},"partlabel":null,"size":1000,"rota":false,"tran":"sata","model":null,"serial":null,"wwn":null,"rev":null,"mountpoints":[{mps}],"rm":false,"hotplug":false,"maj:min":"8:0"{children}}}"#
            )
        };
        let q = |s: &str| format!("\"{s}\"");
        let root = q("1111-root");
        let parts = |d: &str, efi: &str, root_mps: &str| {
            format!(
                r#","children":[{},{},{}]"#,
                dev(&format!("{d}1"), "part", &q("vfat"), &q(efi), &q(&format!("{efi}-uuid")), if efi == "EFI" { "\"/boot/efi\"" } else { "null" }, ""),
                dev(&format!("{d}2"), "part", &q("btrfs"), &q("root"), &root, root_mps, ""),
                dev(&format!("{d}3"), "part", &q("swap"), "null", &q(&format!("{d}-swap")), "\"[SWAP]\"", ""),
            )
        };
        let json = format!(
            r#"{{"blockdevices":[{},{}]}}"#,
            dev("sda", "disk", "null", "null", "null", "null", &parts("sda", "EFI", r#""/srv/rynas/system/Documenti/#snapshot","/var/tmp","/","/var/lib/rynas","/home""#)),
            dev("sdb", "disk", "null", "null", "null", "null", &parts("sdb", "EFI2", "null")),
        );
        let g = BlockGraph::parse(&json).unwrap();
        let sda = disk_usage(&g, "sda");
        let sdb = disk_usage(&g, "sdb");
        assert_eq!(sda.used_by, ["swap", "btrfs “root” on /", "vfat “EFI” on /boot/efi"]);
        assert_eq!(sdb.used_by, ["swap", "btrfs “root” on /", "vfat “EFI2”"]);
        assert_eq!(sdb.uses[2], DiskUse::Filesystem { fs: "vfat".into(), label: Some("EFI2".into()), path: None });
        assert!(sda.in_use && sda.system);
        // the second member holds the root filesystem just as much
        assert!(sdb.in_use && sdb.system);
    }

    #[test]
    fn summaries() {
        let inv = nas_inventory();
        let sda = inv.disks.iter().find(|d| d.name == "sda").unwrap();
        assert_eq!(sda.kind, DiskKind::Hdd);
        assert_eq!(sda.health, HealthVerdict::Healthy);
        assert_eq!(sda.temperature_c, Some(36.0));
        assert!(!sda.smr);
        let sdd = inv.disks.iter().find(|d| d.name == "sdd").unwrap();
        assert!(sdd.smr);
        assert_eq!(sdd.health, HealthVerdict::Unknown);
        assert_eq!(sdd.power_state, PowerState::Standby);
        let nvme = inv.disks.iter().find(|d| d.name == "nvme0n1").unwrap();
        assert_eq!(nvme.kind, DiskKind::Nvme);
        assert!(inv.disks.iter().all(|d| d.name != "zram0"));
        let parts = partitions(&inv.graph, "nvme0n1");
        assert_eq!(parts.len(), 2);
        assert_eq!(parts[1].holders, ["md0"]);
    }

    #[test]
    fn device_errors_warn_until_reset() {
        let mut d = BtrfsDevice { devid: 1, path: "/dev/md2".into(), ..Default::default() };
        assert_eq!(device_verdict(&d), HealthVerdict::Healthy);
        // a device back after a degraded mount: older copies (generation), repaired by a
        // scrub; the counters stay until they are reset, and so does the warning
        d.errors.generation = 2;
        assert_eq!(device_verdict(&d), HealthVerdict::Warning);
        d.errors = BtrfsDeviceErrors { read_io: 1, ..Default::default() };
        assert_eq!(device_verdict(&d), HealthVerdict::Warning);
        // reset (`btrfs device stats -z`): healthy again
        d.errors = BtrfsDeviceErrors::default();
        assert_eq!(device_verdict(&d), HealthVerdict::Healthy);
        d.missing = true;
        assert_eq!(device_verdict(&d), HealthVerdict::Warning);
    }

    #[test]
    fn filesystem_view() {
        let inv = nas_inventory();
        let f = inv
            .filesystems
            .iter()
            .find(|f| f.label.as_deref() == Some("vol1"))
            .unwrap();
        assert_eq!(f.mountpoint.as_deref(), Some("/vol1"));
        assert_eq!(f.mountpoints, ["/vol1", "/srv/photos"]);
        assert_eq!(f.compression.as_deref(), Some("zstd:1"));
        assert_eq!(f.devices[0].errors.corruption, 2);
        let photos = f.subvolumes.iter().find(|s| s.path == "photos").unwrap();
        assert_eq!(photos.mountpoint.as_deref(), Some("/srv/photos"));
        assert!(!photos.readonly);
        assert!(f.subvolumes.iter().find(|s| s.id == 260).unwrap().readonly);
        assert_eq!(f.profiles.len(), 3);
    }

    #[test]
    fn volume_tree() {
        let inv = nas_inventory();
        let t = tree(&inv);
        let vol1 = t
            .volumes
            .iter()
            .find(|v| v.label.as_deref() == Some("vol1"))
            .unwrap();
        assert!(vol1.encrypted);
        // crypt → md2 → 3 partitions → 3 disks
        let crypt = &vol1.layers[0];
        assert_eq!(crypt.kind, NodeKind::Crypt);
        assert_eq!(crypt.name, "rynas-vol1");
        let md = &crypt.children[0];
        assert_eq!(md.kind, NodeKind::Md);
        assert_eq!(md.children.len(), 3);
        assert_eq!(md.children[0].kind, NodeKind::Partition);
        assert_eq!(md.children[0].children[0].kind, NodeKind::Disk);
        // md2 is recovering and btrfs has corruption errors
        assert_eq!(vol1.health, HealthVerdict::Warning);
        assert!(vol1.subvolumes.iter().any(|s| s.name == ".snapshots"));
        let root = t
            .volumes
            .iter()
            .find(|v| v.label.as_deref() == Some("root"))
            .unwrap();
        assert!(!root.encrypted);
        assert_eq!(t.locked.len(), 1);
        assert_eq!(t.locked[0].children[0].name, "sde1");
        assert_eq!(t.unused_disks, ["sdd"]);
    }

    /// A disk carrying a btrfs with data that nothing mounts (issue #66, a 1 TB disk on a
    /// DS2415+): no volume with "0 B of 932 GiB", whether the btrfs is on the whole disk or
    /// on a partition. The drive stays free, with what it holds; an unmounted btrfs on an md
    /// array, a mounted ext4 on a partition and a recorded filesystem stay volumes.
    #[test]
    fn unmounted_filesystem_on_a_drive_is_no_volume() {
        let dev = |name: &str, kind: &str, fstype: &str, uuid: &str, mps: &str, children: &str| {
            format!(
                r#"{{"name":"{name}","kname":"{name}","path":"/dev/{name}","type":"{kind}","fstype":{fstype},"fsver":null,"label":null,"uuid":{uuid},"partlabel":null,"size":1000204886016,"rota":true,"tran":"sata","model":null,"serial":null,"wwn":null,"rev":null,"mountpoints":[{mps}],"rm":false,"hotplug":false,"maj:min":"8:0"{children}}}"#
            )
        };
        let q = |s: &str| format!("\"{s}\"");
        let md = dev("md5", "raid1", &q("btrfs"), &q("uuid-md"), "null", "");
        let json = format!(
            r#"{{"blockdevices":[{},{},{},{},{}]}}"#,
            // btrfs on the whole disk, not mounted
            dev("sdd", "disk", &q("btrfs"), &q("uuid-whole"), "null", ""),
            // btrfs on a partition, not mounted
            dev("sde", "disk", "null", "null", "null", &format!(r#","children":[{}]"#, dev("sde1", "part", &q("btrfs"), &q("uuid-part"), "null", ""))),
            // ext4 on a partition, mounted
            dev("sdf", "disk", "null", "null", "null", &format!(r#","children":[{}]"#, dev("sdf1", "part", &q("ext4"), &q("uuid-ext4"), &q("/srv/data"), ""))),
            // btrfs on an md array (one member), not mounted
            dev("sdg", "disk", "null", "null", "null", &format!(r#","children":[{}]"#, dev("sdg1", "part", &q("linux_raid_member"), &q("uuid-member"), "null", &format!(r#","children":[{md}]"#)))),
            // a recorded volume's btrfs, not mounted
            dev("sdh", "disk", &q("btrfs"), &q("UUID-REC"), "null", ""),
        );
        let graph = BlockGraph::parse(&json).unwrap();
        let disks = graph.disks().into_iter().map(|d| summary(d, &graph, None, None, PowerState::Active, 0, false)).collect();
        let records = vec![rynas_api_types::storage::VolumeRecord { label: "vol9".into(), fs_uuid: "uuid-rec".into(), ..Default::default() }];
        let inv = Inventory { graph, disks, records: Some(records), ..Default::default() };
        let t = tree(&inv);
        let mut ids: Vec<(&str, Option<&str>)> = t.volumes.iter().map(|v| (v.id.as_str(), v.mountpoint.as_deref())).collect();
        ids.sort();
        assert_eq!(ids, [("UUID-REC", None), ("uuid-ext4", Some("/srv/data")), ("uuid-md", None)]);
        // the drives still say what they hold, and are not in use
        for (name, holds) in [("sdd", "btrfs"), ("sde", "btrfs")] {
            let s = inv.disks.iter().find(|d| d.name == name).unwrap();
            assert!(!s.in_use && !s.system, "{name}");
            assert_eq!(s.used_by, [holds], "{name}");
        }
        // without records (the caller did not say) the drive is no volume either
        let inv = Inventory { records: None, ..inv };
        assert!(tree(&inv).volumes.iter().all(|v| v.id != "uuid-whole" && v.id != "uuid-part" && v.id != "UUID-REC"));
    }

    /// btrfs → LVM node (the flexible RAID) → one md node per tier → partitions → disks;
    /// the volume's health is the worst tier.
    #[test]
    fn flexible_volume_tree() {
        use crate::tests_support::{FlexState, flex_inventory};
        let t = tree(&flex_inventory(FlexState::Healthy, true));
        let v = t.volumes.iter().find(|v| v.label.as_deref() == Some("vol2")).unwrap();
        let flex = v.flexible.as_ref().expect("flexible layout");
        assert_eq!(flex.tiers.len(), 2);
        let lvm = &v.layers[0];
        assert_eq!(lvm.kind, NodeKind::Lvm);
        assert_eq!(lvm.name, "rynas_vol2-data");
        assert_eq!(lvm.detail.as_deref(), Some("flex1, 2 tiers"));
        let mds: Vec<_> = lvm.children.iter().map(|c| (c.kind, c.name.as_str(), c.children.len())).collect();
        assert_eq!(mds, [(NodeKind::Md, "md126", 3), (NodeKind::Md, "md127", 2)]);
        assert_eq!(lvm.children[1].children[0].children[0].kind, NodeKind::Disk);
        // disks without SMART data read "unknown"; the arrays themselves are healthy
        assert_eq!(lvm.children[0].detail.as_deref(), Some("raid5, 3 disks"));
        assert!(t.unused_disks.is_empty());

        let t = tree(&flex_inventory(FlexState::DiskGone, true));
        let v = t.volumes.iter().find(|v| v.label.as_deref() == Some("vol2")).unwrap();
        assert_eq!(v.health, HealthVerdict::Warning);
        assert_eq!(v.flexible.as_ref().unwrap().health(), ArrayHealth::Degraded);
        // the classic fixture has no flexible volume
        assert!(tree(&nas_inventory()).volumes.iter().all(|v| v.flexible.is_none()));
    }
}
