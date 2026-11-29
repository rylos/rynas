//! The storage service: runs the tools through a [`Host`], caches what is expensive or would
//! wake a disk, and assembles the API views. Blocking: call it from a blocking thread.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::health_ack::{AckStore, DiskAcks, DriveId};
use rynas_api_types::storage::{
    BOOT_FLASH_USB_IDS, BtrfsFilesystem, DiskDetail, DiskKind, DiskSummary, GrowPlanRequest, HealthAckCode,
    HealthAckResult,
    MdArray, NodeKind,
    PowerState, ReplacePlanRequest, ScrubPlanRequest, StoragePlan, StorageTree, Subvolume,
    TreeNode, VolumePlanRequest, VolumeRecord,
};

use crate::Inventory;
use crate::btrfs::{self, Usage};
use crate::host::{CmdOutput, Host};
use crate::inventory::{self, FsParts, SmartEntry, disk_kind};
use crate::lsblk::{BlockDev, BlockGraph, LSBLK_ARGS};
use crate::md::{self, Detail, Export};
use crate::mounts::{Mount, parse_mountinfo};
use crate::smart::{self, SmartRead};
use crate::tuning::{self, TuningInput};
use crate::{luks, plan};

const T_LSBLK: Duration = Duration::from_secs(10);
const T_SMART: Duration = Duration::from_secs(30);
const T_MDADM: Duration = Duration::from_secs(15);
const T_BTRFS: Duration = Duration::from_secs(60);
const T_CRYPT: Duration = Duration::from_secs(10);
const T_LVM: Duration = Duration::from_secs(15);

#[derive(Debug, Clone, PartialEq)]
pub enum StorageError {
    /// A required tool failed (lsblk): the view cannot be built.
    Tool(String),
    NotFound(String),
    /// The disk has no serial number: what follows a drive (SMART acknowledgements) cannot.
    NoSerial(String),
    /// Several attached disks report the same serial number: it does not identify a drive.
    DuplicateSerial(String),
    /// SMART could not be read now (standby, smartctl failed): the message says which.
    Unreadable(String),
}

impl std::fmt::Display for StorageError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            StorageError::Tool(m) => write!(f, "{m}"),
            StorageError::NotFound(m) => write!(f, "{m}: not found"),
            StorageError::NoSerial(m) => write!(
                f,
                "{m} reports no serial number: its SMART warnings cannot be marked as seen"
            ),
            StorageError::DuplicateSerial(m) => write!(
                f,
                "{m} reports the same serial number as another attached disk (common with USB \
                 bridges): it cannot be told apart, so its SMART warnings cannot be marked as seen"
            ),
            StorageError::Unreadable(m) => write!(f, "{m}"),
        }
    }
}

#[derive(Debug, Clone)]
struct MdCache {
    read_ms: u64,
    /// What `/proc/mdstat` and sysfs said of the array when it was read ([`md_state_key`]).
    state: String,
    /// Both reads answered. A read with a part missing (a timeout while a member spins up,
    /// a passing mdadm error) is tried again after `detail_max_age`, never kept for
    /// [`MD_UNCHANGED_MAX_AGE_MS`], and the array is shown stale meanwhile.
    complete: bool,
    export: Option<Export>,
    detail: Option<Detail>,
}

/// `mdadm --detail` reads every member's superblock from the disk (O_DIRECT: 2 reads per
/// call, never from the page cache): read again only when the kernel's view of the array
/// changed, else at most this often. A read every few minutes kept the disks from ever
/// reaching their spin-down delay.
const MD_UNCHANGED_MAX_AGE_MS: u64 = 24 * 3_600_000;

/// The kernel's view of an array (memory only: mdstat and sysfs) that a new `mdadm --detail`
/// would reflect: its state, members, sync, degraded count, errors. `array_state` is left out
/// (it flips between clean and active with every write).
fn md_state_key(st: &md::StatArray, sys: &md::SysMd) -> String {
    let mut members: Vec<_> = sys.members.iter().collect();
    members.sort_by(|a, b| a.0.cmp(b.0));
    let sync = st.sync.as_ref().map(|s| (s.action.clone(), s.waiting.clone()));
    format!(
        "{}|{}|{}|{:?}|{:?}|{:?}|{:?}|{:?}|{:?}|{:?}|{:?}|{:?}|{:?}",
        st.active,
        st.read_only,
        st.level,
        st.members,
        st.map,
        st.raid_disks,
        st.working,
        sync,
        sys.degraded,
        sys.sync_action,
        sys.reshape_position,
        sys.component_size,
        members
    )
}

#[derive(Debug, Clone)]
struct FsCache {
    read_ms: u64,
    usage: Option<Usage>,
    /// `btrfs device usage` of a filesystem of several devices (or one missing a device).
    dev_usage: Vec<crate::btrfs_repair::DevUsage>,
    subvolumes: Vec<Subvolume>,
    readonly: HashSet<u64>,
}

#[derive(Default)]
struct Cache {
    smart: HashMap<String, SmartEntry>,
    /// Disks smartctl found without SMART: kernel name → (serial, when, ms). Asked again
    /// only after [`Storage::smart_max_age`].
    no_smart: HashMap<String, (String, u64)>,
    md: HashMap<String, MdCache>,
    fs: HashMap<String, FsCache>,
    /// LVM reports by physical volume set (comma-joined device paths): (when, report).
    /// By set of physical volumes: when read, the lsblk shape it was read with, the report.
    lvm: HashMap<String, (u64, String, crate::lvm::LvmReport)>,
    /// The last full inventory and when it was taken (ms): shared by the list views, the
    /// tree and the planners for [`Storage::inventory_max_age`].
    inventory: Option<(u64, Arc<Inventory>)>,
}

pub struct Storage {
    host: Arc<dyn Host>,
    /// SMART is read at most this often per disk (and never from a disk in standby).
    pub smart_max_age: Duration,
    /// `mdadm --detail` and the btrfs usage/subvolume walk are refreshed at most this often.
    pub detail_max_age: Duration,
    /// A full inventory (lsblk, power checks, mdstat, btrfs) is reused this long.
    pub inventory_max_age: Duration,
    /// Attached loop devices count as disks: tests of the write side on loop files only.
    pub loop_disks: bool,
    /// Thinnest flexible RAID tier ([`crate::flex::tiers::MIN_TIER`]; smaller on loop files).
    pub min_tier: u64,
    cache: Mutex<Cache>,
    /// SMART reasons marked as seen, per drive (memory only until opened on a file).
    acks: AckStore,
    /// The recorded volumes (`storage.volumes`), set by rynasd after each change: the
    /// flexible RAID detection checks every tier is recorded.
    records: Mutex<Option<Vec<VolumeRecord>>>,
    /// USB `(vendor, product)` ids of the machine's own boot flash: the core list
    /// ([`BOOT_FLASH_USB_IDS`]) and what the hardware modules add.
    boot_flash_ids: Mutex<Vec<(String, String)>>,
}

fn asleep(p: PowerState) -> bool {
    matches!(p, PowerState::Standby | PowerState::Sleep)
}

/// What identifies a drive for its SMART acknowledgements.
fn drive_id(d: &BlockDev) -> DriveId<'_> {
    DriveId {
        serial: d.serial.as_deref().unwrap_or_default(),
        model: d.model.as_deref().unwrap_or_default(),
        wwn: d.wwn.as_deref(),
    }
}

/// Serial numbers reported by more than one attached disk (cheap USB bridges and SSDs): they
/// do not tell drives apart, so such disks get no acknowledgements.
pub fn duplicate_serials(g: &BlockGraph) -> HashSet<String> {
    let mut seen = HashSet::new();
    let mut dups = HashSet::new();
    for d in g.disks() {
        if let Some(s) = d.serial.as_deref().filter(|s| !s.is_empty())
            && !seen.insert(s)
        {
            dups.insert(s.to_string());
        }
    }
    dups
}

impl Storage {
    pub fn new(host: Arc<dyn Host>) -> Self {
        Self {
            host,
            smart_max_age: Duration::from_secs(600),
            detail_max_age: Duration::from_secs(60),
            inventory_max_age: Duration::from_secs(5),
            loop_disks: false,
            min_tier: crate::flex::tiers::MIN_TIER,
            cache: Mutex::new(Cache::default()),
            acks: AckStore::memory(),
            records: Mutex::new(None),
            boot_flash_ids: Mutex::new(
                BOOT_FLASH_USB_IDS
                    .iter()
                    .map(|(v, p)| (v.to_string(), p.to_string()))
                    .collect(),
            ),
        }
    }

    /// Adds the boot flash USB ids of the hardware modules to the core list: such a disk is a
    /// system disk ([`inventory::mark_boot_flash`]).
    pub fn add_boot_flash_ids(&self, ids: &[(String, String)]) {
        {
            let mut cur = self.boot_flash_ids.lock().unwrap();
            for (v, p) in ids {
                if !inventory::usb_id_matches(&cur, v, p) {
                    cur.push((v.to_lowercase(), p.to_lowercase()));
                }
            }
        }
        self.cache.lock().unwrap().inventory = None;
    }

    /// The USB `(vendor, product)` of the device a disk hangs off: the first directory up its
    /// physical sysfs path with `idVendor` and `idProduct`. None for a disk not on USB.
    fn usb_id(&self, kname: &str) -> Option<(String, String)> {
        let mut dir = self.host.canonical(&format!("/sys/block/{kname}/device"))?;
        for _ in 0..8 {
            let cut = dir.rfind('/').filter(|i| *i > 0)?;
            dir.truncate(cut);
            if let (Some(v), Some(p)) = (
                self.host.read(&format!("{dir}/idVendor")),
                self.host.read(&format!("{dir}/idProduct")),
            ) {
                return Some((v.trim().to_string(), p.trim().to_string()));
            }
        }
        None
    }

