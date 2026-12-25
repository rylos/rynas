//! End to end on a local repository in a temporary folder: create, back up twice (as a
//! fixed path, like rynasd does from a snapshot), list, browse, restore, dump one file,
//! forget, prune, check, stats, the password never printed; snapshots scoped to a job and
//! a host (two NAS in one repository), the persistent cache, the download size limit, and
//! the private files removed on SIGINT.

use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

use rynas_api_types::backup::{
    RepoSpec, Retention, SnapshotScope, TestOutcome, WORKER_SNAPSHOT_MISSING, WorkerEvent, WorkerOp,
    WorkerRequest, WorkerSource,
};

const PW: &str = "correct-horse-battery-staple";

fn spec(repo: &Path, pw: &str) -> RepoSpec {
    RepoSpec {
        repository: repo.display().to_string(),
        password: pw.into(),
        ..Default::default()
    }
}

/// Runs the worker; every event line and whether it exited 0.
fn run_with(repo: &RepoSpec, op: WorkerOp, cache: Option<&Path>) -> (Vec<WorkerEvent>, bool, String) {
    let mut child = Command::new(env!("CARGO_BIN_EXE_rynas-backup-worker"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let req = WorkerRequest {
        repo: repo.clone(),
        op,
        cache_dir: cache.map(|c| c.display().to_string()),
    };
    child
        .stdin
        .take()
        .unwrap()
        .write_all(serde_json::to_string(&req).unwrap().as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    let events = text
        .lines()
        .map(|l| serde_json::from_str(l).unwrap_or_else(|e| panic!("{e}: {l}")))
        .collect();
    (events, out.status.success(), text)
}

fn run(repo: &RepoSpec, op: WorkerOp) -> (Vec<WorkerEvent>, bool, String) {
    run_with(repo, op, None)
}

fn last(r: &(Vec<WorkerEvent>, bool, String)) -> &WorkerEvent {
    r.0.last().expect("an event")
}

fn scope(tag: &str, host: &str) -> SnapshotScope {
    SnapshotScope {
        tag: tag.into(),
        host: host.into(),
        ..Default::default()
    }
}

fn docs() -> Option<SnapshotScope> {
    Some(scope("rynas-job:docs", "nas"))
}

#[test]
fn backup_restore_forget_prune_check() {
    let t = tempfile::tempdir().unwrap();
    let repo = t.path().join("repo");
    let cache = t.path().join("cache");
    let data = t.path().join("snap"); // stands for the read-only snapshot
    std::fs::create_dir_all(data.join("sub")).unwrap();
    std::fs::create_dir_all(data.join("#recycle")).unwrap();
    std::fs::create_dir_all(data.join("anchored")).unwrap();
    std::fs::write(data.join("a.txt"), "hello").unwrap();
    std::fs::write(data.join("sub/b.bin"), vec![7u8; 300_000]).unwrap();
    std::fs::write(data.join("#recycle/old.txt"), "gone").unwrap();
    std::fs::write(data.join("skip.tmp"), "tmp").unwrap();
    std::fs::write(data.join("anchored/x"), "x").unwrap();
    let s = spec(&repo, PW);

    // an empty folder: reachable, no repository
    let r = run(&s, WorkerOp::Test);
    assert!(matches!(last(&r), WorkerEvent::Test { outcome: TestOutcome::Empty, .. }), "{}", r.2);
    // issue #114: no repository yet (a folder not made yet too): no versions, not an error
    for s in [&s, &spec(&t.path().join("not-made"), PW)] {
        let r = run(s, WorkerOp::Snapshots { scope: docs() });
        assert!(r.1 && matches!(last(&r), WorkerEvent::Snapshots { list } if list.is_empty()), "{}", r.2);
    }

    let r = run(&s, WorkerOp::Init);
    assert!(matches!(last(&r), WorkerEvent::Initialized { created: true }), "{}", r.2);
    // again: opens, nothing created
    let r = run(&s, WorkerOp::Init);
    assert!(matches!(last(&r), WorkerEvent::Initialized { created: false }), "{}", r.2);

    let backup = |host: &str| WorkerOp::Backup {
        sources: vec![WorkerSource {
            read: data.display().to_string(),
            as_path: "/volume1/docs".into(),
            // an anchored exclude, already rewritten to the read path by rynasd
            excludes: vec![format!("{}/anchored/*", data.display())],
            ignore_ctime: false,
        }],
        tags: vec!["rynas".into(), "rynas-job:docs".into()],
        host: host.into(),
        excludes: vec!["*.tmp".into()],
        scope: None,
    };
    let r = run_with(&s, backup("nas"), Some(&cache));
    assert!(r.1, "{}", r.2);
    let WorkerEvent::BackedUp { snapshot: first } = last(&r) else { panic!("{}", r.2) };
    assert_eq!(first.paths, vec!["/volume1/docs".to_string()]);
    assert!(r.0.iter().any(|e| matches!(e, WorkerEvent::Step { .. })));
    // the job's cache is kept
    assert!(std::fs::read_dir(&cache).unwrap().next().is_some());
    std::fs::write(data.join("a.txt"), "hello again").unwrap();
    let r = run_with(&s, backup("nas"), Some(&cache));
    assert!(r.1, "{}", r.2);
    // another NAS, same job name, same repository
    std::fs::write(data.join("a.txt"), "from nas2").unwrap();
    let r = run(&s, backup("nas2"));
    assert!(r.1, "{}", r.2);
    let WorkerEvent::BackedUp { snapshot: other } = last(&r) else { panic!("{}", r.2) };

    let r = run(&s, WorkerOp::Snapshots { scope: docs() });
    let WorkerEvent::Snapshots { list } = last(&r) else { panic!("{}", r.2) };
    assert_eq!(list.len(), 2);
    let newest = list[0].id.clone();
    assert!(list[0].time_ms >= list[1].time_ms);
    let r = run(&s, WorkerOp::Snapshots { scope: Some(scope("rynas-job:docs", "")) });
    assert!(matches!(last(&r), WorkerEvent::Snapshots { list } if list.len() == 3));

    let ls = |snapshot: &str, path: &str, scope: Option<SnapshotScope>| WorkerOp::Ls {
        snapshot: snapshot.into(),
        path: path.into(),
        scope,
    };
    let r = run(&s, ls(&newest, "/volume1/docs", docs()));
    let WorkerEvent::Entries { list } = last(&r) else { panic!("{}", r.2) };
    let names: Vec<&str> = list.iter().map(|e| e.name.as_str()).collect();
    assert!(names.contains(&"a.txt") && names.contains(&"sub"), "{names:?}");
    assert!(!names.contains(&"#recycle") && !names.contains(&"skip.tmp"), "{names:?}");
    assert!(list.iter().any(|e| e.name == "sub" && e.dir && e.path == "/volume1/docs/sub"));
    // the anchored exclude left the folder's contents out
    let r = run(&s, ls(&newest, "/volume1/docs/anchored", docs()));
    assert!(matches!(last(&r), WorkerEvent::Entries { list } if list.is_empty()), "{}", r.2);
    // an explicit id of another job is refused
    let r = run(&s, ls(&newest, "/volume1/docs", Some(scope("rynas-job:other", ""))));
    assert!(
        !r.1 && matches!(last(&r), WorkerEvent::Error { message } if message.starts_with(WORKER_SNAPSHOT_MISSING)),
        "{}",
        r.2
    );
    // an id no version has, a full one, one that is not an id: the same plain answer
    for missing in ["0123abcd", &"f".repeat(64), "not-an-id"] {
        let r = run(&s, ls(missing, "/volume1/docs", docs()));
        assert!(
            !r.1 && matches!(last(&r), WorkerEvent::Error { message } if *message == format!("{WORKER_SNAPSHOT_MISSING}{missing}")),
            "{}",
            r.2
        );
    }

    // B6 (part 2): search by name across this NAS' versions (not nas2's), newest first
    let find = |pattern: &str, max: u32| WorkerOp::Find { pattern: pattern.into(), max, time_limit_s: 0, scope: docs() };
    let r = run(&s, find("*.TXT", 0));
    let WorkerEvent::Found { result } = last(&r) else { panic!("{}", r.2) };
    assert_eq!((result.versions_searched, result.versions_total, result.truncated), (2, 2, false), "{result:?}");
    let a = result.hits.iter().find(|h| h.path == "/volume1/docs/a.txt").expect("a.txt");
    assert_eq!(a.versions.len(), 2);
    assert!(a.versions[0].time_ms >= a.versions[1].time_ms);
    assert_eq!((a.versions[0].size, a.versions[1].size), (11, 5));
    assert_eq!(a.versions[1].snapshot, first.id);
    assert!(!result.hits.iter().any(|h| h.name == "old.txt"), "{result:?}");
    let r = run(&s, find("b.b", 0));
    let WorkerEvent::Found { result } = last(&r) else { panic!("{}", r.2) };
    assert_eq!(result.hits.iter().map(|h| h.path.as_str()).collect::<Vec<_>>(), vec!["/volume1/docs/sub/b.bin"]);
    let r = run(&s, find("su", 0));
    let WorkerEvent::Found { result } = last(&r) else { panic!("{}", r.2) };
    assert!(result.hits.iter().any(|h| h.path == "/volume1/docs/sub" && h.dir), "{result:?}");
    let r = run(&s, find("*", 1));
    let WorkerEvent::Found { result } = last(&r) else { panic!("{}", r.2) };
    assert!(result.truncated && result.hits.len() == 1, "{result:?}");
    let r = run(&s, find("  ", 0));
    assert!(!r.1);

    // restore everything elsewhere, keeping the path below the folder
    let dest = t.path().join("restore");
    let r = run(&s, WorkerOp::Restore {
        snapshot: first.id.clone(),
        paths: vec![],
        target: Some(dest.display().to_string()),
        scope: docs(),
    });
    assert!(r.1, "{}", r.2);
    let back = dest.join("volume1/docs");
    assert_eq!(std::fs::read_to_string(back.join("a.txt")).unwrap(), "hello");
    assert_eq!(std::fs::read(back.join("sub/b.bin")).unwrap().len(), 300_000);
    // one file, from "latest" of this NAS (not the newer one of nas2)
    let r = run(&s, WorkerOp::Restore {
        snapshot: "latest".into(),
        paths: vec!["/volume1/docs/a.txt".into()],
        target: Some(t.path().join("one").display().to_string()),
        scope: docs(),
    });
    assert!(r.1, "{}", r.2);
    assert_eq!(
        std::fs::read_to_string(t.path().join("one/volume1/docs/a.txt")).unwrap(),
        "hello again"
    );
    // into rynasd's staging folder (0700, this user's): written through its descriptor
    let st = t.path().join("share/.rynas-restore-1-0");
    std::fs::create_dir_all(st.parent().unwrap()).unwrap();
    std::os::unix::fs::DirBuilderExt::mode(&mut std::fs::DirBuilder::new(), 0o700).create(&st).unwrap();
    let staged = |target: &Path| WorkerOp::Restore {
        snapshot: "latest".into(),
        paths: vec!["/volume1/docs/a.txt".into()],
        target: Some(target.display().to_string()),
        scope: docs(),
    };
    let r = run(&s, staged(&st));
    assert!(r.1, "{}", r.2);
    assert_eq!(std::fs::read_to_string(st.join("volume1/docs/a.txt")).unwrap(), "hello again");
    // a symlink put in its place: refused, nothing written where it leads
    let away = t.path().join("away");
    std::fs::create_dir_all(&away).unwrap();
    std::fs::rename(&st, t.path().join("share/moved")).unwrap();
    std::os::unix::fs::symlink(&away, &st).unwrap();
    let r = run(&s, staged(&st));
    assert!(!r.1 && r.2.contains("staging folder"), "{}", r.2);
    assert_eq!(std::fs::read_dir(&away).unwrap().count(), 0);
    // no target: refused
    let r = run(&s, WorkerOp::Restore {
        snapshot: "latest".into(),
        paths: vec![],
        target: None,
        scope: docs(),
    });
    assert!(!r.1);
    // download
    let dump = |out: &Path, max_bytes: u64, scope: Option<SnapshotScope>| WorkerOp::Dump {
        snapshot: "latest".into(),
        path: "/volume1/docs/a.txt".into(),
        out: out.display().to_string(),
        max_bytes,
        scope,
    };
    let out = t.path().join("dl.txt");
    let r = run(&s, dump(&out, 64, docs()));
    assert!(matches!(last(&r), WorkerEvent::Dumped { bytes: 11 }), "{}", r.2);
    assert_eq!(std::fs::read_to_string(&out).unwrap(), "hello again");
    let out2 = t.path().join("dl2.txt");
    let r = run(&s, dump(&out2, 64, Some(scope("rynas-job:docs", "nas2"))));
    assert!(matches!(last(&r), WorkerEvent::Dumped { bytes: 9 }), "{}", r.2);
    // over the limit: refused before anything is written
    let out3 = t.path().join("dl3.txt");
    let r = run(&s, dump(&out3, 5, docs()));
    assert!(
        matches!(last(&r), WorkerEvent::Error { message } if message.starts_with("the file is too large")),
        "{}",
        r.2
    );
    assert!(!out3.exists());

    // retention: preview, then keep the last one of this NAS
    let keep1 = Retention { last: 1, hourly: 0, daily: 0, weekly: 0, monthly: 0, yearly: 0, ..Retention::SMART };
    let forget = |dry_run| WorkerOp::Forget { scope: docs().unwrap(), retention: keep1, dry_run, min_age_days: 0 };
    let r = run(&s, forget(true));
    let WorkerEvent::Forgot { keep, remove } = last(&r) else { panic!("{}", r.2) };
    assert_eq!((keep.len(), remove.len()), (1, 1));
    assert_eq!(remove[0].id, first.id);
    let r = run(&s, forget(false));
    assert!(r.1, "{}", r.2);
    // another job's tag is never touched
    let r = run(&s, WorkerOp::Forget {
        scope: scope("rynas-job:other", "nas"),
        retention: keep1,
        dry_run: false,
        min_age_days: 0,
    });
    assert!(matches!(last(&r), WorkerEvent::Forgot { remove, .. } if remove.is_empty()));
    // nor is the other NAS' snapshot
    let r = run(&s, WorkerOp::Snapshots { scope: None });
    let WorkerEvent::Snapshots { list } = last(&r) else { panic!("{}", r.2) };
    assert_eq!(list.len(), 2);
    assert!(list.iter().any(|x| x.id == other.id));
    // forget without a tag: refused
    let r = run(&s, WorkerOp::Forget { scope: scope("", ""), retention: keep1, dry_run: true, min_age_days: 0 });
    assert!(!r.1);

    let r = run(&s, WorkerOp::Prune);
    assert!(matches!(last(&r), WorkerEvent::Pruned { .. }), "{}", r.2);
    for (pct, slice) in [(0, None), (100, None), (0, Some((1, 12)))] {
        let r = run(&s, WorkerOp::Check { read_percent: pct, slice });
        let WorkerEvent::Checked { errors, .. } = last(&r) else { panic!("{}", r.2) };
        assert!(errors.is_empty(), "{errors:?}");
    }
    let r = run(&s, WorkerOp::Stats);
    assert!(matches!(last(&r), WorkerEvent::Stats { bytes, .. } if *bytes > 0), "{}", r.2);

    // a wrong password: locked on test, an error elsewhere, and never echoed
    let bad = spec(&repo, "wrong-password-123");
    let r = run(&bad, WorkerOp::Test);
    assert!(matches!(last(&r), WorkerEvent::Test { outcome: TestOutcome::Locked, .. }), "{}", r.2);
    let r = run(&bad, WorkerOp::Snapshots { scope: None });
    assert!(!r.1 && matches!(last(&r), WorkerEvent::Error { .. }));
    assert!(!r.2.contains("wrong-password-123"), "{}", r.2);
    assert!(!run(&s, WorkerOp::Snapshots { scope: None }).2.contains(PW));
}

/// Two NAS called the same back up the same job name into one repository: their machine
/// tags keep lists, `latest`, parents and retention apart, and the snapshots from before
/// machine tags stay with the NAS that wrote them (legacy), not with the newcomer.
#[test]
fn machine_tags_keep_namesakes_apart() {
    let t = tempfile::tempdir().unwrap();
    let repo = t.path().join("repo");
    let data = t.path().join("snap");
    std::fs::create_dir_all(&data).unwrap();
    let s = spec(&repo, PW);
    let r = run(&s, WorkerOp::Init);
    assert!(r.1, "{}", r.2);
    let tag = "rynas-job:docs";
    let a = SnapshotScope {
        tag: tag.into(),
        host: "nas1".into(),
        machine: "rynas-machine:a".into(),
        legacy: true,
    };
    let b = SnapshotScope {
        machine: "rynas-machine:b".into(),
        legacy: false,
        ..a.clone()
    };
    let backup = |text: &str, tags: &[&str], scope: Option<SnapshotScope>| {
        std::fs::write(data.join("a.txt"), text).unwrap();
        WorkerOp::Backup {
            sources: vec![WorkerSource {
                read: data.display().to_string(),
                as_path: "/volume1/docs".into(),
                excludes: vec![],
                ignore_ctime: false,
            }],
            tags: tags.iter().map(|t| t.to_string()).collect(),
            host: "nas1".into(),
            excludes: vec![],
            scope,
        }
    };
    // nas1 before machine tags, then after its upgrade
    let r = run(&s, backup("a old", &["rynas", tag], None));
    let WorkerEvent::BackedUp { snapshot: legacy } = last(&r).clone() else { panic!("{}", r.2) };
    let r = run(&s, backup("a new", &["rynas", tag, "rynas-machine:a"], Some(a.clone())));
    assert!(r.1, "{}", r.2);
    assert!(!r.0.iter().any(|e| matches!(e, WorkerEvent::Log { text } if text.contains("not written by this NAS"))));
    // a new NAS later called nas1 too: told about the namesake's snapshots
    let r = run(&s, backup("b", &["rynas", tag, "rynas-machine:b"], Some(b.clone())));
    assert!(r.1, "{}", r.2);
    assert!(
        r.0.iter().any(|e| matches!(e, WorkerEvent::Log { text } if text.starts_with("2 snapshots of this job"))),
        "{}",
        r.2
    );
    let count = |sc: SnapshotScope| match last(&run(&s, WorkerOp::Snapshots { scope: Some(sc) })) {
        WorkerEvent::Snapshots { list } => list.len(),
        e => panic!("{e:?}"),
    };
    assert_eq!(count(a.clone()), 2);
    assert_eq!(count(b.clone()), 1);
    assert_eq!(count(scope(tag, "nas1")), 3);
    assert_eq!(count(a.clone().any_owner()), 3);
    // `latest` is each NAS' own
    let dump = |sc: SnapshotScope, out: &Path| WorkerOp::Dump {
        snapshot: "latest".into(),
        path: "/volume1/docs/a.txt".into(),
        out: out.display().to_string(),
        max_bytes: 0,
        scope: Some(sc),
    };
    let (out_a, out_b) = (t.path().join("a.txt"), t.path().join("b.txt"));
    let r = run(&s, dump(a.clone(), &out_a));
    assert!(r.1, "{}", r.2);
    assert_eq!(std::fs::read_to_string(&out_a).unwrap(), "a new");
    let r = run(&s, dump(b.clone(), &out_b));
    assert!(r.1, "{}", r.2);
    assert_eq!(std::fs::read_to_string(&out_b).unwrap(), "b");
    // retention: the newcomer prunes nothing of nas1's, nas1 prunes only its own
    let keep1 = Retention { last: 1, hourly: 0, daily: 0, weekly: 0, monthly: 0, yearly: 0, ..Retention::SMART };
    let forget = |sc: SnapshotScope| WorkerOp::Forget { scope: sc, retention: keep1, dry_run: true, min_age_days: 0 };
    let r = run(&s, forget(b));
    assert!(matches!(last(&r), WorkerEvent::Forgot { keep, remove } if keep.len() == 1 && remove.is_empty()), "{}", r.2);
    let r = run(&s, forget(a));
    let WorkerEvent::Forgot { keep, remove } = last(&r) else { panic!("{}", r.2) };
    assert_eq!((keep.len(), remove.len()), (1, 1), "{keep:?}");
    assert_eq!(remove[0].id, legacy.id);
}

/// A PC group's repository: `init_pc`, a PC key that opens it, `index_info`, the minimum
/// age of `forget`, `stream` of a file and of a zip (data on stdout, events on stderr), a
/// removed key that no longer opens it.
#[test]
fn pc_repository_keys_stream_and_min_age() {
    let t = tempfile::tempdir().unwrap();
    let repo = t.path().join("repo");
    let data = t.path().join("pc");
    std::fs::create_dir_all(data.join("docs")).unwrap();
    std::fs::write(data.join("docs/a.txt"), "hello pc").unwrap();
    let nas = spec(&repo, PW);
    let r = run(&nas, WorkerOp::InitPc { chunk_mib: 2 });
    assert!(matches!(last(&r), WorkerEvent::Initialized { created: true }), "{}", r.2);
    let r = run(&nas, WorkerOp::AddKey { password: "pc-password".into(), hostname: "pc".into() });
    let WorkerEvent::KeyAdded { id } = last(&r).clone() else { panic!("{}", r.2) };
    let pc = spec(&repo, "pc-password");
    let backup = WorkerOp::Backup {
        sources: vec![WorkerSource { read: data.display().to_string(), as_path: "/".into(), excludes: vec![], ignore_ctime: false }],
        tags: vec!["rynas-pc".into(), "pc-laptop".into()],
        host: "laptop".into(),
        excludes: vec![],
        scope: None,
    };
    let r = run(&pc, backup);
    assert!(matches!(last(&r), WorkerEvent::BackedUp { .. }), "{}", r.2);
    let r = run(&nas, WorkerOp::IndexInfo);
    assert!(matches!(last(&r), WorkerEvent::IndexInfo { data_blobs, .. } if *data_blobs >= 1), "{}", r.2);
    // younger than the minimum age: kept although the retention keeps nothing by count
    let r = run(&nas, WorkerOp::Forget {
        scope: scope("pc-laptop", ""),
        retention: Retention { last: 1, ..Default::default() },
        dry_run: true,
        min_age_days: 7,
    });
    assert!(matches!(last(&r), WorkerEvent::Forgot { remove, .. } if remove.is_empty()), "{}", r.2);
    // stream: raw bytes on stdout
    let stream = |zip: bool, paths: Vec<String>| {
        let mut child = Command::new(env!("CARGO_BIN_EXE_rynas-backup-worker"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let req = WorkerRequest {
            repo: nas.clone(),
            op: WorkerOp::Stream { snapshot: "latest".into(), paths, zip, scope: Some(scope("pc-laptop", "")) },
            cache_dir: None,
        };
        child.stdin.take().unwrap().write_all(serde_json::to_string(&req).unwrap().as_bytes()).unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        out.stdout
    };
    assert_eq!(stream(false, vec!["/docs/a.txt".into()]), b"hello pc");
    let z = stream(true, vec!["/docs".into()]);
    assert_eq!(&z[..4], b"PK\x03\x04");
    assert!(z.windows(8).any(|w| w == b"hello pc"));
    // the PC's key removed: its password opens nothing
    let r = run(&nas, WorkerOp::RemoveKey { id });
    assert!(matches!(last(&r), WorkerEvent::KeyRemoved), "{}", r.2);
    let r = run(&pc, WorkerOp::Snapshots { scope: None });
    assert!(!r.1, "{}", r.2);
}

/// B6 keys: the list marks the key the request opened (`current`) and the keys another
/// password opens (`in_use`); a labelled key carries its label, user and creation time and
/// opens the repository; the current key is never removed; another one is.
#[test]
fn repository_keys_list_add_remove() {
    let t = tempfile::tempdir().unwrap();
    let repo = t.path().join("repo");
    let nas = spec(&repo, PW);
    let r = run(&nas, WorkerOp::Init);
    assert!(matches!(last(&r), WorkerEvent::Initialized { created: true }), "{}", r.2);
    let r = run(&nas, WorkerOp::ListKeys { passwords: vec![] });
    let WorkerEvent::Keys { list } = last(&r).clone() else { panic!("{}", r.2) };
    assert_eq!(list.len(), 1);
    assert!(list[0].current && !list[0].in_use);
    let own = list[0].id.clone();
    let r = run(&nas, WorkerOp::AddLabelledKey { password: "offline-copy-pw".into(), hostname: "offline copy".into(), username: "marco".into() });
    let WorkerEvent::KeyAdded { id } = last(&r).clone() else { panic!("{}", r.2) };
    assert!(!r.2.contains("offline-copy-pw"), "the new password is never printed: {}", r.2);
    // listed through the new key: it is the current one, the NAS' own is in use by "another job"
    let other = spec(&repo, "offline-copy-pw");
    let r = run(&other, WorkerOp::ListKeys { passwords: vec![PW.into()] });
    let WorkerEvent::Keys { list } = last(&r).clone() else { panic!("{}", r.2) };
    assert_eq!(list.len(), 2);
    let added = list.iter().find(|k| k.id == id).unwrap();
    assert!(added.current && !added.in_use);
    assert_eq!((added.hostname.as_str(), added.username.as_str()), ("offline copy", "marco"));
    assert!(added.created_ms.is_some_and(|ms| ms > 1_700_000_000_000));
    let nas_key = list.iter().find(|k| k.id == own).unwrap();
    assert!(!nas_key.current && nas_key.in_use);
    // never the key the request opened with
    let r = run(&nas, WorkerOp::RemoveKey { id: own.clone() });
    assert!(!r.1, "{}", r.2);
    let r = run(&nas, WorkerOp::RemoveKey { id });
    assert!(matches!(last(&r), WorkerEvent::KeyRemoved), "{}", r.2);
    let r = run(&other, WorkerOp::ListKeys { passwords: vec![] });
    assert!(!r.1, "the removed key opens nothing: {}", r.2);
}

#[test]
fn invalid_request_is_an_error_line() {
    let mut child = Command::new(env!("CARGO_BIN_EXE_rynas-backup-worker"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(b"{nope").unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(!out.status.success());
    let ev: WorkerEvent = serde_json::from_slice(out.stdout.trim_ascii()).unwrap();
    assert!(matches!(ev, WorkerEvent::Error { .. }));
}

#[test]
fn sigint_removes_the_private_files() {
    // a REST server that accepts and never answers: the worker waits with its private files
    let tmp = tempfile::tempdir().unwrap();
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    let mut s = spec(Path::new("/x"), PW);
    s.repository = format!("rest:http://127.0.0.1:{port}/r/");
    s.files.insert("key".into(), "PRIVATE KEY".into());
    let mut child = Command::new(env!("CARGO_BIN_EXE_rynas-backup-worker"))
        .env("TMPDIR", tmp.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let req = WorkerRequest {
        repo: s,
        op: WorkerOp::Stats,
        cache_dir: None,
    };
    child
        .stdin
        .take()
        .unwrap()
        .write_all(serde_json::to_string(&req).unwrap().as_bytes())
        .unwrap();
    let dir = tmp.path().join(format!("rynas-backup-{}", child.id()));
    let start = std::time::Instant::now();
    while !dir.join("key").exists() && start.elapsed() < std::time::Duration::from_secs(10) {
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert!(dir.join("key").exists());
    // SAFETY: a signal to our own child
    unsafe { libc::kill(child.id() as i32, libc::SIGINT) };
    let out = child.wait_with_output().unwrap();
    assert!(!out.status.success());
    assert!(!dir.exists());
    drop(l);
}

/// B1 retention on a fixture repository: the dry run (the preview) lists exactly what the
/// real run removes; a protected version stays and is not counted by the cap; labels; a
/// version out of the job's scope is refused.
#[test]
fn retain_removes_what_the_preview_shows() {
    use rynas_api_types::backup::{KeepReason, LABEL_TAG_PREFIX, PROTECTED_TAG, RemoveReason, SnapshotEntry};

    let t = tempfile::tempdir().unwrap();
    let data = t.path().join("snap");
    std::fs::create_dir_all(&data).unwrap();
    let s = spec(&t.path().join("repo"), PW);
    let r = run(&s, WorkerOp::Init);
    assert!(r.1, "{}", r.2);
    let backup = |host: &str, job: &str| WorkerOp::Backup {
        sources: vec![WorkerSource { read: data.display().to_string(), as_path: "/volume1/docs".into(), excludes: vec![], ignore_ctime: false }],
        tags: vec!["rynas".into(), format!("rynas-job:{job}")],
        host: host.into(),
        excludes: vec![],
        scope: None,
    };
    for i in 0..5 {
        std::fs::write(data.join("a.txt"), format!("version {i}")).unwrap();
        let r = run(&s, backup("nas", "docs"));
        assert!(r.1, "{}", r.2);
    }
    // another job and another NAS in the same repository: never touched
    assert!(run(&s, backup("nas", "photo")).1);
    assert!(run(&s, backup("nas2", "docs")).1);
    let list = |sc: Option<SnapshotScope>| -> Vec<SnapshotEntry> {
        let r = run(&s, WorkerOp::Snapshots { scope: sc });
        let WorkerEvent::Snapshots { list } = last(&r) else { panic!("{}", r.2) };
        list.clone()
    };
    let all = list(docs());
    assert_eq!(all.len(), 5);
    let oldest = all.iter().min_by_key(|e| e.time_ms).unwrap().id.clone();

    // protect the oldest version and label it; the version gets a new id
    let r = run(&s, WorkerOp::Tag { snapshot: oldest.clone(), protected: Some(true), label: Some("before upgrade".into()), scope: docs() });
    let WorkerEvent::Tagged { snapshot: guarded } = last(&r) else { panic!("{}", r.2) };
    assert_ne!(guarded.id, oldest);
    assert!(guarded.is_protected() && guarded.label() == Some("before upgrade"));
    let now = list(docs());
    assert_eq!(now.len(), 5);
    assert!(!now.iter().any(|e| e.id == oldest));
    // a new label replaces the old one, `""` removes it; unchanged tags keep the id
    let r = run(&s, WorkerOp::Tag { snapshot: guarded.id.clone(), protected: None, label: Some("kept".into()), scope: docs() });
    let WorkerEvent::Tagged { snapshot: relabelled } = last(&r) else { panic!("{}", r.2) };
    assert_eq!(relabelled.tags.iter().filter(|t| t.starts_with(LABEL_TAG_PREFIX)).count(), 1);
    let r = run(&s, WorkerOp::Tag { snapshot: relabelled.id.clone(), protected: Some(true), label: None, scope: docs() });
    let WorkerEvent::Tagged { snapshot: same } = last(&r) else { panic!("{}", r.2) };
    assert_eq!(same.id, relabelled.id);
    let guarded = same;
    // out of scope: another job's tag, another NAS, `latest`
    let r = run(&s, WorkerOp::Tag { snapshot: guarded.id.clone(), protected: Some(false), label: None, scope: Some(scope("rynas-job:photo", "nas")) });
    assert!(!r.1 && matches!(last(&r), WorkerEvent::Error { message } if message.starts_with(WORKER_SNAPSHOT_MISSING)), "{}", r.2);
    let r = run(&s, WorkerOp::Tag { snapshot: guarded.id.clone(), protected: Some(false), label: None, scope: Some(scope("rynas-job:docs", "nas2")) });
    assert!(!r.1, "{}", r.2);
    let r = run(&s, WorkerOp::Tag { snapshot: "latest".into(), protected: Some(true), label: None, scope: docs() });
    assert!(!r.1, "{}", r.2);
    let r = run(&s, WorkerOp::Tag { snapshot: guarded.id.clone(), protected: None, label: Some("a,b".into()), scope: docs() });
    assert!(!r.1, "{}", r.2);

    // the thinning preset with a cap of 2: the newest and the protected version are not
    // counted, so 4 of the 5 stay
    let retain = |dry_run| WorkerOp::Retain {
        scope: docs().unwrap(),
        retention: Retention::thinning(2),
        dry_run,
        min_age_days: 0,
        schedule_interval_s: Some(86_400),
        before_run: false,
    };
    let r = run(&s, retain(true));
    let WorkerEvent::Retained { timeline: preview } = last(&r) else { panic!("{}", r.2) };
    assert_eq!((preview.kept, preview.removed), (4, 1), "{preview:?}");
    assert_eq!(list(docs()).len(), 5, "a dry run removes nothing");
    let p = preview.versions.iter().find(|d| d.snapshot.id == guarded.id).unwrap();
    assert!(p.keep && p.reasons.contains(&KeepReason::Protected));
    assert!(preview.versions[0].reasons.contains(&KeepReason::Newest));
    let gone = preview.versions.iter().find(|d| !d.keep).unwrap();
    assert!(matches!(gone.removed_by, Some(RemoveReason::NoRule | RemoveReason::OverCap)));
    assert!(gone.snapshot.id != guarded.id && gone.snapshot.id != preview.versions[0].snapshot.id);

    let r = run(&s, retain(false));
    let WorkerEvent::Retained { timeline: done } = last(&r) else { panic!("{}", r.2) };
    assert_eq!(done.versions, preview.versions, "the run decides as the preview");
    let mut left: Vec<String> = list(docs()).into_iter().map(|e| e.id).collect();
    let mut shown: Vec<String> = preview.versions.iter().filter(|d| d.keep).map(|d| d.snapshot.id.clone()).collect();
    left.sort();
    shown.sort();
    assert_eq!(left, shown, "what stays is what the preview kept");
    assert!(list(Some(scope("rynas-job:photo", "nas"))).len() == 1);
    assert!(list(Some(scope("rynas-job:docs", "nas2"))).len() == 1);
    // the protected version is still there with its tag (restic honours it with --keep-tag)
    assert!(list(docs()).iter().any(|e| e.id == guarded.id && e.tags.iter().any(|t| t == PROTECTED_TAG)));
}

/// rustic's own delete protection (a snapshot written delete-never by another tool) is a
/// protected floor of `Retain`, as `Forget` honoured it: the preview shows it protected and
/// the run leaves it.
#[test]
fn retain_keeps_a_delete_never_snapshot() {
    use rustic_core::repofile::{DeleteOption, SnapshotFile};
    use rynas_api_types::backup::{KeepReason, SnapshotEntry};

    let t = tempfile::tempdir().unwrap();
    let data = t.path().join("snap");
    std::fs::create_dir_all(&data).unwrap();
    let repo_path = t.path().join("repo");
    let s = spec(&repo_path, PW);
    assert!(run(&s, WorkerOp::Init).1);
    for i in 0..3 {
        std::fs::write(data.join("a.txt"), format!("version {i}")).unwrap();
        let r = run(
            &s,
            WorkerOp::Backup {
                sources: vec![WorkerSource { read: data.display().to_string(), as_path: "/volume1/docs".into(), excludes: vec![], ignore_ctime: false }],
                tags: vec!["rynas".into(), "rynas-job:docs".into()],
                host: "nas".into(),
                excludes: vec![],
                scope: None,
            },
        );
        assert!(r.1, "{}", r.2);
    }
    // mark the oldest delete-never, as `rustic forget`/`backup --delete-never` would
    let backends = rustic_backend::BackendOptions::default()
        .repository(repo_path.display().to_string())
        .to_backends()
        .unwrap();
    let repo = rustic_core::Repository::new(&rustic_core::RepositoryOptions::default().no_cache(true), &backends)
        .unwrap()
        .open(&rustic_core::Credentials::Password(PW.into()))
        .unwrap();
    let snaps = repo.get_all_snapshots().unwrap();
    let oldest: &SnapshotFile = snaps.iter().min_by_key(|s| s.time.timestamp()).unwrap();
    let mut never = oldest.clone();
    never.delete = DeleteOption::Never;
    repo.save_snapshots(vec![never]).unwrap();
    repo.delete_snapshots(&[oldest.id]).unwrap();
    let list = || -> Vec<SnapshotEntry> {
        let r = run(&s, WorkerOp::Snapshots { scope: docs() });
        let WorkerEvent::Snapshots { list } = last(&r) else { panic!("{}", r.2) };
        list.clone()
    };
    let held: Vec<_> = list().into_iter().filter(|e| e.delete_protected).collect();
    assert_eq!(held.len(), 1);
    let held = held[0].clone();
    assert!(!held.is_protected() && held.is_held());

    // rules keeping only the newest: everything but the newest and the delete-never goes
    let only_newest = |dry_run| WorkerOp::Retain {
        scope: docs().unwrap(),
        retention: Retention { last: 1, hourly: 0, daily: 0, weekly: 0, monthly: 0, yearly: 0, ..Retention::SMART },
        dry_run,
        min_age_days: 0,
        schedule_interval_s: None,
        before_run: false,
    };
    let r = run(&s, only_newest(true));
    let WorkerEvent::Retained { timeline: preview } = last(&r) else { panic!("{}", r.2) };
    let p = preview.versions.iter().find(|d| d.snapshot.id == held.id).unwrap();
    assert!(p.keep && p.reasons.contains(&KeepReason::Protected), "{preview:?}");
    assert_eq!((preview.kept, preview.removed), (2, 1), "{preview:?}");
    let r = run(&s, only_newest(false));
    assert!(r.1, "{}", r.2);
    let left = list();
    assert_eq!(left.len(), 2);
    assert!(left.iter().any(|e| e.id == held.id));
}

/// Making room on a full destination: the retention before a run keeps the newest version
/// (the next one is not written yet), the prune repacks nothing, does not start without room
/// for the index, and marks what is unused; the repository stays whole.
#[test]
fn room_is_made_before_a_run_on_a_full_destination() {
    let t = tempfile::tempdir().unwrap();
    let data = t.path().join("snap");
    std::fs::create_dir_all(&data).unwrap();
    let s = spec(&t.path().join("repo"), PW);
    assert!(run(&s, WorkerOp::Init).1);
    let backup = |file: &str, body: Vec<u8>| {
        let _ = std::fs::remove_dir_all(&data);
        std::fs::create_dir_all(&data).unwrap();
        std::fs::write(data.join(file), body).unwrap();
        let r = run(
            &s,
            WorkerOp::Backup {
                sources: vec![WorkerSource { read: data.display().to_string(), as_path: "/volume1/docs".into(), excludes: vec![], ignore_ctime: false }],
                tags: vec!["rynas".into(), "rynas-job:docs".into()],
                host: "nas".into(),
                excludes: vec![],
                scope: None,
            },
        );
        assert!(r.1, "{}", r.2);
    };
    // two versions with nothing in common
    backup("old.bin", (0..200_000u32).flat_map(|i| i.wrapping_mul(2_654_435_761).to_le_bytes()).collect());
    backup("new.txt", b"hello".to_vec());
    let r = run(
        &s,
        WorkerOp::Retain {
            scope: docs().unwrap(),
            retention: Retention { last: 1, hourly: 0, daily: 0, weekly: 0, monthly: 0, yearly: 0, ..Retention::SMART },
            dry_run: false,
            min_age_days: 0,
            schedule_interval_s: None,
            before_run: true,
        },
    );
    let WorkerEvent::Retained { timeline } = last(&r) else { panic!("{}", r.2) };
    assert_eq!((timeline.kept, timeline.removed), (1, 1), "{timeline:?}");
    let r = run(&s, WorkerOp::Reclaim { free_bytes: 1000 });
    assert!(matches!(last(&r), WorkerEvent::Error { message } if message.contains("index")), "{}", r.2);
    // marked now, deleted by a prune a day later: never at once
    for _ in 0..2 {
        let r = run(&s, WorkerOp::Reclaim { free_bytes: 1 << 30 });
        assert!(
            matches!(last(&r), WorkerEvent::Reclaimed { freed_bytes: 0, waiting_bytes } if *waiting_bytes > 100_000),
            "{}",
            r.2
        );
    }
    let r = run(&s, WorkerOp::Check { read_percent: 100, slice: None });
    let WorkerEvent::Checked { errors, .. } = last(&r) else { panic!("{}", r.2) };
    assert!(errors.is_empty(), "{errors:?}");
    backup("new.txt", b"hello again".to_vec());
    let r = run(&s, WorkerOp::Snapshots { scope: docs() });
    assert!(matches!(last(&r), WorkerEvent::Snapshots { list } if list.len() == 2), "{}", r.2);
}

/// Issue #114: a FAT/exFAT/NTFS volume on a removable drive gives new inode numbers at each
/// mount and no real change time. Seen again "through a new mount" (the same files copied
/// with their modification times: new inodes, new ctimes), a source with `ignore_ctime`
/// reads nothing again; one without would hash every file again.
#[test]
fn removable_source_is_not_read_again_after_a_remount() {
    let t = tempfile::tempdir().unwrap();
    let repo = t.path().join("repo");
    let mount1 = t.path().join("mount1");
    std::fs::create_dir_all(mount1.join("DCIM")).unwrap();
    let names = ["a.jpg", "b.jpg", "DCIM/c.jpg", "DCIM/d.mov"];
    for (i, f) in names.iter().enumerate() {
        std::fs::write(mount1.join(f), vec![i as u8; 50_000 + i * 1000]).unwrap();
    }
    // the same volume mounted again: every file a new inode and a new ctime, same mtime
    let remount = |to: &Path| {
        std::fs::create_dir_all(to.join("DCIM")).unwrap();
        for f in names {
            std::fs::copy(mount1.join(f), to.join(f)).unwrap();
            let m = std::fs::metadata(mount1.join(f)).unwrap().modified().unwrap();
            std::fs::File::options().write(true).open(to.join(f)).unwrap().set_modified(m).unwrap();
        }
    };
    let s = spec(&repo, PW);
    assert!(run(&s, WorkerOp::Init).1);
    let backup = |read: &Path, ignore_ctime: bool| WorkerOp::Backup {
        sources: vec![WorkerSource {
            read: read.display().to_string(),
            as_path: "/removable/1A2B-3C4D".into(),
            excludes: vec![],
            ignore_ctime,
        }],
        tags: vec!["rynas-job:usb".into()],
        host: "nas".into(),
        excludes: vec![],
        scope: Some(scope("rynas-job:usb", "nas")),
    };
    let summary = |r: &(Vec<WorkerEvent>, bool, String)| {
        let WorkerEvent::BackedUp { snapshot } = last(r).clone() else { panic!("{}", r.2) };
        snapshot.summary.unwrap()
    };
    let first = summary(&run(&s, backup(&mount1, true)));
    assert_eq!(first.files_new, 4, "{first:?}");
    let mount2 = t.path().join("mount2");
    remount(&mount2);
    let again = summary(&run(&s, backup(&mount2, true)));
    assert_eq!((again.files_unmodified, again.files_changed, again.files_new), (4, 0, 0), "{again:?}");
    // the contrast: with ctime compared, the same remount reads every file again
    let mount3 = t.path().join("mount3");
    remount(&mount3);
    let strict = summary(&run(&s, backup(&mount3, false)));
    assert_eq!(strict.files_unmodified, 0, "{strict:?}");
}

/// B1 change list: a known set of changes between two versions (added, removed, changed,
/// metadata only, a file that became a folder, a removed folder with its files), pages,
/// filters, the reverse direction, the first version (all added) and the CSV on stdout;
/// the run statistics of rustic's summary.
#[test]
fn change_list_between_versions() {
    use rynas_api_types::backup::{ChangeKind, SnapshotDiff};
    use std::os::unix::fs::PermissionsExt;
    let t = tempfile::tempdir().unwrap();
    let repo = t.path().join("repo");
    let data = t.path().join("snap");
    std::fs::create_dir_all(data.join("sub")).unwrap();
    for (f, c) in [("keep.txt", "same"), ("change.txt", "v1"), ("gone.txt", "bye"), ("meta.txt", "m"), ("flip", "f"), ("sub/x.txt", "x")] {
        std::fs::write(data.join(f), c).unwrap();
    }
    let s = spec(&repo, PW);
    assert!(run(&s, WorkerOp::Init).1);
    let backup = || WorkerOp::Backup {
        sources: vec![WorkerSource { read: data.display().to_string(), as_path: "/volume1/docs".into(), excludes: vec![], ignore_ctime: false }],
        tags: vec!["rynas-job:docs".into()],
        host: "nas".into(),
        excludes: vec![],
        scope: docs(),
    };
    let r = run(&s, backup());
    let WorkerEvent::BackedUp { snapshot: v1 } = last(&r).clone() else { panic!("{}", r.2) };
    assert_eq!(v1.summary.unwrap().total_files, 6);
    std::fs::write(data.join("change.txt"), "version two").unwrap();
    std::fs::remove_file(data.join("gone.txt")).unwrap();
    std::fs::write(data.join("new.txt"), "fresh").unwrap();
    std::fs::set_permissions(data.join("meta.txt"), std::fs::Permissions::from_mode(0o600)).unwrap();
    std::fs::remove_file(data.join("flip")).unwrap();
    std::fs::create_dir(data.join("flip")).unwrap();
    std::fs::write(data.join("flip/in.txt"), "inside").unwrap();
    std::fs::remove_dir_all(data.join("sub")).unwrap();
    let r = run(&s, backup());
    let WorkerEvent::BackedUp { snapshot: v2 } = last(&r).clone() else { panic!("{}", r.2) };
    // run statistics: 2 new, the 3 others changed or not; removed = 6 − 3 (rynasd)
    let sum = v2.summary.unwrap();
    assert_eq!((sum.files_new, sum.files_changed + sum.files_unmodified, sum.total_files), (2, 3, 5), "{sum:?}");

    let diff = |to: &str, from: Option<&str>, limit: u32, after: Option<&str>, kinds: Vec<ChangeKind>| -> SnapshotDiff {
        let r = run(&s, WorkerOp::Diff {
            to: to.into(),
            from: from.map(Into::into),
            limit,
            csv: false,
            scope: docs(),
            after: after.map(Into::into),
            filter: "/VOLUME1/docs/".into(),
            kinds,
        });
        match last(&r) {
            WorkerEvent::Diffed { diff } => diff.clone(),
            _ => panic!("{}", r.2),
        }
    };
    let d = diff("latest", None, 100, None, vec![]);
    assert_eq!((d.from.as_str(), d.to.as_str()), (v1.id.as_str(), v2.id.as_str()));
    let got: Vec<(&str, ChangeKind)> = d.entries.iter().map(|e| (e.path.trim_start_matches("/volume1/docs/"), e.kind)).collect();
    use ChangeKind::*;
    assert_eq!(
        got,
        vec![
            ("change.txt", Changed),
            ("flip", TypeChanged),
            ("flip/in.txt", Added),
            ("gone.txt", Removed),
            ("meta.txt", Metadata),
            ("new.txt", Added),
            ("sub", Removed),
            ("sub/x.txt", Removed),
        ]
    );
    let c = &d.entries[0];
    assert_eq!((c.size_before, c.size_after, c.dir), (Some(2), Some(11), false));
    assert!(d.entries[6].dir && !d.truncated);
    let sm = d.summary;
    assert_eq!((sm.added, sm.removed, sm.changed, sm.metadata), (2, 3, 2, 1));
    // added: 9 (change.txt) + 5 + 6; removed: 3 + 1 (flip, the file) + 1
    assert_eq!((sm.bytes_added, sm.bytes_removed), (9 + 5 + 6, 3 + 1 + 1));

    // pages of 3, the summary always of the whole list
    let p1 = diff(&v2.id, None, 3, None, vec![]);
    assert!(p1.truncated && p1.entries.len() == 3 && p1.summary == sm);
    let p2 = diff(&v2.id, None, 3, Some(&p1.entries[2].path), vec![]);
    assert!(p2.truncated && p2.entries[0].path.ends_with("/gone.txt"));
    let p3 = diff(&v2.id, None, 3, Some(&p2.entries[2].path), vec![]);
    assert!(!p3.truncated && p3.entries.len() == 2 && p3.entries[1].path.ends_with("/sub/x.txt"));
    // kinds
    let rm = diff(&v2.id, None, 100, None, vec![Removed]);
    assert_eq!((rm.entries.len(), rm.summary.removed, rm.summary.added), (3, 3, 0));
    // the other way round
    let back = diff(&v1.id, Some(&v2.id), 100, None, vec![]);
    assert!(back.entries.iter().any(|e| e.path.ends_with("/new.txt") && e.kind == Removed));
    // the first version: no previous one, everything added
    let first = diff(&v1.id, None, 100, None, vec![]);
    assert!(first.from.is_empty() && first.entries.iter().all(|e| e.kind == Added) && first.summary.added == 7);

    // CSV: every line on stdout, the result on stderr
    let mut child = Command::new(env!("CARGO_BIN_EXE_rynas-backup-worker"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let req = WorkerRequest {
        repo: s.clone(),
        op: WorkerOp::Diff { to: v2.id.clone(), from: None, limit: 1, csv: true, scope: docs(), after: None, filter: String::new(), kinds: vec![] },
        cache_dir: None,
    };
    child.stdin.take().unwrap().write_all(serde_json::to_string(&req).unwrap().as_bytes()).unwrap();
    let out = child.wait_with_output().unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{err}");
    let csv = String::from_utf8(out.stdout).unwrap();
    let lines: Vec<&str> = csv.split_terminator("\r\n").collect();
    assert_eq!(lines[0], "kind,path,folder,size_before,size_after,size_delta,modified");
    assert!(lines.contains(&"removed,/volume1/docs/sub,yes,,,,") || lines.iter().any(|l| l.starts_with("removed,/volume1/docs/sub,yes,")), "{csv}");
    assert!(lines.iter().any(|l| l.starts_with("changed,/volume1/docs/change.txt,no,2,11,9,")), "{csv}");
    assert!(lines.len() > 8, "{csv}");
    assert!(err.lines().any(|l| l.contains("\"diffed\"")), "{err}");
    // an unknown version: an error, nothing on stdout
    let r = run(&s, WorkerOp::Diff { to: "0123abcd".into(), from: None, limit: 10, csv: false, scope: docs(), after: None, filter: String::new(), kinds: vec![] });
    assert!(!r.1 && matches!(last(&r), WorkerEvent::Error { .. }), "{}", r.2);
}

/// B1 rotating verification on a fixture: every slice in one pass, a range across the last
/// slice, then a corrupted data pack found in its own slice (slice `s` holds the packs
/// whose id starts with the byte `bitrev8(s)`) and not in the others.
#[test]
fn rotating_verification_finds_a_corrupted_pack() {
    let t = tempfile::tempdir().unwrap();
    let repo = t.path().join("repo");
    let data = t.path().join("snap");
    std::fs::create_dir_all(&data).unwrap();
    let mut x: u64 = 0x9e37_79b9_7f4a_7c15;
    let noise: Vec<u8> = (0..2_000_000)
        .map(|_| {
            x = x.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
            (x >> 56) as u8
        })
        .collect();
    std::fs::write(data.join("noise.bin"), &noise).unwrap();
    std::fs::write(data.join("small.txt"), "small").unwrap();
    let s = spec(&repo, PW);
    assert!(run(&s, WorkerOp::Init).1);
    let backup = WorkerOp::Backup {
        sources: vec![WorkerSource { read: data.display().to_string(), as_path: "/volume1/docs".into(), excludes: vec![], ignore_ctime: false }],
        tags: vec!["rynas-job:docs".into()],
        host: "nas".into(),
        excludes: vec![],
        scope: None,
    };
    let r = run(&s, backup);
    assert!(r.1, "{}", r.2);
    let verify = |from: u32, max: u32, time_limit_s: u32| {
        let r = run(&s, WorkerOp::Verify { total: 256, from, max, time_limit_s });
        assert!(r.1, "{}", r.2);
        match last(&r).clone() {
            WorkerEvent::Verified { slices, next, read_bytes, stopped_at_limit, errors, .. } => {
                (slices, next, read_bytes, stopped_at_limit, errors)
            }
            other => panic!("{other:?}"),
        }
    };

    // a whole pass: every slice, the data read
    let (slices, next, read_bytes, stopped, errors) = verify(0, 256, 0);
    assert_eq!((slices.len(), next, stopped), (256, 0, false));
    assert!(errors.is_empty(), "{errors:?}");
    assert!(read_bytes > 1_000_000, "{read_bytes}");
    // a check of a random share says what it read too
    let r = run(&s, WorkerOp::Check { read_percent: 100, slice: None });
    assert!(matches!(last(&r), WorkerEvent::Checked { read_bytes, .. } if *read_bytes > 1_000_000), "{}", r.2);
    // a time-limited range across the end of the rotation
    let (slices, next, _, stopped, errors) = verify(250, 10, 600);
    assert_eq!(slices, (250..256).chain(0..4).collect::<Vec<u32>>());
    assert_eq!((next, stopped), (4, false));
    assert!(errors.is_empty());

    // corrupt the largest pack (the file's data) in the middle
    let mut packs = Vec::new();
    for d in std::fs::read_dir(repo.join("data")).unwrap() {
        for f in std::fs::read_dir(d.unwrap().path()).unwrap() {
            let f = f.unwrap();
            packs.push((f.metadata().unwrap().len(), f.path()));
        }
    }
    packs.sort();
    let (len, path) = packs.last().unwrap().clone();
    let name = path.file_name().unwrap().to_string_lossy().into_owned();
    let bad = u32::from(u8::from_str_radix(&name[..2], 16).unwrap().reverse_bits());
    let mut perm = std::fs::metadata(&path).unwrap().permissions();
    #[allow(clippy::permissions_set_readonly_false)]
    perm.set_readonly(false);
    std::fs::set_permissions(&path, perm).unwrap();
    let mut bytes = std::fs::read(&path).unwrap();
    let mid = (len / 2) as usize;
    bytes[mid] ^= 0xff;
    std::fs::write(&path, &bytes).unwrap();

    // its slice: errors, not counted as read; the next slice: clean
    let (slices, next, _, _, errors) = verify(bad, 1, 0);
    assert!(!errors.is_empty(), "slice {bad} of pack {name}");
    assert!(slices.is_empty());
    assert_eq!(next, (bad + 1) % 256);
    let (slices, _, _, _, errors) = verify((bad + 1) % 256, 1, 0);
    assert!(errors.is_empty(), "{errors:?}");
    assert_eq!(slices, vec![(bad + 1) % 256]);
    // a whole pass finds it too and never counts its slice
    let (slices, next, _, _, errors) = verify(0, 256, 0);
    assert!(!errors.is_empty() && !slices.contains(&bad) && next == 0);
}

// ---- B3 package B: destination space ----

fn space_of(r: &(Vec<WorkerEvent>, bool, String)) -> (rynas_api_types::backup::SpaceSource, Option<u64>, Option<u64>) {
    assert!(r.1, "{}", r.2);
    match last(r) {
        WorkerEvent::Space { source, total_bytes, free_bytes } => (*source, *total_bytes, *free_bytes),
        e => panic!("{e:?}"),
    }
}

#[test]
fn space_of_a_local_folder_and_the_unknown_ones() {
    use rynas_api_types::backup::SpaceSource;
    let d = tempfile::tempdir().unwrap();
    // the repository is not created yet: its nearest existing parent
    let (src, total, free) = space_of(&run(&spec(&d.path().join("repo/sub"), PW), WorkerOp::Space));
    assert_eq!(src, SpaceSource::Filesystem);
    assert!(total.unwrap() > 0 && free.unwrap() <= total.unwrap());
    // never opens the repository: nothing was created
    assert!(!d.path().join("repo").exists());
    for repository in ["rest:http://127.0.0.1:1/", "opendal:s3", "opendal:b2"] {
        let s = RepoSpec { repository: repository.into(), password: PW.into(), ..Default::default() };
        assert_eq!(space_of(&run(&s, WorkerOp::Space)), (SpaceSource::Unknown, None, None));
    }
}

#[test]
fn space_of_an_sftp_destination() {
    // the e2e has no SFTP server: the df parsing is a unit test of `space.rs`
    eprintln!("skipped: no SFTP server in the worker's e2e (see space::tests::sftp_df_output)");
}

#[test]
fn space_of_an_rclone_remote() {
    use rynas_api_types::backup::SpaceSource;
    // rclone is not on PATH in non-interactive shells: `RCLONE=/path/to/rclone`
    let Some(rclone) = std::env::var_os("RCLONE").filter(|p| Path::new(p).is_file()) else {
        eprintln!("skipped: set RCLONE to an rclone binary to test `rclone about`");
        return;
    };
    let d = tempfile::tempdir().unwrap();
    std::fs::create_dir(d.path().join("repo")).unwrap();
    let mut s = RepoSpec {
        repository: format!("rclone:nas-local:{}/repo", d.path().display()),
        password: PW.into(),
        ..Default::default()
    };
    s.files.insert("RCLONE_CONFIG".into(), "[nas-local]\ntype = local\n".into());
    let dir = Path::new(&rclone).parent().unwrap().display().to_string();
    s.env.insert("PATH".into(), format!("{dir}:{}", std::env::var("PATH").unwrap_or_default()));
    let (src, total, free) = space_of(&run(&s, WorkerOp::Space));
    assert_eq!(src, SpaceSource::Cloud);
    assert!(total.unwrap() > 0 && free.unwrap() <= total.unwrap());
}

/// B3 package C: a job definition is an ordinary version (`/rynas-definition/<job>` from a
/// staging folder, tagged `rynas-definition` and `rynas-definition:<job>`): `Snapshots`
/// without a scope lists it next to the job's versions, `Dump` reads its file, the job's
/// scope never sees it, and its own `Forget` keeps the newest without touching the job.
#[test]
fn a_job_definition_is_an_ordinary_version() {
    let t = tempfile::tempdir().unwrap();
    let repo = t.path().join("repo");
    let (data, staging) = (t.path().join("data"), t.path().join("definition-docs"));
    std::fs::create_dir_all(&data).unwrap();
    std::fs::create_dir_all(&staging).unwrap();
    std::fs::write(data.join("a.txt"), "data").unwrap();
    let s = spec(&repo, PW);
    assert!(run(&s, WorkerOp::Init).1);
    let machine = "rynas-machine:a";
    let job_scope = SnapshotScope {
        tag: "rynas-job:docs".into(),
        host: "nas".into(),
        machine: machine.into(),
        legacy: false,
    };
    let def_scope = SnapshotScope {
        tag: "rynas-definition:docs".into(),
        ..job_scope.clone()
    };
    let r = run(
        &s,
        WorkerOp::Backup {
            sources: vec![WorkerSource {
                read: data.display().to_string(),
                as_path: "/volume1/docs".into(),
                excludes: vec![],
                ignore_ctime: false,
            }],
            tags: vec!["rynas".into(), "rynas-job:docs".into(), machine.into()],
            host: "nas".into(),
            excludes: vec![],
            scope: Some(job_scope.clone()),
        },
    );
    assert!(r.1, "{}", r.2);
    let mut defs = Vec::new();
    for i in 0..3 {
        std::fs::write(staging.join("job.json"), format!("{{\"format\":1,\"n\":{i}}}")).unwrap();
        let r = run(
            &s,
            WorkerOp::Backup {
                sources: vec![WorkerSource {
                    read: staging.display().to_string(),
                    as_path: "/rynas-definition/docs".into(),
                    excludes: vec![],
                    ignore_ctime: false,
                }],
                tags: vec![
                    "rynas".into(),
                    "rynas-definition".into(),
                    "rynas-definition:docs".into(),
                    machine.into(),
                ],
                host: "nas".into(),
                excludes: vec![],
                scope: Some(def_scope.clone()),
            },
        );
        assert!(r.1, "{}", r.2);
        let WorkerEvent::BackedUp { snapshot } = last(&r) else { panic!("{}", r.2) };
        defs.push(snapshot.id.clone());
    }
    let ids = |scope: Option<SnapshotScope>| -> Vec<String> {
        let r = run(&s, WorkerOp::Snapshots { scope });
        let WorkerEvent::Snapshots { list } = last(&r) else { panic!("{}", r.2) };
        list.iter().map(|e| e.id.clone()).collect()
    };
    // plain listing: every version, the definitions too
    let all = ids(None);
    assert_eq!(all.len(), 4);
    assert!(defs.iter().all(|d| all.contains(d)));
    // the job's scope: never a definition
    let job = ids(Some(job_scope.clone()));
    assert_eq!(job.len(), 1);
    assert!(!defs.contains(&job[0]));
    // the file reads back, by id and as `latest` of the definition scope
    for (snapshot, want) in [(defs[0].as_str(), "{\"format\":1,\"n\":0}"), ("latest", "{\"format\":1,\"n\":2}")] {
        let out = t.path().join(format!("out-{snapshot}.json"));
        let r = run(
            &s,
            WorkerOp::Dump {
                snapshot: snapshot.into(),
                path: "/rynas-definition/docs/job.json".into(),
                out: out.display().to_string(),
                max_bytes: 1 << 20,
                scope: Some(def_scope.clone()),
            },
        );
        assert!(r.1, "{}", r.2);
        assert_eq!(std::fs::read_to_string(&out).unwrap(), want);
    }
    // the job's retention keeps its own version and never sees the definitions
    let keep = |last: u32| Retention {
        last,
        hourly: 0,
        daily: 0,
        weekly: 0,
        monthly: 0,
        yearly: 0,
        ..Retention::SMART
    };
    let r = run(
        &s,
        WorkerOp::Forget {
            scope: job_scope,
            retention: keep(1),
            dry_run: false,
            min_age_days: 0,
        },
    );
    let WorkerEvent::Forgot { keep: k, remove } = last(&r) else { panic!("{}", r.2) };
    assert_eq!((k.len(), remove.len()), (1, 0));
    // the definitions' own retention: the newest two
    let r = run(
        &s,
        WorkerOp::Forget {
            scope: def_scope.clone(),
            retention: keep(2),
            dry_run: false,
            min_age_days: 0,
        },
    );
    let WorkerEvent::Forgot { remove, .. } = last(&r) else { panic!("{}", r.2) };
    assert_eq!(remove.iter().map(|e| e.id.clone()).collect::<Vec<_>>(), vec![defs[0].clone()]);
    assert_eq!(ids(Some(def_scope)).len(), 2);
    assert_eq!(ids(None).len(), 3);
}

/// B6 (part 3): a path's versions with a changed / unchanged fingerprint, and the restore
/// test's sample (never below `#snapshot` or `#recycle`, within its budget).
#[test]
fn file_history_and_restore_test_sample() {
    use rynas_api_types::backup::{PathVersion, SampledFile};
    let t = tempfile::tempdir().unwrap();
    let repo = t.path().join("repo");
    let data = t.path().join("snap");
    std::fs::create_dir_all(data.join("sub")).unwrap();
    std::fs::create_dir_all(data.join("#snapshot/old")).unwrap();
    std::fs::write(data.join("a.txt"), "one").unwrap();
    std::fs::write(data.join("sub/b.txt"), "same").unwrap();
    std::fs::write(data.join("#snapshot/old/c.txt"), "never sampled").unwrap();
    let s = spec(&repo, PW);
    assert!(run(&s, WorkerOp::Init).1);
    let backup = || WorkerOp::Backup {
        sources: vec![WorkerSource { read: data.display().to_string(), as_path: "/volume1/docs".into(), excludes: vec![], ignore_ctime: false }],
        tags: vec!["rynas".into(), "rynas-job:docs".into()],
        host: "nas".into(),
        excludes: vec![],
        scope: None,
    };
    assert!(run(&s, backup()).1);
    std::fs::write(data.join("a.txt"), "two, longer").unwrap();
    let r = run(&s, backup());
    assert!(r.1, "{}", r.2);
    let WorkerEvent::BackedUp { snapshot: newest } = last(&r) else { panic!("{}", r.2) };

    let history = |path: &str| {
        let r = run(&s, WorkerOp::History { path: path.into(), scope: docs() });
        assert!(r.1, "{}", r.2);
        let WorkerEvent::History { list } = last(&r).clone() else { panic!("{}", r.2) };
        list
    };
    let a: Vec<PathVersion> = history("/volume1/docs/a.txt");
    assert_eq!(a.len(), 2);
    assert_eq!(a[0].snapshot, newest.id, "newest first");
    assert_eq!((a[0].size, a[1].size), (11, 3));
    assert_ne!(a[0].fingerprint, a[1].fingerprint);
    let b = history("/volume1/docs/sub/b.txt");
    assert_eq!(b.len(), 2);
    assert_eq!(b[0].fingerprint, b[1].fingerprint, "unchanged");
    let sub = history("/volume1/docs/sub");
    assert!(sub.iter().all(|v| v.dir) && sub[0].fingerprint == sub[1].fingerprint);
    // a path no version holds, another job's versions
    assert!(history("/volume1/docs/missing.txt").is_empty());
    assert!(history("/volume2/x").is_empty());
    let r = run(&s, WorkerOp::History { path: "/volume1/docs/a.txt".into(), scope: Some(scope("rynas-job:other", "")) });
    assert!(matches!(last(&r), WorkerEvent::History { list } if list.is_empty()), "{}", r.2);
    let r = run(&s, WorkerOp::History { path: "/".into(), scope: docs() });
    assert!(!r.1);

    let r = run(&s, WorkerOp::Sample { snapshots: vec![newest.id.clone()], n: 20, max_bytes: 1 << 20, scope: docs() });
    assert!(r.1, "{}", r.2);
    let WorkerEvent::Sampled { files } = last(&r).clone() else { panic!("{}", r.2) };
    let paths: Vec<&str> = files.iter().map(|f: &SampledFile| f.path.as_str()).collect();
    assert_eq!(paths, vec!["/volume1/docs/a.txt", "/volume1/docs/sub/b.txt"]);
    assert!(files.iter().all(|f| f.snapshot == newest.id && f.mtime_ms.is_some()));
    // the budget: 5 bytes leave room for b.txt (4) only
    let r = run(&s, WorkerOp::Sample { snapshots: vec![newest.id.clone()], n: 2, max_bytes: 5, scope: docs() });
    assert!(matches!(last(&r), WorkerEvent::Sampled { files } if files.len() == 1 && files[0].size == 4), "{}", r.2);
}

fn one_source(read: &Path, as_path: &str) -> WorkerSource {
    WorkerSource {
        read: read.display().to_string(),
        as_path: as_path.into(),
        excludes: vec![],
        ignore_ctime: false,
    }
}

fn backup_of(sources: Vec<WorkerSource>) -> WorkerOp {
    WorkerOp::Backup {
        sources,
        tags: vec!["rynas".into(), "rynas-job:docs".into()],
        host: "nas".into(),
        excludes: vec![],
        scope: docs(),
    }
}

/// A folder that is not there (a volume not mounted) is never an empty version: the run
/// fails, the other sources are saved.
#[test]
fn a_missing_source_fails_and_the_others_are_saved() {
    let t = tempfile::tempdir().unwrap();
    let s = spec(&t.path().join("repo"), PW);
    let data = t.path().join("data");
    std::fs::create_dir_all(&data).unwrap();
    std::fs::write(data.join("a.txt"), "a").unwrap();
    assert!(run(&s, WorkerOp::Init).1);
    let r = run(
        &s,
        backup_of(vec![one_source(&t.path().join("gone"), "/volume1/gone"), one_source(&data, "/volume1/data")]),
    );
    assert!(!r.1, "{}", r.2);
    assert!(matches!(last(&r), WorkerEvent::Error { message } if message.contains("/volume1/gone")), "{}", r.2);
    let r = run(&s, WorkerOp::Snapshots { scope: docs() });
    let WorkerEvent::Snapshots { list } = last(&r) else { panic!("{}", r.2) };
    assert_eq!(list.iter().map(|e| e.paths.clone()).collect::<Vec<_>>(), vec![vec!["/volume1/data".to_string()]]);
}

/// A file the engine cannot read is left out of the version, and said so.
#[test]
fn unreadable_files_are_reported() {
    use std::os::unix::fs::PermissionsExt;
    let t = tempfile::tempdir().unwrap();
    let s = spec(&t.path().join("repo"), PW);
    let data = t.path().join("data");
    std::fs::create_dir_all(&data).unwrap();
    std::fs::write(data.join("a.txt"), "a").unwrap();
    std::fs::write(data.join("locked.txt"), "b").unwrap();
    std::fs::set_permissions(data.join("locked.txt"), std::fs::Permissions::from_mode(0o000)).unwrap();
    if std::fs::read(data.join("locked.txt")).is_ok() {
        // root reads everything: nothing to see here
        return;
    }
    assert!(run(&s, WorkerOp::Init).1);
    let r = run(&s, backup_of(vec![one_source(&data, "/volume1/data")]));
    assert!(r.1 && matches!(last(&r), WorkerEvent::BackedUp { .. }), "{}", r.2);
    let unread: Vec<_> = r
        .0
        .iter()
        .filter_map(|e| match e {
            WorkerEvent::Unread { as_path, count, samples } => Some((as_path.as_str(), *count, samples.clone())),
            _ => None,
        })
        .collect();
    assert_eq!(unread.len(), 1, "{}", r.2);
    assert_eq!((unread[0].0, unread[0].1), ("/volume1/data", 1));
    // named by the path of the version, not by the snapshot it was read from
    assert!(unread[0].2[0].starts_with("/volume1/data/locked.txt: "), "{}", unread[0].2[0]);
}
