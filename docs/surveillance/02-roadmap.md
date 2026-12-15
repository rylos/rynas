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
