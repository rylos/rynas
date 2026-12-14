//! The `updates.changelog` task (issue #112): the changes between the installed and the
//! candidate version of a package, from the first source that has them
//! ([`rynas_updates::changelog`] explains the order and why `apt-get changelog` alone is not
//! enough). When none has them the task ends well with a message saying so: a missing
//! changelog is not a failure of the NAS.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use rynas_tasks::{Cmd, CmdOutput, TaskCtx};
use rynas_updates::changelog::{
    DocMember, Selection, doc_member, parse_policy, release_notes, render_release_notes, select_since,
    stanza_size,
};

use super::APT_GET;

const APT_CACHE: &str = "/usr/bin/apt-cache";
const DPKG_DEB: &str = "/usr/bin/dpkg-deb";
const GZIP: &str = "/usr/bin/gzip";
/// rynas' releases, newest first (one page: more than enough between two versions).
const RELEASES_URL: &str = "https://api.github.com/repos/rylos/rynas/releases?per_page=100";
const RELEASES_MAX: usize = 8 << 20;
/// The online changelog: a missing one answers at once, a slow server must not hold the
/// task (and every other update task) for long.
const ONLINE_TIMEOUT: Duration = Duration::from_secs(90);
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(900);
/// A larger candidate (a kernel image is ~100 MB) is not downloaded only for its changelog.
const MAX_DEB: u64 = 256 << 20;
/// A compressed documentation member larger than this is skipped.
const MAX_MEMBER: u64 = 16 << 20;
/// Entries shown at most (an installed version far behind).
const MAX_ENTRIES: usize = 40;

/// Runs `cmd` without copying its output into the log (it is parsed or filtered first); its
/// command line is logged. Killed when the task is cancelled.
async fn quiet(ctx: &TaskCtx, cmd: Cmd) -> Result<CmdOutput, String> {
    ctx.log(&format!("$ {}", cmd.display()));
    cmd.run(Some(ctx.token()), None).await.map_err(|e| e.to_string())
}

/// The last non-empty line of a command's error output.
fn last_line(o: &CmdOutput) -> String {
    let l = o.stderr.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("").trim();
    if l.is_empty() {
        format!("exit code {:?}", o.code)
    } else {
        l.to_string()
    }
}

fn c(program: &str) -> Cmd {
    Cmd::new(program).env_clear().env("LC_ALL", "C")
}

/// Logs a selection of changelog entries read from `source`.
fn show(ctx: &TaskCtx, source: &str, s: &Selection) {
    ctx.log(&format!("\nChanges from {source}:"));
    if s.only_newest {
        ctx.log(
            "No entry is newer than the installed version (the changelog follows the source \
             package's versions): the newest entry is shown.",
        );
    }
    if s.truncated {
        ctx.log(&format!("Only the newest {} entries are shown.", s.shown));
    }
    ctx.log(&format!("\n{}", s.text));
}

