//! `rynas-backup-worker`: one repository operation per process (D-BACKUP).
//!
//! rynasd starts it (in a transient systemd unit with `MemoryMax`, `Nice=19`,
//! `IOSchedulingClass=idle` and `KillSignal=SIGINT`, or as a plain child in tests and dry
//! runs), writes one [`WorkerRequest`] as JSON on its standard input and closes it, then reads
//! [`WorkerEvent`] lines on its standard output until the process ends. The last line is the
//! result or an [`WorkerEvent::Error`].
//!
//! - The engine is `rustic_core` (restic repository format v2, default chunker and pack
//!   sizes: the repository opens with restic too). Backends from `rustic_backend`: local
//!   folders, REST (`rest-server`), OpenDAL (S3, B2, SFTP) and rclone (`rclone serve restic`).
//! - Secrets arrive on standard input only (never the command line or the environment of
//!   rynasd); files that a backend needs on disk (an SFTP private key, an rclone
//!   configuration, the pinned SSH host key) are written 0600 in a fresh private folder
//!   removed at exit, also by the SIGINT/SIGTERM handler. Every message the worker prints
//!   has the secret values replaced by `***` (before serialization, then on the line). A
//!   secret file the backend rewrote (rclone's refreshed OAuth token, a host key learned on
//!   first use) is reported once, as [`WorkerEvent::SecretChanged`], for rynasd to seal.
//! - SFTP: OpenDAL runs `ssh` from `PATH`; the worker puts a wrapper first that runs
//!   `/usr/bin/ssh -F none` with the job's own `known_hosts` and key login only.
//! - The job's persistent cache (`cache_dir`) keeps index and tree packs between runs.
//! - Snapshots are scoped ([`SnapshotScope`]): `latest` resolves within the job's tag and
//!   this NAS' snapshots (machine tag, or host for older ones), an explicit id must carry the
//!   tag, retention groups by host and path, a backup's parent is this NAS' own.
//! - Cancel: SIGINT or SIGTERM end the process. A backup interrupted this way is resumed by
//!   the next run: rustic writes the index of the packs already uploaded every 5 minutes, so
//!   that data is not sent again.
//! - The process lowers its own CPU and I/O priority when it was started without a unit.

