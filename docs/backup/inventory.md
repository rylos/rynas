# Backup and rsync in rynas: inventory (2026-12-14)

What rynas has today for backup, checked against the code of `main` (d62f4884 plus the
working tree), not only the design documents. Status: **done** (in the code and reachable
from the UI or the API), **partial** (some of it is there), **missing** (designed or asked
for, not in the code).

Sources read: `docs/research/backup.md` (§7 "Implemented design"), `docs/research/pc-backup.md`,
`docs/phase0/05-decisions.md` (D-BACKUP, D-PCBACKUP, D-SNAP, D-REPL, D-CFGBAK, D-FILESVC,
D-TASKS), `docs/phase0/03-modules-roadmap.md`, `docs/phase2/dsm-migration-gaps.md`,
`docs/research/file-services.md` §5, `docs/research/scheduling.md`, `docs/phase1/plan.md`
("API v1: PC backup, file method").

## 1. The backup areas

| Area | What it is | Status | Engine |
|---|---|---|---|
| A. NAS backup to another NAS, a disk or the cloud | versioned, encrypted, deduplicated repositories in the restic format | done (first wave), several planned items missing (§2.10) | `rustic_core` 0.13.0 + `rustic_backend` 0.7.0 in `rynas-backup-worker` |
| B. PC backup, file method | `rynas-agent` on the PC, a restic repository per backup group served by rynasd itself | **done**, with bare-metal restore | `rustic_core` in the agent and in the worker |
| C. PC backup, btrfs method | the PC's read-only btrfs snapshots received by the NAS (agent over HTTPS or btrbk over SSH) | **done**, with bare-metal restore | `btrfs send/receive`, btrbk-compatible names |
| D. Snapshot replication | btrfs send/receive of snapshot jobs to another volume or over SSH | done | btrbk (rendered configuration) |
| E. Configuration backup | `.rynasbak` archive, revision history | partial (CLI export/import, revisions in the UI, config as a source of A; no web export/import) | `rynas-config::archive` |
| F. Local snapshots | scheduled share snapshots, browse/restore/rollback | done (not covered in detail here) | `rynas-btrfs` |
| G. rsync | client use (home moves); rsync daemon and rsync over SSH done (`docs/phase2/rsync.md`); no rsync job | daemon done, job missing (§6) | — |

## 2. NAS backup (area A)

### 2.1 Pieces and files

| Piece | Path | Role |
|---|---|---|
| API and wire types | `crates/rynas-api-types/src/backup.rs` | `Destination`, `BackupSource`, `Retention` (+`SMART`), `Maintenance`, `BackupJob`, `BackupConfig` (key `backup`), `BackupJobRequest/Created/View`, `BackupStatus`, `RunState`, `TestRequest/Result`, `SshKeyCreated`, `SnapshotEntry`, `NodeEntry`, `RestoreRequest/Target`, `CheckRequest`, `RetentionPreview`, `RepoSpec`, `WorkerSource`, `SnapshotScope`, `WorkerRequest/Op/Event`, `redact_secrets` |
| Domain, runner, status (no rustic) | `crates/rynas-backup/src/{domain,repo,runner,status}.rs` | key `backup` (validate only, renders no file), destination → rustic backend string (`repo_spec`, `repo_key`), worker launcher (`run_worker`, `Launch`, `Limits`), status file `<state>/backup/<job>.json` |
| Worker | `crates/rynas-backup-worker/src/{main,zipstream}.rs`, tests `tests/e2e.rs` | own workspace and `Cargo.lock`, one operation per process, JSON request on stdin, event lines on stdout; binary `/usr/libexec/rynas/rynas-backup-worker` |
| Daemon | `crates/rynasd/src/restic_backup.rs` (3288 lines) | routes, sealing, run sequence, maintenance, restore, download, crash recovery, snapshot identity |
| Config archive | `crates/rynasd/src/backup.rs`, `crates/rynas-config/src/archive.rs` | `.rynasbak` export/import (area E) |
| UI | `crates/rynas-ui/src/pages/backup/restic.rs` | tab "Another NAS or cloud" of `/backup` |
| Proxy | `crates/rynas-web/src/proxy.rs` | forwards `/api/v1/backup/restic/…` to rynasd |
| Tests | `crates/rynasd/tests/backup.rs`, worker `tests/e2e.rs` | |

### 2.2 Features

