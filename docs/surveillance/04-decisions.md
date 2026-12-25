# Surveillance plugin — Phase 0 decisions

Status: **taken** = chosen by the maintainer; **proposed** = technical choice from the
research, taken unless the maintainer objects; **open** = needs the maintainer (last section).
Research behind each row: `research/`.

## Taken (maintainer, 2026-12-13)

| ID | Topic | Decision |
|---|---|---|
| D-SV-WHY | Own module or catalogue app | native Rust plugin, "ultra fast" like Photos; **Frigate stays** available as a catalogue Docker app |
| D-SV-PKG | Footprint | own `.deb` `rynas-surveillance`, daemon behind rynas-web through the plugin proxy, SQLite, rynasd grants paths/ACLs; not installed = zero RAM; installed without enabled cameras = no process (socket activation); resident only while cameras are enabled |
| D-SV-REC | Default recording | **event-only**, events detected **by the cameras** (as Home Assistant does today); continuous only as a per-camera option |
| D-SV-AI | Recognition | object/person recognition optional and the **last** milestone (V8), together with NAS-side motion |
| D-SV-CAMS | First cameras | Foscam FI9831W (Foscam A), Foscam FI9805W (Foscam B), ABUS TVIP11561 (ABUS) must work first (`research/cameras-and-events.md`) |
| D-SV-SECRET | Camera passwords | entered by the maintainer into the plugin, sealed like other rynas secrets; the developer never handles them |
| D-SV-TEST | Test access | the home cameras reached through temporary SSH tunnels via the home NAS; each milestone ends testable: headless browser with real clicks, then DS920+ / QNAP |
| D-SV-HW | Targets | QNAP J1800 2 GB (must be supported), DS920+ J4125, DS923+ R1600 (no iGPU) |
| D-SV-IDLE | Rest | idle low power: no periodic disk work, disks can spin down (event-only + RAM prebuffer) |
| D-SV-STORE | Recording storage | own btrfs subvolume (or share) without snapshots, NOCOW; index in SQLite on the system volume |
| D-SV-LIVE | Live paths | MSE over WebSocket first (rynas-web gets WebSocket pass-through in the plugin proxy), WebRTC later, HLS for Android |
| D-SV-APP | Phone app | **RyNAS Surveillance**, a new Gradle module `:surveillance` in `rynas-apk` on `:common`, like `:photos` |
| D-SV-GENERIC | Platform | generic Debian, nothing Synology-specific |
| D-SV-NAMES | Neutral product | no commercial product names in UI texts, code or commits (research docs may) |
| D-SV-LIC | Licences | permissive only in the binary; GPL programs only as subprocesses (ffmpeg) |
| D-SV-PAR | Process | milestones V0–V8, up to ~10 agents in parallel per milestone |
| D-SV-MANUAL | Manual recording | from the Android app (and the web UI) a user with the right starts, in two taps, a **continuous** recording on a camera for a chosen time (a smart list: the durations this user used most on this camera first, then 30 min, 1 h, 2 h, 4 h, 8 h, "until <time>" (e.g. until 07:00 tomorrow), any custom duration, "until I stop"; the last choice is one tap): from that moment the camera records without interruption, whatever the events; the event-based programme stays active underneath (events in that window are still detected, marked on the timeline and notified) and takes over again when the time ends. It runs on the NAS (not tied to the phone), includes the pre-roll, shows the remaining time, can be extended or stopped; it is logged as a `manual` recording with who started it, kept like other recordings (lockable) |
| D-SV-PLAYNAV | Playback navigation (web and app) | goal set by the maintainer (2026-12-13), design confirmed (2026-12-14): extremely simple on web and Android, the best ideas of all systems merged. **One screen**: player on top, timeline and event list as two views of the same data (no separate events/recordings places), default "last 24 hours"; web horizontal timeline with one lane per camera, phone **vertical** timeline with a fixed playhead; event clips coloured by kind with activity density, continuous segments pale, manual recordings outlined with who started them, gaps with a reason; **compressed quiet time** for event-only cameras (toggle to real time); next/previous (unreviewed) event across days, play-through-events and smart speed (quiet parts 8×); calendar with per-day density and unreviewed dots that follows the filters; sticky filters; per-user reviewed state; synced 2×2 keeping the time; keyboard shortcuts (`?` sheet) on the web, known gestures on the phone (pinch/double-tap zoom, double-tap ∓10 s, long-press 2×, swipe for event/day, swipe down to live); scrub thumbnails are stored **key frames decoded by the client** (WebCodecs, MediaCodec) with a lazy cached server JPEG fallback, nothing decoded at record time; one `timeline/day` request draws the screen; targets in `01-architecture.md` §9.1.8 (first frame after a seek < 200 ms on the QNAP). Research notes kept locally |

## Taken (maintainer, 2026-12-15): recordings space