pub(super) async fn read(ctx: &TaskCtx, name: &str) -> Result<(), String> {
    let o = quiet(ctx, c(APT_CACHE).args(["policy", "--", name]).timeout(Duration::from_secs(60))).await?;
    if !o.success() {
        return Err(format!("apt-cache policy: {}", last_line(&o)));
    }
    let p = parse_policy(&o.stdout);
    let Some(cand) = p.candidate.clone() else {
        ctx.log(&format!("{name}: apt has no version of it to install, so there is no changelog to show."));
        return Ok(());
    };
    let inst = p.installed.as_deref();
    ctx.log(&format!("{name}: installed {}, available {cand}", inst.unwrap_or("none")));
    let mut why: Vec<String> = Vec::new();

    // 1. rynas' own packages: the GitHub release notes (its apt repository is a flat one on
    //    GitHub's release assets, which cannot hold apt's changelog paths)
    if p.from_rynas_repo() {
        ctx.log(&format!("reading the release notes from {RELEASES_URL}"));
        match github_releases().await.and_then(|j| release_notes(&j, inst, &cand)) {
            Ok(n) if !n.is_empty() => {
                ctx.log(&format!("\nRelease notes from GitHub:\n\n{}", render_release_notes(name, &n)));
                return Ok(());
            }
            Ok(_) => why.push("GitHub has no release notes between these versions".into()),
            Err(e) => why.push(format!("GitHub release notes: {e}")),
        }
    }

    // 2. the origin's changelog server (Debian: metadata.ftp-master.debian.org)
    let pin = format!("{name}={cand}");
    let o = quiet(ctx, Cmd::new(APT_GET).env_clear().env("LC_ALL", "C").args(["changelog", "-q", "--", &pin]).timeout(ONLINE_TIMEOUT)).await?;
    if o.success() {
        match select_since(&o.stdout, inst, MAX_ENTRIES) {
            Some(s) => {
                show(ctx, "the changelog server", &s);
                return Ok(());
            }
            None => why.push("apt-get changelog: the answer has no changelog entry".into()),
        }
    } else {
        let w = format!("apt-get changelog: {}", last_line(&o));
        ctx.log(&format!("not available online ({w}): reading the package instead"));
        why.push(w);
    }
    if ctx.is_cancelled() {
        return Err("cancelled".into());
    }

    // 3. the changelog inside the candidate package
    match from_deb(ctx, name, &pin, inst).await {
        Ok(true) => return Ok(()),
        Ok(false) => {}
        Err(e) => why.push(e),
    }
    if ctx.is_cancelled() {
        return Err("cancelled".into());
    }

    ctx.log(&format!("\nNo changelog is available for {name} {cand}."));
    for w in &why {
        ctx.log(&format!("  - {w}"));
    }
    Ok(())
}

/// The documentation members of a package found by [`read_docs`].
#[derive(Default)]
struct Docs {
    debian: Option<Vec<u8>>,
    native: Option<Vec<u8>>,
    news: Option<Vec<u8>>,
    /// `/usr/share/doc/<pkg>` is a symlink to this folder (another package's).
    link: Option<String>,
}

/// Downloads the candidate `.deb` into a private temporary folder and shows the entries of
/// its changelog (and NEWS.Debian) newer than the installed version. `Ok(false)`: the
/// package carries none (the reason is logged); `Err`: why it could not be read.
async fn from_deb(ctx: &TaskCtx, name: &str, pin: &str, inst: Option<&str>) -> Result<bool, String> {
    let o = quiet(ctx, c(APT_CACHE).args(["show", "--no-all-versions", "--", pin]).timeout(Duration::from_secs(60))).await?;
    if let Some(size) = o.success().then(|| stanza_size(&o.stdout)).flatten()
        && size > MAX_DEB
    {
        return Err(format!("the package is {} MB, too large to download only for its changelog", size >> 20));
    }
    let dir = tempfile::Builder::new()
        .prefix("rynas-changelog-")
        .tempdir()
        .map_err(|e| format!("temporary folder: {e}"))?;
    // apt downloads as _apt when it can write there, as root with a warning otherwise
    if let Ok(Some(apt)) = nix::unistd::User::from_name("_apt") {
        let _ = std::os::unix::fs::chown(dir.path(), Some(apt.uid.as_raw()), None);
    }
    let dl = Cmd::new("/bin/sh")
        .env_clear()
        .env("LC_ALL", "C")
        .args(["-c", "cd \"$1\" && exec /usr/bin/apt-get -q download -- \"$2\"", "sh"])
        .arg(dir.path())
        .arg(pin)
        .timeout(DOWNLOAD_TIMEOUT);
    let o = quiet(ctx, dl).await?;
    if !o.success() {
        return Err(format!("apt-get download: {}", last_line(&o)));
    }
    let deb = std::fs::read_dir(dir.path())
        .map_err(|e| e.to_string())?
        .filter_map(Result::ok)
        .map(|e| e.path())
        .find(|p| p.extension().is_some_and(|x| x == "deb"))
        .ok_or("apt-get download: no package was downloaded")?;
    ctx.log(&format!("reading /usr/share/doc/{name} in {}", deb.file_name().unwrap_or_default().to_string_lossy()));
    let (deb2, pkg) = (deb.clone(), name.to_string());
    let docs = tokio::task::spawn_blocking(move || read_docs(&deb2, &pkg))
        .await
        .map_err(|e| e.to_string())??;
    drop(dir);

    let changelog = match docs.debian.or(docs.native) {
        Some(gz) => gunzip(gz).await?,
        None => {
            match docs.link {
                Some(l) => ctx.log(&format!(
                    "\n{name} keeps its documentation in /usr/share/doc/{l}: its changes are in the changelog of the package that owns that folder."
                )),
                None => ctx.log(&format!("\nThe package {pin} carries no changelog.")),
            }
            return Ok(true);
        }
    };
    let Some(sel) = select_since(&changelog, inst, MAX_ENTRIES) else {
        return Err("the package's changelog has no entry".into());
    };
    show(ctx, "the package's changelog", &sel);
    if let Some(gz) = docs.news
        && let Some(news) = select_since(&gunzip(gz).await?, inst, MAX_ENTRIES).filter(|s| !s.only_newest)
    {
        show(ctx, "the package's NEWS.Debian", &news);
    }
    Ok(true)
}

