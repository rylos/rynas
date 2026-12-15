# Surveillance plugin — Phase 1 roadmap

Date: 2026-12-13. Milestones end with something testable: unit/integration tests on the
fake-camera bench, the UI driven in headless chromium with real clicks, then a `.deb` from a
release tag installed on the DS920+ and the QNAP. Each closes with the rynas checklist (tests,
clippy, i18n, docs) and builds through `rbuild`. Up to ~10 agents in parallel per milestone;
the work packages below are cut so they touch different modules. Order can change after the
maintainer answers `04-decisions.md`.

Home cameras: **Foscam A** (Foscam FI9831W, polling), **Foscam B** (Foscam FI9805W, polling),
**ABUS** (ABUS TVIP11561, ISAPI alertStream + PIR). From V1 on they are reached through SSH
tunnels via the home NAS; the maintainer types their passwords.

| V | Content | Done when | Bench |
|---|---|---|---|
| **V0** | Package and bench. Crates `rynas-surveillance` (daemon), `rynas-surveillance-ui` (empty shell page), `rynas-mp4` (writer + reader, tested), `rynas-api-types::surveillance`; `.deb` with socket + service units, sysusers, hardening, manifest; SQLite schema + migrations; idle exit with no camera; **rynas-web WebSocket upgrade pass-through** in the plugin proxy (with an echo route); `examples/fakecam.rs` (ISAPI alertStream, ONVIF PullPoint, Foscam getDevState) + mediamtx test stream script | `apt install`/`remove` leave rynas unchanged; idle: no process; RSS measured; WS echo works through rynas-web with session and with a device bearer; `rynas-mp4` output accepted by ffprobe and Chrome MSE | fakecam, headless chromium, DS920+ |
| **V1** | Cameras: add by address or WS-Discovery (multicast + unicast probe, firewall reply hole), ONVIF/ISAPI/Foscam capability read, streams (main/sub, codec, resolution, measured GOP, bitrate), snapshot; credentials through rynasd (sealed, test before save, never returned); event-source auto-selection (§4.2) with override; status page per camera with the **health indicator** (connected, events arriving, last event, last recording, quiet-too-long warning, bitrate, fps, errors); walk test with the last raw event; read-only setup checks (motion off, empty schedule, "notify center" unticked, long GOP, clock offset); per-camera permissions model; rynasd `access.json` and secrets delivery | the three home cameras added by the maintainer; ABUS shows VMD **and PIR** events (or the fallback is documented), Foscam A/Foscam B polling shows motion within ≤ 1.5 s (and the reason why Foscam A never recorded and Foscam B stopped on 2026-12-05 in the current recorder is found); walk test ticks for all three; no password in logs, API answers or the DB (grep); unplugging a camera shows the gap and it recovers alone | fakecam fault scripts, home cameras via tunnels, discovery on the home LAN |
| **V2** | Event recording: RTSP ingest (retina) per stream, StreamHub fan-out, GOP-aligned RAM prebuffer, state machine (pre, post, quiet timeout, merge gap, max clip), fMP4 writer thread, index thread, crash recovery (tail truncate, rebuild from files), `@surveillance` subvolume by rynasd (NOCOW, no snapshots, ACL), retention by days/quota, disk-full guard, continuous mode as an option; **manual recording** API (`POST` start with a duration or open-ended, extend, stop; event type `manual` with the user; D-SV-MANUAL); events list (no player yet: download the file) | a walk test in front of each home camera yields one clip that starts ≥ `pre_s` before the person enters (checked against the burned-in clock on the bench and by eye at home); chatty events merge into one clip; kill -9 mid-event loses ≤ 10 s; **one idle hour: zero plugin disk writes (`fatrace`), disks spin down**; RSS and CPU measured with 3 cameras on the QNAP and the DS920+ | fakecam + mediamtx, home cameras, DS920+, QNAP |
| **V3** | Live: MSE over WebSocket (init + per-frame fragments, `drop`, first frame from prebuffer), grid (sub) and single (main) with seamless switch, H.265 probe and sub-stream fallback with notice, LL-HLS for Android/Safari; **Record button** in live view, on each camera card and in the cameras list (same smart duration list as the app, remaining time, extend/stop; a recording started from the app shows here and vice versa); live permissions; viewer count in status | first picture < 0.5 s on LAN in Chrome and Firefox, glass-to-glass latency measured (< 1 s target); 3 tiles + 1 maximised for 30 min without growing memory; works through the web access proxy from outside; slow client gets `drop`, not a frozen stream | headless chromium (frames counted via `requestVideoFrameCallback`), home cameras, DS920+, QNAP |
| **V4** | Timeline and playback, one screen (D-SV-PLAYNAV, `01-architecture.md` §9.1): player + horizontal timeline with one lane per camera + event list beside it; default "last 24 hours"; event clips coloured by kind with activity density, continuous segments pale, **manual recordings** outlined with who started them, gaps with their reason, locks; **compressed quiet time** (toggle to real time); hover/drag scrub with key frame thumbnails decoded by the browser (WebCodecs) and a lazy cached server JPEG fallback; next/previous (unreviewed) event across days, play-through-events, smart speed (quiet parts at 8×), speeds 0.5–16× (key frames only above 4×); month calendar with per-day density, unreviewed dots, manual marks, following the filters; sticky filters (cameras, kinds, manual, continuous, unreviewed, locked); reviewed state per user; synced 2×2 view keeping the time; keyboard shortcuts with a `?` sheet; deep links `?cam&t[&to]`; API `timeline/calendar`, `timeline/day`, `events` (cursor), `events/next`, `events/review`, snapshot sizes, `keyframes`/`keyframe`/`thumb.jpg`, MSE playback WebSocket with seek cancel, `view.mp4` (Range, ETag), HLS VOD from byte ranges; export from a range (I/O or handles: remux, merge cameras, share link, optional ffmpeg watermark), locks with note and expiry, audit of views/exports/deletes | the §9.1.8 targets met on the QNAP (day of 3 cameras drawn < 300 ms, each seek or event tap < 200 ms to the first frame, scrub thumbnail < 150 ms); every shortcut and the calendar driven with real clicks and keys in headless chromium; an exported clip plays in VLC and a phone; locked clips survive a retention run; audit lists who watched and exported; idle hour after a review session: no writes to the recordings volume | headless chromium (frame timing via `requestVideoFrameCallback`), DS920+, QNAP |
| **V5** | Events, alerts, integrations: review items (merged events; the per-user reviewed state and filters arrive with the V4 timeline), per-day/week counts, zones of interest from the camera where it supports them (ISAPI/ONVIF analytics regions shown and filtered), rules (trigger, camera, schedule, "N in T", cooldown) → rynas-notify (category `surveillance`, device push routed by `alerts` right), snooze presets, notification history with "send again", optional camera push (D-SV-PUSH), MQTT with Home Assistant discovery (D-SV-MQTT), webhooks in | a motion on ABUS reaches ntfy/e-mail and the management app's push within 3 s with the camera name; a flood of 20 events gives one push; HA shows the three motion sensors and the snapshot, and switching the mode from HA works; snooze silences one camera for 20 min | fakecam event floods, home cameras, a test HA + Mosquitto in Docker on the DS920+ |
| **V6** | **RyNAS Surveillance** Android app (`rynas-apk`, module `:surveillance` on `:common`): pairing, live grid and single (LL-HLS, later WS fMP4 DataSource), timeline and playback as on the web (D-SV-PLAYNAV, §9.1.5): player on top, **vertical timeline** (now at the top, fixed playhead, fling scrub with key frames, Media3 scrubbing mode) and events list as two swipeable views, compressed quiet time, gestures (pinch/double-tap zoom, double-tap ∓10 s, long-press 2×, swipe for previous/next event and day, swipe down to live), landscape mini scrubber with event ticks, 2×2 synced grid, calendar with density, sticky filters, download (MediaStore) and share link from a card or a range, App Links for `?cam&t`, thumbnail/day-summary cache for slow links, **manual recording in two taps** (camera → Record → duration preset, countdown, extend/stop, also from the live view and a quick-settings tile/widget), push that opens playback at the event minus pre-roll, snapshot in the notification, app lock; download card in the web UI (fixed release `android-surveillance`, as Photos) | from a push on the phone to the clip playing in ≤ 2 s on LAN; scrubbing a day of 3 cameras with the thumb shows a picture under the playhead within 150 ms (LAN) and settles on the exact frame < 200 ms after the fling stops; live grid of 3 cameras smooth on a mid-range phone; works remotely through web access / Tailscale | the maintainer's phone, DS920+ |
| **V7** | Modes and comfort: modes Home/Away/Night (per camera: record, notify, privacy = stop streaming) switched by hand, schedule, app presence (first in / last out across family phones) or HA; recording/notification schedules per camera (week grid as elsewhere in rynas); dashboard widget (cameras online, last events, snapshot); import from a Frigate configuration (YAML: cameras, stream URLs, record/retain settings) and from the previous NAS recorder's camera configuration (camera table: model, ports, paths, pre/post, retention; read-only, same idea as the Photos import); credentials found in either go straight to rynasd's sealing, never shown | leaving home with the phone switches to Away and pushes start; coming back stops them; a Frigate config and the home NAS recorder's configuration each import the three cameras without retyping URLs or settings; widget on the rynas dashboard | phones, DS920+, QNAP |
| **V8** | Optional analysis (off by default, off below 3 GB): **(a)** NAS motion for cameras without events (openh264 for H.264 sub-streams, ffmpeg pipe for H.265; luma EMA diff, masks, hysteresis); **(b)** object/person recognition on event key frames only (tract ONNX, small model downloaded with pinned SHA-256), "confirmed" alerts, filter by person/vehicle; later search over event snapshots | person confirmation cuts false pushes on the home cameras (measured over a week); CPU per event measured on the J1800; with V8 off, nothing changes in RSS or CPU | home cameras, DS920+, QNAP |

