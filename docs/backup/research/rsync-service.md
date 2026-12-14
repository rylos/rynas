# rsync service: research and design

Status: implemented (2026-12-14), see `../../phase2/rsync.md` for what was built and where it
differs (groups as `@group`, the gate as login shell, v1 limits). Refines the rsync part of D-FILESVC
(`../../phase0/05-decisions.md`, `../../research/file-services.md` §5). Vendor-specific notes
on commercial systems are kept out of the public tree.

## 0. Summary

- **Two ways in, one permission model.** A plain rsync daemon (`rsync://`, port 873) for the
  local network and for backup programs of other NAS systems, and **rsync over SSH** (daemon
  modules over SSH, or plain paths) for everything that crosses an untrusted network. In both
  the transfer runs **as the NAS user** (`uid = %RSYNC_USER_NAME%`, or the SSH login itself),
  so the kernel enforces the share's POSIX ACLs exactly as for SMB, NFS and SFTP (D-FILESVC).
- **Modules are the shares.** Each share gets an rsync switch (like its NFS tab); the module
  is named after the share and its users come from the share × principal matrix
  (deny > read/write > read only), restricted to users with rsync access. Explicit modules on
  a sub-folder are a later, advanced option.
- **Accounts are NAS users.** A user has rsync access or not (users page). The plain daemon
  needs a password stored in clear, so it uses a **separate rsync password** (generated or set,
  shown once, never in `config.db` or exports); SSH uses the account's real password or its
  keys.
