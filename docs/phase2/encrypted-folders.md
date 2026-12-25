# Encrypted shared folders (phase E1)

Status: implemented 2026-11-08 (backend, API, UI for create / unlock / lock / recovery key /
password / automatic unlock); security review fixes the same day (§6). Decision row: `../phase0/05-decisions.md` (D-CRYPT). Earlier
research: `../research/encryption-compression-dedup.md`. Gap list: `dsm-migration-gaps.md`
row E.

A volume can already be encrypted as a whole (LUKS2, D-CRYPT phase 1). This adds one
encrypted folder inside an ordinary volume: a share whose files are stored encrypted and that
can be locked while the rest of the NAS keeps running. It works on any Debian machine with
`gocryptfs` from the Debian archive; nothing here depends on the hardware.

## 1. Research (2026-11-08)

### 1.1 The kernel and the tools

| Option | State in late 2026 | Verdict |
|---|---|---|
| fscrypt on btrfs | The 43-patch series "btrfs: add fscrypt support" (Daniel Vacek, v7, May 2026) is still under review; Eric Biggers asked for more work in June 2026 and objected to the support depending on `CONFIG_BTRFS_EXPERIMENTAL`. Only a generic fscrypt clean-up landed, in Linux 7.3 (Aug 2026). Debian 13 ships 6.12. | Not usable before a Debian kernel carries it as stable: earliest Debian 14 (2027). The design keeps the backend behind one trait so it can be swapped. |
| eCryptfs | Orphaned in the kernel since 2023, removal planned; 143-byte name limit. | No. |
| **gocryptfs** | Debian 13: 2.5.1, trixie-backports and forky: 2.6.1 (Aug 2025: go-fuse 2.8, `-force_owner` fix). 2.5.0 (Jan 2025) fixed `-reverse` name bugs, added a btrfs fragmentation workaround and `-init -masterkey`. | Chosen, labelled **experimental** in the UI (FUSE, single external audit). |

gocryptfs facts that shape the design (man page and source, v2.6):

- **Audit**: one external audit, Taylor Hornby, March 2017 (defuse.ca). Its findings about
  file-content integrity across files were addressed or documented upstream; there has been
  no newer audit. Hence "experimental".
- **Passwords**: read from `-passfile` (first line), `-extpass`, or standard input when it is
  not a terminal; standard input is read one byte at a time up to the newline
  (`readLineUnbuffered`), so several secrets can follow each other on one pipe; at most 2048
  bytes; never on the command line.
