//! Imported disks (`rynas_api_types::imports`): which file systems can be imported, and the
//! configuration domain `storage.imports` that mounts them at every boot.
//!
//! Read-only means that nothing at all is written: ext3/ext4 are mounted without their
//! journal (`noload`), XFS without recovery, btrfs without replaying its log. Otherwise the
//! kernel replays them even on a read-only mount. A disk that was not cleanly unmounted then
//! shows its last complete state.
//!
//! An array of another system is opened with `mdadm --readonly`. At the next boot the system
//! assembles it like any other array (as Debian does by itself without rynas): md may then
//! update its own superblocks, or finish a resync it was in; the file system stays untouched.

use std::collections::{BTreeMap, BTreeSet};

use rynas_api_types::imports::{
    ImportArray, ImportCandidate, ImportRecord, StorageImports, import_dir,
    suggest_name, valid_import_name,
};
use rynas_config::{Applier, ApplyCtx, Invalid, ManagedFile};
use serde_json::Value;

use crate::Inventory;
use crate::domain::{FSTAB, MDADM_CONF, VolumesDomain};
use crate::lsblk::BlockDev;

pub const IMPORTS_KEY: &str = "storage.imports";

/// The file systems that can be imported.
pub const FS_TYPES: [&str; 5] = ["ext2", "ext3", "ext4", "xfs", "btrfs"];

pub fn parse_imports(v: Option<&Value>) -> Result<StorageImports, String> {
    match v {
        Some(v) => serde_json::from_value(v.clone()).map_err(|e| format!("{IMPORTS_KEY}: {e}")),
        None => Ok(StorageImports::default()),
    }
}

fn hex_id(s: &str, sep: char) -> bool {
    !s.is_empty() && s.len() <= 64 && s.chars().all(|c| c.is_ascii_hexdigit() || c == sep)
}