/// The documentation members of package `pkg` in the `.deb` at `deb`
/// (`dpkg-deb --fsys-tarfile`, streamed: nothing else is unpacked).
fn read_docs(deb: &Path, pkg: &str) -> Result<Docs, String> {
    let mut child = std::process::Command::new(DPKG_DEB)
        .arg("--fsys-tarfile")
        .arg(deb)
        .env_clear()
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("dpkg-deb: {e}"))?;
    let out = child.stdout.take().ok_or("dpkg-deb: no output")?;
    let r = docs_of(out, pkg);
    let _ = child.kill();
    let _ = child.wait();
    r
}

/// [`read_docs`] on a data archive (a tar stream).
fn docs_of(tar: impl Read, pkg: &str) -> Result<Docs, String> {
    let mut docs = Docs::default();
    let mut ar = tar::Archive::new(tar);
    for e in ar.entries().map_err(|e| format!("package archive: {e}"))? {
        let mut e = e.map_err(|e| format!("package archive: {e}"))?;
        let path = String::from_utf8_lossy(&e.path_bytes()).into_owned();
        let Some(kind) = doc_member(&path, pkg) else {
            continue;
        };
        if kind == DocMember::DocDir {
            if e.header().entry_type().is_symlink() {
                docs.link = e
                    .link_name()
                    .ok()
                    .flatten()
                    .map(|l| PathBuf::from(l.as_ref()))
                    .and_then(|l| l.file_name().map(|n| n.to_string_lossy().into_owned()));
            }
            continue;
        }
        if !e.header().entry_type().is_file() || e.size() > MAX_MEMBER {
            continue;
        }
        let mut b = Vec::new();
        e.read_to_end(&mut b).map_err(|e| format!("package archive: {e}"))?;
        let slot = match kind {
            DocMember::DebianChangelog => &mut docs.debian,
            DocMember::Changelog => &mut docs.native,
            DocMember::News => &mut docs.news,
            DocMember::DocDir => continue,
        };
        *slot = Some(b);
    }
    Ok(docs)
}

async fn gunzip(gz: Vec<u8>) -> Result<String, String> {
    let o = c(GZIP)
        .args(["-dc"])
        .stdin(gz)
        .timeout(Duration::from_secs(60))
        .run(None, None)
        .await
        .map_err(|e| format!("gzip: {e}"))?;
    if !o.success() {
        return Err(format!("gzip: {}", last_line(&o)));
    }
    Ok(o.stdout)
}

