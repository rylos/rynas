# B3 "Destinations and re-attach": work packages

Date: 2026-12-14. Milestone B3 of [`plan.md`](plan.md) (row B3, section "B3 API"). The contracts
and skeleton are in place and compile (stubs answer 501 `not_available`; the run's free-space
check and definition step do nothing; the worker answers `space` with an error until package B
lands). Five agents can work at once: every file has one owner, the few shared files allow only
the appends listed.

## Rules for every package

- Read [`plan.md`](plan.md) ("Principles", "B3 API" with its decisions), [`inventory.md`](inventory.md)
  §2.3–§2.7, and the B1/B2 sections for the conventions (scopes, machine tags, sealed secrets,
  `worker_error`, read timeouts). No commercial product names in code, UI, docs or commits;
  the cloud drives' own names only where the UI lists them as destinations
  (`CloudProviderId::display_name`).
- **Never sign in with a real cloud account.** Tests use a fake OAuth provider on the
  loopback and rclone's `local` / `memory` backends. Real accounts are the maintainer's.
- Code edits with serena (memory `core`; `replace_symbol_body` may drop attributes and doc
  comments: check after); builds only through `rbuild` (foreground, long timeout), never
  `cargo` locally; watch RAM (`free -m`); never `pkill -f` / `pgrep -f`. Do not touch
  `crates/rynas-surveillance*` or the bench port 18620.
- rclone on the build box: `rclone` (Debian 13: 1.60.1) must be installed there for A's and
  B's tests (`ssh root@<build CT> apt-get install -y rclone`, see the build memory); tests
  that need it skip with a message when it is missing, and the report says so.
- **Contracts are frozen**: the B3 types in `crates/rynas-api-types/src/backup.rs` (section
  "B3", and the fields marked "B3" elsewhere in that file) change only by adding a
  `#[serde(default)]` field; tell the other packages in your report. Never rename or remove a
  B3 type, field, route or error code.
- Skeleton stubs say "package X" where the work goes; remove the comment, the
  `#![allow(unused_variables, dead_code, …)]` lines and every `todo!()` when done. No
  reachable `todo!()`/`unimplemented!()`.
