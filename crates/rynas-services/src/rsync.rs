//! The rsync service (`docs/backup/research/rsync-service.md`, `docs/phase2/rsync.md`): the
//! files rendered from the `shares` key and the rsync passwords.
//!
//! - `/etc/rynas/rsyncd.conf`: the daemon, one module per share with rsync on. Every
//!   module needs a password (`auth users`, never anonymous); its users come from the share's
//!   permissions, in the order deny, read/write, read only, because rsync takes the first
//!   entry that matches the user (a user or one of its groups, `@group`, looked up when the
//!   client connects): that order gives deny > read/write > read only, as the matrix. The
//!   transfer runs as the user (`uid = %RSYNC_USER_NAME%`, `gid = *`), in a chroot, so the
//!   kernel applies the share's ACLs too. Not at `/etc/rsyncd.conf`: Debian's own
//!   `rsync.service` keeps its condition false and stays inert.
//! - `/etc/rynas/rsyncd.secrets`: `user:password`, root 0600, the only copy of the rsync
//!   passwords. rsync's daemon authentication is a challenge on the password itself, so it
//!   must be readable in clear by the daemon: it is kept out of `config.db`, revisions and
//!   exports, written by rynasd only, and only users with rsync access have a line (the
//!   file is the gate: a user named in `auth users` without a line cannot log in).
//! - `/etc/rynas/rsyncd-ssh.conf`: the same modules for rsync over SSH (`rsync -e ssh
//!   user@nas::module`), run by the gate (`rynas-rsync-helper`) as the logged-in user: no
//!   chroot, no `auth users` (SSH authenticated the user), the kernel decides what the user
//!   may read and write.
//! - the socket's drop-in (port, connection limits), the service's drop-in (send limit)
//!   and the sshd drop-in that sends members of `rynas-rsync` (without a shell) to the gate.

use std::collections::BTreeMap;
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use rynas_api_types::ssh::{SSH_RSYNC_GROUP, SSH_SFTP_GROUP};
use rynas_api_types::{Access, PrincipalKind, RsyncSettings, Share};

pub const CONF: &str = "/etc/rynas/rsyncd.conf";
pub const SSH_CONF: &str = "/etc/rynas/rsyncd-ssh.conf";
pub const SECRETS: &str = "/etc/rynas/rsyncd.secrets";
pub const SOCKET: &str = "rynas-rsyncd.socket";
pub const SOCKET_DROPIN: &str = "/etc/systemd/system/rynas-rsyncd.socket.d/rynas.conf";
pub const SERVICE_DROPIN: &str = "/etc/systemd/system/rynas-rsyncd@.service.d/rynas.conf";
/// Sorts before `00-rynas.conf` of the SSH service: its `Match` must come before the SFTP
/// one (sshd keeps the first `ForceCommand`).
pub const SSHD_DROPIN: &str = "/etc/ssh/sshd_config.d/00-rynas-rsync.conf";
/// The gate (login shell and forced command of rsync users) and the session logger.
pub const HELPER: &str = "/usr/libexec/rynas/rynas-rsync-helper";
pub const RSYNC_BIN: &str = "/usr/bin/rsync";
/// Debian's daemon unit: running or enabled, it would fight for the port.
pub const DEBIAN_UNIT: &str = "rsync.service";
pub const LOCK: &str = "/run/rynas-rsyncd/rsyncd.lock";
pub const SYSLOG_TAG: &str = "rynas-rsyncd";
pub const GROUP: &str = SSH_RSYNC_GROUP;

/// The tailnet's address range (Tailscale): VPN, local like the firewall's VPN place.
const VPN4: [&str; 1] = ["100.64.0.0/10"];

/// What the daemon allows besides `allow_from`: the NAS itself (the apply's self-test).
const LOOPBACK: [&str; 2] = ["127.0.0.0/8", "::1"];

/// rsync's `hosts allow`: the NAS itself, then `allow_from` or, when it is empty, the
/// firewall's local networks (`local`) and the VPN ranges.
pub fn hosts_allow(s: &RsyncSettings, local: &[String]) -> Vec<String> {
    let mut v: Vec<String> = LOOPBACK.iter().map(|x| x.to_string()).collect();
    let extra: Vec<String> = if s.allow_from.is_empty() {
        local.iter().cloned().chain(VPN4.iter().map(|x| x.to_string())).collect()
    } else {
        s.allow_from.clone()
    };
    for n in extra {
        if !v.contains(&n) {
            v.push(n);
        }
    }
    v
}

/// `auth users` of a share: explicit entries (`alice:rw`, `@staff:ro`), deny first, then
/// read/write (read only when the share caps it), then read only. Empty: no module.
pub fn auth_users(s: &Share) -> Vec<String> {
    let name = |kind: PrincipalKind, n: &str| match kind {
        PrincipalKind::User => n.to_string(),
        PrincipalKind::Group => format!("@{n}"),
    };
    let mut out = Vec::new();
    for (want, tag) in [(Access::Deny, "deny"), (Access::Rw, "rw"), (Access::Ro, "ro")] {
        for p in s.permissions.iter().filter(|p| p.access == want) {
            let tag = if tag == "rw" && s.rsync.read_only { "ro" } else { tag };
            let e = format!("{}:{tag}", name(p.kind, &p.name));
            if !out.contains(&e) {
                out.push(e);
            }
        }
    }
    // a matrix of denials only lets nobody in: no module rather than one that refuses all
    if out.iter().all(|e| e.ends_with(":deny")) {
        out.clear();
    }
    out
}