- **Master key**: `-init -masterkey stdin` takes a key we generate (32 bytes, printed as 8
  groups of 8 hex digits). Order on standard input, checked live with 2.5.1 (Debian 13) and
  2.6.1 (trixie-backports): `-init -masterkey stdin` reads the **password first, then the
  key** (the other order fails with "Could not parse master key", exit 14, and a 64-hex
  password would swap the roles); `-passwd` reads old, then new password; `-passwd
  -masterkey stdin` reads the key, then the new password: that is the recovery path, and it
  accepts any well-formed key, hence rynas' key check. `gocryptfs-xray -dumpmasterkey
  <cipher>/gocryptfs.conf` reads the password on standard input and prints the key (64 hex
  digits; a wrong password prints "Password incorrect." and exits 8): rynas uses it to show
  the recovery key again and as a read-only password check (unlike `-passwd` it does not
  rewrite `gocryptfs.conf`). `-init -masterkey` exists since 2.5.0: Debian 12 ships 2.3,
  rynas refuses it with an install hint (`CryptInfo.supported`).
  Upstream builds print `gocryptfs v2.6.1; …`, Debian's `gocryptfs 2.5.1; …`. `-passwd` leaves `gocryptfs.conf.bak` wrapped with the **old** password:
  rynas deletes it after a change (otherwise a leaked old password still opens the folder).
- **Exit codes**: 12 wrong password, 6 cipher dir not empty, 10 mount point not empty, 23/24
  config file unreadable/unwritable.
- **Mount options**: `-allow_other` (implies `default_permissions`; root needs no
  `user_allow_other`), `-acl` (POSIX ACLs enforced and stored as encrypted xattrs: needed by
  the rynas permission matrix), `user.*` xattrs are supported (Samba `streams_xattr`, DOS
  attributes), `security.*` are not. `-noprealloc`: on btrfs preallocation gives no
  guarantee anyway (copy-on-write) and costs write speed. `-idle` exists but rynas does not
  use it: a folder that locks itself would break Samba and apps without a word.
- **Daemon**: without `-fg` the parent waits until the child has mounted, then exits 0 (or
  with the child's exit code): a systemd `Type=forking` service starts exactly when the mount
  is there.
- **Speed**: AES-GCM uses AES-NI (Celeron J4125 has it); CPUs without it can use
  `-xchacha`. The project lists no NAS-class numbers; expect the FUSE round trips, not the
  cipher, to limit small-file work. Shown as a note, not promised.
- **Storage side effects**: every file and name is unique ciphertext, so btrfs compression and
  deduplication gain nothing; snapshots, replication and backups of the ciphertext directory
  work and stay encrypted (restoring needs the password or the recovery key).
- **Samba on FUSE**: needs `-allow_other`; Samba 4.22 defaults to `kernel share modes = no`
  and `kernel oplocks = no`, which suits FUSE. **NFS on FUSE**: the export needs an explicit
  `fsid=` (rynas already writes one per share) and the `mp` option exports the path only
  while it is a mount point (exports(5)).

### 1.2 How others present it

| System | What it does | Ideas kept / left |
|---|---|---|
| A commercial NAS OS | eCryptfs per share, password chosen at creation, a key file downloaded at once, a key manager to mount several at once, auto-mount at boot with the key kept on the NAS ("machine key") or on a USB drive; 143-byte names; the share disappears while unmounted. A 2023 security analysis: auto-mount keeps the key on the box, so it protects little against theft of the whole NAS. | Kept: password + recovery key at creation; optional automatic unlock with a clear warning; locked share disappears from clients. Left: the 143-byte limit (gocryptfs has none), plaintext key file on the NAS. |
| Another commercial NAS OS | Encryption only at folder creation; unlock with password or uploaded key file; "save encryption key" for unlock at boot; locked folders shown with a lock in the list; unlock from the file manager. | Kept: encryption chosen at creation only; status and unlock in the folder list. |
| TrueNAS SCALE | ZFS native encryption per dataset; passphrase datasets lock/unlock from the Datasets screen; key datasets have "Export Key"; locked datasets' SMB shares disappear; unlock fails when the mount path exists and is not empty; check that the dataset is not in use before locking. | Kept: refuse to lock while busy, never mount over a non-empty folder, shares follow the lock state. |
| openmediavault | LUKS per device (plugin); no per-folder encryption. | — |

Sources: btrfs fscrypt v7 review (lkml.iu.edu/2606.0/01908.html, lkml.iu.edu/2606.1/06607.html),
Linux 7.3 fscrypt (phoronix.com/news/Linux-7.3-FSCRYPT); gocryptfs README/changelog and man page
(github.com/rfjakob/gocryptfs, Documentation/MANPAGE.md), `internal/readpassword/read.go`,
`masterkey.go`; Debian tracker (tracker.debian.org/gocryptfs, ftp-master
gocryptfs_2.6.1-1~bpo13+1); exports(5) (man7.org); systemd.exec(5) credentials and
systemd-run(1) `--expand-environment` (freedesktop.org); the vendors' public documentation of
two commercial NAS OSes and a 2023 security analysis of one of them; TrueNAS SCALE "Encrypting Datasets"
(truenas.com/docs/scale/datasets/encryption).

## 2. Model

- **Where**: an encrypted folder `<name>` on a place (a rynas volume `/<label>` or the system
  volume `/srv/rynas/system`, D-ROOTVOL) has
  - its **ciphertext** in the subvolume `<place>/.rynas-crypt/<name>` (parent folder 0700
    root, hidden from the folder lists like every dot name; compression property `none`), and
  - its **mount point** `<place>/<name>`: a plain folder, mode 000, immutable (`chattr +i`),
    so while locked nobody, root and containers included, can write into it.
- **Share**: an ordinary share with `path = <place>/<name>`, `encrypted: true`, no
  `subvolume`, no `show_snapshots` (the snapshots of an encrypted folder are snapshots of its
  ciphertext). A share whose path is an encrypted folder is marked encrypted on validation.
- **State** (`ShareStatus.crypt`): `locked` (ciphertext there, not mounted, its unit not
  running), `unlocked` (`fuse.gocryptfs` mounted at the path, from `/proc/self/mountinfo`),
  `in_use` (not mounted for rynas any more but the gocryptfs unit still runs: a container or
  service holds its own copy of the mount and reads the plaintext; never shown as locked),
  `missing` (no `gocryptfs.conf`). Nothing about the state is stored: it is read from the
  system (mountinfo, and whether systemd's `/run/systemd/units/invocation:<unit>.service` link
  exists, which it keeps only while the unit runs: no `systemctl` process per look, and no
  "Failed to open /run/systemd/transient/…" in the journal for a collected transient unit).
- **Key check**: SHA-256 over a label and the master key, in
  `<cipher>/gocryptfs.longname.rynas-key-check.name` (0600) so snapshots, replicas and backups
  carry it. The name has the form of a gocryptfs long-name side file: gocryptfs skips such
  names silently when listing and `-fsck` does not report them (checked with 2.5.1 and
  2.6.1); any other extra name in the ciphertext root logs "could not decrypt entry" at every
  listing. The first release kept it in `<cipher>.check`, outside the subvolume: it is moved
  inside at rynasd's start and whenever it is read.
- **Backend trait** `rynas_services::crypt::CryptHost`: `HostCrypt` on the machine,
  `MemoryCrypt` for tests and `--dry-system` (a future fscrypt backend implements the same).

### 2.1 Mounting (never inside rynasd)

Unlock starts a transient service through the shared builder (`rynas_tasks::Outside::daemon`):

```
systemd-run --unit=rynas-crypt-<place>-<name> --service-type=forking --quiet
  --property=LoadCredential=pass:/run/rynas/crypt/<unit>.pass --property=TimeoutStopSec=30
  -- /usr/bin/gocryptfs -allow_other -acl [-noprealloc] -passfile ${CREDENTIALS_DIRECTORY}/pass
     -- <ciphertext> <mount point>
