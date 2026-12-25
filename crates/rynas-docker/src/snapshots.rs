//! Read-only snapshots of a stack folder (`/<vol>/docker/.snapshots/<stack>/<id>`, with
//! `<id>.json` next to it: reason and the images the services ran) and the rollback.
//!
//! The snapshots are outside the stacks folder on purpose: folder-based managers scan
//! `stacks/` and would list a copy as another stack.
//!
//! Rollback of a stack (stopped first by the caller): a read-only snapshot of the current
//! folder (`before-rollback`), a writable snapshot of the chosen one next to the folder,
//! then two renames swap them and the old folder is deleted (it is kept in the
//! `before-rollback` snapshot). The images go back by tag ([`retag_cmds`]).

use std::path::{Path, PathBuf};

use rynas_api_types::docker::{ServiceImage, StackSnapshot};
use rynas_btrfs::ioctl;
use rynas_tasks::Cmd;
use serde::{Deserialize, Serialize};

use crate::stacks::{check_name, is_subvolume, remove_tree};
use crate::{Layout, parse_stamp, stamp, under};

/// What `<id>.json` holds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct SnapshotMeta {
    pub reason: String,
    pub created_s: i64,
    #[serde(default)]
    pub images: Vec<ServiceImage>,
}

/// Valid snapshot reasons.
pub const REASONS: &[&str] = &["manual", "update", "pull", "before-rollback"];

fn snap_dir(root: &Path, layout: &Layout, stack: &str) -> PathBuf {
    under(root, &layout.stack_snapshots(stack))
}

/// Can the stack folder be snapshotted (a btrfs subvolume)?
pub fn supported(root: &Path, layout: &Layout, stack: &str) -> bool {
    is_subvolume(&under(root, &layout.stack(stack)))
}

/// The snapshots of a stack, newest first.
pub fn list(root: &Path, layout: &Layout, stack: &str) -> Vec<StackSnapshot> {
    let dir = snap_dir(root, layout, stack);
    let Ok(rd) = std::fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut v: Vec<StackSnapshot> = rd
        .flatten()
        .filter(|e| e.path().is_dir())
        .filter_map(|e| {
            let id = e.file_name().to_str()?.to_string();
            let created = parse_stamp(&id)?;
            let meta: SnapshotMeta = std::fs::read_to_string(dir.join(format!("{id}.json")))
                .ok()
                .and_then(|t| serde_json::from_str(&t).ok())
                .unwrap_or_default();
            Some(StackSnapshot {
                id,
                created_s: if meta.created_s > 0 {
                    meta.created_s
                } else {
                    created
                },
                reason: if meta.reason.is_empty() {
                    "manual".into()
                } else {
                    meta.reason
                },
                images: meta.images,
            })
        })
        .collect();
    v.sort_by(|a, b| b.id.cmp(&a.id));
    v
}

