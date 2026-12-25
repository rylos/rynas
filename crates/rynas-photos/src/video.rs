//! Playback of videos the browser cannot play (M7): HEVC in Firefox, a codec a
//! phone records that a desktop browser lacks. The viewer tries the original first; when it
//! fails it asks for a copy, made here once with ffmpeg (H.264, at most 1080p, AAC, no metadata:
//! no location either; on the GPU through VAAPI when there is one, see [`Accel`]), one at a time
//! at low priority, and kept in the cache
//! (`<cache>/v/`) while the cache of copies stays under [`MAX_BYTES`], oldest first out.
//!
//! The state of each copy is in memory: a daemon that leaves when idle forgets the copies being
//! made (they start again on the next request), never the ones made.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::ffi::OsString;
use std::os::fd::AsFd;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rynas_api_types::photos::{PlayState, PlayStatus};

use crate::child::{self, FFMPEG};

/// Bumped when the copies are made differently (older ones are swept).
pub const RECIPE: u32 = 1;
/// Largest total of the copies kept.
pub const MAX_BYTES: u64 = 4 << 30;

/// A copy to make.
#[derive(Clone)]
pub struct Job {
    pub hash: [u8; 32],
    pub root: String,
    pub rel: String,
    pub duration_ms: Option<i64>,
}

struct Queue {
    states: HashMap<[u8; 32], PlayStatus>,
    waiting: VecDeque<Job>,
    running: bool,
}

static QUEUE: Mutex<Option<Queue>> = Mutex::new(None);

fn with_queue<T>(f: impl FnOnce(&mut Queue) -> T) -> T {
    let mut g = QUEUE.lock().unwrap_or_else(|e| e.into_inner());
    f(g.get_or_insert_with(|| Queue { states: HashMap::new(), waiting: VecDeque::new(), running: false }))
}

/// Where the copy of a video of hash `h` is.
pub fn path(cache: &Path, h: &[u8; 32]) -> PathBuf {
    let hex = crate::thumb::hex(h);
    cache.join("v").join(&hex[..2]).join(format!("{hex}-v{RECIPE}.mp4"))
}

/// The copy to make of video `id` that `reader` reads, `None` when it is not one (or not read
/// yet: no hash, no root).
pub fn job_of(c: &rusqlite::Connection, reader: &str, id: i64) -> Result<Option<Job>, String> {
    use rusqlite::OptionalExtension;
    c.query_row(
        "SELECT l.root, a.rel_path, a.hash_b3, a.duration_ms FROM asset a
         JOIN library_reader r ON r.library_id = a.library_id AND r.user = ?2
         JOIN library l ON l.id = a.library_id
         WHERE a.id = ?1 AND a.kind = 'video' AND l.root IS NOT NULL AND a.hash_b3 IS NOT NULL",
        rusqlite::params![id, reader],
        |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, Vec<u8>>(2)?, r.get::<_, Option<i64>>(3)?)),
    )
    .optional()
    .map_err(|e| e.to_string())
    .map(|o| o.and_then(|(root, rel, h, duration_ms)| Some(Job { hash: <[u8; 32]>::try_from(h.as_slice()).ok()?, root, rel, duration_ms })))
}

/// The copy's state, `None` when nothing was asked for it yet.
pub fn status(cache: &Path, h: &[u8; 32]) -> Option<PlayStatus> {
    if path(cache, h).is_file() {
        return Some(PlayStatus { state: PlayState::Ready, percent: 100, error: None });
    }
    with_queue(|q| {
        // made, then swept out of the cache: as never asked for, so that it is made again
        if q.states.get(h).is_some_and(|s| s.state == PlayState::Ready) {
            q.states.remove(h);
        }
        q.states.get(h).cloned()
    })
}

