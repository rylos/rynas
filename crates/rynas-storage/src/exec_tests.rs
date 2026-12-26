//! Golden command sequences of the executor on the fixture NAS, refusals and rollbacks.

use rynas_api_types::storage::{
    ArrayHealth, GrowPlanRequest, MemberRole, RaidLevel, ReplacePlanRequest, ScrubPlanRequest,
    VolumePlanRequest,
};

use crate::Inventory;
use crate::exec::*;
use crate::plan;
use crate::tests_support::nas_inventory;

const KEY: &str = "cbdefghi-jklnrtuv-cbdefghi-jklnrtuv-cbdefghi-jklnrtuv-cbdefghi-jklnrtuv";

fn volume_req(disks: &[&str], level: RaidLevel, encrypt: bool, label: &str) -> VolumePlanRequest {
    VolumePlanRequest {
        disks: disks.iter().map(|s| s.to_string()).collect(),
        level,
        encrypt,
        compress: true,
        label: label.into(),
    }
}

fn machine() -> FakeMachine {
    let mut m = FakeMachine::default();
    m.output(
        "mdadm --detail --export /dev/md/backup",
        "MD_LEVEL=raid1\nMD_DEVICES=2\nMD_UUID=0a1b2c3d:4e5f6071:8293a4b5:c6d7e8f9\n",
    )
    .output(
        "mdadm --detail --export /dev/md/vol2",
        "MD_UUID=11112222:33334444:55556666:77778888\n",
    )
    .output(
        "blkid --probe --match-tag UUID --output value /dev/md/backup",
        "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee\n",
    )
    .output(
        "blkid --probe --match-tag UUID --output value /dev/mapper/rynas-vol2",
        "ffffffff-bbbb-cccc-dddd-eeeeeeeeeeee\n",
    )
    .output(
        "cryptsetup luksUUID /dev/md/vol2",
        "12345678-1234-1234-1234-123456789abc\n",
    );
    m.outputs.insert(
        "systemd-cryptenroll --recovery-key --unlock-key-file=/dev/stdin /dev/md/vol2".into(),
        Output {
            stdout: format!("🔐 {KEY}\n"),
            stderr: "A secret recovery key has been generated for this volume:\n".into(),
        },
    );
    m
}

async fn create(
    m: &FakeMachine,
    inv: &Inventory,
    req: &VolumePlanRequest,
    pass: Option<&str>,
) -> Result<CreateOutcome, String> {
    let p = plan::plan_volume(inv, req);
    assert!(p.valid, "{:?}", p.errors);
    create_volume(
        m,
        inv,
        &p,
        req.level,
        &req.disks,
        &Secrets::new(pass.map(String::from)),
        42,
    )
    .await
}

#[tokio::test]
async fn create_raid1_golden_sequence_and_record() {
    let inv = nas_inventory();
    let m = machine();
    let out = create(
        &m,
        &inv,
        &volume_req(&["sdd", "sde"], RaidLevel::Raid1, false, "backup"),
        None,
    )
    .await
    .unwrap();
    let ran = m.ran();
    let commit = ran
        .iter()
        .find(|l| l.starts_with("commit"))
        .unwrap()
        .clone();
    assert_eq!(
        ran,
        [
            "wipefs --all /dev/sdd",
            "sgdisk --zap-all /dev/sdd",
            "sgdisk --new=1:0:-128M --typecode=1:FD00 --change-name=1:rynas-backup /dev/sdd",
            "wipefs --all /dev/sde",
            "sgdisk --zap-all /dev/sde",
            "sgdisk --new=1:0:-128M --typecode=1:FD00 --change-name=1:rynas-backup /dev/sde",
            "udevadm settle",
            "mdadm --create /dev/md/backup --run --level=1 --raid-devices=2 --metadata=1.2 --name=backup --bitmap=internal /dev/sdd1 /dev/sde1",
            "mdadm --detail --export /dev/md/backup",
            "mkfs.btrfs --force --label backup --data single --metadata dup /dev/md/backup",
            "blkid --probe --match-tag UUID --output value /dev/md/backup",
            commit.as_str(),
            "mkdir -p /backup",
            "systemctl start backup.mount",
            "btrfs subvolume create /backup/.snapshots",
            "btrfs subvolume create /backup/@rynas-cache",
            "chattr +C /backup/@rynas-cache",
        ]
    );
    let r = &out.record;
    assert_eq!(r.label, "backup");
    assert_eq!(r.md_uuid, "0a1b2c3d:4e5f6071:8293a4b5:c6d7e8f9");
    assert_eq!(r.fs_uuid, "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee");
    assert_eq!(r.luks_uuid, None);
    assert_eq!(r.options, "noatime,compress=zstd:1");
    assert_eq!(r.created_ms, 42);
    assert_eq!(out.recovery_key, None);
    assert_eq!(
        m.commits.lock().unwrap().as_slice(),
        [VolumeChange::Add(r.clone())]
    );
}

#[tokio::test]
async fn create_encrypted_passes_secrets_on_stdin_and_hides_the_recovery_key() {
    let inv = nas_inventory();
    let m = machine();
    let out = create(
        &m,
        &inv,
        &volume_req(&["sdd"], RaidLevel::Single, true, "vol2"),
        Some("correct horse"),
    )
    .await
    .unwrap();
    let ran = m.ran();
    let with_stdin: Vec<&String> = ran.iter().filter(|l| l.ends_with("<stdin>")).collect();
    assert_eq!(
        with_stdin,
        [
            "cryptsetup luksFormat --batch-mode --type luks2 --sector-size 4096 --pbkdf argon2id --pbkdf-memory 262144 --label rynas-vol2 --key-file - /dev/md/vol2 <stdin>",
            "systemd-cryptenroll --recovery-key --unlock-key-file=/dev/stdin /dev/md/vol2 <stdin>",
            "cryptsetup open --key-file - /dev/md/vol2 rynas-vol2 <stdin>",
        ]
    );
    // a stale header backup is removed before a new one is written
    let rm = ran
        .iter()
        .position(|l| l == "rm -f /run/rynas/luks-header-vol2.img")
        .unwrap();
    assert!(ran[rm + 1].starts_with("cryptsetup luksHeaderBackup /dev/md/vol2"));
    assert_eq!(out.recovery_key.as_deref(), Some(KEY));
    assert_eq!(
        out.header_backup.as_deref(),
        Some("/run/rynas/luks-header-vol2.img")
    );
    assert_eq!(
        out.record.luks_uuid.as_deref(),
        Some("12345678-1234-1234-1234-123456789abc")
    );
    // neither the passphrase nor the key reach the log
    let log = m.logged();
    assert!(!log.contains("correct horse"));
    assert!(!log.contains(KEY), "{log}");
    assert!(!format!("{out:?}").contains(KEY));
    // a missing passphrase is refused before anything runs
    let m = machine();
    let e = create(
        &m,
        &inv,
        &volume_req(&["sdd"], RaidLevel::Single, true, "vol2"),
        None,
    )
    .await
    .unwrap_err();
    assert!(e.contains("passphrase"), "{e}");
    assert!(m.ran().is_empty());
}

