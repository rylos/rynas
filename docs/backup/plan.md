# Backup: complete plan (B1–B8)

Date: 2026-12-14. Inputs: [`inventory.md`](inventory.md) (what rynas has, checked against the
code), [`research/reference-nas-backup.md`](research/reference-nas-backup.md) (the reference
commercial NAS backup suite, including the four jobs the maintainer runs today: must-haves),
[`research/best-of.md`](research/best-of.md) (ranked ideas and pitfalls from the best backup
tools), [`research/rsync-service.md`](research/rsync-service.md) (the rsync service design).

## Principles (unchanged decisions, D-BACKUP / D-PCBACKUP)

- **One engine, one open format**: every versioned backup is a restic-format repository written
  by rustic_core (NAS jobs in `rynas-backup-worker`, PCs in `rynas-agent`). Anything rynas writes
  can be opened by restic or rustic on any PC, with an empty cache. Closed formats are only ever
  *read* (importers), never written.
- **Everything a global default overridable per job** (as in the surveillance plugin): retention,
  checks, windows, bandwidth, excludes, compression; the job page shows inherited / overridden.
- **One scheduler** (systemd timers behind the rynas gate, per-volume queue), **idle low power**
  (nothing periodic on the disks outside scheduled runs; no daemons while idle), **btrfs snapshot
  as the source** of every run and of every verification against source data.
- **Floors that always apply**: never remove the last successful version, keep at least N
  versions, protected versions are never removed, a rule that does nothing is shown as such.
- **Immutability only where a server enforces it** (append-only REST server, object lock); the UI
  never calls anything else immutable.
- **No product names** of commercial software anywhere public; features described by what they do.

## Must-haves from the maintainer's current jobs

Encrypted, compressed, deduplicated multi-version jobs to a local volume, another NAS and a
consumer cloud drive; app and system configuration as a job; capped thinning retention (26–33
versions); scheduled data verification with and without a time limit; per-version change list;
growth alert; automatic resume with retries; subfolder selection across shares; daily and weekly
schedules; re-attaching an existing backup after a reinstall. Milestones B1–B3 cover all of them.

## Milestones

| | Name | Content | Done when |
|---|---|---|---|
| **B1** | Versions you can trust | Max-version cap and the **thinning preset** (hourly 24 h, daily 28 d, weekly after, cap N) next to the calendar rules; safety floors; **retention timeline** in the UI (real versions coloured kept/removed per rule while editing, simulator); **protected versions and labels**; **rotating data verification** with a persisted slice and an optional **time limit** ("100 % read in the last N months"), errors put the job in **restore-only** until acknowledged; **per-run statistics** (files new/changed/removed, bytes added) and the **per-version change list** (tree diff, CSV); **growth and change-spike alerts**; **automatic retry** with a cap | the maintainer's four jobs can be expressed 1:1; preview matches what prune removes (test on a fixture repository); verification resumes where it stopped; a spike test (mass rename) raises the alert |
| **B2** | Apps and settings | Per-app backup and restore with dependencies (Docker stack definition, volumes, database dump presets for PostgreSQL / MariaDB / SQLite online backup, stop / keep running / dump first, hook modes essential / optional / async with explicit success-only or always); rynas configuration as a job with **selective restore** of settings; configuration export/import (`.rynasbak`) in the UI | a stack with a database restores on a clean NAS and starts; a single setting group restores without touching the rest |
| **B3** | Destinations and re-attach | Consumer cloud drives with **sign-in inside the web interface** (rclone authorize flow through the browser; tokens sealed); destination free-space check before a run and trend; the **job definition stored inside the repository** (encrypted) so a reinstalled NAS **re-attaches** with its password; "add an existing repository" for any restic repository | a job to a cloud drive is created without a PC; a reinstalled DS920+ re-attaches to its local and remote backups and restores |
| **B4** | Copies (3-2-1) | **Copy jobs** repository → repository after each run or on their own schedule, own retention, verified-only option, pins/labels/tags re-applied; several destinations per job shown as one 3-2-1 status; **USB rotation**: run on plug-in, verify a slice, eject, notify "safe to remove"; destination maintenance mode (read-only) | a job with a local copy, a USB rotation and a remote copy shows 3-2-1 green; pulling the USB mid-copy is handled |
| **B5** | rynas as a backup server | **rsync service** (shares as modules, daemon on the LAN and rsync-only SSH, socket-activated); **vault**: REST server repositories for other NAS and servers, append-only with prune only on the vault, private repositories, quotas, the receiving view (space, last seen, running, logs); per-user network backup shares for Macs with their own quota | another rynas backs up into the vault and cannot delete; a Linux client syncs with rsync over SSH into a share it may write |
| **B6** | Restore you enjoy | **File history** in the file manager (every version of a file or folder), search by name across versions, diff between two versions; folder download as a streamed archive (no 64 MiB cap); restore conflicts skip / overwrite / keep both; **monthly restore test** (sample restored and compared with the source btrfs snapshot); **recovery kit** with QR, extra keys per administrator and an offline recovery key, key list and revoke | the maintainer finds an old version of a document from the file manager in three clicks; the recovery kit opens the repository with plain restic on a PC |
| **B7** | Defaults, windows, monitoring | Global defaults with per-job override; **time windows** (a run reaching the end stops cleanly and resumes next window), bandwidth per time slot, pause until…; dashboard: last success, overdue with grace, growth chart, dedup ratio, freed space, destination trend; weekly digest; optional health-check ping per job | a long first run spreads over three nights within the window; an overdue job is flagged |
| **B8** | Migration and extras | Importer from the closed archive format of the reference suite (read only, via an MIT library; flags what it cannot decode) and from existing restic repositories; **sync jobs** (mirror, clearly labelled "not a backup"); cold-storage copies (rustic hot/cold) as an explicit choice that leaves restic compatibility | the maintainer's current jobs migrate with their history where readable |

