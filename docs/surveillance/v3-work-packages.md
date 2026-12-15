# Surveillance V3 ("Live"): work packages

Date: 2026-12-15. Milestone V3 of `02-roadmap.md`; design in `01-architecture.md` §5 (prebuffer),
§9 (live paths), §10 (rynas-web WebSocket pass-through, done in V0), §14 (rights); decisions
D-SV-LIVE, D-SV-PREBUF, D-SV-H265, D-SV-MANUAL, D-SV-IDLE, D-SV-PERM. Goal set by the
maintainer: the live view he uses today on his current NAS (4 cameras on the web and the
phone), "perfect, simple and functional".

## Rules for every package

- **Own files only**; "may append" = new items at the end of a file or a marked block, never
  changing or reordering existing ones.
- Code edits with serena (`replace_symbol_body` drops `#[…]` attributes, doc comments and
  `#[component]`: re-add them). New files may be created with any tool.
- Builds, tests, clippy only through `rbuild` (foreground, long timeouts), never cargo/trunk
  locally. Another agent works on backup restore (`crates/rynasd/src/restic_backup*`,
  `rynas-backup*`, `crates/rynas-ui` backup pages): never touch those; a build failing in files
  you do not own → wait a minute and retry. "No space left" on the build box: stop building and
  say so.
- **Idle = no work** (D-SV-IDLE): no viewer and no recording → no session, no timer, no task.
  The live view never writes to a disk (no files, no index rows, logs only at `debug` per
  viewer, `info` only on errors that need the administrator).
- Never a password in a log, a message or an answer. No commercial product names, home
  addresses or camera nicknames in code, docs, UI or tests. Port 18620 holds the
  maintainer's real cameras: never use or stop it.
- Never `pkill -f`/`pgrep -f` (kill by PID). Watch RAM (`free -m`), one chromium at a time.

## Frozen contracts (integrator's; changes only through the integrator, additive)

- `crates/rynas-api-types/src/surveillance.rs`: `LIVE_WS`, `LiveMsg`, `LiveHello`,
  `LiveFallback`, `LiveErrorCode`, `LIVE_HLS`, `CameraHealth::viewers`, `ManualChoice`,
  `ManualRecordInput::choice`, `ManualState::recent`, `MANUAL_RECENT_MAX`.
- `crates/rynas-surveillance/src/ingest/mod.rs`: `Ingest::{watch, unrecord, refresh, viewers,
  stream_error}`, `Lease` (`hub`, `ended()`, `is_ended()`, drop = release), `LIVE_LINGER`
  (10 s). The session of a stream is **one per (camera, role)**, shared by the recorder and
  every viewer.
- `crates/rynas-surveillance/src/live/mod.rs`: `Live` (in `Ctx::live`), `init_segment`,
  `fragment`, `video_config`, `may_watch`, `still_allowed`, `watch`, `has_stream`,
  `configured_codec`.
- `crates/rynas-surveillance/src/api/mod.rs` merges `live::ws::routes()` and
  `live::hls::routes()`; `pipeline.rs` (live-only sessions survive record-mode changes; a
  disabled or deleted camera ends its viewers through `Lease::ended`).

## Live WebSocket (package W)

`GET /api/v1/plugins/surveillance/cameras/{id}/live?stream=sub|main&codecs=h264[,h265]`,
`Upgrade: websocket` (rynas-web passes it through with the session or a device bearer;
`Origin` = `Host` for cookie sessions).

1. **Before the upgrade** (plain HTTP answers): `user_of`, `live::may_watch` (404 / 403). After
   the upgrade every failure is a `LiveMsg::Error` text message, then a close.
2. **Stream choice**: asked = `stream` (default `sub`); `codecs` = the browser's playable
   codecs (default `h264`). Known codec of a stream = the running hub's `params()` codec, else
   `live::configured_codec`. If the asked stream is missing (`!has_stream`) → the other one,
   `fallback: missing`. If its known codec is not in `codecs` and the other stream's is →
   the other one, `fallback: codec`. Neither playable → `Error { unsupported_codec }`. An
   unknown codec is tried: when the first frame shows a codec the client does not play, the
   same rule runs once more with the real codec.
