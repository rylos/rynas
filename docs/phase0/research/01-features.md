# Functional analyst report: NAS managers (state as of November 2026) and ideas for rynas

**Reference versions.** TrueNAS 25.10 "Goldeye" came out in October 2025, with 25.10.1 on 18 December 2025. For TrueNAS 26 I only found betas (BETA.2 of 17 June 2026). The official docs already have a `/scale/27/` section, so a stable 26 probably exists, but I did not verify it. OpenMediaVault 8 "Synchrony" (Debian 13) was released in December 2025. Commercial NAS operating systems were studied too, in their releases current in 2026; they are described here by what they do, without names. Research notes that name them are kept locally.

---

## 1. Feature matrix by area

"Commercial" = the commercial NAS operating systems studied (the reference NAS OS sold with the target hardware and others).

| Area | TrueNAS | OMV | Commercial | Notes / best idea |
|---|---|---|---|---|
| **Disks / SMART** | scheduled SMART tests, threshold alerts | full SMART (smartd) and scheduling | simple "Healthy" presentation, vendor disk scans; one system hides the attributes (heavily criticized), another highlights per-disk counters | TrueNAS for data and alerts; simple presentation, but never hide the attributes. |
| **RAID / pools** | ZFS (RAIDZ expansion, hybrid pools with OpenZFS 2.4) | mdadm via UI, ZFS and btrfs via plugins | mdadm+LVM with mixed disks, guided expansion and level migration; parity arrays | Guided mdadm+LVM UX, TrueNAS for ZFS. |
| **LVM** | – | LVM plugin | internal, hidden under the mixed-disk RAID | Hiding it behind guided actions is better for rynas. |
| **Snapshots** | periodic ZFS snapshots, retention, replication | btrfs/ZFS plugin | scheduling, retention, visible from Windows as "previous versions" | All good; previous versions over SMB is a must. |
| **Scrub** | scheduled ZFS scrubs with threshold | cron | scheduled, one per pool, speed limit, resumes after a crash | Speed limit and resume. |
| **Quotas** | per dataset/user/group | ext4/xfs quotas | per user/share | TrueNAS. |
| **SMB / NFS** | complete, Spotlight in 26 | good, "extra options" field | complete, Windows ACLs | OMV's field for extra configuration lines is much appreciated. |
| **WebDAV / FTP / S3 / iSCSI** | iSCSI, NVMe-oF since 25.10, WebShare | FTP, WebDAV and iSCSI via plugins | all, S3 via package | TrueNAS for block protocols. Everyone dropped AFP. |
| **Users / groups / ACLs** | NFSv4/POSIX ACL editor | basic | wizard with per-share permissions, quotas and applications on a single screen | Single-screen wizard. |
| **LDAP / AD join** | AD join, LDAP, IPA | plugin | AD join, LDAP server as a package | Tie. |
| **Networking** | bond/VLAN/bridge with test and automatic rollback | interfaces, bond, VLAN, WPA3 Wi-Fi | bond, VLAN, OVS bridge | TrueNAS for "test changes" with rollback. |
| **Firewall** | almost absent | no native one | per-service rules, geo-IP, auto-block | Per-service rules with geo-IP and auto-block. |
| **Containers / apps** | app catalog on Docker Compose, YAML editor with validation, moving apps between pools | compose plugin (omv-extras) with scheduled backups | compose manager; template-based community catalogs | Curated catalog and simplicity. |
| **VMs / LXC** | VMs, LXC fully supported since 26 | KVM plugin | VM managers, polished GPU passthrough | Passthrough UX. |
| **Backup / replication** | Cloud Sync (rclone), ZFS replication, rsync | rsync, rsnapshot, borg/restic plugins | complete backup suite, PC backup, USB copy, snapshot replication | Commercial UX, TrueNAS for replication and cloud. |
| **Notifications** | alert services (Slack, Telegram, Pushover…) | email | email, SMS, push, webhook, per event; agents (Discord, ntfy, Gotify…) | Multi-channel, per event. |
| **Updates** | trains, ZFS boot environments with rollback | apt and omv-upgrade, shows previous versions | one click, signed versions; OS image with rollback | TrueNAS for rollback via boot environments. |
| **Logs / audit** | SMB and middleware audit | journal | log center: syslog server, file access logs | Tie. |
| **Monitoring** | netdata charts, widget dashboard | widget dashboard, collectd charts | resource monitor with history | History. |
| **UPS** | NUT | NUT plugin | NUT, also UPS server for other boxes | Acting as a network UPS server in a simple way. |
| **Power scheduling** | – | autoshutdown plugin | scheduled power on/off, Wake-on-LAN (relies on vendor hardware) | On Debian it is done with rtcwake and the suspend state. |
| **HW info** | basic sensors | basic | fans, temperatures, LEDs, beep | For synodeb this is gold: the DS923+ LEDs, fans and buzzer. |
| **Remote access** | TrueNAS Connect, still in development | – | vendor relay service, DDNS, Let's Encrypt certificates; Tailscale plugins | For an open source project it makes sense to integrate Tailscale/WireGuard. |
| **2FA / SSO** | TOTP 2FA, API keys, passkeys on WebShare | – | TOTP, passkeys, push sign-in; OIDC | OIDC and passkeys. |
| **API / CLI** | versioned JSON-RPC 2.0 over WebSocket, REST removed in 26, `midclt` | JSON RPC and `omv-rpc` | undocumented web APIs; a GraphQL API | TrueNAS. |