```

- The password goes to a 0600 file in `/run/rynas/crypt` (tmpfs, 0700 root) only for the
  start: systemd copies it into the unit's private credential directory (non-swappable,
  readable by the unit only, gone when it stops), then rynasd overwrites and deletes the file
  whatever the outcome. It is never in argv, the environment or a log.
- `systemd-run` returns when gocryptfs has mounted (forking type). A failure reads
  `ExecMainStatus`: 12 → wrong password (400 `crypt_wrong_password`, answered after a
  1-second pause; unlocks are serialised), anything else → error with the unit name for the
  journal; the failed unit is reset.
- **Lock**: refused first (409 `crypt_busy`, with their names) while running containers
  bind-mount the folder or something inside it: a container's bind mount is an `rprivate`
  copy of the FUSE mount, so the host unmount would succeed while gocryptfs keeps serving
  the container. Then Samba connections to the share are closed (`smbcontrol smbd
  close-share`) and `umount <mount point>` runs outside the sandbox (`Outside`, never lazy);
  a busy folder is refused. Binds by propagation (`Mounts[].Propagation` of `docker inspect`,
  containers inspected one by one when a batch fails; Docker not answering is a 409 "cannot
  check the containers using this share"), as measured on a test NAS:
  - a private bind (`rprivate`, `private`) of the folder, inside it or of a folder holding it
    keeps a copy made while mounted: the lock is refused (409 `crypt_busy`);
  - an `rslave`/`slave` bind of a folder strictly holding it loses the mount with the host:
    no obstacle;
  - an `rslave`/`slave` bind of the folder itself or of a folder inside it follows mounts made
    after the container started, but one made while the folder was mounted keeps the mount
    after the host unmounts it. Those running containers are stopped (`docker stop`) before
    the unmount and started again after it, whether the lock worked or not (each step
    logged); started while locked, their bind follows the next unlock. The share set of a
    catalogue app binds encrypted shares this way, so **the Syncthing app (and any other app
    using the share) is briefly restarted when the share is locked**.
    The names are written to `<state>/crypt/lock-stopped.json` before the stops and leave it
    once started again: if rynasd ends in between, its next start starts them (retrying every
    10 s for 5 minutes while the engine comes up). With `docker.service` and `docker.socket`
    both inactive and no Docker shim left (`containerd-shim… -namespace moby`) no container
    runs: the lock goes on instead of refusing because Docker cannot be asked. A shim still
    running means containers kept by `live-restore` without their engine: what they hold
    cannot be known, so the lock (and a share rollback) is refused until Docker is started.
  Order: the folders of the installed Syncthing app inside the share are paused first
  (`syncthing.md` §2 decision 6) so it comes back paused, not in error; then the stops, the
  unmount, the starts. After the unmount a last check reads `/proc/<State.Pid>/mountinfo` of
  every running container: one still showing the gocryptfs mount (source = the ciphertext
  folder) makes the lock an error naming the containers, never "locked". A failed lock
  resumes the paused folders. gocryptfs exits by itself once the last copy of its mount is
  gone: rynas waits up to 5 s for the unit to end, and a unit still running is an error
  ("still in use", state `in_use`), never a lock. A later lock (or the end of that other
  copy) finishes it. Stopping the unit is not used to lock: gocryptfs falls back to a lazy
  unmount on SIGTERM, which would leave open files readable. Deleting the folder is refused
  while its unit runs.
- **Unlock of an `in_use` folder**: refused while running containers use it; otherwise the
  password is checked (`gocryptfs-xray`), the stale unit stopped and a fresh one mounted.
- **Containers started while the folder was locked** bind the empty mount point and keep it
  after the unlock. The unlock answer lists the running containers that mount the folder
  (`CryptUnlockResponse.containers`) and the UI offers to restart them (Docker restart tasks,
  one per container). At boot the order avoids it: `rynas-crypt-unlock.service`
  (`Before=docker.service containerd.service podman.service`, `Wants=rynasd.socket`, only when
  `/var/lib/rynas/crypt` is not empty) runs `rynasctl crypt auto-unlock`, which asks rynasd
  (`POST /v1/crypt/auto-unlock`, root peers only) to unlock the folders set to unlock
  automatically and waits for the answer (never asks Docker, never fails the unit: `Before=`
  without `Requires=` only orders).
- **Services follow the state without a configuration apply**: the share's Samba section
  carries `root preexec = /usr/bin/mountpoint -q '<path>'` (single-quoted, a `'` written
  `'\''`, so the shell never expands anything in a folder name) with `root preexec close = yes`
  (connections are refused while locked), the NFS export carries `mp` (exported only while
  mounted) and rynas runs `exportfs -ra` after each lock and unlock. The ACL matrix of a
  locked folder is skipped during an apply (logged) and written right after the next unlock;
  state drift ignores it while locked.
