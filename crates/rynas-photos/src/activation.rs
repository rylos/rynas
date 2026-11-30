//! The listening socket: the one systemd passes (socket activation, `LISTEN_FDS`), else one
//! bound here (a manual run).

use std::os::fd::{FromRawFd, OwnedFd};
use std::os::unix::net::UnixListener;
use std::path::Path;

/// The first descriptor systemd passes (`SD_LISTEN_FDS_START`).
const LISTEN_FDS_START: i32 = 3;

/// The socket systemd passed to this process, if any: `LISTEN_PID` must be this process and
/// `LISTEN_FDS` at least 1, and descriptor 3 must be a listening Unix socket.
pub fn from_systemd() -> Result<Option<UnixListener>, String> {
    let ours = std::env::var("LISTEN_PID").ok().and_then(|p| p.parse::<u32>().ok()) == Some(std::process::id());
    let count = std::env::var("LISTEN_FDS").ok().and_then(|n| n.parse::<u32>().ok()).unwrap_or(0);
    if !ours || count == 0 {
        return Ok(None);
    }
    if count > 1 {
        tracing::warn!("{count} sockets passed: only the first is used");
    }
    // SAFETY: systemd hands descriptor 3 to this process (LISTEN_PID checked above) and
    // nothing else in it owns that descriptor.
    let fd = unsafe { OwnedFd::from_raw_fd(LISTEN_FDS_START) };
    let l = UnixListener::from(fd);
    // the passed socket must be a listening Unix socket: anything else fails here
    l.local_addr().map_err(|e| format!("passed socket: {e}"))?;
    l.set_nonblocking(true).map_err(|e| format!("passed socket: {e}"))?;
    Ok(Some(l))
}

/// Binds `path` (a stale socket file is replaced), for a run outside systemd.
pub fn bind(path: &Path) -> Result<UnixListener, String> {
    match std::fs::remove_file(path) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(format!("{}: {e}", path.display())),
    }
    let l = UnixListener::bind(path).map_err(|e| format!("{}: {e}", path.display()))?;
    l.set_nonblocking(true).map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(l)
}