| ID | Topic | Decision |
|---|---|---|
| D-SV-SPACE-RUN | When limits are applied | a daily cleanup run in the plugin (plus at its start and after a settings or folder change) applies keep days and per-camera and per-folder limits also to stopped, offline and removed cameras; it reads only the index and writes nothing when nothing expires |
| D-SV-SPACE-MARGIN | Free space kept | configurable per recordings folder, in percent or a fixed size, default 10 % (never less than 1 hour of the bitrate); below it the oldest unlocked recordings of that folder are deleted and a `rotation` notification goes out once per episode; `disk_full` stays for when nothing can be freed |
| D-SV-SPACE-LIMIT | At a camera's own limit | per camera (and global default): "delete the oldest" (default) or "stop recording"; stopping alerts once per episode (`limit_reached`), resumes when back under the limit (after deletions, unlocks or a higher limit), live keeps working |
| D-SV-SPACE-REMOVE | Deleting a camera | the user chooses to delete or keep its recordings; kept ones stay browsable in the timeline as a removed camera under its last name, expire by the global keep days and count in the folders' limits; API `DELETE cameras/{id}?recordings=delete\|keep`, default `delete` (unchanged behaviour). Either way the alert rules that name the camera lose it, and a rule left without cameras is switched off: an empty list means every camera (2026-12-25) |
| D-SV-SPACE-CAP | Folder size | an optional total size cap per recordings folder, enforced like the margin |
| D-SV-SPACE-FOLDERS | Several folders | recordings folders on several volumes, one `@surveillance` subvolume per volume made by rynasd; each camera picks its folder (default the first); moving a camera sends new recordings there while old ones stay playable; a folder holding recordings is removed only after they are deleted; the single folder of an older installation becomes folder 1 automatically |

## Taken (maintainer, 2026-12-15): camera restart

| ID | Topic | Decision |
|---|---|---|
| D-SV-RESTART | Restarting a camera | a "Restart camera" button on the camera page (the `manage` right, a confirmation saying the camera is away for about 2 minutes, an audit entry) and a per-camera **automatic restart, on by default** (`auto_restart`, existing cameras included): when the camera's control interface answers (its event source is subscribed) but its video stream has been missing for 10 minutes, rynas restarts it with its control protocol (ONVIF `SystemReboot`, ISAPI `PUT /ISAPI/System/reboot`, Foscam CGI `rebootSystem`), at most once every 6 hours per camera (counted from its last restart, kept in the index), and sends a `camera_restarted` alert; a `restart_failed` alert when the command is refused or the video is not back 10 minutes after the camera answers again, and then no more automatic restarts until the video has come back once or a user presses the button. Never for a camera that is merely unreachable (the `offline` alert's case), disabled, without credentials or without a control protocol (no button there, with the reason); a camera with recording off is restarted too when someone watches it live. Both alerts are in the default "Camera problems" rule. Background: on 2026-12-15 an old camera of the CGI family refused RTSP `DESCRIBE` for hours while its HTTP CGI answered; `rebootSystem` fixed it in about 2 minutes |

## Proposed (technical)

| ID | Topic | Recommendation |
|---|---|---|
| D-SV-FORMAT | Container | fMP4 files ≤ 60 s (one fragment per GOP) + per-fragment index in SQLite; `view.mp4`, HLS VOD and MSE built from byte ranges, no second copy; files readable without the DB, DB rebuildable from files |
| D-SV-MP4 | MP4 writer | own crate `rynas-mp4` (few boxes, zero-copy, `hvc1`), tested against ffprobe, Chrome MSE, Media3 (muxide as test oracle) |
| D-SV-RTSP | RTSP client | `retina` (MIT/Apache), one session per camera stream fanned out internally; behind a trait |
| D-SV-ONVIF | ONVIF | `oxvif` (MIT) behind our own trait, own quick-xml SOAP fallback for the ~15 calls needed |
| D-SV-EVSRC | Event sources | priority: vendor stream (ISAPI alertStream) → ONVIF PullPoint → push (optional) → polling (Foscam `getDevState` 1 s) → NAS motion (V8); auto-selected, user override; one subscription per camera |
| D-SV-PREBUF | Pre-roll | GOP-aligned ring of compressed frames in RAM per recorded stream, also the live first frame; never a disk ring buffer |
| D-SV-CLOCK | Time | NAS receive time for events and recordings; camera time only for debug; ONVIF auth with the measured clock offset |
| D-SV-SECFLOW | Secret flow | UI → rynasd route → sealed with rynasd's age key (`SecretBox`) in rynasd's state → delivered unsealed to the plugin over its socket, kept in RAM only; never returned, never logged (Foscam query-string redaction) |
| D-SV-DIR | rynasd ↔ plugin | rynasd → plugin only (as Photos); plugin events reach rynasd on a feed rynasd keeps open |
| D-SV-NOTIFY | Alerts | rynas-notify events, new opt-in category `surveillance`; device push only to users with the `alerts` right on that camera; app fetches the snapshot with its bearer |
| D-SV-PERM | Permissions | per camera (or all) on users and groups: live, playback, export, ptz, alerts, manage; administrators all |
| D-SV-CAMHOST | Addresses | host and port typed by the user are kept; camera-returned URLs give only path and query (NAT, VPN, tunnels) |
| D-SV-SNAP | Thumbnails | camera snapshot URI at event start; else ffmpeg on one prebuffer key frame; stored on the system volume |
| D-SV-RETAINRUN | Retention runs | at file close and when disks are awake (`when_awake`), never a timer that spins disks up; disk-full guard always. **Superseded in part by D-SV-SPACE-RUN** (2026-12-15): a daily plugin timer runs the cleanup on the index only and touches the recordings disks only when something is due |

