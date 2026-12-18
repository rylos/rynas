//! Browsing the NAS backups as folders: the file manager's read-only place "Backups"
//! (`/@versions/…`) and the SMB share "Backup versions" (docs/backup/plan.md "Browsing backups
//! (File and SMB)"). Pure: rynasd (the file manager) and the backup worker (the FUSE mount)
//! lay the versions out the same way with these functions.
//!
//! Layout: `<job>/<version>/<source>/<path below the source>`.
//!
//! - A **version** is one run of the job: the snapshots it wrote (one per source) share its run
//!   tag ([`crate::backup::RUN_TAG_PREFIX`]); a snapshot without one is a version alone. Its
//!   name is the run's local time, `YYYY-MM-DD HH.MM` (no `:`, which Windows refuses), then
//!   ` (2)`, ` (3)`… for runs of the same minute, numbered from the oldest so a name never
//!   changes while the older one is kept. `latest` is the newest version.
//! - A **source** is a path a snapshot of the run recorded (`/volume1/docs`,
//!   `/removable/<uuid>/Photos`), named for people (the share, the drive's label: the caller's
//!   `name_of`), unless it lies below another source of the same run (a nested subvolume backed
//!   up on its own): that one is reached through its parent's folder, where the parent's
//!   snapshot has an empty folder ([`resolve`] takes the longest recorded path).
//! - With more than [`GROUP_OVER`] versions the job's folder groups them by month
//!   (`<job>/<YYYY-MM>/<version>`); a version is still found by its name alone.

use serde::{Deserialize, Serialize};

use crate::backup::{RUN_TAG_PREFIX, SnapshotEntry};

/// The file manager's name of the place (`/@versions`).
pub const ROOT: &str = "@versions";
/// The newest version of a job.
pub const LATEST: &str = "latest";
/// Past this many versions a job's folder shows months.
pub const GROUP_OVER: usize = 40;

/// One snapshot of a version and the path it recorded.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VersionPart {
    /// The snapshot's full id.
    pub id: String,
    /// The recorded path (`/volume1/docs`).
    pub path: String,
}

/// One run of a job, as a folder.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BrowseVersion {
    /// `2026-12-16 14.05`, ` (2)` for another run of the same minute.
    pub name: String,
    /// When the run started (its tag), else the snapshot's time.
    pub time_ms: u64,
    pub parts: Vec<VersionPart>,
}

/// A source at the top of a version.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceRoot {
    /// The folder's name (`docs`, `USB-STICK`).
    pub name: String,
    /// The recorded path (`/volume1/docs`).
    pub path: String,
}

fn run_of(s: &SnapshotEntry) -> Option<u64> {
    s.tags.iter().find_map(|t| t.strip_prefix(RUN_TAG_PREFIX)?.parse().ok())
}

/// A name never holds `/`, a NUL or a control character, and is never `.` or `..`.
pub fn safe_name(s: &str) -> String {
    let n: String = s.chars().map(|c| if c == '/' || c.is_control() { '_' } else { c }).collect();
    let n = n.trim().to_string();
    if n.is_empty() || n == "." || n == ".." { "_".into() } else { n }
}

/// The versions of one job's snapshots (any order), newest first. `label` gives the local
/// minute of a time (`2026-12-16 14.05`).
pub fn versions(list: &[SnapshotEntry], label: impl Fn(u64) -> String) -> Vec<BrowseVersion> {
    use std::collections::BTreeMap;
    // key: (time, run or snapshot id)
    let mut runs: BTreeMap<(u64, String), Vec<VersionPart>> = BTreeMap::new();
    for s in list {
        let key = match run_of(s) {
            Some(ms) => (ms, format!("run:{ms}")),
            None => (s.time_ms, format!("id:{}", s.id)),
        };
        let e = runs.entry(key).or_default();
        for p in &s.paths {
            e.push(VersionPart { id: s.id.clone(), path: p.clone() });
        }
    }
    let mut used: std::collections::HashMap<String, u32> = std::collections::HashMap::new();
    let mut out: Vec<BrowseVersion> = runs
        .into_iter()
        .map(|((time_ms, _), mut parts)| {
            parts.sort_by(|a, b| a.path.cmp(&b.path).then_with(|| a.id.cmp(&b.id)));
            let base = safe_name(&label(time_ms));
            let n = used.entry(base.clone()).or_insert(0);
            *n += 1;
            let name = if *n == 1 { base } else { format!("{base} ({n})") };
            BrowseVersion { name, time_ms, parts }
        })
        .collect();
    out.reverse();
    out
}

