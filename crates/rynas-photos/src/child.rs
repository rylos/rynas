//! Helper programs for the renditions (ffmpeg, ffprobe, heif-dec): the original is
//! handed over as an open descriptor (fd 3, opened beneath the library root), never as a path
//! under the library; each child runs in its own process group with nothing of the daemon's
//! environment, is killed with its group after a time limit, and its output is bounded. The
//! low CPU and I/O priority of the worker thread is inherited across fork.

use std::ffi::OsString;
use std::fs::File;
use std::io::{self, Read};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

pub const FFMPEG: &str = "/usr/bin/ffmpeg";
pub const FFPROBE: &str = "/usr/bin/ffprobe";
pub const HEIF_DEC: &str = "/usr/bin/heif-dec";

/// The name a child opens its input by: descriptor 3 through procfs (works with
/// `ProtectProc=invisible` and `ProcSubset=pid`; `/dev/fd` may be absent with `PrivateDevices`).
pub const INPUT: &str = "/proc/self/fd/3";

/// Time limits.
pub const PHOTO_TIMEOUT: Duration = Duration::from_secs(60);
pub const VIDEO_TIMEOUT: Duration = Duration::from_secs(120);

/// What stderr keeps for an error message.
const STDERR_CAP: usize = 4096;

/// How a child ended.
#[derive(Debug, Default)]
pub struct Ran {
    pub ok: bool,
    pub stdout: Vec<u8>,
    pub stderr: String,
    pub timed_out: bool,
    /// stdout passed its cap: the child was killed.
    pub overflow: bool,
}

impl Ran {
    /// A short reason for a log line or `thumb_error`.
    pub fn why(&self, prog: &str) -> String {
        let name = prog.rsplit('/').next().unwrap_or(prog);
        if self.timed_out {
            return format!("{name}: timed out");
        }
        if self.overflow {
            return format!("{name}: output too large");
        }
        let line = self.stderr.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or("failed");
        let line: String = line.chars().take(200).collect();
        format!("{name}: {line}")
    }
}

/// Whether a helper program is installed.
pub fn installed(prog: &str) -> bool {
    Path::new(prog).is_file()
}

/// Between fork and exec: `fd` becomes descriptor 3, left open across exec.
fn as_fd3(fd: RawFd) -> io::Result<()> {
    // SAFETY: plain system calls on descriptors of this process
    unsafe {
        if fd == 3 {
            // dup2 onto itself keeps close-on-exec: clear it
            if libc::fcntl(3, libc::F_SETFD, 0) < 0 {
                return Err(io::Error::last_os_error());
            }
        } else if libc::dup2(fd, 3) < 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

/// Runs `prog args` with `input` as descriptor 3, at most `timeout`, keeping at most
/// `stdout_cap` bytes of its stdout. Only spawning can fail; a failing child is a [`Ran`].
pub fn run(prog: &str, args: &[OsString], input: &File, timeout: Duration, stdout_cap: usize) -> io::Result<Ran> {
    let mut cmd = Command::new(prog);
    let fd = input.as_raw_fd();
    // SAFETY: only system calls between fork and exec
    unsafe {
        cmd.pre_exec(move || as_fd3(fd));
    }
    cmd.args(args)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0);
    let mut child = cmd.spawn()?;
    let pgid = child.id() as libc::pid_t;
    let kill = move || {
        // SAFETY: a signal to the child's own process group
        unsafe { libc::kill(-pgid, libc::SIGKILL) };
    };
    let mut stdout = child.stdout.take().ok_or_else(|| io::Error::other("no stdout"))?;
    let mut stderr = child.stderr.take().ok_or_else(|| io::Error::other("no stderr"))?;
    // the watchdog: kills the group when the time is up, unless told the child ended
    let (done_tx, done_rx) = mpsc::channel::<()>();
    let watchdog = std::thread::Builder::new().name("photos-child-timer".into()).spawn(move || {
        if let Err(mpsc::RecvTimeoutError::Timeout) = done_rx.recv_timeout(timeout) {
            kill();
            return true;
        }
        false
    })?;
    let err_reader = std::thread::Builder::new().name("photos-child-err".into()).spawn(move || {
        let mut kept = Vec::new();
        let mut buf = [0u8; 4096];
        loop {
            match stderr.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    let room = STDERR_CAP.saturating_sub(kept.len());
                    kept.extend_from_slice(&buf[..n.min(room)]);
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(_) => break,
            }
        }
        String::from_utf8_lossy(&kept).into_owned()
    })?;
    let mut out = Vec::new();
    let mut overflow = false;
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        match stdout.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                if out.len() + n > stdout_cap {
                    overflow = true;
                    kill();
                    break;
                }
                out.extend_from_slice(&buf[..n]);
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => break,
        }
    }
    drop(stdout);
    let status = child.wait();
    let _ = done_tx.send(());
    let timed_out = watchdog.join().unwrap_or(false);
    let stderr = err_reader.join().unwrap_or_default();
    let ok = status.map(|s| s.success()).unwrap_or(false) && !overflow && !timed_out;
    Ok(Ran { ok, stdout: out, stderr, timed_out, overflow })
}

