//! Volumes whose creation stopped half way: rynasd died or the power went before the volume
//! was recorded, so nothing rolled it back. Its arrays are assembled again at boot and keep
//! the disks in use: no new volume can take them.
//!
//! The creation writes down its disks before the first step ([`Unfinished`]) and forgets them
//! at the end. What is left is looked for on those very disks (serial number, size), only in
//! partitions named after the volume; a volume that was recorded is never touched, its
//! filesystem exists and may hold data.

use std::collections::BTreeSet;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

use rynas_api_types::storage::{DiskSummary, PlanAction, PlanIssueCode, PlanStepKind as K, StoragePlan, UnfinishedVolume};
use serde::{Deserialize, Serialize};

use crate::Inventory;
use crate::exec::{Machine, disks_written, run_cmd, same_disk, strs, summary};
use crate::flex::plan::{is_slice_label, vg_name};
use crate::lsblk::BlockDev;
use crate::plan::{cmd, d_on, destroying, fail, finish};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnfinishedDisk {
    pub name: String,
    pub serial: String,
    #[serde(default)]
    pub wwn: Option<String>,
    pub size: u64,
}

impl UnfinishedDisk {
    /// `d` is this disk (under any kernel name; one without a serial keeps its name).
    fn is(&self, d: &DiskSummary) -> bool {
        self.size == d.size
            && self.serial.trim() == d.serial.trim()
            && self.wwn == d.wwn
            && (!self.serial.trim().is_empty() || self.name == d.name)
    }
}

/// A creation under way, or left half way.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Unfinished {
    pub label: String,
    pub disks: Vec<UnfinishedDisk>,
    pub started_ms: u64,
}

/// `partlabel` names a partition of volume `label` (`rynas-<label>`, or a tier's).
fn is_ours(partlabel: Option<&str>, label: &str) -> bool {
    partlabel.is_some_and(|l| l.strip_prefix("rynas-") == Some(label) || is_slice_label(l, label))
}

fn partitions<'a>(inv: &'a Inventory, disk: &str) -> Vec<&'a BlockDev> {
    let kids = inv.graph.get(disk).map(|d| d.children.as_slice()).unwrap_or_default();
    kids.iter().filter_map(|c| inv.graph.get(c)).filter(|p| p.kind == "part").collect()
}

impl Unfinished {
    pub fn new(label: &str, disks: &[&DiskSummary], now_ms: u64) -> Self {
        let disks = disks
            .iter()
            .map(|d| UnfinishedDisk { name: d.name.clone(), serial: d.serial.clone(), wwn: d.wwn.clone(), size: d.size })
            .collect();
        Self { label: label.into(), disks, started_ms: now_ms }
    }

    /// The connected disks that still hold a partition of the volume.
    pub fn remains<'a>(&self, inv: &'a Inventory) -> Vec<&'a DiskSummary> {
        inv.disks
            .iter()
            .filter(|d| self.disks.iter().any(|u| u.is(d)))
            .filter(|d| partitions(inv, &d.name).iter().any(|p| is_ours(p.partlabel.as_deref(), &self.label)))
            .collect()
    }

    /// Its disks that are not connected.
    fn missing(&self, inv: &Inventory) -> u32 {
        self.disks.iter().filter(|u| !inv.disks.iter().any(|d| u.is(d))).count() as u32
    }

    /// Nothing is left to clean up, now or when a disk comes back: the volume was recorded
    /// after all, or every disk is here and clean.
    pub fn settled(&self, inv: &Inventory, recorded: bool) -> bool {
        recorded || (self.missing(inv) == 0 && self.remains(inv).is_empty())
    }

    /// For the interface; `None` while nothing can be cleaned up.
    pub fn view(&self, inv: &Inventory) -> Option<UnfinishedVolume> {
        let disks: Vec<String> = self.remains(inv).iter().map(|d| d.name.clone()).collect();
        (!disks.is_empty()).then(|| UnfinishedVolume {
            label: self.label.clone(),
            disks,
            missing: self.missing(inv),
            started_ms: self.started_ms,
        })
    }
}

/// The creations written down in `path` (none when it cannot be read).
pub fn load(path: &Path) -> Vec<Unfinished> {
    match std::fs::read(path) {
        Ok(b) => serde_json::from_slice(&b).unwrap_or_else(|e| {
            tracing::warn!("{}: {e}: unfinished volumes not known", path.display());
            Vec::new()
        }),
        Err(_) => Vec::new(),
    }
}