    /// The disk is the machine's own boot flash (by its USB ids).
    fn is_boot_flash(&self, kname: &str) -> bool {
        self.usb_id(kname).is_some_and(|(v, p)| {
            inventory::usb_id_matches(&self.boot_flash_ids.lock().unwrap(), &v, &p)
        })
    }

    /// The recorded volumes (`storage.volumes`): the next inventory checks the flexible RAID
    /// tiers against them and hands them to the planners.
    pub fn set_records(&self, records: Vec<VolumeRecord>) {
        *self.records.lock().unwrap() = Some(records);
        self.cache.lock().unwrap().inventory = None;
    }

    /// The SMART acknowledgements ([`crate::health_ack`]); rynasd opens them on a file.
    pub fn health_acks(&self) -> &AckStore {
        &self.acks
    }

    /// The acknowledgements of a disk; none for a serial that more than one attached disk
    /// reports (`dups`, see [`duplicate_serials`]): it does not identify a drive.
    fn acks_for(&self, d: &BlockDev, dups: &HashSet<String>) -> Option<DiskAcks> {
        let id = drive_id(d);
        if dups.contains(id.serial) {
            return None;
        }
        self.acks.for_disk(id)
    }

    /// A whole, real disk by kernel name.
    fn disk_dev<'g>(&self, g: &'g BlockGraph, name: &str) -> Result<&'g BlockDev, StorageError> {
        g.get(name)
            .filter(|d| d.is_disk() && !crate::lsblk::is_virtual_disk(&d.kname))
            .ok_or_else(|| StorageError::NotFound(name.to_string()))
    }

    /// A disk whose acknowledgements can follow it: a serial number of its own.
    fn ack_target<'g>(&self, g: &'g BlockGraph, name: &str) -> Result<&'g BlockDev, StorageError> {
        let d = self.disk_dev(g, name)?;
        let serial = d.serial.as_deref().unwrap_or_default();
        if serial.is_empty() {
            return Err(StorageError::NoSerial(name.to_string()));
        }
        if duplicate_serials(g).contains(serial) {
            return Err(StorageError::DuplicateSerial(name.to_string()));
        }
        Ok(d)
    }

    /// `POST /api/v1/storage/disks/{name}/health-ack`: marks as seen the acknowledgeable
    /// SMART reasons the administrator saw (`seen`: code → count on the page). SMART is read
    /// again and each code records the lower of the seen and the current count, so errors
    /// that came after the page was loaded keep warning. Errors, each with its own message:
    /// no serial or a serial shared by several attached disks (acknowledgements follow the
    /// drive), the disk in standby (never woken), no new reading (smartctl failed or gave
    /// nothing). `Ok` with nothing recorded when no seen code is acknowledgeable now.
    pub fn acknowledge_health(
        &self,
        name: &str,
        by: &str,
        seen: &[HealthAckCode],
    ) -> Result<HealthAckResult, StorageError> {
        let g = self.graph()?;
        let d = self.ack_target(&g, name)?;
        let mut power = self.power_of(d);
        if asleep(power) {
            return Err(StorageError::Unreadable(format!(
                "{name} is in standby: read its SMART data first (this wakes it), then mark the warnings as seen"
            )));
        }
        let before = self.host.now_ms();
        let smart = self.smart_for(d, &mut power, true);
        if asleep(power) {
            return Err(StorageError::Unreadable(format!(
                "{name} went to standby before SMART could be read: try again"
            )));
        }
        let Some(e) = smart.filter(|e| e.data.info.read_ms >= before) else {
            return Err(StorageError::Unreadable(format!(
                "{name}: no new SMART reading (smartctl failed or gave no data), so the current counts are unknown"
            )));
        };
        let reasons = smart::verdict(&e.data.info, disk_kind(d)).1;
        let o = self
            .acks
            .acknowledge(drive_id(d), &reasons, seen, by, self.host.now_ms())
            .map_err(|e| StorageError::Tool(format!("SMART acknowledgements not saved: {e}")))?;
        // the list views come from the inventory: build it again with the new verdict
        self.cache.lock().unwrap().inventory = None;
        Ok(HealthAckResult {
            disk: name.to_string(),
            serial: e.serial,
            acknowledged: o.recorded,
            grew: o.grew,
        })
    }

    /// `DELETE /api/v1/storage/disks/{name}/health-ack`: forgets what the disk marked as
    /// seen; `false` when there was nothing.
    pub fn clear_health_acks(&self, name: &str) -> Result<bool, StorageError> {
        let g = self.graph()?;
        let d = self.ack_target(&g, name)?;
        let cleared = self
            .acks
            .clear(drive_id(d))
            .map_err(|e| StorageError::Tool(format!("SMART acknowledgements not saved: {e}")))?;
        self.cache.lock().unwrap().inventory = None;
        Ok(cleared)
    }

    fn run(&self, prog: &str, args: &[&str], t: Duration) -> Option<CmdOutput> {
        match self.host.run(prog, args, t) {
            Ok(o) => Some(o),
            Err(e) => {
                tracing::debug!("{prog} {args:?}: {e}");
                None
            }
        }
    }

    /// stdout of a command that must succeed.
    fn run_ok(&self, prog: &str, args: &[&str], t: Duration) -> Option<String> {
        let o = self.run(prog, args, t)?;
        if o.success() {
            Some(o.stdout)
        } else {
            tracing::debug!("{prog} {args:?}: exit {:?}: {}", o.status, o.stderr.trim());
            None
        }
    }

    pub fn graph(&self) -> Result<BlockGraph, StorageError> {
        let out = self
            .run_ok("lsblk", LSBLK_ARGS, T_LSBLK)
            .ok_or_else(|| StorageError::Tool("lsblk failed".into()))?;
        let mut g = BlockGraph::parse(&out).map_err(StorageError::Tool)?;
        host_mountpoints(&mut g, &self.mounts());
        if self.loop_disks {
            g.promote_loops();
        }
        Ok(g)
    }

    /// Forgets the cached inventory and the md/btrfs details after a change made by rynas
    /// (the next view reads the system again). SMART stays cached.
    pub fn invalidate(&self) {
        let mut c = self.cache.lock().unwrap();
        c.inventory = None;
        c.md.clear();
        c.fs.clear();
        c.lvm.clear();
    }

    /// Re-reads APM and write cache of the ATA disks after the disk settings were applied
    /// (`smartctl -n standby -g apm -g wcache`, no SMART data), so the views show the new
    /// values at once instead of after the next SMART read. Only disks with cached SMART are
    /// read (the others get a full read on their next view), and never a disk that sleeps:
    /// its power mode is checked first and smartctl gives up by itself if it went to sleep
    /// meanwhile. Returns the disks that were read.
    pub fn refresh_disk_settings(&self) -> Vec<String> {
        let Ok(g) = self.graph() else {
            return Vec::new();
        };
        let cached: HashSet<String> = self.cache.lock().unwrap().smart.keys().cloned().collect();
        let disks: Vec<&BlockDev> = g
            .disks()
            .into_iter()
            .filter(|d| cached.contains(&d.kname) && disk_kind(d) != DiskKind::Nvme)
            .collect();
        // every disk at once (each smartctl waits on its own drive)
        let mut read: Vec<String> = std::thread::scope(|s| {
            let handles: Vec<_> = disks
                .iter()
                .map(|d| {
                    s.spawn(move || {
                        if asleep(self.power_of(d)) {
                            return None;
                        }
                        let mut args = smart::SETTINGS_ARGS.to_vec();
                        args.push(&d.path);
                        let out = self.run("smartctl", &args, T_SMART)?;
                        let smart::SettingsRead::Data { apm, write_cache } = smart::parse_settings(&out.stdout) else {
                            return None;
                        };
                        let mut c = self.cache.lock().unwrap();
                        let e = c.smart.get_mut(&d.kname)?;
                        e.data.apm = apm;
                        e.data.write_cache = write_cache;
                        Some(d.kname.clone())
                    })
                })
                .collect();
            handles.into_iter().filter_map(|h| h.join().ok().flatten()).collect()
        });
        read.sort();
        // the list views come from the inventory: build it again with the new values
        self.cache.lock().unwrap().inventory = None;
        read
    }

    /// The machine the storage runs on.
    pub fn host(&self) -> &Arc<dyn Host> {
        &self.host
    }

    fn mounts(&self) -> Vec<Mount> {
        parse_mountinfo(&crate::mounts::read_host_mountinfo(|p| self.host.read(p)))
    }

    fn power_of(&self, d: &BlockDev) -> PowerState {
        if disk_kind(d) == DiskKind::Nvme {
            return PowerState::Active;
        }
        self.host.ata_power(&d.path).unwrap_or(PowerState::Unknown)
    }

    fn zoned(&self, kname: &str) -> bool {
        self.host
            .read(&format!("/sys/block/{kname}/queue/zoned"))
            .is_some_and(|z| {
                let z = z.trim();
                !z.is_empty() && z != "none"
            })
    }

    /// SMART for a disk: from the cache when fresh or when the disk sleeps, else from
    /// smartctl (which still checks the power mode itself). Updates `power` with what
    /// smartctl saw. `force` reads again even when the cache is fresh (still never a sleeping
    /// disk: then the cached reading is the latest one).
    fn smart_for(&self, d: &BlockDev, power: &mut PowerState, force: bool) -> Option<SmartEntry> {
        let now = self.host.now_ms();
        let serial = d.serial.clone().unwrap_or_default();
        let cached = {
            let c = self.cache.lock().unwrap();
            c.smart
                .get(&d.kname)
                .filter(|e| e.serial == serial)
                .cloned()
        };
        if !force
            && let Some(c) = &cached
            && now.saturating_sub(c.data.info.read_ms) < self.smart_max_age.as_millis() as u64
        {
            return cached;
        }
        if asleep(*power) {
            return cached;
        }
        if cached.is_none() && !force && self.smart_unsupported(d) {
            return None;
        }
        let nvme = disk_kind(d) == DiskKind::Nvme;
        let mut args: Vec<&str> = smart::smartctl_args(nvme).to_vec();
        args.push(&d.path);
        let out = self.run("smartctl", &args, T_SMART)?;
        match smart::parse(&out.stdout, now) {
            SmartRead::Data(data) => {
                if *power == PowerState::Unknown {
                    *power = PowerState::Active;
                }
                let e = SmartEntry {
                    data: *data,
                    serial,
                };
                let mut c = self.cache.lock().unwrap();
                c.no_smart.remove(&d.kname);
                c.smart.insert(d.kname.clone(), e.clone());
                Some(e)
            }
            SmartRead::Asleep(p) => {
                *power = p;
                cached
            }
            SmartRead::Unsupported(m) => {
                tracing::debug!("smartctl {}: no SMART: {m}", d.path);
                let mut c = self.cache.lock().unwrap();
                c.smart.remove(&d.kname);
                c.no_smart.insert(d.kname.clone(), (serial, now));
                None
            }
            SmartRead::Failed(m) => {
                tracing::debug!("smartctl {}: {m}", d.path);
                cached
            }
        }
    }

    /// smartctl found no SMART on this disk (the same drive) within [`Self::smart_max_age`].
    fn smart_unsupported(&self, d: &BlockDev) -> bool {
        let now = self.host.now_ms();
        let serial = d.serial.as_deref().unwrap_or_default();
        self.cache
            .lock()
            .unwrap()
            .no_smart
            .get(&d.kname)
            .is_some_and(|(s, at)| {
                s == serial
                    && now.saturating_sub(*at) < self.smart_max_age.as_millis() as u64
            })
    }

    /// The summary of a disk with what only the service knows (no SMART at all).
    #[allow(clippy::too_many_arguments)]
    fn summary_of(
        &self,
        d: &BlockDev,
        g: &BlockGraph,
        smart: Option<&SmartEntry>,
        acks: Option<&DiskAcks>,
        power: PowerState,
        now: u64,
        zoned: bool,
    ) -> DiskSummary {
        let mut s = inventory::summary(d, g, smart, acks, power, now, zoned);
        s.smart_unsupported = smart.is_none() && self.smart_unsupported(d);
        if self.is_boot_flash(&d.kname) {
            inventory::mark_boot_flash(&mut s);
        }
        s
    }

    fn summaries(&self, g: &BlockGraph) -> Vec<(DiskSummary, Option<SmartEntry>)> {
        let disks = g.disks();
        let now = self.host.now_ms();
        let dups = duplicate_serials(g);
        let dups = &dups;
        std::thread::scope(|s| {
            let handles: Vec<_> = disks
                .iter()
                .map(|d| {
                    s.spawn(move || {
                        let mut power = self.power_of(d);
                        let smart = self.smart_for(d, &mut power, false);
                        let zoned = self.zoned(&d.kname);
                        let acks = self.acks_for(d, dups);
                        (
                            self.summary_of(d, g, smart.as_ref(), acks.as_ref(), power, now, zoned),
                            smart,
                        )
                    })
                })
                .collect();
            handles.into_iter().filter_map(|h| h.join().ok()).collect()
        })
    }

    /// A disk under the filesystem mounted at `mountpoint` (every member of a multi-device
    /// btrfs, through md and LUKS) is in standby or asleep. Reads only lsblk (sysfs),
    /// mountinfo and the ATA power mode: it never wakes a disk. `false` when the mount or
    /// the disks are unknown.
    pub fn mount_asleep(&self, mountpoint: &str) -> bool {
        let mounts = self.mounts();
        let Some(m) = mounts.iter().rev().find(|m| m.mountpoint == mountpoint) else {
            return false;
        };
        let Ok(g) = self.graph() else { return false };
        let Some(src) = g.find(&m.source) else {
            return false;
        };
        let mut devs = vec![src.kname.clone()];
        if src.fstype.as_deref() == Some("btrfs")
            && let Some(u) = &src.uuid
        {
            devs.extend(g.with_fs_uuid(u).into_iter().map(|d| d.kname.clone()));
        }
        devs.iter()
            .flat_map(|d| self.data_disks_under(&g, d))
            .filter_map(|k| g.get(&k))
            .any(|d| asleep(self.power_of(d)))
    }

    /// The rotational disks under the filesystem mounted at `mountpoint` (every member of a
    /// multi-device btrfs, every tier of a flexible RAID, hot spares included), kernel names.
    /// Reads lsblk (sysfs) and mountinfo only. Empty when the mount is unknown.
    pub fn mount_hdds(&self, mountpoint: &str) -> Vec<String> {
        let mounts = self.mounts();
        let Some(m) = mounts.iter().rev().find(|m| m.mountpoint == mountpoint) else {
            return Vec::new();
        };
        let Ok(g) = self.graph() else { return Vec::new() };
        let Some(src) = g.find(&m.source) else {
            return Vec::new();
        };
        let mut devs = vec![src.kname.clone()];
        if src.fstype.as_deref() == Some("btrfs")
            && let Some(u) = &src.uuid
        {
            devs.extend(g.with_fs_uuid(u).into_iter().map(|d| d.kname.clone()));
        }
        let mut out: Vec<String> = devs
            .iter()
            .flat_map(|d| g.disks_under(d))
            .filter(|k| g.get(k).is_some_and(|d| d.rotational))
            .collect();
        out.sort();
        out.dedup();
        out
    }

    /// The disks holding the data of `kname`: [`BlockGraph::disks_under`] without the hot
    /// spares and failed members of the md arrays on the way (sysfs member state): they hold
    /// nothing anyone reads and may sleep for good, which would keep the volume "asleep".
    fn data_disks_under(&self, g: &BlockGraph, kname: &str) -> Vec<String> {
        let mut out = Vec::new();
        let mut stack = vec![kname.to_string()];
        let mut seen = HashSet::new();
        while let Some(k) = stack.pop() {
            if !seen.insert(k.clone()) {
                continue;
            }
            let Some(d) = g.get(&k) else { continue };
            if d.is_disk() {
                out.push(k);
                continue;
            }
            let idle: HashSet<String> = if d.is_md() {
                md::read_sysfs(self.host.as_ref(), &d.kname)
                    .members
                    .into_iter()
                    .filter(|(_, (state, _, _))| state.split(',').any(|s| s == "spare" || s == "faulty"))
                    .map(|(m, _)| m)
                    .collect()
            } else {
                HashSet::new()
            };
            stack.extend(d.parents.iter().filter(|p| !idle.contains(*p)).cloned());
        }
        out.sort();
        out.dedup();
        out
    }

    /// `GET /api/v1/storage/disks`
    pub fn disks(&self) -> Result<Vec<DiskSummary>, StorageError> {
        let g = self.graph()?;
        Ok(self.summaries(&g).into_iter().map(|(s, _)| s).collect())
    }

    /// `GET /api/v1/storage/disks/{name}`
    pub fn disk(&self, name: &str) -> Result<DiskDetail, StorageError> {
        let g = self.graph()?;
        let d = g
            .get(name)
            .filter(|d| d.is_disk() && !crate::lsblk::is_virtual_disk(&d.kname))
            .ok_or_else(|| StorageError::NotFound(name.to_string()))?;
        let now = self.host.now_ms();
        let mut power = self.power_of(d);
        let smart = self.smart_for(d, &mut power, false);
        let acks = self.acks_for(d, &duplicate_serials(&g));
        let summary = self.summary_of(
            d,
            &g,
            smart.as_ref(),
            acks.as_ref(),
            power,
            now,
            self.zoned(name),
        );

        let mut ti = TuningInput {
            kind: summary.kind,
            transport: summary.transport.clone(),
            temperature_c: summary.temperature_c,
            ..Default::default()
        };
        tuning::read_sysfs(self.host.as_ref(), name, &mut ti);
        if let Some(e) = &smart {
            ti.write_cache = e.data.write_cache;
            ti.apm = e.data.apm;
            ti.smart_read = true;
            let i = &e.data.info;
            ti.power_on_hours = i.power_on_hours;
            ti.load_cycles = i.attributes.iter().find(|a| a.id == 193).map(|a| a.raw);
        }
        let above = g.above(name);
        // md members and btrfs (on the disk or a partition) read ahead on their own device
        ti.stacked = above.iter().any(|x| x.kind.starts_with("raid") || x.kind == "linear")
            || g.get(name)
                .into_iter()
                .chain(above.iter().copied())
                .any(|x| x.fstype.as_deref() == Some("btrfs"));
        // an encrypted mapping that drops discards blocks TRIM for the whole stack
        ti.crypt_blocks_discard = above.iter().any(|x| {
            x.kind == "crypt"
                && self
                    .host
                    .read(&format!("/sys/block/{}/queue/discard_max_bytes", x.kname))
                    .and_then(|s| s.trim().parse::<u64>().ok())
                    == Some(0)
        });
        let mut on_disk: HashSet<String> = g.above(name).iter().map(|x| x.kname.clone()).collect();
        on_disk.insert(name.to_string());
        ti.online_discard = self.mounts().iter().any(|m| {
            g.find(&m.source)
                .is_some_and(|b| on_disk.contains(&b.kname))
                && m.options
                    .iter()
                    .any(|o| o == "discard" || o.starts_with("discard="))
        });
        ti.under_parity_raid = g
            .above(name)
            .iter()
            .any(|x| matches!(x.kind.as_str(), "raid4" | "raid5" | "raid6"));
        Ok(DiskDetail {
            settings: tuning::checks(&ti),
            partitions: inventory::partitions(&g, name),
            smart: smart.map(|e| e.data.info),
            summary,
            standby: None,
        })
    }

    fn arrays_with(&self, g: &BlockGraph) -> Vec<MdArray> {
        let stat = md::parse_mdstat(&self.host.read("/proc/mdstat").unwrap_or_default());
        let now = self.host.now_ms();
        let max_age = self.detail_max_age.as_millis() as u64;
        stat.iter()
            .map(|st| {
                let sys = md::read_sysfs(self.host.as_ref(), &st.name);
                let member_disks: HashSet<String> = st
                    .members
                    .iter()
                    .flat_map(|m| g.disks_under(&m.device))
                    .collect();
                let sleeping = member_disks
                    .iter()
                    .filter_map(|d| g.get(d))
                    .any(|d| asleep(self.power_of(d)));
                let cached = self.cache.lock().unwrap().md.get(&st.name).cloned();
                let state = md_state_key(st, &sys);
                // young, or nothing changed for the kernel since it was read (a sync in
                // progress changes the key at every pass: then the detail follows it)
                let fresh = cached.as_ref().is_some_and(|c| {
                    let age = now.saturating_sub(c.read_ms);
                    age < max_age || (c.complete && c.state == state && st.sync.is_none() && age < MD_UNCHANGED_MAX_AGE_MS)
                });
                let mut stale = false;
                let entry = if fresh || !st.active {
                    cached
                } else if sleeping {
                    stale = true;
                    cached
                } else {
                    let dev = format!("/dev/{}", st.name);
                    let export = self
                        .run_ok("mdadm", &["--detail", "--export", &dev], T_MDADM)
                        .map(|s| md::parse_export(&s));
                    let detail = self
                        .run_ok("mdadm", &["--detail", &dev], T_MDADM)
                        .map(|s| md::parse_detail(&s));
                    // a part that did not answer keeps what the last read had
                    let complete = export.is_some() && detail.is_some();
                    let c = MdCache {
                        read_ms: now,
                        state,
                        complete,
                        export: export.or_else(|| cached.as_ref().and_then(|p| p.export.clone())),
                        detail: detail.or_else(|| cached.as_ref().and_then(|p| p.detail.clone())),
                    };
                    self.cache
                        .lock()
                        .unwrap()
                        .md
                        .insert(st.name.clone(), c.clone());
                    Some(c)
                };
                let disk_of = |dev: &str| g.disks_under(dev).into_iter().next();
                // the last read had a part missing: what is shown is older
                let stale = stale || entry.as_ref().is_some_and(|c| !c.complete);
                md::build(
                    st,
                    &sys,
                    entry.as_ref().and_then(|c| c.export.as_ref()),
                    entry.as_ref().and_then(|c| c.detail.as_ref()),
                    stale,
                    &disk_of,
                )
            })
            .collect()
    }

    /// `GET /api/v1/storage/arrays`
    pub fn arrays(&self) -> Result<Vec<MdArray>, StorageError> {
        let g = self.graph()?;
        Ok(self.arrays_with(&g))
    }

    fn filesystems_with(&self, g: &BlockGraph, mounts: &[Mount]) -> Vec<BtrfsFilesystem> {
        // --mounted: no scan of unmounted devices (that would read every disk)
        let Some(show) = self.run_ok(
            "btrfs",
            &["filesystem", "show", "--mounted", "--raw"],
            T_BTRFS,
        ) else {
            return Vec::new();
        };
        let now = self.host.now_ms();
        let max_age = self.detail_max_age.as_millis() as u64;
        btrfs::parse_show(&show)
            .iter()
            .map(|sh| {
                // all the names a device may have in mountinfo
                let mut sources: Vec<String> = Vec::new();
                let mut disks: HashSet<String> = HashSet::new();
                for d in &sh.devices {
                    sources.push(d.path.clone());
                    if let Some(b) = g.find(&d.path) {
                        sources.push(b.path.clone());
                        sources.push(format!("/dev/{}", b.kname));
                        if b.kind == "crypt" {
                            sources.push(format!("/dev/mapper/{}", b.name));
                        }
                        disks.extend(g.disks_under(&b.kname));
                    }
                }
                let main = inventory::fs_mounts(mounts, &sources)
                    .first()
                    .map(|m| m.mountpoint.clone());
                let sleeping = disks
                    .iter()
                    .filter_map(|d| g.get(d))
                    .any(|d| asleep(self.power_of(d)));
                let mut stats = None;
                let mut scrub = None;
                let mut stale = false;
                let mut cache_entry = self.cache.lock().unwrap().fs.get(&sh.uuid).cloned();
                if let Some(mnt) = &main {
                    // in-memory counters and the scrub status file: safe while disks sleep
                    stats = self
                        .run_ok("btrfs", &["device", "stats", mnt], T_BTRFS)
                        .map(|s| btrfs::parse_device_stats(&s));
                    scrub = self
                        .run_ok("btrfs", &["scrub", "status", "--raw", mnt], T_BTRFS)
                        .map(|s| {
                            let mut st = btrfs::parse_scrub(&s);
                            // btrfs prints the start in the system zone (its environment is cleared)
                            st.started_ms = st
                                .started
                                .as_deref()
                                .and_then(|t| btrfs::ctime_ms(t, &rynas_tz::system_tz()));
                            st
                        });
                    let fresh = cache_entry
                        .as_ref()
                        .is_some_and(|c| now.saturating_sub(c.read_ms) < max_age);
                    if !fresh {
                        if sleeping {
                            stale = true;
                        } else {
                            let usage = self
                                .run_ok("btrfs", &["filesystem", "usage", "-b", mnt], T_BTRFS)
                                .map(|s| btrfs::parse_usage(&s));
                            let mut args = btrfs::SUBVOL_LIST_ARGS.to_vec();
                            args.push(mnt);
                            let subvolumes = self
                                .run_ok("btrfs", &args, T_BTRFS)
                                .map(|s| btrfs::parse_subvolume_list(&s))
                                .unwrap_or_default();
                            let readonly = self
                                .run_ok("btrfs", &["subvolume", "list", "-r", mnt], T_BTRFS)
                                .map(|s| btrfs::readonly_ids(&s))
                                .unwrap_or_default();
                            // several devices: what each holds, for the repair facts
                            let dev_usage = if sh.devices.len() > 1 || sh.missing {
                                self.run_ok("btrfs", &["device", "usage", "-b", mnt], T_BTRFS)
                                    .map(|s| crate::btrfs_repair::parse_device_usage(&s))
                                    .unwrap_or_default()
                            } else {
                                Vec::new()
                            };
                            let c = FsCache {
                                read_ms: now,
                                usage,
                                dev_usage,
                                subvolumes,
                                readonly,
                            };
                            self.cache
                                .lock()
                                .unwrap()
                                .fs
                                .insert(sh.uuid.clone(), c.clone());
                            cache_entry = Some(c);
                        }
                    }
                }
                let parts = FsParts {
                    show: Some(sh),
                    usage: cache_entry.as_ref().and_then(|c| c.usage.as_ref()),
                    stats: stats.as_ref(),
                    subvolumes: cache_entry
                        .as_ref()
                        .map(|c| c.subvolumes.clone())
                        .unwrap_or_default(),
                    readonly: cache_entry
                        .as_ref()
                        .map(|c| c.readonly.clone())
                        .unwrap_or_default(),
                    scrub,
                    quota: btrfs::quota_mode(self.host.as_ref(), &sh.uuid),
                };
                let mut f = inventory::build_filesystem(
                    &sh.uuid,
                    sh.label.clone(),
                    &sources,
                    mounts,
                    parts,
                    cache_entry.as_ref().map(|c| c.read_ms).unwrap_or(now),
                );
                f.stale = stale;
                if f.devices.len() > 1 || f.devices.iter().any(|d| d.missing) {
                    let du = cache_entry.as_ref().map(|c| c.dev_usage.as_slice()).unwrap_or_default();
                    f.repair = crate::btrfs_repair::repair_of(&f, du);
                }
                f
            })
            .collect()
    }

    /// The configured btrfs volumes (`/etc/fstab`, mount point `/<label>`) that are not
    /// mounted because devices are missing ([`crate::btrfs_repair::unmounted_filesystem`]).
    /// The superblocks of the members present are read only while no disk under them sleeps.
    fn unmounted_with(&self, g: &BlockGraph, mounts: &[Mount], mounted: &[BtrfsFilesystem]) -> Vec<BtrfsFilesystem> {
        use crate::btrfs_repair::{parse_dump_super, parse_fstab, unmounted, unmounted_filesystem};
        let Some(fstab) = self.host.read("/etc/fstab") else { return Vec::new() };
        unmounted(&parse_fstab(&fstab), g, mounts, mounted)
            .iter()
            .filter_map(|u| {
                let sleeping = u
                    .present
                    .iter()
                    .flat_map(|(k, _)| g.disks_under(k))
                    .filter_map(|d| g.get(&d))
                    .any(|d| asleep(self.power_of(d)));
                let supers: Option<Vec<(String, crate::btrfs_repair::Super)>> = (!sleeping && !u.present.is_empty()).then(|| {
                    u.present
                        .iter()
                        .filter_map(|(_, path)| {
                            let s = self.run_ok("btrfs", &["inspect-internal", "dump-super", path], T_BTRFS)?;
                            parse_dump_super(&s).filter(|x| x.fsid.eq_ignore_ascii_case(&u.uuid)).map(|x| (path.clone(), x))
                        })
                        .collect()
                });
                unmounted_filesystem(u, supers.as_deref())
            })
            .collect()
    }

    /// `GET /api/v1/storage/filesystems`
    pub fn filesystems(&self) -> Result<Vec<BtrfsFilesystem>, StorageError> {
        let g = self.graph()?;
        let mounts = self.mounts();
        let mut v = self.filesystems_with(&g, &mounts);
        let unmounted = self.unmounted_with(&g, &mounts, &v);
        v.extend(unmounted);
        Ok(v)
    }

    /// Everything at once, from a single lsblk run.
    pub fn inventory(&self) -> Result<Inventory, StorageError> {
        let graph = self.graph()?;
        let mounts = self.mounts();
        let disks = self.summaries(&graph).into_iter().map(|(s, _)| s).collect();
        let arrays = self.arrays_with(&graph);
        let mut filesystems = self.filesystems_with(&graph, &mounts);
        let unmounted = self.unmounted_with(&graph, &mounts, &filesystems);
        filesystems.extend(unmounted);
        let (lvm, lvm_stale) = self.lvm_with(&graph);
        let mut inv = Inventory {
            graph,
            disks,
            arrays,
            filesystems,
            mounts,
            lvm,
            lvm_stale,
            flex: Vec::new(),
            records: self.records.lock().unwrap().clone(),
            min_tier: self.min_tier,
            lvm_missing: !self.host.has_lvm(),
        };
        inv.flex = crate::flex::detect::detect(&inv, inv.records.as_deref(), self.min_tier);
        Ok(inv)
    }

    /// The LVM reports of the logical volumes built only on md arrays (the flexible RAID
    /// candidates), one set of physical volumes at a time and restricted to it. Like
    /// `mdadm --detail`: refreshed at most every [`Storage::detail_max_age`], never while a
    /// disk under those arrays sleeps (the last report is kept, its devices listed as stale).
    fn lvm_with(&self, g: &BlockGraph) -> (crate::lvm::LvmReport, Vec<String>) {
        let mut sets: Vec<Vec<&BlockDev>> = Vec::new();
        for lv in g.devs.values().filter(|d| d.kind == "lvm") {
            let mut pvs: Vec<&BlockDev> = lv.parents.iter().filter_map(|p| g.get(p)).collect();
            if pvs.is_empty() || !pvs.iter().all(|p| p.is_md()) {
                continue;
            }
            // a tier array already in the group but not used by the volume yet (a growth
            // stopped before `lvextend`) is not under it in lsblk: without it the group would
            // read as partial
            let disks: HashSet<String> = pvs.iter().flat_map(|p| g.disks_under(&p.kname)).collect();
            for d in g.devs.values() {
                if d.is_md()
                    && d.fstype.as_deref() == Some("LVM2_member")
                    && !pvs.iter().any(|p| p.kname == d.kname)
                    && g.disks_under(&d.kname).iter().any(|x| disks.contains(x))
                {
                    pvs.push(d);
                }
            }
            pvs.sort_by(|a, b| a.kname.cmp(&b.kname));
            if !sets.iter().any(|s| s.iter().map(|d| &d.kname).eq(pvs.iter().map(|d| &d.kname))) {
                sets.push(pvs);
            }
        }
        let now = self.host.now_ms();
        let max_age = self.detail_max_age.as_millis() as u64;
        let mut report = crate::lvm::LvmReport::default();
        let mut stale: Vec<String> = Vec::new();
        for pvs in sets {
            let paths: Vec<String> = pvs.iter().map(|d| d.path.clone()).collect();
            let key = paths.join(",");
            let cached = self.cache.lock().unwrap().lvm.get(&key).cloned();
            // `pvs`/`vgs`/`lvs` read the labels from the disks: again only when lsblk shows a
            // change under these volumes (or rynas changed them: `invalidate`), else daily
            let shape: String = pvs
                .iter()
                .map(|d| format!("{}:{}:{:?};", d.kname, d.size, d.fstype))
                .chain(
                    g.devs
                        .values()
                        .filter(|d| d.kind == "lvm" && d.parents.iter().any(|p| pvs.iter().any(|v| &v.kname == p)))
                        .map(|d| format!("{}:{};", d.kname, d.size)),
                )
                .collect();
            let fresh = cached.as_ref().is_some_and(|(at, s, _)| {
                let age = now.saturating_sub(*at);
                age < max_age || (*s == shape && age < MD_UNCHANGED_MAX_AGE_MS)
            });
            let sleeping = pvs
                .iter()
                .flat_map(|d| g.disks_under(&d.kname))
                .filter_map(|d| g.get(&d))
                .any(|d| asleep(self.power_of(d)));
            let r = if fresh {
                cached.map(|(_, _, r)| r)
            } else if sleeping {
                stale.extend(pvs.iter().map(|d| d.kname.clone()));
                cached.map(|(_, _, r)| r)
            } else {
                let run = |prog: &str| {
                    let args = crate::lvm::args(prog, &paths);
                    let args: Vec<&str> = args.iter().map(String::as_str).collect();
                    self.run_ok(prog, &args, T_LVM)
                };
                let (pv, vg, lv) = (run("pvs"), run("vgs"), run("lvs"));
                let whole = pv.is_some() && vg.is_some() && lv.is_some();
                if !whole {
                    stale.extend(pvs.iter().map(|d| d.kname.clone()));
                }
                let r = crate::lvm::parse(pv.as_deref(), vg.as_deref(), lv.as_deref());
                // a report with a part missing is not kept: served again from the cache it
                // would no longer be marked stale
                if whole {
                    self.cache
                        .lock()
                        .unwrap()
                        .lvm
                        .insert(key, (now, shape, r.clone()));
                }
                Some(r)
            };
            if let Some(r) = r {
                report.extend(r);
            } else {
                stale.extend(pvs.iter().map(|d| d.kname.clone()));
            }
        }
        stale.sort();
        stale.dedup();
        (report, stale)
    }

    /// The cached inventory if it is younger than [`Storage::inventory_max_age`].
    pub fn cached_inventory(&self) -> Option<Arc<Inventory>> {
        let now = self.host.now_ms();
        let max = self.inventory_max_age.as_millis() as u64;
        let c = self.cache.lock().unwrap();
        c.inventory
            .as_ref()
            .filter(|(at, _)| now.saturating_sub(*at) < max)
            .map(|(_, inv)| inv.clone())
    }

    /// The last inventory whatever its age; `None` after [`Storage::invalidate`] or
    /// [`Storage::forget_inventory`] (then it must be read again before it is shown).
    pub fn last_inventory(&self) -> Option<Arc<Inventory>> {
        self.cache.lock().unwrap().inventory.as_ref().map(|(_, inv)| inv.clone())
    }

    /// Forgets the inventory only (a storage event from the kernel: a disk came or went, a
    /// mount changed); the md, btrfs and LVM details keep their own rules (read again when
    /// the kernel's view of them changes), so nothing reads a sleeping disk's superblock.
    pub fn forget_inventory(&self) {
        self.cache.lock().unwrap().inventory = None;
    }

    /// Takes a new inventory and caches it. The caller makes sure only one refresh runs at a
    /// time (single flight: rynasd serialises them behind an async lock).
    pub fn refresh_inventory(&self) -> Result<Arc<Inventory>, StorageError> {
        let inv = Arc::new(self.inventory()?);
        let now = self.host.now_ms();
        self.cache.lock().unwrap().inventory = Some((now, inv.clone()));
        Ok(inv)
    }

    /// The cached inventory, or a new one.
    pub fn current_inventory(&self) -> Result<Arc<Inventory>, StorageError> {
        match self.cached_inventory() {
            Some(i) => Ok(i),
            None => self.refresh_inventory(),
        }
    }

    /// `GET /api/v1/storage/tree`
    pub fn tree(&self) -> Result<StorageTree, StorageError> {
        let inv = self.current_inventory()?;
        Ok(self.tree_of(&inv))
    }

    /// The tree of an inventory, with the details of the open LUKS mappings.
    pub fn tree_of(&self, inv: &Inventory) -> StorageTree {
        let mut t = inventory::tree(inv);
        // the inventory measures only the filesystems rynas manages (btrfs): an ext4/xfs volume,
        // the root among them, read 0 bytes used. Local filesystems, so statvfs cannot hang.
        for v in &mut t.volumes {
            if v.used == 0
                && matches!(v.fstype.as_str(), "ext4" | "xfs")
                && let Some(s) = v.mountpoint.as_deref().and_then(crate::overview::statvfs)
            {
                v.used = s.used;
            }
        }
        // details of the open LUKS mappings (device-mapper table only)
        let mut status: HashMap<String, luks::CryptStatus> = HashMap::new();
        for c in luks::containers(&inv.graph) {
            if let Some((_, name)) = c.mapping
                && let Some(out) = self.run_ok("cryptsetup", &["status", &name], T_CRYPT)
            {
                status.insert(name, luks::parse_status(&out));
            }
        }
        fn walk(n: &mut TreeNode, st: &HashMap<String, luks::CryptStatus>) {
            if n.kind == NodeKind::Crypt
                && let Some(s) = st.get(&n.name)
            {
                let mut parts = vec![s.kind.clone().unwrap_or_else(|| "LUKS".into())];
                parts.extend(s.cipher.clone());
                if let Some(ss) = s.sector_size {
                    parts.push(format!("{ss}-byte sectors"));
                }
                if s.flags.iter().any(|f| f == "discards") {
                    parts.push("discard".into());
                }
                n.detail = Some(parts.join(", "));
            }
            for c in &mut n.children {
                walk(c, st);
            }
        }
        for v in &mut t.volumes {
            for l in &mut v.layers {
                walk(l, &status);
            }
        }
        t
    }

    pub fn plan_volume(&self, req: &VolumePlanRequest) -> Result<StoragePlan, StorageError> {
        Ok(plan::plan_volume(&*self.current_inventory()?, req))
    }

    pub fn plan_grow(&self, req: &GrowPlanRequest) -> Result<StoragePlan, StorageError> {
        Ok(plan::plan_grow(&*self.current_inventory()?, req))
    }

    pub fn plan_replace(&self, req: &ReplacePlanRequest) -> Result<StoragePlan, StorageError> {
        Ok(plan::plan_replace(&*self.current_inventory()?, req))
    }

    pub fn plan_scrub(&self, req: &ScrubPlanRequest) -> Result<StoragePlan, StorageError> {
        Ok(plan::plan_scrub(&*self.current_inventory()?, req))
    }
}