/// Like [`run`] for a long job: each line of stdout goes to `line` as it comes (ffmpeg's
/// `-progress pipe:1`), nothing of it is kept; killed with its process group after `timeout`.
pub fn run_lines(prog: &str, args: &[OsString], input: &File, timeout: Duration, mut line: impl FnMut(&str)) -> io::Result<Ran> {
    use std::io::BufRead;
    let mut cmd = Command::new(prog);
    let fd = input.as_raw_fd();
    // SAFETY: as in `run`: only dup2/fcntl between fork and exec
    unsafe {
        cmd.pre_exec(move || as_fd3(fd));
    }
    cmd.args(args)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0);
    let mut child = cmd.spawn()?;
    let pgid = child.id() as libc::pid_t;
    let kill = move || {
        // SAFETY: a signal to the child's own process group
        unsafe { libc::kill(-pgid, libc::SIGKILL) };
    };
    let stdout = child.stdout.take().ok_or_else(|| io::Error::other("no stdout"))?;
    let mut stderr = child.stderr.take().ok_or_else(|| io::Error::other("no stderr"))?;
    let (done_tx, done_rx) = mpsc::channel::<()>();
    let watchdog = std::thread::Builder::new().name("photos-child-timer".into()).spawn(move || {
        if let Err(mpsc::RecvTimeoutError::Timeout) = done_rx.recv_timeout(timeout) {
            kill();
            return true;
        }
        false
    })?;
    let err_reader = std::thread::Builder::new().name("photos-child-err".into()).spawn(move || {
        let mut kept = Vec::new();
        let mut buf = [0u8; 4096];
        loop {
            match stderr.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    let room = STDERR_CAP.saturating_sub(kept.len());
                    kept.extend_from_slice(&buf[..n.min(room)]);
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(_) => break,
            }
        }
        String::from_utf8_lossy(&kept).into_owned()
    })?;
    for l in io::BufReader::new(stdout).lines() {
        match l {
            Ok(l) => line(&l),
            Err(_) => break,
        }
    }
    let status = child.wait();
    let _ = done_tx.send(());
    let timed_out = watchdog.join().unwrap_or(false);
    let stderr = err_reader.join().unwrap_or_default();
    let ok = status.map(|s| s.success()).unwrap_or(false) && !timed_out;
    Ok(Ran { ok, stdout: Vec::new(), stderr, timed_out, overflow: false })
}

/// The seek time of a video poster: 1 s in, the start for clips under 2 s.
pub fn poster_time(duration_ms: Option<i64>) -> f64 {
    match duration_ms {
        Some(d) if d < 2000 => 0.0,
        _ => 1.0,
    }
}

/// Bounding box of the poster ffmpeg writes (the renditions are made from it in Rust).
pub const POSTER_BOX: u32 = 4096;

/// The tone mapping of PQ/HLG video to SDR BT.709 (needs ffmpeg with zimg, as Debian builds it).
pub const TONEMAP: &str = "zscale=t=linear:npl=100,format=gbrpf32le,tonemap=hable:desat=0,zscale=p=bt709:t=bt709:m=bt709:r=tv,format=yuv420p";

/// Whether a `color_transfer` from ffprobe is HDR (PQ or HLG).
pub fn is_hdr(transfer: &str) -> bool {
    matches!(transfer.trim(), "smpte2084" | "arib-std-b67")
}

/// ffprobe's arguments for the codec and the color description of the first video stream, as
/// `key=value` lines.
pub fn ffprobe_args() -> Vec<OsString> {
    [
        "-v",
        "error",
        "-select_streams",
        "v:0",
        "-show_entries",
        "stream=codec_name,color_space,color_transfer,color_primaries:stream_side_data=rotation",
        "-of",
        "default=noprint_wrappers=1",
        INPUT,
    ]
    .iter()
    .map(OsString::from)
    .collect()
}

