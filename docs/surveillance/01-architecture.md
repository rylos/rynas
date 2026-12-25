# Surveillance plugin — Phase 0: architecture

Date: 2026-12-13. Status: design draft. Decisions D-SV-* in `04-decisions.md`; research in
`research/`. Same plugin contract as Photos (`../photos/01-architecture.md` §1).

## 1. Packaging and footprint

```
rynas (core .deb)                          rynas-surveillance (.deb, optional)
├── rynas-web  ── /api/v1/plugins/surveillance/… ──┐   ├── /usr/libexec/rynas/rynas-surveillanced
│   proxy + WebSocket upgrade pass-through (§10)   │   ├── /usr/share/rynas/plugins/surveillance/manifest.toml
└── rynasd                                         │   ├── /usr/share/rynas/plugins/surveillance/ui/ (wasm + js)
    storage subvolume, ACLs, sealed secrets,       └──▶├── rynas-surveillanced.socket / .service
    access list, firewall, notify relay (§11)          └── rynas-surveillance.sysusers (user rynas-surveillance)
```

- Plugin id `surveillance`, socket `/run/rynas/plugins/surveillance.sock` (root:rynas 0660),
  manifest and UI like Photos; `Depends` pins rynas of the same version. Not installed: no
  binary, no unit, no menu entry, rynasd does nothing (409 `plugin_not_installed` on its
  routes).
- **Lifecycle differs from Photos**: with **no camera enabled** the daemon is socket-activated
  and exits after 120 s idle (zero RAM). With **at least one camera enabled** it stays resident
  (`--idle-exit 0` behaviour decided at run time: the idle timer only runs while no camera is
  enabled), because RTSP sessions, event sources and the prebuffer must run. The unit has
  `Restart=on-failure` (Photos has `Restart=no`), and rynasd starts it at boot when cameras
  are enabled (a request to the socket).
- Uninstall: units, binary, UI go; index, settings and recordings stay until purge (purge asks
  separately for the recordings subvolume: "Delete recordings").

## 2. Processes and threads

```
browser / app ─HTTPS/WSS─ rynas-web ─Unix─ rynas-surveillanced (user rynas-surveillance)
                session, CSRF,              │
                device token,               ├─ tokio runtime (2 worker threads; I/O only)
                WS upgrade                  │   ├─ per camera: event-source task (§4)
                                            │   ├─ per camera: state machine (events → recording windows)
                                            │   ├─ per stream: RTSP session task (retina) ─▶ StreamHub
                                            │   ├─ API (axum), live WS fan-out, HLS playlists
                                            │   └─ internal feed to rynasd (notify events, §11)
                                            ├─ writer thread per recording volume (blocking I/O, fdatasync)
                                            ├─ index thread (SQLite writer, batched transactions)
                                            ├─ snapshot/export children: ffmpeg subprocess (fallback only)
                                            └─ (V8) analysis pool, 1–2 threads, nice 19, lazy
```

- One process, no per-camera process (2 GB target). Nothing heavy on the async runtime: disk
  and SQLite on their own threads, fed by bounded channels.
- **One upstream connection per camera stream**, fanned out to recorder, prebuffer, live
  viewers and (V5) the restream: cheap cameras allow few RTSP sessions (Foscam).
- Systemd: `User=rynas-surveillance`, `Nice=5`, `CPUWeight=50` (recording must not starve but
  Samba and the UI win), `IOWeight=50`, `MemoryHigh`/`MemoryMax` from §15, `TasksMax=64`,
  `ProtectSystem=strict`, `ProtectHome=yes`, `ReadWritePaths=` state, cache and the recordings
  subvolume(s) only, `PrivateDevices=yes` (until V8 asks for DRM nodes), seccomp
  `@system-service`, **network allowed** (cameras; `RestrictAddressFamilies=AF_UNIX AF_INET
  AF_INET6`), `IPAddressDeny=` nothing by default (cameras may be anywhere on the LAN/VPN).
- State `/var/lib/rynas-surveillance` (SQLite), cache `/var/cache/rynas-surveillance`
  (thumbnails, export temp), both 0700 for the plugin user.

## 3. Crates

| Crate | Content |
|---|---|
| `rynas-surveillance` | daemon (`rynas-surveillanced`) + library: camera model, event sources, RTSP ingest, prebuffer, recorder, index, retention, live, playback, API; `examples/fakecam.rs` (test bench, never packaged) |
| `rynas-surveillance-ui` | Leptos wasm bundle, Web Component `<rynas-surveillance>`, shown at `/surveillance` by the shell; outside the core's size budget (like `rynas-photos-ui`) |
| `rynas-mp4` | own fMP4/MP4 box writer and fragment reader (`ftyp moov … moof mfhd traf tfhd tfdt trun mdat`, progressive `stts stss stsz stco/co64 elst`): zero-copy, `hvc1` for H.265; tested against ffprobe, Chrome MSE, Media3; reusable by Photos |
| `rynas-onvif` (maybe) | thin trait over `oxvif` (MIT) + own SOAP fallback (quick-xml, WS-UsernameToken with clock offset); split off only if the module grows |
| `rynas-api-types::surveillance` | API types shared by daemon, UI, rynas-web and rynasd |
| rynasd module `surveillance_plugin.rs` | rynasd's duties (§11) |

Third-party (all permissive): `retina` (RTSP, MIT/Apache), `h264-reader`, own small H.265
SPS parser, `oxvif`, `reqwest` + digest helper, `quick-xml`, `rusqlite`, `rumqttc` (V5,
Apache-2.0), `str0m` (WebRTC, later). ffmpeg only as a subprocess.

## 4. Camera model and event-source drivers

### 4.1 Camera

```
camera(id, name, enabled, vendor, model, firmware, host, http_port, https_port?, onvif_url?,
       rtsp_port?, driver_events: auto|isapi|onvif_pull|onvif_push|http_push|foscam_poll|nas_motion|none,
       driver_ctl: onvif|isapi|foscam|none, tls_pin?, clock_offset_ms, state, last_error)
stream(id, camera_id, role: main|sub, url_path, codec, width, height, fps, gop_ms, bitrate, audio_codec?)
camera_setting(camera_id, record_mode: events|continuous|off, record_stream: main|sub,
       pre_s, post_s, quiet_timeout_s, merge_gap_s, max_clip_s, keep_days, quota_bytes, audio: bool)
secret: never here (rynasd, §11)
```

- **Host and port as the user typed them are the truth.** URLs returned by the camera (ONVIF
  XAddrs, `GetStreamUri`, snapshot URI) give only path and query; host and port stay the
  configured ones. Needed for NAT, VPNs and the test bench's SSH tunnels (§16).
- Wrong clocks are normal (the Foscams are 29 min off): event times are the **NAS receive
  time**; camera time is kept only for the debug view; ONVIF WS-UsernameToken uses the offset
  measured with `GetSystemDateAndTime` (pre-auth).
- Credentials leave the plugin only towards the camera: Digest preferred over Basic; Foscam's
  `usr`/`pwd` in the query string are **never logged** (URL redaction in one place); HTTPS used
  when the camera offers it (Foscam A: 443), its certificate pinned on first use.
- Login failures back off (1 s → 60 s, stop after 5 bad answers with "check the password")
  so cameras never lock the NAS out (Hikvision `lockStatus`).

### 4.2 Event sources (priority order, auto-selected at setup, user can override)

One trait `EventSource`, one subscription per camera shared by all consumers, producing
`Event { camera, kind: Motion|Pir|Line|Field|Tamper|Io|VideoLoss|Other(String), state:
Start|Pulse|End, received_at, camera_time?, raw }`.

