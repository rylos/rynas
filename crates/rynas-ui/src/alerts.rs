//! Alerts and storage health derived from the data the UI already has (metrics sample,
//! hardware status, storage overview). Pure functions: the notification center and the
//! dashboard widgets localize the result, the tests run on the host.

use rynas_api_types::{ArrayStatus, Filesystem, HardwareStatus, MetricsSample, RaidArray, StorageOverview};

use crate::i18n::tf;
use crate::ui::{Tone, temp_limits, usage_tone};

/// One active alert. `title`/`text` are i18n keys, `args` fill the `{name}` placeholders.
#[derive(Clone, Debug, PartialEq)]
pub struct Alert {
    /// Stable id, e.g. "temp:cpu:warn", "array:md2:degraded": the "read" state hangs on it.
    pub key: String,
    pub tone: Tone,
    pub title: &'static str,
    pub text: &'static str,
    pub args: Vec<(&'static str, String)>,
    /// Page that shows the details.
    pub route: &'static str,
}

/// A temperature reading from any source: (id, label, °C). Bay ids are "bay{n}".
pub type Reading = (String, String, f32);

/// A fan's name in the UI language: providers name them "Fan 1", "Fan 2"…
pub fn fan_label(label: &str) -> String {
    match label.strip_prefix("Fan ") {
        Some(n) if !n.is_empty() && n.chars().all(|c| c.is_ascii_digit()) => tf("hw.fan_n", &[("n", n)]),
        _ => label.to_string(),
    }
}

/// Every temperature once: the sample's sensors plus the provider's bays that the server did
/// not already merge into the sample (it does on Synology, the demo does not).
pub fn all_temps(sample: Option<&MetricsSample>, hw: Option<&HardwareStatus>) -> Vec<Reading> {
    let mut v: Vec<Reading> = sample
        .map(|s| s.temps.iter().filter_map(|t| t.celsius.map(|c| (t.id.clone(), t.label.clone(), c))).collect())
        .unwrap_or_default();
    if let Some(h) = hw {
        v.extend(h.board_temps.iter().filter_map(|t| t.celsius.map(|c| (t.id.clone(), t.label.clone(), c))));
        for b in &h.bays {
            let id = format!("bay{}", b.number);
            if let Some(c) = b.celsius
                && !v.iter().any(|(i, _, _)| *i == id)
            {
                v.push((id, format!("{} {}", crate::i18n::t("sto.bay"), b.number), c));
            }
        }
    }
    v
}

/// The array's health (the server's [`ArrayStatus`]) as (tone, i18n key).
pub fn array_status(a: &RaidArray) -> (Tone, &'static str) {
    match a.status {
        ArrayStatus::Degraded => (Tone::Warn, "health.degraded"),
        ArrayStatus::Failed => (Tone::Err, "health.failed"),
        ArrayStatus::Syncing => (
            Tone::Info,
            match a.sync_action() {
                Some("recovery") => "sto.sync.recovery",
                Some("check") => "sto.sync.check",
                Some("repair") => "sto.sync.repair",
                Some("reshape") => "sto.sync.reshape",
                _ => "health.syncing",
            },
        ),
        ArrayStatus::Healthy => (Tone::Ok, "health.healthy"),
        ArrayStatus::Unknown => (Tone::Unknown, "health.unknown"),
    }
}

/// Remote file systems (SMB/NFS/SSHFS mounts…): listed apart, never counted as local storage.
pub fn is_network_fs(fstype: &str) -> bool {
    matches!(fstype, "cifs" | "smb3" | "smbfs" | "nfs" | "nfs4" | "fuse.sshfs" | "sshfs" | "9p" | "ceph" | "glusterfs" | "fuse.glusterfs" | "davfs" | "fuse.rclone")
}

/// A volume of the NAS: local and not on a removable/USB disk. A full USB disk is the
/// owner's business, not a storage problem: it is listed apart and counts for nothing.
pub fn is_nas_volume(f: &Filesystem) -> bool {
    !is_network_fs(&f.fstype) && !f.removable
}

pub fn fs_pct(used: u64, size: u64) -> f64 {
    if size == 0 { 0.0 } else { used as f64 * 100.0 / size as f64 }
}

/// Overall storage state as (tone, i18n key): failure > degraded/full > resync > healthy.
pub fn storage_health(st: &StorageOverview) -> (Tone, &'static str) {
    let arrays: Vec<Tone> = st.arrays.iter().map(|a| array_status(a).0).collect();
    if arrays.contains(&Tone::Err) {
        (Tone::Err, "h.err")
    } else if arrays.contains(&Tone::Warn) || st.filesystems.iter().filter(|f| is_nas_volume(f)).any(|f| usage_tone(fs_pct(f.used, f.size)) == Tone::Err) {
        (Tone::Warn, "h.warn")
    } else if arrays.contains(&Tone::Info) {
        (Tone::Info, "notif.array_sync")
    } else {
        (Tone::Ok, "h.ok")
    }
}

/// Degrees a sensor must drop below its warning threshold before its alert clears, so a
/// reading hovering on the threshold does not flap.
const HYSTERESIS: f32 = 3.0;

fn c_str(c: f32) -> String {
    crate::i18n::celsius(c)
}

/// Active alerts, most severe first. `prev` is the previous result (hysteresis).
pub fn derive(
    sample: Option<&MetricsSample>,
    hw: Option<&HardwareStatus>,
    st: Option<&StorageOverview>,
    cpu_offset: f32,
    prev: &[Alert],
) -> Vec<Alert> {
    let mut out = Vec::new();
    let hw_route = if hw.is_some_and(|h| h.provider.is_some()) { "/hardware" } else { "/" };

    if let Some(h) = hw {
        let mut any_fan = false;
        for f in h.fans.iter().filter(|f| f.alarm) {
            any_fan = true;
            out.push(Alert {
                key: format!("fan:{}", f.label),
                tone: Tone::Err,
                title: "notif.fan_fail",
                text: "notif.fan_fail_text",
                args: vec![("label", fan_label(&f.label))],
                route: "/hardware",
            });
        }
        if h.fan_fail && !any_fan {
            out.push(Alert {
                key: "fan".into(),
                tone: Tone::Err,
                title: "notif.fan_fail",
                text: "notif.fan_fail_any",
                args: vec![],
                route: "/hardware",
            });
        }
    }

    for (id, label, c) in all_temps(sample, hw) {
        let (warn, crit) = temp_limits(&id, cpu_offset);
        let was = prev.iter().any(|a| a.key.starts_with(&format!("temp:{id}:")));
        let (tone, level, limit) = if c >= crit {
            (Tone::Err, "crit", crit)
        } else if c >= warn || (was && c >= warn - HYSTERESIS) {
            (Tone::Warn, "warn", warn)
        } else {
            continue;
        };
        out.push(Alert {
            key: format!("temp:{id}:{level}"),
            tone,
            title: if tone == Tone::Err { "notif.temp_crit" } else { "notif.temp_warn" },
            text: "notif.temp_text",
            // named like the dashboard names it (bays and the system sensor by the UI)
            args: vec![("label", crate::pages::dashboard::temp_label(&id, &label)), ("value", c_str(c)), ("limit", c_str(limit))],
            route: hw_route,
        });
    }

    if let Some(st) = st {
        for a in &st.arrays {
            let level = a.level.to_uppercase();
            let (key, title, text, args) = match array_status(a).0 {
                Tone::Warn => ("degraded", "notif.array_degraded", "notif.array_degraded_text", vec![]),
                Tone::Err => ("failed", "notif.array_failed", "notif.array_failed_text", vec![]),
                Tone::Info => (
                    "sync",
                    "notif.array_sync",
                    "notif.array_sync_text",
                    vec![("action", crate::i18n::t(array_status(a).1).to_string()), ("pct", a.sync_pct.map(|p| format!("{}%", crate::i18n::num(p as f64, 1))).unwrap_or_else(|| crate::ui::DASH.into()))],
                ),
                _ => continue,
            };
            let mut args = args;
            args.extend([("name", a.name.clone()), ("level", level)]);
            out.push(Alert {
                key: format!("array:{}:{key}", a.name),
                tone: array_status(a).0,
                title,
                text,
                args,
                route: "/storage",
            });
        }
        for f in st.filesystems.iter().filter(|f| is_nas_volume(f)) {
            let pct = fs_pct(f.used, f.size);
            let tone = usage_tone(pct);
            if tone == Tone::Ok {
                continue;
            }
            out.push(Alert {
                key: format!("fs:{}:{}", f.mountpoint, tone.class()),
                tone,
                title: "notif.volume_full",
                text: "notif.volume_full_text",
                args: vec![("mount", f.mountpoint.clone()), ("pct", crate::i18n::pct(pct)), ("free", crate::i18n::bytes(f.avail))],
                route: "/storage",
            });
        }
    }

    out.sort_by_key(|a| match a.tone {
        Tone::Err => 0,
        Tone::Warn => 1,
        Tone::Info => 2,
        _ => 3,
    });
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use rynas_api_types::{Bay, Fan, Temperature};

    #[test]
    fn a_full_usb_disk_is_not_a_storage_problem() {
        let mut st = StorageOverview {
            arrays: vec![RaidArray { name: "root".into(), level: "btrfs raid1".into(), state: "clean".into(), status: ArrayStatus::Healthy, members: vec!["sda2".into(), "sdb2".into()], ..Default::default() }],
            filesystems: vec![
                Filesystem { mountpoint: "/".into(), fstype: "btrfs".into(), size: 100, used: 30, ..Default::default() },
                Filesystem { mountpoint: "/media/Elements".into(), fstype: "fuseblk".into(), size: 100, used: 99, removable: true, ..Default::default() },
            ],
            ..Default::default()
        };
        assert_eq!(storage_health(&st), (Tone::Ok, "h.ok"));
        assert!(derive(None, None, Some(&st), 0.0, &[]).is_empty());
        // a degraded btrfs RAID warns like an md array
        st.arrays[0].state = "degraded".into();
        st.arrays[0].status = ArrayStatus::Degraded;
        assert_eq!(storage_health(&st), (Tone::Warn, "h.warn"));
        let a = derive(None, None, Some(&st), 0.0, &[]);
        assert_eq!(a[0].key, "array:root:degraded");
        // the same disk, not removable: a full volume
        st.arrays[0].state = "clean".into();
        st.arrays[0].status = ArrayStatus::Healthy;
        st.filesystems[1].removable = false;
        assert_eq!(storage_health(&st), (Tone::Warn, "h.warn"));
    }

    #[test]
    fn fan_labels_go_through_the_dictionary() {
        // "Fan N" from the provider becomes `hw.fan_n` ("Ventola N" in Italian); other names stay
        assert_eq!(fan_label("Fan 10"), "Fan 10");
        assert_eq!(fan_label("CPU fan"), "CPU fan");
        assert_eq!(fan_label("Fan "), "Fan ");
        assert_eq!(fan_label("Fan x"), "Fan x");
    }

    fn sample(temps: &[(&str, f32)]) -> MetricsSample {
        MetricsSample {
            temps: temps.iter().map(|(id, c)| Temperature { id: id.to_string(), label: id.to_uppercase(), celsius: Some(*c) }).collect(),
            ..Default::default()
        }
    }

    #[test]
    fn ryzen_tctl_63_raises_nothing() {
        let s = sample(&[("cpu", 63.0), ("nvme0", 33.0)]);
        assert!(derive(Some(&s), None, None, 20.0, &[]).is_empty());
        assert!(derive(Some(&s), None, None, 0.0, &[]).is_empty());
    }

    #[test]
    fn temperature_levels_and_hysteresis() {
        let hot = sample(&[("cpu", 85.0)]);
        let a = derive(Some(&hot), None, None, 0.0, &[]);
        assert_eq!(a.len(), 1);
        assert_eq!((a[0].key.as_str(), a[0].tone), ("temp:cpu:warn", Tone::Warn));
        // 78 °C: below the threshold but inside the hysteresis band, the alert stays
        let cooling = sample(&[("cpu", 78.0)]);
        assert_eq!(derive(Some(&cooling), None, None, 0.0, &a).len(), 1);
        assert!(derive(Some(&cooling), None, None, 0.0, &[]).is_empty());
        let cool = sample(&[("cpu", 76.0)]);
        assert!(derive(Some(&cool), None, None, 0.0, &a).is_empty());
        let crit = sample(&[("cpu", 95.0)]);
        assert_eq!(derive(Some(&crit), None, None, 0.0, &[])[0].tone, Tone::Err);
    }

    #[test]
    fn fans_arrays_and_volumes() {
        let hw = HardwareStatus {
            provider: Some("synology".into()),
            fans: vec![Fan { label: "Fan 1".into(), rpm: Some(0), alarm: true }, Fan { label: "Fan 2".into(), rpm: Some(1100), alarm: false }],
            fan_fail: true,
            bays: vec![Bay { number: 2, celsius: Some(62.0), ..Default::default() }],
            ..Default::default()
        };
        let st = StorageOverview {
            arrays: vec![
                RaidArray { name: "md2".into(), level: "raid5".into(), state: "clean, degraded".into(), status: ArrayStatus::Degraded, ..Default::default() },
                RaidArray { name: "md3".into(), level: "raid1".into(), state: "active, resyncing".into(), status: ArrayStatus::Syncing, sync_pct: Some(42.0), ..Default::default() },
                RaidArray { name: "md0".into(), level: "raid1".into(), state: "clean".into(), status: ArrayStatus::Healthy, ..Default::default() },
            ],
            filesystems: vec![
                Filesystem { mountpoint: "/srv".into(), size: 100, used: 96, ..Default::default() },
                Filesystem { mountpoint: "/".into(), size: 100, used: 40, ..Default::default() },
                Filesystem { mountpoint: "/mnt/nas".into(), fstype: "cifs".into(), size: 100, used: 99, ..Default::default() },
            ],
            ..Default::default()
        };
        let a = derive(None, Some(&hw), Some(&st), 0.0, &[]);
        let keys: Vec<&str> = a.iter().map(|a| a.key.as_str()).collect();
        assert_eq!(keys, ["fan:Fan 1", "temp:bay2:crit", "fs:/srv:err", "array:md2:degraded", "array:md3:sync"]);
        assert_eq!(storage_health(&st), (Tone::Warn, "h.warn"));
        // named by what runs
        for (state, key) in [
            ("resyncing", "health.syncing"),
            ("checking", "sto.sync.check"),
            ("repairing", "sto.sync.repair"),
            ("recovering", "sto.sync.recovery"),
            ("reshape-delayed", "sto.sync.reshape"),
        ] {
            let a = RaidArray { state: state.into(), status: ArrayStatus::Syncing, ..Default::default() };
            assert_eq!(array_status(&a), (Tone::Info, key));
        }
    }

    #[test]
    fn bays_are_not_counted_twice() {
        let hw = HardwareStatus { bays: vec![Bay { number: 1, celsius: Some(35.0), ..Default::default() }], ..Default::default() };
        let merged = sample(&[("cpu", 50.0), ("bay1", 35.0)]);
        assert_eq!(all_temps(Some(&merged), Some(&hw)).len(), 2);
        let plain = sample(&[("cpu", 50.0)]);
        assert_eq!(all_temps(Some(&plain), Some(&hw)).len(), 2);
    }

    #[test]
    fn health_order() {
        let mut st = StorageOverview::default();
        assert_eq!(storage_health(&st).0, Tone::Ok);
        st.arrays.push(RaidArray { status: ArrayStatus::Syncing, ..Default::default() });
        assert_eq!(storage_health(&st).0, Tone::Info);
        st.arrays.push(RaidArray { status: ArrayStatus::Failed, ..Default::default() });
        assert_eq!(storage_health(&st).0, Tone::Err);
    }
}
