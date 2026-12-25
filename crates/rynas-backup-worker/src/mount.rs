//! Browsing backups over SMB (docs/backup/plan.md "Browsing backups (File and SMB)"): the
//! versions of the NAS jobs as a read-only FUSE filesystem, `<job>/<version>/<source>/…`
//! laid out by [`rynas_api_types::backup_browse`] (the same names as the file manager's
//! "Backups"), served with `fuser` (no libfuse: root mounts with the `mount` system call).
//!
//! - Each repository is opened at the first visit of its job's folder (full index: file
//!   contents are read through rustic's [`rustic_core::vfs::OpenFile`]); a repository that
//!   needs environment variables (rclone) is opened before the mount, while the worker has
//!   one thread.
//! - Only root, `allow_uids` and members of `allow_gids` (the supplementary groups of the
//!   asking process, from `/proc/<pid>/status`) get an answer; everyone else gets EACCES.
//!   Everything is shown as root's, read-only (dirs 0555, files 0444).
//! - Idle: [`WorkerEvent::Idle`] once no request came for `idle_s` seconds; past twice that
//!   the worker unmounts and ends by itself (rynasd normally stops it first). SIGINT and
//!   SIGTERM unmount (lazily when busy) and end it.

use std::collections::{BTreeMap, HashMap};
use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::OsStrExt;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use fuser::{
    Errno, FileAttr, FileHandle, FileType, Filesystem, FopenFlags, Generation, INodeNo, LockOwner, MountOption, OpenFlags, ReplyAttr,
    ReplyData, ReplyDirectory, ReplyEmpty, ReplyEntry, ReplyOpen, ReplyXattr, Request,
};
use rynas_api_types::backup::{MountJob, WorkerEvent};
use rynas_api_types::backup_browse::{self as bb, BrowseVersion};

use super::{Private, Res, emit, err};

/// How long the kernel keeps names and attributes: the tree never changes while mounted.
const TTL: Duration = Duration::from_secs(300);

// ---- what the filesystem reads: repositories (the real one) or a fake (tests)

/// One entry of a folder.
pub(crate) enum Kind<D, F> {
    Dir(D),
    File(F, u64),
    Link(Vec<u8>),
}

pub(crate) struct Child<D, F> {
    pub name: String,
    pub kind: Kind<D, F>,
    pub mtime_ms: Option<u64>,
}

/// The repositories behind the jobs.
pub(crate) trait Source: Send + Sync + 'static {
    type Dir: Clone + Send + Sync + 'static;
    type File: Clone + Send + Sync + 'static;
    type Open: Send + Sync + 'static;
    fn jobs(&self) -> Vec<String>;
    /// A job's versions, newest first (the repository opened at the first call).
    fn versions(&self, job: usize) -> Res<Arc<Vec<BrowseVersion>>>;
    /// The folder name of a recorded source path.
    fn name_of(&self, job: usize, path: &str) -> Option<String>;
    /// The item at `path` in snapshot `snap`.
    fn node(&self, job: usize, snap: &str, path: &str) -> Res<Child<Self::Dir, Self::File>>;
    fn children(&self, job: usize, dir: &Self::Dir) -> Res<Vec<Child<Self::Dir, Self::File>>>;
    fn open(&self, job: usize, file: &Self::File) -> Res<Self::Open>;
    fn read(&self, job: usize, open: &Self::Open, offset: u64, len: u32) -> Res<Vec<u8>>;
}

enum N<S: Source> {
    Root,
    Job(usize),
    Version(usize, Arc<BrowseVersion>),
    Dir { job: usize, version: Arc<BrowseVersion>, snap: String, real: String, dir: S::Dir, mtime: Option<u64> },
    File { job: usize, file: S::File, size: u64, mtime: Option<u64> },
    Link { target: Vec<u8>, mtime: Option<u64> },
}

struct Table<S: Source> {
    nodes: Vec<Arc<N<S>>>,
    index: HashMap<(u64, OsString), u64>,
    kids: HashMap<u64, Arc<Vec<(OsString, u64)>>>,
}

/// The open files: file handle → (the job, its open file).
type OpenFiles<O> = Mutex<HashMap<u64, (usize, Arc<O>)>>;

/// The filesystem.
pub(crate) struct VersionsFs<S: Source> {
    src: S,
    table: Mutex<Table<S>>,
    open: OpenFiles<S::Open>,
    next_fh: AtomicU64,
    allow_uids: Vec<u32>,
    allow_gids: Vec<u32>,
    /// Seconds since `start` of the last request.
    last: Arc<AtomicU64>,
    start: Instant,
    /// Answers kept 10 s by (uid, process): one smbd process may serve more than one user.
    groups: Mutex<HashMap<(u32, u32), (Instant, bool)>>,
}