## Work packages per milestone (for parallel agents)

Typical split, each package in its own module with its own tests:

- V0: (1) packaging + units + sysusers; (2) rynas-web WS pass-through; (3) `rynas-mp4` writer;
  (4) `rynas-mp4` reader/fragment index; (5) schema + migrations + API types; (6) fakecam;
  (7) UI shell page + i18n.
- V1: (1) WS-Discovery + firewall hole; (2) ONVIF client (device, media, PullPoint);
  (3) ISAPI alertStream; (4) Foscam CGI + polling; (5) rynasd secrets + access.json;
  (6) camera CRUD API + permissions; (7) camera list/add UI; (8) status/walk-test UI.
- V2: (1) retina ingest + StreamHub; (2) prebuffer; (3) state machine; (4) writer thread +
  recovery; (5) index thread; (6) retention + disk-full guard; (7) rynasd subvolume;
  (8) events list UI.
- V3 (as done, `v3-work-packages.md`): (W) live WebSocket; (H) LL-HLS; (U) player, live grid
  and single view, record control; integrator: shared sessions, contracts, smart list.
- V4: (1) day/calendar summaries + per-day totals + `events`/`events/next`/review API;
  (2) key frame index, `keyframe` fMP4 and `thumb.jpg` fallback with its cache; (3) MSE playback
  WebSocket (seek cancel, rate, key frames only) shared with live; (4) `view.mp4` + HLS VOD;
  (5) export tasks + locks + audit; (6) timeline component (lanes, compressed quiet time,
  density, zoom, scrub thumbnails via WebCodecs); (7) player, play-through, smart speed, sync
  2×2, shortcuts; (8) event list, calendar, filters, review UI; (9) headless tests + timing
  harness.
