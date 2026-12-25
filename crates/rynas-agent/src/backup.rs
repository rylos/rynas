//! One backup run: a consistent view of every filesystem, one version in the NAS' repository.
//!
//! 1. The manifest is written into the root filesystem (so the version carries it).
//! 2. Per filesystem: btrfs → read-only snapshots of the mounted and nested subvolumes; LVM →
//!    a snapshot mounted read-only; ext2/3/4, XFS → read hot (files changed meanwhile are
//!    listed) or, with the plan's `freeze`, frozen for the whole run with a watchdog that
//!    thaws at `freeze_max_secs`; the ESP (vfat) as files.
//! 3. In a private mount namespace (this process only; gone when it ends) a tree is put
//!    together under `/run/rynas-agent/stage` with every source bound at its own mount point,
//!    read-only, and backed up as `/` in one snapshot tagged `rynas-pc` and `pc-<device>`.
//! 4. Thaw, unmount, snapshots removed; the report goes to the NAS.
//!
//! Nothing is written to a frozen filesystem: no repository cache when its filesystem is one
//! of them, no state, log lines kept in memory until the thaw.

use std::collections::BTreeMap;
use std::ffi::CString;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rustic_core::{
    BackupOptions, Credentials, Excludes, LocalSourceFilterOptions, PathList, Progress, ProgressBars, ProgressType,
    Repository, RepositoryOptions, RusticProgress, SnapshotOptions,
};
use rynas_api_types::pcagent::*;
use rynas_api_types::scheduler::RunTrigger;

use crate::http::Client;
use crate::mounts::{self, Mount};
use crate::state::{State, now_ms};
use crate::{btrfs, freeze, lvm, manifest, probe, unread};

const STAGE: &str = "/run/rynas-agent/stage";
const CACHE: &str = "/var/cache/rynas-agent";

/// The agent's own excludes (anchored ones are paths of the PC).
pub const BUILTIN_EXCLUDES: &[&str] = &[
    "/proc/*",
    "/sys/*",
    "/dev/*",
    "/run/*",
    "/tmp/*",
    "/var/tmp/*",
    "/var/cache/*",
    "/var/lib/docker/*",
    "/var/lib/containers/*",
    "/var/lib/systemd/coredump/*",
    "/swapfile",
    "/swap/*",
    "/home/*/.cache/*",
    "/root/.cache/*",
    ".rynas-snap",
];

/// A folder holding one of these files is left out of the backup with all it holds.
const EXCLUDE_IF_PRESENT: [&str; 2] = ["CACHEDIR.TAG", ".nobackup"];

// ------------------------------------------------------------------ log kept while frozen

static QUIET: AtomicBool = AtomicBool::new(false);
static HELD: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// A line for the terminal or the journal; held in memory while a filesystem is frozen.
pub fn say(line: impl Into<String>) {
    let line = line.into();
    if QUIET.load(Ordering::SeqCst) {
        if let Ok(mut h) = HELD.lock() {
            h.push(line);
        }
    } else {
        eprintln!("{line}");
    }
}

fn speak_again() {
    QUIET.store(false, Ordering::SeqCst);
    if let Ok(mut h) = HELD.lock() {
        for l in h.drain(..) {
            eprintln!("{l}");
        }
    }
}

// ------------------------------------------------------------------ progress

#[derive(Default)]
pub struct Counters {
    pub bytes_done: AtomicU64,
    pub bytes_total: AtomicU64,
    pub files_done: AtomicU64,
    pub phase: Mutex<AgentPhase>,
    /// What is happening now, for the console (the btrfs method: the subvolume being sent).
    pub message: Mutex<Option<String>>,
    /// The same as `message` in fields (the btrfs method's current subvolume).
    pub step: Mutex<Option<BtrfsStep>>,
}

#[derive(Clone)]
struct Bars(Arc<Counters>);

impl std::fmt::Debug for Bars {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Bars")
    }
}

#[derive(Debug)]
struct Bar {
    bytes: bool,
    counters: Arc<CountersRef>,
}

#[derive(Debug)]
struct CountersRef(*const Counters);
// SAFETY: points into an Arc<Counters> kept alive by `Bars` for the whole backup
unsafe impl Send for CountersRef {}
unsafe impl Sync for CountersRef {}

impl Bar {
    fn c(&self) -> &Counters {
        // SAFETY: see CountersRef
        unsafe { &*self.counters.0 }
    }
}

impl RusticProgress for Bar {
    fn is_hidden(&self) -> bool {
        false
    }
    fn set_length(&self, len: u64) {
        if self.bytes {
            self.c().bytes_total.store(len, Ordering::Relaxed);
        }
    }
    fn set_title(&self, _title: &str) {}
    fn inc(&self, inc: u64) {
        if self.bytes {
            self.c().bytes_done.fetch_add(inc, Ordering::Relaxed);
        } else {
            self.c().files_done.fetch_add(inc, Ordering::Relaxed);
        }
    }
    fn finish(&self) {}
}

