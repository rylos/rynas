# B2 "Apps and settings": work packages

Date: 2026-12-14. Milestone B2 of [`plan.md`](plan.md) (row B2, section "B2 API"). The contracts
and skeleton are in place and compile (stubs answer 501 `not_available`, and a job with an app
source fails its run with "not available yet" until package A lands). Five agents can work at
once: every file has one owner, the few shared files allow only the appends listed.

## Rules for every package

- Read [`plan.md`](plan.md) ("Principles", "B2 API" with its decisions), [`inventory.md`](inventory.md)
  §2 and §5, [`research/best-of.md`](research/best-of.md) idea 9 and pitfalls 6 and 15, and
  `docs/phase2/docker-apps.md` (stacks on disk are the truth, `down` never removes volumes).
  No commercial product names in code, UI, docs or commits.
- Code edits with serena (memory `core`; `replace_symbol_body` may drop attributes and doc
  comments: check after); builds only through `rbuild` (foreground, long timeout), never
  `cargo` locally; watch RAM (`free -m`); never `pkill -f` / `pgrep -f`.
- **Contracts are frozen**: the B2 types in `crates/rynas-api-types/src/backup.rs` (section
  "B2") and `backup/settings.rs`'s public items change only by adding a `#[serde(default)]`
  field; tell the other packages in your report. Never rename or remove a B2 type, field,
  route or error code.
- Skeleton stubs say "package X" in a comment where the work goes; remove the comment and
  the `#[expect(dead_code)]` markers when done. No reachable `todo!()`/`unimplemented!()`.
- The worker protocol does not change in B2. A package that needs a worker change asks
  first (the worker is its own workspace; its e2e tests may only be appended to).