/// `YYYY-MM-DD HH.MM` of a local date and time.
pub fn minute_label(y: i32, mo: u32, d: u32, h: u32, mi: u32) -> String {
    format!("{y:04}-{mo:02}-{d:02} {h:02}.{mi:02}")
}

/// Whether `a` is `b` or lies below it.
pub fn within(a: &str, b: &str) -> bool {
    let b = b.trim_end_matches('/');
    b.is_empty() || a == b || a.strip_prefix(b).is_some_and(|r| r.starts_with('/'))
}

/// The sources at the top of a version: the recorded paths not below another one, with
/// their names (`name_of`, else the last component), unique and sorted.
pub fn roots(v: &BrowseVersion, name_of: impl Fn(&str) -> Option<String>) -> Vec<SourceRoot> {
    let mut tops: Vec<&str> = Vec::new();
    for p in &v.parts {
        let below = v.parts.iter().any(|o| o.path != p.path && within(&p.path, &o.path));
        if !below && !tops.contains(&p.path.as_str()) {
            tops.push(&p.path);
        }
    }
    tops.sort();
    let mut used: std::collections::HashMap<String, u32> = std::collections::HashMap::new();
    let mut out: Vec<SourceRoot> = tops
        .into_iter()
        .map(|p| {
            let raw = name_of(p).unwrap_or_else(|| p.trim_end_matches('/').rsplit('/').next().unwrap_or("").to_string());
            let base = safe_name(&raw);
            let n = used.entry(base.to_lowercase()).or_insert(0);
            *n += 1;
            let name = if *n == 1 { base } else { format!("{base} ({n})") };
            SourceRoot { name, path: p.to_string() }
        })
        .collect();
    out.sort_by_key(|a| a.name.to_lowercase());
    out
}

/// The snapshot of the version that holds `real` (a recorded path or below one): the one
/// with the longest recorded path.
pub fn resolve<'a>(v: &'a BrowseVersion, real: &str) -> Option<&'a VersionPart> {
    v.parts.iter().filter(|p| within(real, &p.path)).max_by_key(|p| p.path.len())
}

/// The recorded path a source folder and the path below it stand for.
pub fn real_path(root: &SourceRoot, rel: &str) -> String {
    let rel = rel.trim_matches('/');
    if rel.is_empty() { root.path.clone() } else { format!("{}/{rel}", root.path.trim_end_matches('/')) }
}

/// Whether a name is a month folder (`2026-12`).
pub fn is_month(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 7 && b[4] == b'-' && b.iter().enumerate().all(|(i, c)| i == 4 || c.is_ascii_digit())
}

/// The month of a version's name (`2026-12`).
pub fn month_of(name: &str) -> Option<&str> {
    let m = name.get(..7)?;
    is_month(m).then_some(m)
}

/// The months of a job's versions, newest first.
pub fn months(list: &[BrowseVersion]) -> Vec<String> {
    let mut m: Vec<String> = list.iter().filter_map(|v| month_of(&v.name).map(str::to_string)).collect();
    m.dedup();
    m.sort_by(|a, b| b.cmp(a));
    m.dedup();
    m
}

/// A version by its name, or [`LATEST`].
pub fn find<'a>(list: &'a [BrowseVersion], name: &str) -> Option<&'a BrowseVersion> {
    if name == LATEST {
        return list.first();
    }
    list.iter().find(|v| v.name == name)
}

/// Where a path below the place's root lies (the part after `/@versions`, or the mount's
/// path), split by `/`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Place {
    /// The jobs.
    Root,
    /// A job's versions (or its months).
    Job { job: String },
    /// A job's versions of one month.
    Month { job: String, month: String },
    /// A version's sources.
    Version { job: String, version: String },
    /// Inside a source: its name and the path below it (empty: the source's folder).
    Inside { job: String, version: String, source: String, rel: String },
}