#[tokio::test]
async fn mkfs_failure_stops_the_array_and_removes_the_partitions() {
    let inv = nas_inventory();
    let mut m = machine();
    m.fail.insert(
        "mkfs.btrfs".into(),
        "exit code 1: ERROR: unable to open /dev/md/backup".into(),
    );
    let e = create(
        &m,
        &inv,
        &volume_req(&["sdd", "sde"], RaidLevel::Raid1, false, "backup"),
        None,
    )
    .await
    .unwrap_err();
    let ran = m.ran();
    let at = ran
        .iter()
        .position(|l| l.starts_with("mkfs.btrfs"))
        .unwrap();
    assert_eq!(
        &ran[at + 1..],
        [
            "mdadm --stop /dev/md/backup",
            "mdadm --zero-superblock /dev/sdd1",
            "mdadm --zero-superblock /dev/sde1",
            "sgdisk --zap-all /dev/sde",
            "wipefs --all /dev/sde",
            "sgdisk --zap-all /dev/sdd",
            "wipefs --all /dev/sdd",
        ]
    );
    assert!(
        e.starts_with("step 10/16 (Create the btrfs filesystem (data single, metadata DUP)) failed: exit code 1: ERROR: unable to open /dev/md/backup; rolled back: stopped /dev/md/backup and cleared its member superblocks, removed the partitions of /dev/sde, removed the partitions of /dev/sdd"),
        "{e}"
    );
    assert!(m.commits.lock().unwrap().is_empty());
}

#[tokio::test]
async fn late_failure_undoes_mount_config_luks_and_disks() {
    let inv = nas_inventory();
    let mut m = machine();
    m.fail.insert(
        "btrfs subvolume create /vol2/@rynas-cache".into(),
        "exit code 1: ERROR: no space".into(),
    );
    // the partition node exists: its signatures are wiped too
    m.files
        .lock()
        .unwrap()
        .insert("/dev/sdd1".into(), String::new());
    let e = create(
        &m,
        &inv,
        &volume_req(&["sdd"], RaidLevel::Single, true, "vol2"),
        Some("correct horse"),
    )
    .await
    .unwrap_err();
    let ran = m.ran();
    let at = ran
        .iter()
        .position(|l| l == "btrfs subvolume create /vol2/@rynas-cache")
        .unwrap();
    assert_eq!(
        &ran[at + 1..],
        [
            "systemctl stop vol2.mount",
            "rmdir /vol2",
            "commit Remove(\"vol2\")",
            "cryptsetup close rynas-vol2",
            "rm -f /run/rynas/luks-header-vol2.img",
            "mdadm --stop /dev/md/vol2",
            "mdadm --zero-superblock /dev/sdd1",
            "wipefs --all /dev/sdd1",
            "sgdisk --zap-all /dev/sdd",
            "wipefs --all /dev/sdd",
        ]
    );
    assert!(
        e.contains("removed vol2 from fstab, crypttab and mdadm.conf"),
        "{e}"
    );
    assert!(!e.contains("NOT rolled back"), "{e}");
}

#[tokio::test]
async fn failed_rollback_steps_are_reported() {
    let inv = nas_inventory();
    let mut m = machine();
    m.fail
        .insert("mkfs.btrfs".into(), "exit code 1: boom".into());
    m.fail
        .insert("mdadm --stop".into(), "exit code 1: device busy".into());
    let e = create(
        &m,
        &inv,
        &volume_req(&["sdd"], RaidLevel::Single, false, "backup"),
        None,
    )
    .await
    .unwrap_err();
    assert!(e.contains("NOT rolled back, check by hand: Array"), "{e}");
    assert!(
        e.contains("rolled back: removed the partitions of /dev/sdd"),
        "{e}"
    );
}

#[tokio::test]
async fn busy_disks_are_refused_before_anything_runs() {
    let inv = nas_inventory();
    // sde1 holds a LUKS container: opened elsewhere, the kernel refuses the claim
    let mut m = machine();
    m.busy.push("/dev/sde1".into());
    let e = create(
        &m,
        &inv,
        &volume_req(&["sdd", "sde"], RaidLevel::Raid1, false, "backup"),
        None,
    )
    .await
    .unwrap_err();
    assert!(e.contains("/dev/sde1 is in use"), "{e}");
    assert!(m.ran().is_empty());
}

#[tokio::test]
async fn cancel_rolls_back() {
    let inv = nas_inventory();
    let mut m = machine();
    m.cancel_at = Some("mdadm --create".into());
    let e = create(
        &m,
        &inv,
        &volume_req(&["sdd"], RaidLevel::Single, false, "backup"),
        None,
    )
    .await
    .unwrap_err();
    assert!(e.contains("failed: cancelled"), "{e}");
    let ran = m.ran();
    // a cancel never kills mdadm half way: the array was made, so it is stopped, then the
    // partitions go
    assert!(ran.iter().any(|l| l.starts_with("mdadm --stop")), "{ran:?}");
    assert_eq!(
        &ran[ran.len() - 2..],
        ["sgdisk --zap-all /dev/sdd", "wipefs --all /dev/sdd"]
    );
}

#[test]
fn confirmation() {
    let inv = nas_inventory();
    let d: Vec<_> = inv
        .disks
        .iter()
        .filter(|d| d.name == "sdd" || d.name == "sde")
        .collect();
    let ok = ["ZFL0CCC5".to_string(), "WD-WX0BBBB4".to_string()];
    assert!(check_confirmation("backup", "backup", &d, &ok).is_ok());
    assert!(check_confirmation("backup", "Backup", &d, &ok).is_err());
    assert!(check_confirmation("backup", "", &d, &ok).is_err());
    let e = check_confirmation("backup", "backup", &d, &ok[..1]).unwrap_err();
    assert!(e.contains("sdd: WD-WX0BBBB4"), "{e}");
    let extra = [ok[0].clone(), ok[1].clone(), "WD-CA0AAAA1".into()];
    assert!(check_confirmation("backup", "backup", &d, &extra).is_err());
    // a disk without serial is named by its kernel name
    let mut loop0 = d[0].clone();
    loop0.name = "loop0".into();
    loop0.serial = String::new();
    assert!(check_confirmation("t", "t", &[&loop0], &["loop0".into()]).is_ok());
}

fn healthy(inv: &mut Inventory) {
    let a = inv.arrays.iter_mut().find(|a| a.name == "md2").unwrap();
    a.sync = None;
    a.health = ArrayHealth::Healthy;
    a.degraded = 0;
    for m in &mut a.members {
        m.role = MemberRole::Active;
    }
}

fn add_disk(inv: &mut Inventory, name: &str) {
    let mut d = inv.disks.iter().find(|d| d.name == "sda").unwrap().clone();
    d.name = name.into();
    d.path = format!("/dev/{name}");
    d.serial = format!("SER-{name}");
    d.used_by.clear();
    inv.disks.push(d);
}

#[tokio::test]
async fn grow_waits_for_the_reshape_and_undoes_only_before_the_array_changes() {
    let mut inv = nas_inventory();
    healthy(&mut inv);
    add_disk(&mut inv, "sdf");
    let p = plan::plan_grow(
        &inv,
        &GrowPlanRequest {
            array: "md2".into(),
            disks: vec!["sdf".into()],
            level: None,
            volume: None,
        },
    );
    assert!(p.valid, "{:?}", p.errors);
    let m = machine();
    m.files
        .lock()
        .unwrap()
        .insert("/sys/block/md2/md/sync_action".into(), "idle\n".into());
    run_plan(
        &m,
        &inv,
        &p,
        &["sdf".into()],
        &Secrets::new(Some("pw".into())),
    )
    .await
    .unwrap();
    assert_eq!(
        m.ran(),
        [
            "wipefs --all /dev/sdf",
            "sgdisk --zap-all /dev/sdf",
            "sgdisk --new=1:0:-128M --typecode=1:FD00 --change-name=1:rynas-vol1 /dev/sdf",
            "udevadm settle",
            "mdadm --grow /dev/md2 --bitmap=none",
            "mdadm /dev/md2 --add /dev/sdf1",
            "mdadm --grow /dev/md2 --raid-devices=4",
            "mdadm --grow /dev/md2 --bitmap=internal",
            "cryptsetup resize --key-file - rynas-vol1 <stdin>",
            "btrfs filesystem resize max /vol1",
        ]
    );

    // failure while preparing the new disk: its partitions are removed
    let mut m = machine();
    m.fail
        .insert("sgdisk --new".into(), "exit code 4: boom".into());
    let e = run_plan(&m, &inv, &p, &["sdf".into()], &Secrets::default())
        .await
        .unwrap_err();
    assert!(
        e.contains("rolled back: removed the partitions of /dev/sdf"),
        "{e}"
    );
    // failure after the array changed: nothing is undone
    let mut m = machine();
    m.fail
        .insert("mdadm --grow".into(), "exit code 1: boom".into());
    let e = run_plan(&m, &inv, &p, &["sdf".into()], &Secrets::default())
        .await
        .unwrap_err();
    assert!(e.contains("nothing was rolled back"), "{e}");
    assert!(!m.ran().iter().any(|l| l.starts_with("sgdisk --zap-all /dev/sdf") && l != "sgdisk --zap-all /dev/sdf"));
}