impl ProgressBars for Bars {
    fn progress(&self, t: ProgressType, _prefix: &str) -> Progress {
        Progress::new(Bar {
            bytes: matches!(t, ProgressType::Bytes),
            counters: Arc::new(CountersRef(Arc::as_ptr(&self.0))),
        })
    }
}

// ------------------------------------------------------------------ mount namespace

fn cstr(p: &Path) -> CString {
    CString::new(p.as_os_str().as_encoded_bytes()).unwrap_or_default()
}

/// This process gets mounts of its own (call before any thread starts).
pub fn private_mounts() -> Result<(), String> {
    // SAFETY: plain syscalls; nothing else runs yet
    unsafe {
        if libc::unshare(libc::CLONE_NEWNS) != 0 {
            return Err(format!("unshare: {}", std::io::Error::last_os_error()));
        }
        let root = cstr(Path::new("/"));
        if libc::mount(std::ptr::null(), root.as_ptr(), std::ptr::null(), libc::MS_REC | libc::MS_PRIVATE, std::ptr::null()) != 0 {
            return Err(format!("mount --make-rprivate /: {}", std::io::Error::last_os_error()));
        }
    }
    Ok(())
}

fn mount_raw(src: Option<&Path>, dst: &Path, fstype: Option<&str>, flags: libc::c_ulong, data: Option<&str>) -> Result<(), String> {
    let s = src.map(cstr);
    let d = cstr(dst);
    let t = fstype.map(|t| CString::new(t).unwrap_or_default());
    let o = data.map(|o| CString::new(o).unwrap_or_default());
    // SAFETY: valid C strings or null
    let r = unsafe {
        libc::mount(
            s.as_ref().map_or(std::ptr::null(), |c| c.as_ptr()),
            d.as_ptr(),
            t.as_ref().map_or(std::ptr::null(), |c| c.as_ptr()),
            flags,
            o.as_ref().map_or(std::ptr::null(), |c| c.as_ptr().cast()),
        )
    };
    if r != 0 {
        return Err(format!("mount {} on {}: {}", src.map(|p| p.display().to_string()).unwrap_or_default(), dst.display(), std::io::Error::last_os_error()));
    }
    Ok(())
}

/// `src` bound read-only at `dst` (not recursive: only that filesystem).
fn bind_ro(src: &Path, dst: &Path) -> Result<(), String> {
    mount_raw(Some(src), dst, None, libc::MS_BIND, None)?;
    mount_raw(None, dst, None, libc::MS_REMOUNT | libc::MS_BIND | libc::MS_RDONLY, None)
}

fn umount_lazy(p: &Path) {
    let c = cstr(p);
    // SAFETY: valid C string
    unsafe {
        libc::umount2(c.as_ptr(), libc::MNT_DETACH);
    }
}

/// `rel` below the mount point `mount` (`/` and `var` → `/var`; an empty `rel`: the mount).
fn below(mount: &str, rel: &str) -> String {
    if rel.is_empty() { mount.to_string() } else { format!("{}/{rel}", mount.trim_end_matches('/')) }
}

fn stage_path(path: &str) -> PathBuf {
    if path == "/" { PathBuf::from(STAGE) } else { Path::new(STAGE).join(path.trim_start_matches('/')) }
}

// ------------------------------------------------------------------ the run

/// How one mount point is read in this run, and what to release afterwards.
struct Source {
    mount: Mount,
    method: CaptureMethod,
    /// What is bound at the mount point (a snapshot, or the live path).
    read: PathBuf,
    /// Nested btrfs subvolume snapshots: (path below the mount, snapshot).
    nested: Vec<(String, PathBuf)>,
    snaps: Vec<PathBuf>,
    lvm: Option<lvm::Snap>,
    note: Option<CaptureNote>,
    /// What of it is missing from the version: (path, `<path>: <why>`).
    left_out: Vec<(String, String)>,
}

fn lvm_of(m: &Mount) -> Option<(String, String)> {
    let b = probe::block_of_devnum(&m.dev)?;
    if !b.dm_uuid.as_deref().is_some_and(|u| u.starts_with("LVM-")) {
        return None;
    }
    let (vg, lv) = manifest::split_lvm_name(&b.dm_name?);
    (!lv.is_empty()).then_some((vg, lv))
}

/// Leftovers of an interrupted run: frozen filesystems, snapshots, LVM snapshots.
pub fn cleanup_leftovers() {
    // before the lock (a frozen root would block it); a run still frozen is left alone
    freeze::thaw_leftovers();
    // the snapshots of a run in progress (the service's child, a backup in a terminal) are
    // not leftovers: that run holds the lock
    let Ok(_lock) = manifest::lock(Path::new("/"), Duration::ZERO) else { return };
    for m in mounts::backup_mounts(&mounts::read()) {
        if m.fstype == "btrfs" {
            btrfs::cleanup_leftovers(Path::new(&m.path));
        }
    }
    if Path::new("/sbin/lvm").exists() || Path::new("/usr/sbin/lvm").exists() {
        lvm::cleanup_leftovers();
    }
}