/// Splits `p` (`""`, `/docs-job/2026-12-16 14.05/docs/a.txt`). `None`: a `.`/`..` or an
/// empty component, a NUL, too long.
pub fn parse(p: &str) -> Option<Place> {
    if p.len() > 4096 || p.contains('\0') {
        return None;
    }
    let parts: Vec<&str> = p.trim_matches('/').split('/').filter(|s| !s.is_empty()).collect();
    if p.trim_matches('/').contains("//") || parts.iter().any(|s| *s == "." || *s == "..") {
        return None;
    }
    let mut it = parts.into_iter();
    let Some(job) = it.next() else { return Some(Place::Root) };
    let job = job.to_string();
    let Some(mut version) = it.next() else { return Some(Place::Job { job }) };
    if is_month(version) {
        let month = version.to_string();
        match it.next() {
            None => return Some(Place::Month { job, month }),
            Some(v) => version = v,
        }
    }
    let version = version.to_string();
    let Some(source) = it.next() else { return Some(Place::Version { job, version }) };
    let rel: Vec<&str> = it.collect();
    Some(Place::Inside { job, version, source: source.to_string(), rel: rel.join("/") })
}

// ---- who may read a recorded item (POSIX mode and access ACL as backed up)

/// One entry of a POSIX access ACL (`system.posix_acl_access`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct AclEntry {
    pub tag: u16,
    pub perm: u16,
    pub id: u32,
}

pub const ACL_USER_OBJ: u16 = 0x01;
pub const ACL_USER: u16 = 0x02;
pub const ACL_GROUP_OBJ: u16 = 0x04;
pub const ACL_GROUP: u16 = 0x08;
pub const ACL_MASK: u16 = 0x10;
pub const ACL_OTHER: u16 = 0x20;
/// The extended attribute of the access ACL.
pub const ACL_XATTR: &str = "system.posix_acl_access";

/// Read and search (execute) bits.
pub const MAY_READ: u32 = 4;
pub const MAY_EXEC: u32 = 1;

/// The entries of the access ACL's attribute value (version 2, little endian); `None`: not
/// one.
pub fn parse_acl(b: &[u8]) -> Option<Vec<AclEntry>> {
    if b.len() < 4 || !(b.len() - 4).is_multiple_of(8) || u32::from_le_bytes(b[..4].try_into().ok()?) != 2 {
        return None;
    }
    Some(
        b[4..]
            .as_chunks::<8>()
            .0
            .iter()
            .map(|c| AclEntry {
                tag: u16::from_le_bytes([c[0], c[1]]),
                perm: u16::from_le_bytes([c[2], c[3]]),
                id: u32::from_le_bytes([c[4], c[5], c[6], c[7]]),
            })
            .collect(),
    )
}