/// One line for rsyncd.conf: control characters (newlines) and `%` (rsync expands
/// `%VAR%` in values) become spaces.
fn clean(s: &str) -> String {
    s.chars().map(|c| if c.is_control() || c == '%' { ' ' } else { c }).collect::<String>().trim().to_string()
}

fn refuse(s: &Share) -> String {
    let mut r = String::from("copy-devices write-devices");
    if !s.rsync.allow_delete {
        r.push_str(" delete* remove-source-files");
    }
    r
}

fn common_globals(t: &mut String, s: &RsyncSettings) {
    let yn = |b: bool| if b { "yes" } else { "no" };
    t.push_str(&format!("syslog facility = daemon\nsyslog tag = {SYSLOG_TAG}\n"));
    t.push_str("log format = %o %h [%a] %m (%u) %f %l\n");
    t.push_str(&format!("transfer logging = {}\n", yn(s.log_files)));
    t.push_str("max verbosity = 1\n");
    t.push_str("open noatime = yes\n");
    t.push_str(&format!("timeout = {}\n", s.timeout_s));
    t.push_str(&format!("list = {}\n", yn(s.list_modules)));
    t.push_str("refuse options = copy-devices write-devices\n");
}

/// `/etc/rynas/rsyncd.conf` for the shares with rsync on that may be served (`shares`,
/// already filtered: folder there, not through a link, not locked) and `hosts`.
pub fn render_conf(s: &RsyncSettings, shares: &[&Share], hosts: &[String]) -> String {
    let mut t = String::from("# rsync daemon settings generated by rynas from the `shares` configuration key.\n");
    t.push_str("reverse lookup = no\n");
    common_globals(&mut t, s);
    t.push_str(&format!("lock file = {LOCK}\n"));
    t.push_str(&format!("secrets file = {SECRETS}\n"));
    t.push_str("strict modes = yes\n");
    t.push_str("use chroot = yes\n");
    t.push_str("munge symlinks = yes\n");
    t.push_str(&format!("hosts allow = {}\n", hosts.join(" ")));
    t.push_str("hosts deny = *\n");
    t.push_str("uid = %RSYNC_USER_NAME%\n");
    t.push_str("gid = *\n");
    t.push_str("read only = yes\n");
    // after the password, before any transfer: a disabled or expired account (or one that
    // lost rsync access) is refused at the moment it connects ([`account_check`])
    t.push_str(&format!("pre-xfer exec = {HELPER} account\n"));
    t.push_str(&format!("post-xfer exec = {HELPER} event\n"));
    for sh in shares {
        let users = auth_users(sh);
        if users.is_empty() {
            continue;
        }
        module_head(&mut t, sh);
        if users.iter().any(|u| u.ends_with(":rw")) {
            t.push_str("read only = no\n");
        }
        if sh.rsync.max_connections > 0 {
            t.push_str(&format!("max connections = {}\n", sh.rsync.max_connections));
        }
        t.push_str(&format!("auth users = {}\n", users.join(", ")));
    }
    t
}

fn module_head(t: &mut String, sh: &Share) {
    t.push_str(&format!("\n[{}]\n", sh.name));
    t.push_str(&format!("path = {}\n", sh.path));
    let c = clean(&sh.description);
    if !c.is_empty() {
        t.push_str(&format!("comment = {c}\n"));
    }
    if sh.rsync.keep_owners {
        t.push_str("fake super = yes\n");
    }
    let r = refuse(sh);
    if r != "copy-devices write-devices" {
        t.push_str(&format!("refuse options = {r}\n"));
    }
}

/// `/etc/rynas/rsyncd-ssh.conf`: the same modules over SSH, as the logged-in user.
pub fn render_ssh_conf(s: &RsyncSettings, shares: &[&Share]) -> String {
    let mut t = String::from("# rsync over SSH settings generated by rynas from the `shares` configuration key.\n");
    common_globals(&mut t, s);
    t.push_str("use chroot = no\n");
    t.push_str("munge symlinks = yes\n");
    t.push_str("read only = yes\n");
    for sh in shares {
        let users = auth_users(sh);
        if users.is_empty() {
            continue;
        }
        module_head(&mut t, sh);
        if !sh.rsync.read_only && users.iter().any(|u| u.ends_with(":rw")) {
            t.push_str("read only = no\n");
        }
    }
    t
}

/// The socket's drop-in: port and connection limits.
pub fn socket_dropin(s: &RsyncSettings) -> String {
    format!(
        "# rsync daemon socket settings generated by rynas from the `shares` configuration key.\n[Socket]\nListenStream=\nListenStream={}\nMaxConnections={}\nMaxConnectionsPerSource={}\n",
        s.port, s.max_connections, s.max_per_source
    )
}

