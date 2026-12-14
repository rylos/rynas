# B1 "Versions you can trust": work packages

Date: 2026-12-14. Milestone B1 of [`plan.md`](plan.md) (row B1, section "B1 API"). The contracts
and skeleton are in place and compile; each package below fills in its own files. Five agents
can work at once: every file has one owner, the few shared files allow only the appends listed.

## Rules for every package

- Read [`plan.md`](plan.md) ("Principles", "B1 API"), [`inventory.md`](inventory.md) §2, and
  the research notes it points to. No commercial product names in code, UI, docs or commits.
- Code edits with serena (memory `core`); builds only through `rbuild` (foreground, long
  timeout), never `cargo` locally; watch RAM (`free -m`).
- **Contracts are frozen**: the B1 types in `crates/rynas-api-types/src/backup.rs` (section
  "B1") change only by adding a `#[serde(default)]` field; tell the other packages in your
  report. Never rename or remove a B1 type, field, route or worker op.
- Skeleton stubs say "package X" in a comment where the work goes; remove the comment when done.
  No reachable `todo!()`/`unimplemented!()`.
- Another agent works on the rsync service at the same time (file services, shares,
  firewall, `crates/rynas-services`, `pages/services.rs`, `pages/shares.rs`): do not touch them.
- Done = `rbuild cargo test -q -p rynas-api-types -p rynas-backup -p rynasd -p rynas-ui`,
  `rbuild cargo clippy -q -p <your crates> --tests -- -D warnings`, and for worker changes
  `rbuild cargo test -q --manifest-path crates/rynas-backup-worker/Cargo.toml` and
  `rbuild cargo clippy -q --manifest-path crates/rynas-backup-worker/Cargo.toml --tests -- -D warnings`.
  UI work is also tried in headless chromium with real clicks (maintainer's rule).

## Shared files: who may append what

| File | Owner | Allowed appends by others |
|---|---|---|
| `crates/rynas-api-types/src/backup.rs` | contracts (frozen) | new `#[serde(default)]` fields only, announced |
| `crates/rynasd/src/restic_backup.rs` | integration (the run sequence) | none: the hooks into the packages are already there (`retention::apply`, `verify::scheduled` / `check_into_status` / `refuse_if_restore_only`, `stats::record`, `alerts::after_run` / `task_policy`, the B1 routes). A package that needs a new hook says so in its report instead of editing it |
| `crates/rynas-backup/src/domain.rs` | integration | none: it already calls `retention::validate`, `verify::validate`, `alerts::validate_overrides`, `alerts::validate_defaults` |
| `crates/rynas-web/src/proxy.rs` | integration | none: the B1 routes are forwarded |
| `crates/rynas-ui/src/i18n.rs`, `crates/rynas-ui/assets/i18n/{it,ru,zh-CN}/core.txt` | E | D appends `nev.backup.*` notification strings (one block next to `nev.backup.job_failed`); B may add `err.*` for a new error code. Every key in all four languages |
| `crates/rynas-api-types/src/notify.rs`, `crates/rynas-notify/…` (event catalogue) | D | none |
| `docs/backup/plan.md` | contracts | each package may correct its own rows of "B1 API" |

## Package A — retention engine

Cap, thinning preset, floors, plan and simulator, protected versions and labels.

Owned files:
- `crates/rynas-api-types/src/backup/retention.rs` — the pure engine `plan()` (today keeps
  everything), `warnings()`, `simulate()` (done), `group_key()`. Must also build for wasm (no
  std::time, no I/O). Calendar buckets from `time_ms + offset_s(time_ms)` (civil date, ISO
  week); latest of each period kept, as restic's `forget`; groups by host + paths.
- `crates/rynas-backup/src/retention.rs` — `validate()` of a job's `Retention`.
- `crates/rynasd/src/restic_backup/retention.rs` — `apply()` (switch from `WorkerOp::Forget`
  to `WorkerOp::Retain`, drop the "not applied yet" guard, set `st.snapshots`),
  `plan_retention`, `tag_snapshot`, `local_offset_s`.
- `crates/rynas-backup-worker/src/retention.rs` — `retain()` (done around the engine),
  `tag()` (rustic_core: change the `SnapshotFile` tags, `save_snapshots`, `delete_snapshots`
  of the old id; refuse a snapshot out of scope).

Semantics to implement (and test on a fixture repository in the worker's `tests/e2e.rs` —
append a test, do not change existing ones):
- `rules`: calendar rules as today; then the cap removes the oldest kept versions above
  `max_versions` (`removed_by: over_cap`).
- `thinning`: tiers hourly 24 h, daily up to 28 d, weekly after (`thin_*` reasons); nothing
  removed while the versions (protected and newest not counted) are ≤ `max_versions`; above,
  versions matching no tier go first, then the oldest.
- `all`: only the cap, oldest first.
- Floors in every mode: protected, newest per group, `min_versions` newest, future-dated.
- Warnings: `shorter_than_schedule` (period < `schedule_interval_s`), `no_effect`,
  `cap_below_floor`.
- Done when: the maintainer's four jobs (thinning, caps 26–33) are expressible; a test shows
  `plan()` on a fixture equals what `Retain { dry_run: false }` removes; PC repositories
  (`pc_agent/maint.rs`) keep working (they may stay on `Forget`).

## Package B — verification

Rotating slice, time limit, coverage, restore-only.

Owned files:
- `crates/rynas-backup/src/verify.rs` — `validate()`, `next_slices()` (size `max` so the whole
  repository is read once per `verify_months` given `check_every_days`; with only a time
  limit read until the limit), `coverage()` (from `slice_read_ms` inside the window).
- `crates/rynasd/src/restic_backup/verify.rs` — `scheduled()`, `check_into_status()` (set
  `restore_only` with `RestoreOnlyCause::Check|Verify` on errors, update `VerifyState`),
  manual check with `CheckRequest.rotate` / `time_limit_s` (the call site in `check_now` is
  already routed here), `acknowledge`, `refuse_if_restore_only` (already called by
  `spawn_run`: forget and prune only run inside a run, so a restore-only job never reaches
  them; the check is the last step of a run's maintenance).
- `crates/rynas-backup-worker/src/verify.rs` — `verify()`: structure check, then slice by slice
  with `ReadSubsetOption::IdSubSet((n + 1, total))`, time limit checked between slices,
  progress events per slice.
- Notification `backup.restore_only` is raised by D's catalogue; B calls it (coordinate with D:
  D provides a function in `restic_backup/alerts.rs` that B calls).
- Done when: a time-limited check stops and the next one resumes from the persisted slice
  (test with a fake host and in the worker e2e on a fixture); errors put the job in
  restore-only, runs answer 409 `backup_restore_only`, acknowledge clears it.

## Package C — run statistics and change list

Owned files:
- `crates/rynas-backup/src/history.rs` — `stats_of()` (files removed = previous total −
  changed − unmodified, summing per source), history read/push/remove (done).
- `crates/rynasd/src/restic_backup/stats.rs` — `record()` (look up each written version's
  previous version of the same source, from the worker's `Snapshots` read or the run's
  parents), `runs` (done), `diff` (JSON through `read_op`; CSV streamed like `download`,
  `Content-Disposition: attachment; filename="<job>-<to8>.csv"`).
- `crates/rynas-backup-worker/src/diff.rs` — `diff()` tree walk, CSV writer (RFC 4180 quoting,
  paths as UTF-8 lossy), `limit` and `truncated`.
- Done when: a run's statistics show new / changed / removed files and bytes added; the change
  list of a version lists a known set of changes on a fixture (worker e2e) and downloads as CSV.

## Package D — alerts and automatic retry

Owned files:
- `crates/rynas-backup/src/alerts.rs` — `evaluate()` (growth over `growth_bytes`; file changes
  over `change_pct` of the previous version's files; spike: bytes added > `spike_factor` × the
  median of the last successful runs, only after `baseline_runs` runs), validation.
- `crates/rynasd/src/restic_backup/alerts.rs` — `after_run()` (store the alerts into the
  newest history entry and `last_run_stats`, raise notifications), `task_policy()` (the job's
  effective `Retry` into `RunPolicy.retry`; reads the applied defaults), defaults routes (done:
  refine validation messages and `field`), a function B calls for `backup.restore_only`.
- Notification catalogue: events `backup.growth`, `backup.file_changes`,
  `backup.change_spike`, `backup.restore_only` (category Backup) in
  `crates/rynas-api-types/src/notify.rs` / `crates/rynas-notify`, with `nev.backup.*` strings
  (append rule above).
- Done when: a spike test (mass rename on a fixture: many changed files, large bytes added)
  raises the alert once; a job override wins over the global default; a failed run is retried
  up to the effective cap and notified only after the last attempt (the gate's behaviour).

## Package E — web interface

Following the existing Backup pages (`crates/rynas-ui/src/pages/backup/restic.rs`) and
[`docs/quality/guidelines.md`](../quality/guidelines.md) §2 (one component per pattern, no inner
horizontal scroll, real data only, American English, glossary).

Owned files:
- `crates/rynas-ui/src/pages/backup/restic.rs` (job list, editor, versions drawer, check dialog).
- New files (create and declare in `pages/backup/mod.rs`, which E owns for this milestone):
  `pages/backup/restic_retention.rs` (retention editor: rules / thinning / keep all, cap,
  floor, timeline coloured kept / removed with the reason per version and the rule warnings,
  simulator with a schedule interval), `pages/backup/restic_runs.rs` (runs list with
  statistics and alerts, change list view with CSV download), `pages/backup/restic_verify.rs`
  (verification settings, coverage, restore-only banner with Acknowledge),
  `pages/backup/restic_defaults.rs` (global alert / retry defaults and per-job overrides showing
  inherited / overridden).
- Versions list: pin (protect) and label per version, a pin mark in the timeline.
- The editor must keep fields it does not show (B1 fields of a job saved by a newer client).
- i18n: `bk.*` keys in all four languages.
- Done when: every B1 feature is reachable and tried in headless chromium with real clicks;
  no inner horizontal scrollbar at 1280 px and on a phone width.

## Integration after the packages

One agent: review the hooks in `restic_backup.rs` (restore-only refusal, alerts after stats), the maintainer's four jobs end to end on the test instance, the B1 "done
when" of `plan.md`, a code review, release, install on the DS920+.
