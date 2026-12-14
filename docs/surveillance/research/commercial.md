# Commercial surveillance systems: what to copy (neutral summary)

Research date: 2026-12-13. Scope: the native rynas surveillance plugin (Rust, Debian, Leptos web UI, own Android app). Default recording is event-only, with events coming from the cameras (ONVIF events, vendor APIs); object recognition on the NAS is an optional last step.

This is a product-neutral summary of a study of the surveillance apps of commercial NAS operating systems, commercial video management systems, consumer NVRs with their phone apps and camera vendors' own NVRs. Features are named by what they do. Research notes kept locally.

## 1. Cross-cutting observations

1. **Camera-side events won.** One commercial NAS surveillance app removed its own motion detection, another system supports only camera motion for third-party cameras, and another NAS vendor limits NVR motion detection to 2 channels at 1080p. Server-side motion is too costly. Our design (ONVIF events first, NAS detection optional) matches where the market went.
2. **ONVIF event delivery is fragile.** HA's Reolink integration chains five methods (vendor push → webhook → ONVIF push → PullPoint → polling). Hikvision has ONVIF off by default and analytics often missing over ONVIF. We need a robust PullPoint client with renewal, a fallback and a visible "events are arriving / last event at" status per camera.
3. **Event-only needs merging.** Users complain when chatty camera motion makes event recording look continuous, and one system shipped "consolidated motion events". So: merge overlapping events (post-roll extends the clip), set a maximum clip length, and run a cooldown before the next notification.
4. **The pre-roll buffer costs RAM.** One vendor says it outright (>10 s costs RAM, 300 s needs 4 GB). A smarter approach is to buffer compressed packets (GOP-aligned) from the main stream, which is cheap, or to keep a short rolling segment on disk/tmpfs.
5. **Tiered retention is the best storage idea of the last years**: full quality for N days then low quality, the sub stream kept longer, minimum/maximum days per camera. Make this simple: "keep high quality N days, keep sub stream M days".
6. **Gap backfill from the camera's SD card** after an outage is standard in serious products and is possible over ONVIF Profile G.
7. **Licences are the main complaint** about the NAS vendors' surveillance apps; other systems sell "no licence" as a feature. A free open-source plugin has a real advantage here.
8. **Browser live latency is weak everywhere**: several seconds, browser plug-ins or extensions, 5–15 s in HA. WebRTC (with MSE or LL-HLS fallback) is the clear opportunity.
9. **Proprietary containers annoy users.** Systems that keep MP4 on a normal share are liked for it.

## 2. Synthesis: ranked features that make the best feel better

Ranked by how much they shape the daily experience.

1. **A timeline that answers "what happened?" in seconds.**
   - Vertical (mobile) or horizontal (web) timeline with coloured event markers by source (motion, person, vehicle, line crossing), thumbnails while scrubbing, and pinch/drag zoom that follows the gesture.
   - Next/previous event buttons, and a "skip quiet periods" option.
   - Motion path or bounding box drawn on the event thumbnail. *Improve on it*: thumbnails come from the main-stream keyframes we already store, so no decoding at record time.
2. **Push that opens the exact moment.**
   - Rich push with the snapshot, camera name and event type. Tapping it opens playback at the event start minus the pre-roll, with live view one swipe away.
   - A notification history with "resend to test".
3. **Home/away modes that change everything at once.**
   - Modes switched by hand, schedule, geofence (Android app, first in / last out across family phones) or Wi-Fi SSID.
   - Each mode sets per camera: record yes/no, notify yes/no, privacy mode (stop streaming).
   - Quiet hours and snooze presets (20 min … end of day).
4. **Instant live view with the right stream.**
   - WebRTC from the start, with MSE/HLS fallback.
   - Sub stream in grids, main stream when a tile is maximised or digitally zoomed past a threshold. The switch should be seamless (keep the old frame until the new keyframe arrives).
   - Two-way audio and PTZ (presets, click-to-centre where supported) in web and app.
5. **One-screen onboarding.**
   - WS-Discovery scan → list with vendor, model, IP and "already added".
   - One credential set tried across all selected cameras, with a backoff so cameras do not lock us out.
   - Profiles read automatically: main/sub chosen by resolution, codec shown, H.265 warning if the client cannot play it.
   - The event capability is tested live: "move in front of the camera" → a tick when the first ONVIF event arrives.
   - Changing streams later should not need re-adding the camera.
6. **Event-only recording that feels complete.**
   - Pre-roll from a packet ring buffer (RAM per camera shown in the UI), post-roll that extends on new events, and merging of overlapping events.
   - A maximum clip length and an optional "continuous low-quality sub stream + event main stream" mode.
7. **Tiered retention with a budget.**
   - Per camera: days of high quality, days of sub stream, a disk quota, and a minimum guaranteed days with a warning if the budget cannot meet it.
   - The storage page shows the projected days per camera from the measured bitrate.
8. **Protect, export, share.**
   - Lock a clip or time range across cameras with a note, exempt from rotation, with an optional expiry.
   - MP4 export (fast, remux only), merging several clips, an optional timestamp watermark, and a signed hash for integrity.
   - Time-limited share links (we already have share links in rynas File).
9. **Multi-camera synced playback and cross-camera scrubbing.**
10. **Rules engine with test and preview.**
    - Triggers: camera event types, I/O, webhook in, mode change.
    - Conditions: schedule, mode, "N events in T seconds".
    - Actions: push, email, webhook out, MQTT, camera siren or light, PTZ preset.
    - A "test" button and a "would have fired on these past events" preview.
11. **Gap backfill from the camera's SD card** after an outage through ONVIF Profile G replay. Later phase, but a mark of quality.
12. **Audit of footage access**: who viewed, downloaded, deleted or locked what. Permissions per camera and per action (live, playback, export, PTZ, audio), on top of rynas users and groups.
13. **Event analytics**: counts per camera and type per day/week. Cheap to build on the event table, and it helps tune noisy cameras.
14. **Integrations**: MQTT (events, snapshots, mode switching), webhooks in and out, an ONVIF-compatible RTSP restream, and Home Assistant discovery. Expose stable restream URLs so HA does not open more sessions to the cameras.
15. **Optional AI as a last stage.** Run only on event clips, never continuously.
    - Uses: confirm "person/vehicle" to cut false pushes ("confirmed alerts"), then attribute and semantic search.
    - Local natural-language search is becoming standard. We can reuse the Photos plugin's embedding pipeline (CLIP-style) on event keyframes.

### Things to avoid

- Licence or paywall gates (time limits on playback, per-camera licences, paid AI add-ons).
- A proprietary container. Keep MP4 (or fragmented MP4) segments on a normal share, readable by any player.
- Relying on a relay with noticeable latency. Prefer a direct connection, WireGuard or Tailscale, and WebRTC with STUN/TURN for remote access.
- Server-side continuous decoding by default. It breaks rynas's low-idle-power goal and limits camera count.
- Hiding why events do not arrive. Always show per camera: event subscription state, last event time, and stream bitrate and fps.
