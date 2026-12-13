# Commercial surveillance systems: what they do and what to copy

Research date: 2026-12-13. Scope: the native rynas surveillance plugin (Rust, Debian, Leptos web UI, own Android app). Default recording is event-only, with events coming from the cameras (ONVIF events, vendor APIs); object recognition on the NAS is an optional last step.

Method: official documentation, spec sheets, help centers and release blogs first, then reviews and forums. Facts taken from official pages are stated plainly. Facts from forums or reviews are marked *(forum)* or *(review)*. Facts from general product knowledge that were not re-checked in this session are marked *(unverified)*. Several help centers (help.ui.com, kb.synology.com) refuse automated fetches or render only with JavaScript, so some details come from search snippets of those pages.

---

## 1. Synology Surveillance Station 9.x + DS cam

Main sources: the DSM 9.0 Surveillance Station software spec, the Surveillance Station 9.2 product page, the DS cam pages.

### Adding cameras
- ONVIF Profile S plus vendor drivers: "20,000+ IP cameras from 200 brands", up to 600 cameras per NAS.
- The 9.2 wizard works in batches: automatic discovery or a scan of an IP range, and bulk import from a prefilled .xlsx or a config file. Cameras can be added offline (before they are on the network).
- Each stream can have its own resolution, fps, bitrate and quality. Codecs: MJPEG, H.264(+), H.265(+), MPEG4, MxPEG. Transport: RTSP over TCP, UDP or HTTP, SRTP, and RTMP for devices without a fixed IP (drones, body cams). No IPv6.
- 9.2.1 installs a "Surveillance Video Extension" so H.264 can play in the web client. Codec licensing leaks into the UX.

### Recording
- Modes: continuous, or triggered by motion, people/vehicle detection or custom events. Each can be manual or scheduled per camera.
- Pre/post-record from 5 to 300 s. The spec says plainly that more than 10 s costs RAM and that 300 s needs at least 4 GB. The pre-roll lives in RAM.
- Clips are cut every 1–240 min.
- **Dual Recording**: a second stream with its own resolution, fps, schedule and retention, for example a sub stream kept 30 days and the main stream 7 days.
- **Edge recording**: the camera records to microSD while disconnected, and Surveillance Station fetches it back later.
- **Since 9.2.0, Surveillance Station's own motion detection is removed.** Cameras switch to their built-in algorithm, or detection is turned off. Synology moved to camera-side events, the same model we chose.
- Smart Time Lapse turns long recordings into a summary.

### Retention, storage, protection, export
- Rotation by age or by size, per camera. Storage folder per camera, optionally an encrypted shared folder.
- Recording encryption with a separate key. Encrypted recordings cannot be reached over SMB, NFS or File Station, nor shared by link.
- Lock/unlock recordings, but not while they are still being written. DS cam can lock, unlock and delete.
- Export to MP4/AVI. Several clips can be merged, and downloads can be password-protected. Watermark and privacy masks on export (desktop client only). An "Evidence Integrity Authenticator" checks that exported files have not been tampered with.
- Share links let people without an account view or download a recording.
- Archive Vault (archiving by time range, camera or event type), Hyper Backup, and C2 cloud recording with end-to-end encryption ("footage survives theft of the NAS").

### Live view
- Monitor Center with custom layouts of up to 100 channels, drag/drop/resize/swap. Sequential (rotating), alert (jumps to the camera with the event) and camera-group layouts.
- **Dynamic stream adjustment**: the stream changes with the tile size or when an event is detected.
- GPU decode for H.264/H.265 in the desktop client. Footage cannot be shown when the total resolution exceeds what the client's graphics card can handle.
- PTZ: zoom, focus, iris, auto-pan, presets, auto-tracking. Two-way audio in DS cam (the web player needs HTTPS for audio output).
- Maps: OpenStreetMap, Google Maps or a custom tile server, multi-floor and multi-site, with I/O widgets (siren, door unlock) on the dashboard.
- Live broadcast to YouTube (H.264 only).

### Playback and search
- The timeline sits in the same screen as live view. Labels and bookmarks.
- Player controls: ±1 s step, ±10 s skip, next/previous event, slow motion, image enhancement (brightness, contrast, saturation, sharpness).
- DS cam: speed 0.25×–5× (keyframes only at the top speed), and a "Smart Timeline" whose zoom follows the length of the swipe, with events marked on the timeline.
- Synced playback in 1×2, 1×3, 2×2 and 2×3 layouts.
- Search: Instant Search (people, vehicles, motion in a drawn area and time window), Attribute Search (clothing colour, vehicle type and colour), Smart Search (motion, missing or foreign object, occlusion, focus lost). Natural-language search and AI summaries only on the DVA7400.