/// An array UUID in `mdadm` form (`aaaaaaaa:bbbbbbbb:cccccccc:dddddddd`).
pub fn valid_md_uuid(s: &str) -> bool {
    let p: Vec<&str> = s.split(':').collect();
    p.len() == 4 && p.iter().all(|x| x.len() == 8 && x.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// The `mdadm` form of an array UUID as blkid prints it for a member.
pub fn md_uuid(blkid: &str) -> Option<String> {
    let h: String = blkid.chars().filter(|c| *c != '-' && *c != ':').collect::<String>().to_ascii_lowercase();
    (h.len() == 32 && h.bytes().all(|b| b.is_ascii_hexdigit()))
        .then(|| [&h[..8], &h[8..16], &h[16..24], &h[24..]].join(":"))
}

/// Mount options of an import.
pub fn options(r: &ImportRecord) -> String {
    let mut o = String::from("nosuid,nodev,noexec,noatime");
    if r.fs_type == "btrfs" {
        // the whole disk, whatever its default subvolume is
        o.push_str(",subvolid=5");
    }
    if r.read_only {
        o.push_str(",ro");
        o.push_str(match r.fs_type.as_str() {
            "ext3" | "ext4" => ",noload",
            "xfs" => ",norecovery",
            "btrfs" => ",rescue=nologreplay",
            _ => "",
        });
    }
    o
}

/// `/etc/fstab` line of an import.
pub fn fstab_line(r: &ImportRecord) -> String {
    format!(
        "UUID={} {} {} {},nofail,x-systemd.device-timeout=30s 0 0",
        r.fs_uuid,
        import_dir(&r.name),
        r.fs_type,
        options(r)
    )
}

pub struct ImportsDomain;

impl Applier for ImportsDomain {
    fn key(&self) -> &str {
        IMPORTS_KEY
    }

    /// Before users (10) and shares (20): shares live on them.
    fn order(&self) -> i32 {
        5
    }

    fn validate(&self, value: Value) -> Result<Value, Invalid> {
        let mut c = parse_imports(Some(&value))?;
        c.imports.sort_by(|a, b| a.name.cmp(&b.name));
        let (mut names, mut uuids) = (BTreeSet::new(), BTreeSet::new());
        for r in &c.imports {
            if !valid_import_name(&r.name) {
                return Err(Invalid::at("name", format!("invalid name {:?}", r.name)));
            }
            if !names.insert(r.name.as_str()) || !uuids.insert(r.fs_uuid.as_str()) {
                return Err(format!("import {} is listed twice", r.name).into());
            }
            if !hex_id(&r.fs_uuid, '-') {
                return Err(format!("import {}: invalid UUID", r.name).into());
            }
            if !FS_TYPES.contains(&r.fs_type.as_str()) {
                return Err(format!("import {}: {:?} cannot be imported", r.name, r.fs_type).into());
            }
            if !r.md_uuids.iter().all(|u| valid_md_uuid(u)) {
                return Err(format!("import {}: invalid array UUID", r.name).into());
            }
            if !r.md_uuids.is_empty() && !r.read_only {
                return Err(format!("import {}: a file system on an array of another system is read-only", r.name).into());
            }
        }
        serde_json::to_value(c).map_err(|e| e.to_string().into())
    }

    fn render(&self, value: &Value, _ctx: &ApplyCtx) -> Result<Vec<ManagedFile>, String> {
        let c = parse_imports(Some(value))?;
        let fstab: String = c.imports.iter().map(|r| fstab_line(r) + "\n").collect();
        let arrays: BTreeSet<&String> = c.imports.iter().flat_map(|r| &r.md_uuids).collect();
        let mdadm: String = arrays.iter().map(|u| format!("ARRAY UUID={u}\n")).collect();
        Ok(vec![
            ManagedFile::block(FSTAB, "storage-imports", fstab),
            ManagedFile::block(MDADM_CONF, "storage-imports", mdadm),
        ])
    }

    fn reconcile(&self, _from: Option<&Value>, to: Option<&Value>, ctx: &ApplyCtx) -> Result<(), String> {
        self.reload(to, ctx)
    }

    fn reload(&self, value: Option<&Value>, ctx: &ApplyCtx) -> Result<(), String> {
        // the mount units come from fstab, as those of the volumes
        VolumesDomain.reload(value, ctx)
    }
}

/// The whole disks below `kname`.
pub fn disks_below(inv: &Inventory, kname: &str) -> Vec<String> {
    below(inv, kname).into_iter().filter(|d| d.is_disk()).map(|d| d.kname.clone()).collect()
}

/// `kname` and every device below it.
fn below<'a>(inv: &'a Inventory, kname: &str) -> Vec<&'a BlockDev> {
    let mut seen = BTreeSet::new();
    let mut todo = vec![kname.to_string()];
    let mut out = Vec::new();
    while let Some(k) = todo.pop() {
        if !seen.insert(k.clone()) {
            continue;
        }
        if let Some(d) = inv.graph.get(&k) {
            todo.extend(d.parents.iter().cloned());
            out.push(d);
        }
    }
    out.sort_by(|a, b| a.kname.cmp(&b.kname));
    out
}

/// USB drives have their own page (mounted when plugged in); the boot flash is never touched.
fn left_out(inv: &Inventory, disks: &[String]) -> bool {
    disks.is_empty()
        || disks.iter().any(|n| {
            inv.disks
                .iter()
                .find(|d| &d.name == n)
                .is_none_or(|d| d.removable || d.transport == "usb" || d.used_by.iter().any(|u| u == crate::inventory::BOOT_FLASH))
        })
}

fn mounted(inv: &Inventory, d: &BlockDev) -> bool {
    !d.mountpoints.is_empty() || inv.mounts.iter().any(|m| m.source == d.path)
}

/// The UUIDs `fstab` names: file systems that belong to the system or to a volume.
fn fstab_uuids(fstab: &str) -> BTreeSet<String> {
    fstab
        .lines()
        .filter_map(|l| l.split_whitespace().next()?.strip_prefix("UUID="))
        .map(|u| u.trim_matches('"').to_ascii_lowercase())
        .collect()
}