- **Safe by default.** Off by default; when on, the daemon answers only the local networks
  (rsync `hosts allow` + the firewall's place rules); the page warns when the firewall would
  let the internet reach port 873. No anonymous modules, chroot on, symlinks munged, device
  options refused, `open noatime`.
- **Idle = nothing running.** A systemd socket (`rynas-rsyncd.socket`, `Accept=yes`) holds the
  port; one short-lived `rsync --daemon` per connection; no process, no timer, no disk access
  while nobody connects.
- **Other NAS systems' backup apps** that offer an "rsync-compatible server" destination work
  against standard rsync: daemon module (plaintext), daemon over SSH with a password
  ("transfer encryption"), or an absolute path over SSH. Their multi-version format is just
  files written through rsync; rynas stores it but cannot read it (the UI says so) and
  recommends the single-version copy + rynas snapshots of the share instead.

## 1. Research

### 1.1 rsync itself (upstream 3.5.x, Debian 13 3.5.0+ds1-0+deb13u2)

- **Debian packaging**: trixie ships rsync 3.5.0 (DSA-6527-1 fixed the 2026 symlink-race CVEs,
  e.g. CVE-2026-53797/53801; forky/sid 3.5.2). The package installs `/usr/bin/rsync`,
  `/usr/bin/rrsync` (a **Python 3** script; `python3` is only *Suggested*) and
  `rsync.service` **not enabled** (`dh_installsystemd --no-enable`,
  `ConditionPathExists=/etc/rsyncd.conf`, `ProtectSystem=full`, `PrivateDevices`,
  `NoNewPrivileges`). Upstream's `rsync.socket` (`ListenStream=873`, `Accept=true`) and
  `rsync@.service` (`StandardInput=socket`) are **not** installed by Debian. rynas already
  *Recommends* `rsync` (home moves).
- **rsyncd.conf(5)**, the parameters that matter:
  - identity: `uid`/`gid` (as root; `uid = %RSYNC_USER_NAME%` runs the transfer as the
    authenticated user, `gid = *` gives that user's groups), `use chroot` (unset = try, `yes`
    = required; chroot blocks absolute and escaping symlinks), `numeric ids` (on by default
    in a chroot), `fake super` (owners, modes, devices and ACLs of the sender kept in
    `user.rsync.%stat` xattrs, no root needed), `munge symlinks` (on by default in a plain
    chroot), `insecure links` (must stay off: re-opens the 2026 CVEs);
  - access: `read only` (default yes), `write only`, `auth users` (users and `@group`, with
    `:ro`/`:rw`/`:deny`, first match wins; without it the module is **anonymous**),
    `secrets file` (`user:password`, `strict modes` refuses one readable by others or not
    owned by root), `auth digest`, `hosts allow`/`hosts deny`, `list` (hidden modules; also
    invisible to hosts denied), `max connections` (+ `lock file`), `timeout`, `refuse
    options` (`copy-devices`/`write-devices` refused by default; `delete*` to forbid
    deletions), `max verbosity`, `reverse lookup` (global, at connect time: turn off);
  - logging: syslog (`syslog facility`, `syslog tag`) or `log file`, `transfer logging`,
    `log format` (`%o %h [%a] %m (%u) %f %l`);
  - hooks: `early exec`, `pre-xfer exec`, `post-xfer exec` run **as the daemon user (root),
    outside the chroot**, with `RSYNC_MODULE_NAME`, `RSYNC_USER_NAME`, `RSYNC_HOST_ADDR`,
    `RSYNC_EXIT_STATUS`…; `%VAR%` values with shell metacharacters abort the transfer.
- **Daemon options**: `--bwlimit=RATE` caps the data **the daemon sends** (clients may ask
  for less, never more); there is no server-side upload cap in stock rsync. `--config=FILE`,
  `--dparam` for global overrides.
- **Daemon over a remote shell**: `rsync -e ssh user@host::module` runs
  `rsync --server --daemon .` through SSH; the single-use daemon reads
  `--config` (default `~/rsyncd.conf` for a non-root user); no chroot or uid switch (it *is*
  the user). A forced command can pin the configuration. This is how "transfer encryption"
  works for other NAS systems' rsync destinations (with a **password** SSH login).
- **rrsync** (`command="rrsync [-ro|-wo] [-munge] [-no-del] [-no-overwrite] DIR"` in
  `authorized_keys`): one directory per key, validated paths, `--copy-links` and
  `--protect-args` refused, an option allow-list; for several directories upstream points at
  daemon-over-SSH with modules. Needs Python 3; with bash as login shell the user's rc files
  run first (use `/bin/sh`).
- **sshd_config(5)**: `ForceCommand` runs through the **user's login shell with `-c`**
  (so `nologin` users cannot get anything but `internal-sftp`), applies to shell, command and
  subsystem requests, exposes the client's command in `SSH_ORIGINAL_COMMAND`, and does not
  stop forwarding (needs `DisableForwarding yes`, `PermitTTY no`). `Match` patterns accept
  lists and negation (`Match Group rynas-rsync,!rynas-ssh`). `PasswordAuthentication` may be
  set inside `Match`.

### 1.2 Open-source NAS systems

| System | rsync server | Notes |
|---|---|---|
| **OpenMediaVault** (`deploy/rsyncd` salt state) | Services › Rsync › Server: port, extra options; **modules** on a shared folder: uid, gid, list, read only, write only, use chroot (path split with `/./`), max connections, hosts allow/deny, auth users with **per-module secrets files** `rsyncd-<module>.secrets` (0600, plaintext passwords stored in the OMV database), lock file per module, extra options | Debian `rsync.service` enabled/disabled; daemon runs all the time; modules are explicit, users are rsync-only names, the transfer identity is a fixed uid/gid (ACLs per NAS user not applied) |
| **TrueNAS CE** | up to 22.12: Services › Rsync + Rsync Modules (path, read/write/rw, max connections, user, group, hosts allow/deny, auxiliary parameters); deprecated in 22.12, moved out of the base system around 23.10 to a community "Rsync Daemon" app; **Rsync Tasks** (push/pull over SSH or to a module, on a schedule) remain | users migrating from other NAS systems lost their rsync target when the service left the base system; SSH recommended |
| rsync in plain Debian | `rsync.service` + hand-written `/etc/rsyncd.conf`; SSH with `rrsync` keys | the usual "how-to" setup |

### 1.3 Commercial NAS systems (generic summary)

- The common pattern is a **File Services › rsync** switch with: an optional **SSH port for
  encrypted transfers** (NAS users log in with their normal account over SSH, daemon modules
  over SSH), **separate "rsync accounts"** only for the plaintext daemon (marked as lowering
  security), **every shared folder implicitly a module** filtered by its permissions, an
  "allowed addresses per user" list, and **speed limits** per user/group (upload and download,
  optionally by schedule; upload caps need a patched rsync).
- Their backup apps offer an **"rsync-compatible server"** destination: daemon mode when a
  module is picked from a list filled by listing the server's modules (`list = yes`), remote
  shell mode when an absolute path is typed; "transfer encryption" only with a non-empty
  password (password SSH login). Two formats: **single-version** (plain files and folders, the
  latest copy, readable anywhere) and **multi-version** (a chunked, deduplicated vendor format
  readable only by the vendor's tools). Field reports confirm both work against a stock Linux
  `rsyncd`; multi-version sometimes needs the target folder created and owned by the account
  first ("directory exists" errors). Destination-side features of their own vault packages
  (task list, concurrency limit, relinking) do not exist on a generic server.
- Some systems also keep a proprietary replication protocol beside rsync; out of scope.

## 2. Principles

1. **Security first**: plaintext daemon only where the network is trusted; rsync over SSH
   everywhere else. No anonymous module, no module outside a share, no root transfers.
2. **One permission source**: the share matrix → per-module `auth users`, and the kernel
   (transfer runs as the user) as the final word, so an ACL edited elsewhere is still obeyed.
3. **Everything generic Debian**: stock `rsync` and OpenSSH, our own units, no patched rsync.
4. **Idle low power**: socket activation, configuration on the system disk only, `open
   noatime`, nothing periodic.
5. **Same apply path as SMB/NFS**: staged change in the `shares` key, rendered files with
   drift detection, rollback on failure.

## 3. Design

### 3.1 Configuration schema (`rynas_api_types::services`)

Global settings sit in `SharesConfig` next to `smb` and `nfs` (one key, because modules are
rendered from all shares); the per-share switch in `Share`; the per-user switch in `LocalUser`.

```rust
/// Global rsync settings (`/etc/rynas/rsyncd.conf`, `rynas-rsyncd.socket`).
pub struct RsyncSettings {
    /// The plain rsync daemon (`rsync://`, TCP `port`). Off by default.
    pub enabled: bool,
    #[serde(default = "default_rsync_port")]      // 873
    pub port: u16,
    /// Daemon modules and paths over SSH for users with rsync access (needs the SSH
    /// service on). Independent of `enabled`.
    #[serde(default)]
    pub ssh: bool,
    /// Password login over SSH for rsync users even when the SSH service has password
    /// login off (other NAS systems' backup apps only send a password).
    #[serde(default)]
    pub ssh_password: bool,
    /// Who may reach the daemon: empty = the local networks of the firewall (private
    /// ranges + home networks + `FwSettings::local_networks`) and VPN cards' networks;
    /// otherwise these addresses/networks only (`hosts allow`).
    #[serde(default)]
    pub allow_from: Vec<String>,
    /// Modules listed to clients (`list = yes`): needed by backup apps that pick the module
    /// from a list. Only allowed hosts see the list.
    #[serde(default = "default_true")]
    pub list_modules: bool,
    /// Cap of the data the NAS sends, KiB/s (`--bwlimit`); 0 = none. Uploads cannot be
    /// capped by stock rsync.
    #[serde(default)]
    pub send_limit_kib: u32,
    /// Connections at once over all modules (socket `MaxConnections`) and per client
    /// address (`MaxConnectionsPerSource`).
    #[serde(default = "default_rsync_max")]        // 16
    pub max_connections: u32,
    #[serde(default = "default_rsync_per_source")] // 4
    pub max_per_source: u32,
    /// Idle timeout, seconds (`timeout`).
    #[serde(default = "default_rsync_timeout")]    // 600
    pub timeout_s: u32,
    /// One journal line per file transferred (`transfer logging`). Off: one line per
    /// connection.
    #[serde(default)]
    pub log_files: bool,
}

/// rsync settings of one share (module `[<share name>]`).
pub struct ShareRsync {
    pub enabled: bool,
    /// Cap for everybody: read only even for users with read/write in the matrix.
    #[serde(default)]
    pub read_only: bool,
    /// Keep the sender's owners, groups, modes and ACLs in xattrs (`fake super`): for
    /// backup targets fed by another NAS. Files are still owned by the user on disk.
    #[serde(default)]
    pub keep_owners: bool,
    /// Allow `--delete*` (off: `refuse options = delete*`, protects a backup target from a
    /// client that deletes).
    #[serde(default = "default_true")]
    pub allow_delete: bool,
    /// Connections at once to this module; 0 = only the global caps.
    #[serde(default)]
    pub max_connections: u32,
}

pub struct LocalUser { /* … */
    /// May use the rsync service (group `rynas-rsync`): daemon modules with the rsync
    /// password, SSH modules/paths with the account's password or keys.
    #[serde(default, skip_serializing_if = "is_false")]
    pub rsync: bool,
}
```

The rsync **password is not configuration**: like the Samba password it goes through rynasd
only (`POST …/rsync/password/{user}`), lands in `/etc/rynas/rsyncd.secrets` (root, 0600,
the only copy) and is never in `config.db`, revisions or `.rynasbak` (after a restore the
accounts show "no rsync password" until one is set again). Generated passwords: 24 random
characters from a URL-safe alphabet, shown once.

### 3.2 Modules

- One module per share with `rsync.enabled`, named after the share (share names are already
  `[A-Za-z0-9][A-Za-z0-9._-]{0,63}`, valid module names).
- Effective access per rsync user from the matrix engine already used for SMB and the
  "explained effective permission" (`perm.rs`): deny → `:deny`, read/write → `:rw` (or
  `:ro` when `read_only`), read only → `:ro`, nothing → not listed. Users without
  `rsync` or without an rsync password are left out of the daemon (they still get the
  module over SSH if they have `rsync`). A module with no user is not rendered (never
  anonymous).
- Shares on an encrypted folder that is locked, on a missing volume, or reached through a
  symlink are skipped with a log line (same checks as NFS).
- The `homes` share is not a module in v1 (each user would need a per-user path:
  `path = <homes>/%RSYNC_USER_NAME%` works, but later).
- **Explicit modules** (a sub-folder of a share, own name, own caps, e.g. one backup target
  per remote NAS) are phase 2: `RsyncModule { name, share, subdir, read_only, keep_owners,
  allow_delete, users: Vec<String> }`, users restricted to those with access to the share.

### 3.3 Rendered daemon configuration

`/etc/rynas/rsyncd.conf` (not `/etc/rsyncd.conf`, so Debian's own `rsync.service` keeps its
condition false and stays inert), mode 0644, golden-tested:

```ini
# rsync daemon settings generated by rynas from the `shares` configuration key.
reverse lookup = no
syslog facility = daemon
syslog tag = rynas-rsyncd
log format = %o %h [%a] %m (%u) %f %l
transfer logging = no
max verbosity = 1
lock file = /run/rynas/rsyncd.lock
secrets file = /etc/rynas/rsyncd.secrets
strict modes = yes
use chroot = yes
munge symlinks = yes
open noatime = yes
timeout = 600
hosts allow = 10.0.0.0/8 172.16.0.0/12 192.168.0.0/16 fc00::/7 fe80::/10 2001:db8:1::/64 100.64.0.0/10
uid = %RSYNC_USER_NAME%
gid = *
read only = yes
list = yes
refuse options = copy-devices write-devices
post-xfer exec = /usr/libexec/rynas/rynas-rsync-event

[photos]
path = /volume1/photos
comment = Family photos
auth users = alice:rw, bob:ro, carol:deny

[backup]
path = /volume1/backup
fake super = yes
numeric ids = yes
max connections = 2
refuse options = copy-devices write-devices delete*
auth users = nas2:rw
```

- Every `auth users` entry is an explicit user with an explicit `:rw|:ro|:deny`: no `@group`
  (rynas expands groups itself, so the result is exactly the explained permission).
- `uid = %RSYNC_USER_NAME%` + `gid = *`: the transfer runs with the user's uid and groups;
  the kernel applies the share's ACLs, quotas (squota) and the `#recycle` folder is not
  involved (rsync deletes directly; documented).
- `post-xfer exec` (root, outside the chroot, runs once per session after it ends): a small
  binary that writes one structured audit line to the journal
  (`target rynas::audit`, `rsync <module> <user> <addr> exit <n>`) without a shell
  (environment variables only, never `%VAR%` in the command).
- Values are validated before rendering (paths without newlines, comments stripped of
  control characters); `rsync --daemon --config=<candidate> --dparam=port=0` cannot dry-run
  a configuration, so validation is ours (like `exportfs`), and the apply ends with a
  self-test (`rsync rsync://127.0.0.1:<port>/` lists the modules) when the daemon is on —
  failure rolls back. `127.0.0.0/8` and `::1` are always in `hosts allow` for that check.

`/etc/rynas/rsyncd.secrets`: `user:password` lines, root:root 0600, rewritten by rynasd
(new file + rename) when a password is set or removed or a user loses `rsync`; the users and
shares appliers only drop lines of users that are gone or lost access.

### 3.4 Units (socket activation)

Shipped in the `rynas` package, not enabled until the service is turned on:

```ini
# rynas-rsyncd.socket
[Unit]
Description=rynas rsync daemon socket
Conflicts=rsync.service
[Socket]
ListenStream=873          # overridden by a drop-in rendered from `port`
Accept=yes
MaxConnections=16         # drop-in: `max_connections`
MaxConnectionsPerSource=4 # drop-in: `max_per_source`
[Install]
WantedBy=sockets.target

# rynas-rsyncd@.service
[Unit]
Description=rynas rsync daemon connection
[Service]
ExecStart=-/usr/bin/rsync --daemon --config=/etc/rynas/rsyncd.conf
#          + --bwlimit=<send_limit_kib> from the drop-in when set
StandardInput=socket
StandardOutput=inherit
StandardError=journal
ProtectSystem=full
ProtectHome=read-only
PrivateDevices=yes
PrivateTmp=yes
NoNewPrivileges=yes
ProtectKernelTunables=yes
ProtectKernelModules=yes
ProtectControlGroups=yes
RestrictAddressFamilies=AF_UNIX AF_INET AF_INET6
CapabilityBoundingSet=CAP_SETUID CAP_SETGID CAP_SYS_CHROOT CAP_DAC_READ_SEARCH
RuntimeDirectory=rynas
RuntimeDirectoryPreserve=yes
Nice=5
IOSchedulingClass=best-effort
IOSchedulingPriority=6
```

- `Accept=yes`: rsync's inetd mode reads the configuration on every connection, so a module
  or password change needs no reload; port and connection caps rewrite the socket drop-in
  and restart the socket (open transfers keep running in their own instances).
- Debian's `rsync.service` running or enabled, or another program on the port: problem
  `rsync_port_busy` on the page, the apply refuses to enable (no silent fight over 873).
- `ProtectSystem=full` (not `strict`): module paths change with shares; `/etc` and `/usr`
  read only. `CAP_DAC_READ_SEARCH` only until the uid switch (rsync drops to the user).

### 3.5 rsync over SSH

Who: users with `rsync: true` are put in group **`rynas-rsync`** (added to
`SSH_BASE_GROUPS`, so `AllowGroups` lets them in when only listed accounts may log in).
Their login shell is `/bin/sh` (dash, no rc files) unless they have a shell already —
`ForceCommand` runs through the login shell, `nologin` cannot. Shell users (`rynas-ssh`)
keep their normal shell and use rsync with paths as today.

The SSH drop-in (`/etc/ssh/sshd_config.d/00-rynas.conf`, rendered by the SSH service) gains,
**before** the SFTP block, when `RsyncSettings::ssh` is on:

```
# rsync for rynas-rsync (and SFTP for those who also have it): nothing else.
Match Group rynas-rsync,!rynas-ssh
	ForceCommand /usr/libexec/rynas/rynas-rsync-ssh
	DisableForwarding yes
	PermitTTY no
	PasswordAuthentication yes      # only with `ssh_password`
```

The SFTP block becomes `Match Group rynas-sftp,!rynas-rsync,!rynas-ssh` (first `ForceCommand`
wins: users in both get the rsync gate, which also serves SFTP). The SSH page's lockout
guard and trial apply unchanged; turning `ssh` on or off is an SSH-service change (trial),
staged together with the `shares` change.

`rynas-rsync-ssh` (a small Rust binary, no shell, no Python) reads `SSH_ORIGINAL_COMMAND`
and the user (`getuid`), then:

| Client sends | Action |
|---|---|
| `rsync --server --daemon .` (`rsync -e ssh user@nas::module`, other NAS systems' "encrypted" daemon mode) | `exec rsync --server --daemon --config=/run/rynas/rsync-ssh/<user>.conf .` — a per-user module file rendered by the apply (root-owned, 0644, only that user's modules, `read only` from their effective access, `use chroot = no`, `munge symlinks = yes`, `refuse options` as the module, no `auth users`: SSH authenticated them), plus `--bwlimit` when set |
| `rsync --server [--sender] <opts> . <path>` (`rsync -e ssh src user@nas:/volume1/share/x`, absolute-path "remote shell mode") | path resolved with a descriptor walk (`O_NOFOLLOW`, no `..`), must lie inside a share whose module the user has (`--sender` needs read, receiving needs read/write); options checked against an allow-list modelled on rrsync's (no `--copy-links`, `--protect-args`, `--log-file`, `--write-devices`, `--copy-devices`, `--remove-source-files` without write, `--delete*` when the module forbids it); then `exec rsync` with the checked argv, no shell |
| SFTP subsystem / `internal-sftp`, and the user is in `rynas-sftp` | `exec /usr/lib/openssh/sftp-server` |
| anything else | refuse with one line on stderr naming what works (`rsync -e ssh user@nas::share`), exit 1, logged |

The process is the user: ACLs, quotas and owners as for SMB. Keys are the per-account
authorized keys of the SSH page (no per-key `command=` needed; a per-key restriction to one
folder like rrsync is phase 2 through `ExposeAuthInfo`).

### 3.6 Firewall

- `rsync` is already a known service (`service_of`, `canonical` → TCP 873). Changes:
  `canonical("rsync")` takes the configured port; a socket held **only by systemd** on the
  rsync port is the rsync service (today it would be `proc:systemd`), the same way port 2049
  is NFS (`inventory(…, rsync_port)`).
- The first suggestion and "everything else" keep it to the local network and VPNs.
- Problem `rsync_internet` on the rsync card and the firewall page when the daemon is on and
  the firewall is off or allows `svc:rsync` from the internet: "the rsync daemon sends
  passwords and data unencrypted; use rsync over SSH". Not a hard block (D-EXPOSE forbids the
  public profile for rsyncd; the firewall row editor refuses `internet` for `svc:rsync`
  unless addresses are listed).