/// What ffprobe says of a video ([`ffprobe_args`]).
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Probe {
    /// PQ or HLG: tone mapped.
    pub hdr: bool,
    /// A bitstream filter that marks the color description as unspecified: a stream that says
    /// "reserved" (some phone and messaging apps write it) stops ffmpeg's filters with "Invalid
    /// color space"; only H.264 and HEVC have such a filter.
    pub color_fix: Option<String>,
    /// The codec's name (`h264`, `hevc`…).
    pub codec: String,
    /// A display matrix that turns the picture (a phone held upright).
    pub rotated: bool,
}

pub fn probe(out: &str) -> Probe {
    let mut codec = "";
    let (mut hdr, mut reserved, mut rotated) = (false, false, false);
    for (k, v) in out.lines().filter_map(|l| l.split_once('=')) {
        match k.trim() {
            "codec_name" => codec = v.trim(),
            "rotation" => rotated |= v.trim().parse::<f64>().is_ok_and(|r| r.rem_euclid(360.0) != 0.0),
            "color_transfer" if is_hdr(v) => hdr = true,
            "color_space" | "color_transfer" | "color_primaries" if v.trim() == "reserved" => reserved = true,
            _ => {}
        }
    }
    let bsf = match codec {
        "h264" => Some("h264_metadata"),
        "hevc" => Some("hevc_metadata"),
        _ => None,
    };
    let color_fix = bsf.filter(|_| reserved).map(|b| format!("{b}=colour_primaries=2:transfer_characteristics=2:matrix_coefficients=2"));
    Probe { hdr, color_fix, codec: codec.to_string(), rotated }
}

/// ffmpeg's arguments for a picture the in-process decoders refuse (a damaged JPEG: ffmpeg
/// draws what it can read), as PNG on stdout like a poster; not turned (the EXIF orientation is
/// applied afterwards, as for every picture).
pub fn ffmpeg_still_args() -> Vec<OsString> {
    let scale = format!("scale=w='min(iw,{POSTER_BOX})':h='min(ih,{POSTER_BOX})':force_original_aspect_ratio=decrease");
    [
        "-nostdin",
        "-hide_banner",
        "-loglevel",
        "error",
        "-threads",
        "1",
        "-filter_threads",
        "1",
        "-noautorotate",
        "-i",
        INPUT,
        "-frames:v",
        "1",
        "-vf",
        &scale,
        "-f",
        "image2pipe",
        "-vcodec",
        "png",
        "-compression_level",
        "1",
        "pipe:1",
    ]
    .iter()
    .map(OsString::from)
    .collect()
}

/// ffmpeg's arguments for one poster frame at `at` seconds, as PNG on stdout. Keyframes only
/// (cheap), one thread, autorotated (ffmpeg's default), never upscaled, at most
/// [`POSTER_BOX`] on either side.
pub fn ffmpeg_args(at: f64, tonemap: bool, color_fix: Option<&str>) -> Vec<OsString> {
    let scale = format!("scale=w='min(iw,{POSTER_BOX})':h='min(ih,{POSTER_BOX})':force_original_aspect_ratio=decrease");
    let vf = if tonemap { format!("{TONEMAP},{scale}") } else { scale };
    let at = format!("{at}");
    let mut a: Vec<OsString> = [
        "-nostdin",
        "-hide_banner",
        "-loglevel",
        "error",
        "-threads",
        "1",
        "-filter_threads",
        "1",
        "-skip_frame",
        "nokey",
        "-ss",
        &at,
        "-i",
        INPUT,
        "-frames:v",
        "1",
        "-an",
        "-sn",
        "-vf",
        &vf,
        "-f",
        "image2pipe",
        "-vcodec",
        "png",
        "-compression_level",
        "1",
        "pipe:1",
    ]
    .iter()
    .map(OsString::from)
    .collect();
    if let Some(bsf) = color_fix {
        // an input option: before `-i`
        let i = a.iter().position(|x| x == "-i").unwrap_or(0);
        a.splice(i..i, [OsString::from("-bsf:v"), OsString::from(bsf)]);
    }
    a
}