/// The devices with file system `uuid`.
pub fn devices<'a>(inv: &'a Inventory, uuid: &str) -> Vec<&'a BlockDev> {
    inv.graph
        .devs
        .values()
        .filter(|d| d.uuid.as_deref().is_some_and(|u| u.eq_ignore_ascii_case(uuid)) && d.fstype.as_deref().is_some_and(|f| FS_TYPES.contains(&f)))
        .collect()
}

/// The arrays below `kname`, in `mdadm` form.
pub fn arrays_below(inv: &Inventory, kname: &str) -> Vec<String> {
    let v: BTreeSet<String> = below(inv, kname)
        .into_iter()
        .filter(|d| d.fstype.as_deref() == Some("linux_raid_member"))
        .filter_map(|d| md_uuid(d.uuid.as_deref()?))
        .collect();
    v.into_iter().collect()
}

/// The file systems that can be imported: known type, not mounted, nothing built on them, not
/// named in fstab, not on a USB drive, not part of a volume.
pub fn candidates(inv: &Inventory, imports: &StorageImports, fstab: &str) -> Vec<ImportCandidate> {
    let known = fstab_uuids(fstab);
    let mut by_uuid: BTreeMap<String, Vec<&BlockDev>> = BTreeMap::new();
    for d in inv.graph.devs.values() {
        if let (Some(fs), Some(u)) = (&d.fstype, &d.uuid)
            && FS_TYPES.contains(&fs.as_str())
            && hex_id(u, '-')
        {
            by_uuid.entry(u.clone()).or_default().push(d);
        }
    }
    let recorded = |u: &str| {
        inv.records.iter().flatten().any(|r| r.fs_uuid.eq_ignore_ascii_case(u))
            || imports.imports.iter().any(|r| r.fs_uuid.eq_ignore_ascii_case(u))
    };
    let mut out: Vec<ImportCandidate> = Vec::new();
    for (uuid, devs) in by_uuid {
        let first = devs[0];
        let mut disks: Vec<String> = devs.iter().flat_map(|d| disks_below(inv, &d.kname)).collect();
        disks.sort();
        disks.dedup();
        if known.contains(&uuid.to_ascii_lowercase())
            || recorded(&uuid)
            || devs.iter().any(|d| mounted(inv, d) || !d.children.is_empty())
            || left_out(inv, &disks)
        {
            continue;
        }
        let fs_type = first.fstype.clone().unwrap_or_default();
        let btrfs = fs_type == "btrfs";
        let label = first.label.clone().filter(|l| !l.is_empty());
        let taken = |n: &str| {
            imports.imports.iter().any(|r| r.name == n) || out.iter().any(|c| c.suggested_name == n)
        };
        let suggested_name = suggest_name(label.as_deref(), &taken);
        out.push(ImportCandidate {
            read_only: devs.iter().any(|d| below(inv, &d.kname).iter().any(|x| x.is_md() || x.kind == "lvm")),
            size_bytes: if btrfs { devs.iter().map(|d| d.size).sum() } else { first.size },
            duplicate: !btrfs && devs.len() > 1,
            device: first.kname.clone(),
            fs_uuid: uuid,
            fs_type,
            label,
            disks,
            suggested_name,
        });
    }
    out
}