/// lsblk runs inside rynasd's sandbox and reads its mount table, where `PrivateTmp=` and
/// `ProtectSystem=` bind the root filesystem on `/var/tmp` and elsewhere: an ext4 root came out
/// as a volume on `/var/tmp`. The mount points of a device are taken from the host's table
/// instead: the mounts of its maj:min that show the filesystem's root (a bind of a subfolder is
/// not where the device is mounted). btrfs keeps lsblk's list: its mounts carry an anonymous
/// device number, and its subvolumes are told apart elsewhere.
fn host_mountpoints(g: &mut BlockGraph, mounts: &[Mount]) {
    if mounts.is_empty() {
        return;
    }
    for d in g.devs.values_mut() {
        let Some(mm) = d.majmin.as_deref() else { continue };
        if d.fstype.as_deref() == Some("btrfs") {
            continue;
        }
        let host: Vec<String> = mounts
            .iter()
            .filter(|m| m.majmin == mm && m.root == "/")
            .map(|m| m.mountpoint.clone())
            .collect();
        if host.is_empty() {
            // FUSE file systems (ntfs-3g, exfat-fuse on USB disks: fuseblk) are mounted on an
            // anonymous device number, never this disk's maj:min: keep what lsblk saw, only
            // where the host has a mount (a bind private to the sandbox is dropped)
            d.mountpoints.retain(|p| !p.starts_with('/') || mounts.iter().any(|m| &m.mountpoint == p));
            continue;
        }
        // "[SWAP]" stays
        d.mountpoints.retain(|m| !m.starts_with('/'));
        d.mountpoints.extend(host);
    }
}