/// heif-dec's arguments: the primary image at full size, grids stitched and `irot`/`imir`
/// applied, as a JPEG of quality 92 (its EXIF orientation reset to 1, the ICC profile kept):
/// on a J4125 0.5 s for 12 MP, where a PNG costs 3 s of compression. Two tiles at a time, as
/// two renditions may run at once on four cores.
pub fn heif_args(output: &Path) -> Vec<OsString> {
    let mut v: Vec<OsString> = ["--quiet", "--tile-threads", "2", "-q", "92", "-o"].iter().map(OsString::from).collect();
    v.push(output.as_os_str().to_owned());
    v.push(INPUT.into());
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &[OsString]) -> Vec<String> {
        v.iter().map(|a| a.to_string_lossy().into_owned()).collect()
    }

    #[test]
    fn command_lines() {
        let a = s(&ffmpeg_args(1.0, false, None));
        let at = a.iter().position(|x| x == "-ss").unwrap();
        assert_eq!(a[at + 1], "1");
        let i = a.iter().position(|x| x == "-i").unwrap();
        assert!(at < i, "-ss before -i: an input seek");
        assert_eq!(a[i + 1], INPUT);
        assert_eq!(a.last().map(String::as_str), Some("pipe:1"));
        let vf = &a[a.iter().position(|x| x == "-vf").unwrap() + 1];
        assert!(vf.starts_with("scale=") && !vf.contains("tonemap"), "{vf}");
        let a = s(&ffmpeg_args(0.0, true, None));
        let vf = &a[a.iter().position(|x| x == "-vf").unwrap() + 1];
        assert!(vf.starts_with("zscale=t=linear") && vf.ends_with("force_original_aspect_ratio=decrease"), "{vf}");
        assert_eq!(a[a.iter().position(|x| x == "-ss").unwrap() + 1], "0");

        assert_eq!(s(&heif_args(Path::new("/tmp/1.jpg"))), ["--quiet", "--tile-threads", "2", "-q", "92", "-o", "/tmp/1.jpg", INPUT]);
        assert_eq!(s(&ffprobe_args()).last().map(String::as_str), Some(INPUT));
        assert!(is_hdr("arib-std-b67\n") && is_hdr("smpte2084") && !is_hdr("bt709") && !is_hdr(""));
        // a stream whose color description says "reserved": the input filter goes before -i
        let p = probe("codec_name=h264\ncolor_space=reserved\ncolor_transfer=reserved\ncolor_primaries=reserved\n");
        assert_eq!(p, Probe { hdr: false, color_fix: Some("h264_metadata=colour_primaries=2:transfer_characteristics=2:matrix_coefficients=2".into()), codec: "h264".into(), rotated: false });
        let a = s(&ffmpeg_args(1.0, false, p.color_fix.as_deref()));
        let b = a.iter().position(|x| x == "-bsf:v").unwrap();
        assert_eq!(b + 2, a.iter().position(|x| x == "-i").unwrap());
        assert!(a[b + 1].starts_with("h264_metadata="));
        assert_eq!(probe("codec_name=hevc\ncolor_space=bt2020nc\ncolor_transfer=smpte2084\n"), Probe { hdr: true, color_fix: None, codec: "hevc".into(), rotated: false });
        assert!(probe("codec_name=hevc\nrotation=-90\n").rotated && !probe("codec_name=hevc\nrotation=0\n").rotated);
        assert!(probe("codec_name=hevc\ncolor_primaries=reserved\n").color_fix.unwrap().starts_with("hevc_metadata="));
        assert_eq!(probe("codec_name=vp9\ncolor_space=reserved\n"), Probe { codec: "vp9".into(), ..Probe::default() });
        assert_eq!(probe(""), Probe::default());
        let a = s(&ffmpeg_still_args());
        assert!(a.iter().position(|x| x == "-noautorotate").unwrap() < a.iter().position(|x| x == "-i").unwrap());
        assert!(!a.iter().any(|x| x == "-ss" || x == "-skip_frame"));
        assert_eq!((poster_time(Some(1500)), poster_time(Some(2000)), poster_time(None)), (0.0, 1.0, 1.0));
    }

    #[test]
    fn runs_bounded_and_killed_on_time() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("in");
        std::fs::write(&p, b"hello").unwrap();
        let f = File::open(&p).unwrap();
        // the child reads the descriptor it was given
        let r = run("/bin/cat", &[INPUT.into()], &f, Duration::from_secs(10), 1024).unwrap();
        assert!(r.ok, "{r:?}");
        assert_eq!(r.stdout, b"hello");
        let r = run("/bin/cat", &[INPUT.into()], &f, Duration::from_secs(10), 3).unwrap();
        assert!(!r.ok && r.overflow);
        let r = run("/bin/sleep", &["5".into()], &f, Duration::from_millis(200), 10).unwrap();
        assert!(!r.ok && r.timed_out, "{r:?}");
    }
}
