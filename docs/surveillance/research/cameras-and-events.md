# Cameras and camera-side events: research for the rynas surveillance plugin

Status: research, 2026-12-13. Scope: the maintainer's three home cameras, how each one can
report motion *by itself*, and the event-source design for the native Rust surveillance plugin.
Default recording mode is **event-only, with events detected by the cameras**. Object recognition
is optional and comes last.

Everything under "Measured" was observed from the home LAN with **unauthenticated, read-only**
requests (HTTP GET of the login page, ONVIF pre-auth SOAP calls, RTSP OPTIONS/DESCRIBE, unicast
WS-Discovery Probe). No credentials were used, no settings were changed. Serial numbers and MAC
addresses seen in the replies are left out on purpose.

---

## 1. Measured: what the three cameras are

| | Foscam A | Foscam B | ABUS |
|---|---|---|---|
| Vendor / model | Foscam **FI9831W** (indoor pan/tilt, 960p) | Foscam **FI9805W** (outdoor bullet, 960p) | **ABUS TVIP11561** (Hikvision OEM, 2 MP indoor Wi-Fi cube with **PIR**) |
| Firmware | system **2.11.1.120_p5**, hardware id 1.4.1.10 | system **2.14.1.120_p5**, hardware id 1.4.1.10 | not readable without auth; web UI files dated 2018-10-30 (Hikvision 5.5.x-era UI) |
| How found | ONVIF `GetDeviceInformation` answers **without auth** | same | WS-Discovery scope `hardware/TVIP11561`, HTTP digest realm `TVIP11561` |
| Web server | `lighttpd/1.4.31`, web client "IPCam Client", plugin 3.3.0.31/32, page dated 2017-07-05 | same | `Server: webserver` (Hikvision), redirects to `/doc/page/login.asp` |
| HTTP | <cam>:**8887** | <cam>:**8889** | <cam>:**8890** |
| HTTPS | **443 open** | closed | not seen |
| ONVIF | port **888**, `/onvif/device_service` | port **888**, `/onvif/device_service` | port **8890** (same as HTTP), `/onvif/device_service` |
| RTSP | **8887** (same port as HTTP): OPTIONS 200, DESCRIBE `/videoMain` and `/videoSub` → 401 Digest, realm `Foscam IPCam Living Video` | **8889 resets every RTSP connection** (seen from both the home PC and the NAS); RTSP must be on another port or disabled; read `getPortInfo` with a login to find out | **8554** (not 554): OPTIONS 200, DESCRIBE `/Streaming/Channels/101` and `/102` → 401 Digest + Basic offered |
| Other open ports checked | 80, 88, 554, 8000, 8080 closed | 80, 88, 443, 554, 8000, 8080 closed | **8000 open** (Hikvision SDK/"server port"); 554, 80, 443, 10554 and others closed |
| WS-Discovery types / scopes | `tdn:NetworkVideoTransmitter`; scopes `type/video_encoder`, `audio_encoder`, `ptz`, `hardware/IPC-model`, `location/country/china`; **no `Profile/...` scope** | same | `dn:NetworkVideoTransmitter tds:Device`; scopes **`Profile/Streaming`** (= Profile S) and **`Profile/G`** |

### 1.1 ONVIF pre-auth behaviour

* **Foscam (both):** `GetSystemDateAndTime` and `GetDeviceInformation` answer without auth;
  `GetCapabilities`, `GetServices`, `GetScopes` and `GetEventProperties` (tried on the device
  service and on `/onvif/events`, `/onvif/event_service`, `/onvif/Events`) return **401**. The gSOAP
  namespace table in every reply lists only `device`, `network`, `ptz` and `media` WSDLs: there is
  **no `events` (tev) or `imaging` namespace**. Together with the missing `Profile/Streaming` scope
  this strongly suggests the firmware has **no ONVIF event service** (pre-Profile-S Foscam ONVIF:
  streams + PTZ only). To be confirmed with a login (`GetServices`), but plan for **no ONVIF events
  from the Foscams**.