### Alerts
- Push, email (up to 10 recipients, snapshot attached), SMS, webhooks. "Notification combination" and muting reduce volume.
- DS cam mute presets: 20 min, 1/2/4/8 h, rest of the day, plus do-not-disturb windows.
- **Action Rules**: up to 5 triggers and 5 actions per rule. Webhooks can be both triggers and actions.
- **Home Mode**: switched by hand, by schedule, by geofence (100–500 m, set from DS cam) or by the connected Wi-Fi. With several phones it turns on when the first arrives and off when the last leaves. Home Mode swaps a whole profile (recording, notifications, cameras on or off).
- Privacy masks: static on any camera, dynamic (people) only on Synology cameras.

### Mobile and remote access
- DS cam (Android 12+, iOS 15+): live grids 1×2 to 2×3, PiP on Android, PTZ, two-way audio, timeline, lock/delete, Home Mode, notification settings, passcode and biometric lock.
- Remote access through QuickConnect relay (the spec admits it adds noticeable latency), or direct IP/FQDN.
- Synology LiveCam turns a phone into a camera (it uses one licence).

### Integrations, users, audit
- Webhooks in and out, I/O modules, door controllers, POS overlay, SIP and IP speakers, joysticks, syslog. Analytics from cameras: AXIS ACAP, Hikvision Smart Events, Dahua IVS.
- Roles: administrator, manager, spectator and custom privilege profiles. Permissions per camera, I/O module and application. Per-user activation schedules, auto logout, and "dual authorization" (a supervisor approves temporary extra rights).
- Audit: system and event logs, exported as HTML or XLSX, forwarded to syslog.

### Licences and resources
- 2 or more free camera licences depending on the model, then paid per camera. The free ones cannot be moved to another NAS. Licences are a constant user complaint *(forum)*.
- Up to 600 cameras per NAS. The CMS central manager scales to 50,000 cameras.

---

## 2. QNAP: QVR Pro, QVR Elite, QVR Surveillance 3.0, QUSBCam2

QNAP's line changed in 2025–26: **QVR Surveillance 3.0** replaces QVR Elite (in-place upgrade) and will absorb QVR Pro (a migration tool in QVR Pro 2.8.x, with security fixes for QVR Pro for about 3 more years).

### Licences and scale
| | QVR Pro | QVR Elite | QVR Surveillance 3.0 |
|---|---|---|---|
| Free channels | 8 | 2 | 2 + 6 after registering with a QNAP ID = 8 |
| Max channels | 128 (x86), 16 (ARM) | 192 | 1024 |
| Model | perpetual (Gold tier) | subscription from US$1.99 per channel per month | perpetual or subscription |
| AI search (AI Pack) | paid | paid | included, no licence |
| Central management (QVR Center) | Gold/licence | licence | free |

- QVR Pro needs Container Station, QTS 4.5.4+, at least 4 GB RAM (8 GB recommended). On ARM it is limited to 16 channels.
- In 3.0, face detection needs a Celeron or better and human detection an Intel Core i, both running on the NAS. A paid "Unlimited playback" licence was needed in QVR Pro for playback older than 14 days in the client, a much-criticised paywall.

### Adding cameras
- ONVIF ("8000+ ONVIF cameras" in 3.0) plus drivers for 200+ brands. RTSP/RTMP URL as a generic source. Batch add, search across networks, bandwidth limit per camera.
- Fisheye dewarping (Qdewarp), up to 9 virtual channels from one fisheye camera.
- NVR-side motion detection for cameras without analytics: up to 2 channels, up to 1080p. This shows how expensive server-side detection is.
- **QUSBCam2**: a UVC webcam on the NAS becomes an ONVIF/RTSP camera (`rtsp://NAS:554/channelN`), up to 4 on x86, so it can be added to any NVR by ONVIF search. One QNAP FAQ says it is now end of life.