3. **Lease** (`live::watch`), `hub.subscribe()`. Disabled camera → `Error { disabled }`.
4. **First picture**: from the prebuffer, the frames from its **newest key frame** on (never
   wait for the next key frame when one is held). Empty prebuffer (session just started):
   wait for the first key frame on the receiver, at most 10 s → `Error { unavailable,
   message }` with `Ingest::stream_error` when there is one.
5. **Hello**: `LiveMsg::Hello` with `start_ms` = first frame's time (`ticks_to_ms`), `mime`
   from `live::init_segment`, width/height from the params; then the init segment (binary);
   then fragments: **one binary message per frame**, `live::fragment(seq, origin, &[(frame,
   duration)])` with `origin` = the first frame's `time_90k`, `seq` counting from 1. A frame's
   duration is the time to the next frame, so each frame is sent when the next one arrives
   (one frame of delay; the prebuffer burst goes out at once except its newest frame).
   Durations: `next.time_90k − f.time_90k`, clamped to 1..=10 s (a 0 or huge gap uses the last
   good duration, default 3600).
6. **New parameters** (the `Arc<VideoParams>` of a key frame differs and its contents too):
   a new `Hello` + init; the new timeline's origin is that key frame. `HubItem::Lost` →
   `LiveMsg::Lost`, keep the lease, wait for the next key frame (no time limit while the
   lease lives; the session reconnects by itself) → new `Hello`.
