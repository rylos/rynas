//! B3 existing repositories and re-attach, the pure part (docs/backup/b3-work-packages.md,
//! package D): version groups of a repository, path mappings, and the plan of a job
//! re-created from its definition.
//!
//! A [`PathMapping`] maps a path and everything below it (whole components: `/volume1`
//! never maps `/volume10`); the longest `from` wins; an empty `to` leaves the folder out.

use std::collections::BTreeMap;

use rynas_api_types::backup::{
    AdoptProblem, AdoptSource, AppBackup, BackupSource, DEFINITION_TAG, JobDefinition, MACHINE_TAG_PREFIX,
    PathMapping, SnapshotEntry, VersionGroup,
};

/// The rynas job of a version (`rynas-job:<name>`), empty for other writers.
fn job_of(tags: &[String]) -> &str {
    tags.iter().find_map(|t| t.strip_prefix("rynas-job:")).unwrap_or_default()
}

/// The versions of a repository grouped by host, machine tag, job tag and paths (newest
/// group first); definition versions are not counted.
pub fn groups(list: &[SnapshotEntry]) -> Vec<VersionGroup> {
    let mut by: BTreeMap<(String, String, String, Vec<String>), VersionGroup> = BTreeMap::new();
    for s in list.iter().filter(|s| !s.tags.iter().any(|t| t == DEFINITION_TAG)) {
        let machine = s
            .tags
            .iter()
            .find(|t| t.starts_with(MACHINE_TAG_PREFIX))
            .cloned()
            .unwrap_or_default();
        let job = job_of(&s.tags).to_string();
        let mut paths = s.paths.clone();
        paths.sort();
        let g = by
            .entry((s.hostname.clone(), machine.clone(), job.clone(), paths.clone()))
            .or_insert_with(|| VersionGroup {
                hostname: s.hostname.clone(),
                machine,
                job,
                paths,
                versions: 0,
                newest_ms: s.time_ms,
                oldest_ms: s.time_ms,
            });
        g.versions += 1;
        g.newest_ms = g.newest_ms.max(s.time_ms);
        g.oldest_ms = g.oldest_ms.min(s.time_ms);
    }
    let mut out: Vec<VersionGroup> = by.into_values().collect();
    out.sort_by(|a, b| b.newest_ms.cmp(&a.newest_ms).then_with(|| a.paths.cmp(&b.paths)));
    out
}

/// `p` without trailing slashes (`/` stays).
fn trim(p: &str) -> &str {
    let t = p.trim_end_matches('/');
    if t.is_empty() && p.starts_with('/') { "/" } else { t }
}

/// What is left of `path` below `from` (`""` for `from` itself, `/rest` below it), when
/// `from` is a whole-component prefix of it.
fn below<'a>(path: &'a str, from: &str) -> Option<&'a str> {
    let (path, from) = (trim(path), trim(from));
    if from.is_empty() {
        return None;
    }
    if from == "/" {
        return path.starts_with('/').then_some(if path == "/" { "" } else { path });
    }
    let rest = path.strip_prefix(from)?;
    (rest.is_empty() || rest.starts_with('/')).then_some(rest)
}

/// The mapping that applies to `path` (the longest `from`) and the rest below it.
fn best<'a, 'p>(path: &'p str, maps: &'a [PathMapping]) -> Option<(&'a PathMapping, &'p str)> {
    maps.iter()
        .filter_map(|m| below(path, &m.from).map(|r| (m, r)))
        .max_by_key(|(m, _)| trim(&m.from).len())
}

fn join(to: &str, rest: &str) -> String {
    let to = trim(to);
    match (to, rest) {
        ("/", "") => "/".into(),
        ("/", r) => r.to_string(),
        (t, r) => format!("{t}{r}"),
    }
}

/// `path` with the longest mapping whose `from` is a whole-component prefix of it replaced
/// (`/volume1/docs` with `/volume1` → `/volume2`: `/volume2/docs`; `/volume10` untouched).
/// A mapping to `""` (leave out) gives `""`.
pub fn map_path(path: &str, maps: &[PathMapping]) -> String {
    match best(path, maps) {
        Some((m, _)) if m.to.trim().is_empty() => String::new(),
        Some((m, rest)) => join(&m.to, rest),
        None => path.to_string(),
    }
}

