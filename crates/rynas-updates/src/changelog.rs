//! Package changelogs for System > Updates (`updates.changelog`, issue #112): the pure half.
//!
//! `apt-get changelog` alone fails (exit 100) for most updates: Debian's changelog server
//! (`metadata.ftp-master.debian.org`) has no entry for debian-security uploads nor for a
//! point release until it is published, and a third-party repository (rynas' own, Docker's,
//! synodeb's) usually publishes no `Changelogs:` URI at all. rynasd therefore tries, in order
//! (as apt-listchanges and Ubuntu's update-manager do, reading the changelog shipped in the
//! package when the online one is missing):
//!
//! 1. for rynas' own packages, the GitHub release notes between the installed and the
//!    candidate version ([`release_notes`]);
//! 2. `apt-get changelog <pkg>=<candidate>`;
//! 3. the candidate `.deb` (`apt-get download`): `/usr/share/doc/<pkg>/changelog.Debian.gz`
//!    (or `changelog.gz` for a native package) and `NEWS.Debian.gz` ([`doc_member`]).
//!
//! Only the entries newer than the installed version are shown ([`select_since`]).

use std::cmp::Ordering;

use crate::kernel_policy::compare_versions;

/// The releases of rynas' own apt repository (`packaging/apt/rynas.sources`).
pub const RYNAS_REPO_URI: &str = "://github.com/rylos/rynas/releases/download";

/// What `LC_ALL=C apt-cache policy <pkg>` says about one package.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Policy {
    pub installed: Option<String>,
    pub candidate: Option<String>,
    /// The sources of the candidate version (`500 https://… apt/ Packages`, without the
    /// priority).
    pub candidate_sources: Vec<String>,
}

impl Policy {
    /// The candidate comes from rynas' own apt repository.
    pub fn from_rynas_repo(&self) -> bool {
        self.candidate_sources.iter().any(|s| s.contains(RYNAS_REPO_URI))
    }
}

/// Parses `LC_ALL=C apt-cache policy <pkg>` (the first package only).
pub fn parse_policy(text: &str) -> Policy {
    let field = |name: &str| {
        text.lines()
            .find_map(|l| l.trim().strip_prefix(name))
            .map(str::trim)
            .filter(|v| *v != "(none)" && !v.is_empty())
            .map(str::to_string)
    };
    let mut p = Policy {
        installed: field("Installed:"),
        candidate: field("Candidate:"),
        candidate_sources: Vec::new(),
    };
    let Some(cand) = p.candidate.clone() else {
        return p;
    };
    let mut in_table = false;
    let mut in_candidate = false;
    for l in text.lines() {
        let t = l.trim();
        if t == "Version table:" {
            in_table = true;
            continue;
        }
        if !in_table {
            continue;
        }
        // a second package's block
        if !l.starts_with(' ') && !t.is_empty() {
            break;
        }
        let t = t.strip_prefix("***").map(str::trim).unwrap_or(t);
        let words: Vec<&str> = t.split_whitespace().collect();
        let numeric = |w: &str| !w.is_empty() && w.bytes().all(|b| b.is_ascii_digit() || b == b'-');
        match words.as_slice() {
            // "<version> <priority>"
            [v, prio] if numeric(prio) => in_candidate = *v == cand,
            // "<priority> <source…>"
            [prio, rest @ ..] if in_candidate && numeric(prio) && !rest.is_empty() => {
                p.candidate_sources.push(rest.join(" "));
            }
            _ => {}
        }
    }
    p
}

/// The `Size:` of an `apt-cache show <pkg>=<version>` stanza.
pub fn stanza_size(stanza: &str) -> Option<u64> {
    stanza.lines().find_map(|l| l.strip_prefix("Size:")).and_then(|v| v.trim().parse().ok())
}

/// One entry of a Debian changelog (or NEWS.Debian): its header's version and its whole
/// text, header and trailer line included.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry<'a> {
    pub version: &'a str,
    pub text: &'a str,
}