/// Writes them, on the disk when it returns (a power cut may follow at once).
pub fn save(path: &Path, list: &[Unfinished]) -> std::io::Result<()> {
    let dir = path.parent().unwrap_or(Path::new("."));
    std::fs::create_dir_all(dir)?;
    let tmp = path.with_extension("json.new");
    let mut f = std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&tmp)?;
    f.write_all(&serde_json::to_vec_pretty(list).map_err(std::io::Error::other)?)?;
    f.sync_all()?;
    std::fs::rename(&tmp, path)?;
    std::fs::File::open(dir)?.sync_all()
}

/// The steps that give the disks back: mapping, volume group and arrays taken down from the
/// top, then the partitions erased. Refused when anything there is mounted, belongs to
/// something else, or the volume is recorded.
pub fn plan_clean(inv: &Inventory, u: &Unfinished, recorded: bool) -> StoragePlan {
    let label = u.label.as_str();
    let mut p = StoragePlan { operation: "clean_volume".into(), ..Default::default() };
    p.summary.push(("volume".into(), label.into()));
    if recorded {
        fail(&mut p, PlanIssueCode::LabelTaken, "label", Some(label), format!("volume {label} exists: it is not an unfinished one"));
        return finish(p);
    }
    let disks = u.remains(inv);
    if disks.is_empty() {
        fail(&mut p, PlanIssueCode::NoDisks, "disks", None, format!("nothing is left of the creation of {label}"));
        return finish(p);
    }
    let mut parts: BTreeSet<&str> = BTreeSet::new();
    for d in &disks {
        let mine = partitions(inv, &d.name);
        let above = inv.graph.above(&d.name);
        let foreign = mine.iter().any(|x| !is_ours(x.partlabel.as_deref(), label));
        if foreign || d.system || above.iter().any(|x| !x.mountpoints.is_empty()) {
            let e = format!("{} is in use, or holds something else than the unfinished volume", d.name);
            fail(&mut p, PlanIssueCode::DiskInUse, "disks", Some(&d.name), e);
        }
        parts.extend(mine.iter().map(|x| x.kname.as_str()));
    }
    let arrays: Vec<_> = inv.arrays.iter().filter(|a| a.members.iter().any(|m| parts.contains(m.device.as_str()))).collect();
    for m in arrays.iter().flat_map(|a| &a.members) {
        if !parts.contains(m.device.as_str()) {
            let d = m.disk.as_deref().unwrap_or(&m.device);
            fail(&mut p, PlanIssueCode::DiskInUse, "disks", Some(d), format!("{d} is in an array with disks of the unfinished volume, and is not one of them"));
        }
    }
    let mut steps = Vec::new();
    let mut mappings: BTreeSet<&str> = BTreeSet::new();
    for x in arrays.iter().flat_map(|a| inv.graph.above(&a.name)).filter(|x| x.kind == "crypt") {
        mappings.insert(&x.name);
    }
    for name in mappings {
        steps.push(cmd(d_on(K::CloseMapping, name), &["cryptsetup", "close", name]));
    }
    let pvs: Vec<String> = arrays
        .iter()
        .filter(|a| inv.graph.get(&a.name).is_some_and(|x| x.fstype.as_deref() == Some("LVM2_member")))
        .map(|a| format!("/dev/{}", a.name))
        .collect();
    if !pvs.is_empty() {
        let vg = vg_name(label);
        steps.push(cmd(d_on(K::RemoveVg, &vg), &["vgremove", "--yes", "--devices", &pvs.join(","), &vg]));
    }
    for a in &arrays {
        let dev = format!("/dev/{}", a.name);
        // what the array holds goes too: a new array on the same disks starts at the same
        // place, and an old volume group or encrypted header would show through
        steps.push(cmd(d_on(K::WipeSignatures, &a.name), &["wipefs", "--all", &dev]));
        steps.push(cmd(d_on(K::StopArray, &a.name), &["mdadm", "--stop", &dev]));
    }
    for d in &disks {
        for x in partitions(inv, &d.name) {
            steps.push(destroying(cmd(d_on(K::WipeSignatures, &x.kname), &["wipefs", "--all", &format!("/dev/{}", x.kname)]), &[&x.kname]));
        }
        let dev = format!("/dev/{}", d.name);
        steps.push(destroying(cmd(d_on(K::ClearPartitionTable, &d.name), &["sgdisk", "--zap-all", &dev]), &[&d.name]));
    }
    p.steps = steps;
    finish(p)
}