/// The copy's state, asking for it when it is neither made nor on its way.
pub fn ask(cache: Arc<PathBuf>, activity: Arc<crate::server::Activity>, job: Job) -> PlayStatus {
    // a failed copy stays failed while the daemon runs (asking again would loop)
    if let Some(s) = status(&cache, &job.hash) {
        return s;
    }
    let start = with_queue(|q| {
        q.states.insert(job.hash, PlayStatus { state: PlayState::Waiting, percent: 0, error: None });
        q.waiting.push_back(job.clone());
        !std::mem::replace(&mut q.running, true)
    });
    if start {
        // the index work counts as activity: the daemon does not leave meanwhile
        activity.begin();
        let a2 = activity.clone();
        let spawned = std::thread::Builder::new().name("photos-video".into()).spawn(move || {
            work(&cache);
            a2.end();
        });
        if spawned.is_err() {
            // asked again, it is tried again
            with_queue(|q| {
                q.running = false;
                for j in std::mem::take(&mut q.waiting) {
                    q.states.remove(&j.hash);
                }
            });
            activity.end();
        }
    }
    status_now(&job.hash)
}

fn status_now(h: &[u8; 32]) -> PlayStatus {
    with_queue(|q| q.states.get(h).cloned()).unwrap_or(PlayStatus { state: PlayState::Waiting, percent: 0, error: None })
}

fn set(h: &[u8; 32], s: PlayStatus) {
    with_queue(|q| {
        q.states.insert(*h, s);
    });
}

fn work(cache: &Path) {
    loop {
        let Some(job) = with_queue(|q| {
            let j = q.waiting.pop_front();
            if j.is_none() {
                q.running = false;
            }
            j
        }) else {
            return;
        };
        if path(cache, &job.hash).is_file() {
            set(&job.hash, PlayStatus { state: PlayState::Ready, percent: 100, error: None });
            continue;
        }
        let r = make(cache, &job);
        match r {
            Ok(()) => {
                set(&job.hash, PlayStatus { state: PlayState::Ready, percent: 100, error: None });
                sweep(cache, MAX_BYTES);
            }
            Err(e) => {
                tracing::warn!("video copy of {}: {e}", job.rel);
                set(&job.hash, PlayStatus { state: PlayState::Failed, percent: 0, error: Some(e) });
            }
        }
    }
}

/// How a copy is encoded. The GPU (VAAPI) when the box has one that works, the processor
/// otherwise: a copy that fails on the GPU is made again a step lower, and the step that failed
/// for that codec is not tried again until the daemon restarts.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Accel {
    Full,
    Upload,
    Soft,
}

/// What ffmpeg is told for one copy.
#[derive(Clone, Debug)]
pub struct Plan {
    pub accel: Accel,
    pub device: PathBuf,
    pub hdr: bool,
    pub color_fix: Option<String>,
}

/// The render node VAAPI uses.
pub const RENDER_NODE: &str = "/dev/dri/renderD128";

static HARDWARE: AtomicBool = AtomicBool::new(true);
static FAILED: Mutex<Option<HashSet<(Accel, String)>>> = Mutex::new(None);

/// `--video-hardware off` keeps the copies on the processor.
pub fn set_hardware(on: bool) {
    HARDWARE.store(on, Ordering::Relaxed);
}

/// Whether the GPU can be asked: allowed, and its render node opens (the unit lets the daemon
/// reach `/dev/dri` and nothing else of `/dev`).
fn gpu() -> bool {
    HARDWARE.load(Ordering::Relaxed) && std::fs::OpenOptions::new().read(true).write(true).open(RENDER_NODE).is_ok()
}

/// The steps to try for a video, best first. The GPU's decoders cannot turn the picture nor tone
/// map: a turned or HDR video is decoded in software and only encoded by the GPU.
pub fn steps(gpu: bool, p: &child::Probe, failed: &HashSet<(Accel, String)>) -> Vec<Accel> {
    let mut v = Vec::new();
    if gpu {
        if !p.hdr && !p.rotated {
            v.push(Accel::Full);
        }
        v.push(Accel::Upload);
    }
    v.retain(|a| !failed.contains(&(*a, p.codec.clone())));
    v.push(Accel::Soft);
    v
}

