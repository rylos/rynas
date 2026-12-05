//! The digest of a tag straight from its registry: `HEAD /v2/<repo>/manifests/<tag>` with
//! the four manifest media types in `Accept`, reading `Docker-Content-Digest`. A HEAD does not
//! count against Docker Hub's anonymous pull limit (a GET of the manifest does), and the
//! digest is the one of the index (multi-platform list) when the tag has one, so it compares
//! with the local image's repo digest, never with a per-platform digest.
//!
//! Anonymous only: a `401` gets a token from the realm the registry names
//! (`WWW-Authenticate: Bearer realm=…,service=…,scope=…`), as `docker pull` does for public
//! images. A `429` gives [`RegistryError::RateLimited`] with the `Retry-After` delay.

use std::time::Duration;

use crate::updates::split_ref;

/// The manifest types a registry may answer for a tag, index first.
pub const ACCEPT: &str = "application/vnd.oci.image.index.v1+json, \
application/vnd.docker.distribution.manifest.list.v2+json, \
application/vnd.docker.distribution.manifest.v2+json, \
application/vnd.oci.image.manifest.v1+json";

const TIMEOUT: Duration = Duration::from_secs(20);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RegistryError {
    /// `429`: wait this long before the next request to the registry.
    RateLimited(Duration),
    /// No digest this way (private image, registry without the header…): another way may
    /// work (the engine's distribution endpoint).
    Unsupported(String),
    /// Network or registry failure.
    Failed(String),
}

impl std::fmt::Display for RegistryError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RegistryError::RateLimited(d) => {
                write!(f, "the registry limits requests: retry in {} s", d.as_secs())
            }
            RegistryError::Unsupported(m) | RegistryError::Failed(m) => f.write_str(m),
        }
    }
}

/// Where a normalized repository (`docker.io/library/nginx`) lives: `(host, path)`.
pub fn endpoint(repo: &str) -> (String, String) {
    let (host, path) = repo.split_once('/').unwrap_or(("docker.io", repo));
    let host = match host {
        "docker.io" | "index.docker.io" => "registry-1.docker.io",
        h => h,
    };
    (host.to_string(), path.to_string())
}

/// The registry host of an image reference (one rate limit per host).
pub fn host_of(image: &str) -> String {
    endpoint(&split_ref(image).0).0
}

/// The parameters of a `WWW-Authenticate: Bearer k="v",…` header.
pub fn bearer_params(h: &str) -> Option<Vec<(String, String)>> {
    let rest = h.trim().strip_prefix("Bearer ").or_else(|| h.trim().strip_prefix("bearer "))?;
    let mut out = Vec::new();
    let mut s = rest.trim();
    while !s.is_empty() {
        let (k, after) = s.split_once('=')?;
        let after = after.trim_start();
        let (v, next) = if let Some(q) = after.strip_prefix('"') {
            let end = q.find('"')?;
            (&q[..end], q[end + 1..].trim_start())
        } else {
            let end = after.find(',').unwrap_or(after.len());
            (after[..end].trim(), &after[end..])
        };
        out.push((k.trim().to_string(), v.to_string()));
        s = next.trim_start_matches(',').trim_start();
    }
    Some(out)
}

/// `Retry-After` in seconds (an HTTP date is taken as one minute), at most 15 minutes.
pub fn retry_after(v: Option<&str>) -> Duration {
    let s = v.and_then(|v| v.trim().parse::<u64>().ok()).unwrap_or(60);
    Duration::from_secs(s.clamp(1, 900))
}

/// Percent-encoding of a query value (everything but the unreserved characters).
fn enc(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

/// The most a token answer may be (a bearer token is a few KiB).
const TOKEN_MAX: usize = 64 * 1024;

/// The client of the token requests: the realm comes from the registry's header, so a
/// redirect elsewhere is not followed (a 3xx is "no anonymous token").
fn token_client() -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .timeout(TIMEOUT)
        .user_agent(concat!("rynas/", env!("CARGO_PKG_VERSION")))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|e| e.to_string())
}