fn time(ms: Option<u64>) -> SystemTime {
    UNIX_EPOCH + Duration::from_millis(ms.unwrap_or(0))
}

/// The supplementary groups of a process (`/proc/<pid>/status`).
fn groups_of(pid: u32) -> Vec<u32> {
    std::fs::read_to_string(format!("/proc/{pid}/status"))
        .ok()
        .and_then(|s| s.lines().find_map(|l| l.strip_prefix("Groups:").map(|g| g.split_whitespace().filter_map(|x| x.parse().ok()).collect())))
        .unwrap_or_default()
}

impl<S: Source> VersionsFs<S> {
    pub(crate) fn new(src: S, allow_uids: Vec<u32>, allow_gids: Vec<u32>, last: Arc<AtomicU64>) -> Self {
        VersionsFs {
            src,
            table: Mutex::new(Table { nodes: vec![Arc::new(N::Root)], index: HashMap::new(), kids: HashMap::new() }),
            open: Mutex::new(HashMap::new()),
            next_fh: AtomicU64::new(1),
            allow_uids,
            allow_gids,
            last,
            start: Instant::now(),
            groups: Mutex::new(HashMap::new()),
        }
    }

    fn touch(&self) {
        self.last.store(self.start.elapsed().as_secs(), Ordering::Relaxed);
    }

    /// Whether `uid` (process `pid`, its groups read by `groups`) may read.
    pub(crate) fn allowed_with(&self, uid: u32, pid: u32, groups: impl Fn(u32) -> Vec<u32>) -> bool {
        if uid == 0 || self.allow_uids.contains(&uid) {
            return true;
        }
        if self.allow_gids.is_empty() {
            return false;
        }
        let mut g = self.groups.lock().unwrap_or_else(|p| p.into_inner());
        if let Some((at, ok)) = g.get(&(uid, pid))
            && at.elapsed() < Duration::from_secs(10)
        {
            return *ok;
        }
        let ok = groups(pid).iter().any(|x| self.allow_gids.contains(x));
        if g.len() > 4096 {
            g.clear();
        }
        g.insert((uid, pid), (Instant::now(), ok));
        ok
    }

    fn allowed(&self, req: &Request) -> bool {
        self.touch();
        self.allowed_with(req.uid().unwrap_or(u32::MAX), req.pid(), groups_of)
    }

    fn node(&self, ino: u64) -> Option<Arc<N<S>>> {
        let t = self.table.lock().unwrap_or_else(|p| p.into_inner());
        t.nodes.get(usize::try_from(ino.checked_sub(1)?).ok()?).cloned()
    }

    fn attr(&self, ino: u64, n: &N<S>) -> FileAttr {
        let (kind, size, perm, mtime) = match n {
            N::Root | N::Job(_) => (FileType::Directory, 0, 0o555, None),
            N::Version(_, v) => (FileType::Directory, 0, 0o555, Some(v.time_ms)),
            N::Dir { mtime, .. } => (FileType::Directory, 0, 0o555, *mtime),
            N::File { size, mtime, .. } => (FileType::RegularFile, *size, 0o444, *mtime),
            N::Link { target, mtime } => (FileType::Symlink, target.len() as u64, 0o777, *mtime),
        };
        let t = time(mtime);
        FileAttr {
            ino: INodeNo(ino),
            size,
            blocks: size.div_ceil(512),
            atime: t,
            mtime: t,
            ctime: t,
            crtime: t,
            kind,
            perm,
            nlink: if kind == FileType::Directory { 2 } else { 1 },
            uid: 0,
            gid: 0,
            rdev: 0,
            blksize: 4096,
            flags: 0,
        }
    }

    fn from_child(job: usize, version: &Arc<BrowseVersion>, snap: &str, real: String, c: Child<S::Dir, S::File>) -> N<S> {
        match c.kind {
            Kind::Dir(d) => N::Dir { job, version: version.clone(), snap: snap.to_string(), real, dir: d, mtime: c.mtime_ms },
            Kind::File(f, size) => N::File { job, file: f, size, mtime: c.mtime_ms },
            Kind::Link(target) => N::Link { target, mtime: c.mtime_ms },
        }
    }