/// `at`, inside the filesystem mounted at `mount`, is covered by another mount: what is
/// under it cannot be reached, nor excluded without excluding what covers it.
fn covered(all: &[Mount], mount: &str, at: &str) -> bool {
    all.iter().any(|o| o.path != mount && mounts::under(mount, &o.path) && mounts::under(&o.path, at))
}

/// `all`: every mount, `mounts` those to back up.
fn prepare(mounts: &[Mount], all: &[Mount], plan: &PcPlan, run: &str) -> Vec<Source> {
    let mut out = Vec::new();
    for m in mounts {
        let mut s = Source {
            mount: m.clone(),
            method: CaptureMethod::Hot,
            read: PathBuf::from(&m.path),
            nested: Vec::new(),
            snaps: Vec::new(),
            lvm: None,
            note: None,
            left_out: Vec::new(),
        };
        match m.fstype.as_str() {
            "btrfs" => match btrfs::snapshot(Path::new(&m.path), Path::new(&m.path), run) {
                Ok(snap) => {
                    s.method = CaptureMethod::BtrfsSnapshot;
                    s.read = snap.clone();
                    s.snaps.push(snap);
                    let (nested, unlisted) = btrfs::nested_checked(Path::new(&m.path), 6, &|rel| !btrfs::excluded_subvolume(rel))
                        .unwrap_or_else(|e| (Vec::new(), vec![(String::new(), e)]));
                    for (rel, e) in unlisted {
                        let at = below(&m.path, &rel);
                        say(format!("{at}: its nested subvolumes cannot be listed ({e}); left out"));
                        if !covered(all, &m.path, &at) {
                            let line = format!("{at}: nested subvolumes not listed: {e}");
                            s.left_out.push((at, line));
                        }
                    }
                    for (i, (rel, _)) in nested.into_iter().enumerate() {
                        if btrfs::excluded_subvolume(&rel) {
                            continue;
                        }
                        match btrfs::snapshot(&Path::new(&m.path).join(&rel), Path::new(&m.path), &format!("{run}-n{i}")) {
                            Ok(n) => {
                                s.snaps.push(n.clone());
                                s.nested.push((rel, n));
                            }
                            Err(e) => {
                                let at = below(&m.path, &rel);
                                say(format!("{at}: no snapshot ({e}); left out"));
                                if !covered(all, &m.path, &at) {
                                    let line = format!("{at}: {e}");
                                    s.left_out.push((at, line));
                                }
                            }
                        }
                    }
                }
                Err(e) => {
                    say(format!("{}: no snapshot ({e}); read in use", m.path));
                    s.note = Some(CaptureNote::BtrfsFailed { error: e });
                }
            },
            "vfat" => s.method = CaptureMethod::Files,
            _ => {
                if let Some((vg, lv)) = lvm_of(m) {
                    match lvm::snapshot(&vg, &lv) {
                        Ok(snap) => {
                            s.method = CaptureMethod::LvmSnapshot;
                            s.lvm = Some(snap);
                        }
                        Err(e) => {
                            say(format!("{}: no LVM snapshot ({e})", m.path));
                            s.note = Some(match e {
                                lvm::SnapError::NoSpace => CaptureNote::LvmNoSpace { vg: vg.clone(), lv: lv.clone() },
                                lvm::SnapError::Failed(error) => CaptureNote::LvmFailed { error },
                            });
                        }
                    }
                }
                if s.method == CaptureMethod::Hot && plan.freeze == FreezeMode::Freeze {
                    s.method = CaptureMethod::Frozen;
                }
            }
        }
        out.push(s);
    }
    out
}

/// Binds every source at its mount point below the stage, parents first.
fn build_stage(sources: &mut [Source]) -> Result<(), String> {
    std::fs::create_dir_all(STAGE).map_err(|e| format!("{STAGE}: {e}"))?;
    mount_raw(Some(Path::new("tmpfs")), Path::new(STAGE), Some("tmpfs"), 0, Some("mode=0700,size=1m"))?;
    sources.sort_by_key(|s| s.mount.path.matches('/').count() + usize::from(s.mount.path != "/"));
    for s in sources.iter_mut() {
        let dst = stage_path(&s.mount.path);
        if !dst.is_dir() {
            s.method = CaptureMethod::Skipped;
            s.note = Some(CaptureNote::MountPointMissing);
            say(format!("{}: left out ({})", s.mount.path, CaptureNote::MountPointMissing.text()));
            continue;
        }
        if let Some(l) = &s.lvm {
            let opts = if s.mount.fstype == "xfs" { "ro,nouuid" } else { "ro" };
            if let Err(e) = mount_raw(Some(Path::new(&l.dev)), &dst, Some(&s.mount.fstype), libc::MS_RDONLY, Some(opts)) {
                say(format!("{}: the LVM snapshot does not mount ({e}); read in use", s.mount.path));
                l.remove();
                s.lvm = None;
                s.method = CaptureMethod::Hot;
                s.note = Some(CaptureNote::LvmFailed { error: e });
            } else {
                continue;
            }
        }
        let src = if s.method == CaptureMethod::BtrfsSnapshot { s.read.clone() } else { PathBuf::from(&s.mount.path) };
        bind_ro(&src, &dst)?;
        for (rel, snap) in &s.nested {
            let d = dst.join(rel);
            if d.is_dir() {
                bind_ro(snap, &d)?;
            }
        }
    }
    Ok(())
}