- Defence in depth: rsync's own `hosts allow` from `allow_from` or the local networks, even
  with the firewall off.

### 3.7 Logs, audit, bans

- Daemon lines in the journal under `rynas-rsyncd` (connect, auth failures, module, user,
  bytes), one line per file only with `log_files`; session ends as `rynas::audit` lines from
  the `post-xfer exec` helper; configuration and password changes audited by rynasd
  (`rsync password set|generated|removed <user> by <admin>`).
- "Connections of the last day" on the rsync card, read on request from the journal like
  the SSH logins (bounded scan, cached until the journal changes), with failing addresses.
- fail2ban: a `rynas-rsyncd` filter (`auth failed on module .* from .* \(<HOST>\)`,
  `connect from .* \(<HOST>\)` + `rsync: access denied`), jail in
  `packaging/fail2ban/jail.d/rynas.conf` enabled when fail2ban is installed. SSH failures are
  already covered by the sshd jail.

### 3.8 Limits

- Download cap: `send_limit_kib` → `--bwlimit` on the daemon and on the SSH gate.
- Upload cap: not possible with stock rsync; the page says so. (Traffic shaping with `tc` on
  the port is possible later, not v1.)
- Connections: socket `MaxConnections` / `MaxConnectionsPerSource`, per-module
  `max connections`; `timeout`.