/// The service's drop-in (the send limit), `None` without one.
pub fn service_dropin(s: &RsyncSettings) -> Option<String> {
    (s.send_limit_kib > 0).then(|| {
        format!(
            "# rsync daemon settings generated by rynas from the `shares` configuration key.\n[Service]\nExecStart=\nExecStart=-{RSYNC_BIN} --daemon --config={CONF} --bwlimit={}\n",
            s.send_limit_kib
        )
    })
}

/// The sshd drop-in, written whether rsync over SSH is on or not: members of `rynas-rsync`
/// without a shell get the gate only, never a terminal or forwarding; they pass `AllowGroups`
/// only while rsync over SSH is on (`ssh_on`), and are refused while it is off unless they
/// have SFTP. `rynas-rsync` is not one of the SSH service's base groups.
pub fn sshd_dropin(ssh_on: bool) -> String {
    let mut t = format!(
        "# Managed by rynas (File services > rsync): changes here are replaced.\n\
         # Members of {SSH_RSYNC_GROUP} without a shell get the rsync gate only (rsync modules while rsync\n\
         # over SSH is on, SFTP for those also in {SSH_SFTP_GROUP}): no terminal, no forwarding of any kind.\n\
         Match Group {SSH_RSYNC_GROUP},!rynas-ssh\n    ForceCommand {HELPER}\n"
    );
    for l in [
        "DisableForwarding yes",
        "PermitTTY no",
        "AllowAgentForwarding no",
        "AllowTcpForwarding no",
        "AllowStreamLocalForwarding no",
        "PermitTunnel no",
        "X11Forwarding no",
        "PermitUserRC no",
    ] {
        t.push_str("    ");
        t.push_str(l);
        t.push('\n');
    }
    if ssh_on {
        // inside the Match it replaces the SSH service's AllowGroups for these users only:
        // allowed while rsync over SSH is on, whoever else may log in
        t.push_str(&format!("    AllowGroups {SSH_RSYNC_GROUP}\n"));
    } else {
        // off: nothing for them over SSH (SFTP members keep SFTP through the gate)
        t.push_str(&format!(
            "\n# rsync over SSH is off: members without a shell or SFTP may not log in.\n\
             Match Group {SSH_RSYNC_GROUP},!rynas-ssh,!{SSH_SFTP_GROUP}\n    DenyGroups {SSH_RSYNC_GROUP}\n"
        ));
    }
    t
}

// ------------------------------------------------------------------ the SSH gate

/// OpenSSH's SFTP server on Debian.
pub const SFTP_SERVER: &str = "/usr/lib/openssh/sftp-server";

/// What the gate does with the command an SSH client sent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GateAction {
    /// `exec` this argv (no shell).
    Exec(Vec<String>),
    /// Refused: the line for the client.
    Refuse(String),
}

/// The daemon's send limit in the service drop-in, if any.
pub fn bwlimit_of(dropin: &str) -> Option<u32> {
    dropin.split_whitespace().find_map(|w| w.strip_prefix("--bwlimit=")).and_then(|v| v.parse().ok())
}

/// The gate's decision for `cmd` (`SSH_ORIGINAL_COMMAND`): rsync's daemon over SSH
/// (`rsync --server --daemon .`, what `rsync -e ssh user@nas::module` sends) when rsync
/// over SSH is on (`ssh_on`: [`SSH_CONF`] exists), SFTP for members of `rynas-sftp`,
/// nothing else. Paths outside the modules (`rsync -e ssh src user@nas:/path`) are refused.
pub fn gate(cmd: &str, in_sftp: bool, ssh_on: bool, bwlimit: Option<u32>) -> GateAction {
    let w: Vec<&str> = cmd.split_whitespace().collect();
    let hint = "this account may use rsync modules only: rsync -av -e ssh <files> user@nas::<share>/";
    match w.as_slice() {
        [rsync, "--server", "--daemon", "."] if *rsync == "rsync" || *rsync == RSYNC_BIN => {
            if !ssh_on {
                return GateAction::Refuse("rsync over SSH is turned off on this NAS".into());
            }
            let mut argv = vec![RSYNC_BIN.to_string(), "--server".into(), "--daemon".into(), format!("--config={SSH_CONF}")];
            if let Some(b) = bwlimit {
                argv.push(format!("--bwlimit={b}"));
            }
            argv.push(".".into());
            GateAction::Exec(argv)
        }
        [prog, ..] if in_sftp && (*prog == "internal-sftp" || prog.ends_with("/sftp-server")) => {
            GateAction::Exec(vec![SFTP_SERVER.to_string()])
        }
        [rsync, "--server", ..] if *rsync == "rsync" || *rsync == RSYNC_BIN => GateAction::Refuse(hint.into()),
        _ => GateAction::Refuse(hint.into()),
    }
}

// ------------------------------------------------------------------ settings

pub const PORT_MIN: u16 = 1;
pub const MAX_CONNECTIONS: u32 = 1000;
pub const TIMEOUT_MAX: u32 = 86_400;

