//! B3 package B: the destination's total and free space ([`WorkerOp::Space`]). Never opens
//! the repository and takes no lock:
//!
//! - a local folder: `statvfs` of the repository folder, or of its nearest existing parent;
//! - SFTP: `sftp -b -` with `df` (the `statvfs@openssh.com` extension) through the worker's
//!   `ssh` wrapper, the job's key and its pinned `known_hosts`; a server without the
//!   extension answers unknown;
//! - rclone: `rclone about <remote> --json` with the job's private `RCLONE_CONFIG` (a token
//!   rclone refreshes is reported as for a backup); a backend without `about` answers
//!   unknown;
//! - REST, S3-like, B2: unknown (no such call).
//!
//! [`WorkerOp::Space`]: rynas_api_types::backup::WorkerOp::Space

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use rynas_api_types::backup::{RepoSpec, SpaceSource, WorkerEvent};

use crate::{Private, Res, backend_options, err, log};

/// A child (`sftp`, `rclone`) gets this long; rynasd's own limit for the operation is 110 s.
const CHILD_TIMEOUT: Duration = Duration::from_secs(90);

fn unknown() -> WorkerEvent {
    WorkerEvent::Space {
        source: SpaceSource::Unknown,
        total_bytes: None,
        free_bytes: None,
    }
}

pub(crate) fn measure(spec: &RepoSpec, private: &Private) -> Res<WorkerEvent> {
    let r = spec.repository.as_str();
    if r.starts_with("rest:") || (r.starts_with("opendal:") && r != "opendal:sftp") {
        return Ok(unknown());
    }
    if r == "opendal:sftp" {
        return sftp(spec, private);
    }
    if let Some(remote) = r.strip_prefix("rclone:") {
        return rclone(remote, spec, private);
    }
    local(Path::new(r.strip_prefix("local:").unwrap_or(r)))
}

// ---- local ----

fn local(repo: &Path) -> Res<WorkerEvent> {
    let at = nearest_existing(repo).ok_or_else(|| format!("{}: no existing folder", repo.display()))?;
    let (total, free) = statvfs(&at).map_err(|e| format!("{}: {e}", at.display()))?;
    Ok(WorkerEvent::Space {
        source: SpaceSource::Filesystem,
        total_bytes: Some(total),
        free_bytes: Some(free),
    })
}

/// `p` or its nearest parent that exists (a repository not created yet).
fn nearest_existing(p: &Path) -> Option<PathBuf> {
    p.ancestors()
        .filter(|a| !a.as_os_str().is_empty())
        .find(|a| a.exists())
        .map(Path::to_path_buf)
}

/// (total, available to unprivileged users) in bytes.
fn statvfs(p: &Path) -> std::io::Result<(u64, u64)> {
    use std::os::unix::ffi::OsStrExt;
    let c = std::ffi::CString::new(p.as_os_str().as_bytes()).map_err(std::io::Error::other)?;
    // SAFETY: a valid C string and a zeroed out-parameter of the right type
    let mut s: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(c.as_ptr(), &mut s) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    let frsize = s.f_frsize as u64;
    Ok((
        (s.f_blocks as u64).saturating_mul(frsize),
        (s.f_bavail as u64).saturating_mul(frsize),
    ))
}

// ---- SFTP ----

fn sftp(spec: &RepoSpec, private: &Private) -> Res<WorkerEvent> {
    let (_, env) = backend_options(spec, private)?;
    let opt = |k: &str| spec.options.get(k).map(String::as_str).unwrap_or_default();
    let endpoint = opt("endpoint");
    let (host, port) = endpoint
        .strip_prefix("ssh://")
        .unwrap_or(endpoint)
        .rsplit_once(':')
        .ok_or_else(|| format!("invalid SFTP endpoint {endpoint}"))?;
    let root = opt("root");
    let strict = if opt("known_hosts_strategy") == "strict" { "yes" } else { "accept-new" };
    let key = private.dir.join("key");
    let wrapper = private.dir.join("ssh");
    if !wrapper.exists() {
        return Err("the SFTP destination has no host key file".into());
    }
    let mut cmd = Command::new("/usr/bin/sftp");
    cmd.arg("-q")
        .arg("-S")
        .arg(&wrapper)
        .args(["-P", port, "-b", "-"])
        .args(["-o", &format!("StrictHostKeyChecking={strict}")])
        .args(["-o", "BatchMode=yes", "-o", "ConnectTimeout=30"]);
    if key.exists() {
        cmd.arg("-i").arg(&key);
    }
    let user = opt("user");
    // `sftp` reads `host:path`: an IPv6 address goes in brackets
    let host = if host.contains(':') && !host.starts_with('[') { format!("[{host}]") } else { host.to_string() };
    cmd.arg(if user.is_empty() { host } else { format!("{user}@{host}") });
    cmd.envs(env);
    let out = output_within(cmd, Some(&df_batch(root)))?;
    if !out.status.success() {
        return Err(format!("sftp: {}", first_lines(&out.stderr)));
    }
    let text = String::from_utf8_lossy(&out.stdout);
    match parse_df(&text) {
        Some((total, free)) => Ok(WorkerEvent::Space {
            source: SpaceSource::Sftp,
            total_bytes: Some(total),
            free_bytes: Some(free),
        }),
        None => {
            log(format!("sftp df: {}", first_lines(&out.stderr)));
            Ok(unknown())
        }
    }
}