### Recording and storage
- **A dedicated recording space**, separate from the general filesystem, so other apps cannot fill it. Storage is preallocated per camera, with **minimum and maximum retention days** per camera. Event recordings can go to a separate (faster, for example SSD) space from continuous ones.
- A failover spare volume for 24/7 recording. QVR Guard / QVR Center failover: a second NAS takes over recording.
- **Recovery management**: after a network outage the gap is filled from the camera's SD card (needs ONVIF Profile G/T or S plus edge recording).
- QVR Recording Vault (a backup server pulling from several recorders) and myQNAPcloud Surveillance (paid cloud backup).
- Event-only recording = continuous recording off and alarm recording on. A short pre-event buffer is still kept in RAM *(forum)*. Users complain that frequent camera motion events make "event-only" look continuous *(forum)*. Merging events and setting a maximum event length matter.
- Recordings are MP4.

### Live view, playback, alerts
- Live, single playback and synced playback in one interface. Custom layouts, e-map, several regions of interest per camera at no cost. Events flash the tile border, sound a buzzer and mark the e-map.
- QNAP claims 10× faster playback and 5× faster export than older versions.
- Clients: Windows/macOS desktop, HD Station (HDMI output on the NAS itself), mobile QVR Pro Client (low-bandwidth mode, PTZ, presets, e-map, push) and Apple TV viewer.
- Event rules: trigger (camera motion, alarm input, ...), schedule, an optional "N events within a time window" condition, then actions.
- Roles: Administrator, Supervisor, Viewer and custom roles limited to layouts, channels and e-maps. Open event API ("QVR open event platform").

---

## 3. UniFi Protect 6.x – 7.4

Main sources: the Protect 6.0, 7.0, 7.3 and 7.4 release blogs, help center snippets, the Home Assistant integration docs, a lazyadmin review.

### Adding cameras
- UniFi cameras are found and adopted with one click, with no credentials to type (cloud-key/console trust). This is the slickest onboarding of all.
- Third-party ONVIF cameras since 5.x: turn on "Discover Third-Party Cameras", and cameras with ONVIF enabled appear in Devices to adopt with ONVIF credentials. Motion detection (it must be set up on the camera, Protect only receives it), PTZ and audio (transcoded) are supported, nothing else. The streams are set in the camera's own tool, and **changing them after adoption means removing and re-adding the camera**. Wrong credentials can get the NVR's IP locked out by some cameras *(TP-Link FAQ)*.
- 7.3 "Teleport": cameras at a remote site record to a central NVR without a console on site.

### Recording
- Recording mode per camera: **Always / Detections only / Never**. Bulk changes in "Recording Manager".
- Pre/post padding in seconds around detections (the review recommends at least 2 s each side). "Adaptive" quality: higher bitrate during motion, lower otherwise *(review)*.
- Encoding: Standard (H.264, plays in every browser) vs Enhanced (H.265, smaller, playback mostly on Apple devices) *(review)*. 7.3 "Super Encoding" stretches retention further.
- Proprietary `.ubv` container, hard to use outside Protect *(review)*. This is a frequent complaint.

### Retention and storage
- **Enhanced Retention (since 5.1)**: recent footage stays at full quality, older footage is automatically downgraded to lower quality (sub-stream-like). The user picks the length of the high-quality period. 7.3 made this "choose how long to keep high quality".
- 7.0 "intelligent storage budgeting" / dynamic allocation that protects important footage. Per-camera retention.
- **Continuous archiving** of detections (or everything) to NAS, Google Drive or OneDrive with a size cap. 7.0 "real-time offsite backup" of detections.
- 7.0 Tag Manager and Case Manager (collect clips into an investigation).

### Live view
- 7.0: fully customisable layouts, drag, resize and prioritise streams. Video walls (Viewport devices). 7.3: "Time Machine" on video walls (scrub back without leaving the wall).
- Dwell-time overlay in live and recorded video (6.0).
- Browser latency is several seconds by default *(forum)*. Firefox performs poorly, and Android tablets fall back to MSE with lag *(forum)*. The HA integration notes 5–15 s of delay over RTSPS/HLS unless LL-HLS or WebRTC is used.
- The phone app (redesigned in 7.0) streams faster, has full control, and offers two-way audio on cameras that support it.