#[tokio::test]
async fn replace_rebuild_waits_until_not_degraded() {
    let mut inv = nas_inventory();
    add_disk(&mut inv, "sdf");
    let p = plan::plan_replace(
        &inv,
        &ReplacePlanRequest {
            array: "md2".into(),
            old: "sdc".into(),
            new_disk: "sdf".into(),
            volume: None,
        },
    );
    assert!(p.valid, "{:?}", p.errors);
    let m = machine();
    {
        let mut f = m.files.lock().unwrap();
        f.insert("/sys/block/md2/md/sync_action".into(), "idle\n".into());
        f.insert("/sys/block/md2/md/degraded".into(), "0\n".into());
    }
    run_plan(&m, &inv, &p, &["sdf".into()], &Secrets::default())
        .await
        .unwrap();
    let ran = m.ran();
    assert_eq!(ran[1], "sgdisk --replicate=/dev/sdf /dev/sda");
    assert!(ran.contains(&"mdadm /dev/md2 --fail /dev/sdc1".to_string()));
    assert_eq!(ran.last().unwrap(), "mdadm /dev/md2 --add /dev/sdf1");
    // the kernel's word wins over the plan: a busy new disk is refused
    let mut m = machine();
    m.busy.push("/dev/sdf".into());
    assert!(
        run_plan(&m, &inv, &p, &["sdf".into()], &Secrets::default())
            .await
            .unwrap_err()
            .contains("in use")
    );
}

#[tokio::test]
async fn scrub_cancel_stops_the_kernel_side() {
    let mut inv = nas_inventory();
    for a in &mut inv.arrays {
        a.sync = None;
    }
    let p = plan::plan_scrub(
        &inv,
        &ScrubPlanRequest {
            filesystem: "/vol1".into(),
            md_check: true,
        },
    );
    assert!(p.valid, "{:?}", p.errors);
    // a full run reads the mismatch count
    let m = machine();
    {
        let mut f = m.files.lock().unwrap();
        f.insert("/sys/block/md2/md/sync_action".into(), "idle\n".into());
        f.insert("/sys/block/md2/md/mismatch_cnt".into(), "8\n".into());
    }
    run_plan(&m, &inv, &p, &[], &Secrets::default())
        .await
        .unwrap();
    assert_eq!(
        m.ran(),
        [
            "btrfs scrub start -B -d /vol1",
            "echo check > /sys/block/md2/md/sync_action",
        ]
    );
    assert!(m.logged().contains("mismatch_cnt 8"));
    // cancelled while the md check runs: btrfs scrub cancelled, md back to idle
    let mut m = machine();
    m.files
        .lock()
        .unwrap()
        .insert("/sys/block/md2/md/sync_action".into(), "check\n".into());
    m.cancel_at = Some("btrfs scrub start".into());
    let e = run_plan(&m, &inv, &p, &[], &Secrets::default())
        .await
        .unwrap_err();
    assert!(e.contains("scrub and md check stopped"), "{e}");
    assert_eq!(m.ran().last().unwrap(), "btrfs scrub cancel /vol1");
}

#[tokio::test]
async fn unlock_and_lock() {
    let v = LuksVolume {
        label: "vol2".into(),
        device: "/dev/md/vol2".into(),
        mapper: "rynas-vol2".into(),
        mountpoint: "/vol2".into(),
    };
    let m = machine();
    unlock(&m, &v, &Secrets::new(Some("pw".into())))
        .await
        .unwrap();
    assert_eq!(
        m.ran(),
        [
            "cryptsetup open --key-file - /dev/md/vol2 rynas-vol2 <stdin>",
            "systemctl start vol2.mount",
            "systemctl try-reload-or-restart smbd.service nfs-server.service",
        ]
    );
    // wrong passphrase
    let mut m = machine();
    m.fail.insert(
        "cryptsetup open".into(),
        "exit code 2: No key available with this passphrase.".into(),
    );
    let e = unlock(&m, &v, &Secrets::new(Some("bad".into())))
        .await
        .unwrap_err();
    assert_eq!(e, "wrong passphrase or recovery key");
    // mount fails: locked again
    let mut m = machine();
    m.fail
        .insert("systemctl start".into(), "exit code 1: failed".into());
    let e = unlock(&m, &v, &Secrets::new(Some("pw".into())))
        .await
        .unwrap_err();
    assert!(e.contains("locked again"), "{e}");
    assert_eq!(m.ran().last().unwrap(), "cryptsetup close rynas-vol2");
    // lock, without systemd: plain umount
    let mut m = machine();
    m.no_systemd = true;
    m.files
        .lock()
        .unwrap()
        .insert("/dev/mapper/rynas-vol2".into(), String::new());
    lock(&m, &v).await.unwrap();
    assert_eq!(m.ran(), ["umount /vol2", "cryptsetup close rynas-vol2"]);
}

/// The folders of the volume bound elsewhere (the users' Photos) go after its own mount and
/// before LUKS closes; when one cannot go, or the mapping stays in use, the volume is mounted
/// again instead of staying unmounted with its key in the kernel.
#[tokio::test]
async fn a_lock_takes_the_binds_down_or_mounts_the_volume_again() {
    let v = LuksVolume {
        label: "vol2".into(),
        device: "/dev/md/vol2".into(),
        mapper: "rynas-vol2".into(),
        mountpoint: "/vol2".into(),
    };
    let bound = || {
        let m = machine();
        let table = "\
24 1 0:23 / / rw shared:1 - ext4 /dev/md0 rw
61 24 0:47 / /vol2 rw shared:31 - btrfs /dev/mapper/rynas-vol2 rw
62 24 0:46 / /vol1 rw shared:30 - btrfs /dev/mapper/rynas-vol1 rw
70 24 0:47 /homes/ann/Photos /run/rynas/photos/roots/ann ro shared:40 - btrfs /dev/mapper/rynas-vol2 rw
";
        let mut f = m.files.lock().unwrap();
        f.insert(crate::mounts::HOST_MOUNTINFO.into(), table.into());
        f.insert("/dev/mapper/rynas-vol2".into(), String::new());
        drop(f);
        m
    };
    let reload = "systemctl try-reload-or-restart smbd.service nfs-server.service";
    let m = bound();
    lock(&m, &v).await.unwrap();
    assert_eq!(
        m.ran(),
        [reload, "systemctl stop vol2.mount", "systemctl stop run-rynas-photos-roots-ann.mount", "cryptsetup close rynas-vol2"]
    );
    // files open in the volume itself: nothing else is touched
    let mut m = bound();
    m.fail.insert("systemctl stop vol2.mount".into(), "exit code 1: target is busy".into());
    assert!(lock(&m, &v).await.unwrap_err().contains("files still open?"));
    assert_eq!(m.ran(), [reload, "systemctl stop vol2.mount"]);
    // a bind in use
    let mut m = bound();
    m.fail.insert("systemctl stop run-rynas".into(), "exit code 1: target is busy".into());
    let e = lock(&m, &v).await.unwrap_err();
    assert!(e.contains("/run/rynas/photos/roots/ann") && e.ends_with("the volume was mounted again"), "{e}");
    assert_eq!(m.ran()[3..], ["systemctl start vol2.mount", reload]);
    // the mapping still in use (a container holds a copy of the mount)
    let mut m = bound();
    m.fail.insert("cryptsetup close".into(), "exit code 5: Device rynas-vol2 is still in use.".into());
    let e = lock(&m, &v).await.unwrap_err();
    assert!(e.contains("still in use") && e.ends_with("the volume was mounted again"), "{e}");
    assert_eq!(m.ran()[4..], ["systemctl start vol2.mount", reload]);
}