/// The batch: `df` of the root, then of its parents (a repository not created yet), each
/// line marked `-` so a failure goes on (a server without the extension, a missing folder).
fn df_batch(root: &str) -> String {
    let quote = |p: &str| format!("\"{}\"", p.replace('\\', "\\\\").replace('"', "\\\""));
    let mut b = String::new();
    let root = if root.is_empty() { "." } else { root };
    for p in Path::new(root).ancestors().filter(|a| !a.as_os_str().is_empty()).take(4) {
        b.push_str(&format!("-df {}\n", quote(&p.to_string_lossy())));
    }
    b
}

/// The first answer of `df` in sftp's output: `Size Used Avail (root) %Capacity` in 1 KiB
/// blocks; (total, available) in bytes.
fn parse_df(out: &str) -> Option<(u64, u64)> {
    out.lines().find_map(|l| {
        let f: Vec<&str> = l.split_whitespace().collect();
        if f.len() != 5 || !f[4].ends_with('%') {
            return None;
        }
        let n: Vec<u64> = f[..4].iter().map(|x| x.parse().ok()).collect::<Option<_>>()?;
        Some((n[0].saturating_mul(1024), n[2].saturating_mul(1024)))
    })
}

// ---- rclone ----

fn rclone(remote: &str, spec: &RepoSpec, private: &Private) -> Res<WorkerEvent> {
    let (_, env) = backend_options(spec, private)?;
    let mut cmd = Command::new("rclone");
    cmd.args(["about", "--json", "--"]).arg(remote).envs(env);
    let out = output_within(cmd, None)?;
    let stderr = first_lines(&out.stderr);
    if !out.status.success() {
        // a backend without `about` (some S3-like, SFTP without the command…)
        if stderr.contains("doesn't support about") || stderr.contains("not supported") {
            return Ok(unknown());
        }
        return Err(format!("rclone about: {stderr}"));
    }
    let v: serde_json::Value =
        serde_json::from_slice(&out.stdout).map_err(|e| format!("rclone about: {e}"))?;
    let n = |k: &str| v.get(k).and_then(serde_json::Value::as_u64);
    let (total, free) = (n("total"), n("free"));
    Ok(WorkerEvent::Space {
        source: if total.is_some() || free.is_some() { SpaceSource::Cloud } else { SpaceSource::Unknown },
        total_bytes: total,
        free_bytes: free,
    })
}

// ---- children ----

/// Runs `cmd` with `stdin` (or none), killed after [`CHILD_TIMEOUT`].
fn output_within(mut cmd: Command, stdin: Option<&str>) -> Res<std::process::Output> {
    let name = cmd.get_program().to_string_lossy().into_owned();
    cmd.stdin(if stdin.is_some() { Stdio::piped() } else { Stdio::null() })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().map_err(|e| format!("{name}: {e}"))?;
    if let (Some(text), Some(mut w)) = (stdin, child.stdin.take()) {
        w.write_all(text.as_bytes()).map_err(err)?;
    }
    let (mut so, mut se) = (child.stdout.take(), child.stderr.take());
    let t_out = std::thread::spawn(move || {
        let mut b = Vec::new();
        if let Some(s) = so.as_mut() {
            let _ = s.take(1 << 20).read_to_end(&mut b);
        }
        b
    });
    let t_err = std::thread::spawn(move || {
        let mut b = Vec::new();
        if let Some(s) = se.as_mut() {
            let _ = s.take(1 << 20).read_to_end(&mut b);
        }
        b
    });
    let deadline = Instant::now() + CHILD_TIMEOUT;
    let status = loop {
        if let Some(s) = child.try_wait().map_err(err)? {
            break s;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!("{name}: no answer in {} s", CHILD_TIMEOUT.as_secs()));
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    Ok(std::process::Output {
        status,
        stdout: t_out.join().unwrap_or_default(),
        stderr: t_err.join().unwrap_or_default(),
    })
}

fn first_lines(b: &[u8]) -> String {
    let s = String::from_utf8_lossy(b);
    s.lines().filter(|l| !l.trim().is_empty()).take(3).collect::<Vec<_>>().join(" / ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sftp_df_output() {
        let out = "sftp> -df \"/srv/backup\"\n        Size         Used        Avail       (root)    %Capacity\n   \
                   102687672     54187440     43241080     48500232          52%\n";
        assert_eq!(parse_df(out), Some((102_687_672 * 1024, 43_241_080 * 1024)));
        assert_eq!(parse_df("sftp> -df \"/x\"\n"), None);
    }

    #[test]
    fn sftp_batch_tries_the_parents() {
        assert_eq!(df_batch("/srv/b \"x\"/repo"), "-df \"/srv/b \\\"x\\\"/repo\"\n-df \"/srv/b \\\"x\\\"\"\n-df \"/srv\"\n-df \"/\"\n");
        assert_eq!(df_batch(""), "-df \".\"\n");
    }

    #[test]
    fn local_space_of_a_folder_not_created_yet() {
        let d = tempfile::tempdir().unwrap();
        assert_eq!(nearest_existing(&d.path().join("a/b")), Some(d.path().to_path_buf()));
        let WorkerEvent::Space { source, total_bytes, free_bytes } = local(&d.path().join("a/b")).unwrap() else {
            panic!()
        };
        assert_eq!(source, SpaceSource::Filesystem);
        assert!(total_bytes.unwrap() > 0 && free_bytes.unwrap() <= total_bytes.unwrap());
    }
}