---

## 2. The 20 best ideas to copy

1. **Storage manager with "hidden" mdadm+LVM.** The user sees pool → volume → disk and guided actions (repair, expand, add disk), never `mdadm` or `lvcreate`. On Debian mixed-disk RAID can be built by combining partitions, mdadm and LVM.
2. **Scheduled scrub with speed limit and resume after a crash.** One per pool, not concurrent.
3. **Network "test changes" (TrueNAS).** Applies the change and, if no confirmation arrives from the UI within 60 seconds, rolls back automatically. Essential on a headless NAS.
4. **Boot environments and update rollback (TrueNAS).** With btrfs as root on Debian you get it with a snapshot before every apt run (snapper/grub-btrfs).
5. **A single, versioned API, JSON-RPC over WebSocket (TrueNAS 25.10).** The UI is just a client of the API, and so is the CLI. With push events for job status. https://www.truenas.com/blog/truenas-25-10-1
6. **Asynchronous jobs with progress (TrueNAS middleware).** Scrub, resync, replication and image pulls are "jobs" with percentage, log and the option to cancel them.
7. **"Dirty modules" and Apply (OMV).** Changes accumulate and are applied in bulk, and the UI shows which modules will change (new in OMV 8). https://docs.openmediavault.org/en/7.x/development/howitworks.html
8. **Generating files from a single, declarative database (OMV with Salt, TrueNAS with `etc` plugins).** One source of truth.
9. **"Extra options" field per share and service (OMV, TrueNAS `auxsmbconf`).** Keeps users from hand-editing a file that later gets overwritten.
10. **Declarative YAML plugins for the UI (OMV workbench).** `navigation.d`, `component.d` and `dashboard.d`: a simple plugin needs no JavaScript. https://docs.openmediavault.org/en/7.x/development/plugins.html
11. **App catalog on Docker Compose with a schema-generated form (TrueNAS, community template catalogs).** Plus "install via YAML" with a validating editor, and moving apps between pools. https://www.truenas.com/docs/truenasapps/
12. **Scheduled backup of compose stacks (openmediavault-compose plugin).** Stops, saves the volumes, restarts. https://wiki.omv-extras.org/
13. **Snapshots visible as "previous versions" over SMB.** With Samba's `vfs_btrfs`/`shadow_copy2`.
14. **Single-screen user wizard.** Groups, per-share permissions, quotas and application access together.
15. **Multi-channel per-event notifications (TrueNAS and others).** Email, ntfy, Gotify, Telegram, webhook, with severity level and muting.
16. **Configurable widget dashboards (OMV, TrueNAS) with history.**
17. **Network UPS server with NUT.** The NAS acts as server, the other clients shut down in cascade.
18. **Optional OIDC SSO for the UI, passkeys (TrueNAS WebShare).**
19. **First-boot wizard.** Detects the hardware and proposes pools, network and admin user.
20. **Platform-specific hardware page.** LEDs, fans, buzzer and ports. For synodeb this is the "Synology platform plugin".