- V6 (timeline part): (1) day/calendar client + cache in `:surveillance`; (2) vertical timeline
  view and gestures; (3) Media3 player with scrubbing mode, MediaCodec key frame thumbnails;
  (4) events list, filters, calendar; (5) download/share/lock, App Links, push → moment.
- Later milestones split the same way: server, rynasd, UI, app, tests.

## Status

**V0, package and shell (2026-12-13, not released yet):**

- `rynas-api-types::surveillance`: `PLUGIN_ID`, `PLUGIN_USER`, `WS_ECHO`, `SurveillanceStatus`,
  placeholders `CameraSummary`/`CameraList`/`CameraState`/`EventDriver`; `sections::SURVEILLANCE`.
- `crates/rynas-surveillance`: `rynas-surveillanced` (socket activation, peer-checked Unix socket,
  `x-rynas-user`), `GET status`, `GET ws/echo` (WebSocket echo of text and binary), index
  `surv.db` schema 1 (§4.1 and §7 tables, global defaults row + per-camera overrides; modes,
  schedules and rules left to V5/V7), idle exit after 120 s only while no camera is enabled.
- `crates/rynas-surveillance-ui`: `<rynas-surveillance>` with the rail (Live, Timeline, Events,
  Cameras, Settings) and the empty state, en/it/ru/zh-CN.