    /// The entries of a folder, read once per mount.
    fn list(&self, ino: u64) -> Result<Arc<Vec<(OsString, u64)>>, Errno> {
        if let Some(k) = self.table.lock().unwrap_or_else(|p| p.into_inner()).kids.get(&ino) {
            return Ok(k.clone());
        }
        let n = self.node(ino).ok_or(Errno::ENOENT)?;
        let fail = |e: String| {
            log_once(&e);
            Errno::EIO
        };
        let items: Vec<(String, N<S>)> = match &*n {
            N::Root => self.src.jobs().into_iter().enumerate().map(|(i, name)| (name, N::Job(i))).collect(),
            N::Job(j) => {
                let list = self.src.versions(*j).map_err(fail)?;
                let mut v: Vec<(String, N<S>)> = Vec::new();
                if let Some(first) = list.first() {
                    v.push((bb::LATEST.to_string(), N::Version(*j, Arc::new(first.clone()))));
                }
                v.extend(list.iter().map(|x| (x.name.clone(), N::Version(*j, Arc::new(x.clone())))));
                v
            }
            N::Version(j, ver) => {
                let mut v = Vec::new();
                for r in bb::roots(ver, |p| self.src.name_of(*j, p)) {
                    let Some(part) = bb::resolve(ver, &r.path) else { continue };
                    match self.src.node(*j, &part.id, &r.path) {
                        Ok(c) => {
                            let snap = part.id.clone();
                            v.push((r.name.clone(), Self::from_child(*j, ver, &snap, r.path.clone(), c)));
                        }
                        Err(e) => log_once(&e),
                    }
                }
                v
            }
            N::Dir { job, version, snap, real, dir, .. } => {
                let mut v = Vec::new();
                for c in self.src.children(*job, dir).map_err(fail)? {
                    let child_real = format!("{}/{}", real.trim_end_matches('/'), c.name);
                    // a nested source of the same run: its own snapshot, where this one has an
                    // empty folder
                    if let Some(p) = bb::resolve(version, &child_real)
                        && p.id != *snap
                        && p.path == child_real
                        && let Ok(nested) = self.src.node(*job, &p.id, &child_real)
                    {
                        let name = c.name.clone();
                        let id = p.id.clone();
                        v.push((name, Self::from_child(*job, version, &id, child_real, nested)));
                        continue;
                    }
                    let name = c.name.clone();
                    v.push((name, Self::from_child(*job, version, snap, child_real, c)));
                }
                v
            }
            N::File { .. } | N::Link { .. } => return Err(Errno::ENOTDIR),
        };
        let mut t = self.table.lock().unwrap_or_else(|p| p.into_inner());
        let mut out = Vec::with_capacity(items.len());
        for (name, node) in items {
            let key = (ino, OsString::from(&name));
            let child = match t.index.get(&key) {
                Some(i) => *i,
                None => {
                    t.nodes.push(Arc::new(node));
                    let i = t.nodes.len() as u64;
                    t.index.insert(key, i);
                    i
                }
            };
            out.push((OsString::from(name), child));
        }
        let out = Arc::new(out);
        t.kids.insert(ino, out.clone());
        Ok(out)
    }

    fn lookup_in(&self, parent: u64, name: &OsStr) -> Result<(u64, FileAttr), Errno> {
        let kids = self.list(parent)?;
        let (_, ino) = kids.iter().find(|(n, _)| n == name).ok_or(Errno::ENOENT)?;
        let n = self.node(*ino).ok_or(Errno::ENOENT)?;
        Ok((*ino, self.attr(*ino, &n)))
    }
}

/// An error said once in the journal (stderr), not once per request.
fn log_once(e: &str) {
    static SEEN: Mutex<Vec<String>> = Mutex::new(Vec::new());
    let mut s = SEEN.lock().unwrap_or_else(|p| p.into_inner());
    if s.len() < 100 && !s.iter().any(|x| x == e) {
        s.push(e.to_string());
        eprintln!("backup versions: {}", super::redact(e));
    }
}

impl<S: Source> Filesystem for VersionsFs<S> {
    fn lookup(&self, req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
        if !self.allowed(req) {
            return reply.error(Errno::EACCES);
        }
        match self.lookup_in(parent.0, name) {
            Ok((_, a)) => reply.entry(&TTL, &a, Generation(0)),
            Err(e) => reply.error(e),
        }
    }