/// What the NAS has, as [`plan_sources`] needs it.
pub trait Here {
    /// The path of the share of this name here.
    fn share(&self, name: &str) -> Option<String>;
    fn folder_exists(&self, path: &str) -> bool;
    fn stack_exists(&self, name: &str) -> bool;
    /// The mount points of this NAS' volumes (`/volume1`…).
    fn volumes(&self) -> Vec<String>;
}

/// The definition's sources with `maps` applied and their problems; shares by name (their
/// path here does not matter), folders and an app's outside folders mapped.
///
/// A share missing here is left out (`ShareMissing`), a folder missing after its mapping is
/// kept with `FolderMissing` (map it), an app whose stack is not here is kept with
/// `AppMissing` (its runs need the app restored first, B2). A stack of `stop_stacks` that is
/// not here comes last as an app source with `StackMissing` and no `becomes`: it is dropped
/// from the list.
pub fn plan_sources(def: &JobDefinition, maps: &[PathMapping], here: &dyn Here) -> Vec<AdoptSource> {
    let mut out: Vec<AdoptSource> = def
        .job
        .sources
        .iter()
        .map(|s| {
            let becomes = mapped_source(s, maps);
            let problem = match (s, &becomes) {
                (BackupSource::Share { name }, _) if here.share(name).is_none() => Some(AdoptProblem::ShareMissing),
                (BackupSource::Folder { .. }, Some(BackupSource::Folder { path })) if !here.folder_exists(path) => {
                    Some(AdoptProblem::FolderMissing)
                }
                (BackupSource::App(a), _) if !here.stack_exists(&a.stack) => Some(AdoptProblem::AppMissing),
                _ => None,
            };
            AdoptSource {
                source: s.clone(),
                becomes: if problem == Some(AdoptProblem::ShareMissing) { None } else { becomes },
                problem,
            }
        })
        .collect();
    for st in def.job.stop_stacks.iter().filter(|st| !here.stack_exists(st)) {
        out.push(AdoptSource {
            source: BackupSource::App(AppBackup::new(st.clone())),
            becomes: None,
            problem: Some(AdoptProblem::StackMissing),
        });
    }
    out
}

/// The volume (of the definition, else the first path component) `path` is on, and the
/// rest below it.
fn volume_of<'a>(def: &JobDefinition, path: &'a str) -> Option<(String, &'a str)> {
    let known = def
        .volumes
        .iter()
        .filter_map(|v| below(path, &v.path).map(|r| (trim(&v.path).to_string(), r)))
        .filter(|(v, _)| v != "/")
        .max_by_key(|(v, _)| v.len());
    known.or_else(|| {
        let first = path.trim_start_matches('/').split('/').next().filter(|c| !c.is_empty())?;
        let v = format!("/{first}");
        below(path, &v).map(|r| (v, r))
    })
}

/// The folders a definition names: folder sources (apps' outside folders are found by the
/// app itself, never stored as paths).
fn folders(def: &JobDefinition) -> impl Iterator<Item = &str> {
    def.job.sources.iter().filter_map(|s| match s {
        BackupSource::Folder { path } => Some(path.as_str()),
        _ => None,
    })
}

/// Proposed mappings for the definition's folders missing here: the same folder below
/// another volume that has it (`/volume1/x` → `/volume2/x`), else none.
pub fn suggest(def: &JobDefinition, here: &dyn Here) -> Vec<PathMapping> {
    let vols = here.volumes();
    let mut out: Vec<PathMapping> = Vec::new();
    for path in folders(def) {
        if here.folder_exists(path) {
            continue;
        }
        let Some((old, rest)) = volume_of(def, path) else { continue };
        if rest.is_empty() {
            continue;
        }
        let found = vols
            .iter()
            .map(|v| trim(v))
            .filter(|v| *v != old && *v != "/")
            .map(|v| format!("{v}{rest}"))
            .find(|c| here.folder_exists(c));
        if let Some(to) = found
            && !out.iter().any(|m| m.from == path)
        {
            out.push(PathMapping { from: path.to_string(), to });
        }
    }
    out
}