use std::collections::BTreeMap;
use std::fmt::Display;
use std::io::{Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::atomic::{AtomicPtr, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use rustic_backend::BackendOptions;
use rustic_core::{
    BackupOptions, CheckOptions, ConfigOptions, Credentials, Excludes, KeepOptions, KeyOptions,
    LocalDestination, LocalSourceFilterOptions, LsOptions, OpenStatus, ParentOptions, PathList, Progress,
    ProgressBars, ProgressType, PruneOptions, ReadSubsetOption, Repository, RepositoryOptions,
    RestoreOptions, RusticProgress, SnapshotOptions,
};
use rustic_core::repofile::SnapshotFile;
mod zipstream;
// B1 (docs/backup/b1-work-packages.md): one module per package
/// Package C: change list between two versions (CSV too).
mod diff;
/// Package A: retention with the shared engine, protected / labelled versions.
mod retention;
/// Package B: rotating data verification with a time limit.
mod verify;
/// B3 package B: the destination's total and free space.
mod space;
/// B6 (part 2): search by name across the versions of a job.
mod find;
/// B6 (part 3): one path's versions (file history) and a restore test's sample.
mod history;
/// Browsing backups over SMB: the versions as a read-only FUSE filesystem.
mod mount;
/// What the engine leaves out without failing: unreadable files, metadata not restored.
mod unread;

use rynas_api_types::backup::{
    NodeEntry, RepoSpec, RepositoryKey, Retention, SnapshotEntry, SnapshotScope, SnapshotSummary, TestOutcome,
    WORKER_SNAPSHOT_MISSING, WorkerEvent, WorkerOp, WorkerRequest, WorkerSource, redact_secrets,
};

type Res<T> = Result<T, String>;

fn err(e: impl Display) -> String {
    e.to_string()
}

// ---- output ----

/// Secret values hidden from every line printed.
static SECRETS: OnceLock<Vec<String>> = OnceLock::new();
static OUT: Mutex<()> = Mutex::new(());

fn redact(text: &str) -> String {
    redact_secrets(text, SECRETS.get().map(Vec::as_slice).unwrap_or_default())
}

/// The event with its free texts redacted before serialization (a secret with `"` or `\`
/// would not match once escaped in JSON); the line is redacted again after.
fn scrub(ev: &WorkerEvent) -> WorkerEvent {
    match ev {
        WorkerEvent::Step { title } => WorkerEvent::Step { title: redact(title) },
        WorkerEvent::Log { text } => WorkerEvent::Log { text: redact(text) },
        WorkerEvent::Error { message } => WorkerEvent::Error {
            message: redact(message),
        },
        WorkerEvent::Checked { errors, warnings, read_bytes } => WorkerEvent::Checked {
            read_bytes: *read_bytes,
            errors: errors.iter().map(|e| redact(e)).collect(),
            warnings: warnings.iter().map(|e| redact(e)).collect(),
        },
        other => other.clone(),
    }
}

fn emit(ev: &WorkerEvent) {
    let line = serde_json::to_string(&scrub(ev)).unwrap_or_default();
    write_line(&redact(&line));
}

/// A changed secret file for rynasd: the only line that carries a secret, never redacted.
fn emit_secret(name: &str, content: &str) {
    let ev = WorkerEvent::SecretChanged {
        name: name.to_string(),
        content: content.to_string(),
    };
    write_line(&serde_json::to_string(&ev).unwrap_or_default());
}

/// The standard output carries data ([`WorkerOp::Stream`]): events go to stderr.
static RAW_STDOUT: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn write_line(line: &str) {
    let _g = OUT.lock();
    if RAW_STDOUT.load(Ordering::Relaxed) {
        let mut out = std::io::stderr().lock();
        let _ = writeln!(out, "{line}");
        let _ = out.flush();
        return;
    }
    let mut out = std::io::stdout().lock();
    let _ = writeln!(out, "{line}");
    let _ = out.flush();
}

fn log(text: impl Into<String>) {
    emit(&WorkerEvent::Log { text: text.into() });
}

/// rustic's progress, as `Step` and throttled `Progress` events.
#[derive(Debug)]
struct Bars;

#[derive(Debug)]
struct Bar {
    bytes: bool,
    total: AtomicU64,
    done: AtomicU64,
    last: Mutex<Instant>,
}

impl Bar {
    fn send(&self, force: bool) {
        let mut last = match self.last.lock() {
            Ok(l) => l,
            Err(p) => p.into_inner(),
        };
        if force || last.elapsed() >= Duration::from_millis(500) {
            *last = Instant::now();
            emit(&WorkerEvent::Progress {
                done: self.done.load(Ordering::Relaxed),
                total: self.total.load(Ordering::Relaxed),
                bytes: self.bytes,
            });
        }
    }
}

impl RusticProgress for Bar {
    fn is_hidden(&self) -> bool {
        false
    }
    fn set_length(&self, len: u64) {
        self.total.store(len, Ordering::Relaxed);
    }
    fn set_title(&self, title: &str) {
        if !title.is_empty() {
            emit(&WorkerEvent::Step {
                title: title.trim_end_matches('.').to_string(),
            });
        }
    }
    fn inc(&self, inc: u64) {
        self.done.fetch_add(inc, Ordering::Relaxed);
        self.send(false);
    }
    fn finish(&self) {
        if self.done.load(Ordering::Relaxed) > 0 {
            self.send(true);
        }
    }
}

impl ProgressBars for Bars {
    fn progress(&self, t: ProgressType, prefix: &str) -> Progress {
        let title = prefix.trim().trim_end_matches('.');
        if !title.is_empty() {
            emit(&WorkerEvent::Step {
                title: title.to_string(),
            });
        }
        Progress::new(Bar {
            bytes: matches!(t, ProgressType::Bytes),
            total: AtomicU64::new(0),
            done: AtomicU64::new(0),
            last: Mutex::new(Instant::now()),
        })
    }
}

// ---- repository ----

/// The private folder of the files a backend reads (removed on drop, and by the SIGINT
/// and SIGTERM handler).
struct Private {
    dir: PathBuf,
    /// Secret files a backend may rewrite (an rclone configuration with a refreshed
    /// token, `known_hosts` filled on first use): name → (path, content written).
    watched: Mutex<Vec<(String, PathBuf, String)>>,
}

/// Paths the signal handler removes: up to [`CLEAN_SLOTS`] files, then the folder.
const CLEAN_SLOTS: usize = 8;
static CLEAN: [AtomicPtr<libc::c_char>; CLEAN_SLOTS + 1] =
    [const { AtomicPtr::new(std::ptr::null_mut()) }; CLEAN_SLOTS + 1];

/// Remembers `p` for the signal handler (slot `CLEAN_SLOTS` is the folder itself).
fn clean_on_signal(slot: Option<usize>, p: &Path) {
    let Ok(c) = std::ffi::CString::new(p.as_os_str().as_encoded_bytes()) else {
        return;
    };
    let slot = match slot {
        Some(s) => s,
        None => match CLEAN[..CLEAN_SLOTS]
            .iter()
            .position(|a| a.load(Ordering::SeqCst).is_null())
        {
            Some(s) => s,
            None => return,
        },
    };
    // leaked on purpose: the handler may read it until the process ends
    CLEAN[slot].store(c.into_raw(), Ordering::SeqCst);
}

extern "C" fn on_signal(sig: libc::c_int) {
    // only async-signal-safe calls: unlink, rmdir, _exit
    for (i, a) in CLEAN.iter().enumerate() {
        let p = a.load(Ordering::SeqCst);
        if !p.is_null() {
            // SAFETY: a C string leaked by clean_on_signal, never freed
            unsafe {
                if i == CLEAN_SLOTS {
                    libc::rmdir(p);
                } else {
                    libc::unlink(p);
                }
            }
        }
    }
    // SAFETY: ends the process without running anything else
    unsafe { libc::_exit(128 + sig) };
}

fn install_signal_handlers() {
    for sig in [libc::SIGINT, libc::SIGTERM] {
        // SAFETY: a handler that only calls async-signal-safe functions
        unsafe {
            let mut sa: libc::sigaction = std::mem::zeroed();
            sa.sa_sigaction = on_signal as *const () as usize;
            libc::sigemptyset(&mut sa.sa_mask);
            libc::sigaction(sig, &sa, std::ptr::null_mut());
        }
    }
}

impl Private {
    fn new() -> Res<Self> {
        let base = std::env::var_os("RUNTIME_DIRECTORY")
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir);
        let dir = base.join(format!("rynas-backup-{}", std::process::id()));
        // a fresh folder, never one that is already there (a shared /tmp in direct runs)
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&dir)
            .map_err(|e| format!("{}: {e}", dir.display()))?;
        clean_on_signal(Some(CLEAN_SLOTS), &dir);
        Ok(Private {
            dir,
            watched: Mutex::new(Vec::new()),
        })
    }

    /// The watched files whose content changed: (name, new content).
    fn changed(&self) -> Vec<(String, String)> {
        let w = self.watched.lock().unwrap_or_else(|p| p.into_inner());
        w.iter()
            .filter_map(|(name, p, old)| {
                let now = std::fs::read_to_string(p).ok()?;
                (now != *old && !now.trim().is_empty()).then(|| (name.clone(), now))
            })
            .collect()
    }

    fn read(&self, name: &str) -> Option<String> {
        let w = self.watched.lock().unwrap_or_else(|p| p.into_inner());
        let (_, p, _) = w.iter().find(|(n, _, _)| n == name)?;
        std::fs::read_to_string(p).ok()
    }
}

impl Drop for Private {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn write_private(dir: &Path, name: &str, content: &str, mode: u32) -> Res<PathBuf> {
    let safe: String = name
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect();
    let p = dir.join(safe);
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode)
        .open(&p)
        .map_err(err)?;
    clean_on_signal(None, &p);
    f.write_all(content.as_bytes()).map_err(err)?;
    Ok(p)
}

/// `ssh` for OpenDAL's SFTP (the `openssh` crate runs `ssh` from `PATH`): no system or user
/// configuration (`-F none`), only the job's pinned host key file, key login only.
fn ssh_wrapper(dir: &Path, known_hosts: &Path) -> Res<()> {
    let kh = known_hosts.display().to_string();
    if kh.contains(['\'', '\n']) {
        return Err("unsupported private folder name".into());
    }
    let script = format!(
        "#!/bin/sh\nexec /usr/bin/ssh -F none -o 'UserKnownHostsFile={kh}' -o GlobalKnownHostsFile=/dev/null \
-o HashKnownHosts=no -o UpdateHostKeys=no -o IdentitiesOnly=yes -o PasswordAuthentication=no \
-o KbdInteractiveAuthentication=no -o ForwardAgent=no -o ClearAllForwardings=yes \"$@\"\n"
    );
    write_private(dir, "ssh", &script, 0o700)?;
    Ok(())
}

/// The backend options with the private files in place; environment names (upper case) are
/// set for the worker's children (rclone). `known_hosts` goes to the `ssh` wrapper.
fn backend_options(spec: &RepoSpec, private: &Private) -> Res<(BackendOptions, Vec<(String, String)>)> {
    let mut options = spec.options.clone();
    let mut env: Vec<(String, String)> = spec.env.clone().into_iter().collect();
    for (name, content) in &spec.files {
        let p = write_private(&private.dir, name, content, 0o600)?;
        if matches!(name.as_str(), "RCLONE_CONFIG" | "known_hosts") {
            private
                .watched
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .push((name.clone(), p.clone(), content.clone()));
        }
        if name == "known_hosts" {
            ssh_wrapper(&private.dir, &p)?;
            let path = std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".into());
            env.push(("PATH".into(), format!("{}:{path}", private.dir.display())));
            continue;
        }
        let p = p.display().to_string();
        if name.chars().all(|c| c.is_ascii_uppercase() || c == '_') {
            env.push((name.clone(), p));
        } else {
            options.insert(name.clone(), p);
        }
    }
    let be = BackendOptions::default()
        .repository(spec.repository.clone())
        .options(options);
    Ok((be, env))
}