/// The version of a changelog header line (`pkg (1.2-3) trixie; urgency=medium`).
fn header_version(line: &str) -> Option<&str> {
    if line.starts_with(char::is_whitespace) {
        return None;
    }
    let (name, rest) = line.split_once(" (")?;
    if name.is_empty()
        || !name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'+' | b'-' | b'.'))
    {
        return None;
    }
    let (version, after) = rest.split_once(')')?;
    (!version.is_empty() && !version.contains(char::is_whitespace) && after.contains(';'))
        .then_some(version)
}

/// The entries of a Debian changelog, newest first as written (anything before the first
/// header, such as apt's `Get:` lines, is left out).
pub fn entries(text: &str) -> Vec<Entry<'_>> {
    let mut starts: Vec<(usize, &str)> = Vec::new();
    let mut pos = 0;
    for line in text.split_inclusive('\n') {
        if let Some(v) = header_version(line.trim_end_matches(['\n', '\r'])) {
            starts.push((pos, v));
        }
        pos += line.len();
    }
    starts
        .iter()
        .enumerate()
        .map(|(i, &(start, version))| {
            let end = starts.get(i + 1).map_or(text.len(), |&(s, _)| s);
            Entry {
                version,
                text: text[start..end].trim_end(),
            }
        })
        .collect()
}

/// The entries chosen for the dialog.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Selection {
    /// The entries, separated by a blank line.
    pub text: String,
    /// How many entries are shown.
    pub shown: usize,
    /// More entries newer than the installed version were left out ([`select_since`]'s
    /// limit).
    pub truncated: bool,
    /// No entry is newer than the installed version (the changelog's versions follow the
    /// source package, not the binary): the newest one is shown instead.
    pub only_newest: bool,
}

/// The entries newer than `installed` (all of them when nothing is installed), at most
/// `max`; `None` when the text has no entry at all. Like apt-listchanges, reading stops at
/// the first entry not newer than the installed version.
pub fn select_since(text: &str, installed: Option<&str>, max: usize) -> Option<Selection> {
    let all = entries(text);
    let first = all.first()?.clone();
    let newer: Vec<&Entry> = match installed {
        Some(inst) => all
            .iter()
            .take_while(|e| compare_versions(e.version, inst) == Ordering::Greater)
            .collect(),
        None => all.iter().collect(),
    };
    let (chosen, only_newest): (Vec<&Entry>, bool) = if newer.is_empty() {
        (vec![&first], true)
    } else {
        (newer.iter().copied().take(max.max(1)).collect(), false)
    };
    Some(Selection {
        text: chosen.iter().map(|e| e.text).collect::<Vec<_>>().join("\n\n"),
        shown: chosen.len(),
        truncated: !only_newest && newer.len() > chosen.len(),
        only_newest,
    })
}

/// What a member of a package's data archive is, for its documentation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DocMember {
    /// `changelog.Debian.gz`.
    DebianChangelog,
    /// `changelog.gz`: a native package's changelog (a non-native package's is the upstream
    /// one, not used).
    Changelog,
    /// `NEWS.Debian.gz`.
    News,
    /// `/usr/share/doc/<pkg>` itself (a symlink to another package's folder).
    DocDir,
}

/// The kind of `path` (as `dpkg-deb --fsys-tarfile` lists it, `./usr/share/doc/…`) for
/// package `pkg`.
pub fn doc_member(path: &str, pkg: &str) -> Option<DocMember> {
    let rest = path.strip_prefix("./").unwrap_or(path).strip_prefix("usr/share/doc/")?;
    let rest = rest.strip_prefix(pkg)?;
    match rest.trim_end_matches('/') {
        "" => Some(DocMember::DocDir),
        "/changelog.Debian.gz" => Some(DocMember::DebianChangelog),
        "/changelog.gz" => Some(DocMember::Changelog),
        "/NEWS.Debian.gz" => Some(DocMember::News),
        _ => None,
    }
}

/// A Debian version without its epoch and revision: rynas' `0.9.80-1` is release `v0.9.80`.
pub fn upstream(version: &str) -> &str {
    let v = match version.split_once(':') {
        Some((e, r)) if !e.is_empty() && e.bytes().all(|b| b.is_ascii_digit()) => r,
        _ => version,
    };
    v.rsplit_once('-').map_or(v, |(u, _)| u)
}

