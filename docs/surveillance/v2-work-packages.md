# Surveillance V2 ("event recording"): work packages

Date: 2026-12-15. Milestone V2 of `02-roadmap.md`; design in `01-architecture.md` §4.3, §5–§8,
§11; decisions D-SV-REC, D-SV-PRE (pre 5 s, post 5 s), D-SV-RETAIN (30 days), D-SV-STORE,
D-SV-STOREDEF, D-SV-FORMAT, D-SV-PREBUF, D-SV-CLOCK, D-SV-RETAINRUN, D-SV-CONT, D-SV-MANUAL,
D-SV-IDLE. The skeleton (contracts, stubs, the integrator's routes and glue) compiles and is
tested; each package fills its own files.

## Rules for every package

- **Own files only.** "May append": new items at the end of a file or marked block, never
  changing or reordering existing ones.
- **Frozen contracts** (changes only through the integrator, additive):
  `crates/rynas-api-types/src/surveillance.rs` (V2 section: `RecorderState`, `ClipCause`,
  `ManualRecording`, `ManualRecordInput`, `ManualState`, `RecordingNow`, `Clip`, `ClipList`,
  `StorageStatus`, `StorageVolume`, `StorageChoice`, `StorageSet`, `internal::StorageFile`,
  `internal::STORAGE_FILE`, `EventKind::Manual`, `CameraErrorCode::{NoStorage, StreamFailed,
  DiskFull}`, `CameraHealth::recording`), `crates/rynas-surveillance/src/media.rs`,
  `src/storage.rs`, `src/pipeline.rs`, `src/ingest/mod.rs` (`StreamHub`, `HubItem`, `Ingest`),
  the public API of `src/record/mod.rs` (`Recorder`, `RecordError`, `RecoveryReport`), index
  migration 4 in `src/db.rs`, `src/api/recordings.rs`, `crates/rynas-surveillance/Cargo.toml`.
- Code edits with serena (`replace_symbol_body` drops `#[…]` attributes and doc comments:
  re-add them). Builds, tests, clippy only through `rbuild` (foreground, long timeouts);
  never cargo/trunk locally. Other agents build in the same tree: a failure in files you do
  not own → wait a minute, retry, do not touch them.
- Never a password in a log, an error, an API answer, the index or a fixture
  (`drivers::http::redact_url` for URLs; RTSP credentials go through retina's `Credentials`,
  never in the URL).
- **Idle = zero disk writes** (D-SV-IDLE): no periodic flush, poll, log or index write while
  no clip records; logs only on state changes.
- No commercial product names in code, docs, UI or tests; no real camera addresses or names.
- Certainty over guesses: for protocol and file-format details read how mature projects do it
  (retina's own examples and Moonfire NVR for RTSP → fMP4, Frigate's recording and retention,
  go2rtc), cite the file in a comment where it shaped a decision; no code from GPL projects.

## Data model (index migration 4, frozen)

An `event` row is a **clip** (one recording window of one camera):

| Column | Meaning |
|---|---|
| `kind` | first trigger's kind, `EventKind` in snake_case (`motion`, `pir`, …; `other` for manual/continuous) |
| `source` | `EventDriver` in snake_case of the first event, or `manual` / `continuous` |
| `start_ms`, `end_ms` | first trigger (NAS receive time) and last trigger's end (NULL while open) |
| `cause` | `event`, `manual`, `continuous`, `unknown` (rebuilt from files) |
| `by_user` | who started a manual recording |
| `triggers`, `kinds` | camera events merged into the clip; JSON array of their kinds (snake_case) |
| `rec_start_ms`, `rec_end_ms` | first and last recorded frame (`rec_end_ms` NULL = recording goes on) |
| `bytes` | bytes of its files (kept by the index thread) |

`recording` rows (one per file): `file` relative to the recordings folder, `start_90k`/`end_90k`
Unix 90 kHz NAS clock, `bytes` (valid length), `frag_index` (package R's encoding),
`sample_entry_id`, `event_id` = the clip, `open` = 1 from creation until closed cleanly,
`role` (`main`/`sub`), `stream_id`.

Files: `<root>/<camera_id>/<main|sub>/YYYY/MM/DD/HHMMSS-<start_ms>.mp4` (UTC dates; `start_ms`
of the file's first frame), fMP4: `ftyp`+`moov`, then one `moof`+`mdat` per GOP (or per 1 s when
the GOP is longer). **The files of one clip share one decode-time origin (the clip's first
frame = tfdt 0) and continue the `mfhd` sequence numbers**, so `api::recordings` serves a clip
as its first file followed by the next files without their init segment. A parameter change
(resolution, codec) starts a new file with a new init in the same clip. Files ≤ 60 s, cut at a
key frame.

## Packages

### I. RTSP ingest + rynasd storage + bench

- Owns: `crates/rynas-surveillance/src/ingest/rtsp.rs` (may add `ingest/*.rs` other than
  `mod.rs`), `crates/rynasd/src/surveillance_plugin/storage.rs` (new), `tools/ui-audit/start.sh`
  (surveillance block only), `tools/ui-audit/fakecam-rtsp.sh`, `tools/ui-audit/fakecam.py`
  (RTSP relay only), `packaging/surveillance/` (unit comments, postinst/postrm if needed).
- May append: `crates/rynasd/src/surveillance_plugin.rs` (module line, router routes, the
  startup call writing the storage file, doc comment section "V2: recordings storage"),
  `crates/rynas-web/src/proxy.rs` (forward `GET`/`PUT /surveillance/storage`),
  `crates/rynas-storage/src/subvol.rs` (`SYSTEM_SUBVOLUMES` may gain `@surveillance` if the
  subvolume list must hide it; check the users of the array first).
- Ingest (`ingest/rtsp.rs`, `Sessions` behind `Ingest`): retina `Session::describe` → setup the
  first H.264/H.265 video stream (TCP interleaved, `FrameFormat::MP4`) → play → demuxed;
  `rtsp://host:<rtsp_port or 554><url_path of the role>` with the camera's credentials
  (retina `Credentials`); each `VideoFrame` → `media::Frame` (`time_90k` = NAS-clock anchor
  taken at the first frame of the session + the frame's elapsed RTP time converted to 90 kHz;
  strictly increasing: a non-increasing time is bumped by 1 tick and counted), params from
  `stream.parameters()` (`extra_data` = avcC/hvcC) shared as one `Arc` until
  `has_new_parameters`; `hub.push`. Session loss → `HubItem::Lost` and reconnect with back-off
  1 s → 30 s; errors kept for `Sessions::error` (`StreamFailed`, `BadCredentials` on 401,
  `Unsupported` for MJPEG/no video). TEARDOWN on stop. One session per (camera, role); a
  restart replaces it (the hub stays). Measured codec/size/fps/GOP stay in RAM (the hub).
  Tests: against an in-process fake RTSP server or `fakecam.py`'s relay driven by the tests
  if practical; at least unit tests of the time anchoring and URL building.
- rynasd storage (`surveillance_plugin/storage.rs`): `GET /v1/surveillance/storage` →
  `StorageChoice` (data volumes from the mounts: btrfs volumes `/<name>` like
  `storage_ops::resolve`, plus other mounted data volumes rynas manages; suggested = largest
  free; never the system volume), `PUT /v1/surveillance/storage` `StorageSet` → creates
  `/<volume>/@surveillance` (`btrfs subvolume create` + `chattr +C` before any file, through
  `rynas_storage::subvol::create_commands` with `nocow: true`; a plain folder on other file
  systems), owner root, mode 0750 + ACL `u:rynas-surveillance:rwx` and default ACL (or chown
  to the plugin user if ACLs are unavailable), writes `/etc/systemd/system/
  rynas-surveillanced.service.d/50-rynas-storage.conf` (`[Service]` `ReadWritePaths=<path>`),
  `systemctl daemon-reload`, keeps the choice in `<state>/surveillance/storage.json`, writes
  `internal::STORAGE_FILE` (root 0644, atomic, revision grows) and restarts the plugin if it
  runs (`try-restart`: the sandbox needs the new path) else nothing (socket activation picks it
  up); `has_recordings` (any `*.mp4` below the folder) refuses another volume with 409. At
  rynasd's start the run file is rewritten from the state. Snapshots: a nested subvolume is
  never in its parent's snapshots; check that no rynas schedule or backup source picks
  `@surveillance` up by itself and say so in the module doc. `--dry-system`: no btrfs, ACL,
  drop-in or systemctl; a plain folder below the dry root is enough to drive the UI.
  Tests: command lists, the drop-in text, the choice/suggestion logic, 409.
- Bench: `FAKE_SURVEILLANCE=1` writes a storage file pointing at `$R/surveillance/rec` and
  passes `--storage-file`; `FAKE_CAMS` RTSP works for a camera added by hand (main `/main`,
  sub `/sub` on PORT+254; check the relay serves several sessions and survives reconnects).
- Done when: a bench camera's hub fills (prebuffer ≈ pre + GOP, fps 25, GOP 2000 ms in the
  camera status), the session survives a relay restart, `rbuild cargo test -q -p
  rynas-surveillance -p rynasd` (the storage tests) and clippy `-D warnings` pass.

### R. Recorder: state machine, writer, index, recovery, retention

- Owns: `crates/rynas-surveillance/src/record/` (everything except the public signatures in
  `record/mod.rs`, which it implements; private items and new submodules are free).
- Uses (does not edit): `media.rs`, `ingest/mod.rs` (`StreamHub::subscribe`, `HubItem`),
  `storage.rs`, `rynas-mp4` (do not edit it; report bugs to the integrator).
- State machine (§4.3), pure and unit-tested with a fake clock: `Idle → Recording` on an
  active event (flush the prebuffer from the last key frame at or before trigger − `pre_s`,
  then live frames) → `PostRoll` after an end event or `quiet_timeout_s` without pulses →
  `Idle` after `post_s`; an event during PostRoll extends the same clip. **Merge rule**: when
  the post-roll ends the file closes and nothing more is written, but the clip stays
  mergeable for `merge_gap_s`: a trigger in that time reopens the **same** clip with a new
  file (pre-roll from the prebuffer, never before the previous file's end; `gap_before = 1`);
  otherwise the clip is finalised (`rec_end_ms`) when the gap passes (a timer in RAM, no disk
  write until then; a shutdown finalises at once). `max_clip_s` rotates **files**, never ends
  the clip; manual recording keeps the clip in
  Recording until `until_ms` (then PostRoll); continuous mode keeps one clip open and closes it
  every `max_clip_s` (next clip starts at the next key frame, no frame lost). Events of any
  kind count (`VideoLoss` is filtered by the pipeline). `HubItem::Lost` or lagging: the current
  file closes, a new file starts at the next key frame (same clip).
- Writer thread (one per recordings folder, std thread, bounded channel): fragments with
  `rynas_mp4::Fragmenter` (`PerGop { max_duration: 1 s × 90k when the GOP is long }`), one
  `write` per fragment, `fdatasync` at file close and every 10 s while a file is open, files ≤
  60 s cut at a key frame, rows through the index thread, directory `fsync` on create. Frame
  times: tfdt = frame time − clip origin.
- Index thread: one SQLite transaction per batch (≈ every 10 s while recording, at file
  open/close, at clip open/close/updates); clip ids handed back to the async side (oneshot).
  `recording.open` = 1 from creation to clean close; `event.bytes`, `rec_end_ms` kept.
  `recording_day` may be left to V4.
- Recovery (`Recorder::recover`, at start, blocking): rows with `open = 1` → scan with
  `rynas_mp4::reader::scan`, truncate to `valid_len`, rebuild `frag_index`/`end_90k`/`bytes`,
  close the row and its clip (`rec_end_ms`); rows whose file is gone dropped; `.rynas-surv-meta`
  at the folder's root (dir uuid + index uuid in `meta`, `flock` against two writers): when the
  index does not match (lost or swapped) rebuild rows from the files (`cause = unknown`, one
  clip per run of contiguous files). No writes at all when nothing needs recovering.
- Retention (D-SV-RETAINRUN): at every file close and at recovery, per camera `keep_days`
  (0 = none) and `quota_bytes` (0 = none): whole files, oldest first, locked rows never
  (`recording.locked`, `lock` table ranges), empty clips deleted, empty day directories
  removed, one directory `fsync` per batch. **Disk-full guard**: before opening a file and at
  each batch, free < max(5 % of the volume, 1 h of the current total bit rate) → delete the
  oldest unlocked files of all cameras until above, `guard_since_ms` set, the camera error
  `DiskFull` while it cannot get space. No timer.
- `Recorder::now` (RAM), `manual_*` (D-SV-MANUAL: continuous while it runs, pre-roll
  included, events counted on the clip, `by_user`, `cause = manual` when the clip was opened
  by it), `forget` (camera folder removed on the writer thread), `shutdown` (clips closed,
  files synced, rows written).
- Done when: unit tests of the state machine (pre/post, quiet timeout, merge, max clip,
  manual, continuous), writer tests with synthetic frames (`ingest::tests::frame`-like: files
  read back by `rynas_mp4::reader::scan`, the clip's files joined play as one in `ffprobe` if
  available on the build box), recovery tests (a file cut mid-fragment, a lost index), retention
  and guard tests on a temp folder; `rbuild cargo test -q -p rynas-surveillance`, clippy
  `-D warnings`.

### U. Interface: events list, download, manual recording, storage

- Owns: `crates/rynas-surveillance-ui/src/events.rs` (new: the Events section),
  `crates/rynas-surveillance-ui/src/storage.rs` (new: the recordings-location panel), and
  may append to `crates/rynas-surveillance-ui/src/{lib.rs,api.rs,i18n.rs,cameras.rs,
  camera_page.rs,live.rs}` and the crate's stylesheet (record button and recording badge on
  cameras, the recording state on the camera page; new i18n keys incl. `kind.manual`,
  `camerr.no_storage`, `camerr.stream_failed`, `camerr.disk_full`).
- Events section (`/surveillance/events`): clips newest first (`GET events`, "Load more" with
  `next_before`), filter by camera, each row: camera, kind icon/label (kinds merged), cause
  (event / manual by user / continuous), local start time, duration, size, "recording…" while
  open (refresh while one is open, nothing polled otherwise), a Download link
  (`events/{id}/clip.mp4`, `download` attribute with a local-time file name) shown with the
  `export` right. Empty and no-storage states.
- Manual recording (D-SV-MANUAL, web part): a Record button on the camera page and on each
  camera card in the list for users with `live`: a duration list (30 min, 1 h, 2 h, 4 h, 8 h,
  "until I stop"; the last used first), running state with the remaining time, Extend
  (+30 min) and Stop (`cameras/{id}/record`).
- Storage: in Settings (administrators) the recordings location: `GET storage` (plugin)
  for the state and `GET`/`PUT /api/v1/surveillance/storage` (rynasd) for the choice; the
  largest volume preselected; asked once when the first camera is added and no location is
  set (a notice on the Cameras section with a button); disabled with an explanation when it
  holds recordings.
- Recording defaults are already editable (V1 settings: mode, pre/post, retention); show on the
  camera page "Recording: on events, 5 s before, 5 s after, kept 30 days" as one line from the
  effective settings.
- Done when: wasm clippy (`rbuild cargo clippy -q -p rynas-surveillance-ui --target
  wasm32-unknown-unknown -- -D warnings`), trunk build, every new string in en/it/ru/zh-CN, the
  pages at 1440 and 390 px without horizontal scroll, driven with real clicks in headless
  chromium on your own bench port (not 18620).

## Integrator (lead)

API types, migration 4, `media.rs`, `storage.rs`, `ingest/mod.rs` (`StreamHub` + prebuffer),
`pipeline.rs`, `api/recordings.rs`, the supervisor/registry hooks, `main.rs`
(`--storage-file`, recovery before the cameras start), docs, the end-to-end bench run.