- Per-user address restriction (some systems have it): phase 2 via per-user `hosts allow`
  is not possible in rsyncd (per module only); would need a module per user. Not planned.

### 3.9 Idle behaviour

- Nothing runs: systemd holds the socket; each connection is one process that exits.
  Configuration and secrets on the system disk, lock file in `/run`, so a connection that
  is refused (host, password) touches no data disk; listing modules touches none either.
- `open noatime = yes`: reading for a backup does not write access times.
- No polling: password/secrets changes are written by rynasd on request; the journal is read
  only when the page asks.
- The SSH gate is started by sshd per connection; nothing else.

### 3.10 Backups from other NAS systems

What a backup app of another NAS needs, and what rynas provides:

| The other side picks | rynas side |
|---|---|
| Daemon mode, module from the list, no encryption | daemon on, `list_modules` on, share module with the user `:rw`, the user's **rsync password** |
| Daemon mode **with transfer encryption** | `ssh` + `ssh_password` on; the user's **account password**; the module over SSH (`rsync --server --daemon .`) |
| Absolute path (remote shell mode) | `ssh` on; the path of the share (`/volume1/backup/…`); account password or key |
| Single-version copy | plain files: browsable in the file manager; turn on snapshots of the share for history (recommended setup on the card) |
| Multi-version | stored as the other vendor's chunked files; rynas cannot open or verify them; restore needs the source system or its desktop tool; destination-side vault features do not exist. Works because it is ordinary rsync; the folder must exist and belong to the account first (the card's "create backup target" helper makes a sub-folder owned by the user) |