    fn getattr(&self, req: &Request, ino: INodeNo, _fh: Option<FileHandle>, reply: ReplyAttr) {
        if !self.allowed(req) {
            return reply.error(Errno::EACCES);
        }
        match self.node(ino.0) {
            Some(n) => reply.attr(&TTL, &self.attr(ino.0, &n)),
            None => reply.error(Errno::ENOENT),
        }
    }

    fn readlink(&self, req: &Request, ino: INodeNo, reply: ReplyData) {
        if !self.allowed(req) {
            return reply.error(Errno::EACCES);
        }
        match self.node(ino.0).as_deref() {
            Some(N::Link { target, .. }) => reply.data(target),
            _ => reply.error(Errno::EINVAL),
        }
    }

    fn open(&self, req: &Request, ino: INodeNo, flags: OpenFlags, _kill: bool, reply: ReplyOpen) {
        if !self.allowed(req) {
            return reply.error(Errno::EACCES);
        }
        if flags.0 & libc::O_ACCMODE != libc::O_RDONLY {
            return reply.error(Errno::EROFS);
        }
        let Some(n) = self.node(ino.0) else { return reply.error(Errno::ENOENT) };
        let N::File { job, file, .. } = &*n else { return reply.error(Errno::EISDIR) };
        match self.src.open(*job, file) {
            Ok(o) => {
                let fh = self.next_fh.fetch_add(1, Ordering::Relaxed);
                self.open.lock().unwrap_or_else(|p| p.into_inner()).insert(fh, (*job, Arc::new(o)));
                // the contents never change: the page cache may keep them
                reply.opened(FileHandle(fh), FopenFlags::FOPEN_KEEP_CACHE);
            }
            Err(e) => {
                log_once(&e);
                reply.error(Errno::EIO)
            }
        }
    }

    fn read(
        &self,
        req: &Request,
        _ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        size: u32,
        _flags: OpenFlags,
        _lock: Option<LockOwner>,
        reply: ReplyData,
    ) {
        if !self.allowed(req) {
            return reply.error(Errno::EACCES);
        }
        let Some((job, o)) = self.open.lock().unwrap_or_else(|p| p.into_inner()).get(&fh.0).cloned() else {
            return reply.error(Errno::EBADF);
        };
        match self.src.read(job, &o, offset, size) {
            Ok(b) => reply.data(&b),
            Err(e) => {
                log_once(&e);
                reply.error(Errno::EIO)
            }
        }
    }

    fn release(&self, _req: &Request, _ino: INodeNo, fh: FileHandle, _flags: OpenFlags, _lock: Option<LockOwner>, _flush: bool, reply: ReplyEmpty) {
        self.open.lock().unwrap_or_else(|p| p.into_inner()).remove(&fh.0);
        reply.ok();
    }

    fn readdir(&self, req: &Request, ino: INodeNo, _fh: FileHandle, offset: u64, mut reply: ReplyDirectory) {
        if !self.allowed(req) {
            return reply.error(Errno::EACCES);
        }
        let kids = match self.list(ino.0) {
            Ok(k) => k,
            Err(e) => return reply.error(e),
        };
        let dots = [(OsString::from("."), ino.0), (OsString::from(".."), ino.0)];
        let all = dots.iter().chain(kids.iter());
        for (i, (name, child)) in all.enumerate().skip(offset as usize) {
            let kind = match self.node(*child).as_deref() {
                Some(N::File { .. }) => FileType::RegularFile,
                Some(N::Link { .. }) => FileType::Symlink,
                _ => FileType::Directory,
            };
            if reply.add(INodeNo(*child), (i + 1) as u64, kind, name) {
                break;
            }
        }
        reply.ok();
    }

    fn getxattr(&self, _req: &Request, _ino: INodeNo, _name: &OsStr, _size: u32, reply: ReplyXattr) {
        reply.error(Errno::ENODATA);
    }

    fn listxattr(&self, _req: &Request, _ino: INodeNo, size: u32, reply: ReplyXattr) {
        if size == 0 { reply.size(0) } else { reply.data(&[]) }
    }

    fn access(&self, req: &Request, _ino: INodeNo, mask: fuser::AccessFlags, reply: ReplyEmpty) {
        if !self.allowed(req) {
            return reply.error(Errno::EACCES);
        }
        if mask.bits() & libc::W_OK != 0 {
            return reply.error(Errno::EROFS);
        }
        reply.ok();
    }
}

// ---- the real source: the jobs' repositories

type Indexed = rustic_core::Repository<rustic_core::IndexedFullStatus>;

struct Opened {
    repo: Indexed,
    versions: Arc<Vec<BrowseVersion>>,
    trees: HashMap<String, rustic_core::TreeId>,
}