fn repository(spec: &RepoSpec, private: &Private, cache: Option<&str>) -> Res<Repository<()>> {
    let (be, env) = backend_options(spec, private)?;
    for (k, v) in env {
        // SAFETY: set before any thread of this process starts (backends start theirs when
        // they are created, right below)
        unsafe { std::env::set_var(k, v) };
    }
    let backends = be.to_backends().map_err(err)?;
    // the job's persistent cache (index and tree packs: a run downloads only what is
    // new); none without one
    let opts = match cache {
        Some(c) => RepositoryOptions::default().cache_dir(PathBuf::from(c)),
        None => RepositoryOptions::default().no_cache(true),
    };
    Repository::new_with_progress(&opts, &backends, Bars).map_err(err)
}

fn credentials(spec: &RepoSpec) -> Credentials {
    Credentials::Password(spec.password.clone())
}

fn open(cx: &Cx) -> Res<Repository<OpenStatus>> {
    repository(cx.spec, cx.private, cx.cache)?
        .open(&credentials(cx.spec))
        .map_err(err)
}

/// Every key file of `repo` (B6), oldest first: `current` for the key it was opened with,
/// `in_use` for the keys one of `passwords` opens (one scrypt per key and password).
fn list_keys(repo: &Repository<OpenStatus>, passwords: &[String]) -> Res<Vec<RepositoryKey>> {
    use rustic_core::repofile::KeyFile;
    let current = repo.key_id().as_ref().map(|id| id.to_hex().to_string());
    let mut out = Vec::new();
    for k in repo.stream_files::<KeyFile>().map_err(err)? {
        let (id, file) = k.map_err(err)?;
        let id = id.to_hex().to_string();
        let in_use = passwords.iter().any(|p| file.key_from_password(p).is_ok());
        out.push(RepositoryKey {
            current: current.as_deref() == Some(id.as_str()),
            id,
            hostname: file.hostname.clone().unwrap_or_default(),
            username: file.username.clone().unwrap_or_default(),
            created_ms: file
                .created
                .as_ref()
                .and_then(|z| u64::try_from(z.timestamp().as_millisecond()).ok()),
            in_use,
        });
    }
    out.sort_by(|a, b| a.created_ms.cmp(&b.created_ms).then_with(|| a.id.cmp(&b.id)));
    Ok(out)
}

/// What every operation needs.
struct Cx<'a> {
    spec: &'a RepoSpec,
    private: &'a Private,
    cache: Option<&'a str>,
}

/// Whether a snapshot is the job's (tag) and, for `latest` and lists, this NAS' (host).
fn tag_ok(s: &SnapshotFile, scope: Option<&SnapshotScope>) -> bool {
    scope.is_none_or(|sc| s.tags.contains(&sc.tag))
}

/// Whether a snapshot is this NAS' ([`SnapshotScope::owns`]: its machine tag, or its host
/// for snapshots written before machine tags).
fn host_ok(s: &SnapshotFile, scope: Option<&SnapshotScope>) -> bool {
    scope.is_none_or(|sc| {
        let tags: Vec<String> = s.tags.iter().cloned().collect();
        sc.owns(&s.hostname, &tags)
    })
}

/// The parent of a backup of `as_path`: the latest snapshot in `scope` (the job's, this
/// NAS') recorded with that path alone. `None`: no parent, every file is read.
fn parent_in<'a>(all: &'a [SnapshotFile], scope: &SnapshotScope, as_path: &str) -> Option<&'a SnapshotFile> {
    all.iter()
        .filter(|s| tag_ok(s, Some(scope)) && host_ok(s, Some(scope)))
        .filter(|s| s.paths.iter().eq([as_path].iter().copied()))
        .max_by_key(|s| s.time.timestamp())
}

/// Snapshots with the job's tag and this NAS' host name that another NAS wrote (or that
/// this one wrote before its machine tag, after a reinstall): kept apart, said once.
fn others_named_alike(all: &[SnapshotFile], scope: &SnapshotScope) -> usize {
    all.iter()
        .filter(|s| tag_ok(s, Some(scope)) && s.hostname == scope.host && !host_ok(s, Some(scope)))
        .count()
}

/// `latest` resolved within the scope; an explicit id must carry the job's tag. A version
/// that is not there answers [`WORKER_SNAPSHOT_MISSING`] and the id, not the engine's text.
fn pick<S: rustic_core::Open>(
    repo: &Repository<S>,
    snapshot: &str,
    scope: Option<&SnapshotScope>,
) -> Res<SnapshotFile> {
    let missing = || format!("{WORKER_SNAPSHOT_MISSING}{snapshot}");
    let snap = match repo.get_snapshot_from_str(snapshot, |s| tag_ok(s, scope) && host_ok(s, scope)) {
        Ok(s) => s,
        Err(e) if snapshot_absent(repo, snapshot, &e.to_string()) => return Err(missing()),
        Err(e) => return Err(err(e)),
    };
    if !tag_ok(&snap, scope) {
        // another job's version: none of this job's
        return Err(missing());
    }
    Ok(snap)
}

/// The version `snapshot` is not in the repository (`e`: the engine's error looking it up):
/// `latest` without a version, an id that is not hexadecimal, or one no version's id starts
/// with. A repository that cannot be listed is not an answer (the error stays).
fn snapshot_absent<S>(repo: &Repository<S>, snapshot: &str, e: &str) -> bool {
    if snapshot.starts_with("latest") {
        return e.contains("No snapshots found");
    }
    if snapshot.is_empty() || !snapshot.bytes().all(|b| b.is_ascii_hexdigit()) {
        return true;
    }
    let want = snapshot.to_ascii_lowercase();
    match repo.list::<rustic_core::repofile::SnapshotId>() {
        Ok(mut ids) => !ids.any(|id| id.to_string().starts_with(&want)),
        Err(_) => false,
    }
}

fn ms(z: &rustic_core::jiff::Zoned) -> u64 {
    z.timestamp().as_millisecond().max(0) as u64
}