#[test]
fn recovery_key_and_md_uuid_parsing() {
    assert_eq!(
        find_recovery_key(&format!("A key:\n\n    🔐 {KEY}\n\nPlease save")).as_deref(),
        Some(KEY)
    );
    assert_eq!(find_recovery_key("abcdefgh-abcdefgh"), None);
    assert_eq!(
        md_uuid_from_export("MD_LEVEL=raid1\nMD_UUID=a:b:c:d\n").as_deref(),
        Some("a:b:c:d")
    );
}

// ------------------------------------------------------------------------------- flexible RAID

/// The fixture NAS with two more 8 TB disks: sdd (4 TB) + sdf + sdg make a flexible volume
/// of two tiers.
fn flex_create() -> (Inventory, rynas_api_types::storage::StoragePlan, FakeMachine) {
    let mut inv = nas_inventory();
    add_disk(&mut inv, "sdf");
    add_disk(&mut inv, "sdg");
    let p = plan::plan_volume(
        &inv,
        &volume_req(&["sdd", "sdf", "sdg"], RaidLevel::Flex1, false, "flex"),
    );
    assert!(p.valid, "{:?}", p.errors);
    let mut m = FakeMachine::default();
    m.output(
        "mdadm --detail --export /dev/md/flex_t1",
        "MD_UUID=11111111:11111111:11111111:11111111\n",
    )
    .output(
        "mdadm --detail --export /dev/md/flex_t2",
        "MD_UUID=22222222:22222222:22222222:22222222\n",
    )
    .output(
        "blkid --probe --match-tag UUID --output value /dev/rynas_flex/data",
        "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee\n",
    );
    (inv, p, m)
}

#[tokio::test]
async fn flexible_volume_is_recorded_with_its_tiers() {
    let (inv, p, m) = flex_create();
    let disks: Vec<String> = ["sdd", "sdf", "sdg"].iter().map(|s| s.to_string()).collect();
    let out = create_volume(&m, &inv, &p, RaidLevel::Flex1, &disks, &Secrets::default(), 7)
        .await
        .unwrap();
    let r = &out.record;
    assert_eq!(r.md_uuid, "");
    assert_eq!(r.vg.as_deref(), Some("rynas_flex"));
    assert_eq!(
        r.tiers.iter().map(|t| (t.index, t.md_uuid.as_str())).collect::<Vec<_>>(),
        [
            (1, "11111111:11111111:11111111:11111111"),
            (2, "22222222:22222222:22222222:22222222")
        ]
    );
    assert_eq!(r.fs_uuid, "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee");
    assert!(matches!(&m.commits.lock().unwrap()[0], VolumeChange::Add(x) if x.tiers.len() == 2));
}

/// A failure after the logical volume exists undoes in reverse: the logical volume, the
/// group (deactivated before its arrays stop), the physical volumes, the arrays, then every
/// partition of every disk.
#[tokio::test]
async fn flexible_create_rolls_back_lvm_before_the_arrays() {
    let (inv, p, mut m) = flex_create();
    m.fail
        .insert("mkfs.btrfs".into(), "exit code 1: boom".into());
    {
        let mut f = m.files.lock().unwrap();
        for d in ["/dev/sdd1", "/dev/sdf1", "/dev/sdf2", "/dev/sdg1", "/dev/sdg2"] {
            f.insert(d.into(), String::new());
        }
    }
    let disks: Vec<String> = ["sdd", "sdf", "sdg"].iter().map(|s| s.to_string()).collect();
    let e = create_volume(&m, &inv, &p, RaidLevel::Flex1, &disks, &Secrets::default(), 7)
        .await
        .unwrap_err();
    assert!(e.contains("rolled back"), "{e}");
    let ran = m.ran();
    let at = ran.iter().position(|l| l.starts_with("mkfs.btrfs")).unwrap();
    assert_eq!(
        ran[at + 1..],
        [
            "lvremove --yes rynas_flex/data",
            "vgchange -an rynas_flex",
            "vgremove --yes rynas_flex",
            "pvremove --yes /dev/md/flex_t2",
            "pvremove --yes /dev/md/flex_t1",
            "mdadm --stop /dev/md/flex_t2",
            "mdadm --zero-superblock /dev/sdf2",
            "mdadm --zero-superblock /dev/sdg2",
            "mdadm --stop /dev/md/flex_t1",
            "mdadm --zero-superblock /dev/sdd1",
            "mdadm --zero-superblock /dev/sdf1",
            "mdadm --zero-superblock /dev/sdg1",
            "wipefs --all /dev/sdg1",
            "wipefs --all /dev/sdg2",
            "sgdisk --zap-all /dev/sdg",
            "wipefs --all /dev/sdg",
            "wipefs --all /dev/sdf1",
            "wipefs --all /dev/sdf2",
            "sgdisk --zap-all /dev/sdf",
            "wipefs --all /dev/sdf",
            "wipefs --all /dev/sdd1",
            "sgdisk --zap-all /dev/sdd",
            "wipefs --all /dev/sdd",
        ]
    );
    assert!(m.commits.lock().unwrap().is_empty());
}

/// The rollback of a cancelled creation waits for a busy LVM lock in earnest: the cancel does
/// not cut its pauses.
#[tokio::test]
async fn a_cancelled_creation_still_waits_for_the_lvm_lock() {
    let (inv, p, mut m) = flex_create();
    m.cancel_at = Some("mkfs.btrfs".into());
    m.fail.insert("vgremove".into(), "vgremove: Can't get lock for rynas_flex".into());
    let disks: Vec<String> = ["sdd", "sdf", "sdg"].iter().map(|s| s.to_string()).collect();
    let e = create_volume(&m, &inv, &p, RaidLevel::Flex1, &disks, &Secrets::default(), 7)
        .await
        .unwrap_err();
    assert!(e.contains("NOT rolled back"), "{e}");
    assert!(*m.paused.lock().unwrap() >= LVM_LOCK_RETRY);
}