The rsync service (B5) is independent and starts at once, in parallel with B1.

## Order of work

B1 → B2 → B3 first (they cover the must-haves), B5's rsync service in parallel; then B4, B6, B7,
B8. Each milestone: contracts and skeleton first (one agent), then parallel packages with owned
files, then integration, a code review, the maintainer's checks (headless browser with real
clicks, tests through `rbuild`), a release and an install on the DS920+.

## Where things live

Engine: `crates/rynas-backup-worker` (own workspace, rustic_core); NAS side: `crates/rynas-backup`
and rynasd's backup modules; PCs: `crates/rynas-agent`; API types: `rynas-api-types`; UI: the
Backup pages of `rynas-ui` and the file manager (file history). Details and file pointers in
[`inventory.md`](inventory.md).

## B1 API

Contracts of milestone B1 (types in `crates/rynas-api-types/src/backup.rs`, section "B1"; the
retention engine in `crates/rynas-api-types/src/backup/retention.rs`). Every route is under
`/api/v1/backup/restic/…` (rynasd: `/v1/backup/restic/…`), forwarded by rynas-web's proxy, and
**administrator-only, reads too** (rynas-web `admin_read` prefix `/api/v1/backup/`, as every
backup route). Packages and owned files: [`b1-work-packages.md`](b1-work-packages.md).

