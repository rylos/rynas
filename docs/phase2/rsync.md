# rsync service (File services › rsync)

Status: implemented (2026-12-14). Design and research: `../backup/research/rsync-service.md`.

## What it does

- **rsync daemon** (`rsync://`, TCP 873 by default) for computers and other NAS on the local
  network, and **rsync over SSH** (the same modules, through the SSH service). Both off by
  default; both can be on at the same time.
- **Modules are shared folders.** A shared folder's rsync tab (share editor) turns it into a
  module named after it, with: read only for everybody, keep the sender's owners (`fake super`,
  for a backup target fed by another NAS), allow deletions (off refuses `delete*` and
  `remove-source-files`), connections at once.
- **Who may use a module** comes from the shared folder's permissions, restricted to users with
  rsync access (user editor): `auth users` lists denials first, then read/write, then read
  only, so rsync's first match gives deny > read/write > read only. Groups are written as
  `@group` (looked up when a client connects), so a membership change needs no new file. A
  module nobody may use is not written (never an anonymous module).
- **The transfer runs as the NAS user** (`uid = %RSYNC_USER_NAME%`, `gid = *`, chroot on,
  symlinks munged): the kernel enforces the folder's POSIX ACLs as for SMB, NFS and SFTP.
- **Who may connect:** `hosts allow` is loopback plus the allowed addresses, or by default the
  firewall's local networks and VPNs (100.64.0.0/10). The page warns when the firewall is off or
  lets the internet reach the daemon. The local networks are followed: after a saved or undone
  firewall change, a burst of address changes of the cards (the firewall's netlink watch) and
  at rynasd's start, the `shares` key is written again when its files would change
  (`Config::rerender`; nothing when they would not, nothing over a file changed by hand).
- **Disabled and expired accounts are refused at every connection**: the daemon's
  `pre-xfer exec` (`rynas-rsync-helper account`, root, after the password, before any transfer)
  reads `/etc/shadow` and `/etc/group` and refuses an account past its expiry day (a disabled
  user is expired since day 1) or no longer in `rynas-rsync`. Chosen over filtering the
  secrets file and `auth users`: nothing to write again when a user is disabled or on the day an
  expiry date passes (no daily job), the check reads the system's own state, and the rsync
  password is kept for when the account is enabled again. Over SSH, sshd's PAM account phase
  refuses expired accounts already.
- **The firewall's rsync row follows the port**: once a change of the port is committed, the
  `svc:rsync` row takes the new port (confirmed settings, both sides of a change under test)
  and a loaded table is reloaded, so a port change never shuts the clients out.

## Files

| File | Content |
|---|---|
| `/etc/rynas/rsyncd.conf` | daemon settings and modules (rendered by the `shares` domain) |
| `/etc/rynas/rsyncd-ssh.conf` | the modules for rsync over SSH (only while it is on; no chroot, no uid: the SSH login is the user) |
| `/etc/rynas/rsyncd.secrets` | `user:password`, root 0600, written by rynasd only |
| `/etc/systemd/system/rynas-rsyncd.socket.d/rynas.conf` | port, connections at once, per address |
| `/etc/systemd/system/rynas-rsyncd@.service.d/rynas.conf` | the send limit (`--bwlimit`) |
| `/etc/ssh/sshd_config.d/00-rynas-rsync.conf` | always (where sshd is installed): `Match Group rynas-rsync,!rynas-ssh`: `ForceCommand` the gate, no forwarding of any kind, no TTY, no `~/.ssh/rc`; with rsync over SSH on `AllowGroups rynas-rsync` inside the `Match`, off `DenyGroups rynas-rsync` for members without SFTP |

Packaged units: `rynas-rsyncd.socket` (`Accept=yes`) and `rynas-rsyncd@.service` (one
`rsync --daemon` in inetd mode per connection, reading the settings at every connection).
**Nothing runs while nobody is connected**: no process, no timer, no disk access. rynasd
enables the socket when the daemon is turned on and checks it with a module listing on
loopback; the system's own `rsync.service` conflicts with it (the page says so when it holds
the port). The firewall shows the socket as the rsync service even though systemd holds the
port.

## Passwords: the trade-off

The rsync daemon's challenge–response needs the password **in clear** on the NAS. So it is a
**separate rsync password** per user, never the account's: set (twice) or generated (24
characters, shown once with a copy button), never shown back, kept only in the root-only
secrets file — not in `config.db`, configuration exports or backups. Every change of the file
(a password set or removed, the users apply dropping lines) is a read-modify-write under an
exclusive `flock` on `rsyncd.secrets.lock`; setting a password also holds the configuration's
apply lock, so the access check and the write see the same users. The secrets file is the
gate: a user with rsync access but no rsync password cannot use the daemon (only rsync over
SSH). Losing rsync access removes the line at the next apply. Setting, generating and removing
a password are audit-log entries.

The daemon protocol itself is unencrypted (passwords are challenge–response, data is clear):
use it on the local network only, and rsync over SSH everywhere else.

## rsync over SSH: the gate

Users with rsync access join the `rynas-rsync` group. The group is not one of the SSH
service's base groups (`AllowGroups` of "only listed accounts"): the rsync drop-in allows
its members inside their own `Match` only while rsync over SSH is on (a `Match`
`AllowGroups` replaces the global list for the users it matches, checked with
`sshd -T -C`), and the restrictive block is written whether rsync over SSH is on or not.
A user without a shell gets
`/usr/libexec/rynas/rynas-rsync-helper` as login shell (never `/bin/sh`), and sshd forces it
for members not in `rynas-ssh`. The helper accepts only `rsync --server --daemon .` (run with
`rsyncd-ssh.conf`, the send limit added) and, for `rynas-sftp` members, the SFTP server;
everything else is refused and logged. Users with a full shell are not restricted. The
helper also writes the per-session audit line (`post-xfer exec … event`).

## Limits of v1

- No plain-path mode over SSH (`rsync -e ssh user@nas:/path`): only the modules.
- No separate SSH password for rsync: rsync over SSH uses the account's password or SSH keys.
- No per-user home module and no modules on a sub-folder.
- Uploads cannot be rate-limited (rsync limits only what the daemon sends).

## Where in the code

- types: `crates/rynas-api-types/src/services.rs` (`ShareRsync`, `RsyncSettings`, `RsyncState`…)
- rendering, secrets, gate rules: `crates/rynas-services/src/rsync.rs`; applied by the `shares`
  domain (`shares.rs`), users side in `users.rs`
- API: `crates/rynasd/src/services/rsync.rs` (`/v1/services/rsync`, `/v1/services/rsync/password/{user}`)
- helper: `crates/rynasd/src/bin/rynas-rsync-helper.rs`
- UI: `crates/rynas-ui/src/pages/rsync.rs` (File services), rsync tab in `pages/shares.rs`,
  rsync switch and password in `pages/users.rs`
- tests: unit and golden tests in `rsync.rs`, a real `rsync --daemon` on loopback
  (`a_real_rsync_daemon_enforces_the_generated_rules`), the domain test in `tests.rs`