| Feature | Status | Where / notes |
|---|---|---|
| Sources: shared folders, any folder, rynas configuration | done | `BackupSource::{Share, Folder, Config}`; Config = `.rynasbak` encrypted with the repository password, stored as `/rynas-config` |
| Read from a temporary read-only btrfs snapshot | done | `use_snapshot` (default on), `<parent>/.rynas-backup/<job>-<n>`, nested subvolumes snapshotted too (walk ≤100 000 folders); `as_path` = real path (no bind mount, deviation from D-BACKUP) |
| Stop compose stacks during the snapshot | done | `stop_stacks`, container ids saved in `RunState` before the stop, restarted oldest first |
| Excludes | done | job globs + built-ins (`#recycle`, `.snapshots`, `@eaDir`, `.rynas-backup`) |
| Bandwidth limit | done | `bandwidth_kib` (OpenDAL throttle for S3/B2/SFTP, `--bwlimit` for rclone; none for local/REST) |
| Schedule | done | scheduler task `backup-<job>`, `TaskAction::Backup`, default daily 02:00 `Persistent`, 600 s jitter; `ScheduleEditor` in the job editor |
| Retry, queue, maintenance window | done | `Retry::TRANSFER` (3 attempts) via the gate; volume claim through `FsLocks::heavy_paths`; maintenance window opt-in only (`may_follow_maintenance`) |
| Notifications | done | `NotifyPolicy::OnFailure` by default; events `backup.job_ok`, `backup.job_failed` (family `backup.job`) |
| Retention (GFS) | done | `Retention {last, hourly, daily, weekly, monthly, yearly}`; "smart" preset 3/24/7/4/12/3; forget after every run, scoped to the job tag **and** this NAS (host + machine tag, `SnapshotIdentity`) |
| Retention preview | done (B1) | `POST …/plan/retention` with the job: the run's own engine (`Retain` dry run); the old `GET …/preview-retention` (plain forget) was removed |
| Pinned (never deleted) snapshots | missing | |
| Prune | done | every `prune_every_days` (default 7), never `--instant-delete` |
| Check / verify | partial | every `check_every_days` (default 7), random `check_read_percent` (default 2 %) subset; manual check dialog (structure / 5 % / 100 %). The n/12 rotation is implemented in the worker (`Check.slice`) and used by PC groups, **not** by NAS jobs (`slice: None`) |
| Statistics | partial | `BackupStatus`: snapshots, repository bytes, source bytes, added bytes, last ok/error/end, last prune/check (+ok), warnings, interrupted. No dedup ratio, no "data not yet pruned", no history chart |
| Restore: browse versions and folders | done | versions drawer + browser in the UI |
| Restore to another folder | done | only below a rynas volume or a disk under `/media`, no symlink in the path; B6 part 2: folder picker, items directly inside the folder, conflict choice skip / overwrite / keep both, summary, partial on errors |
| Restore to the original place | done | needs `?confirm=true`; staged in `.rynas-restore-<ms>-<n>` then moved into place with the conflict choice (B6 part 2) |
| Download | done (B6 part 2) | one file of any size and a zip of a selection or a folder, streamed from the worker (`restic_backup/files.rs`); no `Range` |
| Search by name across versions | done (B6 part 2) | worker `find`, each tree read once; UI search box in the versions drawer |
| Restore to a new share, snapshot diff, browse from the file manager | missing | |
| Crash/upgrade recovery | done | worker unit `BindsTo=rynasd.service`; at start leftover units stopped, containers restarted, temp snapshots removed, `interrupted` flag |
| Worker sandbox and limits | done | `systemd-run` transient unit, MemoryHigh 1536M / MemoryMax 2G, Nice 19, idle I/O, `ProtectSystem=strict`, minimal capabilities (restore gets chown/fowner/…); at most 2 workers; 30 min stall timeout; per-job persistent cache `/var/cache/rynas/backup/<job>` |
| Per-repository lock | done | normalized repository key, one write operation at a time per repository inside one NAS |
| Lock across NASes (lease in the destination) | missing | |
| Job definition inside the repository | done (B3) | `restic_backup/definition.rs`: after each successful run that changed it, `/rynas-definition/<job>/job.json` as an ordinary version tagged `rynas-definition`, `rynas-definition:<job>` and the machine tag (never the job's tag), newest 5 kept; plain restic lists and dumps it |
| Existing repositories, re-attach | done (B3) | `restic_backup/repositories.rs`: add any restic repository (state `<state>/backup/repositories`, secrets sealed), discover on the volumes, browse/restore every owner's versions, scan the definitions, adopt with path mappings and `continue_history`; a re-attached job runs once confirmed (`backup_adopt_unconfirmed`, `backup.adopt_waiting` once) |
| Cloud-drive sign-in in the web interface | done (B3) | `restic_backup/cloud.rs`: `rclone authorize` on the NAS (sandboxed unit), the redirect address pasted back; Google Drive, OneDrive, Dropbox, pCloud, Box; token sealed as the job's `rclone_config` |
| Several destinations (copy) | missing | one destination per job |
| Destination free-space check before a run | done (B3) | `restic_backup/space.rs`: measured before every run (worker `Space`: `statvfs`, SFTP `df`, `rclone about`; REST/S3/B2 unknown), refused below the need after making what room it can (retention due, unused data) (`backup_destination_full`, notified once per crossing, no automatic retry: the next scheduled run measures again), `backup.destination_low` below the mark; history and trend in `<state>/backup/<job>.space.json`; per-job override |
| Warning for recycle bin / snapshots on the destination share | missing | |
| 3-2-1 indicator, dashboard card | missing | |
| restic safety net (monthly `restic check`, "Repair index") | missing | `restic` is only a `Recommends` of the package |
| CI interop test rustic ↔ restic 0.18 | missing | |
| Immutability: append-only server side for NAS jobs, object lock | missing | append-only exists only for PC repositories (area B) |

### 2.3 Destinations

| Kind (`Destination`) | rustic backend | Status | Notes |
|---|---|---|---|
| `local` (USB disk, another volume) | `local` | done | must be on a mounted filesystem other than `/`; no disk-UUID binding or hot-plug trigger |
| `rest` (restic REST server, e.g. another NAS) | `rest:` | done (client) | password secret. rynas does not run or manage a REST server for other NASes (`restic-rest-server` only `Suggests`) |
| `sftp` | `opendal:sftp` | done | key only: rynas generates ed25519 (`POST …/ssh-key`), host key pinned at the test, `ssh -F none` wrapper |
| `s3` (and S3-compatible) | `opendal:s3` | done | `disable_config_load=true` |
| `b2` (B2 native API) | `opendal:b2` | done | |
| `rclone` (any remote, OAuth cloud drives; sign-in in the UI since B3) | `rclone:` | done | the remote's `rclone.conf` section is a sealed secret; refreshed tokens re-sealed in `<state>/backup/<job>.secrets`; needs `rclone` (`Recommends`; upstream from rynas' apt repository, B3) |
| WebDAV, Azure, GCS through OpenDAL | — | missing | supported by `rustic_backend`, not offered |