fn failed_now() -> HashSet<(Accel, String)> {
    FAILED.lock().unwrap_or_else(|e| e.into_inner()).clone().unwrap_or_default()
}

fn mark_failed(a: Accel, codec: &str) {
    FAILED.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_with(HashSet::new).insert((a, codec.to_string()));
}

/// ffmpeg's arguments for a copy written to `out`.
pub fn args(out: &Path, plan: &Plan) -> Vec<OsString> {
    let size = "w='min(1920,iw)':h=-2";
    let fit = format!("scale={size}:force_original_aspect_ratio=decrease");
    let soft = if plan.hdr { format!("{},{fit}", child::TONEMAP) } else { fit };
    let dev = plan.device.as_os_str().to_string_lossy().into_owned();
    let (input, vf, codec): (Vec<String>, String, Vec<&str>) = match plan.accel {
        Accel::Soft => (vec![], soft, vec!["libx264", "-preset", "veryfast", "-crf", "23", "-profile:v", "high", "-pix_fmt", "yuv420p"]),
        // decoded in software (turned, tone mapped), encoded by the GPU
        Accel::Upload => (vec!["-vaapi_device".into(), dev], format!("{soft},format=nv12,hwupload"), vec!["h264_vaapi", "-qp", "24"]),
        // decoded, scaled and encoded by the GPU: the frames never come back to memory
        Accel::Full => (
            ["-hwaccel", "vaapi", "-hwaccel_device", &dev, "-hwaccel_output_format", "vaapi"].map(String::from).to_vec(),
            format!("scale_vaapi={size}:format=nv12"),
            vec!["h264_vaapi", "-qp", "24"],
        ),
    };
    let mut a: Vec<OsString> = ["-nostdin", "-hide_banner", "-loglevel", "error", "-nostats", "-threads", "2"].iter().map(OsString::from).collect();
    a.extend(input.into_iter().map(OsString::from));
    if let Some(bsf) = &plan.color_fix {
        a.extend([OsString::from("-bsf:v"), OsString::from(bsf)]);
    }
    a.extend(["-i", child::INPUT, "-map", "0:v:0", "-map", "0:a:0?", "-vf", &vf, "-c:v"].iter().map(OsString::from));
    a.extend(codec.iter().map(OsString::from));
    a.extend(
        [
            "-c:a", "aac", "-b:a", "128k", "-ac", "2", "-map_metadata", "-1", "-map_chapters", "-1", "-movflags", "+faststart", "-progress", "pipe:1", "-f", "mp4", "-y",
        ]
        .iter()
        .map(OsString::from),
    );
    a.push(out.as_os_str().to_owned());
    a
}