### Playback and search
- Vertical timeline with event thumbnails. Filters by date and detection type. Export by dragging two handles on the timeline or typing times.
- **Motion heatmap** and **grid search** (draw cells, find motion there) *(review)*.
- 6.0: "Spotlights" (notable activity when the app opens), object summaries per camera, object-count charts, spatial filters, **multi-camera scrubbing**. "Pause a frame, select a person, find them on all cameras" (needs AI cameras).
- 7.0: redesigned timeline, smoother multi-playback, **synced multi-camera playback**, **consolidated motion events** (fewer, longer events), **motion paths drawn on thumbnails before you press play**, and image-based search (upload a picture) on the AI Key.
- "Find Anything": attribute and semantic search (colour, backpack, car make). Only with AI cameras or an AI Key (about US$800) *(review)*.

### Alerts
- **Alarm Manager**: trigger → scope (cameras, zones) → actions (push, email, chime, siren, webhook, relay). Triggers can be chained (line crossing then motion within N seconds) *(review)*. "Ignore repeated actions" against alert floods. AI trigger preview shows past events that would have matched a rule, and rules can be tested with one click (6.0).
- **Geofencing**: 200 m by default. "When I'm away" or "when everyone is away", chosen per camera.
- 7.4: alarm profiles **Away / Night** created automatically, entry and exit delays, walk-through test mode, person detection in zones as an alarm trigger, several independent alarm systems, SIA DC-09 to monitoring centres, professional monitoring (Noonlight).
- 7.4 **Notification Time Machine**: notification history with trigger times, and the option to resend a past notification to test delivery.

### Integrations, users, audit
- Public "Integration API" with an API key, plus a private API with a local user. The HA integration exposes RTSPS streams (up to 4 qualities), snapshots, motion and smart-detection events, doorbell ring, privacy-mode switch, PTZ presets, and a media source of event clips and thumbnails.
- 6.0 audit trail: logins and sessions, configuration changes, **who viewed, downloaded or deleted footage**.
- No licences at all ("license-free" is the marketing point). Protect only runs on Ubiquiti hardware. The Enterprise NVR handles up to 500 HD or 300 4K cameras.

---

## 4. Reolink NVR / Home Hub + Reolink app

### Adding cameras
- Reolink PoE cameras plugged into an NVR's PoE ports are added automatically. Wi-Fi and battery cameras pair by QR or UID. Remote access goes through the UID P2P relay with no port forwarding *(unverified)*.
- Third-party ONVIF on NVRs is limited. Reolink cameras support CGI, RTSP and ONVIF, which must be turned on in Settings > Network > Advanced.
- Home Hub / Home Hub 2 (2026, US$199.99): up to 8 cameras, 2.5" disk, local AI natural-language video search, cross-camera tracking, built-in siren, Home Assistant / Alexa / Google / Homey / IFTTT.

### Recording
- Per-camera schedules by type (timer = continuous vs motion/AI). Pre-record exists on older-UI NVRs, lasts "several seconds depending on model", and is not settable in the app or new-UI NVRs. Post-record is an option. Overwrite when the disk is full. Pack duration (file length).
- Smart events come from the camera's AI (person, vehicle, animal, package).

### Playback and search
- New app playback (4.62.1+): **quick-skip to next or previous event**, pinch-zoom timeline, double-tap zoom, drag across days, detection icons on the timeline to play an event.
- Older docs: continuous recordings in light blue and motion recordings in dark blue on the bar, with a toggle to show only alarm recordings.
- "Smart Surveillance Analytics": event list filtered by date, camera and type, with **daily/weekly/monthly trend charts** (event counts by type and camera), switching between clear and fluent stream, and multi-export to USB on NVRs.
- App "daily summary" graphs of key people and events (2026).

### Alerts and modes
- Push per NVR and per camera with a notification schedule. Snapshot in the push *(unverified)*. Siren, spotlight, two-way audio on cameras that support them.
- Users ask for "tap the push → open playback at that exact second" *(forum)*. This is a known gap and worth doing well.

### Integrations
- Home Assistant (official integration). **Event delivery order**: proprietary TCP push (Baichuan) → webhook push → ONVIF push → ONVIF long-poll (PullPoint) → fast polling every 5 s. This layered approach is a direct lesson for our ONVIF event client.

---

## 5. Hikvision NVR + Hik-Connect

Hikvision's English user manuals load poorly. Much of this section comes from the 2023 NVR manual's table of contents and older manuals.

### Adding cameras
- Plug and play over the NVR's PoE ports: the camera is activated automatically (initial password set by the NVR) and added. SADP tool for discovery and activation. Auto search, manual add, protocol choice (Hikvision/ISAPI, ONVIF, custom RTSP).
- Hikvision cameras have **ONVIF off by default since firmware 5.5.0**, with a separate ONVIF user. Proprietary H.265+ and "Smart Stream" can break ONVIF interop. Analytics often do not pass through ONVIF to third-party NVRs *(integrator guides)*. ISAPI is preferred for full features *(forum)*.