/// The arrays no one assembled whose members are here: not those of a volume, nor the small
/// 0.90 ones other NAS systems keep for themselves.
pub fn closed_arrays(inv: &Inventory) -> Vec<ImportArray> {
    let mut by_uuid: BTreeMap<String, ImportArray> = BTreeMap::new();
    for d in inv.graph.devs.values() {
        if d.fstype.as_deref() != Some("linux_raid_member") || !d.children.is_empty() || d.fsver.as_deref().is_some_and(|v| v.starts_with("0.9")) {
            continue;
        }
        let Some(uuid) = d.uuid.as_deref().and_then(md_uuid) else { continue };
        let ours = inv.records.iter().flatten().any(|r| r.md_uuids().iter().any(|u| u.eq_ignore_ascii_case(&uuid)));
        // a member of an array that runs without it (failed, removed)
        let runs = inv.arrays.iter().any(|a| a.uuid.as_deref().is_some_and(|u| u.eq_ignore_ascii_case(&uuid)));
        let disks = disks_below(inv, &d.kname);
        if ours || runs || left_out(inv, &disks) {
            continue;
        }
        let a = by_uuid.entry(uuid.clone()).or_insert_with(|| ImportArray { uuid, name: d.label.clone(), ..Default::default() });
        a.members.push(d.kname.clone());
        a.disks.extend(disks);
        a.size_bytes = a.size_bytes.max(d.size);
    }
    by_uuid
        .into_values()
        .map(|mut a| {
            a.disks.sort();
            a.disks.dedup();
            a
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lsblk::BlockGraph;
    use rynas_api_types::storage::{DiskSummary, VolumeRecord};

    const LSBLK: &str = r#"{"blockdevices":[
      {"name":"sda","kname":"sda","path":"/dev/sda","type":"disk","size":1000,"children":[
        {"name":"sda1","kname":"sda1","path":"/dev/sda1","type":"part","fstype":"ext4","label":"Old Data","uuid":"11111111-0000-0000-0000-000000000001","size":900}]},
      {"name":"sdb","kname":"sdb","path":"/dev/sdb","type":"disk","size":1000,"children":[
        {"name":"sdb1","kname":"sdb1","path":"/dev/sdb1","type":"part","fstype":"ext4","uuid":"11111111-0000-0000-0000-000000000002","size":900,"mountpoints":["/"]},
        {"name":"sdb2","kname":"sdb2","path":"/dev/sdb2","type":"part","fstype":"vfat","uuid":"AAAA-BBBB","size":10}]},
      {"name":"sdc","kname":"sdc","path":"/dev/sdc","type":"disk","size":1000,"children":[
        {"name":"sdc1","kname":"sdc1","path":"/dev/sdc1","type":"part","fstype":"linux_raid_member","fsver":"0.90.0","uuid":"99999999-9999-9999-9999-999999999999","size":20},
        {"name":"sdc3","kname":"sdc3","path":"/dev/sdc3","type":"part","fstype":"linux_raid_member","fsver":"1.2","label":"nas:2","uuid":"aabbccdd-1122-3344-5566-778899aabbcc","size":800}]},
      {"name":"sdd","kname":"sdd","path":"/dev/sdd","type":"disk","size":1000,"children":[
        {"name":"sdd1","kname":"sdd1","path":"/dev/sdd1","type":"part","fstype":"linux_raid_member","fsver":"1.2","uuid":"01020304-0506-0708-090a-0b0c0d0e0f10","size":800,"children":[
          {"name":"md5","kname":"md5","path":"/dev/md5","type":"raid1","fstype":"LVM2_member","size":790,"children":[
            {"name":"vg1-lv","kname":"dm-0","path":"/dev/mapper/vg1-lv","type":"lvm","fstype":"btrfs","label":"2024","uuid":"11111111-0000-0000-0000-000000000003","size":780}]}]}]},
      {"name":"sde","kname":"sde","path":"/dev/sde","type":"disk","size":1000,"fstype":"xfs","uuid":"11111111-0000-0000-0000-000000000004"}
    ]}"#;

    fn inv() -> Inventory {
        let graph = BlockGraph::parse(LSBLK).unwrap();
        let disks = ["sda", "sdb", "sdc", "sdd", "sde"]
            .map(|n| DiskSummary { name: n.into(), transport: if n == "sde" { "usb" } else { "sata" }.into(), ..Default::default() })
            .to_vec();
        Inventory { graph, disks, ..Default::default() }
    }

    fn rec(name: &str, fs: &str, read_only: bool) -> ImportRecord {
        ImportRecord { name: name.into(), fs_uuid: "11111111-0000-0000-0000-000000000001".into(), fs_type: fs.into(), read_only, md_uuids: Vec::new() }
    }

    #[test]
    fn only_free_file_systems_of_internal_disks() {
        let c = candidates(&inv(), &StorageImports::default(), "");
        let got: Vec<_> = c.iter().map(|c| (c.device.as_str(), c.suggested_name.as_str(), c.read_only)).collect();
        assert_eq!(got, [("sda1", "old-data", false), ("dm-0", "disk", true)], "mounted, vfat and USB are left out");
        assert_eq!(c[1].disks, ["sdd"]);
        assert_eq!(arrays_below(&inv(), "dm-0"), ["01020304:05060708:090a0b0c:0d0e0f10"]);
        // named in fstab, imported, a volume's: not offered
        assert_eq!(candidates(&inv(), &StorageImports::default(), "UUID=11111111-0000-0000-0000-000000000001 /x ext4 noauto 0 0\n").len(), 1);
        assert_eq!(candidates(&inv(), &StorageImports { imports: vec![rec("a", "ext4", true)] }, "").len(), 1);
        let mut i = inv();
        i.records = Some(vec![VolumeRecord { fs_uuid: "11111111-0000-0000-0000-000000000003".into(), ..Default::default() }]);
        assert_eq!(candidates(&i, &StorageImports::default(), "").len(), 1);
    }

    #[test]
    fn a_cloned_disk_is_said() {
        let mut i = inv();
        let mut d = i.graph.devs["sda1"].clone();
        d.kname = "sdc1".into();
        d.parents = vec!["sdc".into()];
        i.graph.devs.insert("sdc1".into(), d);
        assert!(candidates(&i, &StorageImports::default(), "")[0].duplicate);
    }

    #[test]
    fn arrays_nobody_assembled() {
        let a = closed_arrays(&inv());
        assert_eq!(a.len(), 1, "{a:?}");
        assert_eq!((a[0].uuid.as_str(), a[0].members.as_slice()), ("aabbccdd:11223344:55667788:99aabbcc", &["sdc3".to_string()][..]));
    }

    #[test]
    fn read_only_writes_nothing_not_even_the_journal() {
        assert_eq!(
            fstab_line(&rec("old", "ext4", true)),
            "UUID=11111111-0000-0000-0000-000000000001 /mnt/old ext4 nosuid,nodev,noexec,noatime,ro,noload,nofail,x-systemd.device-timeout=30s 0 0"
        );
        assert!(options(&rec("old", "xfs", true)).ends_with(",ro,norecovery"));
        assert!(options(&rec("old", "btrfs", true)).ends_with(",subvolid=5,ro,rescue=nologreplay"));
        assert_eq!(options(&rec("old", "ext4", false)), "nosuid,nodev,noexec,noatime");
    }

    #[test]
    fn what_the_configuration_refuses() {
        let ok = |r: Vec<ImportRecord>| ImportsDomain.validate(serde_json::to_value(StorageImports { imports: r }).unwrap()).is_ok();
        assert!(ok(vec![rec("old", "ext4", true)]));
        assert!(!ok(vec![rec("old", "ext4", true), rec("old2", "ext4", true)]), "same file system twice");
        assert!(!ok(vec![rec("../x", "ext4", true)]));
        assert!(!ok(vec![rec("old", "ntfs", true)]));
        let md = |ro| ImportRecord { md_uuids: vec!["01020304:05060708:090a0b0c:0d0e0f10".into()], ..rec("old", "ext4", ro) };
        assert!(ok(vec![md(true)]) && !ok(vec![md(false)]), "never writable on an array of another system");
        assert!(!ok(vec![ImportRecord { fs_uuid: "x y".into(), ..rec("old", "ext4", true) }]));
    }
}
