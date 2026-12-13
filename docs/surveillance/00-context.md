# Surveillance plugin — Phase 0: context and goals

Date: 2026-12-13. Status: design draft, no code. Internal name: `rynas-surveillance`; the UI
calls it **Surveillance**; the phone app is **RyNAS Surveillance**. Decisions are D-SV-* in
`04-decisions.md`; research in `research/` (`commercial.md`, `open-source-and-rust.md`,
`cameras-and-events.md`). Model followed: the Photos plugin (`../photos/`).

## Why

- The catalogue keeps Frigate (Docker) for whoever wants NAS-side object detection on every
  frame. It decodes video continuously, writes 10 s cache segments all the time and does not
  fit next to Samba and the rest on 2–4 GB machines with sleeping disks.
- What a home or small office needs most is simpler and cheaper: **record when the camera
  says something happened**, find it fast, get a push that opens the exact moment, watch live
  from the browser and the phone. The market went the same way: Synology removed its own
  motion detection in Surveillance Station 9.2, UniFi takes only camera motion from
  third-party cameras, QNAP caps NVR motion at 2 channels (`research/commercial.md` §8).
- One identity and one permission model: rynas users and groups, paired devices, rynas
  notifications and push, no second account system, no licences.

## Users

| Who | What they do |
|---|---|
| Administrator (the maintainer at home; the IT person in an office) | adds cameras, enters their passwords, sets recording, retention, modes and who sees what |
| Family member / colleague with rights on some cameras | live view, timeline, events, push on the phone, export a clip |
| Home Assistant (machine user) | motion/state entities and snapshots, mode switching (MQTT) |

## Constraints set by the maintainer

| Topic | Constraint |
|---|---|
| Form | native Rust plugin, own `.deb`, daemon behind rynas-web like Photos; Frigate stays in the catalogue |
| Speed | "ultra fast": opt-level 3; live first frame < 0.5 s on LAN; timeline answers in milliseconds |
| Recording default | **event-only**, events detected **by the cameras** (as Home Assistant does today at home) |
| Recognition | object/person recognition optional, **last milestone** |
| First cameras | Foscam FI9831W (Foscam A), Foscam FI9805W (Foscam B), ABUS TVIP11561 Hikvision-made (ABUS): `research/cameras-and-events.md` |
| Secrets | camera passwords typed by the maintainer into the plugin, sealed like every rynas secret; the developer never handles them |
| Targets | QNAP J1800 2 GB (must work), DS920+ J4125 4 GB, DS923+ R1600 (no iGPU) |
| Rest | idle low power: no periodic disk work; disks spin down between events (RAM prebuffer) |
| Generic | plain Debian; nothing Synology-specific |
| Neutral product | no commercial product names in UI texts, code or commits (research documents may) |
| Licences | permissive only in the binary; GPL tools only as separate programs (ffmpeg subprocess) |
| Process | milestones V0–V8 (`02-roadmap.md`), up to ~10 agents in parallel per milestone; each ends testable: headless browser with real clicks, then DS920+ and QNAP |
| Phone | own Android app "RyNAS Surveillance", a Gradle module `:surveillance` in `rynas-apk`, like `:photos` |

## What the best systems do that we must match or beat

Ranked by daily impact (`research/commercial.md` §9). "Beat" = where we aim above them.

1. **A timeline that answers "what happened?" in seconds**: event markers by type, thumbnails
   while scrubbing, next/previous event, skip quiet periods. *Beat*: thumbnails are camera
   snapshots or stored key frames, no decoding at record time; any range plays at once
   because playback is built from byte ranges of the stored fragments.
2. **Push that opens the exact moment** (event start minus pre-roll), with snapshot, plus a
   notification history with "send again to test".
3. **Home/away modes** switched by hand, schedule or the phone's presence, changing
   recording and notifications of every camera at once; snooze presets.
4. **Instant live view**: sub-stream in grids, main when maximised, seamless switch. *Beat*:
   first frame from the RAM prebuffer (no wait for a key frame), MSE over WebSocket
   (~0.5 s) where others show 5–15 s; WebRTC later.
5. **One-screen onboarding**: discovery, one credential set for many cameras, streams and
   event capability read and tested live ("move in front of the camera" → tick). *Beat*:
   streams can be changed later without re-adding the camera; lock-out protection.
6. **Event-only recording that feels complete**: pre-roll from RAM, post-roll extended by new
   events, merged events, maximum clip length.
7. **Retention with a budget**: per camera days and quota, projected days from the measured
   bitrate, disk-full guard.
8. **Protect, export, share**: lock clips, MP4 export by remux, share links (rynas has them).
9. **Visible event health**: per camera subscription state, last event, bitrate, fps,
   "events lost since …", last recording. Hidden event failures are the most common
   complaint, and they happen at home today: in the current recorder Foscam A never recorded and
   Foscam B stopped on 2026-12-05 unnoticed (`research/cameras-and-events.md`, Appendix).
10. **Integrations**: Home Assistant via MQTT discovery, webhooks.

What we avoid: licences and paywalls, proprietary containers (we keep MP4 on disk),
continuous decoding by default, relays with latency.

## Non-goals (phase 1)

- Continuous decoding, NAS motion detection or object recognition in the default path
  (V8, optional).
- 24/7 recording as the default (offered per camera, but the disks then never sleep).
- Transcoding in the default path (none of the targets can afford it for many streams; the
  R1600 has no iGPU).
- Video walls, e-maps, POS overlays, access control, licence plates, CMS for many sites.
- iOS app; desktop client.
- Cloud relay; remote access goes through rynas web access, Tailscale or a VPN.
- Gap backfill from the camera's SD card (ONVIF Profile G replay): later, after V8.