- Done = `rbuild cargo test -q -p rynas-api-types -p rynas-backup -p rynasd -p rynas-web -p rynas-ui`,
  `rbuild cargo clippy -q -p <your crates> --tests -- -D warnings`,
  `rbuild cargo clippy -q -p rynas-ui --target wasm32-unknown-unknown -- -D warnings` (UI or
  api-types changes), and for B's worker change the worker's test and clippy with
  `--manifest-path crates/rynas-backup-worker/Cargo.toml`. UI work is tried in headless
  chromium with real clicks (maintainer's rule).

## Shared files: who may append what

| File | Owner | Allowed appends by others |
|---|---|---|
| `crates/rynas-api-types/src/backup.rs` | contracts (frozen) | new `#[serde(default)]` fields only, announced |
| `crates/rynasd/src/restic_backup.rs` | integration | the hooks are there: routes, `merge_secrets` / `test` (A's `cloud::session_config`, D's `repositories::secrets_for`), `job_view` (A's `cloud::provider_of`), `spawn_run` (D's `refuse_if_unconfirmed`), `run_job` (B's `space::before_run`, C's `definition::after_run`), `sweep` (B's `.space.json`), `SnapshotIdentity::machines` (D). **D only** may split `snapshots`, `browse`, `download`, `restore` into an inner function taking the job (or a repository's synthetic job), its secrets and a scope, with the job routes as thin wrappers (no behaviour change; the job tests must pass unchanged). Anything else: say so in the report |
| `crates/rynas-backup-worker/src/main.rs` | B (in B3) | the `Space` arm only; nobody else changes the worker |
| `crates/rynas-backup-worker/tests/e2e.rs` | — | B and C may append tests |
| `crates/rynas-web/src/proxy.rs` | integration | none: the B3 routes are forwarded |
| `crates/rynas-api-types/src/lib.rs` (error codes) | contracts | none: the eight B3 codes exist |
| `crates/rynas-ui/src/i18n.rs`, `crates/rynas-ui/assets/i18n/{it,ru,zh-CN}/core.txt` | E | A–D may add `err.*` and `nev.*` for a new code or notification event (announced); every key in all four languages |
| `crates/rynas-backup/src/lib.rs` | contracts | none: `cloud`, `space`, `definition`, `adopt` are declared |
| `docs/backup/plan.md` | contracts | each package may correct its own rows of "B3 API" |
| `docs/backup/inventory.md` | integration | none (updated after the milestone) |

## Package A — cloud-drive sign-in inside the web interface

Owned files:
- `crates/rynas-backup/src/cloud.rs` — `parse_redirect` (the security check: http or no
  scheme, host `127.0.0.1` or `localhost`, port `RCLONE_REDIRECT_PORT`, `state` equal to the
  session's (blank accepted for pCloud only), a `code`, or `error=` → `Denied`; ≤ 4 KiB; the
  query forwarded byte for byte), `auth_link_state`, `authorize_result`, `parse_step`,
  `auto_answer`, `start_options` (Drive `scope=drive.file` with `limited_access`, else
  `drive`; own client id and secret), `remote_name`, `provider_of_config`.
- `crates/rynasd/src/restic_backup/cloud.rs` — the six routes, `session_config`,
  `provider_of`. Sessions in memory (a static map, `CLOUD_SIGNIN_TTL_S`, swept), one waiting
  sign-in per NAS (409 `cloud_signin_busy`; the same user starting again replaces their own),
  owner checked on every route. rclone runs **unprivileged and sandboxed** (a transient unit
  with `DynamicUser=yes`, `PrivateTmp`, `ProtectSystem=strict`, network allowed, or rynasd's
  existing launch helper for the worker; a plain child in tests and `--dry-system`), with its
  own temporary `--config`, killed on cancel, expiry, failure and rynasd stop. The token and
  client secret never reach a log, the task log or an error (redact as the worker does).
  `rclone authorize` is started with `--auth-no-open-browser`, its stderr read for the link;
  rynasd `GET`s `http://127.0.0.1:53682/auth?state=…` without following redirects and keeps
  the `Location`. After the redirect: `GET http://127.0.0.1:53682/?<query>` on the loopback,
  then the token from stdout, then `rclone config create <remote> <type> … --non-interactive`
  / `--continue --state … --result …` until `State` is empty; `rclone about <remote>: --json`
  for the account's space (best effort). `GET /cloud/providers` runs `rclone version`
  (cached).
- Tests: `crates/rynasd/tests/backup_cloud.rs` (new) with a **fake OAuth provider** (a tiny
  HTTP server on the loopback: `/authorize` answers 302 to the `redirect_uri` with a code and
  the state; `/token` answers a JSON token; it records the PKCE verifier and client id),
  handed to rclone as `auth_url` / `token_url` in the start options (a test-only hook in the
  session start, never reachable from the API). Cases: a full Drive-type sign-in through the
  routes (open link → follow it like a browser to the fake provider → paste the redirect →
  `done`, the configuration holds the fake token); a wrong state, another host, a missing
  code, `error=access_denied`; a second sign-in while one waits (409); expiry; cancel kills
  rclone. Unit tests of every pure function, including pasted addresses with and without
  `http://`, `localhost`, percent-encoded state, pCloud's `hostname`.
- Done when: a job is created against rclone's `local` backend through `cloud_session` with
  the fake provider's configuration and runs; the editor's view shows `cloud_provider`;
  `PUT` with a new `cloud_session` replaces the configuration; no secret in any log (test
  greps the task log and tracing output).

## Package B — destination free space and its trend

Owned files:
- `crates/rynas-backup/src/space.rs` — `read`, `push`, `trend` (least squares over
  `SPACE_TREND_DAYS`, ≥ 3 samples, `days_to_full` only when falling), `next_run_needs`,
  `verdict` (`path`, `remove` done).
- `crates/rynas-backup-worker/src/space.rs` (new, declared in the worker's `main.rs` with the
  `Space` arm): local `statvfs` of the repository folder or its nearest existing parent;
  SFTP `sftp -b -` with `df <root>` through the worker's `ssh` wrapper (`-S`), key and pinned
  `known_hosts`, parsing 1 KiB blocks, unknown when the server lacks the extension; rclone
  `rclone about <remote> --json` with the private `RCLONE_CONFIG` (and its refreshed token
  reported as for a backup); REST, S3, B2: `Unknown`. Never opens the repository.
- `crates/rynasd/src/restic_backup/space.rs` — `get_space`, `measure`, `before_run` (measure
  with the run's spec, sample with the status' `repository_bytes`, `BackupStatus::space`,
  refuse with `backup_destination_full` when `verdict` is `Full` and `check_before_run`,
  warn and notify `backup.destination_low` once per crossing, `backup.destination_full` on a
  refusal; a measurement that fails is a warning, never a refusal).
- Notification events `backup.destination_low`, `backup.destination_full` in rynasd (as B1's
  alerts in `restic_backup/alerts.rs`: B may add its emitters in its own file) and their
  `nev.*` texts (announced to E).
- Tests: unit tests of `trend`, `next_run_needs`, `verdict`; worker e2e (appended): local
  space of a temporary folder, SFTP against the e2e's existing SFTP server when it has one
  (else skipped with a note), rclone `local` backend (`about` works on local); a rynasd test
  that a run against a nearly full destination (a fake `Space` answer) is refused with the
  code and leaves no snapshot, and that unknown space runs.
- Done when: `GET …/space` shows history and trend for a local job on the test instance after
  three runs; the run refuses below the need with a clear message in the task log; the job's
  override turns the check off.

## Package C — the job definition inside the repository

Owned files:
- `crates/rynas-backup/src/definition.rs` — `build`, `hash` (SHA-256 of the canonical JSON
  without `written_ms`), `parse` (size, format, `normalize_job`).
- `crates/rynasd/src/restic_backup/definition.rs` — `after_run` (build the context: the
  job's applied scheduler task, the volumes and shares its paths are on, the machine tag of
  its scope; write `<state>/backup/definition-<job>/job.json` 0600, worker `Backup` of it as
  `/rynas-definition/<job>` with the tags of the plan, `Forget` keeping `DEFINITION_KEEP` in
  scope `rynas-definition:<job>` of this machine; `BackupStatus::definition`; the staging
  folder removed; every failure a warning), `read_all` (worker `Snapshots` in scope
  `rynas-definition` of every owner, newest per job and machine tag, `Dump` of each file
  ≤ `DEFINITION_MAX_BYTES`, at most 32). With `include_secrets`, the unsealed destination
  secrets go into `secrets` (never `repository_password`).
- Tests: unit tests of `build` (no `sealed`, no repository password ever, secrets only when
  opted in), `hash` (stable, ignores `written_ms`), `parse` (newer format, damaged);
  rynasd test with a local repository: two runs with no change write one definition, a
  change writes a second; the job's version list, `latest`, retention preview and change
  list never show definition versions; `read_all` finds it. Worker e2e (appended): plain
  restic semantics — the definition version is an ordinary snapshot that `Snapshots` without
  scope lists and `Dump` reads.
- Done when: on the test instance, a job's repository holds its definition after a run, and
  `restic -r <repo> dump <id> /rynas-definition/<job>/job.json` (restic installed on the
  test box) prints it.

## Package D — existing repositories and re-attach

Owned files:
- `crates/rynas-backup/src/adopt.rs` — `groups`, `map_path`, `Here`, `plan_sources`,
  `suggest`, `mapped_source`.
- `crates/rynasd/src/restic_backup/repositories.rs` — every repository route, `confirm`,
  `secrets_for`, `refuse_if_unconfirmed` (and the scheduled-run skip with
  `backup.adopt_waiting` once), the state file `<state>/backup/repositories` (0600, written
  whole; secrets sealed with the job seal), `discover` (walk ≤ 4 levels of the volumes and
  `/media`, skip `#snapshot`, `#recycle`, `@eaDir`, `.snapshots`, `.rynas-backup`, hidden
  folders; a repository = `config` file + `keys/` + `data/`; on demand only), `adopt`
  (stage the job like `job_create`, enabled as the definition says, `BackupStatus::adopted`,
  `SnapshotIdentity::{machines, jobs}` for `continue_history`, `used_by`), removal of a job's
  `machines` entry with the job.
- In `restic_backup.rs`: the split of `snapshots` / `browse` / `download` / `restore` into
  inner functions (see the table above), nothing else.
- Tests: `crates/rynasd/tests/backup_reattach.rs` (new): **the plan row's case** — a job with
  shares, a folder and the configuration runs into a local repository; a second rynasd
  instance (fresh state, another machine id, the folder on another volume path) adds the
  repository, scans it, plans with a mapping, adopts with `continue_history`, cannot run
  before `confirm`, confirms, runs: the new version's parent is the old NAS' last version
  (few bytes added) and retention sees one history; with `continue_history: false` a second
  history appears next to it. Browse and restore from an added repository made by plain
  restic (fixture written with the worker, no rynas tags). Unit tests of `map_path`
  (component boundaries), `groups`, `plan_sources` with a fake `Here`.
- Done when (plan row B3): **a reinstalled NAS re-attaches to its local and remote backups
  and restores** — on the test instance with a local and an SFTP (or REST) repository, after
  wiping rynasd's state; then once on the DS920+ by the maintainer.

## Package E — web interface

Following the existing Backup pages (`crates/rynas-ui/src/pages/backup/`) and
[`docs/quality/guidelines.md`](../quality/guidelines.md) §2 (one component per pattern, no inner
horizontal scroll, real data only, American English, glossary).

Owned files:
- `crates/rynas-ui/src/pages/backup/restic.rs` (job editor: the destination choice gets the
  cloud drives by name next to "Other rclone remote" (today's pasted configuration); a
  signed-in drive shows the account and "Sign in again"; a folder field for the remote path;
  Advanced: own client id, whole-drive access, "Keep the job's description in the
  repository" with "include the destination's secrets"; the job list: space column (free /
  total, days to full) and the "waiting for confirmation" state with its Confirm button).
- New files (declare them in `pages/backup/mod.rs`, which E owns for B3):
  `pages/backup/cloud_signin.rs` (the dialog: provider, a short explanation of the steps with
  what the error page looks like, "Open sign-in page" (new tab), the paste field with a paste
  button where the Clipboard API exists, rclone's questions as a choice list, done/failed,
  cancel; polling `GET …/signin/{id}` while open),
  `pages/backup/restic_space.rs` (the destination's space card in the job drawer: the latest
  sample, a trend chart of free and repository bytes with `chart.rs` as it is, next run's
  need, "Measure now"; the space settings in the defaults drawer and the job's overrides),
  `pages/backup/repositories.rs` (a "Repositories" section in the first tab: add (destination
  form reused from the editor, discover list for local disks), list, remove, scan result
  with jobs found and version groups, browse and restore reusing the versions drawer, "New
  job here", and the re-attach flow: pick a job, the plan with problems and suggested
  mappings editable, continue history or a new one with the warning when the old NAS wrote
  recently, adopt → pending changes → apply → the job waits for confirmation).
- The header: "Add an existing backup" next to "Create".
- i18n: `bk.*` keys in all four languages, `nev.backup.destination_low`,
  `nev.backup.destination_full`, `nev.backup.adopt_waiting`.
- The backend is a fake in the UI demo build where the other pages have one; against a real
  instance, sign-in is tried only up to the provider link (never a real account).
- Done when: every B3 feature is reachable and tried in headless chromium with real clicks;
  no inner horizontal scrollbar at 1280 px and on a phone width; the editor keeps fields it
  does not show (`definition`, `overrides`).

## Integration after the packages

One agent: the hooks in `restic_backup.rs` (free-space check before the stops; definition
only after a successful run; unconfirmed jobs refused, scheduled runs skipped once), the
plan row's two "done when" end to end on the test instance (a job to a cloud drive created
without a PC, with the fake provider; a wiped instance re-attaching to a local and a remote
repository and restoring), `inventory.md` updated, a code review, release, install on the
DS920+, and the maintainer's real sign-in with his own account.