/// rynas' releases as GitHub lists them.
async fn github_releases() -> Result<String, String> {
    let client = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(30))
        .https_only(true)
        .user_agent(concat!("rynas/", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|e| e.to_string())?;
    let mut resp = client
        .get(RELEASES_URL)
        .header("Accept", "application/vnd.github+json")
        .send()
        .await
        .map_err(|e| e.to_string())?;
    if !resp.status().is_success() {
        return Err(format!("HTTP {}", resp.status().as_u16()));
    }
    let mut body = Vec::new();
    while let Some(chunk) = resp.chunk().await.map_err(|e| e.to_string())? {
        if body.len() + chunk.len() > RELEASES_MAX {
            return Err(format!("larger than {RELEASES_MAX} bytes"));
        }
        body.extend_from_slice(&chunk);
    }
    String::from_utf8(body).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A tar member: its path, a file's content, a symlink's target (neither: a folder).
    type Member<'a> = (&'a str, Option<&'a [u8]>, Option<&'a str>);

    fn archive(entries: &[Member]) -> Vec<u8> {
        let mut b = tar::Builder::new(Vec::new());
        for (path, data, link) in entries {
            let mut h = tar::Header::new_gnu();
            h.set_mode(0o644);
            match (data, link) {
                (Some(d), _) => {
                    h.set_entry_type(tar::EntryType::Regular);
                    h.set_size(d.len() as u64);
                    b.append_data(&mut h, path, *d).unwrap();
                }
                (None, Some(l)) => {
                    h.set_entry_type(tar::EntryType::Symlink);
                    h.set_size(0);
                    b.append_link(&mut h, path, l).unwrap();
                }
                (None, None) => {
                    h.set_entry_type(tar::EntryType::Directory);
                    h.set_size(0);
                    b.append_data(&mut h, path, &[][..]).unwrap();
                }
            }
        }
        b.into_inner().unwrap()
    }

    #[test]
    fn the_documentation_members_of_the_package() {
        let t = archive(&[
            ("./usr/share/doc/libc6/", None, None),
            ("./usr/share/doc/libc6/changelog.Debian.gz", Some(b"debian"), None),
            ("./usr/share/doc/libc6/changelog.gz", Some(b"upstream"), None),
            ("./usr/share/doc/libc6/NEWS.Debian.gz", Some(b"news"), None),
            ("./usr/share/doc/libc6-dev/changelog.Debian.gz", Some(b"other"), None),
            ("./usr/lib/libc.so.6", Some(b"elf"), None),
        ]);
        let d = docs_of(&t[..], "libc6").unwrap();
        assert_eq!(d.debian.as_deref(), Some(&b"debian"[..]));
        assert_eq!(d.native.as_deref(), Some(&b"upstream"[..]));
        assert_eq!(d.news.as_deref(), Some(&b"news"[..]));
        assert_eq!(d.link, None);

        let t = archive(&[("./usr/share/doc/libc-dev-bin", None, Some("libc6"))]);
        let d = docs_of(&t[..], "libc-dev-bin").unwrap();
        assert!(d.debian.is_none() && d.native.is_none());
        assert_eq!(d.link.as_deref(), Some("libc6"));
    }

    /// The whole task against the real apt of a Debian system (a container) and the network:
    /// `RYNAS_CHANGELOG_PKGS="libc6 rynas" cargo test -p rynasd --lib real_apt -- --ignored --nocapture`.
    #[tokio::test]
    #[ignore = "needs apt, root and the network"]
    async fn real_apt() {
        let dir = tempfile::tempdir().unwrap();
        let tasks = rynas_tasks::TaskManager::new(dir.path().join("tasks"), "nas", rynas_tasks::TaskConfig::default()).unwrap();
        let pkgs = std::env::var("RYNAS_CHANGELOG_PKGS").unwrap_or_else(|_| "base-files".into());
        for pkg in pkgs.split_whitespace() {
            let p = pkg.to_string();
            let id = tasks.spawn("updates.changelog", "admin", move |ctx| async move { read(&ctx, &p).await }).unwrap();
            let info = tasks.wait(&id).await.unwrap();
            let log = tasks.read_log(&id, 0, 1 << 20).unwrap().text;
            println!("===== {pkg}: {:?}\n{log}", info.status);
        }
    }
}