### 2.4 Encryption and keys

| Item | Status | Notes |
|---|---|---|
| Repository encryption (restic format) | done | password generated (32 chars, `getrandom`) or given; shown once, dialog closes only after "I have saved it", copy and download as text |
| Secrets at rest | done | sealed with rynasd's age key (`<state>/notify/secret.key`) into `BackupJob.sealed`; never in views; worker gets them on stdin, files 0600 in a private folder; output redacted |
| Password change of a saved job | refused by design | another password = another job |
| Extra keys per administrator (`key add`) | missing for NAS jobs | `WorkerOp::AddKey/RemoveKey` exist (used by PC groups) |
| Recovery kit (PDF) for NAS jobs | missing | exists for PC groups |

### 2.5 API (`/api/v1/backup/restic/…`, administrators only, reads too)

| Method | Path | |
|---|---|---|
| GET, POST | `/jobs` | list `BackupJobView`; create `BackupJobRequest` → `BackupJobCreated` (password once); stages `backup` + `scheduler` |
| GET, PUT, DELETE | `/jobs/{name}` | the repository stays on delete |
| POST | `/test` | `TestResult`: empty / opens (n versions) / locked / failed, SFTP host-key fingerprints |
| POST | `/ssh-key` | new SFTP key pair (private key kept 1 h in memory) |
| POST | `/jobs/{name}/run`, `/check`, `/restore` | tasks `backup.run`, `backup.check`, `backup.restore` (202) |
| GET | `/jobs/{name}/snapshots[?all_hosts=true]`, `/browse?snapshot=&path=`, `/download?snapshot=&path=`, `/preview-retention` | reads, 110 s timeout, scoped to the job |

| GET, POST | `/jobs/{name}/space` (B3) | the destination's space history, trend, next run's need; measure now |
| POST | `/jobs/{name}/confirm` (B3) | a re-attached job may run |
| GET, POST, DELETE | `/repositories[/{id}]`, `/repositories/discover`, `…/{id}/scan`, `/snapshots`, `/browse`, `/download`, `/restore`, `/adopt/plan`, `/adopt` (B3) | existing repositories and re-attach |
| GET, POST, DELETE | `/api/v1/backup/cloud/providers`, `/cloud/signin[/{id}[/redirect\|/answer]]` (B3) | cloud-drive sign-in |