/// Checks and normalizes the global settings (`allow_from` with `normal`, the firewall's
/// address normalizer).
pub fn validate_settings(s: &mut RsyncSettings, normal: &dyn Fn(&str) -> Option<String>) -> Result<(), (String, String)> {
    let bad = |f: &str, m: String| Err((f.to_string(), m));
    if s.port < PORT_MIN {
        return bad("port", "the rsync port must be 1-65535".into());
    }
    if [22, 80, 443, 445, 139, 2049, 8080, 8443].contains(&s.port) && s.port != 873 {
        return bad("port", format!("port {} is used by another service", s.port));
    }
    if !(1..=MAX_CONNECTIONS).contains(&s.max_connections) {
        return bad("max_connections", format!("connections at once must be 1-{MAX_CONNECTIONS}"));
    }
    if !(1..=s.max_connections).contains(&s.max_per_source) {
        return bad("max_per_source", "connections per address must be 1 to the connections at once".into());
    }
    if !(30..=TIMEOUT_MAX).contains(&s.timeout_s) {
        return bad("timeout_s", format!("the timeout must be 30-{TIMEOUT_MAX} seconds"));
    }
    let mut out = Vec::new();
    for a in &s.allow_from {
        let Some(n) = normal(a) else {
            return bad("allow_from", format!("{a} is not an address or a network"));
        };
        if !out.contains(&n) {
            out.push(n);
        }
    }
    s.allow_from = out;
    Ok(())
}

// ------------------------------------------------------------------ passwords

/// The rsync passwords: `user` → password, read from the secrets file below `root`.
pub fn read_secrets(root: &Path) -> BTreeMap<String, String> {
    std::fs::read_to_string(secrets_path(root)).map(|t| parse_secrets(&t)).unwrap_or_default()
}

pub fn secrets_path(root: &Path) -> PathBuf {
    rynas_config::files::under_root(root, Path::new(SECRETS))
}

pub fn parse_secrets(t: &str) -> BTreeMap<String, String> {
    t.lines()
        .filter(|l| !l.starts_with('#'))
        .filter_map(|l| l.split_once(':'))
        .filter(|(u, p)| !u.is_empty() && !p.is_empty())
        .map(|(u, p)| (u.to_string(), p.to_string()))
        .collect()
}

pub fn render_secrets(m: &BTreeMap<String, String>) -> String {
    let mut t = String::from("# rsync passwords, written by rynas (File services > rsync). Root only.\n");
    for (u, p) in m {
        t.push_str(&format!("{u}:{p}\n"));
    }
    t
}

/// Writes the secrets file: a new file root 0600, then renamed over the old one.
pub fn write_secrets(root: &Path, m: &BTreeMap<String, String>) -> std::io::Result<()> {
    let path = secrets_path(root);
    if let Some(d) = path.parent() {
        std::fs::create_dir_all(d)?;
    }
    let tmp = path.with_extension("secrets.rynas-new");
    let _ = std::fs::remove_file(&tmp);
    {
        let mut f = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&tmp)?;
        f.write_all(render_secrets(m).as_bytes())?;
        f.sync_all()?;
    }
    std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))?;
    std::fs::rename(&tmp, &path)
}

/// Keeps only the lines of `keep` (users with rsync access); `true` when a line went. Under
/// the secrets lock ([`update_secrets`]).
pub fn retain_secrets(root: &Path, keep: &dyn Fn(&str) -> bool) -> std::io::Result<bool> {
    update_secrets(root, |m| {
        let before = m.len();
        m.retain(|u, _| keep(u));
        m.len() != before
    })
}

/// Read-modify-write of the secrets file under an exclusive lock (`flock` on
/// `rsyncd.secrets.lock` next to it), so two writers (a password set from the page while the
/// users apply drops the lines of users without rsync access) never lose each other's
/// change. `f` changes the passwords and returns a result; the file is written only when the
/// passwords changed.
pub fn update_secrets<T>(root: &Path, f: impl FnOnce(&mut BTreeMap<String, String>) -> T) -> std::io::Result<T> {
    use std::os::fd::AsRawFd;
    let path = secrets_path(root);
    if let Some(d) = path.parent() {
        std::fs::create_dir_all(d)?;
    }
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .open(path.with_extension("secrets.lock"))?;
    // SAFETY: flock on a descriptor owned here; released when `lock` is closed
    if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX) } < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // a file that cannot be read is no empty one: written again from nothing, every other
    // user would lose the password
    let before = match std::fs::read_to_string(&path) {
        Ok(t) => parse_secrets(&t),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => BTreeMap::new(),
        Err(e) => return Err(e),
    };
    let mut m = before.clone();
    let out = f(&mut m);
    if m != before {
        write_secrets(root, &m)?;
    }
    drop(lock);
    Ok(out)
}

// ------------------------------------------------------------------ account check

