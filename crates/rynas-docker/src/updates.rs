//! Image references and the update check: the local image's registry digest against the
//! registry's digest of the same tag, read from the distribution endpoint without pulling.

use std::collections::{BTreeMap, BTreeSet};

use rynas_api_types::docker::{ImageSummary, ImageUpdate};

/// `(repository, tag)` of a reference; digests (`@sha256:…`) give `None` as the tag. The
/// repository is normalized (`nginx` → `docker.io/library/nginx`).
pub fn split_ref(image: &str) -> (String, Option<String>) {
    let (name, digest) = match image.split_once('@') {
        Some((n, _)) => (n, true),
        None => (image, false),
    };
    // a tag is after the last ':' that comes after the last '/' (a registry port is not)
    let slash = name.rfind('/').map(|i| i + 1).unwrap_or(0);
    let (repo, tag) = match name[slash..].rfind(':') {
        Some(i) => (&name[..slash + i], Some(name[slash + i + 1..].to_string())),
        None => (name, None),
    };
    let tag = if digest {
        None
    } else {
        Some(tag.unwrap_or_else(|| "latest".into()))
    };
    (normalize_repo(repo), tag)
}

/// `nginx` → `docker.io/library/nginx`, `user/app` → `docker.io/user/app`,
/// `ghcr.io/a/b` unchanged.
pub fn normalize_repo(repo: &str) -> String {
    let first = repo.split('/').next().unwrap_or("");
    let has_registry =
        repo.contains('/') && (first.contains('.') || first.contains(':') || first == "localhost");
    if has_registry {
        repo.to_string()
    } else if repo.contains('/') {
        format!("docker.io/{repo}")
    } else {
        format!("docker.io/library/{repo}")
    }
}

/// The registry digests (`sha256:…`) of the local image for `image`'s repository, from the
/// image's `RepoDigests` (`nginx@sha256:…`). There can be several: an index published again
/// (another platform rebuilt) leads to the same image here, which then keeps both.
pub fn local_digests(image: &str, repo_digests: &[String]) -> Vec<String> {
    let (repo, _) = split_ref(image);
    repo_digests
        .iter()
        .filter_map(|d| {
            let (r, dg) = d.split_once('@')?;
            (normalize_repo(r) == repo).then(|| dg.to_string())
        })
        .collect()
}

/// One of [`local_digests`]: any of them names the image.
pub fn local_digest(image: &str, repo_digests: &[String]) -> Option<String> {
    local_digests(image, repo_digests).into_iter().next()
}

/// A random number in `0..max` (0 when `max` is 0 or the random source fails): the spread of
/// registry requests and scheduled runs.
pub fn random_below(max: u64) -> u64 {
    if max == 0 {
        return 0;
    }
    let mut b = [0u8; 8];
    if getrandom::fill(&mut b).is_err() {
        return 0;
    }
    u64::from_le_bytes(b) % max
}

/// A reference worth checking: a tag (not a digest, not an image id).
pub fn checkable(image: &str) -> bool {
    !image.is_empty() && !image.starts_with("sha256:") && split_ref(image).1.is_some()
}

/// One container that runs an image, and the registry digests of the image it runs.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ImageUse {
    pub container: String,
    pub stack: Option<String>,
    pub digests: Vec<String>,
}

/// One image in use, before the registry is asked.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct InUse {
    pub image: String,
    /// Two containers of one reference can run different versions: only one was recreated
    /// after a pull.
    pub uses: Vec<ImageUse>,
}

/// The images containers use, grouped by reference: `(image ref, image repo digests,
/// stack, container name)` per container.
pub fn in_use<'a>(
    rows: impl IntoIterator<Item = (&'a str, &'a [String], Option<&'a str>, &'a str)>,
) -> Vec<InUse> {
    let mut m: BTreeMap<String, InUse> = BTreeMap::new();
    for (image, digests, stack, name) in rows {
        if !checkable(image) {
            continue;
        }
        let e = m.entry(image.to_string()).or_insert_with(|| InUse {
            image: image.to_string(),
            ..Default::default()
        });
        e.uses.push(ImageUse {
            container: name.to_string(),
            stack: stack.map(str::to_string),
            digests: local_digests(image, digests),
        });
    }
    m.into_values().collect()
}