The rsync card has a "For backups from another NAS" panel with exactly these field values
(server, port, user, module or path) and the warning about multi-version. To verify
against a virtual instance of a commercial NAS OS before release (§4).

### 3.11 UI

- **File services page** (`pages/services.rs`): a new **rsync** card (w-6) beside NFS:
  status pill (on / idle-listening / off; "listening, no transfer" is normal), switches
  "rsync daemon" and "rsync over SSH" (with "allow password login for rsync users"), port,
  allowed networks (chips, empty = "local networks and VPN"), "list modules" switch, download
  cap (KiB/s, help: uploads cannot be capped), max connections / per address, timeout,
  per-file log switch; warnings (`rsync_internet`, `rsync_port_busy`, SSH service off,
  users without rsync password); buttons "Connections of the last day" and "How to connect"
  (client commands: `rsync -av --password-file=… src/ rsync://alice@nas/photos/`,
  `rsync -av -e ssh src/ alice@nas::photos/`, plus the other-NAS panel of §3.10).
- A **modules** card (like "NFS exports"): share, path, access summary
  (`alice rw · bob ro`), caps (read only, keep owners, no delete), link to the share editor.
- An **rsync accounts** card: users with rsync access, "password set" yes/no, SSH keys
  count, actions Set password / Generate / Remove password (generated value shown once with
  copy button).
