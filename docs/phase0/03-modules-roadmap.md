# rynas — Modules and roadmap (proposal)

Source: `research/01-features.md` (matrix of TrueNAS, OMV and commercial NAS systems, ideas, mistakes to avoid).

## Modules

Core = always installed. Builtin = first-party plugin compiled into the core (same API as plugins).
Package = separate `rynas-plugin-<id>.deb`.

| Module | Type | Content | Inspiration | Status (2026-12-13, 0.9.79) |
|---|---|---|---|---|
| core | core | login, sessions, 2FA, ACL, dashboard, tasks, notifications, pending/apply, metrics, apt updates, logs | TrueNAS (API, jobs), OMV (apply), PBS (tasks) | done, built into rynasd/rynas-web (`rynas-auth`, `rynas-config`, `rynas-tasks`, `rynas-notify`, `rynas-updates`); partial: metrics history is the last hour in memory, no log center (audit lines go to the journal) |
| storage | builtin | disks, SMART, mdadm, hidden LVM, btrfs (volumes, subvolumes, snapshots, scrub, quotas), visual chassis | commercial NAS storage managers and scrub scheduling | done (`rynas-storage`, `rynas-btrfs`, Storage pages, md+LVM+btrfs flexible RAID, chassis view) |
| shares-smb | builtin | Samba: shares, permissions, previous versions (`vfs_btrfs`/`shadow_copy2`), recycle bin, "extra options", Time Machine | commercial NAS, OMV | done (`rynas-services`, Shared Folders and File Services pages) |
| shares-nfs | builtin | NFS exports | | done (NFS v4.1/4.2, v3 optional, per-host rules) |
| users | builtin | local users/groups, quotas, app access; single-screen wizard | commercial NAS | done (Users & Groups, btrfs quotas, adopt existing accounts, UID/GID remap) |
| files | builtin | **SynoFile file manager** | SynoFile | done (`rynas-files`, `rynas-files-worker`, File Manager page as a Web Component) |
| network | builtin | interfaces, IP, DNS, bond/VLAN/bridge, **test changes with rollback** | TrueNAS | partial: IP/DNS/bonds with timed confirmation, rescue, diagnostics done (`rynas-net`); VLANs and bridges are only shown, not created |
| synology | package | Synology hardware: fans, LEDs, beeper, buttons, bays, power schedule, WoL, restore after power loss (via synohwd) | vendor hardware features | done as a built-in hardware module (`rynas-hw-synology` behind `rynas-module`, D-MODULE), not a separate package; a second hardware module exists |
| nut | package | UPS (network client and server), Safe Mode | commercial NAS | done in the core: local UPS setup, Safe Mode, network UPS server (`ups_netserver`); the NAS as a client of another UPS server is not in the UI |
| docker | package | compose stacks, catalog from git (schema → form), stack backup | TrueNAS apps, omv-compose, community template catalogs | done in the core (`rynas-docker`, `rynas-apps`, Docker and Apps pages, catalog from git, adopt/import stacks); missing: per-stack backup export |
| backup | package | rsync, restic/rustic, rclone cloud, btrfs send/receive | commercial NAS backup suites, TrueNAS Cloud Sync | done (`rynas-backup` + `rynas-backup-worker` on rustic_core: local, rest-server, SFTP, object storage, rclone; btrfs send/receive as snapshot replication; PC backup); no plain rsync job |
| firewall | package | per-service nftables, auto-block | commercial NAS | done in the core from 0.9.62 (D-FIREWALL, `firewall.md`: one `inet rynas` table, rows per service, container and port range, places local/VPN/internet, Docker's published ports, timed confirmation and `rynasctl firewall rollback`); missing: blocked-connection log, automatic block after failed logins (only fail2ban for the rynas login), GeoIP, public block lists |
| webdav/ftp | package | | | not started (SFTP exists through the SSH page) |
| zfs | package | ZFS (DKMS, separate CDDL license) | TrueNAS | not started |
| directory | package | AD join, LDAP client, OIDC | commercial NAS | not started (local accounts only; group lookups go through NSS) |
| vm | package | libvirt, LXC | commercial NAS (GPU passthrough) | not started |
| remote | package | Tailscale/WireGuard | commercial NAS remote access | partial: Tailscale done (`rynas-tailscale`, Network › Remote access); WireGuard subnets only feed the access rules, no WireGuard management |
| syncthing | core | Syncthing as a catalogue app adopted and managed from its own page | commercial NAS sync apps | done from 0.9.2 (S1: adoption of a running container, folders, devices, conflicts, pause while an encrypted share is locked) |
| photos | package | photo library: timeline, albums, search, map, faces, sharing, video copies, Android app | the reference NAS OS's photo app, Immich | `rynas-photos` .deb (`docs/photos/`): M0-M5 and M7 done in substance, M6 (RyNAS Photos app) published, M8 import from the reference NAS OS's photo app done; left: smooth-scroll measurement on 53 k, per-library limits and upload through links, Immich import, M9 |
| business: multi-NAS, audit, advanced replication, advanced AD | business | see `04-license.md` | | not started |

## File manager: porting SynoFile

| SynoFile (on the vendor OS) | rynas |
|---|---|
| vendor OS `authenticate.cgi`, `administrators` only | rynas session; access by role/ACL, including non-admin users on their own shares |
| CGI + musl binary | `files` plugin routes + `rynas-files-worker` worker |
| setresuid to the vendor OS user, `cap_setuid,cap_setgid,cap_dac_read_search` | same, to the logged-in Linux user (capabilities granted by the systemd unit, no manual `setup`) |
| transfer daemon (Unix socket, journal, max 2 jobs) | becomes a type of **rynas task** (UPID, task panel, SSE) |
| `synorecycle` | own recycle bin, `#recycle` compatible (the same one used by Samba `vfs_recycle`) |
| `space_meta.status` for volume names | names from `rynas-config` (storage) |
| the vendor photo app's `@eaDir` thumbnails | own cached thumbnails (+ `@eaDir` when present, useful on volumes from the vendor OS) |
| ES modules UI + CodeMirror 6 | **decision D-FM** |

Reuse: SynoFile is MIT and by the same author → the Rust code (transfers, reflink, archives, space,
SMB/SFTP, eza) is extracted into a `rynas-files-core` crate, which SynoFile itself could share.

## Roadmap

### Phase 0 — design (now)
Research, architecture, UI, license, decisions. Output: these documents + the decisions taken.

### Phase 1 — MVP "a DS923+ running Debian, managed from the browser"
1. Workspace skeleton, `rynas-web` + `rynasd`, PAM + TOTP login, basic ACL, tasks, SSE.
2. Leptos shell: Fusion light/dark theme, layout A, dashboard, command palette, task panel.
3. Plugin protocol v1 + `SchemaRenderer`; **synology** plugin read-only (fans, temperatures, bays), then read-write.
4. `rynas-config` with pending/apply/rollback and anti-drift.
5. **storage**: disks, SMART, mdadm + btrfs, scheduled snapshots, scrub.
6. **users** + **shares-smb** + **shares-nfs**.
7. **files** (SynoFile port; first: browsing, transfers, recycle bin, quick look).
8. Basic networking (IP/DNS with test changes), notifications (mail, ntfy, Telegram), apt updates.
9. `.deb` packages, signed community apt repo (aptly), install on synodeb and on a generic Debian VM.

Status (2026-12-13, release 0.9.79):

| # | Status |
|---|---|
| 1 | done (`rynas-web`, `rynasd`, `rynas-auth`: PAM + TOTP, roles, tasks, SSE) |
| 2 | done (`rynas-ui`: shell, light/dark theme, dashboard, command palette, task panel) |
| 3 | partial: the synology hardware is done read-write as a built-in module (`rynas-module`, `rynas-hw-synology`, and a QNAP module); `SchemaForm` renders the app catalogue forms; first-party system plugins exist since 0.9.28 (Photos: own `.deb`, manifest, socket behind rynas-web, `api_version` check, listed in Apps & Plugins from 0.9.33); missing: a documented protocol and installation for third-party plugins |
| 4 | done (`rynas-config`: pending/apply, revisions, drift, `.rynasbak` export) |
| 5 | done (Storage pages, scheduled snapshots and scrub) |
| 6 | done |
| 7 | done (browsing, transfers, recycle bin, quick look in the File Manager page) |
| 8 | done (networking with timed confirmation, notifications by mail/ntfy/Telegram, apt updates) |
| 9 | done: `.deb` built by the release workflow and published as GitHub release assets; from 0.9.70 a signed flat apt repository (packaging/apt: the index is the release `apt`, the packages stay in their releases; no Pages, no branch), added by the package itself, so rynas updates from System > Updates |

### Phase 2 — services and protection
docker, backup, nut, firewall, full networking, log center + metrics history, webdav/ftp,
generic power schedule (rtcwake), synohwd in Rust, third-party plugins, business repo.

Status (2026-12-13, 0.9.79): done: docker (with app catalogue and adoption of existing stacks),
backup (restic-format repositories, snapshot replication local and over SSH, PC backup), nut
(local and network server), generic power schedule (`rynas-power`, rtcwake), Tailscale, web
access (Caddy, own domains, imported certificates), dedup, encrypted folders, firewall
(nftables, from 0.9.62), Syncthing, the Photos plugin. Partial: full networking (VLAN and bridge
creation missing); log center and metrics history (only the last hour of metrics in memory, audit
lines in the journal, SSH login list; no log page); third-party plugins (first-party system
plugins only). Not started: webdav/ftp, synohwd in Rust (rynas drives synodeb's synohwd),
business repo.

### Phase 3 — pro level
zfs, iSCSI/NVMe-oF, directory (AD/LDAP/OIDC/passkey), vm, remote, multi-NAS,
first-boot wizard, migration from the vendor OS (import shares and users), installation ISO.

Status (2026-12-13): remote is partial (Tailscale done, WireGuard management not started).
Not started: zfs, iSCSI/NVMe-oF, directory (AD/LDAP/OIDC/passkey), vm (libvirt/LXC), multi-NAS,
first-boot wizard, migration import from the vendor OS (building blocks exist: adopting existing users with
their UIDs, existing compose stacks and existing btrbk folders), installation ISO.

## Mistakes to avoid (from the research)
- Silently overwriting hand-edited files → header + hash + "import/overwrite" warning.
- Architecture changes that break apps → standard compose, data in readable paths.
- Hiding raw data (SMART attributes hidden by a commercial NAS OS) → "advanced" view always available.
- Fragile configuration DB → full export/import to a single file, secrets included (encrypted with a passphrase).
- Plugins that break at every major release → `api_version` in the manifest, compatibility check before upgrading.
- Inventing a custom parity array → standard mdadm/btrfs/ZFS.
- Surprise monetization → clear rules from day one, no nagging, no mandatory cloud.