/// The daemon's `pre-xfer exec` check (`rynas-rsync-helper account`, as root, after the
/// password, before the transfer): `user` must have a shadow entry (`shadow`, the text of
/// `/etc/shadow`) whose account is not expired on `today` (days since 1970-01-01; a disabled
/// user is expired since day 1, as `usermod -e 1` leaves it) and must be a member of
/// [`GROUP`] (`group`, the text of `/etc/group`). Checked at every connection, so a user
/// disabled or past the expiry date is refused at once, with no file to write again (the
/// rsync password is kept for when the account is enabled again). rsync over SSH needs no
/// such check: sshd's PAM account phase refuses expired accounts.
pub fn account_check(shadow: &str, group: &str, user: &str, today: i64) -> Result<(), String> {
    if user.is_empty() {
        return Err("no user".into());
    }
    let Some(fields) = shadow.lines().map(|l| l.split(':').collect::<Vec<_>>()).find(|f| f.first() == Some(&user)) else {
        return Err(format!("{user} is not an account of this NAS"));
    };
    if let Some(exp) = fields.get(7).and_then(|e| e.trim().parse::<i64>().ok())
        && exp >= 0
        && today >= exp
    {
        return Err(format!("the account {user} is disabled or expired"));
    }
    let member = group
        .lines()
        .map(|l| l.split(':').collect::<Vec<_>>())
        .any(|f| f.first() == Some(&GROUP) && f.get(3).is_some_and(|m| m.split(',').any(|x| x.trim() == user)));
    if !member {
        return Err(format!("{user} has no rsync access"));
    }
    Ok(())
}

/// A password given by an administrator: 8-128 printable ASCII characters, no spaces at
/// the ends (rsync reads the rest of the line).
pub fn check_password(p: &str) -> Result<(), String> {
    if !(8..=128).contains(&p.len()) {
        return Err("the rsync password must be 8-128 characters".into());
    }
    if !p.bytes().all(|b| (0x20..0x7f).contains(&b)) {
        return Err("the rsync password may use printable ASCII characters only".into());
    }
    if p.trim() != p {
        return Err("the rsync password cannot start or end with a space".into());
    }
    Ok(())
}

const ALPHABET: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz23456789-_";