7. **Slow clients** (`drop`): the socket is written by its own task through a queue; the
   reader measures the lag = newest frame received − last frame handed to the socket. Lag >
   **1.5 s**, or the hub receiver reporting `Lagged`, or more than **8 MiB** queued → empty
   the queue, send `LiveMsg::Drop { skipped_ms }`, skip frames until the next key frame and
   go on with the **same** origin and sequence (the client sees a gap and jumps it). A queue
   that still cannot drain (8 MiB for 10 s) closes the socket. Memory per viewer is bounded.
   **Acknowledgements** (added after the first bench run: a reader at half speed went 40 s
   without a `drop`, the megabytes of socket and proxy buffers hid it): the client sends
   `LiveClientMsg::Ack { t_ms }` about every 250 ms (decode time of the newest fragment it
   received). Once a client has acked, the lag is newest frame − (origin + `t_ms`): above
   1.5 s → `drop` as above, and after a drop frames resume only at a key frame **and** once
   the acked lag is back under 1 s (the bytes in flight have drained; until then whole GOPs
   are skipped and counted in the next `drop`'s `skipped_ms`). A client that never acks keeps
   the write-side rule only.
8. **Liveness**: a WebSocket ping every 20 s; every ping tick re-checks `live::still_allowed`
   (→ `Error { forbidden }`); `Lease::ended` → `Error { disabled }` and close. The socket
   counts in `ctx.activity` from upgrade to close (as the echo does).
9. Tests (in `ws.rs`): stream choice table; a hub fed with `ingest::tests::frame` frames →
   hello, init, first fragment from the newest key frame (decode time 0), durations; a lagging
   consumer gets `drop` and resumes at a key frame; an upgrade test through the plugin socket
   like `server::tests::echoes_text_and_binary_over_a_websocket` (rights: 403 without `live`).

## LL-HLS (package H)

For Android (Media3) and Safari/iOS; the browser on the web UI uses the WebSocket.
Below `cameras/{id}/hls/{stream}/` (`stream` = `main|sub`, right `live`, no fallback: the
client asks for what it plays), all `GET`:

- `index.m3u8` — LL-HLS media playlist, `#EXT-X-VERSION:9`, `#EXT-X-TARGETDURATION`,
  `#EXT-X-PART-INF:PART-TARGET`, `#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=YES,PART-HOLD-BACK=…`,
  `#EXT-X-MEDIA-SEQUENCE`, `#EXT-X-MAP:URI="init-{gen}.mp4"`, `#EXT-X-PROGRAM-DATE-TIME` per
  segment (NAS clock), `#EXT-X-PART:DURATION,URI="p{msn}.{part}.m4s"[,INDEPENDENT=YES]`,
  `#EXTINF` + `s{msn}.m4s`, `#EXT-X-PRELOAD-HINT:TYPE=PART,URI=…` for the next part;
  `#EXT-X-DISCONTINUITY` + a new MAP after new parameters or a loss. Blocking reload with
  `_HLS_msn` (and `_HLS_part`): answer when that part exists, at most 3 × target duration,
  400 when it is more than two segments ahead. All URIs relative (the proxy prefix varies).
- `init-{gen}.mp4`, `s{msn}.m4s` (a whole segment: its parts concatenated), `p{msn}.{part}.m4s`
  (blocks until the hinted part exists, like the playlist). Unknown or expired → 404.
  `Cache-Control: no-cache` on the playlist, `max-age=60` on segments and parts.
- **Muxer** per (camera, role) while somebody fetches: holds one `Lease` per user who fetched
  in the last 30 s (so `CameraHealth::viewers` counts HLS users); the muxer and its leases go
  30 s after the last request (a timer only while a muxer exists). Segments start at key
  frames (cut at the first key frame after ≥ 1 s), parts every ≈ 0.5 s
  (`PART-TARGET` fixed per muxer: max(0.5 s, 2 frame intervals)); keeps the last 6 segments.
  First segment from the prebuffer's newest key frame, as the WebSocket.
  `live::init_segment` / `live::fragment` build the boxes (decode times from the muxer's
  origin; one `moof`+`mdat` per part).
- Tests: playlist text for a fed muxer (tags, part list, hint, discontinuity), blocking reload
  answered when the part arrives, 404/400 cases, expiry; `ffprobe`/`ffmpeg -i
  http://…/index.m3u8 -t 5 -c copy` against the bench (non-LL players read the playlist too).

## Interface (package U)

Owns `crates/rynas-surveillance-ui/src/live.rs` (rewrite), new `src/player.rs` (the MSE
player), may append to `api.rs`, `i18n.rs`, `cameras.rs` (`RecordControl` grows the smart
list), `camera_page.rs` (a "Watch live" link), `lib.rs` (module line), `Cargo.toml` (web-sys
features), the stylesheet.

- **Player** (`player.rs`): opens `cameras/{id}/live?stream&codecs` with a `WebSocket`
  (`binaryType = arraybuffer`, URL from `location` + the API base, `ws:`/`wss:`); `codecs`
  from `MediaSource.isTypeSupported('video/mp4; codecs="avc1.42E01E"')` and
  `…"hvc1.1.6.L93.B0"`. On `hello`: a new `MediaSource` (or `ManagedMediaSource` where
  `MediaSource` is missing), `addSourceBuffer(mime)` (mode `segments`), append the init and
  every fragment through a small queue (one `appendBuffer` at a time); `<video muted autoplay
  playsinline>`. Live edge: when `buffered.end − currentTime` > 1.5 s jump to `end − 0.2`,
  > 0.6 s play at 1.1×, else 1×; after `drop` (or when `currentTime` lies in no buffered
  range) jump to the start of the newest range. Memory: keep at most ~10 s behind
  `currentTime` (`remove(0, currentTime − 10)` every few seconds). `QuotaExceededError` →
  remove and retry once, then reconnect. `lost` → a "reconnecting" overlay keeping the last
  picture; `error` → a message (`unsupported_codec`, `unavailable`, `disabled`, `forbidden`)
  and, for `unavailable`, a retry with back-off (2, 4, 8 … 30 s). Socket closed unexpectedly
  → retry with the same back-off. **Tab hidden → close the sockets; visible again → reopen**
  (no live work for a hidden page). The `fallback: codec` notice: "Shown in lower quality:
  this browser cannot play the camera's main stream (H.265)". A bench hook: the player sets
  `data-first-frame-ms` (time from `new WebSocket` to the first `requestVideoFrameCallback`)
  and counts frames in `data-frames` on its `<video>` element.
- **Seamless switch**: grid tiles use `sub`, the single view `main`. Switching opens the new
  socket into a second `<video>` stacked under the shown one and swaps them at the new one's
  first frame (the old picture stays until then); then the old socket closes.
- **Live section** (`/surveillance`, single view `/surveillance/live/{id}`): a grid of the
  cameras with `live` (1 column below 700 px, 2 up to 4 cameras, 3 beyond), each tile the
  video, the name, the health badge, a "Recording" badge, a Record button
  (`RecordControl`), a maximise button (→ single). Single view: the main stream large, back
  to the grid (button and Escape), the camera's name, Record control, "Camera settings" link,
  the viewers' count when > 1, the stream's resolution, the fallback notice. Disabled
  cameras: a still placeholder, no socket. Empty states as in V2. No horizontal scroll at
  390 px and 1440 px (tiles shrink; controls wrap).
- **Record control** (all three places: Live tile/single, Cameras list cards, camera page):
  the smart list from `GET cameras/{id}/record` (`recent` first, then 30 min, 1 h, 2 h, 4 h,
  8 h, "Until…" with a time field (today or tomorrow, shown as "until 07:00 tomorrow"),
  "Custom…" (number + minutes/hours), "Until I stop"; no duplicates); `POST` sends `choice`;
  the running state shows who started it and the remaining time (ticking each second while
  shown), Extend (+30 min, or a choice from the same list) and Stop. A recording started in
  the app shows the same way (it is the camera's status).
- `camera_page.rs`: a "Watch live" link to the single view (right `live`).
- i18n: every new string in en, it, ru, zh-CN (`i18n.rs` tests must pass).
- Done when: wasm clippy, trunk build, the bench run below with real clicks.

## Integrator (lead)

Contracts above; `ManualState::recent` (index migration 5 `manual_use(user, camera_id, choice
JSON, uses, last_ms)`, written only on a manual start); the CameraHealth viewer count;
`ingest` lease tests; docs; the bench run and the Status in `02-roadmap.md`.

## Bench (done-when, all on port 18742)

`FAKE_SURVEILLANCE=1 FAKE_CAMS=1 tools/ui-audit/start.sh 18742` (fake cameras' RTSP on
18996: `/main` 720p, `/sub` 360p, H.264, 25 fps, GOP 2 s), 4 cameras added by hand, one with
record mode `off` (live-only session), one recording.

1. First picture < 0.5 s on LAN in headless chromium through rynas-web's proxy
   (`data-first-frame-ms`, `requestVideoFrameCallback`), grid and single.
2. 3 tiles + 1 single for 10 min (extrapolated to 30 min) without growing memory (JS heap
   and the renderer's RSS sampled each minute; the plugin's RSS too).
3. A slow client (a WebSocket reader that stops reading for 5 s) gets `drop` and resumes
   with a key frame; the plugin's RSS does not grow.
4. Live latency: `now − (start_ms + mediaTime)` sampled in the page (< 1 s target).
5. No viewers and no recording → no RTSP session 10 s after the last viewer (`ss`/fakecam
   relay log), no plugin disk writes (`/proc/<pid>/io` `write_bytes`).
6. UI at 1440 and 390 px with no horizontal scroll; Record from a tile, from a card, from the
   single view; a recording started by API shows on all three.
7. `ffmpeg -i http://127.0.0.1:18742/api/v1/plugins/surveillance/cameras/1/hls/sub/index.m3u8`
   (with the session cookie) copies 5 s of video.