fn make(cache: &Path, job: &Job) -> Result<(), String> {
    if !child::installed(FFMPEG) {
        return Err("ffmpeg is not installed".into());
    }
    let out = path(cache, &job.hash);
    let dir = out.parent().ok_or("no folder")?;
    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    let tmp = dir.join(format!(".{}.part.mp4", std::process::id()));
    let root = crate::fsafe::open_root(Path::new(&job.root)).map_err(|e| e.to_string())?;
    let f = crate::fsafe::open_beneath(root.as_fd(), &job.rel).map_err(|e| e.to_string())?;
    let probe = if child::installed(child::FFPROBE) {
        child::run(child::FFPROBE, &child::ffprobe_args(), &f, child::VIDEO_TIMEOUT, 4096)
            .ok()
            .filter(|r| r.ok)
            .map(|r| child::probe(&String::from_utf8_lossy(&r.stdout)))
            .unwrap_or_default()
    } else {
        child::Probe::default()
    };
    let total_us = job.duration_ms.filter(|d| *d > 0).map(|d| d * 1000);
    // slow boxes need time: twenty times the length, two minutes at least, six hours at most
    let timeout = Duration::from_secs((total_us.unwrap_or(600_000_000) / 1_000_000 * 20).clamp(120, 6 * 3600) as u64);
    let h = job.hash;
    let mut last = String::new();
    for accel in steps(gpu(), &probe, &failed_now()) {
        set(&h, PlayStatus { state: PlayState::Working, percent: 0, error: None });
        let plan = Plan { accel, device: PathBuf::from(RENDER_NODE), hdr: probe.hdr, color_fix: probe.color_fix.clone() };
        let r = child::run_lines(FFMPEG, &args(&tmp, &plan), &f, timeout, |l| {
            if let (Some(v), Some(total)) = (l.strip_prefix("out_time_us="), total_us)
                && let Ok(done) = v.trim().parse::<i64>()
            {
                let p = (done.max(0) * 100 / total.max(1)).clamp(0, 99) as u8;
                set(&h, PlayStatus { state: PlayState::Working, percent: p, error: None });
            }
        })
        .map_err(|e| e.to_string())?;
        if r.ok {
            return std::fs::rename(&tmp, &out).map_err(|e| e.to_string());
        }
        let _ = std::fs::remove_file(&tmp);
        last = r.why(FFMPEG);
        if r.timed_out || accel == Accel::Soft {
            break;
        }
        tracing::info!("video copy of {} on {accel:?} failed ({last}): a step lower", job.rel);
        mark_failed(accel, &probe.codec);
    }
    Err(last)
}

/// Keeps the copies under `max` bytes, the least recently made first out (never the newest, which
/// is about to be played); stale temporaries go.
pub fn sweep(cache: &Path, max: u64) {
    sweep_in(&cache.join("v"), &format!("-v{RECIPE}.mp4"), max);
}

/// [`sweep`] of the folder `root`, whose current files end with `suffix`.
fn sweep_in(root: &Path, suffix: &str, max: u64) {
    let mut files: Vec<(std::time::SystemTime, u64, PathBuf)> = Vec::new();
    let Ok(dirs) = std::fs::read_dir(root) else { return };
    for d in dirs.flatten() {
        let Ok(inner) = std::fs::read_dir(d.path()) else { continue };
        for f in inner.flatten() {
            let p = f.path();
            let Ok(m) = f.metadata() else { continue };
            let name = f.file_name().to_string_lossy().into_owned();
            let current = name.ends_with(suffix) && !name.starts_with('.');
            let old_tmp = name.starts_with('.') && m.modified().ok().and_then(|t| t.elapsed().ok()).is_some_and(|e| e > Duration::from_secs(6 * 3600));
            if !current {
                if old_tmp || (!name.starts_with('.') && name.ends_with(".mp4")) {
                    let _ = std::fs::remove_file(&p);
                }
                continue;
            }
            files.push((m.modified().unwrap_or(std::time::UNIX_EPOCH), m.len(), p));
        }
    }
    files.sort_by_key(|f| std::cmp::Reverse(f.0));
    let mut total = 0u64;
    for (i, (_, len, p)) in files.into_iter().enumerate() {
        total += len;
        if total > max && i > 0 {
            let _ = std::fs::remove_file(p);
        }
    }
}

/// Bumped when the hover previews are made differently.
pub const PREVIEW_RECIPE: u32 = 1;
/// Largest total of the hover previews kept (a few hundred KB each).
pub const PREVIEW_MAX_BYTES: u64 = 512 << 20;
/// Length of a hover preview.
const PREVIEW_SECONDS: u32 = 3;

/// Where the hover preview of a video of hash `h` is (`<cache>/h/`).
pub fn preview_path(cache: &Path, h: &[u8; 32]) -> PathBuf {
    let hex = crate::thumb::hex(h);
    cache.join("h").join(&hex[..2]).join(format!("{hex}-h{PREVIEW_RECIPE}.mp4"))
}