- **Share editor**: a new "rsync" tab after NFS: enable, read only for everybody, keep
  owners (backup target), allow deletions, max connections; the protocol chips of the share
  list get "rsync".
- **Users page**: access section gets "rsync" (checkbox, help: "daemon with a separate
  rsync password; over SSH with this account's password or keys").
- **Firewall page**: the rsync row label exists (`fw.svc.rsync`); the warning above.
- i18n keys in `assets/i18n/{it,ru,zh-CN}/core.txt` (English in code); no horizontal scroll in
  the tables (narrow columns wrap).

### 3.12 API

- `GET /api/v1/services/rsync` → `RsyncState { settings, pending, listening (socket
  active), connections_now, modules: Vec<RsyncModuleView { share, path, users:
  Vec<(String, Access)>, skipped: Option<String> }>, accounts: Vec<RsyncAccount { user,
  password_set, ssh_keys }>, problems: Vec<RsyncProblem> }`.
- `PUT /api/v1/services/rsync` (`RsyncSettings`) → staged change of `shares` (like NFS).
- `POST /api/v1/services/rsync/password/{user}` (`RsyncPasswordSet { password:
  Option<String> }`, `None` = generate) → `RsyncPasswordSetResult { password: Option<String> }`
  (only when generated); `POST …/password/{user}/remove` → 204. Immediate (not staged),
  audited, administrators only (users changing their own: later, like SSH keys).
- `GET /api/v1/services/rsync/connections` → last day's summary from the journal.
- Share and user changes go through the existing `PUT /api/v1/shares/{name}` and users API
  (new fields).

## 4. Tests

- **Unit** (`rynas-services`): golden `rsyncd.conf` (modules, caps, fake super, refuse
  options, hosts allow from firewall local sets and from `allow_from`), effective access
  (deny > rw > ro, group expansion, `read_only` cap, users without password left out, empty
  module not rendered), per-user SSH module files, secrets file mode/owner and line
  removal, validation (port range, networks, module name clash with `homes`), socket drop-in
  rendering, `follows(USERS_KEY)` refresh.
- **Gate** (`rynas-rsync-ssh`): argv parsing table (daemon, sender/receiver path, refused
  options, `..`, symlinked path components, path outside shares, read-only module with
  receive, SFTP with/without group, garbage), property test on random command lines (never
  execs outside the allow-list).
- **Firewall**: `inventory` with a systemd-held socket on 873 and on a custom port.
- **Integration** (`packaging/test-services.sh`, systemd container with
  `container=docker` and masked gettys): enable daemon → `rsync rsync://127.0.0.1/` lists;
  push as `:rw` user, read-only user refused on write, `:deny` user refused, ACL deny made
  outside rynas still refused (kernel), file owner = user, `keep_owners` stores
  `user.rsync.%stat`, `delete*` refused; wrong password → journal line + fail2ban filter
  matches (`fail2ban-regex`); after the transfer **no rsync process** remains and
  `rynas-rsyncd.socket` is the only holder of the port; SSH: `-e ssh user@host::module`,
  absolute path, refused shell command, SFTP for a user in both groups; turning SSH
  password login off globally while `ssh_password` keeps rsync users working; Debian's
  `rsync.service` enabled → `rsync_port_busy`.
- **Interoperability (manual, before the tag)**: from a virtual commercial NAS OS:
  single-version and multi-version tasks in daemon mode, daemon+encryption, absolute path;
  restore of both; from another rynas/Debian host with `rsync -aHAX --fake-super`.
- **UI**: chromium headless with real clicks on the rsync card, share tab, users checkbox,
  password generate dialog; no horizontal scroll at 1280 px and on a phone width.

## 5. Files to change

API types:
- `crates/rynas-api-types/src/services.rs`: `RsyncSettings` (+ defaults), `ShareRsync`,
  `Share::rsync`, `SharesConfig::rsync`, `LocalUser::rsync`, `RsyncState`,
  `RsyncModuleView`, `RsyncAccount`, `RsyncProblem`/codes, `RsyncPasswordSet(Result)`,
  `ShareWarningCode` entries (module skipped, users without password).
- `crates/rynas-api-types/src/ssh.rs`: `SSH_BASE_GROUPS` + `rynas-rsync`, constant
  `SSH_RSYNC_GROUP`.
- `crates/rynas-api-types/src/firewall.rs`: problem code for rsync reachable from the
  internet (if surfaced on the firewall page).

Services (rendering, apply):
- `crates/rynas-services/src/rsync.rs` (new): templates, contexts, module/effective-access
  builder, per-user SSH module files, secrets file writer, socket drop-in.
- `crates/rynas-services/src/golden/rsyncd.conf` (new) and test cases in
  `crates/rynas-services/src/tests.rs`.
- `crates/rynas-services/src/shares.rs`: `templates`, `validate_change`, `render`
  (rsyncd.conf, per-user files, socket drop-in), `reconcile` (enable/disable
  `rynas-rsyncd.socket`, restart on port change, self-test), `health`, `state_drift`,
  `reconcile_removed` (module gone before folder removal).
- `crates/rynas-services/src/users.rs` + `accounts.rs`: group `rynas-rsync`, `/bin/sh`
  shell for rsync-only users, secrets line removal when a user is deleted or loses rsync.
- `crates/rynas-services/src/perm.rs`: reuse effective access for rsync users (no new rule).
- `crates/rynas-services/src/ssh/config.rs`: the `Match Group rynas-rsync,!rynas-ssh` block
  and the narrowed SFTP block; `ssh/tests.rs`.
- `crates/rynas-services/src/firewall/mod.rs`: `canonical`/`inventory` with the rsync port and
  systemd-held sockets; `firewall/tests.rs`.
- `crates/rynas-services/src/lib.rs`: `pub mod rsync`.

rynasd:
- `crates/rynasd/src/services.rs`: routes `/v1/services/rsync` (GET/PUT),
  `/v1/services/rsync/password/{user}` (+ `/remove`), `/v1/services/rsync/connections`;
  `rsync_state`, audit lines.
- `crates/rynasd/src/ssh.rs`: stage the SSH drop-in change when `rsync.ssh` /
  `ssh_password` change (trial as usual).
- `crates/rynasd/src/firewall.rs`: pass the rsync port to `inventory`; the `rsync_internet`
  check.
- `crates/rynasd/src/bin/rynas-rsync-ssh.rs` (new gate) and
  `crates/rynasd/src/bin/rynas-rsync-event.rs` (new `post-xfer exec` helper) — or one
  binary with two names.
- `crates/rynasd/tests/` : API tests in dry-system mode.

rynas-web and UI:
- `crates/rynas-web/src/proxy.rs`: forward the new routes.
- `crates/rynas-ui/src/pages/services.rs`: rsync card, modules card, accounts card,
  connections dialog, "how to connect" panel.
- `crates/rynas-ui/src/pages/shares.rs`: "rsync" tab and chip.
- `crates/rynas-ui/src/pages/users.rs`: rsync checkbox.
- `crates/rynas-ui/src/pages/network/firewall.rs`: warning display (label exists).
- `crates/rynas-ui/assets/i18n/{it,ru,zh-CN}/core.txt`, `crates/rynas-ui/src/i18n.rs` if keys
  are enumerated, `crates/rynas-ui/style/main.css` only if needed.

Packaging and docs:
- `packaging/systemd/rynas-rsyncd.socket`, `packaging/systemd/rynas-rsyncd@.service` (new);
  assets in `crates/rynas-web/Cargo.toml` `[package.metadata.deb]` (units, the two helper
  binaries); `rsync` stays in *Recommends* (no `python3`: no rrsync dependency).
- `packaging/fail2ban/filter.d/rynas-rsyncd.conf` (new), `packaging/fail2ban/jail.d/rynas.conf`.
- `packaging/test-services.sh`: the integration cases of §4.
- `docs/phase0/05-decisions.md`: D-FILESVC note (rsync in the core `shares` key, NAS users
  with a separate daemon password, SSH gate instead of rrsync); `docs/phase2/firewall.md`
  (systemd-held sockets), `docs/phase2/ssh.md` (rsync Match block, `rynas-rsync` group).

## 6. Open points

- Exact command line other NAS systems send in "encrypted daemon" mode (expected
  `rsync --server --daemon .`): log it from the gate during the interoperability test.
- Whether such backup apps need `list = yes` or accept a typed module name.
- `homes` as a per-user module (`path = <homes>/%RSYNC_USER_NAME%`).
- Per-key folder restriction (rrsync-like) via `ExposeAuthInfo` + the gate.
- Client side "rsync tasks" (push/pull to another server on a schedule, as in TrueNAS CE):
  separate feature, under backup/scheduling.
- Upload shaping (`tc`) if users ask.