fn entry(s: &rustic_core::repofile::SnapshotFile) -> SnapshotEntry {
    SnapshotEntry {
        id: s.id.to_string(),
        time_ms: ms(&s.time),
        hostname: s.hostname.clone(),
        paths: s.paths.iter().cloned().collect(),
        tags: s.tags.iter().cloned().collect(),
        files: s.summary.as_ref().map(|x| x.total_files_processed),
        bytes: s.summary.as_ref().map(|x| x.total_bytes_processed),
        added_bytes: s.summary.as_ref().map(|x| x.data_added),
        // B1 run statistics (package C reads them)
        summary: s.summary.as_ref().map(|x| SnapshotSummary {
            files_new: x.files_new,
            files_changed: x.files_changed,
            files_unmodified: x.files_unmodified,
            dirs_new: x.dirs_new,
            dirs_changed: x.dirs_changed,
            dirs_unmodified: x.dirs_unmodified,
            data_added_bytes: x.data_added,
            data_added_packed_bytes: x.data_added_packed,
            total_files: x.total_files_processed,
            total_bytes: x.total_bytes_processed,
            backup_start_ms: ms(&x.backup_start),
            backup_end_ms: ms(&x.backup_end),
        }),
        // rustic's delete protection (delete-never, or delete-after still in the future)
        delete_protected: s.must_keep(&rustic_core::jiff::Zoned::now()),
    }
}

/// The access ACL a node was backed up with, when it has one.
fn access_acl(n: &rustic_core::repofile::Node) -> Option<Vec<rynas_api_types::backup_browse::AclEntry>> {
    n.meta
        .extended_attributes
        .iter()
        .find(|x| x.name == rynas_api_types::backup_browse::ACL_XATTR)
        .and_then(|x| x.value.as_deref())
        .and_then(rynas_api_types::backup_browse::parse_acl)
}

fn keep_options(r: &Retention) -> KeepOptions {
    let n = |v: u32| (v > 0).then_some(v as i32);
    KeepOptions::default()
        .keep_last(n(r.last))
        .keep_hourly(n(r.hourly))
        .keep_daily(n(r.daily))
        .keep_weekly(n(r.weekly))
        .keep_monthly(n(r.monthly))
        .keep_yearly(n(r.yearly))
}

/// Built-in excludes: recycle bins, snapshot folders, indexing folders, rynas' own
/// temporary snapshots.
const BUILTIN_EXCLUDES: &[&str] = &["#recycle", ".snapshots", "@eaDir", ".rynas-backup"];

fn backup_options(src: &WorkerSource, excludes: &[String]) -> BackupOptions {
    let globs: Vec<String> = BUILTIN_EXCLUDES
        .iter()
        .map(|s| s.to_string())
        .chain(excludes.iter().cloned())
        .chain(src.excludes.iter().cloned())
        .map(|g| format!("!{g}"))
        .collect();
    BackupOptions::default()
        .as_path(Some(PathBuf::from(&src.as_path)))
        .excludes(Excludes::default().globs(globs))
        .ignore_filter_opts(
            LocalSourceFilterOptions::default()
                .exclude_if_present(vec!["CACHEDIR.TAG".to_string(), ".nobackup".to_string()]),
        )
}