/// A growth that makes a new top tier commits the updated record (the new tier's UUID read
/// from md) before the tier becomes a physical volume.
#[tokio::test]
async fn flexible_growth_commits_the_new_tier_before_pvcreate() {
    use crate::tests_support::{FlexState, flex_inventory};
    use rynas_api_types::storage::{TierRecord, VolumeRecord};
    let mut inv = flex_inventory(FlexState::Healthy, true);
    let (u1, u2) = (
        "4f1c2a9e:7b3d5e60:81a2c3d4:e5f60718",
        "5f1c2a9e:7b3d5e60:81a2c3d4:e5f60718",
    );
    inv.arrays.iter_mut().find(|a| a.name == "md126").unwrap().uuid = Some(u1.into());
    inv.arrays.iter_mut().find(|a| a.name == "md127").unwrap().uuid = Some(u2.into());
    let record = VolumeRecord {
        label: "vol2".into(),
        level: RaidLevel::Flex1,
        tiers: vec![
            TierRecord { index: 1, md_uuid: u1.into() },
            TierRecord { index: 2, md_uuid: u2.into() },
        ],
        vg: Some("rynas_vol2".into()),
        fs_uuid: "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee".into(),
        mountpoint: "/vol2".into(),
        options: "noatime".into(),
        ..Default::default()
    };
    inv.records = Some(vec![record.clone()]);
    for n in ["sdd", "sde"] {
        let mut d = inv.disks[0].clone();
        d.name = n.into();
        d.path = format!("/dev/{n}");
        d.size = 12_000_138_625_024;
        d.used_by.clear();
        inv.disks.push(d);
    }
    inv.flex = crate::flex::detect::detect(&inv, inv.records.as_deref(), crate::flex::tiers::MIN_TIER);
    let p = plan::plan_grow(
        &inv,
        &GrowPlanRequest {
            array: String::new(),
            disks: vec!["sdd".into(), "sde".into()],
            level: None,
            volume: Some("vol2".into()),
        },
    );
    assert!(p.valid, "{:?}", p.errors);
    let mut m = FakeMachine::default();
    m.output(
        "mdadm --detail --export /dev/md/vol2_t3",
        "MD_UUID=33333333:33333333:33333333:33333333\n",
    );
    // the new disks are checked again after each wait
    for n in ["sdd", "sde"] {
        let (line, out) = lsblk_identity(&inv, n, None);
        m.output(&line, &out);
    }
    {
        let mut f = m.files.lock().unwrap();
        for a in ["md126", "md127"] {
            f.insert(format!("/sys/block/{a}/md/sync_action"), "idle\n".into());
        }
    }
    let disks = vec!["sdd".to_string(), "sde".to_string()];
    run_plan_with(&m, &inv, &p, &disks, &Secrets::default(), Some(record))
        .await
        .unwrap();
    let ran = m.ran();
    let create = ran.iter().position(|l| l.starts_with("mdadm --create /dev/md/vol2_t3")).unwrap();
    let commit = ran.iter().position(|l| l.starts_with("commit Update")).unwrap();
    let pv = ran.iter().position(|l| l == "pvcreate --yes --force /dev/md/vol2_t3").unwrap();
    assert!(create < commit && commit < pv, "{ran:?}");
    {
        let commits = m.commits.lock().unwrap();
        let VolumeChange::Update(r) = &commits[0] else { panic!("{commits:?}") };
        assert_eq!(
            r.tiers.iter().map(|t| (t.index, t.md_uuid.as_str())).collect::<Vec<_>>(),
            [(1, u1), (2, u2), (3, "33333333:33333333:33333333:33333333")]
        );
    }
    // a failure once an array changed: nothing is rolled back, the report says so
    let mut m = FakeMachine::default();
    m.fail.insert("mdadm --grow".into(), "exit code 1: boom".into());
    let e = run_plan_with(&m, &inv, &p, &disks, &Secrets::default(), None)
        .await
        .unwrap_err();
    assert!(e.contains("nothing was rolled back"), "{e}");
}

/// lsblk's answer for a disk of the inventory (serial, WWN and size as lsblk prints them).
fn lsblk_identity(inv: &Inventory, disk: &str, serial: Option<&str>) -> (String, String) {
    let d = inv.disks.iter().find(|d| d.name == disk).unwrap();
    let j = serde_json::json!({"blockdevices": [{
        "serial": serial.unwrap_or(&d.serial),
        "wwn": d.wwn,
        "size": d.size,
    }]});
    (
        format!("lsblk --json --nodeps --bytes --output SERIAL,WWN,SIZE /dev/{disk}"),
        j.to_string(),
    )
}

/// lsblk's answer for the partitions of `disk` before a replaced disk is cleared: (kernel
/// name, number, partition label, holds an md array).
fn lsblk_parts(disk: &str, parts: &[(&str, u32, &str, bool)]) -> (String, String) {
    let children: Vec<serde_json::Value> = parts
        .iter()
        .map(|(k, n, l, md)| {
            let held: Vec<serde_json::Value> = if *md {
                vec![serde_json::json!({"kname": "md125", "type": "raid1", "mountpoint": null})]
            } else {
                Vec::new()
            };
            serde_json::json!({"kname": k, "type": "part", "partn": n, "partlabel": l, "mountpoint": null, "children": held})
        })
        .collect();
    let j = serde_json::json!({"blockdevices": [{"kname": disk, "type": "disk", "partn": null, "partlabel": null, "mountpoint": null, "children": children}]});
    (
        format!("lsblk --json --bytes --output KNAME,TYPE,PARTN,PARTLABEL,MOUNTPOINT /dev/{disk}"),
        j.to_string(),
    )
}

/// Right before the replaced disk is cleared, what each step erases is still a slice of the
/// volume and unused: a partition of another volume, one holding an array, or one the
/// kernel will not let go is left alone (best effort: the plan goes on).
#[tokio::test]
async fn the_replaced_disk_is_checked_again_right_before_it_is_cleared() {
    use crate::tests_support::{FlexState, flex_inventory};
    let mut inv = flex_inventory(FlexState::DiskFaulty, true);
    let mut d = inv.disks[0].clone();
    d.name = "sdd".into();
    d.path = "/dev/sdd".into();
    d.serial = "NEW-DISK".into();
    d.size = 8_001_563_222_016;
    d.used_by.clear();
    inv.disks.push(d);
    let req = ReplacePlanRequest {
        array: String::new(),
        old: "sdb".into(),
        new_disk: "sdd".into(),
        volume: Some("vol2".into()),
    };
    let p = plan::plan_replace(&inv, &req);
    assert!(p.valid, "{:?}", p.errors);
    let disks = vec!["sdd".to_string()];
    let run = |parts: &[(&str, u32, &str, bool)], busy: &[&str]| {
        let mut m = FakeMachine::default();
        let (line, out) = lsblk_identity(&inv, "sdb", None);
        m.output(&line, &out);
        let (line, out) = lsblk_identity(&inv, "sdd", None);
        m.output(&line, &out);
        let (line, out) = lsblk_parts("sdb", parts);
        m.output(&line, &out);
        m.busy = busy.iter().map(|s| s.to_string()).collect();
        {
            let mut f = m.files.lock().unwrap();
            for a in ["md126", "md127"] {
                f.insert(format!("/sys/block/{a}/md/sync_action"), "idle\n".into());
                f.insert(format!("/sys/block/{a}/md/degraded"), "0\n".into());
            }
        }
        m
    };
    let erased = |m: &FakeMachine| {
        m.ran()
            .into_iter()
            .filter(|l| l.starts_with("mdadm --zero-superblock /dev/sdb") || l.starts_with("sgdisk --zap-all /dev/sdb"))
            .collect::<Vec<_>>()
    };
    let ours = [("sdb1", 1, "rynas-vol2-t1", false), ("sdb2", 2, "rynas-vol2-t2", false)];
    // still the volume's slices, unused: cleared
    let m = run(&ours, &[]);
    run_plan_with(&m, &inv, &p, &disks, &Secrets::default(), None).await.unwrap();
    assert_eq!(erased(&m).len(), 3, "{:?}", m.ran());
    // a partition of something else by now: the table stays (the slices lose their superblocks)
    let m = run(&[ours[0], ours[1], ("sdb3", 3, "data", false)], &[]);
    run_plan_with(&m, &inv, &p, &disks, &Secrets::default(), None).await.unwrap();
    assert!(!m.ran().iter().any(|l| l.starts_with("sgdisk --zap-all /dev/sdb")), "{:?}", m.ran());
    assert!(m.logged().contains("sdb3 is not a slice of this volume now"), "{}", m.logged());
    // an array assembled on a slice again: that slice and the table stay
    let m = run(&[("sdb1", 1, "rynas-vol2-t1", true), ours[1]], &[]);
    run_plan_with(&m, &inv, &p, &disks, &Secrets::default(), None).await.unwrap();
    assert_eq!(erased(&m), ["mdadm --zero-superblock /dev/sdb2"], "{:?}", m.ran());
    assert!(m.logged().contains("sdb1 is in use now"), "{}", m.logged());
    // the kernel holds the disk: nothing erased
    let m = run(&ours, &["/dev/sdb1", "/dev/sdb2", "/dev/sdb"]);
    run_plan_with(&m, &inv, &p, &disks, &Secrets::default(), None).await.unwrap();
    assert!(erased(&m).is_empty(), "{:?}", m.ran());
}