#[cfg(test)]
mod tests {

    /// As on a DS423+ with an ext4 root: lsblk, inside the sandbox, lists the private /var/tmp
    /// bind first; the host's table has the root on / only.
    #[test]
    fn mountpoints_come_from_the_host_table() {
        let json = r#"{"blockdevices":[{"name":"nvme1n1p2","kname":"nvme1n1p2","path":"/dev/nvme1n1p2","type":"part","fstype":"ext4","fsver":null,"label":null,"uuid":"045d","partlabel":null,"size":1000,"rota":false,"tran":null,"model":null,"serial":null,"wwn":null,"rev":null,"mountpoints":["/var/tmp","/"],"rm":false,"hotplug":false,"maj:min":"259:4"},{"name":"nvme1n1p3","kname":"nvme1n1p3","path":"/dev/nvme1n1p3","type":"part","fstype":"swap","fsver":null,"label":null,"uuid":"s","partlabel":null,"size":10,"rota":false,"tran":null,"model":null,"serial":null,"wwn":null,"rev":null,"mountpoints":["[SWAP]"],"rm":false,"hotplug":false,"maj:min":"259:5"}]}"#;
        let mut g = BlockGraph::parse(json).unwrap();
        let host = parse_mountinfo(
            "1 0 259:4 / / rw - ext4 /dev/nvme1n1p2 rw\n\
             2 1 259:4 /srv/x /srv/y rw - ext4 /dev/nvme1n1p2 rw\n",
        );
        host_mountpoints(&mut g, &host);
        assert_eq!(g.devs["nvme1n1p2"].mountpoints, ["/"]);
        assert_eq!(g.devs["nvme1n1p3"].mountpoints, ["[SWAP]"]);
    }