struct RepoJob {
    job: MountJob,
    private: Private,
    /// Opened before the mount (its backend needs environment variables).
    early: Mutex<Option<rustic_core::Repository<rustic_core::OpenStatus>>>,
    opened: Mutex<Option<Result<Arc<Opened>, String>>>,
}

pub(crate) struct Repos {
    jobs: Vec<RepoJob>,
    tz: rustic_core::jiff::tz::TimeZone,
}

fn needs_env(job: &MountJob) -> bool {
    !job.repo.env.is_empty() || job.repo.files.keys().any(|k| k.chars().all(|c| c.is_ascii_uppercase() || c == '_'))
}

fn open_repo(job: &MountJob, private: &Private, set_env: bool) -> Res<rustic_core::Repository<rustic_core::OpenStatus>> {
    let (be, env) = super::backend_options(&job.repo, private)?;
    if !env.is_empty() {
        if !set_env {
            return Err("this repository is opened before the mount".into());
        }
        for (k, v) in env {
            // SAFETY: before the mount, while this process has one thread
            unsafe { std::env::set_var(k, v) };
        }
    }
    let backends = be.to_backends().map_err(err)?;
    let opts = match &job.cache_dir {
        Some(c) => rustic_core::RepositoryOptions::default().cache_dir(std::path::PathBuf::from(c)),
        None => rustic_core::RepositoryOptions::default().no_cache(true),
    };
    rustic_core::Repository::new(&opts, &backends)
        .map_err(err)?
        .open(&super::credentials(&job.repo))
        .map_err(err)
}

impl Repos {
    fn opened(&self, j: usize) -> Res<Arc<Opened>> {
        let rj = self.jobs.get(j).ok_or("no such job")?;
        let mut g = rj.opened.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(r) = g.as_ref() {
            return r.clone();
        }
        let r = (|| -> Res<Arc<Opened>> {
            let repo = match rj.early.lock().unwrap_or_else(|p| p.into_inner()).take() {
                Some(r) => r,
                None => open_repo(&rj.job, &rj.private, false)?,
            };
            let repo = repo.to_indexed().map_err(err)?;
            let scope = rj.job.scope.as_ref();
            let snaps: Vec<rustic_core::repofile::SnapshotFile> = repo
                .get_all_snapshots()
                .map_err(err)?
                .into_iter()
                .filter(|s| super::tag_ok(s, scope) && super::host_ok(s, scope))
                .collect();
            let entries: Vec<_> = snaps.iter().map(super::entry).collect();
            let trees = snaps.iter().map(|s| (s.id.to_string(), s.tree)).collect();
            let tz = self.tz.clone();
            let versions = bb::versions(&entries, |ms| {
                rustic_core::jiff::Timestamp::from_millisecond(ms as i64)
                    .map(|t| {
                        let z = t.to_zoned(tz.clone());
                        bb::minute_label(z.year().into(), z.month() as u32, z.day() as u32, z.hour() as u32, z.minute() as u32)
                    })
                    .unwrap_or_else(|_| ms.to_string())
            });
            Ok(Arc::new(Opened { repo, versions: Arc::new(versions), trees }))
        })();
        *g = Some(r.clone());
        r
    }
}

fn child_of(n: &rustic_core::repofile::Node, name: String) -> Option<Child<rustic_core::TreeId, Arc<rustic_core::repofile::Node>>> {
    let mtime_ms = n.meta.mtime.as_ref().map(|t| t.as_millisecond().max(0) as u64);
    let kind = if n.is_dir() {
        Kind::Dir(n.subtree?)
    } else if n.is_file() {
        Kind::File(Arc::new(n.clone()), n.meta.size)
    } else if n.is_symlink() {
        Kind::Link(n.node_type.to_link().as_os_str().as_bytes().to_vec())
    } else {
        // devices, sockets, pipes: nothing to read over the network
        return None;
    };
    Some(Child { name, kind, mtime_ms })
}

impl Source for Repos {
    type Dir = rustic_core::TreeId;
    type File = Arc<rustic_core::repofile::Node>;
    type Open = rustic_core::vfs::OpenFile;

    fn jobs(&self) -> Vec<String> {
        self.jobs.iter().map(|j| bb::safe_name(&j.job.name)).collect()
    }

    fn versions(&self, job: usize) -> Res<Arc<Vec<BrowseVersion>>> {
        Ok(self.opened(job)?.versions.clone())
    }