---

## 3. Weak points users complain about (to avoid)

- **Manual edits get overwritten without warning (OMV).** The most frequent complaint on r/OpenMediaVault. Countermeasure: a "generated by rynas" header in the files, drift detection (hash of the generated file) with a warning in the UI, documented extension points. https://docs.openmediavault.org/en/8.x/various/advset.html
- **Architecture changes that break apps.** TrueNAS moved from k3s to Docker in 2024. TrueCharts was abandoned without a migration path and many moved their apps elsewhere. Countermeasure: use standard formats (plain compose) and keep app data in readable paths, not inside opaque volumes.
- **Lock-in and paternalism.** Blocks on non-certified drives, SMART attributes hidden, old kernels, features tied to branded hardware. Countermeasure: always show raw data in an "advanced" view.
- **Fragile configuration database.** In TrueNAS the sqlite lock requires restarting middlewared. Configuration backups also need the `pwenc_secret` key. Countermeasure: exportable and restorable TOML/JSON configuration files.
- **Plugins that break at every major release.** Plugins removed automatically on upgrade; in OMV plugins must be ported at every Debian release. Countermeasure: a versioned plugin API and a compatibility check before upgrading.
- **Custom parity arrays.** Writes limited by the slowest disk and penalized by parity, with bugs when mixed with ZFS. Rynas must not invent its own array.
- **Surprise monetization.** Limits on apps, disks and users introduced in a minor release, cloud dependency. It must be stated clearly that rynas is completely free and works without the cloud.
- **Unstable 45Drives Cockpit modules.** A created ZFS pool sometimes does not show up in the UI. Countermeasure: the UI must always re-read the real system state (`lsblk`, `zpool`, `mdadm --detail`), not just its own database.
- **"Experimental" features left half-done for years.** TrueNAS 25.x LXC, Rockstor btrfs replication still in beta.

---

## 4. Proposed roadmap for rynas

**Phase 1 (MVP): "a DS923+ running Debian, managed from the browser"**
- Core: Rust daemon (`rynasd`) with JSON-RPC API over WebSocket, session + TOTP authentication, asynchronous jobs, configuration database and file generators, drift detection.
- Storage: disks (lsblk/udev), SMART with smartctl and scheduled tests, mdadm (create, repair, add disk, resync with progress), btrfs on top of mdadm (volumes, subvolumes as shares, scheduled snapshots with retention, scheduled scrub).
- Shares: SMB (Samba with previous versions and extra options) and NFS.
- Local users and groups, with per-share permissions.
- Read-only networking, plus static IP/DHCP and DNS with test and rollback.
- Dashboard: CPU, RAM, network, disks and temperatures.
- Notifications via email and ntfy/webhook.
- apt updates with a snapshot before upgrading.
- "Synology platform" plugin: LEDs, fans and buzzer.

Rationale: it covers 80% of home NAS usage and replaces the vendor OS on the DS923+.

**Phase 2: services and protection**
- Docker/Podman with compose stacks, catalog from git repositories (schema → form) and stack backups.
- Backup: rsync to another NAS, restic/rclone to the cloud, btrfs send/receive replication.
- UPS with NUT, also as a network server.
- Full networking: bond, VLAN, bridge, per-service nftables firewall.
- Log center with journald, SMB audit and metrics history.
- Third-party declarative plugins.
- WebDAV, FTP/SFTP.
- Power on/off scheduling (rtcwake).