    /// A USB disk with ntfs-3g (fuseblk) is mounted on an anonymous device number: it keeps
    /// the mount lsblk saw when the host has it, and loses one the host does not have.
    #[test]
    fn fuse_mounts_keep_their_mountpoint() {
        let json = r#"{"blockdevices":[{"name":"sdc1","kname":"sdc1","path":"/dev/sdc1","type":"part","fstype":"ntfs","fsver":null,"label":null,"uuid":"u","partlabel":null,"size":1000,"rota":false,"tran":"usb","model":null,"serial":null,"wwn":null,"rev":null,"mountpoints":["/media/usb","/var/tmp/x"],"rm":true,"hotplug":true,"maj:min":"8:33"}]}"#;
        let mut g = BlockGraph::parse(json).unwrap();
        let host = parse_mountinfo("1 0 259:4 / / rw - ext4 /dev/nvme1n1p2 rw\n3 1 0:52 / /media/usb rw - fuseblk /dev/sdc1 rw\n");
        host_mountpoints(&mut g, &host);
        assert_eq!(g.devs["sdc1"].mountpoints, ["/media/usb"]);
    }
    use super::*;
    use crate::host::FakeHost;
    use rynas_api_types::storage::{ArrayHealth, HealthVerdict};

    fn fx(name: &str) -> String {
        std::fs::read_to_string(format!(
            "{}/tests/fixtures/{name}",
            env!("CARGO_MANIFEST_DIR")
        ))
        .unwrap()
    }