/// Where a preview starts: a moment into the video (past a black first frame), from the start
/// when it is short.
fn preview_start(duration_ms: Option<i64>) -> f64 {
    match duration_ms {
        Some(d) if d > 8000 => (d as f64 / 1000.0 * 0.1).min(30.0),
        _ => 0.0,
    }
}

/// ffmpeg's arguments for a hover preview written to `out`: three seconds from `start`, at most
/// 480 pixels wide, no sound, small (the grid plays it muted while the pointer is on the tile).
pub fn preview_args(out: &Path, plan: &Plan, start: f64) -> Vec<OsString> {
    let size = "w='min(480,iw)':h=-2";
    let fit = format!("scale={size}:force_original_aspect_ratio=decrease");
    let soft = if plan.hdr { format!("{},{fit}", child::TONEMAP) } else { fit };
    let dev = plan.device.as_os_str().to_string_lossy().into_owned();
    let (input, vf, codec): (Vec<String>, String, Vec<&str>) = match plan.accel {
        Accel::Soft => (vec![], soft, vec!["libx264", "-preset", "veryfast", "-crf", "30", "-profile:v", "main", "-pix_fmt", "yuv420p"]),
        Accel::Upload => (vec!["-vaapi_device".into(), dev], format!("{soft},format=nv12,hwupload"), vec!["h264_vaapi", "-qp", "30"]),
        Accel::Full => (
            ["-hwaccel", "vaapi", "-hwaccel_device", &dev, "-hwaccel_output_format", "vaapi"].map(String::from).to_vec(),
            format!("scale_vaapi={size}:format=nv12"),
            vec!["h264_vaapi", "-qp", "30"],
        ),
    };
    let mut a: Vec<OsString> = ["-nostdin", "-hide_banner", "-loglevel", "error", "-nostats", "-threads", "2"].iter().map(OsString::from).collect();
    a.extend(input.into_iter().map(OsString::from));
    if let Some(bsf) = &plan.color_fix {
        a.extend([OsString::from("-bsf:v"), OsString::from(bsf)]);
    }
    // seeking before the input: the decoder starts at the nearest key frame, not from the start
    a.extend(["-ss".into(), OsString::from(format!("{start:.2}"))]);
    a.extend(["-i", child::INPUT, "-map", "0:v:0", "-t"].iter().map(OsString::from));
    a.push(OsString::from(PREVIEW_SECONDS.to_string()));
    a.extend(["-an", "-vf", &vf, "-c:v"].iter().map(OsString::from));
    a.extend(codec.iter().map(OsString::from));
    a.extend(["-map_metadata", "-1", "-map_chapters", "-1", "-movflags", "+faststart", "-f", "mp4", "-y"].iter().map(OsString::from));
    a.push(out.as_os_str().to_owned());
    a
}

/// One preview made at a time (a pointer running over the grid asks for many); those ffmpeg
/// failed are not tried again while the daemon runs.
static PREVIEWING: Mutex<()> = Mutex::new(());
static PREVIEW_FAILED: Mutex<Option<HashSet<[u8; 32]>>> = Mutex::new(None);

/// What [`preview`] gives.
pub enum Preview {
    Ready(PathBuf),
    /// Another preview is being made: ask again in a moment.
    Busy,
    /// It cannot be made (no ffmpeg, a file ffmpeg refuses).
    None,
}