/// A GitHub release chosen by [`release_notes`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseNote {
    pub tag: String,
    pub name: String,
    /// `YYYY-MM-DD`, empty when unknown.
    pub date: String,
    pub body: String,
}

#[derive(serde::Deserialize)]
struct GhRelease {
    tag_name: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
    #[serde(default)]
    published_at: Option<String>,
}

/// The releases `vX.Y.Z` of a GitHub `GET /repos/…/releases` answer newer than `installed`
/// and up to `candidate` (Debian versions; only the candidate's when nothing is installed),
/// newest first. Drafts and pre-releases are left out.
pub fn release_notes(json: &str, installed: Option<&str>, candidate: &str) -> Result<Vec<ReleaseNote>, String> {
    let list: Vec<GhRelease> = serde_json::from_str(json).map_err(|e| format!("unexpected answer: {e}"))?;
    let cand = upstream(candidate);
    let inst = installed.map(upstream);
    let mut out: Vec<(String, ReleaseNote)> = list
        .into_iter()
        .filter(|r| !r.draft && !r.prerelease)
        .filter_map(|r| {
            let v = r.tag_name.strip_prefix('v')?.to_string();
            let parts: Vec<&str> = v.split('.').collect();
            if parts.len() != 3 || parts.iter().any(|p| p.is_empty() || !p.bytes().all(|b| b.is_ascii_digit())) {
                return None;
            }
            let wanted = compare_versions(&v, cand) != Ordering::Greater
                && match inst {
                    Some(i) => compare_versions(&v, i) == Ordering::Greater,
                    None => compare_versions(&v, cand) == Ordering::Equal,
                };
            wanted.then(|| {
                let date = r.published_at.as_deref().and_then(|d| d.get(..10)).unwrap_or("").to_string();
                let note = ReleaseNote {
                    name: r.name.filter(|n| !n.trim().is_empty()).unwrap_or_else(|| r.tag_name.clone()),
                    tag: r.tag_name,
                    date,
                    body: r.body.unwrap_or_default().replace("\r\n", "\n").trim().to_string(),
                };
                (v, note)
            })
        })
        .collect();
    out.sort_by(|a, b| compare_versions(&b.0, &a.0));
    Ok(out.into_iter().map(|(_, n)| n).collect())
}