**Phase 3: "pro" level**
- ZFS (plugin, separate license via DKMS).
- Exposed LVM, mixed-size disks.
- iSCSI/NVMe-oF, S3 (Garage/MinIO as an app).
- AD join and LDAP client, OIDC/passkeys.
- VMs with libvirt and LXC.
- Built-in remote access (Tailscale/WireGuard), multi-NAS.
- Guided first boot and a migration assistant from the vendor OS (import shares and users).

---

## 5. Configuration management and extensibility

| | Configuration | Extensibility | Pros | Cons |
|---|---|---|---|---|
| **OMV** | `/etc/openmediavault/config.xml` with a JSON-schema datamodel. `omv-engined` RPC (PHP). Dirty modules in `/var/lib/openmediavault/dirtymodules.json`. `omv-salt deploy run <module>` generates the files and restarts services. | Plugins as .deb packages: datamodel, PHP RPC, Salt states, YAML UI in `/usr/share/openmediavault/workbench/*.d`. omv-extras repo. | Declarative, "just Debian", simple plugins, atomic Apply | Awkward XML, heavy Salt (led to dropping 32-bit), overwrites manual edits, PHP |
| **TrueNAS** | `middlewared` (Python) with sqlite datastore `/data/freenas-v1.db` and `etc` plugins that generate files (Mako templates). | Apps (Docker Compose catalog in git, schema-driven forms). No system plugins: it is a read-only appliance. | Single versioned API, jobs, strong validation, boot environments | Monolithic, closed: no `apt install`. sqlite lock, secrets encrypted with a separate key |
| **Commercial NAS OS** | Key-value files, service manager, undocumented web API; or config files on a USB stick with the OS in RAM. | Packages with start/stop scripts, resources and privileges; XML plugins and template catalogs. | Complete packages (UI, ports, firewall, permissions), large communities | Proprietary, scattered and undocumented configuration, plugins that break on upgrades |
| **Cockpit** | No database: reads and writes the system directly (D-Bus, files, commands). | Modules = folder with `manifest.json` and HTML/JS. | Zero drift, very lightweight | No model, no transactions, every module does its own thing |

**Recommendation for rynas.** A hybrid of TrueNAS and OMV, with Cockpit's discipline:
1. Desired state in **versioned TOML/SQLite**, with serde validation and an exported JSON schema. It is diffable and easy to back up.
2. **Rust generators** (templates, e.g. minijinja) that write files atomically with a header and a hash. No Salt.
3. **Two-phase apply**: preview of the differences, then apply, with rollback for networking.
4. **Reconciliation with the real state**: storage is always read from the system, the database only holds policies.
5. **Plugins**: declarative manifest with configuration schema, generators, menu entries and widgets, plus a separate JSON-RPC backend (external process, any language). This avoids the unstable Rust ABI and isolates crashes. Distributed as .deb packages.

---

**Main sources:**
- https://www.truenas.com/blog/truenas-25-10-1 · https://www.truenas.com/blog/truenas-plans-for-2026 · https://www.truenas.com/docs/truenasapps/
- https://docs.openmediavault.org/en/7.x/development/howitworks.html · https://docs.openmediavault.org/en/8.x/various/advset.html · https://linuxiac.com/openmediavault-8-nas-launches-with-debian-13-upgrade/
- https://github.com/45Drives/cockpit-file-sharing/wiki · https://rockstor.com/docs
- Complaints: r/homelab thread "I quit TrueCharts" (2024), r/OpenMediaVault on file overwriting.
- Commercial NAS OS sources: research notes kept locally.

For this report I did not open the Proxmox VE and Webmin forums: the points about them come from general knowledge and need verification.