- **Only rynas's own folders count**: a ciphertext counts as an encrypted folder only when
  `.rynas-crypt`, the ciphertext directory and its `gocryptfs.conf` are root's and writable by
  root only (none a symbolic link); a gocryptfs mount counts only when root mounted it
  (`user_id=0`). Creating a folder refuses an existing `.rynas-crypt` that is not root's
  (writable by root only), so a user who can write the place cannot plant one.

### 2.2 Recovery key

The master key is generated by rynasd (getrandom, 32 bytes) and given to `gocryptfs -init` on
standard input. rynasd keeps it until the administrator who created the folder confirms it is
saved (`recovery-key-saved` wipes it), at most 7 days, in memory and in
`/run/rynas/crypt/recovery-pending.json` (tmpfs, root, 0600, folder 0700, written without
following links): a browser closed during the creation or a restart of rynasd loses nothing,
a reboot loses it (it is then shown again with the folder's password). Never under `/var/lib`
or any snapshotted or backed-up place: a system restore point (taken before every dpkg run)
would keep a copy for weeks; the file 0.9.15 wrote in `<state>/crypt/` is moved and wiped at
start. `reveal-recovery-key` hands it only to its creator: the first time freely, again only
after a fresh sign-in (`POST /api/v1/auth/reauth`: password, TOTP when enabled; rynas-web tells
rynasd with `x-rynas-auth-fresh`), each reveal raising a security notification
(`crypt.recovery_revealed`); paired devices may not call it (`NOT_FOR_DEVICES`), nor
`.../recovery-key`. Expiry is a one-shot timer at the earliest expiry: one armed timer at a time, replaced (the
old one aborted) only when the earliest expiry changes, so reads of the pending list add none. An entry goes for its
folder only when the volume is mounted and the folder's configuration is gone. It is never
logged nor in a task log, and never listed to other users (`GET
/api/v1/crypt/recovery-pending` answers the caller's own folders, without keys). The UI shows
it right after the creation with copy / download and a mandatory "I stored it" confirmation;
until then the Shares page shows "Recovery key to save" with the folder's name (also after a
reload or on another browser of the same user). With it, "Change password" works without the
old password.

It can be **shown again** with the folder's password ("Show recovery key" in the folder's
settings; `POST /v1/crypt/folders/{volume}/{name}/recovery-key`, administrators):
`gocryptfs-xray -dumpmasterkey` reads it from `gocryptfs.conf` with the password on standard
input (never argv), and writes the key check if the folder has none. The creation is robust:
once `gocryptfs -init` succeeded the folder is kept even when the final unlock or the sealing
of the automatic unlock fails (the task logs a warning; the folder stays locked and is
unlocked with its password); if the kept key is gone before the UI fetched it (rynasd
restarted), the UI reads it again with the password it still holds, and otherwise says to
show it from the folder's settings.