/// [`release_notes`] as the task log shows them.
pub fn render_release_notes(pkg: &str, notes: &[ReleaseNote]) -> String {
    notes
        .iter()
        .map(|n| {
            let version = n.tag.trim_start_matches('v');
            let title = if n.name == n.tag {
                format!("{pkg} {}", n.tag)
            } else if n.name.contains(version) {
                // "rynas 0.9.80", "0.9.80"
                if n.name.starts_with(pkg) { n.name.clone() } else { format!("{pkg} {}", n.name) }
            } else {
                format!("{pkg} {} ({})", n.name, n.tag)
            };
            let date = if n.date.is_empty() { String::new() } else { format!(", {}", n.date) };
            let body = if n.body.is_empty() { "  (no release notes)".to_string() } else { n.body.clone() };
            format!("{title}{date}\n\n{body}")
        })
        .collect::<Vec<_>>()
        .join("\n\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    const POLICY: &str = "rynas:
  Installed: 0.9.79-1
  Candidate: 0.9.80-1
  Version table:
     0.9.80-1 500
        500 https://github.com/rylos/rynas/releases/download apt/ Packages
 *** 0.9.79-1 500
        500 https://github.com/rylos/rynas/releases/download apt/ Packages
        100 /var/lib/dpkg/status
";

    #[test]
    fn policy() {
        let p = parse_policy(POLICY);
        assert_eq!(p.installed.as_deref(), Some("0.9.79-1"));
        assert_eq!(p.candidate.as_deref(), Some("0.9.80-1"));
        assert_eq!(p.candidate_sources, vec!["https://github.com/rylos/rynas/releases/download apt/ Packages"]);
        assert!(p.from_rynas_repo());

        let deb = parse_policy(
            "libc6:
  Installed: 2.41-12+deb13u4
  Candidate: 2.41-12+deb13u6
  Version table:
     2.41-12+deb13u6 500
        500 http://deb.debian.org/debian-security trixie-security/main amd64 Packages
 *** 2.41-12+deb13u4 100
        100 /var/lib/dpkg/status
",
        );
        assert_eq!(deb.candidate_sources.len(), 1);
        assert!(!deb.from_rynas_repo());

        // an epoch, nothing installed, the candidate also in the status file
        let p = parse_policy(
            "passwd:
  Installed: (none)
  Candidate: 1:4.17.4-2+deb13u1
  Version table:
     1:4.17.4-2+deb13u1 500
        500 http://deb.debian.org/debian trixie/main amd64 Packages
        500 http://deb.debian.org/debian-security trixie-security/main amd64 Packages
",
        );
        assert_eq!(p.installed, None);
        assert_eq!(p.candidate_sources.len(), 2);

        let none = parse_policy("foo:\n  Installed: (none)\n  Candidate: (none)\n  Version table:\n");
        assert_eq!(none, Policy::default());
    }

    #[test]
    fn size() {
        assert_eq!(stanza_size("Package: rynas\nSize: 36010768\nSHA256: x\n"), Some(36010768));
        assert_eq!(stanza_size("Package: rynas\n"), None);
    }

    const CHANGELOG: &str = "Get:1 https://metadata.ftp-master.debian.org libzstd 1.5.7+dfsg-1+deb13u1 Changelog
libzstd (1.5.7+dfsg-1+deb13u2) trixie-security; urgency=medium

  * CVE-2026-2

 -- Someone <a@b>  Wed, 25 Nov 2026 18:43:52 +0100

libzstd (1.5.7+dfsg-1+deb13u1) trixie-security; urgency=medium

  * CVE-2026-1
    (a continuation line (with parentheses); here)

 -- Someone <a@b>  Tue, 24 Nov 2026 18:43:52 +0100

libzstd (1.5.7+dfsg-1) unstable; urgency=medium

  * Use debputy's X-Style: black.

 -- Other <c@d>  Wed, 19 Feb 2025 00:04:00 +0100
";

    #[test]
    fn changelog_entries() {
        let e = entries(CHANGELOG);
        assert_eq!(
            e.iter().map(|e| e.version).collect::<Vec<_>>(),
            vec!["1.5.7+dfsg-1+deb13u2", "1.5.7+dfsg-1+deb13u1", "1.5.7+dfsg-1"]
        );
        assert!(e[0].text.starts_with("libzstd (1.5.7+dfsg-1+deb13u2)"));
        assert!(e[0].text.ends_with("+0100"));
        assert!(entries("no changelog here\n").is_empty());
    }

    #[test]
    fn only_the_entries_after_the_installed_version() {
        let s = select_since(CHANGELOG, Some("1.5.7+dfsg-1"), 30).unwrap();
        assert_eq!(s.shown, 2);
        assert!(!s.truncated && !s.only_newest);
        assert!(s.text.contains("CVE-2026-2") && s.text.contains("CVE-2026-1"));
        assert!(!s.text.contains("debputy"));

        // a binNMU installed (+b1 sorts before +deb13u1)
        let s = select_since(CHANGELOG, Some("1.5.7+dfsg-1+b1"), 30).unwrap();
        assert_eq!(s.shown, 2);

        let s = select_since(CHANGELOG, Some("1.5.7+dfsg-1"), 1).unwrap();
        assert_eq!(s.shown, 1);
        assert!(s.truncated);

        // nothing installed: every entry
        assert_eq!(select_since(CHANGELOG, None, 30).unwrap().shown, 3);

        // the source version is not the binary's: the newest entry
        let s = select_since(CHANGELOG, Some("9:1.0-1"), 30).unwrap();
        assert!(s.only_newest);
        assert_eq!(s.shown, 1);
        assert!(s.text.contains("CVE-2026-2"));

        assert_eq!(select_since("", Some("1"), 30), None);
    }

    #[test]
    fn doc_members() {
        assert_eq!(doc_member("./usr/share/doc/libc6/changelog.Debian.gz", "libc6"), Some(DocMember::DebianChangelog));
        assert_eq!(doc_member("./usr/share/doc/libc6/changelog.gz", "libc6"), Some(DocMember::Changelog));
        assert_eq!(doc_member("./usr/share/doc/libc6/NEWS.Debian.gz", "libc6"), Some(DocMember::News));
        assert_eq!(doc_member("./usr/share/doc/libc6", "libc6"), Some(DocMember::DocDir));
        assert_eq!(doc_member("./usr/share/doc/libc6/", "libc6"), Some(DocMember::DocDir));
        assert_eq!(doc_member("./usr/share/doc/libc6-dev/changelog.Debian.gz", "libc6"), None);
        assert_eq!(doc_member("./usr/share/doc/libc6/NEWS.gz", "libc6"), None);
        assert_eq!(doc_member("./usr/bin/ls", "libc6"), None);
    }

    #[test]
    fn upstream_versions() {
        assert_eq!(upstream("0.9.80-1"), "0.9.80");
        assert_eq!(upstream("1:4.17.4-2+deb13u1"), "4.17.4");
        assert_eq!(upstream("1.2"), "1.2");
        assert_eq!(upstream("1:2.0-rc1-3"), "2.0-rc1");
    }

    const RELEASES: &str = r#"[
      {"tag_name":"v0.9.81","name":"0.9.81","body":"next","draft":false,"prerelease":false,"published_at":"2026-12-14T10:00:00Z"},
      {"tag_name":"v0.9.80","name":"0.9.80","body":"- Surveillance\r\n- Fixes","draft":false,"prerelease":false,"published_at":"2026-12-13T20:00:00Z"},
      {"tag_name":"android","name":"Android app","body":"apk","draft":false,"prerelease":false,"published_at":"2026-12-01T00:00:00Z"},
      {"tag_name":"v0.9.80-rc1","name":"rc","body":"","draft":false,"prerelease":true},
      {"tag_name":"v0.9.79","name":"","body":null,"draft":false,"prerelease":false,"published_at":"2026-12-12T20:00:00Z"},
      {"tag_name":"v0.9.78","name":"0.9.78","body":"old","draft":false,"prerelease":false},
      {"tag_name":"v0.9.90","name":"draft","body":"","draft":true,"prerelease":false}
    ]"#;

    #[test]
    fn github_release_notes() {
        let n = release_notes(RELEASES, Some("0.9.78-1"), "0.9.80-1").unwrap();
        assert_eq!(n.iter().map(|n| n.tag.as_str()).collect::<Vec<_>>(), vec!["v0.9.80", "v0.9.79"]);
        assert_eq!(n[0].body, "- Surveillance\n- Fixes");
        assert_eq!(n[0].date, "2026-12-13");
        assert_eq!(n[1].name, "v0.9.79");

        let only = release_notes(RELEASES, None, "0.9.80-1").unwrap();
        assert_eq!(only.len(), 1);
        assert_eq!(only[0].tag, "v0.9.80");

        assert!(release_notes(RELEASES, Some("0.9.80-1"), "0.9.80-1").unwrap().is_empty());
        assert!(release_notes("{\"message\":\"rate limited\"}", None, "1").is_err());

        let text = render_release_notes("rynas", &n);
        assert!(text.starts_with("rynas 0.9.80, 2026-12-13\n\n- Surveillance"));
        assert!(text.contains("rynas v0.9.79, 2026-12-12\n\n  (no release notes)"));
        let named = |name: &str| ReleaseNote { tag: "v1.2.3".into(), name: name.into(), date: String::new(), body: "x".into() };
        assert!(render_release_notes("rynas", &[named("rynas 1.2.3")]).starts_with("rynas 1.2.3\n"));
        assert!(render_release_notes("rynas", &[named("Big one")]).starts_with("rynas Big one (v1.2.3)\n"));
    }
}