fn teardown(sources: &mut [Source]) {
    // the deepest first
    let mut paths: Vec<PathBuf> = Vec::new();
    for s in sources.iter() {
        let dst = stage_path(&s.mount.path);
        for (rel, _) in &s.nested {
            paths.push(dst.join(rel));
        }
        paths.push(dst);
    }
    paths.sort_by_key(|p| std::cmp::Reverse(p.as_os_str().len()));
    for p in &paths {
        umount_lazy(p);
    }
    umount_lazy(Path::new(STAGE));
    for s in sources.iter_mut() {
        for snap in s.snaps.iter().rev() {
            if let Err(e) = btrfs::delete(snap) {
                say(e);
            }
        }
        if let Some(parent) = s.snaps.first().and_then(|p| p.parent()) {
            let _ = std::fs::remove_dir(parent);
        }
        if let Some(l) = s.lvm.take() {
            l.remove();
        }
    }
}

/// Globs for rustic: anchored ones moved below the stage.
fn excludes(plan: &PcPlan) -> Vec<String> {
    exclude_globs(plan, STAGE)
}

/// The agent's and the plan's excludes as rustic's globs (a leading `!` excludes), anchored
/// ones below `root`: [`STAGE`] for the backup, `""` for the PC's own paths (what the backup
/// skipped is not listed as changed while read).
fn exclude_globs(plan: &PcPlan, root: &str) -> Vec<String> {
    let mut v: Vec<String> = BUILTIN_EXCLUDES.iter().map(|s| s.to_string()).collect();
    // swap files
    for l in std::fs::read_to_string("/proc/swaps").unwrap_or_default().lines().skip(1) {
        let mut it = l.split_whitespace();
        if let (Some(p), Some("file")) = (it.next(), it.next()) {
            v.push(mounts::unescape(p));
        }
    }
    v.extend(plan.excludes.iter().cloned());
    v.into_iter()
        .map(|g| {
            let neg = g.starts_with('!');
            let body = g.trim_start_matches('!');
            let anchored = if body.starts_with('/') { format!("{root}{body}") } else { body.to_string() };
            // rustic's globs exclude with a leading `!`
            if neg { anchored } else { format!("!{anchored}") }
        })
        .collect()
}

/// The lines of the subvolumes left out, (path, line), without those the excludes leave out
/// anyway (themselves, a folder above them, or all they hold): the NAS removes no old version
/// while a backup misses something, and excluding it must end that.
fn missed(left_out: impl Iterator<Item = (String, String)>, excluded: &dyn Fn(&Path, bool) -> bool) -> Vec<String> {
    left_out
        .filter(|(at, _)| {
            let at = Path::new(at);
            !at.ancestors().any(|p| excluded(p, true)) && !holds_only_excluded(at, excluded)
        })
        .map(|(_, line)| line)
        .collect()
}

/// The folder has something in it, all of it excluded: the subvolume made for the swap file
/// alone (`/swap`), which btrfs refuses to snapshot while the file is in use, at every run.
fn holds_only_excluded(at: &Path, excluded: &dyn Fn(&Path, bool) -> bool) -> bool {
    let Ok(entries) = std::fs::read_dir(at) else { return false };
    let mut some = false;
    for e in entries {
        let Ok(e) = e else { return false };
        if !excluded(&e.path(), e.file_type().is_ok_and(|t| t.is_dir())) {
            return false;
        }
        some = true;
    }
    some
}