/// The volume group is only on the arrays `devices` and is `vg`: `false` when they hold none
/// (the creation stopped before it).
async fn has_vg<M: Machine>(m: &M, devices: &str, vg: &str) -> Result<bool, String> {
    let devs: Vec<String> = devices.split(',').map(String::from).collect();
    let mut argv = vec!["pvs".to_string()];
    argv.extend(crate::lvm::args("pvs", &devs));
    let o = run_cmd(m, argv, None, true, true).await?;
    let pvs = crate::lvm::parse_pvs(&o.stdout)?;
    if let Some(p) = pvs.iter().find(|p| p.missing || !(p.vg.is_empty() || p.vg == vg)) {
        return Err(format!("the volume group {:?} is not the unfinished volume's, or is also on other disks: nothing removed", p.vg));
    }
    Ok(pvs.iter().any(|p| p.vg == vg))
}

/// Runs [`plan_clean`]'s plan, made just now from `inv`. It stops at the first failure: what
/// is left can be cleaned up by asking again.
pub async fn clean<M: Machine>(m: &M, inv: &Inventory, plan: &StoragePlan) -> Result<(), String> {
    if !plan.valid || plan.operation != "clean_volume" {
        return Err(format!("not a valid clean-up plan: {}", plan.errors.join("; ")));
    }
    let total = plan.steps.len();
    let mut verified: BTreeSet<String> = BTreeSet::new();
    for (i, step) in plan.steps.iter().enumerate() {
        if m.is_cancelled() {
            return Err("cancelled: clean up again to finish".into());
        }
        m.progress((i * 100 / total) as u8);
        m.log(&format!("[{}/{total}] {}", i + 1, step.description));
        let PlanAction::Command { argv, .. } = &step.action else { continue };
        let r = async {
            for want in disks_written(argv, inv) {
                if verified.insert(want.name.clone()) {
                    same_disk(m, want).await?;
                }
            }
            match argv[0].as_str() {
                "vgremove" => {
                    let (devices, vg) = (&argv[3], &argv[4]);
                    if !has_vg(m, devices, vg).await? {
                        m.log("no volume group yet: nothing to remove");
                        return Ok(());
                    }
                    run_cmd(m, strs(&["vgchange", "-an", "--devices", devices, vg]), None, false, false).await?;
                }
                // the kernel's word that nothing uses it
                "wipefs" | "sgdisk" => m.claim_free(argv.last().map(String::as_str).unwrap_or(""))?,
                _ => {}
            }
            run_cmd(m, argv.clone(), None, false, false).await?;
            if matches!(argv[0].as_str(), "mdadm" | "sgdisk") {
                // udev lets go of the devices (none in a container: ignored)
                let _ = run_cmd(m, strs(&["udevadm", "settle"]), None, true, false).await;
            }
            Ok::<(), String>(())
        }
        .await;
        r.map_err(|e| format!("step {}/{total} ({}) failed: {e}; clean up again once it is solved", i + 1, step.description))?;
    }
    m.progress(100);
    m.log(&format!("nothing is left of {}: its disks are free", summary(plan, "volume").unwrap_or("the volume")));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::exec::FakeMachine;
    use crate::tests_support::nas_inventory;

    /// The fixture's encrypted RAID5 "vol1" (sda, sdb, sdc) as an unfinished creation: its
    /// partitions carry the label, nothing is mounted.
    fn left() -> (Inventory, Unfinished) {
        let mut inv = nas_inventory();
        for d in inv.graph.devs.values_mut() {
            if d.kind == "part" && ["sda", "sdb", "sdc"].iter().any(|p| d.kname.starts_with(p)) {
                d.partlabel = Some("rynas-vol1".into());
            }
            if d.kind == "crypt" {
                d.mountpoints.clear();
            }
        }
        let disks: Vec<&DiskSummary> = inv.disks.iter().filter(|d| ["sda", "sdb", "sdc"].contains(&d.name.as_str())).collect();
        let u = Unfinished::new("vol1", &disks, 5);
        (inv, u)
    }

    fn commands(p: &StoragePlan) -> Vec<String> {
        p.steps
            .iter()
            .map(|s| match &s.action {
                PlanAction::Command { argv, .. } => argv.join(" "),
                other => panic!("{other:?}"),
            })
            .collect()
    }

    #[test]
    fn the_layers_come_down_from_the_top() {
        let (inv, u) = left();
        let p = plan_clean(&inv, &u, false);
        assert!(p.valid, "{:?}", p.errors);
        let c = commands(&p);
        assert!(c[0].starts_with("cryptsetup close "), "{c:?}");
        assert_eq!(c[1..3], ["wipefs --all /dev/md2", "mdadm --stop /dev/md2"]);
        assert_eq!(c[3..5], ["wipefs --all /dev/sda1", "sgdisk --zap-all /dev/sda"]);
        assert_eq!(c.len(), 9);
        let erased: BTreeSet<&str> = p.steps.iter().flat_map(|s| s.destroys.iter().map(String::as_str)).filter(|d| d.len() == 3).collect();
        assert_eq!(erased, BTreeSet::from(["sda", "sdb", "sdc"]));
        assert_eq!(u.view(&inv).unwrap().disks, ["sda", "sdb", "sdc"]);
    }

    #[test]
    fn a_volume_in_use_or_recorded_is_never_cleaned() {
        // recorded: its filesystem may hold data
        let (inv, u) = left();
        assert!(!plan_clean(&inv, &u, true).valid);
        assert!(u.settled(&inv, true) && !u.settled(&inv, false));
        // mounted
        let (mut inv, u) = left();
        for d in inv.graph.devs.values_mut().filter(|d| d.kind == "crypt") {
            d.mountpoints = vec!["/vol1".into()];
        }
        assert!(!plan_clean(&inv, &u, false).valid);
        // a partition of something else on one of the disks
        let (mut inv, u) = left();
        let extra = BlockDev { partlabel: Some("data".into()), ..inv.graph.get("sda1").unwrap().clone() };
        inv.graph.devs.insert("sda2".into(), BlockDev { kname: "sda2".into(), name: "sda2".into(), children: vec![], ..extra });
        inv.graph.devs.get_mut("sda").unwrap().children.push("sda2".into());
        assert!(!plan_clean(&inv, &u, false).valid);
        // an array that also has a disk the creation did not use
        let (inv, mut u) = left();
        u.disks.pop();
        assert!(!plan_clean(&inv, &u, false).valid);
    }

    #[test]
    fn other_disks_are_not_taken_for_its_own() {
        // the partitions of another volume, and a disk swapped for one of another serial
        let (mut inv, u) = left();
        for d in inv.graph.devs.values_mut().filter(|d| d.kind == "part") {
            d.partlabel = Some("rynas-vol10".into());
        }
        assert!(u.view(&inv).is_none() && u.settled(&inv, false));
        let (mut inv, u) = left();
        inv.disks.iter_mut().find(|d| d.name == "sda").unwrap().serial = "OTHER".into();
        let v = u.view(&inv).unwrap();
        assert_eq!((v.disks, v.missing), (vec!["sdb".to_string(), "sdc".to_string()], 1));
        assert!(!u.settled(&inv, false), "the missing disk may come back");
        assert!(!plan_clean(&inv, &u, false).valid, "sda is in the array");
    }

    #[tokio::test]
    async fn it_stops_at_the_first_failure_and_at_a_swapped_disk() {
        let (inv, u) = left();
        let p = plan_clean(&inv, &u, false);
        let mut m = FakeMachine::default();
        m.fail.insert("mdadm --stop".into(), "busy".into());
        let e = clean(&m, &inv, &p).await.unwrap_err();
        assert!(e.contains("Stop the array md2") && e.contains("busy"), "{e}");
        assert!(!m.ran().iter().any(|c| c.contains("/dev/sda")), "{:?}", m.ran());
        // lsblk answers for no disk: nothing on it is erased
        let m = FakeMachine::default();
        let e = clean(&m, &inv, &p).await.unwrap_err();
        assert!(e.contains("not erased"), "{e}");
        assert!(!m.ran().iter().any(|c| c.starts_with("sgdisk")), "{:?}", m.ran());
    }

    #[test]
    fn the_list_survives_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("storage/unfinished.json");
        assert!(load(&path).is_empty());
        let (_, u) = left();
        save(&path, std::slice::from_ref(&u)).unwrap();
        assert_eq!(load(&path), [u]);
        std::fs::write(&path, "{").unwrap();
        assert!(load(&path).is_empty());
    }
}