## Answered by the maintainer (2026-12-13)

The recommendations below are the defaults. **D-SV-FLEX**: every setting is flexible as in the best
systems: a global default, overridable per camera (and per schedule or mode where it applies:
recording mode, event sources, pre/post-roll, retention by days and/or size, streams, audio,
storage location, alerts, permissions), with nothing hard-coded that a user could reasonably want
to change.

| ID | Question | Options | Default (flexible) |
|---|---|---|---|
| D-SV-NAME | Name of the module in the web UI | "Surveillance" · "Cameras" | **Surveillance** (Italian: "Videosorveglianza") (matches the app "RyNAS Surveillance") |
| D-SV-RETAIN | Default retention per camera | 3 · 7 · 14 · 30 days; or a quota only | **30 days** (the maintainer's current recorder setting) + disk-full guard, changeable per camera; the camera page notes that offices in Italy/EU are usually expected to keep footage only 24 h to about a week |
| D-SV-PRE | Pre- and post-roll defaults | pre 3 / 5 / 10 s; post 5 / 10 / 30 s | **pre 5 s, post 5 s** (the maintainer's current recorder settings; max pre 30 s); ~3.5 MB RAM per 4 Mbit/s camera; polling (1 s) and Wi-Fi delays fit inside 5 s; post-roll is extended by new events anyway |
| D-SV-PUSH | Allow cameras to push events to the NAS (ONVIF Basic Notification, Hikvision HTTP host) | never · optional, off by default · on when the camera supports it | **optional, off by default (V5)**: needs an inbound port, a firewall row and a change on the camera; ISAPI stream / PullPoint / polling cover the home cameras |
| D-SV-CAMWRITE | May the plugin change camera settings (enable motion, tick "notify center", fix NTP/time zone, set the I-frame interval)? | read-only always · read-only + "Fix on the camera" button with confirmation · automatic | **read-only checks + an explicit fix button** per finding; the Foscam time zone is fixed by hand by the maintainer first |
| D-SV-STOREDEF | Default recording location | largest data volume · the system volume · always ask at first camera | **ask once at the first camera, preselecting the largest data volume** (never the system volume) |
| D-SV-SHARE | Make recordings visible as a share | hidden subvolume only · read-only share "Surveillance" for administrators · read/write share | **hidden by default + a toggle for a read-only administrators' share** (MP4s copyable over SMB/File; deletes only through the plugin, so the index stays right) |
| D-SV-AUDIO | Record camera audio | on by default · off by default, per camera | **off by default** (audio recording is more sensitive legally; ABUS indoors); on per camera |
| D-SV-H265 | H.265 cameras | transcode to H.264 · store as is and show the H.264 sub-stream when the browser cannot decode · VAAPI transcode where possible | **store as is + sub-stream fallback with a notice**; optional on-demand VAAPI transcode on J4125-class hardware later, off by default (R1600 has no GPU) |
| D-SV-MQTT | MQTT / Home Assistant | none (webhooks only) · MQTT client to an existing broker with HA discovery · bundle a broker | **MQTT client to the existing broker** (Home Assistant's), optional, in V5; restream for HA (to stop it opening its own camera sessions) later |
| D-SV-USERS | Family members and colleagues | administrators only · any user with rights on a camera (web and app) | **any user with a camera right**; needs non-administrator sign-in to the web interface and pairing of the Surveillance app for those users (today pairing is open to administrators only, `../phase2/mobile-devices.md` §2), ideally with a per-app scope limited to the plugin |
| D-SV-IMPORT | Imports in V7 | Frigate YAML only · + the previous NAS recorder's camera configuration | **both** (read-only; the home NAS's recorder holds the three cameras with working ports and paths) |
| D-SV-CONT | Continuous recording option | not offered · offered per camera (main) · offered + "sub stream 24/7, main on events" | **offered per camera, off by default**, with a warning that the disks will not sleep; the mixed mode later |