/// The report line of one image once the registry answered (`remote`: its digest, or why
/// it failed). With an update, its stacks and containers are the ones still on the older
/// version.
pub fn compare(u: InUse, remote: Result<String, String>) -> ImageUpdate {
    let (remote_digest, error) = match remote {
        Ok(d) => (Some(d), None),
        Err(e) => (None, Some(e)),
    };
    // an image without a registry digest (built here) cannot be compared
    let outdated: Vec<&ImageUse> = u
        .uses
        .iter()
        .filter(|x| !x.digests.is_empty() && remote_digest.as_ref().is_some_and(|r| !x.digests.contains(r)))
        .collect();
    let update_available = !outdated.is_empty();
    let listed = if update_available { outdated } else { u.uses.iter().collect() };
    let local_digest = listed.iter().find_map(|x| {
        let same = remote_digest.as_ref().filter(|r| x.digests.contains(r));
        same.or(x.digests.first()).cloned()
    });
    let stacks: BTreeSet<String> = listed.iter().filter_map(|x| x.stack.clone()).collect();
    let containers: BTreeSet<String> = listed.iter().map(|x| x.container.clone()).collect();
    ImageUpdate {
        image: u.image.clone(),
        local_digest,
        update_available,
        error,
        stacks: stacks.into_iter().collect(),
        containers: containers.into_iter().collect(),
        remote_digest,
    }
}

/// The lines of the last check against what runs now (`used`), with the registry digests it
/// found: an image updated, rolled back or no longer used since then shows it at once, not
/// at the next check.
pub fn refresh(lines: &[ImageUpdate], used: Vec<InUse>) -> Vec<ImageUpdate> {
    let mut used: BTreeMap<String, InUse> = used.into_iter().map(|u| (u.image.clone(), u)).collect();
    lines
        .iter()
        .filter_map(|l| {
            let remote = l.remote_digest.clone().ok_or_else(|| l.error.clone().unwrap_or_default());
            Some(compare(used.remove(&l.image)?, remote))
        })
        .collect()
}

/// A reference in a form that compares: `<repo>:<tag>` (the tag `latest` when none) or
/// `<repo>@<digest>`, the repository normalized (`nginx` → `docker.io/library/nginx:latest`).
pub fn ref_key(image: &str) -> String {
    match split_ref(image) {
        (repo, Some(tag)) => format!("{repo}:{tag}"),
        (repo, None) => format!("{repo}@{}", image.split_once('@').map_or("", |(_, d)| d)),
    }
}