### Recording
- Up to 8 time periods per day, each with its own type: continuous, motion, alarm, motion|alarm, motion&alarm, VCA/event. Holiday schedules.
- Pre-record: none, 5–30 s, or "not limited". Post-record for alarm, motion and VCA. For schedule and manual recording, pre-record only.
- **ANR (Automatic Network Replenishment)**: after a network outage the NVR pulls the missing footage from the camera's SD card.
- Dual-stream recording, H.265 stream access, tag and lock files.

### Playback
- Instant playback from live, normal, smart (VCA) search playback, playback by sub-periods (one day split into N tiles played in parallel), tagged files.
- **Smart playback** skips periods without events and plays non-event segments at high speed *(unverified)*.
- Search by event type (alarm input, motion, VCA line crossing, intrusion, face, vehicle).

### Alerts and app
- Linkage actions per event: push to Hik-Connect, email (with snapshot), alarm output, audio warning on the camera, strobe light (ColorVu/AcuSense "Live Guard").
- AcuSense: the camera filters human/vehicle triggers to drop animals, leaves and rain. Hikvision claims "~95% fewer false alarms" (marketing).
- Hik-Connect: arm and disarm selected cameras or the whole system (away, stay, schedule arm), mute notifications and local alarms, live and playback, two-way audio, P2P cloud relay. Double verification for non-admin users. Lock-screen live view permission.

---

## 6. Milestone XProtect (what a home/SMB user sees)

- **Essential+ (free, 8 cameras) was discontinued in 2025 R2.** Today the entry level is Express+ (48 cameras, 1 server, paid). This is a sign that the free tier did not pay off for Milestone. It is less relevant for home users now.
- Ideas worth taking from the Smart Client:
  - **Adaptive streaming**: the client picks the stream closest to the tile resolution and switches automatically.
  - **Evidence lock**: lock a time range on several cameras with a reason and an expiry, so retention does not delete it.
  - **Bookmarks** with notes, and rule-based bookmarking.
  - **Export** in database format with an embedded player, plus MKV/AVI/MP4, with masks added only for that export.
  - **Privacy masks**: permanent or **liftable** (blur that permitted users can lift temporarily, reapplied at login). Masks apply in live, playback, smart search and export.
  - Smart map, Smart Wall, alarm list with acknowledge and workflow.
- Edge storage (fill gaps from SD) from Professional+.

---

## 7. Blue Iris (UI ideas only)

- **Sub stream drives everything**: motion detection, AI and grid live view all use the sub stream. The main stream is written to disk as received ("direct-to-disc"). Since 5.3.0 both streams are saved. A 2 MP main stream costs 5–6× the CPU of a D1 sub stream *(ipcamtalk)*. This is the canonical low-CPU architecture.
- The timeline needs Blue Iris's own BVR container.
- 6.x: built-in AI (object classification, tracking, counting, faces, plates, custom ONNX/YOLO models), Intel QSV/oneVPL, NVENC, DXVA2/D3D12 hardware decode. MQTT publish and commands. **ONVIF event sharing out** (Blue Iris acts as an ONVIF event source for other systems). The clips list supports wildcard and boolean filters. "Confirmed" alerts (AI-confirmed motion) are moved to a separate folder automatically.
- UI ideas:
  - **The clips/alerts list beside the live grid is the main way in.** Each alert row has a thumbnail, a colour by trigger, and a flag/protect toggle.
  - Profiles (1–7) switched by schedule, geofence or MQTT, changing every camera's behaviour at once.
  - UI3 web client with timeline export and push.

---

## 8. Cross-cutting observations

