//! `rynas-rsync-helper`, three jobs of the rsync service (`docs/phase2/rsync.md`):
//!
//! - **the SSH gate**: login shell of users with rsync access and no shell, and sshd's
//!   `ForceCommand` for them (`/etc/ssh/sshd_config.d/00-rynas-rsync.conf`). It reads the
//!   client's command (`SSH_ORIGINAL_COMMAND`, or `-c <command>` as a login shell) and runs,
//!   without a shell, only rsync's daemon over SSH on the modules of
//!   `/etc/rynas/rsyncd-ssh.conf` (while rsync over SSH is on), or the SFTP server for
//!   members of `rynas-sftp`; anything else is refused ([`rynas_services::rsync::gate`]);
//! - **`account`**: the daemon's `pre-xfer exec` (root, after the password, before the
//!   transfer): refuses a disabled or expired account, or one without rsync access;
//! - **`event`**: the daemon's `post-xfer exec` (root, outside the chroot, once per session):
//!   one audit line in the journal from rsync's environment, never from the command line.
//!
//! Every decision goes to syslog (`rynas-rsyncd`, facility `daemon`).

use std::ffi::CString;
use std::os::unix::process::CommandExt;
use std::process::ExitCode;

use rynas_services::rsync::{self, GateAction};

fn log(prio: libc::c_int, msg: &str) {
    let text = CString::new(msg.replace('\0', " ")).unwrap_or_default();
    // SAFETY: static identity, "%s" format with one NUL-terminated argument
    unsafe {
        libc::openlog(c"rynas-rsyncd".as_ptr(), libc::LOG_PID, libc::LOG_DAEMON);
        libc::syslog(prio, c"%s".as_ptr(), text.as_ptr());
    }
}

/// An environment value fit for one log line.
fn env_word(name: &str) -> String {
    let v = std::env::var(name).unwrap_or_default();
    let v: String = v.chars().filter(|c| !c.is_control()).take(128).collect();
    if v.is_empty() { "-".into() } else { v }
}

fn event() -> ExitCode {
    log(
        libc::LOG_INFO,
        &format!(
            "rynas::audit: rsync session module={} user={} from={} exit={}",
            env_word("RSYNC_MODULE_NAME"),
            env_word("RSYNC_USER_NAME"),
            env_word("RSYNC_HOST_ADDR"),
            env_word("RSYNC_EXIT_STATUS")
        ),
    );
    ExitCode::SUCCESS
}

/// The daemon's `pre-xfer exec` (root, outside the chroot, after the password): the account
/// must not be disabled or expired and must still have rsync access
/// ([`rsync::account_check`]); anything unreadable refuses. A refusal stops the session
/// before any transfer; the line on stdout reaches the client.
fn account() -> ExitCode {
    let user = std::env::var("RSYNC_USER_NAME").unwrap_or_default();
    let today = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| (d.as_secs() / 86_400) as i64).unwrap_or(0);
    let r = match (std::fs::read_to_string("/etc/shadow"), std::fs::read_to_string("/etc/group")) {
        (Ok(shadow), Ok(group)) => rsync::account_check(&shadow, &group, &user, today),
        (Err(e), _) | (_, Err(e)) => Err(format!("cannot read the accounts: {e}")),
    };
    match r {
        Ok(()) => ExitCode::SUCCESS,
        Err(why) => {
            log(
                libc::LOG_WARNING,
                &format!("rsync session refused: user={} module={} from={}: {why}", env_word("RSYNC_USER_NAME"), env_word("RSYNC_MODULE_NAME"), env_word("RSYNC_HOST_ADDR")),
            );
            println!("rynas: access refused: {why}");
            ExitCode::from(1)
        }
    }
}

fn user_name() -> String {
    nix::unistd::User::from_uid(nix::unistd::getuid())
        .ok()
        .flatten()
        .map(|u| u.name)
        .unwrap_or_else(|| nix::unistd::getuid().to_string())
}

/// The process is in `group` (sshd set the user's groups before running us).
fn in_group(group: &str) -> bool {
    let Ok(Some(g)) = nix::unistd::Group::from_name(group) else { return false };
    nix::unistd::getgid() == g.gid || nix::unistd::getgroups().is_ok_and(|v| v.contains(&g.gid))
}

fn gate(args: &[String]) -> ExitCode {
    // as forced command the client's command is in SSH_ORIGINAL_COMMAND; as a login shell
    // without sshd's Match (`<shell> -c <command>`) in the arguments
    let cmd = std::env::var("SSH_ORIGINAL_COMMAND").ok().or_else(|| match args {
        [_, c, cmd] if c == "-c" && cmd != rsync::HELPER => Some(cmd.clone()),
        _ => None,
    });
    let cmd = cmd.unwrap_or_default();
    let user = user_name();
    let from = std::env::var("SSH_CLIENT").ok().and_then(|c| c.split_whitespace().next().map(str::to_string)).unwrap_or_else(|| "-".into());
    let ssh_on = std::path::Path::new(rsync::SSH_CONF).exists();
    let bwlimit = std::fs::read_to_string(rsync::SERVICE_DROPIN).ok().and_then(|t| rsync::bwlimit_of(&t));
    match rsync::gate(&cmd, in_group(rynas_api_types::ssh::SSH_SFTP_GROUP), ssh_on, bwlimit) {
        GateAction::Exec(argv) => {
            log(libc::LOG_INFO, &format!("ssh gate: {user} from {from}: {}", argv.join(" ")));
            let err = std::process::Command::new(&argv[0]).args(&argv[1..]).exec();
            log(libc::LOG_ERR, &format!("ssh gate: {user}: cannot run {}: {err}", argv[0]));
            eprintln!("rynas: cannot run {}: {err}", argv[0]);
            ExitCode::from(1)
        }
        GateAction::Refuse(why) => {
            let shown: String = cmd.chars().filter(|c| !c.is_control()).take(200).collect();
            log(libc::LOG_WARNING, &format!("ssh gate: {user} from {from}: refused {shown:?}"));
            eprintln!("rynas: {why}");
            ExitCode::from(1)
        }
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(String::as_str) == Some("event") && args.len() == 2 {
        return event();
    }
    if args.get(1).map(String::as_str) == Some("account") && args.len() == 2 {
        return account();
    }
    gate(&args)
}