| # | Driver | Mechanism | Home camera | Notes |
|---|---|---|---|---|
| 1 | **Vendor stream** | Hikvision/ABUS `GET /ISAPI/Event/notification/alertStream` (Digest, multipart, parse by local name); later Dahua `eventManager.cgi attach`, Axis | **ABUS** (PIR + VMD) | richer than ONVIF (PIR, smart events); no `inactive` on many firmwares → quiet timeout; `videoloss inactive` heartbeat = watchdog; needs "Notify surveillance center" ticked |
| 2 | **ONVIF PullPoint** | `CreatePullPointSubscription`, long-poll `PullMessages` (PT60S), `Renew` at half the termination, `Unsubscribe` on stop | ABUS backup | the generic default; outbound only; topic table (`CellMotionDetector/Motion` IsMotion, `VideoSource/MotionAlarm` State, line, field, tamper, digital input); unknown topics shown in the debug view |
| 3 | **Push to the NAS** | ONVIF Basic Notification, Hikvision `httpHosts` | — | optional, off by default (D-SV-PUSH, open): needs an inbound listener, a firewall row and a camera configuration change with consent |
| 4 | **Polling** | Foscam `CGIProxy.fcgi?cmd=getDevState`, `motionDetectAlarm == 2`, every 1 s, HTTP keep-alive, visitor account; same shape for other state-only APIs | **Foscam A, Foscam B** | no ONVIF events on that firmware; network only, no disk; edges at poll granularity, absorbed by the prebuffer |
| 5 | **NAS motion** | luma diff on the decoded sub-stream (openh264 / ffmpeg pipe) | — | V8, optional, off by default |
| — | **Manual / external** | `POST events` (API, Home Assistant, MQTT, rynas rules) | — | same pipeline |

- Setup reads capabilities (ONVIF `GetServices`, ISAPI `/ISAPI/Event/triggers`, Foscam
  `getMotionDetectConfig`) and warns when the camera's own detection is off, its schedule is
  empty or "notify center" is not ticked. **Read-only by default**; a "Fix on the camera"
  button with confirmation writes the setting (D-SV-CAMWRITE, open).
- **Health indicator per camera (must)**: events arriving, last event, last recording, with a
  warning when a camera that used to produce events goes quiet for longer than its usual
  pattern. Today at home Foscam A never recorded and Foscam B stopped on 2026-12-05 without
  anyone noticing (`research/cameras-and-events.md`, Appendix).
- Reliability (`research/cameras-and-events.md` §4.4): watchdog per source, reconnect with
  exponential backoff, "events lost since …" shown, no pull-point leaks, walk test showing the
  last raw event per camera.
- **Camera restart (D-SV-RESTART, `src/restart.rs`)**: `POST cameras/{id}/restart` (`manage`,
  audited as `restart`; 409 without a control protocol, disabled or without credentials, 502
  when the camera refuses) sends the control protocol's restart (`drivers::reboot`: ONVIF
  `SystemReboot`, ISAPI `PUT /ISAPI/System/reboot`, Foscam CGI `rebootSystem`) with the stored
  credentials. **Automatic** (`Camera::auto_restart`, default on, migration 11 turns it on for
  existing cameras): on the camera problems' watch tick (every 30 s, RAM only, no request to
  the camera) a camera is restarted when it is enabled, has credentials and a protocol with a
  restart, its event source is subscribed (the control interface answers), and a stream of it
  runs (recorded, or watched live) without video for 10 minutes, with a failure a restart may
  fix (not a refused login, not a missing stream); at most once every 6 hours, counted from
  its last restart (by hand too), which is written to the index (`camera.restart`, JSON)
  **before** the command goes, so neither a crash nor a plugin restart shortens the spacing.
  After a restart the outcome waits for the video: back → `video_back`; the camera answers
  again (after being seen down, or 10 minutes after the command when that was not seen) and
  the video is still missing 10 minutes later → `no_video` and automatic restarts **pause**
  until the video has come back once or a user restarts it; a refused command → `failed`.
  An unreachable camera is never restarted and its wait does not run out (the `offline` alert
  speaks). Alerts: `camera_restarted` (automatic restart sent) and `restart_failed` (refused,
  or no video), through the rules naming `camera_restarted` (the default "Camera problems"
  rule does, older indexes get it once), as `surveillance.camera_restarted` /
  `.restart_failed`; restarts by hand alert nobody. The camera page shows "Restarted at
  HH:MM (automatic)" or "… by <user>", the outcome and the pause; camera settings have
  "Restart automatically when the video is missing" (disabled, with the reason, for a camera
  without a control protocol). Test bench: `--test-restart-timers missing,every,verify,tick`
  (seconds, only with `--trust-uid`; `SURV_RESTART_TIMERS` in `start.sh`) and the fakecam
  quirk `rtspdead` (RTSP on the web port closed until a restart command).

### 4.3 State machine (per camera)