1. **Camera-side events won.** Synology removed its own motion detection in 9.2. UniFi supports only camera motion for third-party cameras. QNAP limits NVR motion detection to 2 channels at 1080p. Server-side motion is too costly. Our design (ONVIF events first, NAS detection optional) matches where the market went.
2. **ONVIF event delivery is fragile.** HA's Reolink integration chains five methods (vendor push → webhook → ONVIF push → PullPoint → polling). Hikvision has ONVIF off by default and analytics often missing over ONVIF. We need a robust PullPoint client with renewal, a fallback and a visible "events are arriving / last event at" status per camera.
3. **Event-only needs merging.** Users complain when chatty camera motion makes event recording look continuous (QNAP), and UniFi 7.0 shipped "consolidated motion events". So: merge overlapping events (post-roll extends the clip), set a maximum clip length, and run a cooldown before the next notification.
4. **The pre-roll buffer costs RAM.** Synology says it outright (>10 s costs RAM, 300 s needs 4 GB). A smarter approach is to buffer compressed packets (GOP-aligned) from the main stream, which is cheap, or to keep a short rolling segment on disk/tmpfs.
5. **Tiered retention is the best storage idea of the last years.** UniFi Enhanced Retention (full quality for N days, then low quality), Synology Dual Recording (sub stream kept longer), QNAP minimum/maximum days per camera. Make this simple: "keep high quality N days, keep sub stream M days".
6. **Gap backfill from SD** (Hikvision ANR, QNAP Recovery, Synology Edge, Milestone Edge) is standard in serious products and is possible over ONVIF Profile G.
7. **Licences are the main complaint** about Synology and QNAP. UniFi and Reolink sell "no licence" as a feature. QNAP moved to 8 free channels and free AI in 3.0. Milestone killed its free tier. A free open-source plugin has a real advantage here.
8. **Browser live latency is weak everywhere.** UniFi is several seconds and bad in Firefox, Synology needs an H.264 extension, and HA sees 5–15 s. WebRTC (with MSE or LL-HLS fallback) is the clear opportunity.
9. **Proprietary containers annoy users** (UniFi `.ubv`, Blue Iris BVR). Synology and QNAP keep MP4 on a normal share, which users like.

---

## 9. Synthesis: ranked features that make the best feel better

Ranked by how much they shape the daily experience, with the reference product and what rynas should do.

1. **A timeline that answers "what happened?" in seconds** (UniFi 7, DS cam, Reolink 4.62).
   - Vertical (mobile) or horizontal (web) timeline with coloured event markers by source (motion, person, vehicle, line crossing), thumbnails while scrubbing, and pinch/drag zoom that follows the gesture.
   - Next/previous event buttons, and a "skip quiet periods" option (Hikvision smart playback).
   - Motion path or bounding box drawn on the event thumbnail (UniFi 7). *Improve on it*: thumbnails come from the main-stream keyframes we already store, so no decoding at record time.
2. **Push that opens the exact moment** (gap in Reolink, done well in UniFi).
   - Rich push with the snapshot, camera name and event type. Tapping it opens playback at the event start minus the pre-roll, with live view one swipe away.
   - A notification history with "resend to test" (UniFi 7.4).
3. **Home/away modes that change everything at once** (Synology Home Mode, UniFi geofence + Away/Night, Blue Iris profiles, Hikvision arm modes).
   - Modes switched by hand, schedule, geofence (Android app, first in / last out across family phones) or Wi-Fi SSID.
   - Each mode sets per camera: record yes/no, notify yes/no, privacy mode (stop streaming).
   - Quiet hours and snooze presets (20 min … end of day, as in DS cam).
4. **Instant live view with the right stream** (Milestone adaptive streaming, Synology dynamic stream, Blue Iris sub stream).
   - WebRTC from the start, with MSE/HLS fallback.
   - Sub stream in grids, main stream when a tile is maximised or digitally zoomed past a threshold. The switch should be seamless (keep the old frame until the new keyframe arrives).
   - Two-way audio and PTZ (presets, click-to-centre where supported) in web and app.
5. **One-screen onboarding** (UniFi adopt, Synology 9.2 batch wizard, Hikvision plug and play).
   - WS-Discovery scan → list with vendor, model, IP and "already added".
   - One credential set tried across all selected cameras, with a backoff so cameras do not lock us out (UniFi/TP-Link lesson).
   - Profiles read automatically: main/sub chosen by resolution, codec shown, H.265 warning if the client cannot play it.
   - The event capability is tested live: "move in front of the camera" → a tick when the first ONVIF event arrives.
   - *Improve on UniFi*: changing streams later should not need re-adding the camera.
6. **Event-only recording that feels complete.**
   - Pre-roll from a packet ring buffer (RAM per camera shown in the UI), post-roll that extends on new events, and merging of overlapping events.
   - A maximum clip length and an optional "continuous low-quality sub stream + event main stream" mode (Synology Dual Recording).