### 2.6 Worker protocol (`WorkerOp`)

`test`, `init`, `backup`, `forget` (with `min_age_days`), `prune`, `check` (`read_percent`, `slice`),
`snapshots`, `ls`, `restore`, `dump` (`max_bytes`), `stats`, `add_key`, `remove_key`, `init_pc`
(`chunk_mib` 1|2, larger packs), `index_info`, `stream` (file or stored zip64 to stdout),
`space` (B3: the destination's total and free bytes; never opens the repository).
Events (`WorkerEvent`) carry progress, results and `secret_changed`.

### 2.7 Data formats

- Repository: standard restic format v2 (default chunker for NAS jobs; PC groups 1 or 2 MiB
  average chunk and 64→512 MiB packs, still readable by restic).
- Snapshot tags: `rynas`, `rynas-job:<job>`, a machine tag (`MACHINE_TAG_PREFIX`); host name;
  `as_path` = original path.
- Configuration: key `backup` (`BackupConfig { jobs }`) in `config.db`; status JSON
  `<state>/backup/<job>.json`; identity `<state>/backup/snapshot-identity`; sealed overlay
  `<state>/backup/<job>.secrets`; downloads via `<state>/backup/dl/`.
- B3: space samples `<state>/backup/<job>.space.json`; added repositories and pending
  adoptions `<state>/backup/repositories` (0600, secrets sealed); the job definition
  (`JobDefinition`, format 1) staged in `<state>/backup/definition-<job>/job.json` and stored
  as `/rynas-definition/<job>/job.json` in the repository; `SnapshotIdentity::machines`.

### 2.8 UI (route `/backup`, tab 0 "Another NAS or cloud")

`crates/rynas-ui/src/pages/backup/restic.rs`:
- job list (`panel`, `job_row`): destination, schedule/next run, last result, size, versions;
  Back up now, Versions, Check, Edit, Delete;
- job editor drawer (`job_editor`, one form in question order: what — shares, configuration,
  folders; where — destination kind + fields + Test; when — `ScheduleEditor`; versions to keep;
  password generate/own; options — snapshot, stacks, excludes, bandwidth). Not a multi-step
  wizard;
- `password_dialog`, `check_dialog`, `versions_drawer`, `browser`, `restore_dialog`
  (original place / folder).
- B3: the cloud drives by name in the destination choice with the sign-in dialog
  (`cloud_signin.rs`), the free-space column and the space card of the job drawer
  (`restic_space.rs`), the "Repositories" section with add, discover, scan, browse, restore,
  "New job here" and re-attach (`repositories.rs`), "Waiting for confirmation" with Confirm in
  the job list.

### 2.9 Scheduler integration (unified scheduling)

Each job is a scheduler task (`/etc/systemd/system/rynas-task-backup-<job>.{service,timer}`)
started by `rynasctl job run backup-<job>`, behind the gate (`ExecCondition=+rynasctl gate <id>`):
pause all / per task, overlap, catch-up deadline, retries, queue per volume (heavy claim),
history in `scheduler.db`. Visible in System › Task Scheduler (`/system/scheduler`) and in the
week overview (`/system/schedule`). Code: `crates/rynas-scheduler`, `crates/rynas-schedule`,
`crates/rynasd/src/{gate,claims,scheduler,schedule_view}.rs`.

### 2.10 Open items collected from docs (§7 "Open for the next waves" of `docs/research/backup.md`)

n/12 rotating read-data check for NAS jobs; "data not yet pruned"; 3-2-1 indicator counting
btrbk replicas; recovery kit PDF; `key add` per administrator; multi-destination copy;
lease-based lock across NASes; restic CI interop test; monthly restic check + "Repair index";
recycle-bin/snapshot warning on the destination;
browse in the file manager; snapshot diff; folder download as an archive. Phase 3: multi-NAS,
central REST repository with private repos, object lock, scheduled restore tests, cold storage.

No TODO/FIXME markers were found in the backup code (`rynas-backup*`, `restic_backup.rs`,
`pc_backup.rs`, `pc_agent/`, `rynas-agent`, `pages/backup`).

## 3. PC backup (areas B and C): done

Decision D-PCBACKUP: two equal methods per PC, one agent (`rynas-agent`), one console.
Detailed design and as-built notes: `docs/research/pc-backup.md` §4, §10–§12; API in
`docs/phase1/plan.md` "API v1: PC backup, file method"; phone approval API in
`docs/phase2/pc-restore-approval.md`.

### 3.1 Files

| Piece | Path |
|---|---|
| Agent (own workspace, static musl binary, `rustic_core` =0.13.0) | `crates/rynas-agent/src/` — `backup.rs`, `backend.rs` (rustic over rynas' REST), `btrfs.rs`, `lvm.rs`, `freeze.rs`, `mounts.rs`, `manifest.rs`, `gpt.rs`, `bootcopy.rs`, `btrbk.rs`, `send.rs` (btrfs method), `scheduler.rs`, `http.rs`, `trust.rs`, `power.rs` (sleep / WoL), `facts.rs`, `probe.rs`, `state.rs`, `restore/{mod,tui,plan,exec,source,restic,btrfs,legacy,lvm,fstab,paths,approval,hangup}.rs` |
| Agent packaging | `packaging/agent/` (build.sh, .deb/.rpm, systemd unit); release job builds x86_64 and aarch64 |
| NAS, file method | `crates/rynasd/src/pc_agent/{mod,repo,maint,approval}.rs`; agent routes without session in `crates/rynas-web/src/pc_agent.rs` |
| NAS, btrfs method and btrbk receive | `crates/rynasd/src/pc_backup.rs` (6890 lines), filter `rynas-btrbk-filter`, account `rynas-pcbackup`, space by neighbours in `rynas_btrfs::pcspace` |
| Types | `crates/rynas-api-types/src/pcagent.rs` (`PcPlan`, `AgentPlan`, `PcDeviceSettings`, `PcMethod`, `PcAgentSettings`, `PcChunking`, `PcState`, `PcProgress`, `PcRun`, `BareMetalReady`, `PcMaintenance`, `PcDevice`, `PcGroup`, `PcBackupOverview`, `Manifest`…), `pcbackup.rs` (`PcTarget`, `PcRetention`, `PcIssue`, `PcRun`, `PcMeasure`, `PcRetentionPreview`, `PcTargetCreate/Update`…) |
| UI | `crates/rynas-ui/src/pages/backup/{pcs,agent,restore_requests}.rs` |
| Tests | `crates/rynasd/tests/{pc_backup,pc_backup_host,pc_btrfs_e2e,pc_btrfs_restore_e2e,pc_agent_schedule_e2e}.rs`; `packaging/test-pcbackup{,-loop,-lvm,-schedule}.sh` |

### 3.2 Features

| Feature | Status | Notes |
|---|---|---|
| Pairing with one-time code (15 min) and pinned certificate fingerprint | done | trust = NAS local CA + NAS identity (`agent.crt`, SAN `<nas_id>.rynas.invalid`) |
| Revocation, re-addressing (`set-server`) | done | |
| Plans pushed by the NAS (no local config) | done | interval, fixed times (OnCalendar, NAS time zone), at boot, allowed 7×24 window, pause all, Back up now / Cancel via long poll |
| File method: restic repository per backup group | done | rynasd serves the restic REST protocol itself (`/v1/pcbackup/repo/{group}/…`): token per PC, append-only, group quota, 423 during maintenance; tag `pc-<device>` |
| Consistency | done | btrfs and LVM snapshots; ext/XFS read hot with change detection, optional freeze with watchdog; ESP as files; private read-only mount namespace saved as `/` |
| Layout manifest `/.rynas/manifest.json` | done | one schema for both methods (GPT, md, LVM, LUKS parameters never the header, filesystems, fstab/crypttab/cmdline, loader, initramfs) |
| NAS-side retention (with minimum age), prune, check (n/12 rotation) | done | in the worker, memory budget `maintenance_memory_pct` (estimate from index size), postponed with reason when over budget; nightly system task `pc-maintenance` |
| Recovery kit, NAS key in every repository, extra keys | done | `POST /v1/pcbackup/groups/{group}/recovery-kit` |
| Web file restore (file method) | partial | browse, download a file, zip of a selection (streamed). Restore into a NAS folder: missing for the file method |
| Web file restore (btrfs method) | done | browse + copy-out into a NAS folder (no overwrite) |
| btrfs method (agent native) | done | snapshots with btrbk-compatible names, `btrfs send | zstd` over HTTPS, NAS-owned GFS retention, chain-safe deletes, space by neighbours |
| btrbk over SSH (legacy) and adopting existing folders | done | |
| Bare-metal restore from any live Linux (TUI `rynas-agent restore`) | done | auth by phone approval (commit-reveal), restore code, or admin + TOTP; GPT recreate, LUKS (passphrase), **LVM linear** (`restore/lvm.rs`: names kept, UUIDs swapped via vgcfgbackup/restore, shrink on smaller disk), original UUIDs, initramfs + loader reinstall, removable EFI fallback, report to NAS; SIGHUP-safe; from both methods |
| Restore limits | known | md refused; thin/raid/striped/cache LVM and PV on whole disk/md refused (`Manifest::lvm_unsupported`, `ReadyReason::ManualLayout`); TPM2/FIDO2 re-enrolment by the user |
| Single-file / single-volume restore in the TUI, restore to the PC from the web | missing | "later TUI phases" / "phase 2" |
| Windows / macOS agent | missing | |
| Late / failed / space alerts | done | `pcbackup.agent_late/failed/critical/resumed`, `pcbackup.low_space`, `pcbackup.receive_*`, `pcbackup.subvolume_late`, restore-request events |

### 3.3 API (summary)

- Admin, file method: `GET /v1/pcbackup`, `PUT /settings`, `POST /pairings`, `DELETE /pairings/{id}`,
  `PUT|DELETE /groups/{group}`, `POST /groups/{group}/maintenance|recovery-kit`,
  `…/devices/{device}` (+`/backup-now`, `/cancel`, `/versions`, `/browse`, `/download`, `/zip`,
  `/restore-code`), `GET /devices`, `/restore-requests` (+approve/deny), `POST /restore-choice`.
- Agent (no session): `/v1/pcbackup/agent/{pair,plan,trust,status,report,facts}`,
  `btrfs/{snapshots,receive}`, `restore/{login,report}`, `restore/btrfs/{device}/{snapshots,manifest,legacy,send}`,
  `restore-requests[/{id}[/reveal]]`, `restore/admin-login` (rynas-web); repository `/v1/pcbackup/repo/{group}/{*rest}`.
- btrfs folders: `/v1/pc-backups/setup`, `plan/adopt`, `plan/retention`, `targets[/{device}]`
  (+`usage`, `browse`, `copy-out`, `prune`, `sizes`, `snapshots/{name}`).

### 3.4 UI (route `/backup`)

- Tab 1 "PCs: btrfs snapshots" (`pcs.rs`): list, Add a PC (agent or btrbk, new or existing
  folder), drawer (status, snapshots by run or subvolume, measure space, delete old, browse,
  copy out, "Restore on an empty disk", folder and rules, btrbk setup), settings dialog.
- Tab 2 "PCs: file backup" (`agent.rs`): PCs and groups, Add a PC (pairing code + command +
  fingerprint), drawer (status, progress, Back up now/Cancel, settings with `IntervalEditor`,
  versions, browse, download, zip, restore code, revoke), feature settings (folder, quota,
  maintenance hour, memory share, chunking).
- Above the tabs: pending restore approvals (`restore_requests.rs`). Header link to Storage ›
  Space (`/storage/space`).

## 4. Snapshot replication (area D): done

D-REPL: replica targets inside a snapshot job (`SnapshotJob.replicas`), btrbk `target
send-receive`; local volume (`/<volume>/.replicas/<job>`) or SSH (own ed25519 key,
`ssh_filter_btrbk.sh`, pinned host keys, `ssh -F none`), retention, browse/restore/promote.
API `/v1/snapshots/replication…` (`crates/rynasd/src/replication.rs`), UI in Snapshots
(`/snapshots`, `pages/replication.rs`), scheduler action `TaskAction::Replicate` (retry 3).

## 5. Configuration backup (area E): partial

| Item | Status | Where |
|---|---|---|
| `.rynasbak` archive (tar + zstd: `manifest.json`, `config.db` via SQLite backup API, `secrets.age` only with a passphrase, other state DBs such as `notify.db`) | done | `crates/rynas-config/src/archive.rs` (`FORMAT` 1), `crates/rynasd/src/backup.rs` |
| Export / import | partial: CLI only | `rynasd export --out … [--passphrase-file]`, `rynasd import <file> [--passphrase-file] [--owner]` (import stages a pending changeset) |
| Export / import from the web UI | missing | no route, no button |
| Configuration as a source of a NAS backup job | done | `BackupSource::Config` (exported with the repository password) |
| Revision history with restore-as-pending, drift import/overwrite | done | `/v1/config/{pending,apply,discard,revisions,revisions/{n}[/restore],drift…}`, UI `/system/configuration` |
| Automatic `.rynasbak` after each apply / before upgrades | missing | (D-CFGBAK phase 2) |
| Hardware-migration restore wizard | missing | |
| Per-stack backup export (compose + data) | missing | roadmap "missing: per-stack backup export" |

## 6. Interoperability with commercial NAS backup apps

- No reader or writer for proprietary multi-version backup formats:
  **missing**, and not planned.
- The "rsync-compatible server" destination those apps offer needs an rsync daemon on
  rynas: **missing** (§7).
- What exists: rynas' own repositories open with stock `restic` or `rustic` on any PC (the
  free "explorer" equivalent), stated in the design.
- Note: the UI has a list of commercial app names only as a guard in `files_check.rs` and
  `i18n.rs` (tests that keep those names out of the interface).

## 7. rsync: current state

### 7.1 What exists

| Use | Status | Where |
|---|---|---|
| rsync as a client for moving user homes between volumes | done | `crates/rynas-services/src/homes.rs` (`RSYNC_BASE = ["-aHAXx", "--numeric-ids", "--no-inc-recursive"]`, two passes + dry-run check, cancellable; home-move blocker `NoRsync` when missing, `crates/rynas-api-types/src/services.rs:1520`) |
| Package dependency | done | `rsync` in `Recommends` (`crates/rynas-web/Cargo.toml` `[package.metadata.deb]`) |
| User scheduled commands with rsync | done (generic) | Task Scheduler "command" action; rsync used as the example text (`pages/scheduler.rs`), `\r` progress lines handled in the live log (`scheduler_live`) |
| Firewall knows the rsync daemon | done (detection only) | `crates/rynas-services/src/firewall/mod.rs`: program `rsync` → service `rsync`, canonical port TCP 873; UI label `fw.svc.rsync` in `pages/network/firewall.rs` `NAMED` |
| rsync backup job (push/pull to another server) | missing | roadmap: "no plain rsync job" |
| rsync daemon (`rsyncd`) with modules per share and rsync accounts | done (2026-12-14, `docs/phase2/rsync.md`) | designed in D-FILESVC / `docs/research/file-services.md` §5 (rsync 3.4.1, `/etc/rsyncd.conf` one module per share, `/etc/rsyncd.secrets` 0600, separate rsync accounts, LAN/VPN only) |
| rsync over SSH restricted | done (modules only, through `rynas-rsync-helper`; `docs/phase2/rsync.md`) | designed (`command="rrsync -wo <path>",restrict` in `authorized_keys`) |
| rsync per share | done (rsync tab of the share editor) | sketched in `file-services.md` (SMB NFS SFTP DAV rsync) |

### 7.2 File services page today (where a new service would go)

Route `/services` (System › File services), component `FileServices` in
`crates/rynas-ui/src/pages/services.rs` (354 lines). Layout: a grid of cards:
1. **SMB** card (`smb_form`, `recycle_cleanup`) — `GET|PUT /api/v1/services/smb`, `POST /services/smb/recycle-cleanup`;
2. **NFS** card (`nfs_form`) — `GET|PUT /api/v1/services/nfs`;
3. **Exports** list (`exports`) — from `GET /api/v1/shares` (per-share NFS rules edited on the share);
4. **SSH** link card → `/services/ssh` (`pages/ssh.rs`, separate page).

Helpers in the same file: `running_pill`, `save_row` (Save enabled when the draft differs;
uses `form::Draft`). Per-share protocol switches live in the share editor
(`pages/shares.rs`). Strings: `svc.*` keys in `crates/rynas-ui/src/i18n.rs` (English) and
`crates/rynas-ui/assets/i18n/{it,ru,zh-CN}/core.txt`.

WebDAV and FTP: **not implemented** (no code; firewall only detects `ftp`). SFTP: provided by
the SSH service, not as its own card (below).

### 7.3 How a file service is modelled end to end

**SMB / NFS (configuration-domain model, staged apply):**

| Layer | SMB / NFS |
|---|---|
| Types | `crates/rynas-api-types/src/services.rs`: `SharesConfig { smb: SmbSettings, nfs: NfsSettings, shares: Vec<Share>, remove_folders }`; per share `Share.smb: ShareSmb`, `Share.nfs: ShareNfs` (`NfsRule`, `NfsSquash`), `SmbPreset`, `RecycleSettings`, `ShadowCopySettings`; views `SmbState`/`NfsState` (settings, running, pending) |
| Config schema | one key `shares` (`SHARES_KEY`) in `config.db`: `smb.conf` and the exports are rendered from all shares together |
| Apply (Applier) | `crates/rynas-services/src/shares.rs` `impl Applier for SharesDomain` (order 20): `key`, `order`, `follows`, `follow_reload`, `templates`, `validate`, `validate_change`, `render` (→ `ManagedFile`s: `smb.conf` checked by `testparm`, Avahi file, `/etc/exports`, `nfs.conf`), `check_files`, `reconcile` (ACLs on share roots, start/stop/reload `smbd.service` (`SMBD`), `nfs-server.service` (`NFS_SERVER`)), `health`, `state_drift`; renderers in `smb.rs`, `nfs.rs`; host access through `host::ShareHost` (`HostShares` / `MemoryShares` for tests and `--dry-system`); golden files `crates/rynas-services/src/golden/` |
| Registration | `crates/rynasd/src/main.rs` builds `SharesDomain::new(host, accounts)` and registers it with `rynas_config` |
| rynasd routes | `crates/rynasd/src/services.rs` (`smb_get/smb_put/nfs_get/nfs_put`, `recycle_cleanup`): every write stages a pending change of the session user; `POST /v1/config/apply` applies with rollback |
| rynas-web | `crates/rynas-web/src/proxy.rs` forwards `/api/v1/services/…` (route list with methods) |
| Firewall | `crates/rynas-services/src/firewall/mod.rs`: `service_of(program)` maps listeners (`smbd`→`smb`, `rpc.mountd`→`nfs`, `rsync`→`rsync`…) and `canonical(id)` fixed ports; services are found from what listens (`inventory`), so a new daemon appears automatically once mapped; UI names in `NAMED` (`pages/network/firewall.rs`) + `fw.svc.*` strings |
| UI | card in `pages/services.rs` with `Remote::with_config(url)` + `Draft` + `save_row`; per-share fields in `pages/shares.rs` |
| Tests | `crates/rynas-services/src/tests.rs`, `packaging/test-services.sh` |

**SSH / SFTP (drop-in with timed trial, not a config domain):**

| Layer | SSH |
|---|---|
| Types | `crates/rynas-api-types/src/ssh.rs` (`SshState`, settings); per user `LocalUser.shell: ShellAccess {None, Sftp, Shell}` in `services.rs` |
| Apply | `crates/rynas-services/src/ssh/{config,keys,logins,mod}.rs`: one drop-in `/etc/ssh/sshd_config.d/00-rynas.conf`, `Match Group rynas-sftp` → `ForceCommand internal-sftp` (no chroot), timed trial with confirm/rollback |
| rynasd routes | `crates/rynasd/src/ssh.rs`: `GET|PUT /v1/services/ssh`, `POST …/confirm`, `…/rollback`, `GET …/logins`, `GET|POST …/keys/{user}`, `POST …/keys/{user}/remove` |
| UI | `/services/ssh` (`pages/ssh.rs`), link card on `/services` |

**Where an rsync service would slot in:** either as a new config domain like `shares`
(new key, e.g. `rsync`, with an `Applier` rendering `/etc/rsyncd.conf` + `/etc/rsyncd.secrets`
and reconciling `rsync.service`), or as extra fields of `SharesConfig` (`Share.rsync` +
`RsyncSettings`) rendered by `SharesDomain`; routes in `crates/rynasd/src/services.rs`,
forwarding in `crates/rynas-web/src/proxy.rs`, a card in `pages/services.rs`, a column/switch
in `pages/shares.rs`; the firewall already detects port 873. rrsync over SSH would extend
`rynas-services/src/ssh/keys.rs` (forced command per key).

## 8. Known limits (summary)

- NAS jobs: one destination each, random check subset, no retention
  preview in the UI, no space check on the destination, no cross-NAS lock, no object lock.
- Secrets depend on rynasd's age key: a lost `<state>/notify/secret.key` means re-entering the
  destination secrets (the repository password must be kept by the user).
- rustic_core has no cancel API: cancel = stopping the process (rustic saves its index every
  5 minutes, so a resumed run does not upload that data again).
- Restore targets limited to volumes and `/media` disks; the configuration source is never
  restored onto `/`.
- PC file method: no restore into a NAS folder nor back to the PC from the web; bare-metal only
  for md-less layouts with linear LVM.
- No rsync job, rsync daemon, WebDAV or FTP service; no compatibility with proprietary backup
  formats of commercial NAS apps.
