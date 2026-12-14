//! Setting groups of a configuration archive (B2, docs/backup/plan.md "B2 API").
//!
//! A selective restore stages the configuration keys of the chosen groups and nothing else:
//! every key of `config.db` belongs to exactly one group ([`group_of`]), decided here so that
//! rynasd and the web interface agree. A key no rule knows falls in [`SettingGroup::Other`].
//! Pure (no I/O), builds for wasm.

use serde::{Deserialize, Serialize};

use super::GroupCaution;

/// A group of settings restored together.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SettingGroup {
    /// Name, model name, updates, power schedule.
    System,
    /// Network, rescue address, web access (certificates, ports), remote access.
    Network,
    /// Users and sign-in (trusted browsers).
    Users,
    /// Shared folders and home folders.
    Shares,
    /// Volumes, space alerts, deduplication, snapshot jobs, removable drives.
    Storage,
    /// Docker and the app catalogue settings.
    Apps,
    /// Backup jobs and their defaults.
    Backup,
    /// The Task Scheduler (tasks, maintenance window).
    Scheduler,
    /// Hardware: model modules, disks tuning, UPS, wake on LAN.
    Hardware,
    /// Keys no rule knows.
    Other,
}

impl SettingGroup {
    /// Every group, in the order the interface lists them.
    pub const ALL: [SettingGroup; 10] = [
        SettingGroup::System,
        SettingGroup::Network,
        SettingGroup::Users,
        SettingGroup::Shares,
        SettingGroup::Storage,
        SettingGroup::Apps,
        SettingGroup::Backup,
        SettingGroup::Scheduler,
        SettingGroup::Hardware,
        SettingGroup::Other,
    ];

    /// The stable id (`system`, `network`…), also the i18n suffix (`bk.group.<id>`).
    pub fn id(self) -> &'static str {
        match self {
            SettingGroup::System => "system",
            SettingGroup::Network => "network",
            SettingGroup::Users => "users",
            SettingGroup::Shares => "shares",
            SettingGroup::Storage => "storage",
            SettingGroup::Apps => "apps",
            SettingGroup::Backup => "backup",
            SettingGroup::Scheduler => "scheduler",
            SettingGroup::Hardware => "hardware",
            SettingGroup::Other => "other",
        }
    }

    /// What to say before restoring the group.
    pub fn caution(self) -> Option<GroupCaution> {
        match self {
            SettingGroup::Storage => Some(GroupCaution::OtherDisks),
            SettingGroup::Backup => Some(GroupCaution::SealedSecrets),
            SettingGroup::Network => Some(GroupCaution::MayDisconnect),
            _ => None,
        }
    }
}

/// The group of a configuration key: the key's first part, with exceptions by whole key
/// (`storage.disks` is disk tuning: hardware; `auth.trust`: sign-in). Every key rynasd
/// registers has its group (rynasd's `config_restore` test lists them).
pub fn group_of(key: &str) -> SettingGroup {
    let head = key.split('.').next().unwrap_or(key);
    match key {
        "storage.disks" => return SettingGroup::Hardware,
        "auth.trust" => return SettingGroup::Users,
        _ => {}
    }
    match head {
        "system" | "updates" | "power" => SettingGroup::System,
        "network" | "web_access" | "tailscale" | "firewall" => SettingGroup::Network,
        "users" | "auth" => SettingGroup::Users,
        "shares" | "homes" => SettingGroup::Shares,
        "storage" | "space" | "dedup" | "snapshots" | "removable" => SettingGroup::Storage,
        "docker" | "apps" => SettingGroup::Apps,
        "backup" => SettingGroup::Backup,
        "scheduler" => SettingGroup::Scheduler,
        "synology" | "qnap" | "ups" | "wol" => SettingGroup::Hardware,
        _ => SettingGroup::Other,
    }
}

/// The keys of `keys` a selection stages: those of the chosen groups and the single keys
/// asked for that exist in `keys`, sorted, without duplicates.
pub fn select<'a>(keys: impl IntoIterator<Item = &'a str>, groups: &[SettingGroup], single: &[String]) -> Vec<String> {
    let mut out: Vec<String> = keys
        .into_iter()
        .filter(|k| groups.contains(&group_of(k)) || single.iter().any(|s| s == k))
        .map(str::to_string)
        .collect();
    out.sort();
    out.dedup();
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_keys_have_their_group() {
        assert_eq!(group_of("system.hostname"), SettingGroup::System);
        assert_eq!(group_of("network.rescue"), SettingGroup::Network);
        assert_eq!(group_of("shares"), SettingGroup::Shares);
        assert_eq!(group_of("storage.volumes"), SettingGroup::Storage);
        assert_eq!(group_of("storage.disks"), SettingGroup::Hardware);
        assert_eq!(group_of("auth.trust"), SettingGroup::Users);
        assert_eq!(group_of("scheduler.maintenance"), SettingGroup::Scheduler);
        assert_eq!(group_of("ups.device"), SettingGroup::Hardware);
        assert_eq!(group_of("synodeb_import"), SettingGroup::Other);
    }

    #[test]
    fn a_selection_takes_only_its_groups_and_keys() {
        let keys = ["shares", "homes", "users", "backup", "system.hostname"];
        assert_eq!(select(keys, &[SettingGroup::Shares], &[]), ["homes", "shares"]);
        assert_eq!(select(keys, &[], &["backup".into(), "missing".into()]), ["backup"]);
        assert!(select(keys, &[], &[]).is_empty());
    }

    #[test]
    fn ids_are_unique() {
        let mut ids: Vec<&str> = SettingGroup::ALL.iter().map(|g| g.id()).collect();
        ids.sort();
        ids.dedup();
        assert_eq!(ids.len(), SettingGroup::ALL.len());
    }
}