/// Takes a read-only snapshot of the stack folder. The id is the UTC time (one second later
/// when that id exists).
pub fn take(
    root: &Path,
    layout: &Layout,
    stack: &str,
    reason: &str,
    images: Vec<ServiceImage>,
    now_s: i64,
) -> Result<StackSnapshot, String> {
    check_name(stack).map_err(|e| e.to_string())?;
    if !REASONS.contains(&reason) {
        return Err(format!("invalid snapshot reason {reason}"));
    }
    let live = under(root, &layout.stack(stack));
    if !is_subvolume(&live) {
        return Err(format!(
            "{} is not a btrfs subvolume: snapshots are not available for this stack",
            layout.stack(stack)
        ));
    }
    let dir = snap_dir(root, layout, stack);
    std::fs::create_dir_all(&dir).map_err(|e| format!("mkdir {}: {e}", dir.display()))?;
    let mut t = now_s;
    while dir.join(stamp(t)).exists() {
        t += 1;
    }
    let id = stamp(t);
    let src = ioctl::open_dir(&live).map_err(|e| format!("{}: {e}", live.display()))?;
    let dst = ioctl::open_dir(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    ioctl::create_snapshot(&src, &dst, &id, true)
        .map_err(|e| format!("snapshot of {stack}: {e}"))?;
    let meta = SnapshotMeta {
        reason: reason.into(),
        created_s: t,
        images,
    };
    std::fs::write(
        dir.join(format!("{id}.json")),
        serde_json::to_string_pretty(&meta).unwrap_or_default(),
    )
    .map_err(|e| {
        // without its metadata (a full volume) it would stay behind as a manual snapshot
        // that knows no images
        let _ = delete(root, layout, stack, &id, &|_| {});
        format!("snapshot metadata: {e}")
    })?;
    Ok(StackSnapshot {
        id,
        created_s: t,
        reason: meta.reason,
        images: meta.images,
    })
}

fn check_id(id: &str) -> Result<(), String> {
    parse_stamp(id)
        .map(|_| ())
        .ok_or_else(|| format!("invalid snapshot id {id:?}"))
}

/// Deletes one snapshot and its metadata.
pub fn delete(
    root: &Path,
    layout: &Layout,
    stack: &str,
    id: &str,
    log: &dyn Fn(&str),
) -> Result<(), String> {
    check_name(stack).map_err(|e| e.to_string())?;
    check_id(id)?;
    let dir = snap_dir(root, layout, stack);
    let p = dir.join(id);
    if !p.is_dir() {
        return Err(format!("no snapshot {id} of {stack}"));
    }
    remove_tree(&p, log)?;
    let _ = std::fs::remove_file(dir.join(format!("{id}.json")));
    Ok(())
}

/// Deletes the oldest snapshots beyond `keep`; the snapshots deleted (with the images they
/// recorded: once no other rollback point holds them, nothing needs them for a rollback).
/// `kept(path, id)` names snapshots never deleted (pinned ones, the one a rollback just went
/// back to); they do not count against `keep`. The newest snapshot always stays (`keep` is at
/// least 1).
pub fn prune(
    root: &Path,
    layout: &Layout,
    stack: &str,
    keep: usize,
    kept: &dyn Fn(&Path, &str) -> bool,
    log: &dyn Fn(&str),
) -> Vec<StackSnapshot> {
    let dir = snap_dir(root, layout, stack);
    list(root, layout, stack)
        .into_iter()
        .filter(|s| !kept(&dir.join(&s.id), &s.id))
        .skip(keep.max(1))
        .filter(|s| delete(root, layout, stack, &s.id, log).is_ok())
        .collect()
}

/// The image ids every stack snapshot recorded (rollback points need them on the host),
/// stacks removed since included.
pub fn all_images(root: &Path, layout: &Layout) -> std::collections::BTreeSet<String> {
    let dir = snap_dir(root, layout, "x");
    let Some(parent) = dir.parent() else {
        return Default::default();
    };
    std::fs::read_dir(parent)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.path().is_dir())
        .filter_map(|e| e.file_name().to_str().map(str::to_string))
        .filter(|n| check_name(n).is_ok())
        .flat_map(|n| list(root, layout, &n))
        .flat_map(|s| s.images.into_iter().map(|i| i.image_id))
        .filter(|id| !id.is_empty())
        .collect()
}

/// The metadata of one snapshot.
pub fn get(root: &Path, layout: &Layout, stack: &str, id: &str) -> Option<StackSnapshot> {
    list(root, layout, stack).into_iter().find(|s| s.id == id)
}