/// The source as saved here (`None`: left out, by a mapping to `""`).
pub fn mapped_source(s: &BackupSource, maps: &[PathMapping]) -> Option<BackupSource> {
    match s {
        BackupSource::Folder { path } => {
            let p = map_path(path, maps);
            (!p.is_empty()).then_some(BackupSource::Folder { path: p })
        }
        other => Some(other.clone()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rynas_api_types::backup::{BackupJob, DefinitionVolume, Destination, Retention};

    fn m(from: &str, to: &str) -> PathMapping {
        PathMapping { from: from.into(), to: to.into() }
    }

    #[test]
    fn map_path_whole_components() {
        let maps = [m("/volume1", "/volume2")];
        assert_eq!(map_path("/volume1/docs", &maps), "/volume2/docs");
        assert_eq!(map_path("/volume1", &maps), "/volume2");
        assert_eq!(map_path("/volume10/docs", &maps), "/volume10/docs");
        assert_eq!(map_path("/volume1x", &maps), "/volume1x");
        // trailing slashes on either side
        assert_eq!(map_path("/volume1/docs", &[m("/volume1/", "/volume2/")]), "/volume2/docs");
        // the longest wins
        let maps = [m("/volume1", "/volume2"), m("/volume1/docs", "/data/docs")];
        assert_eq!(map_path("/volume1/docs/a", &maps), "/data/docs/a");
        assert_eq!(map_path("/volume1/other", &maps), "/volume2/other");
        // to and from the root
        assert_eq!(map_path("/x/y", &[m("/x", "/")]), "/y");
        assert_eq!(map_path("/x", &[m("/x", "/")]), "/");
        assert_eq!(map_path("/y", &[m("/", "/srv")]), "/srv/y");
        // left out
        assert_eq!(map_path("/volume1/tmp/a", &[m("/volume1/tmp", "")]), "");
        assert_eq!(map_path("/a", &[]), "/a");
    }

    fn snap(id: &str, t: u64, host: &str, paths: &[&str], tags: &[&str]) -> SnapshotEntry {
        SnapshotEntry {
            id: id.into(),
            time_ms: t,
            hostname: host.into(),
            paths: paths.iter().map(|p| p.to_string()).collect(),
            tags: tags.iter().map(|p| p.to_string()).collect(),
            files: None,
            bytes: None,
            added_bytes: None,
            summary: None,
            delete_protected: false,
        }
    }

    #[test]
    fn groups_by_writer_job_and_paths() {
        let list = [
            snap("a", 10, "nas", &["/volume1/docs"], &["rynas", "rynas-job:docs", "rynas-machine:aa"]),
            snap("b", 30, "nas", &["/volume1/docs"], &["rynas", "rynas-job:docs", "rynas-machine:aa"]),
            snap("c", 20, "nas", &["/volume1/docs"], &["rynas", "rynas-job:docs", "rynas-machine:bb"]),
            snap("d", 50, "pc", &["/home/me"], &[]),
            snap("e", 60, "nas", &["/rynas-definition/docs"], &["rynas", "rynas-definition", "rynas-definition:docs", "rynas-machine:aa"]),
        ];
        let g = groups(&list);
        assert_eq!(g.len(), 3, "{g:?}");
        assert_eq!(g[0].hostname, "pc");
        assert_eq!(g[0].job, "");
        assert_eq!(g[0].machine, "");
        assert_eq!((g[1].machine.as_str(), g[1].versions, g[1].newest_ms, g[1].oldest_ms), ("rynas-machine:aa", 2, 30, 10));
        assert_eq!(g[1].job, "docs");
        assert_eq!((g[2].machine.as_str(), g[2].versions), ("rynas-machine:bb", 1));
        assert!(groups(&[]).is_empty());
    }

    struct FakeHere {
        shares: Vec<(&'static str, &'static str)>,
        folders: Vec<&'static str>,
        stacks: Vec<&'static str>,
        volumes: Vec<&'static str>,
    }

    impl Here for FakeHere {
        fn share(&self, name: &str) -> Option<String> {
            self.shares.iter().find(|(n, _)| *n == name).map(|(_, p)| p.to_string())
        }
        fn folder_exists(&self, path: &str) -> bool {
            self.folders.contains(&path)
        }
        fn stack_exists(&self, name: &str) -> bool {
            self.stacks.contains(&name)
        }
        fn volumes(&self) -> Vec<String> {
            self.volumes.iter().map(|v| v.to_string()).collect()
        }
    }

    fn def(sources: Vec<BackupSource>, stop: &[&str]) -> JobDefinition {
        JobDefinition {
            format: 1,
            written_ms: 1,
            rynas_version: String::new(),
            hostname: "old".into(),
            machine: "rynas-machine:aa".into(),
            job: BackupJob {
                name: "docs".into(),
                description: String::new(),
                sources,
                destination: Destination::Local { path: "/media/usb/b".into() },
                retention: Retention::SMART,
                maintenance: Default::default(),
                excludes: vec![],
                use_snapshot: true,
                stop_stacks: stop.iter().map(|s| s.to_string()).collect(),
                bandwidth_kib: 0,
                sealed: None,
                ssh_public_key: String::new(),
                overrides: Default::default(),
                definition: Default::default(),
                adoption: None,
                restore_test: Default::default(),
            },
            schedule: None,
            enabled: true,
            notify: None,
            volumes: vec![DefinitionVolume { path: "/volume1".into(), uuid: String::new(), label: String::new() }],
            shares: vec![],
            secrets: None,
        }
    }

    #[test]
    fn plan_and_suggest_with_a_fake_nas() {
        let here = FakeHere {
            shares: vec![("photos", "/volume2/photos")],
            folders: vec!["/volume2/docker", "/volume2/data/x"],
            stacks: vec!["web"],
            volumes: vec!["/volume2", "/volume3"],
        };
        let d = def(
            vec![
                BackupSource::Share { name: "photos".into() },
                BackupSource::Share { name: "gone".into() },
                BackupSource::Folder { path: "/volume1/docker".into() },
                BackupSource::Folder { path: "/volume1/data/x".into() },
                BackupSource::Folder { path: "/volume1/nowhere".into() },
                BackupSource::Config,
                BackupSource::App(AppBackup::new("web")),
                BackupSource::App(AppBackup::new("db")),
            ],
            &["web", "old"],
        );
        let sug = suggest(&d, &here);
        assert_eq!(sug, vec![m("/volume1/docker", "/volume2/docker"), m("/volume1/data/x", "/volume2/data/x")]);
        // without mappings: shares by name, the folders missing
        let p = plan_sources(&d, &[], &here);
        assert_eq!(p.len(), 9);
        assert_eq!((p[0].problem, p[0].becomes.is_some()), (None, true));
        assert_eq!((p[1].problem, p[1].becomes.is_some()), (Some(AdoptProblem::ShareMissing), false));
        assert_eq!(p[2].problem, Some(AdoptProblem::FolderMissing));
        assert_eq!(p[5].problem, None);
        assert_eq!(p[6].problem, None);
        assert_eq!((p[7].problem, p[7].becomes.is_some()), (Some(AdoptProblem::AppMissing), true));
        assert_eq!((p[8].problem, p[8].becomes.is_some()), (Some(AdoptProblem::StackMissing), false));
        // the volume mapped: the folders found, one left out
        let maps = [m("/volume1", "/volume2"), m("/volume1/nowhere", "")];
        let p = plan_sources(&d, &maps, &here);
        assert_eq!(p[2].becomes, Some(BackupSource::Folder { path: "/volume2/docker".into() }));
        assert_eq!(p[2].problem, None);
        assert_eq!(p[3].problem, None);
        assert_eq!((p[4].problem, p[4].becomes.clone()), (None, None));
        assert_eq!(mapped_source(&BackupSource::Config, &maps), Some(BackupSource::Config));
    }

    #[test]
    fn suggest_needs_the_folder_elsewhere() {
        let here = FakeHere { shares: vec![], folders: vec!["/volume1/a"], stacks: vec![], volumes: vec!["/volume1"] };
        let d = def(vec![BackupSource::Folder { path: "/volume1/a".into() }, BackupSource::Folder { path: "/volume1/b".into() }], &[]);
        assert!(suggest(&d, &here).is_empty());
    }
}