/// The hover preview of `job`, made now when it is not there yet and no other one is being
/// made (blocking: call it off the async threads; it never waits for another one).
pub fn preview(cache: &Path, job: &Job) -> Preview {
    let out = preview_path(cache, &job.hash);
    if out.is_file() {
        return Preview::Ready(out);
    }
    let failed = |h: &[u8; 32]| PREVIEW_FAILED.lock().unwrap_or_else(|e| e.into_inner()).as_ref().is_some_and(|s| s.contains(h));
    if failed(&job.hash) || !child::installed(FFMPEG) {
        return Preview::None;
    }
    let _one = match PREVIEWING.try_lock() {
        Ok(g) => g,
        Err(std::sync::TryLockError::Poisoned(p)) => p.into_inner(),
        Err(std::sync::TryLockError::WouldBlock) => return Preview::Busy,
    };
    // made by the request that held the lock before
    if out.is_file() {
        return Preview::Ready(out);
    }
    let open = || crate::fsafe::open_beneath(crate::fsafe::open_root(Path::new(&job.root))?.as_fd(), &job.rel);
    let f = match open() {
        Ok(f) => f,
        // its disk may be away for now: tried again when asked again
        Err(e) => {
            tracing::debug!("hover preview of {}: {e}", job.rel);
            return Preview::None;
        }
    };
    match make_preview(&out, job, &f) {
        Ok(()) => {
            sweep_in(&cache.join("h"), &format!("-h{PREVIEW_RECIPE}.mp4"), PREVIEW_MAX_BYTES);
            Preview::Ready(out)
        }
        Err(e) => {
            tracing::info!("hover preview of {}: {e}", job.rel);
            PREVIEW_FAILED.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_with(HashSet::new).insert(job.hash);
            Preview::None
        }
    }
}