/// Puts the stack folder back to snapshot `id` (the stack must be stopped). A
/// `before-rollback` snapshot of the current folder is taken first.
pub fn rollback(
    root: &Path,
    layout: &Layout,
    stack: &str,
    id: &str,
    images_now: Vec<ServiceImage>,
    now_s: i64,
    log: &dyn Fn(&str),
) -> Result<StackSnapshot, String> {
    check_name(stack).map_err(|e| e.to_string())?;
    check_id(id)?;
    let snap = snap_dir(root, layout, stack).join(id);
    if !snap.is_dir() {
        return Err(format!("no snapshot {id} of {stack}"));
    }
    let before = take(root, layout, stack, "before-rollback", images_now, now_s)?;
    log(&format!("current folder kept as snapshot {}", before.id));
    let stacks = under(root, &layout.stacks());
    // holds the writable copy, then (after the exchange) the replaced folder: whatever a
    // crash leaves under this name is a copy, the stack itself is never without its folder
    let old = format!(".{stack}.rynas-old");
    let parent = ioctl::open_dir(&stacks).map_err(|e| format!("{}: {e}", stacks.display()))?;
    // `.rynas-new`: the name the copy had in older versions
    for leftover in [&format!(".{stack}.rynas-new"), &old] {
        let p = stacks.join(leftover);
        if p.exists() {
            remove_tree(&p, log)?;
        }
    }
    let src = ioctl::open_dir(&snap).map_err(|e| format!("{}: {e}", snap.display()))?;
    ioctl::create_snapshot(&src, &parent, &old, false)
        .map_err(|e| format!("writable copy of snapshot {id}: {e}"))?;
    if let Err(e) = ioctl::rename_exchange(&parent, stack, &old) {
        let _ = ioctl::destroy_subvolume(&parent, &old);
        return Err(format!("moving the snapshot in place: {e}"));
    }
    log(&format!(
        "stack folder {} restored from snapshot {id}",
        layout.stack(stack)
    ));
    if let Err(e) = remove_tree(&stacks.join(&old), log) {
        log(&format!(
            "the replaced folder {old} could not be deleted: {e}"
        ));
    }
    Ok(before)
}

/// Commands that give each service's image reference back the image it ran when the
/// snapshot was taken: `docker image tag <image_id> <image>`; when the image is gone,
/// `docker pull <repo>@<digest>` first (only with a known digest). `present` tells whether an
/// image id still exists locally. A reference that names its image by itself (pinned by
/// digest, `repo:tag@sha256:…`, or a bare image id) has no tag to move back: the restored
/// compose file runs that image as it is (`up` pulls a missing pinned digest), so it gets
/// no command ([`with_compose_refs`] first gives bare ids the reference the compose file
/// names).
pub fn retag_cmds(images: &[ServiceImage], present: &dyn Fn(&str) -> bool) -> Vec<Cmd> {
    let mut v = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    for i in images {
        if i.image.is_empty()
            || i.image_id.is_empty()
            || names_itself(&i.image)
            || !seen.insert(i.image.clone())
        {
            continue;
        }
        if !present(&i.image_id) {
            match &i.digest {
                Some(d) => v.push(
                    Cmd::new("docker")
                        .args(["pull", "--quiet", d])
                        .env_clear()
                        .timeout(std::time::Duration::from_secs(30 * 60)),
                ),
                None => continue,
            }
            let src = i.digest.clone().unwrap_or_default();
            v.push(tag_cmd(&src, &i.image));
        } else {
            v.push(tag_cmd(&i.image_id, &i.image));
        }
    }
    v
}

/// Does `image` name its image by itself (a digest reference, or a bare image id)? Such a
/// reference cannot be tagged (`docker image tag` refuses a digest) and needs no tag.
fn names_itself(image: &str) -> bool {
    image.contains('@') || is_bare_id(image)
}

/// The engine lists a container's image by its id (`sha256:…`) once the tag the container
/// was made from points to another image.
fn is_bare_id(image: &str) -> bool {
    image.starts_with("sha256:")
}

/// `images` with the reference the compose file of the stack names for each service the
/// engine listed by bare image id (`services`: `docker compose config`'s services and
/// images), and the services whose bare id could not be given one (the rollback cannot put
/// their image back by tag). A reference is taken only when it surely names that image's
/// repository: the repository of the digest recorded with it, or of one of the image's
/// registry digests (`repo_digests(image_id)`); a reference pinned by digest needs no tag,
/// and a service with only `build:` runs `<stack>-<service>`, the stack's own name. A
/// service the compose file no longer has keeps its bare id (nothing runs it, nothing to
/// tag).
pub fn with_compose_refs(
    images: &[ServiceImage],
    stack: &str,
    services: &[(String, Option<String>)],
    repo_digests: &dyn Fn(&str) -> Vec<String>,
) -> (Vec<ServiceImage>, Vec<String>) {
    let mut unresolved = Vec::new();
    let out = images
        .iter()
        .map(|i| {
            let mut i = i.clone();
            if !is_bare_id(&i.image) {
                return i;
            }
            let Some((name, image)) = services.iter().find(|(n, _)| *n == i.service) else { return i };
            match image {
                None => i.image = format!("{stack}-{name}"),
                Some(r) if r.contains('@') => i.image = r.clone(),
                Some(r) => {
                    let repo = crate::updates::split_ref(r).0;
                    let known = i.digest.iter().cloned().chain(repo_digests(&i.image_id));
                    if known.into_iter().any(|d| crate::updates::split_ref(&d).0 == repo) {
                        i.image = r.clone();
                    } else {
                        unresolved.push(format!("{} ({r} is not the repository of image {})", i.service, i.image_id));
                    }
                }
            }
            i
        })
        .collect();
    (out, unresolved)
}