/// Files of hot-read filesystems changed since `since` (seconds), up to `max` names, at most
/// `budget` of walking. Like the backup's own walk it neither lists nor enters what the backup
/// skipped: the paths under `skip`, those `excluded` says (path, is a folder), and the folders
/// holding one of [`EXCLUDE_IF_PRESENT`].
fn changed_since(roots: &[String], skip: &[String], excluded: &dyn Fn(&Path, bool) -> bool, since: i64, max: usize, budget: Duration) -> (Vec<String>, u64) {
    use std::os::unix::fs::MetadataExt;
    let start = Instant::now();
    let mut names = Vec::new();
    let mut count = 0u64;
    for root in roots {
        let dev = std::fs::symlink_metadata(root).map(|m| m.dev()).unwrap_or(0);
        let mut stack = vec![PathBuf::from(root)];
        while let Some(d) = stack.pop() {
            if start.elapsed() > budget {
                return (names, count);
            }
            let Ok(rd) = std::fs::read_dir(&d) else { continue };
            for e in rd.flatten() {
                let p = e.path();
                let Ok(m) = e.metadata() else { continue };
                if m.dev() != dev {
                    continue;
                }
                let ps = p.to_string_lossy();
                if skip.iter().any(|s| ps == s.as_str() || ps.starts_with(&format!("{s}/"))) {
                    continue;
                }
                if excluded(&p, m.is_dir()) {
                    continue;
                }
                if m.is_dir() {
                    if !EXCLUDE_IF_PRESENT.iter().any(|f| p.join(f).exists()) {
                        stack.push(p);
                    }
                } else if m.is_file() && m.ctime() >= since {
                    count += 1;
                    if names.len() < max {
                        names.push(ps.into_owned());
                    }
                }
            }
        }
    }
    (names, count)
}

/// Reports progress every 2 s until `stop`.
fn reporter(client: Arc<Client>, run_id: String, c: Arc<Counters>, stop: Arc<AtomicBool>) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        while !stop.load(Ordering::SeqCst) {
            let phase = c.phase.lock().map(|p| *p).unwrap_or_default();
            let s = AgentStatus {
                run_id: run_id.clone(),
                phase,
                bytes_done: c.bytes_done.load(Ordering::Relaxed),
                bytes_total: c.bytes_total.load(Ordering::Relaxed),
                files_done: c.files_done.load(Ordering::Relaxed),
                files_total: 0,
                message: c.message.lock().ok().and_then(|m| m.clone()),
                btrfs: c.step.lock().ok().and_then(|m| m.clone()),
            };
            let _: Result<serde_json::Value, String> = client.post_json("/api/v1/pcbackup/agent/status", &s);
            for _ in 0..20 {
                if stop.load(Ordering::SeqCst) {
                    return;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
        }
    })
}

pub fn client_of(st: &State) -> Result<Arc<Client>, String> {
    crate::trust::client(st).map(Arc::new)
}

/// One backup, start to report. `private_mounts` must have run already (the caller does it
/// first thing, before any thread).
pub fn run(st: &State, trigger: RunTrigger) -> PcRun {
    let started_ms = now_ms();
    let run_id = format!("run-{started_ms}");
    let mut out = PcRun {
        run_id: run_id.clone(),
        started_ms,
        trigger: Some(trigger),
        ..Default::default()
    };
    let client = match client_of(st) {
        Ok(c) => c,
        Err(e) => {
            out.error = Some(e);
            out.ended_ms = now_ms();
            return out;
        }
    };
    let counters = Arc::new(Counters::default());
    let stop = Arc::new(AtomicBool::new(false));
    let rep = reporter(client.clone(), run_id.clone(), counters.clone(), stop.clone());
    let set_phase = |p: AgentPhase| {
        if let Ok(mut x) = counters.phase.lock() {
            *x = p;
        }
    };
    let result = match st.plan.method {
        PcMethod::Btrfs => crate::send::run(st, &client, &counters, &set_phase, &run_id, started_ms),
        PcMethod::Files => run_inner(st, &client, &counters, &set_phase, &run_id, started_ms),
    };
    stop.store(true, Ordering::SeqCst);
    let _ = rep.join();
    speak_again();
    match result {
        Ok((r, manifest)) => {
            out = r;
            out.ok = true;
            out.trigger = Some(trigger);
            send_report(&client, out.clone(), manifest);
        }
        Err(f) => {
            let (e, captures, manifest) = *f;
            out.error = Some(e);
            out.captures = captures;
            out.ended_ms = now_ms();
            send_report(&client, out.clone(), manifest);
        }
    }
    out
}

fn send_report(client: &Client, run: PcRun, manifest: Option<Manifest>) {
    let r = AgentReport {
        run,
        manifest,
        agent_version: env!("CARGO_PKG_VERSION").into(),
        root_btrfs: Some(crate::btrfs::root_is_btrfs()),
    };
    const ATTEMPTS: u32 = 5;
    for attempt in 0..ATTEMPTS {
        match client.post_json::<_, serde_json::Value>("/api/v1/pcbackup/agent/report", &r) {
            Ok(_) => return,
            Err(e) => {
                say(format!("report to the NAS: {e}"));
                // a wait only before another attempt: after the last one the run ends at once
                // (until it does the PC counts as busy, refuses Sleep and holds its inhibit lock)
                if attempt + 1 < ATTEMPTS {
                    std::thread::sleep(Duration::from_secs(5 << attempt));
                }
            }
        }
    }
}

/// A failed run: the error, what was captured so far, the manifest when it was written.
pub(crate) type Failure = Box<(String, Vec<Capture>, Option<Manifest>)>;