### 2.3 Automatic unlock after a restart (opt-in)

Off by default: after a restart every encrypted folder is locked. When turned on (at
creation, or later with the password, which rynas checks read-only with `gocryptfs-xray`),
the password is sealed with `systemd-creds encrypt` (`--name` bound to the folder) into
`/var/lib/rynas/crypt/<unit>.cred` (0600). The key is always named: `--with-key=host+tpm2`
when `systemd-creds has-tpm2 --quiet` says yes (what `CryptInfo.tpm2` and the UI then
promise), else `--with-key=host` (the host key `/var/lib/systemd/credential.secret` on the
system disk; the UI says "host key only"). The new file is written as `<file>.new` and
renamed over the old one. After a password change the new password is sealed the same way;
if that fails the change still succeeds, the stale credential (old password) is removed and
the answer says "automatic unlock turned off: <reason>" (`CryptPasswordResponse`).
The folders are unlocked at boot by `rynas-crypt-unlock.service` before the container
engines (§2.1) and again by rynasd when it starts (idempotent). A folder an administrator
locked by hand stays locked when only rynasd starts again (an update, a crash): the lock leaves
a mark, `/run/rynas/crypt/<unit>.held` (the unit keeps `/run/rynas` with
`RuntimeDirectoryPreserve=yes`; a restart of the NAS empties it), and an unlock removes it. A
failed automatic unlock is a
notification (category storage, error) besides the log. At rynasd's start, credential files
a crash left in `/run/rynas/crypt` are wiped. The UI says what this means: it protects data
disks that leave the NAS (sold, returned under warranty, stolen without the system disk), not
a NAS stolen whole (without TPM2) or someone with root access. A key on a USB drive is left
for later.

### 2.4 Package

`gocryptfs` (Debian main) is installed on demand from the encryption section of the share
dialog: task `crypt.install`, `apt-get install gocryptfs` in a transient unit (the same
helper as System > Updates). `GET /api/v1/crypt` tells whether it is installed, its version,
whether that version is supported (2.5 or newer) and whether a TPM2 is usable.

## 3. API

| Method | Path | Body | Answer |
|---|---|---|---|
| GET | `/api/v1/crypt` | — | `CryptInfo` |
| POST | `/api/v1/crypt/install` | — | 202 task `crypt.install` |
| POST | `/api/v1/crypt/folders` | `CryptCreateRequest {volume, name, password, auto_unlock}` | 202 task `crypt.create` (creates, initialises, mounts) |
| POST | `/api/v1/crypt/folders/{volume}/{name}/reveal-recovery-key` | — | `RecoveryKey`, to its creator, until confirmed (at most 7 days, until a reboot); again only after a fresh sign-in (403 `reauth_required`); not from paired devices |
| POST | `/api/v1/crypt/folders/{volume}/{name}/recovery-key-saved` | — | 204: the kept key is wiped |
| GET | `/api/v1/crypt/recovery-pending` | — | `[CryptPendingKey {volume, name, path, created_ms, expires_ms}]` of the caller |
| POST | `/api/v1/crypt/folders/{volume}/{name}/recovery-key` | `CryptRecoveryKeyRequest {password}` | `RecoveryKey`; 400 `crypt_wrong_password` |
| POST | `/api/v1/shares/{share}/unlock` | `CryptUnlockRequest {password}` | `CryptUnlockResponse {share, containers}`; 400 `crypt_wrong_password`; 409 `crypt_busy` (`in_use` with containers) |
| POST | `/api/v1/shares/{share}/lock` | — | `ShareView`; 409 `crypt_busy` (open files, running containers with a private copy of the mount, still mounted in a container after the unmount, still served elsewhere); 409 `conflict` when Docker cannot be asked. Folders of the Syncthing app inside the share are paused first (at most 10 s), running containers with a follower bind of the share or inside it are stopped and started again around the unmount |
| POST | `/api/v1/shares/{share}/crypt/password` | `CryptPasswordRequest {current, recovery, new_password}` | `CryptPasswordResponse {auto_unlock_off}`; 400 `crypt_wrong_password` |
| PUT | `/api/v1/shares/{share}/crypt/auto-unlock` | `CryptAutoUnlockRequest {enabled, password}` | `ShareView` |
| POST | `/v1/crypt/auto-unlock` (rynasd only, root peers) | — | unlocked paths |