/// `wipefs --all` is checked like the other erasing commands: of one slice, that slice must
/// still be the volume's and unused; of the whole disk, every partition must be.
#[tokio::test]
async fn wipefs_of_a_leftover_disk_is_checked_again() {
    let ours = [("sdb1", 1, "rynas-vol2-t1", false), ("sdb2", 2, "rynas-vol2-t2", false)];
    let machine = |parts: &[(&str, u32, &str, bool)]| {
        let mut m = FakeMachine::default();
        let (line, out) = lsblk_parts("sdb", parts);
        m.output(&line, &out);
        m
    };
    let argv = |dev: &str| vec!["wipefs".to_string(), "--all".into(), dev.into()];
    let m = machine(&ours);
    assert_eq!(still_leftover(&m, &argv("/dev/sdb1"), "sdb", "vol2").await, Ok(()));
    assert_eq!(still_leftover(&m, &argv("/dev/sdb"), "sdb", "vol2").await, Ok(()));
    // another partition on the disk: a slice may go, the whole disk never
    let m = machine(&[ours[0], ours[1], ("sdb3", 3, "data", false)]);
    assert_eq!(still_leftover(&m, &argv("/dev/sdb2"), "sdb", "vol2").await, Ok(()));
    let e = still_leftover(&m, &argv("/dev/sdb"), "sdb", "vol2").await.unwrap_err();
    assert!(e.contains("sdb3 is not a slice of this volume"), "{e}");
    let e = still_leftover(&m, &argv("/dev/sdb3"), "sdb", "vol2").await.unwrap_err();
    assert!(e.contains("sdb3 is not a slice of this volume"), "{e}");
    // a slice holding an array again
    let m = machine(&[("sdb1", 1, "rynas-vol2-t1", true), ours[1]]);
    let e = still_leftover(&m, &argv("/dev/sdb1"), "sdb", "vol2").await.unwrap_err();
    assert!(e.contains("sdb1 is in use"), "{e}");
}

/// The replaced disk is cleared last, best effort, and only while it is still the disk the
/// plan was made for.
#[tokio::test]
async fn flexible_replace_clears_the_old_disk_only_if_it_is_still_that_disk() {
    use crate::tests_support::{FlexState, flex_inventory};
    let mut inv = flex_inventory(FlexState::DiskFaulty, true);
    let mut d = inv.disks[0].clone();
    d.name = "sdd".into();
    d.path = "/dev/sdd".into();
    d.serial = "NEW-DISK".into();
    d.size = 8_001_563_222_016;
    d.used_by.clear();
    inv.disks.push(d);
    let p = plan::plan_replace(
        &inv,
        &ReplacePlanRequest {
            array: String::new(),
            old: "sdb".into(),
            new_disk: "sdd".into(),
            volume: Some("vol2".into()),
        },
    );
    assert!(p.valid, "{:?}", p.errors);
    assert!(p.steps.iter().any(|s| s.best_effort && s.destroys == ["sdb"]));
    let machine = |serial: Option<&str>| {
        let mut m = FakeMachine::default();
        let (line, out) = lsblk_identity(&inv, "sdb", serial);
        m.output(&line, &out);
        let (line, out) = lsblk_parts("sdb", &[("sdb1", 1, "rynas-vol2-t1", false), ("sdb2", 2, "rynas-vol2-t2", false)]);
        m.output(&line, &out);
        // the new disk is checked again after each wait
        let (line, out) = lsblk_identity(&inv, "sdd", None);
        m.output(&line, &out);
        {
            let mut f = m.files.lock().unwrap();
            for a in ["md126", "md127"] {
                f.insert(format!("/sys/block/{a}/md/sync_action"), "idle\n".into());
                f.insert(format!("/sys/block/{a}/md/degraded"), "0\n".into());
            }
        }
        m
    };
    let disks = vec!["sdd".to_string()];
    // the same disk: cleared
    let m = machine(None);
    run_plan_with(&m, &inv, &p, &disks, &Secrets::default(), None).await.unwrap();
    let ran = m.ran();
    let zero = ran.iter().position(|l| l == "mdadm --zero-superblock /dev/sdb1").unwrap();
    // which disk it is, then what is on it now
    assert!(ran[zero - 2].starts_with("lsblk --json --nodeps"), "{ran:?}");
    assert!(ran[zero - 1].starts_with("lsblk --json --bytes --output KNAME"), "{ran:?}");
    assert_eq!(ran.last().unwrap(), "sgdisk --zap-all /dev/sdb");
    // another disk under the name by now: left alone, the plan still succeeds
    let m = machine(Some("SOMEONE-ELSE"));
    run_plan_with(&m, &inv, &p, &disks, &Secrets::default(), None).await.unwrap();
    assert!(!m.ran().iter().any(|l| l.contains("/dev/sdb") && !l.starts_with("lsblk") && !l.contains("--remove")), "{:?}", m.ran());
    assert!(m.logged().contains("is not the disk the plan was made for"), "{}", m.logged());
    // an unreadable old disk: a warning, the rest of the clearing still runs
    let mut m = machine(None);
    m.fail.insert("mdadm --zero-superblock /dev/sdb1".into(), "exit code 1: read error".into());
    run_plan_with(&m, &inv, &p, &disks, &Secrets::default(), None).await.unwrap();
    assert!(m.logged().contains("WARNING: exit code 1: read error"), "{}", m.logged());
    assert_eq!(m.ran().last().unwrap(), "sgdisk --zap-all /dev/sdb");
    // but a failure of any other step still fails the plan
    let mut m = machine(None);
    m.fail.insert("mdadm /dev/md126 --add".into(), "exit code 1: boom".into());
    assert!(run_plan_with(&m, &inv, &p, &disks, &Secrets::default(), None).await.is_err());
}

/// A wait names how many slots may stay empty after it: met with that many, at once.
#[tokio::test]
async fn a_wait_accepts_the_slots_the_plan_leaves_empty() {
    use rynas_api_types::storage::{PlanAction, PlanStepKind, StoragePlan};
    let inv = nas_inventory();
    let plan = StoragePlan {
        operation: "complete_growth".into(),
        valid: true,
        steps: vec![crate::plan::wait(
            crate::plan::d(PlanStepKind::WaitRebuild),
            "/sys/block/md9/md/sync_action == idle, degraded <= 1",
        )],
        ..Default::default()
    };
    let m = FakeMachine::default();
    {
        let mut f = m.files.lock().unwrap();
        f.insert("/sys/block/md9/md/sync_action".into(), "idle\n".into());
        f.insert("/sys/block/md9/md/degraded".into(), "1\n".into());
    }
    run_plan(&m, &inv, &plan, &[], &Secrets::default()).await.unwrap();
    let mut bad = plan.clone();
    bad.steps[0].action = PlanAction::Wait {
        condition: "/sys/block/md9/md/sync_action == idle, degraded <= x".into(),
    };
    assert!(run_plan(&m, &inv, &bad, &[], &Secrets::default()).await.is_err());
}