- Done = `rbuild cargo test -q -p rynas-api-types -p rynas-backup -p rynasd -p rynas-web -p rynas-ui`,
  `rbuild cargo clippy -q -p <your crates> --tests -- -D warnings`,
  `rbuild cargo clippy -q -p rynas-ui --target wasm32-unknown-unknown -- -D warnings` (UI or
  api-types changes), and for any worker change the worker's test and clippy with
  `--manifest-path crates/rynas-backup-worker/Cargo.toml`. UI work is tried in headless
  chromium with real clicks (maintainer's rule).

## Shared files: who may append what

| File | Owner | Allowed appends by others |
|---|---|---|
| `crates/rynas-api-types/src/backup.rs` | contracts (frozen) | new `#[serde(default)]` fields only, announced |
| `crates/rynasd/src/restic_backup.rs` | integration (the run sequence) | none: the hooks are there (`apps::AppRun::{plan, paths, before, stop_stacks, sources, after}`, `apps::claim_paths`, `apps::recover`, the run tag, the B2 routes). A package that needs a new hook says so in its report |
| `crates/rynas-backup/src/domain.rs` | integration | none: it calls `apps::validate` (which calls `dumps::validate_dump` / `validate_hook`) and `apps::validate_sources` |
| `crates/rynas-web/src/proxy.rs` | integration | none: the B2 routes are forwarded (`forward_fresh` for the export, `forward_upload` for the import) |
| `crates/rynas-api-types/src/lib.rs` (error codes) | contracts | none: the five B2 codes exist |
| `crates/rynas-ui/src/i18n.rs`, `crates/rynas-ui/assets/i18n/{it,ru,zh-CN}/core.txt` | E | A–D may add `err.*` for a new error code (announced); every key in all four languages |
| `crates/rynas-docker/…`, `crates/rynas-apps/…` | their owners outside B2 | A may add read-only helpers (list stacks with folder and mounts, the catalogue's dump presets) in **new** files `crates/rynas-docker/src/backup.rs` and `crates/rynas-apps/src/backup.rs`, declared in their `lib.rs` with one line each; C may use `StackFs` as it is |
| `docs/backup/plan.md` | contracts | each package may correct its own rows of "B2 API" |

## Package A — app discovery and the app's part of a run

Owned files:
- `crates/rynas-backup/src/apps.rs` — `validate` (done), `validate_sources` (done),
  `classify` (stack folder; binds outside it unless a share, a system path or a catalogue
  cache folder; named volumes; `named_volumes` / `outside_folders` off → `turned_off`).
- `crates/rynasd/src/restic_backup/apps.rs` — `candidates` (`GET /v1/backup/apps`),
  `claim_paths`, `AppRun::plan` (drop the "not available yet" refusal), `before` (staging
  folder recorded in `RunState::app_staging` before it exists, then the hooks and dumps of
  package B, then `app.json` with the image digests and the compose start order), `after`
  (remove the staging folders), `recover` (done).
- New: `crates/rynas-docker/src/backup.rs` (stack folder, `docker compose config` mounts,
  images with digests, start order), `crates/rynas-apps/src/backup.rs` (dump presets of a
  catalogue entry: an optional `[[backup.dump]]` table in `app.toml`, schema documented in
  the catalogue docs; presets for the entries that have a database: PostgreSQL, MariaDB,
  SQLite).
- Named volumes live in the engine's data root (not a subvolume per volume): read them from
  a snapshot of the subvolume that holds them when there is one, else live and say so in the
  run's warnings.
- Done when: `GET /apps` lists the stacks of the test instance with the right folders and
  suggestions; a run of a job with an app in each mode writes the stack folder, its outside
  folders, its named volumes and `/rynas-apps/<stack>` (manifest + dumps) as versions with
  the same run tag (test with a fake host in rynasd and on the test instance); a run killed
  in the middle leaves nothing behind after `recover`.

## Package B — hooks and database dumps

Owned files:
- `crates/rynas-backup/src/dumps.rs` — `validate_dump`, `validate_hook` (done), `dump_argv`
  (per-database `pg_dump -Fc`, `pg_dumpall --globals-only`, `mariadb-dump
  --single-transaction --routines --events`, the `mysqldump` fallback), the restore argv
  (`pg_restore --clean --if-exists`, `psql` for globals, `mariadb`) used by package C, the
  version probe (`pg_dump --version`…).
- `crates/rynasd/src/restic_backup/hooks.rs` — `run_hooks` (`docker exec` with the
  environment, time limit then kill, `essential` / `optional` / `async`, condition, output
  in the task log with secrets hidden), `run_dumps` (free space first; output streamed into
  `staging/dumps/<service>/<database|all>.<ext>`; a non-zero exit fails the dump and the run;
  SQLite through rusqlite's online backup of the host file found via the service's binds),
  `test_app` (task `backup.app_test`).
- Done when: unit tests of every argv (no user text as an option, password only through the
  variable name); on the test instance a PostgreSQL, a MariaDB and a SQLite app dump
  correctly while running; an essential before-hook that fails fails the run and starts the
  stopped app again; an `always` after-hook runs after a failed run, a `success_only` one
  does not; an async hook does not delay the run.

## Package C — app restore

Owned files:
- `crates/rynasd/src/restic_backup/app_restore.rs` — `versions`, `manifest`, `plan`,
  `restore` (task `backup.app_restore`): folders through staging folders and moved into
  place (`replace` keeps the old ones as `.before-restore-<ms>`; a restore that fails or is
  cancelled before the data is whole puts them back and starts what ran), the stack folder as a new
  subvolume, named volumes created first, `database: dumps` (database folders empty,
  database services started alone and waited for, roles then dumps loaded with package B's
  restore argv), images pulled by recorded digest when the tag is gone, `start`, the
  `after_restore` hooks.
- Tests: `crates/rynasd/tests/backup_apps.rs` (new).
- Done when (plan row B2): **a stack with a database restores on a clean NAS and starts** —
  on the test instance, an app with PostgreSQL backed up to a local repository, the stack
  and its volumes removed (and once on a second, clean instance attached to the same
  repository by path and password), restored with `database: files` and with
  `database: dumps`, `docker compose ps` healthy and the app's data present; `plan` shows
  `volume_missing` on an instance without the original volume and maps to `volume`.

## Package D — settings: selective restore, export and import

Owned files:
- `crates/rynas-api-types/src/backup/settings.rs` — complete `group_of` for every key rynasd
  registers (a test in rynasd lists `Config::keys()` of a full instance: none in `Other`),
  `select` (done).
- `crates/rynasd/src/restic_backup/config_restore.rs` — `inspect`, `restore`, `export`,
  `import_upload`, `import_apply`, `import_delete`; uploads swept after
  `CONFIG_UPLOAD_TTL_S`.
- `crates/rynasd/src/backup.rs` — may add `inspect()` (an archive's view by group, against
  the applied values) and `import_selected()` (stage only the selected keys, root-task
  guard, TOTP only where none exists); the CLI behaviour stays as it is.
- Done when (plan row B2): **a single setting group restores without touching the rest** —
  a test that changes shares and network after a backup, restores the `shares` group from
  the version, applies, and finds shares back and network unchanged (rynasd test with the
  config engine; and once on the test instance through the API); export with and without a
  passphrase (recent sign-in enforced) and import of that file by group work through the
  API; a damaged file answers `config_archive_invalid`.

## Package E — web interface

Following the existing Backup pages (`crates/rynas-ui/src/pages/backup/`) and
[`docs/quality/guidelines.md`](../quality/guidelines.md) §2 (one component per pattern, no inner
horizontal scroll, real data only, American English, glossary).

Owned files:
- `crates/rynas-ui/src/pages/backup/restic.rs` (job editor: the "Apps" choice next to shares,
  configuration and folders; the versions drawer: per-version "Restore app" and "Restore
  settings"; replace the skeleton's "keep app sources" line by the picker).
- New files (declare them in `pages/backup/mod.rs`, which E owns for B2):
  `pages/backup/restic_apps.rs` (app picker from `GET /apps`, per-app mode, dump presets
  with Test, hooks with mode / condition / time limit, folders read and left out),
  `pages/backup/app_restore.rs` (app versions, plan with problems, volume / rename /
  replace / database files or dumps / start), `pages/backup/config_restore.rs` (setting
  groups with differing keys and cautions, selection, result with a link to the pending
  changes), `pages/backup/settings_file.rs` (export with optional passphrase and the
  re-authentication prompt, import by upload then by group), reachable from the Backup page
  header and from System › Configuration.
- A "Settings" job preset (configuration only, daily) in the create flow.
- i18n: `bk.*` keys in all four languages (setting group names `bk.group.<id>` from
  `SettingGroup::id`).
- Done when: every B2 feature is reachable and tried in headless chromium with real clicks;
  no inner horizontal scrollbar at 1280 px and on a phone width; the editor keeps app
  sources and fields it does not show.

## Integration after the packages

One agent: review the hooks in `restic_backup.rs` (order of hooks, dumps, stop and restart;
after-hooks after a failed prepare), the two "done when" of plan row B2 end to end on the
test instance and on a clean instance, a code review, release, install on the DS920+.