Every write is for administrators, checked by rynas-web and again by rynasd. Passwords: 8 to
256 characters, no control characters (the same rule in the UI and the API). Secret request
fields are moved into wiped `Secret`s, command standard input is wiped when dropped, the
recovery key answer is serialised from a copy that is wiped.

The share actions work on the applied share. The UI creates the folder first (task), then
stages the share with `encrypted: true` and applies it, then shows the recovery key. An
encrypted folder whose share is deleted with its folder is locked, unprotected and removed
with its ciphertext; a folder kept without share stays encrypted and can be shared again.

## 4. Limits shown in the UI

Experimental; files are encrypted one by one (FUSE), slower than a plain folder on small
files; compression and deduplication give nothing; snapshots, replication and backups of the
folder hold ciphertext (restores need the password or the recovery key); apps and Docker
containers see an empty, read-only folder while it is locked, and those started meanwhile
must be restarted after the unlock (the unlock offers it); a folder is not locked while
running containers use it; encryption is chosen when the folder is created (an existing
folder is not converted: copy the files into a new encrypted folder).

### 4.1 Backups and restores

A restic job (Backup page) with an encrypted share as source backs up its **ciphertext
directory** `<place>/.rynas-crypt/<name>` (with `gocryptfs.conf` and the key check), locked or
not: the backup stays encrypted, as the UI promises, and the mount point is never read (an
empty locked folder would make an empty snapshot and let the retention expire the real ones).
A folder source on the mount point of an encrypted folder is treated the same way. Without
`gocryptfs.conf` the source fails, so nothing is expired. Exclude patterns do not match the
encrypted names. The job editor shows the ciphertext folder next to such a share and a note.

Restore: restore the snapshot's `<place>/.rynas-crypt/<name>` folder (to a new place, or
over the folder while it is locked and unused), then either use it as is (same place: unlock
with the password that was valid when the snapshot was taken) or open it anywhere with
`gocryptfs <restored folder> <mount point>` and that password; a lost password is reset from
the restored copy with `gocryptfs -passwd -masterkey stdin` and the recovery key. Snapshot
jobs on the ciphertext directory are listed and deleted with the folder.

## 5. Not in this phase

- Converting an existing folder in place (copy into a new encrypted folder instead).
- Key on a USB drive, Tang/Clevis, KMIP.
- Unlock with the recovery key directly (reset the password with it, then unlock).
- Snapshot jobs that pick the ciphertext subvolume from the share (they can be pointed at
  `<place>/.rynas-crypt/<name>` by path; backups already do it, §4.1).
- fscrypt backend once btrfs supports it in a Debian kernel.

## 6. Security review fixes (2026-11-08)

| # | Finding | Fix |
|---|---|---|
| 1 | `-init` secrets in the wrong order | password, then key (checked live with 2.5.1 and 2.6.1); every stdin order pinned by tests and an ignored live test (`live_gocryptfs_secret_order`) |
| 2 | Lock reported "locked" while a container kept the plaintext | lock refused while running containers use the folder; a unit still running after the unmount is "still in use" (`in_use`), never locked; unlock handles the stale unit; delete refused while it runs |
| 3 | Containers started while locked keep the empty folder | unlock lists them and the UI restarts them; boot unit before the container engines; texts fixed |
| 4 | Backups read the mount point | the ciphertext directory is backed up; a missing ciphertext fails the source (§4.1) |
| 5 | Recovery key easily lost | shown again with the password (`gocryptfs-xray`); a failed final unlock keeps the folder |
| 6 | Password change with automatic unlock | new credential written then renamed; a failed seal reports the change with "automatic unlock turned off" |
| 7 | TPM promised but `auto` used | `systemd-creds has-tpm2`, explicit `--with-key`; failed boot unlock notified |
| low | | one password limit (256 characters, no control characters); key check inside the ciphertext (migrated); folder delete removes the ciphertext's snapshots and nested subvolumes; leftover credentials wiped at start; secrets wiped (request fields moved, `Cmd` stdin, key answer); never `vfs_btrfs` on encrypted shares; gocryptfs 2.5 required; admin enforced in rynasd and the one-time reveal bound to its creator |

Not verified live (needs root, systemd and Docker): the `in_use` path with a real container
and the boot unit's ordering; they are covered by the in-memory backend's tests and the
command-line tests.