* **Hikvision/ABUS:** `GetSystemDateAndTime`, `GetCapabilities` and `GetServices` answer without
  auth; `GetDeviceInformation` and `GetScopes` return 401. `GetServices` reports:
  * Events service `http://<cam>:8890/onvif/Events`, version 2.40,
    `WSPullPointSupport="true"`, `WSSubscriptionPolicySupport="true"`,
    `MaxPullPoints="10"`, `MaxNotificationProducers="10"`, pausable subscriptions **not** supported.
  * Analytics service (`RuleSupport`, `AnalyticsModuleSupport`, `CellBasedSceneDescriptionSupported`).
  * Media 2.40 (snapshot URI yes, up to 10 profiles, RTP multicast/TCP/RTSP-TCP), Imaging,
    DeviceIO (1 relay output, 1 digital input, 1 audio in, 1 audio out), Recording/Search/Replay
    (Profile G; on-camera SD recording). Recording `Encoding="G711 G726 H264"` → **H.264 only, no
    H.265** on this camera.

### 1.2 Unauthenticated CGI / ISAPI answers

* Foscam `GET /cgi-bin/CGIProxy.fcgi?cmd=getDevState` without `usr`/`pwd` → `<result>-1</result>`
  (format error: credentials missing). `cmd=getPortInfo` without credentials → `-3` (access deny),
  although the 2013 CGI guide says it works without credentials: newer firmware closed it.
* Hikvision: every `/ISAPI/...` path returns **401** with `WWW-Authenticate: Digest qop="auth",
  realm="TVIP11561"` **and** `Basic realm="TVIP11561"` (Basic is enabled: "digest/basic" mode).
  The body is a `<userCheck>` with `<lockStatus>unlock</lockStatus>`.
  `/ISAPI/Event/notification/alertStream` exists (401, not 404). `/SDK/activateStatus` answers
  without auth: `<Activated>true</Activated>`.

### 1.3 Clocks (matters for event time stamps and ONVIF auth)

Reference: home PC `date -u` = 18:47 UTC.

* **Foscam clocks are wrong by about +29 minutes in UTC** (ONVIF UTCDateTime and HTTP `Date` both
  ~19:15–19:16 UTC), although `DateTimeType` says NTP. Their POSIX TZ string is
  `CST-1:00:00DST0:30:00,M1.1.0/2,M12.5.0/2`: a **30-minute DST offset active from January to late
  December**, so the local time shown on the OSD is about one hour ahead as well.
* Hikvision `Date:` header shows local time (19:47) labelled GMT: the usual Hikvision quirk; its
  local clock is right.
* Consequences: (a) **never trust camera time stamps** for event start/end, use the NAS receive
  time; (b) ONVIF WS-UsernameToken carries a `Created` time stamp: compute the clock offset from
  `GetSystemDateAndTime` (allowed pre-auth on all three) and add it to `Created`, as Home Assistant
  and most clients do; (c) fixing the Foscam TZ/NTP setting is a one-time manual step for the
  maintainer (we do not change camera settings from this research).

### 1.4 Discovery notes

* A **multicast** WS-Discovery Probe (239.255.255.250:3702) from the home PC got **no replies**:
  the PC runs `ufw`, which drops the unicast replies to a multicast request (no conntrack match).
  A **unicast** Probe to each camera's UDP 3702 worked for all three. The plugin should do both:
  multicast probe on the chosen interface and, for an address the user types, a unicast probe; and
  the rynas firewall feature must allow replies to its own probes (or open the source port while
  probing).
* Discovery returns the ONVIF device-service URL with the right non-default port (888 / 8890), so
  the user only needs to type credentials.

---

## 2. Foscam FI9831W / FI9805W (HD, "2.x.1.120" firmware family)

### 2.1 Family

Ambarella-based first-generation Foscam HD cameras (FI98xx series, 2013–2016). Single CGI entry
point `/cgi-bin/CGIProxy.fcgi?cmd=<command>&usr=<user>&pwd=<password>`; credentials go **in the query
string** (cleartext over HTTP; Foscam A also offers HTTPS on 443). Results are XML
`<CGI_Result><result>N</result>...</CGI_Result>` with N = 0 ok, -1 format error, -2 bad
user/password, -3 access deny (also used for "command not supported"), -4 execute fail,
-5 timeout, -7 unknown. Three privilege levels: visitor, operator, admin.

### 2.2 Motion state (what Home Assistant polls today)