fn run(req: WorkerRequest, private: &Private) -> Res<WorkerEvent> {
    let cx = Cx {
        spec: &req.repo,
        private,
        cache: req.cache_dir.as_deref(),
    };
    let spec = cx.spec;
    match req.op {
        WorkerOp::Test => {
            let repo = repository(spec, private, None)?;
            let outcome = match repo.config_id().map_err(err)? {
                None => (TestOutcome::Empty, None),
                Some(_) => match repo.open(&credentials(spec)) {
                    Ok(r) => {
                        let n = r.get_all_snapshots().map_err(err)?.len() as u32;
                        (TestOutcome::Opens, Some(n))
                    }
                    // only a password that opens no key is "give its password": a keys/ folder
                    // that cannot be listed, a dropped connection or a refused read is a failed
                    // test with its own text
                    Err(e) if e.is_incorrect_password() => {
                        log(format!("open: {e}"));
                        (TestOutcome::Locked, None)
                    }
                    Err(e) => return Err(err(e)),
                },
            };
            let host_key = private
                .read("known_hosts")
                .filter(|k| !k.trim().is_empty());
            Ok(WorkerEvent::Test {
                outcome: outcome.0,
                snapshots: outcome.1,
                host_key,
            })
        }
        WorkerOp::Init => {
            let repo = repository(spec, private, cx.cache)?;
            if repo.config_id().map_err(err)?.is_some() {
                // must open with this password
                repo.open(&credentials(spec)).map_err(err)?;
                return Ok(WorkerEvent::Initialized { created: false });
            }
            // the restic-compatible profile: repository v2, default chunker and packs
            repo.init(
                &credentials(spec),
                &KeyOptions::default(),
                &ConfigOptions::default(),
            )
            .map_err(err)?;
            Ok(WorkerEvent::Initialized { created: true })
        }
        WorkerOp::Backup {
            sources,
            tags,
            host,
            excludes,
            scope,
        } => {
            let repo = open(&cx)?.to_indexed_ids().map_err(err)?;
            // the parents come from this NAS' snapshots of the job only: another NAS called
            // the same (same host and path) never lends its tree
            let all = match &scope {
                Some(sc) => {
                    let all = repo.get_all_snapshots().map_err(err)?;
                    let n = others_named_alike(&all, sc);
                    if n > 0 {
                        log(format!(
                            "{n} snapshots of this job carry the host name {} but were not written by this NAS: they are left out of its parents, lists and retention",
                            sc.host
                        ));
                    }
                    all
                }
                None => Vec::new(),
            };
            let mut last = None;
            let mut missing = Vec::new();
            for src in &sources {
                // the engine backs up a folder that is not there as an empty one, and that
                // empty version would let the retention expire the real ones
                let disk = match std::fs::metadata(&src.read) {
                    Ok(m) => m.dev(),
                    Err(e) => {
                        missing.push(format!("{}: {e}", src.as_path));
                        continue;
                    }
                };
                emit(&WorkerEvent::Step {
                    title: format!("backing up {}", src.as_path),
                });
                let mut so = SnapshotOptions::default().host(Some(host.clone()));
                so = so.add_tags(&tags.join(",")).map_err(err)?;
                let snap = so.to_snapshot().map_err(err)?;
                let source = PathList::from_iter([PathBuf::from(&src.read)])
                    .sanitize()
                    .map_err(err)?;
                let mut opts = backup_options(src, &excludes);
                if let Some(sc) = &scope {
                    opts = opts.parent_opts(match parent_in(&all, sc, &src.as_path) {
                        // a removable FAT/exFAT/NTFS source (issue #114): its ctime is no
                        // change time, so type + size + mtime decide. Inode numbers (new at
                        // each mount there) never count: rustic_core 0.13 compares them only
                        // when `ignore_inode` is set (the flag works the other way round), so
                        // it stays off.
                        Some(p) => ParentOptions::default()
                            .parents(vec![p.id.to_string()])
                            .ignore_ctime(src.ignore_ctime),
                        None => ParentOptions::default().force(true),
                    });
                }
                let snap = repo.backup(&opts, &source, snap).map_err(err)?;
                let e = entry(&snap);
                emit(&WorkerEvent::BackedUp {
                    snapshot: e.clone(),
                });
                last = Some(e);
                let (unread, gone) = unread::take_backup(&src.read, &src.as_path);
                if unread.count > 0 {
                    emit(&WorkerEvent::Unread {
                        as_path: src.as_path.clone(),
                        count: unread.count,
                        samples: unread.samples,
                    });
                }
                if gone.count > 0 {
                    log(format!("{}: {} item(s) deleted while the backup read the folder", src.as_path, gone.count));
                }
                // the whole folder went (a volume unmounted, a drive pulled out): what the
                // version misses was not deleted by anybody. A mount point left empty is
                // still a folder, on the disk below it
                match std::fs::metadata(&src.read) {
                    Ok(m) if m.dev() == disk => {}
                    Ok(_) => missing.push(format!("{}: its disk was unmounted during the backup", src.as_path)),
                    Err(e) => missing.push(format!("{}: {e}", src.as_path)),
                }
            }
            // the other sources are saved; the run fails, so nothing expires after it
            if !missing.is_empty() {
                return Err(format!("not backed up, the folder is not there: {}", missing.join("; ")));
            }
            Ok(WorkerEvent::BackedUp {
                snapshot: last.ok_or("no source")?,
            })
        }
        WorkerOp::Forget {
            scope,
            retention,
            dry_run,
            min_age_days,
        } => {
            if retention.is_empty() {
                return Err("no retention rule".into());
            }
            if scope.tag.is_empty() {
                return Err("forget needs the job's tag".into());
            }
            let repo = open(&cx)?;
            let all = repo.get_all_snapshots().map_err(err)?;
            // one group per host and path (each source of a job is its own snapshot
            // series; another NAS writing the same job name into this repository is never
            // counted against, nor deleted by, this one's retention)
            let mut groups: BTreeMap<(String, String), Vec<_>> = BTreeMap::new();
            for s in all
                .into_iter()
                .filter(|s| tag_ok(s, Some(&scope)) && host_ok(s, Some(&scope)))
            {
                groups
                    .entry((s.hostname.clone(), s.paths.to_string()))
                    .or_default()
                    .push(s);
            }
            let keep_opts = keep_options(&retention);
            let now = rustic_core::jiff::Zoned::now();
            let young_from = (now.timestamp().as_millisecond().max(0) as u64)
                .saturating_sub(u64::from(min_age_days) * 86_400_000);
            let (mut keep, mut remove, mut ids) = (Vec::new(), Vec::new(), Vec::new());
            for (_, snaps) in groups {
                for f in keep_opts.apply(snaps, &now).map_err(err)? {
                    if f.keep || (min_age_days > 0 && ms(&f.snapshot.time) >= young_from) {
                        keep.push(entry(&f.snapshot));
                    } else {
                        ids.push(f.snapshot.id);
                        remove.push(entry(&f.snapshot));
                    }
                }
            }
            if !dry_run && !ids.is_empty() {
                repo.delete_snapshots(&ids).map_err(err)?;
            }
            Ok(WorkerEvent::Forgot { keep, remove })
        }
        WorkerOp::Prune => {
            let repo = open(&cx)?;
            // never instant delete: packs are removed after 23 h (rustic #1946)
            let opts = PruneOptions::default();
            let plan = repo.prune_plan(&opts).map_err(err)?;
            let removed_packs = plan.stats.packs_to_delete.remove;
            let freed_bytes = plan.stats.size_to_delete.remove;
            repo.prune(&opts, plan).map_err(err)?;
            Ok(WorkerEvent::Pruned {
                removed_packs,
                freed_bytes,
            })
        }
        WorkerOp::Check {
            read_percent,
            slice,
        } => {
            let mut opts = CheckOptions::default();
            if let Some((n, m)) = slice.filter(|(n, m)| *m > 0 && *n >= 1 && n <= m) {
                opts = opts
                    .read_data(true)
                    .read_data_subset(ReadSubsetOption::IdSubSet((n, m)));
            } else if read_percent > 0 {
                let subset = if read_percent >= 100 {
                    ReadSubsetOption::All
                } else {
                    ReadSubsetOption::from_str(&format!("{read_percent}%")).map_err(err)?
                };
                opts = opts.read_data(true).read_data_subset(subset);
            }
            let (res, read_bytes) = verify::check_counting(&cx, opts)?;
            let (mut errors, mut warnings) = (Vec::new(), Vec::new());
            for (level, e) in &res.0 {
                if format!("{level:?}") == "Error" {
                    errors.push(e.to_string());
                } else {
                    warnings.push(e.to_string());
                }
            }
            Ok(WorkerEvent::Checked { errors, warnings, read_bytes })
        }
        WorkerOp::Snapshots { scope } => {
            // issue #114: a destination without a repository yet (a job that never ran
            // there: a new job, or one whose destination changed) has no versions, which is
            // not an error; its first run creates the repository. A repository there must
            // open (a wrong password stays an error), an unreachable one too.
            let repo = repository(spec, private, cx.cache)?;
            if repo.config_id().map_err(err)?.is_none() {
                return Ok(WorkerEvent::Snapshots { list: Vec::new() });
            }
            let repo = repo.open(&credentials(spec)).map_err(err)?;
            let mut list: Vec<SnapshotEntry> = repo
                .get_all_snapshots()
                .map_err(err)?
                .iter()
                .filter(|s| tag_ok(s, scope.as_ref()) && host_ok(s, scope.as_ref()))
                .map(entry)
                .collect();
            list.sort_by_key(|s| std::cmp::Reverse(s.time_ms));
            Ok(WorkerEvent::Snapshots { list })
        }
        WorkerOp::Ls {
            snapshot,
            path,
            scope,
        } => {
            let repo = open(&cx)?.to_indexed_ids().map_err(err)?;
            let path = clean(&path);
            let snap = pick(&repo, &snapshot, scope.as_ref())?;
            let node = repo.node_from_snapshot_and_path(&snap, &path).map_err(err)?;
            if !node.is_dir() {
                return Err(format!("{path} is not a folder"));
            }
            let tree = node.subtree.ok_or("no folder contents")?;
            let tree = repo.get_tree(&tree).map_err(err)?;
            let base = path.trim_end_matches('/');
            let list = tree
                .nodes
                .iter()
                .map(|n| {
                    let name = n.name().to_string_lossy().into_owned();
                    NodeEntry {
                        path: format!("{base}/{name}"),
                        name,
                        dir: n.is_dir(),
                        size: n.meta.size,
                        mtime_ms: n
                            .meta
                            .mtime
                            .as_ref()
                            .map(|t| t.as_millisecond().max(0) as u64),
                        special: !n.is_dir() && !n.is_file(),
                        uid: n.meta.uid,
                        gid: n.meta.gid,
                        // the repository keeps Go's file mode: its low 9 bits are the permissions
                        mode: n.meta.mode.map(|m| m & 0o777),
                        acl: access_acl(n),
                    }
                })
                .collect();
            Ok(WorkerEvent::Entries { list })
        }
        WorkerOp::Restore {
            snapshot,
            paths,
            target,
            scope,
        } => {
            let target = target.ok_or("a restore needs a target folder")?;
            // rynasd's staging folder: held open, written through its descriptor
            let held = staging_dir(&target)?;
            let shown = target.clone();
            let target = match &held {
                Some(d) => {
                    use std::os::fd::AsRawFd;
                    format!("/proc/self/fd/{}", d.as_raw_fd())
                }
                None => target,
            };
            let repo = open(&cx)?.to_indexed().map_err(err)?;
            let snap = pick(&repo, &snapshot, scope.as_ref())?;
            let paths = if paths.is_empty() {
                snap.paths.iter().cloned().collect()
            } else {
                paths
            };
            let opts = RestoreOptions::default();
            let (mut files, mut bytes) = (0, 0);
            for p in &paths {
                let p = clean(p);
                let node = repo.node_from_snapshot_and_path(&snap, &p).map_err(err)?;
                let dest = format!("{}/{}", target.trim_end_matches('/'), p.trim_start_matches('/'));
                emit(&WorkerEvent::Step {
                    title: format!("restoring {p} to {}/{}", shown.trim_end_matches('/'), p.trim_start_matches('/')),
                });
                let ls = repo.ls(&node, &LsOptions::default()).map_err(err)?;
                let dest = LocalDestination::new(&dest, true, !node.is_dir()).map_err(err)?;
                let plan = repo
                    .prepare_restore(&opts, ls.clone(), &dest, false)
                    .map_err(err)?;
                files += plan.stats.files.restore + plan.stats.files.modify;
                bytes += plan.restore_size;
                repo.restore(plan, &opts, ls, &dest).map_err(err)?;
            }
            drop(held);
            let meta = unread::take_metadata();
            if meta.count > 0 {
                log(format!(
                    "warning: {} item(s) restored without all of their owner, permissions, attributes or times (a disk that keeps none, or a refused change); the first: {}",
                    meta.count,
                    meta.samples.join("; ")
                ));
            }
            Ok(WorkerEvent::Restored { files, bytes })
        }
        WorkerOp::Dump {
            snapshot,
            path,
            out,
            max_bytes,
            scope,
        } => {
            let repo = open(&cx)?.to_indexed().map_err(err)?;
            let path = clean(&path);
            let snap = pick(&repo, &snapshot, scope.as_ref())?;
            let node = repo.node_from_snapshot_and_path(&snap, &path).map_err(err)?;
            if !node.is_file() {
                return Err(format!("{path} is not a file"));
            }
            if max_bytes > 0 && node.meta.size > max_bytes {
                return Err(format!(
                    "{TOO_LARGE} ({} bytes): restore it to a folder",
                    node.meta.size
                ));
            }
            let mut f = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW)
                .open(&out)
                .map_err(err)?;
            repo.dump(&node, &mut f).map_err(err)?;
            f.flush().map_err(err)?;
            Ok(WorkerEvent::Dumped {
                bytes: node.meta.size,
            })
        }
        WorkerOp::InitPc { chunk_mib } => {
            let repo = repository(spec, private, None)?;
            if repo.config_id().map_err(err)?.is_some() {
                repo.open(&credentials(spec)).map_err(err)?;
                return Ok(WorkerEvent::Initialized { created: false });
            }
            repo.init(&credentials(spec), &KeyOptions::default(), &pc_profile(chunk_mib))
                .map_err(err)?;
            Ok(WorkerEvent::Initialized { created: true })
        }
        WorkerOp::IndexInfo => {
            let repo = open(&cx)?;
            let info = repo.infos_index().map_err(err)?;
            let count = |v: &[rustic_core::BlobInfo], tree: bool| {
                v.iter()
                    .filter(|b| (format!("{:?}", b.blob_type) == "Tree") == tree)
                    .map(|b| b.count)
                    .sum::<u64>()
            };
            Ok(WorkerEvent::IndexInfo {
                data_blobs: count(&info.blobs, false) + count(&info.blobs_delete, false),
                tree_blobs: count(&info.blobs, true) + count(&info.blobs_delete, true),
                packs: info.packs.iter().map(|p| p.count).sum(),
                packs_delete: info.packs_delete.iter().map(|p| p.count).sum(),
            })
        }
        WorkerOp::AddKey { password, hostname } => {
            let repo = open(&cx)?;
            let mut opts = KeyOptions::default();
            if !hostname.is_empty() {
                opts = opts.hostname(Some(hostname));
            }
            let id = repo.add_key(&password, &opts).map_err(err)?;
            Ok(WorkerEvent::KeyAdded { id: id.to_hex().to_string() })
        }
        WorkerOp::RemoveKey { id } => {
            let repo = open(&cx)?;
            let id = rustic_core::repofile::KeyId::from_str(&id).map_err(err)?;
            repo.delete_key(&id).map_err(err)?;
            Ok(WorkerEvent::KeyRemoved)
        }
        WorkerOp::ListKeys { passwords } => {
            let repo = open(&cx)?;
            Ok(WorkerEvent::Keys {
                list: list_keys(&repo, &passwords)?,
            })
        }
        WorkerOp::AddLabelledKey {
            password,
            hostname,
            username,
        } => {
            let repo = open(&cx)?;
            let mut opts = KeyOptions::default().with_created(true);
            if !hostname.is_empty() {
                opts = opts.hostname(Some(hostname));
            }
            if !username.is_empty() {
                opts = opts.username(Some(username));
            }
            let id = repo.add_key(&password, &opts).map_err(err)?;
            Ok(WorkerEvent::KeyAdded { id: id.to_hex().to_string() })
        }
        WorkerOp::Stream {
            snapshot,
            paths,
            zip,
            scope,
        } => {
            let repo = open(&cx)?.to_indexed().map_err(err)?;
            let snap = pick(&repo, &snapshot, scope.as_ref())?;
            // the data on stdout (events go to stderr in this mode: see `RAW_STDOUT`)
            let mut w = std::io::BufWriter::with_capacity(1 << 20, std::io::stdout().lock());
            if !zip {
                let path = clean(paths.first().ok_or("no path")?);
                let node = repo.node_from_snapshot_and_path(&snap, &path).map_err(err)?;
                if !node.is_file() {
                    return Err(format!("{path} is not a file"));
                }
                // the size first (on stderr, flushed): rynasd sends it as Content-Length
                emit(&WorkerEvent::StreamSize { bytes: node.meta.size });
                repo.dump(&node, &mut w).map_err(err)?;
                w.flush().map_err(err)?;
                return Ok(WorkerEvent::Streamed { bytes: node.meta.size, files: 1 });
            }
            let mut z = zipstream::ZipStream::new(w);
            for p in &paths {
                let p = clean(p);
                let node = repo.node_from_snapshot_and_path(&snap, &p).map_err(err)?;
                // names inside the zip: relative to the parent of the chosen path
                let base = std::path::Path::new(&p)
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "root".into());
                let mtime = |n: &rustic_core::repofile::Node| {
                    n.meta.mtime.as_ref().map(|t| t.as_second()).unwrap_or(0)
                };
                if node.is_file() {
                    z.file(&base, mtime(&node), |mut w| repo.dump(&node, &mut w).map_err(err))?;
                    continue;
                }
                if !node.is_dir() {
                    continue;
                }
                z.dir(&base, mtime(&node))?;
                for item in repo.ls(&node, &LsOptions::default()).map_err(err)? {
                    let (rel, n) = item.map_err(err)?;
                    let name = format!("{base}/{}", rel.to_string_lossy());
                    if n.is_dir() {
                        z.dir(&name, mtime(&n))?;
                    } else if n.is_file() {
                        z.file(&name, mtime(&n), |mut w| repo.dump(&n, &mut w).map_err(err))?;
                    }
                }
            }
            let (files, bytes) = z.finish()?;
            Ok(WorkerEvent::Streamed { bytes, files })
        }
        // B1
        WorkerOp::Retain {
            scope,
            retention,
            dry_run,
            min_age_days,
            schedule_interval_s,
            before_run,
        } => retention::retain(&cx, &scope, &retention, dry_run, min_age_days, schedule_interval_s, before_run),
        WorkerOp::Reclaim { free_bytes } => retention::reclaim(&cx, free_bytes),
        WorkerOp::Tag {
            snapshot,
            protected,
            label,
            scope,
        } => retention::tag(&cx, &snapshot, protected, label.as_deref(), scope.as_ref()),
        WorkerOp::Verify {
            total,
            from,
            max,
            time_limit_s,
        } => verify::verify(&cx, total, from, max, time_limit_s),
        op @ WorkerOp::Diff { .. } => diff::diff(&cx, op),
        WorkerOp::Stats => {
            let repo = open(&cx)?;
            let infos = repo.infos_files().map_err(err)?;
            let (bytes, files) = infos
                .repo
                .iter()
                .fold((0, 0), |(b, f), i| (b + i.size, f + i.count));
            Ok(WorkerEvent::Stats { bytes, files })
        }
        WorkerOp::Space => space::measure(spec, private),
        WorkerOp::Find {
            pattern,
            max,
            time_limit_s,
            scope,
        } => find::find(&cx, &pattern, max, time_limit_s, scope.as_ref()),
        // B6 (part 3)
        WorkerOp::History { path, scope } => history::history(&cx, &path, scope.as_ref()),
        WorkerOp::Sample {
            snapshots,
            n,
            max_bytes,
            scope,
        } => history::sample(&cx, &snapshots, n, max_bytes, scope.as_ref()),
        // browsing backups over SMB
        WorkerOp::Mount {
            mountpoint,
            jobs,
            idle_s,
            allow_uids,
            allow_gids,
            tz,
        } => mount::run(private, mountpoint, jobs, idle_s, allow_uids, allow_gids, tz),
    }
}