fn plan_of(steps: Vec<rynas_api_types::storage::PlanStep>) -> rynas_api_types::storage::StoragePlan {
    rynas_api_types::storage::StoragePlan {
        operation: "complete_growth".into(),
        valid: true,
        steps,
        ..Default::default()
    }
}

fn wait_step(condition: &str) -> rynas_api_types::storage::PlanStep {
    crate::plan::wait(crate::plan::d(rynas_api_types::storage::PlanStepKind::WaitRebuild), condition)
}

fn cmd_step(argv: &[&str]) -> rynas_api_types::storage::PlanStep {
    crate::plan::cmd(crate::plan::d(rynas_api_types::storage::PlanStepKind::AddForRebuild), argv)
}

/// md is done but more members are missing than the step leaves: a disk failed during the
/// operation. The wait ends with that error instead of polling forever.
#[tokio::test]
async fn a_wait_ends_when_a_disk_fails_during_the_operation() {
    let inv = nas_inventory();
    for (condition, degraded) in [
        ("/sys/block/md9/md/sync_action == idle", "1"),
        ("/sys/block/md9/md/sync_action == idle, degraded <= 1", "2"),
    ] {
        let m = FakeMachine::default();
        {
            let mut f = m.files.lock().unwrap();
            f.insert("/sys/block/md9/md/sync_action".into(), "idle\n".into());
            f.insert("/sys/block/md9/md/degraded".into(), format!("{degraded}\n"));
        }
        let e = run_plan(&m, &inv, &plan_of(vec![wait_step(condition)]), &[], &Secrets::default())
            .await
            .unwrap_err();
        assert!(e.contains("a disk failed during the operation"), "{e}");
        assert!(e.contains("replace the failed disk"), "{e}");
    }
    // a scrub's wait does not look at missing members
    let m = FakeMachine::default();
    {
        let mut f = m.files.lock().unwrap();
        f.insert("/sys/block/md9/md/sync_action".into(), "idle\n".into());
        f.insert("/sys/block/md9/md/degraded".into(), "1\n".into());
    }
    let mut scrub = plan_of(vec![wait_step("/sys/block/md9/md/sync_action == idle")]);
    scrub.operation = "scrub".into();
    run_plan(&m, &inv, &scrub, &[], &Secrets::default()).await.unwrap();
}

/// LVM, md changes, LUKS and btrfs resizes and partition tables are never killed half way:
/// a cancel stops the plan after them, and no short timeout applies.
#[tokio::test]
async fn critical_commands_finish_before_a_cancel_stops_the_plan() {
    let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
    for argv in [
        &["lvextend", "-l", "+100%FREE", "rynas_vol2/data"][..],
        &["pvresize", "/dev/md/vol2_t1"],
        &["vgextend", "rynas_vol2", "/dev/md/vol2_t2"],
        &["mdadm", "--grow", "/dev/md2", "--raid-devices=4"],
        &["mdadm", "/dev/md2", "--add", "/dev/sdf1"],
        &["mdadm", "--create", "/dev/md/vol2_t1", "--run"],
        &["cryptsetup", "resize", "--key-file", "-", "rynas-vol1"],
        &["btrfs", "filesystem", "resize", "max", "/vol1"],
        &["sgdisk", "--new=1:0:-128M", "/dev/sdf"],
        &["partx", "--update", "--nr", "3", "/dev/sdb"],
    ] {
        assert!(critical(&s(argv)), "{argv:?}");
        assert_eq!(timeout_for(&s(argv)), CRITICAL_TIMEOUT, "{argv:?}");
    }
    for argv in [
        &["mdadm", "--detail", "--export", "/dev/md2"][..],
        &["cryptsetup", "luksFormat", "/dev/md2"],
        &["btrfs", "scrub", "start", "/vol1"],
        &["wipefs", "--all", "/dev/sdf"],
        &["mkfs.btrfs", "/dev/md2"],
    ] {
        assert!(!critical(&s(argv)), "{argv:?}");
    }
    let inv = nas_inventory();
    let m = FakeMachine {
        cancel_at: Some("lvextend".into()),
        ..Default::default()
    };
    let plan = plan_of(vec![
        cmd_step(&["lvextend", "-l", "+100%FREE", "rynas_vol2/data"]),
        cmd_step(&["btrfs", "filesystem", "resize", "max", "/vol2"]),
    ]);
    let e = run_plan(&m, &inv, &plan, &[], &Secrets::default()).await.unwrap_err();
    assert!(e.contains("cancelled"), "{e}");
    // lvextend ran to its end, the resize after it never started
    assert_eq!(m.ran(), ["lvextend -l +100%FREE rynas_vol2/data"]);
}

/// After a wait, every disk a step writes to is checked again (serial, WWN, size): its
/// kernel name may belong to another disk by then. Taking a member out is not a write.
#[tokio::test]
async fn disks_are_checked_again_after_a_wait() {
    let mut inv = nas_inventory();
    add_disk(&mut inv, "sdf");
    let plan = plan_of(vec![
        cmd_step(&["mdadm", "/dev/md2", "--add", "/dev/sdf1"]),
        wait_step("/sys/block/md2/md/sync_action == idle"),
        cmd_step(&["mdadm", "/dev/md2", "--remove", "/dev/sdb1"]),
        cmd_step(&["mdadm", "/dev/md2", "--add", "/dev/sdf2"]),
        cmd_step(&["sgdisk", "--new=3:0:0", "/dev/sdf"]),
    ]);
    let machine = |serial: Option<&str>| {
        let mut m = FakeMachine::default();
        let (line, out) = lsblk_identity(&inv, "sdf", serial);
        m.output(&line, &out);
        {
            let mut f = m.files.lock().unwrap();
            f.insert("/sys/block/md2/md/sync_action".into(), "idle\n".into());
            f.insert("/sys/block/md2/md/degraded".into(), "0\n".into());
        }
        m
    };
    let m = machine(None);
    run_plan(&m, &inv, &plan, &["sdf".into()], &Secrets::default()).await.unwrap();
    let ran = m.ran();
    let lsblk = |l: &String| l.starts_with("lsblk");
    // none before the wait, none for the removal, one for sdf after it (once per wait)
    assert_eq!(ran.iter().filter(|l| lsblk(l)).count(), 1, "{ran:?}");
    let add = ran.iter().position(|l| l == "mdadm /dev/md2 --add /dev/sdf2").unwrap();
    assert!(lsblk(&ran[add - 1]), "{ran:?}");
    // another disk under sdf's name by then: the step is refused
    let m = machine(Some("SOMEONE-ELSE"));
    let e = run_plan(&m, &inv, &plan, &["sdf".into()], &Secrets::default()).await.unwrap_err();
    assert!(e.contains("is not the disk the plan was made for"), "{e}");
    assert!(!m.ran().contains(&"mdadm /dev/md2 --add /dev/sdf2".to_string()));
    // which disks a command writes to
    let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
    let names = |argv: &[&str]| disks_written(&s(argv), &inv).iter().map(|d| d.name.clone()).collect::<Vec<_>>();
    assert_eq!(names(&["sgdisk", "--replicate=/dev/sdf", "/dev/sda"]), ["sdf", "sda"]);
    assert_eq!(names(&["mdadm", "/dev/md2", "--add", "/dev/nvme0n1p2"]), ["nvme0n1"]);
    assert!(names(&["mdadm", "/dev/md2", "--fail", "/dev/sdb1"]).is_empty());
    assert!(names(&["mdadm", "--grow", "/dev/md2", "--raid-devices=4"]).is_empty());
}