7. **Tiered retention with a budget** (UniFi Enhanced Retention and storage budgeting, QNAP min/max days).
   - Per camera: days of high quality, days of sub stream, a disk quota, and a minimum guaranteed days with a warning if the budget cannot meet it.
   - The storage page shows the projected days per camera from the measured bitrate.
8. **Protect, export, share** (Synology lock, Milestone evidence lock, UniFi Case Manager).
   - Lock a clip or time range across cameras with a note, exempt from rotation, with an optional expiry.
   - MP4 export (fast, remux only), merging several clips, an optional timestamp watermark, and a signed hash for integrity (Synology Evidence Integrity Authenticator).
   - Time-limited share links (we already have share links in rynas File).
9. **Multi-camera synced playback and cross-camera scrubbing** (UniFi 7, Synology sync layouts, QNAP).
10. **Rules engine with test and preview** (UniFi Alarm Manager, Synology Action Rules).
    - Triggers: camera event types, I/O, webhook in, mode change.
    - Conditions: schedule, mode, "N events in T seconds" (QNAP).
    - Actions: push, email, webhook out, MQTT, camera siren or light, PTZ preset.
    - A "test" button and a "would have fired on these past events" preview.
11. **Gap backfill from the camera's SD card** after an outage (Hikvision ANR, QNAP Recovery) through ONVIF Profile G replay. Later phase, but a mark of quality.
12. **Audit of footage access** (UniFi 6.0): who viewed, downloaded, deleted or locked what. Permissions per camera and per action (live, playback, export, PTZ, audio), on top of rynas users and groups.
13. **Event analytics** (Reolink trend charts, UniFi object counts): counts per camera and type per day/week. Cheap to build on the event table, and it helps tune noisy cameras.
14. **Integrations**: MQTT (events, snapshots, mode switching), webhooks in and out, an ONVIF-compatible RTSP restream, and Home Assistant discovery. Blue Iris even re-exposes events over ONVIF. Expose stable restream URLs so HA does not open more sessions to the cameras.
15. **Optional AI as a last stage** (UniFi Find Anything, Synology DVA, QNAP free AI, Blue Iris built-in ONNX). Run only on event clips, never continuously.
    - Uses: confirm "person/vehicle" to cut false pushes (Blue Iris "confirmed alerts"), then attribute and semantic search.
    - QNAP 3.0 and Reolink Home Hub 2 show local natural-language search becoming standard. We can reuse the Photos plugin's embedding pipeline (CLIP-style) on event keyframes.