/// The local images nothing needs: no container (running or stopped) runs them (`used`:
/// image ids), no stack snapshot (a rollback point) recorded them (`kept`: image ids), no
/// stack's compose model names them (`refs`: a stack taken down has no containers), and the
/// engine does not count them as used.
pub fn removable_images(
    images: &[ImageSummary],
    used: &BTreeSet<String>,
    kept: &BTreeSet<String>,
    refs: &[String],
) -> Vec<ImageSummary> {
    let wanted: BTreeSet<String> = refs.iter().map(|r| ref_key(r)).collect();
    images
        .iter()
        .filter(|i| i.containers <= 0 && !used.contains(&i.id) && !kept.contains(&i.id))
        .filter(|i| !i.tags.iter().chain(i.digests.iter()).any(|r| wanted.contains(&ref_key(r))))
        .cloned()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refs() {
        assert_eq!(
            split_ref("nginx"),
            ("docker.io/library/nginx".into(), Some("latest".into()))
        );
        assert_eq!(
            split_ref("nginx:1.27"),
            ("docker.io/library/nginx".into(), Some("1.27".into()))
        );
        assert_eq!(
            split_ref("user/app:2"),
            ("docker.io/user/app".into(), Some("2".into()))
        );
        assert_eq!(
            split_ref("registry.local:5000/team/app"),
            ("registry.local:5000/team/app".into(), Some("latest".into()))
        );
        assert_eq!(
            split_ref("ghcr.io/a/b@sha256:abc"),
            ("ghcr.io/a/b".into(), None)
        );
        assert!(checkable("postgres:16") && !checkable("sha256:abcd") && !checkable("x@sha256:1"));
    }

    #[test]
    fn digests() {
        let d = vec![
            "nginx@sha256:old".to_string(),
            "other/x@sha256:zz".to_string(),
        ];
        assert_eq!(
            local_digest("docker.io/library/nginx:1.27", &d).as_deref(),
            Some("sha256:old")
        );
        assert_eq!(local_digest("redis", &d), None);
        let rows = vec![
            ("nginx:1.27", d.as_slice(), Some("web"), "web-nginx-1"),
            ("nginx:1.27", d.as_slice(), Some("blog"), "blog-nginx-1"),
            ("sha256:123", d.as_slice(), None, "x"),
        ];
        let u = in_use(rows);
        assert_eq!(u.len(), 1);
        assert_eq!(u[0].uses.len(), 2);
        let r = compare(u[0].clone(), Ok("sha256:new".into()));
        assert!(r.update_available);
        assert_eq!(r.stacks, ["blog", "web"]);
        let r = compare(u[0].clone(), Ok("sha256:old".into()));
        assert!(!r.update_available);
        assert_eq!(r.stacks, ["blog", "web"]);
        let r = compare(u[0].clone(), Err("unauthorized".into()));
        assert!(!r.update_available && r.error.is_some());
    }

    /// An index published again for another platform leads to the same local image, which
    /// keeps both digests: that is no update.
    #[test]
    fn an_image_with_two_digests_is_up_to_date_with_either() {
        let d = ["nginx@sha256:first".to_string(), "nginx@sha256:again".to_string()];
        assert_eq!(local_digests("nginx:1.27", &d), ["sha256:first", "sha256:again"]);
        let u = in_use([("nginx:1.27", d.as_slice(), Some("web"), "web-nginx-1")]);
        for (remote, update) in [("sha256:first", false), ("sha256:again", false), ("sha256:new", true)] {
            let r = compare(u[0].clone(), Ok(remote.into()));
            assert_eq!(r.update_available, update, "{remote}");
            assert_eq!(r.local_digest.as_deref() == Some(remote), !update, "{remote}");
        }
    }

    /// One image shared by two stacks, one of them updated since: the other still has the
    /// update, whichever container the engine lists first; and the last check's lines follow.
    #[test]
    fn an_update_concerns_the_containers_still_on_the_old_version() {
        let (old, new) = (["pg@sha256:old".to_string()], ["pg@sha256:new".to_string()]);
        let (a, b) = (("pg:16", old.as_slice(), Some("a"), "a-db-1"), ("pg:16", new.as_slice(), Some("b"), "b-db-1"));
        for rows in [[a, b], [b, a]] {
            let r = compare(in_use(rows).remove(0), Ok("sha256:new".into()));
            assert!(r.update_available);
            assert_eq!((r.stacks, r.containers), (vec!["a".to_string()], vec!["a-db-1".to_string()]));
        }
        let before = vec![compare(in_use([a]).remove(0), Ok("sha256:new".into()))];
        assert!(before[0].update_available);
        // recreated on the new image
        let now = refresh(&before, in_use([("pg:16", new.as_slice(), Some("a"), "a-db-1")]));
        assert!(!now[0].update_available && now[0].remote_digest.as_deref() == Some("sha256:new"));
        // rolled back again, then removed
        assert_eq!(refresh(&now, in_use([a])), before);
        assert!(refresh(&now, Vec::new()).is_empty());
        // a failed check stays one
        let failed = vec![compare(in_use([a]).remove(0), Err("no answer".into()))];
        assert_eq!(refresh(&failed, in_use([a])), failed);
    }

    #[test]
    fn removable_images_keep_what_is_needed() {
        let img = |id: &str, tags: &[&str], digests: &[&str], containers: i64| ImageSummary {
            id: id.into(),
            tags: tags.iter().map(|s| s.to_string()).collect(),
            digests: digests.iter().map(|s| s.to_string()).collect(),
            size_bytes: 1,
            created_s: 0,
            containers,
            dangling: tags.is_empty(),
        };
        let images = vec![
            img("a", &["nginx:1.27"], &[], 0),                       // named by a stack that is down
            img("b", &[], &["bpatrik/pigallery2@sha256:old"], 0),    // an old version: removable
            img("c", &[], &["ghcr.io/x/ha@sha256:prev"], 0),         // a rollback point holds it
            img("d", &["redis:7"], &[], 0),                          // a stopped container runs it
            img("e", &["jellyfin/jellyfin:latest"], &[], 1),         // the engine counts it used
            img("f", &["busybox:latest"], &[], 0),                   // nothing needs it
            img("g", &[], &["docker.io/library/app@sha256:pin"], 0), // a stack pins this digest
            img("h", &["docker.io/library/caddy:latest"], &[], 0),   // named as `caddy`
        ];
        let used: BTreeSet<String> = ["d".to_string()].into();
        let kept: BTreeSet<String> = ["c".to_string()].into();
        let refs = vec!["docker.io/library/nginx:1.27".to_string(), "app@sha256:pin".into(), "caddy".into()];
        let ids: Vec<String> = removable_images(&images, &used, &kept, &refs).into_iter().map(|i| i.id).collect();
        assert_eq!(ids, ["b", "f"]);
        assert_eq!(ref_key("nginx"), "docker.io/library/nginx:latest");
        assert_eq!(ref_key("nginx:1.2@sha256:x"), "docker.io/library/nginx@sha256:x");
        assert_eq!(ref_key("localhost:5000/a/b:2"), "localhost:5000/a/b:2");
    }
}