/// Every LVM command fails at once on a held lock instead of waiting without limit, and the
/// step retries it for a bounded time; other commands run as the plan wrote them.
#[tokio::test]
async fn lvm_commands_never_wait_for_a_lock_without_limit() {
    let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
    assert_eq!(
        lvm_no_wait(s(&["vgchange", "-ay", "rynas_vol2"])),
        s(&["vgchange", "--config", LVM_NO_WAIT, "-ay", "rynas_vol2"])
    );
    assert_eq!(lvm_no_wait(s(&["mdadm", "--run", "/dev/md127"])), s(&["mdadm", "--run", "/dev/md127"]));
    assert!(lvm_lock_busy("vgchange: exit code Some(5): /run/lock/lvm/V_rynas_vol2:aux: flock failed: Resource temporarily unavailable"));
    assert!(lvm_lock_busy("Can't get lock for rynas_vol2."));
    assert!(!lvm_lock_busy("Volume group \"rynas_vol2\" not found"));
    // runs with the setting
    let m = machine();
    run_commands(&m, vec![s(&["lvextend", "-l", "+100%FREE", "rynas_vol2/data"])]).await.unwrap();
    assert_eq!(m.ran(), ["lvextend -l +100%FREE rynas_vol2/data"]);
    assert_eq!(
        m.lvm_no_wait.lock().unwrap().clone(),
        [s(&["lvextend", "--config", LVM_NO_WAIT, "-l", "+100%FREE", "rynas_vol2/data"])]
    );
    // a lock held all along: retried for a while, then the step fails
    let mut m = machine();
    m.fail.insert("lvextend".into(), "lvextend: Can't get lock for rynas_vol2".into());
    let e = run_commands(&m, vec![s(&["lvextend", "-l", "+100%FREE", "rynas_vol2/data"])]).await.unwrap_err();
    assert!(e.contains("still holds the lock"), "{e}");
    let tries = m.ran().len() as u64;
    assert_eq!(tries, LVM_LOCK_RETRY.as_secs() / 3 + 1);
    assert!(m.paused.lock().unwrap().is_zero(), "a cancel ends this wait");
    // another failure is not retried
    let mut m = machine();
    m.fail.insert("lvextend".into(), "lvextend: Insufficient free space".into());
    assert!(run_commands(&m, vec![s(&["lvextend", "-l", "+100%FREE", "rynas_vol2/data"])]).await.is_err());
    assert_eq!(m.ran().len(), 1);
}

/// `mdadm --grow --continue` stays with a reshape that may take days without systemd: never
/// killed after the day other critical commands get.
#[test]
fn a_resumed_reshape_is_not_killed_after_a_day() {
    let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
    let t = timeout_for(&s(&["mdadm", "--grow", "--continue", "/dev/md/vol2_t1"]));
    assert_eq!(t, RESHAPE_TIMEOUT);
    assert!(t > CRITICAL_TIMEOUT * 30);
    assert_eq!(timeout_for(&s(&["mdadm", "--grow", "/dev/md2", "--raid-devices=4"])), CRITICAL_TIMEOUT);
}

/// A scrub's progress fills its own step of the plan, never 100 before the plan ends.
#[test]
fn scrub_progress_fills_its_step() {
    assert_eq!(step_pct(0, 1, 0.0), 0);
    assert_eq!(step_pct(0, 1, 0.61), 61);
    assert_eq!(step_pct(0, 1, 1.0), 99);
    // after the md check (step 1 of 3 done), half of the btrfs scrub
    assert_eq!(step_pct(2, 3, 0.5), 83);
    assert_eq!(step_pct(0, 0, 2.0), 99);
}

/// The status reads run beside the scrub command and stop with it; the command's result is
/// the step's.
#[tokio::test]
async fn progress_reads_run_while_the_command_runs() {
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::task::Poll;
    // a command that needs three polls, a side that counts its polls and never ends
    let mut left = 3u32;
    let work = std::future::poll_fn(move |cx| {
        if left == 0 {
            return Poll::Ready("done");
        }
        left -= 1;
        cx.waker().wake_by_ref();
        Poll::Pending
    });
    let polls = AtomicU32::new(0);
    let side = std::future::poll_fn(|_| {
        polls.fetch_add(1, Ordering::SeqCst);
        Poll::<()>::Pending
    });
    assert_eq!(with_progress(work, side).await, "done");
    assert_eq!(polls.load(Ordering::SeqCst), 3);
}

// ------------------------------------------------------------------ a new recovery key

fn vol2_luks() -> LuksVolume {
    LuksVolume {
        label: "vol2".into(),
        device: "/dev/md/vol2".into(),
        mapper: "rynas-vol2".into(),
        mountpoint: "/vol2".into(),
    }
}

const SLOTS: &str = "SLOT TYPE\n   0 password\n   1 recovery\n";

#[test]
fn the_recovery_slots_are_read_from_the_list() {
    assert_eq!(recovery_slots(SLOTS), [1]);
    assert_eq!(recovery_slots("SLOT TYPE\n   0 recovery\n   3 recovery\n"), [0, 3]);
    assert!(recovery_slots("SLOT TYPE\n   0 password\n").is_empty());
}

#[tokio::test]
async fn a_new_recovery_key_is_enrolled_before_the_old_one_goes() {
    let mut m = machine();
    m.output("systemd-cryptenroll /dev/md/vol2", SLOTS);
    let out = new_recovery_key(&m, &vol2_luks(), &Secrets::new(Some("secret phrase".into()))).await.unwrap();
    assert_eq!(out.key, KEY);
    assert_eq!(out.problem, None);
    assert_eq!(
        m.ran(),
        [
            "systemd-cryptenroll /dev/md/vol2",
            "cryptsetup open --test-passphrase --key-file - /dev/md/vol2 <stdin>",
            "systemd-cryptenroll --recovery-key --unlock-key-file=/dev/stdin /dev/md/vol2 <stdin>",
            "systemd-cryptenroll --wipe-slot=1 /dev/md/vol2",
            &format!("rm -f {}", header_backup_path("vol2")),
            &format!("cryptsetup luksHeaderBackup /dev/md/vol2 --header-backup-file {}", header_backup_path("vol2")),
        ]
    );
    assert!(!m.logged().contains(KEY) && !m.logged().contains("secret phrase"));
}

#[tokio::test]
async fn a_wrong_passphrase_changes_no_recovery_key() {
    let mut m = machine();
    m.output("systemd-cryptenroll /dev/md/vol2", SLOTS);
    m.fail.insert("cryptsetup open --test-passphrase".into(), "cryptsetup: exit code 2: No key available".into());
    let e = new_recovery_key(&m, &vol2_luks(), &Secrets::new(Some("wrong".into()))).await.err().unwrap();
    assert_eq!(e, "wrong passphrase or recovery key");
    assert_eq!(m.ran().len(), 2);
}

#[tokio::test]
async fn the_new_recovery_key_is_given_even_when_the_old_one_stays() {
    let mut m = machine();
    m.output("systemd-cryptenroll /dev/md/vol2", SLOTS);
    m.fail.insert("systemd-cryptenroll --wipe-slot".into(), "exit code 1".into());
    let out = new_recovery_key(&m, &vol2_luks(), &Secrets::new(Some("secret phrase".into()))).await.unwrap();
    assert_eq!(out.key, KEY);
    assert!(out.problem.unwrap().contains("still opens the volume"));
}