- Shell: `/surveillance` page (bare, like Photos), navigation entry and palette entry shown with
  the section, sidebar default after Photos; rynas-web adds the section when the plugin has an
  interface. rynasd: `surveillance_plugin.rs` (installed check, 409 `plugin_not_installed`).
- Packaging: `packaging/surveillance/` (socket, hardened service with `Restart=on-failure`,
  sysusers, manifest, postinst/postrm), `rynas-surveillance` .deb from `build-deb.sh`, release
  artifact and apt index; bench `FAKE_SURVEILLANCE=1 tools/ui-audit/start.sh`.
- Not yet: install from Apps and plugins, `.deb` install/remove on hardware, RSS on the NAS.

**V2, event recording (2026-12-15, not released yet; packages in `v2-work-packages.md`):**

- Ingest (`src/ingest/`): one RTSP session per recorded stream (retina, credentials from rynasd,
  session kept while address and login are unchanged), `StreamHub` fan-out with a RAM prebuffer
  of whole GOPs (pre-roll + 3 s slack, 48 MiB cap), NAS-clock timestamps with re-anchoring when
  the camera clock drifts more than 2 s.
- Recorder (`src/record/`): state machine (pre, post, quiet timeout, merge gap, max clip);
  level sources (Foscam poll, ONVIF pull/push) hold the clip until their end event (10 min cap),
  pulse sources end after the quiet timeout; fMP4 writer thread (fragments ≤ 3 s, a clip's files
  share one time origin and join on download), index thread, crash recovery (tail truncated to
  the last whole fragment, rows rebuilt from files), retention by days or quota, disk-full guard,
  continuous mode as an option, manual recording (`cameras/{id}/record`: start with a duration or
  open-ended, extend, stop; cause `manual` with the user).
- API: `events` (paged list of clips), `events/{id}`, `events/{id}/clip.mp4` (streamed download),
  `storage`; camera status carries the recorder state and prebuffer. Deleting a camera deletes
  its recordings.
- rynasd: `@surveillance` subvolume on the chosen volume (NOCOW, outside snapshots, ACL for the
  plugin user, `ReadWritePaths` drop-in restored at start), `storage.json` for the plugin;
  rynas-web forwards the storage calls.
- UI: Events section (list, filters, download), Record buttons and a Recording card on the camera
  page, storage panel and notice, en/it/ru/zh-CN.
- Bench (fakecam motion, port 18740): pre-roll 6–7 s before the motion command (checked on the
  burned-in clock), two events 6 s apart merged into one clip, a 40 s held motion recorded as one
  clip, kill -9 while recording lost nothing that was written (recovered clip ends 1 s after the
  kill), a 15 s manual recording yields one 27 s clip, downloads play (ffprobe h264); 5 idle
  minutes with zero plugin `write_bytes`.
- Not yet (needs the real cameras): walk test in front of each home camera, one idle hour with
  `fatrace` and disks spinning down on the DS920+, RSS and CPU with 3 cameras on the QNAP and the
  DS920+, `.deb` install with the subvolume on hardware. `@surveillance` should also be added to
  the restic backup skip list.

**V3, live (2026-12-15, not released yet; packages in `v3-work-packages.md`):**

- Shared sessions (`ingest`): one RTSP session per camera stream for the recorder and every
  viewer (`Ingest::watch` leases); a stream nobody records starts with its first viewer and
  stops 10 s after the last; cameras with record mode `off` are live-only. Disabling or
  deleting a camera ends its viewers.
