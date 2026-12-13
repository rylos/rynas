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
| **V4** | Timeline and playback: per-day calendar, horizontal timeline with event markers by type and thumbnails, next/previous event, skip quiet periods, synced multi-camera playback, `view.mp4` (Range, ETag), HLS VOD from byte ranges, speed 0.5–4×; export (remux, merge clips, optional ffmpeg watermark), locks with note and expiry, audit of views/exports/deletes | scrubbing a day of 3 cameras answers each seek < 200 ms on the QNAP; an exported clip plays in VLC and a phone; locked clips survive a retention run; audit lists who watched and exported | headless chromium, DS920+, QNAP |
| **V5** | Events, alerts, integrations: review items (merged events, reviewed per user), event filters and per-day/week counts, zones of interest from the camera where it supports them (ISAPI/ONVIF analytics regions shown and filtered), rules (trigger, camera, schedule, "N in T", cooldown) → rynas-notify (category `surveillance`, device push routed by `alerts` right), snooze presets, notification history with "send again", optional camera push (D-SV-PUSH), MQTT with Home Assistant discovery (D-SV-MQTT), webhooks in | a motion on ABUS reaches ntfy/e-mail and the management app's push within 3 s with the camera name; a flood of 20 events gives one push; HA shows the three motion sensors and the snapshot, and switching the mode from HA works; snooze silences one camera for 20 min | fakecam event floods, home cameras, a test HA + Mosquitto in Docker on the DS920+ |
| **V6** | **RyNAS Surveillance** Android app (`rynas-apk`, module `:surveillance` on `:common`): pairing, live grid and single (LL-HLS, later WS fMP4 DataSource), timeline and playback (HLS VOD, Media3), events list, **manual recording in two taps** (camera → Record → duration preset, countdown, extend/stop, also from the live view and a quick-settings tile/widget), push that opens playback at the event minus pre-roll, snapshot in the notification, app lock; download card in the web UI (fixed release `android-surveillance`, as Photos) | from a push on the phone to the clip playing in ≤ 2 s on LAN; live grid of 3 cameras smooth on a mid-range phone; works remotely through web access / Tailscale | the maintainer's phone, DS920+ |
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
