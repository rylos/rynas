# Surveillance V4 ("Timeline and playback"): work packages

Date: 2026-12-15. Milestone V4 of `02-roadmap.md`; design in `01-architecture.md` §9 (paths),
§9.1 (D-SV-PLAYNAV: one screen, what the timeline shows, web layout, shortcuts, playing,
calendar, filters, review state, API, §9.1.8 targets), §7 (index), §8 (retention and locks),
§14 (rights); decisions D-SV-PLAYNAV, D-SV-FORMAT, D-SV-IDLE, D-SV-PERM. Goal set by the
maintainer: the playback he uses today on his current NAS (timeline of the recordings of 4
cameras, event list, export of a clip, phone access), "perfect, simple and functional".

## Rules for every package

- **Own files only** (below); "may append" = new items at the end of a file or a marked block,
  never changing or reordering existing ones. The contracts are frozen: a change goes through
  the integrator and stays additive.
- Code edits with serena (`replace_symbol_body` drops `#[…]` attributes, doc comments and
  `#[component]`: re-add them). New files may be created with any tool.
- Builds, tests, clippy only through `rbuild` (foreground, long timeouts), never cargo/trunk
  locally. Another agent works on backup restore (`crates/rynasd/src/restic_backup*`,
  `rynas-backup*`, `crates/rynas-ui` backup pages, rynas-web download streaming): never touch
  those; a build failing in files you do not own → wait a minute and retry. "No space left"
  on the build box: stop building and say so.
- **Idle = no work** (D-SV-IDLE): playback reads recordings only while somebody watches; it
  never writes to the recordings folder. Index writes (review state, audit, locks, export
  records) go to `surv.db` on the system volume and only on a user's action. Thumbnails are
  cached **in RAM** (LRU), never on a disk. No timer, no task while nobody watches.
- Rights (D-SV-PERM, `camera::rights`): `playback` for everything that shows footage
  (summaries, key frames, thumbnails, playback, `view.mp4`, VOD); `export` for downloads,
  exports and locks; `manage` for deleting a clip; administrators for the audit. A camera
  without any right answers 404, with a right but not this one 403 (as V2/V3).
- Never a password in a log, a message or an answer. No commercial product names, home
  addresses or camera nicknames in code, docs, UI or tests. Port 18620 holds the
  maintainer's real cameras: never use or stop it.
- Never `pkill -f`/`pgrep -f` (kill by PID). Watch RAM (`free -m`), one chromium at a time.
- rynas-web's plugin proxy forwards `Range` and `If-None-Match` and answers `Content-Range`,
  `Accept-Ranges`, `ETag`, `Cache-Control`, `Content-Disposition`; **no custom `X-` headers**
  pass: put everything a client needs in the body or the URL.

## Frozen contracts (integrator's)

- `crates/rynas-api-types/src/surveillance.rs`, block "timeline and playback (V4)":
  `EventKind::strength`, `Footage`, `ClipFilter`, `Span`, `GapReason`, `Gap`, `DayLane`,
  `HourMark`, `TimelineDay`, `CalendarDay`, `CalendarMonth`, `NextClip`, `ReviewInput`,
  `ReviewRange`, `ReviewResult`, `KeyframeList`, `KeyframeRef`, `PLAY_WS`, `PlayMsg`,
  `PlayClientMsg`, `PlayHello`, `PlayErrorCode`, `LockInfo`, `LockInput`, `LockList`,
  `ExportInput`, `ExportInfo`, `ExportFile`, `ExportList`, `AuditAction`, `AuditEntry`,
  `AuditList`; `Clip::reviewed`, `ClipList::next_cursor`.
- Index migration 6 (`db.rs`): `event_pulse(event_id, t_ms, kind)`, `lock.created_ms`,
  `audit(...)`, `export(...)`, indexes `event_review_user`, `event_camera_rec`.
- `src/audit.rs`: `audit::record(c, t_ms, user, action, camera, from, to, detail)`,
  `audit::list`, `audit::Views::due(user, camera, now)` (in `Ctx::views`).