    fn name_of(&self, job: usize, path: &str) -> Option<String> {
        self.jobs.get(job)?.job.names.get(path).cloned()
    }

    fn node(&self, job: usize, snap: &str, path: &str) -> Res<Child<Self::Dir, Self::File>> {
        let o = self.opened(job)?;
        let tree = *o.trees.get(snap).ok_or("no such version")?;
        let n = o.repo.node_from_path(tree, std::path::Path::new(path)).map_err(err)?;
        let name = path.rsplit('/').next().unwrap_or_default().to_string();
        child_of(&n, name).ok_or_else(|| format!("{path}: not a file or folder"))
    }

    fn children(&self, job: usize, dir: &Self::Dir) -> Res<Vec<Child<Self::Dir, Self::File>>> {
        let o = self.opened(job)?;
        let tree = o.repo.get_tree(dir).map_err(err)?;
        Ok(tree.nodes.iter().filter_map(|n| child_of(n, n.name().to_string_lossy().into_owned())).collect())
    }

    fn open(&self, job: usize, file: &Self::File) -> Res<Self::Open> {
        self.opened(job)?.repo.open_file(file).map_err(err)
    }

    fn read(&self, job: usize, open: &Self::Open, offset: u64, len: u32) -> Res<Vec<u8>> {
        let o = self.opened(job)?;
        let off = usize::try_from(offset).map_err(err)?;
        Ok(o.repo.read_file_at(open, off, len as usize).map_err(err)?.to_vec())
    }
}

// ---- the mount's life

static STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn on_stop(_sig: libc::c_int) {
    STOP.store(true, Ordering::SeqCst);
}

fn install_stop() {
    for sig in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
        // SAFETY: the handler only stores into an atomic
        unsafe {
            let mut sa: libc::sigaction = std::mem::zeroed();
            sa.sa_sigaction = on_stop as *const () as usize;
            libc::sigemptyset(&mut sa.sa_mask);
            libc::sigaction(sig, &sa, std::ptr::null_mut());
        }
    }
}

/// What the idle watch does at a tick.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Tick {
    Nothing,
    /// Say [`WorkerEvent::Idle`] (once per quiet period).
    SayIdle,
    /// Unmount and end.
    End,
}

/// The idle watch: `quiet` seconds without a request, `said` whether Idle was said in this
/// quiet period. `idle_s` 0: never idle.
pub(crate) fn tick(quiet: u64, idle_s: u64, said: bool) -> Tick {
    if idle_s == 0 {
        return Tick::Nothing;
    }
    if quiet >= idle_s.saturating_mul(2) {
        Tick::End
    } else if quiet >= idle_s && !said {
        Tick::SayIdle
    } else {
        Tick::Nothing
    }
}

/// The device of what is mounted at `mp` now.
fn mount_dev(mp: &std::path::Path) -> Option<u64> {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(mp).ok().map(|m| m.dev())
}

/// Unmounts `mp`: a plain unmount, else a lazy one (a client still has it open).
fn unmount(mp: &std::path::Path) {
    let Ok(c) = std::ffi::CString::new(mp.as_os_str().as_bytes()) else { return };
    // SAFETY: a valid C string
    unsafe {
        if libc::umount2(c.as_ptr(), 0) != 0 {
            libc::umount2(c.as_ptr(), libc::MNT_DETACH);
        }
    }
}