/// Does any service of `images` need [`with_compose_refs`]?
pub fn has_bare_ids(images: &[ServiceImage]) -> bool {
    images.iter().any(|i| is_bare_id(&i.image))
}

fn tag_cmd(src: &str, dst: &str) -> Cmd {
    Cmd::new("docker")
        .args(["image", "tag", src, dst])
        .env_clear()
        .timeout(std::time::Duration::from_secs(60))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn listing_and_pruning_plain_folders() {
        let d = tempfile::tempdir().unwrap();
        let l = Layout::of_label("vol1");
        let dir = d.path().join("vol1/docker/.snapshots/app");
        for id in [
            "20261101T100000",
            "20261102T100000",
            "20261103T100000",
            "junk",
        ] {
            std::fs::create_dir_all(dir.join(id)).unwrap();
        }
        std::fs::write(
            dir.join("20261103T100000.json"),
            r#"{"reason":"update","created_s":1,"images":[{"service":"a","image":"x:1","image_id":"sha256:1","digest":null}]}"#,
        )
        .unwrap();
        let v = list(d.path(), &l, "app");
        assert_eq!(
            v.iter().map(|s| s.id.as_str()).collect::<Vec<_>>(),
            ["20261103T100000", "20261102T100000", "20261101T100000"]
        );
        assert_eq!(v[0].reason, "update");
        assert_eq!(v[0].images.len(), 1);
        assert_eq!(v[1].reason, "manual");
        // a pinned snapshot stays and does not count against keep
        let pinned = dir.join("20261101T100000");
        let ids = |v: Vec<StackSnapshot>| v.into_iter().map(|s| s.id).collect::<Vec<_>>();
        assert_eq!(
            ids(prune(d.path(), &l, "app", 1, &|p, _| p == pinned, &|_| {})),
            ["20261102T100000"]
        );
        assert_eq!(list(d.path(), &l, "app").len(), 2);
        // keep 0 still keeps the newest; a deleted snapshot comes back with the images it held
        std::fs::write(
            dir.join("20261101T100000.json"),
            r#"{"reason":"update","created_s":1,"images":[{"service":"a","image":"x:0","image_id":"sha256:0","digest":"x@sha256:d0"}]}"#,
        )
        .unwrap();
        let gone = prune(d.path(), &l, "app", 0, &|_, _| false, &|_| {});
        assert_eq!(gone.iter().map(|s| s.id.as_str()).collect::<Vec<_>>(), ["20261101T100000"]);
        assert_eq!(gone[0].images[0].image_id, "sha256:0");
        assert_eq!(list(d.path(), &l, "app").len(), 1);
        assert!(delete(d.path(), &l, "app", "../x", &|_| {}).is_err());
        assert!(delete(d.path(), &l, "app", "20200101T000000", &|_| {}).is_err());
    }

    #[test]
    fn take_needs_a_subvolume() {
        let d = tempfile::tempdir().unwrap();
        let l = Layout::of_label("vol1");
        std::fs::create_dir_all(d.path().join("vol1/docker/stacks/app")).unwrap();
        let e = take(d.path(), &l, "app", "manual", vec![], 0).unwrap_err();
        assert!(e.contains("not a btrfs subvolume"), "{e}");
        assert!(take(d.path(), &l, "app", "weird", vec![], 0).is_err());
        assert!(!supported(d.path(), &l, "app"));
    }

    #[test]
    fn retag() {
        let imgs = vec![
            ServiceImage {
                service: "a".into(),
                image: "nginx:1.27".into(),
                image_id: "sha256:aa".into(),
                digest: Some("nginx@sha256:d1".into()),
            },
            ServiceImage {
                service: "b".into(),
                image: "redis:7".into(),
                image_id: "sha256:bb".into(),
                digest: Some("redis@sha256:d2".into()),
            },
            ServiceImage {
                service: "c".into(),
                image: "gone:1".into(),
                image_id: "sha256:cc".into(),
                digest: None,
            },
            ServiceImage {
                service: "d".into(),
                image: "nginx:1.27".into(),
                image_id: "sha256:aa".into(),
                digest: None,
            },
        ];
        let cmds: Vec<String> = retag_cmds(&imgs, &|id| id == "sha256:aa")
            .iter()
            .map(|c| c.display())
            .collect();
        assert_eq!(
            cmds,
            [
                "docker image tag sha256:aa nginx:1.27",
                "docker pull --quiet redis@sha256:d2",
                "docker image tag redis@sha256:d2 redis:7",
            ]
        );
    }

    #[test]
    fn digest_references_get_no_tag_and_bare_ids_take_the_compose_reference() {
        let si = |service: &str, image: &str, id: &str, digest: Option<&str>| ServiceImage {
            service: service.into(),
            image: image.into(),
            image_id: id.into(),
            digest: digest.map(str::to_string),
        };
        let imgs = vec![
            // pinned by digest: the restored compose file runs it as it is
            si("pinned", "nginx:1.27@sha256:p1", "sha256:p", Some("nginx@sha256:p1")),
            si("bare-pinned", "nginx@sha256:p2", "sha256:q", Some("nginx@sha256:p2")),
            // the tag moved after the container was made: the engine lists the id
            si("web", "sha256:w", "sha256:w", Some("nginx@sha256:dw")),
            si("built", "sha256:b", "sha256:b", None),
            si("dropped", "sha256:d", "sha256:d", None),
            si("db", "sha256:dd", "sha256:dd", None),
            // known only from the image's registry digests
            si("cache", "sha256:c", "sha256:c", None),
            // the compose file names another repository than the image's, or one it cannot
            // tell: never tagged onto that image
            si("other", "sha256:o", "sha256:o", Some("redis@sha256:do")),
            si("unknown", "sha256:u", "sha256:u", None),
        ];
        assert!(has_bare_ids(&imgs));
        let services = vec![
            ("web".to_string(), Some("docker.io/library/nginx:1.26".to_string())),
            ("built".to_string(), None),
            ("db".to_string(), Some("postgres:16@sha256:z".to_string())),
            ("cache".to_string(), Some("ghcr.io/x/cache:2".to_string())),
            ("other".to_string(), Some("nginx:1.26".to_string())),
            ("unknown".to_string(), Some("app:1".to_string())),
        ];
        let digests = |id: &str| if id == "sha256:c" { vec!["ghcr.io/x/cache@sha256:dc".to_string()] } else { Vec::new() };
        let (imgs, unresolved) = with_compose_refs(&imgs, "app", &services, &digests);
        assert_eq!(
            imgs.iter().map(|i| i.image.as_str()).collect::<Vec<_>>(),
            [
                "nginx:1.27@sha256:p1",
                "nginx@sha256:p2",
                "docker.io/library/nginx:1.26",
                "app-built",
                "sha256:d",
                "postgres:16@sha256:z",
                "ghcr.io/x/cache:2",
                "sha256:o",
                "sha256:u"
            ]
        );
        assert_eq!(unresolved.len(), 2);
        assert!(unresolved[0].starts_with("other ") && unresolved[1].starts_with("unknown "), "{unresolved:?}");
        let cmds: Vec<String> = retag_cmds(&imgs, &|_| true).iter().map(|c| c.display()).collect();
        assert_eq!(
            cmds,
            [
                "docker image tag sha256:w docker.io/library/nginx:1.26",
                "docker image tag sha256:b app-built",
                "docker image tag sha256:c ghcr.io/x/cache:2"
            ]
        );
        assert!(!has_bare_ids(&imgs[..4]));
    }
}