    /// The fixture NAS: sdd is in standby, the others awake.
    fn host() -> FakeHost {
        let mut h = FakeHost {
            now_ms: 1_793_836_800_000,
            ..Default::default()
        };
        let lsblk = format!("lsblk {}", LSBLK_ARGS.join(" "));
        h.cmd(&lsblk, 0, &fx("lsblk-nas.json"));
        for d in ["sda", "sdb", "sdc", "sde"] {
            h.cmd(
                &format!("smartctl --json=c -n standby -a -g apm -g wcache /dev/{d}"),
                0,
                &fx("smartctl-sata-hdd.json"),
            );
            h.power.insert(format!("/dev/{d}"), PowerState::Active);
        }
        h.power.insert("/dev/sdd".into(), PowerState::Standby);
        for d in ["nvme0n1", "nvme1n1"] {
            h.cmd(
                &format!("smartctl --json=c -a /dev/{d}"),
                0,
                &fx("smartctl-nvme.json"),
            );
        }
        h.file("/proc/mdstat", &fx("proc-mdstat.txt"));
        h.file("/proc/self/mountinfo", &fx("proc-self-mountinfo.txt"));
        h.cmd(
            "mdadm --detail --export /dev/md2",
            0,
            &fx("mdadm-detail-export-md2.txt"),
        );
        h.cmd("mdadm --detail /dev/md2", 0, &fx("mdadm-detail-md2.txt"));
        h.cmd(
            "btrfs filesystem show --mounted --raw",
            0,
            &fx("btrfs-filesystem-show.txt")
                .split("\n\n")
                .take(2)
                .collect::<Vec<_>>()
                .join("\n\n"),
        );
        h.cmd(
            "btrfs device stats /vol1",
            0,
            &fx("btrfs-device-stats-vol1.txt"),
        );
        h.cmd(
            "btrfs scrub status --raw /vol1",
            0,
            &fx("btrfs-scrub-running.txt"),
        );
        h.cmd(
            "btrfs filesystem usage -b /vol1",
            0,
            &fx("btrfs-usage-vol1.txt"),
        );
        h.cmd(
            "btrfs subvolume list -p -c -g -u -q -R /vol1",
            0,
            &fx("btrfs-subvolume-list-vol1.txt"),
        );
        h.cmd(
            "btrfs subvolume list -r /vol1",
            0,
            &fx("btrfs-subvolume-list-ro-vol1.txt"),
        );
        h.cmd(
            "cryptsetup status rynas-vol1",
            0,
            &fx("cryptsetup-status.txt"),
        );
        h.file(
            "/sys/fs/btrfs/3e6c1f0a-9b2d-4c8e-a7f1-5d0b2c4e6a81/label",
            "vol1\n",
        );
        h.file("/sys/block/md2/md/array_state", "clean\n");
        h.file("/sys/block/md2/md/degraded", "1\n");
        h
    }

    #[test]
    fn never_wakes_a_sleeping_disk() {
        let h = Arc::new(host());
        let s = Storage::new(h.clone());
        let disks = s.disks().unwrap();
        assert_eq!(disks.len(), 7);
        let sdd = disks.iter().find(|d| d.name == "sdd").unwrap();
        assert_eq!(sdd.power_state, PowerState::Standby);
        assert_eq!(sdd.health, HealthVerdict::Unknown);
        assert!(
            !h.ran().iter().any(|c| c.contains("/dev/sdd")),
            "{:?}",
            h.ran()
        );
        let sda = disks.iter().find(|d| d.name == "sda").unwrap();
        assert_eq!(sda.health, HealthVerdict::Healthy);
    }

    /// The machine's boot flash on the USB bus, reported as a fixed disk (hotplug 0, as on a
    /// DS2415+): known by its USB ids without any hardware module, it is a system disk and
    /// no plan takes it. A module's ids count once added; other USB disks are untouched.
    #[test]
    fn the_boot_flash_is_a_system_disk() {
        let usb = |h: &mut FakeHost, disk: &str, port: &str, vendor: &str, product: &str| {
            let dev = format!("/sys/devices/pci0000:00/0000:00:16.0/usb1/{port}");
            h.links.insert(
                format!("/sys/block/{disk}/device"),
                format!("{dev}/{port}:1.0/host6/target6:0:0/6:0:0:0"),
            );
            h.file(&format!("{dev}/idVendor"), &format!("{vendor}\n"));
            h.file(&format!("{dev}/idProduct"), &format!("{product}\n"));
        };
        let mut h = host();
        usb(&mut h, "sdd", "1-1", "f400", "f400");
        usb(&mut h, "sde", "1-2", "1005", "b155");
        let s = Storage::new(Arc::new(h));
        let disks = s.disks().unwrap();
        let sdd = disks.iter().find(|d| d.name == "sdd").unwrap();
        assert!(sdd.system && !sdd.removable && !sdd.in_use, "{sdd:?}");
        assert_eq!(sdd.used_by, [inventory::BOOT_FLASH]);
        let sde = disks.iter().find(|d| d.name == "sde").unwrap();
        assert!(!sde.system, "a model's id is not in the core list");
        let req = |disk: &str| VolumePlanRequest {
            disks: vec![disk.into()],
            level: rynas_api_types::storage::RaidLevel::Single,
            encrypt: false,
            compress: false,
            label: "vol9".into(),
        };
        let p = s.plan_volume(&req("sdd")).unwrap();
        assert!(!p.valid && p.errors.iter().any(|e| e.contains("boot flash")), "{:?}", p.errors);
        // the hardware module of the model adds its own id
        s.add_boot_flash_ids(&[("1005".into(), "B155".into())]);
        let sde = s.disks().unwrap().into_iter().find(|d| d.name == "sde").unwrap();
        assert!(sde.system);
        assert_eq!(sde.used_by, [inventory::BOOT_FLASH, "LUKS (locked)"]);
    }