fn make_preview(out: &Path, job: &Job, f: &std::fs::File) -> Result<(), String> {
    let dir = out.parent().ok_or("no folder")?;
    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    let tmp = dir.join(format!(".{}.part.mp4", std::process::id()));
    let probe = if child::installed(child::FFPROBE) {
        child::run(child::FFPROBE, &child::ffprobe_args(), f, child::VIDEO_TIMEOUT, 4096)
            .ok()
            .filter(|r| r.ok)
            .map(|r| child::probe(&String::from_utf8_lossy(&r.stdout)))
            .unwrap_or_default()
    } else {
        child::Probe::default()
    };
    let start = preview_start(job.duration_ms);
    let mut last = String::new();
    for accel in steps(gpu(), &probe, &failed_now()) {
        let plan = Plan { accel, device: PathBuf::from(RENDER_NODE), hdr: probe.hdr, color_fix: probe.color_fix.clone() };
        let r = child::run(FFMPEG, &preview_args(&tmp, &plan, start), f, Duration::from_secs(60), 4096).map_err(|e| e.to_string())?;
        if r.ok {
            return std::fs::rename(&tmp, out).map_err(|e| e.to_string());
        }
        let _ = std::fs::remove_file(&tmp);
        last = r.why(FFMPEG);
        if r.timed_out || accel == Accel::Soft {
            break;
        }
        mark_failed(accel, &probe.codec);
    }
    Err(last)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arguments_and_sweep() {
        let s = |v: Vec<OsString>| v.iter().map(|s| s.to_string_lossy().into_owned()).collect::<Vec<String>>();
        let plan = |accel, hdr| Plan { accel, device: PathBuf::from(RENDER_NODE), hdr, color_fix: None };
        let a = s(args(Path::new("/c/v/x.mp4"), &plan(Accel::Soft, false)));
        assert_eq!(a.last().map(String::as_str), Some("/c/v/x.mp4"));
        assert!(a.windows(2).any(|w| w == ["-map_metadata", "-1"]), "no metadata, no location");
        assert!(a.windows(2).any(|w| w == ["-c:v", "libx264"]));
        let hdr = s(args(Path::new("/o"), &plan(Accel::Upload, true)));
        let vf = &hdr[hdr.iter().position(|x| x == "-vf").unwrap() + 1];
        assert!(vf.starts_with("zscale") && vf.ends_with("format=nv12,hwupload"), "{vf}");
        assert!(hdr.windows(2).any(|w| w == ["-c:v", "h264_vaapi"]));
        let full = s(args(Path::new("/o"), &Plan { color_fix: Some("hevc_metadata=x".into()), ..plan(Accel::Full, false) }));
        let i = full.iter().position(|x| x == "-i").unwrap();
        assert!(full.iter().position(|x| x == "-hwaccel").unwrap() < i && full.iter().position(|x| x == "-bsf:v").unwrap() < i, "input options before -i");
        assert!(full.iter().any(|x| x.starts_with("scale_vaapi=")));
        // the steps: the GPU first, a turned or HDR video only encoded there, what failed skipped
        let p = |codec: &str, hdr, rotated| child::Probe { codec: codec.into(), hdr, rotated, color_fix: None };
        let none = HashSet::new();
        assert_eq!(steps(true, &p("hevc", false, false), &none), [Accel::Full, Accel::Upload, Accel::Soft]);
        assert_eq!(steps(true, &p("hevc", false, true), &none), [Accel::Upload, Accel::Soft]);
        assert_eq!(steps(true, &p("hevc", true, false), &none), [Accel::Upload, Accel::Soft]);
        assert_eq!(steps(false, &p("hevc", false, false), &none), [Accel::Soft]);
        let failed: HashSet<_> = [(Accel::Full, "hevc".to_string())].into();
        assert_eq!(steps(true, &p("hevc", false, false), &failed), [Accel::Upload, Accel::Soft]);
        assert_eq!(steps(true, &p("h264", false, false), &failed), [Accel::Full, Accel::Upload, Accel::Soft]);

        let dir = tempfile::tempdir().unwrap();
        let h = [7u8; 32];
        let p = path(dir.path(), &h);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, vec![0u8; 100]).unwrap();
        let older = dir.path().join("v").join("07").join(format!("{}-v{RECIPE}.mp4", "0".repeat(64)));
        std::fs::write(&older, vec![0u8; 100]).unwrap();
        let f = std::fs::File::options().write(true).open(&older).unwrap();
        f.set_modified(std::time::SystemTime::now() - Duration::from_secs(3600)).unwrap();
        let stale = dir.path().join("v").join("07").join("x-v0.mp4");
        std::fs::write(&stale, b"x").unwrap();
        sweep(dir.path(), 150);
        assert!(p.is_file(), "the newest stays");
        assert!(!older.exists(), "over the limit, the older goes");
        assert!(!stale.exists(), "another recipe goes");
        assert_eq!(status(dir.path(), &h).map(|s| s.state), Some(PlayState::Ready));
        sweep(dir.path(), 10);
        assert!(p.is_file(), "the newest stays, however big");
        // made, then gone from the cache: not ready any more
        set(&h, PlayStatus { state: PlayState::Ready, percent: 100, error: None });
        std::fs::remove_file(&p).unwrap();
        assert_eq!(status(dir.path(), &h), None);
    }

    #[test]
    fn hover_previews_are_short_silent_and_small() {
        let s = |v: Vec<OsString>| v.iter().map(|s| s.to_string_lossy().into_owned()).collect::<Vec<String>>().join(" ");
        let plan = |accel| Plan { accel, device: PathBuf::from(RENDER_NODE), hdr: false, color_fix: None };
        let soft = s(preview_args(Path::new("/c/o.mp4"), &plan(Accel::Soft), 4.5));
        assert!(soft.contains("-ss 4.50 -i /proc/self/fd/3") || soft.contains("-ss 4.50 -i"), "{soft}");
        assert!(soft.contains("-t 3") && soft.contains("-an") && soft.contains("min(480,iw)") && soft.contains("libx264"), "{soft}");
        assert!(!soft.contains("aac"), "no sound: {soft}");
        let full = s(preview_args(Path::new("/c/o.mp4"), &plan(Accel::Full), 0.0));
        assert!(full.contains("scale_vaapi=w='min(480,iw)'") && full.contains("h264_vaapi"), "{full}");
        // a moment into a long video, from the start of a short one
        assert_eq!(preview_start(Some(5000)), 0.0);
        assert_eq!(preview_start(Some(60_000)), 6.0);
        assert_eq!(preview_start(Some(3_600_000)), 30.0);
        assert_eq!(preview_start(None), 0.0);
    }
}