- MSE over WebSocket (`cameras/{id}/live?stream&codecs`, right `live`): hello + init + one
  fragment per frame from the prebuffer's newest key frame; stream choice with the H.265 →
  sub-stream fallback (`fallback: codec|missing`); client acknowledgements every 250 ms and
  `drop` when more than 1.5 s behind (resume at a key frame once the bytes in flight drained,
  or after 3 s of silence); ping and rights re-check every 20 s; never a disk write.
- LL-HLS (`cameras/{id}/hls/{stream}/index.m3u8`, parts ≈ 0.5 s, blocking reloads, preload
  hints, discontinuities after a loss) for Android and Safari; one muxer per watched stream
  while somebody fetches, HLS users counted as viewers.
- `CameraHealth::viewers`; manual recording's smart list (`ManualState::recent`, index
  migration 5 `manual_use`, written only when a recording starts; `ManualRecordInput::choice`).
- UI: Live grid (sub stream; 1 column below 700 px) and single view `/surveillance/live/{id}`
  (main stream, Escape back), switch without a black frame, latency kept near 0.3 s (1.1×
  catch-up, jump when > 1.5 s), 10 s of buffer kept, sockets closed while the tab is hidden,
  reconnect with back-off, fallback notice; Record control on tiles, single view, camera
  cards and the camera page (recent choices, 30 min–8 h, "Until…" a time, "Custom…", "Until I
  stop"; who started it, a per-second countdown, Extend, change end, Stop); "Watch live" on
  the camera page; en/it/ru/zh-CN.
- Bench (port 18742, fake cameras H.264 720p main / 360p sub, 25 fps, GOP 2 s, through
  rynas-web's proxy, headless chromium, real clicks): first picture 20–80 ms in the
  grid and 26–44 ms in the single view (`requestVideoFrameCallback`), first fragment 25 ms over
  the socket; screen vs. the encoder's burned-in clock 0.4–0.9 s (bench clock, see "Open");
  single ↔ grid 6 rounds without a frozen video; slow client (ack at 12.5 fps of 25) gets `drop`
  at 4.6 s and resumes 4 times in 20 s; 10 min soak with 4 tiles + 1 single view in two windows:
  JS heap 3–5 MB flat, renderers 760–800 MB flat, plugin RSS 25 MB, plugin `write_bytes` 4 KiB
  for the whole run (no disk writes from live), 0 drops, buffer capped at 9–13 s — flat, so 30
  min extrapolated the same; LL-HLS through the proxy read by ffmpeg (5.000 s, 125 frames); no
  horizontal scroll at 1440 and 390 px including the record menu; tests 177 surveillance + 19 UI.
  The 4 tiles count 15–25 presented fps in the hidden window while the server sends 26 fps
  (headless compositing).
- Found and fixed on the bench: buffers between plugin and browser hide a slow reader (40 s at
  half speed without `drop`) → client acknowledgements; the first acknowledgement of a burst
  caused a `drop` that never resumed (a video froze after the 2nd–4th open) → ack floor at
  each hello and a 3 s resume.
- Not yet (needs the real cameras or hardware): first picture and latency on the home cameras
  over the SSH tunnels and through the web access proxy from outside; Firefox; Safari/iOS and
  Android with the LL-HLS (Media3 in V6); the H.265 fallback against a real H.265 camera; RSS
  and CPU per viewer on the QNAP and the DS920+; how many RTSP sessions each home camera
  allows (the shared session keeps it at one per stream).
- Review and fixes (2026-12-15, bench on port 18743): frame times were anchored at a session's
  first frame, so a camera (or the bench relay) sending its buffered GOP on connect put NAS
  times up to a GOP ahead (V2's 6–7 s pre-roll for 5 s) → the anchor is now the least-delayed
  frame (smallest receive time − RTP elapsed; the burst frames take their receive times, a time
  is never after its receipt), tested with a burst-then-real-time source; on the bench the
  NAS times now sit at a constant −0.26 s from the burned-in clock (the encoder's own start
  offset) and three motion clips start 4.9, 4.9 and 6.0 s before the trigger on the burned-in
  clock (5 s pre-roll from the key frame at or before it, GOP 2 s). A stream back after a loss
  (or with new parameters) is shown on a second `<video>` under the old picture and swapped at
  its first frame: relay stopped 4 s and restarted, 500 samples of the shown picture, none
  blank or dark. LL-HLS: segments only at key frames, `TARGETDURATION` from the GOP (the hub's,
  else the first segment's: the playlist waits for it; up to 12 s, longer GOPs cut at the
  target); a disabled camera answers 404 "the camera is disabled" (was 409, which players
  retry). Ingest: a session whose linger ends, or a stream no longer recorded, is stopped
  under the holds lock (a viewer arriving at that moment got the hub being stopped and froze).
  First picture 65–71 ms (grid, 1440 px) and 20–49 ms (390 px), single view's main stream on
  screen 135 ms after the click; no horizontal scroll at 1440 and 390 px (grid, single, record
  menu).

**V4, timeline and playback (2026-12-15, not released yet; packages in `v4-work-packages.md`):**

- Index migration 6: `event_pulse` (the motion pulses of a clip, at most 5000, for the density
  bars), `lock.created_ms`, `audit`, `export`, indexes for the per-user reviewed state.
- API (rights per camera: none → 404, without the specific right → 403): `timeline/day`
  (`day=YYYY-MM-DD` in the NAS time zone or `from&to`; lanes with spans by footage kind, gaps
  with their reason, density, hour marks across DST, the clips with the user's reviewed state,
  the locks; ETag/304), `timeline/calendar?month=`, `events` (filters, `cursor`,
  `next_cursor`), `events/next` (across days), `events/review` (ids or a range, per user),
  `DELETE events/{id}`, `locks` (note, expiry; locked files are skipped by retention, checked
  again under the index mutex just before a delete), `exports` (a record of a range, the files
  are rebuilt from the recordings on each download: per camera `.mp4` or one zip, no copies),
  `audit` (admin; views thinned to one per user and camera per 10 min, pruned after 400 days).
  Playback: `cameras/{id}/play` (MSE over WebSocket, seek with serial and cancel, rate 0.5–16×,
  key frames only above 4×, acknowledgements, rights re-checked while open), `keyframes`,
  `keyframe` (one key frame as a tiny fMP4), `thumb.jpg` (ffmpeg, RAM LRU only), `view.mp4`
  (range rebuilt as one fragmented MP4, Range/206/416, ETag/304, `download=1` needs `export`),
  `vod.m3u8` + `rec/{id}.mp4` (HLS VOD from byte ranges).
- UI (`/surveillance/timeline`): player over horizontal lanes (one per camera, kinds coloured,
  manual outlined, continuous pale, gaps hatched, locks marked), quiet time compressed (toggle
  "real time"), zoom full range … 1 min, scrub thumbnails decoded by WebCodecs with the JPEG
  fallback, I/O selection, export and lock dialogs, copy link to the time (`?cam&t[&to]`),
  2×2 synced view, smart speed, event list (tab on narrow screens, mark reviewed, "mark all"),
  month calendar with density, unreviewed dots and manual marks, sticky filters, shortcut
  sheet (`?`); en/it/ru/zh-CN.
- Bench (port 18744, 3 fake cameras H.264 720p, a cloned day of 336 clips, pc-work AMD Ryzen 7
  1800X 32 GB, headless chromium through rynas-web's proxy, real clicks and keys):
  `timeline/day` 7 ms (304 in 3 ms), calendar 1 ms, `events` 0.8 ms, `keyframe` 1.1 ms,
  `thumb.jpg` 148 ms first / 0.7 ms cached; day of 3 cameras drawn 22–25 ms after mount,
  ~306 ms from navigation including the wasm load (deep link), 45–55 ms switching day from the
  calendar; event tap to first frame 23–40 ms (`requestVideoFrameCallback`); scrub thumbnail
  10–34 ms new, 4–5 ms cached (WebCodecs); 42 shortcuts driven, all with the expected effect
  (M is off: no audio yet); exported zip and `view.mp4` read by ffprobe (h264 1280×720, 17.2 s);
  a locked clip survived a retention run with `keep_days` 1 (38 other files of that camera
  deleted, the one under the lock kept); audit shows view, download, export and lock; no
  horizontal scroll at 1440 and 390 px (open, calendar, end of the run); after the session
  the plugin wrote 0 bytes in 10 idle minutes and no file changed (thumbnails only in RAM).
- Found and fixed on the bench: a `>` in a `view!` attribute leaked text into the page;
  Esc did not leave full screen; scrub thumbnails showed footage from hours before over quiet
  time and were measured from the first hover → only a key frame within two slots, slots every
  6 px; ← into a gap jumped forward again (the seek plays from the next footage) → it goes to
  the end of the footage before; on narrow screens an event tap now brings the player into view.
- Deferred: audio in playback and exports (M shortcut off); clocks other than 90 kHz;
  `GET exports` lists the last 50; a resolution change ends a `view.mp4` or an export at that
  point; export share link, progress and watermark; touch pinch-zoom and month swipe;
  play-through into another camera's next event; thumbnails along the bar at 1 h zoom; Cache
  API and slow-link halving for thumbnails; long-press to mark unreviewed; the "N min left"
  chip of a manual recording and its user in the lane tooltip.
- Not yet (needs the real cameras or hardware): the §9.1.8 timings on the QNAP and the DS920+,
  an exported clip in VLC and on a phone, one idle hour with `fatrace` on the DS920+ after a
  review session, Firefox and Safari.

**V5, events, alerts, integrations (2026-12-15, not released yet; packages in `v5-work-packages.md`):**

- Index migration 8: `alert_rule`, `alert` (history with state, snapshot, suppressed count,
  recipients, resent), `snooze`, `webhook` (token hash only); MQTT settings in `meta`.
- Plugin: rules with checks, a pure evaluator (kinds, cameras, schedule across midnight in the
  NAS zone, "N in T", cooldown per rule and camera, suppressed count), recipients from the
  audience ∩ `alerts` right − snoozes, snooze presets (20 min, 1/2/4/8 h, rest of the day; for
  everyone by administrators), history (rights-filtered, paged, pruned at insert), "send
  again", snapshots (camera picture or prebuffer key frame, 0600), per-day/week counts (DST
  safe), the root-only alerts feed, the default rule with the first camera; MQTT client with
  HA discovery (motion, snapshot, record mode, last event; record mode from HA), webhooks in.
- rynasd: feed reader → rynas-notify (category `surveillance`, opt-in, quiet unless the rule
  says notify) and direct device push with the payload's `surveillance` part; the MQTT
  password sealed and delivered; the plugin started at boot when it is stopped. rynas-web: the
  public webhook route (no session) and the MQTT secret route.
- UI: Alerts section (history with snapshot, open in the timeline, send again; rules dialog;
  snoozes), Snooze menu on Live tiles, the camera page and history items, counts above Events
  (14 days / 12 weeks), MQTT / Home Assistant and Webhooks cards in Settings; en/it/ru/zh-CN.
- Bench (port 18747, 3 fake cameras, rynasd `--dry-system`, real feed and notify engine, no
  real targets): fake motion → stored notification in 325–400 ms (417 ms seen by the API
  poll) with camera name, kind and timeline link, snapshot 19 KB JPEG; a flood of 20 motion
  pulses → 1 alert, 19 suppressed, 1 notification; a 20-minute snooze by both administrators
  on one camera → that alert `snoozed`, nothing sent, the other cameras still alert; a user
  without the right gets 404 on the snapshot and an empty history; MQTT against a mosquitto 2
  container: 4 retained configs per camera, motion ON/OFF, event and snapshot, a rename
  re-published at once, `record_mode/set continuous` from the broker applied to the camera;
  idle 170 s with MQTT connected: 0 bytes written by the plugin. UI at 1440 and 390 px
  without horizontal scroll (Alerts, Live, camera page, Events, Settings, dialogs open).
- Review (2026-12-15): camera problems as alerts through the same rules, recipients, snoozes,
  history, feed and push (`AlertRuleInput.events/problems/offline_min`, `AlertProblem`,
  migration 9 `alert.problem`, codes `surveillance.offline`/`.online`/`.disk_full`): a camera
  whose stream and event source are both down for `offline_min` (default 10) minutes alerts
  once, and once more when it is back; a recorder stopped by the disk-full guard alerts once;
  episodes that alerted survive a plugin restart (`meta` `alerts.problems`); a second default
  rule "Camera problems" (administrators, push) with the first camera or at the start of an
  older index. The public webhook route takes at most 30 calls/s in all (429, `Retry-After`)
  before anything reaches the plugin. A snooze ending on another day shows the day ("Wed 16
  Dec, 00:00"). The rule dialog refuses a rule without push and other targets (the server
  did). rynasd's feed reader on the bench (`--dry-system`) looks for a restarted plugin again
  every 5 s instead of waiting for a unit start that never comes there.
  Bench (18748, headless chromium): rule dialog with the new "What sends an alert" part at
  1440/390 px, no horizontal scroll, it/ru/zh-CN without raw keys; a rest-of-day snooze reads
  "until Wed, Dec 16, 12:00 AM"; a fake camera stopped with the rule at 1 minute gave one
  offline alert after 81 s (none more in the next 60 s) and one back-online alert when it came
  back, each to the two administrators only, as `surveillance.offline`/`.online`.
- Recordings space (maintainer's decisions of 2026-12-15, D-SV-SPACE-*; not released yet):
  migration 10 (`recording.folder_id`, `limit_action` and `folder_id` settings,
  `camera.removed_ms`); several recordings folders (rynasd state and run file with `folders`,
  automatic migration of the single folder to folder 1, drop-in with every folder, routes to
  add, limit and remove folders; the plugin reads every folder for playback and exports);
  per-folder margin (percent or GB, default 10 %) and optional cap with oldest-first rotation
  and a `rotation` alert once per episode; per-camera `limit_action` delete or stop with a
  `limit_reached` alert; the cleanup at start, daily and after changes, also for stopped,
  offline and removed cameras; deleting a camera keeps or deletes its recordings (removed
  cameras browsable in the timeline); the default "Camera problems" rule of an older index
  gets the two new problems once. UI: Settings > Recordings location lists the folders
  (volume, space, recordings, margin, cap, cameras, last rotation), adds and removes them and
  changes limits; camera settings get "Recordings folder" and "At the camera's limit"; the
  remove-camera dialog asks keep or delete; the alert rule dialog has the two problems;
  rynas notification titles `surveillance.rotation` and `.limit_reached`; en/it/ru/zh-CN.
- Camera restart (maintainer's decision of 2026-12-15, D-SV-RESTART; not released yet):
  migration 11 (`camera.auto_restart` on for every camera, `camera.restart` JSON state);
  `drivers::reboot` (ONVIF `SystemReboot`, ISAPI `PUT /ISAPI/System/reboot`, Foscam CGI
  `rebootSystem`), `POST cameras/{id}/restart` (manage right, audit `restart`), the automatic
  restart in `src/restart.rs` on the problems' watch tick (control interface answering, video
  missing 10 min, at most once every 6 h, spacing kept in the index before the command goes,
  outcome waited for, pause after a restart that did not help), alerts `camera_restarted` and
  `restart_failed` (default "Camera problems" rule, older indexes get it once; rynasd codes
  `surveillance.camera_restarted` / `.restart_failed`). UI: "Restart" card on the camera page
  (last restart with time, user or automatic, outcome, pause; button with confirmation or the
  reason it is off), "Restart automatically" in camera settings, the problem in the alert rule
  dialog; en/it/ru/zh-CN. Bench knobs `--test-restart-timers` and the fakecam quirk `rtspdead`.
  Not yet: the rynas notification titles of the two codes (rynas-ui), a restart of a real
  camera through rynas.
- Deferred: camera push (D-SV-PUSH: inbound listener, firewall row, camera writes); zones of
  interest from the camera (needs real-camera fixtures); snapshots attached to e-mail and ntfy;
  "events lost" (event source down, stream up) as an alert.
- Not yet (needs the real cameras or hardware): the 3 s path to a real phone through the push
  service, a real Home Assistant, one idle hour with `fatrace` on the DS920+.