`cmd=getDevState` (privilege **visitor**) returns, among others:

| field | 0 | 1 | 2 |
|---|---|---|---|
| `motionDetectAlarm` | detection disabled | no alarm | **motion detected** |
| `IOAlarm` | disabled | no alarm | alarm |
| `soundAlarm` | disabled | no alarm | alarm |
| `record` | not recording | recording | |
| `sdState`, `infraLedState`, `isWifiConnected`, `ntpState`, ... | | | |

Newer Foscam models add `humanDetectAlarm` and use `getMotionDetectConfig1`/`setMotionDetectConfig1`;
the FI98xx use the plain commands. The "2" state lasts for the camera's alarm window, then falls back
to 1; there is no event history, so a poller only sees edges at its own polling granularity.

Verified 2026-12-13 on a commercial NAS recorder (the maintainer's): it polls `getDevState` every
1000 ms with one reused HTTP client, and its parser also reads `humanDetectAlarmState` and
`carDetectAlarmState` (2 = alarm) besides `motionDetectAlarm`, `soundAlarm` and `IOAlarm`; the
rynas Foscam driver does the same (human and car as motion events under their own topics).

### 2.3 Motion configuration (read for the UI, write only if the user asks)

`getMotionDetectConfig` (visitor) / `setMotionDetectConfig` (admin):

* `isEnable` 0/1
* `linkage` bitmask: bit0 ring (audio on the PC client), bit1 send mail, bit2 snap picture,
  bit3 record (to SD/FTP depending on model)
* `sensitivity` 0 low, 1 normal, 2 high, 3 lower, 4 lowest
* `triggerInterval`: seconds before the alarm can fire again after a detection (re-arm time)
* `snapInterval`: seconds between snapshots during the alarm
* `schedule0..6`: one 48-bit mask per weekday (half-hour slots), Monday = 0
* `area0..9`: 10x10 grid, one 10-bit row mask per row

For the plugin: motion must be **enabled on the camera** (`isEnable=1`) for `motionDetectAlarm` to
leave 0. A setup check should read `getMotionDetectConfig` and warn if it is off or if the schedule
is empty. `linkage` can stay 0: the alarm state is set even without actions.

### 2.4 Push channels on this firmware

* **No HTTP push / webhook** found for the FI98xx firmware (later Foscam models have extra alarm
  push options; to be checked with `getAlarmHttpServer`-style commands once logged in, expecting -3).
* **FTP upload on alarm** (snapshots, and on some models recorded clips) and **e-mail on alarm** are
  available. An embedded FTP receiver in rynas could turn "a file arrived from camera X" into an
  event; this is a real push channel but with seconds of latency and extra writes, so it is only a
  fallback idea.
* **ONVIF events:** not offered by this firmware (see 1.1). Foscam's own support has said ONVIF
  "motion, which is software based, may not" work on their cameras.

### 2.5 Streams

* RTSP: `rtsp://<user>:<pwd>@<ip>:<port>/videoMain` (main) and `/videoSub` (sub), also `/audio`.
  Port = the HTTP/media port on these models (Foscam A: 8887, measured). Foscam B needs a check: 8889
  resets RTSP, so read `getPortInfo` (`webPort`, `mediaPort`, `httpsPort`, `onvifPort`, newer
  firmware also `rtspPort`) with a login.
* Auth: RTSP Digest, realm `Foscam IPCam Living Video` (measured).
* Codec: **H.264** only (main 1280x960 / 720p, sub VGA/QVGA); audio G.726/PCM depending on firmware
  (confirm from the SDP). MJPEG via `/cgi-bin/CGIStream.cgi?cmd=GetMJStream` (sub stream only when
  set to MJPEG), JPEG snapshot via `cmd=snapPicture2`.
* Quirks to expect: few simultaneous RTSP sessions (the cameras are weak; HA plus rynas plus a phone
  app can exhaust them), Wi-Fi drops, GOP (I-frame interval) set by `setVideoStreamParam`
  (`GOP` field); keep it at about 1–2 s for a clean pre-event buffer.

---

## 3. Hikvision (ABUS TVIP11561 OEM)

ABUS sells several Hikvision-made cameras under its own brand; the TVIP11561 answers like a
Hikvision (ISAPI, `/doc/page/login.asp`, `/SDK/activateStatus`, port 8000). Its distinctive
feature is a **PIR sensor** besides video motion detection (VMD): PIR is far less prone to false
alarms from light changes indoors.

### 3.1 ISAPI event stream (what the HA Hikvision integration uses)

* `GET /ISAPI/Event/notification/alertStream`, HTTP **Digest** (Basic is also enabled on this
  camera; prefer Digest). Long-lived response, `Content-Type: multipart/mixed;
  boundary=...` (some firmware uses `multipart/x-mixed-replace`); read the boundary from the header.
* Each part is an `EventNotificationAlert` XML document: `ipAddress`, `portNo`, `protocol`,
  `macAddress`, `channelID`, `dateTime`, `activePostCount`, `eventType`, `eventState`
  (`active`/`inactive`), `eventDescription`. Namespaces vary between firmware versions
  (`ver10`, `ver20`, `isapi.org/ver20`, empty): parse by local name.
* Event types that matter: `VMD` (motion), `PIR` (PIR alarm: pyHik maps it to "PIR Alarm"),
  `linedetection`, `fielddetection`, `regionEntrance`/`regionExiting`, `shelteralarm` (tamper),
  `IO` (alarm input), `videoloss`, `facedetection`, `scenechangedetection`, `diskfull`/`diskerror`.
* Behaviour seen by the community: while motion lasts, `VMD active` repeats about once per second;
  many firmwares never send `VMD inactive`, so end-of-motion must be a **timeout** (no `active` for
  N seconds). When idle, the camera sends a periodic `videoloss inactive` part that clients use as a
  **heartbeat/watchdog** (pyHik restarts the stream if nothing arrives for a while).
* Requirements: the event types must have **"Notify Surveillance Center"** (linkage `center`) ticked
  in the camera's event settings, otherwise they do not show on the stream. Users with
  "remote parameter settings"/notification permission can open it; an operator account is enough on
  most firmware. Some PIR firmware (old 5.3.0 on the DS-2CD2432F-IW) was reported not to put PIR on
  the alertStream: **test PIR on ABUS first**; fall back to VMD or ONVIF if it does not appear.
* Known failures: occasional 401/403 instead of the stream (reconnect with backoff), stream
  silently stalling (watchdog), lock-out after repeated bad logins (`lockStatus`).

### 3.2 HTTP host notification (push)

`/ISAPI/Event/notification/httpHosts` configures up to N HTTP(S) listeners; the camera POSTs the
same `EventNotificationAlert` XML to the listener (optionally with a JPEG part on newer firmware).
Needs the camera to reach the NAS (same LAN at home: fine) and **changes camera configuration**, so
rynas should only do it after explicit user consent. Advantage: no long-lived connection. Downside:
no reliable "inactive", and silent loss if the NAS is down.

### 3.3 ONVIF events

Measured: PullPoint supported, 10 pull points. Typical Hikvision topics:
`tns1:RuleEngine/CellMotionDetector/Motion` (data `IsMotion`), `tns1:VideoSource/MotionAlarm`
(`State`, on some firmware), `tns1:RuleEngine/FieldDetector/ObjectsInside`,
`tns1:RuleEngine/LineDetector/Crossed`, `tns1:VideoSource/GlobalSceneChange/...` (tamper),
`tns1:Device/Trigger/DigitalInput`. PIR is usually **not** exposed over ONVIF on Hikvision, so
ISAPI is the better source for ABUS. Hikvision 5.5.x firmware ships with ONVIF disabled and a
separate ONVIF user list; here ONVIF is reachable, but ONVIF calls need an **ONVIF user** created
in the camera, distinct from the web user.

### 3.4 Streams

* RTSP on **8554** (measured): `rtsp://<ip>:8554/Streaming/Channels/101` (main),
  `/Streaming/Channels/102` (sub); Digest (Basic also offered). `/103` exists on models with a
  third stream. Legacy `/h264/ch1/main/av_stream` usually works too.
* Codec: H.264 (Recording service lists only H264; G.711/G.726 audio). On other Hikvision models
  watch out for **H.264+/H.265+** ("smart codec"): the bitstream is standard but GOP becomes long
  and variable (up to several seconds), which breaks a short pre-event buffer and seeking; tell
  users to disable "+" codecs or set a fixed I-frame interval.
* Snapshot: `/ISAPI/Streaming/channels/101/picture`.

---

## 4. ONVIF events in general

### 4.1 Mechanisms

* **PullPoint** (`CreatePullPointSubscription` → loop `PullMessages(Timeout, MessageLimit)` →
  `Renew` before `TerminationTime` → `Unsubscribe`). Client-initiated, works through NAT, needs no
  open port on the NAS. `PullMessages` is a long poll (e.g. `PT60S`); the camera answers early when
  events arrive. Profile S v1.3 requires both WS-BaseNotification and PullPoint operations.
* **Basic Notification** (`Subscribe` with a consumer URL → camera POSTs `Notify`): the camera must
  reach the NAS; lower load, but silent failure when the NAS address changes or a firewall drops it.
  HA's ONVIF integration tries a webhook first and falls back to PullPoint.
* Property events (`PropertyOperation="Initialized|Changed|Deleted"`): on subscribe, the camera
  sends `Initialized` with the current state, so the client knows the state right away; afterwards
  `Changed` true/false. `SetSynchronizationPoint` asks for the current state again (optional in
  Profile S ≥ 1.2).

### 4.2 Motion topics across vendors

| Vendor | Motion topics (data item) | Notes |
|---|---|---|
| Hikvision | `RuleEngine/CellMotionDetector/Motion` (IsMotion); line/field via `RuleEngine/LineDetector/Crossed`, `RuleEngine/FieldDetector/ObjectsInside` | ONVIF user needed; ISAPI richer (PIR, smart events) |
| Dahua / Amcrest | `VideoSource/MotionAlarm` (State), `RuleEngine/CellMotionDetector/Motion`; IVS rules under `RuleEngine/...` | native: `/cgi-bin/eventManager.cgi?action=attach&codes=[VideoMotion]` multipart stream |
| Reolink | `RuleEngine/CellMotionDetector/Motion`; AI: `RuleEngine/MyRuleDetector/PeopleDetect`, `VehicleDetect`, `DogCatDetect`, `FaceDetect`, `Visitor` | HA's Reolink integration prefers ONVIF push, then ONVIF long polling, then fast polling of its HTTP API; Blue Iris users report missed PullPoint events |
| TP-Link Tapo | `RuleEngine/CellMotionDetector/Motion` (IsMotion); newer firmware adds people/vehicle topics | PullPoint only; smart events often missing over ONVIF |
| Axis | `VideoSource/MotionAlarm` (State); VMD4: `tnsaxis:CameraApplicationPlatform/VMD/...` | most standard-compliant; also native event streams |
| Foscam HD (ours) | none (no event service) | poll `getDevState` |

Topic namespaces (`tns1:` = `http://www.onvif.org/ver10/topics`) and prefixes differ per vendor:
match on the topic path after stripping the prefix, and accept both `IsMotion` and `State`.
Milestone's ONVIF driver uses exactly that list of motion topic/data pairs.

### 4.3 How existing software consumes camera events

* **Home Assistant**: ONVIF integration (webhook first, PullPoint fallback), Hikvision integration
  (pyHik, ISAPI alertStream), Foscam integration (stream only; motion via a polled `getDevState`
  command-line/REST sensor: exactly the maintainer's 5 s poll today).
* **Scrypted**: Hikvision plugin uses the alertStream (needs the camera's own motion detection);
  ONVIF plugin uses PullPoint and says cameras must support ONVIF events; its OpenCV plugin is the
  explicit last resort when a camera gives no events.
* **Frigate**: does its **own** motion detection on the decoded sub stream and object detection
  on top; it records 10 s segments into a cache and keeps those inside `pre_capture`/`post_capture`
  (default 5 s each, max 60 s pre). It does not use camera events for recording (ONVIF is used for
  PTZ/autotracking).
* **Synology Surveillance Station** / **Blue Iris**: offer "detection by camera" using vendor APIs
  or ONVIF events, with their own motion detection as alternative; Blue Iris users test with ONVIF
  Device Manager to see whether the camera sends events at all.

### 4.4 Reliability tips (collected)

1. Treat the event channel as unreliable: watchdog per source, reconnect with exponential backoff
   (1 s → 60 s), log every reconnect, surface "events lost since ..." in the UI.
2. PullPoint: renew at about half the termination time; on any SOAP fault or
   `TerminationTime < CurrentTime`, drop and recreate the subscription; cameras have few pull points
   (10 on ABUS, often 2–5 elsewhere) and leak them on crashes, so always `Unsubscribe` on shutdown
   and keep **one subscription per camera**, shared by all consumers.
3. Clock skew: use the offset from `GetSystemDateAndTime` for WS-UsernameToken; ignore camera time
   stamps for recording decisions (Foscam here is 29 min off).
4. End of event: use explicit `inactive`/`false` when present, otherwise a quiet timeout; apply
   `post_capture` after the end; merge events closer than a "re-trigger gap".
5. One RTSP session per stream per camera inside rynas (fan out internally), because cheap cameras
   allow only a few sessions.
6. Validate after setup: "walk test" button in the UI that shows the last raw event per camera.

### 4.5 Pre-event buffer

Camera events arrive after the motion started (VMD needs a few frames; polling adds up to one
interval; PIR is quick), so event-only recording needs a **rolling buffer of the stream**:

* Keep the RTSP connection to the recording stream open all the time and hold the last *N* seconds
  of **compressed packets in RAM**, cut at key frames (always start the buffer at an IDR frame, so
  hold "N seconds + one GOP"). On event: write the buffered GOPs, then the live packets, remuxed to
  MP4/fMP4 **without transcoding**; stop `post_capture` seconds after the event ends.
* Memory cost is small: 4 Mbit/s × (10 s + 2 s GOP) ≈ 6 MB per camera; sub streams far less.
* RAM, not a disk ring buffer: rynas' "idle low power" rule says no periodic disk writes, so the
  disks can spin down between events. (Frigate's 10 s cache segments write constantly.)
* GOP length bounds pre-roll precision: ask users for a 1–2 s I-frame interval, warn when the
  measured GOP is longer than the pre-event setting (H.264+/H.265+ smart codecs).
* Optional: record the sub stream for a lower-cost "always on" timeline later; out of scope now.

---

## 5. Recommended event-source design for the plugin

### 5.1 Abstraction

One `EventSource` trait per camera, producing normalized events:
`{camera, kind: Motion|Pir|Line|Field|Tamper|Io|VideoLoss|Other(String), state: Start|Pulse|End,
received_at (NAS clock), camera_time (informative), raw (for the debug view)}`.
A per-camera **event state machine** turns pulses and start/end into recording windows
(pre-capture, post-capture, quiet timeout, merge gap). The recorder only sees "window open/closed".

### 5.2 Priority order (auto-selected at setup, user can override)

1. **Vendor push/stream when it is richer than ONVIF** — Hikvision/ABUS ISAPI `alertStream`
   (digest, long-lived, gives PIR and smart events). For ABUS this is the primary source, because
   PIR is not on ONVIF. Dahua/Amcrest `eventManager.cgi attach` belongs here later.
2. **ONVIF PullPoint** — the generic default for every other ONVIF camera (Reolink, Tapo, Axis,
   Dahua...): client-initiated, needs no inbound port, gives initial state. Topic table as in 4.2.
3. **ONVIF Basic Notification / vendor HTTP push** (Hikvision `httpHosts`) — optional, only when the
   user enables it, because it needs the camera to reach the NAS and (for httpHosts) a camera
   configuration change.
4. **Polling fallback** — Foscam `getDevState` (`motionDetectAlarm == 2`) at **1 s** with HTTP
   keep-alive (HA polls every 5 s today; 1 s is still light for lighttpd and cuts latency, which the
   pre-event buffer absorbs). Use a **visitor-level** account: it only needs visitor privilege. The
   same mechanism covers other "state only" APIs (Reolink `GetMdState`, etc.).
5. **(Last, optional) NAS-side detection** — motion/object detection on the sub stream, for cameras
   with no usable events or to confirm camera events. Not part of the first release.

Home cameras map to: ABUS → ISAPI alertStream (PIR + VMD), ONVIF PullPoint as backup;
Foscam A and Foscam B → `getDevState` polling (no ONVIF events on this firmware).

### 5.3 Rust building blocks

* HTTP + Digest: `reqwest` with a small digest helper (or `digest_auth` crate); streaming body
  parsing for multipart (`multer` or a hand-written boundary splitter, since Hikvision boundaries
  and headers are sloppy).
* ONVIF: the **`oxvif`** crate (MIT, tokio + reqwest, PullPoint/Renew/Unsubscribe, WS-Discovery,
  Media1/Media2, WS-UsernameToken and Digest) is a candidate; it is young (first release
  2026-04), so evaluate it against ABUS or keep a thin own SOAP layer (`quick-xml`) for the few
  calls needed.
* RTSP: `retina` (pure Rust RTSP client, H.264/H.265/AAC, used by Moonfire NVR) for the buffer and
  remux, which avoids an ffmpeg process per camera.

### 5.4 How to test

1. **Fixtures**: capture real raw payloads once credentials are available (alertStream parts for
   VMD/PIR/heartbeat, PullMessages responses, getDevState XML) into `tests/fixtures/`, scrubbed of
   MAC/serial/IP; unit-test the parsers and the state machine on them (namespaces, missing
   `inactive`, duplicate pulses, clock skew).
2. **Fake cameras**: a small test binary that serves (a) a multipart alertStream with scripted
   events and stalls, (b) a SOAP PullPoint endpoint with renew/termination edge cases and faults,
   (c) a `getDevState` endpoint; plus an RTSP source (e.g. `mediamtx` publishing a test file with a
   known GOP) to check pre/post-capture boundaries frame-exactly.
3. **Real cameras, read-only**: with a visitor/operator account (no setting changes), run the
   plugin's "event monitor" side by side with HA for 48 h: compare event counts and start times,
   measure latency with a walk test (stopwatch/phone clip with NTP clock in view), check that PIR
   appears on ABUS's alertStream.
4. **Fault injection**: unplug Wi-Fi/reboot a camera, block the NAS→camera path with nftables,
   restart rynas mid-subscription (pull-point leak), kill the RTSP session; the UI must show the
   gap and the source must recover on its own.
5. **Power check**: with no events for an hour, confirm no disk writes from the plugin
   (`iostat`/`fatrace`) and that the disks spin down.

### 5.5 Open points to resolve with credentials (read-only)

* Foscam: confirm no ONVIF event service (`GetServices`), read `getPortInfo` on Foscam B (RTSP
  port), read stream parameters (resolution, bitrate, GOP) and audio codec from the SDP.
* ABUS: firmware version (`/ISAPI/System/deviceInfo`), which event types carry
  "Notify Surveillance Center", whether `PIR` appears on the alertStream, heartbeat interval,
  `GetEventProperties` topic list, stream GOP.
* Fix the Foscam time zone/NTP (manual, by the maintainer).

---

## Sources

* Foscam IPCamera CGI User Guide (Shenzhen Foscam, v1.0.x, 2012–2013), copy hosted at
  <https://community.jeedom.com/uploads/short-url/kBTc3QYALDiATROJMuBjAj04yNo.pdf>; index at
  <https://www.manualslib.com/manual/1466496/Foscam-Cgi.html>
* python-foscam (libpyfoscam) source, result codes:
  <https://sources.debian.org/src/python-foscam/1.2.2-2/libpyfoscam/foscam.py>
* HA forum, Foscam motion sensor via CGI and `...Config1` commands:
  <https://community.home-assistant.io/t/foscam-easily-add-motion-sensor-and-other-control/4433/23>,
  <https://community.home-assistant.io/t/foscam-camera-motion-detection-switch/156452>
* Homey forum, Foscam on ONVIF motion: <https://community.homey.app/t/app-pro-support-for-onvif-compatible-cameras-release-2-0-70-test-2-0-73/28377.md?page=6>
* ABUS TVIP11561 product sheet: <https://www.abus.com/uk/abusproductsheet.pdf/236414/eng-GB>;
  RS listing: <https://ph.rs-online.com/web/p/cctv-cameras/1774423>
* Hikvision alertStream (ISAPI 8.11.12) discussion: <https://ipcamtalk.com/goto/post?id=463587>;
  PHP client gist: <https://gist.github.com/ethaniel/72dae721ff770b7e1dcb0101589ed361>;
  pyHik wiki and issues: <https://github.com/mezz64/pyHik/wiki>, <https://github.com/mezz64/pyHik/issues/16>
* PIR on alertStream report: <https://www.ipcamtalk.com/threads/ds-2cd2432f-iw-pir-events-on-alertstream.12112>;
  openHAB Hikvision PIR / firmware 5.5.0 ONVIF default off: <https://community.openhab.org/t/hikvision-pir-alarm-null-in-oh/159485>
* Hikvision PIR how-to: <https://www.hikvision.com/content/dam/hikvision/en/support/download/how-to/ipc/How%20to%20set%20the%20PIR%20function%20for%20HIKVISION%20IP%20camera.pdf>
* HA Hikvision integration: <https://www.home-assistant.io/integrations/hikvision>; hikvision_next:
  <https://github.com/maciej-or/hikvision_next>
* HA ONVIF integration (webhook/PullPoint, event list): <https://www.home-assistant.io/integrations/onvif/>
* Milestone ONVIF driver, events and motion topics: <https://doc.milestonesys.com/latest/en-US/onvifdriver/events.htm>
* ONVIF Profile S v1.2 / v1.3: <https://www.onvif.org/wp-content/uploads/2018/08/ONVIF_Profile_-S_Specification_v1-2.pdf>,
  <https://www.onvif.org/wp-content/uploads/2019/12/ONVIF_Profile_-S_Specification_v1-3.pdf>;
  Event Handling test spec: <https://www.onvif.org/wp-content/uploads/2022/07/ONVIF_Event_Handling_Device_Test_Specification_21.12.pdf>
* Tapo ONVIF motion threads: <https://community.tp-link.com/en/smart-home/forum/topic/662098>,
  <https://community.tp-link.com/en/home/forum/topic/839478>
* Blue Iris ONVIF events / Reolink misses: <https://ipcamtalk.com/threads/onvif-alerts-w-blue-iris.82388/post-934843>,
  <https://www.ipcamtalk.com/threads/bi-misses-onvif-events-from-reolink.74700>
* Scrypted plugins: <https://npmjs.com/package/@scrypted/hikvision>, <https://npmjs.org/package/@scrypted/onvif>,
  <https://npmjs.com/package/@scrypted/opencv>
* Frigate recording docs: <https://docs.frigate.video/configuration/record/>
* oxvif crate: <https://docs.rs/crate/oxvif/latest>

## Appendix: the home NAS's current recorder configuration (read 2026-12-13)

The home NAS runs a commercial NVR package (version 9.3) that records the three cameras today.
Its camera table (read-only, credentials not read) shows what already works with the
maintainer's cameras:

| Camera | Model as configured | RTSP port | Path (main = record = live) | Resolution | Recorded |
|---|---|---|---|---|---|
| ABUS | ABUS TVIP11561 | 8554 | `/Streaming/channels/101` | 1920x1080 | 11 GB, last folder today |
| Foscam A | Foscam FI9821W V2 (probe says FI9831W) | 8887 | `/videoMain` | 1280x720 | nothing (folder empty) |
| Foscam B | Foscam FI9805W fw 2.14.1.118 | **8889** | `/videoMain` | 1280x960 | 41 GB, last folder 2026-12-05 |

- RTSP over TCP, the main stream used for recording, live view and mobile alike; no sub stream
  configured.
- Schedule: motion-triggered recording 24/7 on every camera; detection source "by camera"
  (camera-side motion), sensitivity 90, threshold 10; pre-event 5 s, post-event 5 s.
- Retention: 30 days (`recording_days`), size limit 10 GB set but off.
- Recordings in `<volume>/surveillance/<camera>/<YYYYMMDD><AM|PM>/` (half-day folders) plus a
  `@SSRECMETA` folder and `cam_settings.conf`.
- Home mode, action rules and geofence not used.
- Foscam B's RTSP works on 8889 with authentication (the unauthenticated resets seen in the
  probes are the camera refusing anonymous sessions), but its recordings stop on 2026-12-05,
  and Foscam A never recorded: both deserve a look during V1 (a working "events arrive / last
  event" indicator would have shown this).
