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
  `backup.file_changes`, `backup.restore_only`; later `backup.unread` (files or folders a run
  could not read: they are missing from the version, the run ends as partial and the
  retention is on hold; sent when that begins and when more items are missing).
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

## B3 API

Contracts of milestone B3 (types in `crates/rynas-api-types/src/backup.rs`, section "B3").
Every route is administrator-only, reads too (rynas-web `admin_read` prefix
`/api/v1/backup/`), forwarded by rynas-web's proxy; rynasd paths drop `/api`. Packages and
owned files: [`b3-work-packages.md`](b3-work-packages.md).

| Method | Path | Body → answer | Package | Notes |
|---|---|---|---|---|
| GET | `/api/v1/backup/cloud/providers` | → `CloudProviders` | A | rclone's version and whether it is at least `RCLONE_MIN_VERSION` (1.60.0, Debian 13's); the drives offered (`CloudProviderId`: Google Drive, OneDrive, Dropbox, pCloud, Box) |
| POST | `/api/v1/backup/cloud/signin` | `CloudSignInStart` → `CloudSignIn` | A | starts `rclone authorize` on the NAS; answer at `open_link` with the provider's sign-in address. 409 `cloud_signin_busy` while another sign-in waits (rclone's port is fixed), 503 `tool_missing` without rclone |
| GET, DELETE | `/api/v1/backup/cloud/signin/{id}` | → `CloudSignIn` / → 204 | A | another user's sign-in, or 404 `cloud_signin_expired` after `CLOUD_SIGNIN_TTL_S` (15 min) or a cancel (rclone stopped); a failed one keeps answering its `failed` step until then, so the page polling it and the request that made it fail both see the real error. Logs and the audit trail show only 8 hex digits of the id's SHA-256 (the id is a handle to the finished configuration) |
| POST | `/api/v1/backup/cloud/signin/{id}/redirect` | `CloudRedirect` → `CloudSignIn` | A | the address the browser ended on after "allow"; 400 `cloud_redirect_invalid` (`field` `url`): not `127.0.0.1`/`localhost`:53682, another `state`, no `code`; 400 `cloud_signin_denied` (`error=` from the provider, or the exchange refused) |
| POST | `/api/v1/backup/cloud/signin/{id}/answer` | `CloudAnswer` → `CloudSignIn` | A | a question rclone asks after the sign-in that rynas does not answer itself (OneDrive: which drive) |
| GET | `/api/v1/backup/restic/jobs/{name}/space` | → `DestinationSpace` | B | the history (`<state>/backup/<job>.space.json`, ≤ `SPACE_HISTORY_MAX`), the trend over `SPACE_TREND_DAYS`, what the next run needs, the effective settings |
| POST | `/api/v1/backup/restic/jobs/{name}/space` | → `SpaceSample` | B | measures now (worker `Space`, 110 s; reads no repository, takes no repository lock). Samples are taken only here and before each run (no polling); with the job's `check_space: false` a run still records its sample and warns, but is never refused |
| GET, POST | `/api/v1/backup/restic/repositories` | → `[RepositoryView]` / `RepositoryAdd` → 201 `RepositoryView` | D | an existing repository to browse and restore (`<state>/backup/repositories`, secrets sealed, no apply); it must open: 404 `not_found` (no repository there), 400 `backup_repository_locked` (`field` `repository_password`); audited |
| GET | `/api/v1/backup/restic/repositories/discover` | → `[FoundRepository]` | D | restic repositories in this NAS' volumes and disks (on demand only; ≤ 4 levels; never snapshot, recycle-bin, indexing or hidden folders) |
| DELETE | `/api/v1/backup/restic/repositories/{id}` | → 204 | D | forgets the entry; the data stays |
| POST, GET | `…/repositories/{id}/scan`, `…/scan/{task}` | → 202 `TaskStarted` / → `RepositoryScan` | D (C reads) | the task `backup.repository_scan` (one per repository at a time, with progress: the version list, then each definition; a slow repository may take longer than a request may wait), then its result: version groups (host, machine tag, job, paths) and the job definitions found (newest per job and machine); the result is kept for the newest 16 scans, 404 while running or after a failure |
| GET, POST | `…/repositories/{id}/snapshots`, `/browse`, `/download`, `/restore[?confirm=true]` | as the job routes | D | every owner's versions; restore targets and confirmation as a job's; `restore` is the task `backup.restore` |
| POST | `…/repositories/{id}/adopt/plan` | `AdoptRequest` → `AdoptPlan` | D | `AdoptRequest::snapshot` names the definition's version from the scan (required: exactly that definition, never another NAS' job of the same name; 404 when it is not that job's definition); the version list and that one definition are read within 100 s (502 `backend_unavailable` past it), under the proxy's 120 s; no side effects: sources mapped (shares by name, folders through `paths`: whole path components, the longest `from` wins, `to` empty leaves the folder out), problems (a missing share is left out, a missing folder or app kept with its problem, a missing stop stack listed last as an app source with `stack_missing` and dropped), suggested mappings, name taken, whether the old NAS wrote in the last two days; `continue_history` with `rename` is refused (the versions carry the job's name) |
| POST | `…/repositories/{id}/adopt` | `AdoptRequest` → 201 `BackupJobCreated` | D | stages the job (`backup` + `scheduler`, applied with `/api/v1/config/apply`) with the definition's schedule, the repository's secrets and a unique re-attach id (`BackupJob::adoption`, kept by every change, ignored in requests); `BackupStatus::adopted` set once applied; with `continue_history` the job takes the old machine tag; 409 `backup_definition_newer`, 409 `already_exists`; audited |
| POST | `/api/v1/backup/restic/jobs/{name}/confirm` | → 204 | D | clears the wait of a re-attached job (`Adoption::confirmed_ms`; from the job's status alone when the record is gone, so a waiting job is never stuck); audited. The wait and the old machine tag are kept as a pending adoption in `<state>/backup/repositories`, written only after the job is staged and tied to it by the re-attach id; settled when the job carrying that id is applied (then copied into its status and `SnapshotIdentity`); forgotten at the next change of a changeset once no staged or applied job carries the id (the change discarded), after 7 days when never applied, and with the job; a change of the job's destination ends the re-attach (record, identity entries and the status' `adopted` together) |
| POST | `/api/v1/backup/restic/jobs`, `PUT …/jobs/{name}`, `POST …/test` (existing) | + `secrets.cloud_session`, `secrets.from_repository` | A, D | a finished sign-in of the same user gives the rclone configuration (another user's: 404 `cloud_signin_expired`); an added repository its secrets (repository password included: nothing generated) when the destination is the same. A change of a cloud-drive job's folder keeps its stored rclone configuration while the remote (section) name stays |

Changed documents (all additive; documents written before B3 read the same):

- `DestinationSecrets` + `cloud_session`, `from_repository` (handles, not secrets).
- `BackupJob` + `definition: DefinitionPolicy { store (default on), include_secrets (default off) }`, `adoption` (the re-attach id, package D; never written into a definition).
- `AdoptRequest` + `snapshot` (the definition's version, required).
- `BackupDefaults` + `space: SpaceSettings { check_before_run (on), min_free_bytes (1 GB), low_free_pct (10) }`; `JobOverrides` + `check_space`, `min_free_bytes`, `low_free_pct`.
- `BackupStatus` + `space` (latest sample), `definition: DefinitionState` (last written: time, hash, version), `adopted: Adoption`.
- `BackupJobView` + `cloud_provider` (from the sealed configuration's `type`).
- rynasd's `SnapshotIdentity` + `machines` (job → the old NAS' machine tag of a job re-attached with `continue_history`; the job's scope and its new versions use it).
- Worker protocol: op `space`, event `space` (package B). The definitions use the existing `Backup`, `Snapshots`, `Dump`, `Forget`.
- Error codes: `cloud_signin_busy`, `cloud_signin_expired`, `cloud_redirect_invalid`, `cloud_signin_denied`, `backup_destination_full`, `backup_adopt_unconfirmed`, `backup_definition_newer`, `backup_repository_locked` (with `err.*` in the four languages). Missing rclone is the existing `tool_missing`.
- Notification events (package B): `backup.destination_low`, `backup.destination_full`; (package D) `backup.adopt_waiting` (a scheduled run skipped because the job is not confirmed, once).

Run sequence additions (`run_job`, hooks wired): `Init` → **free-space check**
(`space::before_run`: measure, record the sample, refuse below the need, warn below the low
mark) → B2 apps … backup … maintenance → **definition** (`definition::after_run`, only after
a successful run, a failure is a warning). `spawn_run` refuses an unconfirmed re-attached job
next to restore-only.

### The cloud sign-in

The sequence (package A, research in the local notes):

1. `POST /cloud/signin`: rynasd starts `rclone authorize <type> [client_id client_secret]
   --auth-no-open-browser` (an unprivileged sandboxed unit, its own temporary folder; the
   drive's options — Google Drive's `drive.file` scope with `limited_access` — passed as
   rclone's base64 options). rclone prints its local link
   `http://127.0.0.1:53682/auth?state=<state>`; rynasd requests it on the NAS' loopback
   without following the redirect and gives the browser the provider's address (the `302
   Location`) as `open_link`. rynasd keeps `state`.
2. The user signs in and allows in a new tab. The provider sends that tab to
   `http://127.0.0.1:53682/?code=…&state=…` (`localhost` for some): on the user's computer or
   phone nothing listens, the tab shows "unable to connect". The interface says so before,
   and asks to copy that address.
3. `POST …/redirect`: the pasted address is checked (scheme http or none, host `127.0.0.1` or
   `localhost`, port 53682, the session's `state` (pCloud sends none), a `code`, or the
   provider's `error`), then its query is sent unchanged to `http://127.0.0.1:53682/` **on the
   NAS**, where rclone waits: rclone checks the state, exchanges the code (PKCE where the
   backend uses it) and prints the token.
4. rynasd writes the section (`type`, scope, own client) into a temporary configuration and
   runs `rclone config update <remote> --non-interactive`, then `--continue --state …` with
   each answer in `RCLONE_RESULT` (never on a command line: secrets and options reach rclone
   through stdin, see `restic_backup/cloud.rs`), answering rclone's questions itself
   (`config_is_local` false, `config_token` the token, Drive's shared client and shared-drive
   questions, OneDrive's `config_type` and a single drive); a question it cannot answer
   (OneDrive's drive among several) becomes `choose`. When rclone has no more questions, `rclone about`
   reads the space and the sign-in is `done` with the section's name (`rynas-<type>-<8 hex of the id's SHA-256>`: the id itself never shows).
5. A job (or an added repository) names the sign-in in `secrets.cloud_session`: rynasd seals
   the section as `rclone_config`, the destination is `Rclone { remote: "<name>:<folder>" }`.
   The worker goes on through `rclone serve restic` and re-seals refreshed tokens as before.
   Signing in again for a job whose token was revoked: the same flow, then `PUT` the job with
   the new `cloud_session`.

Testing never uses a real account: a fake OAuth provider in the tests (an authorization and
a token endpoint on the loopback, given to rclone as the backend's `auth_url` / `token_url`),
and rclone's own `local` / `memory` backends for the backups.

### The job definition in the repository

- **Format** `JobDefinition` (`DEFINITION_FORMAT` 1): the job without `sealed` (sources with
  apps, retention, maintenance, excludes, stop stacks, bandwidth, overrides, definition
  policy), its schedule, enabled, notification policy, the writer's host name, machine tag
  and rynas version, the volumes (mount point, filesystem UUID, label) and the shares (name,
  path) its paths are on. **No secret** unless `include_secrets` (then the destination's
  secrets, never the repository password).
- **Where**: the file `/rynas-definition/<job>/job.json` of an ordinary version tagged
  `rynas`, `rynas-definition`, `rynas-definition:<job>` and the machine tag, written by the
  worker's `Backup` from a 0600 staging file. Encrypted and deduplicated as all restic data;
  plain restic lists it (`restic snapshots --tag rynas-definition`) and reads it (`restic dump
  <id> /rynas-definition/<job>/job.json`). It never carries the job's tag, so the job's
  retention, lists, `latest`, parents, app versions and change lists never see it.
- **Plain `restic forget` on the same repository** (checked 2026-12-14 with restic 0.20.0
  on a repository written by rynas, `--dry-run`): restic's default grouping (`host,paths`)
  puts the definition in a group of its own (path `/rynas-definition/<job>`), so
  `--keep-last N`, `--keep-daily 7 --keep-weekly 4`, `--keep-within 1d`, `--tag rynas` and
  `--tag rynas-job:<job>` (what rynas runs itself) all keep the newest definition;
  `--group-by host,tags` too. **`--group-by host`** (alone, or with `--tag rynas`) mixes it
  with the job's versions and removes it as soon as N newer versions exist. Advice for people
  pruning by hand: filter with `--tag rynas-job:<job>`, or keep the default grouping. A
  definition removed this way is written again at the job's next successful run: each run
  lists the versions of its definition's tag (cheap next to the run) and writes it again
  when the last one written is gone, even if the job did not change; a repository the run
  had to create (`Init` created it) forgets the stored hash too.
- **When**: after each successful run, when the hash (SHA-256 of the JSON without
  `written_ms`) differs from the last one written (`BackupStatus::definition`) or that one
  is no longer in the repository; then the
  newest `DEFINITION_KEEP` (5) per job and NAS are kept (`Forget` in scope
  `rynas-definition:<job>`).
- **Re-attach**: add the repository (destination, credentials, password; a local disk is
  found by `discover`) → `scan` (a task) lists the jobs found → pick one (its definition's
  version goes with every request) → `adopt/plan` with the path
  mappings the plan suggests → `adopt`: the job is staged with the definition's schedule,
  `adopted` set, runs refused until `confirm` (the interface shows the job as "waiting for
  confirmation" with what changed); browse and restore work at once. The NAS' own
  configuration is a separate step (B2's settings restore from the job's configuration
  version).

### Existing repositories

Any restic repository (made by rynas, by another NAS, by restic on a PC) is added with its
destination and password and can be browsed and restored from at once, every owner's
versions grouped by host and paths. Optionally a **new job** takes it as its destination
(`secrets.from_repository`, its own new history next to the others) or, when a definition is
there, a found job is **re-attached** as above. rynas writes into an added repository only
once a job uses it.

### Destination free space

| Destination | How | Trend |
|---|---|---|
| local folder | `statvfs` | free and repository |
| SFTP | `statvfs@openssh.com` (`sftp` batch `df` through the worker's `ssh` wrapper, key and pinned host key) | free and repository; unknown on servers without the extension |
| REST server | none (rest-server has no space call) | repository only |
| S3-like, B2 | none (no free space) | repository only |
| rclone / cloud drive | `rclone about --json` (`total`, `free`) | free and repository; unknown for backends without `about` |

The need of the next run is the larger of `min_free_bytes` and twice the median packed bytes
added by the last 10 successful runs. Unknown space never refuses a run.

Decisions taken with the contracts:

- **Cloud sign-in = rclone `authorize` on the NAS + the redirect address pasted back.** It
  needs no registration, no hosted relay and no route from the browser to the NAS' redirect,
  so it works the same by IP, LAN name, VPN, and from a phone; rclone's own clients (or the
  user's) are used, the token never passes through the browser. The config state machine
  (`--non-interactive`) is used for the questions after the token. Rejected: a redirect page
  served by rynas (each provider would need rynas' own client with every NAS' address as
  redirect: refused for IPs, private names and plain http), a public relay (a service to run),
  device-code flows (two providers only, with rynas' own registered apps and restricted
  scopes), and the user pasting rclone configurations (kept as "Other rclone remote").
- **The worker keeps `rclone serve restic`** for cloud drives: the OpenDAL drive services in
  rustic's backend keep a rotated refresh token in memory only, need a client id of rynas'
  own, and lack some drives.
- **Google Drive defaults to limited access** (`drive.file`: only what rynas creates);
  adding a repository another program made asks for the whole drive.
- **One sign-in at a time** per NAS (rclone's port is fixed), 15 minutes.
- **The definition is a version, not a repository file**: restic keeps opening, checking and
  pruning the repository; no change of format; the repository key encrypts it.
- **Re-attach continues the old history by default** (`continue_history`: the old machine
  tag for this job), with a warning when the old NAS wrote in the last two days; the other
  choice writes a new history next to it.
- **A re-attached job waits for a confirmation** (runs refused, not disabled in the
  scheduler: confirming changes no configuration and needs no apply).
- **Added repositories are state, not configuration** (`<state>/backup/repositories`): browsing
  an old backup should not need an apply, and a configuration restore should not bring back
  credentials to repositories of another NAS.
- **Free space refuses a run only when the destination says** and is below the need, and only
  after the room that can be made (`space::make_room`): the retention the last good run left
  due, then the space of what no version uses, then a second measurement. The retention
  before a run (`Retain` with `before_run`) removes a version only when the retention after
  the run would remove it too, once after each good run, never after a failed one: a job that
  is refused or fails for weeks keeps its history. `WorkerOp::Reclaim` is a prune that
  repacks nothing (a repack writes before it deletes) and does not start without room to
  write the index twice; the packs are only marked and go with a prune 23 hours later at the
  earliest, so the refusal says how much is on its way.
- **The retention is on hold while the newest version misses files** that could not be read
  (`BackupStatus::retention_hold`: since when, how many, the first one, the versions kept
  past the rules): the older versions may be the only ones with those files. The first run
  that reads everything releases it; a run that fails or is cancelled does not. A file left
  out of the job counts as read. Prune and checks go on. The job shows the hold, and the
  warnings, refusals and notifications of a destination that fills name it.

Decisions taken by Marco (2026-12-14), all as recommended:

1. **Which rclone** (decided: upstream rclone in rynas' apt repository). Debian 13 ships 1.60.1 (2022); providers change their APIs, and newer
   rclone fixes them. Recommendation: keep `Suggests: rclone` from Debian and add upstream
   rclone to rynas' own apt repository, so a NAS gets a current one with its updates.
   Integration (2026-12-14): `rclone` moved from `Suggests` to `Recommends` of the rynas
   package. A cloud drive "created without a PC" must not need a shell to install rclone
   first (the sign-in answers 503 `tool_missing` without it); with rynas' apt repository
   apt picks upstream's by version, without it Debian's 1.60.1 (≥ `RCLONE_MIN_VERSION`).
2. **Space below the need** (decided: refuse, with the per-job override). Recommendation: refuse (a run that fills the
   destination half-way leaves partial packs and may break the next prune), with the per-job
   override to turn the check off.
3. **`include_secrets`** (decided: kept, off by default, under Advanced). It helps only when the same repository is reached another
   way (a USB copy of a cloud repository, B4). Recommendation: keep the option, off by default,
   hidden under "Advanced".

## B6 (part 1) API

Recovery kit and repository keys of NAS jobs (types in `crates/rynas-api-types/src/backup.rs`,
section "B6 (part 1)"; rynasd `restic_backup/keys.rs`, the restic location in
`rynas_backup::recovery`, UI `pages/backup/restic_keys.rs`). Every route is
administrator-only (rynas-web `admin_read` prefix `/api/v1/backup/`), forwarded by rynas-web's
proxy; rynasd paths drop `/api`. What shows a password needs a **recent sign-in**: rynas-web's
`forward_fresh` adds the fresh header when the session signed in (or re-authenticated with
`POST /api/v1/auth/reauth`) within `REAUTH_WINDOW_S`, otherwise 403 `reauth_required` and the
interface asks for the password (and TOTP code) again. Every call is audited.

| Method | Path | Body → answer | Notes |
|---|---|---|---|
| POST | `/api/v1/backup/restic/jobs/{name}/recovery-kit` | `RecoveryKitRequest` (optional) → `JobRecoveryKit` | recent sign-in. The job's name, the NAS, the destination, restic's `-r` value (`/path`, `rest:…/`, `sftp://user@host:port//path`, `s3:host/bucket/prefix`, `b2:bucket:prefix`, `rclone:remote:path`; never a secret in it), the destination's variables (`RESTIC_REST_USERNAME`/`_PASSWORD`, `AWS_*`, `B2_ACCOUNT_*`, `RCLONE_CONFIG`) and options, rynas' own repository password, the job's tag `rynas-job:<job>`. The destination's secrets (and the SFTP key / rclone configuration as files) only with `include_destination_secrets`; else the variables are named with no value and a note says what to set up. `BackupStatus::recovery.kit_ms` is set. No repository access, no lock |
| GET | `/api/v1/backup/restic/jobs/{name}/keys` | → `[RepositoryKey]` | worker `list_keys`: id, label (the key file's host), who made it, created; `current` (rynas opens with it for this job), `in_use` (another applied job or added repository on the same repository opens with it: their passwords are tried against each key). A read, as restic's `key list`: no repository lock, so it answers during a long backup |
| POST | `/api/v1/backup/restic/jobs/{name}/keys` | `KeyAddRequest` → 201 `KeyCreated` | recent sign-in; repository lock. A generated password (shown once), the label as the key's host (1–`KEY_LABEL_MAX` characters), the administrator as its user, with the creation time (worker `add_labelled_key`). One per administrator, an offline copy… |
| DELETE | `/api/v1/backup/restic/jobs/{name}/keys/{id}` | → 204 | repository lock. 409 `backup_key_in_use` for a `current` or `in_use` key or the last one; 404 for an unknown id |
| POST | `/api/v1/backup/restic/jobs/{name}/keys/rotate` | → `JobRecoveryKit` | recent sign-in; repository lock. A new password for rynas' own key, crash-safe: (1) the key rynas opens with is noted, (2) a new key is added and (3) opened with the new password (else removed again), (4) one apply (`Config::apply_update`, author the administrator) seals the new password into every applied job on that repository that used the old one, and the added repositories that did, (5) only then the old key is removed (kept, with a warning, when something of this NAS still opens with it). Stopped between two steps, every job still opens the repository; at worst an extra key is listed. The steps run to the end even when the caller goes away; when the apply's outcome is unclear, both keys stay. Staged changes of the `backup` key made before become conflicts (their base changed): discarded and staged again, never applied over the new password. A configuration from before the change, restored (a revision of the history, a `.rynasbak` imported or restored by groups: `Applier::restored`), keeps the current sealed secrets of every job still applied with the same name and repository, so the old password never comes back; a job that is gone or moved to another repository takes the archived secrets. The answer is the new kit (without the destination's secrets); `recovery.password_changed_ms` is set on every job switched, `kit_ms` on this one and cleared on the others |

Changed documents (additive): `BackupStatus` + `recovery: RecoveryState { kit_ms,
password_changed_ms }`. Worker protocol: ops `list_keys { passwords }` → event `keys`,
`add_labelled_key { password, hostname, username }` → `key_added`; the passwords of an
operation are redacted from every line the worker prints. Error code `backup_key_in_use` (with
`err.*` in the four languages).

The interface (job drawer, section "Recovery"): when the kit was last shown (a warning when
never since the password was set), "Include the destination's sign-in details", "Show recovery
kit" (dialog with the password, its QR code, the notes and the commands; "Copy" as text,
"Download page" as a printable HTML page made in the browser), "Change repository password", and the key
list (read when the section opens) with "New key" and "Revoke key". Checked 2026-12-15 with stock
restic 0.18.1 on a repository written by rynas: the kit's password and commands list and
restore the job's versions.

## B6 (part 2) API

Restore you can rely on, for NAS jobs and added repositories (types in
`crates/rynas-api-types/src/backup.rs`, section "B6 (part 2)"; rynasd `restic_backup/files.rs`
and the restore in `restic_backup.rs` (`restore_in`, `merge_at`); worker `src/find.rs`; UI
`pages/backup/restic_restore.rs` and the version browser in `pages/backup/restic.rs`). Every route
is administrator-only (rynas-web `admin_read` prefix `/api/v1/backup/`), forwarded by rynas-web's
proxy; rynasd paths drop `/api`. The permission model is unchanged: restores and downloads are
for administrators, restores write only below a volume, the system volume's folder or a disk
mounted below `/media`.

| Method | Path | Body → answer | Notes |
|---|---|---|---|
| GET | `/api/v1/backup/restic/jobs/{name}/download?snapshot=&path=` (and `…/repositories/{id}/download`) | → the file | **no size limit any more** (was 64 MiB): worker `stream` (no zip) written to its standard output, streamed by rynasd and rynas-web without holding it (the PC backups' `from_worker`), `Content-Length` from the worker's `stream_size` event, a worker that fails midway breaks the body (the browser shows a failed download, never a short file). No `Range`: the worker reads a file from its start, a resumed download starts again |
| GET | `/api/v1/backup/restic/jobs/{name}/zip?snapshot=&path=…&path=…` (and `…/repositories/{id}/zip`) | → `application/zip` | 1–1000 paths (files and folders of one version; the address carries them, the UI refuses past 7000 characters); a stored zip64 made by the worker while it reads (`zipstream.rs`), no size cap, nothing on disk; names inside relative to each path's parent; file name `<item>.zip` for one path, `<job>-files.zip` for several. A client that goes away closes the pipe: the worker's next write fails and it ends. At most 3 downloads at once (429 `rate_limited`) |
| GET | `/api/v1/backup/restic/jobs/{name}/find?q=&max=` (and `…/repositories/{id}/find`) | → `FindResult` | search by name across every version in scope (this NAS' for a job, every owner's for an added repository): `q` 1–`FIND_QUERY_MAX` characters, a glob (`*`, `?`) against the whole name or else a substring, case ignored (`name_matches`); hits = distinct paths sorted, each with the versions holding it (newest first: version id and time, the item's size and modification time there), at most `FIND_MAX` (500) paths, a 90 s time limit between two versions; `truncated` when cut, `versions_searched` / `versions_total`. Worker `find`: each tree read once and its matches kept by tree id (a folder unchanged across versions costs nothing the second time); trees with no match only remembered as an id set. Kept in the read cache until the repository changes. `id` (1–64 of `A-Za-z0-9-_`, optional): the page's name for this search, fresh each time; the worker runs in a task of its own whose token is cancelled when the request is dropped (the browser left) or by `find/cancel`, so its unit is stopped at once (not left to its next progress line). Past 200 000 matches kept for reuse, trees are no longer kept (memory bounded for `*`) |
| POST | `/api/v1/backup/restic/find/cancel?id=` | → 204 | Stop of the search box: stops the search the page named `id` (its worker's unit); nothing when it already ended |
| GET | `/api/v1/backup/restic/folders?path=` | → `RestoreFolders` | the restore dialog's folder picker: `path` empty lists the places a restore may write (`restore_roots`); else the sub-folders of `path` (checked like a restore target: below a root, no symbolic link in it), never a symlink, nor names starting with `.`, `#` or `@`; at most `RESTORE_FOLDERS_MAX`; `parent` for "Up" |
| POST | `/api/v1/backup/restic/jobs/{name}/restore[?confirm=true]` (and `…/repositories/{id}/restore`) | `RestoreRequest` → 202 task `backup.restore` | two new fields, both defaulting to the behaviour before B6: `conflict` (`overwrite` · `skip` · `keep_both`) and `keep_paths` (`true`: below the folder with the snapshot's whole path; `false`: each item directly inside the folder with its own name, as the interface sends; items with the same name from different folders keep their path from the folder they share) |

The restore (task `backup.restore`): the version is resolved once; into a folder (made from its
root down with `mkdirat`, never through a symlink; each new folder made like a share user's
folder in the file manager: the owner, group and mode of the folder it is made in, set-group-id
kept, and that folder's default ACL, which the kernel gives it; never 0700 root, so restored data
in a new folder stays reachable over SMB) every item is restored by the worker into one
fresh staging folder inside it (same filesystem, so the move is a rename), to the original place
each path into a staging folder inside or next to it. Every restore goes through a staging
folder (the request's `keep_paths` + `overwrite` too, which before wrote straight into the
folder). The staging folder lies where share users may write, so its name proves nothing (a
user may rename it and put a symlink or a folder of their own in its place at any moment): it is
used only through descriptors. rynasd makes it with `mkdirat` (mode 0700) in a folder opened from
the volume down without following a symlink, opens it with `O_NOFOLLOW` and checks it is its
own, keeps that descriptor for the move and empties it through it (its name is then removed,
which only ever removes an empty folder); the worker opens the path it gets with `O_NOFOLLOW`,
refuses anything but a folder of its own user with mode 0700, and writes below
`/proc/self/fd/N`, the very folder it checked wherever it is renamed to. Only root can enter
it, so nothing can be planted inside. On FAT, exFAT, NTFS and FUSE disks below `/media` (every
entry shows the mount's owner and mask) only "a folder, not a symlink" is checked and new
folders keep what the mount gives them: whoever may write such a disk owns all of it, and the
worker's unit only gets the staging folder writable. Then the staged tree is moved in place
relative to folder descriptors opened from the volume down without following a symlink
(`openat(O_NOFOLLOW)`, `renameat`, `renameat2(RENAME_NOREPLACE)` for new names, `mkdirat`,
`unlinkat`), so a folder swapped for a symlink while it runs leads nowhere. Folders always merge;
for each file already there the choice applies: **overwrite** (replaced; a folder in the way is
left and reported), **skip** (left; counted as skipped), **keep both** (the restored one gets
`name (restored YYYY-MM-DD).ext`, then ` 2`, ` 3`… inside the brackets, `restored_name`, the
date in the NAS' time zone; a file with the same size and modification time is left and counted
as skipped). Owner, mode, times and extended attributes (ACLs among them) come from the worker's
restore (rustic, with the ownership capabilities of the restore unit) and travel with the rename;
across filesystems (a nested subvolume) files are copied with their owner, mode, time and
extended attributes, and a merged or copied folder gets its own owner, mode, attributes and
times back after its contents (only when overwriting: skip and keep both leave a folder that was
there as it was). An entry that fails is noted and the rest goes on: the log lists the first 50
errors, ends with `summary: N restored, N skipped, N renamed, N errors`, the task ends
**partial** when anything failed, and the summary is audited. A failed or cancelled worker leaves
what was there untouched (the staging folder is removed).

Changed documents (additive): `RestoreRequest` + `conflict`, `keep_paths`. Worker protocol: op
`find { pattern, max, time_limit_s, scope }` → event `found { result }`.

The interface (versions drawer of a job or added repository): a search box above the versions
("Search by name in every version"; results with their path and up to six newest versions as
buttons, a click opens that version at the hit's folder, or at the folder itself for a folder;
the results stay while browsing; Stop, or a newer search, stops the search on the NAS through
`find/cancel`); in the browser, checkboxes, a download link per file (streamed,
any size) and "Download this folder (zip)" / "Download N selected (zip)"; "Restore…" opens the
dialog: Original place / Another folder (folder picker: Volumes and disks, Up, a click opens and
chooses a folder; the path stays editable and a missing folder is made), "If an item is already
there": Keep both (default) / Skip / Overwrite (to the original place, Overwrite asks for the
confirmation checkbox and turns the button red); once started the dialog shows the task with its
progress, live log, the summary line and Stop. Out of this part: file history in the file
manager, the monthly restore test (part 3).

## B6 (part 3) API

File history in the file manager, diff between two versions, the monthly restore test (types in
`crates/rynas-api-types/src/backup.rs`, section "B6 (part 3)"; rynasd
`restic_backup/history.rs`, `restic_backup/restore_test.rs`, the file manager's routes in
`files.rs` (`versions_route`) and the snapshot side in `snapshots.rs` (`file_versions`,
`open_in_snapshot`, `restore_for_files`); worker `src/history.rs`; text diff
`rynas-backup/src/textdiff.rs`; UI `files-app/js/versions.js`, `pages/backup/restic_verify.rs`).

**File history** routes are the file manager's (`/api/v1/files/versions…`, forwarded by
rynas-web with the session's user like every file route), so **any user** may use them, not
only administrators. Who may see what is decided before any version is read: the item must be a
file or folder inside a shared folder (not the share itself, `/@apps`, `/@backups`, an archive's
inside, a remote connection), the file manager's `stat` **run as the user** (their own worker,
the kernel's permissions) must find it readable, and every component from the share's root down
is checked with `lstat` as root: an item reached through a symbolic link is refused (the versions
are looked up by its literal path). A restore also needs the user's write access to the folder
it lies in, and for Overwrite to the item itself (`stat` as the user again).

| Method | Path | Body → answer | Notes |
|---|---|---|---|
| GET | `/api/v1/files/versions?path=` | → `FileVersions` | every version of the item, newest first: from each **applied NAS job whose folder sources cover it** (a share or a folder; never the configuration, an app or a USB source) worker `history` on this NAS' versions (read cache until the repository changes), and from the **btrfs snapshots** of the snapshot jobs of its shared folder (each reached name by name without following a link, `browse::resolve`). Each: `source` (`backup` · `snapshot`), `job`, `version` (snapshot id or snapshot name), `time_ms`, `dir`, `size`, `mtime_ms`, `changed` (differs from the next older version of the same job: content fingerprint for backups, size + time to the ns for snapshots), `same_as_current` (size and second equal the item now). `jobs` (what covers it), `problems` (a repository that cannot be read: the others still list), `backup_path` (the item's NAS path, **administrators only**: the "Open in Backup" link) |
| GET | `/api/v1/files/versions/download?path=&source=&job=&version=` | → the file / a zip | a backup's file streamed (no cap), a backup's folder as a zip (`stream_in`, at most 3 at once); a snapshot's file read through the descriptor reached without links. The version must be one the history lists for this path |
| GET | `/api/v1/files/versions/diff?path=&a=&b=` | → `FileDiff` | `a`/`b`: `current` · `backup:<job>:<version>` · `snapshot:<name>` (`VersionRef::parse`: no `/`, `..` or control characters in names). Each side read up to `DIFF_MAX_BYTES` (1 MiB) + 1: a larger side → `too_large` with both sizes, nothing compared. Backup sides dumped by the worker into a private 0700 folder of rynasd (`<state>/backup/dl/diff-…`, removed after, and emptied at every start). Equal → `same`; not UTF-8 or with a NUL → `binary` with sizes and SHA-256; else `unified` (3 lines of context, Myers bounded at 4000 edits; beyond that whole blocks and `approximate`) |
| POST | `/api/v1/files/versions/restore` | `VersionRestoreRequest {path, source, job, version, mode, confirm}` → 202 `TaskStarted` | `next_to` (default): a copy next to the item, named with the version's date: `name (restored YYYY-MM-DD).ext` for a backup (`restore_in` with `keep_both` into the item's folder), `name (restored YYYY-MM-DD HHMM)` for a snapshot (`rynas_btrfs::restore` `Copy`, the snapshot's time). `overwrite`: needs `confirm: true` (else 409 `confirmation_required`): a backup restores to the original place with `overwrite`; a snapshot puts the version in place and keeps the current one aside (`Replace`). Tasks `backup.restore` / `snapshot.restore` owned by the user; audited. The folder holding the item's share counts as a restore root for this restore (`FromFiles`), so a share of a generic system outside the volumes restores too |
| GET | `/api/v1/files/versions/task?id=` | → `TaskInfo` | the user's own restore tasks only (404 otherwise) |

The interface: the item menu and the details panel of the file manager have **Versions** (right
click → Versions → Download / Restore a copy: three clicks). The panel lists every version with
date, source, size, modification time and a changed / unchanged / same as now marker; actions
Download, Restore a copy, Replace (confirmation), and for administrators Open in Backup
(`/backup?job=&snapshot=&path=` opens the job's versions drawer at that version's folder). Two
checkboxes (or one: against the file now) and Compare open the diff: unified lines coloured,
wrapped (no horizontal scroll at 390 px), or "the files differ" with sizes and hashes.

**Monthly restore test** (per NAS job, `BackupJob::restore_test: RestoreTestSettings { enabled
(default on), files (20, 1–200), max_mib (200, 1–4096) }`). Never a run of its own: it runs
**right after a regular run that succeeded** when `restore_test_due` (never tested, last test
failed to run, or 30 days since), inside that run, so under its scheduler gate lease and volume
claims, while the disks are awake anyway (nothing periodic). Worker `sample` picks up to `files`
random regular files (reservoir, never below `#snapshot`, `#recycle`, `@eaDir`, `.snapshots`,
`.rynas-backup`, `.rynas-restore-*`; each at most `max / ceil(files/4)`, total within
`max_mib`) from the versions the run wrote for folder sources; worker `restore` writes them into
`<state>/backup/dl/.rynas-restore-test-<job>-<ms>` (0700 root, removed after; the configuration,
apps and USB sources are never sampled). Each is compared byte for byte (1 MiB at a time) with
the **read-only btrfs snapshot the run read** (still there: the run deletes it after the test);
a source backed up live is compared only when size and modification time still match, else
**skipped**. "Test now" (`POST /api/v1/backup/restic/jobs/{name}/restore-test` → 202 task
`backup.restore-test`, administrators, the repository reserved like a manual check) tests the latest
version of each folder source against the live files the same way. The result goes to
`BackupStatus::restore_test: RestoreTestResult { ms, manual, versions, checked, mismatched,
skipped, bytes, mismatches (≤ 50 "path: why"), skipped_paths, against_snapshot, error }`; a
mismatch raises the notification `backup.restore_test_failed` (Backup, error) with the paths. The
job card shows the last test in a line, the drawer a "Restore test" section (figures, what it
compared with, the differing and skipped paths, Test now), the editor its three fields.

Changed documents (additive): `BackupJob` + `restore_test`, `BackupStatus` + `restore_test`.
Worker protocol: op `history { path, scope }` → event `history { list: [PathVersion] }`; op
`sample { snapshots, n, max_bytes, scope }` → event `sampled { files: [SampledFile] }`.

Status (2026-12-15): B6 complete (parts 1–3).

## USB drive as a source (issue #114)

A removable drive (USB stick, disk, memory card) is the source of a normal job: every run is a
version in the job's restic repository, with the job's retention, alerts, verification and
restore. Only administrators configure it (all of `/api/v1/backup/` needs an administrator).

**Binding.** `BackupSource::Removable(RemovableBinding)` is the job's only source:
`fs_uuid` (required; the filesystem UUID, compared case-insensitively), `drive_serial` (optional:
a clone with the same UUID and another serial is skipped), `label`/`drive_title`/`fs_type`/
`size_bytes` (shown), `folder` (relative, empty = the whole drive), `run_on_plug` (default on),
`read_only` (default on), `eject` (`on_success` default, `never`), `signals` (default on). The
versions record the drive as `/removable/<uuid>[/<folder>]` whatever its mount point, so the
history stays one across ports and mount names; such versions are restored into a folder only
(`target: original` is refused with 400). Older documents read the same (all fields additive).
Shared helpers (validation, locating a drive, plug plan, per-drive session) are in
`rynas-backup/src/removable.rs`, the controller in `rynasd/src/restic_backup/removable.rs`: the
reverse direction (B4) can reuse both.

**Trigger.** Event driven: the removable watcher (`RemovableSvc::process`, uevents) tells the
controller which drives arrived and went. A drive that arrived and is mounted (auto-mount) starts
every enabled job bound to it with `run_on_plug`; drives present when rynasd starts start
nothing. A plug-in while the job runs is ignored (outcome `ignored`, notification); runs of
several drives wait their turn (one drive read at a time); "Back up now" works while it is
plugged. The job's schedule is `manual` (the editor shows "When plugged in").

**Run.** Before the repository is touched: the drive is held (manual unmount/eject/lock answer
409 while it is read), each mounted volume is remounted read-only (`mount -o remount,ro`, in a transient
unit in the host's mount namespace as the mounts are), then checked on the kernel's mount table
(the filesystem's `ro`): a volume that is not read-only fails the run before anything is read
("… could not be made read-only: …; backup not started", outcome `failed`, the drive released,
never ejected), one that is says so in the run's log (issue #114), start signal + `backup.usb_started`. After the backup
step (before prune/check, which do not read the drive) the drive is released: the session of the
drive ends when all its runs ended. Success → safe removal (unmount + power off, the same path as
Removable drives) → outcome `ejected`, success signal, `backup.usb_done`; the eject failing (in
use) → made writable again, `not_ejected`, failure signal, `backup.usb_not_ejected`. Failure → the
drive stays mounted and writable again, `failed`, failure signal, `backup.usb_failed`; never "safe
to remove". Unplugged during the run → the run is cancelled, the job's last error says
"interrupted", outcome `interrupted`, `backup.usb_interrupted`; no retry until the next plug-in;
the partial packs go at the next prune. `eject: never` → `done`, `backup.usb_done_mounted`.

**Change detection.** FAT, exFAT, NTFS (also via FUSE), HFS+, ISO 9660 and UDF have no stable
ctime: the worker gets `WorkerSource.ignore_ctime` and passes `ParentOptions::ignore_ctime` to
the backup, so a remount does not read everything again (size + mtime decide). The inode check
stays as rustic does it (in rustic_core 0.13 `ignore_inode: false` already skips it).
Test: `rynas-backup-worker/tests/e2e.rs` `removable_source_is_not_read_again_after_a_remount`.

**Signals.** `rynas_module::DeviceFeedback` (`Started`, `Done`, `Failed`): Synology one short
beep / one long / three short (synohwd); QNAP short / long / three short (the buzzer).
Notifications are always sent; `signals: false` silences the buzzer only. The QNAP front copy
button and USB LED are not wired (a separate change: the button's event comes from another
input device and the LED needs its own state machine).

**State.** `<state>/backup/<job>.drive.json` (`DriveRunState`: `last_seen_ms`, `last_outcome`,
`last_outcome_ms`, `note`), written only at a plug-in and at an outcome. The job list returns
`drive: DriveView` (`plugged`, `mount_point`, `device` + the state).

API (administrators):

- `GET /api/v1/backup/restic/removable` → `RemovableSources { volumes: [RemovableCandidate {
  drive, volume, drive_title, serial, label, fs_type, size_bytes, fs_uuid, mount_point, luks,
  jobs }], signals_available }`.
- `GET /api/v1/backup/restic/removable/{volume}/folders?path=` → `DriveFolders { path, folders,
  truncated }` (relative to the volume, never through a symlink, system folders and hidden ones
  left out, at most 500).
- Jobs: the usual `POST/PUT /api/v1/backup/restic/jobs…` with `sources: [{kind: "removable",
  fs_uuid, …}]`; `normalize_job` refuses another source beside it, a folder with `..` or an
  absolute one, an empty UUID.

## Browsing backups (File and SMB)

Decisions (maintainer, 2026-12-16, after the feedback on issue #114): the versions of the NAS
backups must be as easy to browse as the folders of versions people used to open over SMB. Two
ways in, both read-only: **"Backups" in File** for everyone (each user sees what they could
read), and an **SMB share "Backup versions"** for administrators.

Where things live: layout and permission checks `crates/rynas-api-types/src/backup_browse.rs`
(pure, tested); rynasd `restic_backup/browse.rs` (jobs, versions, folders, files, restores read
as root), `files/backups.rs` (the file manager's routes and who sees what),
`restic_backup/versions_share.rs` (the share's settings and its mount); the Samba section
`rynas-backup/src/versions_share.rs`; the mount `rynas-backup-worker/src/mount.rs`; UI
`files-app/js/nasbackups.js`, `pages/backup/versions_share.rs`.

**Layout** (both ways in): `<job>/<version>/<source>/<original path…>`. A version is one run of
the job (its snapshots grouped by the run tag `rynas-run:<ms>`), named by the minute it started in
the NAS' time zone: `YYYY-MM-DD HH.MM`, ` (2)` for another run of the same minute; `latest` is the
newest. With more than 40 versions the file manager groups them by month (`YYYY-MM/`). A source
is a shared folder by its name (an encrypted one as `name (encrypted)`), a USB drive's folder by
the drive's label, an app as `<stack> (app)`, a folder by its last component; a source nested in
another (a subvolume inside a share) appears where it lies, read from its own snapshot (the one
with the longest recorded path). Only this NAS' versions are shown.

**Speed.** A click reads one folder: worker `ls` of that folder of that snapshot, kept in
rynasd's read cache per repository (`ls:<snapshot>:<path>`, `snapshots:…`) until a task changes
the repository (`repo_changed`: a run, a prune, a forget, a key change) — the next visit after a
run or a prune reads again. Nothing walks a whole version.

### File: "Backups" (`/@versions`)

The sidebar shows **Backups** (read only) when the user is shown at least one job. Routes are the
file manager's (`/api/v1/files/…`, forwarded by rynas-web with the session's user):

| Method | Path | Answer | Notes |
|---|---|---|---|
| GET | `/api/v1/files/backups/info` | `{jobs, path}` | how many jobs the user is shown (the sidebar entry) |
| GET | `/api/v1/files/list?path=/@versions/…` | the usual listing + `read_only: true`, `writable: false`, `nas_backups {level, job, version, time_ms, snapshot, live}` | `level`: `root` · `job` · `month` · `version` · `inside`; a job's entry has `label` (a USB drive's name); `live`: the same folder's path in the user's shared folders now (Versions and Compare) |
| GET | `stat`, `view`, `text`, `download` with a `/@versions/…` path | as for any file | `view` streams with a type from the name (images, PDF, audio, video, plain text; anything else downloads), `Content-Security-Policy: sandbox`; `text` reads the first 512 KiB; `download`: one file as itself, else a zip (a folder in it: **administrators only**) |
| POST | `/api/v1/files/backups/restore` | `FileBackupRestore {paths, dest, conflict}` → 202 `TaskStarted` | items of one folder of one version into `dest`, a folder of a shared folder the user may write (`stat` as the user, no link on the way); `conflict`: `skip` · `overwrite` · `keep_both` (default); each item directly inside `dest` with its own name. Task `backup.restore` owned by the user (followed with `versions/task`), audited |

Every other route on a `/@versions` path (write, rename, delete, upload, search, checksum, a
transfer job from or to it) is refused (`read_only`).

**Who sees what.** Administrators: every job and everything in it. Another user:

- a job, when they can read now one of its shared folders (the file manager's `stat` run as
  them);
- an item, when they could read it both now and when it was saved: the nearest folder on its
  way that is still on the NAS (reached without a symbolic link) is checked as the user (`stat`
  as them); and every folder from the shared folder down to the item, the item included, by the
  owner, group, mode and POSIX access ACL **recorded in the backup** (folders on the way need
  search, the item read, a folder read and search: the kernel's rules, `backup_browse::may`), so
  a file private when it was saved stays private even if it is open now. Folders with nothing
  recorded (those above a source) pass only where the live check covered them. Items without
  recorded permissions are not shown. A folder's entries are shown when the recorded permissions
  let the user read them. A job, version or item the user may not see answers 404, like one that
  does not exist;
- sources outside their shared folders (a folder source, the configuration, an app, a USB drive,
  an encrypted share's storage) are not shown.

**Interface.** Preview (images, text, PDF), Download, **Restore to…** (folder picker of the
user's writable folders, then the conflict choice: skip, overwrite, keep both; users who are not
administrators restore files, not folders — a folder restored as root would be merged into
folders of others and bring back entries recorded as private — and overwrite only a file they
may write now, never a folder or a link), **Versions** and
**Compare** (the file history panel of the same item in the shared folder, when it is still
there). The place works at 390 px like the rest of the file manager.

### SMB: the share "Backup versions"

**Research.** Three ways were weighed: (1) a FUSE file system of the repositories (what restic's
and rustic's `mount` do: a tree of snapshots read on demand); (2) restoring versions into a
folder (copies the data, needs space, goes stale); (3) a Samba VFS module (C, tied to Samba's
version). (1) was chosen: the worker already reads the repositories with `rustic_core`, and the
`fuser` crate (pure Rust, no libfuse; the mount syscall as root) serves a read-only tree. Kept
running only while used: Samba's `root preexec` (runs as root before the connection is accepted;
`root preexec close = yes` refuses the connection when it fails) is the trigger, so nothing runs
or reads the disks until someone opens the share — a systemd automount would not do: smbd opens
the share's folder itself and would keep it mounted.

- **Settings** (key `backup`, `versions_share`): `enabled` (default off), `name` (default
  `Backup versions`, translatable in the interface; 1–80 characters, no `[]\/:*?"<>|%;,=+`, not a
  share's name), `access` (users and `@groups`; empty: every administrators' group, `@rynas-admin @sudo`). **Administrators
  only**: per-user filtering inside one mount would need a check on every lookup against recorded
  and live permissions with no way to hide entries per user in Samba's cache; the access list
  takes only administrators and their groups `@rynas-admin` and `@sudo` (checked with the document, wherever it
  comes from; users when saved, and again at every connect and mount start: the mount answers
  only those still administrators), and the interface says so. A shared folder cannot take the
  share's name, nor the share a shared folder's (case ignored).
- **Samba**: `smb.conf` includes `/etc/samba/rynas-backup-versions.conf` (written by the `backup`
  key's apply, smbd reloaded): `path = /run/rynas/backup-versions`, `read only = yes`,
  `guest ok = no`, `valid users = <access>`, `root preexec = rynasctl backup-versions open '%u'`,
  `root preexec close = yes`, `vfs objects = catia`, `ea support = no`,
  `store dos attributes = no`, `nt acl support = no`, `oplocks = no`, `level2 oplocks = no`,
  `strict locking = no` (a FUSE tree that never changes: nothing to lock or store).
- **Mount**: `rynasctl backup-versions open <user>` → `POST /v1/backup/versions-share/open`
  (root only, `SO_PEERCRED`): rynasd checks the share is on and the user an administrator, then
  starts the worker (`WorkerOp::Mount`) in a transient unit **without a mount namespace of its
  own** (so smbd sees the mount: no `ProtectSystem`, `PrivateTmp`, `ReadWritePaths`), with only
  `CAP_SYS_ADMIN` and `CAP_DAC_READ_SEARCH`, seccomp `@system-service @mount`, bound to
  rynasd, with its own runtime folder. Repository passwords go through the worker's stdin like every other operation, never on
  disk or in arguments, and are hidden from its output. The mount is read-only, `nodev,nosuid,noexec`, every file root's and
  `0444`/folders `0555`; the worker answers only the allowed uids and members of the allowed
  groups (`/proc/<pid>/status`), whatever Samba does.
- **Idle**: after 10 minutes without a request the worker says so; rynasd closes the share's
  connections (`smbcontrol smbd close-share`) and stops the unit (SIGINT: the worker unmounts,
  lazily when busy). A client that opens the share again mounts it again. The mount also goes
  when a repository changes (a run, a prune: so it never shows a pack a prune removed), when the
  applied `backup` settings change (jobs, passwords, the share; also a restored revision or an
  import), and with rynasd. A new mount starts only after the last worker ended (a client waits
  up to 40 s, then is refused), and a worker unmounts only the mount it made (same device), so a
  worker still stopping never takes the next one's mount. A mount left by a worker that died is
  removed (`umount -l` in the system's namespace) before the next one.
- **Availability**: needs `/dev/fuse` and Samba; otherwise the option is shown off with the reason.

| Method | Path | Body → answer | Notes |
|---|---|---|---|
| GET | `/api/v1/backup/restic/versions-share` | → `VersionsShareView {settings, available, reason, mounted, administrators}` | administrators |
| PUT | `/api/v1/backup/restic/versions-share` | `VersionsShare` → `VersionsShare` | staged (key `backup`), applied with the other changes; turning it off unmounts now |
| POST | `/v1/backup/versions-share/open?user=` | → 204 | rynasd's socket, root only (`rynasctl`) |

Tests: permissions (`files/backups.rs`, `backup_browse.rs`: a user sees only what they could
read), the listing cache dropped after a run or a prune (`restic_backup.rs`), the mount's
lifecycle with a fake (`restic_backup/versions_share.rs`: started on demand, idle → connections
closed and unmounted, again on the next visit), the FUSE tree with a fake repository
(`rynas-backup-worker/src/mount.rs`), the Samba section (`rynas-backup/src/versions_share.rs`).