Events → recording windows: `Idle → Recording` on Start/Pulse (flush prebuffer, append live)
→ `PostRoll` after End or `quiet_timeout_s` without pulses → `Idle` after `post_s`; a new event
during PostRoll extends the same window; windows closer than `merge_gap_s` merge; a window
longer than `max_clip_s` keeps recording but rotates files (same event row). Defaults (open
question D-SV-PRE): pre 5 s, post 5 s (the maintainer's current recorder settings), quiet 10 s, merge gap 10 s, max clip 10 min per file
group. The recorder sees only "window open/closed"; modes and schedules (V7) gate whether a
window records and whether it notifies.

### 4.4 V1 API

Types in `rynas_api_types::surveillance` (rynasd ↔ plugin contracts in its `internal` module);
owners per file in `v1-work-packages.md`. Plugin routes are below
`/api/v1/plugins/surveillance/` (rynas-web adds the session user as `x-rynas-user`; the plugin
checks the rights from rynasd's `access.json` + its own `perm` table; a camera the user has no
right on answers 404). rynasd routes are below `/api/v1/surveillance/` (rynas-web forwards them
one by one, `proxy.rs`). Routes not written yet answer 501 `not_available`.

**Plugin** (`rynas-surveillanced`):

| Method | Path | Body → answer | Who |
|---|---|---|---|
| GET | `cameras` | → `CameraList` (each with the asking user's `rights` and the health `level`) | any user (cameras with any right) |
| POST | `cameras` | `CameraInput` → `CameraCreated` | administrators |
| GET | `cameras/{id}` | → `Camera` (overrides + effective settings; never a secret, `credentials_set` only) | any right on the camera |
| PUT | `cameras/{id}` | `CameraInput` → `Camera` | `manage` |
| DELETE | `cameras/{id}` | → 204 | administrators |
| GET | `cameras/{id}/status` | → `CameraHealth` | any right |
| GET | `status/cameras` | → `HealthList` | any user (cameras with any right) |
| POST | `cameras/{id}/probe` | → `ProbeResult` (stored credentials) | `manage` |
| GET | `cameras/{id}/checks` | → `SetupChecks` (read-only findings) | `manage` |
| GET | `cameras/{id}/snapshot.jpg` | → `image/jpeg` | `live` |
| POST | `cameras/{id}/walk-test` | `WalkTestStart` → `WalkTest` | `manage` |
| GET | `cameras/{id}/walk-test` | → `WalkTest` (last raw events, kinds seen) | `manage` |
| DELETE | `cameras/{id}/walk-test` | → `WalkTest` (stopped) | `manage` |
| GET | `settings` | → `Settings` (global defaults, D-SV-FLEX) | administrators, users with `manage` on a camera |
| PUT | `settings` | `Settings` → `Settings` | administrators |
| GET | `permissions` | → `Permissions` | administrators |
| PUT | `permissions` | `Permissions` → `Permissions` (whole table) | administrators |
| POST | `internal/sync` | → 202 (read `access.json` again) | root (rynasd) |
| POST | `internal/secrets` | `SecretsDelivery` → `SecretsAck` | root (rynasd) |
| POST | `internal/probe` | `internal::ProbeRequest` (credentials in the body, used once) → `ProbeResult` | root (rynasd) |
| POST | `internal/discover` | `DiscoverRequest` (with the UDP port rynasd opened) → `DiscoveryResult` | root (rynasd) |

**rynasd** (`surveillance_plugin.rs`; 409 `plugin_not_installed` without the plugin):

| Method | Path | Body → answer | Who |
|---|---|---|---|
| GET | `surveillance/cameras/{id}/secret` | → `CameraSecretState` (set, user name; never the password) | administrators |
| PUT | `surveillance/cameras/{id}/secret` | `CameraSecretInput` → `CameraSecretState` (sealed with rynasd's age key, delivered to the plugin) | administrators |
| DELETE | `surveillance/cameras/{id}/secret` | → `CameraSecretState` | administrators |
| POST | `surveillance/cameras/test` | `CameraTestRequest` → `ProbeResult` (test before save, nothing stored) | administrators |
| POST | `surveillance/discovery` | `DiscoveryRequest` → `DiscoveryResult` (firewall reply hole while it runs) | administrators |
| POST | `surveillance/sync` | → 204 (access list rewritten, full credentials delivery) | administrators |

Add-camera flow: discovery (or a typed address) → `cameras/test` with the password → `POST
cameras` (no secret) → `PUT cameras/{id}/secret` → rynasd delivers → the plugin probes, picks the
event source (`auto` = vendor stream → ONVIF PullPoint → polling; push only when chosen) and
starts it; the camera page shows the health indicator, the setup findings and the walk test.

## 5. RTSP ingest and prebuffer

- `retina` session per recorded stream, TCP interleaved, Digest; frames carry 90 kHz
  timestamps, key-frame flag and parameter sets. Codec, resolution, fps, **measured GOP** and
  bitrate shown per stream; warning when the GOP is longer than the pre-roll (H.264+/H.265+
  smart codecs) with the advice to set a 1–2 s I-frame interval.
- **Prebuffer**: per recorded stream a ring of complete GOPs (`Arc<Bytes>` frames) covering
  `pre_s` + one GOP, in RAM, always starting at an IDR. Cost ≈ bitrate × (pre + GOP): 4 Mbit/s
  × 7 s ≈ 3.5 MB per camera (ABUS 1080p, Foscams 720p/960p); shown in the UI per camera and in total.
- The same ring gives live viewers their **first frame at once** (sent from the last key
  frame).
- Event-only keeps the RTSP session open all the time (network and a little CPU, no disk).
  Continuous mode writes all the time (disks never sleep; the UI says so).
- Stream loss: reconnect with backoff; a gap is recorded as a gap (the window stays open,
  a new file starts after the reconnect).

## 6. Recording and storage layout

```
/var/lib/rynas-surveillance/surv.db          SQLite WAL (system volume)
/var/cache/rynas-surveillance/               thumbnails (JPEG), export temp, HLS init cache
<volume>/@surveillance/                      btrfs subvolume: no snapshots, NOCOW, no compression
                                             (one per volume: several recordings folders, below)
  .rynas-surv-meta                           dir uuid + db uuid (catches swapped disks, two writers: flock)
  <camera-id>/<main|sub>/YYYY/MM/DD/HHMMSS-<rec-id>.mp4    fMP4, ≤ 60 s each
  exports/                                   user exports, outside retention
```

- **Format** (D-SV-FORMAT): fragmented MP4 on disk, self-describing and playable by any
  player; init (`ftyp`+`moov`) at the head, then one `moof`+`mdat` per GOP (or per 1 s for long
  GOPs), one `write` per fragment, `fdatasync` at file close and every 10 s while recording.
  Never transcoded; H.264 and H.265 stored as received. Audio track only when the camera's
  audio is enabled for recording (D-SV-AUDIO, open): AAC as is; G.711 stored as `ulaw`/`alaw`
  (playable in export via ffmpeg, live via WebRTC later).
- **Subvolume** (D-SV-STORE): rynasd creates `@surveillance` on the chosen volume (default:
  the largest data volume, open question), sets `chattr +C` on the subvolume root before any
  file (new files inherit NOCOW, which also turns off compression and checksums for them),
  excludes it from rynas snapshot schedules and backup sources by default (snapshots would
  keep deleted video alive and fill the volume), and grants `rynas-surveillance` rw ACLs.
  NOCOW costs data checksums on these files only; on rynas' md RAID + btrfs layouts btrfs
  could detect but not repair them anyway. On non-btrfs volumes: a plain folder.
- **Several recordings folders** (maintainer, 2026-12-15, D-SV-SPACE-FOLDERS): one
  `@surveillance` per volume, made by rynasd as above, each with a stable id (never given
  again), a free-space margin and an optional size cap (§8). rynasd keeps them in
  `<state>/surveillance/storage.json` (`folders`, `next_id`; the first folder also as
  `volume`/`path`, so an older rynasd still reads it) and hands them to the plugin in
  `/run/rynas/surveillance/storage.json` (`StorageFile.folders`); a file of the single-folder
  form is folder 1 with the default margin and no cap (both sides migrate it). The unit's
  drop-in lists every folder as `ReadWritePaths=-<path>` (`-`: a folder whose volume is not
  mounted does not stop the plugin). Routes (administrators): `PUT /v1/surveillance/storage`
  sets the first folder's volume (refused while it holds recordings); `POST …/storage/folders`
  adds one on a volume without one (plugin restarted: its sandbox needs the path);
  `PUT …/storage/folders/{id}` changes margin and cap (the plugin's `sync` reads them, no
  restart); `DELETE …/storage/folders/{id}` is refused while it holds recordings, while its
  volume is not there and for the only folder (the empty folder stays on the volume). The
  plugin's `DELETE storage/folders/{id}/recordings` deletes a folder's unlocked recordings
  first (409 with the count of locked or open ones left).
  Every `recording` row has its `folder_id` (migration 10; older rows are folder 1). Each
  camera has a folder (`Settings.folder_id`, 0 = the first one, global default or per camera);
  a clip stays in the folder it began in, the next one goes to the camera's folder now.
  Recordings already made stay where they are: timeline, playback, thumbnails, downloads and
  exports read each row from its own folder (`Roots`); a row of a folder no longer known is
  skipped like a file gone. Recovery runs per folder (at the start for all, after a `sync`
  only for folders added or moved, never under a recorder writing there). A folder whose
  volume is gone is skipped by every deletion: its rows stay until it is back.
- Optional read-only share "Surveillance" over the subvolume for administrators (SMB, File),
  no recycle bin (D-SV-SHARE, open).
- **Crash recovery**: at start, the tail of each file left open is truncated to the last
  complete fragment and its row inserted; at most ~10 s lost. If `surv.db` is lost it is
  rebuilt by scanning the files (`moov` → codec, `tfdt`/`trun` → times and fragment index);
  a single file the index does not know (its row never reached the disk) is indexed again the
  same way. A folder whose volume was missing at the start is recovered once it is back, before
  anything is written there.
- **Disk writes only during events** (event-only): nothing is written between events, not
  even status (kept in RAM). Logs only on state changes, rate-limited (the journal is on a disk
  too).

## 7. Index (SQLite)

```
camera, stream, camera_setting                  -- §4.1
sample_entry(id, codec, avcc_hvcc BLOB, width, height)
recording(id, camera_id, stream_id, file, start_90k, end_90k, bytes, sample_entry_id,
          frag_index BLOB,            -- per fragment: byte offset, start, duration, key (varints)
          event_id?, locked, gap_before)
event(id, camera_id, kind, source, start_ms, end_ms, peak_state, snapshot?, notified, data_json)
event_review(event_id, user, reviewed_ms)
lock(id, camera_ids, from_ms, to_ms, note, by_user, expires_ms?)   -- protected ranges
perm(camera_id | '*', principal: user|group, live, playback, export, ptz, alerts, manage)
mode(id, name, per_camera_json), schedule(...), rule(...)          -- V7 / V5
meta(key, value)
```

- Times: Unix-epoch 90 kHz (`start_90k`), NAS clock; one per-fragment index (not per frame:
  per-frame data lives in the `trun` boxes, read only to cut inside a GOP).
- Writes batched by the index thread: one transaction per fragment batch (≈ every 10 s while
  recording), one per event change. Nothing written while idle.
- Timeline queries: covering index `(camera_id, start_90k)` on `recording` and `event`;
  per-day totals table for the calendar.

## 8. Retention

- Per camera: `keep_days` and `quota_bytes` (either or both); default 30 days, the maintainer's
  current setting (D-SV-RETAIN).
  Whole files deleted oldest first; locked ranges and exports never; batches with one
  directory `fsync`.
- **At the camera's limit** (`Settings.limit_action`, maintainer 2026-12-15,
  D-SV-SPACE-LIMIT): `delete` (default) deletes its oldest files as above; `stop` deletes
  nothing: the recorder opens no new file or clip (live keeps working), the health error is
  `limit_reached` and an alert fires once per episode (`AlertProblem::LimitReached`); it
  records again once under the limit (after files are deleted or unlocked, or the limit is
  raised: re-checked at file close, after a clip deletion, an unlock, a settings change and at
  every cleanup). "Over" means an unlocked file older than `keep_days`, or the camera's files
  at or above `quota_bytes`.
- **A wall clock that jumps forward** by more than a day (dead battery, wrong time server)
  would make every recording look too old: for 24 h nothing is deleted by age, and an old file
  does not stop a camera with `stop`; quotas, margins and caps go on. The wall clock is compared
  with the boot clock, both kept in `meta`, so a restart of the daemon changes nothing; a NAS
  that was off for more than a day waits those 24 h too.
- **Free-space margin and size cap per folder** (D-SV-SPACE-MARGIN, D-SV-SPACE-CAP): each
  folder keeps free max(margin, 1 hour of the current total bitrate written there); the
  margin is a percent of the volume (default 10 %, 1–90) or a fixed size. Below it, or when
  all recordings in the folder (locked and open ones included) reach its optional cap, the
  oldest unlocked closed files of every camera in that folder go, whatever the cameras' own
  limits or limit behaviour; a file that cannot be removed keeps its row and the next ones go
  in its place. Each camera whose files went gets one `rotation` alert per
  episode (an episode ends after 24 h without another rotation); `disk_full` (recording
  stopped) stays for when nothing more can be freed.
- **When it runs** (D-SV-SPACE-RUN): a camera's own limits when one of its files closes; each
  folder's guard every 10 s while its writer records; the whole **cleanup** at the plugin's
  start (after recovery), once a day (a timer in the plugin), after a settings change, a
  folder change from rynasd, a deleted camera with kept recordings and a folder's recordings
  deleted: every camera with recordings (stopped, offline, disabled and removed ones too),
  every camera stopped at its limit, every folder's margin and cap, then the removed cameras
  left without recordings deleted for good. The cleanup reads the index and does one
  `statvfs` per folder; it writes to the disks only when something is due.
- **A removed camera** (D-SV-SPACE-REMOVE): `DELETE cameras/{id}?recordings=delete|keep`
  (default `delete`, what the route always did). `keep`: the camera row stays marked
  `removed_ms` (no source, no recorder, not in the camera list; its settings, snoozes and
  webhooks go), its recordings, locks and permissions stay; `GET cameras` lists it in
  `removed` (name, when, bytes) for users with `playback` on it; timeline lanes say
  `removed`; its files follow the global `keep_days` (no quota, always `delete`) and count in
  their folders' margins and caps; the camera row goes with its last recording. Kept or not,
  the camera leaves the alert rules that name it; a rule left without cameras is switched off.
- Projected days per camera from the measured bitrate and event duty cycle shown on the
  storage page (later).
- Later (not phase 1): tiered retention ("main stream N days, sub stream M days").

## 9. Live and playback

| Path | Use | Milestone |
|---|---|---|
| **MSE over WebSocket** (`GET cameras/{id}/live?stream&codecs`, WS) | browser live: JSON hello with codec strings → client checks `MediaSource.isTypeSupported` → binary init segment + one fMP4 fragment per frame/GOP; `drop` message on slow clients (jump to the latest key frame); first frame from the prebuffer | V3 |
| **HLS fMP4** (`live.m3u8` LL-HLS, `vod.m3u8?from&to`) | Android (Media3), Safari/iOS; VOD segments are **byte ranges of the stored fragments** (`EXT-X-MAP` = init, no remux) | V3 (live), V4 (VOD) |
| **`view.mp4?from&to`** | progressive MP4 for any range (new `moov` built from the fragment index + Range over existing `mdat` bytes), ETag, Range; download and export | V4 |
| **WebRTC** (str0m, WHEP-style) | lowest latency, two-way audio | after V6 |

- Grid tiles use the sub-stream, a maximised tile the main stream; switching keeps the old
  frame until the new key frame arrives.
- **Done in V3** (`v3-work-packages.md`): one RTSP session per (camera, stream) shared by the
  recorder and every viewer (`Ingest::watch` leases; a stream nobody records starts with its
  first viewer and stops 10 s after the last). The WebSocket sends one fragment per frame from
  the prebuffer's newest key frame; the client acknowledges what it received every 250 ms
  (`LiveClientMsg::Ack`), because the socket, proxy and TCP buffers between plugin and browser
  hold megabytes and hide a slow reader from the server's own writes; more than 1.5 s behind →
  `drop`, resume at a key frame once the bytes in flight drained (or after 3 s of silence).
  LL-HLS (`cameras/{id}/hls/{stream}/index.m3u8`, parts of ≈ 0.5 s, blocking reloads) for
  Android and Safari, one muxer per watched stream while somebody fetches.
- **H.265** (D-SV-H265, open): stored as is; when the browser cannot decode it, the sub-stream
  (H.264 on most cameras) is served with a notice; no transcode by default; optional on-demand
  VAAPI transcode only where a GPU decodes HEVC (J4125). The home cameras are H.264.
- Snapshot (`cameras/{id}/snapshot.jpg`, event thumbnails): camera snapshot URI first (Foscam
  `snapPicture2`, ISAPI picture, ONVIF `GetSnapshotUri`), else ffmpeg on one key frame from
  the prebuffer. Taken at event start, stored in the cache (system volume).

### 9.1 Playback navigation

Goal: answer "what happened?" in a few seconds, with one screen and the same model on the web
and the phone. Research notes kept locally; decision D-SV-PLAYNAV.
UI texts below are illustrative (en), translated like the rest of the plugin.

#### 9.1.1 One screen: player + timeline + events

- **Timeline** in the rail opens one screen: the **player** on top, the **timeline** and the
  **event list** below it as two views of the same data (tab and swipe on the phone, side by
  side on the desktop). Live is one tap away (a "Live" button returns to now); the Live page's
  tiles open this screen at "now" with that camera. No separate "Events" vs "Recordings" places:
  the rail's Events entry opens the same screen in list view.
- **Default range: the last 24 hours** across the cameras the user may play (not "pick a date").
  The header shows the range, the camera filter and the type filter; a calendar button changes
  the day.
- **Deep links**: `/surveillance/timeline?cam=<id>&t=<ms>[&to=<ms>]` opens a camera at a time (a
  range selects it for export); push notifications, event shares and "copy link at this time"
  use it; the Android app registers the same path (App Links), so a link opens the app.

#### 9.1.2 What appears on the timeline

| Footage | Look | Notes |
|---|---|---|
| **Event clip** (event-only recording) | solid block in the colour of the strongest event kind inside (motion, PIR, line/field, tamper, I/O, external; V8 person/vehicle) | merged events are one block (§4.3); the block's height or saturation = **activity density** (number of event pulses per bucket) |
| **Continuous segment** (per-camera continuous mode) | pale band | event blocks drawn on top; quiet continuous parts can be fast-forwarded (§9.1.4) |
| **Manual recording** (D-SV-MANUAL) | outlined band with a hand icon; tooltip/card shows who started it, planned and actual end | events detected inside are still drawn on top; a running one grows live with a "recording, 42 min left" chip |
| **Gap** (camera offline, disk full, events lost) | hatched strip with the reason | from `recording.gap_before` and the health log; never a silent hole |
| **Lock** | small padlock over the range | locks with note and expiry (§7 `lock`) |
| **Not reviewed** | bold card border and a dot | per user (§9.1.6) |

- **Compressed quiet time** (default for event-only cameras): a gap without footage longer than
  10 min is drawn as a thin break labelled "quiet 2 h 14 min", so a day of events fits on one
  screen; a toggle ("Real time") switches to a linear scale. Continuous cameras use the linear
  scale. In multi-camera view the breaks are computed on the union of the shown cameras, so
  lanes stay aligned.
- **Event cards** are anchored at their start time beside the bar: snapshot (D-SV-SNAP), kind
  icon and colour, time, duration, camera name, a padlock or hand icon when locked/manual.
- **Zoom** levels: day → 6 h → 1 h → 10 min → 1 min; key frame thumbnails appear along the bar
  from the 1 h level (one per visible slot, like Sightline's ~1 frame per minute of history at
  the day level, denser when zoomed).

#### 9.1.3 Web (desktop and tablet in landscape)

```
┌ rail ┬───────────────────────────────────────────────┬─────────────────────┐
│      │ [Last 24 h ▾] [cameras ▾] [kinds ▾] [cal] Live│ Events (12, 5 new)  │
│      │                                               │ ┌─────────────────┐ │
│      │              player (1 camera or 2×2 sync)    │ │snap│ 14:02 PIR  │ │
│      │                                               │ │    │ ABUS · 38 s│ │
│      │ |◀ ◀ ▶ ▶|  0.5× 1× 2× 4× 8×  14:02:31 dl lock │ └─────────────────┘ │
│      ├───────────────────────────────────────────────┤ …                   │
│      │ Foscam A ▕▁▁█▁│quiet 2 h│▁▅█▁▁▏                │                     │
│      │ ABUS     ▕▁▃▁▁│         │▁▁▁▇▁▏ ← playhead     │                     │
│      │ 00   06        12        18        24          │                     │
└──────┴───────────────────────────────────────────────┴─────────────────────┘
```

- **Horizontal timeline** under the player, **one lane per camera** (all shown cameras, sorted
  as on the Live page); clicking a lane makes that camera the main player **keeping the time**.
- **Hover scrub**: moving the pointer over a lane shows a floating key frame thumbnail with the
  time; dragging the playhead updates the player picture continuously (key frames while moving,
  exact frame on release).
- **Event list** on the right (below on narrow screens), newest first, grouped by hour, infinite
  scroll by cursor; selecting a card seeks the player to `start − pre_s` and plays; the playing
  card is highlighted and follows playback.
- **Sync view**: select 2–4 cameras (checkboxes in the camera filter or Shift-click lanes) → 2×2
  grid played on one clock; a click on a tile maximises it at the same time.
- **Export**: press `I`/`O` or drag the two range handles that appear with "Select range";
  the range covers the selected lanes; buttons: Download MP4 (`view.mp4`), Merge cameras (one
  file per camera in a zip), Share link (rynas share link with expiry, needs `export`), Lock
  with note. Long ranges become a task with progress (§9 export).
- **Keyboard shortcuts** (shown by `?` and in a corner hint of the player; only when focus is
  not in a text field):

| Key | Action |
|---|---|
| `Space` / `K` | play / pause |
| `J` / `L` | slower / faster (0.5×, 1×, 2×, 4×, 8×, 16×) |
| `←` / `→` | −10 s / +10 s (`Shift`: −1 min / +1 min) |
| `,` / `.` | one frame back / forward (paused) |
| `N` / `P` (also `]` / `[`) | next / previous event (respects the filters, crosses midnight) |
| `Shift+N` / `Shift+P` | next / previous **unreviewed** event |
| `PageUp` / `PageDown` | previous / next day |
| `Home` / `End` | first footage of the day / latest footage |
| `+` / `-`, `0` | zoom the timeline in / out, fit the day |
| `1`…`9` | make camera lane n the main player |
| `G` | toggle grid (sync view) / single |
| `I` / `O`, `E` | range start / end, export the range |
| `R` | mark the selected or playing event reviewed (`Shift+R`: all shown) |
| `M` | mute / unmute (when the recording has audio) |
| `F` | full screen |
| `V` | back to live |
| `Esc` | clear selection, close dialogs, leave full screen |
| `?` | shortcut sheet |

#### 9.1.4 Playing: next event, skipping quiet time, speed

- **Play through events**: when a clip ends, playback goes on with the next footage of the same
  camera (or the next event of any shown camera in "All cameras" mode), skipping gaps without a
  pause; a small "→ 16:40 Foscam B" toast says where it jumped. This is the default for
  event-only cameras ("play the day").
- **Next / previous event** buttons beside play; long-pressing them (or `Shift+N`) jumps to the
  next unreviewed one. Across midnight they continue into the next/previous day.
- **Smart speed** (toggle, on by default for continuous and manual recordings): parts with no
  event play at 8× with a "fast" badge, event blocks at the chosen speed; turning it off plays
  everything at the chosen speed.
- Speeds 0.5×–4× play every frame; 8× and 16× play key frames only (the server sends only key
  frame samples, as a commercial NVR app does at its top speed), so the network and the NAS cost stay
  bounded.
- Reverse playback: frame stepping back and −10 s only (no continuous reverse in phase 1).

#### 9.1.5 Android (RyNAS Surveillance, portrait first)

```
┌──────────────────────────┐
│ player 16:9      ◀◀ ▶ ▶▶ │  double-tap left/right: ∓10 s · long-press: 2× while held
│ 14:02:31  1×  dl lock [] │  swipe down: back to live · swipe left/right: prev/next event
├──────────────────────────┤
│ Today ▾  [All cams ▾] [=]│  swipe the header left/right: previous/next day
│ [Timeline] [Events 5]    │  swipe between the two views
│ 14:10 ┃                  │
│ 14:02 █ ┌──────────────┐ │  vertical timeline, now at the top, time runs down
│       █ │snap PIR ABUS │ │  cards anchored at their time; tap = play
│       ┃ └──────────────┘ │  drag the bar = scrub (player follows); pinch = zoom
│ ┄ quiet 2 h 14 min ┄     │  double-tap the bar = zoom in/out
│ 11:48 ▅ ┌──────────────┐ │  long-press a card = select (export, lock, reviewed)
└──────────────────────────┘
```

- **Vertical timeline** under the player, now at the top, time running down; the playhead is a
  fixed horizontal line in the middle and the bar scrolls under it (one-handed scrubbing with
  the thumb; fling for long jumps, the player shows key frames while it flies and settles on
  the exact frame when the scroll stops). Compressed quiet time as on the web.
- **Gestures**: pinch on the bar = zoom (day ↔ 1 min); double-tap on the bar = zoom in one step
  around the tap (double-tap again = back); double-tap left/right half of the player = ∓10 s;
  long-press on the player = 2× while held (release returns); swipe left/right on the player =
  previous/next event; swipe down on the player = back to live; swipe left/right on the date
  header = previous/next day; dragging the bar past midnight continues into the previous day
  (no hard stop).
- **Events view**: the same cards in a list (newest first, grouped by hour), with filter chips
  (cameras, kinds, manual, unreviewed); tapping a card plays it in the player above without
  leaving the list.
- **Landscape**: full-screen player with a horizontal mini scrubber showing event ticks and
  the next/previous buttons; the vertical timeline returns in portrait. Picture-in-picture
  keeps playing.
- **Multi-camera**: "All cameras" shows lanes as thin parallel vertical bars (up to 4) with the
  cards of all cameras; a 2×2 synced grid in landscape; tapping a tile makes it the main camera
  at the same time.
- **Download / share**: long-press a card or select a range on the bar (two handles) → Download
  (saved to the phone's Movies/RyNAS Surveillance via MediaStore), Share (Android share sheet
  with a rynas share link with expiry, needs `export`), Lock.
- **Push → moment**: the notification opens this screen at `start − pre_s` with the event card
  selected and playing (target ≤ 2 s on LAN, V6). The snapshot in the notification is hidden on
  the lock screen unless the user enables it (privacy).
- **Media3**: HLS VOD (§9) with ExoPlayer **scrubbing mode** (`setScrubbingModeEnabled`, Media3
  1.8+) while the bar is dragged; key frame thumbnails decoded with `MediaCodec` from the
  key-frame endpoint (§9.1.7); a small disk cache (thumbnails, day summaries, last viewed
  segments) for slow links.

#### 9.1.6 Calendar, filters, review state

- **Calendar** (month grid, opened from the date header): each day shows a **density bar**
  (24 hourly cells, shaded by event count of the filtered cameras and kinds), a **dot for
  unreviewed events** (colour of the strongest kind), a hand icon when a manual recording exists;
  days without footage are dimmed and not selectable; days beyond retention are struck out;
  future days are disabled. The calendar follows the active filters. "Last 24 hours", "Today",
  "Yesterday" are shortcuts above the grid. On the phone, swiping the grid changes the month.
- **Filters**: cameras, kinds (each event kind, "Manual", "Continuous"), "Unreviewed only",
  "Locked only"; remembered per user and device (web: local storage; app: preferences), with
  "Clear" and "All"; a filter never changes the date or the playhead.
- **Reviewed** (per user, as in V5's review items): an event becomes reviewed when its clip has
  been played for ≥ 50 % or ≥ 5 s, or with `R` / "Mark reviewed" (one, selection, all shown);
  counters "5 new" on the Events tab and in the rail. Reviewed state is a small write to SQLite
  on the system volume, never to the recordings volume.

#### 9.1.7 What the API must provide

All below `/api/v1/plugins/surveillance/`, `playback` right on each camera (thumbnails and key
frames included), 404 for cameras without it; times in ms since the epoch (UTC), days computed in
the **NAS time zone** sent with every summary (DST days are 23 or 25 h long; the client renders
local hours from the zone).

| Method | Path | Answer | Notes |
|---|---|---|---|
| GET | `timeline/calendar?month=YYYY-MM&cameras=&kinds=` | per day: recorded seconds, event counts per kind, unreviewed count, `manual`, 24 hourly event counts, `beyond_retention` | from the per-day totals table (§7); < 20 ms |
| GET | `timeline/day?from=&to=&cameras=&kinds=` | per camera: `spans` (start, end, footage `event`/`continuous`/`manual`, event kind, lock, gap reason), `density` (event pulses per 1 min bucket, run-length encoded), `quiet` breaks (≥ 10 min), events (id, kind, start, end, snapshot id, reviewed, manual user) | one request draws the whole screen; ETag; `?since=<rev>` returns only changes for a live-updating "today" |
| GET | `events?from=&to=&cameras=&kinds=&reviewed=&cursor=&limit=` | event cards, newest first, cursor pagination | list view and search |
| GET | `events/next?t=&dir=next\|prev&cameras=&kinds=&unreviewed=` | the next/previous event (any day) | used at day edges; inside the loaded day the client computes it |
| POST | `events/review` | `{ids \| filter}` → counts | per user |
| GET | `events/{id}/snapshot.jpg?w=` | JPEG, `Cache-Control: private, immutable` | 160/320/640 px variants cached on first request |
| GET | `cameras/{id}/keyframes?from=&to=&step_ms=` | key frame index: time, recording id, byte offset, size (one per `step_ms` slot, nearest key frame) | from `recording.frag_index`, no disk read of the recordings |
| GET | `cameras/{id}/keyframe?t=` | one key frame as a tiny fMP4 (init + one fragment with the IDR, parameter sets included), `immutable` (but for a `t` of the last minute) | **client decodes** it (WebCodecs `VideoDecoder`, Android `MediaCodec`); a byte range of the stored file, no NAS CPU |
| GET | `cameras/{id}/thumb.jpg?t=&w=` | JPEG of the nearest key frame | fallback when the client cannot decode (no WebCodecs, H.265 without a decoder); ffmpeg one-shot on the key frame, `nice 19`, cached in `/var/cache` (LRU, 256 MB default), generated only on request (the disk is awake because it is being read) |
| GET (WS) | `cameras/{id}/{stream}/play` | MSE playback over WebSocket: JSON `seek {t}`, `rate {x}`, `keyframes_only`, `pause`; server answers init + fragments from the key frame ≤ t, **cancels the in-flight send on every seek** | web playback and scrubbing; same framing as live (§9) so the player code is shared |
| GET | `cameras/{id}/vod.m3u8?from=&to=` | HLS VOD from byte ranges (§9), `EXT-X-PROGRAM-DATE-TIME` per segment, gaps as `EXT-X-GAP`/discontinuities | Android and Safari |
| GET | `view.mp4?camera=&from=&to=` | progressive MP4 (§9) | download, share link target |
| POST | `exports`, `locks` | range, cameras, note, expiry → task / lock | V4 export and locks |

- The client keeps the loaded day in memory; next/previous event, compressed quiet time, density
  rendering and filters on the loaded day are computed locally (no request per click).
- Key frame bytes: 1080p H.264 IDR ≈ 50–150 KB; the client asks only for the slots visible at
  the current zoom, at most 6 in flight, cancels the ones scrolled away, caches decoded
  thumbnails (web: in memory + Cache API; app: disk LRU). Over slow links (measured by the
  client) the slot density halves and event snapshots stand in for key frames.
- Optional later (with D-SV-CONT's mixed mode): when the sub-stream is recorded too, key frames
  and 8×/16× scanning use it (≈ 10× fewer bytes), which helps remote phones most.

#### 9.1.8 Performance targets (measured in V4/V6 on the QNAP J1800 and the DS920+)

| Step | Target (LAN) | Remote (web access, 20 Mbit/s, 50 ms RTT) |
|---|---|---|
| `timeline/day` for 3 cameras, 1 day | < 30 ms server, screen drawn < 300 ms after opening | < 600 ms |
| `timeline/calendar` month | < 20 ms server | < 300 ms |
| Scrub thumbnail visible while dragging (cached key frame / new key frame) | < 50 ms / < 150 ms | < 50 ms / < 400 ms |
| First frame after a seek or a tap on an event card | < 200 ms (QNAP, web and app) | < 600 ms |
| Next / previous event within the loaded day | < 200 ms to the first frame | < 600 ms |
| Push tap → clip playing (app) | ≤ 2 s | ≤ 4 s |
| Synced 2×2 playback | cameras within 100 ms of each other | within 250 ms |
| Memory | web: ≤ 200 decoded thumbnails kept (≈ 10 MB); app: ≤ 32 MB thumbnail cache in RAM | — |

## 10. What rynas-web must add

- **WebSocket / HTTP upgrade pass-through in the plugin proxy** (`crates/rynas-web/src/plugins.rs`
  `forward`). The listeners already serve upgrades (`serve_connection_with_upgrades` in
  `tls.rs`, `with_upgrades()` in `listen.rs`); the proxy streams plain HTTP only. Needed:
  after the usual session, CSRF (Origin check for WS) and device checks, forward the
  `Upgrade`/`Connection` headers, take `hyper::upgrade::on` on both the client request and the
  plugin's 101 answer, then copy bytes both ways (`tokio::io::copy_bidirectional`) until either
  side closes. Device sessions: the stream ends when the device session ends (as SSE does).
  Browsers over HTTP/2 open a separate HTTP/1.1 connection for WebSocket unless the server
  enables extended CONNECT (RFC 8441); not needed in V3.
  **Done (2026-12-13)**, generic for every plugin (`plugins.rs` `forward_upgrade`/`splice`,
  `RynasdClient::send_upgrade`): a `GET` over HTTP/1.1 with `Connection: Upgrade` +
  `Upgrade: websocket` passes the usual session middleware (cookie or device bearer; no CSRF
  header for a GET); a cookie session must also send an `Origin` equal to `Host` (scheme
  http/https, default port optional, otherwise 403 `csrf`), a bearer needs none. The
  handshake goes to the plugin with `x-rynas-user`, `Connection`/`Upgrade` set by the proxy
  and the client's `Sec-WebSocket-Key/Version/Protocol/Extensions`; a `101` returns
  `Sec-WebSocket-Accept/Protocol/Extensions` and the two upgraded streams are copied both
  ways; any other answer passes through like a normal plugin answer. The plugin deadline
  covers only connection + answer head; the spliced stream ends when either side closes,
  when the session is no longer valid (checked every 30 s: logout, browser idle/absolute
  timeout, device token expired or revoked — as SSE) or after 5 min without a byte either way
  (`UPGRADE_IDLE`: the plugin pings). At most `MAX_UPGRADES_PER_USER` = 32 upgraded
  connections per user (browser sessions and paired devices together), 429 `rate_limited`
  with `Retry-After` beyond. HTTPS `:8443` keeps h2 + http/1.1 ALPN without extended CONNECT,
  so browsers use HTTP/1.1 for WebSocket; the plain port is HTTP/1.1 only; rynas-caddy proxies
  WebSocket to the plain port as HTTP/1.1. Tests: `crates/rynas-web/tests/plugin_ws.rs`.
- Long-lived HTTP responses (alertStream-like SSE `events/stream`, HLS blocking reloads):
  no proxy timeout on streaming bodies (already the case for SSE).
- Bearer accepted on all plugin routes (already), including WS and HLS (Media3 sends the header).
- Nothing else: the plugin manifest, UI files and 404 without the plugin are the existing
  contract.

## 11. rynasd duties (`surveillance_plugin.rs`)

Direction is **rynasd → plugin only** (as for Photos): rynasd calls the plugin's socket as
root; the plugin never calls rynasd. Messages from the plugin to rynasd travel on a feed
rynasd keeps open.

| Duty | How |
|---|---|
| Installed? | manifest + system user resolve (inotify on the plugins' folders, as Photos) |
| Recording storage | create `@surveillance` on the chosen volume, `chattr +C`, exclude from snapshot schedules and backup sources, rw ACL for the plugin user, the path in `/run/rynas/surveillance/storage.json`; move to another volume on request (task) |
| **Secrets** | camera user/password entered in the UI go to a rynasd route (`PUT /api/v1/surveillance/cameras/{id}/secret`, administrators), **sealed with rynasd's age key** (`SecretBox`, as backup, UPS and notification secrets) in `<state>/surveillance/secrets.json`; never returned by any API; delivered unsealed to the plugin over its socket (`POST internal/secrets`, root only) at the plugin's start and on change; the plugin keeps them in memory only (zeroized on drop), never in its DB, logs or exports. A "test" before saving sends the password to the plugin in the request body, used once, never stored |
| Access list | `/run/rynas/surveillance/access.json`: users, their groups, administrator flag (as `libraries.json`), revision; rewritten on users/groups applies; `POST internal/sync` |
| Notify relay | a long-lived `GET internal/feed` (NDJSON) to the plugin while its unit is active (never to a stopped unit: a connection would start it; the plugin says `bye` when it stops): alerts raised by the plugin's rules become rynas-notify events (source `surveillance`, opt-in category `surveillance`, code `surveillance.motion`; camera problems `surveillance.offline`, `.online`, `.disk_full`). **Done in V5** (`surveillance_plugin/feed.rs`); events lost as an alert is later |
| Push routing | the plugin names the users (rule audience ∩ `alerts` right ∩ not snoozed); rynasd pushes to their devices directly (`Engine::push_direct_with`, payload `surveillance`), and rynas-notify never delivers category `surveillance` to `device` targets through rules; e-mail, ntfy and the other targets get it through rules naming the category when the plugin's rule asks (`notify`), with the name and link, never the picture. **Done in V5** |
| Firewall | while a WS-Discovery scan runs, accept replies to the probe's source port (the rynas firewall drops unicast replies to a multicast probe otherwise); a row for the push listener when D-SV-PUSH is on |
| Boot | at rynasd's start a stopped plugin gets one request (it stays while a camera is enabled, else leaves after its idle time). **Done in V5** (`Svc::boot_start`) |
| Config backup | the plugin's DB (settings, permissions, events without video) as an optional part of `.rynasbak`; secrets stay sealed in rynasd's state |

## 12. Notifications, push, apps

- Alerts are rynas-notify events: any target (e-mail, ntfy, Telegram, webhook, device push)
  through normal rules; category `surveillance` is opt-in like `files`.
- Payload to the phone (≤ 3 KiB, `mobile-devices.md` §4): `{camera_id, camera, event_id, kind,
  start_ms}`; the app fetches the snapshot with its bearer and opens playback at
  `start_ms − pre_s`.
- Anti-flood: per camera cooldown (default 60 s) and "N events in T" folded into one push;
  snooze presets (20 min, 1/2/4/8 h, rest of the day) per user (V5).
- Notification history with "send again" (V5).
- **RyNAS Surveillance** app (`rynas-apk`, module `:surveillance` on `:common`): pairs as its
  own device (own token and push subscription), live grid (sub-stream), live single (main;
  LL-HLS, later the WS fMP4 `DataSource`), timeline/playback (HLS VOD), events list, push that
  opens the moment, modes (V7), presence for home/away (V7). Details researched at V6 with the
  rynas-apk session.
- **As built (V5).** The plugin decides: rules (`alerts/rules`: kinds, cameras, schedule in the
  NAS zone, "N in T", cooldown per rule and camera, audience: administrators, everyone with
  the right, users, groups), recipients = audience ∩ `alerts` right − personal snoozes, a
  snooze for everyone silences all. A firing is a row in `alert` (history, 30 days / 2000
  rows) with a snapshot (the camera's picture ≤ 1.5 s, else the prebuffer key frame) and goes
  out on the root-only NDJSON feed `internal/feed` (Hello, pending alerts ≤ 10 min old, live
  ones, Bye at stop; one reader). rynasd reads it while the unit is active, stores a quiet
  notification (category `surveillance`, code `surveillance.motion`, `notify` on → other
  targets through their rules naming the category) and pushes to the recipients' devices only
  (`push_direct_with`, payload part `surveillance`); device targets never get the category
  through rules. The app fetches `alerts/<id>/snapshot.jpg` with its bearer; the plugin checks
  the right again (404 without it). A default rule (any motion → administrators, 60 s
  cooldown) is made with the first camera, once. "Send again": administrators to the stored
  recipients still holding the right, others to themselves. Snapshots attached to e-mail or
  ntfy: later.
- **Camera problems (V5).** A rule may name `problems` (`offline`, `disk_full`) besides or
  instead of camera events (`events` off). The plugin looks at the enabled cameras' health in
  RAM every 30 s while such a rule is on or an episode is open: a camera whose recorded stream
  and event source are both down for the rule's `offline_min` (default 10) alerts once
  (`offline`, timeline at the episode's start), and once more when it is back (`online`); a
  recorder stopped by the disk-full guard alerts once (`disk_full`; the episode ends after
  15 min without the error). Same recipients, snoozes, history, feed and push as the events'
  (no snapshot for `offline` and `disk_full`); schedule, "N in T" and cooldown do not apply.
  The episodes that alerted are kept in `meta` `alerts.problems` (written only when an alert
  fires or such an episode ends): a restart neither repeats an `offline` alert nor loses its
  `online`. A second default rule, "Camera problems" (both, administrators, push), is made
  once with the first camera or, on an older index, at the plugin's start.

## 13. Home Assistant and MQTT

- **MQTT client** (`rumqttc`) to an existing broker (Home Assistant's), optional (D-SV-MQTT,
  open): HA discovery (binary_sensor motion per camera, image entity with the last event
  snapshot, select for the mode, sensor for last event), `rynas/surveillance/<cam>/event`
  messages, mode switching and manual events from HA. Broker password sealed by rynasd.
- **Webhooks**: in (`POST events` with a per-hook token) and out (rynas-notify webhook target).
- **As built (V5).** `mqtt` settings (administrators; `meta` key `mqtt`), the password only
  through rynasd (`PUT /api/v1/surveillance/mqtt/secret`, sealed with the camera secrets,
  delivered to `internal/mqtt-secret`, RAM only). One HA device per camera (`rynas_<nas
  hash>_<id>`): motion binary sensor, snapshot camera entity, record mode select, last event
  sensor; `<base>/status` online/offline (retained last will), discovery redone at camera
  changes and emptied for deleted cameras; snapshots at motion start (≤ 1 per 10 s) and at
  each alert; record mode and trigger commands ≤ 10/s per camera. Nothing is published while
  idle (keepalive is network only). Webhooks in: `POST /api/v1/public/surveillance/hooks/<token>`
  (rynas-web, no session, body ≤ 4 KiB, at most 30 calls/s over every hook before anything
  reaches the plugin), 32-char token shown once, only its SHA-256 kept and compared in
  constant time, 10 calls/s per hook, the event through the normal pipeline.
- **Restream** so HA stops opening its own sessions to the cameras: later, open (needs an
  RTSP server side; HLS with a token URL is the cheap first step).

## 14. Security and permissions

- Plugin user without privileges; secrets sealed at rest in rynasd, in RAM in the plugin
  (`LockPersonality`, `MemoryDenyWriteExecute`, no core dumps: `LimitCORE=0`).
- **Per-camera permissions** on rynas users and groups: `live`, `playback`, `export`, `ptz`,
  `alerts`, `manage`; administrators have all; checked on every request from
  `x-rynas-user` + `access.json` (as Photos does with readers). Paired devices act as their
  user.
- Audit (V4): who watched live, played, exported, deleted or locked what (journal + event
  table, no disk write while idle).
- Cameras need no internet: the rynas firewall can keep them LAN-only; the plugin is the only
  one talking to them.

## 15. Resource budget per target (estimates, measured in V2/V3)

| Target | Cameras (event-only, main recorded + sub live) | RSS budget | `MemoryHigh` / `Max` | CPU idle (RTSP ingest, polling) |
|---|---|---|---|---|
| QNAP J1800, 2 GB | home 3; up to ~6 | base 20 MB + ~5 MB/camera | 96 M / 192 M | < 3 % of one core for 3 cameras |
| DS920+ J4125, 4 GB | up to ~12 | base 20 MB + ~5 MB/camera | 192 M / 384 M | < 1 % per camera |
| DS923+ R1600, 4+ GB | up to ~16 | same | 256 M / 512 M | < 1 % per camera |

- Per viewer: remux only, negligible CPU (< 0.5 % of a J1800 core per 1080p viewer, estimate).
- Nothing decoded in V0–V7 except one key frame for a snapshot when the camera has no
  snapshot URI. V8 (motion fallback, recognition) is off by default below 3 GB, like faces in
  Photos.
- Idle (no events): zero disk writes from the plugin, verified with `fatrace` and by the disks
  spinning down (`hdparm -C`).

## 16. Test bench

- **Fake cameras** (`tools/ui-audit/fakecam.py`, stdlib python, never packaged; usage in
  `tools/ui-audit/README.md`): one process, one HTTP port per camera: Foscam CGI
  (`getDevState` and the setup reads), ABUS/Hikvision ISAPI with Digest and a multipart
  alertStream (VMD/PIR pulses, `inactive`, heartbeats), ONVIF device/media/events (WS-UsernameToken
  checked against the camera clock, PullPoint with renew, termination, 10 pull points), unicast
  WS-Discovery. A control API scripts motion, floods, drops and reboots and switches faults (wrong
  password, slow, reset, clock offset) and quirks (missing `inactive`, stalled stream, other
  multipart type and namespace, "notify center" off, other ONVIF topic, NAT host in XAddrs).
  `--selftest` covers every endpoint. `FAKE_CAMS=1 tools/ui-audit/start.sh` starts it next to the
  test instance.
- **Test video** (`tools/ui-audit/fakecam-rtsp.sh`): ffmpeg `testsrc2`, H.264 720p main and 360p
  sub (H.265 optional), 25 fps, GOP 2 s, label with the frame's wall clock, stream time and frame
  number, so pre/post-roll boundaries are checked frame-exactly. ffmpeg cannot serve RTSP PLAY and
  `mediamtx` is not packaged in Debian, so ffmpeg sends RTP to local UDP ports and a small relay
  in `fakecam.py` serves it (Digest, TCP interleaved, fan-out, start at the last key frame).
- **Fixtures**: raw payloads captured by the plugin's debug view from the real cameras,
  scrubbed (no MAC, serial, IP, credentials), in `crates/rynas-surveillance/tests/fixtures/`.
- **Real cameras**: the maintainer's three, reached from the DS920+/QNAP through temporary
  SSH tunnels via the home NAS (one local port per camera port: Foscam A 8887 HTTP+RTSP and
  888 ONVIF; Foscam B 8889 HTTP+RTSP (RTSP needs auth; anonymous sessions are reset) and 888; ABUS 8890 HTTP+ONVIF and 8554 RTSP). RTSP
  runs over TCP interleaved, so one TCP tunnel per port works. WS-Discovery cannot cross the
  tunnels: tested on the home LAN. Camera passwords typed by the maintainer in the plugin.
- **Headless browser with real clicks** (chromium) on every UI milestone, then DS920+ and QNAP.
- **Power check**: one idle hour, no plugin disk writes, disks in standby.