/// The body of `r`, refused past `cap` bytes (by `Content-Length` before reading, and while
/// reading).
async fn read_capped(mut r: reqwest::Response, cap: usize) -> Result<Vec<u8>, RegistryError> {
    let too_big = || RegistryError::Failed(format!("registry answer: more than {} KiB", cap / 1024));
    if r.content_length().is_some_and(|n| n > cap as u64) {
        return Err(too_big());
    }
    let mut body = Vec::new();
    while let Some(chunk) = r
        .chunk()
        .await
        .map_err(|e| RegistryError::Failed(format!("registry answer: {e}")))?
    {
        if body.len() + chunk.len() > cap {
            return Err(too_big());
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

/// The most a manifest, tag list or image configuration may be.
const BODY_MAX: usize = 4 << 20;

/// What an image's configuration says (the defaults a compose file starts from).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ImageConfig {
    /// `8096/tcp`, `1900/udp`.
    pub ports: Vec<String>,
    /// Container paths the image declares as volumes.
    pub volumes: Vec<String>,
    /// `NAME=value` defaults (PATH and the locale left out).
    pub env: Vec<String>,
}

/// The parts of an image configuration blob ([`ImageConfig`]).
pub fn parse_image_config(v: &serde_json::Value) -> ImageConfig {
    let c = v.get("config").unwrap_or(&serde_json::Value::Null);
    let keys = |k: &str| -> Vec<String> {
        c.get(k).and_then(|m| m.as_object()).map(|m| m.keys().cloned().collect()).unwrap_or_default()
    };
    let env = c
        .get("Env")
        .and_then(|e| e.as_array())
        .into_iter()
        .flatten()
        .filter_map(|e| e.as_str())
        .filter(|e| {
            let name = e.split('=').next().unwrap_or("");
            !matches!(name, "PATH" | "HOME" | "HOSTNAME" | "TERM" | "LANG" | "LANGUAGE" | "SHLVL")
                && !name.starts_with("LC_")
        })
        .map(str::to_string)
        .collect();
    ImageConfig { ports: keys("ExposedPorts"), volumes: keys("Volumes"), env }
}

/// The platform name of this machine in image indexes (`amd64`, `arm64`…).
pub fn host_arch() -> &'static str {
    match std::env::consts::ARCH {
        "x86_64" => "amd64",
        "aarch64" => "arm64",
        "x86" => "386",
        "powerpc64" => "ppc64le",
        a => a,
    }
}

/// `sha256:` and 64 hex digits.
fn is_digest(d: &str) -> bool {
    d.strip_prefix("sha256:").is_some_and(|h| h.len() == 64 && h.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// The tags worth offering, newest version first: releases, then the moving names
/// (`latest`, `stable`), then the rest; signatures and attestations (`sha256-….sig`) left out.
/// A name that starts with a word (`version-12.4`: an alias that moves with every build)
/// comes after the builds that start with their number (`12.4ubu2604-ls62`).
pub fn sort_tags(tags: Vec<String>, keep_order: bool) -> Vec<String> {
    use crate::policy::{TagVersion, is_pre_word, parse_tag};
    const ARCHES: [&str; 14] =
        ["amd64", "arm64", "arm64v8", "arm32v7", "arm32v6", "armv7", "armhf", "arm", "aarch64", "x86_64", "i386", "ppc64le", "s390x", "riscv64"];
    let mut tags: Vec<String> = tags
        .into_iter()
        .filter(|t| !t.starts_with("sha256-") && !t.ends_with(".sig") && !t.ends_with(".att") && !t.ends_with(".sbom"))
        // per-architecture tags (`arm64v8-1.2`, `2026113016-arm64`): the plain tag picks the
        // platform itself
        .filter(|t| {
            !ARCHES.iter().any(|a| {
                t.starts_with(&format!("{a}-")) || t.ends_with(&format!("-{a}")) || t.contains(&format!("-{a}-")) || t.contains(&format!("-{a}."))
            })
        })
        // Windows images: never runnable here
        .filter(|t| !["nanoserver", "windowsservercore", "ltsc20"].iter().any(|w| t.contains(w)))
        .collect();
    // the number a tag starts with when it is a dotted version (`2024.10.22-7ca5933` →
    // 2024.10.22, `12.4ubu2604-ls62` → 12.4); a bare number (`2026113016`, a dated build)
    // is none
    let lead = |t: &str| -> Option<Vec<u64>> {
        let t = t.strip_prefix('v').unwrap_or(t);
        let end = t.find(|c: char| !c.is_ascii_digit() && c != '.').unwrap_or(t.len());
        let parts: Vec<&str> = t[..end].trim_end_matches('.').split('.').collect();
        (parts.len() >= 2 && parts.iter().all(|p| !p.is_empty() && p.len() <= 9))
            .then(|| parts.iter().filter_map(|p| p.parse().ok()).collect())
    };
    // a pre-release: a word of one right after the number (`2026.12.0b7`, `2.0-rc1`) or
    // later (`2027.1.0.dev202612050216`); later words need two letters, since `a1`/`b2`
    // also occur inside a commit hash (`7b1234`)
    let pre_words = |t: &str| {
        let s = t.strip_prefix('v').unwrap_or(t);
        let rest = s.trim_start_matches(|c: char| c.is_ascii_digit() || c == '.');
        let right_after = rest.starts_with(|c: char| c.is_ascii_alphabetic())
            && is_pre_word(rest.split(|c: char| !c.is_ascii_alphanumeric()).next().unwrap_or(""));
        right_after
            || t.split(|c: char| !c.is_ascii_alphanumeric()).any(|w| {
                let letters = w.trim_start_matches(|c: char| c.is_ascii_digit());
                letters.chars().take_while(char::is_ascii_alphabetic).count() >= 2 && is_pre_word(letters)
            })
    };
    // releases and builds that start with a version are one group: whether the parser reads
    // a tag depends on details such as the first character of a commit hash
    // (`2024.5.13-a0bc346` reads, `2024.10.22-7ca5933` does not)
    let first = |t: &str| match parse_tag(t) {
        TagVersion::Version { pre: false, nums, .. } => Some(nums),
        TagVersion::Unknown if !pre_words(t) => lead(t),
        _ => None,
    };
    if keep_order {
        // newest version first, and the registry's order (Docker Hub: updated last first)
        // between tags of one version; then the rest in the registry's order
        tags.sort_by_cached_key(|t| match first(t) {
            Some(v) => (0, std::cmp::Reverse(v)),
            None => (1, std::cmp::Reverse(Vec::new())),
        });
        return tags;
    }
    let rank = |t: &str| match (first(t), parse_tag(t)) {
        (Some(v), TagVersion::Version { build, .. }) => (0, v, build),
        (Some(v), _) => (0, v, Vec::new()),
        (None, TagVersion::Floating) => (1, Vec::new(), Vec::new()),
        (None, TagVersion::Version { nums, build, .. }) => (2, nums, build),
        (None, _) => (3, Vec::new(), Vec::new()),
    };
    tags.sort_by(|a, b| {
        let (ra, rb) = (rank(a), rank(b));
        ra.0.cmp(&rb.0).then_with(|| rb.1.cmp(&ra.1)).then_with(|| rb.2.cmp(&ra.2)).then_with(|| a.cmp(b))
    });
    tags
}

/// The `rel="next"` address of a `Link` header, resolved against `url`; only on the same
/// host (a registry pages within itself).
fn next_link(url: &str, link: &str) -> Option<String> {
    let part = link.split(',').find(|p| p.contains("rel=\"next\"") || p.contains("rel=next"))?;
    let target = part.split('<').nth(1)?.split('>').next()?.trim();
    let origin_end = url.find("://").map(|i| i + 3)?;
    let host_end = url[origin_end..].find('/').map(|i| origin_end + i).unwrap_or(url.len());
    let origin = &url[..host_end];
    if target.starts_with('/') {
        Some(format!("{origin}{target}"))
    } else if target.starts_with(&format!("{origin}/")) {
        Some(target.to_string())
    } else {
        None
    }
}

/// A small HTTPS client for manifest HEAD requests (a HEAD answer has no body to read).
#[derive(Clone)]
pub struct Registry {
    http: reqwest::Client,
    token_http: reqwest::Client,
}

impl Registry {
    pub fn new() -> Result<Self, String> {
        let http = reqwest::Client::builder()
            .timeout(TIMEOUT)
            .user_agent(concat!("rynas/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|e| e.to_string())?;
        Ok(Self {
            http,
            token_http: token_client()?,
        })
    }

    async fn head(&self, url: &str, token: Option<&str>) -> Result<reqwest::Response, RegistryError> {
        let mut rq = self.http.head(url).header("Accept", ACCEPT);
        if let Some(t) = token {
            rq = rq.bearer_auth(t);
        }
        rq.send()
            .await
            .map_err(|e| RegistryError::Failed(format!("registry not reachable: {e}")))
    }

    async fn token(&self, header: &str) -> Result<String, RegistryError> {
        let params = bearer_params(header)
            .ok_or_else(|| RegistryError::Unsupported("the registry asks for a login".into()))?;
        let get = |k: &str| params.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone());
        let realm = get("realm")
            .filter(|r| r.starts_with("https://"))
            .ok_or_else(|| RegistryError::Unsupported("no usable token realm".into()))?;
        let mut url = realm;
        let mut sep = if url.contains('?') { '&' } else { '?' };
        for k in ["service", "scope"] {
            if let Some(v) = get(k) {
                url.push(sep);
                url.push_str(&format!("{k}={}", enc(&v)));
                sep = '&';
            }
        }
        let r = self
            .token_http
            .get(&url)
            .send()
            .await
            .map_err(|e| RegistryError::Failed(format!("token service not reachable: {e}")))?;
        if r.status().as_u16() == 429 {
            return Err(RegistryError::RateLimited(retry_after(
                r.headers().get("retry-after").and_then(|v| v.to_str().ok()),
            )));
        }
        if !r.status().is_success() {
            return Err(RegistryError::Unsupported(format!(
                "no anonymous token ({})",
                r.status().as_u16()
            )));
        }
        let body = read_capped(r, TOKEN_MAX).await?;
        let v: serde_json::Value = serde_json::from_slice(&body)
            .map_err(|e| RegistryError::Failed(format!("token answer: {e}")))?;
        v.get("token")
            .or_else(|| v.get("access_token"))
            .and_then(|t| t.as_str())
            .map(str::to_string)
            .ok_or_else(|| RegistryError::Unsupported("the token service gave no token".into()))
    }

    /// A JSON GET with the anonymous token flow (one token per call chain, in `token`).
    async fn get_json(&self, url: &str, accept: &str, token: &mut Option<String>) -> Result<serde_json::Value, RegistryError> {
        Ok(self.get_json_page(url, accept, token).await?.0)
    }

    /// [`Self::get_json`] and the next page the registry names (`Link: <…>; rel="next"`).
    async fn get_json_page(&self, url: &str, accept: &str, token: &mut Option<String>) -> Result<(serde_json::Value, Option<String>), RegistryError> {
        for _ in 0..2 {
            let mut rq = self.http.get(url).header("Accept", accept);
            if let Some(t) = token.as_deref() {
                rq = rq.bearer_auth(t);
            }
            let r = rq
                .send()
                .await
                .map_err(|e| RegistryError::Failed(format!("registry not reachable: {e}")))?;
            match r.status().as_u16() {
                401 if token.is_none() => {
                    let h = r.headers().get("www-authenticate").and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
                    *token = Some(self.token(&h).await?);
                }
                200 => {
                    let next = r.headers().get("link").and_then(|v| v.to_str().ok()).and_then(|l| next_link(url, l));
                    let body = read_capped(r, BODY_MAX).await?;
                    let v = serde_json::from_slice(&body).map_err(|e| RegistryError::Failed(format!("registry answer: {e}")))?;
                    return Ok((v, next));
                }
                429 => {
                    return Err(RegistryError::RateLimited(retry_after(
                        r.headers().get("retry-after").and_then(|v| v.to_str().ok()),
                    )));
                }
                401 | 403 => return Err(RegistryError::Unsupported("the registry refuses anonymous access (private image)".into())),
                404 => return Err(RegistryError::Failed("not in the registry".into())),
                s => return Err(RegistryError::Failed(format!("the registry answered {s}"))),
            }
        }
        Err(RegistryError::Unsupported("the registry refuses anonymous access (private image)".into()))
    }

    /// The tags of a repository ([`sort_tags`]): on Docker Hub the 100 updated last (its own
    /// API), elsewhere the registry's list (`/v2/…/tags/list`, at most 1000).
    pub async fn tags(&self, image: &str) -> Result<Vec<String>, RegistryError> {
        let (repo, _) = split_ref(image);
        let (host, path) = endpoint(&repo);
        let mut token = None;
        let strings = |v: Option<&serde_json::Value>| -> Vec<String> {
            v.and_then(|a| a.as_array()).into_iter().flatten().filter_map(|t| t.as_str().map(str::to_string)).collect()
        };
        if host == "registry-1.docker.io" {
            let url = format!("https://hub.docker.com/v2/repositories/{path}/tags?page_size=100&ordering=last_updated");
            let v = self.get_json(&url, "application/json", &mut token).await?;
            let names = v
                .get("results")
                .and_then(|r| r.as_array())
                .into_iter()
                .flatten()
                .filter_map(|r| r.get("name").and_then(|n| n.as_str()).map(str::to_string))
                .collect();
            return Ok(sort_tags(names, true));
        }
        // the list is alphabetical and paged (ghcr.io: 100 a page): every page, up to 20
        let mut url = Some(format!("https://{host}/v2/{path}/tags/list?n=1000"));
        let mut all = Vec::new();
        for _ in 0..20 {
            let Some(u) = url.take() else { break };
            let (v, next) = self.get_json_page(&u, "application/json", &mut token).await?;
            all.extend(strings(v.get("tags")));
            url = next;
        }
        Ok(sort_tags(all, false))
    }

    /// The configuration of `image` (a tag) for this machine's platform: index, manifest,
    /// configuration blob. A manifest GET counts as a pull on Docker Hub's anonymous limit.
    pub async fn config(&self, image: &str) -> Result<ImageConfig, RegistryError> {
        let (repo, tag) = split_ref(image);
        let tag = tag.ok_or_else(|| RegistryError::Unsupported("not a tag".into()))?;
        let (host, path) = endpoint(&repo);
        let mut token = None;
        let mut m = self.get_json(&format!("https://{host}/v2/{path}/manifests/{tag}"), ACCEPT, &mut token).await?;
        if let Some(list) = m.get("manifests").and_then(|l| l.as_array()) {
            let os_arch = |x: &serde_json::Value| {
                let p = x.get("platform");
                let g = |k: &str| p.and_then(|p| p.get(k)).and_then(|v| v.as_str()).unwrap_or("").to_string();
                (g("os"), g("architecture"))
            };
            let d = list
                .iter()
                .find(|x| os_arch(x) == ("linux".into(), host_arch().into()))
                .and_then(|x| x.get("digest").and_then(|d| d.as_str()))
                .filter(|d| is_digest(d))
                .ok_or_else(|| RegistryError::Unsupported(format!("no image for linux/{}", host_arch())))?
                .to_string();
            m = self.get_json(&format!("https://{host}/v2/{path}/manifests/{d}"), ACCEPT, &mut token).await?;
        }
        let cd = m
            .get("config")
            .and_then(|c| c.get("digest"))
            .and_then(|d| d.as_str())
            .filter(|d| is_digest(d))
            .ok_or_else(|| RegistryError::Unsupported("the manifest names no configuration".into()))?
            .to_string();
        let c = self.get_json(&format!("https://{host}/v2/{path}/blobs/{cd}"), "*/*", &mut token).await?;
        Ok(parse_image_config(&c))
    }

    /// The digest the registry has for `image` (a tag reference) now.
    pub async fn digest(&self, image: &str) -> Result<String, RegistryError> {
        let (repo, tag) = split_ref(image);
        let tag = tag.ok_or_else(|| RegistryError::Unsupported("not a tag".into()))?;
        let (host, path) = endpoint(&repo);
        let url = format!("https://{host}/v2/{path}/manifests/{tag}");
        let mut r = self.head(&url, None).await?;
        if r.status().as_u16() == 401 {
            let h = r
                .headers()
                .get("www-authenticate")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .to_string();
            let token = self.token(&h).await?;
            r = self.head(&url, Some(&token)).await?;
        }
        let status = r.status().as_u16();
        match status {
            200 => r
                .headers()
                .get("docker-content-digest")
                .and_then(|v| v.to_str().ok())
                .filter(|d| d.starts_with("sha256:"))
                .map(str::to_string)
                .ok_or_else(|| RegistryError::Unsupported("the registry sent no digest".into())),
            429 => Err(RegistryError::RateLimited(retry_after(
                r.headers().get("retry-after").and_then(|v| v.to_str().ok()),
            ))),
            401 | 403 => Err(RegistryError::Unsupported(
                "the registry refuses anonymous access (private image)".into(),
            )),
            404 => Err(RegistryError::Failed(format!("{image}: the tag is not in the registry"))),
            s => Err(RegistryError::Failed(format!("the registry answered {s}"))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn endpoints() {
        assert_eq!(
            endpoint("docker.io/library/nginx"),
            ("registry-1.docker.io".into(), "library/nginx".into())
        );
        assert_eq!(
            endpoint("ghcr.io/home-assistant/home-assistant"),
            ("ghcr.io".into(), "home-assistant/home-assistant".into())
        );
        assert_eq!(host_of("nginx:1.27"), "registry-1.docker.io");
        assert_eq!(host_of("registry.local:5000/a/b:1"), "registry.local:5000");
    }

    #[test]
    fn auth_header() {
        let p = bearer_params(
            r#"Bearer realm="https://auth.docker.io/token",service="registry.docker.io",scope="repository:library/nginx:pull""#,
        )
        .unwrap();
        assert_eq!(p[0], ("realm".into(), "https://auth.docker.io/token".into()));
        assert_eq!(p[2].1, "repository:library/nginx:pull");
        assert!(bearer_params("Basic realm=\"x\"").is_none());
        assert_eq!(enc("repository:library/nginx:pull"), "repository%3Alibrary%2Fnginx%3Apull");
        assert_eq!(retry_after(Some("120")), Duration::from_secs(120));
        assert_eq!(retry_after(Some("Wed, 21 Oct 2026 07:28:00 GMT")), Duration::from_secs(60));
        assert_eq!(retry_after(Some("99999")), Duration::from_secs(900));
    }

    /// A one-shot HTTP server answering `answer` to the first request.
    async fn serve_once(answer: Vec<u8>) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut s, _) = l.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            let _ = s.read(&mut buf).await;
            let _ = s.write_all(&answer).await;
            let _ = s.shutdown().await;
        });
        format!("http://{addr}/token")
    }

    #[test]
    fn tags_and_configs() {
        let t = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(
            sort_tags(t(&["latest", "1.2", "1.10", "1.10-rc1", "sha256-ab.sig", "main-abc123", "2.0.1"]), false),
            t(&["2.0.1", "1.10", "1.2", "latest", "1.10-rc1", "main-abc123"])
        );
        assert_eq!(
            sort_tags(t(&["latest", "nightly-2026", "10.11.1", "arm64v8-10.11.1", "10.11.0", "10.11-rc1"]), true),
            t(&["10.11.1", "10.11.0", "latest", "nightly-2026", "10.11-rc1"])
        );
        // Docker Hub's order is the last update, not the version: a re-pushed old tag
        // (it-tools) must not come before the newest release
        assert_eq!(
            sort_tags(t(&["2024.5.13-a0bc346", "2023.11.1-e164afb", "2024.10.22-7ca5933", "latest", "12.4ubu2604-ls61", "12.4ubu2604-ls62"]), true),
            t(&["2024.10.22-7ca5933", "2024.5.13-a0bc346", "2023.11.1-e164afb", "12.4ubu2604-ls61", "12.4ubu2604-ls62", "latest"])
        );
        // dev builds after the release, dated builds and per-architecture suffixes not first
        assert_eq!(
            sort_tags(t(&["2027.1.0.dev202612050216", "2026113016", "2026113016-arm64", "2026.12.1b2", "2026.12.1", "17", "latest", "2026.12.0", "3.8.0-nanoserver-ltsc2025", "2.45.4-linux-amd64-alpine", "2.45.4-linux-arm", "12.4-arm64.2026"]), true),
            t(&["2026.12.1", "2026.12.0", "17", "2027.1.0.dev202612050216", "2026113016", "2026.12.1b2", "latest"])
        );
        // linuxserver: the moving `version-` alias behind the build it points at
        assert_eq!(
            sort_tags(t(&["version-12.4ubu2604", "12.4ubu2604-ls62", "latest", "v1.2.3"]), true),
            t(&["12.4ubu2604-ls62", "v1.2.3", "version-12.4ubu2604", "latest"])
        );
        assert_eq!(
            sort_tags(t(&["version-12.4ubu2604", "12.4ubu2604-ls62", "latest", "version-1.2"]), false),
            t(&["12.4ubu2604-ls62", "latest", "version-1.2", "version-12.4ubu2604"])
        );
        let c = parse_image_config(&serde_json::json!({"config": {
            "ExposedPorts": {"8096/tcp": {}, "1900/udp": {}},
            "Volumes": {"/config": {}},
            "Env": ["PATH=/usr/bin", "LC_ALL=C", "PUID=1000", "TZ=Etc/UTC"]}}));
        assert_eq!(c.ports, t(&["1900/udp", "8096/tcp"]));
        assert_eq!(c.volumes, t(&["/config"]));
        assert_eq!(c.env, t(&["PUID=1000", "TZ=Etc/UTC"]));
        assert!(is_digest(&format!("sha256:{}", "a".repeat(64))));
        assert!(!is_digest("sha256:../x"));
        let u = "https://ghcr.io/v2/a/b/tags/list?n=1000";
        assert_eq!(
            next_link(u, r#"</v2/a/b/tags/list?last=1.0&n=1000>; rel="next""#).as_deref(),
            Some("https://ghcr.io/v2/a/b/tags/list?last=1.0&n=1000")
        );
        assert_eq!(next_link(u, r#"<https://evil.example/x>; rel="next""#), None);
        assert_eq!(next_link(u, r#"</x>; rel="prev""#), None);
    }

    #[tokio::test]
    async fn token_answers_are_capped_and_not_redirected() {
        let c = token_client().unwrap();
        // a redirect is handed back, not followed
        let url = serve_once(
            b"HTTP/1.1 302 Found\r\nLocation: http://192.0.2.1/x\r\nContent-Length: 0\r\n\r\n".to_vec(),
        )
        .await;
        assert_eq!(c.get(&url).send().await.unwrap().status().as_u16(), 302);
        // a small answer is read
        let url = serve_once(b"HTTP/1.1 200 OK\r\nContent-Length: 13\r\n\r\n{\"token\":\"t\"}".to_vec()).await;
        let r = c.get(&url).send().await.unwrap();
        assert_eq!(read_capped(r, TOKEN_MAX).await.unwrap(), b"{\"token\":\"t\"}");
        // too long by Content-Length
        let url = serve_once(b"HTTP/1.1 200 OK\r\nContent-Length: 70000\r\n\r\n".to_vec()).await;
        let r = c.get(&url).send().await.unwrap();
        assert!(read_capped(r, TOKEN_MAX).await.is_err());
        // too long without Content-Length (read until the connection closes)
        let mut big = b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n".to_vec();
        big.extend(std::iter::repeat_n(b'a', TOKEN_MAX + 1));
        let url = serve_once(big).await;
        let r = c.get(&url).send().await.unwrap();
        assert!(read_capped(r, TOKEN_MAX).await.is_err());
    }
}
