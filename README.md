<h1 align="center">rynas</h1>

<h3 align="center">A complete NAS on plain Debian, in about 16 MB of its own memory.</h3>

<p align="center">
Flexible RAID, shares, snapshots, backups, Docker apps and HTTPS from one web interface.<br>
Written in Rust. Built for power users, usable by anyone.
</p>

<p align="center">
  <a href="https://github.com/rylos/rynas/releases/latest"><img alt="Latest release" src="https://img.shields.io/github/v/release/rylos/rynas?include_prereleases&label=release"></a>
  <a href="LICENSE"><img alt="License: AGPL-3.0" src="https://img.shields.io/badge/license-AGPL--3.0-blue"></a>
  <img alt="Debian 13" src="https://img.shields.io/badge/Debian-13%20trixie-a80030">
  <img alt="Rust" src="https://img.shields.io/badge/Rust-2024-orange">
  <img alt="Status: release candidate" src="https://img.shields.io/badge/status-release%20candidate-blue">
</p>

<p align="center">
  <a href="#light-measured"><b>Light</b></a> ·
  <a href="#why-rynas"><b>Why</b></a> ·
  <a href="#flexible-raid"><b>Flexible RAID</b></a> ·
  <a href="#file-manager"><b>File manager</b></a> ·
  <a href="#features"><b>Features</b></a> ·
  <a href="#install"><b>Install</b></a> ·
  <a href="#synology-and-qnap-hardware"><b>Synology &amp; QNAP</b></a> ·
  <a href="#more"><b>More</b></a> ·
  <a href="docs/"><b>Docs</b></a>
</p>

<p align="center">
  <img src="docs/screenshots/dashboard.png" alt="The rynas dashboard" width="100%">
</p>

Install Debian your way, add one package, and the server becomes a NAS you run from the
browser. Underneath it is all plain Debian: mdadm, LVM, btrfs, Samba, NFS, systemd, Docker Compose.

> [!NOTE]
> **Release candidate.** Every main feature is in place and runs daily on real NAS hardware; what
> is left before 1.0 is testing and fixes. Reports are welcome, and keep backups.

## Light, measured

| | |
|---|---|
| **Idle memory** | **~16 MB** of its own memory for the whole manager: daemon 10 MB + web server 6 MB (~51 MB resident with the program code: 40 + 11) |
| **API answers** | **under 1 ms** for the full storage tree (median of 20 requests) |
| **Download** | one **39 MB** `.deb`; the whole interface loads as **~2 MB** of compressed WebAssembly |
| **Runs daily on** | a 2014 dual-core Celeron J1800 with **2 GB of RAM**, with room to spare |

<sub>Measured on rynas 0.9.26, idle: a DS920+ (Celeron J4125, 4 GB) running Debian 13 through
synodeb, and a QNAP HS-251 (Celeron J1800, 2 GB). Own memory is the anonymous memory in `smaps_rollup`; the
rest of the resident size is the program code mapped from disk, which the kernel can drop and
reload. The optional HTTPS proxy, rynas-caddy, adds 17 MB of its own (61 MB resident). API time: `curl` on rynasd's
Unix socket of the DS920+, rynas 0.9.112.</sub>

## Why rynas

- **A NAS layer, not an operating system.** Stock Debian, standard config files, `apt`
  updates. Remove rynas and you keep a working server with its shares, users and data.
- **It shows its work.** Every storage change is planned before it runs: each step with its
  real command (mdadm, sgdisk, LVM, cryptsetup, btrfs), the disks it will erase by model and
  serial, and how it resumes if the power fails halfway.