fn run_inner(
    st: &State,
    client: &Arc<Client>,
    counters: &Arc<Counters>,
    set_phase: &dyn Fn(AgentPhase),
    run_id: &str,
    started_ms: u64,
) -> Result<(PcRun, Option<Manifest>), Failure> {
    let plan = &st.plan.plan;
    // one run at a time with `rynas-agent manifest` (taken before any freeze)
    let _lock = manifest::lock(Path::new("/"), Duration::from_secs(60)).map_err(|e| Box::new((e, Vec::new(), None)))?;
    set_phase(AgentPhase::Snapshot);
    crate::bootcopy::trigger_automounts(Path::new("/"));
    let all = mounts::read();
    let backed = mounts::backup_mounts(&all);
    // what each mount point will be (for the manifest written before the snapshots)
    let mut planned: BTreeMap<String, CaptureMethod> = BTreeMap::new();
    for m in &backed {
        let method = match m.fstype.as_str() {
            "btrfs" => CaptureMethod::BtrfsSnapshot,
            "vfat" => CaptureMethod::Files,
            _ if lvm_of(m).is_some() => CaptureMethod::LvmSnapshot,
            _ if plan.freeze == FreezeMode::Freeze => CaptureMethod::Frozen,
            _ => CaptureMethod::Hot,
        };
        planned.insert(m.path.clone(), method);
    }
    let man = manifest::collect(&planned);
    if let Err(e) = manifest::write(&man, Path::new("/")) {
        say(format!("manifest: {e}"));
    }
    // a sync so the manifest is in every snapshot
    // SAFETY: plain syscall
    unsafe { libc::sync() };
    let mut sources = prepare(&backed, &all, plan, run_id);
    let captures = |sources: &[Source]| -> Vec<Capture> {
        sources
            .iter()
            .map(|s| Capture {
                path: s.mount.path.clone(),
                fstype: s.mount.fstype.clone(),
                method: s.method,
                note: s.note.as_ref().map(CaptureNote::text),
                note_code: s.note.clone(),
                btrfs: None,
            })
            .collect()
    };
    if let Err(e) = build_stage(&mut sources) {
        let c = captures(&sources);
        teardown(&mut sources);
        return Err(Box::new((e, c, Some(man))));
    }
    // freezes, with the watchdog
    let mut frozen: Vec<freeze::Freeze> = Vec::new();
    let thawed_early = Arc::new(AtomicBool::new(false));
    if plan.freeze == FreezeMode::Freeze {
        QUIET.store(true, Ordering::SeqCst);
        for s in sources.iter_mut().filter(|s| s.method == CaptureMethod::Frozen) {
            match freeze::Freeze::new(&s.mount.path) {
                Ok(f) => frozen.push(f),
                Err(e) => {
                    s.method = CaptureMethod::Hot;
                    s.note = Some(CaptureNote::FreezeRefused { error: e.to_string() });
                }
            }
        }
    }
    // the repository cache goes only when its own filesystem is frozen (a write there would
    // wait for the thaw); with btrfs or LVM sources, refused freezes or the cache on another
    // filesystem it stays, so the index and the parent's trees are not read from the NAS again
    let no_cache = !frozen.is_empty() && {
        use std::os::unix::fs::MetadataExt;
        // the folder, or the nearest one above it when it is not there yet (stat writes nothing)
        let cache_dev = Path::new(CACHE).ancestors().find_map(|p| std::fs::metadata(p).ok()).map(|m| m.dev());
        cache_dev.is_none_or(|d| frozen.iter().any(|f| std::fs::metadata(&f.mount).map_or(true, |m| m.dev() == d)))
    };
    let frozen = Arc::new(Mutex::new(frozen));
    let watchdog_done = Arc::new(AtomicBool::new(false));
    let watchdog = {
        let (frozen, done, early) = (frozen.clone(), watchdog_done.clone(), thawed_early.clone());
        let limit = Duration::from_secs(u64::from(plan.freeze_max_secs.max(5)));
        std::thread::spawn(move || {
            let t = Instant::now();
            while t.elapsed() < limit {
                if done.load(Ordering::SeqCst) {
                    return;
                }
                std::thread::sleep(Duration::from_millis(200));
            }
            if let Ok(mut f) = frozen.lock()
                && !f.is_empty()
            {
                f.clear();
                early.store(true, Ordering::SeqCst);
                speak_again();
                say("freeze limit reached: thawed, the rest is read in use");
            }
        })
    };
    set_phase(AgentPhase::Uploading);
    // an LVM snapshot that ran out of room gives only read errors, which the engine skips:
    // no version then, instead of one that looks good and misses the rest of the volume
    let lvm_snaps: Vec<lvm::Snap> = sources.iter().filter_map(|s| s.lvm.clone()).collect();
    let check = move || lvm_snaps.iter().try_for_each(lvm::Snap::usable);
    // an earlier run in this process: none, but its counts would be this one's
    let _ = unread::take_backup(STAGE, "");
    let backup = (|| -> Result<rustic_core::repofile::SnapshotFile, String> {
        let backends = crate::backend::NasBackend::new(client.clone(), &st.group).before_version(check).backends();
        let opts = if no_cache {
            RepositoryOptions::default().no_cache(true)
        } else {
            let _ = std::fs::create_dir_all(CACHE);
            RepositoryOptions::default().cache_dir(PathBuf::from(CACHE))
        };
        let repo = Repository::new_with_progress(&opts, &backends, Bars(counters.clone()))
            .map_err(|e| e.to_string())?
            .open(&Credentials::Password(st.repo_password.clone()))
            .map_err(|e| format!("opening the repository: {e}"))?
            .to_indexed_ids()
            .map_err(|e| e.to_string())?;
        let tags = format!("{AGENT_TAG},{}", device_tag(&st.device));
        let snap = SnapshotOptions::default()
            .host(Some(manifest::hostname()))
            .add_tags(&tags)
            .map_err(|e| e.to_string())?
            .to_snapshot()
            .map_err(|e| e.to_string())?;
        let source = PathList::from_iter([PathBuf::from(STAGE)]).sanitize().map_err(|e| e.to_string())?;
        let bopts = BackupOptions::default()
            .as_path(Some(PathBuf::from("/")))
            .excludes(Excludes::default().globs(excludes(plan)))
            .ignore_filter_opts(LocalSourceFilterOptions::default().exclude_if_present(EXCLUDE_IF_PRESENT.iter().map(|s| s.to_string()).collect::<Vec<_>>()));
        repo.backup(&bopts, &source, snap).map_err(|e| e.to_string())
    })();
    watchdog_done.store(true, Ordering::SeqCst);
    let _ = watchdog.join();
    if let Ok(mut f) = frozen.lock() {
        f.clear();
    }
    speak_again();
    if thawed_early.load(Ordering::SeqCst) {
        for s in sources.iter_mut().filter(|s| s.method == CaptureMethod::Frozen) {
            s.method = CaptureMethod::FrozenThawed;
        }
    }
    set_phase(AgentPhase::Finishing);
    teardown(&mut sources);
    // the backup's own excludes on the live paths: caches, container storage and the plan's
    // excludes were not read, so they are neither missed, nor walked or listed as changed
    let live = Excludes::default().globs(exclude_globs(plan, "")).as_override().ok();
    let excluded = |p: &Path, is_dir: bool| live.as_ref().is_some_and(|o| o.matched(p, is_dir).is_ignore());
    // what the version misses: subvolumes without a snapshot, and what the engine could not
    // read and skipped (a disk error); files deleted while they were read are no loss
    let mut missing = missed(sources.iter_mut().flat_map(|s| std::mem::take(&mut s.left_out)), &excluded);
    let (failed, _) = unread::take_backup(STAGE, "");
    let missing_count = missing.len() as u64 + failed.count;
    missing.extend(failed.samples);
    missing.truncate(MAX_CHANGED);
    let caps = captures(&sources);
    let snap = match backup {
        Ok(s) => s,
        Err(e) => return Err(Box::new((e, caps, Some(man)))),
    };
    // files changed while read, on the filesystems read in use
    let hot: Vec<String> = sources
        .iter()
        .filter(|s| matches!(s.method, CaptureMethod::Hot | CaptureMethod::FrozenThawed))
        .map(|s| s.mount.path.clone())
        .collect();
    let skip: Vec<String> = ["/proc", "/sys", "/dev", "/run", "/tmp", "/var/tmp", "/var/cache", CACHE].iter().map(|s| s.to_string()).collect();
    let (changed, changed_count) = changed_since(&hot, &skip, &excluded, (started_ms / 1000) as i64, MAX_CHANGED, Duration::from_secs(300));
    let summary = snap.summary.clone();
    Ok((
        PcRun {
            run_id: run_id.to_string(),
            started_ms,
            ended_ms: now_ms(),
            ok: true,
            snapshot: Some(snap.id.to_string()),
            files: summary.as_ref().map(|s| s.total_files_processed).unwrap_or(0),
            bytes_read: summary.as_ref().map(|s| s.total_bytes_processed).unwrap_or(0),
            bytes_added: summary.as_ref().map(|s| s.data_added).unwrap_or(0),
            changed_during: changed,
            changed_count,
            unread: missing,
            unread_count: missing_count,
            error: None,
            captures: caps,
            restore: false,
            // set by the caller
            trigger: None,
            skipped: None,
        },
        Some(man),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn excludes_below_the_stage() {
        let p = PcPlan {
            excludes: vec!["/data/scratch".into(), "*.iso".into()],
            ..Default::default()
        };
        let g = excludes(&p);
        assert!(g.contains(&format!("!{STAGE}/proc/*")));
        assert!(g.contains(&format!("!{STAGE}/data/scratch")));
        assert!(g.contains(&"!*.iso".to_string()));
        assert!(g.contains(&"!.rynas-snap".to_string()));
        // the same globs on the PC's own paths
        let live = exclude_globs(&p, "");
        assert!(live.contains(&"!/var/lib/docker/*".to_string()));
        assert!(live.contains(&"!/data/scratch".to_string()));
        assert!(live.contains(&"!*.iso".to_string()));
    }

    #[test]
    fn a_subvolume_left_out_on_purpose_is_not_missed() {
        let left = || ["/home/vm", "/home/x/old", "/srv"].into_iter().map(|p| (p.to_string(), format!("{p}: no space")));
        let of = |excludes: &[&str]| {
            let plan = PcPlan { excludes: excludes.iter().map(|s| s.to_string()).collect(), ..Default::default() };
            let live = Excludes::default().globs(exclude_globs(&plan, "")).as_override().unwrap();
            missed(left(), &|p, dir| live.matched(p, dir).is_ignore())
        };
        assert_eq!(of(&[]), ["/home/vm: no space", "/home/x/old: no space", "/srv: no space"]);
        // itself, and through the folder above it
        assert_eq!(of(&["/home/vm"]), ["/home/x/old: no space", "/srv: no space"]);
        assert_eq!(of(&["/home/x", "/srv"]), ["/home/vm: no space"]);
    }

    #[test]
    fn a_subvolume_under_another_mount_is_covered() {
        let all = mounts::parse(
            "22 1 0:21 / / rw - btrfs /dev/vda2 rw\n23 22 8:1 / /home rw - ext4 /dev/sda1 rw\n24 23 8:2 / /home/me/data rw - ext4 /dev/sdb1 rw\n",
        );
        assert!(covered(&all, "/", "/home"));
        assert!(covered(&all, "/", "/home/old"));
        // the mount being read is not over itself, nor one above it
        assert!(!covered(&all, "/", "/srv"));
        assert!(!covered(&all, "/", "/homework"));
        assert!(!covered(&all, "/home", "/home/old"));
        assert!(covered(&all, "/home", "/home/me/data/x"));
    }

    /// btrfs makes no snapshot of a subvolume whose swap file is in use: nothing is missed
    /// when that file is all it holds, or the NAS would keep every old version for ever.
    #[test]
    fn the_subvolume_of_the_swap_file_is_not_missed() {
        let t = tempfile::tempdir().unwrap();
        let swap = t.path().join("swap");
        std::fs::create_dir(&swap).unwrap();
        std::fs::write(swap.join("swapfile"), "x").unwrap();
        let of = || {
            let left = [(swap.display().to_string(), "swap: Text file busy".to_string())];
            missed(left.into_iter(), &|p, _| p.ends_with("swapfile"))
        };
        assert!(of().is_empty());
        std::fs::write(swap.join("notes"), "x").unwrap();
        assert_eq!(of(), ["swap: Text file busy"]);
        // empty, or not to be read: told
        std::fs::remove_dir_all(&swap).unwrap();
        assert_eq!(of().len(), 1);
    }

    #[test]
    fn changed_skips_what_the_backup_skipped() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path().to_string_lossy().into_owned();
        for f in ["keep/a.txt", "big.iso", "scratch/b.txt", "tagged/CACHEDIR.TAG", "tagged/c.txt", "deep/x/.nobackup", "deep/x/d.txt", "deep/e.txt"] {
            let p = t.path().join(f);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, b"x").unwrap();
        }
        let plan = PcPlan {
            excludes: vec![format!("{root}/scratch"), "*.iso".into()],
            ..Default::default()
        };
        let live = Excludes::default().globs(exclude_globs(&plan, "")).as_override().unwrap();
        let excluded = |p: &Path, is_dir: bool| live.matched(p, is_dir).is_ignore();
        let (mut names, count) = changed_since(std::slice::from_ref(&root), &[], &excluded, 0, 100, Duration::from_secs(60));
        names.sort();
        assert_eq!(names, vec![format!("{root}/deep/e.txt"), format!("{root}/keep/a.txt")]);
        assert_eq!(count, 2);
        // without excludes every file counts but those under a marker
        let (_, all) = changed_since(std::slice::from_ref(&root), &[], &|_: &Path, _: bool| false, 0, 100, Duration::from_secs(60));
        assert_eq!(all, 4);
    }

    #[test]
    fn paths_below_a_mount() {
        assert_eq!(below("/", "var/lib/machines"), "/var/lib/machines");
        assert_eq!(below("/home", "me/vm"), "/home/me/vm");
        assert_eq!(below("/home", ""), "/home");
    }

    #[test]
    fn stage_paths() {
        assert_eq!(stage_path("/"), PathBuf::from(STAGE));
        assert_eq!(stage_path("/boot/efi"), PathBuf::from(format!("{STAGE}/boot/efi")));
    }
}