    #[test]
    fn a_mount_sleeps_when_a_disk_under_it_does() {
        // /vol1: btrfs on LUKS on md2 (sda1, sdb1, sdc1)
        let s = Storage::new(Arc::new(host()));
        assert_eq!(s.mount_hdds("/vol1"), ["sda", "sdb", "sdc"]);
        assert!(s.mount_hdds("/").is_empty(), "NVMe only");
        assert!(s.mount_hdds("/nowhere").is_empty());
        assert!(!s.mount_asleep("/vol1"));
        assert!(!s.mount_asleep("/"), "NVMe never sleeps");
        assert!(!s.mount_asleep("/nowhere"));
        let mut h = host();
        h.power.insert("/dev/sdb".into(), PowerState::Standby);
        let h = Arc::new(h);
        let s = Storage::new(h.clone());
        assert!(s.mount_asleep("/vol1"));
        assert!(!h.ran().iter().any(|c| c.contains("/dev/sd")), "{:?}", h.ran());
        // sdb is md2's hot spare: it holds nothing read, its sleep does not count
        let mut h = host();
        h.power.insert("/dev/sdb".into(), PowerState::Standby);
        h.file("/sys/block/md2/md/dev-sdb1/state", "spare\n");
        h.file("/sys/block/md2/md/dev-sda1/state", "in_sync\n");
        let s = Storage::new(Arc::new(h));
        assert!(!s.mount_asleep("/vol1"));
        // a data member asleep still counts
        let mut h = host();
        h.power.insert("/dev/sda".into(), PowerState::Standby);
        h.file("/sys/block/md2/md/dev-sdb1/state", "spare\n");
        let s = Storage::new(Arc::new(h));
        assert!(s.mount_asleep("/vol1"));
    }

    #[test]
    fn smart_is_cached() {
        let h = Arc::new(host());
        let s = Storage::new(h.clone());
        s.disks().unwrap();
        s.disks().unwrap();
        let n = h
            .ran()
            .iter()
            .filter(|c| c.ends_with("/dev/sda") && c.starts_with("smartctl"))
            .count();
        assert_eq!(n, 1);
    }

    #[test]
    fn disk_settings_reread_after_apply() {
        let mut h = host();
        h.cmd(
            "smartctl --json=c -n standby -g apm -g wcache /dev/sda",
            0,
            r#"{"smartctl":{"exit_status":0},"ata_apm":{"enabled":true,"level":127},"write_cache":{"enabled":false}}"#,
        );
        let h = Arc::new(h);
        let s = Storage::new(h.clone());
        s.disks().unwrap();
        let apm = |s: &Storage| {
            s.disk("sda")
                .unwrap()
                .settings
                .into_iter()
                .find(|c| c.key == "apm")
                .and_then(|c| c.current)
        };
        assert_ne!(apm(&s).as_deref(), Some("127"));
        let read = s.refresh_disk_settings();
        assert!(read.contains(&"sda".to_string()), "{read:?}");
        assert_eq!(apm(&s).as_deref(), Some("127"));
        // the sleeping disk and the NVMe were not asked
        assert!(!h.ran().iter().any(|c| c.contains("-g apm") && c.ends_with("/dev/sdd")));
        assert!(!h.ran().iter().any(|c| c.contains("-g apm") && c.contains("nvme")));
    }

    #[test]
    fn standby_reported_by_smartctl() {
        let mut h = host();
        // power check not available (e.g. USB bridge): smartctl's -n standby still protects
        h.power.remove("/dev/sdb");
        h.cmd(
            "smartctl --json=c -n standby -a -g apm -g wcache /dev/sdb",
            2,
            &fx("smartctl-standby.json"),
        );
        let s = Storage::new(Arc::new(h));
        let d = s.disk("sdb").unwrap();
        assert_eq!(d.summary.power_state, PowerState::Standby);
        assert!(d.smart.is_none());
    }

    #[test]
    fn device_without_smart_is_not_asked_again() {
        let mut h = host();
        let argv = "smartctl --json=c -n standby -a -g apm -g wcache /dev/sde";
        h.cmd(
            argv,
            1,
            r#"{"smartctl":{"exit_status":1,"messages":[{"string":"/dev/sde: Unknown USB bridge [0x1005:0xb155 (0x100)]"}]}}"#,
        );
        let h = Arc::new(h);
        let s = Storage::new(h.clone());
        let disks = s.disks().unwrap();
        let sde = disks.iter().find(|d| d.name == "sde").unwrap();
        assert_eq!(sde.health, HealthVerdict::Unknown);
        assert!(sde.smart_unsupported);
        // the others have SMART, or have not been read (sdd sleeps): not "unsupported"
        assert!(disks.iter().filter(|d| d.name != "sde").all(|d| !d.smart_unsupported));
        assert!(s.disk("sde").unwrap().summary.smart_unsupported);
        let n = h.ran().iter().filter(|c| *c == argv).count();
        assert_eq!(n, 1, "{:?}", h.ran());
    }

    #[test]
    fn disk_detail_and_errors() {
        let mut h = host();
        h.file("/sys/block/sda/queue/scheduler", "[mq-deadline] none\n")
            .file("/sys/block/sda/queue/read_ahead_kb", "128\n");
        let s = Storage::new(Arc::new(h));
        let d = s.disk("sda").unwrap();
        assert!(d.smart.is_some());
        assert_eq!(d.partitions[0].holders, ["md2"]);
        let ra = d
            .settings
            .iter()
            .find(|c| c.key == "read_ahead_kb")
            .unwrap();
        assert_eq!(ra.current.as_deref(), Some("128"));
        assert_eq!(s.disk("md2"), Err(StorageError::NotFound("md2".into())));
        assert_eq!(s.disk("zram0"), Err(StorageError::NotFound("zram0".into())));
    }

    /// Marking as seen goes through the service: the counts are checked against smartctl,
    /// every view shows the reason acknowledged, and undoing brings it back.
    #[test]
    fn health_acks_through_service() {
        let s = Storage::new(Arc::new(host()));
        let reason = |s: &Storage| {
            s.disks()
                .unwrap()
                .into_iter()
                .find(|d| d.name == "sda")
                .unwrap()
                .health_reasons
                .into_iter()
                .find(|r| r.code == "crc_errors")
                .unwrap()
        };
        let seen = |n| {
            vec![HealthAckCode {
                code: "crc_errors".into(),
                n,
            }]
        };
        let before = reason(&s);
        assert!(before.acknowledgeable && before.acknowledged.is_none());
        let r = s.acknowledge_health("sda", "admin", &seen(3)).unwrap();
        assert_eq!(r.acknowledged.len(), 1);
        assert_eq!(
            (r.acknowledged[0].code.as_str(), r.acknowledged[0].n),
            ("crc_errors", 3)
        );
        let after = reason(&s);
        assert_eq!(after.acknowledged.as_ref().map(|a| a.n), Some(3));
        let d = s.disk("sda").unwrap();
        assert!(
            d.summary
                .health_reasons
                .iter()
                .any(|r| r.acknowledged.is_some())
        );
        // the other disks with the same SMART fixture have other serials
        let sdb = s.disks().unwrap().into_iter().find(|d| d.name == "sdb").unwrap();
        assert!(sdb.health_reasons.iter().all(|r| r.acknowledged.is_none()));
        assert!(s.clear_health_acks("sda").unwrap());
        assert!(reason(&s).acknowledged.is_none());

        // the page saw 2, the drive has 3 now: 2 is recorded and the reason keeps warning
        let r = s.acknowledge_health("sda", "admin", &seen(2)).unwrap();
        assert_eq!((r.acknowledged[0].n, r.grew.as_slice()), (2, &["crc_errors".to_string()][..]));
        assert!(reason(&s).acknowledged.is_none());

        assert_eq!(
            s.acknowledge_health("md2", "admin", &seen(3)),
            Err(StorageError::NotFound("md2".into()))
        );
        // sdd sleeps: never woken, a distinct error
        assert!(matches!(
            s.acknowledge_health("sdd", "admin", &seen(3)),
            Err(StorageError::Unreadable(m)) if m.contains("standby")
        ));
    }

    /// smartctl fails: no current counts, a distinct error (not "nothing to acknowledge").
    #[test]
    fn health_ack_needs_a_new_reading() {
        let h = host();
        h.commands
            .lock()
            .unwrap()
            .remove("smartctl --json=c -n standby -a -g apm -g wcache /dev/sde");
        let s = Storage::new(Arc::new(h));
        let seen = [HealthAckCode {
            code: "crc_errors".into(),
            n: 3,
        }];
        assert!(matches!(
            s.acknowledge_health("sde", "admin", &seen),
            Err(StorageError::Unreadable(m)) if m.contains("no new SMART reading")
        ));
    }