/// The repository profile of PC backup groups (D-PCBACKUP, memory of maintenance):
/// - average chunk `chunk_mib` (the feature's setting, by default from the NAS' memory):
///   1 MiB is restic's own (512 KiB–8 MiB); 2 MiB (min 1, max 16) means about half the data
///   blobs, so half the index entries prune and check hold; files under 1 MiB are one blob
///   either way; the price is less dedup inside large files that change in small places (a
///   changed region rewrites ~2 MiB instead of ~1). Stock restic reads such a repository
///   (blobs are content addressed; it ignores the extra config fields) and would chunk its
///   own backups with its defaults;
/// - data packs of 64 MiB growing with the repository size up to 512 MiB (restic: 16 MiB
///   fixed, rustic: 32 MiB without limit): fewer pack files and pack index entries, and one
///   upload never larger than 512 MiB.
///
/// Existing repositories never change chunking (that would split the dedup in two).
fn pc_profile(chunk_mib: u8) -> ConfigOptions {
    use bytesize::ByteSize;
    let c = ConfigOptions::default();
    let c = if chunk_mib >= 2 {
        c.set_chunk_size(Some(ByteSize::mib(2)))
            .set_chunk_min_size(Some(ByteSize::mib(1)))
            .set_chunk_max_size(Some(ByteSize::mib(16)))
    } else {
        c
    };
    c.set_datapack_size(Some(ByteSize::mib(64)))
        .set_datapack_size_limit(Some(ByteSize::mib(512)))
}