/// 24 random characters from a URL-safe alphabet without look-alikes.
pub fn generate_password() -> Result<String, String> {
    let mut out = String::with_capacity(24);
    while out.len() < 24 {
        let mut b = [0u8; 32];
        getrandom::fill(&mut b).map_err(|e| format!("no random password: {e}"))?;
        // rejection sampling: no bias towards the first characters
        let lim = 256 - (256 % ALPHABET.len());
        for x in b {
            if (x as usize) < lim && out.len() < 24 {
                out.push(ALPHABET[x as usize % ALPHABET.len()] as char);
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rynas_api_types::{Permission, ShareRsync};

    fn perm(kind: PrincipalKind, name: &str, access: Access) -> Permission {
        Permission { kind, name: name.into(), access }
    }

    fn share(name: &str, perms: Vec<Permission>, r: ShareRsync) -> Share {
        Share { name: name.into(), path: format!("/volume1/{name}"), permissions: perms, rsync: r, ..Share::default() }
    }

    fn on() -> ShareRsync {
        ShareRsync { enabled: true, ..ShareRsync::default() }
    }


    /// The generated settings against a real `rsync --daemon` on a loopback port, as the test
    /// user: only what needs root is taken out (setuid to the client user, chroot, the syslog
    /// and the audit hook); modules, `auth users`, `read only`, refused options, the secrets
    /// file and `hosts allow` are as rynas writes them. Skipped without /usr/bin/rsync.
    #[test]
    fn a_real_rsync_daemon_enforces_the_generated_rules() {
        use std::process::{Command, Stdio};
        if !Path::new(RSYNC_BIN).exists() {
            eprintln!("skipped: no {RSYNC_BIN}");
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let mk = |n: &str| {
            let p = dir.join(n);
            std::fs::create_dir_all(&p).unwrap();
            p.to_string_lossy().into_owned()
        };
        let team = Share {
            path: mk("team"),
            ..share(
                "team",
                vec![
                    perm(PrincipalKind::User, "alice", Access::Rw),
                    perm(PrincipalKind::User, "bob", Access::Ro),
                    perm(PrincipalKind::User, "carol", Access::Deny),
                    perm(PrincipalKind::User, "dave", Access::Rw),
                ],
                on(),
            )
        };
        let vault = Share {
            path: mk("vault"),
            ..share("vault", vec![perm(PrincipalKind::User, "alice", Access::Rw)], ShareRsync { allow_delete: false, ..on() })
        };
        let nobody = Share { path: mk("nobody"), ..share("nobody", vec![perm(PrincipalKind::User, "alice", Access::Deny)], on()) };
        std::fs::write(dir.join("vault/keep.txt"), "kept").unwrap();
        let s = RsyncSettings { enabled: true, ..RsyncSettings::default() };
        let conf = render_conf(&s, &[&team, &vault, &nobody], &hosts_allow(&s, &[]));
        let secrets = dir.join("secrets");
        let conf: String = conf
            .lines()
            .filter(|l| !l.starts_with("uid =") && !l.starts_with("gid =") && !l.starts_with("post-xfer exec") && !l.starts_with("syslog"))
            .map(|l| match l {
                "use chroot = yes" => "use chroot = no".to_string(),
                // the account check stands in for the helper (not built here): dave is a
                // disabled account, refused after a right password
                l if l.starts_with("pre-xfer exec") => "pre-xfer exec = test \"$RSYNC_USER_NAME\" != dave".to_string(),
                l if l.starts_with("lock file") => format!("lock file = {}", dir.join("lock").display()),
                l if l.starts_with("secrets file") => format!("secrets file = {}", secrets.display()),
                l => l.to_string(),
            })
            .map(|l| l + "\n")
            .collect::<String>();
        // the log and pid files among the globals, before the first module
        let conf = conf.replacen(
            "reverse lookup = no\n",
            &format!("reverse lookup = no\nlog file = {}\npid file = {}\n", dir.join("log").display(), dir.join("pid").display()),
            1,
        );
        let conf_path = dir.join("rsyncd.conf");
        std::fs::write(&conf_path, conf).unwrap();
        let m: BTreeMap<String, String> =
            [("alice", "alice-secret-1"), ("bob", "bob-secret-22"), ("carol", "carol-secret-3"), ("dave", "dave-secret-44")].into_iter().map(|(a, b)| (a.into(), b.into())).collect();
        std::fs::write(&secrets, render_secrets(&m)).unwrap();
        std::fs::set_permissions(&secrets, std::os::unix::fs::PermissionsExt::from_mode(0o600)).unwrap();
        let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let mut daemon = Command::new(RSYNC_BIN)
            .args(["--daemon", "--no-detach", "--address=127.0.0.1", &format!("--port={port}"), &format!("--config={}", conf_path.display())])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        struct Kill<'a>(&'a mut std::process::Child);
        impl Drop for Kill<'_> {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
        let _guard = Kill(&mut daemon);
        let up = (0..100).any(|_| {
            std::thread::sleep(std::time::Duration::from_millis(50));
            std::net::TcpStream::connect(("127.0.0.1", port)).is_ok()
        });
        assert!(up, "daemon did not start: {}", std::fs::read_to_string(dir.join("log")).unwrap_or_default());
        let src = dir.join("src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("a.txt"), "hello").unwrap();
        let rsync = |user: &str, pw: &str, args: &[&str]| -> (bool, String) {
            let out = Command::new(RSYNC_BIN)
                .env("RSYNC_PASSWORD", pw)
                .arg("--contimeout=5")
                .args(args.iter().map(|a| a.replace("URL", &format!("rsync://{user}@127.0.0.1:{port}"))))
                .output()
                .unwrap();
            (out.status.success(), format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr)))
        };
        let src_s = format!("{}/", src.display());
        // listing: only modules somebody may use
        let (ok, list) = rsync("alice", "alice-secret-1", &["URL/"]);
        assert!(ok && list.contains("team") && list.contains("vault") && !list.contains("nobody"), "{list}");
        // read and write
        let (ok, out) = rsync("alice", "alice-secret-1", &["-r", &src_s, "URL/team/"]);
        assert!(ok, "{out}");
        assert_eq!(std::fs::read_to_string(dir.join("team/a.txt")).unwrap(), "hello");
        // a wrong password, a read-only user writing, a denied user, an unknown user
        assert!(!rsync("alice", "wrong-password", &["URL/team/"]).0);
        let (ok, out) = rsync("bob", "bob-secret-22", &["-r", &src_s, "URL/team/sub/"]);
        assert!(!ok && out.contains("read only"), "{out}");
        let pulled = dir.join("pulled");
        assert!(rsync("bob", "bob-secret-22", &["-r", "URL/team/", &format!("{}/", pulled.display())]).0);
        assert!(pulled.join("a.txt").exists());
        assert!(!rsync("carol", "carol-secret-3", &["URL/team/"]).0);
        assert!(!rsync("mallory", "alice-secret-1", &["URL/team/"]).0);
        // a disabled account: the right password, refused by the pre-transfer check
        let (ok, out) = rsync("dave", "dave-secret-44", &["-r", &src_s, "URL/team/dave/"]);
        assert!(!ok, "{out}");
        assert!(!dir.join("team/dave").exists());
        // deletions refused: a mirroring client cannot empty the backup target
        let (ok, out) = rsync("alice", "alice-secret-1", &["-r", "--delete", &src_s, "URL/vault/"]);
        assert!(!ok, "{out}");
        assert!(dir.join("vault/keep.txt").exists());
    }

    #[test]
    fn auth_users_order_gives_the_matrix_precedence() {
        let s = share(
            "photos",
            vec![
                perm(PrincipalKind::User, "bob", Access::Ro),
                perm(PrincipalKind::Group, "staff", Access::Rw),
                perm(PrincipalKind::User, "carol", Access::Deny),
                perm(PrincipalKind::User, "alice", Access::Rw),
            ],
            on(),
        );
        assert_eq!(auth_users(&s), ["carol:deny", "@staff:rw", "alice:rw", "bob:ro"]);
        let capped = share("p", s.permissions.clone(), ShareRsync { read_only: true, ..on() });
        assert_eq!(auth_users(&capped), ["carol:deny", "@staff:ro", "alice:ro", "bob:ro"]);
        // nobody but denials, or nobody at all: no module (never anonymous)
        assert!(auth_users(&share("x", vec![perm(PrincipalKind::User, "a", Access::Deny)], on())).is_empty());
        assert!(auth_users(&share("x", vec![], on())).is_empty());
    }

    #[test]
    fn hosts_allow_from_local_networks_or_the_list() {
        let local = vec!["10.0.0.0/8".to_string(), "2001:db8:1::/64".to_string()];
        let s = RsyncSettings::default();
        assert_eq!(hosts_allow(&s, &local), ["127.0.0.0/8", "::1", "10.0.0.0/8", "2001:db8:1::/64", "100.64.0.0/10"]);
        let s = RsyncSettings { allow_from: vec!["192.0.2.7".into()], ..RsyncSettings::default() };
        assert_eq!(hosts_allow(&s, &local), ["127.0.0.0/8", "::1", "192.0.2.7"]);
    }

    #[test]
    fn golden_rsyncd_conf() {
        let s = RsyncSettings { enabled: true, ..RsyncSettings::default() };
        let photos = Share {
            description: "Family photos\nsecond line".into(),
            ..share(
                "photos",
                vec![
                    perm(PrincipalKind::User, "alice", Access::Rw),
                    perm(PrincipalKind::User, "bob", Access::Ro),
                    perm(PrincipalKind::User, "carol", Access::Deny),
                ],
                on(),
            )
        };
        let backup = share(
            "backup",
            vec![perm(PrincipalKind::User, "nas2", Access::Rw)],
            ShareRsync { keep_owners: true, allow_delete: false, max_connections: 2, ..on() },
        );
        let readers = share("docs", vec![perm(PrincipalKind::Group, "staff", Access::Ro)], on());
        let empty = share("nobody", vec![], on());
        let hosts = hosts_allow(&s, &["10.0.0.0/8".into(), "172.16.0.0/12".into(), "192.168.0.0/16".into(), "fc00::/7".into(), "fe80::/10".into()]);
        let text = render_conf(&s, &[&photos, &backup, &readers, &empty], &hosts);
        assert_eq!(text, include_str!("golden/rsyncd.conf"));
        let ssh = render_ssh_conf(&s, &[&photos, &backup, &readers, &empty]);
        assert_eq!(ssh, include_str!("golden/rsyncd-ssh.conf"));
    }

    #[test]
    fn unit_dropins() {
        let s = RsyncSettings { port: 8873, max_connections: 8, max_per_source: 2, ..RsyncSettings::default() };
        let t = socket_dropin(&s);
        assert!(t.contains("ListenStream=\nListenStream=8873\nMaxConnections=8\nMaxConnectionsPerSource=2\n"), "{t}");
        assert_eq!(service_dropin(&s), None);
        let s = RsyncSettings { send_limit_kib: 5000, ..s };
        assert!(service_dropin(&s).unwrap().contains("ExecStart=\nExecStart=-/usr/bin/rsync --daemon --config=/etc/rynas/rsyncd.conf --bwlimit=5000\n"));
        // rsync over SSH on: the gate, nothing else, and allowed in whatever the SSH service's list
        let d = sshd_dropin(true);
        assert!(d.contains("Match Group rynas-rsync,!rynas-ssh\n    ForceCommand /usr/libexec/rynas/rynas-rsync-helper\n"), "{d}");
        for l in ["DisableForwarding yes", "PermitTTY no", "AllowAgentForwarding no", "AllowTcpForwarding no", "X11Forwarding no", "AllowGroups rynas-rsync"] {
            assert!(d.contains(&format!("    {l}\n")), "{l}: {d}");
        }
        assert!(!d.contains("DenyGroups"), "{d}");
        // off: the same restrictions stay (a member can never get a terminal or a tunnel), no
        // AllowGroups, and members without SFTP are refused
        let d = sshd_dropin(false);
        assert!(d.contains("Match Group rynas-rsync,!rynas-ssh\n    ForceCommand /usr/libexec/rynas/rynas-rsync-helper\n"), "{d}");
        assert!(d.contains("    DisableForwarding yes\n") && d.contains("    PermitTTY no\n"), "{d}");
        assert!(!d.contains("AllowGroups"), "{d}");
        assert!(d.contains("Match Group rynas-rsync,!rynas-ssh,!rynas-sftp\n    DenyGroups rynas-rsync\n"), "{d}");
        // the SSH service's own list no longer carries the group
        assert!(!rynas_api_types::ssh::SSH_BASE_GROUPS.contains(&GROUP));
    }

    #[test]
    fn settings_validation() {
        let normal = |s: &str| crate::firewall::normal_net(s);
        let mut s = RsyncSettings { allow_from: vec!["192.0.2.0/24".into(), " 192.0.2.0/24".into()], ..RsyncSettings::default() };
        validate_settings(&mut s, &normal).unwrap();
        assert_eq!(s.allow_from, ["192.0.2.0/24"]);
        for bad in [
            RsyncSettings { port: 0, ..RsyncSettings::default() },
            RsyncSettings { port: 445, ..RsyncSettings::default() },
            RsyncSettings { max_connections: 0, ..RsyncSettings::default() },
            RsyncSettings { max_per_source: 17, ..RsyncSettings::default() },
            RsyncSettings { timeout_s: 5, ..RsyncSettings::default() },
            RsyncSettings { allow_from: vec!["not a net".into()], ..RsyncSettings::default() },
        ] {
            let mut b = bad.clone();
            assert!(validate_settings(&mut b, &normal).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn secrets_file_is_private_and_rewritten() {
        let d = tempfile::tempdir().unwrap();
        let mut m = BTreeMap::new();
        m.insert("alice".to_string(), "pw:with:colons".to_string());
        m.insert("bob".to_string(), "secret-bob".to_string());
        write_secrets(d.path(), &m).unwrap();
        let p = secrets_path(d.path());
        assert_eq!(std::fs::metadata(&p).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(read_secrets(d.path()), m);
        assert!(retain_secrets(d.path(), &|u| u == "alice").unwrap());
        assert!(!retain_secrets(d.path(), &|u| u == "alice").unwrap());
        assert_eq!(read_secrets(d.path()).keys().collect::<Vec<_>>(), ["alice"]);
        assert_eq!(std::fs::metadata(&p).unwrap().permissions().mode() & 0o777, 0o600);
        // a file that cannot be read (edited by hand, not UTF-8) is never written from nothing
        std::fs::write(&p, b"alice:one\nbob:\xff\n").unwrap();
        assert!(update_secrets(d.path(), |m| m.insert("carol".into(), "three".into())).is_err());
        assert_eq!(std::fs::read(&p).unwrap(), b"alice:one\nbob:\xff\n");
    }

    #[test]
    fn gate_runs_rsync_modules_and_sftp_only() {
        let daemon = gate("rsync --server --daemon .", false, true, None);
        assert_eq!(daemon, GateAction::Exec(vec![RSYNC_BIN.into(), "--server".into(), "--daemon".into(), format!("--config={SSH_CONF}"), ".".into()]));
        match gate("/usr/bin/rsync --server --daemon .", false, true, Some(500)) {
            GateAction::Exec(a) => assert!(a.contains(&"--bwlimit=500".to_string())),
            r => panic!("{r:?}"),
        }
        assert!(matches!(gate("rsync --server --daemon .", false, false, None), GateAction::Refuse(_)));
        assert_eq!(gate("/usr/lib/openssh/sftp-server", true, false, None), GateAction::Exec(vec![SFTP_SERVER.into()]));
        assert_eq!(gate("internal-sftp", true, true, None), GateAction::Exec(vec![SFTP_SERVER.into()]));
        for bad in [
            ("internal-sftp", false),
            ("rsync --server -vlogDtpre.iLsfxCIvu . /etc", true),
            ("rsync --server --sender -vlogDtpre.iLsfxCIvu . /volume1/x", true),
            ("rsync --server --daemon . ; sh", true),
            ("sh -c id", true),
            ("", true),
            ("bash", true),
        ] {
            assert!(matches!(gate(bad.0, bad.1, true, None), GateAction::Refuse(_)), "{bad:?}");
        }
        assert_eq!(bwlimit_of(&service_dropin(&RsyncSettings { send_limit_kib: 77, ..RsyncSettings::default() }).unwrap()), Some(77));
    }

    #[test]
    fn secrets_updates_at_once_lose_nothing() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().to_path_buf();
        write_secrets(&root, &BTreeMap::from([("keep".to_string(), "keep-password".to_string())])).unwrap();
        // writers setting passwords while others drop lines: every change survives
        std::thread::scope(|s| {
            for i in 0..16 {
                let root = &root;
                s.spawn(move || {
                    for j in 0..10 {
                        update_secrets(root, |m| {
                            m.insert(format!("u{i}-{j}"), format!("password-{i}-{j}"));
                            // widen the window between read and write
                            std::thread::yield_now();
                        })
                        .unwrap();
                    }
                    retain_secrets(root, &|u| u != format!("u{i}-0")).unwrap();
                });
            }
        });
        let m = read_secrets(&root);
        assert_eq!(m.len(), 1 + 16 * 9, "{:?}", m.keys().collect::<Vec<_>>());
        assert!(m.contains_key("keep") && m.contains_key("u7-9") && !m.contains_key("u7-0"));
        assert_eq!(std::fs::metadata(secrets_path(&root)).unwrap().permissions().mode() & 0o777, 0o600);
    }

    #[test]
    fn account_check_refuses_disabled_expired_and_outsiders() {
        let shadow = "alice:$y$x:20000:0:99999:7:::\n\
                      bob:$y$x:20000:0:99999:7::1:\n\
                      carol:$y$x:20000:0:99999:7::20500:\n\
                      dave:$y$x:20000:0:99999:7:::\n";
        let group = "users:x:100:\nrynas-rsync:x:990:alice,bob,carol\n";
        // a usable account with rsync access
        account_check(shadow, group, "alice", 20400).unwrap();
        // disabled (expired since day 1)
        assert!(account_check(shadow, group, "bob", 20400).unwrap_err().contains("disabled or expired"));
        // an expiry date: usable before it, refused from that day on (as PAM)
        account_check(shadow, group, "carol", 20499).unwrap();
        assert!(account_check(shadow, group, "carol", 20500).is_err());
        // no rsync access, no account, no user
        assert!(account_check(shadow, group, "dave", 20400).unwrap_err().contains("no rsync access"));
        assert!(account_check(shadow, group, "mallory", 20400).is_err());
        assert!(account_check(shadow, group, "", 20400).is_err());
    }

    #[test]
    fn passwords() {
        let p = generate_password().unwrap();
        assert_eq!(p.len(), 24);
        assert!(p.bytes().all(|b| ALPHABET.contains(&b)));
        assert_ne!(p, generate_password().unwrap());
        check_password(&p).unwrap();
        assert!(check_password("short").is_err());
        assert!(check_password(" leading-space").is_err());
        assert!(check_password("new\nline-pass").is_err());
    }
}