| Method | Path | Body → answer | Package | Notes |
|---|---|---|---|---|
| POST | `/plan/retention` | `RetentionPlanRequest` → `RetentionTimeline` | A | planner, no side effects (A4). With `job`: that job's real versions (worker `Retain` dry run); with `simulate`: made-up versions (`interval_s`, `days` ≤ 3660). `schedule_interval_s` flags rules shorter than the schedule |
| POST | `/jobs/{name}/snapshots/{id}/tags` | `SnapshotTagsRequest` → 202 `TaskStarted` (task `backup.tag`) | A | protect (`protected`) and label (`label`, `""` removes) a version; the version gets a new id. `{id}` = full snapshot id, never `latest` |
| POST | `/jobs/{name}/acknowledge` | — → 204 | B | clears `BackupStatus.restore_only`; audited |
| POST | `/jobs/{name}/check` (existing) | `CheckRequest` + `rotate`, `time_limit_s` → 202 | B | `rotate`: continue the rotating verification instead of a random share |
| GET | `/jobs/{name}/runs?limit=&before=` | → `[RunStats]` | C | history list (A17): newest first, `limit` 50 (max 500), `before` = `started_ms` of the last item |
| GET | `/jobs/{name}/diff?to=&from=&limit=&after=&filter=&kinds=` | → `SnapshotDiff` | C | `from` omitted: the previous version of the same source (none: all added); `limit` 1000 (max 10 000), `truncated` when cut, next page with `after` = the last path (order: folder by folder, a folder before its contents); `filter` = text in the path (ignoring case, ≤ 256), `kinds` = comma list of `ChangeKind`; the summary counts the whole filtered list. Read (110 s), kept per repository |
| GET | `/jobs/{name}/diff?to=&from=&filter=&kinds=&format=csv` | → `text/csv` download | C | every line, streamed from the worker (`Diff { csv: true }` on stdout), `<job>-<to8>.csv`, columns `kind,path,folder,size_before,size_after,size_delta,modified` (RFC 4180, UTC); 2 at once (429) |
| GET, PUT | `/defaults` | → / `BackupDefaults` → `BackupDefaults` | D | global defaults (key `backup`, field `defaults`); PUT stages, apply through `/config/apply` with keys `backup` (A19b) |
| GET | `/jobs`, `/jobs/{name}` (existing) | `BackupJobView` + `effective`, `coverage` | B, D | effective values (defaults with the job's overrides) and verification coverage |

Changed documents (all additive, `#[serde(default)]`; documents written before B1 read the same):

- `Retention` + `mode` (`rules` | `thinning` | `all`), `max_versions` (cap, 0 none), `min_versions` (floor).
- `Maintenance` + `verify_months` (0: random share as before), `check_time_limit_s` (0: none).
- `BackupJob` + `overrides: JobOverrides` (alert thresholds, `retry`; `None` = global default).
- `BackupConfig` + `defaults: BackupDefaults { alerts: AlertSettings, retry: Retry }` (retry reuses the scheduler's `Retry`; default `Retry::TRANSFER`).
- `BackupStatus` + `verify: VerifyState`, `restore_only: Option<RestoreOnly>`, `last_run_stats: Option<RunStats>`.
- `SnapshotEntry` + `summary: Option<SnapshotSummary>` (rustic's snapshot summary).
- Worker protocol: ops `retain`, `tag`, `verify`, `diff`; events `retained`, `tagged`, `verified`, `diffed`.
- `BackupAlert` + `files` (package D: `value`/`threshold` count files, not bytes: file changes and a change spike by files).
- Run history: `<state>/backup/<job>.runs.json` (`[RunStats]`, newest first, ≤ 200), removed with the job.
- Latest version per source: `<state>/backup/<job>.sources.json` (id, paths, total files), the previous version of the next run for its files removed; removed with the job.
- `WorkerOp::Diff` + `after`, `filter`, `kinds` (package C, `#[serde(default)]`).

Decisions taken with the contracts:

- **Protected versions and labels are restic tags** (`rynas-protected`, `rynas-label:<text>`,
  ≤ 64 characters, no comma), not rustic's delete protection: restic keeps tags when it rewrites
  a snapshot and honours them with `forget --keep-tag rynas-protected`, while it would drop
  rustic's extra snapshot fields. Changing tags rewrites the snapshot file: the id changes.
- **One retention engine** (`retention::plan`, pure, no rustic) used by the worker for forget,
  by rynasd for the simulator and possibly by the web interface for live editing: the preview
  is what forget removes. Calendar periods keep the *latest* version of each period (restic's
  semantics) in the NAS' local time; callers pass the UTC offset of each moment. Thinning keeps
  nothing extra below the cap and removes "no rule" versions before the oldest above it.
  Floors always apply: protected (not counted by the cap), newest per source, `min_versions`,
  future-dated.
- **Rotating verification** cuts the pack-id space in `VERIFY_SLICES` = 256 slices
  (`--read-data-subset n/256`); the next slice and each slice's last good read are persisted in
  the status, so a time-limited check continues where it stopped and the coverage "100 % read
  in the last N months" is computed from `slice_read_ms`.
- **Restore-only**: errors from a check set `restore_only`; runs answer 409
  `backup_restore_only` (new error code) until `acknowledge`; restores, browse and checks still
  run.
- **Files removed** per run = the previous version's total − changed − unmodified (rustic's
  summary has no removed count).
- **Percent thresholds are whole numbers** (`change_pct: u32`): the configuration documents
  derive `Eq`.
- New notification events (package D): `backup.growth`, `backup.change_spike`,
  `backup.file_changes`, `backup.restore_only`.
- **Change spike** (package D): over `spike_factor` × the median of the newest successful runs
  (at most 30, after `baseline_runs`, a job's first full run not counted) by bytes added, or
  else by files new + changed + removed (a mass rename adds few bytes); baselines below 10 MB
  or 100 files count as those. Only successful runs raise alerts.
- **Automatic retry** (package D): the scheduler gate reads the job's effective retry at each
  failure (changed defaults count at once) and does not retry a wrong repository password or
  a job in restore-only (notified at once); bounds as every run policy (≤ 10 attempts).

## B2 API

Contracts of milestone B2 (types in `crates/rynas-api-types/src/backup.rs`, section "B2"; the
setting groups in `crates/rynas-api-types/src/backup/settings.rs`). Every route is
administrator-only, reads too (rynas-web `admin_read` prefix `/api/v1/backup/`), forwarded by
rynas-web's proxy; rynasd paths drop `/api`. Packages and owned files:
[`b2-work-packages.md`](b2-work-packages.md).

| Method | Path | Body → answer | Package | Notes |
|---|---|---|---|---|
| GET | `/api/v1/backup/apps` | → `[AppCandidate]` | A | the stacks of this NAS: folders a backup reads, folders left out and why (shares, system paths, caches), the proposed `AppBackup` (catalogue presets, else the databases found in the images), the jobs that already have it; no Docker: `[]`. A run reads named volumes from a read-only snapshot of the subvolume holding them (the engine's data root), apps in mode `stop` while stopped, else live with a warning; the catalogue's presets are `[[backup.dump]]` in `app.toml` (`docs/phase2/docker-apps.md` § 6.2) |
| POST | `/api/v1/backup/apps/{stack}/test` | `AppBackup` → 202 `TaskStarted` (task `backup.app_test`) | B | each dump run into a discarding sink (size, tool version), each hook's service checked running; writes nothing |
| GET | `/api/v1/backup/restic/jobs/{name}/apps` | → `[AppVersion]` | C | newest first; `complete` = every folder of the manifest still has its version of the same run |
| GET | `…/jobs/{name}/apps/{stack}/manifest?snapshot=` | → `AppManifest` | C | worker `Dump` of `/rynas-apps/<stack>/app.json` (≤ 1 MiB) |
| POST | `…/jobs/{name}/apps/{stack}/plan` | `AppRestoreRequest` → `AppRestorePlan` | C | no side effects: folder mapping (original volume or `volume`), problems by kind |
| POST | `…/jobs/{name}/apps/{stack}/restore` | `AppRestoreRequest` → 202 `TaskStarted` (task `backup.app_restore`) | C | 409 `backup_app_exists` (stack exists, no `replace`), 409 `backup_app_incomplete`, 409 `conflict` (problem `volume_shared`: under `rename` every named volume gets the copy's own name `<rename>_<key>`, written into the compose override; an `external` volume, one whose key the version does not record, or any volume another stack or container uses is refused, never moved aside); audited; holds the job's repository lock |
| POST | `…/jobs/{name}/config/inspect` | `ConfigSnapshotRequest` → `ConfigArchiveView` | D | the version's `/rynas-config/rynas.rynasbak`, opened with the repository password, by setting group with the keys that differ from the applied ones; `latest` = the newest version holding the configuration |
| POST | `…/jobs/{name}/config/restore` | `ConfigSnapshotRestore` → `ConfigRestoreResult` | D | stages **only** the selected keys as the session user's pending changeset; applied with `/api/v1/config/apply`; audited |
| POST | `/api/v1/backup/config/export` | `ConfigExportRequest` → `.rynasbak` download | D | with a passphrase (secrets) only after a recent sign-in (rynas-web `forward_fresh`, 403 `reauth_required`), passphrase ≥ 8 characters (400 `invalid_value`, field `passphrase`); audited |
| POST | `/api/v1/backup/config/import` | the file as the body (≤ 64 MiB, `CONFIG_UPLOAD_MAX`) → `ConfigUpload` | D | streamed by rynas-web (`forward_upload`), kept one hour in `<state>/backup/uploads/` (0600), at most 8 waiting (409 `conflict`); 400 `config_archive_invalid` |
| POST, DELETE | `/api/v1/backup/config/import/{id}` | `ConfigSelection` → `ConfigRestoreResult` / → 204 | D | 404 `config_upload_expired`, 400 `config_passphrase_wrong` (`field` `passphrase`); the upload is removed after an import |

Changed documents (all additive; documents written before B2 read the same):

- `BackupSource` + `App(AppBackup)` (`{"kind":"app","stack":…}`): `mode` (`keep_running` |
  `dump_first` | `stop`), `dumps: [DbDump]` (`postgres` | `mariadb` | `sqlite`, service,
  databases (empty: all), user, `password_env` = the *name* of the container's variable,
  SQLite `path` inside the container), `hooks: [AppHook]` (point `before_backup` |
  `after_backup` | `after_restore`, service, argv `command`, mode `essential` | `optional` |
  `async`, condition `success_only` | `always`, `timeout_s` 300, ≤ 3600), `named_volumes`,
  `outside_folders` (default on), `excludes`. At most 16 dumps and 16 hooks per app, one entry
  per stack per job.
- `RunState` + `app_staging` (staging folders removed by `recover` at rynasd's start).
- Every version a run writes carries `rynas-run:<started_ms>` (`run_tag`), all jobs.
- An app's version of a run: `/rynas-apps/<stack>` (staging folder `<volume>/.rynas-backup/apps-<job>/<stack>`, already excluded from every backup) holding `app.json` (`AppManifest`, `APP_FORMAT` 1) and `dumps/<service>/<database|all>.<ext>`; its stack folder, outside folders and named volumes are versions of the same run at their real paths.
- Worker protocol: **unchanged**. B2 uses `Backup` (extra tag), `Dump` (manifest, `.rynasbak`), `Restore`.
- Error codes: `backup_app_exists`, `backup_app_incomplete`, `config_archive_invalid`, `config_passphrase_wrong`, `config_upload_expired` (with `err.*` in the four languages).
- A version id that names none of the job's versions (not in the repository, another job's, `latest` with none yet) is 404 `not_found` on every route that reads a version, B2's and the older ones, and the PC backups' (the worker answers `WORKER_SNAPSHOT_MISSING` and the id; rynasd's `worker_error` never passes the engine's text on).

Run sequence with apps (`run_job`, hooks already wired, `restic_backup/apps.rs`):
plan the apps (stack folder, outside folders, named volumes) → their folders join the run's
sources → per app: `before_backup` hooks, dumps into the staging folder, manifest → stop the
job's `stop_stacks` and the apps in mode `stop` → read-only btrfs snapshots → start the stacks
again → one version per source, plus `/rynas-apps/<stack>` → start the stacks (when not done
early) → `after_backup` hooks (only for apps whose before-hooks began; `always` also after a
failure; an essential one failing fails the run) → staging removed → retention, maintenance.
An app's folders read its own `excludes` on top of the job's (named volumes and folders below
a dry root alike); a SQLite dump below a dry root reads the file there and names it by its
system path.

Decisions taken with the contracts (to confirm with the maintainer):

- **Dumps are staged on disk**, on the stack's volume, then read as a source; streaming them
  into the snapshot (rustic_core's `stdin_command` / `ChildStdoutSource`) would need the
  sandboxed worker to reach the Docker socket (root-equivalent), so it is left for later. A
  free-space check comes first.
- **Hooks run only inside the app's own containers** (`docker exec`, argv, no shell unless the
  command starts one), never on the host as root. Kopia's three modes; borgmatic's explicit
  `states` reduced to `success_only` | `always`; an after-hook needs its before-hooks to have
  begun (Kopia's pairing): once the first before-hook of an app started (maintenance mode
  switched on, say), its `always` after-hooks run even when a later before-hook fails; its
  `success_only` ones do not (the run failed, there is no backup to act on).
- **Database passwords never enter rynas**: the preset names the container's variable; a
  fixed `sh -c` reads it inside the container.
- **SQLite on the host** with the online backup API (rusqlite) through the service's bind
  folder: no `sqlite3` needed in the image, WAL handled.
- **An app restore defaults to the files** (crash-consistent snapshot or stopped copy); with
  `database: dumps` the database folders start empty, only the database services start, the
  roles then the dumps are loaded, then the rest starts (borgmatic's and the vzdump-style
  order). Images are pulled by the recorded digest when the tag moved.
- **One version per folder, grouped by the run tag**, rather than one multi-path snapshot:
  parents, retention groups and restic compatibility stay as they are; an app version is
  `complete` only when retention kept every folder of that run (the UI says what is missing).
- **Selective restore = stage only the chosen keys** of the archive (`Config::stage_values`
  on a filtered map) as a pending changeset; nothing is applied without the user, the root
  task guard still applies to `scheduler`. Groups are fixed in `settings::group_of` (pure,
  shared with the UI); cautions for storage (other disks), backup (sealed secrets need this
  NAS' key: re-attach is B3) and network (may disconnect).
- **The notification store is never replaced from the web** (rynasd must be stopped):
  `rynasd import --restore-notifications` stays the way.
- **Shares mapped into an app are not part of it** (back them up as shares); the manifest
  lists them as skipped so a restore can warn.