- **Every drive counts.** [Flexible RAID](#flexible-raid) uses the full size of mixed drives
  and grows one drive at a time, on plain md, LVM and btrfs.
- **Fast by construction.** Rust from the root daemon to the WebAssembly interface; pages
  update live, and <kbd>Ctrl</kbd> <kbd>K</kbd> reaches any page, setting or action.
- **Power without the cliff.** Guided flows in plain language for everyday tasks; the real
  arrays, subvolumes, units and logs one click away. Nothing dumbed down.
- **In your pocket.** The [Android app](https://github.com/rylos/rynas/releases/download/android/rynas-android.apk)
  browses and manages the shares, uploads and downloads in the background, shows the NAS in
  Android's file picker and keeps alerts and status on the home screen. RyNAS Photos backs up
  the phone's camera and browses the library; RyNAS Surveillance shows the cameras live, the
  recordings and the motion alerts. Paired by QR code, certificate pinned, no Google services.
- **Yours.** No cloud account, no telemetry, every feature free. Apps come from a
  [signed catalogue](https://github.com/rylos/rynas-catalog); Linux PCs get bare-metal
  backups to the NAS.

## Flexible RAID

Classic RAID cuts every drive to the smallest: 4 + 8 + 8 TB in RAID 5 gives 8 TB. Flexible RAID
splits the drives into tiers, each an md array, joined by LVM into one btrfs volume (optionally
LUKS-encrypted): the same drives give **12 TB**, and any one can fail. Two-drive tolerance is
there too. Add a drive or swap one for a larger one and the new space is usable; a growth cut
short by a power failure continues where it stopped. Classic levels (0, 1, 5, 6, 10) stay available.

<p align="center">
  <img src="docs/screenshots/calculator.png" alt="The capacity calculator" width="80%"><br>
  <sub><b>Calculator</b>: every RAID level for any set of drives</sub>
</p>

## File manager

A file manager in the browser that works like a desktop one, on the NAS's own files.

- **Tabs and two panes**: pinned tabs, saved tab layouts, a split view, list, grid and column views;
  in the list, folders expand in place as a tree.
- **Details at a glance**: a large preview with the photo and video details (resolution, camera,
  exposure, codecs, subtitles); colour labels, tags, ratings and comments stored with the file;
  optional columns for resolution, duration and Git status.
- **Advanced search**: names by words, wildcards or regular expression, text inside files, size,
  dates, type and folders to skip; searches can be saved.
- **Batch rename**: counters, dates, folder names and values read from the files (EXIF date and
  camera, image size, song tags), presets of your own, and a live preview of every new name.
- **And more**: compare and sync the two panes, a duplicate finder, earlier versions from backups
  and snapshots, archives opened like folders, a text editor, SMB and SFTP connections.

For the Linux desktop there is its sibling [**ryfile**](https://github.com/rylos/ryfile), a native
file manager in pure Rust with the same tabs and two panes, a transfer window, trash and archives.

<table>
  <tr>
    <td width="50%"><img src="docs/screenshots/files.png" alt="The file manager with tabs, colour labels and the info panel"><br><sub><b>Info panel</b>: large preview, labels, rating and photo details</sub></td>
    <td width="50%"><img src="docs/screenshots/files-tree.png" alt="The details view with folders expanded as a tree"><br><sub><b>Details view</b>: folders expand in place as a tree</sub></td>
  </tr>
  <tr>
    <td width="50%"><img src="docs/screenshots/files-search.png" alt="Advanced search with a regular expression and a saved search"><br><sub><b>Advanced search</b>: regular expressions, size, dates, saved searches</sub></td>
    <td width="50%"><img src="docs/screenshots/files-rename.png" alt="Batch rename with EXIF date and camera tokens"><br><sub><b>Batch rename</b>: EXIF date and camera, with a live preview</sub></td>
  </tr>
</table>

## Features

| | |
|---|---|
| **Storage** | mdadm arrays, btrfs/ext4 volumes, LUKS2, flexible RAID, chassis view, SMART, spin-down, zram; imports disks that already hold data without formatting them |
| **Files** | a full web file manager: upload, tabs and two panes, preview, labels and tags, advanced search, batch rename, folder sync, space analysis, SMB/SFTP connections ([more](#file-manager)) |
| **Shares** | SMB (with Time Machine), NFS, rsync, per-user and per-group permissions, quotas, recycle bin |
| **Snapshots** | scheduled btrfs snapshots, file restore, rollback, system restore points, replication |
| **Backup** | encrypted, deduplicated (restic format) to a NAS, USB disk or cloud, from the NAS or a USB drive; bare-metal backups of Linux PCs |
| **Photos** | plugin: a photo and video library per user, timeline, albums, map, people, phone backup |
| **Surveillance** | plugin: IP cameras, continuous and motion recording, timeline, alerts, retention by space and time |
| **Docker & apps** | compose stacks with an editor, image update checks, and a curated app catalogue installed in a few clicks |
| **Web access** | HTTPS for the interface and every app: `.local` names, Let's Encrypt via DNS, LAN/VPN rules, Tailscale |
| **System** | users and groups, 2FA, network with safe rollback, firewall, apt repositories, scheduler, notifications, UPS |

<table>
  <tr>
    <td width="50%"><img src="docs/screenshots/storage.png" alt="Storage with the chassis view"><br><sub><b>Storage</b>: volumes and a live view of every bay</sub></td>
    <td width="50%"><img src="docs/screenshots/flexraid.png" alt="A flexible RAID volume and its tiers"><br><sub><b>Flexible RAID</b>: 4 + 8 + 8 TB drives give 12 TB</sub></td>
  </tr>
  <tr>
    <td width="50%"><img src="docs/screenshots/apps.png" alt="The app catalogue"><br><sub><b>Apps</b>: a signed catalogue, installed in a few clicks</sub></td>
    <td width="50%"><img src="docs/screenshots/docker.png" alt="Docker compose stacks"><br><sub><b>Docker</b>: your stacks, whoever made them</sub></td>
  </tr>
  <tr>
    <td width="50%"><img src="docs/screenshots/photos.png" alt="The Photos timeline"><br><sub><b>Photos</b>: a library per user, with timeline, map and people</sub></td>
    <td width="50%"><img src="docs/screenshots/surveillance.png" alt="Surveillance events and recordings"><br><sub><b>Surveillance</b>: live cameras, recordings and alerts</sub></td>
  </tr>
</table>

<sub>Screenshots from a local test instance with simulated hardware and demo data.</sub>

## Install

Debian 13 (trixie), amd64. rynas has its own signed apt repository: add its source
(it holds the key too), then install it like any Debian package.

```sh
sudo curl -fsSL -o /etc/apt/sources.list.d/rynas.sources \
  https://raw.githubusercontent.com/rylos/rynas/main/packaging/apt/rynas.sources
sudo apt update
sudo apt install rynas
```

Then open `https://<your-server>:8443/` (or `http://<your-server>:8080/`, which leads there; the
browser warns once about the server's own certificate) and sign in with an administrator account
of the server. New versions show up in **System > Updates** and come
with `apt full-upgrade`, like the rest of Debian. The plugins (`rynas-photos`,
`rynas-surveillance`) install the same way, or from **Apps and plugins**.

The repository's index is the release [`apt`](https://github.com/rylos/rynas/releases/tag/apt),
the packages are the releases' own. Set `Enabled: no` in
`/etc/apt/sources.list.d/rynas.sources` to keep updating by hand.

**By hand.** Each [release](https://github.com/rylos/rynas/releases/latest) has the packages,
built by GitHub Actions, with their `SHA256SUMS`. With the version without the `v`, for
example `0.9.103`:

```sh
V=0.9.103
curl -fLO https://github.com/rylos/rynas/releases/download/v$V/rynas_$V-1_amd64.deb
sudo apt install ./rynas_$V-1_amd64.deb
```

The package adds the apt repository above, so later versions come from it. The PC backup
agent ships in the same releases.

## Synology and QNAP hardware

On Synology hardware, use [**synodeb**](https://github.com/rylos/synodeb): it installs Debian 13
on [supported Synology models](https://github.com/rylos/synodeb#supported-models) with fans,
LEDs, buttons, beeper, power schedule, UPS and every bay working. rynas detects it and adds the
hardware screens (the real chassis, fan modes, LEDs, power schedule); on other machines they
stay hidden. QNAP units have their own module, starting with the HS-251: bays, fans, LEDs and
power recovery.

And of course rynas runs on anything that runs Debian 13 amd64: a mini PC, an old desktop, a
rack server or a virtual machine.

## More

[Installed layout and first sign-in](packaging/deb/README.Debian) ·
[Building and architecture](docs/building.md) · [Design documents](docs/) ·
[Contributing](CONTRIBUTING.md)

## License

rynas is **free software** under the [GNU AGPL v3.0 or later](LICENSE): free for everyone,
companies included, every feature included. The plugin interface (`rynas-api-types`) is
Apache-2.0, so plugins can use any license. An optional subscription may come one day; it will
never lock features ([details](docs/phase0/04-license.md)).

App icons come from [Dashboard Icons](https://github.com/homarr-labs/dashboard-icons)
(Apache-2.0); the logos belong to their owners ([`apps/ICONS.md`](apps/ICONS.md)).

<sub>rynas is an independent project, not affiliated with, endorsed by or supported by
Synology Inc. or QNAP Systems, Inc. Synology, DSM, QNAP and related names are trademarks of
their owners, used here only to describe hardware compatibility.</sub>

<p align="center"><sub>Made in Italy 🇮🇹</sub></p>