### Things to avoid
- Licence or paywall gates (QNAP's 14-day playback limit, Synology licences, the UniFi AI Key price).
- A proprietary container. Keep MP4 (or fragmented MP4) segments on a normal share, readable by any player.
- Relying on a relay with noticeable latency (Synology says it outright). Prefer a direct connection, WireGuard or Tailscale, and WebRTC with STUN/TURN for remote access.
- Server-side continuous decoding by default. It breaks rynas's low-idle-power goal and limits camera count (QNAP: 2 channels).
- Hiding why events do not arrive. Always show per camera: event subscription state, last event time, and stream bitrate and fps.

---

## Sources

Synology
- https://www.synology.com/en-global/dsm/9.0/software_spec/surveillance_station
- https://www.synology.com/en-us/surveillance/9.0
- https://www.synology.com/releaseNote/SurveillanceStation
- https://mariushosting.com/synology-surveillance-station-9-2-0/
- https://www.synology.com/surveillance/feature/mobile/ds-cam
- https://www.synology.com/en-us/knowledgebase/Mobile/help/DScam
- https://apps.apple.com/gb/app/ds-cam/id349087111
- https://www.synology.com/en-global/knowledgebase/Surveillance/help/SurveillanceStation/recording_settings_recording

QNAP
- https://www.qnap.com/en/software/qvr-pro
- https://www.qnap.com/en-us/software/qvr-elite
- https://www.qnap.com/en/software/qvr-elite/pricing
- https://www.qnap.com/static/landing/2025/en-qvr-surveillance/en/index.html
- https://www.qnap.com/en-us/how-to/faq/article/what-is-the-difference-between-qvr-proelite-and-qvr-surveillance
- https://www.qnap.com/en/news/2025/qnap-launches-all-new-qvr-surveillance-platform-supports-up-to-1024-channels-for-a-high-performance-cloud-and-ai-surveillance-experience
- https://www.qnap.com/en-ca/how-to/faq/article/what-is-recovery-management-in-qvr-pro-elite
- https://www.qnap.com/en-as/how-to/faq/article/i-would-like-to-set-the-system-for-only-alarm-motion-recordings-how-do-i-disable-continuously-recording
- https://www.qnap.com/da-dk/how-to/tutorial/con_show.php?cid=402
- https://community.qnap.com/t/seeking-best-practice-optimizing-camera-side-motion-recording-with-hanwha-on-qvr-pro/4439
- https://community.qnap.com/t/qvr-surveillance-3-0/4372
- https://www.qnap.com/en-us/how-to/faq/article/how-to-use-qusbcam2-with-usb-cameras
- https://www.qnap.com/en-us/how-to/faq/article/frequently-asked-questions-about-qusbcam2

UniFi
- https://blog.ui.com/article/introducing-protect-6-0
- https://blog.ui.com/article/introducing-protect-7-0
- https://blog.ui.com/article/introducing-protect-7-3
- https://blog.ui.com/article/introducing-protect-7-4
- https://help.ui.com/hc/en-us/articles/27723320017815 (recording modes, Enhanced Retention; via search snippet)
- https://help.ui.com/hc/en-us/articles/26301104828439 (third-party cameras)
- https://help.ui.com/hc/en-us/articles/360037982314 (location-based notifications)
- https://www.home-assistant.io/integrations/unifiprotect
- https://lazyadmin.nl/home-network/unifi-protect-review/
- https://lazyadmin.nl/home-network/unifi-protect-6-update/
- https://www.tp-link.com/en/support/faq/4579/
- https://connect.mozilla.org/t5/discussions/poor-performance-with-ubquiti-s-unifi-protect-video-viewer/td-p/31537

Reolink
- https://support.reolink.com/hc/en-us/articles/30167512591257-Introduction-to-Smart-Surveillance-Analytics
- https://support.reolink.com/hc/en-us/sections/360002604133-Record-Playback-Search
- https://support.reolink.com/hc/en-us/articles/360008010533-How-to-Show-Alarm-Videos-on-the-Playback-Progress-Bar
- https://community.reolink.com/topic/17915/reolink-app-update-new-playback
- https://community.reolink.com/topic/1926/nvr-pre-record-compared-to-reolink-client
- https://support.reolink.com/hc/en-us/articles/900000617826-Which-Reolink-Products-Support-CGI-RTSP-ONVIF
- https://www.home-assistant.io/integrations/reolink
- https://www.securitysystemsnews.com/article/reolink-launches-home-hub-2-with-local-ai-video-search-subscription-free-storage

Hikvision
- https://enpinfo.hikvision.com/hkwsen/unzip/20230410194813_20373_doc/
- https://us-legacy.hikvision.com/en/system/files_force/manual/user_manual_of_deepinmind_nvr_v4.40.700_20210302.pdf
- https://www.hikvision.com/content/dam/hikvision/au/acusense-live-guard-01/AcuSense-Live-Guard-Solution-V1.0.pdf
- https://support.digital-watchdog.com/hc/en-us/articles/43283500720916-Enabling-ONVIF-On-Hikvision-Cameras
- https://info.specotech.com/technician-guide-for-connecting-hikvision-cameras-to-speco-blue-recorders
- https://securitycamcenter.com/set-up-recording-schedule-hikvision-nvr/

Milestone
- https://www.milestonesys.com/resources/content/included-in-xprotect-variants
- https://doc.milestonesys.com/2025r1/en-US/standard_features/sf_mc/sf_installation/mc_installthesystem_xprotectessential.htm
- https://doc.milestonesys.com/sc/pdf/2025r2/en-US/MilestoneXProtectSmartClient_UserManual_en-US.pdf
- https://doc.milestonesys.com/2024R1/en-US/feature_flags/ff_extendedprivacymasking/sc_workingwithprivacymasking.htm
- https://doc.milestonesys.com/2023R2/en-US/standard_features/sf_sc/sf_operation/sc_exportingevidence.htm

Blue Iris
- https://blueirissoftware.com/updates/
- https://ipcamtalk.com/wiki/sub-stream-guide
- https://ipcamtalk.com/threads/blue-iris-updates-official-thread.43240/

General (latency comparisons)
- https://github.com/blakeblackshear/frigate/discussions/12695
- https://community.home-assistant.io/t/webrtc-support-for-camera-stream-components/344909