/// The start of the error of a dump over its `max_bytes` (rynasd answers 409 on it).
const TOO_LARGE: &str = "the file is too large to download";

/// Whether the filesystem of the open `d` keeps Unix owners and modes (not FAT, exFAT, NTFS
/// or FUSE; rynasd `restic_backup.rs` `keeps_owners`).
// `f_type`'s type differs between architectures
#[allow(clippy::unnecessary_cast)]
fn keeps_owners(d: &std::fs::File) -> bool {
    use std::os::fd::AsRawFd;
    let mut st = std::mem::MaybeUninit::<libc::statfs>::zeroed();
    // SAFETY: fstatfs fills the struct on success
    if unsafe { libc::fstatfs(d.as_raw_fd(), st.as_mut_ptr()) } != 0 {
        return true;
    }
    // SAFETY: filled by the successful call above
    let t = unsafe { st.assume_init() }.f_type as i64;
    !matches!(t, 0x4d44 | 0x2011_bab0 | 0x5346_544e | 0x6573_5546)
}

/// The prefix of rynasd's restore staging folders (`restic_backup.rs` `Staging`).
const STAGING_PREFIX: &str = ".rynas-restore-";

/// A restore target that is one of rynasd's staging folders (its last name starts with
/// [`STAGING_PREFIX`]), opened and checked; `None` for any other target (the apps' restores).
///
/// The staging folder lies in a folder that share users may write: they may rename it and
/// put a symlink or a folder of their own under its name at any moment. So it is opened with
/// `O_NOFOLLOW` (a symlink in its place is refused), must be a folder of this process' user
/// with mode 0700 (only root makes those; a user's own folder in its place is refused), and
/// the restore then writes below `/proc/self/fd/N`: the very folder checked, wherever it is
/// renamed to meanwhile. Nothing can be planted inside it: only its owner can enter it.
fn staging_dir(target: &str) -> Res<Option<std::fs::File>> {
    let p = Path::new(target);
    if !p.file_name().is_some_and(|n| n.to_string_lossy().starts_with(STAGING_PREFIX)) {
        return Ok(None);
    }
    let d = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(p)
        .map_err(|e| format!("{target}: the staging folder cannot be opened safely: {e}"))?;
    let m = d.metadata().map_err(err)?;
    // SAFETY: no arguments, cannot fail
    let me = unsafe { libc::geteuid() };
    // FAT, exFAT, NTFS and FUSE disks show the mount's owner and mask on every entry: there
    // only the folder itself (no symlink) is checked
    if !m.is_dir() || (keeps_owners(&d) && (m.uid() != me || m.mode() & 0o7777 != 0o700)) {
        return Err(format!("{target}: not the staging folder rynas made (replaced meanwhile?): not restored"));
    }
    Ok(Some(d))
}