    /// Two attached disks with the same serial (USB bridges): no acknowledgements at all.
    #[test]
    fn duplicate_serials_are_not_acknowledged() {
        let mut h = host();
        let lsblk = format!("lsblk {}", LSBLK_ARGS.join(" "));
        h.cmd(
            &lsblk,
            0,
            &fx("lsblk-nas.json").replace("WD-CA0AAAA2", "WD-CA0AAAA1"),
        );
        let s = Storage::new(Arc::new(h));
        let seen = [HealthAckCode {
            code: "crc_errors".into(),
            n: 3,
        }];
        assert_eq!(
            s.acknowledge_health("sda", "admin", &seen),
            Err(StorageError::DuplicateSerial("sda".into()))
        );
        assert_eq!(
            s.clear_health_acks("sdb"),
            Err(StorageError::DuplicateSerial("sdb".into()))
        );
        // acknowledged earlier (say, alone on the bus): not applied while the twin is there
        let g = s.graph().unwrap();
        let sda = g.get("sda").unwrap();
        let SmartRead::Data(data) = smart::parse(&fx("smartctl-sata-hdd.json"), 1) else {
            panic!("fixture parses")
        };
        let reasons = smart::verdict(&data.info, DiskKind::Hdd).1;
        s.acks.acknowledge(drive_id(sda), &reasons, &seen, "admin", 1).unwrap();
        let d = s.disks().unwrap().into_iter().find(|d| d.name == "sda").unwrap();
        assert!(d.health_reasons.iter().all(|r| r.acknowledged.is_none()));
    }

    #[test]
    fn arrays_and_filesystems() {
        let h = Arc::new(host());
        let s = Storage::new(h.clone());
        let a = s.arrays().unwrap();
        let md2 = a.iter().find(|a| a.name == "md2").unwrap();
        assert_eq!(md2.health, ArrayHealth::Degraded);
        assert_eq!(md2.events, Some(48_213));
        assert!(!md2.stale);
        let f = s.filesystems().unwrap();
        assert_eq!(f.len(), 2);
        let vol1 = f
            .iter()
            .find(|f| f.label.as_deref() == Some("vol1"))
            .unwrap();
        assert_eq!(
            vol1.scrub.as_ref().unwrap().status,
            rynas_api_types::storage::ScrubState::Running
        );
        assert_eq!(vol1.subvolumes.len(), 7);
        assert_eq!(vol1.quota, rynas_api_types::storage::QuotaMode::None);
        let t = s.tree().unwrap();
        let v = t
            .volumes
            .iter()
            .find(|v| v.label.as_deref() == Some("vol1"))
            .unwrap();
        assert_eq!(
            v.layers[0].detail.as_deref(),
            Some("LUKS2, aes-xts-plain64, 4096-byte sectors, discard")
        );
    }

    #[test]
    fn md_detail_skipped_when_member_sleeps() {
        let mut h = host();
        h.power.insert("/dev/sdb".into(), PowerState::Standby);
        let h = Arc::new(h);
        let s = Storage::new(h.clone());
        let md2 = s
            .arrays()
            .unwrap()
            .into_iter()
            .find(|a| a.name == "md2")
            .unwrap();
        assert!(md2.stale);
        assert_eq!(md2.events, None);
        assert!(
            !h.ran()
                .iter()
                .any(|c| c.starts_with("mdadm") && c.contains("/dev/md2"))
        );
        // btrfs walk on top of the sleeping array is skipped too
        let f = s.filesystems().unwrap();
        let vol1 = f
            .iter()
            .find(|f| f.label.as_deref() == Some("vol1"))
            .unwrap();
        assert!(vol1.stale);
        assert!(
            !h.ran()
                .iter()
                .any(|c| c == "btrfs filesystem usage -b /vol1")
        );
    }

    /// The flexible RAID fixture: sda, sdb, sdc awake, LVM answers for md126 + md127.
    fn flex_host() -> FakeHost {
        let mut h = FakeHost {
            now_ms: 1_793_836_800_000,
            ..Default::default()
        };
        h.cmd(&format!("lsblk {}", LSBLK_ARGS.join(" ")), 0, &fx("lsblk-flex.json"));
        h.file("/proc/mdstat", &fx("proc-mdstat-flex.txt"));
        for d in ["sda", "sdb", "sdc"] {
            h.power.insert(format!("/dev/{d}"), PowerState::Active);
        }
        let devs = vec!["/dev/md126".to_string(), "/dev/md127".to_string()];
        for (prog, file) in [
            ("pvs", "lvm-pvs-flex.json"),
            ("vgs", "lvm-vgs-flex.json"),
            ("lvs", "lvm-lvs-flex.json"),
        ] {
            h.cmd(
                &format!("{prog} {}", crate::lvm::args(prog, &devs).join(" ")),
                0,
                &fx(file),
            );
        }
        h
    }

    /// `mdadm --detail` and the LVM reports read the disks: past `detail_max_age` they are read
    /// again only when the kernel's view or lsblk changed (or rynas changed something).
    #[test]
    fn md_and_lvm_are_not_read_again_while_nothing_changed() {
        let mut h = flex_host();
        for md in ["md126", "md127"] {
            h.cmd(&format!("mdadm --detail --export /dev/{md}"), 0, &fx("mdadm-detail-export-md2.txt"));
            h.cmd(&format!("mdadm --detail /dev/{md}"), 0, &fx("mdadm-detail-md2.txt"));
        }
        let h = Arc::new(h);
        let mut s = Storage::new(h.clone());
        s.detail_max_age = Duration::ZERO;
        let disk_reads = |h: &FakeHost| h.ran().iter().filter(|c| c.starts_with("mdadm ") || c.starts_with("pvs ") || c.starts_with("vgs ") || c.starts_with("lvs ")).count();
        s.inventory().unwrap();
        let first = disk_reads(&h);
        assert!(first > 3, "{:?}", h.ran());
        s.inventory().unwrap();
        s.inventory().unwrap();
        assert_eq!(disk_reads(&h), first);
        // a change made by rynas: read again
        s.invalidate();
        s.inventory().unwrap();
        assert_eq!(disk_reads(&h), first * 2);
    }

    /// A `mdadm --detail` that did not answer (a timeout while a member spins up) is not kept
    /// for a day as if it were fresh: the array shows stale and the read is tried again.
    #[test]
    fn a_failed_md_read_is_not_kept_as_fresh() {
        // md127 is clean and idle: nothing changes for the kernel between the calls
        let mut h = flex_host();
        h.cmd("mdadm --detail --export /dev/md127", 0, &fx("mdadm-detail-export-md2.txt"));
        let h = Arc::new(h);
        let mut s = Storage::new(h.clone());
        s.detail_max_age = Duration::ZERO;
        let reads = |h: &FakeHost| h.ran().iter().filter(|c| c.starts_with("mdadm ") && c.ends_with("/dev/md127")).count();
        let md127 = |s: &Storage| s.arrays().unwrap().into_iter().find(|a| a.name == "md127").unwrap();
        // `mdadm --detail` does not answer (a timeout while a member spins up)
        let a = md127(&s);
        assert!(a.stale);
        assert_eq!(a.events, None);
        assert_eq!(reads(&h), 2);
        md127(&s);
        assert_eq!(reads(&h), 4, "tried again: {:?}", h.ran());
        // it answers again: fresh, then kept while nothing changes
        h.commands.lock().unwrap().insert(
            "mdadm --detail /dev/md127".into(),
            crate::host::CmdOutput { status: Some(0), stdout: fx("mdadm-detail-md2.txt"), stderr: String::new() },
        );
        let a = md127(&s);
        assert!(!a.stale);
        assert!(a.events.is_some());
        assert_eq!(reads(&h), 6);
        md127(&s);
        md127(&s);
        assert_eq!(reads(&h), 6);
    }

    #[test]
    fn lvm_read_only_while_its_disks_are_awake() {
        let h = Arc::new(flex_host());
        let s = Storage::new(h.clone());
        let inv = s.inventory().unwrap();
        assert!(inv.lvm_stale.is_empty());
        assert_eq!(inv.lvm.vgs.len(), 1);
        assert_eq!(inv.flex.len(), 1);
        assert!(!inv.flex[0].stale && inv.flex[0].managed);
        let lvm_runs = |h: &FakeHost| {
            h.ran()
                .iter()
                .filter(|c| c.starts_with("pvs ") || c.starts_with("vgs ") || c.starts_with("lvs "))
                .count()
        };
        assert_eq!(lvm_runs(&h), 3);
        // cached for detail_max_age
        s.inventory().unwrap();
        assert_eq!(lvm_runs(&h), 3);

        // sdb sleeps: LVM is not asked, the layout still shows from lsblk, flagged stale
        let mut h = flex_host();
        h.power.insert("/dev/sdb".into(), PowerState::Standby);
        let h = Arc::new(h);
        let s = Storage::new(h.clone());
        let inv = s.inventory().unwrap();
        assert_eq!(lvm_runs(&h), 0);
        assert_eq!(inv.lvm_stale, ["md126", "md127"]);
        assert!(inv.flex[0].stale);
        assert_eq!(inv.flex[0].tiers.len(), 2);
        let t = s.tree_of(&inv);
        assert!(t.volumes.iter().any(|v| v.flexible.is_some()));
    }

    #[test]
    fn plan_through_service() {
        let s = Storage::new(Arc::new(host()));
        let p = s
            .plan_volume(&VolumePlanRequest {
                disks: vec!["sdd".into()],
                level: rynas_api_types::storage::RaidLevel::Single,
                encrypt: false,
                compress: true,
                label: "vol2".into(),
            })
            .unwrap();
        assert!(p.valid, "{:?}", p.errors);
        // sdd sleeps: no SMART yet
        assert!(p.warnings.iter().any(|w| w.contains("no SMART data")));
    }

    #[test]
    fn inventory_is_shared_while_fresh() {
        let h = Arc::new(host());
        let s = Storage::new(h.clone());
        let a = s.current_inventory().unwrap();
        s.tree().unwrap();
        let b = s.current_inventory().unwrap();
        assert!(Arc::ptr_eq(&a, &b));
        let lsblk = h.ran().iter().filter(|c| c.starts_with("lsblk")).count();
        assert_eq!(lsblk, 1, "{:?}", h.ran());
        // expired: a new one
        let mut s2 = Storage::new(h.clone());
        s2.inventory_max_age = Duration::ZERO;
        let c = s2.current_inventory().unwrap();
        assert!(!Arc::ptr_eq(&c, &s2.current_inventory().unwrap()));
    }
}