/// [`rynas_api_types::backup::WorkerOp::Mount`].
pub(crate) fn run(
    private: &Private,
    mountpoint: String,
    jobs: Vec<MountJob>,
    idle_s: u64,
    allow_uids: Vec<u32>,
    allow_gids: Vec<u32>,
    tz: String,
) -> Res<WorkerEvent> {
    install_stop();
    let mp = std::path::PathBuf::from(&mountpoint);
    if !mp.is_absolute() || !mp.is_dir() {
        return Err(format!("{mountpoint}: not a folder"));
    }
    let tz = if tz.is_empty() {
        rustic_core::jiff::tz::TimeZone::system()
    } else {
        rustic_core::jiff::tz::TimeZone::get(&tz).unwrap_or_else(|_| rustic_core::jiff::tz::TimeZone::system())
    };
    let mut list = Vec::new();
    let mut used: BTreeMap<String, ()> = BTreeMap::new();
    for (i, job) in jobs.into_iter().enumerate() {
        if used.insert(job.name.clone(), ()).is_some() {
            continue;
        }
        use std::os::unix::fs::DirBuilderExt;
        let dir = private.dir.join(format!("j{i}"));
        std::fs::DirBuilder::new().mode(0o700).create(&dir).map_err(err)?;
        let sub = Private { dir, watched: Mutex::new(Vec::new()) };
        // rclone's environment is the process's: set while there is one thread
        let early = if needs_env(&job) {
            match open_repo(&job, &sub, true) {
                Ok(r) => Some(r),
                Err(e) => {
                    log_once(&format!("{}: {e}", job.name));
                    None
                }
            }
        } else {
            None
        };
        list.push(RepoJob { job, private: sub, early: Mutex::new(early), opened: Mutex::new(None) });
    }
    let last = Arc::new(AtomicU64::new(0));
    let fs = VersionsFs::new(Repos { jobs: list, tz }, allow_uids, allow_gids, last.clone());
    let start = fs.start;
    let mut cfg = fuser::Config::default();
    cfg.mount_options = vec![
        MountOption::RO,
        MountOption::NoDev,
        MountOption::NoSuid,
        MountOption::NoExec,
        MountOption::NoAtime,
        MountOption::FSName("rynas-backup-versions".into()),
        MountOption::Subtype("rynas".into()),
    ];
    // allow_other: smbd reads as the connected user; VersionsFs answers only the allowed ones
    cfg.acl = fuser::SessionACL::All;
    cfg.n_threads = Some(4);
    let session = fuser::spawn_mount(fs, &mp, &cfg).map_err(|e| format!("mount {mountpoint}: {e}"))?;
    // the device of this mount: at the end, only this one is taken away
    let ours = mount_dev(&mp);
    emit(&WorkerEvent::Mounted { path: mountpoint.clone() });
    let mut said = false;
    let mut seen = 0;
    while !STOP.load(Ordering::SeqCst) {
        std::thread::sleep(Duration::from_millis(500));
        let now = start.elapsed().as_secs();
        let l = last.load(Ordering::Relaxed);
        if l != seen {
            seen = l;
            said = false;
        }
        match tick(now.saturating_sub(l), idle_s, said) {
            Tick::Nothing => {}
            Tick::SayIdle => {
                said = true;
                emit(&WorkerEvent::Idle { seconds: now.saturating_sub(l) });
            }
            Tick::End => break,
        }
    }
    if ours.is_some() && mount_dev(&mp) == ours {
        unmount(&mp);
        drop(session);
        Ok(WorkerEvent::Log { text: format!("{mountpoint} unmounted") })
    } else {
        // gone already, or another mount on the same folder now: never unmount that one by
        // its path (the connection ends with this process)
        std::mem::forget(session);
        Ok(WorkerEvent::Log { text: format!("{mountpoint}: no longer this mount, left as it is") })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rynas_api_types::backup::SnapshotEntry;

    /// Two versions of one job: the newest with a nested source.
    struct Fake;

    #[derive(Clone)]
    struct D(&'static str);

    impl Source for Fake {
        type Dir = D;
        type File = (&'static str, &'static [u8]);
        type Open = &'static [u8];

        fn jobs(&self) -> Vec<String> {
            vec!["docs".into()]
        }

        fn versions(&self, _job: usize) -> Res<Arc<Vec<BrowseVersion>>> {
            let s = |id: &str, path: &str, run: u64| SnapshotEntry {
                id: id.into(),
                time_ms: run,
                hostname: "nas".into(),
                paths: vec![path.into()],
                tags: vec![format!("{}{run}", rynas_api_types::backup::RUN_TAG_PREFIX)],
                files: None,
                bytes: None,
                added_bytes: None,
                summary: None,
                delete_protected: false,
            };
            let list = [s("a", "/v/docs", 60_000), s("b", "/v/docs", 120_000), s("c", "/v/docs/vm", 120_000)];
            Ok(Arc::new(bb::versions(&list, |ms| bb::minute_label(2026, 12, 16, 10, (ms / 60_000) as u32))))
        }

        fn name_of(&self, _job: usize, path: &str) -> Option<String> {
            (path == "/v/docs").then(|| "Documents".into())
        }

        fn node(&self, _job: usize, snap: &str, path: &str) -> Res<Child<D, Self::File>> {
            let dir = match (snap, path) {
                ("a", "/v/docs") => "a-root",
                ("b", "/v/docs") => "b-root",
                ("c", "/v/docs/vm") => "c-root",
                _ => return Err("missing".into()),
            };
            Ok(Child { name: path.rsplit('/').next().unwrap().into(), kind: Kind::Dir(D(dir)), mtime_ms: Some(1) })
        }

        fn children(&self, _job: usize, dir: &D) -> Res<Vec<Child<D, Self::File>>> {
            let f = |n: &'static str, b: &'static [u8]| Child { name: n.into(), kind: Kind::File((n, b), b.len() as u64), mtime_ms: None };
            Ok(match dir.0 {
                "a-root" => vec![f("old.txt", b"old")],
                "b-root" => vec![f("new.txt", b"new!"), Child { name: "vm".into(), kind: Kind::Dir(D("empty")), mtime_ms: None }],
                "c-root" => vec![f("disk.img", b"disk")],
                _ => vec![],
            })
        }

        fn open(&self, _job: usize, file: &Self::File) -> Res<Self::Open> {
            Ok(file.1)
        }

        fn read(&self, _job: usize, open: &Self::Open, offset: u64, len: u32) -> Res<Vec<u8>> {
            let o = (offset as usize).min(open.len());
            Ok(open[o..(o + len as usize).min(open.len())].to_vec())
        }
    }

    fn walk(fs: &VersionsFs<Fake>, path: &str) -> Result<u64, Errno> {
        let mut ino = 1;
        for c in path.split('/').filter(|c| !c.is_empty()) {
            ino = fs.lookup_in(ino, OsStr::new(c))?.0;
        }
        Ok(ino)
    }

    fn names(fs: &VersionsFs<Fake>, path: &str) -> Vec<String> {
        let ino = walk(fs, path).unwrap();
        fs.list(ino).unwrap().iter().map(|(n, _)| n.to_string_lossy().into_owned()).collect()
    }

    #[test]
    fn jobs_versions_sources_and_nested_sources() {
        let fs = VersionsFs::new(Fake, vec![1000], vec![], Arc::new(AtomicU64::new(0)));
        assert_eq!(names(&fs, ""), ["docs"]);
        assert_eq!(names(&fs, "docs"), ["latest", "2026-12-16 10.02", "2026-12-16 10.01"]);
        assert_eq!(names(&fs, "docs/2026-12-16 10.01"), ["Documents"]);
        assert_eq!(names(&fs, "docs/2026-12-16 10.01/Documents"), ["old.txt"]);
        // the newest: the nested subvolume's own snapshot behind the empty folder
        assert_eq!(names(&fs, "docs/latest/Documents"), ["new.txt", "vm"]);
        assert_eq!(names(&fs, "docs/latest/Documents/vm"), ["disk.img"]);
        let ino = walk(&fs, "docs/latest/Documents/new.txt").unwrap();
        let n = fs.node(ino).unwrap();
        let N::File { file, size, .. } = &*n else { panic!("a file") };
        assert_eq!(*size, 4);
        let o = fs.src.open(0, file).unwrap();
        assert_eq!(fs.src.read(0, &o, 1, 10).unwrap(), b"ew!");
        assert_eq!(fs.attr(ino, &n).perm, 0o444);
        assert_eq!(walk(&fs, "docs/nope"), Err(Errno::ENOENT));
        assert_eq!(walk(&fs, "docs/latest/Documents/new.txt/x"), Err(Errno::ENOTDIR));
        // the same name gives the same inode
        assert_eq!(walk(&fs, "docs/latest/Documents/new.txt").unwrap(), ino);
    }

    #[test]
    fn only_allowed_users_get_answers() {
        let fs = VersionsFs::new(Fake, vec![1000], vec![500], Arc::new(AtomicU64::new(0)));
        let groups = |pid: u32| if pid == 7 { vec![10, 500] } else { vec![10] };
        assert!(fs.allowed_with(0, 1, groups));
        assert!(fs.allowed_with(1000, 1, groups));
        assert!(fs.allowed_with(1001, 7, groups), "a member of an allowed group");
        assert!(!fs.allowed_with(1001, 8, groups));
        let none = VersionsFs::new(Fake, vec![], vec![], Arc::new(AtomicU64::new(0)));
        assert!(!none.allowed_with(1000, 7, groups));
    }

    #[test]
    fn idle_is_said_once_then_the_mount_ends() {
        assert_eq!(tick(10, 600, false), Tick::Nothing);
        assert_eq!(tick(600, 600, false), Tick::SayIdle);
        assert_eq!(tick(700, 600, true), Tick::Nothing);
        assert_eq!(tick(1200, 600, true), Tick::End);
        assert_eq!(tick(99_999, 0, false), Tick::Nothing);
    }
}