/// `/a/b/` → `/a/b`; always absolute.
fn clean(p: &str) -> String {
    let t = p.trim().trim_end_matches('/');
    if t.is_empty() {
        "/".into()
    } else if t.starts_with('/') {
        t.into()
    } else {
        format!("/{t}")
    }
}

/// Nice 19 and the idle I/O class, when no unit has set them already.
fn lower_priority() {
    // SAFETY: plain system calls on this process
    unsafe {
        if libc::getpriority(libc::PRIO_PROCESS, 0) < 19 {
            libc::setpriority(libc::PRIO_PROCESS, 0, 19);
        }
        // ioprio_set(IOPRIO_WHO_PROCESS, 0, IOPRIO_CLASS_IDLE << 13)
        libc::syscall(libc::SYS_ioprio_set, 1, 0, 3 << 13);
    }
}

fn main() {
    if std::env::args().nth(1).as_deref() == Some("--version") {
        println!("rynas-backup-worker {}", env!("CARGO_PKG_VERSION"));
        return;
    }
    lower_priority();
    let mut input = String::new();
    if let Err(e) = std::io::stdin().take(4 << 20).read_to_string(&mut input) {
        emit(&WorkerEvent::Error {
            message: format!("reading the request: {e}"),
        });
        std::process::exit(2);
    }
    let req: WorkerRequest = match serde_json::from_str(&input) {
        Ok(r) => r,
        Err(e) => {
            emit(&WorkerEvent::Error {
                message: format!("invalid request: {e}"),
            });
            std::process::exit(2);
        }
    };
    // the passwords of the operation itself too (a new key's, the other jobs' of `list_keys`)
    let mut secrets = req.repo.secret_values();
    match &req.op {
        WorkerOp::AddKey { password, .. } | WorkerOp::AddLabelledKey { password, .. } => secrets.push(password.clone()),
        WorkerOp::ListKeys { passwords } => secrets.extend(passwords.iter().cloned()),
        WorkerOp::Mount { jobs, .. } => secrets.extend(jobs.iter().flat_map(|j| j.repo.secret_values())),
        _ => {}
    }
    secrets.retain(|s| !s.is_empty());
    let _ = SECRETS.set(secrets);
    if matches!(req.op, WorkerOp::Stream { .. } | WorkerOp::Diff { csv: true, .. }) {
        RAW_STDOUT.store(true, Ordering::Relaxed);
    }
    install_signal_handlers();
    unread::install();
    let private = match Private::new() {
        Ok(p) => p,
        Err(e) => {
            emit(&WorkerEvent::Error { message: e });
            std::process::exit(1);
        }
    };
    let res = run(req, &private);
    // a backend that rewrote a secret file (rclone's refreshed token, a host key learned
    // on first use): rynasd seals the new content, also when the operation failed
    for (name, content) in private.changed() {
        emit_secret(&name, &content);
    }
    drop(private);
    match res {
        Ok(ev) => emit(&ev),
        Err(e) => {
            emit(&WorkerEvent::Error { message: e });
            std::process::exit(1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn small_helpers() {
        assert_eq!(clean("a/b/"), "/a/b");
        assert_eq!(clean(""), "/");
        let _ = SECRETS.set(vec!["hun\"ter".into(), "ab".into()]);
        assert_eq!(redact("x hun\"ter y ab"), "x *** y ***");
        // redacted before serialization: the escaped form never reaches the line
        let ev = scrub(&WorkerEvent::Error {
            message: "bad hun\"ter".into(),
        });
        assert_eq!(ev, WorkerEvent::Error { message: "bad ***".into() });
    }

    #[test]
    fn staging_folders_are_checked_and_followed_by_descriptor() {
        use std::os::fd::AsRawFd;
        use std::os::unix::fs::PermissionsExt;
        let t = tempfile::tempdir().unwrap();
        let share = t.path().join("share");
        let elsewhere = t.path().join("etc");
        std::fs::create_dir_all(&share).unwrap();
        std::fs::create_dir_all(&elsewhere).unwrap();
        // any other target: left to the caller
        assert!(staging_dir(&share.display().to_string()).unwrap().is_none());
        let st = share.join(".rynas-restore-1-0");
        std::fs::DirBuilder::new().mode(0o700).create(&st).unwrap();
        let s = st.display().to_string();
        // a symlink in its place, or a folder with another mode, is refused
        std::fs::rename(&st, share.join("moved")).unwrap();
        std::os::unix::fs::symlink(&elsewhere, &st).unwrap();
        assert!(staging_dir(&s).is_err());
        std::fs::remove_file(&st).unwrap();
        std::fs::create_dir(&st).unwrap();
        std::fs::set_permissions(&st, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(staging_dir(&s).is_err());
        std::fs::remove_dir(&st).unwrap();
        std::fs::rename(share.join("moved"), &st).unwrap();
        let d = staging_dir(&s).unwrap().unwrap();
        // swapped after the check: the writes still land in the folder checked
        std::fs::rename(&st, share.join("renamed")).unwrap();
        std::os::unix::fs::symlink(&elsewhere, &st).unwrap();
        let via = format!("/proc/self/fd/{}/a/b.txt", d.as_raw_fd());
        std::fs::create_dir_all(Path::new(&via).parent().unwrap()).unwrap();
        std::fs::write(&via, "x").unwrap();
        assert_eq!(std::fs::read_to_string(share.join("renamed/a/b.txt")).unwrap(), "x");
        assert_eq!(std::fs::read_dir(&elsewhere).unwrap().count(), 0);
    }

    #[test]
    fn private_files_and_ssh_wrapper() {
        use std::os::unix::fs::PermissionsExt;
        let p = Private::new().unwrap();
        let spec = RepoSpec {
            repository: "opendal:sftp".into(),
            password: "pw".into(),
            files: [
                ("known_hosts".to_string(), String::new()),
                ("key".to_string(), "PRIVATE".to_string()),
            ]
            .into_iter()
            .collect(),
            ..Default::default()
        };
        let (_, env) = backend_options(&spec, &p).unwrap();
        let path = env.iter().find(|(k, _)| k == "PATH").unwrap();
        assert!(path.1.starts_with(&p.dir.display().to_string()));
        let wrapper = std::fs::read_to_string(p.dir.join("ssh")).unwrap();
        assert!(wrapper.contains("-F none"));
        assert!(wrapper.contains(&format!("UserKnownHostsFile={}/known_hosts", p.dir.display())));
        let mode = std::fs::metadata(p.dir.join("key")).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        // a host key learned on first use is reported
        assert!(p.changed().is_empty());
        std::fs::write(p.dir.join("known_hosts"), "nas2 ssh-ed25519 AAAA\n").unwrap();
        assert_eq!(p.changed(), vec![("known_hosts".into(), "nas2 ssh-ed25519 AAAA\n".into())]);
        let dir = p.dir.clone();
        drop(p);
        assert!(!dir.exists());
    }
}