/// What the kernel would allow `uid` (with groups `gids`) on an item of `owner`/`group` with
/// permission bits `mode` and the access ACL `acl`: every bit of `want` ([`MAY_READ`],
/// [`MAY_EXEC`]). Root is not asked here (the callers give administrators everything).
pub fn may(mode: u32, owner: u32, group: u32, acl: Option<&[AclEntry]>, uid: u32, gids: &[u32], want: u32) -> bool {
    let ok = |perm: u32| perm & want == want;
    let acl = acl.filter(|a| !a.is_empty());
    let Some(acl) = acl else {
        if uid == owner {
            return ok((mode >> 6) & 7);
        }
        if gids.contains(&group) {
            return ok((mode >> 3) & 7);
        }
        return ok(mode & 7);
    };
    // the algorithm of acl(5) "ACCESS CHECK ALGORITHM"
    let mask = acl.iter().find(|e| e.tag == ACL_MASK).map_or(7, |e| u32::from(e.perm));
    if uid == owner {
        return ok(acl.iter().find(|e| e.tag == ACL_USER_OBJ).map_or((mode >> 6) & 7, |e| u32::from(e.perm)));
    }
    if let Some(e) = acl.iter().find(|e| e.tag == ACL_USER && e.id == uid) {
        return ok(u32::from(e.perm) & mask);
    }
    let mut matched = false;
    for e in acl {
        let hit = match e.tag {
            ACL_GROUP_OBJ => gids.contains(&group),
            ACL_GROUP => gids.contains(&e.id),
            _ => false,
        };
        if hit {
            matched = true;
            if ok(u32::from(e.perm) & mask) {
                return true;
            }
        }
    }
    if matched {
        return false;
    }
    ok(acl.iter().find(|e| e.tag == ACL_OTHER).map_or(mode & 7, |e| u32::from(e.perm)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snap(id: &str, ms: u64, path: &str, run: Option<u64>) -> SnapshotEntry {
        SnapshotEntry {
            id: id.into(),
            time_ms: ms,
            hostname: "nas".into(),
            paths: vec![path.into()],
            tags: run.map(|r| vec![format!("{RUN_TAG_PREFIX}{r}")]).unwrap_or_default(),
            files: None,
            bytes: None,
            added_bytes: None,
            summary: None,
            delete_protected: false,
        }
    }

    fn label(ms: u64) -> String {
        // one minute per 60 000 ms from 2026-12-16 00.00, enough for the tests
        let m = ms / 60_000;
        minute_label(2026, 12, 16, (m / 60) as u32 % 24, (m % 60) as u32)
    }

    #[test]
    fn runs_are_versions_named_by_their_minute() {
        let list = vec![
            snap("a1", 1_000, "/volume1/docs", Some(600_000)),
            snap("a2", 2_000, "/volume1/docs/vm", Some(600_000)),
            snap("b1", 700_000, "/volume1/docs", Some(660_000)),
            snap("c1", 670_000, "/volume1/docs", None),
            snap("d1", 900_000, "/volume1/docs", Some(661_000)),
        ];
        let v = versions(&list, label);
        let names: Vec<&str> = v.iter().map(|x| x.name.as_str()).collect();
        // newest first; the same minute numbered from the oldest
        assert_eq!(names, ["2026-12-16 00.11 (3)", "2026-12-16 00.11 (2)", "2026-12-16 00.11", "2026-12-16 00.10"]);
        assert_eq!(v[3].parts.len(), 2);
        assert_eq!(find(&v, LATEST).unwrap().name, "2026-12-16 00.11 (3)");
        assert!(find(&v, "2026-12-16 00.10").is_some() && find(&v, "nope").is_none());
        // a nested source is reached through its parent; resolve takes the longest path
        let r = roots(&v[3], |p| (p == "/volume1/docs").then(|| "docs".to_string()));
        assert_eq!(r, vec![SourceRoot { name: "docs".into(), path: "/volume1/docs".into() }]);
        assert_eq!(resolve(&v[3], "/volume1/docs/vm/disk.img").unwrap().id, "a2");
        assert_eq!(resolve(&v[3], "/volume1/docs/vmx").unwrap().id, "a1");
        assert_eq!(resolve(&v[3], "/volume1/docs").unwrap().id, "a1");
        assert!(resolve(&v[3], "/volume1/other").is_none());
        assert_eq!(real_path(&r[0], "a/b"), "/volume1/docs/a/b");
        assert_eq!(real_path(&r[0], ""), "/volume1/docs");
    }

    #[test]
    fn source_names_are_unique_and_safe() {
        let v = BrowseVersion {
            name: "x".into(),
            time_ms: 0,
            parts: vec![
                VersionPart { id: "1".into(), path: "/volume1/a/photos".into() },
                VersionPart { id: "2".into(), path: "/volume2/b/photos".into() },
                VersionPart { id: "3".into(), path: "/removable/u-1/Pics".into() },
            ],
        };
        let r = roots(&v, |p| p.starts_with("/removable/").then(|| "MY/STICK".to_string()));
        let names: Vec<&str> = r.iter().map(|x| x.name.as_str()).collect();
        assert_eq!(names, ["MY_STICK", "photos", "photos (2)"]);
        assert_eq!(safe_name(".."), "_");
        assert_eq!(safe_name("a\nb"), "a_b");
    }

    #[test]
    fn paths_split_into_places() {
        assert_eq!(parse(""), Some(Place::Root));
        assert_eq!(parse("/"), Some(Place::Root));
        assert_eq!(parse("/j"), Some(Place::Job { job: "j".into() }));
        assert_eq!(parse("/j/2026-12"), Some(Place::Month { job: "j".into(), month: "2026-12".into() }));
        assert_eq!(parse("/j/2026-12/2026-12-16 14.05"), Some(Place::Version { job: "j".into(), version: "2026-12-16 14.05".into() }));
        assert_eq!(parse("/j/latest"), Some(Place::Version { job: "j".into(), version: "latest".into() }));
        assert_eq!(
            parse("/j/latest/docs/a/b.txt"),
            Some(Place::Inside { job: "j".into(), version: "latest".into(), source: "docs".into(), rel: "a/b.txt".into() })
        );
        assert_eq!(parse("/j/2026-12/v/docs"), Some(Place::Inside { job: "j".into(), version: "v".into(), source: "docs".into(), rel: String::new() }));
        assert_eq!(parse("/j/../x"), None);
        assert_eq!(parse("/j/a//b"), None);
        assert_eq!(parse("/j\0"), None);
        let v = versions(&[snap("a", 0, "/x", Some(0)), snap("b", 0, "/x", Some(40 * 86_400_000))], |ms| {
            if ms == 0 { "2026-11-30 10.00".into() } else { "2027-01-09 10.00".into() }
        });
        assert_eq!(months(&v), ["2027-01", "2026-11"]);
    }

    #[test]
    fn mode_and_acl_decide_like_the_kernel() {
        // plain modes
        assert!(may(0o640, 1000, 100, None, 1000, &[], MAY_READ));
        assert!(may(0o640, 1000, 100, None, 1001, &[100], MAY_READ));
        assert!(!may(0o640, 1000, 100, None, 1002, &[200], MAY_READ));
        assert!(!may(0o750, 1000, 100, None, 1001, &[100], MAY_READ | 2));
        assert!(may(0o701, 1000, 100, None, 1002, &[], MAY_EXEC));
        // an ACL: a named user denied although "other" may read, a named group allowed
        // within the mask, the mask cutting a group entry
        let acl = |entries: &[(u16, u16, u32)]| -> Vec<AclEntry> { entries.iter().map(|&(tag, perm, id)| AclEntry { tag, perm, id }).collect() };
        let a = acl(&[(ACL_USER_OBJ, 7, 0), (ACL_USER, 0, 1005), (ACL_GROUP_OBJ, 0, 0), (ACL_GROUP, 4, 300), (ACL_MASK, 4, 0), (ACL_OTHER, 4, 0)]);
        assert!(!may(0o744, 1000, 100, Some(&a), 1005, &[], MAY_READ));
        assert!(may(0o744, 1000, 100, Some(&a), 1006, &[300], MAY_READ));
        assert!(!may(0o744, 1000, 100, Some(&a), 1007, &[100], MAY_READ), "the owning group matched and denies");
        assert!(may(0o744, 1000, 100, Some(&a), 1008, &[], MAY_READ));
        let masked = acl(&[(ACL_USER_OBJ, 7, 0), (ACL_GROUP, 6, 300), (ACL_GROUP_OBJ, 0, 0), (ACL_MASK, 0, 0), (ACL_OTHER, 0, 0)]);
        assert!(!may(0o700, 1000, 100, Some(&masked), 1006, &[300], MAY_READ));
        // the attribute's bytes
        let mut b = 2u32.to_le_bytes().to_vec();
        for (t, p, id) in [(ACL_USER_OBJ, 6u16, u32::MAX), (ACL_USER, 4, 1005), (ACL_OTHER, 0, u32::MAX)] {
            b.extend(t.to_le_bytes());
            b.extend(p.to_le_bytes());
            b.extend(id.to_le_bytes());
        }
        let p = parse_acl(&b).unwrap();
        assert_eq!(p[1], AclEntry { tag: ACL_USER, perm: 4, id: 1005 });
        assert!(parse_acl(&b[..7]).is_none());
        assert!(parse_acl(&[1, 0, 0, 0]).is_none());
    }
}