- `Ctx::playback: Arc<playback::Playback>` (package P fills the struct), module roots
  `src/timeline/mod.rs` and `src/playback/mod.rs` each with `routes()` merged by
  `api::routes`.
- Query keys of [`ClipFilter`]: `cameras=1,2&kinds=motion,pir,manual,continuous&unreviewed=1&locked=1`.
  Time keys are Unix ms. Days in the NAS's zone (`jiff::tz::TimeZone::system()`, `UTC` when
  unknown).

## Routes

| Method | Path | Answer | Package |
|---|---|---|---|
| GET | `timeline/day?day=\|from&to&cameras` | `TimelineDay`, ETag/304 | T |
| GET | `timeline/calendar?month=YYYY-MM` + filter | `CalendarMonth` | T |
| GET | `events?from&to&cursor&limit` + filter (V2's `camera`, `before` still read) | `ClipList` with `reviewed`, `next_cursor` | T |
| GET | `events/next?t&dir=next\|prev` + filter | `NextClip` | T |
| POST | `events/review` | `ReviewInput` → `ReviewResult` | T |
| DELETE | `events/{id}` | 204; 409 when open or locked, 500 when a file could not be removed; right `manage`; audit `delete` | T |
| GET/POST | `locks?from&to` / `locks` | `LockList` / `LockInput` → `LockInfo`; audit `lock` | T |
| PUT/DELETE | `locks/{id}` | note/expiry → `LockInfo` / 204; audit `unlock` | T |
| GET | `audit?before&limit&user&camera` | `AuditList` (administrators) | T |
| GET | `cameras/{id}/keyframes?from&to&step_ms` | `KeyframeList` (index only) | P |
| GET | `cameras/{id}/keyframe?t` | fMP4: init + one fragment with the key frame at or before `t` (video only), `Cache-Control: private, max-age=31536000, immutable` (a `t` of the last minute: `no-cache`) | P |
| GET | `cameras/{id}/thumb.jpg?t&w=160\|320\|640` | JPEG of that key frame (ffmpeg one-shot, `nice`, at most 2 at once), RAM LRU 32 MiB, cached like `keyframe` | P |
| GET (WS) | `cameras/{id}/play?codecs` | playback WebSocket (below) | P |
| GET | `view.mp4?camera&from&to[&download=1]` | fragmented MP4 of the range (video), `Range` (206), `ETag`, `Accept-Ranges`; `download=1`: attachment, right `export`, audit `download`; else audit `view` (thinned) | P |
| GET | `cameras/{id}/vod.m3u8?from&to` | HLS VOD (fMP4, `EXT-X-MAP` + `EXT-X-BYTERANGE` of the stored files, a discontinuity and new map per clip, `EXT-X-PROGRAM-DATE-TIME` per segment) | P |
| GET | `cameras/{id}/rec/{rec}.mp4` | the stored file's bytes, `Range` (VOD segments), only a recording of that camera | P |
| GET/POST | `exports` | `ExportList` / `ExportInput` → `ExportInfo`; audit `export` | P |
| GET/DELETE | `exports/{id}` | `ExportInfo` / 204 (author or administrator) | P |
| GET | `exports/{id}/{camera}.mp4`, `exports/{id}/export.zip` | the files (attachment; zip: stored, streamed with `rynas-zip`); audit `download` | P |

## Package T: timeline, clip queries, review, locks, audit routes

Files: `src/timeline/**` (new), `src/api/recordings.rs` (the `events` list: filter, cursor,
`reviewed`; `DELETE events/{id}`; audit `download` on `clip.mp4`), `src/record/task.rs` and
`src/record/index.rs` (pulses), `src/record/files.rs` (lock race), `src/record/tests.rs` (may
append).

1. **Pulses**: a new `IMsg::Pulse { key, t_ms, kind }` sent with every `Act::Count` (at most
   5000 per clip) and a first pulse at the trigger of an `Event` clip's `ClipOpen`; the index
   thread inserts `event_pulse` rows in the same transaction as the message (no extra write
   while idle: pulses come only while a clip records). Rows go with their clip (cascade).
2. **`timeline/day`**: lanes of the cameras the user may play (ordered by name, as Live),
   spans from `recording` rows (no blob read): consecutive files of a clip without
   `gap_before` merge into one span, a file with `gap_before` closes the span and makes a
   `Gap { stream_lost }`; footage from the clip's cause, kind = strongest of the clip's kinds;
   density from `event_pulse` (1-minute buckets from `from_ms`); clips overlapping the range
   (newest first, `camera`, `reviewed` for the user, `locked` also when inside a lock);
   locks overlapping; hour marks in the NAS zone; ETag from what can change (row ids, the
   open clips' ends, locks, the user's review rows) and `If-None-Match` → 304. Target < 30 ms
   for 3 cameras and a day (test with 3 × 200 clips × 2 files).
3. **`timeline/calendar`**: every day of the month (bounds in the NAS zone, 23/25-hour DST
   days), counts of matching clips, hourly counts, unreviewed count and the strongest
   unreviewed kind, manual flag, recorded seconds, `beyond_retention` (the day ends before the
   oldest footage of the shown cameras), future days present but empty. < 20 ms for a month.
4. **`events`** (newest first, cursor `"<start_ms>.<id>"`), **`events/next`** (crosses days,
   filter), **`events/review`** (ids or range+filter; per user; insert/delete
   `event_review`), **`DELETE events/{id}`** (`files::delete_files` of its files, audit).
5. **Locks** (`LockInput` checks: `to_ms > from_ms`, note ≤ 500 chars, `expires_ms` in the
   future; `export` on each camera; empty cameras = administrators) and the **lock race**:
   `files::delete_files` (and so retention and the disk-full guard) must re-check the locks
   and `recording.locked` **while holding the index lock** and unlink only the rows still
   unprotected, so a lock taken while retention runs always wins. Test: a lock inserted
   between `candidates` and the deletion keeps its files.
6. **`audit`** route (administrators; `audit::list`).
7. Tests for each query (the `db::open` + SQL fixtures pattern of `recordings.rs`), including
   a DST day (Europe/Rome, 2026-03-29 has 23 hours) by passing the zone explicitly to the
   functions (the route uses the system zone).

## Package P: playback (recorded footage by time)

Files: `src/playback/**` (new), `Cargo.toml` (may append: `rynas-zip`, `jiff` if needed).

1. **Footage index** (`playback/footage.rs`): for a camera and a range, the recording rows
   (`recording` + `sample_entry`) in time order with their fragments from `frag_index`
   (`record::files::decode_frag_index`), each fragment with its **absolute** time
   (`start_90k + (frag.start − first.start)`); open files: the tail past the index's last
   fragment is read with `rynas_mp4::reader::scan` (the index lags ≤ 10 s). Locate "the key
   fragment at or before t" and "the next fragment after t" (crossing files and clips).
2. **Fragment re-timing**: playback, `keyframe` and `view.mp4` send fragments rebuilt with
   one video track (id 1), decode times `abs − origin` and their own sequence numbers
   (`moof` from the parsed `trun` samples via `rynas_mp4::fragment::fragment_header`, `mdat`
   bytes copied from the file); the init segment from the clip's `sample_entry`
   (`live::init_segment`-style, one video track, 90 kHz). Key frames only = each fragment's
   first sample with the fragment's whole duration. Audio is not played or exported in V4
   (recording audio is off by default; noted as deferred).
3. **Playback WebSocket** (`PLAY_WS`): rights before the upgrade (404/403 as plain HTTP),
   after it `PlayMsg::Error`. `Seek` → cancel what is queued (a queue like live's, cleared on
   seek), `Hello` (serial, `origin_ms` = the key fragment's time, `start_ms`), init, then
   fragments in order; across a hole > 1 s between fragments a `Jump`; past the last footage
   `End` (and resume sending if new footage appears while the client is at the end: poll the
   index at most every 2 s **only while a socket is open**). Window: send while the newest
   sent time < `ack.at_ms` + max(6 s, 3 s × rate) (≥ 8× → key frames only). First fragment
   for a seek must leave the server < 50 ms after the message on the bench (read from disk
   on a blocking thread). Audit `view` (thinned by `Ctx::views`) at each seek. Rights checked
   again every 20 s. Ping every 20 s.
4. **`keyframes`**, **`keyframe`**, **`thumb.jpg`** (ffmpeg `-i pipe:0 -frames:v 1 -vf
   scale=W:-2 -f image2 -c:v mjpeg pipe:1` fed the keyframe fMP4, `nice -n 19`; at most 2 at
   once; RAM LRU 32 MiB in `Playback`; `ffmpeg` missing → 501 `not_available`). The cache key
   is (camera, key frame time, width): `t` is snapped to the key frame at or before it.
5. **`view.mp4`**: plan = init + rebuilt fragments of the range (from the key fragment at or
   before `from` to the last fragment starting before `to`); total length known before the
   first byte (the moofs are read once, the plan kept in a small RAM LRU for the Range
   requests that follow); `Range: bytes=a-b` → 206 with `Content-Range`; `ETag` = hash of
   the plan's rows and ends; `If-None-Match` → 304. Streamed in chunks (as `clip.mp4`).
6. **HLS VOD** + **`rec/{rec}.mp4`** (Range over the stored file, only `open = 0` rows or
   the scanned valid length of an open one).
7. **Exports**: `export` rows; `ExportInfo.files` computed at answer time (bytes from the
   plan); zip with `rynas_zip::ZipWriter` (Store) streamed through a pipe; file names from
   `recordings::download_name`. Path traversal: ids are numbers, file paths come from the
   index only and must stay below the recordings root (check `starts_with` after joining,
   reject `..`).
8. Tests: fragments rebuilt from a written file read back with `rynas_mp4::reader::scan`;
   `view.mp4` ranges (whole, `a-b`, `a-`, suffix `-n`, unsatisfiable → 416), ETag/304;
   the WebSocket against fixture files (seek, seek cancel, jump over a hole, end, rate → key
   frames only); VOD playlist text; export zip readable (`unzip -t` not needed: parse the
   central directory in the test).

## Package U: the Timeline screen (web)

Files: everything in `crates/rynas-surveillance-ui` (new files for V4; `lib.rs`, `i18n.rs`,
`style/surveillance.css`, `Cargo.toml` may be edited; `events.rs` replaced by the list view of
the new screen; `player.rs`/`live.rs` only to share helpers or add a "Timeline at this camera"
link from the single view).

One screen (`/surveillance/timeline`, also the rail's Events entry in list view,
`/surveillance/events`), §9.1.3 layout:

- **Header**: range ("Last 24 hours" default, a day), ◀ ▶ day, calendar button, camera filter,
  kinds filter (motion, PIR, line/field, tamper, I/O, other, manual, continuous), "Unreviewed",
  "Locked", Clear; filters sticky in `localStorage` (never change the date or the playhead).
- **Player** (`playback.rs`): MSE over `PLAY_WS` (helpers of `player.rs`: `media_source`,
  `plays`, `codecs`); seek = new serial, drop binaries of older serials, `currentTime` to the
  exact time after the init; Ack every 250 ms; `Jump` → jump the hole (play through events, a
  small toast "→ 16:40 camera"); `End` → "No more footage" + Live button; speeds 0.5, 1, 2, 4,
  8, 16 (≥ 8 key frames only: send `Rate`), smart speed (outside event spans: 8× with a "fast"
  badge; default on for continuous/manual), next/previous event (inside the loaded day
  locally, else `events/next`), frame step (paused, `,`/`.`), ∓10 s / ∓1 min; time readout in
  the NAS zone; download (`view.mp4?download=1`) and lock buttons; **sync 2×2** (`G` or
  selecting 2–4 cameras): one socket per tile on one clock (the first tile leads, the others
  follow within 100 ms by nudging `currentTime`); a click on a tile makes it the single
  player at the same time. Bench hooks on `<video>`: `data-seek-ms` (from the seek to the
  first `requestVideoFrameCallback` after it) and `data-frames`.
- **Timeline** (`timeline.rs` + `lanes.rs`): one lane per camera (rows ~28 px desktop), spans
  coloured by kind (one palette for both themes), density as the height/opacity of 1-minute
  bars, continuous pale, manual outlined with the user's name in the tooltip, gaps hatched,
  locks with a padlock band, unreviewed card dots; **compressed quiet time** (breaks > 10 min
  without footage on the union of the shown lanes drawn as a thin "quiet 2 h 14 min" break;
  toggle "Real time"); zoom day → 6 h → 1 h → 10 min → 1 min (`+`/`-`/`0`, wheel with Ctrl,
  pinch); hour labels from `TimelineDay::hours`; playhead; click = seek; **hover scrub**: a
  floating thumbnail with the time (from `keyframes` slots: WebCodecs `VideoDecoder` on the
  `keyframe` fMP4 → canvas; when WebCodecs is missing or fails, `thumb.jpg?w=160`); drag the
  playhead = key frames while moving (`Seek{keyframes_only}`), exact frame on release; at most
  6 thumbnails in flight, ≤ 200 decoded kept. Click a lane = that camera main, keeping the
  time; Shift-click = add to the 2×2. Range selection `I`/`O` or two handles → Export
  (dialog: cameras, merge into one zip, note → `POST exports`, then download links) and Lock
  (note, expiry: none / 7 / 30 / 90 days).
- **Event list** (`events.rs` rewritten): cards newest first grouped by hour, infinite scroll
  by `next_cursor`, thumbnail `thumb.jpg?t=<start>&w=320` (lazy), kind colour/icon, time,
  duration, camera, padlock, hand + user for manual, bold + dot when unreviewed; click = seek
  to `start` and play; the playing card highlighted and followed; mark reviewed (`R`,
  `Shift+R` all shown), auto-reviewed when played ≥ 50 % or ≥ 5 s.
- **Calendar** (`calendar.rs`): month grid from `timeline/calendar` with the filters, per-day
  24-cell density bar, unreviewed dot (colour of `unreviewed_kind`), hand when manual; days
  without footage dimmed, beyond retention struck out, future disabled; "Last 24 hours",
  "Today", "Yesterday" shortcuts; month ◀ ▶.
- **Shortcuts** (§9.1.3 table, only when focus is not in a field) and the `?` sheet; `Esc`
  closes dialogs/selection; `F` full screen; `V` live; `M` mute (no audio in V4: shown
  disabled). **Deep links** `?cam=<id>&t=<ms>[&to=<ms>]` (a range selects it); "Copy link at
  this time".
- **Layout**: desktop ≥ 1100 px: player + timeline left, list right (360 px); below: player,
  then tabs "Timeline" / "Events (n new)"; 390 px: no horizontal scroll anywhere (timeline
  lanes fit the width; zoom instead of scrolling sideways), controls wrap.
- i18n: every new string in en, it, ru, zh-CN (a V4 table and test like V3's).

## Integrator (lead)

Contracts, migration 6, `audit.rs`, docs, the bench (below), roadmap Status, the review of the
whole diff (Range/ETag, path traversal, per-camera rights, locks vs retention).

## Bench (done-when, port 18744)

`FAKE_SURVEILLANCE=1 FAKE_CAMS=1 tools/ui-audit/start.sh 18744`, 3–4 fake cameras recording
fake motion for a few hours (or recordings generated quickly by a fixture), through rynas-web,
headless chromium with real clicks and keys:

1. Day of 3 cameras drawn < 300 ms after opening (`performance.now()` from navigation to the
   lanes painted), `timeline/day` server time.
2. Seek / event tap → first frame < 200 ms (`data-seek-ms`), next/previous event the same.
3. Scrub thumbnail < 150 ms (new key frame) / < 50 ms (cached).
4. Every shortcut of the table and the calendar driven with real keys/clicks.
5. An exported clip (single and merged zip) plays: `ffprobe` duration and codec.
6. A lock survives a retention run (`keep_days` lowered, retention triggered).
7. `audit` lists the views and the export.
8. UI at 1440 and 390 px with no horizontal scroll; all strings in 4 languages.
9. Idle after a review session: no plugin writes to the recordings folder (`/proc/<pid>/io`
   and the folder's mtimes), no thumbnail file anywhere.
